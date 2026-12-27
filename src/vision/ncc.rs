//! Exact normalized cross-correlation template search.
//!
//! Every position gets an upper bound on its score from block averages (k x k pixels),
//! which costs k*k times less than the score itself. By Cauchy-Schwarz the detail lost
//! inside the blocks can add at most the product of the two residual norms, so a position
//! whose bound is below the bar can be skipped without ever missing the best match.
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};

const MAX_THREADS: usize = 4;
/// Covers f32 rounding in the block sums; the bound itself is strict.
const SLACK: f64 = 1e-3;
/// Lets a pixel-identical match pass a threshold of exactly 1.0.
const SCORE_EPS: f64 = 5e-5;
/// Below this summed squared deviation (gray * 1000 units) a window is a flat colour.
const FLAT: f64 = 1e3;

#[derive(Clone, Copy, Debug)]
pub struct Hit {
    pub score: f64,
    pub x: u32,
    pub y: u32,
}

/// Luma * 1000 - 127500: whole numbers, so f32 block sums up to 8x8 stay exact.
pub struct Gray {
    pub w: usize,
    pub h: usize,
    px: Vec<f32>,
}

fn thread_count() -> usize {
    std::thread::available_parallelism()
        .map_or(1, |n| n.get())
        .min(MAX_THREADS)
}

impl Gray {
    pub fn from_rgba(rgba: &[u8], w: usize, h: usize) -> Option<Gray> {
        if w == 0 || h == 0 || rgba.len() < w * h * 4 {
            return None;
        }
        let mut px = vec![0f32; w * h];
        let rows = h.div_ceil(thread_count());
        std::thread::scope(|s| {
            for (dst, src) in px.chunks_mut(rows * w).zip(rgba.chunks(rows * w * 4)) {
                s.spawn(move || {
                    for (d, p) in dst.iter_mut().zip(src.chunks_exact(4)) {
                        let v = 299 * p[0] as i32 + 587 * p[1] as i32 + 114 * p[2] as i32;
                        *d = (v - 127_500) as f32;
                    }
                });
            }
        });
        Some(Gray { w, h, px })
    }

    pub fn is_flat(&self) -> bool {
        self.px.iter().all(|&v| v == self.px[0])
    }
}

