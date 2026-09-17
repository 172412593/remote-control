use std::collections::VecDeque;
use std::mem::ManuallyDrop;
use std::ptr::{self, copy_nonoverlapping};
use std::slice;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use log::{info, warn};
use rayon::prelude::*;
use windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11Texture2D};
use windows::Win32::Media::MediaFoundation::{
    CODECAPI_AVEncCommonBufferSize, CODECAPI_AVEncCommonLowLatency, CODECAPI_AVEncCommonMaxBitRate,
    CODECAPI_AVEncCommonMeanBitRate, CODECAPI_AVEncCommonRateControlMode, ICodecAPI, IMFActivate,
    IMFMediaEventGenerator, IMFTransform, METransformHaveOutput, METransformNeedInput,
    MF_E_NO_EVENTS_AVAILABLE, MF_E_NOTACCEPTING, MF_E_TRANSFORM_NEED_MORE_INPUT,
    MF_E_TRANSFORM_STREAM_CHANGE, MF_EVENT_FLAG_NO_WAIT, MF_LOW_LATENCY,
    MF_MT_ALL_SAMPLES_INDEPENDENT, MF_MT_AVG_BITRATE, MF_MT_COMPRESSED, MF_MT_FRAME_RATE,
    MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE, MF_MT_MPEG2_LEVEL,
    MF_MT_MPEG2_PROFILE, MF_MT_PIXEL_ASPECT_RATIO, MF_MT_SUBTYPE, MF_MT_VIDEO_PROFILE,
    MF_TRANSFORM_ASYNC_UNLOCK, MF_VERSION, MFCreateDXGIDeviceManager, MFCreateDXGISurfaceBuffer,
    MFCreateMediaType, MFCreateMemoryBuffer, MFCreateSample, MFMediaType_Video, MFSTARTUP_LITE,
    MFT_CATEGORY_VIDEO_ENCODER, MFT_ENUM_FLAG_HARDWARE, MFT_ENUM_FLAG_SORTANDFILTER,
    MFT_FRIENDLY_NAME_Attribute, MFT_MESSAGE_COMMAND_DRAIN, MFT_MESSAGE_COMMAND_FLUSH,
    MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, MFT_MESSAGE_NOTIFY_END_OF_STREAM,
    MFT_MESSAGE_NOTIFY_END_STREAMING, MFT_MESSAGE_NOTIFY_START_OF_STREAM,
    MFT_MESSAGE_SET_D3D_MANAGER, MFT_OUTPUT_DATA_BUFFER, MFT_OUTPUT_STREAM_PROVIDES_SAMPLES,
    MFT_REGISTER_TYPE_INFO, MFTEnumEx, MFVideoFormat_H264, MFVideoFormat_NV12,
    MFVideoInterlace_Progressive, eAVEncCommonRateControlMode_CBR, eAVEncH264VLevel4_2,
    eAVEncH264VLevel5_2, eAVEncH264VProfile_Base,
};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoTaskMemFree};
use windows::Win32::System::Variant::{VARIANT, VARIANT_0, VARIANT_0_0, VARIANT_0_0_0, VT_UI4};
use windows::core::{Interface, PWSTR};

static MF_STARTED: OnceLock<bool> = OnceLock::new();

fn variant_u32(value: u32) -> VARIANT {
    VARIANT {
        Anonymous: VARIANT_0 {
            Anonymous: ManuallyDrop::new(VARIANT_0_0 {
                vt: VT_UI4,
                wReserved1: 0,
                wReserved2: 0,
                wReserved3: 0,
                Anonymous: VARIANT_0_0_0 { ulVal: value },
            }),
        },
    }
}

fn set_codec_api_value(
    codec_api: &ICodecAPI,
    key: &windows::core::GUID,
    value: &VARIANT,
    name: &str,
) {
    if let Err(error) = unsafe { codec_api.SetValue(key, value) } {
        // Hardware encoders expose different subsets of CodecAPI. Keep the
        // encoder usable when a driver does not implement an optional knob,
        // but make a missing rate limit visible in the host log.
        warn!("Media Foundation encoder rejected {name}: {error}");
    }
}

