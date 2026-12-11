use crate::protocol::Rotation;
use crate::video::Nv12Frame;
use anyhow::{Context, Result};
use bytemuck::{Pod, Zeroable};
use std::path::{Path, PathBuf};
use wgpu::util::DeviceExt;

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct Uniforms {
    scale_x: f32,
    scale_y: f32,
    rot_mode: u32,
    _pad: u32,
}

pub struct VideoRenderer {
    pipeline: wgpu::RenderPipeline,
    bind_group_layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
    uniform_buf: wgpu::Buffer,
    y_tex: wgpu::Texture,
    uv_tex: wgpu::Texture,
    bind_group: wgpu::BindGroup,
    tex_width: u32,
    tex_height: u32,
    rotation: Rotation,
    has_frame: bool,
}

impl VideoRenderer {
    pub fn new(device: &wgpu::Device, queue: &wgpu::Queue, target_format: wgpu::TextureFormat) -> Self {
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("nv12_shader"),
            source: wgpu::ShaderSource::Wgsl(include_str!("nv12_shader.wgsl").into()),
        });

        let bind_group_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("nv12_bgl"),
            entries: &[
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
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 3,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });

        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("nv12_pl"),
            bind_group_layouts: &[&bind_group_layout],
            push_constant_ranges: &[],
        });

        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("nv12_pipeline"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs_main"),
                buffers: &[],
                compilation_options: Default::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs_main"),
                targets: &[Some(wgpu::ColorTargetState {
                    format: target_format,
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: Default::default(),
            }),
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview: None,
            cache: None,
        });

        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("nv12_sampler"),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            ..Default::default()
        });

        let uniform_buf = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("nv12_uniform"),
            contents: bytemuck::bytes_of(&Uniforms {
                scale_x: 1.0,
                scale_y: 1.0,
                rot_mode: 0,
                _pad: 0,
            }),
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
        });

        let (y_tex, uv_tex, bind_group) =
            Self::create_textures(device, queue, &bind_group_layout, &uniform_buf, &sampler, 2, 2);

        Self {
            pipeline,
            bind_group_layout,
            sampler,
            uniform_buf,
            y_tex,
            uv_tex,
            bind_group,
            tex_width: 2,
            tex_height: 2,
            rotation: Rotation::Deg0,
            has_frame: false,
        }
    }

    fn create_textures(
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        layout: &wgpu::BindGroupLayout,
        uniform_buf: &wgpu::Buffer,
        sampler: &wgpu::Sampler,
        width: u32,
        height: u32,
    ) -> (wgpu::Texture, wgpu::Texture, wgpu::BindGroup) {
        let y_tex = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("nv12_y"),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::R8Unorm,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });

        let uv_tex = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("nv12_uv"),
            size: wgpu::Extent3d {
                width: (width / 2).max(1),
                height: (height / 2).max(1),
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rg8Unorm,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });

        // Clear dummy textures to black (Y=16, UV=128)
        let y_zero = vec![16u8; (width * height) as usize];
        queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &y_tex,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            &y_zero,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(width),
                rows_per_image: Some(height),
            },
            wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
        );
        let uv_zero = vec![128u8; ((width / 2).max(1) * (height / 2).max(1) * 2) as usize];
        queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &uv_tex,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            &uv_zero,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some((width / 2).max(1) * 2),
                rows_per_image: Some((height / 2).max(1)),
            },
            wgpu::Extent3d {
                width: (width / 2).max(1),
                height: (height / 2).max(1),
                depth_or_array_layers: 1,
            },
        );

        let y_view = y_tex.create_view(&wgpu::TextureViewDescriptor::default());
        let uv_view = uv_tex.create_view(&wgpu::TextureViewDescriptor::default());

        let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("nv12_bg"),
            layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: uniform_buf.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(&y_view),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::TextureView(&uv_view),
                },
                wgpu::BindGroupEntry {
                    binding: 3,
                    resource: wgpu::BindingResource::Sampler(sampler),
                },
            ],
        });

        (y_tex, uv_tex, bind_group)
    }

    pub fn upload_frame(&mut self, device: &wgpu::Device, queue: &wgpu::Queue, frame: &Nv12Frame) {
        if frame.width == 0 || frame.height == 0 {
            return;
        }
        if frame.width != self.tex_width || frame.height != self.tex_height {
            let (y_tex, uv_tex, bg) = Self::create_textures(
                device,
                queue,
                &self.bind_group_layout,
                &self.uniform_buf,
                &self.sampler,
                frame.width,
                frame.height,
            );
            self.y_tex = y_tex;
            self.uv_tex = uv_tex;
            self.bind_group = bg;
            self.tex_width = frame.width;
            self.tex_height = frame.height;
        }
        self.rotation = frame.rotation;
        self.has_frame = true;

        queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &self.y_tex,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            &frame.y_plane,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(frame.width),
                rows_per_image: Some(frame.height),
            },
            wgpu::Extent3d {
                width: frame.width,
                height: frame.height,
                depth_or_array_layers: 1,
            },
        );

        queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &self.uv_tex,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            &frame.uv_plane,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(frame.width),
                rows_per_image: Some(frame.height / 2),
            },
            wgpu::Extent3d {
                width: frame.width / 2,
                height: frame.height / 2,
                depth_or_array_layers: 1,
            },
        );
    }

    pub fn has_frame(&self) -> bool {
        self.has_frame
    }

    pub fn clear_frame(&mut self) {
        self.has_frame = false;
    }

    pub fn render(
        &self,
        queue: &wgpu::Queue,
        rpass: &mut wgpu::RenderPass<'_>,
        vp_width: u32,
        vp_height: u32,
        top_inset_px: f32,
    ) {
        if !self.has_frame || vp_width == 0 || vp_height == 0 {
            return;
        }

        let usable_h = (vp_height as f32 - top_inset_px).max(1.0);
        rpass.set_viewport(0.0, top_inset_px, vp_width as f32, usable_h, 0.0, 1.0);

        let (disp_w, disp_h) = if self.rotation.swaps_axes() {
            (self.tex_height as f32, self.tex_width as f32)
        } else {
            (self.tex_width as f32, self.tex_height as f32)
        };
        let video_aspect = disp_w / disp_h.max(1.0);
        let vp_aspect = vp_width as f32 / usable_h;

        let (scale_x, scale_y) = if vp_aspect > video_aspect {
            (video_aspect / vp_aspect, 1.0)
        } else {
            (1.0, vp_aspect / video_aspect)
        };

        let uniforms = Uniforms {
            scale_x,
            scale_y,
            rot_mode: self.rotation as u32,
            _pad: 0,
        };
        queue.write_buffer(&self.uniform_buf, 0, bytemuck::bytes_of(&uniforms));

        rpass.set_pipeline(&self.pipeline);
        rpass.set_bind_group(0, &self.bind_group, &[]);
        rpass.draw(0..6, 0..1);
    }
}

