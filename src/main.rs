mod audio;
mod capture;
mod discovery;
mod gpu;
mod input;
mod media;
mod metrics;
mod mf;
mod mf_encoder;
mod virtual_display;

use anyhow::{Context, Result, anyhow};
use axum::extract::{ConnectInfo, State};
use axum::http::StatusCode;
use axum::response::{Html, IntoResponse};
use axum::routing::{get, post};
use axum::{Json, Router};
use log::{error, info};
use rtc::interceptor::Registry;
use rtc::peer_connection::configuration::interceptor_registry::register_default_interceptors;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::io;
use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::os::windows::io::AsRawSocket;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::net::TcpListener;
use tower_http::cors::CorsLayer;
use tower_http::services::ServeDir;
use webrtc::data_channel::{DataChannel, DataChannelEvent};
use webrtc::peer_connection::{
    MediaEngine, PeerConnection, PeerConnectionBuilder, PeerConnectionEventHandler,
    RTCConfigurationBuilder, RTCIceGatheringState, RTCPeerConnectionState, RTCSessionDescription,
};
use webrtc::runtime::{
    AsyncInterval, AsyncTcpListener, AsyncTcpStream, AsyncUdpSocket, JoinHandle, Runtime, Sender,
    channel, default_runtime,
};
use windows_sys::Win32::Networking::WinSock::{
    IP_DONTFRAGMENT, IPPROTO_IP, SOCKET_ERROR, setsockopt,
};
use windows_sys::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};

const DEFAULT_HTTP_PORT: u16 = 8888;
const DEFAULT_BITRATE: u32 = 20_000_000;
const MIN_BITRATE: u32 = 2_000_000;
const MAX_BITRATE: u32 = 100_000_000;
const TAILSCALE_MAX_BITRATE: u32 = 20_000_000;
const MAX_SESSION_ID_LEN: usize = 128;

fn route_local_ip(peer_ip: IpAddr) -> Option<IpAddr> {
    let bind_addr = if peer_ip.is_ipv4() {
        "0.0.0.0:0"
    } else {
        "[::]:0"
    };
    let socket = UdpSocket::bind(bind_addr).ok()?;
    socket.connect(SocketAddr::new(peer_ip, 1)).ok()?;
    let local_ip = socket.local_addr().ok()?.ip();
    (!local_ip.is_unspecified() && !local_ip.is_loopback()).then_some(local_ip)
}

fn is_tailscale_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => {
            let octets = ip.octets();
            octets[0] == 100 && (octets[1] & 0xc0) == 0x40
        }
        IpAddr::V6(_) => false,
    }
}

fn allow_tailscale_fragmentation(socket: &UdpSocket) {
    let Ok(local_addr) = socket.local_addr() else {
        return;
    };
    if !is_tailscale_ip(local_addr.ip()) {
        return;
    }

    // Tailscale commonly exposes an MTU of 1280. Quinn enables IP_DONTFRAGMENT
    // on every Windows UDP socket, which turns an oversized DTLS/RTP datagram
    // into WSAEMSGSIZE (10040) instead of allowing the path to fragment it.
    let value: u32 = 0;
    let result = unsafe {
        setsockopt(
            socket.as_raw_socket() as usize,
            IPPROTO_IP,
            IP_DONTFRAGMENT,
            &value as *const _ as _,
            std::mem::size_of_val(&value) as _,
        )
    };
    if result == SOCKET_ERROR {
        return;
    }
}

#[derive(Debug)]
struct LanflowRuntime {
    inner: Arc<dyn Runtime>,
}

impl Runtime for LanflowRuntime {
    fn spawn(&self, future: Pin<Box<dyn Future<Output = ()> + Send>>) -> Box<dyn JoinHandle> {
        self.inner.spawn(future)
    }

    fn spawn_reactor(
        &self,
        reactor_pool_size: usize,
        future: Pin<Box<dyn Future<Output = ()> + Send>>,
    ) -> Box<dyn JoinHandle> {
        self.inner.spawn_reactor(reactor_pool_size, future)
    }

    fn wrap_udp_socket(&self, socket: UdpSocket) -> io::Result<Arc<dyn AsyncUdpSocket>> {
        let tailscale_socket = socket
            .local_addr()
            .ok()
            .filter(|addr| is_tailscale_ip(addr.ip()))
            .and_then(|_| socket.try_clone().ok());
        let wrapped = self.inner.wrap_udp_socket(socket)?;
        if let Some(tailscale_socket) = tailscale_socket {
            allow_tailscale_fragmentation(&tailscale_socket);
        }
        Ok(wrapped)
    }