fn configure_rate_control(transform: &IMFTransform, bitrate: u32, fps: u32) {
    let Ok(codec_api) = transform.cast::<ICodecAPI>() else {
        warn!(
            "Media Foundation H.264 encoder does not expose ICodecAPI; peak bitrate cannot be enforced"
        );
        return;
    };

    // MF_MT_AVG_BITRATE describes the desired average. The CodecAPI values
    // below are the missing peak-control part: use CBR, set the same mean and
    // maximum rate, and keep the VBV buffer short for an interactive desktop.
    let cbr = variant_u32(eAVEncCommonRateControlMode_CBR.0 as u32);
    set_codec_api_value(
        &codec_api,
        &CODECAPI_AVEncCommonRateControlMode,
        &cbr,
        "CBR rate-control mode",
    );
    let mean_bitrate = variant_u32(bitrate);
    set_codec_api_value(
        &codec_api,
        &CODECAPI_AVEncCommonMeanBitRate,
        &mean_bitrate,
        "mean bitrate",
    );
    let max_bitrate = variant_u32(bitrate);
    set_codec_api_value(
        &codec_api,
        &CODECAPI_AVEncCommonMaxBitRate,
        &max_bitrate,
        "maximum bitrate",
    );
    let buffer_bits = bitrate
        .saturating_mul(4)
        .checked_div(fps.max(1))
        .unwrap_or(bitrate);
    let buffer_size = variant_u32(buffer_bits.max(bitrate / 10));
    set_codec_api_value(
        &codec_api,
        &CODECAPI_AVEncCommonBufferSize,
        &buffer_size,
        "VBV buffer size",
    );
}

fn ensure_media_foundation() -> bool {
    *MF_STARTED.get_or_init(|| unsafe {
        windows::Win32::Media::MediaFoundation::MFStartup(MF_VERSION, MFSTARTUP_LITE).is_ok()
    })
}

pub struct MfEncoder {
    shared: Arc<AsyncMft>,
    generator: IMFMediaEventGenerator,
    width: usize,
    height: usize,
    frame_duration_100ns: i64,
    next_pts_100ns: i64,
    nv12: Vec<u8>,
    _dxgi_manager: Option<windows::Win32::Media::MediaFoundation::IMFDXGIDeviceManager>,
    gpu_input_enabled: bool,
}

struct AsyncMft {
    transform: Mutex<IMFTransform>,
    output_provides_samples: bool,
    output_size: u32,
    bitrate: u32,
    fps: u32,
    events: Mutex<MftEvents>,
}

struct MftEvents {
    need_input: bool,
    outputs: VecDeque<Vec<u8>>,
    error: Option<String>,
}

