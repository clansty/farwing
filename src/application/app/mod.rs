//! Native graphical device center and host-presence lifecycle.
mod media_preferences;

use crate::account::api::{DeviceInfo, DeviceList};
use crate::account::edition::{DeviceKey, Edition, EditionSettings};
use crate::account::login::{self, LoginProgress};
use crate::media::{
    CodecPreference, ConnectionMediaOptions, FrameRateChoice, LocalDisplayInfo, TransportChoice,
    detect_local_display,
};
use crate::session::presence::PresenceState;
use anyhow::{Context, Result};
use assist::{AssistOperation, AssistUi};
use email::{EmailForm, GoogleForm};
use messages::{DeviceMutation, GuiCommand, GuiEvent, MutationOutcome};
use phone::{LoginMethod, PhoneForm};
use runtime::GuiWorker;
use std::sync::Arc;
use std::sync::mpsc::Sender;
use std::time::{Duration, Instant};
use tokio::task::JoinHandle;
use view::{CenterUi, configure_visuals};

mod assist;
pub(crate) mod assist_link;
mod catalog;
mod controlled_caption;
pub(crate) mod device_status;
mod device_sync;
mod diagnostics;
mod email;
pub(crate) mod notifications;

pub mod instance;
#[cfg(windows)]
pub(crate) mod maintenance;
mod phone;
mod power;
mod tags;
mod tray_startup;
mod updates;
mod view;

const WORKER_TICK: Duration = Duration::from_millis(250);

pub struct GuiOptions {
    pub background: bool,
    pub resume_resident: bool,
    pub media: ConnectionMediaOptions,
    pub startup_warning: Option<String>,
    /// 系统按 `uuremote://` 或 `stardesk://` 协议注册拉起的协助链接，原样交给界面。
    pub link: Option<String>,
}

