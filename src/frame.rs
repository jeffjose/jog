use std::time::Duration;

use rayon::prelude::*;

/// A decoded image in the `0RGB` layout the window surface uses.
pub struct Frame {
    pub width: u32,
    pub height: u32,
    /// Size of the full-resolution image this was (possibly) shrunk from.
    pub native: (u32, u32),
    /// The picture, or the first picture of an animation.
    pub pixels: Vec<u32>,
    /// The further pictures of an animation, each with how long the one
    /// before it stays up. `None` for a still image.
    pub animation: Option<Animation>,
}

/// The frames of an animated image after the first, at the same size.
pub struct Animation {
    pub frames: Vec<Vec<u32>>,
    /// How long each picture shows, starting with the first in `pixels`.
    pub delays: Vec<Duration>,
}

impl Frame {
    pub fn still(width: u32, height: u32, native: (u32, u32), pixels: Vec<u32>) -> Frame {
        Frame { width, height, native, pixels, animation: None }
    }

    pub fn is_native(&self) -> bool {
        (self.width, self.height) == self.native
    }

    /// The picture at `index` of the animation, where 0 is `pixels`.
    pub fn picture(&self, index: usize) -> &[u32] {
        match (&self.animation, index) {
            (Some(animation), 1..) => animation.frames.get(index - 1).map_or(&self.pixels, Vec::as_slice),
            _ => &self.pixels,
        }
    }

    pub fn transformed(&self, t: Transform) -> Frame {
        let (w, h) = (self.width as usize, self.height as usize);
        let (ow, oh) = if t.swaps_axes() { (h, w) } else { (w, h) };
        let turn = |source: &[u32]| transform_pixels(source, w, h, t);
        let native = if t.swaps_axes() { (self.native.1, self.native.0) } else { self.native };
        let animation = self.animation.as_ref().map(|animation| Animation {
            frames: animation.frames.iter().map(|frame| turn(frame)).collect(),
            delays: animation.delays.clone(),
        });
        Frame { width: ow as u32, height: oh as u32, native, pixels: turn(&self.pixels), animation }
    }
}

/// Applies one of the 8 dihedral transforms to a `w x h` pixel buffer using
/// specialized contiguous row loops for 0°/180°/flips and L1-cache-tiled
/// 32x32 transposition for 90°/270° turns, avoiding both column-stride cache
/// thrashing and zero-fill page-fault overhead.
fn transform_pixels(source: &[u32], w: usize, h: usize, t: Transform) -> Vec<u32> {
    let len = w * h;
    if len == 0 {
        return Vec::new();
    }
    if t.is_identity() {
        return source.to_vec();
    }
    let (ow, oh) = if t.swaps_axes() { (h, w) } else { (w, h) };
    let mut pixels: Vec<u32> = Vec::with_capacity(len);
    let spare = &mut pixels.spare_capacity_mut()[..len];
    let parallel = len >= 65_536;

    match (t.turns, t.mirrored) {
        // Vertical flip: pure row memcpy.
        (2, true) => {
            let work = |(y, row): (usize, &mut [std::mem::MaybeUninit<u32>])| {
                let src = &source[(h - 1 - y) * w..(h - y) * w];
                // SAFETY: `src` and `row` are non-overlapping slices of length `w`.
                unsafe {
                    std::ptr::copy_nonoverlapping(src.as_ptr(), row.as_mut_ptr().cast::<u32>(), w);
                }
            };
            if parallel {
                spare.par_chunks_exact_mut(ow).enumerate().for_each(work);
            } else {
                spare.chunks_exact_mut(ow).enumerate().for_each(work);
            }
        }
        // Horizontal mirror or 180° rotation: contiguous reversed row copy (AVX2).
        (0, true) | (2, false) => {
            let flip_y = t.turns == 2;
            let work = |(y, row): (usize, &mut [std::mem::MaybeUninit<u32>])| {
                let sy = if flip_y { h - 1 - y } else { y };
                let src = &source[sy * w..(sy + 1) * w];
                reverse_copy_u32(src, row);
            };
            if parallel {
                spare.par_chunks_exact_mut(ow).enumerate().for_each(work);
            } else {
                spare.chunks_exact_mut(ow).enumerate().for_each(work);
            }
        }
        // 90° CW / CCW (with or without mirror): 32x32 stack-tiled transpose
        // with AVX2 8x8 in-register blocks so both source reads and destination
        // writes are 100% sequential and SIMD-vectorized.
        (turns, mirrored) => {
            const TILE: usize = 32;
            let rev_x = turns == 1; // sy = h - 1 - x vs x
            let rev_y = (turns == 1 && mirrored) || (turns == 3 && !mirrored); // sx = w - 1 - y vs y
            #[cfg(target_arch = "x86_64")]
            let use_avx2 = std::arch::is_x86_feature_detected!("avx2");
            let work = |(strip_idx, strip): (usize, &mut [std::mem::MaybeUninit<u32>])| {
                let y0 = strip_idx * TILE;
                let th = (oh - y0).min(TILE);
                let mut tile = [[0u32; TILE]; TILE];
                for x0 in (0..ow).step_by(TILE) {
                    let tw = (ow - x0).min(TILE);
                    #[cfg(target_arch = "x86_64")]
                    if use_avx2 && tw == TILE && th == TILE && !rev_y {
                        // Fast AVX2 32x32 transpose via four 8x8 blocks along each axis.
                        unsafe { transpose_tile32_avx2(source, w, h, x0, y0, rev_x, strip, ow) };
                        continue;
                    }
                    // Read source sequentially along sx (y-axis of output).
                    for dx in 0..tw {
                        let x = x0 + dx;
                        let sy = if rev_x { h - 1 - x } else { x };
                        let srow = &source[sy * w..(sy + 1) * w];
                        if !rev_y {
                            let base = y0;
                            for dy in 0..th {
                                tile[dy][dx] = srow[base + dy];
                            }
                        } else {
                            let base = w - 1 - y0;
                            for dy in 0..th {
                                tile[dy][dx] = srow[base - dy];
                            }
                        }
                    }
                    // Write destination sequentially along x.
                    for dy in 0..th {
                        let drow = &mut strip[dy * ow + x0..dy * ow + x0 + tw];
                        unsafe {
                            std::ptr::copy_nonoverlapping(tile[dy].as_ptr(), drow.as_mut_ptr().cast::<u32>(), tw);
                        }
                    }
                }
            };
            if parallel {
                spare.par_chunks_mut(ow * TILE).enumerate().for_each(work);
            } else {
                spare.chunks_mut(ow * TILE).enumerate().for_each(work);
            }
        }
    }
    // SAFETY: Every element of `spare` (0..len) was written above.
    unsafe { pixels.set_len(len) };
    pixels
}

