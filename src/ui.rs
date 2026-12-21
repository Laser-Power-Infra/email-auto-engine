//! The page that shows the engine's tables (mails, files, Sent notes, folder marks). Read-only.
//! It opens only with `UI_PASSWORD` in `.env`: the browser asks for it once (Basic login, any user name).

use crate::gmail::feed::same;
use crate::{db, fetch};
use base64::Engine;
use tiny_http::{Header, Method, Request, Response};

const PAGE: &str = include_str!("ui.html");

#[derive(Debug, PartialEq)]
enum Route {
    Page,
    Emails { page: i64, mailbox: Option<String>, category: Option<String>, search: Option<String> },
    Email(i64),
    Relayed(i64),
    Folders,
}

/// "%40" -> "@", "+" -> " ". A broken escape stays as it is.
fn decode(text: &str) -> String {
    let hex = |b: Option<&u8>| b.and_then(|b| (*b as char).to_digit(16));
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match (bytes[i], hex(bytes.get(i + 1)), hex(bytes.get(i + 2))) {
            (b'%', Some(high), Some(low)) => {
                out.push((high * 16 + low) as u8);
                i += 2;
            }
            (b'+', ..) => out.push(b' '),
            (byte, ..) => out.push(byte),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The password of a Basic login header, if it is one.
fn password(header: &str) -> Option<String> {
    let given = base64::engine::general_purpose::STANDARD.decode(header.strip_prefix("Basic ")?.trim()).ok()?;
    let given = String::from_utf8(given).ok()?;
    Some(given.split_once(':')?.1.to_string())
}

/// What a request asks for, or the status to refuse it with. The password is checked before anything else.
fn route(get: bool, url: &str, login: Option<&str>, want: &str) -> Result<Route, u16> {
    if want.is_empty() || !login.and_then(password).is_some_and(|given| same(given.as_bytes(), want.as_bytes())) {
        return Err(401);
    }
    if !get {
        return Err(405);
    }
    let (path, query) = url.split_once('?').unwrap_or((url, ""));
    let param = |name: &str| {
        let value = query.split('&').find_map(|pair| pair.strip_prefix(name)?.strip_prefix('=')).map(decode)?;
        let value = value.trim().to_string();
        (!value.is_empty()).then_some(value)
    };
    // shortcut: a page number past the end gives an empty page, the page then goes back to the last one
    let page = param("page").and_then(|p| p.parse::<i64>().ok()).unwrap_or(0).clamp(0, 100_000);
    match path {
        "/" => Ok(Route::Page),
        "/api/ui/emails" => Ok(Route::Emails { page, mailbox: param("mailbox"), category: param("category"), search: param("q") }),
        "/api/ui/relayed" => Ok(Route::Relayed(page)),
        "/api/ui/folders" => Ok(Route::Folders),
        _ => path.strip_prefix("/api/ui/email/").and_then(|id| id.parse().ok()).map(Route::Email).ok_or(404),
    }
}

fn answer(route: Route) -> Result<(u16, &'static str, String), Box<dyn std::error::Error>> {
    let json = "application/json";
    let db = || db::open(&std::env::var("DATABASE_URL").unwrap_or_default());
    Ok(match route {
        Route::Page => (200, "text/html; charset=utf-8", PAGE.to_string()),
        Route::Emails { page, mailbox, category, search } => (200, json, db::ui_emails(&mut db()?, page, mailbox.as_deref(), category.as_deref(), search.as_deref())?),
        Route::Email(id) => match db::ui_email(&mut db()?, id)? {
            Some(mail) => (200, json, mail),
            None => (404, json, format!("{{\"error\":\"no mail {id}\"}}")),
        },
        Route::Relayed(page) => (200, json, db::ui_relayed(&mut db()?, page)?),
        Route::Folders => (200, json, db::ui_folders(&mut db()?)?),
    })
}

/// Answers one request of the page. `want` is UI_PASSWORD; empty = the page is off.
pub fn handle(request: Request, want: &str) {
    let login = request.headers().iter().find(|h| h.field.equiv("Authorization")).map(|h| h.value.as_str().to_string());
    let (status, kind, body) = match route(*request.method() == Method::Get, request.url(), login.as_deref(), want) {
        Err(401) if want.is_empty() => (404, "text/plain", "the page is off (UI_PASSWORD is not set)".to_string()),
        Err(401) => (401, "text/plain", "password needed".to_string()),
        Err(status) => (status, "text/plain", "no such page".to_string()),
        Ok(route) => answer(route).unwrap_or_else(|e| {
            eprintln!("[{}] page: {e}", fetch::now());
            (500, "application/json", "{\"error\":\"the database could not be read\"}".to_string())
        }),
    };
    let header = |name: &str, value: &str| Header::from_bytes(name.as_bytes(), value.as_bytes()).expect("plain ASCII header");
    let mut response = Response::from_string(body).with_status_code(status).with_header(header("Content-Type", kind));
    if status == 401 {
        response = response.with_header(header("WWW-Authenticate", "Basic realm=\"Email engine\", charset=\"UTF-8\""));
    }
    // The page shows customers' mails: no copy kept by the browser or a proxy.
    response = response.with_header(header("Cache-Control", "no-store"));
    if let Err(e) = request.respond(response) {
        eprintln!("[{}] page: the answer could not be sent: {e}", fetch::now());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn login(pass: &str) -> String {
        format!("Basic {}", base64::engine::general_purpose::STANDARD.encode(format!("anyone:{pass}")))
    }

    #[test]
    fn password_is_checked_before_anything_else() {
        let good = login("s3cret");
        assert_eq!(route(true, "/", None, "s3cret"), Err(401));
        assert_eq!(route(true, "/", Some(&login("s3cre")), "s3cret"), Err(401));
        assert_eq!(route(true, "/", Some("Bearer s3cret"), "s3cret"), Err(401));
        assert_eq!(route(true, "/nothing", Some(&login("")), "s3cret"), Err(401));
        // No password set: the page is closed, even to an empty login.
        assert_eq!(route(true, "/", Some(&login("")), ""), Err(401));
        assert_eq!(route(true, "/", Some(&good), "s3cret"), Ok(Route::Page));
        assert_eq!(route(false, "/", Some(&good), "s3cret"), Err(405));
    }

    #[test]
    fn routes_and_filters() {
        let ask = |url: &str| route(true, url, Some(&login("k")), "k");
        assert_eq!(
            ask("/api/ui/emails?page=2&mailbox=puja.agarwal%40laserpowerinfra.com&category=&q=cable+drum"),
            Ok(Route::Emails { page: 2, mailbox: Some("puja.agarwal@laserpowerinfra.com".into()), category: None, search: Some("cable drum".into()) })
        );
        assert_eq!(ask("/api/ui/emails?page=-4"), Ok(Route::Emails { page: 0, mailbox: None, category: None, search: None }));
        // "qx=" is not "q=".
        assert_eq!(ask("/api/ui/emails?qx=1"), Ok(Route::Emails { page: 0, mailbox: None, category: None, search: None }));
        assert_eq!(ask("/api/ui/email/1048"), Ok(Route::Email(1048)));
        assert_eq!(ask("/api/ui/relayed?page=1"), Ok(Route::Relayed(1)));
        assert_eq!(ask("/api/ui/folders"), Ok(Route::Folders));
        assert_eq!(ask("/api/ui/email/1;drop"), Err(404));
        assert_eq!(ask("/api/gtp/file/1"), Err(404));
    }

    #[test]
    fn escapes_in_the_address() {
        assert_eq!(decode("a%40b.com"), "a@b.com");
        assert_eq!(decode("Re%3A+%E2%82%B9+5"), "Re: ₹ 5");
        // A broken escape is kept, never a crash.
        assert_eq!(decode("100%"), "100%");
        assert_eq!(decode("%4"), "%4");
        assert_eq!(decode("%zz"), "%zz");
        assert_eq!(decode("%é"), "%é");
    }
}
