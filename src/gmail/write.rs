//! The write step (`[smartsheet] write = true`): a WRITE row goes into the two Smartsheet sheets the way the entry form
//! puts it there. The register row first (Smartsheet numbers it: the Docket No), then the item rows under that number,
//! then the mail's PDF print and its files on the register row. Tender/ Purchase and the UIC box stay empty, as the
//! form leaves them. Each stage is noted in the database, so a stage that went through is never done twice.
//! With `[smartsheet] form` the register row, the print and the files go in through the entry form itself (the
//! browser in form/), for an account the API may not let fill the locked columns; only the item rows use the API.
//! Later, once marketing fills the register's Utility, it is copied to the docket's item rows with the STATE and
//! Country people chose before for that Utility (`backfill`).

use crate::config::{Form, Smartsheet};
use base64::Engine;
use crate::db::{self, ToWrite};
use crate::gmail::sheet::{self, squash};
use serde_json::{Value, json};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

const API: &str = "https://api.smartsheet.com/2.0";
/// Most mails written in one cycle; each takes a few requests and its files.
const PER_CYCLE: i64 = 10;

/// Why a stage did not go through.
#[derive(Debug, PartialEq)]
enum Fail {
    /// Smartsheet will not take this (a value or file it refuses): the mail is left for a person.
    Refused(String),
    /// The token, the network or Smartsheet itself: every mail waits for the next cycle.
    Wait(String),
}

impl From<Box<dyn std::error::Error>> for Fail {
    fn from(e: Box<dyn std::error::Error>) -> Fail {
        Fail::Wait(e.to_string())
    }
}

/// What a Smartsheet answer means.
fn answer(status: u16, body: &str) -> std::result::Result<Value, Fail> {
    let said: String = body.chars().take(300).collect();
    match status {
        200..=299 => serde_json::from_str(body).map_err(|e| Fail::Wait(format!("Smartsheet: unreadable answer: {e}"))),
        400 | 413 | 415 => Err(Fail::Refused(format!("Smartsheet refused it ({status}): {said}"))),
        _ => Err(Fail::Wait(format!("Smartsheet answered {status}: {said}"))),
    }
}

/// POST to the API: JSON, or a file with its name.
fn post(agent: &ureq::Agent, token: &str, path: &str, content_type: &str, file_name: Option<&str>, body: &[u8]) -> std::result::Result<Value, Fail> {
    let mut request = agent.post(format!("{API}/{path}")).header("Authorization", format!("Bearer {token}")).header("Content-Type", content_type);
    if let Some(name) = file_name {
        request = request.header("Content-Disposition", format!("attachment; filename=\"{name}\""));
    }
    let mut response = request.send(body).map_err(|e| Fail::Wait(format!("Smartsheet could not be reached: {e}")))?;
    let status = response.status().as_u16();
    answer(status, &response.body_mut().read_to_string().unwrap_or_default())
}

/// DELETE on the API.
fn delete(agent: &ureq::Agent, token: &str, path: &str) -> std::result::Result<Value, Fail> {
    let sent = agent.delete(format!("{API}/{path}")).header("Authorization", format!("Bearer {token}")).call();
    let mut response = sent.map_err(|e| Fail::Wait(format!("Smartsheet could not be reached: {e}")))?;
    let status = response.status().as_u16();
    answer(status, &response.body_mut().read_to_string().unwrap_or_default())
}

/// A file name as a header can carry it: dashes and quotes made plain, any other character outside ASCII as "_".
// shortcut: Smartsheet then shows "Pang - Leh" for "Pang – Leh"; send an encoded name if people ever need the exact one
fn header_name(name: &str) -> String {
    let plain = |c: char| match c {
        '–' | '—' => '-',
        '‘' | '’' => '\'',
        '"' | '\\' | '“' | '”' => '\'',
        c if c.is_ascii() && !c.is_ascii_control() => c,
        _ => '_',
    };
    name.chars().map(plain).collect()
}

/// A sheet's columns as (title with single spaces, id).
fn columns(agent: &ureq::Agent, token: &str, sheet_id: u64) -> std::result::Result<Vec<(String, u64)>, Fail> {
    let got = sheet::get(agent, token, &format!("sheets/{sheet_id}/columns?includeAll=true")).map_err(Fail::Wait)?;
    Ok(got["data"].as_array().into_iter().flatten().map(|c| (squash(c["title"].as_str().unwrap_or("")), c["id"].as_u64().unwrap_or(0))).collect())
}

/// The id of the column whose title starts with `title` (titles also carry a person's name).
fn column(columns: &[(String, u64)], title: &str) -> std::result::Result<u64, Fail> {
    let found = columns.iter().find(|(name, _)| name.starts_with(title)).map(|(_, id)| *id);
    found.ok_or_else(|| Fail::Wait(format!("Smartsheet: the sheet has no column starting with {title:?}")))
}

