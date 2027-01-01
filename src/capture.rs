use std::time::{Duration, Instant};

use windows::core::Interface;
use windows::Win32::Foundation::{HMODULE, POINT};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_UNKNOWN;
use windows::Win32::Graphics::Direct3D10::ID3D10Multithread;
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
    D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, IDXGIAdapter1, IDXGIFactory1, IDXGIOutput1, IDXGIOutputDuplication,
    IDXGIResource, DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO,
};
use windows::Win32::Graphics::Gdi::{
    BitBlt, CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GetDC, ReleaseDC,
    SelectObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, HBITMAP, HDC, HGDIOBJ,
    SRCCOPY,
};
use windows::Win32::UI::WindowsAndMessaging::{
    DrawIconEx, GetCursorInfo, GetIconInfo, LoadCursorW, CURSORINFO, CURSOR_SHOWING, DI_NORMAL,
    HCURSOR, ICONINFO, IDC_APPSTARTING, IDC_CROSS, IDC_HAND, IDC_IBEAM, IDC_NO, IDC_SIZEALL,
    IDC_SIZENESW, IDC_SIZENS, IDC_SIZENWSE, IDC_SIZEWE, IDC_WAIT,
};

use crate::protocol::{DisplayInfo, RectBounds};

pub enum CaptureOutcome {
    GpuFrame {
        texture: ID3D11Texture2D,
        width: i32,
        height: i32,
    },
    CpuFrame {
        width: i32,
        height: i32,
    },
    Unchanged,
}

struct DxgiCapture {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    vendor_id: u32,
    duplication: IDXGIOutputDuplication,
    gpu_copy: Option<ID3D11Texture2D>,
    copy_w: u32,
    copy_h: u32,
}

// SAFETY: DxgiCapture owns thread-safe D3D11/DXGI COM pointers (ID3D10Multithread enabled)
// and is only accessed from the single video capture thread.
unsafe impl Send for DxgiCapture {}

struct GdiCapture {
    mem_dc: HDC,
    bitmap: HBITMAP,
    old_obj: HGDIOBJ,
    bits: *mut u8,
    width: i32,
    height: i32,
}

// SAFETY: GdiCapture owns an HBITMAP/HDC pair created for the capture thread and freed on Drop.
unsafe impl Send for GdiCapture {}

impl Drop for GdiCapture {
    fn drop(&mut self) {
        unsafe {
            if !self.mem_dc.is_invalid() {
                if !self.old_obj.is_invalid() {
                    let _ = SelectObject(self.mem_dc, self.old_obj);
                }
                if !self.bitmap.is_invalid() {
                    let _ = DeleteObject(self.bitmap.into());
                }
                let _ = DeleteDC(self.mem_dc);
            }
        }
    }
}

pub struct DesktopCapturer {
    bounds: RectBounds,
    hmonitor: isize,
    dxgi: Option<DxgiCapture>,
    gdi: Option<GdiCapture>,
    dxgi_failures: u32,
    last_dxgi_retry: Option<Instant>,
}

impl DesktopCapturer {
    pub fn new(display: &DisplayInfo) -> Result<Self, String> {
        let mut cap = Self {
            bounds: display.bounds,
            hmonitor: display.hmonitor,
            dxgi: None,
            gdi: None,
            dxgi_failures: 0,
            last_dxgi_retry: None,
        };
        if let Ok(dxgi) = Self::init_dxgi(display.hmonitor) {
            cap.dxgi = Some(dxgi);
        } else {
            cap.last_dxgi_retry = Some(Instant::now());
            cap.gdi = Some(Self::init_gdi(
                display.bounds.width(),
                display.bounds.height(),
            )?);
        }
        Ok(cap)
    }

    pub fn switch_display(&mut self, display: &DisplayInfo) -> Result<(), String> {
        self.bounds = display.bounds;
        self.hmonitor = display.hmonitor;
        self.dxgi = None;
        self.gdi = None;
        self.dxgi_failures = 0;
        self.last_dxgi_retry = None;
        if let Ok(dxgi) = Self::init_dxgi(display.hmonitor) {
            self.dxgi = Some(dxgi);
        } else {
            self.last_dxgi_retry = Some(Instant::now());
            self.gdi = Some(Self::init_gdi(
                display.bounds.width(),
                display.bounds.height(),
            )?);
        }
        Ok(())
    }

