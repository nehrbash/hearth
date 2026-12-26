//! Screen edges a stage keeps free of tiled windows.
//!
//! An overlay covering its whole output cannot reserve space itself, so each
//! reserved edge gets its own one-pixel transparent surface that takes no input.

use serde_json::Value;
use smithay_client_toolkit::{
    compositor::{CompositorState, Region},
    shell::{
        WaylandSurface,
        wlr_layer::{Anchor, KeyboardInteractivity, Layer, LayerShell, LayerSurface},
    },
    shm::{
        Shm,
        slot::{Buffer, SlotPool},
    },
};
use wayland_client::{
    QueueHandle,
    protocol::{wl_output, wl_shm},
};

use anyhow::{Context, Result};

use super::Stage;

const EDGES: [Anchor; 4] = [Anchor::LEFT, Anchor::TOP, Anchor::RIGHT, Anchor::BOTTOM];
const LIMIT: i64 = 4096;

/// The logical pixels `data` reserves at the left, top, right and bottom.
pub(super) fn requested(data: Option<&Value>) -> [i32; 4] {
    let Some(list) = data
        .and_then(|data| data.get("reserve"))
        .and_then(Value::as_array)
        .filter(|list| list.len() == 4)
    else {
        return [0; 4];
    };
    std::array::from_fn(|edge| list[edge].as_i64().unwrap_or(0).clamp(0, LIMIT) as i32)
}

struct Strip {
    // The pool's memory backs the buffer for as long as the surface shows it.
    _pool: SlotPool,
    buffer: Buffer,
    layer: LayerSurface,
}

#[derive(Default)]
pub(super) struct Reservation {
    sizes: [i32; 4],
    strips: [Option<Strip>; 4],
}

impl Reservation {
    pub(super) fn apply(
        &mut self,
        sizes: [i32; 4],
        output: Option<&wl_output::WlOutput>,
        shell: &LayerShell,
        compositor: &CompositorState,
        shm: &Shm,
        qh: &QueueHandle<Stage>,
    ) -> Result<()> {
        for (edge, size) in sizes.into_iter().enumerate() {
            if self.sizes[edge] == size {
                continue;
            }
            // Remembered even on failure, so a compositor refusing it is asked once.
            self.sizes[edge] = size;
            if size == 0 {
                self.strips[edge] = None;
            } else if let Some(strip) = &self.strips[edge] {
                strip.layer.set_exclusive_zone(size);
                strip.layer.commit();
            } else {
                self.strips[edge] = Some(strip(
                    EDGES[edge],
                    size,
                    output,
                    shell,
                    compositor,
                    shm,
                    qh,
                )?);
            }
        }
        Ok(())
    }

    pub(super) fn clear(&mut self) {
        *self = Self::default();
    }

    /// Maps the strip `layer` belongs to; false when it is not one.
    pub(super) fn configure(&self, layer: &LayerSurface) -> bool {
        let Some(strip) = self.strips.iter().flatten().find(|s| &s.layer == layer) else {
            return false;
        };
        let surface = strip.layer.wl_surface();
        if strip.buffer.attach_to(surface).is_ok() {
            surface.damage_buffer(0, 0, 1, 1);
        }
        strip.layer.commit();
        true
    }

    /// Forgets the strip `layer` belongs to; false when it is not one.
    pub(super) fn closed(&mut self, layer: &LayerSurface) -> bool {
        let Some(edge) = self
            .strips
            .iter()
            .position(|strip| strip.as_ref().is_some_and(|s| &s.layer == layer))
        else {
            return false;
        };
        self.strips[edge] = None;
        self.sizes[edge] = 0;
        true
    }
}

fn strip(
    edge: Anchor,
    size: i32,
    output: Option<&wl_output::WlOutput>,
    shell: &LayerShell,
    compositor: &CompositorState,
    shm: &Shm,
    qh: &QueueHandle<Stage>,
) -> Result<Strip> {
    let mut pool = SlotPool::new(4, shm).context("Cannot allocate a reserved edge")?;
    let (buffer, canvas) = pool.create_buffer(1, 1, 4, wl_shm::Format::Argb8888)?;
    canvas.fill(0);
    let region = Region::new(compositor)?;
    let layer = shell.create_layer_surface(
        qh,
        compositor.create_surface(qh),
        // Hyprland gives each layer in turn what lower ones left: on a lower layer
        // than a bar, these would push it in.
        Layer::Top,
        Some("hearth-reserve"),
        output,
    );
    layer.set_anchor(edge);
    layer.set_size(1, 1);
    layer.set_exclusive_zone(size);
    layer.set_keyboard_interactivity(KeyboardInteractivity::None);
    layer
        .wl_surface()
        .set_input_region(Some(region.wl_region()));
    layer.commit();
    Ok(Strip {
        _pool: pool,
        buffer,
        layer,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn requested_edges_are_bounded_and_default_to_none() {
        let edges = |value: Value| requested(Some(&json!({ "reserve": value })));
        assert_eq!(requested(None), [0; 4]);
        assert_eq!(edges(json!([0, 10, 12, 14])), [0, 10, 12, 14]);
        assert_eq!(edges(json!([-3, 9999, "x", 1])), [0, 4096, 0, 1]);
        assert_eq!(edges(json!([1, 2, 3])), [0; 4]);
        assert_eq!(edges(json!("all")), [0; 4]);
    }
}