    fn wrap_tcp_listener(
        &self,
        listener: std::net::TcpListener,
    ) -> io::Result<Arc<dyn AsyncTcpListener>> {
        self.inner.wrap_tcp_listener(listener)
    }

    fn connect_tcp<'a>(
        &'a self,
        remote_addr: SocketAddr,
    ) -> Pin<Box<dyn Future<Output = io::Result<Arc<dyn AsyncTcpStream>>> + Send + 'a>> {
        self.inner.connect_tcp(remote_addr)
    }

    fn resolve_host<'a>(
        &'a self,
        host: &'a str,
    ) -> Pin<Box<dyn Future<Output = io::Result<Vec<SocketAddr>>> + Send + 'a>> {
        self.inner.resolve_host(host)
    }

    fn sleep(&self, duration: Duration) -> Pin<Box<dyn Future<Output = ()> + Send + 'static>> {
        self.inner.sleep(duration)
    }

    fn interval(&self, period: Duration) -> Box<dyn AsyncInterval> {
        self.inner.interval(period)
    }

    fn block_on(&self, future: Pin<Box<dyn Future<Output = ()> + '_>>) {
        self.inner.block_on(future)
    }

    fn yield_now(&self) -> Pin<Box<dyn Future<Output = ()> + Send + 'static>> {
        self.inner.yield_now()
    }

    fn name(&self) -> &'static str {
        self.inner.name()
    }
}

struct ConnectionEntry {
    peer: Arc<dyn PeerConnection>,
    peer_ip: IpAddr,
    session_id: String,
    stop: Arc<std::sync::atomic::AtomicBool>,
    video_lifecycle: Arc<media::VideoPumpLifecycle>,
}

#[derive(Clone)]
struct AppState {
    static_dir: PathBuf,
    discovery: Arc<discovery::NetworkDiscovery>,
    input: Arc<input::InputController>,
    capture: Arc<capture::ScreenCapture>,
    audio: Arc<audio::AudioHub>,
    metrics: Arc<metrics::Metrics>,
    runtime: Arc<dyn Runtime>,
    // Kept in AppState so the software-device handle lives exactly as long
    // as the HTTP/WebRTC host and is closed when the server shuts down.
    _virtual_display: Arc<virtual_display::VirtualDisplayManager>,
    connections: Arc<Mutex<HashMap<usize, ConnectionEntry>>>,
    next_connection_id: Arc<AtomicUsize>,
    // WebRTC offer handling creates the encoder, capture pump and ICE agent.
    // Serialize that lifecycle so overlapping browser reconnects cannot leave
    // two replacement sessions alive at the same time.
    offer_gate: Arc<tokio::sync::Mutex<()>>,
}

#[derive(Debug, Deserialize)]
struct OfferRequest {
    sdp: String,
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    session_id: Option<String>,
    fps: Option<u32>,
    preset: Option<String>,
    bitrate: Option<u32>,
    audio: Option<bool>,
    #[serde(default)]
    read_only: bool,
}

#[derive(Debug, Deserialize)]
struct SessionCloseRequest {
    session_id: String,
}

#[derive(Debug, Serialize)]
struct OfferResponse {
    sdp: String,
    #[serde(rename = "type")]
    kind: &'static str,
    effective_fps: u32,
    width: usize,
    height: usize,
    bitrate: u32,
}

#[derive(Debug, Serialize)]
struct PeerResponse {
    peers: Vec<AvailablePeer>,
    count: usize,
}

#[derive(Debug, Deserialize)]
struct MonitorRequest {
    id: String,
}

#[derive(Debug, Serialize)]
struct MonitorResponse {
    monitors: Vec<capture::MonitorInfo>,
    selected: capture::MonitorInfo,
}

#[derive(Debug, Serialize)]
struct AvailablePeer {
    #[serde(flatten)]
    info: discovery::DeviceInfo,
    is_self: bool,
}

#[derive(Clone)]
struct PeerHandler {
    gather_complete_tx: Sender<()>,
    input: Arc<input::InputController>,
    read_only: bool,
    runtime: Arc<dyn Runtime>,
    connection_id: usize,
    connections: Arc<Mutex<HashMap<usize, ConnectionEntry>>>,
    connection_ready: Arc<std::sync::atomic::AtomicBool>,
    connection_stop: Arc<std::sync::atomic::AtomicBool>,
    cursor_channel: Arc<Mutex<Option<Arc<dyn DataChannel>>>>,
}

#[async_trait::async_trait]
impl PeerConnectionEventHandler for PeerHandler {
    async fn on_ice_gathering_state_change(&self, state: RTCIceGatheringState) {
        if state == RTCIceGatheringState::Complete {
            let _ = self.gather_complete_tx.try_send(());
        }
    }

