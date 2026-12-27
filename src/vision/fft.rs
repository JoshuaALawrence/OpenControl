//! Cross-correlation of image tiles by FFT. The transforms leave their output in scrambled
//! order, which costs nothing here: spectra are only multiplied with each other.
use super::simd::Simd;

const TAU: f64 = std::f64::consts::TAU;

/// Radix-4 passes of one length, from the whole array down, plus a radix-2 pass if the
/// length is an odd power of two.
struct Axis {
    n: usize,
    /// For every pass w^j, w^2j, w^3j as (cos, sin) pairs.
    passes: Vec<Vec<[f32; 6]>>,
}

impl Axis {
    fn new(n: usize) -> Axis {
        assert!(n.is_power_of_two() && n >= 8);
        let mut passes = Vec::new();
        let mut len = n;
        while len >= 4 {
            let w = |k: usize| {
                let a = -TAU * k as f64 / len as f64;
                [a.cos() as f32, a.sin() as f32]
            };
            passes.push(
                (0..len / 4)
                    .map(|j| {
                        let ([a, b], [c, d], [e, f]) = (w(j), w(2 * j), w(3 * j));
                        [a, b, c, d, e, f]
                    })
                    .collect(),
            );
            len /= 4;
        }
        Axis { n, passes }
    }

    fn odd(&self) -> bool {
        self.n.trailing_zeros() % 2 == 1
    }
}

/// a * (c + i s)
#[inline(always)]
unsafe fn turn<S: Simd>(a: (S::F, S::F), c: f32, s: f32) -> (S::F, S::F) {
    unsafe {
        let (c, s) = (S::splat(c), S::splat(s));
        (
            S::neg_mul_add(a.1, s, S::mul(a.0, c)),
            S::mul_add(a.1, c, S::mul(a.0, s)),
        )
    }
}

#[inline(always)]
unsafe fn get<S: Simd>(p: *const f32, i: usize) -> (S::F, S::F) {
    unsafe { (S::load(p.add(16 * i)), S::load(p.add(16 * i + 8))) }
}

#[inline(always)]
unsafe fn put<S: Simd>(p: *mut f32, i: usize, v: (S::F, S::F)) {
    unsafe {
        S::store(p.add(16 * i), v.0);
        S::store(p.add(16 * i + 8), v.1);
    }
}

#[inline(always)]
unsafe fn plus<S: Simd>(a: (S::F, S::F), b: (S::F, S::F)) -> (S::F, S::F) {
    unsafe { (S::add(a.0, b.0), S::add(a.1, b.1)) }
}

#[inline(always)]
unsafe fn minus<S: Simd>(a: (S::F, S::F), b: (S::F, S::F)) -> (S::F, S::F) {
    unsafe { (S::sub(a.0, b.0), S::sub(a.1, b.1)) }
}

/// Eight transforms at once. Element i of all of them is at `p + 16 * i`: eight real
/// parts, then eight imaginary parts.
#[inline(always)]
unsafe fn forward<S: Simd>(p: *mut f32, axis: &Axis) {
    unsafe {
        for pass in &axis.passes {
            let q = pass.len();
            let mut base = 0;
            while base < axis.n {
                for (j, w) in pass.iter().enumerate() {
                    let i = base + j;
                    let a = get::<S>(p, i);
                    let b = get::<S>(p, i + q);
                    let c = get::<S>(p, i + 2 * q);
                    let d = get::<S>(p, i + 3 * q);
                    let (ac, a_c) = (plus::<S>(a, c), minus::<S>(a, c));
                    let (bd, b_d) = (plus::<S>(b, d), minus::<S>(b, d));
                    // -i * (b - d) added to and taken from a - c
                    let e = (S::add(a_c.0, b_d.1), S::sub(a_c.1, b_d.0));
                    let f = (S::sub(a_c.0, b_d.1), S::add(a_c.1, b_d.0));
                    put::<S>(p, i, plus::<S>(ac, bd));
                    put::<S>(p, i + q, turn::<S>(e, w[0], w[1]));
                    put::<S>(p, i + 2 * q, turn::<S>(minus::<S>(ac, bd), w[2], w[3]));
                    put::<S>(p, i + 3 * q, turn::<S>(f, w[4], w[5]));
                }
                base += 4 * q;
            }
        }
        if axis.odd() {
            halves::<S>(p, axis.n);
        }
    }
}

