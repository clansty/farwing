//! Windows D3D11 单应用窗口图集采集器（WGC 零拷贝 GPU 采集 + Shader 合成为主，GDI 仅作菜单与兼容兜底）。
use super::catalog;
use super::packer::{WindowCaptureSpec, pack_slots};
use super::wgc::{WgcContext, WgcFrameSignal, WgcPoll, WgcWindowSession};
use crate::features::window_atlas::{AtlasBridge, PopupTrim, detect_popup_trim, lookup_bridge};
use crate::media::capture::Screen;
use crate::platform::windows::capture::{Frame, create_device, encoding_adapters};
use crate::platform::windows::preprocess::{Converter, Request};
use crate::protocol::window_atlas::{AtlasLayout, AtlasSlot, WindowKind};
use anyhow::{Context, Result, ensure};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{HWND, LPARAM, RECT, WPARAM};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BitBlt, CAPTUREBLT, CreateCompatibleDC, CreateDIBSection,
    DIB_RGB_COLORS, DeleteDC, DeleteObject, GdiFlush, GetDC, HBITMAP, HDC, HGDIOBJ,
    MONITOR_DEFAULTTONEAREST, MonitorFromWindow, ReleaseDC, SRCCOPY, SelectObject,
};
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, GetDpiForWindow, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::WindowsAndMessaging::{
    GetWindowRect, IsWindow, SMTO_ABORTIFHUNG, SMTO_BLOCK, SendMessageTimeoutW, WM_NULL,
};
use windows::core::BOOL;

windows::core::link!("user32.dll" "system" fn PrintWindow(hwnd: HWND, hdcblt: HDC, nflags: u32) -> BOOL);
const PW_RENDERFULLCONTENT: u32 = 2;

struct GdiFallback {
    screen_dc: HDC,
    src_dc: HDC,
    src_bmp: HBITMAP,
    src_old: HGDIOBJ,
    src_bits: *mut core::ffi::c_void,
    src_w: i32,
    src_h: i32,
    dib_dc: HDC,
    dib_bmp: HBITMAP,
    dib_old: HGDIOBJ,
    dib_bits: *mut core::ffi::c_void,
    dib_w: i32,
    dib_h: i32,
    alive_cache: HashMap<u64, (Instant, bool)>,
}

impl GdiFallback {
    fn new() -> Result<Self> {
        unsafe {
            let screen_dc = GetDC(None);
            ensure!(!screen_dc.0.is_null(), "获取屏幕 DC 失败");
            let src_dc = CreateCompatibleDC(Some(screen_dc));
            let dib_dc = CreateCompatibleDC(Some(screen_dc));
            if src_dc.0.is_null() || dib_dc.0.is_null() {
                if !src_dc.0.is_null() {
                    let _ = DeleteDC(src_dc);
                }
                if !dib_dc.0.is_null() {
                    let _ = DeleteDC(dib_dc);
                }
                ReleaseDC(None, screen_dc);
                anyhow::bail!("创建兼容 DC 失败");
            }
            Ok(Self {
                screen_dc,
                src_dc,
                src_bmp: HBITMAP::default(),
                src_old: HGDIOBJ::default(),
                src_bits: std::ptr::null_mut(),
                src_w: 0,
                src_h: 0,
                dib_dc,
                dib_bmp: HBITMAP::default(),
                dib_old: HGDIOBJ::default(),
                dib_bits: std::ptr::null_mut(),
                dib_w: 0,
                dib_h: 0,
                alive_cache: HashMap::new(),
            })
        }
    }

    unsafe fn ensure_src(&mut self, w: i32, h: i32) -> Result<()> {
        unsafe {
            if self.src_w == w
                && self.src_h == h
                && !self.src_bmp.0.is_null()
                && !self.src_bits.is_null()
            {
                return Ok(());
            }
            if !self.src_old.0.is_null() {
                SelectObject(self.src_dc, self.src_old);
                self.src_old = HGDIOBJ::default();
            }
            if !self.src_bmp.0.is_null() {
                let _ = DeleteObject(self.src_bmp.into());
                self.src_bmp = HBITMAP::default();
                self.src_bits = std::ptr::null_mut();
            }
            let bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: w,
                    biHeight: -h, // top-down BGRA，方便直接读取 Alpha 与边缘阴影像素
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bits = std::ptr::null_mut();
            let bmp = CreateDIBSection(
                Some(self.src_dc),
                &bmi,
                DIB_RGB_COLORS,
                &mut bits,
                None,
                0,
            )?;
            ensure!(!bmp.0.is_null() && !bits.is_null(), "创建 PrintWindow 源 DIB 失败");
            self.src_old = SelectObject(self.src_dc, bmp.into());
            self.src_bmp = bmp;
            self.src_bits = bits;
            self.src_w = w;
            self.src_h = h;
            Ok(())
        }
    }

    unsafe fn ensure_dib(&mut self, w: i32, h: i32) -> Result<()> {
        unsafe {
            if self.dib_w == w && self.dib_h == h && !self.dib_bmp.0.is_null() {
                return Ok(());
            }
            if !self.dib_old.0.is_null() {
                SelectObject(self.dib_dc, self.dib_old);
                self.dib_old = HGDIOBJ::default();
            }
            if !self.dib_bmp.0.is_null() {
                let _ = DeleteObject(self.dib_bmp.into());
                self.dib_bmp = HBITMAP::default();
                self.dib_bits = std::ptr::null_mut();
            }
            let bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: w,
                    biHeight: -h, // top-down BGRA
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bits = std::ptr::null_mut();
            let bmp = CreateDIBSection(
                Some(self.dib_dc),
                &bmi,
                DIB_RGB_COLORS,
                &mut bits,
                None,
                0,
            )?;
            ensure!(!bmp.0.is_null() && !bits.is_null(), "创建 BGRA DIB 失败");
            self.dib_old = SelectObject(self.dib_dc, bmp.into());
            self.dib_bmp = bmp;
            self.dib_bits = bits;
            self.dib_w = w;
            self.dib_h = h;
            Ok(())
        }
    }

