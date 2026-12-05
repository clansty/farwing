//! 全平台单应用窗口模式本地代理窗口管理器（Windows D3D11 + Linux wgpu）。
use crate::features::window_atlas::client::AtlasClient;
use crate::protocol::keyboard::physical_virtual_key;
use crate::protocol::window_atlas::{
    AtlasCursorShape, AtlasLayout, AtlasSlot, MouseAction, WindowKind,
};
use base64::Engine as _;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};
use winit::dpi::{LogicalPosition, LogicalSize};
use winit::event::{ElementState, Ime, MouseButton, MouseScrollDelta, WindowEvent};
use winit::event_loop::ActiveEventLoop;
use winit::window::{
    Cursor, CursorIcon, CustomCursor, Icon, MAX_CURSOR_SIZE, Window, WindowAttributes, WindowId,
    WindowLevel,
};

#[cfg(target_os = "linux")]
use crate::platform::graphics::{AtlasWindowRenderer, Graphics, SharedAtlasTexture, VideoPlacement};
#[cfg(windows)]
use crate::platform::windows::atlas_renderer::{SharedAtlasD3d11, WindowsAtlasTarget};

const RESIZE_DEBOUNCE: Duration = Duration::from_millis(80);

struct ProxyOverlay {
    slot: AtlasSlot,
}

#[cfg(target_os = "linux")]
struct LinuxSurface {
    surface: wgpu::Surface<'static>,
    config: wgpu::SurfaceConfiguration,
    renderer: AtlasWindowRenderer,
}

struct AtlasProxyWindow {
    window: Arc<Window>,
    slot: AtlasSlot,
    is_menu: bool,
    overlays: Vec<ProxyOverlay>,
    cursor_pos: Option<(f32, f32)>,
    last_hover_at: Instant,
    dragging: bool,
    last_cursor_key: Option<(i32, Option<String>, [u32; 2])>,
    applied_min_size: Option<(u32, u32)>,
    applied_max_size: Option<(u32, u32)>,
    held_keys: HashSet<u16>,
    held_buttons: HashSet<u8>,
    pending_resize: Option<(u32, u32, Instant)>,
    last_local_logical: Option<(u32, u32)>,
    icon_loaded: bool,
    #[cfg(target_os = "linux")]
    linux: Option<LinuxSurface>,
    #[cfg(windows)]
    win_target: Option<WindowsAtlasTarget>,
}

struct AtlasSessionState {
    client: AtlasClient,
    layout: Option<AtlasLayout>,
    layouts_by_size: HashMap<(u32, u32), AtlasLayout>,
    windows: HashMap<u64, AtlasProxyWindow>,
    #[cfg(target_os = "linux")]
    shared_tex: Option<SharedAtlasTexture>,
    #[cfg(windows)]
    shared_d3d11: SharedAtlasD3d11,
}

#[derive(Default)]
pub(crate) struct AtlasManager {
    sessions: HashMap<String, AtlasSessionState>,
    #[cfg(target_os = "linux")]
    graphics: Option<Graphics>,
}

