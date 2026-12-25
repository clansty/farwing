//! Android 屏幕采集：接收 `capture-agent.dex` 的 MediaCodec 硬编 Annex-B 帧，
//! 以 `Image::Encoded` 形态直通 `encoder.rs`，实现零二次编码、零冗余拷贝。
use super::agent::{self, EncodedVideoPacket};
use anyhow::{Result, ensure};
use std::time::{Duration, Instant};

pub(crate) use crate::media::capture::{Screen, SourceGone};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Device;

pub(crate) fn device_lost(_device: &Device) -> bool {
    !agent::is_connected()
}

pub(crate) fn create_device(_adapter: u64) -> Result<(Device, ())> {
    Ok((Device, ()))
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct EncodingAdapter {
    #[serde(default)]
    pub id: Option<crate::media::selection::GpuId>,
    pub luid: u64,
    pub vendor: u32,
    pub name: String,
}

pub(crate) fn encoding_adapters() -> Result<Vec<EncodingAdapter>> {
    Ok(Vec::new())
}

pub(crate) fn session_locked() -> Option<bool> {
    None
}

pub(crate) fn needs_consent() -> bool {
    false
}

pub(crate) fn wayland_session() -> bool {
    false
}

#[derive(Clone)]
pub(crate) enum Image {
    Encoded(EncodedVideoPacket),
}

impl Image {
    pub fn size(&self) -> (u32, u32) {
        match self {
            Self::Encoded(pkt) => (pkt.width, pkt.height),
        }
    }
}

#[derive(Clone)]
pub(crate) struct Frame {
    pub width: u32,
    pub height: u32,
    pub image: Image,
    pub captured: Instant,
    pub is_new: bool,
    pub hdr_metadata: Option<crate::media::video_color::HdrMetadata>,
}

pub(crate) struct RawCapture {
    pub width: u32,
    pub height: u32,
    pub is_new: bool,
    pub revision: u64,
    pub captured: Instant,
}

impl Frame {
    pub fn hardware_image(&self) -> bool {
        false
    }
    /// 已编码 NAL 帧绝不能缓存重发，避免 P 帧重复送出破坏 DPB 参考链。
    pub fn cacheable(&self) -> bool {
        false
    }
}

pub(crate) fn screens() -> Result<Vec<Screen>> {
    let monitors = super::display::topology::Topology::query(true)?.monitors();
    ensure!(!monitors.is_empty(), "没有检测到 Android 屏幕");
    monitors
        .into_iter()
        .map(|m| {
            Ok(Screen {
                id: 0,
                device_name: "android-0".into(),
                display_name: m.name,
                width: m.width,
                height: m.height,
                left: m.left,
                top: m.top,
                fps: m.hz.unwrap_or(60),
                dpi_scale: None,
                adapter: 0,
                render_adapter: None,
                primary: m.primary,
                identity: Some(m.identity),
                hdr: false,
            })
        })
        .collect()
}

pub(crate) struct Desktop {
    pub device: Device,
    pub screen: Screen,
    pub generation: u64,
    pub available: bool,
    pub cursor: Option<super::cursor_shape::Snapshot>,
    display_watch: tokio::sync::watch::Receiver<agent::DisplaySnapshot>,
    last_dims: (u32, u32, u32),
    started_video: Option<(u8, u32, u32, u32, u8)>,
    last_agent_restarts: u64,
    last_keyframe_req: Option<Instant>,
}

impl Desktop {
    pub fn open_selected(screen: &Screen) -> Result<Self> {
        let _ = agent::wake_screen();
        agent::clear_video_queue();
        let snap = agent::display();
        let mut selected = screen.clone();
        selected.width = snap.width;
        selected.height = snap.height;
        selected.fps = snap.fps;
        Ok(Self {
            device: Device,
            screen: selected,
            generation: 1,
            available: agent::is_connected(),
            cursor: None,
            display_watch: agent::subscribe_display(),
            last_dims: (snap.width, snap.height, snap.rotation),
            started_video: None,
            last_agent_restarts: agent::status_snapshot().restarts,
            last_keyframe_req: None,
        })
    }

    /// 在 `next()` 取帧前由采集线程调用，避免 `Desktop` 等第一帧、`Encoder` 又等第一帧才启动编码的死锁。
    pub(crate) fn ensure_video_started(
        &mut self,
        codec: crate::media::encoding::Codec,
        size: (u32, u32),
        fps: u32,
        bitrate: u32,
        proj_orientation: u8,
        keyframe_due: bool,
    ) -> Result<()> {
        if !agent::is_connected() {
            return Ok(());
        }
        let codec_id = match codec {
            crate::media::encoding::Codec::H265 => 2u8,
            _ => 1u8,
        };
        let safe_fps = fps.clamp(15, 120);
        let safe_bitrate = bitrate.clamp(200_000, 30_000_000);
        let orient = proj_orientation & 3;
        let restarts = agent::status_snapshot().restarts;
        let key = (codec_id, size.0, size.1, safe_fps, orient);
        if self.started_video != Some(key) || self.last_agent_restarts != restarts {
            agent::start_video(
                codec_id,
                size.0 as i32,
                size.1 as i32,
                safe_fps as i32,
                safe_bitrate as i32,
                orient,
            )?;
            self.started_video = Some(key);
            self.last_agent_restarts = restarts;
            self.last_keyframe_req = None;
            tracing::info!(
                codec_id,
                width = size.0,
                height = size.1,
                fps = safe_fps,
                bitrate = safe_bitrate,
                proj_rotation = u16::from(orient) * 90,
                "已启动 Android 视频编码"
            );
        } else if keyframe_due
            && self
                .last_keyframe_req
                .is_none_or(|t| t.elapsed() >= Duration::from_millis(250))
        {
            let _ = agent::request_keyframe();
            self.last_keyframe_req = Some(Instant::now());
        }
        Ok(())
    }

    pub fn backend_name(&self) -> &'static str {
        "Android SurfaceControl"
    }

    pub fn hdr_available(&self) -> bool {
        false
    }

    pub fn hardware_active(&self) -> bool {
        false
    }

    pub fn hardware_images(&mut self, _enabled: bool) {}

    pub fn raw_desc(&self) -> Option<(u32, u32, u32)> {
        None
    }

    pub fn waiting(&self) -> Option<&'static str> {
        if !agent::is_connected() {
            Some("等待 Android 采集代理连接")
        } else {
            None
        }
    }

    pub fn next(
        &mut self,
        wait_ms: u32,
        _quality: i32,
        _cursor_capture: bool,
        _hdr: bool,
        _maximum: (u32, u32),
        _mask: Option<&crate::features::host::assist::WindowProtection>,
    ) -> Result<Option<Frame>> {
        self.available = agent::is_connected();
        if self.display_watch.has_changed().unwrap_or(false) {
            let snap = *self.display_watch.borrow_and_update();
            let dims = (snap.width, snap.height, snap.rotation);
            if dims != self.last_dims {
                self.last_dims = dims;
                self.screen.width = snap.width;
                self.screen.height = snap.height;
                self.screen.fps = snap.fps;
                self.generation = self.generation.wrapping_add(1);
                self.started_video = None;
                tracing::info!(?dims, gen = self.generation, "Android 屏幕尺寸/旋转变化");
                return Ok(None);
            }
        }
        let Some(pkt) = agent::next_video_packet(Duration::from_millis(u64::from(wait_ms.max(5)))) else {
            return Ok(None);
        };
        Ok(Some(Frame {
            width: pkt.width,
            height: pkt.height,
            captured: pkt.received_at,
            is_new: true,
            hdr_metadata: None,
            image: Image::Encoded(pkt),
        }))
    }
}

impl Drop for Desktop {
    fn drop(&mut self) {
        let _ = agent::stop_video();
    }
}
