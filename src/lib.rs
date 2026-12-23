//! Decode, preview, and cache images for the PhotoLite Windows shell.
//!
//! Decoded sources are reduced to a bounded preview raster before they cross the
//! worker/UI boundary. The preview is emitted first (up to 512 px), followed by
//! one top-down BGRA display buffer capped at 2048 px on its longest side.

use image::{
    DynamicImage, ImageDecoder, ImageReader, Limits,
    metadata::Orientation,
};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    fs,
    io::BufReader,
    path::{Path, PathBuf},
    sync::Arc,
};

pub const PREVIEW_SIDE: u32 = 512;
pub const MAX_RASTER_SIDE: u32 = 2048;
pub const DEFAULT_CACHE_BYTES: usize = 32 * 1024 * 1024;
pub const DEFAULT_CACHE_ENTRIES: usize = 4;
/// Neutral canvas color used when compositing alpha-bearing images for GDI.
pub const CANVAS_BACKGROUND_RGB: [u8; 3] = [22, 24, 29];

const MAX_INPUT_BYTES: u64 = 256 * 1024 * 1024;
const MAX_DECODE_ALLOCATION: u64 = 256 * 1024 * 1024;
const MAX_SOURCE_DIMENSION: u32 = 32_768;
// JPEG's native IDCT scales are 1/8, 1/4, 1/2, or full size. An 87.5%-of-cap
// request lets near-screen-sized native outputs avoid an unnecessary full decode.
const JPEG_SCALE_TARGET_SIDE: u16 = (MAX_RASTER_SIDE * 7 / 8) as u16;
const MAX_SOURCE_PIXELS: u64 = 100_000_000;

/// Screen-sized image data in top-down BGRA format for one GDI blit.
/// `width`/`height` describe the reduced raster; `source_width`/`source_height`
/// preserve the oriented original dimensions.
#[derive(Debug)]
pub struct Frame {
    pub width: u32,
    pub height: u32,
    pub source_width: u32,
    pub source_height: u32,
    pub pixels: Vec<u8>,
}

impl Frame {
    /// Number of owned pixel bytes in the frame.
    pub fn byte_len(&self) -> usize {
        self.pixels.len()
    }

    fn from_dynamic(image: DynamicImage, source_width: u32, source_height: u32) -> Self {
        let (width, height) = (image.width(), image.height());
        let rgba = image.into_rgba8().into_raw();
        Self::from_rgba(width, height, source_width, source_height, rgba)
    }

    fn from_rgba(
        width: u32,
        height: u32,
        source_width: u32,
        source_height: u32,
        mut pixels: Vec<u8>,
    ) -> Self {
        // Reuse the final pixel allocation: composite alpha over the canvas and
        // convert RGBA to GDI's B, G, R, unused-byte order in place.
        for pixel in pixels.chunks_exact_mut(4) {
            let [red, green, blue, alpha] = [pixel[0], pixel[1], pixel[2], pixel[3]];
            let alpha = u32::from(alpha);
            let blend = |foreground: u8, background: u8| {
                ((u32::from(foreground) * alpha
                    + u32::from(background) * (255 - alpha)
                    + 127)
                    / 255) as u8
            };
            pixel[0] = blend(blue, CANVAS_BACKGROUND_RGB[2]);
            pixel[1] = blend(green, CANVAS_BACKGROUND_RGB[1]);
            pixel[2] = blend(red, CANVAS_BACKGROUND_RGB[0]);
            pixel[3] = 255;
        }

        Self {
            width,
            height,
            source_width,
            source_height,
            pixels,
        }
    }
}

/// Decode one file and return its bounded screen-sized display frame.
pub fn decode_path(path: &Path) -> Result<Frame, String> {
    decode_path_with_preview(path, |_| {})
}

/// Decode one image. The callback receives a quick, small preview before the
/// final display raster, capped at 2048 px on its longest edge, is handed back
/// to the caller.
pub fn decode_path_with_preview<F>(path: &Path, mut on_preview: F) -> Result<Frame, String>
where
    F: FnMut(Frame),
{
    check_input_file(path)?;
    let (raster, source_width, source_height) = decode_bounded_raster(path)?;

    let preview = if needs_downscale(&raster, PREVIEW_SIDE) {
        raster.thumbnail(PREVIEW_SIDE, PREVIEW_SIDE)
    } else {
        raster.clone()
    };
    on_preview(Frame::from_dynamic(preview, source_width, source_height));

    Ok(Frame::from_dynamic(raster, source_width, source_height))
}

