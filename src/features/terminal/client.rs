//! 主控端到对端终端通道的连接与可靠分片传输适配。
//!
//! 既可接管独立 `kind = 8` 会话的 `BINARY_DATA_CHANNEL`，也可复用正在观看的
//! 主会话 `BINARY_DATA_CHANNEL`（与 `OUDIAG01` 远端诊断按前缀互斥共存）。

use super::protocol::{Frame, FrameType, Packet, SCTP_CHUNK_MAX, is_native_frame, is_terminal_frame};
use crate::account::api::DeviceInfo;
use crate::account::client::AuthenticatedClient;
use crate::media::ConnectionMediaOptions;
use crate::session::controller::ControllerConnection;
use anyhow::{Context, Result, bail, ensure};
use bytes::Bytes;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;
use tokio::sync::{Notify, mpsc};
use tokio_util::sync::CancellationToken;
use webrtc::data_channel::RTCDataChannel;
use webrtc::data_channel::data_channel_state::RTCDataChannelState;

const BUFFER_LIMIT: usize = 8 * 1024 * 1024;
const WIRE_LIMIT: usize = 1024 * 1024 + 64;
const SEND_TIMEOUT: Duration = Duration::from_secs(30);
const OPEN_TIMEOUT: Duration = Duration::from_secs(20);

fn lock<T>(value: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    value.lock().unwrap_or_else(|error| error.into_inner())
}

fn hex_prefix(data: &[u8], limit: usize) -> String {
    data.iter()
        .take(limit)
        .map(|b| format!("{b:02x}"))
        .collect::<Vec<_>>()
        .join(" ")
}

fn packet_preview(packet: &Packet) -> Option<String> {
    match packet {
        Packet::Frame(frame) => {
            if matches!(frame.kind, FrameType::Stdout | FrameType::Stdin | FrameType::UnlockReq)
                || frame.payload.is_empty()
            {
                return None;
            }
            let text = String::from_utf8_lossy(&frame.payload);
            let mut out: String = text.chars().take(256).collect();
            if text.chars().count() > 256 {
                out.push_str("...");
            }
            Some(out)
        }
        Packet::Pb(pb) => Some(format!("{pb:?}")),
        Packet::Native(native) => Some(format!("{native:?}")),
    }
}

#[derive(Default)]
struct Subscriber {
    next_id: u64,
    active: Option<(u64, mpsc::UnboundedSender<Vec<u8>>)>,
}

/// 终端连接的数据通道与原始包订阅队列。
///
/// 通过订阅 ID 进退，退订时不影响底层观看通道。
pub(crate) struct Transport {
    channel: Mutex<Option<Weak<RTCDataChannel>>>,
    subscriber: Mutex<Subscriber>,
    changed: Notify,
    send_lock: tokio::sync::Mutex<()>,
}

impl Default for Transport {
    fn default() -> Self {
        Self {
            channel: Mutex::new(None),
            subscriber: Mutex::new(Subscriber::default()),
            changed: Notify::new(),
            send_lock: tokio::sync::Mutex::new(()),
        }
    }
}

impl Transport {
    pub(crate) fn attach_channel(&self, channel: &Arc<RTCDataChannel>) {
        *lock(&self.channel) = Some(Arc::downgrade(channel));
        self.changed.notify_waiters();
    }

    pub(crate) fn wake(&self) {
        self.changed.notify_waiters();
    }

    pub(crate) fn handle_message(&self, data: &[u8]) {
        if data.starts_with(crate::diagnostics::remote::MAGIC) {
            return;
        }
        #[cfg(not(target_os = "android"))]
        if crate::mcp::peer_ext::is_packet(data) {
            return;
        }
        if data.len() > WIRE_LIMIT {
            tracing::warn!(bytes = data.len(), "dropping oversized terminal packet");
            return;
        }
        if is_terminal_frame(data) {
            if let Ok(frame) = Frame::decode(data) {
                tracing::debug!(
                    kind = ?frame.kind,
                    session = frame.session,
                    bytes = frame.payload.len(),
                    "terminal frame received"
                );
            } else {
                tracing::warn!(
                    bytes = data.len(),
                    head = %hex_prefix(data, 32),
                    "terminal frame unparsed"
                );
            }
        } else if is_native_frame(data) {
            tracing::debug!(bytes = data.len(), "terminal native message received");
        } else {
            tracing::debug!(bytes = data.len(), "terminal pb message received");
        }
        let mut sub = lock(&self.subscriber);
        if let Some((_, sender)) = &sub.active
            && sender.send(data.to_vec()).is_err()
        {
            sub.active = None;
        }
    }

