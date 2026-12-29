//! The WhatsApp messages of the Laser Power step: one message for every newly saved mail of a category that has a
//! `whatsapp` part in config.toml. The engine only puts the message on the messaging queue (exchange
//! "notifications"); the notification service takes it from there and sends it.

use crate::config::WhatsappTo;
use crate::db::ToTell;
use base64::Engine;
use serde_json::{Value, json};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

/// "reverse_auction" -> "Reverse Auction".
fn title(category: &str) -> String {
    let word = |w: &str| w.chars().take(1).flat_map(char::to_uppercase).chain(w.chars().skip(1)).collect::<String>();
    category.split('_').filter(|w| !w.is_empty()).map(word).collect::<Vec<_>>().join(" ")
}

fn text(category: &str, mail: &ToTell) -> String {
    format!(
        "*{} mail*\n*Subject:* {}\n*From:* {}\n*Date:* {}",
        title(category),
        mail.subject.as_deref().unwrap_or("(no subject)"),
        mail.sender,
        mail.date.as_deref().unwrap_or("(no date)")
    )
}

/// The message as the notification service reads it (its readme, "Publish"). Anything else in it is dropped there.
/// `part` 0 is the mail, 1, 2 … its files: the same id every time for the same message, so a repeat on the queue is dropped.
fn envelope(to: &WhatsappTo, mail_id: i64, part: u16, text: String, document: Option<(&str, &[u8])>) -> Value {
    let mut message = json!({
        "id": format!("6c617372-{part:04x}-4000-8000-{mail_id:012x}"),
        "version": 1,
        "notification_platform": "whatsapp",
        "type": if document.is_some() { "whatsapp_document" } else { "whatsapp_text" },
        "sender": to.sender,
        "recipient": { "to": to.to },
        "text": text,
    });
    // The file itself goes with the message (file_base64): the print has no link anyone may open. WhatsApp works out
    // the kind of file from the name's extension.
    if let Some((file_name, data)) = document {
        message["file_name"] = short_name(file_name).into();
        message["file_base64"] = base64::engine::general_purpose::STANDARD.encode(data).into();
    }
    message
}

/// A file name WhatsApp shows whole and the notification service takes (at most 255): 150 characters, extension kept.
fn short_name(name: &str) -> String {
    const MOST: usize = 150;
    if name.chars().count() <= MOST {
        return name.to_string();
    }
    let (stem, extension) = name.rsplit_once('.').filter(|(_, ext)| ext.len() <= 5).map_or((name, String::new()), |(stem, ext)| (stem, format!(".{ext}")));
    let stem: String = stem.chars().take(MOST - extension.chars().count()).collect();
    format!("{}{extension}", stem.trim_end())
}

pub fn message(category: &str, to: &WhatsappTo, mail: &ToTell) -> Value {
    envelope(to, mail.id, 0, text(category, mail), None)
}

/// Largest PDF sent as a file; a bigger one goes as its Drive link.
const MAX_PDF_BYTES: usize = 20_000_000;
/// Largest request the queue's web API takes (RabbitMQ `management.http.max_body_size`, 20 MiB unless raised).
/// base64 makes a file a third bigger, so today a PDF over about 15 MB also goes as its link.
const QUEUE_BODY_BYTES: usize = 20 * 1024 * 1024;

/// Whether a file of this size, as base64 in one queue message with its caption, still goes through the queue.
fn fits(bytes: usize) -> bool {
    bytes <= MAX_PDF_BYTES && bytes.div_ceil(3) * 4 + 64 * 1024 < QUEUE_BODY_BYTES
}
/// A mail with less text than this says nothing itself ("Please find the attachment"): its file carries it.
const SHORT_BODY: usize = 100;

/// The text after the first of `labels` (any capitals) that holds a digit: "Auction No:- 4000003233" -> "4000003233".
fn after_label(text: &str, labels: &[&str]) -> Option<String> {
    let text = crate::gmail::sheet::squash(text);
    let lower = text.to_ascii_lowercase();
    labels.iter().find_map(|label| {
        lower.match_indices(label).find_map(|(at, _)| {
            let rest = &text[at + label.len()..];
            // A whole label: "auction no" is not the start of "auction notice".
            if label.ends_with(char::is_alphanumeric) && rest.starts_with(char::is_alphanumeric) {
                return None;
            }
            let rest = rest.trim_start_matches([':', '-', '.', ' ', '#']);
            let token = rest.split([' ', ';', ',', '|']).next()?.split("--").next()?.trim_end_matches(['_', '.', ',', ':', ')']);
            token.chars().any(|c| c.is_ascii_digit()).then(|| token.to_string())
        })
    })
}

