use crate::fetch::{Attachment, Parsed};
use postgres::{Client, NoTls};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

pub fn connect(url: &str) -> Result<Client> {
    let mut db = open(url)?;
    db.batch_execute(include_str!("../schema.sql"))?;
    Ok(db)
}

/// A connection that leaves the tables as they are: the GTP feed only reads, and the engine's own cycle keeps them up to date.
pub fn open(url: &str) -> Result<Client> {
    // shortcut: no TLS to Postgres, fine for a local or internal database; add postgres-native-tls for a remote one
    Ok(Client::connect(url, NoTls)?)
}

/// One mail of a docket, as the GTP feed gives it out.
pub struct FeedMail {
    pub id: i64,
    pub thread_id: Option<String>,
    pub subject: Option<String>,
    /// "YYYY-MM-DD HH:MM:SS" on the office clock.
    pub date: Option<String>,
    pub sender: String,
    pub body_text: Option<String>,
    /// How sure the link between the docket's register row and this mail's thread is: "high", "medium" or "low".
    pub confidence: &'static str,
}

/// The mails of the docket whose register row is `row`: the mail the row was made from, and every other saved mail
/// of its thread, oldest first. The mail is found the way compare.ps1 does it, best rule first:
/// 1 same Reference No, 2 same subject and customer address, 3 same subject, 4 same customer address and enquiry date.
pub fn docket_mails(db: &mut Client, row: &crate::gmail::sheet::DocketRow) -> Result<Vec<FeedMail>> {
    // Subjects are compared without "Fwd:", case, spaces and punctuation.
    let key = |text: &str| format!(r"regexp_replace(regexp_replace(lower({text}), '^(\s*(fwd?|re)\s*:)+', ''), '[^a-z0-9]', '', 'g')");
    let sql = format!(
        "WITH hit AS (
             SELECT id, mailbox, thread_id,
                    CASE WHEN $1::text <> '' AND upper(p->>'reference_no') = upper($1::text) THEN 1
                         WHEN {row_key} <> '' AND {mail_key} = {row_key} AND lower(p->>'email') = lower($3::text) THEN 2
                         WHEN {row_key} <> '' AND {mail_key} = {row_key} THEN 3
                         WHEN $3::text LIKE '%@%' AND $4::text <> '' AND lower(p->>'email') = lower($3::text)
                              AND left(p->>'enquiry_date', 10) = left($4::text, 10) THEN 4
                    END AS rule
             FROM (SELECT id, mailbox, thread_id, entry_proposed->'enquiry' AS p FROM emails WHERE entry_proposed IS NOT NULL) m
         ), best AS (SELECT * FROM hit WHERE rule = (SELECT min(rule) FROM hit))
         SELECT e.id, e.thread_id, e.subject, to_char(e.sent_at AT TIME ZONE 'Asia/Kolkata', 'YYYY-MM-DD HH24:MI:SS'),
                e.sender, e.body_text, (SELECT min(rule) FROM hit)
         FROM emails e
         WHERE EXISTS (SELECT 1 FROM best b WHERE b.id = e.id OR (e.thread_id IS NOT NULL AND b.mailbox = e.mailbox AND b.thread_id = e.thread_id))
         ORDER BY e.sent_at NULLS LAST, e.id LIMIT 100",
        row_key = key("$2::text"),
        mail_key = key("p->>'subject'"),
    );
    let rows = db.query(sql.as_str(), &[&row.reference_no, &row.subject, &row.email, &row.enquiry_date])?;
    Ok(rows
        .iter()
        .map(|r| FeedMail {
            id: r.get(0),
            thread_id: r.get(1),
            subject: r.get(2),
            date: r.get(3),
            sender: r.get(4),
            body_text: r.get(5),
            confidence: match r.get::<_, i32>(6) {
                1 | 2 => "high",
                3 => "medium",
                _ => "low",
            },
        })
        .collect())
}

/// A file of a mail, for the GTP feed's list.
pub struct FeedFile {
    pub id: i64,
    pub email_id: i64,
    pub name: String,
    pub size: i32,
}

/// Pictures placed inside the body are almost always logos, so the feed leaves them out, as the entry form's file list does.
/// The mail's PDF print is not one of its files.
const A_REAL_FILE: &str = "a.kind = 'file' AND a.filename IS NOT NULL AND NOT (a.is_inline AND coalesce(a.content_type, '') LIKE 'image/%')";

pub fn feed_files(db: &mut Client, email_ids: &[i64]) -> Result<Vec<FeedFile>> {
    let sql = format!("SELECT a.id, a.email_id, a.filename, a.size_bytes FROM attachments a WHERE a.email_id = ANY($1) AND {A_REAL_FILE} ORDER BY a.email_id, a.id");
    let rows = db.query(sql.as_str(), &[&email_ids])?;
    Ok(rows.iter().map(|r| FeedFile { id: r.get(0), email_id: r.get(1), name: r.get(2), size: r.get::<_, Option<i32>>(3).unwrap_or(0) }).collect())
}

