//! GPU-accelerated D3D11 `BGRA8 → NV12` color converter using `ID3D11VideoProcessor`
//! and a 3-surface VRAM NV12 ring buffer feeding hardware Media Foundation MFTs directly via
//! `MFCreateDXGISurfaceBuffer` (Sunshine / Moonlight zero-CPU-color-conversion pattern).

#[cfg(windows)]
mod win_impl {
    use windows::core::Interface;
    use windows::Win32::Foundation::RECT;
    use windows::Win32::Graphics::Direct3D11::{
        ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D, ID3D11VideoContext,
        ID3D11VideoContext1, ID3D11VideoDevice, ID3D11VideoProcessor,
        ID3D11VideoProcessorEnumerator, ID3D11VideoProcessorInputView,
        ID3D11VideoProcessorOutputView, D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE,
        D3D11_TEX2D_VPIV, D3D11_TEX2D_VPOV, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
        D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE, D3D11_VIDEO_PROCESSOR_COLOR_SPACE,
        D3D11_VIDEO_PROCESSOR_CONTENT_DESC, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC,
        D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC,
        D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_STREAM,
        D3D11_VIDEO_USAGE_PLAYBACK_NORMAL, D3D11_VPIV_DIMENSION_TEXTURE2D,
        D3D11_VPOV_DIMENSION_TEXTURE2D,
    };
    use windows::Win32::Graphics::Dxgi::Common::{
        DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709, DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709,
        DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12, DXGI_RATIONAL, DXGI_SAMPLE_DESC,
    };
    use windows::Win32::Media::MediaFoundation::{
        IMF2DBuffer, IMFMediaBuffer, IMFSample, MFCreateDXGISurfaceBuffer, MFCreateSample,
    };

    use crate::error::HostError;

    // 8-slot VRAM ring keeps async hardware MFT queued inputs (including 4-attempt startup prefill)
    // isolated from the next VideoProcessorBlt without overwriting in-flight surfaces.
    const NV12_RING_LEN: usize = 8;

    /// Reads the live COM reference count of `buf` via `AddRef` + `Release` without QueryInterface.
    unsafe fn buffer_refcount(buf: &IMFMediaBuffer) -> u32 {
        let raw = buf.as_raw();
        if raw.is_null() {
            return 0;
        }
        let vtbl = *(raw as *const *const windows::core::IUnknown_Vtbl);
        let _ = ((*vtbl).AddRef)(raw);
        ((*vtbl).Release)(raw)
    }

    struct Nv12RingSlot {
        _nv12_tex: ID3D11Texture2D,
        out_view: ID3D11VideoProcessorOutputView,
        buffer: IMFMediaBuffer,
        contig_len: u32,
        baseline_refcount: u32,
    }

    /// Hardware D3D11 `ID3D11VideoProcessor` converting `BGRA8` frames directly into a ring of
    /// `DXGI_FORMAT_NV12` VRAM textures in BT.709 limited-range color space for zero-readback
    /// hardware MFT encoding (`MFCreateDXGISurfaceBuffer`).
    pub struct GpuBgraToNv12 {
        device: ID3D11Device,
        context: ID3D11DeviceContext,
        video_context: ID3D11VideoContext,
        _video_device: ID3D11VideoDevice,
        _enumerator: ID3D11VideoProcessorEnumerator,
        processor: ID3D11VideoProcessor,
        bgra_upload: ID3D11Texture2D,
        bgra_input_view: ID3D11VideoProcessorInputView,
        external_input_views: Vec<(
            std::sync::Weak<crate::capture::GpuCapturedSurface>,
            usize,
            ID3D11VideoProcessorInputView,
        )>,
        nv12_ring: Vec<Nv12RingSlot>,
        ring_idx: usize,
        src_width: u32,
        src_height: u32,
        dst_width: u32,
        dst_height: u32,
    }