/// The register row's cells, the fields the entry form fills. An empty field is left out.
fn register_cells(enquiry: &Value, columns: &[(String, u64)]) -> std::result::Result<Vec<Value>, Fail> {
    let fields = [
        ("Enquiry Date(MM-DD-YY)", "enquiry_date"),
        ("Party Name", "party"),
        ("Enquiry from Email id", "email"),
        ("Email Subject Line", "subject"),
        ("Reference No", "reference_no"),
        ("Enquiry From Contact Person", "contact_person"),
        ("Enquiry From Contact No.", "contact_no"),
    ];
    let mut cells = Vec::new();
    for (title, key) in fields {
        if let Some(value) = enquiry[key].as_str().map(squash).filter(|value| !value.is_empty()) {
            cells.push(json!({"columnId": column(columns, title)?, "value": value}));
        }
    }
    Ok(cells)
}

/// The item rows under the docket: only the items with a clear quantity and unit; an unclear one is left out.
fn item_rows(items: &Value, docket: &str, columns: &[(String, u64)]) -> std::result::Result<Vec<Value>, Fail> {
    let ids = [column(columns, "DOCKET NO.")?, column(columns, "PARTY ITEM NAME")?, column(columns, "QTY")?, column(columns, "Unit")?];
    let clear = items.as_array().into_iter().flatten().filter(|item| item["qty"].is_string() && item["unit"].is_string());
    let row = |item: &Value| {
        let values = [docket.to_string(), squash(item["name"].as_str().unwrap_or("")), item["qty"].as_str().unwrap_or("").into(), item["unit"].as_str().unwrap_or("").into()];
        json!({"toBottom": true, "cells": ids.iter().zip(values).map(|(id, value)| json!({"columnId": id, "value": value})).collect::<Vec<_>>()})
    };
    Ok(clear.map(row).collect())
}

/// The Docket No of a register row already in the sheet with this Reference No (someone entered the mail by hand).
// shortcut: Smartsheet's search is a few minutes behind, so a row entered by hand just now is not seen
fn entered_before(agent: &ureq::Agent, token: &str, sheet_id: u64, reference: &str) -> std::result::Result<Option<String>, Fail> {
    let ids = search(agent, token, sheet_id, reference)?;
    if ids.is_empty() {
        return Ok(None);
    }
    let got = sheet::get(agent, token, &format!("sheets/{sheet_id}?rowIds={}", ids.join(","))).map_err(Fail::Wait)?;
    let columns: Vec<(String, u64)> = got["columns"].as_array().into_iter().flatten().map(|c| (squash(c["title"].as_str().unwrap_or("")), c["id"].as_u64().unwrap_or(0))).collect();
    let (reference_id, docket_id) = (column(&columns, "Reference No")?, column(&columns, "Docket No")?);
    for row in got["rows"].as_array().into_iter().flatten() {
        let cell = |id: u64| row["cells"].as_array().into_iter().flatten().find(|c| c["columnId"].as_u64() == Some(id)).and_then(|c| c["displayValue"].as_str().or(c["value"].as_str())).map(squash);
        if cell(reference_id).is_some_and(|value| value.eq_ignore_ascii_case(reference)) {
            return Ok(Some(cell(docket_id).unwrap_or_default()));
        }
    }
    Ok(None)
}

/// The ids of the first 50 rows Smartsheet's search finds with this exact text ("id,id,...").
fn search(agent: &ureq::Agent, token: &str, sheet_id: u64, text: &str) -> std::result::Result<Vec<String>, Fail> {
    let query: String = text.bytes().map(|b| if b.is_ascii_alphanumeric() { (b as char).to_string() } else { format!("%{b:02X}") }).collect();
    let found = sheet::get(agent, token, &format!("search/sheets/{sheet_id}?query=%22{query}%22")).map_err(Fail::Wait)?;
    Ok(found["results"].as_array().into_iter().flatten().filter(|hit| hit["objectType"] == "row").filter_map(|hit| hit["objectId"].as_u64()).map(|id| id.to_string()).take(50).collect())
}

/// A cell's text, one line, or None when empty.
fn cell_text(row: &Value, column: u64) -> Option<String> {
    let cell = row["cells"].as_array().into_iter().flatten().find(|c| c["columnId"].as_u64() == Some(column))?;
    cell["displayValue"].as_str().or(cell["value"].as_str()).map(squash).filter(|text| !text.is_empty())
}

/// The STATE and Country people chose most often with this Utility in these item rows ([Utility, STATE, Country] ids).
fn usual_place(rows: &Value, columns: [u64; 3], utility: &str) -> Option<(String, String)> {
    let mut counts: Vec<((String, String), usize)> = Vec::new();
    for row in rows["rows"].as_array().into_iter().flatten() {
        let [u, state, country] = columns.map(|id| cell_text(row, id));
        if let (Some(u), Some(state), Some(country)) = (u, state, country) {
            if u.eq_ignore_ascii_case(utility) {
                match counts.iter_mut().find(|(place, _)| *place == (state.clone(), country.clone())) {
                    Some((_, n)) => *n += 1,
                    None => counts.push(((state, country), 1)),
                }
            }
        }
    }
    // The first seen wins a tie: max_by_key keeps the last of equals, so compare on the reversed order.
    counts.into_iter().rev().max_by_key(|(_, n)| *n).map(|(place, _)| place)
}

