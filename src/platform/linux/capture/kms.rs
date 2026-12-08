//! DRM/KMS 屏幕采集后端：当合成器不提供 `zwlr_screencopy`、屏幕锁屏或其它前端采集
//! 失效时，直接从内核 CRTC 主平面导出正在扫描输出的 DMA-BUF。
//!
//! - 正常桌面运行在普通用户权限下，通过 `openuuyc-kms` 辅助服务经 `SCM_RIGHTS` 获取
//!   DMA-BUF 文件描述符；若当前进程自身已具有 `CAP_SYS_ADMIN`，则直接进程内抓取。
//! - 在支持 VA-API（AMD / Intel）的机器上，KMS 导出的线性或 tiled/DCC DMA-BUF 均可
//!   直接进入零拷贝硬编路径；需要系统内存像素时，线性缓冲经 `mmap` 读取，tiled 缓冲
//!   由 VA-API VPP 在 GPU 上解包缩放到目标尺寸。
use super::{Picture, Screen, dmabuf, wlr_screencopy};
use crate::platform::linux::{display::topology, ffmpeg, vaapi};
use anyhow::{Result, bail, ensure};
use openuuyc_kms::client::Client;
use openuuyc_kms::drm::{DirectGrabber, ExportOutcome, ExportedFrame, has_cap_sys_admin};
use std::sync::Arc;
use std::time::{Duration, Instant};
use wayland_client::protocol::wl_output::Transform;

/// 非 Wayland（如 Xorg 单缓冲场景）下同一 `fb_id` 强制重读的间隔，避免遗漏前端缓冲就地绘制。
const SINGLE_BUFFER_REGRAB: Duration = Duration::from_millis(33);
const UNCHANGED_POLL_PAUSE: Duration = Duration::from_millis(6);

enum Transport {
    Direct(DirectGrabber),
    Helper(Client),
}

impl Transport {
    fn open() -> Result<Self> {
        if has_cap_sys_admin() {
            return Ok(Self::Direct(DirectGrabber::open()?));
        }
        Ok(Self::Helper(Client::connect()?))
    }

    fn grab(&mut self, connector: &str, last_fb_id: Option<u32>) -> Result<ExportOutcome> {
        match self {
            Self::Direct(grabber) => grabber.grab(connector, last_fb_id),
            Self::Helper(client) => client.grab(connector, last_fb_id),
        }
    }
}

/// 探测本机当前能否启用 KMS 采集（不会触发屏幕共享弹窗，也不会导出任何显存句柄）。
pub(super) fn available() -> bool {
    if has_cap_sys_admin() {
        return openuuyc_kms::enumerate_outputs()
            .is_ok_and(|outputs| outputs.iter().any(|output| output.crtc_id != 0));
    }
    openuuyc_kms::ping().is_ok_and(|cards| cards > 0)
}

pub(super) struct Grab {
    connector: String,
    transport: Transport,
    hardware: bool,
    last_fb_id: Option<u32>,
    last_delivered: Instant,
    raw_size: (u32, u32),
    transform: Transform,
    initial: Option<Arc<dmabuf::Buffer>>,
    downloader: Option<ffmpeg::drm::Downloader>,
}

impl Grab {
    pub fn open(screen: &Screen) -> Result<Self> {
        let connector = screen
            .identity
            .as_deref()
            .map(topology::output_name)
            .filter(|name| !name.is_empty())
            .unwrap_or(&screen.device_name)
            .to_owned();
        ensure!(!connector.is_empty(), "所选显示器没有 DRM 连接器名称");
        let mut transport = Transport::open()?;
        let outcome = transport.grab(&connector, None)?;
        let ExportOutcome::Frame(frame) = outcome else {
            bail!("KMS 首次探针未返回缓冲帧");
        };
        let fb_id = frame.fb_id;
        let transform = transform_of(frame.rotation);
        let raw_size = (frame.width, frame.height);
        let buffer = Arc::new(frame_into_buffer(frame)?);
        // 明确带有非线性的硬件 modifier（且不是未设 modifier 的 INVALID），而本机又
        // 没有 VA-API 解包设备（如 NVIDIA 专有驱动），现在就报错让选路逻辑平滑退回
        // Portal，而不是等到第一帧读回失败把会话拉死。
        if !buffer.is_linear()
            && buffer.modifier() != dmabuf::DRM_MOD_INVALID
            && vaapi::hardware_backend().is_none()
        {
            bail!(
                "DRM/KMS 画面带硬件修饰符 {:#x}，且当前 GPU 没有可用的 VA-API 解包路径",
                buffer.modifier()
            );
        }
        tracing::info!(
            connector = %connector,
            raw_size = ?raw_size,
            format = format_args!("{:#010x}", buffer.format),
            modifier = format_args!("{:#018x}", buffer.modifier()),
            ?transform,
            "host DRM/KMS output selected"
        );
        Ok(Self {
            connector,
            transport,
            hardware: false,
            last_fb_id: Some(fb_id),
            last_delivered: Instant::now(),
            raw_size,
            transform,
            initial: Some(buffer),
            downloader: None,
        })
    }

