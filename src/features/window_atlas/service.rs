//! 主界面内嵌的「应用窗口模式」后台连接生命周期管理（结构对齐 `terminal::service`）。
use crate::account::api::DeviceInfo;
use crate::account::client::AuthenticatedClient;
use crate::features::stream_control::StreamControlHandle;
use crate::media::ConnectionMediaOptions;
use crate::session::controller::{ControllerConnection, takeover};
use anyhow::{Context, Result, ensure};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use tokio_util::sync::CancellationToken;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Phase {
    Connecting,
    Ready,
    Failed,
}

#[derive(Clone)]
pub(crate) struct Snapshot {
    pub phase: Phase,
    pub error: Option<String>,
    pub control: Option<StreamControlHandle>,
}

impl Default for Snapshot {
    fn default() -> Self {
        Self {
            phase: Phase::Connecting,
            error: None,
            control: None,
        }
    }
}

struct Service {
    client: Arc<AuthenticatedClient>,
    state: Arc<Mutex<Snapshot>>,
    stop: CancellationToken,
    done: CancellationToken,
}

fn services() -> &'static Mutex<HashMap<String, Arc<Service>>> {
    static SERVICES: OnceLock<Mutex<HashMap<String, Arc<Service>>>> = OnceLock::new();
    SERVICES.get_or_init(Mutex::default)
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

fn key(edition: crate::account::edition::Edition, controller: &str, target: &str) -> String {
    format!("{}:{controller}:{target}", edition.code())
}

pub(crate) fn snapshot(
    edition: crate::account::edition::Edition,
    controller: &str,
    target: &str,
) -> Option<Snapshot> {
    lock(services())
        .get(&key(edition, controller, target))
        .map(|s| lock(&s.state).clone())
}

pub(crate) fn is_active(
    edition: crate::account::edition::Edition,
    controller: &str,
    target: &str,
) -> bool {
    snapshot(edition, controller, target)
        .is_some_and(|s| matches!(s.phase, Phase::Connecting | Phase::Ready))
}

pub(crate) fn start(
    client: Arc<AuthenticatedClient>,
    device: DeviceInfo,
    options: ConnectionMediaOptions,
    takeover: Option<takeover::Approval>,
) {
    let key = key(client.edition(), &client.device_id(), &device.device_id);
    let mut map = lock(services());
    map.retain(|_, s| !s.done.is_cancelled());
    if let Some(existing) = map.get(&key) {
        let phase = lock(&existing.state).phase;
        if Arc::ptr_eq(&existing.client, &client) && phase != Phase::Failed {
            if let Some(control) = lock(&existing.state).control.clone() {
                control.window_atlas().request_window_list();
            }
            return;
        }
        if let Some(stale) = map.remove(&key) {
            stale.stop.cancel();
        }
    }

    let state = Arc::new(Mutex::new(Snapshot {
        phase: Phase::Connecting,
        error: None,
        control: None,
    }));
    let stop = client.ended().child_token();
    let done = CancellationToken::new();
    let task_done = done.clone();
    let service = Arc::new(Service {
        client: Arc::clone(&client),
        state: Arc::clone(&state),
        stop: stop.clone(),
        done,
    });
    map.insert(key.clone(), Arc::clone(&service));
    drop(map);

    let shared_state = Arc::clone(&state);
    let service_key = key;
    tokio::spawn(async move {
        let _done = task_done.drop_guard();
        let outcome = run(
            client,
            device,
            options,
            takeover,
            Arc::clone(&shared_state),
            stop.clone(),
        )
        .await;
        match outcome {
            Ok(()) => {
                // 正常或手动断开：从注册表摘除自身，避免已断开的条目残留界面。
                let mut map = lock(services());
                if map
                    .get(&service_key)
                    .is_some_and(|cur| Arc::ptr_eq(cur, &service))
                {
                    map.remove(&service_key);
                }
            }
            Err(error) => {
                if !stop.is_cancelled() {
                    tracing::warn!(error = %format!("{error:#}"), "window atlas service stopped");
                    let mut snap = lock(&shared_state);
                    snap.phase = Phase::Failed;
                    snap.error = Some(format!("{error:#}"));
                    snap.control = None;
                }
            }
        }
    });
}

pub(crate) fn disconnect(
    edition: crate::account::edition::Edition,
    controller: &str,
    target: &str,
) {
    if let Some(service) = lock(services()).remove(&key(edition, controller, target)) {
        if let Some(control) = lock(&service.state).control.clone() {
            control.window_atlas().close_all_windows();
        }
        service.stop.cancel();
    }
}

pub(crate) async fn shutdown_all() {
    let all = std::mem::take(&mut *lock(services()));
    for service in all.values() {
        if let Some(control) = lock(&service.state).control.clone() {
            control.window_atlas().close_all_windows();
        }
        service.stop.cancel();
    }
    for service in all.values() {
        service.done.cancelled().await;
    }
}

pub(crate) async fn shutdown_edition(edition: crate::account::edition::Edition) {
    let prefix = format!("{}:", edition.code());
    let removed = {
        let mut map = lock(services());
        let keys: Vec<String> = map
            .keys()
            .filter(|k| k.starts_with(&prefix))
            .cloned()
            .collect();
        keys.into_iter()
            .filter_map(|k| map.remove(&k))
            .collect::<Vec<_>>()
    };
    for service in &removed {
        if let Some(control) = lock(&service.state).control.clone() {
            control.window_atlas().close_all_windows();
        }
        service.stop.cancel();
    }
    for service in &removed {
        service.done.cancelled().await;
    }
}

async fn run(
    client: Arc<AuthenticatedClient>,
    device: DeviceInfo,
    options: ConnectionMediaOptions,
    takeover: Option<takeover::Approval>,
    state: Arc<Mutex<Snapshot>>,
    stop: CancellationToken,
) -> Result<()> {
    let list = tokio::select! {
        biased;
        _ = stop.cancelled() => anyhow::bail!("已取消连接"),
        res = client.list_devices() => res?,
    };
    let current = list
        .my_binded_devices
        .iter()
        .find(|d| d.device_id == device.device_id)
        .context("设备已不在当前账号中")?;
    ensure!(
        matches!(current.platform, 1 | 4)
            && current.controllable
            && current.controlled_support
            && current.is_connected(),
        "设备当前不可连接"
    );
    ensure!(current.device_id != client.device_id(), "不能连接本机虚拟设备");
    let policy = client
        .feature_catalog()
        .policy(current.platform, &current.version_name);

    let connection = ControllerConnection::connect_window_atlas(
        &client,
        current,
        policy,
        options,
        &stop,
        takeover,
    )
    .await?;

    if let Err(error) = connection.prepare_window_atlas().await {
        let _ = connection.close().await;
        return Err(error);
    }

    let control = connection.stream_control_handle();
    {
        let mut snap = lock(&state);
        snap.phase = Phase::Ready;
        snap.error = None;
        snap.control = Some(control.clone());
    }
    control.window_atlas().request_window_list();

    let end = tokio::select! {
        biased;
        _ = stop.cancelled() => Ok(()),
        res = connection.end_waiter() => res,
    };

    control.window_atlas().close_all_windows();
    let _ = connection.close().await;
    end
}