/// Convert an NV12 frame to a lossless PNG screenshot (rotated according to frame.rotation).
pub fn save_nv12_screenshot(frame: &Nv12Frame, dir: &Path) -> Result<PathBuf> {
    std::fs::create_dir_all(dir).context("無法建立 screenshots 目錄")?;
    let ts = chrono::Local::now().format("%Y%m%d_%H%M%S");
    let path = dir.join(format!("iOStreamer_{ts}.png"));

    let w = frame.width as usize;
    let h = frame.height as usize;
    let mut rgb = vec![0u8; w * h * 3];

    for y_idx in 0..h {
        let uv_row = (y_idx / 2) * w;
        for x_idx in 0..w {
            let y_val = frame.y_plane[y_idx * w + x_idx] as f32;
            let uv_base = uv_row + (x_idx & !1);
            let cb_val = frame.uv_plane[uv_base] as f32;
            let cr_val = frame.uv_plane[uv_base + 1] as f32;

            let y = (y_val - 16.0) * (255.0 / 219.0);
            let cb = (cb_val - 128.0) * (255.0 / 224.0);
            let cr = (cr_val - 128.0) * (255.0 / 224.0);

            let r = (y + 1.5748 * cr).clamp(0.0, 255.0) as u8;
            let g = (y - 0.187324 * cb - 0.468124 * cr).clamp(0.0, 255.0) as u8;
            let b = (y + 1.8556 * cb).clamp(0.0, 255.0) as u8;

            let off = (y_idx * w + x_idx) * 3;
            rgb[off] = r;
            rgb[off + 1] = g;
            rgb[off + 2] = b;
        }
    }

    let img = image::RgbImage::from_raw(frame.width, frame.height, rgb)
        .context("failed to build RGB image")?;
    let dyn_img = match frame.rotation {
        Rotation::Deg0 => image::DynamicImage::ImageRgb8(img),
        Rotation::Deg90 => image::DynamicImage::ImageRgb8(img).rotate90(),
        Rotation::Deg180 => image::DynamicImage::ImageRgb8(img).rotate180(),
        Rotation::Deg270 => image::DynamicImage::ImageRgb8(img).rotate270(),
    };
    dyn_img.save(&path).context("儲存 PNG 截圖失敗")?;
    Ok(path)
}
