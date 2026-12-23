use crate::{
    BgraImage, DefaultImageDecoder, ImageCacheError, ImageDecodeLimits, ImageDecoder, ImageFormat,
    ImageFrame, RenderImage, size,
};
use anyhow::{Context as _, Result};
use image::codecs::{gif::GifDecoder, webp::WebPDecoder};
use image::error::UnsupportedErrorKind;
use image::metadata::{LoopCount, Orientation};
use image::{AnimationDecoder as _, DynamicImage, Frame, Rgba, RgbaImage};
use smallvec::SmallVec;
use std::io::Cursor;
use std::sync::LazyLock;
use std::time::Duration;

impl BgraImage {
    /// Converts an owned RGBA image to BGRA in place.
    pub fn from_rgba(buffer: RgbaImage) -> Result<Self> {
        let (width, height) = buffer.dimensions();
        let mut pixels = buffer.into_raw_bgra();
        pixels.truncate(width as usize * height as usize * 4);
        Self::from_bgra(width, height, pixels)
    }
}

impl ImageFrame {
    /// Converts an owned RGBA image to a frame in place.
    pub fn from_rgba(buffer: RgbaImage, delay: Duration) -> Result<Self> {
        Ok(Self {
            image: BgraImage::from_rgba(buffer)?,
            delay,
        })
    }
}

impl RenderImage {
    /// Create an image from `image` frames whose channels are already in BGRA order.
    pub fn new(data: impl Into<SmallVec<[Frame; 1]>>) -> Self {
        Self::from_frames(data.into().into_iter().map(|frame| {
            let delay = frame.delay().into();
            let buffer = frame.into_buffer();
            let (width, height) = buffer.dimensions();
            let mut pixels = buffer.into_raw();
            pixels.truncate(width as usize * height as usize * 4);
            ImageFrame {
                image: BgraImage {
                    size: size(width.into(), height.into()),
                    pixels,
                    premultiplied: false,
                },
                delay,
            }
        }))
    }

    /// Get the delay in `image` units.
    #[deprecated(since = "0.4.0", note = "use frame_duration instead")]
    pub fn delay(&self, frame_index: usize) -> image::Delay {
        image::Delay::from_saturating_duration(self.frame_duration(frame_index))
    }
}

impl From<image::ImageError> for ImageCacheError {
    fn from(value: image::ImageError) -> Self {
        Self::from(anyhow::Error::new(value))
    }
}

/// Distinguishes a missing reader from an error inside a supported format.
fn static_decoder(
    bytes: &[u8],
    format: image::ImageFormat,
) -> Result<Option<impl image::ImageDecoder + '_>> {
    match image::ImageReader::with_format(Cursor::new(bytes), format).into_decoder() {
        Ok(decoder) => Ok(Some(decoder)),
        Err(image::ImageError::Unsupported(error))
            if matches!(error.kind(), UnsupportedErrorKind::Format(_)) =>
        {
            Ok(None)
        }
        Err(error) => Err(error).context("creating image decoder"),
    }
}

/// `image` 0.25 misreports [DDS](https://github.com/image-rs/image/pull/2784)
/// and [AVIF](https://github.com/image-rs/image/pull/2791). A linked reader
/// rejects empty input as malformed rather than reporting a missing format.
fn readable_formats() -> impl Iterator<Item = image::ImageFormat> {
    static FORMATS: LazyLock<Vec<image::ImageFormat>> = LazyLock::new(|| {
        image::ImageFormat::all()
            .filter(|format| match format {
                image::ImageFormat::Dds | image::ImageFormat::Avif => {
                    !matches!(static_decoder(&[], *format), Ok(None))
                }
                other => other.reading_enabled(),
            })
            .collect()
    });
    FORMATS.iter().copied()
}

impl ImageDecoder for DefaultImageDecoder {
    fn formats(&self) -> &[ImageFormat] {
        static FORMATS: LazyLock<Vec<ImageFormat>> = LazyLock::new(|| {
            let mut formats = readable_formats()
                .filter_map(|format| {
                    let mime = if format == image::ImageFormat::Farbfeld {
                        "image/x-farbfeld"
                    } else {
                        format.to_mime_type()
                    };
                    ImageFormat::from_mime_type(mime)
                })
                .collect::<Vec<_>>();
            let preferred = [
                ImageFormat::PNG,
                ImageFormat::JPEG,
                ImageFormat::WEBP,
                ImageFormat::GIF,
            ];
            formats.sort_by_key(|format| {
                preferred
                    .iter()
                    .position(|f| f == format)
                    .unwrap_or(preferred.len())
            });
            formats
        });
        &FORMATS
    }

