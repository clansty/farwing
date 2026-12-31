//! 全平台主控端单应用窗口图集控制器与单解码器共享帧广播。
use crate::application::viewer::{
    DecodedVideoFrame, NativeViewerSession, ViewerCloseHandle, ViewerDisplayHandle,
    ViewerLaunchConfig, take_next_frame,
};
use crate::features::stream_control::StreamControlHandle;
use crate::media::decoder::RenderSurface;
use crate::media::video_color::RenderColor;
use crate::media::{ConnectionMediaProfile, VideoCodec};
use crate::protocol::window_atlas::{
    AtlasLayout, ClientMessage, DATA_CHANNEL_LABEL, HostMessage, MouseAction, WindowCatalogEntry,
    WindowKind,
};
use crate::transport::rtc::VideoTrackRegistry;
use crate::transport::uu_kcp::UuKcpControl;
use crate::ui::window_manager::{self, Request};
use anyhow::{Context, Result, bail};
use bytes::Bytes;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;
use tokio::sync::{Notify, mpsc};
use tokio_util::sync::CancellationToken;
use webrtc::data_channel::RTCDataChannel;
use webrtc::data_channel::data_channel_init::{RTCDataChannelInit, RTCDataChannelPriority};
use webrtc::peer_connection::RTCPeerConnection;

#[derive(Clone, Debug, Default)]
pub(crate) struct AtlasClientState {
    pub windows: Vec<WindowCatalogEntry>,
    pub layout: Option<AtlasLayout>,
    pub loading: bool,
    pub last_error: Option<String>,
}

/// 单个已解码图集帧，将 `RenderSurface` 交给共享 GPU 纹理所有者一次性消费。
pub(crate) struct AtlasHubFrame {
    pub width: u32,
    pub height: u32,
    pub color: RenderColor,
    pub rotation: u16,
    pub surface: Mutex<Option<RenderSurface>>,
}

/// 单解码器解出的最新图集帧，供多个本地代理窗口零重复解码共享渲染。
#[derive(Default)]
pub(crate) struct AtlasFrameHub {
    latest: Mutex<Option<(u64, Arc<AtlasHubFrame>)>>,
    generation: AtomicU64,
}

impl AtlasFrameHub {
    pub(crate) fn publish(&self, frame: DecodedVideoFrame) -> u64 {
        let frame_gen = self.generation.fetch_add(1, Ordering::AcqRel).wrapping_add(1);
        let hub_frame = Arc::new(AtlasHubFrame {
            width: frame.width,
            height: frame.height,
            color: frame.color,
            rotation: frame.rotation,
            surface: Mutex::new(Some(frame.surface)),
        });
        *self.latest.lock().unwrap_or_else(|e| e.into_inner()) = Some((frame_gen, hub_frame));
        frame_gen
    }

    pub(crate) fn latest(&self) -> Option<(u64, Arc<AtlasHubFrame>)> {
        self.latest
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub(crate) fn clear(&self) {
        self.latest.lock().unwrap_or_else(|e| e.into_inner()).take();
        self.generation.fetch_add(1, Ordering::AcqRel);
    }
}

struct AttachedPeer {
    runtime: tokio::runtime::Handle,
    connection: Weak<RTCPeerConnection>,
    video_tracks: VideoTrackRegistry,
    profile: ConnectionMediaProfile,
    uu_kcp: UuKcpControl,
    stream_control: StreamControlHandle,
}

struct ActiveAtlasDecoder {
    track_index: i32,
    close: ViewerCloseHandle,
    forward_stop: Arc<AtomicBool>,
    forward_thread: Option<std::thread::JoinHandle<()>>,
    _session: NativeViewerSession,
}

impl Drop for ActiveAtlasDecoder {
    fn drop(&mut self) {
        self.forward_stop.store(true, Ordering::Release);
        self.close.close();
        if let Some(thread) = self.forward_thread.take() {
            thread.thread().unpark();
            let _ = thread.join();
        }
    }
}

struct AtlasClientInner {
    key: String,
    state: Mutex<AtlasClientState>,
    hub: Arc<AtlasFrameHub>,
    peer: Mutex<Option<AttachedPeer>>,
    sender: Mutex<Option<mpsc::UnboundedSender<ClientMessage>>>,
    decoder: tokio::sync::Mutex<Option<ActiveAtlasDecoder>>,
    cancel: CancellationToken,
}

#[derive(Clone)]
pub(crate) struct AtlasClient {
    inner: Arc<AtlasClientInner>,
}

impl Default for AtlasClient {
    fn default() -> Self {
        Self::new()
    }
}

impl AtlasClient {
    pub(crate) fn new() -> Self {
        Self {
            inner: Arc::new(AtlasClientInner {
                key: format!("atlas-client:{}", uuid::Uuid::new_v4()),
                state: Mutex::new(AtlasClientState::default()),
                hub: Arc::new(AtlasFrameHub::default()),
                peer: Mutex::new(None),
                sender: Mutex::new(None),
                decoder: tokio::sync::Mutex::new(None),
                cancel: CancellationToken::new(),
            }),
        }
    }

