//! Rounded, bordered and gradient rectangles, and tapered cubic strokes.

use crate::{
    gpu::Gpu,
    graph::{Line, Rgba},
    graph_render::{load_pass, scissor},
    scene::Bounds,
};
use anyhow::{Result, ensure};
use serde::Deserialize;
use wgpu::util::DeviceExt;

mod blob;
pub(crate) use blob::BlobRenderer;
pub use blob::{Blob, BlobFrame, BlobRect, BlobShadow, BlobSpec, MAX_BLOB_RECTS};

pub const MAX_STOPS: usize = 8;
pub const MAX_CURVES: usize = 256;
const VERTICES: u32 = 50;

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum GradientKind {
    #[default]
    Linear,
    /// From the centre to the ellipse that touches the rect's edges.
    Radial,
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct Gradient {
    #[serde(default)]
    pub kind: GradientKind,
    /// Degrees; 0 runs left to right and 90 top to bottom. Unused by a radial gradient.
    #[serde(default)]
    pub angle: f32,
    pub stops: Vec<(f32, Rgba)>,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq)]
pub struct CurveWire {
    /// `x0 y0 x1 y1 x2 y2 x3 y3`
    pub points: [f32; 8],
    /// Width at the start and at the end.
    pub width: [f32; 2],
    pub color: Rgba,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Shape {
    Rect {
        bounds: Bounds,
        radius: f32,
        fill: Rgba,
        border: Option<Line>,
        gradient: Option<Gradient>,
    },
    Cubic(CurveWire),
}

fn finite(values: &[f32]) -> bool {
    values.iter().all(|v| v.is_finite() && v.abs() <= 1e6)
}
fn color_ok(color: &Rgba) -> bool {
    color.iter().all(|v| (0.0..=1.0).contains(v))
}

impl Gradient {
    pub(crate) fn validate(&self) -> Result<()> {
        ensure!(
            finite(&[self.angle])
                && (1..=MAX_STOPS).contains(&self.stops.len())
                && self
                    .stops
                    .iter()
                    .all(|(at, color)| (0.0..=1.0).contains(at) && color_ok(color))
                && self.stops.windows(2).all(|w| w[0].0 <= w[1].0),
            "gradient needs 1..{MAX_STOPS} ordered stops in 0..1"
        );
        Ok(())
    }
}

impl CurveWire {
    pub(crate) fn validate(&self) -> Result<()> {
        ensure!(
            finite(&self.points)
                && finite(&self.width)
                && self.width.iter().all(|w| *w >= 0.0)
                && color_ok(&self.color),
            "invalid curve"
        );
        Ok(())
    }
}

impl Shape {
    /// The shape moved by `offset` and scaled to physical pixels.
    pub fn placed(&self, offset: [f32; 2], scale: f32) -> Self {
        match self {
            Self::Rect {
                bounds,
                radius,
                fill,
                border,
                gradient,
            } => Self::Rect {
                bounds: Bounds::new(
                    (bounds.x + offset[0]) * scale,
                    (bounds.y + offset[1]) * scale,
                    bounds.width * scale,
                    bounds.height * scale,
                ),
                radius: radius * scale,
                fill: *fill,
                border: border.map(|b| Line {
                    width: b.width * scale,
                    ..b
                }),
                gradient: gradient.clone(),
            },
            Self::Cubic(curve) => {
                let mut curve = *curve;
                for (i, value) in curve.points.iter_mut().enumerate() {
                    *value = (*value + offset[i % 2]) * scale;
                }
                curve.width = curve.width.map(|w| w * scale);
                Self::Cubic(curve)
            }
        }
    }