/// One attachment as (name, type, content, or else its Drive file id), only when its mail's thread has a register row:
/// the feed never serves a file of a mail that is no enquiry.
pub fn feed_file(db: &mut Client, id: i64) -> Result<Option<(String, Option<String>, Option<Vec<u8>>, Option<String>)>> {
    let sql = format!(
        "SELECT a.filename, a.content_type, a.data, a.drive_file_id FROM attachments a JOIN emails e ON e.id = a.email_id
         WHERE a.id = $1 AND {A_REAL_FILE}
           AND EXISTS (SELECT 1 FROM emails r WHERE r.entry_proposed IS NOT NULL
                       AND (r.id = e.id OR (e.thread_id IS NOT NULL AND r.mailbox = e.mailbox AND r.thread_id = e.thread_id)))"
    );
    Ok(db.query_opt(sql.as_str(), &[&id])?.map(|r| (r.get(0), r.get(1), r.get(2), r.get(3))))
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

/// A newly saved mail: its number in the database, and one log line per file put on Drive or left out.
pub struct Saved {
    pub id: i64,
    pub files: Vec<String>,
}

/// Saves the mail and its attachments together. Returns None when this mail was already saved.
/// With `[drive]` each file (and a sales mail's PDF print) goes to Drive first and the row keeps its link instead.
/// `category` None: a sales mail, it waits for the analysis step ('pending'). With a category (the Laser Power step
/// already knows it) the mail is only kept: status 'saved', no step picks it up.
pub fn save(db: &mut Client, mailbox: &str, folder: &str, mail: &Parsed, raw: &[u8], category: Option<&str>) -> Result<Option<Saved>> {
    // One transaction, so a mail is never stored without its attachments. A failed upload undoes the mail too, so
    // the next cycle tries it again.
    // shortcut: files uploaded before such a failure stay on Drive and are uploaded once more; fine while failures are rare
    let mut tx = db.transaction()?;
    let row = tx.query_opt(
        "INSERT INTO emails (mailbox, folder, message_id, thread_id, in_reply_to, sender, subject, sent_at, body_text, body_html, raw, raw_hash, category, status)
         VALUES ($1, $2, $3, $4, $5, $6, $7, to_timestamp(($8::bigint)::double precision), $9, $10, $11, sha256($11),
                 $12, CASE WHEN $12::text IS NULL THEN 'pending' ELSE 'saved' END)
         ON CONFLICT (mailbox, raw_hash) DO NOTHING
         RETURNING id",
        &[
            &mailbox, &folder, &mail.message_id, &mail.thread_id, &mail.in_reply_to, &mail.sender,
            &mail.subject, &mail.sent_at, &mail.body_text, &mail.body_html, &raw, &category,
        ],
    )?;
    let Some(row) = row else { return Ok(None) };
    let email_id: i64 = row.get(0);
    let print = crate::drive::print(mailbox, mail, category);
    let files = mail.attachments.iter().map(|file| (file, "file")).chain(print.iter().map(|file| (file, "print")));
    let (mut lines, mut logos) = (Vec::new(), 0);
    for (file, kind) in files {
        let kept = crate::drive::keep(mailbox, email_id, file)?;
        let name = file.filename.as_deref().unwrap_or("(no name)");
        match (&kept.drive_link, &kept.data) {
            (Some(link), _) => lines.push(format!("on Drive{}: {name} {link}", if kind == "print" { " (the mail as PDF)" } else { "" })),
            (None, None) => logos += 1,
            (None, Some(_)) => {}
        }
        tx.execute(
            "INSERT INTO attachments (email_id, filename, content_type, is_inline, data, size_bytes, kind, drive_file_id, drive_link)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)",
            &[&email_id, &file.filename, &file.content_type, &file.is_inline, &kept.data, &(file.data.len() as i32), &kind, &kept.drive_file_id, &kept.drive_link],
        )?;
    }
    // Every file is on Drive (or in the table) now, so the stored mail keeps only its text; a failed upload above
    // undid the whole save, and the mail is read again next cycle.
    let light = crate::fetch::without_files(raw);
    if light.len() < raw.len() {
        tx.execute("UPDATE emails SET raw = $2 WHERE id = $1", &[&email_id, &light])?;
    }
    tx.commit()?;
    if logos > 0 {
        lines.push(format!("{logos} picture(s) inside the body (logos) left out"));
    }
    Ok(Some(Saved { id: email_id, files: lines }))
}

/// A saved mail whose WhatsApp message still has to go.
#[derive(Clone)]
pub struct ToTell {
    pub id: i64,
    pub sender: String,
    pub subject: Option<String>,
    /// "DD Mon YYYY, HH:MM" on the office clock.
    pub date: Option<String>,
    /// The mail as received, for its PDF print and its files (`pdf = true` of the category).
    pub raw: Vec<u8>,
    /// Name and Drive link of each saved file, for a file that cannot go on WhatsApp itself.
    pub links: Vec<(String, Option<String>)>,
}

/// The saved mails of this mailbox and category that were not told on WhatsApp yet, oldest first. Only mails of the
/// last day: switching a group on (or back on) never sends old mails to it.
// shortcut: a mail the engine could not tell for a whole day (engine or queue down) is never told; mark-and-resend by hand
pub fn to_tell(db: &mut Client, mailbox: &str, category: &str) -> Result<Vec<ToTell>> {
    let rows = db.query(
        "SELECT id, sender, subject, to_char(sent_at AT TIME ZONE 'Asia/Kolkata', 'DD Mon YYYY, HH24:MI'), raw,
                (SELECT json_agg(json_build_array(coalesce(filename, ''), drive_link) ORDER BY a.id)::text FROM attachments a WHERE a.email_id = e.id)
         FROM emails e
         WHERE mailbox = $1 AND category = $2 AND status = 'saved' AND notified_at IS NULL
           AND coalesce(sent_at, created_at) > now() - interval '1 day'
         ORDER BY sent_at NULLS LAST, id LIMIT 5",
        &[&mailbox, &category],
    )?;
    Ok(rows
        .iter()
        .map(|r| {
            let links = r.get::<_, Option<String>>(5).and_then(|text| serde_json::from_str(&text).ok()).unwrap_or_default();
            ToTell { id: r.get(0), sender: r.get(1), subject: r.get(2), date: r.get(3), raw: r.get(4), links }
        })
        .collect())
}

/// Marks the mail as told: its WhatsApp message is on the queue.
pub fn told(db: &mut Client, email_id: i64) -> Result<()> {
    db.execute("UPDATE emails SET notified_at = now() WHERE id = $1", &[&email_id])?;
    Ok(())
}

/// Marks the mail as never to be told: the LLM check said it is not about its category. The reason goes in `error`.
pub fn not_told(db: &mut Client, email_id: i64, why: &str) -> Result<()> {
    db.execute("UPDATE emails SET status = 'not_told', error = $2 WHERE id = $1", &[&email_id, &why])?;
    Ok(())
}

/// One Sent folder, as the Laser Power step keeps its notes (table `relayed`).
pub struct SentFolder<'a> {
    pub mailbox: &'a str,
    pub folder: &'a str,
    pub uidvalidity: u32,
}

