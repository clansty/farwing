//! 采集用的显存缓冲：合成器把画面直接画进去，或从 KMS 主平面导出。
//!
//! - 自有分配走的是 DRM dumb buffer（线性排布，所有驱动都认）加 `zwp_linux_dmabuf_v1`。
//! - 门户与 KMS 导入的缓冲保留完整的 `objects`（fd / size / modifier）与 `planes`
//!   （object_index / offset / pitch）描述，供 VA-API 零拷贝直接导入，或解 tile 回读。
use anyhow::{Context as _, Result, bail, ensure};
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd, RawFd};
use wayland_client::QueueHandle;
use wayland_client::protocol::wl_buffer;
use wayland_protocols::wp::linux_dmabuf::zv1::client::{
    zwp_linux_buffer_params_v1, zwp_linux_dmabuf_v1,
};

/// `DRM_FORMAT_ARGB8888`，小端 BGRA。
pub(crate) const ARGB8888: u32 = 0x3432_5241;
pub(crate) const XRGB8888: u32 = 0x3432_5258;
pub(crate) const ABGR8888: u32 = 0x3432_4241;
pub(crate) const XBGR8888: u32 = 0x3432_4258;
pub(crate) const ARGB2101010: u32 = 0x3033_5241;
pub(crate) const XRGB2101010: u32 = 0x3033_5258;
pub(crate) const ABGR2101010: u32 = 0x3033_4241;
pub(crate) const XBGR2101010: u32 = 0x3033_4258;

/// 线性排布与无效修饰符常量。
pub(crate) const DRM_MOD_LINEAR: u64 = 0;
pub(crate) const DRM_MOD_INVALID: u64 = 0x00ff_ffff_ffff_ffff;

/// ioctl 的请求号：`_IOWR('d', nr, type)`。
const fn request(number: u64, size: u64) -> libc::c_ulong {
    const WRITE: u64 = 1;
    const READ: u64 = 2;
    ((READ | WRITE) << 30) | (size << 16) | ((b'd' as u64) << 8) | number
}

#[repr(C)]
#[derive(Default)]
struct CreateDumb {
    height: u32,
    width: u32,
    bpp: u32,
    flags: u32,
    handle: u32,
    pitch: u32,
    size: u64,
}

#[repr(C)]
#[derive(Default)]
struct MapDumb {
    handle: u32,
    pad: u32,
    offset: u64,
}

#[repr(C)]
#[derive(Default)]
struct DestroyDumb {
    handle: u32,
    pad: u32,
}

#[repr(C)]
#[derive(Default)]
struct PrimeHandle {
    handle: u32,
    flags: u32,
    fd: i32,
}

#[repr(C)]
struct DmaBufSync {
    flags: u64,
}

const CREATE_DUMB: libc::c_ulong = request(0xb2, size_of::<CreateDumb>() as u64);
const MAP_DUMB: libc::c_ulong = request(0xb3, size_of::<MapDumb>() as u64);
const DESTROY_DUMB: libc::c_ulong = request(0xb4, size_of::<DestroyDumb>() as u64);
const HANDLE_TO_FD: libc::c_ulong = request(0x2d, size_of::<PrimeHandle>() as u64);
const DMA_BUF_IOCTL_SYNC: libc::c_ulong = 0x4008_6200;
const DMA_BUF_SYNC_START: u64 = 0;
const DMA_BUF_SYNC_END: u64 = 4;
const DMA_BUF_SYNC_READ: u64 = 1;

/// 一块 DRM PRIME 显存对象及其长度与排布修饰符。
pub(crate) struct Object {
    pub fd: OwnedFd,
    pub size: u64,
    pub modifier: u64,
}

/// 画面在显存对象中的平面切片（KMS/硬件平面最多有 4 个 plane）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Plane {
    pub object_index: usize,
    pub offset: u32,
    pub pitch: u32,
}

/// 这块显存缓冲是谁的。
enum Source {
    /// 我们自己在 `card` 上用 dumb buffer 分配、再导出 fd 的；不用了要把句柄还回去。
    Allocated { handle: u32, card: OwnedFd },
    /// 别人的 fd：门户（PipeWire）递过来的合成器缓冲。留着不放会抽干浅池子。
    Imported,
    /// DRM/KMS 导出的扫描输出缓冲：只是一份独立的 PRIME fd 引用，可以留一份当保活帧。
    Kms,
}

/// 一块留在显存里的帧缓冲（合成器绘制目标、门户共享或 KMS 扫描输出）。
pub(crate) struct Buffer {
    pub objects: Vec<Object>,
    pub planes: Vec<Plane>,
    pub width: u32,
    pub height: u32,
    pub format: u32,
    source: Source,
    /// 门户那条路专用：内容还在合成器的缓冲池里，等我们不再读它了才能还回去。
    release: Option<Box<dyn Send + Sync>>,
}