    fn is_window_responsive(&mut self, window_id: u64, hwnd: HWND) -> bool {
        let now = Instant::now();
        if let Some((checked_at, alive)) = self.alive_cache.get(&window_id).copied() {
            if now.duration_since(checked_at) < Duration::from_millis(500) {
                return alive;
            }
        }
        let mut probe: usize = 0;
        let alive = unsafe {
            SendMessageTimeoutW(
                hwnd,
                WM_NULL,
                WPARAM(0),
                LPARAM(0),
                SMTO_ABORTIFHUNG | SMTO_BLOCK,
                35,
                Some(&mut probe),
            )
            .0 != 0
        };
        self.alive_cache.insert(window_id, (now, alive));
        alive
    }

    fn render_to_src(
        &mut self,
        window_id: u64,
        hwnd: HWND,
    ) -> Option<(i32, i32, i32, i32, f64, bool)> {
        unsafe {
            let mut win_rect = RECT::default();
            if GetWindowRect(hwnd, &mut win_rect).is_err() {
                return None;
            }
            let win_w = win_rect.right - win_rect.left;
            let win_h = win_rect.bottom - win_rect.top;
            if win_w < 16 || win_h < 16 {
                return None;
            }
            let (vis_rect, _) = catalog::visible_window_bounds(hwnd)?;
            let mut crop_x = (vis_rect.left - win_rect.left).max(0);
            let mut crop_y = (vis_rect.top - win_rect.top).max(0);
            let mut crop_w = (win_w - crop_x).min(vis_rect.right - vis_rect.left);
            let mut crop_h = (win_h - crop_y).min(vis_rect.bottom - vis_rect.top);
            if crop_w < 16 || crop_h < 16 {
                crop_x = 0;
                crop_y = 0;
                crop_w = win_w;
                crop_h = win_h;
            }

            if self.ensure_src(win_w, win_h).is_err() {
                return None;
            }
            // 清零源 DIB 缓冲，防止透明阴影区域残留上一次抓取的数据。
            let total_bytes = (win_w as usize) * (win_h as usize) * 4;
            std::ptr::write_bytes(self.src_bits.cast::<u8>(), 0, total_bytes);

            let printed = if self.is_window_responsive(window_id, hwnd) {
                PrintWindow(hwnd, self.src_dc, PW_RENDERFULLCONTENT).as_bool()
            } else {
                false
            };

            let mut src_crop_x = crop_x;
            let mut src_crop_y = crop_y;
            let mut src_crop_w = crop_w;
            let mut src_crop_h = crop_h;
            let mut ratio = 1.0f64;

            if printed {
                // 处理 DPI 虚拟化旧窗口在 HiDPI 显示器上的实际渲染尺寸差异。
                let win_dpi = GetDpiForWindow(hwnd);
                let mon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
                let (mut mon_x, mut mon_y) = (96u32, 96u32);
                if !mon.0.is_null()
                    && GetDpiForMonitor(mon, MDT_EFFECTIVE_DPI, &mut mon_x, &mut mon_y).is_ok()
                    && win_dpi >= 72
                    && mon_x > win_dpi + 4
                {
                    ratio = f64::from(win_dpi) / f64::from(mon_x);
                    src_crop_x = ((f64::from(crop_x) * ratio + 0.5) as i32).max(0);
                    src_crop_y = ((f64::from(crop_y) * ratio + 0.5) as i32).max(0);
                    src_crop_w = ((f64::from(crop_w) * ratio + 0.5) as i32).max(16);
                    src_crop_h = ((f64::from(crop_h) * ratio + 0.5) as i32).max(16);
                }
            } else {
                let _ = BitBlt(
                    self.src_dc,
                    crop_x,
                    crop_y,
                    crop_w,
                    crop_h,
                    Some(self.screen_dc),
                    vis_rect.left,
                    vis_rect.top,
                    SRCCOPY | CAPTUREBLT,
                );
            }
            let _ = GdiFlush();

            Some((src_crop_x, src_crop_y, src_crop_w, src_crop_h, ratio, printed))
        }
    }

    fn detect_trim_from_src(
        &self,
        src_crop_x: i32,
        src_crop_y: i32,
        src_crop_w: i32,
        src_crop_h: i32,
        ratio: f64,
    ) -> Option<PopupTrim> {
        if self.src_bits.is_null()
            || self.src_w <= 0
            || self.src_h <= 0
            || src_crop_x < 0
            || src_crop_y < 0
            || src_crop_w <= 0
            || src_crop_h <= 0
            || src_crop_x + src_crop_w > self.src_w
            || src_crop_y + src_crop_h > self.src_h
        {
            return None;
        }
        let len = (self.src_w as usize) * (self.src_h as usize) * 4;
        let src_slice = unsafe { std::slice::from_raw_parts(self.src_bits.cast::<u8>(), len) };
        let mut trim = detect_popup_trim(
            src_slice,
            self.src_w as usize,
            src_crop_x as usize,
            src_crop_y as usize,
            src_crop_w as usize,
            src_crop_h as usize,
        )?;
        if (ratio - 1.0).abs() > 0.01 && ratio > 0.05 {
            trim.left = ((f64::from(trim.left) / ratio).round() as u32);
            trim.top = ((f64::from(trim.top) / ratio).round() as u32);
            trim.right = ((f64::from(trim.right) / ratio).round() as u32);
            trim.bottom = ((f64::from(trim.bottom) / ratio).round() as u32);
            if trim.corner_radius > 0 {
                trim.corner_radius =
                    ((f64::from(trim.corner_radius) / ratio).round() as u16).clamp(4, 24);
            }
        }
        Some(trim)
    }

