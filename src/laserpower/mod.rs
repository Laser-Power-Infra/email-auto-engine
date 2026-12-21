//! The work on a Laser Power mailbox (flow "laserpower" in config.toml). Each mailbox has its own lists in
//! config.toml and gets only the steps it has a list for:
//! - Inbox: a mail whose subject fits one of the mailbox's `categories` is saved under that category.
//! - WhatsApp: a newly saved Inbox mail of a category with a `whatsapp` part is told once, by a message put on the
//!   notification service's queue (whatsapp.rs).
//! - Sent: every mail that went to one of the `sent_to` addresses is saved as "send_armouring" and given to a
//!   POST API, with its files. A note per mail says how the sending went (table `relayed`).
//!
//! The saved mails never go to the sales register step (src/gmail) and never leave through the GTP feed.

mod whatsapp;

use crate::config::{Category, Laserpower, Mailbox, Whatsapp};
use crate::db::{self, SentFolder};
use crate::fetch::{self, Parsed};
use base64::Engine;
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::time::Duration;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

/// Most mails sent in one cycle, so the other steps of the cycle are not held up for long.
const PER_CYCLE: usize = 25;
/// Google blocks an account's IMAP for about a day after 2,500 MB of downloads in a day. Stay well under it:
/// the mailbox's owner may use the same allowance with a mail program.
const MAX_BYTES_PER_DAY: i64 = 1_500_000_000;
/// "Wait" answers from the API before a mail is set aside for a person. It rests 30 minutes after each (db::relay_done).
// shortcut: a mail's size counts once, though each wait downloads it again (at most 10 times); count each download
// if large mails that the API keeps refusing ever come near the daily limit
const MAX_WAITS: i32 = 10;
/// The category the sent mails are saved under.
pub const SENT_CATEGORY: &str = "send_armouring";

/// The text as lower-case words with a space around each: "Fwd: RA-2" -> " fwd ra 2 ".
fn words(text: &str) -> String {
    let lower = text.to_lowercase();
    format!(" {} ", lower.split(|c: char| !c.is_alphanumeric()).filter(|word| !word.is_empty()).collect::<Vec<_>>().join(" "))
}

/// The first category that has one of its words in the subject, as whole words ("RA" is not in "Rate"),
/// and does not leave the sender out.
fn category<'a>(list: &'a [Category], subject: &str, sender: &str) -> Option<&'a str> {
    let subject = words(subject);
    let sender = sender.to_lowercase();
    let fits = |c: &&Category| c.words.iter().any(|word| subject.contains(&words(word))) && !c.not_from.iter().any(|text| sender.contains(&text.trim().to_lowercase()));
    list.iter().find(fits).map(|c| c.name.as_str())
}

/// "MM-DD HH:MM" of the mail on the office clock, for a log line.
fn when(mail: &Parsed) -> String {
    mail.sent_at.map_or(String::from("(no time) "), fetch::clock)
}

