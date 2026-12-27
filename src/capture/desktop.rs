use base64::Engine;
use image::codecs::jpeg::JpegEncoder;
use image::codecs::png::{CompressionType, FilterType, PngEncoder};
use image::{ExtendedColorType, ImageEncoder, Rgba, RgbaImage};
use serde_json::{Value, json};
use std::sync::Mutex;
use windows::Win32::Foundation::{LPARAM, RECT};
use windows::Win32::Graphics::Gdi::{
    BitBlt, CreateDCW, DeleteDC, EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFO,
    SRCCOPY,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetCursorPos, GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN,
    SM_YVIRTUALSCREEN,
};
use windows::core::BOOL;
use windows::core::w;

use crate::capture::{Bitmap, Canvas, jpeg, resize};

// ---------------------------------------------------------------------------
// View state: maps model image-space coordinates back to physical screen pixels.
// ---------------------------------------------------------------------------
#[derive(Clone, Copy, Debug)]
pub struct ViewState {
    pub offset_x: i32,
    pub offset_y: i32,
    pub scale: f64, // image_px = physical_px * scale
}

impl Default for ViewState {
    fn default() -> Self {
        ViewState {
            offset_x: 0,
            offset_y: 0,
            scale: 1.0,
        }
    }
}

static VIEW: Mutex<ViewState> = Mutex::new(ViewState {
    offset_x: 0,
    offset_y: 0,
    scale: 1.0,
});

pub fn set_view(offset_x: i32, offset_y: i32, scale: f64) {
    let mut v = VIEW.lock().unwrap();
    v.offset_x = offset_x;
    v.offset_y = offset_y;
    v.scale = if scale > 0.0 { scale } else { 1.0 };
}

/// Convert model image-space coords to physical virtual-desktop pixels.
pub fn to_screen(x: i32, y: i32) -> (i32, i32) {
    let v = *VIEW.lock().unwrap();
    let sx = v.offset_x as f64 + x as f64 / v.scale;
    let sy = v.offset_y as f64 + y as f64 / v.scale;
    (sx.round() as i32, sy.round() as i32)
}

/// Convert physical desktop pixels to the image-space coords `to_screen` takes.
pub fn from_screen(x: i32, y: i32) -> (i32, i32) {
    let v = *VIEW.lock().unwrap();
    (
        ((x - v.offset_x) as f64 * v.scale).round() as i32,
        ((y - v.offset_y) as f64 * v.scale).round() as i32,
    )
}

pub fn view() -> ViewState {
    *VIEW.lock().unwrap()
}

// ---------------------------------------------------------------------------
// Monitor enumeration
// ---------------------------------------------------------------------------
pub fn virtual_bounds() -> (i32, i32, i32, i32) {
    unsafe {
        (
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
            GetSystemMetrics(SM_CXVIRTUALSCREEN),
            GetSystemMetrics(SM_CYVIRTUALSCREEN),
        )
    }
}

extern "system" fn mon_enum(hmon: HMONITOR, _hdc: HDC, _rc: *mut RECT, lparam: LPARAM) -> BOOL {
    unsafe {
        let acc = &mut *(lparam.0 as *mut Vec<(i32, i32, i32, i32, bool)>);
        let mut mi = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if GetMonitorInfoW(hmon, &mut mi).as_bool() {
            let r = mi.rcMonitor;
            let primary = (mi.dwFlags & 1) != 0; // MONITORINFOF_PRIMARY
            acc.push((r.left, r.top, r.right - r.left, r.bottom - r.top, primary));
        }
        BOOL(1)
    }
}

pub fn list_monitors() -> Value {
    let acc = monitor_rects();
    let (vx, vy, vw, vh) = virtual_bounds();
    let mons: Vec<Value> = acc
        .iter()
        .enumerate()
        .map(|(i, (x, y, w, h, primary))| {
            json!({ "index": i + 1, "left": x, "top": y, "width": w, "height": h, "primary": primary })
        })
        .collect();
    json!({
        "monitors": mons,
        "virtual_desktop": { "left": vx, "top": vy, "width": vw, "height": vh },
        "note": "index 1 = first monitor; use a monitor index or an absolute [x,y,w,h] region with take_screenshot."
    })
}

