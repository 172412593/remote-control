use anyhow::{Result, anyhow};
use log::{info, warn};
use rayon::prelude::*;
use serde::Serialize;
use std::sync::{
    Arc, Mutex, OnceLock,
    atomic::{AtomicBool, Ordering},
};
use std::thread;
use std::time::{Duration, Instant};
use tokio::sync::watch;
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_FORMAT_R16G16B16A16_FLOAT,
};
use windows_capture::d3d11::SendDirectX;
use windows_capture::d3d11::StagingTexture;
use windows_capture::dxgi_duplication_api::{
    DxgiDuplicationApi, DxgiDuplicationFormat, Error as DxgiError,
};
use windows_capture::monitor::Monitor;
use windows_sys::Win32::Foundation::POINT;
use windows_sys::Win32::Graphics::Gdi::{GetMonitorInfoW, MONITORINFO};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    GetCursorPos, GetSystemMetrics, SM_CXSCREEN, SM_CYSCREEN,
};

use crate::gpu::SharedDeviceContext;
use crate::metrics::Metrics;

pub struct RawFrame {
    pub pixels: Arc<Vec<u8>>, // packed BGRA8
    pub width: usize,
    pub height: usize,
    // Monotonic capture sequence. The media pump uses it to report frames
    // coalesced by the bounded latest-frame watch channel.
    pub sequence: u64,
    // Timestamp from the capture thread. The media pump uses this to keep RTP
    // pacing aligned with the monitor instead of the requested ceiling FPS.
    pub captured_at: Instant,
    // Optional GPU source texture. The capture worker prefers this path when
    // the driver exposes BGRA8; CPU pixels are populated by the fallback
    // staging path. Cursor telemetry is sent independently by the peer pump.
    pub gpu: Option<GpuFrame>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CursorPosition {
    pub visible: bool,
    pub x: f64,
    pub y: f64,
}

pub struct GpuFrame {
    pub texture: SendDirectX<windows::Win32::Graphics::Direct3D11::ID3D11Texture2D>,
    pub device: SendDirectX<windows::Win32::Graphics::Direct3D11::ID3D11Device>,
    pub context: SharedDeviceContext,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MonitorBounds {
    pub x: i32,
    pub y: i32,
    pub width: usize,
    pub height: usize,
}

#[derive(Clone, Debug, Serialize)]
pub struct MonitorInfo {
    pub id: String,
    pub index: usize,
    pub name: String,
    pub device_name: String,
    pub x: i32,
    pub y: i32,
    pub width: usize,
    pub height: usize,
    pub refresh_rate: u32,
    pub primary: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct MonitorSelection {
    index: usize,
    device_name: String,
}

#[derive(Clone)]
struct CaptureState {
    selection: MonitorSelection,
    info: MonitorInfo,
    preset: String,
}

pub struct ScreenCapture {
    frames: watch::Receiver<Arc<RawFrame>>,
    output_config: watch::Sender<(usize, usize)>,
    monitor_config: watch::Sender<MonitorSelection>,
    active_monitor: watch::Receiver<MonitorSelection>,
    gpu_capture_disabled: Arc<AtomicBool>,
    state: Mutex<CaptureState>,
}

impl ScreenCapture {
    pub fn start(preset: &str, metrics: Arc<Metrics>) -> Arc<Self> {
        let (initial_selection, initial_info) = initial_monitor();
        let screen_w = initial_info.width.max(2);
        let screen_h = initial_info.height.max(2);
        let (out_w, out_h) = output_size(screen_w, screen_h, preset);
        let blank = Arc::new(RawFrame {
            pixels: Arc::new(vec![0; out_w * out_h * 4]),
            width: out_w,
            height: out_h,
            sequence: 0,
            captured_at: Instant::now(),
            gpu: None,
        });
        let (tx, rx) = watch::channel(blank);
        let (output_config, output_config_rx) = watch::channel((out_w, out_h));
        let (monitor_config, monitor_config_rx) = watch::channel(initial_selection.clone());
        let (active_monitor_tx, active_monitor) = watch::channel(initial_selection.clone());
        let gpu_capture_disabled = Arc::new(AtomicBool::new(false));
        let state = CaptureState {
            selection: initial_selection.clone(),
            info: initial_info.clone(),
            preset: preset.to_owned(),
        };
        let capture_gpu_disabled = Arc::clone(&gpu_capture_disabled);
        thread::Builder::new()
            .name("lanflow-dxgi-capture".to_owned())
            .spawn(move || {
                capture_loop(
                    tx,
                    initial_selection,
                    out_w,
                    out_h,
                    output_config_rx,
                    monitor_config_rx,
                    active_monitor_tx,
                    capture_gpu_disabled,
                    metrics,
                )
            })
            .expect("failed to create screen capture thread");
        info!(
            "DXGI capture configured: {} {}x{} -> {out_w}x{out_h} @ {}Hz",
            initial_info.device_name, screen_w, screen_h, initial_info.refresh_rate
        );
        Arc::new(Self {
            frames: rx,
            output_config,
            monitor_config,
            active_monitor,
            gpu_capture_disabled,
            state: Mutex::new(state),
        })
    }