/// The mail numbers the Laser Power step is finished with: sent, refused by the API, or set aside.
pub fn relay_done(db: &mut Client, at: &SentFolder) -> Result<Vec<u32>> {
    let rows = db.query(
        "SELECT uid FROM relayed WHERE mailbox = $1 AND folder = $2 AND uidvalidity = $3 AND result IS NOT NULL",
        &[&at.mailbox, &at.folder, &i64::from(at.uidvalidity)],
    )?;
    Ok(rows.iter().map(|r| r.get::<_, i64>(0) as u32).collect())
}

/// Counts a try at a mail, before the mail is downloaded. A mail that kills the program never gets its result,
/// so `relay_give_up` finds it after the restarts.
pub fn relay_try(db: &mut Client, at: &SentFolder, uid: u32) -> Result<()> {
    db.execute(
        "INSERT INTO relayed (mailbox, folder, uidvalidity, uid, tries) VALUES ($1, $2, $3, $4, 1)
         ON CONFLICT (mailbox, folder, uidvalidity, uid) DO UPDATE SET tries = relayed.tries + 1",
        &[&at.mailbox, &at.folder, &i64::from(at.uidvalidity), &i64::from(uid)],
    )?;
    Ok(())
}

/// Notes how the try ended. `result` None = the API was not ready: the mail still has to be sent and gets its try back.
/// The downloaded bytes are counted either way, for the daily limit.
pub fn relay_note(db: &mut Client, at: &SentFolder, uid: u32, size: usize, result: Option<&str>, message_id: Option<&str>, subject: Option<&str>) -> Result<()> {
    db.execute(
        "UPDATE relayed SET result = $5, tries = tries - CASE WHEN $5::text IS NULL THEN 1 ELSE 0 END,
                size_bytes = size_bytes + $6, message_id = $7, subject = $8, at = now()
         WHERE mailbox = $1 AND folder = $2 AND uidvalidity = $3 AND uid = $4",
        &[&at.mailbox, &at.folder, &i64::from(at.uidvalidity), &i64::from(uid), &result, &(size as i64), &message_id, &subject],
    )?;
    Ok(())
}

/// Sets aside the mails the step already failed on 3 times without a result. Returns their numbers, each only once.
pub fn relay_give_up(db: &mut Client, at: &SentFolder) -> Result<Vec<u32>> {
    let rows = db.query(
        "UPDATE relayed SET result = 'the engine failed on this mail 3 times', at = now()
         WHERE mailbox = $1 AND folder = $2 AND uidvalidity = $3 AND result IS NULL AND tries >= 3 RETURNING uid",
        &[&at.mailbox, &at.folder, &i64::from(at.uidvalidity)],
    )?;
    Ok(rows.iter().map(|r| r.get::<_, i64>(0) as u32).collect())
}

