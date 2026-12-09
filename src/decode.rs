use std::error::Error;
use std::io::Cursor;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

use fast_image_resize as fir;
use rayon::prelude::*;
use image::metadata::Orientation;
use image::{AnimationDecoder, DynamicImage, ImageDecoder, ImageReader, RgbImage, RgbaImage};
use memchr::memmem;

use crate::files;
use crate::heif;
use crate::render;
use crate::ultrahdr::{self, GainMap, Hdr};
use crate::story;
use crate::frame::{fit_size, Animation, Frame, Transform};

pub type Result<T> = std::result::Result<T, Box<dyn Error + Send + Sync>>;

/// How a file should be turned into a frame.
#[derive(Clone, Copy, PartialEq)]
pub struct Spec {
    /// Box to shrink the image into, or `None` for full resolution.
    pub target: Option<(u32, u32)>,
    /// Whether an image smaller than the box is scaled up to fill it.
    pub enlarge: bool,
    /// Rotation or mirroring the user asked for, on top of the EXIF one.
    pub transform: Transform,
    /// Color shown through transparent pixels, as `0RGB`.
    pub background: u32,
    /// Whether this is for a thumbnail, which for a video should be a
    /// telling frame rather than the one playback opens on.
    pub thumbnail: bool,
    /// Which rendition of an Ultra HDR picture to show; for any other
    /// picture, and for a thumbnail, it makes no difference.
    pub hdr: Hdr,
}

/// A decoded file, flattened to RGB but not yet turned the right way up.
/// `native` records the file's full pre-rotation dimensions (which may be
/// larger than `image.dimensions()` when JPEG IDCT sub-scaling was used).
pub struct Source {
    pub image: RgbImage,
    /// Full-resolution pre-rotation dimensions of the file.
    pub native: (u32, u32),
    /// How the file says the pixels should be turned to be upright.
    pub orientation: Transform,
    /// The rest of an animated image; `None` for a still one.
    pub animation: Option<SourceAnimation>,
    /// The gain map of an Ultra HDR picture, kept beside the ordinary one
    /// so that either rendition can be made from what is decoded.
    pub gain: Option<GainMap>,
    /// Whether the file was looked at for a gain map at all.
    pub looked: bool,
    /// What the file's first bytes say it is, and whether it is an Ultra
    /// HDR photo: for the badges beside its name, found here rather than
    /// by the thread drawing the window reading the file.
    pub format: Option<&'static str>,
    pub ultra_hdr: bool,
}

impl Source {
    pub fn is_native(&self) -> bool {
        self.image.dimensions() == self.native
    }
}

/// The pictures of an animation after the first, and how long every
/// picture shows, the first included.
pub struct SourceAnimation {
    pub frames: Vec<RgbImage>,
    pub delays: Vec<Duration>,
}

/// Decodes a file. `spec` says what the result is for, which picks the
/// still of a video and the preview of a RAW file.
pub fn read(path: &Path, spec: Spec) -> Result<Source> {
    if files::is_video(path) {
        let format = if spec.thumbnail { None } else { files::sniff_file(path) };
        let Decoded { image, native, orientation, .. } = decode_bmp_fast(&video_still(path, spec.thumbnail)?).map(Decoded::still)?;
        return Ok(Source { image: flatten(image, spec.background), native, orientation: transform_for(orientation), animation: None, gain: None, looked: false, format, ultra_hdr: false });
    }
    if files::needs_ffmpeg(path) {
        let format = if spec.thumbnail { None } else { files::sniff_file(path) };
        let Decoded { image, native, orientation, .. } = decode_bmp_fast(&ffmpeg_image(path)?).map(Decoded::still)?;
        return Ok(Source { image: flatten(image, spec.background), native, orientation: transform_for(orientation), animation: None, gain: None, looked: false, format, ultra_hdr: false });
    }
    // Read the file once: sniffing, Ultra HDR header detection, decoding,
    // and gain-map extraction all reuse the same in-memory buffer.
    let bytes = files::read(path)?;
    let (format, ultra_hdr) = match spec.thumbnail {
        true => (None, false),
        false => (
            if files::is_url(path) { None } else { files::sniff(&bytes) },
            files::is_jpeg(path) && ultrahdr::is_ultra_hdr(&bytes),
        ),
    };
    let Decoded { image, native, orientation, frames, delays } = decode_bytes(path, &bytes, spec.target, spec.transform, spec.thumbnail)?;
    let animation = (!frames.is_empty()).then(|| SourceAnimation {
        frames: frames.into_iter().map(|frame| flatten(DynamicImage::ImageRgba8(frame), spec.background)).collect(),
        delays,
    });
    // An Ultra HDR file's gain map, only once another rendition than the
    // ordinary one is asked for: reading it costs some milliseconds for
    // each such photo, which the ordinary picture has no use for. A
    // thumbnail is always the ordinary rendition.
    let looked = !spec.thumbnail && spec.hdr != Hdr::Sdr && animation.is_none() && files::is_jpeg(path);
    let gain = match looked {
        true => ultrahdr::gain_map(&bytes),
        false => None,
    };
    Ok(Source { image: flatten(image, spec.background), native, orientation: transform_for(orientation), animation, gain, looked, format, ultra_hdr })
}

/// Decodes an uncompressed 24-bit BMP directly (as ffmpeg emits), avoiding
/// `image::codecs::bmp` overhead; falls back to the general decoder for any
/// other BMP variant.
pub(crate) fn decode_bmp_fast(bytes: &[u8]) -> Result<(DynamicImage, Orientation)> {
    if bytes.len() >= 54 && &bytes[0..2] == b"BM" {
        let data_offset = u32::from_le_bytes([bytes[10], bytes[11], bytes[12], bytes[13]]) as usize;
        let dib_size = u32::from_le_bytes([bytes[14], bytes[15], bytes[16], bytes[17]]);
        if dib_size >= 40 {
            let width = i32::from_le_bytes([bytes[18], bytes[19], bytes[20], bytes[21]]);
            let height_signed = i32::from_le_bytes([bytes[22], bytes[23], bytes[24], bytes[25]]);
            let planes = u16::from_le_bytes([bytes[26], bytes[27]]);
            let bpp = u16::from_le_bytes([bytes[28], bytes[29]]);
            let compression = u32::from_le_bytes([bytes[30], bytes[31], bytes[32], bytes[33]]);
            if width > 0 && height_signed != 0 && planes == 1 && bpp == 24 && compression == 0 {
                let w = width as usize;
                let h = height_signed.unsigned_abs() as usize;
                let top_down = height_signed < 0;
                let row_stride = (w * 3 + 3) & !3;
                if let Some(src) = bytes.get(data_offset..data_offset + row_stride.saturating_mul(h)) {
                    let mut rgb = vec![0u8; w * h * 3];
                    let dst_stride = w * 3;
                    for y in 0..h {
                        let sy = if top_down { y } else { h - 1 - y };
                        let srow = &src[sy * row_stride..sy * row_stride + dst_stride];
                        let drow = &mut rgb[y * dst_stride..(y + 1) * dst_stride];
                        for (d, s) in drow.chunks_exact_mut(3).zip(srow.chunks_exact(3)) {
                            d[0] = s[2];
                            d[1] = s[1];
                            d[2] = s[0];
                        }
                    }
                    if let Some(img) = RgbImage::from_raw(w as u32, h as u32, rgb) {
                        return Ok((DynamicImage::ImageRgb8(img), Orientation::NoTransforms));
                    }
                }
            }
        }
    }
    decode(bytes)
}

