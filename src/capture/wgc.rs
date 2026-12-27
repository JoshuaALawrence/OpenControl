use crate::capture::{rows_to_rgba, Bitmap};
use crate::winutil;
use std::cell::RefCell;
use std::sync::mpsc::{sync_channel, Receiver};
use std::time::{Duration, Instant};
use windows::core::Interface;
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
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D, D3D11_CPU_ACCESS_READ,
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ, D3D11_SDK_VERSION,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::UI::WindowsAndMessaging::IsIconic;

thread_local! {
    static DEVICE: RefCell<Option<(ID3D11Device, ID3D11DeviceContext, IDirect3DDevice)>> =
        const { RefCell::new(None) };
    static STAGING: RefCell<Option<(u32, u32, ID3D11Texture2D)>> = const { RefCell::new(None) };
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
        if hr.is_ok() {
            if let (Some(d), Some(c)) = (device, context) {
                return Ok((d, c));
            }
        }
    }
    Err("D3D11CreateDevice failed".into())
}

fn device() -> Result<(ID3D11Device, ID3D11DeviceContext, IDirect3DDevice), String> {
    DEVICE.with(|cell| {
        if let Some(t) = cell.borrow().as_ref() {
            return Ok(t.clone());
        }
        let (dev, ctx) = create_d3d_device()?;
        let dxgi: IDXGIDevice = dev.cast().map_err(|e| format!("IDXGIDevice cast: {e}"))?;
        let inspectable = unsafe {
            CreateDirect3D11DeviceFromDXGIDevice(&dxgi)
                .map_err(|e| format!("CreateDirect3D11DeviceFromDXGIDevice: {e}"))?
        };
        let rt: IDirect3DDevice = inspectable
            .cast()
            .map_err(|e| format!("IDirect3DDevice cast: {e}"))?;
        let tuple = (dev, ctx, rt);
        *cell.borrow_mut() = Some(tuple.clone());
        Ok(tuple)
    })
}

/// Ends the capture on every exit path; a session that is merely dropped can keep running.
struct Running {
    pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
}

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.session.Close();
        let _ = self.pool.Close();
    }
}

pub fn capture_window_wgc(hwnd: HWND) -> Result<Bitmap, String> {
    if !GraphicsCaptureSession::IsSupported().unwrap_or(false) {
        return Err("WGC not supported on this OS".into());
    }
    if unsafe { IsIconic(hwnd) }.as_bool() {
        return Err("window is minimized, so it draws no frames".into());
    }
    let (dev, ctx, rt_device) = device()?;
    let result = capture_with(hwnd, &dev, &ctx, &rt_device);
    if result.is_err() && unsafe { dev.GetDeviceRemovedReason() }.is_err() {
        // The graphics driver was reset; the next call needs a fresh device.
        STAGING.with(|c| *c.borrow_mut() = None);
        DEVICE.with(|c| *c.borrow_mut() = None);
    }
    result
}

fn capture_with(
    hwnd: HWND,
    dev: &ID3D11Device,
    ctx: &ID3D11DeviceContext,
    rt_device: &IDirect3DDevice,
) -> Result<Bitmap, String> {
    let interop = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()
        .map_err(|e| format!("capture interop factory: {e}"))?;
    let item: GraphicsCaptureItem = unsafe {
        interop
            .CreateForWindow(hwnd)
            .map_err(|e| format!("CreateForWindow: {e}"))?
    };
    let size: SizeInt32 = item.Size().map_err(|e| format!("item size: {e}"))?;
    if size.Width <= 0 || size.Height <= 0 {
        return Err("capture item has zero size".into());
    }

    let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
        rt_device,
        DirectXPixelFormat::B8G8R8A8UIntNormalized,
        1,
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
    let running = Running { pool, session };
    let session = &running.session;
    let _ = session.SetIsCursorCaptureEnabled(false);
    let _ = session.SetIsBorderRequired(false);
    let _ = session.SetIncludeSecondaryWindows(true);
    let _ = session.SetDirtyRegionMode(GraphicsCaptureDirtyRegionMode::ReportAndRender);
    let (arrived, frames) = sync_channel::<()>(1);
    running
        .pool
        .FrameArrived(&TypedEventHandler::new(move |_, _| {
            // A full channel already holds an unread signal.
            let _ = arrived.try_send(());
            Ok(())
        }))
        .map_err(|e| format!("FrameArrived: {e}"))?;
    session
        .StartCapture()
        .map_err(|e| format!("StartCapture: {e}"))?;

    let frame = wait_for_frame(&running.pool, &frames)?;
    let extracted = extract_pixels(dev, ctx, &frame, size);
    let _ = frame.Close();
    let (rgba, width, height) = extracted?;

    let (left, top) = winutil::capture_origin_for_size(hwnd, size.Width, size.Height);
    Ok(Bitmap {
        rgba,
        width,
        height,
        origin_x: left,
        origin_y: top,
    })
}

fn wait_for_frame(
    pool: &Direct3D11CaptureFramePool,
    arrived: &Receiver<()>,
) -> Result<Direct3D11CaptureFrame, String> {
    let deadline = Instant::now() + Duration::from_millis(1500);
    let next = || {
        pool.TryGetNextFrame()
            .ok()
            .filter(|f| !f.as_raw().is_null())
    };
    let mut frame = loop {
        if let Some(f) = next() {
            break f;
        }
        if Instant::now() > deadline {
            return Err("WGC produced no frame within timeout".into());
        }
        // The event wakes this at once; the short limit only covers a lost event.
        let _ = arrived.recv_timeout(Duration::from_millis(30));
    };
    while let Some(newer) = next() {
        let _ = frame.Close();
        frame = newer;
    }
    Ok(frame)
}

fn extract_pixels(
    dev: &ID3D11Device,
    ctx: &ID3D11DeviceContext,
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
    let staging = staging_texture(dev, &desc)?;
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
    src_desc: &D3D11_TEXTURE2D_DESC,
) -> Result<ID3D11Texture2D, String> {
    STAGING.with(|cell| {
        if let Some((w, h, tex)) = cell.borrow().as_ref() {
            if *w == src_desc.Width && *h == src_desc.Height {
                return Ok(tex.clone());
            }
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
        *cell.borrow_mut() = Some((src_desc.Width, src_desc.Height, staging.clone()));
        Ok(staging)
    })
}
