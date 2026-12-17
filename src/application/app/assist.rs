use super::*;
use crate::account::assist::{
    AssistRequest, ControlMode, SavedDevice, SavedKind, SavedLists, normalize_connect_id,
};
use crate::account::client::AuthenticatedClient;

#[derive(Default)]
pub(super) struct AssistUi {
    pub connect_id: String,
    pub direct_code: String,
    pub connect_error: Option<(String, Instant)>,
    pub code: String,
    pub password_prompt: Option<PendingAssist>,
    pub lists: Option<SavedLists>,
    pub loading: bool,
    pub busy: bool,
    pub querying: bool,
    pub query_generation: u64,
    pub sequence: u64,
    pub message: String,
    pub message_until: Option<Instant>,
    pub error_dialog: Option<String>,
    pub last_list_error: Option<String>,
    /// 本次协助记录刷新是否由用户主动触发；后台自动刷新失败仅记日志和内联提示，不弹窗。
    pub user_refresh: bool,
    pub favorite_editor: Option<FavoriteEditor>,
    pub delete_prompt: Option<DeletePrompt>,
}
pub(super) struct PendingAssist {
    pub id: String,
    pub mode: String,
    pub focus: bool,
    pub publisher_id: Option<String>,
}
pub(super) struct FavoriteEditor {
    pub id: String,
    pub remark: String,
    pub editing: bool,
    pub code: String,
    pub code_changed: bool,
    pub focus: bool,
}
pub(super) enum DeletePrompt {
    Device(SavedKind, SavedDevice),
    Recent,
}

pub(super) enum AssistOperation {
    QueryMode {
        id: String,
        code: String,
        publisher_id: Option<String>,
    },
    Save {
        id: String,
        remark: String,
        code: Option<String>,
    },
    Delete {
        kind: SavedKind,
        publisher_id: String,
    },
    ClearRecent,
}
impl AssistOperation {
    pub fn is_query(&self) -> bool {
        matches!(self, Self::QueryMode { .. })
    }
}
pub(super) enum AssistResult {
    Mode {
        id: String,
        mode: ControlMode,
        code: String,
        publisher_id: Option<String>,
    },
    Updated(&'static str),
}

pub(super) fn operation_error(error: anyhow::Error) -> String {
    if let Some(failure) = error.downcast_ref::<crate::account::api::ApiFailure>() {
        let message = if failure.message.trim().is_empty() {
            "请求未成功，请稍后重试"
        } else {
            failure.message.trim()
        };
        format!("{message}（{}）", failure.code)
    } else {
        error.to_string()
    }
}

impl AssistUi {
    pub fn fail(&mut self, message: impl Into<String>) {
        self.message.clear();
        self.message_until = None;
        self.error_dialog = Some(message.into());
    }

    pub fn list_failure(&mut self, message: String) {
        if std::mem::take(&mut self.user_refresh) {
            self.error_dialog = Some(message.clone());
        } else {
            tracing::warn!(error = %message, "远程协助记录在后台刷新失败");
        }
        self.last_list_error = Some(message);
    }
}
pub(super) async fn execute(
    client: Arc<AuthenticatedClient>,
    operation: AssistOperation,
) -> Result<AssistResult> {
    Ok(match operation {
        AssistOperation::QueryMode {
            id,
            code,
            publisher_id,
        } => {
            let mode = client.assist_mode(&id).await?;
            let (code, publisher_id) =
                if mode.can_remote_control && mode.control_mode != "by_confirmation" {
                    client
                        .resolve_assist_code(id.clone(), code, publisher_id)
                        .await?
                } else {
                    (String::new(), publisher_id)
                };
            AssistResult::Mode {
                id,
                mode,
                code,
                publisher_id,
            }
        }
        AssistOperation::Save { id, remark, code } => {
            client.save_assist_favorite(&id, &remark, code).await?;
            AssistResult::Updated("收藏已更新")
        }
        AssistOperation::Delete { kind, publisher_id } => {
            client.delete_assist_saved(kind, &publisher_id).await?;
            AssistResult::Updated("记录已移除")
        }
        AssistOperation::ClearRecent => {
            client.clear_assist_recent().await?;
            AssistResult::Updated("最近连接已清空")
        }
    })
}

impl DeviceCenterApp {
    /// 由用户打开页面或手动点击刷新触发：失败时弹出错误对话框。
    pub(super) fn request_assist_refresh(&mut self, edition: Edition) {
        self.start_assist_refresh(edition, true);
    }

    /// 后台自动刷新（启动、上线恢复、观看结束等）：失败时不弹窗打扰用户。
    pub(super) fn request_assist_refresh_quietly(&mut self, edition: Edition) {
        self.start_assist_refresh(edition, false);
    }

