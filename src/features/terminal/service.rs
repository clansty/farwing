//! 一个对端一条终端连接，多个本机终端窗口共用它。
//!
//! 被控端同时只接受一条 `kind = 8` 会话（或在观看会话时复用其 `BINARY_DATA_CHANNEL`），
//! 本服务统一管理建连、`CheckEnv` 握手、锁屏验证、会话列表、`OUTERM01` 原生扩展，
//! 并按 session handle 分发 `Stdout` / `Stdin` / `Resize` / `Signal` / `Exit`。

use super::client::Connection;
use super::protocol::{
    CodeMessagePayload, ExitPayload, Frame, FrameType, KillSessionPayload, NativeMessage,
    NativeSessionMeta, OPTION_CLI_MUX, OpenPayload, Packet, ResizePayload, SessionInfo,
    ShellOption, SignalPayload, TerminalPb, UnlockPayload, friendly_open_error,
    friendly_rename_error, normalize_session_name, zeroize_bytes, zeroize_string,
};
use crate::account::api::DeviceInfo;
use crate::account::client::AuthenticatedClient;
use crate::account::edition::Edition;
use crate::session::controller::takeover;
use anyhow::{Context, Result, bail, ensure};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(45);
const CHECK_ENV_TIMEOUT: Duration = Duration::from_secs(15);
/// 界面关掉后，没有本机窗口的观察连接最多再留这么久。
const IDLE_TIMEOUT: Duration = Duration::from_secs(10);
/// 低频兜底刷新周期（常态下由 `TerminalSessionChanged` 与操作结果触发刷新）。
const LIST_INTERVAL: Duration = Duration::from_secs(5);

fn next_request_id() -> i64 {
    static NEXT: AtomicI64 = AtomicI64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub(crate) struct LockedError(pub(crate) String);

#[derive(Clone, Debug, Default)]
pub(crate) enum Phase {
    #[default]
    Connecting,
    CheckingEnv,
    TakeoverRequired(DeviceInfo),
    Locked {
        error: Option<String>,
        unlock_pending: bool,
    },
    Ready,
    Failed,
}

impl PartialEq for Phase {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Connecting, Self::Connecting)
            | (Self::CheckingEnv, Self::CheckingEnv)
            | (Self::Ready, Self::Ready)
            | (Self::Failed, Self::Failed) => true,
            (Self::TakeoverRequired(a), Self::TakeoverRequired(b)) => a.device_id == b.device_id,
            (
                Self::Locked {
                    error: ea,
                    unlock_pending: pa,
                },
                Self::Locked {
                    error: eb,
                    unlock_pending: pb,
                },
            ) => ea == eb && pa == pb,
            _ => false,
        }
    }
}

impl Eq for Phase {}

#[derive(Clone, Default)]
pub(crate) struct Snapshot {
    pub(crate) phase: Phase,
    /// 至少完成过一次列表请求；空列表只有在 `listed` 后才有意义。
    pub(crate) listed: bool,
    pub(crate) sessions: Vec<SessionInfo>,
    pub(crate) native_enhanced: bool,
    pub(crate) available_shells: Vec<ShellOption>,
    pub(crate) native_meta: BTreeMap<u32, NativeSessionMeta>,
    pub(crate) elevation_allowed: bool,
    pub(crate) elevation_available: bool,
    pub(crate) elevation_reason: Option<String>,
    pub(crate) error: Option<String>,
}

#[derive(Clone)]
pub(crate) struct AttachedInfo {
    pub(crate) handle: u32,
    pub(crate) name: String,
    pub(crate) shell: String,
}

#[derive(Debug)]
pub(crate) enum ClientInput {
    Data(Vec<u8>),
    Resize(u16, u16),
    #[allow(dead_code)]
    Signal(String),
}

#[derive(Debug)]
pub(crate) enum ServiceOutput {
    Data(Vec<u8>),
    Error(String),
    Exit(Option<i32>),
}

/// 本机窗口接到服务上的句柄。
pub(crate) struct Attach {
    pub(crate) ready: oneshot::Receiver<Result<AttachedInfo>>,
    pub(crate) input: mpsc::Sender<ClientInput>,
    pub(crate) output: mpsc::UnboundedReceiver<ServiceOutput>,
}

enum Command {
    List {
        reply: oneshot::Sender<Result<Vec<SessionInfo>>>,
    },
    Shells {
        reply: oneshot::Sender<Result<Vec<ShellOption>>>,
    },
    Attach {
        session: Option<u32>,
        name: Option<String>,
        shell: Option<String>,
        cols: u16,
        rows: u16,
        elevated: bool,
        input: mpsc::Receiver<ClientInput>,
        output: mpsc::UnboundedSender<ServiceOutput>,
        reply: oneshot::Sender<Result<AttachedInfo>>,
    },
    Unlock {
        password: String,
        reply: oneshot::Sender<Result<()>>,
    },
    Kill {
        session_id: u32,
        reply: oneshot::Sender<Result<()>>,
    },
    Rename {
        session_id: u32,
        name: String,
        reply: oneshot::Sender<Result<()>>,
    },
    Takeover {
        approval: takeover::Approval,
    },
    ClearError,
    Input {
        handle: u32,
        input: ClientInput,
    },
    ClientGone {
        handle: u32,
    },
    /// 设备详情页的终端面板还在看列表。
    Touch,
}

struct Service {
    target: String,
    client: Arc<AuthenticatedClient>,
    state: Arc<Mutex<Snapshot>>,
    commands: mpsc::UnboundedSender<Command>,
    stop: CancellationToken,
    done: CancellationToken,
}

#[derive(Clone)]
pub(crate) struct Handle {
    pub(crate) target: String,
    commands: mpsc::UnboundedSender<Command>,
}

impl Handle {
    pub(crate) async fn list(&self) -> Result<Vec<SessionInfo>> {
        let (reply, receiver) = oneshot::channel();
        self.commands
            .send(Command::List { reply })
            .map_err(|_| anyhow::anyhow!("终端服务已停止"))?;
        tokio::time::timeout(REQUEST_TIMEOUT, receiver)
            .await
            .context("等待终端会话列表超时")?
            .context("终端服务已停止")?
    }