    pub(crate) fn key(&self) -> &str {
        &self.inner.key
    }

    pub(crate) fn hub(&self) -> &Arc<AtlasFrameHub> {
        &self.inner.hub
    }

    pub(crate) fn snapshot(&self) -> AtlasClientState {
        self.inner
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub(crate) fn active_track_index(&self) -> Option<i32> {
        self.inner
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .layout
            .as_ref()
            .filter(|l| !l.slots.is_empty() && l.track_index >= 0)
            .map(|l| l.track_index)
    }

    pub(crate) fn attach_peer(
        &self,
        connection: Weak<RTCPeerConnection>,
        video_tracks: VideoTrackRegistry,
        profile: ConnectionMediaProfile,
        uu_kcp: UuKcpControl,
        stream_control: StreamControlHandle,
    ) {
        *self.inner.peer.lock().unwrap_or_else(|e| e.into_inner()) = Some(AttachedPeer {
            runtime: tokio::runtime::Handle::current(),
            connection,
            video_tracks,
            profile,
            uu_kcp,
            stream_control,
        });
    }

    pub(crate) fn shutdown(&self) {
        self.inner.cancel.cancel();
        self.inner.sender.lock().unwrap_or_else(|e| e.into_inner()).take();
        self.inner.hub.clear();
        if let Some(peer) = self.inner.peer.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let client = self.clone();
            peer.runtime.spawn(async move {
                client.inner.decoder.lock().await.take();
            });
        } else if let Ok(mut guard) = self.inner.decoder.try_lock() {
            guard.take();
        }
        let _ = window_manager::send(Request::SyncAtlas {
            key: self.inner.key.clone(),
            client: self.clone(),
            layout: None,
        });
    }

    /// 退出应用窗口模式或清理会话前关闭全部已拉出窗口，不销毁与共享会话绑定的 `AtlasClient` 通道。
    pub(crate) fn close_all_windows(&self) {
        let active_main: Vec<u64> = {
            let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            let ids = state
                .layout
                .as_ref()
                .map(|l| {
                    l.slots
                        .iter()
                        .filter(|s| s.kind == WindowKind::Main)
                        .map(|s| s.window_id)
                        .collect()
                })
                .unwrap_or_default();
            state.layout = None;
            ids
        };
        for wid in active_main {
            self.remove_window(wid);
        }
        self.inner.hub.clear();
        if let Ok(mut guard) = self.inner.decoder.try_lock() {
            guard.take();
        } else if let Some(peer) = self
            .inner
            .peer
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|p| p.runtime.clone())
        {
            let client = self.clone();
            peer.spawn(async move {
                client.inner.decoder.lock().await.take();
            });
        }
        let _ = window_manager::send(Request::SyncAtlas {
            key: self.inner.key.clone(),
            client: self.clone(),
            layout: None,
        });
    }

    pub(crate) fn request_window_list(&self) {
        {
            let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            state.loading = true;
            state.last_error = None;
        }
        self.send(ClientMessage::ListWindows);
    }

    pub(crate) fn add_window(&self, window_id: u64) {
        self.send(ClientMessage::AddWindow { window_id });
    }

