//! Template search for templates of more than a few dozen pixels a side.
//!
//! The scene is shrunk once to the sums of k x k pixels. A window at any position covers a
//! block of whole cells, and how the cells lie on the template depends only on the
//! position modulo k, so k * k shrunken templates correlated with the one shrunken scene
//! say something about every position. Inside the cells' block the correlation is known;
//! by Cauchy-Schwarz the rest of the window can add at most what the shrunken template
//! leaves out of the full one. Positions whose bound reaches the bar are scored exactly.
use std::iter::Enumerate;
use std::slice::ChunksMut;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock, PoisonError};

use super::fft::{Plan, Scratch, Spectrum, Tile};
use super::ncc::{Bar, FFT_SLACK, FLAT, Gray, Hit, MARGIN, SCORE_EPS, SLACK, Scene, Stats, grow};
use super::pool;
use super::simd::{Portable, Simd, has_avx2};

/// Pixels between two looks at the bound when a position is scored.
const LOOK: usize = 256;
/// Rows of cells shrunk per task.
const STRIP: usize = 8;
/// Positions scored per task.
const BATCH: usize = 16;

/// The template and how it is compared.
struct Model {
    w: usize,
    h: usize,
    /// Zero-mean pixels.
    dev: Vec<f32>,
    norm: f64,
    /// Rows by falling energy, each with its sum and its sum of squares.
    rows: Vec<(usize, f64, f64)>,
    k: usize,
    /// Cells of the block that every window covers.
    across: usize,
    down: usize,
    /// For each way the cells can lie: zero-mean averages, `stride` to a row, every second
    /// one negated.
    cells: Vec<f32>,
    stride: usize,
    /// For each way, the share of the norm the cells leave out.
    rest: Vec<f64>,
    /// Norm of the largest pair of shrunken templates.
    pair_norm: f64,
}

struct Shape {
    nx: usize,
    ny: usize,
    /// Cells per tile that windows can start at.
    w: usize,
    h: usize,
}

/// A position that may qualify.
struct Candidate {
    bound: f32,
    x: u32,
    y: u32,
}

/// Buffers of one thread, kept between searches like those of the plain search.
#[derive(Default)]
struct Local {
    line: Vec<f32>,
    /// Transform of the tile, and the product with a template.
    tile: Scratch,
    product: Scratch,
    out: [Vec<f32>; 2],
    /// Per cell, 1 / the norm of the block starting there, or zero if it is flat.
    inv: Vec<f32>,
    stats: Stats,
    sums: [Vec<f64>; 2],
}

/// Buffers not in use.
struct Spare {
    locals: Vec<Local>,
    cells: Vec<f32>,
}

static SPARE: Mutex<Spare> = Mutex::new(Spare {
    locals: Vec::new(),
    cells: Vec::new(),
});