    fn probe_popup_trim(&mut self, window_id: u64, hwnd: HWND) -> Option<((u32, u32), PopupTrim)> {
        let (sx, sy, sw, sh, ratio, printed) = self.render_to_src(window_id, hwnd)?;
        if !printed {
            return None;
        }
        let raw_size = (sw.max(2) as u32, sh.max(2) as u32);
        let trim = self.detect_trim_from_src(sx, sy, sw, sh, ratio)?;
        Some((raw_size, trim))
    }

    /// 以 1:1 原始像素抓取窗口裁剪区域到 BGRA DIB，由 GPU Shader 负责缩放到目标槽位，不再在 CPU 做 HALFTONE StretchBlt。
    fn capture_1to1(
        &mut self,
        window_id: u64,
        hwnd: HWND,
        is_popup: bool,
        cached_trim: Option<((u32, u32), PopupTrim)>,
    ) -> Option<(&[u8], u32, u32, u64, (u32, u32), Option<PopupTrim>)> {
        unsafe {
            let (mut src_crop_x, mut src_crop_y, mut src_crop_w, mut src_crop_h, ratio, printed) =
                self.render_to_src(window_id, hwnd)?;
            let raw_size = (src_crop_w.max(2) as u32, src_crop_h.max(2) as u32);
            let mut detected_trim = None;
            let active_trim = if is_popup && printed {
                if let Some((sz, t)) = cached_trim.filter(|(sz, _)| *sz == raw_size) {
                    Some(t)
                } else {
                    let probed = self.detect_trim_from_src(
                        src_crop_x, src_crop_y, src_crop_w, src_crop_h, ratio,
                    );
                    detected_trim = probed;
                    probed
                }
            } else {
                None
            };

            if let Some(trim) = active_trim
                && trim.has_trim()
            {
                let tl = ((f64::from(trim.left) * ratio).round() as i32).max(0);
                let tt = ((f64::from(trim.top) * ratio).round() as i32).max(0);
                let tr = ((f64::from(trim.right) * ratio).round() as i32).max(0);
                let tb = ((f64::from(trim.bottom) * ratio).round() as i32).max(0);
                if tl + tr <= (src_crop_w - 16).max(0) && tt + tb <= (src_crop_h - 16).max(0) {
                    src_crop_x += tl;
                    src_crop_y += tt;
                    src_crop_w -= tl + tr;
                    src_crop_h -= tt + tb;
                }
            }

            let out_w = src_crop_w.max(2);
            let out_h = src_crop_h.max(2);
            if self.ensure_dib(out_w, out_h).is_err() {
                return None;
            }
            let _ = BitBlt(
                self.dib_dc,
                0,
                0,
                out_w,
                out_h,
                Some(self.src_dc),
                src_crop_x,
                src_crop_y,
                SRCCOPY,
            );
            let _ = GdiFlush();

            let len = (out_w as usize) * (out_h as usize) * 4;
            let slice = std::slice::from_raw_parts(self.dib_bits.cast::<u8>(), len);
            let hash = fast_bgra_hash(slice, out_w as usize, out_h as usize);
            Some((
                slice,
                out_w as u32,
                out_h as u32,
                hash,
                raw_size,
                detected_trim,
            ))
        }
    }
}

impl Drop for GdiFallback {
    fn drop(&mut self) {
        unsafe {
            if !self.src_old.0.is_null() {
                SelectObject(self.src_dc, self.src_old);
            }
            if !self.src_bmp.0.is_null() {
                let _ = DeleteObject(self.src_bmp.into());
            }
            if !self.src_dc.0.is_null() {
                let _ = DeleteDC(self.src_dc);
            }
            if !self.dib_old.0.is_null() {
                SelectObject(self.dib_dc, self.dib_old);
            }
            if !self.dib_bmp.0.is_null() {
                let _ = DeleteObject(self.dib_bmp.into());
            }
            if !self.dib_dc.0.is_null() {
                let _ = DeleteDC(self.dib_dc);
            }
            if !self.screen_dc.0.is_null() {
                ReleaseDC(None, self.screen_dc);
            }
        }
    }
}

struct FallbackGpuSurface {
    tex: ID3D11Texture2D,
    srv: ID3D11ShaderResourceView,
    width: u32,
    height: u32,
    last_hash: Option<u64>,
}

impl FallbackGpuSurface {
    fn ensure_and_upload(
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        slot_ref: &mut Option<Self>,
        pixels: &[u8],
        w: u32,
        h: u32,
        hash: u64,
    ) -> Result<(bool, ID3D11ShaderResourceView)> {
        let need_recreate = slot_ref
            .as_ref()
            .is_none_or(|s| s.width != w || s.height != h);
        if need_recreate {
            unsafe {
                let mut tex = None;
                let mut srv = None;
                device.CreateTexture2D(
                    &D3D11_TEXTURE2D_DESC {
                        Width: w,
                        Height: h,
                        MipLevels: 1,
                        ArraySize: 1,
                        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                        SampleDesc: DXGI_SAMPLE_DESC {
                            Count: 1,
                            Quality: 0,
                        },
                        Usage: D3D11_USAGE_DEFAULT,
                        BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
                        ..Default::default()
                    },
                    None,
                    Some(&mut tex),
                )?;
                let tex = tex.context("创建兜底窗口纹理失败")?;
                device.CreateShaderResourceView(&tex, None, Some(&mut srv))?;
                let srv = srv.context("创建兜底窗口 SRV 失败")?;
                *slot_ref = Some(Self {
                    tex,
                    srv,
                    width: w,
                    height: h,
                    last_hash: None,
                });
            }
        }
        let surface = slot_ref.as_mut().context("兜底纹理缺失")?;
        let changed = surface.last_hash != Some(hash);
        if changed {
            surface.last_hash = Some(hash);
            let box_rect = D3D11_BOX {
                left: 0,
                top: 0,
                front: 0,
                right: w,
                bottom: h,
                back: 1,
            };
            unsafe {
                context.UpdateSubresource(
                    &surface.tex,
                    0,
                    Some(&box_rect),
                    pixels.as_ptr().cast(),
                    w * 4,
                    0,
                );
            }
        }
        Ok((changed, surface.srv.clone()))
    }
}

