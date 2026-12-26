mod texels;

use crate::{
    gpu::Gpu,
    graph_render::scissor,
    path::{PathData, mask},
    scene::{Bounds, PaintOp, Quad, Scene},
};
use anyhow::{Context, Result};
use std::{
    fs::File,
    io::{BufReader, BufWriter},
    path::Path,
};
use wgpu::util::DeviceExt;

pub const BACKGROUND: wgpu::Color = wgpu::Color {
    r: 0.025,
    g: 0.035,
    b: 0.06,
    a: 1.0,
};
pub const SNAPSHOT_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8UnormSrgb;

#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct Vertex {
    position: [f32; 2],
    color: [f32; 4],
}

pub struct Renderer {
    pipeline: wgpu::RenderPipeline,
    text: Option<crate::text::TextSystem>,
    format: wgpu::TextureFormat,
    surfaces: Vec<crate::effects::NodeSurface>,
    pub(crate) images: crate::effects::ImageCache,
    image_renderer: Option<crate::effects::ImageRenderer>,
    pub(crate) moon_art: std::sync::Arc<std::sync::OnceLock<crate::effects::Layer>>,
    graph: Option<crate::graph_render::GraphRenderer>,
    shapes: Option<crate::shape_render::ShapeRenderer>,
    programs: Option<crate::shader_node::ShaderNodeRenderer>,
    blobs: Option<crate::shape_render::BlobRenderer>,
    texels: Option<texels::Texels>,
    masks: mask::Cache<wgpu::TextureView>,
    /// Offscreen targets of the fades being drawn, by nesting depth.
    fades: Vec<FadeTarget>,
}

struct FadeTarget {
    view: wgpu::TextureView,
    size: [u32; 2],
}

/// Where a frame has got to across nested groups.
#[derive(Default)]
struct Progress {
    surface: usize,
    depth: usize,
    /// How many nested fades the frame needed.
    fades: usize,
}

