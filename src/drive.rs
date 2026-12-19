//! Google Drive (`[drive]` block): every file of a saved mail goes into one folder of Puja's Drive, and the database
//! keeps only its link. A sales mail's PDF print goes there too. The login is Puja's own (GOOGLE_* in .env, scope
//! drive.file: the engine sees only the folders and files it made itself). The folder is shared as "anyone with the
//! link can view", and what is put inside it is shared the same way.

use crate::fetch::{Attachment, Parsed};
use crate::gmail::analyse::{carried, http_agent, secret};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
type Sent = std::result::Result<ureq::http::Response<ureq::Body>, ureq::Error>;

const FILES: &str = "https://www.googleapis.com/drive/v3/files";
const UPLOAD: &str = "https://www.googleapis.com/upload/drive/v3/files";
const FOLDER_TYPE: &str = "application/vnd.google-apps.folder";
pub const FOLDER_NAME: &str = "Email engine";

struct Drive {
    agent: ureq::Agent,
    folder: String,
    token: Option<(String, Instant)>,
    /// Mailbox -> its subfolder, found once per run.
    subfolders: HashMap<String, String>,
}

static DRIVE: OnceLock<Mutex<Drive>> = OnceLock::new();

fn read(sent: Sent) -> Result<(u16, String)> {
    let mut response = sent.map_err(|e| format!("Google could not be reached: {e}"))?;
    Ok((response.status().as_u16(), response.body_mut().read_to_string().unwrap_or_default()))
}

fn ok(what: &str, (status, body): (u16, String)) -> Result<Value> {
    if !(200..300).contains(&status) {
        return Err(format!("Drive, {what}: answered {status}: {}", body.chars().take(300).collect::<String>()).into());
    }
    Ok(serde_json::from_str(&body)?)
}

fn create_folder(agent: &ureq::Agent, token: &str, name: &str, parent: Option<&str>) -> Result<String> {
    let mut meta = json!({"name": name, "mimeType": FOLDER_TYPE});
    if let Some(parent) = parent {
        meta["parents"] = json!([parent]);
    }
    let made = ok("make a folder", read(agent.post(format!("{FILES}?fields=id")).header("Authorization", format!("Bearer {token}")).send_json(meta))?)?;
    Ok(made["id"].as_str().ok_or("Drive: the new folder has no id")?.to_string())
}

impl Drive {
    fn new(folder: &str) -> Drive {
        Drive { agent: http_agent(), folder: folder.into(), token: None, subfolders: HashMap::new() }
    }

    /// A fresh access token from the refresh token, kept until 5 minutes before it ends.
    fn token(&mut self) -> Result<String> {
        if let Some((token, until)) = &self.token
            && Instant::now() < *until
        {
            return Ok(token.clone());
        }
        let (id, key, refresh) = (secret("GOOGLE_CLIENT_ID")?, secret("GOOGLE_CLIENT_SECRET")?, secret("GOOGLE_REFRESH_TOKEN")?);
        let form = [("client_id", id.as_str()), ("client_secret", key.as_str()), ("refresh_token", refresh.as_str()), ("grant_type", "refresh_token")];
        let got = ok("log in (GOOGLE_REFRESH_TOKEN)", read(self.agent.post("https://oauth2.googleapis.com/token").send_form(form))?)?;
        let token = got["access_token"].as_str().ok_or("Google login: no access_token in the answer")?.to_string();
        let seconds = got["expires_in"].as_u64().unwrap_or(3600).saturating_sub(300);
        self.token = Some((token.clone(), Instant::now() + Duration::from_secs(seconds)));
        Ok(token)
    }

