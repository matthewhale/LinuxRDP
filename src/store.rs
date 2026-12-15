//! Saved connections and the pinned-bar preference.
//!
//! Passwords go in the login keyring. The json file keeps hosts and usernames only.
//! The first certificate a host presents is remembered; a later different certificate is refused.

use std::fs;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::display::DisplaySettings;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SavedConnection {
    /// Shown in lists and tabs; connection identity is still host + user + domain.
    #[serde(default)]
    pub name: String,
    pub host: String,
    pub user: String,
    #[serde(default)]
    pub domain: String,
    /// Use Microsoft Entra ID (RDS AAD) instead of password / CredSSP.
    #[serde(default)]
    pub entra: bool,
    #[serde(default)]
    pub display: DisplaySettings,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct File {
    #[serde(default)]
    pinned: bool,
    #[serde(default)]
    tabbed: bool,
    #[serde(default)]
    connections: Vec<SavedConnection>,
}

#[derive(Clone, Debug)]
pub struct Store {
    path: PathBuf,
    certs: PathBuf,
    file: File,
}

impl Store {
    pub fn load() -> Self {
        let root = data_dir();
        let path = root.join("connections.json");
        let certs = root.join("certs");
        let file = fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        Self { path, certs, file }
    }

    pub fn connections(&self) -> &[SavedConnection] {
        &self.file.connections
    }

    pub fn pinned(&self) -> bool {
        self.file.pinned
    }

    pub fn tabbed(&self) -> bool {
        self.file.tabbed
    }

    pub fn set_pinned(&mut self, pinned: bool) {
        self.file.pinned = pinned;
        self.write();
    }

    pub fn set_tabbed(&mut self, tabbed: bool) {
        self.file.tabbed = tabbed;
        self.write();
    }

    pub fn remember(&mut self, connection: SavedConnection) {
        self.file.connections.retain(|saved| !same_connection(saved, &connection));
        self.file.connections.insert(0, connection);
        self.file.connections.truncate(24);
        self.write();
    }

    /// Drop a saved server and its keyring password.
    pub fn forget(&mut self, connection: &SavedConnection) {
        self.file.connections.retain(|saved| !same_connection(saved, connection));
        self.write();
        let _ = self.clear_password(connection);
    }

    pub fn replace(
        &mut self,
        previous: Option<&SavedConnection>,
        connection: SavedConnection,
        password: Option<&str>,
        remember_password: bool,
        update_password: bool,
    ) -> Result<(), String> {
        if let Some(old) = previous.filter(|old| !same_connection(old, &connection)) {
            self.forget(old);
        }
        self.remember(connection.clone());
        if remember_password && update_password {
            if let Some(secret) = password.filter(|value| !value.is_empty()) {
                self.set_password(&connection, secret)?;
            } else {
                self.clear_password(&connection)?;
            }
        }
        Ok(())
    }

    pub fn password(&self, connection: &SavedConnection) -> Option<String> {
        let acct = account(connection);
        let entry = match keyring::Entry::new("linuxrdp", &acct) {
            Ok(entry) => entry,
            Err(error) => {
                tracing::warn!(%error, account = %acct, "keyring entry init failed");
                return None;
            }
        };
        match entry.get_password() {
            Ok(secret) => Some(secret),
            Err(keyring::Error::NoEntry) => None,
            Err(error) => {
                tracing::warn!(%error, account = %acct, "keyring read failed");
                None
            }
        }
    }

    pub fn set_password(&self, connection: &SavedConnection, password: &str) -> Result<(), String> {
        if password.is_empty() {
            return Ok(());
        }
        let acct = account(connection);
        let entry = keyring::Entry::new("linuxrdp", &acct).map_err(|error| error.to_string())?;
        entry.set_password(password).map_err(|error| {
            tracing::warn!(%error, account = %acct, "keyring write failed");
            error.to_string()
        })
    }

    pub fn clear_password(&self, connection: &SavedConnection) -> Result<(), String> {
        let entry = keyring::Entry::new("linuxrdp", &account(connection)).map_err(|error| error.to_string())?;
        match entry.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(error) => Err(error.to_string()),
        }
    }

    /// Accept the certificate when it matches the one we stored, or store it the first time.
    pub fn accept_certificate(&self, host: &str, der: &[u8]) -> bool {
        let fingerprint = fingerprint(der);
        let path = self.certs.join(file_name(host));
        match fs::read_to_string(&path) {
            Ok(saved) => {
                let saved = saved.trim();
                if saved == fingerprint {
                    true
                } else {
                    tracing::warn!(%host, saved = %saved, received = %fingerprint, "RDP server certificate changed");
                    false
                }
            }
            Err(_) => {
                let _ = fs::create_dir_all(&self.certs);
                fs::write(&path, fingerprint).is_ok()
            }
        }
    }

    /// Entra-joined Windows PCs rotate their short-lived `MS-Organization-P2P-Access` RDP
    /// certificates automatically. Keep TOFU pinning, and refresh the pin when the rotated cert
    /// still identifies the Entra P2P CA or this host.
    pub fn accept_entra_certificate(&self, host: &str, der: &[u8]) -> bool {
        let fingerprint = fingerprint(der);
        let path = self.certs.join(file_name(host));
        match fs::read_to_string(&path) {
            Ok(saved) => {
                let saved = saved.trim();
                if saved == fingerprint {
                    true
                } else if is_entra_host_cert(der, host) {
                    tracing::info!(
                        %host,
                        old = %saved,
                        new = %fingerprint,
                        "Entra RDP certificate rotated; updating stored pin"
                    );
                    let _ = fs::create_dir_all(&self.certs);
                    fs::write(&path, fingerprint).is_ok()
                } else {
                    tracing::warn!(
                        %host,
                        saved = %saved,
                        received = %fingerprint,
                        "Entra RDP certificate mismatch and unrecognized issuer/subject"
                    );
                    false
                }
            }
            Err(_) => {
                let _ = fs::create_dir_all(&self.certs);
                fs::write(&path, fingerprint).is_ok()
            }
        }
    }

    pub fn forget_certificate(&self, host: &str) {
        let _ = fs::remove_file(self.certs.join(file_name(host)));
    }

    pub fn has_certificate(&self, host: &str) -> bool {
        self.certs.join(file_name(host)).is_file()
    }

    fn write(&self) {
        if let Some(parent) = self.path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        if let Ok(json) = serde_json::to_vec_pretty(&self.file) {
            let _ = fs::write(&self.path, json);
        }
    }
}