impl Renderer {
    pub fn new(gpu: &Gpu, format: wgpu::TextureFormat) -> Self {
        let shader = gpu
            .device
            .create_shader_module(wgpu::include_wgsl!("../shaders/scene.wgsl"));
        let pipeline = gpu
            .device
            .create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some("Hearth scene"),
                layout: None,
                vertex: wgpu::VertexState {
                    module: &shader,
                    entry_point: Some("vertex"),
                    compilation_options: Default::default(),
                    buffers: &[wgpu::VertexBufferLayout {
                        array_stride: std::mem::size_of::<Vertex>() as u64,
                        step_mode: wgpu::VertexStepMode::Vertex,
                        attributes: &wgpu::vertex_attr_array![0 => Float32x2, 1 => Float32x4],
                    }],
                },
                fragment: Some(wgpu::FragmentState {
                    module: &shader,
                    entry_point: Some("fragment"),
                    compilation_options: Default::default(),
                    targets: &[Some(wgpu::ColorTargetState {
                        format,
                        blend: Some(wgpu::BlendState::ALPHA_BLENDING),
                        write_mask: wgpu::ColorWrites::ALL,
                    })],
                }),
                primitive: Default::default(),
                depth_stencil: None,
                multisample: Default::default(),
                multiview_mask: None,
                cache: None,
            });
        Self {
            pipeline,
            text: None,
            format,
            surfaces: Vec::new(),
            images: Default::default(),
            image_renderer: None,
            moon_art: Default::default(),
            graph: None,
            shapes: None,
            programs: None,
            blobs: None,
            texels: None,
            masks: Default::default(),
            fades: Vec::new(),
        }
    }

    /// Drops cached textures no scene node names.
    pub(crate) fn retain_images(&self, scene: &Scene) {
        let ids = scene.image_ids();
        self.images.borrow_mut().retain(|id, _| ids.contains(id));
    }

    pub fn draw(
        &mut self,
        gpu: &Gpu,
        view: &wgpu::TextureView,
        scene: &Scene,
        size: [u32; 2],
    ) -> Result<()> {
        self.retain_images(scene);
        self.draw_with_clear(gpu, view, scene, size, BACKGROUND)
    }

    pub(crate) fn prepare(&mut self, gpu: &Gpu, scene: &Scene, size: [u32; 2]) -> Result<()> {
        let operations = scene.paint_ops(Bounds::new(0.0, 0.0, size[0] as f32, size[1] as f32));
        self.prepare_all(gpu, &operations)
    }

    fn prepare_all(&mut self, gpu: &Gpu, operations: &[PaintOp]) -> Result<()> {
        let mut index = 0;
        self.prepare_operations(gpu, operations, &mut index)?;
        self.surfaces.truncate(index);
        Ok(())
    }

    fn prepare_operations(
        &mut self,
        gpu: &Gpu,
        operations: &[PaintOp],
        index: &mut usize,
    ) -> Result<()> {
        for operation in operations {
            if let PaintOp::Fade { operations, .. } = operation {
                self.prepare_operations(gpu, operations, index)?;
                continue;
            }
            let textures: Vec<&crate::scene::ImageAsset> = match operation {
                PaintOp::Image { image, .. } => vec![image],
                PaintOp::Graph { frame, .. } => frame
                    .glow
                    .iter()
                    .chain(frame.hires.iter().flatten())
                    .collect(),
                PaintOp::Program { frame, .. } => frame.images.iter().collect(),
                _ => Vec::new(),
            };
            for image in textures {
                if self.image_renderer.is_none() {
                    self.image_renderer =
                        Some(crate::effects::ImageRenderer::new(gpu, self.format)?);
                }
                self.image_renderer
                    .as_ref()
                    .context("Image renderer missing")?
                    .prepare(gpu, image, &self.images)?;
            }
            if let PaintOp::Surface { bounds, node, .. } = operation {
                let dimensions = [bounds.width.ceil() as u32, bounds.height.ceil() as u32];
                let key = match node {
                    crate::scene::Node::Shader { kind, .. } => Some(kind.clone()),
                    _ => None,
                };
                if self
                    .surfaces
                    .get(*index)
                    .is_none_or(|surface| surface.source.size != dimensions || surface.key != key)
                {
                    let surface = crate::effects::NodeSurface::new(
                        gpu,
                        self.format,
                        dimensions,
                        key,
                        self.moon_art.clone(),
                        self.images.clone(),
                    )?;
                    if *index == self.surfaces.len() {
                        self.surfaces.push(surface);
                    } else {
                        self.surfaces[*index] = surface;
                    }
                }
                self.surfaces[*index].prepare(gpu, node)?;
                *index += 1;
            }
        }
        Ok(())
    }

    pub(crate) fn draw_with_clear(
        &mut self,
        gpu: &Gpu,
        view: &wgpu::TextureView,
        scene: &Scene,
        size: [u32; 2],
        clear: wgpu::Color,
    ) -> Result<()> {
        anyhow::ensure!(
            size[0] > 0 && size[1] > 0,
            "Render dimensions must be positive"
        );
        let operations = scene.paint_ops(Bounds::new(0.0, 0.0, size[0] as f32, size[1] as f32));
        self.prepare_all(gpu, &operations)?;
        self.masks.begin(&scene.path_ids());
        let mut progress = Progress::default();
        self.draw_operations(gpu, view, &operations, size, clear, &mut progress)?;
        self.fades.truncate(progress.fades);
        Ok(())
    }

    /// Draws a group into its own target, then blends that over `view` once.
    fn draw_fade(
        &mut self,
        gpu: &Gpu,
        view: &wgpu::TextureView,
        fade: &PaintOp,
        size: [u32; 2],
        progress: &mut Progress,
    ) -> Result<()> {
        let PaintOp::Fade {
            clip,
            opacity,
            operations,
        } = fade
        else {
            anyhow::bail!("Expected a fade operation");
        };
        let depth = progress.depth;
        if self.fades.get(depth).is_none_or(|fade| fade.size != size) {
            let texture = gpu.device.create_texture(&wgpu::TextureDescriptor {
                label: Some("Fade"),
                size: wgpu::Extent3d {
                    width: size[0],
                    height: size[1],
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: self.format,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                    | wgpu::TextureUsages::TEXTURE_BINDING,
                view_formats: &[],
            });
            let made = FadeTarget {
                view: texture.create_view(&Default::default()),
                size,
            };
            self.fades.truncate(depth);
            self.fades.push(made);
        }
        let target = self.fades[depth].view.clone();
        progress.fades = progress.fades.max(depth + 1);
        progress.depth += 1;
        self.draw_operations(
            gpu,
            &target,
            operations,
            size,
            wgpu::Color::TRANSPARENT,
            progress,
        )?;
        progress.depth -= 1;
        let Some([x, y, width, height]) = scissor(*clip, size) else {
            return Ok(());
        };
        let format = self.format;
        self.texels
            .get_or_insert_with(|| texels::Texels::new(gpu, format))
            .draw(
                gpu,
                view,
                size,
                texels::Source::Layer,
                &[texels::Quad {
                    view: target,
                    area: [x, y, x + width, y + height].map(|v| v as i32),
                    origin: [0, 0],
                    tint: [1.0, 1.0, 1.0, *opacity],
                }],
            );
        Ok(())
    }

    fn draw_operations(
        &mut self,
        gpu: &Gpu,
        view: &wgpu::TextureView,
        operations: &[PaintOp],
        size: [u32; 2],
        clear: wgpu::Color,
        progress: &mut Progress,
    ) -> Result<()> {
        self.draw_quads(gpu, view, &[], size, wgpu::LoadOp::Clear(clear));
        let mut remaining = operations;
        while let Some(first) = remaining.first() {
            if matches!(first, PaintOp::Path { .. }) {
                let count = remaining
                    .iter()
                    .take_while(|op| matches!(op, PaintOp::Path { .. }))
                    .count();
                let (run, rest) = remaining.split_at(count);
                self.draw_paths(gpu, view, run, size);
                remaining = rest;
                continue;
            }
            if matches!(first, PaintOp::Fade { .. }) {
                self.draw_fade(gpu, view, first, size, progress)?;
                remaining = &remaining[1..];
                continue;
            }
            if let PaintOp::Blob { blob, offset, clip } = first {
                let format = self.format;
                self.blobs
                    .get_or_insert_with(|| crate::shape_render::BlobRenderer::new(gpu, format))
                    .draw(gpu, view, size, *clip, *offset, blob);
                remaining = &remaining[1..];
                continue;
            }
            if matches!(first, PaintOp::Image { .. }) {
                self.image_renderer
                    .as_ref()
                    .context("Image renderer missing")?
                    .draw(gpu, view, size, first, &self.images)?;
                remaining = &remaining[1..];
                continue;
            }
            if let PaintOp::Surface { bounds, clip, node } = first {
                self.surfaces[progress.surface].draw(gpu, view, size, *bounds, *clip, node)?;
                progress.surface += 1;
                remaining = &remaining[1..];
                continue;
            }
            if let PaintOp::Graph { clip, frame } = first {
                let format = self.format;
                self.graph
                    .get_or_insert_with(|| crate::graph_render::GraphRenderer::new(gpu, format))
                    .draw(gpu, view, size, *clip, frame, &self.images)?;
                remaining = &remaining[1..];
                continue;
            }
            if let PaintOp::Program { clip, frame } = first {
                let format = self.format;
                self.programs
                    .get_or_insert_with(|| crate::shader_node::ShaderNodeRenderer::new(gpu, format))
                    .draw(gpu, view, size, *clip, frame, &self.images);
                remaining = &remaining[1..];
                continue;
            }
            if let PaintOp::Shapes { clip, .. } = first {
                // Neighbours under one clip share a pass.
                let mut shapes = Vec::new();
                let mut taken = 0;
                for op in remaining {
                    match op {
                        PaintOp::Shapes {
                            shapes: next,
                            offset,
                            clip: other,
                        } if other == clip => {
                            shapes.extend(next.iter().map(|shape| shape.placed(*offset, 1.0)));
                            taken += 1;
                        }
                        _ => break,
                    }
                }
                let format = self.format;
                self.shapes
                    .get_or_insert_with(|| crate::shape_render::ShapeRenderer::new(gpu, format))
                    .draw(gpu, view, size, *clip, &shapes);
                remaining = &remaining[taken..];
                continue;
            }
            let text_run = matches!(first, PaintOp::Text(_));
            let count = remaining
                .iter()
                .take_while(|op| {
                    !matches!(
                        op,
                        PaintOp::Surface { .. }
                            | PaintOp::Image { .. }
                            | PaintOp::Path { .. }
                            | PaintOp::Graph { .. }
                            | PaintOp::Program { .. }
                            | PaintOp::Shapes { .. }
                            | PaintOp::Blob { .. }
                            | PaintOp::Fade { .. }
                    ) && matches!(op, PaintOp::Text(_)) == text_run
                })
                .count();
            let (run, rest) = remaining.split_at(count);
            if text_run {
                let labels: Vec<_> = run
                    .iter()
                    .filter_map(|op| match op {
                        PaintOp::Text(label) => Some(label.clone()),
                        _ => None,
                    })
                    .collect();
                let text = self
                    .text
                    .get_or_insert_with(|| crate::text::TextSystem::new(gpu, self.format));
                text.prepare(gpu, size, &labels)?;
                let mut encoder = gpu.device.create_command_encoder(&Default::default());
                {
                    let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                        label: Some("Scene text"),
                        color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                            view,
                            depth_slice: None,
                            resolve_target: None,
                            ops: wgpu::Operations {
                                load: wgpu::LoadOp::Load,
                                store: wgpu::StoreOp::Store,
                            },
                        })],
                        depth_stencil_attachment: None,
                        timestamp_writes: None,
                        occlusion_query_set: None,
                        multiview_mask: None,
                    });
                    text.render(&mut pass)?;
                }
                gpu.queue.submit([encoder.finish()]);
            } else {
                let quads: Vec<_> = run
                    .iter()
                    .filter_map(|op| match op {
                        PaintOp::Rect(quad) => Some(*quad),
                        _ => None,
                    })
                    .collect();
                self.draw_quads(gpu, view, &quads, size, wgpu::LoadOp::Load);
            }
            remaining = rest;
        }
        Ok(())
    }

    /// The quads that paint `path` within `area`, or `None` when it has no masks.
    fn mask_quads(
        &mut self,
        gpu: &Gpu,
        path: &PathData,
        offset: [f32; 2],
        area: [i32; 4],
    ) -> Option<Vec<texels::Quad>> {
        let (pixel, phase) = mask::split(offset);
        let extent = mask::Extent::of(path.bounds(), phase)?;
        let origin = [0, 1].map(|axis| pixel[axis].saturating_add(extent.origin[axis]));
        let end = [0, 1].map(|axis| origin[axis].saturating_add(extent.size[axis] as i32));
        let area = [
            area[0].max(origin[0]),
            area[1].max(origin[1]),
            area[2].min(end[0]),
            area[3].min(end[1]),
        ];
        if area[2] <= area[0] || area[3] <= area[1] {
            return Some(Vec::new());
        }
        path.layers()
            .into_iter()
            .map(|(part, tint)| {
                let key = mask::Key {
                    id: path.id(),
                    part,
                    phase,
                };
                let view = self.masks.get(key, extent.bytes(), || {
                    let coverage = path.mask(part, phase, extent)?;
                    Some(texels::Texels::upload(gpu, extent.size, &coverage))
                })?;
                Some(texels::Quad {
                    view: view.clone(),
                    area,
                    origin,
                    tint,
                })
            })
            .collect()
    }

    /// Paints a run of paths from their masks, and from their meshes where a mask is too large.
    fn draw_paths(&mut self, gpu: &Gpu, view: &wgpu::TextureView, run: &[PaintOp], size: [u32; 2]) {
        let mut quads = Vec::new();
        for operation in run {
            let PaintOp::Path { path, offset, clip } = operation else {
                continue;
            };
            let Some(visible) = scissor(*clip, size) else {
                continue;
            };
            if path.indices().is_empty() {
                continue;
            }
            let [x, y, width, height] = visible;
            let area = [x, y, x + width, y + height].map(|v| v as i32);
            match self.mask_quads(gpu, path, *offset, area) {
                Some(found) => quads.extend(found),
                None => {
                    self.draw_masks(gpu, view, &quads, size);
                    quads.clear();
                    self.draw_mesh(gpu, view, path, *offset, visible, size);
                }
            }
        }
        self.draw_masks(gpu, view, &quads, size);
    }

    fn draw_masks(
        &mut self,
        gpu: &Gpu,
        view: &wgpu::TextureView,
        quads: &[texels::Quad],
        size: [u32; 2],
    ) {
        let format = self.format;
        self.texels
            .get_or_insert_with(|| texels::Texels::new(gpu, format))
            .draw(gpu, view, size, texels::Source::Mask, quads);
    }

    fn draw_mesh(
        &self,
        gpu: &Gpu,
        view: &wgpu::TextureView,
        path: &PathData,
        offset: [f32; 2],
        [x, y, width, height]: [u32; 4],
        size: [u32; 2],
    ) {
        let vertices: Vec<_> = path
            .vertices()
            .iter()
            .enumerate()
            .map(|(index, position)| Vertex {
                position: [
                    (position[0] + offset[0]) / size[0] as f32 * 2.0 - 1.0,
                    1.0 - (position[1] + offset[1]) / size[1] as f32 * 2.0,
                ],
                color: path.vertex_color(index),
            })
            .collect();
        let vertices = gpu
            .device
            .create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: Some("Path vertices"),
                contents: bytemuck::cast_slice(&vertices),
                usage: wgpu::BufferUsages::VERTEX,
            });
        let indices = gpu
            .device
            .create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: Some("Path indices"),
                contents: bytemuck::cast_slice(path.indices()),
                usage: wgpu::BufferUsages::INDEX,
            });
        let mut encoder = gpu.device.create_command_encoder(&Default::default());
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("Scene path"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Load,
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            pass.set_pipeline(&self.pipeline);
            pass.set_scissor_rect(x, y, width, height);
            pass.set_vertex_buffer(0, vertices.slice(..));
            pass.set_index_buffer(indices.slice(..), wgpu::IndexFormat::Uint32);
            pass.draw_indexed(0..path.indices().len() as u32, 0, 0..1);
        }
        gpu.queue.submit([encoder.finish()]);
    }

    fn draw_quads(
        &self,
        gpu: &Gpu,
        view: &wgpu::TextureView,
        quads: &[Quad],
        size: [u32; 2],
        load: wgpu::LoadOp<wgpu::Color>,
    ) {
        let mut vertices = Vec::new();
        for quad in quads {
            let b = quad.bounds;
            let x0 = b.x / size[0] as f32 * 2.0 - 1.0;
            let x1 = (b.x + b.width) / size[0] as f32 * 2.0 - 1.0;
            let y0 = 1.0 - b.y / size[1] as f32 * 2.0;
            let y1 = 1.0 - (b.y + b.height) / size[1] as f32 * 2.0;
            for position in [[x0, y0], [x0, y1], [x1, y1], [x0, y0], [x1, y1], [x1, y0]] {
                vertices.push(Vertex {
                    position,
                    color: quad.color,
                });
            }
        }
        let buffer = gpu
            .device
            .create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: Some("Scene vertices"),
                contents: bytemuck::cast_slice(&vertices),
                usage: wgpu::BufferUsages::VERTEX,
            });
        let mut encoder = gpu.device.create_command_encoder(&Default::default());
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("Scene render"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load,
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            if !vertices.is_empty() {
                pass.set_pipeline(&self.pipeline);
                pass.set_vertex_buffer(0, buffer.slice(..));
                pass.draw(0..vertices.len() as u32, 0..1);
            }
        }
        gpu.queue.submit([encoder.finish()]);
    }
}

