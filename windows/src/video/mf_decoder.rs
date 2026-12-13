use super::Nv12Frame;
use crate::protocol::{Rotation, VideoCodec};
use anyhow::{anyhow, bail, Context, Result};
use std::mem::ManuallyDrop;
use tracing::{debug, info, warn};
use windows::core::{Interface, VARIANT};
use windows::Win32::Foundation::{RPC_E_CHANGED_MODE, S_OK};
use windows::Win32::Media::MediaFoundation::{
    CLSID_MSH264DecoderMFT, CODECAPI_AVLowLatencyMode, ICodecAPI, IMF2DBuffer, IMFActivate,
    IMFAttributes, IMFMediaBuffer, IMFMediaEventGenerator, IMFMediaType, IMFSample, IMFTransform,
    METransformHaveOutput, METransformNeedInput, MFCreateAlignedMemoryBuffer, MFCreateMediaType,
    MFCreateMemoryBuffer, MFCreateSample, MFMediaType_Video, MFSTARTUP_FULL, MFStartup, MFTEnumEx,
    MFVideoArea, MFVideoFormat_H264, MFVideoFormat_HEVC, MFVideoFormat_NV12,
    MFVideoInterlace_Progressive, MFT_CATEGORY_VIDEO_DECODER, MFT_ENUM_FLAG,
    MFT_ENUM_FLAG_ASYNCMFT, MFT_ENUM_FLAG_HARDWARE, MFT_ENUM_FLAG_LOCALMFT,
    MFT_ENUM_FLAG_SORTANDFILTER, MFT_ENUM_FLAG_SYNCMFT, MFT_MESSAGE_COMMAND_FLUSH,
    MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, MFT_MESSAGE_NOTIFY_START_OF_STREAM,
    MFT_OUTPUT_DATA_BUFFER, MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES,
    MFT_OUTPUT_STREAM_PROVIDES_SAMPLES, MFT_REGISTER_TYPE_INFO, MF_EVENT_FLAG_NO_WAIT,
    MF_E_NO_EVENTS_AVAILABLE, MF_E_NO_MORE_TYPES, MF_E_TRANSFORM_NEED_MORE_INPUT,
    MF_E_TRANSFORM_STREAM_CHANGE, MF_LOW_LATENCY, MF_MT_DEFAULT_STRIDE, MF_MT_FRAME_RATE,
    MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE, MF_MT_MINIMUM_DISPLAY_APERTURE,
    MF_MT_PIXEL_ASPECT_RATIO, MF_MT_SUBTYPE, MF_TRANSFORM_ASYNC, MF_TRANSFORM_ASYNC_UNLOCK,
    MF_VERSION,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED,
};

#[derive(Debug, Clone, Copy)]
struct OutputFormat {
    coded_w: u32,
    coded_h: u32,
    stride: usize,
    crop_x: u32,
    crop_y: u32,
    crop_w: u32,
    crop_h: u32,
}

impl Default for OutputFormat {
    fn default() -> Self {
        Self {
            coded_w: 0,
            coded_h: 0,
            stride: 0,
            crop_x: 0,
            crop_y: 0,
            crop_w: 0,
            crop_h: 0,
        }
    }
}

pub struct MfVideoDecoder {
    codec: VideoCodec,
    mft: IMFTransform,
    is_async: bool,
    event_gen: Option<IMFMediaEventGenerator>,
    pending_need_inputs: usize,
    mft_provides_samples: bool,
    output_buf_size: u32,
    out_fmt: OutputFormat,
    needs_keyframe: bool,
}

impl MfVideoDecoder {
    pub fn new(codec: VideoCodec) -> Result<Self> {
        unsafe {
            let hr = CoInitializeEx(None, COINIT_MULTITHREADED);
            if hr.is_err() && hr != RPC_E_CHANGED_MODE {
                hr.ok().context("CoInitializeEx failed")?;
            }
            MFStartup(MF_VERSION, MFSTARTUP_FULL).context("MFStartup failed")?;

            let mut last_err: Option<anyhow::Error> = None;
            for candidate in enumerate_decoder_mfts(codec) {
                match Self::try_init_mft(codec, candidate) {
                    Ok(dec) => return Ok(dec),
                    Err(e) => {
                        warn!(?codec, error = %e, "candidate MFT init failed, trying next");
                        last_err = Some(e);
                    }
                }
            }

            Err(last_err.unwrap_or_else(|| {
                anyhow!("找不到可用的 {:?} Media Foundation 解碼器", codec)
            }))
        }
    }

