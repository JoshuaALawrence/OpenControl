use image::RgbaImage;

const MAX_THREADS: usize = 4;
/// Below this many source pixels starting threads costs more than it saves.
const PIXELS_PER_THREAD: usize = 150_000;

pub(crate) fn threads_for(pixels: usize) -> usize {
    std::thread::available_parallelism()
        .map_or(1, |n| n.get())
        .min(MAX_THREADS)
        .min(pixels / PIXELS_PER_THREAD)
        .max(1)
}

/// Weights of the source pixels `start..start + weights.len()` for one output pixel.
struct Taps {
    start: usize,
    weights: Vec<u16>,
}

/// Triangle filter widened by the shrink factor, so every source pixel counts.
/// The weights of an output pixel add up to exactly `one`.
fn triangle(src: usize, dst: usize, one: u32) -> Vec<Taps> {
    let ratio = src as f64 / dst as f64;
    let reach = ratio.max(1.0);
    (0..dst)
        .map(|i| {
            let centre = (i as f64 + 0.5) * ratio;
            let start = (centre - reach).floor().max(0.0) as usize;
            let end = ((centre + reach).ceil() as usize).min(src);
            let raw: Vec<f64> = (start..end)
                .map(|p| (1.0 - (p as f64 + 0.5 - centre).abs() / reach).max(0.0))
                .collect();
            let total: f64 = raw.iter().sum();
            // Rounding the running total instead of each weight keeps the sum exact.
            let (mut sum, mut given) = (0.0, 0);
            let mut weights: Vec<u16> = raw
                .iter()
                .map(|w| {
                    sum += w;
                    let upto = (sum / total * one as f64).round() as u32;
                    let w = upto - given;
                    given = upto;
                    w as u16
                })
                .collect();
            let lead = weights.iter().take_while(|&&w| w == 0).count();
            weights.drain(..lead);
            while weights.last() == Some(&0) {
                weights.pop();
            }
            Taps {
                start: start + lead,
                weights,
            }
        })
        .collect()
}

/// Shrink an RGBA image: rows are combined first (8-bit weights in 16-bit sums), then
/// columns with 14-bit weights.
pub(crate) fn shrink(img: &RgbaImage, nw: u32, nh: u32) -> RgbaImage {
    let (w, h) = (img.width() as usize, img.height() as usize);
    let (nw_, nh_) = (nw as usize, nh as usize);
    let rows = triangle(h, nh_, 256);
    let cols = triangle(w, nw_, 1 << 14);
    let src = img.as_raw();
    let mut out = vec![0u8; nw_ * nh_ * 4];
    let band = nh_.div_ceil(threads_for(w * h));
    std::thread::scope(|s| {
        for (dst, rows) in out.chunks_mut(band * nw_ * 4).zip(rows.chunks(band)) {
            let cols = &cols;
            s.spawn(move || {
                let mut acc = vec![0u16; w * 4];
                for (dst, row) in dst.chunks_exact_mut(nw_ * 4).zip(rows) {
                    acc.fill(0);
                    for (i, &weight) in row.weights.iter().enumerate() {
                        let at = (row.start + i) * w * 4;
                        for (a, &v) in acc.iter_mut().zip(&src[at..at + w * 4]) {
                            *a += v as u16 * weight;
                        }
                    }
                    for (px, col) in dst.as_chunks_mut::<4>().0.iter_mut().zip(cols) {
                        let mut sum = [1u32 << 21; 4];
                        let from = &acc[col.start * 4..(col.start + col.weights.len()) * 4];
                        for (p, &weight) in from.as_chunks::<4>().0.iter().zip(&col.weights) {
                            for c in 0..4 {
                                sum[c] += p[c] as u32 * weight as u32;
                            }
                        }
                        for c in 0..4 {
                            px[c] = (sum[c] >> 22) as u8;
                        }
                    }
                }
            });
        }
    });
    RgbaImage::from_raw(nw, nh, out).expect("buffer matches the size")
}