/// The Utility check runs twice an hour, not every cycle: marketing fills the Utility hours or days later.
const BACKFILL_EVERY: std::time::Duration = std::time::Duration::from_secs(30 * 60);
/// When the last check went through; none yet after a start, so the first cycle checks.
static LAST_BACKFILL: std::sync::Mutex<Option<std::time::Instant>> = std::sync::Mutex::new(None);

fn backfill_due() -> bool {
    LAST_BACKFILL.lock().map(|last| last.is_none_or(|at| at.elapsed() >= BACKFILL_EVERY)).unwrap_or(true)
}

/// Copies the register's Utility, once marketing has filled it, to the empty Utility, STATE and Country cells of the
/// docket's item rows, as people fill them. A mail whose register row has no Utility yet is looked at again at the
/// next check, for 30 days. Returns how many mails were done.
// shortcut: Open Market is mostly UNIVERSAL / India; an export (EXPORT / Togo) then gets India until a person changes it
fn backfill(s: &Sheets, db: &mut postgres::Client) -> std::result::Result<usize, Fail> {
    let pending = db::to_backfill(db)?;
    if pending.is_empty() {
        return Ok(0);
    }
    let (agent, token) = (&s.agent, s.token.as_str());
    let utility_column = column(&s.register, "Utility")?;
    let ids: Vec<String> = pending.iter().map(|(_, _, row_id, _)| row_id.to_string()).collect();
    // A row that is gone (deleted by a person) is simply not in the answer.
    let register = sheet::get(agent, token, &format!("sheets/{}?rowIds={}&columnIds={utility_column}", s.cfg.enquiry_sheet, ids.join(","))).map_err(Fail::Wait)?;
    let [docket_column, item_utility, state, country] = [column(&s.items, "DOCKET NO.")?, column(&s.items, "Utility")?, column(&s.items, "STATE")?, column(&s.items, "Country")?];
    let item_columns = format!("{docket_column},{item_utility},{state},{country}");
    let mut done = 0;
    for (mail_id, docket, row_id, proposed) in pending {
        let row = register["rows"].as_array().into_iter().flatten().find(|row| row["id"].as_i64() == Some(row_id));
        let Some(utility) = row.and_then(|row| cell_text(row, utility_column)) else {
            continue;
        };
        let proposed: Value = serde_json::from_str(&proposed).unwrap_or_default();
        let had_items = proposed["items"].as_array().into_iter().flatten().any(|item| item["qty"].is_string() && item["unit"].is_string());
        let found = search(agent, token, s.items_sheet, &docket)?;
        // Rows of the docket and rows with the same Utility (for STATE and Country), read with the item columns.
        let read = |ids: Vec<String>| -> std::result::Result<Value, Fail> {
            if ids.is_empty() {
                return Ok(json!({"rows": []}));
            }
            sheet::get(agent, token, &format!("sheets/{}?rowIds={}&columnIds={item_columns}", s.items_sheet, ids.join(","))).map_err(Fail::Wait)
        };
        let rows = read(found)?;
        let mine: Vec<&Value> = rows["rows"].as_array().into_iter().flatten().filter(|row| cell_text(row, docket_column).as_deref() == Some(docket.as_str())).collect();
        if mine.is_empty() && had_items {
            continue; // the search has not caught up with the item rows yet
        }
        let place = usual_place(&read(search(agent, token, s.items_sheet, &utility)?)?, [item_utility, state, country], &utility);
        let wanted = [(item_utility, Some(utility.clone())), (state, place.clone().map(|p| p.0)), (country, place.clone().map(|p| p.1))];
        let updates: Vec<Value> = mine.iter().filter_map(|row| {
            let cells: Vec<Value> = wanted.iter().filter(|(id, value)| value.is_some() && cell_text(row, *id).is_none()).map(|(id, value)| json!({"columnId": id, "value": value})).collect();
            (!cells.is_empty()).then(|| json!({"id": row["id"], "cells": cells}))
        }).collect();
        let note = match (updates.is_empty(), put(agent, token, &format!("sheets/{}/rows", s.items_sheet), &Value::from(updates.clone()))) {
            (true, _) | (false, Ok(_)) => None,
            (false, Err(Fail::Refused(why))) => Some(format!("Utility not copied to the item rows: {why}")),
            (false, Err(wait)) => return Err(wait),
        };
        db::write_progress(db, mail_id, "done", None, None, note.as_deref())?;
        let (state, country) = place.unwrap_or(("no STATE known".into(), "no Country known".into()));
        match note {
            Some(why) => println!("[mail {mail_id}] Smartsheet: {docket}, {why}"),
            None if updates.is_empty() => println!("[mail {mail_id}] Smartsheet: {docket}, Utility {utility}: the item rows already had it"),
            None => println!("[mail {mail_id}] Smartsheet: {docket}, Utility {utility} / {state} / {country} filled in {} item row(s)", updates.len()),
        }
        done += 1;
    }
    Ok(done)
}