impl MfEncoder {
    pub fn new(
        width: usize,
        height: usize,
        fps: u32,
        bitrate: u32,
        device: Option<ID3D11Device>,
    ) -> Option<Self> {
        if width < 2 || height < 2 || width % 2 != 0 || height % 2 != 0 {
            return None;
        }
        if !ensure_media_foundation() {
            warn!("Media Foundation encoder disabled because MFStartup failed");
            return None;
        }
        let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        let input_type =
            match make_video_type(MFVideoFormat_NV12, width, height, fps, bitrate, false) {
                Ok(value) => value,
                Err(error) => {
                    warn!("Media Foundation input type creation failed: {error}");
                    return None;
                }
            };
        let output_type =
            match make_video_type(MFVideoFormat_H264, width, height, fps, bitrate, true) {
                Ok(value) => value,
                Err(error) => {
                    warn!("Media Foundation output type creation failed: {error}");
                    return None;
                }
            };

        let input_info = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: MFVideoFormat_NV12,
        };
        let output_info = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: MFVideoFormat_H264,
        };
        let flags = MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER;
        let dxgi_manager = device.and_then(|device| {
            let mut reset_token = 0u32;
            let mut manager = None;
            if unsafe { MFCreateDXGIDeviceManager(&mut reset_token, &mut manager) }.is_err() {
                warn!("Media Foundation DXGI device manager creation failed; using system-memory NV12 input");
                return None;
            }
            let manager = manager?;
            if unsafe { manager.ResetDevice(&device, reset_token) }.is_err() {
                warn!("Media Foundation DXGI device manager reset failed; using system-memory NV12 input");
                return None;
            }
            Some(manager)
        });
        let mut activates: *mut Option<IMFActivate> = ptr::null_mut();
        let mut count = 0u32;
        if let Err(error) = unsafe {
            MFTEnumEx(
                MFT_CATEGORY_VIDEO_ENCODER,
                flags,
                Some(&input_info),
                Some(&output_info),
                &mut activates,
                &mut count,
            )
        } {
            warn!("Media Foundation H.264 MFT enumeration failed: {error}");
            return None;
        }
        if count == 0 {
            warn!("Media Foundation returned no hardware H.264 MFT for NV12");
        }

        let mut selected = None;
        for index in 0..count as usize {
            let activation = unsafe { activates.add(index).read() };
            let Some(activation) = activation else {
                continue;
            };
            let name = friendly_name(&activation);
            let Ok(transform) = (unsafe { activation.ActivateObject::<IMFTransform>() }) else {
                warn!(
                    "Media Foundation MFT activation failed: {}",
                    name.as_deref().unwrap_or("<unnamed MFT>")
                );
                continue;
            };
            if let Ok(attributes) = unsafe { transform.GetAttributes() } {
                let _ = unsafe { attributes.SetUINT32(&MF_LOW_LATENCY, 1) };
                let _ = unsafe { attributes.SetUINT32(&CODECAPI_AVEncCommonLowLatency, 1) };
                let _ = unsafe { attributes.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1) };
            }
            let mut gpu_input_enabled = false;
            if let Some(manager) = &dxgi_manager {
                if unsafe {
                    transform.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager.as_raw() as usize)
                }
                .is_ok()
                {
                    gpu_input_enabled = true;
                } else {
                    warn!(
                        "Media Foundation MFT rejected the D3D11 device manager; using system-memory input"
                    );
                }
            }
            // The Intel encoder requires the compressed output contract before
            // it accepts the raw NV12 input contract.
            if let Err(error) = unsafe { transform.SetOutputType(0, &output_type, 0) } {
                warn!(
                    "Media Foundation output type rejected by {}: {error}",
                    name.as_deref().unwrap_or("<unnamed MFT>")
                );
                continue;
            }
            if let Err(error) = unsafe { transform.SetInputType(0, &input_type, 0) } {
                warn!(
                    "Media Foundation input type rejected by {}: {error}",
                    name.as_deref().unwrap_or("<unnamed MFT>")
                );
                continue;
            }
            configure_rate_control(&transform, bitrate, fps);
            let Ok(output_info) = (unsafe { transform.GetOutputStreamInfo(0) }) else {
                warn!(
                    "Media Foundation output stream info unavailable for {}",
                    name.as_deref().unwrap_or("<unnamed MFT>")
                );
                continue;
            };
            let output_provides_samples =
                output_info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32 != 0;
            let output_size = output_info
                .cbSize
                .max((width * height / 2) as u32)
                .max(64 * 1024);
            let _ = unsafe { transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0) };
            let _ = unsafe { transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0) };
            let _ = unsafe { transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0) };
            info!(
                "Using Media Foundation hardware H.264 encoder: {}",
                name.unwrap_or_else(|| "<unnamed MFT>".to_owned())
            );
            selected = Some((
                transform,
                output_provides_samples,
                output_size,
                gpu_input_enabled,
            ));
            break;
        }
        if !activates.is_null() {
            unsafe {
                CoTaskMemFree(Some(activates as _));
            }
        }
        let (transform, output_provides_samples, output_size, gpu_input_enabled) = selected?;
        let shared = Arc::new(AsyncMft {
            transform: Mutex::new(transform),
            output_provides_samples,
            output_size,
            bitrate,
            fps,
            events: Mutex::new(MftEvents {
                need_input: false,
                outputs: VecDeque::new(),
                error: None,
            }),
        });
        let generator = {
            let transform = shared.transform.lock().ok()?;
            match transform.cast::<IMFMediaEventGenerator>() {
                Ok(generator) => generator,
                Err(error) => {
                    warn!(
                        "Media Foundation encoder does not expose IMFMediaEventGenerator: {error}"
                    );
                    return None;
                }
            }
        };
        Some(Self {
            shared,
            generator,
            width,
            height,
            frame_duration_100ns: 10_000_000i64 / fps.max(1) as i64,
            next_pts_100ns: 0,
            nv12: vec![0; width * height * 3 / 2],
            _dxgi_manager: dxgi_manager,
            gpu_input_enabled,
        })
    }

    pub fn encode(&mut self, bgra: &[u8]) -> Option<Vec<u8>> {
        bgra_to_nv12(bgra, self.width, self.height, &mut self.nv12);
        let buffer = match unsafe { MFCreateMemoryBuffer(self.nv12.len() as u32) } {
            Ok(buffer) => buffer,
            Err(error) => {
                warn!("Media Foundation input buffer creation failed: {error}");
                return None;
            }
        };
        let mut data = ptr::null_mut();
        let mut max_length = 0u32;
        let mut current_length = 0u32;
        if let Err(error) =
            unsafe { buffer.Lock(&mut data, Some(&mut max_length), Some(&mut current_length)) }
        {
            warn!("Media Foundation input buffer lock failed: {error}");
            return None;
        }
        if max_length < self.nv12.len() as u32 {
            let _ = unsafe { buffer.Unlock() };
            return None;
        }
        unsafe {
            copy_nonoverlapping(self.nv12.as_ptr(), data, self.nv12.len());
        }
        if let Err(error) = unsafe { buffer.Unlock() } {
            warn!("Media Foundation input buffer unlock failed: {error}");
            return None;
        }
        if let Err(error) = unsafe { buffer.SetCurrentLength(self.nv12.len() as u32) } {
            warn!("Media Foundation input buffer length failed: {error}");
            return None;
        }

        let sample = match unsafe { MFCreateSample() } {
            Ok(sample) => sample,
            Err(error) => {
                warn!("Media Foundation input sample creation failed: {error}");
                return None;
            }
        };
        if let Err(error) = unsafe { sample.AddBuffer(&buffer) } {
            warn!("Media Foundation input sample buffer attachment failed: {error}");
            return None;
        }
        if let Err(error) = unsafe { sample.SetSampleTime(self.next_pts_100ns) } {
            warn!("Media Foundation input timestamp failed: {error}");
            return None;
        }
        if let Err(error) = unsafe { sample.SetSampleDuration(self.frame_duration_100ns) } {
            warn!("Media Foundation input duration failed: {error}");
            return None;
        }
        self.submit_sample(&sample)
    }

    pub fn encode_nv12_texture(&mut self, texture: &ID3D11Texture2D) -> Option<Vec<u8>> {
        if !self.gpu_input_enabled {
            return None;
        }
        let buffer =
            match unsafe { MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, texture, 0, false) } {
                Ok(buffer) => buffer,
                Err(error) => {
                    warn!("Media Foundation DXGI surface buffer creation failed: {error}");
                    return None;
                }
            };
        let sample = match unsafe { MFCreateSample() } {
            Ok(sample) => sample,
            Err(error) => {
                warn!("Media Foundation GPU input sample creation failed: {error}");
                return None;
            }
        };
        if let Err(error) = unsafe { sample.AddBuffer(&buffer) } {
            warn!("Media Foundation GPU input buffer attachment failed: {error}");
            return None;
        }
        if let Err(error) = unsafe { sample.SetSampleTime(self.next_pts_100ns) } {
            warn!("Media Foundation GPU input timestamp failed: {error}");
            return None;
        }
        if let Err(error) = unsafe { sample.SetSampleDuration(self.frame_duration_100ns) } {
            warn!("Media Foundation GPU input duration failed: {error}");
            return None;
        }
        self.submit_sample(&sample)
    }

    fn submit_sample(
        &mut self,
        sample: &windows::Win32::Media::MediaFoundation::IMFSample,
    ) -> Option<Vec<u8>> {
        // Async MFTs advertise readiness through METransformNeedInput. Never
        // busy-loop on ProcessInput: if the encoder is still draining an
        // access unit, wait for the next event and keep the queue bounded.
        if !self
            .shared
            .wait_for_input(&self.generator, Duration::from_millis(12))
        {
            // An output event can arrive slightly before NeedInput. Return
            // that already encoded access unit, but do not discard the new
            // input frame merely because a previous output is queued.
            return if self.shared.has_error() {
                None
            } else {
                Some(
                    self.shared
                        .take_output(&self.generator, Duration::ZERO)
                        .unwrap_or_default(),
                )
            };
        }
        let input_result = {
            let transform = match self.shared.transform.lock() {
                Ok(transform) => transform,
                Err(_) => return None,
            };
            unsafe { transform.ProcessInput(0, sample, 0) }
        };
        match input_result {
            Ok(()) => {
                self.next_pts_100ns = self
                    .next_pts_100ns
                    .saturating_add(self.frame_duration_100ns);
            }
            Err(error) if error.code() == MF_E_NOTACCEPTING => {
                // The event callback is draining output. Treat this as a
                // transient back-pressure signal instead of killing the MFT.
                return Some(Vec::new());
            }
            Err(error) => {
                warn!("Media Foundation ProcessInput failed: {error}");
                self.shared.set_error(error.to_string());
                return None;
            }
        }
        Some(
            self.shared
                .take_output(&self.generator, Duration::from_millis(12))
                .unwrap_or_default(),
        )
    }
}

