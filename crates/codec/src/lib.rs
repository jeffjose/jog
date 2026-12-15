//! Reading and writing picture formats, kept apart from jog for the sake of
//! its build: the decoders and encoders are generic over what they read from
//! and write to, and so are compiled over again by whichever crate calls
//! them. Called from here, they are compiled with this crate, which seldom
//! changes, and not with jog.
//!
//! So nothing public here may be generic or `#[inline]`, or hand out a
//! decoder: that would move the work back into jog.

use std::error::Error;
use std::io::Cursor;
use std::path::Path;

use image::codecs::gif::GifDecoder;
use image::codecs::png::{CompressionType, FilterType, PngDecoder, PngEncoder};
use image::codecs::webp::WebPDecoder;
use image::metadata::Orientation;
use image::{AnimationDecoder, DynamicImage, Frames, ImageDecoder, ImageFormat, ImageReader, ImageResult, RgbImage};

pub type Result<T> = std::result::Result<T, Box<dyn Error + Send + Sync>>;

/// A picture, and the way up its EXIF says it goes.
pub type Still = (DynamicImage, Orientation);

pub enum Picture<'a> {
    Still(Still),
    /// An animation, or a file that says it is one: it can turn out to have
    /// a single frame, or none.
    Moving(Frames<'a>),
}

fn still_from(mut decoder: impl ImageDecoder) -> ImageResult<Still> {
    let orientation = decoder.orientation()?;
    Ok((DynamicImage::from_decoder(decoder)?, orientation))
}

pub fn jxl(bytes: &[u8]) -> Result<Still> {
    Ok(still_from(jxl_oxide::integration::JxlDecoder::new(Cursor::new(bytes))?)?)
}

pub fn gif_frames(bytes: &[u8]) -> ImageResult<Frames<'_>> {
    Ok(GifDecoder::new(Cursor::new(bytes))?.into_frames())
}

pub fn png(bytes: &[u8]) -> ImageResult<Picture<'_>> {
    let decoder = PngDecoder::new(Cursor::new(bytes))?;
    if decoder.is_apng()? {
        return Ok(Picture::Moving(decoder.apng()?.into_frames()));
    }
    Ok(Picture::Still(still_from(decoder)?))
}

/// A PNG as a still picture, even if it is animated.
pub fn png_still(bytes: &[u8]) -> ImageResult<Still> {
    still_from(PngDecoder::new(Cursor::new(bytes))?)
}

pub fn webp(bytes: &[u8]) -> ImageResult<Picture<'_>> {
    let decoder = WebPDecoder::new(Cursor::new(bytes))?;
    if decoder.has_animation() {
        return Ok(Picture::Moving(decoder.into_frames()));
    }
    Ok(Picture::Still(still_from(decoder)?))
}

/// A WebP as a still picture, even if it is animated.
pub fn webp_still(bytes: &[u8]) -> ImageResult<Still> {
    still_from(WebPDecoder::new(Cursor::new(bytes))?)
}

/// The format the content is in, if it says.
pub fn guess(bytes: &[u8]) -> Option<ImageFormat> {
    ImageReader::new(Cursor::new(bytes)).with_guessed_format().ok()?.format()
}

/// A picture in `format`, or the one its content says when that is `None`.
pub fn still(bytes: &[u8], format: Option<ImageFormat>) -> Result<Still> {
    let mut reader = ImageReader::new(Cursor::new(bytes));
    match format {
        Some(format) => reader.set_format(format),
        None => reader = reader.with_guessed_format()?,
    }
    Ok(still_from(reader.into_decoder()?)?)
}

pub fn load(bytes: &[u8]) -> ImageResult<DynamicImage> {
    image::load_from_memory(bytes)
}

pub fn load_as(bytes: &[u8], format: ImageFormat) -> ImageResult<DynamicImage> {
    image::load_from_memory_with_format(bytes, format)
}

/// The size a picture says it is, from the start of its file.
pub fn size(head: &[u8]) -> Option<(u32, u32)> {
    ImageReader::new(Cursor::new(head)).with_guessed_format().ok()?.into_dimensions().ok()
}

pub fn size_of_file(path: &Path) -> Option<(u32, u32)> {
    ImageReader::open(path).ok()?.with_guessed_format().ok()?.into_dimensions().ok()
}

pub fn write_png(image: &DynamicImage) -> ImageResult<Vec<u8>> {
    let mut bytes = Vec::new();
    image.write_with_encoder(PngEncoder::new(Cursor::new(&mut bytes)))?;
    Ok(bytes)
}

/// A PNG written quickly rather than small.
pub fn write_png_fast(image: &RgbImage) -> ImageResult<Vec<u8>> {
    let mut bytes = Vec::with_capacity(image.as_raw().len() / 2);
    image.write_with_encoder(PngEncoder::new_with_quality(Cursor::new(&mut bytes), CompressionType::Fast, FilterType::Sub))?;
    Ok(bytes)
}

/// Writes a picture in the format the name of the file asks for.
pub fn save(image: &DynamicImage, path: &Path) -> ImageResult<()> {
    image.save(path)
}

/// An AVIF, `depth` bits a channel (8 or 10).
pub fn write_avif(image: &DynamicImage, alpha: bool, quality: f32, speed: u8, depth: u8) -> Result<Vec<u8>> {
    use rgb::FromSlice;
    let (width, height) = (image.width() as usize, image.height() as usize);
    let depth = if depth >= 10 { ravif::BitDepth::Ten } else { ravif::BitDepth::Eight };
    let encoder = ravif::Encoder::new().with_quality(quality).with_alpha_quality(quality).with_speed(speed).with_bit_depth(depth);
    let encoded = if alpha {
        match image.as_rgba8() {
            Some(rgba) => encoder.encode_rgba(ravif::Img::new(rgba.as_raw().as_rgba(), width, height)),
            None => encoder.encode_rgba(ravif::Img::new(image.to_rgba8().as_raw().as_rgba(), width, height)),
        }
    } else {
        match image.as_rgb8() {
            Some(rgb) => encoder.encode_rgb(ravif::Img::new(rgb.as_raw().as_rgb(), width, height)),
            None => encoder.encode_rgb(ravif::Img::new(image.to_rgb8().as_raw().as_rgb(), width, height)),
        }
    };
    Ok(encoded.map_err(|error| format!("AVIF: {error}"))?.avif_file)
}
