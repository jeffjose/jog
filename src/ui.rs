use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::process::Command;
use std::sync::mpsc;

use jog_scale::{Filter, Scaler};
use rayon::prelude::*;

use crate::frame::Frame;

/// Drawing primitives over a window buffer. Everything is clipped.
pub struct Canvas<'a> {
    pixels: &'a mut [u32],
    pub width: i32,
    pub height: i32,
    /// When set, rounded rectangles are drawn only in these rows: the
    /// curved top and bottom of a panel whose middle is laid in whole.
    pub band: Option<std::ops::Range<i32>>,
    /// Which rows have been drawn in, a flag a row, when asked to keep
    /// count: all that has to be looked at to tell what was drawn.
    touched: Option<Vec<bool>>,
    /// How opaque each pixel is, when kept, a byte a pixel: drawn over a
    /// video, what is drawn is handed over with its opacity, kept here as
    /// it is drawn rather than found by drawing it all a second time.
    alpha: Option<&'a mut [u8]>,
    /// The pixels were handed out whole, and what was done to them is not
    /// known: the opacity kept says nothing of them.
    raw: bool,
}

/// `a` taken `amount`/256 of the way to `to`, as a blend takes a pixel.
#[inline(always)]
fn toward(a: u8, to: u8, amount: u32) -> u8 {
    ((u32::from(a) * (256 - amount) + u32::from(to) * amount) >> 8) as u8
}

/// Scales a pixel's brightness by `amount`/256 (faster special case of `mix(0, b, amount)`).
#[inline(always)]
fn scale_color(b: u32, amount: u32) -> u32 {
    ((((b & 0xFF00FF) * amount) >> 8) & 0xFF00FF) | ((((b & 0x00FF00) * amount) >> 8) & 0x00FF00)
}

impl<'a> Canvas<'a> {
    pub fn new(pixels: &'a mut [u32], width: u32, height: u32) -> Self {
        Canvas { pixels, width: width as i32, height: height as i32, band: None, touched: None, alpha: None, raw: false }
    }

    /// One that keeps how opaque each pixel is in `alpha`, as it draws.
    pub fn keeping_alpha(mut self, alpha: &'a mut [u8]) -> Self {
        self.alpha = (alpha.len() == self.pixels.len()).then_some(alpha);
        self
    }

    /// Whether the pixels were handed out whole while the opacity was
    /// kept: then it cannot be gone by.
    pub fn raw_used(&self) -> bool {
        self.raw
    }

    /// Whether this canvas is tracking per-pixel opacity.
    pub fn has_alpha(&self) -> bool {
        self.alpha.is_some()
    }

    /// Read-only view of the canvas pixels (does not mark the canvas touched or raw).
    pub fn pixels(&self) -> &[u32] {
        self.pixels
    }

    /// The opacity of a rectangle's pixels on the canvas taken `amount`/256
    /// of the way to `to`: set to it, at 256.
    fn alpha_rect(&mut self, x: i32, y: i32, w: i32, h: i32, to: u8, amount: u32) {
        let Some(alpha) = self.alpha.as_deref_mut() else { return };
        let (x0, x1) = (x.clamp(0, self.width) as usize, (x + w).clamp(0, self.width) as usize);
        let (y0, y1) = (y.clamp(0, self.height) as usize, (y + h).clamp(0, self.height) as usize);
        let width = self.width.max(1) as usize;
        for row in alpha.chunks_exact_mut(width).skip(y0).take(y1.saturating_sub(y0)) {
            let row = &mut row[x0..x1.max(x0)];
            match amount >= 256 {
                true => row.fill(to),
                false => row.iter_mut().for_each(|a| *a = toward(*a, to, amount)),
            }
        }
    }

    /// One pixel's opacity, as `alpha_rect` does a rectangle's; the pixel
    /// on the canvas.
    fn alpha_at(&mut self, x: i32, y: i32, to: u8, amount: u32) {
        if let Some(alpha) = self.alpha.as_deref_mut() {
            let a = &mut alpha[(y * self.width + x) as usize];
            *a = if amount >= 256 { to } else { toward(*a, to, amount) };
        }
    }

    /// One that keeps count of the rows drawn in.
    pub fn counting(mut self) -> Self {
        self.touched = Some(vec![false; self.height.max(0) as usize]);
        self
    }

    /// Which rows were drawn in, a flag a row; none when not counted.
    pub fn touched(self) -> Option<Vec<bool>> {
        self.touched
    }

    /// Rows `y0` to `y1` drawn in, as much of them as is on the canvas.
    fn touch(&mut self, y0: i32, y1: i32) {
        if let Some(rows) = &mut self.touched {
            let (y0, y1) = (y0.max(0) as usize, y1.clamp(0, self.height) as usize);
            if y0 < y1 {
                rows[y0..y1].fill(true);
            }
        }
    }

    /// Rows of the part of a rectangle that is on the canvas.
    fn rows(&mut self, x: i32, y: i32, w: i32, h: i32) -> impl Iterator<Item = &mut [u32]> {
        let (x0, x1) = (x.clamp(0, self.width) as usize, (x + w).clamp(0, self.width) as usize);
        let (y0, y1) = (y.clamp(0, self.height) as usize, (y + h).clamp(0, self.height) as usize);
        if x0 < x1 {
            self.touch(y0 as i32, y1 as i32);
        }
        let rows = self.pixels.chunks_exact_mut(self.width.max(1) as usize);
        rows.skip(y0).take(y1.saturating_sub(y0)).map(move |row| &mut row[x0..x1.max(x0)])
    }

    /// `rows`, each with its row of opacities when they are kept.
    fn rows_and_alpha(&mut self, x: i32, y: i32, w: i32, h: i32) -> impl Iterator<Item = (&mut [u32], Option<&mut [u8]>)> {
        let (x0, x1) = (x.clamp(0, self.width) as usize, (x + w).clamp(0, self.width) as usize);
        let (y0, y1) = (y.clamp(0, self.height) as usize, (y + h).clamp(0, self.height) as usize);
        if x0 < x1 {
            self.touch(y0 as i32, y1 as i32);
        }
        let (width, count) = (self.width.max(1) as usize, y1.saturating_sub(y0));
        let pixels = self.pixels.chunks_exact_mut(width).skip(y0).take(count).map(move |row| &mut row[x0..x1.max(x0)]);
        let mut alpha = self.alpha.as_deref_mut().map(|alpha| alpha.chunks_exact_mut(width).skip(y0).take(count).map(move |row| &mut row[x0..x1.max(x0)]));
        pixels.map(move |row| (row, alpha.as_mut().and_then(Iterator::next)))
    }

    pub fn fill(&mut self, x: i32, y: i32, w: i32, h: i32, color: u32) {
        for (row, alpha) in self.rows_and_alpha(x, y, w, h) {
            row.fill(color);
            if let Some(alpha) = alpha {
                alpha.fill(255);
            }
        }
    }

    /// What is in a rectangle now, to be laid back over it with `dissolve`;
    /// with the opacity kept, that too, in the byte above the colors.
    pub fn copy(&mut self, x: i32, y: i32, w: i32, h: i32) -> Vec<u32> {
        let mut out = Vec::with_capacity(w.max(0) as usize * h.max(0) as usize);
        for (row, alpha) in self.rows_and_alpha(x, y, w, h) {
            match alpha {
                Some(alpha) => out.extend(row.iter().zip(alpha.iter()).map(|(pixel, a)| pixel & 0xFFFFFF | u32::from(*a) << 24)),
                None => out.extend_from_slice(row),
            }
        }
        out
    }

    /// Lays what `copy` took from this same rectangle back over it,
    /// `amount`/256 opaque: one picture giving way to another.
    pub fn dissolve(&mut self, x: i32, y: i32, w: i32, h: i32, was: &[u32], amount: u32) {
        if amount >= 256 {
            return self.paste(x, y, w, h, was);
        }
        let mut rest = was;
        for (row, alpha) in self.rows_and_alpha(x, y, w, h) {
            let n = row.len().min(rest.len());
            mix_slice(&mut row[..n], &rest[..n], amount);
            if let Some(alpha) = alpha {
                for (a, was) in alpha[..n].iter_mut().zip(rest) {
                    *a = toward(*a, (was >> 24) as u8, amount);
                }
            }
            rest = &rest[n..];
        }
    }

    /// Lays what `copy` took back over the same rectangle, as it was: a
    /// row at a time, which is a plain copy of memory.
    pub fn paste(&mut self, x: i32, y: i32, w: i32, h: i32, was: &[u32]) {
        let mut rest = was;
        for (row, alpha) in self.rows_and_alpha(x, y, w, h) {
            let n = row.len().min(rest.len());
            match alpha {
                Some(alpha) => {
                    for ((pixel, a), was) in row[..n].iter_mut().zip(alpha.iter_mut()).zip(rest) {
                        (*pixel, *a) = (was & 0xFFFFFF, (was >> 24) as u8);
                    }
                }
                None => row[..n].copy_from_slice(&rest[..n]),
            }
            rest = &rest[n..];
        }
    }

    /// Lays pixels `was_w` wide, copied from a rectangle of another size,
    /// at the top left of this one: as much as fits, the rest left as it is.
    pub fn paste_from(&mut self, x: i32, y: i32, w: i32, h: i32, was: &[u32], was_w: i32) {
        let n = w.min(was_w).max(0) as usize;
        let was_w = was_w.max(1) as usize;
        for (row, from) in self.rows(x, y, n as i32, h).zip(was.chunks_exact(was_w)) {
            let n = row.len().min(n);
            row[..n].copy_from_slice(&from[..n]);
        }
        // What is laid there is a picture of its own: opaque.
        self.alpha_rect(x, y, n as i32, h.min((was.len() / was_w) as i32), 255, 256);
    }

