//! Device access policy, account lifetime and individual connection leases.
use super::{capture, lock, settings};
use std::sync::{Arc, Mutex};
use tokio::sync::watch;

#[derive(Clone, Default, serde::Serialize, serde::Deserialize)]
pub(crate) struct Status {
    #[serde(default)]
    pub connection: Option<ConnectionInfo>,
    pub ended_connection: Option<EndedConnection>,
    #[serde(default)]
    pub power_message: Option<String>,
    #[serde(default)]
    pub wol: super::wol::Status,
    #[serde(default)]
    pub wol_setup: super::wol::setup::Status,
    pub ready: bool,
    pub connected: bool,
    pub session_active: bool,
    pub assistance: bool,
    pub message: String,
    pub error: Option<String>,
    pub settings_error: Option<String>,
    pub input_backend: Option<String>,
    pub input_error: Option<String>,
    #[serde(default)]
    pub clipboard: super::clipboard::Status,
    #[serde(default)]
    pub files: super::files::Status,
    #[serde(default)]
    pub file_transfers: Vec<crate::features::file_transfer::host::notices::Notice>,
    #[serde(default)]
    pub ports: crate::features::port_mapping::host::Status,
    #[serde(default)]
    pub audio: super::audio::Status,
    #[serde(default)]
    pub microphone: super::microphone::Status,
    /// Active host privacy screen mode: 1=off, 2=normal overlay, 3=enhanced virtual-only.
    #[serde(default = "default_privacy_mode")]
    pub privacy_mode: i32,
    #[serde(default)]
    pub direct_display: DirectDisplayStatus,
    #[serde(default)]
    pub mcp_activity: Option<String>,
    #[serde(default)]
    pub assist_temp_exec: bool,
    #[serde(default)]
    pub assist_temp_files: bool,
    pub saving: bool,
    pub encoder: Option<(i32, (u32, u32))>,
    pub capture: Option<String>,
    pub screen: Option<capture::Screen>,
    pub video: Option<ActiveEncoding>,
    pub streams: std::collections::BTreeMap<usize, StreamStatus>,
}

fn default_privacy_mode() -> i32 {
    1
}

#[derive(Clone, Default, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct DirectDisplayStatus {
    /// 0 = inactive / CCD fallback, 1 = Tier 1 Specialization, 2 = Tier 2 EDID Override.
    pub tier: u8,
    pub target_count: u32,
    pub note: Option<String>,
}

impl Status {
    pub(crate) fn disconnect_target(&self) -> Option<&str> {
        self.connection
            .as_ref()
            .filter(|c| self.session_active && !c.observation_lost && !c.session_id.is_empty())
            .map(|c| c.session_id.as_str())
    }
}