    impl GpuBgraToNv12 {
        /// Creates a D3D11 GPU `BGRA8 → NV12` video processor bound to `device`, supporting
        /// arbitrary GPU-accelerated scaling from `(src_width, src_height)` to `(dst_width, dst_height)`.
        ///
        /// # Safety
        /// `device` must be a valid, multithread-protected D3D11 device created with
        /// `D3D11_CREATE_DEVICE_VIDEO_SUPPORT` and `D3D11_CREATE_DEVICE_BGRA_SUPPORT`.
        pub(crate) unsafe fn new(
            device: &ID3D11Device,
            src_width: u16,
            src_height: u16,
            dst_width: u16,
            dst_height: u16,
            fps: u8,
        ) -> Result<Self, HostError> {
            let sw = src_width as u32;
            let sh = src_height as u32;
            let dw = dst_width as u32;
            let dh = dst_height as u32;
            let context = device
                .GetImmediateContext()
                .map_err(|e| HostError::Encode(format!("D3D11 GetImmediateContext failed: {e}")))?;
            let video_device: ID3D11VideoDevice = device
                .cast()
                .map_err(|e| HostError::Encode(format!("ID3D11VideoDevice cast failed: {e}")))?;
            let video_context: ID3D11VideoContext = context
                .cast()
                .map_err(|e| HostError::Encode(format!("ID3D11VideoContext cast failed: {e}")))?;

            let content_desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
                InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                InputFrameRate: DXGI_RATIONAL {
                    Numerator: fps.max(1) as u32,
                    Denominator: 1,
                },
                InputWidth: sw,
                InputHeight: sh,
                OutputFrameRate: DXGI_RATIONAL {
                    Numerator: fps.max(1) as u32,
                    Denominator: 1,
                },
                OutputWidth: dw,
                OutputHeight: dh,
                Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
            };

            let enumerator = video_device
                .CreateVideoProcessorEnumerator(&content_desc)
                .map_err(|e| {
                    HostError::Encode(format!("CreateVideoProcessorEnumerator failed: {e}"))
                })?;
            let processor = video_device
                .CreateVideoProcessor(&enumerator, 0)
                .map_err(|e| HostError::Encode(format!("CreateVideoProcessor failed: {e}")))?;

            // Configure exact RGB full-range (0-255) -> BT.709 YCbCr studio-range (16-235) + progressive input.
            video_context.VideoProcessorSetStreamFrameFormat(
                &processor,
                0,
                D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            );
            if let Ok(vc1) = video_context.cast::<ID3D11VideoContext1>() {
                vc1.VideoProcessorSetStreamColorSpace1(
                    &processor,
                    0,
                    DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709,
                );
                vc1.VideoProcessorSetOutputColorSpace1(
                    &processor,
                    DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709,
                );
            } else {
                // RGB_Range=0 (Full 0-255), Nominal_Range bits 4..5 = 2 (0_255 explicit full range).
                let in_cs = D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: 2 << 4 };
                // YCbCr_Matrix bit 2 = 1 (BT.709), Nominal_Range bits 4..5 = 1 (16-235 studio).
                let out_cs = D3D11_VIDEO_PROCESSOR_COLOR_SPACE {
                    _bitfield: (1 << 2) | (1 << 4),
                };
                video_context.VideoProcessorSetStreamColorSpace(&processor, 0, &in_cs);
                video_context.VideoProcessorSetOutputColorSpace(&processor, &out_cs);
            }
            video_context.VideoProcessorSetStreamAutoProcessingMode(&processor, 0, false);

            let src_rect = RECT {
                left: 0,
                top: 0,
                right: sw as i32,
                bottom: sh as i32,
            };
            let dst_rect = RECT {
                left: 0,
                top: 0,
                right: dw as i32,
                bottom: dh as i32,
            };
            video_context.VideoProcessorSetStreamSourceRect(&processor, 0, true, Some(&src_rect));
            video_context.VideoProcessorSetStreamDestRect(&processor, 0, true, Some(&dst_rect));
            video_context.VideoProcessorSetOutputTargetRect(&processor, true, Some(&dst_rect));