    /// Draws `frame` scaled to a rectangle, on every core: made larger, by
    /// blending the pixels either side, which blurs where the nearest alone
    /// would show as blocks; made smaller, by the nearest. Rougher than
    /// `image` and several times as quick, which is the right trade for a
    /// picture on the move.
    pub fn image_fast(&mut self, frame: &Frame, x: i32, y: i32, w: i32, h: i32) {
        let (sw, sh) = (frame.width as usize, frame.height as usize);
        let (x0, x1) = (x.max(0), (x + w).min(self.width));
        let (y0, y1) = (y.max(0), (y + h).min(self.height));
        if w <= 0 || h <= 0 || x0 >= x1 || y0 >= y1 || sw == 0 || sh == 0 || frame.pixels.len() < sw * sh {
            return;
        }
        let larger = w as usize > sw;
        let width = self.width as usize;
        let x0u = x0 as usize;
        let x1u = x1 as usize;
        self.touch(y0, y1);
        self.alpha_rect(x0, y0, x1 - x0, y1 - y0, 255, 256);
        let slice = &mut self.pixels[y0 as usize * width..y1 as usize * width];
        let area = (x1u - x0u) * (y1 - y0) as usize;
        if larger {
            let columns: Vec<(u32, u32, u32)> = (x0..x1)
                .map(|px| {
                    let at = i64::from(px - x) * 256 * sw as i64 / i64::from(w);
                    let first = ((at >> 8) as usize).min(sw - 1);
                    (first as u32, (first + 1).min(sw - 1) as u32, (at & 255) as u32)
                })
                .collect();
            let draw_row = |(row_idx, row): (usize, &mut [u32])| {
                let dy = y0 + row_idx as i32 - y;
                let at = i64::from(dy) * 256 * sh as i64 / i64::from(h);
                let first = ((at >> 8) as usize).min(sh - 1);
                let (second, down) = ((first + 1).min(sh - 1), (at & 255) as u32);
                let upper = &frame.pixels[first * sw..(first + 1) * sw];
                let lower = &frame.pixels[second * sw..(second + 1) * sw];
                let out = &mut row[x0u..x1u];
                // SAFETY: `first` and `right` are clamped `< sw == upper.len() == lower.len()`.
                unsafe {
                    let uptr = upper.as_ptr();
                    let lptr = lower.as_ptr();
                    for (pixel, &(left, right, across)) in out.iter_mut().zip(&columns) {
                        *pixel = mix(
                            mix(*uptr.add(left as usize), *uptr.add(right as usize), across),
                            mix(*lptr.add(left as usize), *lptr.add(right as usize), across),
                            down,
                        );
                    }
                }
            };
            if area >= SHARE {
                slice.par_chunks_exact_mut(width).enumerate().for_each(draw_row);
            } else {
                slice.chunks_exact_mut(width).enumerate().for_each(draw_row);
            }
        } else {
            let columns: Vec<u32> = (x0..x1)
                .map(|px| {
                    let at = i64::from(px - x) * 256 * sw as i64 / i64::from(w);
                    ((at >> 8) as usize).min(sw - 1) as u32
                })
                .collect();
            let draw_row = |(row_idx, row): (usize, &mut [u32])| {
                let dy = y0 + row_idx as i32 - y;
                let at = i64::from(dy) * 256 * sh as i64 / i64::from(h);
                let first = ((at >> 8) as usize).min(sh - 1);
                let upper = &frame.pixels[first * sw..(first + 1) * sw];
                let out = &mut row[x0u..x1u];
                // SAFETY: `left` is clamped `< sw == upper.len()`.
                unsafe {
                    let uptr = upper.as_ptr();
                    for (pixel, &left) in out.iter_mut().zip(&columns) {
                        *pixel = *uptr.add(left as usize);
                    }
                }
            };
            if area >= SHARE {
                slice.par_chunks_exact_mut(width).enumerate().for_each(draw_row);
            } else {
                slice.chunks_exact_mut(width).enumerate().for_each(draw_row);
            }
        }
    }

    /// Everything on the canvas.
    pub fn all(&mut self) -> &mut [u32] {
        self.touch(0, self.height);
        self.raw |= self.alpha.is_some();
        self.pixels
    }

    /// Draws `frame` as `image` does, with rounded corners, whatever lies
    /// behind it showing through outside the curve.
    pub fn image_rounded(&mut self, frame: &Frame, x: i32, y: i32, w: i32, h: i32, radius: i32) {
        let radius = radius.min(w / 2).min(h / 2).max(0);
        // Only the four corner squares need keeping, to be put back.
        let corners = [(x, y), (x + w - radius, y), (x, y + h - radius), (x + w - radius, y + h - radius)];
        let behind: Vec<Vec<u32>> = corners.iter().map(|&(cx, cy)| self.copy(cx, cy, radius, radius)).collect();
        self.image(frame, x, y, w, h);
        for (&(cx, cy), was) in corners.iter().zip(&behind) {
            // A corner partly off the window is left square.
            if was.len() != (radius * radius) as usize {
                continue;
            }
            for (at, was) in was.iter().enumerate() {
                let (px, py) = (cx + at as i32 % radius, cy + at as i32 / radius);
                let outside = 1.0 - rounded_cover(px, py, x, y, w, h, radius, 0.0);
                // As it was: its opacity too, kept in the byte above.
                self.cover_toward(px, py, *was, (outside * 256.0) as u32, (*was >> 24) as u8);
            }
        }
    }

    /// Darkens a rectangle more and more towards its bottom, from all of
    /// the brightness kept at the top to `keep`/256 of it. The change is
    /// spread by a fine pattern, so that it shows no steps.
    pub fn fade_down(&mut self, x: i32, y: i32, w: i32, h: i32, keep: u32) {
        // An ordered dither: which of two neighboring levels a pixel
        // takes depends on where it is in a 4 x 4 tile.
        const TILE: [[u32; 4]; 4] = [[0, 8, 2, 10], [12, 4, 14, 6], [3, 11, 1, 9], [15, 7, 13, 5]];
        let top = y.clamp(0, self.height);
        let (x0, x1) = (x.clamp(0, self.width) as usize, (x + w).clamp(0, self.width) as usize);
        let (y0, y1) = (y.clamp(0, self.height) as usize, (y + h).clamp(0, self.height) as usize);
        let width = self.width.max(1) as usize;
        // Across the whole of a wide window, under the seek bar, this is
        // most of a million pixels on every frame: a row per core, and
        // the level worked out once for the row, in sixteenths, so that
        // the dither is a whole number added.
        self.touch(y0 as i32, y1 as i32);
        let amounts = |row: usize| -> [u32; 4] {
            let down = (f64::from(top + row as i32 - y) / f64::from(h.max(1))).clamp(0.0, 1.0);
            // Gently at first and at the last, as a shadow falls off.
            let eased = down * down * (3.0 - 2.0 * down);
            let level = ((256.0 - (256.0 - f64::from(keep)) * eased) * 16.0) as u32;
            let tile = &TILE[(top as usize + row) % 4];
            std::array::from_fn(|column| ((level + tile[column]) / 16).min(256))
        };
        let y1 = y1.max(y0);
        let x1 = x1.max(x0);
        if y0 >= y1 || x0 >= x1 {
            return;
        }
        let area = (x1 - x0) * (y1 - y0);
        if let Some(alpha) = self.alpha.as_deref_mut() {
            let work = |(row, (pixels, alpha_row)): (usize, (&mut [u32], &mut [u8]))| {
                let amounts = amounts(row);
                fade_row_u32(&mut pixels[x0..x1], amounts);
                for (column, a) in alpha_row[x0..x1].iter_mut().enumerate() {
                    *a = toward(*a, 255, 256 - amounts[column & 3]);
                }
            };
            if area >= SHARE {
                let rows = self.pixels[y0 * width..y1 * width].par_chunks_exact_mut(width);
                let arows = alpha[y0 * width..y1 * width].par_chunks_exact_mut(width);
                rows.zip(arows).enumerate().for_each(work);
            } else {
                let rows = self.pixels[y0 * width..y1 * width].chunks_exact_mut(width);
                let arows = alpha[y0 * width..y1 * width].chunks_exact_mut(width);
                rows.zip(arows).enumerate().for_each(work);
            }
        } else if area >= SHARE {
            self.pixels[y0 * width..y1 * width].par_chunks_exact_mut(width).enumerate().for_each(|(row, pixels)| {
                fade_row_u32(&mut pixels[x0..x1], amounts(row));
            });
        } else {
            self.pixels[y0 * width..y1 * width].chunks_exact_mut(width).enumerate().for_each(|(row, pixels)| {
                fade_row_u32(&mut pixels[x0..x1], amounts(row));
            });
        }
    }

    /// Darkens a rectangle, keeping `keep`/256 of the brightness.
    pub fn shade(&mut self, x: i32, y: i32, w: i32, h: i32, keep: u32) {
        let keep = keep.min(256);
        let inv = 256 - keep;
        let (x0, x1) = (x.clamp(0, self.width) as usize, (x + w).clamp(0, self.width) as usize);
        let (y0, y1) = (y.clamp(0, self.height) as usize, (y + h).clamp(0, self.height) as usize);
        if x0 >= x1 || y0 >= y1 {
            return;
        }
        self.touch(y0 as i32, y1 as i32);
        let width = self.width.max(1) as usize;
        let area = (x1 - x0) * (y1 - y0);
        if let Some(alpha) = self.alpha.as_deref_mut() {
            let work = |(row, arow): (&mut [u32], &mut [u8])| {
                scale_color_slice(&mut row[x0..x1], keep);
                for a in &mut arow[x0..x1] {
                    *a = toward(*a, 255, inv);
                }
            };
            if area >= SHARE {
                self.pixels[y0 * width..y1 * width]
                    .par_chunks_exact_mut(width)
                    .zip(alpha[y0 * width..y1 * width].par_chunks_exact_mut(width))
                    .for_each(work);
            } else {
                self.pixels[y0 * width..y1 * width]
                    .chunks_exact_mut(width)
                    .zip(alpha[y0 * width..y1 * width].chunks_exact_mut(width))
                    .for_each(work);
            }
        } else if area >= SHARE {
            self.pixels[y0 * width..y1 * width].par_chunks_exact_mut(width).for_each(|row| {
                scale_color_slice(&mut row[x0..x1], keep);
            });
        } else {
            self.pixels[y0 * width..y1 * width].chunks_exact_mut(width).for_each(|row| {
                scale_color_slice(&mut row[x0..x1], keep);
            });
        }
    }

    /// Blends in a bar with fully rounded ends, `amount`/256 opaque. Only the
    /// leftmost `upto` pixels of its width are drawn, which is how a
    /// progress bar fills the same shape as its track.
    #[allow(clippy::too_many_arguments)]
    pub fn pill(&mut self, x: i32, y: i32, w: i32, h: i32, color: u32, amount: u32, upto: i32) {
        let radius = f64::from(h) / 2.0;
        let stride = self.width.max(1) as usize;
        let amount = amount.min(256);
        for row in 0..h.max(0) {
            let py = y + row;
            if py < 0 || py >= self.height {
                continue;
            }
            // How far the rounded end cuts into this row.
            let from_middle = f64::from(row) + 0.5 - radius;
            let inset = (radius - (radius * radius - from_middle * from_middle).max(0.0).sqrt()).round() as i32;
            let left = (x + inset).max(0);
            let right = (x + w - inset).min(x + upto).min(self.width);
            if left >= right {
                continue;
            }
            self.touch(py, py + 1);
            let base = py as usize * stride;
            let span = base + left as usize..base + right as usize;
            if amount >= 256 {
                self.pixels[span.clone()].fill(color);
            } else {
                mix_const_slice(&mut self.pixels[span.clone()], color, amount);
            }
            if let Some(alpha) = self.alpha.as_deref_mut() {
                if amount >= 256 {
                    alpha[span].fill(255);
                } else {
                    for a in &mut alpha[span] {
                        *a = toward(*a, 255, amount);
                    }
                }
            }
        }
    }

    /// Fills a triangle pointing right, the "play" symbol, in a square of
    /// side `size` with its top-left at `(x, y)`.
    pub fn play_symbol(&mut self, x: i32, y: i32, size: i32, color: u32) {
        for row in 0..size {
            // Widest at the middle row, a point at the right.
            let from_middle = (2 * row + 1 - size).abs();
            self.fill(x, y + row, size - from_middle, 1, color);
        }
    }

    /// Fills two upright bars, the "pause" symbol, in the same square.
    pub fn pause_symbol(&mut self, x: i32, y: i32, size: i32, color: u32) {
        let bar = size / 3;
        self.fill(x, y, bar, size, color);
        self.fill(x + size - bar, y, bar, size, color);
    }

