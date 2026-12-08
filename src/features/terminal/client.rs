//! 主控端到对端终端通道的连接。
//!
//! 一条 `kind = 8` 的会话只承载终端。被控端把 `BINARY_DATA_CHANNEL` 交给
//! TERM 帧处理器，所以这里也直接接管同一条数据通道：会话列表、开 shell、
//! 标准输入输出都在这条通道上排队。

use super::protocol::{Frame, FrameType, MAGIC};
use crate::account::api::DeviceInfo;
use crate::account::client::AuthenticatedClient;
use crate::media::ConnectionMediaOptions;
use crate::session::controller::ControllerConnection;
use anyhow::{Context, Result, bail, ensure};
use bytes::Bytes;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use webrtc::data_channel::RTCDataChannel;
use webrtc::data_channel::data_channel_state::RTCDataChannelState;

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

fn control_payload_preview(kind: FrameType, payload: &[u8]) -> Option<String> {
    if matches!(kind, FrameType::Stdout | FrameType::Stdin) || payload.is_empty() {
        return None;
    }
    let text = String::from_utf8_lossy(payload);
    let mut out: String = text.chars().take(256).collect();
    if text.chars().count() > 256 {
        out.push_str("...");
    }
    Some(out)
}

/// 终端连接的数据通道与帧订阅队列。
///
/// 既可接管独立 `kind = 8` 会话的 `BINARY_DATA_CHANNEL`，也可复用正在观看的
/// 主会话 `BINARY_DATA_CHANNEL`；通过订阅 ID 进退，退订时不影响底层观看通道。
#[derive(Default)]
struct Subscriber {
    next_id: u64,
    active: Option<(u64, mpsc::UnboundedSender<Frame>)>,
}

#[derive(Default)]
pub(crate) struct Transport {
    channel: Mutex<Option<Weak<RTCDataChannel>>>,
    subscriber: Mutex<Subscriber>,
}

impl Transport {
    pub(crate) fn attach_channel(&self, channel: &Arc<RTCDataChannel>) {
        *lock(&self.channel) = Some(Arc::downgrade(channel));
    }

    pub(crate) fn handle_message(&self, data: &[u8]) {
        if data.starts_with(MAGIC) {
            if let Some(frame) = Frame::parse(data) {
                let preview = control_payload_preview(frame.kind, &frame.payload);
                tracing::debug!(
                    kind = ?frame.kind,
                    session = frame.session,
                    bytes = frame.payload.len(),
                    preview = ?preview,
                    "terminal frame received"
                );
                let mut sub = lock(&self.subscriber);
                if let Some((_, sender)) = &sub.active
                    && sender.send(frame).is_err()
                {
                    sub.active = None;
                }
            } else {
                tracing::warn!(
                    bytes = data.len(),
                    head = %hex_prefix(data, 32),
                    "terminal frame unparsed"
                );
            }
        } else {
            tracing::debug!(
                bytes = data.len(),
                head = %hex_prefix(data, 32),
                "terminal non-TERM message received"
            );
        }
    }

    pub(crate) fn handle_close(&self) {
        // 丢掉发送端让正在等帧的终端服务看到 None 并走退出/重连逻辑。
        lock(&self.subscriber).active = None;
    }

    pub(crate) fn close(&self) {
        self.handle_close();
    }

    pub(crate) fn subscribe(&self) -> (u64, mpsc::UnboundedReceiver<Frame>) {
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

    pub(crate) async fn wait_open(&self, cancel: &CancellationToken) -> Result<Arc<RTCDataChannel>> {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        loop {
            if let Some(channel) = self.channel()
                && channel.ready_state() == RTCDataChannelState::Open
            {
                return Ok(channel);
            }
            if cancel.is_cancelled() {
                bail!("终端连接已取消");
            }
            if tokio::time::Instant::now() >= deadline {
                bail!("终端数据通道未建立");
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

/// 一条已经握手完成的终端连接。
///
/// 统一经 `ControllerConnection::connect_terminal` 复用或创建设备房间，
/// 关闭时通过共享会话只摘掉自己的那一路，房间里的其他会话不受影响。
pub(crate) struct Connection {
    inner: Option<ControllerConnection>,
    transport: Arc<Transport>,
    subscription: u64,
    frames: mpsc::UnboundedReceiver<Frame>,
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
        let (subscription, frames) = transport.subscribe();
        if let Err(error) = transport.wait_open(cancel).await {
            transport.unsubscribe(subscription);
            let _ = inner.close().await;
            return Err(error);
        }
        Ok(Self {
            inner: Some(inner),
            transport,
            subscription,
            frames,
        })
    }

    pub(crate) async fn send(&self, kind: FrameType, session: u32, payload: &[u8]) -> Result<()> {
        let channel = self.transport.channel().context("终端连接已断开")?;
        ensure!(
            channel.ready_state() == RTCDataChannelState::Open,
            "终端数据通道已关闭"
        );
        let preview = control_payload_preview(kind, payload);
        tracing::debug!(
            kind = ?kind,
            session,
            bytes = payload.len(),
            preview = ?preview,
            "terminal frame sending"
        );
        let bytes = Bytes::from(Frame::encode(kind, session, payload));
        tokio::time::timeout(Duration::from_secs(10), channel.send(&bytes))
            .await
            .context("发送终端消息超时")??;
        Ok(())
    }

    pub(crate) async fn next_frame(&mut self) -> Option<Frame> {
        self.frames.recv().await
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
