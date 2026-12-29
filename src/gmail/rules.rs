//! What plain rules can read from a mail: who the customer is, when they wrote and what kind of enquiry it is.
//! No LLM is used here.

use crate::gmail::analyse::Doc;
use crate::config::Smartsheet;
use crate::db::Pending;
use crate::gmail::sheet::{self, Register};
use serde_json::{Value, json};

const LASER_TENDER: &str = "Laser Tender";

/// One "Forwarded message" block of a mail body.
#[derive(Debug, PartialEq)]
pub struct Forward {
    pub name: Option<String>,
    pub email: String,
    /// "YYYY-MM-DD HH:MM", the clock time as printed.
    pub when: Option<String>,
    pub subject: Option<String>,
    /// Who it went to: its To and Cc lines, lower case.
    pub to: String,
    /// Where the forwarded text starts in the unquoted body.
    pub text_at: usize,
}



/// The body without reply quote marks ("> "), so a forward inside a reply reads like any other.
pub fn unquote(body: &str) -> String {
    body.lines().map(|line| line.trim_start_matches(['>', ' '])).collect::<Vec<_>>().join("\n")
}

/// Every Gmail "---------- Forwarded message ---------" block of an unquoted body, outermost first.
pub fn forwards(text: &str) -> Vec<Forward> {
    let mut found = Vec::new();
    let mut block: Option<Vec<(String, String)>> = None;
    let mut offset = 0;
    // The extra empty line closes a block that runs to the end of the text.
    for line in text.split_inclusive('\n').chain([""]) {
        offset += line.len();
        let line = line.trim();
        let Some(fields) = &mut block else {
            if line.starts_with('-') && line.contains("Forwarded message") {
                block = Some(Vec::new());
            }
            continue;
        };
        let known = line.split_once(':').filter(|(key, _)| ["from", "date", "sent", "subject", "to", "cc"].contains(&key.to_ascii_lowercase().as_str()));
        if let Some((key, value)) = known {
            fields.push((key.to_ascii_lowercase(), value.trim().to_string()));
        } else if line.is_empty() {
            // The header lines end at the first empty line.
            found.extend(forward(fields, offset));
            block = None;
        } else if let Some(last) = fields.last_mut() {
            // A long subject or address list continues on the next line.
            last.1 = format!("{} {line}", last.1);
        }
    }
    found
}

fn forward(fields: &[(String, String)], text_at: usize) -> Option<Forward> {
    let get = |key: &str| fields.iter().find(|(k, _)| k == key).map(|(_, value)| value.as_str());
    // "Name <a@b.com>", "*Name* <a@b.com>" or only the address.
    let from = get("from")?;
    let (name, email) = from.rsplit_once('<').unwrap_or(("", from));
    let email = email.trim_end_matches('>').trim().to_ascii_lowercase();
    if !email.contains('@') || email.contains(' ') {
        return None;
    }
    let name = name.trim().trim_matches(['*', '"', '\'']).trim();
    Some(Forward {
        name: (!name.is_empty()).then(|| name.to_string()),
        email,
        when: get("date").or(get("sent")).and_then(when),
        subject: get("subject").filter(|s| !s.is_empty()).map(String::from),
        to: format!("{} {}", get("to").unwrap_or(""), get("cc").unwrap_or("")).to_ascii_lowercase(),
        text_at,
    })
}

/// "Mon, Dec 7, 2026 at 1:34 PM" or "Mon, 7 Dec 2026 at 13:34" -> "2026-12-07 13:34".
pub fn when(text: &str) -> Option<String> {
    const MONTHS: [&str; 12] = ["jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec"];
    let (mut month, mut numbers, mut half) = (None, Vec::new(), "");
    for word in text.split(|c: char| !c.is_ascii_alphanumeric()) {
        let word = word.to_ascii_lowercase();
        if let Ok(number) = word.parse::<u32>() {
            numbers.push(number);
        } else if word == "am" {
            half = "am";
        } else if word == "pm" {
            half = "pm";
        } else if month.is_none() && word.len() >= 3 {
            month = MONTHS.iter().position(|m| word.starts_with(m));
        }
    }
    // The day stands before the year in both forms, the time after it.
    let year_at = numbers.iter().position(|n| *n >= 1000)?;
    let (day, year) = (*numbers[..year_at].first()?, numbers[year_at]);
    let (hour, minute) = (*numbers.get(year_at + 1)?, *numbers.get(year_at + 2)?);
    let hour = match half {
        "pm" if hour < 12 => hour + 12,
        "am" if hour == 12 => 0,
        _ => hour,
    };
    ((1..=31).contains(&day) && hour < 24 && minute < 60).then_some(())?;
    Some(format!("{year:04}-{:02}-{day:02} {hour:02}:{minute:02}", month? + 1))
}

/// The first Indian mobile number in a text, as its 10 digits.
pub fn phone(text: &str) -> Option<String> {
    // A number is a run of digits; one space or dash between two digits belongs to it ("+91 98300-12345").
    let mut runs = vec![String::new()];
    let mut gap = false;
    for c in text.chars() {
        let run = runs.last_mut().expect("never empty");
        if c.is_ascii_digit() {
            run.push(c);
            gap = false;
        } else if matches!(c, ' ' | '-') && !gap && !run.is_empty() {
            gap = true;
        } else {
            if !run.is_empty() {
                runs.push(String::new());
            }
            gap = false;
        }
    }
    runs.iter().find_map(|run| {
        let digits = match run.len() {
            10 => run.as_str(),
            11 => run.strip_prefix('0')?,
            12 => run.strip_prefix("91")?,
            _ => return None,
        };
        matches!(digits.as_bytes()[0], b'6'..=b'9').then(|| digits.to_string())
    })
}

/// The tender number of a "Create the docket | GEM/2026/B/8313646 | Buyer" subject.
pub fn docket(subject: &str) -> Option<&str> {
    let mut parts = subject.split('|');
    parts.next()?.trim().eq_ignore_ascii_case("create the docket").then_some(())?;
    Some(parts.next()?.trim()).filter(|number| !number.is_empty())
}

/// A subject without its "Fwd:" and "Re:" marks.
fn bare(subject: &str) -> &str {
    let mut subject = subject.trim();
    loop {
        let lower = subject.to_ascii_lowercase();
        let Some(mark) = ["fwd:", "fw:", "re:"].iter().find(|mark| lower.starts_with(**mark)) else { return subject };
        subject = subject[mark.len()..].trim_start();
    }
}

