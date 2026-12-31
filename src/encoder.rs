use std::time::Instant;

use openh264::encoder::{BitRate, Encoder as Oh264, EncoderConfig, FrameRate, UsageType};
use openh264::formats::YUVBuffer;
use windows::core::Interface;
use windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11Texture2D};
use windows::Win32::Media::MediaFoundation::{
    ICodecAPI, IMFActivate, IMFDXGIDeviceManager, IMFMediaBuffer, IMFMediaEventGenerator,
    IMFSample, IMFTransform, MFCreateDXGIDeviceManager, MFCreateDXGISurfaceBuffer,
    MFCreateMediaType, MFCreateMemoryBuffer, MFCreateSample, MFTEnumEx, MFVideoFormat_H264,
    MFVideoFormat_HEVC, MFVideoFormat_NV12, MFT_CATEGORY_VIDEO_ENCODER, MFT_ENUM_FLAG_HARDWARE,
    MFT_ENUM_FLAG_SORTANDFILTER, MFT_OUTPUT_DATA_BUFFER, MFT_REGISTER_TYPE_INFO,
    MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, MFT_MESSAGE_NOTIFY_START_OF_STREAM,
    MFT_MESSAGE_SET_D3D_MANAGER, METransformHaveOutput, METransformNeedInput, MF_EVENT_FLAG_NONE,
    MF_MT_AVG_BITRATE, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE,
    MF_MT_MAJOR_TYPE, MF_MT_MPEG2_PROFILE, MF_MT_SUBTYPE, MF_MT_TRANSFER_FUNCTION,
    MF_MT_VIDEO_PRIMARIES, MF_SA_D3D11_AWARE, MF_TRANSFORM_ASYNC, MF_TRANSFORM_ASYNC_UNLOCK,
    MFMediaType_Video, MFVideoInterlace_Progressive,
};
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::Variant::VARIANT;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum VideoCodec {
    H264,
    H265,
}

pub struct EncodedFrame {
    pub data: Vec<u8>,
    pub encode_seconds: f64,
}

pub fn probe_hardware_hevc() -> bool {
    unsafe {
        let output_info = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: MFVideoFormat_HEVC,
        };
        let mut activates_ptr: *mut Option<IMFActivate> = std::ptr::null_mut();
        let mut count = 0u32;
        if MFTEnumEx(
            MFT_CATEGORY_VIDEO_ENCODER,
            MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER,
            None,
            Some(&output_info),
            &mut activates_ptr,
            &mut count,
        )
        .is_err()
        {
            return false;
        }
        if !activates_ptr.is_null() {
            CoTaskMemFree(Some(activates_ptr as *const _));
        }
        count > 0
    }
}

pub struct MfGpuAsyncEncoder {
    mft: IMFTransform,
    event_gen: Option<IMFMediaEventGenerator>,
    codec_api: Option<ICodecAPI>,
    _dxgi_mgr: Option<IMFDXGIDeviceManager>,
    is_async: bool,
    need_input_credits: u32,
    codec: VideoCodec,
    width: i32,
    height: i32,
    fps: i32,
    bitrate_bps: u32,
    frame_index: u64,
}

unsafe impl Send for MfGpuAsyncEncoder {}

