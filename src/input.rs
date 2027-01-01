use std::collections::HashSet;
use std::time::Instant;

use windows::Win32::Foundation::POINT;
use windows::Win32::UI::Controls::{
    CreateSyntheticPointerDevice, DestroySyntheticPointerDevice, HSYNTHETICPOINTERDEVICE,
    POINTER_FEEDBACK_DEFAULT, POINTER_TYPE_INFO, POINTER_TYPE_INFO_0,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY,
    KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE, KEYEVENTF_UNICODE, MOUSEEVENTF_ABSOLUTE,
    MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN,
    MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP,
    MOUSEEVENTF_VIRTUALDESK, MOUSEEVENTF_WHEEL, MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, MOUSEINPUT,
    VIRTUAL_KEY,
};
use windows::Win32::UI::Input::Pointer::{
    InjectSyntheticPointerInput, POINTER_FLAG_DOWN, POINTER_FLAG_INCONTACT, POINTER_FLAG_INRANGE,
    POINTER_FLAG_UP, POINTER_FLAG_UPDATE, POINTER_INFO, POINTER_PEN_INFO,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetSystemMetrics, PT_PEN, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN,
    SM_YVIRTUALSCREEN,
};

use crate::protocol::RectBounds;

const MAX_INPUT_PACKET_BYTES: usize = 1024;
const MAX_UNICODE_TEXT_BYTES: usize = 256;

struct InputRateLimiter {
    tokens: f64,
    max_burst: f64,
    rate_per_sec: f64,
    last: Instant,
}

impl InputRateLimiter {
    fn new(rate_per_sec: f64, max_burst: f64) -> Self {
        Self {
            tokens: max_burst,
            max_burst,
            rate_per_sec,
            last: Instant::now(),
        }
    }

    fn allow_at(&mut self, now: Instant) -> bool {
        let elapsed = now.saturating_duration_since(self.last).as_secs_f64();
        self.last = now;
        self.tokens = (self.tokens + elapsed * self.rate_per_sec).min(self.max_burst);
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            true
        } else {
            false
        }
    }
}

pub struct InputInjector {
    bounds: RectBounds,
    last_move_seq: u32,
    has_move_seq: bool,
    held_scans: HashSet<u16>,
    held_buttons: u8,
    pen_device: Option<HSYNTHETICPOINTERDEVICE>,
    pen_init_tried: bool,
    pen_down: bool,
    last_pen_pos: (u16, u16),
    rate_limiter: InputRateLimiter,
}

// SAFETY: InputInjector owns its HSYNTHETICPOINTERDEVICE handle and is protected by a Mutex.
unsafe impl Send for InputInjector {}

impl Drop for InputInjector {
    fn drop(&mut self) {
        if let Some(dev) = self.pen_device.take() {
            unsafe {
                DestroySyntheticPointerDevice(dev);
            }
        }
    }
}

impl InputInjector {
    pub fn new(bounds: RectBounds) -> Self {
        Self {
            bounds,
            last_move_seq: 0,
            has_move_seq: false,
            held_scans: HashSet::new(),
            held_buttons: 0,
            pen_device: None,
            pen_init_tried: false,
            pen_down: false,
            last_pen_pos: (0, 0),
            rate_limiter: InputRateLimiter::new(1000.0, 200.0),
        }
    }

    pub fn set_bounds(&mut self, bounds: RectBounds) {
        self.bounds = bounds;
    }

    pub fn release_all(&mut self) {
        if self.pen_down {
            self.pen_down = false;
            let (nx, ny) = self.last_pen_pos;
            let _ = self.try_inject_pen(3, nx, ny, 0, 0, 0, false, false);
        }
        let scans: Vec<u16> = self.held_scans.drain().collect();
        for sc in scans {
            send_scancode(sc, false);
        }
        let btns = self.held_buttons;
        self.held_buttons = 0;
        for b in 0..5u8 {
            if (btns & (1 << b)) != 0 {
                send_mouse_button(b, false, 0, 0);
            }
        }
    }