/// Brightness averages on a `grid` x `grid` raster, weighted like a triangle-filtered
/// thumbnail. None when the image is smaller than the raster.
pub(crate) fn thumbnail(rgba: &[u8], w: usize, h: usize, grid: usize) -> Option<Vec<u8>> {
    if w < grid || h < grid || rgba.len() < w * h * 4 {
        return None;
    }
    // Pixel p lies between cell centres `cell` and `cell + 1`; `part` goes to the latter.
    let split = |p: usize, len: usize| {
        let at = (p as f64 + 0.5) * grid as f64 / len as f64 + 0.5;
        (at as usize, (at.fract() * 256.0).round() as u32)
    };
    let xs: Vec<(usize, u32)> = (0..w).map(|x| split(x, w)).collect();
    let mut runs: Vec<(usize, Vec<u16>)> = Vec::new();
    for &(cell, part) in &xs {
        match runs.last_mut() {
            Some((c, parts)) if *c == cell => parts.push(part as u16),
            _ => runs.push((cell, vec![part as u16])),
        }
    }
    // One extra cell on either side catches the weight that falls off the edge.
    let side = grid + 2;
    let band = h.div_ceil(threads_for(w * h));
    let partial: Vec<Vec<u64>> = std::thread::scope(|s| {
        let handles: Vec<_> = rgba[..w * h * 4]
            .chunks(band * w * 4)
            .enumerate()
            .map(|(b, rows)| {
                let runs = &runs;
                s.spawn(move || {
                    let mut acc = vec![0u64; side * side];
                    let mut line = vec![0u32; side];
                    for (i, row) in rows.chunks_exact(w * 4).enumerate() {
                        line.fill(0);
                        let mut rest = row;
                        for (cell, parts) in runs {
                            let (run, tail) = rest.split_at(parts.len() * 4);
                            rest = tail;
                            let (mut sum, mut next) = (0u32, 0u32);
                            for (p, &part) in run.as_chunks::<4>().0.iter().zip(parts) {
                                let v = p[0] as u32 + p[1] as u32 + p[2] as u32;
                                sum += v;
                                next += v * part as u32;
                            }
                            line[*cell] += sum * 256 - next;
                            line[*cell + 1] += next;
                        }
                        let (cell, part) = split(b * band + i, h);
                        for (x, &v) in line.iter().enumerate() {
                            acc[cell * side + x] += v as u64 * (256 - part) as u64;
                            acc[(cell + 1) * side + x] += v as u64 * part as u64;
                        }
                    }
                    acc
                })
            })
            .collect();
        handles.into_iter().filter_map(|h| h.join().ok()).collect()
    });

    let weight = |len: usize| {
        let mut sums = vec![0u64; side];
        for p in 0..len {
            let (cell, part) = split(p, len);
            sums[cell] += 256 - part as u64;
            sums[cell + 1] += part as u64;
        }
        sums
    };
    let (wx, wy) = (weight(w), weight(h));
    let mut out = Vec::with_capacity(grid * grid);
    for y in 1..=grid {
        for x in 1..=grid {
            let sum: u64 = partial.iter().map(|p| p[y * side + x]).sum();
            let total = 3 * wx[x] * wy[y];
            out.push(((sum + total / 2) / total) as u8);
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::Rgba;

    fn picture(w: u32, h: u32) -> RgbaImage {
        RgbaImage::from_fn(w, h, |x, y| {
            let text = (x / 2 * 7 + y / 3 * 5) % 11 < 3 && (y / 14) % 2 == 0;
            Rgba(if text {
                [20, 20, 20, 255]
            } else {
                [(x * 255 / w) as u8, 240, (y * 255 / h) as u8, 255]
            })
        })
    }

    #[test]
    fn shrink_matches_the_reference_filter() {
        for (w, h, nw, nh) in [
            (1920, 1080, 1456, 819),
            (700, 333, 699, 40),
            (90, 2000, 3, 91),
            (50, 40, 1, 1),
        ] {
            let img = picture(w, h);
            let got = shrink(&img, nw, nh);
            let want = image::imageops::resize(&img, nw, nh, image::imageops::Triangle);
            assert_eq!(got.dimensions(), (nw, nh));
            let error: f64 = got
                .as_raw()
                .iter()
                .zip(want.as_raw())
                .map(|(a, b)| (*a as f64 - *b as f64).powi(2))
                .sum::<f64>()
                / got.as_raw().len() as f64;
            assert!(
                error < 0.65,
                "{w}x{h}->{nw}x{nh}: mean square error {error}"
            );
            assert!(got.pixels().all(|p| p.0[3] == 255));
        }
    }

    #[test]
    fn thumbnail_matches_the_reference_filter() {
        for (w, h) in [(1920, 1080), (333, 47), (32, 32)] {
            let img = picture(w, h);
            let got = thumbnail(img.as_raw(), w as usize, h as usize, 32).unwrap();
            let want = image::imageops::resize(&img, 32, 32, image::imageops::Triangle);
            for (a, p) in got.iter().zip(want.pixels()) {
                let b = p.0[..3].iter().map(|&v| v as i32).sum::<i32>() / 3;
                assert!((*a as i32 - b).abs() <= 2, "{w}x{h}: {a} {b}");
            }
        }
        assert!(thumbnail(&[0; 31 * 99 * 4], 31, 99, 32).is_none());
    }
}
