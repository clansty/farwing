//! Windows.Graphics.Capture (WGC) 零拷贝窗口采集封装。
//! 使用 `CreateFreeThreaded` + `FrameArrived` 事件通知捕获指定 HWND 的 D3D11 纹理，通过 GPU 裁剪与缓存 SRV 供图集合成使用。

use anyhow::{Context, Result};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};
use windows::Foundation::TypedEventHandler;
use windows::Graphics::Capture::{
    Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession,
};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_SHADER_RESOURCE, D3D11_BOX, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, ID3D11Device,
    ID3D11DeviceContext, ID3D11Multithread, ID3D11ShaderResourceView, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize};
use windows::core::{IInspectable, Interface, factory};

/// 跨线程 WGC 帧到达通知原语，替代 `std::thread::sleep` 避免 Windows 15.6ms 睡眠量化抖动。
#[derive(Clone, Default)]
pub(crate) struct WgcFrameSignal {
    inner: Arc<(Mutex<bool>, Condvar)>,
}

impl WgcFrameSignal {
    pub(crate) fn notify(&self) {
        let (lock, cv) = &*self.inner;
        let mut pending = lock.lock().unwrap_or_else(|e| e.into_inner());
        *pending = true;
        cv.notify_one();
    }

    pub(crate) fn wait_timeout(&self, timeout: Duration) -> bool {
        let (lock, cv) = &*self.inner;
        let mut pending = lock.lock().unwrap_or_else(|e| e.into_inner());
        if *pending {
            *pending = false;
            return true;
        }
        let (mut guard, _) = cv
            .wait_timeout_while(pending, timeout, |p| !*p)
            .unwrap_or_else(|e| e.into_inner());
        let signaled = *guard;
        *guard = false;
        signaled
    }
}

pub(crate) struct WgcContext {
    pub device: ID3D11Device,
    pub context: ID3D11DeviceContext,
    pub d3d_device: IDirect3DDevice,
}

impl WgcContext {
    pub(crate) fn new(device: &ID3D11Device, context: &ID3D11DeviceContext) -> Result<Self> {
        unsafe {
            // WGC WinRT 工厂激活需要初始化线程 WinRT 套间；若已初始化则忽略模式差异继续尝试。
            let _ = RoInitialize(RO_INIT_MULTITHREADED);
            // `CreateFreeThreaded` 后台回调与采集线程并发访问同一 D3D11 设备，必须开启多线程保护。
            if let Ok(multithread) = context.cast::<ID3D11Multithread>() {
                let _ = multithread.SetMultithreadProtected(true);
            }
        }
        anyhow::ensure!(
            GraphicsCaptureSession::IsSupported().unwrap_or(false),
            "当前系统不支持 Windows.Graphics.Capture"
        );
        let dxgi_device: IDXGIDevice = device.cast().context("获取 IDXGIDevice 失败")?;
        let winrt_device = unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi_device)? };
        let d3d_device: IDirect3DDevice = winrt_device
            .cast()
            .context("转换 IDirect3DDevice 失败")?;
        Ok(Self {
            device: device.clone(),
            context: context.clone(),
            d3d_device,
        })
    }
}

pub(crate) struct WgcWindowSession {
    window_id: u64,
    item: GraphicsCaptureItem,
    frame_pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    pool_size: SizeInt32,
    started_at: Instant,
    last_frame_at: Instant,
    delivered_any: bool,
    item_closed: Arc<AtomicBool>,
    frame_token: i64,
    closed_token: i64,
    cached_size: (u32, u32),
    cached_tex: Option<ID3D11Texture2D>,
    cached_srv: Option<ID3D11ShaderResourceView>,
    closed: bool,
}

pub(crate) enum WgcPoll {
    NewFrame,
    NoNewFrame,
    Failed,
}

impl WgcWindowSession {
    pub(crate) fn start(
        ctx: &WgcContext,
        window_id: u64,
        hwnd: HWND,
        signal: &WgcFrameSignal,
    ) -> Result<Self> {
        let interop = factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()
            .context("获取 IGraphicsCaptureItemInterop 失败")?;
        let item: GraphicsCaptureItem = unsafe { interop.CreateForWindow(hwnd)? };
        let size = item.Size()?;
        let init_size = SizeInt32 {
            Width: size.Width.max(2),
            Height: size.Height.max(2),
        };
        let frame_pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
            &ctx.d3d_device,
            DirectXPixelFormat::B8G8R8A8UIntNormalized,
            2,
            init_size,
        )
        .context("创建 WGC FreeThreaded 帧池失败")?;