    async fn on_connection_state_change(&self, state: RTCPeerConnectionState) {
        info!("WebRTC peer {} state: {state}", self.connection_id);
        self.connection_ready.store(
            state == RTCPeerConnectionState::Connected,
            Ordering::Release,
        );
        if matches!(
            state,
            RTCPeerConnectionState::Failed | RTCPeerConnectionState::Closed
        ) {
            // Keep the entry until the detached video task has exited. The
            // task owns the encoder, so removing only the PeerConnection is
            // not enough to prevent the next reconnect from overlapping an
            // old Media Foundation encoder.
            if !self.connection_stop.swap(true, Ordering::AcqRel) {
                let peer_and_lifecycle = self.connections.lock().ok().and_then(|connections| {
                    connections
                        .get(&self.connection_id)
                        .map(|entry| (Arc::clone(&entry.peer), Arc::clone(&entry.video_lifecycle)))
                });
                if let Some((peer, lifecycle)) = peer_and_lifecycle {
                    let connections = Arc::clone(&self.connections);
                    let connection_id = self.connection_id;
                    let close_peer = state == RTCPeerConnectionState::Failed;
                    self.runtime.spawn(Box::pin(async move {
                        // A media pump can be waiting on the driver's bounded
                        // RTP queue. Close the failed peer first so that wait
                        // is released instead of leaking into the next offer.
                        if close_peer {
                            let _ = peer.close().await;
                        }
                        let _ =
                            tokio::time::timeout(Duration::from_secs(2), lifecycle.wait_stopped())
                                .await;
                        if let Ok(mut connections) = connections.lock() {
                            if connections
                                .get(&connection_id)
                                .is_some_and(|entry| entry.stop.load(Ordering::Acquire))
                            {
                                connections.remove(&connection_id);
                            }
                        }
                    }));
                }
            }
        }
    }