    pub fn name(&self) -> &'static str {
        "DRM/KMS"
    }

    pub fn hardware(&self) -> bool {
        self.hardware
    }

    pub fn transform(&self) -> Transform {
        self.transform
    }

    pub fn displayed_size(&self) -> (u32, u32) {
        match self.transform {
            Transform::_90 | Transform::_270 | Transform::Flipped90 | Transform::Flipped270 => {
                (self.raw_size.1, self.raw_size.0)
            }
            _ => self.raw_size,
        }
    }

    pub fn set_hardware(&mut self, enabled: bool) -> bool {
        if enabled
            && (vaapi::hardware_backend().is_none()
                || super::rotation_of(self.transform).is_none())
        {
            return false;
        }
        if !enabled {
            self.hardware = false;
            return false;
        }
        self.hardware = true;
        true
    }

    pub fn next_hardware(&mut self, timeout: Duration) -> Result<Option<Arc<dmabuf::Buffer>>> {
        if let Some(buffer) = self.initial.take() {
            self.last_delivered = Instant::now();
            return Ok(Some(buffer));
        }
        let deadline = Instant::now() + timeout;
        loop {
            let force_regrab = !super::wayland_session()
                && self.last_delivered.elapsed() >= SINGLE_BUFFER_REGRAB;
            let probe_id = if force_regrab { None } else { self.last_fb_id };
            match self.transport.grab(&self.connector, probe_id)? {
                ExportOutcome::Frame(frame) => {
                    let fb_id = frame.fb_id;
                    let transform = transform_of(frame.rotation);
                    let raw_size = (frame.width, frame.height);
                    let buffer = Arc::new(frame_into_buffer(frame)?);
                    self.last_fb_id = Some(fb_id);
                    self.raw_size = raw_size;
                    self.transform = transform;
                    self.last_delivered = Instant::now();
                    return Ok(Some(buffer));
                }
                ExportOutcome::Unchanged(fb_id) => {
                    self.last_fb_id = Some(fb_id);
                }
            }
            let now = Instant::now();
            if now >= deadline {
                return Ok(None);
            }
            std::thread::sleep((deadline - now).min(UNCHANGED_POLL_PAUSE));
        }
    }

    pub fn next(&mut self, timeout: Duration, target_size: (u32, u32)) -> Result<Option<Picture>> {
        let Some(buffer) = self.next_hardware(timeout)? else {
            return Ok(None);
        };
        if !buffer.is_linear()
            && let Some(rotation) = super::rotation_of(self.transform)
            && vaapi::hardware_backend().is_some()
        {
            let target = (target_size.0.max(2), target_size.1.max(2));
            let need_rebuild = self
                .downloader
                .as_ref()
                .is_none_or(|d| !d.matches(&buffer, rotation, target));
            if need_rebuild {
                self.downloader = None;
                let node = dmabuf::card_path_or_render()?;
                if let Ok(downloader) =
                    ffmpeg::drm::Downloader::new(&node, &buffer, rotation, target)
                {
                    self.downloader = Some(downloader);
                }
            }
            if let Some(downloader) = self.downloader.as_mut()
                && let Ok(pixels) = downloader.download(&buffer)
            {
                return Ok(Some(Picture {
                    width: target.0,
                    height: target.1,
                    pixels,
                }));
            }
            self.downloader = None;
        }
        let raw = buffer.read_back_bgra()?;
        let (pixels, width, height) =
            wlr_screencopy::orient(raw, buffer.width, buffer.height, self.transform);
        Ok(Some(Picture {
            width,
            height,
            pixels,
        }))
    }
}

fn frame_into_buffer(frame: ExportedFrame) -> Result<dmabuf::Buffer> {
    let modifier = frame.modifier;
    let objects = frame
        .objects
        .into_iter()
        .map(|(fd, size)| dmabuf::Object { fd, size, modifier })
        .collect();
    let planes = frame
        .planes
        .into_iter()
        .map(|plane| dmabuf::Plane {
            object_index: plane.object_index,
            offset: plane.offset,
            pitch: plane.pitch,
        })
        .collect();
    Ok(dmabuf::Buffer::import_kms(
        frame.width,
        frame.height,
        frame.format,
        objects,
        planes,
    ))
}

/// 将内核 DRM plane 的 `rotation` 位掩码映射到 `wl_output::Transform`。
fn transform_of(rotation: u64) -> Transform {
    let reflect_x = rotation & (1 << 4) != 0;
    let angle = rotation & 0x0f;
    match (reflect_x, angle) {
        (false, 2) => Transform::_90,
        (false, 4) => Transform::_180,
        (false, 8) => Transform::_270,
        (true, 1) => Transform::Flipped,
        (true, 2) => Transform::Flipped90,
        (true, 4) => Transform::Flipped180,
        (true, 8) => Transform::Flipped270,
        _ => Transform::Normal,
    }
}

#[cfg(test)]
mod tests {
    use super::transform_of;
    use wayland_client::protocol::wl_output::Transform;

    #[test]
    fn maps_drm_plane_rotation_bitmask() {
        assert_eq!(transform_of(1), Transform::Normal);
        assert_eq!(transform_of(2), Transform::_90);
        assert_eq!(transform_of(4), Transform::_180);
        assert_eq!(transform_of(8), Transform::_270);
        assert_eq!(transform_of(1 | 16), Transform::Flipped);
        assert_eq!(transform_of(2 | 16), Transform::Flipped90);
    }

    /// 实机 DRM/KMS 抓取探针：需要开启 `openuuyc-kms.socket` 或在有 `CAP_SYS_ADMIN` 下运行。
    /// `OPENUUYC_CAPTURE=kms cargo test --lib kms_captures_a_frame -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn kms_captures_a_frame() {
        let screens = super::super::screens().unwrap();
        let mut grab = super::Grab::open(&screens[0]).unwrap();
        let picture = grab
            .next(
                std::time::Duration::from_millis(500),
                (screens[0].width.min(1280), screens[0].height.min(720)),
            )
            .unwrap()
            .expect("KMS 未返回画面帧");
        assert!(!picture.pixels.is_empty());
        println!(
            "KMS 抓帧成功：{} {}x{} ({} 字节)",
            screens[0].device_name,
            picture.width,
            picture.height,
            picture.pixels.len()
        );
    }
}