/// `corr`: dot products of a `tw` x `th` template with `out.len()` neighbouring windows.
/// `dot`: one dot product. Both read `s` with a row stride in elements.
macro_rules! kernels {
    ($name:ident, $feature:literal, $lanes:literal, $zero:ident, $set1:ident, $load:ident,
     $store:ident, $madd:expr) => {
        mod $name {
            use std::arch::x86_64::*;

            #[target_feature(enable = $feature)]
            pub unsafe fn corr(
                s: *const f32,
                stride: usize,
                t: &[f32],
                tw: usize,
                out: &mut [f32],
            ) {
                // SAFETY: the caller keeps every window inside the slice behind `s`.
                unsafe {
                    const REGS: usize = 8;
                    let n = out.len();
                    let mut i = 0;
                    while i + REGS * $lanes <= n {
                        let mut acc = [$zero(); REGS];
                        for (r, row) in t.chunks_exact(tw).enumerate() {
                            let base = s.add(r * stride + i);
                            for (c, &v) in row.iter().enumerate() {
                                let v = $set1(v);
                                let p = base.add(c);
                                acc[0] = $madd(v, $load(p), acc[0]);
                                acc[1] = $madd(v, $load(p.add($lanes)), acc[1]);
                                acc[2] = $madd(v, $load(p.add(2 * $lanes)), acc[2]);
                                acc[3] = $madd(v, $load(p.add(3 * $lanes)), acc[3]);
                                acc[4] = $madd(v, $load(p.add(4 * $lanes)), acc[4]);
                                acc[5] = $madd(v, $load(p.add(5 * $lanes)), acc[5]);
                                acc[6] = $madd(v, $load(p.add(6 * $lanes)), acc[6]);
                                acc[7] = $madd(v, $load(p.add(7 * $lanes)), acc[7]);
                            }
                        }
                        for (j, a) in acc.iter().enumerate() {
                            $store(out.as_mut_ptr().add(i + j * $lanes), *a);
                        }
                        i += REGS * $lanes;
                    }
                    while i + $lanes <= n {
                        let mut acc = $zero();
                        for (r, row) in t.chunks_exact(tw).enumerate() {
                            let base = s.add(r * stride + i);
                            for (c, &v) in row.iter().enumerate() {
                                acc = $madd($set1(v), $load(base.add(c)), acc);
                            }
                        }
                        $store(out.as_mut_ptr().add(i), acc);
                        i += $lanes;
                    }
                    while i < n {
                        out[i] = super::scalar::dot(s.add(i), stride, t, tw) as f32;
                        i += 1;
                    }
                }
            }

            #[target_feature(enable = $feature)]
            pub unsafe fn dot(s: *const f32, stride: usize, t: &[f32], tw: usize) -> f64 {
                // SAFETY: the caller keeps every window inside the slice behind `s`.
                unsafe {
                    let mut total = 0f64;
                    for (r, row) in t.chunks_exact(tw).enumerate() {
                        let base = s.add(r * stride);
                        let (mut a, mut b) = ($zero(), $zero());
                        let mut c = 0;
                        while c + 2 * $lanes <= tw {
                            a = $madd($load(row.as_ptr().add(c)), $load(base.add(c)), a);
                            b = $madd(
                                $load(row.as_ptr().add(c + $lanes)),
                                $load(base.add(c + $lanes)),
                                b,
                            );
                            c += 2 * $lanes;
                        }
                        let mut lanes = [0f32; 2 * $lanes];
                        $store(lanes.as_mut_ptr(), a);
                        $store(lanes.as_mut_ptr().add($lanes), b);
                        for v in lanes {
                            total += v as f64;
                        }
                        while c < tw {
                            total += row[c] as f64 * *base.add(c) as f64;
                            c += 1;
                        }
                    }
                    total
                }
            }
        }
    };
}

#[cfg(target_arch = "x86_64")]
kernels!(
    avx,
    "avx2,fma",
    8,
    _mm256_setzero_ps,
    _mm256_set1_ps,
    _mm256_loadu_ps,
    _mm256_storeu_ps,
    |a, b, c| _mm256_fmadd_ps(a, b, c)
);
#[cfg(target_arch = "x86_64")]
kernels!(
    sse,
    "sse2",
    4,
    _mm_setzero_ps,
    _mm_set1_ps,
    _mm_loadu_ps,
    _mm_storeu_ps,
    |a, b, c| _mm_add_ps(_mm_mul_ps(a, b), c)
);

mod scalar {
    pub unsafe fn dot(s: *const f32, stride: usize, t: &[f32], tw: usize) -> f64 {
        // SAFETY: the caller keeps every window inside the slice behind `s`.
        unsafe {
            let mut total = 0f64;
            for (r, row) in t.chunks_exact(tw).enumerate() {
                for (c, &v) in row.iter().enumerate() {
                    total += v as f64 * *s.add(r * stride + c) as f64;
                }
            }
            total
        }
    }

    #[cfg(not(target_arch = "x86_64"))]
    pub unsafe fn corr(s: *const f32, stride: usize, t: &[f32], tw: usize, out: &mut [f32]) {
        // SAFETY: the caller keeps every window inside the slice behind `s`.
        unsafe {
            for (i, o) in out.iter_mut().enumerate() {
                *o = dot(s.add(i), stride, t, tw) as f32;
            }
        }
    }
}

