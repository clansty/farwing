//! The video layer drawn underneath the egui chrome on Linux.
//!
//! Decoded frames arrive either as NV12, which is converted to RGB by the
//! fragment shader, or as RGBA when the decoder produced 4:4:4 and the CPU
//! already converted it. Keeping NV12 on the GPU saves both the conversion and
//! two thirds of the upload: a 2560x1600 frame is 6 MiB instead of 16 MiB.
//!
//! The quad is letterboxed into the content area and can be rotated by the
//! multiples of 90 degrees the remote display reports.
use anyhow::{Context, Result};
use wgpu::util::DeviceExt;

/// Where the video sits inside the window, in physical pixels.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct VideoPlacement {
    pub(crate) x: f32,
    pub(crate) y: f32,
    pub(crate) width: f32,
    pub(crate) height: f32,
    /// Clockwise rotation in degrees: 0, 90, 180 or 270.
    pub(crate) rotation: u16,
}

#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct Uniform {
    /// Quad rect in clip space: offset then half-extent.
    offset: [f32; 2],
    extent: [f32; 2],
    /// Texture-space rotation matrix, column major.
    rotation: [f32; 4],
    /// 采样用的子矩形：`xy` 是原点、`zw` 是缩放（都是纹理空间的 0..1）。
    /// 零拷贝那条路拿到的纹理是解码用的 **coded** 尺寸（1080p 实际是 1088 高，
    /// 左边/上边还可能被 SPS 裁掉），可见区只是它的一块，得按这个矩形取。
    /// CPU 那条路拷出来的就是紧致的可见区，恒为 (0, 0, 1, 1)。
    source: [f32; 4],
    /// Affine YUV to RGB rows, one per colour component.
    transform: [[f32; 4]; 3],
    /// `[width_px, height_px, corner_radius_px, 0.0]`，用于弹出菜单圆角遮罩。
    rect_px: [f32; 4],
}

/// A pipeline and the bind group layout its frames are bound with.
struct Program {
    pipeline: wgpu::RenderPipeline,
    layout: wgpu::BindGroupLayout,
}

enum Planes {
    Rgba(wgpu::Texture),
    Nv12 {
        luma: wgpu::Texture,
        chroma: wgpu::Texture,
    },
}

struct Frame {
    planes: Planes,
    bind_group_linear: wgpu::BindGroup,
    bind_group_nearest: wgpu::BindGroup,
    width: u32,
    height: u32,
    /// 采样矩形，见 `Uniform::source`。
    source: [f32; 4],
    /// 这张帧的纹理是从解码器的 dma-buf 导进来的：只读、不能 `write_plane` 复用，
    /// 而且要一直握着 `dmabuf`——里面的 surface 租约决定了解码器什么时候能再拿这张
    /// surface 去解下一帧。
    imported: bool,
    dmabuf: Option<crate::platform::decoder::DmaBufFrame>,
}

/// 紧致纹理的采样矩形：整张。
const FULL_SOURCE: [f32; 4] = [0.0, 0.0, 1.0, 1.0];

impl Frame {
    const fn is_nv12(&self) -> bool {
        matches!(self.planes, Planes::Nv12 { .. })
    }
}

pub(crate) struct VideoLayer {
    rgba: Program,
    nv12: Program,
    sampler: wgpu::Sampler,
    nearest_sampler: wgpu::Sampler,
    uniform: wgpu::Buffer,
    frame: Option<Frame>,
}

