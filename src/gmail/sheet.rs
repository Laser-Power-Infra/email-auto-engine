//! The sales register in Smartsheet: reads its party list and its history, and works out the row a mail would become.
//! The write step (write.rs) puts the rows in.

use serde_json::{Value, json};
use std::collections::HashMap;

const API: &str = "https://api.smartsheet.com/2.0";
const PAGE: u64 = 500;

/// Column titles carry double spaces, so compare with single ones.
pub fn squash(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// What the register itself says about parties: the rules look customers up here, not in an LLM.
pub struct Register {
    /// The names the "Party Name" dropdown accepts.
    pub parties: Vec<String>,
    /// Customer address, lower case -> the party people entered for it most often.
    pub party_by_email: HashMap<String, String>,
}

pub fn get(agent: &ureq::Agent, token: &str, path: &str) -> Result<Value, String> {
    let mut response = agent
        .get(format!("{API}/{path}"))
        .header("Authorization", format!("Bearer {token}"))
        .call()
        .map_err(|e| format!("Smartsheet: {e}"))?;
    let status = response.status().as_u16();
    let body = response.body_mut().read_to_string().map_err(|e| format!("Smartsheet: {e}"))?;
    if status != 200 {
        return Err(format!("Smartsheet error {status}: {body}"));
    }
    serde_json::from_str(&body).map_err(|e| format!("Smartsheet: unreadable answer: {e}"))
}

// shortcut: reads the whole register (6,000 rows, 13 requests) in every cycle that has waiting mails;
// keep the result between cycles when the mail volume makes that slow
pub fn register(agent: &ureq::Agent, token: &str, sheet_id: u64) -> Result<Register, String> {
    let columns = get(agent, token, &format!("sheets/{sheet_id}/columns?includeAll=true"))?;
    // A title also carries a person's name, so match on its start only.
    let column = |title: &str| {
        let found = columns["data"].as_array().into_iter().flatten().find(|column| squash(column["title"].as_str().unwrap_or("")).starts_with(title));
        found.ok_or(format!("Smartsheet: the sheet has no column starting with {title:?}"))
    };
    let party = column("Party Name")?;
    let parties: Vec<String> = party["options"].as_array().into_iter().flatten().filter_map(|name| name.as_str().map(String::from)).collect();
    if parties.is_empty() {
        return Err("Smartsheet: the Party Name column has no dropdown".into());
    }
    let ids = [party, column("Enquiry from Email id")?].map(|column| column["id"].as_u64().unwrap_or(0));

    let mut rows = Vec::new();
    for page in 1.. {
        let got = get(agent, token, &format!("sheets/{sheet_id}?pageSize={PAGE}&page={page}&columnIds={},{}", ids[0], ids[1]))?;
        for row in got["rows"].as_array().into_iter().flatten() {
            let cell = |id: u64| {
                let cell = row["cells"].as_array().into_iter().flatten().find(|cell| cell["columnId"].as_u64() == Some(id));
                cell.and_then(|cell| cell["displayValue"].as_str().or(cell["value"].as_str())).unwrap_or("").to_string()
            };
            rows.push(ids.map(cell));
        }
        if page * PAGE >= got["totalRowCount"].as_u64().unwrap_or(0) {
            break;
        }
    }
    Ok(Register { parties, party_by_email: party_by_email(&rows) })
}

/// What the register row of one docket says about its mail. The GTP feed finds the mail with it.
#[derive(Debug, Default, PartialEq)]
pub struct DocketRow {
    pub reference_no: String,
    pub subject: String,
    pub email: String,
    /// "YYYY-MM-DD", as the API gives a date cell.
    pub enquiry_date: String,
}

/// The register rows of one docket number ("ENQ-22389-25-26", already without spaces). Normally one row, or none.
/// Found through Smartsheet's search, since reading the whole register takes 13 requests.
// shortcut: a row made in the last few minutes may not be in Smartsheet's search index yet; the caller asks again later
pub fn docket_rows(agent: &ureq::Agent, token: &str, sheet_id: u64, docket: &str) -> Result<Vec<DocketRow>, String> {
    let found = get(agent, token, &format!("search/sheets/{sheet_id}?query=%22{docket}%22"))?;
    let hits = found["results"].as_array().into_iter().flatten().filter(|hit| hit["objectType"] == "row");
    let ids: Vec<String> = hits.filter_map(|hit| hit["objectId"].as_u64()).map(|id| id.to_string()).take(50).collect();
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let sheet = get(agent, token, &format!("sheets/{sheet_id}?rowIds={}", ids.join(",")))?;
    Ok(rows_of_docket(&sheet, docket))
}

/// From a sheet answer: the rows whose Docket No is this docket. The search also finds the number quoted in other columns.
fn rows_of_docket(sheet: &Value, docket: &str) -> Vec<DocketRow> {
    let column = |title: &str| {
        let found = sheet["columns"].as_array().into_iter().flatten().find(|column| squash(column["title"].as_str().unwrap_or("")).starts_with(title));
        found.and_then(|column| column["id"].as_u64())
    };
    let ids = ["Docket No", "Reference No", "Email Subject Line", "Enquiry from Email id", "Enquiry Date"].map(column);
    let mut rows = Vec::new();
    for row in sheet["rows"].as_array().into_iter().flatten() {
        let cell = |id: Option<u64>| {
            let cell = row["cells"].as_array().into_iter().flatten().find(|cell| id.is_some() && cell["columnId"].as_u64() == id);
            squash(cell.and_then(|cell| cell["displayValue"].as_str().or(cell["value"].as_str())).unwrap_or(""))
        };
        let [number, reference_no, subject, email, enquiry_date] = ids.map(cell);
        if number.replace(' ', "").eq_ignore_ascii_case(docket) {
            rows.push(DocketRow { reference_no, subject, email, enquiry_date });
        }
    }
    rows
}

/// From register rows of [party, email cell]: the party people entered most often for each address.
fn party_by_email(rows: &[[String; 2]]) -> HashMap<String, String> {
    let mut counts: HashMap<String, HashMap<String, usize>> = HashMap::new();
    for [party, emails] in rows {
        let party = squash(party);
        if party.is_empty() {
            continue;
        }
        // One cell can hold several addresses, or "NA".
        for email in emails.split(|c: char| c.is_whitespace() || matches!(c, ',' | ';' | '/' | '<' | '>')).filter(|e| e.contains('@')) {
            *counts.entry(email.to_ascii_lowercase()).or_default().entry(party.clone()).or_default() += 1;
        }
    }
    // Equal counts give the first by alphabet, so the answer never flips between runs.
    let top = |parties: HashMap<String, usize>| parties.into_iter().max_by(|a, b| a.1.cmp(&b.1).then(b.0.cmp(&a.0))).expect("made with one entry").0;
    counts.into_iter().map(|(email, parties)| (email, top(parties))).collect()
}

/// "VIK111220261024": 3 letters of the party, the date as DDMMYYYY, the time on a 12-hour clock.
/// `when` is "YYYY-MM-DD HH:MM".
pub fn reference_no(party: &str, when: &str) -> Option<String> {
    let prefix: String = party.chars().filter(char::is_ascii_alphanumeric).take(3).collect();
    let digits = |range: std::ops::Range<usize>| when.get(range).filter(|part| part.bytes().all(|b| b.is_ascii_digit()));
    let (year, month, day, hour, minute) = (digits(0..4)?, digits(5..7)?, digits(8..10)?, digits(11..13)?, digits(14..16)?);
    let hour = match hour.parse::<u32>().ok()? % 12 {
        0 => 12,
        h => h,
    };
    (prefix.len() == 3).then(|| format!("{}{day}{month}{year}{hour:02}{minute}", prefix.to_ascii_uppercase()))
}

/// The bid number in the subject of a GeM mail, "GEM/2026/B/8313646".
pub fn gem_bid(subject: &str) -> Option<String> {
    let upper = subject.to_ascii_uppercase();
    let bid: String = upper[upper.find("GEM/")?..].chars().take_while(|c| c.is_ascii_alphanumeric() || *c == '/').collect();
    let parts: Vec<&str> = bid.split('/').collect();
    let digits = |part: &str, least: usize| part.len() >= least && part.bytes().all(|b| b.is_ascii_digit());
    let ok = parts.len() == 4 && parts[1].len() == 4 && digits(parts[1], 4) && parts[2].bytes().all(|b| b.is_ascii_alphabetic()) && !parts[2].is_empty() && digits(parts[3], 5);
    ok.then_some(bid)
}

/// The register row of a GeM "Create the docket" mail, filled the way the staff enter these. No LLM is needed for it.
pub fn gem_row(bid: &str, sender: &str, mail_time: Option<&str>, parties: &[String]) -> Value {
    const GEM: &str = "GOVERNMENT-E-MARKETPLACE (GEM)";
    let party = parties.iter().find(|name| squash(name).eq_ignore_ascii_case(GEM));
    let problems: Vec<String> = if party.is_some() { Vec::new() } else { vec![format!("party not in the list: {GEM}")] };
    json!({
        "enquiry": {
            "enquiry_date": mail_time.and_then(|when| when.get(..10)),
            "party": party,
            "email": sender,
            "subject": bid,
            "reference_no": bid,
            "contact_person": "TENDER AUTOMATION",
            "contact_no": "NA",
            "type": "Laser Tender",
        },
        "items": [],
        "problems": problems,
    })
}

/// The register row and item rows one analysed mail would become, with everything that stops it from being entered.
/// `kind` is the register's type value ("Tender", "Purchase", "Laser Tender"); `mail_time` is used when the mail is not a forward.
pub fn proposed(analysis: &Value, kind: &str, parties: &[String], mail_time: Option<&str>) -> Value {
    let entry = &analysis["entry"];
    let text = |key: &str| entry[key].as_str().map(str::trim).filter(|value| !value.is_empty());
    let mut problems = Vec::new();

    // The column only accepts names from its dropdown, so the pick is checked, never trusted.
    let party = text("party_name").and_then(|pick| parties.iter().find(|name| squash(name).eq_ignore_ascii_case(&squash(pick))));
    if party.is_none() {
        let seen = text("party_as_written").or(text("party_name")).unwrap_or("no company found in the mail");
        problems.push(format!("party not in the list: {seen}"));
    }

    let when = text("enquiry_datetime").or(mail_time);
    // People enter a portal tender under its bid number, not under the mail's subject and time.
    let bid = text("bid_number").filter(|_| kind == "Laser Tender");
    let reference = bid.map(String::from).or_else(|| reference_no(party?, when?));
    if reference.is_none() && party.is_some() {
        problems.push("no reference number: the mail's date and time are not known".into());
    }

    let mut items = Vec::new();
    for item in analysis["items"].as_array().into_iter().flatten() {
        let quantity = item["quantity"].as_f64();
        // The Unit column only takes KMS or MT.
        let (quantity, unit) = match item["unit"].as_str() {
            Some("m") => (quantity.map(|q| q / 1000.0), Some("KMS")),
            Some("km") => (quantity, Some("KMS")),
            Some("mt") => (quantity, Some("MT")),
            _ => (quantity, None),
        };
        if quantity.is_none() || unit.is_none() {
            let name = item["name"].as_str().unwrap_or("?");
            problems.push(format!("item {name:?}: quantity or unit not clear ({})", item["unit_as_written"].as_str().unwrap_or("no unit")));
        }
        items.push(json!({"name": item["name"], "qty": quantity.map(|q| format!("{q:.3}")), "unit": unit}));
    }

    json!({
        "enquiry": {
            "enquiry_date": when.and_then(|w| w.get(..10)),
            "party": party,
            "email": text("customer_email").unwrap_or("NA"),
            "subject": bid.or(text("original_subject")),
            "reference_no": reference,
            "contact_person": text("contact_person").unwrap_or("NA"),
            "contact_no": text("contact_no").unwrap_or("NA"),
            "type": kind,
        },
        "items": items,
        "problems": problems,
    })
}

/// The name Gmail gives the PDF print of a mail, which people attach to the register row with the entry form:
/// "Gmail - " and the subject, with the characters a file name cannot hold turned into "_".
pub fn print_name(subject: &str) -> String {
    format!("Gmail - {}.pdf", subject.trim().replace([':', '/', '\\', '?', '*', '"', '<', '>', '|'], "_"))
}

/// A problem that keeps the register row out of the sheet: it waits for a person (HOLD).
fn stops_the_row(problem: &str) -> bool {
    problem.starts_with("party not in the list") || problem.starts_with("no reference number") || problem.starts_with("same enquiry as mail")
}

/// Whether only the party keeps the row out (no repeat, no reminder): then the forwarder can be asked for it (party.rs).
pub fn held_for_party(row: &Value) -> bool {
    let problems: Vec<&str> = row["problems"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
    problems.iter().any(|p| p.starts_with("party not in the list"))
        && problems.iter().all(|p| p.starts_with("party not in the list") || (!stops_the_row(p) && !p.starts_with("same thread as mail")))
}

/// Whether the write step may enter the row: no problem keeps it out, and it is not a later mail of a thread that
/// already has a row (a reminder). An unclear item does not keep the row out; only that item is left out.
pub fn writable(row: &Value) -> bool {
    row["problems"].as_array().into_iter().flatten().filter_map(Value::as_str).all(|problem| !stops_the_row(problem) && !problem.starts_with("same thread as mail"))
}

/// What a row (as `proposed` or `gem_row` made it, with its `files`) would put into the two sheets, laid out to be read
/// on a console: the register row as the entry form sends it, one field per line with its files, and the item rows as
/// a table. A field the engine does not fill (the Docket No is Smartsheet's own number) stays empty.
/// Nothing is written; in the dry run this is read next to what people entered.
/// `WRITE` marks a row that could go in as it is, `HOLD` one that could not, with the reason.
pub fn log_lines(mail_id: i64, row: &Value) -> Vec<String> {
    let enquiry = &row["enquiry"];
    let text = |value: &Value| value.as_str().unwrap_or("").split_whitespace().collect::<Vec<_>>().join(" ");
    let problems: Vec<&str> = row["problems"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
    let stops_the_row = |problem: &&str| stops_the_row(problem);
    let reasons: Vec<&str> = problems.iter().copied().filter(stops_the_row).collect();
    let status = if reasons.is_empty() { "WRITE".to_string() } else { format!("HOLD ({})", reasons.join("; ")) };
    // The sheet's date column shows MM-DD-YY.
    let date = enquiry["enquiry_date"].as_str().and_then(|d| Some(format!("{}-{}-{}", d.get(5..7)?, d.get(8..10)?, d.get(2..4)?)));

    let mut lines = vec![format!("[mail {mail_id}] Sales Enquiry 3: {status}")];
    let columns = [
        ("Docket No", String::new()),
        ("Enquiry Date(MM-DD-YY)", date.unwrap_or_default()),
        ("Party Name", text(&enquiry["party"])),
        ("Enquiry from Email id", text(&enquiry["email"])),
        ("Email Subject Line", text(&enquiry["subject"])),
        ("Reference No", text(&enquiry["reference_no"])),
        ("Enquiry From Contact Person", text(&enquiry["contact_person"])),
        ("Enquiry From Contact No.", text(&enquiry["contact_no"])),
        // The form leaves this box unchecked.
        ("Enquiry Forwarded To UIC", String::new()),
    ];
    lines.extend(columns.iter().map(|(title, value)| format!("    {title:<27} : {value}").trim_end().to_string()));
    // The files the form carries, one per line under the first.
    let files: Vec<String> = row["files"].as_array().into_iter().flatten().map(text).collect();
    lines.push(format!("    {:<27} : {}", "Attachments", files.first().map_or("", String::as_str)).trim_end().to_string());
    lines.extend(files.iter().skip(1).map(|file| format!("{:34}{file}", "")));

    let items: Vec<&Value> = row["items"].as_array().into_iter().flatten().collect();
    if !items.is_empty() {
        // The item name comes last, so the other columns stay in line however long a name is.
        lines.push(format!("[mail {mail_id}] SALES ENQUIRY ITEM LIST ERP 11: {} row(s)", items.len()));
        lines.push(format!("    {:<10} | {:>9} | {:<4} | PARTY ITEM NAME", "DOCKET NO.", "QTY", "Unit"));
        for item in items {
            let clear = !item["qty"].is_null() && !item["unit"].is_null();
            let hold = if clear { "" } else { "   <- HOLD (quantity or unit not clear)" };
            lines.push(format!("    {:<10} | {:>9} | {:<4} | {}{hold}", "", text(&item["qty"]), text(&item["unit"]), text(&item["name"])));
        }
    }
    // The form has no field for the type: the marketing team fills that column later.
    lines.push(format!("[mail {mail_id}] NOTE: type by rules: {} (Tender/ Purchase is not a form field; marketing fills it later)", text(&enquiry["type"])));
    for problem in problems.iter().filter(|problem| !stops_the_row(*problem) && !problem.starts_with("item \"")) {
        match problem.starts_with("item list not read") {
            true => lines.push(format!("[mail {mail_id}] SALES ENQUIRY ITEM LIST ERP 11: HOLD ({problem})")),
            false => lines.push(format!("[mail {mail_id}] NOTE: {problem}")),
        }
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_row_of_a_docket() {
        // Column titles carry double spaces and a person's name. The search also returns a row that only quotes the number.
        let sheet = json!({
            "columns": [{"id": 1, "title": "Docket No"}, {"id": 2, "title": "Reference  No"}, {"id": 3, "title": "Email Subject Line (Puja)"},
                        {"id": 4, "title": "Enquiry from Email id"}, {"id": 5, "title": "Enquiry Date(MM-DD-YY)"}, {"id": 6, "title": "Remarks"}],
            "rows": [
                {"cells": [{"columnId": 1, "value": "ENQ- 22389-25-26"}, {"columnId": 2, "value": "VIK111220261024"}, {"columnId": 3, "displayValue": "Fwd:  Cable enquiry"},
                           {"columnId": 4, "value": "buyer@customer.in"}, {"columnId": 5, "value": "2026-12-11"}]},
                {"cells": [{"columnId": 1, "value": "ENQ-30000-25-26"}, {"columnId": 6, "value": "same as ENQ-22389-25-26"}]},
            ],
        });
        let row = DocketRow { reference_no: "VIK111220261024".into(), subject: "Fwd: Cable enquiry".into(), email: "buyer@customer.in".into(), enquiry_date: "2026-12-11".into() };
        assert_eq!(rows_of_docket(&sheet, "ENQ-22389-25-26"), vec![row]);
        assert!(rows_of_docket(&sheet, "ENQ-1-25-26").is_empty());
    }

    #[test]
    fn reference_numbers_as_people_write_them() {
        // Real rows of the register.
        assert_eq!(reference_no("VIKRAN ENGINEERING LIMITED", "2026-12-11 10:24").as_deref(), Some("VIK111220261024"));
        assert_eq!(reference_no("S.K MAHAPATRA", "2026-12-07 13:34").as_deref(), Some("SKM071220260134"));
        assert_eq!(reference_no("ARS TRADING COMPANY", "2026-12-09 12:05").as_deref(), Some("ARS091220261205"));
        assert_eq!(reference_no("ars trading", "2026-12-09 00:05:59").as_deref(), Some("ARS091220261205"));
        for (party, when) in [("AB", "2026-12-09 12:05"), ("ABC", "9 Dec 2026, 12:05 PM"), ("ABC", "2026-12-09"), ("ABC", "")] {
            assert_eq!(reference_no(party, when), None, "{party} {when}");
        }
    }

    #[test]
    #[ignore = "reads the real sheet: needs SMARTSHEET_API_TOKEN and the sheet id in config.toml"]
    fn register_of_the_real_sheet() {
        let (Ok(token), Ok(cfg)) = (std::env::var("SMARTSHEET_API_TOKEN"), crate::config::load("config.toml")) else { return };
        let Some(sheet) = cfg.smartsheet else { return };
        let register = register(&crate::gmail::analyse::http_agent(), &token, sheet.enquiry_sheet).unwrap();
        assert!(register.parties.len() > 1000, "only {} names", register.parties.len());
        assert!(register.party_by_email.len() > 500, "only {} addresses", register.party_by_email.len());
        let refused = super::register(&crate::gmail::analyse::http_agent(), "wrong-token", sheet.enquiry_sheet).err().unwrap_or_default();
        assert!(refused.contains("Smartsheet error 40"), "{refused}");
        // The GTP feed's lookup: a number no row has gives no row, not an error.
        assert_eq!(docket_rows(&crate::gmail::analyse::http_agent(), &token, sheet.enquiry_sheet, "ENQ-0-00-00"), Ok(Vec::new()));
    }

    #[test]
    fn register_history() {
        let row = |party: &str, email: &str| [party, email].map(String::from);
        let rows = [
            row("ACME  LTD", "Buyer@Acme.in"),
            row("ACME LTD", "buyer@acme.in / second@acme.in"),
            row("ACME LTD", "NA"),
            // A shared address: the party entered most often wins.
            row("OTHER CO", "buyer@acme.in"),
            row("", "lost@x.in"),
        ];
        let found = party_by_email(&rows);
        assert_eq!(found["buyer@acme.in"], "ACME LTD");
        assert_eq!(found["second@acme.in"], "ACME LTD");
        assert_eq!(found.len(), 2);
    }

    #[test]
    fn gem_mails_by_rule() {
        assert_eq!(gem_bid("Create the docket | GEM/2026/B/8313646 | Cables").as_deref(), Some("GEM/2026/B/8313646"));
        assert_eq!(gem_bid("Fwd: gem/2026/b/8327566").as_deref(), Some("GEM/2026/B/8327566"));
        for subject in ["Create the docket", "GEM/2026/B/12", "GEM/26/B/8313646", "GEM portal is down", ""] {
            assert_eq!(gem_bid(subject), None, "{subject}");
        }

        let parties = ["GOVERNMENT-E-MARKETPLACE  (GEM)".to_string()];
        let row = gem_row("GEM/2026/B/8313646", "auto@us.com", Some("2026-12-04 10:00"), &parties);
        assert_eq!(row["enquiry"], json!({
            "enquiry_date": "2026-12-04", "party": "GOVERNMENT-E-MARKETPLACE  (GEM)", "email": "auto@us.com",
            "subject": "GEM/2026/B/8313646", "reference_no": "GEM/2026/B/8313646",
            "contact_person": "TENDER AUTOMATION", "contact_no": "NA", "type": "Laser Tender"
        }));
        assert_eq!(row["problems"], json!([]));
        assert_eq!(gem_row("GEM/2026/B/8313646", "auto@us.com", None, &[])["problems"][0], "party not in the list: GOVERNMENT-E-MARKETPLACE (GEM)");
    }

    #[test]
    fn rows_as_the_sheets_show_them() {
        let parties = ["ACME  LTD".to_string()];
        let analysis = json!({
            "entry": {
                "party_name": "acme ltd", "customer_email": "pur@acme.in", "original_subject": "LT\n cable", "enquiry_datetime": "2026-12-07 13:34",
                "contact_person": "J Sahoo", "contact_no": "9830012345"
            },
            "items": [
                {"name": "33kV cable", "quantity": 2600, "unit": "m", "unit_as_written": "Mtrs"},
                {"name": "Joint kit", "quantity": 4, "unit": "other", "unit_as_written": "Nos"}
            ]
        });
        let mut row = proposed(&analysis, "Purchase", &parties, None);
        row["problems"].as_array_mut().unwrap().push("same thread as mail 198, which already has a row".into());
        row["files"] = json!([print_name("Fwd: LT cable"), "BOQ.xlsx"]);
        assert_eq!(log_lines(231, &row), [
            "[mail 231] Sales Enquiry 3: WRITE",
            "    Docket No                   :",
            "    Enquiry Date(MM-DD-YY)      : 12-07-26",
            "    Party Name                  : ACME LTD",
            "    Enquiry from Email id       : pur@acme.in",
            "    Email Subject Line          : LT cable",
            "    Reference No                : ACM071220260134",
            "    Enquiry From Contact Person : J Sahoo",
            "    Enquiry From Contact No.    : 9830012345",
            "    Enquiry Forwarded To UIC    :",
            "    Attachments                 : Gmail - Fwd_ LT cable.pdf",
            &format!("{:34}BOQ.xlsx", ""),
            "[mail 231] SALES ENQUIRY ITEM LIST ERP 11: 2 row(s)",
            "    DOCKET NO. |       QTY | Unit | PARTY ITEM NAME",
            "               |     2.600 | KMS  | 33kV cable",
            "               |     4.000 |      | Joint kit   <- HOLD (quantity or unit not clear)",
            "[mail 231] NOTE: type by rules: Purchase (Tender/ Purchase is not a form field; marketing fills it later)",
            "[mail 231] NOTE: same thread as mail 198, which already has a row",
        ]);

        // A new customer and an unread item list: both sheets are on hold, each with its reason, and the party stays empty.
        let mut row = proposed(&json!({"entry": {"party_as_written": "buyer@new.in"}, "items": []}), "Tender", &parties, Some("2026-12-08 10:00"));
        row["problems"].as_array_mut().unwrap().push("item list not read: needs a person".into());
        let lines = log_lines(7, &row);
        assert_eq!(lines[0], "[mail 7] Sales Enquiry 3: HOLD (party not in the list: buyer@new.in)");
        assert_eq!(lines[2..4], ["    Enquiry Date(MM-DD-YY)      : 12-08-26", "    Party Name                  :"]);
        // No file list was given: the field is there and empty.
        assert_eq!(lines[10], "    Attachments                 :");
        assert!(lines[11].starts_with("[mail 7] NOTE: type by rules: Tender ("));
        assert_eq!(lines[12], "[mail 7] SALES ENQUIRY ITEM LIST ERP 11: HOLD (item list not read: needs a person)");
        assert_eq!(lines.len(), 13);

        // A tender docket: the register row only, no item table.
        let lines = log_lines(9, &gem_row("GEM/2026/B/8313646", "auto@us.com", Some("2026-12-04 10:00"), &["GOVERNMENT-E-MARKETPLACE (GEM)".to_string()]));
        assert_eq!(lines.len(), 12);
        assert_eq!(lines[0], "[mail 9] Sales Enquiry 3: WRITE");
        assert_eq!(lines[3], "    Party Name                  : GOVERNMENT-E-MARKETPLACE (GEM)");
        assert_eq!(lines[6], "    Reference No                : GEM/2026/B/8313646");
        assert!(lines[11].starts_with("[mail 9] NOTE: type by rules: Laser Tender ("));

        // The print of the mail is named as Gmail names it (real names from the sheet).
        assert_eq!(print_name("Fwd: Enquiry of cable at Dhanbad"), "Gmail - Fwd_ Enquiry of cable at Dhanbad.pdf");
        assert_eq!(print_name(" Fwd: Offer for 400 KV D/C Line? "), "Gmail - Fwd_ Offer for 400 KV D_C Line_.pdf");
    }

    #[test]
    fn proposed_rows() {
        let parties = ["S.K  MAHAPATRA".to_string(), "GOVERNMENT-E-MARKETPLACE (GEM)".to_string()];
        let analysis = json!({
            "entry": {
                "party_name": "s.k mahapatra", "party_as_written": "SK Mahapatra & Co", "customer_email": "pur@x.com",
                "original_subject": "LT AB Cable", "enquiry_datetime": "2026-12-07 13:34", "contact_person": "J Sahoo",
                "contact_no": null, "bid_number": "TN-55"
            },
            "items": [
                {"name": "33kV cable", "quantity": 2600, "unit": "m", "unit_as_written": "Mtrs"},
                {"name": "ACSR Zebra", "quantity": 11.52, "unit": "km", "unit_as_written": "KM"},
                {"name": "Joint kit", "quantity": 4, "unit": "other", "unit_as_written": "Nos"}
            ]
        });
        let row = proposed(&analysis, "Purchase", &parties, None);
        // The dropdown's own spelling is used, and a purchase keeps the mail's subject even when it names a tender number.
        assert_eq!(row["enquiry"], json!({
            "enquiry_date": "2026-12-07", "party": "S.K  MAHAPATRA", "email": "pur@x.com", "subject": "LT AB Cable",
            "reference_no": "SKM071220260134", "contact_person": "J Sahoo", "contact_no": "NA", "type": "Purchase"
        }));
        assert_eq!(row["items"][0], json!({"name": "33kV cable", "qty": "2.600", "unit": "KMS"}));
        assert_eq!(row["items"][1], json!({"name": "ACSR Zebra", "qty": "11.520", "unit": "KMS"}));
        assert_eq!(row["items"][2]["unit"], Value::Null);
        assert_eq!(row["problems"], json!(["item \"Joint kit\": quantity or unit not clear (Nos)"]));

        // A portal tender is entered under its bid number.
        let gem = json!({"entry": {"party_name": "GOVERNMENT-E-MARKETPLACE (GEM)", "bid_number": "GEM/2026/B/8313646"}, "items": []});
        let row = proposed(&gem, "Laser Tender", &parties, Some("2026-12-04 10:00"));
        assert_eq!(row["enquiry"]["reference_no"], "GEM/2026/B/8313646");
        assert_eq!(row["enquiry"]["subject"], "GEM/2026/B/8313646");
        assert_eq!(row["enquiry"]["enquiry_date"], "2026-12-04");
        assert_eq!(row["enquiry"]["email"], "NA");

        // A party outside the dropdown is reported, not passed on.
        let unknown = json!({"entry": {"party_name": "Acme Cables", "party_as_written": "Acme Cables Pvt Ltd"}, "items": []});
        let row = proposed(&unknown, "Tender", &parties, Some("2026-12-04 10:00"));
        assert_eq!(row["enquiry"]["party"], Value::Null);
        assert_eq!(row["enquiry"]["reference_no"], Value::Null);
        assert_eq!(row["problems"], json!(["party not in the list: Acme Cables Pvt Ltd"]));
    }
}