impl Buffer {
    /// 首对象的 fd，单平面路径快捷入口。
    pub(crate) fn primary_fd(&self) -> std::os::fd::BorrowedFd<'_> {
        self.objects[0].fd.as_fd()
    }

    pub(crate) fn stride(&self) -> u32 {
        self.planes.first().map_or(0, |plane| plane.pitch)
    }

    pub(crate) fn modifier(&self) -> u64 {
        self.objects
            .first()
            .map_or(DRM_MOD_INVALID, |object| object.modifier)
    }

    #[cfg(test)]
    pub(crate) fn size(&self) -> u64 {
        self.objects
            .first()
            .map_or(0, |object| object.size)
    }

    /// 这块显存缓冲是不是可以直接按行线性 mmap 读取的。
    pub(crate) fn is_linear(&self) -> bool {
        match &self.source {
            Source::Allocated { .. } => true,
            Source::Imported | Source::Kms => {
                self.planes.len() == 1
                    && self.objects.len() == 1
                    && self.objects[0].modifier == DRM_MOD_LINEAR
            }
        }
    }

    /// 在这块 GPU 上分配一块 `width`x`height` 的线性缓冲。
    pub(crate) fn allocate_format(width: u32, height: u32, format: u32) -> Result<Self> {
        let card = card_node()?;
        let mut create = CreateDumb {
            height,
            width,
            bpp: 32,
            ..Default::default()
        };
        // Safe because `card` is an open DRM node and `create` is a plain
        // struct of the layout that ioctl expects.
        let result = unsafe { libc::ioctl(card.as_raw_fd(), CREATE_DUMB, &mut create) };
        if result < 0 {
            bail!(
                "分配显存缓冲失败：{}",
                std::io::Error::last_os_error()
            );
        }
        ensure!(
            create.handle != 0 && create.size != 0,
            "驱动没有给出缓冲句柄"
        );
        let mut prime = PrimeHandle {
            handle: create.handle,
            flags: 0,
            fd: -1,
        };
        // Safe because the handle came from this node and the struct layout is
        // the one the ioctl expects.
        let result = unsafe { libc::ioctl(card.as_raw_fd(), HANDLE_TO_FD, &mut prime) };
        if result < 0 || prime.fd < 0 {
            let error = std::io::Error::last_os_error();
            destroy(card.as_raw_fd(), create.handle);
            bail!("导出显存缓冲的文件描述符失败：{error}");
        }
        // Safe because the kernel just created this descriptor for us and it is
        // not owned by anything else.
        let prime = unsafe { OwnedFd::from_raw_fd(prime.fd) };
        Ok(Self {
            objects: vec![Object {
                fd: prime,
                size: create.size,
                modifier: DRM_MOD_LINEAR,
            }],
            planes: vec![Plane {
                object_index: 0,
                offset: 0,
                pitch: create.pitch,
            }],
            width,
            height,
            format,
            source: Source::Allocated {
                handle: create.handle,
                card,
            },
            release: None,
        })
    }

    /// 把门户递过来的一块单平面缓冲收下来：fd 已经 `dup` 成我们自己的，
    /// `release` 负责不用了把它还回合成器的池子。
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn import(
        prime: OwnedFd,
        width: u32,
        height: u32,
        stride: u32,
        format: u32,
        modifier: u64,
        size: u64,
        release: Option<Box<dyn Send + Sync>>,
    ) -> Self {
        Self {
            objects: vec![Object {
                fd: prime,
                size,
                modifier,
            }],
            planes: vec![Plane {
                object_index: 0,
                offset: 0,
                pitch: stride,
            }],
            width,
            height,
            format,
            source: Source::Imported,
            release,
        }
    }

    /// 收下 KMS 导出的帧缓冲描述（可能带有非线性 modifier 或多 plane）。
    pub(crate) fn import_kms(
        width: u32,
        height: u32,
        format: u32,
        objects: Vec<Object>,
        planes: Vec<Plane>,
    ) -> Self {
        Self {
            objects,
            planes,
            width,
            height,
            format,
            source: Source::Kms,
            release: None,
        }
    }

    /// 这块缓冲的内容是不是门户从合成器池子里借来的。
    /// KMS 持有独立引用，因此和自建 dumb buffer 一样可以留作静止桌面保活帧。
    pub(crate) fn imported(&self) -> bool {
        matches!(self.source, Source::Imported)
    }

    /// 把它包成合成器认的 `wl_buffer`（wlr-screencopy 专用，要求单平面缓冲）。
    pub(crate) fn wrap<S>(
        &self,
        dmabuf: &zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1,
        queue: &QueueHandle<S>,
    ) -> wl_buffer::WlBuffer
    where
        S: wayland_client::Dispatch<zwp_linux_buffer_params_v1::ZwpLinuxBufferParamsV1, ()>
            + wayland_client::Dispatch<wl_buffer::WlBuffer, ()>
            + 'static,
    {
        let modifier = self.modifier();
        let params = dmabuf.create_params(queue, ());
        params.add(
            self.primary_fd(),
            0,
            0,
            self.stride(),
            (modifier >> 32) as u32,
            (modifier & 0xffff_ffff) as u32,
        );
        // `create_immed` 是同步的那一支：直接拿到 wl_buffer，不用等 created 事件。
        let buffer = params.create_immed(
            self.width as i32,
            self.height as i32,
            self.format,
            zwp_linux_buffer_params_v1::Flags::empty(),
            queue,
            (),
        );
        params.destroy();
        buffer
    }

    /// 只给探针用：把内容写进自建 dumb buffer。
    #[cfg(test)]
    pub(crate) fn write_pattern(&self, pixels: &[u8]) -> Result<()> {
        let Source::Allocated { handle, card } = &self.source else {
            bail!("导入的缓冲不能这样写");
        };
        let mut map = MapDumb {
            handle: *handle,
            ..Default::default()
        };
        // Safe because the handle is this buffer's and the struct matches.
        let result = unsafe { libc::ioctl(card.as_raw_fd(), MAP_DUMB, &mut map) };
        ensure!(result >= 0, "映射显存缓冲失败");
        let length = self.size() as usize;
        // Safe because the driver gave us this offset for this buffer.
        let pointer = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                length,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                card.as_raw_fd(),
                map.offset as i64,
            )
        };
        ensure!(pointer != libc::MAP_FAILED, "mmap 显存缓冲失败");
        let stride = self.stride() as usize;
        let row = self.width as usize * 4;
        // Safe because the mapping is `size` bytes and each row we touch is
        // within it.
        unsafe {
            for y in 0..self.height as usize {
                let line = std::slice::from_raw_parts_mut(
                    (pointer as *mut u8).add(y * stride),
                    row,
                );
                line.copy_from_slice(&pixels[y * row..(y + 1) * row]);
            }
            libc::munmap(pointer, length);
        }
        Ok(())
    }

    /// 直接 mmap 原始缓冲的字节（按首平面 stride 保留行对齐，仅适合线性缓冲）。
    pub(crate) fn read_back(&self) -> Result<Vec<u8>> {
        let object = self.objects.first().context("显存缓冲缺少 DMA-BUF 对象")?;
        let (fd, offset, length, sync_fd) = match &self.source {
            Source::Allocated { handle, card } => {
                let mut map = MapDumb {
                    handle: *handle,
                    ..Default::default()
                };
                // Safe because the handle is this buffer's and the struct matches.
                let result = unsafe { libc::ioctl(card.as_raw_fd(), MAP_DUMB, &mut map) };
                ensure!(result >= 0, "映射显存缓冲失败");
                (card.as_raw_fd(), map.offset as i64, object.size as usize, None)
            }
            Source::Imported | Source::Kms => (
                object.fd.as_raw_fd(),
                0,
                object.size as usize,
                Some(object.fd.as_raw_fd()),
            ),
        };
        if let Some(sync_fd) = sync_fd {
            dma_buf_sync(sync_fd, DMA_BUF_SYNC_START | DMA_BUF_SYNC_READ);
        }
        // Safe because the descriptor is live and `length` is the object size.
        let pointer = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                length,
                libc::PROT_READ,
                libc::MAP_SHARED,
                fd,
                offset,
            )
        };
        if pointer == libc::MAP_FAILED {
            let error = std::io::Error::last_os_error();
            if let Some(sync_fd) = sync_fd {
                dma_buf_sync(sync_fd, DMA_BUF_SYNC_END | DMA_BUF_SYNC_READ);
            }
            bail!("mmap 显存缓冲失败：{error}");
        }
        // Safe because the mapping is `length` bytes and live until munmap.
        let raw = unsafe { std::slice::from_raw_parts(pointer as *const u8, length).to_vec() };
        // Safe because the mapping came from mmap above.
        unsafe { libc::munmap(pointer, length) };
        if let Some(sync_fd) = sync_fd {
            dma_buf_sync(sync_fd, DMA_BUF_SYNC_END | DMA_BUF_SYNC_READ);
        }
        Ok(raw)
    }

    /// 读回为紧密打包的 8-bit BGRA（行宽 = `width * 4`）。
    ///
    /// - 线性缓冲直接经 `DMA_BUF_IOCTL_SYNC` + `mmap` 读出并按 fourcc 归一化；
    /// - 非线性（tiled / DCC / CCS）或多平面缓冲先经 VA-API VPP 在 GPU 上解 tile 再回读；
    ///   仅当驱动无 VA-API 且是未带修饰符（`DRM_MOD_INVALID`）的单平面缓冲时兜底按线性 `mmap`。
    pub(crate) fn read_back_bgra(&self) -> Result<Vec<u8>> {
        if self.is_linear() {
            return self.read_back_linear_bgra();
        }
        match card_path_or_render()
            .and_then(|node| crate::platform::linux::ffmpeg::drm::download_bgra(&node, self))
        {
            Ok(pixels) => Ok(pixels),
            Err(gpu_error) => {
                // 部分虚拟/旧驱动走 `GETFB` 返回 `DRM_MOD_INVALID`，但底层其实本来就是线性的，
                // 且本机（如纯 VKMS 或 NVIDIA）又没有 VA-API VPP：此时回退线性 mmap。
                if self.planes.len() == 1
                    && self.objects.len() == 1
                    && self.modifier() == DRM_MOD_INVALID
                {
                    return self.read_back_linear_bgra().with_context(|| {
                        format!("GPU 解 tile 回读失败（{gpu_error:#}）且线性回读亦失败")
                    });
                }
                Err(gpu_error)
            }
        }
    }

    fn read_back_linear_bgra(&self) -> Result<Vec<u8>> {
        let plane = self.planes.first().context("显存缓冲缺少平面描述")?;
        let object = self
            .objects
            .get(plane.object_index)
            .context("显存缓冲平面索引越界")?;
        let offset = plane.offset as usize;
        let pitch = plane.pitch as usize;
        let width = self.width as usize;
        let height = self.height as usize;
        ensure!(width > 0 && height > 0, "显存缓冲尺寸无效");
        ensure!(pitch >= width * 4, "显存缓冲行距小于像素宽度");
        let needed = offset
            .checked_add(pitch.checked_mul(height).context("显存缓冲尺寸溢出")?)
            .context("显存缓冲偏移溢出")?;
        ensure!(
            object.size as usize >= needed,
            "显存缓冲大小（{}）小于所需像素范围（{needed}）",
            object.size
        );
        let raw = self.read_back()?;
        let mut out = vec![0u8; width * height * 4];
        for y in 0..height {
            let src_start = offset + y * pitch;
            let src_row = &raw[src_start..src_start + width * 4];
            let dst_row = &mut out[y * width * 4..(y + 1) * width * 4];
            unpack_fourcc_row_to_bgra(self.format, src_row, dst_row)?;
        }
        Ok(out)
    }
}

