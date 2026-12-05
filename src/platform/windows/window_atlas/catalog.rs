//! Win32 顶层窗口枚举、DWM 可见边界、DPI、进程名、图标编码与浮层菜单发现。
use crate::protocol::window_atlas::{WindowCatalogEntry, WindowKind};
use base64::Engine as _;
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Mutex, OnceLock};
use windows::Win32::Foundation::{HANDLE, HWND, LPARAM, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAP, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, DIB_RGB_COLORS, DeleteDC,
    DeleteObject, GetDC, GetDIBits, GetMonitorInfoW, GetObjectW, MONITORINFO,
    MONITOR_DEFAULTTONEAREST, MonitorFromWindow, ReleaseDC, SelectObject,
};
use windows::Win32::System::Threading::{
    OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Shell::ExtractIconExW;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{BOOL, PCWSTR, PWSTR};

const IGNORED_CLASSES: &[&str] = &[
    "Progman",
    "WorkerW",
    "Shell_TrayWnd",
    "Shell_SecondaryTrayWnd",
    "Windows.UI.Core.CoreWindow",
    "MultitaskingViewFrame",
    "XamlExplorerHostIslandWindow",
    "ForegroundStaging",
    "tooltips_class32",
    "SysShadow",
    "SysDragImage",
    "IME",
    "MSCTFIME UI",
];

#[derive(Clone, Debug)]
pub(crate) struct TrackedPopup {
    pub hwnd: isize,
    pub window_id: u64,
    pub parent_window_id: u64,
    pub pid: u32,
    pub kind: WindowKind,
    pub app_name: String,
    pub title: String,
    pub bounds: RECT,
    pub dpi_scale: f32,
    pub rel_x: i32,
    pub rel_y: i32,
}

#[derive(Clone, Debug)]
pub(crate) struct WindowMetrics {
    pub hwnd: HWND,
    pub pid: u32,
    pub title: String,
    pub app_name: String,
    pub bounds: RECT,
    pub win_rect: RECT,
    pub dpi_scale: f32,
    pub min_logical_width: u32,
    pub min_logical_height: u32,
    pub max_logical_width: u32,
    pub max_logical_height: u32,
    pub minimized: bool,
}

pub(crate) fn hwnd_to_id(hwnd: HWND) -> u64 {
    hwnd.0 as usize as u64
}

pub(crate) fn id_to_hwnd(window_id: u64) -> HWND {
    HWND(window_id as usize as *mut core::ffi::c_void)
}

pub(crate) fn window_class_name(hwnd: HWND) -> String {
    let mut buf = [0u16; 256];
    let len = unsafe { GetClassNameW(hwnd, &mut buf) };
    if len <= 0 {
        return String::new();
    }
    String::from_utf16_lossy(&buf[..len as usize])
}

pub(crate) fn window_title(hwnd: HWND) -> String {
    let mut buf = [0u16; 512];
    let len = unsafe { GetWindowTextW(hwnd, &mut buf) };
    if len <= 0 {
        return String::new();
    }
    String::from_utf16_lossy(&buf[..len as usize])
        .replace('\0', "")
        .trim()
        .to_owned()
}

pub(crate) fn is_window_cloaked(hwnd: HWND) -> bool {
    let mut cloaked: u32 = 0;
    let ok = unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            (&raw mut cloaked).cast(),
            std::mem::size_of::<u32>() as u32,
        )
    };
    ok.is_ok() && cloaked != 0
}

pub(crate) fn visible_window_bounds(hwnd: HWND) -> Option<(RECT, RECT)> {
    let mut win_rect = RECT::default();
    if unsafe { GetWindowRect(hwnd, &mut win_rect) }.is_err() {
        return None;
    }
    let mut vis_rect = win_rect;
    if unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            (&raw mut vis_rect).cast(),
            std::mem::size_of::<RECT>() as u32,
        )
    }
    .is_err()
    {
        vis_rect = win_rect;
    }
    if vis_rect.right <= vis_rect.left || vis_rect.bottom <= vis_rect.top {
        vis_rect = win_rect;
    }
    Some((vis_rect, win_rect))
}