impl VideoLayer {
    pub(crate) fn new(device: &wgpu::Device, format: wgpu::TextureFormat) -> Self {
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("openuuyc-video"),
            source: wgpu::ShaderSource::Wgsl(std::borrow::Cow::Borrowed(SHADER)),
        });
        let rgba = Program::new(device, &module, format, "fs_rgba", 1);
        let nv12 = Program::new(device, &module, format, "fs_nv12", 2);
        let uniform = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("openuuyc-video"),
            contents: bytemuck::bytes_of(&Uniform {
                offset: [0.0, 0.0],
                extent: [1.0, 1.0],
                rotation: [1.0, 0.0, 0.0, 1.0],
                source: FULL_SOURCE,
                transform: [[0.0; 4]; 3],
                rect_px: [0.0; 4],
            }),
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
        });
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("openuuyc-video"),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        let nearest_sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("openuuyc-video-nearest"),
            mag_filter: wgpu::FilterMode::Nearest,
            min_filter: wgpu::FilterMode::Nearest,
            ..Default::default()
        });
        Self {
            rgba,
            nv12,
            sampler,
            nearest_sampler,
            uniform,
            frame: None,
        }
    }

    pub(crate) fn has_frame(&self) -> bool {
        self.frame.is_some()
    }

    pub(crate) fn clear(&mut self) {
        self.frame = None;
    }

    /// `pixels` is tightly packed RGBA8, `width * height` entries.
    pub(crate) fn upload_rgba(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        width: u32,
        height: u32,
        pixels: &[u8],
    ) -> Result<()> {
        anyhow::ensure!(
            width > 0 && height > 0 && pixels.len() >= (width as usize * height as usize * 4),
            "视频帧尺寸与数据不匹配"
        );
        let reuse = matches!(
            &self.frame,
            Some(frame) if !frame.is_nv12() && frame.width == width && frame.height == height
        );
        if !reuse {
            let texture = plane(device, width, height, wgpu::TextureFormat::Rgba8Unorm);
            let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
            let bind_group_linear = device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("openuuyc-video-rgba"),
                layout: &self.rgba.layout,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: self.uniform.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: wgpu::BindingResource::TextureView(&view),
                    },
                    wgpu::BindGroupEntry {
                        binding: 2,
                        resource: wgpu::BindingResource::Sampler(&self.sampler),
                    },
                ],
            });
            let bind_group_nearest = device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("openuuyc-video-rgba-nearest"),
                layout: &self.rgba.layout,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: self.uniform.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: wgpu::BindingResource::TextureView(&view),
                    },
                    wgpu::BindGroupEntry {
                        binding: 2,
                        resource: wgpu::BindingResource::Sampler(&self.nearest_sampler),
                    },
                ],
            });
            self.frame = Some(Frame {
                planes: Planes::Rgba(texture),
                bind_group_linear,
                bind_group_nearest,
                width,
                height,
                source: FULL_SOURCE,
                imported: false,
                dmabuf: None,
            });
        }
        let Some(Frame {
            planes: Planes::Rgba(texture),
            ..
        }) = self.frame.as_ref()
        else {
            anyhow::bail!("视频纹理不可用");
        };
        write_plane(queue, texture, width, height, 4, pixels);
        Ok(())
    }

    /// `data` is packed NV12: a `width * height` luma plane followed by an
    /// interleaved CbCr plane at half resolution.
    pub(crate) fn upload_nv12(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        width: u32,
        height: u32,
        data: &[u8],
    ) -> Result<()> {
        let chroma_height = height.div_ceil(2);
        let chroma_width = width.div_ceil(2);
        let luma_bytes = width as usize * height as usize;
        anyhow::ensure!(
            width > 0
                && height > 0
                && data.len() >= luma_bytes + chroma_width as usize * chroma_height as usize * 2,
            "视频帧尺寸与数据不匹配"
        );
        // 导入进来的帧只读，不能当上传目标复用。
        let reuse = matches!(
            &self.frame,
            Some(frame)
                if frame.is_nv12()
                    && !frame.imported
                    && frame.width == width
                    && frame.height == height
        );
        if !reuse {
            let luma = plane(device, width, height, wgpu::TextureFormat::R8Unorm);
            let chroma = plane(
                device,
                chroma_width,
                chroma_height,
                wgpu::TextureFormat::Rg8Unorm,
            );
            let luma_view = luma.create_view(&wgpu::TextureViewDescriptor::default());
            let chroma_view = chroma.create_view(&wgpu::TextureViewDescriptor::default());
            let bind_group_linear = device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("openuuyc-video-nv12"),
                layout: &self.nv12.layout,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: self.uniform.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: wgpu::BindingResource::TextureView(&luma_view),
                    },
                    wgpu::BindGroupEntry {
                        binding: 2,
                        resource: wgpu::BindingResource::Sampler(&self.sampler),
                    },
                    wgpu::BindGroupEntry {
                        binding: 3,
                        resource: wgpu::BindingResource::TextureView(&chroma_view),
                    },
                ],
            });
            let bind_group_nearest = device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("openuuyc-video-nv12-nearest"),
                layout: &self.nv12.layout,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: self.uniform.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: wgpu::BindingResource::TextureView(&luma_view),
                    },
                    wgpu::BindGroupEntry {
                        binding: 2,
                        resource: wgpu::BindingResource::Sampler(&self.nearest_sampler),
                    },
                    wgpu::BindGroupEntry {
                        binding: 3,
                        resource: wgpu::BindingResource::TextureView(&chroma_view),
                    },
                ],
            });
            self.frame = Some(Frame {
                planes: Planes::Nv12 { luma, chroma },
                bind_group_linear,
                bind_group_nearest,
                width,
                height,
                source: FULL_SOURCE,
                imported: false,
                dmabuf: None,
            });
        }
        let Some(Frame {
            planes: Planes::Nv12 { luma, chroma },
            ..
        }) = self.frame.as_ref()
        else {
            anyhow::bail!("视频纹理不可用");
        };
        write_plane(queue, luma, width, height, 1, &data[..luma_bytes]);
        write_plane(
            queue,
            chroma,
            chroma_width,
            chroma_height,
            2,
            &data[luma_bytes..],
        );
        Ok(())
    }

    /// 直接把解码器给的 dma-buf 导成两张 NV12 纹理，不再经 CPU。
    ///
    /// 平面 0（Y）是 `R8`、平面 1（色度）是 `R8G8`，各自的偏移与行距照搬驱动给的
    /// 描述；纹理尺寸是 **coded** 尺寸，可见区只是其中一块，所以 `source` 按
    /// 原点/缩放算出来，采样时由顶点着色器套上（见 `Uniform::source`）。
    ///
    /// `initial_state` 必须填与用途相同的值：填 `UNINITIALIZED` 会被当成「内容可以
    /// 丢弃」，第一次转换就把 VA-API 已经写好的画面丢了。
    pub(crate) fn import_nv12(
        &mut self,
        device: &wgpu::Device,
        frame: crate::platform::decoder::DmaBufFrame,
    ) -> Result<()> {
        anyhow::ensure!(
            frame.width > 0 && frame.height > 0 && frame.origin.0 % 2 == 0 && frame.origin.1 % 2 == 0,
            "零拷贝帧的尺寸或裁剪原点不合法"
        );
        let coded = (frame.planes[0].width, frame.planes[0].height);
        anyhow::ensure!(coded.0 > 0 && coded.1 > 0, "零拷贝帧的 coded 尺寸不合法");
        let plane = |index: usize, format: wgpu::TextureFormat| -> Result<wgpu::Texture> {
            let plane = &frame.planes[index];
            let size = wgpu::Extent3d {
                width: plane.width,
                height: plane.height,
                depth_or_array_layers: 1,
            };
            let descriptor = wgpu::hal::TextureDescriptor {
                label: Some("openuuyc-video-dmabuf"),
                size,
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format,
                usage: wgpu::TextureUses::RESOURCE,
                memory_flags: wgpu::hal::MemoryFlags::empty(),
                view_formats: Vec::new(),
            };
            let handle = unsafe { device.as_hal::<wgpu::hal::api::Vulkan>() }
                .context("导入 dma-buf 需要 Vulkan 设备")?;
            let imported = unsafe {
                handle.texture_from_dmabuf_fd(
                    plane.fd.try_clone().context("复制 dma-buf 描述符失败")?,
                    &descriptor,
                    plane.modifier,
                    plane.pitch,
                    plane.offset,
                )
            }
            .map_err(|error| anyhow::anyhow!("导入 dma-buf 失败：{error:?}"))?;
            Ok(unsafe {
                device.create_texture_from_hal::<wgpu::hal::api::Vulkan>(
                    imported,
                    &wgpu::TextureDescriptor {
                        label: Some("openuuyc-video-dmabuf"),
                        size,
                        mip_level_count: 1,
                        sample_count: 1,
                        dimension: wgpu::TextureDimension::D2,
                        format,
                        usage: wgpu::TextureUsages::TEXTURE_BINDING,
                        view_formats: &[],
                    },
                    wgpu::TextureUses::RESOURCE,
                )
            })
        };
        let luma = plane(0, wgpu::TextureFormat::R8Unorm)?;
        let chroma = plane(1, wgpu::TextureFormat::Rg8Unorm)?;
        let luma_view = luma.create_view(&wgpu::TextureViewDescriptor::default());
        let chroma_view = chroma.create_view(&wgpu::TextureViewDescriptor::default());
        let bind_group_linear = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("openuuyc-video-nv12"),
            layout: &self.nv12.layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: self.uniform.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(&luma_view),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::Sampler(&self.sampler),
                },
                wgpu::BindGroupEntry {
                    binding: 3,
                    resource: wgpu::BindingResource::TextureView(&chroma_view),
                },
            ],
        });
        let bind_group_nearest = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("openuuyc-video-nv12-nearest"),
            layout: &self.nv12.layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: self.uniform.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(&luma_view),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::Sampler(&self.nearest_sampler),
                },
                wgpu::BindGroupEntry {
                    binding: 3,
                    resource: wgpu::BindingResource::TextureView(&chroma_view),
                },
            ],
        });
        self.frame = Some(Frame {
            planes: Planes::Nv12 { luma, chroma },
            bind_group_linear,
            bind_group_nearest,
            width: frame.width,
            height: frame.height,
            source: [
                frame.origin.0 as f32 / coded.0 as f32,
                frame.origin.1 as f32 / coded.1 as f32,
                frame.width as f32 / coded.0 as f32,
                frame.height as f32 / coded.1 as f32,
            ],
            imported: true,
            dmabuf: Some(frame),
        });
        Ok(())
    }

    pub(crate) fn draw(
        &self,
        queue: &wgpu::Queue,
        pass: &mut wgpu::RenderPass<'static>,
        target: (u32, u32),
        placement: VideoPlacement,
        transform: [[f32; 4]; 3],
    ) {
        let (Some(frame), true) = (self.frame.as_ref(), target.0 > 0 && target.1 > 0) else {
            return;
        };
        let width = target.0 as f32;
        let height = target.1 as f32;
        // Clip space is [-1, 1] with y up; the placement is in pixels with y down.
        let center_x = (placement.x + placement.width / 2.0) / width * 2.0 - 1.0;
        let center_y = 1.0 - (placement.y + placement.height / 2.0) / height * 2.0;
        let rotation = uv_rotation(placement.rotation);
        queue.write_buffer(
            &self.uniform,
            0,
            bytemuck::bytes_of(&Uniform {
                offset: [center_x, center_y],
                extent: [placement.width / width, placement.height / height],
                rotation,
                source: frame.source,
                transform,
                rect_px: [placement.width, placement.height, 0.0, 0.0],
            }),
        );
        let program = if frame.is_nv12() {
            &self.nv12
        } else {
            &self.rgba
        };
        pass.set_pipeline(&program.pipeline);
        let use_nearest = is_one_to_one_placement(
            frame.width,
            frame.height,
            frame.source,
            placement,
        );
        let bind_group = if use_nearest {
            &frame.bind_group_nearest
        } else {
            &frame.bind_group_linear
        };
        pass.set_bind_group(0, bind_group, &[]);
        pass.draw(0..4, 0..1);
    }
}