    fn is_held_release(&self, data: &[u8]) -> bool {
        match data[0] {
            0x03 if data.len() >= 11 => {
                let btn = data[2];
                btn < 5 && (self.held_buttons & (1 << btn)) != 0
            }
            0x06 if data.len() >= 4 => {
                let code_len = data[3] as usize;
                if data.len() < 4 + code_len {
                    return false;
                }
                if let Ok(code) = std::str::from_utf8(&data[4..4 + code_len]) {
                    if let Some(sc) = lookup_scancode(code) {
                        return self.held_scans.contains(&sc);
                    }
                }
                false
            }
            0x09 if data.len() >= 20 => {
                let flags = data[1];
                if (flags & 0x03) != 3 {
                    return false;
                }
                let btn = if (flags & 0x04) != 0 { 2 } else { 0 };
                self.pen_down || (self.held_buttons & (1 << btn)) != 0
            }
            _ => false,
        }
    }

    fn allow_packet_at(&mut self, data: &[u8], now: Instant) -> bool {
        if data.is_empty() || data.len() > MAX_INPUT_PACKET_BYTES {
            return false;
        }
        if self.is_held_release(data) {
            return true;
        }
        self.rate_limiter.allow_at(now)
    }

    pub fn handle_binary(&mut self, data: &[u8]) -> bool {
        if !self.allow_packet_at(data, Instant::now()) {
            return false;
        }
        match data[0] {
            0x01 if data.len() >= 10 => {
                let nx = u16::from_le_bytes([data[2], data[3]]);
                let ny = u16::from_le_bytes([data[4], data[5]]);
                let seq = u32::from_le_bytes([data[6], data[7], data[8], data[9]]);
                if is_stale_move_seq(self.has_move_seq, self.last_move_seq, seq) {
                    return false;
                }
                self.last_move_seq = seq;
                self.has_move_seq = true;
                let (ax, ay) = self.map_abs(nx, ny);
                send_mouse_move(ax, ay);
                true
            }
            0x02 if data.len() >= 11 => {
                let btn = data[2];
                let nx = u16::from_le_bytes([data[3], data[4]]);
                let ny = u16::from_le_bytes([data[5], data[6]]);
                let (ax, ay) = self.map_abs(nx, ny);
                if btn < 5 {
                    self.held_buttons |= 1 << btn;
                }
                send_mouse_button(btn, true, ax, ay);
                true
            }
            0x03 if data.len() >= 11 => {
                let btn = data[2];
                let nx = u16::from_le_bytes([data[3], data[4]]);
                let ny = u16::from_le_bytes([data[5], data[6]]);
                let (ax, ay) = self.map_abs(nx, ny);
                if btn < 5 {
                    self.held_buttons &= !(1 << btn);
                }
                send_mouse_button(btn, false, ax, ay);
                true
            }
            0x04 if data.len() >= 15 => {
                let flags = data[2];
                let nx = u16::from_le_bytes([data[3], data[4]]);
                let ny = u16::from_le_bytes([data[5], data[6]]);
                let dx = f32::from_le_bytes([data[7], data[8], data[9], data[10]]);
                let dy = f32::from_le_bytes([data[11], data[12], data[13], data[14]]);
                if (flags & 0x02) != 0 {
                    let (ax, ay) = self.map_abs(nx, ny);
                    send_mouse_move(ax, ay);
                }
                let scale = if (flags & 0x01) != 0 {
                    1.0f32
                } else {
                    120.0f32
                };
                if dy.is_finite() && dy.abs() > 0.001 {
                    let delta = (-dy * scale).round().clamp(-32767.0, 32767.0) as i32;
                    send_wheel(false, delta);
                }
                if dx.is_finite() && dx.abs() > 0.001 {
                    let delta = (dx * scale).round().clamp(-32767.0, 32767.0) as i32;
                    send_wheel(true, delta);
                }
                true
            }
            0x05 | 0x06 if data.len() >= 4 => {
                let down = data[0] == 0x05;
                let code_len = data[3] as usize;
                if data.len() < 4 + code_len {
                    return false;
                }
                if let Ok(code) = std::str::from_utf8(&data[4..4 + code_len]) {
                    if let Some(sc) = lookup_scancode(code) {
                        if down {
                            self.held_scans.insert(sc);
                        } else {
                            self.held_scans.remove(&sc);
                        }
                        send_scancode(sc, down);
                        return true;
                    }
                }
                false
            }
            0x07 if data.len() >= 3 => {
                let byte_len = u16::from_le_bytes([data[1], data[2]]) as usize;
                if byte_len > MAX_UNICODE_TEXT_BYTES || data.len() < 3 + byte_len {
                    return false;
                }
                if let Ok(text) = std::str::from_utf8(&data[3..3 + byte_len]) {
                    send_unicode_text(text);
                    return true;
                }
                false
            }
            0x09 if data.len() >= 20 => {
                let flags = data[1];
                let phase = flags & 0x03;
                let nx = u16::from_le_bytes([data[2], data[3]]);
                let ny = u16::from_le_bytes([data[4], data[5]]);
                let pressure_raw = u16::from_le_bytes([data[6], data[7]]);
                let tilt_x = i16::from_le_bytes([data[8], data[9]]);
                let tilt_y = i16::from_le_bytes([data[10], data[11]]);
                let barrel = (flags & 0x04) != 0;
                let eraser = (flags & 0x08) != 0;
                self.last_pen_pos = (nx, ny);
                self.pen_down = phase == 1 || phase == 2;
                if self.try_inject_pen(phase, nx, ny, pressure_raw, tilt_x, tilt_y, barrel, eraser)
                {
                    return true;
                }
                let (ax, ay) = self.map_abs(nx, ny);
                let btn = if barrel { 2 } else { 0 };
                match phase {
                    1 => {
                        self.held_buttons |= 1 << btn;
                        send_mouse_button(btn, true, ax, ay);
                    }
                    3 => {
                        self.held_buttons &= !(1 << btn);
                        send_mouse_button(btn, false, ax, ay);
                    }
                    _ => send_mouse_move(ax, ay),
                }
                true
            }
            _ => false,
        }
    }