    fn extensions(&self) -> &'static [&'static str] {
        static EXTENSIONS: LazyLock<Vec<&str>> = LazyLock::new(|| {
            readable_formats()
                .filter(|format| *format != image::ImageFormat::Tga)
                .flat_map(image::ImageFormat::extensions_str)
                .copied()
                .collect()
        });
        &EXTENSIONS
    }

    fn decode(
        &self,
        bytes: &[u8],
        format: Option<&ImageFormat>,
        limits: ImageDecodeLimits,
    ) -> Result<Option<RenderImage>> {
        let format = match format.map(ImageFormat::mime_type) {
            None => image::guess_format(bytes).ok(),
            Some("image/ico") => Some(image::ImageFormat::Ico),
            Some("image/x-farbfeld") => Some(image::ImageFormat::Farbfeld),
            Some(mime) => image::ImageFormat::from_mime_type(mime),
        };
        let Some(format) = format else {
            return Ok(None);
        };
        let ImageDecodeLimits {
            max_image_bytes,
            max_frame_bytes,
        } = limits;
        let image = match format {
            image::ImageFormat::Gif => decode_gif_image(bytes, max_frame_bytes)?,
            image::ImageFormat::WebP => {
                let mut decoder = WebPDecoder::new(Cursor::new(bytes))?;
                if decoder.has_animation() {
                    let _ = decoder.set_background_color(Rgba([0, 0, 0, 0]));
                    // В WebP первый показ входит в счётчик, в GIF он идёт до повторов.
                    let repeats = match decoder.loop_count() {
                        LoopCount::Infinite => None,
                        LoopCount::Finite(count) => Some(count.get() - 1),
                    };
                    decode_animated_frames(decoder, "WebP", max_frame_bytes, repeats)?
                } else {
                    decode_static_image(decoder, max_image_bytes)?
                }
            }
            format => {
                let Some(decoder) = static_decoder(bytes, format)? else {
                    return Ok(None);
                };
                decode_static_image(decoder, max_image_bytes)?
            }
        };
        Ok(Some(image))
    }
}

fn rgba_bytes(width: u32, height: u32) -> u64 {
    (u64::from(width) * u64::from(height)).saturating_mul(4)
}

fn check_decoded_size(decoder: &impl image::ImageDecoder, max_decoded_bytes: u64) -> Result<()> {
    // `image` only enforces its own limit in `ImageReader::decode`, which we don't use.
    let (width, height) = decoder.dimensions();
    let required_bytes = decoder.total_bytes().max(rgba_bytes(width, height));
    if required_bytes > max_decoded_bytes {
        anyhow::bail!(
            "image of {width}x{height} pixels needs {required_bytes} bytes to decode, \
             which exceeds the limit of {max_decoded_bytes} bytes"
        );
    }
    Ok(())
}

