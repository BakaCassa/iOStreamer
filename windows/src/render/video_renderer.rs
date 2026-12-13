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

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RenderRect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
    pub scale_x: f32,
    pub scale_y: f32,
    pub exact_1x1: bool,
}

pub fn compute_render_rect(
    vp_width: u32,
    vp_height: u32,
    left_inset_px: f32,
    top_inset_px: f32,
    disp_w: u32,
    disp_h: u32,
    pixel_exact_1x1: bool,
) -> RenderRect {
    if pixel_exact_1x1
        && left_inset_px == 0.0
        && top_inset_px == 0.0
        && vp_width >= disp_w
        && vp_height >= disp_h
    {
        return RenderRect {
            x: ((vp_width - disp_w) / 2) as f32,
            y: ((vp_height - disp_h) / 2) as f32,
            w: disp_w as f32,
            h: disp_h as f32,
            scale_x: 1.0,
            scale_y: 1.0,
            exact_1x1: true,
        };
    }

    let usable_w = (vp_width as f32 - left_inset_px).max(1.0);
    let usable_h = (vp_height as f32 - top_inset_px).max(1.0);
    let video_aspect = (disp_w as f32) / (disp_h.max(1) as f32);
    let vp_aspect = usable_w / usable_h;
    let (scale_x, scale_y) = if vp_aspect > video_aspect {
        (video_aspect / vp_aspect, 1.0)
    } else {
        (1.0, vp_aspect / video_aspect)
    };

    RenderRect {
        x: left_inset_px,
        y: top_inset_px,
        w: usable_w,
        h: usable_h,
        scale_x,
        scale_y,
        exact_1x1: false,
    }
}

