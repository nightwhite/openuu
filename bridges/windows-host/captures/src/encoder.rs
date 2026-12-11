//! Media Foundation hardware H.264 encoder over a D3D11 NV12 surface, driven
//! through an async MFT event loop. No software fallback: if no hardware
//! encoder is enumerated the session reports
//! [`CaptureError::HardwareEncoderUnavailable`].

use std::collections::VecDeque;

use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_TEXTURE2D_DESC, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
    D3D11_VIDEO_PROCESSOR_COLOR_SPACE, D3D11_VIDEO_PROCESSOR_CONTENT_DESC,
    D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC, D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC,
    D3D11_VIDEO_PROCESSOR_STREAM, D3D11_VIDEO_USAGE, D3D11_VPIV_DIMENSION_TEXTURE2D,
    D3D11_VPOV_DIMENSION_TEXTURE2D, ID3D11Device, ID3D11DeviceContext, ID3D11Resource,
    ID3D11Texture2D, ID3D11VideoContext, ID3D11VideoDevice, ID3D11VideoProcessor,
    ID3D11VideoProcessorEnumerator, ID3D11VideoProcessorInputView, ID3D11VideoProcessorOutputView,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_NV12, DXGI_RATIONAL, DXGI_SAMPLE_DESC};
use windows::Win32::Media::MediaFoundation::{
    CODECAPI_AVEncCommonMeanBitRate, CODECAPI_AVEncCommonRateControlMode,
    CODECAPI_AVEncCommonRealTime, CODECAPI_AVLowLatencyMode, IMFActivate, IMFDXGIDeviceManager,
    IMFMediaEventGenerator, IMFSample, IMFTransform, METransformDrainComplete,
    METransformHaveOutput, METransformNeedInput, MF_E_NO_EVENTS_AVAILABLE,
    MF_E_NO_SAMPLE_TIMESTAMP, MF_E_NOTACCEPTING, MF_E_TRANSFORM_NEED_MORE_INPUT,
    MF_EVENT_FLAG_NO_WAIT, MF_MT_ALL_SAMPLES_INDEPENDENT, MF_MT_AVG_BITRATE, MF_MT_FRAME_RATE,
    MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE, MF_MT_MPEG2_LEVEL,
    MF_MT_MPEG2_PROFILE, MF_MT_SUBTYPE, MF_TRANSFORM_ASYNC_UNLOCK, MF_VERSION,
    MFCreateAlignedMemoryBuffer, MFCreateDXGIDeviceManager, MFCreateDXGISurfaceBuffer,
    MFCreateMediaType, MFCreateSample, MFMediaType_Video, MFSTARTUP_LITE, MFShutdown, MFStartup,
    MFT_CATEGORY_VIDEO_ENCODER, MFT_ENUM_FLAG_HARDWARE, MFT_ENUM_FLAG_SORTANDFILTER,
    MFT_MESSAGE_COMMAND_DRAIN, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
    MFT_MESSAGE_NOTIFY_END_OF_STREAM, MFT_MESSAGE_NOTIFY_START_OF_STREAM,
    MFT_MESSAGE_SET_D3D_MANAGER, MFT_OUTPUT_DATA_BUFFER, MFT_OUTPUT_STREAM_PROVIDES_SAMPLES,
    MFT_REGISTER_TYPE_INFO, MFTEnumEx, MFVideoFormat_H264, MFVideoFormat_NV12,
    eAVEncCommonRateControlMode_CBR, eAVEncH264VLevel3_1, eAVEncH264VProfile_ConstrainedBase,
};
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::Variant::{
    VARIANT, VARIANT_0, VARIANT_0_0, VARIANT_0_0_0, VT_BOOL, VT_I4, VT_UI4,
};
use windows::core::{IUnknown, Interface};

use crate::CaptureError;
use crate::limits;
use crate::retention::CreditGate;

/// `MFVideoInterlace_Progressive`: WGC frames are always progressive. (An
/// enum value of MFVideoInterlaceMode, not a standalone binding constant.)
const MF_VIDEO_INTERLACE_PROGRESSIVE: u32 = 2;
/// Association window between submitted capture timestamps and encoder
/// outputs. Hardware encoders only hold a handful of in-flight frames; the
/// cap just bounds memory if an MFT stalls while accepting input.
const MAX_PENDING_PTS_ASSOCIATIONS: usize = 64;
/// How long `shutdown` waits for the async MFT's `METransformDrainComplete`
/// after `MFT_MESSAGE_COMMAND_DRAIN` before giving up.
const DRAIN_COMPLETION_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(500);