impl AtlasManager {
    pub(crate) fn sync(
        &mut self,
        event_loop: &ActiveEventLoop,
        key: String,
        client: AtlasClient,
        layout: Option<AtlasLayout>,
    ) {
        let Some(layout) = layout.filter(|l| !l.slots.is_empty()) else {
            if let Some(mut sess) = self.sessions.remove(&key) {
                tracing::info!(%key, closed = sess.windows.len(), "removing atlas proxy session due to empty layout");
                sess.windows.clear();
            }
            return;
        };

        let is_wayland = is_wayland_loop(event_loop);
        let sess = self
            .sessions
            .entry(key)
            .or_insert_with(|| AtlasSessionState {
                client: client.clone(),
                layout: None,
                layouts_by_size: HashMap::new(),
                windows: HashMap::new(),
                #[cfg(target_os = "linux")]
                shared_tex: self
                    .graphics
                    .as_ref()
                    .map(|g| SharedAtlasTexture::new(g.device())),
                #[cfg(windows)]
                shared_d3d11: SharedAtlasD3d11::default(),
            });
        sess.client = client;
        sess.layout = Some(layout.clone());
        sess.layouts_by_size
            .insert((layout.atlas_width, layout.atlas_height), layout.clone());

        // Wayland 下 Menu 浮层不创建顶级窗口，而是挂到父窗口叠加绘制。
        let mut active_top_ids = HashSet::new();
        let mut overlays_by_parent: HashMap<u64, Vec<ProxyOverlay>> = HashMap::new();

        for slot in &layout.slots {
            if slot.kind == WindowKind::Menu && is_wayland {
                overlays_by_parent
                    .entry(slot.parent_window_id)
                    .or_default()
                    .push(ProxyOverlay { slot: slot.clone() });
                continue;
            }
            active_top_ids.insert(slot.window_id);
        }

        let prev_count = sess.windows.len();
        sess.windows.retain(|id, _| active_top_ids.contains(id));
        if sess.windows.len() != prev_count {
            tracing::info!(
                before = prev_count,
                after = sess.windows.len(),
                "removed inactive atlas proxy windows"
            );
        }

        for slot in &layout.slots {
            if !active_top_ids.contains(&slot.window_id) {
                continue;
            }
            let overlays = overlays_by_parent
                .remove(&slot.window_id)
                .unwrap_or_default();

            if let Some(proxy) = sess.windows.get_mut(&slot.window_id) {
                if proxy.slot.title != slot.title && !proxy.is_menu {
                    proxy.window.set_title(&slot.title);
                }
                if !proxy.icon_loaded && !proxy.is_menu {
                    if let Some(b64) = slot.icon_png_b64.as_deref()
                        && let Some(icon) = decode_window_icon(b64)
                    {
                        proxy.window.set_window_icon(Some(icon));
                        proxy.icon_loaded = true;
                    }
                }
                proxy.slot = slot.clone();
                proxy.overlays = overlays;
                if !proxy.is_menu {
                    let min_w = slot
                        .min_logical_width
                        .max(80)
                        .min(slot.logical_width.max(80));
                    let min_h = slot
                        .min_logical_height
                        .max(60)
                        .min(slot.logical_height.max(60));
                    if proxy.applied_min_size != Some((min_w, min_h)) {
                        proxy.applied_min_size = Some((min_w, min_h));
                        proxy
                            .window
                            .set_min_inner_size(Some(LogicalSize::new(min_w, min_h)));
                    }
                    let max_size = compute_max_size(slot, min_w, min_h);
                    if proxy.applied_max_size != max_size {
                        proxy.applied_max_size = max_size;
                        proxy
                            .window
                            .set_max_inner_size(max_size.map(|(mw, mh)| LogicalSize::new(mw, mh)));
                    }
                    if proxy.pending_resize.is_none() {
                        let size = proxy.window.inner_size();
                        let scale = proxy.window.scale_factor().max(1.0);
                        let cur_lw = (f64::from(size.width) / scale).round() as u32;
                        let cur_lh = (f64::from(size.height) / scale).round() as u32;
                        if cur_lw + 2 < min_w || cur_lh + 2 < min_h {
                            let _ = proxy.window.request_inner_size(LogicalSize::new(
                                cur_lw.max(min_w),
                                cur_lh.max(min_h),
                            ));
                        }
                    }
                }
                proxy.window.request_redraw();
            } else {
                match create_proxy_window(
                    event_loop,
                    slot,
                    #[cfg(target_os = "linux")]
                    &mut self.graphics,
                ) {
                    Ok(mut proxy) => {
                        tracing::info!(
                            window_id = slot.window_id,
                            kind = ?slot.kind,
                            logical_w = slot.logical_width,
                            logical_h = slot.logical_height,
                            min_size = ?proxy.applied_min_size,
                            max_size = ?proxy.applied_max_size,
                            title = %slot.title,
                            "created atlas proxy window"
                        );
                        proxy.overlays = overlays;
                        #[cfg(target_os = "linux")]
                        if sess.shared_tex.is_none()
                            && let Some(g) = self.graphics.as_ref()
                        {
                            sess.shared_tex = Some(SharedAtlasTexture::new(g.device()));
                        }
                        proxy.window.request_redraw();
                        sess.windows.insert(slot.window_id, proxy);
                    }
                    Err(error) => {
                        tracing::warn!(window_id = slot.window_id, %error, "创建单应用代理窗口失败");
                    }
                }
            }
        }

        // Windows / X11 下按父窗口屏幕坐标同步 Menu 浮层定位与大小。
        if !is_wayland {
            let parent_positions: HashMap<u64, (i32, i32)> = sess
                .windows
                .iter()
                .filter(|(_, p)| !p.is_menu)
                .filter_map(|(id, p)| {
                    p.window
                        .outer_position()
                        .ok()
                        .map(|pos| (*id, (pos.x, pos.y)))
                })
                .collect();
            for proxy in sess.windows.values() {
                if proxy.is_menu
                    && let Some(&(px, py)) = parent_positions.get(&proxy.slot.parent_window_id)
                {
                    let scale = proxy.window.scale_factor().max(1.0);
                    let x = px + ((f64::from(proxy.slot.rel_x) * scale).round() as i32);
                    let y = py + ((f64::from(proxy.slot.rel_y) * scale).round() as i32);
                    proxy
                        .window
                        .set_outer_position(winit::dpi::PhysicalPosition::new(x, y));
                    let _ = proxy.window.request_inner_size(LogicalSize::new(
                        proxy.slot.logical_width.max(32),
                        proxy.slot.logical_height.max(24),
                    ));
                }
            }
        }
    }

    pub(crate) fn wake(&mut self, key: &str) {
        let Some(sess) = self.sessions.get_mut(key) else {
            return;
        };
        if let Some((frame_gen, hub_frame)) = sess.client.hub().latest() {
            #[cfg(target_os = "linux")]
            if let (Some(g), Some(shared_tex)) = (self.graphics.as_ref(), sess.shared_tex.as_mut())
                && let Err(error) = shared_tex.sync_frame(g.device(), g.queue(), frame_gen, &hub_frame)
            {
                tracing::debug!(%error, "同步 Linux 图集共享纹理失败");
            }
            #[cfg(windows)]
            if let Err(error) = sess.shared_d3d11.sync_frame(frame_gen, &hub_frame) {
                tracing::debug!(%error, "同步 Windows 图集共享纹理失败");
            }
        }
        for proxy in sess.windows.values() {
            proxy.window.request_redraw();
        }
    }