fn monitor_rects() -> Vec<(i32, i32, i32, i32, bool)> {
    let mut acc: Vec<(i32, i32, i32, i32, bool)> = Vec::new();
    unsafe {
        let _ = EnumDisplayMonitors(
            None,
            None,
            Some(mon_enum),
            LPARAM(&mut acc as *mut _ as isize),
        );
    }
    acc
}

// ---------------------------------------------------------------------------
// GDI screen capture (whole desktop / monitor / region)
// ---------------------------------------------------------------------------
/// Capture an absolute virtual-desktop rectangle into an RGBA bitmap.
pub fn capture_region(x: i32, y: i32, width: i32, height: i32) -> Result<Bitmap, String> {
    if width <= 0 || height <= 0 {
        return Err("capture region has zero size".into());
    }
    unsafe {
        // A DC over the whole virtual display handles negative/multi-monitor coords.
        let screen_dc = CreateDCW(w!("DISPLAY"), None, None, None);
        if screen_dc.0.is_null() {
            return Err("CreateDCW(DISPLAY) failed".into());
        }
        let result = Canvas::new(screen_dc, width, height).and_then(|canvas| {
            BitBlt(
                canvas.dc,
                0,
                0,
                width,
                height,
                Some(screen_dc),
                x,
                y,
                SRCCOPY,
            )
            .map_err(|e| format!("BitBlt failed: {e}"))?;
            Ok(canvas.into_bitmap(x, y))
        });
        let _ = DeleteDC(screen_dc);
        result
    }
}

pub fn capture_virtual() -> Result<Bitmap, String> {
    let (x, y, w_, h_) = virtual_bounds();
    capture_region(x, y, w_, h_)
}

/// Capture a specific monitor (1-based). 0 or out of range -> primary/virtual.
pub fn capture_monitor(index: usize) -> Result<Bitmap, String> {
    let rects = monitor_rects();
    if index == 0 || index > rects.len() {
        if let Some((x, y, w_, h_, _)) = rects.iter().find(|r| r.4).copied() {
            return capture_region(x, y, w_, h_);
        }
        return capture_virtual();
    }
    let (x, y, w_, h_, _) = rects[index - 1];
    capture_region(x, y, w_, h_)
}

pub fn cursor_pos() -> (i32, i32) {
    let mut pt = windows::Win32::Foundation::POINT::default();
    unsafe {
        let _ = GetCursorPos(&mut pt);
    }
    (pt.x, pt.y)
}

// ---------------------------------------------------------------------------
// Annotation: cursor crosshair, Set-of-Marks, grid (built-in 3x5 digit font)
// ---------------------------------------------------------------------------
const DIGITS: [[u8; 5]; 10] = [
    [0b111, 0b101, 0b101, 0b101, 0b111],
    [0b010, 0b110, 0b010, 0b010, 0b111],
    [0b111, 0b001, 0b111, 0b100, 0b111],
    [0b111, 0b001, 0b111, 0b001, 0b111],
    [0b101, 0b101, 0b111, 0b001, 0b001],
    [0b111, 0b100, 0b111, 0b001, 0b111],
    [0b111, 0b100, 0b111, 0b101, 0b111],
    [0b111, 0b001, 0b010, 0b010, 0b010],
    [0b111, 0b101, 0b111, 0b101, 0b111],
    [0b111, 0b101, 0b111, 0b001, 0b111],
];

fn put(img: &mut RgbaImage, x: i32, y: i32, c: Rgba<u8>) {
    if x >= 0 && y >= 0 && (x as u32) < img.width() && (y as u32) < img.height() {
        img.put_pixel(x as u32, y as u32, c);
    }
}

fn fill_rect(img: &mut RgbaImage, x: i32, y: i32, w: i32, h: i32, c: Rgba<u8>) {
    for yy in y..y + h {
        for xx in x..x + w {
            put(img, xx, yy, c);
        }
    }
}

fn draw_rect_outline(img: &mut RgbaImage, x: i32, y: i32, w: i32, h: i32, c: Rgba<u8>, thick: i32) {
    for t in 0..thick {
        for xx in x..x + w {
            put(img, xx, y + t, c);
            put(img, xx, y + h - 1 - t, c);
        }
        for yy in y..y + h {
            put(img, x + t, yy, c);
            put(img, x + w - 1 - t, yy, c);
        }
    }
}

