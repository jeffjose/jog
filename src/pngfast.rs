//! Fast PNG decode and thumbnail encode using dynamically loaded `libdeflate`
//! (AVX2/BMI2 zlib + PCLMULQDQ CRC32) and SIMD row unfiltering.
//!
//! Uses 8-row and 4-row diagonal wavefront AVX2 Paeth unfiltering (evaluating
//! 8 consecutive Paeth scanlines in parallel across two `__m256i` registers),
//! fused with in-place row compaction and optional in-place RGBA->RGB alpha
//! flattening so 4K PNGs decode with a single allocation and minimal DRAM traffic.
//!
//! Falls back cleanly to `jog_codec` when `libdeflate.so.0` is unavailable or
//! for non-8-bit, palette, grayscale, interlaced, `tRNS`, or animated PNGs.

use std::cell::RefCell;
use std::ffi::c_void;
use std::mem::MaybeUninit;
use std::sync::OnceLock;

use image::metadata::Orientation;
use image::{DynamicImage, RgbImage, RgbaImage};

const PNG_SIG: &[u8; 8] = b"\x89PNG\r\n\x1a\n";
const MAX_DECODE_BYTES: usize = 256 << 20;

struct LibDeflate {
    _lib: libloading::Library,
    alloc_decompressor: unsafe extern "C" fn() -> *mut c_void,
    free_decompressor: unsafe extern "C" fn(*mut c_void),
    zlib_decompress: unsafe extern "C" fn(*mut c_void, *const c_void, usize, *mut c_void, usize, *mut usize) -> i32,
    alloc_compressor: unsafe extern "C" fn(i32) -> *mut c_void,
    free_compressor: unsafe extern "C" fn(*mut c_void),
    zlib_compress: unsafe extern "C" fn(*mut c_void, *const c_void, usize, *mut c_void, usize) -> usize,
    zlib_compress_bound: unsafe extern "C" fn(*mut c_void, usize) -> usize,
    crc32: unsafe extern "C" fn(u32, *const c_void, usize) -> u32,
}

// SAFETY: Function pointers live as long as `_lib` and libdeflate functions are
// thread-safe when each thread uses its own decompressor/compressor instance.
unsafe impl Send for LibDeflate {}
unsafe impl Sync for LibDeflate {}

fn libdeflate() -> Option<&'static LibDeflate> {
    static LIB: OnceLock<Option<LibDeflate>> = OnceLock::new();
    LIB.get_or_init(|| {
        // SAFETY: Loading standard system libdeflate shared library with stable C ABI.
        unsafe {
            let lib = ["libdeflate.so.0", "libdeflate.so"]
                .iter()
                .find_map(|&name| libloading::Library::new(name).ok())?;
            let alloc_decompressor = *lib.get(b"libdeflate_alloc_decompressor\0").ok()?;
            let free_decompressor = *lib.get(b"libdeflate_free_decompressor\0").ok()?;
            let zlib_decompress = *lib.get(b"libdeflate_zlib_decompress\0").ok()?;
            let alloc_compressor = *lib.get(b"libdeflate_alloc_compressor\0").ok()?;
            let free_compressor = *lib.get(b"libdeflate_free_compressor\0").ok()?;
            let zlib_compress = *lib.get(b"libdeflate_zlib_compress\0").ok()?;
            let zlib_compress_bound = *lib.get(b"libdeflate_zlib_compress_bound\0").ok()?;
            let crc32 = *lib.get(b"libdeflate_crc32\0").ok()?;
            Some(LibDeflate {
                _lib: lib,
                alloc_decompressor,
                free_decompressor,
                zlib_decompress,
                alloc_compressor,
                free_compressor,
                zlib_compress,
                zlib_compress_bound,
                crc32,
            })
        }
    })
    .as_ref()
}

struct TlDecompressor {
    ptr: *mut c_void,
    free: unsafe extern "C" fn(*mut c_void),
}

impl Drop for TlDecompressor {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            unsafe { (self.free)(self.ptr) };
        }
    }
}

struct TlCompressor {
    ptr: *mut c_void,
    free: unsafe extern "C" fn(*mut c_void),
}

impl Drop for TlCompressor {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            unsafe { (self.free)(self.ptr) };
        }
    }
}

thread_local! {
    static TL_DECOMP: RefCell<Option<TlDecompressor>> = const { RefCell::new(None) };
    static TL_COMP: RefCell<Option<TlCompressor>> = const { RefCell::new(None) };
}

fn with_decompressor<R>(lib: &LibDeflate, f: impl FnOnce(*mut c_void) -> R) -> Option<R> {
    TL_DECOMP.with(|cell| {
        let mut slot = cell.borrow_mut();
        if slot.is_none() {
            let ptr = unsafe { (lib.alloc_decompressor)() };
            if ptr.is_null() {
                return None;
            }
            *slot = Some(TlDecompressor { ptr, free: lib.free_decompressor });
        }
        Some(f(slot.as_ref()?.ptr))
    })
}

fn with_compressor<R>(lib: &LibDeflate, f: impl FnOnce(*mut c_void) -> R) -> Option<R> {
    TL_COMP.with(|cell| {
        let mut slot = cell.borrow_mut();
        if slot.is_none() {
            let ptr = unsafe { (lib.alloc_compressor)(1) };
            if ptr.is_null() {
                return None;
            }
            *slot = Some(TlCompressor { ptr, free: lib.free_compressor });
        }
        Some(f(slot.as_ref()?.ptr))
    })
}