    pub(crate) fn set_cursor(
        &mut self,
        event_loop: &ActiveEventLoop,
        key: &str,
        shape: AtlasCursorShape,
    ) {
        let Some(sess) = self.sessions.get_mut(key) else {
            return;
        };
        for (&wid, proxy) in &mut sess.windows {
            if wid == shape.window_id
                || proxy
                    .overlays
                    .iter()
                    .any(|o| o.slot.window_id == shape.window_id)
            {
                let target_dims = if let (Some(w), Some(h)) = (shape.width, shape.height) {
                    let scale = (proxy.window.scale_factor()
                        / f64::from(proxy.slot.dpi_scale.max(0.5)))
                    .max(0.5);
                    let limit = f64::from(MAX_CURSOR_SIZE);
                    let eff_scale = scale.min(limit / f64::from(w.max(h).max(1)));
                    [
                        (f64::from(w) * eff_scale).floor().max(1.0) as u32,
                        (f64::from(h) * eff_scale).floor().max(1.0) as u32,
                    ]
                } else {
                    [0, 0]
                };
                let cursor_key = (shape.kind, shape.png_b64.clone(), target_dims);
                if proxy.last_cursor_key.as_ref() == Some(&cursor_key) {
                    return;
                }
                let cursor = build_atlas_cursor(&shape, target_dims, event_loop);
                proxy.window.set_cursor(cursor);
                proxy.last_cursor_key = Some(cursor_key);
                break;
            }
        }
    }

