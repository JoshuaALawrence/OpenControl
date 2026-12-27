use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use windows::Graphics::Imaging::{BitmapPixelFormat, SoftwareBitmap};
use windows::Media::Ocr::{OcrEngine, OcrResult};
use windows::Security::Cryptography::CryptographicBuffer;
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};

use super::pool;
use crate::capture::Bitmap;

/// Doubling lets the engine read 10-12 px UI text it otherwise garbles. Read in parallel
/// bands, captures up to this many pixels take no longer than one plain pass did.
const UPSCALE_MAX_PIXELS: usize = 1920 * 1200;
/// The engine is single-threaded, so tall captures are read as horizontal bands at once.
const MAX_BANDS: usize = 16;
const MIN_BAND_HEIGHT: usize = 64;
/// Overlap of neighbouring tiles: a text line, or a long word, always fits in one of them.
const OVERLAP_Y: usize = 80;
const OVERLAP_X: usize = 400;
/// Tiles read this recently are not read again while their pixels stay the same.
const KEEP: Duration = Duration::from_secs(60);
const KEEP_BYTES: usize = 16 << 20;

/// Recognize text in an already-captured bitmap. `origin_x/origin_y` of the
/// bitmap map word boxes back to absolute screen coordinates. Each word carries the
/// index of its entry in `lines`.
pub fn recognize_bitmap(bm: Bitmap) -> Result<Value, String> {
    if bm.width <= 0 || bm.height <= 0 {
        return Err("empty image for OCR".into());
    }
    let max = OcrEngine::MaxImageDimension().unwrap_or(2600) as usize;
    let threads = std::thread::available_parallelism().map_or(1, |n| n.get());
    recognize_with(&bm, max, threads.min(MAX_BANDS), &SEEN, run_engine)
}

/// Grayscale 8-bit pixels: a quarter of the data of BGRA, same accuracy, less time.
struct Plane {
    px: Vec<u8>,
    w: usize,
    h: usize,
}

impl Plane {
    fn cut(bm: &Bitmap, x: &Tile, y: &Tile) -> Plane {
        let width = bm.width as usize;
        let (w, h) = (x.end - x.start, y.end - y.start);
        let mut px = vec![0; w * h];
        for (r, out) in (y.start..y.end).zip(px.chunks_exact_mut(w)) {
            let (row, _) = bm.rgba[(r * width + x.start) * 4..(r * width + x.end) * 4].as_chunks();
            for (out, [r, g, b, _]) in out.iter_mut().zip(row) {
                let sum = 77 * u16::from(*r) + 150 * u16::from(*g) + 29 * u16::from(*b);
                *out = (sum >> 8) as u8;
            }
        }
        Plane { px, w, h }
    }

    /// Catmull-Rom enlargement by exactly two.
    fn doubled(&self) -> Plane {
        let (w, h) = (self.w, self.h);
        let mut wide = Vec::with_capacity(w * 2 * h);
        for row in self.px.chunks_exact(w) {
            for i in 0..w * 2 {
                wide.push(cubic_half(i, w, |k| row[k]));
            }
        }
        let mut px = Vec::with_capacity(w * 2 * h * 2);
        for i in 0..h * 2 {
            for x in 0..w * 2 {
                px.push(cubic_half(i, h, |k| wide[k * w * 2 + x]));
            }
        }
        Plane {
            px,
            w: w * 2,
            h: h * 2,
        }
    }
}

fn cubic_half(i: usize, len: usize, at: impl Fn(usize) -> u8) -> u8 {
    let near = i / 2;
    let step = |d: isize| {
        let d = if i.is_multiple_of(2) { -d } else { d };
        at((near as isize + d).clamp(0, len as isize - 1) as usize) as i32
    };
    let v = 111 * step(0) + 29 * step(1) - 9 * step(-1) - 3 * step(2);
    ((v + 64) >> 7).clamp(0, 255) as u8
}

/// A slice of one axis. Text is kept only by the tile whose `own` range has its centre.
#[derive(Debug, PartialEq)]
struct Tile {
    start: usize,
    end: usize,
    own: std::ops::Range<usize>,
}