    fn start_assist_refresh(&mut self, edition: Edition, user: bool) {
        {
            let state = self.edition_state(edition);
            if state.logout_pending || state.assist.loading {
                return;
            }
        }
        if self.worker.commands.send(GuiCommand::RefreshAssist(edition)).is_ok() {
            let state = self.edition_mut(edition);
            state.assist.loading = true;
            state.assist.user_refresh = user;
        }
    }
    pub(super) fn request_assist_connect(&mut self, edition: Edition, value: String, code: String) {
        {
            let assist = &mut self.edition_mut(edition).assist;
            if assist.password_prompt.is_some() {
                return;
            }
            assist.connect_error = None;
        }
        match normalize_connect_id(&value) {
            Ok(id) => {
                let publisher_id = {
                    let assist = &mut self.edition_mut(edition).assist;
                    assist.connect_id = id.clone();
                    assist.direct_code.clear();
                    assist.code.clear();
                    assist
                        .lists
                        .as_ref()
                        .and_then(|l| {
                            l.favorites
                                .iter()
                                .chain(&l.recent)
                                .find(|d| d.connect_id == id)
                        })
                        .map(|d| d.publisher_device_id.clone())
                };
                if let Some(session) = self.viewers.active.iter().find(|s| {
                    s.key == super::viewing::Key::Assistance(edition, id.clone())
                        || (s.edition == edition
                            && publisher_id
                                .as_ref()
                                .is_some_and(|p| s.device_id.as_ref() == Some(p)))
                }) {
                    if !session.closing {
                        session.handle.request_audio_only(false);
                        session.handle.focus();
                    }
                    return;
                }
                self.request_assist_operation(
                    edition,
                    AssistOperation::QueryMode {
                        id,
                        code,
                        publisher_id,
                    },
                );
            }
            Err(error) => {
                self.edition_mut(edition).assist.connect_error =
                    Some((error.to_string(), Instant::now() + Duration::from_secs(3)));
            }
        }
    }
    pub(super) fn request_assist_operation(&mut self, edition: Edition, operation: AssistOperation) {
        let generation = {
            let state = self.edition_state(edition);
            if state.assist.busy
                || state.logout_pending
                || state.login_running
                || state.mutation_pending
            {
                return;
            }
            state.login_generation
        };
        let state = self.edition_mut(edition);
        state.assist.sequence = state.assist.sequence.wrapping_add(1);
        state.assist.querying = operation.is_query();
        if state.assist.querying {
            state.assist.query_generation = state.login_generation;
        }
        state.assist.message = if state.assist.querying {
            "正在检查对端验证方式…"
        } else {
            "正在更新记录…"
        }
        .into();
        state.assist.message_until = None;
        state.assist.error_dialog = None;
        let sequence = state.assist.sequence;
        let sent = self
            .worker
            .commands
            .send(GuiCommand::AssistOperation {
                edition,
                generation,
                sequence,
                operation,
            })
            .is_ok();
        let assist = &mut self.edition_mut(edition).assist;
        assist.busy = sent;
        if !sent {
            assist.fail("设备后台服务不可用");
        }
    }
    pub(super) fn cancel_assist_check(&mut self, edition: Edition) {
        let assist = &mut self.edition_mut(edition).assist;
        if !assist.querying {
            return;
        }
        assist.sequence = assist.sequence.wrapping_add(1);
        assist.busy = false;
        assist.querying = false;
        assist.message.clear();
        let _ = self.worker.commands.send(GuiCommand::CancelAssistCheck(edition));
    }
    pub(super) fn finish_assist_operation(
        &mut self,
        edition: Edition,
        result: std::result::Result<AssistResult, String>,
    ) {
        {
            let assist = &mut self.edition_mut(edition).assist;
            assist.busy = false;
            assist.querying = false;
        }
        match result {
            Ok(AssistResult::Mode {
                id,
                mode,
                code,
                publisher_id,
            }) => {
                let assist = &mut self.edition_mut(edition).assist;
                assist.message.clear();
                if !mode.can_remote_control {
                    assist.fail("对端当前不允许远程协助");
                    return;
                }
                let pending = PendingAssist {
                    id,
                    mode: mode.control_mode,
                    focus: true,
                    publisher_id,
                };
                if pending.mode == "by_confirmation" || !code.is_empty() {
                    self.launch_assist(edition, pending, code);
                } else {
                    assist.code.clear();
                    assist.password_prompt = Some(pending);
                }
            }
            Ok(AssistResult::Updated(message)) => {
                {
                    let assist = &mut self.edition_mut(edition).assist;
                    assist.message = message.into();
                    assist.message_until = Some(Instant::now() + Duration::from_secs(3));
                }
                self.request_assist_refresh(edition);
            }
            Err(message) => {
                self.edition_mut(edition).assist.fail(message);
            }
        }
    }
    pub(super) fn launch_assist(&mut self, edition: Edition, pending: PendingAssist, code: String) {
        let state = self.edition_state(edition);
        if state.logout_pending || state.mutation_pending {
            return;
        }
        let mut request = match AssistRequest::new(&pending.id, code) {
            Ok(request) => request,
            Err(error) => {
                self.edition_mut(edition).assist.fail(error.to_string());
                return;
            }
        };
        request.control_mode = Some(pending.mode);
        let saved = self.edition_state(edition).assist.lists.as_ref().and_then(|lists| {
            lists
                .favorites
                .iter()
                .chain(&lists.recent)
                .find(|d| d.connect_id == pending.id)
        });
        let alias = saved
            .map(|d| d.title().to_owned())
            .unwrap_or_else(|| format!("远程协助 {}", pending.id));
        let publisher_id = pending.publisher_id;
        request.expected_publisher_id = publisher_id.clone();
        self.spawn_viewer(edition, alias, publisher_id, Some(request));
    }
}