pub struct PanelRenderer {
    geometry: Renderer,
    text: crate::text::TextSystem,
}

impl PanelRenderer {
    pub fn new(gpu: &Gpu, format: wgpu::TextureFormat) -> Self {
        Self {
            geometry: Renderer::new(gpu, format),
            text: crate::text::TextSystem::new(gpu, format),
        }
    }

    pub fn draw(
        &mut self,
        gpu: &Gpu,
        view: &wgpu::TextureView,
        panel: &crate::panel::Panel,
        size: [u32; 2],
    ) -> Result<()> {
        self.text.prepare(gpu, size, &panel.labels)?;
        self.geometry.draw(gpu, view, &panel.scene, size)?;
        let mut encoder = gpu.device.create_command_encoder(&Default::default());
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("Panel text"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Load,
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            self.text.render(&mut pass)?;
        }
        gpu.queue.submit([encoder.finish()]);
        Ok(())
    }
}

fn snapshot_texture(gpu: &Gpu, width: u32, height: u32) -> Result<wgpu::Texture> {
    anyhow::ensure!(
        width > 0 && height > 0 && width <= 8192 && height <= 8192,
        "Invalid snapshot size"
    );
    Ok(gpu.device.create_texture(&wgpu::TextureDescriptor {
        label: Some("Snapshot"),
        size: wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: SNAPSHOT_FORMAT,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    }))
}