impl AsyncMft {
    fn set_error(&self, error: String) {
        if let Ok(mut events) = self.events.lock() {
            if events.error.is_none() {
                warn!("Media Foundation async encoder stopped: {error}");
                events.error = Some(error);
            }
        }
    }

    fn poll_events(&self, generator: &IMFMediaEventGenerator) {
        loop {
            let event = match unsafe { generator.GetEvent(MF_EVENT_FLAG_NO_WAIT) } {
                Ok(event) => event,
                Err(error) if error.code() == MF_E_NO_EVENTS_AVAILABLE => break,
                Err(error) => {
                    self.set_error(format!("Media Foundation event polling failed: {error}"));
                    break;
                }
            };
            let event_type = match unsafe { event.GetType() } {
                Ok(event_type) => event_type,
                Err(error) => {
                    self.set_error(format!("Media Foundation event type read failed: {error}"));
                    break;
                }
            };
            if event_type == METransformNeedInput.0 as u32 {
                if let Ok(mut events) = self.events.lock() {
                    events.need_input = true;
                }
            } else if event_type == METransformHaveOutput.0 as u32 {
                drain_outputs(self);
            } else {
                let status = unsafe { event.GetStatus() }.unwrap_or_default();
                if status.is_err() {
                    self.set_error(format!("Media Foundation encoder event failed: {status:?}"));
                }
            }
        }
    }