/// Fast-path decode for standard 8-bit non-interlaced RGB/RGBA still PNGs.
/// When `flatten_bg` is `Some(bg)` and the PNG is RGBA, alpha flattening is
/// fused directly in-place inside `raw` from an L2-hot strip scratch buffer,
/// eliminating any second full-frame allocation.
pub fn decode(bytes: &[u8], flatten_bg: Option<u32>) -> Option<(DynamicImage, Orientation)> {
    let lib = libdeflate()?;
    if bytes.len() < 33 || &bytes[..8] != PNG_SIG {
        return None;
    }

    // Parse IHDR (must be first chunk).
    let ihdr_len = u32::from_be_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]) as usize;
    if ihdr_len != 13 || &bytes[12..16] != b"IHDR" {
        return None;
    }
    let ihdr = &bytes[16..29];
    let width = u32::from_be_bytes([ihdr[0], ihdr[1], ihdr[2], ihdr[3]]);
    let height = u32::from_be_bytes([ihdr[4], ihdr[5], ihdr[6], ihdr[7]]);
    let bit_depth = ihdr[8];
    let color_type = ihdr[9];
    let compression = ihdr[10];
    let filter_method = ihdr[11];
    let interlace = ihdr[12];

    if width == 0 || height == 0 || bit_depth != 8 || compression != 0 || filter_method != 0 || interlace != 0 {
        return None;
    }
    let bpp: usize = match color_type {
        2 => 3, // RGB
        6 => 4, // RGBA
        _ => return None,
    };

    let w = width as usize;
    let h = height as usize;
    let row_bytes = w.checked_mul(bpp)?;
    let stride = row_bytes.checked_add(1)?;
    let raw_len = stride.checked_mul(h)?;
    if raw_len > MAX_DECODE_BYTES {
        return None;
    }

    // Walk chunks: collect IDAT slices, parse eXIf, bail on APNG (`acTL`) or `tRNS`.
    let mut pos = 33usize;
    let mut orientation = Orientation::NoTransforms;
    let mut first_idat: Option<&[u8]> = None;
    let mut idat_concat: Option<Vec<u8>> = None;
    let mut saw_iend = false;

    while pos + 12 <= bytes.len() {
        let len = u32::from_be_bytes([bytes[pos], bytes[pos + 1], bytes[pos + 2], bytes[pos + 3]]) as usize;
        let kind = &bytes[pos + 4..pos + 8];
        let body_start = pos + 8;
        let body_end = body_start.checked_add(len)?;
        let next = body_end.checked_add(4)?;
        if next > bytes.len() {
            return None;
        }
        match kind {
            b"IDAT" => {
                let slice = &bytes[body_start..body_end];
                if let Some(buf) = &mut idat_concat {
                    buf.extend_from_slice(slice);
                } else if let Some(first) = first_idat {
                    let mut buf = Vec::with_capacity(first.len() + slice.len() + (bytes.len() - body_end));
                    buf.extend_from_slice(first);
                    buf.extend_from_slice(slice);
                    idat_concat = Some(buf);
                } else {
                    first_idat = Some(slice);
                }
            }
            b"IEND" => {
                saw_iend = true;
                break;
            }
            // Animated PNG or color-key transparency: let `jog_codec` handle it.
            b"acTL" | b"tRNS" => return None,
            b"eXIf" => {
                if let Some(o) = crate::decode::tiff_orientation(&bytes[body_start..body_end]) {
                    orientation = o;
                }
            }
            _ => {}
        }
        pos = next;
    }

    if !saw_iend {
        return None;
    }
    let idat: &[u8] = match (&idat_concat, first_idat) {
        (Some(buf), _) => buf.as_slice(),
        (None, Some(slice)) => slice,
        (None, None) => return None,
    };

    // Inflate directly into uninitialized buffer (skipping 25-33 MB zero-fill).
    let mut raw: Vec<u8> = Vec::with_capacity(raw_len);
    let mut actual_out: usize = 0;
    let rc = with_decompressor(lib, |decomp| {
        // SAFETY: `raw` has capacity `raw_len`, `idat` is valid for `idat.len()`.
        unsafe {
            (lib.zlib_decompress)(
                decomp,
                idat.as_ptr().cast(),
                idat.len(),
                raw.as_mut_ptr().cast(),
                raw_len,
                &mut actual_out,
            )
        }
    })?;
    if rc != 0 || actual_out != raw_len {
        return None;
    }
    // SAFETY: `zlib_decompress` returned LIBDEFLATE_SUCCESS (0) and wrote `raw_len` bytes.
    unsafe { raw.set_len(raw_len) };
    drop(idat_concat);

    // Fused unfilter + in-place compaction (or in-place RGBA->RGB flattening).
    if bpp == 4 {
        if let Some(bg) = flatten_bg {
            let bg_rgb = [(bg >> 16) as u8, (bg >> 8) as u8, bg as u8];
            unfilter_and_flatten_rgba(&mut raw, w, h, bg_rgb)?;
            raw.truncate(w * h * 3);
            let img = RgbImage::from_raw(width, height, raw)?;
            return Some((DynamicImage::ImageRgb8(img), orientation));
        }
        unfilter_and_compact(&mut raw, w, h, 4)?;
        raw.truncate(w * h * 4);
        let img = RgbaImage::from_raw(width, height, raw)?;
        return Some((DynamicImage::ImageRgba8(img), orientation));
    }

    unfilter_and_compact(&mut raw, w, h, 3)?;
    raw.truncate(w * h * 3);
    let img = RgbImage::from_raw(width, height, raw)?;
    Some((DynamicImage::ImageRgb8(img), orientation))
}

/// Fast RGB PNG encoder using Sub filter + `libdeflate` level 1 + hardware CRC32.
/// Used by `jog --thumb` to cut thumbnail PNG encoding from ~3ms to ~0.3ms.
pub fn encode_rgb_fast(rgb: &RgbImage) -> Option<Vec<u8>> {
    let lib = libdeflate()?;
    let (w, h) = rgb.dimensions();
    if w == 0 || h == 0 {
        return None;
    }
    let row_bytes = w as usize * 3;
    let stride = row_bytes + 1;
    let raw_len = stride.checked_mul(h as usize)?;

    // Build Sub-filtered scanlines.
    let mut filtered: Vec<u8> = Vec::with_capacity(raw_len);
    let spare = &mut filtered.spare_capacity_mut()[..raw_len];
    let src = rgb.as_raw();
    for y in 0..h as usize {
        let srow = &src[y * row_bytes..(y + 1) * row_bytes];
        let drow = &mut spare[y * stride..(y + 1) * stride];
        drow[0].write(1); // FilterType::Sub
        let (mut pr, mut pg, mut pb) = (0u8, 0u8, 0u8);
        for (dst, px) in drow[1..].chunks_exact_mut(3).zip(srow.chunks_exact(3)) {
            let (r, g, b) = (px[0], px[1], px[2]);
            dst[0].write(r.wrapping_sub(pr));
            dst[1].write(g.wrapping_sub(pg));
            dst[2].write(b.wrapping_sub(pb));
            (pr, pg, pb) = (r, g, b);
        }
    }
    // SAFETY: All `raw_len` bytes initialized above.
    unsafe { filtered.set_len(raw_len) };

    let compressed = with_compressor(lib, |comp| {
        let bound = unsafe { (lib.zlib_compress_bound)(comp, raw_len) };
        let mut zbuf: Vec<u8> = Vec::with_capacity(bound);
        let written = unsafe {
            (lib.zlib_compress)(
                comp,
                filtered.as_ptr().cast(),
                raw_len,
                zbuf.as_mut_ptr().cast(),
                bound,
            )
        };
        if written == 0 {
            return None;
        }
        unsafe { zbuf.set_len(written) };
        Some(zbuf)
    })??;

    // Assemble PNG: signature + IHDR + IDAT + IEND.
    let mut out = Vec::with_capacity(8 + 25 + 12 + compressed.len() + 12);
    out.extend_from_slice(PNG_SIG);

    let mut ihdr = [0u8; 13];
    ihdr[0..4].copy_from_slice(&w.to_be_bytes());
    ihdr[4..8].copy_from_slice(&h.to_be_bytes());
    ihdr[8] = 8; // bit depth
    ihdr[9] = 2; // RGB
    write_chunk(lib, &mut out, b"IHDR", &ihdr);
    write_chunk(lib, &mut out, b"IDAT", &compressed);
    write_chunk(lib, &mut out, b"IEND", &[]);
    Some(out)
}

fn write_chunk(lib: &LibDeflate, out: &mut Vec<u8>, kind: &[u8; 4], body: &[u8]) {
    out.extend_from_slice(&(body.len() as u32).to_be_bytes());
    out.extend_from_slice(kind);
    out.extend_from_slice(body);
    let crc = unsafe {
        let c = (lib.crc32)(0, kind.as_ptr().cast(), 4);
        (lib.crc32)(c, body.as_ptr().cast(), body.len())
    };
    out.extend_from_slice(&crc.to_be_bytes());
}