#[derive(Clone, Default, serde::Serialize, serde::Deserialize)]
pub(crate) struct ConnectionInfo {
    #[serde(default)]
    pub session_id: String,
    pub device_id: String,
    pub client_id: String,
    pub elapsed_seconds: Option<u64>,
    pub observation_lost: bool,
    /// A terminal connection (`kind = 8`): the controller runs a shell here
    /// rather than watching the screen, and the access notice says so.
    #[serde(default)]
    pub terminal: bool,
    /// 这条终端连接正处在一条本机自己开的会话里（见
    /// `Handle::terminal_local_allowed`），访问提示据此说明对方在你的终端里。
    #[serde(default)]
    pub local_terminal: bool,
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct EndedConnection {
    pub id: String,
    pub connection: ConnectionInfo,
    pub assistance: bool,
    pub ended_at: i64,
}

#[derive(Clone, Default, serde::Serialize, serde::Deserialize)]
pub(crate) struct StreamStatus {
    pub encoder: Option<(i32, (u32, u32))>,
    pub capture: Option<String>,
    pub screen: Option<capture::Screen>,
    pub video: Option<ActiveEncoding>,
}

fn update_media_summary(status: &mut Status) {
    let current = status
        .streams
        .values()
        .find(|s| s.video.is_some())
        .or_else(|| status.streams.values().next());
    status.encoder = current.and_then(|s| s.encoder);
    status.capture = current.and_then(|s| s.capture.clone());
    status.screen = current.and_then(|s| s.screen.clone());
    status.video = current.and_then(|s| s.video.clone());
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct ActiveEncoding {
    #[serde(default)]
    pub preferred_gpu: Option<crate::media::selection::GpuId>,
    #[serde(default)]
    pub preferred_codec: Option<i32>,
    #[serde(default)]
    pub selection: crate::media::selection::SelectionReason,
    pub backend: super::format::Backend,
    pub adapter: u64,
    pub format: super::format::Format,
    pub size: (u32, u32),
    pub fps: u32,
    pub target_bps: u32,
    /// 编码走的是哪条路。同一个后端里还有零拷贝与走系统内存之分，
    /// `backend` 说不出来这些。
    #[serde(default)]
    pub path: String,
}

#[derive(Clone)]
pub(crate) struct AccessRequest {
    generation: u64,
}

pub(crate) enum RemoteAction {
    Retry,
    Disconnect(String),
}
struct Ownership {
    permission: u64,
    settings_revision: u64,
    encoding: super::EncodingSettings,
    clipboard: super::clipboard::Settings,
    file_transfer: bool,
    port_mapping: bool,
    terminal: bool,
    terminal_local: bool,
    remote_terminal_admin: bool,
    block_remote_self_control: bool,
    remote_power: bool,
    wol: bool,
    power_executing: bool,
    port_revision: u64,
    audio_device: watch::Sender<Option<super::audio::Device>>,
    audio_defaults: super::audio::DefaultDevices,
    audio_quality: crate::media::audio::encoder::Quality,
    audio_inventory: super::audio::Inventory,
    media: u64,
    terminal_gen: u64,
    /// 与主桌面并发时独立保存终端连接状态，主桌面结束而终端仍在时回落展示。
    terminal_connection: Option<ConnectionInfo>,
    terminal_connected: bool,
    terminal_connected_since: Option<std::time::Instant>,
    terminal_message: String,
    stream_generations: std::collections::BTreeMap<usize, u64>,
    allowed: bool,
    policies: super::policy::DevicePolicies,
    /// 远程协助的开关。单独存一份是为了让上线判定不必再进去拿协助那边的锁
    /// （那条路径是反方向加锁的）。
    assist_enabled: bool,
    active: bool,
    dirty: bool,
    last_controlled: Option<std::time::Instant>,
    connected_since: Option<std::time::Instant>,
    remote_action: Option<RemoteAction>,
    updating: bool,
    update_notice: Option<Arc<super::peer::UpdateNotice>>,
    privacy_emergency: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    status: Status,
}

/// 同账号远程控制这一路是否开着：总开关，或者被单独放行的设备。
fn control_online(state: &Ownership) -> bool {
    state.active && (state.allowed || super::policy::any_allowed(&state.policies))
}

/// 本机要不要对服务端保持「可被控」。远程协助开着也得在线，否则协助根本连不进来。
fn want_online(state: &Ownership) -> bool {
    control_online(state) || (state.active && state.assist_enabled)
}

#[derive(Clone)]
pub(crate) struct Handle {
    pub(crate) wol: super::wol::Handle,
    pub(crate) wol_setup: super::wol::setup::Handle,
    pub(crate) power: super::power::Handle,
    pub(crate) assistance: super::assist::Handle,
    desired: watch::Sender<Option<AccessRequest>>,
    port_changed: watch::Sender<u64>,
    ownership: Arc<Mutex<Ownership>>,
    store: Option<settings::Store>,
    saving: Arc<tokio::sync::Mutex<()>>,
    media: Arc<super::desktop::Cache>,
    edition: crate::account::edition::Edition,
    scope: String,
    account: String,
    device: String,
    guest: bool,
}

fn shared_media_cache() -> Arc<super::desktop::Cache> {
    static MEDIA: std::sync::OnceLock<Arc<super::desktop::Cache>> = std::sync::OnceLock::new();
    Arc::clone(MEDIA.get_or_init(Default::default))
}

impl Default for Handle {
    fn default() -> Self {
        Self {
            wol: Default::default(),
            wol_setup: Default::default(),
            power: Default::default(),
            assistance: Default::default(),
            desired: watch::channel(None).0,
            port_changed: watch::channel(0).0,
            ownership: Arc::new(Mutex::new(Ownership {
                permission: 0,
                settings_revision: 0,
                encoding: Default::default(),
                clipboard: Default::default(),
                file_transfer: true,
                port_mapping: false,
                terminal: false,
                terminal_local: false,
                remote_terminal_admin: false,
                block_remote_self_control: false,
                remote_power: false,
                wol: false,
                power_executing: false,
                port_revision: 0,
                audio_device: watch::channel(None).0,
                audio_defaults: Default::default(),
                audio_quality: Default::default(),
                audio_inventory: Default::default(),
                media: 0,
                terminal_gen: 0,
                terminal_connection: None,
                terminal_connected: false,
                terminal_connected_since: None,
                terminal_message: String::new(),
                stream_generations: Default::default(),
                allowed: false,
                policies: Default::default(),
                assist_enabled: false,
                active: true,
                dirty: false,
                last_controlled: None,
                connected_since: None,
                remote_action: None,
                updating: false,
                update_notice: None,
                privacy_emergency: None,
                status: Status::default(),
            })),
            store: None,
            saving: Arc::new(tokio::sync::Mutex::new(())),
            media: shared_media_cache(),
            edition: crate::account::edition::Edition::Domestic,
            scope: String::new(),
            account: String::new(),
            device: String::new(),
            guest: false,
        }
    }
}

fn clear_terminal_snapshot(state: &mut Ownership) {
    state.terminal_connection = None;
    state.terminal_connected = false;
    state.terminal_connected_since = None;
    state.terminal_message.clear();
}

fn finish_session(state: &mut Ownership) {
    // Only the session owner has this clock. A GUI observer losing its IPC
    // connection must not manufacture a remote-session termination event.
    if let (Some(since), Some(connection)) = (state.connected_since, &state.status.connection) {
        let mut connection = connection.clone();
        connection.elapsed_seconds = Some(since.elapsed().as_secs());
        connection.observation_lost = false;
        state.status.ended_connection = Some(EndedConnection {
            id: uuid::Uuid::new_v4().simple().to_string(),
            connection,
            assistance: state.status.assistance,
            ended_at: chrono::Utc::now().timestamp(),
        });
    }
    for notice in &mut state.status.file_transfers {
        notice.interrupt();
    }
    clear_session(state);
}

fn disconnect_session(state: &mut Ownership, expected: &str, managed: bool) -> bool {
    if !state.active || state.status.disconnect_target() != Some(expected) {
        return false;
    }
    if managed {
        state.remote_action = Some(RemoteAction::Disconnect(expected.to_owned()));
    } else {
        state.media = state.media.wrapping_add(1);
        state.terminal_gen = state.terminal_gen.wrapping_add(1);
        clear_terminal_snapshot(state);
        finish_session(state);
        state.status.message = "等待连接".into();
    }
    true
}

fn primary_active(state: &Ownership) -> bool {
    state.status.session_active
        && state
            .status
            .connection
            .as_ref()
            .is_some_and(|connection| !connection.terminal)
}
fn clear_session(state: &mut Ownership) {
    state.connected_since = None;
    state.status.connection = None;
    state.update_notice = None;
    state.privacy_emergency = None;
    state.status.privacy_mode = 1;
    state.status.direct_display = Default::default();
    state.status.mcp_activity = None;
    state.status.assist_temp_exec = false;
    state.status.assist_temp_files = false;
    if state.status.connected {
        state.last_controlled = Some(std::time::Instant::now());
    }
    state.status.connected = false;
    state.status.session_active = false;
    state.status.clipboard = Default::default();
    state.status.files = Default::default();
    state.status.ports = Default::default();
    state.status.assistance = false;
    state.status.encoder = None;
    state.status.capture = None;
    state.status.screen = None;
    state.status.video = None;
    state.status.input_backend = None;
    state.status.input_error = None;
    state.status.audio = Default::default();
    state.status.microphone = Default::default();
    state.status.streams.clear();
    state.stream_generations.clear();
}

impl Handle {
    pub(crate) fn set_assist_temp_exec(&self, enabled: bool) {
        #[cfg(windows)]
        if crate::platform::windows::host_service::resident::managed() {
            let _ = crate::platform::windows::host_service::resident::call(
                crate::session::resident::Request::AssistTempPermissions {
                    edition: self.edition,
                    account: self.account.clone(),
                    exec: Some(enabled),
                    files: None,
                },
            );
        }
        let mut state = lock(&self.ownership);
        if state.status.connected && state.status.assistance {
            state.status.assist_temp_exec = enabled;
        } else {
            state.status.assist_temp_exec = false;
        }
    }

    pub(crate) fn set_assist_temp_files(&self, enabled: bool) {
        #[cfg(windows)]
        if crate::platform::windows::host_service::resident::managed() {
            let _ = crate::platform::windows::host_service::resident::call(
                crate::session::resident::Request::AssistTempPermissions {
                    edition: self.edition,
                    account: self.account.clone(),
                    exec: None,
                    files: Some(enabled),
                },
            );
        }
        let mut state = lock(&self.ownership);
        if state.status.connected && state.status.assistance {
            state.status.assist_temp_files = enabled;
        } else {
            state.status.assist_temp_files = false;
        }
    }

    /// 登录界面服务即将因用户登录桌面而退出时，向当前控制端发送系统会话切换提示
    /// （ReportError -9），让 OpenUUYC 控制端自动等待新进程上线并无感重连。
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub(crate) async fn announce_session_change(&self) {
        let notice = {
            let state = lock(&self.ownership);
            (state.status.connected && !state.status.assistance)
                .then(|| state.update_notice.clone())
                .flatten()
        };
        if let Some(notice) = notice {
            match notice.send_session_change().await {
                Ok(()) => tracing::info!("session change announced to the controller"),
                Err(error) => {
                    tracing::warn!(error = %format!("{error:#}"), "session change notice not delivered")
                }
            }
        }
    }
    pub(crate) async fn prepare_update(&self) -> anyhow::Result<()> {
        let notice = {
            let mut state = lock(&self.ownership);
            state.updating = true;
            if state.status.connected && !state.status.assistance {
                Some(
                    state
                        .update_notice
                        .clone()
                        .ok_or_else(|| anyhow::anyhow!("更新通知尚未准备完成")),
                )
            } else {
                None
            }
        };
        let result = match notice {
            Some(Ok(notice)) => notice.send().await,
            Some(Err(error)) => Err(error),
            None => Ok(()),
        };
        if let Err(error) = result {
            // PrepareUpdate closes admission, not a remote-consent gate. A
            // controller that cannot acknowledge must not veto a local update.
            // Pause/deployment still owns and verifies actual process exit.
            tracing::warn!(error=%format!("{error:#}"), "update notification unavailable; continuing local shutdown");
        }
        Ok(())
    }
    // Only the installed Windows service's resident owner cancels an update;
    // a desktop client's update exit never returns.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub(crate) fn cancel_update(&self) {
        let mut state = lock(&self.ownership);
        state.updating = false;
        if let Some(notice) = &state.update_notice {
            notice.reset();
        }
        drop(state);
        if let Err(error) = super::update_resume::clear(&self.scope) {
            tracing::warn!(%error, "cancelled update media handoff cleanup failed");
        }
    }
    pub(crate) fn bind_account(&mut self, account: String) {
        self.account = account;
    }
    pub(crate) fn take_remote_action(&self) -> Option<RemoteAction> {
        lock(&self.ownership).remote_action.take()
    }
    pub(crate) async fn apply_remote(
        &self,
        snapshot: crate::platform::host_service::resident::Snapshot,
    ) {
        self.media.replace(snapshot.capabilities).await;
        let mut state = lock(&self.ownership);
        if !state.active {
            return;
        }
        if state.dirty {
            // Pending local preferences must not freeze the observed live session.
            let mut status = snapshot.status;
            status.saving = state.status.saving;
            status.settings_error = state.status.settings_error.clone();
            state.status = status;
            return;
        }
        state.allowed = snapshot.allowed;
        state.policies = snapshot.device_policies;
        state.assist_enabled = snapshot.assistance.settings.enabled;
        state.encoding = snapshot.encoding;
        state.audio_device.send_replace(snapshot.audio_device);
        state.audio_defaults = snapshot.audio_defaults;
        state.audio_quality = snapshot.audio_quality;
        state.clipboard = snapshot.clipboard;
        state.file_transfer = snapshot.file_transfer;
        state.port_mapping = snapshot.port_mapping;
        state.terminal = snapshot.terminal;
        // 终端关掉时这项也随之失效，快照里已经归一过，这里再兜一次。
        state.terminal_local = snapshot.terminal && snapshot.terminal_local;
        state.remote_terminal_admin = snapshot.terminal && snapshot.remote_terminal_admin;
        state.block_remote_self_control = snapshot.block_remote_self_control;
        state.remote_power = snapshot.remote_power;
        state.wol = snapshot.wol;
        state.status = snapshot.status;
        self.assistance.replace(snapshot.assistance);
    }
    pub(crate) fn remote_failed(&self, error: String) {
        let mut state = lock(&self.ownership);
        let observed = state.status.connection.clone();
        clear_terminal_snapshot(&mut state);
        clear_session(&mut state);
        // Losing the IPC observer is not evidence that remote access ended.
        state.status.connection = observed
            .filter(|c| c.elapsed_seconds.is_some())
            .map(|mut c| {
                c.observation_lost = true;
                c
            });
        state.status.ready = false;
        state.status.error = Some(error);
        state.status.message = "后台连接中断".into();
    }
    pub(crate) async fn prepare_startup(
        &self,
        cancel: tokio_util::sync::CancellationToken,
    ) -> anyhow::Result<()> {
        if crate::platform::host_service::resident::managed() {
            return Ok(());
        }
        tokio::task::spawn_blocking(super::displays::recovery::recover_abandoned).await??;
        if capture::needs_consent() {
            // 现在开采集会要求本机用户共享屏幕（门户在首次授权之前），登录不能
            // 卡在这上面。真正的入站会话被授权时会自己准备能力。
            tracing::info!("host media probe deferred until an authorized incoming session");
            return Ok(());
        }
        let screens = capture::screens()?;
        let Some(screen) = screens
            .iter()
            .find(|s| s.primary)
            .or(screens.first())
            .cloned()
        else {
            return Ok(());
        };
        let owner = self.clone();
        self.media
            .prepare(
                screen,
                self.encoding_settings().gpu_compatibility,
                move || !cancel.is_cancelled() && lock(&owner.ownership).active,
            )
            .await?;
        Ok(())
    }
    pub(crate) async fn invalidate_media(&self) {
        self.media.invalidate().await;
    }
    pub(crate) fn load(
        edition: crate::account::edition::Edition,
        account: &str,
        device: &str,
    ) -> Self {
        Self::load_store(edition, account, device, settings::Store::new(account, device))
    }
    pub(crate) fn load_guest(edition: crate::account::edition::Edition, device: &str) -> Self {
        let mut handle = Self::load_store(
            edition,
            "guest",
            device,
            settings::Store::guest(edition, device),
        );
        handle.guest = true;
        handle
    }
    pub(crate) fn scope(&self) -> &str {
        &self.scope
    }

    pub(crate) fn edition(&self) -> crate::account::edition::Edition {
        self.edition
    }
    pub(crate) fn is_guest(&self) -> bool {
        self.guest
    }
    fn load_store(
        edition: crate::account::edition::Edition,
        account: &str,
        device: &str,
        store: anyhow::Result<settings::Store>,
    ) -> Self {
        use sha2::{Digest, Sha256};
        let mut handle = Self::default();
        handle.edition = edition;
        handle.scope = format!(
            "{:x}",
            Sha256::digest(format!("{}\0{account}\0{device}", edition.code()))
        );
        handle.account = account.to_owned();
        handle.device = device.to_owned();
        let result = store.and_then(|store| {
            handle.store = Some(store.clone());
            store.load()
        });
        match result {
            Ok((
                allowed,
                encoding,
                audio_device,
                audio_defaults,
                audio_quality,
                assistance,
                clipboard,
                file_transfer,
                port_mapping,
                terminal,
                remote_terminal_admin,
                block_remote_self_control,
                remote_power,
                wol,
                terminal_local,
                policies,
            )) => {
                let assist_enabled = assistance.enabled;
                let _ = handle.assistance.configure(assistance);
                // 策略与协助开关先落地，`set_allowed` 才能算出正确的上线状态。
                {
                    let mut state = lock(&handle.ownership);
                    state.assist_enabled = assist_enabled;
                    state.policies = policies;
                }
                handle.set_allowed(allowed);
                let mut state = lock(&handle.ownership);
                state.encoding = encoding;
                // An unavailable encoder choice must remain editable without
                // discarding unrelated saved permissions and device settings.
                state.status.settings_error =
                    encoding.validate().err().map(|error| error.to_string());
                state.audio_device.send_replace(audio_device);
                state.audio_defaults = audio_defaults;
                state.audio_quality = audio_quality;
                state.clipboard = clipboard;
                state.file_transfer = file_transfer;
                state.port_mapping = port_mapping;
                state.terminal = terminal;
                state.terminal_local = terminal && terminal_local;
                state.remote_terminal_admin = terminal && remote_terminal_admin;
                state.block_remote_self_control = block_remote_self_control;
                state.remote_power = remote_power;
                state.wol = wol;
                state.dirty = false;
                state.status.saving = false;
                drop(state);
                // `set_allowed` 在取值未变时不发通道，但白名单能让本机直接上线，
                // 所以加载完再对齐一次房间状态。
                let wanted = lock(&handle.ownership);
                let request = want_online(&wanted).then_some(AccessRequest {
                    generation: wanted.permission,
                });
                drop(wanted);
                handle.desired.send_replace(request);
            }
            Err(error) => lock(&handle.ownership).status.settings_error = Some(error.to_string()),
        }
        handle
    }
    pub(crate) fn allowed(&self) -> bool {
        lock(&self.ownership).allowed
    }
    pub(crate) fn audio_device(&self) -> Option<super::audio::Device> {
        lock(&self.ownership).audio_device.borrow().clone()
    }
    pub(crate) fn audio_defaults(&self) -> super::audio::DefaultDevices {
        lock(&self.ownership).audio_defaults
    }
    pub(crate) fn file_transfer_allowed(&self) -> bool {
        lock(&self.ownership).file_transfer
    }
    pub(crate) fn set_file_transfer_allowed(&self, allowed: bool) -> anyhow::Result<()> {
        let mut state = lock(&self.ownership);
        anyhow::ensure!(state.active, "账号会话已结束");
        if state.file_transfer != allowed {
            state.file_transfer = allowed;
            state.settings_revision = state.settings_revision.wrapping_add(1);
            state.dirty = true;
            state.status.saving = true;
            state.status.settings_error = None;
        }
        Ok(())
    }
    pub(crate) fn wol_allowed(&self) -> bool {
        lock(&self.ownership).wol
    }
    pub(crate) fn wol_setup_status(&self, status: super::wol::setup::Status) {
        let mut s = lock(&self.ownership);
        if s.active {
            s.status.wol_setup = status;
        }
    }
    pub(crate) fn wol_setup_action(&self, action: super::wol::setup::Action) -> anyhow::Result<()> {
        anyhow::ensure!(!self.guest && lock(&self.ownership).active, "请先登录");
        use crate::platform::host_service::resident;
        if resident::managed() {
            resident::call(resident::Request::WolSetup {
                edition: self.edition,
                account: self.account.clone(),
                action,
            })
            .map(|_| ())
        } else {
            self.wol_setup.act(action)
        }
    }
    pub(crate) fn wol_permitted(&self) -> bool {
        let s = lock(&self.ownership);
        // 只看同账号控制这一路；协助开着不该顺带放开唤醒。
        !self.guest && control_online(&s) && s.wol
    }
    pub(crate) fn wol_registration_permitted(&self) -> bool {
        let s = lock(&self.ownership);
        !self.guest && control_online(&s) && (s.wol || self.wol_setup.enabled())
    }
    pub(crate) fn set_wol_allowed(&self, allowed: bool) -> anyhow::Result<()> {
        let mut s = lock(&self.ownership);
        anyhow::ensure!(
            s.active && (!allowed || !self.guest),
            "当前账号不可启用局域网唤醒协助"
        );
        if s.wol != allowed {
            s.wol = allowed;
            s.settings_revision = s.settings_revision.wrapping_add(1);
            s.dirty = true;
            s.status.saving = true;
            s.status.settings_error = None;
            self.wol.change();
        }
        Ok(())
    }
    pub(crate) fn wol_status(&self, revision: u64, status: super::wol::Status) {
        let mut s = lock(&self.ownership);
        if s.active && self.wol.revision() == revision {
            s.status.wol = status;
        }
    }
    pub(crate) fn power_allowed(&self) -> bool {
        lock(&self.ownership).remote_power
    }
    pub(crate) fn power_permitted(&self) -> bool {
        let state = lock(&self.ownership);
        !self.guest && control_online(&state) && state.remote_power && !state.updating
    }
    pub(crate) fn set_power_allowed(&self, allowed: bool) -> anyhow::Result<()> {
        let mut state = lock(&self.ownership);
        anyhow::ensure!(
            state.active && (!allowed || !self.guest),
            "当前账号不可启用远程电源操作"
        );
        if state.remote_power != allowed {
            state.remote_power = allowed;
            state.power_executing = false;
            state.status.power_message = None;
            state.settings_revision = state.settings_revision.wrapping_add(1);
            state.dirty = true;
            state.status.saving = true;
            state.status.settings_error = None;
            self.power.invalidate();
        }
        Ok(())
    }
    pub(crate) fn begin_power(&self) -> anyhow::Result<()> {
        let mut state = lock(&self.ownership);
        anyhow::ensure!(
            !self.guest && control_online(&state) && state.remote_power && !state.updating,
            "远程电源许可已撤销"
        );
        state.power_executing = true;
        state.status.power_message = Some("正在结束连接并执行电源操作…".into());
        Ok(())
    }
    pub(crate) fn power_result(&self, result: Result<(), String>) {
        let mut state = lock(&self.ownership);
        // Windows may allow the user to cancel shutdown for unsaved applications.
        // Do not leave remote access permanently disabled after API acceptance.
        state.power_executing = false;
        match result {
            Ok(()) => state.status.power_message = Some("Windows 已接受电源请求".into()),
            Err(error) => {
                state.power_executing = false;
                state.status.power_message = Some(error);
            }
        }
    }
    pub(crate) fn port_mapping_allowed(&self) -> bool {
        lock(&self.ownership).port_mapping
    }
    /// Whether the controller may open a shell on this machine.
    ///
    /// Off by default: a terminal is an interactive shell, so it is a larger
    /// grant than screen control and must be turned on deliberately.
    pub(crate) fn terminal_allowed(&self) -> bool {
        lock(&self.ownership).terminal
    }
    pub(crate) fn set_terminal_allowed(&self, allowed: bool) -> anyhow::Result<()> {
        {
            let mut state = lock(&self.ownership);
            anyhow::ensure!(state.active, "账号会话已结束");
            if state.terminal != allowed {
                state.terminal = allowed;
                // 这项挂在终端授权下，不会随终端重新打开一起恢复：
                // 那需要重新确认一次。
                if !allowed {
                    state.terminal_local = false;
                    state.remote_terminal_admin = false;
                }
                state.settings_revision = state.settings_revision.wrapping_add(1);
                state.dirty = true;
                state.status.saving = true;
                state.status.settings_error = None;
            }
        }
        // Turning the terminal off ends the shells it granted, connected or
        // not; the live terminal connection closes on its next pump tick.
        if !allowed {
            let mut state = lock(&self.ownership);
            state.terminal_gen = state.terminal_gen.wrapping_add(1);
            clear_terminal_snapshot(&mut state);
            if !primary_active(&state) && state.status.connection.as_ref().is_some_and(|c| c.terminal)
            {
                finish_session(&mut state);
                state.status.message = "等待连接".into();
            }
            drop(state);
            super::terminal::end_login(&self.account);
        }
        Ok(())
    }
    /// 主控是否还能看到并接入本机用户自己开的 shell（侧边栏、OpenUUYC
    /// terminal）。
    ///
    /// 终端下的第二道开关，默认关闭：终端授权允许主控自己开 shell，这道
    /// 开关允许它看进本机用户正在工作的终端。只有终端开着时才有效。
    pub(crate) fn terminal_local_allowed(&self) -> bool {
        let state = lock(&self.ownership);
        state.terminal && state.terminal_local
    }
    pub(crate) fn set_terminal_local_allowed(&self, allowed: bool) -> anyhow::Result<()> {
        let mut state = lock(&self.ownership);
        anyhow::ensure!(state.active, "账号会话已结束");
        // 不能脱离它所属的终端单独打开。
        let allowed = allowed && state.terminal;
        if state.terminal_local != allowed {
            state.terminal_local = allowed;
            state.settings_revision = state.settings_revision.wrapping_add(1);
            state.dirty = true;
            state.status.saving = true;
            state.status.settings_error = None;
        }
        // 关掉时本机的 shell 继续跑（它们属于本机用户），每条终端连接在
        // 下一个 pump tick 自行放手（见 `terminal::bind`）。
        Ok(())
    }
    /// 是否允许主控端在远程终端中按需开启管理员权限会话（仅 Windows）。
    pub(crate) fn terminal_admin_allowed(&self) -> bool {
        let state = lock(&self.ownership);
        state.terminal && state.remote_terminal_admin
    }
    pub(crate) fn set_terminal_admin_allowed(&self, allowed: bool) -> anyhow::Result<()> {
        let mut state = lock(&self.ownership);
        anyhow::ensure!(state.active, "账号会话已结束");
        let allowed = allowed && state.terminal;
        if state.remote_terminal_admin != allowed {
            state.remote_terminal_admin = allowed;
            state.settings_revision = state.settings_revision.wrapping_add(1);
            state.dirty = true;
            state.status.saving = true;
            state.status.settings_error = None;
        }
        Ok(())
    }
    pub(crate) fn block_remote_self_control(&self) -> bool {
        lock(&self.ownership).block_remote_self_control
    }
    pub(crate) fn set_block_remote_self_control(&self, blocked: bool) -> anyhow::Result<()> {
        let mut state = lock(&self.ownership);
        anyhow::ensure!(state.active, "账号会话已结束");
        if state.block_remote_self_control != blocked {
            state.block_remote_self_control = blocked;
            state.settings_revision = state.settings_revision.wrapping_add(1);
            state.dirty = true;
            state.status.saving = true;
            state.status.settings_error = None;
        }
        Ok(())
    }
    pub(crate) fn set_port_mapping_allowed(&self, allowed: bool) -> anyhow::Result<()> {
        let mut state = lock(&self.ownership);
        anyhow::ensure!(state.active, "账号会话已结束");
        if state.port_mapping != allowed {
            state.port_mapping = allowed;
            state.port_revision = state.port_revision.wrapping_add(1);
            self.port_changed.send_replace(state.port_revision);
            state.settings_revision = state.settings_revision.wrapping_add(1);
            state.dirty = true;
            state.status.saving = true;
            state.status.settings_error = None;
        }
        Ok(())
    }
    pub(crate) fn clipboard_settings(&self) -> super::clipboard::Settings {
        lock(&self.ownership).clipboard
    }
    pub(crate) fn set_clipboard_settings(
        &self,
        settings: super::clipboard::Settings,
    ) -> anyhow::Result<()> {
        let mut state = lock(&self.ownership);
        anyhow::ensure!(state.active, "账号会话已结束");
        if state.clipboard != settings {
            state.clipboard = settings;
            state.settings_revision = state.settings_revision.wrapping_add(1);
            state.dirty = true;
            state.status.saving = true;
            state.status.settings_error = None;
        }
        Ok(())
    }
    pub(crate) fn audio_quality(&self) -> crate::media::audio::encoder::Quality {
        lock(&self.ownership).audio_quality
    }
    pub(crate) fn set_audio_quality(
        &self,
        quality: crate::media::audio::encoder::Quality,
    ) -> anyhow::Result<()> {
        quality.validate()?;
        let mut state = lock(&self.ownership);
        anyhow::ensure!(state.active, "账号会话已结束");
        if state.audio_quality != quality {
            state.audio_quality = quality;
            state.settings_revision = state.settings_revision.wrapping_add(1);
            state.dirty = true;
            state.status.saving = true;
            state.status.settings_error = None;
        }
        Ok(())
    }
    pub(crate) fn set_audio_defaults(
        &self,
        selected: super::audio::DefaultDevices,
    ) -> anyhow::Result<()> {
        let mut state = lock(&self.ownership);
        anyhow::ensure!(state.active, "账号会话已结束");
        if state.audio_defaults != selected {
            state.audio_defaults = selected;
            state.settings_revision = state.settings_revision.wrapping_add(1);
            state.dirty = true;
            state.status.saving = true;
            state.status.settings_error = None;
        }
        Ok(())
    }
    pub(crate) fn set_audio_device(
        &self,
        device: Option<super::audio::Device>,
    ) -> anyhow::Result<()> {
        if let Some(device) = &device {
            device.validate()?;
        }
        let mut state = lock(&self.ownership);
        anyhow::ensure!(state.active, "账号会话已结束");
        let changed = *state.audio_device.borrow() != device;
        if changed {
            state.audio_device.send_replace(device);
            state.settings_revision = state.settings_revision.wrapping_add(1);
            state.dirty = true;
            state.status.saving = true;
            state.status.settings_error = None;
        }
        Ok(())
    }
    pub(crate) fn audio_devices(&self) -> super::audio::Inventory {
        lock(&self.ownership).audio_inventory.clone()
    }
    pub(crate) fn request_audio_devices(&self) -> bool {
        let mut state = lock(&self.ownership);
        let list = &mut state.audio_inventory;
        if list.pending
            || list
                .updated
                .is_some_and(|at| at.elapsed() < std::time::Duration::from_secs(2))
        {
            return false;
        }
        list.pending = true;
        true
    }
    pub(crate) fn audio_devices_failed(&self) {
        let mut state = lock(&self.ownership);
        state.audio_inventory.pending = false;
        state.audio_inventory.updated = Some(std::time::Instant::now());
        state.audio_inventory.error = Some("读取播放设备失败".into());
    }
    pub(crate) async fn refresh_audio_devices(&self) {
        let result =
            tokio::task::spawn_blocking(|| -> anyhow::Result<Vec<super::audio::Device>> {
                let devices = crate::platform::loopback::Devices::new()?;
                let mut result: Vec<_> = devices
                    .list()?
                    .into_iter()
                    .map(|device| super::audio::Device {
                        name: device.name(),
                        id: device.id,
                    })
                    .collect();
                result.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.id.cmp(&b.id)));
                Ok(result)
            })
            .await;
        let mut state = lock(&self.ownership);
        let list = &mut state.audio_inventory;
        list.pending = false;
        list.updated = Some(std::time::Instant::now());
        match result {
            Ok(Ok(devices)) => {
                list.devices = devices;
                list.error = None;
            }
            Ok(Err(error)) => list.error = Some(format!("读取播放设备失败：{error:#}")),
            Err(_) => list.error = Some("读取播放设备任务中断".into()),
        }
    }
    pub(crate) fn encoding_settings(&self) -> super::EncodingSettings {
        lock(&self.ownership).encoding
    }
    pub(crate) fn set_encoding_settings(
        &self,
        encoding: super::EncodingSettings,
    ) -> anyhow::Result<()> {
        encoding.validate()?;
        let mut state = lock(&self.ownership);
        anyhow::ensure!(state.active, "账号会话已结束");
        if state.encoding != encoding {
            state.encoding = encoding;
            state.settings_revision = state.settings_revision.wrapping_add(1);
            state.dirty = true;
            state.status.saving = true;
            state.status.settings_error = None;
        }
        Ok(())
    }
    pub(crate) fn capabilities(&self) -> Option<Arc<super::desktop::Capabilities>> {
        self.media.snapshot()
    }
    pub(crate) fn set_allowed(&self, allowed: bool) {
        if !allowed {
            // A shell is remote control too; it does not outlive the switch.
            super::terminal::end_login(&self.account);
            self.power.invalidate();
            if !crate::platform::host_service::resident::managed() {
                if let Err(error) = super::update_resume::clear(&self.scope) {
                    tracing::warn!(%error, "revoked update media handoff cleanup failed");
                }
            }
        }

        let mut state = lock(&self.ownership);
        if !state.active || state.allowed == allowed {
            return;
        }
        state.allowed = allowed;
        self.wol.change();
        state.settings_revision = state.settings_revision.wrapping_add(1);
        state.permission = state.permission.wrapping_add(1);
        state.dirty = true;
        clear_terminal_snapshot(&mut state);
        finish_session(&mut state);
        state.status.ready = false;
        state.status.error = None;
        state.status.settings_error = None;
        state.status.saving = true;
        let online = want_online(&state);
        state.status.message = if online {
            "正在启用被控…"
        } else {
            "已禁止被控"
        }
        .into();
        self.desired.send_replace(online.then_some(AccessRequest {
            generation: state.permission,
        }));
    }
    /// 同账号设备的单独许可。总开关是默认值，这里存的是偏离它的部分。
    pub(crate) fn device_policies(&self) -> super::policy::DevicePolicies {
        lock(&self.ownership).policies.clone()
    }
    pub(crate) fn set_device_policy(
        &self,
        device: &str,
        policy: super::policy::DevicePolicy,
    ) -> anyhow::Result<()> {
        let mut policies = self.device_policies();
        super::policy::insert(&mut policies, device, policy);
        self.set_device_policies(policies)
    }
    pub(crate) fn set_device_policies(
        &self,
        policies: super::policy::DevicePolicies,
    ) -> anyhow::Result<()> {
        // 已经连着的那台设备被改成禁止时，改完就该断开，而不是等它下一次接入。
        let (revoke, was_online) = {
            let mut state = lock(&self.ownership);
            anyhow::ensure!(state.active, "账号会话已结束");
            if state.policies == policies {
                return Ok(());
            }
            let was_online = want_online(&state);
            state.policies = policies;
            state.settings_revision = state.settings_revision.wrapping_add(1);
            state.dirty = true;
            state.status.saving = true;
            state.status.settings_error = None;
            let controller = state
                .status
                .connection
                .as_ref()
                .map(|c| c.device_id.clone())
                .filter(|id| !id.is_empty());
            (
                controller
                    .is_some_and(|id| !super::policy::admits(&state.policies, &id, state.allowed)),
                was_online,
            )
        };
        // 装成服务时由常驻端自己按新策略断开；这台观察端再发一次，那边会撞上
        // 「该连接已结束或已更换」。
        if revoke && !crate::platform::host_service::resident::managed() {
            self.disconnect();
        }
        // 总开关关着时，白名单从无到有会把本机重新挂上线，反过来则要下线。
        // 只有真变了才发通道：发一次就会重开被控房间，没必要踢掉现有会话。
        let state = lock(&self.ownership);
        let online = want_online(&state);
        let changed = online != was_online;
        let request = (changed && online).then_some(AccessRequest {
            generation: state.permission,
        });
        drop(state);
        if changed {
            self.desired.send_replace(request);
        }
        Ok(())
    }
    pub(crate) fn set_assistance(&self, settings: super::assist::Settings) -> anyhow::Result<()> {
        let (active, was_online) = {
            let state = lock(&self.ownership);
            (state.active, want_online(&state))
        };
        anyhow::ensure!(active, "账号会话已结束");
        let enabled = settings.enabled;
        // 协助那边的锁不在这把锁里拿：它的后台线程恰好是反方向加锁的。
        let changed = self.assistance.configure(settings)?;
        let mut state = lock(&self.ownership);
        state.assist_enabled = enabled;
        if changed {
            state.settings_revision = state.settings_revision.wrapping_add(1);
            state.dirty = true;
            state.status.saving = true;
            state.status.settings_error = None;
        }
        // 协助开关自己就能把本机拉上线，反过来也要能放下去。
        let online = want_online(&state);
        if online != was_online {
            let request = online.then_some(AccessRequest {
                generation: state.permission,
            });
            self.desired.send_replace(request);
        }
        Ok(())
    }
    pub(crate) async fn persist_settings(&self) {
        let _saving = self.saving.lock().await;
        loop {
            let (
                revision,
                allowed,
                encoding,
                audio_device,
                audio_defaults,
                audio_quality,
                assistance,
                clipboard,
                file_transfer,
                port_mapping,
                terminal,
                terminal_local,
                remote_terminal_admin,
                block_remote_self_control,
                remote_power,
                wol,
                device_policies,
            ) = {
                let state = lock(&self.ownership);
                if !state.dirty {
                    return;
                }
                (
                    state.settings_revision,
                    state.allowed,
                    state.encoding,
                    state.audio_device.borrow().clone(),
                    state.audio_defaults,
                    state.audio_quality,
                    self.assistance.settings(),
                    state.clipboard,
                    state.file_transfer,
                    state.port_mapping,
                    state.terminal,
                    state.terminal_local,
                    state.remote_terminal_admin,
                    state.block_remote_self_control,
                    state.remote_power,
                    state.wol,
                    state.policies.clone(),
                )
            };
            let result = if crate::platform::host_service::resident::managed() {
                crate::platform::host_service::resident::request(
                    crate::platform::host_service::resident::Request::Settings {
                        edition: self.edition,
                        account: self.account.clone(),
                        allowed,
                        encoding,
                        audio_device,
                        audio_defaults,
                        audio_quality,
                        assistance,
                        clipboard,
                        file_transfer,
                        port_mapping,
                        terminal,
                        terminal_local,
                        remote_terminal_admin,
                        block_remote_self_control,
                        remote_power,
                        wol,
                        device_policies,
                    },
                )
                .await
                .map(|_| ())
            } else if let Some(store) = self.store.clone() {
                tokio::task::spawn_blocking(move || {
                    store.save(
                        allowed,
                        encoding,
                        audio_device,
                        audio_defaults,
                        audio_quality,
                        assistance,
                        clipboard,
                        file_transfer,
                        port_mapping,
                        terminal,
                        remote_terminal_admin,
                        block_remote_self_control,
                        remote_power,
                        wol,
                        terminal_local,
                        device_policies,
                    )
                })
                .await
                .map_err(|_| anyhow::anyhow!("被控设置保存任务中断"))
                .and_then(|r| r)
            } else {
                Err(anyhow::anyhow!("被控设置存储不可用"))
            };
            let mut state = lock(&self.ownership);
            if state.settings_revision != revision {
                continue;
            }
            state.dirty = false;
            state.status.saving = false;
            state.status.settings_error = result.err().map(|e| e.to_string());
            return;
        }
    }
    pub(crate) fn retry(&self) {
        if crate::platform::host_service::resident::managed() {
            lock(&self.ownership).remote_action = Some(RemoteAction::Retry);
            return;
        }
        let mut state = lock(&self.ownership);
        if !want_online(&state) {
            return;
        }
        state.permission = state.permission.wrapping_add(1);
        clear_terminal_snapshot(&mut state);
        finish_session(&mut state);
        state.status.ready = false;
        state.status.error = None;
        state.status.message = "正在启用被控…".into();
        self.desired.send_replace(Some(AccessRequest {
            generation: state.permission,
        }));
    }
    pub(crate) fn retire(&self) {
        self.wol.online(false);
        self.power.invalidate();
        self.assistance.unavailable();
        let mut state = lock(&self.ownership);
        let clear_update = !state.updating && !crate::platform::host_service::resident::managed();
        state.active = false;
        state.permission = state.permission.wrapping_add(1);
        clear_terminal_snapshot(&mut state);
        finish_session(&mut state);
        state.status.ready = false;
        state.status.message = "本机离线".into();
        self.desired.send_replace(None);
        drop(state);
        // Every way a login generation ends (sign-out, another account,
        // unbinding, an expired credential) comes through here; its shells
        // end with it rather than outliving the login that opened them.
        super::terminal::end_login(&self.account);
        if clear_update {
            if let Err(error) = super::update_resume::clear(&self.scope) {
                tracing::warn!(%error, "retired update media handoff cleanup failed");
            }
        }
    }
    pub(crate) fn room_closed(&self) {
        self.assistance.unavailable();
        let mut state = lock(&self.ownership);
        state.permission = state.permission.wrapping_add(1);
        clear_terminal_snapshot(&mut state);
        finish_session(&mut state);
        state.status.ready = false;
        state.status.message = "本机离线".into();
        let online = want_online(&state);
        self.desired.send_replace(online.then_some(AccessRequest {
            generation: state.permission,
        }));
    }
    pub(crate) fn disconnect(&self) {
        let session = lock(&self.ownership)
            .status
            .connection
            .as_ref()
            .map(|c| c.session_id.clone());
        if let Some(session) = session {
            self.disconnect_session(&session);
        }
    }
    pub(crate) fn disconnect_session(&self, session: &str) -> bool {
        let managed = crate::platform::host_service::resident::managed();
        let disconnected = disconnect_session(&mut lock(&self.ownership), session, managed);
        // The local user sent the controller away; its shells go with it.
        if disconnected {
            super::terminal::end_login(&self.account);
        }
        disconnected
    }
    pub(crate) fn disable_privacy_and_lock(&self) -> bool {
        #[cfg(windows)]
        if crate::platform::windows::host_service::resident::managed() {
            return crate::platform::windows::host_service::resident::call(
                crate::platform::windows::host_service::resident::Request::DisablePrivacyAndLock {
                    edition: self.edition,
                    account: self.account.clone(),
                },
            )
            .is_ok();
        }
        let cb = lock(&self.ownership).privacy_emergency.clone();
        cb.is_some_and(|cb| cb())
    }
    pub(crate) fn requested(&self) -> bool {
        let state = lock(&self.ownership);
        want_online(&state)
            && !state.power_executing
            && !crate::platform::suspend::state().suspended
    }
    /// 同账号远程控制这一路是否开着。远程协助、被单独放行的设备都不算在这里，
    /// 唤醒协助、关机这些能力只跟这一路走。
    pub(crate) fn remotely_controllable(&self) -> bool {
        control_online(&lock(&self.ownership))
    }
    pub(crate) fn subscribe(&self) -> watch::Receiver<Option<AccessRequest>> {
        self.desired.subscribe()
    }
    pub(crate) fn status(&self) -> Status {
        let state = lock(&self.ownership);
        let mut status = state.status.clone();
        if let (Some(connection), Some(since)) = (&mut status.connection, state.connected_since) {
            connection.elapsed_seconds = Some(since.elapsed().as_secs());
        }
        status
    }
    pub(crate) fn update(&self, ready: bool, connected: bool, message: impl Into<String>) {
        Self::update_locked(&mut lock(&self.ownership), ready, connected, message.into());
    }
    fn update_locked(state: &mut Ownership, ready: bool, connected: bool, message: String) {
        if connected && state.status.connection.is_some() && state.connected_since.is_none() {
            state.connected_since = Some(std::time::Instant::now());
        }
        if connected || state.status.connected {
            state.last_controlled = Some(std::time::Instant::now());
        }
        state.status.ready = ready;
        state.status.connected = connected;
        state.status.message = message;
    }
    pub(crate) fn lease(&self, request: &AccessRequest) -> Lease {
        Lease {
            handle: self.clone(),
            permission: request.generation,
            admitted: false,
            slot: None,
            track: 0,
            stream_generation: None,
            stop: None,
            assistance: None,
            power_epoch: None,
            arbiter: None,
        }
    }
    #[cfg(test)]
    pub(crate) fn test_lease() -> Lease {
        let handle = Self::default();
        {
            let mut state = lock(&handle.ownership);
            state.active = true;
            state.allowed = true;
            state.permission = 1;
        }
        handle.lease(&AccessRequest { generation: 1 })
    }
    pub(crate) fn last_controlled_interval(&self) -> i64 {
        lock(&self.ownership)
            .last_controlled
            .map_or(-1, |at| at.elapsed().as_secs().min(i64::MAX as u64) as i64)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LeaseSlot {
    Primary(u64),
    Terminal(u64),
}

#[derive(Clone)]
pub(crate) struct Lease {
    handle: Handle,
    permission: u64,
    /// 这条许可已经按设备策略判定过：总开关关着也照常放行。
    admitted: bool,
    slot: Option<LeaseSlot>,
    track: usize,
    stream_generation: Option<u64>,
    stop: Option<tokio_util::sync::CancellationToken>,
    assistance: Option<tokio_util::sync::CancellationToken>,
    power_epoch: Option<u64>,
    arbiter: Option<Arc<super::arbiter::Guard>>,
}

/// Unique connection owner. Callback clones only hold the checked lease.
pub(crate) struct SessionLease(Lease);
impl std::ops::Deref for SessionLease {
    type Target = Lease;
    fn deref(&self) -> &Lease {
        &self.0
    }
}
impl Drop for SessionLease {
    fn drop(&mut self) {
        self.0.finish();
    }
}
impl Lease {
    fn is_terminal(&self) -> bool {
        matches!(self.slot, Some(LeaseSlot::Terminal(_)))
    }
    pub(crate) fn controller(&self, device_id: &str, client_id: &str, terminal: bool) {
        self.modify(|state| {
            let valid_device = if crate::account::api::validate_device_id(device_id).is_ok() {
                device_id.to_owned()
            } else {
                String::new()
            };
            if self.is_terminal() {
                let session_id = state
                    .terminal_connection
                    .as_ref()
                    .map(|c| c.session_id.clone())
                    .filter(|id| !id.is_empty())
                    .or_else(|| {
                        state
                            .status
                            .connection
                            .as_ref()
                            .filter(|c| c.terminal)
                            .map(|c| c.session_id.clone())
                    })
                    .unwrap_or_default();
                let info = ConnectionInfo {
                    session_id,
                    device_id: valid_device,
                    client_id: client_id.to_owned(),
                    terminal: true,
                    local_terminal: state
                        .terminal_connection
                        .as_ref()
                        .is_some_and(|c| c.local_terminal),
                    ..Default::default()
                };
                state.terminal_connection = Some(info.clone());
                if !primary_active(state) {
                    state.status.connection = Some(info);
                }
                return;
            }
            let session_id = state
                .status
                .connection
                .as_ref()
                .map(|c| c.session_id.clone())
                .unwrap_or_default();
            state.status.connection = Some(ConnectionInfo {
                session_id,
                device_id: valid_device,
                client_id: client_id.to_owned(),
                terminal,
                ..Default::default()
            });
        });
    }
    pub(crate) fn for_assistance(&self) -> anyhow::Result<Self> {
        let mut lease = self.clone();
        lease.assistance = Some(self.handle.assistance.admission()?);
        // 远程协助已通过自身准入校验，总开关关闭时同样放行。
        lease.admitted = true;
        Ok(lease)
    }
    pub(crate) fn is_assistance(&self) -> bool {
        self.assistance.is_some()
    }
    /// Explicit extra-display requests are account-only. This is separate
    /// from resolution conversion, headless recovery and releasing a screen.
    pub(crate) fn display_expansion_allowed(&self) -> bool {
        self.requested() && !self.is_assistance()
    }
    pub(crate) fn set_update_notice(&self, notice: Arc<super::peer::UpdateNotice>) {
        if self.is_terminal() {
            return;
        }
        let mut state = lock(&self.handle.ownership);
        if self.current(&state) {
            state.update_notice = Some(notice);
        }
    }
    pub(crate) fn audio_quality(&self) -> crate::media::audio::encoder::Quality {
        self.handle.audio_quality()
    }
    pub(crate) fn audio_defaults(&self) -> super::audio::DefaultDevices {
        self.handle.audio_defaults()
    }
    pub(crate) fn audio_device_changes(&self) -> watch::Receiver<Option<super::audio::Device>> {
        lock(&self.handle.ownership).audio_device.subscribe()
    }
    pub(crate) fn with_arbiter(mut self, guard: Arc<super::arbiter::Guard>) -> Self {
        self.arbiter = Some(guard);
        self
    }

    pub(crate) fn with_cancellation(&self, stop: tokio_util::sync::CancellationToken) -> Self {
        let mut lease = self.clone();
        lease.stop = Some(stop);
        lease
    }
    pub(crate) fn display_scope(&self) -> &str {
        &self.handle.scope
    }
    /// The account this lease acts for. Terminal sessions are scoped to it so
    /// a second account controlling the same machine cannot reach them.
    pub(crate) fn account(&self) -> &str {
        &self.handle.account
    }
    pub(crate) fn begin_stream(&self, track: usize) -> anyhow::Result<Self> {
        let mut state = lock(&self.handle.ownership);
        anyhow::ensure!(self.current(&state), "本次被控许可已失效");
        let generation = state.stream_generations.entry(track).or_default();
        *generation = generation.wrapping_add(1);
        let mut lease = self.clone();
        lease.track = track;
        lease.stream_generation = Some(*generation);
        Ok(lease)
    }
    pub(crate) fn clear_stream(&self) {
        let mut state = lock(&self.handle.ownership);
        if self.current_owner(&state) {
            state.status.streams.remove(&self.track);
            let generation = state.stream_generations.entry(self.track).or_default();
            *generation = generation.wrapping_add(1);
            update_media_summary(&mut state.status);
        }
    }
    pub(crate) fn video(&self, encoding: Option<ActiveEncoding>) {
        self.modify(|state| {
            state.status.streams.entry(self.track).or_default().video = encoding;
            update_media_summary(&mut state.status);
        });
    }
    pub(crate) async fn prepare_media(
        &self,
        screen: capture::Screen,
        gpu_compatibility: bool,
    ) -> anyhow::Result<Arc<super::desktop::Capabilities>> {
        let lease = self.clone();
        self.handle
            .media
            .prepare(screen, gpu_compatibility, move || lease.requested())
            .await
    }
    fn runtime_valid(&self) -> bool {
        !crate::platform::suspend::state().suspended
            && self.power_epoch.is_none_or(crate::platform::suspend::valid)
            && self.stop.as_ref().is_none_or(|stop| !stop.is_cancelled())
            && self
                .assistance
                .as_ref()
                .is_none_or(|stop| !stop.is_cancelled())
    }
    fn current(&self, state: &Ownership) -> bool {
        self.current_owner(state) && self.runtime_valid()
    }
    fn status_current(&self, state: &Ownership) -> bool {
        // 房间级租约在仅靠远程协助或白名单保持在线时，总开关为关闭状态也要允许上报 ready/error。
        if self.slot.is_none() && !self.admitted {
            state.active
                && want_online(state)
                && self.permission == state.permission
                && self.runtime_valid()
        } else {
            self.current(state)
        }
    }
    fn modify_status(&self, update: impl FnOnce(&mut Ownership)) {
        let mut state = lock(&self.handle.ownership);
        if self.status_current(&state) {
            update(&mut state);
        }
    }
    fn current_owner(&self, state: &Ownership) -> bool {
        state.active
            && (state.allowed || self.admitted)
            && self.permission == state.permission
            && match self.slot {
                None => true,
                Some(LeaseSlot::Primary(m)) => m == state.media,
                Some(LeaseSlot::Terminal(t)) => t == state.terminal_gen,
            }
            && self
                .stream_generation
                .is_none_or(|g| state.stream_generations.get(&self.track) == Some(&g))
    }
    fn modify(&self, update: impl FnOnce(&mut Ownership)) {
        let mut state = lock(&self.handle.ownership);
        if self.current(&state) {
            update(&mut state);
        }
    }
    /// 按主控设备 ID 判一次许可。判定通过后这条 lease 不再随总开关失效，
    /// 「总开关关掉、只放行某几台」才算数。
    pub(crate) fn admit(&self, controller: &str) -> anyhow::Result<Self> {
        // 标识由主控自报，必须先按 `controller()` 同样的口径校验：一个空串或
        // 随便编的 ID 查不到条目就会落到「跟随全局」，把禁止绕过去。
        anyhow::ensure!(
            crate::account::api::validate_device_id(controller).is_ok(),
            "主控设备标识无效"
        );
        let mut lease = self.clone();
        let state = lock(&self.handle.ownership);
        anyhow::ensure!(state.active, "本次被控许可已失效");
        anyhow::ensure!(
            super::policy::admits(&state.policies, controller, state.allowed),
            "本机已禁止这台设备控制"
        );
        lease.admitted = true;
        Ok(lease)
    }
    pub(crate) fn peer_lease(&self) -> anyhow::Result<SessionLease> {
        let power = crate::platform::suspend::Bound::new()?;
        let mut state = lock(&self.handle.ownership);
        anyhow::ensure!(self.current(&state), "本次被控许可已失效");
        anyhow::ensure!(!state.updating, "被控端正在更新，请稍后重新连接");
        anyhow::ensure!(!state.power_executing, "被控端正在执行电源操作");
        state.media = state.media.wrapping_add(1);
        finish_session(&mut state);
        state.status.session_active = true;
        state.status.connection = Some(ConnectionInfo {
            session_id: uuid::Uuid::new_v4().simple().to_string(),
            ..Default::default()
        });
        state.status.assistance = self.is_assistance();
        state.status.error = None;
        Ok(SessionLease(Self {
            handle: self.handle.clone(),
            permission: self.permission,
            admitted: self.admitted,
            slot: Some(LeaseSlot::Primary(state.media)),
            track: 0,
            stream_generation: None,
            stop: None,
            assistance: self.assistance.clone(),
            power_epoch: Some(power.epoch()),
            arbiter: self.arbiter.clone(),
        }))
    }
    pub(crate) fn terminal_lease(&self) -> anyhow::Result<SessionLease> {
        let power = crate::platform::suspend::Bound::new()?;
        let mut state = lock(&self.handle.ownership);
        anyhow::ensure!(self.current(&state), "本次被控许可已失效");
        anyhow::ensure!(!state.updating, "被控端正在更新，请稍后重新连接");
        anyhow::ensure!(!state.power_executing, "被控端正在执行电源操作");
        state.terminal_gen = state.terminal_gen.wrapping_add(1);
        let connection = ConnectionInfo {
            session_id: uuid::Uuid::new_v4().simple().to_string(),
            terminal: true,
            ..Default::default()
        };
        state.terminal_connection = Some(connection.clone());
        state.terminal_connected = false;
        state.terminal_connected_since = None;
        state.terminal_message.clear();
        if !primary_active(&state) {
            finish_session(&mut state);
            state.status.session_active = true;
            state.status.connection = Some(connection);
            state.status.assistance = false;
            state.status.error = None;
        }
        Ok(SessionLease(Self {
            handle: self.handle.clone(),
            permission: self.permission,
            admitted: self.admitted,
            slot: Some(LeaseSlot::Terminal(state.terminal_gen)),
            track: 0,
            stream_generation: None,
            stop: None,
            assistance: self.assistance.clone(),
            power_epoch: Some(power.epoch()),
            arbiter: self.arbiter.clone(),
        }))
    }
    pub(crate) fn finish(&self) {
        let mut state = lock(&self.handle.ownership);
        if self.current_owner(&state) {
            match self.slot {
                Some(LeaseSlot::Primary(_)) => {
                    state.media = state.media.wrapping_add(1);
                    finish_session(&mut state);
                    // 主桌面结束时若终端租约仍在运行，将宿主的活跃连接展示回落到终端。
                    if let Some(terminal_connection) = state.terminal_connection.clone() {
                        state.status.session_active = true;
                        state.status.connection = Some(terminal_connection);
                        state.status.connected = state.terminal_connected;
                        state.connected_since = state.terminal_connected_since;
                        state.status.assistance = false;
                        state.status.message = if state.terminal_message.is_empty() {
                            "正在被远程访问".into()
                        } else {
                            state.terminal_message.clone()
                        };
                    } else {
                        state.status.message = "等待连接".into();
                    }
                }
                Some(LeaseSlot::Terminal(_)) => {
                    state.terminal_gen = state.terminal_gen.wrapping_add(1);
                    clear_terminal_snapshot(&mut state);
                    if !primary_active(&state) {
                        finish_session(&mut state);
                        state.status.message = "等待连接".into();
                    }
                }
                None => {
                    clear_terminal_snapshot(&mut state);
                    finish_session(&mut state);
                    state.status.message = "等待连接".into();
                }
            }
        }
    }
    pub(crate) fn source(&self, screen: &capture::Screen, backend: &str) {
        self.modify(|state| {
            let stream = state.status.streams.entry(self.track).or_default();
            stream.capture = Some(backend.into());
            stream.screen = Some(screen.clone());
            update_media_summary(&mut state.status);
        });
    }
    pub(crate) fn encoder(
        &self,
        implementation: i32,
        maximum: (u32, u32),
        screen: &capture::Screen,
        capture: &str,
    ) {
        self.modify(|state| {
            let stream = state.status.streams.entry(self.track).or_default();
            stream.encoder = Some((implementation, maximum));
            stream.capture = Some(capture.into());
            stream.screen = Some(screen.clone());
            update_media_summary(&mut state.status);
        });
    }
    pub(crate) fn requested(&self) -> bool {
        self.current(&lock(&self.handle.ownership))
    }
    /// 许可代数是否还有效且当前仍需要在线。不看总开关——按设备或协助的判定还没做过。
    pub(crate) fn permitted(&self) -> bool {
        let state = lock(&self.handle.ownership);
        state.active && want_online(&state) && self.permission == state.permission
    }
    pub(crate) fn updating(&self) -> bool {
        lock(&self.handle.ownership).updating
    }
    pub(crate) fn update(&self, ready: bool, connected: bool, message: impl Into<String>) {
        let message = message.into();
        self.modify_status(|state| {
            if self.is_terminal() {
                state.terminal_connected = connected;
                state.terminal_message = message.clone();
                if connected && state.terminal_connected_since.is_none() {
                    state.terminal_connected_since = Some(std::time::Instant::now());
                }
                if primary_active(state) {
                    return;
                }
            }
            Handle::update_locked(state, ready, connected, message);
        });
    }
    pub(crate) fn frame(&self) {
        self.modify(|state| {
            state.status.error = None;
            state.status.message = "正在被远程访问".into();
        });
    }
    pub(crate) fn audio_status(&self, audio: super::audio::Status) {
        self.modify(|state| state.status.audio = audio);
    }
    pub(crate) fn clipboard_settings(&self) -> super::clipboard::Settings {
        self.handle.clipboard_settings()
    }
    /// 当前会话生效的敏感窗口保护策略；远程协助始终适用，普通会话仅在开启“全部连接生效”时适用。
    pub(crate) fn window_protection(&self) -> Option<super::assist::WindowProtection> {
        if !self.requested() {
            return None;
        }
        let policy = self.handle.assistance.window_protection();
        policy.applies_to(self.is_assistance()).then_some(policy)
    }
    /// 宿主输入引擎实际生效的窗口拦截策略：在敏感窗口保护之上，远程协助、
    /// 敏感窗口保护开启或用户开启 `block_remote_self_control` 时，额外拦截
    /// 对 OpenUUYC 自身窗口的远端键鼠操作以防静默篡改设置。
    pub(crate) fn input_window_protection(&self) -> Option<super::assist::WindowProtection> {
        if !self.requested() {
            return None;
        }
        let base = self.window_protection();
        let block_self = self.is_assistance()
            || base.is_some()
            || lock(&self.handle.ownership).block_remote_self_control;
        if !block_self {
            return base;
        }
        let self_exe = std::env::current_exe()
            .ok()
            .and_then(|p| {
                p.file_name()
                    .map(|n| n.to_string_lossy().to_ascii_lowercase())
            })
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| "openuuyc.exe".to_owned());
        let mut merged = base.unwrap_or_else(|| super::assist::WindowProtection {
            enabled: true,
            apply_to_all_sessions: true,
            mask_system_previews: false,
            ..Default::default()
        });
        merged.enabled = true;
        merged.add_process(&self_exe, "OpenUUYC");
        Some(merged)
    }
    pub(crate) fn port_changes(&self) -> watch::Receiver<u64> {
        self.handle.port_changed.subscribe()
    }
    pub(crate) fn port_policy(&self) -> (bool, u64) {
        let state = lock(&self.handle.ownership);
        (
            self.current(&state)
                && self.assistance.is_none()
                && !self.handle.guest
                && state.port_mapping,
            state.port_revision,
        )
    }
    /// Whether this lease may open a shell on the controlled machine.
    ///
    /// A terminal is a shell, so it is refused for guest assistance and for
    /// a controller that is not currently the active one, exactly like the
    /// other privileged grants.
    pub(crate) fn terminal_allowed(&self) -> bool {
        let state = lock(&self.handle.ownership);
        self.current(&state) && self.assistance.is_none() && !self.handle.guest && state.terminal
    }
    /// 本次许可是否也能接入本机自己开的 shell；见
    /// [`Handle::terminal_local_allowed`]。
    pub(crate) fn terminal_local_allowed(&self) -> bool {
        let state = lock(&self.handle.ownership);
        self.current(&state)
            && self.assistance.is_none()
            && !self.handle.guest
            && state.terminal
            && state.terminal_local
    }
    /// 本次许可是否允许主控端在远程终端中按需开启管理员权限会话。
    pub(crate) fn terminal_admin_allowed(&self) -> bool {
        let state = lock(&self.handle.ownership);
        self.current(&state)
            && self.assistance.is_none()
            && !self.handle.guest
            && state.terminal
            && state.remote_terminal_admin
    }
    /// 记录这条终端连接是否正处在本机自己开的 shell 里，供访问提示使用。
    pub(crate) fn terminal_on_local(&self, attached: bool) {
        self.modify(|state| {
            if self.is_terminal() {
                if let Some(connection) = state.terminal_connection.as_mut() {
                    connection.local_terminal = attached;
                }
                if primary_active(state) {
                    return;
                }
            }
            if let Some(connection) = state.status.connection.as_mut() {
                connection.local_terminal = attached;
            }
        });
    }
    pub(crate) fn port_status(&self, status: crate::features::port_mapping::host::Status) {
        self.modify(|s| s.status.ports = status);
    }
    pub(crate) fn diagnostic_input(&self) -> crate::diagnostics::bundle::Input {
        let status = self.handle.status();
        let mut private_values = vec![self.handle.scope.clone()];
        if !self.handle.account.is_empty() && self.handle.account != "guest" {
            private_values.push(self.handle.account.clone());
        }
        if !self.handle.device.is_empty() {
            private_values.push(self.handle.device.clone());
        }
        if let Some(connection) = &status.connection {
            if !connection.device_id.is_empty() {
                private_values.push(connection.device_id.clone());
            }
            if !connection.client_id.is_empty() {
                private_values.push(connection.client_id.clone());
            }
        }
        crate::diagnostics::bundle::Input {
            summary: serde_json::json!({"host": status, "source": "remote_host"}),
            private_values,
        }
    }
    pub(crate) fn file_access(&self) -> bool {
        self.requested()
            && self.assistance.is_none()
            && !self.handle.guest
            && self.handle.file_transfer_allowed()
    }
    pub(crate) fn file_scope(&self) -> String {
        let state = lock(&self.handle.ownership);
        format!(
            "{}:{}",
            self.handle.scope,
            state
                .status
                .connection
                .as_ref()
                .map_or("", |c| c.device_id.as_str())
        )
    }
    pub(crate) fn file_notices(
        &self,
        updates: Vec<crate::features::file_transfer::host::notices::Notice>,
    ) {
        if updates.is_empty() {
            return;
        }
        let mut state = lock(&self.handle.ownership);
        // Permit this owner's final cancellation report, but never resurrect an old account/session.
        if !self.current_owner(&state) {
            return;
        }
        let notices = &mut state.status.file_transfers;
        let now = chrono::Utc::now().timestamp();
        notices.retain(|v| v.state == 0 || now.saturating_sub(v.updated) < 120);
        for value in updates {
            if let Some(old) = notices.iter_mut().find(|n| n.id == value.id) {
                *old = value;
            } else {
                if notices.len() >= 24 {
                    let index = notices.iter().position(|n| n.state != 0).unwrap_or(0);
                    notices.remove(index);
                }
                notices.push(value);
            }
        }
    }
    pub(crate) fn file_status(&self, status: super::files::Status) {
        self.modify(|s| s.status.files = status);
    }
    pub(crate) fn clipboard_status(&self, status: super::clipboard::Status) {
        self.modify(|s| s.status.clipboard = status);
    }
    pub(crate) fn microphone_status(&self, microphone: super::microphone::Status) {
        self.modify(|state| state.status.microphone = microphone);
    }
    pub(crate) fn input_status(&self, backend: Option<&str>, error: Option<String>) {
        self.modify(|state| {
            // Input failures otherwise only change a status field; record each
            // transition so a controller that "cannot move anything" can be
            // explained from the log.
            if state.status.input_backend.as_deref() != backend {
                tracing::info!(backend, "host input backend");
            }
            if state.status.input_error != error {
                match &error {
                    Some(error) => tracing::warn!(backend, %error, "host input failed"),
                    None => tracing::info!(backend, "host input recovered"),
                }
            }
            state.status.input_backend = backend.map(str::to_owned);
            state.status.input_error = error;
        });
    }
    pub(crate) fn privacy_mode(&self, mode: i32) {
        self.modify(|state| {
            state.status.privacy_mode = mode;
        });
    }
    pub(crate) fn direct_display_status(&self, status: DirectDisplayStatus) {
        self.modify(|state| {
            state.status.direct_display = status;
        });
    }
    pub(crate) fn set_mcp_activity(&self, activity: Option<String>) {
        self.modify(|state| {
            state.status.mcp_activity = activity;
        });
    }
    pub(crate) fn assist_temp_exec(&self) -> bool {
        let state = lock(&self.handle.ownership);
        self.current(&state) && self.assistance.is_some() && state.status.assist_temp_exec
    }
    pub(crate) fn assist_temp_files(&self) -> bool {
        let state = lock(&self.handle.ownership);
        self.current(&state) && self.assistance.is_some() && state.status.assist_temp_files
    }
    pub(crate) fn set_privacy_emergency(&self, cb: Arc<dyn Fn() -> bool + Send + Sync>) {
        self.modify(|state| {
            state.privacy_emergency = Some(cb);
        });
    }
    pub(crate) fn recovery_failed(&self, error: impl Into<String>) {
        let mut state = lock(&self.handle.ownership);
        if self.slot == Some(LeaseSlot::Primary(state.media)) {
            state.status.error = Some(error.into());
        }
    }
    pub(crate) fn fail(&self, error: impl Into<String>) {
        let error = error.into();
        self.modify_status(|state| {
            tracing::warn!(track = self.track, %error, "host media operation failed");
            if self.is_terminal() && primary_active(state) {
                return;
            }
            state.status.error = Some(error);
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_handle() -> (Handle, Lease) {
        let handle = Handle::default();
        {
            let mut state = lock(&handle.ownership);
            state.allowed = true;
            state.terminal = true;
            state.permission = 1;
        }
        let lease = handle.lease(&AccessRequest { generation: 1 });
        (handle, lease)
    }

    #[test]
    fn primary_and_terminal_leases_coexist_in_either_order() {
        let (handle, lease) = test_handle();
        let primary = lease.peer_lease().expect("primary lease");
        primary.controller("dev-ctrl", "c1", false);
        primary.update(true, true, "正在被远程访问");
        let terminal = lease.terminal_lease().expect("terminal lease");
        terminal.controller("dev-ctrl", "c2", true);
        terminal.update(true, false, "正在准备被控终端…");

        assert!(primary.requested(), "terminal lease must not revoke primary");
        assert!(terminal.requested());
        let status = handle.status();
        assert!(status.connected);
        assert_eq!(status.message, "正在被远程访问");
        assert!(
            status.connection.as_ref().is_some_and(|c| !c.terminal),
            "terminal metadata must not overwrite active primary connection"
        );

        drop(terminal);
        assert!(primary.requested(), "releasing terminal keeps primary alive");
        let status = handle.status();
        assert!(status.session_active);
        assert!(status.connection.as_ref().is_some_and(|c| !c.terminal));

        drop(primary);
        let status = handle.status();
        assert!(!status.session_active);
        assert!(status.connection.is_none());

        // 反向顺序：终端先连，桌面后连
        let terminal = lease.terminal_lease().expect("terminal first");
        terminal.controller("dev-ctrl", "c3", true);
        let primary = lease.peer_lease().expect("primary second");
        primary.controller("dev-ctrl", "c4", false);
        assert!(terminal.requested(), "primary lease must not revoke terminal");
        assert!(primary.requested());
        assert!(
            handle
                .status()
                .connection
                .as_ref()
                .is_some_and(|c| !c.terminal)
        );
    }

    #[test]
    fn disconnect_and_disable_terminal_revoke_terminal_lease() {
        let (handle, lease) = test_handle();
        let primary = lease.peer_lease().expect("primary");
        primary.controller("dev-ctrl", "c1", false);
        let terminal = lease.terminal_lease().expect("terminal");

        assert!(terminal.requested());
        handle.set_terminal_allowed(false).expect("disable terminal");
        assert!(!terminal.requested(), "disabling terminal revokes terminal lease");
        assert!(primary.requested(), "disabling terminal keeps primary lease alive");

        {
            let mut state = lock(&handle.ownership);
            state.terminal = true;
        }
        let terminal2 = lease.terminal_lease().expect("re-acquire terminal");
        assert!(terminal2.requested());
        let sid = handle
            .status()
            .connection
            .expect("active primary connection")
            .session_id;
        assert!(disconnect_session(&mut lock(&handle.ownership), &sid, false));
        assert!(!primary.requested());
        assert!(!terminal2.requested());
    }

    #[test]
    fn primary_disconnect_falls_back_to_active_terminal_status() {
        let (handle, lease) = test_handle();
        let primary = lease.peer_lease().expect("primary");
        primary.controller("aa11bb22cc33dd44", "c1", false);
        primary.update(true, true, "正在被远程访问");
        let terminal = lease.terminal_lease().expect("terminal");
        terminal.controller("aa11bb22cc33dd44", "c2", true);
        terminal.update(true, true, "正在准备被控终端…");
        terminal.terminal_on_local(true);

        // 先结束主桌面：终端仍在，宿主状态应回落到终端会话且保持可断开。
        drop(primary);
        assert!(terminal.requested(), "terminal lease stays active after primary ends");
        let status = handle.status();
        assert!(status.session_active);
        assert!(status.connected);
        assert_eq!(status.message, "正在准备被控终端…");
        assert!(
            status
                .connection
                .as_ref()
                .is_some_and(|c| c.terminal && c.device_id == "aa11bb22cc33dd44" && c.local_terminal)
        );
        assert!(status.disconnect_target().is_some());

        // 再结束终端：彻底回到等待连接。
        drop(terminal);
        let status = handle.status();
        assert!(!status.session_active);
        assert!(status.connection.is_none());
        assert!(status.disconnect_target().is_none());
    }

    #[test]
    fn room_lease_updates_ready_when_only_assistance_is_enabled() {
        let handle = Handle::default();
        let settings = super::super::assist::Settings {
            enabled: true,
            mode: super::super::assist::Mode::Confirmation,
            ..Default::default()
        };
        handle.set_assistance(settings).expect("enable assistance");
        assert!(!handle.allowed());
        assert!(handle.requested());

        let permission = lock(&handle.ownership).permission;
        let lease = handle.lease(&AccessRequest {
            generation: permission,
        });
        assert!(lease.permitted());

        lease.update(true, false, "等待连接");
        let status = handle.status();
        assert!(status.ready);
        assert_eq!(status.message, "等待连接");

        lease.fail("模拟启用失败");
        assert_eq!(handle.status().error.as_deref(), Some("模拟启用失败"));

        // 未经 admit/for_assistance 放行的房间级租约仍不能直接建立会话。
        assert!(lease.peer_lease().is_err());
    }

    #[test]
    fn assistance_lease_allows_peer_session_when_allow_control_is_disabled() {
        let handle = Handle::default();
        let settings = super::super::assist::Settings {
            enabled: true,
            mode: super::super::assist::Mode::Confirmation,
            ..Default::default()
        };
        handle
            .set_assistance(settings.clone())
            .expect("enable assistance");
        let mut snapshot = handle.assistance.snapshot();
        snapshot.ready = true;
        handle.assistance.replace(snapshot);

        let permission = lock(&handle.ownership).permission;
        let lease = handle.lease(&AccessRequest {
            generation: permission,
        });
        let primary = lease
            .for_assistance()
            .expect("assistance admission")
            .peer_lease()
            .expect("assistance peer lease");
        assert!(primary.requested());

        let mut off = settings;
        off.enabled = false;
        handle.set_assistance(off).expect("disable assistance");
        assert!(!primary.requested());
        assert!(!lease.permitted());
    }

    #[test]
    fn room_lease_updates_ready_when_only_device_whitelist_is_enabled() {
        let handle = Handle::default();
        let device = "aa11bb22cc33dd44";
        handle
            .set_device_policy(device, super::super::policy::DevicePolicy::Allow)
            .expect("allow single device");
        assert!(!handle.allowed());
        assert!(handle.requested());

        let permission = lock(&handle.ownership).permission;
        let lease = handle.lease(&AccessRequest {
            generation: permission,
        });
        assert!(lease.permitted());

        lease.update(true, false, "等待连接");
        assert!(handle.status().ready);
        assert!(lease.peer_lease().is_err());

        let admitted = lease.admit(device).expect("whitelist admit");
        let primary = admitted.peer_lease().expect("whitelist peer lease");
        assert!(primary.requested());
        drop(primary);

        handle
            .set_device_policy(device, super::super::policy::DevicePolicy::Follow)
            .expect("revoke single device");
        assert!(!lease.permitted());
        lease.update(false, false, "不应被旧租约覆盖");
        assert!(handle.status().ready);
    }
}