pub(crate) fn window_dpi_scale(hwnd: HWND) -> f32 {
    let dpi = unsafe { GetDpiForWindow(hwnd) };
    if dpi >= 48 {
        (dpi as f32 / 96.0).clamp(0.5, 4.0)
    } else {
        1.0
    }
}

pub(crate) fn process_exe_path(pid: u32) -> Option<String> {
    if pid == 0 {
        return None;
    }
    unsafe {
        let handle: HANDLE = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_WIN32,
            PWSTR(buf.as_mut_ptr()),
            &mut len,
        );
        let _ = windows::Win32::Foundation::CloseHandle(handle);
        ok.ok()?;
        Some(String::from_utf16_lossy(&buf[..len as usize]))
    }
}

pub(crate) fn process_app_name(pid: u32) -> String {
    process_exe_path(pid)
        .and_then(|p| {
            Path::new(&p)
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
        })
        .unwrap_or_else(|| format!("pid:{pid}"))
}

pub(crate) fn restore_if_minimized(hwnd: HWND) {
    unsafe {
        if IsWindow(Some(hwnd)).as_bool() && IsIconic(hwnd).as_bool() {
            let _ = ShowWindow(hwnd, SW_RESTORE);
        }
    }
}

pub(crate) fn window_work_area(hwnd: HWND) -> Option<RECT> {
    unsafe {
        let mon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        if mon.0.is_null() {
            return None;
        }
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if !GetMonitorInfoW(mon, &mut info).as_bool() {
            return None;
        }
        Some(info.rcWork)
    }
}

/// 若非最大化窗口超出显示器工作区，将其整体拉回工作区可见范围内（保证截图与 SendInput 点击坐标可达）。
pub(crate) fn ensure_window_on_screen(hwnd: HWND) -> bool {
    unsafe {
        if !IsWindow(Some(hwnd)).as_bool()
            || !IsWindowVisible(hwnd).as_bool()
            || IsIconic(hwnd).as_bool()
            || IsZoomed(hwnd).as_bool()
        {
            return false;
        }
        let Some(work) = window_work_area(hwnd) else {
            return false;
        };
        let Some((vis, win)) = visible_window_bounds(hwnd) else {
            return false;
        };
        if vis.left >= work.left
            && vis.top >= work.top
            && vis.right <= work.right
            && vis.bottom <= work.bottom
        {
            return false;
        }

        let work_w = (work.right - work.left).max(120);
        let work_h = (work.bottom - work.top).max(90);
        let vis_w = (vis.right - vis.left).max(2);
        let vis_h = (vis.bottom - vis.top).max(2);
        let target_vis_w = vis_w.min(work_w);
        let target_vis_h = vis_h.min(work_h);

        let mut new_vis_left = vis.left;
        let mut new_vis_top = vis.top;
        if new_vis_left + target_vis_w > work.right {
            new_vis_left = work.right - target_vis_w;
        }
        if new_vis_left < work.left {
            new_vis_left = work.left;
        }
        if new_vis_top + target_vis_h > work.bottom {
            new_vis_top = work.bottom - target_vis_h;
        }
        if new_vis_top < work.top {
            new_vis_top = work.top;
        }

        // 保留 DWM 不可见阴影边框差值，确保实际可见区域精准落入 work 区内。
        let margin_left = vis.left - win.left;
        let margin_top = vis.top - win.top;
        let margin_w = (win.right - win.left) - vis_w;
        let margin_h = (win.bottom - win.top) - vis_h;
        let new_win_left = new_vis_left - margin_left;
        let new_win_top = new_vis_top - margin_top;
        let new_win_w = target_vis_w + margin_w.max(0);
        let new_win_h = target_vis_h + margin_h.max(0);
        let size_unchanged = target_vis_w == vis_w && target_vis_h == vis_h;
        let mut flags = SWP_NOZORDER | SWP_NOACTIVATE;
        if size_unchanged {
            flags |= SWP_NOSIZE;
        }
        SetWindowPos(
            hwnd,
            None,
            new_win_left,
            new_win_top,
            new_win_w,
            new_win_h,
            flags,
        )
        .is_ok()
    }
}

