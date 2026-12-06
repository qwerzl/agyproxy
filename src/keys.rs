use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, RwLock};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::error::ApiError;
use crate::server::constant_time_eq;
use crate::translate::unix_timestamp;

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
pub struct KeyInfo {
    pub id: String,
    pub name: String,
    pub prefix: String,
    pub created_at: u64,
    pub revoked_at: Option<u64>,
}

#[derive(Clone, Deserialize, Serialize)]
struct StoredKey {
    #[serde(flatten)]
    info: KeyInfo,
    digest: String,
}

pub struct KeyStore {
    path: Option<PathBuf>,
    entries: RwLock<Vec<StoredKey>>,
    writes: Mutex<()>,
    pub csrf_token: String,
}

impl KeyStore {
    pub fn load(path: Option<PathBuf>) -> Result<Arc<Self>, String> {
        let entries = match &path {
            Some(path) => match fs::read(path) {
                Ok(data) => serde_json::from_slice::<Vec<StoredKey>>(&data).map_err(|error| {
                    format!("Invalid API key store {}: {error}", path.display())
                })?,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => vec![],
                Err(error) => return Err(format!("Cannot read API key store: {error}")),
            },
            None => vec![],
        };
        Ok(Arc::new(Self {
            path,
            entries: RwLock::new(entries),
            writes: Mutex::new(()),
            csrf_token: random_hex().map_err(|error| error.message)?,
        }))
    }

    pub fn enabled(&self) -> bool {
        self.path.is_some()
    }

    pub fn list(&self) -> Vec<KeyInfo> {
        self.entries
            .read()
            .unwrap()
            .iter()
            .map(|entry| entry.info.clone())
            .collect()
    }

    pub fn accepts(&self, token: &str) -> bool {
        let digest = hash(token);
        self.entries.read().unwrap().iter().any(|entry| {
            entry.info.revoked_at.is_none()
                && constant_time_eq(entry.digest.as_bytes(), digest.as_bytes())
        })
    }

    pub async fn create(self: &Arc<Self>, name: &str) -> Result<String, ApiError> {
        let name = name.trim().to_string();
        if name.is_empty() || name.chars().count() > 80 || name.chars().any(char::is_control) {
            return Err(ApiError::bad_request(
                "Key name must contain 1–80 characters without control characters.",
            ));
        }
        self.update(move |entries| {
            let token = format!("sk-agy-{}", random_hex()?);
            let digest = hash(&token);
            entries.push(StoredKey {
                info: KeyInfo {
                    id: digest[..32].to_string(),
                    name,
                    prefix: token[..15].to_string(),
                    created_at: unix_timestamp(),
                    revoked_at: None,
                },
                digest,
            });
            Ok(token)
        })
        .await
    }

    pub async fn revoke(self: &Arc<Self>, id: String) -> Result<(), ApiError> {
        self.update(move |entries| {
            let entry = entries
                .iter_mut()
                .find(|entry| entry.info.id == id)
                .ok_or_else(|| ApiError::bad_request("API key not found."))?;
            entry.info.revoked_at.get_or_insert_with(unix_timestamp);
            Ok(())
        })
        .await
    }

    async fn update<T: Send + 'static>(
        self: &Arc<Self>,
        edit: impl FnOnce(&mut Vec<StoredKey>) -> Result<T, ApiError> + Send + 'static,
    ) -> Result<T, ApiError> {
        if !self.enabled() {
            return Err(ApiError::bad_request(
                "API key management is not configured.",
            ));
        }
        let store = Arc::clone(self);
        // Finish disk and memory updates even if the browser disconnects.
        tokio::task::spawn_blocking(move || {
            let _guard = store.writes.lock().unwrap();
            let mut entries = store.entries.read().unwrap().clone();
            let result = edit(&mut entries)?;
            store.save(&entries)?;
            *store.entries.write().unwrap() = entries;
            Ok(result)
        })
        .await
        .map_err(|error| ApiError::internal(error.to_string()))?
    }

    fn save(&self, entries: &[StoredKey]) -> Result<(), ApiError> {
        let path = self.path.as_ref().unwrap();
        let temporary = path.with_file_name(format!(".agyproxy-keys-{}.tmp", random_hex()?));
        let result = (|| -> Result<(), Box<dyn std::error::Error>> {
            let mut options = OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            let mut file = options.open(&temporary)?;
            file.write_all(&serde_json::to_vec_pretty(entries)?)?;
            file.sync_all()?;
            fs::rename(&temporary, path)?;
            Ok(())
        })();
        if let Err(error) = result {
            let _ = fs::remove_file(&temporary);
            return Err(ApiError::internal(format!(
                "Could not save API key changes: {error}"
            )));
        }
        Ok(())
    }
}

fn hash(token: &str) -> String {
    hex(&Sha256::digest(token.as_bytes()))
}

fn random_hex() -> Result<String, ApiError> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes)
        .map_err(|error| ApiError::internal(format!("System randomness unavailable: {error}")))?;
    Ok(hex(&bytes))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[cfg(test)]
mod tests;