    pub(crate) fn window_event(
        &mut self,
        _event_loop: &ActiveEventLoop,
        window_id: WindowId,
        event: &WindowEvent,
    ) -> bool {
        let mut target_key: Option<String> = None;
        let mut target_wid: Option<u64> = None;
        for (key, sess) in &self.sessions {
            if let Some((&wid, _)) = sess.windows.iter().find(|(_, p)| p.window.id() == window_id) {
                target_key = Some(key.clone());
                target_wid = Some(wid);
                break;
            }
        }
        let (Some(key), Some(wid)) = (target_key, target_wid) else {
            return false;
        };

        let Some(sess) = self.sessions.get_mut(&key) else {
            return true;
        };
        let client = sess.client.clone();

        match event {
            WindowEvent::CloseRequested => {
                if let Some(mut proxy) = sess.windows.remove(&wid) {
                    let (cx, cy) = proxy.cursor_pos.unwrap_or((1.0, 1.0));
                    if let Some((target_id, nx, ny)) = resolve_pointer_target(&proxy, cx, cy, true)
                    {
                        for btn in proxy.held_buttons.drain() {
                            client.send_mouse(target_id, nx, ny, MouseAction::Up, btn);
                        }
                    } else {
                        proxy.held_buttons.clear();
                    }
                    for vk in proxy.held_keys.drain() {
                        client.send_key(proxy.slot.window_id, vk, false);
                    }
                    tracing::info!(window_id = proxy.slot.window_id, "atlas proxy window close requested");
                    client.remove_window(proxy.slot.window_id);
                }
                if sess.windows.is_empty() {
                    self.sessions.remove(&key);
                }
                return true;
            }
            WindowEvent::Focused(true) => {
                if let Some(proxy) = sess.windows.get(&wid)
                    && !proxy.is_menu
                {
                    client.focus_window(proxy.slot.window_id);
                }
            }
            WindowEvent::Focused(false) => {
                if let Some(proxy) = sess.windows.get_mut(&wid) {
                    let (cx, cy) = proxy.cursor_pos.unwrap_or((1.0, 1.0));
                    if let Some((target_id, nx, ny)) = resolve_pointer_target(proxy, cx, cy, true)
                    {
                        for btn in proxy.held_buttons.drain() {
                            client.send_mouse(target_id, nx, ny, MouseAction::Up, btn);
                        }
                    } else {
                        proxy.held_buttons.clear();
                    }
                    proxy.dragging = false;
                    for vk in proxy.held_keys.drain() {
                        client.send_key(wid, vk, false);
                    }
                }
            }
            WindowEvent::Resized(new_size) => {
                if let Some(proxy) = sess.windows.get_mut(&wid) {
                    #[cfg(target_os = "linux")]
                    if let (Some(g), Some(linux)) = (self.graphics.as_ref(), proxy.linux.as_mut())
                        && new_size.width > 0
                        && new_size.height > 0
                    {
                        linux.config.width = new_size.width;
                        linux.config.height = new_size.height;
                        linux.surface.configure(g.device(), &linux.config);
                    }
                    if !proxy.is_menu && new_size.width >= 80 && new_size.height >= 80 {
                        let scale = proxy.window.scale_factor().max(1.0);
                        let raw_lw = (f64::from(new_size.width) / scale).round().max(80.0) as u32;
                        let raw_lh = (f64::from(new_size.height) / scale).round().max(80.0) as u32;
                        let (mut lw, mut lh) = if let Some((min_w, min_h)) = proxy.applied_min_size {
                            (raw_lw.max(min_w), raw_lh.max(min_h))
                        } else {
                            (raw_lw, raw_lh)
                        };
                        if let Some((max_w, max_h)) = proxy.applied_max_size {
                            lw = lw.min(max_w);
                            lh = lh.min(max_h);
                        }
                        // 屏蔽建窗时系统初次推送的 Resized，防止将原本更大的远端窗口强行缩到初始上限。
                        match proxy.last_local_logical {
                            None => {
                                proxy.last_local_logical = Some((lw, lh));
                            }
                            Some(prev) if prev != (lw, lh) => {
                                proxy.last_local_logical = Some((lw, lh));
                                if lw.abs_diff(proxy.slot.logical_width) > 2
                                    || lh.abs_diff(proxy.slot.logical_height) > 2
                                {
                                    proxy.pending_resize =
                                        Some((lw, lh, Instant::now() + RESIZE_DEBOUNCE));
                                }
                            }
                            _ => {}
                        }
                    }
                    proxy.window.request_redraw();
                }
            }
            WindowEvent::CursorMoved { position, .. } => {
                if let Some(proxy) = sess.windows.get_mut(&wid) {
                    let (cx, cy) = (position.x as f32, position.y as f32);
                    proxy.cursor_pos = Some((cx, cy));
                    if proxy.dragging || proxy.last_hover_at.elapsed() >= Duration::from_millis(16) {
                        proxy.last_hover_at = Instant::now();
                        if let Some((target_id, nx, ny)) =
                            resolve_pointer_target(proxy, cx, cy, proxy.dragging)
                        {
                            client.send_mouse(target_id, nx, ny, MouseAction::Move, 0);
                        }
                    }
                }
            }
            WindowEvent::CursorLeft { .. } => {
                if let Some(proxy) = sess.windows.get_mut(&wid) {
                    proxy.cursor_pos = None;
                    if proxy.last_cursor_key.take().is_some() {
                        proxy.window.set_cursor(CursorIcon::Default);
                    }
                    client.send_cursor_leave(proxy.slot.window_id);
                }
            }
            WindowEvent::MouseInput { state, button, .. } => {
                if let Some(proxy) = sess.windows.get_mut(&wid) {
                    let (cx, cy) = proxy.cursor_pos.unwrap_or((1.0, 1.0));
                    let btn = match button {
                        MouseButton::Right => 1,
                        MouseButton::Middle => 2,
                        _ => 0,
                    };
                    match state {
                        ElementState::Pressed => {
                            if let Some((target_id, nx, ny)) =
                                resolve_pointer_target(proxy, cx, cy, false)
                            {
                                proxy.held_buttons.insert(btn);
                                proxy.dragging = true;
                                client.send_mouse(target_id, nx, ny, MouseAction::Down, btn);
                            }
                        }
                        ElementState::Released => {
                            let was_held = proxy.held_buttons.remove(&btn);
                            proxy.dragging = !proxy.held_buttons.is_empty();
                            if was_held
                                && let Some((target_id, nx, ny)) =
                                    resolve_pointer_target(proxy, cx, cy, true)
                            {
                                client.send_mouse(target_id, nx, ny, MouseAction::Up, btn);
                            }
                        }
                    }
                }
            }
            WindowEvent::MouseWheel { delta, .. } => {
                if let Some(proxy) = sess.windows.get(&wid) {
                    let (cx, cy) = proxy.cursor_pos.unwrap_or((1.0, 1.0));
                    if let Some((target_id, nx, ny)) = resolve_pointer_target(proxy, cx, cy, false)
                    {
                        let (dx, dy) = match delta {
                            MouseScrollDelta::LineDelta(x, y) => (*x, *y),
                            MouseScrollDelta::PixelDelta(pos) => {
                                (pos.x as f32 / 40.0, pos.y as f32 / 40.0)
                            }
                        };
                        client.send_scroll(target_id, nx, ny, dx, dy);
                    }
                }
            }
            WindowEvent::KeyboardInput {
                event: key_ev,
                is_synthetic,
                ..
            } => {
                if let Some(vk) = physical_virtual_key(key_ev.physical_key)
                    && let Some(proxy) = sess.windows.get_mut(&wid)
                {
                    let down = key_ev.state == ElementState::Pressed;
                    if *is_synthetic && down {
                        return true;
                    }
                    if down {
                        proxy.held_keys.insert(vk);
                    } else {
                        proxy.held_keys.remove(&vk);
                    }
                    client.send_key(wid, vk, down);
                }
            }
            WindowEvent::Ime(Ime::Commit(text)) => {
                client.send_text_commit(wid, text.clone());
            }
            WindowEvent::RedrawRequested => {
                if let Some((frame_gen, hub_frame)) = sess.client.hub().latest() {
                    #[cfg(target_os = "linux")]
                    if let (Some(g), Some(shared_tex)) =
                        (self.graphics.as_ref(), sess.shared_tex.as_mut())
                    {
                        let _ = shared_tex.sync_frame(g.device(), g.queue(), frame_gen, &hub_frame);
                    }
                    #[cfg(windows)]
                    {
                        let _ = sess.shared_d3d11.sync_frame(frame_gen, &hub_frame);
                    }
                }
                #[cfg(target_os = "linux")]
                let frame_size = sess.shared_tex.as_ref().and_then(|t| t.frame_size());
                #[cfg(windows)]
                let frame_size = sess.shared_d3d11.frame_size();
                // 优先取与当前已解码帧纹理分辨率一致的布局，消除跨分辨率切换时的 1~3 帧 UV 错位抽搐。
                let Some(layout) = frame_size
                    .and_then(|sz| sess.layouts_by_size.get(&sz))
                    .or(sess.layout.as_ref())
                else {
                    return true;
                };
                if let Some(proxy) = sess.windows.get_mut(&wid) {
                    let render_slot = layout.slots.iter().find(|s| s.window_id == wid);
                    #[cfg(target_os = "linux")]
                    if let (Some(g), Some(shared_tex)) =
                        (self.graphics.as_ref(), sess.shared_tex.as_ref())
                    {
                        render_linux_proxy(g, shared_tex, layout, render_slot, proxy);
                    }
                    #[cfg(windows)]
                    {
                        let size = proxy.window.inner_size();
                        if size.width > 0 && size.height > 0 {
                            if let Ok(hwnd) = crate::platform::graphics::window_hwnd(&proxy.window)
                            {
                                let _ = WindowsAtlasTarget::render(
                                    &mut proxy.win_target,
                                    hwnd,
                                    size,
                                    &sess.shared_d3d11,
                                    layout.atlas_width,
                                    layout.atlas_height,
                                    render_slot.unwrap_or(&proxy.slot),
                                );
                            }
                        }
                    }
                }
            }
            _ => {}
        }
        true
    }