impl MfGpuAsyncEncoder {
    pub fn try_new(
        device: &ID3D11Device,
        vendor_id: u32,
        codec: VideoCodec,
        width: i32,
        height: i32,
        fps: i32,
        bitrate_bps: u32,
    ) -> Result<Self, String> {
        let w = (width & !1).max(2);
        let h = (height & !1).max(2);
        let rate = bitrate_bps.clamp(300_000, 50_000_000);
        let subtype = match codec {
            VideoCodec::H264 => MFVideoFormat_H264,
            VideoCodec::H265 => MFVideoFormat_HEVC,
        };

        unsafe {
            let output_info = MFT_REGISTER_TYPE_INFO {
                guidMajorType: MFMediaType_Video,
                guidSubtype: subtype,
            };
            let mut activates_ptr: *mut Option<IMFActivate> = std::ptr::null_mut();
            let mut count = 0u32;
            MFTEnumEx(
                MFT_CATEGORY_VIDEO_ENCODER,
                MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER,
                None,
                Some(&output_info),
                &mut activates_ptr,
                &mut count,
            )
            .map_err(|e| format!("MFTEnumEx hardware: {e}"))?;

            if count == 0 || activates_ptr.is_null() {
                return Err("No hardware MFT found".into());
            }

            let activates = std::slice::from_raw_parts(activates_ptr, count as usize);
            let mut selected = None;
            for act_opt in activates {
                let Some(act) = act_opt else { continue };
                let Ok(mft) = act.ActivateObject::<IMFTransform>() else {
                    continue;
                };
                let mut is_async = false;
                let mut d3d11_aware = false;
                if let Ok(attrs) = mft.GetAttributes() {
                    if attrs.GetUINT32(&MF_TRANSFORM_ASYNC).unwrap_or(0) != 0 {
                        is_async = true;
                        let _ = attrs.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1);
                    }
                    d3d11_aware = attrs.GetUINT32(&MF_SA_D3D11_AWARE).unwrap_or(0) != 0;
                }
                if !d3d11_aware {
                    continue;
                }

                let mut reset_token = 0u32;
                let mut mgr: Option<IMFDXGIDeviceManager> = None;
                if MFCreateDXGIDeviceManager(&mut reset_token, &mut mgr).is_err() {
                    continue;
                }
                let Some(mgr) = mgr else { continue };
                if mgr.ResetDevice(device, reset_token).is_err() {
                    continue;
                }
                if mft
                    .ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, mgr.as_raw() as usize)
                    .is_err()
                {
                    continue;
                }

                if Self::configure_mft(&mft, subtype, codec, vendor_id, w, h, fps, rate).is_ok() {
                    selected = Some((mft, mgr, is_async));
                    break;
                }
            }
            CoTaskMemFree(Some(activates_ptr as *const _));

            let (mft, dxgi_mgr, is_async) = selected.ok_or("No compatible D3D11 hardware MFT")?;
            let codec_api = mft.cast::<ICodecAPI>().ok();
            if let Some(api) = &codec_api {
                let _ = api.SetValue(&CODECAPI_AV_LOW_LATENCY_MODE, &VARIANT::from(true));
                let _ = api.SetValue(
                    &CODECAPI_AV_ENC_MPV_DEFAULT_B_PICTURE_COUNT,
                    &VARIANT::from(0u32),
                );
                let _ = api.SetValue(&CODECAPI_AV_ENC_COMMON_QUALITY_VS_SPEED, &VARIANT::from(50u32));
                // AMD AMF prefers CBR (0) for ultra-low-latency; NV/Intel use PeakConstrainedVBR (3)
                let rc_mode = if vendor_id == 0x1002 { 0u32 } else { 3u32 };
                let _ = api.SetValue(&CODECAPI_AV_ENC_COMMON_RATE_CONTROL_MODE, &VARIANT::from(rc_mode));
                let _ = api.SetValue(&CODECAPI_AV_ENC_COMMON_MEAN_BIT_RATE, &VARIANT::from(rate));
                let _ = api.SetValue(
                    &CODECAPI_AV_ENC_COMMON_MAX_BIT_RATE,
                    &VARIANT::from(rate.max(25_000_000)),
                );
                let _ = api.SetValue(
                    &CODECAPI_AV_ENC_COMMON_BUFFER_SIZE,
                    &VARIANT::from((rate / 2).max(200_000)),
                );
                let gop = (fps * if codec == VideoCodec::H265 { 60 } else { 4 }) as u32;
                let _ = api.SetValue(&CODECAPI_AV_ENC_MPV_GOP_SIZE, &VARIANT::from(gop));
            }

