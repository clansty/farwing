//! `OpenUUYC service host`：在登录界面上被控的子进程。
//!
//! 由 [`super::service`] 以同一个系统用户拉起，环境里只有登录界面的 `DISPLAY`。
//! 它就是 Windows resident 的精简版：恢复服务保存的账号、上线、断了按设备的
//! 退避重试，被踢下线就不再重试；SIGTERM 下线退出。登录界面给的授权由服务
//! 管：属主关掉这项功能时服务自己撤销，服务重启、控制中心暂时接管时留着。
use crate::account::client::AuthenticatedClient;
use crate::session::{
    device_session::DeviceRuntime,
    host_client::HostClient,
    presence::{ActivePresence, PresenceEvent, PresenceState},
};
use anyhow::{Context, Result, ensure};
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

pub(crate) fn run() -> Result<()> {
    ensure!(
        crate::platform::host_service::resident::is_owner(),
        "登录界面被控子进程只能由服务启动"
    );
    // SAFETY: 只读当前进程的 uid。
    ensure!(
        unsafe { libc::geteuid() } == super::service::service_uid()?,
        "登录界面被控子进程只能以 {} 用户运行",
        super::USER
    );
    let wayland_session = std::env::var("XDG_SESSION_TYPE").is_ok_and(|kind| kind == "wayland");
    ensure!(
        std::env::var_os("DISPLAY").is_some() || wayland_session,
        "缺少登录界面的显示环境（既无 DISPLAY 也非 Wayland 登录界面）"
    );
    let runtime = tokio::runtime::Runtime::new()?;
    let result = runtime.block_on(serve());
    if let Err(error) = &result {
        tracing::warn!(error = %format!("{error:#}"), "登录界面被控结束");
    }
    result
}

async fn serve() -> Result<()> {
    let stop = CancellationToken::new();
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut terminate = signal(SignalKind::terminate())?;
        let mut interrupt = signal(SignalKind::interrupt())?;
        let stop = stop.clone();
        tokio::spawn(async move {
            tokio::select! { _ = terminate.recv() => (), _ = interrupt.recv() => () }
            stop.cancel();
        });
    }
    // 没有同步过来的身份时绝不能启动：DeviceRuntime 会新建一个，等于凭空多注册
    // 一台设备。
    let editions = crate::account::auth::unattended::present_editions()?;
    ensure!(!editions.is_empty(), "服务还没有可用的账号");
    let mut devices = Vec::with_capacity(editions.len());
    for edition in editions {
        devices.push((edition, DeviceRuntime::start(edition)?));
    }
    let mut set = tokio::task::JoinSet::new();
    for (edition, device) in &devices {
        let edition = *edition;
        let stop = stop.clone();
        let handle = device.handle();
        let mut runtime_handle = tokio::runtime::Handle::current();
        let _ = &mut runtime_handle;
        set.spawn(async move { (edition, host_with_handle(handle, &stop).await) });
    }
    let mut result = Ok(());
    while let Some(joined) = set.join_next().await {
        match joined {
            Ok((edition, Err(error))) => {
                tracing::warn!(?edition, error = %format!("{error:#}"), "登录界面被控版本退出");
                if result.is_ok() {
                    result = Err(error);
                }
            }
            Ok((_edition, Ok(()))) => {}
            Err(error) => {
                if result.is_ok() {
                    result = Err(error.into());
                }
            }
        }
    }
    for (_, device) in devices {
        device.close().await;
    }
    result
}

/// seat0 当前前台已切换为用户桌面会话而非登录界面。
fn user_logged_in() -> bool {
    super::logind::seat0_active()
        .ok()
        .flatten()
        .is_some_and(|session| session.class == "user")
}

async fn host_with_handle(
    device_handle: crate::session::device_session::DeviceHandle,
    stop: &CancellationToken,
) -> Result<()> {
    while !stop.is_cancelled() {
        let client = HostClient::from(Arc::new(
            AuthenticatedClient::from_saved_session_with_device(device_handle.clone())
                .context("无法恢复服务保存的账号")?,
        ));
        let preparation = CancellationToken::new();
        let preparing = {
            let host = client.host.clone();
            let cancelled = preparation.clone();
            tokio::spawn(async move { host.prepare_startup(cancelled).await })
        };
        let presence = ActivePresence::start(client.clone());
        let mut kicked = false;
        loop {
            tokio::select! {
                _ = stop.cancelled() => break,
                _ = tokio::time::sleep(Duration::from_millis(200)) => (),
            }
            while let Ok(event) = presence.events.try_recv() {
                match event {
                    PresenceEvent::State(state) => tracing::info!(
                        edition = ?client.edition(),
                        state = match state {
                            PresenceState::Connecting => "正在连接",
                            PresenceState::Online => "在线",
                            PresenceState::Reconnecting => "正在重连",
                            PresenceState::Offline => "离线",
                        },
                        "登录界面在线状态"
                    ),
                    PresenceEvent::Warning(error) => {
                        tracing::warn!(edition = ?client.edition(), %error, "登录界面在线")
                    }
                    _ => (),
                }
            }
            if presence.task.is_finished() {
                break;
            }
        }
        // 因用户登录桌面而被叫停时通知在连控制端进入重连等待，由桌面端无缝接手。
        if stop.is_cancelled() && user_logged_in() {
            client.host.announce_session_change().await;
        }
        preparation.cancel();
        let _ = preparing.await;
        client.host.retire();
        if presence.task.is_finished() {
            let result = presence
                .task
                .await
                .unwrap_or_else(|error| Err(error.into()));
            kicked = result
                .as_ref()
                .err()
                .and_then(|e| e.downcast_ref::<crate::transport::signal::SignalFailure>())
                .is_some_and(|e| matches!(e, crate::transport::signal::SignalFailure::Kicked));
            if let Err(error) = &result {
                tracing::warn!(edition = ?client.edition(), error = %format!("{error:#}"), "登录界面在线中断");
            }
        } else {
            presence.close().await;
        }
        client.close().await;
        // 同一台设备在别处上线（控制中心抢先了）时不要和它互踢，等服务来停。
        if kicked {
            tracing::info!(edition = ?client.edition(), "登录界面的在线被别处接替，等待服务处理");
            stop.cancelled().await;
            break;
        }
        if stop.is_cancelled() {
            break;
        }
        let delay = device_handle.startup_retry_delay().await?;
        tokio::select! {
            _ = stop.cancelled() => break,
            _ = tokio::time::sleep(delay) => (),
        }
    }
    Ok(())
}
