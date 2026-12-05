//! 单应用窗口模式的 Win32 窗口级输入注入（悬停直达、光标完整采样、按键防卡死、最小尺寸探测）。
use super::catalog;
use crate::features::window_atlas::AtlasBridge;
use crate::platform::windows::cursor_shape::Sampler;
use crate::protocol::window_atlas::{AtlasCursorShape, ClientMessage, HostMessage, MouseAction};
use std::collections::HashSet;
use std::sync::Arc;
use std::sync::mpsc::{self, SyncSender};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use tokio::sync::mpsc::UnboundedSender;
use windows::Win32::Foundation::{HWND, LPARAM, POINT, RECT, WPARAM};
use windows::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYBD_EVENT_FLAGS,
    KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_UNICODE, MOUSEEVENTF_ABSOLUTE,
    MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN,
    MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP,
    MOUSEEVENTF_VIRTUALDESK, MOUSEEVENTF_WHEEL, MOUSEINPUT, SendInput,
};
use windows::Win32::UI::WindowsAndMessaging::{
    BringWindowToTop, GA_PARENT, GA_ROOT, GA_ROOTOWNER, GWL_STYLE, GetAncestor,
    GetForegroundWindow, GetSystemMetrics, GetWindowLongW, GetWindowRect,
    GetWindowThreadProcessId, HWND_NOTOPMOST, HWND_TOP, HWND_TOPMOST, HTBOTTOMRIGHT, HTCAPTION,
    HTLEFT, HTTRANSPARENT, IsIconic, IsWindow, IsZoomed, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN,
    SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, SMTO_ABORTIFHUNG, SMTO_BLOCK, SW_RESTORE, SWP_NOACTIVATE,
    SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SendMessageTimeoutW, SetForegroundWindow, SetWindowPos,
    ShowWindow, WM_NCHITTEST, WS_POPUP, WindowFromPoint,
};

enum InputCmd {
    Message(ClientMessage),
    Shutdown,
}

pub(crate) struct WindowInputActor {
    tx: SyncSender<InputCmd>,
    thread: Option<JoinHandle<()>>,
}

impl WindowInputActor {
    pub(crate) fn spawn(bridge: Arc<AtlasBridge>, host_tx: UnboundedSender<HostMessage>) -> Self {
        let (tx, rx) = mpsc::sync_channel::<InputCmd>(256);
        let thread = std::thread::Builder::new()
            .name("window-atlas-input".into())
            .spawn(move || worker_loop(rx, bridge, host_tx))
            .ok();
        Self { tx, thread }
    }

    pub(crate) fn send(&self, msg: ClientMessage) {
        let _ = self.tx.try_send(InputCmd::Message(msg));
    }
}