    unsafe fn try_init_mft(codec: VideoCodec, mft: IMFTransform) -> Result<Self> {
        let is_async = unlock_if_async(&mft)?;
        let event_gen = if is_async {
            Some(
                mft.cast::<IMFMediaEventGenerator>()
                    .context("async MFT missing IMFMediaEventGenerator")?,
            )
        } else {
            None
        };

        // Best-effort low-latency hints
        if let Ok(attrs) = mft.GetAttributes() {
            let _ = attrs.SetUINT32(&MF_LOW_LATENCY, 1);
        }
        if let Ok(codec_api) = mft.cast::<ICodecAPI>() {
            let pv = VARIANT::from(true);
            let _ = codec_api.SetValue(&CODECAPI_AVLowLatencyMode, &pv);
        }

        let init_w = 1280u32;
        let init_h = 720u32;
        configure_input_type(&mft, codec, init_w, init_h)?;
        let out_fmt = configure_output_type_nv12(&mft, init_w, init_h)?;

        mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)
            .context("MFT BEGIN_STREAMING failed")?;
        mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)
            .context("MFT START_OF_STREAM failed")?;

        let stream_info = mft
            .GetOutputStreamInfo(0)
            .context("GetOutputStreamInfo failed")?;
        let flags = stream_info.dwFlags;
        let mft_provides_samples = (flags
            & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32
                | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0 as u32))
            != 0;
        let output_buf_size = stream_info.cbSize.max(1920 * 1088 * 3 / 2);

        info!(
            ?codec,
            is_async,
            mft_provides_samples,
            output_buf_size,
            "Media Foundation decoder initialized"
        );

        Ok(Self {
            codec,
            mft,
            is_async,
            event_gen,
            pending_need_inputs: 0,
            mft_provides_samples,
            output_buf_size,
            out_fmt,
            needs_keyframe: true,
        })
    }

    pub fn codec(&self) -> VideoCodec {
        self.codec
    }

    pub fn reset(&mut self) -> Result<()> {
        unsafe {
            let _ = self.mft.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
            let _ = self
                .mft
                .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
        }
        self.pending_need_inputs = 0;
        self.needs_keyframe = true;
        Ok(())
    }

    pub fn decode(
        &mut self,
        annex_b: &[u8],
        pts_us: u64,
        is_keyframe: bool,
        rotation: Rotation,
    ) -> Result<Vec<Nv12Frame>> {
        if annex_b.is_empty() {
            return Ok(Vec::new());
        }
        if self.needs_keyframe && !is_keyframe {
            return Ok(Vec::new());
        }
        if is_keyframe {
            self.needs_keyframe = false;
        }

        unsafe {
            let sample = create_input_sample(annex_b, pts_us)?;
            if self.is_async {
                return self.decode_async(&sample, rotation);
            }

            if let Err(err) = self.mft.ProcessInput(0, &sample, 0) {
                // Drain output if MFT is not accepting input yet, then retry once
                let mut frames = self.drain_sync_outputs(rotation)?;
                self.mft
                    .ProcessInput(0, &sample, 0)
                    .with_context(|| format!("MFT ProcessInput failed after drain: {err}"))?;
                frames.extend(self.drain_sync_outputs(rotation)?);
                return Ok(frames);
            }

            self.drain_sync_outputs(rotation)
        }
    }

    unsafe fn drain_sync_outputs(&mut self, rotation: Rotation) -> Result<Vec<Nv12Frame>> {
        let mut frames = Vec::new();
        loop {
            match self.try_process_one_output(rotation)? {
                OutputStep::Frame(f) => frames.push(f),
                OutputStep::StreamChanged => continue,
                OutputStep::NeedMoreInput => break,
            }
        }
        Ok(frames)
    }

    unsafe fn decode_async(
        &mut self,
        sample: &IMFSample,
        rotation: Rotation,
    ) -> Result<Vec<Nv12Frame>> {
        let mut frames = Vec::new();
        let mut input_sent = false;

        let Some(eg) = self.event_gen.as_ref().cloned() else {
            bail!("async decoder missing event generator");
        };

        if self.pending_need_inputs > 0 {
            self.pending_need_inputs -= 1;
            self.mft
                .ProcessInput(0, sample, 0)
                .context("async MFT ProcessInput (queued) failed")?;
            input_sent = true;
        }

        // Wait for METransformNeedInput if no cached input token was available, handling any ready output first.
        let mut guard = 0usize;
        while !input_sent && guard < 64 {
            guard += 1;
            let event = eg
                .GetEvent(windows::Win32::Media::MediaFoundation::MF_EVENT_FLAG_NONE)
                .context("async MFT GetEvent failed")?;
            let event_type = event.GetType().context("event GetType failed")?;

            if event_type == METransformNeedInput.0 as u32 {
                self.mft
                    .ProcessInput(0, sample, 0)
                    .context("async MFT ProcessInput failed")?;
                input_sent = true;
            } else if event_type == METransformHaveOutput.0 as u32 {
                match self.try_process_one_output(rotation)? {
                    OutputStep::Frame(f) => frames.push(f),
                    OutputStep::StreamChanged => {
                        if let OutputStep::Frame(f) = self.try_process_one_output(rotation)? {
                            frames.push(f);
                        }
                    }
                    OutputStep::NeedMoreInput => {}
                }
            }
        }

        // Non-blocking drain of any already-queued output or additional NeedInput tokens
        for _ in 0..32 {
            match eg.GetEvent(MF_EVENT_FLAG_NO_WAIT) {
                Ok(event) => {
                    let event_type = event.GetType().context("event GetType failed")?;
                    if event_type == METransformNeedInput.0 as u32 {
                        self.pending_need_inputs += 1;
                    } else if event_type == METransformHaveOutput.0 as u32 {
                        match self.try_process_one_output(rotation)? {
                            OutputStep::Frame(f) => frames.push(f),
                            OutputStep::StreamChanged => {
                                if let OutputStep::Frame(f) = self.try_process_one_output(rotation)? {
                                    frames.push(f);
                                }
                            }
                            OutputStep::NeedMoreInput => {}
                        }
                    }
                }
                Err(e) if e.code() == MF_E_NO_EVENTS_AVAILABLE => break,
                Err(e) => return Err(anyhow!("async MFT non-blocking GetEvent failed: {e}")),
            }
        }

        Ok(frames)
    }

    /// Drain any pending outputs from an async MFT without feeding a new frame (used on flush/tests).
    pub fn drain_pending(&mut self, rotation: Rotation) -> Result<Vec<Nv12Frame>> {
        unsafe {
            if !self.is_async {
                return self.drain_sync_outputs(rotation);
            }
            let Some(eg) = self.event_gen.as_ref().cloned() else {
                return Ok(Vec::new());
            };
            let mut frames = Vec::new();
            for _ in 0..32 {
                match eg.GetEvent(MF_EVENT_FLAG_NO_WAIT) {
                    Ok(event) => {
                        let event_type = event.GetType().context("event GetType failed")?;
                        if event_type == METransformNeedInput.0 as u32 {
                            self.pending_need_inputs += 1;
                        } else if event_type == METransformHaveOutput.0 as u32 {
                            if let OutputStep::Frame(f) = self.try_process_one_output(rotation)? {
                                frames.push(f);
                            }
                        }
                    }
                    Err(e) if e.code() == MF_E_NO_EVENTS_AVAILABLE => break,
                    Err(e) => return Err(anyhow!("async drain GetEvent failed: {e}")),
                }
            }
            Ok(frames)
        }
    }

    unsafe fn try_process_one_output(&mut self, rotation: Rotation) -> Result<OutputStep> {
        let allocated_sample = if !self.mft_provides_samples {
            let s = MFCreateSample().context("MFCreateSample failed")?;
            let buf = MFCreateAlignedMemoryBuffer(self.output_buf_size, 64)
                .or_else(|_| MFCreateMemoryBuffer(self.output_buf_size))
                .context("MFCreateMemoryBuffer failed")?;
            s.AddBuffer(&buf).context("AddBuffer failed")?;
            Some(s)
        } else {
            None
        };

        let mut output_buffers = [MFT_OUTPUT_DATA_BUFFER {
            dwStreamID: 0,
            pSample: ManuallyDrop::new(allocated_sample.clone()),
            dwStatus: 0,
            pEvents: ManuallyDrop::new(None),
        }];
        let mut status: u32 = 0;

        let hr = self.mft.ProcessOutput(0, &mut output_buffers, &mut status);
        // Always release any returned events COM interface cleanly
        let _events = ManuallyDrop::take(&mut output_buffers[0].pEvents);
        let returned_sample = ManuallyDrop::take(&mut output_buffers[0].pSample);

        match hr {
            Ok(()) => {
                if let Some(sample) = returned_sample {
                    let frame = extract_nv12_frame(&sample, self.out_fmt, rotation)?;
                    return Ok(OutputStep::Frame(frame));
                }
                Ok(OutputStep::NeedMoreInput)
            }
            Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => {
                Ok(OutputStep::NeedMoreInput)
            }
            Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                let fallback_w = self.out_fmt.crop_w.max(1280);
                let fallback_h = self.out_fmt.crop_h.max(720);
                self.out_fmt = configure_output_type_nv12(&self.mft, fallback_w, fallback_h)?;
                let stream_info = self
                    .mft
                    .GetOutputStreamInfo(0)
                    .context("GetOutputStreamInfo after stream change failed")?;
                self.mft_provides_samples = (stream_info.dwFlags
                    & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32
                        | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0 as u32))
                    != 0;
                if stream_info.cbSize > 0 {
                    self.output_buf_size = stream_info.cbSize;
                }
                debug!(?self.out_fmt, "MFT stream format changed");
                Ok(OutputStep::StreamChanged)
            }
            Err(e) => Err(anyhow!("MFT ProcessOutput failed: {e}")),
        }
    }
}

