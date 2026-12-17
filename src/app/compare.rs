//! Two pictures compared, five ways: a swipe between them, side by side,
//! flickering one for the other, one faded over the other, and where they
//! differ. Beside them the numbers: SSIMULACRA2, PSNR, how much changed
//! and by how much, where most, and what each file is. `u` takes all of
//! that away and leaves the pictures alone, still to be swiped, held and
//! flickered. The two marked, the one marked and the one on view, or the
//! only two listed.

use std::cell::RefCell;

use image::RgbImage;
use winit::keyboard::{Key, NamedKey};

use super::convert_panel::{in_rect, verdict};
use super::devtools::{section_head, HEAD_COLOR, WELL};
use super::*;
pub use crate::options::CompareMode as Mode;

/// The second's color, beside the accent the first has.
const SECOND_COLOR: u32 = 0xF76B15;
/// Hotspots, drawn over the pictures.
const HOT_COLOR: u32 = 0xFFD166;
/// The ground behind the pictures.
const STAGE_COLOR: u32 = 0x0C0C0C;
/// How long each of the two stays up when they flicker, to choose from.
const SPEEDS: [u64; 3] = [250, 500, 1000];
/// How much a difference is made larger, to choose from.
const AMPS: [u32; 4] = [1, 4, 8, 16];
/// The closest the pictures are looked at: each pixel 32 across.
const MOST_ZOOM: f64 = 32.0;
/// How quickly the zoom closes on where it is going: about a third of
/// the way left every this long.
const ZOOM_EASE: f64 = 0.065;
/// How long the zoom is told on screen, the UI hidden, after it changes.
const ZOOM_TOLD: Duration = Duration::from_millis(900);
/// The pixels' differences, out of 255, as the chart groups them.
pub const BUCKETS: [&str; 8] = ["0", "1–2", "3–4", "5–8", "9–16", "17–32", "33–64", "65+"];

fn bucket(value: u8) -> usize {
    match value {
        0 => 0,
        1..=2 => 1,
        3..=4 => 2,
        5..=8 => 3,
        9..=16 => 4,
        17..=32 => 5,
        33..=64 => 6,
        _ => 7,
    }
}

/// How two pictures of a size differ, worked out once they are read.
pub struct Stats {
    /// Of each pixel, the most any of its channels differs.
    raw: Arc<Vec<u8>>,
    size: (u32, u32),
    /// The share of pixels that differ by more than 2 of 255: less is
    /// noise in the encoding of most pictures.
    pub changed: f64,
    pub most: u8,
    /// Over all three channels; infinite when they are the same.
    pub psnr: f64,
    /// The mean difference of red, green and blue, out of 255.
    pub mean: [f64; 3],
    /// The share of pixels in each of `BUCKETS`.
    pub hist: [f64; 8],
    /// The parts that differ most, most first.
    pub hots: Vec<Hot>,
}

#[derive(Clone, Debug)]
pub struct Hot {
    /// In the first picture's pixels: left, top, width, height.
    pub rect: [u32; 4],
    pub mean: f64,
    pub name: String,
    /// Its middle, in the first picture's pixels.
    pub at: (u32, u32),
}

impl Stats {
    pub fn of(a: &RgbImage, b: &RgbImage) -> Stats {
        use rayon::prelude::*;
        let (w, h) = a.dimensions();
        let (wu, hu) = (w as usize, h as usize);
        let len = wu * hu;
        let stride = wu * 3;
        let mut raw = vec![0u8; len];
        let (squares, sums, counts, most) = if stride > 0 && hu > 0 {
            raw.par_chunks_exact_mut(wu)
                .zip(a.as_raw().par_chunks_exact(stride))
                .zip(b.as_raw().par_chunks_exact(stride))
                .map(|((out, p), q)| {
                    let (mut squares, mut sums, mut counts, mut most) = (0u64, [0u64; 3], [0u64; 8], 0u8);
                    for ((slot, p), q) in out.iter_mut().zip(p.chunks_exact(3)).zip(q.chunks_exact(3)) {
                        let d0 = p[0].abs_diff(q[0]);
                        let d1 = p[1].abs_diff(q[1]);
                        let d2 = p[2].abs_diff(q[2]);
                        sums[0] += u64::from(d0);
                        sums[1] += u64::from(d1);
                        sums[2] += u64::from(d2);
                        squares += u64::from(d0) * u64::from(d0) + u64::from(d1) * u64::from(d1) + u64::from(d2) * u64::from(d2);
                        let m = d0.max(d1).max(d2);
                        *slot = m;
                        counts[bucket(m)] += 1;
                        most = most.max(m);
                    }
                    (squares, sums, counts, most)
                })
                .reduce(
                    || (0u64, [0u64; 3], [0u64; 8], 0u8),
                    |(s1, a1, c1, m1), (s2, a2, c2, m2)| {
                        let mut c = [0u64; 8];
                        for i in 0..8 {
                            c[i] = c1[i] + c2[i];
                        }
                        (s1 + s2, [a1[0] + a2[0], a1[1] + a2[1], a1[2] + a2[2]], c, m1.max(m2))
                    },
                )
        } else {
            (0, [0; 3], [0; 8], 0)
        };
        let total = (u64::from(w) * u64::from(h)).max(1);
        let mse = squares as f64 / (total * 3) as f64;
        let psnr = if mse == 0.0 { f64::INFINITY } else { 10.0 * (255.0 * 255.0 / mse).log10() };
        let changed = counts[2..].iter().sum::<u64>() as f64 / total as f64;
        let hist = counts.map(|count| count as f64 / total as f64);
        let mean = sums.map(|sum| sum as f64 / total as f64);
        let hots = hotspots(&raw, (w, h));
        Stats { raw: Arc::new(raw), size: (w, h), changed, most, psnr, mean, hist, hots }
    }
}

/// The three parts of a grid over the picture whose pixels differ most on
/// average, any that differ at all.
fn hotspots(raw: &[u8], (w, h): (u32, u32)) -> Vec<Hot> {
    if w == 0 || h == 0 {
        return Vec::new();
    }
    let cols = 8u32;
    let rows = ((f64::from(cols) * f64::from(h) / f64::from(w)).round() as u32).clamp(1, 16);
    let mut sums = vec![0u64; (cols * rows) as usize];
    // Precompute column boundaries to avoid a per-pixel division across 8-24M pixels.
    let col_bounds: [(usize, usize); 8] = std::array::from_fn(|c| {
        let x0 = (c as u32 * w / cols) as usize;
        let x1 = ((c as u32 + 1) * w / cols) as usize;
        (x0, x1)
    });
    for (y, line) in raw.chunks_exact(w as usize).enumerate() {
        let row_base = ((y as u32 * rows / h) * cols) as usize;
        for (c, &(x0, x1)) in col_bounds.iter().enumerate() {
            let mut acc = 0u64;
            for &v in &line[x0..x1] {
                acc += u64::from(v);
            }
            sums[row_base + c] += acc;
        }
    }
    let tile = |index: usize| {
        let (col, row) = (index as u32 % cols, index as u32 / cols);
        let (x0, x1) = (col * w / cols, (col + 1) * w / cols);
        let (y0, y1) = (row * h / rows, (row + 1) * h / rows);
        [x0, y0, x1 - x0, y1 - y0]
    };
    let mut tiles: Vec<(usize, f64)> = sums
        .iter()
        .enumerate()
        .map(|(index, sum)| {
            let [_, _, tw, th] = tile(index);
            (index, *sum as f64 / f64::from((tw * th).max(1)))
        })
        .filter(|(_, mean)| *mean >= 0.5)
        .collect();
    tiles.sort_by(|a, b| b.1.total_cmp(&a.1));
    tiles
        .into_iter()
        .take(3)
        .map(|(index, mean)| {
            let rect = tile(index);
            let (cx, cy) = (rect[0] + rect[2] / 2, rect[1] + rect[3] / 2);
            let across = ["left", "center", "right"][(cx * 3 / w).min(2) as usize];
            let down = ["Top", "Middle", "Bottom"][(cy * 3 / h).min(2) as usize];
            let name = if (down, across) == ("Middle", "center") { "Middle".to_string() } else { format!("{down} {across}") };
            Hot { rect, mean, name, at: (cx, cy) }
        })
        .collect()
}

/// Where the two differ, as a picture: each pixel's difference made
/// `amp` times larger, as a heat map from black through the accent's blue
/// to yellow, or in gray.
fn difference(raw: &[u8], (w, h): (u32, u32), amp: u32, gray: bool) -> Frame {
    use rayon::prelude::*;
    let lut: [u32; 256] = std::array::from_fn(|i| {
        let level = (i as u32 * amp).min(255);
        match gray {
            true => level << 16 | level << 8 | level,
            false if level < 128 => ui::mix(0x000000, 0x3E63DD, level * 2),
            false => ui::mix(0x3E63DD, 0xFFD166, (level - 128) * 2),
        }
    });
    let len = raw.len();
    let mut pixels: Vec<u32> = Vec::with_capacity(len);
    let spare = &mut pixels.spare_capacity_mut()[..len];
    spare.par_chunks_mut(1 << 15).zip(raw.par_chunks(1 << 15)).for_each(|(dst, src)| {
        for (d, &v) in dst.iter_mut().zip(src) {
            d.write(lut[v as usize]);
        }
    });
    // SAFETY: Every element in `0..len` was initialized above.
    unsafe { pixels.set_len(len) };
    Frame::still(w, h, (w, h), pixels)
}

/// A picture as it is drawn: a pixel to a word (AVX2 accelerated).
fn frame_of(image: &RgbImage) -> Frame {
    Frame::still(image.width(), image.height(), image.dimensions(), crate::decode::to_pixels(image))
}

/// A picture and its halvings, each half the size of the one before, down
/// to a few hundred pixels. Drawn smaller, a picture is read from the
/// halving nearest the size it is drawn at: smooth at any zoom, and quick
/// enough to draw afresh on every frame while the zoom moves.
pub struct Mips(Vec<Frame>);

impl Mips {
    pub fn of(frame: Frame) -> Mips {
        let mut levels = vec![frame];
        loop {
            let last = &levels[levels.len() - 1];
            if last.width.max(last.height) <= 256 || last.width < 2 || last.height < 2 {
                break;
            }
            let half = halve(last);
            levels.push(half);
        }
        Mips(levels)
    }
}

impl std::ops::Deref for Mips {
    type Target = Frame;

    fn deref(&self) -> &Frame {
        &self.0[0]
    }
}

/// A picture half the size, each pixel the mean of the four it stands for.
/// Uses SWAR two-channel-at-a-time arithmetic (bit-exact `(sum + 2) >> 2`)
/// into an uninitialized buffer to avoid zero-fill page faults.
fn halve(frame: &Frame) -> Frame {
    use rayon::prelude::*;
    let (w, h) = (frame.width / 2, frame.height / 2);
    let (wu, hu, sw) = (w as usize, h as usize, frame.width as usize);
    let len = wu * hu;
    if len == 0 {
        return Frame::still(w, h, (w, h), Vec::new());
    }
    let mut pixels: Vec<u32> = Vec::with_capacity(len);
    let spare = &mut pixels.spare_capacity_mut()[..len];
    let src = &frame.pixels;
    spare.par_chunks_exact_mut(wu).enumerate().for_each(|(y, row)| {
        let upper = &src[2 * y * sw..2 * y * sw + wu * 2];
        let lower = &src[(2 * y + 1) * sw..(2 * y + 1) * sw + wu * 2];
        for (x, pixel) in row.iter_mut().enumerate() {
            let p0 = upper[2 * x];
            let p1 = upper[2 * x + 1];
            let p2 = lower[2 * x];
            let p3 = lower[2 * x + 1];
            let rb = (((p0 & 0x00FF_00FF) + (p1 & 0x00FF_00FF) + (p2 & 0x00FF_00FF) + (p3 & 0x00FF_00FF) + 0x0002_0002) >> 2) & 0x00FF_00FF;
            let g = (((p0 & 0x0000_FF00) + (p1 & 0x0000_FF00) + (p2 & 0x0000_FF00) + (p3 & 0x0000_FF00) + 0x0000_0200) >> 2) & 0x0000_FF00;
            pixel.write(rb | g);
        }
    });
    // SAFETY: Every element in `0..len` was initialized above.
    unsafe { pixels.set_len(len) };
    Frame::still(w, h, (w, h), pixels)
}

