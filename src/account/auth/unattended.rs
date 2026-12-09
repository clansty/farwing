//! The account copy the Linux login-screen service hosts with.
//!
//! Windows moves these records into one machine vault both the service and the
//! user's GUI read. On Linux the GUI keeps its own records in the user's
//! keyring, which stays locked until that user signs in, so the service keeps a
//! copy of its own: the owner's GUI sends it [`collect`] before it goes online
//! and when it stops, and the service [`store`]s it in its state directory. The
//! token is not rotated, so the two copies never invalidate each other.
use super::{
    KeyringIdentityStore, KeyringSessionStore, SERVICE, SecretEntry, SessionStore, generation,
    identity_account_name, session_account_name,
};
use crate::account::edition::{Edition, EditionSettings};
use crate::platform::host_service::vault;
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize, Default, Clone)]
pub(crate) struct EditionRecords {
    pub edition: Edition,
    pub identity: Option<(String, Vec<u8>)>,
    pub session: Option<(String, Vec<u8>)>,
    pub generation: Option<(String, Vec<u8>)>,
    pub settings: Option<(String, Vec<u8>)>,
}

/// Each record is `(vault key, bytes)`; the key is `vault::key(service, account)`.
#[derive(Serialize, Deserialize, Default, Clone)]
pub(crate) struct Records {
    #[serde(default)]
    pub identity: Option<(String, Vec<u8>)>,
    #[serde(default)]
    pub session: Option<(String, Vec<u8>)>,
    #[serde(default)]
    pub generation: Option<(String, Vec<u8>)>,
    /// This device's controlled-device settings; [`store`] narrows them to what
    /// the login screen offers.
    #[serde(default)]
    pub settings: Option<(String, Vec<u8>)>,
    /// 支持双版本同时在登录界面托管；旧版本客户端若只发顶层字段，会在解析时兼容视为国内版。
    #[serde(default)]
    pub entries: Vec<EditionRecords>,
}

impl Records {
    pub(crate) fn into_entries(self) -> Vec<EditionRecords> {
        if !self.entries.is_empty() {
            return self.entries;
        }
        if self.identity.is_some() || self.session.is_some() {
            return vec![EditionRecords {
                edition: Edition::Domestic,
                identity: self.identity,
                session: self.session,
                generation: self.generation,
                settings: self.settings,
            }];
        }
        Vec::new()
    }
}

fn entry(service: &str, account: &str) -> Result<Option<(String, Vec<u8>)>> {
    Ok(SecretEntry::new(service, account)?
        .portable()?
        .map(|bytes| (vault::key(service, account), bytes)))
}

/// This user's records, read from the keyring; `None` while nobody is signed in.
pub(crate) fn collect() -> Result<Option<Records>> {
    let editions = match EditionSettings::resolve_initial()? {
        Some(settings) => settings.enabled_editions(),
        None => vec![Edition::Domestic],
    };
    let mut entries = Vec::new();
    for edition in editions {
        let Some(session) = KeyringSessionStore::for_edition(edition)?.load()? else {
            continue;
        };
        let identity = KeyringIdentityStore::for_edition(edition)?
            .load_existing()?
            .context("尚未建立本机身份")?;
        let device = identity.client_identity()?.device_id;
        let scoped_account = edition.scoped_account_key(session.user_id());
        let (service, account) = crate::features::host::settings_entry(&scoped_account, &device)?;
        entries.push(EditionRecords {
            edition,
            identity: entry(SERVICE, identity_account_name(edition))?,
            session: entry(SERVICE, session_account_name(edition))?,
            generation: entry(SERVICE, generation::account_name(edition))?,
            settings: entry(&service, &account)?,
        });
    }
    if entries.is_empty() {
        return Ok(None);
    }
    Ok(Some(Records {
        entries,
        ..Default::default()
    }))
}

/// The keys the service last stored, so a replacement or [`store`]`(None)`
/// also removes a settings record left by a previous account.
const MANIFEST: &str = "records.json";