fn query_min_logical_size(
    hwnd: HWND,
    vis_rect: RECT,
    win_rect: RECT,
    dpi_scale: f32,
) -> (u32, u32) {
    unsafe {
        let mut info = MINMAXINFO::default();
        info.ptMinTrackSize.x = GetSystemMetrics(SM_CXMINTRACK).max(80);
        info.ptMinTrackSize.y = GetSystemMetrics(SM_CYMINTRACK).max(60);
        info.ptMaxTrackSize.x = GetSystemMetrics(SM_CXMAXTRACK).max(info.ptMinTrackSize.x);
        info.ptMaxTrackSize.y = GetSystemMetrics(SM_CYMAXTRACK).max(info.ptMinTrackSize.y);
        if let Some(work) = window_work_area(hwnd) {
            info.ptMaxSize.x = (work.right - work.left).max(info.ptMinTrackSize.x);
            info.ptMaxSize.y = (work.bottom - work.top).max(info.ptMinTrackSize.y);
        }
        let mut res: usize = 0;
        let _ = SendMessageTimeoutW(
            hwnd,
            WM_GETMINMAXINFO,
            WPARAM(0),
            LPARAM((&raw mut info) as isize),
            SMTO_ABORTIFHUNG | SMTO_BLOCK,
            25,
            Some(&mut res),
        );
        let shadow_w = ((win_rect.right - win_rect.left) - (vis_rect.right - vis_rect.left)).max(0);
        let shadow_h = ((win_rect.bottom - win_rect.top) - (vis_rect.bottom - vis_rect.top)).max(0);
        let vis_min_w = (info.ptMinTrackSize.x - shadow_w).max(80) as f32;
        let vis_min_h = (info.ptMinTrackSize.y - shadow_h).max(60) as f32;
        (
            (vis_min_w / dpi_scale).round().max(80.0) as u32,
            (vis_min_h / dpi_scale).round().max(60.0) as u32,
        )
    }
}

pub(crate) fn read_window_metrics(hwnd: HWND) -> Option<WindowMetrics> {
    unsafe {
        if !IsWindow(Some(hwnd)).as_bool() || !IsWindowVisible(hwnd).as_bool() {
            return None;
        }
    }
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    if pid == 0 {
        return None;
    }
    let minimized = unsafe { IsIconic(hwnd).as_bool() };
    let (bounds, win_rect) = visible_window_bounds(hwnd)?;
    let dpi_scale = window_dpi_scale(hwnd);
    let (min_logical_width, min_logical_height) =
        query_min_logical_size(hwnd, bounds, win_rect, dpi_scale);
    let (max_logical_width, max_logical_height) = window_work_area(hwnd)
        .map(|work| {
            let work_w = (work.right - work.left).max(160) as f32;
            let work_h = (work.bottom - work.top).max(120) as f32;
            (
                (work_w / dpi_scale).floor().max(160.0) as u32,
                (work_h / dpi_scale).floor().max(120.0) as u32,
            )
        })
        .unwrap_or((0, 0));
    let title = window_title(hwnd);
    let app_name = process_app_name(pid);
    Some(WindowMetrics {
        hwnd,
        pid,
        title,
        app_name,
        bounds,
        win_rect,
        dpi_scale,
        min_logical_width,
        min_logical_height,
        max_logical_width,
        max_logical_height,
        minimized,
    })
}

fn icon_cache() -> &'static Mutex<HashMap<u64, Option<String>>> {
    static CACHE: OnceLock<Mutex<HashMap<u64, Option<String>>>> = OnceLock::new();
    CACHE.get_or_init(Default::default)
}

