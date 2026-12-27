use crate::capture::{Bitmap, rows_to_rgba};
use crate::winutil;
use std::collections::HashMap;
use std::sync::{Arc, Condvar, LazyLock, Mutex, MutexGuard, Once};
use std::time::{Duration, Instant};
use windows::Foundation::TypedEventHandler;
use windows::Graphics::Capture::{
    Direct3D11CaptureFrame, Direct3D11CaptureFramePool, GraphicsCaptureDirtyRegionMode,
    GraphicsCaptureItem, GraphicsCaptureSession,
};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Win32::Foundation::{HMODULE, HWND};
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAP_READ,
    D3D11_MAPPED_SUBRESOURCE, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::UI::WindowsAndMessaging::IsIconic;
use windows::core::{Interface, Ref};

/// How long an unused capture stays open.
const IDLE: Duration = Duration::from_secs(20);
const MAX_STREAMS: usize = 4;

#[derive(Clone)]
struct Gpu {
    dev: ID3D11Device,
    ctx: ID3D11DeviceContext,
    rt: IDirect3DDevice,
}

/// Open captures and the device they share. One lock guards both, since a device context
/// must not be used by two threads at once.
#[derive(Default)]
struct Captures {
    gpu: Option<Gpu>,
    staging: Option<(u32, u32, ID3D11Texture2D)>,
    streams: HashMap<isize, Stream>,
}

// The Direct3D and capture objects are free-threaded; the lock serialises the one that is
// not, the device context.
unsafe impl Send for Captures {}

static CAPTURES: LazyLock<Mutex<Captures>> = LazyLock::new(Default::default);

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn create_d3d_device() -> Result<(ID3D11Device, ID3D11DeviceContext), String> {
    for driver in [D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP] {
        let mut device: Option<ID3D11Device> = None;
        let mut context: Option<ID3D11DeviceContext> = None;
        let hr = unsafe {
            D3D11CreateDevice(
                None,
                driver,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
        };
        if hr.is_ok()
            && let (Some(d), Some(c)) = (device, context)
        {
            return Ok((d, c));
        }
    }
    Err("D3D11CreateDevice failed".into())
}

impl Captures {
    fn gpu(&mut self) -> Result<Gpu, String> {
        if let Some(g) = &self.gpu {
            return Ok(g.clone());
        }
        let (dev, ctx) = create_d3d_device()?;
        let dxgi: IDXGIDevice = dev.cast().map_err(|e| format!("IDXGIDevice cast: {e}"))?;
        let rt = unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi) }
            .and_then(|i| i.cast())
            .map_err(|e| format!("CreateDirect3D11DeviceFromDXGIDevice: {e}"))?;
        Ok(self.gpu.insert(Gpu { dev, ctx, rt }).clone())
    }
}

#[derive(Default)]
struct Slot {
    frame: Option<Direct3D11CaptureFrame>,
    seq: u64,
    changed_at: Option<Instant>,
}

/// A running capture. Windows sends a frame only when the window's picture changes, so the
/// newest frame is what the window looks like now.
struct Stream {
    pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    size: SizeInt32,
    slot: Arc<(Mutex<Slot>, Condvar)>,
    used: Instant,
    /// Without this Windows would draw a coloured frame around the window all the time.
    can_stay: bool,
    read: Option<(u64, Arc<Bitmap>)>,
}

impl Drop for Stream {
    fn drop(&mut self) {
        // A session that is merely dropped can keep running. Closing one whose window just
        // went away can block inside Windows, and our caller holds the lock every other
        // picture needs, so it happens on a thread of its own.
        let (session, pool) = (self.session.clone(), self.pool.clone());
        let closing = std::thread::Builder::new()
            .name("oc-capture-close".into())
            .spawn(move || {
                let _ = session.Close();
                let _ = pool.Close();
            });
        if let Err(e) = closing {
            eprintln!("opencontrol: an unused window capture stays open ({e})");
        }
    }
}