    fn map_abs(&self, nx: u16, ny: u16) -> (i32, i32) {
        let fx = (nx as f64) / 65535.0;
        let fy = (ny as f64) / 65535.0;
        let px = self.bounds.left as f64 + fx * (self.bounds.width() - 1).max(0) as f64;
        let py = self.bounds.top as f64 + fy * (self.bounds.height() - 1).max(0) as f64;
        unsafe {
            let vx = GetSystemMetrics(SM_XVIRTUALSCREEN) as f64;
            let vy = GetSystemMetrics(SM_YVIRTUALSCREEN) as f64;
            let vw = GetSystemMetrics(SM_CXVIRTUALSCREEN).max(1) as f64;
            let vh = GetSystemMetrics(SM_CYVIRTUALSCREEN).max(1) as f64;
            let ax = (((px - vx) + 0.5) * 65536.0 / vw)
                .round()
                .clamp(0.0, 65535.0) as i32;
            let ay = (((py - vy) + 0.5) * 65536.0 / vh)
                .round()
                .clamp(0.0, 65535.0) as i32;
            (ax, ay)
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn try_inject_pen(
        &mut self,
        phase: u8,
        nx: u16,
        ny: u16,
        pressure_raw: u16,
        tilt_x: i16,
        tilt_y: i16,
        barrel: bool,
        eraser: bool,
    ) -> bool {
        unsafe {
            if self.pen_device.is_none() && !self.pen_init_tried {
                self.pen_init_tried = true;
                self.pen_device =
                    CreateSyntheticPointerDevice(PT_PEN, 1, POINTER_FEEDBACK_DEFAULT).ok();
            }
            let Some(dev) = self.pen_device else {
                return false;
            };
            let px = self.bounds.left
                + (((nx as f64) / 65535.0) * (self.bounds.width() - 1).max(0) as f64).round()
                    as i32;
            let py = self.bounds.top
                + (((ny as f64) / 65535.0) * (self.bounds.height() - 1).max(0) as f64).round()
                    as i32;

            let mut pflags = POINTER_FLAG_INRANGE;
            match phase {
                1 => pflags |= POINTER_FLAG_DOWN | POINTER_FLAG_INCONTACT,
                2 => pflags |= POINTER_FLAG_UPDATE | POINTER_FLAG_INCONTACT,
                3 => pflags |= POINTER_FLAG_UP,
                _ => pflags |= POINTER_FLAG_UPDATE,
            }
            if barrel {
                pflags |= windows::Win32::UI::Input::Pointer::POINTER_FLAGS(0x0000_0020);
            }
            let mut pen_flags = 0u32;
            if barrel {
                pen_flags |= 0x01; // PEN_FLAG_BARREL
            }
            if eraser {
                pen_flags |= 0x04; // PEN_FLAG_ERASER
            }
            let pressure = ((pressure_raw as u32 * 1024) / 65535).min(1024);
            let tx = (tilt_x / 100).clamp(-90, 90) as i32;
            let ty = (tilt_y / 100).clamp(-90, 90) as i32;

            let pti = POINTER_TYPE_INFO {
                r#type: PT_PEN,
                Anonymous: POINTER_TYPE_INFO_0 {
                    penInfo: POINTER_PEN_INFO {
                        pointerInfo: POINTER_INFO {
                            pointerType: PT_PEN,
                            pointerId: 0,
                            frameId: 0,
                            pointerFlags: pflags,
                            sourceDevice: Default::default(),
                            hwndTarget: Default::default(),
                            ptPixelLocation: POINT { x: px, y: py },
                            ptHimetricLocation: POINT::default(),
                            ptPixelLocationRaw: POINT { x: px, y: py },
                            ptHimetricLocationRaw: POINT::default(),
                            dwTime: 0,
                            historyCount: 1,
                            InputData: 0,
                            dwKeyStates: 0,
                            PerformanceCount: 0,
                            ButtonChangeType: Default::default(),
                        },
                        penFlags: pen_flags,
                        penMask: 0x07, // PRESSURE | ROTATION | TILT_X | TILT_Y
                        pressure,
                        rotation: 0,
                        tiltX: tx,
                        tiltY: ty,
                    },
                },
            };
            InjectSyntheticPointerInput(dev, &[pti]).is_ok()
        }
    }
}

fn is_stale_move_seq(has_move_seq: bool, last_move_seq: u32, seq: u32) -> bool {
    has_move_seq && seq.wrapping_sub(last_move_seq) > 0x8000_0000
}

fn send_mouse_move(ax: i32, ay: i32) {
    let inp = INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx: ax,
                dy: ay,
                mouseData: 0,
                dwFlags: MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    };
    unsafe {
        let _ = SendInput(&[inp], std::mem::size_of::<INPUT>() as i32);
    }
}

fn send_mouse_button(btn: u8, down: bool, ax: i32, ay: i32) {
    let (flag, xdata) = match (btn, down) {
        (0, true) => (MOUSEEVENTF_LEFTDOWN, 0),
        (0, false) => (MOUSEEVENTF_LEFTUP, 0),
        (1, true) => (MOUSEEVENTF_MIDDLEDOWN, 0),
        (1, false) => (MOUSEEVENTF_MIDDLEUP, 0),
        (2, true) => (MOUSEEVENTF_RIGHTDOWN, 0),
        (2, false) => (MOUSEEVENTF_RIGHTUP, 0),
        (3, true) => (MOUSEEVENTF_XDOWN, 1),
        (3, false) => (MOUSEEVENTF_XUP, 1),
        (4, true) => (MOUSEEVENTF_XDOWN, 2),
        (4, false) => (MOUSEEVENTF_XUP, 2),
        _ => return,
    };
    let inp = INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx: ax,
                dy: ay,
                mouseData: xdata,
                dwFlags: flag | MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    };
    unsafe {
        let _ = SendInput(&[inp], std::mem::size_of::<INPUT>() as i32);
    }
}

