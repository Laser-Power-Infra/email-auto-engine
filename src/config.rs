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
    /// The messaging queue of the notification service. A category's `whatsapp` part puts its messages there.
    pub whatsapp: Option<Whatsapp>,
    /// With this block every file of a saved mail goes to Google Drive and the database keeps its link, not the file.
    pub drive: Option<Drive>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Drive {
    /// The folder's id, as `--drive-setup` prints it.
    pub folder: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Whatsapp {
    /// Name of the .env line that holds the queue's address (amqps://user:password@host/vhost).
    pub queue_url_env: String,
}

/// Where the WhatsApp message about a new mail of a category goes.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WhatsappTo {
    /// Which number sends it, by the notification service's names: "puja" or "reminder_engine".
    pub sender: String,
    /// A group id like 1203...@g.us, or a phone number with country code, digits only.
    pub to: String,
    /// true: the mail goes as its PDF print, with the details as caption, and each attached PDF after it.
    #[serde(default)]
    pub pdf: bool,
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
    /// A subject that also holds one of these words never gets the category ("payment": "RA-05" is then a bill).
    #[serde(default)]
    pub not_words: Vec<String>,
    /// With this part every newly saved mail of the category is told on WhatsApp, once.
    pub whatsapp: Option<WhatsappTo>,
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
    /// The item list sheet ("SALES ENQUIRY ITEM LIST ERP 11"); its rows link to the register by DOCKET NO.
    pub item_sheet: Option<u64>,
    /// true: every new WRITE row goes into the two sheets with its files. false (also without the line): dry run.
    #[serde(default)]
    pub write: bool,
    /// The register row (with the print and the files) goes in through the entry form, by the browser in form/, for
    /// an account that may not fill the register's locked columns. Without it the row goes in through the API.
    pub form: Option<Form>,
    /// A row held because its party is not in the list: the forwarder is asked by a reply on the mail, with this address
    /// in Cc, and the row is entered once someone answers on that thread with the party (src/gmail/party.rs).
    pub ask_party_cc: Option<String>,
    /// A new party: an enquiry whose forwarded chain holds a mail from or to one of `new_party_via` (the shared inboxes) is
    /// asked about only to this person, who gives it to an account holder.
    pub ask_new_party_to: Option<String>,
    #[serde(default)]
    pub new_party_via: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Form {
    /// The form's link; it must fill `enquiry_sheet`.
    pub url: String,
    /// The form filler's address on the Docker network, "http://email-form-filler:3000".
    pub filler: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Mailbox {
    pub address: String,
    /// "gmail" (also without the line) or "laserpower".
    #[serde(default)]
    pub flow: Flow,
    pub host: String,
    /// The `.env` line with the mailbox's app password. Left out when `token_env` is there.
    #[serde(default)]
    pub password_env: String,
    /// In its place, for a mailbox without 2-Step Verification (no app password can exist there): the `.env` line with
    /// the mailbox's Google sign-in token, made by `mail-login.ps1`.
    pub token_env: Option<String>,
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
    /// flow "laserpower": Inbox mails FROM one of these ("@laserpowerinfra.com" = our own people) that went to a
    /// `sent_to` address are sent to the API too, as the Sent ones: a colleague's forward to the entry mailbox that
    /// reached this mailbox (Puja, 24-Dec-26: Siemens' RFQ forwarded by delhi.marketing2@ never came, it was not in her Sent).
    #[serde(default)]
    pub relay_inbox_from: Vec<String>,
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
        if mb.password_env.is_empty() == mb.token_env.is_none() {
            return Err(format!("{}: needs password_env (an app password) or token_env (a Google sign-in), one of the two", mb.address).into());
        }
        // shortcut: the mails the engine sends (party.rs, SMTP) log in with the app password only; teach `send` XOAUTH2
        // when a sales mailbox must work without 2-Step Verification
        if mb.flow == Flow::Gmail && mb.token_env.is_some() {
            return Err(format!("{}: token_env is only for a mailbox with flow = \"laserpower\"; a sales mailbox sends its mails with password_env", mb.address).into());
        }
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
                // The start date is asked for on purpose: these folders can hold years of mail.
                // One mailbox may only send its sent mails, another may only save its Inbox categories.
                if mb.sent_to.is_empty() && mb.categories.is_empty() {
                    return Err(format!("{}: flow \"laserpower\" needs a sent_to list or categories", mb.address).into());
                }
                for c in &mb.categories {
                    // A word without a letter or digit would fit every subject.
                    let no_words = c.words.is_empty() || c.words.iter().any(|w| !w.chars().any(char::is_alphanumeric));
                    if let Some(w) = &c.whatsapp {
                        // The notification service drops a message with another sender or receiver form, without a word to us.
                        let digits = |s: &str| !s.is_empty() && s.chars().all(|ch| ch.is_ascii_digit());
                        let to_ok = w.to.strip_suffix("@g.us").map_or(digits(&w.to) && (8..=15).contains(&w.to.len()), digits);
                        if !["puja", "reminder_engine"].contains(&w.sender.as_str()) || !to_ok {
                            return Err(format!(
                                "{}: category {:?}: whatsapp needs sender \"puja\" or \"reminder_engine\", and `to` as a group id (1203...@g.us) or a phone number in digits",
                                mb.address, c.name
                            )
                            .into());
                        }
                        if cfg.whatsapp.is_none() {
                            return Err(format!("{}: category {:?} has a whatsapp part, but there is no [whatsapp] block with the queue", mb.address, c.name).into());
                        }
                    }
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
    if cfg.smartsheet.as_ref().is_some_and(|s| s.write && s.item_sheet.is_none()) {
        return Err("[smartsheet] write = true needs item_sheet, the id of the item list sheet".into());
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
        // Two Laser Power mailboxes: one sends its sent mails, the other only saves its Inbox categories.
        assert_eq!(super::mailboxes(&cfg, super::Flow::Laserpower).map(|mb| mb.sent_to.len()).collect::<Vec<_>>(), [2, 0]);
        let text = std::fs::read_to_string("config.example.toml").unwrap();
        let refused = |changed: String| super::from_text(&changed).err().map(|e| e.to_string()).unwrap_or_default();
        assert!(!refused(text.replace("\"laserpower\"", "\"sales\"")).is_empty());
        // A Laser Power mailbox without its list, and a sales mailbox with such a list, are refused. `since` is optional.
        assert!(cfg.mailbox[1].since.is_none() && cfg.mailbox[2].since.is_none());
        assert!(refused(text.replace("    { name = \"tender_clarification\", words = [\"Clarification\", \"Required document\"] },", "")).contains("a sent_to list or categories"));
        assert!(refused(text.replace("flow          = \"laserpower\"", "senders = [\"a@b.com\"]")).contains("are only for"));
        // A Laser Power mailbox may log in with a Google sign-in in place of the app password. A sales mailbox may not
        // (it also sends mail), and a mailbox needs one of the two, not both and not none.
        let signed_in = super::from_text(&text.replace("password_env  = \"MAILBOX_B_PASSWORD\"", "token_env = \"MAILBOX_B_TOKEN\"")).unwrap();
        assert_eq!((signed_in.mailbox[1].token_env.as_deref(), signed_in.mailbox[1].password_env.as_str()), (Some("MAILBOX_B_TOKEN"), ""));
        assert!(refused(text.replace("password_env  = \"MAILBOX_A_PASSWORD\"", "token_env = \"MAILBOX_A_TOKEN\"")).contains("token_env is only for"));
        assert!(refused(text.replace("password_env  = \"MAILBOX_B_PASSWORD\"", "")).contains("one of the two"));
        assert!(refused(text.replace("password_env  = \"MAILBOX_C_PASSWORD\"", "password_env  = \"MAILBOX_C_PASSWORD\"\ntoken_env = \"T\"")).contains("one of the two"));
        // Each mailbox has its own Inbox categories. One named like the sent mails, or with a word that fits everything, is refused.
        let names = |mailbox: usize| cfg.mailbox[mailbox].categories.iter().map(|c| c.name.clone()).collect::<Vec<_>>();
        assert_eq!((names(1), names(2)), (vec!["reverse_auction".to_string()], vec!["tender_clarification".to_string()]));
        assert!(refused(text.replace("\"reverse_auction\"", "\"send_armouring\"")).contains("needs a name"));
        assert!(refused(text.replace("\"Required document\"", "\"-\"")).contains("needs a name"));
        // The senders a category leaves out; an empty one would leave out every mail.
        assert_eq!(cfg.mailbox[1].categories[0].not_from, ["superprocure"]);
        assert!(refused(text.replace("\"superprocure\"", "\" \"")).contains("empty not_from"));
        // The WhatsApp message of a category: who sends it and where it goes. Only the first mailbox's category has one.
        let whatsapp = cfg.mailbox[1].categories[0].whatsapp.as_ref().unwrap();
        assert_eq!((whatsapp.sender.as_str(), whatsapp.to.as_str()), ("puja", "120363000000000000@g.us"));
        assert!(cfg.mailbox[2].categories[0].whatsapp.is_none());
        assert_eq!(cfg.whatsapp.as_ref().unwrap().queue_url_env, "AMQP_URL");
        // A sender or receiver the notification service would drop, and a category without the queue block, are refused.
        assert!(refused(text.replace("sender = \"puja\"", "sender = \"boss\"")).contains("whatsapp needs sender"));
        assert!(refused(text.replace("120363000000000000@g.us", "the tender group")).contains("whatsapp needs sender"));
        assert!(refused(text.replace("[whatsapp]", "# [whatsapp]").replace("queue_url_env", "# queue_url_env")).contains("no [whatsapp] block"));
        // The POST API is switched off in the example; its block must load once the marks are taken away, and needs a web address.
        assert!(cfg.laserpower.is_none());
        let on = text.replace("# [laserpower]", "[laserpower]").replace("# post_url", "post_url").replace("# api_key_env    = \"LASERPOWER", "api_key_env    = \"LASERPOWER");
        assert_eq!(super::from_text(&on).unwrap().laserpower.unwrap().api_key_env, "LASERPOWER_POST_KEY");
        assert!(refused(on.replace("\"https://", "\"ftp://")).contains("post_url must start with"));
        assert_eq!(cfg.smartsheet.unwrap().types["laser_tender"], "Laser Tender");
        // Writing is off in the example; switched on it needs the item list sheet.
        let write = text.replace("# write      = true", "write      = true");
        assert!(refused(write.clone()).contains("needs item_sheet"));
        let on = super::from_text(&write.replace("# item_sheet = ", "item_sheet = ")).unwrap().smartsheet.unwrap();
        assert_eq!((on.write, on.item_sheet), (true, Some(1234567890123457)));
        // Drive is off in the example; its block loads once the marks are taken away.
        assert!(cfg.drive.is_none());
        let drive = super::from_text(&text.replace("# [drive]\n# folder", "[drive]\nfolder")).unwrap().drive.unwrap();
        assert_eq!(drive.folder, "1AbCdEfGhIjKlMnOpQrStUvWxYz012345");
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
