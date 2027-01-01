use std::time::Instant;

use openh264::encoder::{BitRate, Encoder as Oh264, EncoderConfig, FrameRate, UsageType};
use openh264::formats::YUVSlices;
use windows::core::Interface;
use windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11Texture2D};
use windows::Win32::Media::MediaFoundation::{
    ICodecAPI, IMFActivate, IMFDXGIDeviceManager, IMFMediaBuffer, IMFMediaEventGenerator,
    IMFSample, IMFTransform, METransformHaveOutput, METransformNeedInput,
    MFCreateDXGIDeviceManager, MFCreateDXGISurfaceBuffer, MFCreateMediaType, MFCreateMemoryBuffer,
    MFCreateSample, MFMediaType_Video, MFTEnumEx, MFVideoFormat_H264, MFVideoFormat_HEVC,
    MFVideoFormat_NV12, MFVideoInterlace_Progressive, MFT_CATEGORY_VIDEO_ENCODER,
    MFT_ENUM_FLAG_HARDWARE, MFT_ENUM_FLAG_SORTANDFILTER, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
    MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_MESSAGE_SET_D3D_MANAGER, MFT_OUTPUT_DATA_BUFFER,
    MFT_REGISTER_TYPE_INFO, MF_EVENT_FLAG_NONE, MF_MT_AVG_BITRATE, MF_MT_FRAME_RATE,
    MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE, MF_MT_MPEG2_PROFILE, MF_MT_SUBTYPE,
    MF_MT_TRANSFER_FUNCTION, MF_MT_VIDEO_PRIMARIES, MF_SA_D3D11_AWARE, MF_TRANSFORM_ASYNC,
    MF_TRANSFORM_ASYNC_UNLOCK,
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

// SAFETY: `ptr` is the CoTaskMemAlloc-allocated array of `count` IMFActivate pointers returned by MFTEnumEx.
unsafe fn free_mft_activates(ptr: *mut Option<IMFActivate>, count: u32) {
    if !ptr.is_null() {
        for i in 0..count as usize {
            std::ptr::drop_in_place(ptr.add(i));
        }
        CoTaskMemFree(Some(ptr as *const _));
    }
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
        free_mft_activates(activates_ptr, count);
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

// SAFETY: MfGpuAsyncEncoder owns its IMFTransform/ICodecAPI COM objects and is only driven on the video thread.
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
                free_mft_activates(activates_ptr, count);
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
            free_mft_activates(activates_ptr, count);

            let (mft, dxgi_mgr, is_async) = selected.ok_or("No compatible D3D11 hardware MFT")?;
            let codec_api = mft.cast::<ICodecAPI>().ok();
            if let Some(api) = &codec_api {
                Self::apply_codec_api_init(api, vendor_id, codec, fps, rate);
            } else {
                eprintln!("[sunday_stream][encoder] ICodecAPI unavailable on hardware MFT");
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

    unsafe fn apply_codec_api_init(
        api: &ICodecAPI,
        vendor_id: u32,
        codec: VideoCodec,
        fps: i32,
        rate: u32,
    ) {
        set_codec_api_value(
            api,
            "AVLowLatencyMode",
            &CODECAPI_AV_LOW_LATENCY_MODE,
            &VARIANT::from(true),
            "true",
        );
        set_codec_api_value(
            api,
            "AVEncMPVDefaultBPictureCount",
            &CODECAPI_AV_ENC_MPV_DEFAULT_B_PICTURE_COUNT,
            &VARIANT::from(0u32),
            "0",
        );
        set_codec_api_value(
            api,
            "AVEncCommonQualityVsSpeed",
            &CODECAPI_AV_ENC_COMMON_QUALITY_VS_SPEED,
            &VARIANT::from(50u32),
            "50",
        );
        let rc_mode = select_mf_rate_control_mode(vendor_id);
        set_codec_api_value(
            api,
            "AVEncCommonRateControlMode",
            &CODECAPI_AV_ENC_COMMON_RATE_CONTROL_MODE,
            &VARIANT::from(rc_mode),
            &rc_mode.to_string(),
        );
        set_codec_api_value(
            api,
            "AVEncCommonMeanBitRate",
            &CODECAPI_AV_ENC_COMMON_MEAN_BIT_RATE,
            &VARIANT::from(rate),
            &rate.to_string(),
        );
        set_codec_api_value(
            api,
            "AVEncCommonMaxBitRate",
            &CODECAPI_AV_ENC_COMMON_MAX_BIT_RATE,
            &VARIANT::from(rate),
            &rate.to_string(),
        );
        let vbv_bytes = compute_vbv_buffer_size_bytes(rate);
        set_codec_api_value(
            api,
            "AVEncCommonBufferSize",
            &CODECAPI_AV_ENC_COMMON_BUFFER_SIZE,
            &VARIANT::from(vbv_bytes),
            &vbv_bytes.to_string(),
        );
        let gop = (fps * if codec == VideoCodec::H265 { 60 } else { 4 }) as u32;
        set_codec_api_value(
            api,
            "AVEncMPVGOPSize",
            &CODECAPI_AV_ENC_MPV_GOP_SIZE,
            &VARIANT::from(gop),
            &gop.to_string(),
        );
    }

    #[allow(clippy::too_many_arguments)]
    unsafe fn configure_mft(
        mft: &IMFTransform,
        subtype: windows::core::GUID,
        codec: VideoCodec,
        vendor_id: u32,
        w: i32,
        h: i32,
        fps: i32,
        rate: u32,
    ) -> Result<(), String> {
        if let Ok(api) = mft.cast::<ICodecAPI>() {
            Self::apply_codec_api_init(&api, vendor_id, codec, fps, rate);
        }
        let out_type = MFCreateMediaType().map_err(|e| format!("out type: {e}"))?;
        out_type
            .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
            .map_err(|e| format!("{e}"))?;
        out_type
            .SetGUID(&MF_MT_SUBTYPE, &subtype)
            .map_err(|e| format!("{e}"))?;
        out_type
            .SetUINT32(&MF_MT_AVG_BITRATE, rate)
            .map_err(|e| format!("{e}"))?;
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
        in_type
            .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
            .map_err(|e| format!("{e}"))?;
        in_type
            .SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)
            .map_err(|e| format!("{e}"))?;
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

    pub fn set_bitrate(&mut self, bps: u32) {
        let rate = bps.clamp(300_000, 50_000_000);
        if rate == self.bitrate_bps {
            return;
        }
        let prev = self.bitrate_bps;
        self.bitrate_bps = rate;
        if let Some(api) = &self.codec_api {
            unsafe {
                if rate > prev {
                    set_codec_api_value(
                        api,
                        "AVEncCommonMaxBitRate",
                        &CODECAPI_AV_ENC_COMMON_MAX_BIT_RATE,
                        &VARIANT::from(rate),
                        &rate.to_string(),
                    );
                    set_codec_api_value(
                        api,
                        "AVEncCommonMeanBitRate",
                        &CODECAPI_AV_ENC_COMMON_MEAN_BIT_RATE,
                        &VARIANT::from(rate),
                        &rate.to_string(),
                    );
                } else {
                    set_codec_api_value(
                        api,
                        "AVEncCommonMeanBitRate",
                        &CODECAPI_AV_ENC_COMMON_MEAN_BIT_RATE,
                        &VARIANT::from(rate),
                        &rate.to_string(),
                    );
                    set_codec_api_value(
                        api,
                        "AVEncCommonMaxBitRate",
                        &CODECAPI_AV_ENC_COMMON_MAX_BIT_RATE,
                        &VARIANT::from(rate),
                        &rate.to_string(),
                    );
                }
                let vbv_bytes = compute_vbv_buffer_size_bytes(rate);
                set_codec_api_value(
                    api,
                    "AVEncCommonBufferSize",
                    &CODECAPI_AV_ENC_COMMON_BUFFER_SIZE,
                    &VARIANT::from(vbv_bytes),
                    &vbv_bytes.to_string(),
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
                    set_codec_api_value(
                        api,
                        "AVEncVideoForceKeyFrame",
                        &CODECAPI_AV_ENC_VIDEO_FORCE_KEY_FRAME,
                        &VARIANT::from(1u32),
                        "1",
                    );
                }
            }

            let sample: IMFSample = MFCreateSample().map_err(|e| format!("MFCreateSample: {e}"))?;
            let buf: IMFMediaBuffer =
                MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, nv12_tex, 0, false)
                    .map_err(|e| format!("MFCreateDXGISurfaceBuffer: {e}"))?;
            sample
                .AddBuffer(&buf)
                .map_err(|e| format!("AddBuffer: {e}"))?;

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
        let res = self.mft.ProcessOutput(0, &mut out_buf, &mut status);
        // Take ownership of both ManuallyDrop COM pointers immediately before any early return
        // so neither caller-allocated nor MFT-provided samples/events ever leak.
        let sample = std::mem::ManuallyDrop::take(&mut out_buf[0].pSample);
        let _events = std::mem::ManuallyDrop::take(&mut out_buf[0].pEvents);

        match res {
            Ok(()) => {}
            Err(e) if e.code().0 as u32 == 0xC00D6D72 => return Ok(Vec::new()),
            Err(e) => return Err(format!("ProcessOutput: {e}")),
        }

        let Some(res_sample) = sample else {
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

const OH264_ENCODER_OPTION_BITRATE: std::os::raw::c_int = 5;
const OH264_ENCODER_OPTION_MAX_BITRATE: std::os::raw::c_int = 6;
const OH264_SPATIAL_LAYER_0: std::os::raw::c_int = 0;
const OH264_SPATIAL_LAYER_ALL: std::os::raw::c_int = 4;

#[repr(C)]
struct OpenH264BitrateInfo {
    layer: std::os::raw::c_int,
    bitrate: std::os::raw::c_int,
}

pub struct OpenH264Backend {
    encoder: Oh264,
    width: i32,
    height: i32,
    fps: i32,
    bitrate_bps: u32,
    applied_bitrate_bps: u32,
    initialized: bool,
    yuv_buf: Vec<u8>,
}

impl OpenH264Backend {
    fn build_oh264(fps: i32, bitrate_bps: u32) -> Result<Oh264, String> {
        let cfg = EncoderConfig::new()
            .bitrate(BitRate::from_bps(bitrate_bps.clamp(300_000, 25_000_000)))
            .max_frame_rate(FrameRate::from_hz(fps.clamp(1, 120) as f32))
            .usage_type(UsageType::ScreenContentRealTime);
        Oh264::with_api_config(openh264::OpenH264API::from_source(), cfg)
            .map_err(|e| format!("OpenH264 init: {e:?}"))
    }

    pub fn new(width: i32, height: i32, fps: i32, bitrate_bps: u32) -> Result<Self, String> {
        let w = (width & !1).max(2);
        let h = (height & !1).max(2);
        let rate = bitrate_bps.clamp(300_000, 25_000_000);
        let encoder = Self::build_oh264(fps, rate)?;
        let yuv_len = (w as usize * h as usize * 3) / 2;
        Ok(Self {
            encoder,
            width: w,
            height: h,
            fps,
            bitrate_bps: rate,
            applied_bitrate_bps: rate,
            initialized: false,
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
        let rate = bps.clamp(300_000, 25_000_000);
        if rate == self.bitrate_bps && rate == self.applied_bitrate_bps {
            return;
        }
        self.bitrate_bps = rate;
        if !self.initialized {
            if let Ok(enc) = Self::build_oh264(self.fps, rate) {
                self.encoder = enc;
                self.applied_bitrate_bps = rate;
            }
            return;
        }
        self.apply_live_bitrate(rate);
    }

    fn apply_live_bitrate(&mut self, rate: u32) {
        let mut info_all = OpenH264BitrateInfo {
            layer: OH264_SPATIAL_LAYER_ALL,
            bitrate: rate as std::os::raw::c_int,
        };
        let mut info_l0 = OpenH264BitrateInfo {
            layer: OH264_SPATIAL_LAYER_0,
            bitrate: rate as std::os::raw::c_int,
        };

        let ok = unsafe {
            let raw = self.encoder.raw_api();
            if rate >= self.applied_bitrate_bps {
                let r1 = raw.set_option(
                    OH264_ENCODER_OPTION_MAX_BITRATE,
                    (&mut info_all as *mut OpenH264BitrateInfo).cast(),
                );
                let r2 = raw.set_option(
                    OH264_ENCODER_OPTION_MAX_BITRATE,
                    (&mut info_l0 as *mut OpenH264BitrateInfo).cast(),
                );
                let r3 = raw.set_option(
                    OH264_ENCODER_OPTION_BITRATE,
                    (&mut info_all as *mut OpenH264BitrateInfo).cast(),
                );
                let r4 = raw.set_option(
                    OH264_ENCODER_OPTION_BITRATE,
                    (&mut info_l0 as *mut OpenH264BitrateInfo).cast(),
                );
                r1 == 0 && r2 == 0 && r3 == 0 && r4 == 0
            } else {
                let r1 = raw.set_option(
                    OH264_ENCODER_OPTION_BITRATE,
                    (&mut info_l0 as *mut OpenH264BitrateInfo).cast(),
                );
                let r2 = raw.set_option(
                    OH264_ENCODER_OPTION_BITRATE,
                    (&mut info_all as *mut OpenH264BitrateInfo).cast(),
                );
                let r3 = raw.set_option(
                    OH264_ENCODER_OPTION_MAX_BITRATE,
                    (&mut info_l0 as *mut OpenH264BitrateInfo).cast(),
                );
                let r4 = raw.set_option(
                    OH264_ENCODER_OPTION_MAX_BITRATE,
                    (&mut info_all as *mut OpenH264BitrateInfo).cast(),
                );
                r1 == 0 && r2 == 0 && r3 == 0 && r4 == 0
            }
        };

        if ok {
            self.applied_bitrate_bps = rate;
        } else if let Ok(enc) = Self::build_oh264(self.fps, rate) {
            self.encoder = enc;
            self.initialized = false;
            self.applied_bitrate_bps = rate;
        }
    }

    #[cfg(test)]
    pub fn current_raw_bitrate(&mut self) -> Result<i32, i32> {
        let mut info = OpenH264BitrateInfo {
            layer: OH264_SPATIAL_LAYER_0,
            bitrate: 0,
        };
        let rc = unsafe {
            self.encoder.raw_api().get_option(
                OH264_ENCODER_OPTION_BITRATE,
                (&mut info as *mut OpenH264BitrateInfo).cast(),
            )
        };
        if rc == 0 {
            Ok(info.bitrate)
        } else {
            Err(rc)
        }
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
        let wu = w as usize;
        let hu = h as usize;
        let y_len = wu * hu;
        let uv_len = (wu / 2) * (hu / 2);
        let (y_plane, rest) = self.yuv_buf.split_at(y_len);
        let (u_plane, v_plane) = rest.split_at(uv_len);
        let yuv = YUVSlices::new((y_plane, u_plane, v_plane), (wu, hu), (wu, wu / 2, wu / 2));
        let bs = self
            .encoder
            .encode(&yuv)
            .map_err(|e| format!("OpenH264 encode: {e:?}"))?;
        self.initialized = true;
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

const AVENC_RATE_CONTROL_CBR: u32 = 0;
const AVENC_RATE_CONTROL_PEAK_CONSTRAINED_VBR: u32 = 1;

fn select_mf_rate_control_mode(vendor_id: u32) -> u32 {
    if vendor_id == 0x1002 {
        AVENC_RATE_CONTROL_CBR
    } else {
        AVENC_RATE_CONTROL_PEAK_CONSTRAINED_VBR
    }
}

fn compute_vbv_buffer_size_bytes(bitrate_bps: u32) -> u32 {
    // AVEncCommonBufferSize is in bytes; 0.5s of bitrate (bps / 16), floored at 64 KiB.
    (bitrate_bps / 16).max(65_536)
}

unsafe fn set_codec_api_value(
    api: &ICodecAPI,
    prop_name: &str,
    guid: &windows::core::GUID,
    val: &VARIANT,
    summary: &str,
) -> bool {
    match api.SetValue(guid, val) {
        Ok(()) => {
            eprintln!("[sunday_stream][encoder] ICodecAPI::SetValue({prop_name}={summary}) -> ok");
            true
        }
        Err(e) => {
            eprintln!(
                "[sunday_stream][encoder] ICodecAPI::SetValue({prop_name}={summary}) -> err: {e}"
            );
            false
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rtp_packetizer::is_keyframe;

    fn synthetic_bgra_frame(w: i32, h: i32, seed: u32) -> Vec<u8> {
        let mut buf = vec![0u8; (w as usize) * (h as usize) * 4];
        for y in 0..h as usize {
            for x in 0..w as usize {
                let idx = (y * (w as usize) + x) * 4;
                let s = seed as usize;
                buf[idx] = ((x * 7 + y * 3 + s * 13) & 0xFF) as u8;
                buf[idx + 1] = (((x * 11) ^ (y * 5) ^ (s * 29)) & 0xFF) as u8;
                buf[idx + 2] = ((x * 3 + y * 17 + s * 41) & 0xFF) as u8;
                buf[idx + 3] = 255;
            }
        }
        buf
    }

    #[test]
    fn openh264_encodes_valid_keyframe_and_resizes() {
        let mut enc = OpenH264Backend::new(320, 180, 60, 2_000_000).expect("openh264 init");
        let f0 = synthetic_bgra_frame(320, 180, 0);
        let out0 = enc
            .encode_bgra(&f0, 320, 180, true)
            .expect("encode 0")
            .expect("frame 0");
        assert!(is_keyframe(VideoCodec::H264, &out0.data));

        let f1 = synthetic_bgra_frame(480, 270, 1);
        let out1 = enc
            .encode_bgra(&f1, 480, 270, false)
            .expect("encode resize")
            .expect("frame 1");
        assert!(!out1.data.is_empty());
        assert_eq!(enc.dimensions(), (480, 270));
    }

    #[test]
    fn openh264_set_bitrate_updates_running_encoder() {
        let mut enc = OpenH264Backend::new(320, 180, 60, 4_000_000).expect("openh264 init");

        // Pre-init bitrate update
        enc.set_bitrate(3_500_000);
        assert_eq!(enc.bitrate_bps, 3_500_000);

        let mut high_bytes = 0usize;
        for i in 0..15u32 {
            let bgra = synthetic_bgra_frame(320, 180, i);
            if let Some(pkt) = enc
                .encode_bgra(&bgra, 320, 180, i == 0)
                .expect("encode high")
            {
                if i >= 5 {
                    high_bytes += pkt.data.len();
                }
            }
        }

        // Live drop to 300 kbps on the running encoder
        enc.set_bitrate(300_000);
        assert_eq!(enc.current_raw_bitrate(), Ok(300_000));

        let mut low_bytes = 0usize;
        for i in 15..35u32 {
            let bgra = synthetic_bgra_frame(320, 180, i);
            if let Some(pkt) = enc.encode_bgra(&bgra, 320, 180, false).expect("encode low") {
                if i >= 20 {
                    low_bytes += pkt.data.len();
                }
            }
        }
        let avg_high = high_bytes / 10;
        let avg_low = low_bytes / 15;
        assert!(avg_high > 0, "expected non-zero high bitrate output");
        assert!(
            avg_low < avg_high,
            "expected lower bitrate avg_low ({avg_low}) < avg_high ({avg_high})"
        );

        // Live increase back to 2 Mbps
        enc.set_bitrate(2_000_000);
        assert_eq!(enc.current_raw_bitrate(), Ok(2_000_000));
    }

    #[test]
    fn mf_rate_control_mode_selects_cbr_for_amd_and_peak_vbr_for_others() {
        assert_eq!(select_mf_rate_control_mode(0x1002), 0);
        assert_eq!(select_mf_rate_control_mode(0x10DE), 1);
        assert_eq!(select_mf_rate_control_mode(0x8086), 1);
        assert_eq!(select_mf_rate_control_mode(0), 1);
    }

    #[test]
    fn vbv_buffer_size_bytes_scales_with_cap() {
        assert_eq!(compute_vbv_buffer_size_bytes(15_000_000), 937_500);
        assert_eq!(compute_vbv_buffer_size_bytes(5_000_000), 312_500);
        assert_eq!(compute_vbv_buffer_size_bytes(300_000), 65_536);
    }
}