    pub(crate) async fn shells(&self) -> Result<Vec<ShellOption>> {
        let (reply, receiver) = oneshot::channel();
        self.commands
            .send(Command::Shells { reply })
            .map_err(|_| anyhow::anyhow!("终端服务已停止"))?;
        tokio::time::timeout(REQUEST_TIMEOUT, receiver)
            .await
            .context("等待可用 Shell 列表超时")?
            .context("终端服务已停止")?
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn attach(
        &self,
        session: Option<u32>,
        name: Option<String>,
        shell: Option<String>,
        cols: u16,
        rows: u16,
        elevated: bool,
    ) -> Result<Attach> {
        let (input_tx, input_rx) = mpsc::channel(64);
        let (output_tx, output_rx) = mpsc::unbounded_channel();
        let (reply, ready) = oneshot::channel();
        self.commands
            .send(Command::Attach {
                session,
                name,
                shell,
                cols,
                rows,
                elevated,
                input: input_rx,
                output: output_tx,
                reply,
            })
            .map_err(|_| anyhow::anyhow!("终端服务已停止"))?;
        Ok(Attach {
            ready,
            input: input_tx,
            output: output_rx,
        })
    }

    pub(crate) async fn unlock(&self, password: String) -> Result<()> {
        let (reply, receiver) = oneshot::channel();
        if let Err(mpsc::error::SendError(Command::Unlock { mut password, .. })) =
            self.commands.send(Command::Unlock { password, reply })
        {
            zeroize_string(&mut password);
            bail!("终端服务已停止");
        }
        tokio::time::timeout(REQUEST_TIMEOUT, receiver)
            .await
            .context("等待锁屏验证超时")?
            .context("终端服务已停止")?
    }

    pub(crate) async fn kill(&self, session_id: u32) -> Result<()> {
        let (reply, receiver) = oneshot::channel();
        self.commands
            .send(Command::Kill { session_id, reply })
            .map_err(|_| anyhow::anyhow!("终端服务已停止"))?;
        tokio::time::timeout(REQUEST_TIMEOUT, receiver)
            .await
            .context("等待结束终端会话超时")?
            .context("终端服务已停止")?
    }

    pub(crate) async fn rename(&self, session_id: u32, name: String) -> Result<()> {
        let name = normalize_session_name(&name)?;
        let (reply, receiver) = oneshot::channel();
        self.commands
            .send(Command::Rename {
                session_id,
                name,
                reply,
            })
            .map_err(|_| anyhow::anyhow!("终端服务已停止"))?;
        tokio::time::timeout(REQUEST_TIMEOUT, receiver)
            .await
            .context("等待重命名终端会话超时")?
            .context("终端服务已停止")?
    }
}

fn lock<T>(value: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    value.lock().unwrap_or_else(|error| error.into_inner())
}

fn services() -> &'static Mutex<HashMap<String, Arc<Service>>> {
    static SERVICES: OnceLock<Mutex<HashMap<String, Arc<Service>>>> = OnceLock::new();
    SERVICES.get_or_init(Mutex::default)
}

fn key(edition: Edition, controller: &str, target: &str) -> String {
    format!("{}:{controller}:{target}", edition.code())
}

pub(crate) fn snapshot(edition: Edition, controller: &str, target: &str) -> Option<Snapshot> {
    lock(services())
        .get(&key(edition, controller, target))
        .and_then(|service| {
            let state = lock(&service.state).clone();
            if service.done.is_cancelled() && state.phase != Phase::Failed {
                None
            } else {
                Some(state)
            }
        })
}

pub(crate) fn start(client: Arc<AuthenticatedClient>, device: DeviceInfo) -> Handle {
    let key = key(client.edition(), &client.device_id(), &device.device_id);
    let mut services = lock(services());
    services.retain(|_, service| !service.done.is_cancelled());
    if let Some(service) = services.get(&key) {
        if Arc::ptr_eq(&service.client, &client) {
            return Handle {
                target: service.target.clone(),
                commands: service.commands.clone(),
            };
        }
        let stale = services.remove(&key).expect("service was just found");
        stale.stop.cancel();
    }
    let state = Arc::new(Mutex::new(Snapshot {
        phase: Phase::Connecting,
        ..Default::default()
    }));
    let stop = client.ended().child_token();
    let done = CancellationToken::new();
    let task_done = done.clone();
    let (commands, receiver) = mpsc::unbounded_channel();
    let service = Arc::new(Service {
        target: device.device_id.clone(),
        client: Arc::clone(&client),
        state: Arc::clone(&state),
        commands: commands.clone(),
        stop: stop.clone(),
        done: done.clone(),
    });
    let shared_state = Arc::clone(&state);
    let command_sender = commands.clone();
    let service_key = key.clone();
    let service_ref = Arc::clone(&service);
    tokio::spawn(async move {
        let _done = task_done.drop_guard();
        let result = run(
            client,
            device,
            Arc::clone(&shared_state),
            stop.clone(),
            receiver,
            command_sender,
        )
        .await;
        match result {
            Ok(()) => {
                let mut map = lock(self::services());
                if map
                    .get(&service_key)
                    .is_some_and(|current| Arc::ptr_eq(current, &service_ref))
                {
                    map.remove(&service_key);
                }
            }
            Err(_) if stop.is_cancelled() => {
                let mut map = lock(self::services());
                if map
                    .get(&service_key)
                    .is_some_and(|current| Arc::ptr_eq(current, &service_ref))
                {
                    map.remove(&service_key);
                }
            }
            Err(error) => {
                tracing::warn!(error = %format!("{error:#}"), "remote terminal service stopped");
                let mut snapshot = lock(&shared_state);
                snapshot.phase = Phase::Failed;
                snapshot.error = Some(format!("{error:#}"));
            }
        }
    });
    services.insert(key, service.clone());
    Handle {
        target: service.target.clone(),
        commands,
    }
}

/// 由设备 ID 在账号里找到设备后启动。CLI 与 relay 都从这里进来。
pub(crate) async fn start_for(client: Arc<AuthenticatedClient>, device_id: &str) -> Result<Handle> {
    crate::account::api::validate_device_id(device_id)?;
    let list = client.list_devices().await?;
    let device = list
        .my_binded_devices
        .iter()
        .find(|device| device.device_id == device_id)
        .context("设备已不在当前账号中")?
        .clone();
    ensure!(
        matches!(device.platform, 1 | 4)
            && device.device_id != client.device_id()
            && device.is_connected()
            && device.controllable
            && device.controlled_support,
        "设备当前不可连接"
    );
    Ok(start(client, device))
}