impl Drop for WindowInputActor {
    fn drop(&mut self) {
        let _ = self.tx.try_send(InputCmd::Shutdown);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn emit_cursor_shape(
    active_hover: Option<u64>,
    sampler: &mut Sampler,
    last_cursor: &mut Option<(u64, i32, Option<String>)>,
    host_tx: &UnboundedSender<HostMessage>,
) {
    let Some(window_id) = active_hover else {
        return;
    };
    let Ok(snap) = sampler.sample() else {
        return;
    };
    let (kind, width, height, hotspot, png_b64) = if let Some(img) = snap.image {
        let png = (!img.png.is_empty()).then_some(img.png);
        (
            img.kind,
            Some(img.width),
            Some(img.height),
            Some(img.hotspot),
            png,
        )
    } else {
        (0, None, None, None, None)
    };
    if last_cursor
        .as_ref()
        .is_some_and(|(id, k, p)| *id == window_id && *k == kind && *p == png_b64)
    {
        return;
    }
    *last_cursor = Some((window_id, kind, png_b64.clone()));
    let _ = host_tx.send(HostMessage::CursorShape(AtlasCursorShape {
        window_id,
        kind,
        width,
        height,
        hotspot,
        png_b64,
    }));
}

fn worker_loop(
    rx: mpsc::Receiver<InputCmd>,
    bridge: Arc<AtlasBridge>,
    host_tx: UnboundedSender<HostMessage>,
) {
    let mut button_down = false;
    let mut drag_suppressed = false;
    let mut drag_origin_bounds: Option<RECT> = None;
    let mut last_hover = Instant::now() - Duration::from_secs(1);
    let mut active_hover: Option<u64> = None;
    let mut cursor_sampler = Sampler::default();
    let mut last_cursor: Option<(u64, i32, Option<String>)> = None;
    let mut pressed_keys: HashSet<u16> = HashSet::new();
    let mut pressed_buttons: HashSet<u8> = HashSet::new();

    loop {
        let wait = if active_hover.is_some() {
            Duration::from_millis(16)
        } else {
            Duration::from_millis(40)
        };
        match rx.recv_timeout(wait) {
            Ok(InputCmd::Shutdown) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
            Ok(InputCmd::Message(msg)) => {
                handle_message(
                    msg,
                    &bridge,
                    &mut button_down,
                    &mut drag_suppressed,
                    &mut drag_origin_bounds,
                    &mut last_hover,
                    &mut active_hover,
                    &mut last_cursor,
                    &mut pressed_keys,
                    &mut pressed_buttons,
                );
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
        emit_cursor_shape(active_hover, &mut cursor_sampler, &mut last_cursor, &host_tx);
    }

    // 通道关闭或会话结束时补全全部残留按下键与鼠标键的 UP，防止宿主机卡键/卡拖拽。
    for vk in pressed_keys.drain() {
        send_key(vk, false);
    }
    for btn in pressed_buttons.drain() {
        send_mouse_button_only(mouse_up_flag(btn));
    }
}

fn resolve_hwnd(window_id: u64) -> Option<HWND> {
    if window_id == 0 {
        return None;
    }
    let hwnd = catalog::id_to_hwnd(window_id);
    if unsafe { IsWindow(Some(hwnd)).as_bool() } {
        Some(hwnd)
    } else {
        None
    }
}

fn is_popup_hwnd(hwnd: HWND) -> bool {
    let class = catalog::window_class_name(hwnd);
    if class == "#32768" || class.contains("Menu") || class.contains("Popup") {
        return true;
    }
    let style = unsafe { GetWindowLongW(hwnd, GWL_STYLE) as u32 };
    (style & WS_POPUP.0) != 0 && catalog::window_title(hwnd).is_empty()
}

fn effective_window_bounds(hwnd: HWND, window_id: u64, bridge: &AtlasBridge) -> Option<(RECT, RECT)> {
    let (mut vis, win) = catalog::visible_window_bounds(hwnd)?;
    if let Some((tl, tt, tr, tb)) = bridge.popup_inset(window_id) {
        let w = vis.right - vis.left;
        let h = vis.bottom - vis.top;
        if tl + tr <= (w - 2).max(0) && tt + tb <= (h - 2).max(0) {
            vis.left += tl;
            vis.top += tt;
            vis.right -= tr;
            vis.bottom -= tb;
        }
    }
    Some((vis, win))
}

fn activate_window(hwnd: HWND, is_popup: bool) {
    if is_popup {
        return;
    }
    unsafe {
        if IsIconic(hwnd).as_bool() {
            let _ = ShowWindow(hwnd, SW_RESTORE);
        }
        let fg = GetForegroundWindow();
        if fg != hwnd {
            // 跨线程挂载输入队列，确保前台切换和 Z-order 提升不被 Windows 前台锁拦截。
            let cur_tid = GetCurrentThreadId();
            let fg_tid = if !fg.0.is_null() {
                GetWindowThreadProcessId(fg, None)
            } else {
                0
            };
            let target_tid = GetWindowThreadProcessId(hwnd, None);
            let attach_fg = fg_tid != 0
                && fg_tid != cur_tid
                && AttachThreadInput(cur_tid, fg_tid, true).as_bool();
            let attach_target = target_tid != 0
                && target_tid != cur_tid
                && target_tid != fg_tid
                && AttachThreadInput(cur_tid, target_tid, true).as_bool();
            let _ = BringWindowToTop(hwnd);
            let _ = SetWindowPos(
                hwnd,
                Some(HWND_TOP),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE,
            );
            let _ = SetForegroundWindow(hwnd);
            if attach_target {
                let _ = AttachThreadInput(cur_tid, target_tid, false);
            }
            if attach_fg {
                let _ = AttachThreadInput(cur_tid, fg_tid, false);
            }
        }
    }
}

/// 若点击点当前被宿主机其他窗口遮挡，通过瞬时 TOPMOST/NOTOPMOST 复位把目标窗口拉到最前。
fn ensure_point_not_occluded(hwnd: HWND, px: i32, py: i32) {
    unsafe {
        let hit = WindowFromPoint(POINT { x: px, y: py });
        if !hit.0.is_null() {
            let root = GetAncestor(hit, GA_ROOT);
            let owner = GetAncestor(hit, GA_ROOTOWNER);
            if root == hwnd || owner == hwnd {
                return;
            }
        }
        let _ = SetWindowPos(
            hwnd,
            Some(HWND_TOPMOST),
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
        );
        let _ = SetWindowPos(
            hwnd,
            Some(HWND_NOTOPMOST),
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
        );
        let _ = BringWindowToTop(hwnd);
    }
}

fn query_nchittest(target: HWND, packed: LPARAM) -> Option<i32> {
    let mut result: usize = 0;
    let ok = unsafe {
        SendMessageTimeoutW(
            target,
            WM_NCHITTEST,
            WPARAM(0),
            packed,
            SMTO_ABORTIFHUNG | SMTO_BLOCK,
            25,
            Some(&mut result),
        )
    };
    (ok.0 != 0).then_some(result as isize as i32)
}

/// 探测点击点是否落在远端窗口标题栏或拖拽缩放边框上（防止代理窗里拖动标题栏误拖飞宿主机窗口）。
fn is_nonclient_drag_hit(hwnd: HWND, px: i32, py: i32) -> bool {
    let packed = ((px as i16 as u16 as usize) | ((py as i16 as u16 as usize) << 16)) as isize;
    let lparam = LPARAM(packed);
    // Windows Terminal 等 XAML Islands / UWP 顶层窗口会对整个内部区域返回 HTCAPTION，
    // 真实输入命中由子 HWND（如 DesktopWindowContentBridge / InputSite）返回 HTCLIENT 承接。
    let hit = unsafe { WindowFromPoint(POINT { x: px, y: py }) };
    let belongs_to_target = !hit.0.is_null()
        && unsafe {
            hit == hwnd
                || GetAncestor(hit, GA_ROOT) == hwnd
                || GetAncestor(hit, GA_ROOTOWNER) == hwnd
        };
    let start = if belongs_to_target { hit } else { hwnd };
    let root = unsafe { GetAncestor(start, GA_ROOT) };
    let stop_at = if root.0.is_null() { hwnd } else { root };

    let mut cur = start;
    for _ in 0..16 {
        let Some(code) = query_nchittest(cur, lparam) else {
            return false;
        };
        if code == HTTRANSPARENT as i32 {
            if cur == stop_at {
                return false;
            }
            let parent = unsafe { GetAncestor(cur, GA_PARENT) };
            if parent.0.is_null() || parent == cur {
                return false;
            }
            cur = parent;
            continue;
        }
        let is_drag =
            code == HTCAPTION as i32 || (HTLEFT as i32..=HTBOTTOMRIGHT as i32).contains(&code);
        if is_drag {
            tracing::debug!(
                hwnd = hwnd.0 as usize,
                hit_hwnd = cur.0 as usize,
                code,
                px,
                py,
                "拦截远端窗口非客户区拖拽点击"
            );
        }
        return is_drag;
    }
    false
}

fn bounds_to_screen_point(bounds: RECT, nx: f32, ny: f32) -> (i32, i32) {
    let bw = (bounds.right - bounds.left).max(2);
    let bh = (bounds.bottom - bounds.top).max(2);
    let px = bounds.left + ((nx.clamp(0.0, 1.0) * (bw as f32)).round() as i32).clamp(1, bw - 2);
    let py = bounds.top + ((ny.clamp(0.0, 1.0) * (bh as f32)).round() as i32).clamp(1, bh - 2);
    (px, py)
}

fn point_in_work_area(hwnd: HWND, px: i32, py: i32) -> bool {
    catalog::window_work_area(hwnd).is_some_and(|work| {
        px >= work.left && px < work.right && py >= work.top && py < work.bottom
    })
}

fn is_point_targeting_window(hwnd: HWND, px: i32, py: i32) -> bool {
    unsafe {
        let hit = WindowFromPoint(POINT { x: px, y: py });
        if hit.0.is_null() {
            return false;
        }
        let root = GetAncestor(hit, GA_ROOT);
        let owner = GetAncestor(hit, GA_ROOTOWNER);
        if root == hwnd || owner == hwnd {
            return true;
        }
        let mut target_pid = 0u32;
        let mut hit_pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut target_pid));
        GetWindowThreadProcessId(hit, Some(&mut hit_pid));
        target_pid != 0 && target_pid == hit_pid
    }
}

fn normalized_to_virtual_desktop(px: i32, py: i32) -> (i32, i32) {
    unsafe {
        let vx = GetSystemMetrics(SM_XVIRTUALSCREEN);
        let vy = GetSystemMetrics(SM_YVIRTUALSCREEN);
        let vw = GetSystemMetrics(SM_CXVIRTUALSCREEN).max(1);
        let vh = GetSystemMetrics(SM_CYVIRTUALSCREEN).max(1);
        let abs_x = (((px - vx) as f64) * 65535.0 / (vw - 1).max(1) as f64).round() as i32;
        let abs_y = (((py - vy) as f64) * 65535.0 / (vh - 1).max(1) as f64).round() as i32;
        (abs_x.clamp(0, 65535), abs_y.clamp(0, 65535))
    }
}

fn mouse_down_flag(button: u8) -> windows::Win32::UI::Input::KeyboardAndMouse::MOUSE_EVENT_FLAGS {
    match button {
        1 => MOUSEEVENTF_RIGHTDOWN,
        2 => MOUSEEVENTF_MIDDLEDOWN,
        _ => MOUSEEVENTF_LEFTDOWN,
    }
}

fn mouse_up_flag(button: u8) -> windows::Win32::UI::Input::KeyboardAndMouse::MOUSE_EVENT_FLAGS {
    match button {
        1 => MOUSEEVENTF_RIGHTUP,
        2 => MOUSEEVENTF_MIDDLEUP,
        _ => MOUSEEVENTF_LEFTUP,
    }
}

fn send_mouse_button_only(flags: windows::Win32::UI::Input::KeyboardAndMouse::MOUSE_EVENT_FLAGS) {
    let input = INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx: 0,
                dy: 0,
                mouseData: 0,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    };
    unsafe {
        let _ = SendInput(&[input], std::mem::size_of::<INPUT>() as i32);
    }
}

fn send_mouse(
    px: i32,
    py: i32,
    flags: windows::Win32::UI::Input::KeyboardAndMouse::MOUSE_EVENT_FLAGS,
    mouse_data: u32,
) {
    let (dx, dy) = normalized_to_virtual_desktop(px, py);
    let input = INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx,
                dy,
                mouseData: mouse_data,
                dwFlags: flags | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    };
    unsafe {
        let _ = SendInput(&[input], std::mem::size_of::<INPUT>() as i32);
    }
}

