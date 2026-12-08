//! 纯 Rust 的 Linux DRM/KMS ioctl 封装，不依赖外部 `libdrm.so`。
//!
//! 两个职责：
//! 1. [`enumerate_outputs`]：不需要特权，跨所有 `/dev/dri/card*` 枚举显示器连接器与模式，
//!    供无 `DISPLAY` 的纯 Wayland 登录界面或无头 KMS 场景构筑显示拓扑。
//! 2. [`DirectGrabber`] / [`CardSession`]：按连接器名抓取当前 CRTC 上主平面的
//!    framebuffer，在 `fb_id` 变化时导出 PRIME DMA-BUF 文件描述符及 modifier/plane 元数据。
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::Path;

const DRM_DISPLAY_MODE_LEN: usize = 32;
const DRM_PROP_NAME_LEN: usize = 32;
const DRM_CLIENT_CAP_UNIVERSAL_PLANES: u64 = 2;
const DRM_MODE_OBJECT_PLANE: u32 = 0xeeee_eeee;
const DRM_MODE_FB_MODIFIERS: u32 = 1 << 1;
const DRM_PLANE_TYPE_PRIMARY: u64 = 1;
const DRM_MODE_CONNECTED: u32 = 1;
const DRM_MODE_CONNECTOR_WRITEBACK: u32 = 18;
const DRM_CLOEXEC: u32 = libc::O_CLOEXEC as u32;
const DRM_RDWR: u32 = libc::O_RDWR as u32;
const CAP_SYS_ADMIN_BIT: u32 = 21;

pub const DRM_FORMAT_MOD_LINEAR: u64 = 0;
pub const DRM_FORMAT_MOD_INVALID: u64 = 0x00ff_ffff_ffff_ffff;

/// `ioctl` 编号构造，对应内核 `asm-generic/ioctl.h`。
const fn ioc(dir: u64, nr: u64, size: usize) -> libc::c_ulong {
    ((dir << 30) | ((size as u64) << 16) | ((b'd' as u64) << 8) | nr) as libc::c_ulong
}
const fn iow<T>(nr: u64) -> libc::c_ulong {
    ioc(1, nr, size_of::<T>())
}
const fn iowr<T>(nr: u64) -> libc::c_ulong {
    ioc(3, nr, size_of::<T>())
}

