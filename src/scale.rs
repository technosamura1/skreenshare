// Stop-gap scaling for the viewer window: after the window is resized, the decoder thread needs a frame or two
// to deliver a picture of the new size. Until then the old picture is stretched (bilinear) to fit, instead of
// sitting in black bars or being cut off. Pure std, unit-tested by tools/lossim.

/// Size of a `pw`x`ph` picture fitted into `ww`x`wh` keeping the aspect ratio (up or down).
pub fn fit_size(pw: usize, ph: usize, ww: usize, wh: usize) -> (usize, usize) {
    if pw == 0 || ph == 0 || ww == 0 || wh == 0 {
        return (0, 0);
    }
    if (ww as u64) * (ph as u64) <= (wh as u64) * (pw as u64) {
        (ww, (((ph as u64) * (ww as u64) + pw as u64 / 2) / pw as u64).max(1) as usize)
    } else {
        ((((pw as u64) * (wh as u64) + ph as u64 / 2) / ph as u64).max(1) as usize, wh)
    }
}

/// True when the picture is already (within 2 px) the size it should have in this window.
pub fn matches_window(pw: usize, ph: usize, ww: usize, wh: usize) -> bool {
    let (tw, th) = fit_size(pw, ph, ww, wh);
    tw.abs_diff(pw) <= 2 && th.abs_diff(ph) <= 2 && pw <= ww && ph <= wh
}

#[inline]
fn lerp(a: u32, b: u32, f: u32) -> u32 {
    // f in 0..=256; R and B travel together in one word, G alone.
    let rb = ((a & 0x00FF_00FF) * (256 - f) + (b & 0x00FF_00FF) * f) >> 8 & 0x00FF_00FF;
    let g = (((a >> 8) & 0xFF) * (256 - f) + ((b >> 8) & 0xFF) * f) >> 8 & 0xFF;
    rb | (g << 8)
}

/// Clears `dst` (`ww`x`wh`) to black and draws `src` (`sw`x`sh`) fitted and centred, bilinear.
pub fn blit_fit(dst: &mut [u32], ww: usize, wh: usize, src: &[u32], sw: usize, sh: usize) {
    if dst.len() < ww * wh {
        return;
    }
    dst[..ww * wh].fill(0);
    if sw == 0 || sh == 0 || src.len() < sw * sh {
        return;
    }
    let (tw, th) = fit_size(sw, sh, ww, wh);
    if tw == 0 || th == 0 {
        return;
    }
    let (ox, oy) = ((ww - tw) / 2, (wh - th) / 2);
    // Per destination column: left source pixel and weight of the right one (pixel centres).
    let xs: Vec<(usize, u32)> = (0..tw)
        .map(|x| {
            let fx = ((x as f32 + 0.5) * sw as f32 / tw as f32 - 0.5).max(0.0);
            let x0 = (fx as usize).min(sw - 1);
            (x0, (((fx - x0 as f32) * 256.0) as u32).min(256))
        })
        .collect();
    for y in 0..th {
        let fy = ((y as f32 + 0.5) * sh as f32 / th as f32 - 0.5).max(0.0);
        let y0 = (fy as usize).min(sh - 1);
        let y1 = (y0 + 1).min(sh - 1);
        let wy = (((fy - y0 as f32) * 256.0) as u32).min(256);
        let (r0, r1) = (&src[y0 * sw..(y0 + 1) * sw], &src[y1 * sw..(y1 + 1) * sw]);
        let row = &mut dst[(oy + y) * ww + ox..(oy + y) * ww + ox + tw];
        for (d, &(x0, wx)) in row.iter_mut().zip(&xs) {
            let x1 = (x0 + 1).min(sw - 1);
            *d = lerp(lerp(r0[x0], r0[x1], wx), lerp(r1[x0], r1[x1], wx), wy);
        }
    }
}

