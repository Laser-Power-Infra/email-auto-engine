use crate::{config::Mailbox, db};
use base64::Engine;
use imap::types::NameAttribute;
use mail_parser::MessageParser;
use std::collections::{BTreeSet, HashMap};
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::Duration;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
type TlsStream = native_tls::TlsStream<TcpStream>;
pub type Session = imap::Session<TlsStream>;

const TIMEOUT: Duration = Duration::from_secs(60);

pub struct Attachment {
    pub filename: Option<String>,
    pub content_type: Option<String>,
    pub is_inline: bool,
    pub data: Vec<u8>,
}

pub struct Parsed {
    pub message_id: Option<String>,
    /// Thread id worked out from the mail's own headers; Gmail's thread id replaces it when available.
    pub thread_id: Option<String>,
    pub in_reply_to: Option<String>,
    pub sender: String,
    /// Who the mail went to, lower case. The Laser Power step picks sent mails by these.
    pub to: Vec<String>,
    pub cc: Vec<String>,
    pub bcc: Vec<String>,
    pub subject: Option<String>,
    pub sent_at: Option<i64>,
    pub body_text: Option<String>,
    pub body_html: Option<String>,
    pub attachments: Vec<Attachment>,
}

/// A file of the mail: a real attachment, or a picture placed inside the body (the library lists those as body parts).
fn is_file(part: &mail_parser::MessagePart) -> bool {
    part.is_attachment() || ((part.in_text_body() || part.in_html_body()) && !part.is_text())
}

/// The mail as received with the bodies of its files taken out, once they are on Drive (or in the attachments table):
/// headers, texts and the pictures inside the body stay, so it reads and prints the same, and `parse` still lists every
/// file, with no content. An attached mail is kept whole. db::parsed puts the files back.
pub fn without_files(raw: &[u8]) -> Vec<u8> {
    let Some(msg) = MessageParser::default().parse(raw) else { return raw.to_vec() };
    let kind = |part: &mail_parser::MessagePart, wanted: &str| part.content_type().is_some_and(|c| c.ctype().eq_ignore_ascii_case(wanted));
    let mut cuts: Vec<(usize, usize)> = msg
        .parts()
        .filter(|part| is_file(part) && !(part.is_inline() && kind(part, "image")) && !kind(part, "message"))
        .map(|part| (part.offset_body() as usize, part.offset_end() as usize, part.raw_body()))
        // A part inside an attached mail may count from that mail's own buffer: only what really sits in `raw` is cut.
        .filter(|(start, end, body)| raw.get(*start..*end) == Some(*body))
        .map(|(start, end, _)| (start, end))
        .collect();
    cuts.sort_unstable();
    let mut light = Vec::with_capacity(raw.len());
    let mut at = 0;
    for (start, end) in cuts {
        if start >= at {
            light.extend_from_slice(&raw[at..start]);
            at = end;
        }
    }
    light.extend_from_slice(&raw[at..]);
    light
}

pub fn parse(raw: &[u8]) -> Option<Parsed> {
    let msg = MessageParser::default().parse(raw)?;
    // Postgres text cannot hold NUL characters.
    let clean = |s: &str| s.replace('\0', "");
    let message_id = msg.message_id().map(clean);
    let in_reply_to = msg.in_reply_to().and_then(|ids| ids.first()).map(clean);
    let addresses = |list: Option<mail_parser::AddressList>| -> Vec<String> {
        list.into_iter().flat_map(|l| l.mailboxes()).filter_map(|m| m.address()).map(|a| clean(a).to_ascii_lowercase()).collect()
    };
    Some(Parsed {
        to: addresses(msg.to()),
        cc: addresses(msg.cc()),
        bcc: addresses(msg.bcc()),
        sender: clean(msg.from()?.first()?.address()?).to_ascii_lowercase(),
        // References lists the whole chain, first mail first.
        thread_id: msg
            .references()
            .and_then(|ids| ids.first())
            .map(clean)
            .or_else(|| in_reply_to.clone())
            .or_else(|| message_id.clone()),
        message_id,
        in_reply_to,
        subject: msg.subject().map(clean),
        sent_at: msg.date().filter(|d| d.is_valid()).map(|d| d.to_timestamp()),
        body_text: msg.body_text(0).map(|s| clean(&s)),
        body_html: msg.body_html(0).map(|s| clean(&s)),
        // Every file in the mail: real attachments, and pictures placed inside the body
        // (the library lists those as body parts, not attachments). Files inside a
        // forwarded mail that is itself attached are included too.
        attachments: msg
            .parts()
            .filter(is_file)
            .map(|part| Attachment {
                filename: part.attachment_name().map(clean),
                content_type: part.content_type().map(|c| {
                    let subtype = c.subtype().map(|s| format!("/{s}")).unwrap_or_default();
                    clean(&format!("{}{subtype}", c.ctype())).to_ascii_lowercase()
                }),
                is_inline: part.is_inline(),
                data: part.decoded().into_owned(),
            })
            .collect(),
    })
}