fn draw_label(img: &mut RgbaImage, x: i32, y: i32, n: i64, scale: i32, fg: Rgba<u8>, bg: Rgba<u8>) {
    let s = n.abs().to_string();
    let digit_w = 3 * scale;
    let gap = scale;
    let text_w = s.len() as i32 * digit_w + (s.len() as i32 - 1).max(0) * gap;
    let text_h = 5 * scale;
    let pad = scale;
    fill_rect(img, x, y, text_w + 2 * pad, text_h + 2 * pad, bg);
    let mut cx = x + pad;
    for ch in s.chars() {
        let d = ch as usize - '0' as usize;
        let glyph = &DIGITS[d];
        for (row, bits) in glyph.iter().enumerate() {
            for col in 0..3i32 {
                if bits & (1 << (2 - col)) != 0 {
                    fill_rect(
                        img,
                        cx + col * scale,
                        y + pad + row as i32 * scale,
                        scale,
                        scale,
                        fg,
                    );
                }
            }
        }
        cx += digit_w + gap;
    }
}

pub fn annotate_cursor(img: &mut RgbaImage, ix: i32, iy: i32) {
    let red = Rgba([255, 0, 0, 255]);
    let r = 10;
    for d in -r..=r {
        put(img, ix + d, iy, red);
        put(img, ix, iy + d, red);
    }
}

type Rect = (i32, i32, i32, i32);

fn overlap(a: Rect, b: Rect) -> i64 {
    let w = (a.0 + a.2).min(b.0 + b.2) - a.0.max(b.0);
    let h = (a.1 + a.3).min(b.1 + b.3) - a.1.max(b.1);
    w.max(0) as i64 * h.max(0) as i64
}

/// Pick the spot next to `mark` where a label hides the least of the other controls.
fn label_spot(mark: Rect, size: (i32, i32), view: Rect, marks: &[Rect], labels: &[Rect]) -> Rect {
    let (x, y, w, h) = mark;
    let (lw, lh) = size;
    let spots = [
        (x, y - lh),
        (x, y + h),
        (x + w, y),
        (x - lw, y),
        (x + w - lw, y - lh),
        (x, y),
    ];
    let clear_of = |spot: Rect| {
        let boxes: i64 = marks
            .iter()
            // A large container is not hidden by a label somewhere inside it.
            .filter(|m| overlap(spot, **m) < (lw * lh) as i64 || m.2 < 3 * lw || m.3 < 3 * lh)
            .map(|m| overlap(spot, *m))
            .sum();
        let texts: i64 = labels.iter().map(|l| overlap(spot, *l)).sum();
        boxes + 4 * texts
    };
    let fit = |v: i32, len: i32, from: i32, max: i32| v.min(from + max - len).max(from);
    spots
        .iter()
        .map(|&(sx, sy)| {
            (
                fit(sx, lw, view.0, view.2),
                fit(sy, lh, view.1, view.3),
                lw,
                lh,
            )
        })
        .min_by_key(|&spot| clear_of(spot))
        .unwrap_or((x, y, lw, lh))
}

/// Set-of-Marks: numbered boxes. Each mark is (index, image x, y, w, h). Labels go beside
/// their box, and boxes of small controls are drawn around them instead of over them.
pub fn annotate_marks(img: &mut RgbaImage, marks: &[(i64, i32, i32, i32, i32)]) {
    const PALETTE: [[u8; 3]; 6] = [
        [255, 64, 64],
        [64, 160, 255],
        [60, 200, 90],
        [230, 160, 30],
        [190, 90, 230],
        [0, 190, 190],
    ];
    let color = |idx: i64| {
        let p = PALETTE[idx.rem_euclid(PALETTE.len() as i64) as usize];
        Rgba([p[0], p[1], p[2], 255])
    };
    let rects: Vec<Rect> = marks
        .iter()
        .map(|&(_, x, y, w, h)| (x, y, w.max(1), h.max(1)))
        .collect();
    for (&(idx, ..), &(x, y, w, h)) in marks.iter().zip(&rects) {
        if w.min(h) < 24 {
            draw_rect_outline(img, x - 1, y - 1, w + 2, h + 2, color(idx), 1);
        } else {
            draw_rect_outline(img, x, y, w, h, color(idx), 2);
        }
    }
    let view = (0, 0, img.width() as i32, img.height() as i32);
    let mut labels: Vec<Rect> = Vec::with_capacity(marks.len());
    for (&(idx, ..), &rect) in marks.iter().zip(&rects) {
        let digits = idx.unsigned_abs().to_string().len() as i32;
        let spot = label_spot(rect, (digits * 8 + 2, 14), view, &rects, &labels);
        draw_label(
            img,
            spot.0,
            spot.1,
            idx,
            2,
            Rgba([0, 0, 0, 255]),
            color(idx),
        );
        labels.push(spot);
    }
}