fn check_input_file(path: &Path) -> Result<(), String> {
    let metadata = fs::metadata(path).map_err(|error| format!("{}: {error}", path.display()))?;
    if !metadata.is_file() {
        return Err("The selected path is not a file".to_owned());
    }
    if metadata.len() > MAX_INPUT_BYTES {
        return Err(format!(
            "File is larger than the {} MiB safety limit",
            MAX_INPUT_BYTES / (1024 * 1024)
        ));
    }
    Ok(())
}

fn decode_bounded_raster(path: &Path) -> Result<(DynamicImage, u32, u32), String> {
    #[cfg(feature = "heic")]
    if is_extension(path, &["heic", "heif"]) {
        return decode_heic(path);
    }

    #[cfg(feature = "raw")]
    if is_extension(
        path,
        &[
            "3fr", "arw", "cr2", "cr3", "dcr", "dng", "erf", "fff", "iiq", "kdc",
            "mef", "mos", "mrw", "nef", "nrw", "orf", "pef", "raf", "raw", "rw2",
            "srw", "x3f",
        ],
    ) {
        return decode_raw(path);
    }

    let mut reader = ImageReader::open(path)
        .map_err(|error| format!("{}: {error}", path.display()))?
        .with_guessed_format()
        .map_err(|error| format!("{}: {error}", path.display()))?;
    if reader.format() == Some(image::ImageFormat::Jpeg) {
        if let Some(decoded) = decode_scaled_jpeg(path) {
            return Ok(decoded);
        }
    }

    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_SOURCE_DIMENSION);
    limits.max_image_height = Some(MAX_SOURCE_DIMENSION);
    limits.max_alloc = Some(MAX_DECODE_ALLOCATION);
    reader.limits(limits);

    let mut decoder = reader
        .into_decoder()
        .map_err(|error| format!("{}: {error}", path.display()))?;
    let (width, height) = decoder.dimensions();
    check_dimensions(width, height)?;
    let decoded_bytes = decoder.total_bytes();
    if decoded_bytes > MAX_DECODE_ALLOCATION {
        return Err(format!(
            "Decoded pixel buffer needs {} MiB; the limit is {} MiB",
            decoded_bytes / (1024 * 1024),
            MAX_DECODE_ALLOCATION / (1024 * 1024)
        ));
    }
    // A malformed EXIF block should not make otherwise-decodable pixels unusable.
    let orientation = decoder
        .orientation()
        .unwrap_or(Orientation::NoTransforms);
    let (source_width, source_height) = oriented_dimensions(width, height, orientation);

    let source = DynamicImage::from_decoder(decoder)
        .map_err(|error| format!("{}: {error}", path.display()))?;
    // Reduce first, then orient: quarter turns only copy the bounded raster,
    // never the full 4K/8K decoder output.
    let mut raster = if needs_downscale(&source, MAX_RASTER_SIDE) {
        source.thumbnail(MAX_RASTER_SIDE, MAX_RASTER_SIDE)
    } else {
        source
    };
    raster.apply_orientation(orientation);
    Ok((raster, source_width, source_height))
}

