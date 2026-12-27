pub mod desktop;
mod jpeg;
pub mod redact;
mod resize;
pub mod wgc;

use windows::Win32::Foundation::{ERROR_ACCESS_DENIED, GetLastError, HWND, LPARAM, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS, DeleteDC,
    DeleteObject, GdiFlush, HBITMAP, HDC, HGDIOBJ, SelectObject,
};
use windows::Win32::Storage::Xps::{PRINT_WINDOW_FLAGS, PrintWindow};
use windows::Win32::UI::WindowsAndMessaging::{
    IsHungAppWindow, SMTO_ABORTIFHUNG, SendMessageTimeoutW, WM_NULL,
};

use crate::winutil;

/// A captured image in RGBA8 with its physical screen origin.
#[derive(Clone)]
pub struct Bitmap {
    pub rgba: Vec<u8>,
    pub width: i32,
    pub height: i32,
    pub origin_x: i32,
    pub origin_y: i32,
}

const PW_RENDERFULLCONTENT: u32 = 0x00000002;

/// Capture a window, preferring the best available backend.
///
/// Windows.Graphics.Capture handles UWP / DirectComposition / occluded windows;
/// GDI `PrintWindow` is the fallback for older OSes or when WGC is unavailable.
pub fn capture_window(hwnd: HWND) -> Result<Bitmap, String> {
    match self::wgc::capture_window_wgc(hwnd) {
        Ok(bm) => Ok(bm),
        Err(e) => {
            eprintln!("opencontrol: WGC capture failed ({e}); falling back to GDI");
            capture_window_gdi(hwnd)
        }
    }
}

/// Capture a window's pixels via `PrintWindow`.
pub fn capture_window_gdi(hwnd: HWND) -> Result<Bitmap, String> {
    let (left, top, right, bottom) = winutil::window_rect(hwnd).ok_or("window has no rect")?;
    let width = right - left;
    let height = bottom - top;
    if width <= 0 || height <= 0 {
        return Err("window has zero size".into());
    }

    check_responsive(hwnd)?;

    let canvas = Canvas::new(HDC::default(), width, height)?;
    // PW_RENDERFULLCONTENT renders DirectComposition surfaces (browsers etc.).
    let drawn = [PW_RENDERFULLCONTENT, 0]
        .into_iter()
        .any(|flags| unsafe { PrintWindow(hwnd, canvas.dc, PRINT_WINDOW_FLAGS(flags)) }.as_bool());
    if !drawn {
        return Err("PrintWindow failed".into());
    }
    Ok(canvas.into_bitmap(left, top))
}

/// Copy `h` rows of BGRA pixels, `pitch` bytes apart, into opaque RGBA (GDI leaves alpha 0).
fn rows_to_rgba(bgra: &[u8], pitch: usize, w: usize, h: usize) -> Vec<u8> {
    let mut rgba = vec![0u8; w * h * 4];
    let band = h.div_ceil(resize::threads_for(w * h)).max(1);
    std::thread::scope(|s| {
        for (dst, src) in rgba.chunks_mut(band * w * 4).zip(bgra.chunks(band * pitch)) {
            s.spawn(move || {
                for (dst, src) in dst.chunks_exact_mut(w * 4).zip(src.chunks(pitch)) {
                    for (d, s) in dst
                        .as_chunks_mut::<4>()
                        .0
                        .iter_mut()
                        .zip(src.as_chunks::<4>().0.iter())
                    {
                        let v = u32::from_le_bytes([s[0], s[1], s[2], s[3]]);
                        let v = (v & 0xff00) | (v >> 16 & 0xff) | (v & 0xff) << 16 | 0xff00_0000;
                        d.copy_from_slice(&v.to_le_bytes());
                    }
                }
            });
        }
    });
    rgba
}

/// A memory bitmap that GDI draws into and whose pixels can be read without a copy.
struct Canvas {
    dc: HDC,
    bmp: HBITMAP,
    old: HGDIOBJ,
    bits: *const u8,
    width: i32,
    height: i32,
}

