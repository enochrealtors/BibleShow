use keyring::{Entry, Error as KeyringError};
use serde::Serialize;

const SERVICE: &str = "BibleShow";
const PROVIDERS: [&str; 2] = ["deepgram", "groq"];
const MAX_KEY_BYTES: usize = 4096;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SavedApiKeyStatus {
    provider: String,
    saved: bool,
}

fn entry(provider: &str) -> Result<Entry, String> {
    if !PROVIDERS.contains(&provider) {
        return Err("Choose a supported API provider.".into());
    }
    Entry::new(SERVICE, provider).map_err(storage_error)
}

fn storage_error(error: KeyringError) -> String {
    format!("Could not access the operating system's secure credential store: {error}")
}

pub(crate) fn load_api_key(provider: &str) -> Result<Option<String>, String> {
    match entry(provider)?.get_password() {
        Ok(key) => Ok(Some(key)),
        Err(KeyringError::NoEntry) => Ok(None),
        Err(error) => Err(storage_error(error)),
    }
}

#[tauri::command]
pub fn get_saved_api_key_status() -> Result<Vec<SavedApiKeyStatus>, String> {
    PROVIDERS
        .iter()
        .map(|provider| {
            Ok(SavedApiKeyStatus {
                provider: (*provider).to_string(),
                saved: load_api_key(provider)?.is_some(),
            })
        })
        .collect()
}

#[tauri::command]
pub fn save_api_key(provider: String, key: String) -> Result<(), String> {
    let key = key.trim();
    if key.is_empty() {
        return Err("Enter an API key before saving.".into());
    }
    if key.len() > MAX_KEY_BYTES {
        return Err("The API key is too long to save.".into());
    }
    entry(&provider)?.set_password(key).map_err(storage_error)
}

#[tauri::command]
pub fn delete_api_key(provider: String) -> Result<(), String> {
    match entry(&provider)?.delete_credential() {
        Ok(()) | Err(KeyringError::NoEntry) => Ok(()),
        Err(error) => Err(storage_error(error)),
    }
}
