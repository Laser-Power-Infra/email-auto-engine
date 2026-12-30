//! A register row held because its party is not in the Party Name list (`[smartsheet] ask_party_cc`). The engine asks
//! once, by a reply on the mail's thread to the person who forwarded it, with `ask_party_cc` in Cc. Someone opens the
//! party in Smartsheet and answers on that thread; the engine then reads the list fresh, finds the party named in the
//! answer, and puts the row in line for the write step. The answer itself is never taken for a new enquiry.

use crate::config::Config;
use crate::db::{self, Answer};
use crate::gmail::analyse::{self, CallError};
use crate::gmail::sheet::{self, squash};
use base64::Engine;
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::net::TcpStream;
use std::time::Duration;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

/// Flow 1, to the person who forwarded the enquiry (Cc `ask_party_cc`). Change the wording here.
const ASK_FORWARDER: &str = "Dear Sir/Madam,\r\n\r\nPlease arrange to open a party code for this trailing mail enquiry, \
as the party is not available in our system.\r\n\r\n";
/// Flow 2, a new party that came through a shared inbox (`new_party_via`), only to `ask_new_party_to`.
const ASK_NEW_PARTY: &str = "Dear Sir,\r\n\r\nWith reference to the trailing email enquiry, the party is currently not available in our \
system. However, as this is a new party, kindly allocate the enquiry to one of our account holders for further processing.\r\n\r\n";
const SIGNATURE: &str = "\r\nRegards,\r\nEnquiry Engine\r\n";
/// Most characters of the forwarded mail's text in the plain-text copy of the question.
const TRAIL_CHARS: usize = 20_000;

/// The flow's wording and what the mail says about the customer (flow 1 also the closest names of the list).
fn question(row: &Value, new_party: bool) -> (&'static str, Vec<(&'static str, String)>) {
    let enquiry = &row["enquiry"];
    let problem = row["problems"].as_array().into_iter().flatten().filter_map(Value::as_str).find(|p| p.starts_with("party not in the list"));
    let written = problem.and_then(|p| p.strip_prefix("party not in the list: ")).unwrap_or("");
    let (written, closest) = written.split_once("; closest: ").unwrap_or((written, ""));
    let mut details = vec![("Party as written", written.to_string()), ("Email", enquiry["email"].as_str().unwrap_or("NA").to_string())];
    if let Some(subject) = enquiry["subject"].as_str() {
        details.push(("Subject", squash(subject)));
    }
    if !closest.is_empty() && !new_party {
        details.push(("Closest names in our list", closest.to_string()));
    }
    (if new_party { ASK_NEW_PARTY } else { ASK_FORWARDER }, details)
}

/// A file of the forwarded mail, sent again as received; `cid` names a picture shown inside its body.
struct File {
    name: String,
    ctype: String,
    cid: Option<String>,
    inline: bool,
    data: Vec<u8>,
}