    pub fn subscribe(&self) -> watch::Receiver<Arc<RawFrame>> {
        self.frames.clone()
    }

    /// Ask the capture worker to leave the GPU texture path and rebuild a
    /// system-memory staging path. This is used when the selected encoder or
    /// D3D11 video processor rejects GPU input on a particular driver.
    pub fn disable_gpu_capture(&self) {
        self.gpu_capture_disabled.store(true, Ordering::Release);
    }

    pub fn output_size(&self, preset: &str) -> (usize, usize) {
        let Ok(state) = self.state.lock() else {
            return (2, 2);
        };
        output_size(state.info.width, state.info.height, preset)
    }

    pub fn refresh_rate(&self) -> u32 {
        self.state
            .lock()
            .map(|state| state.info.refresh_rate)
            .unwrap_or(60)
    }

    pub fn request_output(&self, preset: &str) {
        let requested = self.output_size(preset);
        if let Ok(mut state) = self.state.lock() {
            state.preset = preset.to_owned();
        }
        let _ = self.output_config.send(requested);
    }

    pub fn monitor_bounds(&self) -> MonitorBounds {
        self.state
            .lock()
            .map(|state| MonitorBounds {
                x: state.info.x,
                y: state.info.y,
                width: state.info.width,
                height: state.info.height,
            })
            .unwrap_or_default()
    }

    pub fn selected_monitor(&self) -> MonitorInfo {
        self.state
            .lock()
            .map(|state| state.info.clone())
            .unwrap_or_else(|_| fallback_monitor_info())
    }

    pub fn validate_monitor(&self, id: &str) -> Result<()> {
        find_monitor(id).map(|_| ())
    }