pub(crate) struct H264Encoder {
    device: ID3D11Device,
    output_width: u32,
    output_height: u32,
    transform: IMFTransform,
    events: IMFMediaEventGenerator,
    /// Encoder parameter interface of the same MFT object, kept because
    /// keyframe requests are armed through it at runtime, long after
    /// construction-time configuration.
    codec_api: windows::Win32::Media::MediaFoundation::ICodecAPI,
    video_device: ID3D11VideoDevice,
    video_context: ID3D11VideoContext,
    processor: ID3D11VideoProcessor,
    enumerator: ID3D11VideoProcessorEnumerator,
    provides_samples: bool,
    output_buffer_size: u32,
    output_buffer_alignment: u32,
    /// Async MFT input credits: one granted per `METransformNeedInput` event,
    /// consumed by every `ProcessInput`. Async MFTs reject input without one.
    credits: CreditGate,
    /// Capture timestamps of submitted samples, in submission order, used
    /// when the MFT does not stamp its output samples.
    pending_pts: VecDeque<i64>,
    /// Last emitted presentation time, clamping the sequence non-decreasing.
    last_pts_us: i64,
    /// Buffers the start of the stream until compatible parameter sets and a
    /// keyframe have all arrived (they may arrive in separate access units).
    start_buffer: limits::StartBuffer,
}

impl H264Encoder {
    /// Enumerates a hardware H.264 MFT and prepares the GPU BGRA8 -> NV12
    /// path.
    ///
    /// `input_width`/`input_height` are the window dimensions the capture
    /// frames arrive in; `output_width`/`output_height` are the dimensions
    /// the encoder produces. They differ when the window is larger than the
    /// negotiated level allows: the video processor then scales the picture
    /// (the input view keeps the window size, the output view the limited
    /// one), so the window is scaled down instead of cropped.
    pub fn new(
        input_width: u32,
        input_height: u32,
        output_width: u32,
        output_height: u32,
        bitrate_bps: u32,
        max_fps: u32,
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
    ) -> Result<Self, CaptureError> {
        mf_call(
            unsafe { MFStartup(MF_VERSION, MFSTARTUP_LITE) },
            "MFStartup",
        )?;
        match Self::build(
            input_width,
            input_height,
            output_width,
            output_height,
            bitrate_bps,
            max_fps,
            device,
            context,
        ) {
            Ok(encoder) => Ok(encoder),
            // Keep MF startup/shutdown paired even when construction fails;
            // the session-level shutdown path never runs for a failed build.
            // The original build failure is the actionable error.
            Err(err) => {
                let _ = mf_call(unsafe { MFShutdown() }, "MFShutdown after failed build");
                Err(err)
            }
        }
    }

    /// Everything after `MFStartup`; split out so a failure anywhere in the
    /// pipeline still gets the paired `MFShutdown` from [`Self::new`].
    fn build(
        input_width: u32,
        input_height: u32,
        output_width: u32,
        output_height: u32,
        bitrate_bps: u32,
        max_fps: u32,
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
    ) -> Result<Self, CaptureError> {
        // Level 3.1 caps the bitrate at 14000 kbit/s; a larger request would
        // produce a stream outside the negotiated level.
        let bitrate_bps = limits::clamp_bitrate(bitrate_bps);
        let activated = enumerate_hardware_encoder()?;
        let transform: IMFTransform =
            unsafe { activated.ActivateObject() }.map_err(mf("IMFActivate::ActivateObject"))?;

        // Hardware encoders are asynchronous MFTs; Media Foundation refuses to
        // drive one until the caller unlocks it explicitly.
        let attributes = unsafe { transform.GetAttributes() }.map_err(mf("GetAttributes"))?;
        unsafe { attributes.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1) }
            .map_err(mf("SetUINT32(MF_TRANSFORM_ASYNC_UNLOCK)"))?;

        // Route the MFT onto our D3D11 device so NV12 surfaces stay in GPU
        // memory end to end.
        let mut reset_token = 0u32;
        let mut device_manager: Option<IMFDXGIDeviceManager> = None;
        mf_call(
            unsafe { MFCreateDXGIDeviceManager(&mut reset_token, &mut device_manager) },
            "MFCreateDXGIDeviceManager",
        )?;
        let device_manager =
            device_manager.ok_or_else(|| mf_err("MFCreateDXGIDeviceManager returned nothing"))?;
        mf_call(
            unsafe { device_manager.ResetDevice(device, reset_token) },
            "ResetDevice",
        )?;
        unsafe {
            transform.ProcessMessage(
                MFT_MESSAGE_SET_D3D_MANAGER,
                Interface::as_raw(&device_manager) as usize,
            )
        }
        .map_err(mf("ProcessMessage(SET_D3D_MANAGER)"))?;