fn send_wheel(horizontal: bool, delta: i32) {
    let inp = INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx: 0,
                dy: 0,
                mouseData: delta as u32,
                dwFlags: if horizontal {
                    MOUSEEVENTF_HWHEEL
                } else {
                    MOUSEEVENTF_WHEEL
                },
                time: 0,
                dwExtraInfo: 0,
            },
        },
    };
    unsafe {
        let _ = SendInput(&[inp], std::mem::size_of::<INPUT>() as i32);
    }
}

fn send_scancode(packed: u16, down: bool) {
    let ext = (packed & 0x80) != 0;
    let sc = packed & 0x7F;
    let mut flags = KEYEVENTF_SCANCODE;
    if ext {
        flags |= KEYEVENTF_EXTENDEDKEY;
    }
    if !down {
        flags |= KEYEVENTF_KEYUP;
    }
    let inp = INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(0),
                wScan: sc,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    };
    unsafe {
        let _ = SendInput(&[inp], std::mem::size_of::<INPUT>() as i32);
    }
}

fn send_unicode_text(text: &str) {
    let mut inputs = Vec::with_capacity(text.len() * 2);
    for unit in text.encode_utf16() {
        inputs.push(INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VIRTUAL_KEY(0),
                    wScan: unit,
                    dwFlags: KEYEVENTF_UNICODE,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        });
        inputs.push(INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VIRTUAL_KEY(0),
                    wScan: unit,
                    dwFlags: KEYEVENTF_UNICODE | KEYEVENTF_KEYUP,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        });
    }
    if !inputs.is_empty() {
        unsafe {
            let _ = SendInput(&inputs, std::mem::size_of::<INPUT>() as i32);
        }
    }
    let _ = POINT::default();
}

