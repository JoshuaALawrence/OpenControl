//! Exact normalized cross-correlation template search.
//!
//! The scene is searched in small rectangles that fit a core's cache, spread over the
//! worker pool. In each of them every position gets an upper bound on its score from a few
//! box averages: by Cauchy-Schwarz, whatever those boxes leave out can add at most the
//! product of the two residual norms, so a position whose bound is below the bar is
//! skipped without ever missing a match. The rest get the full score, pixel row by pixel
//! row under the same kind of bound, or by FFT where too many positions are left.
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock, PoisonError};

use super::fft::{Plan, Scratch, Spectrum, Tile};
use super::pool;
use super::simd::{Portable, Simd, has_avx2};

/// Covers f32 rounding in the bounds, which are strict themselves.
pub const SLACK: f32 = 1e-3;
/// Same for the share of a window's energy that the boxes leave out.
const SHARE_SLACK: f32 = 2e-6;
/// Rounding of the FFT relative to the norms of tile and template; 20 times the error seen.
pub const FFT_SLACK: f64 = 4e-6;
/// Lets a pixel-identical match pass a threshold of exactly 1.0.
pub const SCORE_EPS: f64 = 5e-5;
/// Below this summed squared deviation (gray * 1000 units) a window is a flat colour.
pub const FLAT: f64 = 1e3;
/// Positions handled together: four vectors keep both multipliers of a core busy.
const CHUNK: usize = 32;
/// Boxes compared per position, and how many of them between two looks at the bound.
const MAX_PICKS: usize = 48;
const PICK_STEP: usize = 16;
/// Elements past the end of buffers that are read in unaligned vectors.
pub const MARGIN: usize = 48;

#[derive(Clone, Copy, Debug)]
pub struct Hit {
    pub score: f64,
    pub x: u32,
    pub y: u32,
}

/// RGBA pixels to search in.
#[derive(Clone, Copy)]
pub struct Scene<'a> {
    pub rgba: &'a [u8],
    pub w: usize,
    pub h: usize,
}

impl<'a> Scene<'a> {
    pub fn new(rgba: &'a [u8], w: usize, h: usize) -> Option<Scene<'a>> {
        (w > 0 && h > 0 && rgba.len() / 4 / w >= h).then_some(Scene { rgba, w, h })
    }
}

/// Luma * 1000 - 127500: whole numbers, so f32 holds them exactly.
pub struct Gray {
    pub w: usize,
    pub h: usize,
    pub px: Vec<f32>,
}

impl Gray {
    pub fn from_rgba(rgba: &[u8], w: usize, h: usize) -> Option<Gray> {
        let scene = Scene::new(rgba, w, h)?;
        let px = scene.rgba[..w * h * 4]
            .as_chunks::<4>()
            .0
            .iter()
            .map(|p| {
                let v = 299 * p[0] as i32 + 587 * p[1] as i32 + 114 * p[2] as i32;
                (v - 127_500) as f32
            })
            .collect();
        Some(Gray { w, h, px })
    }

    pub fn is_flat(&self) -> bool {
        self.px.iter().all(|&v| v == self.px[0])
    }
}

/// One box of the template: its place and its zero-mean average.
struct Pick {
    x: usize,
    y: usize,
    weight: f32,
}

struct Template {
    w: usize,
    h: usize,
    /// Zero-mean pixels.
    dev: Vec<f32>,
    norm: f64,
    /// Side of the boxes, which are the ones that say most about the template.
    k: usize,
    picks: Vec<Pick>,
    /// Share of the norm that is left after every `PICK_STEP` boxes.
    picks_rest: Vec<f32>,
    /// Rows by falling energy, with the share of the norm left after each.
    rows: Vec<(usize, f32)>,
}

impl Template {
    fn new(t: &Gray, k: Option<usize>) -> Template {
        let n = (t.w * t.h) as f64;
        let mean = t.px.iter().map(|&v| v as f64).sum::<f64>() / n;
        let dev: Vec<f32> = t.px.iter().map(|&v| (v as f64 - mean) as f32).collect();
        let energy: f64 = dev.iter().map(|&v| (v as f64).powi(2)).sum();
        let left = |used: f64| ((energy - used).max(0.0) / energy).sqrt() as f32;

        let sizes = match k {
            Some(k) => vec![k],
            None => [32, 16, 8, 4, 2, 1]
                .into_iter()
                .filter(|&k| k <= t.w.min(t.h))
                .collect(),
        };
        let mut best: Option<(f64, usize, Vec<Pick>)> = None;
        for k in sizes {
            let picks = Template::boxes(&dev, t.w, t.h, k);
            let power = picks.iter().map(|p| p.energy(k)).sum();
            if best.as_ref().is_none_or(|b| power > b.0) {
                best = Some((power, k, picks));
            }
        }
        let (_, k, picks) = best.unwrap_or_default();
        let mut used = 0.0;
        let picks_rest = picks
            .chunks(PICK_STEP)
            .map(|step| {
                used += step.iter().map(|p| p.energy(k)).sum::<f64>();
                left(used)
            })
            .collect();

        let mut rows: Vec<(usize, f64)> = dev
            .chunks_exact(t.w)
            .map(|row| row.iter().map(|&v| (v as f64).powi(2)).sum())
            .enumerate()
            .collect();
        rows.sort_by(|a, b| b.1.total_cmp(&a.1));
        let mut used = 0.0;
        let rows = rows
            .into_iter()
            .map(|(y, e)| {
                used += e;
                (y, left(used))
            })
            .collect();
        Template {
            w: t.w,
            h: t.h,
            dev,
            norm: energy.sqrt(),
            k,
            picks,
            picks_rest,
            rows,
        }
    }