fn send_key(vk: u16, down: bool) {
    let scan = crate::platform::windows::input::keyboard::scan_code(vk);
    let mut flags = if down {
        KEYBD_EVENT_FLAGS(0)
    } else {
        KEYEVENTF_KEYUP
    };
    if scan & 0xff00 == 0xe000 {
        flags |= KEYEVENTF_EXTENDEDKEY;
    }
    let input = INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: windows::Win32::UI::Input::KeyboardAndMouse::VIRTUAL_KEY(vk),
                wScan: scan & 0xff,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    };
    unsafe {
        let _ = SendInput(&[input], std::mem::size_of::<INPUT>() as i32);
    }
}

fn send_unicode_text(text: &str) {
    let mut inputs = Vec::new();
    for unit in text.encode_utf16() {
        inputs.push(INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: Default::default(),
                    wScan: unit,
                    dwFlags: KEYEVENTF_UNICODE,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        });
        inputs.push(INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: Default::default(),
                    wScan: unit,
                    dwFlags: KEYEVENTF_UNICODE | KEYEVENTF_KEYUP,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        });
    }
    if !inputs.is_empty() {
        unsafe {
            let _ = SendInput(&inputs, std::mem::size_of::<INPUT>() as i32);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_message(
    msg: ClientMessage,
    bridge: &AtlasBridge,
    button_down: &mut bool,
    drag_suppressed: &mut bool,
    drag_origin_bounds: &mut Option<RECT>,
    last_hover: &mut Instant,
    active_hover: &mut Option<u64>,
    last_cursor: &mut Option<(u64, i32, Option<String>)>,
    pressed_keys: &mut HashSet<u16>,
    pressed_buttons: &mut HashSet<u8>,
) {
    match msg {
        ClientMessage::CursorLeave { window_id } => {
            if *active_hover == Some(window_id) {
                *active_hover = None;
                *last_cursor = None;
            }
        }
        ClientMessage::Mouse {
            window_id,
            nx,
            ny,
            action,
            button,
        } => {
            // 菜单或弹窗可能在按下瞬间自动关闭，Up 必须脱离 HWND 解析保证清理与松键。
            if action == MouseAction::Up {
                let was_suppressed = *drag_suppressed;
                *drag_suppressed = false;
                *button_down = false;
                pressed_buttons.remove(&button);
                let origin = drag_origin_bounds.take();
                if was_suppressed {
                    return;
                }
                let flag = mouse_up_flag(button);
                if let Some(hwnd) = resolve_hwnd(window_id)
                    && let Some(bounds) = origin
                        .or_else(|| effective_window_bounds(hwnd, window_id, bridge).map(|(b, _)| b))
                {
                    let (px, py) = bounds_to_screen_point(bounds, nx, ny);
                    send_mouse(px, py, flag, 0);
                } else {
                    send_mouse_button_only(flag);
                }
                bridge.mark_window_activity(window_id);
                bridge.request_wake();
                return;
            }

            let Some(hwnd) = resolve_hwnd(window_id) else {
                return;
            };
            let popup = is_popup_hwnd(hwnd);

            match action {
                MouseAction::Move => {
                    if *drag_suppressed {
                        return;
                    }
                    // 拖拽期间冻结按下时刻的窗口矩形作为映射基准，防止自绘拖拽与坐标投影形成反馈发散。
                    let bounds = if *button_down {
                        drag_origin_bounds
                            .or_else(|| {
                                effective_window_bounds(hwnd, window_id, bridge).map(|(b, _)| b)
                            })
                    } else {
                        effective_window_bounds(hwnd, window_id, bridge).map(|(b, _)| b)
                    };
                    let Some(bounds) = bounds else {
                        return;
                    };
                    let (px, py) = bounds_to_screen_point(bounds, nx, ny);
                    if *button_down {
                        send_mouse(px, py, MOUSEEVENTF_MOVE, 0);
                        *active_hover = Some(window_id);
                    } else if last_hover.elapsed() >= Duration::from_millis(16)
                        && point_in_work_area(hwnd, px, py)
                        && (popup || is_point_targeting_window(hwnd, px, py))
                    {
                        // 仅当目标窗口当前可见且未被宿主机其他窗口遮挡时移动指针，停留不回弹以保留 hover 与真实指针形状。
                        *last_hover = Instant::now();
                        send_mouse(px, py, MOUSEEVENTF_MOVE, 0);
                        *active_hover = Some(window_id);
                    }
                }
                MouseAction::Down => {
                    let Some((mut bounds, _)) = effective_window_bounds(hwnd, window_id, bridge)
                    else {
                        return;
                    };
                    let (mut px, mut py) = bounds_to_screen_point(bounds, nx, ny);
                    if !popup
                        && !point_in_work_area(hwnd, px, py)
                        && catalog::ensure_window_on_screen(hwnd)
                        && let Some((updated, _)) = effective_window_bounds(hwnd, window_id, bridge)
                    {
                        bounds = updated;
                        (px, py) = bounds_to_screen_point(bounds, nx, ny);
                    }
                    activate_window(hwnd, popup);
                    if !popup {
                        ensure_point_not_occluded(hwnd, px, py);
                    }
                    // 左键点击远端非客户区标题栏或缩放边框时拦截，避免在宿主机桌面把窗口拖飞并弄乱映射。
                    if button == 0 && !popup && is_nonclient_drag_hit(hwnd, px, py) {
                        *drag_suppressed = true;
                        *button_down = false;
                        *drag_origin_bounds = None;
                        bridge.request_wake();
                        return;
                    }
                    *drag_suppressed = false;
                    *button_down = true;
                    pressed_buttons.insert(button);
                    *drag_origin_bounds = Some(bounds);
                    *active_hover = Some(window_id);
                    send_mouse(px, py, MOUSEEVENTF_MOVE, 0);
                    std::thread::sleep(Duration::from_millis(6));
                    send_mouse(px, py, mouse_down_flag(button), 0);
                    bridge.mark_window_activity(window_id);
                    bridge.request_wake();
                }
                MouseAction::Up => unreachable!(),
            }
        }
        ClientMessage::Scroll {
            window_id,
            nx,
            ny,
            delta_x,
            delta_y,
        } => {
            let Some(hwnd) = resolve_hwnd(window_id) else {
                return;
            };
            let popup = is_popup_hwnd(hwnd);
            let Some((mut bounds, _)) = effective_window_bounds(hwnd, window_id, bridge) else {
                return;
            };
            let (mut px, mut py) = bounds_to_screen_point(bounds, nx, ny);
            if !popup
                && !point_in_work_area(hwnd, px, py)
                && catalog::ensure_window_on_screen(hwnd)
                && let Some((updated, _)) = effective_window_bounds(hwnd, window_id, bridge)
            {
                bounds = updated;
                (px, py) = bounds_to_screen_point(bounds, nx, ny);
            }
            if !popup {
                activate_window(hwnd, false);
                ensure_point_not_occluded(hwnd, px, py);
            }
            *active_hover = Some(window_id);
            send_mouse(px, py, MOUSEEVENTF_MOVE, 0);
            if delta_y.abs() > 0.001 {
                let amount = (delta_y * 120.0).round() as i32;
                send_mouse(px, py, MOUSEEVENTF_WHEEL, amount as u32);
            }
            if delta_x.abs() > 0.001 {
                let amount = (delta_x * 120.0).round() as i32;
                send_mouse(px, py, MOUSEEVENTF_HWHEEL, amount as u32);
            }
            bridge.mark_window_activity(window_id);
        }
        ClientMessage::Key {
            window_id,
            vk,
            down,
        } => {
            let Some(hwnd) = resolve_hwnd(window_id) else {
                return;
            };
            if down {
                pressed_keys.insert(vk);
            } else {
                pressed_keys.remove(&vk);
            }
            activate_window(hwnd, is_popup_hwnd(hwnd));
            send_key(vk, down);
            bridge.mark_window_activity(window_id);
            bridge.request_wake();
        }
        ClientMessage::TextCommit { window_id, text } => {
            if text.is_empty() {
                return;
            }
            let Some(hwnd) = resolve_hwnd(window_id) else {
                return;
            };
            activate_window(hwnd, is_popup_hwnd(hwnd));
            send_unicode_text(&text);
            bridge.mark_window_activity(window_id);
            bridge.request_wake();
        }
        ClientMessage::FocusWindow { window_id } => {
            if let Some(hwnd) = resolve_hwnd(window_id) {
                activate_window(hwnd, false);
                bridge.request_wake();
            }
        }
        ClientMessage::ResizeWindow {
            window_id,
            logical_width,
            logical_height,
        } => {
            let Some(hwnd) = resolve_hwnd(window_id) else {
                return;
            };
            if is_popup_hwnd(hwnd) || unsafe { IsZoomed(hwnd).as_bool() } {
                return;
            }
            let scale = catalog::window_dpi_scale(hwnd);
            let req_lw = logical_width.max(80);
            let req_lh = logical_height.max(80);
            let vis_w = ((req_lw as f32) * scale).round() as i32;
            let vis_h = ((req_lh as f32) * scale).round() as i32;
            let (shadow_w, shadow_h) = if let Some((vis, win)) = catalog::visible_window_bounds(hwnd)
            {
                (
                    (win.right - win.left) - (vis.right - vis.left),
                    (win.bottom - win.top) - (vis.bottom - vis.top),
                )
            } else {
                let mut r = RECT::default();
                let _ = unsafe { GetWindowRect(hwnd, &mut r) };
                (0, 0)
            };
            unsafe {
                let _ = SetWindowPos(
                    hwnd,
                    None,
                    0,
                    0,
                    vis_w + shadow_w.max(0),
                    vis_h + shadow_h.max(0),
                    SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
            if let Some((actual_vis, _)) = catalog::visible_window_bounds(hwnd) {
                let actual_lw =
                    (((actual_vis.right - actual_vis.left).max(2) as f32) / scale).round() as u32;
                let actual_lh =
                    (((actual_vis.bottom - actual_vis.top).max(2) as f32) / scale).round() as u32;
                // 目标窗口若自行拒绝缩小（WM_SIZING / 最小跟踪尺寸），记录实测最小下限同步回主控锁住边框。
                let min_w = if actual_lw > req_lw + 3 { actual_lw } else { 0 };
                let min_h = if actual_lh > req_lh + 3 { actual_lh } else { 0 };
                if min_w > 0 || min_h > 0 {
                    bridge.record_min_size(window_id, min_w, min_h);
                }
            }
            bridge.mark_window_activity(window_id);
            bridge.request_wake();
        }
        _ => {}
    }
}
