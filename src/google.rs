//! Google sign-in (OAuth): the one-hour access token of a refresh token kept in `.env`. Drive logs in with it, and so
//! does a mailbox with `token_env`. The client is GOOGLE_CLIENT_ID / GOOGLE_CLIENT_SECRET for all of them.
//! `mail-login.ps1` makes a mailbox's refresh token.

use crate::gmail::analyse::{http_agent, secret};
use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

/// `.env` line of the refresh token -> its access token and when to get the next one.
static TOKENS: LazyLock<Mutex<HashMap<String, (String, Instant)>>> = LazyLock::new(Default::default);

/// A fresh access token for the refresh token in the `.env` line `refresh_env`, kept until 5 minutes before it ends.
pub fn access_token(refresh_env: &str) -> Result<String> {
    let mut tokens = TOKENS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((token, until)) = tokens.get(refresh_env)
        && Instant::now() < *until
    {
        return Ok(token.clone());
    }
    let (id, key, refresh) = (secret("GOOGLE_CLIENT_ID")?, secret("GOOGLE_CLIENT_SECRET")?, secret(refresh_env)?);
    let form = [("client_id", id.as_str()), ("client_secret", key.as_str()), ("refresh_token", refresh.as_str()), ("grant_type", "refresh_token")];
    let mut response = http_agent().post("https://oauth2.googleapis.com/token").send_form(form).map_err(|e| format!("Google could not be reached: {e}"))?;
    let (status, body) = (response.status().as_u16(), response.body_mut().read_to_string().unwrap_or_default());
    let got: serde_json::Value = serde_json::from_str(&body).unwrap_or_default();
    let Some(token) = got["access_token"].as_str() else {
        return Err(refused(refresh_env, status, &body).into());
    };
    let seconds = got["expires_in"].as_u64().unwrap_or(3600).saturating_sub(300);
    tokens.insert(refresh_env.into(), (token.into(), Instant::now() + Duration::from_secs(seconds)));
    Ok(token.into())
}

/// Why Google gave no access token. "invalid_grant" is a refresh token Google cancelled: the account's password was
/// changed, the access was removed in the account, or it was not used for six months. Only a new sign-in helps.
fn refused(refresh_env: &str, status: u16, body: &str) -> String {
    if body.contains("invalid_grant") {
        return format!("Google login ({refresh_env}): the sign-in is no longer valid. Sign in again (a mailbox: mail-login.ps1) and put the new token in .env");
    }
    format!("Google login ({refresh_env}): answered {status}: {}", body.chars().take(300).collect::<String>())
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_cancelled_sign_in_says_what_to_do() {
        let cancelled = super::refused("PUJA_TOKEN", 400, r#"{"error": "invalid_grant", "error_description": "Token has been expired or revoked."}"#);
        assert!(cancelled.contains("PUJA_TOKEN") && cancelled.contains("Sign in again"));
        let other = super::refused("PUJA_TOKEN", 401, r#"{"error": "invalid_client"}"#);
        assert!(other.contains("answered 401") && other.contains("invalid_client"));
    }
}