/// The part `shown` of a picture, in its own pixels, drawn `size` large.
/// Larger than it is, each pixel a square block, so that what an encoder
/// did shows as it is; smaller, blended from the nearest halving.
fn sample(mips: &Mips, shown: [f64; 4], (w, h): (i32, i32)) -> Vec<u32> {
    use rayon::prelude::*;
    if w <= 0 || h <= 0 || shown[2] <= 0.0 || shown[3] <= 0.0 {
        return vec![0u32; w.max(0) as usize * h.max(0) as usize];
    }
    let (wu, hu) = (w as usize, h as usize);
    let len = wu * hu;
    let mut out: Vec<u32> = Vec::with_capacity(len);
    let spare = &mut out.spare_capacity_mut()[..len];
    let scale = f64::from(w) / shown[2];
    if scale >= 1.0 {
        let source = &mips.0[0];
        let (sw, sh) = (source.width as usize, source.height as usize);
        let columns: Vec<u32> = (0..wu).map(|x| ((shown[0] + (x as f64 + 0.5) / scale) as usize).min(sw - 1) as u32).collect();
        let band_rows = 8usize;
        spare.par_chunks_mut(wu * band_rows).enumerate().for_each(|(band, chunk)| {
            let y_base = band * band_rows;
            let mut prev_sy = usize::MAX;
            let mut prev_off = 0usize;
            for dy in 0..chunk.len() / wu {
                let y = y_base + dy;
                let off = dy * wu;
                let sy = ((shown[1] + (y as f64 + 0.5) * shown[3] / f64::from(h)) as usize).min(sh - 1);
                if sy == prev_sy {
                    // SAFETY: `prev_off..prev_off+wu` was initialized on a prior iteration of this band.
                    unsafe {
                        std::ptr::copy_nonoverlapping(
                            chunk.as_ptr().add(prev_off),
                            chunk.as_mut_ptr().add(off),
                            wu,
                        );
                    }
                    continue;
                }
                let from = &source.pixels[sy * sw..sy * sw + sw];
                let row = &mut chunk[off..off + wu];
                // SAFETY: Every column index is clamped `< sw == from.len()`.
                unsafe {
                    let sptr = from.as_ptr();
                    for (pixel, &cx) in row.iter_mut().zip(&columns) {
                        pixel.write(*sptr.add(cx as usize));
                    }
                }
                prev_sy = sy;
                prev_off = off;
            }
        });
        // SAFETY: Every element in `0..len` was initialized above.
        unsafe { out.set_len(len) };
        return out;
    }
    let level = (((1.0 / scale).log2().floor()) as usize).min(mips.0.len() - 1);
    let source = &mips.0[level];
    let k = f64::from(1u32 << level);
    let (sw, sh) = (source.width as usize, source.height as usize);
    // For each column and row drawn, the two it lies between and how far
    // towards the second, out of 256.
    let between = |at: f64, most: usize| -> (usize, usize, u32) {
        let at = (at / k - 0.5).clamp(0.0, (most - 1) as f64);
        let first = at as usize;
        (first, (first + 1).min(most - 1), ((at - first as f64) * 256.0) as u32)
    };
    let columns: Vec<(u32, u32, u32)> = (0..wu)
        .map(|x| {
            let (l, r, a) = between(shown[0] + (x as f64 + 0.5) * shown[2] / f64::from(w), sw);
            (l as u32, r as u32, a)
        })
        .collect();
    let band_rows = 8usize;
    spare.par_chunks_mut(wu * band_rows).enumerate().for_each(|(band, chunk)| {
        let y_base = band * band_rows;
        for (dy, row) in chunk.chunks_exact_mut(wu).enumerate() {
            let y = y_base + dy;
            let (top, bottom, down) = between(shown[1] + (y as f64 + 0.5) * shown[3] / f64::from(h), sh);
            let upper = &source.pixels[top * sw..top * sw + sw];
            let lower = &source.pixels[bottom * sw..bottom * sw + sw];
            // SAFETY: `left` and `right` are clamped `< sw`.
            unsafe {
                let uptr = upper.as_ptr();
                let lptr = lower.as_ptr();
                for (pixel, &(left, right, across)) in row.iter_mut().zip(&columns) {
                    let (li, ri) = (left as usize, right as usize);
                    pixel.write(ui::mix(ui::mix(*uptr.add(li), *uptr.add(ri), across), ui::mix(*lptr.add(li), *lptr.add(ri), across), down));
                }
            }
        }
    });
    // SAFETY: Every element in `0..len` was initialized above.
    unsafe { out.set_len(len) };
    out
}

/// The part of a picture of `size` shown in a box at `scale` screen
/// pixels to its one, around `center` (a share of it across and down),
/// kept within the picture; and where in the box it goes, in the middle
/// of it where the picture does not fill it.
fn view_of((iw, ih): (f64, f64), b: [i32; 4], scale: f64, center: (f64, f64)) -> ([f64; 4], [i32; 4]) {
    let dw = (iw * scale).min(f64::from(b[2])).round().max(1.0);
    let dh = (ih * scale).min(f64::from(b[3])).round().max(1.0);
    let (vw, vh) = ((dw / scale).min(iw), (dh / scale).min(ih));
    let left = (center.0 * iw - vw / 2.0).clamp(0.0, (iw - vw).max(0.0));
    let top = (center.1 * ih - vh / 2.0).clamp(0.0, (ih - vh).max(0.0));
    let x = b[0] + ((f64::from(b[2]) - dw) / 2.0).round() as i32;
    let y = b[1] + ((f64::from(b[3]) - dh) / 2.0).round() as i32;
    ([left, top, vw, vh], [x, y, dw as i32, dh as i32])
}

/// How large the pictures are drawn, and where that is going.
struct Zoom {
    /// Fitted: the scale follows the box, whatever its size.
    fit: bool,
    /// Screen pixels to one of the first picture's, as drawn now; and as
    /// it is going to be.
    scale: f64,
    target: f64,
    /// The point of the picture held under a point of the screen (in the
    /// first box's terms) while the scale moves.
    anchor: Option<((f64, f64), (f64, f64))>,
    /// The middle the view glides to.
    glide: Option<(f64, f64)>,
    last: Instant,
    /// Until when the zoom is told, with the UI hidden.
    told: Option<Instant>,
}

impl Zoom {
    fn fitted() -> Zoom {
        Zoom { fit: true, scale: 1.0, target: 1.0, anchor: None, glide: None, last: Instant::now(), told: None }
    }

    fn moving(&self) -> bool {
        self.anchor.is_some() || self.glide.is_some() || (!self.fit && self.scale != self.target)
    }
}

/// A picture drawn back into one to save.
fn image_of(frame: &Frame) -> RgbImage {
    let bytes: Vec<u8> = frame.pixels.iter().flat_map(|p| [(p >> 16) as u8, (p >> 8) as u8, *p as u8]).collect();
    RgbImage::from_raw(frame.width, frame.height, bytes).unwrap_or_else(|| RgbImage::new(frame.width, frame.height))
}

/// What a file is, as the numbers set them side by side.
#[derive(Clone, Debug, Default)]
pub struct Facts {
    pub format: String,
    pub bytes: u64,
    /// A JPEG's quality, as its tables give it away.
    pub quality: Option<u32>,
    /// How a JPEG keeps its color: 4:4:4, 4:2:0 and so on.
    pub chroma: Option<&'static str>,
    pub profile: Option<String>,
}

fn facts(path: &Path) -> Facts {
    let ext = path.extension().map(|ext| ext.to_string_lossy().to_uppercase()).unwrap_or_default();
    let mut facts = Facts { format: ext, ..Facts::default() };
    // Read once, here or over the web: its size, what it is, and for a
    // JPEG its tables.
    let Ok(bytes) = files::read(path) else { return facts };
    facts.bytes = bytes.len() as u64;
    if let Ok(picture) = crate::picmeta::from_bytes(path, &bytes) {
        facts.format = picture.format.unwrap_or(facts.format);
        facts.profile = picture.icc.map(|(name, _)| name);
    }
    if facts.format == "JPG" {
        facts.format = "JPEG".into();
    }
    if facts.format == "JPEG" {
        (facts.quality, facts.chroma) = jpeg_facts(&bytes[..bytes.len().min(1 << 18)]);
    }
    facts
}

/// The IJG luminance table that quality 50 stands for.
const LUMA: [u32; 64] = [
    16, 11, 10, 16, 24, 40, 51, 61, 12, 12, 14, 19, 26, 58, 60, 55, 14, 13, 16, 24, 40, 57, 69, 56, 14, 17, 22, 29, 51, 87, 80, 62, 18, 22, 37, 56, 68,
    109, 103, 77, 24, 35, 55, 64, 81, 104, 113, 92, 49, 64, 78, 87, 103, 121, 120, 101, 72, 92, 95, 98, 112, 100, 103, 99,
];

/// A JPEG's quality, from how its luminance table is scaled against the
/// IJG one, and how its color is subsampled, from the start of the file.
pub fn jpeg_facts(bytes: &[u8]) -> (Option<u32>, Option<&'static str>) {
    if !bytes.starts_with(&[0xFF, 0xD8]) {
        return (None, None);
    }
    let (mut quality, mut chroma) = (None, None);
    let mut at = 2;
    while at + 4 <= bytes.len() {
        if bytes[at] != 0xFF {
            break;
        }
        let marker = bytes[at + 1];
        if marker == 0xFF {
            at += 1;
            continue;
        }
        let len = usize::from(u16::from_be_bytes([bytes[at + 2], bytes[at + 3]]));
        let Some(body) = bytes.get(at + 4..at + 2 + len) else { break };
        match marker {
            0xDB => {
                let mut p = 0;
                while p < body.len() {
                    let (wide, table) = (body[p] >> 4 != 0, body[p] & 15);
                    p += 1;
                    let n = if wide { 128 } else { 64 };
                    let Some(values) = body.get(p..p + n) else { break };
                    if table == 0 && quality.is_none() {
                        let sum: u32 = if wide { values.chunks_exact(2).map(|v| u32::from(u16::from_be_bytes([v[0], v[1]]))).sum() } else { values.iter().map(|v| u32::from(*v)).sum() };
                        let scale = f64::from(sum) * 100.0 / f64::from(LUMA.iter().sum::<u32>());
                        let q = if scale <= 100.0 { (200.0 - scale) / 2.0 } else { 5000.0 / scale };
                        quality = Some(q.round().clamp(1.0, 100.0) as u32);
                    }
                    p += n;
                }
            }
            0xC0..=0xCF if !matches!(marker, 0xC4 | 0xC8 | 0xCC) => {
                chroma = match body.get(5) {
                    Some(1) => Some("gray"),
                    Some(3) if body.len() >= 11 => {
                        let (luma, color) = (body[7], body[10]);
                        let (h, v) = ((luma >> 4) / (color >> 4).max(1), (luma & 15) / (color & 15).max(1));
                        Some(match (h, v) {
                            (1, 1) => "4:4:4",
                            (2, 1) => "4:2:2",
                            (2, 2) => "4:2:0",
                            (4, 1) => "4:1:1",
                            (1, 2) => "4:4:0",
                            _ => "other",
                        })
                    }
                    _ => None,
                };
            }
            0xDA => break,
            _ => {}
        }
        at += 2 + len;
    }
    (quality, chroma)
}

/// What a click or a press is on.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Hit {
    Mode(Mode),
    Swap,
    Zoom,
    /// The numbers at the side, shown or put away.
    Numbers,
    Close,
    Lock,
    Speed(u64),
    Pause,
    Onion([i32; 2]),
    Amp(u32),
    Gray(bool),
    Hot(usize),
    Copy,
    Save,
    /// One of the two, by its name at the top: its menu.
    File(usize),
}

/// Whether the numbers show at the side: as the last Compare left them.
fn numbers_kept() -> bool {
    let file = crate::positions::state_dir().map(|dir| dir.join("compare"));
    let said = file.and_then(|file| std::fs::read_to_string(file).ok()).unwrap_or_default();
    !said.lines().any(|line| line.trim() == "numbers=no")
}

/// Kept for the next Compare, in this run or another.
fn keep_numbers(shown: bool) {
    let Some(file) = crate::positions::state_dir().map(|dir| dir.join("compare")) else { return };
    if let Some(dir) = file.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let _ = std::fs::write(file, if shown { "numbers=yes\n" } else { "numbers=no\n" });
}

/// The button held down on the pictures: a pan when it moves, a look
/// closer when it does not; or on the fade's slider.
#[derive(Clone, Copy)]
enum Press {
    Picture { from: (f64, f64), center: (f64, f64), moved: bool },
    Slider([i32; 2]),
}

/// A part of a picture, fitted to a size and kept, so that moving the
/// pointer does not cut and scale the whole picture again.
struct Layer {
    which: u32,
    shown: [i64; 4],
    size: (i32, i32),
    frame: Arc<Frame>,
}

pub struct Compare {
    ticket: u64,
    /// The two, the first on the left of the divider.
    ids: [usize; 2],
    bytes: [u64; 2],
    facts: Option<[Facts; 2]>,
    /// The two as they are drawn, made once on another thread.
    images: Option<[Arc<Mips>; 2]>,
    failed: Option<String>,
    /// How near the smaller file is to the larger, taken for the original,
    /// once worked out; `None` within when they are not of a size. The
    /// larger, by id.
    score: Option<Option<f64>>,
    original: usize,
    stats: Option<Arc<Stats>>,
    /// Pictures of the difference, by how they were made: amplified, gray.
    differences: Vec<((u32, bool), Arc<Mips>)>,
    making: Option<(u32, bool)>,
    pub mode: Mode,
    /// Where the divider is across the picture, 0 to 1.
    split: f64,
    locked: bool,
    /// Flickering: the one shown, and when the other takes its turn.
    pub flicker: Option<(usize, Instant)>,
    speed: u64,
    paused: bool,
    /// Space held: the first alone.
    holding: bool,
    /// How much of the second shows over the first, in the fade: 0 to 100.
    onion: u32,
    amp: u32,
    gray: bool,
    zoom: Zoom,
    center: (f64, f64),
    /// Tab pressed: the two the other way round from how they were read.
    swapped: bool,
    show_hot: bool,
    hot: Option<usize>,
    /// Everything about the pictures shown; `u` takes it away.
    chrome: bool,
    /// The numbers, at the side.
    numbers: bool,
    press: Option<Press>,
    drawn: Vec<(Hit, [i32; 4])>,
    /// Where the pictures were drawn, for clicks: the box, and in it the
    /// part of the first picture shown and where.
    place: [i32; 4],
    /// Each box a picture is drawn in, the part of the first picture
    /// shown there and where.
    views: Vec<([i32; 4], [f64; 4], [i32; 4])>,
    layers: RefCell<Vec<Layer>>,
}

impl Compare {
    fn same_size(&self) -> bool {
        self.images.as_ref().is_some_and(|[a, b]| (a.width, a.height) == (b.width, b.height))
    }

    fn set_mode(&mut self, mode: Mode) {
        self.mode = mode;
        self.flicker = (mode == Mode::Flicker).then(|| (0, Instant::now() + Duration::from_millis(self.speed)));
        self.paused = false;
    }

