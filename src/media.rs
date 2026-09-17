use anyhow::{Context, Result};
use log::warn;
use openh264::OpenH264API;
use openh264::encoder::{
    BitRate, Complexity, Encoder, EncoderConfig, FrameRate, RateControlMode, UsageType,
};
use openh264::formats::{BgraSliceU8, YUVBuffer};
use opus::{Application, Bitrate, Channels, Encoder as OpusEncoder};
use rtc::media::Sample;
use rtc::media_stream::MediaStreamTrack;
use rtc::peer_connection::configuration::media_engine::{MIME_TYPE_H264, MIME_TYPE_OPUS};
use rtc::rtp_transceiver::rtp_sender::{
    RTCRtpCodec, RTCRtpCodecParameters, RTCRtpCodingParameters, RTCRtpEncodingParameters,
    RtpCodecKind,
};
use std::io::{BufReader, Read, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::watch;
use webrtc::media_stream::track_local::TrackLocal;
use webrtc::media_stream::track_local::static_sample::TrackLocalStaticSample;
use webrtc::rtp_transceiver::RtpSender;
use windows_sys::Win32::Media::{timeBeginPeriod, timeEndPeriod};

use crate::audio::{AudioHub, CHANNELS};
use crate::capture::{ResizePlan, ScreenCapture};
use crate::gpu::GpuNv12Converter;
use crate::metrics::Metrics;
use crate::mf_encoder::MfEncoder;

pub const VIDEO_PAYLOAD_TYPE: u8 = 102;
pub const AUDIO_PAYLOAD_TYPE: u8 = 111;

// DXGI only publishes a frame when the desktop changes. Keep the WebRTC
// video clock alive during a static desktop without re-encoding the screen.
// This is deliberately low frequency: normal screen changes still use the
// negotiated capture cadence, while an idle connection sends only a small
// amount of duplicate RTP traffic.
const VIDEO_IDLE_KEEPALIVE: Duration = Duration::from_millis(250);

// A peer can be closed before its detached blocking video task gets scheduled.
// Keep a small lifecycle barrier so the signaling path can wait until the
// encoder (especially a Media Foundation MFT) has actually been dropped before
// creating the replacement encoder.
pub struct VideoPumpLifecycle {
    running: AtomicBool,
    stopped: tokio::sync::Notify,
}

impl VideoPumpLifecycle {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            running: AtomicBool::new(false),
            stopped: tokio::sync::Notify::new(),
        })
    }

    pub async fn wait_stopped(&self) {
        loop {
            // Register the notification before checking `running`. Otherwise
            // the pump can set the flag to false and notify between the check
            // and `notified().await`, leaving a reconnect waiting until its
            // timeout even though the encoder has already exited.
            let notified = self.stopped.notified();
            if !self.running.load(Ordering::Acquire) {
                return;
            }
            notified.await;
        }
    }
}

struct VideoPumpGuard(Arc<VideoPumpLifecycle>);

impl Drop for VideoPumpGuard {
    fn drop(&mut self) {
        self.0.running.store(false, Ordering::Release);
        self.0.stopped.notify_waiters();
    }
}

// Tokio's Windows timer can otherwise coalesce the 8.33 ms cadence used by a
// 120 FPS stream into roughly 10 ms ticks. That makes a requested 120 FPS
// stream plateau around 100 FPS even when capture and encoding have enough
// headroom. Keep the 1 ms multimedia timer period scoped to the high-rate
// video pump so normal connections do not change the system timer globally.
struct HighResolutionTimerPeriod;

impl HighResolutionTimerPeriod {
    fn new() -> Option<Self> {
        let status = unsafe { timeBeginPeriod(1) };
        if status == 0 {
            Some(Self)
        } else {
            warn!("Unable to raise Windows multimedia timer resolution: status={status}");
            None
        }
    }
}

impl Drop for HighResolutionTimerPeriod {
    fn drop(&mut self) {
        let status = unsafe { timeEndPeriod(1) };
        if status != 0 {
            warn!("Unable to restore Windows multimedia timer resolution: status={status}");
        }
    }
}