fn unpack_fourcc_row_to_bgra(format: u32, src: &[u8], dst: &mut [u8]) -> Result<()> {
    match format {
        ARGB8888 | XRGB8888 => {
            dst.copy_from_slice(src);
            if format == XRGB8888 {
                for px in dst.chunks_exact_mut(4) {
                    px[3] = 0xff;
                }
            }
        }
        ABGR8888 | XBGR8888 => {
            for (s, d) in src.chunks_exact(4).zip(dst.chunks_exact_mut(4)) {
                d[0] = s[2];
                d[1] = s[1];
                d[2] = s[0];
                d[3] = if format == XBGR8888 { 0xff } else { s[3] };
            }
        }
        XRGB2101010 | ARGB2101010 => {
            for (s, d) in src.chunks_exact(4).zip(dst.chunks_exact_mut(4)) {
                let v = u32::from_le_bytes([s[0], s[1], s[2], s[3]]);
                d[0] = ((v & 0x3ff) >> 2) as u8;
                d[1] = (((v >> 10) & 0x3ff) >> 2) as u8;
                d[2] = (((v >> 20) & 0x3ff) >> 2) as u8;
                d[3] = 0xff;
            }
        }
        XBGR2101010 | ABGR2101010 => {
            for (s, d) in src.chunks_exact(4).zip(dst.chunks_exact_mut(4)) {
                let v = u32::from_le_bytes([s[0], s[1], s[2], s[3]]);
                d[0] = (((v >> 20) & 0x3ff) >> 2) as u8;
                d[1] = (((v >> 10) & 0x3ff) >> 2) as u8;
                d[2] = ((v & 0x3ff) >> 2) as u8;
                d[3] = 0xff;
            }
        }
        other => bail!("不支持线性解包像素格式 {other:#010x}"),
    }
    Ok(())
}