    pub(crate) fn about_to_wait(&mut self) -> Option<Instant> {
        let now = Instant::now();
        let mut next_wake: Option<Instant> = None;
        for sess in self.sessions.values_mut() {
            let client = sess.client.clone();
            for proxy in sess.windows.values_mut() {
                if let Some((lw, lh, deadline)) = proxy.pending_resize {
                    if now >= deadline {
                        proxy.pending_resize = None;
                        client.resize_window(proxy.slot.window_id, lw, lh);
                    } else {
                        next_wake = Some(next_wake.map_or(deadline, |old| old.min(deadline)));
                    }
                }
            }
        }
        next_wake
    }

    pub(crate) fn clear(&mut self) {
        self.sessions.clear();
    }
}

fn compute_max_size(slot: &AtlasSlot, min_w: u32, min_h: u32) -> Option<(u32, u32)> {
    if slot.max_logical_width == 0 || slot.max_logical_height == 0 {
        return None;
    }
    let max_w = slot.max_logical_width.max(min_w);
    let max_h = slot.max_logical_height.max(min_h);
    (max_w > min_w || max_h > min_h).then_some((max_w, max_h))
}

/// 当本地平铺桌面管理器拉长或压扁代理窗口时，保持远端内容真实宽高比居中适配，避免垂直或水平拉伸。
fn compute_content_rect(surface_w: f32, surface_h: f32, slot: &AtlasSlot) -> (f32, f32, f32, f32) {
    let sw = surface_w.max(1.0);
    let sh = surface_h.max(1.0);
    let src_w = slot.atlas_w.max(1) as f32;
    let src_h = slot.atlas_h.max(1) as f32;
    let scale = (sw / src_w).min(sh / src_h);
    let fit_w = (src_w * scale).round().max(1.0).min(sw);
    let fit_h = (src_h * scale).round().max(1.0).min(sh);
    if (sw - fit_w).abs() <= 2.0 && (sh - fit_h).abs() <= 2.0 {
        return (0.0, 0.0, sw, sh);
    }
    let x = ((sw - fit_w) * 0.5).floor().max(0.0);
    let y = ((sh - fit_h) * 0.5).floor().max(0.0);
    (x, y, fit_w, fit_h)
}

fn resolve_pointer_target(
    proxy: &AtlasProxyWindow,
    cx: f32,
    cy: f32,
    allow_outside: bool,
) -> Option<(u64, f32, f32)> {
    let size = proxy.window.inner_size();
    let (dst_x, dst_y, dst_w, dst_h) = compute_content_rect(
        size.width.max(1) as f32,
        size.height.max(1) as f32,
        &proxy.slot,
    );
    let sx = dst_w / proxy.slot.logical_width.max(1) as f32;
    let sy = dst_h / proxy.slot.logical_height.max(1) as f32;

    for ov in proxy.overlays.iter().rev() {
        let ox = dst_x + (ov.slot.rel_x as f32) * sx;
        let oy = dst_y + (ov.slot.rel_y as f32) * sy;
        let ow = ((ov.slot.logical_width as f32) * sx).max(1.0);
        let oh = ((ov.slot.logical_height as f32) * sy).max(1.0);
        if cx >= ox && cx <= ox + ow && cy >= oy && cy <= oy + oh {
            return Some((
                ov.slot.window_id,
                ((cx - ox) / ow).clamp(0.0, 1.0),
                ((cy - oy) / oh).clamp(0.0, 1.0),
            ));
        }
    }

    if !allow_outside && (cx < dst_x || cx > dst_x + dst_w || cy < dst_y || cy > dst_y + dst_h) {
        return None;
    }

    Some((
        proxy.slot.window_id,
        ((cx - dst_x) / dst_w).clamp(0.0, 1.0),
        ((cy - dst_y) / dst_h).clamp(0.0, 1.0),
    ))
}

#[cfg(target_os = "linux")]
fn is_wayland_loop(event_loop: &ActiveEventLoop) -> bool {
    use winit::platform::wayland::ActiveEventLoopExtWayland;
    event_loop.is_wayland()
}