    /// Paints `color` over the corners of a rectangle, outside a curve of
    /// `radius`, so that what was drawn in it has rounded corners. `color`
    /// is whatever lies behind it. Uses 4-way corner symmetry and caches the
    /// corner coverage mask for the active radius so grids never recompute
    /// thousands of `sqrt`s per frame.
    pub fn round_off(&mut self, x: i32, y: i32, w: i32, h: i32, radius: i32, color: u32) {
        let radius = radius.min(w / 2).min(h / 2);
        if radius <= 0 {
            return;
        }
        std::thread_local! {
            static CORNER: std::cell::RefCell<(i32, Vec<(i32, i32, u32)>)> = const { std::cell::RefCell::new((0, Vec::new())) };
        }
        CORNER.with(|cell| {
            let mut cache = cell.borrow_mut();
            if cache.0 != radius {
                cache.0 = radius;
                cache.1.clear();
                let r = f64::from(radius);
                for dy in 0..radius {
                    let yd = (r - (f64::from(dy) + 0.5)).max(0.0);
                    let yd2 = yd * yd;
                    for dx in 0..radius {
                        let xd = (r - (f64::from(dx) + 0.5)).max(0.0);
                        let outside = (xd * xd + yd2).sqrt() - r;
                        let inside = (0.5 - outside).clamp(0.0, 1.0);
                        let amt = ((1.0 - inside) * 256.0) as u32;
                        if amt == 0 {
                            break;
                        }
                        cache.1.push((dx, dy, amt));
                    }
                }
            }
            for &(dx, dy, amt) in &cache.1 {
                let (lx, rx) = (x + dx, x + w - 1 - dx);
                let (ty, by) = (y + dy, y + h - 1 - dy);
                self.cover(lx, ty, color, amt);
                self.cover(rx, ty, color, amt);
                self.cover(lx, by, color, amt);
                self.cover(rx, by, color, amt);
            }
        });
    }

    /// An outline `thickness` wide with rounded corners, `radius` being
    /// that of its outer edge.
    #[allow(clippy::too_many_arguments)]
    pub fn round_outline(&mut self, x: i32, y: i32, w: i32, h: i32, radius: i32, thickness: i32, color: u32) {
        self.round_ring(x, y, w, h, radius, thickness, color, 256);
    }

    /// A soft shadow under a rounded rectangle, `depth` pixels deep and
    /// falling a little below it: rings of black, fainter outwards, drawn
    /// only around it, as what is drawn over it hides the rest.
    #[allow(clippy::too_many_arguments)]
    pub fn soft_shadow(&mut self, x: i32, y: i32, w: i32, h: i32, radius: i32, depth: i32) {
        let drop = depth / 3;
        let depth = depth.max(1);
        // From as far in as it falls, so that it meets the edge it falls from.
        for out in 1 - drop..=depth {
            let amount = 44 * (depth + 1 - out.max(1)) / (depth + 1);
            self.round_ring(x - out, y - out + drop, w + 2 * out, h + 2 * out, radius + out, 1, 0x000000, amount as u32);
        }
    }

    /// `round_outline`, `amount`/256 opaque.
    #[allow(clippy::too_many_arguments)]
    pub fn round_ring(&mut self, x: i32, y: i32, w: i32, h: i32, radius: i32, thickness: i32, color: u32, amount: u32) {
        if w <= 0 || h <= 0 || thickness <= 0 || amount == 0 {
            return;
        }
        let band = radius.max(thickness);
        let only = self.band.clone();
        // Between the corners, the ring is only near the top and bottom
        // edges: further in than its thickness and the half pixel blended
        // at its edge, nothing. A pill is all corner rows, and its shadow
        // many rings, each gone over whole before, for nothing in most.
        let (half_w, t) = (f64::from(w) / 2.0, f64::from(thickness));
        let corner = f64::from(radius).clamp(0.0, half_w.min(f64::from(h) / 2.0).max(0.0));
        let reach = (half_w - corner).min(half_w - t - 0.5);
        let middle = f64::from(x) + half_w;
        let clear = (reach >= 0.0).then(|| ((middle - reach - 0.5).ceil() as i32, (middle + reach - 0.5).floor() as i32 + 1));
        let y_start = y.max(0);
        let y_end = (y + h).min(self.height);
        for py in (y_start..y_end).filter(|py| only.as_ref().is_none_or(|rows| rows.contains(py))) {
            // Away from the top and bottom only the two sides have any.
            let full = py < y + band || py >= y + h - band;
            let in_from_edge = (f64::from(py - y) + 0.5).min(f64::from(y + h - py) - 0.5);
            let spans = match (full, clear) {
                (true, Some((from, to))) if in_from_edge >= t + 0.5 => [(x, from.max(x)), (to.max(from).min(x + w), x + w)],
                (true, _) => [(x, x + w), (0, 0)],
                (false, _) => [(x, x + thickness), (x + w - thickness, x + w)],
            };
            // Out from the middle, the edge's distance grows by at most a
            // pixel a pixel: well inside the ring's inner edge, as many
            // pixels as there is room for are passed over; past its outer
            // edge, nothing further out has any. Exact while the inner edge
            // is the outer one moved in, as with a corner no tighter than
            // the ring is thick.
            if corner >= t && spans[1].0 > spans[0].1 {
                let inner = -(t + 0.5);
                for (start, end, step) in [(spans[0].1 - 1, spans[0].0 - 1, -1), (spans[1].0, spans[1].1, 1)] {
                    let mut px = start;
                    while px != end && (px - end) * step < 0 {
                        let outside = rounded_outside(px, py, x, y, w, h, radius, 0.0);
                        if outside >= 0.5 {
                            break;
                        }
                        if outside <= inner {
                            px += step * ((inner - outside).floor() as i32 + 1);
                            continue;
                        }
                        // When `corner >= t`, the inset SDF equals `outside + t`
                        // everywhere in this region, avoiding two extra `sqrt`s.
                        let outer_cov = (0.5 - outside).clamp(0.0, 1.0);
                        let inner_cov = (0.5 - (outside + t)).clamp(0.0, 1.0);
                        let cov = outer_cov - inner_cov;
                        self.cover(px, py, color, (cov * f64::from(amount)) as u32);
                        px += step;
                    }
                }
                continue;
            }
            // Fast path for the straight vertical sides between top/bottom corner bands:
            // every pixel in `[x, x + thickness)` and `[x + w - thickness, x + w)` has
            // exact coverage 1.0 (when `2 * thickness <= w` and `corner <= band`),
            // avoiding per-pixel `rounded_outside` + `sqrt`.
            if !full && 2 * thickness <= w {
                let amt = amount.min(256);
                let stride = self.width as usize;
                let base = py as usize * stride;
                for (from, to) in [(x, x + thickness), (x + w - thickness, x + w)] {
                    let l = from.max(0) as usize;
                    let r = to.min(self.width) as usize;
                    if l < r {
                        self.touch(py, py + 1);
                        let slice = &mut self.pixels[base + l..base + r];
                        if amt >= 256 {
                            slice.fill(color);
                        } else if color == 0 {
                            scale_color_slice(slice, 256 - amt);
                        } else {
                            mix_const_slice(slice, color, amt);
                        }
                        if let Some(alpha) = self.alpha.as_deref_mut() {
                            let aslice = &mut alpha[base + l..base + r];
                            if amt >= 256 {
                                aslice.fill(255);
                            } else {
                                for a in aslice {
                                    *a = toward(*a, 255, amt);
                                }
                            }
                        }
                    }
                }
                continue;
            }
            // Fast path for top/bottom straight horizontal bars of `full` rows:
            // between `x + band` and `x + w - band`, `across <= -0.5` so the SDF
            // depends only on `in_from_edge`, constant across the whole middle span.
            if full && corner >= t && spans[1].0 == 0 && w > 2 * band && in_from_edge < t + 0.5 {
                let mid_l = (x + band).max(0);
                let mid_r = (x + w - band).min(self.width);
                if mid_l < mid_r {
                    let outside = -in_from_edge;
                    let outer_cov = (0.5 - outside).clamp(0.0, 1.0);
                    let inner_cov = (0.5 - (outside + t)).clamp(0.0, 1.0);
                    let amt = ((outer_cov - inner_cov) * f64::from(amount)) as u32;
                    if amt > 0 {
                        let stride = self.width as usize;
                        let base = py as usize * stride;
                        let l = mid_l as usize;
                        let r = mid_r as usize;
                        self.touch(py, py + 1);
                        let slice = &mut self.pixels[base + l..base + r];
                        if amt >= 256 {
                            slice.fill(color);
                        } else if color == 0 {
                            scale_color_slice(slice, 256 - amt);
                        } else {
                            mix_const_slice(slice, color, amt);
                        }
                        if let Some(alpha) = self.alpha.as_deref_mut() {
                            let aslice = &mut alpha[base + l..base + r];
                            if amt >= 256 {
                                aslice.fill(255);
                            } else {
                                for a in aslice {
                                    *a = toward(*a, 255, amt);
                                }
                            }
                        }
                    }
                    // Only compute corner SDFs for the left and right corner caps.
                    for (from, to) in [(x, x + band), (x + w - band, x + w)] {
                        for px in from.max(0)..to.min(self.width) {
                            let outside = rounded_outside(px, py, x, y, w, h, radius, 0.0);
                            let outer_cov = (0.5 - outside).clamp(0.0, 1.0);
                            let inner_cov = (0.5 - (outside + t)).clamp(0.0, 1.0);
                            let ring = outer_cov - inner_cov;
                            self.cover(px, py, color, (ring * f64::from(amount)) as u32);
                        }
                    }
                    continue;
                }
            }
            for (from, to) in spans {
                for px in from.max(0)..to.min(self.width) {
                    let outside = rounded_outside(px, py, x, y, w, h, radius, 0.0);
                    let outer_cov = (0.5 - outside).clamp(0.0, 1.0);
                    let inner_cov = if corner >= t {
                        (0.5 - (outside + t)).clamp(0.0, 1.0)
                    } else {
                        rounded_cover(px, py, x, y, w, h, radius, t)
                    };
                    let ring = outer_cov - inner_cov;
                    self.cover(px, py, color, (ring * f64::from(amount)) as u32);
                }
            }
        }
    }

