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
/// Most characters of the trailing mail's text quoted under the question.
const TRAIL_CHARS: usize = 20_000;

/// The question's text: the flow's wording, what the mail says about the customer (flow 1 also the closest names of
/// the list), then the trailing mail itself, quoted.
fn question_text(row: &Value, new_party: bool, trail: &str) -> String {
    let enquiry = &row["enquiry"];
    let problem = row["problems"].as_array().into_iter().flatten().filter_map(Value::as_str).find(|p| p.starts_with("party not in the list"));
    let written = problem.and_then(|p| p.strip_prefix("party not in the list: ")).unwrap_or("");
    let (written, closest) = written.split_once("; closest: ").unwrap_or((written, ""));
    let wording = if new_party { ASK_NEW_PARTY } else { ASK_FORWARDER };
    let mut text = format!("{wording}Party as written: {written}\r\nEmail: {}\r\n", enquiry["email"].as_str().unwrap_or("NA"));
    if let Some(subject) = enquiry["subject"].as_str() {
        text += &format!("Subject: {}\r\n", squash(subject));
    }
    if !closest.is_empty() && !new_party {
        text += &format!("Closest names in our list: {closest}\r\n");
    }
    text + SIGNATURE + trail
}

/// The trailing mail under the question: its From, Date and Subject, then its text, each line quoted with "> ".
fn trail(mail: &db::ToAsk) -> String {
    let body: String = mail.body_text.as_deref().unwrap_or("").chars().take(TRAIL_CHARS).collect();
    let mut text = format!(
        "\r\n---------- Trailing mail ----------\r\nFrom: {}\r\nDate: {}\r\nSubject: {}\r\n\r\n",
        mail.sender,
        mail.date.as_deref().unwrap_or(""),
        squash(mail.subject.as_deref().unwrap_or(""))
    );
    for line in body.lines() {
        text += format!("> {line}").trim_end();
        text += "\r\n";
    }
    text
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

/// The reply mail, as SMTP sends it. Base64 lines never start with a dot, so the body needs no escaping.
#[allow(clippy::too_many_arguments)]
fn message(from: &str, to: &str, cc: Option<&str>, subject: &str, in_reply_to: Option<&str>, message_id: &str, date: &str, text: &str) -> String {
    let subject = if subject.trim().to_ascii_lowercase().starts_with("re:") { squash(subject) } else { format!("Re: {}", squash(subject)) };
    let mut mail = format!("From: Enquiry Engine <{from}>\r\nTo: <{to}>\r\n");
    if let Some(cc) = cc {
        mail += &format!("Cc: <{cc}>\r\n");
    }
    mail += &format!("Subject: {}\r\nDate: {date}\r\nMessage-ID: <{message_id}>\r\n", encoded(&subject));
    if let Some(id) = in_reply_to {
        mail += &format!("In-Reply-To: <{id}>\r\nReferences: <{id}>\r\n");
    }
    mail += "MIME-Version: 1.0\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Transfer-Encoding: base64\r\n\r\n";
    let body = base64::engine::general_purpose::STANDARD.encode(text);
    for line in body.as_bytes().chunks(76) {
        mail += std::str::from_utf8(line).unwrap_or_default();
        mail += "\r\n";
    }
    mail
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
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?;
        let message_id = format!("party.{}.{}@{}", mail.id, now.as_millis(), mb.address.split('@').nth(1).unwrap_or("localhost"));
        let date = mail_parser::DateTime::from_timestamp(now.as_secs() as i64).to_rfc822();
        // Flow 2 (a new party through a shared inbox): only to the person who gives it to an account holder, no Cc.
        let new_party = sheet.ask_new_party_to.as_deref().filter(|_| via_shared_inbox(mail.body_text.as_deref().unwrap_or(""), &sheet.new_party_via));
        let (to, cc) = match new_party {
            Some(person) => (person, None),
            None => (mail.sender.as_str(), Some(cc).filter(|cc| !cc.eq_ignore_ascii_case(&mail.sender))),
        };
        let body = question_text(&row, new_party.is_some(), &trail(&mail));
        let text = message(&mb.address, to, cc, mail.subject.as_deref().unwrap_or(""), mail.message_id.as_deref(), &message_id, &date, &body);
        let recipients: Vec<&str> = std::iter::once(to).chain(cc).collect();
        send(&host, &mb.address, &password, &recipients, &text)?;
        db::asked(db, mail.id, &message_id)?;
        let flow = if new_party.is_some() { "new party, to allocate to an account holder" } else { "to open the party" };
        println!("[mail {}] asked {to} (Cc {}) {flow}, by a reply on the mail", mail.id, cc.unwrap_or("nobody"));
        done += 1;
    }
    Ok(done)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_question_as_a_reply_on_the_thread() {
        let row = json!({"enquiry": {"email": "udaydesai@sudhirpower.com", "subject": "Enquiry - Cable"},
            "problems": ["party not in the list: udaydesai@sudhirpower.com; closest: SUDHIR CEMENT PIPE INDUSTRIES PVT. LTD., SUDHIR POWER PROJECTS LIMITED"]});
        let asked = db::ToAsk {
            id: 1123, mailbox: "entry@gmail.com".into(), sender: "puja@us.com".into(), subject: Some("Fwd: Enquiry - Cable".into()), message_id: None,
            row: row.to_string(), body_text: Some("Dear Touhid, please register.\n\nKindly quote 2 km 3C x 300".into()), date: Some("22 Dec 2026, 17:46".into()),
        };
        let text = question_text(&row, false, &trail(&asked));
        assert!(text.starts_with("Dear Sir/Madam,\r\n\r\nPlease arrange to open a party code for this trailing mail enquiry, as the party is not available in our system.\r\n"));
        assert!(text.contains("Party as written: udaydesai@sudhirpower.com\r\nEmail: udaydesai@sudhirpower.com\r\nSubject: Enquiry - Cable\r\n"));
        assert!(text.contains("Closest names in our list: SUDHIR CEMENT PIPE INDUSTRIES PVT. LTD., SUDHIR POWER PROJECTS LIMITED"));
        // The trailing mail comes after the signature, quoted.
        assert!(text.contains("Enquiry Engine\r\n\r\n---------- Trailing mail ----------\r\nFrom: puja@us.com\r\nDate: 22 Dec 2026, 17:46\r\nSubject: Fwd: Enquiry - Cable\r\n\r\n> Dear Touhid, please register.\r\n>\r\n> Kindly quote 2 km 3C x 300\r\n"));
        // Flow 2: Aniruddha's wording, without the closest names.
        let new_party = question_text(&row, true, "");
        assert!(new_party.starts_with("Dear Sir,\r\n\r\nWith reference to the trailing email enquiry, the party is currently not available in our system. However, as this is a new party, kindly allocate the enquiry to one of our account holders for further processing.\r\n"));
        assert!(!new_party.contains("Closest names"));

        let mail = message("entry@gmail.com", "puja@us.com", Some("enquiry@us.com"), "Fwd: Enquiry - Cable", Some("orig@mail.gmail.com"), "party.1.2@gmail.com", "Wed, 23 Dec 2026 10:00:00 +0000", &text);
        for header in ["To: <puja@us.com>\r\n", "Cc: <enquiry@us.com>\r\n", "In-Reply-To: <orig@mail.gmail.com>\r\n", "References: <orig@mail.gmail.com>\r\n", "Message-ID: <party.1.2@gmail.com>\r\n"] {
            assert!(mail.contains(header), "{header}");
        }
        // The subject is "Re: ..." and the whole mail reads back as sent.
        let parsed = crate::fetch::parse(mail.as_bytes()).unwrap();
        assert_eq!(parsed.subject.as_deref(), Some("Re: Fwd: Enquiry - Cable"));
        assert_eq!(parsed.body_text.as_deref().map(|b| b.replace("\r\n", "\n")), Some(text.replace("\r\n", "\n")));
        assert_eq!(parsed.in_reply_to.as_deref(), Some("orig@mail.gmail.com"));
        assert!(mail.lines().all(|line| !line.starts_with('.')));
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