    pub async fn select_monitor(&self, id: &str) -> Result<MonitorInfo> {
        let selected = find_monitor(id)?;
        let selection = MonitorSelection {
            index: selected.index,
            device_name: selected.device_name.clone(),
        };
        let (previous_selection, previous_output, requested_output) = self
            .state
            .lock()
            .map(|state| {
                (
                    state.selection.clone(),
                    output_size(state.info.width, state.info.height, &state.preset),
                    output_size(selected.width, selected.height, &state.preset),
                )
            })
            .map_err(|_| anyhow!("capture state is unavailable"))?;
        if selection == previous_selection {
            return Ok(selected);
        }
        let _ = self.output_config.send(requested_output);
        self.monitor_config
            .send(selection.clone())
            .map_err(|_| anyhow!("capture monitor worker has stopped"))?;
        let switch_result = tokio::time::timeout(
            Duration::from_secs(5),
            wait_for_active_monitor(self.active_monitor.clone(), &selection),
        )
        .await;
        if !matches!(switch_result, Ok(Ok(()))) {
            // Keep the public selection transactional. If the target output
            // cannot produce a frame, restore the last confirmed monitor and
            // dimensions instead of leaving API state ahead of DXGI state.
            let _ = self.output_config.send(previous_output);
            let _ = self.monitor_config.send(previous_selection.clone());
            let _ = tokio::time::timeout(
                Duration::from_secs(2),
                wait_for_active_monitor(self.active_monitor.clone(), &previous_selection),
            )
            .await;
            return Err(anyhow!(
                "timed out waiting for the selected display to produce a frame"
            ));
        }
        self.state
            .lock()
            .map(|mut state| {
                state.selection = selection;
                state.info = selected.clone();
            })
            .map_err(|_| anyhow!("capture state is unavailable"))?;
        info!(
            "DXGI monitor switch confirmed: {} ({}x{} @ {}Hz)",
            selected.device_name, selected.width, selected.height, selected.refresh_rate
        );
        Ok(selected)
    }
}

fn find_monitor(id: &str) -> Result<MonitorInfo> {
    enumerate_monitors()?
        .into_iter()
        .find(|monitor| {
            monitor.id == id || monitor.device_name == id || monitor.index.to_string() == id
        })
        .ok_or_else(|| anyhow!("display monitor not found: {id}"))
}

async fn wait_for_active_monitor(
    mut active: watch::Receiver<MonitorSelection>,
    expected: &MonitorSelection,
) -> Result<()> {
    loop {
        if *active.borrow() == *expected {
            return Ok(());
        }
        active
            .changed()
            .await
            .map_err(|_| anyhow!("capture monitor worker has stopped"))?;
    }
}

pub fn enumerate_monitors() -> Result<Vec<MonitorInfo>> {
    let monitors = Monitor::enumerate().map_err(|error| anyhow!("enumerate monitors: {error}"))?;
    let primary = Monitor::primary().ok();
    monitors
        .into_iter()
        .map(|monitor| monitor_info(monitor, primary))
        .collect()
}

fn initial_monitor() -> (MonitorSelection, MonitorInfo) {
    if let Ok(primary) = Monitor::primary() {
        if let Ok(info) = monitor_info(primary, Some(primary)) {
            return (
                MonitorSelection {
                    index: info.index,
                    device_name: info.device_name.clone(),
                },
                info,
            );
        }
    }
    let info = fallback_monitor_info();
    (
        MonitorSelection {
            index: info.index,
            device_name: info.device_name.clone(),
        },
        info,
    )
}

fn fallback_monitor_info() -> MonitorInfo {
    let width = unsafe { GetSystemMetrics(SM_CXSCREEN) }.max(2) as usize;
    let height = unsafe { GetSystemMetrics(SM_CYSCREEN) }.max(2) as usize;
    MonitorInfo {
        id: "\\\\.\\DISPLAY1".to_owned(),
        index: 1,
        name: "Primary display".to_owned(),
        device_name: "\\\\.\\DISPLAY1".to_owned(),
        x: 0,
        y: 0,
        width,
        height,
        refresh_rate: 60,
        primary: true,
    }
}

fn monitor_info(monitor: Monitor, primary: Option<Monitor>) -> Result<MonitorInfo> {
    let device_name = monitor
        .device_name()
        .map_err(|error| anyhow!("read monitor device name: {error}"))?;
    let bounds = monitor_bounds_for(monitor)?;
    let refresh_rate = monitor
        .refresh_rate()
        .ok()
        .filter(|rate| (30..=240).contains(rate))
        .unwrap_or(60);
    let name = monitor.name().unwrap_or_else(|_| device_name.clone());
    let index = monitor.index().unwrap_or(1);
    let primary = primary.is_some_and(|primary| primary == monitor);
    Ok(MonitorInfo {
        id: device_name.clone(),
        index,
        name,
        device_name,
        x: bounds.x,
        y: bounds.y,
        width: bounds.width,
        height: bounds.height,
        refresh_rate,
        primary,
    })
}

fn monitor_bounds_for(monitor: Monitor) -> Result<MonitorBounds> {
    let mut info = MONITORINFO::default();
    info.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
    let ok = unsafe { GetMonitorInfoW(monitor.as_raw_hmonitor(), &mut info) } != 0;
    if !ok {
        return Err(anyhow!("GetMonitorInfoW failed"));
    }
    let rect = info.rcMonitor;
    Ok(MonitorBounds {
        x: rect.left,
        y: rect.top,
        width: (rect.right - rect.left).max(2) as usize,
        height: (rect.bottom - rect.top).max(2) as usize,
    })
}

fn output_size(screen_w: usize, screen_h: usize, preset: &str) -> (usize, usize) {
    let target_w = match preset {
        "720p" => 1280.min(screen_w),
        "1440p" => 2560.min(screen_w),
        "native" => screen_w,
        _ => 1920.min(screen_w),
    };
    let mut target_h = ((target_w as f64) * screen_h as f64 / screen_w as f64) as usize;
    let mut target_w = target_w;
    // Presets are vertical-resolution ceilings. Preserve the source aspect
    // ratio, so a 3:2 2880x1920 desktop becomes 1620x1080 or 2160x1440;
    // neither mode needlessly carries a 1280/1706-pixel vertical frame.
    let max_height = match preset {
        "720p" => Some(720),
        "1440p" => Some(1440),
        "native" => None,
        _ => Some(1080),
    };
    if let Some(max_height) = max_height.filter(|max_height| target_h > *max_height) {
        target_h = max_height;
        target_w = ((target_h as f64) * screen_w as f64 / screen_h as f64) as usize;
    }
    target_h = target_h.max(2).min(screen_h);
    (target_w.max(2) & !1, target_h & !1)
}

fn capture_loop(
    tx: watch::Sender<Arc<RawFrame>>,
    initial_selection: MonitorSelection,
    mut out_w: usize,
    mut out_h: usize,
    mut output_config: watch::Receiver<(usize, usize)>,
    mut monitor_config: watch::Receiver<MonitorSelection>,
    active_monitor: watch::Sender<MonitorSelection>,
    gpu_capture_disabled: Arc<AtomicBool>,
    metrics: Arc<Metrics>,
) {
    let mut active_selection = initial_selection.clone();
    let mut pending_selection = initial_selection;
    let mut reported_selection = active_selection.clone();
    let mut duplication = None;
    let mut staging = None;
    let mut shared_context = None;
    let mut gpu_capture_active = false;
    let mut packed = Vec::new();
    let mut converted_bgra = Vec::new();
    let mut resize_plan = None;
    let mut sequence = 0u64;

    loop {
        if gpu_capture_active && gpu_capture_disabled.load(Ordering::Acquire) {
            // A GPU encoder/converter failure can happen after the first
            // frame. Recreate the duplication session on the CPU path so a
            // static desktop also produces a fresh fallback frame.
            let _ = duplication.take();
            shared_context = None;
            staging = None;
            gpu_capture_active = false;
            continue;
        }
        if monitor_config.has_changed().unwrap_or(false) {
            pending_selection = monitor_config.borrow_and_update().clone();
        }

        if duplication.is_some() && pending_selection != active_selection {
            // A display switch must release every object that references the
            // old output before creating a new duplication session.
            let _ = duplication.take();
            shared_context = None;
            staging = None;
            thread::sleep(Duration::from_millis(100));
            continue;
        }

        if duplication.is_none() {
            let use_gpu_capture = !gpu_capture_disabled.load(Ordering::Acquire);
            match open_capture_session(&pending_selection, use_gpu_capture) {
                Ok((new_duplication, new_staging, new_context)) => {
                    active_selection = pending_selection.clone();
                    gpu_capture_active =
                        use_gpu_capture && new_duplication.format() == DxgiDuplicationFormat::Bgra8;
                    duplication = Some(new_duplication);
                    staging = new_staging;
                    shared_context = new_context;
                    info!(
                        "DXGI duplication capture session active on {}",
                        active_selection.device_name
                    );
                }
                Err(error) => {
                    warn!("DXGI duplication initialization/rebuild failed: {error:#}");
                    // Keep retrying: display drivers can take a few hundred
                    // milliseconds to publish a newly selected output.
                    thread::sleep(Duration::from_millis(250));
                    continue;
                }
            }
        }

        if duplication.is_none() {
            thread::sleep(Duration::from_millis(50));
            continue;
        }
        let result = duplication
            .as_mut()
            .expect("DXGI duplication session missing")
            // 16 ms is slightly shorter than a 60 Hz refresh interval
            // (16.67 ms), which can turn a harmless early timeout plus the
            // old 2 ms sleep into a missed refresh. A 20 ms wait still keeps
            // monitor switches responsive while avoiding that cadence hole.
            .acquire_next_frame(20);
        let mut frame = match result {
            Ok(frame) => frame,
            Err(DxgiError::Timeout) => continue,
            Err(DxgiError::AccessLost) => {
                warn!("DXGI duplication access lost; rebuilding capture session");
                // Do not call recreate_options() on the failed duplication.
                // Windows can keep the old output lease alive briefly and
                // return ACCESS_DENIED from that path. Drop every dependent
                // D3D11 object, wait for the compositor to release it, then
                // create a fresh Monitor + duplication pair.
                let _ = duplication.take();
                shared_context = None;
                staging = None;
                thread::sleep(Duration::from_millis(250));
                continue;
            }
            Err(error) => {
                warn!("DXGI frame acquisition failed: {error}");
                thread::sleep(Duration::from_millis(50));
                continue;
            }
        };
        let width = frame.width() as usize;
        let height = frame.height() as usize;
        let frame_format = frame.format();
        let capture_started = std::time::Instant::now();
        let captured_at = Instant::now();
        sequence = sequence.wrapping_add(1);
        if output_config.has_changed().unwrap_or(false) {
            let (new_w, new_h) = *output_config.borrow_and_update();
            if (new_w, new_h) != (out_w, out_h) {
                out_w = new_w;
                out_h = new_h;
                resize_plan = None;
                info!("DXGI capture output switched to {out_w}x{out_h}");
            }
        }
        if gpu_capture_active && frame_format != DxgiDuplicationFormat::Bgra8 {
            // The video processor path intentionally accepts SDR BGRA8 only.
            // HDR desktops expose FP16 surfaces; keep the existing accurate
            // CPU tone-map for those frames instead of feeding the wrong
            // format to the GPU processor.
            gpu_capture_active = false;
            shared_context = None;
        }
        if gpu_capture_active {
            let Some(context) = shared_context.as_ref() else {
                continue;
            };
            let gpu = GpuFrame {
                texture: SendDirectX::new(frame.texture().clone()),
                device: SendDirectX::new(frame.device().clone()),
                context: Arc::clone(context),
            };
            if tx
                .send(Arc::new(RawFrame {
                    pixels: Arc::new(Vec::new()),
                    width,
                    height,
                    sequence,
                    captured_at,
                    gpu: Some(gpu),
                }))
                .is_err()
            {
                return;
            }
            if reported_selection != active_selection {
                let _ = active_monitor.send(active_selection.clone());
                reported_selection = active_selection.clone();
            }
            metrics.record_capture(capture_started.elapsed());
            continue;
        }
        let required_format = dxgi_format(frame_format);
        let staging_needs_rebuild = staging.as_ref().is_none_or(|staging| {
            let desc = staging.desc();
            desc.Width != width as u32
                || desc.Height != height as u32
                || desc.Format != required_format
        });
        if staging_needs_rebuild {
            let Ok(new_staging) =
                StagingTexture::new(frame.device(), width as u32, height as u32, required_format)
            else {
                continue;
            };
            staging = Some(new_staging);
        }
        let Some(staging_texture) = staging.as_mut() else {
            continue;
        };
        let Ok(buffer) = frame.buffer_with(staging_texture) else {
            continue;
        };
        let raw_source = buffer.as_nopadding_buffer(&mut packed);
        let format = buffer.format();
        let source = match format {
            DxgiDuplicationFormat::Bgra8 => raw_source,
            DxgiDuplicationFormat::Rgba8 => {
                rgba8_to_bgra8(raw_source, &mut converted_bgra, width, height)
            }
            // HDR desktops can expose R16G16B16A16_FLOAT. Convert it to
            // display BGRA8 before the existing resize/encoder path; treating
            // this 8-byte format as BGRA8 is what caused the purple image.
            DxgiDuplicationFormat::Rgba16F => {
                rgba16f_to_bgra8(raw_source, &mut converted_bgra, width, height)
            }
        };
        let pixels = if width == out_w && height == out_h {
            source.to_vec()
        } else {
            if resize_plan
                .as_ref()
                .is_none_or(|plan: &ResizePlan| !plan.matches(width, height, out_w, out_h))
            {
                resize_plan = Some(ResizePlan::new(width, height, out_w, out_h));
            }
            resize_plan
                .as_ref()
                .expect("resize plan missing")
                .resize(source)
        };
        // Keep the cursor out of the encoded image. It is sent independently
        // over the cursor data channel so moving it cannot force a video
        // repaint or wait behind a large encoded frame.
        let pixels = pixels;
        if tx
            .send(Arc::new(RawFrame {
                pixels: Arc::new(pixels),
                width: out_w,
                height: out_h,
                sequence,
                captured_at,
                gpu: None,
            }))
            .is_err()
        {
            return;
        }
        if reported_selection != active_selection {
            let _ = active_monitor.send(active_selection.clone());
            reported_selection = active_selection.clone();
        }
        metrics.record_capture(capture_started.elapsed());
    }
}

fn resolve_monitor(selection: &MonitorSelection) -> Result<Monitor> {
    let monitors = Monitor::enumerate().map_err(|error| anyhow!("enumerate monitors: {error}"))?;
    if let Some(monitor) = monitors.iter().copied().find(|monitor| {
        monitor.device_name().ok().as_deref() == Some(selection.device_name.as_str())
    }) {
        return Ok(monitor);
    }
    Monitor::from_index(selection.index)
        .map_err(|error| anyhow!("resolve monitor {}: {error}", selection.device_name))
}

fn open_capture_session(
    selection: &MonitorSelection,
    use_gpu_capture: bool,
) -> Result<(
    DxgiDuplicationApi,
    Option<StagingTexture>,
    Option<SharedDeviceContext>,
)> {
    let monitor = resolve_monitor(selection)?;
    let duplication = DxgiDuplicationApi::new_options(monitor, &[DxgiDuplicationFormat::Bgra8])
        .map_err(|error| anyhow!("create DXGI duplication: {error}"))?;
    // `DxgiDuplicationFrame::buffer()` creates a new staging texture on every
    // frame. Reuse one texture for the lifetime of the duplication session;
    // this removes a high-frequency D3D11 allocation from the capture path.
    // The GPU processor currently accepts BGRA8. HDR/FP16 duplication frames
    // start directly on the compatible CPU staging path.
    let gpu_compatible = use_gpu_capture && duplication.format() == DxgiDuplicationFormat::Bgra8;
    let staging = if gpu_compatible {
        None
    } else {
        Some(
            create_staging(&duplication)
                .map_err(|error| anyhow!("create DXGI staging texture: {error}"))?,
        )
    };
    let shared_context = gpu_context(Some(&duplication), gpu_compatible);
    Ok((duplication, staging, shared_context))
}

fn gpu_context(
    duplication: Option<&DxgiDuplicationApi>,
    enabled: bool,
) -> Option<SharedDeviceContext> {
    if !enabled {
        return None;
    }
    let duplication = duplication?;
    Some(Arc::new(Mutex::new(SendDirectX::new(
        duplication.device_context().clone(),
    ))))
}

fn create_staging(
    duplication: &DxgiDuplicationApi,
) -> Result<StagingTexture, windows_capture::d3d11::Error> {
    create_staging_for_format(duplication, duplication.format())
}

fn create_staging_for_format(
    duplication: &DxgiDuplicationApi,
    format: DxgiDuplicationFormat,
) -> Result<StagingTexture, windows_capture::d3d11::Error> {
    StagingTexture::new(
        duplication.device(),
        duplication.width(),
        duplication.height(),
        dxgi_format(format),
    )
}

fn dxgi_format(
    format: DxgiDuplicationFormat,
) -> windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT {
    match format {
        DxgiDuplicationFormat::Bgra8 => DXGI_FORMAT_B8G8R8A8_UNORM,
        DxgiDuplicationFormat::Rgba8 => DXGI_FORMAT_R8G8B8A8_UNORM,
        DxgiDuplicationFormat::Rgba16F => DXGI_FORMAT_R16G16B16A16_FLOAT,
    }
}

fn rgba8_to_bgra8<'a>(
    source: &[u8],
    output: &'a mut Vec<u8>,
    width: usize,
    height: usize,
) -> &'a [u8] {
    let pixels = width.saturating_mul(height);
    output.resize(pixels.saturating_mul(4), 0);
    for (src, dst) in source.chunks_exact(4).zip(output.chunks_exact_mut(4)) {
        dst.copy_from_slice(&[src[2], src[1], src[0], src[3]]);
    }
    output
}

fn rgba16f_to_bgra8<'a>(
    source: &[u8],
    output: &'a mut Vec<u8>,
    width: usize,
    height: usize,
) -> &'a [u8] {
    let pixels = width.saturating_mul(height);
    output.resize(pixels.saturating_mul(4), 0);
    let lut = rgba16f_to_srgb_lut();
    source
        .par_chunks_exact(8)
        .zip(output.par_chunks_exact_mut(4))
        .for_each(|(src, dst)| {
            let r = lut[u16::from_le_bytes([src[0], src[1]]) as usize];
            let g = lut[u16::from_le_bytes([src[2], src[3]]) as usize];
            let b = lut[u16::from_le_bytes([src[4], src[5]]) as usize];
            dst.copy_from_slice(&[b, g, r, 255]);
        });
    output
}