/// Decode common sequential JPEGs with a reduced-resolution IDCT so large
/// camera photos never need to be materialized at full size. Unsupported JPEG
/// variants fall back to the existing bounded `image` decoder path.
fn decode_scaled_jpeg(path: &Path) -> Option<(DynamicImage, u32, u32)> {
    use image::{ImageBuffer, Luma, Rgb};
    use jpeg_decoder::{CodingProcess, Decoder as JpegDecoder, PixelFormat};

    let file = fs::File::open(path).ok()?;
    let mut decoder = JpegDecoder::new(BufReader::new(file));
    decoder.set_max_decoding_buffer_size(MAX_DECODE_ALLOCATION as usize);
    decoder.read_info().ok()?;

    let source_info = decoder.info()?;
    // Progressive decoding retains full-resolution coefficient planes. Keep
    // those images on the existing limits-checked decoder path instead.
    if source_info.coding_process != CodingProcess::DctSequential
        || !matches!(source_info.pixel_format, PixelFormat::RGB24 | PixelFormat::L8)
    {
        return None;
    }

    let source_width = u32::from(source_info.width);
    let source_height = u32::from(source_info.height);
    check_dimensions(source_width, source_height).ok()?;
    if source_width.max(source_height) <= MAX_RASTER_SIDE {
        return None;
    }

    let (decode_width, decode_height) = decoder
        .scale(JPEG_SCALE_TARGET_SIDE, JPEG_SCALE_TARGET_SIDE)
        .ok()?;
    let pixels = decoder.decode().ok()?;
    let (decode_width, decode_height) = (u32::from(decode_width), u32::from(decode_height));

    let mut raster = match source_info.pixel_format {
        PixelFormat::RGB24 => DynamicImage::ImageRgb8(ImageBuffer::<Rgb<u8>, _>::from_raw(
            decode_width,
            decode_height,
            pixels,
        )?),
        PixelFormat::L8 => DynamicImage::ImageLuma8(ImageBuffer::<Luma<u8>, _>::from_raw(
            decode_width,
            decode_height,
            pixels,
        )?),
        PixelFormat::L16 | PixelFormat::CMYK32 => return None,
    };

    let orientation = decoder
        .exif_data()
        .and_then(Orientation::from_exif_chunk)
        .unwrap_or(Orientation::NoTransforms);
    let (source_width, source_height) =
        oriented_dimensions(source_width, source_height, orientation);

    // Reduced IDCT output can be slightly larger than the raster cap. Finish
    // the resize here, before any preview or display frame is constructed.
    if needs_downscale(&raster, MAX_RASTER_SIDE) {
        raster = raster.thumbnail(MAX_RASTER_SIDE, MAX_RASTER_SIDE);
    }
    raster.apply_orientation(orientation);
    Some((raster, source_width, source_height))
}

fn check_dimensions(width: u32, height: u32) -> Result<(), String> {
    if width == 0 || height == 0 {
        return Err("The image has empty dimensions".to_owned());
    }
    if width > MAX_SOURCE_DIMENSION || height > MAX_SOURCE_DIMENSION {
        return Err(format!(
            "Image dimensions exceed the {} px safety limit",
            MAX_SOURCE_DIMENSION
        ));
    }
    let pixels = u64::from(width) * u64::from(height);
    if pixels > MAX_SOURCE_PIXELS {
        return Err("Image is larger than the 100-megapixel safety limit".to_owned());
    }
    Ok(())
}

fn oriented_dimensions(width: u32, height: u32, orientation: Orientation) -> (u32, u32) {
    match orientation {
        Orientation::Rotate90
        | Orientation::Rotate270
        | Orientation::Rotate90FlipH
        | Orientation::Rotate270FlipH => (height, width),
        _ => (width, height),
    }
}

fn is_extension(path: &Path, extensions: &[&str]) -> bool {
    path.extension()
        .and_then(|value| value.to_str())
        .map(|extension| extensions.iter().any(|item| extension.eq_ignore_ascii_case(item)))
        .unwrap_or(false)
}

fn needs_downscale(image: &DynamicImage, max_side: u32) -> bool {
    image.width().max(image.height()) > max_side
}