/// Give the buffers back to the system.
pub fn release() {
    let mut spare = lock(&SPARE);
    spare.locals = Vec::new();
    spare.cells = Vec::new();
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Model {
    /// None if no cell size tells matches from other windows at this bar.
    #[inline(always)]
    unsafe fn new<S: Simd>(t: &Gray, bar: f64, only: Option<usize>) -> Option<Model> {
        let (w, h) = (t.w, t.h);
        let whole = w / 8 * 8;
        let mut sum = 0f64;
        for row in t.px.chunks_exact(w) {
            // Whole numbers: one row of them stays exact in f32 lanes up to 1000 pixels.
            sum += row.iter().map(|&v| v as f64).sum::<f64>();
        }
        let mean = sum / (w * h) as f64;
        let mut dev = vec![0f32; w * h];
        let mut rows = Vec::with_capacity(h);
        for (y, (to, from)) in dev
            .chunks_exact_mut(w)
            .zip(t.px.chunks_exact(w))
            .enumerate()
        {
            let (mut sum, mut sq) = (0f64, 0f64);
            // SAFETY: both rows hold `w` elements.
            unsafe {
                let (mut vsum, mut vsq) = (S::dsplat(0.0), S::dsplat(0.0));
                for x in (0..whole).step_by(8) {
                    let v = S::widen(S::load(from.as_ptr().add(x)));
                    let v = S::narrow(S::dsub(v, S::dsplat(mean)));
                    S::store(to.as_mut_ptr().add(x), v);
                    let v = S::widen(v);
                    vsum = S::dadd(vsum, v);
                    vsq = S::dadd(vsq, S::dmul(v, v));
                }
                for (v, total) in [(vsum, &mut sum), (vsq, &mut sq)] {
                    let mut lanes = [0f64; 8];
                    S::dstore(lanes.as_mut_ptr(), v);
                    *total = lanes.iter().sum();
                }
            }
            for x in whole..w {
                to[x] = (from[x] as f64 - mean) as f32;
                sum += to[x] as f64;
                sq += (to[x] as f64).powi(2);
            }
            rows.push((y, sum, sq));
        }
        let norm = rows.iter().map(|r| r.2).sum::<f64>().sqrt();
        rows.sort_by(|a, b| b.2.total_cmp(&a.2));
        let mut model = Model {
            w,
            h,
            dev,
            norm,
            rows,
            k: 0,
            across: 0,
            down: 0,
            cells: Vec::new(),
            stride: 0,
            rest: Vec::new(),
            pair_norm: 0.0,
        };
        for k in [8, 4, 2] {
            // SAFETY: the features are the caller's duty.
            if only.is_none_or(|only| only == k)
                && w.min(h) >= 4 * k
                && unsafe { model.shrink::<S>(t, k) }
                && model.sharp(bar)
            {
                return Some(model);
            }
        }
        None
    }

    /// Whether the bound tells matches from unrelated windows with a correlation of 0.3.
    fn sharp(&self, bar: f64) -> bool {
        let bar = bar.max(0.0);
        self.rest
            .iter()
            .all(|rest| 0.09 + 0.91 * rest * rest < bar * bar && *rest < bar - 4.0 * SLACK as f64)
    }

    /// Make the shrunken templates; false if one of them is flat.
    #[inline(always)]
    unsafe fn shrink<S: Simd>(&mut self, t: &Gray, k: usize) -> bool {
        let (w, h) = (self.w, self.h);
        let (across, down) = ((w + 1 - k) / k, (h + 1 - k) / k);
        let stride = across.next_multiple_of(8);
        let size = stride * down;
        self.cells.clear();
        self.cells.resize(size * k * k, 0.0);
        // Sums of k rows, sliding down; whole numbers, so nothing drifts.
        let wide = w.next_multiple_of(8);
        let mut column = vec![0f32; wide + 8];
        let mut line = vec![0f32; wide + 8];
        for y in 0..k * (down + 1) - 1 {
            for (to, v) in column.iter_mut().zip(&t.px[y * w..(y + 1) * w]) {
                *to += v;
            }
            if y + 1 < k {
                continue;
            }
            let top = y + 1 - k;
            line.copy_from_slice(&column);
            let mut step = 1;
            while step < k {
                // SAFETY: `line` has a vector to spare; sums past the row are never used.
                unsafe {
                    for x in (0..wide).step_by(8) {
                        let p = line.as_mut_ptr().add(x);
                        S::store(p, S::add(S::load(p), S::load(p.add(step))));
                    }
                }
                step *= 2;
            }
            for shift in 0..k {
                let at = (top % k * k + shift) * size + top / k * stride;
                let from = line[shift..].iter().step_by(k);
                for (to, v) in self.cells[at..at + across].iter_mut().zip(from) {
                    *to = v / (k * k) as f32;
                }
            }
            for (to, v) in column.iter_mut().zip(&t.px[top * w..(top + 1) * w]) {
                *to -= v;
            }
        }
        let count = (across * down) as f64;
        self.rest.clear();
        let mut norms = Vec::with_capacity(k * k);
        for (way, cells) in self.cells.chunks_exact_mut(size).enumerate() {
            let sum: f64 = cells.iter().map(|&v| v as f64).sum();
            let mean = sum / count;
            let sign = if way % 2 == 0 { 1.0 } else { -1.0 };
            let mut energy = 0f64;
            for row in cells.chunks_exact_mut(stride) {
                for v in &mut row[..across] {
                    let d = *v as f64 - mean;
                    energy += d * d;
                    *v = (sign * d) as f32;
                }
            }
            let kept = energy * (k * k) as f64 / (self.norm * self.norm);
            self.rest.push((1.0 - kept).max(0.0).sqrt());
            norms.push(energy);
        }
        self.pair_norm = norms
            .as_chunks::<2>()
            .0
            .iter()
            .map(|p| (p[0] + p[1]).sqrt())
            .fold(0.0, f64::max);
        (self.k, self.across, self.down, self.stride) = (k, across, down, stride);
        norms.iter().all(|&e| e > 0.0)
    }

    /// The transform size with the least work; costs are core cycles.
    fn shape(&self, starts: (usize, usize)) -> Option<Shape> {
        let threads = pool::threads() as f64;
        let pairs = (self.k * self.k / 2) as f64;
        let mut best: Option<(f64, Shape)> = None;
        for nx in (6..10).map(|b| 1usize << b) {
            for ny in (6..10).map(|b| 1usize << b) {
                if nx * ny > 65_536 || nx < self.across + 15 || ny < self.down + 7 {
                    continue;
                }
                let shape = Shape {
                    nx,
                    ny,
                    w: (nx - self.across + 1) / 8 * 8,
                    h: ny - self.down + 1,
                };
                let points = (nx * ny) as f64;
                let round = 0.35 * points * points.log2();
                let tiles = starts.0.div_ceil(shape.w) * starts.1.div_ceil(shape.h);
                let task = round + pairs * (round + 3.0 * points);
                let time = task * (tiles as f64 / threads + 1.0) + pairs * round / threads;
                if best.as_ref().is_none_or(|b| time < b.0) {
                    best = Some((time, shape));
                }
            }
        }
        best.map(|b| b.1)
    }
}

/// What the threads are doing.
#[derive(Clone, Copy)]
enum Stage {
    /// Shrink the scene and transform the templates.
    Prepare,
    /// Bound all positions.
    Bound,
    /// Score what is left.
    Score,
}

struct Search<'a> {
    scene: Scene<'a>,
    m: &'a Model,
    shape: &'a Shape,
    plan: Plan,
    /// The shrunken scene: cells per row in memory, and those that exist.
    stride: usize,
    size: (usize, usize),
    /// Cells a window can start at.
    starts: (usize, usize),
    spectra: Vec<OnceLock<Spectrum>>,
    bar: Bar,
    best_only: bool,
    next: AtomicUsize,
    /// Candidates that may still be listed before another method is the better choice.
    left: AtomicUsize,
    candidates: Mutex<Vec<Candidate>>,
    hits: Mutex<Vec<Hit>>,
}