/// Saves the Inbox mails that arrived since the last look and whose subject fits a category. Returns how many were saved.
fn inbox(session: &mut fetch::Session, mb: &Mailbox, db: &mut postgres::Client) -> Result<usize> {
    const FOLDER: &str = "INBOX";
    // EXAMINE opens the folder read-only and BODY.PEEK does not mark mails as read.
    let info = session.examine(FOLDER)?;
    let validity = info.uid_validity.ok_or("mail server did not report UIDVALIDITY")?;
    // Never looked at, or renumbered by the server: from the `since` date on, or without one (real time) only the mails
    // that arrive from now on. A mail saved before is not saved twice.
    let Some(last) = fetch::resume_after(db::last_uid(db, &mb.address, FOLDER, validity)?, mb.since.is_some()) else {
        let newest = info.uid_next.ok_or("mail server did not report UIDNEXT")?.saturating_sub(1);
        db::set_last_uid(db, &mb.address, FOLDER, validity, newest)?;
        println!("[{}] {} {FOLDER}: first check and no `since` date, so only mails that arrive from now on are read", fetch::now(), mb.address);
        return Ok(0);
    };
    let since = fetch::search_since(mb, fetch::unix_now());
    // "n:*" always returns the newest mail, even one older than n.
    let new: BTreeSet<u32> = session.uid_search(format!("UID {}:*{since}", last + 1))?.into_iter().filter(|uid| *uid > last).collect();
    // Only the headers of the new mails are read; a mail is downloaded in full when its subject fits.
    let mut picked = Vec::new();
    for piece in new.iter().map(u32::to_string).collect::<Vec<_>>().chunks(200) {
        for f in session.uid_fetch(piece.join(","), "(UID BODY.PEEK[HEADER])")?.iter() {
            let name = f.header().and_then(fetch::parse).and_then(|mail| category(&mb.categories, mail.subject.as_deref()?, &mail.sender));
            if let (Some(uid), Some(name)) = (f.uid, name) {
                picked.push((uid, name));
            }
        }
    }
    let uids: BTreeSet<u32> = picked.iter().map(|(uid, _)| *uid).collect();
    let threads = if !uids.is_empty() && fetch::has_gmail_ids(session)? { fetch::fetch_gmail_thread_ids(mb, FOLDER, &uids)? } else { Default::default() };
    if !new.is_empty() {
        println!("[{}] {} {FOLDER}: {} mail(s) arrived since the last check, {} with a category", fetch::now(), mb.address, new.len(), picked.len());
    }
    let mut saved = 0;
    // shortcut: these downloads are not counted for the daily limit of the Sent step; a few mails a day fit a category,
    // count them if the word lists ever get wide
    for (uid, name) in picked {
        let fetched = session.uid_fetch(uid.to_string(), "(UID BODY.PEEK[])")?;
        let Some((raw, mut mail)) = fetched.iter().find_map(|f| f.body()).and_then(|raw| Some((raw, fetch::parse(raw)?))) else {
            eprintln!("{} {FOLDER} mail {uid}: could not be read, skipped", mb.address);
            continue;
        };
        mail.thread_id = threads.get(&uid).cloned().or(mail.thread_id);
        let new = db::save(db, &mb.address, FOLDER, &mail, raw, Some(name))?;
        let what = new.as_ref().map_or("not saved, it is already in the database".to_string(), |new| format!("saved as mail {}", new.id));
        println!("    {}  {what}, {name}: {} | {}", when(&mail), mail.sender, mail.subject.as_deref().unwrap_or("(no subject)"));
        if let Some(new) = new {
            saved += 1;
            new.files.iter().for_each(|file| println!("        {file}"));
        }
    }
    // Moved only after every mail above was saved, so a failed run is tried again.
    // uid_next was read before the search, so a mail arriving meanwhile is seen next time.
    let newest = info.uid_next.map_or(new.last().copied().unwrap_or(last), |next| next - 1);
    db::set_last_uid(db, &mb.address, FOLDER, validity, newest.max(last))?;
    Ok(saved)
}

/// The Sent folder, its numbering, and its newest mail number.
fn sent_folder(session: &mut fetch::Session) -> Result<(String, u32, u32)> {
    let folder = fetch::special_folder(session, "Sent")?;
    // EXAMINE opens the folder read-only.
    let info = session.examine(&folder)?;
    let validity = info.uid_validity.ok_or("mail server did not report UIDVALIDITY")?;
    Ok((folder, validity, info.uid_next.ok_or("mail server did not report UIDNEXT")?.saturating_sub(1)))
}

/// The numbers of the Sent mails that went to a `sent_to` address: from the `since` date on, or else (real time)
/// the ones above `after`, the newest mail number when the engine first looked.
fn matching(session: &mut fetch::Session, mb: &Mailbox, after: u32) -> Result<BTreeSet<u32>> {
    // Real time: above the start mark, and only recent mails (an old mail put back into the folder is not new).
    let range = if mb.since.is_some() { String::new() } else { format!("UID {}:*", after + 1) };
    let since = fetch::search_since(mb, fetch::unix_now());
    let mut uids = BTreeSet::new();
    // shortcut: with `since` the whole folder is searched every cycle, fine for tens of thousands of mails
    for address in &mb.sent_to {
        for field in ["TO", "CC", "BCC"] {
            let query = format!("{range}{since} {field} \"{}\"", address.trim_start_matches('@'));
            uids.extend(session.uid_search(query.trim_start())?);
        }
    }
    // "n:*" always returns the newest mail, even one older than n.
    uids.retain(|uid| mb.since.is_some() || *uid > after);
    Ok(uids)
}