            let event_gen = if is_async {
                Some(
                    mft.cast::<IMFMediaEventGenerator>()
                        .map_err(|e| format!("cast IMFMediaEventGenerator: {e}"))?,
                )
            } else {
                None
            };

            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)
                .map_err(|e| format!("BEGIN_STREAMING: {e}"))?;
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)
                .map_err(|e| format!("START_OF_STREAM: {e}"))?;

            Ok(Self {
                mft,
                event_gen,
                codec_api,
                _dxgi_mgr: Some(dxgi_mgr),
                is_async,
                need_input_credits: if is_async { 0 } else { 1 },
                codec,
                width: w,
                height: h,
                fps,
                bitrate_bps: rate,
                frame_index: 0,
            })
        }
    }

    unsafe fn configure_mft(
        mft: &IMFTransform,
        subtype: windows::core::GUID,
        codec: VideoCodec,
        _vendor_id: u32,
        w: i32,
        h: i32,
        fps: i32,
        rate: u32,
    ) -> Result<(), String> {
        let out_type = MFCreateMediaType().map_err(|e| format!("out type: {e}"))?;
        out_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video).map_err(|e| format!("{e}"))?;
        out_type.SetGUID(&MF_MT_SUBTYPE, &subtype).map_err(|e| format!("{e}"))?;
        out_type.SetUINT32(&MF_MT_AVG_BITRATE, rate).map_err(|e| format!("{e}"))?;
        out_type
            .SetUINT64(&MF_MT_FRAME_SIZE, ((w as u64) << 32) | (h as u64))
            .map_err(|e| format!("{e}"))?;
        out_type
            .SetUINT64(&MF_MT_FRAME_RATE, ((fps as u64) << 32) | 1u64)
            .map_err(|e| format!("{e}"))?;
        out_type
            .SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
            .map_err(|e| format!("{e}"))?;
        let profile = match codec {
            VideoCodec::H264 => 77u32, // Main
            VideoCodec::H265 => 1u32,  // Main
        };
        let _ = out_type.SetUINT32(&MF_MT_MPEG2_PROFILE, profile);
        mft.SetOutputType(0, &out_type, 0)
            .map_err(|e| format!("SetOutputType: {e}"))?;

        let in_type = MFCreateMediaType().map_err(|e| format!("in type: {e}"))?;
        in_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video).map_err(|e| format!("{e}"))?;
        in_type.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12).map_err(|e| format!("{e}"))?;
        in_type
            .SetUINT64(&MF_MT_FRAME_SIZE, ((w as u64) << 32) | (h as u64))
            .map_err(|e| format!("{e}"))?;
        in_type
            .SetUINT64(&MF_MT_FRAME_RATE, ((fps as u64) << 32) | 1u64)
            .map_err(|e| format!("{e}"))?;
        in_type
            .SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
            .map_err(|e| format!("{e}"))?;
        // Use BT.709 transfer function (5) so AMD AMF does not reject sRGB on NV12
        let _ = in_type.SetUINT32(&MF_MT_VIDEO_PRIMARIES, 2); // BT.709
        let _ = in_type.SetUINT32(&MF_MT_TRANSFER_FUNCTION, 5); // 709
        mft.SetInputType(0, &in_type, 0)
            .map_err(|e| format!("SetInputType: {e}"))?;

        Ok(())
    }

    pub fn name(&self) -> &'static str {
        match self.codec {
            VideoCodec::H264 => "h264_mf_hardware",
            VideoCodec::H265 => "h265_mf_hardware",
        }
    }

    pub fn dimensions(&self) -> (i32, i32) {
        (self.width, self.height)
    }

    pub fn codec(&self) -> VideoCodec {
        self.codec
    }

    pub fn set_bitrate(&mut self, bps: u32) {
        let rate = bps.clamp(300_000, 50_000_000);
        if rate == self.bitrate_bps {
            return;
        }
        self.bitrate_bps = rate;
        if let Some(api) = &self.codec_api {
            unsafe {
                let _ = api.SetValue(&CODECAPI_AV_ENC_COMMON_MEAN_BIT_RATE, &VARIANT::from(rate));
                let _ = api.SetValue(
                    &CODECAPI_AV_ENC_COMMON_BUFFER_SIZE,
                    &VARIANT::from((rate / 2).max(200_000)),
                );
            }
        }
    }

    pub fn encode_gpu_nv12(
        &mut self,
        nv12_tex: &ID3D11Texture2D,
        force_keyframe: bool,
    ) -> Result<Option<EncodedFrame>, String> {
        let t0 = Instant::now();
        unsafe {
            if self.is_async {
                let eg = self.event_gen.as_ref().ok_or("Missing event generator")?;
                while self.need_input_credits == 0 {
                    let ev = eg
                        .GetEvent(MF_EVENT_FLAG_NONE)
                        .map_err(|e| format!("GetEvent(NeedInput): {e}"))?;
                    let ev_type = ev.GetType().map_err(|e| format!("ev.GetType: {e}"))?;
                    if ev_type == METransformNeedInput.0 as u32 {
                        self.need_input_credits += 1;
                    } else if ev_type == METransformHaveOutput.0 as u32 {
                        let _ = self.drain_one_output();
                    }
                }
                self.need_input_credits -= 1;
            }

            if force_keyframe {
                if let Some(api) = &self.codec_api {
                    let _ = api.SetValue(&CODECAPI_AV_ENC_VIDEO_FORCE_KEY_FRAME, &VARIANT::from(1u32));
                }
            }

            let sample: IMFSample = MFCreateSample().map_err(|e| format!("MFCreateSample: {e}"))?;
            let buf: IMFMediaBuffer =
                MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, nv12_tex, 0, false)
                    .map_err(|e| format!("MFCreateDXGISurfaceBuffer: {e}"))?;
            sample.AddBuffer(&buf).map_err(|e| format!("AddBuffer: {e}"))?;

            let dur_100ns = 10_000_000i64 / self.fps.max(1) as i64;
            let pts_100ns = (self.frame_index as i64) * dur_100ns;
            self.frame_index += 1;
            let _ = sample.SetSampleTime(pts_100ns);
            let _ = sample.SetSampleDuration(dur_100ns);

            self.mft
                .ProcessInput(0, &sample, 0)
                .map_err(|e| format!("ProcessInput: {e}"))?;

            if self.is_async {
                let eg = self.event_gen.as_ref().unwrap();
                loop {
                    let ev = eg
                        .GetEvent(MF_EVENT_FLAG_NONE)
                        .map_err(|e| format!("GetEvent(HaveOutput): {e}"))?;
                    let ev_type = ev.GetType().map_err(|e| format!("ev.GetType: {e}"))?;
                    if ev_type == METransformNeedInput.0 as u32 {
                        self.need_input_credits += 1;
                    } else if ev_type == METransformHaveOutput.0 as u32 {
                        let data = self.drain_one_output()?;
                        if data.is_empty() {
                            return Ok(None);
                        }
                        return Ok(Some(EncodedFrame {
                            data,
                            encode_seconds: t0.elapsed().as_secs_f64(),
                        }));
                    }
                }
            } else {
                let data = self.drain_one_output()?;
                if data.is_empty() {
                    return Ok(None);
                }
                Ok(Some(EncodedFrame {
                    data,
                    encode_seconds: t0.elapsed().as_secs_f64(),
                }))
            }
        }
    }

    unsafe fn drain_one_output(&self) -> Result<Vec<u8>, String> {
        let out_info = self
            .mft
            .GetOutputStreamInfo(0)
            .map_err(|e| format!("GetOutputStreamInfo: {e}"))?;
        let provides_samples = (out_info.dwFlags & 0x100) != 0;
        let out_sample = if !provides_samples {
            let s = MFCreateSample().map_err(|e| format!("out MFCreateSample: {e}"))?;
            let sz = out_info.cbSize.max(1024 * 1024);
            let b = MFCreateMemoryBuffer(sz).map_err(|e| format!("out buf: {e}"))?;
            s.AddBuffer(&b).map_err(|e| format!("out AddBuffer: {e}"))?;
            Some(s)
        } else {
            None
        };

        let mut out_buf = [MFT_OUTPUT_DATA_BUFFER {
            dwStreamID: 0,
            pSample: std::mem::ManuallyDrop::new(out_sample),
            dwStatus: 0,
            pEvents: std::mem::ManuallyDrop::new(None),
        }];
        let mut status = 0u32;
        match self.mft.ProcessOutput(0, &mut out_buf, &mut status) {
            Ok(()) => {}
            Err(e) if e.code().0 as u32 == 0xC00D6D72 => return Ok(Vec::new()),
            Err(e) => return Err(format!("ProcessOutput: {e}")),
        }

        let Some(res_sample) = std::mem::ManuallyDrop::into_inner(out_buf[0].pSample.clone()) else {
            return Ok(Vec::new());
        };
        let media_buf = res_sample
            .ConvertToContiguousBuffer()
            .map_err(|e| format!("ConvertToContiguousBuffer: {e}"))?;
        let mut out_ptr: *mut u8 = std::ptr::null_mut();
        let mut out_len = 0u32;
        media_buf
            .Lock(&mut out_ptr, None, Some(&mut out_len))
            .map_err(|e| format!("out Lock: {e}"))?;
        let data = std::slice::from_raw_parts(out_ptr, out_len as usize).to_vec();
        let _ = media_buf.Unlock();
        Ok(data)
    }
}