struct FfmpegEncoder {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    output: Vec<u8>,
    primed: bool,
}

impl FfmpegEncoder {
    fn locate() -> Option<PathBuf> {
        let mut candidates = Vec::new();
        if let Ok(path) = std::env::var("LANFLOW_FFMPEG") {
            candidates.push(PathBuf::from(path));
        }
        candidates.push(PathBuf::from("ffmpeg.exe"));
        candidates.push(PathBuf::from(
            r"C:\Program Files\ffmpeg-master-latest-win64-gpl-shared\bin\ffmpeg.exe",
        ));
        candidates.into_iter().find(|path| {
            if path.components().count() == 1 {
                Command::new(path)
                    .arg("-version")
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status()
                    .is_ok()
            } else {
                path.is_file()
            }
        })
    }

    fn new(width: usize, height: usize, fps: u32, bitrate: u32) -> Option<Self> {
        let ffmpeg = Self::locate()?;
        // Keep the VBV window close to a few frames. A half-second buffer
        // looks fine in a file/streaming encoder, but on a remote desktop it
        // turns a large repaint into visible input lag.
        let safe_fps = fps.max(1) as u64;
        let average_frame_bytes = (bitrate as u64 / 8 / safe_fps).max(1);
        // Do not use QSV's max_frame_size here. On screen-content I-frames it
        // can spend hundreds of milliseconds forcing a frame under the cap,
        // creating exactly the latency spike this pipeline is trying to avoid.
        // CBR/VBV remains bounded to roughly four average frames instead.
        let vbv_size_bits = average_frame_bytes.saturating_mul(8).saturating_mul(4);
        let mut child = Command::new(ffmpeg)
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "rawvideo",
                "-pix_fmt",
                "bgra",
                "-s",
                &format!("{width}x{height}"),
                "-r",
                &fps.to_string(),
                "-i",
                "pipe:0",
                "-an",
                "-c:v",
                "h264_qsv",
                "-profile:v",
                "baseline",
                "-level:v",
                &h264_level(width, height, fps),
                "-b:v",
                &format!("{bitrate}"),
                "-maxrate",
                &format!("{bitrate}"),
                "-bufsize",
                &format!("{vbv_size_bits}"),
                "-bf",
                "0",
                "-look_ahead",
                "0",
                "-async_depth",
                "1",
                "-low_delay_brc",
                "1",
                "-vcm",
                "1",
                "-g",
                &fps.to_string(),
                "-keyint_min",
                &fps.to_string(),
                "-sc_threshold",
                "0",
                "-aud",
                "1",
                "-repeat_pps",
                "1",
                "-f",
                "h264",
                "pipe:1",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        let stdin = child.stdin.take()?;
        let stdout = child.stdout.take()?;
        Some(Self {
            child,
            stdin,
            stdout: BufReader::new(stdout),
            output: Vec::with_capacity(2 * 1024 * 1024),
            primed: false,
        })
    }

    fn encode(&mut self, frame: &[u8]) -> std::io::Result<Vec<u8>> {
        self.stdin.write_all(frame)?;
        // The access-unit parser needs the next AUD to know where the current
        // frame ends. Feed one duplicate only for the initial pipeline fill,
        // which adds one frame at most and keeps the pipe from building a queue.
        if !self.primed {
            self.stdin.write_all(frame)?;
            self.primed = true;
        }
        self.read_access_unit()
    }

    fn read_access_unit(&mut self) -> std::io::Result<Vec<u8>> {
        let mut chunk = [0u8; 64 * 1024];
        loop {
            if let Some(end) = second_aud_start(&self.output) {
                let access_unit = self.output.drain(..end).collect();
                return Ok(access_unit);
            }
            let size = self.stdout.read(&mut chunk)?;
            if size == 0 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "FFmpeg H.264 output ended",
                ));
            }
            self.output.extend_from_slice(&chunk[..size]);
        }
    }
}