/// Shrinks a BGRA picture (rows `sstride` bytes apart) into `dst` (rows `dstride` apart) on the host, before the
/// encoder: bilinear for small reductions, an average of the covered pixels from 2x on (no shimmer on text and thin
/// lines). The rows are split between `threads` threads; 4K -> 1440p takes a few milliseconds on a desktop CPU.
pub fn shrink_bgra(src: &[u8], sw: usize, sh: usize, sstride: usize, dst: &mut [u8], dw: usize, dh: usize, dstride: usize, threads: usize) {
    if sw == 0 || sh == 0 || dw == 0 || dh == 0 || sstride < sw * 4 || dstride < dw * 4 {
        return;
    }
    if src.len() < sstride * (sh - 1) + sw * 4 || dst.len() < dstride * (dh - 1) + dw * 4 {
        return;
    }
    let boxy = sw >= dw * 2;
    // Per destination column: bilinear = left source pixel and the weight of the right one; box = first and
    // one-past-last source column.
    let xs: Vec<(usize, usize)> = (0..dw)
        .map(|x| {
            if boxy {
                let x0 = x * sw / dw;
                (x0, ((x + 1) * sw / dw).max(x0 + 1).min(sw))
            } else {
                let fx = ((x as f32 + 0.5) * sw as f32 / dw as f32 - 0.5).max(0.0);
                let x0 = (fx as usize).min(sw - 1);
                (x0, (((fx - x0 as f32) * 256.0) as usize).min(256))
            }
        })
        .collect();
    let px = |row: &[u8], x: usize| u32::from_le_bytes([row[x * 4], row[x * 4 + 1], row[x * 4 + 2], 0]);
    let band = |y_from: usize, rows: &mut [u8]| {
        for (i, out) in rows.chunks_mut(dstride).enumerate() {
            let y = y_from + i;
            if y >= dh {
                break;
            }
            let out = &mut out[..dw * 4];
            if sw == 2 * dw && sh == 2 * dh {
                // Exact 2x (4K -> 1080p). Contiguous 2x2 blocks, no column lookup
                // or variable division. LLVM can vectorize across output pixels.
                let start = 2 * y * sstride;
                let a = &src[start..][..sw * 4];
                let b = &src[start + sstride..][..sw * 4];
                for ((p, q), o) in a.chunks_exact(8).zip(b.chunks_exact(8)).zip(out.chunks_exact_mut(4)) {
                    for c in 0..3 {
                        o[c] = ((p[c] as u16 + p[c + 4] as u16 + q[c] as u16 + q[c + 4] as u16 + 2) >> 2) as u8;
                    }
                    o[3] = 255;
                }
            } else if boxy {
                let y0 = y * sh / dh;
                let y1 = ((y + 1) * sh / dh).max(y0 + 1).min(sh);
                for (o, &(x0, x1)) in out.chunks_exact_mut(4).zip(&xs) {
                    let (mut b, mut g, mut r) = (0u32, 0u32, 0u32);
                    for yy in y0..y1 {
                        let line = &src[yy * sstride + x0 * 4..yy * sstride + x1 * 4];
                        for p in line.chunks_exact(4) {
                            b += p[0] as u32;
                            g += p[1] as u32;
                            r += p[2] as u32;
                        }
                    }
                    let n = ((y1 - y0) * (x1 - x0)) as u32;
                    o.copy_from_slice(&[((b + n / 2) / n) as u8, ((g + n / 2) / n) as u8, ((r + n / 2) / n) as u8, 255]);
                }
            } else {
                let fy = ((y as f32 + 0.5) * sh as f32 / dh as f32 - 0.5).max(0.0);
                let y0 = (fy as usize).min(sh - 1);
                let y1 = (y0 + 1).min(sh - 1);
                let wy = (((fy - y0 as f32) * 256.0) as u32).min(256);
                let (r0, r1) = (&src[y0 * sstride..y0 * sstride + sw * 4], &src[y1 * sstride..y1 * sstride + sw * 4]);
                for (o, &(x0, wx)) in out.chunks_exact_mut(4).zip(&xs) {
                    let x1 = (x0 + 1).min(sw - 1);
                    let wx = wx as u32;
                    let v = lerp(lerp(px(r0, x0), px(r0, x1), wx), lerp(px(r1, x0), px(r1, x1), wx), wy) | 0xFF00_0000;
                    o.copy_from_slice(&v.to_le_bytes());
                }
            }
        }
    };
    let threads = threads.clamp(1, 16).min(dh);
    let per = dh.div_ceil(threads);
    if threads == 1 {
        band(0, dst);
        return;
    }
    std::thread::scope(|sc| {
        // The capture thread can work on the first band instead of idling.
        let (first, rest) = dst.split_at_mut((dstride * per).min(dst.len()));
        for (i, rows) in rest.chunks_mut(dstride * per).enumerate() {
            let band = &band;
            sc.spawn(move || band((i + 1) * per, rows));
        }
        band(0, first);
    });
}