    /// The strongest boxes of a k x k grid.
    fn boxes(dev: &[f32], w: usize, h: usize, k: usize) -> Vec<Pick> {
        let mut out = Vec::with_capacity((w / k) * (h / k));
        for y in (0..=h - k).step_by(k) {
            for x in (0..=w - k).step_by(k) {
                let sum: f64 = (y..y + k)
                    .flat_map(|r| &dev[r * w + x..r * w + x + k])
                    .map(|&v| v as f64)
                    .sum();
                let weight = (sum / (k * k) as f64) as f32;
                out.push(Pick { x, y, weight });
            }
        }
        let stronger = |a: &Pick, b: &Pick| b.weight.abs().total_cmp(&a.weight.abs());
        if out.len() > MAX_PICKS {
            out.select_nth_unstable_by(MAX_PICKS, stronger);
            out.truncate(MAX_PICKS);
        }
        out.sort_by(stronger);
        out
    }
}

impl Pick {
    fn energy(&self, k: usize) -> f64 {
        (self.weight as f64).powi(2) * (k * k) as f64
    }
}

/// The score a position must beat. In best-match mode it rises as matches are found.
pub struct Bar(AtomicU32);

impl Bar {
    pub fn new(threshold: f64) -> Bar {
        Bar(AtomicU32::new((threshold as f32).to_bits()))
    }

    pub fn get(&self) -> f64 {
        f32::from_bits(self.0.load(Ordering::Relaxed)) as f64
    }

    pub fn raise(&self, score: f64) {
        let _ = self
            .0
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |old| {
                (score as f32 > f32::from_bits(old)).then(|| (score as f32).to_bits())
            });
    }
}

/// How the positions are divided into tasks, and how a task is finished by FFT.
///
/// Transforms that outgrow a core's own cache are several times slower when all cores run
/// them, so large templates are compared in k x k boxes: at a k-th of the resolution, once
/// for each of the k * k ways the boxes can lie. That gives a bound instead of a score.
struct Grid {
    k: usize,
    /// Positions per task.
    w: usize,
    h: usize,
    /// None only for templates wider than any desktop.
    plan: Option<Plan>,
    /// Positions per transformed tile; the width is a multiple of eight.
    tile_w: usize,
    tile_h: usize,
    boxes: Averages,
    /// Unfinished chunks from which the FFT is the cheaper way to finish a task.
    dense: usize,
}

/// Zero-mean averages of the k x k boxes of a template.
struct Averages {
    px: Vec<f32>,
    across: usize,
    down: usize,
    /// Sum of the weights: not zero when a border is too narrow for a box.
    sum: f64,
    norm: f64,
    /// Share of the template's norm that the boxes leave out.
    rest: f32,
}

impl Averages {
    fn new(t: &Template, k: usize) -> Averages {
        let (across, down) = (t.w / k, t.h / k);
        let mut px = Vec::with_capacity(across * down);
        for rows in t.dev.chunks_exact(t.w * k) {
            for x in 0..across {
                let sum: f32 = rows
                    .chunks_exact(t.w)
                    .map(|row| row[x * k..(x + 1) * k].iter().sum::<f32>())
                    .sum();
                px.push(sum / (k * k) as f32);
            }
        }
        let energy: f64 = px.iter().map(|&v| (v as f64).powi(2)).sum();
        let kept = energy * (k * k) as f64 / t.norm.powi(2);
        Averages {
            across,
            down,
            sum: px.iter().map(|&v| v as f64).sum(),
            norm: energy.sqrt(),
            rest: (1.0 - kept).max(0.0).sqrt() as f32,
            px,
        }
    }

    /// Whether the bound tells matches from unrelated windows with a correlation of 0.3.
    fn sharp(&self, bar: f64) -> bool {
        0.09 + 0.91 * (self.rest as f64).powi(2) < bar.max(0.0).powi(2)
    }
}

impl Grid {
    /// Costs are core cycles, measured with AVX2.
    fn new(t: &Template, cols: usize, rows: usize, bar: f64, only: Option<usize>) -> Grid {
        let sides = || (6..12).map(|b| 1usize << b);
        let threads = pool::threads() as f64;
        let mut best: Option<(f64, Grid)> = None;
        for blunt in [false, true] {
            for k in [1, 2, 4, 8] {
                if k > t.w.min(t.h) || only.is_some_and(|only| only != k) {
                    continue;
                }
                let boxes = Averages::new(t, k);
                if k > 1 && !blunt && only.is_none() && !boxes.sharp(bar) {
                    continue;
                }
                let mut choice: Option<(f64, usize, usize, f64)> = None;
                for nx in sides().filter(|&n| n >= boxes.across + 15) {
                    for ny in sides().filter(|&n| n >= boxes.down + 7) {
                        let tile_w = (nx - boxes.across + 1) / 8 * 8;
                        let tile_h = ny - boxes.down + 1;
                        let w = if k == 1 { 2 * tile_w } else { k * tile_w };
                        let h = k * tile_h;
                        let points = nx * ny;
                        let crowding = match points {
                            0..=65_536 => 1.0,
                            65_537..=131_072 => 2.0,
                            _ => 5.0,
                        };
                        let transforms = (k * k).div_ceil(2) as f64 * crowding;
                        let fft = 0.6 * points as f64 * points.ilog2() as f64 * transforms;
                        let scan = 8.0 * (w.min(cols) + t.w) as f64 * (h.min(rows) + t.h) as f64;
                        let tasks = cols.div_ceil(w) * rows.div_ceil(h);
                        let time = (fft + scan) * (tasks as f64 / threads + 1.0);
                        if best.as_ref().is_none_or(|b| time < b.0)
                            && choice.is_none_or(|(least, ..)| time < least)
                        {
                            choice = Some((time, nx, ny, fft));
                        }
                    }
                }
                let Some((time, nx, ny, fft)) = choice else {
                    continue;
                };
                let tile_w = (nx - boxes.across + 1) / 8 * 8;
                let tile_h = ny - boxes.down + 1;
                let grid = Grid {
                    k,
                    w: if k == 1 { 2 * tile_w } else { k * tile_w },
                    h: k * tile_h,
                    plan: Some(Plan::new(nx, ny)),
                    tile_w,
                    tile_h,
                    boxes,
                    // A chunk costs six cycles per template pixel, about half of which it
                    // can skip.
                    dense: (fft as usize / (3 * t.w * t.h)).max(1),
                };
                best = Some((time, grid));
            }
            if best.is_some() {
                break;
            }
        }
        best.map(|b| b.1).unwrap_or_else(|| Grid {
            k: 1,
            w: 512,
            h: 128,
            plan: None,
            tile_w: 0,
            tile_h: 0,
            boxes: Averages::new(t, 1),
            dense: usize::MAX,
        })
    }
}