enum OutputStep {
    Frame(Nv12Frame),
    StreamChanged,
    NeedMoreInput,
}

unsafe fn enumerate_decoder_mfts(codec: VideoCodec) -> Vec<IMFTransform> {
    let mut candidates = Vec::new();
    if codec == VideoCodec::H264 {
        if let Ok(mft) =
            CoCreateInstance::<_, IMFTransform>(&CLSID_MSH264DecoderMFT, None, CLSCTX_INPROC_SERVER)
        {
            candidates.push(mft);
        }
    }

    let subtype = match codec {
        VideoCodec::H264 => MFVideoFormat_H264,
        VideoCodec::Hevc => MFVideoFormat_HEVC,
    };

    let input_info = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: subtype,
    };
    let output_info = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: MFVideoFormat_NV12,
    };

    // First try synchronous local/software/hardware decoders for lowest friction, then allow async hardware decoders.
    for flags in [
        MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_LOCALMFT | MFT_ENUM_FLAG_SORTANDFILTER,
        MFT_ENUM_FLAG_SYNCMFT
            | MFT_ENUM_FLAG_ASYNCMFT
            | MFT_ENUM_FLAG_HARDWARE
            | MFT_ENUM_FLAG_LOCALMFT
            | MFT_ENUM_FLAG_SORTANDFILTER,
    ] {
        let mut activates_ptr: *mut Option<IMFActivate> = std::ptr::null_mut();
        let mut count: u32 = 0;
        let res = MFTEnumEx(
            MFT_CATEGORY_VIDEO_DECODER,
            MFT_ENUM_FLAG(flags.0),
            Some(&input_info),
            Some(&output_info),
            &mut activates_ptr,
            &mut count,
        );
        if res.is_err() || activates_ptr.is_null() || count == 0 {
            if !activates_ptr.is_null() {
                CoTaskMemFree(Some(activates_ptr as *const _));
            }
            continue;
        }

        let slice = std::slice::from_raw_parts_mut(activates_ptr, count as usize);
        for act_opt in slice.iter_mut() {
            if let Some(act) = act_opt.as_ref() {
                if let Ok(mft) = act.ActivateObject::<IMFTransform>() {
                    candidates.push(mft);
                }
            }
            drop(act_opt.take());
        }
        CoTaskMemFree(Some(activates_ptr as *const _));
    }

    candidates
}