pub fn offscreen(gpu: &Gpu, scene: &Scene, width: u32, height: u32) -> Result<Vec<u8>> {
    let texture = snapshot_texture(gpu, width, height)?;
    Renderer::new(gpu, SNAPSHOT_FORMAT).draw(
        gpu,
        &texture.create_view(&Default::default()),
        scene,
        [width, height],
    )?;
    read_texture(gpu, &texture, width, height)
}

pub fn offscreen_panel(
    gpu: &Gpu,
    panel: &crate::panel::Panel,
    width: u32,
    height: u32,
) -> Result<Vec<u8>> {
    let texture = snapshot_texture(gpu, width, height)?;
    PanelRenderer::new(gpu, SNAPSHOT_FORMAT).draw(
        gpu,
        &texture.create_view(&Default::default()),
        panel,
        [width, height],
    )?;
    read_texture(gpu, &texture, width, height)
}

pub(crate) fn read_texture(
    gpu: &Gpu,
    texture: &wgpu::Texture,
    width: u32,
    height: u32,
) -> Result<Vec<u8>> {
    let stride = (width * 4).div_ceil(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT)
        * wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;
    let buffer = gpu.device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("Snapshot readback"),
        size: u64::from(stride) * u64::from(height),
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    let mut encoder = gpu.device.create_command_encoder(&Default::default());
    encoder.copy_texture_to_buffer(
        texture.as_image_copy(),
        wgpu::TexelCopyBufferInfo {
            buffer: &buffer,
            layout: wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(stride),
                rows_per_image: Some(height),
            },
        },
        texture.size(),
    );
    gpu.queue.submit([encoder.finish()]);
    let (sender, receiver) = std::sync::mpsc::sync_channel(1);
    buffer
        .slice(..)
        .map_async(wgpu::MapMode::Read, move |result| {
            let _ = sender.send(result);
        });
    gpu.device.poll(wgpu::PollType::wait_indefinitely())?;
    receiver
        .recv()
        .context("GPU readback callback disappeared")??;
    let mapped = buffer.slice(..).get_mapped_range();
    let mut pixels = Vec::with_capacity((width * height * 4) as usize);
    for row in mapped.chunks(stride as usize) {
        pixels.extend_from_slice(&row[..(width * 4) as usize]);
    }
    drop(mapped);
    buffer.unmap();
    Ok(pixels)
}

pub fn write_png(path: &Path, width: u32, height: u32, pixels: &[u8]) -> Result<()> {
    let mut encoder = png::Encoder::new(BufWriter::new(File::create(path)?), width, height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    encoder.write_header()?.write_image_data(pixels)?;
    Ok(())
}

pub fn read_png(path: &Path) -> Result<(u32, u32, Vec<u8>)> {
    let mut reader = png::Decoder::new(BufReader::new(File::open(path)?)).read_info()?;
    let mut pixels = vec![
        0;
        reader
            .output_buffer_size()
            .context("PNG exceeds decoder limits")?
    ];
    let info = reader.next_frame(&mut pixels)?;
    anyhow::ensure!(
        info.color_type == png::ColorType::Rgba && info.bit_depth == png::BitDepth::Eight,
        "Expected RGBA8 snapshot"
    );
    pixels.truncate(info.buffer_size());
    Ok((info.width, info.height, pixels))
}