        // The MFT is fed NV12 frames at the (limited) output size; the video
        // processor produces them from the window-sized capture frames.
        let input_type = video_type(MFVideoFormat_NV12, output_width, output_height, max_fps, 0)?;
        unsafe { transform.SetInputType(0, &input_type, 0) }.map_err(mf("SetInputType(NV12)"))?;
        let output_type = h264_output_type(output_width, output_height, max_fps, bitrate_bps)?;
        unsafe { transform.SetOutputType(0, &output_type, 0) }
            .map_err(mf("SetOutputType(H264)"))?;
        // Read back what the MFT accepted: the negotiated profile is part of
        // the peer contract, so an accepted profile outside it is a failure
        // and not something to paper over.
        verify_accepted_output_type(&transform)?;

        let codec_api: windows::Win32::Media::MediaFoundation::ICodecAPI =
            transform.cast().map_err(mf("IMFTransform -> ICodecAPI"))?;
        set_codec_value(&codec_api, &CODECAPI_AVLowLatencyMode, variant_bool(true))?;
        set_codec_value(
            &codec_api,
            &CODECAPI_AVEncCommonRateControlMode,
            variant_i4(eAVEncCommonRateControlMode_CBR.0),
        )?;
        set_codec_value(&codec_api, &CODECAPI_AVEncCommonRealTime, variant_ui4(1))?;
        set_codec_value(
            &codec_api,
            &CODECAPI_AVEncCommonMeanBitRate,
            variant_ui4(bitrate_bps),
        )?;

        let video_device: ID3D11VideoDevice = device
            .cast()
            .map_err(|err| CaptureError::D3d11(format!("device -> ID3D11VideoDevice: {err}")))?;
        let video_context: ID3D11VideoContext = context
            .cast()
            .map_err(|err| CaptureError::D3d11(format!("context -> ID3D11VideoContext: {err}")))?;

