//! Android 文本剪贴板适配（对接 `capture-agent.dex` 的特权 ClipboardManager）。
//! 文件拖放/图片剪贴板在 Android 上暂不启用，保留最小桩类型供共享剪贴板协调器复用。
use super::protocol::{
    ClipboardFileDescriptor, ClipboardFormat, ClipboardFormatListRequestKind, ClipboardRequestKind,
};
use super::Inner;
use anyhow::{Result, bail};
use std::path::PathBuf;
use std::sync::{Arc, OnceLock, Weak};
use tokio::sync::mpsc;

pub(super) use super::formats::safe_name;

#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub(crate) struct FileSummary {
    pub name: String,
    pub size: u64,
    pub directory: bool,
}

pub(super) struct PreparedFiles {
    summary: FileSummary,
}
impl PreparedFiles {
    pub fn summary(&self) -> FileSummary {
        self.summary.clone()
    }
}

pub(super) struct RemoteOffer {
    pub session: Arc<Inner>,
    pub epoch: u64,
}

#[derive(Clone)]
pub(crate) struct FileOffer(pub(super) Arc<RemoteOffer>);

#[derive(Clone, Debug, Default)]
pub(crate) struct FileOfferStatus {
    pub ready: bool,
    pub failed: Option<String>,
}

impl FileOffer {
    pub fn prepare(&self) -> Result<FileSummary> {
        bail!("Android 暂不支持文件拖放")
    }
    pub fn manifest(&self) -> Result<Vec<ClipboardFileDescriptor>> {
        bail!("Android 暂不支持文件拖放")
    }
    pub fn valid(&self) -> bool {
        false
    }
    pub fn read(&self, _index: usize, _offset: u64, _length: usize) -> Result<Vec<u8>> {
        bail!("Android 暂不支持文件拖放")
    }
    pub fn object(&self) -> Result<crate::platform::drag_drop::Files> {
        bail!("Android 暂不支持文件拖放")
    }
    pub fn status(&self) -> FileOfferStatus {
        FileOfferStatus::default()
    }
    pub fn dragging(&self, _value: bool) {}
    pub fn cancel(&self) {}
}

pub(super) enum Command {
    Activate(Weak<Inner>),
    DropFiles(
        Arc<super::drag::Submission>,
        PreparedFiles,
        ClipboardFormatListRequestKind,
    ),
    Remove(u64),
    Offer(
        Weak<Inner>,
        u64,
        Vec<ClipboardFormat>,
        Option<ClipboardFormatListRequestKind>,
    ),
    Request(Weak<Inner>, u64, i64, ClipboardRequestKind),
    Text(Weak<Inner>, u64, i64, String),
    PublishFiles(
        Weak<Inner>,
        u64,
        PreparedFiles,
        tokio::sync::oneshot::Sender<Result<(), String>>,
    ),
}

pub(super) fn start() -> Result<()> {
    Ok(())
}
pub(super) fn shutdown() {}
pub(super) fn pump() {}
pub(super) fn post(_cmd: Command) -> Result<()> {
    Ok(())
}

pub(super) fn prepare_files(
    _paths: Vec<PathBuf>,
    _valid: impl Fn() -> bool,
) -> Result<PreparedFiles> {
    bail!("Android 暂不支持剪贴板文件")
}

pub(crate) fn read_text() -> Result<Option<String>> {
    let text = crate::platform::android::agent::last_clipboard();
    if text.is_empty() {
        Ok(None)
    } else {
        Ok(Some(text))
    }
}

pub(crate) fn write_text(text: &str) -> Result<()> {
    crate::platform::android::agent::set_clipboard(text)
}

pub(crate) fn register_watcher(tx: mpsc::Sender<String>) {
    static SET: OnceLock<()> = OnceLock::new();
    let _ = SET.get_or_init(|| {
        crate::platform::android::agent::set_clipboard_callback(Some(Arc::new(move |text| {
            let _ = tx.try_send(text);
        })));
    });
}