pub struct OpenH264Backend {
    encoder: Oh264,
    width: i32,
    height: i32,
    fps: i32,
    bitrate_bps: u32,
    yuv_buf: Vec<u8>,
}

impl OpenH264Backend {
    pub fn new(width: i32, height: i32, fps: i32, bitrate_bps: u32) -> Result<Self, String> {
        let w = (width & !1).max(2);
        let h = (height & !1).max(2);
        let cfg = EncoderConfig::new()
            .bitrate(BitRate::from_bps(bitrate_bps.clamp(300_000, 25_000_000)))
            .max_frame_rate(FrameRate::from_hz(fps.clamp(1, 120) as f32))
            .usage_type(UsageType::ScreenContentRealTime);
        let encoder = Oh264::with_api_config(openh264::OpenH264API::from_source(), cfg)
            .map_err(|e| format!("OpenH264 init: {e:?}"))?;
        let yuv_len = (w as usize * h as usize * 3) / 2;
        Ok(Self {
            encoder,
            width: w,
            height: h,
            fps,
            bitrate_bps,
            yuv_buf: vec![0u8; yuv_len],
        })
    }

    pub fn name(&self) -> &'static str {
        "h264_openh264"
    }

    pub fn dimensions(&self) -> (i32, i32) {
        (self.width, self.height)
    }

    pub fn set_bitrate(&mut self, bps: u32) {
        self.bitrate_bps = bps.clamp(300_000, 25_000_000);
    }

    pub fn encode_bgra(
        &mut self,
        bgra: &[u8],
        width: i32,
        height: i32,
        force_keyframe: bool,
    ) -> Result<Option<EncodedFrame>, String> {
        let t0 = Instant::now();
        let w = (width & !1).max(2);
        let h = (height & !1).max(2);
        if w != self.width || h != self.height {
            *self = Self::new(w, h, self.fps, self.bitrate_bps)?;
        }
        bgra_to_i420(bgra, w as usize, h as usize, &mut self.yuv_buf);
        if force_keyframe {
            self.encoder.force_intra_frame();
        }
        let yuv = YUVBuffer::from_vec(self.yuv_buf.clone(), w as usize, h as usize);
        let bs = self
            .encoder
            .encode(&yuv)
            .map_err(|e| format!("OpenH264 encode: {e:?}"))?;
        let bytes = bs.to_vec();
        if bytes.is_empty() {
            return Ok(None);
        }
        Ok(Some(EncodedFrame {
            data: bytes,
            encode_seconds: t0.elapsed().as_secs_f64(),
        }))
    }
}

