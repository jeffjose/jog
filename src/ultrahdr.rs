//! Ultra HDR JPEGs: an ordinary picture for any screen, and after it a
//! second, small JPEG, the gain map, saying how much brighter each part
//! of the picture is in the HDR rendition. jog's screen is an SDR one, so
//! the HDR rendition is shown as such a screen can: everything scaled
//! down until the brightest the picture reaches is the screen's white,
//! which leaves the picture's ordinary white a step below it, as an HDR
//! screen shows it beside its highlights.

use std::ops::Range;

use memchr::memmem;
use rayon::prelude::*;

use image::RgbImage;

/// Which rendition of an Ultra HDR picture is shown.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Hdr {
    /// The ordinary picture, as any viewer shows it.
    #[default]
    Sdr,
    /// The HDR rendition, made with the gain map.
    Full,
    /// The gain map itself, as gray: the lighter, the more boost.
    GainMap,
}

impl Hdr {
    pub fn next(self) -> Hdr {
        match self {
            Hdr::Sdr => Hdr::Full,
            Hdr::Full => Hdr::GainMap,
            Hdr::GainMap => Hdr::Sdr,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Hdr::Sdr => "SDR",
            Hdr::Full => "HDR",
            Hdr::GainMap => "Gain map",
        }
    }

    pub fn parse(text: &str) -> Option<Hdr> {
        match text {
            "sdr" => Some(Hdr::Sdr),
            "hdr" | "full" => Some(Hdr::Full),
            "gainmap" | "gain-map" | "gain" => Some(Hdr::GainMap),
            _ => None,
        }
    }
}

/// How the gain map is to be read, from its own XMP: by channel, the
/// least and most boost in stops, the curve its values are stored on,
/// the small amounts added before and taken away after boosting, and
/// the most boost the picture is meant to have.
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Meta {
    pub min: [f32; 3],
    pub max: [f32; 3],
    pub gamma: [f32; 3],
    pub offset_sdr: [f32; 3],
    pub offset_hdr: [f32; 3],
    pub capacity_max: f32,
}

/// A gain map, decoded, and how to read it.
pub struct GainMap {
    pub image: RgbImage,
    pub meta: Meta,
}

/// How far into a file to look for the sign that it is an Ultra HDR one:
/// its XMP comes in the first few segments.
const LOOK: usize = 256 << 10;

/// Whether a file says it is an Ultra HDR one, from its first bytes.
pub fn is_ultra_hdr(head: &[u8]) -> bool {
    head.starts_with(b"\xFF\xD8") && memmem::find(&head[..head.len().min(LOOK)], b"hdrgm:Version").is_some()
}

/// Where in a file the gain map JPEG is, and how to read it.
pub fn find(bytes: &[u8]) -> Option<(Range<usize>, Meta)> {
    if !is_ultra_hdr(bytes) {
        return None;
    }
    let range = mpf_second(bytes).or_else(|| after_marker(bytes))?;
    let gain = bytes.get(range.clone())?;
    let meta = meta(&gain[..gain.len().min(LOOK)])?;
    Some((range, meta))
}

/// Decodes the gain map of an Ultra HDR file, if it is one.
pub fn gain_map(bytes: &[u8]) -> Option<GainMap> {
    let (range, meta) = find(bytes)?;
    let image = jog_codec::load_as(&bytes[range], image::ImageFormat::Jpeg).ok()?.into_rgb8();
    Some(GainMap { image, meta })
}

/// The second picture an MPF index lists: in an Ultra HDR file, the gain
/// map. Its offset counts from the start of the index's own TIFF header.
pub(crate) fn mpf_second(bytes: &[u8]) -> Option<Range<usize>> {
    let mut at = 2;
    while at + 4 <= bytes.len() && bytes[at] == 0xFF {
        let marker = bytes[at + 1];
        // Past the header segments the picture itself begins.
        if marker == 0xDA || marker == 0xD9 {
            return None;
        }
        let length = u16::from_be_bytes([bytes[at + 2], bytes[at + 3]]) as usize;
        let body = bytes.get(at + 4..at + 2 + length)?;
        if marker == 0xE2 && body.starts_with(b"MPF\0") {
            let base = at + 8;
            return mpf_entries(bytes, base);
        }
        at += 2 + length;
    }
    None
}