/// Logs in and reports what the step would work on, without reading or sending any mail.
pub fn check(mb: &Mailbox) -> Result<String> {
    let mut session = fetch::connect(mb)?;
    // A mailbox without a `sent_to` list only saves its Inbox categories.
    let sent = if mb.sent_to.is_empty() {
        "not read (no `sent_to` list)".to_string()
    } else {
        let (folder, _, newest) = sent_folder(&mut session)?;
        match mb.since.as_deref() {
            Some(since) => format!("{folder}, {} mail(s) to the `sent_to` addresses since {since}", matching(&mut session, mb, newest)?.len()),
            None => format!("{folder}, real time: the mails sent from the engine's first start on"),
        }
    };
    session.logout().ok();
    let names: Vec<&str> = mb.categories.iter().map(|c| c.name.as_str()).collect();
    Ok(format!("login OK, Sent folder: {sent}, Inbox categories: {}", if names.is_empty() { "none".to_string() } else { names.join(", ") }))
}

/// The mails to send now: the ones not done yet, newest first, a cycle's worth.
/// Newest first, so a mail sent today reaches the API at once even while older ones are still going.
fn pick(matching: &BTreeSet<u32>, done: &BTreeSet<u32>) -> Vec<u32> {
    matching.iter().rev().filter(|uid| !done.contains(uid)).take(PER_CYCLE).copied().collect()
}

/// "YYYY-MM-DD HH:MM:SS" on the office clock.
// shortcut: the office is in India (+05:30), as in fetch::clock
fn office_time(unix: i64) -> String {
    let t = mail_parser::DateTime::from_timestamp(unix + 19_800);
    format!("{:04}-{:02}-{:02} {:02}:{:02}:{:02}", t.year, t.month, t.day, t.hour, t.minute, t.second)
}

/// The mail as the API gets it. README "Laser Power: sent mails to a POST API" shows this shape to the API's builder.
fn payload(mailbox: &str, folder: &str, gmail_thread: Option<&str>, mail: &Parsed) -> Value {
    json!({
        "mailbox": mailbox,
        "folder": folder,
        "message_id": mail.message_id,
        // Gmail's own thread id when the server gives it: the same id the sales side and the GTP feed use.
        "thread_id": gmail_thread.or(mail.thread_id.as_deref()),
        "in_reply_to": mail.in_reply_to,
        "from": mail.sender,
        "to": mail.to,
        "cc": mail.cc,
        "bcc": mail.bcc,
        "subject": mail.subject,
        "date": mail.sent_at.map(office_time),
        "body_text": mail.body_text,
        "body_html": mail.body_html,
        "files": mail.attachments.iter().map(|file| json!({
            "name": file.filename,
            "content_type": file.content_type,
            "size": file.data.len(),
            "inline": file.is_inline,
            "content_base64": base64::engine::general_purpose::STANDARD.encode(&file.data),
        })).collect::<Vec<_>>(),
    })
}

#[derive(Debug, PartialEq)]
enum Outcome {
    Sent,
    /// The API will not take this mail (bad or too large); asking again would give the same answer.
    Refused(String),
    /// The key, the address, the network or the service is the problem: every mail waits for the next cycle.
    Wait(String),
}

/// What the API's answer means for the mail.
fn outcome(status: u16, body: &str) -> Outcome {
    let said: String = body.chars().take(200).collect();
    match status {
        200..=299 => Outcome::Sent,
        400 | 413 | 422 => Outcome::Refused(format!("the API refused it ({status}): {said}")),
        _ => Outcome::Wait(format!("the API answered {status}: {said}")),
    }
}

fn post(agent: &ureq::Agent, cfg: &Laserpower, key: &str, body: &Value) -> Outcome {
    match agent.post(&cfg.post_url).header("x-api-key", key).send_json(body) {
        Ok(mut response) => outcome(response.status().as_u16(), &response.body_mut().read_to_string().unwrap_or_default()),
        Err(e) => Outcome::Wait(format!("the API could not be reached: {e}")),
    }
}

/// One cycle on a Laser Power mailbox: the Inbox step when the mailbox has categories, the Sent step when it has a
/// `sent_to` list and config.toml has the `[laserpower]` block. Each mailbox uses only its own lists.
/// Returns how many mails were saved from the Inbox or sent. Reads the mailbox read-only.
pub fn run(api: Option<&Laserpower>, queue: Option<&Whatsapp>, mb: &Mailbox, db: &mut postgres::Client) -> Result<usize> {
    let api = api.filter(|_| !mb.sent_to.is_empty());
    if api.is_none() && mb.categories.is_empty() {
        return Ok(0);
    }
    let mut session = fetch::connect(mb)?;
    let saved = if mb.categories.is_empty() { Ok(0) } else { inbox(&mut session, mb, db) };
    // After the Inbox step, so a mail saved in this cycle is told in this cycle. Not counted in the result.
    let told = queue.map_or(Ok(0), |queue| tell(queue, mb, db));
    let sent = api.map_or(Ok(0), |api| relay(api, &mut session, mb, db));
    session.logout().ok();
    // A failure in one step does not stop the others; all are reported.
    let steps = [saved, told.map(|_| 0), sent];
    let errors: Vec<String> = steps.iter().filter_map(|step| step.as_ref().err().map(|e| e.to_string())).collect();
    if errors.is_empty() { Ok(steps.into_iter().flatten().sum()) } else { Err(errors.join("; ").into()) }
}