impl Program {
    fn new(
        device: &wgpu::Device,
        module: &wgpu::ShaderModule,
        format: wgpu::TextureFormat,
        entry_point: &str,
        planes: u32,
    ) -> Self {
        let mut entries = vec![
            wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
                count: None,
            },
            wgpu::BindGroupLayoutEntry {
                binding: 1,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Texture {
                    sample_type: wgpu::TextureSampleType::Float { filterable: true },
                    view_dimension: wgpu::TextureViewDimension::D2,
                    multisampled: false,
                },
                count: None,
            },
            wgpu::BindGroupLayoutEntry {
                binding: 2,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                count: None,
            },
        ];
        if planes > 1 {
            entries.push(wgpu::BindGroupLayoutEntry {
                binding: 3,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Texture {
                    sample_type: wgpu::TextureSampleType::Float { filterable: true },
                    view_dimension: wgpu::TextureViewDimension::D2,
                    multisampled: false,
                },
                count: None,
            });
        }
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("openuuyc-video"),
            entries: &entries,
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("openuuyc-video"),
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("openuuyc-video"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module,
                entry_point: Some("vs_main"),
                buffers: &[],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module,
                entry_point: Some(entry_point),
                targets: &[Some(wgpu::ColorTargetState {
                    format,
                    blend: Some(wgpu::BlendState::ALPHA_BLENDING),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            }),
            primitive: wgpu::PrimitiveState {
                topology: wgpu::PrimitiveTopology::TriangleStrip,
                ..Default::default()
            },
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview_mask: None,
            cache: None,
        });
        Self { pipeline, layout }
    }
}