/// An entry is one address ("a@b.com") or a whole domain ("@b.com").
pub fn sender_allowed(from: &str, senders: &[String]) -> bool {
    let from = from.to_ascii_lowercase();
    senders.iter().any(|s| {
        let s = s.to_ascii_lowercase();
        if s.starts_with('@') { from.ends_with(&s) } else { from == s }
    })
}

/// A reply on one of the engine's questions about a party: its headers (In-Reply-To, References) name a Message-ID
/// the engine made, "<party.N.T@...>". party.rs then checks it against the questions really asked.
pub fn answers_a_question(raw: &[u8]) -> bool {
    let end = raw.windows(4).position(|w| w == b"\r\n\r\n").or_else(|| raw.windows(2).position(|w| w == b"\n\n")).unwrap_or(raw.len());
    String::from_utf8_lossy(&raw[..end]).to_ascii_lowercase().contains("<party.")
}

/// Gmail's thread number of each mail (by UID) from a raw FETCH answer, as hex: the same form the Gmail API calls `threadId`.
pub fn gmail_thread_ids(answer: &str) -> HashMap<u32, String> {
    let number_after = |line: &str, key: &str| -> Option<u64> {
        let digits: String = line.split(key).nth(1)?.chars().take_while(char::is_ascii_digit).collect();
        digits.parse().ok()
    };
    answer
        .lines()
        .filter_map(|line| Some((number_after(line, "UID ")? as u32, format!("{:x}", number_after(line, "X-GM-THRID ")?))))
        .collect()
}

/// Sends one raw command and returns the server's lines up to its "OK".
fn raw_command(stream: &mut BufReader<TlsStream>, tag: &str, command: &str) -> Result<String> {
    stream.get_mut().write_all(format!("{tag} {command}\r\n").as_bytes())?;
    let mut answer = String::new();
    loop {
        let mut line = String::new();
        if stream.read_line(&mut line)? == 0 {
            return Err("mail server closed the connection".into());
        }
        // A refused XOAUTH2 login: the server sends "+ <reason>" and waits for an empty line before its "NO".
        if line.starts_with('+') {
            stream.get_mut().write_all(b"\r\n")?;
            continue;
        }
        match line.strip_prefix(tag).and_then(|rest| rest.strip_prefix(' ')) {
            Some(status) if status.starts_with("OK") => return Ok(answer),
            // Only the command's first word goes into the error: a LOGIN line carries the password, AUTHENTICATE the token.
            Some(status) => return Err(format!("mail server refused {}: {}", command.split(' ').next().unwrap_or(""), status.trim()).into()),
            None => answer += &line,
        }
    }
}