impl Tile {
    /// The two engine runs may place the same word a pixel apart, so both tiles accept a
    /// small margin and `recognize_with` drops the duplicate.
    fn owns(&self, centre: f32) -> bool {
        const MARGIN: f32 = 2.0;
        centre >= self.own.start as f32 - MARGIN && centre < self.own.end as f32 + MARGIN
    }
}

fn tiles(len: usize, max: usize, wanted: usize, overlap: usize) -> Vec<Tile> {
    let overlap = overlap.min(max / 4);
    let needed = if len > max {
        (len - overlap).div_ceil(max - overlap)
    } else {
        1
    };
    let count = needed.max(wanted);
    if count == 1 {
        return vec![Tile {
            start: 0,
            end: len,
            own: 0..len,
        }];
    }
    let step = (len - overlap).div_ceil(count);
    let own_start = |i: usize| match i {
        0 => 0,
        i if i == count => len,
        i => i * step + overlap / 2,
    };
    (0..count)
        .map(|i| {
            let start = i * step;
            Tile {
                start,
                end: (start + step + overlap).min(len),
                own: own_start(i)..own_start(i + 1),
            }
        })
        .collect()
}

#[derive(Clone)]
struct Word {
    text: String,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
}

type Lines = Vec<Vec<Word>>;

struct Read {
    double: bool,
    plane: Arc<Plane>,
    lines: Lines,
    used: Instant,
}

/// Tiles that were read before, newest last.
#[derive(Default)]
struct Seen(Mutex<Vec<Read>>);

static SEEN: LazyLock<Seen> = LazyLock::new(Default::default);

impl Seen {
    fn all(&self) -> MutexGuard<'_, Vec<Read>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn find(&self, plane: &Plane, double: bool) -> Option<Lines> {
        // Compared without the lock, as several tiles are looked up at once.
        let alike: Vec<Arc<Plane>> = self
            .all()
            .iter()
            .filter(|r| r.double == double && (r.plane.w, r.plane.h) == (plane.w, plane.h))
            .map(|r| r.plane.clone())
            .collect();
        let same = alike.iter().find(|p| p.px == plane.px)?;
        let mut all = self.all();
        let i = all.iter().position(|r| Arc::ptr_eq(&r.plane, same))?;
        let mut hit = all.remove(i);
        hit.used = Instant::now();
        let lines = hit.lines.clone();
        all.push(hit);
        Some(lines)
    }

    fn keep(&self, plane: Plane, double: bool, lines: Lines) {
        self.all().push(Read {
            double,
            plane: Arc::new(plane),
            lines,
            used: Instant::now(),
        });
        self.drop_old(KEEP);
    }

    /// Returns whether nothing is left.
    fn drop_old(&self, limit: Duration) -> bool {
        let mut all = self.all();
        let mut room = KEEP_BYTES;
        let mut fits = |r: &Read| {
            let bytes = r.plane.px.len();
            let fits = r.used.elapsed() < limit && bytes <= room;
            room = room.saturating_sub(bytes);
            fits
        };
        let kept = all.iter().rev().take_while(|r| fits(r)).count();
        let old = all.len() - kept;
        all.drain(..old);
        all.is_empty()
    }
}

/// Forget the text of tiles not seen for a while; returns whether nothing is left.
pub fn release() -> bool {
    SEEN.drop_old(KEEP)
}

/// Read one tile and map its words back to bitmap pixels.
fn read_tile(
    bm: &Bitmap,
    tx: &Tile,
    ty: &Tile,
    double: bool,
    seen: &Seen,
    engine: impl Fn(&[u8], usize, usize) -> Result<Lines, String>,
) -> Result<Lines, String> {
    let part = Plane::cut(bm, tx, ty);
    let scale = if double { 0.5 } else { 1.0 };
    let mut lines = match seen.find(&part, double) {
        Some(lines) => lines,
        None => {
            let large = double.then(|| part.doubled());
            let input = large.as_ref().unwrap_or(&part);
            let lines = engine(&input.px, input.w, input.h)?;
            seen.keep(part, double, lines.clone());
            lines
        }
    };
    for line in &mut lines {
        for word in line.iter_mut() {
            word.x = word.x * scale + tx.start as f32;
            word.y = word.y * scale + ty.start as f32;
            word.w *= scale;
            word.h *= scale;
        }
        let top = line.iter().map(|w| w.y).fold(f32::MAX, f32::min);
        let bottom = line.iter().map(|w| w.y + w.h).fold(0.0, f32::max);
        if !ty.owns((top + bottom) / 2.0) {
            line.clear();
        }
        line.retain(|w| tx.owns(w.x + w.w / 2.0));
    }
    lines.retain(|line| !line.is_empty());
    Ok(lines)
}