    /// The part of a picture shown, drawn `size` large: made once, then
    /// kept for as long as the view does not change.
    fn layer(&self, which: u32, source: &Mips, shown: [f64; 4], size: (i32, i32)) -> Option<Arc<Frame>> {
        let key = shown.map(|v| (v * 1000.0).round() as i64);
        let mut layers = self.layers.borrow_mut();
        if let Some(layer) = layers.iter().find(|l| l.which == which && l.shown == key && l.size == size) {
            return Some(layer.frame.clone());
        }
        let (w, h) = size;
        if w <= 0 || h <= 0 || source.width == 0 || source.height == 0 {
            return None;
        }
        let pixels = sample(source, shown, size);
        let frame = Arc::new(Frame::still(w as u32, h as u32, (w as u32, h as u32), pixels));
        // Two pictures in two places at most, and the difference.
        if layers.len() >= 6 {
            layers.remove(0);
        }
        layers.push(Layer { which, shown: key, size, frame: frame.clone() });
        Some(frame)
    }

    /// The first picture's size, in its pixels.
    fn picture_size(&self) -> Option<(f64, f64)> {
        self.images.as_ref().map(|[a, _]| (f64::from(a.width), f64::from(a.height)))
    }

    /// The scale at which the whole of the first picture fits its box.
    fn fit_scale(&self) -> f64 {
        let (Some((iw, ih)), Some((b, ..))) = (self.picture_size(), self.views.first()) else { return 1.0 };
        (f64::from(b[2]) / iw).min(f64::from(b[3]) / ih).max(1e-3)
    }

    /// Screen pixels to one of the first picture's, as drawn now.
    fn scale_now(&self) -> f64 {
        if self.zoom.fit {
            self.fit_scale()
        } else {
            self.zoom.scale
        }
    }

    /// Where the zoom is going, or is.
    fn scale_wanted(&self) -> f64 {
        if self.zoom.fit {
            self.fit_scale()
        } else {
            self.zoom.target
        }
    }

    /// The point of the first picture under a point of the screen, if it is
    /// over one of the boxes; and that screen point in the first box's terms.
    fn picture_point(&self, (x, y): (f64, f64)) -> Option<((f64, f64), (f64, f64))> {
        let (iw, ih) = self.picture_size()?;
        let first = self.views.first()?.0;
        let scale = self.scale_now();
        let b = self.views.iter().map(|(b, ..)| *b).find(|b| in_rect((x, y), *b))?;
        // As it stands now, which may be ahead of the frame last drawn.
        let (shown, dest) = view_of((iw, ih), b, scale, self.center);
        let px = (shown[0] + (x - f64::from(dest[0])) / scale).clamp(0.0, iw);
        let py = (shown[1] + (y - f64::from(dest[1])) / scale).clamp(0.0, ih);
        Some(((px, py), (x - f64::from(b[0] - first[0]), y - f64::from(b[1] - first[1]))))
    }

    /// Zooms to `target`, about the point under `at` if it is over the
    /// pictures, else about the middle: gliding there, or at once.
    fn zoom_to(&mut self, target: f64, at: Option<(f64, f64)>, glide: bool) {
        let Some(&(first, ..)) = self.views.first() else { return };
        let fit = self.fit_scale();
        let target = target.clamp(fit.min(MOST_ZOOM), MOST_ZOOM.max(fit));
        let middle = (f64::from(first[0]) + f64::from(first[2]) / 2.0, f64::from(first[1]) + f64::from(first[3]) / 2.0);
        let at = at.filter(|at| self.views.iter().any(|(b, ..)| in_rect(*at, *b))).unwrap_or(middle);
        self.zoom.anchor = self.picture_point(at);
        self.zoom.scale = self.scale_now();
        self.zoom.fit = false;
        self.zoom.target = target;
        self.zoom.glide = None;
        self.zoom.last = Instant::now();
        self.zoom.told = Some(Instant::now() + ZOOM_TOLD);
        self.hot = None;
        if !glide {
            self.zoom.scale = target;
            self.hold_anchor();
            self.settle_zoom();
        }
    }

    /// Glides to show the part of the first picture around `center` (in
    /// its pixels) at `scale`.
    fn glide_to(&mut self, center: (f64, f64), scale: f64, glide: bool) {
        let Some((iw, ih)) = self.picture_size() else { return };
        self.zoom.scale = self.scale_now();
        self.zoom.fit = false;
        self.zoom.target = scale.clamp(self.fit_scale().min(MOST_ZOOM), MOST_ZOOM);
        self.zoom.anchor = None;
        self.zoom.glide = Some((center.0 / iw, center.1 / ih));
        self.zoom.last = Instant::now();
        if !glide {
            self.zoom.scale = self.zoom.target;
            self.center = self.zoom.glide.unwrap_or(self.center);
            self.settle_zoom();
        }
    }

    /// The middle of the view set so that the anchored point of the
    /// picture stays under its point of the screen at the scale now.
    fn hold_anchor(&mut self) {
        let (Some(((px, py), (sx, sy))), Some((iw, ih)), Some(&(b, ..))) = (self.zoom.anchor, self.picture_size(), self.views.first()) else { return };
        let scale = self.zoom.scale;
        // Where the picture overflows the box, its view starts at the
        // box's edge; the anchored point is that far in.
        let left = px - (sx - f64::from(b[0])) / scale;
        let top = py - (sy - f64::from(b[1])) / scale;
        self.center = ((left + f64::from(b[2]) / scale / 2.0) / iw, (top + f64::from(b[3]) / scale / 2.0) / ih);
    }

    /// The zoom arrived: fitted if it came back to the whole, and its
    /// middle brought back within the picture.
    fn settle_zoom(&mut self) {
        self.zoom.anchor = None;
        self.zoom.glide = None;
        if self.zoom.scale <= self.fit_scale() * 1.0001 {
            self.zoom.fit = true;
            self.center = (0.5, 0.5);
            return;
        }
        if let (Some(size), Some(&(b, ..))) = (self.picture_size(), self.views.first()) {
            let (shown, _) = view_of(size, b, self.zoom.scale, self.center);
            self.center = ((shown[0] + shown[2] / 2.0) / size.0, (shown[1] + shown[3] / 2.0) / size.1);
        }
    }

    /// One step of the zoom towards where it is going; whether it still
    /// moves.
    fn step_zoom(&mut self, now: Instant) -> bool {
        if !self.zoom.moving() {
            return false;
        }
        let dt = now.saturating_duration_since(self.zoom.last).as_secs_f64().min(0.1);
        self.zoom.last = now;
        let k = 1.0 - (-dt / ZOOM_EASE).exp();
        let (from, to) = (self.zoom.scale.ln(), self.zoom.target.ln());
        self.zoom.scale = if (to - from).abs() < 0.002 { self.zoom.target } else { (from + (to - from) * k).exp() };
        self.hold_anchor();
        if let Some(goal) = self.zoom.glide {
            let near = (goal.0 - self.center.0).abs() < 1e-4 && (goal.1 - self.center.1).abs() < 1e-4;
            self.center = if near { goal } else { (self.center.0 + (goal.0 - self.center.0) * k, self.center.1 + (goal.1 - self.center.1) * k) };
            if near {
                self.zoom.glide = None;
            }
        }
        if self.zoom.scale == self.zoom.target && self.zoom.glide.is_none() {
            self.settle_zoom();
            return false;
        }
        true
    }

    /// The zoom in words: "fit 64%", "250%".
    fn zoom_words(&self) -> String {
        let percent = |scale: f64| format!("{:.0}%", scale * 100.0);
        if self.zoom.fit {
            format!("fit {}", percent(self.fit_scale()))
        } else {
            percent(self.zoom.scale)
        }
    }

    /// Of the second picture, the part that matches the first's `shown`:
    /// the same share of it, should it be of another size.
    fn second_shown(&self, shown: [f64; 4]) -> [f64; 4] {
        let Some([a, b]) = &self.images else { return shown };
        let (kx, ky) = (f64::from(b.width) / f64::from(a.width), f64::from(b.height) / f64::from(a.height));
        [shown[0] * kx, shown[1] * ky, shown[2] * kx, shown[3] * ky]
    }

    fn difference_now(&self) -> Option<&Arc<Mips>> {
        self.differences.iter().find(|(look, _)| *look == (self.amp, self.gray)).map(|(_, image)| image)
    }

    /// The numbers, as words to paste somewhere.
    fn summary(&self, names: &[String; 2]) -> String {
        let mut lines = vec![format!("{} vs {}", names[0], names[1])];
        let mut first = Vec::new();
        if let Some(Some(score)) = self.score {
            first.push(format!("SSIMULACRA2 {score:.1} ({})", verdict(score)));
        }
        if let Some(stats) = &self.stats {
            first.push(if stats.psnr.is_finite() { format!("PSNR {:.1} dB", stats.psnr) } else { "identical".to_string() });
            first.push(format!("changed {:.1}%", stats.changed * 100.0));
            first.push(format!("largest Δ {}/255", stats.most));
            lines.push(first.join(" · "));
            lines.push(format!("mean Δ R {:.1} G {:.1} B {:.1}", stats.mean[0], stats.mean[1], stats.mean[2]));
        } else if !first.is_empty() {
            lines.push(first.join(" · "));
        }
        if let (Some(facts), Some(images)) = (&self.facts, &self.images) {
            let about = |which: usize| {
                let f = &facts[which];
                let pixels = f64::from(images[which].width) * f64::from(images[which].height);
                let quality = f.quality.map_or(String::new(), |q| format!(" q{q}"));
                let chroma = f.chroma.map_or(String::new(), |c| format!(" {c}"));
                format!("{}: {}{quality}{chroma}, {}, {:.2} bits/pixel", names[which], f.format, meta::human_size(f.bytes), f.bytes as f64 * 8.0 / pixels.max(1.0))
            };
            lines.push(format!("{} · {}", about(0), about(1)));
        }
        lines.join("\n")
    }
}

impl App {
    /// Compares the two marked, or the one marked and the one on view; or,
    /// with none marked, the only two pictures listed.
    pub(super) fn open_compare(&mut self) {
        self.open_compare_in(Mode::Swipe);
    }

    fn open_compare_in(&mut self, mode: Mode) {
        let here = self.list[self.focus()];
        let marked: Vec<usize> = self.list.iter().copied().filter(|id| self.marks.contains(id)).collect();
        // Two pictures listed and none marked: those two, nothing to ask.
        let pictures: Vec<usize> = self.list.iter().copied().filter(|id| !files::is_video(&self.files[*id])).collect();
        let ids = match (marked.as_slice(), pictures.as_slice()) {
            ([a, b], _) => [*a, *b],
            ([one], _) if *one != here => [*one, here],
            // None marked and the one on view carries the picture it was
            // made from (an upscale comfyx saved): the two, the original
            // first. Before the only-two-listed rule, so two upscales in
            // a folder are each compared with their own.
            ([], _) if let Some(original) = self.carried_of(here) => [original, here],
            ([], [a, b]) => [*a, *b],
            _ => return self.toast("Mark one or two pictures (x)"),
        };
        if ids.iter().any(|id| files::is_video(&self.files[*id])) {
            return self.toast("Pictures only");
        }
        self.compare_ticket += 1;
        let ticket = self.compare_ticket;
        let jobs: Vec<(PathBuf, Transform)> = ids.iter().map(|id| (self.files[*id].clone(), self.transforms.get(id).copied().unwrap_or_default())).collect();
        // The score is of one against the other: the larger file is taken
        // for the original, whichever side it is shown on.
        let bytes = ids.map(|id| std::fs::metadata(&self.files[id]).map_or(0, |meta| meta.len()));
        let first_original = bytes[0] >= bytes[1];
        let original = if first_original { ids[0] } else { ids[1] };
        let proxy = self.proxy.clone();
        // Read, decoded as they are shown, measured and scored, on another
        // thread, each told as it is ready.
        std::thread::spawn(move || {
            let (f0, f1) = rayon::join(|| facts(&jobs[0].0), || facts(&jobs[1].0));
            let found = [f0, f1];
            // Their sizes as read, a web address's too.
            let first_original = found[0].bytes >= found[1].bytes;
            let _ = proxy.send_event(Event::CompareFacts(ticket, Box::new(found)));
            let open = |(path, transform): &(PathBuf, Transform)| -> Result<RgbImage, String> {
                let image = crate::decode::open_guarded(path).map_err(|error| format!("{}: {error}", path.display()))?;
                Ok(convert::flat(&convert::turned(image, *transform)))
            };
            let (ra, rb) = rayon::join(|| open(&jobs[0]), || open(&jobs[1]));
            let images = ra.and_then(|a| Ok([a, rb?]));
            let frames = images
                .as_ref()
                .map(|[a, b]| {
                    let (ma, mb) = rayon::join(|| Arc::new(Mips::of(frame_of(a))), || Arc::new(Mips::of(frame_of(b))));
                    [ma, mb]
                })
                .map_err(Clone::clone);
            let _ = proxy.send_event(Event::CompareLoaded(ticket, frames));
            let both = images.ok();
            let Some([a, b]) = both else { return };
            if a.dimensions() == b.dimensions() {
                // The quick numbers and where they differ first; then the score.
                let stats = Stats::of(&a, &b);
                let look = (8, false);
                let image = Mips::of(difference(&stats.raw, stats.size, look.0, look.1));
                let _ = proxy.send_event(Event::CompareStats(ticket, Arc::new(stats)));
                let _ = proxy.send_event(Event::CompareDifference(ticket, look, Arc::new(image)));
            }
            let (reference, other) = if first_original { (&a, &b) } else { (&b, &a) };
            let score = (a.dimensions() == b.dimensions()).then(|| convert::score(reference, other)).flatten();
            let _ = proxy.send_event(Event::CompareScore(ticket, score));
        });
        let mut compare = Compare {
            ticket,
            ids,
            bytes,
            facts: None,
            images: None,
            failed: None,
            score: None,
            original,
            stats: None,
            differences: Vec::new(),
            making: Some((8, false)),
            mode: Mode::Swipe,
            split: 0.5,
            locked: false,
            flicker: None,
            speed: 500,
            paused: false,
            holding: false,
            onion: 50,
            amp: 8,
            gray: false,
            zoom: Zoom::fitted(),
            center: (0.5, 0.5),
            swapped: false,
            show_hot: true,
            hot: None,
            chrome: true,
            numbers: numbers_kept(),
            press: None,
            drawn: Vec::new(),
            place: [0; 4],
            views: Vec::new(),
            layers: RefCell::new(Vec::new()),
        };
        compare.set_mode(mode);
        self.compare = Some(compare);
        self.menu = None;
        self.redraw();
    }