    fn wait_for_input(&self, generator: &IMFMediaEventGenerator, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            self.poll_events(generator);
            if let Ok(mut events) = self.events.lock() {
                if events.error.is_some() {
                    return false;
                }
                if events.need_input {
                    events.need_input = false;
                    return true;
                }
            } else {
                return false;
            }
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    fn has_error(&self) -> bool {
        self.events
            .lock()
            .map(|events| events.error.is_some())
            .unwrap_or(true)
    }

    fn take_output(
        &self,
        generator: &IMFMediaEventGenerator,
        timeout: Duration,
    ) -> Option<Vec<u8>> {
        let deadline = Instant::now() + timeout;
        loop {
            self.poll_events(generator);
            let mut events = self.events.lock().ok()?;
            if let Some(output) = events.outputs.pop_front() {
                return Some(output);
            }
            if events.error.is_some() || Instant::now() >= deadline {
                return None;
            }
            drop(events);
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}

impl Drop for MfEncoder {
    fn drop(&mut self) {
        // The encoder uses synchronous event polling rather than a pending
        // BeginGetEvent callback. Finish the MFT stream explicitly so the
        // driver releases its hardware session before the next reconnect.
        if let Ok(transform) = self.shared.transform.lock() {
            let _ = unsafe { transform.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0) };
            let _ = unsafe { transform.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0) };
            let _ = unsafe { transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0) };
            let _ = unsafe { transform.ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0) };
        }
    }
}