/// Bounds-checked front end for the unsafe kernels.
fn corr(s: &[f32], at: usize, stride: usize, t: &[f32], tw: usize, out: &mut [f32]) {
    if out.is_empty() {
        return;
    }
    let th = t.len() / tw;
    assert!(at + (th - 1) * stride + tw + out.len() - 1 <= s.len());
    let p = s[at..].as_ptr();
    #[cfg(target_arch = "x86_64")]
    unsafe {
        if is_x86_feature_detected!("avx2") && is_x86_feature_detected!("fma") {
            avx::corr(p, stride, t, tw, out)
        } else {
            sse::corr(p, stride, t, tw, out)
        }
    }
    #[cfg(not(target_arch = "x86_64"))]
    unsafe {
        scalar::corr(p, stride, t, tw, out)
    }
}

fn dot(s: &[f32], at: usize, stride: usize, t: &[f32], tw: usize) -> f64 {
    let th = t.len() / tw;
    assert!(at + (th - 1) * stride + tw <= s.len());
    let p = s[at..].as_ptr();
    #[cfg(target_arch = "x86_64")]
    unsafe {
        if is_x86_feature_detected!("avx2") && is_x86_feature_detected!("fma") {
            avx::dot(p, stride, t, tw)
        } else {
            sse::dot(p, stride, t, tw)
        }
    }
    #[cfg(not(target_arch = "x86_64"))]
    unsafe {
        scalar::dot(p, stride, t, tw)
    }
}

/// k x k block sums at every pixel offset. A row holds the k horizontal phases one after
/// another, so windows that are k pixels apart are neighbours in memory.
struct Blocks {
    k: usize,
    seg: usize,
    px: Vec<f32>,
}

impl Blocks {
    fn new(g: &Gray, k: usize) -> Blocks {
        let (cols, rows) = (g.w - k + 1, g.h - k + 1);
        let seg = cols.div_ceil(k);
        let row = seg * k;
        let mut px = vec![0f32; row * rows];
        let band = rows.div_ceil(thread_count());
        std::thread::scope(|s| {
            for (b, dst) in px.chunks_mut(band * row).enumerate() {
                s.spawn(move || {
                    let mut col = vec![0f32; g.w];
                    let first = b * band;
                    for y in first..first + k - 1 {
                        add_row(&mut col, &g.px[y * g.w..], 1.0);
                    }
                    for (i, out) in dst.chunks_exact_mut(row).enumerate() {
                        let y = first + i;
                        add_row(&mut col, &g.px[(y + k - 1) * g.w..], 1.0);
                        let mut sum: f32 = col[..k - 1].iter().sum();
                        for x in 0..cols {
                            sum += col[x + k - 1];
                            out[(x % k) * seg + x / k] = sum;
                            sum -= col[x];
                        }
                        add_row(&mut col, &g.px[y * g.w..], -1.0);
                    }
                });
            }
        });
        Blocks { k, seg, px }
    }

    fn row(&self, y: usize) -> &[f32] {
        let n = self.seg * self.k;
        &self.px[y * n..(y + 1) * n]
    }
}

fn add_row(acc: &mut [f32], row: &[f32], sign: f32) {
    for (a, &v) in acc.iter_mut().zip(row) {
        *a += sign * v;
    }
}

/// Column sums and sums of squares over a sliding set of rows.
struct Columns {
    sum: Vec<f64>,
    sq: Vec<f64>,
}

impl Columns {
    fn new(n: usize) -> Columns {
        Columns {
            sum: vec![0.0; n],
            sq: vec![0.0; n],
        }
    }

    fn add(&mut self, row: &[f32], sign: f64) {
        for ((s, q), &v) in self.sum.iter_mut().zip(&mut self.sq).zip(row) {
            let v = v as f64;
            *s += sign * v;
            *q += sign * v * v;
        }
    }

    /// Sums over `width` columns starting at each of the `out.len()` columns from `at`.
    fn windows(&self, at: usize, width: usize, out: &mut [(f64, f64)]) {
        let (mut s, mut q) = (0.0, 0.0);
        for i in at..at + width - 1 {
            s += self.sum[i];
            q += self.sq[i];
        }
        for (i, o) in out.iter_mut().enumerate() {
            s += self.sum[at + i + width - 1];
            q += self.sq[at + i + width - 1];
            *o = (s, q);
            s -= self.sum[at + i];
            q -= self.sq[at + i];
        }
    }
}