/// The forwarded mail as the question carries it: Gmail's header block, its HTML body, its files, and how many
/// files were left out because they were too big to send again.
#[derive(Default)]
struct Forwarded {
    header: Vec<(&'static str, String)>,
    html: String,
    files: Vec<File>,
    left_out: usize,
}

/// Most bytes of files sent again: base64 makes them a third bigger, and Gmail takes 25 MB in all.
const FILES_BYTES: usize = 18_000_000;

/// Reads the mail as received. `date` is when it was sent, as the office reads it. `saved` are its files as
/// db::attachments gives them, for a file the stored mail no longer holds (it is on Drive).
fn forwarded(raw: &[u8], date: &str, saved: &[crate::fetch::Attachment]) -> Forwarded {
    let Some(msg) = mail_parser::MessageParser::default().parse(raw) else { return Forwarded::default() };
    let people = |list: Option<mail_parser::AddressList>| {
        list.into_iter()
            .flat_map(|l| {
                l.mailboxes()
                    .map(|m| match (m.name(), m.address()) {
                        (Some(name), Some(address)) => format!("{name} <{address}>"),
                        (name, address) => address.or(name).unwrap_or_default().to_string(),
                    })
                    .collect::<Vec<_>>()
            })
            .collect::<Vec<_>>()
            .join(", ")
    };
    let mut header = vec![("From", people(msg.from())), ("Date", date.to_string()), ("Subject", squash(msg.subject().unwrap_or("")))];
    header.push(("To", people(msg.to())));
    let cc = people(msg.cc());
    if !cc.is_empty() {
        header.push(("Cc", cc));
    }
    // The same files the engine saves (fetch::parse): attachments, and pictures placed inside the body.
    // shortcut: a mail attached to the mail goes again whole and its own files once more; rare, fix when seen
    let mut files: Vec<File> = msg
        .parts()
        .filter(|p| p.is_attachment() || ((p.in_text_body() || p.in_html_body()) && !p.is_text()))
        .enumerate()
        .map(|(n, part)| File {
            name: part.attachment_name().map(String::from).unwrap_or_else(|| format!("file{}", n + 1)),
            ctype: part
                .content_type()
                .map(|c| format!("{}/{}", c.ctype(), c.subtype().unwrap_or("octet-stream")))
                .filter(|c| c.chars().all(|ch| ch.is_ascii_graphic()))
                .unwrap_or_else(|| "application/octet-stream".into()),
            cid: part.content_id().map(|id| id.trim_matches(['<', '>']).to_string()),
            inline: false,
            data: part.decoded().into_owned(),
        })
        .map(|mut file| {
            // shortcut: found by its name; a file without a name stays empty and is left out below
            if file.data.is_empty() {
                file.data = saved.iter().find(|s| s.filename.as_deref() == Some(file.name.as_str())).map(|s| s.data.clone()).unwrap_or_default();
            }
            file
        })
        .filter(|file| !file.data.is_empty())
        .collect();
    let html = inner_body(&msg.body_html(0).unwrap_or_default()).to_string();
    // A picture the body shows (`cid:` in its HTML) goes next to the HTML; any other file is an attachment.
    for file in &mut files {
        file.inline = file.cid.as_ref().is_some_and(|cid| html.contains(&format!("cid:{cid}")));
    }
    let mut left_out = 0;
    if files.iter().map(|f| f.data.len()).sum::<usize>() > FILES_BYTES {
        left_out = files.len();
        files.clear();
    }
    Forwarded { header, html, files, left_out }
}

/// What is between <body> and </body>, so the mail's own page does not sit inside ours.
// shortcut: the mail's <style> in <head> is dropped, as Gmail does when it forwards
fn inner_body(html: &str) -> &str {
    let lower = html.to_ascii_lowercase();
    let start = lower.find("<body").and_then(|at| lower[at..].find('>').map(|end| at + end + 1)).unwrap_or(0);
    let end = lower.rfind("</body>").filter(|end| *end >= start).unwrap_or(html.len());
    &html[start..end]
}

fn escaped(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

fn left_out_note(count: usize) -> String {
    format!("The {count} file(s) of this mail are too big to send again; they are in the original mail.")
}

/// The question as plain text, for mail programs that show no HTML: our part, then the forwarded mail's text.
fn question_text(row: &Value, new_party: bool, mail: &Forwarded, body: &str) -> String {
    let (wording, details) = question(row, new_party);
    let mut text = wording.to_string();
    for (label, value) in details {
        text += &format!("{label}: {value}\r\n");
    }
    if mail.left_out > 0 {
        text += &format!("\r\n{}\r\n", left_out_note(mail.left_out));
    }
    text += SIGNATURE;
    text += "\r\n---------- Forwarded message ---------\r\n";
    for (label, value) in &mail.header {
        text += &format!("{label}: {value}\r\n");
    }
    text += "\r\n";
    text += &body.chars().take(TRAIL_CHARS).collect::<String>();
    text
}

/// The question as Gmail shows it: our part, then the forwarded mail with its own formatting.
fn question_html(row: &Value, new_party: bool, mail: &Forwarded) -> String {
    let (wording, details) = question(row, new_party);
    let mut html = String::from("<div dir=\"ltr\">");
    for paragraph in wording.split("\r\n\r\n").filter(|p| !p.trim().is_empty()) {
        html += &format!("<p>{}</p>", escaped(paragraph));
    }
    html += "<ul>";
    for (label, value) in details {
        html += &format!("<li><b>{label}:</b> {}</li>", escaped(&value));
    }
    html += "</ul>";
    if mail.left_out > 0 {
        html += &format!("<p>{}</p>", left_out_note(mail.left_out));
    }
    html += "<p>Regards,<br>Enquiry Engine</p></div><br><div class=\"gmail_quote\"><div dir=\"ltr\" class=\"gmail_attr\">---------- Forwarded message ---------<br>";
    for (label, value) in &mail.header {
        html += &format!("{label}: {}<br>", escaped(value));
    }
    html + "</div><br><br>" + &mail.html + "</div>"
}

/// Flow 2: the enquiry came in through one of the shared inboxes, so the party is new to everyone: a mail of the
/// forwarded chain is from one of them, or was sent to one of them (To or Cc).
fn via_shared_inbox(body: &str, via: &[String]) -> bool {
    let chain = crate::gmail::rules::forwards(&crate::gmail::rules::unquote(body));
    chain.iter().any(|forward| {
        via.iter().any(|inbox| inbox.eq_ignore_ascii_case(&forward.email) || forward.to.contains(&inbox.to_ascii_lowercase()))
    })
}

/// "=?UTF-8?B?...?=" for a header that may hold any character.
fn encoded(text: &str) -> String {
    format!("=?UTF-8?B?{}?=", base64::engine::general_purpose::STANDARD.encode(squash(text)))
}

/// One MIME part, base64 lines. Base64 lines never start with a dot, so SMTP needs no escaping.
fn part(boundary: &str, headers: &str, data: &[u8]) -> String {
    let mut text = format!("--{boundary}\r\n{headers}Content-Transfer-Encoding: base64\r\n\r\n");
    for line in base64::engine::general_purpose::STANDARD.encode(data).as_bytes().chunks(76) {
        text += std::str::from_utf8(line).unwrap_or_default();
        text += "\r\n";
    }
    text
}

fn file_part(boundary: &str, file: &File) -> String {
    let name = if file.name.is_ascii() { file.name.replace(|c: char| c == '"' || c.is_ascii_control(), "") } else { encoded(&file.name) };
    let mut headers = format!("Content-Type: {}; name=\"{name}\"\r\n", file.ctype);
    headers += &format!("Content-Disposition: {}; filename=\"{name}\"\r\n", if file.inline { "inline" } else { "attachment" });
    if let Some(cid) = file.cid.as_deref().filter(|cid| cid.chars().all(|c| c.is_ascii_graphic())) {
        headers += &format!("Content-ID: <{cid}>\r\n");
    }
    part(boundary, &headers, &file.data)
}

/// The reply mail, as SMTP sends it: text and HTML, the pictures the HTML shows, then the attachments.
#[allow(clippy::too_many_arguments)]
fn message(from: &str, to: &str, cc: Option<&str>, subject: &str, in_reply_to: Option<&str>, message_id: &str, date: &str, text: &str, html: &str, files: &[File]) -> String {
    let subject = if subject.trim().to_ascii_lowercase().starts_with("re:") { squash(subject) } else { format!("Re: {}", squash(subject)) };
    let mut mail = format!("From: Enquiry Engine <{from}>\r\nTo: <{to}>\r\n");
    if let Some(cc) = cc {
        mail += &format!("Cc: <{cc}>\r\n");
    }
    mail += &format!("Subject: {}\r\nDate: {date}\r\nMessage-ID: <{message_id}>\r\n", encoded(&subject));
    if let Some(id) = in_reply_to {
        mail += &format!("In-Reply-To: <{id}>\r\nReferences: <{id}>\r\n");
    }
    // "=_" cannot occur in base64 text, so no part's content can hold a boundary line.
    let [mixed, related, alternative] = ["mixed", "related", "alternative"].map(|kind| format!("=_{kind}_{message_id}"));
    mail += &format!("MIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=\"{mixed}\"\r\n\r\n");
    mail += &format!("--{mixed}\r\nContent-Type: multipart/related; boundary=\"{related}\"\r\n\r\n");
    mail += &format!("--{related}\r\nContent-Type: multipart/alternative; boundary=\"{alternative}\"\r\n\r\n");
    mail += &part(&alternative, "Content-Type: text/plain; charset=utf-8\r\n", text.as_bytes());
    mail += &part(&alternative, "Content-Type: text/html; charset=utf-8\r\n", html.as_bytes());
    mail += &format!("--{alternative}--\r\n");
    for file in files.iter().filter(|f| f.inline) {
        mail += &file_part(&related, file);
    }
    mail += &format!("--{related}--\r\n");
    for file in files.iter().filter(|f| !f.inline) {
        mail += &file_part(&mixed, file);
    }
    mail + &format!("--{mixed}--\r\n")
}

/// One SMTP answer (all its lines); an error unless it starts with `code`.
fn expect(conn: &mut BufReader<native_tls::TlsStream<TcpStream>>, code: &str) -> Result<()> {
    let mut said = String::new();
    loop {
        let mut line = String::new();
        if conn.read_line(&mut line)? == 0 {
            return Err(format!("the mail server closed the connection ({})", said.trim()).into());
        }
        said += &line;
        // "250-..." goes on, "250 ..." is the last line.
        if line.as_bytes().get(3) != Some(&b'-') {
            break;
        }
    }
    if said.starts_with(code) { Ok(()) } else { Err(format!("the mail server answered: {}", said.trim()).into()) }
}

/// Sends `mail` from `user` to `to` over SMTP with TLS (port 465), logged in with the mailbox's app password.
// shortcut: no retry of a temporary refusal; the question is tried again next cycle
fn send(host: &str, user: &str, password: &str, to: &[&str], mail: &str) -> Result<()> {
    let tcp = TcpStream::connect((host, 465))?;
    tcp.set_read_timeout(Some(Duration::from_secs(60)))?;
    tcp.set_write_timeout(Some(Duration::from_secs(60)))?;
    let mut conn = BufReader::new(native_tls::TlsConnector::new()?.connect(host, tcp)?);
    let say = |conn: &mut BufReader<native_tls::TlsStream<TcpStream>>, line: &str, code: &str| -> Result<()> {
        conn.get_mut().write_all(format!("{line}\r\n").as_bytes())?;
        expect(conn, code)
    };
    expect(&mut conn, "220")?;
    say(&mut conn, "EHLO enquiry-engine", "250")?;
    let login = base64::engine::general_purpose::STANDARD.encode(format!("\0{user}\0{password}"));
    say(&mut conn, &format!("AUTH PLAIN {login}"), "235").map_err(|e| format!("login as {user}: {e}"))?;
    say(&mut conn, &format!("MAIL FROM:<{user}>"), "250")?;
    for address in to {
        say(&mut conn, &format!("RCPT TO:<{address}>"), "25")?;
    }
    say(&mut conn, "DATA", "354")?;
    say(&mut conn, &format!("{mail}."), "250")?;
    let _ = say(&mut conn, "QUIT", "221");
    Ok(())
}

/// The reply's own text: the lines above the quoted mail.
fn own_text(body: &str) -> String {
    let quoted = |line: &str| {
        let line = line.trim();
        line.starts_with('>') || line.starts_with("From:") || line.starts_with("-----") || line.starts_with("________")
            || (line.starts_with("On ") && line.ends_with("wrote:")) || line.starts_with("Sent from")
    };
    body.lines().take_while(|line| !quoted(line)).collect::<Vec<_>>().join("\n")
}

/// Upper-case words of letters and digits, one space apart, with a space at each end.
fn words(text: &str) -> String {
    let plain: String = text.chars().map(|c| if c.is_alphanumeric() { c.to_ascii_uppercase() } else { ' ' }).collect();
    format!(" {} ", plain.split_whitespace().collect::<Vec<_>>().join(" "))
}

/// The longest name of the list written in the text, as whole words.
fn named(text: &str, parties: &[String]) -> Option<String> {
    let text = words(text);
    parties.iter().filter(|name| words(name).trim().len() >= 3 && text.contains(&words(name))).max_by_key(|name| words(name).len()).cloned()
}

/// Names of the list that share a longer word with the text, most shared first: what the LLM may pick from.
fn shortlist(text: &str, parties: &[String]) -> Vec<String> {
    let said = words(text);
    let said: Vec<&str> = said.split_whitespace().filter(|w| w.len() >= 4).collect();
    let mut scored: Vec<(usize, &String)> = parties
        .iter()
        .map(|name| (words(name).split_whitespace().filter(|w| said.contains(w)).count(), name))
        .filter(|(shared, _)| *shared > 0)
        .collect();
    scored.sort_by(|a, b| b.0.cmp(&a.0));
    scored.into_iter().take(30).map(|(_, name)| name.clone()).collect()
}

/// The row with its party: the party set, the Reference No made (a portal bid number stays), the party problem gone.
fn with_party(row: &str, party: &str, when: Option<&str>) -> Option<Value> {
    let mut row: Value = serde_json::from_str(row).ok()?;
    row["enquiry"]["party"] = party.into();
    if row["enquiry"]["reference_no"].as_str().is_none_or(str::is_empty) {
        row["enquiry"]["reference_no"] = sheet::reference_no(party, when?)?.into();
    }
    if let Some(problems) = row["problems"].as_array_mut() {
        problems.retain(|p| !p.as_str().is_some_and(|p| p.starts_with("party not in the list")));
    }
    Some(row)
}

/// Reads one answer: the party by rules, else by the LLM from a short list. Returns it, with the LLM's usage if asked.
fn party_of(answer: &Answer, parties: &[String], llm: Option<(&crate::config::Analysis, &str)>) -> Result<(Option<String>, Option<Value>)> {
    let text = own_text(answer.body_text.as_deref().unwrap_or(""));
    if let Some(name) = named(&text, parties) {
        return Ok((Some(name), None));
    }
    let candidates = shortlist(&text, parties);
    let Some((cfg, api_key)) = llm.filter(|_| !candidates.is_empty()) else { return Ok((None, None)) };
    let content = vec![json!({"type": "text", "text": format!(
        "A colleague was asked which party of the register this enquiry's customer is, and opened it in the list. Their reply:\n<reply>\n{text}\n</reply>\n\nParty candidates, one per line:\n{}",
        candidates.join("\n")
    )})];
    let response = match analyse::call(&analyse::http_agent(), api_key, &cfg.model, &analyse::request(cfg, &["party"], &candidates, content)) {
        Ok(response) => response,
        Err(CallError::Mail(e) | CallError::Service(e)) => return Err(format!("the LLM could not read the reply: {e}").into()),
    };
    let pick = analyse::read_response(&response).ok().and_then(|found| found["party_name"].as_str().map(String::from));
    Ok((pick.filter(|name| parties.contains(name)), Some(response["usage"].clone())))
}

/// First the answers that came in, then the questions still to send. Returns how many mails were dealt with.
pub fn run(cfg: &Config, db: &mut postgres::Client) -> Result<usize> {
    let Some(sheet) = cfg.smartsheet.as_ref() else { return Ok(0) };
    let Some(cc) = sheet.ask_party_cc.as_deref() else { return Ok(0) };
    let mut done = 0;

    let answers = db::party_answers(db)?;
    if !answers.is_empty() {
        // The list is read fresh now: the party was opened just before the answer.
        let register = sheet::register(&analyse::http_agent(), &analyse::secret(&sheet.token_env)?, sheet.enquiry_sheet)?;
        let api_key = cfg.analysis.as_ref().map(|a| analyse::secret(&a.api_key_env)).transpose()?;
        let llm = cfg.analysis.as_ref().zip(api_key.as_deref());
        for answer in answers {
            if !answer.open {
                // The party already came in an earlier mail of the trail.
                db::answered(db, answer.id, answer.asked, None, None)?;
                println!("[mail {}] one more mail on the party trail from {} (mail {}); the party is already known", answer.asked, answer.sender, answer.id);
                done += 1;
                continue;
            }
            let (party, usage) = party_of(&answer, &register.parties, llm)?;
            db::answered(db, answer.id, answer.asked, usage.map(|u| u.to_string()).as_deref(), llm.map(|(a, _)| a.model.as_str()))?;
            match party.and_then(|party| Some((with_party(&answer.row, &party, answer.when.as_deref())?, party))) {
                Some((row, party)) => {
                    db::party_found(db, answer.asked, &row.to_string())?;
                    println!("[mail {}] party {party} from the reply of {} (mail {}); entry form next", answer.asked, answer.sender, answer.id);
                }
                None => println!("[mail {}] reply from {} (mail {}), but no party of the list in it; waits for the next reply", answer.asked, answer.sender, answer.id),
            }
            done += 1;
        }
    }

    for mail in db::to_ask(db)? {
        let mb = cfg.mailbox.iter().find(|mb| mb.address == mail.mailbox).ok_or_else(|| format!("{} is not in config.toml", mail.mailbox))?;
        let password = analyse::secret(&mb.password_env)?;
        // shortcut: the SMTP server is the IMAP host's name with smtp. in front (Gmail: smtp.gmail.com)
        let host = mb.host.replacen("imap.", "smtp.", 1);
        let row: Value = serde_json::from_str(&mail.row)?;
        let (message_id, date) = stamp("party", mail.id, &mb.address)?;
        // Flow 2 (a new party through a shared inbox): only to the person who gives it to an account holder, no Cc.
        let new_party = sheet.ask_new_party_to.as_deref().filter(|_| via_shared_inbox(mail.body_text.as_deref().unwrap_or(""), &sheet.new_party_via));
        let (to, cc) = match new_party {
            Some(person) => (person, None),
            None => (mail.sender.as_str(), Some(cc).filter(|cc| !cc.eq_ignore_ascii_case(&mail.sender))),
        };
        let original = forwarded(&mail.raw, mail.date.as_deref().unwrap_or(""), &db::attachments(db, mail.id)?);
        let body = question_text(&row, new_party.is_some(), &original, mail.body_text.as_deref().unwrap_or(""));
        let html = question_html(&row, new_party.is_some(), &original);
        let subject = mail.subject.as_deref().unwrap_or("");
        let text = message(&mb.address, to, cc, subject, mail.message_id.as_deref(), &message_id, &date, &body, &html, &original.files);
        let recipients: Vec<&str> = std::iter::once(to).chain(cc).collect();
        send(&host, &mb.address, &password, &recipients, &text)?;
        db::asked(db, mail.id, &message_id)?;
        let flow = if new_party.is_some() { "new party, to allocate to an account holder" } else { "to open the party" };
        println!("[mail {}] asked {to} (Cc {}) {flow}, by a reply on the mail", mail.id, cc.unwrap_or("nobody"));
        done += 1;
    }
    Ok(done)
}

/// A new Message-ID ("<kind>.<mail id>.<ms>@<domain of the mailbox>", without < >) and the Date header, for now.
fn stamp(kind: &str, id: i64, address: &str) -> Result<(String, String)> {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?;
    let message_id = format!("{kind}.{id}.{}@{}", now.as_millis(), address.split('@').nth(1).unwrap_or("localhost"));
    Ok((message_id, mail_parser::DateTime::from_timestamp(now.as_secs() as i64).to_rfc822()))
}

/// Always in Cc of the reply with the Docket No.
// shortcut: in the code, not config.toml (the server's config is edited by hand); move it there if it changes often
const DOCKET_CC: &str = "chandan@laserpowerinfra.com";

/// What the sender is asked to check on the row, from its `problems` (JSON text): an item that was left out of the
/// item list because its quantity or unit is not clear, and an item list that was not read or may be incomplete.
/// The engine's other notes (the same thread already has a row) are not for the sender.
fn to_check(problems: Option<&str>) -> Vec<String> {
    let problems: Vec<String> = problems.and_then(|json| serde_json::from_str(json).ok()).unwrap_or_default();
    let line = |problem: String| if problem.starts_with("item \"") { format!("{problem}. It is not entered in the item list.") } else { problem };
    problems.into_iter().filter(|problem| problem.starts_with("item")).map(line).collect()
}

/// The reply once a mail's row is in: text and HTML, with a NOTE of what to check when something was not clear.
/// Change the wording here.
fn docket_text(docket: &str, check: &[String]) -> (String, String) {
    let mut text = format!("Docket created successfully. Please refer to the docket number {docket}.\r\n");
    let mut html = format!("<p>Docket created successfully. Please refer to the docket number <b>{}</b>.</p>", escaped(docket));
    if !check.is_empty() {
        text += "\r\nNOTE, please check:\r\n";
        html += "<p><b>NOTE, please check:</b></p><ul>";
        for line in check {
            text += &format!("- {line}\r\n");
            html += &format!("<li>{}</li>", escaped(line));
        }
        html += "</ul>";
    }
    (text + SIGNATURE, html + "<p>Regards,<br>Enquiry Engine</p>")
}

/// Each mail whose register row is in (an enquiry, or a "Create a docket for" request) gets a reply on the same mail, to
/// its sender (Cc DOCKET_CC), with the Docket No and what to check. Once per mail; a failed send stops here and is tried
/// again next cycle. Returns how many went out.
// shortcut: a docket called off after this reply gets no second mail; add one if the tender team asks for it
pub fn tell_dockets(cfg: &Config, db: &mut postgres::Client) -> Result<usize> {
    let dockets = db::dockets_to_tell(db)?;
    for mail in &dockets {
        let mb = cfg.mailbox.iter().find(|mb| mb.address == mail.mailbox).ok_or_else(|| format!("{} is not in config.toml", mail.mailbox))?;
        let password = analyse::secret(&mb.password_env)?;
        let host = mb.host.replacen("imap.", "smtp.", 1);
        let (message_id, date) = stamp("docket", mail.id, &mb.address)?;
        let (text, html) = docket_text(&mail.docket, &to_check(mail.problems.as_deref()));
        let subject = mail.subject.as_deref().unwrap_or("");
        let cc = Some(DOCKET_CC).filter(|cc| !cc.eq_ignore_ascii_case(&mail.sender));
        let reply = message(&mb.address, &mail.sender, cc, subject, mail.message_id.as_deref(), &message_id, &date, &text, &html, &[]);
        let recipients: Vec<&str> = std::iter::once(mail.sender.as_str()).chain(cc).collect();
        send(&host, &mb.address, &password, &recipients, &reply).map_err(|e| format!("the docket reply on mail {}: {e}", mail.id))?;
        db::docket_told(db, mail.id)?;
        println!("[mail {}] told {} that {} is created, by a reply on the mail", mail.id, mail.sender, mail.docket);
    }
    Ok(dockets.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_docket_reply_answers_the_request_with_its_number() {
        let (text, html) = docket_text("ENQ-22648-25-26", &[]);
        assert_eq!(text, format!("Docket created successfully. Please refer to the docket number ENQ-22648-25-26.\r\n{SIGNATURE}"));
        assert!(html.contains("<b>ENQ-22648-25-26</b>") && !text.contains("NOTE") && !html.contains("NOTE"));
        // An enquiry with an item that was not clear (mail 1336): the reply names it. The engine's own notes stay out.
        let problems = r#"["item \"XLPE Cable 3.3 kV <33 kV> (Q2)\": quantity or unit not clear (no unit)", "same thread as mail 198, which already has a row", "item list may be incomplete: the BOQ sheet has 4 more pages"]"#;
        let check = to_check(Some(problems));
        assert_eq!(check, ["item \"XLPE Cable 3.3 kV <33 kV> (Q2)\": quantity or unit not clear (no unit). It is not entered in the item list.", "item list may be incomplete: the BOQ sheet has 4 more pages"]);
        let (noted, noted_html) = docket_text("ENQ-22657-25-26", &check);
        assert!(noted.contains("ENQ-22657-25-26.\r\n\r\nNOTE, please check:\r\n- item \"XLPE Cable 3.3 kV <33 kV> (Q2)\": quantity or unit not clear (no unit). It is not entered in the item list.\r\n- item list may be incomplete"));
        assert!(noted.ends_with(SIGNATURE) && noted_html.contains("<li>item &quot;XLPE Cable 3.3 kV &lt;33 kV&gt; (Q2)&quot;: quantity"));
        // A row without notes (a docket request has none), or with notes that are not a list.
        assert!(to_check(None).is_empty() && to_check(Some("null")).is_empty() && to_check(Some("[]")).is_empty());
        let subject = "Create a docket for Jaipur Vidyut Vitran Nigam Limited | TN-123";
        let mail = message("entry@gmail.com", "tender@gmail.com", Some(DOCKET_CC), subject, Some("req@mail.gmail.com"), "docket.1323.2@gmail.com", "Tue, 29 Dec 2026 10:00:00 +0000", &text, &html, &[]);
        for header in ["To: <tender@gmail.com>\r\n", "In-Reply-To: <req@mail.gmail.com>\r\n", "References: <req@mail.gmail.com>\r\n"] {
            assert!(mail.contains(header), "{header}");
        }
        assert!(mail.contains("Cc: <chandan@laserpowerinfra.com>\r\n"));
        let parsed = crate::fetch::parse(mail.as_bytes()).unwrap();
        assert_eq!(parsed.subject.as_deref(), Some("Re: Create a docket for Jaipur Vidyut Vitran Nigam Limited | TN-123"));
        assert!(parsed.body_text.unwrap().contains("ENQ-22648-25-26"));
        assert!(parsed.attachments.is_empty());
    }

    #[test]
    fn the_question_forwards_the_mail_with_its_formatting_and_files() {
        let row = json!({"enquiry": {"email": "udaydesai@sudhirpower.com", "subject": "Enquiry - Cable"},
            "problems": ["party not in the list: udaydesai@sudhirpower.com; closest: SUDHIR CEMENT PIPE INDUSTRIES PVT. LTD., SUDHIR POWER PROJECTS LIMITED"]});
        // The mail as received: HTML with a picture inside it, and a PDF.
        let raw = "From: Puja <puja@us.com>\r\nTo: entry@gmail.com\r\nCc: Touhid <enquiry@us.com>\r\nSubject: Fwd: Enquiry - Cable\r\n\
            MIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=\"m\"\r\n\r\n\
            --m\r\nContent-Type: multipart/related; boundary=\"r\"\r\n\r\n\
            --r\r\nContent-Type: multipart/alternative; boundary=\"a\"\r\n\r\n\
            --a\r\nContent-Type: text/plain; charset=utf-8\r\n\r\nDear Touhid, please register.\r\n\r\nKindly quote 2 km 3C x 300\r\n\
            --a\r\nContent-Type: text/html; charset=utf-8\r\n\r\n<html><head><style>p{}</style></head><body><p>Dear Touhid, <b>please register</b>.</p><img src=\"cid:logo1\"></body></html>\r\n\
            --a--\r\n\
            --r\r\nContent-Type: image/png\r\nContent-ID: <logo1>\r\nContent-Disposition: inline; filename=\"logo.png\"\r\nContent-Transfer-Encoding: base64\r\n\r\niVBORw0KGgo=\r\n\
            --r--\r\n\
            --m\r\nContent-Type: application/pdf; name=\"Spec.pdf\"\r\nContent-Disposition: attachment; filename=\"Spec.pdf\"\r\nContent-Transfer-Encoding: base64\r\n\r\nJVBERi0xLjQ=\r\n\
            --m--\r\n";
        let original = forwarded(raw.as_bytes(), "22 Dec 2026, 17:46", &[]);
        assert_eq!(original.header[0], ("From", "Puja <puja@us.com>".to_string()));
        assert_eq!(original.header[3], ("To", "entry@gmail.com".to_string()));
        assert_eq!(original.header[4], ("Cc", "Touhid <enquiry@us.com>".to_string()));
        assert_eq!(original.html, "<p>Dear Touhid, <b>please register</b>.</p><img src=\"cid:logo1\">");
        let files: Vec<_> = original.files.iter().map(|f| (f.name.as_str(), f.ctype.as_str(), f.cid.as_deref(), f.inline)).collect();
        assert_eq!(files, [("logo.png", "image/png", Some("logo1"), true), ("Spec.pdf", "application/pdf", None, false)]);

        let text = question_text(&row, false, &original, "Dear Touhid, please register.\n\nKindly quote 2 km 3C x 300");
        assert!(text.starts_with("Dear Sir/Madam,\r\n\r\nPlease arrange to open a party code for this trailing mail enquiry, as the party is not available in our system.\r\n"));
        assert!(text.contains("Party as written: udaydesai@sudhirpower.com\r\nEmail: udaydesai@sudhirpower.com\r\nSubject: Enquiry - Cable\r\n"));
        assert!(text.contains("Closest names in our list: SUDHIR CEMENT PIPE INDUSTRIES PVT. LTD., SUDHIR POWER PROJECTS LIMITED"));
        assert!(text.contains("Enquiry Engine\r\n\r\n---------- Forwarded message ---------\r\nFrom: Puja <puja@us.com>\r\nDate: 22 Dec 2026, 17:46\r\nSubject: Fwd: Enquiry - Cable\r\n"));
        assert!(text.ends_with("\r\n\r\nDear Touhid, please register.\n\nKindly quote 2 km 3C x 300"));
        let html = question_html(&row, false, &original);
        assert!(html.starts_with("<div dir=\"ltr\"><p>Dear Sir/Madam,</p><p>Please arrange to open a party code"));
        assert!(html.contains("<li><b>Email:</b> udaydesai@sudhirpower.com</li>"));
        assert!(html.contains("---------- Forwarded message ---------<br>From: Puja &lt;puja@us.com&gt;<br>"));
        assert!(html.ends_with("<p>Dear Touhid, <b>please register</b>.</p><img src=\"cid:logo1\"></div>"));
        // Flow 2: Aniruddha's wording, without the closest names.
        let new_party = question_text(&row, true, &original, "");
        assert!(new_party.starts_with("Dear Sir,\r\n\r\nWith reference to the trailing email enquiry, the party is currently not available in our system. However, as this is a new party, kindly allocate the enquiry to one of our account holders for further processing.\r\n"));
        assert!(!new_party.contains("Closest names"));

        let mail = message("entry@gmail.com", "puja@us.com", Some("enquiry@us.com"), "Fwd: Enquiry - Cable", Some("orig@mail.gmail.com"), "party.1.2@gmail.com", "Wed, 23 Dec 2026 10:00:00 +0000", &text, &html, &original.files);
        for header in ["To: <puja@us.com>\r\n", "Cc: <enquiry@us.com>\r\n", "In-Reply-To: <orig@mail.gmail.com>\r\n", "References: <orig@mail.gmail.com>\r\n", "Message-ID: <party.1.2@gmail.com>\r\n"] {
            assert!(mail.contains(header), "{header}");
        }
        assert!(mail.contains("Content-ID: <logo1>\r\n"));
        // The subject is "Re: ...", and the whole mail reads back as sent: text, HTML and both files.
        let parsed = crate::fetch::parse(mail.as_bytes()).unwrap();
        assert_eq!(parsed.subject.as_deref(), Some("Re: Fwd: Enquiry - Cable"));
        assert_eq!(parsed.body_text.as_deref().map(|b| b.replace("\r\n", "\n")), Some(text.replace("\r\n", "\n")));
        assert_eq!(parsed.body_html.as_deref(), Some(html.as_str()));
        assert_eq!(parsed.in_reply_to.as_deref(), Some("orig@mail.gmail.com"));
        let sent: Vec<_> = parsed.attachments.iter().map(|a| (a.filename.as_deref(), a.data.len())).collect();
        assert_eq!(sent, [(Some("logo.png"), 8), (Some("Spec.pdf"), 8)]);
        assert!(mail.lines().all(|line| !line.starts_with('.')));

        // Files too big to send again: left out, and the mail says so.
        let too_big = forwarded(&raw.replace("JVBERi0xLjQ=", &"QUFB".repeat(FILES_BYTES / 3 + 1)).into_bytes(), "", &[]);
        assert!(too_big.files.is_empty() && too_big.left_out == 2);
        assert!(question_html(&row, false, &too_big).contains("The 2 file(s) of this mail are too big to send again"));
    }

    #[test]
    fn a_new_party_through_a_shared_inbox_goes_to_flow_two() {
        let via = ["sales@laserpowerinfra.com".to_string(), "info@laserpowerinfra.com".to_string()];
        let forward = |from: &str| format!("Pl register\n\n---------- Forwarded message ---------\nFrom: Sales <{from}>\nDate: Mon, Dec 21, 2026 at 5:06 PM\nSubject: Enquiry\nTo: Puja <puja@laserpowerinfra.com>\n\n\nDear Sir, quote 2 km");
        assert!(via_shared_inbox(&forward("Sales@LaserPowerInfra.com"), &via));
        // Two forwards deep: the shared inbox is the inner one.
        let deeper = format!("fyi\n\n---------- Forwarded message ---------\nFrom: Puja <puja@laserpowerinfra.com>\nDate: Mon, Dec 21, 2026 at 6:00 PM\nSubject: Fwd: Enquiry\nTo: <enquiry@laserpowerinfra.com>\n\n\n{}", forward("info@laserpowerinfra.com"));
        assert!(via_shared_inbox(&deeper, &via));
        assert!(!via_shared_inbox(&forward("buyer@customer.in"), &via));
        // Mail 1161 of 23 Dec 2026: the customer wrote to info@, and a colleague forwarded it from there.
        let to_info = "Dear Entry Team,\nPlease find below mail for necessary action.\n------------------------------\n---------- Forwarded message ----------\n\
            From: \"TRANSGLOBAL POWER LIMITED\" <transglobalpower@gmail.com>\nDate: 23 Dec 2026, 14:30\nSubject: Re: Tender Enquiry for the supply of 33KV AL59 ACS Covered\n\
            Conductor A/c. KSEBL\nTo: info@laserpowerinfra.com\nCc: \"srini.dasappa\" <srini.dasappa@gmail.com>\n\nDear Sir\nPlease find the technical specifications attached herewith";
        assert!(via_shared_inbox(to_info, &via));
        assert!(!via_shared_inbox(&to_info.replace("info@", "puja@"), &via));

        // The entry mailbox saves a colleague's mail only when it answers one of the engine's questions.
        let reply = b"From: holder@laserpowerinfra.com\r\nSubject: Re: Enquiry\r\nReferences: <orig@mail.gmail.com> <party.1123.1798007153681@gmail.com> <x@y>\r\n\r\nParty opened: SUDHIR POWER\r\n";
        assert!(crate::fetch::answers_a_question(reply));
        assert!(!crate::fetch::answers_a_question(b"From: holder@laserpowerinfra.com\r\nSubject: lunch\r\n\r\nsee <party.1123.1@gmail.com> in the text\r\n"));
    }

    #[test]
    fn the_party_from_the_reply_not_from_the_quoted_mail() {
        let parties = ["SUDHIR CEMENT PIPE INDUSTRIES PVT. LTD.", "SUDHIR POWER PROJECTS LIMITED", "SUDHIR POWER", "ABB"].map(String::from);
        let body = "Party opened as Sudhir Power Projects Limited.\r\nThanks\r\n\r\nOn Wed, 23 Dec 2026 at 10:00, Enquiry Engine <e@g.com> wrote:\r\n> Closest names in our list: SUDHIR CEMENT PIPE INDUSTRIES PVT. LTD.";
        assert_eq!(named(&own_text(body), &parties).as_deref(), Some("SUDHIR POWER PROJECTS LIMITED"));
        // Only the quote names a party: nothing found by rules; "ABB" inside a word is no match.
        assert_eq!(named(&own_text("done\r\n> SUDHIR POWER PROJECTS LIMITED"), &parties), None);
        assert_eq!(named("ABBOTT INDIA", &parties), None);
        assert_eq!(shortlist("opened: Sudhir Pwr Projects", &parties)[0], "SUDHIR POWER PROJECTS LIMITED");

        let row = json!({"enquiry": {"party": null, "reference_no": null}, "problems": ["party not in the list: x", "item \"a\": quantity or unit not clear (nos.)"]}).to_string();
        let row = with_party(&row, "SUDHIR POWER PROJECTS LIMITED", Some("2026-12-22 17:46")).unwrap();
        assert_eq!(row["enquiry"]["reference_no"], "SUD221220260546");
        assert_eq!(row["problems"].as_array().unwrap().len(), 1);
        assert!(sheet::writable(&row));
    }
}