fn lookup_scancode(code: &str) -> Option<u16> {
    Some(match code {
        "Escape" => 0x01,
        "Digit1" => 0x02,
        "Digit2" => 0x03,
        "Digit3" => 0x04,
        "Digit4" => 0x05,
        "Digit5" => 0x06,
        "Digit6" => 0x07,
        "Digit7" => 0x08,
        "Digit8" => 0x09,
        "Digit9" => 0x0A,
        "Digit0" => 0x0B,
        "Minus" => 0x0C,
        "Equal" => 0x0D,
        "Backspace" => 0x0E,
        "Tab" => 0x0F,
        "KeyQ" => 0x10,
        "KeyW" => 0x11,
        "KeyE" => 0x12,
        "KeyR" => 0x13,
        "KeyT" => 0x14,
        "KeyY" => 0x15,
        "KeyU" => 0x16,
        "KeyI" => 0x17,
        "KeyO" => 0x18,
        "KeyP" => 0x19,
        "BracketLeft" => 0x1A,
        "BracketRight" => 0x1B,
        "Enter" => 0x1C,
        "ControlLeft" => 0x1D,
        "KeyA" => 0x1E,
        "KeyS" => 0x1F,
        "KeyD" => 0x20,
        "KeyF" => 0x21,
        "KeyG" => 0x22,
        "KeyH" => 0x23,
        "KeyJ" => 0x24,
        "KeyK" => 0x25,
        "KeyL" => 0x26,
        "Semicolon" => 0x27,
        "Quote" => 0x28,
        "Backquote" => 0x29,
        "ShiftLeft" => 0x2A,
        "Backslash" => 0x2B,
        "KeyZ" => 0x2C,
        "KeyX" => 0x2D,
        "KeyC" => 0x2E,
        "KeyV" => 0x2F,
        "KeyB" => 0x30,
        "KeyN" => 0x31,
        "KeyM" => 0x32,
        "Comma" => 0x33,
        "Period" => 0x34,
        "Slash" => 0x35,
        "ShiftRight" => 0x36,
        "NumpadMultiply" => 0x37,
        "AltLeft" => 0x38,
        "Space" => 0x39,
        "CapsLock" => 0x3A,
        "F1" => 0x3B,
        "F2" => 0x3C,
        "F3" => 0x3D,
        "F4" => 0x3E,
        "F5" => 0x3F,
        "F6" => 0x40,
        "F7" => 0x41,
        "F8" => 0x42,
        "F9" => 0x43,
        "F10" => 0x44,
        "NumLock" => 0x45 | 0x80,
        "ScrollLock" => 0x46,
        "Numpad7" => 0x47,
        "Numpad8" => 0x48,
        "Numpad9" => 0x49,
        "NumpadSubtract" => 0x4A,
        "Numpad4" => 0x4B,
        "Numpad5" => 0x4C,
        "Numpad6" => 0x4D,
        "NumpadAdd" => 0x4E,
        "Numpad1" => 0x4F,
        "Numpad2" => 0x50,
        "Numpad3" => 0x51,
        "Numpad0" => 0x52,
        "NumpadDecimal" => 0x53,
        "IntlBackslash" => 0x56,
        "F11" => 0x57,
        "F12" => 0x58,
        "NumpadEnter" => 0x1C | 0x80,
        "ControlRight" => 0x1D | 0x80,
        "NumpadDivide" => 0x35 | 0x80,
        "PrintScreen" => 0x37 | 0x80,
        "AltRight" => 0x38 | 0x80,
        "Home" => 0x47 | 0x80,
        "ArrowUp" => 0x48 | 0x80,
        "PageUp" => 0x49 | 0x80,
        "ArrowLeft" => 0x4B | 0x80,
        "ArrowRight" => 0x4D | 0x80,
        "End" => 0x4F | 0x80,
        "ArrowDown" => 0x50 | 0x80,
        "PageDown" => 0x51 | 0x80,
        "Insert" => 0x52 | 0x80,
        "Delete" => 0x53 | 0x80,
        "MetaLeft" | "OSLeft" => 0x5B | 0x80,
        "MetaRight" | "OSRight" => 0x5C | 0x80,
        "ContextMenu" => 0x5D | 0x80,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn rate_limiter_allows_burst_throttles_excess_and_refills() {
        let mut rl = InputRateLimiter::new(1000.0, 5.0);
        let t0 = Instant::now();
        for _ in 0..5 {
            assert!(rl.allow_at(t0));
        }
        assert!(!rl.allow_at(t0));
        assert!(rl.allow_at(t0 + Duration::from_millis(2)));
    }

    #[test]
    fn handle_binary_ignores_oversized_packet() {
        let bounds = RectBounds {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        };
        let mut inj = InputInjector::new(bounds);
        let oversized = vec![0x07u8; MAX_INPUT_PACKET_BYTES + 1];
        inj.handle_binary(&oversized);
        // Rate limiter should not even be consumed for rejected oversized packet
        assert!(inj.rate_limiter.tokens >= 199.9);
    }

    #[test]
    fn move_sequence_wraparound_and_out_of_order_rejection() {
        assert!(!is_stale_move_seq(false, 0, 1));
        assert!(!is_stale_move_seq(true, 10, 11));
        assert!(is_stale_move_seq(true, 10, 9));
        assert!(!is_stale_move_seq(true, u32::MAX, 0));
        assert!(is_stale_move_seq(true, 0, u32::MAX));
    }

    #[test]
    fn malformed_and_truncated_packets_rejected() {
        let bounds = RectBounds {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        };
        let mut inj = InputInjector::new(bounds);
        assert!(!inj.handle_binary(&[]));
        assert!(!inj.handle_binary(&[0x01, 0, 0])); // short move
        assert!(!inj.handle_binary(&[0x02, 0, 0])); // short btn down
        assert!(!inj.handle_binary(&[0x04, 0, 0])); // short wheel
        assert!(!inj.handle_binary(&[0x05, 0, 0, 4, b'K'])); // short key
        assert!(!inj.handle_binary(&[0x07, 10, 0, b'a'])); // short unicode
        assert!(!inj.handle_binary(&[0x09, 1, 0])); // short pen
        assert!(!inj.handle_binary(&[0xFF, 0, 0, 0])); // unknown opcode
    }

    #[test]
    fn held_release_events_bypass_rate_limiter_when_exhausted() {
        let bounds = RectBounds {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        };
        let mut inj = InputInjector::new(bounds);
        inj.rate_limiter.tokens = 0.0;
        let now = inj.rate_limiter.last;

        inj.held_buttons = 1 << 0;
        inj.held_scans.insert(lookup_scancode("KeyA").unwrap());
        inj.pen_down = true;

        // Non-release move packet must be throttled when bucket is empty.
        let move_pkt = [0x01u8; 10];
        assert!(!inj.allow_packet_at(&move_pkt, now));

        // Mouse-up for held button 0 bypasses; unheld button 2 does not.
        let mut mouse_up_held = [0x03u8; 11];
        mouse_up_held[2] = 0;
        assert!(inj.allow_packet_at(&mouse_up_held, now));
        let mut mouse_up_unheld = [0x03u8; 11];
        mouse_up_unheld[2] = 2;
        assert!(!inj.allow_packet_at(&mouse_up_unheld, now));

        // Key-up for held KeyA bypasses; unheld KeyB does not.
        let key_up_held = [0x06u8, 0, 0, 4, b'K', b'e', b'y', b'A'];
        assert!(inj.allow_packet_at(&key_up_held, now));
        let key_up_unheld = [0x06u8, 0, 0, 4, b'K', b'e', b'y', b'B'];
        assert!(!inj.allow_packet_at(&key_up_unheld, now));

        // Pen-up (phase 3) bypasses while pen_down is true; pen-move (phase 2) does not.
        let mut pen_up = [0u8; 20];
        pen_up[0] = 0x09;
        pen_up[1] = 3;
        assert!(inj.allow_packet_at(&pen_up, now));
        let mut pen_move = [0u8; 20];
        pen_move[0] = 0x09;
        pen_move[1] = 2;
        assert!(!inj.allow_packet_at(&pen_move, now));

        // Once pen_down and held_buttons are cleared, pen-up is no longer a held release.
        inj.pen_down = false;
        inj.held_buttons = 0;
        assert!(!inj.allow_packet_at(&pen_up, now));
    }
}
