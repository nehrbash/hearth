//! How the lock screen arrives and leaves. Nothing here decides anything: a
//! caller that skips it shows the same screen, at rest.

use crate::{
    gpu::Gpu,
    graph_render::load_pass,
    render::Renderer,
    scene::{Scene, rect},
};
use anyhow::{Result, ensure};
use std::{collections::HashMap, time::Duration};
use wgpu::util::DeviceExt;

const SEAL_MS: f32 = 350.0;
const EFFECT_MS: f32 = 200.0;
const CONTENT_MS: f32 = 500.0;
const LEAVE_MS: f32 = 600.0;

const STANDARD: [f32; 4] = [0.2, 0.0, 0.0, 1.0];
pub(super) const FAST_SPATIAL: [f32; 4] = [0.42, 1.67, 0.21, 0.9];
pub(super) const SPATIAL: [f32; 4] = [0.38, 1.21, 0.22, 1.0];
pub(super) const EFFECTS: [f32; 4] = [0.34, 0.8, 0.34, 1.0];

/// A cubic Bézier easing with control points `[x1, y1, x2, y2]`; `y` may leave 0..=1.
pub(super) fn ease([x1, y1, x2, y2]: [f32; 4], t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    if t <= 0.0 || t >= 1.0 {
        return t;
    }
    let curve = |s: f32, a: f32, b: f32| {
        let r = 1.0 - s;
        3.0 * r * r * s * a + 3.0 * r * s * s * b + s * s * s
    };
    let (mut low, mut high) = (0.0_f32, 1.0_f32);
    for _ in 0..24 {
        let middle = (low + high) / 2.0;
        if curve(middle, x1, x2) < t {
            low = middle;
        } else {
            high = middle;
        }
    }
    curve((low + high) / 2.0, y1, y2)
}

/// A layer drawn about the middle of the output.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Pose {
    pub scale: f32,
    pub opacity: f32,
}

impl Pose {
    const REST: Self = Self {
        scale: 1.0,
        opacity: 1.0,
    };
    const HIDDEN: Self = Self {
        scale: 0.0,
        opacity: 0.0,
    };

    fn new(scale: f32, opacity: f32) -> Self {
        Self {
            scale: scale.max(0.0),
            opacity: opacity.clamp(0.0, 1.0),
        }
    }

    fn visible(self) -> bool {
        self.scale > 0.001 && self.opacity > 0.001
    }
}

/// One moment of the arrival or the leaving.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Frame {
    /// The padlock shown before the content and after it.
    pub seal: Pose,
    pub content: Pose,
    /// How far the backdrop has faded into the background colour.
    pub dim: f32,
}

impl Frame {
    pub const REST: Self = Self {
        seal: Pose::HIDDEN,
        content: Pose::REST,
        dim: 0.0,
    };
    /// Before the compositor confirms the lock.
    pub const START: Self = Self {
        seal: Pose::HIDDEN,
        content: Pose::HIDDEN,
        dim: 0.0,
    };

    pub fn at_rest(&self) -> bool {
        *self == Self::REST
    }

    /// `elapsed` after the lock was confirmed. Without a `seal` the content comes at once.
    pub fn arriving(elapsed: Duration, seal: bool) -> Self {
        let ms = elapsed.as_secs_f32() * 1000.0 + if seal { 0.0 } else { SEAL_MS };
        let after = ms - SEAL_MS;
        if after >= CONTENT_MS {
            return Self::REST;
        }
        Self {
            seal: Pose::new(
                ease(FAST_SPATIAL, ms / SEAL_MS),
                1.0 - ease(EFFECTS, after / EFFECT_MS),
            ),
            content: Pose::new(
                ease(SPATIAL, after / CONTENT_MS),
                ease(EFFECTS, after / EFFECT_MS),
            ),
            dim: 0.0,
        }
    }

    /// `elapsed` after the unlock, starting from the frame `self`; `None` once it is over.
    pub fn leaving(&self, elapsed: Duration) -> Option<Self> {
        let ms = elapsed.as_secs_f32() * 1000.0;
        if ms >= LEAVE_MS {
            return None;
        }
        let whole = ease(STANDARD, ms / LEAVE_MS);
        let out = 1.0 - ease(STANDARD, (ms - EFFECT_MS) / (LEAVE_MS - EFFECT_MS));
        Some(Self {
            seal: Pose::new(1.0, whole.max(self.seal.opacity) * out),
            content: Pose::new(
                self.content.scale * (1.0 - ease(SPATIAL, ms / CONTENT_MS)),
                self.content.opacity * (1.0 - ease(STANDARD, ms / EFFECT_MS)),
            ),
            dim: whole,
        })
    }
}

