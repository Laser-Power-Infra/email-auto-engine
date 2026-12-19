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

/// The message as the notification service reads it (its readme, "Publish"). Anything else in it is dropped there.
pub fn message(category: &str, to: &WhatsappTo, mail: &ToTell) -> Value {
    let text = format!(
        "*{} mail*\n*Subject:* {}\n*From:* {}\n*Date:* {}",
        title(category),
        mail.subject.as_deref().unwrap_or("(no subject)"),
        mail.sender,
        mail.date.as_deref().unwrap_or("(no date)")
    );
    json!({
        // The same id every time for the same mail: if a message is put on the queue twice, the service drops the repeat.
        "id": format!("6c617372-0000-4000-8000-{:012x}", mail.id),
        "version": 1,
        "notification_platform": "whatsapp",
        "type": "whatsapp_text",
        "sender": to.sender,
        "recipient": { "to": to.to },
        "text": text,
    })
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
        let to = WhatsappTo { sender: "puja".into(), to: "120363000000000000@g.us".into() };
        let mail = ToTell { id: 291, sender: "buyer@customer.in".into(), subject: Some("REVERSE AUCTION for cable".into()), date: Some("18 Dec 2026, 09:56".into()) };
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
        let bare = message("tender_clarification", &to, &ToTell { id: 292, sender: "a@b.in".into(), subject: None, date: None });
        assert_eq!(bare["id"], "6c617372-0000-4000-8000-000000000124");
        assert_eq!(bare["text"], "*Tender Clarification mail*\n*Subject:* (no subject)\n*From:* a@b.in\n*Date:* (no date)");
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