/// Words that mark a tender: "tender", "NIT", "bid", "BOQ", "EMD", or a CESC tender number such as EMSL00379.
/// On the staff's rows of December 2026 these words in the mail gave the staff's type in 107 of 118 mails.
fn names_a_tender(text: &str) -> bool {
    text.split(|c: char| !c.is_ascii_alphanumeric()).any(|word| {
        let word = word.to_ascii_lowercase();
        let number = |rest: &str| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit());
        ["tender", "tenders", "nit", "bid", "bids", "bidding", "bidder", "etender", "boq", "emd"].contains(&word.as_str())
            || ["emsl", "ecst"].iter().any(|prefix| word.strip_prefix(prefix).is_some_and(number))
    })
}

/// Where the text under the first closing line ("Regards,", "Thanking you,") of a message starts.
fn closing(text: &str) -> Option<usize> {
    let mut offset = 0;
    for line in text.split_inclusive('\n') {
        offset += line.len();
        let line = line.trim().trim_end_matches([',', '.', '!']).to_ascii_lowercase();
        if line.len() <= 40 && ["regards", "thanks", "thanking you", "thank you", "sincerely", "faithfully", "truly"].iter().any(|word| line.ends_with(word)) {
            return Some(offset);
        }
    }
    None
}

/// The name a person signs with: the first of the three lines under the closing line that reads like a name,
/// not like a company, an address or a phone line.
fn signer(signature: &str) -> Option<String> {
    signature.lines().map(str::trim).filter(|line| !line.is_empty()).take(3).find_map(|line| {
        // "Mayank Singhal-9812345678" and "*U. Meena*" are names too.
        let line = line.replace('*', "");
        let name = line.split(|c: char| c.is_ascii_digit()).next()?.trim_matches(|c: char| !c.is_alphanumeric() && c != '.');
        let lower = name.to_ascii_lowercase();
        let not_a_person = [
            "ltd", "limited", "pvt", "m/s", "llp", "corporation", "industries", "company", "office", "www", "http",
            "yours", "regards", "thank", "mobile", "phone", "email", "plot no",
        ];
        let ok = (3..=40).contains(&name.len())
            && name.split_whitespace().count() <= 4
            && !name.contains(['@', ':', ','])
            && !not_a_person.iter().any(|word| lower.contains(word));
        ok.then(|| name.to_string())
    })
}

/// The rows of every table in an HTML mail body, cells as plain text. An empty row stands between two tables.
pub fn html_rows(html: &str) -> Vec<Vec<String>> {
    let clean = |text: &str| {
        let text = text.replace("&nbsp;", " ").replace("&#160;", " ").replace("&amp;", "&").replace("&lt;", "<").replace("&gt;", ">");
        text.split_whitespace().collect::<Vec<_>>().join(" ")
    };
    let mut rows: Vec<Vec<String>> = Vec::new();
    let mut row: Option<Vec<String>> = None;
    let mut cell: Option<String> = None;
    let mut rest = html;
    while let Some(open) = rest.find('<') {
        if let Some(cell) = &mut cell {
            cell.push_str(&rest[..open]);
        }
        let Some(close) = rest[open..].find('>') else { break };
        let tag = rest[open + 1..open + close].to_ascii_lowercase();
        rest = &rest[open + close + 1..];
        let name = tag.trim_start_matches('/').split(|c: char| !c.is_ascii_alphanumeric()).next().unwrap_or("");
        match name {
            "td" | "th" | "tr" | "table" => {
                // Each of these ends the cell that is open.
                if let Some(text) = cell.take() {
                    row.get_or_insert_default().push(clean(&text));
                }
                if name == "td" || name == "th" {
                    cell = (!tag.starts_with('/')).then(String::new);
                } else {
                    // A row ends at the next row, also when a table sits inside a cell of another table.
                    rows.extend(row.take().filter(|row| !row.is_empty()));
                    if name == "table" && rows.last().is_some_and(|last| !last.is_empty()) {
                        rows.push(Vec::new());
                    }
                }
            }
            "br" | "p" | "div" => cell.iter_mut().for_each(|cell| cell.push(' ')),
            _ => {}
        }
    }
    rows
}

/// The rows of an Excel file, read back from the text `text::to_text` made of it ("| a | b |" lines).
fn sheet_rows(text: &str) -> Vec<Vec<String>> {
    let cells = |line: &str| Some(line.strip_prefix("| ")?.strip_suffix(" |")?.split(" | ").map(|cell| cell.trim().to_string()).collect());
    // Any other line (a sheet title, PDF text) stands between two tables.
    text.lines().map(|line| cells(line).unwrap_or_default()).collect()
}

/// "m", "km" or "mt" for a unit as people write it ("Mtrs.", "K.M.", "MT"), "other" for anything else.
fn unit_kind(written: &str) -> &'static str {
    let unit: String = written.chars().filter(|c| c.is_ascii_alphabetic()).collect::<String>().to_ascii_lowercase();
    match unit.as_str() {
        "m" | "mtr" | "mtrs" | "mts" | "meter" | "meters" | "metre" | "metres" | "rm" | "rmt" | "rmtr" => "m",
        "km" | "kms" | "kilometer" | "kilometers" | "kilometre" | "kilometres" => "km",
        "mt" | "ton" | "tons" | "tonne" | "tonnes" => "mt",
        _ => "other",
    }
}

/// "2,500.5 Mtr" -> (2500.5, "Mtr"). None when the cell does not start with a number.
fn number(cell: &str) -> Option<(f64, &str)> {
    let cell = cell.trim();
    let end = cell.find(|c: char| !c.is_ascii_digit() && c != ',' && c != '.').unwrap_or(cell.len());
    let value: f64 = cell[..end].replace(',', "").parse().ok()?;
    Some((value, cell[end..].trim()))
}

