use anyhow::Result;

pub(crate) struct Request;

impl Request {
    pub(crate) fn capture() -> Result<Self> {
        super::agent::wake_screen().ok();
        Ok(Self)
    }
    pub(crate) fn viewing() -> Result<Self> {
        Ok(Self)
    }
}
