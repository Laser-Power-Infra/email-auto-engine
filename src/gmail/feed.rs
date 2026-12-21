//! The GTP feed: a small read-only web API that gives AUTO GTP the mails and files of one docket.
//! Every call needs the key in the `x-api-key` header. Nothing here writes to the database, the mailbox or Smartsheet.

use crate::config::Smartsheet;
use crate::gmail::{rules, sheet};
use crate::{db, fetch};
use serde_json::{Value, json};
use tiny_http::{Header, Method, Request, Response, Server};

const PORT: u16 = 8080;
/// Longest mail text given out, in characters.
const BODY_CHARS: usize = 20_000;
const JSON: &str = "application/json";

#[derive(Debug, PartialEq)]
enum Route {
    /// The docket number, without spaces and in upper case.
    Docket(String),
    /// The attachment's id in the database.
    File(i64),
}



struct Reply {
    status: u16,
    kind: String,
    /// The file name, when the reply is a file.
    name: Option<String>,
    body: Vec<u8>,
}

fn failed(status: u16, why: &str) -> Reply {
    Reply { status, kind: JSON.into(), name: None, body: json!({"success": false, "error": why}).to_string().into_bytes() }
}

/// Compares in the same time whatever the bytes are, so the answer time says nothing about the key.
pub(crate) fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0, |diff, (x, y)| diff | (x ^ y)) == 0
}

/// "ENQ- 22389-25-26" (mails write it with a space) -> "ENQ-22389-25-26". None when it cannot be a docket number:
/// the text goes into a Smartsheet search, so only letters, digits and "-" are let through.
fn clean_docket(raw: &str) -> Option<String> {
    let docket = raw.replace("%20", "").replace(['+', ' '], "").to_ascii_uppercase();
    let ok = !docket.is_empty() && docket.len() <= 40 && docket.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-');
    ok.then_some(docket)
}

/// What a request asks for, or the status and reason to refuse it with. The key is checked before anything else.
fn route(get: bool, url: &str, given: Option<&str>, key: &str) -> Result<Route, (u16, &'static str)> {
    if !given.is_some_and(|given| same(given.as_bytes(), key.as_bytes())) {
        return Err((401, "missing or wrong x-api-key"));
    }
    if !get {
        return Err((405, "only GET is answered"));
    }
    let (path, query) = url.split_once('?').unwrap_or((url, ""));
    if path == "/api/gtp/docket-emails" {
        let raw = query.split('&').find_map(|pair| pair.strip_prefix("docket_no=")).unwrap_or("");
        return clean_docket(raw).map(Route::Docket).ok_or((400, "docket_no must look like ENQ-22389-25-26"));
    }
    match path.strip_prefix("/api/gtp/file/").map(str::parse::<i64>) {
        Some(Ok(id)) => Ok(Route::File(id)),
        _ => Err((404, "no such route or file")),
    }
}

/// The mail's plain text without reply marks. A forwarded customer message stays: it is the client's requirement.
fn body(text: &str) -> String {
    rules::unquote(text).chars().take(BODY_CHARS).collect()
}

/// The answer of the docket route. One `threads` entry per mail: several can share a `thread_id`.
fn answer(docket: &str, mails: &[db::FeedMail], files: &[db::FeedFile]) -> Value {
    let threads: Vec<Value> = mails
        .iter()
        .map(|mail| {
            json!({
                "thread_id": mail.thread_id, "subject": mail.subject, "date": mail.date, "from": mail.sender,
                // Only incoming mails are saved; our own replies never are.
                "direction": "in",
                "body": body(mail.body_text.as_deref().unwrap_or("")),
                "match_confidence": mail.confidence,
            })
        })
        .collect();
    // In the order of the mails, oldest first. A reminder forwards the same files again: each is listed once.
    // shortcut: "the same file" is the same name and size; compare the content if two different files ever share both
    let mut seen = std::collections::HashSet::new();
    let listed: Vec<Value> = mails
        .iter()
        .flat_map(|mail| files.iter().filter(move |file| file.email_id == mail.id).map(move |file| (mail, file)))
        .filter(|(_, file)| seen.insert((file.name.as_str(), file.size)))
        .map(|(mail, file)| {
            json!({
                "name": file.name, "path": format!("/api/gtp/file/{}", file.id), "size": file.size,
                "thread_id": mail.thread_id, "subject": mail.subject, "date": mail.date,
            })
        })
        .collect();
    json!({"success": true, "docket_no": docket, "threads": threads, "files": listed})
}

