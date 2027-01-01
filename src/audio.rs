use std::sync::{
    atomic::{AtomicBool, AtomicU64, Ordering},
    Arc,
};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use bytes::Bytes;
use opus1::{Application, Channels, OpusEncoder, SampleRate};
use tokio::sync::mpsc;
use windows::core::HRESULT;
use windows::Win32::Media::Audio::{
    eConsole, eRender, IAudioCaptureClient, IAudioClient, IMMDevice, IMMDeviceEnumerator,
    MMDeviceEnumerator, AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_E_DEVICE_INVALIDATED,
    AUDCLNT_E_SERVICE_NOT_RUNNING, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
    AUDCLNT_STREAMFLAGS_LOOPBACK, AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, WAVEFORMATEX,
    WAVE_FORMAT_PCM,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL,
    COINIT_MULTITHREADED,
};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum LoopbackExit {
    Stopped,
    DeviceChanged,
}

fn is_device_invalidated(hr: HRESULT) -> bool {
    hr == AUDCLNT_E_DEVICE_INVALIDATED || hr == AUDCLNT_E_SERVICE_NOT_RUNNING
}

fn should_reopen_for_device_change(active_id: &str, current_default_id: Option<&str>) -> bool {
    matches!(current_default_id, Some(next) if !next.is_empty() && next != active_id)
}

fn run_supervisor_loop<F>(
    stop: &AtomicBool,
    restarts: &AtomicU64,
    mut run_once: F,
    error_backoff: Duration,
) where
    F: FnMut() -> Result<LoopbackExit, String>,
{
    while !stop.load(Ordering::Acquire) {
        match run_once() {
            Ok(LoopbackExit::Stopped) => break,
            Ok(LoopbackExit::DeviceChanged) => {
                restarts.fetch_add(1, Ordering::Relaxed);
            }
            Err(e) => {
                eprintln!("[sunday_stream][audio] loopback error (restarting): {e}");
                restarts.fetch_add(1, Ordering::Relaxed);
                if !stop.load(Ordering::Acquire) && !error_backoff.is_zero() {
                    let deadline = Instant::now() + error_backoff;
                    while !stop.load(Ordering::Acquire) && Instant::now() < deadline {
                        std::thread::sleep(Duration::from_millis(25).min(error_backoff));
                    }
                }
            }
        }
    }
}

pub struct AudioLoopback {
    stop: Arc<AtomicBool>,
    #[allow(dead_code)]
    restarts: Arc<AtomicU64>,
    handle: Option<JoinHandle<()>>,
}

impl AudioLoopback {
    pub fn start(tx: mpsc::Sender<Bytes>) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let restarts = Arc::new(AtomicU64::new(0));
        let stop_flag = Arc::clone(&stop);
        let restart_count = Arc::clone(&restarts);
        let handle = std::thread::Builder::new()
            .name("sunday-audio-loopback".into())
            .spawn(move || unsafe {
                let hr = CoInitializeEx(None, COINIT_MULTITHREADED);
                run_supervisor_loop(
                    &stop_flag,
                    &restart_count,
                    || run_loopback(&stop_flag, &tx),
                    Duration::from_millis(250),
                );
                if hr.is_ok() {
                    CoUninitialize();
                }
            })
            .ok();
        Self {
            stop,
            restarts,
            handle,
        }
    }

    #[allow(dead_code)]
    pub fn restart_count(&self) -> u64 {
        self.restarts.load(Ordering::Relaxed)
    }

    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

impl Drop for AudioLoopback {
    fn drop(&mut self) {
        self.stop();
    }
}

unsafe fn get_device_id(device: &IMMDevice) -> Result<String, String> {
    let pwstr = device
        .GetId()
        .map_err(|e| format!("IMMDevice::GetId: {e}"))?;
    let id = pwstr.to_string().unwrap_or_default();
    if !pwstr.is_null() {
        CoTaskMemFree(Some(pwstr.0 as *const _));
    }
    Ok(id)
}

unsafe fn get_default_render_device_id(enumerator: &IMMDeviceEnumerator) -> Option<String> {
    let dev = enumerator
        .GetDefaultAudioEndpoint(eRender, eConsole)
        .ok()?;
    get_device_id(&dev).ok()
}