    pub fn capture_mode(&self) -> &'static str {
        if self.dxgi.is_some() {
            "dxgi"
        } else {
            "gdi_software"
        }
    }

    pub fn d3d11_device(&self) -> Option<&ID3D11Device> {
        self.dxgi.as_ref().map(|d| &d.device)
    }

    pub fn d3d11_context(&self) -> Option<&ID3D11DeviceContext> {
        self.dxgi.as_ref().map(|d| &d.context)
    }

    pub fn vendor_id(&self) -> u32 {
        self.dxgi.as_ref().map_or(0, |d| d.vendor_id)
    }

    pub fn last_gpu_texture(&self) -> Option<(ID3D11Texture2D, i32, i32)> {
        self.dxgi.as_ref().and_then(|d| {
            d.gpu_copy
                .as_ref()
                .map(|t| (t.clone(), d.copy_w as i32, d.copy_h as i32))
        })
    }

    pub fn capture_gdi_seed(
        &mut self,
        show_cursor: bool,
        out_bgra: &mut Vec<u8>,
    ) -> Result<(i32, i32), String> {
        match self.capture_gdi(show_cursor, out_bgra)? {
            CaptureOutcome::CpuFrame { width, height } => Ok((width, height)),
            _ => Err("GDI seed failed".into()),
        }
    }

    pub fn capture_frame(
        &mut self,
        timeout_ms: u32,
        show_cursor: bool,
        out_bgra: &mut Vec<u8>,
    ) -> Result<CaptureOutcome, String> {
        // Periodically attempt to recover DXGI Desktop Duplication after falling back to GDI.
        if self.dxgi.is_none()
            && self
                .last_dxgi_retry
                .is_none_or(|t| t.elapsed() >= Duration::from_secs(5))
        {
            self.last_dxgi_retry = Some(Instant::now());
            if let Ok(dxgi) = Self::init_dxgi(self.hmonitor) {
                self.dxgi = Some(dxgi);
                self.dxgi_failures = 0;
            }
        }
        if self.dxgi.is_some() {
            match self.capture_dxgi(timeout_ms) {
                Ok(outcome) => {
                    self.dxgi_failures = 0;
                    return Ok(outcome);
                }
                Err(DxgiErr::AccessLost) => {
                    self.dxgi = None;
                    self.dxgi_failures += 1;
                    if self.dxgi_failures < 3 {
                        if let Ok(dxgi) = Self::init_dxgi(self.hmonitor) {
                            self.dxgi = Some(dxgi);
                            if let Ok(outcome) = self.capture_dxgi(0) {
                                return Ok(outcome);
                            }
                        }
                    }
                    self.dxgi = None;
                    self.last_dxgi_retry = Some(Instant::now());
                    if self.gdi.is_none() {
                        self.gdi = Some(Self::init_gdi(self.bounds.width(), self.bounds.height())?);
                    }
                }
                Err(DxgiErr::Fatal(e)) => {
                    self.dxgi = None;
                    self.last_dxgi_retry = Some(Instant::now());
                    if self.gdi.is_none() {
                        let g = Self::init_gdi(self.bounds.width(), self.bounds.height())
                            .map_err(|ge| format!("{e}; GDI fallback failed: {ge}"))?;
                        self.gdi = Some(g);
                    }
                }
            }
        }

        self.capture_gdi(show_cursor, out_bgra)
    }

    fn init_dxgi(target_hmon: isize) -> Result<DxgiCapture, String> {
        unsafe {
            let factory: IDXGIFactory1 =
                CreateDXGIFactory1().map_err(|e| format!("CreateDXGIFactory1: {e}"))?;
            let mut adapter_idx = 0u32;
            while let Ok(adapter) = factory.EnumAdapters1(adapter_idx) {
                adapter_idx += 1;
                let vendor_id = adapter.GetDesc1().map(|d| d.VendorId).unwrap_or(0);
                let mut out_idx = 0u32;
                while let Ok(output) = adapter.EnumOutputs(out_idx) {
                    out_idx += 1;
                    let Ok(desc) = output.GetDesc() else {
                        continue;
                    };
                    if target_hmon != 0 && (desc.Monitor.0 as isize) != target_hmon {
                        continue;
                    }
                    let Ok(output1) = output.cast::<IDXGIOutput1>() else {
                        continue;
                    };
                    let mut device: Option<ID3D11Device> = None;
                    let mut context: Option<ID3D11DeviceContext> = None;
                    let adapter_unk: windows::Win32::Graphics::Dxgi::IDXGIAdapter =
                        adapter.cast().map_err(|e| format!("cast adapter: {e}"))?;
                    let hr = D3D11CreateDevice(
                        &adapter_unk,
                        D3D_DRIVER_TYPE_UNKNOWN,
                        HMODULE::default(),
                        D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                        None,
                        D3D11_SDK_VERSION,
                        Some(&mut device),
                        None,
                        Some(&mut context),
                    );
                    if hr.is_err() {
                        continue;
                    }
                    let device = device.ok_or("D3D11 device missing")?;
                    let context = context.ok_or("D3D11 context missing")?;
                    if let Ok(mt) = device.cast::<ID3D10Multithread>() {
                        let _ = mt.SetMultithreadProtected(true);
                    }
                    let duplication = output1
                        .DuplicateOutput(&device)
                        .map_err(|e| format!("DuplicateOutput: {e}"))?;
                    return Ok(DxgiCapture {
                        device,
                        context,
                        vendor_id,
                        duplication,
                        gpu_copy: None,
                        copy_w: 0,
                        copy_h: 0,
                    });
                }
            }
            let adapter: IDXGIAdapter1 = factory
                .EnumAdapters1(0)
                .map_err(|e| format!("EnumAdapters1(0): {e}"))?;
            let vendor_id = adapter.GetDesc1().map(|d| d.VendorId).unwrap_or(0);
            let output = adapter
                .EnumOutputs(0)
                .map_err(|e| format!("EnumOutputs(0): {e}"))?;
            let output1: IDXGIOutput1 = output
                .cast()
                .map_err(|e| format!("cast IDXGIOutput1: {e}"))?;
            let adapter_unk: windows::Win32::Graphics::Dxgi::IDXGIAdapter =
                adapter.cast().map_err(|e| format!("cast adapter: {e}"))?;
            let mut device: Option<ID3D11Device> = None;
            let mut context: Option<ID3D11DeviceContext> = None;
            D3D11CreateDevice(
                &adapter_unk,
                D3D_DRIVER_TYPE_UNKNOWN,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
            .map_err(|e| format!("D3D11CreateDevice: {e}"))?;
            let device = device.ok_or("D3D11 device missing")?;
            let context = context.ok_or("D3D11 context missing")?;
            if let Ok(mt) = device.cast::<ID3D10Multithread>() {
                let _ = mt.SetMultithreadProtected(true);
            }
            let duplication = output1
                .DuplicateOutput(&device)
                .map_err(|e| format!("DuplicateOutput: {e}"))?;
            Ok(DxgiCapture {
                device,
                context,
                vendor_id,
                duplication,
                gpu_copy: None,
                copy_w: 0,
                copy_h: 0,
            })
        }
    }

    fn capture_dxgi(&mut self, timeout_ms: u32) -> Result<CaptureOutcome, DxgiErr> {
        let dx = self.dxgi.as_mut().ok_or(DxgiErr::AccessLost)?;
        unsafe {
            let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
            let mut resource: Option<IDXGIResource> = None;
            match dx
                .duplication
                .AcquireNextFrame(timeout_ms, &mut info, &mut resource)
            {
                Ok(()) => {}
                Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => {
                    return Ok(CaptureOutcome::Unchanged);
                }
                Err(e) if e.code() == DXGI_ERROR_ACCESS_LOST => {
                    return Err(DxgiErr::AccessLost);
                }
                Err(e) => {
                    return Err(DxgiErr::Fatal(format!("AcquireNextFrame: {e}")));
                }
            }

            // Drain any queued frames so we always encode the newest frame (zero queue lag).
            let mut latest_res = resource;
            if info.AccumulatedFrames > 1 {
                for _ in 0..8 {
                    let _ = dx.duplication.ReleaseFrame();
                    let mut next_info = DXGI_OUTDUPL_FRAME_INFO::default();
                    let mut next_res: Option<IDXGIResource> = None;
                    match dx
                        .duplication
                        .AcquireNextFrame(0, &mut next_info, &mut next_res)
                    {
                        Ok(()) => {
                            latest_res = next_res;
                            if next_info.AccumulatedFrames <= 1 {
                                break;
                            }
                        }
                        Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => {
                            break;
                        }
                        Err(e) if e.code() == DXGI_ERROR_ACCESS_LOST => {
                            return Err(DxgiErr::AccessLost);
                        }
                        Err(_) => break,
                    }
                }
            }

            struct FrameGuard<'a>(&'a IDXGIOutputDuplication);
            impl Drop for FrameGuard<'_> {
                fn drop(&mut self) {
                    unsafe {
                        let _ = self.0.ReleaseFrame();
                    }
                }
            }
            let _guard = FrameGuard(&dx.duplication);

            let Some(res) = latest_res else {
                return Ok(CaptureOutcome::Unchanged);
            };
            let tex: ID3D11Texture2D = res
                .cast()
                .map_err(|e| DxgiErr::Fatal(format!("Cast ID3D11Texture2D: {e}")))?;
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            tex.GetDesc(&mut desc);

            if dx.gpu_copy.is_none() || dx.copy_w != desc.Width || dx.copy_h != desc.Height {
                let copy_desc = D3D11_TEXTURE2D_DESC {
                    Width: desc.Width,
                    Height: desc.Height,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    Usage: D3D11_USAGE_DEFAULT,
                    BindFlags: (D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE).0 as u32,
                    CPUAccessFlags: 0,
                    MiscFlags: 0,
                };
                let mut gpu_copy = None;
                dx.device
                    .CreateTexture2D(&copy_desc, None, Some(&mut gpu_copy))
                    .map_err(|e| DxgiErr::Fatal(format!("CreateTexture2D gpu_copy: {e}")))?;
                dx.gpu_copy = gpu_copy;
                dx.copy_w = desc.Width;
                dx.copy_h = desc.Height;
            }

            let gpu_copy = dx.gpu_copy.as_ref().unwrap();
            dx.context.CopyResource(gpu_copy, &tex);

            Ok(CaptureOutcome::GpuFrame {
                texture: gpu_copy.clone(),
                width: desc.Width as i32,
                height: desc.Height as i32,
            })
        }
    }

    fn init_gdi(w: i32, h: i32) -> Result<GdiCapture, String> {
        unsafe {
            let screen_dc = GetDC(None);
            let mem_dc = CreateCompatibleDC(Some(screen_dc));
            if mem_dc.is_invalid() {
                ReleaseDC(None, screen_dc);
                return Err("CreateCompatibleDC failed".into());
            }
            let bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: w,
                    biHeight: -h,
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bits: *mut std::ffi::c_void = std::ptr::null_mut();
            let bitmap =
                CreateDIBSection(Some(screen_dc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0)
                    .map_err(|e| {
                        let _ = DeleteDC(mem_dc);
                        ReleaseDC(None, screen_dc);
                        format!("CreateDIBSection: {e}")
                    })?;
            ReleaseDC(None, screen_dc);
            if bits.is_null() {
                let _ = DeleteObject(bitmap.into());
                let _ = DeleteDC(mem_dc);
                return Err("CreateDIBSection returned null bits".into());
            }
            let old_obj = SelectObject(mem_dc, bitmap.into());
            Ok(GdiCapture {
                mem_dc,
                bitmap,
                old_obj,
                bits: bits as *mut u8,
                width: w,
                height: h,
            })
        }
    }

    fn capture_gdi(
        &mut self,
        show_cursor: bool,
        out_bgra: &mut Vec<u8>,
    ) -> Result<CaptureOutcome, String> {
        let w = self.bounds.width();
        let h = self.bounds.height();
        let need_reinit = self
            .gdi
            .as_ref()
            .is_none_or(|g| g.width != w || g.height != h);
        if need_reinit {
            self.gdi = Some(Self::init_gdi(w, h)?);
        }
        let g = self.gdi.as_ref().unwrap();
        unsafe {
            let screen_dc = GetDC(None);
            let ok = BitBlt(
                g.mem_dc,
                0,
                0,
                w,
                h,
                Some(screen_dc),
                self.bounds.left,
                self.bounds.top,
                SRCCOPY,
            );
            ReleaseDC(None, screen_dc);
            if ok.is_err() {
                return Err("BitBlt failed".into());
            }

            if show_cursor {
                let mut ci = CURSORINFO {
                    cbSize: std::mem::size_of::<CURSORINFO>() as u32,
                    ..Default::default()
                };
                if GetCursorInfo(&mut ci).is_ok() && (ci.flags.0 & CURSOR_SHOWING.0) != 0 {
                    let mut ii = ICONINFO::default();
                    if GetIconInfo(ci.hCursor.into(), &mut ii).is_ok() {
                        let x = ci.ptScreenPos.x - self.bounds.left - ii.xHotspot as i32;
                        let y = ci.ptScreenPos.y - self.bounds.top - ii.yHotspot as i32;
                        let _ =
                            DrawIconEx(g.mem_dc, x, y, ci.hCursor.into(), 0, 0, 0, None, DI_NORMAL);
                        if !ii.hbmMask.is_invalid() {
                            let _ = DeleteObject(ii.hbmMask.into());
                        }
                        if !ii.hbmColor.is_invalid() {
                            let _ = DeleteObject(ii.hbmColor.into());
                        }
                    }
                }
            }

            let total = (w as usize) * (h as usize) * 4;
            out_bgra.resize(total, 0);
            std::ptr::copy_nonoverlapping(g.bits, out_bgra.as_mut_ptr(), total);
        }
        Ok(CaptureOutcome::CpuFrame {
            width: w,
            height: h,
        })
    }
}