        let content_desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: DXGI_RATIONAL {
                Numerator: max_fps.max(1),
                Denominator: 1,
            },
            // The video processor takes the window-sized capture frame and
            // scales it into the encoder's (level-limited) output size: the
            // window is scaled down, never cropped.
            InputWidth: input_width,
            InputHeight: input_height,
            OutputFrameRate: DXGI_RATIONAL {
                Numerator: max_fps.max(1),
                Denominator: 1,
            },
            OutputWidth: output_width,
            OutputHeight: output_height,
            Usage: D3D11_VIDEO_USAGE(0),
        };
        let enumerator = unsafe { video_device.CreateVideoProcessorEnumerator(&content_desc) }
            .map_err(|err| CaptureError::D3d11(format!("CreateVideoProcessorEnumerator: {err}")))?;
        let processor = unsafe { video_device.CreateVideoProcessor(&enumerator, 0) }
            .map_err(|err| CaptureError::D3d11(format!("CreateVideoProcessor: {err}")))?;

        // Full-range RGB in, studio BT.709 YCbCr out (bit 2 = YCbCr_Matrix).
        let stream_color_space = D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: 1 << 2 };
        unsafe {
            video_context.VideoProcessorSetStreamColorSpace(&processor, 0, &stream_color_space)
        };
        let output_color_space = D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: 0 };
        unsafe { video_context.VideoProcessorSetOutputColorSpace(&processor, &output_color_space) };

        let events: IMFMediaEventGenerator = transform
            .cast()
            .map_err(mf("IMFTransform -> IMFMediaEventGenerator"))?;
        unsafe { transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0) }
            .map_err(mf("ProcessMessage(BEGIN_STREAMING)"))?;
        unsafe { transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0) }
            .map_err(mf("ProcessMessage(START_OF_STREAM)"))?;

        let stream_info =
            unsafe { transform.GetOutputStreamInfo(0) }.map_err(mf("GetOutputStreamInfo"))?;
        let provides_samples =
            stream_info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32 != 0;

        Ok(Self {
            device: device.clone(),
            output_width,
            output_height,
            transform,
            events,
            codec_api,
            video_device,
            video_context,
            processor,
            enumerator,
            provides_samples,
            output_buffer_size: stream_info.cbSize,
            output_buffer_alignment: stream_info.cbAlignment,
            credits: CreditGate::default(),
            pending_pts: VecDeque::new(),
            last_pts_us: 0,
            start_buffer: limits::StartBuffer::new(limits::START_BUFFER_MAX_BYTES),
        })
    }

    /// Arms the MFT's force-key-frame property: the next frame submitted
    /// after this call is encoded as an IDR. The property is consumed by the
    /// submission itself — it does not have to be reset — and arming an
    /// already armed encoder is a no-op. Must only be called from the capture
    /// thread, like every other COM use of this encoder.
    pub fn force_keyframe(&self) -> Result<(), CaptureError> {
        set_codec_value(
            &self.codec_api,
            &windows::Win32::Media::MediaFoundation::CODECAPI_AVEncVideoForceKeyFrame,
            variant_ui4(1),
        )
    }

    /// Converts one BGRA8 capture texture to NV12 on the GPU and submits it to
    /// the hardware encoder.
    ///
    /// Returns `Ok(false)` when the frame was not submitted — either no input
    /// credit had been granted yet (`METransformNeedInput`) or the async input
    /// queue reported `MF_E_NOTACCEPTING`. Any other ProcessInput failure is
    /// fatal.
    pub fn submit_bgra(
        &mut self,
        bgra_texture: &ID3D11Texture2D,
        ts_us: i64,
    ) -> Result<bool, CaptureError> {
        // Async MFTs require one granted credit per ProcessInput; without it
        // the frame is dropped and the next credit carries the next frame.
        // Only probe here: the credit is consumed right before ProcessInput,
        // so failures allocating views/textures/samples never waste one.
        if self.credits.available() == 0 {
            return Ok(false);
        }

        // Per-frame NV12 target: an asynchronous MFT may retain an input
        // sample long after ProcessInput returns, so re-blotting one shared
        // texture would corrupt frames the encoder is still working on. Every
        // accepted frame owns a fresh surface that stays alive through the
        // buffer/sample chain until the encoder releases it (correctness over
        // allocation cost).
        let nv12_texture =
            create_nv12_texture(&self.device, self.output_width, self.output_height)?;

        let mut output_view_slot: Option<ID3D11VideoProcessorOutputView> = None;
        unsafe {
            self.video_device.CreateVideoProcessorOutputView(
                &nv12_texture
                    .cast::<ID3D11Resource>()
                    .map_err(|err| CaptureError::D3d11(format!("cast NV12 texture: {err}")))?,
                &self.enumerator,
                &D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                    ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                    Anonymous: Default::default(),
                },
                Some(&mut output_view_slot),
            )
        }
        .map_err(|err| CaptureError::D3d11(format!("CreateVideoProcessorOutputView: {err}")))?;
        let output_view = output_view_slot.ok_or_else(|| {
            CaptureError::D3d11("CreateVideoProcessorOutputView returned no view".into())
        })?;

        let mut input_view_slot: Option<ID3D11VideoProcessorInputView> = None;
        unsafe {
            self.video_device.CreateVideoProcessorInputView(
                &bgra_texture
                    .cast::<ID3D11Resource>()
                    .map_err(|err| CaptureError::D3d11(format!("cast BGRA texture: {err}")))?,
                &self.enumerator,
                &D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                    FourCC: 0,
                    ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                    Anonymous: Default::default(),
                },
                Some(&mut input_view_slot),
            )
        }
        .map_err(|err| CaptureError::D3d11(format!("CreateVideoProcessorInputView: {err}")))?;
        let input_view = input_view_slot.ok_or_else(|| {
            CaptureError::D3d11("CreateVideoProcessorInputView returned no view".into())
        })?;

        let mut stream = D3D11_VIDEO_PROCESSOR_STREAM {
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
        };
        let blt = unsafe {
            self.video_context.VideoProcessorBlt(
                &self.processor,
                &output_view,
                0,
                std::slice::from_ref(&stream),
            )
        };
        // The struct wraps the views in ManuallyDrop, which never runs their
        // destructors, so the COM references must be released explicitly on
        // every path (success and failure alike).
        drop(unsafe { std::mem::ManuallyDrop::take(&mut stream.pInputSurface) });
        drop(unsafe { std::mem::ManuallyDrop::take(&mut stream.pInputSurfaceRight) });
        blt.map_err(|err| CaptureError::D3d11(format!("VideoProcessorBlt: {err}")))?;
        drop(output_view);

        // Wrap the fresh NV12 surface for Media Foundation. The buffer and
        // sample handed to the MFT hold the only remaining references, so the
        // surface lives exactly as long as the encoder keeps the sample.
        let nv12_unknown: IUnknown = nv12_texture
            .cast()
            .map_err(|err| CaptureError::D3d11(format!("cast NV12 texture: {err}")))?;
        let buffer =
            unsafe { MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, &nv12_unknown, 0, false) }
                .map_err(mf("MFCreateDXGISurfaceBuffer"))?;
        let sample = unsafe { MFCreateSample() }.map_err(mf("MFCreateSample"))?;
        unsafe { sample.SetSampleTime(ts_us.saturating_mul(10)) }.map_err(mf("SetSampleTime"))?;
        unsafe { sample.AddBuffer(&buffer) }.map_err(mf("AddBuffer"))?;

        // Consume the input credit only now, with the sample ready to submit.
        let _ = self.credits.consume();
        match unsafe { self.transform.ProcessInput(0, &sample, 0) } {
            Ok(()) => {
                // Keep the capture timestamp for association in case the MFT
                // does not stamp its output samples.
                if self.pending_pts.len() >= MAX_PENDING_PTS_ASSOCIATIONS {
                    self.pending_pts.pop_front();
                }
                self.pending_pts.push_back(ts_us);
                Ok(true)
            }
            Err(err) if err.code() == MF_E_NOTACCEPTING => {
                // The MFT refused input, so the consumed credit is still ours.
                self.credits.restore();
                Ok(false)
            }
            Err(err) => Err(CaptureError::MediaFoundation(format!(
                "ProcessInput: {err}"
            ))),
        }
    }

    /// Pumps the async MFT event queue, invoking `on_frame` for every encoded
    /// Annex-B access unit and banking `METransformNeedInput` input credits.
    /// Must be called regularly even when no new capture frame was accepted,
    /// because `METransformHaveOutput` and the credits can arrive at any time;
    /// a failing event status is propagated as a fatal error.
    ///
    /// Returns whether the async MFT reported `METransformDrainComplete`
    /// during this pump; [`Self::shutdown`] waits for that event before
    /// tearing the MFT down.
    pub fn drain(&mut self, on_frame: &mut dyn FnMut(i64, &[u8])) -> Result<bool, CaptureError> {
        let mut drain_complete = false;
        loop {
            let event = match unsafe { self.events.GetEvent(MF_EVENT_FLAG_NO_WAIT) } {
                Ok(event) => event,
                Err(err) if err.code() == MF_E_NO_EVENTS_AVAILABLE => return Ok(drain_complete),
                Err(err) => {
                    return Err(CaptureError::MediaFoundation(format!("GetEvent: {err}")));
                }
            };
            // Events carry an HRESULT status; an MFT-reported failure must not
            // be swallowed.
            let status = unsafe { event.GetStatus() }.map_err(mf("IMFMediaEvent::GetStatus"))?;
            if status.is_err() {
                return Err(CaptureError::MediaFoundation(format!(
                    "encoder event failed: {}",
                    windows::core::Error::from_hresult(status)
                )));
            }
            let kind = unsafe { event.GetType() }.map_err(mf("IMFMediaEvent::GetType"))?;
            if kind == METransformHaveOutput.0 as u32 {
                self.emit_output(on_frame)?;
            } else if kind == METransformNeedInput.0 as u32 {
                self.credits.grant();
            } else if kind == METransformDrainComplete.0 as u32 {
                drain_complete = true;
            }
        }
    }

    fn emit_output(&mut self, on_frame: &mut dyn FnMut(i64, &[u8])) -> Result<(), CaptureError> {
        let mut outputs = [MFT_OUTPUT_DATA_BUFFER {
            dwStreamID: 0,
            pSample: std::mem::ManuallyDrop::new(None),
            dwStatus: 0,
            pEvents: std::mem::ManuallyDrop::new(None),
        }];
        // An MFT whose output stream does not provide samples requires the
        // caller to hand in an empty sample of the announced size and
        // alignment for every output (hardware H.264 MFTs usually provide
        // samples themselves).
        if !self.provides_samples {
            let buffer = unsafe {
                MFCreateAlignedMemoryBuffer(self.output_buffer_size, self.output_buffer_alignment)
            }
            .map_err(mf("MFCreateAlignedMemoryBuffer"))?;
            let sample = unsafe { MFCreateSample() }.map_err(mf("MFCreateSample"))?;
            unsafe { sample.AddBuffer(&buffer) }.map_err(mf("AddBuffer"))?;
            outputs[0].pSample = std::mem::ManuallyDrop::new(Some(sample));
        }
        let mut status = 0u32;
        let result = unsafe { self.transform.ProcessOutput(0, &mut outputs, &mut status) };
        // Take the wrapped pointers out on every path: ManuallyDrop never runs
        // their destructors, so the event collection and the sample would
        // leak references otherwise.
        let returned = unsafe { std::mem::ManuallyDrop::take(&mut outputs[0].pSample) };
        let events = unsafe { std::mem::ManuallyDrop::take(&mut outputs[0].pEvents) };
        drop(events); // attached collections are informational for encoders
        match result {
            // MF_E_TRANSFORM_NEED_MORE_INPUT is the normal transient here.
            Err(err) if err.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(()),
            Err(err) => {
                return Err(CaptureError::MediaFoundation(format!(
                    "ProcessOutput: {err}"
                )));
            }
            Ok(()) => {}
        }
        let Some(sample) = returned else {
            if self.provides_samples {
                // The MFT promised to provide samples but had none ready.
                return Ok(());
            }
            return Err(mf_err("ProcessOutput returned no sample"));
        };

        // Prefer the MFT's own stamp. `MF_E_NO_SAMPLE_TIMESTAMP` just means
        // the sample carries none, so associate the actual capture timestamp
        // of the submitted frame this output corresponds to; any other
        // GetSampleTime failure is fatal, and a sample with neither stamp nor
        // association is a failure too — never invent constant zero.
        let stamped = match unsafe { sample.GetSampleTime() } {
            Ok(ticks) => ticks.saturating_div(10),
            Err(err) if err.code() == MF_E_NO_SAMPLE_TIMESTAMP => 0,
            Err(err) => {
                return Err(CaptureError::MediaFoundation(format!(
                    "IMFSample::GetSampleTime: {err}"
                )));
            }
        };
        let associated = self.pending_pts.pop_front();
        let pts_us = match stamped {
            0 => associated.ok_or_else(|| {
                mf_err("encoder output sample had no timestamp and no pending submission")
            })?,
            pts => pts,
        };
        // Clamp the delivered sequence non-decreasing.
        let pts_us = pts_us.max(self.last_pts_us);
        self.last_pts_us = pts_us;
        let bytes = read_sample_bytes(&sample)?;
        if !is_annex_b_unit(&bytes) {
            return Err(mf_err(
                "hardware encoder emitted a non-Annex-B access unit (length-prefixed output)",
            ));
        }
        // The start of a generation may be split across access units: SPS,
        // PPS and IDR are buffered until all of them have arrived (and match
        // the negotiated profile), then emitted in order. Later parameter
        // sets are re-checked as well.
        //
        // Exactly one emission per sample: the decision of what to emit lives
        // in `limits::frames_to_emit`, so a sample can never be sent twice.
        let decision = self
            .start_buffer
            .push(pts_us, &bytes)
            .map_err(|reason| mf_err(&reason))?;
        for (pts_us, unit) in limits::frames_to_emit(decision, pts_us, &bytes) {
            on_frame(pts_us, &unit);
        }
        Ok(())
    }

    /// Ends the stream and drains the encoder. The frames the encoder still
    /// holds are delivered to `on_frame` in order before the MFT is torn
    /// down. `MFShutdown` runs exactly once regardless of which teardown step
    /// failed (or succeeded), keeping the pairing with `MFStartup` balanced
    /// across repeated captures; the first failure encountered is reported.
    pub fn shutdown(&mut self, on_frame: &mut dyn FnMut(i64, &[u8])) -> Result<(), CaptureError> {
        let mut first_error: Option<CaptureError> = None;
        if let Err(err) = unsafe {
            self.transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0)
        }
        .map_err(mf("ProcessMessage(END_OF_STREAM)"))
        {
            first_error = Some(err);
        }
        if first_error.is_none() {
            if let Err(err) = unsafe { self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0) }
                .map_err(mf("ProcessMessage(DRAIN)"))
            {
                first_error = Some(err);
            } else {
                // An asynchronous MFT can signal completion after the initial
                // event queue becomes empty. Wait for that event before
                // tearing it down, with a bound so a broken driver cannot
                // hang shutdown.
                let deadline = std::time::Instant::now() + DRAIN_COMPLETION_TIMEOUT;
                loop {
                    match self.drain(on_frame) {
                        Ok(true) => break,
                        Ok(false) if std::time::Instant::now() < deadline => {
                            std::thread::sleep(std::time::Duration::from_millis(5));
                        }
                        Ok(false) => {
                            first_error = Some(mf_err("encoder drain timed out"));
                            break;
                        }
                        Err(err) => {
                            if first_error.is_none() {
                                first_error = Some(err);
                            }
                            break;
                        }
                    }
                }
            }
        }
        if let Err(err) = mf_call(unsafe { MFShutdown() }, "MFShutdown") {
            if first_error.is_none() {
                first_error = Some(err);
            }
        }
        match first_error {
            Some(err) => Err(err),
            None => Ok(()),
        }
    }
}

