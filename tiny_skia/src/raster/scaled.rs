//! Bilinear drawing of an image that is only moved and scaled.
//!
//! `tiny_skia` runs its general floating-point pipeline for these. Here every
//! column's source position is computed once, and each step runs over a whole
//! row of channels in 16-bit fixed point, which compilers turn into SIMD.
use crate::core::Rectangle;

/// Where a destination column or row samples the source.
#[derive(Clone, Copy)]
struct Sample {
    first: usize,
    second: usize,
    /// The share of `second`, out of 256.
    weight: u16,
}

/// Draws the premultiplied `image` through `transform`, which must have no
/// skew and a positive scale, over the pixels of `target` in `clip`.
pub fn draw(
    image: tiny_skia::PixmapRef<'_>,
    transform: tiny_skia::Transform,
    opacity: f32,
    target: &mut tiny_skia::PixmapMut<'_>,
    clip: Rectangle,
) {
    let opacity = (opacity.clamp(0.0, 1.0) * 256.0).round() as u16;
    if opacity == 0 {
        return;
    }

    let (left, columns) = samples(
        image.width(),
        transform.sx,
        transform.tx,
        (clip.x, clip.width),
        target.width(),
    );
    let (top, rows) = samples(
        image.height(),
        transform.sy,
        transform.ty,
        (clip.y, clip.height),
        target.height(),
    );
    if columns.is_empty() || rows.is_empty() {
        return;
    }

    let source: &[u32] = bytemuck::cast_slice(image.data());
    let source_width = image.width() as usize;
    let target_width = target.width() as usize;
    let target: &mut [u32] = bytemuck::cast_slice_mut(target.data_mut());

    // The source columns in use, blended between the two rows of each line.
    let first_column = columns[0].first;
    let last_column = columns[columns.len() - 1].second;
    let mut line = vec![0u32; last_column - first_column + 1];

    // Both neighbors of each destination pixel, their blend, and what the
    // blend lets through of the pixel below it.
    let mut left_pixels = vec![0u32; columns.len()];
    let mut right_pixels = vec![0u32; columns.len()];
    let mut colors = vec![0u32; columns.len()];
    let mut below = vec![0u32; columns.len()];
    let weights: Vec<u16> = columns
        .iter()
        .flat_map(|column| [column.weight; 4])
        .collect();

    for (y, row) in rows.iter().enumerate() {
        let source_line = |row: usize| {
            channels(&source[row * source_width..][first_column..=last_column])
        };
        for ((channel, above), below) in channels_mut(&mut line)
            .iter_mut()
            .zip(source_line(row.first))
            .zip(source_line(row.second))
        {
            *channel = mix(*above, *below, row.weight);
        }
        if opacity < 256 {
            for channel in channels_mut(&mut line) {
                *channel = mix(0, *channel, opacity);
            }
        }

        for ((left, right), column) in
            left_pixels.iter_mut().zip(&mut right_pixels).zip(&columns)
        {
            *left = line[column.first - first_column];
            *right = line[column.second - first_column];
        }
        for (((channel, left), right), weight) in channels_mut(&mut colors)
            .iter_mut()
            .zip(channels(&left_pixels))
            .zip(channels(&right_pixels))
            .zip(&weights)
        {
            *channel = mix(*left, *right, *weight);
        }

        for (below, color) in below.iter_mut().zip(&colors) {
            *below = (255 - (color >> 24)) * 0x0101_0101;
        }
        let output =
            &mut target[(top + y) * target_width + left..][..columns.len()];
        for ((channel, color), below) in channels_mut(output)
            .iter_mut()
            .zip(channels(&colors))
            .zip(channels(&below))
        {
            // 255 maps to 256, so that a transparent color changes nothing.
            let below = u16::from(*below);
            *channel =
                color.saturating_add(mix(0, *channel, below + (below >> 7)));
        }
    }
}

fn channels(pixels: &[u32]) -> &[u8] {
    bytemuck::cast_slice(pixels)
}

fn channels_mut(pixels: &mut [u32]) -> &mut [u8] {
    bytemuck::cast_slice_mut(pixels)
}