    pub(crate) fn remove_window(&self, window_id: u64) {
        self.send(ClientMessage::RemoveWindow { window_id });
    }

    pub(crate) fn focus_window(&self, window_id: u64) {
        self.send(ClientMessage::FocusWindow { window_id });
    }

    pub(crate) fn resize_window(&self, window_id: u64, logical_width: u32, logical_height: u32) {
        self.send(ClientMessage::ResizeWindow {
            window_id,
            logical_width,
            logical_height,
        });
    }

    pub(crate) fn send_mouse(
        &self,
        window_id: u64,
        nx: f32,
        ny: f32,
        action: MouseAction,
        button: u8,
    ) {
        self.send(ClientMessage::Mouse {
            window_id,
            nx,
            ny,
            action,
            button,
        });
    }

    pub(crate) fn send_scroll(
        &self,
        window_id: u64,
        nx: f32,
        ny: f32,
        delta_x: f32,
        delta_y: f32,
    ) {
        self.send(ClientMessage::Scroll {
            window_id,
            nx,
            ny,
            delta_x,
            delta_y,
        });
    }

    pub(crate) fn send_key(&self, window_id: u64, vk: u16, down: bool) {
        self.send(ClientMessage::Key {
            window_id,
            vk,
            down,
        });
    }

    pub(crate) fn send_text_commit(&self, window_id: u64, text: String) {
        if !text.is_empty() {
            self.send(ClientMessage::TextCommit { window_id, text });
        }
    }

    pub(crate) fn send_cursor_leave(&self, window_id: u64) {
        self.send(ClientMessage::CursorLeave { window_id });
    }

    pub(crate) fn send(&self, msg: ClientMessage) {
        if self.inner.cancel.is_cancelled() {
            return;
        }
        let sender = {
            let mut guard = self.inner.sender.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(tx) = guard.as_ref()
                && !tx.is_closed()
            {
                Some(tx.clone())
            } else {
                let (tx, rx) = mpsc::unbounded_channel();
                *guard = Some(tx.clone());
                drop(guard);
                self.spawn_channel_worker(rx);
                Some(tx)
            }
        };
        if let Some(tx) = sender {
            let _ = tx.send(msg);
        }
    }

    fn spawn_channel_worker(&self, mut rx: mpsc::UnboundedReceiver<ClientMessage>) {
        let (runtime, connection, uu_kcp) = {
            let guard = self.inner.peer.lock().unwrap_or_else(|e| e.into_inner());
            let Some(peer) = guard.as_ref() else {
                let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
                state.loading = false;
                state.last_error = Some("观看连接尚未就绪".into());
                return;
            };
            (
                peer.runtime.clone(),
                peer.connection.clone(),
                peer.uu_kcp.clone(),
            )
        };

        let client = self.clone();
        runtime.spawn(async move {
            let Some(conn) = connection.upgrade() else {
                client.set_error("观看连接已断开".into());
                return;
            };
            let init = RTCDataChannelInit {
                ordered: Some(true),
                priority: Some(RTCDataChannelPriority::High),
                ..Default::default()
            };
            let channel: Arc<RTCDataChannel> = match conn.create_data_channel(DATA_CHANNEL_LABEL, Some(init)).await {
                Ok(ch) => ch,
                Err(error) => {
                    client.set_error(format!("建立窗口控制通道失败：{error}"));
                    return;
                }
            };
            uu_kcp.bind_stream(channel.id(), false);

            let open_notify = Arc::new(Notify::new());
            let is_open = Arc::new(AtomicBool::new(false));
            let open_flag = Arc::clone(&is_open);
            let open_wake = Arc::clone(&open_notify);
            channel.on_open(Box::new(move || {
                open_flag.store(true, Ordering::Release);
                open_wake.notify_waiters();
                Box::pin(async {})
            }));

            let msg_client = client.clone();
            channel.on_message(Box::new(move |msg| {
                if let Ok(parsed) = serde_json::from_slice::<HostMessage>(&msg.data) {
                    msg_client.handle_host_message(parsed);
                }
                Box::pin(async {})
            }));

            let close_cancel = client.inner.cancel.child_token();
            let close_signal = close_cancel.clone();
            channel.on_close(Box::new(move || {
                close_signal.cancel();
                Box::pin(async {})
            }));

            // 等待通道真正打开后再发队首消息，防止 DCEP 握手前丢包。
            let wait_open = tokio::time::timeout(Duration::from_secs(10), async {
                while !is_open.load(Ordering::Acquire) {
                    if channel.ready_state()
                        == webrtc::data_channel::data_channel_state::RTCDataChannelState::Open
                    {
                        break;
                    }
                    open_notify.notified().await;
                }
            });
            tokio::select! {
                _ = close_cancel.cancelled() => {
                    client.clear_sender();
                    return;
                }
                res = wait_open => {
                    if res.is_err() {
                        client.set_error("等待窗口控制通道打开超时".into());
                        client.clear_sender();
                        return;
                    }
                }
            }

            loop {
                let msg = tokio::select! {
                    _ = close_cancel.cancelled() => break,
                    msg = rx.recv() => match msg {
                        Some(msg) => msg,
                        None => break,
                    }
                };
                if let Ok(bytes) = serde_json::to_vec(&msg)
                    && let Err(error) = channel.send(&Bytes::from(bytes)).await
                {
                    client.set_error(format!("发送窗口控制消息失败：{error}"));
                    break;
                }
            }
            client.clear_sender();
        });
    }