/// The item list of the first table that has a header row with a quantity column and a description column.
/// Items have the form the LLM gives: name, quantity, unit ("m", "km", "mt", "other") and unit_as_written.
pub fn table_items(rows: &[Vec<String>]) -> Vec<Value> {
    let has = |cell: &str, words: &[&str]| cell.len() <= 40 && words.iter().any(|word| cell.to_ascii_lowercase().contains(word));
    let column = |header: &[String], words: &[&str]| header.iter().position(|cell| has(cell, words));
    for (at, header) in rows.iter().enumerate() {
        let Some(qty) = column(header, &["qty", "quantity", "qnty"]) else { continue };
        // "Item Desc" wins over "Item"; and "Item Sno." or "Item Code" is a serial or code column, never the name.
        let serial = |cell: &str| cell.to_ascii_lowercase().split(|c: char| !c.is_ascii_alphanumeric()).any(|word| ["sno", "sl", "sr", "no", "slno", "srno", "code"].contains(&word));
        // "Specification" comes last: next to an "Item" column it holds a spec code ("TPU-D-ENG-EHV-10059 R1"), not the name.
        let name = column(header, &["desc", "particular"])
            .or(header.iter().position(|cell| has(cell, &["material", "item", "product", "size"]) && !serial(cell)))
            .or(column(header, &["specification"]));
        let Some(name) = name.filter(|name| *name != qty) else { continue };
        // "Qty Unit" is the unit column when another column holds the quantity.
        let unit = (0..header.len()).find(|at| *at != qty && *at != name && has(&header[*at], &["uom", "unit"]) && !has(&header[*at], &["price", "rate"]));
        // "Qty (Mtr)" names the unit of the whole column.
        let header_unit = header[qty].split(|c: char| !c.is_ascii_alphabetic()).find(|word| unit_kind(word) != "other");
        let items: Vec<Value> = rows[at + 1..]
            .iter()
            .take_while(|row| !row.is_empty())
            .filter_map(|row| {
                let name = row.get(name)?.as_str();
                let (quantity, tail) = number(row.get(qty)?)?;
                if name.is_empty() || name.to_ascii_lowercase().starts_with("total") {
                    return None;
                }
                let written = unit.and_then(|unit| row.get(unit)).map(String::as_str).filter(|unit| !unit.is_empty());
                let written = written.or(Some(tail).filter(|tail| !tail.is_empty())).or(header_unit);
                Some(json!({"name": name, "quantity": quantity, "unit": unit_kind(written.unwrap_or("")), "unit_as_written": written}))
            })
            .collect();
        if !items.is_empty() {
            return items;
        }
    }
    Vec::new()
}

/// The item list as far as rules can read it: from a table in an Excel attachment, else from a table in the mail's HTML body.
/// Empty when there is no such table; free text and PDF tables are not read here.
pub fn items(html: Option<&str>, docs: &[Doc]) -> Vec<Value> {
    let sheets = docs.iter().filter_map(|doc| doc.text.as_ref()?.as_ref().ok()).map(|text| table_items(&sheet_rows(text)));
    sheets.chain(html.map(|html| table_items(&html_rows(html)))).find(|items| !items.is_empty()).unwrap_or_default()
}

/// The register type by what the mail says: a GeM bid number, tender words, else a purchase.
pub fn kind(subject: &str, text: &str) -> &'static str {
    if sheet::gem_bid(subject).is_some() {
        LASER_TENDER
    } else if names_a_tender(subject) || names_a_tender(text) {
        "Tender"
    } else {
        "Purchase"
    }
}

/// The fields of an enquiry that are still empty: "party", "contact_person", "contact_no", "items".
pub fn missing(answer: &Value) -> Vec<&'static str> {
    let entry = &answer["entry"];
    let mut open: Vec<&str> = [("party", "party_name"), ("contact_person", "contact_person"), ("contact_no", "contact_no")]
        .into_iter()
        .filter(|(_, key)| entry[*key].is_null())
        .map(|(field, _)| field)
        .collect();
    if answer["items"].as_array().is_none_or(Vec::is_empty) {
        open.push("items");
    }
    open
}

/// The dropdown names that share a word with what a new customer shows of itself (mail domain, display name, signature),
/// best first, at most 20. A person or the LLM picks from these; the full list of 1,000 names is never needed.
pub fn shortlist(parties: &[String], hint: &str) -> Vec<String> {
    // Words that many company names carry say nothing about which company it is.
    const COMMON: [&str; 26] = [
        "limited", "ltd", "pvt", "private", "india", "indian", "company", "corporation", "industries", "enterprises", "engineering",
        "engineers", "projects", "power", "electricals", "electrical", "electric", "cables", "infra", "infrastructure", "services",
        "solutions", "group", "international", "the", "and",
    ];
    let hint = hint.to_ascii_lowercase();
    let hint_words: Vec<&str> = hint.split(|c: char| !c.is_ascii_alphanumeric()).collect();
    let mut found: Vec<(usize, &String)> = parties
        .iter()
        .filter_map(|party| {
            let party_lower = party.to_ascii_lowercase();
            let words = party_lower.split(|c: char| !c.is_ascii_alphanumeric()).filter(|word| word.len() >= 3 && !COMMON.contains(word));
            // A long word may sit inside a mail domain ("skipperlimited"); a short one must stand alone.
            let hits = words.filter(|word| if word.len() >= 5 { hint.contains(word) } else { hint_words.contains(word) }).count();
            (hits > 0).then_some((hits, party))
        })
        .collect();
    found.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(b.1)));
    found.into_iter().take(20).map(|(_, party)| party.clone()).collect()
}

/// A colleague's own words asking for a register entry: "Pls. entry in smartsheet", "add the enquiry to the Smartsheet".
pub fn asks_for_entry(text: &str) -> bool {
    let text = text.to_ascii_lowercase().split_whitespace().collect::<Vec<_>>().join(" ");
    let sheet = text.contains("smartsheet") || text.contains("smart sheet") || text.contains("in the sheet") || text.contains("in sheet");
    sheet && ["entry", "enter", "add", "register"].iter().any(|word| text.contains(word))
}

/// A colleague's own mail (no customer mail forwarded in it) that asks for an entry and carries the enquiry as a file,
/// such as a portal tender's NIT PDF: the file is the enquiry. The party is picked by the LLM from the names of the list
/// that the start of the file and the subject share words with; the colleague stands in as the enquiry's address, as
/// for GeM dockets. `files` is the text of the mail's PDF and Excel files. None when the mail is not such a request.
/// "Enquiry to Quote - M/S TARUN ENTERPRISE": the party a colleague names in the subject of a request for an entry.
/// Only a subject that starts with it: "Re: Enquiry to Quote ..." is a reply, not a request.
fn quote_party(subject: &str) -> Option<&str> {
    let subject = subject.trim();
    let rest = subject.get(..16).filter(|head| head.eq_ignore_ascii_case("enquiry to quote")).map(|_| &subject[16..])?;
    let name = rest.trim_start_matches(|c: char| c.is_whitespace() || matches!(c, '-' | '–' | ':'));
    let name = name.get(..4).filter(|head| head.eq_ignore_ascii_case("m/s ")).map_or(name, |_| &name[4..]).trim();
    (!name.is_empty()).then_some(name)
}

