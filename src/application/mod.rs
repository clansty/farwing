//! Application ownership and module boundaries.

pub mod app;
pub mod bootstrap;
pub mod viewer;
pub(crate) mod viewer_shortcuts;
pub(crate) mod wallpaper;
static INSTALLED_HANDOFF: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
pub(crate) fn schedule_installed_handoff() {
    INSTALLED_HANDOFF.store(true, std::sync::atomic::Ordering::Release);
}
pub fn take_installed_handoff() -> bool {
    INSTALLED_HANDOFF.swap(false, std::sync::atomic::Ordering::AcqRel)
}
#[cfg(windows)]
pub fn launch_installed(
    arguments: impl IntoIterator<Item = std::ffi::OsString>,
) -> anyhow::Result<()> {
    crate::platform::windows::components::application::start_installed(arguments)
}
/// 列出或接上本机正在运行的被控终端会话（命令行入口）。
///
/// 会话跑在 GUI 进程里，这里只是经 Unix socket 连过去；关闭这个终端不会
/// 结束会话。
pub fn terminal_attach(session: Option<&str>, list: bool, new: bool) -> anyhow::Result<()> {
    crate::features::host::terminal::local::run_client(session, list, new)
}

/// 列出、新建或接入指定对端设备上的终端（命令行入口）。
pub fn terminal_controller(
    edition: crate::account::edition::Edition,
    session: Option<&str>,
    list: bool,
    new: bool,
    shell: Option<String>,
    shells: bool,
    kill: bool,
    rename: Option<String>,
    elevated: bool,
    device: Option<String>,
    device_id: Option<String>,
    via_gui: bool,
) -> anyhow::Result<()> {
    crate::features::terminal::cli::run(crate::features::terminal::cli::CliOptions {
        edition,
        session,
        list,
        new,
        shell,
        shells,
        kill,
        rename,
        elevated,
        device,
        device_id,
        via_gui,
    })
}

/// 独立的用户会话终端守护进程入口（仅 Windows）。
#[cfg(windows)]
pub fn terminal_daemon(elevated: bool) -> anyhow::Result<()> {
    crate::features::host::terminal::win_daemon::run(elevated)
}

/// Linux 唤醒后退出主循环并重新 exec 启动控制中心，以重建不被睡眠拖慢的 GPU 设备。
#[cfg(target_os = "linux")]
pub fn relaunch_after_resume() -> anyhow::Result<()> {
    use anyhow::Context as _;
    use std::os::unix::process::CommandExt as _;
    let Some(arguments) = crate::ui::relaunch::take() else {
        return Ok(());
    };
    // 软件包原地升级后旧二进制路径会带 " (deleted)" 后缀，需去掉后缀以启动新版本。
    let executable = std::env::current_exe().context("找不到当前程序")?;
    let executable = executable
        .to_str()
        .and_then(|path| path.strip_suffix(" (deleted)"))
        .map_or(executable.clone(), std::path::PathBuf::from);
    tracing::info!(?arguments, "唤醒后重新启动控制中心");
    let error = std::process::Command::new(&executable)
        .args(arguments)
        .exec();
    Err(error).with_context(|| format!("无法重新启动 {}", executable.display()))
}

/// Hand the GUI to the installed copy when one exists. Linux has no
/// installed copy: the built binary is the application.
pub fn route_installed_gui() -> anyhow::Result<bool> {
    #[cfg(windows)]
    {
        app::maintenance::route_gui().inspect_err(app::maintenance::report_error)
    }
    #[cfg(not(windows))]
    {
        Ok(false)
    }
}
#[cfg(windows)]
pub fn uninstall_application(parent: Option<u32>) -> anyhow::Result<()> {
    app::maintenance::uninstall(parent).inspect_err(app::maintenance::report_error)
}
#[cfg(windows)]
pub fn update_application(silent: bool, no_elevate: bool) -> anyhow::Result<bool> {
    app::maintenance::update(silent, no_elevate)
}
#[cfg(windows)]
pub fn update_error_code(error: &anyhow::Error) -> i32 {
    app::maintenance::update_error_code(error)
}

