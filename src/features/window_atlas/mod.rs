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

/// 弹出菜单/浮层透明阴影外边距裁剪与圆角检测结果（单位：像素）。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct PopupTrim {
    pub left: u32,
    pub top: u32,
    pub right: u32,
    pub bottom: u32,
    pub corner_radius: u16,
}

impl PopupTrim {
    pub(crate) fn has_trim(&self) -> bool {
        self.left > 0 || self.top > 0 || self.right > 0 || self.bottom > 0
    }
}

/// 从 BGRA 缓冲区检测弹出菜单四周透明/纯黑阴影留边与圆角半径。
/// Win11 现代右键菜单通过 `PrintWindow` 抓出时外圈阴影可能是低 Alpha 或全黑 `(0,0,0)`，
/// 需收缩菜单矩形避免出现厚黑边，并记录圆角半径供主控端平滑遮罩。
pub(crate) fn detect_popup_trim(
    pixels: &[u8],
    stride_px: usize,
    crop_x: usize,
    crop_y: usize,
    crop_w: usize,
    crop_h: usize,
) -> Option<PopupTrim> {
    if crop_w < 24 || crop_h < 24 || stride_px < crop_x.saturating_add(crop_w) {
        return None;
    }
    let min_bytes = (crop_y + crop_h - 1)
        .checked_mul(stride_px)?
        .checked_add(crop_x + crop_w)?
        .checked_mul(4)?;
    if pixels.len() < min_bytes {
        return None;
    }

    let pixel_at = |lx: usize, ly: usize| -> [u8; 4] {
        let off = ((crop_y + ly) * stride_px + (crop_x + lx)) * 4;
        [pixels[off], pixels[off + 1], pixels[off + 2], pixels[off + 3]]
    };

    let mut has_opaque_alpha = false;
    let mut has_low_border_alpha = false;
    let mut has_visible_rgb = false;

    for ly in 0..crop_h {
        let on_y_border = ly == 0 || ly + 1 == crop_h;
        for lx in 0..crop_w {
            let [b, g, r, a] = pixel_at(lx, ly);
            if a >= 180 {
                has_opaque_alpha = true;
            }
            if (on_y_border || lx == 0 || lx + 1 == crop_w) && a < 120 {
                has_low_border_alpha = true;
            }
            if r.max(g).max(b) >= 24 {
                has_visible_rgb = true;
            }
        }
    }

    // 尚未完成首帧绘制的纯黑空窗不能误判裁剪，等待后续帧稳定再探测。
    if !has_visible_rgb && !has_opaque_alpha {
        return None;
    }

    let use_alpha = has_opaque_alpha && has_low_border_alpha;
    let is_margin = |px: [u8; 4]| -> bool {
        if use_alpha {
            px[3] < 140
        } else {
            px[0] <= 12 && px[1] <= 12 && px[2] <= 12
        }
    };

    let mut left = 0usize;
    while left < crop_w && (0..crop_h).all(|ly| is_margin(pixel_at(left, ly))) {
        left += 1;
    }
    let mut right = crop_w.saturating_sub(1);
    while right > left && (0..crop_h).all(|ly| is_margin(pixel_at(right, ly))) {
        right -= 1;
    }
    let mut top = 0usize;
    while top < crop_h && (left..=right).all(|lx| is_margin(pixel_at(lx, top))) {
        top += 1;
    }
    let mut bottom = crop_h.saturating_sub(1);
    while bottom > top && (left..=right).all(|lx| is_margin(pixel_at(lx, bottom))) {
        bottom -= 1;
    }

    let mut right_trim = crop_w.saturating_sub(1).saturating_sub(right);
    let mut bottom_trim = crop_h.saturating_sub(1).saturating_sub(bottom);
    let trimmed_w = right.saturating_sub(left) + 1;
    let trimmed_h = bottom.saturating_sub(top) + 1;

    if trimmed_w < 24
        || trimmed_h < 24
        || left * 100 >= crop_w * 45
        || right_trim * 100 >= crop_w * 45
        || top * 100 >= crop_h * 45
        || bottom_trim * 100 >= crop_h * 45
    {
        left = 0;
        top = 0;
        right = crop_w - 1;
        bottom = crop_h - 1;
        right_trim = 0;
        bottom_trim = 0;
    }

    let eff_w = right.saturating_sub(left) + 1;
    let eff_h = bottom.saturating_sub(top) + 1;
    let max_scan = 32usize.min(eff_w / 3).min(eff_h / 3);

    let count_run = |x0: usize, y0: usize, dx: isize, dy: isize| -> usize {
        let mut n = 0usize;
        while n < max_scan {
            let lx = (x0 as isize + dx * (n as isize)) as usize;
            let ly = (y0 as isize + dy * (n as isize)) as usize;
            if is_margin(pixel_at(lx, ly)) {
                n += 1;
            } else {
                break;
            }
        }
        n
    };

    let runs = [
        count_run(left, top, 1, 0),
        count_run(left, top, 0, 1),
        count_run(right, top, -1, 0),
        count_run(right, top, 0, 1),
        count_run(left, bottom, 1, 0),
        count_run(left, bottom, 0, -1),
        count_run(right, bottom, -1, 0),
        count_run(right, bottom, 0, -1),
    ];
    let min_run = *runs.iter().min().unwrap_or(&0);
    let max_run = *runs.iter().max().unwrap_or(&0);
    let corner_radius = if min_run >= 3 && max_run <= min_run * 2 + 4 {
        // 圆角矩形贴边像素缺失长度 e 与真实半径 r 满足 e ≈ r - sqrt(r)，反解 r 以匹配主控端 SDF 半径。
        let e = ((min_run + max_run) as f64) * 0.5;
        let est_r = e + 0.5 + 0.5 * (1.0 + 4.0 * (e + 0.5)).sqrt();
        (est_r.round() as u16).clamp(4, 24)
    } else {
        0
    };

    Some(PopupTrim {
        left: left as u32,
        top: top as u32,
        right: right_trim as u32,
        bottom: bottom_trim as u32,
        corner_radius,
    })
}