fn bgra_to_i420(bgra: &[u8], w: usize, h: usize, i420: &mut [u8]) {
    let y_size = w * h;
    let uv_w = w / 2;
    let uv_size = uv_w * (h / 2);
    let (y_plane, rest) = i420.split_at_mut(y_size);
    let (u_plane, v_plane) = rest.split_at_mut(uv_size);

    for y in 0..h {
        let row = y * w * 4;
        let y_row = y * w;
        for x in 0..w {
            let p = row + x * 4;
            let b = bgra[p] as i32;
            let g = bgra[p + 1] as i32;
            let r = bgra[p + 2] as i32;
            let luma = ((47 * r + 157 * g + 16 * b + 128) >> 8) + 16;
            y_plane[y_row + x] = luma.clamp(16, 235) as u8;
        }
    }

    for y in (0..h).step_by(2) {
        let r0 = y * w * 4;
        let r1 = (y + 1) * w * 4;
        let uv_row = (y / 2) * uv_w;
        for x in (0..w).step_by(2) {
            let mut b_sum = 0i32;
            let mut g_sum = 0i32;
            let mut r_sum = 0i32;
            for p in [r0 + x * 4, r0 + (x + 1) * 4, r1 + x * 4, r1 + (x + 1) * 4] {
                b_sum += bgra[p] as i32;
                g_sum += bgra[p + 1] as i32;
                r_sum += bgra[p + 2] as i32;
            }
            let r = r_sum >> 2;
            let g = g_sum >> 2;
            let b = b_sum >> 2;
            let u = ((-26 * r - 86 * g + 112 * b + 128) >> 8) + 128;
            let v = ((112 * r - 102 * g - 10 * b + 128) >> 8) + 128;
            u_plane[uv_row + (x / 2)] = u.clamp(16, 240) as u8;
            v_plane[uv_row + (x / 2)] = v.clamp(16, 240) as u8;
        }
    }
}