/// Undoes `forward`, times the length.
#[inline(always)]
unsafe fn inverse<S: Simd>(p: *mut f32, axis: &Axis) {
    unsafe {
        if axis.odd() {
            halves::<S>(p, axis.n);
        }
        for pass in axis.passes.iter().rev() {
            let q = pass.len();
            let mut base = 0;
            while base < axis.n {
                for (j, w) in pass.iter().enumerate() {
                    let i = base + j;
                    let a = get::<S>(p, i);
                    let b = turn::<S>(get::<S>(p, i + q), w[0], -w[1]);
                    let c = turn::<S>(get::<S>(p, i + 2 * q), w[2], -w[3]);
                    let d = turn::<S>(get::<S>(p, i + 3 * q), w[4], -w[5]);
                    let (ac, a_c) = (plus::<S>(a, c), minus::<S>(a, c));
                    let (bd, b_d) = (plus::<S>(b, d), minus::<S>(b, d));
                    put::<S>(p, i, plus::<S>(ac, bd));
                    put::<S>(p, i + 2 * q, minus::<S>(ac, bd));
                    put::<S>(p, i + q, (S::sub(a_c.0, b_d.1), S::add(a_c.1, b_d.0)));
                    put::<S>(p, i + 3 * q, (S::add(a_c.0, b_d.1), S::sub(a_c.1, b_d.0)));
                }
                base += 4 * q;
            }
        }
    }
}

#[inline(always)]
unsafe fn halves<S: Simd>(p: *mut f32, n: usize) {
    unsafe {
        let mut i = 0;
        while i < n {
            let (a, b) = (get::<S>(p, i), get::<S>(p, i + 1));
            put::<S>(p, i, plus::<S>(a, b));
            put::<S>(p, i + 1, minus::<S>(a, b));
            i += 2;
        }
    }
}

/// A rectangle of pixels: `cols` (a multiple of eight) can be read in every row.
#[derive(Clone, Copy)]
pub struct Tile<'a> {
    pub px: &'a [f32],
    pub stride: usize,
    pub cols: usize,
    pub rows: usize,
}

/// Transform size for tiles of up to `nx` x `ny` pixels, both powers of two.
pub struct Plan {
    x: Axis,
    y: Axis,
    /// Floats between neighbouring eight-column strips. The padding keeps the strips from
    /// competing for the same cache sets.
    strip: usize,
}

/// Buffers for one thread.
#[derive(Default)]
pub struct Scratch {
    row: Vec<f32>,
    grid: Vec<f32>,
}

/// Transformed templates, conjugated and scaled so that a round trip needs no division.
/// Of a pair the second comes out negated.
pub struct Spectrum(Vec<f32>);

impl Plan {
    pub fn new(nx: usize, ny: usize) -> Plan {
        Plan {
            x: Axis::new(nx),
            y: Axis::new(ny),
            strip: ny * 16 + 80,
        }
    }

    /// Make `s` large enough for this plan.
    pub fn fit(&self, s: &mut Scratch) {
        let (row, grid) = (self.x.n * 16, self.x.n / 8 * self.strip);
        if s.row.len() < row {
            s.row.resize(row, 0.0);
        }
        if s.grid.len() < grid {
            s.grid.resize(grid, 0.0);
        }
    }

    /// # Safety
    /// Needs the CPU features of `S`.
    #[inline(always)]
    pub unsafe fn spectrum<S: Simd>(&self, a: Tile, b: Option<Tile>) -> Spectrum {
        let mut s = Scratch::default();
        self.fit(&mut s);
        // SAFETY: the features are the caller's duty.
        unsafe { self.load::<S>(&mut s, a, b, 0.0) };
        let scale = 1.0 / (self.x.n * self.y.n) as f32;
        for strip in s.grid.chunks_exact_mut(self.strip) {
            for v in strip.chunks_exact_mut(16).take(self.y.n) {
                for i in 0..8 {
                    v[i] *= scale;
                    v[i + 8] *= -scale;
                }
            }
        }
        Spectrum(s.grid)
    }