/// Unfilters all scanlines in `raw` and compacts them directly into
/// `raw[0..w * h * bpp]` in a single pass (no trailing `copy_within` pass).
fn unfilter_and_compact(raw: &mut [u8], w: usize, h: usize, bpp: usize) -> Option<()> {
    let row_bytes = w * bpp;
    let stride = row_bytes + 1;
    #[cfg(target_arch = "x86_64")]
    let has_avx2 = std::arch::is_x86_feature_detected!("avx2");
    #[cfg(target_arch = "x86_64")]
    let has_sse41 = std::arch::is_x86_feature_detected!("sse4.1");

    // Row 0 (against zero previous row): unfilter raw[1..1+row_bytes] -> raw[0..row_bytes].
    let f0 = raw[0];
    raw.copy_within(1..1 + row_bytes, 0);
    unfilter_first_row(&mut raw[..row_bytes], f0, bpp)?;

    // L2-hot strip scratch buffer used by 8-row / 4-row wavefront Paeth and single-row fallback.
    let strip_rows = if h >= 9 { 8 } else if h >= 5 { 4 } else { 1 };
    let mut scratch = vec![0u8; row_bytes * strip_rows];

    let mut y = 1usize;
    while y < h {
        #[cfg(target_arch = "x86_64")]
        if has_avx2 && w >= 8 {
            if y + 8 <= h
                && raw[y * stride] == 4
                && raw[(y + 1) * stride] == 4
                && raw[(y + 2) * stride] == 4
                && raw[(y + 3) * stride] == 4
                && raw[(y + 4) * stride] == 4
                && raw[(y + 5) * stride] == 4
                && raw[(y + 6) * stride] == 4
                && raw[(y + 7) * stride] == 4
            {
                let base = raw.as_ptr();
                let sb = scratch.as_mut_ptr();
                unsafe {
                    let prev0 = base.add((y - 1) * row_bytes);
                    let srcs = [
                        base.add(y * stride + 1),
                        base.add((y + 1) * stride + 1),
                        base.add((y + 2) * stride + 1),
                        base.add((y + 3) * stride + 1),
                        base.add((y + 4) * stride + 1),
                        base.add((y + 5) * stride + 1),
                        base.add((y + 6) * stride + 1),
                        base.add((y + 7) * stride + 1),
                    ];
                    let dsts = [
                        sb,
                        sb.add(row_bytes),
                        sb.add(row_bytes * 2),
                        sb.add(row_bytes * 3),
                        sb.add(row_bytes * 4),
                        sb.add(row_bytes * 5),
                        sb.add(row_bytes * 6),
                        sb.add(row_bytes * 7),
                    ];
                    if bpp == 4 {
                        paeth_wave8_avx2::<4>(prev0, srcs, dsts, w);
                    } else {
                        paeth_wave8_avx2::<3>(prev0, srcs, dsts, w);
                    }
                }
                raw[y * row_bytes..(y + 8) * row_bytes].copy_from_slice(&scratch[..row_bytes * 8]);
                y += 8;
                continue;
            }
            if y + 4 <= h
                && raw[y * stride] == 4
                && raw[(y + 1) * stride] == 4
                && raw[(y + 2) * stride] == 4
                && raw[(y + 3) * stride] == 4
            {
                let base = raw.as_ptr();
                let sb = scratch.as_mut_ptr();
                unsafe {
                    let prev0 = base.add((y - 1) * row_bytes);
                    let srcs = [
                        base.add(y * stride + 1),
                        base.add((y + 1) * stride + 1),
                        base.add((y + 2) * stride + 1),
                        base.add((y + 3) * stride + 1),
                    ];
                    let dsts = [sb, sb.add(row_bytes), sb.add(row_bytes * 2), sb.add(row_bytes * 3)];
                    if bpp == 4 {
                        paeth_wave4_avx2::<4>(prev0, srcs, dsts, w);
                    } else {
                        paeth_wave4_avx2::<3>(prev0, srcs, dsts, w);
                    }
                }
                raw[y * row_bytes..(y + 4) * row_bytes].copy_from_slice(&scratch[..row_bytes * 4]);
                y += 4;
                continue;
            }
        }

        let filter = raw[y * stride];
        let src_start = y * stride + 1;
        let dst_start = y * row_bytes;
        if filter == 0 {
            raw.copy_within(src_start..src_start + row_bytes, dst_start);
            y += 1;
            continue;
        }
        // Unfilter into L1-hot `scratch[..row_bytes]`, then write compacted row.
        // (`src` and `prev` are both in `raw` and completely immutable during this call.)
        let prev = &raw[(y - 1) * row_bytes..y * row_bytes];
        let src = &raw[src_start..src_start + row_bytes];
        let dst = &mut scratch[..row_bytes];
        unfilter_row_out_of_place(filter, src, prev, dst, bpp, {
            #[cfg(target_arch = "x86_64")]
            { (has_avx2, has_sse41) }
            #[cfg(not(target_arch = "x86_64"))]
            { (false, false) }
        })?;
        raw[dst_start..dst_start + row_bytes].copy_from_slice(&scratch[..row_bytes]);
        y += 1;
    }
    Some(())
}

/// Unfilters 4bpp RGBA scanlines and flattens them directly to RGB in-place
/// inside `raw[0..w * h * 3]` using an L2-hot strip scratch buffer.
///
/// Safety of in-place layout: after strip `y..y+k` is unfiltered from
/// `raw[(y..y+k) * (4w+1)]` into `scratch`, flattening writes
/// `raw[y * 3w .. (y + k) * 3w]`. Since `(y + k) * 3w < (y + k) * (4w + 1)`
/// for all `y, k >= 0`, this never overlaps unread filtered rows `>= y + k`.
fn unfilter_and_flatten_rgba(raw: &mut [u8], w: usize, h: usize, bg_rgb: [u8; 3]) -> Option<()> {
    let row_bytes = w * 4;
    let stride = row_bytes + 1;
    let out_row = w * 3;
    #[cfg(target_arch = "x86_64")]
    let has_avx2 = std::arch::is_x86_feature_detected!("avx2");
    #[cfg(target_arch = "x86_64")]
    let has_sse41 = std::arch::is_x86_feature_detected!("sse4.1");

    let mut prev_row = vec![0u8; row_bytes];
    let strip_rows = if h >= 9 { 8 } else if h >= 5 { 4 } else { 1 };
    let mut scratch = vec![0u8; row_bytes * strip_rows];

    // Row 0
    let f0 = raw[0];
    prev_row.copy_from_slice(&raw[1..1 + row_bytes]);
    unfilter_first_row(&mut prev_row, f0, 4)?;
    flatten_into_init(&prev_row, &mut raw[..out_row], bg_rgb);

    let mut y = 1usize;
    while y < h {
        #[cfg(target_arch = "x86_64")]
        if has_avx2 && w >= 8 {
            if y + 8 <= h
                && raw[y * stride] == 4
                && raw[(y + 1) * stride] == 4
                && raw[(y + 2) * stride] == 4
                && raw[(y + 3) * stride] == 4
                && raw[(y + 4) * stride] == 4
                && raw[(y + 5) * stride] == 4
                && raw[(y + 6) * stride] == 4
                && raw[(y + 7) * stride] == 4
            {
                let base = raw.as_ptr();
                let sb = scratch.as_mut_ptr();
                unsafe {
                    paeth_wave8_avx2::<4>(
                        prev_row.as_ptr(),
                        [
                            base.add(y * stride + 1),
                            base.add((y + 1) * stride + 1),
                            base.add((y + 2) * stride + 1),
                            base.add((y + 3) * stride + 1),
                            base.add((y + 4) * stride + 1),
                            base.add((y + 5) * stride + 1),
                            base.add((y + 6) * stride + 1),
                            base.add((y + 7) * stride + 1),
                        ],
                        [
                            sb,
                            sb.add(row_bytes),
                            sb.add(row_bytes * 2),
                            sb.add(row_bytes * 3),
                            sb.add(row_bytes * 4),
                            sb.add(row_bytes * 5),
                            sb.add(row_bytes * 6),
                            sb.add(row_bytes * 7),
                        ],
                        w,
                    );
                }
                for r in 0..8 {
                    let srow = &scratch[r * row_bytes..(r + 1) * row_bytes];
                    let drow = &mut raw[(y + r) * out_row..(y + r + 1) * out_row];
                    flatten_into_init(srow, drow, bg_rgb);
                }
                prev_row.copy_from_slice(&scratch[7 * row_bytes..8 * row_bytes]);
                y += 8;
                continue;
            }
            if y + 4 <= h
                && raw[y * stride] == 4
                && raw[(y + 1) * stride] == 4
                && raw[(y + 2) * stride] == 4
                && raw[(y + 3) * stride] == 4
            {
                let base = raw.as_ptr();
                let sb = scratch.as_mut_ptr();
                unsafe {
                    paeth_wave4_avx2::<4>(
                        prev_row.as_ptr(),
                        [
                            base.add(y * stride + 1),
                            base.add((y + 1) * stride + 1),
                            base.add((y + 2) * stride + 1),
                            base.add((y + 3) * stride + 1),
                        ],
                        [sb, sb.add(row_bytes), sb.add(row_bytes * 2), sb.add(row_bytes * 3)],
                        w,
                    );
                }
                for r in 0..4 {
                    let srow = &scratch[r * row_bytes..(r + 1) * row_bytes];
                    let drow = &mut raw[(y + r) * out_row..(y + r + 1) * out_row];
                    flatten_into_init(srow, drow, bg_rgb);
                }
                prev_row.copy_from_slice(&scratch[3 * row_bytes..4 * row_bytes]);
                y += 4;
                continue;
            }
        }

        let filter = raw[y * stride];
        let src_start = y * stride + 1;
        let dst = &mut scratch[..row_bytes];
        unfilter_row_out_of_place(filter, &raw[src_start..src_start + row_bytes], &prev_row, dst, 4, {
            #[cfg(target_arch = "x86_64")]
            { (has_avx2, has_sse41) }
            #[cfg(not(target_arch = "x86_64"))]
            { (false, false) }
        })?;
        flatten_into_init(dst, &mut raw[y * out_row..(y + 1) * out_row], bg_rgb);
        prev_row.copy_from_slice(dst);
        y += 1;
    }
    Some(())
}

