//! The work on a Laser Power mailbox (flow "laserpower" in config.toml): every mail in its Sent folder that went to
//! one of the `sent_to` addresses is given to a POST API, with its files. The mail itself is never saved; only a
//! note that it was sent is kept (table `relayed`). These mails never go to the sales register step (src/gmail)
//! and never leave through the GTP feed.

use crate::config::{Laserpower, Mailbox};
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

/// The Sent folder, its numbering, and the numbers of its mails that went to a `sent_to` address since the start date.
fn matching(session: &mut fetch::Session, mb: &Mailbox) -> Result<(String, u32, BTreeSet<u32>)> {
    let folder = fetch::special_folder(session, "Sent")?;
    // EXAMINE opens the folder read-only.
    let validity = session.examine(&folder)?.uid_validity.ok_or("mail server did not report UIDVALIDITY")?;
    // config::load already checked that a Laser Power mailbox has a good date.
    let since = mb.since.as_deref().and_then(crate::config::imap_date).ok_or("since date is missing")?;
    let mut uids = BTreeSet::new();
    // shortcut: the whole folder is searched every cycle, fine for tens of thousands of mails;
    // search only above the last number seen if a cycle ever gets slow
    for address in &mb.sent_to {
        for field in ["TO", "CC", "BCC"] {
            uids.extend(session.uid_search(format!("{field} \"{}\" SINCE {since}", address.trim_start_matches('@')))?);
        }
    }
    Ok((folder, validity, uids))
}

/// Logs in and reports what the step would work on, without reading or sending any mail.
pub fn check(mb: &Mailbox) -> Result<String> {
    let mut session = fetch::connect(mb)?;
    let (folder, _, uids) = matching(&mut session, mb)?;
    session.logout().ok();
    Ok(format!("login OK, Sent folder: {folder}, {} mail(s) to the `sent_to` addresses since {}", uids.len(), mb.since.as_deref().unwrap_or("")))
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

/// Sends the mails of one mailbox that are not sent yet, and returns how many went. Reads the mailbox read-only.
pub fn run(cfg: &Laserpower, mb: &Mailbox, db: &mut postgres::Client) -> Result<usize> {
    let key = std::env::var(&cfg.api_key_env).map_err(|_| format!("{} is not set (put it in .env)", cfg.api_key_env))?;
    let mut session = fetch::connect(mb)?;
    let (folder, uidvalidity, matching) = matching(&mut session, mb)?;
    let at = SentFolder { mailbox: &mb.address, folder: &folder, uidvalidity };
    // A mail that already killed the engine three times is set aside, so the others are sent.
    for uid in db::relay_give_up(db, &at)? {
        println!("    mail number {uid} of {folder}: not sent to the API, the engine failed on it 3 times, it needs a person");
    }
    let todo = pick(&matching, &db::relay_done(db, &at)?.into_iter().collect());
    if todo.is_empty() {
        session.logout().ok();
        return Ok(0);
    }
    println!("[{}] {} {folder}: {} mail(s) to send to the API", fetch::now(), mb.address, todo.len());
    let threads = if fetch::has_gmail_ids(&mut session)? { fetch::fetch_gmail_thread_ids(mb, &folder, &todo.iter().copied().collect())? } else { Default::default() };
    let agent = ureq::Agent::new_with_config(
        ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(300)))
            // Keep the response body of an error status, it says what was wrong.
            .http_status_as_error(false)
            .tls_config(ureq::tls::TlsConfig::builder().provider(ureq::tls::TlsProvider::NativeTls).build())
            .build(),
    );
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
        let Some(mail) = fetch::parse(raw) else {
            db::relay_note(db, &at, uid, raw.len(), Some("could not be read as a mail"), None, None)?;
            println!("    mail number {uid}: could not be read as a mail, not sent");
            continue;
        };
        // The server's search matches loosely, so check the real addresses here.
        if !mail.to.iter().chain(&mail.cc).chain(&mail.bcc).any(|address| fetch::sender_allowed(address, &mb.sent_to)) {
            db::relay_note(db, &at, uid, raw.len(), Some("not sent: it did not go to a `sent_to` address"), mail.message_id.as_deref(), mail.subject.as_deref())?;
            continue;
        }
        let line = |what: &str| println!("    {}  {what} | {}", mail.sent_at.map_or(String::from("(no time) "), fetch::clock), mail.subject.as_deref().unwrap_or("(no subject)"));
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
                db::relay_note(db, &at, uid, raw.len(), None, mail.message_id.as_deref(), mail.subject.as_deref())?;
                session.logout().ok();
                return Err(format!("{sent} mail(s) sent to the API, the rest wait: {why}").into());
            }
        }
    }
    session.logout().ok();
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