/// The WhatsApp step: one message on the messaging queue for every saved mail of a category with a `whatsapp` part
/// that was not told yet. Returns how many went.
fn tell(queue: &Whatsapp, mb: &Mailbox, db: &mut postgres::Client) -> Result<usize> {
    let mut told = 0;
    for (category, to) in mb.categories.iter().filter_map(|c| Some((c, c.whatsapp.as_ref()?))) {
        let waiting = db::to_tell(db, &mb.address, &category.name)?;
        if waiting.is_empty() {
            continue;
        }
        let url = std::env::var(&queue.queue_url_env).map_err(|_| format!("{} is not set (put it in .env)", queue.queue_url_env))?;
        let agent = http_agent();
        for mail in waiting {
            whatsapp::publish(&agent, &url, &whatsapp::message(&category.name, to, &mail))?;
            // shortcut: if this mark cannot be saved the message goes on the queue again next cycle, with the same id,
            // and the notification service drops a repeated id
            db::told(db, mail.id)?;
            println!("    [mail {}] WhatsApp message on the queue, {} from {} to {}: {}", mail.id, category.name, to.sender, to.to, mail.subject.as_deref().unwrap_or("(no subject)"));
            told += 1;
        }
    }
    Ok(told)
}

fn http_agent() -> ureq::Agent {
    ureq::Agent::new_with_config(
        ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(300)))
            // Keep the response body of an error status, it says what was wrong.
            .http_status_as_error(false)
            .tls_config(ureq::tls::TlsConfig::builder().provider(ureq::tls::TlsProvider::NativeTls).build())
            .build(),
    )
}