struct Search<'a> {
    scene: Scene<'a>,
    t: Template,
    grid: Grid,
    spectrum: OnceLock<Spectrum>,
    turn: Mutex<()>,
    /// Tasks finished by FFT, and those that did not need it.
    dense: AtomicUsize,
    sparse: AtomicUsize,
    bar: Bar,
    best_only: bool,
    next: AtomicUsize,
    hits: Mutex<Vec<Hit>>,
}

/// Positions that may qualify, by their place in the task.
struct Chunk {
    bound: f32,
    x: usize,
    y: usize,
}

/// Buffers of one thread. They are kept between searches, since fresh memory costs a page
/// fault every 4 KB, and only ever grow; what an earlier search left in them is not read.
#[derive(Default)]
struct Local {
    /// Floats per scene row; positions can be read past the last one up to a full chunk.
    stride: usize,
    gray: Vec<f32>,
    /// Sums of k x k pixels, for the k last asked for.
    boxes: Vec<f32>,
    /// One row of column sums, on the way to `boxes`.
    column: Vec<f32>,
    /// Per position, `wide` to a row: the window's mean, and 1 / (its norm * the
    /// template's), which is zero for flat windows and past the last position.
    wide: usize,
    mean: Vec<f32>,
    inv: Vec<f32>,
    /// For the pixels, then one for each of the ways boxes can lie vertically.
    stats: Vec<Stats>,
    /// Window sums of one row of positions: pixels or boxes, and their squares.
    sums: [Vec<f64>; 2],
    chunks: Vec<Chunk>,
    fft: Transforms,
}

/// Buffers not in use. `release` empties it when no search has run for a while.
static SPARE: Mutex<Vec<Local>> = Mutex::new(Vec::new());

pub fn release() {
    let spare = std::mem::take(&mut *SPARE.lock().unwrap_or_else(PoisonError::into_inner));
    drop(spare);
}

pub fn grow<T: Clone + Default>(v: &mut Vec<T>, len: usize) {
    if v.len() < len {
        v.resize(len, T::default());
    }
}

/// What finishing a task by FFT needs on top.
#[derive(Default)]
struct Transforms {
    scratch: Scratch,
    /// The box sums sorted into tiles, one for each way the boxes can lie.
    tiles: Vec<f32>,
    out: Vec<Vec<f32>>,
    /// Bounds of one row of positions.
    bounds: Vec<f32>,
}

/// Column sums of pixels and squares over a sliding set of rows, all whole numbers.
#[derive(Clone, Default)]
pub struct Stats {
    pub sum: Vec<f64>,
    pub sq: Vec<f64>,
}

/// The rectangle of positions a task covers.
#[derive(Clone, Copy)]
struct Area {
    x: usize,
    y: usize,
    w: usize,
    h: usize,
}

impl Local {
    /// Take spare buffers and make room for the largest task.
    fn new(s: &Search) -> Local {
        let spare = SPARE.lock().unwrap_or_else(PoisonError::into_inner).pop();
        let mut l = spare.unwrap_or_default();
        let (tw, th) = (s.t.w, s.t.h);
        let w = s.grid.w.min(s.scene.w - tw + 1);
        let h = s.grid.h.min(s.scene.h - th + 1);
        l.wide = w.next_multiple_of(CHUNK);
        l.stride = (l.wide + tw + 16).next_multiple_of(8);
        // Room past the end: rows are read in unaligned vectors.
        let row = l.stride + MARGIN;
        let plane = (h + th - 1) * l.stride + MARGIN;
        grow(&mut l.gray, plane);
        if s.t.k > 1 || s.grid.k > 1 {
            grow(&mut l.boxes, plane);
        }
        grow(&mut l.column, row);
        grow(&mut l.mean, l.wide * h);
        grow(&mut l.inv, l.wide * h);
        grow(&mut l.stats, s.grid.k + 1);
        for sums in l.stats.iter_mut().flat_map(|s| [&mut s.sum, &mut s.sq]) {
            grow(sums, row);
        }
        for sums in &mut l.sums {
            grow(sums, row);
        }
        l
    }
}

impl Stats {
    pub fn clear(&mut self) {
        self.sum.fill(0.0);
        self.sq.fill(0.0);
    }

    /// Take `new` in and `old` out.
    #[inline(always)]
    pub unsafe fn slide<S: Simd>(&mut self, new: &[f32], old: Option<&[f32]>) {
        let n = new.len();
        assert!(n.is_multiple_of(8) && self.sum.len() >= n && self.sq.len() >= n);
        assert!(old.is_none_or(|o| o.len() == n));
        // SAFETY: all slices hold at least n elements, a multiple of eight.
        unsafe {
            for x in (0..n).step_by(8) {
                let (ps, pq) = (self.sum.as_mut_ptr().add(x), self.sq.as_mut_ptr().add(x));
                let v = S::widen(S::load(new.as_ptr().add(x)));
                let mut sum = S::dadd(S::dload(ps), v);
                let mut sq = S::dadd(S::dload(pq), S::dmul(v, v));
                if let Some(old) = old {
                    let v = S::widen(S::load(old.as_ptr().add(x)));
                    sum = S::dsub(sum, v);
                    sq = S::dsub(sq, S::dmul(v, v));
                }
                S::dstore(ps, sum);
                S::dstore(pq, sq);
            }
        }
    }

    /// For every x < `wide` the sums over `count` columns from x on, `k` apart.
    #[inline(always)]
    pub unsafe fn windows<S: Simd>(
        &self,
        k: usize,
        count: usize,
        wide: usize,
        out: &mut [Vec<f64>; 2],
    ) {
        let span = k * count;
        let n = wide + span;
        assert!(wide.is_multiple_of(8) && [1, 2, 4, 8].contains(&k));
        for (col, out) in [&self.sum, &self.sq].into_iter().zip(out) {
            assert!(col.len() >= n + 16 && out.len() >= wide + 8);
            // The first eight one by one; from then on each window follows from the one
            // eight columns before.
            for x in 0..8 {
                out[x] = if x < k {
                    col[x..].iter().step_by(k).take(count).sum()
                } else {
                    out[x - k] + col[x - k + span] - col[x - k]
                };
            }
            let (col, out) = (col.as_ptr(), out.as_mut_ptr());
            // SAFETY: reads end at n + 16 at the latest, writes at `wide` + 8.
            unsafe {
                let mut sum = S::dload(out);
                for x in (0..wide).step_by(8) {
                    S::dstore(out.add(x), sum);
                    let mut i = 0;
                    while i < 8 {
                        sum = S::dadd(sum, S::dload(col.add(x + span + i)));
                        sum = S::dsub(sum, S::dload(col.add(x + i)));
                        i += k;
                    }
                }
            }
        }
    }
}

