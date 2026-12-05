//! 单应用窗口 GPU 图集功能模块（主控全平台 + Windows 被控）。
pub(crate) mod client;
#[cfg(windows)]
pub(crate) mod host;
pub(crate) mod packer;
pub(crate) mod service;

use crate::protocol::window_atlas::AtlasLayout;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::Instant;
use tokio::sync::watch;

/// Host 侧连接控制面与 `AtlasCapturer` 之间的共享桥接。
pub(crate) struct AtlasBridge {
    pub selected_windows: Mutex<Vec<u64>>,
    pub wake: AtomicBool,
    pub layout_tx: watch::Sender<Option<AtlasLayout>>,
    pub track_index: std::sync::atomic::AtomicI32,
    pub observed_min_sizes: Mutex<HashMap<u64, (u32, u32)>>,
    pub window_activity: Mutex<HashMap<u64, Instant>>,
}

impl AtlasBridge {
    pub(crate) fn new() -> Arc<Self> {
        let (layout_tx, _) = watch::channel(None);
        Arc::new(Self {
            selected_windows: Mutex::new(Vec::new()),
            wake: AtomicBool::new(false),
            layout_tx,
            track_index: std::sync::atomic::AtomicI32::new(-1),
            observed_min_sizes: Mutex::new(HashMap::new()),
            window_activity: Mutex::new(HashMap::new()),
        })
    }

    pub(crate) fn mark_window_activity(&self, window_id: u64) {
        self.window_activity
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(window_id, Instant::now());
    }

    pub(crate) fn last_window_activity(&self, window_id: u64) -> Option<Instant> {
        self.window_activity
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&window_id)
            .copied()
    }

    pub(crate) fn record_min_size(&self, window_id: u64, min_w: u32, min_h: u32) {
        let mut map = self
            .observed_min_sizes
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let entry = map.entry(window_id).or_insert((0, 0));
        entry.0 = entry.0.max(min_w);
        entry.1 = entry.1.max(min_h);
    }

    pub(crate) fn observed_min_size(&self, window_id: u64) -> Option<(u32, u32)> {
        self.observed_min_sizes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&window_id)
            .copied()
    }

    pub(crate) fn retain_min_sizes(&self, active_ids: &std::collections::HashSet<u64>) {
        self.observed_min_sizes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|id, _| active_ids.contains(id));
        self.window_activity
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|id, _| active_ids.contains(id));
    }

    pub(crate) fn selected_snapshot(&self) -> Vec<u64> {
        self.selected_windows
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub(crate) fn set_selected(&self, windows: Vec<u64>) {
        *self
            .selected_windows
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = windows;
        self.wake.store(true, Ordering::Release);
    }

    pub(crate) fn request_wake(&self) {
        self.wake.store(true, Ordering::Release);
    }

    pub(crate) fn take_wake(&self) -> bool {
        self.wake.swap(false, Ordering::AcqRel)
    }

    pub(crate) fn publish_layout(&self, mut layout: AtlasLayout) {
        layout.track_index = self.track_index.load(Ordering::Acquire);
        self.layout_tx.send_replace(Some(layout));
    }
}

fn registry() -> &'static Mutex<HashMap<String, Weak<AtlasBridge>>> {
    static REGISTRY: OnceLock<Mutex<HashMap<String, Weak<AtlasBridge>>>> = OnceLock::new();
    REGISTRY.get_or_init(Default::default)
}

pub(crate) fn register_bridge(key: &str, bridge: &Arc<AtlasBridge>) {
    let mut map = registry().lock().unwrap_or_else(|e| e.into_inner());
    map.retain(|_, v| v.strong_count() > 0);
    map.insert(key.to_owned(), Arc::downgrade(bridge));
}

pub(crate) fn unregister_bridge(key: &str) {
    let mut map = registry().lock().unwrap_or_else(|e| e.into_inner());
    map.remove(key);
}

pub(crate) fn lookup_bridge(key: &str) -> Option<Arc<AtlasBridge>> {
    let map = registry().lock().unwrap_or_else(|e| e.into_inner());
    map.get(key).and_then(Weak::upgrade)
}