/// Asks Gmail for the thread numbers of these mails. The mail library's parser rejects this Gmail-only
/// answer and then loses its place in the conversation, so the question goes over a short connection of its own.
pub fn fetch_gmail_thread_ids(mb: &Mailbox, folder: &str, uids: &BTreeSet<u32>) -> Result<HashMap<u32, String>> {
    let quoted = |text: &str| format!("\"{}\"", text.replace('\\', "\\\\").replace('"', "\\\""));
    let mut stream = BufReader::new(tls_stream(mb)?);
    stream.read_line(&mut String::new())?; // greeting
    let login = match xoauth2(mb)? {
        Some(sign_in) => format!("AUTHENTICATE XOAUTH2 {}", base64::engine::general_purpose::STANDARD.encode(sign_in.0)),
        None => format!("LOGIN {} {}", quoted(&mb.address), quoted(&password(mb)?)),
    };
    raw_command(&mut stream, "t1", &login)?;
    raw_command(&mut stream, "t2", &format!("EXAMINE {}", quoted(folder)))?;
    let mut ids = HashMap::new();
    let uids: Vec<String> = uids.iter().map(u32::to_string).collect();
    // In pieces, so a first run with thousands of mails does not make one over-long command line.
    for piece in uids.chunks(500) {
        ids.extend(gmail_thread_ids(&raw_command(&mut stream, "t3", &format!("UID FETCH {} (X-GM-THRID)", piece.join(",")))?));
    }
    raw_command(&mut stream, "t4", "LOGOUT").ok();
    Ok(ids)
}

/// Checks one mailbox and returns how many new mails were saved.
pub fn run(mb: &Mailbox, db: &mut postgres::Client) -> Result<usize> {
    let mut session = connect(mb)?;
    let mut saved = if mb.include_inbox { scan(&mut session, mb, "INBOX", db)? } else { 0 };
    if mb.include_trash {
        let trash = special_folder(&mut session, "Trash")?;
        saved += scan(&mut session, mb, &trash, db)?;
    }
    session.logout().ok();
    Ok(saved)
}

/// Logs in and reports what the engine can see, without reading or saving any mail.
pub fn check(mb: &Mailbox) -> Result<String> {
    let mut session = connect(mb)?;
    let gmail = if has_gmail_ids(&mut session)? { "yes" } else { "no" };
    let trash = if mb.include_trash { special_folder(&mut session, "Trash")? } else { "not read".to_string() };
    session.logout().ok();
    Ok(format!("login OK, Gmail thread ids: {gmail}, Trash folder: {trash}"))
}

fn password(mb: &Mailbox) -> Result<String> {
    std::env::var(&mb.password_env).map_err(|_| format!("{} is not set (put it in .env)", mb.password_env).into())
}

/// The login of a mailbox with `token_env`: a Google sign-in in place of an app password, in the form Gmail's
/// XOAUTH2 login wants it.
// shortcut: Gmail ends a session when its token ends (5 to 60 minutes); a longer first read is cut and goes on next cycle
struct Xoauth2(String);

impl imap::Authenticator for Xoauth2 {
    type Response = String;
    fn process(&self, _challenge: &[u8]) -> String {
        self.0.clone()
    }
}

fn xoauth2_line(address: &str, token: &str) -> String {
    format!("user={address}\x01auth=Bearer {token}\x01\x01")
}

/// None = the mailbox logs in with its app password.
fn xoauth2(mb: &Mailbox) -> Result<Option<Xoauth2>> {
    let Some(token_env) = &mb.token_env else { return Ok(None) };
    Ok(Some(Xoauth2(xoauth2_line(&mb.address, &crate::google::access_token(token_env)?))))
}

fn tls_stream(mb: &Mailbox) -> Result<TlsStream> {
    let addr = (mb.host.as_str(), 993).to_socket_addrs()?.next().ok_or("mail host not found")?;
    let tcp = TcpStream::connect_timeout(&addr, TIMEOUT)?;
    // Without timeouts one dead connection would stop the loop for every mailbox.
    tcp.set_read_timeout(Some(TIMEOUT))?;
    tcp.set_write_timeout(Some(TIMEOUT))?;
    Ok(native_tls::TlsConnector::new()?.connect(&mb.host, tcp)?)
}

pub fn connect(mb: &Mailbox) -> Result<Session> {
    let mut client = imap::Client::new(tls_stream(mb)?);
    client.read_greeting()?;
    match xoauth2(mb)? {
        // Google took the token but Gmail refuses it: it is the sign-in of another account, or one without mail access.
        Some(sign_in) => client.authenticate("XOAUTH2", &sign_in).map_err(|(e, _)| format!("{e} (the Google sign-in must be the one of {}, made with mail-login.ps1)", mb.address).into()),
        None => client.login(&mb.address, password(mb)?).map_err(|(e, _)| e.into()),
    }
}

pub fn has_gmail_ids(session: &mut Session) -> Result<bool> {
    Ok(session.capabilities()?.has_str("X-GM-EXT-1"))
}