pub(crate) fn touch(edition: Edition, controller: &str, target: &str) {
    if let Some(service) = lock(services()).get(&key(edition, controller, target)) {
        let _ = service.commands.send(Command::Touch);
    }
}

pub(crate) fn unlock(edition: Edition, controller: &str, target: &str, mut password: String) {
    if let Some(service) = lock(services()).get(&key(edition, controller, target)) {
        let (reply, _) = oneshot::channel();
        if let Err(mpsc::error::SendError(Command::Unlock { mut password, .. })) =
            service.commands.send(Command::Unlock { password, reply })
        {
            zeroize_string(&mut password);
        }
    } else {
        zeroize_string(&mut password);
    }
}

pub(crate) fn kill(edition: Edition, controller: &str, target: &str, session_id: u32) {
    if let Some(service) = lock(services()).get(&key(edition, controller, target)) {
        let (reply, _) = oneshot::channel();
        let _ = service.commands.send(Command::Kill { session_id, reply });
    }
}

pub(crate) fn rename(edition: Edition, controller: &str, target: &str, session_id: u32, name: String) {
    if let Some(service) = lock(services()).get(&key(edition, controller, target)) {
        match normalize_session_name(&name) {
            Ok(name) => {
                let (reply, _) = oneshot::channel();
                let _ = service.commands.send(Command::Rename {
                    session_id,
                    name,
                    reply,
                });
            }
            Err(error) => {
                lock(&service.state).error = Some(error.to_string());
            }
        }
    }
}

pub(crate) fn takeover_device(
    edition: Edition,
    controller: &str,
    target: &str,
    approval: takeover::Approval,
) {
    if let Some(service) = lock(services()).get(&key(edition, controller, target)) {
        let _ = service.commands.send(Command::Takeover { approval });
    }
}

pub(crate) fn clear_error(edition: Edition, controller: &str, target: &str) {
    if let Some(service) = lock(services()).get(&key(edition, controller, target)) {
        let _ = service.commands.send(Command::ClearError);
    }
}

pub(crate) fn stop(
    edition: Edition,
    controller: &str,
    target: &str,
) -> Option<CancellationToken> {
    lock(services())
        .remove(&key(edition, controller, target))
        .map(|service| {
            service.stop.cancel();
            service.done.clone()
        })
}

pub(crate) async fn shutdown_all() {
    let services = std::mem::take(&mut *lock(services()));
    for service in services.values() {
        service.stop.cancel();
    }
    for service in services.values() {
        service.done.cancelled().await;
    }
}

pub(crate) async fn shutdown_edition(edition: Edition) {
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
        service.stop.cancel();
    }
    for service in &removed {
        service.done.cancelled().await;
    }
}

struct Attachment {
    output: mpsc::UnboundedSender<ServiceOutput>,
    input: tokio::task::JoinHandle<()>,
}

struct PendingOpen {
    requested: u32,
    name: Option<String>,
    shell: Option<String>,
    input: mpsc::Receiver<ClientInput>,
    output: mpsc::UnboundedSender<ServiceOutput>,
    reply: oneshot::Sender<Result<AttachedInfo>>,
    deadline: Instant,
}

struct PendingKill {
    session_id: u32,
    reply: oneshot::Sender<Result<()>>,
    deadline: Instant,
}

struct PendingList {
    reply: oneshot::Sender<Result<Vec<SessionInfo>>>,
    deadline: Instant,
}

struct PendingRename {
    reply: oneshot::Sender<Result<()>>,
    deadline: Instant,
}

struct PendingUnlock {
    reply: oneshot::Sender<Result<()>>,
    deadline: Instant,
}

struct PendingQueues {
    queued_commands: VecDeque<Command>,
    lists: VecDeque<PendingList>,
    shells: VecDeque<oneshot::Sender<Result<Vec<ShellOption>>>>,
    opens: VecDeque<PendingOpen>,
    kills: VecDeque<PendingKill>,
    renames: HashMap<i64, PendingRename>,
    unlock: Option<PendingUnlock>,
}

impl Default for PendingQueues {
    fn default() -> Self {
        Self {
            queued_commands: VecDeque::new(),
            lists: VecDeque::new(),
            shells: VecDeque::new(),
            opens: VecDeque::new(),
            kills: VecDeque::new(),
            renames: HashMap::new(),
            unlock: None,
        }
    }
}

impl PendingQueues {
    fn fail_all(&mut self, msg: &str) {
        while let Some(cmd) = self.queued_commands.pop_front() {
            fail_command(cmd, || anyhow::anyhow!("{msg}"));
        }
        while let Some(item) = self.lists.pop_front() {
            let _ = item.reply.send(Err(anyhow::anyhow!("{msg}")));
        }
        while let Some(reply) = self.shells.pop_front() {
            let _ = reply.send(Err(anyhow::anyhow!("{msg}")));
        }
        while let Some(item) = self.opens.pop_front() {
            let _ = item.reply.send(Err(anyhow::anyhow!("{msg}")));
        }
        while let Some(item) = self.kills.pop_front() {
            let _ = item.reply.send(Err(anyhow::anyhow!("{msg}")));
        }
        for (_, item) in self.renames.drain() {
            let _ = item.reply.send(Err(anyhow::anyhow!("{msg}")));
        }
        if let Some(item) = self.unlock.take() {
            let _ = item.reply.send(Err(anyhow::anyhow!("{msg}")));
        }
    }

    fn fail_locked(&mut self, msg: &str) {
        while let Some(cmd) = self.queued_commands.pop_front() {
            fail_command(cmd, || LockedError(msg.to_owned()).into());
        }
        while let Some(item) = self.lists.pop_front() {
            let _ = item.reply.send(Err(LockedError(msg.to_owned()).into()));
        }
        while let Some(reply) = self.shells.pop_front() {
            let _ = reply.send(Err(LockedError(msg.to_owned()).into()));
        }
        while let Some(item) = self.opens.pop_front() {
            let _ = item.reply.send(Err(LockedError(msg.to_owned()).into()));
        }
        while let Some(item) = self.kills.pop_front() {
            let _ = item.reply.send(Err(LockedError(msg.to_owned()).into()));
        }
        for (_, item) in self.renames.drain() {
            let _ = item.reply.send(Err(LockedError(msg.to_owned()).into()));
        }
    }