pub(crate) fn cached_window_icon_b64(hwnd: HWND, pid: u32) -> Option<String> {
    let key = (u64::from(pid) << 32) ^ hwnd_to_id(hwnd);
    if let Ok(guard) = icon_cache().lock()
        && let Some(cached) = guard.get(&key)
    {
        return cached.clone();
    }
    let encoded = extract_window_icon_png_b64(hwnd, pid);
    if let Ok(mut guard) = icon_cache().lock() {
        if guard.len() > 256 {
            guard.clear();
        }
        guard.insert(key, encoded.clone());
    }
    encoded
}

fn extract_window_icon_png_b64(hwnd: HWND, pid: u32) -> Option<String> {
    unsafe {
        let mut owned_icon: Option<HICON> = None;
        let mut icon = HICON::default();
        let mut res: usize = 0;
        if SendMessageTimeoutW(
            hwnd,
            WM_GETICON,
            WPARAM(ICON_BIG as usize),
            LPARAM(0),
            SMTO_ABORTIFHUNG | SMTO_BLOCK,
            30,
            Some(&mut res),
        )
        .0 != 0
            && res != 0
        {
            icon = HICON(res as *mut core::ffi::c_void);
        }
        if icon.0.is_null() {
            let ptr = GetClassLongPtrW(hwnd, GCLP_HICON);
            if ptr != 0 {
                icon = HICON(ptr as *mut core::ffi::c_void);
            }
        }
        if icon.0.is_null()
            && let Some(exe) = process_exe_path(pid)
        {
            let wide: Vec<u16> = exe.encode_utf16().chain(Some(0)).collect();
            let mut large = HICON::default();
            let count = ExtractIconExW(PCWSTR(wide.as_ptr()), 0, Some(&mut large), None, 1);
            if count > 0 && !large.0.is_null() {
                icon = large;
                owned_icon = Some(large);
            }
        }
        if icon.0.is_null() {
            return None;
        }
        let png = hicon_to_png_b64(icon);
        if let Some(h) = owned_icon {
            let _ = DestroyIcon(h);
        }
        png
    }
}

unsafe fn hicon_to_png_b64(icon: HICON) -> Option<String> {
    unsafe {
        let mut info = ICONINFO::default();
        if GetIconInfo(icon, &mut info).is_err() {
            return None;
        }
        let cleanup_info = || {
            if !info.hbmColor.0.is_null() {
                let _ = DeleteObject(info.hbmColor.into());
            }
            if !info.hbmMask.0.is_null() {
                let _ = DeleteObject(info.hbmMask.into());
            }
        };
        let target_bmp = if !info.hbmColor.0.is_null() {
            info.hbmColor
        } else {
            info.hbmMask
        };
        if target_bmp.0.is_null() {
            cleanup_info();
            return None;
        }
        let mut bmp = BITMAP::default();
        if GetObjectW(
            target_bmp.into(),
            std::mem::size_of::<BITMAP>() as i32,
            Some((&raw mut bmp).cast()),
        ) == 0
        {
            cleanup_info();
            return None;
        }
        let w = bmp.bmWidth.max(1) as u32;
        let h = bmp.bmHeight.abs().max(1) as u32;
        if w > 512 || h > 512 {
            cleanup_info();
            return None;
        }
        let screen_dc = GetDC(None);
        let mem_dc = CreateCompatibleDC(Some(screen_dc));
        let mut bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w as i32,
                biHeight: -(h as i32),
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bgra = vec![0u8; (w * h * 4) as usize];
        let old = SelectObject(mem_dc, target_bmp.into());
        let rows = GetDIBits(
            mem_dc,
            target_bmp,
            0,
            h,
            Some(bgra.as_mut_ptr().cast()),
            &mut bmi,
            DIB_RGB_COLORS,
        );
        SelectObject(mem_dc, old);
        let _ = DeleteDC(mem_dc);
        ReleaseDC(None, screen_dc);
        cleanup_info();
        if rows == 0 {
            return None;
        }
        // BGRA -> RGBA
        let mut has_alpha = false;
        for px in bgra.chunks_exact_mut(4) {
            px.swap(0, 2);
            if px[3] != 0 {
                has_alpha = true;
            }
        }
        if !has_alpha {
            for px in bgra.chunks_exact_mut(4) {
                px[3] = 255;
            }
        }
        let rgba = image::RgbaImage::from_raw(w, h, bgra)?;
        let resized = if w > 64 || h > 64 {
            image::imageops::resize(&rgba, 64, 64, image::imageops::FilterType::Triangle)
        } else {
            rgba
        };
        let mut png_bytes = Vec::new();
        let dyn_img = image::DynamicImage::ImageRgba8(resized);
        dyn_img
            .write_to(&mut std::io::Cursor::new(&mut png_bytes), image::ImageFormat::Png)
            .ok()?;
        Some(base64::engine::general_purpose::STANDARD.encode(png_bytes))
    }
}