impl Stream {
    fn open(hwnd: HWND, gpu: &Gpu) -> Result<Stream, String> {
        let interop = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()
            .map_err(|e| format!("capture interop factory: {e}"))?;
        let item: GraphicsCaptureItem = unsafe { interop.CreateForWindow(hwnd) }
            .map_err(|e| format!("CreateForWindow: {e}"))?;
        let size: SizeInt32 = item.Size().map_err(|e| format!("item size: {e}"))?;
        if size.Width <= 0 || size.Height <= 0 {
            return Err("capture item has zero size".into());
        }
        let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
            &gpu.rt,
            DirectXPixelFormat::B8G8R8A8UIntNormalized,
            BUFFERS,
            size,
        )
        .map_err(|e| format!("CreateFreeThreaded: {e}"))?;
        let session = match pool.CreateCaptureSession(&item) {
            Ok(s) => s,
            Err(e) => {
                let _ = pool.Close();
                return Err(format!("CreateCaptureSession: {e}"));
            }
        };
        let _ = session.SetIsCursorCaptureEnabled(false);
        let can_stay = session.SetIsBorderRequired(false).is_ok();
        let _ = session.SetIncludeSecondaryWindows(true);
        let _ = session.SetDirtyRegionMode(GraphicsCaptureDirtyRegionMode::ReportAndRender);
        let stream = Stream {
            pool,
            session,
            size,
            slot: Arc::default(),
            used: Instant::now(),
            can_stay,
            read: None,
        };
        let slot = stream.slot.clone();
        stream
            .pool
            .FrameArrived(&TypedEventHandler::new(
                move |pool: Ref<Direct3D11CaptureFramePool>, _| {
                    if let Some(pool) = pool.as_ref() {
                        take_newest(pool, &slot);
                    }
                    Ok(())
                },
            ))
            .map_err(|e| format!("FrameArrived: {e}"))?;
        stream
            .session
            .StartCapture()
            .map_err(|e| format!("StartCapture: {e}"))?;
        Ok(stream)
    }

    /// The newest frame as pixels, waiting only when none has arrived yet.
    fn bitmap(
        &mut self,
        hwnd: HWND,
        gpu: &Gpu,
        staging: &mut Option<(u32, u32, ID3D11Texture2D)>,
    ) -> Result<(u64, Arc<Bitmap>), String> {
        let deadline = Instant::now() + Duration::from_millis(1500);
        loop {
            let (seq, frame) = self.newest(deadline)?;
            if let Some((s, bm)) = &self.read
                && *s == seq
            {
                return Ok((seq, bm.clone()));
            }
            let content = frame.ContentSize().unwrap_or(self.size);
            if (content.Width, content.Height) != (self.size.Width, self.size.Height)
                && content.Width > 0
                && content.Height > 0
            {
                // The window was resized: this frame is cropped or padded.
                let _ = frame.Close();
                lock(&self.slot.0).frame = None;
                self.pool
                    .Recreate(
                        &gpu.rt,
                        DirectXPixelFormat::B8G8R8A8UIntNormalized,
                        BUFFERS,
                        content,
                    )
                    .map_err(|e| format!("resize the capture: {e}"))?;
                self.size = content;
                continue;
            }
            let (rgba, width, height) =
                extract_pixels(&gpu.dev, &gpu.ctx, staging, &frame, self.size)?;
            let (left, top) =
                winutil::capture_origin_for_size(hwnd, self.size.Width, self.size.Height);
            let bm = Arc::new(Bitmap {
                rgba,
                width,
                height,
                origin_x: left,
                origin_y: top,
            });
            self.read = Some((seq, bm.clone()));
            return Ok((seq, bm));
        }
    }

    fn newest(&self, deadline: Instant) -> Result<(u64, Direct3D11CaptureFrame), String> {
        let (slot, arrived) = &*self.slot;
        let mut s = lock(slot);
        loop {
            if let Some(f) = &s.frame {
                return Ok((s.seq, f.clone()));
            }
            if Instant::now() > deadline {
                return Err("WGC produced no frame within timeout".into());
            }
            // The event wakes this at once; the short limit only covers a lost event.
            s = arrived
                .wait_timeout(s, Duration::from_millis(30))
                .unwrap_or_else(|e| e.into_inner())
                .0;
            if s.frame.is_none() {
                drop(s);
                take_newest(&self.pool, &self.slot);
                s = lock(slot);
            }
        }
    }
}

/// One buffer is held as the current picture, the others receive the next one.
const BUFFERS: i32 = 3;

fn take_newest(pool: &Direct3D11CaptureFramePool, slot: &(Mutex<Slot>, Condvar)) {
    let mut s = lock(&slot.0);
    while let Ok(f) = pool.TryGetNextFrame() {
        if f.as_raw().is_null() {
            break;
        }
        if let Some(old) = s.frame.replace(f) {
            let _ = old.Close();
        }
        s.seq += 1;
        s.changed_at = Some(Instant::now());
        slot.1.notify_all();
    }
}