pub fn annotate_grid(img: &mut RgbaImage, step: i32) {
    let line = Rgba([255, 0, 0, 90]);
    let (w_, h_) = (img.width() as i32, img.height() as i32);
    let mut x = 0;
    while x < w_ {
        for yy in 0..h_ {
            put(img, x, yy, line);
        }
        draw_label(
            img,
            x + 1,
            1,
            x as i64,
            2,
            Rgba([255, 255, 0, 255]),
            Rgba([0, 0, 0, 200]),
        );
        x += step;
    }
    let mut y = 0;
    while y < h_ {
        for xx in 0..w_ {
            put(img, xx, y, line);
        }
        draw_label(
            img,
            1,
            y + 1,
            y as i64,
            2,
            Rgba([255, 255, 0, 255]),
            Rgba([0, 0, 0, 200]),
        );
        y += step;
    }
}

// ---------------------------------------------------------------------------
// Scale + encode
// ---------------------------------------------------------------------------
/// Caps of Claude's standard image tier; anything over either one is shrunk on arrival.
pub const MODEL_MAX_DIM: u32 = 1568;
pub const MODEL_MAX_TOKENS: u32 = 1568;

/// Side of the square patch that Claude counts as one visual token.
const TOKEN_PATCH: u32 = 28;

fn scaled_size(w: u32, h: u32, scale: f64) -> (u32, u32) {
    let side = |v: u32| (v as f64 * scale).round().max(1.0) as u32;
    (side(w), side(h))
}

/// Largest scale (never above 1) at which a `w` x `h` image has no edge over `max_dim` and
/// no more than `max_tokens` visual tokens. An image over a cap is shrunk again on the
/// model's side, which shifts every coordinate it returns. `max_dim` 0 means no edge cap.
pub fn fit_scale(w: u32, h: u32, max_dim: u32, max_tokens: Option<u32>) -> f64 {
    let longest = w.max(h).max(1);
    let fits = |edge: u32| {
        let (nw, nh) = scaled_size(w, h, edge as f64 / longest as f64);
        let tokens = nw.div_ceil(TOKEN_PATCH) as u64 * nh.div_ceil(TOKEN_PATCH) as u64;
        max_tokens.is_none_or(|max| tokens <= max as u64)
    };
    let top = if max_dim == 0 {
        longest
    } else {
        longest.min(max_dim)
    };
    if fits(top) {
        return top as f64 / longest as f64;
    }
    // Tokens never grow while the edge shrinks, so the largest edge that fits can be bisected.
    let (mut good, mut bad) = (1, top);
    while bad - good > 1 {
        let mid = good + (bad - good) / 2;
        if fits(mid) {
            good = mid;
        } else {
            bad = mid;
        }
    }
    good as f64 / longest as f64
}

/// Shrink an image to satisfy both caps of `fit_scale`; returns it with the scale used.
pub fn scale_for_model(img: RgbaImage, max_dim: u32, max_tokens: Option<u32>) -> (RgbaImage, f64) {
    let (w, h) = img.dimensions();
    let scale = fit_scale(w, h, max_dim, max_tokens);
    let (nw, nh) = scaled_size(w, h, scale);
    if (nw, nh) == (w, h) {
        return (img, 1.0);
    }
    (resize::shrink(&img, nw, nh), scale)
}

pub fn scale_to(img: RgbaImage, max_dim: u32) -> (RgbaImage, f64) {
    scale_for_model(img, max_dim, None)
}

fn to_rgb(img: &RgbaImage) -> Vec<u8> {
    let mut rgb = vec![0u8; img.as_raw().len() / 4 * 3];
    for (d, s) in rgb
        .as_chunks_mut::<3>()
        .0
        .iter_mut()
        .zip(img.as_raw().as_chunks::<4>().0.iter())
    {
        d.copy_from_slice(&s[..3]);
    }
    rgb
}

