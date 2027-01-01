use windows::core::Interface;
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Device, ID3D11Texture2D, ID3D11VideoContext, ID3D11VideoDevice, ID3D11VideoProcessor,
    ID3D11VideoProcessorEnumerator, ID3D11VideoProcessorInputView, ID3D11VideoProcessorOutputView,
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_TEXTURE2D_DESC,
    D3D11_USAGE_DEFAULT, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE, D3D11_VIDEO_PROCESSOR_COLOR_SPACE,
    D3D11_VIDEO_PROCESSOR_CONTENT_DESC, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC,
    D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC, D3D11_VIDEO_PROCESSOR_STREAM,
    D3D11_VIDEO_USAGE_PLAYBACK_NORMAL, D3D11_VPIV_DIMENSION_TEXTURE2D,
    D3D11_VPOV_DIMENSION_TEXTURE2D,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_NV12, DXGI_RATIONAL, DXGI_SAMPLE_DESC};

const POOL_SIZE: usize = 4;

pub struct GpuNv12Converter {
    device: ID3D11Device,
    video_device: ID3D11VideoDevice,
    video_ctx: ID3D11VideoContext,
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
    src_w: u32,
    src_h: u32,
    dst_w: u32,
    dst_h: u32,
    pool_tex: Vec<ID3D11Texture2D>,
    pool_ov: Vec<ID3D11VideoProcessorOutputView>,
    ring_idx: usize,
    cached_src: Option<ID3D11Texture2D>,
    cached_iv: Option<ID3D11VideoProcessorInputView>,
}

// SAFETY: GpuNv12Converter owns its D3D11VideoProcessor COM objects and is used on the single video thread.
unsafe impl Send for GpuNv12Converter {}

impl GpuNv12Converter {
    pub fn new(
        device: &ID3D11Device,
        src_w: u32,
        src_h: u32,
        dst_w: u32,
        dst_h: u32,
    ) -> Result<Self, String> {
        unsafe {
            let video_device: ID3D11VideoDevice = device
                .cast()
                .map_err(|e| format!("cast ID3D11VideoDevice: {e}"))?;
            let ctx = device
                .GetImmediateContext()
                .map_err(|e| format!("GetImmediateContext: {e}"))?;
            let video_ctx: ID3D11VideoContext = ctx
                .cast()
                .map_err(|e| format!("cast ID3D11VideoContext: {e}"))?;

            let enumerator = Self::create_enum(&video_device, src_w, src_h, dst_w, dst_h)?;
            let processor = video_device
                .CreateVideoProcessor(&enumerator, 0)
                .map_err(|e| format!("CreateVideoProcessor: {e}"))?;

            let mut conv = Self {
                device: device.clone(),
                video_device,
                video_ctx,
                enumerator,
                processor,
                src_w,
                src_h,
                dst_w,
                dst_h,
                pool_tex: Vec::with_capacity(POOL_SIZE),
                pool_ov: Vec::with_capacity(POOL_SIZE),
                ring_idx: 0,
                cached_src: None,
                cached_iv: None,
            };
            conv.configure_colorspace();
            conv.alloc_pool(dst_w, dst_h)?;
            Ok(conv)
        }
    }