unsafe fn unlock_if_async(mft: &IMFTransform) -> Result<bool> {
    let Ok(attrs): Result<IMFAttributes, _> = mft.GetAttributes() else {
        return Ok(false);
    };
    let is_async = attrs.GetUINT32(&MF_TRANSFORM_ASYNC).unwrap_or(0) != 0;
    if is_async {
        attrs
            .SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)
            .context("failed to unlock async MFT")?;
    }
    Ok(is_async)
}

unsafe fn configure_input_type(
    mft: &IMFTransform,
    codec: VideoCodec,
    init_w: u32,
    init_h: u32,
) -> Result<()> {
    let input_type: IMFMediaType = MFCreateMediaType().context("MFCreateMediaType failed")?;
    input_type
        .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
        .context("SetGUID major failed")?;
    let subtype = match codec {
        VideoCodec::H264 => MFVideoFormat_H264,
        VideoCodec::Hevc => MFVideoFormat_HEVC,
    };
    input_type
        .SetGUID(&MF_MT_SUBTYPE, &subtype)
        .context("SetGUID subtype failed")?;
    input_type
        .SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
        .context("SetUINT32 interlace failed")?;
    // HEVC MFTs require MF_MT_FRAME_SIZE before SetOutputType(NV12); stream-change updates to exact phone size.
    let packed_size = ((init_w.max(64) as u64) << 32) | (init_h.max(64) as u64);
    input_type
        .SetUINT64(&MF_MT_FRAME_SIZE, packed_size)
        .context("SetUINT64 frame size failed")?;
    let _ = input_type.SetUINT64(&MF_MT_FRAME_RATE, (60u64 << 32) | 1u64);
    let _ = input_type.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, (1u64 << 32) | 1u64);
    mft.SetInputType(0, &input_type, 0)
        .context("MFT SetInputType failed")?;
    Ok(())
}