fn dma_buf_sync(fd: RawFd, flags: u64) {
    let mut sync = DmaBufSync { flags };
    // SAFETY: `fd` 是有效的 dma-buf 描述符，结构体与 DMA_BUF_IOCTL_SYNC 一致；忽略旧内核不支持的情况。
    unsafe { libc::ioctl(fd, DMA_BUF_IOCTL_SYNC, std::ptr::from_mut(&mut sync)) };
}

impl Drop for Buffer {
    fn drop(&mut self) {
        if let Source::Allocated { handle, card } = &self.source {
            destroy(card.as_raw_fd(), *handle);
        }
        // 门户那条路：内容还在合成器的池子里，我们不再读了才还回去。放在最后，
        // 顺手把这份租约的 `Drop` 跑掉（归还 pw_buffer）。
        drop(self.release.take());
    }
}

fn destroy(card: RawFd, handle: u32) {
    if handle == 0 {
        return;
    }
    let mut request = DestroyDumb { handle, pad: 0 };
    // Safe because the handle is ours and the struct matches the ioctl.
    unsafe { libc::ioctl(card, DESTROY_DUMB, &mut request) };
}

/// 驱动着显示器的那块 GPU 的 `card` 节点路径（建 `dumb buffer` 时必须用 `cardN`）。
pub(crate) fn card_path() -> Result<String> {
    let render = crate::platform::linux::vaapi::display_node()
        .map(|(node, _)| node)
        .unwrap_or_else(|| "/dev/dri/renderD128".to_owned());
    let name = render.rsplit('/').next().unwrap_or_default().to_owned();
    let target = std::fs::canonicalize(format!("/sys/class/drm/{name}/device")).ok();
    for entry in std::fs::read_dir("/sys/class/drm")
        .context("读取 /sys/class/drm 失败")?
        .flatten()
    {
        let candidate = entry.file_name().to_string_lossy().into_owned();
        if !candidate.starts_with("card") || candidate.contains('-') {
            continue;
        }
        let device = std::fs::canonicalize(entry.path().join("device")).ok();
        if target.is_some() && device != target {
            continue;
        }
        let path = format!("/dev/dri/{candidate}");
        if std::fs::OpenOptions::new().read(true).write(true).open(&path).is_ok() {
            return Ok(path);
        }
    }
    bail!("没有可用的 DRM card 节点")
}