/// What one output shows, bottom to top.
pub struct Layers {
    pub backdrop: Option<Scene>,
    pub seal: Option<Scene>,
    pub content: Scene,
}

const SHADER: &str = r#"
struct Pose {
    scale: f32,
    opacity: f32,
    unused: vec2<f32>,
}
@group(0) @binding(0) var<uniform> pose: Pose;
@group(0) @binding(1) var picture: texture_2d<f32>;
@group(0) @binding(2) var picture_sampler: sampler;
struct Out {
    @builtin(position) position: vec4<f32>,
    @location(0) uv: vec2<f32>,
}
@vertex
fn vertex(@builtin(vertex_index) index: u32) -> Out {
    let uv = vec2(f32(index & 1u), f32(index >> 1u));
    var out: Out;
    out.position = vec4((uv * 2.0 - 1.0) * vec2(1.0, -1.0) * pose.scale, 0.0, 1.0);
    out.uv = uv;
    return out;
}
@fragment
fn fragment(in: Out) -> @location(0) vec4<f32> {
    return textureSampleLevel(picture, picture_sampler, in.uv, 0.0) * pose.opacity;
}
"#;

struct Blit {
    pipeline: wgpu::RenderPipeline,
    sampler: wgpu::Sampler,
}

impl Blit {
    fn new(gpu: &Gpu, format: wgpu::TextureFormat) -> Self {
        let module = gpu
            .device
            .create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some("Lock layer"),
                source: wgpu::ShaderSource::Wgsl(SHADER.into()),
            });
        let pipeline = gpu
            .device
            .create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some("Lock layer"),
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
        let sampler = gpu.device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("Lock layer"),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        Self { pipeline, sampler }
    }

    fn draw(&self, gpu: &Gpu, target: &wgpu::TextureView, picture: &wgpu::TextureView, pose: Pose) {
        let values = [pose.scale, pose.opacity, 0.0, 0.0];
        let uniform = gpu
            .device
            .create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: Some("Lock layer pose"),
                contents: bytemuck::cast_slice(&values),
                usage: wgpu::BufferUsages::UNIFORM,
            });
        let bindings = gpu.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("Lock layer"),
            layout: &self.pipeline.get_bind_group_layout(0),
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: uniform.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(picture),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::Sampler(&self.sampler),
                },
            ],
        });
        let mut encoder = gpu.device.create_command_encoder(&Default::default());
        {
            let mut pass = load_pass(&mut encoder, target, "Lock layer");
            pass.set_pipeline(&self.pipeline);
            pass.set_bind_group(0, &bindings, &[]);
            pass.draw(0..4, 0..1);
        }
        gpu.queue.submit([encoder.finish()]);
    }
}

/// Draws the layers of the lock screen in a pose.
pub struct Stage {
    format: wgpu::TextureFormat,
    /// Linear and opaque.
    background: [f32; 4],
    blit: Option<Blit>,
    /// Offscreen targets by size, held only while something moves.
    targets: HashMap<[u32; 2], wgpu::TextureView>,
    /// Whether dimming clears the surface instead of fading to the background.
    reveal: bool,
}

impl Stage {
    /// `background` is linear; its alpha is ignored.
    pub fn new(format: wgpu::TextureFormat, background: [f32; 4]) -> Self {
        let [r, g, b, _] = background;
        Self {
            format,
            background: [r, g, b, 1.0],
            blit: None,
            targets: HashMap::new(),
            reveal: false,
        }
    }

    /// Lets the leaving fade uncover whatever the compositor draws beneath the surfaces.
    /// Only for after authentication: the surfaces stop being opaque.
    pub fn reveal(&mut self) {
        self.reveal = true;
    }

