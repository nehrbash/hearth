//! Draws coverage masks and offscreen layers one texel per pixel.

use crate::{gpu::Gpu, graph_render::load_pass};
use wgpu::util::DeviceExt;

#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct Vertex {
    position: [f32; 2],
    tint: [f32; 4],
    origin: [i32; 2],
}

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Source {
    /// Coverage in the red channel, painted in the tint.
    Mask,
    /// Premultiplied colour, scaled by the tint's alpha.
    Layer,
}

pub(super) struct Quad {
    pub view: wgpu::TextureView,
    /// `left, top, right, bottom` in target pixels.
    pub area: [i32; 4],
    /// The target pixel of the texture's corner.
    pub origin: [i32; 2],
    pub tint: [f32; 4],
}

pub(super) struct Texels {
    mask: wgpu::RenderPipeline,
    layer: wgpu::RenderPipeline,
}

impl Texels {
    pub(super) fn new(gpu: &Gpu, format: wgpu::TextureFormat) -> Self {
        let module = gpu
            .device
            .create_shader_module(wgpu::include_wgsl!("../../shaders/texels.wgsl"));
        let pipeline = |entry| {
            gpu.device
                .create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                    label: Some("Texels"),
                    layout: None,
                    vertex: wgpu::VertexState {
                        module: &module,
                        entry_point: Some("vertex"),
                        compilation_options: Default::default(),
                        buffers: &[wgpu::VertexBufferLayout {
                            array_stride: std::mem::size_of::<Vertex>() as u64,
                            step_mode: wgpu::VertexStepMode::Vertex,
                            attributes: &wgpu::vertex_attr_array![
                                0 => Float32x2, 1 => Float32x4, 2 => Sint32x2
                            ],
                        }],
                    },
                    fragment: Some(wgpu::FragmentState {
                        module: &module,
                        entry_point: Some(entry),
                        compilation_options: Default::default(),
                        targets: &[Some(wgpu::ColorTargetState {
                            format,
                            blend: Some(wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING),
                            write_mask: wgpu::ColorWrites::ALL,
                        })],
                    }),
                    primitive: Default::default(),
                    depth_stencil: None,
                    multisample: Default::default(),
                    multiview_mask: None,
                    cache: None,
                })
        };
        Self {
            mask: pipeline("mask"),
            layer: pipeline("layer"),
        }
    }

    /// Uploads a coverage mask, one byte per pixel.
    pub(super) fn upload(gpu: &Gpu, size: [u32; 2], coverage: &[u8]) -> wgpu::TextureView {
        let texture = gpu.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("Path mask"),
            size: wgpu::Extent3d {
                width: size[0],
                height: size[1],
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::R8Unorm,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        gpu.queue.write_texture(
            texture.as_image_copy(),
            coverage,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(size[0]),
                rows_per_image: Some(size[1]),
            },
            texture.size(),
        );
        texture.create_view(&Default::default())
    }

    pub(super) fn draw(
        &self,
        gpu: &Gpu,
        target: &wgpu::TextureView,
        size: [u32; 2],
        source: Source,
        quads: &[Quad],
    ) {
        if quads.is_empty() {
            return;
        }
        let pipeline = match source {
            Source::Mask => &self.mask,
            Source::Layer => &self.layer,
        };
        let vertices: Vec<Vertex> = quads
            .iter()
            .flat_map(|quad| {
                let [left, top, right, bottom] = quad.area;
                [
                    [left, top],
                    [left, bottom],
                    [right, bottom],
                    [left, top],
                    [right, bottom],
                    [right, top],
                ]
                .map(|[x, y]| Vertex {
                    position: [
                        x as f32 / size[0] as f32 * 2.0 - 1.0,
                        1.0 - y as f32 / size[1] as f32 * 2.0,
                    ],
                    tint: quad.tint,
                    origin: quad.origin,
                })
            })
            .collect();
        let buffer = gpu
            .device
            .create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: Some("Texel quads"),
                contents: bytemuck::cast_slice(&vertices),
                usage: wgpu::BufferUsages::VERTEX,
            });
        let layout = pipeline.get_bind_group_layout(0);
        let mut encoder = gpu.device.create_command_encoder(&Default::default());
        {
            let mut pass = load_pass(&mut encoder, target, "Texels");
            pass.set_pipeline(pipeline);
            pass.set_vertex_buffer(0, buffer.slice(..));
            for (index, quad) in quads.iter().enumerate() {
                let bindings = gpu.device.create_bind_group(&wgpu::BindGroupDescriptor {
                    label: Some("Texels"),
                    layout: &layout,
                    entries: &[wgpu::BindGroupEntry {
                        binding: 0,
                        resource: wgpu::BindingResource::TextureView(&quad.view),
                    }],
                });
                pass.set_bind_group(0, &bindings, &[]);
                let first = index as u32 * 6;
                pass.draw(first..first + 6, 0..1);
            }
        }
        gpu.queue.submit([encoder.finish()]);
    }
}