pub struct VideoRenderer {
    pipeline: wgpu::RenderPipeline,
    bind_group_layout: wgpu::BindGroupLayout,
    linear_sampler: wgpu::Sampler,
    nearest_sampler: wgpu::Sampler,
    uniform_buf: wgpu::Buffer,
    y_tex: wgpu::Texture,
    uv_tex: wgpu::Texture,
    bind_group_linear: wgpu::BindGroup,
    bind_group_1x1: wgpu::BindGroup,
    tex_width: u32,
    tex_height: u32,
    rotation: Rotation,
    rotation_offset_steps: u8,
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
                wgpu::BindGroupLayoutEntry {
                    binding: 4,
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

        let linear_sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("nv12_sampler_linear"),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            ..Default::default()
        });

        let nearest_sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("nv12_sampler_nearest"),
            mag_filter: wgpu::FilterMode::Nearest,
            min_filter: wgpu::FilterMode::Nearest,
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

        let (y_tex, uv_tex, bind_group_linear, bind_group_1x1) = Self::create_textures(
            device,
            queue,
            &bind_group_layout,
            &uniform_buf,
            &linear_sampler,
            &nearest_sampler,
            2,
            2,
        );

        Self {
            pipeline,
            bind_group_layout,
            linear_sampler,
            nearest_sampler,
            uniform_buf,
            y_tex,
            uv_tex,
            bind_group_linear,
            bind_group_1x1,
            tex_width: 2,
            tex_height: 2,
            rotation: Rotation::Deg0,
            rotation_offset_steps: 0,
            has_frame: false,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn create_textures(
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        layout: &wgpu::BindGroupLayout,
        uniform_buf: &wgpu::Buffer,
        linear_sampler: &wgpu::Sampler,
        nearest_sampler: &wgpu::Sampler,
        width: u32,
        height: u32,
    ) -> (wgpu::Texture, wgpu::Texture, wgpu::BindGroup, wgpu::BindGroup) {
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

        let bind_group_linear = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("nv12_bg_linear"),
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
                    resource: wgpu::BindingResource::Sampler(linear_sampler),
                },
                wgpu::BindGroupEntry {
                    binding: 4,
                    resource: wgpu::BindingResource::Sampler(linear_sampler),
                },
            ],
        });

        let bind_group_1x1 = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("nv12_bg_1x1"),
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
                    resource: wgpu::BindingResource::Sampler(nearest_sampler),
                },
                wgpu::BindGroupEntry {
                    binding: 4,
                    resource: wgpu::BindingResource::Sampler(linear_sampler),
                },
            ],
        });

        (y_tex, uv_tex, bind_group_linear, bind_group_1x1)
    }

    pub fn upload_frame(&mut self, device: &wgpu::Device, queue: &wgpu::Queue, frame: &Nv12Frame) {
        if frame.width == 0 || frame.height == 0 {
            return;
        }
        if frame.width != self.tex_width || frame.height != self.tex_height {
            let (y_tex, uv_tex, bg_linear, bg_1x1) = Self::create_textures(
                device,
                queue,
                &self.bind_group_layout,
                &self.uniform_buf,
                &self.linear_sampler,
                &self.nearest_sampler,
                frame.width,
                frame.height,
            );
            self.y_tex = y_tex;
            self.uv_tex = uv_tex;
            self.bind_group_linear = bg_linear;
            self.bind_group_1x1 = bg_1x1;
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

    pub fn set_rotation_offset(&mut self, steps: u8) {
        self.rotation_offset_steps = steps & 0x03;
    }

    pub fn display_dimensions(&self) -> Option<(u32, u32)> {
        if !self.has_frame || self.tex_width == 0 || self.tex_height == 0 {
            return None;
        }
        let effective_rot = self.rotation.rotate_cw_steps(self.rotation_offset_steps);
        if effective_rot.swaps_axes() {
            Some((self.tex_height, self.tex_width))
        } else {
            Some((self.tex_width, self.tex_height))
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn render(
        &self,
        queue: &wgpu::Queue,
        rpass: &mut wgpu::RenderPass<'_>,
        vp_width: u32,
        vp_height: u32,
        left_inset_px: f32,
        top_inset_px: f32,
        pixel_exact_1x1: bool,
    ) {
        if !self.has_frame || vp_width == 0 || vp_height == 0 {
            return;
        }

        let effective_rot = self.rotation.rotate_cw_steps(self.rotation_offset_steps);
        let (disp_w, disp_h) = if effective_rot.swaps_axes() {
            (self.tex_height, self.tex_width)
        } else {
            (self.tex_width, self.tex_height)
        };

        let rect = compute_render_rect(
            vp_width,
            vp_height,
            left_inset_px,
            top_inset_px,
            disp_w,
            disp_h,
            pixel_exact_1x1,
        );
        rpass.set_viewport(rect.x, rect.y, rect.w, rect.h, 0.0, 1.0);

        let uniforms = Uniforms {
            scale_x: rect.scale_x,
            scale_y: rect.scale_y,
            rot_mode: effective_rot as u32,
            _pad: 0,
        };
        queue.write_buffer(&self.uniform_buf, 0, bytemuck::bytes_of(&uniforms));

        rpass.set_pipeline(&self.pipeline);
        let bg = if rect.exact_1x1 {
            &self.bind_group_1x1
        } else {
            &self.bind_group_linear
        };
        rpass.set_bind_group(0, bg, &[]);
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compute_render_rect_exact_1x1_match() {
        let r = compute_render_rect(1920, 888, 0.0, 0.0, 1920, 888, true);
        assert!(r.exact_1x1);
        assert_eq!(r.x, 0.0);
        assert_eq!(r.y, 0.0);
        assert_eq!(r.w, 1920.0);
        assert_eq!(r.h, 888.0);
        assert_eq!(r.scale_x, 1.0);
        assert_eq!(r.scale_y, 1.0);
    }

    #[test]
    fn compute_render_rect_larger_viewport_centers_1x1() {
        let r = compute_render_rect(2560, 1440, 0.0, 0.0, 1920, 888, true);
        assert!(r.exact_1x1);
        assert_eq!(r.x, 320.0);
        assert_eq!(r.y, 276.0);
        assert_eq!(r.w, 1920.0);
        assert_eq!(r.h, 888.0);
        assert_eq!(r.scale_x, 1.0);
        assert_eq!(r.scale_y, 1.0);
    }

    #[test]
    fn compute_render_rect_falls_back_when_viewport_smaller() {
        let r = compute_render_rect(1280, 720, 0.0, 0.0, 1920, 888, true);
        assert!(!r.exact_1x1);
        assert_eq!(r.x, 0.0);
        assert_eq!(r.y, 0.0);
        assert_eq!(r.w, 1280.0);
        assert_eq!(r.h, 720.0);
        assert_eq!(r.scale_x, 1.0);
        assert!(r.scale_y < 1.0);
    }

    #[test]
    fn compute_render_rect_normal_insets_aspect_fit() {
        let r = compute_render_rect(1600, 900, 300.0, 44.0, 1920, 1080, false);
        assert!(!r.exact_1x1);
        assert_eq!(r.x, 300.0);
        assert_eq!(r.y, 44.0);
        assert_eq!(r.w, 1300.0);
        assert_eq!(r.h, 856.0);
        assert_eq!(r.scale_x, 1.0);
        assert!(r.scale_y < 1.0);
    }
}