static RGBA16F_TO_SRGB: OnceLock<Box<[u8; 65_536]>> = OnceLock::new();

fn rgba16f_to_srgb_lut() -> &'static [u8; 65_536] {
    RGBA16F_TO_SRGB.get_or_init(|| {
        Box::new(std::array::from_fn(|bits| {
            linear_to_srgb(half_to_f32(bits as u16))
        }))
    })
}

#[inline]
fn half_to_f32(bits: u16) -> f32 {
    let sign = ((bits & 0x8000) as u32) << 16;
    let exponent = (bits >> 10) & 0x1f;
    let fraction = (bits & 0x03ff) as u32;
    let value = match exponent {
        0 if fraction == 0 => sign,
        0 => {
            // Preserve half-float subnormals instead of turning dark HDR
            // pixels into arbitrary channel values.
            let mut mantissa = fraction;
            let mut exp = -14i32;
            while mantissa & 0x400 == 0 {
                mantissa <<= 1;
                exp -= 1;
            }
            let mantissa = mantissa & 0x3ff;
            sign | (((exp + 127) as u32) << 23) | (mantissa << 13)
        }
        0x1f => sign | 0x7f80_0000 | (fraction << 13),
        _ => sign | (((exponent as u32 + 112) << 23) | (fraction << 13)),
    };
    f32::from_bits(value)
}