fn encode_png(img: &RgbaImage) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    // On screenshots level 1 with the "up" filter is both faster and smaller than the
    // crate's default pair.
    PngEncoder::new_with_quality(&mut out, CompressionType::Level(1), FilterType::Up)
        .write_image(
            &to_rgb(img),
            img.width(),
            img.height(),
            ExtendedColorType::Rgb8,
        )
        .map_err(|e| format!("png encode failed: {e}"))?;
    Ok(out)
}

fn encode_jpeg(img: &RgbaImage, quality: u8) -> Result<Vec<u8>, String> {
    if let Ok(bytes) = jpeg::encode(img, quality) {
        return Ok(bytes);
    }
    // No COM on this thread, or a side JPEG cannot hold; the crate reports the latter.
    let mut out = Vec::new();
    JpegEncoder::new_with_quality(&mut out, quality)
        .encode(
            &to_rgb(img),
            img.width(),
            img.height(),
            ExtendedColorType::Rgb8,
        )
        .map_err(|e| format!("jpeg encode failed: {e}"))?;
    Ok(out)
}

/// Encode an RGBA image as base64 (no data: prefix) + mime type. Alpha is dropped.
pub fn encode(img: &RgbaImage, fmt: &str, quality: u8) -> Result<(String, String), String> {
    let (bytes, mime) = if fmt.eq_ignore_ascii_case("png") {
        (encode_png(img)?, "image/png")
    } else {
        (encode_jpeg(img, quality)?, "image/jpeg")
    };
    Ok((
        base64::engine::general_purpose::STANDARD.encode(&bytes),
        mime.to_string(),
    ))
}

pub fn bitmap_to_image(bm: &Bitmap) -> Option<RgbaImage> {
    RgbaImage::from_raw(bm.width as u32, bm.height as u32, bm.rgba.clone())
}

/// `bitmap_to_image` without copying the pixels.
pub fn into_image(bm: Bitmap) -> Option<RgbaImage> {
    RgbaImage::from_raw(bm.width as u32, bm.height as u32, bm.rgba)
}

/// Save a captured bitmap to a PNG file on disk.
pub fn save_png(bm: &Bitmap, path: &str) -> Result<(), String> {
    image::save_buffer(
        path,
        &bm.rgba,
        bm.width as u32,
        bm.height as u32,
        ExtendedColorType::Rgba8,
    )
    .map_err(|e| format!("save failed: {e}"))
}

/// A tiny 32x32 grayscale fingerprint of a bitmap, for cheap screen-change diffs.
pub fn signature(bm: &Bitmap) -> Vec<u8> {
    const GRID: u32 = 32;
    let (w, h) = (bm.width.max(0) as usize, bm.height.max(0) as usize);
    if let Some(cells) = resize::thumbnail(&bm.rgba, w, h, GRID as usize) {
        return cells;
    }
    let Some(img) = bitmap_to_image(bm).filter(|i| i.width() > 0 && i.height() > 0) else {
        return Vec::new();
    };
    image::imageops::resize(&img, GRID, GRID, image::imageops::FilterType::Triangle)
        .pixels()
        .map(|p| (p.0[..3].iter().map(|&v| v as u16).sum::<u16>() / 3) as u8)
        .collect()
}