fn h264_level(width: usize, height: usize, fps: u32) -> String {
    let macroblocks_per_second =
        width.div_ceil(16) as u64 * height.div_ceil(16) as u64 * fps.max(1) as u64;
    if width >= 3_840 || macroblocks_per_second > 983_040 {
        "6.2".to_owned()
    } else if width >= 2_560 || macroblocks_per_second > 245_760 {
        "5.2".to_owned()
    } else if width >= 1_920 || macroblocks_per_second > 108_000 {
        "4.2".to_owned()
    } else {
        "4.1".to_owned()
    }
}

fn h264_sdp_level(width: usize, height: usize, fps: u32) -> &'static str {
    match h264_level(width, height, fps).as_str() {
        "6.2" => "3e",
        "5.2" => "34",
        "4.2" => "2a",
        _ => "29",
    }
}

impl Drop for FfmpegEncoder {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn second_aud_start(data: &[u8]) -> Option<usize> {
    let mut cursor = 0;
    let mut aud_count = 0;
    while cursor + 4 < data.len() {
        let (start, prefix) = if data[cursor..].starts_with(&[0, 0, 0, 1]) {
            (cursor, 4)
        } else if data[cursor..].starts_with(&[0, 0, 1]) {
            (cursor, 3)
        } else {
            cursor += 1;
            continue;
        };
        if data[start + prefix] & 0x1f == 9 {
            aud_count += 1;
            if aud_count == 2 {
                return Some(start);
            }
        }
        cursor = start + prefix;
    }
    None
}

struct VideoEncoder {
    width: usize,
    height: usize,
    fps: u32,
    bitrate: u32,
    media_foundation: Option<MfEncoder>,
    hardware: Option<FfmpegEncoder>,
    software: Encoder,
    yuv: YUVBuffer,
}

fn ffmpeg_qsv_enabled() -> bool {
    // The FFmpeg pipe path is intentionally opt-in. Some QSV builds do not
    // emit Annex-B AUD NAL units even when `-aud 1` is requested, so the old
    // access-unit reader could wait forever before the first frame. Keep the
    // reliable OpenH264 fallback as the default until that path is replaced
    // with a bounded packet reader.
    std::env::var("LANFLOW_ENABLE_FFMPEG_QSV").ok().as_deref() == Some("1")
        && std::env::var("LANFLOW_DISABLE_FFMPEG").ok().as_deref() != Some("1")
}

impl VideoEncoder {
    fn new(
        width: usize,
        height: usize,
        fps: u32,
        bitrate: u32,
        mf_device: Option<windows::Win32::Graphics::Direct3D11::ID3D11Device>,
    ) -> Option<Self> {
        let config = EncoderConfig::new()
            .complexity(Complexity::Low)
            .num_threads(0)
            .bitrate(BitRate::from_bps(bitrate))
            .max_frame_rate(FrameRate::from_hz(fps as f32))
            .usage_type(UsageType::ScreenContentRealTime)
            .rate_control_mode(RateControlMode::Bitrate)
            .skip_frames(true)
            .scene_change_detect(true)
            .adaptive_quantization(false)
            .background_detection(false);
        let software = Encoder::with_api_config(OpenH264API::from_source(), config).ok()?;
        // Prefer the in-process asynchronous Media Foundation hardware encoder.
        // It removes the FFmpeg stdin/stdout pipe and the AUD-based access-unit
        // parser from the normal path. Keep an explicit escape hatch for
        // machines whose driver exposes an incompatible MFT.
        let media_foundation = if std::env::var("LANFLOW_DISABLE_MF").ok().as_deref() == Some("1") {
            None
        } else {
            MfEncoder::new(width, height, fps, bitrate, mf_device)
        };
        let hardware = if media_foundation.is_some() || !ffmpeg_qsv_enabled() {
            None
        } else {
            FfmpegEncoder::new(width, height, fps, bitrate)
        };
        if media_foundation.is_some() {
            log::info!("Using Media Foundation hardware H.264 encoder");
        } else if hardware.is_some() {
            log::info!("Using Intel QSV H.264 hardware encoder");
        } else {
            log::info!("Using OpenH264 software encoder (FFmpeg QSV is opt-in)");
        }
        Some(Self {
            width,
            height,
            fps,
            bitrate,
            media_foundation,
            hardware,
            software,
            yuv: YUVBuffer::new(width, height),
        })
    }