/// PUT JSON to the API.
fn put(agent: &ureq::Agent, token: &str, path: &str, body: &Value) -> std::result::Result<Value, Fail> {
    let sent = agent.put(format!("{API}/{path}")).header("Authorization", format!("Bearer {token}")).header("Content-Type", "application/json").send(body.to_string().as_bytes());
    let mut response = sent.map_err(|e| Fail::Wait(format!("Smartsheet could not be reached: {e}")))?;
    let status = response.status().as_u16();
    answer(status, &response.body_mut().read_to_string().unwrap_or_default())
}

/// Rows read from the end of the register to find where the new row goes.
const TAIL: u64 = 100;

/// The id of the last row with a Docket No, from the last page of the register. The new row goes right under it, as the
/// form puts it: Smartsheet then copies that row's formulas (Account Holder, Duplicate no ...) into the new row. Empty
/// rows at the end of the sheet have no formulas, so a row put below them gets none.
// shortcut: if the last page held only empty rows the row goes to the bottom; read one page more if that ever happens
fn last_filled(tail: &Value, docket_column: u64) -> Option<i64> {
    let filled = |row: &&Value| row["cells"].as_array().into_iter().flatten().any(|c| c["columnId"].as_u64() == Some(docket_column) && !c["value"].is_null());
    tail["rows"].as_array().into_iter().flatten().rev().find(filled).and_then(|row| row["id"].as_i64())
}

/// The last rows of the register, with only the given columns ("id,id").
fn tail(agent: &ureq::Agent, token: &str, sheet_id: u64, column_ids: &str) -> std::result::Result<Value, Fail> {
    let first = column_ids.split(',').next().unwrap_or("");
    let count = sheet::get(agent, token, &format!("sheets/{sheet_id}?pageSize=1&columnIds={first}")).map_err(Fail::Wait)?["totalRowCount"].as_u64().unwrap_or(0);
    sheet::get(agent, token, &format!("sheets/{sheet_id}?pageSize={TAIL}&page={}&columnIds={column_ids}", count.div_ceil(TAIL).max(1))).map_err(Fail::Wait)
}

/// The id of the last row whose cell in `column` is `value` (spaces and case aside).
fn row_with(tail: &Value, column: u64, value: &str) -> Option<i64> {
    let same = |row: &&Value| {
        let cell = row["cells"].as_array().into_iter().flatten().find(|c| c["columnId"].as_u64() == Some(column));
        cell.and_then(|c| c["displayValue"].as_str().or(c["value"].as_str())).is_some_and(|got| squash(got).eq_ignore_ascii_case(&squash(value)))
    };
    tail["rows"].as_array().into_iter().flatten().rev().find(same).and_then(|row| row["id"].as_i64())
}

/// The form's fields from the proposed row: the date as the form's MM/DD/YYYY, every value on one line.
fn form_fields(enquiry: &Value) -> Value {
    let text = |key: &str| enquiry[key].as_str().map(squash).unwrap_or_default();
    let date = text("enquiry_date");
    let date = match (date.get(0..4), date.get(5..7), date.get(8..10)) {
        (Some(year), Some(month), Some(day)) => format!("{month}/{day}/{year}"),
        _ => date,
    };
    let mut fields = json!({"enquiry_date": date});
    for key in ["party", "email", "subject", "reference_no", "contact_person", "contact_no"] {
        fields[key] = text(key).into();
    }
    fields
}