/// Copies the compressed bytes of an `IMFSample` out before unlocking. `Lock`
/// writes the locked pointer into an out-parameter; the bytes must be copied
/// while the buffer is locked, and only the encoded length is read.
fn read_sample_bytes(sample: &IMFSample) -> Result<Vec<u8>, CaptureError> {
    let buffer =
        unsafe { sample.ConvertToContiguousBuffer() }.map_err(mf("ConvertToContiguousBuffer"))?;
    let mut max_length = unsafe { buffer.GetMaxLength() }.map_err(mf("GetMaxLength"))?;
    let mut locked: *mut u8 = std::ptr::null_mut();
    let mut current_length = 0u32;
    unsafe {
        buffer.Lock(
            &mut locked,
            Some(&mut max_length),
            Some(&mut current_length),
        )
    }
    .map_err(mf("IMFMediaBuffer::Lock"))?;
    let data = if locked.is_null() {
        Vec::new()
    } else {
        unsafe { std::slice::from_raw_parts(locked, current_length as usize) }.to_vec()
    };
    unsafe { buffer.Unlock() }.map_err(mf("IMFMediaBuffer::Unlock"))?;
    Ok(data)
}

/// H.264 Annex-B start codes: `00 00 01`, possibly preceded by one more zero.
fn is_annex_b_unit(bytes: &[u8]) -> bool {
    bytes.starts_with(&[0, 0, 0, 1]) || bytes.starts_with(&[0, 0, 1])
}

