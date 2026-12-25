//! Registration/auth format boundary: discard prior records, never migrate them.
use super::{SecretEntry, credential_store_lock, identity_account_name, session_account_name};
use crate::account::edition::Edition;
use anyhow::{Context, Result};
use super::secret::Error;
use std::sync::{LazyLock, Mutex};

const SERVICE: &str = super::SERVICE;
const CURRENT: &[u8] = b"2";
static CHECKED: LazyLock<Mutex<[[bool; 2]; 2]>> = LazyLock::new(|| Mutex::new([[false; 2]; 2]));

pub(super) fn account_name(edition: Edition) -> &'static str {
    match edition {
        Edition::Domestic => "registration-generation",
        Edition::International => "intl-registration-generation",
    }
}

fn lock_name(edition: Edition) -> &'static str {
    match edition {
        Edition::Domestic => "registration-generation.lock",
        Edition::International => "intl-registration-generation.lock",
    }
}

fn is_current(value: Result<Vec<u8>, Error>) -> Result<bool> {
    match value {
        Ok(bytes) if bytes == CURRENT => Ok(true),
        Err(Error::NoEntry) => Ok(false),
        Ok(_) => anyhow::bail!("本机鉴权存储格式与此版本不符，未覆盖记录"),
        Err(error) => Err(error).context("无法读取本机鉴权存储版本"),
    }
}
fn deleted(value: Result<(), Error>) -> Result<()> {
    match value {
        Ok(()) | Err(Error::NoEntry) => Ok(()),
        Err(error) => Err(error).context("无法清除旧鉴权记录"),
    }
}

pub(super) fn ensure(edition: Edition) -> Result<()> {
    use crate::platform::host_service::vault;
    let managed = vault::applies()?;
    let mut checked = CHECKED.lock().unwrap_or_else(|e| e.into_inner());
    if checked[edition.index()][usize::from(managed)] {
        return Ok(());
    }
    let _guard = credential_store_lock(lock_name(edition))?;
    let account = account_name(edition);
    let identity_account = identity_account_name(edition);
    let session_account = session_account_name(edition);
    let marker = SecretEntry::new(SERVICE, account)?;
    if !is_current(marker.get_secret())? {
        for name in [identity_account, session_account] {
            deleted(SecretEntry::new(SERVICE, name)?.delete_credential())?;
        }
        marker.set_secret(CURRENT)?;
        tracing::info!(?edition, "local registration and authentication reset for real-device registration");
    }
    // 仅 Windows：桌面与服务共用系统凭证保管库，Linux 服务从不触碰用户钥匙环。
    #[cfg(windows)]
    if managed && vault::sid(std::process::id())? != "S-1-5-18" {
        // SYSTEM cannot clean the enrolled user's Credential Manager. The
        // user's GUI discards those inactive portable copies once as well.
        let local = keyring::Entry::new(SERVICE, account)?;
        if !is_current(local.get_secret())? {
            for name in [identity_account, session_account] {
                deleted(keyring::Entry::new(SERVICE, name)?.delete_credential())?;
            }
            local.set_secret(CURRENT)?;
        }
    }
    checked[edition.index()][usize::from(managed)] = true;
    Ok(())
}