/// Host 侧连接控制面与 `AtlasCapturer` 之间的共享桥接。
pub(crate) struct AtlasBridge {
    pub selected_windows: Mutex<Vec<u64>>,
    pub wake: AtomicBool,
    pub layout_tx: watch::Sender<Option<AtlasLayout>>,
    pub track_index: std::sync::atomic::AtomicI32,
    pub observed_min_sizes: Mutex<HashMap<u64, (u32, u32)>>,
    pub window_activity: Mutex<HashMap<u64, Instant>>,
    pub popup_insets: Mutex<HashMap<u64, (i32, i32, i32, i32)>>,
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
            popup_insets: Mutex::new(HashMap::new()),
        })
    }

    pub(crate) fn set_popup_inset(&self, window_id: u64, inset: (i32, i32, i32, i32)) {
        let mut map = self.popup_insets.lock().unwrap_or_else(|e| e.into_inner());
        if inset == (0, 0, 0, 0) {
            map.remove(&window_id);
        } else {
            map.insert(window_id, inset);
        }
    }

    pub(crate) fn popup_inset(&self, window_id: u64) -> Option<(i32, i32, i32, i32)> {
        self.popup_insets
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&window_id)
            .copied()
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
        self.popup_insets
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

#[cfg(test)]
mod tests {
    use super::*;

    fn make_bgra_canvas(w: usize, h: usize, fill: [u8; 4]) -> Vec<u8> {
        let mut buf = Vec::with_capacity(w * h * 4);
        for _ in 0..(w * h) {
            buf.extend_from_slice(&fill);
        }
        buf
    }

    fn set_bgra(buf: &mut [u8], stride: usize, x: usize, y: usize, px: [u8; 4]) {
        let off = (y * stride + x) * 4;
        buf[off..off + 4].copy_from_slice(&px);
    }

    fn paint_rounded_menu(
        buf: &mut [u8],
        stride: usize,
        left: usize,
        top: usize,
        right: usize,
        bottom: usize,
        radius: isize,
        body: [u8; 4],
    ) {
        let w = right - left + 1;
        let h = bottom - top + 1;
        for ly in 0..h {
            for lx in 0..w {
                let cx = if (lx as isize) < radius {
                    radius - 1 - lx as isize
                } else if lx + (radius as usize) >= w {
                    lx as isize - (w as isize - radius)
                } else {
                    -1
                };
                let cy = if (ly as isize) < radius {
                    radius - 1 - ly as isize
                } else if ly + (radius as usize) >= h {
                    ly as isize - (h as isize - radius)
                } else {
                    -1
                };
                let outside = cx >= 0 && cy >= 0 && cx * cx + cy * cy > radius * radius;
                if !outside {
                    set_bgra(buf, stride, left + lx, top + ly, body);
                }
            }
        }
    }

    #[test]
    fn detect_popup_trim_handles_alpha_shadow_and_rounded_corners() {
        let (w, h) = (160, 200);
        // Win11 阴影区包含低 alpha 半透明黑像素。
        let mut buf = make_bgra_canvas(w, h, [0, 0, 0, 24]);
        paint_rounded_menu(&mut buf, w, 16, 12, 139, 179, 8, [245, 245, 245, 255]);
        let trim = detect_popup_trim(&buf, w, 0, 0, w, h).unwrap();
        assert_eq!((trim.left, trim.top, trim.right, trim.bottom), (16, 12, 20, 20));
        assert!((7..=9).contains(&trim.corner_radius), "got {:?}", trim);
    }

    #[test]
    fn detect_popup_trim_handles_opaque_black_margin_light_and_dark() {
        let (w, h) = (140, 180);
        for body in [[248, 248, 248, 255], [44, 44, 44, 0]] {
            let mut buf = make_bgra_canvas(w, h, [0, 0, 0, body[3]]);
            paint_rounded_menu(&mut buf, w, 12, 10, 121, 161, 8, body);
            let trim = detect_popup_trim(&buf, w, 0, 0, w, h).unwrap();
            assert_eq!((trim.left, trim.top, trim.right, trim.bottom), (12, 10, 18, 18));
            assert!((7..=9).contains(&trim.corner_radius), "got {:?}", trim);
        }
    }

    #[test]
    fn detect_popup_trim_keeps_classic_square_menu_zero_radius() {
        let (w, h) = (120, 160);
        let buf = make_bgra_canvas(w, h, [240, 240, 240, 255]);
        let trim = detect_popup_trim(&buf, w, 0, 0, w, h).unwrap();
        assert_eq!(trim, PopupTrim::default());
    }

    #[test]
    fn detect_popup_trim_skips_unpainted_all_black_popup() {
        let (w, h) = (120, 160);
        let buf = make_bgra_canvas(w, h, [0, 0, 0, 0]);
        assert_eq!(detect_popup_trim(&buf, w, 0, 0, w, h), None);
    }
}