    /// The mailbox's folder inside the main folder, made the first time it is needed.
    fn subfolder(&mut self, mailbox: &str) -> Result<String> {
        if let Some(id) = self.subfolders.get(mailbox) {
            return Ok(id.clone());
        }
        let token = self.token()?;
        let q = format!("name = '{}' and '{}' in parents and mimeType = '{FOLDER_TYPE}' and trashed = false", mailbox.replace('\'', "\\'"), self.folder);
        let found = self.agent.get(FILES).header("Authorization", format!("Bearer {token}")).query("q", &q).query("fields", "files(id)").call();
        let found = ok("find the mailbox folder", read(found)?)?;
        let id = match found["files"][0]["id"].as_str() {
            Some(id) => id.to_string(),
            None => create_folder(&self.agent, &token, mailbox, Some(&self.folder))?,
        };
        self.subfolders.insert(mailbox.into(), id.clone());
        Ok(id)
    }
}

/// `--drive-setup`: makes the folder in Puja's My Drive, shared as "anyone with the link can view", and returns its id.
pub fn setup() -> Result<String> {
    let mut drive = Drive::new("");
    let token = drive.token()?;
    let id = create_folder(&drive.agent, &token, FOLDER_NAME, None)?;
    let share = drive.agent.post(format!("{FILES}/{id}/permissions")).header("Authorization", format!("Bearer {token}"));
    ok("share the folder", read(share.send_json(json!({"role": "reader", "type": "anyone"})))?)?;
    Ok(id)
}

/// Switches the upload on. Logs in and looks at the folder once, so a wrong setting stops the engine at the start.
pub fn start(folder: &str) -> Result<()> {
    let mut drive = Drive::new(folder);
    let token = drive.token()?;
    let seen = drive.agent.get(format!("{FILES}/{folder}")).header("Authorization", format!("Bearer {token}")).query("fields", "trashed").call();
    if ok("look at the [drive] folder", read(seen)?)?["trashed"].as_bool() == Some(true) {
        return Err("Drive: the [drive] folder is in the trash".into());
    }
    DRIVE.set(Mutex::new(drive)).map_err(|_| "Drive was started twice")?;
    Ok(())
}

/// The mail's PDF print, for a sales mail (no category) while Drive is on. It is saved like an attachment.
pub fn print(mailbox: &str, mail: &Parsed, category: Option<&str>) -> Option<Attachment> {
    (DRIVE.get().is_some() && category.is_none()).then(|| Attachment {
        filename: Some(crate::gmail::sheet::print_name(mail.subject.as_deref().unwrap_or(""))),
        content_type: Some("application/pdf".into()),
        is_inline: false,
        data: crate::gmail::print::pdf(mailbox, mail),
    })
}

/// What the database keeps of one file.
#[derive(Debug, Default, PartialEq)]
pub struct Kept {
    /// The file itself: only while Drive is off, or for a file Drive refused, so nothing is lost.
    pub data: Option<Vec<u8>>,
    pub drive_file_id: Option<String>,
    pub drive_link: Option<String>,
}

