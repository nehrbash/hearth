//! The `shader` node: one fragment pass from a WGSL file in the installed shader root.
//! Wire data names a file; received text is never compiled.

use crate::{
    effects::ImageCache,
    gpu::Gpu,
    graph::Fade,
    graph_render::{load_pass, scissor},
    scene::{Bounds, ImageAsset},
};
use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use std::{collections::HashMap, io::Read, path::Path, sync::OnceLock};
use wgpu::util::DeviceExt;

pub const MAX_IMAGES: usize = 4;
/// As in `HEADER`, four to a vector.
pub const MAX_PARAMS: usize = 64;
const MAX_SOURCE: u64 = 64 * 1024;
const MAX_FILES: usize = 64;

static SOURCES: OnceLock<HashMap<String, String>> = OnceLock::new();

fn name_ok(name: &str) -> bool {
    name.len() <= 128
        && name.ends_with(".wgsl")
        && !name.starts_with('.')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

fn read_root(directory: &Path) -> Result<HashMap<String, String>> {
    let mut sources = HashMap::new();
    let entries = std::fs::read_dir(directory)
        .with_context(|| format!("Cannot read shaders in {}", directory.display()))?;
    for entry in entries {
        let entry = entry?;
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if !name_ok(&name) || !std::fs::metadata(entry.path())?.is_file() {
            continue;
        }
        ensure!(sources.len() < MAX_FILES, "more than {MAX_FILES} shaders");
        let mut text = String::new();
        std::fs::File::open(entry.path())?
            .take(MAX_SOURCE + 1)
            .read_to_string(&mut text)?;
        ensure!(
            text.len() as u64 <= MAX_SOURCE,
            "shader {name} exceeds 64 KiB"
        );
        sources.insert(name, text);
    }
    Ok(sources)
}

/// Reads the config root's shaders for this process; a second call is refused.
pub fn install_root(directory: &Path) -> Result<()> {
    SOURCES
        .set(read_root(directory)?)
        .map_err(|_| anyhow::anyhow!("A shader root is already installed"))
}

pub fn installed() -> bool {
    SOURCES.get().is_some()
}

fn thirty() -> f32 {
    30.0
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct ShaderSpec {
    pub name: String,
    #[serde(default)]
    pub images: Vec<String>,
    #[serde(default)]
    pub params: Vec<f32>,
    #[serde(default)]
    pub camera_of: Option<String>,
    #[serde(default = "thirty")]
    pub fps: f32,
    #[serde(default)]
    pub progress: Option<Fade>,
}

impl ShaderSpec {
    pub fn validate(&self) -> Result<()> {
        ensure!(name_ok(&self.name), "invalid shader name");
        ensure!(
            self.images.len() <= MAX_IMAGES,
            "shader takes at most {MAX_IMAGES} images"
        );
        ensure!(
            self.params.len() <= MAX_PARAMS && self.params.iter().all(|v| v.is_finite()),
            "shader takes at most {MAX_PARAMS} finite params"
        );
        ensure!(
            self.fps.is_finite()
                && self
                    .progress
                    .as_ref()
                    .is_none_or(|p| [p.from, p.to, p.ms].iter().all(|v| v.is_finite())),
            "invalid shader timing"
        );
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct ShaderFrame {
    pub bounds: Bounds,
    pub name: String,
    pub images: Vec<ImageAsset>,
    pub params: [f32; MAX_PARAMS],
    pub scale: f32,
    pub time: f32,
    pub age: f32,
    pub progress: f32,
    /// `pan_x, pan_y, zoom, 0` in logical pixels.
    pub camera: [f32; 4],
}

const HEADER: &str = r#"
struct Uniforms {
    size: vec2<f32>,
    scale: f32,
    time: f32,
    age: f32,
    progress: f32,
    pad: vec2<f32>,
    camera: vec4<f32>,
    params: array<vec4<f32>, 16>,
}
@group(0) @binding(0) var<uniform> u: Uniforms;
@group(0) @binding(1) var samp: sampler;
@group(0) @binding(2) var image0: texture_2d<f32>;
@group(0) @binding(3) var image1: texture_2d<f32>;
@group(0) @binding(4) var image2: texture_2d<f32>;
@group(0) @binding(5) var image3: texture_2d<f32>;
@group(0) @binding(6) var<uniform> hearth_area: vec4<f32>;
struct VertexOut {
    @builtin(position) position: vec4<f32>,
    @location(0) uv: vec2<f32>,
}
@vertex
fn hearth_vertex(@builtin(vertex_index) index: u32) -> VertexOut {
    let uv = vec2(f32(index & 1u), f32(index >> 1u));
    let at = hearth_area.xy + uv * hearth_area.zw;
    var out: VertexOut;
    out.position = vec4(at.x * 2.0 - 1.0, 1.0 - at.y * 2.0, 0.0, 1.0);
    out.uv = uv;
    return out;
}
"#;

pub(crate) struct ShaderNodeRenderer {
    format: wgpu::TextureFormat,
    layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
    blank: wgpu::TextureView,
    /// `None` records a shader that failed, so it is reported once.
    pipelines: HashMap<String, Option<wgpu::RenderPipeline>>,
}

impl ShaderNodeRenderer {
    pub(crate) fn new(gpu: &Gpu, format: wgpu::TextureFormat) -> Self {
        let uniform = |binding, visibility| wgpu::BindGroupLayoutEntry {
            binding,
            visibility,
            ty: wgpu::BindingType::Buffer {
                ty: wgpu::BufferBindingType::Uniform,
                has_dynamic_offset: false,
                min_binding_size: None,
            },
            count: None,
        };
        let art = |binding| wgpu::BindGroupLayoutEntry {
            binding,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Texture {
                sample_type: wgpu::TextureSampleType::Float { filterable: true },
                view_dimension: wgpu::TextureViewDimension::D2,
                multisampled: false,
            },
            count: None,
        };
        let layout = gpu
            .device
            .create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some("Shader node"),
                entries: &[
                    uniform(0, wgpu::ShaderStages::VERTEX_FRAGMENT),
                    wgpu::BindGroupLayoutEntry {
                        binding: 1,
                        visibility: wgpu::ShaderStages::FRAGMENT,
                        ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                        count: None,
                    },
                    art(2),
                    art(3),
                    art(4),
                    art(5),
                    uniform(6, wgpu::ShaderStages::VERTEX),
                ],
            });
        let blank = gpu
            .device
            .create_texture(&wgpu::TextureDescriptor {
                label: Some("Absent image"),
                size: wgpu::Extent3d::default(),
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Rgba8UnormSrgb,
                usage: wgpu::TextureUsages::TEXTURE_BINDING,
                view_formats: &[],
            })
            .create_view(&Default::default());
        let sampler = gpu.device.create_sampler(&wgpu::SamplerDescriptor {
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            mipmap_filter: wgpu::MipmapFilterMode::Linear,
            address_mode_u: wgpu::AddressMode::Repeat,
            address_mode_v: wgpu::AddressMode::Repeat,
            ..Default::default()
        });
        Self {
            format,
            layout,
            sampler,
            blank,
            pipelines: HashMap::new(),
        }
    }

    fn compile(&self, gpu: &Gpu, name: &str) -> Result<wgpu::RenderPipeline> {
        let source = SOURCES
            .get()
            .and_then(|sources| sources.get(name))
            .with_context(|| format!("no shader {name} is installed"))?;
        let errors = gpu.device.push_error_scope(wgpu::ErrorFilter::Validation);
        let module = gpu
            .device
            .create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some("Shader node"),
                source: wgpu::ShaderSource::Wgsl(format!("{HEADER}\n{source}").into()),
            });
        let layout = gpu
            .device
            .create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("Shader node"),
                bind_group_layouts: &[&self.layout],
                immediate_size: 0,
            });
        let pipeline = gpu
            .device
            .create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some("Shader node"),
                layout: Some(&layout),
                vertex: wgpu::VertexState {
                    module: &module,
                    entry_point: Some("hearth_vertex"),
                    compilation_options: Default::default(),
                    buffers: &[],
                },
                fragment: Some(wgpu::FragmentState {
                    module: &module,
                    entry_point: Some("fragment"),
                    compilation_options: Default::default(),
                    targets: &[Some(wgpu::ColorTargetState {
                        format: self.format,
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
            });
        if let Some(error) = pollster::block_on(errors.pop()) {
            anyhow::bail!("shader {name}: {error}");
        }
        Ok(pipeline)
    }

    pub(crate) fn draw(
        &mut self,
        gpu: &Gpu,
        target: &wgpu::TextureView,
        size: [u32; 2],
        clip: Bounds,
        frame: &ShaderFrame,
        images: &ImageCache,
    ) {
        let Some([x, y, width, height]) = scissor(clip, size) else {
            return;
        };
        if !self.pipelines.contains_key(&frame.name) {
            let pipeline = self
                .compile(gpu, &frame.name)
                .inspect_err(|error| eprintln!("shader node not drawn: {error:#}"))
                .ok();
            self.pipelines.insert(frame.name.clone(), pipeline);
        }
        let Some(Some(pipeline)) = self.pipelines.get(&frame.name) else {
            return;
        };
        let b = frame.bounds;
        let mut values = [0.0f32; 12 + MAX_PARAMS];
        values[..6].copy_from_slice(&[
            b.width,
            b.height,
            frame.scale,
            frame.time,
            frame.age,
            frame.progress,
        ]);
        values[8..12].copy_from_slice(&frame.camera);
        values[12..].copy_from_slice(&frame.params);
        let area = [
            b.x / size[0] as f32,
            b.y / size[1] as f32,
            b.width / size[0] as f32,
            b.height / size[1] as f32,
        ];
        let buffer = |contents: &[f32]| {
            gpu.device
                .create_buffer_init(&wgpu::util::BufferInitDescriptor {
                    label: Some("Shader node uniforms"),
                    contents: bytemuck::cast_slice(contents),
                    usage: wgpu::BufferUsages::UNIFORM,
                })
        };
        let (uniforms, area) = (buffer(&values), buffer(&area));
        let images = images.borrow();
        let view = |index: usize| {
            wgpu::BindingResource::TextureView(
                frame
                    .images
                    .get(index)
                    .and_then(|image| images.get(&image.id()))
                    .map_or(&self.blank, |layer| &layer.view),
            )
        };
        let entry = |binding, resource| wgpu::BindGroupEntry { binding, resource };
        let bindings = gpu.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("Shader node"),
            layout: &self.layout,
            entries: &[
                entry(0, uniforms.as_entire_binding()),
                entry(1, wgpu::BindingResource::Sampler(&self.sampler)),
                entry(2, view(0)),
                entry(3, view(1)),
                entry(4, view(2)),
                entry(5, view(3)),
                entry(6, area.as_entire_binding()),
            ],
        });
        let mut encoder = gpu.device.create_command_encoder(&Default::default());
        {
            let mut pass = load_pass(&mut encoder, target, "Shader node");
            pass.set_scissor_rect(x, y, width, height);
            pass.set_pipeline(pipeline);
            pass.set_bind_group(0, &bindings, &[]);
            pass.draw(0..4, 0..1);
        }
        gpu.queue.submit([encoder.finish()]);
    }
}