fn enumerate_hardware_encoder() -> Result<IMFActivate, CaptureError> {
    let input = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: MFVideoFormat_NV12,
    };
    let output = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: MFVideoFormat_H264,
    };
    let flags = MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER;
    // MFTEnumEx allocates the activation array itself and writes the array
    // pointer through the out-parameter; a caller-owned buffer would not be
    // filled with activations but overwritten with that pointer.
    let mut raw: *mut Option<IMFActivate> = std::ptr::null_mut();
    let mut count = 0u32;
    mf_call(
        unsafe {
            MFTEnumEx(
                MFT_CATEGORY_VIDEO_ENCODER,
                flags,
                Some(&input),
                Some(&output),
                &mut raw,
                &mut count,
            )
        },
        "MFTEnumEx",
    )?;
    if count == 0 || raw.is_null() {
        return Err(CaptureError::HardwareEncoderUnavailable);
    }
    let list = unsafe { std::slice::from_raw_parts(raw, count as usize) };
    // Move the first activation out (taking over its reference count) and
    // release the reference count of every remaining one; the OS-allocated
    // array itself is freed with CoTaskMemFree.
    let mut chosen: Option<IMFActivate> = None;
    for slot in list {
        let activation = unsafe { std::ptr::read(slot) };
        if chosen.is_none() && activation.is_some() {
            chosen = activation;
        } else {
            drop(activation); // Release()
        }
    }
    unsafe { CoTaskMemFree(Some(raw.cast())) };
    chosen.ok_or(CaptureError::HardwareEncoderUnavailable)
}