/// The folder with the flag `kind` ("Trash" or "Sent"). Gmail names it by language ("[Gmail]/Trash" or "[Gmail]/Bin"),
/// so it is found by its flag.
pub fn special_folder(session: &mut Session, kind: &str) -> Result<String> {
    let flag = format!("\\{kind}");
    let names = session.list(Some(""), Some("*"))?;
    names
        .iter()
        .find(|n| {
            n.attributes()
                .iter()
                .any(|a| matches!(a, NameAttribute::Custom(c) if c.eq_ignore_ascii_case(&flag)))
        })
        .map(|n| n.name().to_string())
        .ok_or_else(|| format!("no folder is marked as {kind} on this mail server").into())
}

/// After which mail number a scan reads, given the mark saved for the folder. None = read nothing this time and
/// begin with the mails that arrive from now on.
pub fn resume_after(saved: Option<u32>, has_since: bool) -> Option<u32> {
    match saved {
        Some(last) => Some(last),
        // First look at this folder: a `since` date asks for the mails from that date on.
        None if has_since => Some(0),
        // Without one the engine works in real time: the past is not read.
        None => None,
    }
}

fn scan(session: &mut Session, mb: &Mailbox, folder: &str, db: &mut postgres::Client) -> Result<usize> {
    let gmail = has_gmail_ids(session)?;
    // EXAMINE opens the folder read-only and BODY.PEEK does not mark mails as read.
    let info = session.examine(folder)?;
    let validity = info.uid_validity.ok_or("mail server did not report UIDVALIDITY")?;
    let Some(last) = resume_after(db::last_uid(db, &mb.address, folder, validity)?, mb.since.is_some()) else {
        // shortcut: if the mail server renumbers a folder while the engine runs without `since`, this starts from "now" again
        // and a mail that arrived since the last cycle is missed; set `since` to yesterday for one run if that ever happens
        let newest = info.uid_next.ok_or("mail server did not report UIDNEXT")?.saturating_sub(1);
        db::set_last_uid(db, &mb.address, folder, validity, newest)?;
        println!("[{}] {} {folder}: first check and no `since` date, so only mails that arrive from now on are read", now(), mb.address);
        return Ok(0);
    };

    // config::load already checked the date, so a bad one cannot reach here.
    let since = search_since(mb, unix_now());
    // "n:*" always returns the newest mail, even one older than n.
    let mut after_mark = |query: String| session.uid_search(query).map(|found| found.into_iter().filter(|uid| *uid > last).collect::<Vec<_>>());
    let mut uids = BTreeSet::new();
    for sender in &mb.senders {
        uids.extend(after_mark(format!("UID {}:* FROM \"{}\"{since}", last + 1, sender.trim_start_matches('@')))?);
    }
    // Replies on the engine's questions about a party (gmail/party.rs) can come from colleagues who are not on the list;
    // of these mails only such replies are saved, below.
    let domains: BTreeSet<&str> = mb.senders.iter().filter_map(|sender| sender.split('@').nth(1)).collect();
    for domain in domains {
        uids.extend(after_mark(format!("UID {}:* FROM \"@{domain}\"{since}", last + 1))?);
    }

    let thread_ids = if gmail && !uids.is_empty() { fetch_gmail_thread_ids(mb, folder, &uids)? } else { HashMap::new() };
    let mut lines = Vec::new();
    let mut saved = 0;
    for uid in &uids {
        let fetched = session.uid_fetch(uid.to_string(), "(UID INTERNALDATE BODY.PEEK[])")?;
        let Some((raw, at)) = fetched.iter().find_map(|f| Some((f.body()?, arrival(f)))) else { continue };
        match parse(raw) {
            // The server search matches loosely, so check the real From address here.
            Some(mut mail) if sender_allowed(&mail.sender, &mb.senders) || answers_a_question(raw) => {
                mail.thread_id = thread_ids.get(uid).cloned().or(mail.thread_id);
                // Already in the database: nothing done, nothing logged.
                if let Some(new) = db::save(db, &mb.address, folder, &mail, raw, None)? {
                    saved += 1;
                    lines.push(log_line(at, &format!("saved as mail {}", new.id), &mail));
                    lines.extend(new.files.iter().map(|file| format!("        {file}")));
                }
            }
            // From a sender not on the list: not saved, not logged.
            Some(_) => {}
            None => eprintln!("{} {folder} mail {uid}: could not be read, skipped", mb.address),
        }
    }

    // Moved only after every mail above was saved, so a failed run is tried again.
    // uid_next was read before the search, so a mail arriving meanwhile is seen next time.
    let newest = info.uid_next.map_or(uids.last().copied().unwrap_or(last), |next| next - 1);
    db::set_last_uid(db, &mb.address, folder, validity, newest.max(last))?;

    // The log holds only what was done: a folder with no saved mail prints nothing.
    if saved > 0 {
        println!("[{}] {} {folder}: {saved} mail(s) saved", now(), mb.address);
        lines.iter().for_each(|line| println!("{line}"));
    }
    Ok(saved)
}
/// A first run with a `since` date meets every old mail of the folder; the log names only this many of the unlisted ones.
/// When the mail reached the mailbox, as seconds since 1970.
fn arrival(fetch: &imap::types::Fetch) -> Option<i64> {
    fetch.internal_date().map(|at| at.timestamp())
}