    pub(crate) fn handle_close(&self) {
        // 丢掉发送端让正在等帧的终端服务看到 None 并走退出/重连逻辑。
        *lock(&self.channel) = None;
        lock(&self.subscriber).active = None;
        self.changed.notify_waiters();
    }

    pub(crate) fn close(&self) {
        self.handle_close();
    }

    pub(crate) fn subscribe(&self) -> (u64, mpsc::UnboundedReceiver<Vec<u8>>) {
        let (sender, receiver) = mpsc::unbounded_channel();
        let mut sub = lock(&self.subscriber);
        sub.next_id = sub.next_id.wrapping_add(1).max(1);
        let id = sub.next_id;
        sub.active = Some((id, sender));
        (id, receiver)
    }

    pub(crate) fn unsubscribe(&self, id: u64) {
        let mut sub = lock(&self.subscriber);
        if sub.active.as_ref().is_some_and(|(cur, _)| *cur == id) {
            sub.active = None;
        }
    }

    pub(crate) fn channel(&self) -> Option<Arc<RTCDataChannel>> {
        lock(&self.channel).as_ref().and_then(Weak::upgrade)
    }

    pub(crate) fn ready(&self) -> bool {
        self.channel()
            .is_some_and(|c| c.ready_state() == RTCDataChannelState::Open)
    }

    pub(crate) async fn wait_open(&self, cancel: &CancellationToken) -> Result<Arc<RTCDataChannel>> {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => bail!("终端连接已取消"),
            res = tokio::time::timeout(OPEN_TIMEOUT, async {
                loop {
                    let wake = self.changed.notified();
                    tokio::pin!(wake);
                    wake.as_mut().enable();
                    if let Some(ch) = self.channel()
                        && ch.ready_state() == RTCDataChannelState::Open
                    {
                        return ch;
                    }
                    wake.await;
                }
            }) => res.context("终端数据通道未建立"),
        }
    }

    pub(crate) async fn send_packet(&self, packet: &Packet) -> Result<()> {
        if let Some(preview) = packet_preview(packet) {
            tracing::debug!(%preview, "terminal packet sending");
        }
        let bytes = Bytes::from(packet.encode()?);
        self.send_raw(bytes).await
    }

    pub(crate) async fn send_raw(&self, bytes: Bytes) -> Result<()> {
        ensure!(bytes.len() <= WIRE_LIMIT, "终端消息过大");
        let channel = self.channel().context("远程终端连接已关闭")?;
        tokio::time::timeout(SEND_TIMEOUT, async {
            let _guard = self.send_lock.lock().await;
            loop {
                let wake = self.changed.notified();
                tokio::pin!(wake);
                wake.as_mut().enable();
                ensure!(
                    channel.ready_state() == RTCDataChannelState::Open,
                    "远程终端数据通道已关闭"
                );
                if channel.buffered_amount().await + bytes.len() <= BUFFER_LIMIT {
                    break;
                }
                wake.await;
            }
            channel.send(&bytes).await?;
            Ok::<_, anyhow::Error>(())
        })
        .await
        .context("发送终端消息超时")??;
        Ok(())
    }
}

/// 一条已经握手完成的终端连接。
pub(crate) struct Connection {
    inner: Option<ControllerConnection>,
    transport: Arc<Transport>,
    subscription: u64,
    incoming: mpsc::UnboundedReceiver<Vec<u8>>,
}

impl Drop for Connection {
    fn drop(&mut self) {
        self.transport.unsubscribe(self.subscription);
    }
}