/// The Sent step: saves and sends the mails that are not sent yet, and returns how many went.
fn relay(cfg: &Laserpower, session: &mut fetch::Session, mb: &Mailbox, db: &mut postgres::Client) -> Result<usize> {
    let key = std::env::var(&cfg.api_key_env).map_err(|_| format!("{} is not set (put it in .env)", cfg.api_key_env))?;
    let (folder, uidvalidity, newest) = sent_folder(session)?;
    // Real time (no `since`): the newest Sent mail at the first look is the start mark; only later mails are sent.
    let after = match db::last_uid(db, &mb.address, &folder, uidvalidity)? {
        Some(mark) => mark,
        None => {
            db::set_last_uid(db, &mb.address, &folder, uidvalidity, newest)?;
            newest
        }
    };
    let matching = matching(session, mb, after)?;
    let at = SentFolder { mailbox: &mb.address, folder: &folder, uidvalidity };
    // A mail that already killed the engine three times is set aside, so the others are sent.
    for uid in db::relay_give_up(db, &at)? {
        println!("    mail number {uid} of {folder}: not sent to the API, the engine failed on it 3 times, it needs a person");
    }
    let todo = pick(&matching, &db::relay_done(db, &at)?.into_iter().collect());
    if todo.is_empty() {
        return Ok(0);
    }
    println!("[{}] {} {folder}: {} mail(s) to send to the API", fetch::now(), mb.address, todo.len());
    let threads = if fetch::has_gmail_ids(session)? { fetch::fetch_gmail_thread_ids(mb, &folder, &todo.iter().copied().collect())? } else { Default::default() };
    let agent = http_agent();
    let mut sent = 0;
    for uid in todo {
        if db::relay_bytes_last_day(db, &mb.address)? >= MAX_BYTES_PER_DAY {
            println!("    the rest wait: {} MB were downloaded in the last 24 hours, the limit that keeps the mailbox clear of Google's block", MAX_BYTES_PER_DAY / 1_000_000);
            break;
        }
        // Counted before the mail is read, so a mail that kills the program is set aside after three tries.
        db::relay_try(db, &at, uid)?;
        // BODY.PEEK does not mark the mail as read.
        let fetched = session.uid_fetch(uid.to_string(), "(UID BODY.PEEK[])")?;
        let raw = fetched.iter().find_map(|f| f.body()).unwrap_or_default();
        let Some(mut mail) = fetch::parse(raw) else {
            db::relay_note(db, &at, uid, raw.len(), Some("could not be read as a mail"), None, None)?;
            println!("    mail number {uid}: could not be read as a mail, not sent");
            continue;
        };
        // The server's search matches loosely, so check the real addresses here.
        if !mail.to.iter().chain(&mail.cc).chain(&mail.bcc).any(|address| fetch::sender_allowed(address, &mb.sent_to)) {
            db::relay_note(db, &at, uid, raw.len(), Some("not sent: it did not go to a `sent_to` address"), mail.message_id.as_deref(), mail.subject.as_deref())?;
            continue;
        }
        // Gmail's own thread id when the server gives it, in the database and for the API.
        mail.thread_id = threads.get(&uid).cloned().or(mail.thread_id);
        // Kept in the database before the sending, so it is there whatever the API answers. Never saved twice.
        if let Some(new) = db::save(db, &mb.address, &folder, &mail, raw, Some(SENT_CATEGORY))? {
            println!("    {}  saved as mail {}, {SENT_CATEGORY} | {}", when(&mail), new.id, mail.subject.as_deref().unwrap_or("(no subject)"));
            new.files.iter().for_each(|file| println!("        {file}"));
        }
        let line = |what: &str| println!("    {}  {what} | {}", when(&mail), mail.subject.as_deref().unwrap_or("(no subject)"));
        let body = payload(&mb.address, &folder, threads.get(&uid).map(String::as_str), &mail);
        match post(&agent, cfg, &key, &body) {
            Outcome::Sent => {
                // shortcut: if this note cannot be saved the mail is sent again next cycle, so the API must take
                // the same message_id twice; note before sending if the API ever cannot
                db::relay_note(db, &at, uid, raw.len(), Some("sent"), mail.message_id.as_deref(), mail.subject.as_deref())?;
                line("sent to the API");
                sent += 1;
            }
            Outcome::Refused(why) => {
                db::relay_note(db, &at, uid, raw.len(), Some(&why), mail.message_id.as_deref(), mail.subject.as_deref())?;
                line(&format!("not sent and not tried again, {why}"));
            }
            Outcome::Wait(why) => {
                let waits = db::relay_note(db, &at, uid, raw.len(), None, mail.message_id.as_deref(), mail.subject.as_deref())?;
                if waits < MAX_WAITS {
                    return Err(format!("{sent} mail(s) sent to the API, the rest wait: {why} (mail number {uid}: wait {waits} of {MAX_WAITS}, tried again in 30 minutes)").into());
                }
                let why = format!("the API answered \"wait\" {waits} times, the last: {why}");
                db::relay_note(db, &at, uid, raw.len(), Some(&why), mail.message_id.as_deref(), mail.subject.as_deref())?;
                line(&format!("not sent and not tried again, it needs a person: {why}"));
            }
        }
    }
    Ok(sent)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mail_as_the_api_gets_it() {
        // "JVBERi0xLjQK" is "%PDF-1.4\n".
        let raw = b"From: Puja <Puja@Us.com>\r\nTo: entry@gmail.com, Enquiry <enquiry@us.com>\r\nCc: boss@us.com\r\n\
            Subject: Fwd: Enquiry for cable\r\nMessage-ID: <m1@us.com>\r\nDate: Thu, 10 Dec 2026 10:30:05 +0530\r\n\
            MIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=\"XX\"\r\n\r\n\
            --XX\r\nContent-Type: text/plain\r\n\r\nplease enter\r\n\
            --XX\r\nContent-Type: application/pdf; name=\"q.pdf\"\r\nContent-Disposition: attachment; filename=\"q.pdf\"\r\n\
            Content-Transfer-Encoding: base64\r\n\r\nJVBERi0xLjQK\r\n--XX--\r\n";
        let mail = fetch::parse(raw).unwrap();
        let sent = payload("puja@us.com", "[Gmail]/Sent Mail", Some("19b2c3"), &mail);
        assert_eq!(sent["mailbox"], "puja@us.com");
        assert_eq!(sent["folder"], "[Gmail]/Sent Mail");
        assert_eq!((&sent["message_id"], &sent["thread_id"], &sent["in_reply_to"]), (&json!("m1@us.com"), &json!("19b2c3"), &Value::Null));
        assert_eq!(sent["from"], "puja@us.com");
        assert_eq!((&sent["to"], &sent["cc"], &sent["bcc"]), (&json!(["entry@gmail.com", "enquiry@us.com"]), &json!(["boss@us.com"]), &json!([])));
        assert_eq!(sent["subject"], "Fwd: Enquiry for cable");
        // India time, as the mail itself says.
        assert_eq!(sent["date"], "2026-12-10 10:30:05");
        assert_eq!(sent["body_text"].as_str().map(str::trim), Some("please enter"));
        assert_eq!(sent["files"], json!([{ "name": "q.pdf", "content_type": "application/pdf", "size": 9, "inline": false, "content_base64": "JVBERi0xLjQK" }]));
        // Without Gmail's thread id the one worked out from the mail's own headers is given.
        assert_eq!(payload("puja@us.com", "Sent", None, &mail)["thread_id"], "m1@us.com");
    }

    #[test]
    fn category_by_the_words_of_the_subject() {
        let list: Vec<Category> = [("reverse_auction", vec!["RA", "Reverse Auction", "Auction"]), ("tender_clarification", vec!["Clarification", "Required document"])]
            .into_iter()
            .map(|(name, words)| Category { name: name.into(), words: words.into_iter().map(String::from).collect(), not_from: vec!["SuperProcure".into()], whatsapp: None })
            .collect();
        let of = |subject: &str| category(&list, subject, "Brpl.Eauction@reliancegroupindia.com");
        // Real subjects of the mailbox.
        assert_eq!(of("REVERSE AUCTION for Award of work for RATE CONTRACT FOR SUPPLY OF CABLE"), Some("reverse_auction"));
        assert_eq!(of("Auction:4000003233-TRG_AUC_SUPP_1.1KV_2Cx25Sqmm_Cbl"), Some("reverse_auction"));
        assert_eq!(of("Laser Power & Infra Pvt Ltd : Auction Start Notification"), Some("reverse_auction"));
        // The same subject from a sender the category leaves out (transport notices): no category, so it is not saved.
        for sender in ["noreply@alerts.superprocure.com", "noreply@alerts2.superprocure.com"] {
            assert_eq!(category(&list, "Laser Power & Infra Pvt Ltd : Auction Start Notification", sender), None);
        }
        assert_eq!(of("Fwd: Clarification for procurement of 1.1 kV Aux Power & Control Cables"), Some("tender_clarification"));
        assert_eq!(of("Re: Required  document for procurement of 1.1 kV Aux Power"), Some("tender_clarification"));
        // Whole words only, capitals do not matter.
        assert_eq!(of("Fwd: ra-2 for bid 8322783"), Some("reverse_auction"));
        assert_eq!(of("Rate Contract for supply of different size of AB Cable"), None);
        assert_eq!(of("Mail from Brpl Eauction"), None);
        assert_eq!(of("Document required"), None);
        assert_eq!(of(""), None);
        // A subject that fits two categories gets the first one of the list.
        assert_eq!(of("Clarification on the reverse auction"), Some("reverse_auction"));
    }

    #[test]
    fn newest_first_and_never_twice() {
        let matching: BTreeSet<u32> = (1..=40).collect();
        let done: BTreeSet<u32> = [40, 38, 5].into();
        let todo = pick(&matching, &done);
        assert_eq!(todo.len(), PER_CYCLE);
        assert_eq!(todo[..3], [39, 37, 36]);
        assert!(!todo.contains(&5));
        assert!(pick(&matching, &matching).is_empty());
    }

    #[test]
    fn what_the_api_answer_means() {
        assert_eq!(outcome(200, ""), Outcome::Sent);
        assert_eq!(outcome(201, "{\"ok\":true}"), Outcome::Sent);
        // This mail is the problem: it is noted and not tried again.
        for status in [400, 413, 422] {
            assert!(matches!(outcome(status, "too large"), Outcome::Refused(why) if why.contains("too large") && why.contains(&status.to_string())));
        }
        // The key, the address or the service is the problem: the mail waits.
        for status in [401, 403, 404, 429, 500, 502, 503] {
            assert!(matches!(outcome(status, "down"), Outcome::Wait(_)), "{status}");
        }
        // A long error page does not flood the log.
        assert!(matches!(outcome(500, &"x".repeat(5000)), Outcome::Wait(why) if why.len() < 300));
    }
}
