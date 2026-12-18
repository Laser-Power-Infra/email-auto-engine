use serde::Deserialize;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub poll_seconds: u64,
    pub mailbox: Vec<Mailbox>,
    /// With this block rules work out the sales register row each mail would become. Without it mails are only collected.
    pub smartsheet: Option<Smartsheet>,
    /// With this block an LLM is asked for an item list the rules could not read. Without it no LLM is used at all.
    pub analysis: Option<Analysis>,
    /// With this block the Laser Power step sends the listed sent mails to a POST API. Without it the Sent folder is not read.
    pub laserpower: Option<Laserpower>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Laserpower {
    /// The address every mail is POSTed to.
    pub post_url: String,
    /// Name of the .env line that holds the key, sent as the `x-api-key` header.
    pub api_key_env: String,
}

/// Which work the mails of a mailbox are for. Each flow has its own folder in src/.
#[derive(Deserialize, Default, PartialEq, Debug, Clone, Copy)]
#[serde(rename_all = "lowercase")]
pub enum Flow {
    /// Sales enquiries: the register rows and the GTP feed (src/gmail).
    #[default]
    Gmail,
    /// The Laser Power mailbox (src/laserpower): the mails it sent to the `sent_to` addresses go to a POST API,
    /// and the Inbox mails of its `categories` are saved.
    Laserpower,
}

/// One kind of Inbox mail a Laser Power mailbox saves.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Category {
    /// Saved with the mail (column `category`).
    pub name: String,
    /// A mail belongs to the category when its subject holds one of these as whole words; capitals do not matter.
    pub words: Vec<String>,
    /// A mail whose sender address holds one of these texts never gets the category ("superprocure": its
    /// auction notices are about transport).
    #[serde(default)]
    pub not_from: Vec<String>,
}

/// The mailboxes of one flow.
pub fn mailboxes(cfg: &Config, flow: Flow) -> impl Iterator<Item = &Mailbox> {
    cfg.mailbox.iter().filter(move |mb| mb.flow == flow)
}

fn gmail(cfg: &Config) -> impl Iterator<Item = &Mailbox> {
    mailboxes(cfg, Flow::Gmail)
}

/// The addresses of the mailboxes whose mails are sales enquiries. Only their mails go to the register row step.
pub fn gmail_mailboxes(cfg: &Config) -> Vec<String> {
    gmail(cfg).map(|mb| mb.address.clone()).collect()
}