struct Template {
    w: usize,
    h: usize,
    /// Zero-mean pixels.
    dev: Vec<f32>,
    norm: f64,
    /// Zero-mean block averages, with the block grid anchored at the top-left corner.
    blocks: Vec<f32>,
    bw: usize,
    bh: usize,
    /// Pixel sum of the block part of the template; not zero when a border is cut off.
    block_sum: f64,
    block_norm: f64,
    /// Norm of everything the block averages do not describe.
    rest: f64,
}

impl Template {
    fn new(t: &Gray, k: usize) -> Template {
        let n = (t.w * t.h) as f64;
        let mean = t.px.iter().map(|&v| v as f64).sum::<f64>() / n;
        let energy: f64 = t.px.iter().map(|&v| (v as f64 - mean).powi(2)).sum();
        let (bw, bh) = (t.w / k, t.h / k);
        let k2 = (k * k) as f64;
        let mut blocks = Vec::with_capacity(bw * bh);
        let (mut block_sum, mut block_energy) = (0.0, 0.0);
        for by in 0..bh {
            for bx in 0..bw {
                let mut sum = 0f64;
                for y in by * k..(by + 1) * k {
                    for x in bx * k..(bx + 1) * k {
                        sum += t.px[y * t.w + x] as f64;
                    }
                }
                let v = sum / k2 - mean;
                blocks.push(v as f32);
                block_sum += v * k2;
                block_energy += v * v * k2;
            }
        }
        Template {
            w: t.w,
            h: t.h,
            dev: t.px.iter().map(|&v| (v as f64 - mean) as f32).collect(),
            norm: energy.sqrt(),
            blocks,
            bw,
            bh,
            block_sum,
            block_norm: block_energy.sqrt(),
            rest: (energy - block_energy).max(0.0).sqrt(),
        }
    }
}

struct Candidate {
    bound: f32,
    x: u32,
    y: u32,
    energy: f64,
}

/// The score a position must beat. In best-match mode it rises as matches are found.
struct Bar(AtomicU32);

impl Bar {
    fn get(&self) -> f64 {
        f32::from_bits(self.0.load(Ordering::Relaxed)) as f64
    }

    fn raise(&self, score: f64) {
        let _ = self
            .0
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |old| {
                (score as f32 > f32::from_bits(old)).then(|| (score as f32).to_bits())
            });
    }
}

struct Search<'a> {
    scene: &'a Gray,
    t: Template,
    blocks: Blocks,
    bar: Bar,
    best_only: bool,
}