#[inline]
fn reverse_copy_u32(src: &[u32], dst: &mut [std::mem::MaybeUninit<u32>]) {
    #[cfg(target_arch = "x86_64")]
    {
        if std::arch::is_x86_feature_detected!("avx2") && src.len() >= 16 {
            // SAFETY: AVX2 verified and `src.len() == dst.len()`.
            unsafe { reverse_copy_u32_avx2(src, dst) };
            return;
        }
    }
    for (d, &s) in dst.iter_mut().zip(src.iter().rev()) {
        d.write(s);
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn reverse_copy_u32_avx2(src: &[u32], dst: &mut [std::mem::MaybeUninit<u32>]) {
    use std::arch::x86_64::*;
    let n = src.len();
    let idx = _mm256_setr_epi32(7, 6, 5, 4, 3, 2, 1, 0);
    let sptr = src.as_ptr();
    let dptr = dst.as_mut_ptr().cast::<u32>();
    let mut i = 0usize;
    let end = n & !7;
    while i < end {
        let v = _mm256_loadu_si256(sptr.add(n - i - 8).cast::<__m256i>());
        let rev = _mm256_permutevar8x32_epi32(v, idx);
        _mm256_storeu_si256(dptr.add(i).cast::<__m256i>(), rev);
        i += 8;
    }
    while i < n {
        *dptr.add(i) = *sptr.add(n - 1 - i);
        i += 1;
    }
}

/// Transposes a full 32x32 block from `source` (`w x h`) directly into `strip`
/// (row stride `ow`, column offset `x0`) using 16 AVX2 8x8 in-register transposes.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
#[allow(clippy::too_many_arguments)]
unsafe fn transpose_tile32_avx2(
    source: &[u32],
    w: usize,
    h: usize,
    x0: usize,
    y0: usize,
    rev_x: bool,
    strip: &mut [std::mem::MaybeUninit<u32>],
    ow: usize,
) {
    use std::arch::x86_64::*;
    let sptr = source.as_ptr();
    let dptr = strip.as_mut_ptr().cast::<u32>();
    for bx in (0..32).step_by(8) {
        for by in (0..32).step_by(8) {
            let mut r = [_mm256_setzero_si256(); 8];
            for k in 0..8 {
                let x = x0 + bx + k;
                let sy = if rev_x { h - 1 - x } else { x };
                r[k] = _mm256_loadu_si256(sptr.add(sy * w + y0 + by).cast::<__m256i>());
            }
            // Standard 8x8 32-bit matrix transpose in AVX2.
            let t0 = _mm256_unpacklo_epi32(r[0], r[1]);
            let t1 = _mm256_unpackhi_epi32(r[0], r[1]);
            let t2 = _mm256_unpacklo_epi32(r[2], r[3]);
            let t3 = _mm256_unpackhi_epi32(r[2], r[3]);
            let t4 = _mm256_unpacklo_epi32(r[4], r[5]);
            let t5 = _mm256_unpackhi_epi32(r[4], r[5]);
            let t6 = _mm256_unpacklo_epi32(r[6], r[7]);
            let t7 = _mm256_unpackhi_epi32(r[6], r[7]);

            let u0 = _mm256_unpacklo_epi64(t0, t2);
            let u1 = _mm256_unpackhi_epi64(t0, t2);
            let u2 = _mm256_unpacklo_epi64(t1, t3);
            let u3 = _mm256_unpackhi_epi64(t1, t3);
            let u4 = _mm256_unpacklo_epi64(t4, t6);
            let u5 = _mm256_unpackhi_epi64(t4, t6);
            let u6 = _mm256_unpacklo_epi64(t5, t7);
            let u7 = _mm256_unpackhi_epi64(t5, t7);

            let out = [
                _mm256_permute2x128_si256(u0, u4, 0x20),
                _mm256_permute2x128_si256(u1, u5, 0x20),
                _mm256_permute2x128_si256(u2, u6, 0x20),
                _mm256_permute2x128_si256(u3, u7, 0x20),
                _mm256_permute2x128_si256(u0, u4, 0x31),
                _mm256_permute2x128_si256(u1, u5, 0x31),
                _mm256_permute2x128_si256(u2, u6, 0x31),
                _mm256_permute2x128_si256(u3, u7, 0x31),
            ];
            for (k, v) in out.into_iter().enumerate() {
                _mm256_storeu_si256(dptr.add((by + k) * ow + x0 + bx).cast::<__m256i>(), v);
            }
        }
    }
}

/// A rotation in quarter turns plus an optional mirror: the image is mirrored
/// left-to-right first, then turned clockwise.
#[derive(Clone, Copy, PartialEq, Eq, Default, Debug)]
pub struct Transform {
    turns: u8,
    mirrored: bool,
}

impl Transform {
    pub const CW: Transform = Transform { turns: 1, mirrored: false };
    pub const CCW: Transform = Transform { turns: 3, mirrored: false };
    pub const MIRROR: Transform = Transform { turns: 0, mirrored: true };
    pub const FLIP: Transform = Transform { turns: 2, mirrored: true };

    pub fn is_identity(self) -> bool {
        self == Transform::default()
    }

    /// One made of its quarter turns and whether it is mirrored, as
    /// [`Transform::turns`] and [`Transform::mirrored`] give them.
    pub fn from_parts(turns: u8, mirrored: bool) -> Transform {
        Transform { turns: turns % 4, mirrored }
    }

    pub fn swaps_axes(self) -> bool {
        self.turns % 2 == 1
    }

    /// Quarter turns clockwise, applied after any mirroring.
    pub fn turns(self) -> u8 {
        self.turns
    }

    pub fn mirrored(self) -> bool {
        self.mirrored
    }

    /// The transform that undoes `self`. Mirrored, a turn one way and back
    /// the other is the same mirror and turn again.
    pub fn inverse(self) -> Transform {
        if self.mirrored { self } else { Transform { turns: (4 - self.turns) % 4, mirrored: false } }
    }

    /// Where a point of a picture `size` wide and high is once the picture
    /// is transformed: mirrored left to right, then turned clockwise.
    pub fn point(self, (x, y): (f32, f32), (w, h): (f32, f32)) -> (f32, f32) {
        let (mut x, mut y, mut w, mut h) = (if self.mirrored { w - x } else { x }, y, w, h);
        for _ in 0..self.turns {
            (x, y, w, h) = (h - y, x, h, w);
        }
        (x, y)
    }

    /// The transform equivalent to applying `self` and then `next`.
    pub fn then(self, next: Transform) -> Transform {
        // Mirroring reverses the direction of any rotation done before it.
        let earlier = if next.mirrored { 4 - self.turns } else { self.turns };
        Transform { turns: (next.turns + earlier) % 4, mirrored: self.mirrored ^ next.mirrored }
    }
}

/// Largest size that fits `bounds` while keeping the aspect ratio. Images
/// already smaller than `bounds` are only scaled up if `enlarge` is set.
pub fn fit_size(size: (u32, u32), bounds: (u32, u32), enlarge: bool) -> (u32, u32) {
    let (w, h) = size;
    let (bw, bh) = bounds;
    if !enlarge && w <= bw && h <= bh {
        return size;
    }
    let scale = f64::min(f64::from(bw) / f64::from(w), f64::from(bh) / f64::from(h));
    let scaled = |v: u32, max: u32| ((f64::from(v) * scale).round() as u32).clamp(1, max.max(1));
    (scaled(w, bw), scaled(h, bh))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(width: u32, height: u32, pixels: &[u32]) -> Frame {
        Frame::still(width, height, (width, height), pixels.to_vec())
    }

    #[test]
    fn a_transform_undone_and_a_point_carried_with_it() {
        let all = [Transform::CW, Transform::CCW, Transform::MIRROR, Transform::FLIP, Transform::CW.then(Transform::MIRROR)];
        for t in all {
            assert!(t.then(t.inverse()).is_identity(), "{t:?}");
            assert!(t.inverse().then(t).is_identity(), "{t:?}");
        }
        // The point goes where its pixel goes when the picture is turned.
        let f = frame(3, 2, &[1, 2, 3, 4, 5, 6]);
        for t in all {
            let turned = f.transformed(t);
            let (w, h) = (turned.width as usize, turned.height as usize);
            for (at, value) in [1u32, 2, 3, 4, 5, 6].iter().enumerate() {
                let (x, y) = t.point(((at % 3) as f32 + 0.5, (at / 3) as f32 + 0.5), (3.0, 2.0));
                let (x, y) = (x as usize, y as usize);
                assert!(x < w && y < h);
                assert_eq!(turned.picture(0)[y * w + x], *value, "{t:?}");
            }
        }
    }

    #[test]
    fn animations_turn_with_the_first_picture() {
        let mut f = frame(3, 2, &[1, 2, 3, 4, 5, 6]);
        f.animation = Some(Animation { frames: vec![vec![6, 5, 4, 3, 2, 1]], delays: vec![Duration::from_millis(40); 2] });
        let turned = f.transformed(Transform::CW);
        assert_eq!(turned.picture(0), [4, 1, 5, 2, 6, 3]);
        assert_eq!(turned.picture(1), [3, 6, 2, 5, 1, 4]);
        assert_eq!(turned.picture(7), turned.picture(0), "out of range falls back to the first");
    }

    #[test]
    fn fit_size_only_enlarges_on_request() {
        assert_eq!(fit_size((640, 480), (3840, 2160), false), (640, 480));
        assert_eq!(fit_size((640, 480), (3840, 2160), true), (2880, 2160));
        assert_eq!(fit_size((6000, 4000), (3840, 2160), false), (3240, 2160));
        assert_eq!(fit_size((3000, 4500), (3840, 2160), false), (1440, 2160));
    }

    #[test]
    fn transforms_move_pixels() {
        // 1 2 3
        // 4 5 6
        let f = frame(3, 2, &[1, 2, 3, 4, 5, 6]);
        assert_eq!(f.transformed(Transform::CW).pixels, [4, 1, 5, 2, 6, 3]);
        assert_eq!(f.transformed(Transform::CCW).pixels, [3, 6, 2, 5, 1, 4]);
        assert_eq!(f.transformed(Transform::MIRROR).pixels, [3, 2, 1, 6, 5, 4]);
        assert_eq!(f.transformed(Transform::FLIP).pixels, [4, 5, 6, 1, 2, 3]);
        let turned = f.transformed(Transform::CW);
        assert_eq!((turned.width, turned.height, turned.native), (2, 3, (2, 3)));
    }

    #[test]
    fn composition_matches_sequential_application() {
        let f = frame(3, 2, &[1, 2, 3, 4, 5, 6]);
        let ops = [Transform::CW, Transform::CCW, Transform::MIRROR, Transform::FLIP];
        for a in ops {
            for b in ops {
                for c in ops {
                    let stepwise = f.transformed(a).transformed(b).transformed(c);
                    let composed = f.transformed(a.then(b).then(c));
                    assert_eq!(stepwise.pixels, composed.pixels, "{a:?} {b:?} {c:?}");
                }
            }
        }
    }

    #[test]
    fn simd_transforms_match_point_mapping_on_large_tiles() {
        for (w, h) in [(32u32, 32u32), (64, 48), (73, 55)] {
            let pixels: Vec<u32> = (0..w * h).collect();
            let f = frame(w, h, &pixels);
            for turns in 0..4u8 {
                for mirrored in [false, true] {
                    let t = Transform::from_parts(turns, mirrored);
                    let got = f.transformed(t);
                    let ow = got.width as usize;
                    for y in 0..h as usize {
                        for x in 0..w as usize {
                            let (nx, ny) = t.point((x as f32 + 0.5, y as f32 + 0.5), (w as f32, h as f32));
                            assert_eq!(got.pixels[ny as usize * ow + nx as usize], pixels[y * w as usize + x], "{w}x{h} {t:?}");
                        }
                    }
                }
            }
        }
    }
}
