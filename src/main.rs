mod config;
mod db;
mod drive;
mod fetch;
mod gmail;
mod google;
mod laserpower;
mod text;
mod ui;

use gmail::{analyse, feed};

use std::process::ExitCode;
use std::time::Duration;

/// The settings of an env file, read the way Docker Compose reads one: `KEY=value` per line, quotes around a value
/// taken off, spaces inside a value kept (an app password is pasted as "abcd efgh ijkl mnop").
// shortcut: a comment after a value ("KEY=value # note") is taken as part of the value; put comments on their own line
fn env_lines(text: &str) -> Vec<(&str, &str)> {
    fn unquote(v: &str) -> Option<&str> {
        ['"', '\''].iter().find_map(|q| v.strip_prefix(*q)?.strip_suffix(*q))
    }
    text.lines()
        .map(str::trim)
        .filter(|line| !line.starts_with('#'))
        .filter_map(|line| line.split_once('='))
        .map(|(key, value)| (key.trim(), unquote(value.trim()).unwrap_or(value.trim())))
        .filter(|(key, _)| !key.is_empty())
        .collect()
}

fn main() -> ExitCode {
    // `.env` of the folder the engine runs in. A setting that is already there (from Docker) wins.
    for (key, value) in env_lines(&std::fs::read_to_string(".env").unwrap_or_default()) {
        if std::env::var_os(key).is_none() {
            // Safe here: nothing else runs yet, no other thread reads the settings.
            unsafe { std::env::set_var(key, value) };
        }
    }
    let flag = |name: &str| std::env::args().any(|a| a == name);
    // Once, before [drive] is set: makes the Drive folder. Needs no config.toml.
    if flag("--drive-setup") {
        return match drive::setup() {
            Ok(id) => {
                println!("Drive folder \"{}\" made in the Google account of GOOGLE_REFRESH_TOKEN, anyone with the link can view.", drive::FOLDER_NAME);
                println!("Put this in config.toml:\n\n[drive]\nfolder = \"{id}\"");
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("Drive setup: {}", full(e.as_ref()));
                ExitCode::FAILURE
            }
        };
    }
    let cfg = match config::load("config.toml") {
        Ok(cfg) => cfg,
        Err(e) => {
            eprintln!("config.toml: {e}");
            return ExitCode::FAILURE;
        }
    };
    let exit = |ok: bool| if ok { ExitCode::SUCCESS } else { ExitCode::FAILURE };
    if flag("--check") {
        return exit(check(&cfg));
    }
    if flag("--estimate") {
        return exit(estimate(&cfg));
    }
    // Only the write step, once: for the mails already in line. Reads and analyses no mail.
    if flag("--write") {
        return exit(write(&cfg, &mut None));
    }
    // Only the tables page (and the GTP feed): reads no mail and changes nothing, to look at the tables from any PC.
    if flag("--ui") {
        feed::start(cfg.smartsheet.as_ref());
        loop {
            std::thread::sleep(Duration::from_secs(3600));
        }
    }
    if let Some(folder) = cfg.drive.as_ref().map(|drive| drive.folder.as_str()) {
        if let Err(e) = drive::start(folder) {
            eprintln!("Google Drive ([drive] in config.toml, GOOGLE_* in .env): {}", full(e.as_ref()));
            return ExitCode::FAILURE;
        }
        println!("Google Drive: on, the files of new mails go to folder {folder}");
    }
    // The GTP feed answers only while the engine keeps running, not for a single cycle.
    if !flag("--once") {
        feed::start(cfg.smartsheet.as_ref());
    }
    loop {
        let ok = cycle(&cfg);
        if flag("--once") {
            return exit(ok);
        }
        std::thread::sleep(Duration::from_secs(cfg.poll_seconds));
    }
}

/// The error with its causes: a database error alone only says "db error".
fn full(e: &dyn std::error::Error) -> String {
    let mut text = e.to_string();
    let mut cause = e.source();
    while let Some(c) = cause {
        text += &format!(": {c}");
        cause = c.source();
    }
    text
}

/// Tests the login of every mailbox. Reads, saves and sends nothing.
fn check(cfg: &config::Config) -> bool {
    let mut ok = true;
    for mb in &cfg.mailbox {
        let report = match mb.flow {
            config::Flow::Gmail => fetch::check(mb),
            config::Flow::Laserpower => laserpower::check(mb),
        };
        match report {
            Ok(report) => println!("{}: {report}", mb.address),
            Err(e) => {
                eprintln!("{}: {}", mb.address, full(e.as_ref()));
                ok = false;
            }
        }
    }
    ok
}