fn decode_static_image(
    mut decoder: impl image::ImageDecoder,
    max_decoded_bytes: u64,
) -> Result<RenderImage> {
    check_decoded_size(&decoder, max_decoded_bytes)?;
    // Damaged metadata doesn't prevent the pixels from decoding.
    let orientation = decoder.orientation().unwrap_or_else(|error| {
        log::warn!("Ignoring unreadable image orientation: {error}");
        Orientation::NoTransforms
    });
    if let Some(plan) = in_place_decode_plan(&decoder, orientation)? {
        let mut pixels = vec![[0u8; 4]; plan.count];
        decoder
            .read_image(&mut pixels.as_flattened_mut()[..plan.src_len])
            .context("decoding image")?;
        expand_and_orient_in_place(&mut pixels, plan);
        let frame = ImageFrame::from_bgra(
            plan.width,
            plan.height,
            pixels.into_flattened(),
            Duration::ZERO,
        )?;
        return Ok(RenderImage::from_frames([frame]));
    }
    let mut image = DynamicImage::from_decoder(decoder).context("decoding image")?;
    if let DynamicImage::ImageRgb8(rgb) = &image
        && matches!(
            orientation,
            Orientation::Rotate90
                | Orientation::Rotate270
                | Orientation::Rotate90FlipH
                | Orientation::Rotate270FlipH
        )
    {
        let frame = rotated_rgb_frame(rgb, orientation)?;
        return Ok(RenderImage::from_frames([frame]));
    }
    if matches!(
        orientation,
        Orientation::Rotate90
            | Orientation::Rotate270
            | Orientation::Rotate90FlipH
            | Orientation::Rotate270FlipH
    ) {
        let frame = match &image {
            DynamicImage::ImageRgb16(rgb) => Some(rotated_wide_frame(
                rgb.dimensions(),
                rgb.as_chunks::<3>().0,
                orientation,
            )?),
            DynamicImage::ImageRgba16(rgba) => Some(rotated_wide_frame(
                rgba.dimensions(),
                rgba.as_chunks::<4>().0,
                orientation,
            )?),
            _ => None,
        };
        if let Some(frame) = frame {
            return Ok(RenderImage::from_frames([frame]));
        }
    }
    image.apply_orientation(orientation);

    let frame = match image {
        DynamicImage::ImageRgb8(rgb) => {
            let (width, height) = rgb.dimensions();
            let pixels = rgb
                .as_chunks::<3>()
                .0
                .iter()
                .map(|&[r, g, b]| [b, g, r, 255])
                .collect::<Vec<_>>()
                .into_flattened();
            ImageFrame::from_bgra(width, height, pixels, Duration::ZERO)?
        }
        image => ImageFrame::from_rgba(image.into_rgba8(), Duration::ZERO)?,
    };
    Ok(RenderImage::from_frames([frame]))
}

#[derive(Clone, Copy)]
enum InPlacePixelFormat {
    Rgb8,
    La8,
    L8,
    L16,
    La16,
}

#[derive(Clone, Copy)]
enum SameSizeOrientation {
    None,
    Rotate180,
    FlipHorizontal,
    FlipVertical,
}

#[derive(Clone, Copy)]
struct InPlaceDecodePlan {
    format: InPlacePixelFormat,
    orientation: SameSizeOrientation,
    width: u32,
    height: u32,
    count: usize,
    src_len: usize,
}

fn in_place_decode_plan(
    decoder: &impl image::ImageDecoder,
    orientation: Orientation,
) -> Result<Option<InPlaceDecodePlan>> {
    let orientation = match orientation {
        Orientation::NoTransforms => SameSizeOrientation::None,
        Orientation::Rotate180 => SameSizeOrientation::Rotate180,
        Orientation::FlipHorizontal => SameSizeOrientation::FlipHorizontal,
        Orientation::FlipVertical => SameSizeOrientation::FlipVertical,
        Orientation::Rotate90
        | Orientation::Rotate270
        | Orientation::Rotate90FlipH
        | Orientation::Rotate270FlipH => return Ok(None),
    };

    let (format, src_bpp) = match decoder.color_type() {
        image::ColorType::Rgb8 => (InPlacePixelFormat::Rgb8, 3usize),
        image::ColorType::La8 => (InPlacePixelFormat::La8, 2usize),
        image::ColorType::L8 => (InPlacePixelFormat::L8, 1usize),
        image::ColorType::L16 => (InPlacePixelFormat::L16, 2usize),
        image::ColorType::La16 => (InPlacePixelFormat::La16, 4usize),
        image::ColorType::Rgba8
        | image::ColorType::Rgb16
        | image::ColorType::Rgba16
        | image::ColorType::Rgb32F
        | image::ColorType::Rgba32F => return Ok(None),
        _ => return Ok(None),
    };

    let (width, height) = decoder.dimensions();
    let count = u64::from(width) * u64::from(height);
    let src_len = count.saturating_mul(src_bpp as u64);
    if decoder.total_bytes() != src_len {
        return Ok(None);
    }
    anyhow::ensure!(
        count <= (isize::MAX / 4) as u64,
        "image too large for a BGRA buffer"
    );
    Ok(Some(InPlaceDecodePlan {
        format,
        orientation,
        width,
        height,
        count: count as usize,
        src_len: src_len as usize,
    }))
}

fn sample_u8(bytes: [u8; 2]) -> u8 {
    sample_u16_to_u8(u16::from_ne_bytes(bytes))
}

fn sample_u16_to_u8(sample: u16) -> u8 {
    // Округление совпадает с преобразованием каналов в image.
    ((u32::from(sample) + 128) / 257) as u8
}