    /// A filled rectangle with rounded corners, `amount`/256 opaque.
    #[allow(clippy::too_many_arguments)]
    pub fn round_fill(&mut self, x: i32, y: i32, w: i32, h: i32, radius: i32, color: u32, amount: u32) {
        if w <= 0 || h <= 0 || amount == 0 {
            return;
        }
        let radius = radius.clamp(0, w.min(h) / 2);
        let amount = amount.min(256);
        let only = self.band.clone();
        let stride = self.width.max(1) as usize;
        let y_start = y.max(0);
        let y_end = (y + h).min(self.height);
        for py in (y_start..y_end).filter(|py| only.as_ref().is_none_or(|rows| rows.contains(py))) {
            // Only the ends of the rows at the top and bottom curve; the
            // rest of every row is plain.
            let curved = py < y + radius || py >= y + h - radius;
            let mut inset = 0;
            if curved && radius > 0 {
                // Exploit left-right symmetry: compute cover once per `dx` and
                // stop early as soon as pixels reach full interior coverage (1.0).
                let mut dx = 0;
                while dx < radius {
                    let cover = rounded_cover(x + dx, py, x, y, w, h, radius, 0.0);
                    if cover >= 1.0 {
                        break;
                    }
                    let amt = (cover * f64::from(amount)) as u32;
                    if amt > 0 {
                        self.cover(x + dx, py, color, amt);
                        let rx = x + w - 1 - dx;
                        if rx != x + dx {
                            self.cover(rx, py, color, amt);
                        }
                    }
                    dx += 1;
                }
                inset = dx;
            }
            let left = (x + inset).max(0);
            let right = (x + w - inset).min(self.width);
            if left < right {
                self.touch(py, py + 1);
                let base = py as usize * stride;
                let span = base + left as usize..base + right as usize;
                if amount >= 256 {
                    self.pixels[span.clone()].fill(color);
                } else if color == 0 {
                    scale_color_slice(&mut self.pixels[span.clone()], 256 - amount);
                } else {
                    mix_const_slice(&mut self.pixels[span.clone()], color, amount);
                }
                if let Some(alpha) = self.alpha.as_deref_mut() {
                    if amount >= 256 {
                        alpha[span].fill(255);
                    } else {
                        for a in &mut alpha[span] {
                            *a = toward(*a, 255, amount);
                        }
                    }
                }
            }
        }
    }

    fn cover(&mut self, x: i32, y: i32, color: u32, amount: u32) {
        self.cover_toward(x, y, color, amount, 255);
    }

    /// `cover`, the pixel's opacity taken toward `to` as its color is.
    fn cover_toward(&mut self, x: i32, y: i32, color: u32, amount: u32, to: u8) {
        if amount > 0 && x >= 0 && y >= 0 && x < self.width && y < self.height {
            self.touch(y, y + 1);
            let amt = amount.min(256);
            let pixel = &mut self.pixels[(y * self.width + x) as usize];
            *pixel = if color == 0 { scale_color(*pixel, 256 - amt) } else { mix(*pixel, color, amt) };
            self.alpha_at(x, y, to, amt);
        }
    }

    /// Draws `frame` scaled to exactly fill a rectangle: filtered when it
    /// is shrunk, which thumbnails usually are, and by repeating pixels
    /// when it is enlarged.
    pub fn image(&mut self, frame: &Frame, x: i32, y: i32, w: i32, h: i32) {
        if w <= 0 || h <= 0 {
            return;
        }
        let shrunk;
        let (source, sw): (&[u32], usize) = match shrink(frame, w as u32, h as u32) {
            Some(pixels) => {
                shrunk = pixels;
                (&shrunk, w as usize)
            }
            None => (&frame.pixels, frame.width as usize),
        };
        let sh = source.len() / sw.max(1);
        let (x0, x1) = (x.max(0), (x + w).min(self.width));
        let (y0, y1) = (y.max(0), (y + h).min(self.height));
        if x0 >= x1 || y0 >= y1 {
            return;
        }
        let width = self.width as usize;
        let exact = sw == w as usize && sh == h as usize;
        let columns: Vec<usize> = if exact {
            Vec::new()
        } else {
            (0..w).map(|dx| (i64::from(dx) * sw as i64 / i64::from(w)) as usize).collect()
        };
        let draw_row = |row: usize, out: &mut [u32]| {
            let dy = y0 + row as i32 - y;
            let sy = if exact { dy as usize } else { (i64::from(dy) * sh as i64 / i64::from(h)) as usize };
            let source = &source[sy * sw..(sy + 1) * sw];
            if exact {
                let sx0 = (x0 - x) as usize;
                let len = (x1 - x0) as usize;
                out[x0 as usize..x1 as usize].copy_from_slice(&source[sx0..sx0 + len]);
            } else {
                for (pixel, &column) in out[x0 as usize..x1 as usize].iter_mut().zip(&columns[(x0 - x) as usize..]) {
                    *pixel = source[column];
                }
            }
        };
        self.touch(y0, y1);
        self.alpha_rect(x0, y0, x1 - x0, y1 - y0, 255, 256);
        let slice = &mut self.pixels[y0 as usize * width..y1 as usize * width];
        // A large picture has its rows done each on its own core; a small
        // one is quicker drawn than handed out.
        if (x1 - x0) as usize * (y1 - y0) as usize >= SHARE {
            slice.par_chunks_exact_mut(width).enumerate().for_each(|(row, out)| draw_row(row, out));
        } else {
            slice.chunks_exact_mut(width).enumerate().for_each(|(row, out)| draw_row(row, out));
        }
    }

    /// Draws `frame` filling a rectangle, as large as it takes to cover
    /// it, centered, with what overhangs cut off: a tile of the wall.
    pub fn image_cover(&mut self, frame: &Frame, x: i32, y: i32, w: i32, h: i32) {
        self.images_cover(&[(frame, [x, y, w, h])]);
    }

    /// Draws many frames each covering its rectangle, as `image_cover`
    /// does one, in a single pass over the rows of the canvas: the whole
    /// wall is one piece of work handed to the cores, not one a tile,
    /// each of which waits for cores to wake when the players keep them
    /// busy. Made larger, each pixel blends the four it lies between, as in
    /// `image_fast`; made smaller, it is the nearest. The frames drawn so
    /// are mostly made near the size of their rectangle.
    pub fn images_cover(&mut self, blits: &[(&Frame, [i32; 4])]) {
        struct Plan<'a> {
            pixels: &'a [u32],
            sw: usize,
            sh: usize,
            y: i32,
            h: i32,
            x0: usize,
            x1: usize,
            y0: i32,
            y1: i32,
            cy: f64,
            ch: f64,
            larger: bool,
            columns: Vec<(usize, usize, u32)>,
        }
        // Where a pixel's middle falls in the frame, as the source pixel
        // before it, the one after, and how far towards that, out of 256.
        fn along(at: f64, size: usize, larger: bool) -> (usize, usize, u32) {
            let at = (at - if larger { 0.5 } else { 0.0 }).clamp(0.0, (size - 1) as f64);
            let first = at as usize;
            (first, (first + 1).min(size - 1), if larger { ((at - first as f64) * 256.0) as u32 } else { 0 })
        }
        let (width, height) = (self.width, self.height);
        let plans: Vec<Plan> = blits
            .iter()
            .filter_map(|&(frame, [x, y, w, h])| {
                let (sw, sh) = (frame.width as usize, frame.height as usize);
                if w <= 0 || h <= 0 || sw == 0 || sh == 0 || frame.pixels.len() < sw * sh {
                    return None;
                }
                // The part of the frame shown: all of one side, the middle of the other.
                let (fw, fh) = (sw as f64, sh as f64);
                let scale = (f64::from(w) / fw).max(f64::from(h) / fh);
                let (cw, ch) = (f64::from(w) / scale, f64::from(h) / scale);
                let (cx, cy) = ((fw - cw) / 2.0, (fh - ch) / 2.0);
                let (x0, x1) = (x.max(0), (x + w).min(width));
                let (y0, y1) = (y.max(0), (y + h).min(height));
                if x0 >= x1 || y0 >= y1 {
                    return None;
                }
                let larger = scale > 1.0;
                let columns = (x0..x1).map(|px| along(cx + (f64::from(px - x) + 0.5) * cw / f64::from(w), sw, larger)).collect();
                Some(Plan { pixels: &frame.pixels, sw, sh, y, h, x0: x0 as usize, x1: x1 as usize, y0, y1, cy, ch, larger, columns })
            })
            .collect();
        let (Some(top), Some(bottom)) = (plans.iter().map(|plan| plan.y0).min(), plans.iter().map(|plan| plan.y1).max()) else { return };
        self.touch(top, bottom);
        for plan in &plans {
            self.alpha_rect(plan.x0 as i32, plan.y0, (plan.x1 - plan.x0) as i32, plan.y1 - plan.y0, 255, 256);
        }
        let draw_row = |py: i32, out: &mut [u32]| {
            for plan in plans.iter().filter(|plan| (plan.y0..plan.y1).contains(&py)) {
                let (first, second, down) = along(plan.cy + (f64::from(py - plan.y) + 0.5) * plan.ch / f64::from(plan.h), plan.sh, plan.larger);
                let upper = &plan.pixels[first * plan.sw..(first + 1) * plan.sw];
                let dst = &mut out[plan.x0..plan.x1];
                if plan.larger {
                    let lower = &plan.pixels[second * plan.sw..(second + 1) * plan.sw];
                    for (pixel, &(left, right, across)) in dst.iter_mut().zip(&plan.columns) {
                        *pixel = mix(mix(upper[left], upper[right], across), mix(lower[left], lower[right], across), down);
                    }
                } else {
                    for (pixel, &(left, _, _)) in dst.iter_mut().zip(&plan.columns) {
                        *pixel = upper[left];
                    }
                }
            }
        };
        let stride = width as usize;
        let slice = &mut self.pixels[top as usize * stride..bottom as usize * stride];
        let area: usize = plans.iter().map(|plan| (plan.x1 - plan.x0) * (plan.y1 - plan.y0) as usize).sum();
        if area >= SHARE {
            slice.par_chunks_mut(stride * 8).enumerate().for_each(|(band, chunk)| {
                let y_base = top + (band * 8) as i32;
                for (dy, out) in chunk.chunks_exact_mut(stride).enumerate() {
                    draw_row(y_base + dy as i32, out);
                }
            });
        } else {
            slice.chunks_exact_mut(stride).enumerate().for_each(|(row, out)| draw_row(top + row as i32, out));
        }
    }

    /// Draws many frames, each scaled to its rectangle as `image` does,
    /// in one pass over the rows of the canvas, each row on its own core.
    /// Later rectangles are drawn over earlier ones where they overlap.
    pub fn images(&mut self, blits: &[(&Frame, [i32; 4])]) {
        struct Blit<'a> {
            source: &'a [u32],
            sw: usize,
            sh: usize,
            x: i32,
            y: i32,
            h: i32,
            x0: usize,
            x1: usize,
            y0: i32,
            y1: i32,
            exact: bool,
            columns: Vec<usize>,
        }
        let (width, height) = (self.width, self.height);
        let shrunk: Vec<Option<Vec<u32>>> = if blits.len() >= 4 {
            blits.par_iter().map(|(frame, [_, _, w, h])| shrink(frame, (*w).max(0) as u32, (*h).max(0) as u32)).collect()
        } else {
            blits.iter().map(|(frame, [_, _, w, h])| shrink(frame, (*w).max(0) as u32, (*h).max(0) as u32)).collect()
        };
        let blits: Vec<Blit> = blits
            .iter()
            .zip(&shrunk)
            .filter_map(|((frame, place), shrunk)| {
                let [x, y, w, h] = *place;
                if w <= 0 || h <= 0 {
                    return None;
                }
                let (source, sw): (&[u32], usize) = match shrunk {
                    Some(pixels) => (pixels, w as usize),
                    None => (&frame.pixels, frame.width as usize),
                };
                let (x0, x1) = (x.max(0), (x + w).min(width));
                let (y0, y1) = (y.max(0), (y + h).min(height));
                if x0 >= x1 || y0 >= y1 {
                    return None;
                }
                let sh = source.len() / sw.max(1);
                let exact = sw == w as usize && sh == h as usize;
                let columns = if exact {
                    Vec::new()
                } else {
                    (0..w).map(|dx| (i64::from(dx) * sw as i64 / i64::from(w)) as usize).collect()
                };
                Some(Blit { source, sw, sh, x, y, h, x0: x0 as usize, x1: x1 as usize, y0, y1, exact, columns })
            })
            .collect();
        if blits.is_empty() {
            return;
        }
        let (top, bottom) = (blits.iter().map(|b| b.y0).min().unwrap_or(0), blits.iter().map(|b| b.y1).max().unwrap_or(0));
        let stride = width as usize;
        self.touch(top, bottom);
        for blit in &blits {
            self.alpha_rect(blit.x0 as i32, blit.y0, (blit.x1 - blit.x0) as i32, blit.y1 - blit.y0, 255, 256);
        }
        let draw_row = |py: i32, out: &mut [u32]| {
            for blit in blits.iter().filter(|blit| (blit.y0..blit.y1).contains(&py)) {
                if blit.exact {
                    let sy = (py - blit.y) as usize;
                    let sx0 = (blit.x0 as i32 - blit.x) as usize;
                    let len = blit.x1 - blit.x0;
                    let source = &blit.source[sy * blit.sw + sx0..sy * blit.sw + sx0 + len];
                    out[blit.x0..blit.x1].copy_from_slice(source);
                } else {
                    let sy = (i64::from(py - blit.y) * blit.sh as i64 / i64::from(blit.h)) as usize;
                    let source = &blit.source[sy * blit.sw..(sy + 1) * blit.sw];
                    let columns = &blit.columns[(blit.x0 as i32 - blit.x) as usize..];
                    for (pixel, &column) in out[blit.x0..blit.x1].iter_mut().zip(columns) {
                        *pixel = source[column];
                    }
                }
            }
        };
        let slice = &mut self.pixels[top as usize * stride..bottom as usize * stride];
        let area: usize = blits.iter().map(|b| (b.x1 - b.x0) * (b.y1 - b.y0) as usize).sum();
        if area >= SHARE {
            slice.par_chunks_mut(stride * 8).enumerate().for_each(|(band, chunk)| {
                let y_base = top + (band * 8) as i32;
                for (dy, out) in chunk.chunks_exact_mut(stride).enumerate() {
                    draw_row(y_base + dy as i32, out);
                }
            });
        } else {
            slice.chunks_exact_mut(stride).enumerate().for_each(|(row, out)| draw_row(top + row as i32, out));
        }
    }

    /// Blends an alpha-coverage glyph bitmap onto the canvas, clipping once
    /// per glyph and touching the row range once instead of per pixel.
    fn blend_glyph(&mut self, left: i32, top: i32, gw: usize, gh: usize, coverage: &[u8], color: u32) {
        if gw == 0 || gh == 0 {
            return;
        }
        let x0 = left.max(0);
        let y0 = top.max(0);
        let x1 = (left + gw as i32).min(self.width);
        let y1 = (top + gh as i32).min(self.height);
        if x0 >= x1 || y0 >= y1 {
            return;
        }
        self.touch(y0, y1);
        let stride = self.width as usize;
        let sx0 = (x0 - left) as usize;
        let sy0 = (y0 - top) as usize;
        let span = (x1 - x0) as usize;
        let rows = (y1 - y0) as usize;
        if let Some(alpha) = self.alpha.as_deref_mut() {
            for r in 0..rows {
                let dst_at = (y0 as usize + r) * stride + x0 as usize;
                let cov_at = (sy0 + r) * gw + sx0;
                let dst_row = &mut self.pixels[dst_at..dst_at + span];
                let alpha_row = &mut alpha[dst_at..dst_at + span];
                let cov_row = &coverage[cov_at..cov_at + span];
                for ((pixel, a), &cov) in dst_row.iter_mut().zip(alpha_row.iter_mut()).zip(cov_row) {
                    if cov > 0 {
                        let amount = u32::from(cov) + u32::from(cov >> 7);
                        *pixel = mix(*pixel, color, amount);
                        *a = if amount >= 256 { 255 } else { toward(*a, 255, amount) };
                    }
                }
            }
        } else {
            for r in 0..rows {
                let dst_at = (y0 as usize + r) * stride + x0 as usize;
                let cov_at = (sy0 + r) * gw + sx0;
                let dst_row = &mut self.pixels[dst_at..dst_at + span];
                let cov_row = &coverage[cov_at..cov_at + span];
                blend_glyph_row(dst_row, cov_row, color);
            }
        }
    }
}