impl Search<'_> {
    fn score(&self, x: usize, y: usize, energy: f64) -> f64 {
        let at = y * self.scene.w + x;
        dot(&self.scene.px, at, self.scene.w, &self.t.dev, self.t.w) / (energy.sqrt() * self.t.norm)
    }

    /// Bound every position whose top row is in `y0..y1`; return those that may qualify.
    fn scan(&self, y0: usize, y1: usize) -> Vec<Candidate> {
        let (s, t, b, k) = (self.scene, &self.t, &self.blocks, self.blocks.k);
        let cols = s.w - t.w + 1;
        let n = (t.w * t.h) as f64;
        let k2 = (k * k) as f64;
        let covered = (t.bw * t.bh) as f64 * k2;

        let mut full = Columns::new(s.w);
        for y in y0..y0 + t.h - 1 {
            full.add(&s.px[y * s.w..], 1.0);
        }
        let mut phases: Vec<Columns> = (0..k).map(|_| Columns::new(b.seg * k)).collect();
        let mut win = vec![(0.0, 0.0); cols];
        let mut low = vec![0f32; b.seg];
        let mut bwin = vec![(0.0, 0.0); b.seg];
        let mut best_low = -1.0;
        let mut out = Vec::new();

        for y in y0..y1 {
            full.add(&s.px[(y + t.h - 1) * s.w..], 1.0);
            full.windows(0, t.w, &mut win);
            full.add(&s.px[y * s.w..], -1.0);

            let phase = &mut phases[y % k];
            if y < y0 + k {
                for r in 0..t.bh - 1 {
                    phase.add(b.row(y + r * k), 1.0);
                }
            }
            phase.add(b.row(y + (t.bh - 1) * k), 1.0);

            let bar = self.bar.get();
            let mut row_best: Option<(f64, usize, f64)> = None;
            for px in 0..k.min(cols) {
                let count = (cols - px).div_ceil(k);
                let low = &mut low[..count];
                let bwin = &mut bwin[..count];
                let stride = b.seg * k * k;
                let at = y * b.seg * k + px * b.seg;
                corr(&b.px, at, stride, &t.blocks, t.bw, low);
                phase.windows(px * b.seg, t.bw, bwin);
                for (i, (&d, &(bs, bq))) in low.iter().zip(bwin.iter()).enumerate() {
                    let x = i * k + px;
                    let (ws, wq) = win[x];
                    let mean = ws / n;
                    let energy = wq - ws * mean;
                    if energy < FLAT {
                        continue;
                    }
                    let kept = (bq / k2 - 2.0 * mean * bs + covered * mean * mean).max(0.0);
                    let d = d as f64 - mean * t.block_sum;
                    let bound = (d + (energy - kept).max(0.0).sqrt() * t.rest)
                        / (energy.sqrt() * t.norm)
                        + SLACK;
                    if bound < bar {
                        continue;
                    }
                    out.push(Candidate {
                        bound: bound as f32,
                        x: x as u32,
                        y: y as u32,
                        energy,
                    });
                    if self.best_only {
                        let rough = d / (kept.sqrt() * t.block_norm).max(1.0);
                        if rough > best_low && row_best.is_none_or(|(r, ..)| rough > r) {
                            row_best = Some((rough, x, energy));
                        }
                    }
                }
            }
            if let Some((rough, x, energy)) = row_best {
                best_low = rough;
                self.bar.raise(self.score(x, y, energy));
            }
            phase.add(b.row(y), -1.0);
        }
        out
    }

    fn refine(&self, candidates: &[Candidate], next: &AtomicUsize) -> Vec<Hit> {
        const CHUNK: usize = 32;
        let mut hits = Vec::new();
        loop {
            let from = next.fetch_add(CHUNK, Ordering::Relaxed);
            let Some(rest) = candidates.get(from..) else {
                return hits;
            };
            for c in rest.iter().take(CHUNK) {
                if (c.bound as f64) < self.bar.get() {
                    return hits;
                }
                let score = self.score(c.x as usize, c.y as usize, c.energy);
                if score < self.bar.get() - SCORE_EPS {
                    continue;
                }
                hits.push(Hit {
                    score,
                    x: c.x,
                    y: c.y,
                });
                if self.best_only {
                    self.bar.raise(score);
                }
            }
        }
    }
}

fn block_size(w: usize, h: usize) -> usize {
    match w.min(h) {
        0..=7 => 1,
        8..=15 => 2,
        16..=31 => 4,
        _ => 8,
    }
}

/// Positions scoring at least `threshold`, best first (ties: top-left first). With
/// `best_only` the result holds just the single best position. Flat windows never match.
pub fn search(scene: &Gray, template: &Gray, threshold: f64, best_only: bool) -> Vec<Hit> {
    search_with(
        scene,
        template,
        threshold,
        best_only,
        block_size(template.w, template.h),
    )
}