    /// --compare: opens in Compare, in the mode asked for, when there is a
    /// pair to compare.
    /// The picture `id` carries, as a file id of its own: taken out once,
    /// to the cache, and kept off the list. None for a video, or a file
    /// that carries nothing.
    fn carried_of(&mut self, id: usize) -> Option<usize> {
        if let Some(&had) = self.carried.get(&id) {
            return had;
        }
        if files::is_video(&self.files[id]) {
            self.carried.insert(id, None);
            return None;
        }
        let Some(path) = crate::carried::extract(&self.files[id]) else {
            self.carried.insert(id, None);
            return None;
        };
        let carried = self.files.len();
        self.loader.add_file(path.clone());
        self.files.push(path);
        self.carried.insert(id, Some(carried));
        Some(carried)
    }

    /// On to the next picture (or the one before) that carries its
    /// original, and Compare on that pair, in the same mode.
    fn compare_step(&mut self, forward: bool) {
        let mode = self.compare.as_ref().map_or(Mode::Swipe, |compare| compare.mode);
        let mut at = self.focus();
        loop {
            at = match if forward { at.checked_add(1) } else { at.checked_sub(1) } {
                Some(next) if next < self.list.len() => next,
                _ => break,
            };
            let id = self.list[at];
            if self.carried_of(id).is_none() {
                continue;
            }
            match &mut self.grid {
                Some(grid) => grid.cursor = at,
                None => self.go_to(at, forward),
            }
            self.row_target = None;
            return self.open_compare_in(mode);
        }
        self.toast(if forward { "The last that carries its original" } else { "The first that carries its original" });
    }

    /// A file taken out of another for Compare, shown though not listed.
    fn is_carried(&self, id: usize) -> bool {
        self.carried.values().any(|had| *had == Some(id))
    }

    pub fn compare_on_open(&mut self, mode: Mode) -> bool {
        self.open_compare_in(mode);
        self.compare.is_some()
    }

    fn compare_of(&mut self, ticket: u64) -> Option<&mut Compare> {
        self.compare.as_mut().filter(|compare| compare.ticket == ticket)
    }

    pub(super) fn compare_loaded(&mut self, ticket: u64, images: Result<[Arc<Mips>; 2], String>) {
        let Some(compare) = self.compare_of(ticket) else { return };
        match images {
            // Read in the order they were opened in; Tab may have swapped
            // them since.
            Ok([a, b]) => compare.images = Some(if compare.swapped { [b, a] } else { [a, b] }),
            Err(error) => compare.failed = Some(error),
        }
        self.redraw();
    }

    pub(super) fn compare_facts(&mut self, ticket: u64, facts: [Facts; 2]) {
        if let Some(compare) = self.compare_of(ticket) {
            let [a, b] = facts;
            let facts = if compare.swapped { [b, a] } else { [a, b] };
            // The sizes as read: a web address has none on disk here.
            compare.bytes = [facts[0].bytes, facts[1].bytes];
            compare.original = if facts[0].bytes >= facts[1].bytes { compare.ids[0] } else { compare.ids[1] };
            compare.facts = Some(facts);
            self.redraw();
        }
    }

    pub(super) fn compare_score(&mut self, ticket: u64, score: Option<f64>) {
        if let Some(compare) = self.compare_of(ticket) {
            compare.score = Some(score);
            self.redraw();
        }
    }

    pub(super) fn compare_stats(&mut self, ticket: u64, stats: Arc<Stats>) {
        if let Some(compare) = self.compare_of(ticket) {
            compare.stats = Some(stats);
            self.redraw();
        }
    }

    pub(super) fn compare_difference(&mut self, ticket: u64, look: (u32, bool), image: Arc<Mips>) {
        let Some(compare) = self.compare_of(ticket) else { return };
        if compare.making == Some(look) {
            compare.making = None;
        }
        // The one shown and the one before: a step back is at once.
        compare.differences.retain(|(had, _)| *had != look);
        compare.differences.push((look, image));
        if compare.differences.len() > 2 {
            compare.differences.remove(0);
        }
        self.redraw();
        self.make_difference();
    }

    /// The difference as it is now asked for, made on another thread if it
    /// is not at hand.
    fn make_difference(&mut self) {
        let proxy = self.proxy.clone();
        let Some(compare) = &mut self.compare else { return };
        let look = (compare.amp, compare.gray);
        let Some(stats) = compare.stats.clone() else { return };
        if compare.difference_now().is_some() || compare.making.is_some() {
            return;
        }
        compare.making = Some(look);
        let ticket = compare.ticket;
        std::thread::spawn(move || {
            let image = Mips::of(difference(&stats.raw, stats.size, look.0, look.1));
            let _ = proxy.send_event(Event::CompareDifference(ticket, look, Arc::new(image)));
        });
    }

    pub(super) fn compare_saved(&mut self, said: Result<String, String>) {
        match said {
            Ok(words) => self.toast(words),
            Err(error) => self.toast(format!("Not saved · {error}")),
        }
    }

    /// The picture of the difference written beside the first file.
    fn save_difference(&mut self) {
        let names = self.compare.as_ref().map(|compare| compare.ids.map(|id| self.files[id].clone()));
        let Some(compare) = &self.compare else { return };
        let (Some(names), Some(image)) = (names, compare.difference_now().cloned()) else {
            return self.toast(if compare.images.is_some() && !compare.same_size() { "Different sizes · no difference" } else { "Still working…" });
        };
        let stem = |path: &PathBuf| path.file_stem().map_or_else(String::new, |stem| stem.to_string_lossy().into_owned());
        let file = format!("{}-vs-{}.difference.png", stem(&names[0]), stem(&names[1]));
        let to = names[0].parent().map_or_else(|| PathBuf::from(&file), |dir| dir.join(&file));
        if self.options.dry_run {
            return self.toast(format!("Would save {file}"));
        }
        let proxy = self.proxy.clone();
        self.toast(format!("Saving {file}…"));
        std::thread::spawn(move || {
            let said = jog_codec::save(&image_of(&image).into(), &to).map(|()| format!("Saved {file}")).map_err(|error| error.to_string());
            let _ = proxy.send_event(Event::CompareSaved(said));
        });
    }

    fn compare_names(&self) -> Option<[String; 2]> {
        Some(self.compare.as_ref()?.ids.map(|id| self.name_of(id)))
    }

    /// Glides to a hotspot, close enough that it about fills the view.
    fn go_to_hot(&mut self, index: usize) {
        let glide = self.options.animations;
        let Some(compare) = &mut self.compare else { return };
        if compare.mode == Mode::Side {
            compare.set_mode(Mode::Swipe);
        }
        let Some(stats) = compare.stats.clone() else { return };
        let Some(hot) = stats.hots.get(index) else { return };
        let Some(&(b, ..)) = compare.views.first() else { return };
        let [x, y, w, h] = hot.rect.map(f64::from);
        let scale = (f64::from(b[2]) / w).min(f64::from(b[3]) / h) * 0.85;
        compare.glide_to((x + w / 2.0, y + h / 2.0), scale.max(1.0), glide);
        compare.hot = Some(index);
        compare.show_hot = true;
        self.redraw();
    }

    /// A key with Compare up: its own first; then the app's, where it
    /// makes sense with Compare over everything; the rest said to be off.
    pub(super) fn compare_keys(&mut self, key: Key<&str>, numpad: bool, event_loop: &ActiveEventLoop) {
        if self.compare_key(key.clone()) {
            return;
        }
        let Some(command) = commands::for_key(key, self.modifiers, numpad) else { return };
        if passes_compare(&command) {
            self.execute(command, event_loop);
        } else {
            self.toast("Not in Compare  ·  a name at the top for its menu");
        }
    }

    /// Compare's own keys; whether the key was one.
    pub(super) fn compare_key(&mut self, key: Key<&str>) -> bool {
        // A picture compared with the original it carries: ← and → go on
        // to the one before or after that carries one too, compared the
        // same way, so a folder of upscales is gone through in Compare.
        if let Key::Named(named @ (NamedKey::ArrowLeft | NamedKey::ArrowRight)) = key {
            if self.compare.as_ref().is_some_and(|compare| compare.ids.iter().any(|id| self.is_carried(*id))) {
                self.compare_step(named == NamedKey::ArrowRight);
                return true;
            }
        }
        let shift = self.modifiers.shift_key();
        let (glide, mouse) = (self.options.animations, self.mouse);
        let Some(compare) = &mut self.compare else { return false };
        let hots = compare.stats.as_ref().map_or(0, |stats| stats.hots.len());
        match key {
            // With the UI away, Esc brings it back first.
            Key::Named(NamedKey::Escape) if !compare.chrome => compare.chrome = true,
            // v again, as Esc and q, back to the pictures.
            Key::Named(NamedKey::Escape) | Key::Character("q" | "v") => self.compare = None,
            Key::Character(digit @ ("1" | "2" | "3" | "4" | "5")) => {
                let at = digit.parse::<usize>().unwrap_or(1) - 1;
                compare.set_mode(Mode::ALL[at]);
            }
            // As they were before the modes: b flickers, d differs, each
            // again going back to the swipe.
            Key::Character("b") => compare.set_mode(if compare.mode == Mode::Flicker { Mode::Swipe } else { Mode::Flicker }),
            Key::Character("d") => compare.set_mode(if compare.mode == Mode::Difference { Mode::Swipe } else { Mode::Difference }),
            // The other way round: the second on the left.
            Key::Named(NamedKey::Tab) => {
                compare.ids.swap(0, 1);
                compare.bytes.swap(0, 1);
                if let Some(images) = &mut compare.images {
                    images.swap(0, 1);
                }
                if let Some(facts) = &mut compare.facts {
                    facts.swap(0, 1);
                }
                compare.swapped = !compare.swapped;
                compare.layers.borrow_mut().clear();
            }
            Key::Named(NamedKey::Space) if compare.mode == Mode::Flicker => compare.paused = !compare.paused,
            Key::Named(NamedKey::Space) => compare.holding = true,
            Key::Character("l") => compare.locked = !compare.locked,
            // Fit, 100%, 200%, 400% and back, about the pointer.
            Key::Character("z") => {
                let now = compare.scale_wanted();
                let next = if compare.zoom.fit && now < 0.995 { 1.0 } else { [1.0, 2.0, 4.0].into_iter().find(|s| *s > now * 1.01).unwrap_or(0.0) };
                compare.zoom_to(next, Some(mouse), glide);
            }
            Key::Character("0") => {
                let fit = compare.fit_scale();
                compare.zoom_to(fit, Some(mouse), glide);
            }
            Key::Character("h") => compare.show_hot = !compare.show_hot,
            Key::Character("]") | Key::Character("[") if hots > 0 => {
                let forward = key == Key::Character("]");
                let next = match compare.hot {
                    Some(at) if forward => (at + 1) % hots,
                    Some(at) => (at + hots - 1) % hots,
                    None if forward => 0,
                    None => hots - 1,
                };
                self.go_to_hot(next);
                return true;
            }
            // Less and more of whatever the mode has to set, else zoom.
            Key::Character(sign @ ("-" | "+" | "=")) => {
                let up = sign != "-";
                match compare.mode {
                    Mode::Flicker => {
                        let at = SPEEDS.iter().position(|s| *s == compare.speed).unwrap_or(1);
                        compare.speed = SPEEDS[if up { at.saturating_sub(1) } else { (at + 1).min(SPEEDS.len() - 1) }];
                    }
                    Mode::Onion => compare.onion = if up { (compare.onion + 10).min(100) } else { compare.onion.saturating_sub(10) },
                    Mode::Difference => {
                        let at = AMPS.iter().position(|a| *a == compare.amp).unwrap_or(2);
                        compare.amp = AMPS[if up { (at + 1).min(AMPS.len() - 1) } else { at.saturating_sub(1) }];
                    }
                    _ => {
                        let step = if up { ZOOM_STEP } else { 1.0 / ZOOM_STEP };
                        let target = compare.scale_wanted() * step;
                        compare.zoom_to(target, Some(mouse), glide);
                    }
                }
            }
            Key::Character("g") if compare.mode == Mode::Difference => compare.gray = !compare.gray,
            Key::Character("i") => {
                compare.numbers = !compare.numbers;
                keep_numbers(compare.numbers);
            }
            Key::Character("u") => {
                compare.chrome = !compare.chrome;
                if !compare.chrome {
                    self.redraw();
                    self.toast("u · the UI back");
                    return true;
                }
            }
            // The numbers; and as the app has them, the paths, of both.
            Key::Character(which @ ("c" | "C" | "Y")) => {
                let paths = compare.ids.map(|id| self.files[id].clone());
                let words = match which {
                    "c" => {
                        let Some(names) = self.compare_names() else { return true };
                        let Some(compare) = &self.compare else { return true };
                        compare.summary(&names)
                    }
                    "C" => paths.iter().map(|path| path.display().to_string()).collect::<Vec<_>>().join("\n"),
                    _ => crate::shellpaths::compress(&paths),
                };
                let done = ops::set_clipboard(&words);
                let said = match which {
                    "c" => "Copied the numbers",
                    "C" => "Copied both paths",
                    _ => "Copied both for the shell",
                };
                self.toast(if done { said } else { "No clipboard helper (xclip, xsel or wl-copy)" });
                return true;
            }
            Key::Character("s") => {
                self.save_difference();
                return true;
            }
            // Close up, the arrows look about: a fifth of the view a press,
            // a whole view with Shift.
            Key::Named(named @ (NamedKey::ArrowLeft | NamedKey::ArrowRight | NamedKey::ArrowUp | NamedKey::ArrowDown)) if !compare.zoom.fit => {
                if let Some(&(_, shown, _)) = compare.views.first() {
                    let share = if shift { 1.0 } else { 0.2 };
                    let (dx, dy) = (shown[2] * share, shown[3] * share);
                    // From where it is going, should a glide be under way.
                    let (iw, ih) = compare.picture_size().unwrap_or((1.0, 1.0));
                    let from = compare.zoom.glide.unwrap_or(compare.center);
                    let (mut x, mut y) = (from.0 * iw, from.1 * ih);
                    match named {
                        NamedKey::ArrowLeft => x -= dx,
                        NamedKey::ArrowRight => x += dx,
                        NamedKey::ArrowUp => y -= dy,
                        _ => y += dy,
                    }
                    let scale = compare.scale_wanted();
                    compare.glide_to((x.clamp(0.0, iw), y.clamp(0.0, ih)), scale, glide);
                }
            }
            // Fitted, the arrows have nothing to look about: kept, rather
            // than going on to another file under Compare.
            Key::Named(NamedKey::ArrowLeft | NamedKey::ArrowRight | NamedKey::ArrowUp | NamedKey::ArrowDown) => return true,
            _ => return false,
        }
        self.make_difference();
        self.redraw();
        true
    }