#[cfg(feature = "heic")]
fn decode_heic(path: &Path) -> Result<(DynamicImage, u32, u32), String> {
    use image::{ImageBuffer, Rgba};

    let bytes = fs::read(path).map_err(|error| format!("{}: {error}", path.display()))?;
    let metadata = heif_oxide::read_metadata(&bytes).map_err(|error| error.to_string())?;
    check_dimensions(metadata.width, metadata.height)?;
    let mut limits = heif_oxide::Limits::default();
    limits.max_pixels = MAX_SOURCE_PIXELS as usize;
    limits.max_grid_tiles = 512;
    limits.max_item_payload_bytes = MAX_INPUT_BYTES as usize;
    limits.max_picture_memory_bytes = MAX_DECODE_ALLOCATION as usize;

    // Use an embedded HEIF thumbnail when available; only fall back to the full
    // HEVC decode when the file does not contain one.
    let decoded = match heif_oxide::decode_thumbnail_with(&bytes, MAX_RASTER_SIDE, &limits)
        .map_err(|error| error.to_string())?
    {
        Some(thumbnail) => thumbnail,
        None => heif_oxide::decode_bytes_with(&bytes, &limits).map_err(|error| error.to_string())?,
    };
    let width = decoded.width;
    let height = decoded.height;
    let rgba = decoded.to_rgba8();
    let buffer = ImageBuffer::<Rgba<u8>, _>::from_raw(width, height, rgba)
        .ok_or_else(|| "HEIF decoder returned an invalid pixel buffer".to_owned())?;
    let image = DynamicImage::ImageRgba8(buffer);
    let raster = if needs_downscale(&image, MAX_RASTER_SIDE) {
        image.thumbnail(MAX_RASTER_SIDE, MAX_RASTER_SIDE)
    } else {
        image
    };
    Ok((raster, metadata.width, metadata.height))
}

#[cfg(feature = "raw")]
fn decode_raw(path: &Path) -> Result<(DynamicImage, u32, u32), String> {
    use image::{ImageBuffer, Rgba};
    use rawloader::{RawImage, RawImageData};

    let raw = rawloader::decode_file(path).map_err(|error| error.to_string())?;
    let width = u32::try_from(raw.width).map_err(|_| "RAW width is not supported".to_owned())?;
    let height = u32::try_from(raw.height).map_err(|_| "RAW height is not supported".to_owned())?;
    check_dimensions(width, height)?;

    let orientation = match raw.orientation {
        rawloader::Orientation::Normal => Orientation::NoTransforms,
        rawloader::Orientation::HorizontalFlip => Orientation::FlipHorizontal,
        rawloader::Orientation::Rotate180 => Orientation::Rotate180,
        rawloader::Orientation::VerticalFlip => Orientation::FlipVertical,
        rawloader::Orientation::Transpose => Orientation::Rotate90FlipH,
        rawloader::Orientation::Rotate90 => Orientation::Rotate90,
        rawloader::Orientation::Transverse => Orientation::Rotate270FlipH,
        rawloader::Orientation::Rotate270 => Orientation::Rotate270,
        rawloader::Orientation::Unknown => Orientation::NoTransforms,
    };
    let (source_width, source_height) = oriented_dimensions(width, height, orientation);
    let (out_width, out_height) = bounded_size(width, height, MAX_RASTER_SIDE);
    let RawImage {
        cpp,
        cfa,
        blacklevels,
        whitelevels,
        data,
        ..
    } = raw;

    let sample = |index: usize, channel: usize| -> u8 {
        let black = f32::from(blacklevels[channel.min(3)]);
        let white = f32::from(whitelevels[channel.min(3)]).max(black + 1.0);
        let linear = match &data {
            RawImageData::Integer(values) => {
                let value = values.get(index).copied().unwrap_or(0) as f32;
                ((value - black) / (white - black)).clamp(0.0, 1.0)
            }
            RawImageData::Float(values) => values
                .get(index)
                .copied()
                .unwrap_or(0.0)
                .clamp(0.0, 1.0),
        };
        (linear.powf(1.0 / 2.2) * 255.0 + 0.5) as u8
    };

    let mut rgba = Vec::with_capacity(out_width as usize * out_height as usize * 4);
    for out_y in 0..out_height {
        let source_y = ((u64::from(out_y) * u64::from(height)) / u64::from(out_height))
            .min(u64::from(height - 1)) as usize;
        for out_x in 0..out_width {
            let source_x = ((u64::from(out_x) * u64::from(width)) / u64::from(out_width))
                .min(u64::from(width - 1)) as usize;
            let pixel = source_y * width as usize + source_x;
            let rgb = if cpp >= 3 {
                [sample(pixel * cpp + 0, 0), sample(pixel * cpp + 1, 1), sample(pixel * cpp + 2, 2)]
            } else {
                let mut sums = [0.0f32; 3];
                let mut counts = [0u32; 3];
                for dy in -2i32..=2 {
                    for dx in -2i32..=2 {
                        let sx = source_x as i64 + i64::from(dx);
                        let sy = source_y as i64 + i64::from(dy);
                        if sx < 0 || sy < 0 || sx >= i64::from(width) || sy >= i64::from(height) {
                            continue;
                        }
                        let sx = sx as usize;
                        let sy = sy as usize;
                        let channel = match cfa.color_at(sy, sx) {
                            0 => 0,
                            2 => 2,
                            _ => 1,
                        };
                        let value = sample(sy * width as usize + sx, channel);
                        sums[channel] += f32::from(value);
                        counts[channel] += 1;
                    }
                }
                [
                    average_channel(sums[0], counts[0]),
                    average_channel(sums[1], counts[1]),
                    average_channel(sums[2], counts[2]),
                ]
            };
            rgba.extend_from_slice(&[rgb[0], rgb[1], rgb[2], 255]);
        }
    }

    let buffer = ImageBuffer::<Rgba<u8>, _>::from_raw(out_width, out_height, rgba)
        .ok_or_else(|| "RAW decoder returned an invalid pixel buffer".to_owned())?;
    let mut raster = DynamicImage::ImageRgba8(buffer);
    raster.apply_orientation(orientation);
    Ok((raster, source_width, source_height))
}

