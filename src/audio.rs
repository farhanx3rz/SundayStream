use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::thread::JoinHandle;

use bytes::Bytes;
use opus1::{Application, Channels, OpusEncoder, SampleRate};
use tokio::sync::mpsc;
use windows::Win32::Media::Audio::{
    eConsole, eRender, IAudioCaptureClient, IAudioClient, IMMDeviceEnumerator, MMDeviceEnumerator,
    AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
    AUDCLNT_STREAMFLAGS_LOOPBACK, AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, WAVEFORMATEX,
    WAVE_FORMAT_PCM,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL,
    COINIT_MULTITHREADED,
};

pub struct AudioLoopback {
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl AudioLoopback {
    pub fn start(tx: mpsc::Sender<Bytes>) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);
        let handle = std::thread::Builder::new()
            .name("sunday-audio-loopback".into())
            .spawn(move || {
                unsafe {
                    let hr = CoInitializeEx(None, COINIT_MULTITHREADED);
                    while !stop_flag.load(Ordering::Acquire) {
                        let _ = run_loopback(&stop_flag, &tx);
                        if !stop_flag.load(Ordering::Acquire) {
                            std::thread::sleep(std::time::Duration::from_millis(250));
                        }
                    }
                    if hr.is_ok() {
                        CoUninitialize();
                    }
                }
            })
            .ok();
        Self { stop, handle }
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

unsafe fn run_loopback(stop: &AtomicBool, tx: &mpsc::Sender<Bytes>) -> Result<(), String> {
    let mut encoder = OpusEncoder::new(SampleRate::Hz48000, Channels::Stereo, Application::Audio)
        .map_err(|e| format!("OpusEncoder::new: {e:?}"))?;

    let enumerator: IMMDeviceEnumerator =
        CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
            .map_err(|e| format!("CoCreateInstance(MMDeviceEnumerator): {e}"))?;
    let device = enumerator
        .GetDefaultAudioEndpoint(eRender, eConsole)
        .map_err(|e| format!("GetDefaultAudioEndpoint: {e}"))?;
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

    while !stop.load(Ordering::Acquire) {
        let mut avail = capture.GetNextPacketSize().unwrap_or(0);
        if avail == 0 {
            std::thread::sleep(std::time::Duration::from_millis(5));
            continue;
        }
        while avail > 0 && !stop.load(Ordering::Acquire) {
            let mut data_ptr: *mut u8 = std::ptr::null_mut();
            let mut num_frames = 0u32;
            let mut flags = 0u32;
            if capture
                .GetBuffer(&mut data_ptr, &mut num_frames, &mut flags, None, None)
                .is_err()
            {
                break;
            }
            let samples = (num_frames as usize) * 2;
            if (flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)) != 0 || data_ptr.is_null() {
                pcm_f32.resize(pcm_f32.len() + samples, 0.0);
            } else {
                let i16_slice = std::slice::from_raw_parts(data_ptr as *const i16, samples);
                pcm_f32.extend(i16_slice.iter().map(|&s| (s as f32) / 32768.0));
            }
            let _ = capture.ReleaseBuffer(num_frames);

            while pcm_f32.len() >= 960 * 2 {
                if let Ok(len) = encoder.encode(&pcm_f32[..960 * 2], 960, &mut packet) {
                    if len > 0 {
                        let _ = tx.try_send(Bytes::copy_from_slice(&packet[..len]));
                    }
                }
                pcm_f32.drain(..960 * 2);
            }
            avail = capture.GetNextPacketSize().unwrap_or(0);
        }
    }

    let _ = audio_client.Stop();
    Ok(())
}
