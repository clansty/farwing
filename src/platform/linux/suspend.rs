//! Linux 通过 systemd-logind（或兼容的 elogind）D-Bus 信号感知系统休眠/唤醒。
//! 持有 delay 阻止锁可在系统冻结进程前通知各异步会话中止旧连接；若环境无 logind，
//! 降级为不阻塞启动并仅打印告警。
use anyhow::{Context, Result};
use std::sync::OnceLock;
use zbus::blocking::{Connection, Proxy};
use zbus::zvariant::OwnedFd;

fn acquire_delay_lock(manager: &Proxy<'_>) -> Option<OwnedFd> {
    match manager.call::<_, _, OwnedFd>(
        "Inhibit",
        &("sleep", "OpenUUYC", "系统休眠前清理远端会话与连接", "delay"),
    ) {
        Ok(fd) => Some(fd),
        Err(error) => {
            tracing::debug!(%error, "unable to acquire systemd-logind delay sleep inhibitor");
            None
        }
    }
}

fn watch() -> Result<()> {
    let connection = Connection::system().context("连接系统 D-Bus 总线失败")?;
    let manager = Proxy::new(
        &connection,
        "org.freedesktop.login1",
        "/org/freedesktop/login1",
        "org.freedesktop.login1.Manager",
    )
    .context("systemd-logind 不可用")?;
    let signals = manager
        .receive_signal("PrepareForSleep")
        .context("订阅 PrepareForSleep 信号失败")?;
    let mut delay_lock = acquire_delay_lock(&manager);
    for signal in signals {
        let Ok(suspended) = signal.body().deserialize::<bool>() else {
            continue;
        };
        crate::platform::suspend::transition(suspended);
        if suspended {
            // 给异步运行时短暂时间传播 watch 取消各连接，再释放 delay 锁让内核休眠。
            std::thread::sleep(std::time::Duration::from_millis(50));
            delay_lock.take();
        } else if delay_lock.is_none() {
            delay_lock = acquire_delay_lock(&manager);
        }
    }
    crate::platform::suspend::transition(false);
    Ok(())
}

pub(crate) fn ensure_registered() {
    static STARTED: OnceLock<()> = OnceLock::new();
    STARTED.get_or_init(|| {
        if let Err(error) = std::thread::Builder::new()
            .name("linux-suspend".into())
            .spawn(|| {
                if let Err(error) = watch() {
                    tracing::warn!(%error, "systemd-logind suspend monitoring unavailable");
                }
            })
        {
            tracing::warn!(%error, "failed to spawn linux suspend monitor thread");
        }
    });
}