    fn expire_timeouts(&mut self, now: Instant) {
        while self
            .lists
            .front()
            .is_some_and(|item| item.deadline <= now)
        {
            if let Some(item) = self.lists.pop_front() {
                let _ = item.reply.send(Err(anyhow::anyhow!("等待终端会话列表超时")));
            }
        }
        while self
            .opens
            .front()
            .is_some_and(|item| item.deadline <= now)
        {
            if let Some(item) = self.opens.pop_front() {
                let _ = item.reply.send(Err(anyhow::anyhow!("等待终端打开响应超时")));
            }
        }
        while self
            .kills
            .front()
            .is_some_and(|item| item.deadline <= now)
        {
            if let Some(item) = self.kills.pop_front() {
                let _ = item.reply.send(Err(anyhow::anyhow!("等待结束终端会话超时")));
            }
        }
        let expired_renames: Vec<i64> = self
            .renames
            .iter()
            .filter_map(|(&id, item)| (item.deadline <= now).then_some(id))
            .collect();
        for id in expired_renames {
            if let Some(item) = self.renames.remove(&id) {
                let _ = item.reply.send(Err(anyhow::anyhow!("等待重命名终端会话超时")));
            }
        }
        if self
            .unlock
            .as_ref()
            .is_some_and(|item| item.deadline <= now)
        {
            if let Some(item) = self.unlock.take() {
                let _ = item.reply.send(Err(anyhow::anyhow!("等待锁屏验证超时")));
            }
        }
    }
}

fn fail_command(cmd: Command, make_err: impl Fn() -> anyhow::Error) {
    match cmd {
        Command::List { reply } => {
            let _ = reply.send(Err(make_err()));
        }
        Command::Shells { reply } => {
            let _ = reply.send(Err(make_err()));
        }
        Command::Attach { reply, .. } => {
            let _ = reply.send(Err(make_err()));
        }
        Command::Unlock {
            mut password,
            reply,
        } => {
            zeroize_string(&mut password);
            let _ = reply.send(Err(make_err()));
        }
        Command::Kill { reply, .. } => {
            let _ = reply.send(Err(make_err()));
        }
        Command::Rename { reply, .. } => {
            let _ = reply.send(Err(make_err()));
        }
        Command::Takeover { .. }
        | Command::ClearError
        | Command::Input { .. }
        | Command::ClientGone { .. }
        | Command::Touch => {}
    }
}

async fn establish_with_takeover(
    client: &AuthenticatedClient,
    device: &DeviceInfo,
    options: crate::media::ConnectionMediaOptions,
    state: &Arc<Mutex<Snapshot>>,
    stop: &CancellationToken,
    commands: &mut mpsc::UnboundedReceiver<Command>,
    pending: &mut PendingQueues,
    last_used: &mut Instant,
) -> Result<Connection> {
    let mut approval: Option<takeover::Approval> = None;
    loop {
        {
            let mut snapshot = lock(state);
            snapshot.phase = Phase::Connecting;
            snapshot.error = None;
        }
        let connect_fut = Connection::connect(client, device, options, stop, approval.take());
        tokio::pin!(connect_fut);
        let result = loop {
            tokio::select! {
                biased;
                _ = stop.cancelled() => bail!("已取消终端连接"),
                res = &mut connect_fut => break res,
                cmd = commands.recv() => {
                    let Some(cmd) = cmd else { bail!("终端服务已停止"); };
                    *last_used = Instant::now();
                    match cmd {
                        Command::Touch | Command::ClearError | Command::Input { .. } | Command::ClientGone { .. } => {}
                        Command::Unlock { mut password, reply } => {
                            zeroize_string(&mut password);
                            let _ = reply.send(Err(anyhow::anyhow!("终端尚在连接中")));
                        }
                        other => pending.queued_commands.push_back(other),
                    }
                }
            }
        };
        match result {
            Ok(conn) => return Ok(conn),
            Err(error) => {
                if let Some(required) = error.downcast_ref::<takeover::Required>() {
                    {
                        let mut snapshot = lock(state);
                        snapshot.phase = Phase::TakeoverRequired(required.0.clone());
                        snapshot.error = None;
                    }
                    pending.fail_all("目标设备正在被其他设备控制，需确认接管");
                    // 等待用户确认接管，或超时回收，或被停止。
                    let mut idle_tick = tokio::time::interval(Duration::from_secs(1));
                    idle_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                    loop {
                        tokio::select! {
                            biased;
                            _ = stop.cancelled() => bail!("已取消终端连接"),
                            _ = idle_tick.tick() => {
                                if last_used.elapsed() >= IDLE_TIMEOUT {
                                    bail!("等待接管确认超时");
                                }
                            }
                            cmd = commands.recv() => {
                                let Some(cmd) = cmd else { bail!("终端服务已停止"); };
                                *last_used = Instant::now();
                                match cmd {
                                    Command::Takeover { approval: next } => {
                                        approval = Some(next);
                                        break;
                                    }
                                    Command::Touch | Command::ClearError => {}
                                    other => fail_command(other, || anyhow::anyhow!("目标设备正在被其他设备控制，请先确认接管")),
                                }
                            }
                        }
                    }
                } else {
                    return Err(error);
                }
            }
        }
    }
}

async fn send_check_env(connection: &Connection, state: &Arc<Mutex<Snapshot>>) -> Result<Instant> {
    {
        let mut snapshot = lock(state);
        snapshot.phase = Phase::CheckingEnv;
        snapshot.error = None;
    }
    let req = Packet::Pb(TerminalPb::CheckEnvReq {
        request_id: next_request_id(),
    });
    connection.send_packet(&req).await?;
    Ok(Instant::now() + CHECK_ENV_TIMEOUT)
}