pub fn run(options: GuiOptions) -> Result<()> {
    // Gamescope 里没有桌面会话替我们拉起钱包，得在开图形、读账号之前先把
    // 凭据服务叫醒。
    #[cfg(target_os = "linux")]
    crate::platform::linux::gamescope::prepare_wallet();
    #[cfg(windows)]
    if !options.resume_resident
        && matches!(
            crate::platform::windows::host_service::resident::paused(),
            Ok(true)
        )
    {
        return Ok(());
    }
    // The installed Windows service's user-side backend and its migration
    // recovery; Linux has no installed service.
    #[cfg(windows)]
    let _user_backend = crate::platform::windows::host_service::user_backend::Server::start()?;
    #[cfg(windows)]
    let _migration = crate::platform::windows::components::migration::UserRecovery::start();
    // 接管过 `uuremote://` 的话，把注册的命令改回当前这份程序（更新或换目录之后
    // 路径会变）。没接管过就什么都不做，不能因为启动一次就去抢别人的协议。
    #[cfg(windows)]
    crate::platform::windows::assist_link::retarget_on_start();
    let _shortcuts = crate::application::viewer_shortcuts::Watcher::new()?;
    crate::features::host::displays::fallback::start_background();
    // 终端会话由这个进程托管。把表建起来，`gui --background` 这种连窗口都
    // 不建的实例也要能提供本机 attach 的 socket。
    crate::features::host::terminal::shared();
    let (local_display, display_warning) = match detect_local_display() {
        Ok(display) => (display, None),
        Err(error) => (
            LocalDisplayInfo::FALLBACK,
            Some(format!(
                "显示器探测失败（{error:#}），暂用 1920×1080 @ 60 Hz"
            )),
        ),
    };
    let display_warning = match (display_warning, options.startup_warning) {
        (Some(a), Some(b)) => Some(format!("{a}；{b}")),
        (a, b) => a.or(b),
    };
    let (viewer_window_mode, mode_warning) =
        match crate::application::viewer::ViewerWindowMode::load() {
            Ok(mode) => (mode, None),
            Err(error) => (
                crate::application::viewer::ViewerWindowMode::default(),
                Some(format!("读取设备窗口模式失败，暂用共享窗口：{error:#}")),
            ),
        };
    let display_warning = match (display_warning, mode_warning) {
        (Some(a), Some(b)) => Some(format!("{a}；{b}")),
        (a, b) => a.or(b),
    };
    options
        .media
        .resolve(local_display)
        .context("invalid initial GUI media options")?;

    let background = options.background && options.link.is_none();
    let tray_on_start = tray_startup::show_on_launch(background, || {
        #[cfg(windows)]
        {
            use crate::platform::windows::host_service::startup::{self, State};
            match startup::state() {
                Ok(state) => state == State::Enabled,
                Err(error) => {
                    tracing::warn!(%error, "login startup state unreadable; deferring tray");
                    false
                }
            }
        }
        #[cfg(not(windows))]
        {
            // Linux 无服务级 user-background 模式，显式 --background 时保持托盘可用。
            true
        }
    });
    let viewport = egui::ViewportBuilder::default()
        .with_visible(!background)
        .with_title(format!("{} · 控制中心", crate::APP_NAME))
        .with_icon(crate::ui::branding::icon(false))
        .with_inner_size([1180.0, 760.0])
        .with_min_inner_size([1024.0, 720.0]);
    crate::ui::run(
        crate::ui::WindowConfig {
            viewport,
            centered: true,
            notification: false,
            floating: false,
            tray_on_start,
        },
        Box::new(move |ctx, graphics| {
            configure_visuals(ctx);
            ctx.request_repaint();
            let mut app = DeviceCenterApp::new(
                ctx,
                local_display,
                options.media,
                viewer_window_mode,
                display_warning,
                options.resume_resident,
            );
            if let Some(graphics) = graphics {
                app.diagnostics.graphics.push(graphics);
            }
            // 投递箱是进程级的，界面建好之后投；第一帧就会去取。
            if let Some(uri) = &options.link {
                assist_link::receive(uri);
            }
            Box::new(app)
        }),
    )
}
/// A Windows toast button relaunches the program with its protocol URI; Linux
/// desktop notifications report their actions to the running process.
#[cfg(windows)]
pub fn notification_activation(uri: &str) -> Result<()> {
    notifications::Action::parse(uri)?;
    instance::deliver_uri(uri)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum StartupStage {
    #[default]
    Identity,
    Credentials,
    Media,
    Device,
    Account,
    Devices,
}
impl StartupStage {
    const ALL: [Self; 6] = [
        Self::Identity,
        Self::Credentials,
        Self::Media,
        Self::Device,
        Self::Account,
        Self::Devices,
    ];
    fn index(self) -> usize {
        match self {
            Self::Identity => 0,
            Self::Credentials => 1,
            Self::Media => 2,
            Self::Device => 3,
            Self::Account => 4,
            Self::Devices => 5,
        }
    }
    fn title(self) -> &'static str {
        match self {
            Self::Identity => "读取本机身份",
            Self::Credentials => "读取登录凭据",
            Self::Media => "检查本机媒体能力",
            Self::Device => "初始化设备会话",
            Self::Account => "校验账号登录状态",
            Self::Devices => "获取设备清单",
        }
    }
    fn detail_for(self, edition: Edition) -> String {
        let brand = edition.brand_name();
        match self {
            Self::Identity => "正在读取系统凭据库中的本机身份并启动会话服务。".into(),
            Self::Credentials => "正在读取已保存的账号凭据，准备恢复上次登录。".into(),
            Self::Media => "正在检查显示器和视频编码能力，完成后连接将复用检查结果。".into(),
            Self::Device => format!("正在与 {brand} 服务同步本机身份，建立设备会话。"),
            Self::Account => format!("正在向 {brand} 服务验证已保存的登录凭据并读取账号信息。"),
            Self::Devices => "正在获取账号设备列表和在线状态，首批设备就绪后进入主界面。".into(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum LaunchMode {
    Desktop,
    AudioOnly,
    AppWindows,
}

impl LaunchMode {
    fn from_flags(audio_only: bool) -> Self {
        if audio_only {
            Self::AudioOnly
        } else {
            Self::Desktop
        }
    }

    fn apply_options(self, base: ConnectionMediaOptions) -> ConnectionMediaOptions {
        match self {
            Self::Desktop => ConnectionMediaOptions {
                audio_only: false,
                window_atlas_only: false,
                ..base
            },
            Self::AudioOnly => ConnectionMediaOptions {
                audio_only: true,
                window_atlas_only: false,
                ..base
            },
            Self::AppWindows => ConnectionMediaOptions {
                audio_only: false,
                window_atlas_only: true,
                ..base
            },
        }
    }
}

pub(super) struct EditionState {
    pub edition: Edition,
    pub devices: Option<DeviceList>,
    pub catalog: Option<catalog::Catalog>,
    pub catalog_error: Option<String>,
    pub extra_details: std::collections::HashMap<
        String,
        std::result::Result<crate::account::api::DeviceDetail, String>,
    >,
    pub detail_pending: Option<String>,
    pub account_name: String,
    pub membership_profile:
        Option<tokio::sync::watch::Receiver<Option<crate::account::membership::Profile>>>,
    pub assist: AssistUi,
    pub mutation_pending: bool,
    pub queued_mutation: Option<DeviceMutation>,
    pub presence: PresenceState,
    pub host: Option<crate::features::host::Handle>,
    pub refreshed_at: Option<Instant>,
    pub refresh_pending: bool,
    pub logout_pending: bool,
    pub logout_sent: bool,
    pub login_generation: u64,
    pub qr_generation: u64,
    pub qr_running: bool,
    pub phone: PhoneForm,
    pub email: EmailForm,
    pub google: GoogleForm,
    pub login_restoring: bool,
    pub startup_stage: StartupStage,
    pub startup_stage_since: Instant,
    pub login_running: bool,
    pub login_status: String,
    pub login_qr: Option<egui::TextureHandle>,
    pub login_error: Option<String>,
}

impl EditionState {
    fn new(edition: Edition) -> Self {
        Self {
            edition,
            devices: None,
            catalog: None,
            catalog_error: None,
            extra_details: Default::default(),
            detail_pending: None,
            account_name: String::new(),
            membership_profile: None,
            assist: AssistUi::default(),
            mutation_pending: false,
            queued_mutation: None,
            presence: PresenceState::Connecting,
            host: None,
            refreshed_at: None,
            refresh_pending: true,
            logout_pending: false,
            logout_sent: false,
            login_generation: 0,
            qr_generation: 0,
            qr_running: false,
            phone: PhoneForm::default(),
            email: EmailForm::default(),
            google: GoogleForm::default(),
            login_restoring: true,
            startup_stage: StartupStage::Identity,
            startup_stage_since: Instant::now(),
            login_running: false,
            login_status: String::new(),
            login_qr: None,
            login_error: None,
        }
    }

    pub(super) fn sync_login_running(&mut self) {
        self.login_running = self.qr_running
            || self.phone.sending
            || self.phone.submitting
            || self.email.sending
            || self.email.submitting
            || self.google.running;
    }

    pub(super) fn is_signed_in(&self) -> bool {
        self.devices.is_some()
    }

    pub(super) fn reset_disabled(&mut self) {
        let generation = self.login_generation.wrapping_add(1);
        *self = Self::new(self.edition);
        self.login_generation = generation;
        self.presence = PresenceState::Offline;
        self.refresh_pending = false;
        self.login_restoring = false;
    }
}

struct DeviceCenterApp {
    brand_texture: egui::TextureHandle,
    updates: updates::UpdateCheck,
    center_ui: CenterUi,
    worker: GuiWorker,
    editions: [EditionState; 2],
    edition_settings: Option<EditionSettings>,
    needs_edition_choice: bool,
    active_login_edition: Edition,
    login_modal_edition: Option<Edition>,
    /// 设备标签：按版本命名空间存键，共享一套本地与同步目录存储。
    tags: Option<tags::Store>,
    tag_draft: Option<view::TagDraft>,
    /// 标签同步对话框里的目录草稿。
    tag_sync: Option<String>,
    diagnostics: diagnostics::LocalDiagnostics,
    power_progress: std::collections::BTreeMap<DeviceKey, power::PowerProgress>,
    pending_power: Option<power::PendingPower>,
    /// 用户在这一轮电源操作里勾了「上线后自动连接」的设备；请求受理后就交给 `PowerProgress`。
    power_auto_connect: Option<DeviceKey>,
    selected_device: Option<DeviceKey>,
    local_display: LocalDisplayInfo,
    media: ConnectionMediaOptions,
    viewer_window_mode: crate::application::viewer::ViewerWindowMode,
    media_inventory: media_preferences::Inventory,
    notifications: notifications::Center,
    status: StatusMessage,
    mcp_settings: crate::mcp::policy::LocalMcpSettings,
    /// FUSE 挂载/卸载正在进行中；主界面据此显示「正在挂载…」而不是结束按钮。
    #[cfg(target_os = "linux")]
    fuse_busy: bool,
    viewers: viewing::Registry,
    exit_requested: bool,
    exit_pending: bool,
    exit_ready: bool,
    logout_confirmation: Option<Edition>,
    takeover_confirmation: Option<(Edition, u64, DeviceInfo, LaunchMode)>,
    takeover_waiting: std::collections::VecDeque<(Edition, u64, DeviceInfo, LaunchMode)>,
}

impl DeviceCenterApp {
    fn new(
        ctx: &egui::Context,
        local_display: LocalDisplayInfo,
        media: ConnectionMediaOptions,
        viewer_window_mode: crate::application::viewer::ViewerWindowMode,
        display_warning: Option<String>,
        resume_resident: bool,
    ) -> Self {
        Self {
            brand_texture: crate::ui::branding::load_texture(ctx),
            updates: updates::UpdateCheck::start(ctx),
            center_ui: CenterUi::new(),
            viewers: Default::default(),
            worker: GuiWorker::spawn(resume_resident),
            editions: [
                EditionState::new(Edition::Domestic),
                EditionState::new(Edition::International),
            ],
            edition_settings: None,
            needs_edition_choice: false,
            active_login_edition: Edition::Domestic,
            login_modal_edition: None,
            tags: None,
            tag_draft: None,
            tag_sync: None,
            diagnostics: diagnostics::LocalDiagnostics::start(),
            power_progress: Default::default(),
            pending_power: None,
            power_auto_connect: None,
            selected_device: None,
            local_display,
            media,
            viewer_window_mode,
            media_inventory: media_preferences::Inventory::new(),
            notifications: notifications::Center::new(ctx),
            status: display_warning.map_or_else(
                || StatusMessage::info("正在读取设备并建立本机在线状态"),
                StatusMessage::warning,
            ),
            mcp_settings: crate::mcp::policy::load_local_settings(),
            #[cfg(target_os = "linux")]
            fuse_busy: false,
            exit_requested: false,
            exit_pending: false,
            exit_ready: false,
            logout_confirmation: None,
            takeover_confirmation: None,
            takeover_waiting: Default::default(),
        }
    }

    pub(super) fn edition_state(&self, edition: Edition) -> &EditionState {
        &self.editions[edition.index()]
    }

    pub(super) fn edition_mut(&mut self, edition: Edition) -> &mut EditionState {
        &mut self.editions[edition.index()]
    }

    pub(super) fn is_edition_enabled(&self, edition: Edition) -> bool {
        self.edition_settings
            .is_some_and(|settings| settings.is_enabled(edition))
    }

    pub(super) fn enabled_editions(&self) -> Vec<Edition> {
        self.edition_settings
            .map_or_else(Vec::new, |settings| settings.enabled_editions())
    }

    pub(super) fn dual_enabled(&self) -> bool {
        self.edition_settings
            .is_some_and(|settings| settings.dual_enabled())
    }

    pub(super) fn any_signed_in(&self) -> bool {
        self.enabled_editions()
            .into_iter()
            .any(|edition| self.edition_state(edition).is_signed_in())
    }

    pub(super) fn any_mutation_pending(&self) -> bool {
        self.editions.iter().any(|s| s.mutation_pending)
    }

    pub(super) fn any_logout_pending(&self) -> bool {
        self.editions.iter().any(|s| s.logout_pending)
    }

    pub(super) fn active_login_running(&self) -> bool {
        self.editions.iter().any(|s| s.login_running)
    }

    pub(super) fn select_initial_edition(&mut self, edition: Edition) {
        self.needs_edition_choice = false;
        self.active_login_edition = edition;
        self.center_ui.set_active_edition(edition);
        let state = self.edition_mut(edition);
        state.login_restoring = true;
        state.startup_stage = StartupStage::Identity;
        state.startup_stage_since = Instant::now();
        if self
            .worker
            .commands
            .send(GuiCommand::SelectInitialEdition(edition))
            .is_err()
        {
            self.status = StatusMessage::error("设备后台服务已停止");
        }
    }

    pub(super) fn set_edition_enabled(&mut self, edition: Edition, enabled: bool) {
        let Some(current) = self.edition_settings else {
            return;
        };
        let Ok(next) = current.with_enabled(edition, enabled) else {
            self.status = StatusMessage::warning("至少需要保留一个启用的服务版本");
            return;
        };
        if next == current {
            return;
        }
        if !enabled {
            self.viewers.stop_edition(edition);
            self.clear_edition_catalog(edition, None, true);
            self.edition_mut(edition).reset_disabled();
            if self.login_modal_edition == Some(edition) {
                self.login_modal_edition = None;
            }
            if self.logout_confirmation == Some(edition) {
                self.logout_confirmation = None;
            }
        } else {
            let state = self.edition_mut(edition);
            state.login_restoring = true;
            state.startup_stage = StartupStage::Identity;
            state.startup_stage_since = Instant::now();
            state.presence = PresenceState::Connecting;
            state.refresh_pending = true;
        }
        self.edition_settings = Some(next);
        self.sync_active_tabs_with_settings(next);
        if self
            .worker
            .commands
            .send(GuiCommand::SetEditions(next))
            .is_err()
        {
            self.status = StatusMessage::error("设备后台服务已停止");
        }
    }

    fn sync_active_tabs_with_settings(&mut self, settings: EditionSettings) {
        if !settings.is_enabled(self.active_login_edition) {
            self.active_login_edition = settings.first_enabled();
        }
        self.center_ui.sync_edition_tabs(settings);
    }

    fn drain_events(&mut self, ctx: &egui::Context) {
        self.updates.poll();
        self.diagnostics.poll();
        while let Ok(event) = self.worker.events.try_recv() {
            match event {
                GuiEvent::NeedsEditionChoice => {
                    self.needs_edition_choice = true;
                    for state in &mut self.editions {
                        state.login_restoring = false;
                    }
                }
                GuiEvent::EditionsChanged(settings) => {
                    self.needs_edition_choice = false;
                    self.edition_settings = Some(settings);
                    self.sync_active_tabs_with_settings(settings);
                    for edition in Edition::ALL {
                        if !settings.is_enabled(edition) {
                            self.viewers.stop_edition(edition);
                            self.clear_edition_catalog(edition, Some(ctx), true);
                            self.edition_mut(edition).reset_disabled();
                            if self.login_modal_edition == Some(edition) {
                                self.login_modal_edition = None;
                            }
                            if self.logout_confirmation == Some(edition) {
                                self.logout_confirmation = None;
                            }
                        }
                    }
                }
                GuiEvent::ExitReady(result) => {
                    self.exit_pending = false;
                    match result {
                        Ok(()) => {
                            self.exit_ready = true;
                            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                        }
                        Err(error) => {
                            self.exit_requested = false;
                            self.status = StatusMessage::error(format!("后台尚未退出：{error}"));
                            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
                        }
                    }
                }
                GuiEvent::Viewer(edition, generation, key, alias, device_id, result) => {
                    let pending = self.viewers.completed_open(&key, generation);
                    let state = self.edition_state(edition);
                    match result {
                        Ok(handle) => {
                            let closing = generation != state.login_generation
                                || state.logout_pending
                                || self.exit_requested
                                || !pending;
                            let connected_device = (!closing).then(|| key.device().cloned()).flatten();
                            if closing {
                                handle.request_close();
                            }
                            self.viewers.active.push(viewing::Session {
                                edition,
                                generation,
                                key,
                                device_id,
                                alias,
                                handle,
                                closing,
                            });
                            if let Some(device_key) = connected_device {
                                self.record_device_connected(&device_key);
                            }
                        }
                        Err(error)
                            if pending
                                && generation == state.login_generation
                                && !state.logout_pending =>
                        {
                            self.status = StatusMessage::error(error);
                        }
                        Err(_) => (),
                    }
                }
                GuiEvent::Startup(edition, generation, stage) => {
                    let state = self.edition_mut(edition);
                    if generation == state.login_generation
                        && state.login_restoring
                        && !state.logout_pending
                        && state.startup_stage != stage
                    {
                        state.startup_stage = stage;
                        state.startup_stage_since = Instant::now();
                    }
                }
                GuiEvent::Presence(edition, presence) => {
                    self.edition_mut(edition).presence = presence;
                }
                GuiEvent::Host(edition, generation, host, profile) => {
                    let state = self.edition_mut(edition);
                    if generation == state.login_generation {
                        state.host = Some(host);
                        state.membership_profile = profile;
                    }
                }
                #[cfg(target_os = "linux")]
                GuiEvent::FuseMounted(edition, generation, result) => {
                    // 无论代次都清掉忙碌态，免得换设备/重登之后卡在「正在挂载…」。
                    self.fuse_busy = false;
                    if generation == self.edition_state(edition).login_generation {
                        match result {
                            Ok(()) => {
                                self.status =
                                    StatusMessage::success("远端文件已挂载，可在文件管理器中打开")
                            }
                            Err(error) => {
                                self.status = StatusMessage::error(format!("挂载失败：{error}"))
                            }
                        }
                    }
                }
                #[cfg(target_os = "linux")]
                GuiEvent::FuseUnmounted(edition, generation, result) => {
                    self.fuse_busy = false;
                    if generation == self.edition_state(edition).login_generation
                        && let Err(error) = result
                    {
                        self.status = StatusMessage::error(format!("结束挂载失败：{error}"));
                    }
                }
                GuiEvent::PowerDispatched(edition, generation, id, action) => {
                    let state = self.edition_state(edition);
                    if generation == state.login_generation
                        && state.mutation_pending
                        && !state.logout_pending
                    {
                        self.pending_power = Some(power::PendingPower {
                            edition,
                            id,
                            action,
                            saw_offline: false,
                        });
                    }
                }
                GuiEvent::Devices(edition, generation, devices) => {
                    let ignore = {
                        let state = self.edition_state(edition);
                        !self.is_edition_enabled(edition)
                            || generation != state.login_generation
                            || state.logout_pending
                            || state.login_running
                    };
                    if ignore {
                        continue;
                    }
                    self.ensure_tags_open();
                    let back_online = self.observe_power(edition, &devices);
                    {
                        let state = self.edition_mut(edition);
                        state.devices = Some(devices);
                        state.refreshed_at = Some(Instant::now());
                        state.refresh_pending = false;
                        state.login_restoring = false;
                    }
                    self.normalize_selection();
                    if !self.status.kind.is_alert() {
                        self.status = StatusMessage::success("设备状态已刷新");
                    }
                    self.auto_connect_after_power(&back_online);
                }
                GuiEvent::Catalog(edition, generation, result, account_name) => {
                    let ignore = {
                        let state = self.edition_state(edition);
                        !self.is_edition_enabled(edition)
                            || generation != state.login_generation
                            || state.logout_pending
                            || state.login_running
                    };
                    if ignore {
                        continue;
                    }
                    self.ensure_tags_open();
                    {
                        let state = self.edition_mut(edition);
                        state.account_name = account_name;
                        match result {
                            Ok(catalog) => {
                                // The worker owns hardware freshness and has already merged deltas.
                                state.extra_details.retain(|id, _| {
                                    !catalog.groups.entries().any(|(_, d)| &d.device_id == id)
                                });
                                if state.detail_pending.as_ref().is_some_and(|id| {
                                    !catalog.groups.entries().any(|(_, d)| &d.device_id == id)
                                }) {
                                    state.detail_pending = None;
                                }
                                state.catalog = Some(catalog);
                                state.catalog_error = None;
                                state.login_restoring = false;
                            }
                            Err(error) => state.catalog_error = Some(error),
                        }
                    }
                    self.normalize_selection();
                }
                GuiEvent::MutationFinished(edition, generation, result) => {
                    {
                        let state = self.edition_state(edition);
                        if generation != state.login_generation
                            || state.logout_pending
                            || state.login_running
                        {
                            continue;
                        }
                    }
                    self.edition_mut(edition).mutation_pending = false;
                    let failed = result.is_err();
                    self.status = match result {
                        Ok(MutationOutcome::Changed { message, .. }) => {
                            StatusMessage::success(message)
                        }
                        Ok(MutationOutcome::Power(accepted)) => {
                            self.accept_power(edition, *accepted);
                            StatusMessage::info("电源请求已受理，正在观察设备状态")
                        }
                        Err(message) => StatusMessage::warning(message),
                    };
                    self.center_ui.finish_device_operation();
                    if self
                        .pending_power
                        .as_ref()
                        .is_some_and(|p| p.edition == edition)
                    {
                        self.pending_power = None;
                    }
                    if failed
                        && self
                            .power_auto_connect
                            .as_ref()
                            .is_some_and(|key| key.edition == edition)
                    {
                        // 电源请求没落地，勾过的「上线后自动连接」也就作废。
                        self.power_auto_connect = None;
                    }
                }
                GuiEvent::Detail(edition, generation, id, result) => {
                    let state = self.edition_mut(edition);
                    if generation == state.login_generation
                        && !state.logout_pending
                        && !state.login_running
                    {
                        if state.detail_pending.as_deref() == Some(id.as_str()) {
                            state.detail_pending = None;
                        }
                        state.extra_details.insert(id, result);
                    }
                }
                GuiEvent::Working(message) => {
                    if !self.any_logout_pending() && !self.status.kind.is_alert() {
                        self.status = StatusMessage::info(message);
                    }
                }
                GuiEvent::Warning(message) => {
                    self.login_restore_error(&message);
                    for state in &mut self.editions {
                        state.refresh_pending = false;
                    }
                    self.status = StatusMessage::warning(message);
                }
                GuiEvent::Error(message) => {
                    self.login_restore_error(&message);
                    for state in &mut self.editions {
                        state.refresh_pending = false;
                    }
                    self.status = StatusMessage::error(message);
                }
                GuiEvent::HostAssistFailed {
                    edition,
                    generation,
                    error,
                } => {
                    if generation == self.edition_state(edition).login_generation {
                        self.notifications.report(edition, error);
                    }
                }
                GuiEvent::SessionUnavailable(edition, message) => {
                    self.clear_edition_catalog(edition, Some(ctx), true);
                    self.status = StatusMessage::warning(message);
                    let status_text = self.status.text.clone();
                    let state = self.edition_mut(edition);
                    state.devices = None;
                    state.refresh_pending = false;
                    state.login_restoring = false;
                    state.login_error = Some(status_text);
                    state.login_status = "无法恢复登录".into();
                    state.login_qr = None;
                    self.normalize_selection();
                }
                GuiEvent::SignedOut(edition) => {
                    self.clear_edition_catalog(edition, Some(ctx), true);
                    let state = self.edition_mut(edition);
                    state.devices = None;
                    state.refresh_pending = false;
                    state.login_restoring = false;
                    state.login_error = None;
                    state.login_status.clear();
                    self.normalize_selection();
                    if !self.any_signed_in() {
                        self.status = StatusMessage::info("");
                    }
                }
                GuiEvent::LoginProgress(edition, method, generation, attempt, progress) => {
                    let state = self.edition_mut(edition);
                    if generation != state.login_generation {
                        continue;
                    }
                    match method {
                        LoginMethod::Phone => {
                            if attempt == state.phone.generation && state.phone.submitting {
                                state.phone.error = None;
                                state.phone.status = match progress {
                                    LoginProgress::SubmittingSms => "正在验证验证码…",
                                    _ => "正在准备登录…",
                                }
                                .into();
                            }
                            continue;
                        }
                        LoginMethod::Email => {
                            if attempt == state.email.generation && state.email.submitting {
                                state.email.error = None;
                                state.email.status = match progress {
                                    LoginProgress::SubmittingEmail => "正在验证邮箱验证码…",
                                    _ => "正在准备登录…",
                                }
                                .into();
                            }
                            continue;
                        }
                        LoginMethod::Google => {
                            if attempt != state.google.generation || !state.google.running {
                                continue;
                            }
                            state.google.error = None;
                            match progress {
                                LoginProgress::RegisteringDevice => {
                                    state.google.status = "正在准备本机身份…".into();
                                }
                                LoginProgress::DeviceRegistered => {
                                    state.google.status = "正在创建 Google 授权会话…".into();
                                }
                                LoginProgress::ValidatingSavedSession => {
                                    state.google.status = "正在检查已保存的登录态…".into();
                                }
                                LoginProgress::GoogleAuthReady(url) => {
                                    state.google.auth_url = Some(url.clone());
                                    if !state.google.opened_browser {
                                        ctx.open_url(egui::OpenUrl::new_tab(url));
                                        state.google.opened_browser = true;
                                    }
                                    state.google.status =
                                        "已打开浏览器，请在页面中完成 Google 登录授权".into();
                                }
                                LoginProgress::WaitingForGoogle => {
                                    state.google.status = "正在等待 Google 授权结果…".into();
                                }
                                _ => {}
                            }
                            continue;
                        }
                        LoginMethod::Qr => {}
                    }
                    if attempt != state.qr_generation || !state.qr_running {
                        continue;
                    }
                    state.login_error = None;
                    match progress {
                        LoginProgress::ValidatingSavedSession => {
                            state.login_status = "正在恢复登录…".to_owned();
                        }
                        LoginProgress::RegisteringDevice => {
                            state.login_status = "正在准备登录…".to_owned();
                        }
                        LoginProgress::DeviceRegistered => {
                            state.login_status = "正在获取二维码…".to_owned();
                        }
                        LoginProgress::QrReady(content) => match qr_texture(ctx, &content) {
                            Ok(texture) => {
                                state.login_qr = Some(texture);
                                state.login_status =
                                    format!("使用 {} 手机端扫码", edition.brand_name());
                            }
                            Err(error) => {
                                self.cancel_qr_login(edition);
                                let state = self.edition_mut(edition);
                                state.login_status = "二维码生成失败".into();
                                state.login_error = Some(format!("生成登录二维码失败：{error:#}"));
                            }
                        },
                        LoginProgress::WaitingForScan => {
                            state.login_status =
                                format!("使用 {} 手机端扫码", edition.brand_name());
                        }
                        LoginProgress::Scanned => {
                            state.login_status = "已扫码，请在手机端确认".to_owned();
                        }
                        LoginProgress::CanceledRefreshing => {
                            state.login_qr = None;
                            state.login_status = "正在刷新二维码…".to_owned();
                        }
                        LoginProgress::Confirmed => {
                            state.login_status = "正在登录…".to_owned();
                        }
                        LoginProgress::SubmittingSms
                        | LoginProgress::GoogleAuthReady(_)
                        | LoginProgress::WaitingForGoogle
                        | LoginProgress::SubmittingEmail => {
                            state.login_status = "正在登录…".into();
                        }
                    }
                }
                GuiEvent::LoginFinished(edition, method, generation, attempt, result) => {
                    if generation != self.edition_state(edition).login_generation {
                        continue;
                    }
                    match result {
                        Ok(()) => {
                            if self.login_modal_edition == Some(edition) {
                                self.login_modal_edition = None;
                            }
                            self.center_ui.guest_assist_open = false;
                            let state = self.edition_mut(edition);
                            // The worker accepted this session and invalidated
                            // old flows before exposing the new epoch.
                            state.login_generation = generation.wrapping_add(1);
                            state.qr_running = false;
                            state.login_qr = None;
                            state.phone.clear_private();
                            state.email.clear_private();
                            state.google.cancel();
                            state.login_restoring = true;
                            state.startup_stage = StartupStage::Device;
                            state.startup_stage_since = Instant::now();
                            state.login_status = "登录成功，正在加载设备…".to_owned();
                            state.refresh_pending = true;
                            state.sync_login_running();
                            self.status = StatusMessage::success(format!(
                                "{}登录成功，正在加载设备",
                                edition.label()
                            ));
                        }
                        Err(error) if method == LoginMethod::Phone => {
                            let state = self.edition_mut(edition);
                            if attempt != state.phone.generation || !state.phone.submitting {
                                continue;
                            }
                            let message = format!("{error:#}");
                            state.phone.submitting = false;
                            state.phone.status = message.clone();
                            state.phone.error = Some(message);
                        }
                        Err(error) if method == LoginMethod::Email => {
                            let state = self.edition_mut(edition);
                            if attempt != state.email.generation || !state.email.submitting {
                                continue;
                            }
                            let message = format!("{error:#}");
                            state.email.submitting = false;
                            state.email.status = message.clone();
                            state.email.error = Some(message);
                        }
                        Err(error) if method == LoginMethod::Google => {
                            let state = self.edition_mut(edition);
                            if attempt != state.google.generation || !state.google.running {
                                continue;
                            }
                            let message = format!("{error:#}");
                            state.google.running = false;
                            state.google.auth_url = None;
                            state.google.status = "Google 登录未完成".into();
                            state.google.error = Some(message.clone());
                            self.status =
                                StatusMessage::error(format!("Google 登录失败：{message}"));
                        }
                        Err(error) => {
                            let state = self.edition_mut(edition);
                            if attempt != state.qr_generation || !state.qr_running {
                                continue;
                            }
                            state.qr_running = false;
                            let message = if error.is::<login::QrExpired>()
                                || error
                                    .downcast_ref::<crate::account::api::ApiFailure>()
                                    .is_some_and(|e| e.code == 1190)
                            {
                                "二维码已过期，请刷新后重新扫码".into()
                            } else {
                                format!("{error:#}")
                            };
                            state.login_restoring = false;
                            state.login_error = Some(message.clone());
                            state.login_status = "登录未完成".to_owned();
                            self.status = StatusMessage::error(format!("登录失败：{message}"));
                        }
                    }
                }
                GuiEvent::AccountEnded(edition, message) => {
                    self.cancel_login(edition);
                    self.clear_edition_catalog(edition, Some(ctx), true);
                    for session in &mut self.viewers.active {
                        if session.edition == edition {
                            session.closing = true;
                            session.handle.request_close();
                        }
                    }
                    {
                        let state = self.edition_mut(edition);
                        state.phone.clear_private();
                        state.email.clear_private();
                        state.google.cancel();
                        state.devices = None;
                        state.presence = PresenceState::Offline;
                        state.refresh_pending = false;
                        state.login_error = Some(message.clone());
                        state.login_status = "登录已失效".into();
                    }
                    self.normalize_selection();
                    self.status = StatusMessage::warning(message);
                }
                GuiEvent::LoggedOut(edition, outcome) => {
                    self.clear_edition_catalog(edition, Some(ctx), true);
                    let status = match (outcome.remote_error, outcome.local_error) {
                        (_, Some(error)) => StatusMessage::error(format!(
                            "{}会话已停止，但本地凭据删除失败：{error}",
                            edition.label()
                        )),
                        (Some(error), None) => StatusMessage::warning(format!(
                            "已清除{}本地登录，服务端退出未确认：{error}",
                            edition.label()
                        )),
                        (None, None) => StatusMessage::success(format!(
                            "已退出{}登录，本机设备已从账号移除",
                            edition.label()
                        )),
                    };
                    let has_alert = status.kind.is_alert();
                    let status_text = status.text.clone();
                    self.status = status;
                    {
                        let state = self.edition_mut(edition);
                        state.qr_running = false;
                        state.phone.clear_private();
                        state.email.clear_private();
                        state.google.cancel();
                        state.logout_pending = false;
                        state.logout_sent = false;
                        state.devices = None;
                        state.presence = PresenceState::Offline;
                        state.login_restoring = false;
                        state.login_running = false;
                        state.login_qr = None;
                        state.login_error = has_alert.then_some(status_text);
                        state.login_status = if state.login_error.is_some() {
                            "退出未完成".into()
                        } else {
                            String::new()
                        };
                    }
                    self.normalize_selection();
                }
                // Cooldown survives cancellation of either login flow.
                GuiEvent::SmsCooldown(deadline) => {
                    self.edition_mut(Edition::Domestic).phone.resend_at = deadline;
                }
                GuiEvent::SmsCodeFinished {
                    generation,
                    attempt,
                    phone,
                    dispatched,
                    result,
                } => {
                    let state = self.edition_mut(Edition::Domestic);
                    if generation != state.login_generation
                        || attempt != state.phone.generation
                        || !state.phone.sending
                    {
                        continue;
                    }
                    state.phone.sending = false;
                    if dispatched {
                        state.phone.requested = Some(phone);
                    }
                    match result {
                        Ok(()) => {
                            state.phone.status = "验证码已发送".into();
                            state.phone.error = None;
                        }
                        Err(error) => {
                            state.phone.status = error.clone();
                            state.phone.error = Some(error);
                        }
                    }
                }
                GuiEvent::EmailCooldown(deadline) => {
                    self.edition_mut(Edition::International).email.resend_at = deadline;
                }
                GuiEvent::EmailCodeFinished {
                    generation,
                    attempt,
                    email,
                    dispatched,
                    result,
                } => {
                    let state = self.edition_mut(Edition::International);
                    if generation != state.login_generation
                        || attempt != state.email.generation
                        || !state.email.sending
                    {
                        continue;
                    }
                    state.email.sending = false;
                    if dispatched {
                        state.email.requested = Some(email);
                    }
                    match result {
                        Ok(()) => {
                            state.email.status = "验证码已发送".into();
                            state.email.error = None;
                        }
                        Err(error) => {
                            state.email.status = error.clone();
                            state.email.error = Some(error);
                        }
                    }
                }
                GuiEvent::AssistLists(edition, generation, result) => {
                    let state = self.edition_mut(edition);
                    if generation != state.login_generation
                        || state.logout_pending
                        || state.login_running
                    {
                        continue;
                    }
                    state.assist.loading = false;
                    match result {
                        Ok(lists) => {
                            if let Some(error) = &lists.code_error {
                                state.assist.list_failure(error.clone());
                            } else {
                                state.assist.last_list_error = None;
                                state.assist.user_refresh = false;
                            }
                            state.assist.lists = Some(lists);
                        }
                        Err(error) => {
                            state.assist.list_failure(error);
                        }
                    }
                }
                GuiEvent::AssistOperation(edition, generation, sequence, result) => {
                    let state = self.edition_state(edition);
                    if generation != state.login_generation
                        || sequence != state.assist.sequence
                        || state.logout_pending
                    {
                        continue;
                    }
                    self.finish_assist_operation(edition, result);
                }
            }
            for state in &mut self.editions {
                state.sync_login_running();
            }
        }

        let (finished_viewers, switched_devices) = self.viewers.finished();
        for device_key in switched_devices {
            self.record_device_connected(&device_key);
        }
        for (edition, generation, alias, result) in finished_viewers {
            tracing::info!(?edition, device = %alias, outcome = ?result, "viewing window ended");
            if generation != self.edition_state(edition).login_generation {
                continue;
            }
            self.status = match result {
                Ok(crate::session::controller::windows::ViewerEnd::Closed) => {
                    StatusMessage::success(format!("{alias} 的观看窗口已关闭"))
                }
                Ok(crate::session::controller::windows::ViewerEnd::RoomReleased) => {
                    StatusMessage::notice(format!(
                        "与 {alias} 的连接已结束，可能已被其他设备断开或接管"
                    ))
                }
                Ok(crate::session::controller::windows::ViewerEnd::TakeoverRequired(
                    device,
                    audio_only,
                )) => {
                    if !self.edition_state(edition).logout_pending && !self.exit_requested {
                        self.takeover_waiting.push_back((
                            edition,
                            generation,
                            *device,
                            LaunchMode::from_flags(audio_only),
                        ));
                    }
                    StatusMessage::info("等待确认接管")
                }
                Err(error) => StatusMessage::error(format!(
                    "{alias} 的观看窗口已停止（{error}），请查看诊断日志"
                )),
            };
            let should_refresh = {
                let state = self.edition_state(edition);
                state.devices.is_some() && !state.logout_pending
            };
            if should_refresh {
                let refreshed = self
                    .worker
                    .commands
                    .send(GuiCommand::Refresh(Some(edition)))
                    .is_ok();
                self.edition_mut(edition).refresh_pending = refreshed;
                self.request_assist_refresh_quietly(edition);
            }
        }
        if self.takeover_confirmation.is_none() && !self.exit_requested {
            while let Some(request) = self.takeover_waiting.pop_front() {
                let state = self.edition_state(request.0);
                if request.1 == state.login_generation && !state.logout_pending {
                    self.takeover_confirmation = Some(request);
                    break;
                }
            }
        }
        for edition in Edition::ALL {
            let send_logout = {
                let state = self.edition_state(edition);
                state.logout_pending && !state.logout_sent && !self.has_viewers_for(edition)
            };
            if send_logout {
                let sent = self.worker.commands.send(GuiCommand::Logout(edition)).is_ok();
                let state = self.edition_mut(edition);
                state.logout_sent = sent;
                if !sent {
                    state.logout_pending = false;
                    self.status = StatusMessage::error("设备后台服务已经停止，尚未执行账号退出");
                }
            }
        }
        for edition in Edition::ALL {
            if let Some(target) = self
                .edition_state(edition)
                .queued_mutation
                .as_ref()
                .and_then(DeviceMutation::close_target)
            {
                self.stop_device_viewers(&target);
            }
            let ready = self
                .edition_state(edition)
                .queued_mutation
                .as_ref()
                .is_some_and(|change| !self.mutation_waits(change));
            if ready {
                let change = self
                    .edition_mut(edition)
                    .queued_mutation
                    .take()
                    .unwrap();
                self.send_mutation(change);
            }
        }
    }

    fn begin_login(&mut self, edition: Edition, ctx: &egui::Context) {
        if self.maintenance_busy()
            || self.edition_state(edition).logout_pending
            || self.has_viewers_for(edition)
            || self.edition_state(edition).mutation_pending
        {
            return;
        }
        let preserved_assist = {
            let state = self.edition_mut(edition);
            (state.devices.is_none() && state.catalog.is_none())
                .then(|| std::mem::take(&mut state.assist))
        };
        self.clear_edition_catalog(edition, Some(ctx), preserved_assist.is_none());
        if let Some(assist) = preserved_assist {
            self.edition_mut(edition).assist = assist;
        }
        let (generation, attempt) = {
            let state = self.edition_mut(edition);
            state.devices = None;
            state.qr_generation = state.qr_generation.wrapping_add(1);
            state.login_restoring = false;
            state.qr_running = true;
            state.sync_login_running();
            state.login_qr = None;
            state.login_error = None;
            state.login_status = "正在准备登录…".to_owned();
            (state.login_generation, state.qr_generation)
        };
        self.normalize_selection();
        if self
            .worker
            .commands
            .send(GuiCommand::Login {
                edition,
                generation,
                attempt,
            })
            .is_err()
        {
            let state = self.edition_mut(edition);
            state.qr_running = false;
            state.sync_login_running();
            state.login_status = "登录服务不可用".into();
            state.login_error = Some("设备后台服务已经停止".to_owned());
        }
    }

    fn cancel_login(&mut self, edition: Edition) {
        let generation = {
            let state = self.edition_mut(edition);
            state.phone.cancel();
            state.email.cancel();
            state.google.cancel();
            state.qr_generation = state.qr_generation.wrapping_add(1);
            state.qr_running = false;
            state.login_generation = state.login_generation.wrapping_add(1);
            state.login_restoring = false;
            state.login_running = false;
            state.login_qr = None;
            state.login_error = None;
            state.login_status.clear();
            state.login_generation
        };
        let _ = self
            .worker
            .commands
            .send(GuiCommand::CancelLogin(edition, generation));
    }

    fn cancel_qr_login(&mut self, edition: Edition) {
        let generation = {
            let state = self.edition_mut(edition);
            state.qr_generation = state.qr_generation.wrapping_add(1);
            state.qr_running = false;
            state.login_qr = None;
            state.login_error = None;
            state.login_status.clear();
            state.sync_login_running();
            state.login_generation
        };
        let _ = self
            .worker
            .commands
            .send(GuiCommand::CancelQr(edition, generation));
    }

    fn login_restore_error(&mut self, message: &str) {
        for state in &mut self.editions {
            if state.devices.is_none() && state.catalog.is_none() && !state.login_running {
                state.login_restoring = false;
                state.login_status = "连接失败".into();
                state.login_error = Some(message.to_owned());
            }
        }
    }

    fn logout(&mut self, edition: Edition) {
        let state = self.edition_state(edition);
        if self.maintenance_busy()
            || state.mutation_pending
            || (state.assist.busy && !state.assist.querying)
        {
            self.status = StatusMessage::warning("请等待设备操作完成再退出账号");
            return;
        }
        self.logout_confirmation = Some(edition);
    }

    fn confirm_logout(&mut self, edition: Edition) {
        self.logout_confirmation = None;
        self.edition_mut(edition).logout_pending = true;
        self.viewers.stop_edition(edition);
    }

    pub(super) fn all_devices_merged(&self) -> impl Iterator<Item = (DeviceKey, &DeviceInfo)> {
        self.enabled_editions().into_iter().flat_map(|edition| {
            self.edition_state(edition)
                .devices
                .as_ref()
                .into_iter()
                .flat_map(move |list| {
                    list.my_binded_devices
                        .iter()
                        .map(move |device| (DeviceKey::new(edition, &device.device_id), device))
                })
        })
    }

    fn normalize_selection(&mut self) {
        if self.selected_device.as_ref().is_some_and(|key| {
            self.is_edition_enabled(key.edition)
                && self
                    .edition_state(key.edition)
                    .catalog
                    .as_ref()
                    .is_some_and(|c| c.groups.entries().any(|(_, d)| d.device_id == key.id))
        }) {
            return;
        }
        let selected_exists = self.selected_device.as_ref().is_some_and(|selected| {
            self.all_devices_merged().any(|(key, device)| {
                key == *selected && self.show_in_watching_list(key.edition, device)
            })
        });
        if !selected_exists {
            let next_selected = self
                .all_devices_merged()
                .find(|(key, device)| self.show_in_watching_list(key.edition, device))
                .map(|(key, _)| key);
            self.selected_device = next_selected;
        }
    }

    fn device_for_key(&self, key: &DeviceKey) -> Option<&DeviceInfo> {
        let state = self.edition_state(key.edition);
        state
            .devices
            .as_ref()
            .and_then(|devices| {
                all_devices(devices).find(|(_, device)| device.device_id == key.id)
            })
            .map(|(_, device)| device)
            .or_else(|| {
                state
                    .catalog
                    .as_ref()?
                    .groups
                    .entries()
                    .find(|(_, d)| d.device_id == key.id)
                    .map(|(_, d)| d)
            })
    }

    fn selected_device(&self) -> Option<(DeviceKey, &DeviceInfo)> {
        let key = self.selected_device.as_ref()?;
        self.device_for_key(key)
            .map(|device| (key.clone(), device))
    }

    pub(super) fn clear_edition_catalog(
        &mut self,
        edition: Edition,
        ctx: Option<&egui::Context>,
        clear_assist: bool,
    ) {
        if let Some(ctx) = ctx {
            for (key, progress) in &self.power_progress {
                if key.edition != edition {
                    continue;
                }
                crate::ui::controls::clear_notice(
                    ctx,
                    ("device-power-waiting", progress.generation, key.edition, key.id.as_str()),
                );
                crate::ui::controls::clear_notice(
                    ctx,
                    ("device-power-done", progress.generation, key.edition, key.id.as_str()),
                );
            }
            if clear_assist {
                crate::ui::controls::clear_notice(
                    ctx,
                    ("assist-query", edition, self.edition_state(edition).assist.query_generation),
                );
            }
        }
        if self
            .takeover_confirmation
            .as_ref()
            .is_some_and(|(e, ..)| *e == edition)
        {
            self.takeover_confirmation = None;
        }
        self.takeover_waiting.retain(|(e, ..)| *e != edition);
        self.power_progress.retain(|k, _| k.edition != edition);
        if self
            .pending_power
            .as_ref()
            .is_some_and(|p| p.edition == edition)
        {
            self.pending_power = None;
        }
        if self
            .power_auto_connect
            .as_ref()
            .is_some_and(|k| k.edition == edition)
        {
            self.power_auto_connect = None;
        }
        if self
            .selected_device
            .as_ref()
            .is_some_and(|k| k.edition == edition)
        {
            self.selected_device = None;
        }
        self.center_ui.clear_wallpapers_for(edition);
        self.center_ui.close_details_for(edition);
        {
            let state = self.edition_mut(edition);
            if !state.host.as_ref().is_some_and(|h| h.is_guest()) {
                state.host = None;
            }
            state.assist = AssistUi::default();
            state.extra_details.clear();
            state.detail_pending = None;
            state.queued_mutation = None;
            state.mutation_pending = false;
            state.catalog = None;
            state.catalog_error = None;
            state.account_name.clear();
            state.membership_profile = None;
        }
        if !self.any_signed_in() {
            self.center_ui.clear_host_assist();
            self.tags = None;
            self.tag_draft = None;
            self.tag_sync = None;
            self.center_ui.clear_tag_filters();
        }
    }

    fn is_viewing_target(&self, edition: Edition, id: &str) -> bool {
        self.edition_state(edition).devices.as_ref().is_some_and(|list| {
            all_devices(list).any(|(_, d)| d.device_id == id && self.show_in_watching_list(edition, d))
        })
    }

    fn show_in_watching_list(&self, edition: Edition, device: &DeviceInfo) -> bool {
        let state = self.edition_state(edition);
        matches!(device.platform, 1 | 4 | 8)
            && state
                .devices
                .as_ref()
                .is_some_and(|list| list.current_device.device_id != device.device_id)
            && !state.catalog.as_ref().is_some_and(|c| {
                c.groups
                    .mobile_devices
                    .iter()
                    .chain(&c.groups.tv_devices)
                    .any(|d| d.device_id == device.device_id)
            })
    }

    fn open_details(&mut self, key: DeviceKey) {
        self.selected_device = Some(key.clone());
        self.center_ui.open_details(key.clone());
        let state = self.edition_mut(key.edition);
        if state
            .catalog
            .as_ref()
            .is_none_or(|c| !c.details.contains_key(&key.id))
            && !state.extra_details.contains_key(&key.id)
            && state.detail_pending.as_deref() != Some(key.id.as_str())
        {
            state.detail_pending = Some(key.id.clone());
            if self.worker.commands.send(GuiCommand::Detail(key.clone())).is_err() {
                self.edition_mut(key.edition).detail_pending = None;
            }
        }
    }

    fn queue_mutation(&mut self, change: DeviceMutation) {
        let edition = change.edition();
        {
            let state = self.edition_state(edition);
            if state.mutation_pending || state.logout_pending {
                return;
            }
        }
        if let DeviceMutation::Power { device, action, .. } = &change
            && let Err(error) = self.power_available(edition, device, *action)
        {
            self.status = StatusMessage::warning(error.to_string());
            return;
        }
        self.edition_mut(edition).mutation_pending = true;
        if self.mutation_waits(&change) {
            if let Some(target) = change.close_target() {
                self.stop_device_viewers(&target);
            }
            self.status = StatusMessage::info("正在等待目标连接结束，随后执行设备操作");
            self.edition_mut(edition).queued_mutation = Some(change);
        } else {
            self.send_mutation(change);
        }
    }

    fn send_mutation(&mut self, change: DeviceMutation) {
        let edition = change.edition();
        if self
            .pending_power
            .as_ref()
            .is_some_and(|p| p.edition == edition)
        {
            self.pending_power = None;
        }
        let generation = self.edition_state(edition).login_generation;
        if self
            .worker
            .commands
            .send(GuiCommand::Mutate {
                edition,
                generation,
                change,
            })
            .is_err()
        {
            self.edition_mut(edition).mutation_pending = false;
            self.status = StatusMessage::error("后台服务已停止，未发送设备操作");
        } else {
            self.status = StatusMessage::info("正在处理设备操作…");
        }
    }

    fn ensure_tags_open(&mut self) {
        // 标签与最后连接时间按版本命名空间隔离键名，双版共用同一份本机与同步目录存储。
        if self.tags.is_none() {
            self.tag_draft = None;
            self.tag_sync = None;
            match tags::Store::open() {
                Ok(store) => self.tags = Some(store),
                Err(error) => {
                    self.tags = None;
                    self.status = StatusMessage::error(format!("数据存储不可用：{error:#}"));
                }
            }
        }
    }

    pub(super) fn record_device_connected(&mut self, key: &DeviceKey) {
        self.ensure_tags_open();
        let Some(store) = self.tags.as_mut() else {
            return;
        };
        if let Err(error) = store.record_connected(&key.edition.tag_key(&key.id)) {
            tracing::warn!(?error, device = %key.id, "记录最后连接时间失败");
        }
    }

    fn request_refresh(&mut self, target: Option<Edition>) {
        if let Some(store) = self.tags.as_mut()
            && store.sync_dir().is_some()
        {
            store.reload();
        }
        if self
            .worker
            .commands
            .send(GuiCommand::Refresh(target))
            .is_ok()
        {
            match target {
                Some(edition) => {
                    self.edition_mut(edition).refresh_pending = true;
                }
                None => {
                    for edition in self.enabled_editions() {
                        self.edition_mut(edition).refresh_pending = true;
                    }
                }
            }
            self.status = StatusMessage::info("正在刷新设备状态");
        } else {
            self.status = StatusMessage::error("设备后台服务已经停止");
        }
    }

    fn start_viewer(&mut self) {
        self.start_viewer_mode(LaunchMode::Desktop);
    }

    fn start_viewer_mode(&mut self, mode: LaunchMode) {
        let Some((key, device)) = self.selected_device().map(|(k, d)| (k, d.clone())) else {
            self.status = StatusMessage::warning("请先选择设备");
            return;
        };
        let edition = key.edition;
        let state = self.edition_state(edition);
        if state.logout_pending || state.mutation_pending {
            return;
        }
        if mode == LaunchMode::AppWindows {
            self.start_app_windows_with_takeover(edition, device, None);
            return;
        }
        if !self.is_viewing_target(edition, &device.device_id) {
            self.status = StatusMessage::warning("此设备仅用于账号管理，不能观看");
            return;
        }
        if let Err(message) = self.connection_issue(edition, &device) {
            self.status = StatusMessage::warning(message);
            return;
        }
        if let Some(session) = self.viewer_for_device(&key) {
            if !session.closing {
                session
                    .handle
                    .request_audio_only(mode != LaunchMode::Desktop);
                session.handle.focus();
            }
            return;
        }

        if self.needs_takeover(edition, &device) {
            let generation = self.edition_state(edition).login_generation;
            self.takeover_confirmation = Some((edition, generation, device, mode));
            return;
        }
        self.spawn_viewer_with_takeover(
            edition,
            display_alias(&device).to_owned(),
            Some(device.device_id.clone()),
            None,
            None,
            mode,
        );
    }

    fn start_app_windows_with_takeover(
        &mut self,
        edition: Edition,
        device: DeviceInfo,
        takeover: Option<crate::session::controller::takeover::Approval>,
    ) {
        let state = self.edition_state(edition);
        if state.logout_pending || state.mutation_pending {
            return;
        }
        if !self.is_viewing_target(edition, &device.device_id) {
            self.status = StatusMessage::warning("此设备仅用于账号管理，不能观看");
            return;
        }
        if let Err(message) = self.connection_issue(edition, &device) {
            self.status = StatusMessage::warning(message);
            return;
        }
        let controller_id = self
            .edition_state(edition)
            .devices
            .as_ref()
            .map(|list| list.current_device.device_id.as_str())
            .unwrap_or("");
        if !controller_id.is_empty()
            && crate::features::window_atlas::service::is_active(
                edition,
                controller_id,
                &device.device_id,
            )
        {
            return;
        }
        if takeover.is_none() && self.needs_takeover(edition, &device) {
            let generation = self.edition_state(edition).login_generation;
            self.takeover_confirmation =
                Some((edition, generation, device, LaunchMode::AppWindows));
            return;
        }
        let generation = self.edition_state(edition).login_generation;
        let device_id = device.device_id.clone();
        if self
            .worker
            .commands
            .send(GuiCommand::AppWindows {
                edition,
                generation,
                device,
                options: self.media,
                takeover,
            })
            .is_err()
        {
            self.status = StatusMessage::error("设备后台服务已停止");
        } else {
            self.record_device_connected(&DeviceKey::new(edition, &device_id));
        }
    }

    fn disconnect_app_windows(&mut self, key: &DeviceKey) {
        if let Some(controller) = self
            .edition_state(key.edition)
            .devices
            .as_ref()
            .map(|list| list.current_device.device_id.as_str())
            .filter(|cid| !cid.is_empty())
        {
            crate::features::window_atlas::service::disconnect(key.edition, controller, &key.id);
        }
    }

    fn viewer_action_issue(&self, key: &DeviceKey, device: &DeviceInfo) -> Option<String> {
        let state = self.edition_state(key.edition);
        if state.logout_pending {
            Some("正在退出账号".into())
        } else if state.mutation_pending {
            Some("正在处理设备操作".into())
        } else if self
            .viewers
            .opening
            .contains_key(&viewing::Key::Device(key.clone()))
        {
            Some("正在打开该设备的观看窗口".into())
        } else if self
            .viewer_for_device(key)
            .is_some_and(|s| s.closing)
        {
            Some("正在关闭该设备的观看窗口".into())
        } else {
            self.connection_issue(key.edition, device).err()
        }
    }

    fn connection_issue(&self, edition: Edition, device: &DeviceInfo) -> std::result::Result<(), String> {
        if self
            .edition_state(edition)
            .devices
            .as_ref()
            .is_some_and(|list| {
                crate::session::controller::has_gui_connection(
                    edition,
                    &list.current_device.device_id,
                    &device.device_id,
                )
            })
            && device.is_connected()
            && device.controllable
            && device.controlled_support
        {
            return Ok(());
        }
        connectability_error(device)
    }

    fn needs_takeover(&self, edition: Edition, device: &DeviceInfo) -> bool {
        device.participant_count() > 0
            && !self
                .edition_state(edition)
                .devices
                .as_ref()
                .is_some_and(|list| {
                    let controller = &list.current_device.device_id;
                    crate::session::controller::has_gui_connection(
                        edition,
                        controller,
                        &device.device_id,
                    )
                    // 本机自己占着（终端、或者刚开的另一条连接）不算别人的会话。
                    || device.occupied_by(controller)
                })
    }

    fn spawn_viewer(
        &mut self,
        edition: Edition,
        alias: String,
        device_id: Option<String>,
        assist_request: Option<crate::account::assist::AssistRequest>,
    ) {
        self.spawn_viewer_with_takeover(
            edition,
            alias,
            device_id,
            assist_request,
            None,
            LaunchMode::Desktop,
        );
    }

    fn spawn_viewer_with_takeover(
        &mut self,
        edition: Edition,
        alias: String,
        device_id: Option<String>,
        assist_request: Option<crate::account::assist::AssistRequest>,
        takeover: Option<crate::session::controller::takeover::Approval>,
        mode: LaunchMode,
    ) {
        let Some(key) = viewing::Key::new(edition, device_id.as_deref(), assist_request.as_ref())
        else {
            return;
        };
        if let Some(session) = self.viewers.active.iter().find(|s| {
            s.matches_key(&key)
                || device_id
                    .as_ref()
                    .is_some_and(|id| s.matches_device(&DeviceKey::new(edition, id)))
        }) {
            if !session.closing {
                session
                    .handle
                    .request_audio_only(mode != LaunchMode::Desktop);
                session.handle.focus();
            }
            return;
        }
        let generation = self.edition_state(edition).login_generation;
        if !self.viewers.begin(key.clone(), generation) {
            return;
        }
        self.diagnostics.cancel_probe();
        let background = device_id.as_ref().and_then(|id| {
            self.edition_state(edition).devices.as_ref().and_then(|list| {
                list.my_binded_devices
                    .iter()
                    .find(|d| &d.device_id == id)
                    .map(|d| {
                        crate::application::wallpaper::Source::new(&d.device_id, &d.wallpaper_url)
                    })
            })
        });
        if self
            .worker
            .commands
            .send(GuiCommand::View {
                edition,
                generation,
                key: key.clone(),
                alias,
                device_id,
                assist: assist_request,
                options: mode.apply_options(self.media),
                viewer_window_mode: self.viewer_window_mode,
                background,
                takeover,
            })
            .is_err()
        {
            self.viewers.opening.remove(&key);
            self.status = StatusMessage::error("设备后台服务已停止");
        }
    }

    /// An install, update or uninstall of the Windows components is running.
    pub(super) fn maintenance_busy(&self) -> bool {
        #[cfg(windows)]
        {
            self.center_ui.components.busy()
        }
        #[cfg(not(windows))]
        {
            false
        }
    }

    fn prepare_exit(&mut self) {
        if !self.exit_requested || self.exit_pending || self.exit_ready || self.maintenance_busy() {
            return;
        }
        self.exit_pending = self.worker.commands.send(GuiCommand::PrepareExit).is_ok();
        if !self.exit_pending {
            self.exit_requested = false;
            self.status = StatusMessage::error("后台线程已停止，无法确认被控是否退出");
        }
    }

    fn has_viewers(&self) -> bool {
        self.viewers.has_viewers()
    }

    fn has_viewers_for(&self, edition: Edition) -> bool {
        self.viewers.has_viewers_for(edition)
    }

    fn viewer_for_device(&self, key: &DeviceKey) -> Option<&viewing::Session> {
        self.viewers.for_device(key)
    }

    fn mutation_waits(&self, change: &DeviceMutation) -> bool {
        change
            .close_target()
            .is_some_and(|target| self.viewers.waits_for_device(&target))
    }

    fn stop_device_viewers(&mut self, key: &DeviceKey) {
        self.viewers.stop_device(key);
        self.disconnect_app_windows(key);
    }

    fn stop_viewer(&mut self) {
        self.viewers.stop_all();
    }

    fn open_or_focus_mcp_viewer(&mut self, device_id: &str) {
        for edition in self.enabled_editions() {
            let key = DeviceKey::new(edition, device_id.to_owned());
            if let Some(session) = self.viewer_for_device(&key) {
                if !session.closing {
                    session.handle.focus();
                }
                return;
            }
        }
        let mut target_edition = self
            .enabled_editions()
            .into_iter()
            .next()
            .unwrap_or(Edition::Domestic);
        let mut found_alias = None;
        for edition in self.enabled_editions() {
            if let Some(dev) = self.edition_state(edition).devices.as_ref().and_then(|list| {
                list.my_binded_devices
                    .iter()
                    .find(|d| d.device_id == device_id)
            }) {
                target_edition = edition;
                found_alias = Some(display_alias(dev).to_owned());
                break;
            }
        }
        let alias = found_alias
            .or_else(|| {
                crate::mcp::input_guard::active_supervised_devices()
                    .into_iter()
                    .find(|s| s.device_id == device_id)
                    .map(|s| s.alias)
            })
            .unwrap_or_else(|| device_id.to_owned());
        self.spawn_viewer_with_takeover(
            target_edition,
            alias,
            Some(device_id.to_owned()),
            None,
            None,
            LaunchMode::Desktop,
        );
    }

    fn stop_mcp_device_viewers(&mut self, device_id: &str) {
        let keys: Vec<_> = self
            .enabled_editions()
            .into_iter()
            .map(|edition| DeviceKey::new(edition, device_id.to_owned()))
            .collect();
        for key in keys {
            self.stop_device_viewers(&key);
        }
    }

    fn tick_mcp_requests(&mut self) {
        for device_id in crate::mcp::input_guard::take_gui_close_viewer_requests() {
            self.stop_mcp_device_viewers(&device_id);
        }
        for device_id in crate::mcp::input_guard::take_gui_show_viewer_requests() {
            self.open_or_focus_mcp_viewer(&device_id);
        }
    }
}

impl crate::ui::App for DeviceCenterApp {
    fn title_bar_alert(&self) -> Option<crate::ui::chrome::TitleBarAlert> {
        self.controlled_caption()
    }
    fn can_disconnect_controlled(&self) -> bool {
        self.enabled_editions().into_iter().any(|edition| {
            self.edition_state(edition)
                .host
                .as_ref()
                .is_some_and(|host| host.status().disconnect_target().is_some())
        })
    }
    fn disconnect_controlled(&mut self) {
        for edition in self.enabled_editions() {
            if let Some(host) = &self.edition_state(edition).host {
                host.disconnect();
            }
        }
    }
    fn exit_ready(&self) -> bool {
        self.exit_ready
    }
    fn on_close_requested(&mut self) -> bool {
        self.exit_requested = true;
        self.prepare_exit();
        self.exit_ready
    }

    fn on_focus_changed(&mut self, focused: bool) {
        if !focused {
            self.center_ui.shortcuts.cancel_recording();
        }
        self.worker.focus.send_if_modified(|current| {
            if *current == focused {
                return false;
            }
            *current = focused;
            tracing::debug!(focused, "device center refresh focus changed");
            true
        });
    }

    fn ui(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        self.drain_events(&ctx);
        self.tick_assist_link();
        self.tick_notifications();
        self.tick_power();
        self.tick_mcp_requests();
        self.draw_center(ui);
        self.draw_dialogs(&ctx);
        #[cfg(windows)]
        self.component_dialogs(&ctx);
        self.prepare_exit();
        let settling = self
            .enabled_editions()
            .into_iter()
            .any(|e| {
                let state = self.edition_state(e);
                state.login_restoring || state.login_running
            });
        if !self.exit_requested && !self.needs_edition_choice && !settling {
            self.update_dialog(&ctx);
        }
        ui.ctx().request_repaint_after(WORKER_TICK);
    }

    fn on_exit(&mut self) {
        // 先说一声要退出了：之后的会话收尾不必再为无屏去建兜底屏。
        crate::features::host::displays::fallback::exiting();
        for session in &self.viewers.active {
            session.handle.request_close();
        }
        // 退出前把 FUSE 挂载卸干净。Mount 存在模块静态里，Drop 不一定跑到；
        // 交给 worker 阻塞线程处理，别让 UI 线程卡在卸载上。
        #[cfg(target_os = "linux")]
        if crate::features::file_transfer::fuse::mounted_path().is_some()
            && let Some(edition) = self.enabled_editions().into_iter().next()
        {
            let generation = self.edition_state(edition).login_generation;
            let _ = self.worker.commands.send(GuiCommand::FuseUnmount {
                edition,
                generation,
            });
        }
        for edition in Edition::ALL {
            let state = self.edition_state(edition);
            if state.logout_pending && !state.logout_sent {
                let _ = self.worker.commands.send(GuiCommand::Logout(edition));
            }
        }
        let _ = self.worker.commands.send(GuiCommand::Shutdown);
    }
}

struct StatusMessage {
    text: String,
    kind: StatusKind,
}

#[derive(Clone, Copy)]
enum StatusKind {
    Info,
    Notice,
    Success,
    Warning,
    Error,
}

impl StatusKind {
    fn is_alert(self) -> bool {
        matches!(self, Self::Notice | Self::Warning | Self::Error)
    }
}

impl StatusMessage {
    fn notice(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            kind: StatusKind::Notice,
        }
    }
    fn info(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            kind: StatusKind::Info,
        }
    }

    fn success(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            kind: StatusKind::Success,
        }
    }

    fn warning(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            kind: StatusKind::Warning,
        }
    }

    fn error(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            kind: StatusKind::Error,
        }
    }
}

