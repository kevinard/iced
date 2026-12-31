use crate::core::svg::{Data, Handle};
use crate::core::{Color, Radians, Rectangle, Size};
use crate::graphics::text::svg_fonts;

use resvg::usvg;
use rustc_hash::{FxHashMap, FxHashSet};
use tiny_skia::Transform;

use std::cell::RefCell;
use std::collections::hash_map;
use std::fs;
use std::panic;

#[derive(Debug)]
pub struct Pipeline {
    cache: RefCell<Cache>,
}

impl Pipeline {
    pub fn new() -> Self {
        Self {
            cache: RefCell::new(Cache::default()),
        }
    }

    pub fn viewport_dimensions(&self, handle: &Handle) -> Size<u32> {
        self.cache
            .borrow_mut()
            .viewport_dimensions(handle)
            .unwrap_or(Size::new(0, 0))
    }

    /// Draw in physical `bounds`, turned around their center.
    pub fn draw(
        &mut self,
        handle: &Handle,
        color: Option<Color>,
        bounds: Rectangle,
        opacity: f32,
        pixels: &mut tiny_skia::PixmapMut<'_>,
        rotation: Radians,
        clip_mask: Option<&tiny_skia::Mask>,
    ) {
        if let Some(image) = self.cache.borrow_mut().draw(
            handle,
            color,
            Size::new(bounds.width as u32, bounds.height as u32),
        ) {
            let (x, y) = (bounds.x as i32, bounds.y as i32);

            // Turned around its own center, a square picture stays on the
            // pixel grid at right angles.
            let (transform, quality) = if rotation.0 == 0.0 {
                (Transform::identity(), tiny_skia::FilterQuality::Nearest)
            } else {
                (
                    Transform::from_rotate_at(
                        rotation.0.to_degrees(),
                        x as f32 + image.width() as f32 / 2.0,
                        y as f32 + image.height() as f32 / 2.0,
                    ),
                    tiny_skia::FilterQuality::Bilinear,
                )
            };

            pixels.draw_pixmap(
                x,
                y,
                image,
                &tiny_skia::PixmapPaint {
                    opacity,
                    quality,
                    ..tiny_skia::PixmapPaint::default()
                },
                transform,
                clip_mask,
            );
        }
    }

    pub fn trim_cache(&mut self) {
        self.cache.borrow_mut().trim();
    }
}

#[derive(Default)]
struct Cache {
    trees: FxHashMap<u64, Option<resvg::usvg::Tree>>,
    tree_hits: FxHashSet<u64>,
    rasters: FxHashMap<RasterKey, tiny_skia::Pixmap>,
    raster_hits: FxHashSet<RasterKey>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct RasterKey {
    id: u64,
    color: Option<[u8; 4]>,
    size: Size<u32>,
}

fn parse(contents: &[u8]) -> Option<usvg::Tree> {
    let options = usvg::Options {
        fontdb: svg_fonts(contents),
        ..usvg::Options::default()
    };

    usvg::Tree::from_data(contents, &options).ok()
}

impl Cache {
    fn load(&mut self, handle: &Handle) -> Option<&usvg::Tree> {
        let id = handle.id();

        if let hash_map::Entry::Vacant(entry) = self.trees.entry(id) {
            let svg = match handle.data() {
                Data::Path(path) => {
                    fs::read(path).ok().and_then(|contents| parse(&contents))
                }
                Data::Bytes(bytes) => parse(bytes),
            };

            let _ = entry.insert(svg);
        }

        let _ = self.tree_hits.insert(id);
        self.trees.get(&id).unwrap().as_ref()
    }

    fn viewport_dimensions(&mut self, handle: &Handle) -> Option<Size<u32>> {
        let tree = self.load(handle)?;
        let size = tree.size();

        Some(Size::new(size.width() as u32, size.height() as u32))
    }

    fn draw(
        &mut self,
        handle: &Handle,
        color: Option<Color>,
        size: Size<u32>,
    ) -> Option<tiny_skia::PixmapRef<'_>> {
        if size.width == 0 || size.height == 0 {
            return None;
        }

        let key = RasterKey {
            id: handle.id(),
            color: color.map(Color::into_rgba8),
            size,
        };