fn drain_outputs(shared: &AsyncMft) {
    // An asynchronous MFT emits one METransformHaveOutput event per output.
    // Call ProcessOutput exactly once for this event; calling it again in a
    // loop is E_UNEXPECTED on Intel's encoder and can poison the transform.
    match process_one_output(shared) {
        Ok(Some(data)) if !data.is_empty() => {
            if let Ok(mut events) = shared.events.lock() {
                // At most two encoded access units may wait here. If the
                // caller is late, preserve the newest one and discard an
                // obsolete predicted frame instead of growing latency.
                if events.outputs.len() >= 2 {
                    events.outputs.pop_front();
                }
                events.outputs.push_back(data);
            }
        }
        Ok(Some(_)) | Ok(None) => {}
        Err(error) if error.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => {}
        Err(error) if error.code() == MF_E_NOTACCEPTING => {}
        Err(error) if error.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
            if let Err(error) = renegotiate_output(shared) {
                shared.set_error(format!(
                    "Media Foundation output renegotiation failed: {error}"
                ));
            }
            // Wait for the next HaveOutput event after renegotiation.
        }
        Err(error) => {
            shared.set_error(format!("Media Foundation ProcessOutput failed: {error}"));
        }
    }
}

fn renegotiate_output(shared: &AsyncMft) -> windows::core::Result<()> {
    let transform = shared.transform.lock().map_err(|_| {
        windows::core::Error::new(
            windows::core::HRESULT(0x8000_4005u32 as i32),
            "transform mutex poisoned",
        )
    })?;
    let output_type = unsafe { transform.GetOutputAvailableType(0, 0)? };
    unsafe {
        transform.SetOutputType(0, &output_type, 0)?;
    }
    configure_rate_control(&transform, shared.bitrate, shared.fps);
    info!("Media Foundation H.264 output type renegotiated after stream change");
    Ok(())
}

fn process_one_output(shared: &AsyncMft) -> windows::core::Result<Option<Vec<u8>>> {
    let output_sample = if shared.output_provides_samples {
        None
    } else {
        let output_buffer = unsafe { MFCreateMemoryBuffer(shared.output_size)? };
        let sample = unsafe { MFCreateSample()? };
        unsafe {
            sample.AddBuffer(&output_buffer)?;
        }
        Some(sample)
    };
    let mut output = [MFT_OUTPUT_DATA_BUFFER {
        dwStreamID: 0,
        pSample: ManuallyDrop::new(output_sample),
        dwStatus: 0,
        pEvents: ManuallyDrop::new(None),
    }];
    let mut status = 0u32;
    let process_result = {
        let transform = shared.transform.lock().map_err(|_| {
            windows::core::Error::new(
                windows::core::HRESULT(0x8000_4005u32 as i32),
                "transform mutex poisoned",
            )
        })?;
        unsafe { transform.ProcessOutput(0, &mut output, &mut status) }
    };
    let sample = unsafe { ManuallyDrop::take(&mut output[0].pSample) };
    let events = unsafe { ManuallyDrop::take(&mut output[0].pEvents) };
    drop(events);
    process_result?;
    let Some(sample) = sample else {
        return Ok(None);
    };
    let buffer = unsafe { sample.ConvertToContiguousBuffer()? };
    let mut data = ptr::null_mut();
    let mut max_length = 0u32;
    let mut current_length = 0u32;
    unsafe {
        buffer.Lock(&mut data, Some(&mut max_length), Some(&mut current_length))?;
    }
    let encoded = unsafe { slice::from_raw_parts(data, current_length as usize).to_vec() };
    unsafe {
        buffer.Unlock()?;
    }
    Ok(Some(normalize_h264_access_unit(encoded)))
}