/// The register row through the entry form, with the print and the files. Smartsheet gives no id back, so the row
/// is then found by its Reference No at the end of the register.
fn by_form(s: &Sheets, form: &Form, enquiry: &Value, reference: &str, files: &[File], mail_id: i64, db: &mut postgres::Client) -> std::result::Result<i64, Fail> {
    let base64 = base64::engine::general_purpose::STANDARD;
    let files: Vec<Value> = files.iter().map(|(name, kind, data)| json!({"name": name, "type": kind, "data": base64.encode(data)})).collect();
    let body = json!({"form_url": form.url, "fields": form_fields(enquiry), "files": files});
    let sent = s.agent.post(format!("{}/submit", form.filler.trim_end_matches('/'))).header("Content-Type", "application/json").send(body.to_string().as_bytes());
    let mut response = sent.map_err(|e| Fail::Wait(format!("the form filler could not be reached: {e}")))?;
    let status = response.status().as_u16();
    let said = response.body_mut().read_to_string().unwrap_or_default();
    match status {
        200..=299 => {}
        400 => return Err(Fail::Refused(format!("the entry form: {said}"))),
        _ => return Err(Fail::Wait(format!("the form filler answered {status}: {said}"))),
    }
    // Submitted: from here the mail is never sent to the form again, even if this process stops now.
    db::write_progress(db, mail_id, "submitted", None, None, None)?;
    println!("[mail {mail_id}] Smartsheet: entry form submitted with {} file(s)", files.len());
    let reference_column = column(&s.register, "Reference No")?;
    for _ in 0..12 {
        std::thread::sleep(std::time::Duration::from_secs(5));
        if let Some(id) = row_with(&tail(&s.agent, &s.token, s.cfg.enquiry_sheet, &reference_column.to_string())?, reference_column, reference) {
            return Ok(id);
        }
    }
    Err(Fail::Refused(format!("the entry form was submitted, but no row with Reference No {reference} turned up in the register within a minute; check it by hand")))
}

/// A file for the row: name, content type, bytes.
type File = (String, String, Vec<u8>);

/// The entry form takes fewer than 10 files ("Please select less than 10 files"); the rest go on the row by the API.
const FORM_FILES: usize = 9;

/// The files people attach with the form: the mail's PDF print first, then the mail's own files.
fn files_of(mail: &ToWrite, db: &mut postgres::Client) -> std::result::Result<Vec<File>, Fail> {
    // The files come from Drive; a Drive failure waits for the next cycle (Fail::Wait).
    let parsed = db::parsed(db, mail.id)?.ok_or_else(|| Fail::Refused("the saved mail cannot be read".into()))?;
    let mailbox: String = db.query_one("SELECT mailbox FROM emails WHERE id = $1", &[&mail.id]).map_err(|e| Fail::Wait(e.to_string()))?.get(0);
    let print = (sheet::print_name(parsed.subject.as_deref().unwrap_or("")), "application/pdf".to_string(), crate::gmail::print::pdf(&mailbox, &parsed));
    let own = parsed.attachments.iter().filter(|file| crate::gmail::analyse::carried(file)).map(|file| {
        let name = file.filename.clone().unwrap_or_else(|| "attachment".into());
        (name, file.content_type.clone().unwrap_or_else(|| "application/octet-stream".into()), file.data.clone())
    });
    Ok(std::iter::once(print).chain(own).collect())
}

/// The Docket No Smartsheet gave the row.
fn docket_of(agent: &ureq::Agent, token: &str, sheet_id: u64, row_id: i64, docket_column: u64) -> std::result::Result<String, Fail> {
    let row = sheet::get(agent, token, &format!("sheets/{sheet_id}/rows/{row_id}")).map_err(Fail::Wait)?;
    let cell = row["cells"].as_array().into_iter().flatten().find(|c| c["columnId"].as_u64() == Some(docket_column));
    let number = cell.and_then(|c| c["displayValue"].as_str().or(c["value"].as_str())).map(squash).filter(|n| !n.is_empty());
    number.ok_or_else(|| Fail::Wait(format!("register row {row_id} has no Docket No yet")))
}

struct Sheets<'a> {
    agent: ureq::Agent,
    token: String,
    cfg: &'a Smartsheet,
    items_sheet: u64,
    register: Vec<(String, u64)>,
    items: Vec<(String, u64)>,
}