unsafe fn configure_output_type_nv12(
    mft: &IMFTransform,
    fallback_w: u32,
    fallback_h: u32,
) -> Result<OutputFormat> {
    let mut idx = 0u32;
    loop {
        match mft.GetOutputAvailableType(0, idx) {
            Ok(avail) => {
                if let Ok(subtype) = avail.GetGUID(&MF_MT_SUBTYPE) {
                    if subtype == MFVideoFormat_NV12 {
                        if avail.GetUINT64(&MF_MT_FRAME_SIZE).unwrap_or(0) == 0 {
                            let packed =
                                ((fallback_w.max(64) as u64) << 32) | (fallback_h.max(64) as u64);
                            let _ = avail.SetUINT64(&MF_MT_FRAME_SIZE, packed);
                        }
                        mft.SetOutputType(0, &avail, 0)
                            .context("MFT SetOutputType(NV12) failed")?;
                        let current = mft.GetOutputCurrentType(0).unwrap_or(avail);
                        return Ok(parse_output_format(&current));
                    }
                }
                idx += 1;
            }
            Err(e) if e.code() == MF_E_NO_MORE_TYPES => {
                bail!("MFT does not expose NV12 output media type");
            }
            Err(e) => return Err(anyhow!("GetOutputAvailableType failed: {e}")),
        }
    }
}