/// A decoded file: its picture, or for an animation its first picture, the
/// rest, and how long each shows (the first included).
struct Decoded {
    image: DynamicImage,
    native: (u32, u32),
    orientation: Orientation,
    frames: Vec<RgbaImage>,
    delays: Vec<Duration>,
}

impl Decoded {
    fn still((image, orientation): (DynamicImage, Orientation)) -> Decoded {
        let native = (image.width(), image.height());
        Decoded { image, native, orientation, frames: Vec::new(), delays: Vec::new() }
    }
}

/// Memory an animation may take at full resolution before the rest of its
/// frames are left out; it then loops over the frames that fit.
const ANIMATION_BUDGET: usize = 1 << 30;
/// Frames that ask for less than this show for this long, as browsers do.
const MIN_DELAY: Duration = Duration::from_millis(20);
const DEFAULT_DELAY: Duration = Duration::from_millis(100);

/// Decodes whatever kind of file `path` is. `target` picks the preview of
/// a RAW file and `thumbnail` the still of a video.
fn decode_file(path: &Path, target: Option<(u32, u32)>, thumbnail: bool) -> Result<Decoded> {
    if files::is_video(path) {
        return decode_bmp_fast(&video_still(path, thumbnail)?).map(Decoded::still);
    }
    if files::needs_ffmpeg(path) {
        return decode_bmp_fast(&ffmpeg_image(path)?).map(Decoded::still);
    }
    let bytes = files::read(path)?;
    decode_bytes(path, &bytes, target, Transform::default(), thumbnail)
}

/// Decodes image bytes already read from `path`. Reuses PNG/WebP decoders
/// instead of parsing headers twice when checking for animation, and uses
/// JPEG IDCT sub-scaling when shrinking a JPEG significantly.
fn decode_bytes(path: &Path, bytes: &[u8], target: Option<(u32, u32)>, user_transform: Transform, thumbnail: bool) -> Result<Decoded> {
    if files::is_heif(path) {
        // An ffmpeg new enough reads these too, where libheif is missing.
        let image = heif::decode(bytes).map(|image| (image, Orientation::NoTransforms));
        return image.or_else(|error| ffmpeg_image(path).and_then(|bmp| decode_bmp_fast(&bmp)).map_err(|_| error)).map(Decoded::still);
    }
    if files::is_jxl(path) {
        let mut decoder = jxl_oxide::integration::JxlDecoder::new(Cursor::new(bytes))?;
        let orientation = decoder.orientation()?;
        return Ok(Decoded::still((DynamicImage::from_decoder(decoder)?, orientation)));
    }
    if files::is_raw(path) {
        return decode_raw_preview(bytes, target, user_transform, thumbnail);
    }
    // Fast JPEG IDCT sub-scaling when target is significantly smaller than native.
    if let Some(target) = target {
        if bytes.starts_with(b"\xFF\xD8\xFF") {
            if let Some(decoded) = decode_jpeg_scaled(bytes, target, user_transform, thumbnail) {
                return Ok(decoded);
            }
        }
    }
    // TGA has no signature and ICO's is ambiguous, so the content is not
    // always enough to tell the format; the extension settles it.
    let mut reader = ImageReader::new(Cursor::new(bytes)).with_guessed_format()?;
    if reader.format().is_none() {
        reader.set_format(image::ImageFormat::from_path(path)?);
    }
    use image::ImageFormat::{Gif, Png, WebP};
    match reader.format() {
        Some(Gif) => {
            let frames = image::codecs::gif::GifDecoder::new(Cursor::new(bytes))?.into_frames();
            if let Some(decoded) = decode_animation(frames)? {
                return Ok(decoded);
            }
        }
        Some(Png) => {
            let mut decoder = image::codecs::png::PngDecoder::new(Cursor::new(bytes))?;
            if decoder.is_apng()? {
                if let Some(decoded) = decode_animation(decoder.apng()?.into_frames())? {
                    return Ok(decoded);
                }
                let mut decoder = image::codecs::png::PngDecoder::new(Cursor::new(bytes))?;
                let orientation = decoder.orientation()?;
                return Ok(Decoded::still((DynamicImage::from_decoder(decoder)?, orientation)));
            }
            let orientation = decoder.orientation()?;
            return Ok(Decoded::still((DynamicImage::from_decoder(decoder)?, orientation)));
        }
        Some(WebP) => {
            // Static WebP decoded via libwebp (C + SIMD), which is 5-10x faster
            // than the pure-Rust fallback; animated WebP uses `image-webp`.
            if let Some(decoded) = decode_webp_fast(bytes) {
                return Ok(decoded);
            }
            let mut decoder = image::codecs::webp::WebPDecoder::new(Cursor::new(bytes))?;
            if decoder.has_animation() {
                if let Some(decoded) = decode_animation(decoder.into_frames())? {
                    return Ok(decoded);
                }
                let mut decoder = image::codecs::webp::WebPDecoder::new(Cursor::new(bytes))?;
                let orientation = decoder.orientation()?;
                return Ok(Decoded::still((DynamicImage::from_decoder(decoder)?, orientation)));
            }
            let orientation = decoder.orientation()?;
            return Ok(Decoded::still((DynamicImage::from_decoder(decoder)?, orientation)));
        }
        _ => {}
    }
    let mut decoder = reader.into_decoder()?;
    let orientation = decoder.orientation()?;
    Ok(Decoded::still((DynamicImage::from_decoder(decoder)?, orientation)))
}