const DRM_IOCTL_GEM_CLOSE: libc::c_ulong = iow::<DrmGemClose>(0x09);
const DRM_IOCTL_SET_CLIENT_CAP: libc::c_ulong = iow::<DrmSetClientCap>(0x0d);
const DRM_IOCTL_PRIME_HANDLE_TO_FD: libc::c_ulong = iowr::<DrmPrimeHandle>(0x2d);
const DRM_IOCTL_MODE_GETRESOURCES: libc::c_ulong = iowr::<DrmModeCardRes>(0xa0);
const DRM_IOCTL_MODE_GETCRTC: libc::c_ulong = iowr::<DrmModeCrtc>(0xa1);
const DRM_IOCTL_MODE_GETENCODER: libc::c_ulong = iowr::<DrmModeGetEncoder>(0xa6);
const DRM_IOCTL_MODE_GETCONNECTOR: libc::c_ulong = iowr::<DrmModeGetConnector>(0xa7);
const DRM_IOCTL_MODE_GETPROPERTY: libc::c_ulong = iowr::<DrmModeGetProperty>(0xaa);
const DRM_IOCTL_MODE_GETFB: libc::c_ulong = iowr::<DrmModeFbCmd>(0xad);
const DRM_IOCTL_MODE_GETPLANERESOURCES: libc::c_ulong = iowr::<DrmModeGetPlaneRes>(0xb5);
const DRM_IOCTL_MODE_GETPLANE: libc::c_ulong = iowr::<DrmModeGetPlane>(0xb6);
const DRM_IOCTL_MODE_OBJ_GETPROPERTIES: libc::c_ulong = iowr::<DrmModeObjGetProperties>(0xb9);
const DRM_IOCTL_MODE_GETFB2: libc::c_ulong = iowr::<DrmModeFbCmd2>(0xce);

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct DrmGemClose {
    handle: u32,
    pad: u32,
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct DrmSetClientCap {
    capability: u64,
    value: u64,
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct DrmPrimeHandle {
    handle: u32,
    flags: u32,
    fd: i32,
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct DrmModeModeInfo {
    clock: u32,
    hdisplay: u16,
    hsync_start: u16,
    hsync_end: u16,
    htotal: u16,
    hskew: u16,
    vdisplay: u16,
    vsync_start: u16,
    vsync_end: u16,
    vtotal: u16,
    vscan: u16,
    vrefresh: u32,
    flags: u32,
    kind: u32,
    name: [u8; DRM_DISPLAY_MODE_LEN],
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct DrmModeCardRes {
    fb_id_ptr: u64,
    crtc_id_ptr: u64,
    connector_id_ptr: u64,
    encoder_id_ptr: u64,
    count_fbs: u32,
    count_crtcs: u32,
    count_connectors: u32,
    count_encoders: u32,
    min_width: u32,
    max_width: u32,
    min_height: u32,
    max_height: u32,
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct DrmModeCrtc {
    set_connectors_ptr: u64,
    count_connectors: u32,
    crtc_id: u32,
    fb_id: u32,
    x: u32,
    y: u32,
    gamma_size: u32,
    mode_valid: u32,
    mode: DrmModeModeInfo,
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct DrmModeGetEncoder {
    encoder_id: u32,
    encoder_type: u32,
    crtc_id: u32,
    possible_crtcs: u32,
    possible_clones: u32,
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct DrmModeGetConnector {
    encoders_ptr: u64,
    modes_ptr: u64,
    props_ptr: u64,
    prop_values_ptr: u64,
    count_modes: u32,
    count_props: u32,
    count_encoders: u32,
    encoder_id: u32,
    connector_id: u32,
    connector_type: u32,
    connector_type_id: u32,
    connection: u32,
    mm_width: u32,
    mm_height: u32,
    subpixel: u32,
    pad: u32,
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct DrmModeGetPlaneRes {
    plane_id_ptr: u64,
    count_planes: u32,
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct DrmModeGetPlane {
    plane_id: u32,
    crtc_id: u32,
    fb_id: u32,
    possible_crtcs: u32,
    gamma_size: u32,
    count_format_types: u32,
    format_type_ptr: u64,
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct DrmModeFbCmd {
    fb_id: u32,
    width: u32,
    height: u32,
    pitch: u32,
    bpp: u32,
    depth: u32,
    handle: u32,
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct DrmModeFbCmd2 {
    fb_id: u32,
    width: u32,
    height: u32,
    pixel_format: u32,
    flags: u32,
    handles: [u32; 4],
    pitches: [u32; 4],
    offsets: [u32; 4],
    modifier: [u64; 4],
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct DrmModeObjGetProperties {
    props_ptr: u64,
    prop_values_ptr: u64,
    count_props: u32,
    obj_id: u32,
    obj_type: u32,
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct DrmModeGetProperty {
    values_ptr: u64,
    enum_blob_ptr: u64,
    prop_id: u32,
    flags: u32,
    name: [u8; DRM_PROP_NAME_LEN],
    count_values: u32,
    count_enum_blobs: u32,
}

/// 缺少 `CAP_SYS_ADMIN` 或驱动拒绝导出 framebuffer 句柄。
#[derive(Debug)]
pub struct NoPermission(pub String);

impl std::fmt::Display for NoPermission {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}
impl std::error::Error for NoPermission {}

/// 单个平面的偏移与跨距信息。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlaneMeta {
    pub object_index: usize,
    pub offset: u32,
    pub pitch: u32,
}

/// 从 KMS 主平面导出的一帧显存缓冲。
#[derive(Debug)]
pub struct ExportedFrame {
    pub fb_id: u32,
    pub width: u32,
    pub height: u32,
    pub format: u32,
    pub modifier: u64,
    pub rotation: u64,
    pub objects: Vec<(OwnedFd, u64)>,
    pub planes: Vec<PlaneMeta>,
}

/// 抓取结果：新帧，或者 `fb_id` 与上一帧相同、没有翻页变化。
#[derive(Debug)]
pub enum ExportOutcome {
    Frame(ExportedFrame),
    Unchanged(u32),
}

/// DRM 模式信息，与拓扑枚举对齐。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DrmMode {
    pub width: u32,
    pub height: u32,
    pub hz: u32,
}

/// 无特权枚举得到的单路 DRM 连接器信息。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectorInfo {
    pub card: String,
    pub connector_id: u32,
    pub name: String,
    pub connected: bool,
    pub crtc_id: u32,
    pub crtc_index: Option<usize>,
    pub width: u32,
    pub height: u32,
    pub x: i32,
    pub y: i32,
    pub hz: Option<u32>,
    pub modes: Vec<DrmMode>,
}

/// 内核 `drm_connector_type` 到人类和 X11/Wayland 通用的连接器前缀映射。
pub fn connector_name(connector_type: u32, type_id: u32) -> String {
    let prefix = match connector_type {
        1 => "VGA",
        2 => "DVI-I",
        3 => "DVI-D",
        4 => "DVI-A",
        5 => "Composite",
        6 => "SVIDEO",
        7 => "LVDS",
        8 => "Component",
        9 => "9PinDIN",
        10 => "DP",
        11 => "HDMI-A",
        12 => "HDMI-B",
        13 => "TV",
        14 => "eDP",
        15 => "Virtual",
        16 => "DSI",
        17 => "DPI",
        18 => "Writeback",
        19 => "SPI",
        20 => "USB",
        _ => "Unknown",
    };
    format!("{prefix}-{type_id}")
}

/// 当前进程有效能力集中是否带有 `CAP_SYS_ADMIN`。
pub fn has_cap_sys_admin() -> bool {
    let Ok(status) = std::fs::read_to_string("/proc/self/status") else {
        return false;
    };
    status
        .lines()
        .find_map(|line| line.strip_prefix("CapEff:"))
        .and_then(|value| u64::from_str_radix(value.trim(), 16).ok())
        .is_some_and(|cap| (cap & (1u64 << CAP_SYS_ADMIN_BIT)) != 0)
}

/// 按卡号升序枚举本机全部 `/dev/dri/card*` 节点。
pub fn card_paths() -> Result<Vec<String>> {
    let mut cards: Vec<(u32, String)> = Vec::new();
    for entry in std::fs::read_dir("/dev/dri")
        .context("读取 /dev/dri 失败")?
        .flatten()
    {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(suffix) = name.strip_prefix("card") else {
            continue;
        };
        if suffix.is_empty() || !suffix.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let Ok(number) = suffix.parse::<u32>() else {
            continue;
        };
        cards.push((number, format!("/dev/dri/{name}")));
    }
    cards.sort_by_key(|(number, _)| *number);
    Ok(cards.into_iter().map(|(_, path)| path).collect())
}

fn open_card(path: &str, read_write_preferred: bool) -> Result<File> {
    if read_write_preferred
        && let Ok(file) = OpenOptions::new().read(true).write(true).open(path)
    {
        return Ok(file);
    }
    OpenOptions::new()
        .read(true)
        .open(path)
        .with_context(|| format!("打开 DRM 设备 {path} 失败"))
}

/// 重试被信号打断的 `drmIoctl` 调用，与 `libdrm` 的 `drmIoctl()` 语义一致。
fn drm_ioctl<T>(fd: i32, request: libc::c_ulong, arg: &mut T) -> std::io::Result<()> {
    loop {
        // SAFETY: `fd` 为打开的 DRM 设备节点，`arg` 与 `request` 对应的内核结构体布局一致。
        let ret = unsafe { libc::ioctl(fd, request, std::ptr::from_mut(arg)) };
        if ret >= 0 {
            return Ok(());
        }
        let error = std::io::Error::last_os_error();
        if matches!(
            error.raw_os_error(),
            Some(libc::EINTR) | Some(libc::EAGAIN)
        ) {
            continue;
        }
        return Err(error);
    }
}

struct Resources {
    crtcs: Vec<u32>,
    connectors: Vec<u32>,
}

fn get_resources(fd: i32) -> Result<Resources> {
    for _ in 0..4 {
        let mut res = DrmModeCardRes::default();
        drm_ioctl(fd, DRM_IOCTL_MODE_GETRESOURCES, &mut res).context("读取 DRM 资源计数失败")?;
        let mut crtcs = vec![0u32; res.count_crtcs as usize];
        let mut connectors = vec![0u32; res.count_connectors as usize];
        let mut encoders = vec![0u32; res.count_encoders as usize];
        if !crtcs.is_empty() {
            res.crtc_id_ptr = crtcs.as_mut_ptr() as u64;
        }
        if !connectors.is_empty() {
            res.connector_id_ptr = connectors.as_mut_ptr() as u64;
        }
        if !encoders.is_empty() {
            res.encoder_id_ptr = encoders.as_mut_ptr() as u64;
        }
        res.count_fbs = 0;
        drm_ioctl(fd, DRM_IOCTL_MODE_GETRESOURCES, &mut res).context("读取 DRM 资源列表失败")?;
        if (res.count_crtcs as usize) <= crtcs.len()
            && (res.count_connectors as usize) <= connectors.len()
        {
            crtcs.truncate(res.count_crtcs as usize);
            connectors.truncate(res.count_connectors as usize);
            return Ok(Resources { crtcs, connectors });
        }
    }
    bail!("DRM 资源在读取过程中持续变化")
}

/// 等价于 `drmModeGetConnectorCurrent`：先给一个占位的 mode 槽位，避免触发缓慢的 DDC/EDID 重探测。
fn get_connector_current(
    fd: i32,
    connector_id: u32,
    with_modes: bool,
) -> Result<(DrmModeGetConnector, Vec<DrmModeModeInfo>)> {
    let mut modes = vec![DrmModeModeInfo::default(); 1];
    let mut conn = DrmModeGetConnector {
        connector_id,
        count_modes: 1,
        modes_ptr: modes.as_mut_ptr() as u64,
        ..Default::default()
    };
    drm_ioctl(fd, DRM_IOCTL_MODE_GETCONNECTOR, &mut conn)
        .with_context(|| format!("读取连接器 {connector_id} 失败"))?;
    let total_modes = conn.count_modes as usize;
    if with_modes && total_modes > 1 {
        modes.resize(total_modes, DrmModeModeInfo::default());
        conn.modes_ptr = modes.as_mut_ptr() as u64;
        conn.encoders_ptr = 0;
        conn.props_ptr = 0;
        conn.prop_values_ptr = 0;
        conn.count_encoders = 0;
        conn.count_props = 0;
        drm_ioctl(fd, DRM_IOCTL_MODE_GETCONNECTOR, &mut conn)
            .with_context(|| format!("读取连接器 {connector_id} 模式列表失败"))?;
        modes.truncate((conn.count_modes as usize).min(modes.len()));
    } else if total_modes == 0 {
        modes.clear();
    } else {
        modes.truncate(1);
    }
    Ok((conn, modes))
}

fn get_encoder(fd: i32, encoder_id: u32) -> Result<DrmModeGetEncoder> {
    let mut encoder = DrmModeGetEncoder {
        encoder_id,
        ..Default::default()
    };
    drm_ioctl(fd, DRM_IOCTL_MODE_GETENCODER, &mut encoder)
        .with_context(|| format!("读取编码器 {encoder_id} 失败"))?;
    Ok(encoder)
}

fn get_crtc(fd: i32, crtc_id: u32) -> Result<DrmModeCrtc> {
    let mut crtc = DrmModeCrtc {
        crtc_id,
        ..Default::default()
    };
    drm_ioctl(fd, DRM_IOCTL_MODE_GETCRTC, &mut crtc)
        .with_context(|| format!("读取 CRTC {crtc_id} 失败"))?;
    Ok(crtc)
}

fn mode_hz(mode: &DrmModeModeInfo) -> Option<u32> {
    if mode.htotal > 0 && mode.vtotal > 0 && mode.clock > 0 {
        let mut den = u64::from(mode.htotal) * u64::from(mode.vtotal);
        // DRM_MODE_FLAG_DBLSCAN = 1 << 5, DRM_MODE_FLAG_INTERLACE = 1 << 4
        if mode.flags & (1 << 5) != 0 {
            den *= 2;
        }
        let mut num = u64::from(mode.clock) * 1000;
        if mode.flags & (1 << 4) != 0 {
            num *= 2;
        }
        let hz = ((num as f64) / (den as f64)).round() as u32;
        if hz > 0 {
            return Some(hz);
        }
    }
    (mode.vrefresh > 0).then_some(mode.vrefresh)
}

/// 跨全部 DRM 卡枚举显示器连接器（不需要 `CAP_SYS_ADMIN`）。
pub fn enumerate_outputs() -> Result<Vec<ConnectorInfo>> {
    let cards = card_paths()?;
    ensure!(!cards.is_empty(), "没有找到任何 /dev/dri/card* 设备");
    let mut result = Vec::new();
    for card in cards {
        let Ok(file) = open_card(&card, false) else {
            continue;
        };
        let fd = file.as_raw_fd();
        let Ok(resources) = get_resources(fd) else {
            continue;
        };
        for connector_id in resources.connectors {
            let Ok((conn, raw_modes)) = get_connector_current(fd, connector_id, true) else {
                continue;
            };
            if conn.connector_type == DRM_MODE_CONNECTOR_WRITEBACK {
                continue;
            }
            let name = connector_name(conn.connector_type, conn.connector_type_id);
            let connected = conn.connection == DRM_MODE_CONNECTED;
            let mut crtc_id = 0u32;
            let mut crtc_index = None;
            let mut width = 0u32;
            let mut height = 0u32;
            let mut x = 0i32;
            let mut y = 0i32;
            let mut hz = None;
            if conn.encoder_id != 0
                && let Ok(enc) = get_encoder(fd, conn.encoder_id)
                && enc.crtc_id != 0
            {
                crtc_id = enc.crtc_id;
                crtc_index = resources.crtcs.iter().position(|&id| id == crtc_id);
                if let Ok(crtc) = get_crtc(fd, crtc_id)
                    && crtc.mode_valid != 0
                    && crtc.mode.hdisplay > 0
                    && crtc.mode.vdisplay > 0
                {
                    width = u32::from(crtc.mode.hdisplay);
                    height = u32::from(crtc.mode.vdisplay);
                    x = crtc.x as i32;
                    y = crtc.y as i32;
                    hz = mode_hz(&crtc.mode);
                }
            }
            let mut modes: Vec<DrmMode> = raw_modes
                .iter()
                // 跳过隔行模式（DRM_MODE_FLAG_INTERLACE = 1 << 4）
                .filter(|mode| mode.flags & (1 << 4) == 0 && mode.hdisplay > 0 && mode.vdisplay > 0)
                .map(|mode| DrmMode {
                    width: u32::from(mode.hdisplay),
                    height: u32::from(mode.vdisplay),
                    hz: mode_hz(mode).unwrap_or(60),
                })
                .collect();
            modes.sort_by(|a, b| (b.width, b.height, b.hz).cmp(&(a.width, a.height, a.hz)));
            modes.dedup_by(|a, b| (a.width, a.height) == (b.width, b.height));
            result.push(ConnectorInfo {
                card: card.clone(),
                connector_id,
                name,
                connected,
                crtc_id,
                crtc_index,
                width,
                height,
                x,
                y,
                hz,
                modes,
            });
        }
    }
    Ok(result)
}

#[derive(Clone)]
struct PlaneEntry {
    plane_id: u32,
    possible_crtcs: u32,
    is_primary: bool,
    rotation_prop_id: Option<u32>,
}

/// 单张 DRM 卡的采集会话。缓存了连接器名与平面属性映射以减少每帧 ioctl 数量。
pub struct CardSession {
    path: String,
    file: File,
    universal_planes: bool,
    crtcs: Vec<u32>,
    connectors: HashMap<String, u32>,
    planes: Vec<PlaneEntry>,
}

impl CardSession {
    pub fn open(path: &str) -> Result<Self> {
        let file = open_card(path, true)?;
        let fd = file.as_raw_fd();
        let mut cap = DrmSetClientCap {
            capability: DRM_CLIENT_CAP_UNIVERSAL_PLANES,
            value: 1,
        };
        let universal_planes = drm_ioctl(fd, DRM_IOCTL_SET_CLIENT_CAP, &mut cap).is_ok();
        let mut session = Self {
            path: path.to_owned(),
            file,
            universal_planes,
            crtcs: Vec::new(),
            connectors: HashMap::new(),
            planes: Vec::new(),
        };
        session.refresh_topology()?;
        Ok(session)
    }

    pub fn path(&self) -> &str {
        &self.path
    }

    pub fn has_connector(&self, connector: &str) -> bool {
        self.connectors.contains_key(connector)
    }

    pub fn refresh_topology(&mut self) -> Result<()> {
        let fd = self.file.as_raw_fd();
        let resources = get_resources(fd)?;
        let mut connectors = HashMap::new();
        for connector_id in resources.connectors {
            let Ok((conn, _)) = get_connector_current(fd, connector_id, false) else {
                continue;
            };
            if conn.connector_type == DRM_MODE_CONNECTOR_WRITEBACK {
                continue;
            }
            let name = connector_name(conn.connector_type, conn.connector_type_id);
            connectors.insert(name, connector_id);
        }
        let planes = if self.universal_planes {
            enumerate_planes(fd)?
        } else {
            Vec::new()
        };
        self.crtcs = resources.crtcs;
        self.connectors = connectors;
        self.planes = planes;
        Ok(())
    }

    /// 抓取连接器 `connector` 当前的主平面帧。
    pub fn grab_connector(
        &mut self,
        connector: &str,
        last_fb_id: Option<u32>,
    ) -> Result<ExportOutcome> {
        let Some(&connector_id) = self.connectors.get(connector) else {
            bail!("DRM 设备 {} 上没有连接器 {connector}", self.path);
        };
        let fd = self.file.as_raw_fd();
        let (conn, _) = get_connector_current(fd, connector_id, false)?;
        ensure!(conn.connection == DRM_MODE_CONNECTED, "显示器 {connector} 未连接");
        ensure!(conn.encoder_id != 0, "显示器 {connector} 当前没有启用输出");
        let enc = get_encoder(fd, conn.encoder_id)?;
        ensure!(enc.crtc_id != 0, "显示器 {connector} 没有分配 CRTC");
        let crtc_id = enc.crtc_id;
        let crtc_index = self
            .crtcs
            .iter()
            .position(|&id| id == crtc_id)
            .context("找不到 CRTC 索引")?;

        let (fb_id, rotation) = self.active_fb(crtc_id, crtc_index)?;
        ensure!(fb_id != 0, "显示器 {connector} 的 CRTC {crtc_id} 当前没有扫描输出缓冲");
        if last_fb_id == Some(fb_id) {
            return Ok(ExportOutcome::Unchanged(fb_id));
        }
        let mut frame = export_fb(fd, fb_id)?;
        frame.rotation = rotation;
        Ok(ExportOutcome::Frame(frame))
    }

    fn active_fb(&self, crtc_id: u32, crtc_index: usize) -> Result<(u32, u64)> {
        let fd = self.file.as_raw_fd();
        let bit = 1u32.checked_shl(crtc_index as u32).unwrap_or(0);
        if self.universal_planes {
            // 先找归属该 crtc_id 且标记为 PRIMARY 的 plane。
            for entry in &self.planes {
                if !entry.is_primary || (bit != 0 && entry.possible_crtcs & bit == 0) {
                    continue;
                }
                let mut plane = DrmModeGetPlane {
                    plane_id: entry.plane_id,
                    ..Default::default()
                };
                if drm_ioctl(fd, DRM_IOCTL_MODE_GETPLANE, &mut plane).is_err() {
                    continue;
                }
                if plane.crtc_id == crtc_id && plane.fb_id != 0 {
                    let rotation = entry
                        .rotation_prop_id
                        .and_then(|prop_id| read_plane_property(fd, entry.plane_id, prop_id))
                        .unwrap_or(1);
                    return Ok((plane.fb_id, rotation));
                }
            }
        }
        // 回退到旧版 CRTC `fb_id`（驱动不支持 universal planes 或部分虚拟卡的特殊情况）。
        let crtc = get_crtc(fd, crtc_id)?;
        Ok((crtc.fb_id, 1))
    }
}

fn enumerate_planes(fd: i32) -> Result<Vec<PlaneEntry>> {
    let mut res = DrmModeGetPlaneRes::default();
    drm_ioctl(fd, DRM_IOCTL_MODE_GETPLANERESOURCES, &mut res).context("读取 DRM plane 资源失败")?;
    if res.count_planes == 0 {
        return Ok(Vec::new());
    }
    let mut ids = vec![0u32; res.count_planes as usize];
    res.plane_id_ptr = ids.as_mut_ptr() as u64;
    drm_ioctl(fd, DRM_IOCTL_MODE_GETPLANERESOURCES, &mut res).context("读取 DRM plane 列表失败")?;
    ids.truncate((res.count_planes as usize).min(ids.len()));

    let mut prop_names: HashMap<u32, String> = HashMap::new();
    let mut planes = Vec::with_capacity(ids.len());
    for plane_id in ids {
        let mut plane = DrmModeGetPlane {
            plane_id,
            ..Default::default()
        };
        if drm_ioctl(fd, DRM_IOCTL_MODE_GETPLANE, &mut plane).is_err() {
            continue;
        }
        let Ok(props) = get_object_properties(fd, plane_id, DRM_MODE_OBJECT_PLANE) else {
            continue;
        };
        let mut is_primary = false;
        let mut rotation_prop_id = None;
        for (prop_id, value) in props {
            let name = match prop_names.get(&prop_id) {
                Some(name) => name,
                None => {
                    let fetched = get_property_name(fd, prop_id).unwrap_or_default();
                    prop_names.entry(prop_id).or_insert(fetched)
                }
            };
            if name == "type" {
                is_primary = value == DRM_PLANE_TYPE_PRIMARY;
            } else if name == "rotation" {
                rotation_prop_id = Some(prop_id);
            }
        }
        planes.push(PlaneEntry {
            plane_id,
            possible_crtcs: plane.possible_crtcs,
            is_primary,
            rotation_prop_id,
        });
    }
    Ok(planes)
}

fn get_object_properties(fd: i32, obj_id: u32, obj_type: u32) -> Result<Vec<(u32, u64)>> {
    let mut query = DrmModeObjGetProperties {
        obj_id,
        obj_type,
        ..Default::default()
    };
    drm_ioctl(fd, DRM_IOCTL_MODE_OBJ_GETPROPERTIES, &mut query)?;
    if query.count_props == 0 {
        return Ok(Vec::new());
    }
    let mut ids = vec![0u32; query.count_props as usize];
    let mut values = vec![0u64; query.count_props as usize];
    query.props_ptr = ids.as_mut_ptr() as u64;
    query.prop_values_ptr = values.as_mut_ptr() as u64;
    drm_ioctl(fd, DRM_IOCTL_MODE_OBJ_GETPROPERTIES, &mut query)?;
    let count = (query.count_props as usize).min(ids.len());
    Ok(ids[..count]
        .iter()
        .copied()
        .zip(values[..count].iter().copied())
        .collect())
}

fn read_plane_property(fd: i32, plane_id: u32, target_prop_id: u32) -> Option<u64> {
    get_object_properties(fd, plane_id, DRM_MODE_OBJECT_PLANE)
        .ok()?
        .into_iter()
        .find(|(id, _)| *id == target_prop_id)
        .map(|(_, value)| value)
}

fn get_property_name(fd: i32, prop_id: u32) -> Result<String> {
    let mut prop = DrmModeGetProperty {
        prop_id,
        ..Default::default()
    };
    drm_ioctl(fd, DRM_IOCTL_MODE_GETPROPERTY, &mut prop)?;
    let len = prop
        .name
        .iter()
        .position(|&b| b == 0)
        .unwrap_or(prop.name.len());
    Ok(String::from_utf8_lossy(&prop.name[..len]).into_owned())
}

struct GemHandles {
    fd: i32,
    handles: Vec<u32>,
}

impl GemHandles {
    fn push_unique(&mut self, handle: u32) -> usize {
        if let Some(index) = self.handles.iter().position(|&h| h == handle) {
            index
        } else {
            let index = self.handles.len();
            self.handles.push(handle);
            index
        }
    }
}

impl Drop for GemHandles {
    fn drop(&mut self) {
        // 无论导出成功或中途出错，都必须关掉由 GETFB/GETFB2 生成的 GEM 句柄，
        // 否则内核显存引用计数泄漏。
        for &handle in &self.handles {
            if handle == 0 {
                continue;
            }
            let mut close = DrmGemClose { handle, pad: 0 };
            let _ = drm_ioctl(self.fd, DRM_IOCTL_GEM_CLOSE, &mut close);
        }
    }
}

fn export_fb(fd: i32, fb_id: u32) -> Result<ExportedFrame> {
    let mut fb2 = DrmModeFbCmd2 {
        fb_id,
        ..Default::default()
    };
    match drm_ioctl(fd, DRM_IOCTL_MODE_GETFB2, &mut fb2) {
        Ok(()) => export_fb2(fd, fb2),
        Err(error)
            if matches!(
                error.raw_os_error(),
                Some(libc::EINVAL) | Some(libc::EOPNOTSUPP) | Some(libc::ENOSYS)
            ) =>
        {
            export_fb1(fd, fb_id)
        }
        Err(error) if matches!(error.raw_os_error(), Some(libc::EACCES) | Some(libc::EPERM)) => {
            Err(NoPermission(format!("DRM_IOCTL_MODE_GETFB2 被拒绝（缺少 CAP_SYS_ADMIN）：{error}")).into())
        }
        Err(error) => Err(error).with_context(|| format!("读取 framebuffer {fb_id} 失败")),
    }
}

fn export_fb2(fd: i32, fb2: DrmModeFbCmd2) -> Result<ExportedFrame> {
    let mut guard = GemHandles {
        fd,
        handles: Vec::new(),
    };
    for handle in fb2.handles {
        if handle != 0 {
            guard.push_unique(handle);
        }
    }
    if guard.handles.is_empty() {
        return Err(NoPermission(
            "内核没有返回扫描输出缓冲句柄（需要 CAP_SYS_ADMIN 才能经 KMS 抓屏）".into(),
        )
        .into());
    }
    ensure!(
        fb2.width > 0 && fb2.height > 0,
        "framebuffer {} 尺寸无效",
        fb2.fb_id
    );
    let modifier = if fb2.flags & DRM_MODE_FB_MODIFIERS != 0 {
        fb2.modifier[0]
    } else {
        DRM_FORMAT_MOD_INVALID
    };
    let mut planes = Vec::new();
    for i in 0..4 {
        let handle = fb2.handles[i];
        if handle == 0 {
            break;
        }
        let object_index = guard.push_unique(handle);
        planes.push(PlaneMeta {
            object_index,
            offset: fb2.offsets[i],
            pitch: fb2.pitches[i],
        });
    }
    let fallback_size = u64::from(fb2.pitches[0]).saturating_mul(u64::from(fb2.height));
    let mut objects = Vec::with_capacity(guard.handles.len());
    for &handle in &guard.handles {
        let exported = prime_handle_to_fd(fd, handle)?;
        let size = fd_byte_size(exported.as_raw_fd()).unwrap_or(fallback_size);
        objects.push((exported, size));
    }
    Ok(ExportedFrame {
        fb_id: fb2.fb_id,
        width: fb2.width,
        height: fb2.height,
        format: fb2.pixel_format,
        modifier,
        rotation: 1,
        objects,
        planes,
    })
}

fn export_fb1(fd: i32, fb_id: u32) -> Result<ExportedFrame> {
    let mut fb = DrmModeFbCmd {
        fb_id,
        ..Default::default()
    };
    drm_ioctl(fd, DRM_IOCTL_MODE_GETFB, &mut fb)
        .with_context(|| format!("读取旧版 framebuffer {fb_id} 失败"))?;
    let mut guard = GemHandles {
        fd,
        handles: Vec::new(),
    };
    if fb.handle == 0 {
        return Err(NoPermission(
            "内核没有返回扫描输出缓冲句柄（需要 CAP_SYS_ADMIN 才能经 KMS 抓屏）".into(),
        )
        .into());
    }
    guard.push_unique(fb.handle);
    ensure!(fb.width > 0 && fb.height > 0, "framebuffer {fb_id} 尺寸无效");
    // 旧版 GETFB 不带 fourcc，只给 depth/bpp；桌面场景常见的 24/32 是 XRGB8888，32/32 是 ARGB8888。
    const XRGB8888: u32 = 0x3432_5258;
    const ARGB8888: u32 = 0x3432_5241;
    let format = match (fb.depth, fb.bpp) {
        (32, 32) => ARGB8888,
        _ => XRGB8888,
    };
    let exported = prime_handle_to_fd(fd, fb.handle)?;
    let fallback_size = u64::from(fb.pitch).saturating_mul(u64::from(fb.height));
    let size = fd_byte_size(exported.as_raw_fd()).unwrap_or(fallback_size);
    Ok(ExportedFrame {
        fb_id,
        width: fb.width,
        height: fb.height,
        format,
        modifier: DRM_FORMAT_MOD_INVALID,
        rotation: 1,
        objects: vec![(exported, size)],
        planes: vec![PlaneMeta {
            object_index: 0,
            offset: 0,
            pitch: fb.pitch,
        }],
    })
}

fn prime_handle_to_fd(drm_fd: i32, handle: u32) -> Result<OwnedFd> {
    let mut prime = DrmPrimeHandle {
        handle,
        flags: DRM_CLOEXEC | DRM_RDWR,
        fd: -1,
    };
    if drm_ioctl(drm_fd, DRM_IOCTL_PRIME_HANDLE_TO_FD, &mut prime).is_err() || prime.fd < 0 {
        // 部分驱动在只读扫描场景不接受 DRM_RDWR，只传 DRM_CLOEXEC 再试一次。
        prime.flags = DRM_CLOEXEC;
        prime.fd = -1;
        drm_ioctl(drm_fd, DRM_IOCTL_PRIME_HANDLE_TO_FD, &mut prime)
            .context("PRIME_HANDLE_TO_FD 导出显存文件描述符失败")?;
    }
    ensure!(prime.fd >= 0, "内核返回的 DMA-BUF 文件描述符无效");
    // SAFETY: `prime.fd` 为内核刚刚为本进程新建的独立文件描述符。
    Ok(unsafe { OwnedFd::from_raw_fd(prime.fd) })
}

fn fd_byte_size(fd: i32) -> Option<u64> {
    // SAFETY: `lseek(fd, 0, SEEK_END)` 查询 DMA-BUF 对象总字节数，不改变读写内容。
    let end = unsafe { libc::lseek(fd, 0, libc::SEEK_END) };
    (end > 0).then_some(end as u64)
}

/// 跨全部 DRM 卡的直接采集器，供 `openuuyc-kms` 服务端与带特权的主程序共用。
pub struct DirectGrabber {
    cards: Vec<CardSession>,
}

impl DirectGrabber {
    pub fn open() -> Result<Self> {
        let mut cards = Vec::new();
        for path in card_paths()? {
            match CardSession::open(&path) {
                Ok(session) => cards.push(session),
                Err(_) => continue,
            }
        }
        ensure!(!cards.is_empty(), "没有可打开的 /dev/dri/card* 设备");
        Ok(Self { cards })
    }

    pub fn card_count(&self) -> usize {
        self.cards.len()
    }

    /// 按连接器名抓取一帧；若连接器刚热插拔出现或迁到了别的卡上，自动刷新一次拓扑再试。
    pub fn grab(&mut self, connector: &str, last_fb_id: Option<u32>) -> Result<ExportOutcome> {
        if let Some(session) = self.cards.iter_mut().find(|c| c.has_connector(connector)) {
            match session.grab_connector(connector, last_fb_id) {
                Ok(outcome) => return Ok(outcome),
                Err(error) if error.is::<NoPermission>() => return Err(error),
                Err(_) => {
                    // 连接器可能切了 CRTC 或重新接上了，刷新当前卡再试一次。
                    let _ = session.refresh_topology();
                    if let Ok(outcome) = session.grab_connector(connector, last_fb_id) {
                        return Ok(outcome);
                    }
                }
            }
        }
        // 热插拔或新挂上的虚拟卡（如 VKMS）：重扫全部 /dev/dri/card*。
        *self = Self::open()?;
        let session = self
            .cards
            .iter_mut()
            .find(|c| c.has_connector(connector))
            .with_context(|| format!("找不到 DRM 连接器 {connector}"))?;
        session.grab_connector(connector, last_fb_id)
    }
}

/// 在不实际导出 `fd` 的前提下查看任意已知 `/sys/class/drm` 是否存在。测试用。
pub fn has_any_drm_card() -> bool {
    Path::new("/dev/dri").exists()
        && card_paths().is_ok_and(|cards| !cards.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kernel_drm_struct_sizes_and_ioctls_match_uapi() {
        assert_eq!(size_of::<DrmGemClose>(), 8);
        assert_eq!(size_of::<DrmSetClientCap>(), 16);
        assert_eq!(size_of::<DrmPrimeHandle>(), 12);
        assert_eq!(size_of::<DrmModeModeInfo>(), 68);
        assert_eq!(size_of::<DrmModeCardRes>(), 64);
        assert_eq!(size_of::<DrmModeCrtc>(), 104);
        assert_eq!(size_of::<DrmModeGetEncoder>(), 20);
        assert_eq!(size_of::<DrmModeGetConnector>(), 80);
        assert_eq!(size_of::<DrmModeGetPlaneRes>(), 16);
        assert_eq!(size_of::<DrmModeGetPlane>(), 32);
        assert_eq!(size_of::<DrmModeFbCmd>(), 28);
        assert_eq!(size_of::<DrmModeFbCmd2>(), 104);
        assert_eq!(size_of::<DrmModeObjGetProperties>(), 32);
        assert_eq!(size_of::<DrmModeGetProperty>(), 64);
        assert_eq!(DRM_IOCTL_SET_CLIENT_CAP, 0x4010_640d);
        assert_eq!(DRM_IOCTL_GEM_CLOSE, 0x4008_6409);
        assert_eq!(DRM_IOCTL_MODE_GETFB2, 0xc068_64ce);
    }

    #[test]
    fn maps_connector_types_to_standard_names() {
        assert_eq!(connector_name(10, 3), "DP-3");
        assert_eq!(connector_name(11, 1), "HDMI-A-1");
        assert_eq!(connector_name(14, 1), "eDP-1");
        assert_eq!(connector_name(15, 2), "Virtual-2");
        assert_eq!(connector_name(18, 1), "Writeback-1");
        assert_eq!(connector_name(999, 1), "Unknown-1");
    }

    #[test]
    fn enumerates_local_drm_outputs_when_present() {
        if !has_any_drm_card() {
            return;
        }
        let outputs = enumerate_outputs().expect("枚举 DRM 连接器失败");
        assert!(!outputs.is_empty(), "检测到 /dev/dri/card* 但未读到任何连接器");
        for output in &outputs {
            assert!(!output.name.is_empty());
        }
    }
}