/// Puts one file of mail `email_id` on Drive. Drive off: the bytes stay in the database, as before.
/// A logo inside the body is neither uploaded nor kept. An error (login, network, Drive down) leaves the mail unsaved,
/// so the next cycle tries again.
pub fn keep(mailbox: &str, email_id: i64, file: &Attachment) -> Result<Kept> {
    let Some(drive) = DRIVE.get() else { return Ok(Kept { data: Some(file.data.clone()), ..Kept::default() }) };
    if !carried(file) {
        return Ok(Kept::default());
    }
    let mut drive = drive.lock().map_err(|_| "Drive: an earlier upload broke off")?;
    let parent = drive.subfolder(mailbox)?;
    let token = drive.token()?;
    let name = format!("{email_id} - {}", file.filename.as_deref().unwrap_or("file"));
    // A type the mail gave that a header cannot carry is sent as plain bytes.
    let kind = file.content_type.as_deref().filter(|kind| !kind.is_empty() && kind.bytes().all(|b| b.is_ascii_graphic())).unwrap_or("application/octet-stream");
    let refused = |what: &str, body: &str| {
        eprintln!("[{}] Drive refused {name} ({what}), the file is kept in the database: {}", crate::fetch::now(), body.chars().take(300).collect::<String>());
        Ok(Kept { data: Some(file.data.clone()), ..Kept::default() })
    };

    // A resumable upload: the name goes as JSON and the file as it is, so nothing inside the file can be taken for a name.
    let start = drive.agent.post(format!("{UPLOAD}?uploadType=resumable&fields=id,webViewLink")).header("Authorization", format!("Bearer {token}"));
    let mut response = start.header("X-Upload-Content-Type", kind).send_json(json!({"name": name, "parents": [parent]})).map_err(|e| format!("Google could not be reached: {e}"))?;
    let status = response.status().as_u16();
    let session = response.headers().get("location").and_then(|v| v.to_str().ok()).map(String::from);
    let body = response.body_mut().read_to_string().unwrap_or_default();
    if status == 400 {
        return refused("its name", &body);
    }
    let Some(session) = session.filter(|_| status == 200) else { return Err(format!("Drive, start an upload: answered {status}: {}", body.chars().take(300).collect::<String>()).into()) };
    let (status, body) = read(drive.agent.put(&session).header("Content-Type", kind).send(&file.data[..]))?;
    if status == 400 {
        return refused("its content", &body);
    }
    let got = ok("upload", (status, body))?;
    let text = |key: &str| got[key].as_str().map(String::from);
    Ok(Kept { data: None, drive_file_id: Some(text("id").ok_or("Drive: the upload has no id")?), drive_link: text("webViewLink") })
}

/// A file the engine put on Drive, for the GTP feed.
pub fn download(file_id: &str) -> Result<Vec<u8>> {
    let mut drive = DRIVE.get().ok_or("the file is on Drive but [drive] is not set in config.toml")?.lock().map_err(|_| "Drive: an earlier upload broke off")?;
    let token = drive.token()?;
    let sent = drive.agent.get(format!("{FILES}/{file_id}")).header("Authorization", format!("Bearer {token}")).query("alt", "media").call();
    let mut response = sent.map_err(|e| format!("Google could not be reached: {e}"))?;
    let status = response.status().as_u16();
    if status != 200 {
        return Err(format!("Drive, download: answered {status}: {}", response.body_mut().read_to_string().unwrap_or_default().chars().take(300).collect::<String>()).into());
    }
    Ok(response.body_mut().with_config().limit(u64::MAX).read_to_vec()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drive_off_keeps_the_bytes() {
        let file = Attachment { filename: Some("q.pdf".into()), content_type: Some("application/pdf".into()), is_inline: false, data: b"%PDF".to_vec() };
        assert_eq!(keep("m@us.com", 1, &file).unwrap(), Kept { data: Some(b"%PDF".to_vec()), ..Kept::default() });
        assert!(print("m@us.com", &crate::fetch::parse(b"From: a@b.in\r\nSubject: s\r\n\r\nhi\r\n").unwrap(), None).is_none());
    }

    #[test]
    #[ignore = "uploads to the real Drive: needs GOOGLE_* in the environment and DRIVE_TEST_FOLDER"]
    fn upload_one_file() {
        start(&std::env::var("DRIVE_TEST_FOLDER").unwrap()).unwrap();
        let file = Attachment { filename: Some("test – ₹.txt".into()), content_type: Some("text/plain".into()), is_inline: false, data: b"hello".to_vec() };
        let kept = keep("test@local", 0, &file).unwrap();
        assert!(kept.data.is_none() && kept.drive_file_id.is_some());
        assert!(kept.drive_link.unwrap().starts_with("https://drive.google.com/"));
        assert_eq!(download(kept.drive_file_id.as_deref().unwrap()).unwrap(), b"hello");
        let logo = Attachment { is_inline: true, content_type: Some("image/png".into()), ..file };
        assert_eq!(keep("test@local", 0, &logo).unwrap(), Kept::default());
    }
}