#[inline]
fn linear_to_srgb(value: f32) -> u8 {
    let value = if value.is_finite() {
        value.clamp(0.0, 1.0)
    } else {
        0.0
    };
    let encoded = if value <= 0.0031308 {
        value * 12.92
    } else {
        1.055 * value.powf(1.0 / 2.4) - 0.055
    };
    (encoded * 255.0 + 0.5).clamp(0.0, 255.0) as u8
}

pub(crate) struct ResizePlan {
    src_w: usize,
    src_h: usize,
    out_w: usize,
    out_h: usize,
    src_x_offsets: Vec<usize>,
    src_y_offsets: Vec<usize>,
}

impl ResizePlan {
    pub(crate) fn new(src_w: usize, src_h: usize, out_w: usize, out_h: usize) -> Self {
        let src_x_offsets = (0..out_w).map(|x| (x * src_w / out_w.max(1)) * 4).collect();
        let src_y_offsets = (0..out_h)
            .map(|y| (y * src_h / out_h.max(1)) * src_w * 4)
            .collect();
        Self {
            src_w,
            src_h,
            out_w,
            out_h,
            src_x_offsets,
            src_y_offsets,
        }
    }

    pub(crate) fn matches(&self, src_w: usize, src_h: usize, out_w: usize, out_h: usize) -> bool {
        self.src_w == src_w && self.src_h == src_h && self.out_w == out_w && self.out_h == out_h
    }