    /// Transform `a` + i * `b`, less `mean`.
    ///
    /// # Safety
    /// Needs the CPU features of `S`.
    #[inline(always)]
    pub unsafe fn load<S: Simd>(&self, s: &mut Scratch, a: Tile, b: Option<Tile>, mean: f32) {
        assert!(a.rows <= self.y.n);
        for t in [Some(a), b].into_iter().flatten() {
            assert!(t.cols % 8 == 0 && t.rows > 0 && t.cols <= t.stride);
            assert!(t.px.len() >= (t.rows - 1) * t.stride + t.cols);
        }
        assert!(s.row.len() >= self.x.n * 16 && s.grid.len() >= self.x.n / 8 * self.strip);
        let row = s.row.as_mut_ptr();
        let grid = s.grid.as_mut_ptr();
        // SAFETY: strips and rows stay inside the buffers `scratch` sized for this plan,
        // reads stay inside the rectangles checked above.
        unsafe {
            let (zero, mean) = (S::splat(0.0), S::splat(mean));
            let mut y = 0;
            while y < self.y.n {
                if y >= a.rows {
                    for strip in 0..self.x.n / 8 {
                        for i in 0..8 {
                            put::<S>(grid.add(strip * self.strip), y + i, (zero, zero));
                        }
                    }
                    y += 8;
                    continue;
                }
                for strip in 0..self.x.n / 8 {
                    let x = strip * 8;
                    let mut re = [zero; 8];
                    let mut im = [zero; 8];
                    for i in 0..8 {
                        if y + i < a.rows && x < a.cols {
                            let at = (y + i) * a.stride + x;
                            re[i] = S::sub(S::load(a.px.as_ptr().add(at)), mean);
                        }
                        if let Some(b) = b
                            && y + i < b.rows
                            && x < b.cols
                        {
                            let at = (y + i) * b.stride + x;
                            im[i] = S::sub(S::load(b.px.as_ptr().add(at)), mean);
                        }
                    }
                    S::transpose(&mut re);
                    S::transpose(&mut im);
                    for i in 0..8 {
                        put::<S>(row, x + i, (re[i], im[i]));
                    }
                }
                forward::<S>(row, &self.x);
                self.exchange::<S>(row, grid, y, self.x.n / 8, true);
                y += 8;
            }
            for strip in 0..self.x.n / 8 {
                forward::<S>(grid.add(strip * self.strip), &self.y);
            }
        }
    }

    /// Move eight rows between the x buffer and the strips.
    #[inline(always)]
    unsafe fn exchange<S: Simd>(
        &self,
        row: *mut f32,
        grid: *mut f32,
        y: usize,
        strips: usize,
        out: bool,
    ) {
        // SAFETY: the caller passes the buffers of this plan and y < ny.
        unsafe {
            for strip in 0..strips {
                let line = row.add(strip * 8 * 16);
                let cell = grid.add(strip * self.strip + y * 16);
                let (from, to) = if out { (line, cell) } else { (cell, line) };
                let mut re = [S::splat(0.0); 8];
                let mut im = re;
                for i in 0..8 {
                    (re[i], im[i]) = get::<S>(from, i);
                }
                S::transpose(&mut re);
                S::transpose(&mut im);
                for i in 0..8 {
                    put::<S>(to, i, (re[i], im[i]));
                }
            }
        }
    }

    /// Correlate two tiles with the template: `out_a[y * stride + x]` becomes the dot
    /// product of the template with the part of `a` at (x, y), for y < `rows` and x < `cols`.
    /// Rows and columns are rounded up to multiples of eight, so the outputs need room.
    ///
    /// # Safety
    /// Needs the CPU features of `S`.
    #[allow(clippy::too_many_arguments)]
    #[inline(always)]
    pub unsafe fn correlate<S: Simd>(
        &self,
        s: &mut Scratch,
        spectrum: &Spectrum,
        a: Tile,
        b: Tile,
        mean: f32,
        (cols, rows, stride): (usize, usize, usize),
        out_a: &mut [f32],
        out_b: &mut [f32],
    ) {
        // SAFETY: the features are the caller's duty.
        unsafe {
            self.load::<S>(s, a, Some(b), mean);
            self.multiply::<S>(None, s, spectrum, (cols, rows, stride), out_a, out_b);
        }
    }