fn create_nv12_texture(
    device: &ID3D11Device,
    width: u32,
    height: u32,
) -> Result<ID3D11Texture2D, CaptureError> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_NV12,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: windows::Win32::Graphics::Direct3D11::D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let mut texture: Option<ID3D11Texture2D> = None;
    unsafe { device.CreateTexture2D(&desc, None, Some(&mut texture)) }
        .map_err(|err| CaptureError::D3d11(format!("CreateTexture2D(NV12): {err}")))?;
    texture.ok_or_else(|| CaptureError::D3d11("CreateTexture2D returned no texture".into()))
}

/// Builds the encoder output type and asks explicitly for the negotiated
/// profile: constrained baseline at level 3.1 (`profile-level-id=42e01f`).
/// The request is checked against what the MFT accepted (see
/// [`verify_accepted_output_type`]) and against the bitstream itself (see
/// [`limits::verify_negotiated_access_unit`]).
fn h264_output_type(
    width: u32,
    height: u32,
    max_fps: u32,
    bitrate_bps: u32,
) -> Result<windows::Win32::Media::MediaFoundation::IMFMediaType, CaptureError> {
    let media_type = video_type(MFVideoFormat_H264, width, height, max_fps, bitrate_bps)?;
    unsafe {
        media_type
            .SetUINT32(
                &MF_MT_MPEG2_PROFILE,
                eAVEncH264VProfile_ConstrainedBase.0 as u32,
            )
            .map_err(mf("MF_MT_MPEG2_PROFILE"))?;
        media_type
            .SetUINT32(&MF_MT_MPEG2_LEVEL, eAVEncH264VLevel3_1.0 as u32)
            .map_err(mf("MF_MT_MPEG2_LEVEL"))?;
    }
    Ok(media_type)
}

/// Reads back the profile and level the MFT accepted for the output stream.
///
/// A hardware encoder may normalise the request (Constrained Baseline is
/// reported as baseline, for example), so the accepted values are checked
/// against the *contract* instead of against the requested numbers: the
/// profile must stay in the baseline family and the level must not exceed
/// the negotiated one. Attributes the MFT does not report are left to the
/// bitstream check, which is authoritative.
fn verify_accepted_output_type(transform: &IMFTransform) -> Result<(), CaptureError> {
    let current = unsafe { transform.GetOutputCurrentType(0) }
        .map_err(mf("IMFTransform::GetOutputCurrentType"))?;
    if let Ok(profile) = unsafe { current.GetUINT32(&MF_MT_MPEG2_PROFILE) } {
        let baseline_family = profile == eAVEncH264VProfile_ConstrainedBase.0 as u32
            || profile == limits::NEGOTIATED_PROFILE_IDC as u32;
        if !baseline_family {
            return Err(mf_err(&format!(
                "hardware encoder accepted H.264 profile {profile}, but the peer contract requires constrained baseline (42e01f)"
            )));
        }
    }
    if let Ok(level) = unsafe { current.GetUINT32(&MF_MT_MPEG2_LEVEL) } {
        if level > limits::NEGOTIATED_LEVEL_IDC as u32 {
            return Err(mf_err(&format!(
                "hardware encoder accepted H.264 level {level}, but the peer contract allows at most {} (level 3.1)",
                limits::NEGOTIATED_LEVEL_IDC
            )));
        }
    }
    Ok(())
}

