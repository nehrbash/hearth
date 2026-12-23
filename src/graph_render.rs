//! GPU side of a graph frame: edges, label bitmaps, then one instanced pass of node
//! sprites over a tile atlas.

use crate::{
    effects::ImageCache,
    gpu::Gpu,
    graph::{
        ATLAS_SIDE, GraphFrame, LabelSprite, Sprite, TILE, TILE_LEVELS, TILES_PER_LAYER, encode,
        premultiply, sprite,
    },
    scene::{Bounds, ImageAsset},
    text::Label,
};
use anyhow::{Context, Result};
use std::collections::HashMap;
use wgpu::util::DeviceExt;

const EDGE_VERTICES: u32 = 34;
const MAX_LABEL_BITMAPS: usize = 64;
const ATLAS_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8UnormSrgb;

/// The scissor rectangle of `clip` within a `size` target, or `None` when nothing shows.
pub(crate) fn scissor(clip: Bounds, size: [u32; 2]) -> Option<[u32; 4]> {
    let x = clip.x.max(0.0).floor() as u32;
    let y = clip.y.max(0.0).floor() as u32;
    let right = (clip.x + clip.width).min(size[0] as f32).ceil().max(0.0) as u32;
    let bottom = (clip.y + clip.height).min(size[1] as f32).ceil().max(0.0) as u32;
    (right > x && bottom > y).then(|| [x, y, right - x, bottom - y])
}

pub(crate) fn load_pass<'a>(
    encoder: &'a mut wgpu::CommandEncoder,
    view: &wgpu::TextureView,
    label: &str,
) -> wgpu::RenderPass<'a> {
    encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
        label: Some(label),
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
    })
}