fn all_devices(devices: &DeviceList) -> impl Iterator<Item = (&'static str, &DeviceInfo)> {
    devices
        .my_binded_devices
        .iter()
        .map(|device| ("我的设备", device))
}

fn connectability_error(device: &DeviceInfo) -> std::result::Result<(), String> {
    if !device.is_connected() {
        return Err(format!("{} 当前离线", display_alias(device)));
    }
    if !device.controlled_support || !device.controllable {
        return Err(format!("{} 当前没有开放远程控制", display_alias(device)));
    }
    Ok(())
}

fn display_alias(device: &DeviceInfo) -> &str {
    if device.alias.is_empty() {
        "未命名设备"
    } else {
        &device.alias
    }
}

fn qr_texture(ctx: &egui::Context, content: &str) -> Result<egui::TextureHandle> {
    let code = qrcode::QrCode::with_error_correction_level(content.as_bytes(), qrcode::EcLevel::L)
        .context("encode QR payload")?;
    let module_width = code.width();
    let quiet_zone = 4usize;
    let image_width = module_width + quiet_zone * 2;
    let mut pixels = vec![egui::Color32::WHITE; image_width * image_width];
    for (index, color) in code.to_colors().into_iter().enumerate() {
        if color == qrcode::Color::Dark {
            let source_x = index % module_width;
            let source_y = index / module_width;
            let target = (source_y + quiet_zone) * image_width + source_x + quiet_zone;
            pixels[target] = egui::Color32::BLACK;
        }
    }
    let image = egui::ColorImage::new([image_width, image_width], pixels);
    Ok(ctx.load_texture("uu-login-qr", image, egui::TextureOptions::NEAREST))
}

mod messages;
mod runtime;
mod viewing;