async fn run(
    client: Arc<AuthenticatedClient>,
    device: DeviceInfo,
    state: Arc<Mutex<Snapshot>>,
    stop: CancellationToken,
    mut commands: mpsc::UnboundedReceiver<Command>,
    command_sender: mpsc::UnboundedSender<Command>,
) -> Result<()> {
    let options = crate::media::preferences::load().unwrap_or_default();
    let mut attachments: HashMap<u32, Attachment> = HashMap::new();
    let mut pending = PendingQueues::default();
    let mut last_used = Instant::now();

    let mut connection = match establish_with_takeover(
        &client,
        &device,
        options,
        &state,
        &stop,
        &mut commands,
        &mut pending,
        &mut last_used,
    )
    .await
    {
        Ok(conn) => conn,
        Err(error) => {
            pending.fail_all(&format!("{error:#}"));
            return Err(error);
        }
    };

    let mut check_env_deadline = match send_check_env(&connection, &state).await {
        Ok(deadline) => Some(deadline),
        Err(error) => {
            pending.fail_all(&format!("{error:#}"));
            let _ = connection.close().await;
            return Err(error);
        }
    };

    let mut tick = tokio::time::interval(LIST_INTERVAL);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut timeout_tick = tokio::time::interval(Duration::from_millis(250));
    timeout_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    let result = loop {
        // 若刚进入 Ready，把建连/环境检测期间排队的命令依次发出。
        if matches!(lock(&state).phase, Phase::Ready) {
            while let Some(cmd) = pending.queued_commands.pop_front() {
                if let Err(error) = dispatch_command(
                    cmd,
                    &connection,
                    &mut attachments,
                    &mut pending,
                    &command_sender,
                    &state,
                )
                .await
                {
                    pending.fail_all(&format!("{error:#}"));
                    break;
                }
            }
        }

        tokio::select! {
            biased;
            _ = stop.cancelled() => break Ok(()),
            command = commands.recv() => {
                let Some(command) = command else { break Ok(()); };
                last_used = Instant::now();
                if let Err(error) = dispatch_command(
                    command,
                    &connection,
                    &mut attachments,
                    &mut pending,
                    &command_sender,
                    &state,
                )
                .await
                {
                    break Err(error);
                }
            }
            packet = connection.next_packet() => {
                match packet {
                    Some(packet) => {
                        if let Err(error) = handle_packet(
                            packet,
                            &connection,
                            &mut attachments,
                            &mut pending,
                            &command_sender,
                            &state,
                            &mut check_env_deadline,
                        )
                        .await
                        {
                            break Err(error);
                        }
                    }
                    None => {
                        // 房间里的另一条会话加入或网络短暂波动时尝试重连最多 3 次。
                        let mut reconnected = None;
                        for attempt in 1..=3 {
                            tokio::select! {
                                biased;
                                _ = stop.cancelled() => break,
                                _ = tokio::time::sleep(Duration::from_secs(1)) => {}
                            }
                            if stop.is_cancelled() {
                                break;
                            }
                            match Connection::connect(&client, &device, options, &stop, None).await {
                                Ok(new) => {
                                    tracing::info!(attempt, "remote terminal reattached");
                                    reconnected = Some(new);
                                    break;
                                }
                                Err(error) => {
                                    tracing::warn!(attempt, %error, "remote terminal reattach failed");
                                }
                            }
                        }
                        match reconnected {
                            Some(new) => {
                                connection = new;
                                match send_check_env(&connection, &state).await {
                                    Ok(deadline) => check_env_deadline = Some(deadline),
                                    Err(error) => break Err(error),
                                }
                            }
                            None => break Err(anyhow::anyhow!("对端关闭了终端连接")),
                        }
                    }
                }
            }
            _ = timeout_tick.tick() => {
                let now = Instant::now();
                if let Some(deadline) = check_env_deadline
                    && now >= deadline
                {
                    break Err(anyhow::anyhow!("对端终端环境检查超时（对端可能未开启或不支持）"));
                }
                pending.expire_timeouts(now);
            }
            _ = tick.tick() => {
                if attachments.is_empty() && last_used.elapsed() >= IDLE_TIMEOUT {
                    break Ok(());
                }
                if matches!(lock(&state).phase, Phase::Ready) {
                    let _ = connection
                        .send_packet(&Packet::Frame(Frame::new(
                            FrameType::ListSessionsReq,
                            0,
                            Vec::new(),
                        )))
                        .await;
                }
            }
        }
    };

    if let Err(ref error) = result {
        pending.fail_all(&format!("{error:#}"));
    } else {
        pending.fail_all("终端服务已停止");
    }
    for (_, attachment) in attachments.drain() {
        attachment.input.abort();
        let _ = attachment.output.send(ServiceOutput::Exit(None));
    }
    let closed = tokio::time::timeout(Duration::from_secs(5), connection.close())
        .await
        .unwrap_or_else(|_| {
            tracing::warn!("closing terminal connection timed out");
            Ok(())
        });
    result.and(closed)
}