fn plane(
    device: &wgpu::Device,
    width: u32,
    height: u32,
    format: wgpu::TextureFormat,
) -> wgpu::Texture {
    device.create_texture(&wgpu::TextureDescriptor {
        label: Some("openuuyc-video"),
        size: wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    })
}

fn write_plane(
    queue: &wgpu::Queue,
    texture: &wgpu::Texture,
    width: u32,
    height: u32,
    bytes_per_texel: u32,
    data: &[u8],
) {
    let needed = (width * bytes_per_texel) as usize * height as usize;
    queue.write_texture(
        wgpu::TexelCopyTextureInfo {
            texture,
            mip_level: 0,
            origin: wgpu::Origin3d::ZERO,
            aspect: wgpu::TextureAspect::All,
        },
        &data[..needed],
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(width * bytes_per_texel),
            rows_per_image: Some(height),
        },
        wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
    );
}

/// 屏幕方向 → 纹理坐标的旋转矩阵（列主序，和着色器里 `mat2x2` 的写法一致）。
///
/// 这里的角度是「把画面顺时针转这么多」（CVO/WebRTC 的约定，Windows 那条路就是这么
/// 用的）；而着色器算的是**采样**用的 uv，也就是画面变换的逆，所以 90 度对应的是逆时针
/// 那个矩阵。写成顺时针会让转过 90°/270° 的被控屏在 Linux 主控上整体差 180°——
/// 0°/180° 两个方向一样，所以只有那两档会看出来。
fn uv_rotation(degrees: u16) -> [f32; 4] {
    match degrees % 360 {
        90 => [0.0, -1.0, 1.0, 0.0],
        180 => [-1.0, 0.0, 0.0, -1.0],
        270 => [0.0, 1.0, -1.0, 0.0],
        _ => [1.0, 0.0, 0.0, 1.0],
    }
}

const SHADER: &str = r#"
struct Uniform {
    offset: vec2<f32>,
    extent: vec2<f32>,
    rotation: vec4<f32>,
    source: vec4<f32>,
    transform0: vec4<f32>,
    transform1: vec4<f32>,
    transform2: vec4<f32>,
    rect_px: vec4<f32>,
};

@group(0) @binding(0) var<uniform> settings: Uniform;
@group(0) @binding(1) var plane0: texture_2d<f32>;
@group(0) @binding(2) var plane_sampler: sampler;

struct VertexOutput {
    @builtin(position) position: vec4<f32>,
    @location(0) uv: vec2<f32>,
    @location(1) local_uv: vec2<f32>,
};

@vertex
fn vs_main(@builtin(vertex_index) index: u32) -> VertexOutput {
    // Triangle strip over the unit quad: (0,0) (1,0) (0,1) (1,1).
    let corner = vec2<f32>(f32(index & 1u), f32((index >> 1u) & 1u));
    // Clip space has y up while the placement and the texture have y down.
    let centered = vec2<f32>(corner.x * 2.0 - 1.0, 1.0 - corner.y * 2.0);
    var out: VertexOutput;
    out.position = vec4<f32>(settings.offset + centered * settings.extent, 0.0, 1.0);
    // Rotate around the texture centre, then move back into [0, 1].
    let matrix = mat2x2<f32>(
        settings.rotation.x, settings.rotation.y,
        settings.rotation.z, settings.rotation.w,
    );
    let rotated = matrix * (corner - vec2<f32>(0.5, 0.5));
    let unit = rotated + vec2<f32>(0.5, 0.5);
    // coded 纹理上只取可见的那一块（见 Rust 侧 `Uniform::source`）。
    out.uv = settings.source.xy + unit * settings.source.zw;
    out.local_uv = corner;
    return out;
}

