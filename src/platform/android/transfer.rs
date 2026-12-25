use super::capture::{Device, Frame};
use anyhow::{Result, bail};

pub(crate) struct Delivery {
    pub frame: Frame,
}

pub(crate) enum Transfer {}

impl Transfer {
    pub fn new(_source: &Device, _destination: &Device, _frame: &Frame) -> Result<Self> {
        bail!("Android 采集路径无需跨设备纹理拷贝")
    }
    pub fn matches(&self, _source: &Device, _destination: &Device, _frame: &Frame) -> bool {
        false
    }
    pub fn copy(&mut self, _frame: &Frame, _active: impl Fn() -> bool) -> Result<Option<Delivery>> {
        Ok(None)
    }
}
