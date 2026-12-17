use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use winit::dpi::PhysicalPosition;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ConnectionTabState {
    Connecting { detail: String },
    Ready,
    Failed { detail: String },
}

impl ConnectionTabState {
    fn ready(&self) -> bool {
        matches!(self, Self::Ready)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ConnectionSelection {
    Ignore,
    Defer,
    Activate,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ConnectionTabCommand {
    Select(String),
    Close(String),
    Detach {
        key: String,
        position: Option<PhysicalPosition<i32>>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ConnectionTab {
    pub key: String,
    pub alias: String,
    pub state: ConnectionTabState,
}

#[derive(Default)]
struct ConnectionTabsState {
    tabs: Vec<ConnectionTab>,
    active: Option<String>,
    commands: VecDeque<ConnectionTabCommand>,
    dragging: Option<String>,
}

/// Shared model for the device tabs rendered by the UI thread.
///
/// The event-loop owner and the active player can both reach this model. The
/// lock is deliberately small-lived: no renderer or network operation is
/// performed while holding it.
#[derive(Clone, Default)]
pub(crate) struct ConnectionTabs {
    state: Arc<Mutex<ConnectionTabsState>>,
}

impl std::fmt::Debug for ConnectionTabs {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ConnectionTabs")
            .field("tabs", &self.snapshot())
            .field("active", &self.active_key())
            .finish()
    }
}

impl ConnectionTabs {
    pub fn add(&self, key: impl Into<String>, alias: impl Into<String>) -> bool {
        let key = key.into();
        let alias = alias.into();
        let mut state = self.lock();
        if let Some(tab) = state.tabs.iter_mut().find(|tab| tab.key == key) {
            tab.alias = alias;
            return false;
        }
        if state.active.is_none() {
            state.active = Some(key.clone());
        }
        state.tabs.push(ConnectionTab {
            key,
            alias,
            state: ConnectionTabState::Connecting {
                detail: "正在连接".to_owned(),
            },
        });
        true
    }

    pub fn set_ready(&self, key: &str) -> bool {
        let mut state = self.lock();
        let Some(tab) = state.tabs.iter_mut().find(|tab| tab.key == key) else {
            return false;
        };
        tab.state = ConnectionTabState::Ready;
        if state.active.is_none() {
            state.active = Some(key.to_owned());
        }
        true
    }

    pub fn set_alias(&self, key: &str, alias: impl Into<String>) -> bool {
        let mut state = self.lock();
        let Some(tab) = state.tabs.iter_mut().find(|tab| tab.key == key) else {
            return false;
        };
        tab.alias = alias.into();
        true
    }

    pub fn set_progress(&self, key: &str, detail: impl Into<String>) -> bool {
        let mut state = self.lock();
        let Some(tab) = state.tabs.iter_mut().find(|tab| tab.key == key) else {
            return false;
        };
        tab.state = ConnectionTabState::Connecting {
            detail: detail.into(),
        };
        true
    }

    pub fn set_failed(&self, key: &str, detail: impl Into<String>) -> bool {
        let mut state = self.lock();
        let Some(tab) = state.tabs.iter_mut().find(|tab| tab.key == key) else {
            return false;
        };
        tab.state = ConnectionTabState::Failed {
            detail: detail.into(),
        };
        true
    }

    pub fn selection_action(&self, key: &str, stored_session: bool) -> ConnectionSelection {
        let state = self.lock();
        let Some(tab) = state.tabs.iter().find(|tab| tab.key == key) else {
            return ConnectionSelection::Ignore;
        };
        if matches!(tab.state, ConnectionTabState::Failed { .. }) {
            ConnectionSelection::Ignore
        } else if stored_session {
            ConnectionSelection::Activate
        } else {
            ConnectionSelection::Defer
        }
    }

    pub fn failure_detail(&self, key: &str) -> Option<String> {
        let state = self.lock();
        let tab = state.tabs.iter().find(|tab| tab.key == key)?;
        match &tab.state {
            ConnectionTabState::Failed { detail } => Some(detail.clone()),
            _ => None,
        }
    }

    pub fn select(&self, key: &str) -> bool {
        let mut state = self.lock();
        if state
            .tabs
            .iter()
            .find(|tab| tab.key == key)
            .is_some_and(|tab| tab.state.ready())
        {
            state.active = Some(key.to_owned());
            true
        } else {
            false
        }
    }

    pub fn request_close(&self, key: impl Into<String>) {
        self.lock()
            .commands
            .push_back(ConnectionTabCommand::Close(key.into()));
    }

    pub fn remove(&self, key: &str) -> Option<String> {
        let mut state = self.lock();
        let index = state.tabs.iter().position(|tab| tab.key == key)?;
        let was_active = state.active.as_deref() == Some(key);
        state.tabs.remove(index);
        if !was_active {
            return state.active.clone();
        }
        let nearest_ready = state
            .tabs
            .iter()
            .enumerate()
            .filter(|(_, tab)| tab.state.ready())
            .min_by_key(|(candidate, _)| {
                (candidate.abs_diff(index), usize::from(*candidate < index))
            })
            .map(|(_, tab)| tab.key.clone());
        let next = nearest_ready.or_else(|| {
            state
                .tabs
                .get(index)
                .or_else(|| {
                    index
                        .checked_sub(1)
                        .and_then(|previous| state.tabs.get(previous))
                })
                .map(|tab| tab.key.clone())
        });
        state.active = next.clone();
        next
    }

    pub fn active_key(&self) -> Option<String> {
        self.lock().active.clone()
    }

    pub fn snapshot(&self) -> Vec<ConnectionTab> {
        self.lock().tabs.clone()
    }

    pub fn len(&self) -> usize {
        self.lock().tabs.len()
    }

    pub fn is_empty(&self) -> bool {
        self.lock().tabs.is_empty()
    }

    pub fn take_command(&self) -> Option<ConnectionTabCommand> {
        self.lock().commands.pop_front()
    }

    pub fn request_select(&self, key: impl Into<String>) {
        self.lock()
            .commands
            .push_back(ConnectionTabCommand::Select(key.into()));
    }

    pub fn request_detach(
        &self,
        key: impl Into<String>,
        position: Option<PhysicalPosition<i32>>,
    ) {
        self.lock().commands.push_back(ConnectionTabCommand::Detach {
            key: key.into(),
            position,
        });
    }

    /// 在给定区域内横向排布设备标签，Windows 与 Linux 观看端共用同一套交互与提示。
    pub(crate) fn draw(
        &self,
        ui: &mut egui::Ui,
        rect: egui::Rect,
        window: &winit::window::Window,
        bar: egui::Rect,
    ) {
        let mut tabs_ui = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(rect)
                .layout(egui::Layout::left_to_right(egui::Align::Center)),
        );
        tabs_ui.set_clip_rect(rect);
        let tabs = self.snapshot();
        let can_detach_any = tabs.len() > 1;
        egui::ScrollArea::horizontal()
            .id_salt("connection-tabs")
            .auto_shrink([false, false])
            .max_width(tabs_ui.available_width())
            // 禁止拖动滚动区域本身，免得水平拖出标签页的手势被 ScrollArea 截走。
            .scroll_source(
                egui::scroll_area::ScrollSource::SCROLL_BAR
                    | egui::scroll_area::ScrollSource::MOUSE_WHEEL,
            )
            .show(&mut tabs_ui, |ui| {
                ui.horizontal_centered(|ui| {
                    for tab in tabs {
                        let selected = self.active_key().as_deref() == Some(tab.key.as_str());
                        let pending = matches!(tab.state, ConnectionTabState::Connecting { .. });
                        let detachable =
                            can_detach_any && matches!(tab.state, ConnectionTabState::Ready);
                        let label = match &tab.state {
                            ConnectionTabState::Connecting { .. } => format!("{} · …", tab.alias),
                            ConnectionTabState::Ready => tab.alias.clone(),
                            ConnectionTabState::Failed { .. } => format!("{} · !", tab.alias),
                        };
                        let tab_tooltip = match &tab.state {
                            ConnectionTabState::Connecting { detail }
                            | ConnectionTabState::Failed { detail } => detail.as_str(),
                            ConnectionTabState::Ready => "切换到此设备会话；拖出可独立开窗",
                        };
                        let (response, close_clicked) = ui
                            .push_id(("connection-tab", tab.key.as_str()), |ui| {
                                crate::ui::controls::screen_tab(
                                    ui,
                                    &label,
                                    tab_tooltip,
                                    selected,
                                    pending,
                                    detachable,
                                    Some("关闭当前连接标签"),
                                )
                            })
                            .inner;
                        if close_clicked {
                            self.request_close(tab.key.clone());
                        } else if response.clicked() {
                            tracing::info!(
                                key = %tab.key,
                                alias = %tab.alias,
                                pending,
                                selected,
                                "viewer device tab clicked"
                            );
                            if let Some(error) = self.failure_detail(&tab.key) {
                                crate::ui::controls::notice(
                                    ui.ctx(),
                                    format!("viewer-connection-tab-error-{}", tab.key),
                                    &format!("{} 连接失败", tab.alias),
                                    crate::ui::controls::DialogIcon::Error,
                                    error,
                                );
                            } else {
                                self.request_select(tab.key.clone());
                            }
                        } else if detachable {
                            self.handle_tab_drag(ui, &response, &tab.key, window, bar);
                        }
                    }
                });
            });
    }

    #[cfg(target_os = "linux")]
    fn handle_tab_drag(
        &self,
        ui: &egui::Ui,
        response: &egui::Response,
        key: &str,
        window: &winit::window::Window,
        bar: egui::Rect,
    ) {
        if response.drag_stopped()
            && released_off_bar(ui.ctx().input(|input| input.pointer.latest_pos()), bar)
        {
            self.request_detach(key, global_pointer(window, ui.ctx()));
            ui.ctx().request_repaint();
        }
    }

    #[cfg(target_os = "windows")]
    fn handle_tab_drag(
        &self,
        ui: &egui::Ui,
        response: &egui::Response,
        key: &str,
        window: &winit::window::Window,
        _bar: egui::Rect,
    ) {
        use windows::Win32::Foundation::{HWND, POINT};
        use windows::Win32::UI::Input::KeyboardAndMouse::{ReleaseCapture, SetCapture};
        use windows::Win32::UI::WindowsAndMessaging::GetCursorPos;
        use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};

        if response.drag_started()
            && let Ok(handle) = window.window_handle()
            && let RawWindowHandle::Win32(handle) = handle.as_raw()
        {
            self.set_dragging(Some(key.to_owned()));
            unsafe {
                SetCapture(HWND(handle.hwnd.get() as _));
            }
        }
        if response.drag_stopped() {
            self.set_dragging(None);
            let mut point = POINT::default();
            if unsafe { GetCursorPos(&mut point) }.is_ok()
                && released_off_windows_bar(window, point.x, point.y)
            {
                self.request_detach(key, Some(PhysicalPosition::new(point.x, point.y)));
                ui.ctx().request_repaint();
            }
            let _ = unsafe { ReleaseCapture() };
        }
    }

    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    fn handle_tab_drag(
        &self,
        _ui: &egui::Ui,
        _response: &egui::Response,
        _key: &str,
        _window: &winit::window::Window,
        _bar: egui::Rect,
    ) {
    }

    pub fn set_dragging(&self, key: Option<String>) {
        self.lock().dragging = key;
    }

    /// Clears a tracked tab drag and returns true when Win32 mouse capture must
    /// be released because the pointer was released, tab count dropped to <= 1,
    /// or the dragged tab disappeared mid-drag.
    pub fn release_stale_drag(&self, primary_down: bool) -> bool {
        let mut state = self.lock();
        let Some(dragged) = state.dragging.as_deref() else {
            return false;
        };
        if !primary_down
            || state.tabs.len() <= 1
            || !state.tabs.iter().any(|tab| tab.key == dragged)
        {
            state.dragging = None;
            true
        } else {
            false
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, ConnectionTabsState> {
        self.state.lock().unwrap_or_else(|error| error.into_inner())
    }
}

#[cfg(any(target_os = "linux", test))]
fn released_off_bar(release: Option<egui::Pos2>, bar: egui::Rect) -> bool {
    release.is_none_or(|point| !bar.contains(point))
}

#[cfg(target_os = "linux")]
fn global_pointer(
    window: &winit::window::Window,
    context: &egui::Context,
) -> Option<PhysicalPosition<i32>> {
    let local = context.input(|input| input.pointer.latest_pos())?;
    let origin = window.outer_position().ok()?;
    let scale = window.scale_factor();
    Some(PhysicalPosition::new(
        origin.x + (f64::from(local.x) * scale) as i32,
        origin.y + (f64::from(local.y) * scale) as i32,
    ))
}

#[cfg(target_os = "windows")]
fn released_off_windows_bar(window: &winit::window::Window, x: i32, y: i32) -> bool {
    let Ok(origin) = window.inner_position() else {
        return true;
    };
    let in_bar = x >= origin.x
        && x < origin.x + window.inner_size().width as i32
        && y >= origin.y
        && y < origin.y + crate::ui::chrome::title_bar_height_pixels(window) as i32;
    !in_bar
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_detach_round_trips_through_take_command() {
        let tabs = ConnectionTabs::default();
        let position = Some(PhysicalPosition::new(320, 180));
        tabs.request_detach("viewer:a", position);
        assert_eq!(
            tabs.take_command(),
            Some(ConnectionTabCommand::Detach {
                key: "viewer:a".to_owned(),
                position,
            })
        );
        assert_eq!(tabs.take_command(), None);
    }

    #[test]
    fn single_tab_is_not_detachable_until_second_ready_tab_exists() {
        let tabs = ConnectionTabs::default();
        tabs.add("viewer:a", "设备 A");
        tabs.set_ready("viewer:a");
        let single = tabs.snapshot();
        assert_eq!(single.len(), 1);
        assert!(!(single.len() > 1 && matches!(single[0].state, ConnectionTabState::Ready)));

        tabs.add("viewer:b", "设备 B");
        let two_connecting = tabs.snapshot();
        assert!(
            two_connecting.len() > 1
                && matches!(two_connecting[0].state, ConnectionTabState::Ready)
        );
        assert!(
            !(two_connecting.len() > 1
                && matches!(two_connecting[1].state, ConnectionTabState::Ready))
        );
    }

    #[test]
    fn released_off_bar_rejects_points_inside_bar_and_accepts_outside_or_none() {
        let bar = egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1280.0, 40.0));
        assert!(!released_off_bar(Some(egui::pos2(200.0, 20.0)), bar));
        assert!(released_off_bar(Some(egui::pos2(200.0, 60.0)), bar));
        assert!(released_off_bar(None, bar));
    }
}