/// Bytes downloaded from this mailbox by the Laser Power step in the last 24 hours.
pub fn relay_bytes_last_day(db: &mut Client, mailbox: &str) -> Result<i64> {
    let row = db.query_one("SELECT coalesce(sum(size_bytes), 0)::bigint FROM relayed WHERE mailbox = $1 AND at > now() - interval '24 hours'", &[&mailbox])?;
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

/// The waiting mails of `mailboxes` (the sales register step gives its own, so the mails of another flow are never taken).
/// Oldest first, so the first mail of a chain gets its row before a reminder does.
pub fn pending(db: &mut Client, limit: i64, mailboxes: &[String]) -> Result<Vec<Pending>> {
    // A reply to a question about the party is read by party.rs, never as an enquiry (as in party_answers).
    let sql = format!(
        "SELECT id, mailbox, thread_id, sender, subject, body_text, body_html,
                -- shortcut: the office is in India; make this a config value if a mailbox in another time zone is added
                to_char(sent_at AT TIME ZONE 'Asia/Kolkata', 'YYYY-MM-DD HH24:MI')
         FROM emails a WHERE status = 'pending' AND mailbox = ANY($2) AND NOT EXISTS (SELECT 1 FROM emails q WHERE {ANSWERS})
         ORDER BY sent_at NULLS LAST, id LIMIT $1"
    );
    let rows = db.query(sql.as_str(), &[&limit, &mailboxes])?;
    Ok(rows
        .iter()
        .map(|r| Pending { id: r.get(0), mailbox: r.get(1), thread_id: r.get(2), sender: r.get(3), subject: r.get(4), body_text: r.get(5), body_html: r.get(6), sent_local: r.get(7) })
        .collect())
}

/// Counts the tries at a mail: +1 before work on it starts, -1 when it only has to wait for the LLM.
/// A mail that kills the program never gives its try back, so `give_up` finds it after the restarts.
pub fn tries(db: &mut Client, email_id: i64, change: i32) -> Result<()> {
    db.execute("UPDATE emails SET attempts = attempts + $2 WHERE id = $1", &[&email_id, &change])?;
    Ok(())
}

/// Sets aside the waiting mails of `mailboxes` the engine already failed on 3 times, so one bad mail cannot hold up the
/// others for good. Returns them as (id, subject), each only once.
pub fn give_up(db: &mut Client, mailboxes: &[String]) -> Result<Vec<(i64, Option<String>)>> {
    let rows = db.query(
        "UPDATE emails SET status = 'failed', error = 'the engine failed on this mail 3 times'
         WHERE status = 'pending' AND attempts >= 3 AND mailbox = ANY($1) RETURNING id, subject",
        &[&mailboxes],
    )?;
    Ok(rows.iter().map(|r| (r.get(0), r.get(1))).collect())
}

/// The saved mail with its files. A file taken out of the stored mail (fetch::without_files) comes from the attachments
/// table, or else from Drive; a Drive failure is an error, so the step waits and tries again next cycle.
/// Mails saved before 29 Dec 2026 still hold their files.
pub fn parsed(db: &mut Client, email_id: i64) -> Result<Option<Parsed>> {
    let raw: Vec<u8> = db.query_one("SELECT raw FROM emails WHERE id = $1", &[&email_id])?.get(0);
    let Some(mut mail) = crate::fetch::parse(&raw) else { return Ok(None) };
    if mail.attachments.iter().all(|file| !file.data.is_empty()) {
        return Ok(Some(mail));
    }
    let kept = db.query("SELECT filename, data, drive_file_id FROM attachments WHERE email_id = $1 AND kind = 'file' ORDER BY id", &[&email_id])?;
    let name = |row: &postgres::Row| row.get::<_, Option<String>>(0);
    for (n, file) in mail.attachments.iter_mut().enumerate().filter(|(_, file)| file.data.is_empty()) {
        // Saved in the mail's own order; the name guards that.
        let Some(row) = kept.get(n).filter(|row| name(row) == file.filename).or_else(|| kept.iter().find(|row| name(row) == file.filename)) else { continue };
        file.data = match (row.get::<_, Option<Vec<u8>>>(1), row.get::<_, Option<String>>(2)) {
            (Some(data), _) => data,
            (None, Some(drive_file)) => crate::drive::download(&drive_file).map_err(|e| format!("mail {email_id}, file {:?} from Drive: {e}", file.filename))?,
            (None, None) => continue,
        };
    }
    Ok(Some(mail))
}

/// The mail's files (db::parsed).
pub fn attachments(db: &mut Client, email_id: i64) -> Result<Vec<Attachment>> {
    Ok(parsed(db, email_id)?.map(|mail| mail.attachments).unwrap_or_default())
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

/// Puts an analysed mail in line for the write step. A mail already written or refused is never put in line again.
pub fn queue_write(db: &mut Client, email_id: i64) -> Result<()> {
    db.execute("UPDATE emails SET write_state = 'waiting' WHERE id = $1 AND write_state IS NULL", &[&email_id])?;
    Ok(())
}

/// A "do not create" reply (mail `reply`) on the request with this subject: the latest such request of the mailbox that
/// is not called off yet. Not written yet: refused at once. Written (it has a register row): set to 'cancel', and the
/// write step deletes the row. The note for the log, or None when no such request was found.
// shortcut: a call-off that comes while the request waits for a party answer is read as that answer (party.rs), not here
pub fn call_off(db: &mut Client, reply: &Pending, request: &str) -> Result<Option<String>> {
    let found = db.query_opt(
        "SELECT id, sheet_row_id FROM emails WHERE mailbox = $1 AND id <> $2 AND lower(trim(subject)) = lower($3)
           AND write_state IS NOT NULL AND write_state NOT IN ('cancel', 'cancelled') ORDER BY id DESC LIMIT 1",
        &[&reply.mailbox, &reply.id, &request],
    )?;
    let Some((id, row_id)) = found.map(|r| (r.get::<_, i64>(0), r.get::<_, Option<i64>>(1))) else { return Ok(None) };
    let (state, note) = match row_id {
        Some(_) => ("cancel", format!("called off by mail {}: the register row is deleted", reply.id)),
        None => ("refused", format!("called off by mail {} before it was written", reply.id)),
    };
    db.execute("UPDATE emails SET write_state = $2, write_note = $3 WHERE id = $1", &[&id, &state, &note])?;
    Ok(Some(format!("mail {id} {note}")))
}

/// The written rows to delete from the register, called off by their sender: (mail id, register row id, Docket No).
pub fn to_cancel(db: &mut Client) -> Result<Vec<(i64, i64, Option<String>)>> {
    let rows = db.query("SELECT id, sheet_row_id, docket_no FROM emails WHERE write_state = 'cancel' AND sheet_row_id IS NOT NULL ORDER BY id", &[])?;
    Ok(rows.iter().map(|r| (r.get(0), r.get(1), r.get(2))).collect())
}

/// A mail the write step still has work on.
pub struct ToWrite {
    pub id: i64,
    /// 'waiting', 'row' or 'items': what is already in Smartsheet (schema.sql).
    pub state: String,
    /// `entry_proposed`, as text.
    pub row: String,
    pub docket_no: Option<String>,
    pub sheet_row_id: Option<i64>,
}

/// The mails the write step still has work on, oldest first, so dockets are numbered in the order the mails came.
pub fn to_write(db: &mut Client, limit: i64) -> Result<Vec<ToWrite>> {
    let rows = db.query(
        "SELECT id, write_state, entry_proposed::text, docket_no, sheet_row_id FROM emails
         WHERE write_state IN ('waiting', 'row', 'items') AND entry_proposed IS NOT NULL ORDER BY sent_at NULLS LAST, id LIMIT $1",
        &[&limit],
    )?;
    Ok(rows.iter().map(|r| ToWrite { id: r.get(0), state: r.get(1), row: r.get(2), docket_no: r.get(3), sheet_row_id: r.get(4) }).collect())
}

/// Notes how far the write step got with a mail. An empty value keeps what was noted before.
pub fn write_progress(db: &mut Client, email_id: i64, state: &str, docket_no: Option<&str>, sheet_row_id: Option<i64>, note: Option<&str>) -> Result<()> {
    db.execute(
        "UPDATE emails SET write_state = $2, docket_no = COALESCE($3, docket_no), sheet_row_id = COALESCE($4, sheet_row_id),
                write_note = COALESCE($5, write_note) WHERE id = $1",
        &[&email_id, &state, &docket_no, &sheet_row_id, &note],
    )?;
    Ok(())
}

/// Written mails of the last 30 days whose item rows may still lack the register's Utility:
/// (id, Docket No, register row id, `entry_proposed` as text).
pub fn to_backfill(db: &mut Client) -> Result<Vec<(i64, String, i64, String)>> {
    let rows = db.query(
        "SELECT id, docket_no, sheet_row_id, entry_proposed::text FROM emails
         WHERE write_state = 'written' AND docket_no IS NOT NULL AND sheet_row_id IS NOT NULL AND entry_proposed IS NOT NULL
           AND COALESCE(sent_at, analysed_at) > now() - interval '30 days' ORDER BY id",
        &[],
    )?;
    Ok(rows.iter().map(|r| (r.get(0), r.get(1), r.get(2), r.get(3))).collect())
}

/// The SQL test that mail `a` answers the question about the party asked on mail `q`: it replies to the question, or
/// carries its Message-ID (a later mail of the same trail: References), or is a later mail of the asked mail's thread
/// while the question is still open.
// shortcut: the Message-ID is looked for in the whole saved mail, fine while few mails wait; keep References in a column if many do
const ANSWERS: &str = "q.mailbox = a.mailbox AND q.party_asked_id IS NOT NULL
     AND (a.in_reply_to = q.party_asked_id OR position(convert_to(q.party_asked_id, 'UTF8') IN a.raw) > 0
          OR (q.write_state = 'party_asked' AND a.thread_id IS NOT NULL AND a.thread_id = q.thread_id AND a.sent_at > q.party_asked_at))";

/// The enquiries of this customer address from the 3 days before mail `id`, newest first; repeats left out
/// (they point to their first mail, which is in the list itself).
pub fn earlier_enquiries(db: &mut Client, id: i64, email: &str) -> Result<Vec<crate::gmail::repeat::Earlier>> {
    let rows = db.query(
        "SELECT e.id, coalesce(e.entry_proposed->'enquiry'->>'subject', e.subject, ''),
                coalesce(e.analysis->'entry'->>'enquiry_datetime', to_char(e.sent_at AT TIME ZONE 'Asia/Kolkata', 'YYYY-MM-DD HH24:MI'), ''),
                e.docket_no, e.entry_proposed->'enquiry'->>'reference_no', coalesce(e.entry_proposed->'items', '[]')::text, left(coalesce(e.body_text, ''), 3000)
         FROM emails e, emails m
         WHERE m.id = $1 AND e.id <> m.id AND e.mailbox = m.mailbox AND e.entry_proposed IS NOT NULL
           AND lower(e.entry_proposed->'enquiry'->>'email') = lower($2) AND coalesce(e.write_state, '') <> 'duplicate'
           AND e.sent_at <= m.sent_at AND e.sent_at > m.sent_at - interval '3 days'
         ORDER BY e.sent_at DESC, e.id DESC LIMIT 5",
        &[&id, &email],
    )?;
    Ok(rows
        .iter()
        .map(|r| crate::gmail::repeat::Earlier { id: r.get(0), subject: r.get(1), when: r.get(2), docket: r.get(3), reference: r.get(4), items: r.get(5), body: r.get(6) })
        .collect())
}

/// Notes the earlier mail this one repeats or corrects. A repeat is never written: 'duplicate', with the reason.
pub fn mark_repeat(db: &mut Client, id: i64, same_as: i64, duplicate: bool, note: &str) -> Result<()> {
    db.execute(
        "UPDATE emails SET same_as = $2, write_state = CASE WHEN $3 THEN 'duplicate' ELSE write_state END,
                write_note = CASE WHEN $3 THEN $4 ELSE write_note END WHERE id = $1",
        &[&id, &same_as, &duplicate, &note],
    )?;
    Ok(())
}

/// A row held because its party is not in the list: its forwarder is to be asked (party.rs).
pub fn ask_party(db: &mut Client, id: i64) -> Result<()> {
    db.execute("UPDATE emails SET write_state = 'ask_party' WHERE id = $1 AND write_state IS NULL", &[&id])?;
    Ok(())
}

/// A mail whose forwarder is to be asked for the party.
pub struct ToAsk {
    pub id: i64,
    pub mailbox: String,
    pub sender: String,
    pub subject: Option<String>,
    pub message_id: Option<String>,
    /// `entry_proposed`, as text.
    pub row: String,
    /// For the trailing mail under the question: its text, and when it was sent ("DD Mon YYYY, HH:MM", office clock).
    pub body_text: Option<String>,
    pub date: Option<String>,
    /// The mail as received, forwarded under the question with its formatting and files.
    pub raw: Vec<u8>,
}

pub fn to_ask(db: &mut Client) -> Result<Vec<ToAsk>> {
    let rows = db.query(
        "SELECT id, mailbox, sender, subject, message_id, entry_proposed::text, body_text, to_char(sent_at AT TIME ZONE 'Asia/Kolkata', 'DD Mon YYYY, HH24:MI'), raw
         FROM emails WHERE write_state = 'ask_party' AND entry_proposed IS NOT NULL ORDER BY sent_at NULLS LAST, id LIMIT 20",
        &[],
    )?;
    Ok(rows
        .iter()
        .map(|r| ToAsk { id: r.get(0), mailbox: r.get(1), sender: r.get(2), subject: r.get(3), message_id: r.get(4), row: r.get(5), body_text: r.get(6), date: r.get(7), raw: r.get(8) })
        .collect())
}

/// The question went out: the mail waits for the reply on its thread.
pub fn asked(db: &mut Client, id: i64, message_id: &str) -> Result<()> {
    db.execute("UPDATE emails SET write_state = 'party_asked', party_asked_id = $2, party_asked_at = now() WHERE id = $1", &[&id, &message_id])?;
    Ok(())
}

/// A mail whose register row is in: its sender gets a reply with the Docket No.
pub struct DocketToTell {
    pub id: i64,
    pub mailbox: String,
    pub sender: String,
    pub subject: Option<String>,
    pub message_id: Option<String>,
    pub docket: String,
    /// The row's `problems` (`entry_proposed`), as JSON text: what was not clear.
    pub problems: Option<String>,
}

/// The SQL test of a written mail whose sender is still to be told its Docket No: an enquiry as well as a tender
/// team's "Create a docket for" request.
const TO_TELL: &str = "write_state IN ('written', 'done') AND docket_no IS NOT NULL AND docket_told_at IS NULL";

/// The written mails to answer, oldest first.
pub fn dockets_to_tell(db: &mut Client) -> Result<Vec<DocketToTell>> {
    let rows = db.query(&format!("SELECT id, mailbox, sender, subject, message_id, docket_no, (entry_proposed->'problems')::text FROM emails WHERE {TO_TELL} ORDER BY id LIMIT 20"), &[])?;
    Ok(rows.iter().map(|r| DocketToTell { id: r.get(0), mailbox: r.get(1), sender: r.get(2), subject: r.get(3), message_id: r.get(4), docket: r.get(5), problems: r.get(6) }).collect())
}

/// The reply with the Docket No went out: never again for this mail.
pub fn docket_told(db: &mut Client, id: i64) -> Result<()> {
    db.execute("UPDATE emails SET docket_told_at = now() WHERE id = $1", &[&id])?;
    Ok(())
}

/// A saved mail that answers a question about the party, with the mail it answers.
pub struct Answer {
    pub id: i64,
    pub sender: String,
    pub body_text: Option<String>,
    pub asked: i64,
    /// `entry_proposed` of the asked mail, as text.
    pub row: String,
    /// The customer's send time of the asked mail, "YYYY-MM-DD HH:MM", for its Reference No.
    pub when: Option<String>,
    /// Still waiting for the party; false once an earlier answer gave it (later mails of the trail are only noted).
    pub open: bool,
}

/// Waiting mails that answer a question about the party (`ANSWERS`), each with the one question it answers.
pub fn party_answers(db: &mut Client) -> Result<Vec<Answer>> {
    let sql = format!(
        "SELECT * FROM (
             SELECT DISTINCT ON (a.id) a.id, a.sender, a.body_text, q.id AS asked, q.entry_proposed::text,
                    coalesce(q.analysis->'entry'->>'enquiry_datetime', to_char(q.sent_at AT TIME ZONE 'Asia/Kolkata', 'YYYY-MM-DD HH24:MI')),
                    q.write_state = 'party_asked', a.sent_at
             FROM emails a JOIN emails q ON {ANSWERS}
             WHERE a.status = 'pending' ORDER BY a.id, q.party_asked_at DESC
         ) found ORDER BY sent_at NULLS LAST, id"
    );
    let rows = db.query(sql.as_str(), &[])?;
    Ok(rows.iter().map(|r| Answer { id: r.get(0), sender: r.get(1), body_text: r.get(2), asked: r.get(3), row: r.get(4), when: r.get(5), open: r.get(6) }).collect())
}

/// The reply is read: it is no enquiry of its own, so the analysis step leaves it.
/// `usage` and `model`: the LLM call that read it, if one did, counted for the money limit like any other.
pub fn answered(db: &mut Client, id: i64, asked: i64, usage: Option<&str>, model: Option<&str>) -> Result<()> {
    db.execute(
        "UPDATE emails SET status = 'answer', answer_to = $2, analysed_at = now(), usage = ($3::text)::jsonb, model = CASE WHEN $3::text IS NULL THEN NULL ELSE $4 END
         WHERE id = $1",
        &[&id, &asked, &usage, &model],
    )?;
    Ok(())
}

/// The party is known now: the row with it goes in line for the write step.
pub fn party_found(db: &mut Client, id: i64, row: &str) -> Result<()> {
    db.execute("UPDATE emails SET entry_proposed = ($2::text)::jsonb, write_state = 'waiting' WHERE id = $1 AND write_state = 'party_asked'", &[&id, &row])?;
    Ok(())
}

/// The `usage` numbers of every LLM call of the last 24 hours, for the money limit.
pub fn usage_last_day(db: &mut Client) -> Result<Vec<String>> {
    let rows = db.query("SELECT usage::text FROM emails WHERE usage IS NOT NULL AND analysed_at > now() - interval '24 hours'", &[])?;
    Ok(rows.iter().map(|r| r.get(0)).collect())
}

// The page (src/ui.rs) reads only, and Postgres builds each answer as JSON text. `raw` and `body_html` never leave.
pub const UI_PAGE: i64 = 50;
const OFFICE_TIME: &str = "'YYYY-MM-DD HH24:MI'";

/// One page of mails, newest first, with the filters' choices: {total, rows, mailboxes, categories}.
pub fn ui_emails(db: &mut Client, page: i64, mailbox: Option<&str>, category: Option<&str>, search: Option<&str>) -> Result<String> {
    let sql = format!(
        "WITH f AS (SELECT * FROM emails e WHERE ($1::text IS NULL OR e.mailbox = $1) AND ($2::text IS NULL OR e.category = $2)
                AND ($3::text IS NULL OR e.subject ILIKE '%' || $3 || '%' OR e.sender ILIKE '%' || $3 || '%'))
         SELECT json_build_object(
           'total', (SELECT count(*) FROM f),
           'rows', coalesce((SELECT json_agg(r) FROM (
               SELECT f.id, to_char(f.sent_at AT TIME ZONE 'Asia/Kolkata', {OFFICE_TIME}) AS sent, f.mailbox, f.sender, f.subject,
                      f.category, f.status, f.docket_no, f.write_state,
                      (SELECT count(*) FROM attachments a WHERE a.email_id = f.id) AS files
               FROM f ORDER BY f.id DESC LIMIT {UI_PAGE} OFFSET $4) r), '[]'),
           'mailboxes', (SELECT coalesce(json_agg(DISTINCT mailbox ORDER BY mailbox), '[]') FROM emails),
           'categories', (SELECT coalesce(json_agg(DISTINCT category ORDER BY category), '[]') FROM emails WHERE category IS NOT NULL))::text"
    );
    Ok(db.query_one(&sql, &[&mailbox, &category, &search, &(page * UI_PAGE)])?.get(0))
}