fn mpf_entries(bytes: &[u8], base: usize) -> Option<Range<usize>> {
    let tiff = bytes.get(base..)?;
    let little = tiff.starts_with(b"II");
    let u16_at = |at: usize| tiff.get(at..at + 2).map(|b| if little { u16::from_le_bytes([b[0], b[1]]) } else { u16::from_be_bytes([b[0], b[1]]) });
    let u32_at = |at: usize| tiff.get(at..at + 4).map(|b| if little { u32::from_le_bytes([b[0], b[1], b[2], b[3]]) } else { u32::from_be_bytes([b[0], b[1], b[2], b[3]]) });
    let ifd = u32_at(4)? as usize;
    let count = u16_at(ifd)? as usize;
    for entry in 0..count {
        let at = ifd + 2 + entry * 12;
        if u16_at(at)? == 0xB002 {
            let entries = u32_at(at + 8)? as usize;
            // Each picture's entry is 16 bytes: its kind, size, offset.
            let second = entries + 16;
            let (size, offset) = (u32_at(second + 4)? as usize, u32_at(second + 8)? as usize);
            let start = base + offset;
            return (offset > 0 && size > 0 && bytes.get(start..start + 2) == Some(b"\xFF\xD8")).then_some(start..(start + size).min(bytes.len()));
        }
    }
    None
}

/// Where there is no index: the JPEG whose XMP says how to read a gain
/// map, found from that XMP back to where its picture begins.
fn after_marker(bytes: &[u8]) -> Option<Range<usize>> {
    let marker = memmem::rfind(bytes, b"hdrgm:GainMapMax")?;
    let start = memmem::rfind(&bytes[..marker], b"\xFF\xD8\xFF")?;
    (start > 0).then_some(start..bytes.len())
}

/// Reads the values that say how to apply a gain map from its XMP, given
/// as attributes or as elements, one value or one for each channel.
pub(crate) fn meta(xmp: &[u8]) -> Option<Meta> {
    // Narrow to the XMP packet if present so `from_utf8_lossy` doesn't scan
    // and allocate over 256 KiB of binary JPEG bytes.
    let slice = match memmem::find(xmp, b"<x:xmpmeta") {
        Some(start) => {
            let tail = &xmp[start..];
            match memmem::find(tail, b"</x:xmpmeta>") {
                Some(end) => &tail[..end + b"</x:xmpmeta>".len()],
                None => tail,
            }
        }
        None => xmp,
    };
    let text = String::from_utf8_lossy(slice);
    if value(&text, "BaseRenditionIsHDR").is_some_and(|values| values.first().is_some_and(|v| *v != 0.0)) || text.contains("hdrgm:BaseRenditionIsHDR=\"True\"") {
        return None;
    }
    let three = |name: &str, default: f32| -> [f32; 3] {
        match value(&text, name).as_deref() {
            Some([one]) => [*one; 3],
            Some([r, g, b, ..]) => [*r, *g, *b],
            _ => [default; 3],
        }
    };
    let max = three("GainMapMax", f32::NAN);
    if max.iter().any(|value| value.is_nan()) {
        return None;
    }
    let capacity_max = value(&text, "HDRCapacityMax").and_then(|values| values.first().copied()).unwrap_or(max.iter().copied().fold(0.0, f32::max));
    Some(Meta {
        min: three("GainMapMin", 0.0),
        max,
        gamma: three("Gamma", 1.0),
        offset_sdr: three("OffsetSDR", 1.0 / 64.0),
        offset_hdr: three("OffsetHDR", 1.0 / 64.0),
        capacity_max: capacity_max.max(0.0),
    })
}

/// The value or values of an `hdrgm:` field: `hdrgm:Name="2.3"`, or
/// `<hdrgm:Name>2.3</hdrgm:Name>`, or a list of `<rdf:li>` in it.
fn value(text: &str, name: &str) -> Option<Vec<f32>> {
    let key = format!("hdrgm:{name}");
    let mut from = 0;
    while let Some(found) = text[from..].find(&key) {
        let after = from + found + key.len();
        from = after;
        let rest = &text[after..];
        if let Some(quoted) = rest.strip_prefix("=\"") {
            return quoted.split('"').next()?.trim().parse().ok().map(|one| vec![one]);
        }
        if let Some(inside) = rest.strip_prefix('>') {
            let end = inside.find(&format!("</{key}"))?;
            let inside = &inside[..end];
            let items: Vec<f32> = inside.split("<rdf:li>").skip(1).filter_map(|item| item.split('<').next()?.trim().parse().ok()).collect();
            if !items.is_empty() {
                return Some(items);
            }
            return inside.trim().parse().ok().map(|one| vec![one]);
        }
    }
    None
}

const STEPS: usize = 4096;

