use std::sync::{Arc, Mutex};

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
    command: Option<ConnectionTabCommand>,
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
        self.lock().command = Some(ConnectionTabCommand::Close(key.into()));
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
        self.lock().command.take()
    }

    pub fn request_select(&self, key: impl Into<String>) {
        self.lock().command = Some(ConnectionTabCommand::Select(key.into()));
    }

    /// 在给定区域内横向排布设备标签，Windows 与 Linux 观看端共用同一套交互与提示。
    pub(crate) fn draw(&self, ui: &mut egui::Ui, rect: egui::Rect) {
        let mut tabs_ui = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(rect)
                .layout(egui::Layout::left_to_right(egui::Align::Center)),
        );
        tabs_ui.set_clip_rect(rect);
        egui::ScrollArea::horizontal()
            .id_salt("connection-tabs")
            .auto_shrink([false, false])
            .max_width(tabs_ui.available_width())
            .show(&mut tabs_ui, |ui| {
                ui.horizontal_centered(|ui| {
                    for tab in self.snapshot() {
                        let selected = self.active_key().as_deref() == Some(tab.key.as_str());
                        let pending = matches!(tab.state, ConnectionTabState::Connecting { .. });
                        let label = match &tab.state {
                            ConnectionTabState::Connecting { .. } => format!("{} · …", tab.alias),
                            ConnectionTabState::Ready => tab.alias.clone(),
                            ConnectionTabState::Failed { .. } => format!("{} · !", tab.alias),
                        };
                        let (response, close_clicked) = ui
                            .push_id(("connection-tab", tab.key.as_str()), |ui| {
                                crate::ui::controls::screen_tab(
                                    ui, &label, selected, pending, false, true,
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
                        }
                        response.on_hover_text(match &tab.state {
                            ConnectionTabState::Connecting { detail } => detail.as_str(),
                            ConnectionTabState::Ready => "切换到此设备会话",
                            ConnectionTabState::Failed { detail } => detail.as_str(),
                        });
                    }
                });
            });
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, ConnectionTabsState> {
        self.state.lock().unwrap_or_else(|error| error.into_inner())
    }
}