fn fast_bgra_hash(pixels: &[u8], w: usize, h: usize) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    let row_bytes = w * 4;
    let step_y = (h / 48).max(1);
    let step_x = (w / 48).max(1);
    let mut y = 0;
    while y < h {
        let row = &pixels[y * row_bytes..(y + 1) * row_bytes];
        let mut x = 0;
        while x < w {
            let off = x * 4;
            let px = u32::from_le_bytes([row[off], row[off + 1], row[off + 2], row[off + 3]]);
            hash ^= u64::from(px);
            hash = hash.wrapping_mul(0x0100_0000_01b3);
            x += step_x;
        }
        y += step_y;
    }
    hash ^ ((w as u64) << 32) ^ (h as u64)
}

fn crop_from_rects(vis_rect: RECT, win_rect: RECT) -> (u32, u32, u32, u32) {
    let win_w = (win_rect.right - win_rect.left).max(2);
    let win_h = (win_rect.bottom - win_rect.top).max(2);
    let crop_x = (vis_rect.left - win_rect.left).clamp(0, win_w - 2) as u32;
    let crop_y = (vis_rect.top - win_rect.top).clamp(0, win_h - 2) as u32;
    let crop_w = (vis_rect.right - vis_rect.left).clamp(2, win_w - crop_x as i32) as u32;
    let crop_h = (vis_rect.bottom - vis_rect.top).clamp(2, win_h - crop_y as i32) as u32;
    (crop_x, crop_y, crop_w, crop_h)
}

fn record_wgc_failure(fail_counts: &mut HashMap<u64, (Instant, u32)>, window_id: u64) -> u32 {
    let now = Instant::now();
    let entry = fail_counts.entry(window_id).or_insert((now, 0));
    if now.duration_since(entry.0) > Duration::from_secs(5) {
        *entry = (now, 1);
    } else {
        entry.1 = entry.1.saturating_add(1);
    }
    entry.1
}

pub(crate) struct AtlasCapturer {
    pub device: ID3D11Device,
    context: ID3D11DeviceContext,
    pub screen: Screen,
    pub generation: u64,
    bridge: Arc<AtlasBridge>,
    converter: Converter,
    atlas_texture: ID3D11Texture2D,
    atlas_rtv: ID3D11RenderTargetView,
    canvas_w: u32,
    canvas_h: u32,
    slots: Vec<AtlasSlot>,
    slot_crops: HashMap<u64, (u32, u32, u32, u32)>,
    last_scan: Instant,
    last_selected: Vec<u64>,
    seen_selected: HashSet<u64>,
    wgc_ctx: Option<WgcContext>,
    frame_signal: WgcFrameSignal,
    wgc_sessions: HashMap<u64, WgcWindowSession>,
    wgc_failed: HashSet<u64>,
    wgc_warned: HashSet<u64>,
    wgc_restarted_for_activity: HashMap<u64, Instant>,
    wgc_title_changed_at: HashMap<u64, Instant>,
    wgc_restarted_for_title: HashMap<u64, Instant>,
    wgc_last_restart: HashMap<u64, Instant>,
    wgc_fail_counts: HashMap<u64, (Instant, u32)>,
    gdi: GdiFallback,
    fallback_surfaces: HashMap<u64, Option<FallbackGpuSurface>>,
    popup_trims: HashMap<u64, ((u32, u32), PopupTrim)>,
}

// `GdiFallback` 中的 GDI 句柄、`WgcContext` 与 `ID3D11*` 仅由宿主采集工作线程独占访问。
unsafe impl Send for AtlasCapturer {}

impl AtlasCapturer {
    pub fn open(selected: &Screen) -> Result<Self> {
        let key = selected
            .identity
            .as_deref()
            .context("单应用窗口图集缺少会话标识")?;
        let bridge = lookup_bridge(key).context("单应用窗口图集会话已结束")?;
        let adapter_luid = if selected.adapter != 0 {
            selected.adapter
        } else {
            encoding_adapters()?
                .first()
                .map(|a| a.luid)
                .or_else(|| {
                    crate::platform::windows::capture::screens()
                        .ok()
                        .and_then(|s| s.first().map(|sc| sc.adapter))
                })
                .context("未找到可用图形适配器")?
        };
        let host_fps = crate::platform::windows::capture::screens()
            .ok()
            .into_iter()
            .flatten()
            .map(|s| s.fps)
            .max()
            .unwrap_or(60)
            .max(60);
        let (device, context) = create_device(adapter_luid)?;
        let converter = Converter::new(&device)?;
        let wgc_ctx = match WgcContext::new(&device, &context) {
            Ok(ctx) => Some(ctx),
            Err(error) => {
                tracing::warn!(%error, "WGC 初始化失败，应用窗口采集将回退 GDI 模式");
                None
            }
        };
        let (canvas_w, canvas_h) = (1920, 1080);
        let (atlas_texture, atlas_rtv) =
            create_atlas_texture(&device, &context, canvas_w, canvas_h)?;
        let mut screen = selected.clone();
        screen.adapter = adapter_luid;
        screen.width = canvas_w;
        screen.height = canvas_h;
        screen.fps = host_fps;

        Ok(Self {
            device,
            context,
            screen,
            generation: 0,
            bridge,
            converter,
            atlas_texture,
            atlas_rtv,
            canvas_w,
            canvas_h,
            slots: Vec::new(),
            slot_crops: HashMap::new(),
            last_scan: Instant::now() - Duration::from_secs(1),
            last_selected: Vec::new(),
            seen_selected: HashSet::new(),
            wgc_ctx,
            frame_signal: WgcFrameSignal::default(),
            wgc_sessions: HashMap::new(),
            wgc_failed: HashSet::new(),
            wgc_warned: HashSet::new(),
            wgc_restarted_for_activity: HashMap::new(),
            wgc_title_changed_at: HashMap::new(),
            wgc_restarted_for_title: HashMap::new(),
            wgc_last_restart: HashMap::new(),
            wgc_fail_counts: HashMap::new(),
            gdi: GdiFallback::new()?,
            fallback_surfaces: HashMap::new(),
            popup_trims: HashMap::new(),
        })
    }