/// 用于 FFmpeg `AV_HWDEVICE_TYPE_DRM` 导入的节点：优先同 GPU 的 `cardN`（无写权限时
/// 退回可打开的 `renderDN`，例如在 `openuuyc-host.service` 登录界面服务进程下）。
pub(crate) fn card_path_or_render() -> Result<String> {
    if let Ok(card) = card_path() {
        return Ok(card);
    }
    let render = crate::platform::linux::vaapi::display_node()
        .map(|(node, _)| node)
        .unwrap_or_else(|| "/dev/dri/renderD128".to_owned());
    if std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&render)
        .is_ok()
        || std::fs::OpenOptions::new().read(true).open(&render).is_ok()
    {
        return Ok(render);
    }
    bail!("没有可用的 DRM card 或 render 节点")
}

/// 驱动着显示器的那块 GPU 的 `card` 节点。dumb buffer 只能在 `cardN` 上分配
/// （`renderD*` 上带 `DRM_AUTH` 的 ioctl 会 EACCES）。
fn card_node() -> Result<OwnedFd> {
    let render = crate::platform::linux::vaapi::display_node()
        .map(|(node, _)| node)
        .unwrap_or_else(|| "/dev/dri/renderD128".to_owned());
    let name = render.rsplit('/').next().unwrap_or_default().to_owned();
    let target = std::fs::canonicalize(format!("/sys/class/drm/{name}/device")).ok();
    for entry in std::fs::read_dir("/sys/class/drm")
        .context("读取 /sys/class/drm 失败")?
        .flatten()
    {
        let candidate = entry.file_name().to_string_lossy().into_owned();
        if !candidate.starts_with("card") || candidate.contains('-') {
            continue;
        }
        let device = std::fs::canonicalize(entry.path().join("device")).ok();
        if target.is_some() && device != target {
            continue;
        }
        let path = format!("/dev/dri/{candidate}");
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .with_context(|| format!("打开 {path} 失败"));
        match file {
            Ok(file) => return Ok(file.into()),
            Err(error) => {
                tracing::debug!(%error, path, "这个 card 节点打不开，换一个");
            }
        }
    }
    bail!("没有可用的 DRM card 节点")
}