fn corner_mask(local_uv: vec2<f32>) -> f32 {
    let r = settings.rect_px.z;
    if (r <= 0.5) {
        return 1.0;
    }
    let half_size = max(settings.rect_px.xy * 0.5, vec2<f32>(1.0));
    let p = abs(local_uv * settings.rect_px.xy - half_size) - (half_size - vec2<f32>(r));
    let dist = length(max(p, vec2<f32>(0.0))) + min(max(p.x, p.y), 0.0) - r;
    // 略微收紧 0.5px 避免 4:2:0 采样时外围黑色留边渗入圆角抗锯齿边缘。
    return clamp(-dist - 0.5, 0.0, 1.0);
}

@fragment
fn fs_rgba(in: VertexOutput) -> @location(0) vec4<f32> {
    let c = textureSample(plane0, plane_sampler, in.uv);
    return vec4<f32>(c.rgb, c.a * corner_mask(in.local_uv));
}

@group(0) @binding(3) var plane1: texture_2d<f32>;

@fragment
fn fs_nv12(in: VertexOutput) -> @location(0) vec4<f32> {
    let luma = textureSample(plane0, plane_sampler, in.uv).r;
    let chroma = textureSample(plane1, plane_sampler, in.uv).rg;
    let yuv = vec4<f32>(luma, chroma.r, chroma.g, 1.0);
    let rgb = vec3<f32>(
        dot(settings.transform0, yuv),
        dot(settings.transform1, yuv),
        dot(settings.transform2, yuv),
    );
    return vec4<f32>(clamp(rgb, vec3<f32>(0.0), vec3<f32>(1.0)), corner_mask(in.local_uv));
}
"#;

#[cfg(test)]
mod tests {
    use super::uv_rotation;

    /// 屏幕四角的 `corner`（和顶点着色器里一样：左上、右上、左下、右下）各采到纹理的哪一点。
    fn sampled_corners(degrees: u16) -> [(f32, f32); 4] {
        let matrix = uv_rotation(degrees);
        [(0.0, 0.0), (1.0, 0.0), (0.0, 1.0), (1.0, 1.0)].map(|(x, y)| {
            let (dx, dy) = (x - 0.5, y - 0.5);
            (
                matrix[0] * dx + matrix[2] * dy + 0.5,
                matrix[1] * dx + matrix[3] * dy + 0.5,
            )
        })
    }

    fn same(a: (f32, f32), b: (f32, f32)) -> bool {
        (a.0 - b.0).abs() < 1e-6 && (a.1 - b.1).abs() < 1e-6
    }

    /// 报的是「顺时针转多少」，画面就得顺时针转：90 度时屏幕左上角采到的是纹理左下角
    /// （顺时针转 90° 正是把左下角转到左上角），270 度反过来。写反了整幅画差 180°。
    #[test]
    fn a_clockwise_angle_turns_the_picture_clockwise() {
        let corners = sampled_corners(90);
        assert!(same(corners[0], (0.0, 1.0)), "{corners:?}");
        assert!(same(corners[1], (0.0, 0.0)), "{corners:?}");
        let corners = sampled_corners(270);
        assert!(same(corners[0], (1.0, 0.0)), "{corners:?}");
        assert!(same(corners[1], (1.0, 1.0)), "{corners:?}");
        // 0 和 180 两个方向一样，只钉住它们的落点。
        assert!(same(sampled_corners(0)[0], (0.0, 0.0)));
        assert!(same(sampled_corners(180)[0], (1.0, 1.0)));
    }
}

enum SharedAtlasViews {
    Rgba {
        texture: wgpu::Texture,
        view: wgpu::TextureView,
    },
    Nv12 {
        luma: wgpu::Texture,
        luma_view: wgpu::TextureView,
        chroma: wgpu::Texture,
        chroma_view: wgpu::TextureView,
    },
}

struct SharedAtlasFrame {
    views: SharedAtlasViews,
    width: u32,
    height: u32,
    source: [f32; 4],
    transform: [[f32; 4]; 3],
    imported: bool,
    _dmabuf: Option<crate::platform::decoder::DmaBufFrame>,
}

/// 跨窗口共享的单图集 GPU 纹理，按帧代次去重上传或单次导入 `DmaBufFrame`。
pub(crate) struct SharedAtlasTexture {
    sampler: wgpu::Sampler,
    uploaded_generation: u64,
    texture_generation: u64,
    frame: Option<SharedAtlasFrame>,
}

impl SharedAtlasTexture {
    pub(crate) fn new(device: &wgpu::Device) -> Self {
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("openuuyc-atlas"),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        Self {
            sampler,
            uploaded_generation: 0,
            texture_generation: 0,
            frame: None,
        }
    }

    pub(crate) fn clear(&mut self) {
        self.frame = None;
        self.uploaded_generation = 0;
        self.texture_generation = self.texture_generation.wrapping_add(1);
    }

    pub(crate) fn frame_size(&self) -> Option<(u32, u32)> {
        self.frame.as_ref().map(|f| (f.width, f.height))
    }