    pub(crate) fn valid(&self) -> bool {
        match self {
            Self::Rect { bounds, radius, .. } => {
                finite(&[bounds.x, bounds.y, bounds.width, bounds.height, *radius])
            }
            Self::Cubic(curve) => curve.validate().is_ok(),
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Default, bytemuck::Pod, bytemuck::Zeroable)]
struct Instance {
    a: [f32; 4],
    b: [f32; 4],
    params: [f32; 4],
    color: [f32; 4],
    border: [f32; 4],
    dir: [f32; 4],
    positions: [[f32; 4]; 2],
    stops: [[f32; 4]; MAX_STOPS],
}

fn instance(shape: &Shape) -> Instance {
    let mut out = Instance::default();
    match shape {
        Shape::Rect {
            bounds,
            radius,
            fill,
            border,
            gradient,
        } => {
            out.a = [bounds.x, bounds.y, bounds.width, bounds.height];
            let limit = bounds.width.min(bounds.height).max(0.0) / 2.0;
            out.params = [0.0, radius.clamp(0.0, limit), 0.0, 0.0];
            out.color = *fill;
            if let Some(border) = border {
                out.params[2] = border.width;
                out.border = border.color;
            }
            if let Some(gradient) = gradient {
                let (sin, cos) = gradient.angle.to_radians().sin_cos();
                let radial = f32::from(u8::from(gradient.kind == GradientKind::Radial));
                out.dir = [cos, sin, radial, 0.0];
                let stops = gradient.stops.iter().take(MAX_STOPS);
                out.params[3] = stops.len() as f32;
                for (i, (at, color)) in stops.enumerate() {
                    out.positions[i / 4][i % 4] = *at;
                    out.stops[i] = *color;
                }
            }
        }
        Shape::Cubic(curve) => {
            let p = curve.points;
            out.a = [p[0], p[1], p[2], p[3]];
            out.b = [p[4], p[5], p[6], p[7]];
            out.params[0] = 1.0;
            out.color = curve.color;
            out.dir = [0.0, 0.0, curve.width[0], curve.width[1]];
        }
    }
    out
}

pub(crate) struct ShapeRenderer {
    pipeline: wgpu::RenderPipeline,
}

impl ShapeRenderer {
    pub(crate) fn new(gpu: &Gpu, format: wgpu::TextureFormat) -> Self {
        let module = gpu
            .device
            .create_shader_module(wgpu::include_wgsl!("../shaders/shape.wgsl"));
        let pipeline = gpu
            .device
            .create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some("Hearth shapes"),
                layout: None,
                vertex: wgpu::VertexState {
                    module: &module,
                    entry_point: Some("vertex"),
                    compilation_options: Default::default(),
                    buffers: &[],
                },
                fragment: Some(wgpu::FragmentState {
                    module: &module,
                    entry_point: Some("fragment"),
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
            });
        Self { pipeline }
    }

    pub(crate) fn draw(
        &self,
        gpu: &Gpu,
        target: &wgpu::TextureView,
        size: [u32; 2],
        clip: Bounds,
        shapes: &[Shape],
    ) {
        let Some([x, y, width, height]) = scissor(clip, size) else {
            return;
        };
        if shapes.is_empty() {
            return;
        }
        let instances: Vec<Instance> = shapes.iter().map(instance).collect();
        let buffer = gpu
            .device
            .create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: Some("Shapes"),
                contents: bytemuck::cast_slice(&instances),
                usage: wgpu::BufferUsages::STORAGE,
            });
        let uniform = gpu
            .device
            .create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: Some("Shape view"),
                contents: bytemuck::cast_slice(&[size[0] as f32, size[1] as f32, 0.0, 0.0]),
                usage: wgpu::BufferUsages::UNIFORM,
            });
        let bindings = gpu.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("Shapes"),
            layout: &self.pipeline.get_bind_group_layout(0),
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
        });
        let mut encoder = gpu.device.create_command_encoder(&Default::default());
        {
            let mut pass = load_pass(&mut encoder, target, "Shapes");
            pass.set_scissor_rect(x, y, width, height);
            pass.set_pipeline(&self.pipeline);
            pass.set_bind_group(0, &bindings, &[]);
            pass.draw(0..VERTICES, 0..instances.len() as u32);
        }
        gpu.queue.submit([encoder.finish()]);
    }
}
