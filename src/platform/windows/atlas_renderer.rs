//! Windows 单应用窗口图集共享 D3D11 纹理与每窗口 SwapChain 裁剪渲染。
use crate::platform::swapchain::{create_swap_chain, is_device_lost};
use crate::platform::video_shader::{VideoShaderRenderer, VideoTextureView};
use crate::features::window_atlas::client::AtlasHubFrame;
use crate::media::decoder::RenderSurface;
use crate::media::video_color::RenderColor;
use crate::platform::graphics::create_backbuffer;
use crate::platform::surface::{D3D11SurfaceWriter, acquire_owned_texture_sync, acquire_texture_sync};
use crate::protocol::window_atlas::AtlasSlot;
use anyhow::{Context, Result};
use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::core::Interface;
use winit::dpi::PhysicalSize;

pub(crate) struct SharedAtlasD3d11 {
    device: Option<ID3D11Device>,
    context: Option<ID3D11DeviceContext>,
    device_token: u64,
    uploaded_generation: u64,
    texture: Option<ID3D11Texture2D>,
    pixel_format: DXGI_FORMAT,
    coded_size: (u32, u32),
    visible_origin: (u32, u32),
    decoded_size: (u32, u32),
    color: RenderColor,
    rotation: u16,
    cpu_upload: Option<(u32, u32, ID3D11Texture2D)>,
}

impl Default for SharedAtlasD3d11 {
    fn default() -> Self {
        Self {
            device: None,
            context: None,
            device_token: 0,
            uploaded_generation: 0,
            texture: None,
            pixel_format: DXGI_FORMAT_B8G8R8A8_UNORM,
            coded_size: (0, 0),
            visible_origin: (0, 0),
            decoded_size: (0, 0),
            color: RenderColor::default(),
            rotation: 0,
            cpu_upload: None,
        }
    }
}

impl SharedAtlasD3d11 {
    pub(crate) fn clear(&mut self) {
        self.texture = None;
        self.uploaded_generation = 0;
        self.decoded_size = (0, 0);
    }

    pub(crate) fn frame_size(&self) -> Option<(u32, u32)> {
        self.texture
            .as_ref()
            .map(|_| self.decoded_size)
            .filter(|&(w, h)| w > 0 && h > 0)
    }