unsafe fn parse_output_format(mt: &IMFMediaType) -> OutputFormat {
    let packed_size = mt.GetUINT64(&MF_MT_FRAME_SIZE).unwrap_or(0);
    let coded_w = (packed_size >> 32) as u32;
    let coded_h = (packed_size & 0xFFFF_FFFF) as u32;

    let stride = mt
        .GetUINT32(&MF_MT_DEFAULT_STRIDE)
        .map(|s| (s as i32).unsigned_abs() as usize)
        .unwrap_or(coded_w as usize)
        .max(coded_w as usize);

    let mut crop_x = 0u32;
    let mut crop_y = 0u32;
    let mut crop_w = coded_w;
    let mut crop_h = coded_h;

    let mut area_bytes = [0u8; std::mem::size_of::<MFVideoArea>()];
    if mt
        .GetBlob(&MF_MT_MINIMUM_DISPLAY_APERTURE, &mut area_bytes, None)
        .is_ok()
    {
        let area: MFVideoArea = std::ptr::read_unaligned(area_bytes.as_ptr() as *const _);
        if area.Area.cx > 0 && area.Area.cy > 0 {
            crop_x = area.OffsetX.value.max(0) as u32;
            crop_y = area.OffsetY.value.max(0) as u32;
            crop_w = (area.Area.cx as u32).min(coded_w.saturating_sub(crop_x));
            crop_h = (area.Area.cy as u32).min(coded_h.saturating_sub(crop_y));
        }
    }

    // Ensure even dimensions for NV12 chroma plane
    crop_x &= !1;
    crop_y &= !1;
    crop_w &= !1;
    crop_h &= !1;

    OutputFormat {
        coded_w,
        coded_h,
        stride,
        crop_x,
        crop_y,
        crop_w,
        crop_h,
    }
}

unsafe fn create_input_sample(annex_b: &[u8], pts_us: u64) -> Result<IMFSample> {
    let sample = MFCreateSample().context("MFCreateSample failed")?;
    let buf = MFCreateMemoryBuffer(annex_b.len() as u32).context("MFCreateMemoryBuffer failed")?;

    let mut dst_ptr: *mut u8 = std::ptr::null_mut();
    buf.Lock(&mut dst_ptr, None, None)
        .context("IMFMediaBuffer::Lock failed")?;
    std::ptr::copy_nonoverlapping(annex_b.as_ptr(), dst_ptr, annex_b.len());
    let _ = buf.Unlock();
    buf.SetCurrentLength(annex_b.len() as u32)
        .context("SetCurrentLength failed")?;

    sample.AddBuffer(&buf).context("sample AddBuffer failed")?;
    let _ = sample.SetSampleTime((pts_us as i64) * 10); // 100ns units
    Ok(sample)
}