    fn clear_sender(&self) {
        self.inner.sender.lock().unwrap_or_else(|e| e.into_inner()).take();
    }

    fn set_error(&self, message: String) {
        let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        state.loading = false;
        state.last_error = Some(message);
    }

    fn handle_host_message(&self, msg: HostMessage) {
        match msg {
            HostMessage::WindowList { windows } => {
                tracing::info!(count = windows.len(), "received window atlas list");
                let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
                state.windows = windows;
                state.loading = false;
                state.last_error = None;
            }
            HostMessage::Error { message } => {
                tracing::warn!(%message, "received window atlas error");
                self.set_error(message);
            }
            HostMessage::CursorShape(shape) => {
                let _ = window_manager::send(Request::AtlasCursor {
                    key: self.inner.key.clone(),
                    shape,
                });
            }
            HostMessage::AtlasLayout(layout) => {
                tracing::info!(
                    track_index = layout.track_index,
                    slots = layout.slots.len(),
                    atlas_width = layout.atlas_width,
                    atlas_height = layout.atlas_height,
                    generation = layout.generation,
                    "received window atlas layout"
                );
                {
                    let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
                    state.layout = Some(layout.clone());
                    state.last_error = None;
                }
                let _ = window_manager::send(Request::SyncAtlas {
                    key: self.inner.key.clone(),
                    client: self.clone(),
                    layout: Some(layout),
                });
                let runtime = self
                    .inner
                    .peer
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .as_ref()
                    .map(|p| p.runtime.clone());
                if let Some(rt) = runtime {
                    let client = self.clone();
                    rt.spawn(async move {
                        if let Err(error) = client.sync_decoder().await {
                            tracing::warn!(%error, "window atlas decoder sync failed");
                            client.set_error(format!("图集解码启动失败：{error:#}"));
                        }
                    });
                }
            }
        }
    }