struct Atlas {
    store: u64,
    layers: u32,
    uploaded: usize,
    texture: wgpu::Texture,
    view: wgpu::TextureView,
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct LabelKey {
    text: String,
    family: Option<String>,
    size: u32,
    width: u32,
    color: [u8; 4],
    outline: [u8; 4],
    spread: u32,
}

struct Bitmap {
    view: wgpu::TextureView,
    size: [u32; 2],
    used: u64,
}

pub(crate) struct GraphRenderer {
    sprites: wgpu::RenderPipeline,
    edges: wgpu::RenderPipeline,
    sampler: wgpu::Sampler,
    blank: wgpu::TextureView,
    atlas: Option<Atlas>,
    labels: HashMap<LabelKey, Bitmap>,
    frame: u64,
}

fn pipeline(
    gpu: &Gpu,
    format: wgpu::TextureFormat,
    module: &wgpu::ShaderModule,
    vertex: &str,
    fragment: &str,
) -> wgpu::RenderPipeline {
    gpu.device
        .create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("Hearth graph"),
            layout: None,
            vertex: wgpu::VertexState {
                module,
                entry_point: Some(vertex),
                compilation_options: Default::default(),
                buffers: &[],
            },
            fragment: Some(wgpu::FragmentState {
                module,
                entry_point: Some(fragment),
                compilation_options: Default::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format,
                    blend: Some(wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            primitive: wgpu::PrimitiveState {
                topology: wgpu::PrimitiveTopology::TriangleStrip,
                ..Default::default()
            },
            depth_stencil: None,
            multisample: Default::default(),
            multiview_mask: None,
            cache: None,
        })
}

fn texture(gpu: &Gpu, size: [u32; 2], layers: u32, levels: u32) -> wgpu::Texture {
    gpu.device.create_texture(&wgpu::TextureDescriptor {
        label: Some("Graph art"),
        size: wgpu::Extent3d {
            width: size[0],
            height: size[1],
            depth_or_array_layers: layers,
        },
        mip_level_count: levels,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: ATLAS_FORMAT,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    })
}

/// Straight linear colour to the straight sRGB bytes a text label takes.
fn bytes(color: [f32; 4]) -> [u8; 4] {
    color.map(|v| (v * 255.0).round().clamp(0.0, 255.0) as u8)
}

/// One text line over its own `spread`-pixel outline, premultiplied.
fn outlined(
    line: &[[f32; 4]],
    size: [usize; 2],
    outline: [f32; 4],
    spread: usize,
) -> Vec<[f32; 4]> {
    let [w, h] = size;
    let (out_w, out_h) = (w + 2 * spread, h + 2 * spread);
    let text = |x: isize, y: isize| {
        let (x, y) = (x - spread as isize, y - spread as isize);
        if x < 0 || y < 0 || x >= w as isize || y >= h as isize {
            [0.0; 4]
        } else {
            line[y as usize * w + x as usize]
        }
    };
    let s = spread as isize;
    (0..out_w * out_h)
        .map(|i| {
            let (x, y) = ((i % out_w) as isize, (i / out_w) as isize);
            let cover = [-s, 0, s]
                .into_iter()
                .flat_map(|dx| [-s, 0, s].map(|dy| (dx, dy)))
                .fold(0.0f32, |best, (dx, dy)| best.max(text(x + dx, y + dy)[3]));
            let top = text(x, y);
            std::array::from_fn(|k| top[k] + outline[k] * cover * (1.0 - top[3]))
        })
        .collect()
}

impl GraphRenderer {
    pub(crate) fn new(gpu: &Gpu, format: wgpu::TextureFormat) -> Self {
        let module = gpu
            .device
            .create_shader_module(wgpu::include_wgsl!("../shaders/graph.wgsl"));
        let sampler = gpu.device.create_sampler(&wgpu::SamplerDescriptor {
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            mipmap_filter: wgpu::MipmapFilterMode::Linear,
            ..Default::default()
        });
        Self {
            sprites: pipeline(gpu, format, &module, "sprite_vertex", "sprite_fragment"),
            edges: pipeline(gpu, format, &module, "edge_vertex", "edge_fragment"),
            sampler,
            blank: texture(gpu, [1, 1], 1, 1).create_view(&Default::default()),
            atlas: None,
            labels: HashMap::new(),
            frame: 0,
        }
    }

    fn upload_tiles(&mut self, gpu: &Gpu, frame: &GraphFrame) {
        let set = &frame.tiles;
        let layers = set.tiles.len().div_ceil(TILES_PER_LAYER).max(1) as u32;
        if self
            .atlas
            .as_ref()
            .is_none_or(|a| a.store != set.store || a.layers < layers)
        {
            let side = ATLAS_SIDE as u32;
            let texture = texture(gpu, [side, side], layers, TILE_LEVELS as u32);
            let view = texture.create_view(&wgpu::TextureViewDescriptor {
                dimension: Some(wgpu::TextureViewDimension::D2Array),
                ..Default::default()
            });
            self.atlas = Some(Atlas {
                store: set.store,
                layers,
                uploaded: 0,
                texture,
                view,
            });
        }
        let Some(atlas) = &mut self.atlas else {
            return;
        };
        let across = ATLAS_SIDE / TILE;
        for (slot, tile) in set.tiles.iter().enumerate().skip(atlas.uploaded) {
            let local = slot % TILES_PER_LAYER;
            for (level, pixels) in tile.levels.iter().enumerate() {
                let side = (TILE >> level) as u32;
                gpu.queue.write_texture(
                    wgpu::TexelCopyTextureInfo {
                        texture: &atlas.texture,
                        mip_level: level as u32,
                        origin: wgpu::Origin3d {
                            x: (local % across) as u32 * side,
                            y: (local / across) as u32 * side,
                            z: (slot / TILES_PER_LAYER) as u32,
                        },
                        aspect: wgpu::TextureAspect::All,
                    },
                    pixels,
                    wgpu::TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(side * 4),
                        rows_per_image: Some(side),
                    },
                    wgpu::Extent3d {
                        width: side,
                        height: side,
                        depth_or_array_layers: 1,
                    },
                );
            }
        }
        atlas.uploaded = atlas.uploaded.max(set.tiles.len());
    }

    /// The bitmap for a label and the scale from its raster size to the wanted one.
    fn bitmap(&mut self, gpu: &Gpu, label: &LabelSprite) -> Result<(LabelKey, f32)> {
        // Rastering at even sizes keeps a zoom from re-shaping every frame.
        let size = ((label.size / 2.0).round() * 2.0).clamp(6.0, 160.0);
        let scale = label.size / size;
        let key = LabelKey {
            text: label.text.clone(),
            family: label.family.clone(),
            size: size as u32,
            width: (label.width / scale.max(0.01)).ceil().clamp(1.0, 2048.0) as u32,
            color: bytes(label.color),
            outline: bytes(label.outline),
            spread: label.spread.round().clamp(1.0, 4.0) as u32,
        };
        if let Some(bitmap) = self.labels.get_mut(&key) {
            bitmap.used = self.frame;
            return Ok((key, scale));
        }
        let height = (size * 1.35).ceil();
        let mut text = Label::new(
            key.text.as_str(),
            [0.0, 0.0, key.width as f32, height],
            size,
            key.color,
        )
        .ellipsis();
        if let Some(family) = &key.family {
            text = text.with_family(family.as_str());
        }
        let line: Vec<[f32; 4]> = crate::text::raster_line(&text)?
            .as_chunks::<4>()
            .0
            .iter()
            .map(|pixel| premultiply(pixel))
            .collect();
        let inner = [key.width as usize, height as usize];
        let spread = key.spread as usize;
        let pixels = encode(&outlined(&line, inner, premultiply(&key.outline), spread));
        let full = [key.width + 2 * key.spread, height as u32 + 2 * key.spread];
        let art = texture(gpu, full, 1, 1);
        gpu.queue.write_texture(
            art.as_image_copy(),
            &pixels,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(full[0] * 4),
                rows_per_image: Some(full[1]),
            },
            art.size(),
        );
        if self.labels.len() >= MAX_LABEL_BITMAPS
            && let Some(oldest) = self
                .labels
                .iter()
                .min_by_key(|(_, bitmap)| bitmap.used)
                .map(|(key, _)| key.clone())
        {
            self.labels.remove(&oldest);
        }
        self.labels.insert(
            key.clone(),
            Bitmap {
                view: art.create_view(&Default::default()),
                size: full,
                used: self.frame,
            },
        );
        Ok((key, scale))
    }