    /// Space let go: both again.
    pub(super) fn compare_key_up(&mut self, key: &Key<&str>) {
        if let (Some(compare), Key::Named(NamedKey::Space)) = (&mut self.compare, key) {
            if compare.holding {
                compare.holding = false;
                self.redraw();
            }
        }
    }

    pub(super) fn compare_press(&mut self, x: f64, y: f64) {
        let Some(compare) = &mut self.compare else { return };
        let hit = compare.drawn.iter().rev().find(|(_, rect)| in_rect((x, y), *rect)).map(|(hit, _)| *hit);
        match hit {
            Some(Hit::Mode(mode)) => compare.set_mode(mode),
            Some(Hit::Swap) => {
                self.compare_key(Key::Named(NamedKey::Tab));
                return;
            }
            Some(Hit::Zoom) => {
                self.compare_key(Key::Character("z"));
                return;
            }
            Some(Hit::Numbers) => {
                self.compare_key(Key::Character("i"));
                return;
            }
            Some(Hit::Close) => self.compare = None,
            Some(Hit::Lock) => compare.locked = !compare.locked,
            Some(Hit::Speed(speed)) => compare.speed = speed,
            Some(Hit::Pause) => compare.paused = !compare.paused,
            Some(Hit::Onion(track)) => {
                compare.press = Some(Press::Slider(track));
                return self.compare_motion(x, y);
            }
            Some(Hit::Amp(amp)) => compare.amp = amp,
            Some(Hit::Gray(gray)) => compare.gray = gray,
            Some(Hit::Hot(index)) => return self.go_to_hot(index),
            Some(Hit::Copy) => {
                self.compare_key(Key::Character("c"));
                return;
            }
            Some(Hit::Save) => return self.save_difference(),
            // The file's menu, under its name: what it does is to that
            // file alone.
            Some(Hit::File(which)) => {
                let id = compare.ids[which];
                let rect = compare.drawn.iter().find(|(hit, _)| *hit == Hit::File(which)).map(|(_, rect)| *rect);
                let Some(at) = self.list.iter().position(|had| *had == id) else { return };
                self.row_target = Some(at);
                let corner = rect.map_or((x as i32, y as i32), |[left, top, _, h]| (left, top + h + 4));
                // Untitled, so that it opens under the name rather than in
                // the middle of the window.
                self.menu = Some(self.build_menu(commands::COMPARE_FILE_MENU, None, corner));
                return self.redraw();
            }
            None if in_rect((x, y), compare.place) => compare.press = Some(Press::Picture { from: (x, y), center: compare.center, moved: false }),
            None => return,
        }
        self.make_difference();
        self.redraw();
    }

    /// The pointer moved: a drag pans, close up; on the slider, it fades.
    pub(super) fn compare_motion(&mut self, x: f64, y: f64) {
        let Some(compare) = &mut self.compare else { return };
        match &mut compare.press {
            Some(Press::Slider([from, to])) => {
                let share = (x - f64::from(*from)) / f64::from((*to - *from).max(1));
                compare.onion = (share.clamp(0.0, 1.0) * 100.0).round() as u32;
            }
            Some(Press::Picture { from, center, moved }) => {
                let (dx, dy) = (x - from.0, y - from.1);
                *moved |= dx.hypot(dy) > 4.0;
                let (from, center, moved) = (*from, *center, *moved);
                if moved && !compare.zoom.fit {
                    if let Some((iw, ih)) = compare.picture_size() {
                        // The picture follows the hand: no anchor nor glide
                        // of its own meanwhile.
                        let scale = compare.scale_now();
                        compare.zoom.anchor = None;
                        compare.zoom.glide = None;
                        let (dx, dy) = (x - from.0, y - from.1);
                        compare.center = (center.0 - dx / scale / iw, center.1 - dy / scale / ih);
                    }
                }
            }
            None => {}
        }
        self.redraw();
    }

    /// Let go: a press that did not move looks closer there, or back out.
    pub(super) fn compare_release(&mut self, x: f64, y: f64) {
        let glide = self.options.animations;
        let Some(compare) = &mut self.compare else { return };
        let press = compare.press.take();
        match press {
            // A click looks closer there, or goes back to the whole.
            Some(Press::Picture { moved: false, .. }) => {
                let fit = compare.fit_scale();
                let target = if compare.zoom.fit { if fit < 1.0 { 1.0 } else { fit * 2.0 } } else { fit };
                compare.zoom_to(target, Some((x, y)), glide);
            }
            // A drag let go: its middle brought back within the picture.
            Some(Press::Picture { moved: true, .. }) if !compare.zoom.moving() => compare.settle_zoom(),
            _ => {}
        }
        self.redraw();
    }

    /// The wheel zooms smoothly about the pointer: each notch a quarter
    /// larger or smaller, a touchpad's scroll by as much as it moved, and
    /// notches that come quickly adding up.
    pub(super) fn compare_wheel(&mut self, lines: f64) {
        let (glide, mouse) = (self.options.animations, self.mouse);
        let Some(compare) = &mut self.compare else { return };
        if compare.images.is_none() {
            return;
        }
        let target = compare.scale_wanted() * ZOOM_STEP.powf(lines);
        compare.zoom_to(target, Some(mouse), glide);
        self.redraw();
    }

    pub(super) fn draw_compare(&mut self, canvas: &mut Canvas, text: &mut Text, px: u32) {
        let Some(mut compare) = self.compare.take() else { return };
        // One of the two trashed, deleted or taken off the list from its
        // menu: nothing left to compare it with.
        if compare.ids.iter().any(|id| !self.list.contains(id) && !self.is_carried(*id)) {
            return self.redraw();
        }
        let names = compare.ids.map(|id| self.name_of(id));
        self.paint_compare(&mut compare, &names, canvas, text, px);
        // The app's toasts are drawn before, under Compare: its own, and
        // any other, told over it, below its bar.
        if let Some((message, until)) = &self.toast {
            if *until > Instant::now() {
                let pad = px as i32;
                let line = Text::line_height(px);
                let w = text.width(message, px) + pad * 2;
                let h = line + pad * 2 / 3;
                let top = if compare.chrome { line + pad * 3 / 2 + pad } else { pad };
                let x = canvas.width - w - pad;
                draw::panel(canvas, x, top, w, h, h / 2);
                text.draw(canvas, x + pad, top + pad / 3, px, TEXT_COLOR, message);
            }
        }
        self.compare = Some(compare);
    }

    fn paint_compare(&self, compare: &mut Compare, names: &[String; 2], canvas: &mut Canvas, text: &mut Text, px: u32) {
        let mouse = self.mouse;
        let pad = px as i32;
        let line = Text::line_height(px);
        let small = (px * 11 / 12).max(12);
        let small_line = Text::line_height(small);
        let mut drawn: Vec<(Hit, [i32; 4])> = Vec::new();
        ui::fill_all(canvas.all(), STAGE_COLOR);

        // With the UI away, the pictures have the whole window.
        if !compare.chrome {
            let place = [0, 0, canvas.width, canvas.height];
            draw_pictures(compare, names, canvas, text, px, place, mouse, false);
            compare.drawn = drawn;
            return;
        }

        let bar_h = line + pad * 3 / 2;
        let foot_h = small_line + pad;
        let side_w = if compare.numbers && canvas.width >= pad * 56 { (pad * 25).min(canvas.width / 3) } else { 0 };
        let stage = [0, bar_h, canvas.width - side_w, canvas.height - bar_h - foot_h];

        // What this mode has to set, over the pictures.
        let tools_h = line + pad;
        let tools = compare_tools(compare);
        let tools_w: i32 = tools.iter().map(|item| item.width(text, px)).sum::<i32>() + pad / 2 * (tools.len() as i32 - 1).max(0);
        let mut x = stage[0] + (stage[2] - tools_w) / 2;
        let ty = stage[1] + pad / 2;
        for item in &tools {
            x += item.draw(canvas, text, px, x, ty, tools_h - pad / 2, mouse, &mut drawn) + pad / 2;
        }

        let place = [stage[0] + pad, stage[1] + tools_h + pad / 2, stage[2] - 2 * pad, stage[3] - tools_h - pad];
        draw_pictures(compare, names, canvas, text, px, place, mouse, true);

        if side_w > 0 {
            self.draw_numbers(compare, names, canvas, text, px, [canvas.width - side_w, bar_h, side_w, stage[3]], mouse, &mut drawn);
        }
        self.draw_compare_bar(compare, names, canvas, text, px, bar_h, mouse, &mut drawn);

        // The keys, and where the pointer is in the picture.
        let fy = canvas.height - foot_h;
        canvas.fill(0, fy, canvas.width, foot_h, MENU_COLOR);
        canvas.fill(0, fy, canvas.width, 1, MENU_EDGE_COLOR);
        let for_mode = match compare.mode {
            Mode::Swipe => "l hold the line",
            Mode::Side => "drag pan",
            Mode::Flicker => "Space pause  ·  - + speed",
            Mode::Onion => "- + fade",
            Mode::Difference => "- + amplify  ·  g gray  ·  s save",
        };
        let hold = if compare.mode == Mode::Flicker { "" } else { "Space hold the first  ·  " };
        let step = if compare.ids.iter().any(|id| self.is_carried(*id)) { "← → next  ·  " } else { "" };
        let keys = format!("{step}1–5 mode  ·  {for_mode}  ·  Tab swap  ·  {hold}click look closer  ·  z zoom  ·  h [ ] hotspots  ·  i numbers  ·  u hide all  ·  c copy  ·  Esc close");
        text.draw(canvas, pad, fy + (foot_h - small_line) / 2, small, DIM_TEXT_COLOR, &keys);
        let zoom = compare.zoom_words();
        let at = compare.views.iter().find(|(_, _, dest)| in_rect(mouse, *dest)).map(|(_, shown, dest)| {
            let x = shown[0] + (mouse.0 - f64::from(dest[0])) / f64::from(dest[2].max(1)) * shown[2];
            let y = shown[1] + (mouse.1 - f64::from(dest[1])) / f64::from(dest[3].max(1)) * shown[3];
            format!("{}, {}  ·  ", x as u32, y as u32)
        });
        let status = format!("{}{zoom}", at.unwrap_or_default());
        let sw = text.width(&status, small);
        let keys_w = text.width(&keys, small);
        if keys_w + sw + 3 * pad < canvas.width {
            canvas.fill(canvas.width - sw - 2 * pad, fy + 1, sw + 2 * pad, foot_h - 1, MENU_COLOR);
            text.draw(canvas, canvas.width - pad - sw, fy + (foot_h - small_line) / 2, small, HEAD_COLOR, &status);
        }
        compare.drawn = drawn;
    }

