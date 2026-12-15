use crate::fetch::{Attachment, Parsed};
use postgres::{Client, NoTls};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

pub fn connect(url: &str) -> Result<Client> {
    // shortcut: no TLS to Postgres, fine for a local or internal database; add postgres-native-tls for a remote one
    let mut db = Client::connect(url, NoTls)?;
    db.batch_execute(include_str!("../schema.sql"))?;
    Ok(db)
}

/// Highest mail number already checked in this folder. None when the folder was never looked at,
/// or when the server renumbered it (uidvalidity changed); duplicates are skipped on save.
pub fn last_uid(db: &mut Client, mailbox: &str, folder: &str, uidvalidity: u32) -> Result<Option<u32>> {
    let row = db.query_opt(
        "SELECT last_uid FROM folder_state WHERE mailbox = $1 AND folder = $2 AND uidvalidity = $3",
        &[&mailbox, &folder, &i64::from(uidvalidity)],
    )?;
    Ok(row.map(|r| r.get::<_, i64>(0) as u32))
}

pub fn set_last_uid(db: &mut Client, mailbox: &str, folder: &str, uidvalidity: u32, uid: u32) -> Result<()> {
    db.execute(
        "INSERT INTO folder_state (mailbox, folder, uidvalidity, last_uid) VALUES ($1, $2, $3, $4)
         ON CONFLICT (mailbox, folder) DO UPDATE SET uidvalidity = $3, last_uid = $4",
        &[&mailbox, &folder, &i64::from(uidvalidity), &i64::from(uid)],
    )?;
    Ok(())
}

/// Saves the mail and its attachments together. Returns false when this mail was already saved.
pub fn save(db: &mut Client, mailbox: &str, folder: &str, mail: &Parsed, raw: &[u8]) -> Result<bool> {
    // One transaction, so a mail is never stored without its attachments.
    let mut tx = db.transaction()?;
    let row = tx.query_opt(
        "INSERT INTO emails (mailbox, folder, message_id, thread_id, in_reply_to, sender, subject, sent_at, body_text, body_html, raw)
         VALUES ($1, $2, $3, $4, $5, $6, $7, to_timestamp(($8::bigint)::double precision), $9, $10, $11)
         ON CONFLICT (mailbox, raw_hash) DO NOTHING
         RETURNING id",
        &[
            &mailbox, &folder, &mail.message_id, &mail.thread_id, &mail.in_reply_to, &mail.sender,
            &mail.subject, &mail.sent_at, &mail.body_text, &mail.body_html, &raw,
        ],
    )?;
    let Some(row) = row else { return Ok(false) };
    let email_id: i64 = row.get(0);
    for file in &mail.attachments {
        tx.execute(
            "INSERT INTO attachments (email_id, filename, content_type, is_inline, data) VALUES ($1, $2, $3, $4, $5)",
            &[&email_id, &file.filename, &file.content_type, &file.is_inline, &file.data],
        )?;
    }
    tx.commit()?;
    Ok(true)
}

/// When the newest saved mail of this mailbox was sent, on the office clock ("MM-DD HH:MM"). None when nothing is saved yet.
pub fn newest_saved(db: &mut Client, mailbox: &str) -> Result<Option<String>> {
    let row = db.query_one("SELECT to_char(max(sent_at) AT TIME ZONE 'Asia/Kolkata', 'MM-DD HH24:MI') FROM emails WHERE mailbox = $1", &[&mailbox])?;
    Ok(row.get(0))
}

/// A saved mail waiting for the analysis step.
pub struct Pending {
    pub id: i64,
    pub mailbox: String,
    pub thread_id: Option<String>,
    pub sender: String,
    pub subject: Option<String>,
    /// When it was sent, on the office clock: "YYYY-MM-DD HH:MM".
    pub sent_local: Option<String>,
    pub body_text: Option<String>,
    /// The HTML form of the body; item tables keep their rows and cells here.
    pub body_html: Option<String>,
}