unsafe fn extract_nv12_frame(
    sample: &IMFSample,
    fmt: OutputFormat,
    rotation: Rotation,
) -> Result<Nv12Frame> {
    if fmt.crop_w == 0 || fmt.crop_h == 0 {
        bail!("decoder output dimensions are zero before stream change");
    }

    let pts_us = sample
        .GetSampleTime()
        .map(|t| (t.max(0) / 10) as u64)
        .unwrap_or(0);

    let buffer: IMFMediaBuffer = sample
        .ConvertToContiguousBuffer()
        .context("ConvertToContiguousBuffer failed")?;

    let w = fmt.crop_w as usize;
    let h = fmt.crop_h as usize;
    let cx = fmt.crop_x as usize;
    let cy = fmt.crop_y as usize;

    let mut y_plane = vec![0u8; w * h];
    let mut uv_plane = vec![0u8; w * (h / 2)];

    if let Ok(buf2d) = buffer.cast::<IMF2DBuffer>() {
        let mut scanline0: *mut u8 = std::ptr::null_mut();
        let mut pitch: i32 = 0;
        buf2d
            .Lock2D(&mut scanline0, &mut pitch)
            .context("IMF2DBuffer::Lock2D failed")?;
        if pitch < 0 {
            let _ = buf2d.Unlock2D();
            bail!("negative pitch not supported");
        }
        let pitch = pitch as usize;
        let coded_h = fmt.coded_h as usize;

        for row in 0..h {
            let src = scanline0.add((cy + row) * pitch + cx);
            std::ptr::copy_nonoverlapping(src, y_plane.as_mut_ptr().add(row * w), w);
        }
        let uv_base = scanline0.add(coded_h * pitch);
        for row in 0..(h / 2) {
            let src = uv_base.add(((cy / 2) + row) * pitch + cx);
            std::ptr::copy_nonoverlapping(src, uv_plane.as_mut_ptr().add(row * w), w);
        }
        let _ = buf2d.Unlock2D();
    } else {
        let mut ptr: *mut u8 = std::ptr::null_mut();
        let mut current_len: u32 = 0;
        buffer
            .Lock(&mut ptr, None, Some(&mut current_len))
            .context("IMFMediaBuffer::Lock failed")?;
        let stride = fmt.stride.max(fmt.coded_w as usize);
        let coded_h = fmt.coded_h as usize;
        let needed = (coded_h + coded_h / 2) * stride;
        if (current_len as usize) < needed {
            let _ = buffer.Unlock();
            warn!(current_len, needed, "NV12 buffer smaller than expected");
            bail!("NV12 buffer truncated");
        }

        let slice = std::slice::from_raw_parts(ptr, current_len as usize);
        for row in 0..h {
            let src_off = (cy + row) * stride + cx;
            y_plane[row * w..(row + 1) * w].copy_from_slice(&slice[src_off..src_off + w]);
        }
        let uv_offset = coded_h * stride;
        for row in 0..(h / 2) {
            let src_off = uv_offset + ((cy / 2) + row) * stride + cx;
            uv_plane[row * w..(row + 1) * w].copy_from_slice(&slice[src_off..src_off + w]);
        }
        let _ = buffer.Unlock();
    }

    // Touch S_OK import so no unused warning
    let _ = S_OK;

    Ok(Nv12Frame {
        width: fmt.crop_w,
        height: fmt.crop_h,
        y_plane,
        uv_plane,
        pts_us,
        rotation,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn split_annex_b_access_units(bytes: &[u8]) -> Vec<(Vec<u8>, bool)> {
        // Split concatenated Annex-B stream into access units at AUD/SPS/IDR boundaries or frame boundaries.
        // Simple NALU scanner: group SPS+PPS+IDR together, and non-IDR slices individually.
        let mut nal_offsets = Vec::new();
        let mut i = 0;
        while i + 3 < bytes.len() {
            if bytes[i] == 0 && bytes[i + 1] == 0 && bytes[i + 2] == 1 {
                let start = if i > 0 && bytes[i - 1] == 0 { i - 1 } else { i };
                nal_offsets.push((start, i + 3));
                i += 3;
            } else {
                i += 1;
            }
        }
        let mut nals = Vec::new();
        for idx in 0..nal_offsets.len() {
            let (start, hdr_off) = nal_offsets[idx];
            let end = if idx + 1 < nal_offsets.len() {
                nal_offsets[idx + 1].0
            } else {
                bytes.len()
            };
            let nal_type = bytes[hdr_off] & 0x1F;
            nals.push((nal_type, &bytes[start..end]));
        }

        let mut aus = Vec::new();
        let mut pending_headers = Vec::new();
        for (nal_type, slice) in nals {
            match nal_type {
                7 | 8 | 6 | 9 => {
                    pending_headers.extend_from_slice(slice);
                }
                5 => {
                    let mut au = std::mem::take(&mut pending_headers);
                    au.extend_from_slice(slice);
                    aus.push((au, true));
                }
                1 => {
                    let mut au = std::mem::take(&mut pending_headers);
                    au.extend_from_slice(slice);
                    aus.push((au, false));
                }
                _ => {}
            }
        }
        aus
    }

    #[test]
    fn decode_h264_annex_b_from_ffmpeg() {
        let out = Command::new("ffmpeg")
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc=size=640x360:rate=30",
                "-t",
                "0.4",
                "-c:v",
                "libx264",
                "-profile:v",
                "high",
                "-tune",
                "zerolatency",
                "-slices",
                "1",
                "-x264-params",
                "sliced-threads=0",
                "-pix_fmt",
                "yuv420p",
                "-f",
                "h264",
                "pipe:1",
            ])
            .output()
            .expect("ffmpeg must be installed to run H264 decoder test");
        assert!(
            out.status.success(),
            "ffmpeg failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );

        let aus = split_annex_b_access_units(&out.stdout);
        assert!(aus.len() >= 8, "expected >= 8 access units, got {}", aus.len());

        let mut decoder = MfVideoDecoder::new(VideoCodec::H264).expect("H264 MFT init");
        let mut decoded = Vec::new();
        for (idx, (au, is_kf)) in aus.into_iter().enumerate() {
            let frames = decoder
                .decode(&au, (idx as u64) * 33_333, is_kf, Rotation::Deg0)
                .expect("decode failed");
            decoded.extend(frames);
        }

        assert!(
            decoded.len() >= 5,
            "expected >= 5 decoded NV12 frames, got {}",
            decoded.len()
        );
        let first = &decoded[0];
        assert_eq!(first.width, 640);
        assert_eq!(first.height, 360);
        assert_eq!(first.y_plane.len(), 640 * 360);
        assert_eq!(first.uv_plane.len(), 640 * 180);

        let min_y = *first.y_plane.iter().min().unwrap();
        let max_y = *first.y_plane.iter().max().unwrap();
        assert!(max_y - min_y > 40, "expected non-uniform testsrc luma");
    }

    fn split_hevc_annex_b_access_units(bytes: &[u8]) -> Vec<(Vec<u8>, bool)> {
        let mut nal_offsets = Vec::new();
        let mut i = 0;
        while i + 3 < bytes.len() {
            if bytes[i] == 0 && bytes[i + 1] == 0 && bytes[i + 2] == 1 {
                let start = if i > 0 && bytes[i - 1] == 0 { i - 1 } else { i };
                nal_offsets.push((start, i + 3));
                i += 3;
            } else {
                i += 1;
            }
        }
        let mut aus = Vec::new();
        let mut pending_headers = Vec::new();
        for idx in 0..nal_offsets.len() {
            let (start, hdr_off) = nal_offsets[idx];
            let end = if idx + 1 < nal_offsets.len() {
                nal_offsets[idx + 1].0
            } else {
                bytes.len()
            };
            let slice = &bytes[start..end];
            let nal_type = (bytes[hdr_off] >> 1) & 0x3F;
            match nal_type {
                32 | 33 | 34 | 35 | 39 | 40 => pending_headers.extend_from_slice(slice),
                19 | 20 | 21 => {
                    let mut au = std::mem::take(&mut pending_headers);
                    au.extend_from_slice(slice);
                    aus.push((au, true));
                }
                0..=9 => {
                    let mut au = std::mem::take(&mut pending_headers);
                    au.extend_from_slice(slice);
                    aus.push((au, false));
                }
                _ => {}
            }
        }
        aus
    }

    #[test]
    fn decode_hevc_annex_b_from_ffmpeg() {
        let out = Command::new("ffmpeg")
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc=size=640x360:rate=30",
                "-t",
                "0.5",
                "-c:v",
                "libx265",
                "-preset",
                "ultrafast",
                "-x265-params",
                "keyint=15:bframes=0:annexb=1:repeat-headers=1",
                "-pix_fmt",
                "yuv420p",
                "-f",
                "hevc",
                "pipe:1",
            ])
            .output()
            .expect("ffmpeg must be installed to run HEVC decoder test");
        assert!(
            out.status.success(),
            "ffmpeg failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );

        let aus = split_hevc_annex_b_access_units(&out.stdout);
        assert!(aus.len() >= 10, "expected >= 10 HEVC AUs, got {}", aus.len());

        let mut decoder = MfVideoDecoder::new(VideoCodec::Hevc).expect("HEVC MFT init");
        let mut decoded = Vec::new();
        for (idx, (au, is_kf)) in aus.into_iter().enumerate() {
            let frames = decoder
                .decode(&au, (idx as u64) * 33_333, is_kf, Rotation::Deg0)
                .expect("HEVC decode failed");
            decoded.extend(frames);
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        for _ in 0..10 {
            if decoded.len() >= 5 {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
            decoded.extend(decoder.drain_pending(Rotation::Deg0).unwrap_or_default());
        }

        assert!(
            decoded.len() >= 5,
            "expected >= 5 decoded HEVC NV12 frames, got {}",
            decoded.len()
        );
        let first = &decoded[0];
        assert_eq!(first.width, 640);
        assert_eq!(first.height, 360);
        assert_eq!(first.y_plane.len(), 640 * 360);
        assert_eq!(first.uv_plane.len(), 640 * 180);

        let min_y = *first.y_plane.iter().min().unwrap();
        let max_y = *first.y_plane.iter().max().unwrap();
        assert!(max_y - min_y > 40, "expected non-uniform testsrc HEVC luma");
    }
}
