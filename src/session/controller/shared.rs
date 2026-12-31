//! One network owner per device; viewing and TCP mapping hold separate leases.
use super::*;
use crate::account::edition::Edition;
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock, Weak};
use tokio::sync::watch;

#[derive(Clone)]
struct End {
    message: String,
    signal: Option<SignalFailure>,
}

#[derive(Default)]
struct LeaseState {
    leases: usize,
    closing: bool,
    pool_key: Option<String>,
    assist_pool_key: Option<String>,
}

impl LeaseState {
    fn try_acquire(&mut self) -> bool {
        if self.closing {
            return false;
        }
        self.leases += 1;
        true
    }

    fn release(&mut self) -> bool {
        self.leases = self.leases.saturating_sub(1);
        if self.leases == 0 {
            self.closing = true;
            true
        } else {
            false
        }
    }

    fn has_others(&self) -> bool {
        self.leases > 1
    }

    fn mark_closing(&mut self) {
        self.closing = true;
    }

    fn is_closing(&self) -> bool {
        self.closing
    }
}

pub(super) struct Session {
    edition: Edition,
    account: String,
    pub peer: Arc<NativePeer>,
    forwarder: Mutex<Option<RtpForwarder>>,
    ended: watch::Receiver<Option<Option<End>>>,
    /// 自己那一路摘掉就算结束，不必等整条 socket 收尾（房间里可能还开着
    /// 别的会话，socket 会继续跑）。
    ended_sender: Mutex<Option<watch::Sender<Option<Option<End>>>>>,
    viewing: AtomicBool,
    lease_state: Mutex<LeaseState>,
    owner: Mutex<Option<CancellationToken>>,
    /// 本路会话所属房间与自己的 `ice_id`；关闭时按 `ice_id` 精准摘除自己。
    room: Arc<Room>,
    ice_id: Mutex<Option<String>>,
    power_epoch: u64,
}
fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}
fn pool() -> &'static Mutex<HashMap<String, Weak<Session>>> {
    static POOL: OnceLock<Mutex<HashMap<String, Weak<Session>>>> = OnceLock::new();
    POOL.get_or_init(Mutex::default)
}
pub(super) fn key(edition: Edition, controller: &str, target: &str) -> String {
    format!("{}:{controller}:{target}", edition.code())
}
struct AssistEntry {
    session: Weak<Session>,
    alias: String,
    platform: i32,
    version: String,
}
fn assist_pool() -> &'static Mutex<HashMap<String, AssistEntry>> {
    static ASSIST_POOL: OnceLock<Mutex<HashMap<String, AssistEntry>>> = OnceLock::new();
    ASSIST_POOL.get_or_init(Mutex::default)
}
pub(super) fn register_assist(
    key: String,
    session: &Arc<Session>,
    owner: CancellationToken,
    alias: String,
    platform: i32,
    version: String,
) {
    *lock(&session.owner) = Some(owner);
    let mut pool = lock(assist_pool());
    lock(&session.lease_state).assist_pool_key = Some(key.clone());
    pool.retain(|_, e| e.session.strong_count() > 0);
    pool.insert(
        key,
        AssistEntry {
            session: Arc::downgrade(session),
            alias,
            platform,
            version,
        },
    );
}
pub(super) fn get_assist(key: &str) -> Option<(Arc<Session>, String, i32, String)> {
    let mut pool = lock(assist_pool());
    pool.retain(|_, e| e.session.strong_count() > 0);
    let entry = pool.get(key)?;
    let session = entry.session.upgrade().filter(|s| {
        s.ended.borrow().is_none()
            && !lock(&s.lease_state).is_closing()
            && crate::platform::suspend::valid(s.power_epoch)
            && lock(&s.owner)
                .as_ref()
                .is_none_or(|owner| !owner.is_cancelled())
    })?;
    Some((
        session,
        entry.alias.clone(),
        entry.platform,
        entry.version.clone(),
    ))
}
pub(super) fn get(key: &str) -> Option<Arc<Session>> {
    let mut pool = lock(pool());
    pool.retain(|_, s| s.strong_count() > 0);
    pool.get(key).and_then(Weak::upgrade).filter(|s| {
        s.ended.borrow().is_none()
            && !lock(&s.lease_state).is_closing()
            && crate::platform::suspend::valid(s.power_epoch)
            && lock(&s.owner)
                .as_ref()
                .is_none_or(|owner| !owner.is_cancelled())
    })
}
pub(super) fn register(key: String, session: &Arc<Session>, owner: CancellationToken) {
    *lock(&session.owner) = Some(owner);
    let mut pool = lock(pool());
    lock(&session.lease_state).pool_key = Some(key.clone());
    pool.insert(key, Arc::downgrade(session));
}
pub(super) fn connection_gate(key: &str) -> Arc<tokio::sync::Mutex<()>> {
    static GATES: OnceLock<Mutex<HashMap<String, Weak<tokio::sync::Mutex<()>>>>> = OnceLock::new();
    let mut gates = lock(GATES.get_or_init(Mutex::default));
    gates.retain(|_, gate| gate.strong_count() > 0);
    if let Some(gate) = gates.get(key).and_then(Weak::upgrade) {
        return gate;
    }
    let gate = Arc::new(tokio::sync::Mutex::new(()));
    gates.insert(key.into(), Arc::downgrade(&gate));
    gate
}
pub(super) async fn acquire_connection(
    key: &str,
    cancel: &CancellationToken,
) -> Result<tokio::sync::OwnedMutexGuard<()>> {
    cancellable(cancel, async {
        Ok(connection_gate(key).lock_owned().await)
    })
    .await
}
/// 本机在这台设备上的房间。房间按设备分配，一个房间只有一条信令 socket：
/// 观看与终端是这条 socket 上对等的多路会话。
pub(super) struct Room {
    edition: Edition,
    key: String,
    pub requests: tokio::sync::mpsc::UnboundedSender<crate::transport::signal::RoomRequest>,
    pub done: CancellationToken,
}
impl Drop for Room {
    fn drop(&mut self) {
        let mut rooms = lock(rooms());
        if rooms
            .get(&self.key)
            .is_some_and(|room| room.strong_count() == 0)
        {
            rooms.remove(&self.key);
        }
    }
}
fn rooms() -> &'static Mutex<HashMap<String, Weak<Room>>> {
    static ROOMS: OnceLock<Mutex<HashMap<String, Weak<Room>>>> = OnceLock::new();
    ROOMS.get_or_init(Mutex::default)
}
pub(super) fn room(key: &str) -> Option<Arc<Room>> {
    let mut rooms = lock(rooms());
    rooms.retain(|_, room| {
        room.upgrade()
            .is_some_and(|active| !active.requests.is_closed() && !active.done.is_cancelled())
    });
    rooms.get(key).and_then(Weak::upgrade)
}
pub(super) fn publish_room(
    edition: Edition,
    key: &str,
    requests: tokio::sync::mpsc::UnboundedSender<crate::transport::signal::RoomRequest>,
    done: CancellationToken,
) -> Arc<Room> {
    let room = Arc::new(Room {
        edition,
        key: key.to_owned(),
        requests,
        done: done.clone(),
    });
    lock(rooms()).insert(key.to_owned(), Arc::downgrade(&room));
    let mut active_rooms = lock(active_rooms());
    active_rooms.retain(|(_, token)| !token.is_cancelled());
    active_rooms.push((edition, done));
    room
}
fn active_rooms() -> &'static Mutex<Vec<(Edition, CancellationToken)>> {
    static ACTIVE_ROOMS: OnceLock<Mutex<Vec<(Edition, CancellationToken)>>> = OnceLock::new();
    ACTIVE_ROOMS.get_or_init(Mutex::default)
}
fn jobs() -> &'static Mutex<Vec<(Edition, Weak<Session>, CancellationToken)>> {
    static JOBS: OnceLock<Mutex<Vec<(Edition, Weak<Session>, CancellationToken)>>> =
        OnceLock::new();
    JOBS.get_or_init(Mutex::default)
}
pub(super) async fn shutdown_all() {
    let jobs = std::mem::take(&mut *lock(jobs()));
    for (_, session, _) in &jobs {
        if let Some(session) = session.upgrade() {
            session.request_close();
        }
    }
    for (_, _, done) in jobs {
        done.cancelled().await;
    }
    let rooms = std::mem::take(&mut *lock(active_rooms()));
    for (_, done) in rooms {
        done.cancelled().await;
    }
}
pub(super) async fn shutdown_edition(edition: Edition) {
    let matching = {
        let mut all = lock(jobs());
        let mut extracted = Vec::new();
        let mut remaining = Vec::with_capacity(all.len());
        for entry in all.drain(..) {
            if entry.0 == edition {
                extracted.push(entry);
            } else {
                remaining.push(entry);
            }
        }
        *all = remaining;
        extracted
    };
    for (_, session, _) in &matching {
        if let Some(session) = session.upgrade() {
            session.request_close();
        }
    }
    for (_, _, done) in matching {
        done.cancelled().await;
    }
    let rooms_to_wait = {
        let mut all = lock(active_rooms());
        let mut extracted = Vec::new();
        let mut remaining = Vec::with_capacity(all.len());
        for entry in all.drain(..) {
            if entry.0 == edition {
                extracted.push(entry.1);
            } else {
                remaining.push(entry);
            }
        }
        *all = remaining;
        extracted
    };
    for done in rooms_to_wait {
        done.cancelled().await;
    }
}
impl Session {
    pub(super) fn activity(&self) -> super::LocalConnectionActivity {
        super::LocalConnectionActivity {
            viewing: self.viewing.load(Ordering::Acquire),
            controlling: self.peer.stream_control_handle().mouse().mode()
                != crate::features::remote_input::MouseMode::View,
        }
    }
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        edition: Edition,
        account: String,
        peer: Arc<NativePeer>,
        forwarder: RtpForwarder,
        room: Arc<Room>,
        ice_id: String,
        slot_ended: oneshot::Receiver<Result<()>>,
        power_epoch: u64,
    ) -> Arc<Self> {
        let (tx, ended) = watch::channel(None);
        let ended_sender = Mutex::new(Some(tx.clone()));
        let done = CancellationToken::new();
        let finish = done.clone();
        tokio::spawn(async move {
            let _finish = finish.drop_guard();
            let result = match slot_ended.await {
                Ok(result) => result,
                Err(_) => Ok(()),
            };
            tx.send_replace(Some(result.err().map(|e| End {
                signal: e.downcast_ref::<SignalFailure>().cloned(),
                message: format!("{e:#}"),
            })));
        });
        let session = Arc::new(Self {
            edition,
            account,
            peer,
            forwarder: Mutex::new(Some(forwarder)),
            ended,
            ended_sender,
            viewing: AtomicBool::new(false),
            lease_state: Mutex::new(LeaseState::default()),
            owner: Mutex::new(None),
            room,
            ice_id: Mutex::new(Some(ice_id)),
            power_epoch,
        });
        {
            let mut jobs = lock(jobs());
            jobs.retain(|(_, _, done)| !done.is_cancelled());
            jobs.push((edition, Arc::downgrade(&session), done));
        }
        session
    }
    pub(super) fn has_other_leases(&self) -> bool {
        lock(&self.lease_state).has_others()
    }
    pub fn try_lease(self: &Arc<Self>, viewing: bool) -> Result<Option<ForwarderLease>> {
        anyhow::ensure!(
            crate::platform::suspend::valid(self.power_epoch),
            "设备会话已因系统休眠结束"
        );
        // 统一按 lease_state -> forwarder 的顺序加锁，避免与 release 形成死锁。
        let mut state = lock(&self.lease_state);
        if state.is_closing() {
            return Ok(None);
        }
        let forwarder = if viewing {
            anyhow::ensure!(
                self.viewing
                    .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok(),
                "该设备的观看窗口已打开"
            );
            lock(&self.forwarder).take()
        } else {
            None
        };
        assert!(state.try_acquire(), "checked non-closing lease state");
        drop(state);
        Ok(Some(ForwarderLease {
            session: Arc::clone(self),
            forwarder,
            viewing,
            released: false,
        }))
    }
    pub fn lease(self: &Arc<Self>, viewing: bool) -> Result<ForwarderLease> {
        self.try_lease(viewing)?.context("设备会话正在关闭")
    }
    pub async fn ended(&self) -> Result<()> {
        self.end_waiter().await
    }
    pub fn end_waiter(
        &self,
    ) -> impl std::future::Future<Output = Result<()>> + Send + 'static + use<> {
        let mut rx = self.ended.clone();
        async move {
            loop {
                if let Some(end) = rx.borrow_and_update().clone() {
                    return match end {
                        None => Ok(()),
                        Some(e) => Err(e
                            .signal
                            .map(anyhow::Error::new)
                            .unwrap_or_else(|| anyhow!(e.message))),
                    };
                }
                if rx.changed().await.is_err() {
                    bail!("设备连接已结束");
                }
            }
        }
    }
    pub fn request_close(&self) {
        tracing::debug!("shared session close requested");
        lock(&self.lease_state).mark_closing();
        let detached = if let Some(ice_id) = lock(&self.ice_id).take() {
            self.room
                .requests
                .send(crate::transport::signal::RoomRequest::Detach { ice_id })
                .is_ok()
        } else {
            // 已经发过 Detach 时仅在房间已退出时兜底唤醒，避免短接正在进行的退房。
            !(self.room.done.is_cancelled() || self.room.requests.is_closed())
        };
        if !detached {
            // 房间任务已提前结束时唤醒等待者，避免卡住关闭。
            if let Some(tx) = lock(&self.ended_sender).take() {
                tx.send_replace(Some(None));
            }
        }
    }
    /// 非 viewing 租约（例如纯应用窗口模式）不独占 `RtpForwarder`，由共享会话代为启动音频接收。
    pub(super) fn start_audio(&self) {
        if let Some(forwarder) = lock(&self.forwarder).as_ref() {
            forwarder.start_audio();
        }
    }
}