/// The first destination pixel whose center lies in both the image and the
/// clip, and the samples from there on.
fn samples(
    source: u32,
    scale: f32,
    offset: f32,
    (clip_start, clip_length): (f32, f32),
    target: u32,
) -> (usize, Vec<Sample>) {
    let first_center = |edge: f32| (edge - 0.5).ceil();
    let start = first_center(offset.max(clip_start)).max(0.0);
    let end = first_center(
        (offset + source as f32 * scale).min(clip_start + clip_length),
    )
    .min(target as f32);
    if start >= end {
        return (0, Vec::new());
    }

    let last = source as i32 - 1;
    let samples = (start as u32..end as u32)
        .map(|position| {
            let center = (position as f32 + 0.5 - offset) / scale - 0.5;
            let first = center.floor();
            Sample {
                first: (first as i32).clamp(0, last) as usize,
                second: (first as i32 + 1).clamp(0, last) as usize,
                weight: ((center - first) * 256.0) as u16,
            }
        })
        .collect();

    (start as usize, samples)
}

/// `weight` out of 256 of `b`, and the rest of `a`.
#[inline(always)]
fn mix(a: u8, b: u8, weight: u16) -> u8 {
    ((u16::from(a) * (256 - weight) + u16::from(b) * weight) >> 8) as u8
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A premultiplied picture with edges, gradients and transparency.
    fn picture(width: u32, height: u32) -> tiny_skia::Pixmap {
        let mut picture = tiny_skia::Pixmap::new(width, height).unwrap();
        for (i, pixel) in picture.pixels_mut().iter_mut().enumerate() {
            let (x, y) = (i as u32 % width, i as u32 / width);
            let alpha = if x < width / 3 { 255 } else { (y * 7) as u8 };
            *pixel = tiny_skia::ColorU8::from_rgba(
                (x * 5) as u8,
                (y * 3) as u8,
                if (x / 4 + y / 4) % 2 == 0 { 230 } else { 20 },
                alpha,
            )
            .premultiply();
        }
        picture
    }

    /// The largest difference in any channel from what `tiny_skia` draws.
    fn difference(scale: f32, offset: (f32, f32), opacity: f32) -> u8 {
        let image = picture(61, 47);
        let mut expected = tiny_skia::Pixmap::new(80, 70).unwrap();
        expected.fill(tiny_skia::Color::from_rgba8(40, 90, 160, 200));
        let mut drawn = expected.clone();
        let transform = tiny_skia::Transform::from_row(
            scale, 0.0, 0.0, scale, offset.0, offset.1,
        );
        expected.draw_pixmap(
            0,
            0,
            image.as_ref(),
            &tiny_skia::PixmapPaint {
                quality: tiny_skia::FilterQuality::Bilinear,
                opacity,
                ..Default::default()
            },
            transform,
            None,
        );
        draw(
            image.as_ref(),
            transform,
            opacity,
            &mut drawn.as_mut(),
            Rectangle {
                x: 0.0,
                y: 0.0,
                width: 80.0,
                height: 70.0,
            },
        );
        expected
            .data()
            .iter()
            .zip(drawn.data())
            .map(|(a, b)| a.abs_diff(*b))
            .max()
            .unwrap()
    }

    #[test]
    fn matches_the_general_pipeline() {
        for (scale, offset, opacity) in [
            (0.95, (3.0, 2.0), 1.0),
            (0.97, (4.0, 5.0), 0.4),
            (1.1, (-6.0, 7.0), 0.8),
            (1.0, (9.0, 0.0), 0.15),
        ] {
            let difference = difference(scale, offset, opacity);
            assert!(difference <= 4, "{scale} {offset:?}: {difference}");
        }
    }

    #[test]
    fn stays_inside_the_clip() {
        let image = picture(20, 20);
        let mut target = tiny_skia::Pixmap::new(20, 20).unwrap();
        draw(
            image.as_ref(),
            tiny_skia::Transform::identity(),
            1.0,
            &mut target.as_mut(),
            Rectangle {
                x: 4.0,
                y: 6.0,
                width: 3.0,
                height: 2.0,
            },
        );
        for (i, pixel) in target.pixels().iter().enumerate() {
            let inside =
                (4..7).contains(&(i % 20)) && (6..8).contains(&(i / 20));
            assert_eq!(pixel.alpha() > 0, inside, "{i}");
        }
    }
}