fn video_type(
    subtype: windows::core::GUID,
    width: u32,
    height: u32,
    max_fps: u32,
    bitrate_bps: u32,
) -> Result<windows::Win32::Media::MediaFoundation::IMFMediaType, CaptureError> {
    let media_type = unsafe { MFCreateMediaType() }.map_err(mf("MFCreateMediaType"))?;
    unsafe {
        media_type
            .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
            .map_err(mf("MF_MT_MAJOR_TYPE"))?;
        media_type
            .SetGUID(&MF_MT_SUBTYPE, &subtype)
            .map_err(mf("MF_MT_SUBTYPE"))?;
        media_type
            .SetUINT32(&MF_MT_INTERLACE_MODE, MF_VIDEO_INTERLACE_PROGRESSIVE)
            .map_err(mf("MF_MT_INTERLACE_MODE"))?;
        // Raw frames are independent; H.264 output can contain predicted
        // frames and must not claim that every compressed sample is a keyframe.
        if subtype == MFVideoFormat_NV12 {
            media_type
                .SetUINT32(&MF_MT_ALL_SAMPLES_INDEPENDENT, 1)
                .map_err(mf("MF_MT_ALL_SAMPLES_INDEPENDENT"))?;
        }
        let frame_size = ((width as u64) << 32) | height as u64;
        media_type
            .SetUINT64(&MF_MT_FRAME_SIZE, frame_size)
            .map_err(mf("MF_MT_FRAME_SIZE"))?;
        let frame_rate = ((max_fps.max(1) as u64) << 32) | 1;
        media_type
            .SetUINT64(&MF_MT_FRAME_RATE, frame_rate)
            .map_err(mf("MF_MT_FRAME_RATE"))?;
        if bitrate_bps != 0 {
            media_type
                .SetUINT32(&MF_MT_AVG_BITRATE, bitrate_bps)
                .map_err(mf("MF_MT_AVG_BITRATE"))?;
        }
    }
    Ok(media_type)
}

fn set_codec_value(
    codec_api: &windows::Win32::Media::MediaFoundation::ICodecAPI,
    api: &windows::core::GUID,
    value: VARIANT,
) -> Result<(), CaptureError> {
    unsafe { codec_api.SetValue(api, &value) }.map_err(|err| {
        CaptureError::MediaFoundation(format!("ICodecAPI::SetValue({api:?}): {err}"))
    })
}

/// Builds a `VT_BOOL` variant without touching the union through
/// `DerefMut` (union fields of `VARIANT` are `ManuallyDrop`-wrapped, so the
/// value is constructed field by field, mirroring the windows crate's own
/// `variant_from_value!` macro).
fn variant_bool(value: bool) -> VARIANT {
    VARIANT {
        Anonymous: VARIANT_0 {
            Anonymous: std::mem::ManuallyDrop::new(VARIANT_0_0 {
                vt: VT_BOOL,
                wReserved1: 0,
                wReserved2: 0,
                wReserved3: 0,
                Anonymous: VARIANT_0_0_0 {
                    boolVal: windows::Win32::Foundation::VARIANT_BOOL(if value { -1 } else { 0 }),
                },
            }),
        },
    }
}

fn variant_i4(value: i32) -> VARIANT {
    VARIANT {
        Anonymous: VARIANT_0 {
            Anonymous: std::mem::ManuallyDrop::new(VARIANT_0_0 {
                vt: VT_I4,
                wReserved1: 0,
                wReserved2: 0,
                wReserved3: 0,
                Anonymous: VARIANT_0_0_0 { lVal: value },
            }),
        },
    }
}

fn variant_ui4(value: u32) -> VARIANT {
    VARIANT {
        Anonymous: VARIANT_0 {
            Anonymous: std::mem::ManuallyDrop::new(VARIANT_0_0 {
                vt: VT_UI4,
                wReserved1: 0,
                wReserved2: 0,
                wReserved3: 0,
                Anonymous: VARIANT_0_0_0 { ulVal: value },
            }),
        },
    }
}

fn mf(context: &'static str) -> impl Fn(windows::core::Error) -> CaptureError {
    move |err| CaptureError::MediaFoundation(format!("{context}: {err}"))
}

fn mf_err(message: &str) -> CaptureError {
    CaptureError::MediaFoundation(message.to_string())
}

fn mf_call(result: windows::core::Result<()>, context: &'static str) -> Result<(), CaptureError> {
    result.map_err(mf(context))
}