    /// The second half of `correlate`: multiply `tile`, or what `s` itself holds, with the
    /// spectrum and transform the product back.
    ///
    /// # Safety
    /// Needs the CPU features of `S`.
    #[inline(always)]
    pub unsafe fn multiply<S: Simd>(
        &self,
        tile: Option<&Scratch>,
        s: &mut Scratch,
        spectrum: &Spectrum,
        (cols, rows, stride): (usize, usize, usize),
        out_a: &mut [f32],
        out_b: &mut [f32],
    ) {
        let (strips, rows) = (cols.div_ceil(8), rows.next_multiple_of(8));
        assert!(strips * 8 <= self.x.n && rows <= self.y.n && strips * 8 <= stride);
        assert!(out_a.len() >= rows * stride && out_b.len() >= rows * stride);
        let room = self.x.n / 8 * self.strip;
        assert!(spectrum.0.len() == room && s.grid.len() >= room);
        assert!(s.row.len() >= self.x.n * 16 && tile.is_none_or(|t| t.grid.len() >= room));
        let grid = s.grid.as_mut_ptr();
        let from = tile.map_or(grid.cast_const(), |t| t.grid.as_ptr());
        // SAFETY: the grids have room for all strips, the outputs were checked above.
        unsafe {
            for strip in 0..self.x.n / 8 {
                let f = from.add(strip * self.strip).cast_mut();
                let g = grid.add(strip * self.strip);
                let t = spectrum.0.as_ptr().add(strip * self.strip);
                for y in 0..self.y.n {
                    let (v, w) = (get::<S>(f, y), get::<S>(t, y));
                    let re = S::neg_mul_add(v.1, w.1, S::mul(v.0, w.0));
                    let im = S::mul_add(v.1, w.0, S::mul(v.0, w.1));
                    put::<S>(g, y, (re, im));
                }
                inverse::<S>(g, &self.y);
            }
            let row = s.row.as_mut_ptr();
            for y in (0..rows).step_by(8) {
                self.exchange::<S>(row, s.grid.as_mut_ptr(), y, self.x.n / 8, false);
                inverse::<S>(row, &self.x);
                for strip in 0..strips {
                    let mut re = [S::splat(0.0); 8];
                    let mut im = re;
                    for i in 0..8 {
                        (re[i], im[i]) = get::<S>(row, strip * 8 + i);
                    }
                    S::transpose(&mut re);
                    S::transpose(&mut im);
                    for i in 0..8 {
                        let at = (y + i) * stride + strip * 8;
                        S::store(out_a.as_mut_ptr().add(at), re[i]);
                        S::store(out_b.as_mut_ptr().add(at), im[i]);
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::simd::{Portable, has_avx2};
    use super::*;

    fn check(nx: usize, ny: usize, tw: usize, th: usize, avx: bool) {
        let noise = |i: usize| ((i as u32).wrapping_mul(2654435761) >> 22) as f32 - 511.0;
        let stride = (2 * nx + 8).next_multiple_of(8);
        let px: Vec<f32> = (0..stride * ny).map(noise).collect();
        let tcols = tw.next_multiple_of(8);
        let template: Vec<f32> = (0..tcols * th)
            .map(|i| if i % tcols < tw { noise(i + 77) } else { 0.0 })
            .collect();
        let (cols, rows) = (nx - tw + 1, ny - th + 1);
        let tile = |at: usize| Tile {
            px: &px[at..],
            stride,
            cols: nx,
            rows: ny,
        };
        let plan = Plan::new(nx, ny);
        let t = Tile {
            px: &template,
            stride: tcols,
            cols: tcols,
            rows: th,
        };
        let mut s = Scratch::default();
        plan.fit(&mut s);
        let room = nx * rows.next_multiple_of(8);
        let (mut a, mut b) = (vec![0.0; room], vec![0.0; room]);
        let size = (cols, rows, nx);
        // SAFETY: the features were detected.
        unsafe {
            if avx {
                #[cfg(target_arch = "x86_64")]
                {
                    use super::super::simd::Avx;
                    let spec = plan.spectrum::<Avx>(t, None);
                    plan.correlate::<Avx>(
                        &mut s,
                        &spec,
                        tile(0),
                        tile(nx),
                        3.0,
                        size,
                        &mut a,
                        &mut b,
                    );
                }
            } else {
                let spec = plan.spectrum::<Portable>(t, None);
                plan.correlate::<Portable>(
                    &mut s,
                    &spec,
                    tile(0),
                    tile(nx),
                    3.0,
                    size,
                    &mut a,
                    &mut b,
                );
            }
        }
        let scale = 511.0 * 511.0 * (tw * th) as f64;
        for (out, at) in [(&a, 0), (&b, nx)] {
            for y in (0..rows).step_by(5) {
                for x in (0..cols).step_by(3) {
                    let mut dot = 0f64;
                    for i in 0..tw * th {
                        let (u, v) = (i % tw, i / tw);
                        let p = px[at + (y + v) * stride + x + u] - 3.0;
                        dot += p as f64 * template[v * tcols + u] as f64;
                    }
                    let got = out[y * nx + x] as f64;
                    assert!((got - dot).abs() < scale * 1e-5, "{nx}x{ny} at {x},{y}");
                }
            }
        }
    }

    #[test]
    fn matches_direct_sums() {
        for avx in [false, true] {
            if avx && !has_avx2() {
                continue;
            }
            for (nx, ny, tw, th) in [(8, 8, 3, 5), (64, 32, 20, 9), (32, 128, 32, 40)] {
                check(nx, ny, tw, th, avx);
            }
        }
    }
}