#[inline]
fn blend_glyph_row(dst_row: &mut [u32], cov_row: &[u8], color: u32) {
    let mut i = 0usize;
    let n = dst_row.len();
    // Skip runs of 8 transparent glyph pixels at a time (most glyph rows are sparse).
    while i + 8 <= n {
        let word = u64::from_ne_bytes([
            cov_row[i], cov_row[i + 1], cov_row[i + 2], cov_row[i + 3],
            cov_row[i + 4], cov_row[i + 5], cov_row[i + 6], cov_row[i + 7],
        ]);
        if word == 0 {
            i += 8;
            continue;
        }
        for k in 0..8 {
            let cov = cov_row[i + k];
            if cov == 255 {
                dst_row[i + k] = color;
            } else if cov > 0 {
                let amount = u32::from(cov) + u32::from(cov >> 7);
                dst_row[i + k] = mix(dst_row[i + k], color, amount);
            }
        }
        i += 8;
    }
    while i < n {
        let cov = cov_row[i];
        if cov == 255 {
            dst_row[i] = color;
        } else if cov > 0 {
            let amount = u32::from(cov) + u32::from(cov >> 7);
            dst_row[i] = mix(dst_row[i], color, amount);
        }
        i += 1;
    }
}

/// A filtered copy of `frame` at `w` x `h`, or `None` when it would not be
/// smaller, or the resizer refuses the sizes.
fn shrink(frame: &Frame, w: u32, h: u32) -> Option<Vec<u32>> {
    if w >= frame.width && h >= frame.height {
        return None;
    }
    let mut pixels = vec![0u32; w as usize * h as usize];
    let scale = |scaler: &mut Scaler| {
        scaler.scale(&frame.pixels, (frame.width, frame.height), None, &mut pixels, (w, h), Filter::CatmullRom)
    };
    if w as usize * h as usize <= 512 * 512 && frame.pixels.len() <= 1024 * 1024 {
        crate::render::with_small_scaler(scale).ok()?;
    } else {
        crate::render::with_scaler(scale).ok()?;
    }
    Some(pixels)
}

/// Blends `amount`/256 of `b` into `a`, two channels at a time.
/// How much of the pixel at `(px, py)`, from 0 to 1, lies within a
/// rectangle with corners of `radius`, shrunk by `inset` on every side.
/// Fractions along the edge are what make the curve smooth.
#[allow(clippy::too_many_arguments)]
fn rounded_cover(px: i32, py: i32, x: i32, y: i32, w: i32, h: i32, radius: i32, inset: f64) -> f64 {
    (0.5 - rounded_outside(px, py, x, y, w, h, radius, inset)).clamp(0.0, 1.0)
}

/// How far the middle of the pixel at `(px, py)` is outside that shape,
/// less than nothing inside it: as far as it is from the nearest edge.
#[inline(always)]
#[allow(clippy::too_many_arguments)]
fn rounded_outside(px: i32, py: i32, x: i32, y: i32, w: i32, h: i32, radius: i32, inset: f64) -> f64 {
    let (half_w, half_h) = (f64::from(w) / 2.0 - inset, f64::from(h) / 2.0 - inset);
    let radius = (f64::from(radius) - inset).clamp(0.0, half_w.min(half_h).max(0.0));
    // Distance from the middle, less the straight part of each side.
    let across = (f64::from(px) + 0.5 - f64::from(x) - f64::from(w) / 2.0).abs() - (half_w - radius);
    let down = (f64::from(py) + 0.5 - f64::from(y) - f64::from(h) / 2.0).abs() - (half_h - radius);
    let (ax, dy) = (across.max(0.0), down.max(0.0));
    (ax * ax + dy * dy).sqrt() + across.max(down).min(0.0) - radius
}

#[inline(always)]
pub fn mix(a: u32, b: u32, amount: u32) -> u32 {
    let lerp = |mask: u32| (((a & mask) * (256 - amount) + (b & mask) * amount) >> 8) & mask;
    lerp(0xFF00FF) | lerp(0x00FF00)
}

/// How many pixels each core is handed at a time when a whole picture is
/// worked over (128 KiB per chunk for fine work-stealing across hybrid cores).
const SHARE: usize = 1 << 15;