/// The mail as WhatsApp documents: its attached PDFs, the first with the details as caption, the others with their
/// name; a mail without one goes as its PDF print with the caption. Files that cannot go (not a PDF, or too big) are
/// named in the caption with their Drive link.
/// `parsed` is the saved mail with its files (db::parsed).
pub fn documents(category: &str, to: &WhatsappTo, mailbox: &str, mail: &ToTell, parsed: Option<crate::fetch::Parsed>) -> Vec<Value> {
    let Some(parsed) = parsed else { return vec![message(category, to, mail)] };
    let mut caption = text(category, mail);
    let both = format!("{} {}", mail.subject.as_deref().unwrap_or(""), parsed.body_text.as_deref().unwrap_or(""));
    if let Some(number) = after_label(&both, &["auction no", "auction id", "event id", "auction event", "auction:"]) {
        caption += &format!("\n*Auction:* {number}");
    }
    if let Some(nit) = after_label(&both, &["nit no", "nit number", "nit :"]) {
        caption += &format!("\n*NIT:* {nit}");
    }
    let files: Vec<_> = parsed.attachments.iter().filter(|file| crate::gmail::analyse::carried(file)).collect();
    let is_pdf = |file: &&crate::fetch::Attachment| {
        file.content_type.as_deref() == Some("application/pdf") || file.filename.as_deref().is_some_and(|name| name.to_ascii_lowercase().ends_with(".pdf"))
    };
    let (sent, linked): (Vec<_>, Vec<_>) = files.into_iter().partition(|file| is_pdf(file) && fits(file.data.len()));
    if !sent.is_empty() && parsed.body_text.as_deref().unwrap_or("").trim().chars().count() < SHORT_BODY {
        caption += "\nDetails are in the attached file.";
    }
    if !linked.is_empty() {
        caption += "\n*Files:*";
        for file in linked {
            let name = file.filename.as_deref().unwrap_or("file");
            let link = mail.links.iter().find(|(saved, _)| saved == name).and_then(|(_, link)| link.as_deref()).unwrap_or("(not on Drive)");
            caption += &format!("\n{name}: {link}");
        }
    }
    if sent.is_empty() {
        let print = crate::gmail::print::pdf(mailbox, &parsed);
        let print_name = crate::gmail::sheet::print_name(mail.subject.as_deref().unwrap_or("mail"));
        return vec![envelope(to, mail.id, 0, caption, Some((&print_name, &print)))];
    }
    let mut caption = Some(caption);
    sent.iter()
        .enumerate()
        .map(|(n, file)| {
            let name = file.filename.as_deref().unwrap_or("file.pdf");
            envelope(to, mail.id, n as u16 + 1, caption.take().unwrap_or_else(|| name.to_string()), Some((name, &file.data)))
        })
        .collect()
}

/// The queue's web API, from its address "amqps://user:password@host/vhost": (https address of the host, vhost, login header).
// shortcut: a user or password with %-escapes in the address is used as written; un-escape it here if the queue's login ever has one
fn web_api(queue_url: &str) -> Option<(String, String, String)> {
    let (login, place) = queue_url.split_once("://")?.1.rsplit_once('@')?;
    let (host, vhost) = place.split_once('/').unwrap_or((place, ""));
    // The address may name the queue's own port; the web API is on the usual https port.
    let host = host.split(':').next().filter(|h| !h.is_empty())?;
    // The default vhost is "/", written %2f in a web address.
    let vhost = if vhost.is_empty() { "%2f" } else { vhost };
    let header = format!("Basic {}", base64::engine::general_purpose::STANDARD.encode(login));
    Some((format!("https://{host}"), vhost.to_string(), header))
}