    pub(crate) fn sync_frame(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        generation: u64,
        hub_frame: &crate::features::window_atlas::client::AtlasHubFrame,
    ) -> Result<()> {
        if generation == self.uploaded_generation && self.frame.is_some() {
            return Ok(());
        }
        let surface = {
            let mut guard = hub_frame
                .surface
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            guard.take()
        };
        let Some(surface) = surface else {
            return Ok(());
        };
        let transform = hub_frame.color.transform(8);
        match surface {
            crate::media::decoder::RenderSurface::CpuRgba8(pixels) => {
                let bytes = bytemuck::cast_slice::<crate::media::decoder::Rgba8, u8>(&pixels);
                let reuse = matches!(
                    &self.frame,
                    Some(f) if matches!(f.views, SharedAtlasViews::Rgba { .. })
                        && !f.imported
                        && f.width == hub_frame.width
                        && f.height == hub_frame.height
                );
                if !reuse {
                    let texture = plane(
                        device,
                        hub_frame.width,
                        hub_frame.height,
                        wgpu::TextureFormat::Rgba8Unorm,
                    );
                    let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
                    self.texture_generation = self.texture_generation.wrapping_add(1);
                    self.frame = Some(SharedAtlasFrame {
                        views: SharedAtlasViews::Rgba { texture, view },
                        width: hub_frame.width,
                        height: hub_frame.height,
                        source: FULL_SOURCE,
                        transform,
                        imported: false,
                        _dmabuf: None,
                    });
                }
                let f = self.frame.as_mut().unwrap();
                f.transform = transform;
                if let SharedAtlasViews::Rgba { texture, .. } = &f.views {
                    write_plane(queue, texture, hub_frame.width, hub_frame.height, 4, bytes);
                }
            }
            crate::media::decoder::RenderSurface::CpuNv12 { data, color } => {
                let transform = color.transform(8);
                let chroma_w = hub_frame.width.div_ceil(2);
                let chroma_h = hub_frame.height.div_ceil(2);
                let luma_bytes = hub_frame.width as usize * hub_frame.height as usize;
                let reuse = matches!(
                    &self.frame,
                    Some(f) if matches!(f.views, SharedAtlasViews::Nv12 { .. })
                        && !f.imported
                        && f.width == hub_frame.width
                        && f.height == hub_frame.height
                );
                if !reuse {
                    let luma = plane(
                        device,
                        hub_frame.width,
                        hub_frame.height,
                        wgpu::TextureFormat::R8Unorm,
                    );
                    let chroma = plane(device, chroma_w, chroma_h, wgpu::TextureFormat::Rg8Unorm);
                    let luma_view = luma.create_view(&wgpu::TextureViewDescriptor::default());
                    let chroma_view = chroma.create_view(&wgpu::TextureViewDescriptor::default());
                    self.texture_generation = self.texture_generation.wrapping_add(1);
                    self.frame = Some(SharedAtlasFrame {
                        views: SharedAtlasViews::Nv12 {
                            luma,
                            luma_view,
                            chroma,
                            chroma_view,
                        },
                        width: hub_frame.width,
                        height: hub_frame.height,
                        source: FULL_SOURCE,
                        transform,
                        imported: false,
                        _dmabuf: None,
                    });
                }
                let f = self.frame.as_mut().unwrap();
                f.transform = transform;
                if let SharedAtlasViews::Nv12 { luma, chroma, .. } = &f.views {
                    write_plane(
                        queue,
                        luma,
                        hub_frame.width,
                        hub_frame.height,
                        1,
                        &data[..luma_bytes],
                    );
                    write_plane(queue, chroma, chroma_w, chroma_h, 2, &data[luma_bytes..]);
                }
            }
            crate::media::decoder::RenderSurface::DmaBuf {
                mut frame,
                color,
            } => {
                let Some(dmabuf) = frame.take() else {
                    return Ok(());
                };
                let transform = color.transform(8);
                let coded = (dmabuf.planes[0].width, dmabuf.planes[0].height);
                anyhow::ensure!(
                    dmabuf.width > 0 && dmabuf.height > 0 && coded.0 > 0 && coded.1 > 0,
                    "零拷贝图集帧尺寸不合法"
                );
                let import_plane = |index: usize, format: wgpu::TextureFormat| -> Result<wgpu::Texture> {
                    let p = &dmabuf.planes[index];
                    let size = wgpu::Extent3d {
                        width: p.width,
                        height: p.height,
                        depth_or_array_layers: 1,
                    };
                    let descriptor = wgpu::hal::TextureDescriptor {
                        label: Some("openuuyc-atlas-dmabuf"),
                        size,
                        mip_level_count: 1,
                        sample_count: 1,
                        dimension: wgpu::TextureDimension::D2,
                        format,
                        usage: wgpu::TextureUses::RESOURCE,
                        memory_flags: wgpu::hal::MemoryFlags::empty(),
                        view_formats: Vec::new(),
                    };
                    let handle = unsafe { device.as_hal::<wgpu::hal::api::Vulkan>() }
                        .context("导入 dma-buf 需要 Vulkan 设备")?;
                    let imported = unsafe {
                        handle.texture_from_dmabuf_fd(
                            p.fd.try_clone().context("复制 dma-buf 描述符失败")?,
                            &descriptor,
                            p.modifier,
                            p.pitch,
                            p.offset,
                        )
                    }
                    .map_err(|error| anyhow::anyhow!("导入 dma-buf 失败：{error:?}"))?;
                    Ok(unsafe {
                        device.create_texture_from_hal::<wgpu::hal::api::Vulkan>(
                            imported,
                            &wgpu::TextureDescriptor {
                                label: Some("openuuyc-atlas-dmabuf"),
                                size,
                                mip_level_count: 1,
                                sample_count: 1,
                                dimension: wgpu::TextureDimension::D2,
                                format,
                                usage: wgpu::TextureUsages::TEXTURE_BINDING,
                                view_formats: &[],
                            },
                            wgpu::TextureUses::RESOURCE,
                        )
                    })
                };
                let luma = import_plane(0, wgpu::TextureFormat::R8Unorm)?;
                let chroma = import_plane(1, wgpu::TextureFormat::Rg8Unorm)?;
                let luma_view = luma.create_view(&wgpu::TextureViewDescriptor::default());
                let chroma_view = chroma.create_view(&wgpu::TextureViewDescriptor::default());
                let source = [
                    dmabuf.origin.0 as f32 / coded.0 as f32,
                    dmabuf.origin.1 as f32 / coded.1 as f32,
                    dmabuf.width as f32 / coded.0 as f32,
                    dmabuf.height as f32 / coded.1 as f32,
                ];
                self.texture_generation = self.texture_generation.wrapping_add(1);
                self.frame = Some(SharedAtlasFrame {
                    views: SharedAtlasViews::Nv12 {
                        luma,
                        luma_view,
                        chroma,
                        chroma_view,
                    },
                    width: dmabuf.width,
                    height: dmabuf.height,
                    source,
                    transform,
                    imported: true,
                    _dmabuf: Some(dmabuf),
                });
            }
            #[cfg(windows)]
            crate::media::decoder::RenderSurface::D3D11(_) => {
                anyhow::bail!("Linux wgpu 渲染器不支持 D3D11 表面");
            }
        }
        self.uploaded_generation = generation;
        Ok(())
    }
}