/// One mail with its files (Drive links), its analysis and its register row; None when there is no such mail.
pub fn ui_email(db: &mut Client, id: i64) -> Result<Option<String>> {
    let sql = format!(
        "SELECT json_build_object('id', e.id, 'mailbox', e.mailbox, 'folder', e.folder, 'sender', e.sender, 'subject', e.subject,
           'sent', to_char(e.sent_at AT TIME ZONE 'Asia/Kolkata', {OFFICE_TIME}), 'saved', to_char(e.created_at AT TIME ZONE 'Asia/Kolkata', {OFFICE_TIME}),
           'category', e.category, 'status', e.status, 'thread_id', e.thread_id, 'message_id', e.message_id, 'in_reply_to', e.in_reply_to,
           'body_text', left(e.body_text, 50000), 'analysis', e.analysis, 'entry_proposed', e.entry_proposed, 'error', e.error,
           'files_not_read', e.files_not_read, 'model', e.model, 'docket_no', e.docket_no, 'write_state', e.write_state,
           'write_note', e.write_note, 'notified', to_char(e.notified_at AT TIME ZONE 'Asia/Kolkata', {OFFICE_TIME}),
           'files', coalesce((SELECT json_agg(json_build_object('name', a.filename, 'kind', a.kind, 'type', a.content_type, 'size', a.size_bytes,
                     'inline', a.is_inline, 'drive_link', a.drive_link) ORDER BY a.id) FROM attachments a WHERE a.email_id = e.id), '[]'))::text
         FROM emails e WHERE e.id = $1"
    );
    Ok(db.query_opt(&sql, &[&id])?.map(|row| row.get(0)))
}