    pub fn draw(
        &mut self,
        gpu: &Gpu,
        renderer: &mut Renderer,
        target: &wgpu::TextureView,
        size: [u32; 2],
        layers: Layers,
        frame: &Frame,
    ) -> Result<()> {
        ensure!(size[0] > 0 && size[1] > 0, "Lock surface has no size");
        let mut below: Vec<Scene> = layers.backdrop.into_iter().collect();
        if frame.at_rest() {
            self.targets.clear();
            below.push(layers.content);
            return renderer.draw(gpu, target, &Scene::stack(below)?, size);
        }
        let [r, g, b, _] = self.background;
        if frame.dim > 0.0 && !self.reveal {
            let shade = [r, g, b, frame.dim.clamp(0.0, 1.0)];
            below.push(Scene::new(vec![rect(
                0.0,
                0.0,
                size[0] as f32,
                size[1] as f32,
                shade,
            )])?);
        }
        let clear = wgpu::Color {
            r: r.into(),
            g: g.into(),
            b: b.into(),
            a: 1.0,
        };
        if self.reveal {
            let picture = self.target(gpu, size);
            renderer.draw_with_clear(gpu, &picture, &Scene::stack(below)?, size, clear)?;
            let nothing = Scene::stack(Vec::new())?;
            renderer.draw_with_clear(gpu, target, &nothing, size, wgpu::Color::TRANSPARENT)?;
            let backdrop = Pose::new(1.0, 1.0 - frame.dim);
            self.blit(gpu).draw(gpu, target, &picture, backdrop);
        } else {
            renderer.draw_with_clear(gpu, target, &Scene::stack(below)?, size, clear)?;
        }
        let moving = [
            (layers.seal.as_ref(), frame.seal),
            (Some(&layers.content), frame.content),
        ];
        for (scene, pose) in moving {
            let Some(scene) = scene.filter(|_| pose.visible()) else {
                continue;
            };
            let picture = self.target(gpu, size);
            renderer.draw_with_clear(gpu, &picture, scene, size, wgpu::Color::TRANSPARENT)?;
            self.blit(gpu).draw(gpu, target, &picture, pose);
        }
        Ok(())
    }

    fn blit(&mut self, gpu: &Gpu) -> &Blit {
        let format = self.format;
        self.blit.get_or_insert_with(|| Blit::new(gpu, format))
    }

    fn target(&mut self, gpu: &Gpu, size: [u32; 2]) -> wgpu::TextureView {
        let format = self.format;
        self.targets
            .entry(size)
            .or_insert_with(|| {
                gpu.device
                    .create_texture(&wgpu::TextureDescriptor {
                        label: Some("Lock layer"),
                        size: wgpu::Extent3d {
                            width: size[0],
                            height: size[1],
                            depth_or_array_layers: 1,
                        },
                        mip_level_count: 1,
                        sample_count: 1,
                        dimension: wgpu::TextureDimension::D2,
                        format,
                        usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                            | wgpu::TextureUsages::TEXTURE_BINDING,
                        view_formats: &[],
                    })
                    .create_view(&Default::default())
            })
            .clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(value: u64) -> Duration {
        Duration::from_millis(value)
    }

    #[test]
    fn the_arrival_ends_at_rest_and_shows_the_padlock_first() {
        let first = Frame::arriving(ms(200), true);
        assert!(first.seal.visible() && !first.content.visible());
        let bare = Frame::arriving(ms(100), false);
        assert!(bare.content.visible());
        assert!(Frame::arriving(ms(850), true).at_rest());
        assert!(Frame::arriving(ms(500), false).at_rest());
        assert!(Frame::arriving(Duration::from_secs(9_999_999), true).at_rest());
    }

    #[test]
    fn leaving_always_ends() {
        for from in [Frame::REST, Frame::START, Frame::arriving(ms(400), true)] {
            let mut previous = -1.0;
            for at in (0..600).step_by(16) {
                let frame = from.leaving(ms(at)).expect("still leaving");
                assert!(frame.dim >= previous && !frame.at_rest());
                previous = frame.dim;
            }
            assert_eq!(from.leaving(ms(600)), None);
        }
    }

    #[test]
    fn every_pose_can_be_drawn() {
        for at in 0..900 {
            let arriving = Frame::arriving(ms(at), true);
            for frame in [Some(arriving), Frame::REST.leaving(ms(at))]
                .into_iter()
                .flatten()
            {
                for pose in [frame.seal, frame.content] {
                    assert!(pose.scale.is_finite() && (0.0..2.0).contains(&pose.scale));
                    assert!((0.0..=1.0).contains(&pose.opacity));
                }
            }
        }
    }
}