pub fn entry_request(mail: &Pending, files: &str, parties: &[String]) -> Option<(String, Value)> {
    let body = mail.body_text.as_deref().unwrap_or("");
    let quoted = quote_party(mail.subject.as_deref().unwrap_or(""));
    // Without a file to read, only an "Enquiry to Quote - <party>" subject makes it a request (the items are in the
    // body, or in a scanned file or picture): Aniruddha's mails 1266 and 1271 of 28 Dec 2026.
    if !asks_for_entry(body) || (files.trim().is_empty() && quoted.is_none()) {
        return None;
    }
    let subject = bare(mail.subject.as_deref().unwrap_or(""));
    let head: String = files.chars().take(3000).collect();
    let key = |name: &str| name.chars().filter(char::is_ascii_alphanumeric).collect::<String>().to_ascii_lowercase();
    // The name as the dropdown writes it; one that differs ("TARUN ENTERPRISE - 16.03.2026") goes to the short list.
    let party = quoted.and_then(|name| parties.iter().find(|party| key(party) == key(name)));
    let candidates = if party.is_some() { Vec::new() } else { shortlist(parties, &format!("{subject} {head}")) };
    let closest: Vec<&str> = candidates.iter().take(3).map(String::as_str).collect();
    let written = quoted.map_or("see the attached file".to_string(), String::from);
    let answer = json!({
        "entry": {
            "party_name": party,
            "party_as_written": format!("{written}{}", if closest.is_empty() { String::new() } else { format!("; closest: {}", closest.join(", ")) }),
            "customer_email": mail.sender,
            "original_subject": subject,
            "enquiry_datetime": null,
            "contact_person": null,
            "contact_no": null,
            "bid_number": null,
        },
        "party_candidates": candidates,
        "items": [],
    });
    Some((kind(subject, &format!("{body}\n{head}")).to_string(), answer))
}

/// "Create a docket for TAMIL NADU POWER DISTRIBUTION CORPORATION LIMITED | tender No.M.293/2026-27": the tender team's
/// request for a Laser Tender docket; the authority is the text up to the first "|". Only a subject that starts with it.
fn docket_for(subject: &str) -> Option<&str> {
    let subject = subject.trim();
    let rest = subject.get(..19).filter(|head| head.eq_ignore_ascii_case("create a docket for")).map(|_| &subject[19..])?;
    let name = rest.split('|').next()?.trim();
    (!name.is_empty()).then_some(name)
}

/// A reply on a "Create a docket for" mail: never an enquiry. Gives whether it calls the docket off ("Please do not
/// create any docket", Ram Mohan Roy's mails of 28 Dec 2026) and the subject of the request it answers.
pub fn docket_reply(mail: &Pending) -> Option<(bool, &str)> {
    let subject = mail.subject.as_deref().unwrap_or("").trim();
    let request = bare(subject);
    (request != subject && docket_for(request).is_some()).then_some(())?;
    // The quoted request below says "create" but none of these.
    let text = mail.body_text.as_deref().unwrap_or("").to_lowercase();
    Some((["do not create", "don't create", "dont create", "not participating"].iter().any(|words| text.contains(words)), request))
}

/// The Laser Tender row of a "Create a docket for <authority>" mail, as the staff enter these: no item list, the
/// authority as party, the tender team's address, the whole subject, and the person the body names as "Assigned To".
fn tender_docket(mail: &Pending, authority: &str, parties: &[String]) -> Value {
    // "LIMITED" aside: the dropdown has "TAMILNADU TRANSMISSION CORPORATION" for "TAMIL NADU TRANSMISSION CORPORATION LIMITED".
    let key = |name: &str| {
        let key = name.chars().filter(char::is_ascii_alphanumeric).collect::<String>().to_ascii_lowercase();
        key.trim_end_matches("limited").trim_end_matches("ltd").to_string()
    };
    // "TRANSMISSION CORPORATION OF TELANGANA LIMITED (TGTRANSCO)": the dropdown mostly has it without the short form.
    let short = authority.split('(').next().unwrap_or(authority);
    let party = parties.iter().find(|party| key(party) == key(authority) || key(party) == key(short));
    let assigned = mail.body_text.as_deref().unwrap_or("").lines().map(str::trim).find_map(|line| {
        line.get(..12).filter(|head| head.eq_ignore_ascii_case("assigned to:")).map(|_| line[12..].trim()).filter(|name| !name.is_empty())
    });
    let entry = json!({"entry": {"party_name": party, "party_as_written": authority, "customer_email": mail.sender,
                                 "original_subject": mail.subject.as_deref().map(str::trim), "contact_person": assigned}, "items": []});
    sheet::proposed(&entry, LASER_TENDER, parties, mail.sent_local.as_deref())
}

/// What the rules make of one mail.
pub enum Found {
    /// Not an enquiry the rules can see: no register row.
    Other,
    /// A row that needs no item list: tender dockets, whose items people take from the portal.
    Row { kind: String, row: Value },
    /// An enquiry, with its fields as `sheet::proposed` reads them. The item list is still to be found.
    Enquiry { kind: String, answer: Value },
}