/// Decodes a JPEG using libjpeg/mozjpeg IDCT sub-scaling (`num/8`) when the
/// requested target is much smaller than the native image. Skips the bulk of
/// IDCT, upsampling, color conversion, and memory allocation while keeping
/// the scaled output >= the fitted target size so Lanczos3 never upscales.
fn decode_jpeg_scaled(bytes: &[u8], target: (u32, u32), user_transform: Transform, thumbnail: bool) -> Option<Decoded> {
    let orientation = jpeg_orientation(bytes).unwrap_or(Orientation::NoTransforms);
    let transform = transform_for(orientation).then(user_transform);
    let bounds = if transform.swaps_axes() { (target.1, target.0) } else { target };

    std::panic::catch_unwind(|| {
        let mut d = mozjpeg::Decompress::new_mem(bytes).ok()?;
        let (nw, nh) = (d.width() as u32, d.height() as u32);
        if nw == 0 || nh == 0 {
            return None;
        }
        // Only sub-scale when shrinking; compute the exact fitted dimensions first.
        let (dw, dh) = fit_size((nw, nh), bounds, false);
        if dw >= nw || dh >= nh {
            return None;
        }
        // Smallest numerator in 1..=8 such that ceil(nw * num / 8) >= dw and ceil(nh * num / 8) >= dh.
        let num = (1u8..=8).find(|&n| {
            let n = u32::from(n);
            (nw * n).div_ceil(8) >= dw && (nh * n).div_ceil(8) >= dh
        })?;
        // mozjpeg is built without NASM SIMD; zune-jpeg (AVX2) is faster for
        // >= 5/8 scale (e.g. 24MP -> 4K), whereas IDCT sub-scaling (<= 4/8)
        // processes 4x-64x fewer pixels and wins handily on thumbnails, 1080p,
        // and rotated/portrait high-res photos.
        if num > 4 {
            return None;
        }
        // Leave CMYK/YCCK JPEGs to `image`'s decoder which handles CMYK conversion.
        if matches!(d.color_space(), mozjpeg::ColorSpace::JCS_CMYK | mozjpeg::ColorSpace::JCS_YCCK) {
            return None;
        }
        d.scale(num);
        if thumbnail {
            d.dct_method(mozjpeg::DctMethod::IntegerFast);
            d.do_fancy_upsampling(false);
        }
        let mut started = d.rgb().ok()?;
        let (sw, sh) = (started.width() as u32, started.height() as u32);
        let len = sw as usize * sh as usize * 3;
        let mut buf: Vec<u8> = Vec::with_capacity(len);
        // SAFETY: `read_scanlines_into_uninit` initializes all `len` bytes on Ok.
        let spare = &mut buf.spare_capacity_mut()[..len];
        started.read_scanlines_into_uninit(spare).ok()?;
        unsafe { buf.set_len(len) };
        started.finish().ok()?;
        let img = RgbImage::from_raw(sw, sh, buf)?;
        Some(Decoded {
            image: DynamicImage::ImageRgb8(img),
            native: (nw, nh),
            orientation,
            frames: Vec::new(),
            delays: Vec::new(),
        })
    })
    .ok()
    .flatten()
}

/// Fast SIMD WebP decode via `libwebp` for static WebP images; returns `None`
/// for animated WebPs so they fall through to the animation decoder.
fn decode_webp_fast(bytes: &[u8]) -> Option<Decoded> {
    let features = webp::BitstreamFeatures::new(bytes)?;
    if features.has_animation() {
        return None;
    }
    let decoded = webp::Decoder::new(bytes).decode()?;
    let (w, h) = (decoded.width(), decoded.height());
    let image = if decoded.is_alpha() {
        DynamicImage::ImageRgba8(RgbaImage::from_raw(w, h, decoded.to_vec())?)
    } else {
        DynamicImage::ImageRgb8(RgbImage::from_raw(w, h, decoded.to_vec())?)
    };
    let orientation = webp_orientation(bytes).unwrap_or(Orientation::NoTransforms);
    Some(Decoded { image, native: (w, h), orientation, frames: Vec::new(), delays: Vec::new() })
}

/// EXIF orientation from a WebP RIFF `EXIF` chunk, if present.
fn webp_orientation(bytes: &[u8]) -> Option<Orientation> {
    if !bytes.starts_with(b"RIFF") || bytes.get(8..12) != Some(b"WEBP") {
        return None;
    }
    let mut at = 12;
    while at + 8 <= bytes.len() {
        let len = u32::from_le_bytes([bytes[at + 4], bytes[at + 5], bytes[at + 6], bytes[at + 7]]) as usize;
        if &bytes[at..at + 4] == b"EXIF" {
            let payload = bytes.get(at + 8..at + 8 + len)?;
            let tiff = payload.strip_prefix(b"Exif\0\0").unwrap_or(payload);
            return tiff_orientation(tiff);
        }
        at = at.checked_add(8)?.checked_add(len)?.checked_add(len & 1)?;
    }
    None
}

/// EXIF orientation from a JPEG's APP1 segment, if present.
fn jpeg_orientation(bytes: &[u8]) -> Option<Orientation> {
    let mut at = 2;
    while at + 4 <= bytes.len() && bytes[at] == 0xFF {
        let marker = bytes[at + 1];
        if marker == 0xFF {
            at += 1;
            continue;
        }
        if marker == 0xDA || marker == 0xD9 {
            return None;
        }
        if matches!(marker, 0xD0..=0xD8 | 0x01) {
            at += 2;
            continue;
        }
        let len = usize::from(u16::from_be_bytes([bytes[at + 2], bytes[at + 3]]));
        if len < 2 || at + 2 + len > bytes.len() {
            return None;
        }
        if marker == 0xE1 {
            let body = &bytes[at + 4..at + 2 + len];
            if let Some(tiff) = body.strip_prefix(b"Exif\0\0") {
                return tiff_orientation(tiff);
            }
        }
        at += 2 + len;
    }
    None
}