    fn resize(&self, source: &[u8]) -> Vec<u8> {
        let mut output = Vec::with_capacity(self.out_w * self.out_h * 4);
        self.resize_into(source, &mut output);
        output
    }

    pub(crate) fn resize_into(&self, source: &[u8], output: &mut Vec<u8>) {
        output.resize(self.out_w * self.out_h * 4, 0);
        if source.len() < self.src_w.saturating_mul(self.src_h).saturating_mul(4) {
            return;
        }
        output
            .par_chunks_mut(self.out_w * 4)
            .enumerate()
            .for_each(|(y, out_row)| {
                let src_row =
                    &source[self.src_y_offsets[y]..self.src_y_offsets[y] + self.src_w * 4];
                for (x, out_pixel) in out_row.chunks_exact_mut(4).enumerate() {
                    let src_index = self.src_x_offsets[x];
                    out_pixel.copy_from_slice(&src_row[src_index..src_index + 4]);
                }
            });
    }
}

pub fn cursor_position(bounds: MonitorBounds) -> CursorPosition {
    let mut point = POINT { x: 0, y: 0 };
    if unsafe { GetCursorPos(&mut point) } == 0 {
        return CursorPosition {
            visible: false,
            x: 0.0,
            y: 0.0,
        };
    }
    let right = bounds
        .x
        .saturating_add(bounds.width.min(i32::MAX as usize) as i32);
    let bottom = bounds
        .y
        .saturating_add(bounds.height.min(i32::MAX as usize) as i32);
    let visible = point.x >= bounds.x && point.y >= bounds.y && point.x < right && point.y < bottom;
    let max_x = bounds.width.saturating_sub(1).max(1) as f64;
    let max_y = bounds.height.saturating_sub(1).max(1) as f64;
    CursorPosition {
        visible,
        x: ((point.x.saturating_sub(bounds.x)) as f64 / max_x).clamp(0.0, 1.0),
        y: ((point.y.saturating_sub(bounds.y)) as f64 / max_y).clamp(0.0, 1.0),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        MonitorSelection, ResizePlan, half_to_f32, output_size, rgba16f_to_bgra8,
        wait_for_active_monitor,
    };

    #[test]
    fn presets_cap_vertical_resolution_without_distorting_aspect_ratio() {
        assert_eq!(output_size(2880, 1920, "720p"), (1080, 720));
        assert_eq!(output_size(2880, 1920, "1080p"), (1620, 1080));
        assert_eq!(output_size(2880, 1920, "1440p"), (2160, 1440));
        assert_eq!(output_size(2880, 1920, "native"), (2880, 1920));
    }

    #[test]
    fn resize_plan_uses_nearest_source_pixels() {
        let source = (0..(4 * 4 * 4))
            .map(|value| value as u8)
            .collect::<Vec<_>>();
        let actual = ResizePlan::new(4, 4, 2, 2).resize(&source);
        assert_eq!(actual.len(), 2 * 2 * 4);
        assert_eq!(&actual[0..4], &source[0..4]);
        assert_eq!(&actual[4..8], &source[8..12]);
    }

    #[test]
    fn rgba16f_is_converted_to_display_bgra8() {
        let half = |bits: u16| bits.to_le_bytes();
        let mut source = Vec::new();
        source.extend_from_slice(&half(0x3c00)); // R = 1.0
        source.extend_from_slice(&half(0x3800)); // G = 0.5
        source.extend_from_slice(&half(0x3400)); // B = 0.25
        source.extend_from_slice(&half(0x3c00)); // A = 1.0
        let mut output = Vec::new();
        assert_eq!(
            rgba16f_to_bgra8(&source, &mut output, 1, 1),
            &[137, 188, 255, 255]
        );
        assert_eq!(half_to_f32(0x3c00), 1.0);
        assert_eq!(half_to_f32(0x3800), 0.5);
    }

    #[tokio::test]
    async fn monitor_switch_waits_for_the_requested_capture_source() {
        let first = MonitorSelection {
            index: 1,
            device_name: r"\\.\DISPLAY1".to_owned(),
        };
        let second = MonitorSelection {
            index: 2,
            device_name: r"\\.\DISPLAY2".to_owned(),
        };
        let (tx, rx) = tokio::sync::watch::channel(first);
        let waiter = tokio::spawn({
            let expected = second.clone();
            async move { wait_for_active_monitor(rx, &expected).await }
        });
        tokio::task::yield_now().await;
        assert!(!waiter.is_finished());
        tx.send(second).expect("monitor waiter remains alive");
        waiter.await.expect("monitor waiter task").unwrap();
    }
}
