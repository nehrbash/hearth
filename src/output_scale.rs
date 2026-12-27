//! Drawing at an output's exact scale. A compositor without the fractional-scale and
//! viewporter protocols gets whole buffer scales instead.

use wayland_client::{
    Connection, Dispatch, Proxy, QueueHandle,
    globals::GlobalList,
    protocol::wl_surface::{self, WlSurface},
};
use wayland_protocols::wp::{
    fractional_scale::v1::client::{
        wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1,
        wp_fractional_scale_v1::{self, WpFractionalScaleV1},
    },
    viewporter::client::{wp_viewport::WpViewport, wp_viewporter::WpViewporter},
};

/// Told the exact scale the compositor wants for a surface.
pub trait ScaleHandler: Sized {
    fn preferred_scale(&mut self, qh: &QueueHandle<Self>, surface: &WlSurface, scale: f32);
}

/// The two globals, when the compositor has both.
pub struct OutputScaling(Option<(WpViewporter, WpFractionalScaleManagerV1)>);

impl OutputScaling {
    pub fn bind<D>(globals: &GlobalList, qh: &QueueHandle<D>) -> Self
    where
        D: Dispatch<WpViewporter, ()> + Dispatch<WpFractionalScaleManagerV1, ()> + 'static,
    {
        Self(
            globals
                .bind(qh, 1..=1, ())
                .ok()
                .zip(globals.bind(qh, 1..=1, ()).ok()),
        )
    }

    pub fn attach<D>(&self, surface: &WlSurface, qh: &QueueHandle<D>) -> SurfaceScale
    where
        D: Dispatch<WpViewport, ()> + Dispatch<WpFractionalScaleV1, WlSurface> + 'static,
    {
        SurfaceScale(self.0.as_ref().map(|(viewporter, manager)| {
            (
                viewporter.get_viewport(surface, qh, ()),
                manager.get_fractional_scale(surface, qh, surface.clone()),
            )
        }))
    }
}

/// One surface's hold on its scale. Must drop before the surface does.
pub struct SurfaceScale(Option<(WpViewport, WpFractionalScaleV1)>);

impl SurfaceScale {
    /// A surface that only ever has whole scales.
    pub fn whole() -> Self {
        Self(None)
    }

    /// Whole-scale events are to be ignored, as `preferred_scale` gives the exact one.
    pub fn exact(&self) -> bool {
        self.0.is_some()
    }

    /// Declares a buffer for a LOGICAL surface at `scale` and returns its size.
    pub fn apply(&self, surface: &WlSurface, logical: (u32, u32), scale: f32) -> (u32, u32) {
        if let Some((viewport, _)) = &self.0 {
            viewport.set_destination(logical.0.max(1) as i32, logical.1.max(1) as i32);
        } else if surface.version() >= wl_surface::REQ_SET_BUFFER_SCALE_SINCE {
            surface.set_buffer_scale(scale as i32);
        }
        physical(logical, scale)
    }
}

impl Drop for SurfaceScale {
    fn drop(&mut self) {
        if let Some((viewport, fractional)) = &self.0 {
            viewport.destroy();
            fractional.destroy();
        }
    }
}

/// The pixels a LOGICAL size covers, rounded as the fractional-scale protocol has it.
pub fn physical(logical: (u32, u32), scale: f32) -> (u32, u32) {
    let side = |value: u32| (f64::from(value) * f64::from(scale)).round() as u32;
    (side(logical.0), side(logical.1))
}

/// The largest logical side whose pixels fit in LIMIT.
pub fn logical_limit(limit: u32, scale: f32) -> u32 {
    (f64::from(limit) / f64::from(scale)) as u32
}

impl<D> Dispatch<WpFractionalScaleV1, WlSurface, D> for OutputScaling
where
    D: Dispatch<WpFractionalScaleV1, WlSurface> + ScaleHandler,
{
    fn event(
        state: &mut D,
        _: &WpFractionalScaleV1,
        event: wp_fractional_scale_v1::Event,
        surface: &WlSurface,
        _: &Connection,
        qh: &QueueHandle<D>,
    ) {
        if let wp_fractional_scale_v1::Event::PreferredScale { scale } = event {
            state.preferred_scale(qh, surface, (scale as f32 / 120.0).clamp(1.0, 8.0));
        }
    }
}

#[macro_export]
macro_rules! delegate_output_scaling {
    ($state:ty) => {
        ::wayland_client::delegate_noop!($state:
            ::wayland_protocols::wp::viewporter::client::wp_viewporter::WpViewporter);
        ::wayland_client::delegate_noop!($state:
            ::wayland_protocols::wp::viewporter::client::wp_viewport::WpViewport);
        ::wayland_client::delegate_noop!($state:
            ::wayland_protocols::wp::fractional_scale::v1::client::wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1);
        ::wayland_client::delegate_dispatch!($state: [
            ::wayland_protocols::wp::fractional_scale::v1::client::wp_fractional_scale_v1::WpFractionalScaleV1:
                ::wayland_client::protocol::wl_surface::WlSurface
        ] => $crate::output_scale::OutputScaling);
    };
}
