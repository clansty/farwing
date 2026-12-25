use anyhow::Result;
use std::sync::Arc;
use std::time::Instant;
use tokio::sync::Notify;

pub(crate) mod audio_thread_unused {}

pub(crate) struct Timer {
    wake: Arc<Notify>,
    handle: Option<tokio::task::JoinHandle<()>>,
}

impl Timer {
    pub fn new(wake: Arc<Notify>) -> Result<Self> {
        Ok(Self { wake, handle: None })
    }
    pub fn arm(&mut self, deadline: Instant) -> Result<()> {
        self.disarm();
        let wake = self.wake.clone();
        let now = Instant::now();
        let wait = deadline.saturating_duration_since(now);
        self.handle = Some(tokio::spawn(async move {
            tokio::time::sleep(wait).await;
            wake.notify_one();
        }));
        Ok(())
    }
    pub fn disarm(&mut self) {
        if let Some(h) = self.handle.take() {
            h.abort();
        }
    }
}

impl Drop for Timer {
    fn drop(&mut self) {
        self.disarm();
    }
}