    fn sprite_bindings(
        &self,
        gpu: &Gpu,
        uniform: &wgpu::Buffer,
        sprites: &[Sprite],
        whole: &wgpu::TextureView,
        hires: [&wgpu::TextureView; 2],
    ) -> Result<wgpu::BindGroup> {
        let atlas = self.atlas.as_ref().context("Graph atlas missing")?;
        let buffer = gpu
            .device
            .create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: Some("Graph sprites"),
                contents: bytemuck::cast_slice(sprites),
                usage: wgpu::BufferUsages::STORAGE,
            });
        let entry = |binding, resource| wgpu::BindGroupEntry { binding, resource };
        let art = wgpu::BindingResource::TextureView;
        Ok(gpu.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("Graph sprites"),
            layout: &self.sprites.get_bind_group_layout(0),
            entries: &[
                entry(0, uniform.as_entire_binding()),
                entry(1, buffer.as_entire_binding()),
                entry(2, wgpu::BindingResource::Sampler(&self.sampler)),
                entry(3, art(&atlas.view)),
                entry(4, art(whole)),
                entry(5, art(hires[0])),
                entry(6, art(hires[1])),
            ],
        }))
    }

    pub(crate) fn draw(
        &mut self,
        gpu: &Gpu,
        target: &wgpu::TextureView,
        size: [u32; 2],
        clip: Bounds,
        frame: &GraphFrame,
        images: &ImageCache,
    ) -> Result<()> {
        let Some([x, y, width, height]) = scissor(clip, size) else {
            return Ok(());
        };
        if frame.sprites.is_empty() && frame.edges.is_empty() && frame.labels.is_empty() {
            return Ok(());
        }
        self.frame += 1;
        self.upload_tiles(gpu, frame);
        let uniform = gpu
            .device
            .create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: Some("Graph view"),
                contents: bytemuck::cast_slice(&[size[0] as f32, size[1] as f32, 0.0, 0.0]),
                usage: wgpu::BufferUsages::UNIFORM,
            });
        let edges = (!frame.edges.is_empty()).then(|| {
            let buffer = gpu
                .device
                .create_buffer_init(&wgpu::util::BufferInitDescriptor {
                    label: Some("Graph edges"),
                    contents: bytemuck::cast_slice(&frame.edges),
                    usage: wgpu::BufferUsages::STORAGE,
                });
            gpu.device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("Graph edges"),
                layout: &self.edges.get_bind_group_layout(0),
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: uniform.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: buffer.as_entire_binding(),
                    },
                ],
            })
        });
        let mut labels = Vec::with_capacity(frame.labels.len());
        for label in &frame.labels {
            let (key, scale) = self.bitmap(gpu, label)?;
            let Some(bitmap) = self.labels.get(&key) else {
                continue;
            };
            let half = bitmap.size.map(|v| v as f32 * scale / 2.0);
            let quad = Sprite {
                rect: [
                    label.centre,
                    label.top - key.spread as f32 * scale + half[1],
                    half[0],
                    half[1],
                ],
                params: [sprite::GLOW, 0.0, label.opacity, 0.0],
                ..Sprite::default()
            };
            labels.push(self.sprite_bindings(
                gpu,
                &uniform,
                &[quad],
                &bitmap.view,
                [&self.blank, &self.blank],
            )?);
        }
        let images = images.borrow();
        let view_of = |image: &Option<ImageAsset>| {
            image
                .as_ref()
                .and_then(|image| images.get(&image.id()))
                .map_or(&self.blank, |layer| &layer.view)
        };
        let nodes = (!frame.sprites.is_empty())
            .then(|| {
                self.sprite_bindings(
                    gpu,
                    &uniform,
                    &frame.sprites,
                    view_of(&frame.glow),
                    [view_of(&frame.hires[0]), view_of(&frame.hires[1])],
                )
            })
            .transpose()?;
        let mut encoder = gpu.device.create_command_encoder(&Default::default());
        {
            let mut pass = load_pass(&mut encoder, target, "Graph");
            pass.set_scissor_rect(x, y, width, height);
            if let Some(bindings) = &edges {
                pass.set_pipeline(&self.edges);
                pass.set_bind_group(0, bindings, &[]);
                pass.draw(0..EDGE_VERTICES, 0..frame.edges.len() as u32);
            }
            pass.set_pipeline(&self.sprites);
            for bindings in &labels {
                pass.set_bind_group(0, bindings, &[]);
                pass.draw(0..4, 0..1);
            }
            if let Some(bindings) = &nodes {
                pass.set_bind_group(0, bindings, &[]);
                pass.draw(0..4, 0..frame.sprites.len() as u32);
            }
        }
        gpu.queue.submit([encoder.finish()]);
        Ok(())
    }
}