    async fn sync_decoder(&self) -> Result<()> {
        let mut decoder_guard = self.inner.decoder.lock().await;
        // 持锁后始终以当前最新布局为准，防止并发到达的旧布局任务乱序关停或回退解码器。
        let latest_layout = self
            .inner
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .layout
            .clone();
        let Some(layout) = latest_layout.filter(|l| !l.slots.is_empty() && l.track_index >= 0)
        else {
            if decoder_guard.is_some() {
                tracing::info!("stopping window atlas decoder due to empty or detached layout");
            }
            decoder_guard.take();
            self.inner.hub.clear();
            return Ok(());
        };
        if decoder_guard
            .as_ref()
            .is_some_and(|d| d.track_index == layout.track_index)
        {
            tracing::debug!(
                track_index = layout.track_index,
                "window atlas decoder already active on target track"
            );
            return Ok(());
        }
        decoder_guard.take();
        self.inner.hub.clear();

        let (video_tracks, profile, stream_control) = {
            let guard = self.inner.peer.lock().unwrap_or_else(|e| e.into_inner());
            let peer = guard.as_ref().context("观看连接已关闭")?;
            (
                peer.video_tracks.clone(),
                peer.profile,
                peer.stream_control.clone(),
            )
        };

        tracing::info!(
            track_index = layout.track_index,
            atlas_width = layout.atlas_width,
            atlas_height = layout.atlas_height,
            "starting window atlas decoder"
        );

        let track = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let Some(track) = video_tracks.get(layout.track_index) {
                    return Ok::<_, anyhow::Error>(track);
                }
                let notified = video_tracks.changed.notified();
                if let Some(track) = video_tracks.get(layout.track_index) {
                    return Ok::<_, anyhow::Error>(track);
                }
                notified.await;
            }
        })
        .await
        .map_err(|_| anyhow::anyhow!("等待图集视频轨超时"))??;

        let codec = match track.metadata.codec.to_ascii_lowercase().as_str() {
            "video/h264" => VideoCodec::H264,
            "video/h265" | "video/hevc" => VideoCodec::H265,
            "video/av1" => VideoCodec::Av1,
            other => bail!("不支持的图集视频编码：{other}"),
        };

        #[cfg(windows)]
        let display = ViewerDisplayHandle {
            surface_writer: crate::platform::surface::D3D11SurfaceWriter::new().ok(),
        };
        #[cfg(not(windows))]
        let display = ViewerDisplayHandle::default();

        let mut session = NativeViewerSession::launch(ViewerLaunchConfig {
            codec,
            decoder: profile.decoder,
            title: "OpenUUYC Window Atlas".to_owned(),
            target_device_id: None,
            initial_width: layout.atlas_width.max(64),
            initial_height: layout.atlas_height.max(64),
            frame_rate: profile.stream_fps,
            receiver_feedback: track.feedback.clone(),
            performance: track.performance.clone(),
            stream_control,
            display,
        })
        .await?;

        track.add_sink(session.video_sink()).await;
        track.start();
        self.send(ClientMessage::RequestKeyframe);

        tokio::time::timeout(Duration::from_secs(12), session.startup())
            .await
            .context("等待图集解码器启动超时")??;

        // await startup 期间布局可能已被清空或切换轨道，落地前复核一次避免把失效会话装入。
        let still_matching = self
            .inner
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .layout
            .as_ref()
            .is_some_and(|l| !l.slots.is_empty() && l.track_index == layout.track_index);
        if !still_matching {
            tracing::info!(
                track_index = layout.track_index,
                "window atlas layout changed during decoder startup; discarding stale session"
            );
            session.close_handle().close();
            return Ok(());
        }

        let (frame_queue, frame_wake, performance, session_shutdown) = session.frame_source();
        let close = session.close_handle();
        let forward_stop = Arc::new(AtomicBool::new(false));
        let thread_stop = Arc::clone(&forward_stop);
        let hub = Arc::clone(&self.inner.hub);
        let key = self.inner.key.clone();

        let forward_thread = std::thread::Builder::new()
            .name("atlas-frame-hub".into())
            .spawn(move || {
                frame_wake.install_render_thread(std::thread::current());
                while !thread_stop.load(Ordering::Acquire)
                    && !session_shutdown.load(Ordering::Acquire)
                {
                    let next = {
                        let mut queue = frame_queue.lock().unwrap_or_else(|e| e.into_inner());
                        take_next_frame(&mut queue, &performance)
                    };
                    if let Some(frame) = next {
                        hub.publish(frame);
                        let _ = window_manager::send(Request::WakeAtlas { key: key.clone() });
                    } else {
                        std::thread::park();
                    }
                }
                frame_wake.remove_render_thread(&std::thread::current());
            })
            .context("启动图集帧转发线程失败")?;

        tracing::info!(
            track_index = layout.track_index,
            "window atlas decoder active"
        );
        *decoder_guard = Some(ActiveAtlasDecoder {
            track_index: layout.track_index,
            close,
            forward_stop,
            forward_thread: Some(forward_thread),
            _session: session,
        });
        Ok(())
    }
}