fn recognize_with(
    bm: &Bitmap,
    max: usize,
    threads: usize,
    seen: &Seen,
    engine: impl Fn(&[u8], usize, usize) -> Result<Lines, String> + Sync,
) -> Result<Value, String> {
    let (w, h) = (bm.width as usize, bm.height as usize);
    if bm.rgba.len() < w * h * 4 {
        return Err("captured pixels are incomplete".into());
    }
    let double = w * h <= UPSCALE_MAX_PIXELS && w.max(h) * 2 <= max;
    let wanted = (h / MIN_BAND_HEIGHT).clamp(1, threads.max(1));
    let rows = tiles(h, max, wanted, OVERLAP_Y);
    let cols = tiles(w, max, 1, OVERLAP_X);
    let jobs: Vec<(&Tile, &Tile)> = rows
        .iter()
        .flat_map(|ty| cols.iter().map(move |tx| (tx, ty)))
        .collect();

    let next = AtomicUsize::new(0);
    let results: Vec<OnceLock<Result<Lines, String>>> =
        jobs.iter().map(|_| OnceLock::new()).collect();
    // On the pool's threads only: blocking on the engine would deadlock an STA thread.
    pool::run(threads.min(jobs.len()), false, &|| {
        loop {
            let i = next.fetch_add(1, Ordering::Relaxed);
            let Some((tx, ty)) = jobs.get(i) else { return };
            let _ = results[i].set(read_tile(bm, tx, ty, double, seen, &engine));
        }
    })?;

    let mut lines: Lines = Vec::new();
    let mut places: HashMap<String, Vec<(f32, f32)>> = HashMap::new();
    for result in results {
        let result = result.into_inner();
        for mut line in result.unwrap_or_else(|| Err("a part was not read".into()))? {
            if jobs.len() > 1 {
                // Neighbouring tiles may both have read it.
                line.retain(|w| {
                    !places.get(&w.text).is_some_and(|p| {
                        p.iter()
                            .any(|p| (p.0 - w.x).abs() < 4.0 && (p.1 - w.y).abs() < 4.0)
                    })
                });
                for w in &line {
                    places.entry(w.text.clone()).or_default().push((w.x, w.y));
                }
            }
            if !line.is_empty() {
                lines.push(line);
            }
        }
    }

    let mut lines_out: Vec<String> = Vec::new();
    let mut words_out: Vec<Value> = Vec::new();
    for line in &lines {
        for word in line {
            let mut entry = word_json(
                &word.text,
                bm.origin_x + word.x.round() as i32,
                bm.origin_y + word.y.round() as i32,
                word.w.round() as i32,
                word.h.round() as i32,
            );
            entry["line"] = json!(lines_out.len());
            words_out.push(entry);
        }
        let texts: Vec<&str> = line.iter().map(|w| w.text.as_str()).collect();
        lines_out.push(texts.join(" "));
    }
    Ok(json!({
        "text": lines_out.join(" "),
        "lines": lines_out,
        "words": words_out,
        "origin": { "x": bm.origin_x, "y": bm.origin_y },
    }))
}

fn word_json(text: &str, x: i32, y: i32, w: i32, h: i32) -> Value {
    json!({
        "text": text,
        "x": x, "y": y, "width": w, "height": h,
        "center": { "x": x + w / 2, "y": y + h / 2 }
    })
}