/// Mean and inverse norm of a row of windows from the sums of their pixels and squares.
#[inline(always)]
unsafe fn describe<S: Simd>(
    t: &Template,
    cols: usize,
    [sum, sq]: &[Vec<f64>; 2],
    mean: &mut [f32],
    inv: &mut [f32],
) {
    let wide = mean.len();
    assert!(wide.is_multiple_of(8) && inv.len() == wide && cols <= wide);
    assert!(sum.len() >= wide && sq.len() >= wide);
    // SAFETY: all five hold `wide` elements.
    unsafe {
        let share = S::dsplat(1.0 / (t.w * t.h) as f64);
        let scale = S::splat((1.0 / t.norm) as f32);
        let flat = S::splat(FLAT as f32);
        for x in (0..wide).step_by(8) {
            let sum = S::dload(sum.as_ptr().add(x));
            let sq = S::dload(sq.as_ptr().add(x));
            let m = S::dmul(sum, share);
            let energy = S::narrow(S::dsub(sq, S::dmul(sum, m)));
            S::store(mean.as_mut_ptr().add(x), S::narrow(m));
            let i = S::mul(S::inv_sqrt(energy, flat), scale);
            S::store(inv.as_mut_ptr().add(x), i);
        }
    }
    inv[cols..].fill(0.0);
}

/// Running sums for the 32 positions of a chunk: with the template, and of squares.
struct Sums<S: Simd> {
    mean: [S::F; 4],
    inv: [S::F; 4],
    /// Positions that exist and are not flat.
    valid: u32,
    dot: [S::F; 4],
    sq: [S::F; 4],
}

impl<S: Simd> Sums<S> {
    /// `area` is the size of the boxes that will be added.
    #[inline(always)]
    unsafe fn new(mean: &[f32], inv: &[f32], area: f32) -> Sums<S> {
        assert!(mean.len() >= CHUNK && inv.len() >= CHUNK);
        // SAFETY: both slices hold a chunk.
        unsafe {
            let zero = S::splat(0.0);
            let tiny = S::splat(f32::MIN_POSITIVE);
            let area = S::splat(area);
            let mut s = Sums {
                mean: [zero; 4],
                inv: [zero; 4],
                valid: 0,
                dot: [zero; 4],
                sq: [zero; 4],
            };
            for i in 0..4 {
                s.mean[i] = S::mul(S::load(mean.as_ptr().add(8 * i)), area);
                s.inv[i] = S::load(inv.as_ptr().add(8 * i));
                s.valid |= S::ge(s.inv[i], tiny) << (8 * i);
            }
            s
        }
    }

    #[inline(always)]
    unsafe fn add(&mut self, p: *const f32, weight: f32) {
        // SAFETY: the caller guarantees 32 readable floats at `p`.
        unsafe {
            let w = S::splat(weight);
            for i in 0..4 {
                let v = S::sub(S::load(p.add(8 * i)), self.mean[i]);
                self.dot[i] = S::mul_add(v, w, self.dot[i]);
                self.sq[i] = S::mul_add(v, v, self.sq[i]);
            }
        }
    }

    /// The positions whose bound reaches `bar`. `rest` is the share of the template's norm
    /// not compared yet; `unit` turns squares * inv^2 into a share of the window's energy.
    #[inline(always)]
    unsafe fn reach(&self, rest: f32, unit: f32, bar: f32, bounds: &mut [f32; CHUNK]) -> u32 {
        // SAFETY: `bounds` holds a chunk.
        unsafe {
            let (rest, unit) = (S::splat(rest), S::splat(unit));
            let (one, bar) = (S::splat(1.0), S::splat(bar - SLACK));
            let (zero, slack) = (S::splat(0.0), S::splat(SHARE_SLACK));
            let mut mask = 0;
            for i in 0..4 {
                let inv = self.inv[i];
                let share = S::mul(S::mul(self.sq[i], inv), S::mul(inv, unit));
                let left = S::add(S::max(S::sub(one, share), zero), slack);
                let bound = S::mul_add(self.dot[i], inv, S::mul(S::sqrt(left), rest));
                S::store(bounds.as_mut_ptr().add(8 * i), bound);
                mask |= S::ge(bound, bar) << (8 * i);
            }
            mask & self.valid
        }
    }
}

