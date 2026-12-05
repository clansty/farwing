//! Windows 被控端单应用窗口 GPU 图集控制器（绑定 `OPENUUYC_WINDOW_ATLAS` DataChannel）。
use super::{AtlasBridge, register_bridge, unregister_bridge};
use crate::features::host::peer::screens::Screens;
use crate::media::capture::Screen;
use crate::platform::windows::window_atlas::{WindowInputActor, catalog};
use crate::protocol::window_atlas::{
    ATLAS_DEVICE_NAME, ATLAS_SCREEN_ID, AtlasLayout, ClientMessage, HostMessage,
};
use bytes::Bytes;
use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;
use tokio::sync::{Mutex, mpsc};
use tokio_util::sync::CancellationToken;
use webrtc::data_channel::RTCDataChannel;

async fn send_host_message(channel: &RTCDataChannel, msg: &HostMessage) {
    let Ok(bytes) = serde_json::to_vec(msg) else {
        return;
    };
    if let Err(error) = channel.send(&Bytes::from(bytes)).await {
        tracing::debug!(%error, "send window atlas host message failed");
    }
}

async fn add_window_to_atlas(
    window_id: u64,
    selected: &mut Vec<u64>,
    bridge: &Arc<AtlasBridge>,
    screens: &Arc<Mutex<Screens>>,
    channel: &Arc<RTCDataChannel>,
    bridge_key: &str,
) {
    if !selected.contains(&window_id) {
        selected.push(window_id);
    }
    bridge.set_selected(selected.clone());
    let adapter = {
        let guard = screens.lock().await;
        guard.handshake_source().map(|s| s.adapter).unwrap_or(0)
    };
    let atlas_screen = Screen {
        id: ATLAS_SCREEN_ID,
        device_name: ATLAS_DEVICE_NAME.to_owned(),
        display_name: "Window Atlas".to_owned(),
        width: 1920,
        height: 1080,
        left: 0,
        top: 0,
        primary: false,
        fps: 60,
        dpi_scale: None,
        hdr: false,
        adapter,
        render_adapter: None,
        identity: Some(bridge_key.to_owned()),
    };
    let track_res = screens.lock().await.ensure_atlas_track(atlas_screen).await;
    match track_res {
        Ok(track_index) => {
            bridge.track_index.store(track_index, Ordering::Release);
            bridge.request_wake();
            // 补发已有非空布局（无论轨道号是否变化），防止重复点击或主控丢失布局后无响应。
            let existing = bridge.layout_tx.borrow().clone();
            if let Some(mut existing) = existing
                && !existing.slots.is_empty()
            {
                if existing.track_index != track_index {
                    existing.track_index = track_index;
                    bridge.publish_layout(existing);
                } else {
                    tracing::info!(
                        track_index = existing.track_index,
                        slots = existing.slots.len(),
                        atlas_width = existing.atlas_width,
                        atlas_height = existing.atlas_height,
                        "resending existing window atlas layout"
                    );
                    send_host_message(channel, &HostMessage::AtlasLayout(existing)).await;
                }
            }
        }
        Err(error) => {
            selected.retain(|&id| id != window_id);
            bridge.set_selected(selected.clone());
            send_host_message(
                channel,
                &HostMessage::Error {
                    message: format!("启动窗口图集失败：{error:#}"),
                },
            )
            .await;
        }
    }
}