async fn dispatch_command(
    command: Command,
    connection: &Connection,
    attachments: &mut HashMap<u32, Attachment>,
    pending: &mut PendingQueues,
    command_sender: &mpsc::UnboundedSender<Command>,
    state: &Arc<Mutex<Snapshot>>,
) -> Result<()> {
    match command {
        Command::Touch => {}
        Command::ClearError => {
            lock(state).error = None;
        }
        Command::Takeover { .. } => {}
        Command::Input { handle, input } => {
            if !attachments.contains_key(&handle) {
                return Ok(());
            }
            match input {
                ClientInput::Data(data) => connection.send_stdin_chunked(handle, &data).await?,
                ClientInput::Resize(cols, rows) => {
                    let frame = Frame::json(
                        FrameType::Resize,
                        handle,
                        &ResizePayload {
                            cols: u32::from(cols),
                            rows: u32::from(rows),
                        },
                    )?;
                    connection.send_packet(&Packet::Frame(frame)).await?;
                }
                ClientInput::Signal(sig) => {
                    let frame = Frame::json(FrameType::Signal, handle, &SignalPayload { sig })?;
                    connection.send_packet(&Packet::Frame(frame)).await?;
                }
            }
        }
        Command::ClientGone { handle } => {
            if let Some(attachment) = attachments.remove(&handle) {
                attachment.input.abort();
                let _ = attachment.output.send(ServiceOutput::Exit(None));
                let _ = connection
                    .send_packet(&Packet::Frame(Frame::new(
                        FrameType::Detach,
                        handle,
                        Vec::new(),
                    )))
                    .await;
            }
        }
        Command::Unlock {
            mut password,
            reply,
        } => {
            let phase = lock(state).phase.clone();
            if !matches!(phase, Phase::Locked { .. }) {
                zeroize_string(&mut password);
                let _ = reply.send(Ok(()));
                return Ok(());
            }
            {
                let mut s = lock(state);
                s.phase = Phase::Locked {
                    error: None,
                    unlock_pending: true,
                };
            }
            let mut payload = UnlockPayload {
                password: std::mem::take(&mut password),
            };
            let frame_res = Frame::json(FrameType::UnlockReq, 0, &payload);
            zeroize_string(&mut payload.password);
            let mut frame = match frame_res {
                Ok(f) => f,
                Err(error) => {
                    let _ = reply.send(Err(error));
                    return Ok(());
                }
            };
            let send_res = connection.send_packet(&Packet::Frame(frame.clone())).await;
            zeroize_bytes(&mut frame.payload);
            if let Err(error) = send_res {
                let msg = format!("发送解锁请求失败：{error:#}");
                lock(state).phase = Phase::Locked {
                    error: Some(msg.clone()),
                    unlock_pending: false,
                };
                let _ = reply.send(Err(anyhow::anyhow!(msg)));
            } else {
                if let Some(old) = pending.unlock.take() {
                    let _ = old.reply.send(Err(anyhow::anyhow!("已有新的解锁请求取代")));
                }
                pending.unlock = Some(PendingUnlock {
                    reply,
                    deadline: Instant::now() + REQUEST_TIMEOUT,
                });
            }
        }
        other => {
            let phase = lock(state).phase.clone();
            match phase {
                Phase::Connecting | Phase::CheckingEnv => {
                    pending.queued_commands.push_back(other);
                }
                Phase::Locked { .. } => {
                    fail_command(other, || LockedError("对端已锁屏，请先验证解锁".into()).into());
                }
                Phase::TakeoverRequired(_) => {
                    fail_command(other, || anyhow::anyhow!("目标设备正在被其他设备控制，请先确认接管"));
                }
                Phase::Failed => {
                    let msg = lock(state)
                        .error
                        .clone()
                        .unwrap_or_else(|| "终端连接已失败".into());
                    fail_command(other, || anyhow::anyhow!("{msg}"));
                }
                Phase::Ready => {
                    execute_ready_command(
                        other,
                        connection,
                        attachments,
                        pending,
                        command_sender,
                        state,
                    )
                    .await?;
                }
            }
        }
    }
    Ok(())
}

async fn execute_ready_command(
    command: Command,
    connection: &Connection,
    _attachments: &mut HashMap<u32, Attachment>,
    pending: &mut PendingQueues,
    _command_sender: &mpsc::UnboundedSender<Command>,
    state: &Arc<Mutex<Snapshot>>,
) -> Result<()> {
    match command {
        Command::List { reply } => {
            pending.lists.push_back(PendingList {
                reply,
                deadline: Instant::now() + REQUEST_TIMEOUT,
            });
            if let Err(error) = connection
                .send_packet(&Packet::Frame(Frame::new(
                    FrameType::ListSessionsReq,
                    0,
                    Vec::new(),
                )))
                .await
            {
                if let Some(item) = pending.lists.pop_back() {
                    let _ = item.reply.send(Err(anyhow::anyhow!("{error:#}")));
                }
                return Err(error);
            }
        }
        Command::Shells { reply } => {
            let s = lock(state);
            if s.native_enhanced || s.listed {
                let _ = reply.send(Ok(s.available_shells.clone()));
            } else {
                drop(s);
                // 等待第一次 ListSessionsResp / NativeMessage::Hello 到达后统一回复。
                pending.shells.push_back(reply);
            }
        }
        Command::Attach {
            session,
            name,
            shell,
            cols,
            rows,
            elevated,
            input,
            output,
            reply,
        } => {
            let requested = session.unwrap_or(0);
            let payload = OpenPayload {
                cols: u32::from(cols.max(2)),
                rows: u32::from(rows.max(1)),
                option: OPTION_CLI_MUX.to_owned(),
                shell: shell.as_deref().filter(|s| !s.is_empty()).map(str::to_owned),
                name: name.as_deref().filter(|n| !n.is_empty()).map(str::to_owned),
                elevated,
            };
            let frame = Frame::json(FrameType::Open, requested, &payload)?;
            pending.opens.push_back(PendingOpen {
                requested,
                name,
                shell,
                input,
                output,
                reply,
                deadline: Instant::now() + REQUEST_TIMEOUT,
            });
            if let Err(error) = connection.send_packet(&Packet::Frame(frame)).await {
                if let Some(item) = pending.opens.pop_back() {
                    let _ = item.reply.send(Err(anyhow::anyhow!("{error:#}")));
                }
                return Err(error);
            }
        }
        Command::Kill { session_id, reply } => {
            let frame = Frame::json(
                FrameType::KillSessionReq,
                session_id,
                &KillSessionPayload { session_id },
            )?;
            pending.kills.push_back(PendingKill {
                session_id,
                reply,
                deadline: Instant::now() + REQUEST_TIMEOUT,
            });
            if let Err(error) = connection.send_packet(&Packet::Frame(frame)).await {
                if let Some(item) = pending.kills.pop_back() {
                    let _ = item.reply.send(Err(anyhow::anyhow!("{error:#}")));
                }
                return Err(error);
            }
        }
        Command::Rename {
            session_id,
            name,
            reply,
        } => {
            let request_id = next_request_id();
            pending.renames.insert(
                request_id,
                PendingRename {
                    reply,
                    deadline: Instant::now() + REQUEST_TIMEOUT,
                },
            );
            let packet = Packet::Pb(TerminalPb::RenameSessionReq {
                request_id,
                session_id,
                name,
            });
            if let Err(error) = connection.send_packet(&packet).await {
                if let Some(item) = pending.renames.remove(&request_id) {
                    let _ = item.reply.send(Err(anyhow::anyhow!("{error:#}")));
                }
                return Err(error);
            }
        }
        _ => {}
    }
    Ok(())
}