    /// The bar along the top: the two, a way to swap them, the modes, the
    /// zoom and a way out.
    #[allow(clippy::too_many_arguments)]
    fn draw_compare_bar(&self, compare: &Compare, names: &[String; 2], canvas: &mut Canvas, text: &mut Text, px: u32, bar_h: i32, mouse: (f64, f64), drawn: &mut Vec<(Hit, [i32; 4])>) {
        let pad = px as i32;
        let line = Text::line_height(px);
        let small = (px * 11 / 12).max(12);
        canvas.fill(0, 0, canvas.width, bar_h, MENU_COLOR);
        canvas.fill(0, bar_h - 1, canvas.width, 1, MENU_EDGE_COLOR);
        let pill_h = line + pad / 3;
        let py = (bar_h - pill_h) / 2;

        // From the right: close, zoom, the modes.
        let close = pill_h;
        let mut right = canvas.width - pad - close;
        let place = Button { x: right, y: py, width: close, height: close, command: Command::Compare };
        draw::round_button(canvas, text, &place, commands::icons::X, px, in_rect(mouse, [right, py, close, close]), false, false);
        drawn.push((Hit::Close, [right, py, close, close]));
        let zoom = if compare.zoom.fit { "Fit".to_string() } else { compare.zoom_words() };
        let item = Item::Pill { words: zoom, key: "z", on: !compare.zoom.fit, hit: Hit::Zoom };
        right -= pad / 2 + item.width(text, px);
        item.draw(canvas, text, px, right, py, pill_h, mouse, drawn);
        let item = Item::Pill { words: "Numbers".to_string(), key: "i", on: compare.numbers, hit: Hit::Numbers };
        right -= pad / 3 + item.width(text, px);
        item.draw(canvas, text, px, right, py, pill_h, mouse, drawn);
        right -= pad;
        canvas.fill(right, py + pad / 4, 1, pill_h - pad / 2, MENU_EDGE_COLOR);
        let modes: Vec<Item> = Mode::ALL
            .iter()
            .enumerate()
            .map(|(at, mode)| Item::Pill { words: mode.name().to_string(), key: ["1", "2", "3", "4", "5"][at], on: compare.mode == *mode, hit: Hit::Mode(*mode) })
            .collect();
        let modes_w: i32 = modes.iter().map(|item| item.width(text, px) + pad / 3).sum();
        let mut x = right - pad - modes_w;
        let modes_left = x;
        for item in &modes {
            x += item.draw(canvas, text, px, x, py, pill_h, mouse, drawn) + pad / 3;
        }

        // From the left: what this is, then the two.
        let mut x = pad;
        let title = format!("{}  Compare", commands::icons::EYE);
        text.draw_strong(canvas, x, (bar_h - line) / 2, px, TEXT_COLOR, &title);
        x += text.width_strong(&title, px) + pad * 3 / 2;
        let images = compare.images.as_ref();
        let meta = |which: usize| -> String {
            let facts = compare.facts.as_ref().map(|facts| &facts[which]);
            let format = facts.map_or(String::new(), |f| match f.quality {
                Some(q) => format!("{} q{q}", f.format),
                None => f.format.clone(),
            });
            let dims = images.map_or(String::new(), |images| format!("{}×{}", images[which].width, images[which].height));
            [format, dims, meta::human_size(compare.bytes[which])].into_iter().filter(|part| !part.is_empty()).collect::<Vec<_>>().join(" · ")
        };
        let change = (compare.bytes[1] as f64 / compare.bytes[0].max(1) as f64 - 1.0) * 100.0;
        let change_words = if change.abs() < 0.5 { "same size".to_string() } else { format!("{change:+.0}%").replace('-', "−") };
        let change_color = if change.abs() < 0.5 { DIM_TEXT_COLOR } else if change > 0.0 { MARK_COLOR } else { KEPT_COLOR };
        // The two of a width, side by side: as wide as the wider needs, and
        // no wider than half the room left of the modes. Short of room, the
        // details go first, then the name is cut in the middle.
        let badge = line - pad / 4;
        let around = pad / 3 + badge + pad / 2 + pad * 2 / 3;
        let gap = pad * 2 / 3;
        let change_w = text.width(&change_words, small) + pad * 3 / 4;
        let natural = |which: usize, text: &mut Text| around + text.width_strong(&names[which], px) + gap + text.width(&meta(which), small) + if which == 1 { change_w } else { 0 };
        let room = ((modes_left - pad - x - pill_h - pad) / 2).max(pad * 6);
        let chip_w = natural(0, text).max(natural(1, text)).min(room);
        let chip = |canvas: &mut Canvas, text: &mut Text, x: i32, which: usize, drawn: &mut Vec<(Hit, [i32; 4])>| {
            let hovered = in_rect(mouse, [x, py, chip_w, pill_h]);
            canvas.round_fill(x, py, chip_w, pill_h, pad / 2, if hovered { PLACEHOLDER_COLOR } else { 0x16171B }, 256);
            canvas.round_outline(x, py, chip_w, pill_h, pad / 2, 1, if hovered { KEY_EDGE_COLOR } else { MENU_EDGE_COLOR });
            drawn.push((Hit::File(which), [x, py, chip_w, pill_h]));
            let bx = x + pad / 3;
            canvas.round_fill(bx, py + (pill_h - badge) / 2, badge, badge, pad / 3, if which == 0 { accent() } else { SECOND_COLOR }, 256);
            let letter = if which == 0 { "A" } else { "B" };
            let lw = text.width_strong(letter, small);
            text.draw_strong(canvas, bx + (badge - lw) / 2, py + (pill_h - Text::line_height(small)) / 2, small, 0xFFFFFF, letter);
            // What fits: the name, then its details, then the change.
            let inner = chip_w - around;
            let extra = if which == 1 { change_w } else { 0 };
            let name_w = text.width_strong(&names[which], px);
            let meta_words = meta(which);
            let (show_meta, show_change) = match name_w + gap + text.width(&meta_words, small) + extra <= inner {
                true => (true, which == 1),
                false => (false, which == 1 && name_w + gap + extra <= inner),
            };
            let name_room = inner - if show_change { gap + extra } else { 0 };
            let name = middle_cut(&names[which], name_room, &mut |words| text.width_strong(words, px));
            let mut tx = bx + badge + pad / 2;
            text.draw_strong(canvas, tx, py + (pill_h - line) / 2, px, TEXT_COLOR, &name);
            tx += text.width_strong(&name, px) + gap;
            let sy = py + (pill_h - Text::line_height(small)) / 2;
            if show_meta {
                text.draw(canvas, tx, sy, small, DIM_TEXT_COLOR, &meta_words);
                tx += text.width(&meta_words, small) + pad * 3 / 4;
            }
            if show_change {
                text.draw(canvas, tx, sy, small, change_color, &change_words);
            }
        };
        chip(canvas, text, x, 0, drawn);
        x += chip_w + pad / 2;
        let place = Button { x, y: py, width: pill_h, height: pill_h, command: Command::Compare };
        draw::round_button(canvas, text, &place, commands::icons::REPLACE, px, in_rect(mouse, [x, py, pill_h, pill_h]), false, false);
        drawn.push((Hit::Swap, [x, py, pill_h, pill_h]));
        x += pill_h + pad / 2;
        chip(canvas, text, x, 1, drawn);
    }
}

/// What the mode has to set, as a row of words and buttons.
fn compare_tools(compare: &Compare) -> Vec<Item> {
    {
        let words = |words: &str| Item::Words(words.to_string(), DIM_TEXT_COLOR);
        let dot = || Item::Words("·".to_string(), FAINT_TEXT_COLOR);
        match compare.mode {
            Mode::Swipe => vec![words("Move across the picture: the line follows"), dot(), Item::Pill { words: "Hold the line".into(), key: "l", on: compare.locked, hit: Hit::Lock }],
            Mode::Side => vec![words("Side by side  ·  zoom and pan move both")],
            Mode::Flicker => {
                let mut row = vec![words("Every")];
                for speed in SPEEDS {
                    let label = if speed >= 1000 { format!("{} s", speed / 1000) } else { format!("{speed} ms") };
                    row.push(Item::Pill { words: label, key: "", on: compare.speed == speed, hit: Hit::Speed(speed) });
                }
                let side = compare.flicker.map_or(0, |(side, _)| side);
                row.extend([dot(), words("now"), Item::Badge(side), Item::Pill { words: if compare.paused { "Paused".into() } else { "Pause".into() }, key: "Space", on: compare.paused, hit: Hit::Pause }]);
                row
            }
            Mode::Onion => vec![Item::Badge(0), Item::Slider(compare.onion), Item::Badge(1), Item::Words(format!("{}%", compare.onion), TEXT_COLOR)],
            Mode::Difference if compare.images.is_some() && !compare.same_size() => vec![words("Different sizes  ·  no difference to show")],
            Mode::Difference => {
                let mut row = vec![words("Amplify")];
                for amp in AMPS {
                    row.push(Item::Pill { words: format!("×{amp}"), key: "", on: compare.amp == amp, hit: Hit::Amp(amp) });
                }
                row.push(dot());
                row.push(Item::Pill { words: "Heat".into(), key: "", on: !compare.gray, hit: Hit::Gray(false) });
                row.push(Item::Pill { words: "Gray".into(), key: "g", on: compare.gray, hit: Hit::Gray(true) });
                row
            }
        }
    }
}