enum DxgiErr {
    AccessLost,
    Fatal(String),
}

pub fn scale_bgra_even(src: &[u8], sw: i32, sh: i32, tw: i32, th: i32, out: &mut Vec<u8>) {
    let tw = (tw & !1).max(2);
    let th = (th & !1).max(2);
    if sw == tw && sh == th {
        out.resize(src.len(), 0);
        out.copy_from_slice(src);
        return;
    }
    let out_len = (tw as usize) * (th as usize) * 4;
    out.resize(out_len, 0);
    let sx_ratio = sw as f32 / tw as f32;
    let sy_ratio = sh as f32 / th as f32;

    for dy in 0..th as usize {
        let sy_f = (dy as f32 + 0.5) * sy_ratio - 0.5;
        let sy0 = (sy_f.floor() as i32).clamp(0, sh - 1) as usize;
        let sy1 = (sy0 + 1).min((sh - 1) as usize);
        let fy = (sy_f - sy0 as f32).clamp(0.0, 1.0);
        let row0 = sy0 * (sw as usize) * 4;
        let row1 = sy1 * (sw as usize) * 4;
        let dst_row = dy * (tw as usize) * 4;

        for dx in 0..tw as usize {
            let sx_f = (dx as f32 + 0.5) * sx_ratio - 0.5;
            let sx0 = (sx_f.floor() as i32).clamp(0, sw - 1) as usize;
            let sx1 = (sx0 + 1).min((sw - 1) as usize);
            let fx = (sx_f - sx0 as f32).clamp(0.0, 1.0);

            let i00 = row0 + sx0 * 4;
            let i10 = row0 + sx1 * 4;
            let i01 = row1 + sx0 * 4;
            let i11 = row1 + sx1 * 4;
            let di = dst_row + dx * 4;

            for c in 0..4 {
                let top = src[i00 + c] as f32 * (1.0 - fx) + src[i10 + c] as f32 * fx;
                let bot = src[i01 + c] as f32 * (1.0 - fx) + src[i11 + c] as f32 * fx;
                out[di + c] = (top * (1.0 - fy) + bot * fy).round() as u8;
            }
        }
    }
}

pub fn poll_cursor_shape() -> &'static str {
    unsafe {
        let mut ci = CURSORINFO {
            cbSize: std::mem::size_of::<CURSORINFO>() as u32,
            ..Default::default()
        };
        if GetCursorInfo(&mut ci).is_err() || (ci.flags.0 & CURSOR_SHOWING.0) == 0 {
            return "none";
        }
        let h = ci.hCursor;
        let pairs: &[(windows::core::PCWSTR, &str)] = &[
            (IDC_IBEAM, "text"),
            (IDC_HAND, "pointer"),
            (IDC_SIZEWE, "ew-resize"),
            (IDC_SIZENS, "ns-resize"),
            (IDC_SIZENWSE, "nwse-resize"),
            (IDC_SIZENESW, "nesw-resize"),
            (IDC_SIZEALL, "move"),
            (IDC_WAIT, "wait"),
            (IDC_APPSTARTING, "progress"),
            (IDC_CROSS, "crosshair"),
            (IDC_NO, "not-allowed"),
        ];
        for &(id, name) in pairs {
            if let Ok(loaded) = LoadCursorW(None, id) {
                if loaded == h {
                    return name;
                }
            }
        }
        let _ = POINT::default();
        let _ = HCURSOR::default();
        "default"
    }
}