/// Oldest first, so the first mail of a chain gets its row before a reminder does.
pub fn pending(db: &mut Client, limit: i64) -> Result<Vec<Pending>> {
    let rows = db.query(
        "SELECT id, mailbox, thread_id, sender, subject, body_text, body_html,
                -- shortcut: the office is in India; make this a config value if a mailbox in another time zone is added
                to_char(sent_at AT TIME ZONE 'Asia/Kolkata', 'YYYY-MM-DD HH24:MI')
         FROM emails WHERE status = 'pending' ORDER BY sent_at NULLS LAST, id LIMIT $1",
        &[&limit],
    )?;
    Ok(rows
        .iter()
        .map(|r| Pending { id: r.get(0), mailbox: r.get(1), thread_id: r.get(2), sender: r.get(3), subject: r.get(4), body_text: r.get(5), body_html: r.get(6), sent_local: r.get(7) })
        .collect())
}

pub fn attachments(db: &mut Client, email_id: i64) -> Result<Vec<Attachment>> {
    let rows = db.query(
        "SELECT filename, content_type, is_inline, data FROM attachments WHERE email_id = $1 ORDER BY id",
        &[&email_id],
    )?;
    Ok(rows
        .iter()
        .map(|r| Attachment { filename: r.get(0), content_type: r.get(1), is_inline: r.get(2), data: r.get(3) })
        .collect())
}

/// An earlier mail of the same thread that already has a register row, if there is one: this mail is then likely a reminder.
pub fn earlier_row(db: &mut Client, mail: &Pending) -> Result<Option<i64>> {
    let row = db.query_opt(
        "SELECT id FROM emails
         WHERE mailbox = $1 AND thread_id = $2 AND entry_proposed IS NOT NULL
               AND sent_at < (SELECT sent_at FROM emails WHERE id = $3)
         ORDER BY sent_at, id LIMIT 1",
        &[&mail.mailbox, &mail.thread_id, &mail.id],
    )?;
    Ok(row.map(|r| r.get(0)))
}

pub fn save_analysis(
    db: &mut Client,
    email_id: i64,
    category: &str,
    analysis: &str,
    files_not_read: &[String],
    entry_proposed: Option<&str>,
    // What the LLM call used (the API's `usage` numbers and model); None when a rule made the answer without a call.
    usage: Option<(&str, &str)>,
) -> Result<()> {
    db.execute(
        "UPDATE emails SET status = 'analysed', category = $2, analysis = ($3::text)::jsonb,
                analysed_at = now(), error = NULL, files_not_read = $4, entry_proposed = ($5::text)::jsonb,
                usage = ($6::text)::jsonb, model = $7
         WHERE id = $1",
        &[&email_id, &category, &analysis, &files_not_read, &entry_proposed, &usage.map(|u| u.0), &usage.map(|u| u.1)],
    )?;
    Ok(())
}