#[inline]
fn flatten_into_init(src_rgba: &[u8], dst_rgb: &mut [u8], bg_rgb: [u8; 3]) {
    // SAFETY: `flatten_rgba_row` only writes initialized `u8` values to every element of `dst_rgb`.
    let dst_uninit = unsafe { std::slice::from_raw_parts_mut(dst_rgb.as_mut_ptr().cast::<MaybeUninit<u8>>(), dst_rgb.len()) };
    crate::decode::flatten_rgba_row(src_rgba, dst_uninit, bg_rgb);
}

#[inline]
fn unfilter_first_row(cur: &mut [u8], filter: u8, bpp: usize) -> Option<()> {
    match filter {
        0 | 2 => {} // None or Up against zero row
        1 | 4 => unfilter_sub_in_place(cur, bpp),
        3 => {
            for i in bpp..cur.len() {
                cur[i] = cur[i].wrapping_add(cur[i - bpp] >> 1);
            }
        }
        _ => return None,
    }
    Some(())
}

#[inline]
fn unfilter_row_out_of_place(
    filter: u8,
    src: &[u8],
    prev: &[u8],
    dst: &mut [u8],
    bpp: usize,
    simd: (bool, bool),
) -> Option<()> {
    let (_has_avx2, _has_sse41) = simd;
    match filter {
        0 => dst.copy_from_slice(src),
        1 => {
            dst.copy_from_slice(src);
            #[cfg(target_arch = "x86_64")]
            if _has_sse41 && bpp == 4 && dst.len() >= 16 {
                unsafe { unfilter_sub4_sse(dst) };
                return Some(());
            }
            unfilter_sub_in_place(dst, bpp);
        }
        2 => {
            #[cfg(target_arch = "x86_64")]
            if _has_avx2 && dst.len() >= 32 {
                unsafe { unfilter_up_avx2(src, prev, dst) };
                return Some(());
            }
            for ((d, &s), &p) in dst.iter_mut().zip(src).zip(prev) {
                *d = s.wrapping_add(p);
            }
        }
        3 => {
            #[cfg(target_arch = "x86_64")]
            if _has_sse41 && bpp == 4 && dst.len() >= 16 {
                unsafe { unfilter_avg4_sse(src, prev, dst) };
                return Some(());
            }
            unfilter_avg_out(src, prev, dst, bpp);
        }
        4 => {
            #[cfg(target_arch = "x86_64")]
            if _has_avx2 && bpp == 4 && dst.len() >= 8 {
                unsafe { unfilter_paeth4_stbi_avx2(src, prev, dst) };
                return Some(());
            }
            unfilter_paeth_stbi_scalar(src, prev, dst, bpp);
        }
        _ => return None,
    }
    Some(())
}

#[inline]
fn unfilter_sub_in_place(cur: &mut [u8], bpp: usize) {
    if bpp == 3 && cur.len() >= 3 {
        let (mut r, mut g, mut b) = (cur[0], cur[1], cur[2]);
        for px in cur[3..].chunks_exact_mut(3) {
            r = px[0].wrapping_add(r);
            g = px[1].wrapping_add(g);
            b = px[2].wrapping_add(b);
            px[0] = r;
            px[1] = g;
            px[2] = b;
        }
        return;
    }
    for i in bpp..cur.len() {
        cur[i] = cur[i].wrapping_add(cur[i - bpp]);
    }
}

#[inline]
fn unfilter_avg_out(src: &[u8], prev: &[u8], dst: &mut [u8], bpp: usize) {
    if bpp == 3 && dst.len() >= 3 {
        let mut r = src[0].wrapping_add(prev[0] >> 1);
        let mut g = src[1].wrapping_add(prev[1] >> 1);
        let mut b = src[2].wrapping_add(prev[2] >> 1);
        dst[0] = r;
        dst[1] = g;
        dst[2] = b;
        for ((d, s), p) in dst[3..].chunks_exact_mut(3).zip(src[3..].chunks_exact(3)).zip(prev[3..].chunks_exact(3)) {
            r = s[0].wrapping_add(((u16::from(r) + u16::from(p[0])) >> 1) as u8);
            g = s[1].wrapping_add(((u16::from(g) + u16::from(p[1])) >> 1) as u8);
            b = s[2].wrapping_add(((u16::from(b) + u16::from(p[2])) >> 1) as u8);
            d[0] = r;
            d[1] = g;
            d[2] = b;
        }
        return;
    }
    for i in 0..bpp {
        dst[i] = src[i].wrapping_add(prev[i] >> 1);
    }
    for i in bpp..dst.len() {
        let a = u16::from(dst[i - bpp]);
        let b = u16::from(prev[i]);
        dst[i] = src[i].wrapping_add(((a + b) >> 1) as u8);
    }
}

#[inline(always)]
fn paeth_stbi(a: i16, b: i16, c: i16) -> u8 {
    let thresh = c * 3 - (a + b);
    let lo = a.min(b);
    let hi = a.max(b);
    let t0 = if hi <= thresh { lo } else { c };
    let t1 = if thresh <= lo { hi } else { t0 };
    t1 as u8
}