    pub(crate) fn sync_frame(&mut self, generation: u64, hub_frame: &AtlasHubFrame) -> Result<()> {
        if generation == self.uploaded_generation && self.texture.is_some() {
            return Ok(());
        }
        let surface = {
            let mut guard = hub_frame.surface.lock().unwrap_or_else(|e| e.into_inner());
            guard.take()
        };
        let Some(surface) = surface else {
            return Ok(());
        };

        match surface {
            RenderSurface::D3D11(surf) => {
                let target_device = if let Some(dev) = &self.device
                    && surf.belongs_to_device(dev)
                {
                    dev.clone()
                } else if surf.shared_handle().is_none() {
                    let dev = surf.device().clone();
                    let ctx = surf.context().clone();
                    self.device_token = self.device_token.wrapping_add(1);
                    self.device = Some(dev.clone());
                    self.context = Some(ctx);
                    self.texture = None;
                    self.cpu_upload = None;
                    dev
                } else if let Some(dev) = &self.device {
                    dev.clone()
                } else {
                    let (dev, ctx) = surf.create_renderer_device()?;
                    self.device_token = self.device_token.wrapping_add(1);
                    self.device = Some(dev.clone());
                    self.context = Some(ctx);
                    self.texture = None;
                    self.cpu_upload = None;
                    dev
                };
                let ctx = self.context.as_ref().context("缺少 D3D11 上下文")?;

                let mut src_desc = D3D11_TEXTURE2D_DESC::default();
                unsafe { surf.texture().GetDesc(&raw mut src_desc) };
                let need_recreate = self.texture.as_ref().is_none_or(|tex| {
                    let mut d = D3D11_TEXTURE2D_DESC::default();
                    unsafe { tex.GetDesc(&raw mut d) };
                    (d.Width, d.Height, d.Format) != (src_desc.Width, src_desc.Height, src_desc.Format)
                });
                if need_recreate {
                    let mut copy = None;
                    unsafe {
                        target_device.CreateTexture2D(
                            &D3D11_TEXTURE2D_DESC {
                                Width: src_desc.Width,
                                Height: src_desc.Height,
                                MipLevels: 1,
                                ArraySize: 1,
                                Format: src_desc.Format,
                                SampleDesc: DXGI_SAMPLE_DESC {
                                    Count: 1,
                                    Quality: 0,
                                },
                                Usage: D3D11_USAGE_DEFAULT,
                                BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
                                ..Default::default()
                            },
                            None,
                            Some(&mut copy),
                        )?;
                    }
                    self.texture = Some(copy.context("创建共享图集 D3D11 纹理失败")?);
                }
                let dst_tex = self.texture.as_ref().unwrap();

                if let Some(handle_val) = surf.shared_handle()
                    && !surf.belongs_to_device(&target_device)
                {
                    let mut opened: Option<ID3D11Texture2D> = None;
                    unsafe {
                        target_device.OpenSharedResource(
                            windows::Win32::Foundation::HANDLE(
                                handle_val as *mut core::ffi::c_void,
                            ),
                            &mut opened,
                        )
                    }
                    .context("打开解码器共享图集纹理失败")?;
                    let opened = opened.context("打开解码器共享图集纹理为空")?;
                    let sync: IDXGIKeyedMutex = opened.cast()?;
                    acquire_texture_sync(&sync, 100)?;
                    unsafe {
                        ctx.CopySubresourceRegion(dst_tex, 0, 0, 0, 0, &opened, surf.subresource(), None);
                        let _ = sync.ReleaseSync(0);
                    }
                } else {
                    let sync = acquire_owned_texture_sync(surf.texture(), 100)?;
                    unsafe {
                        ctx.CopySubresourceRegion(
                            dst_tex,
                            0,
                            0,
                            0,
                            0,
                            surf.texture(),
                            surf.subresource(),
                            None,
                        );
                        if let Some(s) = sync {
                            let _ = s.ReleaseSync(0);
                        }
                    }
                }

                self.pixel_format = surf.format();
                self.coded_size = surf.coded_size();
                self.visible_origin = surf.visible_origin();
                self.decoded_size = (hub_frame.width, hub_frame.height);
                self.color = hub_frame.color;
                self.rotation = hub_frame.rotation;
            }
            RenderSurface::CpuRgba8(pixels) => {
                if self.device.is_none() {
                    let (dev, ctx) = D3D11SurfaceWriter::new()?.create_renderer_device()?;
                    self.device_token = self.device_token.wrapping_add(1);
                    self.device = Some(dev);
                    self.context = Some(ctx);
                }
                let device = self.device.as_ref().unwrap();
                let context = self.context.as_ref().unwrap();
                let (w, h) = (hub_frame.width, hub_frame.height);
                let recreate = self
                    .cpu_upload
                    .as_ref()
                    .is_none_or(|(uw, uh, _)| *uw != w || *uh != h);
                if recreate {
                    let mut tex = None;
                    unsafe {
                        device.CreateTexture2D(
                            &D3D11_TEXTURE2D_DESC {
                                Width: w,
                                Height: h,
                                MipLevels: 1,
                                ArraySize: 1,
                                Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                                SampleDesc: DXGI_SAMPLE_DESC {
                                    Count: 1,
                                    Quality: 0,
                                },
                                Usage: D3D11_USAGE_DYNAMIC,
                                BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
                                CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
                                ..Default::default()
                            },
                            None,
                            Some(&mut tex),
                        )?;
                    }
                    self.cpu_upload = Some((w, h, tex.context("创建图集 CPU 上传纹理失败")?));
                }
                let (_, _, upload_tex) = self.cpu_upload.as_ref().unwrap();
                let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                unsafe {
                    context.Map(upload_tex, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&raw mut mapped))?;
                    let src = bytemuck::cast_slice::<crate::media::decoder::Rgba8, u8>(&pixels);
                    let src_pitch = (w as usize) * 4;
                    let dst_pitch = mapped.RowPitch as usize;
                    for row in 0..(h as usize) {
                        std::ptr::copy_nonoverlapping(
                            src.as_ptr().add(row * src_pitch),
                            (mapped.pData as *mut u8).add(row * dst_pitch),
                            src_pitch,
                        );
                    }
                    context.Unmap(upload_tex, 0);
                }
                self.texture = Some(upload_tex.clone());
                self.pixel_format = DXGI_FORMAT_R8G8B8A8_UNORM;
                self.coded_size = (w, h);
                self.visible_origin = (0, 0);
                self.decoded_size = (w, h);
                self.color = RenderColor::default();
                self.rotation = hub_frame.rotation;
            }
        }
        self.uploaded_generation = generation;
        Ok(())
    }
}

