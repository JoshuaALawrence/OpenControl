use image::RgbaImage;
use windows::Win32::Foundation::E_FAIL;
use windows::Win32::Graphics::Imaging::{
    CLSID_WICImagingFactory, GUID_ContainerFormatJpeg, GUID_WICPixelFormat24bppBGR,
    IWICImagingFactory, WICBitmapEncoderNoCache, WICJpegYCrCbSubsampling444,
};
use windows::Win32::System::Com::StructuredStorage::PROPBAG2;
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, CoCreateInstance, STREAM_SEEK_CUR, STREAM_SEEK_SET,
};
use windows::Win32::System::Variant::VARIANT;
use windows::Win32::UI::Shell::SHCreateMemStream;
use windows::core::{Error, PWSTR, Result};

/// Encode with the JPEG encoder built into Windows, at full colour resolution so that
/// coloured text keeps its edges. Fails on a thread without COM.
pub(crate) fn encode(img: &RgbaImage, quality: u8) -> Result<Vec<u8>> {
    let (w, h) = img.dimensions();
    let mut bgr = vec![0u8; img.as_raw().len() / 4 * 3];
    for (d, s) in bgr
        .as_chunks_mut::<3>()
        .0
        .iter_mut()
        .zip(img.as_raw().as_chunks::<4>().0.iter())
    {
        d.copy_from_slice(&[s[2], s[1], s[0]]);
    }
    let missing = || Error::from(E_FAIL);
    unsafe {
        let factory: IWICImagingFactory =
            CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?;
        let stream = SHCreateMemStream(None).ok_or_else(missing)?;
        let encoder = factory.CreateEncoder(&GUID_ContainerFormatJpeg, std::ptr::null())?;
        encoder.Initialize(&stream, WICBitmapEncoderNoCache)?;
        let (mut frame, mut options) = (None, None);
        encoder.CreateNewFrame(&mut frame, &mut options)?;
        let (frame, options) = (frame.ok_or_else(missing)?, options.ok_or_else(missing)?);
        for (name, value) in [
            (
                "ImageQuality",
                VARIANT::from(quality.min(100) as f32 / 100.0),
            ),
            (
                "JpegYCrCbSubsampling",
                VARIANT::from(WICJpegYCrCbSubsampling444.0 as u8),
            ),
        ] {
            let mut name: Vec<u16> = name.encode_utf16().chain([0]).collect();
            let property = PROPBAG2 {
                pstrName: PWSTR(name.as_mut_ptr()),
                ..Default::default()
            };
            options.Write(1, &property, &value)?;
        }
        frame.Initialize(&options)?;
        frame.SetSize(w, h)?;
        let mut format = GUID_WICPixelFormat24bppBGR;
        frame.SetPixelFormat(&mut format)?;
        if format != GUID_WICPixelFormat24bppBGR {
            return Err(missing());
        }
        frame.WritePixels(h, w * 3, &bgr)?;
        frame.Commit()?;
        encoder.Commit()?;

        let mut size = 0u64;
        stream.Seek(0, STREAM_SEEK_CUR, Some(&mut size))?;
        stream.Seek(0, STREAM_SEEK_SET, None)?;
        let mut out = vec![0u8; size as usize];
        let mut read = 0u32;
        stream
            .Read(out.as_mut_ptr().cast(), size as u32, Some(&mut read))
            .ok()?;
        if read == 0 || read as u64 != size {
            return Err(missing());
        }
        Ok(out)
    }
}