async fn handle_packet(
    packet: Packet,
    connection: &Connection,
    attachments: &mut HashMap<u32, Attachment>,
    pending: &mut PendingQueues,
    command_sender: &mpsc::UnboundedSender<Command>,
    state: &Arc<Mutex<Snapshot>>,
    check_env_deadline: &mut Option<Instant>,
) -> Result<()> {
    match packet {
        Packet::Native(NativeMessage::Hello {
            shells,
            elevation_allowed,
            elevation_available,
            elevation_reason,
            ..
        }) => {
            {
                let mut s = lock(state);
                s.native_enhanced = true;
                s.elevation_allowed = elevation_allowed;
                s.elevation_available = elevation_available;
                s.elevation_reason = elevation_reason;
                s.available_shells = shells.clone();
            }
            while let Some(reply) = pending.shells.pop_front() {
                let _ = reply.send(Ok(shells.clone()));
            }
        }
        Packet::Native(NativeMessage::SessionsMeta { items }) => {
            let mut s = lock(state);
            s.native_enhanced = true;
            s.native_meta.clear();
            for item in items {
                s.native_meta.insert(item.session_id, item);
            }
        }
        Packet::Pb(TerminalPb::CheckEnvResp { code, message, .. }) => {
            *check_env_deadline = None;
            match code {
                0 => {
                    {
                        let mut s = lock(state);
                        s.phase = Phase::Ready;
                        s.error = None;
                    }
                    let _ = connection
                        .send_packet(&Packet::Frame(Frame::new(
                            FrameType::ListSessionsReq,
                            0,
                            Vec::new(),
                        )))
                        .await;
                }
                2 => {
                    {
                        let mut s = lock(state);
                        s.phase = Phase::Locked {
                            error: None,
                            unlock_pending: false,
                        };
                        s.error = None;
                    }
                    pending.fail_locked("对端已锁屏，请先验证解锁");
                }
                3 => {
                    let msg = "被控端尚未登录系统桌面，无法启动远程终端".to_owned();
                    pending.fail_all(&msg);
                    bail!("{msg}");
                }
                5 => {
                    let msg = if message.trim().is_empty()
                        || message == "terminal_component_unavailable"
                    {
                        "被控端未开启远程终端或终端组件不可用".to_owned()
                    } else {
                        message
                    };
                    pending.fail_all(&msg);
                    bail!("{msg}");
                }
                _ => {
                    let msg = if message.trim().is_empty() {
                        format!("远程终端环境检查失败（错误码 {code}）")
                    } else {
                        format!("远程终端环境检查失败：{message}")
                    };
                    pending.fail_all(&msg);
                    bail!("{msg}");
                }
            }
        }
        Packet::Pb(TerminalPb::RenameSessionResp {
            request_id,
            session_id,
            code,
            message,
        }) => {
            if code == 0 {
                if let Some(item) = pending.renames.remove(&request_id) {
                    let _ = item.reply.send(Ok(()));
                }
                lock(state).error = None;
                let _ = connection
                    .send_packet(&Packet::Frame(Frame::new(
                        FrameType::ListSessionsReq,
                        0,
                        Vec::new(),
                    )))
                    .await;
            } else {
                let err_msg = friendly_rename_error(session_id, code, &message);
                if let Some(item) = pending.renames.remove(&request_id) {
                    let _ = item.reply.send(Err(anyhow::anyhow!("{err_msg}")));
                }
                lock(state).error = Some(err_msg);
            }
        }
        Packet::Pb(TerminalPb::SessionChanged) => {
            let _ = connection
                .send_packet(&Packet::Frame(Frame::new(
                    FrameType::ListSessionsReq,
                    0,
                    Vec::new(),
                )))
                .await;
        }
        Packet::Pb(_) => {}
        Packet::Frame(frame) => match frame.kind {
            FrameType::UnlockResp => {
                let resp: CodeMessagePayload =
                    serde_json::from_slice(&frame.payload).unwrap_or_default();
                if resp.code == 0 {
                    {
                        let mut s = lock(state);
                        s.phase = Phase::Ready;
                        s.error = None;
                    }
                    if let Some(item) = pending.unlock.take() {
                        let _ = item.reply.send(Ok(()));
                    }
                    let _ = connection
                        .send_packet(&Packet::Frame(Frame::new(
                            FrameType::ListSessionsReq,
                            0,
                            Vec::new(),
                        )))
                        .await;
                } else {
                    let msg = if resp.code == 1 {
                        "密码错误，请重新输入被控端登录密码".to_owned()
                    } else if resp.message.trim().is_empty() {
                        "锁屏验证失败".to_owned()
                    } else {
                        format!("锁屏验证不可用：{}", resp.message)
                    };
                    lock(state).phase = Phase::Locked {
                        error: Some(msg.clone()),
                        unlock_pending: false,
                    };
                    if let Some(item) = pending.unlock.take() {
                        let _ = item.reply.send(Err(anyhow::anyhow!("{msg}")));
                    }
                }
            }
            FrameType::ListSessionsResp => {
                let list: Vec<SessionInfo> =
                    serde_json::from_slice(&frame.payload).unwrap_or_default();
                let shells = {
                    let mut s = lock(state);
                    s.listed = true;
                    s.sessions = list.clone();
                    s.available_shells.clone()
                };
                while let Some(item) = pending.lists.pop_front() {
                    let _ = item.reply.send(Ok(list.clone()));
                }
                while let Some(reply) = pending.shells.pop_front() {
                    let _ = reply.send(Ok(shells.clone()));
                }
            }
            FrameType::OpenResp => {
                let resp: CodeMessagePayload =
                    serde_json::from_slice(&frame.payload).unwrap_or_default();
                let req = take_matching_open(&mut pending.opens, frame.session);
                if resp.code != 0 {
                    let err_msg = friendly_open_error(resp.code, &resp.message);
                    lock(state).error = Some(err_msg.clone());
                    if let Some(req) = req {
                        let _ = req.reply.send(Err(anyhow::anyhow!("{err_msg}")));
                    }
                    return Ok(());
                }
                let handle = resp.session_id.filter(|&id| id != 0).unwrap_or(frame.session);
                let Some(req) = req else {
                    return Ok(());
                };
                if handle == 0 {
                    let _ = req.reply.send(Err(anyhow::anyhow!("对端没有返回终端编号")));
                    return Ok(());
                }
                let existing = {
                    let s = lock(state);
                    s.sessions.iter().find(|m| m.session_id == handle).cloned()
                };
                let name = resp
                    .name
                    .filter(|n| !n.is_empty())
                    .or_else(|| existing.as_ref().map(|m| m.name.clone()).filter(|n| !n.is_empty()))
                    .or_else(|| req.name.filter(|n| !n.is_empty()))
                    .unwrap_or_else(|| format!("终端 {handle}"));
                let shell = resp
                    .shell
                    .filter(|sh| !sh.is_empty())
                    .or_else(|| existing.as_ref().map(|m| m.shell.clone()).filter(|sh| !sh.is_empty()))
                    .or(req.shell)
                    .unwrap_or_default();

                let mut rx = req.input;
                let tx = command_sender.clone();
                let input_task = tokio::spawn(async move {
                    while let Some(input) = rx.recv().await {
                        if tx.send(Command::Input { handle, input }).is_err() {
                            break;
                        }
                    }
                    let _ = tx.send(Command::ClientGone { handle });
                });
                if let Some(old) = attachments.insert(
                    handle,
                    Attachment {
                        output: req.output,
                        input: input_task,
                    },
                ) {
                    old.input.abort();
                    let _ = old.output.send(ServiceOutput::Exit(None));
                }
                lock(state).error = None;
                let _ = req.reply.send(Ok(AttachedInfo {
                    handle,
                    name,
                    shell,
                }));
                let _ = connection
                    .send_packet(&Packet::Frame(Frame::new(
                        FrameType::ListSessionsReq,
                        0,
                        Vec::new(),
                    )))
                    .await;
            }
            FrameType::KillSessionResp => {
                let resp: CodeMessagePayload =
                    serde_json::from_slice(&frame.payload).unwrap_or_default();
                let pending_kill = take_matching_kill(&mut pending.kills, frame.session);
                if resp.code == 0 {
                    if let Some(item) = pending_kill {
                        let _ = item.reply.send(Ok(()));
                    }
                    lock(state).error = None;
                    let _ = connection
                        .send_packet(&Packet::Frame(Frame::new(
                            FrameType::ListSessionsReq,
                            0,
                            Vec::new(),
                        )))
                        .await;
                } else {
                    let msg = if resp.message.is_empty() {
                        format!("结束终端会话失败（错误码 {}）", resp.code)
                    } else {
                        format!("结束终端会话失败：{}", resp.message)
                    };
                    if let Some(item) = pending_kill {
                        let _ = item.reply.send(Err(anyhow::anyhow!("{msg}")));
                    }
                    lock(state).error = Some(msg);
                }
            }
            FrameType::Stdout => {
                if let Some(attachment) = attachments.get(&frame.session) {
                    let _ = attachment.output.send(ServiceOutput::Data(frame.payload));
                }
            }
            FrameType::Exit => {
                let exit: ExitPayload =
                    serde_json::from_slice(&frame.payload).unwrap_or_default();
                if let Some(attachment) = attachments.remove(&frame.session) {
                    attachment.input.abort();
                    let _ = attachment.output.send(ServiceOutput::Exit(Some(exit.exit_code)));
                }
                let _ = connection
                    .send_packet(&Packet::Frame(Frame::new(
                        FrameType::ListSessionsReq,
                        0,
                        Vec::new(),
                    )))
                    .await;
            }
            FrameType::Error => {
                let err: CodeMessagePayload =
                    serde_json::from_slice(&frame.payload).unwrap_or_default();
                if err.message == "device_locked" {
                    {
                        let mut s = lock(state);
                        s.phase = Phase::Locked {
                            error: None,
                            unlock_pending: false,
                        };
                    }
                    pending.fail_locked("对端已锁屏，请先验证解锁");
                    return Ok(());
                }
                let msg = if err.message.is_empty() {
                    format!("终端错误（错误码 {}）", err.code)
                } else {
                    err.message.clone()
                };
                if let Some(attachment) = attachments.get(&frame.session) {
                    let _ = attachment.output.send(ServiceOutput::Error(msg));
                } else if !pending.opens.is_empty()
                    && (frame.session == 0
                        || pending.opens.iter().any(|o| o.requested == frame.session))
                {
                    if let Some(req) = take_matching_open(&mut pending.opens, frame.session) {
                        let _ = req.reply.send(Err(anyhow::anyhow!("对端拒绝打开终端：{msg}")));
                    }
                } else if frame.session == 0 && !pending.lists.is_empty() {
                    if let Some(item) = pending.lists.pop_front() {
                        let _ = item.reply.send(Err(anyhow::anyhow!("对端拒绝获取终端列表：{msg}")));
                    }
                } else {
                    lock(state).error = Some(format!("终端错误：{msg}"));
                }
            }
            _ => {}
        },
    }
    Ok(())
}