        #[allow(clippy::map_entry)]
        if !self.rasters.contains_key(&key) {
            let tree = self.load(handle)?;

            let mut image = tiny_skia::Pixmap::new(size.width, size.height)?;

            let tree_size = tree.size().to_int_size();

            let target_size = if size.width > size.height {
                tree_size.scale_to_width(size.width)
            } else {
                tree_size.scale_to_height(size.height)
            };

            let transform = if let Some(target_size) = target_size {
                let tree_size = tree_size.to_size();
                let target_size = target_size.to_size();

                tiny_skia::Transform::from_scale(
                    target_size.width() / tree_size.width(),
                    target_size.height() / tree_size.height(),
                )
            } else {
                tiny_skia::Transform::default()
            };

            // SVG rendering can panic on malformed or complex vectors.
            // We catch panics to prevent crashes and continue gracefully.
            let render = panic::catch_unwind(panic::AssertUnwindSafe(|| {
                resvg::render(tree, transform, &mut image.as_mut());
            }));

            if let Err(error) = render {
                log::warn!("SVG rendering for {handle:?} panicked: {error:?}");
            }

            if let Some([r, g, b, _]) = key.color {
                // Apply color filter
                for pixel in
                    bytemuck::cast_slice_mut::<u8, u32>(image.data_mut())
                {
                    *pixel = bytemuck::cast(
                        tiny_skia::ColorU8::from_rgba(
                            b,
                            g,
                            r,
                            (*pixel >> 24) as u8,
                        )
                        .premultiply(),
                    );
                }
            } else {
                // Swap R and B channels for `softbuffer` presentation
                for pixel in
                    bytemuck::cast_slice_mut::<u8, u32>(image.data_mut())
                {
                    *pixel = *pixel & 0xFF00_FF00
                        | ((0x0000_00FF & *pixel) << 16)
                        | ((0x00FF_0000 & *pixel) >> 16);
                }
            }

            let _ = self.rasters.insert(key, image);
        }

        let _ = self.raster_hits.insert(key);
        self.rasters.get(&key).map(tiny_skia::Pixmap::as_ref)
    }

    fn trim(&mut self) {
        self.trees.retain(|key, _| self.tree_hits.contains(key));
        self.rasters.retain(|key, _| self.raster_hits.contains(key));

        self.tree_hits.clear();
        self.raster_hits.clear();
    }
}

impl std::fmt::Debug for Cache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Cache")
            .field("tree_hits", &self.tree_hits)
            .field("rasters", &self.rasters)
            .field("raster_hits", &self.raster_hits)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_turned_picture_keeps_its_size_and_turns() {
        // Red above blue.
        let handle = Handle::from_memory(
            br##"<svg xmlns="http://www.w3.org/2000/svg" width="16" height="16">
            <path fill="#ff0000" d="M0 0h16v8H0z"/>
            <path fill="#0000ff" d="M0 8h16v8H0z"/></svg>"##
                .as_slice(),
        );
        let mut pixmap = tiny_skia::Pixmap::new(24, 24).unwrap();

        Pipeline::new().draw(
            &handle,
            None,
            Rectangle::new((4.0, 4.0).into(), Size::new(16.0, 16.0)),
            1.0,
            &mut pixmap.as_mut(),
            Radians(std::f32::consts::FRAC_PI_2),
            None,
        );

        // Presentation order is BGRA. Clockwise, the top becomes the right side.
        let pixel = |x, y| {
            let p = pixmap.pixel(x, y).unwrap();
            [p.blue(), p.green(), p.red(), p.alpha()]
        };
        assert_eq!(pixel(18, 12), [255, 0, 0, 255], "right");
        assert_eq!(pixel(5, 12), [0, 0, 255, 255], "left");
        assert_eq!(pixel(2, 12), [0, 0, 0, 0], "outside");
    }
    #[test]
    fn text_is_drawn_with_the_system_fonts() {
        let svg = |text: &str| {
            Handle::from_memory(
                format!(
                    r#"<svg xmlns="http://www.w3.org/2000/svg" width="32" height="32">
                    <text y="24" font-size="24">{text}</text></svg>"#
                )
                .into_bytes(),
            )
        };
        let mut cache = Cache::default();
        let mut ink = |text| {
            let picture =
                cache.draw(&svg(text), None, Size::new(32, 32)).unwrap();
            picture.pixels().iter().filter(|p| p.alpha() > 0).count()
        };

        assert!(ink("W") > 20);
        assert_eq!(ink(""), 0);
    }
}