/// The mail domains of our own people: a message forwarded from one of them is not the customer's.
// shortcut: taken from the listed full-address senders, so a customer listed by full address counts as ours;
// add an own_domains setting when a customer is listed that way
// Only the gmail-flow mailboxes count: this is for the sales rules, and another flow may list a customer by full address.
pub fn own_domains(cfg: &Config) -> Vec<String> {
    const PUBLIC: [&str; 7] = ["gmail.com", "yahoo.com", "yahoo.co.in", "yahoo.in", "outlook.com", "hotmail.com", "rediffmail.com"];
    let senders = gmail(cfg).flat_map(|mb| &mb.senders).filter(|sender| !sender.starts_with('@'));
    let mut domains: Vec<String> = senders
        .chain(gmail(cfg).map(|mb| &mb.address))
        .filter_map(|address| address.rsplit_once('@'))
        .map(|(_, domain)| domain.to_ascii_lowercase())
        .filter(|domain| !PUBLIC.contains(&domain.as_str()))
        .collect();
    domains.sort();
    domains.dedup();
    domains
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Smartsheet {
    pub token_env: String,
    /// The number in the sheet's properties, not the code in its link.
    pub enquiry_sheet: u64,
    /// Category -> value of the register's type column ("Purchase", "Tender", "Laser Tender"). A type that is not listed gets no row.
    pub types: std::collections::BTreeMap<String, String>,
    /// The address the "Create the docket" tender mails come from. Such a mail gets its row without an item list.
    pub gem_sender: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Mailbox {
    pub address: String,
    /// "gmail" (also without the line) or "laserpower".
    #[serde(default)]
    pub flow: Flow,
    pub host: String,
    pub password_env: String,
    /// false = do not read the Inbox (for a mailbox whose mails are only wanted from Trash).
    #[serde(default = "yes")]
    pub include_inbox: bool,
    #[serde(default)]
    pub include_trash: bool,
    /// flow "gmail": mails from these senders are saved.
    #[serde(default)]
    pub senders: Vec<String>,
    /// flow "laserpower": mails of the Sent folder that went to one of these (To, Cc or Bcc) are sent to the API.
    #[serde(default)]
    pub sent_to: Vec<String>,
    /// flow "laserpower": Inbox mails whose subject fits one of these are saved under its name. The first that fits wins.
    #[serde(default)]
    pub categories: Vec<Category>,
    /// "YYYY-MM-DD": the first run reads the mails from this date on. Without it the engine works in real time:
    /// only mails that arrive after its first start are read.
    pub since: Option<String>,
}

fn yes() -> bool {
    true
}

/// "2026-12-02" -> "2-Dec-2026", the date form of an IMAP search.
pub fn imap_date(date: &str) -> Option<String> {
    const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
    let mut parts = date.split('-').map(|p| p.parse::<usize>().ok());
    let (year, month, day) = (parts.next()??, parts.next()??, parts.next()??);
    let ok = parts.next().is_none() && year >= 1970 && (1..=12).contains(&month) && (1..=31).contains(&day);
    ok.then(|| format!("{day}-{}-{year}", MONTHS[month - 1]))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Analysis {
    pub model: String,
    pub api_key_env: String,
    /// Longest attachment text sent with one mail. Longer mails send the start of each file and the parts that look like item lists.
    #[serde(default = "max_chars")]
    pub max_chars_per_mail: usize,
    /// Stop asking the LLM when the last 24 hours have cost this much; later rows are marked for a person instead.
    pub daily_budget_usd: Option<f64>,
    /// The model's price per million tokens, to show and to limit the cost.
    pub usd_per_mtok_in: Option<f64>,
    pub usd_per_mtok_out: Option<f64>,
}

fn max_chars() -> usize {
    120_000
}

pub fn load(path: &str) -> Result<Config, Box<dyn std::error::Error>> {
    from_text(&std::fs::read_to_string(path)?)
}

fn from_text(text: &str) -> Result<Config, Box<dyn std::error::Error>> {
    let cfg: Config = toml::from_str(text)?;
    for mb in &cfg.mailbox {
        match mb.flow {
            Flow::Gmail => {
                if mb.senders.is_empty() {
                    return Err(format!("{}: senders list is empty", mb.address).into());
                }
                if !mb.include_inbox && !mb.include_trash {
                    return Err(format!("{}: include_inbox and include_trash are both false, so nothing would be read", mb.address).into());
                }
                if !mb.sent_to.is_empty() || !mb.categories.is_empty() {
                    return Err(format!("{}: sent_to and categories are only for a mailbox with flow = \"laserpower\"", mb.address).into());
                }
            }
            Flow::Laserpower => {
                // The start date is asked for on purpose: this folder can hold years of mail.
                if mb.sent_to.is_empty() || mb.since.is_none() {
                    return Err(format!("{}: flow \"laserpower\" needs a sent_to list and a since date", mb.address).into());
                }
                for c in &mb.categories {
                    // A word without a letter or digit would fit every subject.
                    let no_words = c.words.is_empty() || c.words.iter().any(|w| !w.chars().any(char::is_alphanumeric));
                    // An empty text is in every address: it would leave out every mail.
                    if c.not_from.iter().any(|text| text.trim().is_empty()) {
                        return Err(format!("{}: category {:?} has an empty not_from entry", mb.address, c.name).into());
                    }
                    if c.name.trim().is_empty() || c.name == crate::laserpower::SENT_CATEGORY || no_words {
                        return Err(format!(
                            "{}: category {:?} needs a name (not \"{}\", that is the name of the sent mails) and words with letters",
                            mb.address,
                            c.name,
                            crate::laserpower::SENT_CATEGORY
                        )
                        .into());
                    }
                }
            }
        }
        if mb.since.as_ref().is_some_and(|d| imap_date(d).is_none()) {
            return Err(format!("{}: since must be a date like 2026-12-02", mb.address).into());
        }
        for s in mb.senders.iter().chain(&mb.sent_to) {
            // These are sent to the mail server inside a quoted search string.
            let clean = s.chars().all(|c| c.is_ascii_graphic() && c != '"' && c != '\\');
            if !clean || !s.contains('@') {
                return Err(format!("{}: bad address entry {s:?}", mb.address).into());
            }
        }
    }
    if cfg.laserpower.as_ref().is_some_and(|lp| !lp.post_url.starts_with("http://") && !lp.post_url.starts_with("https://")) {
        return Err("[laserpower] post_url must start with http:// or https://".into());
    }
    // The LLM is only asked for the item list of a register row.
    if cfg.analysis.is_some() && cfg.smartsheet.is_none() {
        return Err("[analysis] needs a [smartsheet] block".into());
    }
    // A money limit without prices would never stop anything.
    if cfg.analysis.as_ref().is_some_and(|a| a.daily_budget_usd.is_some() && (a.usd_per_mtok_in.is_none() || a.usd_per_mtok_out.is_none())) {
        return Err("[analysis] daily_budget_usd needs usd_per_mtok_in and usd_per_mtok_out".into());
    }
    Ok(cfg)
}

#[cfg(test)]
mod tests {
    #[test]
    fn example_file_is_valid() {
        let cfg = super::load("config.example.toml").unwrap();
        assert_eq!(super::own_domains(&cfg), ["laserpowerinfra.com"]);
        // The first mailbox has no `flow` line, so it is a sales mailbox; the second is not, and its mails stay out of that step.
        assert_eq!(cfg.mailbox[1].flow, super::Flow::Laserpower);
        assert_eq!(super::gmail_mailboxes(&cfg), ["someone@gmail.com"]);
        assert_eq!(super::mailboxes(&cfg, super::Flow::Laserpower).map(|mb| mb.sent_to.len()).collect::<Vec<_>>(), [2]);
        let text = std::fs::read_to_string("config.example.toml").unwrap();
        let refused = |changed: String| super::from_text(&changed).err().map(|e| e.to_string()).unwrap_or_default();
        assert!(!refused(text.replace("\"laserpower\"", "\"sales\"")).is_empty());
        // A Laser Power mailbox without its start date or its list, and a sales mailbox with such a list, are refused.
        assert!(refused(text.replace("since         = \"2026-12-15\"", "")).contains("needs a sent_to list and a since date"));
        assert!(refused(text.replace("flow          = \"laserpower\"", "senders = [\"a@b.com\"]")).contains("are only for"));
        // Its Inbox categories, in the order written. One named like the sent mails, or with a word that fits everything, is refused.
        let names = |cfg: &super::Config| cfg.mailbox[1].categories.iter().map(|c| c.name.clone()).collect::<Vec<_>>();
        assert_eq!(names(&cfg), ["reverse_auction", "tender_clarification"]);
        assert!(refused(text.replace("\"reverse_auction\"", "\"send_armouring\"")).contains("needs a name"));
        assert!(refused(text.replace("\"Required document\"", "\"-\"")).contains("needs a name"));
        // The senders a category leaves out; an empty one would leave out every mail.
        assert_eq!(cfg.mailbox[1].categories[0].not_from, ["superprocure"]);
        assert!(refused(text.replace("\"superprocure\"", "\" \"")).contains("empty not_from"));
        // The POST API is switched off in the example; its block must load once the marks are taken away, and needs a web address.
        assert!(cfg.laserpower.is_none());
        let on = text.replace("# [laserpower]", "[laserpower]").replace("# post_url", "post_url").replace("# api_key_env    = \"LASERPOWER", "api_key_env    = \"LASERPOWER");
        assert_eq!(super::from_text(&on).unwrap().laserpower.unwrap().api_key_env, "LASERPOWER_POST_KEY");
        assert!(refused(on.replace("\"https://", "\"ftp://")).contains("post_url must start with"));
        assert_eq!(cfg.smartsheet.unwrap().types["laser_tender"], "Laser Tender");
        // The LLM is switched off in the example; its block must still load once the marks are taken away.
        assert!(cfg.analysis.is_none());
        let (before, block) = text.split_once("# [analysis]").unwrap();
        let analysis = toml::from_str::<super::Config>(&format!("{before}[analysis]{}", block.replace("\n# ", "\n"))).unwrap().analysis.unwrap();
        assert_eq!(analysis.max_chars_per_mail, 120_000);
        assert_eq!(analysis.daily_budget_usd, Some(2.0));
    }

    #[test]
    fn imap_date() {
        assert_eq!(super::imap_date("2026-12-02").as_deref(), Some("2-Dec-2026"));
        for bad in ["02-12-2026x", "2026-13-01", "2026-12", "2026-12-02-1", "yesterday", ""] {
            assert_eq!(super::imap_date(bad), None, "{bad}");
        }
    }
}