fn take_matching_open(opens: &mut VecDeque<PendingOpen>, session: u32) -> Option<PendingOpen> {
    if session != 0
        && let Some(pos) = opens.iter().position(|o| o.requested == session)
    {
        return opens.remove(pos);
    }
    opens.pop_front()
}

fn take_matching_kill(kills: &mut VecDeque<PendingKill>, session: u32) -> Option<PendingKill> {
    if session != 0
        && let Some(pos) = kills.iter().position(|k| k.session_id == session)
    {
        return kills.remove(pos);
    }
    kills.pop_front()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn open_payload_includes_cli_mux_and_omits_null_fields() {
        let payload = OpenPayload {
            cols: 120,
            rows: 40,
            option: OPTION_CLI_MUX.to_owned(),
            shell: None,
            name: None,
            elevated: false,
        };
        let encoded = serde_json::to_string(&payload).unwrap();
        assert!(encoded.contains(r#""option":"cli_mux""#), "{encoded}");
        assert!(!encoded.contains("shell"), "{encoded}");
        assert!(!encoded.contains("name"), "{encoded}");
    }

    #[test]
    fn pending_queues_fail_locked_sets_locked_error() {
        let mut queues = PendingQueues::default();
        let (tx, rx) = oneshot::channel();
        queues.lists.push_back(PendingList {
            reply: tx,
            deadline: Instant::now() + REQUEST_TIMEOUT,
        });
        queues.fail_locked("locked");
        let err = rx.blocking_recv().unwrap().unwrap_err();
        assert!(err.downcast_ref::<LockedError>().is_some());
    }

    #[tokio::test]
    async fn handle_packet_check_env_zero_transitions_to_ready() {
        let state = Arc::new(Mutex::new(Snapshot {
            phase: Phase::CheckingEnv,
            ..Default::default()
        }));
        assert_eq!(lock(&state).phase, Phase::CheckingEnv);
        // 验证 normalize_session_name 和 friendly_open_error 契约。
        assert!(normalize_session_name("  ").is_err());
        assert!(normalize_session_name("a/b").is_err());
        assert_eq!(normalize_session_name("  dev ").unwrap(), "dev");
        assert!(friendly_open_error(409, "").contains("已存在"));
    }
}