    async fn on_data_channel(&self, data_channel: Arc<dyn DataChannel>) {
        let label = data_channel
            .label()
            .await
            .unwrap_or_else(|_| "unknown".to_owned());
        // A read-only viewer may receive the host cursor as view-only
        // telemetry, but it must never be able to open an input channel. Close
        // control/pointer channels from older cached clients instead of merely
        // dropping messages and leaving SCTP buffers open.
        if self.read_only && label != "cursor" {
            info!(
                "Closing {label} data channel from read-only peer {}",
                self.connection_id
            );
            let runtime = Arc::clone(&self.runtime);
            runtime.spawn(Box::pin(async move {
                let _ = data_channel.close().await;
                while data_channel.poll().await.is_some() {}
            }));
            return;
        }
        if label == "cursor" {
            let cursor_channel = Arc::clone(&self.cursor_channel);
            self.runtime.spawn(Box::pin(async move {
                while let Some(event) = data_channel.poll().await {
                    match event {
                        DataChannelEvent::OnOpen => {
                            if let Ok(mut channel) = cursor_channel.lock() {
                                *channel = Some(Arc::clone(&data_channel));
                            }
                            info!("Cursor data channel opened");
                        }
                        DataChannelEvent::OnClose | DataChannelEvent::OnError => {
                            if let Ok(mut channel) = cursor_channel.lock() {
                                *channel = None;
                            }
                            break;
                        }
                        _ => {}
                    }
                }
            }));
            return;
        }
        let input = Arc::clone(&self.input);
        self.runtime.spawn(Box::pin(async move {
            let mut last_pointer_sequence: i64 = -1;
            let mut pressed_keys = HashMap::<String, String>::new();
            let mut pressed_buttons = HashSet::<String>::new();
            while let Some(event) = data_channel.poll().await {
                match event {
                    DataChannelEvent::OnMessage(message) => {
                        let Ok(value) = serde_json::from_slice::<serde_json::Value>(&message.data)
                        else {
                            continue;
                        };
                        if label == "pointer" {
                            if let Some(sequence) =
                                value.get("seq").and_then(serde_json::Value::as_i64)
                            {
                                if sequence <= last_pointer_sequence {
                                    continue;
                                }
                                last_pointer_sequence = sequence;
                            }
                        }
                        if label == "control" {
                            let event_type = value
                                .get("type")
                                .and_then(serde_json::Value::as_str)
                                .unwrap_or_default();
                            match event_type {
                                "key_down" => {
                                    if let Some(code) = value
                                        .get("code")
                                        .and_then(serde_json::Value::as_str)
                                    {
                                        let key = value
                                            .get("key")
                                            .and_then(serde_json::Value::as_str)
                                            .unwrap_or_default();
                                        pressed_keys.insert(code.to_owned(), key.to_owned());
                                    }
                                }
                                "key_up" => {
                                    if let Some(code) = value
                                        .get("code")
                                        .and_then(serde_json::Value::as_str)
                                    {
                                        pressed_keys.remove(code);
                                    }
                                }
                                "mouse_down" => {
                                    if let Some(button) = value
                                        .get("button")
                                        .and_then(serde_json::Value::as_str)
                                    {
                                        pressed_buttons.insert(button.to_owned());
                                    }
                                }
                                "mouse_up" => {
                                    if let Some(button) = value
                                        .get("button")
                                        .and_then(serde_json::Value::as_str)
                                    {
                                        pressed_buttons.remove(button);
                                    }
                                }
                                _ => {}
                            }
                        }
                        input.handle_event(&value);
                    }
                    DataChannelEvent::OnClose | DataChannelEvent::OnError => break,
                    _ => {}
                }
            }
            // A browser can disappear before its keyup/pointerup packet is
            // delivered. Release anything observed on this channel so a lost
            // tab cannot leave Alt/Ctrl or a drag button stuck on the host.
            for (code, key) in pressed_keys {
                input.handle_event(&serde_json::json!({
                    "type": "key_up",
                    "code": code,
                    "key": key,
                }));
            }
            for button in pressed_buttons {
                input.handle_event(&serde_json::json!({
                    "type": "mouse_up",
                    "button": button,
                }));
            }
        }));
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    // Keep DXGI capture dimensions, browser CSS coordinates and SendInput's
    // absolute coordinates in the same physical-pixel coordinate space on
    // scaled displays (especially important for tablets/high-DPI laptops).
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
    mf::probe_hardware_h264();
    let http_port = std::env::var("LANFLOW_PORT")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(DEFAULT_HTTP_PORT);
    let static_dir = resolve_static_dir()?;

    let runtime = Arc::new(LanflowRuntime {
        inner: default_runtime().context("WebRTC Tokio runtime is unavailable")?,
    }) as Arc<dyn Runtime>;
    let discovery = discovery::NetworkDiscovery::start(http_port)?;
    let metrics = Arc::new(metrics::Metrics::new());
    let virtual_display = virtual_display::VirtualDisplayManager::start();
    let capture = capture::ScreenCapture::start("native", Arc::clone(&metrics));
    let input = input::InputController::new();
    let bounds = capture.monitor_bounds();
    input.set_monitor(bounds.x, bounds.y, bounds.width, bounds.height);
    let audio = audio::AudioHub::start(Arc::clone(&metrics));
    let state = Arc::new(AppState {
        static_dir: static_dir.clone(),
        discovery,
        input,
        capture,
        audio,
        metrics,
        runtime,
        _virtual_display: Arc::clone(&virtual_display),
        connections: Arc::new(Mutex::new(HashMap::new())),
        next_connection_id: Arc::new(AtomicUsize::new(1)),
        offer_gate: Arc::new(tokio::sync::Mutex::new(())),
    });

    let app = Router::new()
        .route("/", get(index_page))
        .route("/viewer", get(viewer_page))
        .route("/api/info", get(api_info))
        .route("/api/metrics", get(api_metrics))
        .route("/api/peers", get(api_peers))
        .route("/api/monitors", get(api_monitors))
        .route("/api/monitor", post(api_select_monitor))
        .route("/api/session/close", post(api_close_session))
        .route("/offer", post(api_offer))
        .nest_service("/static", ServeDir::new(static_dir))
        // The dashboard may be opened from another LanFlow host. This is a
        // LAN-only application without authentication, so allow the browser
        // to call the target host's API and signaling endpoint directly.
        .layer(CorsLayer::permissive())
        .with_state(state);
    let listener = TcpListener::bind(("0.0.0.0", http_port)).await?;
    info!("LanFlow Rust server listening on http://0.0.0.0:{http_port}");
    let _ = webbrowser::open(&format!("http://localhost:{http_port}/"));
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown_signal())
    .await
    .context("HTTP server stopped")?;
    // Explicitly remove the software device before returning even if another
    // task still temporarily holds an AppState reference.
    virtual_display.close();
    Ok(())
}

async fn shutdown_signal() {
    if tokio::signal::ctrl_c().await.is_ok() {
        info!("Shutdown requested; virtual display will be removed");
    }
}