#[cfg(not(target_os = "linux"))]
fn is_wayland_loop(_event_loop: &ActiveEventLoop) -> bool {
    false
}

fn decode_window_icon(b64: &str) -> Option<Icon> {
    let bytes = base64::engine::general_purpose::STANDARD.decode(b64).ok()?;
    let img = image::load_from_memory(&bytes).ok()?.into_rgba8();
    let (w, h) = img.dimensions();
    Icon::from_rgba(img.into_raw(), w, h).ok()
}

fn create_proxy_window(
    event_loop: &ActiveEventLoop,
    slot: &AtlasSlot,
    #[cfg(target_os = "linux")] graphics: &mut Option<Graphics>,
) -> anyhow::Result<AtlasProxyWindow> {
    let is_menu = slot.kind == WindowKind::Menu;
    let (min_size, max_size) = if !is_menu {
        let min_w = slot
            .min_logical_width
            .max(80)
            .min(slot.logical_width.max(80));
        let min_h = slot
            .min_logical_height
            .max(60)
            .min(slot.logical_height.max(60));
        let max_size = compute_max_size(slot, min_w, min_h);
        (Some((min_w, min_h)), max_size)
    } else {
        (None, None)
    };
    let (w, h) = if is_menu {
        (slot.logical_width.max(32), slot.logical_height.max(24))
    } else {
        let (min_w, min_h) = min_size.unwrap_or((240, 180));
        // 按远端窗口真实宽高比等比缩放封顶，避免单独 clamp 宽高造成初始拉伸模糊。
        let rw = slot.logical_width.max(min_w).max(240) as f64;
        let rh = slot.logical_height.max(min_h).max(180) as f64;
        let scale = (1600.0 / rw).min(1000.0 / rh).min(1.0);
        (
            ((rw * scale).round() as u32).max(min_w),
            ((rh * scale).round() as u32).max(min_h),
        )
    };
    let mut attrs = WindowAttributes::default()
        .with_title(if slot.title.is_empty() {
            slot.app_name.clone()
        } else {
            slot.title.clone()
        })
        .with_inner_size(LogicalSize::new(w, h))
        .with_decorations(!is_menu)
        .with_active(!is_menu);
    if let Some((min_w, min_h)) = min_size {
        attrs = attrs.with_min_inner_size(LogicalSize::new(min_w, min_h));
    }
    if let Some((max_w, max_h)) = max_size {
        attrs = attrs.with_max_inner_size(LogicalSize::new(max_w, max_h));
    }
    if is_menu {
        attrs = attrs
            .with_window_level(WindowLevel::AlwaysOnTop)
            .with_resizable(false);
        if slot.rel_x != 0 || slot.rel_y != 0 {
            attrs = attrs.with_position(LogicalPosition::new(slot.rel_x, slot.rel_y));
        }
    }
    let mut icon_loaded = false;
    if !is_menu
        && let Some(b64) = slot.icon_png_b64.as_deref()
        && let Some(icon) = decode_window_icon(b64)
    {
        attrs = attrs.with_window_icon(Some(icon));
        icon_loaded = true;
    }

    #[cfg(target_os = "linux")]
    let attrs = crate::ui::branding::with_linux_app_id(attrs);

    let window = Arc::new(event_loop.create_window(attrs)?);
    // 与普通观看窗口保持一致：禁止代理窗接入主控端 IME，避免 Shift 触发本机输入法或吞键卡死。
    window.set_ime_allowed(false);

    #[cfg(windows)]
    configure_windows_proxy_hwnd(&window, slot, is_menu);

    #[cfg(target_os = "linux")]
    let linux = {
        if graphics.is_none() {
            *graphics = Some(crate::ui::gfx::create_device(event_loop, &window)?);
        }
        let g = graphics.as_ref().unwrap();
        let (surface, config) = g.create_atlas_surface(&window)?;
        let renderer = AtlasWindowRenderer::new(g.device(), config.format);
        Some(LinuxSurface {
            surface,
            config,
            renderer,
        })
    };

    Ok(AtlasProxyWindow {
        window,
        slot: slot.clone(),
        is_menu,
        overlays: Vec::new(),
        cursor_pos: None,
        last_hover_at: Instant::now() - Duration::from_secs(1),
        dragging: false,
        last_cursor_key: None,
        applied_min_size: min_size,
        applied_max_size: max_size,
        held_keys: HashSet::new(),
        held_buttons: HashSet::new(),
        pending_resize: None,
        last_local_logical: None,
        icon_loaded,
        #[cfg(target_os = "linux")]
        linux,
        #[cfg(windows)]
        win_target: None,
    })
}

fn build_atlas_cursor(
    shape: &AtlasCursorShape,
    dimensions: [u32; 2],
    event_loop: &ActiveEventLoop,
) -> Cursor {
    if let (Some(b64), Some(src_w), Some(src_h), Some(hotspot)) = (
        shape.png_b64.as_deref(),
        shape.width,
        shape.height,
        shape.hotspot,
    ) && dimensions[0] > 0
        && dimensions[1] > 0
        && let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(b64)
        && let Some(rgba) = decode_png_cursor(&bytes, src_w, src_h)
    {
        let pixels = scale_cursor_rgba(&rgba, dimensions);
        let hx = ((u64::from(hotspot[0]) * u64::from(dimensions[0]))
            / u64::from(src_w.max(1)))
        .min(u64::from(dimensions[0] - 1)) as u16;
        let hy = ((u64::from(hotspot[1]) * u64::from(dimensions[1]))
            / u64::from(src_h.max(1)))
        .min(u64::from(dimensions[1] - 1)) as u16;
        if let (Ok(cw), Ok(ch)) = (u16::try_from(dimensions[0]), u16::try_from(dimensions[1]))
            && let Ok(source) = CustomCursor::from_rgba(pixels, cw, ch, hx, hy)
        {
            return event_loop.create_custom_cursor(source).into();
        }
    }
    map_win32_cursor_icon(shape.kind).into()
}