pub(crate) fn bind(
    channel: Arc<RTCDataChannel>,
    screens: Arc<Mutex<Screens>>,
    cancel: CancellationToken,
) {
    let session_cancel = cancel.child_token();
    let bridge = AtlasBridge::new();
    let bridge_key = format!("atlas:{}", uuid::Uuid::new_v4());
    register_bridge(&bridge_key, &bridge);
    let (host_tx, mut host_rx) = mpsc::unbounded_channel::<HostMessage>();
    let input_actor = Arc::new(WindowInputActor::spawn(Arc::clone(&bridge), host_tx));

    let host_channel = Arc::clone(&channel);
    let host_cancel = session_cancel.clone();
    tokio::spawn(async move {
        loop {
            let msg = tokio::select! {
                _ = host_cancel.cancelled() => break,
                msg = host_rx.recv() => match msg {
                    Some(msg) => msg,
                    None => break,
                }
            };
            send_host_message(&host_channel, &msg).await;
        }
    });

    let (msg_tx, mut msg_rx) = mpsc::unbounded_channel::<ClientMessage>();
    channel.on_message(Box::new(move |msg| {
        if let Ok(parsed) = serde_json::from_slice::<ClientMessage>(&msg.data) {
            let _ = msg_tx.send(parsed);
        }
        Box::pin(async {})
    }));

    let close_cancel = session_cancel.clone();
    channel.on_close(Box::new(move || {
        close_cancel.cancel();
        Box::pin(async {})
    }));

    // 布局变化广播任务：把 AtlasCapturer 发布的最新槽位推送给主控。
    let layout_channel = Arc::clone(&channel);
    let mut layout_rx = bridge.layout_tx.subscribe();
    let layout_cancel = session_cancel.clone();
    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = layout_cancel.cancelled() => break,
                changed = layout_rx.changed() => {
                    if changed.is_err() {
                        break;
                    }
                    let layout = layout_rx.borrow_and_update().clone();
                    if let Some(layout) = layout
                        && layout.track_index >= 0
                    {
                        tracing::info!(
                            track_index = layout.track_index,
                            slots = layout.slots.len(),
                            atlas_width = layout.atlas_width,
                            atlas_height = layout.atlas_height,
                            generation = layout.generation,
                            "broadcasting window atlas layout"
                        );
                        send_host_message(&layout_channel, &HostMessage::AtlasLayout(layout)).await;
                    }
                }
            }
        }
    });

    // 命令处理主循环：管理窗口列表查询、新开窗口自动转发、图集轨启停与输入注入。
    tokio::spawn(async move {
        let mut selected: Vec<u64> = Vec::new();
        let initial = if crate::platform::windows::host_service::resident::is_owner() {
            Vec::new()
        } else {
            tokio::task::spawn_blocking(catalog::list_shareable_windows)
                .await
                .unwrap_or_default()
        };
        let mut known_windows: HashSet<u64> = initial.iter().map(|w| w.window_id).collect();
        let mut prev_listed_ids = known_windows.clone();
        let mut new_window_tick = tokio::time::interval(Duration::from_millis(500));
        new_window_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        loop {
            tokio::select! {
                _ = session_cancel.cancelled() => break,
                _ = new_window_tick.tick(), if !crate::platform::windows::host_service::resident::is_owner() => {
                    let windows = tokio::task::spawn_blocking(catalog::list_shareable_windows)
                        .await
                        .unwrap_or_default();
                    let current_ids: HashSet<u64> = windows.iter().map(|w| w.window_id).collect();
                    // 已销毁或不再出现的窗口从已知集合与选中集合摘除；手动关闭但仍存活的窗口留在 known_windows 中避免反复重开。
                    known_windows.retain(|id| current_ids.contains(id));
                    let prev_sel_len = selected.len();
                    selected.retain(|id| current_ids.contains(id));
                    if selected.len() != prev_sel_len {
                        bridge.set_selected(selected.clone());
                        if selected.is_empty() {
                            bridge.track_index.store(-1, Ordering::Release);
                            screens.lock().await.stop_atlas_track().await;
                            send_host_message(
                                &channel,
                                &HostMessage::AtlasLayout(AtlasLayout {
                                    track_index: -1,
                                    generation: 0,
                                    atlas_width: 1920,
                                    atlas_height: 1080,
                                    slots: Vec::new(),
                                }),
                            )
                            .await;
                        }
                    }

                    let mut added_any = false;
                    for entry in &windows {
                        if known_windows.insert(entry.window_id) {
                            tracing::info!(
                                window_id = entry.window_id,
                                title = %entry.title,
                                app = %entry.app_name,
                                "auto-forwarding newly opened window"
                            );
                            add_window_to_atlas(
                                entry.window_id,
                                &mut selected,
                                &bridge,
                                &screens,
                                &channel,
                                &bridge_key,
                            )
                            .await;
                            added_any = true;
                        }
                    }
                    if added_any || current_ids != prev_listed_ids {
                        prev_listed_ids = current_ids;
                        send_host_message(&channel, &HostMessage::WindowList { windows }).await;
                    }
                }
                cmd = msg_rx.recv() => {
                    let Some(cmd) = cmd else { break; };
                    match cmd {
                        ClientMessage::ListWindows => {
                            if crate::platform::windows::host_service::resident::is_owner() {
                                send_host_message(
                                    &channel,
                                    &HostMessage::Error {
                                        message: "后台系统服务模式不支持单应用窗口模式，请在桌面会话运行被控端".into(),
                                    },
                                )
                                .await;
                                continue;
                            }
                            let windows = tokio::task::spawn_blocking(catalog::list_shareable_windows)
                                .await
                                .unwrap_or_default();
                            prev_listed_ids = windows.iter().map(|w| w.window_id).collect();
                            for &id in &prev_listed_ids {
                                known_windows.insert(id);
                            }
                            tracing::info!(count = windows.len(), "listed shareable windows for atlas");
                            send_host_message(&channel, &HostMessage::WindowList { windows }).await;
                        }
                        ClientMessage::AddWindow { window_id } => {
                            tracing::info!(window_id, "received window atlas AddWindow");
                            if crate::platform::windows::host_service::resident::is_owner() {
                                send_host_message(
                                    &channel,
                                    &HostMessage::Error {
                                        message: "后台系统服务模式不支持单应用窗口模式".into(),
                                    },
                                )
                                .await;
                                continue;
                            }
                            known_windows.insert(window_id);
                            add_window_to_atlas(
                                window_id,
                                &mut selected,
                                &bridge,
                                &screens,
                                &channel,
                                &bridge_key,
                            )
                            .await;
                        }
                        ClientMessage::RemoveWindow { window_id } => {
                            tracing::info!(window_id, "received window atlas RemoveWindow");
                            selected.retain(|&id| id != window_id);
                            bridge.set_selected(selected.clone());
                            if selected.is_empty() {
                                bridge.track_index.store(-1, Ordering::Release);
                                screens.lock().await.stop_atlas_track().await;
                                send_host_message(
                                    &channel,
                                    &HostMessage::AtlasLayout(AtlasLayout {
                                        track_index: -1,
                                        generation: 0,
                                        atlas_width: 1920,
                                        atlas_height: 1080,
                                        slots: Vec::new(),
                                    }),
                                )
                                .await;
                            }
                        }
                        ClientMessage::RequestKeyframe => {
                            screens.lock().await.request_atlas_keyframe();
                        }
                        other => {
                            input_actor.send(other);
                        }
                    }
                }
            }
        }

        unregister_bridge(&bridge_key);
        screens.lock().await.stop_atlas_track().await;
    });
}