/// SIMD-accelerated `a[i] = mix(a[i], b[i], amount)` (exact match to `ui::mix`).
#[inline]
pub fn mix_slice(dst: &mut [u32], src: &[u32], amount: u32) {
    let amount = amount.min(256);
    if amount == 0 {
        return;
    }
    #[cfg(target_arch = "x86_64")]
    {
        if std::arch::is_x86_feature_detected!("avx2") && dst.len() >= 8 {
            // SAFETY: AVX2 support verified above.
            unsafe { mix_slice_avx2(dst, src, amount) };
            return;
        }
    }
    for (pixel, &was) in dst.iter_mut().zip(src) {
        *pixel = mix(*pixel, was, amount);
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn mix_slice_avx2(dst: &mut [u32], src: &[u32], amount: u32) {
    use std::arch::x86_64::*;
    let n = dst.len().min(src.len());
    let amt = amount as i16;
    let inv = (256 - amount) as i16;
    let v_amt = _mm256_setr_epi16(amt, amt, amt, 0, amt, amt, amt, 0, amt, amt, amt, 0, amt, amt, amt, 0);
    let v_inv = _mm256_setr_epi16(inv, inv, inv, 0, inv, inv, inv, 0, inv, inv, inv, 0, inv, inv, inv, 0);
    let dptr = dst.as_mut_ptr();
    let sptr = src.as_ptr();
    let simd_end = n & !3;
    let mut i = 0usize;
    while i < simd_end {
        let a8 = _mm_loadu_si128(dptr.add(i).cast::<__m128i>());
        let b8 = _mm_loadu_si128(sptr.add(i).cast::<__m128i>());
        let a16 = _mm256_cvtepu8_epi16(a8);
        let b16 = _mm256_cvtepu8_epi16(b8);
        let sum = _mm256_add_epi16(_mm256_mullo_epi16(a16, v_inv), _mm256_mullo_epi16(b16, v_amt));
        let res16 = _mm256_srli_epi16(sum, 8);
        let out = _mm_packus_epi16(_mm256_castsi256_si128(res16), _mm256_extracti128_si256(res16, 1));
        _mm_storeu_si128(dptr.add(i).cast::<__m128i>(), out);
        i += 4;
    }
    while i < n {
        let p = dptr.add(i);
        *p = mix(*p, *sptr.add(i), amount);
        i += 1;
    }
}

/// SIMD-accelerated `dst[i] = mix(dst[i], color, amount)`.
#[inline]
fn mix_const_slice(dst: &mut [u32], color: u32, amount: u32) {
    let amount = amount.min(256);
    if amount == 0 {
        return;
    }
    #[cfg(target_arch = "x86_64")]
    {
        if std::arch::is_x86_feature_detected!("avx2") && dst.len() >= 8 {
            // SAFETY: AVX2 support verified above.
            unsafe { mix_const_slice_avx2(dst, color, amount) };
            return;
        }
    }
    for pixel in dst.iter_mut() {
        *pixel = mix(*pixel, color, amount);
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn mix_const_slice_avx2(dst: &mut [u32], color: u32, amount: u32) {
    use std::arch::x86_64::*;
    let n = dst.len();
    let inv = (256 - amount) as i16;
    let v_inv = _mm256_setr_epi16(inv, inv, inv, 0, inv, inv, inv, 0, inv, inv, inv, 0, inv, inv, inv, 0);
    let cb = ((color & 0xFF) * amount) as i16;
    let cg = (((color >> 8) & 0xFF) * amount) as i16;
    let cr = (((color >> 16) & 0xFF) * amount) as i16;
    let v_col = _mm256_setr_epi16(cb, cg, cr, 0, cb, cg, cr, 0, cb, cg, cr, 0, cb, cg, cr, 0);
    let dptr = dst.as_mut_ptr();
    let simd_end = n & !3;
    let mut i = 0usize;
    while i < simd_end {
        let a8 = _mm_loadu_si128(dptr.add(i).cast::<__m128i>());
        let a16 = _mm256_cvtepu8_epi16(a8);
        let sum = _mm256_add_epi16(_mm256_mullo_epi16(a16, v_inv), v_col);
        let res16 = _mm256_srli_epi16(sum, 8);
        let out = _mm_packus_epi16(_mm256_castsi256_si128(res16), _mm256_extracti128_si256(res16, 1));
        _mm_storeu_si128(dptr.add(i).cast::<__m128i>(), out);
        i += 4;
    }
    while i < n {
        let p = dptr.add(i);
        *p = mix(*p, color, amount);
        i += 1;
    }
}

/// SIMD-accelerated `dst[i] = scale_color(dst[i], keep)`.
#[inline]
pub fn scale_color_slice(dst: &mut [u32], keep: u32) {
    let keep = keep.min(256);
    #[cfg(target_arch = "x86_64")]
    {
        if std::arch::is_x86_feature_detected!("avx2") && dst.len() >= 8 {
            // SAFETY: AVX2 support verified above.
            unsafe { scale_color_slice_avx2(dst, keep) };
            return;
        }
    }
    for pixel in dst.iter_mut() {
        *pixel = scale_color(*pixel, keep);
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn scale_color_slice_avx2(dst: &mut [u32], keep: u32) {
    use std::arch::x86_64::*;
    let n = dst.len();
    let k = keep as i16;
    let v_keep = _mm256_setr_epi16(k, k, k, 0, k, k, k, 0, k, k, k, 0, k, k, k, 0);
    let dptr = dst.as_mut_ptr();
    let simd_end = n & !3;
    let mut i = 0usize;
    while i < simd_end {
        let a8 = _mm_loadu_si128(dptr.add(i).cast::<__m128i>());
        let a16 = _mm256_cvtepu8_epi16(a8);
        let res16 = _mm256_srli_epi16(_mm256_mullo_epi16(a16, v_keep), 8);
        let out = _mm_packus_epi16(_mm256_castsi256_si128(res16), _mm256_extracti128_si256(res16, 1));
        _mm_storeu_si128(dptr.add(i).cast::<__m128i>(), out);
        i += 4;
    }
    while i < n {
        let p = dptr.add(i);
        *p = scale_color(*p, keep);
        i += 1;
    }
}

/// SIMD-accelerated 4-pixel Bayer-dithered brightness scaling for `fade_down`.
#[inline]
fn fade_row_u32(dst: &mut [u32], amounts: [u32; 4]) {
    #[cfg(target_arch = "x86_64")]
    {
        if std::arch::is_x86_feature_detected!("avx2") && dst.len() >= 8 {
            // SAFETY: AVX2 support verified above.
            unsafe { fade_row_u32_avx2(dst, amounts) };
            return;
        }
    }
    for (column, pixel) in dst.iter_mut().enumerate() {
        *pixel = scale_color(*pixel, amounts[column & 3]);
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn fade_row_u32_avx2(dst: &mut [u32], amounts: [u32; 4]) {
    use std::arch::x86_64::*;
    let n = dst.len();
    let (a0, a1, a2, a3) = (amounts[0] as i16, amounts[1] as i16, amounts[2] as i16, amounts[3] as i16);
    let v_amt = _mm256_setr_epi16(a0, a0, a0, 0, a1, a1, a1, 0, a2, a2, a2, 0, a3, a3, a3, 0);
    let dptr = dst.as_mut_ptr();
    let simd_end = n & !3;
    let mut i = 0usize;
    while i < simd_end {
        let a8 = _mm_loadu_si128(dptr.add(i).cast::<__m128i>());
        let a16 = _mm256_cvtepu8_epi16(a8);
        let res16 = _mm256_srli_epi16(_mm256_mullo_epi16(a16, v_amt), 8);
        let out = _mm_packus_epi16(_mm256_castsi256_si128(res16), _mm256_extracti128_si256(res16, 1));
        _mm_storeu_si128(dptr.add(i).cast::<__m128i>(), out);
        i += 4;
    }
    while i < n {
        let p = dptr.add(i);
        *p = scale_color(*p, amounts[i & 3]);
        i += 1;
    }
}

/// Lays one whole picture back over another of the same size, `amount`/256
/// opaque, on every core: at 4K that is eight million pixels a frame.
pub fn dissolve_all(pixels: &mut [u32], was: &[u32], amount: u32) {
    let amount = amount.min(256);
    pixels.par_chunks_mut(SHARE).zip(was.par_chunks(SHARE)).for_each(|(pixels, was)| {
        mix_slice(pixels, was, amount);
    });
}

/// A buffer of `len` pixels, as pages the system hands out blank: they
/// cost nothing until first written, unlike a buffer grown by writing
/// zeros into it, which at 4K takes one core several milliseconds.
pub fn blank(len: usize) -> Vec<u32> {
    vec![0; len]
}

/// Gives a buffer the size of a picture, keeping it if it has that size.
pub fn size_for(buffer: &mut Vec<u32>, len: usize) {
    if buffer.len() != len {
        *buffer = blank(len);
    }
}

/// Copies a whole picture into a buffer kept for the purpose, on every core.
pub fn copy_all(into: &mut Vec<u32>, from: &[u32]) {
    size_for(into, from.len());
    copy_into(into, from);
}

/// Copies one whole picture over another of the same size, on every core.
pub fn copy_into(into: &mut [u32], from: &[u32]) {
    into.par_chunks_mut(SHARE).zip(from.par_chunks(SHARE)).for_each(|(into, from)| into.copy_from_slice(from));
}

/// Fills a whole picture with one color, on every core.
pub fn fill_all(pixels: &mut [u32], color: u32) {
    pixels.par_chunks_mut(SHARE).for_each(|part| part.fill(color));
}

/// How many rows are looked at together when telling what has changed.
const BAND: usize = 32;
/// More rectangles than this are sent as the one that holds them all.
const MOST_PARTS: usize = 48;

/// Where one picture differs from another of the same size, as a few
/// rectangles of left, top, width and height, bringing the other up to
/// date as it goes. Handing the display only these is what keeps a small
/// change cheap on a large window: the whole of a 4K frame is 33 MB.
/// Given the rows that can have changed, a flag a row, only their bands are
/// looked at; the rest are the same as they were.
pub fn changed(now: &[u32], was: &mut [u32], width: usize, only: Option<&[bool]>) -> Vec<[u32; 4]> {
    if width == 0 || now.len() != was.len() {
        return Vec::new();
    }
    let looked = |band: usize| only.is_none_or(|rows| rows.iter().skip(band * BAND).take(BAND).any(|row| *row));
    // For each band of rows, the columns between which something changed.
    let scan = |(band, (now, was)): (usize, (&[u32], &mut [u32]))| {
        if !looked(band) {
            return None;
        }
        let mut span: Option<(usize, usize)> = None;
        for (row_now, row_was) in now.chunks(width).zip(was.chunks_mut(width)) {
            if row_now == row_was {
                continue;
            }
            if let Some((0, last)) = span {
                if last + 1 == row_now.len() {
                    row_was.copy_from_slice(row_now);
                    continue;
                }
            }
            let cur_left = span.map_or(row_now.len(), |(l, _)| l);
            let cur_right = span.map_or(0, |(_, r)| r + 1);
            // Only scan strictly left of `cur_left` to see if `first` extends leftward.
            let first = if cur_left > 0 {
                first_diff_u32(&row_now[..cur_left], &row_was[..cur_left]).unwrap_or(cur_left)
            } else {
                0
            };
            // Only scan strictly right of `cur_right` to see if `last` extends rightward.
            let last = if cur_right < row_now.len() {
                match last_diff_u32(&row_now[cur_right..], &row_was[cur_right..]) {
                    Some(off) => cur_right + off,
                    None if span.is_some() => cur_right - 1,
                    None => first,
                }
            } else {
                row_now.len() - 1
            };
            // If `span` was already wider on both sides, copy the full `[cur_left..cur_right]` (or `[first..=last]`).
            let copy_l = first.min(cur_left);
            let copy_r = last.max(cur_right.saturating_sub(1));
            row_was[copy_l..=copy_r].copy_from_slice(&row_now[copy_l..=copy_r]);
            span = Some((copy_l, copy_r));
        }
        span
    };
    // A few rows told of are done here: handing them to other cores is
    // a wait for those to be woken, which on a busy machine is the most
    // of it. When many bands are touched (or the whole window), parallelize.
    let parallel = match only {
        None => true,
        Some(rows) => rows.chunks(BAND).filter(|band| band.iter().any(|&r| r)).count() > 4,
    };
    let bands: Vec<Option<(usize, usize)>> = if parallel {
        now.par_chunks(width * BAND).zip(was.par_chunks_mut(width * BAND)).enumerate().map(scan).collect()
    } else {
        now.chunks(width * BAND).zip(was.chunks_mut(width * BAND)).enumerate().map(scan).collect()
    };
    let height = now.len() / width;
    let mut parts: Vec<[u32; 4]> = Vec::new();
    let mut open: Option<(usize, usize, usize)> = None;
    let mut close = |open: &mut Option<(usize, usize, usize)>, end: usize| {
        if let Some((top, left, right)) = open.take() {
            let bottom = (end * BAND).min(height);
            parts.push([left as u32, (top * BAND) as u32, (right - left + 1) as u32, (bottom - top * BAND) as u32]);
        }
    };
    for (band, span) in bands.iter().enumerate() {
        match (span, &mut open) {
            // Bands one under another are one rectangle, as wide as the widest.
            (Some((first, last)), Some((_, left, right))) => (*left, *right) = ((*left).min(*first), (*right).max(*last)),
            (Some((first, last)), None) => open = Some((band, *first, *last)),
            (None, _) => close(&mut open, band),
        }
    }
    close(&mut open, bands.len());
    if parts.len() > MOST_PARTS {
        let left = parts.iter().map(|part| part[0]).min().unwrap_or(0);
        let right = parts.iter().map(|part| part[0] + part[2]).max().unwrap_or(0);
        let (top, bottom) = (parts[0][1], parts[parts.len() - 1][1] + parts[parts.len() - 1][3]);
        parts = vec![[left, top, right - left, bottom - top]];
    }
    parts
}

#[inline]
fn first_diff_u32(a: &[u32], b: &[u32]) -> Option<usize> {
    let n = a.len().min(b.len());
    #[cfg(target_arch = "x86_64")]
    {
        if std::arch::is_x86_feature_detected!("avx2") && n >= 8 {
            return unsafe { first_diff_u32_avx2(a, b, n) };
        }
    }
    a[..n].iter().zip(&b[..n]).position(|(x, y)| x != y)
}

#[inline]
fn last_diff_u32(a: &[u32], b: &[u32]) -> Option<usize> {
    let n = a.len().min(b.len());
    #[cfg(target_arch = "x86_64")]
    {
        if std::arch::is_x86_feature_detected!("avx2") && n >= 8 {
            return unsafe { last_diff_u32_avx2(a, b, n) };
        }
    }
    a[..n].iter().zip(&b[..n]).rposition(|(x, y)| x != y)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn first_diff_u32_avx2(a: &[u32], b: &[u32], n: usize) -> Option<usize> {
    use std::arch::x86_64::*;
    let aptr = a.as_ptr();
    let bptr = b.as_ptr();
    let mut i = 0usize;
    let end = n & !7;
    while i < end {
        let va = _mm256_loadu_si256(aptr.add(i).cast::<__m256i>());
        let vb = _mm256_loadu_si256(bptr.add(i).cast::<__m256i>());
        let eq = _mm256_movemask_epi8(_mm256_cmpeq_epi32(va, vb)) as u32;
        if eq != u32::MAX {
            let diff = !eq;
            return Some(i + (diff.trailing_zeros() as usize >> 2));
        }
        i += 8;
    }
    while i < n {
        if *aptr.add(i) != *bptr.add(i) {
            return Some(i);
        }
        i += 1;
    }
    None
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn last_diff_u32_avx2(a: &[u32], b: &[u32], n: usize) -> Option<usize> {
    use std::arch::x86_64::*;
    let aptr = a.as_ptr();
    let bptr = b.as_ptr();
    let mut i = n;
    while i > (n & !7) {
        i -= 1;
        if *aptr.add(i) != *bptr.add(i) {
            return Some(i);
        }
    }
    while i >= 8 {
        i -= 8;
        let va = _mm256_loadu_si256(aptr.add(i).cast::<__m256i>());
        let vb = _mm256_loadu_si256(bptr.add(i).cast::<__m256i>());
        let eq = _mm256_movemask_epi8(_mm256_cmpeq_epi32(va, vb)) as u32;
        if eq != u32::MAX {
            let diff = !eq;
            let hi_byte = 31 - diff.leading_zeros() as usize;
            return Some(i + (hi_byte >> 2));
        }
    }
    None
}

const FONT_PATHS: &[&str] = &[
    "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
    "/usr/share/fonts/TTF/DejaVuSans.ttf",
    "/usr/share/fonts/dejavu/DejaVuSans.ttf",
    "/usr/share/fonts/dejavu-sans-fonts/DejaVuSans.ttf",
    "/usr/share/fonts/truetype/liberation/LiberationSans-Regular.ttf",
    "/usr/share/fonts/liberation-sans/LiberationSans-Regular.ttf",
    "/usr/share/fonts/truetype/noto/NotoSans-Regular.ttf",
    "/usr/share/fonts/noto/NotoSans-Regular.ttf",
    "/usr/share/fonts/truetype/freefont/FreeSans.ttf",
];

/// Which font the icons are, where the others are counted from 0.
const ICONS: usize = usize::MAX;

/// Text rendering with the font jog carries. Loading it takes a while, so
/// this is only created once something needs to draw text.
pub struct Text {
    font: Option<fontdue::Font>,
    /// The icons, which are letters of a font of their own.
    icons: Option<fontdue::Font>,
    /// Fonts for the letters the main one lacks, Korean say, each found
    /// through fontconfig the first time such a letter comes up. A font
    /// for a large script takes a while to load, so that happens on
    /// another thread; until it is in, the letter is drawn as a box.
    others: Vec<fontdue::Font>,
    loading: Option<mpsc::Receiver<Option<fontdue::Font>>>,
    /// Letters a font has been looked for, so each is only asked about once.
    sought: HashSet<char>,
    /// The interface font a weight up, for titles and what is chosen;
    /// and whether that is what is being drawn now.
    medium: Option<fontdue::Font>,
    strong: bool,
    glyphs: HashMap<(char, u32, bool), (fontdue::Metrics, Vec<u8>)>,
    /// Direct-indexed ASCII advance widths for the most recently queried `(px, strong)`
    /// size, eliminating per-character HashMap lookups during text layout & clipping.
    ascii_adv: Option<((u32, bool), [f32; 128])>,
}

impl Text {
    pub fn load() -> Self {
        // The interface font is carried along, so that jog looks the same
        // everywhere; `JOG_FONT` names another, and the system's are what
        // is left if neither can be used.
        let load = |bytes: &[u8]| fontdue::Font::from_bytes(bytes, fontdue::FontSettings::default()).ok();
        let chosen = std::env::var_os("JOG_FONT").and_then(|path| load(&std::fs::read(path).ok()?));
        let font = chosen
            .or_else(|| load(include_bytes!("../assets/Geist-Regular.ttf")))
            .or_else(|| font_files().find_map(|path| load(&std::fs::read(path).ok()?)));
        if font.is_none() {
            eprintln!("jog: no usable font found, text will not be drawn (set JOG_FONT to a .ttf file)");
        }
        let icons = load(include_bytes!("../assets/solar.ttf"));
        // Only with the font carried along: another named has no such weight.
        let medium = std::env::var_os("JOG_FONT").is_none().then(|| load(include_bytes!("../assets/Geist-Medium.ttf"))).flatten();
        Text { font, icons, medium, strong: false, others: Vec::new(), loading: None, sought: HashSet::new(), glyphs: HashMap::new(), ascii_adv: None }
    }

    /// A line of text and the air around it: rows of menus and lists are
    /// this tall, and lines of writing this far apart.
    pub fn line_height(px: u32) -> i32 {
        (px * 3 / 2) as i32
    }

    /// Whether a font is still on its way, after which text drawn in the
    /// meantime will want drawing again.
    pub fn waiting(&self) -> bool {
        self.loading.is_some()
    }

    /// Which font has letter `c`: 0 for the main one, otherwise one of the
    /// others, counted from 1. Looks for a font that has it if none does.
    fn font_with(&mut self, c: char) -> usize {
        // The icons have a font, and a part of Unicode, to themselves.
        if ('\u{e000}'..='\u{f8ff}').contains(&c) {
            return ICONS;
        }
        let has = |font: &fontdue::Font| font.lookup_glyph_index(c) != 0;
        if self.font.as_ref().is_none_or(has) || c.is_control() {
            return 0;
        }
        if let Some(Ok(found)) = self.loading.as_ref().map(mpsc::Receiver::try_recv) {
            self.loading = None;
            self.others.extend(found);
            // What was drawn as boxes can now be drawn properly.
            self.glyphs.clear();
            self.ascii_adv = None;
        }
        if let Some(at) = self.others.iter().position(has) {
            return at + 1;
        }
        if self.loading.is_none() && self.sought.insert(c) {
            let (sender, receiver) = mpsc::channel();
            self.loading = Some(receiver);
            std::thread::spawn(move || drop(sender.send(font_for(c))));
        }
        0
    }

    fn font(&self, which: usize) -> Option<&fontdue::Font> {
        match which {
            0 if self.strong => self.medium.as_ref().or(self.font.as_ref()),
            0 => self.font.as_ref(),
            ICONS => self.icons.as_ref(),
            other => self.others.get(other - 1),
        }
    }

    /// The size a letter is drawn at: icons a little larger than the text
    /// they sit in, which they would otherwise look small beside.
    fn size(which: usize, px: u32) -> f32 {
        if which == ICONS { px as f32 * 1.15 } else { px as f32 }
    }

    fn ascii_advances(&mut self, px: u32) -> Option<&[f32; 128]> {
        let key = (px, self.strong);
        if self.ascii_adv.as_ref().is_some_and(|(k, _)| *k == key) {
            return self.ascii_adv.as_ref().map(|(_, a)| a);
        }
        let font = self.font(0)?;
        let size = Self::size(0, px);
        let mut table = [0.0f32; 128];
        for b in 0u8..128 {
            table[b as usize] = font.metrics(b as char, size).advance_width;
        }
        self.ascii_adv = Some((key, table));
        self.ascii_adv.as_ref().map(|(_, a)| a)
    }

    /// The advance width of a single character at `px`, for O(L) clipping.
    pub fn char_advance(&mut self, c: char, px: u32) -> f32 {
        if c.is_ascii() && self.loading.is_none() {
            if let Some(table) = self.ascii_advances(px) {
                return table[c as usize];
            }
        }
        if self.loading.is_none() {
            if let Some((metrics, _)) = self.glyphs.get(&(c, px, self.strong)) {
                return metrics.advance_width;
            }
        }
        let which = self.font_with(c);
        self.font(which).map_or(0.0, |font| font.metrics(c, Self::size(which, px)).advance_width)
    }

    pub fn width(&mut self, text: &str, px: u32) -> i32 {
        if text.is_ascii() && self.loading.is_none() {
            if let Some(table) = self.ascii_advances(px) {
                let mut width = 0.0f32;
                for &b in text.as_bytes() {
                    width += table[b as usize];
                }
                return width.ceil() as i32;
            }
        }
        let mut width = 0.0;
        let poll = self.loading.is_some();
        for c in text.chars() {
            if !poll {
                if let Some((metrics, _)) = self.glyphs.get(&(c, px, self.strong)) {
                    width += metrics.advance_width;
                    continue;
                }
            }
            let which = self.font_with(c);
            width += self.font(which).map_or(0.0, |font| font.metrics(c, Self::size(which, px)).advance_width);
        }
        width.ceil() as i32
    }

    /// As wide as `text` is a weight up, as `draw_strong` draws it.
    pub fn width_strong(&mut self, text: &str, px: u32) -> i32 {
        self.strong = true;
        let width = self.width(text, px);
        self.strong = false;
        width
    }

    /// Draws a line a weight up: a title, a heading, the row chosen.
    pub fn draw_strong(&mut self, canvas: &mut Canvas, x: i32, y: i32, px: u32, color: u32, text: &str) {
        self.strong = true;
        self.draw(canvas, x, y, px, color, text);
        self.strong = false;
    }

    /// Draws one line of text whose line box has its top-left at `(x, y)`
    /// and returns its advance width (matching `self.width(text, px)`).
    pub fn draw_measuring(&mut self, canvas: &mut Canvas, x: i32, y: i32, px: u32, color: u32, text: &str) -> i32 {
        let Some(font) = &self.font else { return 0 };
        let (ascent, descent) = font
            .horizontal_line_metrics(px as f32)
            .map_or((px as f32 * 0.8, px as f32 * -0.2), |m| (m.ascent, m.descent));
        let baseline = y + ((Self::line_height(px) as f32 + ascent + descent) / 2.0).round() as i32;

        let mut pen = x as f32;
        let mut advance = 0.0f32;
        let line_h = Self::line_height(px);
        let strong = self.strong;
        for c in text.chars() {
            let key = (c, px, strong);
            if !self.glyphs.contains_key(&key) {
                let which = self.font_with(c);
                let Some(font) = self.font(which) else { continue };
                let glyph = font.rasterize(c, Self::size(which, px));
                self.glyphs.insert(key, glyph);
            }
            let Some((metrics, coverage)) = self.glyphs.get(&key) else { continue };
            let left = pen.round() as i32 + metrics.xmin;
            // An icon sits in the middle of the line, whatever its font
            // takes for a baseline; letters stand on the text's.
            let icon = ('\u{e000}'..='\u{f8ff}').contains(&c);
            let top = match icon {
                true => y + (line_h - metrics.height as i32) / 2,
                false => baseline - metrics.ymin - metrics.height as i32,
            };
            if metrics.width > 0 && metrics.height > 0 {
                canvas.blend_glyph(left, top, metrics.width, metrics.height, coverage, color);
            }
            pen += metrics.advance_width;
            advance += metrics.advance_width;
        }
        advance.ceil() as i32
    }

    /// Draws one line of text whose line box has its top-left at `(x, y)`.
    pub fn draw(&mut self, canvas: &mut Canvas, x: i32, y: i32, px: u32, color: u32, text: &str) {
        let _ = self.draw_measuring(canvas, x, y, px, color, text);
    }
}

/// A font that has letter `c`, as fontconfig picks one. The file may hold
/// several fonts, in which case fontconfig says which.
fn font_for(c: char) -> Option<fontdue::Font> {
    let pattern = format!("sans:charset={:x}", c as u32);
    let output = Command::new("fc-match").args(["-f", "%{file}\n%{index}", &pattern]).output().ok()?;
    let answer = String::from_utf8(output.stdout).ok()?;
    let (file, index) = answer.split_once('\n')?;
    let settings = fontdue::FontSettings { collection_index: index.trim().parse().unwrap_or(0), ..Default::default() };
    let font = fontdue::Font::from_bytes(std::fs::read(file).ok()?, settings).ok()?;
    (font.lookup_glyph_index(c) != 0).then_some(font)
}

fn font_files() -> impl Iterator<Item = PathBuf> {
    let chosen = std::env::var_os("JOG_FONT").map(PathBuf::from);
    let known = FONT_PATHS.iter().map(PathBuf::from);
    // Asking fontconfig means starting a process, so it is the last resort.
    let fontconfig = std::iter::once_with(|| {
        let output = Command::new("fc-match").args(["-f", "%{file}", "sans"]).output().ok()?;
        Some(PathBuf::from(String::from_utf8(output.stdout).ok()?))
    });
    chosen.into_iter().chain(known).chain(fontconfig.flatten())
}

#[cfg(test)]
mod change_tests {
    use super::changed;

    #[test]
    fn only_what_differs_is_reported_and_then_nothing() {
        let (width, height) = (200, 100);
        let mut was = vec![0u32; width * height];
        let mut now = was.clone();
        assert!(changed(&now, &mut was, width, None).is_empty());
        // A dot near the top and a bar lower down, in different bands.
        now[3 * width + 10] = 1;
        now[70 * width + 50..70 * width + 90].fill(2);
        assert_eq!(changed(&now, &mut was, width, None), [[10, 0, 1, 32], [50, 64, 40, 32]]);
        assert_eq!(was, now);
        assert!(changed(&now, &mut was, width, None).is_empty());
        // Rows of a last band that is short of full are counted as they are.
        now[99 * width + 199] = 3;
        assert_eq!(changed(&now, &mut was, width, None), [[199, 96, 1, 4]]);
    }

    #[test]
    fn told_which_rows_changed_only_their_bands_are_looked_at() {
        let (width, height) = (200, 100);
        let mut was = vec![0u32; width * height];
        let mut now = was.clone();
        now[3 * width + 10] = 1;
        now[70 * width + 50] = 2;
        // Told only of row 70: the dot near the top is not looked for, and
        // is still to be told of.
        let mut rows = vec![false; height];
        rows[70] = true;
        assert_eq!(changed(&now, &mut was, width, Some(&rows)), [[50, 64, 1, 32]]);
        assert_eq!(changed(&now, &mut was, width, None), [[10, 0, 1, 32]]);
        // Told of none: nothing.
        now[3 * width + 11] = 1;
        assert!(changed(&now, &mut was, width, Some(&[false; 100])).is_empty());
    }
}

#[cfg(test)]
mod touched_tests {
    use super::Canvas;

    /// The rows flagged as drawn in, as ranges.
    fn spans(rows: &[bool]) -> Vec<std::ops::Range<usize>> {
        let mut spans: Vec<std::ops::Range<usize>> = Vec::new();
        for (y, _) in rows.iter().enumerate().filter(|(_, drawn)| **drawn) {
            match spans.last_mut() {
                Some(last) if last.end == y => last.end = y + 1,
                _ => spans.push(y..y + 1),
            }
        }
        spans
    }

    #[test]
    fn a_canvas_knows_the_rows_drawn_in() {
        let mut pixels = vec![0u32; 100 * 50];
        // Not asked to keep count, it keeps none.
        let mut canvas = Canvas::new(&mut pixels, 100, 50);
        canvas.fill(5, 20, 10, 3, 1);
        assert_eq!(canvas.touched(), None);
        let mut canvas = Canvas::new(&mut pixels, 100, 50).counting();
        // Wholly off the canvas, or no width: nothing.
        canvas.fill(-20, 10, 10, 5, 1);
        canvas.fill(10, 60, 10, 5, 1);
        canvas.round_fill(10, 10, 0, 5, 2, 1, 256);
        // A fill, a pill off the bottom and a ring: each its own rows,
        // with the rows between left out.
        canvas.fill(5, 20, 10, 3, 1);
        canvas.pill(5, 40, 30, 20, 1, 256, 30);
        canvas.round_ring(5, 2, 30, 4, 2, 1, 1, 256);
        assert_eq!(spans(&canvas.touched().unwrap()), [2..6, 20..23, 40..50]);
        // Handed the whole of it, all of it may be drawn in.
        let mut canvas = Canvas::new(&mut pixels, 100, 50).counting();
        let _ = canvas.all();
        assert_eq!(spans(&canvas.touched().unwrap()), [0..50]);
    }
}

#[cfg(test)]
mod ring_tests {
    use super::{rounded_cover, Canvas};

    #[test]
    fn a_ring_is_drawn_as_when_every_pixel_was_gone_over() {
        // Every pixel of every corner row, as it was done before: what the
        // ring has to come out as, pixel for pixel.
        let reference = |pixels: &mut Vec<u32>, [x, y, w, h, radius, thickness]: [i32; 6], amount: u32| {
            let mut canvas = Canvas::new(pixels, 120, 90);
            let band = radius.max(thickness);
            for py in y..y + h {
                let full = py < y + band || py >= y + h - band;
                let spans = if full { [(x, x + w), (0, 0)] } else { [(x, x + thickness), (x + w - thickness, x + w)] };
                for (from, to) in spans {
                    for px in from..to {
                        let ring = rounded_cover(px, py, x, y, w, h, radius, 0.0) - rounded_cover(px, py, x, y, w, h, radius, f64::from(thickness));
                        canvas.cover(px, py, 0x123456, (ring * f64::from(amount)) as u32);
                    }
                }
            }
        };
        // Pills, boxes, sharp and rounder than they are tall, odd and even,
        // thin rings and thick, partly off the canvas.
        let shapes = [
            [10, 10, 80, 40, 20, 1],
            [10, 10, 81, 41, 20, 1],
            [5, 5, 100, 30, 15, 2],
            [5, 5, 60, 60, 8, 1],
            [5, 5, 60, 60, 0, 3],
            [5, 5, 60, 20, 40, 1],
            [-10, 70, 50, 30, 15, 1],
            [20, 20, 7, 7, 3, 2],
            [3, 3, 90, 12, 1, 4],
            // The rings of a pill's shadow, as `soft_shadow` draws them.
            [2, 2, 100, 50, 25, 1],
            [-3, 1, 106, 56, 28, 1],
            [-5, -5, 130, 100, 50, 1],
            [5, 5, 60, 40, 2, 3],
        ];
        for shape in shapes {
            for amount in [44, 256] {
                let ground: Vec<u32> = (0..120 * 90).map(|at| (at as u32).wrapping_mul(2_654_435_761) & 0xFFFFFF).collect();
                let (mut want, mut got) = (ground.clone(), ground);
                reference(&mut want, shape, amount);
                let [x, y, w, h, radius, thickness] = shape;
                Canvas::new(&mut got, 120, 90).round_ring(x, y, w, h, radius, thickness, 0x123456, amount);
                assert!(want == got, "ring {shape:?} at {amount} drawn differently");
            }
        }
    }

    #[test]
    fn simd_blends_match_scalar_exact() {
        use super::{fade_row_u32, mix, mix_const_slice, mix_slice, scale_color, scale_color_slice};
        for len in [0usize, 1, 3, 4, 7, 8, 9, 15, 16, 17, 31, 32, 33] {
            let a_base: Vec<u32> = (0..len).map(|i| (i as u32).wrapping_mul(0x0103_0711) & 0x00FF_FFFF).collect();
            let b_base: Vec<u32> = (0..len).map(|i| (i as u32).wrapping_mul(0x0705_0301).wrapping_add(0x1327_3B) & 0x00FF_FFFF).collect();
            for amount in [0u32, 1, 64, 127, 128, 192, 255, 256] {
                let mut got = a_base.clone();
                mix_slice(&mut got, &b_base, amount);
                let want: Vec<u32> = a_base.iter().zip(&b_base).map(|(&a, &b)| mix(a, b, amount)).collect();
                assert_eq!(got, want, "mix_slice len={len} amount={amount}");

                let mut got = a_base.clone();
                mix_const_slice(&mut got, 0xA35C19, amount);
                let want: Vec<u32> = a_base.iter().map(|&a| mix(a, 0xA35C19, amount)).collect();
                assert_eq!(got, want, "mix_const_slice len={len} amount={amount}");

                let mut got = a_base.clone();
                scale_color_slice(&mut got, amount);
                let want: Vec<u32> = a_base.iter().map(|&a| scale_color(a, amount)).collect();
                assert_eq!(got, want, "scale_color_slice len={len} amount={amount}");
            }
            let mut got = a_base.clone();
            let amounts = [10u32, 95, 180, 256];
            fade_row_u32(&mut got, amounts);
            let want: Vec<u32> = a_base.iter().enumerate().map(|(i, &a)| scale_color(a, amounts[i & 3])).collect();
            assert_eq!(got, want, "fade_row_u32 len={len}");
        }
    }
}