type Failure = (u16, &'static str, String);

fn database() -> Result<postgres::Client, Failure> {
    db::open(&std::env::var("DATABASE_URL").unwrap_or_default()).map_err(|e| (500, "the database cannot be reached", e.to_string()))
}

/// The engine does not know docket numbers: staff make the row and Smartsheet numbers it. So the docket's row is
/// read from the register, and the mail it was made from is found in the database.
fn docket_emails(token_env: &str, sheet_id: u64, docket: &str) -> Result<Value, Failure> {
    let token = std::env::var(token_env).map_err(|_| (500, "the Smartsheet token is not set", token_env.to_string()))?;
    let rows = sheet::docket_rows(&crate::gmail::analyse::http_agent(), &token, sheet_id, docket).map_err(|e| (502, "Smartsheet could not be read", e))?;
    let mut db = database()?;
    let unread = |e: Box<dyn std::error::Error>| (500, "the database could not be read", e.to_string());
    let mut mails: Vec<db::FeedMail> = Vec::new();
    for row in &rows {
        for mail in db::docket_mails(&mut db, row).map_err(unread)? {
            if !mails.iter().any(|known| known.id == mail.id) {
                mails.push(mail);
            }
        }
    }
    let ids: Vec<i64> = mails.iter().map(|mail| mail.id).collect();
    let files = db::feed_files(&mut db, &ids).map_err(unread)?;
    Ok(answer(docket, &mails, &files))
}

fn file(id: i64) -> Result<Reply, Failure> {
    let found = db::feed_file(&mut database()?, id).map_err(|e| (500, "the database could not be read", e.to_string()))?;
    let (name, kind, data, drive_file) = found.ok_or((404, "no such route or file", format!("file {id} is not a file of an enquiry mail")))?;
    // A file of a newer mail is on Drive: it is fetched from there, so the caller gets the same answer as before.
    let body = match (data, drive_file) {
        (Some(data), _) => data,
        (None, Some(drive_file)) => crate::drive::download(&drive_file).map_err(|e| (502, "the file could not be read from Drive", e.to_string()))?,
        (None, None) => return Err((404, "no such route or file", format!("file {id} is not kept"))),
    };
    Ok(Reply { status: 200, kind: kind.unwrap_or("application/octet-stream".into()), name: Some(name), body })
}

fn handle(request: Request, key: &str, token_env: &str, sheet_id: u64) {
    let given = request.headers().iter().find(|header| header.field.equiv("x-api-key")).map(|header| header.value.as_str().to_string());
    // The log line holds the address asked for, never the key (the key travels in a header).
    let asked: String = request.url().chars().take(200).collect();
    let result = match route(*request.method() == Method::Get, request.url(), given.as_deref(), key) {
        Err((status, why)) => Err((status, why, String::new())),
        Ok(Route::Docket(docket)) => docket_emails(token_env, sheet_id, &docket).map(|answer| Reply { status: 200, kind: JSON.into(), name: None, body: answer.to_string().into_bytes() }),
        Ok(Route::File(id)) => file(id),
    };
    let reply = result.unwrap_or_else(|(status, why, detail)| {
        // The caller gets the short reason; the detail stays in our own log.
        if !detail.is_empty() {
            eprintln!("[{}] GTP feed: {why}: {detail}", fetch::now());
        }
        failed(status, why)
    });
    println!("[{}] GTP feed: {} {asked} -> {}, {} bytes", fetch::now(), request.method(), reply.status, reply.body.len());

    // Header values must be plain ASCII; a file name with other letters keeps its ASCII part.
    let header = |name: &str, value: &str| Header::from_bytes(name.as_bytes(), value.as_bytes()).ok();
    let mut response = Response::from_data(reply.body).with_status_code(reply.status);
    if let Some(kind) = header("Content-Type", &reply.kind) {
        response = response.with_header(kind);
    }
    let plain_name = |name: &String| name.chars().map(|c| if (c.is_ascii_graphic() && c != '"' && c != '\\') || c == ' ' { c } else { '_' }).collect::<String>();
    if let Some(disposition) = reply.name.as_ref().and_then(|name| header("Content-Disposition", &format!("attachment; filename=\"{}\"", plain_name(name)))) {
        response = response.with_header(disposition);
    }
    if let Err(e) = request.respond(response) {
        eprintln!("[{}] GTP feed: the answer could not be sent: {e}", fetch::now());
    }
}

/// Starts the feed and the page (src/ui.rs) in a thread of their own, on one port. The feed needs its key and the
/// register, the page needs UI_PASSWORD; with neither no port is opened at all.
pub fn start(sheet: Option<&Smartsheet>) {
    let key = std::env::var("GTP_FEED_API_KEY").unwrap_or_default().trim().to_string();
    let password = std::env::var("UI_PASSWORD").unwrap_or_default().trim().to_string();
    let gtp = sheet.filter(|_| !key.is_empty()).map(|sheet| (sheet.token_env.clone(), sheet.enquiry_sheet));
    if gtp.is_none() {
        println!("GTP feed: off (it needs GTP_FEED_API_KEY and a [smartsheet] block)");
    }
    if password.is_empty() {
        println!("Tables page: off (it needs UI_PASSWORD)");
    }
    if gtp.is_none() && password.is_empty() {
        return;
    }
    let server = match Server::http(("0.0.0.0", PORT)) {
        Ok(server) => server,
        Err(e) => return eprintln!("GTP feed and tables page: off, port {PORT} could not be opened: {e}"),
    };
    println!("Listening on port {PORT}:{}{}", if gtp.is_some() { " GTP feed" } else { "" }, if password.is_empty() { "" } else { " tables page" });
    // shortcut: one request at a time, fine for one caller and a few people; hand requests to worker threads if it gets slow
    std::thread::spawn(move || {
        server.incoming_requests().for_each(|request| match &gtp {
            Some((token_env, sheet_id)) if request.url().starts_with("/api/gtp/") => handle(request, &key, token_env, *sheet_id),
            // The feed off: its addresses are no page either, and an empty key never opens it.
            _ if request.url().starts_with("/api/gtp/") => {
                let _ = request.respond(Response::from_string("the GTP feed is off").with_status_code(404));
            }
            _ => crate::ui::handle(request, &password),
        })
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_is_checked_before_anything_else() {
        let docket = "/api/gtp/docket-emails?docket_no=ENQ-22389-25-26";
        assert_eq!(route(true, docket, None, "secret"), Err((401, "missing or wrong x-api-key")));
        assert_eq!(route(true, docket, Some("secre"), "secret"), Err((401, "missing or wrong x-api-key")));
        assert_eq!(route(true, docket, Some("secreT"), "secret"), Err((401, "missing or wrong x-api-key")));
        // Without the key even an unknown address only learns that the key is wrong.
        assert_eq!(route(true, "/anything", Some(""), "secret").unwrap_err().0, 401);
        assert_eq!(route(true, docket, Some("secret"), "secret"), Ok(Route::Docket("ENQ-22389-25-26".into())));
        assert_eq!(route(false, docket, Some("secret"), "secret").unwrap_err().0, 405);
    }

    #[test]
    fn routes_and_docket_numbers() {
        let ask = |url: &str| route(true, url, Some("k"), "k");
        // Mails write the number with a space; the caller sends it as %20 or +.
        assert_eq!(ask("/api/gtp/docket-emails?x=1&docket_no=enq-%2022389-25-26"), Ok(Route::Docket("ENQ-22389-25-26".into())));
        assert_eq!(ask("/api/gtp/docket-emails?docket_no=ENQ-+22389-25-26"), Ok(Route::Docket("ENQ-22389-25-26".into())));
        // Anything that could change the Smartsheet search is refused.
        assert_eq!(ask("/api/gtp/docket-emails?docket_no=ENQ%22OR").unwrap_err().0, 400);
        assert_eq!(ask("/api/gtp/docket-emails").unwrap_err().0, 400);
        assert_eq!(ask("/api/gtp/file/42"), Ok(Route::File(42)));
        assert_eq!(ask("/api/gtp/file/42/../1").unwrap_err().0, 404);
        assert_eq!(ask("/api/gtp/file/").unwrap_err().0, 404);
        assert_eq!(ask("/api/drive-file/abc").unwrap_err().0, 404);
    }

    #[test]
    fn answer_in_the_shape_gtp_reads() {
        let mail = db::FeedMail {
            id: 7,
            thread_id: Some("19a".into()),
            subject: Some("Fwd: Cable enquiry".into()),
            date: Some("2026-12-10 11:42:00".into()),
            sender: "sales@ours.com".into(),
            // The customer's forwarded text stays; reply marks go. The text is cut on a character, not inside one.
            body_text: Some(format!("> Qty changed to 5 km\n{}", "é".repeat(BODY_CHARS))),
            confidence: "high",
        };
        let file = |id, email_id, name: &str, size| db::FeedFile { id, email_id, name: name.into(), size };
        // File 5 is file 3 forwarded again; file 4 hangs on a mail that is not in the answer.
        let files = [file(3, 7, "Spec.pdf", 9), file(4, 99, "other mail.pdf", 1), file(5, 7, "Spec.pdf", 9)];
        let answer = answer("ENQ-1-25-26", &[mail], &files);
        assert_eq!(answer["success"], true);
        assert_eq!(answer["docket_no"], "ENQ-1-25-26");
        let thread = &answer["threads"][0];
        assert_eq!((thread["direction"].as_str(), thread["match_confidence"].as_str()), (Some("in"), Some("high")));
        let text = thread["body"].as_str().unwrap();
        assert!(text.starts_with("Qty changed to 5 km\n"));
        assert_eq!(text.chars().count(), BODY_CHARS);
        // A file is listed once, with its key-protected path and its mail; one of an unknown mail is left out.
        assert_eq!(answer["files"].as_array().unwrap().len(), 1);
        assert_eq!(answer["files"][0], json!({"name": "Spec.pdf", "path": "/api/gtp/file/3", "size": 9, "thread_id": "19a", "subject": "Fwd: Cable enquiry", "date": "2026-12-10 11:42:00"}));
    }
}
