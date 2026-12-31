//! Commands and events crossing the UI/worker boundary.
use super::assist::{AssistOperation, AssistResult};
use super::phone::LoginMethod;
use super::{StartupStage, catalog, power};
use crate::account::api::{DeviceInfo, DeviceList};
use crate::account::edition::{DeviceKey, Edition, EditionSettings};
use crate::account::login::{self, LoginProgress};
use crate::media::ConnectionMediaOptions;
use crate::session::presence::PresenceState;
use std::time::Instant;

pub(super) enum GuiCommand {
    SelectInitialEdition(Edition),
    SetEditions(EditionSettings),
    HostAssist {
        edition: Edition,
        generation: u64,
        action: crate::features::host::assist::Action,
    },
    RefreshHostAudioDevices {
        edition: Edition,
        generation: u64,
    },
    SaveHostSettings {
        edition: Edition,
        generation: u64,
    },
    UpdateMcpSettings(crate::mcp::policy::LocalMcpSettings),
    View {
        edition: Edition,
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
        edition: Edition,
        generation: u64,
        device: DeviceInfo,
        options: ConnectionMediaOptions,
    },
    Files {
        edition: Edition,
        generation: u64,
        device: DeviceInfo,
        options: ConnectionMediaOptions,
    },
    /// 把 `device` 的远端文件系统按需挂到本地临时目录（仅 Linux 有 FUSE）。
    #[cfg(target_os = "linux")]
    FuseMount {
        edition: Edition,
        generation: u64,
        device: DeviceInfo,
        options: ConnectionMediaOptions,
    },
    /// 卸载当前的 FUSE 挂载（仅 Linux）。
    #[cfg(target_os = "linux")]
    FuseUnmount {
        edition: Edition,
        generation: u64,
    },
    Diagnostics {
        edition: Edition,
        generation: u64,
        device: DeviceInfo,
        options: ConnectionMediaOptions,
    },
    /// 设备详情页打开远端终端列表时启动观察连接。
    Terminal {
        edition: Edition,
        generation: u64,
        device: DeviceInfo,
    },
    /// 主动断开终端后等待后端释放房间并静默刷新设备状态。
    TerminalStopped {
        edition: Edition,
        done: tokio_util::sync::CancellationToken,
    },
    /// 主界面内嵌的纯应用窗口模式连接。
    AppWindows {
        edition: Edition,
        generation: u64,
        device: DeviceInfo,
        options: ConnectionMediaOptions,
        takeover: Option<crate::session::controller::takeover::Approval>,
    },
    Refresh(Option<Edition>),
    Login {
        edition: Edition,
        generation: u64,
        attempt: u64,
    },
    CancelQr(Edition, u64),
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
    CancelEmail(u64),
    RequestEmailCode {
        generation: u64,
        attempt: u64,
        email: login::email::EmailAddress,
        agreed: bool,
    },
    LoginEmail {
        generation: u64,
        attempt: u64,
        email: login::email::EmailAddress,
        code: String,
        agreed: bool,
    },
    StartGoogleLogin {
        generation: u64,
        attempt: u64,
    },
    CancelGoogleLogin(u64),
    CancelLogin(Edition, u64),
    Logout(Edition),
    PrepareExit,
    Shutdown,
    Mutate {
        edition: Edition,
        generation: u64,
        change: DeviceMutation,
    },
    Detail(DeviceKey),
    RefreshAssist(Edition),
    CancelAssistCheck(Edition),
    AssistOperation {
        edition: Edition,
        generation: u64,
        sequence: u64,
        operation: AssistOperation,
    },
}

pub(super) enum DeviceMutation {
    Rename {
        edition: Edition,
        id: String,
        alias: String,
    },
    Remove {
        edition: Edition,
        id: String,
    },
    Power {
        edition: Edition,
        device: DeviceInfo,
        action: crate::account::power::PowerAction,
    },
}

impl DeviceMutation {
    pub(super) fn edition(&self) -> Edition {
        match self {
            Self::Rename { edition, .. }
            | Self::Remove { edition, .. }
            | Self::Power { edition, .. } => *edition,
        }
    }

    pub(super) fn close_target(&self) -> Option<DeviceKey> {
        match self {
            Self::Remove { edition, id } => Some(DeviceKey::new(*edition, id)),
            Self::Power {
                edition,
                device,
                action,
            } if *action != crate::account::power::PowerAction::Wake => {
                Some(DeviceKey::new(*edition, &device.device_id))
            }
            _ => None,
        }
    }
}

pub(super) enum MutationOutcome {
    Changed {
        message: String,
        change: crate::account::device_change::DeviceChange,
    },
    Power(Box<power::AcceptedPower>),
}

pub(super) enum GuiEvent {
    NeedsEditionChoice,
    EditionsChanged(EditionSettings),
    HostAssistFailed {
        edition: Edition,
        generation: u64,
        error: String,
    },
    ExitReady(std::result::Result<(), String>),
    Host(
        Edition,
        u64,
        crate::features::host::Handle,
        Option<tokio::sync::watch::Receiver<Option<crate::account::membership::Profile>>>,
    ),
    /// 后台的 FUSE 挂载结束；成功不代表一定挂上，界面以 `fuse::mounted_path()` 为准。
    #[cfg(target_os = "linux")]
    FuseMounted(Edition, u64, std::result::Result<(), String>),
    /// 后台的 FUSE 卸载结束。
    #[cfg(target_os = "linux")]
    FuseUnmounted(Edition, u64, std::result::Result<(), String>),
    Viewer(
        Edition,
        u64,
        super::viewing::Key,
        String,
        Option<String>,
        std::result::Result<crate::session::controller::windows::ViewerHandle, String>,
    ),
    PowerDispatched(Edition, u64, String, crate::account::power::PowerAction),
    Startup(Edition, u64, StartupStage),
    Presence(Edition, PresenceState),
    AssistLists(
        Edition,
        u64,
        std::result::Result<crate::account::assist::SavedLists, String>,
    ),
    AssistOperation(Edition, u64, u64, std::result::Result<AssistResult, String>),
    Devices(Edition, u64, DeviceList),
    Catalog(
        Edition,
        u64,
        std::result::Result<catalog::Catalog, String>,
        String,
    ),
    MutationFinished(Edition, u64, std::result::Result<MutationOutcome, String>),
    Detail(
        Edition,
        u64,
        String,
        std::result::Result<crate::account::api::DeviceDetail, String>,
    ),
    Working(String),
    Warning(String),
    Error(String),
    SessionUnavailable(Edition, String),
    SignedOut(Edition),
    AccountEnded(Edition, String),
    LoginProgress(Edition, LoginMethod, u64, u64, LoginProgress),
    LoginFinished(Edition, LoginMethod, u64, u64, anyhow::Result<()>),
    SmsCooldown(Option<Instant>),
    SmsCodeFinished {
        generation: u64,
        attempt: u64,
        phone: login::sms::PhoneNumber,
        dispatched: bool,
        result: std::result::Result<(), String>,
    },
    EmailCooldown(Option<Instant>),
    EmailCodeFinished {
        generation: u64,
        attempt: u64,
        email: login::email::EmailAddress,
        dispatched: bool,
        result: std::result::Result<(), String>,
    },
    LoggedOut(Edition, crate::account::client::LogoutOutcome),
}