fn decode_png_cursor(bytes: &[u8], expected_w: u32, expected_h: u32) -> Option<image::RgbaImage> {
    let mut reader =
        image::ImageReader::with_format(std::io::Cursor::new(bytes), image::ImageFormat::Png);
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(2048);
    limits.max_image_height = Some(2048);
    limits.max_alloc = Some(32 * 1024 * 1024);
    reader.limits(limits);
    let img = reader.decode().ok()?.into_rgba8();
    (img.width() == expected_w && img.height() == expected_h).then_some(img)
}

fn scale_cursor_rgba(image: &image::RgbaImage, dimensions: [u32; 2]) -> Vec<u8> {
    if [image.width(), image.height()] == dimensions {
        return image.as_raw().clone();
    }
    let premultiplied = image::Rgba32FImage::from_fn(image.width(), image.height(), |x, y| {
        let p = image.get_pixel(x, y);
        let a = f32::from(p[3]) / 255.0;
        image::Rgba([
            f32::from(p[0]) / 255.0 * a,
            f32::from(p[1]) / 255.0 * a,
            f32::from(p[2]) / 255.0 * a,
            a,
        ])
    });
    let resized = image::imageops::resize(
        &premultiplied,
        dimensions[0],
        dimensions[1],
        image::imageops::FilterType::Triangle,
    );
    let mut pixels = Vec::with_capacity(resized.len());
    for p in resized.pixels() {
        let alpha = (p[3] * 255.0).round().clamp(0.0, 255.0) as u8;
        for c in &p.0[..3] {
            pixels.push(if alpha == 0 {
                0
            } else {
                (c / p[3] * 255.0).round().clamp(0.0, 255.0) as u8
            });
        }
        pixels.push(alpha);
    }
    pixels
}

fn map_win32_cursor_icon(kind: i32) -> CursorIcon {
    match kind {
        32513 => CursorIcon::Text,
        32514 => CursorIcon::Wait,
        32515 => CursorIcon::Crosshair,
        32642 => CursorIcon::NwseResize,
        32643 => CursorIcon::NeswResize,
        32644 => CursorIcon::EwResize,
        32645 => CursorIcon::NsResize,
        32646 => CursorIcon::Move,
        32648 => CursorIcon::NotAllowed,
        32649 => CursorIcon::Pointer,
        32650 => CursorIcon::Progress,
        32651 => CursorIcon::Help,
        _ => CursorIcon::Default,
    }
}

#[cfg(windows)]
fn configure_windows_proxy_hwnd(window: &Window, slot: &AtlasSlot, is_menu: bool) {
    use windows::Win32::Foundation::PROPERTYKEY;
    use windows::Win32::System::Com::StructuredStorage::{
        PROPVAR_CHANGE_FLAGS, PROPVARIANT, PropVariantChangeType,
    };
    use windows::Win32::System::Variant::VT_LPWSTR;
    use windows::Win32::UI::Shell::PropertiesSystem::{IPropertyStore, SHGetPropertyStoreForWindow};
    use windows::Win32::UI::WindowsAndMessaging::{
        GWL_EXSTYLE, GetWindowLongW, SetWindowLongW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
    };

    let Ok(hwnd) = crate::platform::graphics::window_hwnd(window) else {
        return;
    };
    if is_menu {
        unsafe {
            let ex = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
            SetWindowLongW(
                hwnd,
                GWL_EXSTYLE,
                (ex | WS_EX_TOOLWINDOW.0 | WS_EX_NOACTIVATE.0) as i32,
            );
        }
        return;
    }

    // 为不同远端进程分配独立 AUMID，使任务栏按远端应用分窗显示。
    const PKEY_AUMID: PROPERTYKEY = PROPERTYKEY {
        fmtid: windows::core::GUID::from_u128(0x9f4c2855_9f79_4b39_a8d0_e1d42de1d5f3),
        pid: 5,
    };
    let aumid = format!("OpenUUYC.App.{}", slot.pid);
    unsafe {
        if let Ok(store) = SHGetPropertyStoreForWindow::<IPropertyStore>(hwnd) {
            let text = PROPVARIANT::from(aumid.as_str());
            let mut value = PROPVARIANT::default();
            if PropVariantChangeType(&mut value, &text, PROPVAR_CHANGE_FLAGS(0), VT_LPWSTR).is_ok()
                && store.SetValue(&PKEY_AUMID, &value).is_ok()
            {
                let _ = store.Commit();
            }
        }
    }
}