fn expand_and_orient_in_place(pixels: &mut [[u8; 4]], plan: InPlaceDecodePlan) {
    let count = pixels.len();
    // Expand backwards so each four-byte write leaves the unread prefix intact.
    match plan.format {
        InPlacePixelFormat::Rgb8 => {
            for index in (0..count).rev() {
                let [r, g, b] = pixels.as_flattened()[..plan.src_len].as_chunks::<3>().0[index];
                pixels[index] = [b, g, r, 255];
            }
        }
        InPlacePixelFormat::La8 => {
            for index in (0..count).rev() {
                let [l, a] = pixels.as_flattened()[..plan.src_len].as_chunks::<2>().0[index];
                pixels[index] = [l, l, l, a];
            }
        }
        InPlacePixelFormat::L8 => {
            for index in (0..count).rev() {
                let l = pixels.as_flattened()[index];
                pixels[index] = [l, l, l, 255];
            }
        }
        InPlacePixelFormat::L16 => {
            for index in (0..count).rev() {
                let l = sample_u8(pixels.as_flattened()[..plan.src_len].as_chunks::<2>().0[index]);
                pixels[index] = [l, l, l, 255];
            }
        }
        InPlacePixelFormat::La16 => {
            for pixel in pixels.iter_mut() {
                let [l0, l1, a0, a1] = *pixel;
                let l = sample_u8([l0, l1]);
                *pixel = [l, l, l, sample_u8([a0, a1])];
            }
        }
    }

    if plan.width > 0 && plan.height > 0 {
        apply_same_size_orientation(
            pixels,
            plan.width as usize,
            plan.height as usize,
            plan.orientation,
        );
    }
}

fn apply_same_size_orientation(
    pixels: &mut [[u8; 4]],
    width: usize,
    height: usize,
    orientation: SameSizeOrientation,
) {
    match orientation {
        SameSizeOrientation::None => {}
        SameSizeOrientation::Rotate180 => pixels.reverse(),
        SameSizeOrientation::FlipHorizontal => {
            for row in pixels.chunks_exact_mut(width) {
                row.reverse();
            }
        }
        SameSizeOrientation::FlipVertical => {
            let half = height / 2;
            let (top, bottom) = pixels.split_at_mut((height - half) * width);
            for y in 0..half {
                top[y * width..(y + 1) * width]
                    .swap_with_slice(&mut bottom[(half - 1 - y) * width..(half - y) * width]);
            }
        }
    }
}

fn rotated_rgb_frame(rgb: &image::RgbImage, orientation: Orientation) -> Result<ImageFrame> {
    use Orientation::*;
    let reverse_x = matches!(orientation, Rotate270 | Rotate270FlipH);
    let reverse_y = matches!(orientation, Rotate90 | Rotate270FlipH);
    let (width, height) = (rgb.width() as usize, rgb.height() as usize);
    let mut pixels = vec![[0; 4]; width * height];
    // Transpose a strip at a time to keep writes to nearby output rows in cache.
    const STRIP: usize = 32;
    for start in (0..width).step_by(STRIP) {
        let end = (start + STRIP).min(width);
        for (y, row) in rgb.as_chunks::<3>().0.chunks_exact(width).enumerate() {
            let column = if reverse_y { height - 1 - y } else { y };
            for (x, &[r, g, b]) in (start..end).zip(&row[start..end]) {
                let row = if reverse_x { width - 1 - x } else { x };
                pixels[row * height + column] = [b, g, r, 255];
            }
        }
    }
    ImageFrame::from_bgra(
        rgb.height(),
        rgb.width(),
        pixels.into_flattened(),
        Duration::ZERO,
    )
}

fn rotated_wide_frame<const CHANNELS: usize>(
    dimensions: (u32, u32),
    source: &[[u16; CHANNELS]],
    orientation: Orientation,
) -> Result<ImageFrame> {
    let reverse_x = matches!(
        orientation,
        Orientation::Rotate270 | Orientation::Rotate270FlipH
    );
    let reverse_y = matches!(
        orientation,
        Orientation::Rotate90 | Orientation::Rotate270FlipH
    );
    let (width, height) = (dimensions.0 as usize, dimensions.1 as usize);
    let mut pixels = vec![[0; 4]; width * height];
    // В каждом блоке записываем непрерывный отрезок строки BGRA.
    const BLOCK: usize = 32;
    for x_start in (0..width).step_by(BLOCK) {
        let x_end = (x_start + BLOCK).min(width);
        for y_start in (0..height).step_by(BLOCK) {
            let y_end = (y_start + BLOCK).min(height);
            let column = if reverse_y { height - y_end } else { y_start };
            for x in x_start..x_end {
                let row = if reverse_x { width - 1 - x } else { x };
                let start = row * height + column;
                let output = &mut pixels[start..start + (y_end - y_start)];
                for (offset, out) in output.iter_mut().enumerate() {
                    let y = if reverse_y {
                        y_end - 1 - offset
                    } else {
                        y_start + offset
                    };
                    let pixel = source[y * width + x];
                    let alpha = if CHANNELS == 4 {
                        sample_u16_to_u8(pixel[3])
                    } else {
                        255
                    };
                    *out = [
                        sample_u16_to_u8(pixel[2]),
                        sample_u16_to_u8(pixel[1]),
                        sample_u16_to_u8(pixel[0]),
                        alpha,
                    ];
                }
            }
        }
    }
    ImageFrame::from_bgra(
        dimensions.1,
        dimensions.0,
        pixels.into_flattened(),
        Duration::ZERO,
    )
}