pub fn same_connection(left: &SavedConnection, right: &SavedConnection) -> bool {
    left.host.eq_ignore_ascii_case(&right.host) && left.user == right.user && left.domain == right.domain
}

pub fn account(connection: &SavedConnection) -> String {
    if connection.domain.is_empty() {
        format!("{}@{}", connection.user, connection.host)
    } else {
        format!("{}\\{}@{}", connection.domain, connection.user, connection.host)
    }
}

fn fingerprint(der: &[u8]) -> String {
    Sha256::digest(der).iter().map(|byte| format!("{byte:02x}")).collect()
}

fn contains_ascii_case_insensitive(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty()
        && haystack
            .windows(needle.len())
            .any(|window| window.eq_ignore_ascii_case(needle))
}

fn is_entra_host_cert(der: &[u8], host: &str) -> bool {
    if contains_ascii_case_insensitive(der, b"MS-Organization-P2P-Access") {
        return true;
    }
    let bare_host = host.trim().split(':').next().unwrap_or("").trim();
    bare_host.len() >= 3 && contains_ascii_case_insensitive(der, bare_host.as_bytes())
}

fn file_name(host: &str) -> String {
    let mut name = String::new();
    for ch in host.chars() {
        if ch.is_ascii_alphanumeric() || ch == '.' || ch == '-' {
            name.push(ch);
        } else {
            name.push('_');
        }
    }
    if name.is_empty() {
        "host".to_owned()
    } else {
        name
    }
}

fn data_dir() -> PathBuf {
    if let Some(xdg) = std::env::var_os("XDG_DATA_HOME") {
        if !xdg.is_empty() {
            return PathBuf::from(xdg).join("linuxrdp");
        }
    }
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    home.join(".local").join("share").join("linuxrdp")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn account_includes_the_domain_when_there_is_one() {
        let plain = SavedConnection {
            name: String::new(),
            host: "pc".into(),
            user: "ada".into(),
            domain: String::new(),
            entra: false,
            display: DisplaySettings::default(),
        };
        assert_eq!(account(&plain), "ada@pc");
        let domain = SavedConnection {
            domain: "CORP".into(),
            ..plain
        };
        assert_eq!(account(&domain), "CORP\\ada@pc");
    }

    #[test]
    fn fingerprint_is_stable() {
        assert_eq!(fingerprint(b"cert"), fingerprint(b"cert"));
        assert_ne!(fingerprint(b"cert"), fingerprint(b"other"));
    }

    #[test]
    fn same_connection_matches_host_case_insensitively() {
        let a = SavedConnection {
            name: "Work".into(),
            host: "PC.LOCAL".into(),
            user: "matt".into(),
            domain: String::new(),
            entra: true,
            display: DisplaySettings::default(),
        };
        let b = SavedConnection {
            name: String::new(),
            host: "pc.local".into(),
            user: "matt".into(),
            domain: String::new(),
            entra: false,
            display: DisplaySettings::default(),
        };
        assert!(same_connection(&a, &b));
    }

    #[test]
    fn keyring_uses_persistent_store() {
        assert!(
            matches!(
                keyring::default::default_credential_builder().persistence(),
                keyring::credential::CredentialPersistence::UntilDelete
            ),
            "keyring must use persistent platform store, not in-memory mock"
        );
        let entry = keyring::Entry::new("linuxrdp", "__linuxrdp_selftest__").expect("entry");
        entry.set_password("selftest-value").expect("set_password");
        assert_eq!(entry.get_password().expect("get_password"), "selftest-value");
        entry.delete_credential().expect("delete_credential");
    }

    #[test]
    fn entra_certificate_rotation_updates_pin_for_p2p_or_host_cert() {
        let dir = std::env::temp_dir().join(format!("linuxrdp-cert-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let store = Store {
            path: dir.join("connections.json"),
            certs: dir.join("certs"),
            file: File::default(),
        };
        let initial = b"DER-1 CN=MS-Organization-P2P-Access [2026]";
        let rotated = b"DER-2 CN=MS-Organization-P2P-Access [2026]";
        let host_cert = b"DER-3 CN=WORK-PC-01";
        let rogue = b"DER-4 CN=evil.example.com";

        assert!(store.accept_entra_certificate("WORK-PC-01", initial));
        assert!(store.accept_entra_certificate("WORK-PC-01", initial));
        assert!(store.accept_entra_certificate("WORK-PC-01", rotated));
        assert!(store.accept_entra_certificate("WORK-PC-01", host_cert));
        assert!(!store.accept_entra_certificate("WORK-PC-01", rogue));
        assert!(!store.accept_certificate("WORK-PC-01", initial));

        let _ = fs::remove_dir_all(&dir);
    }
}