#[cfg(feature = "raw")]
fn average_channel(sum: f32, count: u32) -> u8 {
    if count == 0 {
        0
    } else {
        (sum / count as f32 + 0.5) as u8
    }
}

#[cfg(feature = "raw")]
fn bounded_size(width: u32, height: u32, maximum: u32) -> (u32, u32) {
    let scale = (maximum as f64 / f64::from(width.max(height))).min(1.0);
    (
        (f64::from(width) * scale).round().max(1.0) as u32,
        (f64::from(height) * scale).round().max(1.0) as u32,
    )
}

/// Decode an `OPENFILENAMEW` multi-select buffer. A single selection is one
/// full path; a multi-selection is a directory followed by file names.
pub fn paths_from_multisz(buffer: &[u16]) -> Vec<PathBuf> {
    let parts: Vec<String> = buffer
        .split(|unit| *unit == 0)
        .take_while(|part| !part.is_empty())
        .map(String::from_utf16_lossy)
        .collect();

    if parts.is_empty() {
        return Vec::new();
    }
    if parts.len() == 1 {
        return vec![PathBuf::from(parts[0].as_str())];
    }

    let directory = PathBuf::from(parts[0].as_str());
    parts
        .iter()
        .skip(1)
        .map(|name| directory.join(name.as_str()))
        .collect()
}

/// Remove empty and duplicate paths without changing selection order.
pub fn normalize_selection(paths: impl IntoIterator<Item = PathBuf>) -> Vec<PathBuf> {
    let mut seen = HashSet::new();
    paths
        .into_iter()
        .filter(|path| !path.as_os_str().is_empty() && seen.insert(path.clone()))
        .collect()
}

/// A path-keyed, byte- and entry-bounded least-recently-used frame cache.
pub struct BoundedLru {
    max_bytes: usize,
    max_entries: usize,
    used_bytes: usize,
    entries: HashMap<PathBuf, Arc<Frame>>,
    most_recent_first: VecDeque<PathBuf>,
}

impl BoundedLru {
    pub fn new(max_bytes: usize, max_entries: usize) -> Self {
        Self {
            max_bytes,
            max_entries,
            used_bytes: 0,
            entries: HashMap::new(),
            most_recent_first: VecDeque::new(),
        }
    }

    pub fn get(&mut self, path: &Path) -> Option<Arc<Frame>> {
        let frame = self.entries.get(path)?.clone();
        self.touch(path);
        Some(frame)
    }

