use std::ffi::OsString;
use std::net::UdpSocket;
use std::os::windows::ffi::OsStringExt;

use windows::core::BOOL;
use windows::Win32::Foundation::{LPARAM, RECT};
use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIFactory1};
use windows::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, EnumDisplaySettingsW, GetMonitorInfoW, DEVMODEW, ENUM_CURRENT_SETTINGS,
    HDC, HMONITOR, MONITORINFOEXW,
};
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};

use crate::protocol::{DisplayInfo, RectBounds};

fn wide_slice_to_string(slice: &[u16]) -> String {
    let len = slice.iter().position(|&c| c == 0).unwrap_or(slice.len());
    OsString::from_wide(&slice[..len])
        .to_string_lossy()
        .into_owned()
}

pub fn computer_name() -> String {
    std::env::var("COMPUTERNAME")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "Sunday-PC".to_string())
}

fn primary_gpu_name() -> String {
    unsafe {
        if let Ok(factory) = CreateDXGIFactory1::<IDXGIFactory1>() {
            if let Ok(adapter) = factory.EnumAdapters1(0) {
                if let Ok(desc) = adapter.GetDesc1() {
                    return wide_slice_to_string(&desc.Description);
                }
            }
        }
    }
    "Unknown GPU".to_string()
}

struct EnumCtx {
    items: Vec<DisplayInfo>,
    default_gpu: String,
}

unsafe extern "system" fn enum_monitor_cb(
    hmon: HMONITOR,
    _hdc: HDC,
    _rect: *mut RECT,
    lparam: LPARAM,
) -> BOOL {
    let ctx = &mut *(lparam.0 as *mut EnumCtx);
    let mut mi = MONITORINFOEXW::default();
    mi.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
    if !GetMonitorInfoW(hmon, &mut mi.monitorInfo).as_bool() {
        return BOOL(1);
    }

    let dev_name = wide_slice_to_string(&mi.szDevice);
    let mut dm = DEVMODEW {
        dmSize: std::mem::size_of::<DEVMODEW>() as u16,
        ..Default::default()
    };
    let has_mode = EnumDisplaySettingsW(
        windows::core::PCWSTR(mi.szDevice.as_ptr()),
        ENUM_CURRENT_SETTINGS,
        &mut dm,
    )
    .as_bool();

    let rc = mi.monitorInfo.rcMonitor;
    let pw = if has_mode && dm.dmPelsWidth > 0 {
        dm.dmPelsWidth as i32
    } else {
        (rc.right - rc.left).max(2)
    };
    let ph = if has_mode && dm.dmPelsHeight > 0 {
        dm.dmPelsHeight as i32
    } else {
        (rc.bottom - rc.top).max(2)
    };
    let hz = if has_mode && dm.dmDisplayFrequency > 1 {
        dm.dmDisplayFrequency as i32
    } else {
        60
    };

    let mut dpi_x = 96u32;
    let mut dpi_y = 96u32;
    if GetDpiForMonitor(hmon, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y).is_err() || dpi_x == 0 {
        dpi_x = 96;
    }

    let logical_w = ((pw as i64 * 96) / dpi_x as i64).max(2) as i32;
    let logical_h = ((ph as i64 * 96) / dpi_x as i64).max(2) as i32;
    let primary = (mi.monitorInfo.dwFlags & 1) != 0;
    let idx = ctx.items.len();
    let id = format!("display-{idx}");
    let friendly = if dev_name.is_empty() {
        format!("Display {}", idx + 1)
    } else {
        dev_name.trim_start_matches(r"\\.\").to_string()
    };

    ctx.items.push(DisplayInfo {
        id,
        name: friendly,
        width: logical_w,
        height: logical_h,
        pixel_width: pw,
        pixel_height: ph,
        refresh_rate: hz,
        dpi: dpi_x as i32,
        primary,
        is_virtual: false,
        gpu: ctx.default_gpu.clone(),
        hdr: false,
        bounds: RectBounds {
            left: rc.left,
            top: rc.top,
            right: rc.left + pw,
            bottom: rc.top + ph,
        },
        hmonitor: hmon.0 as isize,
    });

    BOOL(1)
}

pub fn enumerate_displays() -> Vec<DisplayInfo> {
    let mut ctx = EnumCtx {
        items: Vec::new(),
        default_gpu: primary_gpu_name(),
    };
    unsafe {
        let _ = EnumDisplayMonitors(
            None,
            None,
            Some(enum_monitor_cb),
            LPARAM(&mut ctx as *mut EnumCtx as isize),
        );
    }
    ctx.items
}

pub fn collect_host_ips() -> Vec<String> {
    let mut ips = Vec::new();
    if let Ok(sock) = UdpSocket::bind("0.0.0.0:0") {
        if sock.connect("1.1.1.1:80").is_ok() {
            if let Ok(addr) = sock.local_addr() {
                let ip = addr.ip();
                if ip.is_ipv4() && !ip.is_loopback() {
                    ips.push(ip.to_string());
                }
            }
        }
    }
    if !ips.iter().any(|ip| ip == "127.0.0.1") {
        ips.push("127.0.0.1".to_string());
    }
    ips
}