#[cfg(target_os = "linux")]
fn render_linux_proxy(
    graphics: &Graphics,
    shared_tex: &SharedAtlasTexture,
    layout: &AtlasLayout,
    render_slot: Option<&AtlasSlot>,
    proxy: &mut AtlasProxyWindow,
) {
    let slot = render_slot.unwrap_or(&proxy.slot);
    let Some(linux) = proxy.linux.as_mut() else {
        return;
    };
    if linux.config.width == 0 || linux.config.height == 0 {
        return;
    }
    let frame = match linux.surface.get_current_texture() {
        wgpu::CurrentSurfaceTexture::Success(frame) | wgpu::CurrentSurfaceTexture::Suboptimal(frame) => {
            frame
        }
        wgpu::CurrentSurfaceTexture::Outdated | wgpu::CurrentSurfaceTexture::Lost => {
            linux.surface.configure(graphics.device(), &linux.config);
            proxy.window.request_redraw();
            return;
        }
        _ => return,
    };

    let aw = layout.atlas_width.max(1) as f32;
    let ah = layout.atlas_height.max(1) as f32;
    let main_uv = [
        slot.atlas_x as f32 / aw,
        slot.atlas_y as f32 / ah,
        slot.atlas_w as f32 / aw,
        slot.atlas_h as f32 / ah,
    ];
    let (dst_x, dst_y, dst_w, dst_h) = compute_content_rect(
        linux.config.width as f32,
        linux.config.height as f32,
        slot,
    );
    let main_placement = VideoPlacement {
        x: dst_x,
        y: dst_y,
        width: dst_w,
        height: dst_h,
        rotation: 0,
    };
    let sx = dst_w / slot.logical_width.max(1) as f32;
    let sy = dst_h / slot.logical_height.max(1) as f32;
    let overlays: Vec<(VideoPlacement, [f32; 4], f32)> = proxy
        .overlays
        .iter()
        .filter_map(|ov| {
            // 新弹出的浮层尚未包含在当前帧对应的布局中时跳过，防止跨帧 UV 采样到旧内容或空白黑块。
            let ov_slot = layout
                .slots
                .iter()
                .find(|s| s.window_id == ov.slot.window_id)?;
            let ox = dst_x + (ov_slot.rel_x as f32) * sx;
            let oy = dst_y + (ov_slot.rel_y as f32) * sy;
            let ow = ((ov_slot.logical_width as f32) * sx).max(1.0);
            let oh = ((ov_slot.logical_height as f32) * sy).max(1.0);
            let radius_px = if ov_slot.corner_radius > 0 {
                (f32::from(ov_slot.corner_radius) / ov_slot.dpi_scale.max(0.5)) * sx.min(sy)
            } else {
                0.0
            };
            Some((
                VideoPlacement {
                    x: ox,
                    y: oy,
                    width: ow,
                    height: oh,
                    rotation: 0,
                },
                [
                    ov_slot.atlas_x as f32 / aw,
                    ov_slot.atlas_y as f32 / ah,
                    ov_slot.atlas_w as f32 / aw,
                    ov_slot.atlas_h as f32 / ah,
                ],
                radius_px,
            ))
        })
        .collect();

    let view = frame
        .texture
        .create_view(&wgpu::TextureViewDescriptor::default());
    let mut encoder = graphics
        .device()
        .create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("openuuyc-atlas-window"),
        });
    {
        let mut pass = encoder
            .begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("openuuyc-atlas-window"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            })
            .forget_lifetime();
        linux.renderer.draw(
            graphics.device(),
            graphics.queue(),
            &mut pass,
            shared_tex,
            (linux.config.width, linux.config.height),
            main_placement,
            main_uv,
            &overlays,
        );
    }
    graphics.queue().submit(Some(encoder.finish()));
    graphics.queue().present(frame);
    let _ = graphics.device().poll(wgpu::PollType::Poll);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_slot(atlas_w: u32, atlas_h: u32) -> AtlasSlot {
        AtlasSlot {
            window_id: 1,
            parent_window_id: 0,
            pid: 100,
            kind: WindowKind::Main,
            app_name: "explorer.exe".into(),
            title: "Files".into(),
            atlas_x: 0,
            atlas_y: 0,
            atlas_w,
            atlas_h,
            logical_width: atlas_w,
            logical_height: atlas_h,
            min_logical_width: 200,
            min_logical_height: 150,
            max_logical_width: 1920,
            max_logical_height: 1032,
            dpi_scale: 1.0,
            rel_x: 0,
            rel_y: 0,
            corner_radius: 0,
            icon_png_b64: None,
        }
    }

    #[test]
    fn compute_content_rect_snaps_within_two_pixels() {
        let slot = sample_slot(1000, 800);
        assert_eq!(
            compute_content_rect(1001.0, 800.0, &slot),
            (0.0, 0.0, 1001.0, 800.0)
        );
    }

    #[test]
    fn compute_content_rect_letterboxes_tall_niri_surface() {
        let slot = sample_slot(1000, 800);
        let (x, y, w, h) = compute_content_rect(1000.0, 1400.0, &slot);
        assert_eq!((x, y, w, h), (0.0, 300.0, 1000.0, 800.0));
    }

    #[test]
    fn compute_content_rect_pillarboxes_narrow_surface() {
        let slot = sample_slot(1200, 800);
        let (x, y, w, h) = compute_content_rect(900.0, 800.0, &slot);
        assert_eq!((x, y, w, h), (0.0, 100.0, 900.0, 600.0));
    }
}
