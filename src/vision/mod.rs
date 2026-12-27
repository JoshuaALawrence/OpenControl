mod coarse;
mod fft;
mod ncc;
pub mod ocr;
mod pool;
mod simd;

use crate::capture::Bitmap;
use image::RgbaImage;
use ncc::{Gray, Scene};
use serde_json::{Value, json};

const MAX_MATCHES: usize = 50;

/// Locate a template image inside a captured region via normalized cross-correlation on
/// grayscale. Coordinates in matches are absolute screen pixels (region origin + offset).
/// Without `all_matches` the single best position in the whole region is returned.
pub fn find_image(
    haystack: &Bitmap,
    template_path: &str,
    threshold: f32,
    all_matches: bool,
) -> Result<Value, String> {
    let tmpl = image::open(template_path)
        .map_err(|e| format!("failed to open template '{template_path}': {e}"))?
        .to_rgba8();
    find_template(haystack, &tmpl, threshold, all_matches)
}

/// `find_image` for a template that is already decoded.
pub fn find_template(
    haystack: &Bitmap,
    template: &RgbaImage,
    threshold: f32,
    all_matches: bool,
) -> Result<Value, String> {
    let scene = Scene::new(
        &haystack.rgba,
        haystack.width.max(0) as usize,
        haystack.height.max(0) as usize,
    )
    .ok_or("failed to wrap captured pixels")?;
    let (tw, th) = template.dimensions();
    let tmpl = Gray::from_rgba(template.as_raw(), tw as usize, th as usize)
        .ok_or("template image is empty")?;
    if tmpl.w > scene.w || tmpl.h > scene.h {
        return Err("template is larger than the search region".into());
    }
    if tmpl.is_flat() {
        return Ok(json!({
            "found": false, "matches": [],
            "note": "the template is one flat colour, so it matches nothing; crop it to include an edge, icon or text"
        }));
    }

    let mut hits = ncc::search(scene, &tmpl, threshold as f64, !all_matches);
    if all_matches {
        hits = ncc::suppress(&hits, tw, th, MAX_MATCHES);
    }
    let out: Vec<Value> = hits
        .iter()
        .map(|h| {
            let sx = haystack.origin_x + h.x as i32;
            let sy = haystack.origin_y + h.y as i32;
            json!({
                "score": (h.score * 1000.0).round() / 1000.0,
                "x": sx, "y": sy,
                "width": tw, "height": th,
                "center": { "x": sx + tw as i32 / 2, "y": sy + th as i32 / 2 }
            })
        })
        .collect();
    Ok(json!({ "found": !out.is_empty(), "matches": out }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::Rgba;

    fn screen(w: u32, h: u32, origin: (i32, i32), icons: &[(u32, u32, u8)]) -> Bitmap {
        let mut img = RgbaImage::from_pixel(w, h, Rgba([230, 230, 230, 255]));
        for &(x, y, damage) in icons {
            image::imageops::replace(&mut img, &icon(damage), x as i64, y as i64);
        }
        Bitmap {
            rgba: img.into_raw(),
            width: w as i32,
            height: h as i32,
            origin_x: origin.0,
            origin_y: origin.1,
        }
    }

    /// A ring with a diagonal; `damage` rows are blanked to make a worse copy.
    fn icon(damage: u8) -> RgbaImage {
        RgbaImage::from_fn(24, 20, |x, y| {
            let r = (x as i32 - 12).pow(2) + (y as i32 - 10).pow(2);
            let ink = (36..=81).contains(&r) || x == y;
            Rgba(if ink && y >= damage as u32 {
                [20, 60, 160, 255]
            } else {
                [230, 230, 230, 255]
            })
        })
    }

    fn spots(v: &Value) -> Vec<(i64, i64)> {
        v["matches"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| (m["x"].as_i64().unwrap(), m["y"].as_i64().unwrap()))
            .collect()
    }

    #[test]
    fn best_match_wins_over_an_earlier_weaker_one() {
        let bm = screen(400, 300, (0, 0), &[(30, 20, 4), (301, 207, 0)]);
        let v = find_template(&bm, &icon(0), 0.8, false).unwrap();
        assert_eq!(spots(&v), [(301, 207)]);
        assert_eq!(v["found"], true);
        let m = &v["matches"][0];
        assert_eq!(m["score"], 1.0);
        assert_eq!((&m["width"], &m["height"]), (&json!(24), &json!(20)));
        assert_eq!(m["center"], json!({ "x": 313, "y": 217 }));
    }

    #[test]
    fn all_matches_reports_each_copy_once() {
        let bm = screen(
            400,
            300,
            (-1920, -40),
            &[(30, 20, 2), (301, 207, 0), (54, 20, 0)],
        );
        let v = find_template(&bm, &icon(0), 0.7, true).unwrap();
        let mut got = spots(&v);
        assert_eq!(got[0], (54 - 1920, 20 - 40));
        assert_eq!(got[2], (30 - 1920, 20 - 40));
        got.sort_unstable();
        assert_eq!(got, [(-1890, -20), (-1866, -20), (-1619, 167)]);
    }

    #[test]
    fn absent_and_flat_templates_are_not_found() {
        let bm = screen(400, 300, (0, 0), &[]);
        let v = find_template(&bm, &icon(0), 0.8, false).unwrap();
        assert_eq!(v, json!({ "found": false, "matches": [] }));
        let bm = screen(400, 300, (0, 0), &[(9, 9, 0)]);
        let flat = RgbaImage::from_pixel(20, 20, Rgba([230, 230, 230, 255]));
        for all in [false, true] {
            let v = find_template(&bm, &flat, 0.1, all).unwrap();
            assert_eq!(v["found"], false);
        }
    }

    #[test]
    fn template_the_size_of_the_region_or_larger() {
        let bm = screen(24, 20, (5, 6), &[(0, 0, 0)]);
        let v = find_template(&bm, &icon(0), 1.0, false).unwrap();
        assert_eq!(spots(&v), [(5, 6)]);
        let small = screen(23, 20, (0, 0), &[]);
        assert!(find_template(&small, &icon(0), 0.9, false).is_err());
    }
}