fn search_with(
    scene: &Gray,
    template: &Gray,
    threshold: f64,
    best_only: bool,
    k: usize,
) -> Vec<Hit> {
    if template.w > scene.w || template.h > scene.h || template.is_flat() {
        return Vec::new();
    }
    let search = Search {
        scene,
        t: Template::new(template, k),
        blocks: Blocks::new(scene, k),
        bar: Bar(AtomicU32::new((threshold as f32).to_bits())),
        best_only,
    };
    let rows = scene.h - template.h + 1;
    let threads = thread_count();
    let band = rows.div_ceil(threads * 4).max(32);
    let next = AtomicUsize::new(0);
    let mut candidates: Vec<Candidate> = in_parallel(threads, || {
        let mut out = Vec::new();
        loop {
            let y0 = next.fetch_add(band, Ordering::Relaxed);
            if y0 >= rows {
                return out;
            }
            out.append(&mut search.scan(y0, (y0 + band).min(rows)));
        }
    });

    let bar = search.bar.get();
    candidates.retain(|c| c.bound as f64 >= bar);
    candidates.sort_unstable_by(|a, b| b.bound.total_cmp(&a.bound));
    let next = AtomicUsize::new(0);
    let mut hits = in_parallel(threads, || search.refine(&candidates, &next));
    hits.sort_unstable_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then((a.y, a.x).cmp(&(b.y, b.x)))
    });
    if best_only {
        hits.truncate(1);
    }
    hits
}

fn in_parallel<T: Send>(threads: usize, work: impl Fn() -> Vec<T> + Sync) -> Vec<T> {
    std::thread::scope(|s| {
        let handles: Vec<_> = (0..threads).map(|_| s.spawn(&work)).collect();
        let mut out = Vec::new();
        for h in handles {
            match h.join() {
                Ok(mut part) => out.append(&mut part),
                Err(panic) => std::panic::resume_unwind(panic),
            }
        }
        out
    })
}

/// Keep the best hit of every cluster: a weaker hit is dropped when it overlaps a kept one
/// by more than half in both directions. `hits` must be sorted best first.
pub fn suppress(hits: &[Hit], tw: u32, th: u32, limit: usize) -> Vec<Hit> {
    let mut kept: Vec<Hit> = Vec::new();
    for h in hits {
        if kept.len() == limit {
            break;
        }
        if !kept
            .iter()
            .any(|k| k.x.abs_diff(h.x) * 2 < tw && k.y.abs_diff(h.y) * 2 < th)
        {
            kept.push(*h);
        }
    }
    kept
}

#[cfg(test)]
mod tests {
    use super::*;

    pub struct Rng(pub u64);
    impl Rng {
        fn next(&mut self, n: u32) -> u32 {
            self.0 = self
                .0
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            ((self.0 >> 33) % n as u64) as u32
        }
    }

    /// Flat panels, text-like strokes and optional noise: the shapes a UI is made of.
    fn scene(rng: &mut Rng, w: u32, h: u32, noise: u32) -> Vec<u8> {
        let mut px = vec![240u8; (w * h * 4) as usize];
        for _ in 0..60 {
            let (rw, rh) = (1 + rng.next(w / 3), 1 + rng.next(12));
            let (x0, y0) = (rng.next(w), rng.next(h));
            let c = [
                rng.next(256) as u8,
                rng.next(256) as u8,
                rng.next(256) as u8,
            ];
            for y in y0..(y0 + rh).min(h) {
                for x in x0..(x0 + rw).min(w) {
                    let i = ((y * w + x) * 4) as usize;
                    px[i..i + 3].copy_from_slice(&c);
                }
            }
        }
        if noise > 0 {
            for v in px.iter_mut() {
                *v = v.saturating_sub(rng.next(noise) as u8);
            }
        }
        px
    }

    fn crop(px: &[u8], w: u32, x: u32, y: u32, tw: u32, th: u32) -> Vec<u8> {
        (y..y + th)
            .flat_map(|r| {
                let i = ((r * w + x) * 4) as usize;
                px[i..i + (tw * 4) as usize].iter().copied()
            })
            .collect()
    }

