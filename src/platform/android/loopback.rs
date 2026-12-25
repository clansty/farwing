//! Android 系统内录回环：接收 `capture-agent.dex` 的 48kHz 双声道 PCM，
//! 切分为 10ms（`BLOCK * 2` f32）块交给 `media::audio::sender` 由 `opusic-c` 统一编码 Opus。
use super::agent;
use crate::media::audio::sender::{BLOCK, RATE};
use anyhow::Result;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use std::time::Instant;

pub(crate) type Samples = Arc<dyn Fn([f32; BLOCK * 2], Instant) + Send + Sync>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Endpoint {
    pub id: String,
    pub name: String,
}

impl Endpoint {
    pub fn name(&self) -> String {
        self.name.clone()
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Change {
    pub refresh: bool,
    pub rebuild: bool,
}

pub(crate) struct Devices;

impl Devices {
    pub fn new() -> Result<Self> {
        Ok(Self)
    }
    pub fn changes(&self, _selected: Option<&str>) -> Change {
        Change::default()
    }
    pub fn endpoint(&self, _selected: Option<&str>) -> Result<Option<Endpoint>> {
        Ok(Some(Endpoint {
            id: "android-submix".into(),
            name: "Android 系统内录".into(),
        }))
    }
    pub fn list(&self) -> Result<Vec<Endpoint>> {
        Ok(vec![Endpoint {
            id: "android-submix".into(),
            name: "Android 系统内录".into(),
        }])
    }
}

pub(crate) struct Capture {
    producing: Arc<AtomicBool>,
}

pub(crate) fn open(_endpoint: &Endpoint, samples: Samples) -> Result<Capture> {
    let producing = Arc::new(AtomicBool::new(false));
    let flag = producing.clone();
    let pending = Arc::new(Mutex::new(Vec::<f32>::with_capacity(BLOCK * 4)));
    agent::set_audio_callback(Some(Arc::new(move |sr, ch, fmt, raw| {
        if sr != RATE || ch != 2 {
            return;
        }
        flag.store(true, Ordering::Release);
        let mut acc = pending.lock().unwrap_or_else(|e| e.into_inner());
        if fmt == 1 {
            // float32 LE
            for chunk in raw.chunks_exact(4) {
                acc.push(f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]));
            }
        } else if fmt == 2 {
            // pcm16 LE
            for chunk in raw.chunks_exact(2) {
                let s = i16::from_le_bytes([chunk[0], chunk[1]]);
                acc.push(f32::from(s) / 32768.0);
            }
        }
        while acc.len() >= BLOCK * 2 {
            let mut block = [0f32; BLOCK * 2];
            block.copy_from_slice(&acc[..BLOCK * 2]);
            acc.drain(..BLOCK * 2);
            samples(block, Instant::now());
        }
    })));
    agent::start_audio()?;
    Ok(Capture { producing })
}

impl Capture {
    pub fn producing(&self) -> bool {
        self.producing.load(Ordering::Acquire)
    }
    pub fn poll(&mut self) -> Result<()> {
        std::thread::sleep(std::time::Duration::from_millis(20));
        Ok(())
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        agent::set_audio_callback(None);
        let _ = agent::stop_audio();
    }
}