/// The GIF decoder can get stuck and return the same error forever.
const MAX_CONSECUTIVE_FRAME_ERRORS: usize = 64;

fn decode_animated_frames<'a>(
    decoder: impl image::AnimationDecoder<'a> + image::ImageDecoder,
    format_name: &str,
    max_frame_bytes: u64,
    repeat_count: Option<u32>,
) -> Result<RenderImage> {
    check_decoded_size(&decoder, max_frame_bytes)?;
    let mut frames = SmallVec::new();
    let mut consecutive_errors = 0;

    for frame in decoder.into_frames() {
        match frame {
            Ok(frame) => {
                consecutive_errors = 0;
                let mut delay = Duration::from(frame.delay());
                // Encoders write 0 or 10 ms for "unspecified"; browsers show those for 100 ms.
                if delay <= Duration::from_millis(10) {
                    delay = Duration::from_millis(100);
                }
                frames.push(ImageFrame::from_rgba(frame.into_buffer(), delay)?);
            }
            // Fail the whole image instead of showing an animation with frames missing.
            Err(image::ImageError::Limits(error)) => {
                anyhow::bail!("{format_name} frame exceeds the limit: {error}");
            }
            Err(err) => {
                log::debug!("Skipping {format_name} frame due to decode error: {err}");
                consecutive_errors += 1;
                if consecutive_errors == MAX_CONSECUTIVE_FRAME_ERRORS {
                    break;
                }
            }
        }
    }

    if frames.is_empty() {
        anyhow::bail!("{format_name} could not be decoded: all frames failed");
    }

    Ok(RenderImage::from_frame_data(frames, repeat_count))
}