/// `own` are the mail domains of our own people: a forward from one of them is not the customer's message.
pub fn read(mail: &Pending, sheet: &Smartsheet, register: &Register, own: &[String]) -> Found {
    let subject = mail.subject.as_deref().unwrap_or("");
    let when = mail.sent_local.as_deref();
    if sheet.gem_sender.as_deref().is_some_and(|sender| sender.eq_ignore_ascii_case(&mail.sender)) {
        let number = docket(subject).map(String::from).or_else(|| sheet::gem_bid(subject));
        if let Some(number) = number {
            let row = match sheet::gem_bid(&number) {
                Some(bid) => sheet::gem_row(&bid, &mail.sender, when, &register.parties),
                None => sheet::proposed(&json!({"entry": {"bid_number": number}}), LASER_TENDER, &register.parties, when),
            };
            return Found::Row { kind: LASER_TENDER.into(), row };
        }
    }
    if let Some(authority) = docket_for(subject) {
        return Found::Row { kind: LASER_TENDER.into(), row: tender_docket(mail, authority, &register.parties) };
    }

    let text = unquote(mail.body_text.as_deref().unwrap_or(""));
    let blocks = forwards(&text);
    let ours = |email: &str| email.rsplit_once('@').is_some_and(|(_, domain)| own.iter().any(|o| o.eq_ignore_ascii_case(domain)));
    let (email, customer, body) = match blocks.iter().find(|block| !ours(&block.email)) {
        Some(block) => (block.email.as_str(), Some(block), &text[block.text_at..]),
        // A mail the customer sent here directly is its own enquiry.
        None if !ours(&mail.sender) => (mail.sender.as_str(), None, text.as_str()),
        None => return Found::Other,
    };

    let party = register.party_by_email.get(email);
    let line = bare(customer.and_then(|c| c.subject.as_deref()).unwrap_or(subject));
    let bid = sheet::gem_bid(line);
    let kind = kind(line, &text);
    // People enter the contact from the signature of the customer's message; the sender's display name is often a department.
    let signature = closing(body).map(|at| &body[at..]);
    let person = signature.and_then(signer).or(customer.and_then(|c| c.name.clone()));
    // A new address: the names in the dropdown that look like this customer, for a person or the LLM to pick from.
    let candidates = match party {
        Some(_) => Vec::new(),
        None => {
            let domain = email.rsplit_once('@').map_or("", |(_, domain)| domain.split('.').next().unwrap_or(""));
            let name = customer.and_then(|c| c.name.as_deref()).unwrap_or("");
            let signed: Vec<&str> = signature.unwrap_or("").lines().map(str::trim).filter(|line| !line.is_empty()).take(6).collect();
            shortlist(&register.parties, &format!("{domain} {name} {}", signed.join(" ")))
        }
    };
    let closest: Vec<&str> = candidates.iter().take(3).map(String::as_str).collect();
    let answer = json!({
        "entry": {
            "party_name": party,
            // Shown to the person who has to pick the party when the address is new.
            "party_as_written": if closest.is_empty() { email.to_string() } else { format!("{email}; closest: {}", closest.join(", ")) },
            "customer_email": email,
            "original_subject": line,
            "enquiry_datetime": customer.and_then(|c| c.when.as_deref()),
            "contact_person": person,
            "contact_no": signature.and_then(phone).or_else(|| phone(body)),
            "bid_number": bid,
        },
        "party_candidates": candidates,
        "items": [],
    });
    Found::Enquiry { kind: kind.to_string(), answer }
}

#[cfg(test)]
mod tests {
    use super::*;

    // A staff member forwards a colleague's forward of the customer's mail; the inner block sits in a quoted reply.
    const BODY: &str = "Please enter.\r\n\r\n---------- Forwarded message ---------\r\nFrom: *Sales Person* <person@us.com>\r\n\
        Date: Thu, Dec 3, 2026 at 2:57 PM\r\nSubject: Fwd: Requirement of LT\r\n cable for Dhanbad\r\nTo: Entry <entry@us.com>\r\n\r\n\r\n\
        > ---------- Forwarded message ---------\r\n> From: Purchase Dept <Purchase@Customer.in>\r\n> Date: Mon, 7 Dec 2026 at 12:28 PM\r\n\
        > Subject: Requirement of LT\r\n> cable for Dhanbad\r\n> To: Sales <person@us.com>\r\n> Cc: A <a@customer.in>, B <\r\n> b@customer.in>\r\n\
        >\r\n> Dear Sir,\r\n> Please quote 3C x 300 sqmm - 2500 Mtr. Call 9000000001 for site details.\r\n>\r\n> Thanks & Regards,\r\n>\r\n\
        > *M/s Customer India Ltd.*\r\n> J. Sahoo-9830012345\r\n> Manager (Purchase)\r\n";