fn resolve_static_dir() -> Result<PathBuf> {
    let mut candidates = Vec::new();

    if let Ok(path) = std::env::var("LANFLOW_STATIC_DIR") {
        candidates.push(PathBuf::from(path));
    }

    // Prefer a directory shipped next to the executable so a release build can
    // be copied as a self-contained folder. During `cargo run`, the manifest
    // directory fallback below points at the workspace's static directory.
    if let Ok(executable) = std::env::current_exe() {
        if let Some(parent) = executable.parent() {
            candidates.push(parent.join("static"));
        }
    }

    candidates.push(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("static"));
    // Keep compatibility with the former rust_core/ layout while old bundles
    // are still being migrated.
    candidates.push(
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("static"),
    );

    candidates.dedup();
    candidates
        .into_iter()
        .find(|path| path.is_dir())
        .ok_or_else(|| anyhow!("static directory not found; checked LANFLOW_STATIC_DIR, executable directory, and Cargo manifest directory"))
}

async fn read_page(state: &AppState, file: &str) -> Result<Html<String>, StatusCode> {
    tokio::fs::read_to_string(state.static_dir.join(file))
        .await
        .map(Html)
        .map_err(|_| StatusCode::NOT_FOUND)
}

async fn index_page(State(state): State<Arc<AppState>>) -> Result<Html<String>, StatusCode> {
    read_page(&state, "index.html").await
}

async fn viewer_page(State(state): State<Arc<AppState>>) -> Result<Html<String>, StatusCode> {
    read_page(&state, "viewer.html").await
}

async fn api_info(State(state): State<Arc<AppState>>) -> Json<discovery::DeviceInfo> {
    Json(state.discovery.self_info())
}

async fn api_metrics(State(state): State<Arc<AppState>>) -> Json<metrics::MetricsSnapshot> {
    Json(state.metrics.snapshot())
}

async fn api_peers(State(state): State<Arc<AppState>>) -> Json<PeerResponse> {
    let self_info = state.discovery.self_info();
    let remote_peers = state.discovery.peers();
    let mut peers = Vec::with_capacity(remote_peers.len() + 1);
    peers.push(AvailablePeer {
        info: self_info,
        is_self: true,
    });
    peers.extend(remote_peers.into_iter().map(|info| AvailablePeer {
        info,
        is_self: false,
    }));
    let count = peers.len();
    Json(PeerResponse { peers, count })
}

async fn api_monitors(State(state): State<Arc<AppState>>) -> Json<MonitorResponse> {
    let selected = state.capture.selected_monitor();
    let mut monitors = capture::enumerate_monitors().unwrap_or_default();
    if monitors.is_empty() {
        monitors.push(selected.clone());
    }
    Json(MonitorResponse { monitors, selected })
}

async fn api_select_monitor(
    State(state): State<Arc<AppState>>,
    Json(request): Json<MonitorRequest>,
) -> Result<Json<MonitorResponse>, (StatusCode, String)> {
    let _offer_guard = state.offer_gate.lock().await;
    let monitor_id = request.id.trim();
    state
        .capture
        .validate_monitor(monitor_id)
        .map_err(|error| (StatusCode::BAD_REQUEST, error.to_string()))?;

    // A monitor switch changes the encoded frame dimensions and the DXGI
    // source. Stop every old encoder before requesting the new source. This
    // prevents an optimized capture path from feeding a new monitor texture
    // into an encoder that was configured with the old monitor dimensions.
    let peers = {
        let mut connections = state.connections.lock().expect("connection list poisoned");
        connections
            .drain()
            .map(|(_, entry)| {
                entry.stop.store(true, Ordering::Release);
                (entry.peer, entry.video_lifecycle)
            })
            .collect::<Vec<_>>()
    };
    for (peer, _) in &peers {
        let _ = peer.close().await;
    }
    for (_, lifecycle) in peers {
        let _ = tokio::time::timeout(Duration::from_secs(2), lifecycle.wait_stopped()).await;
    }

    // Do not acknowledge the HTTP request until the capture worker has opened
    // the target output and published its first frame. The browser can then
    // create the replacement encoder against one confirmed set of dimensions.
    let selected = state
        .capture
        .select_monitor(monitor_id)
        .await
        .map_err(|error| (StatusCode::BAD_REQUEST, error.to_string()))?;
    state
        .input
        .set_monitor(selected.x, selected.y, selected.width, selected.height);

    let mut monitors = capture::enumerate_monitors().unwrap_or_default();
    if monitors.is_empty() {
        monitors.push(selected.clone());
    }
    Ok(Json(MonitorResponse { monitors, selected }))
}

fn normalize_session_id(raw: Option<&str>, peer_ip: IpAddr) -> String {
    let Some(value) = raw.map(str::trim) else {
        return format!("legacy-{peer_ip}");
    };
    let valid = !value.is_empty()
        && value.len() <= MAX_SESSION_ID_LEN
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b':'));
    if valid {
        value.to_owned()
    } else {
        format!("legacy-{peer_ip}")
    }
}