fn run_engine(gray: &[u8], w: usize, h: usize) -> Result<Lines, String> {
    thread_local! {
        // One engine refuses overlapping calls, and creating one takes a while.
        static ENGINE: RefCell<Option<OcrEngine>> = const { RefCell::new(None) };
    }
    let engine = match ENGINE.with_borrow(Clone::clone) {
        Some(engine) => engine,
        None => {
            unsafe {
                let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            }
            let new = OcrEngine::TryCreateFromUserProfileLanguages()
                .map_err(|e| format!("OCR engine unavailable: {e}"))?;
            ENGINE.set(Some(new.clone()));
            new
        }
    };
    let buffer = CryptographicBuffer::CreateFromByteArray(gray)
        .map_err(|e| format!("CreateFromByteArray failed: {e}"))?;
    let bitmap =
        SoftwareBitmap::CreateCopyFromBuffer(&buffer, BitmapPixelFormat::Gray8, w as i32, h as i32)
            .map_err(|e| format!("CreateCopyFromBuffer failed: {e}"))?;
    let result = engine
        .RecognizeAsync(&bitmap)
        .map_err(|e| format!("RecognizeAsync failed: {e}"))?
        .join()
        .map_err(|e| format!("OCR await failed: {e}"))?;
    read_lines(&result).map_err(|e| format!("reading the OCR result failed: {e}"))
}

fn read_lines(result: &OcrResult) -> windows::core::Result<Lines> {
    let mut out = Vec::new();
    for line in result.Lines()? {
        let mut words = Vec::new();
        for word in line.Words()? {
            let r = word.BoundingRect()?;
            words.push(Word {
                text: word.Text()?.to_string_lossy(),
                x: r.X,
                y: r.Y,
                w: r.Width,
                h: r.Height,
            });
        }
        out.push(words);
    }
    Ok(out)
}

/// Find text in the result of `recognize_bitmap`, across the words of one line. Case and
/// the amount of whitespace do not matter. Each match has the fields of a word entry and
/// covers just the matched words. Matches that start and end on word borders come first.
pub fn find_phrase(ocr_json: &Value, needle: &str) -> Vec<Value> {
    let words = ocr_json["words"].as_array().map_or(&[][..], |w| w);
    let spaced = needle
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase();
    if spaced.is_empty() {
        return Vec::new();
    }
    let found = search_lines(words, &spaced, true);
    if !found.is_empty() {
        return found;
    }
    // The engine splits Chinese and Japanese into single characters and sometimes
    // misjudges a narrow gap, so try again with spaces ignored on both sides.
    search_lines(words, &spaced.replace(' ', ""), false)
}

fn search_lines(words: &[Value], needle: &str, spaces: bool) -> Vec<Value> {
    let needle: Vec<char> = needle.chars().collect();
    let (mut exact, mut partial) = (Vec::new(), Vec::new());
    let same_line = |a: &Value, b: &Value| a["line"].is_u64() && a["line"] == b["line"];
    for line in words.chunk_by(same_line) {
        // Every character of the line with the index of its word; None is a space.
        let mut chars: Vec<(char, Option<usize>)> = Vec::new();
        for (i, word) in line.iter().enumerate() {
            if spaces && i > 0 {
                chars.push((' ', None));
            }
            let text = word["text"].as_str().unwrap_or_default();
            chars.extend(
                text.chars()
                    .flat_map(char::to_lowercase)
                    .map(|c| (c, Some(i))),
            );
        }
        let mut at = 0;
        while at + needle.len() <= chars.len() {
            let end = at + needle.len();
            if !chars[at..end].iter().map(|c| &c.0).eq(&needle) {
                at += 1;
                continue;
            }
            let (Some(first), Some(last)) = (chars[at].1, chars[end - 1].1) else {
                at += 1;
                continue;
            };
            let whole = (at == 0 || chars[at - 1].1 != Some(first))
                && chars.get(end).is_none_or(|c| c.1 != Some(last));
            let hit = union(&line[first..=last]);
            if whole {
                exact.push(hit);
            } else if partial.last() != Some(&hit) {
                partial.push(hit);
            }
            at = end;
        }
    }
    exact.append(&mut partial);
    exact
}

fn union(words: &[Value]) -> Value {
    let int = |w: &Value, key: &str| w[key].as_i64().unwrap_or(0) as i32;
    let text: Vec<&str> = words.iter().filter_map(|w| w["text"].as_str()).collect();
    let left = words.iter().map(|w| int(w, "x")).min().unwrap_or(0);
    let top = words.iter().map(|w| int(w, "y")).min().unwrap_or(0);
    let right = words.iter().map(|w| int(w, "x") + int(w, "width")).max();
    let bottom = words.iter().map(|w| int(w, "y") + int(w, "height")).max();
    word_json(
        &text.join(" "),
        left,
        top,
        right.unwrap_or(left) - left,
        bottom.unwrap_or(top) - top,
    )
}