/// One page of the Sent step's notes, newest first: {total, rows}.
pub fn ui_relayed(db: &mut Client, page: i64) -> Result<String> {
    let sql = format!(
        "SELECT json_build_object('total', (SELECT count(*) FROM relayed), 'rows', coalesce((SELECT json_agg(r) FROM (
           SELECT mailbox, folder, uid, subject, result, tries, size_bytes, to_char(at AT TIME ZONE 'Asia/Kolkata', {OFFICE_TIME}) AS at
           FROM relayed ORDER BY relayed.at DESC LIMIT {UI_PAGE} OFFSET $1) r), '[]'))::text"
    );
    Ok(db.query_one(&sql, &[&(page * UI_PAGE)])?.get(0))
}

/// Where each folder was read up to.
pub fn ui_folders(db: &mut Client) -> Result<String> {
    let sql = "SELECT coalesce(json_agg(f ORDER BY f.mailbox, f.folder), '[]')::text FROM (SELECT mailbox, folder, uidvalidity, last_uid FROM folder_state) f";
    Ok(db.query_one(sql, &[])?.get(0))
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
        assert!(save(&mut db, "test@local", "INBOX", &mail, raw, None).unwrap().is_some());
        // the same mail seen again in Trash is not saved twice
        assert!(save(&mut db, "test@local", "Trash", &mail, raw, None).unwrap().is_none());

        // A reply with one attachment: a new row in the same thread.
        let raw_reply = b"From: a@b.com\r\nMessage-ID: <second@b.com>\r\nIn-Reply-To: <ours@x.com>\r\n\
            References: <first@b.com> <ours@x.com>\r\nDate: Fri, 11 Dec 2026 10:30:00 +0530\r\n\
            MIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=\"XX\"\r\n\r\n\
            --XX\r\nContent-Type: text/plain\r\n\r\nsee file\r\n\
            --XX\r\nContent-Type: application/pdf; name=\"q.pdf\"\r\nContent-Disposition: attachment; filename=\"q.pdf\"\r\n\
            Content-Transfer-Encoding: base64\r\n\r\nJVBERi0xLjQK\r\n--XX--\r\n";
        let reply = parse(raw_reply).unwrap();
        assert!(save(&mut db, "test@local", "INBOX", &reply, raw_reply, None).unwrap().is_some());

        // A mail saved with its category (the Laser Power step) is kept as it is: it never waits for the analysis step.
        let raw_kept = b"From: a@b.com\r\nSubject: RA notice\r\nMessage-ID: <kept@b.com>\r\nDate: Sat, 12 Dec 2026 10:30:00 +0530\r\n\r\nhi\r\n";
        assert!(save(&mut db, "test@local", "INBOX", &parse(raw_kept).unwrap(), raw_kept, Some("reverse_auction")).unwrap().is_some());
        let kept = db.query_one("SELECT status, category FROM emails WHERE mailbox = 'test@local' AND message_id = 'kept@b.com'", &[]).unwrap();
        assert_eq!((kept.get::<_, String>(0).as_str(), kept.get::<_, String>(1).as_str()), ("saved", "reverse_auction"));
        db.execute("DELETE FROM emails WHERE mailbox = 'test@local' AND message_id = 'kept@b.com'", &[]).unwrap();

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

        // Oldest pending first; the reply carries its attachment. Only the mails of the mailboxes asked for are taken.
        let (ours, another) = (["test@local".to_string()], ["other-flow@local".to_string()]);
        let waiting = pending(&mut db, i64::MAX, &ours).unwrap();
        assert_eq!(waiting.len(), 2);
        assert!(pending(&mut db, i64::MAX, &another).unwrap().is_empty());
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

        // The GTP feed: the docket's register row leads to the first mail, and its thread brings the reply along, oldest first.
        let proposed = r#"{"enquiry": {"reference_no": "ZZQ101220261030", "subject": "Fwd: Zzqx test enquiry", "email": "buyer@zzqx-test.invalid", "enquiry_date": "2026-12-10"}}"#;
        db.execute("UPDATE emails SET entry_proposed = ($2::text)::jsonb WHERE id = $1", &[&waiting[0].id, &proposed]).unwrap();
        let row = |reference_no: &str, subject: &str, email: &str, enquiry_date: &str| crate::gmail::sheet::DocketRow {
            reference_no: reference_no.into(), subject: subject.into(), email: email.into(), enquiry_date: enquiry_date.into(),
        };
        let mut found = |row: crate::gmail::sheet::DocketRow| docket_mails(&mut db, &row).unwrap();
        let by_reference = found(row("zzq101220261030", "", "", ""));
        assert_eq!(by_reference.iter().map(|m| m.id).collect::<Vec<_>>(), vec![waiting[0].id, waiting[1].id]);
        assert_eq!((by_reference[0].confidence, by_reference[0].date.as_deref()), ("high", Some("2026-12-10 10:30:00")));
        assert_eq!(found(row("OTHER", "ZZQX TEST ENQUIRY.", "Buyer@Zzqx-Test.invalid", ""))[0].confidence, "high");
        assert_eq!(found(row("OTHER", "re: zzqx test enquiry", "someone@else.com", ""))[0].confidence, "medium");
        assert_eq!(found(row("OTHER", "another subject", "buyer@zzqx-test.invalid", "2026-12-10"))[0].confidence, "low");
        assert!(found(row("OTHER", "another subject", "buyer@zzqx-test.invalid", "2026-12-09")).is_empty());
        assert!(found(row("", "", "", "")).is_empty());
        // The reply's file is listed and served: its thread has a register row.
        let listed = feed_files(&mut db, &[waiting[0].id, waiting[1].id]).unwrap();
        assert_eq!(listed.iter().map(|f| (f.email_id, f.name.as_str(), f.size)).collect::<Vec<_>>(), vec![(waiting[1].id, "q.pdf", 9)]);
        assert_eq!(feed_file(&mut db, listed[0].id).unwrap().unwrap().2.as_deref(), Some(&b"%PDF-1.4\n"[..]));
        // Without a register row anywhere in the thread, the same file is not served.
        db.execute("UPDATE emails SET entry_proposed = NULL WHERE id = $1", &[&waiting[0].id]).unwrap();
        assert!(feed_file(&mut db, listed[0].id).unwrap().is_none());

        // A mail the engine keeps failing on: a wait for the LLM gives its try back, the third real try sets it aside, once.
        let reply_id = waiting[1].id;
        let still_waits = |db: &mut Client| pending(db, i64::MAX, &ours).unwrap().iter().any(|p| p.id == reply_id);
        for change in [1, 1, 1, -1] {
            tries(&mut db, reply_id, change).unwrap();
        }
        assert!(give_up(&mut db, &ours).unwrap().is_empty());
        assert!(still_waits(&mut db));
        tries(&mut db, reply_id, 1).unwrap();
        // Another flow's step never sets this mail aside.
        assert!(give_up(&mut db, &another).unwrap().is_empty());
        assert_eq!(give_up(&mut db, &ours).unwrap().iter().map(|(id, _)| *id).collect::<Vec<_>>(), vec![reply_id]);
        assert!(!still_waits(&mut db));
        let status: String = db.query_one("SELECT status FROM emails WHERE id = $1", &[&reply_id]).unwrap().get(0);
        assert_eq!(status, "failed");
        assert!(give_up(&mut db, &ours).unwrap().is_empty());

        assert_eq!(last_uid(&mut db, "test@local", "INBOX", 7).unwrap(), None);
        set_last_uid(&mut db, "test@local", "INBOX", 7, 42).unwrap();
        assert_eq!(last_uid(&mut db, "test@local", "INBOX", 7).unwrap(), Some(42));
        // folder renumbered by the server: as if it was never looked at
        assert_eq!(last_uid(&mut db, "test@local", "INBOX", 8).unwrap(), None);

        db.batch_execute(clear).unwrap();
    }

    #[test]
    #[ignore = "needs a database: set DATABASE_URL and run with --include-ignored"]
    fn tables_page_reads_without_the_raw_mail() {
        // Only reads, so it can run on the real database.
        let mut db = open(&std::env::var("DATABASE_URL").unwrap()).unwrap();
        let page: serde_json::Value = serde_json::from_str(&ui_emails(&mut db, 0, None, None, None).unwrap()).unwrap();
        let rows = page["rows"].as_array().unwrap();
        assert!(page["total"].as_i64().unwrap() >= rows.len() as i64 && rows.len() <= UI_PAGE as usize);
        assert!(page["mailboxes"].is_array() && page["categories"].is_array());
        let id = rows.first().map(|row| row["id"].as_i64().unwrap()).unwrap_or(0);
        let mail = ui_email(&mut db, id).unwrap();
        if let Some(mail) = &mail {
            let mail: serde_json::Value = serde_json::from_str(mail).unwrap();
            assert!(mail["files"].is_array() && mail.get("raw").is_none() && mail.get("body_html").is_none());
        }
        assert!(rows.iter().all(|row| row.get("raw").is_none() && row.get("body_html").is_none()));
        // A filter that matches nothing, with characters that would break pasted SQL.
        let none: serde_json::Value = serde_json::from_str(&ui_emails(&mut db, 0, Some("nobody'; --"), None, Some("%'\"")).unwrap()).unwrap();
        assert_eq!((none["total"].as_i64(), none["rows"].as_array().map(Vec::len)), (Some(0), Some(0)));
        assert!(ui_email(&mut db, -1).unwrap().is_none());
        let sent: serde_json::Value = serde_json::from_str(&ui_relayed(&mut db, 0).unwrap()).unwrap();
        assert!(sent["rows"].is_array());
        assert!(serde_json::from_str::<serde_json::Value>(&ui_folders(&mut db).unwrap()).unwrap().is_array());
    }

    #[test]
    #[ignore = "needs a database: set DATABASE_URL and run with --include-ignored"]
    fn laser_power_notes() {
        let mut db = connect(&std::env::var("DATABASE_URL").unwrap()).unwrap();
        let clear = "DELETE FROM relayed WHERE mailbox = 'test-relay@local'";
        db.batch_execute(clear).unwrap();
        let at = SentFolder { mailbox: "test-relay@local", folder: "Sent", uidvalidity: 7 };

        // Sent: done, and its bytes count for the day.
        relay_try(&mut db, &at, 10).unwrap();
        relay_note(&mut db, &at, 10, 1000, Some("sent"), Some("m10@x"), Some("First")).unwrap();
        // The API was not ready: not done, the try is given back, the bytes still count.
        relay_try(&mut db, &at, 11).unwrap();
        relay_note(&mut db, &at, 11, 500, None, Some("m11@x"), Some("Second")).unwrap();
        // Refused by the API: done, with the reason.
        relay_try(&mut db, &at, 12).unwrap();
        relay_note(&mut db, &at, 12, 200, Some("the API refused it (413)"), None, None).unwrap();
        let mut done = relay_done(&mut db, &at).unwrap();
        done.sort();
        assert_eq!(done, [10, 12]);
        assert_eq!(relay_bytes_last_day(&mut db, "test-relay@local").unwrap(), 1700);
        let waiting = db.query_one("SELECT tries, result FROM relayed WHERE mailbox = 'test-relay@local' AND uid = 11", &[]).unwrap();
        assert_eq!((waiting.get::<_, i32>(0), waiting.get::<_, Option<String>>(1)), (0, None));
        // The folder renumbered by the server is a new folder: nothing is done in it.
        assert!(relay_done(&mut db, &SentFolder { uidvalidity: 8, ..at }).unwrap().is_empty());

        // A mail that kills the program gets no result: two tries are not enough, the third sets it aside, once.
        relay_try(&mut db, &at, 13).unwrap();
        relay_try(&mut db, &at, 13).unwrap();
        assert!(relay_give_up(&mut db, &at).unwrap().is_empty());
        relay_try(&mut db, &at, 13).unwrap();
        assert_eq!(relay_give_up(&mut db, &at).unwrap(), [13]);
        assert!(relay_give_up(&mut db, &at).unwrap().is_empty());
        assert!(relay_done(&mut db, &at).unwrap().contains(&13));

        db.batch_execute(clear).unwrap();
    }
}