/// Reads the frames of an animation, or `None` when there is only one, in
/// which case the plain decoder does a better job of a still image.
fn decode_animation(frames: image::Frames) -> Result<Option<Decoded>> {
    let mut pictures = Vec::new();
    let mut delays = Vec::new();
    let mut bytes = 0;
    for frame in frames {
        let frame = frame?;
        let (numerator, denominator) = frame.delay().numer_denom_ms();
        let delay = Duration::from_millis(u64::from(numerator) / u64::from(denominator.max(1)));
        delays.push(if delay < MIN_DELAY { DEFAULT_DELAY } else { delay });
        let picture = frame.into_buffer();
        bytes += picture.as_raw().len();
        if bytes > ANIMATION_BUDGET && !pictures.is_empty() {
            delays.pop();
            break;
        }
        pictures.push(picture);
    }
    if pictures.len() < 2 {
        return Ok(None);
    }
    let first = DynamicImage::ImageRgba8(pictures.remove(0));
    let native = (first.width(), first.height());
    Ok(Some(Decoded { image: first, native, orientation: Orientation::NoTransforms, frames: pictures, delays }))
}

/// The transform that turns pixels stored with an EXIF orientation upright.
fn transform_for(orientation: Orientation) -> Transform {
    use Orientation::*;
    match orientation {
        NoTransforms => Transform::default(),
        Rotate90 => Transform::CW,
        Rotate180 => Transform::CW.then(Transform::CW),
        Rotate270 => Transform::CCW,
        FlipHorizontal => Transform::MIRROR,
        FlipVertical => Transform::FLIP,
        // A mirror after a turn is the opposite turn after a mirror.
        Rotate90FlipH => Transform::MIRROR.then(Transform::CCW),
        Rotate270FlipH => Transform::MIRROR.then(Transform::CW),
    }
}

/// A still from a video, as an encoded image. A thumbnail is taken one
/// second in, where there is usually more to see than in the opening frame.
/// Otherwise it is the opening frame, so that the still shown while the
/// player starts is the picture playback begins on.
/// When `scale_to` is set, ffmpeg scales the frame down directly before
/// writing the BMP, avoiding piping a full-resolution frame over stdout.
fn video_still(path: &Path, thumbnail: bool) -> Result<Vec<u8>> {
    video_still_scaled(path, thumbnail, None)
}

fn video_still_scaled(path: &Path, thumbnail: bool, scale_to: Option<(u32, u32)>) -> Result<Vec<u8>> {
    let seeks: &[&str] = if thumbnail { &["1", "0"] } else { &["0"] };
    let filter = scale_to.map(|(w, h)| format!("scale='min({w},iw)':'min({h},ih)':force_original_aspect_ratio=decrease"));
    // One frame needs no decoding threads, and a quick look at the start
    // of the file is enough to find the video stream in nearly every
    // file; the thorough look is the fallback.
    let quick = ["-threads", "1", "-probesize", "32k", "-analyzeduration", "0"];
    for options in [&quick[..], &[]] {
        for seek in seeks {
            let mut cmd = Command::new("ffmpeg");
            cmd.args(["-v", "error"]).args(options).args(["-ss", seek, "-i"]).arg(path).args(["-an", "-sn", "-dn", "-frames:v", "1"]);
            if let Some(vf) = &filter {
                cmd.args(["-vf", vf]);
            }
            let output = cmd
                .args(["-f", "image2pipe", "-c:v", "bmp", "-"])
                .stdin(Stdio::null())
                .stderr(Stdio::null())
                .output()
                .map_err(|error| format!("cannot run ffmpeg for a video still: {error}"))?;
            // Nothing comes out when the video is shorter than the seek.
            if !output.stdout.is_empty() {
                // A thumbnail of the black a video fades in from says
                // nothing about it; one from further in does.
                let still = output.stdout;
                let further = if thumbnail && flat_bmp(&still) { later_still(path, filter.as_deref()) } else { None };
                return Ok(further.unwrap_or(still));
            }
        }
    }
    Err("ffmpeg could not read a frame from this video".into())
}

/// The first frame that is not one flat color among those a twentieth, a
/// sixth, a third and half of the way through a video.
fn later_still(path: &Path, filter: Option<&str>) -> Option<Vec<u8>> {
    let length = story::length(path)?;
    [0.05, 0.15, 0.33, 0.5].into_iter().find_map(|part| {
        let mut cmd = Command::new("ffmpeg");
        cmd.args(["-v", "error", "-threads", "1", "-noaccurate_seek", "-ss", &format!("{:.3}", length * part), "-i"])
            .arg(path)
            .args(["-an", "-sn", "-dn", "-frames:v", "1"]);
        if let Some(vf) = filter {
            cmd.args(["-vf", vf]);
        }
        let output = cmd
            .args(["-f", "image2pipe", "-c:v", "bmp", "-"])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .ok()?;
        (!output.stdout.is_empty() && !flat_bmp(&output.stdout)).then_some(output.stdout)
    })
}

/// Whether an uncompressed BMP, as ffmpeg writes it, is all but one
/// color. Reads a scattering of pixels straight out of the file.
fn flat_bmp(bytes: &[u8]) -> bool {
    let field = |at: usize| bytes.get(at..at + 4).map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as usize);
    let (Some(start), Some(depth)) = (field(10), field(28).map(|depth| (depth & 0xFFFF) / 8)) else { return false };
    let Some(data) = bytes.get(start..).filter(|_| depth >= 3) else { return false };
    let step = (data.len() / depth / 2000).max(1) * depth;
    let pixels: Vec<u32> = (data.chunks_exact(depth).step_by(step / depth))
        .map(|p| u32::from(p[2]) << 16 | u32::from(p[1]) << 8 | u32::from(p[0]))
        .collect();
    story::is_flat(&pixels)
}

