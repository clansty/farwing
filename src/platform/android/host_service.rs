//! Android 模块凭据保管库（`<data_dir>/secrets/`，目录 0700，文件 0600 原子写入）。
use anyhow::{Context, Result, bail};
use std::path::PathBuf;

pub(crate) fn settings_saved() {}

pub(crate) fn maintaining() -> bool {
    false
}

pub(crate) mod vault {
    use super::*;

    pub(crate) fn applies() -> Result<bool> {
        Ok(true)
    }

    pub(crate) fn root() -> Result<PathBuf> {
        Ok(crate::platform::paths::require_local_app_data()?.join("openuuyc"))
    }

    pub(crate) fn owner() -> Result<Option<String>> {
        Ok(Some("root".into()))
    }

    #[allow(dead_code)]
    pub(crate) fn sid(_pid: u32) -> Result<String> {
        Ok("0".into())
    }

    pub(crate) fn key(service: &str, account: &str) -> String {
        use sha2::{Digest, Sha256};
        format!(
            "{:x}.secret",
            Sha256::digest(format!("{service}\0{account}"))
        )
    }

    fn path(key: &str) -> Result<PathBuf> {
        anyhow::ensure!(
            !key.is_empty()
                && key
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-' || b == b'_')
                && !key.starts_with('.'),
            "保管库记录名无效"
        );
        Ok(root()?.join("secrets").join(key))
    }

    pub(crate) fn read(key: &str) -> Result<Option<Vec<u8>>> {
        match std::fs::read(path(key)?) {
            Ok(bytes) => Ok(Some(bytes)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error).context("无法读取 Android 保管库记录"),
        }
    }

    pub(crate) fn write(key: &str, value: Option<&[u8]>) -> Result<()> {
        use std::io::Write as _;
        use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _};
        let path = path(key)?;
        let Some(value) = value else {
            return match std::fs::remove_file(&path) {
                Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                    Err(error).context("无法删除 Android 保管库记录")
                }
                _ => Ok(()),
            };
        };
        let directory = path.parent().context("保管库路径无效")?;
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(directory)
            .context("无法创建 Android 保管库目录")?;
        let temporary = directory.join(format!(".{key}.{}", std::process::id()));
        let result = (|| -> Result<()> {
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&temporary)?;
            file.write_all(value)?;
            file.sync_all()?;
            std::fs::rename(&temporary, &path)?;
            Ok(())
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(&temporary);
        }
        result.context("无法写入 Android 保管库记录")
    }
}

pub(crate) mod resident {
    use super::*;
    pub(crate) use crate::session::resident::{Reply, Request, Snapshot};

    pub(crate) fn is_owner() -> bool {
        true
    }
    pub(crate) fn become_owner() {}
    pub(crate) fn managed() -> bool {
        false
    }
    pub(crate) async fn request(_request: Request) -> Result<Reply> {
        bail!("Android 模块直跑主机，无独立 resident RPC")
    }
    pub(crate) fn call(_request: Request) -> Result<Reply> {
        bail!("Android 模块直跑主机，无独立 resident RPC")
    }
    pub(crate) async fn pause_for_exit() -> Result<()> {
        Ok(())
    }
}

pub(crate) mod startup {
    use anyhow::Result;
    use std::path::Path;

    pub(crate) fn set_image(_enabled: bool, _path: &Path) -> Result<()> {
        Ok(())
    }
    pub(crate) fn enabled() -> Result<bool> {
        Ok(true)
    }
}

pub(crate) mod activity {
    pub(crate) struct Work;
    impl Work {
        pub fn new() -> Self {
            Self
        }
    }
}

pub(crate) struct PresenceReservation {
    _file: std::fs::File,
}

pub(crate) fn reserve_presence(device: &str) -> Result<Option<PresenceReservation>> {
    use sha2::{Digest, Sha256};
    let dir = vault::root()?.join("locks");
    std::fs::create_dir_all(&dir)?;
    let name = format!("{:x}.presence", Sha256::digest(device.as_bytes()));
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(dir.join(name))?;
    match crate::platform::file_lock::try_lock_exclusive(&file) {
        Ok(()) => Ok(Some(PresenceReservation { _file: file })),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

pub(crate) fn reject_reparse(path: &std::path::Path) -> Result<()> {
    let meta = std::fs::symlink_metadata(path)?;
    anyhow::ensure!(!meta.file_type().is_symlink(), "拒绝符号链接");
    Ok(())
}
