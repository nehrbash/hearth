//! One surface melted together from a screen frame and rounded rectangles.

use super::{color_ok, finite};
use crate::{
    gpu::Gpu,
    graph::Rgba,
    graph_render::{load_pass, scissor},
    scene::Bounds,
};
use anyhow::{Result, ensure};
use serde::Deserialize;
use wgpu::util::DeviceExt;

/// Rectangles a node may declare, and as many again may be set from Rust.
pub const MAX_BLOB_RECTS: usize = 16;
/// Must equal the array length in `blob.wgsl`.
const CAPACITY: usize = MAX_BLOB_RECTS * 2;

#[derive(Clone, Copy, Debug, Deserialize, PartialEq)]
pub struct BlobRect {
    pub bounds: [f32; 4],
    #[serde(default)]
    pub radius: f32,
}

/// Fills the area between `outer`, else the blob's bounds, and the rounded `inner` rectangle.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq)]
pub struct BlobFrame {
    pub inner: [f32; 4],
    /// A thicker border than is drawn leaves room for fillets wider than the visible one.
    #[serde(default)]
    pub outer: Option<[f32; 4]>,
    #[serde(default)]
    pub radius: f32,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq)]
pub struct BlobShadow {
    pub color: Rgba,
    pub size: f32,
}

/// What a blob is made of, in the coordinates of its bounds.
#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
pub struct BlobSpec {
    /// Radius of the fillets where parts meet.
    #[serde(default)]
    pub smoothing: f32,
    #[serde(default)]
    pub frame: Option<BlobFrame>,
    #[serde(default)]
    pub rects: Vec<BlobRect>,
    #[serde(default)]
    pub shadow: Option<BlobShadow>,
}

fn round_box_ok(bounds: &[f32; 4], radius: f32) -> bool {
    finite(bounds) && finite(&[radius]) && bounds[2] >= 0.0 && bounds[3] >= 0.0 && radius >= 0.0
}

impl BlobRect {
    pub(crate) fn valid(&self) -> bool {
        round_box_ok(&self.bounds, self.radius)
    }
}

impl BlobSpec {
    pub(crate) fn validate(&self) -> Result<()> {
        ensure!(
            finite(&[self.smoothing]) && self.smoothing >= 0.0,
            "blob smoothing must be finite and not negative"
        );
        ensure!(
            self.rects.len() <= MAX_BLOB_RECTS,
            "blob takes at most {MAX_BLOB_RECTS} rects"
        );
        ensure!(self.rects.iter().all(BlobRect::valid), "invalid blob rect");
        ensure!(
            self.frame
                .is_none_or(|frame| round_box_ok(&frame.inner, frame.radius)
                    && frame.outer.is_none_or(|outer| round_box_ok(&outer, 0.0))),
            "invalid blob frame"
        );
        ensure!(
            self.shadow.is_none_or(|shadow| color_ok(&shadow.color)
                && finite(&[shadow.size])
                && shadow.size >= 0.0),
            "invalid blob shadow"
        );
        Ok(())
    }
}

/// A blob ready to draw. Nothing is painted outside `bounds`.
#[derive(Clone, Debug, PartialEq)]
pub struct Blob {
    pub bounds: Bounds,
    pub color: Rgba,
    pub spec: BlobSpec,
}

