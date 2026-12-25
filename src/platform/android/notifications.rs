use anyhow::Result;
use tokio::sync::mpsc;

#[derive(Clone, Debug)]
pub(crate) struct ToastAction;

#[derive(Clone, Debug)]
pub(crate) struct Toast;

pub(crate) fn set_activation_sink(_sender: Option<mpsc::Sender<ToastAction>>) {}
pub(crate) fn receive_activation(_uri: &str) -> bool {
    false
}

pub(crate) struct Native;
impl Native {
    pub fn new() -> Result<Self> {
        Ok(Self)
    }
    pub fn synchronize(&mut self, _items: &[Toast]) -> Result<()> {
        Ok(())
    }
    pub fn clear(&mut self) -> Result<()> {
        Ok(())
    }
}