async fn api_close_session(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer_addr): ConnectInfo<SocketAddr>,
    body: axum::body::Bytes,
) -> StatusCode {
    let Ok(request) = serde_json::from_slice::<SessionCloseRequest>(&body) else {
        return StatusCode::BAD_REQUEST;
    };
    let session_id = normalize_session_id(Some(&request.session_id), peer_addr.ip());
    let peers = {
        let mut connections = state.connections.lock().expect("connection list poisoned");
        let ids: Vec<usize> = connections
            .iter()
            .filter(|(_, entry)| entry.peer_ip == peer_addr.ip() && entry.session_id == session_id)
            .map(|(id, _)| *id)
            .collect();
        ids.into_iter()
            .filter_map(|id| {
                connections.remove(&id).map(|entry| {
                    entry.stop.store(true, Ordering::Release);
                    (entry.peer, entry.video_lifecycle)
                })
            })
            .collect::<Vec<_>>()
    };
    info!(
        "Closing session {session_id} from {} ({} peer(s))",
        peer_addr.ip(),
        peers.len()
    );
    for (peer, _) in &peers {
        let _ = peer.close().await;
    }
    for (_, lifecycle) in peers {
        let _ = tokio::time::timeout(Duration::from_secs(2), lifecycle.wait_stopped()).await;
    }
    StatusCode::NO_CONTENT
}

async fn api_offer(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer_addr): ConnectInfo<SocketAddr>,
    Json(request): Json<OfferRequest>,
) -> Result<Json<OfferResponse>, (StatusCode, String)> {
    if request.kind != "offer" {
        return Err((
            StatusCode::BAD_REQUEST,
            "only SDP offers are accepted".to_owned(),
        ));
    }
    // A reload can submit a new offer before the previous request has finished
    // closing its peer. Keep the complete replacement lifecycle serialized so
    // encoder threads and RTP pumps cannot accumulate during reconnect storms.
    let _offer_guard = state.offer_gate.lock().await;
    let session_id = normalize_session_id(request.session_id.as_deref(), peer_addr.ip());
    let requested_fps = match request.fps.unwrap_or(60) {
        30 | 45..=240 => request.fps.unwrap_or(60),
        _ => 60,
    };
    let preset = match request.preset.as_deref() {
        Some("720p") => "720p",
        Some("1440p") => "1440p",
        Some("native") => "native",
        _ => "1080p",
    };
    // Native mode follows the source display refresh rate. Lower-resolution
    // streams may use a higher output cadence by reusing the latest captured
    // frame when the source display itself is 60 Hz.
    let fps = if preset == "native" {
        requested_fps.min(state.capture.refresh_rate())
    } else {
        requested_fps
    };
    let requested_bitrate = request
        .bitrate
        .unwrap_or(DEFAULT_BITRATE)
        .clamp(MIN_BITRATE, MAX_BITRATE);
    // A Tailscale path may be direct, but its effective MTU and available
    // bandwidth are still often lower than a wired LAN. Keep the default
    // interactive stream below the point where one repaint can starve ICE and
    // cursor traffic; the response reports the effective value to the viewer.
    let bitrate = if is_tailscale_ip(peer_addr.ip()) {
        requested_bitrate.min(TAILSCALE_MAX_BITRATE)
    } else {
        requested_bitrate
    };
    let enable_audio = request.audio.unwrap_or(true);
    let read_only = request.read_only;
    info!(
        "Offer: session={session_id}, {preset} @ {requested_fps} FPS requested, {fps} FPS effective, {} Mbps (requested {} Mbps), audio={enable_audio}, read_only={read_only}",
        bitrate / 1_000_000,
        requested_bitrate / 1_000_000,
    );
    // The capture worker is shared, but normally one active controller owns
    // the session. Match its output to the negotiated preset before the next
    // DXGI frame so the video pump does not perform a second full-frame resize.
    state.capture.request_output(preset);

    // A browser reconnect can leave the old ICE/DTLS session alive for a short
    // time. Remove only the same page session before creating the replacement;
    // other viewers, including other tabs from the same IP, stay connected.
    let session_id_for_match = session_id.clone();
    let old_peers = {
        let mut connections = state.connections.lock().expect("connection list poisoned");
        let old_ids: Vec<usize> = connections
            .iter()
            .filter(|(_, entry)| {
                entry.peer_ip == peer_addr.ip() && entry.session_id == session_id_for_match
            })
            .map(|(id, _)| *id)
            .collect();
        old_ids
            .into_iter()
            .filter_map(|id| {
                connections.remove(&id).map(|entry| {
                    entry.stop.store(true, Ordering::Release);
                    (entry.peer, entry.video_lifecycle)
                })
            })
            .collect::<Vec<_>>()
    };
    for (peer, _) in &old_peers {
        let _ = peer.close().await;
    }
    for (_, lifecycle) in old_peers {
        // Closing a PeerConnection does not synchronously join the detached
        // blocking video task. Wait for the encoder to be dropped before the
        // replacement offer is allowed to create another one.
        let _ = tokio::time::timeout(Duration::from_secs(2), lifecycle.wait_stopped()).await;
    }

    let sdp = normalize_offer_sdp(request.sdp, peer_addr.ip());
    let result = create_peer(
        &state,
        sdp,
        peer_addr.ip(),
        session_id,
        fps,
        preset,
        bitrate,
        enable_audio,
        read_only,
    )
    .await;
    match result {
        Ok(sdp) => {
            let (width, height) = state.capture.output_size(preset);
            Ok(Json(OfferResponse {
                sdp,
                kind: "answer",
                effective_fps: fps,
                width,
                height,
                bitrate,
            }))
        }
        Err(error) => {
            error!("SDP negotiation failed: {error:#}");
            Err((StatusCode::BAD_GATEWAY, error.to_string()))
        }
    }
}