impl Search<'_> {
    fn area(&self, task: usize) -> Option<Area> {
        let cols = self.scene.w - self.t.w + 1;
        let rows = self.scene.h - self.t.h + 1;
        let across = cols.div_ceil(self.grid.w);
        let (x, y) = (task % across * self.grid.w, task / across * self.grid.h);
        (y < rows).then(|| Area {
            x,
            y,
            w: self.grid.w.min(cols - x),
            h: self.grid.h.min(rows - y),
        })
    }

    /// Take tasks until none is left.
    ///
    /// # Safety
    /// Needs the CPU features of `S`.
    #[inline(always)]
    unsafe fn work<S: Simd>(&self) {
        let mut local: Option<Local> = None;
        let mut hits = Vec::new();
        while let Some(area) = self.area(self.next.fetch_add(1, Ordering::Relaxed)) {
            let l = local.get_or_insert_with(|| Local::new(self));
            // SAFETY: the features are the caller's duty.
            unsafe { self.task::<S>(l, area, &mut hits) };
        }
        self.hits
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .append(&mut hits);
        if let Some(local) = local {
            SPARE
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(local);
        }
    }

    #[inline(always)]
    unsafe fn task<S: Simd>(&self, l: &mut Local, a: Area, hits: &mut Vec<Hit>) {
        // SAFETY: the features are the caller's duty.
        unsafe {
            self.load::<S>(l, a);
            // Where nearly every task ended up with the FFT, start with it.
            let sparse = self.sparse.load(Ordering::Relaxed);
            let dense = self.dense.load(Ordering::Relaxed) > 2 * sparse + 1;
            if !dense {
                self.box_sums::<S>(l, a, self.t.k);
            }
            if self.scan::<S>(l, a, dense, hits) {
                self.dense.fetch_add(1, Ordering::Relaxed);
                self.transform::<S>(l, a, hits);
                return;
            }
            self.sparse.fetch_add(1, Ordering::Relaxed);
            let mut chunks = std::mem::take(&mut l.chunks);
            if self.best_only {
                chunks.sort_unstable_by(|a, b| b.bound.total_cmp(&a.bound));
            }
            for c in &chunks {
                if c.bound >= self.bar.get() as f32 - SLACK {
                    self.refine::<S>(l, a, c, hits);
                }
            }
            l.chunks = chunks;
        }
    }

    /// Fill `gray`.
    #[inline(always)]
    unsafe fn load<S: Simd>(&self, l: &mut Local, a: Area) {
        let s = self.scene;
        let (cols, rows) = (a.w + self.t.w - 1, a.h + self.t.h - 1);
        assert!(cols <= l.stride && l.gray.len() >= rows * l.stride);
        for y in 0..rows {
            let from = ((a.y + y) * s.w + a.x) * 4;
            let src = &s.rgba[from..from + cols * 4];
            let dst = &mut l.gray[y * l.stride..(y + 1) * l.stride];
            let whole = cols / 8 * 8;
            for x in (0..whole).step_by(8) {
                // SAFETY: eight pixels are left in `src`, eight floats in `dst`.
                unsafe { S::store(dst.as_mut_ptr().add(x), S::luma(src.as_ptr().add(4 * x))) };
            }
            if whole < cols {
                let mut last = [0u8; 32];
                last[..(cols - whole) * 4].copy_from_slice(&src[whole * 4..]);
                // SAFETY: `stride` is a multiple of eight, so a whole vector fits.
                unsafe { S::store(dst.as_mut_ptr().add(whole), S::luma(last.as_ptr())) };
            }
        }
    }

    /// Fill `boxes` with the sums of the k x k pixels at every position.
    #[inline(always)]
    unsafe fn box_sums<S: Simd>(&self, l: &mut Local, a: Area, k: usize) {
        let (stride, rows) = (l.stride, a.h + self.t.h - 1);
        if k == 1 {
            return;
        }
        assert!(k + 8 <= MARGIN && k.is_power_of_two() && rows >= k);
        assert!(l.gray.len() >= rows * stride && l.column.len() >= stride + MARGIN);
        assert!(l.boxes.len() >= (rows - k + 1) * stride + MARGIN);
        l.column.fill(0.0);
        // SAFETY: rows below `rows` lie inside `gray`; every vector read from `column` or
        // `boxes` ends less than MARGIN floats after a row, where both have room.
        unsafe {
            let (gray, column) = (l.gray.as_ptr(), l.column.as_mut_ptr());
            for y in 0..rows {
                let new = gray.add(y * stride);
                for x in (0..stride).step_by(8) {
                    let mut v = S::add(S::load(column.add(x)), S::load(new.add(x)));
                    if y >= k {
                        v = S::sub(v, S::load(new.sub(k * stride).add(x)));
                    }
                    S::store(column.add(x), v);
                }
                if y + 1 < k {
                    continue;
                }
                let out = l.boxes.as_mut_ptr().add((y + 1 - k) * stride);
                let mut from = column.cast_const();
                let mut step = 1;
                while step < k {
                    // Sums that reach past the end of the row are wrong and never used.
                    for x in (0..stride).step_by(8) {
                        let v = S::add(S::load(from.add(x)), S::load(from.add(x + step)));
                        S::store(out.add(x), v);
                    }
                    from = out;
                    step *= 2;
                }
            }
        }
    }

    /// Window statistics for the whole area, and the chunks that survive the box bound.
    /// Returns true when they are so many that the FFT should take over. With `dense` that
    /// is settled, and only the statistics are needed.
    #[inline(always)]
    unsafe fn scan<S: Simd>(
        &self,
        l: &mut Local,
        a: Area,
        mut dense: bool,
        hits: &mut Vec<Hit>,
    ) -> bool {
        let t = &self.t;
        let area = (t.k * t.k) as f32;
        let unit = (t.norm * t.norm) as f32 / area;
        let stride = l.stride;
        let offsets: [usize; MAX_PICKS] =
            std::array::from_fn(|i| t.picks.get(i).map_or(0, |p| p.y * stride + p.x));
        l.chunks.clear();
        l.stats[0].clear();
        let mut best = 0f32;
        let mut bounds = [0f32; CHUNK];
        for y in 0..a.h {
            let row = |y: usize| &l.gray[y * stride..(y + 1) * stride];
            let line = y * l.wide..(y + 1) * l.wide;
            // SAFETY: the features are the caller's duty.
            unsafe {
                let stats = &mut l.stats[0];
                if y == 0 {
                    for y in 0..t.h {
                        stats.slide::<S>(row(y), None);
                    }
                } else {
                    stats.slide::<S>(row(y + t.h - 1), Some(row(y - 1)));
                }
                stats.windows::<S>(1, t.w, l.wide, &mut l.sums);
                let (mean, inv) = (&mut l.mean[line.clone()], &mut l.inv[line.clone()]);
                describe::<S>(t, a.w, &l.sums, mean, inv);
            }
            if dense {
                continue;
            }
            let bar = self.bar.get() as f32;
            for x in (0..a.w).step_by(CHUNK) {
                let at = line.start + x;
                let boxes = if t.k == 1 { &l.gray } else { &l.boxes };
                assert!(y * stride + x + (t.h - t.k) * stride + t.w - t.k + CHUNK <= boxes.len());
                // SAFETY: the picks lie inside the template, so the farthest read is the
                // one checked above.
                let left = unsafe {
                    let mut s = Sums::<S>::new(&l.mean[at..], &l.inv[at..], area);
                    let mut left = s.valid;
                    let base = boxes.as_ptr().add(y * stride + x);
                    let steps = t.picks.chunks(PICK_STEP).zip(offsets.chunks(PICK_STEP));
                    for ((picks, offsets), &rest) in steps.zip(&t.picks_rest) {
                        if left == 0 {
                            break;
                        }
                        for (p, &offset) in picks.iter().zip(offsets) {
                            s.add(base.add(offset), p.weight);
                        }
                        left = s.reach(rest, unit, bar, &mut bounds);
                    }
                    left
                };
                if left == 0 {
                    continue;
                }
                let (lane, bound) = top(&bounds, left);
                l.chunks.push(Chunk { bound, x, y });
                if self.best_only && bound > best {
                    best = bound;
                    // SAFETY: the features are the caller's duty.
                    unsafe { self.confirm::<S>(l, a, x + lane, y, hits) };
                }
            }
            dense = l.chunks.len() >= self.grid.dense;
        }
        dense
    }

    /// Score a chunk with the pixels themselves.
    #[inline(always)]
    unsafe fn refine<S: Simd>(&self, l: &Local, a: Area, c: &Chunk, hits: &mut Vec<Hit>) {
        /// Template pixels between two looks at the bound.
        const LOOK: usize = 128;
        let t = &self.t;
        let unit = (t.norm * t.norm) as f32;
        let at = c.y * l.wide + c.x;
        let corner = c.y * l.stride + c.x;
        assert!(corner + (t.h - 1) * l.stride + t.w - 1 + CHUNK <= l.gray.len());
        let mut bounds = [0f32; CHUNK];
        let mut left = 0;
        // SAFETY: rows and columns stay inside the template, so the farthest read is the
        // one checked above.
        unsafe {
            let mut s = Sums::<S>::new(&l.mean[at..], &l.inv[at..], 1.0);
            let mut seen = 0;
            for (i, &(y, rest)) in t.rows.iter().enumerate() {
                let base = l.gray.as_ptr().add(corner + y * l.stride);
                for (x, &w) in t.dev[y * t.w..(y + 1) * t.w].iter().enumerate() {
                    s.add(base.add(x), w);
                }
                seen += t.w;
                if seen >= LOOK || i + 1 == t.h {
                    seen = 0;
                    left = s.reach(rest, unit, self.bar.get() as f32, &mut bounds);
                    if left == 0 {
                        return;
                    }
                }
            }
        }
        while left != 0 {
            let lane = left.trailing_zeros() as usize;
            left &= left - 1;
            // SAFETY: the features are the caller's duty.
            unsafe { self.confirm::<S>(l, a, c.x + lane, c.y, hits) };
        }
    }

    /// The template's spectrum, made by whichever thread needs it first.
    #[inline(always)]
    unsafe fn spectrum<S: Simd>(&self, plan: &Plan) -> &Spectrum {
        // Not `get_or_init`: a closure would lose the CPU features and be 20 times slower.
        let turn = self.turn.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(ready) = self.spectrum.get() {
            return ready;
        }
        let boxes = &self.grid.boxes;
        let cols = boxes.across.next_multiple_of(8);
        let mut px = vec![0f32; cols * boxes.down];
        for (to, from) in px
            .chunks_exact_mut(cols)
            .zip(boxes.px.chunks_exact(boxes.across))
        {
            to[..boxes.across].copy_from_slice(from);
        }
        let tile = Tile {
            px: &px,
            stride: cols,
            cols,
            rows: boxes.down,
        };
        // SAFETY: the features are the caller's duty.
        let made = unsafe { plan.spectrum::<S>(tile, None) };
        let ready = self.spectrum.get_or_init(|| made);
        drop(turn);
        ready
    }

    /// Finish the whole area by FFT.
    #[inline(always)]
    unsafe fn transform<S: Simd>(&self, l: &mut Local, a: Area, hits: &mut Vec<Hit>) {
        let (t, g, k, stride) = (&self.t, &self.grid, self.grid.k, l.stride);
        let Some(plan) = &g.plan else { return };
        // SAFETY: the features are the caller's duty.
        let spectrum = unsafe {
            self.box_sums::<S>(l, a, k);
            self.spectrum::<S>(plan)
        };
        let ways = if k == 1 { 2 } else { k * k };
        let mut fft = std::mem::take(&mut l.fft);
        plan.fit(&mut fft.scratch);
        grow(&mut fft.out, ways);
        for out in &mut fft.out[..ways] {
            grow(out, g.tile_h.next_multiple_of(8) * g.tile_w);
        }
        grow(&mut fft.bounds, l.wide);

        // Tiles over the pixels themselves, or box sums picked k apart.
        let rows = a.h + t.h - k;
        let (tile_stride, tile_rows) = if k == 1 {
            (stride, rows)
        } else {
            let across = ((a.w + t.w - 1) / k).next_multiple_of(8);
            let down = rows.div_ceil(k).min(g.tile_h + g.boxes.down - 1);
            grow(&mut fft.tiles, across * down * k * k);
            for (y, row) in l
                .boxes
                .chunks_exact(stride)
                .take(rows.min(down * k))
                .enumerate()
            {
                for shift in 0..k {
                    let at = ((y % k * k + shift) * down + y / k) * across;
                    let from = row[shift..].iter().step_by(k);
                    for (to, &v) in fft.tiles[at..at + across].iter_mut().zip(from) {
                        *to = v;
                    }
                }
            }
            (across, down)
        };
        let source = if k == 1 {
            &l.gray[..rows * stride]
        } else {
            &fft.tiles[..tile_rows * tile_stride * k * k]
        };
        // SAFETY: as above.
        let (mean, norm) = unsafe { spread::<S>(source) };
        let tile = |way: usize| {
            // The second tile can be empty at the right border; it then still is real
            // memory, read for nothing.
            let (from, cols) = if k == 1 {
                let x = (way * g.tile_w).min(stride - 8);
                (x, (stride - x) / 8 * 8)
            } else {
                (way * tile_rows * tile_stride, tile_stride)
            };
            Tile {
                px: &source[from..],
                stride: tile_stride,
                cols,
                rows: tile_rows,
            }
        };
        let size = (g.tile_w, a.h.div_ceil(k), g.tile_w);
        for (i, pair) in fft.out[..ways]
            .as_chunks_mut::<2>()
            .0
            .iter_mut()
            .enumerate()
        {
            let (one, two) = (tile(2 * i), tile(2 * i + 1));
            let [first, second] = pair;
            // SAFETY: as above.
            unsafe {
                let s = &mut fft.scratch;
                plan.correlate::<S>(s, spectrum, one, two, mean, size, first, second);
            }
        }

        let area = (k * k) as f64;
        let error = (FFT_SLACK * norm * g.boxes.norm) as f32;
        let unit = (t.norm * t.norm) as f32;
        let count = (g.boxes.across * g.boxes.down) as f64;
        for s in &mut l.stats[1..=k] {
            s.clear();
        }
        for y in 0..a.h {
            let line = y * l.wide;
            // SAFETY: as above; `sums`, `mean`, `inv` and `bounds` hold a row.
            unsafe {
                self.gather(&fft.out, y, a.w, &mut fft.bounds);
                if k > 1 {
                    let row = |y: usize| &l.boxes[y * stride..(y + 1) * stride];
                    let stats = &mut l.stats[1 + y % k];
                    if y < k {
                        for i in 0..g.boxes.down {
                            stats.slide::<S>(row(y + i * k), None);
                        }
                    } else {
                        let new = row(y + (g.boxes.down - 1) * k);
                        stats.slide::<S>(new, Some(row(y - k)));
                    }
                    stats.windows::<S>(k, g.boxes.across, l.wide, &mut l.sums);
                }
                let [sums, squares] = &l.sums;
                for x in (0..l.wide).step_by(8) {
                    let p = fft.bounds.as_mut_ptr().add(x);
                    let inv = S::load(l.inv.as_ptr().add(line + x));
                    let mut dot = S::add(S::load(p), S::splat(error));
                    let mut left = S::splat(0.0);
                    if k > 1 {
                        let m = S::widen(S::load(l.mean.as_ptr().add(line + x)));
                        // The tiles were centred on their own mean, not the window's.
                        let shift = S::dsub(
                            S::dsplat(mean as f64 * g.boxes.sum),
                            S::dmul(m, S::dsplat(area * g.boxes.sum)),
                        );
                        dot = S::add(dot, S::narrow(shift));
                        let sum = S::dload(sums.as_ptr().add(x));
                        let sq = S::dload(squares.as_ptr().add(x));
                        let mut kept = S::dmul(sq, S::dsplat(1.0 / area));
                        kept = S::dsub(kept, S::dmul(S::dmul(sum, m), S::dsplat(2.0)));
                        let square = S::dmul(S::dmul(m, m), S::dsplat(count * area));
                        let kept = S::narrow(S::dadd(kept, square));
                        let share = S::mul(S::mul(kept, inv), S::mul(inv, S::splat(unit)));
                        let open = S::max(S::sub(S::splat(1.0), share), S::splat(0.0));
                        let open = S::sqrt(S::add(open, S::splat(SHARE_SLACK)));
                        left = S::mul_add(open, S::splat(g.boxes.rest), S::splat(SLACK));
                    }
                    S::store(p, S::mul_add(dot, inv, left));
                }
            }
            let bar = (self.bar.get() - SCORE_EPS) as f32;
            for (x, bounds) in fft.bounds[..l.wide].as_chunks::<8>().0.iter().enumerate() {
                let x = 8 * x;
                // SAFETY: both hold eight elements; features as above.
                let mut left = unsafe {
                    let v = S::load(l.inv.as_ptr().add(line + x));
                    S::ge(S::load(bounds.as_ptr()), S::splat(bar))
                        & S::ge(v, S::splat(f32::MIN_POSITIVE))
                };
                while left != 0 {
                    let i = left.trailing_zeros() as usize;
                    left &= left - 1;
                    if bounds[i] >= self.bar.get() as f32 - 2.0 * SCORE_EPS as f32 {
                        // SAFETY: as above.
                        unsafe { self.confirm::<S>(l, a, x + i, y, hits) };
                    }
                }
            }
        }
        l.fft = fft;
    }

    /// One row of correlations in the order of the positions.
    #[inline(always)]
    fn gather(&self, out: &[Vec<f32>], y: usize, cols: usize, to: &mut [f32]) {
        let (k, w) = (self.grid.k, self.grid.tile_w);
        if k == 1 {
            for (to, out) in to[..cols].chunks_mut(w).zip(out) {
                to.copy_from_slice(&out[y * w..][..to.len()]);
            }
            return;
        }
        for (shift, out) in out[y % k * k..][..k].iter().enumerate() {
            let row = &out[y / k * w..][..w];
            for (to, &v) in to[shift..].iter_mut().step_by(k).zip(row) {
                *to = v;
            }
        }
    }

    /// Record the exact score of one position if it reaches the bar.
    #[inline(always)]
    unsafe fn confirm<S: Simd>(&self, l: &Local, a: Area, x: usize, y: usize, hits: &mut Vec<Hit>) {
        // SAFETY: the features are the caller's duty.
        let Some(score) = (unsafe { self.score::<S>(l, x, y) }) else {
            return;
        };
        if score < self.bar.get() - SCORE_EPS {
            return;
        }
        if self.best_only {
            self.bar.raise(score);
        }
        hits.push(Hit {
            score,
            x: (a.x + x) as u32,
            y: (a.y + y) as u32,
        });
    }

    #[inline(always)]
    unsafe fn score<S: Simd>(&self, l: &Local, x: usize, y: usize) -> Option<f64> {
        let t = &self.t;
        let (mut dot, mut sum, mut sq) = (0f64, 0f64, 0f64);
        let whole = t.w / 8 * 8;
        // SAFETY: both rows hold `t.w` pixels.
        unsafe {
            let (mut vdot, mut vsum) = (S::dsplat(0.0), S::dsplat(0.0));
            let mut vsq = vsum;
            for (r, row) in t.dev.chunks_exact(t.w).enumerate() {
                let at = (y + r) * l.stride + x;
                let px = &l.gray[at..at + t.w];
                let (mut d, mut s) = (S::splat(0.0), S::splat(0.0));
                for c in (0..whole).step_by(8) {
                    let v = S::load(px.as_ptr().add(c));
                    d = S::mul_add(v, S::load(row.as_ptr().add(c)), d);
                    s = S::add(s, v);
                    let v = S::widen(v);
                    vsq = S::dadd(vsq, S::dmul(v, v));
                }
                vdot = S::dadd(vdot, S::widen(d));
                vsum = S::dadd(vsum, S::widen(s));
                for c in whole..t.w {
                    let v = px[c] as f64;
                    dot += v * row[c] as f64;
                    sum += v;
                    sq += v * v;
                }
            }
            for (v, total) in [(vdot, &mut dot), (vsum, &mut sum), (vsq, &mut sq)] {
                let mut lanes = [0f64; 8];
                S::dstore(lanes.as_mut_ptr(), v);
                *total += lanes.iter().sum::<f64>();
            }
        }
        let energy = sq - sum * (sum / (t.w * t.h) as f64);
        (energy >= FLAT).then(|| dot / (energy.sqrt() * t.norm))
    }
}