/// Puts the message on the queue. Ok only when a queue took it.
// shortcut: goes over the queue's web API (same host and login as the address), so no AMQP library is needed; fine for
// a few messages a day. Use an AMQP client if the web API is ever closed or the messages become many.
pub fn publish(agent: &ureq::Agent, queue_url: &str, message: &Value) -> Result<()> {
    let (host, vhost, login) = web_api(queue_url).ok_or("the queue address must look like amqps://user:password@host/vhost")?;
    let body = json!({
        // delivery_mode 2: the message is kept if the queue restarts.
        "properties": { "delivery_mode": 2, "content_type": "application/json" },
        // Not used for routing; it shows the platform in the queue's own pages.
        "routing_key": "whatsapp",
        "payload": message.to_string(),
        "payload_encoding": "string",
    });
    let mut response = agent
        .post(&format!("{host}/api/exchanges/{vhost}/notifications/publish"))
        .header("Authorization", &login)
        // Written out: the queue's web API refuses "application/json; charset=utf-8", which is what send_json would say.
        .header("Content-Type", "application/json")
        .send(body.to_string())
        .map_err(|e| format!("the messaging queue could not be reached: {e}"))?;
    let status = response.status().as_u16();
    let answer = response.body_mut().read_to_string().unwrap_or_default();
    // "routed": false = no queue took it: the notification service's queue is not there.
    let routed = serde_json::from_str::<Value>(&answer).ok().and_then(|v| v["routed"].as_bool()) == Some(true);
    if !(200..300).contains(&status) || !routed {
        return Err(format!("the messaging queue did not take the message ({status}): {}", answer.chars().take(200).collect::<String>()).into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn message_as_the_notification_service_reads_it() {
        let to = WhatsappTo { sender: "puja".into(), to: "120363000000000000@g.us".into(), pdf: false };
        let mail = ToTell { id: 291, sender: "buyer@customer.in".into(), subject: Some("REVERSE AUCTION for cable".into()), date: Some("18 Dec 2026, 09:56".into()), raw: Vec::new(), links: Vec::new() };
        let sent = message("reverse_auction", &to, &mail);
        assert_eq!(
            sent,
            json!({
                "id": "6c617372-0000-4000-8000-000000000123",
                "version": 1,
                "notification_platform": "whatsapp",
                "type": "whatsapp_text",
                "sender": "puja",
                "recipient": { "to": "120363000000000000@g.us" },
                "text": "*Reverse Auction mail*\n*Subject:* REVERSE AUCTION for cable\n*From:* buyer@customer.in\n*Date:* 18 Dec 2026, 09:56",
            })
        );
        // The service refuses any field it does not know, so there are exactly these seven.
        assert_eq!(sent.as_object().unwrap().len(), 7);
        // Another mail has another id; a mail without subject or date still gives a text.
        let bare = message("tender_clarification", &to, &ToTell { id: 292, sender: "a@b.in".into(), subject: None, date: None, raw: Vec::new(), links: Vec::new() });
        assert_eq!(bare["id"], "6c617372-0000-4000-8000-000000000124");
        assert_eq!(bare["text"], "*Tender Clarification mail*\n*Subject:* (no subject)\n*From:* a@b.in\n*Date:* (no date)");
    }

    #[test]
    fn auction_numbers_as_the_mails_write_them() {
        let of = |text: &str| after_label(text, &["auction no", "auction id", "event id", "auction event", "auction:"]);
        // BSES (mail 282), Salasar (1165, 1200), Kalpataru (310), from the saved mails.
        assert_eq!(of("The following auction has been changed:\nAuction No:- 4000003233\nAuction Name :- TRG").as_deref(), Some("4000003233"));
        assert_eq!(of("*   Auction ID: R-26-5412\n*   Location: Jaipur").as_deref(), Some("R-26-5412"));
        assert_eq!(of("today's auction event R-26-5412 - DYNAMIC CABLES LIMITED").as_deref(), Some("R-26-5412"));
        assert_eq!(of("invited to participate for the auction event for KALPATARU; training e-auction event Id: LT_IT-b82aba-18-12-2026-10; all").as_deref(), Some("LT_IT-b82aba-18-12-2026-10"));
        assert_eq!(of("Auction:4000003236-AUC_SUPP_1.1KV_2Cx25 Sqmm_Cbl").as_deref(), Some("4000003236-AUC_SUPP_1.1KV_2Cx25"));
        assert_eq!(of("Laser Power : Auction Start Notification 12"), None);
        let nit = |text: &str| after_label(text, &["nit no", "nit number", "nit :"]);
        assert_eq!(nit("SQMM CABLES--- NIT\n No.CMC/BR/26-27/FK/PR/FH/1383---MONDAY-----18.12.2026").as_deref(), Some("CMC/BR/26-27/FK/PR/FH/1383"));
        assert_eq!(nit("REVERSE AUCTION FOR NIT No.CMC/BR/26-27/FK/PR/FH/1383_ RATE CONTRACT").as_deref(), Some("CMC/BR/26-27/FK/PR/FH/1383"));
    }

    #[test]
    fn a_reverse_auction_goes_as_pdf_files() {
        let to = WhatsappTo { sender: "puja".into(), to: "918768957635".into(), pdf: true };
        // Like mail 1075 (WBSEDCL): no text of its own, a PDF, and an Excel sheet.
        let raw = b"From: WBSEDCL <procurementdept@wbsedcl.in>\r\nTo: puja@us.com\r\nSubject: Order through e-Tender followed by Reverse Auction\r\n\
            MIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=\"m\"\r\n\r\n\
            --m\r\nContent-Type: text/plain\r\n\r\nPlease find the attachment.\r\n\
            --m\r\nContent-Type: application/pdf; name=\"43 (8).pdf\"\r\nContent-Disposition: attachment; filename=\"43 (8).pdf\"\r\nContent-Transfer-Encoding: base64\r\n\r\nJVBERi0xLjQK\r\n\
            --m\r\nContent-Type: application/vnd.ms-excel; name=\"BOQ.xls\"\r\nContent-Disposition: attachment; filename=\"BOQ.xls\"\r\nContent-Transfer-Encoding: base64\r\n\r\nAAAA\r\n\
            --m--\r\n";
        let mail = ToTell {
            id: 1075, sender: "procurementdept@wbsedcl.in".into(), subject: Some("Order through e-Tender followed by Reverse Auction".into()), date: Some("21 Dec 2026, 12:10".into()),
            raw: raw.to_vec(), links: vec![("43 (8).pdf".into(), Some("https://drive.google.com/a".into())), ("BOQ.xls".into(), Some("https://drive.google.com/b".into()))],
        };
        // One message: the attached PDF, with the details as caption; no print.
        let sent = documents("reverse_auction", &to, "puja@us.com", &mail, crate::fetch::parse(raw));
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0]["id"], "6c617372-0001-4000-8000-000000000433");
        assert_eq!(sent[0]["type"], "whatsapp_document");
        assert_eq!((&sent[0]["file_name"], &sent[0]["file_base64"]), (&json!("43 (8).pdf"), &json!("JVBERi0xLjQK")));
        assert_eq!(
            sent[0]["text"],
            "*Reverse Auction mail*\n*Subject:* Order through e-Tender followed by Reverse Auction\n*From:* procurementdept@wbsedcl.in\n*Date:* 21 Dec 2026, 12:10\n\
             Details are in the attached file.\n*Files:*\nBOQ.xls: https://drive.google.com/b"
        );
        // Exactly the fields the notification service knows.
        assert_eq!(sent[0].as_object().unwrap().len(), 9);
        // Two attached PDFs: the caption on the first, the second with its name.
        let two = String::from_utf8(raw.to_vec()).unwrap().replace("BOQ.xls", "Spec.pdf").replace("application/vnd.ms-excel", "application/pdf");
        let sent = documents("reverse_auction", &to, "puja@us.com", &mail, crate::fetch::parse(two.as_bytes()));
        assert_eq!(sent.len(), 2);
        assert!(sent[0]["text"].as_str().unwrap().starts_with("*Reverse Auction mail*") && !sent[0]["text"].as_str().unwrap().contains("*Files:*"));
        assert_eq!((&sent[1]["text"], &sent[1]["file_name"]), (&json!("Spec.pdf"), &json!("Spec.pdf")));
        // No attached PDF (only the Excel sheet): the mail's print, with the caption and the sheet's link.
        let no_pdf = String::from_utf8(raw.to_vec()).unwrap().replace("43 (8).pdf", "notes.txt").replace("application/pdf", "text/plain");
        let sent = documents("reverse_auction", &to, "puja@us.com", &mail, crate::fetch::parse(no_pdf.as_bytes()));
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0]["id"], "6c617372-0000-4000-8000-000000000433");
        assert_eq!(sent[0]["file_name"], "Gmail - Order through e-Tender followed by Reverse Auction.pdf");
        let print = base64::engine::general_purpose::STANDARD.decode(sent[0]["file_base64"].as_str().unwrap()).unwrap();
        assert!(print.starts_with(b"%PDF"));
        assert!(sent[0]["text"].as_str().unwrap().ends_with("*Files:*\nnotes.txt: (not on Drive)\nBOQ.xls: https://drive.google.com/b"));
        // Size: the queue takes about 15 MB of PDF in one message; a bigger one goes as its link.
        assert!(fits(15_000_000) && !fits(16_000_000) && !fits(MAX_PDF_BYTES + 1));
        // Gmail's print name of a long subject (mail 309): cut to 150 characters, still a .pdf.
        let long = format!("Gmail - {}.pdf", "KALPATARU PROJECTS INTERNATIONAL LIMITED - TRAINING AUCTION ".repeat(5));
        assert_eq!(short_name(&long).chars().count(), 150);
        assert!(short_name(&long).ends_with("LIMITED.pdf") || short_name(&long).ends_with(".pdf"));
        assert_eq!(short_name("43 (8).pdf"), "43 (8).pdf");
    }

    #[test]
    fn web_address_of_the_queue() {
        // "dXNlcjpwYXNz" is "user:pass".
        let api = |url: &str| web_api(url);
        assert_eq!(api("amqps://user:pass@bird.lmq.cloudamqp.com/myvhost"), Some(("https://bird.lmq.cloudamqp.com".into(), "myvhost".into(), "Basic dXNlcjpwYXNz".into())));
        // With the queue's port, and with the default vhost.
        assert_eq!(api("amqps://user:pass@host.example:5671/v").map(|a| a.0), Some("https://host.example".into()));
        assert_eq!(api("amqp://user:pass@host.example").map(|a| a.1), Some("%2f".into()));
        for bad in ["", "host.example/v", "amqps://host.example/v", "amqps://user:pass@/v"] {
            assert_eq!(api(bad), None, "{bad}");
        }
    }
}