    /// The original brute-force formula in f64, for every position.
    fn naive(s: &Gray, t: &Gray) -> Vec<Hit> {
        let n = (t.w * t.h) as f64;
        let tm = t.px.iter().map(|&v| v as f64).sum::<f64>() / n;
        let tn = t.px.iter().map(|&v| (v as f64 - tm).powi(2)).sum::<f64>();
        let mut out = Vec::new();
        for y in 0..=s.h - t.h {
            for x in 0..=s.w - t.w {
                let at = |i: usize| s.px[(y + i / t.w) * s.w + x + i % t.w] as f64;
                let m = (0..t.px.len()).map(at).sum::<f64>() / n;
                let (mut dot, mut sn) = (0.0, 0.0);
                for (i, &tv) in t.px.iter().enumerate() {
                    dot += (at(i) - m) * (tv as f64 - tm);
                    sn += (at(i) - m).powi(2);
                }
                let score = if sn < FLAT {
                    0.0
                } else {
                    dot / (sn * tn).sqrt()
                };
                out.push(Hit {
                    score,
                    x: x as u32,
                    y: y as u32,
                });
            }
        }
        out
    }

    #[test]
    fn agrees_with_naive_on_random_scenes() {
        let mut rng = Rng(7);
        for case in 0..48 {
            let (w, h) = (70 + rng.next(50), 60 + rng.next(40));
            let px = scene(&mut rng, w, h, [0, 6, 40][case % 3]);
            let (tw, th) = (3 + rng.next(38), 3 + rng.next(38));
            let (tx, ty) = (rng.next(w - tw), rng.next(h - th));
            let mut tpx = crop(&px, w, tx, ty, tw, th);
            for v in tpx.iter_mut() {
                *v = v.saturating_add(rng.next(1 + 25 * (case as u32 % 4)) as u8);
            }
            let s = Gray::from_rgba(&px, w as usize, h as usize).unwrap();
            let t = Gray::from_rgba(&tpx, tw as usize, th as usize).unwrap();
            if t.is_flat() {
                continue;
            }
            let truth = naive(&s, &t);
            let best = truth.iter().map(|h| h.score).fold(-1.0, f64::max);
            for k in [1, 2, 4, 8] {
                if k > t.w.min(t.h) {
                    continue;
                }
                for threshold in [0.3, 0.9] {
                    let got = search_with(&s, &t, threshold, true, k);
                    if best < threshold - 0.01 {
                        assert!(got.is_empty(), "case {case} k {k}");
                    } else if best > threshold + 0.01 {
                        assert!((got[0].score - best).abs() < 1e-3, "case {case} k {k}");
                        let at = truth
                            .iter()
                            .find(|h| (h.x, h.y) == (got[0].x, got[0].y))
                            .unwrap();
                        assert!((at.score - got[0].score).abs() < 1e-3);
                    }
                    let all = search_with(&s, &t, threshold, false, k);
                    let above =
                        |eps: f64| truth.iter().filter(|h| h.score >= threshold + eps).count();
                    assert!(
                        (above(2e-3)..=above(-2e-3)).contains(&all.len()),
                        "case {case} k {k} threshold {threshold}: {} of {}",
                        all.len(),
                        above(0.0)
                    );
                }
            }
        }
    }

    #[test]
    fn scalar_and_sse_kernels_match_the_default() {
        let mut rng = Rng(3);
        let s: Vec<f32> = (0..200 * 30).map(|_| rng.next(1000) as f32).collect();
        let t: Vec<f32> = (0..21 * 9).map(|_| rng.next(100) as f32 - 50.0).collect();
        let mut fast = vec![0f32; 171];
        corr(&s, 5, 200, &t, 21, &mut fast);
        #[cfg(target_arch = "x86_64")]
        {
            let mut sse = vec![0f32; 171];
            unsafe { sse::corr(s[5..].as_ptr(), 200, &t, 21, &mut sse) };
            for (a, b) in fast.iter().zip(&sse) {
                assert!((a - b).abs() < 4.0);
            }
        }
        for (i, a) in fast.iter().enumerate() {
            let exact = unsafe { scalar::dot(s[5 + i..].as_ptr(), 200, &t, 21) };
            assert!((*a as f64 - exact).abs() < 4.0);
            assert!((dot(&s, 5 + i, 200, &t, 21) - exact).abs() < 4.0);
        }
    }
}
