use anyhow::{Result, anyhow};
use log::{info, warn};
use rayon::prelude::*;
use serde::Serialize;
use std::sync::{Arc, Mutex};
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
    // Optional GPU source texture. This is populated only when
    // LANFLOW_GPU_CAPTURE=1; the normal browser-compatible path keeps the
    // CPU pixels. Cursor telemetry is sent independently by the peer pump.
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
        let state = CaptureState {
            selection: initial_selection.clone(),
            info: initial_info.clone(),
            preset: preset.to_owned(),
        };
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
            state: Mutex::new(state),
        })
    }

    pub fn subscribe(&self) -> watch::Receiver<Arc<RawFrame>> {
        self.frames.clone()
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

    pub fn select_monitor(&self, id: &str) -> Result<MonitorInfo> {
        let monitors = enumerate_monitors()?;
        let selected = monitors
            .into_iter()
            .find(|monitor| {
                monitor.id == id || monitor.device_name == id || monitor.index.to_string() == id
            })
            .ok_or_else(|| anyhow!("display monitor not found: {id}"))?;
        let selection = MonitorSelection {
            index: selected.index,
            device_name: selected.device_name.clone(),
        };
        let requested_output = self
            .state
            .lock()
            .map(|mut state| {
                state.selection = selection.clone();
                state.info = selected.clone();
                output_size(selected.width, selected.height, &state.preset)
            })
            .map_err(|_| anyhow!("capture state is unavailable"))?;
        let _ = self.output_config.send(requested_output);
        self.monitor_config
            .send(selection)
            .map_err(|_| anyhow!("capture monitor worker has stopped"))?;
        info!(
            "DXGI monitor switch requested: {} ({}x{} @ {}Hz)",
            selected.device_name, selected.width, selected.height, selected.refresh_rate
        );
        Ok(selected)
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
    metrics: Arc<Metrics>,
) {
    let use_gpu_capture = std::env::var("LANFLOW_GPU_CAPTURE").ok().as_deref() == Some("1");
    let mut active_selection = initial_selection.clone();
    let mut pending_selection = initial_selection;
    let mut duplication = None;
    let mut staging = None;
    let mut shared_context = None;
    if use_gpu_capture {
        info!(
            "DXGI GPU texture capture enabled; cursor is kept out of the video surface for the GPU path"
        );
    }
    let mut packed = Vec::new();
    let mut resize_plan = None;
    let mut last_log = std::time::Instant::now();
    let mut sequence = 0u64;

    loop {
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
            match open_capture_session(&pending_selection, use_gpu_capture) {
                Ok((new_duplication, new_staging, new_context)) => {
                    active_selection = pending_selection.clone();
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
            .acquire_next_frame(16);
        let mut frame = match result {
            Ok(frame) => frame,
            Err(DxgiError::Timeout) => {
                thread::sleep(Duration::from_millis(2));
                continue;
            }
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
        if use_gpu_capture {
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
            metrics.record_capture(capture_started.elapsed());
            continue;
        }
        let Some(staging_texture) = staging.as_mut() else {
            continue;
        };
        let Ok(buffer) = frame.buffer_with(staging_texture) else {
            continue;
        };
        let source = buffer.as_nopadding_buffer(&mut packed);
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
        metrics.record_capture(capture_started.elapsed());
        if last_log.elapsed() > Duration::from_secs(10) {
            info!("DXGI capture is active at {}x{}", out_w, out_h);
            last_log = std::time::Instant::now();
        }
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
    let staging = if use_gpu_capture {
        None
    } else {
        Some(
            create_staging(&duplication)
                .map_err(|error| anyhow!("create DXGI staging texture: {error}"))?,
        )
    };
    let shared_context = gpu_context(Some(&duplication), use_gpu_capture);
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
    let format = match duplication.format() {
        DxgiDuplicationFormat::Bgra8 => DXGI_FORMAT_B8G8R8A8_UNORM,
        DxgiDuplicationFormat::Rgba8 => DXGI_FORMAT_R8G8B8A8_UNORM,
        DxgiDuplicationFormat::Rgba16F => DXGI_FORMAT_R16G16B16A16_FLOAT,
    };
    StagingTexture::new(
        duplication.device(),
        duplication.width(),
        duplication.height(),
        format,
    )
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
    use super::{ResizePlan, output_size};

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
}