pub(super) fn viewing_count(account: &str) -> usize {
    lock(jobs())
        .iter()
        .filter_map(|(_, s, _)| s.upgrade())
        .filter(|s| {
            s.account == account
                && s.viewing.load(Ordering::Acquire)
                && s.ended.borrow().is_none()
                && !lock(&s.lease_state).is_closing()
        })
        .count()
}
impl Drop for Session {
    fn drop(&mut self) {
        self.request_close();
    }
}
pub(super) struct ForwarderLease {
    pub session: Arc<Session>,
    forwarder: Option<RtpForwarder>,
    pub viewing: bool,
    released: bool,
}
impl ForwarderLease {
    pub(super) fn start_audio(&self) {
        if let Some(forwarder) = self.forwarder.as_ref() {
            forwarder.start_audio();
        } else {
            self.session.start_audio();
        }
    }
    /// Atomically releases this lease ONLY if it is the sole remaining lease on
    /// the session, initiating teardown and removing the entry from the pool.
    /// Returns false without releasing `viewing` or decrementing `leases` when
    /// another business lease is still active (allowing the caller to send
    /// `quit_capture().await` before giving up the viewing slot).
    pub fn release_if_last(&mut self) -> bool {
        if self.released {
            return false;
        }
        let mut pool = lock(pool());
        let mut state = lock(&self.session.lease_state);
        if state.has_others() {
            return false;
        }
        self.released = true;
        state.release();
        if let Some(key) = state.pool_key.take()
            && pool
                .get(&key)
                .is_some_and(|weak| Weak::ptr_eq(weak, &Arc::downgrade(&self.session)))
        {
            pool.remove(&key);
        }
        let assist_key = state.assist_pool_key.take();
        drop(state);
        drop(pool);
        if let Some(key) = assist_key {
            let mut apool = lock(assist_pool());
            if apool
                .get(&key)
                .is_some_and(|entry| Weak::ptr_eq(&entry.session, &Arc::downgrade(&self.session)))
            {
                apool.remove(&key);
            }
        }
        if self.viewing {
            *lock(&self.session.forwarder) = self.forwarder.take();
            self.session.viewing.store(false, Ordering::Release);
        }
        self.session.request_close();
        true
    }
    /// Atomically releases this lease and, if it was the last lease, marks the
    /// session closing, removes it from the shared pool, and triggers teardown.
    /// Returns true iff this call initiated teardown and should await `ended()`.
    pub fn release(&mut self) -> bool {
        if self.released {
            return false;
        }
        self.released = true;
        if self.viewing {
            *lock(&self.session.forwarder) = self.forwarder.take();
            self.session.viewing.store(false, Ordering::Release);
        }
        let mut pool = lock(pool());
        let mut state = lock(&self.session.lease_state);
        if !state.release() {
            return false;
        }
        if let Some(key) = state.pool_key.take()
            && pool
                .get(&key)
                .is_some_and(|weak| Weak::ptr_eq(weak, &Arc::downgrade(&self.session)))
        {
            pool.remove(&key);
        }
        let assist_key = state.assist_pool_key.take();
        drop(state);
        drop(pool);
        if let Some(key) = assist_key {
            let mut apool = lock(assist_pool());
            if apool
                .get(&key)
                .is_some_and(|entry| Weak::ptr_eq(&entry.session, &Arc::downgrade(&self.session)))
            {
                apool.remove(&key);
            }
        }
        self.session.request_close();
        true
    }
    /// Forcefully terminates the underlying shared session regardless of any
    /// remaining viewer or auxiliary leases, removing it from both shared pools.
    pub fn force_close(&mut self) -> bool {
        if !self.released {
            self.released = true;
            if self.viewing {
                *lock(&self.session.forwarder) = self.forwarder.take();
                self.session.viewing.store(false, Ordering::Release);
            }
        }
        let mut pool = lock(pool());
        let mut state = lock(&self.session.lease_state);
        state.leases = state.leases.saturating_sub(1);
        state.closing = true;
        if let Some(key) = state.pool_key.take()
            && pool
                .get(&key)
                .is_some_and(|weak| Weak::ptr_eq(weak, &Arc::downgrade(&self.session)))
        {
            pool.remove(&key);
        }
        let assist_key = state.assist_pool_key.take();
        drop(state);
        drop(pool);
        if let Some(key) = assist_key {
            let mut apool = lock(assist_pool());
            if apool
                .get(&key)
                .is_some_and(|entry| Weak::ptr_eq(&entry.session, &Arc::downgrade(&self.session)))
            {
                apool.remove(&key);
            }
        }
        self.session.request_close();
        true
    }
}
impl std::ops::Deref for ForwarderLease {
    type Target = RtpForwarder;
    fn deref(&self) -> &Self::Target {
        self.forwarder
            .as_ref()
            .expect("viewing lease owns media receiver")
    }
}
impl std::ops::DerefMut for ForwarderLease {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.forwarder
            .as_mut()
            .expect("viewing lease owns media receiver")
    }
}
impl Drop for ForwarderLease {
    fn drop(&mut self) {
        if self.release() {
            self.session.request_close();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::LeaseState;

    #[test]
    fn lease_state_tracks_single_and_multiple_leases() {
        let mut state = LeaseState::default();
        assert!(!state.has_others());
        assert!(!state.is_closing());

        assert!(state.try_acquire());
        assert!(!state.has_others());

        assert!(state.try_acquire());
        assert!(state.has_others());

        // 释放第一个租约时还有剩余租约，不进入 closing。
        assert!(!state.release());
        assert!(!state.has_others());
        assert!(!state.is_closing());

        // 最后一个租约释放后进入 closing，并拒绝新的租约。
        assert!(state.release());
        assert!(state.is_closing());
        assert!(!state.try_acquire());
    }

    #[test]
    fn lease_state_mark_closing_and_saturating_release() {
        let mut state = LeaseState::default();
        assert!(state.release());
        assert!(state.is_closing());

        let mut marked = LeaseState::default();
        assert!(marked.try_acquire());
        marked.mark_closing();
        assert!(marked.is_closing());
        assert!(!marked.try_acquire());
    }
}
