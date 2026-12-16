mod config;
mod db;
mod fetch;
mod gmail;
mod laserpower;
mod text;

use gmail::{analyse, feed};

use std::process::ExitCode;
use std::time::Duration;

fn main() -> ExitCode {
    dotenvy::dotenv().ok();
    let flag = |name: &str| std::env::args().any(|a| a == name);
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

/// Tests the login of every mailbox. Reads and saves nothing.
fn check(cfg: &config::Config) -> bool {
    let mut ok = true;
    for mb in &cfg.mailbox {
        match fetch::check(mb) {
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

/// Checks every mailbox once, then works out the register rows of the waiting mails of the gmail-flow mailboxes. A failure in one mailbox does not stop the others.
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
        match fetch::run(mb, &mut db) {
            // fetch prints what arrived in each folder, and why each mail was saved or not.
            Ok(_) => {}
            Err(e) => {
                eprintln!("{}: {}", mb.address, full(e.as_ref()));
                ok = false;
            }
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
    ok
}