/// Zoom limits of the viewer (1 = the whole picture).
pub const ZOOM_MAX: f32 = 8.0;

/// Keeps the top-left corner of the zoomed view (a fraction of the picture, per axis) inside the picture.
pub fn clamp_origin(origin: (f32, f32), z: f32) -> (f32, f32) {
    let max = (1.0 - 1.0 / z.max(1.0)).max(0.0);
    (origin.0.clamp(0.0, max), origin.1.clamp(0.0, max))
}

/// New origin after the zoom changes from `z` to `new_z` so that the point under the pointer stays under it.
/// `at` is the pointer as a fraction (0..1) of the area the picture is drawn in.
pub fn zoom_about(origin: (f32, f32), z: f32, new_z: f32, at: (f32, f32)) -> (f32, f32) {
    let (z, new_z) = (z.max(1.0), new_z.max(1.0));
    let p = (origin.0 + at.0 / z, origin.1 + at.1 / z);
    clamp_origin((p.0 - at.0 / new_z, p.1 - at.1 / new_z), new_z)
}

/// Like `blit_fit`, but shows only the part of `src` that starts at `origin` (fractions of the picture) and is
/// 1/`z` of it wide and high, magnified into the same fitted, centred rectangle (bilinear).
pub fn blit_zoom(dst: &mut [u32], ww: usize, wh: usize, src: &[u32], sw: usize, sh: usize, z: f32, origin: (f32, f32)) {
    if dst.len() < ww * wh {
        return;
    }
    dst[..ww * wh].fill(0);
    if sw == 0 || sh == 0 || src.len() < sw * sh {
        return;
    }
    let (tw, th) = fit_size(sw, sh, ww, wh);
    if tw == 0 || th == 0 {
        return;
    }
    let z = z.max(1.0);
    let origin = clamp_origin(origin, z);
    let (ox, oy) = ((ww - tw) / 2, (wh - th) / 2);
    let (x0f, y0f) = (origin.0 * sw as f32, origin.1 * sh as f32);
    let (kx, ky) = (sw as f32 / z / tw as f32, sh as f32 / z / th as f32);
    let xs: Vec<(usize, u32)> = (0..tw)
        .map(|x| {
            let fx = (x0f + (x as f32 + 0.5) * kx - 0.5).max(0.0);
            let x0 = (fx as usize).min(sw - 1);
            (x0, (((fx - x0 as f32) * 256.0) as u32).min(256))
        })
        .collect();
    for y in 0..th {
        let fy = (y0f + (y as f32 + 0.5) * ky - 0.5).max(0.0);
        let y0 = (fy as usize).min(sh - 1);
        let y1 = (y0 + 1).min(sh - 1);
        let wy = (((fy - y0 as f32) * 256.0) as u32).min(256);
        let (r0, r1) = (&src[y0 * sw..(y0 + 1) * sw], &src[y1 * sw..(y1 + 1) * sw]);
        let row = &mut dst[(oy + y) * ww + ox..(oy + y) * ww + ox + tw];
        for (d, &(x0, wx)) in row.iter_mut().zip(&xs) {
            let x1 = (x0 + 1).min(sw - 1);
            *d = lerp(lerp(r0[x0], r0[x1], wx), lerp(r1[x0], r1[x1], wx), wy);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zoom_keeps_the_point_under_the_pointer_and_stays_inside() {
        // zooming in at the centre: the centre of the picture stays in the centre
        let o = zoom_about((0.0, 0.0), 1.0, 2.0, (0.5, 0.5));
        assert!((o.0 - 0.25).abs() < 1e-6 && (o.1 - 0.25).abs() < 1e-6);
        // the point under the pointer is the same before and after
        let (z, nz, at, o0) = (2.0, 3.0, (0.8, 0.3), (0.25, 0.25));
        let o1 = zoom_about(o0, z, nz, at);
        assert!((o0.0 + at.0 / z - (o1.0 + at.0 / nz)).abs() < 1e-5);
        assert!((o0.1 + at.1 / z - (o1.1 + at.1 / nz)).abs() < 1e-5);
        // a corner cannot leave the picture, and zoom 1 always shows everything
        assert_eq!(zoom_about((0.0, 0.0), 1.0, 4.0, (1.0, 1.0)), (0.75, 0.75));
        assert_eq!(zoom_about((0.6, 0.6), 4.0, 1.0, (0.1, 0.9)), (0.0, 0.0));
        assert_eq!(clamp_origin((-1.0, 2.0), 2.0), (0.0, 0.5));
    }

    #[test]
    fn shrink_bgra_averages_and_is_the_same_on_any_number_of_threads() {
        // 8x8, left half blue 200, right half blue 100; padded rows on both sides
        let (sw, sh, sstride) = (8usize, 8usize, 40usize);
        let mut src = vec![7u8; sstride * sh];
        for y in 0..sh {
            for x in 0..sw {
                let p = &mut src[y * sstride + x * 4..y * sstride + x * 4 + 4];
                p.copy_from_slice(&[if x < 4 { 200 } else { 100 }, 50, 10, 0]);
            }
        }
        // 2x down (box): 4x4, exact averages, alpha set
        let dstride = 20usize;
        let mut d1 = vec![0u8; dstride * 4];
        shrink_bgra(&src, sw, sh, sstride, &mut d1, 4, 4, dstride, 1);
        assert_eq!(&d1[0..4], &[200, 50, 10, 255]);
        assert_eq!(&d1[12..16], &[100, 50, 10, 255]);
        assert_eq!(d1[16], 0, "row padding is not touched");
        let mut d3 = vec![0u8; dstride * 4];
        shrink_bgra(&src, sw, sh, sstride, &mut d3, 4, 4, dstride, 3);
        assert_eq!(d1, d3);
        // 1.33x down (bilinear): 6x6, flat areas keep their colour, the seam is in between
        let mut d = vec![0u8; 24 * 6];
        shrink_bgra(&src, sw, sh, sstride, &mut d, 6, 6, 24, 2);
        assert_eq!(&d[0..3], &[200, 50, 10]);
        assert_eq!(&d[20..23], &[100, 50, 10]);
        let mut d2 = vec![0u8; 24 * 6];
        shrink_bgra(&src, sw, sh, sstride, &mut d2, 6, 6, 24, 5);
        assert_eq!(d, d2);
        // short buffers are left alone
        shrink_bgra(&src[..10], sw, sh, sstride, &mut d, 6, 6, 24, 2);
        shrink_bgra(&src, sw, sh, sstride, &mut [0u8; 8], 6, 6, 24, 2);
    }

    #[test]
    fn half_size_exact_average_with_padding_and_odd_output() {
        let src: Vec<u8> = (0..6 * 43).map(|x| ((x * 71 + 5) % 256) as u8).collect();
        let mut out = [42; 3 * 22];
        shrink_bgra(&src, 10, 6, 43, &mut out, 5, 3, 22, 3);
        for y in 0..3 {
            for x in 0..5 {
                for c in 0..3 {
                    let i = y * 86 + x * 8 + c;
                    let sum: usize = [0, 4, 43, 47].into_iter().map(|k| src[i + k] as usize).sum();
                    assert_eq!(out[y * 22 + x * 4 + c], ((sum + 2) / 4) as u8);
                }
                assert_eq!(out[y * 22 + x * 4 + 3], 255);
            }
            assert_eq!(&out[y * 22 + 20..][..2], &[42, 42]);
        }
    }

    #[test]
    #[ignore]
    fn shrink_bgra_speed() {
        let (sw, sh) = (3840usize, 2160usize);
        let src: Vec<u8> = (0..sw * sh * 4).map(|i| (i * 31 % 251) as u8).collect();
        for (dw, dh) in [(2560usize, 1440usize), (1920, 1080), (1280, 720)] {
            let mut dst = vec![0u8; dw * dh * 4];
            for threads in [1usize, 4, 8] {
                let t = std::time::Instant::now();
                for _ in 0..20 {
                    shrink_bgra(&src, sw, sh, sw * 4, &mut dst, dw, dh, dw * 4, threads);
                }
                println!("4K -> {dw}x{dh}, {threads} thr: {:.1} ms", t.elapsed().as_secs_f64() * 50.0);
            }
        }
    }

    #[test]
    fn blit_zoom_magnifies_the_chosen_part() {
        // 8x8 picture: columns 0..2 are 1, the rest 2; zoom 2 on the right half fills the window with 2
        let src: Vec<u32> = (0..64).map(|i| if i % 8 < 3 { 1 } else { 2 }).collect();
        let mut dst = vec![9u32; 64];
        blit_zoom(&mut dst, 8, 8, &src, 8, 8, 2.0, (0.5, 0.0));
        assert!(dst.iter().all(|&p| p == 2), "{dst:?}");
        // the left half shows both values, magnified: the 1s take more than their 3 columns
        blit_zoom(&mut dst, 8, 8, &src, 8, 8, 2.0, (0.0, 0.0));
        assert!(dst[..8].iter().filter(|&&p| p == 1).count() >= 5, "{:?}", &dst[..8]);
        // zoom 1 is the plain picture
        let mut dst = vec![9u32; 64];
        blit_zoom(&mut dst, 8, 8, &src, 8, 8, 1.0, (0.0, 0.0));
        assert_eq!(dst, src);
        // short buffers are left alone
        blit_zoom(&mut [0u32; 3], 8, 8, &src, 8, 8, 2.0, (0.0, 0.0));
    }

    #[test]
    fn fit_keeps_aspect() {
        assert_eq!(fit_size(1920, 1080, 960, 600), (960, 540));
        assert_eq!(fit_size(1920, 1080, 1000, 400), (711, 400));
        assert_eq!(fit_size(100, 100, 300, 200), (200, 200));
        assert_eq!(fit_size(0, 5, 10, 10), (0, 0));
        assert_eq!(fit_size(10, 10, 0, 10), (0, 0));
    }

    #[test]
    fn matches_window_tolerates_two_pixels() {
        assert!(matches_window(1280, 720, 1280, 720));
        assert!(matches_window(1279, 720, 1280, 720));
        assert!(matches_window(1280, 718, 1280, 720));
        assert!(!matches_window(1920, 1080, 1280, 720)); // picture bigger than the window
        assert!(!matches_window(640, 360, 1280, 720)); // window grew, picture not yet
        assert!(matches_window(1280, 700, 1280, 720)); // a different aspect is fine: it only has to be the fitted size
    }

    #[test]
    fn solid_colour_stays_solid_and_letterbox_is_black() {
        let src = vec![0x00_80_40_20u32; 64 * 36];
        let mut dst = vec![1u32; 200 * 200];
        blit_fit(&mut dst, 200, 200, &src, 64, 36);
        let (tw, th) = fit_size(64, 36, 200, 200);
        assert_eq!((tw, th), (200, 113));
        let (ox, oy) = (0, (200 - th) / 2);
        for y in 0..200 {
            for x in 0..200 {
                let inside = x >= ox && x < ox + tw && y >= oy && y < oy + th;
                let v = dst[y * 200 + x];
                if inside {
                    assert_eq!(v, 0x00_80_40_20, "at {x},{y}");
                } else {
                    assert_eq!(v, 0);
                }
            }
        }
    }

    #[test]
    fn same_size_is_a_copy() {
        let src: Vec<u32> = (0..40 * 30).map(|i| ((i as u32).wrapping_mul(2654435761)) & 0x00FF_FFFF).collect();
        let mut dst = vec![0u32; 40 * 30];
        blit_fit(&mut dst, 40, 30, &src, 40, 30);
        assert_eq!(dst, src);
    }

    #[test]
    fn downscale_averages_neighbours_and_never_goes_out_of_bounds() {
        // black | white halves, scaled to half width: the middle must be a grey, not a hard edge.
        let mut src = vec![0u32; 8 * 2];
        for y in 0..2 {
            for x in 4..8 {
                src[y * 8 + x] = 0x00FF_FFFF;
            }
        }
        let mut dst = vec![0u32; 4 * 2];
        blit_fit(&mut dst, 4, 2, &src, 8, 2);
        assert_eq!(dst[0], 0);
        assert_eq!(dst[3], 0x00FF_FFFF);
        for (sw, sh, ww, wh) in [(1, 1, 1, 1), (3, 7, 5, 2), (1920, 1080, 7, 3), (2, 2, 1000, 3), (5, 5, 0, 0)] {
            let src = vec![0x00_11_22_33u32; sw * sh];
            let mut dst = vec![0u32; ww * wh];
            blit_fit(&mut dst, ww, wh, &src, sw, sh);
        }
        blit_fit(&mut [], 10, 10, &[1], 1, 1); // short destination: nothing happens
    }
}