pub(crate) fn list_shareable_windows() -> Vec<WindowCatalogEntry> {
    struct EnumCtx {
        self_pid: u32,
        entries: Vec<WindowCatalogEntry>,
    }

    unsafe extern "system" fn enum_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
        unsafe {
            let ctx = &mut *(lparam.0 as *mut EnumCtx);
            if !IsWindowVisible(hwnd).as_bool() || is_window_cloaked(hwnd) {
                return BOOL(1);
            }
            let mut pid = 0u32;
            GetWindowThreadProcessId(hwnd, Some(&mut pid));
            if pid == 0 || pid == ctx.self_pid {
                return BOOL(1);
            }
            let style = GetWindowLongW(hwnd, GWL_STYLE) as u32;
            let ex_style = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
            if (style & WS_CHILD.0) != 0 {
                return BOOL(1);
            }
            let is_tool = (ex_style & WS_EX_TOOLWINDOW.0) != 0 && (ex_style & WS_EX_APPWINDOW.0) == 0;
            if is_tool {
                return BOOL(1);
            }
            let class_name = window_class_name(hwnd);
            if IGNORED_CLASSES.iter().any(|c| c.eq_ignore_ascii_case(&class_name)) {
                return BOOL(1);
            }
            let title = window_title(hwnd);
            if title.is_empty() {
                return BOOL(1);
            }
            let minimized = IsIconic(hwnd).as_bool();
            let scale = window_dpi_scale(hwnd);
            let (width, height) = if minimized {
                (960, 640)
            } else {
                let Some((bounds, _)) = visible_window_bounds(hwnd) else {
                    return BOOL(1);
                };
                let pw = (bounds.right - bounds.left).max(0) as f32;
                let ph = (bounds.bottom - bounds.top).max(0) as f32;
                if pw / scale < 120.0 || ph / scale < 90.0 {
                    return BOOL(1);
                }
                (pw as u32, ph as u32)
            };
            let app_name = process_app_name(pid);
            let icon_png_b64 = cached_window_icon_b64(hwnd, pid);
            ctx.entries.push(WindowCatalogEntry {
                window_id: hwnd_to_id(hwnd),
                pid,
                app_name,
                title,
                width,
                height,
                dpi_scale_milli: (scale * 1000.0).round() as u32,
                minimized,
                icon_png_b64,
            });
            BOOL(1)
        }
    }

    let mut ctx = EnumCtx {
        self_pid: std::process::id(),
        entries: Vec::new(),
    };
    unsafe {
        let _ = EnumWindows(Some(enum_proc), LPARAM((&raw mut ctx) as isize));
    }
    ctx.entries
}