/// An image in a format ffmpeg decodes and the built-in decoders do not,
/// as a BMP. Vector images are rasterized at their own size.
fn ffmpeg_image(path: &Path) -> Result<Vec<u8>> {
    let output = Command::new("ffmpeg")
        .args(["-v", "error", "-threads", "1", "-i"])
        .arg(path)
        .args(["-frames:v", "1", "-f", "image2pipe", "-c:v", "bmp", "-"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .map_err(|error| format!("cannot run ffmpeg to decode this image: {error}"))?;
    if output.stdout.is_empty() {
        return Err("ffmpeg could not decode this image (is a decoder for it built in?)".into());
    }
    Ok(output.stdout)
}

/// The image at full resolution, upright, with any transparency intact.
/// `open`, with a decoder that panics on a broken file making an error of
/// it rather than taking the thread down.
pub fn open_guarded(path: &Path) -> Result<DynamicImage> {
    std::panic::catch_unwind(|| open(path)).unwrap_or_else(|_| Err("the decoder crashed on it".into()))
}

pub fn open(path: &Path) -> Result<DynamicImage> {
    let Decoded { mut image, orientation, .. } = decode_file(path, None, false)?;
    image.apply_orientation(orientation);
    Ok(image)
}

fn decode(bytes: &[u8]) -> Result<(DynamicImage, Orientation)> {
    let mut decoder = ImageReader::new(Cursor::new(bytes)).with_guessed_format()?.into_decoder()?;
    let orientation = decoder.orientation()?;
    Ok((DynamicImage::from_decoder(decoder)?, orientation))
}

/// Camera RAW files carry camera-rendered JPEG previews. Showing one is far
/// faster than demosaicing the sensor data, so use the smallest preview that
/// covers `target`, or the largest there is.
fn decode_raw_preview(bytes: &[u8], target: Option<(u32, u32)>, user_transform: Transform, thumbnail: bool) -> Result<Decoded> {
    let mut previews: Vec<(u64, (u32, u32), usize)> = memmem::find_iter(bytes, b"\xFF\xD8\xFF")
        .filter_map(|at| {
            let (w, h) = jpeg_size(&bytes[at..])?;
            Some((u64::from(w) * u64::from(h), (w, h), at))
        })
        .collect();
    previews.sort_unstable_by(|a, b| b.cmp(a));

    let covers = |&(_, (w, h), _): &(u64, (u32, u32), usize)| {
        target.is_some_and(|(tw, th)| w.max(h) >= tw.max(th) || w.min(h) >= tw.min(th))
    };
    let best = previews.iter().rposition(covers).unwrap_or(0);
    // Fall back to larger previews first, then smaller ones.
    let order = (0..=best).rev().chain(best + 1..previews.len());

    for index in order.take(6) {
        let Some(&(_, _, at)) = previews.get(index) else { break };
        if let Some(target) = target {
            if let Some(mut decoded) = decode_jpeg_scaled(&bytes[at..], target, user_transform, thumbnail) {
                if decoded.orientation == Orientation::NoTransforms {
                    decoded.orientation = tiff_orientation(bytes).unwrap_or(decoded.orientation);
                }
                return Ok(decoded);
            }
        }
        if let Ok((image, mut orientation)) = decode(&bytes[at..]) {
            // Previews usually rely on the orientation of the enclosing file.
            if orientation == Orientation::NoTransforms {
                orientation = tiff_orientation(bytes).unwrap_or(orientation);
            }
            return Ok(Decoded::still((image, orientation)));
        }
    }
    Err("no embedded JPEG preview found in RAW file".into())
}

/// Dimensions of the JPEG starting at `data`, or `None` if the header is
/// malformed or it is a lossless JPEG (which is sensor data, not a preview).
fn jpeg_size(data: &[u8]) -> Option<(u32, u32)> {
    let mut i = 2;
    loop {
        let marker = *data.get(i + 1)?;
        if data[i] != 0xFF {
            return None;
        }
        match marker {
            0xFF => {
                i += 1;
                continue;
            }
            0xC0..=0xC2 => {
                let height = u16::from_be_bytes([*data.get(i + 5)?, *data.get(i + 6)?]);
                let width = u16::from_be_bytes([*data.get(i + 7)?, *data.get(i + 8)?]);
                return (width > 0 && height > 0).then_some((width.into(), height.into()));
            }
            0xC4 | 0xDB..=0xFE => {
                let len = u16::from_be_bytes([*data.get(i + 2)?, *data.get(i + 3)?]);
                if len < 2 {
                    return None;
                }
                i += 2 + usize::from(len);
            }
            _ => return None,
        }
    }
}

/// Orientation tag from the first IFD of a TIFF-structured file.
fn tiff_orientation(bytes: &[u8]) -> Option<Orientation> {
    let big_endian = match bytes.get(..2)? {
        b"II" => false,
        b"MM" => true,
        _ => return None,
    };
    let u16_at = |at: usize| {
        let b = [*bytes.get(at)?, *bytes.get(at + 1)?];
        Some(if big_endian { u16::from_be_bytes(b) } else { u16::from_le_bytes(b) })
    };
    let u32_at = |at: usize| {
        let b: [u8; 4] = bytes.get(at..at + 4)?.try_into().ok()?;
        Some(if big_endian { u32::from_be_bytes(b) } else { u32::from_le_bytes(b) })
    };

    let ifd = u32_at(4)? as usize;
    for entry in 0..usize::from(u16_at(ifd)?) {
        let at = ifd + 2 + entry * 12;
        if u16_at(at)? == 0x0112 {
            return Orientation::from_exif(u8::try_from(u16_at(at + 8)?).ok()?);
        }
    }
    None
}

/// Makes the frame `spec` asks for from a decoded file: shrunk to fit the
/// target, then turned upright and the way the user wants it.
pub fn finish(source: &Source, spec: Spec) -> Result<Frame> {
    let (w, h) = source.image.dimensions();
    let native = source.native;
    let transform = source.orientation.then(spec.transform);
    let size = match spec.target {
        Some(target) => {
            // Turning is cheapest after scaling, so scale into the pre-rotation box.
            let bounds = if transform.swaps_axes() { (target.1, target.0) } else { target };
            // An animation is not enlarged: every picture of it would be
            // the size of the screen, which for a long one is gigabytes.
            fit_size(native, bounds, spec.enlarge && source.animation.is_none())
        }
        None => (w, h),
    };
    let fit = |image: &RgbImage| -> Result<Vec<u32>> {
        if size == (w, h) {
            return Ok(to_pixels(image));
        }
        // Enlarging is quicker done on the pixels in their final layout,
        // there being fewer of them to lay out first; shrinking, the
        // other way about.
        if size.0 > w || size.1 > h {
            return enlarge(&to_pixels(image), (w, h), size);
        }
        Ok(to_pixels(&resize(image, size)?))
    };
    let animation = match &source.animation {
        Some(animation) => Some(Animation {
            frames: animation.frames.iter().map(|frame| fit(frame)).collect::<Result<_>>()?,
            delays: animation.delays.clone(),
        }),
        None => None,
    };
    // An Ultra HDR picture in another rendition than the ordinary one is
    // made at the size it is shown, from the ordinary picture and the gain
    // map both brought to that size: far fewer pixels than the file's.
    let pixels = match (&source.gain, spec.hdr) {
        (Some(gain), Hdr::Full) => {
            let resized_sdr;
            let sdr = if size == (w, h) {
                &source.image
            } else {
                resized_sdr = resize(&source.image, size)?;
                &resized_sdr
            };
            let resized_map;
            let map = if gain.image.dimensions() == size {
                &gain.image
            } else {
                resized_map = resize(&gain.image, size)?;
                &resized_map
            };
            ultrahdr::compose_to_pixels(sdr, map, &gain.meta)
        }
        (Some(gain), Hdr::GainMap) => {
            if gain.image.dimensions() == size {
                to_pixels(&gain.image)
            } else {
                to_pixels(&resize(&gain.image, size)?)
            }
        }
        _ => fit(&source.image)?,
    };
    let frame = Frame { width: size.0, height: size.1, native, pixels, animation };
    Ok(if transform.is_identity() { frame } else { frame.transformed(transform) })
}

/// A smaller copy of a frame fitting `bounds`, for a thumbnail made from a
/// frame that is already decoded. Only the first picture of an animation.
pub fn shrink(frame: &Frame, bounds: (u32, u32)) -> Result<Frame> {
    let (width, height) = fit_size((frame.width, frame.height), bounds, false);
    if (width, height) == (frame.width, frame.height) {
        return Ok(Frame::still(width, height, frame.native, frame.pixels.clone()));
    }
    let source =
        fir::images::ImageRef::new(frame.width, frame.height, bytemuck::cast_slice(&frame.pixels), fir::PixelType::U8x4)?;
    let mut pixels = vec![0u32; width as usize * height as usize];
    let mut target =
        fir::images::Image::from_slice_u8(width, height, bytemuck::cast_slice_mut(&mut pixels), fir::PixelType::U8x4)?;
    let options = fir::ResizeOptions::new()
        .resize_alg(fir::ResizeAlg::Convolution(fir::FilterType::Lanczos3))
        // The fourth byte is padding, not alpha.
        .use_alpha(false);
    if width as usize * height as usize <= 512 * 512 {
        render::with_small_resizer(|resizer| resizer.resize(&source, &mut target, &options))?;
    } else {
        render::with_resizer(|resizer| resizer.resize(&source, &mut target, &options))?;
    }
    Ok(Frame::still(width, height, frame.native, pixels))
}

/// One RGBA pixel composited over an opaque color.
fn blend_over(px: &[u8], bg: [u8; 3]) -> [u8; 3] {
    let alpha = u32::from(px[3]);
    let mix = |c: u8, back: u8| {
        let blended = u32::from(c) * alpha + u32::from(back) * (255 - alpha) + 128;
        // Rounds `blended / 255` exactly for every value it can take.
        ((blended + (blended >> 8)) >> 8) as u8
    };
    [mix(px[0], bg[0]), mix(px[1], bg[1]), mix(px[2], bg[2])]
}

/// Decodes and fits a thumbnail directly as an upright `RgbImage`, skipping
/// the `0RGB` (`Vec<u32>`) roundtrip and letting ffmpeg downscale video stills
/// in-pipe. Used by `jog --thumb`.
pub fn read_thumbnail_rgb(path: &Path, bounds: (u32, u32), background: u32) -> Result<RgbImage> {
    let spec = Spec { target: Some(bounds), enlarge: false, transform: Transform::default(), background, thumbnail: true, hdr: Hdr::Sdr };
    if files::is_video(path) {
        let (image, orientation) = decode_bmp_fast(&video_still_scaled(path, true, Some(bounds))?)?;
        let mut rgb = flatten(image, background);
        let transform = transform_for(orientation);
        let (w, h) = rgb.dimensions();
        let fit_bounds = if transform.swaps_axes() { (bounds.1, bounds.0) } else { bounds };
        let size = fit_size((w, h), fit_bounds, false);
        if size != (w, h) {
            rgb = resize(&rgb, size)?;
        }
        return Ok(if transform.is_identity() { rgb } else { transform_rgb(&rgb, transform) });
    }
    let source = read(path, spec)?;
    let transform = source.orientation;
    let fit_bounds = if transform.swaps_axes() { (bounds.1, bounds.0) } else { bounds };
    let size = fit_size(source.native, fit_bounds, false);
    let rgb = if size == source.image.dimensions() {
        source.image
    } else {
        resize(&source.image, size)?
    };
    Ok(if transform.is_identity() { rgb } else { transform_rgb(&rgb, transform) })
}

fn transform_rgb(src: &RgbImage, t: Transform) -> RgbImage {
    let (w, h) = (src.width() as usize, src.height() as usize);
    let (ow, oh) = if t.swaps_axes() { (h, w) } else { (w, h) };
    let raw = src.as_raw();
    let mut out = vec![0u8; ow * oh * 3];
    for y in 0..oh {
        let row = &mut out[y * ow * 3..(y + 1) * ow * 3];
        for x in 0..ow {
            let (sx, sy) = match t.turns() {
                0 => (x, y),
                1 => (y, h - 1 - x),
                2 => (w - 1 - x, h - 1 - y),
                _ => (w - 1 - y, x),
            };
            let sx = if t.mirrored() { w - 1 - sx } else { sx };
            let s = (sy * w + sx) * 3;
            let d = x * 3;
            row[d..d + 3].copy_from_slice(&raw[s..s + 3]);
        }
    }
    RgbImage::from_raw(ow as u32, oh as u32, out).expect("buffer matches dimensions")
}

/// Converts to 8-bit RGB, compositing any transparency over `background`.
/// Images with an alpha channel are very often opaque throughout, in which
/// case the channel is simply dropped. Parallelized across rows for large images.
pub fn flatten(image: DynamicImage, background: u32) -> RgbImage {
    if !image.color().has_alpha() {
        return image.into_rgb8();
    }
    let rgba = image.into_rgba8();
    let (w, h) = (rgba.width() as usize, rgba.height() as usize);
    let raw = rgba.as_raw();
    let out_len = w * h * 3;
    let bg = [(background >> 16) as u8, (background >> 8) as u8, background as u8];
    let mut rgb: Vec<u8> = Vec::with_capacity(out_len);

    let process_row = |src_row: &[u8], dst_row: &mut [std::mem::MaybeUninit<u8>]| {
        // Fast word-wide opaque check per row (auto-vectorizes to AVX2 vpand).
        let mut all_opaque = 0xFFu8;
        for px in src_row.chunks_exact(4) {
            all_opaque &= px[3];
        }
        if all_opaque == 255 {
            for (px, out) in src_row.chunks_exact(4).zip(dst_row.chunks_exact_mut(3)) {
                out[0].write(px[0]);
                out[1].write(px[1]);
                out[2].write(px[2]);
            }
        } else {
            for (px, out) in src_row.chunks_exact(4).zip(dst_row.chunks_exact_mut(3)) {
                let a = px[3];
                let c = if a == 255 {
                    [px[0], px[1], px[2]]
                } else if a == 0 {
                    bg
                } else {
                    blend_over(px, bg)
                };
                out[0].write(c[0]);
                out[1].write(c[1]);
                out[2].write(c[2]);
            }
        }
    };

    let spare = &mut rgb.spare_capacity_mut()[..out_len];
    if w * h >= 65_536 && w > 0 {
        raw.par_chunks_exact(w * 4)
            .zip(spare.par_chunks_exact_mut(w * 3))
            .for_each(|(src_row, dst_row)| process_row(src_row, dst_row));
    } else if w > 0 {
        raw.chunks_exact(w * 4)
            .zip(spare.chunks_exact_mut(w * 3))
            .for_each(|(src_row, dst_row)| process_row(src_row, dst_row));
    }
    // SAFETY: Every byte in `0..out_len` was written above.
    unsafe { rgb.set_len(out_len) };
    RgbImage::from_raw(rgba.width(), rgba.height(), rgb).expect("buffer matches dimensions")
}

/// Converts a row of packed RGB24 bytes to `0RGB` u32 pixels.
#[inline]
fn rgb24_to_0rgb_row(src: &[u8], dst: &mut [std::mem::MaybeUninit<u32>]) {
    #[cfg(target_arch = "x86_64")]
    {
        if std::arch::is_x86_feature_detected!("avx2") && dst.len() >= 16 {
            // SAFETY: AVX2 support verified above.
            unsafe { rgb24_to_0rgb_row_avx2(src, dst) };
            return;
        }
    }
    for (pixel, p) in dst.iter_mut().zip(src.chunks_exact(3)) {
        pixel.write(u32::from(p[0]) << 16 | u32::from(p[1]) << 8 | u32::from(p[2]));
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn rgb24_to_0rgb_row_avx2(src: &[u8], dst: &mut [std::mem::MaybeUninit<u32>]) {
    use std::arch::x86_64::*;
    // Each 128-bit lane converts 4 RGB24 pixels (12 bytes) -> 4 little-endian 0RGB u32s (16 bytes):
    // input bytes: [R0, G0, B0, R1, G1, B1, R2, G2, B2, R3, G3, B3, ...]
    // output bytes: [B0, G0, R0, 0, B1, G1, R1, 0, B2, G2, R2, 0, B3, G3, R3, 0]
    let shuf = _mm256_setr_epi8(
        2, 1, 0, -1, 5, 4, 3, -1, 8, 7, 6, -1, 11, 10, 9, -1,
        2, 1, 0, -1, 5, 4, 3, -1, 8, 7, 6, -1, 11, 10, 9, -1,
    );
    let n = dst.len();
    // We load 16 bytes for the upper 12-byte half (offset +12..+28), so stop
    // once fewer than 10 pixels remain (30 bytes >= 28 bytes read).
    let simd_end = n.saturating_sub(2) & !7;
    let mut i = 0usize;
    let src_ptr = src.as_ptr();
    let dst_ptr = dst.as_mut_ptr().cast::<__m256i>();
    while i < simd_end {
        let s = src_ptr.add(i * 3);
        let lo = _mm_loadu_si128(s.cast::<__m128i>());
        let hi = _mm_loadu_si128(s.add(12).cast::<__m128i>());
        let v = _mm256_set_m128i(hi, lo);
        let out = _mm256_shuffle_epi8(v, shuf);
        _mm256_storeu_si256(dst_ptr.add(i / 8), out);
        i += 8;
    }
    while i < n {
        let s = i * 3;
        let r = *src.get_unchecked(s);
        let g = *src.get_unchecked(s + 1);
        let b = *src.get_unchecked(s + 2);
        dst.get_unchecked_mut(i).write(u32::from(r) << 16 | u32::from(g) << 8 | u32::from(b));
        i += 1;
    }
}

/// The pixels of an RGB image in the `0RGB` layout, SIMD-accelerated and
/// parallelized for large images without zero-fill page-fault overhead.
pub(crate) fn to_pixels(rgb: &RgbImage) -> Vec<u32> {
    let width = rgb.width() as usize;
    let height = rgb.height() as usize;
    let len = width * height;
    if len == 0 {
        return Vec::new();
    }
    let mut pixels: Vec<u32> = Vec::with_capacity(len);
    let spare = &mut pixels.spare_capacity_mut()[..len];
    let raw = rgb.as_raw();
    if len >= 131_072 {
        spare.par_chunks_exact_mut(width).zip(raw.par_chunks_exact(width * 3)).for_each(|(out, row)| {
            rgb24_to_0rgb_row(row, out);
        });
    } else {
        rgb24_to_0rgb_row(raw, spare);
    }
    // SAFETY: Every element in `0..len` was initialized above.
    unsafe { pixels.set_len(len) };
    pixels
}

/// Shrinks an image with the sharper filter.
fn resize(src: &RgbImage, (width, height): (u32, u32)) -> Result<RgbImage> {
    let view = fir::images::ImageRef::new(src.width(), src.height(), src.as_raw(), fir::PixelType::U8x3)?;
    let mut dst = fir::images::Image::new(width, height, fir::PixelType::U8x3);
    let options = fir::ResizeOptions::new().resize_alg(fir::ResizeAlg::Convolution(fir::FilterType::Lanczos3));
    if width as usize * height as usize <= 512 * 512 && src.width() as usize * src.height() as usize <= 1024 * 1024 {
        render::with_small_resizer(|resizer| resizer.resize(&view, &mut dst, &options))?;
    } else {
        render::with_resizer(|resizer| resizer.resize(&view, &mut dst, &options))?;
    }
    Ok(RgbImage::from_raw(width, height, dst.into_vec()).expect("buffer matches dimensions"))
}

/// Enlarges `0RGB` pixels, with the filter that does not ring around hard
/// edges: what showing a small image larger used to do on the way to the
/// screen, and so looks the same.
fn enlarge(pixels: &[u32], (w, h): (u32, u32), (width, height): (u32, u32)) -> Result<Vec<u32>> {
    let source = fir::images::ImageRef::new(w, h, bytemuck::cast_slice(pixels), fir::PixelType::U8x4)?;
    let mut out = vec![0u32; width as usize * height as usize];
    let mut target = fir::images::Image::from_slice_u8(width, height, bytemuck::cast_slice_mut(&mut out), fir::PixelType::U8x4)?;
    let options = fir::ResizeOptions::new()
        .resize_alg(fir::ResizeAlg::Convolution(fir::FilterType::CatmullRom))
        // The fourth byte is padding, not alpha.
        .use_alpha(false);
    render::with_resizer(|resizer| resizer.resize(&source, &mut target, &options))?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{ImageFormat, Rgb};

    fn spec(target: Option<(u32, u32)>) -> Spec {
        Spec { target, enlarge: false, transform: Transform::default(), background: 0, thumbnail: false, hdr: Hdr::Sdr }
    }

    fn rgb(pixel: u32) -> (u32, u32, u32) {
        (pixel >> 16 & 0xFF, pixel >> 8 & 0xFF, pixel & 0xFF)
    }

    fn jpeg(width: u32, height: u32) -> Vec<u8> {
        // Left half red, right half blue.
        let image = RgbImage::from_fn(width, height, |x, _| {
            Rgb(if x < width / 2 { [255, 0, 0] } else { [0, 0, 255] })
        });
        let mut bytes = Vec::new();
        image.write_to(&mut Cursor::new(&mut bytes), ImageFormat::Jpeg).unwrap();
        bytes
    }

    /// A TIFF header whose only tag is Orientation = 6 (rotate 90 clockwise),
    /// then noise containing a stray JPEG marker, then the given previews.
    fn fake_raw(previews: &[Vec<u8>]) -> Vec<u8> {
        let mut raw = b"II\x2a\x00\x08\x00\x00\x00\x01\x00\x12\x01\x03\x00\x01\x00\x00\x00\x06\x00\x00\x00\x00\x00\x00\x00".to_vec();
        raw.extend_from_slice(b"\x00\xFF\xD8\xFF\x00noise");
        for preview in previews {
            raw.extend_from_slice(preview);
            raw.extend_from_slice(&[0xAB; 64]);
        }
        raw
    }

    #[test]
    fn raw_preview_is_found_and_rotated() {
        let raw = fake_raw(&[jpeg(400, 200)]);
        let Decoded { image, orientation, .. } = decode_raw_preview(&raw, None, Transform::default(), false).unwrap();
        assert_eq!(orientation, Orientation::Rotate90);
        let frame = finish(&source(image, orientation, 0), spec(Some((100, 100)))).unwrap();
        assert_eq!((frame.width, frame.height, frame.native), (50, 100, (200, 400)));

        let at = |x: usize, y: usize| rgb(frame.pixels[y * 50 + x]);
        let (r, _, b) = at(25, 10);
        assert!(r > 200 && b < 50, "top should be red");
        let (r, _, b) = at(25, 90);
        assert!(r < 50 && b > 200, "bottom should be blue");
    }

    #[test]
    fn raw_preview_choice_depends_on_target() {
        let raw = fake_raw(&[jpeg(160, 120), jpeg(800, 600)]);
        let width = |target| decode_raw_preview(&raw, target, Transform::default(), false).unwrap().native.0;
        assert_eq!(width(None), 800);
        assert_eq!(width(Some((100, 100))), 160);
        assert_eq!(width(Some((400, 400))), 800);
        assert_eq!(width(Some((4000, 4000))), 800);
    }

    #[test]
    fn user_transform_is_applied_after_fitting() {
        let image = decode(&jpeg(400, 200)).unwrap().0;
        let spec = Spec { transform: Transform::CW, ..spec(Some((100, 100))) };
        let frame = finish(&source(image, Orientation::NoTransforms, 0), spec).unwrap();
        assert_eq!((frame.width, frame.height, frame.native), (50, 100, (200, 400)));
    }

    #[test]
    fn blending_rounds_like_a_division() {
        for alpha in 0..=255u32 {
            for c in (0..=255u8).step_by(5) {
                for back in (0..=255u8).step_by(7) {
                    let exact = (f64::from(c) * f64::from(alpha) + f64::from(back) * f64::from(255 - alpha)) / 255.0;
                    let got = blend_over(&[c, c, c, alpha as u8], [back; 3])[0];
                    assert_eq!(got, exact.round() as u8, "c={c} alpha={alpha} back={back}");
                }
            }
        }
    }

    #[test]
    fn transparency_is_composited_over_background() {
        let image = DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(2, 2, image::Rgba([255, 255, 255, 0])));
        let frame = finish(&source(image, Orientation::NoTransforms, 0x123456), spec(None)).unwrap();
        assert!(frame.pixels.iter().all(|&p| p == 0x123456));
    }

    #[test]
    fn exif_orientations_match_the_image_crate() {
        // 3 x 2, every pixel different, so any wrong turn or mirror shows.
        let image = RgbImage::from_fn(3, 2, |x, y| Rgb([x as u8, y as u8, 7]));
        for exif in 1..=8 {
            let orientation = Orientation::from_exif(exif).unwrap();
            let mut expected = DynamicImage::ImageRgb8(image.clone());
            expected.apply_orientation(orientation);
            let expected: Vec<u32> = expected.into_rgb8().pixels().map(|p| u32::from(p[0]) << 16 | u32::from(p[1]) << 8 | u32::from(p[2])).collect();
            let got = finish(&source(DynamicImage::ImageRgb8(image.clone()), orientation, 0), spec(None)).unwrap();
            assert_eq!(got.pixels, expected, "orientation {exif}");
        }
    }

    #[test]
    fn shrinking_a_frame_keeps_its_native_size() {
        let frame = Frame::still(400, 200, (4000, 2000), vec![0x808080; 80_000]);
        let small = shrink(&frame, (100, 100)).unwrap();
        assert_eq!((small.width, small.height, small.native), (100, 50, (4000, 2000)));
        assert!(small.pixels.iter().all(|&p| p == 0x808080));
    }

    fn source(image: DynamicImage, orientation: Orientation, background: u32) -> Source {
        let image = flatten(image, background);
        let native = image.dimensions();
        Source { image, native, orientation: transform_for(orientation), animation: None, gain: None, looked: false, format: None, ultra_hdr: false }
    }
}