            // Default-usage BGRA8 input texture updated via `UpdateSubresource`. Intel QSV D3D11
            // video drivers reject `BIND_SHADER_RESOURCE`-only textures with `E_INVALIDARG` on
            // `CreateVideoProcessorInputView`, so probe MSDN-sanctioned `BindFlags` candidates
            // (`0`, `RENDER_TARGET`, `RENDER_TARGET | SHADER_RESOURCE`, `SHADER_RESOURCE`).
            let vpiv_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                FourCC: 0,
                ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_VPIV {
                        MipSlice: 0,
                        ArraySlice: 0,
                    },
                },
            };
            let bind_candidates = [
                0u32,
                D3D11_BIND_RENDER_TARGET.0 as u32,
                (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
                D3D11_BIND_SHADER_RESOURCE.0 as u32,
            ];
            let mut created_input: Option<(ID3D11Texture2D, ID3D11VideoProcessorInputView)> = None;
            let mut last_err = String::new();
            for bind_flags in bind_candidates {
                let bgra_desc = D3D11_TEXTURE2D_DESC {
                    Width: sw,
                    Height: sh,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    Usage: D3D11_USAGE_DEFAULT,
                    BindFlags: bind_flags,
                    CPUAccessFlags: 0,
                    MiscFlags: 0,
                };
                let mut tex_opt = None;
                if let Err(e) = device.CreateTexture2D(&bgra_desc, None, Some(&mut tex_opt)) {
                    last_err = format!("CreateTexture2D(BGRA bind={bind_flags:#x}) failed: {e}");
                    continue;
                }
                let Some(tex) = tex_opt else {
                    last_err = format!("CreateTexture2D(BGRA bind={bind_flags:#x}) returned None");
                    continue;
                };
                let mut view_opt = None;
                match video_device.CreateVideoProcessorInputView(
                    &tex,
                    &enumerator,
                    &vpiv_desc,
                    Some(&mut view_opt),
                ) {
                    Ok(()) => {
                        if let Some(view) = view_opt {
                            created_input = Some((tex, view));
                            break;
                        }
                        last_err = format!(
                            "CreateVideoProcessorInputView(bind={bind_flags:#x}) returned None"
                        );
                    }
                    Err(e) => {
                        last_err = format!(
                            "CreateVideoProcessorInputView(bind={bind_flags:#x}) failed: {e}"
                        );
                    }
                }
            }
            let (bgra_upload, bgra_input_view) =
                created_input.ok_or(HostError::Encode(last_err))?;

            // Ring of 3 GPU-local NV12 textures so async hardware MFT never races with our next Blt.
            let nv12_desc = D3D11_TEXTURE2D_DESC {
                Width: dw,
                Height: dh,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_NV12,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            let vpov_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
                },
            };

            let mut nv12_ring = Vec::with_capacity(NV12_RING_LEN);
            for _ in 0..NV12_RING_LEN {
                let mut nv12_tex = None;
                device
                    .CreateTexture2D(&nv12_desc, None, Some(&mut nv12_tex))
                    .map_err(|e| HostError::Encode(format!("CreateTexture2D(NV12) failed: {e}")))?;
                let nv12_tex = nv12_tex
                    .ok_or_else(|| HostError::Encode("CreateTexture2D(NV12) returned None".into()))?;
                let mut out_view = None;
                video_device
                    .CreateVideoProcessorOutputView(
                        &nv12_tex,
                        &enumerator,
                        &vpov_desc,
                        Some(&mut out_view),
                    )
                    .map_err(|e| {
                        HostError::Encode(format!("CreateVideoProcessorOutputView failed: {e}"))
                    })?;
                let out_view = out_view.ok_or_else(|| {
                    HostError::Encode("CreateVideoProcessorOutputView returned None".into())
                })?;
                let buffer =
                    MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, &nv12_tex, 0, false)
                        .map_err(|e| {
                            HostError::Encode(format!("MFCreateDXGISurfaceBuffer failed: {e}"))
                        })?;
                let contig_len = buffer
                    .cast::<IMF2DBuffer>()
                    .ok()
                    .and_then(|b2d| b2d.GetContiguousLength().ok())
                    .unwrap_or((dw * dh * 3) / 2);
                let _ = buffer.SetCurrentLength(contig_len);
                let baseline_refcount = buffer_refcount(&buffer).max(1);
                nv12_ring.push(Nv12RingSlot {
                    _nv12_tex: nv12_tex,
                    out_view,
                    buffer,
                    contig_len,
                    baseline_refcount,
                });
            }

            Ok(Self {
                device: device.clone(),
                context,
                video_context,
                _video_device: video_device,
                _enumerator: enumerator,
                processor,
                bgra_upload,
                bgra_input_view,
                external_input_views: Vec::with_capacity(8),
                nv12_ring,
                ring_idx: 0,
                src_width: sw,
                src_height: sh,
                dst_width: dw,
                dst_height: dh,
            })
        }

        pub(crate) fn device(&self) -> &ID3D11Device {
            &self.device
        }

        pub(crate) fn dims(&self) -> (u16, u16, u16, u16) {
            (
                self.src_width as u16,
                self.src_height as u16,
                self.dst_width as u16,
                self.dst_height as u16,
            )
        }

        /// Finds an NV12 ring slot whose `IMFMediaBuffer` is no longer held by the async MFT,
        /// briefly waiting up to 5 ms before failing so live VRAM surfaces are never aliased.
        unsafe fn acquire_free_ring_slot(&mut self) -> Result<usize, HostError> {
            let len = self.nv12_ring.len();
            for wait_round in 0..6 {
                for offset in 0..len {
                    let idx = (self.ring_idx + offset) % len;
                    let slot = &self.nv12_ring[idx];
                    if buffer_refcount(&slot.buffer) <= slot.baseline_refcount {
                        self.ring_idx = (idx + 1) % len;
                        return Ok(idx);
                    }
                }
                if wait_round < 5 {
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
            }
            Err(HostError::Encode(
                "NV12 VRAM ring exhausted (all slots still in flight in async MFT)".into(),
            ))
        }

        /// Builds a fresh `IMFSample` wrapper around `slot` so in-flight samples never have their
        /// timestamps mutated or get re-submitted to `ProcessInput`.
        unsafe fn build_sample_for_slot(
            &self,
            slot_idx: usize,
            pts_100ns: i64,
            duration_100ns: i64,
        ) -> Result<IMFSample, HostError> {
            let slot = &self.nv12_ring[slot_idx];
            let _ = slot.buffer.SetCurrentLength(slot.contig_len);
            let sample = MFCreateSample()
                .map_err(|e| HostError::Encode(format!("MFCreateSample(DXGI) failed: {e}")))?;
            sample
                .AddBuffer(&slot.buffer)
                .map_err(|e| HostError::Encode(format!("AddBuffer(DXGI) failed: {e}")))?;
            sample
                .SetSampleTime(pts_100ns)
                .map_err(|e| HostError::Encode(format!("SetSampleTime(DXGI) failed: {e}")))?;
            sample
                .SetSampleDuration(duration_100ns)
                .map_err(|e| HostError::Encode(format!("SetSampleDuration(DXGI) failed: {e}")))?;
            Ok(sample)
        }

        /// Uploads CPU BGRA bytes once into `self.bgra_upload` so async prefill retries can call
        /// [`Self::convert_uploaded_to_nv12_sample`] without repeating the PCIe upload.
        pub(crate) unsafe fn upload_bgra(
            &self,
            bgra: &[u8],
            src_stride: usize,
        ) -> Result<(), HostError> {
            let row_bytes = (self.src_width as usize) * 4;
            let h = self.src_height as usize;
            if src_stride < row_bytes || bgra.len() < src_stride.saturating_mul(h) {
                return Err(HostError::Encode("GPU BGRA buffer too small".into()));
            }
            self.context.UpdateSubresource(
                &self.bgra_upload,
                0,
                None,
                bgra.as_ptr() as *const std::ffi::c_void,
                src_stride as u32,
                0,
            );
            Ok(())
        }

        /// Converts the previously uploaded `self.bgra_upload` into the next free NV12 ring slot
        /// and returns a freshly created `IMFSample`.
        pub(crate) unsafe fn convert_uploaded_to_nv12_sample(
            &mut self,
            pts_100ns: i64,
            duration_100ns: i64,
        ) -> Result<IMFSample, HostError> {
            let slot_idx = self.acquire_free_ring_slot()?;
            let mut streams = [D3D11_VIDEO_PROCESSOR_STREAM {
                Enable: true.into(),
                OutputIndex: 0,
                InputFrameOrField: 0,
                PastFrames: 0,
                FutureFrames: 0,
                ppPastSurfaces: std::ptr::null_mut(),
                pInputSurface: std::mem::ManuallyDrop::new(Some(self.bgra_input_view.clone())),
                ppFutureSurfaces: std::ptr::null_mut(),
                ppPastSurfacesRight: std::ptr::null_mut(),
                pInputSurfaceRight: std::mem::ManuallyDrop::new(None),
                ppFutureSurfacesRight: std::ptr::null_mut(),
            }];
            let blt_res = self.video_context.VideoProcessorBlt(
                &self.processor,
                &self.nv12_ring[slot_idx].out_view,
                0,
                &streams,
            );
            // Explicitly drop the cloned `pInputSurface` COM reference so refcount never leaks.
            std::mem::ManuallyDrop::drop(&mut streams[0].pInputSurface);
            std::mem::ManuallyDrop::drop(&mut streams[0].pInputSurfaceRight);
            blt_res.map_err(|e| HostError::Encode(format!("VideoProcessorBlt failed: {e}")))?;

            self.build_sample_for_slot(slot_idx, pts_100ns, duration_100ns)
        }

        /// Uploads BGRA bytes into the input texture, runs GPU `VideoProcessorBlt` (converting
        /// `BGRA8 -> NV12` and scaling `(src_width, src_height) -> (dst_width, dst_height)`) into
        /// the next free NV12 VRAM texture, and wraps it into a fresh `IMFSample`.
        ///
        /// # Safety
        /// `bgra` must contain at least `src_stride * self.src_height` bytes with
        /// `src_stride >= self.src_width * 4`, and Media Foundation must already be initialized (`MFStartup`).
        pub(crate) unsafe fn convert_to_dxgi_sample(
            &mut self,
            bgra: &[u8],
            src_stride: usize,
            pts_100ns: i64,
            duration_100ns: i64,
        ) -> Result<IMFSample, HostError> {
            self.upload_bgra(bgra, src_stride)?;
            self.convert_uploaded_to_nv12_sample(pts_100ns, duration_100ns)
        }

        /// Runs GPU `VideoProcessorBlt` directly from a caller-owned D3D11 BGRA8 texture on the
        /// same shared device into the next NV12 VRAM ring slot (`0` CPU copies, `0` uploads).
        ///
        /// # Safety
        /// `src_tex` must belong to the same `ID3D11Device` passed to [`Self::new`] and have
        /// dimensions `(self.src_width, self.src_height)`.
        pub(crate) unsafe fn convert_texture_to_nv12_sample(
            &mut self,
            src_surf: &std::sync::Arc<crate::capture::GpuCapturedSurface>,
            pts_100ns: i64,
            duration_100ns: i64,
        ) -> Result<IMFSample, HostError> {
            let src_tex = &src_surf.texture;
            let tex_key = src_tex.as_raw() as usize;
            let weak_key = std::sync::Arc::downgrade(src_surf);
            self.external_input_views
                .retain(|(w, _, _)| w.strong_count() > 0);
            let input_view = if let Some((_, _, view)) = self
                .external_input_views
                .iter()
                .find(|(w, k, _)| *k == tex_key && std::sync::Weak::ptr_eq(w, &weak_key))
            {
                view.clone()
            } else {
                let vpiv_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                    FourCC: 0,
                    ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                    Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                        Texture2D: D3D11_TEX2D_VPIV {
                            MipSlice: 0,
                            ArraySlice: 0,
                        },
                    },
                };
                let mut view_opt = None;
                self._video_device
                    .CreateVideoProcessorInputView(
                        src_tex,
                        &self._enumerator,
                        &vpiv_desc,
                        Some(&mut view_opt),
                    )
                    .map_err(|e| {
                        HostError::Encode(format!(
                            "CreateVideoProcessorInputView(shared zero-copy) failed: {e}"
                        ))
                    })?;
                let view = view_opt.ok_or_else(|| {
                    HostError::Encode(
                        "CreateVideoProcessorInputView(shared zero-copy) returned None".into(),
                    )
                })?;
                if self.external_input_views.len() >= 16 {
                    self.external_input_views.remove(0);
                }
                self.external_input_views
                    .push((weak_key, tex_key, view.clone()));
                view
            };

            let slot_idx = self.acquire_free_ring_slot()?;
            let mut streams = [D3D11_VIDEO_PROCESSOR_STREAM {
                Enable: true.into(),
                OutputIndex: 0,
                InputFrameOrField: 0,
                PastFrames: 0,
                FutureFrames: 0,
                ppPastSurfaces: std::ptr::null_mut(),
                pInputSurface: std::mem::ManuallyDrop::new(Some(input_view)),
                ppFutureSurfaces: std::ptr::null_mut(),
                ppPastSurfacesRight: std::ptr::null_mut(),
                pInputSurfaceRight: std::mem::ManuallyDrop::new(None),
                ppFutureSurfacesRight: std::ptr::null_mut(),
            }];
            let blt_res = self.video_context.VideoProcessorBlt(
                &self.processor,
                &self.nv12_ring[slot_idx].out_view,
                0,
                &streams,
            );
            std::mem::ManuallyDrop::drop(&mut streams[0].pInputSurface);
            std::mem::ManuallyDrop::drop(&mut streams[0].pInputSurfaceRight);
            blt_res.map_err(|e| {
                HostError::Encode(format!("VideoProcessorBlt(shared zero-copy) failed: {e}"))
            })?;

            self.build_sample_for_slot(slot_idx, pts_100ns, duration_100ns)
        }
    }
}

#[cfg(windows)]
pub use win_impl::GpuBgraToNv12;