    fn encode(&mut self, pixels: &[u8], width: usize, height: usize) -> Option<Vec<u8>> {
        if let Some(media_foundation) = self.media_foundation.as_mut() {
            match media_foundation.encode(pixels) {
                Some(data) => return Some(data),
                None => {
                    warn!("Media Foundation H.264 encoder failed; falling back to FFmpeg/OpenH264");
                    self.media_foundation = None;
                    if self.hardware.is_none() && ffmpeg_qsv_enabled() {
                        self.hardware =
                            FfmpegEncoder::new(self.width, self.height, self.fps, self.bitrate);
                    }
                }
            }
        }
        if let Some(hardware) = self.hardware.as_mut() {
            match hardware.encode(pixels) {
                Ok(data) => return Some(data),
                Err(error) => {
                    warn!("QSV encoder failed ({error}); falling back to OpenH264");
                    self.hardware = None;
                }
            }
        }
        let source = BgraSliceU8::new(pixels, (width, height));
        self.yuv.read_bgra8(source);
        self.software
            .encode(&self.yuv)
            .ok()
            .map(|encoded| encoded.to_vec())
    }

    fn encode_gpu(
        &mut self,
        texture: &windows::Win32::Graphics::Direct3D11::ID3D11Texture2D,
    ) -> Option<Vec<u8>> {
        let Some(media_foundation) = self.media_foundation.as_mut() else {
            return None;
        };
        match media_foundation.encode_nv12_texture(texture) {
            Some(data) => Some(data),
            None => {
                warn!("Media Foundation GPU input failed; GPU capture frame dropped");
                self.media_foundation = None;
                None
            }
        }
    }
}

pub fn video_codec(width: usize, height: usize, fps: u32) -> RTCRtpCodecParameters {
    RTCRtpCodecParameters {
        rtp_codec: RTCRtpCodec {
            mime_type: MIME_TYPE_H264.to_owned(),
            clock_rate: 90_000,
            channels: 0,
            // Match webrtc-rs' registered H.264 profile for PT 102. Keeping
            // the codec parameters and payload type aligned is required by
            // the RTP sender after SDP negotiation.
            sdp_fmtp_line: format!(
                "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=4200{}",
                h264_sdp_level(width, height, fps),
            ),
            rtcp_feedback: vec![],
        },
        payload_type: VIDEO_PAYLOAD_TYPE,
        ..Default::default()
    }
}

pub fn audio_codec() -> RTCRtpCodecParameters {
    RTCRtpCodecParameters {
        rtp_codec: RTCRtpCodec {
            mime_type: MIME_TYPE_OPUS.to_owned(),
            clock_rate: 48_000,
            channels: CHANNELS as u16,
            sdp_fmtp_line: "minptime=10;useinbandfec=1".to_owned(),
            rtcp_feedback: vec![],
        },
        payload_type: AUDIO_PAYLOAD_TYPE,
        ..Default::default()
    }
}

pub fn new_track(
    codec: &RTCRtpCodecParameters,
    kind: RtpCodecKind,
    name: &str,
) -> Result<(Arc<TrackLocalStaticSample>, u32)> {
    let ssrc = rand::random::<u32>();
    let media_track = MediaStreamTrack::new(
        format!("lanflow-{name}-stream"),
        format!("lanflow-{name}-track"),
        format!("LanFlow {name}"),
        kind,
        vec![RTCRtpEncodingParameters {
            rtp_coding_parameters: RTCRtpCodingParameters {
                ssrc: Some(ssrc),
                ..Default::default()
            },
            codec: codec.rtp_codec.clone(),
            ..Default::default()
        }],
    );
    Ok((Arc::new(TrackLocalStaticSample::new(media_track)?), ssrc))
}

pub fn spawn_video_pump(
    track: Arc<TrackLocalStaticSample>,
    ssrc: u32,
    sender: Arc<dyn RtpSender>,
    capture: Arc<ScreenCapture>,
    fps: u32,
    bitrate: u32,
    preset: String,
    connection_ready: Arc<AtomicBool>,
    connection_stop: Arc<AtomicBool>,
    lifecycle: Arc<VideoPumpLifecycle>,
    metrics: Arc<Metrics>,
) {
    let runtime = tokio::runtime::Handle::current();
    // Mark the lifecycle as running before scheduling the blocking task. A
    // reconnect can close a peer before Tokio gets a chance to start this
    // task; leaving the flag false would make cleanup return early and allow
    // an old encoder to overlap the replacement encoder.
    lifecycle.running.store(true, Ordering::Release);
    tokio::task::spawn_blocking(move || {
        runtime.block_on(async move {
        let _lifecycle_guard = VideoPumpGuard(lifecycle);
        let mut frames = capture.subscribe();
        let (out_w, out_h) = capture.output_size(&preset);
        let mut encoder = None;
        let mut payload_type = None;
        let mut resized = Vec::new();
        let mut resize_plan = None;
        let mut last_capture_at: Option<Instant> = None;
        let mut last_frame_sequence: Option<u64> = None;
        let mut gpu_converter = None;
        let mut send_current_frame_first = true;
        let mut last_encoded: Option<bytes::Bytes> = None;
        let mut last_sample_sent_at: Option<Instant> = None;
        let mut was_ready = false;
        let output_at_higher_rate = fps > capture.refresh_rate();
        let _timer_period = if output_at_higher_rate {
            HighResolutionTimerPeriod::new()
        } else {
            None
        };
        let mut output_tick = tokio::time::interval(Duration::from_secs_f64(
            1.0 / fps.max(1) as f64,
        ));
        output_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            if connection_stop.load(Ordering::Acquire) {
                return;
            }
            if !connection_ready.load(Ordering::Acquire) {
                was_ready = false;
                last_encoded = None;
                last_sample_sent_at = None;
                tokio::time::sleep(Duration::from_millis(10)).await;
                continue;
            }
            if !was_ready {
                // ICE can recover from Disconnected to Connected without
                // recreating the peer. Treat that transition like a new
                // viewer so a static desktop is sent again immediately.
                send_current_frame_first = true;
                last_capture_at = None;
                last_frame_sequence = None;
                last_encoded = None;
                last_sample_sent_at = None;
                was_ready = true;
            }
            // DXGI publishes only when the desktop changes. A newly reopened
            // browser may subscribe after the last desktop update, so send
            // the current latest frame once before waiting for future changes.
            // This keeps reconnects live without turning the normal path into
            // a repeated encode loop.
            let frame = if send_current_frame_first {
                let current = frames.borrow().clone();
                if current.sequence == 0 {
                    loop {
                        match wait_for_frame_or_stop(&mut frames, &connection_stop).await {
                            FrameWaitResult::Frame(frame) => break frame,
                            FrameWaitResult::Idle => continue,
                            FrameWaitResult::Stopped => return,
                        }
                    }
                } else {
                    current
                }
            } else if output_at_higher_rate {
                // DXGI only publishes when the source display changes. For a
                // 120 FPS 1080p stream from a 60 Hz desktop, use the newest
                // captured frame on the output cadence instead of silently
                // falling back to 60 FPS.
                output_tick.tick().await;
                let current = frames.borrow().clone();
                if current.sequence == 0 {
                    continue;
                }
                current
            } else {
                match wait_for_frame_or_stop(&mut frames, &connection_stop).await {
                    FrameWaitResult::Frame(frame) => frame,
                    FrameWaitResult::Idle => {
                        let Some(last_sent) = last_sample_sent_at else {
                            continue;
                        };
                        let Some(data) = last_encoded.as_ref() else {
                            continue;
                        };
                        let elapsed = last_sent.elapsed();
                        if elapsed < VIDEO_IDLE_KEEPALIVE {
                            continue;
                        }
                        let sample = Sample {
                            data: data.clone(),
                            // Keep RTP timestamps aligned with wall-clock time
                            // while the desktop is static. Do not use the
                            // normal frame duration here: this packet is sent
                            // only after the idle interval has elapsed.
                            duration: elapsed.min(Duration::from_secs(1)),
                            ..Default::default()
                        };
                        let send_started = Instant::now();
                        if !write_sample_or_stop(
                            &track,
                            ssrc,
                            payload_type.expect("payload type set"),
                            &sample,
                            &connection_stop,
                        )
                        .await
                        {
                            warn!("Video RTP track closed while sending an idle keepalive");
                            return;
                        }
                        last_sample_sent_at = Some(Instant::now());
                        metrics.record_video_send(send_started.elapsed());
                        continue;
                    }
                    FrameWaitResult::Stopped => return,
                }
            };
            if let Some(previous) = last_frame_sequence {
                let skipped = frame.sequence.saturating_sub(previous.saturating_add(1));
                if skipped > 0 {
                    metrics.record_video_capture_skipped(skipped);
                }
            }
            last_frame_sequence = Some(frame.sequence);
            if encoder.is_none() {
                let mf_device = frame.gpu.as_ref().map(|gpu| gpu.device.0.clone());
                encoder = VideoEncoder::new(out_w, out_h, fps, bitrate, mf_device);
                if encoder.is_none() {
                    warn!("Video encoder initialization failed; retrying");
                    tokio::time::sleep(Duration::from_millis(250)).await;
                    continue;
                }
            }
            if payload_type.is_none() {
                let Ok(parameters) = sender.get_parameters().await else {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                    continue;
                };
                payload_type = parameters.rtp_parameters.codecs.iter().find(|c|
                    c.rtp_codec.mime_type.eq_ignore_ascii_case(MIME_TYPE_H264)
                    && c.rtp_codec.sdp_fmtp_line.split(';').any(|p| p.trim() == "packetization-mode=1")
                ).map(|codec| codec.payload_type);
                if let Some(payload_type) = payload_type {
                    log::info!("Negotiated H.264 payload type: {payload_type}");
                } else {
                    // TrackLocalStaticSample is configured with PT 102. Some
                    // WebRTC implementations briefly return an empty codec
                    // list while the answer is settling; do not discard the
                    // current frame forever in that transient state.
                    payload_type = Some(VIDEO_PAYLOAD_TYPE);
                    warn!("H.264 payload parameters were temporarily unavailable; using configured payload type {VIDEO_PAYLOAD_TYPE}");
                }
            }
            let encode_started = std::time::Instant::now();
            let encoded = if let Some(gpu_frame) = frame.gpu.as_ref() {
                let needs_new_converter = gpu_converter.as_ref().is_none_or(|converter: &GpuNv12Converter| {
                    converter.source_size() != (frame.width as u32, frame.height as u32)
                        || converter.output_size() != (out_w as u32, out_h as u32)
                });
                if needs_new_converter {
                    gpu_converter = GpuNv12Converter::new(
                        gpu_frame.device.0.clone(),
                        Arc::clone(&gpu_frame.context),
                        frame.width as u32,
                        frame.height as u32,
                        out_w as u32,
                        out_h as u32,
                        fps,
                    )
                    .map_err(|error| {
                        warn!("D3D11 GPU BGRA to NV12 converter initialization failed: {error}");
                    })
                    .ok();
                }
                if let Some(converter) = gpu_converter.as_mut() {
                    match converter.convert(&gpu_frame.texture.0) {
                        Ok(nv12) => {
                            let encoded = encoder
                                .as_mut()
                                .and_then(|encoder| encoder.encode_gpu(&nv12.0));
                            if encoded.is_none() {
                                // The capture worker will rebuild a CPU
                                // staging session. This keeps compatibility
                                // with MFTs or drivers that expose hardware
                                // H.264 but reject D3D11 surface input.
                                capture.disable_gpu_capture();
                            }
                            encoded
                        }
                        Err(error) => {
                            warn!("D3D11 GPU BGRA to NV12 conversion failed: {error}");
                            capture.disable_gpu_capture();
                            gpu_converter = None;
                            None
                        }
                    }
                } else {
                    capture.disable_gpu_capture();
                    None
                }
            } else {
                let pixels = if frame.width == out_w && frame.height == out_h {
                    frame.pixels.as_slice()
                } else {
                    if resize_plan.as_ref().is_none_or(|plan: &ResizePlan| !plan.matches(frame.width, frame.height, out_w, out_h)) {
                        resize_plan = Some(ResizePlan::new(frame.width, frame.height, out_w, out_h));
                    }
                    resize_plan.as_ref().expect("resize plan missing").resize_into(
                        &frame.pixels,
                        &mut resized,
                    );
                    resized.as_slice()
                };
                encoder.as_mut().and_then(|encoder| encoder.encode(pixels, out_w, out_h))
            };
            let Some(data) = encoded else {
                metrics.record_video_encode_drop();
                tokio::time::sleep(Duration::from_millis(2)).await;
                continue;
            };
            metrics.record_video_encode(encode_started.elapsed());
            if data.is_empty() {
                tokio::time::sleep(Duration::from_millis(2)).await;
                continue;
            }
            metrics.record_video_frame_age(frame.captured_at.elapsed());
            let target_duration = Duration::from_secs_f64(1.0 / fps.max(1) as f64);
            let capture_duration = if output_at_higher_rate {
                // The output ticker owns the RTP clock while a 120 FPS stream
                // reuses frames captured from a 60 Hz desktop.
                target_duration
            } else {
                last_capture_at
                    .and_then(|last| frame.captured_at.checked_duration_since(last))
                    .filter(|duration| {
                        *duration >= Duration::from_millis(2)
                            && *duration <= Duration::from_millis(100)
                    })
                    .unwrap_or(target_duration)
            };
            last_capture_at = Some(frame.captured_at);
            // At or below the source refresh rate, keep RTP timestamps aligned
            // with capture. Above it, the output ticker selected the fixed
            // duration above.
            let data = bytes::Bytes::from(data);
            last_encoded = Some(data.clone());
            let sample = Sample { data, duration: capture_duration, ..Default::default() };
            let send_started = std::time::Instant::now();
            if !write_sample_or_stop(
                &track,
                ssrc,
                payload_type.expect("payload type set"),
                &sample,
                &connection_stop,
            )
            .await
            {
                warn!("Video RTP track closed while sending a frame");
                return;
            }
            send_current_frame_first = false;
            last_sample_sent_at = Some(Instant::now());
            metrics.record_video_send(send_started.elapsed());
        }
    })
    });
}