pub(crate) struct WindowsAtlasTarget {
    hwnd: HWND,
    device_token: u64,
    swap_chain: IDXGISwapChain1,
    backbuffer: Option<ID3D11Texture2D>,
    render_target: Option<ID3D11RenderTargetView>,
    video_renderer: VideoShaderRenderer,
    size: PhysicalSize<u32>,
}

impl WindowsAtlasTarget {
    fn create(
        hwnd: HWND,
        size: PhysicalSize<u32>,
        device: &ID3D11Device,
        device_token: u64,
    ) -> Result<Self> {
        let creation = create_swap_chain(device, hwnd, size)?;
        let (backbuffer, render_target) = create_backbuffer(device, &creation.swap_chain)?;
        let video_renderer = VideoShaderRenderer::new(device)?;
        Ok(Self {
            hwnd,
            device_token,
            swap_chain: creation.swap_chain,
            backbuffer: Some(backbuffer),
            render_target: Some(render_target),
            video_renderer,
            size: PhysicalSize::new(size.width.max(1), size.height.max(1)),
        })
    }

    pub(crate) fn resize(&mut self, device: &ID3D11Device, size: PhysicalSize<u32>) -> Result<()> {
        let w = size.width.max(1);
        let h = size.height.max(1);
        if self.size.width == w && self.size.height == h {
            return Ok(());
        }
        self.render_target = None;
        self.backbuffer = None;
        unsafe {
            self.swap_chain
                .ResizeBuffers(0, w, h, DXGI_FORMAT_UNKNOWN, DXGI_SWAP_CHAIN_FLAG(0))?;
        }
        let (backbuffer, render_target) = create_backbuffer(device, &self.swap_chain)?;
        self.backbuffer = Some(backbuffer);
        self.render_target = Some(render_target);
        self.size = PhysicalSize::new(w, h);
        Ok(())
    }

    pub(crate) fn render(
        target_slot: &mut Option<Self>,
        hwnd: HWND,
        size: PhysicalSize<u32>,
        shared: &SharedAtlasD3d11,
        atlas_w: u32,
        atlas_h: u32,
        slot: &AtlasSlot,
    ) -> Result<()> {
        let (Some(device), Some(context), Some(texture)) =
            (&shared.device, &shared.context, &shared.texture)
        else {
            return Ok(());
        };
        if target_slot
            .as_ref()
            .is_some_and(|t| t.device_token != shared.device_token)
        {
            *target_slot = None;
        }
        if target_slot.is_none() {
            *target_slot = Some(Self::create(hwnd, size, device, shared.device_token)?);
        }
        let target = target_slot.as_mut().unwrap();
        if let Err(err) = target.resize(device, size) {
            if is_device_lost(&err) {
                *target_slot = None;
                return Ok(());
            }
            return Err(err);
        }
        let Some(rtv) = target.render_target.as_ref() else {
            return Ok(());
        };

        // 若主机端编码按画质缩放了整张图集，按比例换算当前解码帧内的槽位像素坐标。
        let sx = shared.decoded_size.0 as f32 / atlas_w.max(1) as f32;
        let sy = shared.decoded_size.1 as f32 / atlas_h.max(1) as f32;
        let vis_x = shared.visible_origin.0 + ((slot.atlas_x as f32 * sx).round() as u32);
        let vis_y = shared.visible_origin.1 + ((slot.atlas_y as f32 * sy).round() as u32);
        let max_w = shared.coded_size.0.saturating_sub(vis_x).max(2);
        let max_h = shared.coded_size.1.saturating_sub(vis_y).max(2);
        let crop_w = ((slot.atlas_w as f32 * sx).round() as u32).clamp(2, max_w);
        let crop_h = ((slot.atlas_h as f32 * sy).round() as u32).clamp(2, max_h);

        unsafe {
            context.ClearRenderTargetView(rtv, &[0.0, 0.0, 0.0, 1.0]);
        }
        target.video_renderer.draw(
            device,
            context,
            rtv,
            texture,
            VideoTextureView {
                color: shared.color,
                array_slice: 0,
                input_format: shared.pixel_format,
                visible_x: vis_x,
                visible_y: vis_y,
                coded_width: shared.coded_size.0,
                coded_height: shared.coded_size.1,
                width: crop_w,
                height: crop_h,
                rotation: shared.rotation,
            },
            target.size,
            0,
        )?;
        unsafe {
            let _ = target.swap_chain.Present(0, DXGI_PRESENT(0));
        }
        Ok(())
    }
}