/// The `usage` numbers of every LLM call of the last 24 hours, for the money limit.
pub fn usage_last_day(db: &mut Client) -> Result<Vec<String>> {
    let rows = db.query("SELECT usage::text FROM emails WHERE usage IS NOT NULL AND analysed_at > now() - interval '24 hours'", &[])?;
    Ok(rows.iter().map(|r| r.get(0)).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fetch::parse;

    #[test]
    #[ignore = "needs a database: set DATABASE_URL and run with --include-ignored"]
    fn save_thread_attachments_and_analysis() {
        let mut db = connect(&std::env::var("DATABASE_URL").unwrap()).unwrap();
        let clear = "DELETE FROM emails WHERE mailbox = 'test@local'; DELETE FROM folder_state WHERE mailbox = 'test@local'";
        db.batch_execute(clear).unwrap();

        // First mail of a chain.
        let raw = b"From: a@b.com\r\nMessage-ID: <first@b.com>\r\nDate: Thu, 10 Dec 2026 10:30:00 +0530\r\n\r\nhi\r\n";
        let mail = parse(raw).unwrap();
        assert!(save(&mut db, "test@local", "INBOX", &mail, raw).unwrap());
        // the same mail seen again in Trash is not saved twice
        assert!(!save(&mut db, "test@local", "Trash", &mail, raw).unwrap());

        // A reply with one attachment: a new row in the same thread.
        let raw_reply = b"From: a@b.com\r\nMessage-ID: <second@b.com>\r\nIn-Reply-To: <ours@x.com>\r\n\
            References: <first@b.com> <ours@x.com>\r\nDate: Fri, 11 Dec 2026 10:30:00 +0530\r\n\
            MIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=\"XX\"\r\n\r\n\
            --XX\r\nContent-Type: text/plain\r\n\r\nsee file\r\n\
            --XX\r\nContent-Type: application/pdf; name=\"q.pdf\"\r\nContent-Disposition: attachment; filename=\"q.pdf\"\r\n\
            Content-Transfer-Encoding: base64\r\n\r\nJVBERi0xLjQK\r\n--XX--\r\n";
        let reply = parse(raw_reply).unwrap();
        assert!(save(&mut db, "test@local", "INBOX", &reply, raw_reply).unwrap());

        let rows = db
            .query(
                "SELECT thread_id, in_reply_to, status, folder, to_char(sent_at AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI')
                 FROM emails WHERE mailbox = 'test@local' ORDER BY sent_at",
                &[],
            )
            .unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].get::<_, Option<String>>(0).as_deref(), Some("first@b.com"));
        assert_eq!(rows[1].get::<_, Option<String>>(0).as_deref(), Some("first@b.com"));
        assert_eq!(rows[0].get::<_, Option<String>>(1), None);
        assert_eq!(rows[1].get::<_, Option<String>>(1).as_deref(), Some("ours@x.com"));
        assert_eq!(rows[0].get::<_, String>(2), "pending");
        assert_eq!(rows[0].get::<_, String>(3), "INBOX");
        assert_eq!(rows[0].get::<_, String>(4), "2026-12-10 05:00");

        // Oldest pending first; the reply carries its attachment.
        let waiting: Vec<Pending> = pending(&mut db, 100).unwrap().into_iter().filter(|p| p.mailbox == "test@local").collect();
        assert_eq!(waiting.len(), 2);
        let files = attachments(&mut db, waiting[1].id).unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].filename.as_deref(), Some("q.pdf"));
        assert_eq!(files[0].data, b"%PDF-1.4\n");
        let size: i32 = db.query_one("SELECT size_bytes FROM attachments WHERE email_id = $1", &[&waiting[1].id]).unwrap().get(0);
        assert_eq!(size, 9);

        // Once the first mail has its row, the reply in the same thread can point at it.
        assert_eq!(earlier_row(&mut db, &waiting[1]).unwrap(), None);
        assert_eq!(waiting[0].sent_local.as_deref(), Some("2026-12-10 10:30"));
        let not_read = ["big.zip (too large)".to_string()];
        let usage = Some((r#"{"input_tokens":1200,"output_tokens":300}"#, "claude-haiku-5-5"));
        save_analysis(&mut db, waiting[0].id, "enquiry", r#"{"summary":"asks for a price"}"#, &not_read, Some(r#"{"problems":[]}"#), usage).unwrap();
        let saved = db.query_one("SELECT usage->>'input_tokens', model FROM emails WHERE id = $1", &[&waiting[0].id]).unwrap();
        assert_eq!((saved.get::<_, String>(0).as_str(), saved.get::<_, String>(1).as_str()), ("1200", "claude-haiku-5-5"));
        assert!(usage_last_day(&mut db).unwrap().iter().any(|u| u.contains("1200")));
        let proposed: String = db.query_one("SELECT entry_proposed::text FROM emails WHERE id = $1", &[&waiting[0].id]).unwrap().get(0);
        assert_eq!(proposed, r#"{"problems": []}"#);
        assert_eq!(earlier_row(&mut db, &waiting[1]).unwrap(), Some(waiting[0].id));
        assert_eq!(earlier_row(&mut db, &waiting[0]).unwrap(), None);
        let row = db.query_one("SELECT status, category, files_not_read FROM emails WHERE id = $1", &[&waiting[0].id]).unwrap();
        assert_eq!(row.get::<_, String>(0), "analysed");
        assert_eq!(row.get::<_, String>(1), "enquiry");
        assert_eq!(row.get::<_, Vec<String>>(2), vec!["big.zip (too large)"]);

        assert_eq!(last_uid(&mut db, "test@local", "INBOX", 7).unwrap(), None);
        set_last_uid(&mut db, "test@local", "INBOX", 7, 42).unwrap();
        assert_eq!(last_uid(&mut db, "test@local", "INBOX", 7).unwrap(), Some(42));
        // folder renumbered by the server: as if it was never looked at
        assert_eq!(last_uid(&mut db, "test@local", "INBOX", 8).unwrap(), None);

        db.batch_execute(clear).unwrap();
    }
}