/// Cached sRGB -> linear and linear -> sRGB LUTs so Ultra HDR rendering never
/// recomputes 4,353 `powf` calls per frame.
fn luts() -> &'static ([f32; 256], [u8; STEPS + 1]) {
    static LUTS: std::sync::OnceLock<([f32; 256], [u8; STEPS + 1])> = std::sync::OnceLock::new();
    LUTS.get_or_init(|| {
        let to_linear: [f32; 256] = std::array::from_fn(|value| srgb_to_linear(value as f32 / 255.0));
        let to_screen: [u8; STEPS + 1] = std::array::from_fn(|step| (linear_to_srgb(step as f32 / STEPS as f32) * 255.0).round() as u8);
        (to_linear, to_screen)
    })
}

fn folded_tables(meta: &Meta, to_linear: &[f32; 256]) -> ([[f32; 256]; 3], [[f32; 256]; 3], [f32; 3]) {
    let scale = 1.0 / meta.capacity_max.max(meta.max.iter().copied().fold(0.0, f32::max)).exp2();
    let k = scale * STEPS as f32;
    let sdr_lin: [[f32; 256]; 3] = std::array::from_fn(|c| {
        let off = meta.offset_sdr[c];
        std::array::from_fn(|v| to_linear[v] + off)
    });
    let boost_k: [[f32; 256]; 3] = std::array::from_fn(|c| {
        std::array::from_fn(|value| {
            let mut weight = value as f32 / 255.0;
            if meta.gamma[c] != 1.0 && meta.gamma[c] > 0.0 {
                weight = weight.powf(1.0 / meta.gamma[c]);
            }
            let stops = meta.min[c] * (1.0 - weight) + meta.max[c] * weight;
            stops.exp2() * k
        })
    });
    let off_k = [meta.offset_hdr[0] * k, meta.offset_hdr[1] * k, meta.offset_hdr[2] * k];
    (sdr_lin, boost_k, off_k)
}

/// The HDR rendition of a picture, its gain map already the same size, as
/// an SDR screen can show it: scaled so that the most boost the picture
/// is meant to have reaches the screen's white and no more.
#[cfg_attr(not(test), allow(dead_code))]
pub fn compose(sdr: &RgbImage, gain: &RgbImage, meta: &Meta) -> RgbImage {
    let (to_linear, to_screen) = luts();
    let (sdr_lin, boost_k, off_k) = folded_tables(meta, to_linear);
    let (width, height) = sdr.dimensions();
    let len = width as usize * height as usize * 3;
    let mut out = Vec::with_capacity(len);
    let spare = &mut out.spare_capacity_mut()[..len];
    let row_bytes = width as usize * 3;
    let steps_f = STEPS as f32;
    let run_row = |((out_row, sdr_row), gain_row): ((&mut [std::mem::MaybeUninit<u8>], &[u8]), &[u8])| {
        for ((o, s), g) in out_row.chunks_exact_mut(3).zip(sdr_row.chunks_exact(3)).zip(gain_row.chunks_exact(3)) {
            let r = (sdr_lin[0][s[0] as usize] * boost_k[0][g[0] as usize] - off_k[0]).clamp(0.0, steps_f) as usize;
            let gr = (sdr_lin[1][s[1] as usize] * boost_k[1][g[1] as usize] - off_k[1]).clamp(0.0, steps_f) as usize;
            let b = (sdr_lin[2][s[2] as usize] * boost_k[2][g[2] as usize] - off_k[2]).clamp(0.0, steps_f) as usize;
            o[0].write(to_screen[r]);
            o[1].write(to_screen[gr]);
            o[2].write(to_screen[b]);
        }
    };
    if row_bytes > 0 {
        if width as usize * height as usize >= 65_536 {
            spare
                .par_chunks_exact_mut(row_bytes)
                .zip(sdr.as_raw().par_chunks_exact(row_bytes))
                .zip(gain.as_raw().par_chunks_exact(row_bytes))
                .for_each(run_row);
        } else {
            spare
                .chunks_exact_mut(row_bytes)
                .zip(sdr.as_raw().chunks_exact(row_bytes))
                .zip(gain.as_raw().chunks_exact(row_bytes))
                .for_each(run_row);
        }
    }
    // SAFETY: Every byte in `0..len` was written above.
    unsafe { out.set_len(len) };
    RgbImage::from_raw(width, height, out).expect("buffer matches dimensions")
}

