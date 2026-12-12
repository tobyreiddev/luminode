//! OS-keychain storage for integration secrets — the secrets policy from
//! the architecture plan: tokens never land in SQLite or JSON. Known names:
//!
//!   slack_token       xoxp user token (users.profile:read, users:read)
//!   calendar_ics_url  secret iCal address (Google/Outlook "publish" URL)
//!
//! Set from the UI's Integrations panel via the `set_secret` command.

use keyring_core::{Entry, Error};
use std::sync::{Arc, LazyLock};
use tokio::sync::watch;

#[cfg(target_os = "macos")]
use apple_native_keyring_store::keychain::Store;
#[cfg(all(unix, not(target_os = "macos")))]
use dbus_secret_service_keyring_store::Store;

// Use the native backend directly. Preserve the existing service and
// account names so previously stored passwords remain available.
fn entry(name: &str) -> keyring_core::Result<Entry> {
    let store: Arc<keyring_core::CredentialStore> = Store::new()?;
    Entry::new_in_store(&store, SERVICE, name)
}

// Only the watch version matters. Keep credentials out of both channels.
pub static SLACK_CHANGED: LazyLock<watch::Sender<()>> = LazyLock::new(|| watch::channel(()).0);
pub static CALENDAR_CHANGED: LazyLock<watch::Sender<()>> = LazyLock::new(|| watch::channel(()).0);

const SERVICE: &str = "com.luminode.app";
const ALLOWED_NAMES: &[&str] = &["slack_token", "calendar_ics_url"];

fn allowed(name: &str) -> bool {
    ALLOWED_NAMES.contains(&name)
}

pub fn get(name: &str) -> Result<Option<String>, String> {
    if !allowed(name) {
        return Err("unknown secret name".into());
    }
    match entry(name).and_then(|entry| entry.get_password()) {
        Ok(password) => Ok((!password.is_empty()).then_some(password)),
        Err(Error::NoEntry) => Ok(None),
        Err(_) => Err("Unable to read the system keychain".into()),
    }
}

fn validate(name: &str, value: &str) -> Result<(), String> {
    if !allowed(name) {
        return Err("unknown secret name".into());
    }
    if value.len() > 8192 || value.chars().any(char::is_control) {
        return Err("Invalid integration secret".into());
    }
    if name == "calendar_ics_url" && !value.is_empty() {
        let url = reqwest::Url::parse(value).map_err(|_| "Enter a valid HTTPS calendar URL")?;
        if url.scheme() != "https" || !url.username().is_empty() || url.password().is_some() {
            return Err("Use an HTTPS calendar URL without embedded login credentials".into());
        }
    }
    Ok(())
}

/// Empty value deletes the entry.
pub fn set(name: &str, value: &str) -> Result<(), String> {
    validate(name, value)?;
    let entry = entry(name).map_err(|_| "Unable to access the system keychain")?;
    if value.is_empty() {
        match entry.delete_credential() {
            Ok(()) | Err(Error::NoEntry) => Ok(()),
            Err(_) => Err("Unable to remove the integration from the keychain".into()),
        }
    } else {
        entry
            .set_password(value)
            .map_err(|_| "Unable to save the integration to the keychain".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn validates_before_touching_the_keychain() {
        assert!(validate("unknown", "").is_err());
        assert!(validate("calendar_ics_url", "http://calendar.test/feed").is_err());
        assert!(validate("calendar_ics_url", "https://user:pass@calendar.test/feed").is_err());
        assert!(validate("calendar_ics_url", "https://calendar.test/feed").is_ok());
        assert!(validate("calendar_ics_url", "").is_ok());
        assert!(validate("slack_token", "token\n").is_err());
    }
}
