//! Scaling, kept apart from jog for the sake of its build: fast_image_resize
//! is generic all the way down, and so is compiled over again, some hundreds
//! of kinds of loop, by whichever crate calls it. Called from here, it is
//! compiled with this crate, which seldom changes, and not with jog.
//!
//! So nothing public here may be generic or `#[inline]`, or hand out a type
//! of fast_image_resize: that would move the work back into jog.

use std::error::Error;

use fast_image_resize as fir;
use fir::IntoImageView;

type Result<T> = std::result::Result<T, Box<dyn Error + Send + Sync>>;

#[derive(Clone, Copy, Debug)]
pub enum Filter {
    CatmullRom,
    Lanczos3,
}

/// A rectangle of a larger buffer to scale into: rows `stride` pixels apart,
/// the first starting `offset` pixels in.
#[derive(Clone, Copy, Debug)]
pub struct Place {
    pub offset: usize,
    pub stride: usize,
    pub width: u32,
    pub height: u32,
}

/// Scales pictures, and holds on to the working buffer it needs to do so.
pub struct Scaler {
    resizer: fir::Resizer,
    rgb_buf: Vec<u8>,
}

impl Default for Scaler {
    fn default() -> Self {
        Self::new()
    }
}

impl Scaler {
    #[inline(never)]
    pub fn new() -> Self {
        Self { resizer: fir::Resizer::new(), rgb_buf: Vec::new() }
    }

    /// Scales `0RGB` pixels, or the `crop` (x, y, width, height) of them,
    /// into the whole of `dst`. The fourth byte is padding, not alpha.
    #[inline(never)]
    pub fn scale(&mut self, src: &[u32], size: (u32, u32), crop: Option<[f64; 4]>, dst: &mut [u32], to: (u32, u32), filter: Filter) -> Result<()> {
        let source = fir::images::ImageRef::new(size.0, size.1, bytemuck::cast_slice(src), fir::PixelType::U8x4)?;
        let mut target = fir::images::Image::from_slice_u8(to.0, to.1, bytemuck::cast_slice_mut(dst), fir::PixelType::U8x4)?;
        let source = source.image_view::<fir::pixels::U8x4>().ok_or("pixel type")?;
        let mut target = fir::IntoImageViewMut::image_view_mut::<fir::pixels::U8x4>(&mut target).ok_or("pixel type")?;
        self.resizer.resize_typed(&source, &mut target, &options(filter, crop))?;
        Ok(())
    }

    /// As `scale`, into a rectangle of `dst`, which must lie inside it.
    #[inline(never)]
    pub fn scale_into(&mut self, src: &[u32], size: (u32, u32), crop: [f64; 4], dst: &mut [u32], at: Place, filter: Filter) -> Result<()> {
        let source = fir::images::ImageRef::new(size.0, size.1, bytemuck::cast_slice(src), fir::PixelType::U8x4)?;
        let source = source.image_view::<fir::pixels::U8x4>().ok_or("pixel type")?;
        self.resizer.resize_typed(&source, &mut Strided { pixels: dst, at }, &options(filter, Some(crop)))?;
        Ok(())
    }

    /// Scales RGB, three bytes a pixel.
    #[inline(never)]
    pub fn scale_rgb(&mut self, src: &[u8], size: (u32, u32), to: (u32, u32), filter: Filter) -> Result<Vec<u8>> {
        let source = fir::images::ImageRef::new(size.0, size.1, src, fir::PixelType::U8x3)?;
        let mut target = fir::images::Image::new(to.0, to.1, fir::PixelType::U8x3);
        {
            let source = source.image_view::<fir::pixels::U8x3>().ok_or("pixel type")?;
            let mut target = fir::IntoImageViewMut::image_view_mut::<fir::pixels::U8x3>(&mut target).ok_or("pixel type")?;
            self.resizer.resize_typed(&source, &mut target, &options(filter, None))?;
        }
        Ok(target.into_vec())
    }

    /// Scales RGB into a reusable scratch buffer held by this scaler,
    /// avoiding per-image heap allocation and page faults when the caller
    /// immediately converts the scaled bytes to `0RGB`.
    #[inline(never)]
    pub fn scale_rgb_ref(&mut self, src: &[u8], size: (u32, u32), to: (u32, u32), filter: Filter) -> Result<&[u8]> {
        let needed = to.0 as usize * to.1 as usize * 3;
        if self.rgb_buf.len() < needed {
            self.rgb_buf.resize(needed, 0);
        }
        let source = fir::images::ImageRef::new(size.0, size.1, src, fir::PixelType::U8x3)?;
        let mut target = fir::images::Image::from_slice_u8(to.0, to.1, &mut self.rgb_buf[..needed], fir::PixelType::U8x3)?;
        {
            let source = source.image_view::<fir::pixels::U8x3>().ok_or("pixel type")?;
            let mut target = fir::IntoImageViewMut::image_view_mut::<fir::pixels::U8x3>(&mut target).ok_or("pixel type")?;
            self.resizer.resize_typed(&source, &mut target, &options(filter, None))?;
        }
        Ok(&self.rgb_buf[..needed])
    }

    /// Releases oversized internal working buffers (e.g. after scaling a 24MP+
    /// image) so pooled scalers do not hold tens of megabytes idle.
    #[inline(never)]
    pub fn release_large_buffers(&mut self) {
        self.resizer.reset_internal_buffers();
        if self.rgb_buf.capacity() > (16 << 20) {
            self.rgb_buf = Vec::new();
        }
    }
}

fn options(filter: Filter, crop: Option<[f64; 4]>) -> fir::ResizeOptions {
    let filter = match filter {
        Filter::CatmullRom => fir::FilterType::CatmullRom,
        Filter::Lanczos3 => fir::FilterType::Lanczos3,
    };
    let options = fir::ResizeOptions::new().resize_alg(fir::ResizeAlg::Convolution(filter)).use_alpha(false);
    match crop {
        Some([x, y, w, h]) => options.crop(x, y, w, h),
        None => options,
    }
}

/// A `Place` in a buffer as an image the scaler can write into. The scaler
/// splits it into bands for its threads by way of the rows.
struct Strided<'a> {
    pixels: &'a mut [u32],
    at: Place,
}

unsafe impl fir::ImageView for Strided<'_> {
    type Pixel = fir::pixels::U8x4;

    fn width(&self) -> u32 {
        self.at.width
    }

    fn height(&self) -> u32 {
        self.at.height
    }

    fn iter_rows(&self, start_row: u32) -> impl Iterator<Item = &[Self::Pixel]> {
        let (width, offset, stride) = (self.at.width as usize, self.at.offset, self.at.stride);
        let rows = self.at.height.saturating_sub(start_row) as usize;
        (start_row as usize..).take(rows).map(move |y| {
            let pixels: &[u32] = &self.pixels[offset + y * stride..][..width];
            bytemuck::cast_slice(pixels)
        })
    }
}

unsafe impl fir::ImageViewMut for Strided<'_> {
    fn iter_rows_mut(&mut self, start_row: u32) -> impl Iterator<Item = &mut [Self::Pixel]> {
        let (width, offset, stride) = (self.at.width as usize, self.at.offset, self.at.stride);
        let rows = self.at.height.saturating_sub(start_row) as usize;
        let from = offset + start_row as usize * stride;
        let pixels = self.pixels.get_mut(from..).unwrap_or_default();
        pixels.chunks_mut(stride).take(rows).map(move |row| bytemuck::cast_slice_mut(&mut row[..width]))
    }
}