        let frame_signal = signal.clone();
        let frame_handler =
            TypedEventHandler::<Direct3D11CaptureFramePool, IInspectable>::new(move |_, _| {
                frame_signal.notify();
                Ok(())
            });
        let frame_token = frame_pool
            .FrameArrived(&frame_handler)
            .context("绑定 WGC FrameArrived 事件失败")?;

        let item_closed = Arc::new(AtomicBool::new(false));
        let closed_flag = Arc::clone(&item_closed);
        let closed_signal = signal.clone();
        let closed_handler =
            TypedEventHandler::<GraphicsCaptureItem, IInspectable>::new(move |_, _| {
                closed_flag.store(true, Ordering::Release);
                closed_signal.notify();
                Ok(())
            });
        let closed_token = item
            .Closed(&closed_handler)
            .context("绑定 WGC Closed 事件失败")?;

        let session = frame_pool
            .CreateCaptureSession(&item)
            .context("创建 WGC 捕获会话失败")?;
        // 指针由客户端原生光标独立同步，避免将宿主机光标硬编码进应用窗口帧。
        let _ = session.SetIsCursorCaptureEnabled(false);
        // Win11+ 关闭黄色安全采集边框；低版本系统不支持时忽略即可。
        let _ = session.SetIsBorderRequired(false);
        session.StartCapture().context("启动 WGC 采集失败")?;

        tracing::info!(
            window_id,
            width = init_size.Width,
            height = init_size.Height,
            "started WGC capture session"
        );