const CODECAPI_AV_LOW_LATENCY_MODE: windows::core::GUID =
    windows::core::GUID::from_u128(0x9c27891a_ed7a_40e1_88e8_b22727a024ee);
const CODECAPI_AV_ENC_MPV_DEFAULT_B_PICTURE_COUNT: windows::core::GUID =
    windows::core::GUID::from_u128(0x8d390aac_dc5c_4200_b57f_814d04babab2);
const CODECAPI_AV_ENC_COMMON_QUALITY_VS_SPEED: windows::core::GUID =
    windows::core::GUID::from_u128(0x98332df8_03cd_476b_89fa_3f9e442dec9f);
const CODECAPI_AV_ENC_COMMON_RATE_CONTROL_MODE: windows::core::GUID =
    windows::core::GUID::from_u128(0x1c0608e9_370c_4710_8a58_cb6181c42423);
const CODECAPI_AV_ENC_COMMON_MEAN_BIT_RATE: windows::core::GUID =
    windows::core::GUID::from_u128(0xf7222374_2144_4815_b550_a37f8e12ee52);
const CODECAPI_AV_ENC_COMMON_MAX_BIT_RATE: windows::core::GUID =
    windows::core::GUID::from_u128(0x9651eae4_39b9_4ebf_85ef_d7f444ec7465);
const CODECAPI_AV_ENC_COMMON_BUFFER_SIZE: windows::core::GUID =
    windows::core::GUID::from_u128(0x0db96574_b6a4_4c8b_8106_3773de0310cd);
const CODECAPI_AV_ENC_MPV_GOP_SIZE: windows::core::GUID =
    windows::core::GUID::from_u128(0x95641b60_0c9e_4f9b_a0ed_d969994a7188);
const CODECAPI_AV_ENC_VIDEO_FORCE_KEY_FRAME: windows::core::GUID =
    windows::core::GUID::from_u128(0x398c1b98_8353_475a_9ef2_8f265d260345);