unsafe fn run_loopback(
    stop: &AtomicBool,
    tx: &mpsc::Sender<Bytes>,
) -> Result<LoopbackExit, String> {
    let mut encoder = OpusEncoder::new(SampleRate::Hz48000, Channels::Stereo, Application::Audio)
        .map_err(|e| format!("OpusEncoder::new: {e:?}"))?;

    let enumerator: IMMDeviceEnumerator =
        CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
            .map_err(|e| format!("CoCreateInstance(MMDeviceEnumerator): {e}"))?;
    let device = enumerator
        .GetDefaultAudioEndpoint(eRender, eConsole)
        .map_err(|e| format!("GetDefaultAudioEndpoint: {e}"))?;
    let active_id = get_device_id(&device)?;
    let audio_client: IAudioClient = device
        .Activate(CLSCTX_ALL, None)
        .map_err(|e| format!("Activate IAudioClient: {e}"))?;

    let mix_ptr = audio_client
        .GetMixFormat()
        .map_err(|e| format!("GetMixFormat: {e}"))?;
    if !mix_ptr.is_null() {
        CoTaskMemFree(Some(mix_ptr as *const _));
    }

    let wfx = WAVEFORMATEX {
        wFormatTag: WAVE_FORMAT_PCM as u16,
        nChannels: 2,
        nSamplesPerSec: 48_000,
        nAvgBytesPerSec: 48_000 * 4,
        nBlockAlign: 4,
        wBitsPerSample: 16,
        cbSize: 0,
    };

    let flags = AUDCLNT_STREAMFLAGS_LOOPBACK
        | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
        | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
    audio_client
        .Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 200_000, 0, &wfx, None)
        .map_err(|e| format!("IAudioClient::Initialize: {e}"))?;

    let capture: IAudioCaptureClient = audio_client
        .GetService()
        .map_err(|e| format!("GetService(IAudioCaptureClient): {e}"))?;
    audio_client
        .Start()
        .map_err(|e| format!("IAudioClient::Start: {e}"))?;

    let mut pcm_f32: Vec<f32> = Vec::with_capacity(960 * 2 * 4);
    let mut packet = [0u8; 1275];
    let mut last_device_check = Instant::now();

    while !stop.load(Ordering::Acquire) {
        let mut avail = match capture.GetNextPacketSize() {
            Ok(n) => n,
            Err(e) => {
                let _ = audio_client.Stop();
                let kind = if is_device_invalidated(e.code()) {
                    "device invalidated"
                } else {
                    "GetNextPacketSize"
                };
                return Err(format!("{kind}: {e}"));
            }
        };
        if avail == 0 {
            if last_device_check.elapsed() >= Duration::from_millis(250) {
                last_device_check = Instant::now();
                let current_id = get_default_render_device_id(&enumerator);
                if should_reopen_for_device_change(&active_id, current_id.as_deref()) {
                    eprintln!(
                        "[sunday_stream][audio] default render device changed ({active_id} -> {}), restarting",
                        current_id.as_deref().unwrap_or("")
                    );
                    let _ = audio_client.Stop();
                    return Ok(LoopbackExit::DeviceChanged);
                }
            }
            std::thread::sleep(Duration::from_millis(5));
            continue;
        }
        while avail > 0 && !stop.load(Ordering::Acquire) {
            let mut data_ptr: *mut u8 = std::ptr::null_mut();
            let mut num_frames = 0u32;
            let mut flags = 0u32;
            if let Err(e) = capture.GetBuffer(&mut data_ptr, &mut num_frames, &mut flags, None, None) {
                let _ = audio_client.Stop();
                return Err(format!("GetBuffer: {e}"));
            }
            let samples = (num_frames as usize) * 2;
            if (flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)) != 0 || data_ptr.is_null() {
                pcm_f32.resize(pcm_f32.len() + samples, 0.0);
            } else {
                let i16_slice = std::slice::from_raw_parts(data_ptr as *const i16, samples);
                pcm_f32.extend(i16_slice.iter().map(|&s| (s as f32) / 32768.0));
            }
            if let Err(e) = capture.ReleaseBuffer(num_frames) {
                let _ = audio_client.Stop();
                return Err(format!("ReleaseBuffer: {e}"));
            }

            while pcm_f32.len() >= 960 * 2 {
                if let Ok(len) = encoder.encode(&pcm_f32[..960 * 2], 960, &mut packet) {
                    if len > 0 {
                        let _ = tx.try_send(Bytes::copy_from_slice(&packet[..len]));
                    }
                }
                pcm_f32.drain(..960 * 2);
            }
            avail = match capture.GetNextPacketSize() {
                Ok(n) => n,
                Err(e) => {
                    let _ = audio_client.Stop();
                    let kind = if is_device_invalidated(e.code()) {
                        "device invalidated"
                    } else {
                        "GetNextPacketSize"
                    };
                    return Err(format!("{kind}: {e}"));
                }
            };
        }
    }

    let _ = audio_client.Stop();
    Ok(LoopbackExit::Stopped)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wasapi_invalidation_hresults_detected() {
        assert!(is_device_invalidated(AUDCLNT_E_DEVICE_INVALIDATED));
        assert!(is_device_invalidated(AUDCLNT_E_SERVICE_NOT_RUNNING));
        assert!(!is_device_invalidated(HRESULT(0)));
    }

    #[test]
    fn device_change_detection_rules() {
        assert!(!should_reopen_for_device_change("dev-a", Some("dev-a")));
        assert!(!should_reopen_for_device_change("dev-a", Some("")));
        assert!(!should_reopen_for_device_change("dev-a", None));
        assert!(should_reopen_for_device_change("dev-a", Some("dev-b")));
    }

    #[test]
    fn supervisor_recovers_from_mid_stream_device_switch_and_invalidation() {
        let stop = AtomicBool::new(false);
        let restarts = AtomicU64::new(0);
        let mut attempts = Vec::new();
        let mut step = 0u32;

        run_supervisor_loop(
            &stop,
            &restarts,
            || {
                step += 1;
                attempts.push(step);
                match step {
                    1 => Ok(LoopbackExit::DeviceChanged),
                    2 => Err("device invalidated: 0x88890004".to_string()),
                    _ => {
                        stop.store(true, Ordering::Release);
                        Ok(LoopbackExit::Stopped)
                    }
                }
            },
            Duration::from_millis(1),
        );

        assert_eq!(attempts, vec![1, 2, 3]);
        assert_eq!(restarts.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn live_wasapi_loopback_starts_and_stops_cleanly() {
        let (tx, _rx) = mpsc::channel::<Bytes>(8);
        let mut lb = AudioLoopback::start(tx);
        std::thread::sleep(Duration::from_millis(120));
        lb.stop();
    }
}
