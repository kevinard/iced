use crate::core::{Color, Rectangle, Size};
use crate::graphics::compositor::{self, Information};
use crate::graphics::damage;
use crate::graphics::error::{self, Error};
use crate::graphics::{self, Shell, Viewport};
use crate::{Layer, Renderer, Settings};

use std::collections::VecDeque;
use std::num::NonZeroU32;

pub struct Compositor {
    context: softbuffer::Context<Box<dyn compositor::Display>>,
    settings: Settings,
}

pub struct Surface {
    window: softbuffer::Surface<
        Box<dyn compositor::Display>,
        Box<dyn compositor::Window>,
    >,
    clip_mask: tiny_skia::Mask,
    layer_stack: VecDeque<Vec<Layer>>,
    background_color: Color,
    max_age: u8,
}

impl crate::graphics::Compositor for Compositor {
    type Renderer = Renderer;
    type Surface = Surface;

    async fn with_backend(
        settings: graphics::Settings,
        display: impl compositor::Display,
        _compatible_window: impl compositor::Window,
        _shell: Shell,
        backend: Option<&str>,
    ) -> Result<Self, Error> {
        match backend {
            None | Some("tiny-skia") | Some("tiny_skia") => {
                Ok(new(settings.into(), display))
            }
            Some(backend) => Err(Error::GraphicsAdapterNotFound {
                backend: "tiny-skia",
                reason: error::Reason::DidNotMatch {
                    preferred_backend: backend.to_owned(),
                },
            }),
        }
    }

    fn create_renderer(&self) -> Self::Renderer {
        Renderer::new(
            self.settings.default_font,
            self.settings.default_text_size,
        )
    }

    fn create_surface<W: compositor::Window + Clone>(
        &mut self,
        window: W,
        width: u32,
        height: u32,
    ) -> Self::Surface {
        let window = softbuffer::Surface::new(
            &self.context,
            Box::new(window.clone()) as _,
        )
        .expect("Create softbuffer surface for window");

        let mut surface = Surface {
            window,
            clip_mask: tiny_skia::Mask::new(1, 1).expect("Create clip mask"),
            layer_stack: VecDeque::new(),
            background_color: Color::BLACK,
            max_age: 0,
        };

        if width > 0 && height > 0 {
            self.configure_surface(&mut surface, width, height);
        }

        surface
    }

    fn configure_surface(
        &mut self,
        surface: &mut Self::Surface,
        width: u32,
        height: u32,
    ) {
        // The renderer writes premultiplied pixels. Without support for them the
        // surface is opaque, as on platforms with no transparent windows.
        let alpha_mode = [
            softbuffer::AlphaMode::Premultiplied,
            softbuffer::AlphaMode::Ignored,
        ]
        .into_iter()
        .find(|mode| surface.window.supports_alpha_mode(*mode))
        .unwrap_or_default();

        surface
            .window
            .configure(
                NonZeroU32::new(width).expect("Non-zero width"),
                NonZeroU32::new(height).expect("Non-zero height"),
                alpha_mode,
            )
            .expect("Configure surface");

        surface.layer_stack.clear();
    }

    fn information(&self) -> Information {
        Information {
            adapter: String::from("CPU"),
            backend: String::from("tiny-skia"),
        }
    }

    fn present(
        &mut self,
        renderer: &mut Self::Renderer,
        surface: &mut Self::Surface,
        viewport: &Viewport,
        background_color: Color,
        on_pre_present: impl FnOnce(),
    ) -> Result<(), compositor::SurfaceError> {
        present(
            renderer,
            surface,
            viewport,
            background_color,
            on_pre_present,
        )
    }

    fn screenshot(
        &mut self,
        renderer: &mut Self::Renderer,
        viewport: &Viewport,
        background_color: Color,
    ) -> Vec<u8> {
        screenshot(renderer, viewport, background_color)
    }
}

pub fn new(
    settings: Settings,
    display: impl compositor::Display,
) -> Compositor {
    #[allow(unsafe_code)]
    let context = softbuffer::Context::new(Box::new(display) as _)
        .expect("Create softbuffer context");

    Compositor { context, settings }
}