/// The current picture of a window and a number that changes with every new picture.
pub fn picture(hwnd: HWND) -> Result<(u64, Arc<Bitmap>), String> {
    if !GraphicsCaptureSession::IsSupported().unwrap_or(false) {
        return Err("WGC not supported on this OS".into());
    }
    if unsafe { IsIconic(hwnd) }.as_bool() {
        return Err("window is minimized, so it draws no frames".into());
    }
    let mut all = lock(&CAPTURES);
    let gpu = all.gpu()?;
    let key = hwnd.0 as isize;
    let mut stream = match all.streams.remove(&key) {
        Some(s) => s,
        None => Stream::open(hwnd, &gpu)?,
    };
    let result = stream.bitmap(hwnd, &gpu, &mut all.staging);
    match &result {
        Ok(_) if stream.can_stay => {
            stream.used = Instant::now();
            if all.streams.len() >= MAX_STREAMS
                && let Some(oldest) = all
                    .streams
                    .iter()
                    .min_by_key(|(_, s)| s.used)
                    .map(|(k, _)| *k)
            {
                all.streams.remove(&oldest);
            }
            all.streams.insert(key, stream);
        }
        Err(_) if unsafe { gpu.dev.GetDeviceRemovedReason() }.is_err() => {
            // The graphics driver was reset; the next call needs a fresh device.
            *all = Captures::default();
        }
        _ => {}
    }
    let (seq, bm) = result?;
    // A window can move without being drawn again.
    let (left, top) = winutil::capture_origin_for_size(hwnd, bm.width, bm.height);
    if (left, top) == (bm.origin_x, bm.origin_y) {
        return Ok((seq, bm));
    }
    let mut moved = (*bm).clone();
    (moved.origin_x, moved.origin_y) = (left, top);
    Ok((seq, Arc::new(moved)))
}

/// Number of the newest picture and when it came, if the window is being captured.
pub fn latest(hwnd: HWND) -> Option<(u64, Instant)> {
    let all = lock(&CAPTURES);
    let stream = all.streams.get(&(hwnd.0 as isize))?;
    let s = lock(&stream.slot.0);
    s.changed_at.map(|t| (s.seq, t))
}

/// Start the graphics device in the background, once. That is most of the time a first
/// picture takes, and it touches no window.
pub fn warm_up() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let started = std::thread::Builder::new()
            .name("oc-graphics".into())
            .spawn(|| lock(&CAPTURES).gpu().map(|_| ()));
        if let Err(e) = started {
            eprintln!("opencontrol: graphics will start with the first picture ({e})");
        }
    });
}

/// Close captures nobody used for a while. True while some are still open.
pub fn close_idle() -> bool {
    let mut all = lock(&CAPTURES);
    all.streams.retain(|k, s| {
        s.used.elapsed() < IDLE && winutil::is_window(HWND(*k as *mut core::ffi::c_void))
    });
    !all.streams.is_empty()
}

pub fn capture_window_wgc(hwnd: HWND) -> Result<Bitmap, String> {
    picture(hwnd).map(|(_, bm)| (*bm).clone())
}

fn extract_pixels(
    dev: &ID3D11Device,
    ctx: &ID3D11DeviceContext,
    staging: &mut Option<(u32, u32, ID3D11Texture2D)>,
    frame: &Direct3D11CaptureFrame,
    size: SizeInt32,
) -> Result<(Vec<u8>, i32, i32), String> {
    let surface = frame.Surface().map_err(|e| format!("frame surface: {e}"))?;
    let access: IDirect3DDxgiInterfaceAccess = surface
        .cast()
        .map_err(|e| format!("dxgi access cast: {e}"))?;
    let texture: ID3D11Texture2D = unsafe {
        access
            .GetInterface()
            .map_err(|e| format!("GetInterface: {e}"))?
    };

    let mut desc = D3D11_TEXTURE2D_DESC::default();
    unsafe { texture.GetDesc(&mut desc) };
    let staging = staging_texture(dev, staging, &desc)?;
    unsafe { ctx.CopyResource(&staging, &texture) };

    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
    unsafe {
        ctx.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
            .map_err(|e| format!("Map: {e}"))?;
    }

    let w = (size.Width as usize).min(desc.Width as usize);
    let h = (size.Height as usize).min(desc.Height as usize);
    let pitch = mapped.RowPitch as usize;
    let rgba = unsafe {
        let all = std::slice::from_raw_parts(mapped.pData as *const u8, pitch * (h - 1) + w * 4);
        let rgba = rows_to_rgba(all, pitch, w, h);
        ctx.Unmap(&staging, 0);
        rgba
    };
    Ok((rgba, w as i32, h as i32))
}

fn staging_texture(
    dev: &ID3D11Device,
    cached: &mut Option<(u32, u32, ID3D11Texture2D)>,
    src_desc: &D3D11_TEXTURE2D_DESC,
) -> Result<ID3D11Texture2D, String> {
    if let Some((w, h, tex)) = cached
        && *w == src_desc.Width
        && *h == src_desc.Height
    {
        return Ok(tex.clone());
    }
    let mut desc = *src_desc;
    desc.Usage = D3D11_USAGE_STAGING;
    desc.BindFlags = 0;
    desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
    desc.MiscFlags = 0;
    let mut staging: Option<ID3D11Texture2D> = None;
    unsafe {
        dev.CreateTexture2D(&desc, None, Some(&mut staging))
            .map_err(|e| format!("CreateTexture2D(staging): {e}"))?;
    }
    let staging = staging.ok_or("no staging texture")?;
    *cached = Some((src_desc.Width, src_desc.Height, staging.clone()));
    Ok(staging)
}