/// Fused Ultra HDR composition straight into `0RGB` `Vec<u32>`, skipping the
/// intermediate `RgbImage` allocation and `to_pixels` conversion pass.
pub fn compose_to_pixels(sdr: &RgbImage, gain: &RgbImage, meta: &Meta) -> Vec<u32> {
    let (to_linear, to_screen) = luts();
    let (sdr_lin, boost_k, off_k) = folded_tables(meta, to_linear);
    let (width, height) = sdr.dimensions();
    let len = width as usize * height as usize;
    if len == 0 {
        return Vec::new();
    }
    let mut pixels = Vec::with_capacity(len);
    let spare = &mut pixels.spare_capacity_mut()[..len];
    let w = width as usize;
    let steps_f = STEPS as f32;
    let run_row = |((out_row, sdr_row), gain_row): ((&mut [std::mem::MaybeUninit<u32>], &[u8]), &[u8])| {
        for ((o, s), g) in out_row.iter_mut().zip(sdr_row.chunks_exact(3)).zip(gain_row.chunks_exact(3)) {
            let r = (sdr_lin[0][s[0] as usize] * boost_k[0][g[0] as usize] - off_k[0]).clamp(0.0, steps_f) as usize;
            let gr = (sdr_lin[1][s[1] as usize] * boost_k[1][g[1] as usize] - off_k[1]).clamp(0.0, steps_f) as usize;
            let b = (sdr_lin[2][s[2] as usize] * boost_k[2][g[2] as usize] - off_k[2]).clamp(0.0, steps_f) as usize;
            let pr = u32::from(to_screen[r]);
            let pg = u32::from(to_screen[gr]);
            let pb = u32::from(to_screen[b]);
            o.write(pr << 16 | pg << 8 | pb);
        }
    };
    if len >= 65_536 {
        spare
            .par_chunks_exact_mut(w)
            .zip(sdr.as_raw().par_chunks_exact(w * 3))
            .zip(gain.as_raw().par_chunks_exact(w * 3))
            .for_each(run_row);
    } else {
        spare
            .chunks_exact_mut(w)
            .zip(sdr.as_raw().chunks_exact(w * 3))
            .zip(gain.as_raw().chunks_exact(w * 3))
            .for_each(run_row);
    }
    // SAFETY: Every pixel in `0..len` was written above.
    unsafe { pixels.set_len(len) };
    pixels
}

fn srgb_to_linear(value: f32) -> f32 {
    if value <= 0.04045 { value / 12.92 } else { ((value + 0.055) / 1.055).powf(2.4) }
}

fn linear_to_srgb(value: f32) -> f32 {
    if value <= 0.003_130_8 { value * 12.92 } else { 1.055 * value.powf(1.0 / 2.4) - 0.055 }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_are_read_in_each_form_xmp_gives_them() {
        let text = r#"<x hdrgm:Version="1.0" hdrgm:GainMapMax="2.5" hdrgm:Gamma="1"/><hdrgm:OffsetSDR>0.1</hdrgm:OffsetSDR>
            <hdrgm:GainMapMin><rdf:Seq><rdf:li>0.1</rdf:li><rdf:li>0.2</rdf:li><rdf:li>0.3</rdf:li></rdf:Seq></hdrgm:GainMapMin>"#;
        assert_eq!(value(text, "GainMapMax"), Some(vec![2.5]));
        assert_eq!(value(text, "OffsetSDR"), Some(vec![0.1]));
        assert_eq!(value(text, "GainMapMin"), Some(vec![0.1, 0.2, 0.3]));
        let meta = meta(text.as_bytes()).unwrap();
        assert_eq!(meta.min, [0.1, 0.2, 0.3]);
        assert_eq!(meta.capacity_max, 2.5);
        assert_eq!(meta.offset_hdr, [1.0 / 64.0; 3]);
        assert!(meta_of(r#"hdrgm:Version="1.0""#).is_none(), "no GainMapMax, no gain map");
    }

    fn meta_of(text: &str) -> Option<Meta> {
        meta(text.as_bytes())
    }

    #[test]
    fn no_boost_leaves_the_picture_a_step_below_white_and_full_boost_reaches_it() {
        let meta = Meta { min: [0.0; 3], max: [2.0; 3], gamma: [1.0; 3], offset_sdr: [0.0; 3], offset_hdr: [0.0; 3], capacity_max: 2.0 };
        let sdr = RgbImage::from_pixel(2, 1, image::Rgb([255, 255, 255]));
        let mut gain = RgbImage::new(2, 1);
        gain.put_pixel(1, 0, image::Rgb([255, 255, 255]));
        let out = compose(&sdr, &gain, &meta);
        // White with no boost is a quarter of the light: about half way up the curve.
        let plain = out.get_pixel(0, 0)[0];
        assert!((130..=140).contains(&plain), "{plain}");
        assert_eq!(out.get_pixel(1, 0)[0], 255);
    }

    #[test]
    fn a_file_without_a_gain_map_is_not_one() {
        assert!(!is_ultra_hdr(b"\xFF\xD8\xFF\xE0 plain jpeg"));
        assert!(find(b"\xFF\xD8\xFF\xE1 hdrgm:Version=\"1.0\" nothing more").is_none());
    }
}