// The Windows service, its resident owner and its session agents.
#[cfg(windows)]
pub fn host_service() -> anyhow::Result<()> {
    crate::platform::windows::host_service::service::run()
}
#[cfg(windows)]
pub fn configure_wol(interface: String, mac: String) -> anyhow::Result<()> {
    crate::platform::windows::wol::setup::configure_elevated(interface, mac)
}
#[cfg(windows)]
pub fn host_resident(parent: u32) -> anyhow::Result<()> {
    crate::platform::windows::host_service::resident::run(parent)
}
#[cfg(windows)]
pub fn component_error_code(error: &anyhow::Error) -> Option<i32> {
    if error.is::<crate::platform::windows::host_service::install::ActiveSession>() {
        Some(170)
    } else if error.is::<crate::platform::windows::display::install::DriverInUse>() {
        Some(2404)
    } else {
        None
    }
}
#[cfg(windows)]
pub fn input_agent(pipe: &str, parent: u32) -> anyhow::Result<()> {
    crate::features::host::input::broker::agent(pipe, parent)
}
#[cfg(windows)]
pub fn capture_agent(pipe: &str, parent: u32) -> anyhow::Result<()> {
    crate::platform::windows::capture_service::agent(pipe, parent)
}
#[cfg(windows)]
pub use crate::platform::windows::components::{
    Kind as ComponentKind, Operation as ComponentOperation, RemovalOptions,
};
#[cfg(windows)]
pub fn component_operation(
    kind: ComponentKind,
    operation: ComponentOperation,
    allow_sas: bool,
    owner: Option<&str>,
    removal: RemovalOptions,
) -> anyhow::Result<bool> {
    crate::platform::windows::components::execute(kind, operation, allow_sas, owner, removal)
}
#[cfg(windows)]
pub fn purge_machine_data() -> anyhow::Result<()> {
    crate::platform::windows::components::application::purge_machine_data()
}

/// Linux 登录界面被控服务的各内部/管理角色。
#[cfg(target_os = "linux")]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum UnattendedRole {
    /// 系统服务主进程（`openuuyc-host.service`）。
    Run,
    /// 服务拉起的登录界面被控子进程。
    Host,
    /// 通过 pkexec 安装并启用服务。
    Install,
    /// 通过 pkexec 停用并卸载服务。
    Uninstall,
    /// GDM 登录界面向服务申请 X11 授权。
    GreeterGrant,
    /// 属主查看服务状态。
    Status,
    /// 属主启用或停用登录界面被控。
    Configure(bool),
}

#[cfg(target_os = "linux")]
impl UnattendedRole {
    /// 服务与其被控子进程必须在日志初始化选目录前先声明拥有保管库。
    pub fn begin(self) {
        if matches!(self, Self::Run | Self::Host) {
            crate::platform::host_service::resident::become_owner();
        }
    }

    /// 仅服务主进程与被控子进程写入服务目录日志；其余命令行角色直接输出到 stderr。
    pub fn logs(self) -> bool {
        matches!(self, Self::Run | Self::Host)
    }
}

#[cfg(target_os = "linux")]
pub fn unattended(role: UnattendedRole) -> anyhow::Result<()> {
    use crate::platform::linux::unattended;
    match role {
        UnattendedRole::Run => unattended::service::run(),
        UnattendedRole::Host => unattended::host::run(),
        UnattendedRole::Install => unattended::install::install(),
        UnattendedRole::Uninstall => unattended::install::uninstall(),
        UnattendedRole::GreeterGrant => unattended::greeter::run(),
        UnattendedRole::Status => {
            let status = unattended::client::status()?;
            println!(
                "登录界面被控：{}\n账号副本：{}\n登录界面：{}\n正在被控：{}\n控制中心占用在线：{}",
                if status.login_screen { "开" } else { "关" },
                if status.synced { "有" } else { "无" },
                if status.greeter {
                    "已授权"
                } else if status.wayland_greeter {
                    unattended::WAYLAND_GREETER
                } else {
                    "未显示"
                },
                if status.hosting { "是" } else { "否" },
                if status.held { "是" } else { "否" },
            );
            Ok(())
        }
        UnattendedRole::Configure(enabled) => unattended::client::configure(enabled),
    }
}

/// Internal crash-recovery role of the same executable.
pub fn display_recovery(token: &str) -> anyhow::Result<()> {
    crate::features::host::displays::recovery::watch(token)
}

/// Internal crash-recovery watchdog for Linux X11 CRTC gamma privacy screen.
#[cfg(target_os = "linux")]
pub fn privacy_recovery() -> anyhow::Result<()> {
    crate::platform::linux::privacy_screen::run_recovery_watchdog()
}

/// Process-isolated encoder capability probe worker (`probe-encoders`).
#[cfg(windows)]
pub fn probe_encoders(
    adapter: u64,
    vendor: u32,
    gpu_compatibility: bool,
    software: bool,
) -> anyhow::Result<()> {
    crate::platform::windows::encoder::run_probe_worker(
        adapter,
        vendor,
        gpu_compatibility,
        software,
    )
}