impl Search<'_> {
    /// Take tasks until none is left.
    ///
    /// # Safety
    /// Needs the CPU features of `S`.
    #[inline(always)]
    unsafe fn work<S: Simd>(
        &self,
        stage: Stage,
        cells: &[f32],
        strips: &Mutex<Enumerate<ChunksMut<f32>>>,
        list: &[Candidate],
    ) {
        let spare = lock(&SPARE).locals.pop();
        let mut l = spare.unwrap_or_default();
        let mut hits = Vec::new();
        let mut found = Vec::new();
        loop {
            let task = self.next.fetch_add(1, Ordering::Relaxed);
            // SAFETY: the features are the caller's duty.
            let more = unsafe {
                match stage {
                    Stage::Prepare => {
                        if let Some(slot) = self.spectra.get(task) {
                            self.transform::<S>(task, slot);
                            true
                        } else {
                            let strip = lock(strips).next();
                            let more = strip.is_some();
                            if let Some((at, strip)) = strip {
                                self.shrink::<S>(&mut l, at * STRIP, strip);
                            }
                            more
                        }
                    }
                    Stage::Bound => self.bound::<S>(&mut l, cells, task, &mut found, &mut hits),
                    Stage::Score => {
                        let batch = list.chunks(BATCH).nth(task);
                        for c in batch.unwrap_or_default() {
                            if c.bound >= self.bar.get() as f32 - SLACK {
                                self.score::<S>(c, &mut hits);
                            }
                        }
                        batch.is_some()
                    }
                }
            };
            if !more {
                break;
            }
        }
        lock(&self.hits).append(&mut hits);
        lock(&self.candidates).append(&mut found);
        lock(&SPARE).locals.push(l);
    }

    /// Spectrum of a pair of shrunken templates.
    #[inline(always)]
    unsafe fn transform<S: Simd>(&self, pair: usize, slot: &OnceLock<Spectrum>) {
        let m = self.m;
        let size = m.stride * m.down;
        let tile = |way: usize| Tile {
            px: &m.cells[way * size..(way + 1) * size],
            stride: m.stride,
            cols: m.stride,
            rows: m.down,
        };
        let (a, b) = (tile(2 * pair), tile(2 * pair + 1));
        // SAFETY: the features are the caller's duty.
        let made = unsafe { self.plan.spectrum::<S>(a, Some(b)) };
        // Each pair is one task, so the slot is always free.
        slot.get_or_init(|| made);
    }

    /// Sum up the pixels of some rows of cells, from row `first` on.
    #[inline(always)]
    unsafe fn shrink<S: Simd>(&self, l: &mut Local, first: usize, strip: &mut [f32]) {
        let (k, w) = (self.m.k, self.scene.w);
        let across = self.size.0;
        let cols = across * k;
        let (whole, wide) = (cols / 8 * 8, cols.next_multiple_of(8));
        grow(&mut l.line, wide);
        for (y, cells) in strip.chunks_exact_mut(self.stride).enumerate() {
            l.line[..wide].fill(0.0);
            for row in (first + y) * k..(first + y + 1) * k {
                let src = &self.scene.rgba[row * w * 4..][..cols * 4];
                let line = l.line.as_mut_ptr();
                // SAFETY: eight pixels are left in `src` and eight floats in `line`.
                unsafe {
                    for x in (0..whole).step_by(8) {
                        let p = line.add(x);
                        S::store(p, S::add(S::load(p), S::luma(src.as_ptr().add(4 * x))));
                    }
                    if whole < cols {
                        let mut last = [0u8; 32];
                        last[..(cols - whole) * 4].copy_from_slice(&src[whole * 4..]);
                        let p = line.add(whole);
                        S::store(p, S::add(S::load(p), S::luma(last.as_ptr())));
                    }
                }
            }
            let (cells, pad) = cells.split_at_mut(across);
            pad.fill(0.0);
            for (cell, px) in cells.iter_mut().zip(l.line.chunks_exact(k)) {
                *cell = px.iter().sum();
            }
        }
    }

    /// List the positions of a tile whose bound reaches the bar; false past the last tile.
    #[inline(always)]
    unsafe fn bound<S: Simd>(
        &self,
        l: &mut Local,
        cells: &[f32],
        task: usize,
        found: &mut Vec<Candidate>,
        hits: &mut Vec<Hit>,
    ) -> bool {
        let (m, g) = (self.m, self.shape);
        let tiles = self.starts.0.div_ceil(g.w);
        let (x0, y0) = (task % tiles * g.w, task / tiles * g.h);
        if y0 >= self.starts.1 || self.left.load(Ordering::Relaxed) == 0 {
            return false;
        }
        let (w, h) = (g.w.min(self.starts.0 - x0), g.h.min(self.starts.1 - y0));
        let wide = w.next_multiple_of(8);
        let tile = Tile {
            px: &cells[y0 * self.stride + x0..],
            stride: self.stride,
            cols: g.nx.min(self.stride - x0),
            rows: h + m.down - 1,
        };
        let room = g.w * g.h.next_multiple_of(8);
        for out in &mut l.out {
            grow(out, room);
        }
        grow(&mut l.inv, room);
        // SAFETY: the features are the caller's duty.
        let error = unsafe {
            let (mean, norm) = self.blocks::<S>(l, tile, (w, h), wide);
            self.plan.fit(&mut l.tile);
            self.plan.fit(&mut l.product);
            self.plan.load::<S>(&mut l.tile, tile, None, mean);
            (FFT_SLACK * norm * m.pair_norm) as f32
        };
        let cols = self.scene.w - m.w;
        let rows = self.scene.h - m.h;
        for (pair, spectrum) in self.spectra.iter().enumerate() {
            let Some(spectrum) = spectrum.get() else {
                continue;
            };
            let [a, b] = &mut l.out;
            // SAFETY: as above.
            unsafe {
                let (tile, product) = (&l.tile, &mut l.product);
                self.plan
                    .multiply::<S>(Some(tile), product, spectrum, (w, h, g.w), a, b);
            }
            for (way, out) in [2 * pair, 2 * pair + 1].into_iter().zip(&l.out) {
                let (left, up) = (way % m.k, way / m.k);
                let rest = m.rest[way];
                let bar = self.bar.get() - SLACK as f64;
                // `sharp` keeps the difference positive, so flat blocks never pass.
                let need = (m.norm * (bar * bar - rest * rest).sqrt()) as f32;
                let mut best = None;
                let before = found.len();
                for y in 0..h {
                    for x in (0..wide).step_by(8) {
                        let at = y * g.w + x;
                        let (out, inv) = (&out[at..at + 8], &l.inv[at..at + 8]);
                        let mut lanes = [0f32; 8];
                        // SAFETY: all three hold eight elements.
                        let mut mask = unsafe {
                            let v = S::add(S::load(out.as_ptr()), S::splat(error));
                            let v = S::mul(v, S::load(inv.as_ptr()));
                            let mask = S::ge(v, S::splat(need));
                            if mask != 0 {
                                S::store(lanes.as_mut_ptr(), v);
                            }
                            mask
                        };
                        while mask != 0 {
                            let i = mask.trailing_zeros() as usize;
                            mask &= mask - 1;
                            let (px, py) = ((x0 + x + i) * m.k, (y0 + y) * m.k);
                            if px < left || py < up || px - left > cols || py - up > rows {
                                continue;
                            }
                            let share = lanes[i] as f64 / m.norm;
                            let bound = (share * share + rest * rest).sqrt() as f32;
                            if best.is_none_or(|(b, _)| bound > b) {
                                best = Some((bound, found.len()));
                            }
                            found.push(Candidate {
                                bound,
                                x: (px - left) as u32,
                                y: (py - up) as u32,
                            });
                        }
                    }
                }
                let new = found.len() - before;
                let left = self
                    .left
                    .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
                        Some(n.saturating_sub(new))
                    });
                if left.is_ok_and(|n| n <= new) {
                    self.left.store(0, Ordering::Relaxed);
                    return false;
                }
                // A match raises the bar for all that follows.
                if let (true, Some((bound, i))) = (self.best_only, best)
                    && bound >= self.bar.get() as f32 - SLACK
                {
                    // SAFETY: as above.
                    unsafe { self.score::<S>(&found[i], hits) };
                }
            }
        }
        true
    }

    /// Fill `inv` for the blocks starting in the tile; returns mean and norm of its cells.
    #[inline(always)]
    unsafe fn blocks<S: Simd>(
        &self,
        l: &mut Local,
        tile: Tile,
        (w, h): (usize, usize),
        wide: usize,
    ) -> (f32, f64) {
        let m = self.m;
        let n = (wide + m.stride + 8).min(tile.cols);
        let row = |y: usize| &tile.px[y * tile.stride..][..n];
        for sums in [&mut l.stats.sum, &mut l.stats.sq] {
            grow(sums, wide + m.stride + 8 + MARGIN);
        }
        for sums in &mut l.sums {
            grow(sums, wide + MARGIN);
        }
        l.stats.clear();
        let (mut total, mut squares) = (0f64, 0f64);
        // SAFETY: rows hold n elements, a multiple of eight; `sums` and `inv` hold `wide`.
        unsafe {
            for y in 0..tile.rows {
                let old = y.checked_sub(m.down).map(row);
                l.stats.slide::<S>(row(y), old);
                let (mut sum, mut sq) = (S::dsplat(0.0), S::dsplat(0.0));
                for v in tile.px[y * tile.stride..][..tile.cols]
                    .as_chunks::<8>()
                    .0
                    .iter()
                {
                    let v = S::widen(S::load(v.as_ptr()));
                    sum = S::dadd(sum, v);
                    sq = S::dadd(sq, S::dmul(v, v));
                }
                let mut lanes = [0f64; 8];
                S::dstore(lanes.as_mut_ptr(), sum);
                total += lanes.iter().sum::<f64>();
                S::dstore(lanes.as_mut_ptr(), sq);
                squares += lanes.iter().sum::<f64>();
                if y + 1 < m.down {
                    continue;
                }
                l.stats.windows::<S>(1, m.across, wide, &mut l.sums);
                let inv = &mut l.inv[(y + 1 - m.down) * self.shape.w..][..wide];
                let share = S::dsplat(1.0 / (m.across * m.down) as f64);
                // Sums of cells to averages times the root of their size.
                let scale = S::splat(m.k as f32);
                for x in (0..wide).step_by(8) {
                    let sum = S::dload(l.sums[0].as_ptr().add(x));
                    let sq = S::dload(l.sums[1].as_ptr().add(x));
                    let energy = S::narrow(S::dsub(sq, S::dmul(S::dmul(sum, sum), share)));
                    let v = S::mul(S::inv_sqrt(energy, S::splat(FLAT as f32)), scale);
                    S::store(inv.as_mut_ptr().add(x), v);
                }
                inv[w..].fill(0.0);
            }
        }
        debug_assert!(tile.rows + 1 - m.down == h);
        let count = (tile.rows * tile.cols) as f64;
        let mean = total / count;
        (mean as f32, (squares - total * mean).max(0.0).sqrt())
    }

    /// Record the exact score of a position if it reaches the bar. The rows that say most
    /// come first, and most positions are given up after a few.
    #[inline(always)]
    unsafe fn score<S: Simd>(&self, c: &Candidate, hits: &mut Vec<Hit>) {
        let m = self.m;
        let (x, y) = (c.x as usize, c.y as usize);
        let whole = m.w / 8 * 8;
        let norm = m.norm * m.norm;
        // Of the rows so far: pixels, and sums of scene, squares, products and template.
        let (mut n, mut sum, mut sq, mut dot) = (0usize, 0f64, 0f64, 0f64);
        let (mut tsum, mut tsq) = (0f64, 0f64);
        let mut look = LOOK;
        for &(r, row_sum, row_sq) in &m.rows {
            let px = &self.scene.rgba[((y + r) * self.scene.w + x) * 4..][..m.w * 4];
            let dev = &m.dev[r * m.w..(r + 1) * m.w];
            // SAFETY: both rows hold `w` pixels.
            unsafe {
                let (mut d, mut s) = (S::splat(0.0), S::splat(0.0));
                let mut q = S::dsplat(0.0);
                for i in (0..whole).step_by(8) {
                    let v = S::luma(px.as_ptr().add(4 * i));
                    d = S::mul_add(v, S::load(dev.as_ptr().add(i)), d);
                    s = S::add(s, v);
                    let v = S::widen(v);
                    q = S::dadd(q, S::dmul(v, v));
                }
                let mut lanes = [0f64; 8];
                for (v, total) in [
                    (S::widen(d), &mut dot),
                    (S::widen(s), &mut sum),
                    (q, &mut sq),
                ] {
                    S::dstore(lanes.as_mut_ptr(), v);
                    *total += lanes.iter().sum::<f64>();
                }
            }
            for (p, &t) in px[whole * 4..].as_chunks::<4>().0.iter().zip(&dev[whole..]) {
                let v = 299 * p[0] as i32 + 587 * p[1] as i32 + 114 * p[2] as i32 - 127_500;
                let v = v as f64;
                dot += v * t as f64;
                sum += v;
                sq += v * v;
            }
            n += m.w;
            tsum += row_sum;
            tsq += row_sq;
            if n >= look && n < m.dev.len() {
                look = n + LOOK;
                let energy = sq - sum * (sum / n as f64);
                let kept = tsq - tsum * (tsum / n as f64);
                let rest = (1.0 - kept / norm).max(0.0);
                let c = (dot - sum * (tsum / n as f64)).max(0.0);
                let known = if energy >= FLAT {
                    c * c / (energy * norm)
                } else {
                    kept / norm
                };
                if (known + rest).sqrt() < self.bar.get() - SLACK as f64 {
                    return;
                }
            }
        }
        let energy = sq - sum * (sum / n as f64);
        if energy < FLAT {
            return;
        }
        let score = dot / (energy.sqrt() * m.norm);
        if score < self.bar.get() - SCORE_EPS {
            return;
        }
        if self.best_only {
            self.bar.raise(score);
        }
        hits.push(Hit {
            score,
            x: c.x,
            y: c.y,
        });
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
unsafe fn model_avx(t: &Gray, bar: f64, k: Option<usize>) -> Option<Model> {
    // SAFETY: the caller checked for AVX2 and FMA.
    unsafe { Model::new::<super::simd::Avx>(t, bar, k) }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
unsafe fn work_avx(
    s: &Search,
    stage: Stage,
    cells: &[f32],
    strips: &Mutex<Enumerate<ChunksMut<f32>>>,
    list: &[Candidate],
) {
    // SAFETY: the caller checked for AVX2 and FMA.
    unsafe { s.work::<super::simd::Avx>(stage, cells, strips, list) }
}

/// All positions scoring at least `threshold`; with `best_only` only the best of them must
/// be among the results. None if this method does not suit the template or finds too many
/// candidates. `k` sets the cell size, which otherwise is the largest that works.
pub fn search(
    scene: Scene,
    template: &Gray,
    threshold: f64,
    best_only: bool,
    k: Option<usize>,
    portable: bool,
) -> Option<Vec<Hit>> {
    let avx = has_avx2() && !portable;
    let model = 'model: {
        #[cfg(target_arch = "x86_64")]
        if avx {
            // SAFETY: AVX2 and FMA were just detected.
            break 'model unsafe { model_avx(template, threshold, k) };
        }
        // SAFETY: the portable type needs no CPU features.
        unsafe { Model::new::<Portable>(template, threshold, k) }
    }?;
    let size = (scene.w / model.k, scene.h / model.k);
    let starts = (size.0 + 1 - model.across, size.1 + 1 - model.down);
    let shape = model.shape(starts)?;
    let positions = (scene.w - model.w + 1) * (scene.h - model.h + 1);
    let stride = size.0.next_multiple_of(8) + 8;
    let search = Search {
        scene,
        m: &model,
        shape: &shape,
        plan: Plan::new(shape.nx, shape.ny),
        stride,
        size,
        starts,
        spectra: (0..model.k * model.k / 2)
            .map(|_| OnceLock::new())
            .collect(),
        bar: Bar::new(threshold),
        best_only,
        next: AtomicUsize::new(0),
        left: AtomicUsize::new(positions / 128 + 1024),
        candidates: Mutex::new(Vec::new()),
        hits: Mutex::new(Vec::new()),
    };
    let run = |stage: Stage, cells: &[f32], strips: &mut [f32], list: &[Candidate]| {
        let strips = Mutex::new(strips.chunks_mut(STRIP * stride).enumerate());
        search.next.store(0, Ordering::Relaxed);
        let work = || {
            #[cfg(target_arch = "x86_64")]
            if avx {
                // SAFETY: AVX2 and FMA were just detected.
                return unsafe { work_avx(&search, stage, cells, &strips, list) };
            }
            // SAFETY: the portable type needs no CPU features.
            unsafe { search.work::<Portable>(stage, cells, &strips, list) }
        };
        let limit = match stage {
            Stage::Score => list.len().div_ceil(BATCH),
            _ => pool::threads(),
        };
        if let Err(e) = pool::run(limit, true, &work) {
            unreachable!("the calling thread takes part, so the search always runs: {e}");
        }
    };
    let mut cells = std::mem::take(&mut lock(&SPARE).cells);
    grow(&mut cells, stride * size.1);
    run(Stage::Prepare, &[], &mut cells[..stride * size.1], &[]);
    run(Stage::Bound, &cells, &mut [], &[]);
    lock(&SPARE).cells = cells;
    if search.left.load(Ordering::Relaxed) == 0 {
        return None;
    }
    let mut list = std::mem::take(&mut *lock(&search.candidates));
    if best_only {
        list.retain(|c| c.bound >= search.bar.get() as f32 - SLACK);
        list.sort_unstable_by(|a, b| b.bound.total_cmp(&a.bound));
    }
    if !list.is_empty() {
        run(Stage::Score, &[], &mut [], &list);
    }
    let hits = std::mem::take(&mut *lock(&search.hits));
    Some(hits)
}