impl App {
    /// The numbers, set out as Inspect sets out its own.
    #[allow(clippy::too_many_arguments)]
    fn draw_numbers(&self, compare: &Compare, names: &[String; 2], canvas: &mut Canvas, text: &mut Text, px: u32, [left, top, width, height]: [i32; 4], mouse: (f64, f64), drawn: &mut Vec<(Hit, [i32; 4])>) {
        let pad = px as i32;
        let line = Text::line_height(px);
        let small = (px * 11 / 12).max(12);
        let tiny = (px * 3 / 4).max(10);
        let small_line = Text::line_height(small);
        let tiny_line = Text::line_height(tiny);
        canvas.fill(left, top, width, height, WELL);
        canvas.fill(left, top, 1, height, MENU_EDGE_COLOR);
        let x = left + pad * 5 / 4;
        let w = width - pad * 5 / 2;
        let mut y = top + pad;

        // How near, as a number and on the scale.
        text.draw(canvas, x, y, tiny, DIM_TEXT_COLOR, "SSIMULACRA2");
        y += tiny_line + pad / 4;
        let big = px * 2;
        let (number, word, color) = match (&compare.score, compare.images.as_ref()) {
            (Some(Some(score)), _) => (format!("{score:.1}"), verdict(*score).to_string(), verdict_color(*score)),
            (_, Some(_)) if !compare.same_size() => ("—".to_string(), "different sizes".to_string(), DIM_TEXT_COLOR),
            (Some(None), _) => ("—".to_string(), "no score".to_string(), DIM_TEXT_COLOR),
            _ => ("…".to_string(), "scoring".to_string(), DIM_TEXT_COLOR),
        };
        text.draw_strong(canvas, x, y, big, TEXT_COLOR, &number);
        let nw = text.width_strong(&number, big);
        let ww = text.width(&word, small) + pad;
        let wy = y + Text::line_height(big) - small_line - pad / 2;
        canvas.round_fill(x + nw + pad * 2 / 3, wy - pad / 6, ww, small_line + pad / 3, (small_line + pad / 3) / 2, color, 46);
        text.draw(canvas, x + nw + pad * 2 / 3 + pad / 2, wy, small, color, &word);
        y += Text::line_height(big);
        let (original, other) = if compare.original == compare.ids[0] { (&names[0], &names[1]) } else { (&names[1], &names[0]) };
        text.draw(canvas, x, y, small, DIM_TEXT_COLOR, &format!("{other} against {original}"));
        y += small_line + pad * 2 / 3;
        // The scale: poor to 50, visible loss to 70, good, very good, and
        // visually lossless from 90.
        let thick = (pad / 3).max(4);
        let bands = [(0.0, 50.0, 0x3A3C43), (50.0, 70.0, 0x4A4D55), (70.0, 80.0, 0x5F6B9E), (80.0, 90.0, 0x4E6BD0), (90.0, 100.0, accent())];
        for (from, to, band) in bands {
            let bx = x + (f64::from(w) * from / 100.0) as i32;
            let bw = (f64::from(w) * (to - from) / 100.0) as i32 - 2;
            canvas.fill(bx, y, bw, thick, band);
        }
        if let Some(Some(score)) = compare.score {
            let mx = x + (f64::from(w) * score.clamp(0.0, 100.0) / 100.0) as i32;
            canvas.round_fill(mx - 2, y - thick, 4, thick * 3, 2, color, 256);
        }
        y += thick + pad / 3;
        for tick in [50, 70, 80, 90] {
            let words = tick.to_string();
            let tx = x + w * tick / 100 - text.width(&words, tiny) / 2;
            text.draw(canvas, tx, y, tiny, FAINT_TEXT_COLOR, &words);
        }
        y += tiny_line + pad / 2;

        let label_w = pad * 6;
        let row = |canvas: &mut Canvas, text: &mut Text, y: &mut i32, label: &str, value: &str, note: &str| {
            text.draw(canvas, x, *y, px, DIM_TEXT_COLOR, label);
            text.draw(canvas, x + label_w, *y, px, TEXT_COLOR, value);
            if !note.is_empty() {
                let vw = text.width(value, px);
                text.draw(canvas, x + label_w + vw + pad / 2, *y + (line - small_line) / 2, small, FAINT_TEXT_COLOR, note);
            }
            *y += line + pad / 4;
        };

        if let Some(stats) = &compare.stats {
            y = section_head(canvas, text, px, x, y, w, "Measures");
            let psnr = if stats.psnr.is_finite() { format!("{:.1} dB", stats.psnr) } else { "identical".to_string() };
            row(canvas, text, &mut y, "PSNR", &psnr, "");
            row(canvas, text, &mut y, "Changed", &format!("{:.1}% of pixels", stats.changed * 100.0), "Δ over 2");
            row(canvas, text, &mut y, "Largest Δ", &format!("{} of 255", stats.most), "");
            text.draw(canvas, x, y, px, DIM_TEXT_COLOR, "Mean Δ");
            let top_mean = stats.mean.iter().copied().fold(0.0001, f64::max);
            for (c, (name, ink)) in [("R", 0xE5484D), ("G", 0x30A46C), ("B", 0x3E63DD)].into_iter().enumerate() {
                let ry = y + c as i32 * (small_line + pad / 6);
                let bx = x + label_w;
                text.draw(canvas, bx, ry, small, DIM_TEXT_COLOR, name);
                let value = format!("{:.1}", stats.mean[c]);
                let vw = text.width(&value, small);
                let track = w - label_w - pad - vw - pad / 2;
                let ty = ry + small_line / 2 - 2;
                canvas.round_fill(bx + pad, ty, track, 4, 2, 0x2A2C33, 256);
                canvas.round_fill(bx + pad, ty, ((f64::from(track) * stats.mean[c] / top_mean) as i32).max(4), 4, 2, ink, 256);
                text.draw(canvas, x + w - vw, ry, small, TEXT_COLOR, &value);
            }
            y += 3 * (small_line + pad / 6) + pad / 4;

            // How much each pixel moved, as bars: what is noise in gray,
            // what counts as changed in amber.
            y += pad / 2;
            y = section_head(canvas, text, px, x, y, w, "How much each pixel moved");
            let chart_h = pad * 4;
            let gap = (pad / 3).max(3);
            let bar_w = (w - gap * 7) / 8;
            let top_share = stats.hist.iter().copied().fold(0.0001, f64::max);
            for (at, share) in stats.hist.iter().enumerate() {
                let bx = x + at as i32 * (bar_w + gap);
                let bh = ((share / top_share).sqrt() * f64::from(chart_h - tiny_line)).round() as i32;
                let bh = if *share > 0.0 { bh.max(2) } else { 0 };
                canvas.round_fill(bx, y + chart_h - bh, bar_w, bh, 2, if at < 2 { 0x4A4D55 } else { MARK_COLOR }, 256);
                let pct = match share * 100.0 {
                    p if p >= 10.0 => format!("{p:.0}%"),
                    p if p >= 0.1 => format!("{p:.1}%"),
                    p if p > 0.0 => "<0.1".to_string(),
                    _ => String::new(),
                };
                let pw = text.width(&pct, tiny);
                text.draw(canvas, bx + (bar_w - pw) / 2, y + chart_h - bh - tiny_line, tiny, DIM_TEXT_COLOR, &pct);
                let lw = text.width(BUCKETS[at], tiny);
                text.draw(canvas, bx + (bar_w - lw) / 2, y + chart_h + pad / 4, tiny, FAINT_TEXT_COLOR, BUCKETS[at]);
            }
            canvas.fill(x, y + chart_h, w, 1, MENU_EDGE_COLOR);
            y += chart_h + tiny_line + pad / 2;

            // Where most: a click goes there.
            if !stats.hots.is_empty() {
                y += pad / 2;
                y = section_head(canvas, text, px, x, y, w, "Hotspots");
                for (at, hot) in stats.hots.iter().enumerate() {
                    let rh = line + pad / 3;
                    let rect = [x - pad / 3, y, w + pad * 2 / 3, rh];
                    let on = compare.hot == Some(at);
                    if on || in_rect(mouse, rect) {
                        canvas.round_fill(rect[0], rect[1], rect[2], rect[3], pad / 3, 0x24262C, 256);
                    }
                    if on {
                        canvas.round_outline(rect[0], rect[1], rect[2], rect[3], pad / 3, 1, accent());
                    }
                    let badge = small_line;
                    canvas.round_fill(x, y + (rh - badge) / 2, badge, badge, pad / 4, HOT_COLOR, 256);
                    let n = (at + 1).to_string();
                    let nw = text.width_strong(&n, small);
                    text.draw_strong(canvas, x + (badge - nw) / 2, y + (rh - small_line) / 2, small, 0x161616, &n);
                    text.draw(canvas, x + badge + pad / 2, y + (rh - line) / 2, px, TEXT_COLOR, &hot.name);
                    let nw = text.width(&hot.name, px);
                    text.draw(canvas, x + badge + pad + nw, y + (rh - small_line) / 2, small, FAINT_TEXT_COLOR, &format!("{}, {}", hot.at.0, hot.at.1));
                    let mean = format!("Δ {:.1}", hot.mean);
                    let mw = text.width(&mean, small);
                    text.draw(canvas, x + w - mw, y + (rh - small_line) / 2, small, DIM_TEXT_COLOR, &mean);
                    drawn.push((Hit::Hot(at), rect));
                    y += rh + pad / 6;
                }
            }
        }

        // What each file is, side by side.
        if let (Some(facts), Some(images)) = (&compare.facts, &compare.images) {
            y += pad / 2;
            y = section_head(canvas, text, px, x, y, w, "Files");
            let col = (w - label_w) / 2;
            for which in 0..2 {
                let cx = x + label_w + which as i32 * col;
                canvas.round_fill(cx, y + small_line / 2 - 3, 7, 7, 2, if which == 0 { accent() } else { SECOND_COLOR }, 256);
                let name = clip_to(text, &names[which], small, col - pad);
                text.draw(canvas, cx + pad * 2 / 3, y, small, DIM_TEXT_COLOR, &name);
            }
            y += small_line + pad / 4;
            let pixels = |which: usize| (f64::from(images[which].width) * f64::from(images[which].height)).max(1.0);
            let rows: Vec<(&str, [String; 2])> = vec![
                ("Format", [facts[0].format.clone(), facts[1].format.clone()]),
                ("Quality", [0, 1].map(|i| facts[i].quality.map_or("—".to_string(), |q| q.to_string()))),
                ("Chroma", [0, 1].map(|i| facts[i].chroma.unwrap_or("—").to_string())),
                ("On disk", [meta::human_size(facts[0].bytes), meta::human_size(facts[1].bytes)]),
                ("Bits / pixel", [0, 1].map(|i| format!("{:.2}", facts[i].bytes as f64 * 8.0 / pixels(i)))),
                ("Size", [0, 1].map(|i| format!("{}×{}", images[i].width, images[i].height))),
                ("Profile", [0, 1].map(|i| facts[i].profile.clone().unwrap_or_else(|| "none".to_string()))),
            ];
            for (label, values) in rows {
                text.draw(canvas, x, y, small, DIM_TEXT_COLOR, label);
                let differ = values[0] != values[1];
                for (which, value) in values.iter().enumerate() {
                    let cx = x + label_w + which as i32 * col;
                    let ink = if differ { TEXT_COLOR } else { HEAD_COLOR };
                    let value = clip_to(text, value, small, col - pad / 2);
                    text.draw(canvas, cx, y, small, ink, &value);
                }
                y += small_line + pad / 4;
            }
        }

        // Ways to take the numbers away with you.
        y += pad / 2;
        let mut bx = x;
        for (words, hit) in [("Copy the numbers", Hit::Copy), ("Save the difference", Hit::Save)] {
            let item = Item::Pill { words: words.into(), key: "", on: false, hit };
            if y + line < top + height {
                bx += item.draw(canvas, text, px, bx, y, line + pad / 3, mouse, drawn) + pad / 2;
            }
        }
    }
}

/// Draws the two pictures as the mode has them into `place`, with their
/// names and the hotspots when the UI is up.
#[allow(clippy::too_many_arguments)]
fn draw_pictures(compare: &mut Compare, names: &[String; 2], canvas: &mut Canvas, text: &mut Text, px: u32, place: [i32; 4], mouse: (f64, f64), chrome: bool) {
    let pad = px as i32;
    let small = (px * 11 / 12).max(12);
    let small_line = Text::line_height(small);
    compare.place = place;
    let Some(images) = compare.images.clone() else {
        let words = compare.failed.clone().map_or("Reading…".to_string(), |error| format!("Not readable · {error}"));
        text.draw(canvas, place[0] + pad, place[1] + pad, px, DIM_TEXT_COLOR, &words);
        return;
    };
    let size = (f64::from(images[0].width), f64::from(images[0].height));
    let blit = |canvas: &mut Canvas, frame: &Frame, dest: [i32; 4]| canvas.paste_from(dest[0], dest[1], dest[2], dest[3], &frame.pixels, frame.width as i32);
    let tag = |canvas: &mut Canvas, text: &mut Text, which: usize, box_: [i32; 4], right: bool| {
        if !chrome {
            return;
        }
        let words = format!("{}  ·  {}", if which == 0 { "A" } else { "B" }, names[which]);
        let w = text.width(&words, small) + pad + pad;
        let x = if right { box_[0] + box_[2] - w - pad / 2 } else { box_[0] + pad / 2 };
        let y = box_[1] + box_[3] - small_line - pad;
        canvas.round_fill(x, y, w, small_line + pad / 2, pad / 3, 0x0C0C0C, 190);
        canvas.round_fill(x + pad / 2, y + (small_line + pad / 2) / 2 - 3, 7, 7, 2, if which == 0 { accent() } else { SECOND_COLOR }, 256);
        text.draw(canvas, x + pad + pad / 4, y + pad / 4, small, TEXT_COLOR, &words);
    };

    if compare.mode == Mode::Side {
        // Beside each other, or one over the other, whichever shows them larger.
        let gap = pad / 2;
        let across = [place[0], place[1], (place[2] - gap) / 2, place[3]];
        let down = [place[0], place[1], place[2], (place[3] - gap) / 2];
        let fit = |b: [i32; 4]| (f64::from(b[2]) / size.0).min(f64::from(b[3]) / size.1);
        let (first, second) = if fit(across) >= fit(down) {
            (across, [place[0] + across[2] + gap, place[1], across[2], place[3]])
        } else {
            (down, [place[0], place[1] + down[3] + gap, place[2], down[3]])
        };
        // The boxes first: the fitted scale is had from them.
        compare.views = vec![(first, [0.0; 4], [0; 4]), (second, [0.0; 4], [0; 4])];
        let scale = compare.scale_now();
        let (shown, dest) = view_of(size, first, scale, compare.center);
        let (_, dest2) = view_of(size, second, scale, compare.center);
        compare.views = vec![(first, shown, dest), (second, shown, dest2)];
        if let Some(frame) = compare.layer(0, &images[0], shown, (dest[2], dest[3])) {
            blit(canvas, &frame, dest);
        }
        if let Some(frame) = compare.layer(1, &images[1], compare.second_shown(shown), (dest2[2], dest2[3])) {
            blit(canvas, &frame, dest2);
        }
        if chrome {
            draw_hots(compare, canvas, text, px, shown, dest);
            draw_hots(compare, canvas, text, px, shown, dest2);
        }
        tag(canvas, text, 0, dest, false);
        tag(canvas, text, 1, dest2, false);
        return;
    }

    compare.views = vec![(place, [0.0; 4], [0; 4])];
    let (shown, dest) = view_of(size, place, compare.scale_now(), compare.center);
    compare.views = vec![(place, shown, dest)];
    let frame_size = (dest[2], dest[3]);
    let first = |compare: &Compare| compare.layer(0, &images[0], shown, frame_size);
    let second = |compare: &Compare| compare.layer(1, &images[1], compare.second_shown(shown), frame_size);
    let mut tags: Vec<(usize, bool)> = Vec::new();
    match compare.mode {
        _ if compare.holding => {
            if let Some(frame) = first(compare) {
                blit(canvas, &frame, dest);
            }
            tags.push((0, false));
        }
        Mode::Flicker => {
            let side = compare.flicker.map_or(0, |(side, _)| side);
            if let Some(frame) = if side == 0 { first(compare) } else { second(compare) } {
                blit(canvas, &frame, dest);
            }
            tags.push((side, side == 1));
        }
        Mode::Onion => {
            if let (Some(a), Some(b)) = (first(compare), second(compare)) {
                let amount = compare.onion * 256 / 100;
                // Blend directly into the canvas without allocating a full-screen temporary Vec.
                canvas.paste_from(dest[0], dest[1], dest[2], dest[3], &a.pixels, a.width as i32);
                let (cw, ch) = (canvas.width as usize, canvas.height as usize);
                let (x0, y0) = (dest[0].max(0) as usize, dest[1].max(0) as usize);
                let (x1, y1) = ((dest[0] + dest[2]).min(cw as i32).max(0) as usize, (dest[1] + dest[3]).min(ch as i32).max(0) as usize);
                let bw = b.width as usize;
                let bh = b.height as usize;
                if x0 < x1 && y0 < y1 && bw > 0 && bh > 0 {
                    let sx0 = (x0 as i32 - dest[0]).max(0) as usize;
                    let sy0 = (y0 as i32 - dest[1]).max(0) as usize;
                    let span = (x1 - x0).min(bw.saturating_sub(sx0));
                    let rows = (y1 - y0).min(bh.saturating_sub(sy0));
                    let pixels = canvas.all();
                    if span * rows >= (1 << 15) {
                        use rayon::prelude::*;
                        pixels[y0 * cw..(y0 + rows) * cw].par_chunks_exact_mut(cw).enumerate().for_each(|(dy, dst_row)| {
                            let b_row = &b.pixels[(sy0 + dy) * bw + sx0..][..span];
                            ui::mix_slice(&mut dst_row[x0..x0 + span], b_row, amount);
                        });
                    } else {
                        for dy in 0..rows {
                            let dst_row = &mut pixels[(y0 + dy) * cw + x0..][..span];
                            let b_row = &b.pixels[(sy0 + dy) * bw + sx0..][..span];
                            ui::mix_slice(dst_row, b_row, amount);
                        }
                    }
                }
            }
            tags.extend([(0, false), (1, true)]);
        }
        Mode::Difference => match compare.difference_now().cloned() {
            Some(image) => {
                let look = 2 + compare.amp * 2 + u32::from(compare.gray);
                if let Some(frame) = compare.layer(look, &image, shown, frame_size) {
                    blit(canvas, &frame, dest);
                }
            }
            None => {
                let words = if compare.same_size() { "Working out where they differ…" } else { "Different sizes  ·  no difference to show" };
                let w = text.width(words, px);
                text.draw(canvas, place[0] + (place[2] - w) / 2, place[1] + place[3] / 2, px, DIM_TEXT_COLOR, words);
            }
        },
        // The swipe: the second whole, the first laid over it left of the
        // divider, which follows the pointer unless held.
        _ => {
            if !compare.locked && in_rect(mouse, dest) {
                compare.split = ((mouse.0 - f64::from(dest[0])) / f64::from(dest[2].max(1))).clamp(0.0, 1.0);
            }
            let split = dest[0] + (compare.split * f64::from(dest[2])) as i32;
            let left_w = (split - dest[0]).clamp(0, dest[2]);
            if let Some(frame) = first(compare) {
                if left_w > 0 {
                    canvas.paste_from(dest[0], dest[1], left_w, dest[3], &frame.pixels, frame.width as i32);
                }
            }
            if let Some(frame) = second(compare) {
                let right_x = dest[0] + left_w;
                let right_w = dest[2] - left_w;
                if right_w > 0 {
                    let (cw, ch) = (canvas.width as usize, canvas.height as usize);
                    let (x0, y0) = (right_x.max(0) as usize, dest[1].max(0) as usize);
                    let (x1, y1) = ((right_x + right_w).min(cw as i32).max(0) as usize, (dest[1] + dest[3]).min(ch as i32).max(0) as usize);
                    let fw = frame.width as usize;
                    let fh = frame.height as usize;
                    if x0 < x1 && y0 < y1 && fw > 0 && fh > 0 {
                        let sx0 = (x0 as i32 - dest[0]).max(0) as usize;
                        let sy0 = (y0 as i32 - dest[1]).max(0) as usize;
                        let span = (x1 - x0).min(fw.saturating_sub(sx0));
                        let rows = (y1 - y0).min(fh.saturating_sub(sy0));
                        let pixels = canvas.all();
                        for dy in 0..rows {
                            let dst_row = &mut pixels[(y0 + dy) * cw + x0..][..span];
                            let src_row = &frame.pixels[(sy0 + dy) * fw + sx0..][..span];
                            dst_row.copy_from_slice(src_row);
                        }
                    }
                }
            }
            canvas.fill(split - 1, dest[1], 2, dest[3], TEXT_COLOR);
            if chrome {
                let knob = pad * 2;
                let ky = dest[1] + dest[3] / 2 - knob / 2;
                canvas.soft_shadow(split - knob / 2, ky, knob, knob, knob / 2, pad / 2);
                canvas.round_fill(split - knob / 2, ky, knob, knob, knob / 2, if compare.locked { accent() } else { TEXT_COLOR }, 256);
                let arrows = format!("{}{}", commands::icons::ARROW_LEFT, commands::icons::ARROW_RIGHT);
                let aw = text.width(&arrows, small);
                text.draw(canvas, split - aw / 2, ky + (knob - small_line) / 2, small, if compare.locked { on_accent() } else { 0x161616 }, &arrows);
            }
            tags.extend([(0, false), (1, true)]);
        }
    }
    if chrome {
        draw_hots(compare, canvas, text, px, shown, dest);
    }
    for (which, right) in tags {
        tag(canvas, text, which, dest, right);
    }
    if chrome && !compare.zoom.fit {
        let words = "click · whole picture";
        let w = text.width(words, small) + pad;
        canvas.round_fill(place[0] + place[2] - w - pad / 2, place[1] + pad / 2, w, small_line + pad / 2, pad / 3, 0x0C0C0C, 190);
        text.draw(canvas, place[0] + place[2] - w, place[1] + pad / 2 + pad / 4, small, HEAD_COLOR, words);
    }
    // With the UI away, the zoom told for a moment as it changes.
    if !chrome && compare.zoom.told.is_some_and(|until| until > Instant::now()) {
        let words = compare.zoom_words();
        let w = text.width(&words, small) + pad * 2;
        let h = small_line + pad * 2 / 3;
        let (x, y) = (place[0] + (place[2] - w) / 2, place[1] + place[3] - h - pad * 2);
        canvas.round_fill(x, y, w, h, h / 2, 0x0C0C0C, 200);
        text.draw(canvas, x + pad, y + pad / 3, small, TEXT_COLOR, &words);
    }
}