fn make_video_type(
    subtype: windows::core::GUID,
    width: usize,
    height: usize,
    fps: u32,
    bitrate: u32,
    compressed: bool,
) -> windows::core::Result<windows::Win32::Media::MediaFoundation::IMFMediaType> {
    let media_type = unsafe { MFCreateMediaType()? };
    unsafe {
        media_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        media_type.SetGUID(&MF_MT_SUBTYPE, &subtype)?;
        media_type.SetUINT64(&MF_MT_FRAME_SIZE, (width as u64) << 32 | height as u64)?;
        media_type.SetUINT64(&MF_MT_FRAME_RATE, (fps.max(1) as u64) << 32 | 1)?;
        media_type.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, (1u64 << 32) | 1)?;
        media_type.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        media_type.SetUINT32(&MF_MT_ALL_SAMPLES_INDEPENDENT, 1)?;
        media_type.SetUINT32(&MF_MT_COMPRESSED, compressed as u32)?;
        if compressed {
            media_type.SetUINT32(&MF_MT_AVG_BITRATE, bitrate)?;
            media_type.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_Base.0 as u32)?;
            media_type.SetUINT32(&MF_MT_VIDEO_PROFILE, eAVEncH264VProfile_Base.0 as u32)?;
            media_type.SetUINT32(&MF_MT_MPEG2_LEVEL, mf_h264_level(width, height, fps))?;
        }
    }
    Ok(media_type)
}

fn mf_h264_level(width: usize, height: usize, fps: u32) -> u32 {
    let macroblocks_per_second =
        width.div_ceil(16) as u64 * height.div_ceil(16) as u64 * fps.max(1) as u64;
    let level = if width >= 3_840 || macroblocks_per_second > 983_040 {
        // Windows' Media Foundation H.264 level enum stops at 5.2. The
        // browser path advertises a higher level when necessary, but 5.2 is
        // the highest level accepted by the Intel MFT on this machine.
        eAVEncH264VLevel5_2
    } else if width >= 2_560 || macroblocks_per_second > 245_760 {
        eAVEncH264VLevel5_2
    } else if width >= 1_920 || macroblocks_per_second > 108_000 {
        eAVEncH264VLevel4_2
    } else {
        eAVEncH264VLevel4_2
    };
    level.0 as u32
}

fn friendly_name(activate: &IMFActivate) -> Option<String> {
    let mut name = PWSTR::null();
    let mut name_len = 0u32;
    unsafe {
        activate
            .GetAllocatedString(&MFT_FRIENDLY_NAME_Attribute, &mut name, &mut name_len)
            .ok()?
    };
    let value = unsafe { name.as_wide() }.get(..name_len as usize)?;
    let text = String::from_utf16_lossy(value);
    unsafe {
        CoTaskMemFree(Some(name.0 as _));
    }
    Some(text)
}

