//! Tunnel secrets in the OS keychain: Windows Credential Manager, macOS Keychain, or the
//! Secret Service on Linux. The database stores only `key_ref`, the entry's name.

use anyhow::{Context, Result};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize};

use super::SecretKey;

const SERVICE: &str = "Uni Downloader";

/// What one keychain entry holds.
#[derive(Clone, PartialEq)]
pub struct StoredSecret {
    pub key: SecretKey,
    /// Lets the app manage its WARP device later (for example to delete it).
    pub warp_token: Option<String>,
}

impl std::fmt::Debug for StoredSecret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("StoredSecret(..)")
    }
}

#[derive(Serialize, Deserialize)]
struct Blob {
    private_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    preshared_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    warp_token: Option<String>,
}

fn key32(text: &str) -> Result<[u8; 32]> {
    STANDARD
        .decode(text)
        .ok()
        .and_then(|v| v.try_into().ok())
        .context("damaged key in the keychain")
}

fn entry(service: &str, key_ref: &str) -> Result<keyring::Entry> {
    keyring::Entry::new(service, key_ref).context("The system keychain is not available.")
}

pub fn store(key_ref: &str, secret: &StoredSecret) -> Result<()> {
    store_in(SERVICE, key_ref, secret)
}

/// The secret saved under `key_ref`, or `None` if there is none.
pub fn load(key_ref: &str) -> Result<Option<StoredSecret>> {
    load_from(SERVICE, key_ref)
}

pub fn delete(key_ref: &str) -> Result<()> {
    delete_from(SERVICE, key_ref)
}

fn store_in(service: &str, key_ref: &str, secret: &StoredSecret) -> Result<()> {
    let blob = Blob {
        private_key: STANDARD.encode(secret.key.private),
        preshared_key: secret.key.preshared.map(|k| STANDARD.encode(k)),
        warp_token: secret.warp_token.clone(),
    };
    entry(service, key_ref)?
        .set_password(&serde_json::to_string(&blob)?)
        .context("Could not save the VPN key in the system keychain.")
}

fn load_from(service: &str, key_ref: &str) -> Result<Option<StoredSecret>> {
    let text = match entry(service, key_ref)?.get_password() {
        Ok(t) => t,
        Err(keyring::Error::NoEntry) => return Ok(None),
        Err(e) => return Err(e).context("Could not read the VPN key from the system keychain."),
    };
    let blob: Blob = serde_json::from_str(&text).context("damaged keychain entry")?;
    Ok(Some(StoredSecret {
        key: SecretKey {
            private: key32(&blob.private_key)?,
            preshared: blob.preshared_key.as_deref().map(key32).transpose()?,
        },
        warp_token: blob.warp_token,
    }))
}

fn delete_from(service: &str, key_ref: &str) -> Result<()> {
    match entry(service, key_ref)?.delete_credential() {
        Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
        Err(e) => Err(e).context("Could not delete the VPN key from the system keychain."),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keychain_round_trip() {
        if keyring::Entry::store_status().is_err() {
            eprintln!("no keychain on this machine; skipped");
            return;
        }
        let service = "Uni Downloader test";
        let key_ref = format!("test-{}", uuid::Uuid::new_v4());
        let secret = StoredSecret {
            key: SecretKey {
                private: [7; 32],
                preshared: Some([9; 32]),
            },
            warp_token: Some("token".into()),
        };
        assert_eq!(load_from(service, &key_ref).unwrap(), None);
        store_in(service, &key_ref, &secret).unwrap();
        assert_eq!(load_from(service, &key_ref).unwrap(), Some(secret));
        delete_from(service, &key_ref).unwrap();
        assert_eq!(load_from(service, &key_ref).unwrap(), None);
        delete_from(service, &key_ref).unwrap(); // deleting twice is fine
    }
}