/// The hotspots, outlined where they are in the part shown.
fn draw_hots(compare: &Compare, canvas: &mut Canvas, text: &mut Text, px: u32, shown: [f64; 4], dest: [i32; 4]) {
    let Some(stats) = compare.stats.as_ref().filter(|_| compare.show_hot) else { return };
    let small = (px * 11 / 12).max(12);
    let small_line = Text::line_height(small);
    let (kx, ky) = (f64::from(dest[2]) / shown[2], f64::from(dest[3]) / shown[3]);
    for (at, hot) in stats.hots.iter().enumerate() {
        let [x, y, w, h] = hot.rect.map(f64::from);
        let left = (f64::from(dest[0]) + (x - shown[0]) * kx) as i32;
        let top = (f64::from(dest[1]) + (y - shown[1]) * ky) as i32;
        let right = (f64::from(dest[0]) + (x + w - shown[0]) * kx) as i32;
        let bottom = (f64::from(dest[1]) + (y + h - shown[1]) * ky) as i32;
        let (l, t) = (left.max(dest[0]), top.max(dest[1]));
        let (r, b) = (right.min(dest[0] + dest[2]), bottom.min(dest[1] + dest[3]));
        if r - l < 4 || b - t < 4 {
            continue;
        }
        let ink = if compare.hot == Some(at) { TEXT_COLOR } else { HOT_COLOR };
        canvas.fill(l, t, r - l, 2, ink);
        canvas.fill(l, b - 2, r - l, 2, ink);
        canvas.fill(l, t, 2, b - t, ink);
        canvas.fill(r - 2, t, 2, b - t, ink);
        let n = (at + 1).to_string();
        let badge = small_line;
        canvas.fill(l, t, badge, badge, ink);
        let nw = text.width_strong(&n, small);
        text.draw_strong(canvas, l + (badge - nw) / 2, t, small, 0x161616, &n);
    }
}

/// A name cut in the middle to fit `width` as `measure` measures it: more
/// of its end kept than of its start, so that the extension, and what
/// tells two versions apart, stay.
fn middle_cut(words: &str, width: i32, measure: &mut dyn FnMut(&str) -> i32) -> String {
    if measure(words) <= width {
        return words.to_string();
    }
    let chars: Vec<char> = words.chars().collect();
    for keep in (1..chars.len()).rev() {
        let tail = (keep * 3 / 5).max(1);
        let head = keep - tail;
        let cut: String = chars[..head].iter().chain(['…'].iter()).chain(chars[chars.len() - tail..].iter()).collect();
        if measure(&cut) <= width {
            return cut;
        }
    }
    "…".to_string()
}

/// A word cut short with an ellipsis to fit.
fn clip_to(text: &mut Text, words: &str, px: u32, width: i32) -> String {
    if text.width(words, px) <= width {
        return words.to_string();
    }
    let mut kept: String = words.to_string();
    while !kept.is_empty() && text.width(&format!("{kept}…"), px) > width {
        kept.pop();
    }
    format!("{kept}…")
}

/// The app's commands that go on as ever with Compare up: those about the
/// window, and what is drawn over Compare. The rest act on the file on
/// view, the list or a panel that Compare covers, and wait for it to go.
fn passes_compare(command: &Command) -> bool {
    matches!(command, Command::ToggleFullscreen | Command::SizeToImage | Command::TogglePointer | Command::ToggleHelp | Command::SaveFilelist)
}

fn verdict_color(score: f64) -> u32 {
    match score {
        s if s >= 90.0 => accent_soft(),
        s if s >= 70.0 => KEPT_COLOR,
        s if s >= 50.0 => MARK_COLOR,
        _ => 0xFFA057,
    }
}

/// One thing in a row of the bar or the tools: words, a button, a badge
/// for one of the two, the fade's slider.
enum Item {
    Words(String, u32),
    Pill { words: String, key: &'static str, on: bool, hit: Hit },
    Badge(usize),
    Slider(u32),
}

impl Item {
    fn width(&self, text: &mut Text, px: u32) -> i32 {
        let pad = px as i32;
        let small = (px * 11 / 12).max(12);
        let key_px = (px * 3 / 4).max(10);
        match self {
            Item::Words(words, _) => text.width(words, small),
            Item::Pill { words, key, .. } => text.width(words, small) + pad * 3 / 2 + if key.is_empty() { 0 } else { pad / 2 + text.width(key, key_px) },
            Item::Badge(_) => Text::line_height(small) + 2,
            Item::Slider(_) => pad * 16,
        }
    }

    /// Draws it with its left at `x`, `h` tall; returns its width.
    #[allow(clippy::too_many_arguments)]
    fn draw(&self, canvas: &mut Canvas, text: &mut Text, px: u32, x: i32, y: i32, h: i32, mouse: (f64, f64), drawn: &mut Vec<(Hit, [i32; 4])>) -> i32 {
        let pad = px as i32;
        let small = (px * 11 / 12).max(12);
        let small_line = Text::line_height(small);
        let key_px = (px * 3 / 4).max(10);
        let w = self.width(text, px);
        match self {
            Item::Words(words, color) => text.draw(canvas, x, y + (h - small_line) / 2, small, *color, words),
            Item::Pill { words, key, on, hit } => {
                let hovered = in_rect(mouse, [x, y, w, h]);
                let fill = if *on { accent() } else if hovered { PLACEHOLDER_COLOR } else { 0x181818 };
                canvas.round_fill(x, y, w, h, h / 2, fill, 256);
                if !on {
                    canvas.round_outline(x, y, w, h, h / 2, 1, if hovered { KEY_EDGE_COLOR } else { MENU_EDGE_COLOR });
                }
                text.draw(canvas, x + pad * 3 / 4, y + (h - small_line) / 2, small, if *on { on_accent() } else { TEXT_COLOR }, words);
                if !key.is_empty() {
                    let kx = x + pad * 3 / 4 + text.width(words, small) + pad / 2;
                    text.draw(canvas, kx, y + (h - Text::line_height(key_px)) / 2, key_px, if *on { row_text(true).1 } else { DIM_TEXT_COLOR }, key);
                }
                drawn.push((*hit, [x, y, w, h]));
            }
            Item::Badge(which) => {
                let b = Text::line_height(small) + 2;
                canvas.round_fill(x, y + (h - b) / 2, b, b, pad / 3, if *which == 0 { accent() } else { SECOND_COLOR }, 256);
                let letter = if *which == 0 { "A" } else { "B" };
                let lw = text.width_strong(letter, small);
                text.draw_strong(canvas, x + (b - lw) / 2, y + (h - small_line) / 2, small, 0xFFFFFF, letter);
            }
            Item::Slider(value) => {
                let thick = (pad / 4).max(3);
                let ty = y + h / 2 - thick / 2;
                let filled = w * *value as i32 / 100;
                canvas.round_fill(x, ty, w, thick, thick / 2, 0x3A3A3A, 256);
                canvas.round_fill(x, ty, filled.max(thick), thick, thick / 2, accent(), 256);
                let knob = thick * 3;
                canvas.round_fill(x + filled - knob / 2, y + h / 2 - knob / 2, knob, knob, knob / 2, TEXT_COLOR, 256);
                drawn.push((Hit::Onion([x, x + w]), [x - knob, y, w + 2 * knob, h]));
            }
        }
        w
    }
}

impl App {
    /// Compare's clock: the zoom a step further on its way, a frame at a
    /// time; the other of the two taking its turn, when flickering; the
    /// zoom's label let go. When next to wake for.
    pub(super) fn tend_compare(&mut self, now: Instant) -> Option<Instant> {
        let compare = self.compare.as_mut()?;
        let mut due: Option<Instant> = None;
        let mut redraw = false;
        if compare.step_zoom(now) {
            redraw = true;
            due = Some(now + Duration::from_millis(8));
        }
        if let Some(until) = compare.zoom.told {
            if until <= now {
                compare.zoom.told = None;
                redraw = true;
            } else {
                due = Some(due.map_or(until, |at| at.min(until)));
            }
        }
        if !compare.paused && compare.mode == Mode::Flicker {
            let speed = Duration::from_millis(compare.speed);
            if let Some((side, at)) = compare.flicker.as_mut() {
                if *at <= now {
                    *side = 1 - *side;
                    *at = now + speed;
                    redraw = true;
                }
                due = Some(due.map_or(*at, |d| d.min(*at)));
            }
        }
        if redraw {
            self.redraw();
        }
        due
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_jpeg_tells_its_quality_and_chroma() {
        let image = RgbImage::from_fn(64, 48, |x, y| image::Rgb([(x * 4) as u8, (y * 5) as u8, ((x + y) * 2) as u8]));
        for quality in [30u8, 50, 75, 90] {
            let mut bytes = Vec::new();
            image::codecs::jpeg::JpegEncoder::new_with_quality(&mut bytes, quality).encode_image(&image).unwrap();
            let (found, chroma) = jpeg_facts(&bytes);
            let found = found.unwrap();
            assert!(found.abs_diff(u32::from(quality)) <= 2, "quality {quality} read as {found}");
            assert!(chroma.is_some());
        }
        assert_eq!(jpeg_facts(b"not a jpeg"), (None, None));
    }

    #[test]
    fn stats_count_what_changed_and_where() {
        let a = RgbImage::from_pixel(80, 40, image::Rgb([100, 100, 100]));
        let mut b = a.clone();
        // A block in the top right moved by 40; a pixel elsewhere by 1.
        for y in 0..10 {
            for x in 70..80 {
                b.put_pixel(x, y, image::Rgb([140, 100, 100]));
            }
        }
        b.put_pixel(0, 39, image::Rgb([101, 100, 100]));
        let stats = Stats::of(&a, &b);
        assert_eq!(stats.most, 40);
        assert!((stats.changed - 100.0 / 3200.0).abs() < 1e-9);
        assert!((stats.hist[6] - 100.0 / 3200.0).abs() < 1e-9);
        assert!((stats.hist[1] - 1.0 / 3200.0).abs() < 1e-9);
        assert_eq!(stats.hots[0].name, "Top right");
        assert!(stats.psnr.is_finite());
        assert!(Stats::of(&a, &a).psnr.is_infinite());
    }
}