    pub fn insert(&mut self, path: PathBuf, frame: Arc<Frame>) {
        if let Some(previous) = self.entries.remove(&path) {
            self.used_bytes = self.used_bytes.saturating_sub(previous.byte_len());
            self.remove_from_order(&path);
        }

        let bytes = frame.byte_len();
        if bytes > self.max_bytes || self.max_entries == 0 {
            return;
        }

        self.used_bytes += bytes;
        self.entries.insert(path.clone(), frame);
        self.most_recent_first.push_front(path);
        self.evict_to_budget();
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn used_bytes(&self) -> usize {
        self.used_bytes
    }

    fn touch(&mut self, path: &Path) {
        self.remove_from_order(path);
        self.most_recent_first.push_front(path.to_path_buf());
    }

    fn remove_from_order(&mut self, path: &Path) {
        self.most_recent_first.retain(|candidate| candidate != path);
    }

    fn evict_to_budget(&mut self) {
        while self.entries.len() > self.max_entries || self.used_bytes > self.max_bytes {
            let Some(oldest) = self.most_recent_first.pop_back() else {
                break;
            };
            if let Some(frame) = self.entries.remove(&oldest) {
                self.used_bytes = self.used_bytes.saturating_sub(frame.byte_len());
            }
        }
    }
}

impl Default for BoundedLru {
    fn default() -> Self {
        Self::new(DEFAULT_CACHE_BYTES, DEFAULT_CACHE_ENTRIES)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{ImageBuffer, Rgba};
    use std::{
        env,
        sync::atomic::{AtomicU64, Ordering},
        time::{SystemTime, UNIX_EPOCH},
    };

    static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

    fn temp_dir(label: &str) -> PathBuf {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = env::temp_dir().join(format!(
            "photolite-{label}-{}-{nonce}-{}",
            std::process::id(),
            NEXT_TEMP.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&path).unwrap();
        path
    }

    fn write_png(path: &Path, color: [u8; 4]) {
        let image = ImageBuffer::<Rgba<u8>, _>::from_pixel(12, 8, Rgba(color));
        image.save_with_format(path, image::ImageFormat::Png).unwrap();
    }

    fn write_jpeg_with_orientation(path: &Path, width: u32, height: u32, orientation: u16) {
        use image::Rgb;

        let image = ImageBuffer::<Rgb<u8>, _>::from_pixel(width, height, Rgb([80, 130, 210]));
        image.save_with_format(path, image::ImageFormat::Jpeg).unwrap();
        let original = fs::read(path).unwrap();
        assert_eq!(&original[..2], &[0xff, 0xd8]);

        let mut exif = b"Exif\0\0II".to_vec();
        exif.extend_from_slice(&42u16.to_le_bytes());
        exif.extend_from_slice(&8u32.to_le_bytes());
        exif.extend_from_slice(&1u16.to_le_bytes());
        exif.extend_from_slice(&0x0112u16.to_le_bytes());
        exif.extend_from_slice(&3u16.to_le_bytes());
        exif.extend_from_slice(&1u32.to_le_bytes());
        exif.extend_from_slice(&u32::from(orientation).to_le_bytes());
        exif.extend_from_slice(&0u32.to_le_bytes());

        let segment_length = (exif.len() + 2) as u16;
        let mut jpeg = Vec::with_capacity(original.len() + exif.len() + 4);
        jpeg.extend_from_slice(&original[..2]);
        jpeg.extend_from_slice(&[0xff, 0xe1]);
        jpeg.extend_from_slice(&segment_length.to_be_bytes());
        jpeg.extend_from_slice(&exif);
        jpeg.extend_from_slice(&original[2..]);
        fs::write(path, jpeg).unwrap();
    }

    fn small_frame(size: usize) -> Arc<Frame> {
        Arc::new(Frame {
            width: 1,
            height: 1,
            source_width: 1,
            source_height: 1,
            pixels: vec![0; size],
        })
    }

    #[test]
    fn rgba_pixels_keep_natural_channels_and_composite_transparency() {
        let frame = Frame::from_rgba(
            3,
            1,
            3,
            1,
            vec![
                24, 120, 220, 255, // opaque blue-toned pixel
                255, 0, 0, 128,    // translucent red over the canvas
                255, 255, 255, 0,  // transparent white becomes the canvas color
            ],
        );
        assert_eq!(
            frame.pixels,
            vec![220, 120, 24, 255, 14, 12, 139, 255, 29, 24, 22, 255]
        );
    }

    #[test]
    fn corrupted_image_returns_an_error_instead_of_panicking() {
        let dir = temp_dir("corrupt");
        let path = dir.join("broken.png");
        fs::write(&path, b"not a PNG image").unwrap();
        assert!(decode_path(&path).is_err());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn jpeg_exif_orientation_is_applied_before_fit_sizing() {
        let dir = temp_dir("orientation");
        let path = dir.join("portrait.jpg");
        write_jpeg_with_orientation(&path, 2, 4, 6);
        let frame = decode_path(&path).unwrap();
        assert_eq!((frame.source_width, frame.source_height), (4, 2));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn large_jpeg_uses_scaled_decode_and_keeps_exif_orientation() {
        let dir = temp_dir("scaled-jpeg");
        let path = dir.join("large-portrait.jpg");
        write_jpeg_with_orientation(&path, 3600, 1800, 6);

        let frame = decode_path(&path).unwrap();
        assert_eq!((frame.source_width, frame.source_height), (1800, 3600));
        // The fast JPEG path decodes at 1/2 resolution before rotating; a full
        // decode followed by a 2048 px thumbnail would instead be 1024 x 2048.
        assert_eq!((frame.width, frame.height), (900, 1800));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn large_source_is_downsampled_into_one_bounded_display_buffer() {
        let dir = temp_dir("large");
        let path = dir.join("4k.png");
        let image = ImageBuffer::<Rgba<u8>, _>::from_pixel(4096, 2048, Rgba([15, 80, 180, 255]));
        image.save_with_format(&path, image::ImageFormat::Png).unwrap();
        drop(image);

        let frame = decode_path(&path).unwrap();
        assert_eq!((frame.width, frame.height), (2048, 1024));
        assert_eq!(frame.pixels.len(), 8 * 1024 * 1024usize);
        assert_eq!(frame.byte_len(), frame.pixels.len());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn unicode_path_opens_and_decodes() {
        let dir = temp_dir("unicode");
        let path = dir.join("测试-ছবি-🖼.png");
        write_png(&path, [24, 120, 220, 255]);
        let mut preview_dimensions = None;
        let frame = decode_path_with_preview(&path, |preview| {
            preview_dimensions = Some((preview.width, preview.height));
        })
        .unwrap();
        assert_eq!(preview_dimensions, Some((12, 8)));
        assert_eq!((frame.source_width, frame.source_height), (12, 8));
        assert_eq!((frame.width, frame.height), (12, 8));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn multi_file_dialog_selection_keeps_unicode_order_and_decodes_all() {
        let dir = temp_dir("多文件");
        let first = dir.join("第一张.png");
        let second = dir.join("দ্বিতীয়.png");
        write_png(&first, [220, 35, 45, 255]);
        write_png(&second, [25, 180, 70, 255]);

        let directory = dir.to_string_lossy().into_owned();
        let mut multisz = Vec::new();
        multisz.extend(directory.encode_utf16());
        multisz.push(0);
        for name in ["第一张.png", "দ্বিতীয়.png"] {
            multisz.extend(name.encode_utf16());
            multisz.push(0);
        }
        multisz.push(0);

        let selected = paths_from_multisz(&multisz);
        assert_eq!(selected, vec![first.clone(), second.clone()]);
        let selected = normalize_selection(selected.into_iter().chain([first.clone()]));
        assert_eq!(selected, vec![first.clone(), second.clone()]);
        assert!(decode_path(&selected[0]).is_ok());
        assert!(decode_path(&selected[1]).is_ok());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn lru_obeys_both_entry_and_byte_budgets() {
        let mut cache = BoundedLru::new(10, 2);
        let a = PathBuf::from("a.png");
        let b = PathBuf::from("b.png");
        let c = PathBuf::from("c.png");
        cache.insert(a.clone(), small_frame(4));
        cache.insert(b.clone(), small_frame(4));
        assert!(cache.get(&a).is_some()); // B is now least recently used.
        cache.insert(c.clone(), small_frame(4));
        assert!(cache.get(&a).is_some());
        assert!(cache.get(&b).is_none());
        assert!(cache.get(&c).is_some());
        cache.insert(PathBuf::from("large.png"), small_frame(11));
        assert!(cache.get(Path::new("large.png")).is_none());
        assert!(cache.len() <= 2);
        assert!(cache.used_bytes() <= 10);
    }
}