    fn capture_pass(&mut self, need_reblit_all: bool) -> bool {
        let mut dirty = false;
        for slot in &self.slots {
            let hwnd = catalog::id_to_hwnd(slot.window_id);
            let use_wgc = slot.kind == WindowKind::Main
                && self.wgc_ctx.is_some()
                && !self.wgc_failed.contains(&slot.window_id);

            let mut handled_by_wgc = false;
            if use_wgc {
                if let Some(wgc_ctx) = &self.wgc_ctx {
                    if !self.wgc_sessions.contains_key(&slot.window_id) {
                        match WgcWindowSession::start(
                            wgc_ctx,
                            slot.window_id,
                            hwnd,
                            &self.frame_signal,
                        ) {
                            Ok(sess) => {
                                self.wgc_sessions.insert(slot.window_id, sess);
                            }
                            Err(error) => {
                                tracing::warn!(
                                    window_id = slot.window_id,
                                    %error,
                                    "窗口启动 WGC 失败，回退 GDI"
                                );
                                self.wgc_failed.insert(slot.window_id);
                            }
                        }
                    }

                    let mut restart_for_stall: Option<(Option<Instant>, Option<Instant>)> = None;
                    let mut session_failed = false;

                    if let Some(session) = self.wgc_sessions.get_mut(&slot.window_id) {
                        let crop = self.slot_crops.get(&slot.window_id).copied();
                        match session.poll_latest(wgc_ctx, crop) {
                            WgcPoll::NewFrame => {
                                self.wgc_fail_counts.remove(&slot.window_id);
                                if let Some(srv) = session.cached_srv() {
                                    self.converter.blit_to_slot(
                                        &self.context,
                                        srv,
                                        &self.atlas_rtv,
                                        slot.atlas_x,
                                        slot.atlas_y,
                                        slot.atlas_w,
                                        slot.atlas_h,
                                    );
                                    dirty = true;
                                }
                                handled_by_wgc = true;
                            }
                            WgcPoll::NoNewFrame => {
                                if session.has_delivered() {
                                    let can_restart = self
                                        .wgc_last_restart
                                        .get(&slot.window_id)
                                        .is_none_or(|t| t.elapsed() >= Duration::from_millis(800));
                                    if can_restart {
                                        let last_frame = session.last_frame_at();
                                        let act_trigger = self
                                            .bridge
                                            .last_window_activity(slot.window_id)
                                            .filter(|&act| {
                                                act > last_frame
                                                    && act.elapsed() >= Duration::from_millis(220)
                                                    && self
                                                        .wgc_restarted_for_activity
                                                        .get(&slot.window_id)
                                                        != Some(&act)
                                            });
                                        let title_trigger = self
                                            .wgc_title_changed_at
                                            .get(&slot.window_id)
                                            .copied()
                                            .filter(|&tc| {
                                                tc.elapsed() >= Duration::from_millis(250)
                                                    && tc.elapsed() <= Duration::from_secs(2)
                                                    && last_frame.elapsed()
                                                        >= Duration::from_millis(180)
                                                    && self
                                                        .wgc_restarted_for_title
                                                        .get(&slot.window_id)
                                                        != Some(&tc)
                                            });
                                        if act_trigger.is_some() || title_trigger.is_some() {
                                            restart_for_stall = Some((act_trigger, title_trigger));
                                        }
                                    }
                                    if restart_for_stall.is_none() {
                                        if need_reblit_all
                                            && let Some(srv) = session.cached_srv()
                                        {
                                            self.converter.blit_to_slot(
                                                &self.context,
                                                srv,
                                                &self.atlas_rtv,
                                                slot.atlas_x,
                                                slot.atlas_y,
                                                slot.atlas_w,
                                                slot.atlas_h,
                                            );
                                            dirty = true;
                                        }
                                        handled_by_wgc = true;
                                    }
                                } else if session.started_elapsed() < Duration::from_millis(250) {
                                    // WGC 启动或重启前 250ms 保留上一帧缓存供整图重排复用，同时避免立刻阻塞在 PrintWindow。
                                    if need_reblit_all
                                        && let Some(srv) = session.cached_srv()
                                    {
                                        self.converter.blit_to_slot(
                                            &self.context,
                                            srv,
                                            &self.atlas_rtv,
                                            slot.atlas_x,
                                            slot.atlas_y,
                                            slot.atlas_w,
                                            slot.atlas_h,
                                        );
                                        dirty = true;
                                    }
                                    handled_by_wgc = true;
                                } else {
                                    if self.wgc_warned.insert(slot.window_id) {
                                        tracing::warn!(
                                            window_id = slot.window_id,
                                            "WGC 超过 250ms 仍未产生首帧，暂时回退 GDI"
                                        );
                                    }
                                    handled_by_wgc = false;
                                }
                            }
                            WgcPoll::Failed => {
                                session_failed = true;
                            }
                        }
                    }

                    if session_failed {
                        self.wgc_sessions.remove(&slot.window_id);
                        if record_wgc_failure(&mut self.wgc_fail_counts, slot.window_id) >= 3 {
                            self.wgc_failed.insert(slot.window_id);
                        }
                    } else if let Some((act_trigger, title_trigger)) = restart_for_stall {
                        if let Some(act) = act_trigger {
                            self.wgc_restarted_for_activity.insert(slot.window_id, act);
                        }
                        if let Some(tc) = title_trigger {
                            self.wgc_restarted_for_title.insert(slot.window_id, tc);
                        }
                        self.wgc_last_restart.insert(slot.window_id, Instant::now());
                        tracing::info!(
                            window_id = slot.window_id,
                            "WGC stalled after window activity/tab switch; restarting WGC session"
                        );
                        let cached = self
                            .wgc_sessions
                            .remove(&slot.window_id)
                            .and_then(|mut s| s.take_cached_surface());
                        match WgcWindowSession::start(
                            wgc_ctx,
                            slot.window_id,
                            hwnd,
                            &self.frame_signal,
                        ) {
                            Ok(mut new_sess) => {
                                if let Some((sz, tex, srv)) = cached {
                                    new_sess.seed_cached_surface(sz, tex, srv);
                                }
                                let crop = self.slot_crops.get(&slot.window_id).copied();
                                if matches!(new_sess.poll_latest(wgc_ctx, crop), WgcPoll::NewFrame)
                                    && let Some(srv) = new_sess.cached_srv()
                                {
                                    self.converter.blit_to_slot(
                                        &self.context,
                                        srv,
                                        &self.atlas_rtv,
                                        slot.atlas_x,
                                        slot.atlas_y,
                                        slot.atlas_w,
                                        slot.atlas_h,
                                    );
                                    dirty = true;
                                } else if need_reblit_all
                                    && let Some(srv) = new_sess.cached_srv()
                                {
                                    self.converter.blit_to_slot(
                                        &self.context,
                                        srv,
                                        &self.atlas_rtv,
                                        slot.atlas_x,
                                        slot.atlas_y,
                                        slot.atlas_w,
                                        slot.atlas_h,
                                    );
                                    dirty = true;
                                }
                                self.wgc_sessions.insert(slot.window_id, new_sess);
                                handled_by_wgc = true;
                            }
                            Err(error) => {
                                tracing::warn!(
                                    window_id = slot.window_id,
                                    %error,
                                    "重启 WGC 会话失败，暂时回退 GDI"
                                );
                                if record_wgc_failure(&mut self.wgc_fail_counts, slot.window_id) >= 3 {
                                    self.wgc_failed.insert(slot.window_id);
                                }
                            }
                        }
                    }
                }
            }

            if !handled_by_wgc {
                let is_popup = slot.kind != WindowKind::Main;
                let cached_trim = self.popup_trims.get(&slot.window_id).copied();
                if let Some((pixels, out_w, out_h, hash, raw_size, detected_trim)) =
                    self.gdi
                        .capture_1to1(slot.window_id, hwnd, is_popup, cached_trim)
                {
                    if is_popup && let Some(trim) = detected_trim {
                        let changed_trim = self
                            .popup_trims
                            .get(&slot.window_id)
                            .is_none_or(|(sz, prev)| *sz != raw_size || *prev != trim);
                        if changed_trim {
                            self.popup_trims.insert(slot.window_id, (raw_size, trim));
                            self.bridge.set_popup_inset(
                                slot.window_id,
                                (
                                    trim.left as i32,
                                    trim.top as i32,
                                    trim.right as i32,
                                    trim.bottom as i32,
                                ),
                            );
                            self.bridge.request_wake();
                        }
                    }
                    let slot_entry = self.fallback_surfaces.entry(slot.window_id).or_default();
                    if let Ok((changed, srv)) = FallbackGpuSurface::ensure_and_upload(
                        &self.device,
                        &self.context,
                        slot_entry,
                        pixels,
                        out_w,
                        out_h,
                        hash,
                    ) {
                        if changed || need_reblit_all {
                            self.converter.blit_to_slot(
                                &self.context,
                                &srv,
                                &self.atlas_rtv,
                                slot.atlas_x,
                                slot.atlas_y,
                                slot.atlas_w,
                                slot.atlas_h,
                            );
                            dirty = true;
                        }
                    }
                }
            }
        }
        dirty
    }

