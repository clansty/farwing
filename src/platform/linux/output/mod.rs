//! Linux 主控端外部画面共享输出：PipeWire 虚拟视频源（Video/Source）与 NDI 音视频发送端。

pub(crate) mod ndi;
pub(crate) mod pipeline;
pub(crate) mod pipewire;

use crate::media::audio::{AudioPlayback, tap::AudioTapReader};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct OutputConfig {
    pub pipewire_enabled: bool,
    pub pipewire_name: String,
    pub ndi_enabled: bool,
    pub ndi_name: String,
    pub ndi_audio: bool,
}

impl Default for OutputConfig {
    fn default() -> Self {
        Self {
            pipewire_enabled: false,
            pipewire_name: "OpenUUYC Camera".to_owned(),
            ndi_enabled: false,
            ndi_name: "OpenUUYC".to_owned(),
            ndi_audio: true,
        }
    }
}

impl OutputConfig {
    pub fn any_active(&self) -> bool {
        self.pipewire_enabled || self.ndi_enabled
    }
}

#[derive(Clone, Debug, Default)]
pub(crate) struct OutputStatusSnapshot {
    pub pipewire_active: bool,
    pub pipewire_error: Option<String>,
    pub ndi_active: bool,
    pub ndi_connections: i32,
    pub ndi_error: Option<String>,
}

struct OutputShared {
    any_active: AtomicBool,
    revision: AtomicU64,
    config: Mutex<OutputConfig>,
    status: Mutex<OutputStatusSnapshot>,
    audio: Mutex<Option<AudioPlayback>>,
    wake: Mutex<Option<std::thread::Thread>>,
}

#[derive(Clone)]
pub(crate) struct OutputController {
    shared: Arc<OutputShared>,
}

impl OutputController {
    pub fn new(default_name: String, audio: Option<AudioPlayback>) -> Self {
        let stripped = default_name
            .trim()
            .trim_start_matches(crate::VIEWER_TITLE_PREFIX)
            .trim();
        let clean = if stripped.is_empty() {
            "OpenUUYC".to_owned()
        } else {
            format!("OpenUUYC - {stripped}")
        };
        let config = OutputConfig {
            pipewire_name: clean.clone(),
            ndi_name: clean,
            ..OutputConfig::default()
        };
        Self {
            shared: Arc::new(OutputShared {
                any_active: AtomicBool::new(false),
                revision: AtomicU64::new(1),
                config: Mutex::new(config),
                status: Mutex::new(OutputStatusSnapshot::default()),
                audio: Mutex::new(audio),
                wake: Mutex::new(None),
            }),
        }
    }

    pub fn install_wake(&self, thread: std::thread::Thread) {
        *self
            .shared
            .wake
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(thread);
    }

    pub fn clear_wake(&self) {
        *self
            .shared
            .wake
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;
    }

    fn notify(&self) {
        if let Some(t) = self
            .shared
            .wake
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            t.unpark();
        }
    }

    pub fn revision(&self) -> u64 {
        self.shared.revision.load(Ordering::Acquire)
    }

    pub fn any_active(&self) -> bool {
        self.shared.any_active.load(Ordering::Acquire)
    }

    pub fn config(&self) -> OutputConfig {
        self.shared
            .config
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn update_config(&self, mutate: impl FnOnce(&mut OutputConfig)) {
        let mut cfg = self
            .shared
            .config
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        mutate(&mut cfg);
        let active = cfg.any_active();
        drop(cfg);
        self.shared.any_active.store(active, Ordering::Release);
        self.shared.revision.fetch_add(1, Ordering::AcqRel);
        self.notify();
    }

    pub fn status(&self) -> OutputStatusSnapshot {
        self.shared
            .status
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn set_status(&self, status: OutputStatusSnapshot) {
        *self
            .shared
            .status
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = status;
    }

    pub fn subscribe_audio(&self) -> Option<AudioTapReader> {
        self.shared
            .audio
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(AudioPlayback::subscribe_pcm_tap)
    }

    pub fn shutdown(&self) {
        self.update_config(|c| {
            c.pipewire_enabled = false;
            c.ndi_enabled = false;
        });
    }
}
