//! 进程级系统休眠/唤醒状态与操作期次（epoch）。
//! 回调内不持有任何账号、配置或业务资源。
use anyhow::{Context, Result, ensure};
use std::sync::{
    OnceLock,
    atomic::{AtomicU64, Ordering},
};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct State {
    pub suspended: bool,
    pub epoch: u64,
}

static VALUE: AtomicU64 = AtomicU64::new(0);
static CHANGES: OnceLock<watch::Sender<State>> = OnceLock::new();
#[cfg(target_os = "linux")]
static ON_RESUME: std::sync::Mutex<Vec<Box<dyn Fn() + Send>>> = std::sync::Mutex::new(Vec::new());

/// 登记系统唤醒后的回调，并确保后台已订阅 logind 睡眠事件。
#[cfg(target_os = "linux")]
pub(crate) fn on_resume(callback: impl Fn() + Send + 'static) {
    ON_RESUME
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push(Box::new(callback));
    let _ = subscribe();
}

pub(crate) fn state() -> State {
    let value = VALUE.load(Ordering::Acquire);
    State {
        suspended: value & 1 != 0,
        epoch: value >> 1,
    }
}

pub(crate) fn valid(epoch: u64) -> bool {
    let now = state();
    !now.suspended && now.epoch == epoch
}

/// 网络切换或路由变更时递增期次（保持非休眠态），复用 `wait_power_interrupted`
/// 立即中止可能已半开的旧信令连接并跳过退避重连。
#[cfg(target_os = "android")]
pub(crate) fn bump_epoch(reason: &str) {
    let next = VALUE.fetch_add(2, Ordering::AcqRel).wrapping_add(2) & !1;
    let epoch = next >> 1;
    tracing::info!(reason, epoch, "Android 网络期次变化，触发信令立即重建");
    if let Some(changes) = CHANGES.get() {
        changes.send_if_modified(|published| {
            let now = state();
            if *published == now {
                return false;
            }
            *published = now;
            true
        });
    }
}

pub(super) fn transition(suspended: bool) {
    let mut old = VALUE.load(Ordering::Acquire);
    loop {
        if (old & 1 != 0) == suspended {
            return;
        }
        let next = if suspended {
            old.wrapping_add(2) | 1
        } else {
            old & !1
        };
        match VALUE.compare_exchange_weak(old, next, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => break,
            Err(current) => old = current,
        }
    }
    tracing::info!(suspended, epoch = state().epoch, "系统电源状态已切换");
    if let Some(changes) = CHANGES.get() {
        // 消费方同时比对 epoch 与当前状态：极快的休眠/唤醒不能因 watch 合并而丢失。
        changes.send_if_modified(|published| {
            let now = state();
            if *published == now {
                return false;
            }
            *published = now;
            true
        });
    }
    #[cfg(target_os = "linux")]
    if !suspended {
        for callback in ON_RESUME.lock().unwrap_or_else(|e| e.into_inner()).iter() {
            callback();
        }
    }
}

pub(crate) fn subscribe() -> Result<watch::Receiver<State>> {
    let changes = CHANGES.get_or_init(|| watch::channel(state()).0);
    #[cfg(windows)]
    super::windows::suspend::ensure_registered()?;
    #[cfg(target_os = "linux")]
    super::linux::suspend::ensure_registered();
    Ok(changes.subscribe())
}

pub(crate) struct Bound {
    epoch: u64,
    changes: watch::Receiver<State>,
}

impl Bound {
    pub fn new() -> Result<Self> {
        let changes = subscribe()?;
        let initial = state();
        ensure!(!initial.suspended, "系统正在休眠，暂不建立新会话");
        Ok(Self {
            epoch: initial.epoch,
            changes,
        })
    }

    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    pub fn valid(&self) -> bool {
        valid(self.epoch)
    }

    pub async fn interrupted(&mut self) {
        while self.valid() {
            if self.changes.changed().await.is_err() {
                break;
            }
        }
    }
}

/// 将异步连接尝试绑定到同一个唤醒期次。
pub(crate) struct Cancellation(tokio::task::JoinHandle<()>);

impl Cancellation {
    pub fn new(cancel: &CancellationToken) -> Result<Self> {
        let mut power = Bound::new().context("准备连接的系统状态")?;
        let cancel = cancel.clone();
        Ok(Self(tokio::spawn(async move {
            tokio::select! {
                biased;
                _ = power.interrupted() => cancel.cancel(),
                _ = cancel.cancelled() => (),
            }
        })))
    }
}

impl Drop for Cancellation {
    fn drop(&mut self) {
        self.0.abort();
    }
}