/// 扫描已共享进程弹出的右键菜单/子浮层窗口（例如 `#32768` 或 `WS_POPUP`）。
pub(crate) fn list_popups_for_pids(
    pids: &HashSet<u32>,
    shared_main: &[(u64, u32, RECT, f32)],
) -> Vec<TrackedPopup> {
    if pids.is_empty() || shared_main.is_empty() {
        return Vec::new();
    }
    struct PopupCtx<'a> {
        self_pid: u32,
        pids: &'a HashSet<u32>,
        shared_main: &'a [(u64, u32, RECT, f32)],
        results: Vec<TrackedPopup>,
    }

    unsafe extern "system" fn enum_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
        unsafe {
            let ctx = &mut *(lparam.0 as *mut PopupCtx<'_>);
            if !IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool() || is_window_cloaked(hwnd) {
                return BOOL(1);
            }
            let wid = hwnd_to_id(hwnd);
            if ctx.shared_main.iter().any(|(main_id, ..)| *main_id == wid) {
                return BOOL(1);
            }
            let mut pid = 0u32;
            GetWindowThreadProcessId(hwnd, Some(&mut pid));
            if pid == 0 || pid == ctx.self_pid || !ctx.pids.contains(&pid) {
                return BOOL(1);
            }
            let style = GetWindowLongW(hwnd, GWL_STYLE) as u32;
            let ex_style = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
            if (style & WS_CHILD.0) != 0 {
                return BOOL(1);
            }
            let class_name = window_class_name(hwnd);
            if IGNORED_CLASSES.iter().any(|c| c.eq_ignore_ascii_case(&class_name)) {
                return BOOL(1);
            }
            let is_menu_class = class_name == "#32768"
                || class_name.contains("Menu")
                || class_name.contains("Popup");
            let is_popup_style = (style & WS_POPUP.0) != 0;
            let is_noactivate = (ex_style & WS_EX_NOACTIVATE.0) != 0;
            if !is_menu_class && !is_popup_style && !is_noactivate {
                return BOOL(1);
            }
            let Some((bounds, _)) = visible_window_bounds(hwnd) else {
                return BOOL(1);
            };
            let w = bounds.right - bounds.left;
            let h = bounds.bottom - bounds.top;
            if !(36..=1600).contains(&w) || !(24..=1400).contains(&h) {
                return BOOL(1);
            }
            // 找到同进程最匹配的父主窗计算相对坐标。
            let parent = ctx
                .shared_main
                .iter()
                .filter(|(_, p, ..)| *p == pid)
                .min_by_key(|(_, _, rect, _)| {
                    let dx = (bounds.left - rect.left).abs();
                    let dy = (bounds.top - rect.top).abs();
                    dx + dy
                })
                .or_else(|| ctx.shared_main.first());
            let Some(&(parent_id, _, parent_rect, parent_scale)) = parent else {
                return BOOL(1);
            };
            let scale = window_dpi_scale(hwnd).max(parent_scale);
            let rel_x = ((bounds.left - parent_rect.left) as f32 / scale).round() as i32;
            let rel_y = ((bounds.top - parent_rect.top) as f32 / scale).round() as i32;
            let title = window_title(hwnd);
            let kind = if is_menu_class || is_noactivate || title.is_empty() {
                WindowKind::Menu
            } else {
                WindowKind::Popup
            };
            ctx.results.push(TrackedPopup {
                hwnd: hwnd.0 as isize,
                window_id: wid,
                parent_window_id: parent_id,
                pid,
                kind,
                app_name: process_app_name(pid),
                title,
                bounds,
                dpi_scale: scale,
                rel_x,
                rel_y,
            });
            BOOL(1)
        }
    }

    let mut ctx = PopupCtx {
        self_pid: std::process::id(),
        pids,
        shared_main,
        results: Vec::new(),
    };
    unsafe {
        let _ = EnumWindows(Some(enum_proc), LPARAM((&raw mut ctx) as isize));
    }
    // EnumWindows 按桌面 Z-order 从顶层到底层遍历，反转为先画底层母菜单再画顶层子菜单。
    ctx.results.reverse();
    ctx.results
}
