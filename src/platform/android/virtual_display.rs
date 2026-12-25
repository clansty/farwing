use anyhow::{Result, bail};

pub(crate) fn ready() -> bool {
    false
}

pub(crate) struct Session;
impl Session {
    pub(crate) fn open() -> Result<Self> {
        bail!("Android 被控端不支持扩展虚拟屏")
    }
    pub(crate) fn create(&mut self, _width: u32, _height: u32, _hz: u32) -> Result<String> {
        bail!("Android 被控端不支持扩展虚拟屏")
    }
    pub(crate) fn remove(&mut self, _connector: &str) -> Result<()> {
        Ok(())
    }
    pub(crate) fn sync(&mut self) -> Result<Vec<String>> {
        Ok(Vec::new())
    }
    pub(crate) fn release_all(&mut self) {}
}

pub(crate) struct Availability {
    pub available: bool,
}
impl Availability {
    pub(crate) fn label(&self) -> &str {
        "不可用"
    }
    pub(crate) fn detail(&self) -> Option<&str> {
        Some("Android 仅镜像物理屏")
    }
}
pub(crate) fn availability() -> Availability {
    Availability { available: false }
}