async fn create_peer(
    state: &AppState,
    sdp: String,
    peer_ip: IpAddr,
    session_id: String,
    fps: u32,
    preset: &str,
    bitrate: u32,
    enable_audio: bool,
    read_only: bool,
) -> Result<String> {
    let offer = RTCSessionDescription::offer(sdp).context("parse SDP offer")?;
    let (gather_complete_tx, mut gather_complete_rx) = channel::<()>(1);
    let connection_id = state.next_connection_id.fetch_add(1, Ordering::Relaxed);
    let connection_ready = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let connection_stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let video_lifecycle = media::VideoPumpLifecycle::new();
    let cursor_channel = Arc::new(Mutex::new(None));
    let handler = Arc::new(PeerHandler {
        gather_complete_tx,
        input: Arc::clone(&state.input),
        read_only,
        runtime: Arc::clone(&state.runtime),
        connection_id,
        connections: Arc::clone(&state.connections),
        connection_ready: Arc::clone(&connection_ready),
        connection_stop: Arc::clone(&connection_stop),
        cursor_channel: Arc::clone(&cursor_channel),
    });
    let mut media_engine = MediaEngine::default();
    media_engine
        .register_default_codecs()
        .context("register codecs")?;
    let registry = register_default_interceptors(Registry::new(), &mut media_engine)
        .context("register WebRTC interceptors")?;
    let config = RTCConfigurationBuilder::new()
        .with_ice_servers(vec![])
        .build();
    // Bind to the local address selected by the operating system for this
    // peer. This keeps LAN, Tailscale, and VPN sessions on the same interface
    // as the HTTP connection and avoids sending ICE checks from a virtual
    // adapter that cannot reach the peer.
    let udp_addrs = if peer_ip.is_loopback() {
        vec!["127.0.0.1:0".to_owned()]
    } else {
        let local_ip =
            route_local_ip(peer_ip).unwrap_or(IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED));
        vec![SocketAddr::new(local_ip, 0).to_string()]
    };
    let peer_impl = PeerConnectionBuilder::new()
        .with_configuration(config)
        .with_media_engine(media_engine)
        .with_interceptor_registry(registry)
        .with_handler(handler)
        .with_runtime(Arc::clone(&state.runtime))
        .with_udp_addrs(udp_addrs)
        .with_dedicated_reactor_thread(true)
        .with_reactor_pool_size(2)
        .build()
        .await
        .context("build WebRTC peer connection")?;
    let peer: Arc<dyn PeerConnection> = Arc::new(peer_impl);

    // Register the peer before starting any asynchronous setup. If SDP, track
    // creation, or ICE setup fails, the error path below can then remove the
    // exact connection and stop every pump that may already have started.
    state
        .connections
        .lock()
        .expect("connection list poisoned")
        .insert(
            connection_id,
            ConnectionEntry {
                peer: Arc::clone(&peer),
                peer_ip,
                session_id,
                stop: Arc::clone(&connection_stop),
                video_lifecycle: Arc::clone(&video_lifecycle),
            },
        );

    let result: Result<String> = async {
        peer.set_remote_description(offer)
            .await
            .context("set remote description")?;

        let (video_width, video_height) = state.capture.output_size(preset);
        let video_codec = media::video_codec(video_width, video_height, fps);
        let (video_track, video_ssrc) = media::new_track(
            &video_codec,
            rtc::rtp_transceiver::rtp_sender::RtpCodecKind::Video,
            "video",
        )?;
        let video_sender = media::add_track(&*peer, Arc::clone(&video_track)).await?;
        media::spawn_video_pump(
            video_track,
            video_ssrc,
            video_sender,
            Arc::clone(&state.capture),
            fps,
            bitrate,
            preset.to_owned(),
            Arc::clone(&connection_ready),
            Arc::clone(&connection_stop),
            Arc::clone(&video_lifecycle),
            Arc::clone(&state.metrics),
        );

        if enable_audio {
            let audio_codec = media::audio_codec();
            let (audio_track, audio_ssrc) = media::new_track(
                &audio_codec,
                rtc::rtp_transceiver::rtp_sender::RtpCodecKind::Audio,
                "audio",
            )?;
            let audio_sender = media::add_track(&*peer, Arc::clone(&audio_track)).await?;
            media::spawn_audio_pump(
                audio_track,
                audio_ssrc,
                audio_sender,
                Arc::clone(&state.audio),
                Arc::clone(&connection_ready),
                Arc::clone(&connection_stop),
                Arc::clone(&state.metrics),
            );
        }

        let answer = peer
            .create_answer(None)
            .await
            .context("create SDP answer")?;
        peer.set_local_description(answer)
            .await
            .context("set local description")?;
        let _ = tokio::time::timeout(Duration::from_secs(3), gather_complete_rx.recv()).await;
        let local = peer
            .local_description()
            .await
            .context("missing local description")?;
        Ok(advertise_bandwidth(local.sdp))
    }
    .await;

    match result {
        Ok(sdp) => {
            // Cursor telemetry is view-only and remains available to read-only
            // viewers; control and pointer channels are still rejected above.
            spawn_cursor_pump(
                Arc::clone(&state.runtime),
                Arc::clone(&state.capture),
                cursor_channel,
                Arc::clone(&connection_stop),
            );
            Ok(sdp)
        }
        Err(error) => {
            // The media pumps are detached tasks, so every failed negotiation
            // must explicitly signal them before dropping the peer.
            connection_stop.store(true, Ordering::Release);
            if let Ok(mut connections) = state.connections.lock() {
                connections.remove(&connection_id);
            }
            let _ = peer.close().await;
            let _ =
                tokio::time::timeout(Duration::from_secs(2), video_lifecycle.wait_stopped()).await;
            Err(error)
        }
    }
}