    pub fn next(
        &mut self,
        timeout_ms: u32,
        _quality: i32,
        _hdr: bool,
        maximum: (u32, u32),
    ) -> Result<Option<Frame>> {
        let woken = self.bridge.take_wake();
        let selected = self.bridge.selected_snapshot();
        let mut layout_reblit = false;

        if woken
            || selected != self.last_selected
            || self.last_scan.elapsed() >= Duration::from_millis(400)
        {
            self.last_scan = Instant::now();
            self.last_selected = selected.clone();
            if self.sync_layout(&selected)? {
                layout_reblit = true;
            }
        }

        let mut dirty = layout_reblit;
        if self.capture_pass(layout_reblit) {
            dirty = true;
        }

        if !dirty {
            // 通过条件变量监听 WGC FrameArrived 毫秒级唤醒，彻底绕开 Windows sleep 15.6ms 量化上限。
            let wait_ms = u64::from(timeout_ms.clamp(4, 16));
            if self.frame_signal.wait_timeout(Duration::from_millis(wait_ms))
                && self.capture_pass(false)
            {
                dirty = true;
            }
        }

        if !dirty {
            return Ok(None);
        }

        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe {
            self.atlas_texture.GetDesc(&mut desc);
        }
        let converted = self.converter.convert(
            &self.device,
            &self.context,
            &self.atlas_texture,
            desc,
            DXGI_MODE_ROTATION_IDENTITY,
            1.0,
            None,
            // 图集包含多窗口与小字 UI，始终按 4K/超清档位保留原像素分辨率，避免 quality=2 触发 1080p 二次下采样变糊。
            Request {
                quality: 4,
                maximum,
                hdr: false,
            },
            None,
            None,
        )?;
        let mut out_desc = D3D11_TEXTURE2D_DESC::default();
        unsafe {
            converted.GetDesc(&mut out_desc);
        }
        Ok(Some(Frame {
            width: out_desc.Width,
            height: out_desc.Height,
            image: converted,
            captured: Instant::now(),
            is_new: true,
            hdr_metadata: None,
            _storage: None,
        }))
    }