/// Prints what the waiting mails would send to the LLM. Calls no LLM and changes nothing.
fn estimate(cfg: &config::Config) -> bool {
    let (Some(analysis), Some(sheet)) = (&cfg.analysis, &cfg.smartsheet) else {
        eprintln!("config.toml has no [analysis] block, so nothing would be sent");
        return false;
    };
    let result = db::connect(&std::env::var("DATABASE_URL").unwrap_or_default())
        .and_then(|mut db| analyse::estimate(analysis, sheet, &config::own_domains(cfg), &config::gmail_mailboxes(cfg), &mut db));
    result.map_err(|e| eprintln!("estimate: {}", full(e.as_ref()))).is_ok()
}

/// One cycle: saves the new mails of the gmail-flow mailboxes, saves the category mails of the laserpower-flow mailboxes and
/// sends their sent mails to the API, then works out the register rows of the waiting gmail-flow mails and writes the
/// WRITE rows into Smartsheet.
/// A failure in one mailbox does not stop the others.
fn cycle(cfg: &config::Config) -> bool {
    let url = std::env::var("DATABASE_URL").unwrap_or_default();
    // Connect fresh each cycle, so a database restart only costs one cycle.
    let mut db = match db::connect(&url) {
        Ok(db) => db,
        Err(e) => {
            eprintln!("database (DATABASE_URL): {}", full(e.as_ref()));
            return false;
        }
    };
    let mut ok = true;
    for mb in &cfg.mailbox {
        let result = match mb.flow {
            // fetch prints what arrived in each folder, and why each mail was saved or not.
            config::Flow::Gmail => fetch::run(mb, &mut db),
            // Prints each mail it saves or gives to the API. Before the sales register step, which can take minutes.
            config::Flow::Laserpower => laserpower::run(cfg.laserpower.as_ref(), cfg.whatsapp.as_ref(), cfg.analysis.as_ref(), mb, &mut db),
        };
        if let Err(e) = result {
            eprintln!("{}: {}", mb.address, full(e.as_ref()));
            ok = false;
        }
    }
    // Before the analysis, so a reply about a party is never taken for a new enquiry.
    match gmail::party::run(cfg, &mut db) {
        Ok(_) => {}
        Err(e) => {
            eprintln!("party questions: {}", full(e.as_ref()));
            ok = false;
        }
    }
    if let Some(sheet) = &cfg.smartsheet {
        match analyse::run(cfg.analysis.as_ref(), sheet, &config::own_domains(cfg), &config::gmail_mailboxes(cfg), &mut db) {
            // Nothing waiting is not news: the mail lines above already say why.
            Ok(0) => {}
            Ok(done) => println!("[{}] register rows: {done} mail(s) done", fetch::now()),
            Err(e) => {
                eprintln!("register rows: {}", full(e.as_ref()));
                ok = false;
            }
        }
    }
    // After the analysis, so a row worked out in this cycle is written in this cycle.
    let mut db = Some(db);
    let wrote = write(cfg, &mut db);
    // After the write step, so a docket made in this cycle is answered in this cycle.
    if let Some(db) = db.as_mut()
        && let Err(e) = gmail::party::tell_dockets(cfg, db)
    {
        eprintln!("docket replies: {}", full(e.as_ref()));
        ok = false;
    }
    wrote && ok
}

/// The write step (`[smartsheet] write = true`): puts the WRITE rows in line into Smartsheet. `db` is opened when not given.
fn write(cfg: &config::Config, db: &mut Option<postgres::Client>) -> bool {
    let Some(sheet) = cfg.smartsheet.as_ref().filter(|sheet| sheet.write) else {
        return true;
    };
    let result = match db {
        Some(db) => gmail::write::run(sheet, db),
        None => db::connect(&std::env::var("DATABASE_URL").unwrap_or_default()).and_then(|mut db| gmail::write::run(sheet, &mut db)),
    };
    match result {
        Ok(0) => true,
        Ok(done) => {
            println!("[{}] Smartsheet: {done} mail(s) written", fetch::now());
            true
        }
        Err(e) => {
            eprintln!("Smartsheet: {}", full(e.as_ref()));
            false
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn env_file_as_people_write_it() {
        let text = "# passwords\r\nMAIL_PASSWORD=abcd efgh ijkl mnop\r\nTOKEN=\"t0ken\"\r\n KEY = 'k e y' \r\n\r\nURL=postgres://u:p@host:5432/db?x=1\r\nnot a setting\r\nEMPTY=\r\n";
        assert_eq!(
            super::env_lines(text),
            [("MAIL_PASSWORD", "abcd efgh ijkl mnop"), ("TOKEN", "t0ken"), ("KEY", "k e y"), ("URL", "postgres://u:p@host:5432/db?x=1"), ("EMPTY", "")]
        );
    }
}
