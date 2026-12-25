//! Android 硬件编码桥接：能力查询直接读取 Java Agent 的 `MediaCodecList`，
//! 码流已由 Agent 侧 MediaCodec Surface 零拷贝产出，这里只负责启停、动态码控与关键帧请求。
use super::agent;
use super::capture::{Desktop, Device, Image};
use crate::media::encoding::{Backend, Capability, Codec, Color, Format, Rate};
use anyhow::{Result, bail};
use std::sync::atomic::AtomicBool;
use std::time::Instant;

pub(crate) use crate::media::encoding::{Encoded, FrameTiming};

pub(crate) fn probe(
    _desktop: &mut Desktop,
    _is_active: impl Fn() -> bool,
) -> Result<Vec<Capability>> {
    let snap = agent::display();
    let max_edge = snap.width.max(snap.height).max(1920);
    let mut caps = Vec::new();
    // 优先上报 HEVC/H.264 硬件编码；使用 Backend::Intel（codec_impl=2, hardware）以兼容官方控端。
    if (snap.hw_caps & agent::CAP_HEVC_HW) != 0 {
        caps.push(Capability {
            adapter: 0,
            backend: Backend::Intel,
            format: Format {
                codec: Codec::H265,
                chroma: 1,
                depth: 8,
            },
            maximum: (max_edge, max_edge),
        });
    }
    caps.push(Capability {
        adapter: 0,
        backend: Backend::Intel,
        format: Format {
            codec: Codec::H264,
            chroma: 1,
            depth: 8,
        },
        maximum: (max_edge, max_edge),
    });
    Ok(caps)
}

pub(crate) struct Runtime;
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub(crate) struct SwitchCandidate(pub String);
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub(crate) struct ReconfigureRequired(pub String);

impl Runtime {
    pub(crate) fn new() -> Result<Self> {
        Ok(Self)
    }
    pub(crate) fn with_gpu_compatibility(_compatible: bool) -> Result<Self> {
        Self::new()
    }
    pub(crate) fn begin_gpu_work(&mut self, _compatible: bool) {}
    pub(crate) fn end_gpu_work(&mut self) {}
}

pub(crate) struct Encoder {
    backend: Backend,
    format: Format,
    size: (u32, u32),
    color: Color,
    last_bitrate: u32,
    last_fps: u32,
}

impl Encoder {
    pub(crate) fn hardware_format(
        backend: Backend,
        _device: &Device,
        size: (u32, u32),
        format: Format,
        rate: Rate,
        color: Color,
    ) -> Result<Self> {
        let codec_id = match format.codec {
            Codec::H265 => 2u8,
            Codec::H264 => 1u8,
            Codec::Av1 => bail!("Android 被控端暂不支持 AV1 硬件编码"),
        };
        let target_bps = rate.target.clamp(200_000, 30_000_000);
        agent::start_video(
            codec_id,
            size.0 as i32,
            size.1 as i32,
            rate.fps.clamp(15, 120) as i32,
            target_bps as i32,
        )?;
        Ok(Self {
            backend,
            format,
            size,
            color,
            last_bitrate: target_bps,
            last_fps: rate.fps,
        })
    }

    pub(crate) fn hardware_images(_backend: Backend) -> bool {
        false
    }

    pub(crate) fn hardware_format_from_frame(
        backend: Backend,
        device: &Device,
        size: (u32, u32),
        format: Format,
        rate: Rate,
        color: Color,
        _image: &Image,
    ) -> Result<Self> {
        Self::hardware_format(backend, device, size, format, rate, color)
    }

    pub(crate) fn software_format(
        device: &Device,
        size: (u32, u32),
        format: Format,
        rate: Rate,
    ) -> Result<Self> {
        Self::hardware_format(Backend::Intel, device, size, format, rate, Color::Sdr)
    }

    pub(crate) fn implementation(&self) -> i32 {
        self.backend.implementation()
    }

    pub(crate) fn maximum_size(&self) -> (u32, u32) {
        (3840, 3840)
    }

    pub(crate) fn path(&self) -> &'static str {
        "android-surface"
    }

    pub(crate) fn reconfigure_stream(
        &mut self,
        _device: &Device,
        size: (u32, u32),
        format: Format,
        rate: Rate,
        color: Color,
    ) -> Result<bool> {
        if size == self.size && format == self.format && rate.fps == self.last_fps {
            self.color = color;
            return Ok(true);
        }
        Ok(false)
    }

    pub(crate) fn configure_rate(&mut self, rate: Rate, _cancel: &AtomicBool) -> Result<bool> {
        let clamped = rate.target.clamp(200_000, 30_000_000);
        // 码率变化超过 5% 才发 IPC 更新，减少 Binder/MediaCodec 参数抖动。
        let diff = clamped.abs_diff(self.last_bitrate);
        if diff.saturating_mul(20) >= self.last_bitrate.max(1) {
            self.last_bitrate = clamped;
            let _ = agent::set_bitrate(clamped as i32);
        }
        Ok(false)
    }

    pub(crate) fn encode_cancellable(
        &mut self,
        image: &Image,
        timestamp_100ns: i64,
        keyframe: bool,
        _cancel: &AtomicBool,
    ) -> Result<Vec<Encoded>> {
        if keyframe {
            let _ = agent::request_keyframe();
        }
        let Image::Encoded(pkt) = image;
        let format = if pkt.codec == 2 {
            Format {
                codec: Codec::H265,
                chroma: 1,
                depth: 8,
            }
        } else {
            Format::AVC
        };
        let now = Instant::now();
        Ok(vec![Encoded {
            data: pkt.data.as_ref().clone(),
            keyframe: pkt.keyframe,
            timestamp_100ns,
            is_new: true,
            timing: Some(FrameTiming {
                captured: pkt.received_at,
                encode_started: pkt.received_at,
                encode_finished: now,
            }),
            format,
            color: self.color.space(None),
        }])
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        let _ = agent::stop_video();
    }
}
