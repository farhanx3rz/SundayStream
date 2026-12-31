use std::sync::mpsc;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::time::{Duration, Instant};

use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED,
};
use windows::Win32::UI::Accessibility::{
    CUIAutomation, IUIAutomation, UIA_IsPasswordPropertyId, UIA_IsTextPatternAvailablePropertyId,
    UIA_ValueIsReadOnlyPropertyId,
};

use crate::protocol::RectBounds;

pub struct TextFocusProbe {
    tx: mpsc::Sender<Option<RectBounds>>,
    stop: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl TextFocusProbe {
    pub fn start<F>(on_frame: F) -> Self
    where
        F: Fn([u8; 6]) + Send + 'static,
    {
        let (tx, rx) = mpsc::channel::<Option<RectBounds>>();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);

        let handle = std::thread::Builder::new()
            .name("sunday-uia-focus".into())
            .spawn(move || unsafe {
                let hr = CoInitializeEx(None, COINIT_MULTITHREADED);
                let uia: Option<IUIAutomation> =
                    CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER).ok();
                let mut pending: Option<(Instant, RectBounds)> = None;

                while !stop_flag.load(Ordering::Acquire) {
                    let timeout = match pending {
                        Some((due, _)) => due
                            .saturating_duration_since(Instant::now())
                            .min(Duration::from_millis(50)),
                        None => Duration::from_millis(100),
                    };
                    match rx.recv_timeout(timeout) {
                        Ok(Some(bounds)) => {
                            pending = Some((Instant::now() + Duration::from_millis(40), bounds));
                        }
                        Ok(None) => {
                            pending = None;
                        }
                        Err(mpsc::RecvTimeoutError::Timeout) => {}
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    }

                    if let Some((due, bounds)) = pending {
                        if Instant::now() >= due {
                            pending = None;
                            if let Some(ref auto) = uia {
                                if let Some(frame) = probe_once(auto, bounds) {
                                    on_frame(frame);
                                }
                            }
                        }
                    }
                }
                if hr.is_ok() {
                    CoUninitialize();
                }
            })
            .ok();

        Self { tx, stop, handle }
    }

    pub fn request(&self, bounds: RectBounds) {
        let _ = self.tx.send(Some(bounds));
    }

    pub fn cancel(&self) {
        let _ = self.tx.send(None);
    }
}

impl Drop for TextFocusProbe {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = self.tx.send(None);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

unsafe fn probe_once(uia: &IUIAutomation, bounds: RectBounds) -> Option<[u8; 6]> {
    let elem = uia.GetFocusedElement().ok()?;
    let is_text = elem
        .GetCurrentPropertyValue(UIA_IsTextPatternAvailablePropertyId)
        .ok()
        .and_then(|v| bool::try_from(&v).ok())
        .unwrap_or(false);
    let read_only = elem
        .GetCurrentPropertyValue(UIA_ValueIsReadOnlyPropertyId)
        .ok()
        .and_then(|v| bool::try_from(&v).ok())
        .unwrap_or(false);
    let is_pwd = elem
        .GetCurrentPropertyValue(UIA_IsPasswordPropertyId)
        .ok()
        .and_then(|v| bool::try_from(&v).ok())
        .unwrap_or(false);

    let editable = is_text && !read_only;
    let mut flags = if editable { 0x01u8 } else { 0x00u8 };
    if is_pwd {
        flags |= 0x02u8;
    }

    let mut nx = 0u16;
    let mut ny = 0u16;
    if editable {
        if let Ok(rc) = elem.CurrentBoundingRectangle() {
            let bw = bounds.width().max(1) as f64;
            let bh = bounds.height().max(1) as f64;
            let cx = ((rc.left + rc.right) as f64 * 0.5 - bounds.left as f64) / bw;
            let cy = ((rc.top + rc.bottom) as f64 * 0.5 - bounds.top as f64) / bh;
            if cx.is_finite() && cy.is_finite() {
                flags |= 0x04u8;
                nx = (cx.clamp(0.0, 1.0) * 65535.0).round() as u16;
                ny = (cy.clamp(0.0, 1.0) * 65535.0).round() as u16;
            }
        }
    }

    let nx_b = nx.to_le_bytes();
    let ny_b = ny.to_le_bytes();
    Some([0x17, flags, nx_b[0], nx_b[1], ny_b[0], ny_b[1]])
}