    #[test]
    fn forwarded_blocks() {
        let text = unquote(BODY);
        let blocks = forwards(&text);
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0].name.as_deref(), Some("Sales Person"));
        assert_eq!(blocks[0].email, "person@us.com");
        assert_eq!(blocks[0].when.as_deref(), Some("2026-12-03 14:57"));
        assert_eq!(blocks[0].subject.as_deref(), Some("Fwd: Requirement of LT cable for Dhanbad"));
        assert_eq!(blocks[1].name.as_deref(), Some("Purchase Dept"));
        assert_eq!(blocks[1].email, "purchase@customer.in");
        assert_eq!(blocks[1].when.as_deref(), Some("2026-12-07 12:28"));
        assert!(text[blocks[1].text_at..].trim_start().starts_with("Dear Sir,"));

        // A block at the very end of the text, with only an address.
        let short = forwards("-----Forwarded message-----\nFrom: a@b.com\nSubject: x");
        assert_eq!((short[0].email.as_str(), short[0].name.as_deref(), short[0].when.as_deref()), ("a@b.com", None, None));
        assert!(forwards("Dear Sir,\nFrom: nobody\n\n").is_empty());
        assert!(forwards("---------- Forwarded message ---------\nFrom: no address here\n\n").is_empty());
    }

    #[test]
    fn dates_and_phones() {
        assert_eq!(when("Mon, Dec 7, 2026 at 1:34 PM").as_deref(), Some("2026-12-07 13:34"));
        assert_eq!(when("Sat, 5 Dec 2026 at 12:05 AM").as_deref(), Some("2026-12-05 00:05"));
        assert_eq!(when("Mon, Dec 7, 2026 at 12:28 PM").as_deref(), Some("2026-12-07 12:28"));
        assert_eq!(when("Monday, December 7, 2026 9:05 AM").as_deref(), Some("2026-12-07 09:05"));
        for bad in ["yesterday", "", "Dec 2026", "Mon, Dec 7, 2026", "Mon, Dec 7, 2026 at 25:00"] {
            assert_eq!(when(bad), None, "{bad}");
        }

        assert_eq!(phone("Mob: +91 98300 12345").as_deref(), Some("9830012345"));
        assert_eq!(phone("Ph: 033-4012-3456, M: 09830012345").as_deref(), Some("9830012345"));
        assert_eq!(phone("call 919830012345 or 9830012346").as_deref(), Some("9830012345"));
        assert_eq!(phone("PIN 700001, GEM/2026/B/8313646, 2026-12-07 13:34, GST 19AAACL1234"), None);
    }

    #[test]
    fn subjects() {
        assert_eq!(docket("Create the docket |GEM/2026/B/8313646 | Eastern Railway"), Some("GEM/2026/B/8313646"));
        assert_eq!(docket("Create the docket |2026_REFHQ_812345_1 | IndianOil"), Some("2026_REFHQ_812345_1"));
        assert_eq!(docket("Create the docket"), None);
        assert_eq!(docket("Fwd: Create the docket | GEM/2026/B/8313646"), None);
        assert_eq!(bare(" Fwd: RE: FW: RFQ for cable"), "RFQ for cable");
        assert_eq!(bare("Reminder"), "Reminder");
        for tender in ["E-Tender for ACSR", "NIT no 45", "Tender No. EMSL00379", "Bid due 12 Dec"] {
            assert!(names_a_tender(tender), "{tender}");
        }
        for plain in ["RFQ for Armoured Cable", "Rebid offers", "Extender cable", "EMSL team"] {
            assert!(!names_a_tender(plain), "{plain}");
        }

        // A new customer is narrowed down by the words of its domain and signature; common words and short pieces do not count.
        let parties: Vec<String> = ["SKIPPER LIMITED", "KEC INTERNATIONAL LTD", "ACE POWER SOLUTIONS", "ACER INDIA LTD", "VISHWANATH PROJECTS LIMITED"].map(String::from).into();
        assert_eq!(shortlist(&parties, "skipperlimited Purchase Dept Skipper Ltd, Kolkata"), ["SKIPPER LIMITED"]);
        assert_eq!(shortlist(&parties, "gmail U. Meena M/s: Vishwanath Projects Limited Head Office"), ["VISHWANATH PROJECTS LIMITED"]);
        assert_eq!(shortlist(&parties, "acepower Ace Power Solutions Pvt Ltd"), ["ACE POWER SOLUTIONS"]);
        assert!(shortlist(&parties, "gmail Projects India Limited place").is_empty());

        // The signer is the first name-like line under the closing line.
        let text = "Dear Sir,\nThanks for your mail regarding the order of last month, please see below.\nWith Best Regards,\n\nFor ACME Pvt. Ltd.\n*U. Meena*\nMob: 9830012345\n";
        let signature = &text[closing(text).unwrap()..];
        assert!(signature.starts_with("\nFor ACME"));
        assert_eq!(signer(signature).as_deref(), Some("U. Meena"));
        assert_eq!(signer("Mayank Singhal-9812345678\nDelhi").as_deref(), Some("Mayank Singhal"));
        assert_eq!(signer("Head Office\n3-5-874/A, Hyderguda\nEmail: a@b.in\nSomeone Else"), None);
        assert_eq!(signer("Yours faithfully,\nMobile 9830012345\n*Sambit* *Tripathy*").as_deref(), Some("Sambit Tripathy"));
        assert_eq!(closing("Dear Sir,\nPlease quote."), None);
    }

    #[test]
    fn item_tables() {
        // A layout table around the item table, as Outlook writes it; the signature table after it has no quantity column.
        let html = "<div>Dear Sir,</div><table><tr><td><table border=1>\
            <tr><th>Sl. No.</th><th>Item&nbsp;Code</th><th><b>Material Description</b></th><th>Qty.</th><th>UOM</th><th>Unit Rate</th></tr>\
            <tr><td>1</td><td>A-1</td><td><p>3C x 300 sqmm<br>XLPE &amp; armoured</p></td><td>2,500</td><td>Mtr</td><td></td></tr>\
            <TR><TD>2</TD><TD>A-2</TD><TD>ACSR Zebra</TD><TD>11.52 KM</TD><TD></TD><TD></TD></TR>\
            <tr><td>3</td><td>A-3</td><td>Joint kit</td><td>4</td><td>Nos</td><td></td></tr>\
            <tr><td></td><td></td><td>Total</td><td>2515</td><td></td><td></td></tr>\
            <tr><td>4</td><td>A-4</td><td>Earth wire</td><td>as required</td><td>MT</td><td></td></tr>\
            </table></td></tr></table><table><tr><td>Regards</td><td>J Sahoo</td></tr></table>";
        let found = table_items(&html_rows(html));
        assert_eq!(found, [
            json!({"name": "3C x 300 sqmm XLPE & armoured", "quantity": 2500.0, "unit": "m", "unit_as_written": "Mtr"}),
            json!({"name": "ACSR Zebra", "quantity": 11.52, "unit": "km", "unit_as_written": "KM"}),
            json!({"name": "Joint kit", "quantity": 4.0, "unit": "other", "unit_as_written": "Nos"}),
        ]);
        // These go through the same conversion as the LLM's items.
        let row = sheet::proposed(&json!({"entry": {}, "items": found}), "Purchase", &[], None);
        assert_eq!(row["items"][0], json!({"name": "3C x 300 sqmm XLPE & armoured", "qty": "2.500", "unit": "KMS"}));

        // An Excel sheet, as `text::to_text` writes it, with the unit in the header; a sheet without a quantity column is passed over.
        let sheet = "## Sheet: Cover\n| Tender | 55 |\n## Sheet: BOQ\n| S.N | Particulars | Qty (Kms) |\n| 1 | AL-59 Moose | 120.5 |\n| 2 | AL-59 Zebra |  |\n";
        let excel = Doc { file: crate::fetch::Attachment { filename: None, content_type: None, is_inline: false, data: Vec::new() }, text: Some(Ok(sheet.into())) };
        let found = items(Some(html), &[excel]);
        assert_eq!(found, [json!({"name": "AL-59 Moose", "quantity": 120.5, "unit": "km", "unit_as_written": "Kms"})]);

        // Titles that all start with "Item": the description is the name, not the serial number, and "Qty Unit" is the unit.
        let table = [["Item Sno.", "Item Desc", "Item Qty", "Qty Unit"], ["1", "1.1 KV cable 2cx6mm2 AL PVC.", "0.5", "Kilometre"], ["2", "ACSR Dog", "4", "Nos"]];
        let rows: Vec<Vec<String>> = table.iter().map(|row| row.iter().map(|cell| cell.to_string()).collect()).collect();
        assert_eq!(table_items(&rows), [
            json!({"name": "1.1 KV cable 2cx6mm2 AL PVC.", "quantity": 0.5, "unit": "km", "unit_as_written": "Kilometre"}),
            json!({"name": "ACSR Dog", "quantity": 4.0, "unit": "other", "unit_as_written": "Nos"}),
        ]);
        // An "Item" column and a "specification" column of spec codes (TPCODL): the item is the name; "Specification" alone still is.
        let table = [["Sl.", "Item (as per TPCODL BoQ)", "TPCODL specification", "Qty (m)"], ["1", "33 kV, 3 core, 400 sq.mm cable", "TPU-D-ENG-EHV-10059 R1", "37,150"]];
        let rows: Vec<Vec<String>> = table.iter().map(|row| row.iter().map(|cell| cell.to_string()).collect()).collect();
        assert_eq!(table_items(&rows)[0]["name"], "33 kV, 3 core, 400 sq.mm cable");
        let rows: Vec<Vec<String>> = [["Sl No", "Specification", "Qty"], ["1", "ACSR Panther", "5"]].iter().map(|row| row.iter().map(|cell| cell.to_string()).collect()).collect();
        assert_eq!(table_items(&rows)[0]["name"], "ACSR Panther");
        // Only a serial column and a quantity: there is no name to give, so no items.
        let rows: Vec<Vec<String>> = [["Item No.", "Qty"], ["1", "5"]].iter().map(|row| row.iter().map(|cell| cell.to_string()).collect()).collect();
        assert!(table_items(&rows).is_empty());

        // No table with a quantity column: nothing, so the item list is left to the LLM or a person.
        assert!(items(Some("<table><tr><td>Name</td><td>Phone</td></tr><tr><td>A</td><td>98300</td></tr></table>"), &[]).is_empty());
        assert!(items(None, &[]).is_empty());
        assert_eq!((unit_kind("R.Mtr."), unit_kind("K.M."), unit_kind("M.T"), unit_kind("Drums")), ("m", "km", "mt", "other"));
    }

    #[test]
    fn a_colleague_asks_for_an_entry_of_a_portal_tender() {
        // Mail 1144 of 23 Dec 2026: no customer mail in it, only the railway portal's NIT PDF.
        let asked = mail("amanna@us.com", "North Central Railway Tender No.12corecableRGC5026", "Pls. entry in smartsheet.\n-- Best Regards, Amarnath Manna");
        let parties = ["NORTH CENTRAL RAILWAY", "EAST CENTRAL RAILWAY", "CENTRAL COALFIELDS LIMITED", "ABB"].map(String::from);
        let nit = "NORTH CENTRAL RAILWAY - DIVISION Prayagraj\nTender Notice No: 12corecableRGC5026\nName of Work: Supply of 12 core cable";
        let (kind, answer) = entry_request(&asked, nit, &parties).unwrap();
        assert_eq!(kind, "Tender");
        assert_eq!(answer["party_candidates"][0], "NORTH CENTRAL RAILWAY");
        assert_eq!(answer["entry"]["customer_email"], "amanna@us.com");
        assert_eq!(answer["entry"]["original_subject"], "North Central Railway Tender No.12corecableRGC5026");
        // No file to read, or no request for an entry: not such a mail.
        assert!(entry_request(&asked, " ", &parties).is_none());
        assert!(entry_request(&mail("aniruddha@us.com", "Required approval for New Customer Entry", "kindly allow us to open a new customer in ERP"), nit, &parties).is_none());

        // Mails 1266 and 1271 of 28 Dec 2026: the party in the subject, the items in the body or a scanned file.
        let parties = ["Vaishno Associates Vidyut Projects LLP", "BHUNIA ENTERPRISE", "TARUN ENTERPRISE", "Devanshi Electrical & Construction"].map(String::from);
        let body = "Dear Sandip, Kindly add this enquiry to the smartsheet of *VAISHNO ASSOCIATES VIDYUT PROJECTS LLP*";
        let (_, answer) = entry_request(&mail("aniruddha@us.com", "Enquiry to Quote- VAISHNO ASSOCIATES VIDYUT PROJECTS LLP", body), "", &parties).unwrap();
        assert_eq!(answer["entry"]["party_name"], "Vaishno Associates Vidyut Projects LLP");
        let (_, answer) = entry_request(&mail("aniruddha@us.com", "Enquiry to Quote - M/S Bhunia Enterprise", "Please add this enquiry to the smartsheet"), "", &parties).unwrap();
        assert_eq!(answer["entry"]["party_name"], "BHUNIA ENTERPRISE");
        // A name the dropdown writes otherwise goes to the LLM's short list; a new one is asked about under its own name.
        let (_, answer) = entry_request(&mail("aniruddha@us.com", "Enquiry to Quote - TARUN ENTERPRISE - 16.03.2026", body), "", &parties).unwrap();
        assert_eq!((&answer["entry"]["party_name"], &answer["party_candidates"][0]), (&Value::Null, &json!("TARUN ENTERPRISE")));
        let (_, answer) = entry_request(&mail("aniruddha@us.com", "Enquiry to Quote-NEW PARTY", body), "", &parties).unwrap();
        assert_eq!(answer["entry"]["party_as_written"], "NEW PARTY");
        // A reply to such a mail is no request.
        assert!(entry_request(&mail("enquiry@us.com", "Re: Enquiry to Quote-BHUNIA ENTERPRISE", "Already entered in smartsheet."), "", &parties).is_none());
        assert!(asks_for_entry("Kindly add the enquiry to the Smartsheet for BENGAL POWER"));
        assert!(!asks_for_entry("Please confirm drawing no. / revision"));
    }

    #[test]
    fn the_tender_teams_docket_requests_and_call_offs() {
        let parties = vec!["TAMIL NADU POWER DISTRIBUTION CORPORATION LIMITED".to_string(), "TRANSMISSION CORPORATION OF TELANGANA LIMITED".to_string()];
        let body = "Please create a docket number for the new tender as mentioned below:\n\nTender Reference Number: M.293/2026-27\nAssigned To: RAM MOHAN ROY\nSource: NIC";
        let request = mail("lasertender.one@gmail.com", "Create a docket for Tamil Nadu Power Distribution Corporation Limited | tender No.M.293/2026-27", body);
        let row = tender_docket(&request, docket_for(request.subject.as_deref().unwrap()).unwrap(), &parties);
        let e = &row["enquiry"];
        assert_eq!((e["party"].as_str(), e["type"].as_str(), e["contact_person"].as_str(), e["email"].as_str()),
                   (Some("TAMIL NADU POWER DISTRIBUTION CORPORATION LIMITED"), Some("Laser Tender"), Some("RAM MOHAN ROY"), Some("lasertender.one@gmail.com")));
        assert_eq!((e["reference_no"].as_str(), row["items"].as_array().unwrap().len()), (Some("TAM081220261000"), 0));
        assert_eq!(docket_for("Create a docket for TRANSMISSION CORPORATION OF TELANGANA LIMITED (TGTRANSCO) | tender No.TGPMM11-27/2026"),
                   Some("TRANSMISSION CORPORATION OF TELANGANA LIMITED (TGTRANSCO)"));
        let telangana = mail("lasertender.one@gmail.com", "Create a docket for TRANSMISSION CORPORATION OF TELANGANA LIMITED (TGTRANSCO) | tender No.X", "");
        assert_eq!(tender_docket(&telangana, "TRANSMISSION CORPORATION OF TELANGANA LIMITED (TGTRANSCO)", &parties)["enquiry"]["party"], "TRANSMISSION CORPORATION OF TELANGANA LIMITED");
        let tantransco = ["TAMILNADU TRANSMISSION CORPORATION".to_string()];
        assert_eq!(tender_docket(&request, "TAMIL NADU TRANSMISSION CORPORATION LIMITED (TANTRANSCO)", &tantransco)["enquiry"]["party"], "TAMILNADU TRANSMISSION CORPORATION");
        // A new authority waits for its party, like any enquiry.
        assert!(tender_docket(&request, "NEW BOARD", &parties)["problems"][0].as_str().unwrap().starts_with("party not in the list"));
        // The replies: a call-off, and another reply; neither is a request.
        let off = mail("lasertender.one@gmail.com", "Re: Create a docket for TRANSMISSION CORPORATION OF TELANGANA LIMITED (TGTRANSCO) | tender No.TGPMM11-27/2026",
                       "Please do not create any docket, as we are not participating in this tender\nas per management's decision.\n\nOn Mon wrote:\n> Please create a docket number");
        assert_eq!(docket_reply(&off), Some((true, "Create a docket for TRANSMISSION CORPORATION OF TELANGANA LIMITED (TGTRANSCO) | tender No.TGPMM11-27/2026")));
        assert_eq!(docket_reply(&mail("x@us.com", "Re: Create a docket for A | tender No.1", "Docket no. is ENQ-1.\n> Please create a docket")).map(|r| r.0), Some(false));
        assert_eq!(docket_reply(&request), None);
    }

    fn mail(sender: &str, subject: &str, body: &str) -> Pending {
        Pending {
            id: 1, mailbox: "entry@gmail.com".into(), thread_id: None, sender: sender.into(), subject: Some(subject.into()),
            sent_local: Some("2026-12-08 10:00".into()), body_text: Some(body.into()), body_html: None,
        }
    }

    #[test]
    fn mails_to_rows() {
        let sheet = Smartsheet {
            token_env: "T".into(),
            enquiry_sheet: 1,
            types: [("purchase", "Purchase"), ("tender", "Tender"), ("laser", "Laser Tender")].map(|(k, v)| (k.to_string(), v.to_string())).into(),
            gem_sender: Some("Auto@Us.com".into()),
            item_sheet: None,
            write: false,
            form: None,
            ask_party_cc: None,
            ask_new_party_to: None,
            new_party_via: Vec::new(),
        };
        let register = Register {
            parties: vec!["CUSTOMER  INDIA LTD".into(), "GOVERNMENT-E-MARKETPLACE (GEM)".into()],
            party_by_email: [("purchase@customer.in".to_string(), "CUSTOMER INDIA LTD".to_string())].into(),
        };
        let own = ["us.com".to_string()];

        // The customer is the first block that is not from our own people; its values fill the row.
        let Found::Enquiry { kind, answer } = read(&mail("person@us.com", "Fwd: Requirement of LT cable for Dhanbad", BODY), &sheet, &register, &own) else { panic!() };
        assert_eq!(kind, "Purchase");
        let row = sheet::proposed(&answer, &kind, &register.parties, Some("2026-12-08 10:00"));
        assert_eq!(row["enquiry"], json!({
            "enquiry_date": "2026-12-07", "party": "CUSTOMER  INDIA LTD", "email": "purchase@customer.in",
            "subject": "Requirement of LT cable for Dhanbad", "reference_no": "CUS071220261228",
            "contact_person": "J. Sahoo", "contact_no": "9830012345", "type": "Purchase"
        }));
        assert_eq!(row["problems"], json!([]));

        // A new address: the row is still made, and says who has to be looked up.
        let new = BODY.replace("Purchase@Customer.in", "buyer@new.in").replace("Requirement of LT", "Tender for LT");
        let Found::Enquiry { kind, answer } = read(&mail("person@us.com", "Fwd: x", &new), &sheet, &register, &own) else { panic!() };
        assert_eq!(kind, "Tender");
        let row = sheet::proposed(&answer, &kind, &register.parties, None);
        assert_eq!(row["problems"], json!(["party not in the list: buyer@new.in; closest: CUSTOMER  INDIA LTD"]));
        assert_eq!(answer["party_candidates"], json!(["CUSTOMER  INDIA LTD"]));
        assert_eq!(missing(&answer), ["party", "items"]);

        // Without a signature the sender's display name and the first number of the message are used.
        let unsigned = BODY.replace("Thanks & Regards,", "--");
        let Found::Enquiry { answer, .. } = read(&mail("person@us.com", "Fwd: x", &unsigned), &sheet, &register, &own) else { panic!() };
        assert_eq!((&answer["entry"]["contact_person"], &answer["entry"]["contact_no"]), (&json!("Purchase Dept"), &json!("9000000001")));

        // A mail a customer sent directly is its own enquiry, at the mail's own time.
        let Found::Enquiry { answer, .. } = read(&mail("purchase@customer.in", "RE: Offer", "Please quote."), &sheet, &register, &own) else { panic!() };
        assert_eq!(answer["entry"]["original_subject"], "Offer");
        assert_eq!(sheet::proposed(&answer, "Purchase", &register.parties, Some("2026-12-08 10:00"))["enquiry"]["reference_no"], "CUS081220261000");

        // A forwarded portal tender is entered under its bid number.
        let gem = BODY.replace("Requirement of LT", "GEM/2026/B/8313646 LT");
        let Found::Enquiry { kind, answer } = read(&mail("person@us.com", "Fwd: x", &gem), &sheet, &register, &own) else { panic!() };
        assert_eq!((kind.as_str(), &answer["entry"]["bid_number"]), ("Laser Tender", &json!("GEM/2026/B/8313646")));

        // Our own people writing to each other is no enquiry.
        assert!(matches!(read(&mail("person@us.com", "Leave on Friday", "See you."), &sheet, &register, &own), Found::Other));

        // Tender dockets get their row without an item list; other senders go the normal way.
        let Found::Row { kind, row } = read(&mail("auto@us.com", "Create the docket | GEM/2026/B/8313646 | Railway", ""), &sheet, &register, &own) else { panic!() };
        assert_eq!((kind.as_str(), &row["enquiry"]["reference_no"], &row["enquiry"]["party"]), ("Laser Tender", &json!("GEM/2026/B/8313646"), &json!("GOVERNMENT-E-MARKETPLACE (GEM)")));
        let Found::Row { row, .. } = read(&mail("auto@us.com", "Create the docket |2026_REFHQ_812345_1 | IndianOil", ""), &sheet, &register, &own) else { panic!() };
        assert_eq!(row["enquiry"]["reference_no"], "2026_REFHQ_812345_1");
        assert_eq!(row["problems"][0], "party not in the list: no company found in the mail");
        assert!(matches!(read(&mail("person@us.com", "Create the docket | GEM/2026/B/8313646", ""), &sheet, &register, &own), Found::Other));
        assert!(matches!(read(&mail("auto@us.com", "Create the docket", ""), &sheet, &register, &own), Found::Other));
    }
}