        Ok(Self {
            window_id,
            item,
            frame_pool,
            session,
            pool_size: init_size,
            started_at: Instant::now(),
            last_frame_at: Instant::now(),
            delivered_any: false,
            item_closed,
            frame_token,
            closed_token,
            cached_size: (0, 0),
            cached_tex: None,
            cached_srv: None,
            closed: false,
        })
    }

    pub(crate) fn cached_srv(&self) -> Option<&ID3D11ShaderResourceView> {
        self.cached_srv.as_ref()
    }

    pub(crate) fn has_delivered(&self) -> bool {
        self.delivered_any
    }

    pub(crate) fn started_elapsed(&self) -> Duration {
        self.started_at.elapsed()
    }

    pub(crate) fn last_frame_at(&self) -> Instant {
        self.last_frame_at
    }

    pub(crate) fn take_cached_surface(
        &mut self,
    ) -> Option<((u32, u32), ID3D11Texture2D, ID3D11ShaderResourceView)> {
        let tex = self.cached_tex.take()?;
        let srv = self.cached_srv.take()?;
        let size = self.cached_size;
        self.cached_size = (0, 0);
        Some((size, tex, srv))
    }

    pub(crate) fn seed_cached_surface(
        &mut self,
        size: (u32, u32),
        tex: ID3D11Texture2D,
        srv: ID3D11ShaderResourceView,
    ) {
        self.cached_size = size;
        self.cached_tex = Some(tex);
        self.cached_srv = Some(srv);
    }

    /// 排空帧池仅取最新一帧，按可见窗口边界在 GPU 侧裁剪并更新缓存 SRV。
    pub(crate) fn poll_latest(
        &mut self,
        ctx: &WgcContext,
        crop: Option<(u32, u32, u32, u32)>,
    ) -> WgcPoll {
        if self.closed || self.item_closed.load(Ordering::Acquire) {
            if !self.closed {
                tracing::info!(window_id = self.window_id, "WGC capture item closed");
            }
            self.closed = true;
            return WgcPoll::Failed;
        }
        let mut latest = None;
        loop {
            match self.frame_pool.TryGetNextFrame() {
                Ok(frame) => {
                    if let Some(prev) = latest.replace(frame) {
                        let _ = prev.Close();
                    }
                }
                Err(_) => break,
            }
        }

        // 不在无帧路径对比 `item.Size()` 重建帧池：HiDPI 下其与 `ContentSize()` 存在差异，会诱发反复 Recreate 乒乓降帧。
        let Some(frame) = latest else {
            return WgcPoll::NoNewFrame;
        };

        let content_size = frame.ContentSize().unwrap_or(self.pool_size);
        let result = (|| -> Result<()> {
            let surface = frame.Surface()?;
            let access: IDirect3DDxgiInterfaceAccess = surface.cast()?;
            let src_tex: ID3D11Texture2D = unsafe { access.GetInterface()? };
            let mut src_desc = D3D11_TEXTURE2D_DESC::default();
            unsafe {
                src_tex.GetDesc(&mut src_desc);
            }
            if src_desc.Width < 2 || src_desc.Height < 2 {
                return Ok(());
            }

            let (crop_x, crop_y, crop_w, crop_h) = match crop {
                Some((cx, cy, cw, ch)) if cx < src_desc.Width && cy < src_desc.Height => {
                    let w = cw.min(src_desc.Width - cx).max(2);
                    let h = ch.min(src_desc.Height - cy).max(2);
                    (cx, cy, w, h)
                }
                _ => (0, 0, src_desc.Width, src_desc.Height),
            };

            if self.cached_size != (crop_w, crop_h) || self.cached_tex.is_none() {
                let mut tex = None;
                let mut srv = None;
                unsafe {
                    ctx.device.CreateTexture2D(
                        &D3D11_TEXTURE2D_DESC {
                            Width: crop_w,
                            Height: crop_h,
                            MipLevels: 1,
                            ArraySize: 1,
                            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                            SampleDesc: DXGI_SAMPLE_DESC {
                                Count: 1,
                                Quality: 0,
                            },
                            Usage: D3D11_USAGE_DEFAULT,
                            BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
                            ..Default::default()
                        },
                        None,
                        Some(&mut tex),
                    )?;
                    let tex = tex.context("创建 WGC 缓存纹理失败")?;
                    ctx.device.CreateShaderResourceView(&tex, None, Some(&mut srv))?;
                    let srv = srv.context("创建 WGC 缓存 SRV 失败")?;
                    self.cached_tex = Some(tex);
                    self.cached_srv = Some(srv);
                    self.cached_size = (crop_w, crop_h);
                }
            }

            if let Some(dst_tex) = &self.cached_tex {
                let src_box = D3D11_BOX {
                    left: crop_x,
                    top: crop_y,
                    front: 0,
                    right: crop_x + crop_w,
                    bottom: crop_y + crop_h,
                    back: 1,
                };
                unsafe {
                    ctx.context.CopySubresourceRegion(
                        dst_tex,
                        0,
                        0,
                        0,
                        0,
                        &src_tex,
                        0,
                        Some(&src_box),
                    );
                }
            }
            if !self.delivered_any {
                self.delivered_any = true;
                tracing::info!(
                    window_id = self.window_id,
                    elapsed_ms = self.started_at.elapsed().as_millis(),
                    frame_w = src_desc.Width,
                    frame_h = src_desc.Height,
                    crop_w,
                    crop_h,
                    "first WGC frame received"
                );
            }
            self.last_frame_at = Instant::now();
            Ok(())
        })();

        let _ = frame.Close();

        if let Err(error) = result {
            tracing::warn!(window_id = self.window_id, %error, "WGC frame copy failed; falling back to GDI");
            self.closed = true;
            return WgcPoll::Failed;
        }

        if content_size.Width >= 2 && content_size.Height >= 2 && content_size != self.pool_size {
            if let Err(error) = self.frame_pool.Recreate(
                &ctx.d3d_device,
                DirectXPixelFormat::B8G8R8A8UIntNormalized,
                2,
                content_size,
            ) {
                tracing::warn!(window_id = self.window_id, %error, "WGC 帧池重建失败，重启会话");
                self.closed = true;
                return WgcPoll::Failed;
            }
            self.pool_size = content_size;
        }

        WgcPoll::NewFrame
    }
}

impl Drop for WgcWindowSession {
    fn drop(&mut self) {
        let _ = self.frame_pool.RemoveFrameArrived(self.frame_token);
        let _ = self.item.RemoveClosed(self.closed_token);
        let _ = self.session.Close();
        let _ = self.frame_pool.Close();
    }
}