/// Fraction of differing samples between two equal-length signatures (0.0..=1.0).
pub fn signature_diff(a: &[u8], b: &[u8]) -> f64 {
    if a.is_empty() || a.len() != b.len() {
        return 1.0;
    }
    let changed = a
        .iter()
        .zip(b)
        .filter(|(x, y)| (**x as i16 - **y as i16).abs() > 8)
        .count();
    changed as f64 / a.len() as f64
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tokens(w: u32, h: u32) -> u32 {
        w.div_ceil(28) * h.div_ceil(28)
    }

    #[test]
    fn fit_scale_meets_both_caps_and_is_the_largest_that_does() {
        for (w, h, want) in [
            (1920, 1080, (1456, 819)),
            (2560, 1440, (1456, 819)),
            (3840, 2160, (1456, 819)),
            (1080, 1920, (819, 1456)),
            (1456, 819, (1456, 819)),
            (640, 480, (640, 480)),
            (10000, 3, (1568, 1)),
        ] {
            let s = fit_scale(w, h, 1568, Some(1568));
            assert_eq!(scaled_size(w, h, s), want, "{w}x{h}");
        }
        for w in (1..6000).step_by(137) {
            for h in (1..6000).step_by(211) {
                for (dim, cap) in [(1568, 1568), (2576, 4784), (0, 1568), (300, 10)] {
                    let s = fit_scale(w, h, dim, Some(cap));
                    assert!(s > 0.0 && s <= 1.0);
                    let (nw, nh) = scaled_size(w, h, s);
                    assert!(tokens(nw, nh) <= cap && nw <= w && nh <= h);
                    assert!(dim == 0 || nw.max(nh) <= dim);
                    if s < 1.0 {
                        let edge = nw.max(nh) + 1;
                        let (bw, bh) = scaled_size(w, h, edge as f64 / w.max(h) as f64);
                        assert!((dim != 0 && edge > dim) || tokens(bw, bh) > cap);
                    }
                }
            }
        }
    }

    #[test]
    fn scale_for_model_reports_the_scale_of_the_pixels() {
        let (img, s) = scale_for_model(RgbaImage::new(1921, 1003), 1568, Some(1568));
        assert_eq!(img.dimensions(), scaled_size(1921, 1003, s));
        assert!(tokens(img.width(), img.height()) <= 1568);
        let (img, s) = scale_for_model(RgbaImage::new(300, 200), 1568, Some(1568));
        assert_eq!((img.dimensions(), s), ((300, 200), 1.0));
    }

    #[test]
    fn encoded_images_decode_to_the_same_picture() {
        use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx};
        let img = RgbaImage::from_fn(61, 37, |x, y| Rgba([x as u8 * 4, y as u8 * 6, 99, 255]));
        unsafe {
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        }
        assert!(jpeg::encode(&img, 82).is_ok());
        for (fmt, mime, slack) in [("PNG", "image/png", 0), ("jpeg", "image/jpeg", 12)] {
            let (b64, got) = encode(&img, fmt, 90).unwrap();
            assert_eq!(got, mime);
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(b64)
                .unwrap();
            let back = image::load_from_memory(&bytes).unwrap().to_rgba8();
            assert_eq!(back.dimensions(), (61, 37));
            for (a, b) in img.as_raw().iter().zip(back.as_raw()) {
                assert!(a.abs_diff(*b) <= slack);
            }
        }
    }

    fn grey(w: i32, h: i32) -> Bitmap {
        Bitmap {
            rgba: vec![200; (w * h * 4) as usize],
            width: w,
            height: h,
            origin_x: 0,
            origin_y: 0,
        }
    }

    #[test]
    fn signature_sees_a_dialog_but_not_a_caret() {
        let base = grey(1280, 720);
        let with = |x: usize, y: usize, w: usize, h: usize| {
            let mut bm = grey(1280, 720);
            for r in y..y + h {
                bm.rgba[(r * 1280 + x) * 4..(r * 1280 + x + w) * 4].fill(20);
            }
            signature_diff(&signature(&base), &signature(&bm))
        };
        assert_eq!(with(0, 0, 0, 0), 0.0);
        assert!(with(600, 300, 2, 18) < 0.01);
        assert!(with(400, 250, 320, 180) >= 0.01);
        assert_eq!(signature(&grey(9, 5)), vec![200; 1024]);
        assert!(signature(&grey(0, 5)).is_empty());
    }

    #[test]
    fn labels_do_not_cover_small_controls() {
        let mut marks = Vec::new();
        for i in 0..24 {
            let (col, row) = (i % 6, i / 6);
            marks.push((i as i64 + 100, 60 + col * 70, 60 + row * 40, 16, 16));
        }
        marks.push((7, 0, 0, 500, 300));
        let bg = Rgba([255, 255, 255, 255]);
        let mut img = RgbaImage::from_pixel(500, 300, bg);
        annotate_marks(&mut img, &marks);
        for &(_, x, y, w, h) in &marks[..24] {
            for yy in y..y + h {
                for xx in x..x + w {
                    assert_eq!(*img.get_pixel(xx as u32, yy as u32), bg);
                }
            }
        }
        // Marks at or past the edge must not panic.
        annotate_marks(
            &mut img,
            &[(1, -5, -5, 3, 3), (2, 498, 299, 90, 90), (-3, 0, 0, 0, 0)],
        );
    }
}