/// The highest of the bounds selected by `mask` and its index.
fn top(bounds: &[f32; CHUNK], mask: u32) -> (usize, f32) {
    let mut best = (0, f32::MIN);
    for (i, &b) in bounds.iter().enumerate() {
        if mask >> i & 1 == 1 && b > best.1 {
            best = (i, b);
        }
    }
    best
}

/// Mean, and norm of the deviations from it.
#[inline(always)]
unsafe fn spread<S: Simd>(px: &[f32]) -> (f32, f64) {
    let mut lanes = [[0f64; 8]; 2];
    // SAFETY: the chunks and arrays hold eight elements.
    unsafe {
        let (mut sum, mut sq) = (S::dsplat(0.0), S::dsplat(0.0));
        for v in px.as_chunks::<8>().0.iter() {
            let v = S::widen(S::load(v.as_ptr()));
            sum = S::dadd(sum, v);
            sq = S::dadd(sq, S::dmul(v, v));
        }
        S::dstore(lanes[0].as_mut_ptr(), sum);
        S::dstore(lanes[1].as_mut_ptr(), sq);
    }
    let [sum, sq] = lanes.map(|l| l.iter().sum::<f64>());
    let mean = sum / px.len() as f64;
    (mean as f32, (sq - sum * mean).max(0.0).sqrt())
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
unsafe fn work_avx(s: &Search) {
    // SAFETY: the caller checked for AVX2 and FMA.
    unsafe { s.work::<super::simd::Avx>() }
}

/// Positions scoring at least `threshold`, best first (ties: top-left first). With
/// `best_only` the result holds just the single best position. Flat windows never match.
pub fn search(scene: Scene, template: &Gray, threshold: f64, best_only: bool) -> Vec<Hit> {
    search_with(scene, template, threshold, best_only, Tuning::default())
}

/// Overrides for tests; the default picks the fastest way.
#[derive(Clone, Copy, Default)]
struct Tuning {
    k: Option<usize>,
    /// Chunks from which the FFT takes over, and its box size.
    dense: Option<usize>,
    fft_k: Option<usize>,
    portable: bool,
}

fn search_with(
    scene: Scene,
    template: &Gray,
    threshold: f64,
    best_only: bool,
    tuning: Tuning,
) -> Vec<Hit> {
    if template.w > scene.w || template.h > scene.h || template.is_flat() {
        return Vec::new();
    }
    if tuning.dense.is_none()
        && let Some(hits) = super::coarse::search(
            scene,
            template,
            threshold,
            best_only,
            tuning.k,
            tuning.portable,
        )
    {
        return finish(hits, best_only);
    }
    let (cols, rows) = (scene.w - template.w + 1, scene.h - template.h + 1);
    let t = Template::new(template, tuning.k);
    let mut grid = Grid::new(&t, cols, rows, threshold, tuning.fft_k);
    if let (Some(dense), Some(_)) = (tuning.dense, &grid.plan) {
        grid.dense = dense;
    }
    let tasks = cols.div_ceil(grid.w) * rows.div_ceil(grid.h);
    let search = Search {
        scene,
        t,
        grid,
        spectrum: OnceLock::new(),
        turn: Mutex::new(()),
        dense: AtomicUsize::new(0),
        sparse: AtomicUsize::new(0),
        bar: Bar::new(threshold),
        best_only,
        next: AtomicUsize::new(0),
        hits: Mutex::new(Vec::new()),
    };
    let avx = has_avx2() && !tuning.portable;
    let work = || {
        #[cfg(target_arch = "x86_64")]
        if avx {
            // SAFETY: AVX2 and FMA were just detected.
            return unsafe { work_avx(&search) };
        }
        // SAFETY: the portable type needs no CPU features.
        unsafe { search.work::<Portable>() }
    };
    if let Err(e) = pool::run(pool::threads().min(tasks), true, &work) {
        unreachable!("the calling thread takes part, so the search always runs: {e}");
    }
    let hits = search
        .hits
        .into_inner()
        .unwrap_or_else(PoisonError::into_inner);
    finish(hits, best_only)
}

fn finish(mut hits: Vec<Hit>, best_only: bool) -> Vec<Hit> {
    hits.sort_unstable_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then((a.y, a.x).cmp(&(b.y, b.x)))
    });
    if best_only {
        hits.truncate(1);
    } else {
        hits.dedup_by_key(|h| (h.x, h.y));
    }
    hits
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
            let s = Scene::new(&px, s.w, s.h).unwrap();
            let best = truth.iter().map(|h| h.score).fold(-1.0, f64::max);
            let ways = (0..4).flat_map(|k| {
                [None, Some(1), Some(usize::MAX)].map(|dense| Tuning {
                    k: Some(1 << k),
                    dense,
                    fft_k: dense.map(|_| 1 << k),
                    portable: case % 2 == 1,
                })
            });
            for way in ways.chain([Tuning::default()]) {
                let k = way.k.unwrap_or(0);
                if k > t.w.min(t.h) {
                    continue;
                }
                for threshold in [0.3, 0.9] {
                    let got = search_with(s, &t, threshold, true, way);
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
                    let all = search_with(s, &t, threshold, false, way);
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
}