    unsafe fn create_enum(
        vd: &ID3D11VideoDevice,
        sw: u32,
        sh: u32,
        dw: u32,
        dh: u32,
    ) -> Result<ID3D11VideoProcessorEnumerator, String> {
        let content = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: DXGI_RATIONAL {
                Numerator: 120,
                Denominator: 1,
            },
            InputWidth: sw,
            InputHeight: sh,
            OutputFrameRate: DXGI_RATIONAL {
                Numerator: 120,
                Denominator: 1,
            },
            OutputWidth: dw,
            OutputHeight: dh,
            Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
        };
        vd.CreateVideoProcessorEnumerator(&content)
            .map_err(|e| format!("CreateVideoProcessorEnumerator: {e}"))
    }

    unsafe fn configure_colorspace(&self) {
        // Bit 2 = YCbCr_Matrix (1 = BT.709), Bit 1 = RGB_Range (0 = full 0..255)
        let in_cs = D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: 1 << 2 };
        self.video_ctx
            .VideoProcessorSetStreamColorSpace(&self.processor, 0, &in_cs);

        // Bit 2 = BT.709, Bits 4..5 = Nominal_Range (1 = 16..235 studio range)
        let out_cs = D3D11_VIDEO_PROCESSOR_COLOR_SPACE {
            _bitfield: (1 << 2) | (1 << 4),
        };
        self.video_ctx
            .VideoProcessorSetOutputColorSpace(&self.processor, &out_cs);
    }

    unsafe fn alloc_pool(&mut self, w: u32, h: u32) -> Result<(), String> {
        self.pool_tex.clear();
        self.pool_ov.clear();
        for _ in 0..POOL_SIZE {
            let desc = D3D11_TEXTURE2D_DESC {
                Width: w,
                Height: h,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_NV12,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: (D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE).0 as u32,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            let mut tex = None;
            self.device
                .CreateTexture2D(&desc, None, Some(&mut tex))
                .map_err(|e| format!("CreateTexture2D NV12: {e}"))?;
            let tex = tex.ok_or("NV12 texture missing")?;

            let ov_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                ..Default::default()
            };
            let mut ov = None;
            self.video_device
                .CreateVideoProcessorOutputView(&tex, &self.enumerator, &ov_desc, Some(&mut ov))
                .map_err(|e| format!("CreateVideoProcessorOutputView: {e}"))?;
            let ov = ov.ok_or("NV12 output view missing")?;

            self.pool_tex.push(tex);
            self.pool_ov.push(ov);
        }
        self.ring_idx = 0;
        Ok(())
    }

    pub fn convert(
        &mut self,
        src_tex: &ID3D11Texture2D,
        src_w: u32,
        src_h: u32,
        dst_w: u32,
        dst_h: u32,
    ) -> Result<ID3D11Texture2D, String> {
        unsafe {
            if src_w != self.src_w
                || src_h != self.src_h
                || dst_w != self.dst_w
                || dst_h != self.dst_h
            {
                self.enumerator =
                    Self::create_enum(&self.video_device, src_w, src_h, dst_w, dst_h)?;
                self.processor = self
                    .video_device
                    .CreateVideoProcessor(&self.enumerator, 0)
                    .map_err(|e| format!("CreateVideoProcessor resize: {e}"))?;
                self.configure_colorspace();
                self.alloc_pool(dst_w, dst_h)?;
                self.src_w = src_w;
                self.src_h = src_h;
                self.dst_w = dst_w;
                self.dst_h = dst_h;
                self.cached_src = None;
                self.cached_iv = None;
            }

            let need_iv = match &self.cached_src {
                Some(prev) => prev.as_raw() != src_tex.as_raw(),
                None => true,
            };
            if need_iv {
                let iv_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                    ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                    ..Default::default()
                };
                let mut iv = None;
                self.video_device
                    .CreateVideoProcessorInputView(
                        src_tex,
                        &self.enumerator,
                        &iv_desc,
                        Some(&mut iv),
                    )
                    .map_err(|e| format!("CreateVideoProcessorInputView: {e}"))?;
                self.cached_src = Some(src_tex.clone());
                self.cached_iv = iv;
            }

            let src_rect = RECT {
                left: 0,
                top: 0,
                right: src_w as i32,
                bottom: src_h as i32,
            };
            let dst_rect = RECT {
                left: 0,
                top: 0,
                right: dst_w as i32,
                bottom: dst_h as i32,
            };
            self.video_ctx.VideoProcessorSetStreamSourceRect(
                &self.processor,
                0,
                true,
                Some(&src_rect),
            );
            self.video_ctx.VideoProcessorSetStreamDestRect(
                &self.processor,
                0,
                true,
                Some(&dst_rect),
            );
            self.video_ctx.VideoProcessorSetOutputTargetRect(
                &self.processor,
                true,
                Some(&dst_rect),
            );

            let idx = self.ring_idx;
            self.ring_idx = (self.ring_idx + 1) % POOL_SIZE;

            let iv = self.cached_iv.as_ref().ok_or("Input view missing")?;
            let stream = [D3D11_VIDEO_PROCESSOR_STREAM {
                Enable: true.into(),
                pInputSurface: std::mem::ManuallyDrop::new(Some(iv.clone())),
                ..Default::default()
            }];

            let res =
                self.video_ctx
                    .VideoProcessorBlt(&self.processor, &self.pool_ov[idx], 0, &stream);
            // Release ManuallyDrop input view reference
            let mut stream_mut = stream;
            let _ = std::mem::ManuallyDrop::take(&mut stream_mut[0].pInputSurface);
            res.map_err(|e| format!("VideoProcessorBlt: {e}"))?;

            Ok(self.pool_tex[idx].clone())
        }
    }
}