#[inline]
fn unfilter_paeth_stbi_scalar(src: &[u8], prev: &[u8], dst: &mut [u8], bpp: usize) {
    if bpp == 3 {
        let mut a = [0i16; 3];
        let mut c = [0i16; 3];
        for ((s, p), d) in src.chunks_exact(3).zip(prev.chunks_exact(3)).zip(dst.chunks_exact_mut(3)) {
            let (p0, p1, p2) = (p[0] as i16, p[1] as i16, p[2] as i16);
            let r0 = s[0].wrapping_add(paeth_stbi(a[0], p0, c[0]));
            let r1 = s[1].wrapping_add(paeth_stbi(a[1], p1, c[1]));
            let r2 = s[2].wrapping_add(paeth_stbi(a[2], p2, c[2]));
            d[0] = r0;
            d[1] = r1;
            d[2] = r2;
            a = [r0 as i16, r1 as i16, r2 as i16];
            c = [p0, p1, p2];
        }
        return;
    }
    let mut a = [0i16; 4];
    let mut c = [0i16; 4];
    for ((s, p), d) in src.chunks_exact(4).zip(prev.chunks_exact(4)).zip(dst.chunks_exact_mut(4)) {
        let (p0, p1, p2, p3) = (p[0] as i16, p[1] as i16, p[2] as i16, p[3] as i16);
        let r0 = s[0].wrapping_add(paeth_stbi(a[0], p0, c[0]));
        let r1 = s[1].wrapping_add(paeth_stbi(a[1], p1, c[1]));
        let r2 = s[2].wrapping_add(paeth_stbi(a[2], p2, c[2]));
        let r3 = s[3].wrapping_add(paeth_stbi(a[3], p3, c[3]));
        d[0] = r0;
        d[1] = r1;
        d[2] = r2;
        d[3] = r3;
        a = [r0 as i16, r1 as i16, r2 as i16, r3 as i16];
        c = [p0, p1, p2, p3];
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn unfilter_up_avx2(src: &[u8], prev: &[u8], dst: &mut [u8]) {
    use std::arch::x86_64::*;
    let len = dst.len();
    let sptr = src.as_ptr();
    let pptr = prev.as_ptr();
    let dptr = dst.as_mut_ptr();
    let mut i = 0usize;
    let end = len & !31;
    while i < end {
        let vs = _mm256_loadu_si256(sptr.add(i).cast::<__m256i>());
        let vp = _mm256_loadu_si256(pptr.add(i).cast::<__m256i>());
        _mm256_storeu_si256(dptr.add(i).cast::<__m256i>(), _mm256_add_epi8(vs, vp));
        i += 32;
    }
    while i < len {
        *dptr.add(i) = (*sptr.add(i)).wrapping_add(*pptr.add(i));
        i += 1;
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse4.1")]
unsafe fn unfilter_sub4_sse(cur: &mut [u8]) {
    use std::arch::x86_64::*;
    let len = cur.len();
    let ptr = cur.as_mut_ptr();
    let mut i = 0usize;
    let mut a = _mm_setzero_si128();
    let end = len & !15;
    while i < end {
        let mut x = _mm_loadu_si128(ptr.add(i).cast::<__m128i>());
        x = _mm_add_epi8(x, _mm_slli_si128(x, 4));
        x = _mm_add_epi8(x, _mm_slli_si128(x, 8));
        x = _mm_add_epi8(x, a);
        _mm_storeu_si128(ptr.add(i).cast::<__m128i>(), x);
        a = _mm_shuffle_epi32(x, 0xFF);
        i += 16;
    }
    while i < len {
        if i >= 4 {
            *ptr.add(i) = (*ptr.add(i)).wrapping_add(*ptr.add(i - 4));
        }
        i += 1;
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse4.1")]
unsafe fn unfilter_avg4_sse(src: &[u8], prev: &[u8], dst: &mut [u8]) {
    use std::arch::x86_64::*;
    let len = dst.len();
    let sptr = src.as_ptr();
    let pptr = prev.as_ptr();
    let dptr = dst.as_mut_ptr();
    let mask_ff = _mm_set1_epi16(0xFF);
    let mut a = _mm_setzero_si128();
    let mut i = 0usize;
    while i + 4 <= len {
        let b = _mm_cvtepu8_epi16(_mm_cvtsi32_si128(std::ptr::read_unaligned(pptr.add(i).cast::<i32>())));
        let x = _mm_cvtepu8_epi16(_mm_cvtsi32_si128(std::ptr::read_unaligned(sptr.add(i).cast::<i32>())));
        let avg = _mm_srli_epi16(_mm_add_epi16(a, b), 1);
        let res16 = _mm_and_si128(_mm_add_epi16(x, avg), mask_ff);
        let packed = _mm_packus_epi16(res16, res16);
        std::ptr::write_unaligned(dptr.add(i).cast::<i32>(), _mm_cvtsi128_si32(packed));
        a = res16;
        i += 4;
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn unfilter_paeth4_stbi_avx2(src: &[u8], prev: &[u8], dst: &mut [u8]) {
    use std::arch::x86_64::*;
    let len = dst.len();
    let sptr = src.as_ptr();
    let pptr = prev.as_ptr();
    let dptr = dst.as_mut_ptr();
    let mask_ff = _mm_set1_epi16(0xFF);
    let mut a = _mm_setzero_si128();
    let mut c = _mm_setzero_si128();
    let mut i = 0usize;
    while i + 4 <= len {
        let b = _mm_cvtepu8_epi16(_mm_cvtsi32_si128(std::ptr::read_unaligned(pptr.add(i).cast::<i32>())));
        let x = _mm_cvtepu8_epi16(_mm_cvtsi32_si128(std::ptr::read_unaligned(sptr.add(i).cast::<i32>())));
        let c3_mb = _mm_sub_epi16(_mm_add_epi16(_mm_add_epi16(c, c), c), b);
        let thresh = _mm_sub_epi16(c3_mb, a);
        let lo = _mm_min_epi16(a, b);
        let hi = _mm_max_epi16(a, b);
        let t0 = _mm_blendv_epi8(lo, c, _mm_cmpgt_epi16(hi, thresh));
        let pred = _mm_blendv_epi8(hi, t0, _mm_cmpgt_epi16(thresh, lo));
        let res16 = _mm_and_si128(_mm_add_epi16(x, pred), mask_ff);
        let packed = _mm_packus_epi16(res16, res16);
        std::ptr::write_unaligned(dptr.add(i).cast::<i32>(), _mm_cvtsi128_si32(packed));
        a = res16;
        c = b;
        i += 4;
    }
}

#[cfg(target_arch = "x86_64")]
#[inline]
#[target_feature(enable = "avx2")]
unsafe fn paeth_step_avx2(
    a: std::arch::x86_64::__m256i,
    b: std::arch::x86_64::__m256i,
    c: std::arch::x86_64::__m256i,
    x_packed: std::arch::x86_64::__m128i,
    mask_ff: std::arch::x86_64::__m256i,
) -> std::arch::x86_64::__m256i {
    use std::arch::x86_64::*;
    let x = _mm256_cvtepu8_epi16(x_packed);
    let c3_mb = _mm256_sub_epi16(_mm256_add_epi16(_mm256_add_epi16(c, c), c), b);
    let thresh = _mm256_sub_epi16(c3_mb, a);
    let lo = _mm256_min_epi16(a, b);
    let hi = _mm256_max_epi16(a, b);
    let gt0 = _mm256_cmpgt_epi16(hi, thresh);
    let gt1 = _mm256_cmpgt_epi16(thresh, lo);
    let t0 = _mm256_blendv_epi8(lo, c, gt0);
    let pred = _mm256_blendv_epi8(hi, t0, gt1);
    _mm256_and_si256(_mm256_add_epi16(x, pred), mask_ff)
}

#[cfg(target_arch = "x86_64")]
#[inline]
#[target_feature(enable = "avx2")]
unsafe fn shift_in_b0_avx2(
    res: std::arch::x86_64::__m256i,
    b0_px: std::arch::x86_64::__m128i,
) -> std::arch::x86_64::__m256i {
    use std::arch::x86_64::*;
    let shifted = _mm256_permute4x64_epi64(res, 0x90);
    let b0_256 = _mm256_castsi128_si256(b0_px);
    _mm256_blend_epi32(shifted, b0_256, 0x03)
}

#[cfg(target_arch = "x86_64")]
#[inline]
#[target_feature(enable = "avx2")]
unsafe fn pack_4px_avx2(res: std::arch::x86_64::__m256i) -> std::arch::x86_64::__m128i {
    use std::arch::x86_64::*;
    let p = _mm256_packus_epi16(res, res);
    let lo = _mm256_castsi256_si128(p);
    let hi = _mm256_extracti128_si256(p, 1);
    _mm_unpacklo_epi64(lo, hi)
}

/// 4-row diagonal wavefront AVX2 Paeth unfilter for 3bpp or 4bpp.
/// Computes 4 consecutive Paeth scanlines simultaneously along anti-diagonals
/// `x + r = t`, feeding each row's output directly into the next row's `b` lane.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn paeth_wave4_avx2<const BPP: usize>(
    prev0: *const u8,
    src: [*const u8; 4],
    dst: [*mut u8; 4],
    w: usize,
) {
    use std::arch::x86_64::*;
    let mask_ff = _mm256_set1_epi16(0xFF);
    let zero = _mm256_setzero_si256();
    let mut a = zero;
    let mut c = zero;

    let load_px = |p: *const u8, col: usize| -> i32 {
        if BPP == 4 || col + 1 < w {
            std::ptr::read_unaligned(p.add(col * BPP).cast::<i32>())
        } else {
            let b0 = *p.add(col * 3) as u32;
            let b1 = *p.add(col * 3 + 1) as u32;
            let b2 = *p.add(col * 3 + 2) as u32;
            (b0 | (b1 << 8) | (b2 << 16)) as i32
        }
    };
    let store_px = |p: *mut u8, col: usize, v: i32| {
        if BPP == 4 || col + 1 < w {
            std::ptr::write_unaligned(p.add(col * BPP).cast::<i32>(), v);
        } else {
            let u = v as u32;
            *p.add(col * 3) = u as u8;
            *p.add(col * 3 + 1) = (u >> 8) as u8;
            *p.add(col * 3 + 2) = (u >> 16) as u8;
        }
    };

    let mut t = 0usize;
    let main_start = 3.min(w);
    while t < main_start {
        let b0 = _mm_cvtepu8_epi16(_mm_cvtsi32_si128(load_px(prev0, t)));
        let b = shift_in_b0_avx2(a, b0);
        let x_packed = _mm_set_epi32(
            0,
            if t >= 2 { load_px(src[2], t - 2) } else { 0 },
            if t >= 1 { load_px(src[1], t - 1) } else { 0 },
            load_px(src[0], t),
        );
        let active_mask = match t {
            0 => _mm256_set_epi64x(0, 0, 0, -1),
            1 => _mm256_set_epi64x(0, 0, -1, -1),
            _ => _mm256_set_epi64x(0, -1, -1, -1),
        };
        let res = _mm256_and_si256(paeth_step_avx2(a, b, c, x_packed, mask_ff), active_mask);
        let packed = pack_4px_avx2(res);
        store_px(dst[0], t, _mm_cvtsi128_si32(packed));
        if t >= 1 { store_px(dst[1], t - 1, _mm_extract_epi32(packed, 1)); }
        if t >= 2 { store_px(dst[2], t - 2, _mm_extract_epi32(packed, 2)); }
        c = _mm256_and_si256(b, active_mask);
        a = res;
        t += 1;
    }

    let main_end = if BPP == 4 { w } else { w.saturating_sub(1) };
    while t < main_end {
        let b0 = _mm_cvtepu8_epi16(_mm_cvtsi32_si128(std::ptr::read_unaligned(prev0.add(t * BPP).cast::<i32>())));
        let b = shift_in_b0_avx2(a, b0);
        let x_packed = _mm_set_epi32(
            std::ptr::read_unaligned(src[3].add((t - 3) * BPP).cast::<i32>()),
            std::ptr::read_unaligned(src[2].add((t - 2) * BPP).cast::<i32>()),
            std::ptr::read_unaligned(src[1].add((t - 1) * BPP).cast::<i32>()),
            std::ptr::read_unaligned(src[0].add(t * BPP).cast::<i32>()),
        );
        let res = paeth_step_avx2(a, b, c, x_packed, mask_ff);
        let packed = pack_4px_avx2(res);
        std::ptr::write_unaligned(dst[0].add(t * BPP).cast::<i32>(), _mm_cvtsi128_si32(packed));
        std::ptr::write_unaligned(dst[1].add((t - 1) * BPP).cast::<i32>(), _mm_extract_epi32(packed, 1));
        std::ptr::write_unaligned(dst[2].add((t - 2) * BPP).cast::<i32>(), _mm_extract_epi32(packed, 2));
        std::ptr::write_unaligned(dst[3].add((t - 3) * BPP).cast::<i32>(), _mm_extract_epi32(packed, 3));
        c = b;
        a = res;
        t += 1;
    }

    while t < w + 3 {
        let b0 = if t < w {
            _mm_cvtepu8_epi16(_mm_cvtsi32_si128(load_px(prev0, t)))
        } else {
            _mm_setzero_si128()
        };
        let b = shift_in_b0_avx2(a, b0);
        let x_packed = _mm_set_epi32(
            if t >= 3 && t - 3 < w { load_px(src[3], t - 3) } else { 0 },
            if t >= 2 && t - 2 < w { load_px(src[2], t - 2) } else { 0 },
            if t >= 1 && t - 1 < w { load_px(src[1], t - 1) } else { 0 },
            if t < w { load_px(src[0], t) } else { 0 },
        );
        let res = paeth_step_avx2(a, b, c, x_packed, mask_ff);
        let packed = pack_4px_avx2(res);
        if t < w { store_px(dst[0], t, _mm_cvtsi128_si32(packed)); }
        if t >= 1 && t - 1 < w { store_px(dst[1], t - 1, _mm_extract_epi32(packed, 1)); }
        if t >= 2 && t - 2 < w { store_px(dst[2], t - 2, _mm_extract_epi32(packed, 2)); }
        if t >= 3 && t - 3 < w { store_px(dst[3], t - 3, _mm_extract_epi32(packed, 3)); }
        c = b;
        a = res;
        t += 1;
    }
}

/// 8-row diagonal wavefront AVX2 Paeth unfilter for 3bpp or 4bpp: runs two
/// independent 4-row `__m256i` chains in parallel to hide SIMD latency.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn paeth_wave8_avx2<const BPP: usize>(
    prev0: *const u8,
    src: [*const u8; 8],
    dst: [*mut u8; 8],
    w: usize,
) {
    use std::arch::x86_64::*;
    let mask_ff = _mm256_set1_epi16(0xFF);
    let zero = _mm256_setzero_si256();
    let mut a0 = zero;
    let mut c0 = zero;
    let mut a1 = zero;
    let mut c1 = zero;

    let load_px = |p: *const u8, col: usize| -> i32 {
        if BPP == 4 || col + 1 < w {
            std::ptr::read_unaligned(p.add(col * BPP).cast::<i32>())
        } else {
            let b0 = *p.add(col * 3) as u32;
            let b1 = *p.add(col * 3 + 1) as u32;
            let b2 = *p.add(col * 3 + 2) as u32;
            (b0 | (b1 << 8) | (b2 << 16)) as i32
        }
    };
    let store_px = |p: *mut u8, col: usize, v: i32| {
        if BPP == 4 || col + 1 < w {
            std::ptr::write_unaligned(p.add(col * BPP).cast::<i32>(), v);
        } else {
            let u = v as u32;
            *p.add(col * 3) = u as u8;
            *p.add(col * 3 + 1) = (u >> 8) as u8;
            *p.add(col * 3 + 2) = (u >> 16) as u8;
        }
    };

    let mut t = 0usize;
    let main_start = 7.min(w);
    while t < main_start {
        let b0_lo = _mm_cvtepu8_epi16(_mm_cvtsi32_si128(load_px(prev0, t)));
        let b0 = shift_in_b0_avx2(a0, b0_lo);
        let a0_lane3 = _mm_srli_si128(_mm256_extracti128_si256(a0, 1), 8);
        let b1 = shift_in_b0_avx2(a1, a0_lane3);
        let xl = _mm_set_epi32(
            if t >= 3 { load_px(src[3], t - 3) } else { 0 },
            if t >= 2 { load_px(src[2], t - 2) } else { 0 },
            if t >= 1 { load_px(src[1], t - 1) } else { 0 },
            load_px(src[0], t),
        );
        let xh = _mm_set_epi32(
            0,
            if t >= 6 { load_px(src[6], t - 6) } else { 0 },
            if t >= 5 { load_px(src[5], t - 5) } else { 0 },
            if t >= 4 { load_px(src[4], t - 4) } else { 0 },
        );
        let m0 = _mm256_set_epi64x(
            if t >= 3 { -1 } else { 0 },
            if t >= 2 { -1 } else { 0 },
            if t >= 1 { -1 } else { 0 },
            -1,
        );
        let m1 = _mm256_set_epi64x(
            0,
            if t >= 6 { -1 } else { 0 },
            if t >= 5 { -1 } else { 0 },
            if t >= 4 { -1 } else { 0 },
        );
        let r0 = _mm256_and_si256(paeth_step_avx2(a0, b0, c0, xl, mask_ff), m0);
        let r1 = _mm256_and_si256(paeth_step_avx2(a1, b1, c1, xh, mask_ff), m1);
        let p0 = pack_4px_avx2(r0);
        let p1 = pack_4px_avx2(r1);
        store_px(dst[0], t, _mm_cvtsi128_si32(p0));
        if t >= 1 { store_px(dst[1], t - 1, _mm_extract_epi32(p0, 1)); }
        if t >= 2 { store_px(dst[2], t - 2, _mm_extract_epi32(p0, 2)); }
        if t >= 3 { store_px(dst[3], t - 3, _mm_extract_epi32(p0, 3)); }
        if t >= 4 { store_px(dst[4], t - 4, _mm_cvtsi128_si32(p1)); }
        if t >= 5 { store_px(dst[5], t - 5, _mm_extract_epi32(p1, 1)); }
        if t >= 6 { store_px(dst[6], t - 6, _mm_extract_epi32(p1, 2)); }
        c0 = _mm256_and_si256(b0, m0);
        c1 = _mm256_and_si256(b1, m1);
        a0 = r0;
        a1 = r1;
        t += 1;
    }

    let main_end = if BPP == 4 { w } else { w.saturating_sub(1) };
    while t < main_end {
        let b0_lo = _mm_cvtepu8_epi16(_mm_cvtsi32_si128(std::ptr::read_unaligned(prev0.add(t * BPP).cast::<i32>())));
        let b0 = shift_in_b0_avx2(a0, b0_lo);
        let a0_lane3 = _mm_srli_si128(_mm256_extracti128_si256(a0, 1), 8);
        let b1 = shift_in_b0_avx2(a1, a0_lane3);
        let xl = _mm_set_epi32(
            std::ptr::read_unaligned(src[3].add((t - 3) * BPP).cast::<i32>()),
            std::ptr::read_unaligned(src[2].add((t - 2) * BPP).cast::<i32>()),
            std::ptr::read_unaligned(src[1].add((t - 1) * BPP).cast::<i32>()),
            std::ptr::read_unaligned(src[0].add(t * BPP).cast::<i32>()),
        );
        let xh = _mm_set_epi32(
            std::ptr::read_unaligned(src[7].add((t - 7) * BPP).cast::<i32>()),
            std::ptr::read_unaligned(src[6].add((t - 6) * BPP).cast::<i32>()),
            std::ptr::read_unaligned(src[5].add((t - 5) * BPP).cast::<i32>()),
            std::ptr::read_unaligned(src[4].add((t - 4) * BPP).cast::<i32>()),
        );
        let r0 = paeth_step_avx2(a0, b0, c0, xl, mask_ff);
        let r1 = paeth_step_avx2(a1, b1, c1, xh, mask_ff);
        let p0 = pack_4px_avx2(r0);
        let p1 = pack_4px_avx2(r1);
        std::ptr::write_unaligned(dst[0].add(t * BPP).cast::<i32>(), _mm_cvtsi128_si32(p0));
        std::ptr::write_unaligned(dst[1].add((t - 1) * BPP).cast::<i32>(), _mm_extract_epi32(p0, 1));
        std::ptr::write_unaligned(dst[2].add((t - 2) * BPP).cast::<i32>(), _mm_extract_epi32(p0, 2));
        std::ptr::write_unaligned(dst[3].add((t - 3) * BPP).cast::<i32>(), _mm_extract_epi32(p0, 3));
        std::ptr::write_unaligned(dst[4].add((t - 4) * BPP).cast::<i32>(), _mm_cvtsi128_si32(p1));
        std::ptr::write_unaligned(dst[5].add((t - 5) * BPP).cast::<i32>(), _mm_extract_epi32(p1, 1));
        std::ptr::write_unaligned(dst[6].add((t - 6) * BPP).cast::<i32>(), _mm_extract_epi32(p1, 2));
        std::ptr::write_unaligned(dst[7].add((t - 7) * BPP).cast::<i32>(), _mm_extract_epi32(p1, 3));
        c0 = b0;
        c1 = b1;
        a0 = r0;
        a1 = r1;
        t += 1;
    }

    while t < w + 7 {
        let b0_lo = if t < w {
            _mm_cvtepu8_epi16(_mm_cvtsi32_si128(load_px(prev0, t)))
        } else {
            _mm_setzero_si128()
        };
        let b0 = shift_in_b0_avx2(a0, b0_lo);
        let a0_lane3 = _mm_srli_si128(_mm256_extracti128_si256(a0, 1), 8);
        let b1 = shift_in_b0_avx2(a1, a0_lane3);
        let xl = _mm_set_epi32(
            if t >= 3 && t - 3 < w { load_px(src[3], t - 3) } else { 0 },
            if t >= 2 && t - 2 < w { load_px(src[2], t - 2) } else { 0 },
            if t >= 1 && t - 1 < w { load_px(src[1], t - 1) } else { 0 },
            if t < w { load_px(src[0], t) } else { 0 },
        );
        let xh = _mm_set_epi32(
            if t >= 7 && t - 7 < w { load_px(src[7], t - 7) } else { 0 },
            if t >= 6 && t - 6 < w { load_px(src[6], t - 6) } else { 0 },
            if t >= 5 && t - 5 < w { load_px(src[5], t - 5) } else { 0 },
            if t >= 4 && t - 4 < w { load_px(src[4], t - 4) } else { 0 },
        );
        let r0 = paeth_step_avx2(a0, b0, c0, xl, mask_ff);
        let r1 = paeth_step_avx2(a1, b1, c1, xh, mask_ff);
        let p0 = pack_4px_avx2(r0);
        let p1 = pack_4px_avx2(r1);
        if t < w { store_px(dst[0], t, _mm_cvtsi128_si32(p0)); }
        if t >= 1 && t - 1 < w { store_px(dst[1], t - 1, _mm_extract_epi32(p0, 1)); }
        if t >= 2 && t - 2 < w { store_px(dst[2], t - 2, _mm_extract_epi32(p0, 2)); }
        if t >= 3 && t - 3 < w { store_px(dst[3], t - 3, _mm_extract_epi32(p0, 3)); }
        if t >= 4 && t - 4 < w { store_px(dst[4], t - 4, _mm_cvtsi128_si32(p1)); }
        if t >= 5 && t - 5 < w { store_px(dst[5], t - 5, _mm_extract_epi32(p1, 1)); }
        if t >= 6 && t - 6 < w { store_px(dst[6], t - 6, _mm_extract_epi32(p1, 2)); }
        if t >= 7 && t - 7 < w { store_px(dst[7], t - 7, _mm_extract_epi32(p1, 3)); }
        c0 = b0;
        c1 = b1;
        a0 = r0;
        a1 = r1;
        t += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{Rgb, Rgba};

    /// Builds a valid PNG for `pixels` (`bpp` = 3 or 4) using per-row PNG
    /// scanline filters `filter_for_row(y)` (0=None, 1=Sub, 2=Up, 3=Avg, 4=Paeth).
    fn make_png_with_filters(pixels: &[u8], w: u32, h: u32, bpp: usize, filter_for_row: impl Fn(usize) -> u8) -> Vec<u8> {
        let lib = libdeflate().expect("libdeflate");
        let row_bytes = w as usize * bpp;
        let stride = row_bytes + 1;
        let mut raw = vec![0u8; stride * h as usize];
        for y in 0..h as usize {
            let filter = filter_for_row(y);
            let cur = &pixels[y * row_bytes..(y + 1) * row_bytes];
            let prev = if y > 0 { Some(&pixels[(y - 1) * row_bytes..y * row_bytes]) } else { None };
            let out = &mut raw[y * stride..(y + 1) * stride];
            out[0] = filter;
            for i in 0..row_bytes {
                let a = if i >= bpp { cur[i - bpp] } else { 0 };
                let b = prev.map_or(0, |p| p[i]);
                let c = if i >= bpp { prev.map_or(0, |p| p[i - bpp]) } else { 0 };
                let pred = match filter {
                    0 => 0,
                    1 => a,
                    2 => b,
                    3 => ((u16::from(a) + u16::from(b)) >> 1) as u8,
                    4 => paeth_stbi(a as i16, b as i16, c as i16),
                    _ => unreachable!(),
                };
                out[1 + i] = cur[i].wrapping_sub(pred);
            }
        }
        let compressed = with_compressor(lib, |comp| {
            let bound = unsafe { (lib.zlib_compress_bound)(comp, raw.len()) };
            let mut zbuf = vec![0u8; bound];
            let n = unsafe { (lib.zlib_compress)(comp, raw.as_ptr().cast(), raw.len(), zbuf.as_mut_ptr().cast(), bound) };
            zbuf.truncate(n);
            zbuf
        })
        .unwrap();
        let mut out = Vec::new();
        out.extend_from_slice(PNG_SIG);
        let mut ihdr = [0u8; 13];
        ihdr[0..4].copy_from_slice(&w.to_be_bytes());
        ihdr[4..8].copy_from_slice(&h.to_be_bytes());
        ihdr[8] = 8;
        ihdr[9] = if bpp == 4 { 6 } else { 2 };
        write_chunk(lib, &mut out, b"IHDR", &ihdr);
        write_chunk(lib, &mut out, b"IDAT", &compressed);
        write_chunk(lib, &mut out, b"IEND", &[]);
        out
    }

    #[test]
    fn decode_matches_image_crate_all_filters() {
        if libdeflate().is_none() {
            return;
        }
        for (w, h) in [(1u32, 1u32), (3, 2), (7, 5), (8, 9), (9, 13), (17, 13), (64, 33)] {
            let rgb = RgbImage::from_fn(w, h, |x, y| {
                Rgb([((x * 37 + y * 13) & 255) as u8, ((x * 11 ^ y * 53) & 255) as u8, ((x * 7 + y * 29 + 91) & 255) as u8])
            });
            for filter in 0u8..=4 {
                let bytes = make_png_with_filters(rgb.as_raw(), w, h, 3, |_| filter);
                let ref_img = jog_codec::png_still(&bytes).unwrap().0.into_rgb8();
                assert_eq!(ref_img.as_raw(), rgb.as_raw());
                let (got, orient) = decode(&bytes, Some(0x123456)).expect("fast png rgb");
                assert_eq!(orient, Orientation::NoTransforms);
                assert_eq!(got.into_rgb8().as_raw(), rgb.as_raw(), "rgb {w}x{h} filter={filter}");
            }
            // Mixed filters (exercises wave8, wave4, and single-row transitions in one image).
            let mixed_rgb = make_png_with_filters(rgb.as_raw(), w, h, 3, |y| match y % 15 {
                0..=8 => 4,
                9 => 2,
                10..=13 => 4,
                _ => (y % 4) as u8,
            });
            let (got_mixed, _) = decode(&mixed_rgb, Some(0x123456)).expect("fast png rgb mixed");
            assert_eq!(got_mixed.into_rgb8().as_raw(), rgb.as_raw(), "rgb mixed {w}x{h}");

            let rgba = RgbaImage::from_fn(w, h, |x, y| {
                let a = if (x + y) % 5 == 0 { 0 } else if (x + y) % 3 == 0 { 255 } else { ((x * 41 + y * 17) & 255) as u8 };
                Rgba([((x * 23 + y * 19) & 255) as u8, ((x * 59 + y * 7) & 255) as u8, ((x * 3 + y * 71) & 255) as u8, a])
            });
            let expected_flat = crate::decode::flatten(DynamicImage::ImageRgba8(rgba.clone()), 0x224466);
            for filter in 0u8..=4 {
                let bytes = make_png_with_filters(rgba.as_raw(), w, h, 4, |_| filter);
                let ref_img = jog_codec::png_still(&bytes).unwrap().0.into_rgba8();
                assert_eq!(ref_img.as_raw(), rgba.as_raw());

                let (got_rgba, _) = decode(&bytes, None).expect("fast png rgba");
                assert_eq!(got_rgba.into_rgba8().as_raw(), rgba.as_raw(), "rgba {w}x{h} filter={filter}");

                let (got_flat, _) = decode(&bytes, Some(0x224466)).expect("fast png rgba flat");
                assert_eq!(got_flat.into_rgb8().as_raw(), expected_flat.as_raw(), "rgba flat {w}x{h} filter={filter}");
            }
            let mixed_rgba = make_png_with_filters(rgba.as_raw(), w, h, 4, |y| match y % 15 {
                0..=8 => 4,
                9 => 3,
                10..=13 => 4,
                _ => (y % 4) as u8,
            });
            let (got_mr, _) = decode(&mixed_rgba, None).expect("fast png rgba mixed");
            assert_eq!(got_mr.into_rgba8().as_raw(), rgba.as_raw(), "rgba mixed {w}x{h}");
            let (got_mf, _) = decode(&mixed_rgba, Some(0x224466)).expect("fast png rgba flat mixed");
            assert_eq!(got_mf.into_rgb8().as_raw(), expected_flat.as_raw(), "rgba flat mixed {w}x{h}");
        }
    }

    #[test]
    fn encode_rgb_fast_round_trips_exact() {
        if libdeflate().is_none() {
            return;
        }
        let rgb = RgbImage::from_fn(300, 200, |x, y| {
            Rgb([((x * 13 + y * 7) & 255) as u8, ((x * 29 ^ y * 17) & 255) as u8, ((x * 3 + y * 43) & 255) as u8])
        });
        let encoded = encode_rgb_fast(&rgb).expect("fast png encode");
        let decoded = jog_codec::load_as(&encoded, image::ImageFormat::Png).unwrap().into_rgb8();
        assert_eq!(decoded.dimensions(), rgb.dimensions());
        assert_eq!(decoded.as_raw(), rgb.as_raw());
    }
}