/// List installed OCR recognizer languages (BCP-47 tags), best effort.
pub fn available_languages() -> Vec<String> {
    let handle = std::thread::spawn(|| -> Vec<String> {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        }
        let mut out = Vec::new();
        if let Ok(langs) = OcrEngine::AvailableRecognizerLanguages() {
            for lang in langs {
                if let Ok(tag) = lang.LanguageTag() {
                    out.push(tag.to_string_lossy());
                }
            }
        }
        out
    });
    handle.join().unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn page(lines: &[&[(&str, i32, i32, i32)]]) -> Value {
        let mut words = Vec::new();
        for (n, line) in lines.iter().enumerate() {
            for &(text, x, y, w) in *line {
                let mut e = word_json(text, x, y, w, 12);
                e["line"] = json!(n);
                words.push(e);
            }
        }
        json!({ "words": words })
    }

    #[test]
    fn phrase_spans_words_and_covers_only_them() {
        let p = page(&[
            &[
                ("File", 0, 10, 20),
                ("Save", 30, 10, 28),
                ("as", 62, 13, 12),
            ],
            &[("Saved", -5, 40, 30), ("assets", 30, 40, 40)],
        ]);
        let got = find_phrase(&p, "  save   AS ");
        assert_eq!(
            got,
            [
                json!({ "text": "Save as", "x": 30, "y": 10, "width": 44, "height": 15,
                     "center": { "x": 52, "y": 17 } })
            ]
        );
    }

    #[test]
    fn exact_words_rank_before_parts_of_words() {
        let p = page(&[
            &[("Unsaved", 0, 0, 50), ("Save...", 60, 0, 40)],
            &[("SAVE", 0, 30, 30), ("as", 40, 30, 10)],
        ]);
        let texts: Vec<_> = find_phrase(&p, "save")
            .iter()
            .map(|m| m["text"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(texts, ["SAVE", "Unsaved", "Save..."]);
        assert_eq!(find_phrase(&p, "aved sa")[0]["text"], "Unsaved Save...");
        assert!(find_phrase(&p, "save... save").is_empty());
        assert!(find_phrase(&p, " ").is_empty());
    }

    #[test]
    fn spacing_differences_are_a_fallback() {
        let p = page(&[&[("保", 0, 0, 12), ("存", 12, 0, 12), ("SaveAs", 40, 0, 40)]]);
        assert_eq!(find_phrase(&p, "保存")[0]["width"], 24);
        assert_eq!(find_phrase(&p, "save as")[0]["text"], "SaveAs");
    }

    #[test]
    fn tiles_cover_everything_once() {
        assert_eq!(tiles(100, 100, 1, 400).len(), 1);
        for (len, max, wanted) in [
            (11520, 10000, 1),
            (30000, 10000, 4),
            (101, 100, 1),
            (1001, 100, 1),
            (1080, 10000, 4),
        ] {
            let t = tiles(len, max, wanted, 80);
            assert!(t.len() >= wanted);
            assert_eq!((t[0].own.start, t[t.len() - 1].own.end), (0, len));
            for pair in t.windows(2) {
                assert_eq!(pair[0].own.end, pair[1].own.start);
            }
            for t in &t {
                assert!(t.end - t.start <= max && t.end <= len);
                assert!(t.start <= t.own.start && t.own.end <= t.end);
                assert!(t.own.start < t.own.end);
            }
        }
    }

    /// Reports every 10x10 black square in the tile as a word named after its size.
    fn square_finder(px: &[u8], w: usize, h: usize) -> Result<Lines, String> {
        let dark = |x: usize, y: usize| px[y * w + x] < 128;
        let mut out = Vec::new();
        for y in 0..h {
            for x in 0..w {
                if dark(x, y) && (x == 0 || !dark(x - 1, y)) && (y == 0 || !dark(x, y - 1)) {
                    let right = (x..w).take_while(|&i| dark(i, y)).count();
                    let down = (y..h).take_while(|&i| dark(x, i)).count();
                    out.push(vec![Word {
                        text: format!("{right}x{down}"),
                        x: x as f32,
                        y: y as f32,
                        w: right as f32,
                        h: down as f32,
                    }]);
                }
            }
        }
        Ok(out)
    }

    fn check_tiling(w: usize, h: usize, text: &str) {
        let mut bm = Bitmap {
            rgba: vec![255; w * h * 4],
            width: w as i32,
            height: h as i32,
            origin_x: -50,
            origin_y: 7,
        };
        let mut spots = Vec::new();
        for y in (3..h - 10).step_by(29) {
            for x in (5..w - 10).step_by(37) {
                spots.push((x as i64 - 50, y as i64 + 7));
                for r in y..y + 10 {
                    bm.rgba[(r * w + x) * 4..(r * w + x + 10) * 4].fill(0);
                }
            }
        }
        spots.sort_unstable();
        for (max, threads) in [(10000, 1), (10000, 4), (500, 3), (900, 2)] {
            let got = recognize_with(&bm, max, threads, &Seen::default(), square_finder).unwrap();
            let mut seen: Vec<_> = got["words"]
                .as_array()
                .unwrap()
                .iter()
                .map(|w| {
                    if max == 10000 {
                        assert_eq!(w["text"], text);
                    }
                    (w["x"].as_i64().unwrap(), w["y"].as_i64().unwrap())
                })
                .collect();
            seen.sort_unstable();
            assert_eq!(seen, spots, "{w}x{h} max {max} threads {threads}");
        }
    }

    #[test]
    fn tiled_captures_report_each_word_once_and_in_place() {
        check_tiling(2100, 1200, "10x10");
        check_tiling(1100, 1000, "20x20");
    }

    #[test]
    fn small_captures_are_doubled_and_mapped_back() {
        let mut bm = Bitmap {
            rgba: vec![255; 100 * 60 * 4],
            width: 100,
            height: 60,
            origin_x: 1000,
            origin_y: 0,
        };
        for r in 20..30 {
            bm.rgba[(r * 100 + 40) * 4..(r * 100 + 50) * 4].fill(0);
        }
        let got = recognize_with(&bm, 10000, 4, &Seen::default(), square_finder).unwrap();
        let word = &got["words"][0];
        assert_eq!(word["text"], "20x20");
        assert_eq!((&word["x"], &word["y"]), (&json!(1040), &json!(20)));
        assert_eq!((&word["width"], &word["line"]), (&json!(10), &json!(0)));
    }

    #[test]
    fn only_changed_parts_are_read_again() {
        let (seen, runs) = (Seen::default(), AtomicUsize::new(0));
        let mut bm = Bitmap {
            rgba: vec![255; 400 * 960 * 4],
            width: 400,
            height: 960,
            origin_x: 0,
            origin_y: 0,
        };
        let read = |bm: &Bitmap| {
            runs.store(0, Ordering::Relaxed);
            let out = recognize_with(bm, 10000, 4, &seen, |_, _, _| {
                runs.fetch_add(1, Ordering::Relaxed);
                Ok(vec![])
            });
            assert!(out.is_ok());
            runs.load(Ordering::Relaxed)
        };
        // The two middle bands look the same, and may both start before one is done.
        assert!(read(&bm) >= 1);
        assert_eq!(read(&bm), 0);
        bm.rgba[20 * 400 * 4] = 0;
        assert_eq!(read(&bm), 1);
        assert_eq!(read(&bm), 0);
        assert!(!seen.drop_old(KEEP));
        assert!(seen.drop_old(Duration::ZERO));
        assert!(read(&bm) >= 1);
    }

    #[test]
    fn doubling_keeps_flat_areas_and_edges_in_place() {
        let p = Plane {
            px: vec![10, 10, 200, 200, 10, 10, 200, 200],
            w: 4,
            h: 2,
        };
        let d = p.doubled();
        assert_eq!((d.w, d.h, d.px.len()), (8, 4, 32));
        assert!(d.px[3] < 105 && d.px[4] > 105);
        assert!(
            d.px[..8]
                .windows(2)
                .all(|w| w[0] <= w[1].saturating_add(16))
        );
    }
}