impl Canvas {
    fn new(like: HDC, width: i32, height: i32) -> Result<Canvas, String> {
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width,
                biHeight: -height, // top-down
                biPlanes: 1,
                biBitCount: 32,
                biCompression: 0, // BI_RGB
                ..Default::default()
            },
            ..Default::default()
        };
        unsafe {
            let dc = CreateCompatibleDC(Some(like));
            if dc.is_invalid() {
                return Err("CreateCompatibleDC failed".into());
            }
            let mut bits = std::ptr::null_mut();
            match CreateDIBSection(Some(dc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0) {
                Ok(bmp) if !bits.is_null() => Ok(Canvas {
                    dc,
                    bmp,
                    old: SelectObject(dc, HGDIOBJ(bmp.0)),
                    bits: bits as *const u8,
                    width,
                    height,
                }),
                other => {
                    if let Ok(bmp) = other {
                        let _ = DeleteObject(HGDIOBJ(bmp.0));
                    }
                    let _ = DeleteDC(dc);
                    Err(format!("no memory for a {width}x{height} capture"))
                }
            }
        }
    }

    fn into_bitmap(self, origin_x: i32, origin_y: i32) -> Bitmap {
        let (w, h) = (self.width as usize, self.height as usize);
        let bgra = unsafe {
            // GDI batches drawing calls; the pixels are complete only after a flush.
            let _ = GdiFlush();
            std::slice::from_raw_parts(self.bits, w * h * 4)
        };
        Bitmap {
            rgba: rows_to_rgba(bgra, w * 4, w, h),
            width: self.width,
            height: self.height,
            origin_x,
            origin_y,
        }
    }
}

impl Drop for Canvas {
    fn drop(&mut self) {
        unsafe {
            SelectObject(self.dc, self.old);
            let _ = DeleteObject(HGDIOBJ(self.bmp.0));
            let _ = DeleteDC(self.dc);
        }
    }
}

/// PrintWindow waits for the target to paint and never returns when it is hung.
pub fn check_responsive(hwnd: HWND) -> Result<(), String> {
    // The point at which Windows itself calls a window hung.
    const LIMIT_MS: u32 = 5000;
    let hung = unsafe {
        let answered = SendMessageTimeoutW(
            hwnd,
            WM_NULL,
            WPARAM(0),
            LPARAM(0),
            SMTO_ABORTIFHUNG,
            LIMIT_MS,
            None,
        );
        // Being refused by a window of higher privilege says nothing about its health.
        answered.0 == 0 && GetLastError() != ERROR_ACCESS_DENIED || IsHungAppWindow(hwnd).as_bool()
    };
    if hung {
        return Err("the application is not responding, so its window cannot be captured".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Foundation::COLORREF;
    use windows::Win32::Graphics::Gdi::SetPixel;

    #[test]
    fn rows_to_rgba_swaps_channels_and_skips_padding() {
        let (w, h, pitch) = (700, 500, 700 * 4 + 12);
        let mut src = vec![9u8; pitch * (h - 1) + w * 4];
        for y in 0..h {
            for x in 0..w {
                let px = [x as u8, y as u8, (x + y) as u8, 0];
                src[y * pitch + x * 4..][..4].copy_from_slice(&px);
            }
        }
        let out = rows_to_rgba(&src, pitch, w, h);
        for y in 0..h {
            for x in 0..w {
                let want = [(x + y) as u8, y as u8, x as u8, 255];
                assert_eq!(out[(y * w + x) * 4..][..4], want);
            }
        }
    }

    #[test]
    fn canvas_reads_back_what_gdi_drew() {
        let canvas = Canvas::new(HDC::default(), 40, 30).unwrap();
        unsafe {
            let _ = SetPixel(canvas.dc, 3, 2, COLORREF(0x0000_40ff)); // BGR: red 255, green 64
        }
        let bm = canvas.into_bitmap(-7, 5);
        assert_eq!(
            (bm.width, bm.height, bm.origin_x, bm.origin_y),
            (40, 30, -7, 5)
        );
        assert_eq!(bm.rgba[(2 * 40 + 3) * 4..][..4], [255, 64, 0, 255]);
        assert_eq!(bm.rgba[..4], [0, 0, 0, 255]);
    }
}