    fn sync_layout(&mut self, selected: &[u64]) -> Result<bool> {
        let mut specs = Vec::new();
        let mut crops = HashMap::new();
        let mut shared_pids = HashSet::new();
        let mut shared_main = Vec::new();
        let mut any_live_hwnd = false;

        self.seen_selected.retain(|id| selected.contains(id));
        for &wid in selected {
            let hwnd = catalog::id_to_hwnd(wid);
            if unsafe { IsWindow(Some(hwnd)).as_bool() } {
                any_live_hwnd = true;
            }
            catalog::restore_if_minimized(hwnd);
            // 首次将窗口加入图集时若其超出了宿主机显示器工作区，自动拉回可见范围，确保可截图可点击。
            if self.seen_selected.insert(wid) {
                catalog::ensure_window_on_screen(hwnd);
            }
            let Some(m) = catalog::read_window_metrics(hwnd) else {
                continue;
            };
            if m.minimized {
                continue;
            }
            crops.insert(wid, crop_from_rects(m.bounds, m.win_rect));
            let phys_w = (m.bounds.right - m.bounds.left).max(2) as u32;
            let phys_h = (m.bounds.bottom - m.bounds.top).max(2) as u32;
            let log_w = ((phys_w as f32) / m.dpi_scale).round().max(1.0) as u32;
            let log_h = ((phys_h as f32) / m.dpi_scale).round().max(1.0) as u32;
            let obs_min = self.bridge.observed_min_size(wid);
            let min_lw = m
                .min_logical_width
                .max(obs_min.map_or(0, |o| o.0))
                .min(log_w)
                .max(1);
            let min_lh = m
                .min_logical_height
                .max(obs_min.map_or(0, |o| o.1))
                .min(log_h)
                .max(1);
            let max_lw = if m.max_logical_width > 0 {
                m.max_logical_width.max(min_lw)
            } else {
                0
            };
            let max_lh = if m.max_logical_height > 0 {
                m.max_logical_height.max(min_lh)
            } else {
                0
            };
            let icon_png_b64 = catalog::cached_window_icon_b64(hwnd, m.pid);
            shared_pids.insert(m.pid);
            shared_main.push((wid, m.pid, m.bounds, m.dpi_scale));
            specs.push(WindowCaptureSpec {
                window_id: wid,
                parent_window_id: 0,
                pid: m.pid,
                kind: WindowKind::Main,
                app_name: m.app_name,
                title: m.title,
                physical_width: phys_w,
                physical_height: phys_h,
                logical_width: log_w,
                logical_height: log_h,
                min_logical_width: min_lw,
                min_logical_height: min_lh,
                max_logical_width: max_lw,
                max_logical_height: max_lh,
                dpi_scale: m.dpi_scale,
                rel_x: 0,
                rel_y: 0,
                corner_radius: 0,
                icon_png_b64,
            });
        }

        // 窗口从最小化恢复或短暂过渡期间可能暂时读不到有效矩形；保留已有非空布局等待下轮扫描，避免主控侧代理窗闪关。
        if !selected.is_empty() && specs.is_empty() && any_live_hwnd && !self.slots.is_empty() {
            return Ok(false);
        }

        for mut popup in catalog::list_popups_for_pids(&shared_pids, &shared_main) {
            let popup_hwnd = catalog::id_to_hwnd(popup.window_id);
            if !self.popup_trims.contains_key(&popup.window_id)
                && let Some((raw_size, probed)) =
                    self.gdi.probe_popup_trim(popup.window_id, popup_hwnd)
            {
                self.popup_trims.insert(popup.window_id, (raw_size, probed));
            }
            let trim = self
                .popup_trims
                .get(&popup.window_id)
                .map(|(_, t)| *t)
                .unwrap_or_default();
            if trim.has_trim() {
                let w = popup.bounds.right - popup.bounds.left;
                let h = popup.bounds.bottom - popup.bounds.top;
                let tl = trim.left as i32;
                let tt = trim.top as i32;
                let tr = trim.right as i32;
                let tb = trim.bottom as i32;
                if tl + tr <= (w - 16).max(0) && tt + tb <= (h - 16).max(0) {
                    popup.bounds.left += tl;
                    popup.bounds.top += tt;
                    popup.bounds.right -= tr;
                    popup.bounds.bottom -= tb;
                    if let Some((_, _, parent_rect, _)) = shared_main
                        .iter()
                        .find(|(id, ..)| *id == popup.parent_window_id)
                        .or_else(|| shared_main.first())
                    {
                        popup.rel_x = ((popup.bounds.left - parent_rect.left) as f32
                            / popup.dpi_scale)
                            .round() as i32;
                        popup.rel_y = ((popup.bounds.top - parent_rect.top) as f32
                            / popup.dpi_scale)
                            .round() as i32;
                    }
                    self.bridge
                        .set_popup_inset(popup.window_id, (tl, tt, tr, tb));
                } else {
                    self.bridge.set_popup_inset(popup.window_id, (0, 0, 0, 0));
                }
            } else {
                self.bridge.set_popup_inset(popup.window_id, (0, 0, 0, 0));
            }

            let phys_w = (popup.bounds.right - popup.bounds.left).max(2) as u32;
            let phys_h = (popup.bounds.bottom - popup.bounds.top).max(2) as u32;
            let log_w = ((phys_w as f32) / popup.dpi_scale).round().max(1.0) as u32;
            let log_h = ((phys_h as f32) / popup.dpi_scale).round().max(1.0) as u32;
            specs.push(WindowCaptureSpec {
                window_id: popup.window_id,
                parent_window_id: popup.parent_window_id,
                pid: popup.pid,
                kind: popup.kind,
                app_name: popup.app_name,
                title: popup.title,
                physical_width: phys_w,
                physical_height: phys_h,
                logical_width: log_w,
                logical_height: log_h,
                min_logical_width: log_w,
                min_logical_height: log_h,
                max_logical_width: log_w,
                max_logical_height: log_h,
                dpi_scale: popup.dpi_scale,
                rel_x: popup.rel_x,
                rel_y: popup.rel_y,
                corner_radius: trim.corner_radius,
                icon_png_b64: None,
            });
        }

        let packed = pack_slots(&specs, &self.slots, (self.canvas_w, self.canvas_h));
        if packed.truncated > 0 {
            tracing::warn!(
                truncated = packed.truncated,
                "window atlas canvas full; some windows skipped"
            );
        }

        let canvas_changed =
            packed.atlas_width != self.canvas_w || packed.atlas_height != self.canvas_h;
        if canvas_changed {
            let (tex, rtv) = create_atlas_texture(
                &self.device,
                &self.context,
                packed.atlas_width,
                packed.atlas_height,
            )?;
            self.atlas_texture = tex;
            self.atlas_rtv = rtv;
            self.canvas_w = packed.atlas_width;
            self.canvas_h = packed.atlas_height;
            self.screen.width = packed.atlas_width;
            self.screen.height = packed.atlas_height;
            self.generation = self.generation.wrapping_add(1);
        } else if packed.relayout {
            clear_atlas_texture(&self.context, &self.atlas_rtv);
        }

        let slot_bounds_changed = packed.slots != self.slots;
        let layout_changed = canvas_changed || packed.relayout || slot_bounds_changed;
        if packed.relayout || canvas_changed {
            for entry in self.fallback_surfaces.values_mut().flatten() {
                entry.last_hash = None;
            }
        }
        let active_ids: HashSet<u64> = packed.slots.iter().map(|s| s.window_id).collect();
        crops.retain(|id, _| active_ids.contains(id));
        self.slot_crops = crops;
        self.bridge.retain_min_sizes(&active_ids);
        if layout_changed {
            let now = Instant::now();
            for slot in &packed.slots {
                let prev = self.slots.iter().find(|s| s.window_id == slot.window_id);
                if prev.is_some_and(|p| {
                    p.atlas_x != slot.atlas_x
                        || p.atlas_y != slot.atlas_y
                        || p.atlas_w != slot.atlas_w
                        || p.atlas_h != slot.atlas_h
                }) && let Some(Some(entry)) = self.fallback_surfaces.get_mut(&slot.window_id)
                {
                    entry.last_hash = None;
                }
                if slot.kind != WindowKind::Main {
                    continue;
                }
                if let Some(prev) = prev {
                    if prev.title != slot.title {
                        self.wgc_title_changed_at.insert(slot.window_id, now);
                        self.bridge.mark_window_activity(slot.window_id);
                    } else if prev.atlas_w != slot.atlas_w || prev.atlas_h != slot.atlas_h {
                        self.bridge.mark_window_activity(slot.window_id);
                    }
                }
            }
            self.slots = packed.slots.clone();
            self.wgc_sessions.retain(|id, _| active_ids.contains(id));
            self.wgc_failed.retain(|id| active_ids.contains(id));
            self.wgc_warned.retain(|id| active_ids.contains(id));
            self.wgc_restarted_for_activity
                .retain(|id, _| active_ids.contains(id));
            self.wgc_title_changed_at
                .retain(|id, _| active_ids.contains(id));
            self.wgc_restarted_for_title
                .retain(|id, _| active_ids.contains(id));
            self.wgc_last_restart
                .retain(|id, _| active_ids.contains(id));
            self.wgc_fail_counts
                .retain(|id, _| active_ids.contains(id));
            self.fallback_surfaces
                .retain(|id, _| active_ids.contains(id));
            self.popup_trims.retain(|id, _| active_ids.contains(id));
            self.gdi.alive_cache.retain(|id, _| active_ids.contains(id));
            tracing::info!(
                selected_len = selected.len(),
                slots_len = self.slots.len(),
                atlas_w = self.canvas_w,
                atlas_h = self.canvas_h,
                generation = self.generation,
                truncated = packed.truncated,
                "window atlas layout updated"
            );
            self.bridge.publish_layout(AtlasLayout {
                track_index: -1,
                generation: self.generation,
                atlas_width: self.canvas_w,
                atlas_height: self.canvas_h,
                slots: self.slots.clone(),
            });
        }

        Ok(packed.relayout || canvas_changed)
    }
}

fn create_atlas_texture(
    device: &ID3D11Device,
    context: &ID3D11DeviceContext,
    width: u32,
    height: u32,
) -> Result<(ID3D11Texture2D, ID3D11RenderTargetView)> {
    unsafe {
        let mut texture = None;
        device.CreateTexture2D(
            &D3D11_TEXTURE2D_DESC {
                Width: width,
                Height: height,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: (D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_RENDER_TARGET.0) as u32,
                ..Default::default()
            },
            None,
            Some(&mut texture),
        )?;
        let texture = texture.context("创建窗口图集纹理失败")?;
        let mut rtv = None;
        device.CreateRenderTargetView(&texture, None, Some(&mut rtv))?;
        let rtv = rtv.context("创建窗口图集渲染目标失败")?;
        clear_atlas_texture(context, &rtv);
        Ok((texture, rtv))
    }
}

fn clear_atlas_texture(context: &ID3D11DeviceContext, rtv: &ID3D11RenderTargetView) {
    unsafe {
        context.ClearRenderTargetView(rtv, &[0.0, 0.0, 0.0, 1.0]);
    }
}