fn valid_key(key: &str) -> bool {
    key.strip_suffix(".secret").is_some_and(|hash| {
        hash.len() == 64
            && hash
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}

/// In the service: replace the stored copy, or clear it with `None`.
pub(crate) fn store(records: Option<Records>) -> Result<()> {
    ensure!(vault::applies()?, "只有登录界面被控服务能保存账号副本");
    let manifest = vault::root()?.join(MANIFEST);
    let previous: Vec<String> = match std::fs::read(&manifest) {
        Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_default(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(error) => return Err(error).context("无法读取账号副本清单"),
    };
    let mut written = Vec::new();
    if let Some(records) = records {
        let entries = records.into_entries();
        ensure!(!entries.is_empty(), "账号记录不完整");
        for item in entries {
            // Without a session and identity the service has nothing to host with.
            ensure!(
                item.identity.is_some() && item.session.is_some(),
                "账号记录不完整"
            );
            let settings = item
                .settings
                .map(|(key, bytes)| -> Result<_> {
                    Ok((key, crate::features::host::login_screen_settings(&bytes)?))
                })
                .transpose()?;
            for (key, bytes) in [item.identity, item.session, item.generation, settings]
                .into_iter()
                .flatten()
            {
                ensure!(valid_key(&key), "账号记录的键无效");
                vault::write(&key, Some(&bytes))?;
                written.push(key);
            }
        }
    }
    for key in previous {
        if valid_key(&key) && !written.contains(&key) {
            vault::write(&key, None)?;
        }
    }
    if written.is_empty() {
        match std::fs::remove_file(&manifest) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                return Err(error).context("无法删除账号副本清单");
            }
            _ => (),
        }
    } else {
        std::fs::write(&manifest, serde_json::to_vec(&written)?).context("无法写入账号副本清单")?;
    }
    Ok(())
}

/// In the service: whether at least one stored edition account can be hosted.
pub(crate) fn present() -> Result<bool> {
    Ok(!present_editions()?.is_empty())
}

/// In the service: which editions have both session and identity synced. Never
/// creates an identity: a service that made one up would register a second device.
pub(crate) fn present_editions() -> Result<Vec<Edition>> {
    ensure!(vault::applies()?, "只有登录界面被控服务能读取账号副本");
    let mut present = Vec::new();
    for edition in Edition::ALL {
        if KeyringSessionStore::for_edition(edition)?.load()?.is_some()
            && KeyringIdentityStore::for_edition(edition)?
                .load_existing()?
                .is_some()
        {
            present.push(edition);
        }
    }
    Ok(present)
}

#[cfg(test)]
mod tests {
    use super::{EditionRecords, Records, valid_key};
    use crate::account::edition::Edition;

    #[test]
    fn only_vault_keys_name_files() {
        assert!(valid_key(&crate::platform::host_service::vault::key(
            "com.openuuyc.session",
            "default-nrd-login"
        )));
        assert!(!valid_key("../../etc/passwd"));
        assert!(!valid_key(&format!("{}.secret", "A".repeat(64))));
        assert!(!valid_key(&format!("{}.secret/x", "a".repeat(64))));
        assert!(!valid_key("abc.secret"));
    }

    #[test]
    fn records_round_trip_and_legacy_upgrade() {
        let legacy_json = br#"{"identity":["a.secret",[1]],"session":["b.secret",[2]]}"#;
        let legacy: Records = serde_json::from_slice(legacy_json).expect("legacy parse");
        let entries = legacy.into_entries();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].edition, Edition::Domestic);

        let dual = Records {
            entries: vec![
                EditionRecords {
                    edition: Edition::Domestic,
                    identity: Some(("a.secret".into(), vec![1])),
                    session: Some(("b.secret".into(), vec![2])),
                    generation: None,
                    settings: None,
                },
                EditionRecords {
                    edition: Edition::International,
                    identity: Some(("c.secret".into(), vec![3])),
                    session: Some(("d.secret".into(), vec![4])),
                    generation: None,
                    settings: None,
                },
            ],
            ..Default::default()
        };
        let encoded = serde_json::to_vec(&dual).expect("serialize");
        let decoded: Records = serde_json::from_slice(&encoded).expect("deserialize");
        assert_eq!(decoded.into_entries().len(), 2);
    }
}