/// 每个代理窗口持有的轻量裁剪绘制器，绑定到共享图集纹理。
pub(crate) struct AtlasWindowRenderer {
    rgba: Program,
    nv12: Program,
    main_uniform: wgpu::Buffer,
    overlay_uniforms: Vec<wgpu::Buffer>,
    cached_gen: u64,
    cached_main_bg: Option<(bool, wgpu::BindGroup)>,
    cached_overlay_bgs: Vec<(bool, wgpu::BindGroup)>,
}

fn create_atlas_uniform(device: &wgpu::Device, label: &str) -> wgpu::Buffer {
    device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
        label: Some(label),
        contents: bytemuck::bytes_of(&Uniform {
            offset: [0.0, 0.0],
            extent: [1.0, 1.0],
            rotation: [1.0, 0.0, 0.0, 1.0],
            source: FULL_SOURCE,
            transform: [[0.0; 4]; 3],
            rect_px: [0.0; 4],
        }),
        usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
    })
}

impl AtlasWindowRenderer {
    pub(crate) fn new(device: &wgpu::Device, format: wgpu::TextureFormat) -> Self {
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("openuuyc-atlas"),
            source: wgpu::ShaderSource::Wgsl(std::borrow::Cow::Borrowed(SHADER)),
        });
        let rgba = Program::new(device, &module, format, "fs_rgba", 1);
        let nv12 = Program::new(device, &module, format, "fs_nv12", 2);
        Self {
            rgba,
            nv12,
            main_uniform: create_atlas_uniform(device, "openuuyc-atlas-main"),
            overlay_uniforms: vec![create_atlas_uniform(device, "openuuyc-atlas-overlay")],
            cached_gen: 0,
            cached_main_bg: None,
            cached_overlay_bgs: Vec::new(),
        }
    }

    fn build_bind_group(
        &self,
        device: &wgpu::Device,
        shared: &SharedAtlasTexture,
        frame: &SharedAtlasFrame,
        uniform: &wgpu::Buffer,
    ) -> (bool, wgpu::BindGroup) {
        match &frame.views {
            SharedAtlasViews::Rgba { view, .. } => (
                false,
                device.create_bind_group(&wgpu::BindGroupDescriptor {
                    label: Some("openuuyc-atlas-rgba"),
                    layout: &self.rgba.layout,
                    entries: &[
                        wgpu::BindGroupEntry {
                            binding: 0,
                            resource: uniform.as_entire_binding(),
                        },
                        wgpu::BindGroupEntry {
                            binding: 1,
                            resource: wgpu::BindingResource::TextureView(view),
                        },
                        wgpu::BindGroupEntry {
                            binding: 2,
                            resource: wgpu::BindingResource::Sampler(&shared.sampler),
                        },
                    ],
                }),
            ),
            SharedAtlasViews::Nv12 {
                luma_view,
                chroma_view,
                ..
            } => (
                true,
                device.create_bind_group(&wgpu::BindGroupDescriptor {
                    label: Some("openuuyc-atlas-nv12"),
                    layout: &self.nv12.layout,
                    entries: &[
                        wgpu::BindGroupEntry {
                            binding: 0,
                            resource: uniform.as_entire_binding(),
                        },
                        wgpu::BindGroupEntry {
                            binding: 1,
                            resource: wgpu::BindingResource::TextureView(luma_view),
                        },
                        wgpu::BindGroupEntry {
                            binding: 2,
                            resource: wgpu::BindingResource::Sampler(&shared.sampler),
                        },
                        wgpu::BindGroupEntry {
                            binding: 3,
                            resource: wgpu::BindingResource::TextureView(chroma_view),
                        },
                    ],
                }),
            ),
        }
    }

    /// 按归一化 `slot_uv = [x, y, w, h]`（相对逻辑图集）复合裁剪并依次绘制主窗口与全部 Wayland 浮层。
    pub(crate) fn draw(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        pass: &mut wgpu::RenderPass<'static>,
        shared: &SharedAtlasTexture,
        target: (u32, u32),
        main_placement: VideoPlacement,
        main_uv: [f32; 4],
        overlays: &[(VideoPlacement, [f32; 4], f32)],
    ) {
        let Some(frame) = shared.frame.as_ref() else {
            return;
        };
        if target.0 == 0 || target.1 == 0 {
            return;
        }
        while self.overlay_uniforms.len() < overlays.len() {
            self.overlay_uniforms
                .push(create_atlas_uniform(device, "openuuyc-atlas-overlay"));
        }
        if self.cached_gen != shared.texture_generation || self.cached_main_bg.is_none() {
            self.cached_main_bg =
                Some(self.build_bind_group(device, shared, frame, &self.main_uniform));
            self.cached_overlay_bgs.clear();
            self.cached_gen = shared.texture_generation;
        }
        while self.cached_overlay_bgs.len() < self.overlay_uniforms.len() {
            let idx = self.cached_overlay_bgs.len();
            self.cached_overlay_bgs.push(self.build_bind_group(
                device,
                shared,
                frame,
                &self.overlay_uniforms[idx],
            ));
        }

        let draw_one = |uniform: &wgpu::Buffer,
                        bg: &(bool, wgpu::BindGroup),
                        placement: VideoPlacement,
                        slot_uv: [f32; 4],
                        corner_radius_px: f32,
                        pass: &mut wgpu::RenderPass<'static>| {
            let width = target.0 as f32;
            let height = target.1 as f32;
            let center_x = (placement.x + placement.width / 2.0) / width * 2.0 - 1.0;
            let center_y = 1.0 - (placement.y + placement.height / 2.0) / height * 2.0;
            // 把可见区基准 source（含 dma-buf coded 裁剪）与图集内槽位矩形复合。
            let source = [
                frame.source[0] + slot_uv[0] * frame.source[2],
                frame.source[1] + slot_uv[1] * frame.source[3],
                slot_uv[2] * frame.source[2],
                slot_uv[3] * frame.source[3],
            ];
            queue.write_buffer(
                uniform,
                0,
                bytemuck::bytes_of(&Uniform {
                    offset: [center_x, center_y],
                    extent: [placement.width / width, placement.height / height],
                    rotation: uv_rotation(placement.rotation),
                    source,
                    transform: frame.transform,
                    rect_px: [placement.width, placement.height, corner_radius_px, 0.0],
                }),
            );
            let program = if bg.0 { &self.nv12 } else { &self.rgba };
            pass.set_pipeline(&program.pipeline);
            pass.set_bind_group(0, &bg.1, &[]);
            pass.draw(0..4, 0..1);
        };

        if let Some(bg) = self.cached_main_bg.as_ref() {
            draw_one(&self.main_uniform, bg, main_placement, main_uv, 0.0, pass);
        }
        for (i, &(ov_placement, ov_uv, corner_radius_px)) in overlays.iter().enumerate() {
            if let (Some(uniform), Some(bg)) = (
                self.overlay_uniforms.get(i),
                self.cached_overlay_bgs.get(i),
            ) {
                draw_one(uniform, bg, ov_placement, ov_uv, corner_radius_px, pass);
            }
        }
    }
}