fn spawn_cursor_pump(
    runtime: Arc<dyn Runtime>,
    capture: Arc<capture::ScreenCapture>,
    cursor_channel: Arc<Mutex<Option<Arc<dyn DataChannel>>>>,
    connection_stop: Arc<std::sync::atomic::AtomicBool>,
) {
    runtime.spawn(Box::pin(async move {
        let mut ticker = tokio::time::interval(Duration::from_millis(16));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut sequence = 0u64;
        loop {
            if connection_stop.load(Ordering::Acquire) {
                return;
            }
            ticker.tick().await;
            let Some(channel) = cursor_channel.lock().ok().and_then(|slot| slot.clone()) else {
                continue;
            };
            let position = capture::cursor_position(capture.monitor_bounds());
            sequence = sequence.wrapping_add(1);
            let payload = serde_json::json!({
                "type": "cursor",
                "visible": position.visible,
                "x": position.x,
                "y": position.y,
                "seq": sequence,
            })
            .to_string();
            if channel.try_send_text(&payload).await.is_err() {
                if let Ok(mut slot) = cursor_channel.lock() {
                    *slot = None;
                }
            }
        }
    }));
}

fn advertise_bandwidth(mut sdp: String) -> String {
    if !sdp.contains("b=AS:") {
        sdp = sdp.replace(
            "c=IN IP4 0.0.0.0\r\n",
            "c=IN IP4 0.0.0.0\r\nb=AS:100000\r\n",
        );
    }
    sdp
}

fn normalize_offer_sdp(sdp: String, peer_ip: IpAddr) -> String {
    let peer_ip = peer_ip.to_string();
    let mut lines = sdp
        .lines()
        .map(|line| {
            let mut fields = line.split_whitespace().collect::<Vec<_>>();
            if line.starts_with("a=candidate:")
                && fields.len() >= 8
                && fields[4].ends_with(".local")
            {
                fields[4] = &peer_ip;
                fields.join(" ")
            } else {
                line.to_owned()
            }
        })
        .collect::<Vec<_>>()
        .join("\r\n");
    if sdp.ends_with(['\r', '\n']) {
        lines.push_str("\r\n");
    }
    lines
}

impl IntoResponse for OfferResponse {
    fn into_response(self) -> axum::response::Response {
        Json(self).into_response()
    }
}