/// Takes one mail through the stages it still has. Returns its Docket No and a note on files that did not go.
fn one(s: &Sheets, mail: &ToWrite, db: &mut postgres::Client) -> std::result::Result<(String, Option<String>), Fail> {
    let row: Value = serde_json::from_str(&mail.row).map_err(|e| Fail::Refused(format!("the proposed row cannot be read: {e}")))?;
    let (agent, token, register_sheet) = (&s.agent, s.token.as_str(), s.cfg.enquiry_sheet);
    let mut state = mail.state.clone();
    let mut row_id = mail.sheet_row_id;

    if state == "waiting" {
        let reference = row["enquiry"]["reference_no"].as_str().map(squash).unwrap_or_default();
        if let Some(docket) = entered_before(agent, token, register_sheet, &reference)? {
            return Err(Fail::Refused(format!("Reference No {reference} is already in the register ({docket})")));
        }
        let id = match &s.cfg.form {
            Some(form) => {
                let files = files_of(mail, db)?;
                by_form(s, form, &row["enquiry"], &reference, &files[..files.len().min(FORM_FILES)], mail.id, db)?
            }
            None => {
                let docket_column = column(&s.register, "Docket No")?;
                let tail = tail(agent, token, register_sheet, &docket_column.to_string())?;
                let mut new_row = json!({"cells": register_cells(&row["enquiry"], &s.register)?});
                match last_filled(&tail, docket_column) {
                    Some(above) => new_row["siblingId"] = above.into(),
                    None => new_row["toBottom"] = true.into(),
                }
                let body = json!([new_row]);
                let added = post(agent, token, &format!("sheets/{register_sheet}/rows"), "application/json", None, body.to_string().as_bytes())?;
                added["result"][0]["id"].as_i64().ok_or_else(|| Fail::Wait("Smartsheet gave no id for the new register row".into()))?
            }
        };
        db::write_progress(db, mail.id, "row", None, Some(id), None)?;
        println!("[mail {}] Smartsheet: register row added", mail.id);
        (state, row_id) = ("row".into(), Some(id));
    }
    let row_id = row_id.ok_or_else(|| Fail::Refused("the register row's id was not noted".into()))?;
    let docket = match &mail.docket_no {
        Some(docket) => docket.clone(),
        None => docket_of(agent, token, register_sheet, row_id, column(&s.register, "Docket No")?)?,
    };

    if state == "row" {
        let rows = item_rows(&row["items"], &docket, &s.items)?;
        let count = rows.len();
        if !rows.is_empty() {
            post(agent, token, &format!("sheets/{}/rows", s.items_sheet), "application/json", None, Value::from(rows).to_string().as_bytes())?;
        }
        // shortcut: if this note cannot be saved, the item rows go in a second time next cycle; rare, a person deletes the copies
        db::write_progress(db, mail.id, "items", Some(&docket), None, None)?;
        println!("[mail {}] Smartsheet: {docket}, {count} item row(s) added", mail.id);
    }

    // The files: the print first, then the mail's own files, as people attach them with the form. With the form the
    // first FORM_FILES went in with it, so only the rest are attached here.
    let files: Vec<File> = files_of(mail, db)?.into_iter().skip(if s.cfg.form.is_some() { FORM_FILES } else { 0 }).collect();
    if files.is_empty() {
        db::write_progress(db, mail.id, "written", Some(&docket), None, None)?;
        return Ok((docket, None));
    }
    // After a cut-off cycle, the files already on the row are not attached again.
    let path = format!("sheets/{register_sheet}/rows/{row_id}/attachments");
    let there = sheet::get(agent, token, &path).map_err(Fail::Wait)?;
    let there: Vec<&str> = there["data"].as_array().into_iter().flatten().filter_map(|a| a["name"].as_str()).collect();
    let mut not_attached = Vec::new();
    for (name, content_type, data) in files {
        let name = header_name(&name);
        if there.contains(&name.as_str()) {
            continue;
        }
        match post(agent, token, &path, &content_type, Some(&name), &data) {
            Ok(_) => println!("[mail {}] Smartsheet: attached {name}", mail.id),
            Err(Fail::Refused(why)) => not_attached.push(format!("{name} not attached: {why}")),
            Err(wait) => return Err(wait),
        }
    }
    let note = (!not_attached.is_empty()).then(|| not_attached.join("; "));
    db::write_progress(db, mail.id, "written", Some(&docket), None, note.as_deref())?;
    Ok((docket, note))
}

