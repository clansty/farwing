//! Commands and events crossing the UI/worker boundary.
use super::assist::{AssistOperation, AssistResult};
use super::phone::LoginMethod;
use super::{StartupStage, catalog, power};
use crate::account::api::{DeviceInfo, DeviceList};
use crate::account::login::{self, LoginProgress};
use crate::media::ConnectionMediaOptions;
use crate::session::presence::PresenceState;
use std::time::Instant;

pub(super) enum GuiCommand {
    HostAssist {
        generation: u64,
        action: crate::features::host::assist::Action,
    },
    RefreshHostAudioDevices {
        generation: u64,
    },
    SaveHostSettings {
        generation: u64,
    },
    View {
        generation: u64,
        key: super::viewing::Key,
        alias: String,
        device_id: Option<String>,
        assist: Option<crate::account::assist::AssistRequest>,
        options: ConnectionMediaOptions,
        viewer_window_mode: crate::application::viewer::ViewerWindowMode,
        background: Option<crate::application::wallpaper::Source>,
        takeover: Option<crate::session::controller::takeover::Approval>,
    },
    Ports {
        generation: u64,
        device: DeviceInfo,
        options: ConnectionMediaOptions,
    },
    Files {
        generation: u64,
        device: DeviceInfo,
        options: ConnectionMediaOptions,
    },
    /// 把 `device` 的远端文件系统按需挂到本地临时目录（仅 Linux 有 FUSE）。
    #[cfg(target_os = "linux")]
    FuseMount {
        generation: u64,
        device: DeviceInfo,
        options: ConnectionMediaOptions,
    },
    /// 卸载当前的 FUSE 挂载（仅 Linux）。
    #[cfg(target_os = "linux")]
    FuseUnmount {
        generation: u64,
    },
    Diagnostics {
        generation: u64,
        device: DeviceInfo,
        options: ConnectionMediaOptions,
    },
    /// 设备详情页打开远端终端列表时启动观察连接。
    Terminal {
        generation: u64,
        device: DeviceInfo,
    },
    /// 主动断开终端后等待后端释放房间并静默刷新设备状态。
    TerminalStopped {
        done: tokio_util::sync::CancellationToken,
    },
    /// 主界面内嵌的纯应用窗口模式连接。
    AppWindows {
        generation: u64,
        device: DeviceInfo,
        options: ConnectionMediaOptions,
        takeover: Option<crate::session::controller::takeover::Approval>,
    },
    Refresh,
    Login {
        generation: u64,
        attempt: u64,
    },
    CancelQr(u64),
    CancelSms(u64),
    RequestSms {
        generation: u64,
        attempt: u64,
        phone: login::sms::PhoneNumber,
        agreed: bool,
    },
    LoginSms {
        generation: u64,
        attempt: u64,
        phone: login::sms::PhoneNumber,
        code: String,
        agreed: bool,
    },
    CancelLogin(u64),
    Logout,
    PrepareExit,
    Shutdown,
    Mutate {
        generation: u64,
        change: DeviceMutation,
    },
    Detail(String),
    RefreshAssist,
    CancelAssistCheck,
    AssistOperation {
        generation: u64,
        sequence: u64,
        operation: AssistOperation,
    },
}

pub(super) enum DeviceMutation {
    Rename {
        id: String,
        alias: String,
    },
    Remove {
        id: String,
    },
    Power {
        device: DeviceInfo,
        action: crate::account::power::PowerAction,
    },
}

pub(super) enum MutationOutcome {
    Changed {
        message: String,
        change: crate::account::device_change::DeviceChange,
    },
    Power(Box<power::AcceptedPower>),
}

pub(super) enum GuiEvent {
    HostAssistFailed {
        generation: u64,
        error: String,
    },
    ExitReady(std::result::Result<(), String>),
    Host(
        u64,
        crate::features::host::Handle,
        Option<tokio::sync::watch::Receiver<Option<crate::account::membership::Profile>>>,
    ),
    /// 后台的 FUSE 挂载结束；成功不代表一定挂上，界面以 `fuse::mounted_path()` 为准。
    #[cfg(target_os = "linux")]
    FuseMounted(u64, std::result::Result<(), String>),
    /// 后台的 FUSE 卸载结束。
    #[cfg(target_os = "linux")]
    FuseUnmounted(u64, std::result::Result<(), String>),
    Viewer(
        u64,
        super::viewing::Key,
        String,
        Option<String>,
        std::result::Result<crate::session::controller::windows::ViewerHandle, String>,
    ),
    PowerDispatched(u64, String, crate::account::power::PowerAction),
    Startup(u64, StartupStage),
    Presence(PresenceState),
    AssistLists(
        u64,
        std::result::Result<crate::account::assist::SavedLists, String>,
    ),
    AssistOperation(u64, u64, std::result::Result<AssistResult, String>),
    Devices(u64, DeviceList),
    Catalog(u64, std::result::Result<catalog::Catalog, String>, String),
    MutationFinished(u64, std::result::Result<MutationOutcome, String>),
    Detail(
        u64,
        String,
        std::result::Result<crate::account::api::DeviceDetail, String>,
    ),
    Working(String),
    Warning(String),
    Error(String),
    SessionUnavailable(String),
    SignedOut,
    AccountEnded(String),
    LoginProgress(LoginMethod, u64, u64, LoginProgress),
    LoginFinished(LoginMethod, u64, u64, anyhow::Result<()>),
    SmsCooldown(Option<Instant>),
    SmsCodeFinished {
        generation: u64,
        attempt: u64,
        phone: login::sms::PhoneNumber,
        dispatched: bool,
        result: std::result::Result<(), String>,
    },
    LoggedOut(crate::account::client::LogoutOutcome),
}

impl DeviceMutation {
    pub(super) fn close_target(&self) -> Option<&str> {
        match self {
            Self::Remove { id } => Some(id),
            Self::Power { device, action }
                if *action != crate::account::power::PowerAction::Wake =>
            {
                Some(&device.device_id)
            }
            _ => None,
        }
    }
}