fn log_line(at: Option<i64>, what: &str, mail: &Parsed) -> String {
    format!("    {}  {what}: {} | {}", at.map_or(String::from("(no time) "), clock), mail.sender, mail.subject.as_deref().unwrap_or("(no subject)"))
}

/// "MM-DD HH:MM" on the office clock.
// shortcut: the office is in India (+05:30), as in db::pending; make both one config value if a mailbox in another time zone is added
pub fn clock(unix: i64) -> String {
    let t = mail_parser::DateTime::from_timestamp(unix + 19_800);
    format!("{:02}-{:02} {:02}:{:02}", t.month, t.day, t.hour, t.minute)
}

/// The time of a log line.
pub fn now() -> String {
    clock(unix_now())
}

pub fn unix_now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

/// Days back a real-time search still looks. An old mail put back into a folder gets a new number there but keeps its
/// old arrival date, so it is not taken for a new one. A reply is a new mail with today's date and passes; a mail
/// already in the database is not saved twice.
// shortcut: a mail that waits longer (the engine down for more than two days) is missed; set `since` for one run then
const REAL_TIME_DAYS: i64 = 2;

/// The date part of a folder search (" SINCE 17-Dec-2026"): the `since` date when one is set, else `REAL_TIME_DAYS` back.
pub fn search_since(mb: &Mailbox, unix: i64) -> String {
    let date = mb.since.clone().unwrap_or_else(|| {
        let t = mail_parser::DateTime::from_timestamp(unix + 19_800 - REAL_TIME_DAYS * 86_400);
        format!("{:04}-{:02}-{:02}", t.year, t.month, t.day)
    });
    crate::config::imap_date(&date).map(|d| format!(" SINCE {d}")).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_stored_mail_keeps_its_text_and_body_pictures_but_not_its_files() {
        let raw = b"From: buyer@customer.in\r\nTo: entry@us.com\r\nSubject: Enquiry\r\nMIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=\"m\"\r\n\r\n\
            --m\r\nContent-Type: multipart/related; boundary=\"r\"\r\n\r\n\
            --r\r\nContent-Type: text/html\r\n\r\n<p>Please quote.</p><img src=\"cid:logo\">\r\n\
            --r\r\nContent-Type: image/png\r\nContent-ID: <logo>\r\nContent-Disposition: inline\r\nContent-Transfer-Encoding: base64\r\n\r\niVBORw0KGgo=\r\n\
            --r--\r\n\
            --m\r\nContent-Type: application/pdf; name=\"Spec.pdf\"\r\nContent-Disposition: attachment; filename=\"Spec.pdf\"\r\nContent-Transfer-Encoding: base64\r\n\r\nJVBERi0xLjQKJVBERi0xLjQKJVBERi0xLjQK\r\n\
            --m--\r\n";
        let (full, light) = (parse(raw).unwrap(), without_files(raw));
        let kept = parse(&light).unwrap();
        assert!(light.len() < raw.len());
        // The same files in the same order: the PDF without content, the logo whole; the text as it was.
        assert_eq!(kept.attachments.iter().map(|f| f.filename.clone()).collect::<Vec<_>>(), full.attachments.iter().map(|f| f.filename.clone()).collect::<Vec<_>>());
        let pdf = |mail: &Parsed| mail.attachments.iter().find(|f| f.filename.as_deref() == Some("Spec.pdf")).unwrap().data.len();
        let logo = |mail: &Parsed| mail.attachments.iter().find(|f| f.is_inline).unwrap().data.clone();
        assert_eq!((pdf(&full) > 0, pdf(&kept)), (true, 0));
        assert_eq!(logo(&kept), logo(&full));
        assert_eq!((kept.body_html, kept.subject, kept.sender), (full.body_html, full.subject, full.sender));
        // A mail without files stays as it is.
        let plain = b"From: a@b.in\r\nSubject: hi\r\n\r\nhello\r\n";
        assert_eq!(without_files(plain), plain.to_vec());
    }

    #[test]
    fn google_sign_in_login_line() {
        // The example of Google's XOAUTH2 page, as it goes over the line (base64).
        let line = xoauth2_line("someuser@example.com", "ya29.vF9dft4qmTc2Nvb3RlckBhdHRhdmlzdGEuY29tCg");
        let sent = base64::engine::general_purpose::STANDARD.encode(line);
        assert_eq!(sent, "dXNlcj1zb21ldXNlckBleGFtcGxlLmNvbQFhdXRoPUJlYXJlciB5YTI5LnZGOWRmdDRxbVRjMk52YjNSbGNrQmhkSFJoZG1semRHRXVZMjl0Q2cBAQ==");
    }

    #[test]
    fn real_time_searches_only_recent_mails() {
        let mut mb: Mailbox = toml::from_str("address = \"a@b.in\"\nhost = \"h\"\npassword_env = \"P\"\nsenders = [\"x@y.in\"]").unwrap();
        // 19 Dec 2026, 10:00 at the office: two days back is 17 Dec.
        let at = 1_797_654_600;
        assert_eq!(clock(at), "12-19 10:00");
        assert_eq!(search_since(&mb, at), " SINCE 17-Dec-2026");
        mb.since = Some("2026-12-02".into());
        assert_eq!(search_since(&mb, at), " SINCE 2-Dec-2026");
    }

    #[test]
    fn where_a_scan_starts() {
        // A folder that was never looked at: with a `since` date it is read from its start (the search holds the date),
        // without one nothing is read and only later mails count.
        assert_eq!(resume_after(None, true), Some(0));
        assert_eq!(resume_after(None, false), None);
        // Once a mark is saved the scan goes on after it, with or without the date.
        assert_eq!(resume_after(Some(42), true), Some(42));
        assert_eq!(resume_after(Some(42), false), Some(42));
    }

    #[test]
    fn log_shows_office_time_and_reason() {
        // 2026-12-10 05:00 UTC is 10:30 in the office.
        assert_eq!(clock(1796878800), "12-10 10:30");
        // Past midnight in the office while it is still the day before in UTC.
        assert_eq!(clock(1796878800 + 14 * 3600), "12-11 00:30");
        let mail = parse(b"From: a@b.com\r\nSubject: Price list\r\n\r\n").unwrap();
        assert_eq!(log_line(Some(1796878800), "saved as mail 7", &mail), "    12-10 10:30  saved as mail 7: a@b.com | Price list");
    }

    #[test]
    fn sender_filter() {
        let senders = vec!["Person@Vendor.com".to_string(), "@customer.in".to_string()];
        assert!(sender_allowed("person@vendor.com", &senders));
        assert!(sender_allowed("PERSON@VENDOR.COM", &senders));
        assert!(sender_allowed("anyone@customer.in", &senders));
        assert!(!sender_allowed("other@vendor.com", &senders));
        assert!(!sender_allowed("person@vendor.com.evil.org", &senders));
        assert!(!sender_allowed("xperson@vendor.com", &senders));
        assert!(!sender_allowed("anyone@notcustomer.in", &senders));
        assert!(!sender_allowed("anyone@customer.in.evil.org", &senders));
    }

    #[test]
    fn gmail_thread_number_to_hex() {
        // Gmail puts the two fields in either order.
        let answer = "* 12 FETCH (X-GM-THRID 1278455344230334865 UID 4321)\r\n* 13 FETCH (UID 4400 X-GM-THRID 255)\r\n* 14 FETCH (UID 4401)\r\n";
        let ids = gmail_thread_ids(answer);
        assert_eq!(ids.len(), 2);
        assert_eq!(ids[&4321], "11bdfc5cae0c8191");
        assert_eq!(ids[&4400], "ff");
    }

    #[test]
    fn parse_first_mail() {
        let raw = b"From: \"Vendor Person\" <Person@Vendor.com>\r\n\
            To: Me <Me@Example.com>, two@example.com\r\n\
            Cc: boss@example.com\r\n\
            Subject: Tender update\r\n\
            Message-ID: <abc123@vendor.com>\r\n\
            Date: Thu, 10 Dec 2026 10:30:00 +0530\r\n\
            \r\n\
            Hello there\r\n";
        let mail = parse(raw).unwrap();
        assert_eq!(mail.sender, "person@vendor.com");
        assert_eq!((mail.to, mail.cc, mail.bcc), (vec!["me@example.com".to_string(), "two@example.com".to_string()], vec!["boss@example.com".to_string()], vec![]));
        assert_eq!(mail.subject.as_deref(), Some("Tender update"));
        assert_eq!(mail.message_id.as_deref(), Some("abc123@vendor.com"));
        assert_eq!(mail.thread_id.as_deref(), Some("abc123@vendor.com"));
        assert_eq!(mail.in_reply_to, None);
        assert_eq!(mail.sent_at, Some(1796878800)); // 2026-12-10 05:00:00 UTC
        assert_eq!(mail.body_text.as_deref().map(str::trim), Some("Hello there"));
        assert!(mail.attachments.is_empty());
        assert!(parse(b"").is_none());
    }

    #[test]
    fn parse_reply_with_attachments() {
        // "JVBERi0xLjQK" is "%PDF-1.4\n"; "iVBORw0KGgo=" is the 8-byte PNG signature.
        let raw = b"From: person@vendor.com\r\n\
            Subject: Re: Tender update\r\n\
            Message-ID: <c@vendor.com>\r\n\
            In-Reply-To: <b@ours.com>\r\n\
            References: <a@vendor.com> <b@ours.com>\r\n\
            MIME-Version: 1.0\r\n\
            Content-Type: multipart/mixed; boundary=\"XX\"\r\n\
            \r\n\
            --XX\r\n\
            Content-Type: text/plain\r\n\
            \r\n\
            Please see the attached quotation.\r\n\
            Regards,\r\n\
            Person\r\n\
            --XX\r\n\
            Content-Type: application/pdf; name=\"Quote.pdf\"\r\n\
            Content-Disposition: attachment; filename=\"Quote.pdf\"\r\n\
            Content-Transfer-Encoding: base64\r\n\
            \r\n\
            JVBERi0xLjQK\r\n\
            --XX\r\n\
            Content-Type: image/png; name=\"logo.png\"\r\n\
            Content-Disposition: inline; filename=\"logo.png\"\r\n\
            Content-Transfer-Encoding: base64\r\n\
            \r\n\
            iVBORw0KGgo=\r\n\
            --XX--\r\n";
        let mail = parse(raw).unwrap();
        assert_eq!(mail.thread_id.as_deref(), Some("a@vendor.com"));
        assert_eq!(mail.in_reply_to.as_deref(), Some("b@ours.com"));
        assert!(mail.body_text.as_deref().unwrap().contains("Regards,"));

        let pdf = mail.attachments.iter().find(|a| a.filename.as_deref() == Some("Quote.pdf")).unwrap();
        assert_eq!(pdf.content_type.as_deref(), Some("application/pdf"));
        assert_eq!(pdf.data, b"%PDF-1.4\n");
        assert!(!pdf.is_inline);

        let logo = mail.attachments.iter().find(|a| a.filename.as_deref() == Some("logo.png")).unwrap();
        assert_eq!(logo.content_type.as_deref(), Some("image/png"));
        assert_eq!(logo.data.len(), 8);
        assert!(logo.is_inline);
    }
}