impl Connection {
    pub(crate) async fn connect(
        client: &AuthenticatedClient,
        device: &DeviceInfo,
        options: ConnectionMediaOptions,
        cancel: &CancellationToken,
        takeover: Option<crate::session::controller::takeover::Approval>,
    ) -> Result<Self> {
        let current = validate_target(client, device).await?;
        let policy = client
            .feature_catalog()
            .policy(current.platform, &current.version_name);
        let inner = ControllerConnection::connect_terminal(
            client, &current, policy, options, cancel, takeover,
        )
        .await?;
        let transport = inner.terminal_transport();
        let (subscription, incoming) = transport.subscribe();
        if let Err(error) = transport.wait_open(cancel).await {
            transport.unsubscribe(subscription);
            let _ = inner.close().await;
            return Err(error);
        }
        Ok(Self {
            inner: Some(inner),
            transport,
            subscription,
            incoming,
        })
    }

    pub(crate) async fn send_packet(&self, packet: &Packet) -> Result<()> {
        self.transport.send_packet(packet).await
    }

    pub(crate) async fn send_stdin_chunked(&self, session: u32, data: &[u8]) -> Result<()> {
        if data.is_empty() {
            return Ok(());
        }
        for chunk in data.chunks(SCTP_CHUNK_MAX) {
            let packet = Packet::Frame(Frame::new(FrameType::Stdin, session, chunk.to_vec()));
            self.transport.send_packet(&packet).await?;
        }
        Ok(())
    }

    pub(crate) async fn next_packet(&mut self) -> Option<Packet> {
        while let Some(raw) = self.incoming.recv().await {
            match Packet::decode(&raw) {
                Ok(packet) => return Some(packet),
                Err(error) => {
                    tracing::debug!(
                        %error,
                        bytes = raw.len(),
                        head = %hex_prefix(&raw, 32),
                        "ignored unparsed terminal packet"
                    );
                }
            }
        }
        None
    }

    pub(crate) fn alive(&self) -> bool {
        self.inner.as_ref().is_some_and(ControllerConnection::alive)
    }

    pub(crate) async fn close(mut self) -> Result<()> {
        self.transport.unsubscribe(self.subscription);
        match self.inner.take() {
            Some(inner) => inner.close().await,
            None => Ok(()),
        }
    }
}

/// 从账号里取一台可连接的设备。`device_id` 与别名二选一；别名必须唯一，
/// 免得两台同名设备里选错。
pub(crate) async fn resolve_device(
    client: &AuthenticatedClient,
    device: Option<&str>,
    device_id: Option<&str>,
) -> Result<DeviceInfo> {
    ensure!(
        device.is_some() != device_id.is_some(),
        "请用设备名称或 --device-id 指定一台设备"
    );
    let list = client.list_devices().await?;
    if let Some(id) = device_id {
        ensure!(list.current_device.device_id != id, "不能连接本机虚拟设备");
    }
    let mut matches = list.my_binded_devices.iter().filter(|candidate| {
        device_id.map_or(candidate.alias == device.unwrap_or_default(), |id| {
            candidate.device_id == id
        })
    });
    let first = matches.next().context("账号里没有这台设备")?;
    ensure!(
        matches.next().is_none(),
        "设备名称不唯一，请改用 --device-id"
    );
    first.validated_device_id()?;
    ensure!(
        matches!(first.platform, 1 | 4)
            && first.is_connected()
            && first.controllable
            && first.controlled_support,
        "设备当前不可连接"
    );
    Ok(first.clone())
}

async fn validate_target(client: &AuthenticatedClient, device: &DeviceInfo) -> Result<DeviceInfo> {
    let list = client.list_devices().await?;
    let current = list
        .my_binded_devices
        .iter()
        .find(|candidate| candidate.device_id == device.device_id)
        .context("设备已不在当前账号中")?;
    current.validated_device_id()?;
    ensure!(
        matches!(current.platform, 1 | 4)
            && current.device_id != client.device_id()
            && current.is_connected()
            && current.controllable
            && current.controlled_support,
        "设备当前不可连接"
    );
    Ok(current.clone())
}