pub fn present(
    renderer: &mut Renderer,
    surface: &mut Surface,
    viewport: &Viewport,
    background_color: Color,
    on_pre_present: impl FnOnce(),
) -> Result<(), compositor::SurfaceError> {
    let mut buffer = surface
        .window
        .next_buffer()
        .map_err(|_| compositor::SurfaceError::Lost)?;

    if surface.background_color != background_color {
        surface.layer_stack.clear();
        surface.background_color = background_color;
    }

    let age = buffer.age();
    surface.max_age = surface.max_age.max(age).max(1);
    surface.layer_stack.truncate(surface.max_age as usize);

    let layers = renderer.layers();
    let bounds = Rectangle::with_size(viewport.logical_size());
    let changed_since = |age: u8| {
        let previous = (age as usize)
            .checked_sub(1)
            .and_then(|index| surface.layer_stack.get(index));

        match previous {
            Some(previous) => damage::group(
                damage::diff(
                    previous,
                    layers,
                    |layer| vec![layer.bounds],
                    Layer::damage,
                ),
                bounds,
            ),
            None => vec![bounds],
        }
    };

    // The buffer misses what changed since it was last used, which can be
    // several frames ago. The display already shows the latest frame.
    let damage = changed_since(age);
    let display_damage = if age == 1 {
        damage.clone()
    } else {
        changed_since(1)
    };

    surface.layer_stack.push_front(layers.to_vec());

    if !damage.is_empty() {
        // Rows may be padded: draw on a pixel map as wide as a whole row. The
        // clip mask must have the same size.
        let row_width = buffer.byte_stride().get() / 4;
        let height = buffer.height().get();

        if (surface.clip_mask.width(), surface.clip_mask.height())
            != (row_width, height)
        {
            surface.clip_mask = tiny_skia::Mask::new(row_width, height)
                .expect("Create clip mask");
        }

        let mut pixels = tiny_skia::PixmapMut::from_bytes(
            buffer.data_u8(),
            row_width,
            height,
        )
        .expect("Create pixel map");

        renderer.draw(
            &mut pixels,
            &mut surface.clip_mask,
            viewport,
            &damage,
            background_color,
        );
    }

    let display_damage =
        physical_damage(&display_damage, viewport.scale_factor());

    on_pre_present();
    buffer
        .present_with_damage(&display_damage)
        .map_err(|_| compositor::SurfaceError::Lost)
}

/// The physical pixels `damage` touches, and at least one: compositors take a
/// new buffer without damage for a completely new picture.
fn physical_damage(
    damage: &[Rectangle],
    scale_factor: f32,
) -> Vec<softbuffer::Rect> {
    let rect = |bounds: Rectangle| {
        let (x, y) = (bounds.x.max(0.0) as u32, bounds.y.max(0.0) as u32);
        let length = |end: f32, start| {
            NonZeroU32::new((end.ceil() as u32).saturating_sub(start))
                .unwrap_or(NonZeroU32::MIN)
        };

        softbuffer::Rect {
            x,
            y,
            width: length(bounds.x + bounds.width, x),
            height: length(bounds.y + bounds.height, y),
        }
    };

    if damage.is_empty() {
        vec![rect(Rectangle::default())]
    } else {
        damage
            .iter()
            .map(|bounds| rect(*bounds * scale_factor))
            .collect()
    }
}

pub fn screenshot(
    renderer: &mut Renderer,
    viewport: &Viewport,
    background_color: Color,
) -> Vec<u8> {
    let size = viewport.physical_size();

    let mut offscreen_buffer: Vec<u32> =
        vec![0; size.width as usize * size.height as usize];

    let mut clip_mask = tiny_skia::Mask::new(size.width, size.height)
        .expect("Create clip mask");

    renderer.draw(
        &mut tiny_skia::PixmapMut::from_bytes(
            bytemuck::cast_slice_mut(&mut offscreen_buffer),
            size.width,
            size.height,
        )
        .expect("Create offscreen pixel map"),
        &mut clip_mask,
        viewport,
        &[Rectangle::with_size(Size::new(
            size.width as f32,
            size.height as f32,
        ))],
        background_color,
    );

    offscreen_buffer.iter().fold(
        Vec::with_capacity(offscreen_buffer.len() * 4),
        |mut acc, pixel| {
            const A_MASK: u32 = 0xFF_00_00_00;
            const R_MASK: u32 = 0x00_FF_00_00;
            const G_MASK: u32 = 0x00_00_FF_00;
            const B_MASK: u32 = 0x00_00_00_FF;

            let a = ((A_MASK & pixel) >> 24) as u8;
            let r = ((R_MASK & pixel) >> 16) as u8;
            let g = ((G_MASK & pixel) >> 8) as u8;
            let b = (B_MASK & pixel) as u8;

            acc.extend([r, g, b, a]);
            acc
        },
    )
}