impl Blob {
    /// The blob moved by `offset` and scaled to physical pixels.
    pub fn placed(&self, offset: [f32; 2], scale: f32) -> Self {
        let place = |[x, y, w, h]: [f32; 4]| {
            [
                (x + offset[0]) * scale,
                (y + offset[1]) * scale,
                w * scale,
                h * scale,
            ]
        };
        let Bounds {
            x,
            y,
            width,
            height,
        } = self.bounds;
        let [x, y, width, height] = place([x, y, width, height]);
        Self {
            bounds: Bounds::new(x, y, width, height),
            color: self.color,
            spec: BlobSpec {
                smoothing: self.spec.smoothing * scale,
                frame: self.spec.frame.map(|frame| BlobFrame {
                    inner: place(frame.inner),
                    outer: frame.outer.map(place),
                    radius: frame.radius * scale,
                }),
                rects: self
                    .spec
                    .rects
                    .iter()
                    .map(|rect| BlobRect {
                        bounds: place(rect.bounds),
                        radius: rect.radius * scale,
                    })
                    .collect(),
                shadow: self.spec.shadow.map(|shadow| BlobShadow {
                    size: shadow.size * scale,
                    ..shadow
                }),
            },
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, bytemuck::Pod, bytemuck::Zeroable)]
struct Uniforms {
    /// target width and height, smoothing, rect count
    view: [f32; 4],
    /// centre and half size
    outer: [f32; 4],
    inner: [f32; 4],
    /// frame radius, whether there is a frame, shadow size
    params: [f32; 4],
    color: [f32; 4],
    shadow: [f32; 4],
    /// centre and half size, then the radius
    rects: [[[f32; 4]; 2]; CAPACITY],
}

fn centred([x, y, w, h]: [f32; 4]) -> [f32; 4] {
    [x + w / 2.0, y + h / 2.0, w / 2.0, h / 2.0]
}

fn fitted(radius: f32, bounds: [f32; 4]) -> f32 {
    radius.min(bounds[2].min(bounds[3]) / 2.0).max(0.0)
}

/// `None` when nothing would show.
fn uniforms(blob: &Blob, offset: [f32; 2], size: [u32; 2]) -> Option<Uniforms> {
    let blob = blob.placed(offset, 1.0);
    let mut rects = [[[0.0; 4]; 2]; CAPACITY];
    let mut count = 0;
    let shown = blob
        .spec
        .rects
        .iter()
        .filter(|rect| rect.bounds[2] > 0.0 && rect.bounds[3] > 0.0);
    for (slot, rect) in rects.iter_mut().zip(shown) {
        *slot = [
            centred(rect.bounds),
            [fitted(rect.radius, rect.bounds), 0.0, 0.0, 0.0],
        ];
        count += 1;
    }
    if count == 0 && blob.spec.frame.is_none() {
        return None;
    }
    let bounds = blob.bounds;
    let frame = blob.spec.frame;
    Some(Uniforms {
        view: [
            size[0] as f32,
            size[1] as f32,
            // A zero-width smoothstep is undefined.
            blob.spec.smoothing.max(0.01),
            count as f32,
        ],
        outer: centred(frame.and_then(|frame| frame.outer).unwrap_or([
            bounds.x,
            bounds.y,
            bounds.width,
            bounds.height,
        ])),
        inner: frame.map_or([0.0; 4], |frame| centred(frame.inner)),
        params: [
            frame.map_or(0.0, |frame| fitted(frame.radius, frame.inner)),
            f32::from(u8::from(frame.is_some())),
            blob.spec.shadow.map_or(0.0, |shadow| shadow.size),
            0.0,
        ],
        color: blob.color,
        shadow: blob.spec.shadow.map_or([0.0; 4], |shadow| shadow.color),
        rects,
    })
}

pub(crate) struct BlobRenderer {
    pipeline: wgpu::RenderPipeline,
}

impl BlobRenderer {
    pub(crate) fn new(gpu: &Gpu, format: wgpu::TextureFormat) -> Self {
        let module = gpu
            .device
            .create_shader_module(wgpu::include_wgsl!("../../shaders/blob.wgsl"));
        let pipeline = gpu
            .device
            .create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some("Hearth blob"),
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
        offset: [f32; 2],
        blob: &Blob,
    ) {
        let bounds = blob.placed(offset, 1.0).bounds;
        let Some([x, y, width, height]) = clip
            .intersection(bounds)
            .and_then(|clip| scissor(clip, size))
        else {
            return;
        };
        let Some(uniforms) = uniforms(blob, offset, size) else {
            return;
        };
        let buffer = gpu
            .device
            .create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: Some("Blob"),
                contents: bytemuck::bytes_of(&uniforms),
                usage: wgpu::BufferUsages::UNIFORM,
            });
        let bindings = gpu.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("Blob"),
            layout: &self.pipeline.get_bind_group_layout(0),
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: buffer.as_entire_binding(),
            }],
        });
        let mut encoder = gpu.device.create_command_encoder(&Default::default());
        {
            let mut pass = load_pass(&mut encoder, target, "Blob");
            pass.set_scissor_rect(x, y, width, height);
            pass.set_pipeline(&self.pipeline);
            pass.set_bind_group(0, &bindings, &[]);
            pass.draw(0..4, 0..1);
        }
        gpu.queue.submit([encoder.finish()]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Context;
    use serde_json::json;

    fn blob(spec: BlobSpec) -> Blob {
        Blob {
            bounds: Bounds::new(0.0, 0.0, 200.0, 100.0),
            color: [1.0, 0.0, 0.0, 1.0],
            spec,
        }
    }

    #[test]
    fn blobs_parse_with_optional_parts_and_reject_bad_geometry() -> Result<()> {
        let parse = |value| -> Result<BlobSpec> {
            let spec: BlobSpec = serde_json::from_value(value)?;
            spec.validate()?;
            Ok(spec)
        };
        let full = parse(json!({"smoothing":20,
            "frame":{"inner":[8,8,184,84],"radius":17},
            "rects":[{"bounds":[50,60,40,40],"radius":12},{"bounds":[0,0,0,0]}],
            "shadow":{"color":[0,0,0,0.5],"size":12}}))?;
        assert_eq!(full.rects.len(), 2);
        assert_eq!(full.frame.map(|frame| frame.radius), Some(17.0));
        assert_eq!(parse(json!({}))?, BlobSpec::default());
        let rect = json!({"bounds":[0,0,1,1]});
        assert!(parse(json!({"rects":vec![rect.clone(); 16]})).is_ok());
        for bad in [
            json!({"smoothing":-1}),
            json!({"rects":vec![rect; 17]}),
            json!({"rects":[{"bounds":[0,0,-1,1]}]}),
            json!({"rects":[{"bounds":[0,0,1,1],"radius":-1}]}),
            json!({"frame":{"radius":3}}),
            json!({"frame":{"inner":[0,0,1e9,1]}}),
            json!({"shadow":{"color":[2,0,0,1],"size":1}}),
            json!({"shadow":{"color":[0,0,0,1],"size":-1}}),
        ] {
            assert!(parse(bad.clone()).is_err(), "{bad}");
        }
        Ok(())
    }

    #[test]
    fn empty_rects_draw_nothing_and_radii_fit_their_box() -> Result<()> {
        let rect = |bounds, radius| BlobRect { bounds, radius };
        let empty = blob(BlobSpec {
            rects: vec![rect([10.0, 10.0, 0.0, 20.0], 4.0)],
            ..BlobSpec::default()
        });
        assert_eq!(uniforms(&empty, [0.0; 2], [200, 100]), None);
        let mixed = blob(BlobSpec {
            rects: vec![
                rect([10.0, 10.0, 0.0, 20.0], 4.0),
                rect([10.0, 20.0, 40.0, 20.0], 99.0),
            ],
            ..BlobSpec::default()
        });
        let made = uniforms(&mixed, [1.0, 2.0], [200, 100]).context("one rect shows")?;
        assert_eq!(made.view[3], 1.0);
        assert_eq!(
            made.rects[0],
            [[31.0, 32.0, 20.0, 10.0], [10.0, 0.0, 0.0, 0.0]]
        );
        Ok(())
    }

    #[test]
    fn placing_scales_every_length() {
        let placed = blob(BlobSpec {
            smoothing: 10.0,
            frame: Some(BlobFrame {
                inner: [5.0, 5.0, 100.0, 50.0],
                outer: Some([-5.0, -5.0, 120.0, 70.0]),
                radius: 8.0,
            }),
            rects: vec![BlobRect {
                bounds: [1.0, 2.0, 3.0, 4.0],
                radius: 1.0,
            }],
            shadow: Some(BlobShadow {
                color: [0.0; 4],
                size: 6.0,
            }),
        })
        .placed([1.0, 1.0], 2.0);
        assert_eq!(placed.bounds, Bounds::new(2.0, 2.0, 400.0, 200.0));
        assert_eq!(placed.spec.smoothing, 20.0);
        assert_eq!(
            placed.spec.frame,
            Some(BlobFrame {
                inner: [12.0, 12.0, 200.0, 100.0],
                outer: Some([-8.0, -8.0, 240.0, 140.0]),
                radius: 16.0,
            })
        );
        assert_eq!(placed.spec.rects[0].bounds, [4.0, 6.0, 6.0, 8.0]);
        assert_eq!(placed.spec.shadow.map(|shadow| shadow.size), Some(12.0));
    }

    #[test]
    fn a_blob_joins_its_parts_and_stays_within_its_bounds() -> Result<()> {
        let gpu = pollster::block_on(Gpu::request(&Gpu::instance(), None))?;
        let layer = crate::effects::Layer::new(&gpu, [220, 100])?;
        let shape = blob(BlobSpec {
            smoothing: 20.0,
            frame: Some(BlobFrame {
                inner: [10.0, 10.0, 180.0, 80.0],
                outer: None,
                radius: 10.0,
            }),
            rects: vec![BlobRect {
                bounds: [80.0, 60.0, 40.0, 40.0],
                radius: 8.0,
            }],
            shadow: None,
        });
        let scene = crate::scene::Scene::new(vec![crate::scene::Node::Blob(shape.into())])?;
        crate::render::Renderer::new(&gpu, crate::effects::LAYER_FORMAT).draw_with_clear(
            &gpu,
            &layer.view,
            &scene,
            layer.size,
            wgpu::Color::TRANSPARENT,
        )?;
        let pixels = crate::render::read_texture(&gpu, &layer.texture, 220, 100)?;
        let alpha = |x: usize, y: usize| pixels[(y * 220 + x) * 4 + 3];
        assert_eq!(alpha(2, 50), 255, "frame");
        assert_eq!(alpha(0, 0), 255, "frame corner");
        assert_eq!(alpha(100, 75), 255, "rect");
        assert_eq!(alpha(100, 40), 0, "inner area");
        assert_eq!(alpha(210, 50), 0, "outside the bounds");
        assert!(alpha(77, 87) > 0, "a fillet fills the corner they form");
        Ok(())
    }
}