fn bgra_to_nv12(source: &[u8], width: usize, height: usize, output: &mut [u8]) {
    let luma_len = width.saturating_mul(height);
    let required_source = luma_len.saturating_mul(4);
    let required_output = luma_len.saturating_mul(3).saturating_div(2);
    if width < 2 || height < 2 || source.len() < required_source || output.len() < required_output {
        return;
    }

    // NV12 chroma is one U/V pair for each 2x2 luma block. Generate both
    // planes in the same pass so every BGRA pixel is read only once instead
    // of once for Y and four more times for U/V.
    let (y_plane, uv_plane) = output.split_at_mut(luma_len);
    let source_row_bytes = width * 4;
    y_plane
        .par_chunks_mut(width * 2)
        .zip(uv_plane.par_chunks_mut(width))
        .enumerate()
        .for_each(|(pair_y, (y_rows, uv_row))| {
            let src_row0 =
                &source[pair_y * 2 * source_row_bytes..(pair_y * 2 + 1) * source_row_bytes];
            let src_row1 =
                &source[(pair_y * 2 + 1) * source_row_bytes..(pair_y * 2 + 2) * source_row_bytes];
            let (y_row0, y_row1) = y_rows.split_at_mut(width);
            for x in (0..width).step_by(2) {
                let i0 = x * 4;
                let i1 = i0 + 4;
                let pixels = [
                    (src_row0[i0], src_row0[i0 + 1], src_row0[i0 + 2]),
                    (src_row0[i1], src_row0[i1 + 1], src_row0[i1 + 2]),
                    (src_row1[i0], src_row1[i0 + 1], src_row1[i0 + 2]),
                    (src_row1[i1], src_row1[i1 + 1], src_row1[i1 + 2]),
                ];
                y_row0[x] = bgr_to_y(pixels[0].0, pixels[0].1, pixels[0].2);
                y_row0[x + 1] = bgr_to_y(pixels[1].0, pixels[1].1, pixels[1].2);
                y_row1[x] = bgr_to_y(pixels[2].0, pixels[2].1, pixels[2].2);
                y_row1[x + 1] = bgr_to_y(pixels[3].0, pixels[3].1, pixels[3].2);
                let u = pixels
                    .iter()
                    .map(|&(b, g, r)| bgr_to_u(b, g, r))
                    .sum::<i32>()
                    / 4;
                let v = pixels
                    .iter()
                    .map(|&(b, g, r)| bgr_to_v(b, g, r))
                    .sum::<i32>()
                    / 4;
                uv_row[x] = u.clamp(0, 255) as u8;
                uv_row[x + 1] = v.clamp(0, 255) as u8;
            }
        });
}

#[inline]
fn bgr_to_y(b: u8, g: u8, r: u8) -> u8 {
    (((66 * r as i32 + 129 * g as i32 + 25 * b as i32 + 128) >> 8) + 16).clamp(16, 235) as u8
}
#[inline]
fn bgr_to_u(b: u8, g: u8, r: u8) -> i32 {
    ((-38 * r as i32 - 74 * g as i32 + 112 * b as i32 + 128) >> 8) + 128
}
#[inline]
fn bgr_to_v(b: u8, g: u8, r: u8) -> i32 {
    ((112 * r as i32 - 94 * g as i32 - 18 * b as i32 + 128) >> 8) + 128
}

fn normalize_h264_access_unit(data: Vec<u8>) -> Vec<u8> {
    if data.starts_with(&[0, 0, 0, 1]) || data.starts_with(&[0, 0, 1]) {
        return data;
    }
    let mut output = Vec::with_capacity(data.len() + 32);
    let mut cursor = 0usize;
    while cursor + 4 <= data.len() {
        let size = u32::from_be_bytes([
            data[cursor],
            data[cursor + 1],
            data[cursor + 2],
            data[cursor + 3],
        ]) as usize;
        cursor += 4;
        if size == 0 || cursor + size > data.len() {
            return data;
        }
        output.extend_from_slice(&[0, 0, 0, 1]);
        output.extend_from_slice(&data[cursor..cursor + size]);
        cursor += size;
    }
    if cursor == data.len() { output } else { data }
}