fn decode_gif_image(bytes: &[u8], max_frame_bytes: u64) -> Result<RenderImage> {
    use image::ImageDecoder as _;

    let mut decoder = GifDecoder::new(Cursor::new(bytes))?;
    // A GIF frame can be larger than the canvas, and the decoder has no limits by default.
    // It holds the frame and up to two canvases at once.
    let (width, height) = decoder.dimensions();
    let canvas_bytes = rgba_bytes(width, height);
    let decoder_budget = canvas_bytes
        .saturating_mul(2)
        .saturating_add(max_frame_bytes);
    let mut limits = image::Limits::no_limits();
    limits.max_alloc = Some(decoder_budget);
    decoder.set_limits(limits)?;
    let repeats = match decoder.loop_count() {
        LoopCount::Infinite => None,
        LoopCount::Finite(count) => Some(count.get()),
    };
    decode_animated_frames(decoder, "GIF", max_frame_bytes, repeats)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rgb8_png_expands_in_the_decoders_output_buffer() -> Result<()> {
        use std::cell::Cell;

        struct TrackedPng<'a> {
            png: image::codecs::png::PngDecoder<Cursor<Vec<u8>>>,
            output: &'a Cell<*const u8>,
        }

        impl image::ImageDecoder for TrackedPng<'_> {
            fn dimensions(&self) -> (u32, u32) {
                self.png.dimensions()
            }

            fn color_type(&self) -> image::ColorType {
                self.png.color_type()
            }

            fn read_image(self, buf: &mut [u8]) -> image::ImageResult<()> {
                self.output.set(buf.as_ptr());
                self.png.read_image(buf)
            }

            fn read_image_boxed(self: Box<Self>, buf: &mut [u8]) -> image::ImageResult<()> {
                (*self).read_image(buf)
            }
        }

        for (width, height) in [(1, 1), (2, 1), (3, 1), (4, 1), (35, 7)] {
            let rgb =
                image::RgbImage::from_fn(width, height, |x, y| image::Rgb([x as u8, y as u8, 123]));
            let mut encoded = Cursor::new(Vec::new());
            rgb.write_to(&mut encoded, image::ImageFormat::Png)?;
            encoded.set_position(0);
            let output = Cell::new(std::ptr::null());
            let decoder = TrackedPng {
                png: image::codecs::png::PngDecoder::new(encoded)?,
                output: &output,
            };
            let image = decode_static_image(decoder, rgba_bytes(width, height))?;
            let pixels = image.as_bytes(0).unwrap();
            assert_eq!(
                pixels,
                DynamicImage::ImageRgb8(rgb).into_rgba8().into_raw_bgra()
            );
            assert_eq!(pixels.as_ptr(), output.get());
        }
        Ok(())
    }

    #[test]
    fn rotated_rgb_matches_image_orientation() {
        let rgb = image::RgbImage::from_fn(35, 7, |x, y| image::Rgb([x as u8, y as u8, 123]));
        for orientation in [
            Orientation::Rotate90,
            Orientation::Rotate270,
            Orientation::Rotate90FlipH,
            Orientation::Rotate270FlipH,
        ] {
            let mut reference = DynamicImage::ImageRgb8(rgb.clone());
            reference.apply_orientation(orientation);
            let expected = ImageFrame::from_rgba(reference.into_rgba8(), Duration::ZERO).unwrap();
            let frame = rotated_rgb_frame(&rgb, orientation).unwrap();
            assert_eq!(frame.size(), expected.size());
            assert_eq!(frame.as_bytes(), expected.as_bytes());
        }
    }

    #[test]
    fn rotated_rgb16_and_rgba16_png_match_image_orientation() -> Result<()> {
        use image::{ImageEncoder as _, codecs::png::PngEncoder};

        let samples = [0, 128, 129, 256, 32_767, 32_768, 65_406, 65_407, u16::MAX];
        for (width, height) in [(1, 1), (3, 33), (31, 7), (32, 5), (33, 3), (33, 35)] {
            let pixel = |x, y| {
                let index = (x + y * width) as usize;
                [
                    (x * 1_777 + y * 997) as u16,
                    samples[index % samples.len()],
                    samples[(index + 2) % samples.len()],
                    samples[(index + 5) % samples.len()],
                ]
            };
            let rgb =
                DynamicImage::ImageRgb16(image::ImageBuffer::from_fn(width, height, |x, y| {
                    let [r, g, b, _] = pixel(x, y);
                    image::Rgb([r, g, b])
                }));
            let rgba =
                DynamicImage::ImageRgba16(image::ImageBuffer::from_fn(width, height, |x, y| {
                    Rgba(pixel(x, y))
                }));

            for source in [rgb, rgba] {
                let required_bytes = u64::from(width)
                    * u64::from(height)
                    * u64::from(source.color().bytes_per_pixel());
                for orientation in [
                    Orientation::Rotate90,
                    Orientation::Rotate270,
                    Orientation::Rotate90FlipH,
                    Orientation::Rotate270FlipH,
                ] {
                    let mut encoded = Vec::new();
                    let mut encoder = PngEncoder::new(&mut encoded);
                    // Заголовок TIFF и один тег ориентации EXIF (0x0112, SHORT).
                    let mut exif = b"II\x2a\0\x08\0\0\0\x01\0\x12\x01\x03\0\x01\0\0\0".to_vec();
                    exif.extend([orientation.to_exif(), 0, 0, 0, 0, 0, 0, 0]);
                    encoder.set_exif_metadata(exif)?;
                    encoder.write_image(source.as_bytes(), width, height, source.color().into())?;

                    let mut reference = source.clone();
                    reference.apply_orientation(orientation);
                    let expected = ImageFrame::from_rgba(reference.into_rgba8(), Duration::ZERO)?;
                    let mut limits = ImageDecodeLimits {
                        max_image_bytes: required_bytes,
                        ..ImageDecodeLimits::default()
                    };
                    let decoded = DefaultImageDecoder
                        .decode(&encoded, None, limits)?
                        .context("PNG не распознан")?;
                    assert_eq!(decoded.size(0), expected.size());
                    assert_eq!(decoded.as_bytes(0), Some(expected.as_bytes()));
                    assert_eq!(decoded.frame_duration(0), Duration::ZERO);
                    assert!(!decoded.is_premultiplied(0));

                    limits.max_image_bytes -= 1;
                    assert!(DefaultImageDecoder.decode(&encoded, None, limits).is_err());
                }
            }
        }
        Ok(())
    }

    #[test]
    fn dds_decodes_with_and_without_a_declared_format() {
        let mut dds = [0u8; 128 + 8];
        dds[..4].copy_from_slice(b"DDS ");
        dds[4..8].copy_from_slice(&124_u32.to_le_bytes());
        dds[8..12].copy_from_slice(&0x81007_u32.to_le_bytes());
        dds[12..16].copy_from_slice(&4_u32.to_le_bytes());
        dds[16..20].copy_from_slice(&4_u32.to_le_bytes());
        dds[20..24].copy_from_slice(&8_u32.to_le_bytes());
        dds[76..80].copy_from_slice(&32_u32.to_le_bytes());
        dds[80..84].copy_from_slice(&4_u32.to_le_bytes());
        dds[84..88].copy_from_slice(b"DXT1");
        dds[108..112].copy_from_slice(&0x1000_u32.to_le_bytes());
        dds[128..130].copy_from_slice(&0xf800_u16.to_le_bytes());

        let format = ImageFormat::from_mime_type("image/vnd-ms.dds").unwrap();
        for declared in [None, Some(&format)] {
            let image = DefaultImageDecoder
                .decode(&dds, declared, ImageDecodeLimits::default())
                .unwrap()
                .unwrap();
            assert_eq!(image.as_bytes(0).unwrap(), [0, 0, 255, 255].repeat(16));
        }
        assert!(DefaultImageDecoder.formats().contains(&format));
        assert!(DefaultImageDecoder.extensions().contains(&"dds"));
    }

    #[test]
    fn avif_support_matches_the_linked_decoder() {
        let bytes = include_bytes!("red.avif");
        let format = ImageFormat::from_mime_type("image/avif").unwrap();
        let available =
            image::load_from_memory_with_format(bytes, image::ImageFormat::Avif).is_ok();
        assert_eq!(DefaultImageDecoder.formats().contains(&format), available);
        assert_eq!(
            DefaultImageDecoder.extensions().contains(&"avif"),
            available
        );
        for declared in [None, Some(&format)] {
            let image = DefaultImageDecoder
                .decode(bytes, declared, ImageDecodeLimits::default())
                .unwrap();
            assert_eq!(image.is_some(), available);
        }
    }

    #[test]
    fn declared_formats_include_codecs_beyond_the_builtin_constants() {
        let decoder = DefaultImageDecoder;
        let qoi = ImageFormat::from_mime_type("image/x-qoi").unwrap();
        assert_eq!(decoder.formats().first(), Some(&ImageFormat::PNG));
        assert!(decoder.formats().contains(&qoi));
        assert!(!decoder.formats().contains(&ImageFormat::SVG));
        let mut bytes = Cursor::new(Vec::new());
        RgbaImage::from_pixel(1, 1, Rgba([1, 2, 3, 255]))
            .write_to(&mut bytes, image::ImageFormat::Qoi)
            .unwrap();
        let decoded = decoder
            .decode(bytes.get_ref(), Some(&qoi), ImageDecodeLimits::default())
            .unwrap()
            .unwrap();
        assert_eq!(decoded.as_bytes(0).unwrap(), [3, 2, 1, 255]);
        let unknown = ImageFormat::from_mime_type("image/x-unknown").unwrap();
        assert!(
            decoder
                .decode(
                    bytes.get_ref(),
                    Some(&unknown),
                    ImageDecodeLimits::default()
                )
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn resource_extensions_exclude_undetectable_formats() {
        let extensions = DefaultImageDecoder.extensions();
        assert!(extensions.contains(&"png"));
        assert!(!extensions.contains(&"tga"));
    }

    #[test]
    fn image_errors_preserve_the_cause_in_other() {
        let error = image::load_from_memory(b"not an image").unwrap_err();
        let ImageCacheError::Other(error) = ImageCacheError::from(error) else {
            panic!("expected a decoder-independent cache error");
        };
        assert!(error.is::<image::ImageError>());
    }

    #[test]
    fn legacy_frames_are_already_bgra() {
        let buffer = RgbaImage::from_pixel(1, 1, Rgba([1, 2, 3, 255]));
        let image = RenderImage::new([Frame::new(buffer)]);
        assert_eq!(image.as_bytes(0).unwrap(), [1, 2, 3, 255]);
    }

    #[test]
    fn decoded_frames_swap_red_and_blue_in_place() {
        let buffer = RgbaImage::from_raw(1, 1, vec![1, 2, 3, 255, 4, 5, 6, 255]).unwrap();
        let pixels = buffer.as_ptr();
        let frame = ImageFrame::from_rgba(buffer, Duration::ZERO).unwrap();
        assert_eq!(frame.as_bytes().as_ptr(), pixels);
        assert_eq!(frame.as_bytes(), [3, 2, 1, 255]);
    }

    #[test]
    fn in_place_static_decode_matches_orientation_and_reuses_buffer() -> Result<()> {
        use std::cell::Cell;

        struct OrientedTrackedPng<'a> {
            png: image::codecs::png::PngDecoder<Cursor<Vec<u8>>>,
            orientation: Orientation,
            output: &'a Cell<*const u8>,
        }

        impl image::ImageDecoder for OrientedTrackedPng<'_> {
            fn dimensions(&self) -> (u32, u32) {
                self.png.dimensions()
            }

            fn color_type(&self) -> image::ColorType {
                self.png.color_type()
            }

            fn orientation(&mut self) -> image::ImageResult<Orientation> {
                Ok(self.orientation)
            }

            fn read_image(self, buf: &mut [u8]) -> image::ImageResult<()> {
                self.output.set(buf.as_ptr());
                self.png.read_image(buf)
            }

            fn read_image_boxed(self: Box<Self>, buf: &mut [u8]) -> image::ImageResult<()> {
                (*self).read_image(buf)
            }
        }

        let check_case = |dynamic: DynamicImage, orientation: Orientation| -> Result<()> {
            let mut encoded = Cursor::new(Vec::new());
            dynamic.write_to(&mut encoded, image::ImageFormat::Png)?;
            encoded.set_position(0);
            let (width, height) = (dynamic.width(), dynamic.height());
            let output = Cell::new(std::ptr::null());
            let decoder = OrientedTrackedPng {
                png: image::codecs::png::PngDecoder::new(encoded)?,
                orientation,
                output: &output,
            };
            let image = decode_static_image(decoder, rgba_bytes(width, height))?;
            let pixels = image.as_bytes(0).unwrap();

            let mut reference = dynamic;
            reference.apply_orientation(orientation);
            assert_eq!(pixels, reference.into_rgba8().into_raw_bgra());
            assert_eq!(pixels.as_ptr(), output.get());
            Ok(())
        };

        for (width, height) in [(1, 1), (4, 3), (5, 4), (35, 7)] {
            let rgb = DynamicImage::ImageRgb8(image::RgbImage::from_fn(width, height, |x, y| {
                image::Rgb([x as u8, y as u8, (x + y * 3) as u8])
            }));
            let luma =
                DynamicImage::ImageLuma8(image::GrayImage::from_fn(width, height, |x, y| {
                    image::Luma([(x * 7 + y * 13) as u8])
                }));
            let luma_alpha =
                DynamicImage::ImageLumaA8(image::GrayAlphaImage::from_fn(width, height, |x, y| {
                    image::LumaA([(x * 5 + y * 11) as u8, (255 - (x + y)) as u8])
                }));
            let samples = [
                0u16,
                128,
                129,
                256,
                32_767,
                32_768,
                65_406,
                65_407,
                u16::MAX,
            ];
            let sample = |x, y| samples[((y * width + x) as usize) % samples.len()];
            let gray16 =
                DynamicImage::ImageLuma16(image::ImageBuffer::from_fn(width, height, |x, y| {
                    image::Luma([sample(x, y)])
                }));
            let gray_alpha16 =
                DynamicImage::ImageLumaA16(image::ImageBuffer::from_fn(width, height, |x, y| {
                    image::LumaA([sample(x, y), sample(x + 3, y)])
                }));
            for orientation in [
                Orientation::NoTransforms,
                Orientation::Rotate180,
                Orientation::FlipHorizontal,
                Orientation::FlipVertical,
            ] {
                check_case(rgb.clone(), orientation)?;
                check_case(luma.clone(), orientation)?;
                check_case(luma_alpha.clone(), orientation)?;
                check_case(gray16.clone(), orientation)?;
                check_case(gray_alpha16.clone(), orientation)?;
            }
        }
        Ok(())
    }
}