enum FrameWaitResult {
    Frame(Arc<crate::capture::RawFrame>),
    Idle,
    Stopped,
}

async fn wait_for_frame_or_stop(
    frames: &mut watch::Receiver<Arc<crate::capture::RawFrame>>,
    connection_stop: &AtomicBool,
) -> FrameWaitResult {
    if connection_stop.load(Ordering::Acquire) {
        return FrameWaitResult::Stopped;
    }
    match tokio::time::timeout(Duration::from_millis(100), frames.changed()).await {
        Ok(Ok(())) => FrameWaitResult::Frame(frames.borrow().clone()),
        Ok(Err(_)) => FrameWaitResult::Stopped,
        Err(_) => FrameWaitResult::Idle,
    }
}

pub fn spawn_audio_pump(
    track: Arc<TrackLocalStaticSample>,
    ssrc: u32,
    sender: Arc<dyn RtpSender>,
    audio: Arc<AudioHub>,
    connection_ready: Arc<AtomicBool>,
    connection_stop: Arc<AtomicBool>,
    metrics: Arc<Metrics>,
) {
    tokio::spawn(async move {
        // Do not create the broadcast cursor until ICE is connected. This
        // prevents the first 160 ms of captured audio from expiring in the
        // bounded queue while SDP/ICE negotiation is still in progress.
        let mut samples = None;
        let mut encoder = match OpusEncoder::new(48_000, Channels::Stereo, Application::Audio) {
            Ok(encoder) => encoder,
            Err(error) => {
                warn!("Opus initialization failed: {error}");
                return;
            }
        };
        let _ = encoder.set_bitrate(Bitrate::Bits(128_000));
        let _ = encoder.set_vbr(true);
        let _ = encoder.set_inband_fec(true);
        let mut payload_type = None;
        loop {
            if connection_stop.load(Ordering::Acquire) {
                return;
            }
            if !connection_ready.load(Ordering::Acquire) {
                tokio::time::sleep(Duration::from_millis(10)).await;
                continue;
            }
            if payload_type.is_none() {
                let Ok(parameters) = sender.get_parameters().await else {
                    continue;
                };
                payload_type = parameters
                    .rtp_parameters
                    .codecs
                    .iter()
                    .find(|c| c.rtp_codec.mime_type.eq_ignore_ascii_case(MIME_TYPE_OPUS))
                    .map(|codec| codec.payload_type);
                if payload_type.is_none() {
                    continue;
                }
            }
            let samples = samples.get_or_insert_with(|| audio.subscribe());
            // Pace the RTP track from actual WASAPI frames. The previous
            // independent 20 ms ticker often observed the watch channel between
            // updates and injected a silent packet, producing audible gaps.
            let mut pcm = loop {
                if connection_stop.load(Ordering::Acquire) {
                    return;
                }
                tokio::select! {
                    result = samples.recv() => match result {
                        Ok(frame) => break frame,
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(frames)) => {
                            metrics.record_audio_lagged(frames as u64);
                            continue;
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
                    },
                    _ = tokio::time::sleep(Duration::from_millis(50)) => {
                        // WASAPI can stop publishing after an endpoint change.
                        // Wake periodically so a closed peer does not leave an
                        // audio task waiting forever on broadcast::recv().
                        continue;
                    },
                }
            };
            // If encoding/network scheduling falls behind, discard stale audio
            // and send the newest frame. This bounds latency instead of building
            // an audible, ever-growing queue.
            loop {
                match samples.try_recv() {
                    Ok(newer) => pcm = newer,
                    Err(tokio::sync::broadcast::error::TryRecvError::Lagged(frames)) => {
                        metrics.record_audio_lagged(frames as u64);
                        continue;
                    }
                    Err(tokio::sync::broadcast::error::TryRecvError::Empty) => break,
                    Err(tokio::sync::broadcast::error::TryRecvError::Closed) => return,
                }
            }
            let pcm_i16 = pcm
                .iter()
                .map(|sample| (sample.clamp(-1.0, 1.0) * i16::MAX as f32) as i16)
                .collect::<Vec<_>>();
            let mut encoded = vec![0u8; 4000];
            let encode_started = std::time::Instant::now();
            let size = match encoder.encode(&pcm_i16, &mut encoded) {
                Ok(size) => size,
                Err(_) => continue,
            };
            metrics.record_audio_encode(encode_started.elapsed());
            encoded.truncate(size);
            let sample = Sample {
                data: bytes::Bytes::from(encoded),
                duration: Duration::from_millis(10),
                ..Default::default()
            };
            let send_started = std::time::Instant::now();
            if !write_sample_or_stop(
                &track,
                ssrc,
                payload_type.expect("payload type set"),
                &sample,
                &connection_stop,
            )
            .await
            {
                return;
            }
            metrics.record_audio_send(send_started.elapsed());
        }
    });
}

// TrackLocalStaticSample writes into the peer driver's bounded event channel.
// Waiting there is normally the right backpressure policy, but a closed peer
// must be able to cancel that wait. Otherwise a dropped browser can leave the
// encoder and its RTP pump alive until the next reconnect, and enough such
// sessions eventually make new connections unstable.
async fn write_sample_or_stop(
    track: &TrackLocalStaticSample,
    ssrc: u32,
    payload_type: u8,
    sample: &Sample,
    connection_stop: &AtomicBool,
) -> bool {
    if connection_stop.load(Ordering::Acquire) {
        return false;
    }
    tokio::select! {
        result = track.write_sample(ssrc, payload_type, sample, &[]) => result.is_ok(),
        _ = wait_for_connection_stop(connection_stop) => false,
    }
}

async fn wait_for_connection_stop(connection_stop: &AtomicBool) {
    while !connection_stop.load(Ordering::Acquire) {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

pub async fn add_track(
    pc: &dyn webrtc::peer_connection::PeerConnection,
    track: Arc<TrackLocalStaticSample>,
) -> Result<Arc<dyn RtpSender>> {
    Ok(pc
        .add_track(track as Arc<dyn TrackLocal>)
        .await
        .context("add WebRTC track")?)
}