/// Writes the mails in line and returns how many were finished. Does nothing unless `[smartsheet] write = true`.
pub fn run(cfg: &Smartsheet, db: &mut postgres::Client) -> Result<usize> {
    let Some(items_sheet) = cfg.item_sheet.filter(|_| cfg.write) else {
        return Ok(0);
    };
    let waiting = db::to_write(db, PER_CYCLE)?;
    let cancels = db::to_cancel(db)?;
    if waiting.is_empty() && cancels.is_empty() && !backfill_due() {
        return Ok(0);
    }
    let agent = crate::gmail::analyse::http_agent();
    let token = crate::gmail::analyse::secret(&cfg.token_env)?;
    let wait = |fail: Fail| match fail {
        Fail::Wait(why) | Fail::Refused(why) => why,
    };
    let register = columns(&agent, &token, cfg.enquiry_sheet).map_err(wait)?;
    let items = columns(&agent, &token, items_sheet).map_err(wait)?;
    let sheets = Sheets { agent, token, cfg, items_sheet, register, items };
    // Called off by the sender after its row went in: the row is deleted.
    // shortcut: only "Create a docket" rows are called off, and they have no item rows; delete those too if that changes
    for (id, row_id, docket) in cancels {
        let docket = docket.unwrap_or_else(|| format!("row {row_id}"));
        match delete(&sheets.agent, &sheets.token, &format!("sheets/{}/rows?ids={row_id}&ignoreRowsNotFound=true", cfg.enquiry_sheet)) {
            Ok(_) => {
                db::write_progress(db, id, "cancelled", None, None, Some(&format!("called off: {docket} deleted from the register")))?;
                println!("[mail {id}] called off: {docket} deleted from the register");
            }
            Err(Fail::Refused(why)) => {
                db::write_progress(db, id, "refused", None, None, Some(&format!("called off, but {docket} could not be deleted: {why}")))?;
                println!("[mail {id}] called off, but {docket} could not be deleted, left for a person: {why}");
            }
            Err(Fail::Wait(why)) => return Err(format!("the call-off of mail {id} waits: {why}").into()),
        }
    }
    let mut written = 0;
    for mail in waiting {
        let subject = serde_json::from_str::<Value>(&mail.row).ok().and_then(|row| row["enquiry"]["subject"].as_str().map(String::from)).unwrap_or_default();
        match one(&sheets, &mail, db) {
            Ok((docket, note)) => {
                println!("[mail {}] written to Smartsheet as {docket} | {subject}", mail.id);
                if let Some(note) = note {
                    println!("[mail {}] NOTE: {note}", mail.id);
                }
                written += 1;
            }
            Err(Fail::Refused(why)) => {
                db::write_progress(db, mail.id, "refused", None, None, Some(&why))?;
                println!("[mail {}] not written, left for a person: {why} | {subject}", mail.id);
            }
            Err(Fail::Wait(why)) => return Err(format!("{written} mail(s) written to Smartsheet, the rest wait: {why}").into()),
        }
    }
    if backfill_due() {
        // shortcut: a failed check is tried again next cycle, not 30 minutes later
        backfill(&sheets, db).map_err(|fail| format!("the Utility of the item rows waits: {}", wait(fail)))?;
        if let Ok(mut last) = LAST_BACKFILL.lock() {
            *last = Some(std::time::Instant::now());
        }
    }
    Ok(written)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cols(titles: &[&str]) -> Vec<(String, u64)> {
        titles.iter().enumerate().map(|(i, t)| (squash(t), i as u64 + 1)).collect()
    }

    #[test]
    fn cells_as_the_entry_form_fills_them() {
        // Real titles carry double spaces and a person's name.
        let register = cols(&[
            "Docket No  (Debosmita Nath)", "Enquiry Date(MM-DD-YY)  (Debosmita Nath)", "Party Name  (Debosmita Nath)", "Enquiry from Email id  (Debosmita Nath)",
            "Email Subject Line  (Debosmita Nath)", "Reference No  (Debosmita Nath)", "Enquiry From Contact Person", "Enquiry From Contact No.",
            "Tender/ Purchase/Bugetary/ Laser Tender (Marketing",
        ]);
        let enquiry = json!({"enquiry_date": "2026-12-18", "party": "ASSOCIATED POWER  STRUCTURES PVT. LTD.", "email": "buyer@aps.in", "subject": "Fwd: Inquiry",
                             "reference_no": "ASS181220260805", "contact_person": "NA", "contact_no": null, "type": "Tender"});
        let cells = register_cells(&enquiry, &register).unwrap();
        let by_column: Vec<(u64, &str)> = cells.iter().map(|c| (c["columnId"].as_u64().unwrap(), c["value"].as_str().unwrap())).collect();
        // No Docket No (Smartsheet numbers it), no contact number (empty), no type (marketing fills it, as with the form).
        assert_eq!(by_column, [(2, "2026-12-18"), (3, "ASSOCIATED POWER STRUCTURES PVT. LTD."), (4, "buyer@aps.in"), (5, "Fwd: Inquiry"), (6, "ASS181220260805"), (7, "NA")]);
        assert!(matches!(register_cells(&enquiry, &cols(&["Party Name"])), Err(Fail::Wait(why)) if why.contains("Enquiry Date")));
    }

    #[test]
    fn only_clear_items_go_under_the_docket() {
        let items = cols(&["Primary Column", "DOCKET NO.", "PARTY ITEM NAME", "Utility", "QTY", "Unit"]);
        let proposed = json!([
            {"name": "3C x 300  sqmm\nXLPE", "qty": "2.500", "unit": "KMS"},
            {"name": "Wire 1.5 sqmm, 100 mtr Roll", "qty": "10.000", "unit": null},
            {"name": "Joint kit", "qty": null, "unit": null},
        ]);
        let rows = item_rows(&proposed, "ENQ-22547-25-26", &items).unwrap();
        assert_eq!(rows, [json!({"toBottom": true, "cells": [
            {"columnId": 2, "value": "ENQ-22547-25-26"}, {"columnId": 3, "value": "3C x 300 sqmm XLPE"}, {"columnId": 5, "value": "2.500"}, {"columnId": 6, "value": "KMS"}]})]);
        assert!(item_rows(&json!([]), "ENQ-1", &items).unwrap().is_empty());
    }

    #[test]
    fn the_new_row_goes_under_the_last_filled_one() {
        // The real register ends with empty rows; the last form row is above them.
        let tail = json!({"rows": [
            {"id": 11, "cells": [{"columnId": 7, "value": "ENQ-22545-25-26"}]},
            {"id": 12, "cells": [{"columnId": 7, "value": "ENQ-22546-25-26"}]},
            {"id": 13, "cells": [{"columnId": 7}]},
            {"id": 14, "cells": []},
        ]});
        assert_eq!(last_filled(&tail, 7), Some(12));
        assert_eq!(last_filled(&json!({"rows": [{"id": 13, "cells": [{"columnId": 7}]}]}), 7), None);
        assert_eq!(last_filled(&json!({}), 7), None);
    }

    #[test]
    fn form_fields_and_finding_the_row_after() {
        let enquiry = json!({"enquiry_date": "2026-12-18", "party": "ASSOCIATED POWER  STRUCTURES PVT. LTD.", "email": "buyer@aps.in", "subject": "Fwd:\n Inquiry",
                             "reference_no": "ASS181220260805", "contact_person": "NA", "contact_no": null, "type": "Tender"});
        assert_eq!(form_fields(&enquiry), json!({"enquiry_date": "12/18/2026", "party": "ASSOCIATED POWER STRUCTURES PVT. LTD.", "email": "buyer@aps.in",
            "subject": "Fwd: Inquiry", "reference_no": "ASS181220260805", "contact_person": "NA", "contact_no": ""}));
        // An empty field stays empty: the form filler refuses the row and it waits for a person.
        assert_eq!(form_fields(&json!({}))["enquiry_date"], "");

        let tail = json!({"rows": [
            {"id": 11, "cells": [{"columnId": 5, "value": "ASS181220260805"}]},
            {"id": 12, "cells": [{"columnId": 5, "displayValue": " ass181220260805 "}]},
            {"id": 13, "cells": [{"columnId": 5}]},
        ]});
        assert_eq!(row_with(&tail, 5, "ASS181220260805"), Some(12));
        assert_eq!(row_with(&tail, 5, "VIK111220261024"), None);
    }

    #[test]
    fn state_and_country_as_people_chose_them() {
        let rows = json!({"rows": [
            {"cells": [{"columnId": 1, "value": "Open Market"}, {"columnId": 2, "value": "UNIVERSAL"}, {"columnId": 3, "value": "India"}]},
            {"cells": [{"columnId": 1, "value": "Open Market"}, {"columnId": 2, "value": "EXPORT"}, {"columnId": 3, "value": "Togo"}]},
            {"cells": [{"columnId": 1, "displayValue": "open  market"}, {"columnId": 2, "value": "UNIVERSAL"}, {"columnId": 3, "value": "India"}]},
            {"cells": [{"columnId": 1, "value": "TP Western Odisha Distribution Ltd. (TPWODL)"}, {"columnId": 2, "value": "Odisha"}, {"columnId": 3, "value": "India"}]},
            {"cells": [{"columnId": 1, "value": "Open Market"}]},
        ]});
        let place = |utility: &str| usual_place(&rows, [1, 2, 3], utility);
        assert_eq!(place("Open Market"), Some(("UNIVERSAL".into(), "India".into())));
        assert_eq!(place("TP Western Odisha Distribution Ltd. (TPWODL)"), Some(("Odisha".into(), "India".into())));
        // A utility nobody entered before: no STATE or Country is guessed.
        assert_eq!(place("New Utility Ltd"), None);
        // A tie goes to the first row found.
        let tie = json!({"rows": [
            {"cells": [{"columnId": 1, "value": "X"}, {"columnId": 2, "value": "Bihar"}, {"columnId": 3, "value": "India"}]},
            {"cells": [{"columnId": 1, "value": "X"}, {"columnId": 2, "value": "Odisha"}, {"columnId": 3, "value": "India"}]},
        ]});
        assert_eq!(usual_place(&tie, [1, 2, 3], "X"), Some(("Bihar".into(), "India".into())));
        assert_eq!(cell_text(&json!({"cells": [{"columnId": 9, "value": "  "}]}), 9), None);
    }

    #[test]
    fn what_smartsheet_answers_mean() {
        assert_eq!(answer(200, "{\"result\":[{\"id\":5}]}").unwrap()["result"][0]["id"], 5);
        // This row or file is the problem: noted, left for a person.
        for status in [400, 413, 415] {
            assert!(matches!(answer(status, "bad value"), Err(Fail::Refused(why)) if why.contains("bad value")));
        }
        // The token, the limits or Smartsheet itself: everything waits.
        for status in [401, 403, 404, 429, 500, 503] {
            assert!(matches!(answer(status, ""), Err(Fail::Wait(_))), "{status}");
        }
        assert!(matches!(answer(500, &"x".repeat(5000)), Err(Fail::Wait(why)) if why.len() < 400));
    }

    #[test]
    fn file_names_a_header_can_carry() {
        assert_eq!(header_name("Gmail - Fwd_ Budgetary offer for Pang – Leh (Phyang).pdf"), "Gmail - Fwd_ Budgetary offer for Pang - Leh (Phyang).pdf");
        assert_eq!(header_name("“Spec” \\ ₹.pdf"), "'Spec' ' _.pdf");
    }
}