/// 当渲染目标物理像素尺寸与旋转后的可见源画面尺寸各边差值不超过 1 px 时，
/// 使用点采样（Nearest）避免线性插值把 1:1 桌面文字抹糊。
fn is_one_to_one_placement(
    width: u32,
    height: u32,
    _source: [f32; 4],
    placement: VideoPlacement,
) -> bool {
    let (src_w, src_h) = if matches!(placement.rotation, 90 | 270) {
        (height as f32, width as f32)
    } else {
        (width as f32, height as f32)
    };
    (src_w - placement.width).abs() <= 1.0 && (src_h - placement.height).abs() <= 1.0
}

#[cfg(test)]
mod sampling_tests {
    use super::*;

    #[test]
    fn nearest_sampling_matches_one_to_one_including_rotation() {
        let exact = VideoPlacement {
            x: 0.0,
            y: 0.0,
            width: 1920.0,
            height: 1080.0,
            rotation: 0,
        };
        assert!(is_one_to_one_placement(1920, 1080, FULL_SOURCE, exact));

        let within_one = VideoPlacement {
            width: 1920.8,
            height: 1079.2,
            ..exact
        };
        assert!(is_one_to_one_placement(1920, 1080, FULL_SOURCE, within_one));

        let scaled = VideoPlacement {
            width: 1600.0,
            height: 900.0,
            ..exact
        };
        assert!(!is_one_to_one_placement(1920, 1080, FULL_SOURCE, scaled));

        let rotated = VideoPlacement {
            width: 1080.0,
            height: 1920.0,
            rotation: 90,
            ..exact
        };
        assert!(is_one_to_one_placement(1920, 1080, FULL_SOURCE, rotated));
        assert!(!is_one_to_one_placement(1920, 1080, FULL_SOURCE, VideoPlacement { rotation: 0, ..rotated }));
    }
}
