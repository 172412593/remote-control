// LanFlow 远程工作台客户端逻辑
const urlParams = new URLSearchParams(window.location.search);
const targetHost = urlParams.get('host') || window.location.hostname;
const targetPort = urlParams.get('port') || window.location.port || '8888';
const requestedFps = parseInt(urlParams.get('fps') || '60', 10);
const requestedPreset = urlParams.get('preset') || '1080p';
const requestedBitrate = parseInt(urlParams.get('bitrate') || '20000000', 10);
const enableAudio = urlParams.get('audio') !== 'false';
const readOnly = ['1', 'true', 'yes', 'on'].includes(
  (urlParams.get('readonly') || urlParams.get('read_only') || '').toLowerCase()
);

function formatTargetHost(host) {
  return host.includes(':') && !host.startsWith('[') ? `[${host}]` : host;
}

function targetOrigin() {
  const signalingScheme = window.location.protocol === 'https:' ? 'https:' : 'http:';
  return `${signalingScheme}//${formatTargetHost(targetHost)}:${targetPort}`;
}

function targetUrl(path) {
  return `${targetOrigin()}${path}`;
}

function createSessionId() {
  if (globalThis.crypto?.randomUUID) return globalThis.crypto.randomUUID();
  if (globalThis.crypto?.getRandomValues) {
    const bytes = new Uint8Array(16);
    globalThis.crypto.getRandomValues(bytes);
    return Array.from(bytes, byte => byte.toString(16).padStart(2, '0')).join('');
  }
  return `${Date.now().toString(36)}-${Math.random().toString(36).slice(2)}-${Math.random().toString(36).slice(2)}`;
}

// One browser document owns one session. Automatic WebRTC reconnects reuse
// this id, while another tab/document gets a different id even on the same
// viewer computer.
const sessionId = createSessionId();
let sessionCloseSent = false;

function notifySessionClosed() {
  if (sessionCloseSent) return;
  sessionCloseSent = true;
  const payload = JSON.stringify({ session_id: sessionId });
  const endpoint = targetUrl('/api/session/close');
  const body = new Blob([payload], { type: 'text/plain;charset=UTF-8' });
  if (navigator.sendBeacon?.(endpoint, body)) return;
  fetch(endpoint, {
    method: 'POST',
    headers: { 'Content-Type': 'text/plain;charset=UTF-8' },
    body: payload,
    keepalive: true,
  }).catch(() => {});
}

window.addEventListener('pagehide', (event) => {
  releaseControlState();
  // A bfcache navigation keeps this document alive; do not close its session
  // if the page can be restored as-is.
  if (!event.persisted) notifySessionClosed();
});

function monitorApiUrls() {
  // The viewer can be opened from a dashboard on another host. Always read
  // the monitor list from the explicit target instead of accepting a healthy
  // but unrelated dashboard response as the first result.
  return [targetUrl('/api/monitors')];
}

document.getElementById('stat-target').textContent = `${targetHost}:${targetPort} (${requestedPreset})${readOnly ? ' | 只读' : ''}`;
document.getElementById('loading-subtext').textContent = `目标主机: ${targetHost}:${targetPort} | 模式: ${requestedPreset} @ ${requestedFps}FPS | ${Math.round(requestedBitrate / 1000000)}Mbps${readOnly ? ' | 只读观看' : ''}`;

const videoEl = document.getElementById('remoteVideo');
const remoteCursor = document.getElementById('remoteCursor');
const loadingOverlay = document.getElementById('loading-overlay');
const toolbar = document.getElementById('toolbar');
const toolbarReveal = document.getElementById('toolbar-reveal');
const toolbarCollapse = document.getElementById('toolbar-collapse-btn');
const monitorSelect = document.getElementById('monitor-select');
let remoteStream = null;
let selectedMonitorId = '';

if (readOnly) {
  document.body.classList.add('readonly-mode');
  videoEl.classList.add('readonly-video');
  const readonlyBadge = document.getElementById('readonly-badge');
  if (readonlyBadge) readonlyBadge.hidden = false;
  document.querySelectorAll('[data-control-only]').forEach((element) => {
    element.hidden = true;
  });
}

videoEl.muted = true;
videoEl.srcObject = remoteStream;

let pc = null;
let controlChannel = null;
let pointerChannel = null;
let cursorChannel = null;
let lastCursorSequence = -1;
let lastStatsTime = 0;
let lastFramesReceived = 0;
let receivedFps = null;
let backendFps = null;
let displayedFps = null;
let lastDisplayedFrameAt = 0;
let frameWindowStart = 0;
let frameWindowCount = 0;
let firstFrameSeen = false;
let firstFrameTimer = null;
let disconnectedRecoveryTimer = null;
let reconnectTimer = null;
let pendingReconnect = null;
let connectionGeneration = 0;
let activeSignalingAbort = null;
let statsTimer = null;
let statsUpdateInProgress = false;
let closing = false;
let initInProgress = false;
const pressedKeys = new Map();
const pressedMouseButtons = new Set();

const TOOLBAR_HIDDEN_KEY = 'lanflow-toolbar-hidden';
const REVEAL_POSITION_KEY = 'lanflow-toolbar-reveal-position';
const REVEAL_EDGE_GAP = 10;
let revealDrag = null;
let revealWasDragged = false;

function readLocalStorage(key, fallback = null) {
  try {
    return localStorage.getItem(key) ?? fallback;
  } catch (_) {
    return fallback;
  }
}

function writeLocalStorage(key, value) {
  try {
    localStorage.setItem(key, value);
  } catch (_) {
    // Private browsing or a disabled storage policy should not affect control.
  }
}

function revealButtonSize() {
  return {
    width: toolbarReveal.offsetWidth || 52,
    height: toolbarReveal.offsetHeight || 44,
  };
}

function clampRevealPosition(left, top) {
  const size = revealButtonSize();
  return {
    left: Math.max(REVEAL_EDGE_GAP, Math.min(window.innerWidth - size.width - REVEAL_EDGE_GAP, left)),
    top: Math.max(REVEAL_EDGE_GAP, Math.min(window.innerHeight - size.height - REVEAL_EDGE_GAP, top)),
  };
}

function setRevealPosition(left, top, persist = true) {
  const position = clampRevealPosition(left, top);
  toolbarReveal.style.left = `${position.left}px`;
  toolbarReveal.style.top = `${position.top}px`;
  toolbarReveal.style.right = 'auto';
  if (persist) writeLocalStorage(REVEAL_POSITION_KEY, JSON.stringify(position));
}

function snapRevealButton() {
  const position = {
    left: parseFloat(toolbarReveal.style.left) || toolbarReveal.getBoundingClientRect().left,
    top: parseFloat(toolbarReveal.style.top) || toolbarReveal.getBoundingClientRect().top,
  };
  const size = revealButtonSize();
  const maxLeft = Math.max(REVEAL_EDGE_GAP, window.innerWidth - size.width - REVEAL_EDGE_GAP);
  const maxTop = Math.max(REVEAL_EDGE_GAP, window.innerHeight - size.height - REVEAL_EDGE_GAP);
  const distances = [
    { edge: 'left', value: position.left },
    { edge: 'right', value: maxLeft - position.left },
    { edge: 'top', value: position.top },
    { edge: 'bottom', value: maxTop - position.top },
  ];
  const nearest = distances.reduce((best, current) => current.value < best.value ? current : best);
  if (nearest.edge === 'left') position.left = REVEAL_EDGE_GAP;
  if (nearest.edge === 'right') position.left = maxLeft;
  if (nearest.edge === 'top') position.top = REVEAL_EDGE_GAP;
  if (nearest.edge === 'bottom') position.top = maxTop;
  setRevealPosition(position.left, position.top);
}

function showToolbar() {
  toolbar.classList.remove('panel-hidden');
  toolbarReveal.classList.remove('is-visible');
  toolbarReveal.setAttribute('aria-hidden', 'true');
  writeLocalStorage(TOOLBAR_HIDDEN_KEY, '0');
}

function hideToolbar() {
  toolbar.classList.add('panel-hidden');
  toolbarReveal.classList.add('is-visible');
  toolbarReveal.setAttribute('aria-hidden', 'false');
  const stored = readLocalStorage(REVEAL_POSITION_KEY);
  let position = null;
  try { position = stored ? JSON.parse(stored) : null; } catch (_) {}
  if (position && Number.isFinite(position.left) && Number.isFinite(position.top)) {
    requestAnimationFrame(() => setRevealPosition(position.left, position.top, false));
  } else {
    requestAnimationFrame(() => {
      const size = revealButtonSize();
      setRevealPosition(window.innerWidth - size.width - REVEAL_EDGE_GAP, (window.innerHeight - size.height) / 2);
    });
  }
  writeLocalStorage(TOOLBAR_HIDDEN_KEY, '1');
}

function toggleToolbar(show = null) {
  const shouldShow = show === null ? toolbar.classList.contains('panel-hidden') : show;
  if (shouldShow) showToolbar();
  else hideToolbar();
}

function initToolbar() {
  toolbarCollapse?.addEventListener('click', (event) => {
    event.preventDefault();
    event.stopPropagation();
    hideToolbar();
  });

  toolbarReveal.addEventListener('click', (event) => {
    if (revealWasDragged) {
      revealWasDragged = false;
      event.preventDefault();
      return;
    }
    showToolbar();
  });

  toolbarReveal.addEventListener('pointerdown', (event) => {
    event.preventDefault();
    toolbarReveal.setPointerCapture?.(event.pointerId);
    const rect = toolbarReveal.getBoundingClientRect();
    revealDrag = {
      pointerId: event.pointerId,
      offsetX: event.clientX - rect.left,
      offsetY: event.clientY - rect.top,
      startX: event.clientX,
      startY: event.clientY,
      left: rect.left,
      top: rect.top,
    };
    revealWasDragged = false;
    toolbarReveal.classList.add('is-dragging');
  });

  toolbarReveal.addEventListener('pointermove', (event) => {
    if (!revealDrag || revealDrag.pointerId !== event.pointerId) return;
    const moved = Math.hypot(event.clientX - revealDrag.startX, event.clientY - revealDrag.startY);
    if (moved > 4) revealWasDragged = true;
    setRevealPosition(event.clientX - revealDrag.offsetX, event.clientY - revealDrag.offsetY, false);
    event.preventDefault();
  });

  const finishRevealDrag = (event) => {
    if (!revealDrag || revealDrag.pointerId !== event.pointerId) return;
    snapRevealButton();
    toolbarReveal.releasePointerCapture?.(event.pointerId);
    toolbarReveal.classList.remove('is-dragging');
    revealDrag = null;
  };
  toolbarReveal.addEventListener('pointerup', finishRevealDrag);
  toolbarReveal.addEventListener('pointercancel', finishRevealDrag);
  window.addEventListener('resize', () => {
    if (toolbarReveal.classList.contains('is-visible')) {
      setRevealPosition(toolbarReveal.getBoundingClientRect().left, toolbarReveal.getBoundingClientRect().top, false);
      snapRevealButton();
    }
  });

  if (readLocalStorage(TOOLBAR_HIDDEN_KEY) === '1') hideToolbar();
}

function monitorLabel(monitor) {
  const name = monitor.name || monitor.device_name || `显示器 ${monitor.index}`;
  const role = monitor.primary ? ' · 主显示器' : '';
  return `${name} · ${monitor.width}×${monitor.height} · ${monitor.refresh_rate}Hz${role}`;
}

async function loadMonitors() {
  if (!monitorSelect) return;
  const errors = [];
  try {
    let response = null;
    for (const url of monitorApiUrls()) {
      try {
        const candidate = await fetch(url, { cache: 'no-store' });
        if (candidate.ok) {
          response = candidate;
          break;
        }
        errors.push(`${url}: HTTP ${candidate.status}`);
      } catch (error) {
        errors.push(`${url}: ${error.message || 'network error'}`);
      }
    }
    if (!response) throw new Error(errors.join(' | ') || 'no monitor endpoint');
    const data = await response.json();
    const monitors = Array.isArray(data.monitors) ? data.monitors : [];
    const options = document.createDocumentFragment();
    for (const monitor of monitors) {
      const option = document.createElement('option');
      option.value = String(monitor.id ?? '');
      option.textContent = monitorLabel(monitor);
      options.append(option);
    }
    monitorSelect.replaceChildren(options);
    if (data.selected?.id) monitorSelect.value = data.selected.id;
    selectedMonitorId = monitorSelect.value;
    monitorSelect.disabled = monitors.length <= 1;
  } catch (error) {
    console.warn('Failed to load display monitors:', error);
    const detail = error?.message ? ` (${error.message})` : '';
    monitorSelect.replaceChildren();
    const option = document.createElement('option');
    option.value = '';
    option.textContent = `显示器列表获取失败${detail}`;
    monitorSelect.append(option);
    monitorSelect.title = `页面地址 ${window.location.origin}；目标主机 ${targetOrigin()}；显示器接口不可用${detail}`;
    monitorSelect.disabled = true;
  }
}

async function switchMonitor(id) {
  if (!id || !monitorSelect || monitorSelect.disabled) return;
  // The browser updates <select>.value before dispatching `change`, so this
  // value is already the newly selected monitor. Keep the last host-confirmed
  // value for a correct rollback when the POST fails.
  const previous = selectedMonitorId || monitorSelect.value;
  if (id === previous) return;
  monitorSelect.disabled = true;
  showLoading('正在切换显示器...', '正在重建桌面捕获与视频通道，请稍候...');
  try {
    const response = await fetch(targetUrl('/api/monitor'), {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ id, session_id: sessionId }),
    });
    if (!response.ok) {
      const detail = await response.text();
      throw new Error(detail || `HTTP ${response.status}`);
    }
    // The server closes the old peer before returning because a monitor switch
    // can change the encoded frame dimensions. Rebuild the same page in place
    // instead of reloading the document; this preserves read-only state,
    // toolbar state, audio state and the viewer's reconnect lifecycle.
    firstFrameSeen = false;
    await loadMonitors();
    monitorSelect.disabled = false;
    showLoading('正在重新连接...', '显示器已切换，正在等待新的媒体通道...');
    restartWebRTC('正在重新连接...', '显示器已切换，正在等待新的媒体通道...');
  } catch (error) {
    console.error('Display switch failed:', error);
    monitorSelect.value = previous;
    selectedMonitorId = previous;
    monitorSelect.disabled = false;
    restartWebRTC(
      '显示器切换失败，正在恢复原显示器...',
      error.message || '目标显示器未能输出画面，请稍后重试。'
    );
  }
}

// WebRTC's inbound-rtp `framesPerSecond` is decoder-side telemetry and is
// rounded/updated at the browser's discretion. Count frames at the final
// video element instead, which matches what the user can actually see.
function startDisplayedFrameStats() {
  if (typeof videoEl.requestVideoFrameCallback !== 'function') return;

  const onVideoFrame = (now) => {
    // `playing`/`loadeddata` are not guaranteed to fire again when a
    // MediaStream track is replaced during WebRTC reconnect. The browser only
    // invokes this callback after it has actually displayed a decoded frame,
    // so use it as the authoritative first-frame signal.
    if (!firstFrameSeen && pc && pc.connectionState === 'connected') {
      showConnected(pc);
    }
    lastDisplayedFrameAt = now;
    if (frameWindowStart === 0) frameWindowStart = now;
    frameWindowCount += 1;
    const elapsed = now - frameWindowStart;
    if (elapsed >= 500) {
      displayedFps = Math.round(frameWindowCount * 1000 / elapsed);
      frameWindowStart = now;
      frameWindowCount = 0;
    }
    videoEl.requestVideoFrameCallback(onVideoFrame);
  };

  videoEl.requestVideoFrameCallback(onVideoFrame);
}

function showLoading(text, subtext) {
  loadingOverlay.style.display = 'flex';
  document.getElementById('loading-text').textContent = text;
  if (subtext) {
    document.getElementById('loading-subtext').textContent = subtext;
  }
}

function showConnected(connection = pc) {
  if (connection !== pc) return;
  firstFrameSeen = true;
  if (firstFrameTimer !== null) {
    clearTimeout(firstFrameTimer);
    firstFrameTimer = null;
  }
  loadingOverlay.style.display = 'none';
}

function armFirstFrameWatchdog() {
  if (firstFrameTimer !== null) clearTimeout(firstFrameTimer);
  firstFrameTimer = setTimeout(() => {
    firstFrameTimer = null;
    if (closing || firstFrameSeen || !pc || pc.connectionState !== 'connected') return;
    console.warn('Video first-frame timeout; rebuilding WebRTC session');
    restartWebRTC('视频首帧超时，正在自动重连...', '正在重建媒体通道，请稍候...');
  }, 8000);
}

function clearDisconnectedRecovery() {
  if (disconnectedRecoveryTimer !== null) {
    clearTimeout(disconnectedRecoveryTimer);
    disconnectedRecoveryTimer = null;
  }
}

function armDisconnectedRecovery(connection) {
  if (disconnectedRecoveryTimer !== null) return;
  disconnectedRecoveryTimer = setTimeout(() => {
    disconnectedRecoveryTimer = null;
    if (closing || connection !== pc) return;
    if (connection.iceConnectionState === 'disconnected'
      || connection.connectionState === 'disconnected') {
      scheduleReconnect('连接已断开，正在重连...', '正在重新建立 UDP 直连。');
    }
  }, 3000);
}

function clearMediaStream(stream = remoteStream) {
  if (!stream) return;
  for (const track of stream.getTracks()) {
    stream.removeTrack(track);
    track.stop();
  }
}

function closePeerConnection() {
  // Invalidate every in-flight createOffer/fetch/setRemoteDescription chain.
  // A late response from an old connection must not race a display switch and
  // consume the only reconnect attempt.
  connectionGeneration += 1;
  if (activeSignalingAbort) {
    activeSignalingAbort.abort();
    activeSignalingAbort = null;
  }
  const previousPc = pc;
  releaseControlState();
  pc = null;
  clearDisconnectedRecovery();
  if (firstFrameTimer !== null) {
    clearTimeout(firstFrameTimer);
    firstFrameTimer = null;
  }
  controlChannel = null;
  pointerChannel = null;
  cursorChannel = null;
  if (previousPc) previousPc.close();
  const previousStream = remoteStream;
  remoteStream = null;
  videoEl.pause();
  videoEl.srcObject = null;
  clearMediaStream(previousStream);
}

function restartWebRTC(text, subtext) {
  if (closing) return;
  // A display switch is an explicit restart. It must supersede a backoff timer
  // left by an earlier transient disconnect instead of silently returning.
  if (reconnectTimer !== null) {
    clearTimeout(reconnectTimer);
    reconnectTimer = null;
  }
  if (firstFrameTimer !== null) {
    clearTimeout(firstFrameTimer);
    firstFrameTimer = null;
  }
  closePeerConnection();
  firstFrameSeen = false;
  showLoading(text, subtext);
  pendingReconnect = { text, subtext, delay: 300 };
  if (!initInProgress) startPendingReconnect();
}

function scheduleReconnect(text, subtext) {
  if (closing || reconnectTimer !== null) return;
  if (firstFrameTimer !== null) {
    clearTimeout(firstFrameTimer);
    firstFrameTimer = null;
  }
  closePeerConnection();
  firstFrameSeen = false;
  showLoading(text, subtext);
  pendingReconnect = { text, subtext, delay: 1500 };
  if (!initInProgress) startPendingReconnect();
}

function startPendingReconnect() {
  if (closing || reconnectTimer !== null || initInProgress || !pendingReconnect) return;
  const pending = pendingReconnect;
  pendingReconnect = null;
  showLoading(pending.text, pending.subtext);
  reconnectTimer = setTimeout(() => {
    reconnectTimer = null;
    if (closing) return;
    if (initInProgress) {
      // An older signaling request lasted longer than the backoff. Let its
      // finally block start this reconnect after it has fully unwound.
      pendingReconnect = pending;
      return;
    }
    initWebRTC();
  }, pending.delay);
}

async function initWebRTC() {
  if (closing || initInProgress) return;
  initInProgress = true;
  pendingReconnect = null;
  const generation = connectionGeneration;
  let connection = null;
  let attemptAbortController = null;
  const isCurrentAttempt = () =>
    !closing && generation === connectionGeneration && connection === pc;
  try {
    firstFrameSeen = false;
    lastStatsTime = 0;
    lastFramesReceived = 0;
    connection = new RTCPeerConnection({
      iceServers: [] // 局域网纯 UDP 直连
    });
    pc = connection;
    remoteStream = new MediaStream();
    videoEl.srcObject = remoteStream;
    lastCursorSequence = -1;
    frameWindowStart = 0;
    frameWindowCount = 0;
    receivedFps = null;
    backendFps = null;
    displayedFps = null;
    lastDisplayedFrameAt = 0;

    connection.oniceconnectionstatechange = () => {
      const state = connection.iceConnectionState;
      console.log('ICE connection state:', state);
      if (connection !== pc) return;
      if (state === 'connected' || state === 'completed') {
        clearDisconnectedRecovery();
      } else if (state === 'disconnected') {
        armDisconnectedRecovery(connection);
      } else if (state === 'failed') {
        clearDisconnectedRecovery();
        scheduleReconnect('UDP 直连失败，正在重试...', '请确认两台电脑在同一局域网，并允许 LanFlow 通过 Windows 防火墙。');
      }
    };

    connection.onconnectionstatechange = () => {
      const state = connection.connectionState;
      console.log('PeerConnection state:', state);
      if (connection !== pc) return;
      if (state === 'connected') {
        clearDisconnectedRecovery();
        document.getElementById('loading-text').textContent = 'UDP 已连接，正在等待第一帧画面...';
        armFirstFrameWatchdog();
      } else if (state === 'disconnected') {
        armDisconnectedRecovery(connection);
      } else if (state === 'failed' || state === 'closed') {
        clearDisconnectedRecovery();
        scheduleReconnect('媒体通道连接失败，正在重试...', '正在重新建立 UDP 直连。');
      }
    };

    // 1. 添加视频与音频媒体接收器
    const videoTransceiver = connection.addTransceiver('video', { direction: 'recvonly' });
    if (enableAudio) {
      connection.addTransceiver('audio', { direction: 'recvonly' });
    }

    // 2. Prefer H.264 without RTX.  This is a LAN remote-control stream: a
    // stale retransmission is worse than dropping one damaged frame, because
    // RTX can make a large repaint sit behind an old packet burst.
    if (videoTransceiver && 'setCodecPreferences' in videoTransceiver && 'RTCRtpReceiver' in window && RTCRtpReceiver.getCapabilities) {
      try {
        const codecs = RTCRtpReceiver.getCapabilities('video').codecs;
        const h264Codecs = codecs.filter(c => c.mimeType.toLowerCase() === 'video/h264');
        if (h264Codecs.length > 0) {
          videoTransceiver.setCodecPreferences(h264Codecs);
          console.log("Preferred H.264 low-latency mode (RTX disabled):", h264Codecs);
        }
      } catch (e) {
        console.warn("Could not set codec preferences:", e);
      }
    }

    // 3. Reliable channels for clicks, wheel and keyboard events. A read-only
    // viewer does not create either channel, so it cannot accidentally send
    // host input even before the server-side guard is applied.
    if (!readOnly) {
      controlChannel = connection.createDataChannel('control', { ordered: true });
      controlChannel.onopen = () => console.log("Control DataChannel opened!");
      controlChannel.onclose = () => console.log("Control DataChannel closed!");

      // Mouse motion is high frequency and obsolete as soon as a newer position
      // arrives. An unordered, non-retransmitted channel prevents stale motion
      // events from queueing behind clicks and key presses.
      pointerChannel = connection.createDataChannel('pointer', {
        ordered: false,
        maxRetransmits: 0
      });
      pointerChannel.onopen = () => console.log("Pointer DataChannel opened!");
      pointerChannel.onclose = () => console.log("Pointer DataChannel closed!");
    }

    // The host cursor is view-only telemetry, so it is also available in
    // read-only mode. It is kept separate from the control/pointer channels
    // and is unordered/non-retransmitted to avoid adding input or media lag.
    cursorChannel = connection.createDataChannel('cursor', {
      ordered: false,
      maxRetransmits: 0
    });
    cursorChannel.onopen = () => console.log("Cursor DataChannel opened!");
    cursorChannel.onclose = () => {
      console.log("Cursor DataChannel closed!");
      remoteCursor.style.display = 'none';
    };
    cursorChannel.onmessage = (event) => {
      try {
        const position = JSON.parse(event.data);
        const sequence = Number(position.seq);
        if (Number.isFinite(sequence) && sequence <= lastCursorSequence) return;
        if (Number.isFinite(sequence)) lastCursorSequence = sequence;
        updateRemoteCursor(position);
      } catch (_) {
        // Ignore malformed cursor telemetry; input remains unaffected.
      }
    };

    connection.ontrack = (event) => {
      if (connection !== pc) return;
      console.log("Remote media track received:", event.track.kind);
      if (!remoteStream) return;
      if (!remoteStream.getTracks().some(track => track.id === event.track.id)) {
        remoteStream.addTrack(event.track);
      }

      videoEl.play().catch(err => {
        console.warn("Autoplay audio blocked:", err);
      });
    };

    videoEl.onloadedmetadata = () => {
      if (connection !== pc) return;
      videoEl.play().catch(err => {
        console.warn("Autoplay media blocked:", err);
      });
    };
    videoEl.onplaying = () => {
      if (connection !== pc) return;
      console.log('Remote video is playing');
      showConnected(connection);
    };
    videoEl.onloadeddata = () => showConnected(connection);
    videoEl.oncanplay = () => showConnected(connection);

    // 4. 创建 Offer 并收集局域网候选
    const offer = await connection.createOffer();
    if (!isCurrentAttempt()) return;
    await connection.setLocalDescription(offer);
    if (!isCurrentAttempt()) return;

    await waitIceGatheringComplete(connection);
    if (!isCurrentAttempt()) return;

    // 6. 发送 SDP Offer
    const signalingUrl = targetUrl('/offer');
    attemptAbortController = new AbortController();
    activeSignalingAbort = attemptAbortController;
    const res = await fetch(signalingUrl, {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      signal: attemptAbortController.signal,
      body: JSON.stringify({
        sdp: connection.localDescription.sdp,
        type: connection.localDescription.type,
        fps: requestedFps,
        preset: requestedPreset,
        bitrate: requestedBitrate,
        audio: enableAudio,
        read_only: readOnly,
        session_id: sessionId,
      })
    });

    if (!isCurrentAttempt()) return;

    if (!res.ok) {
      throw new Error(`Signaling failed: ${res.status} ${res.statusText}`);
    }

    const answer = await res.json();
    if (!isCurrentAttempt()) return;
    if (answer.effective_fps && answer.width && answer.height) {
      document.getElementById('loading-subtext').textContent =
        `目标主机: ${targetHost}:${targetPort} | ${answer.width}×${answer.height} | 实际 ${answer.effective_fps}FPS | ${Math.round((answer.bitrate || requestedBitrate) / 1000000)}Mbps`;
    }
    await connection.setRemoteDescription(new RTCSessionDescription(answer));
    if (!isCurrentAttempt()) return;
    console.log("SDP negotiation completed; waiting for ICE/media connection");

    if (statsTimer === null) statsTimer = setInterval(updateStats, 1000);

  } catch (err) {
    console.error("WebRTC Init Error:", err);
    if (!closing && generation === connectionGeneration && (connection === null || connection === pc)) {
      scheduleReconnect(`连接失败: ${err.message}`, "正在自动重试；请检查被控电脑是否已启动 LanFlow，或检查防火墙设置。");
    }
  } finally {
    if (activeSignalingAbort === attemptAbortController) {
      activeSignalingAbort = null;
    }
    initInProgress = false;
    // A display switch or connection-state callback can invalidate this
    // attempt while its signaling fetch is still in flight. Never leave the
    // page stuck behind that stale promise.
    if (!closing) startPendingReconnect();
  }
}

function waitIceGatheringComplete(peer) {
  return new Promise((resolve) => {
    if (peer.iceGatheringState === 'complete') {
      resolve();
    } else {
      let timeout = null;
      const finish = () => {
        peer.removeEventListener('icegatheringstatechange', check);
        if (timeout !== null) clearTimeout(timeout);
        resolve();
      };
      function check() {
        if (peer.iceGatheringState === 'complete') {
          finish();
        }
      }
      peer.addEventListener('icegatheringstatechange', check);
      timeout = setTimeout(finish, 1500);
    }
  });
}

function toggleAudio() {
  const audioIcon = document.getElementById('audio-icon');
  if (videoEl.muted) {
    videoEl.muted = false;
    videoEl.play().catch((error) => {
      // The toolbar click is a user gesture, so this normally unlocks audio.
      // If the browser still rejects playback, restore the muted state.
      console.warn('Audio playback is still blocked:', error);
      videoEl.muted = true;
      if (audioIcon) audioIcon.textContent = '🔇';
    });
  }
  else {
    videoEl.muted = true;
  }
  if (audioIcon) audioIcon.textContent = videoEl.muted ? '🔇' : '🔊';
}

function sendControl(data) {
  if (readOnly) return;
  if (controlChannel && controlChannel.readyState === 'open') {
    controlChannel.send(JSON.stringify(data));
  }
}

let pendingPointerMove = null;
let pointerFramePending = false;
let pointerSequence = 0;

function sendPointerMove(x, y) {
  if (readOnly) return;
  pendingPointerMove = { type: 'mouse_move', x, y, seq: ++pointerSequence };
  if (pointerFramePending) return;
  pointerFramePending = true;
  requestAnimationFrame(() => {
    pointerFramePending = false;
    if (pendingPointerMove && pointerChannel && pointerChannel.readyState === 'open') {
      pointerChannel.send(JSON.stringify(pendingPointerMove));
    }
    pendingPointerMove = null;
  });
}

function getVideoRenderRect() {
  const rect = videoEl.getBoundingClientRect();
  const videoW = videoEl.videoWidth || 1920;
  const videoH = videoEl.videoHeight || 1080;

  const containerW = rect.width;
  const containerH = rect.height;

  const videoAspect = videoW / videoH;
  const containerAspect = containerW / containerH;

  let renderW, renderH, renderX, renderY;

  if (containerAspect > videoAspect) {
    renderH = containerH;
    renderW = containerH * videoAspect;
    renderX = (containerW - renderW) / 2;
    renderY = 0;
  } else {
    renderW = containerW;
    renderH = containerW / videoAspect;
    renderX = 0;
    renderY = (containerH - renderH) / 2;
  }

  return { left: rect.left + renderX, top: rect.top + renderY, width: renderW, height: renderH };
}

function updateRemoteCursor(position) {
  if (!position || position.visible !== true) {
    remoteCursor.style.display = 'none';
    return;
  }
  const render = getVideoRenderRect();
  const x = Math.max(0, Math.min(1, Number(position.x) || 0));
  const y = Math.max(0, Math.min(1, Number(position.y) || 0));
  remoteCursor.style.left = `${render.left + render.width * x}px`;
  remoteCursor.style.top = `${render.top + render.height * y}px`;
  remoteCursor.style.display = 'block';
}

function getNormalizedCoords(e, clampOutside = false) {
  const render = getVideoRenderRect();
  const clientX = e.clientX - render.left;
  const clientY = e.clientY - render.top;

  let normX = clientX / render.width;
  let normY = clientY / render.height;

  // Letterbox/pillarbox areas are not part of the remote desktop. Ignoring
  // them is more accurate than mapping a tap on a black bar to the nearest
  // edge of the host screen. During a drag we clamp to the edge instead.
  if (!clampOutside && (normX < 0 || normX > 1 || normY < 0 || normY > 1)) {
    return null;
  }
  normX = Math.max(0, Math.min(1, normX));
  normY = Math.max(0, Math.min(1, normY));

  return { x: normX, y: normY };
}

function pointerButton(button) {
  if (button === 1) return 'middle';
  if (button === 2) return 'right';
  return 'left';
}

function sendMouseButton(button, down, coords = null) {
  if (down) pressedMouseButtons.add(button);
  else pressedMouseButtons.delete(button);
  const event = { type: down ? 'mouse_down' : 'mouse_up', button };
  // Keep the button event self-contained. Pointer motion uses an unordered
  // channel, so the host must not depend on that packet arriving first.
  if (coords) {
    event.x = coords.x;
    event.y = coords.y;
  }
  sendControl(event);
}

function sendPointerPosition(e, clampOutside = false) {
  if (readOnly) return null;
  const coords = getNormalizedCoords(e, clampOutside);
  if (coords) sendPointerMove(coords.x, coords.y);
  return coords;
}

// Touch has no native right button. A short tap is a left click; two taps in
// the normal system double-click interval become a real Windows double-click
// because each tap emits its own left down/up pair. A moving finger becomes a
// left drag, while a stationary press becomes a right click after 550ms.
const LONG_PRESS_MS = 550;
const TOUCH_MOVE_THRESHOLD = 10;
let activeTouch = null;

function finishTouch(e, cancelled = false) {
  if (!activeTouch || activeTouch.pointerId !== e.pointerId) return;
  const touch = activeTouch;
  activeTouch = null;
  clearTimeout(touch.longPressTimer);
  const releaseCoords = cancelled ? null : sendPointerPosition(e, true);

  if (touch.longPressTriggered) {
    sendMouseButton('right', false, releaseCoords);
  } else if (touch.leftDragStarted) {
    sendMouseButton('left', false, releaseCoords);
  } else if (!cancelled && !touch.moved) {
    // Sending the pair at release makes a tap work on iPad/Safari and keeps
    // two quick taps within Windows' double-click detection window.
    sendMouseButton('left', true, releaseCoords || touch.startCoords);
    sendMouseButton('left', false, releaseCoords || touch.startCoords);
  }

  if (videoEl.hasPointerCapture?.(e.pointerId)) {
    videoEl.releasePointerCapture(e.pointerId);
  }
}

videoEl.addEventListener('pointermove', (e) => {
  if (e.pointerType === 'touch') {
    if (!activeTouch || activeTouch.pointerId !== e.pointerId) return;
    const dx = e.clientX - activeTouch.startX;
    const dy = e.clientY - activeTouch.startY;
    if (!activeTouch.moved && Math.hypot(dx, dy) > TOUCH_MOVE_THRESHOLD) {
      activeTouch.moved = true;
      clearTimeout(activeTouch.longPressTimer);
      if (!activeTouch.longPressTriggered) {
        activeTouch.leftDragStarted = true;
        sendMouseButton('left', true, activeTouch.lastCoords);
      }
    }
    activeTouch.lastCoords = sendPointerPosition(e, true) || activeTouch.lastCoords;
    e.preventDefault();
    return;
  }
  sendPointerPosition(e);
});

videoEl.addEventListener('pointerdown', (e) => {
  const coords = sendPointerPosition(e);
  if (!coords) return;
  e.preventDefault();

  if (e.pointerType === 'touch') {
    // A second finger must not turn the first finger's gesture into a click.
    if (activeTouch) return;
    activeTouch = {
      pointerId: e.pointerId,
      startX: e.clientX,
      startY: e.clientY,
      startCoords: coords,
      lastCoords: coords,
      moved: false,
      leftDragStarted: false,
      longPressTriggered: false,
      longPressTimer: setTimeout(() => {
        if (!activeTouch || activeTouch.pointerId !== e.pointerId || activeTouch.moved) return;
        activeTouch.longPressTriggered = true;
        sendMouseButton('right', true, activeTouch.startCoords);
      }, LONG_PRESS_MS),
    };
    videoEl.setPointerCapture?.(e.pointerId);
    return;
  }

  sendMouseButton(pointerButton(e.button), true, coords);
});

videoEl.addEventListener('pointerup', (e) => {
  if (readOnly) return;
  e.preventDefault();
  if (e.pointerType === 'touch') {
    finishTouch(e);
    return;
  }
  sendMouseButton(pointerButton(e.button), false, sendPointerPosition(e, true));
});

videoEl.addEventListener('pointercancel', (e) => finishTouch(e, true));
videoEl.addEventListener('lostpointercapture', (e) => {
  if (activeTouch?.pointerId === e.pointerId) finishTouch(e, true);
});

videoEl.addEventListener('contextmenu', (e) => {
  if (readOnly) return;
  e.preventDefault();
});

videoEl.addEventListener('wheel', (e) => {
  if (readOnly) return;
  e.preventDefault();
  sendControl({ type: 'mouse_wheel', deltaY: e.deltaY, deltaX: e.deltaX });
}, { passive: false });

// 绑定键盘事件
window.addEventListener('keydown', (e) => {
  if (['INPUT', 'SELECT', 'BUTTON', 'TEXTAREA'].includes(e.target?.tagName)) return;
  if (readOnly) return;
  if (['Tab', 'F5', 'AltLeft', 'AltRight'].includes(e.code)) {
    e.preventDefault();
  }
  pressedKeys.set(e.code, e.key);
  sendControl({
    type: 'key_down',
    code: e.code,
    key: e.key,
    ctrl: e.ctrlKey,
    alt: e.altKey,
    shift: e.shiftKey,
    meta: e.metaKey
  });
});

window.addEventListener('keyup', (e) => {
  if (readOnly) return;
  // A key may be pressed over the video and released after focus moved to a
  // toolbar control. Always release keys that this viewer previously sent.
  if (!pressedKeys.has(e.code)) return;
  pressedKeys.delete(e.code);
  sendControl({
    type: 'key_up',
    code: e.code,
    key: e.key
  });
});

function releaseControlState() {
  if (readOnly) return;
  // Browsers do not guarantee pointerup/keyup when the tab loses focus or a
  // PeerConnection is rebuilt. Explicit releases prevent stuck modifiers and
  // stuck drag buttons on the controlled machine.
  for (const button of pressedMouseButtons) {
    sendControl({ type: 'mouse_up', button });
  }
  pressedMouseButtons.clear();
  for (const [code, key] of pressedKeys) {
    sendControl({ type: 'key_up', code, key });
  }
  pressedKeys.clear();
  if (activeTouch) {
    clearTimeout(activeTouch.longPressTimer);
    activeTouch = null;
  }
}

window.addEventListener('blur', releaseControlState);
document.addEventListener('visibilitychange', () => {
  if (document.hidden) releaseControlState();
});

function sendSpecial(combo) {
  sendControl({ type: 'special_combo', combo });
}

function toggleFullscreen() {
  if (!document.fullscreenElement) {
    document.documentElement.requestFullscreen().then(() => {
      videoEl.play().catch(() => {});
    }).catch(() => {});
  } else {
    document.exitFullscreen().then(() => {
      videoEl.play().catch(() => {});
    }).catch(() => {});
  }
}

function disconnect() {
  closing = true;
  notifySessionClosed();
  if (reconnectTimer !== null) {
    clearTimeout(reconnectTimer);
    reconnectTimer = null;
  }
  if (firstFrameTimer !== null) {
    clearTimeout(firstFrameTimer);
    firstFrameTimer = null;
  }
  closePeerConnection();
  window.close();
  window.location.href = '/';
}

async function updateStats() {
  if (!pc || statsUpdateInProgress) return;
  statsUpdateInProgress = true;
  try {
    const stats = await pc.getStats();
    let rtt = null;
    let inboundVideo = null;

    stats.forEach(report => {
      if (report.type === 'candidate-pair' && report.state === 'succeeded'
        && report.currentRoundTripTime !== undefined) {
        rtt = Math.round(report.currentRoundTripTime * 1000);
      }
      if (!inboundVideo && report.type === 'inbound-rtp'
        && (report.kind === 'video' || report.mediaType === 'video')) {
        inboundVideo = report;
      }
    });

    if (inboundVideo) {
      const now = performance.now();
      if (inboundVideo.framesReceived !== undefined) {
        if (lastStatsTime > 0) {
          const dt = (now - lastStatsTime) / 1000;
          const df = Math.max(0, inboundVideo.framesReceived - lastFramesReceived);
          if (dt > 0) receivedFps = Math.round(df / dt);
        }
        lastFramesReceived = inboundVideo.framesReceived;
        lastStatsTime = now;
      } else if (inboundVideo.framesPerSecond !== undefined) {
        receivedFps = Math.round(inboundVideo.framesPerSecond);
      }
    }

    try {
      const response = await fetch(targetUrl('/api/metrics'), { cache: 'no-store' });
      if (response.ok) {
        const metrics = await response.json();
        const value = metrics?.video_send?.recent_fps;
        backendFps = Number.isFinite(value) ? Math.round(value) : null;
      }
    } catch (_) {
      // The media connection should continue if the diagnostic endpoint is
      // temporarily unavailable.
    }

    if (rtt !== null) {
      document.getElementById('stat-rtt').textContent = `${rtt} ms`;
    }
    updateFpsDisplay();
  } catch (e) {
    console.error("Stats error:", e);
  } finally {
    statsUpdateInProgress = false;
  }
}

function updateFpsDisplay() {
  const now = performance.now();
  const rendered = displayedFps !== null
    && lastDisplayedFrameAt > 0
    && now - lastDisplayedFrameAt > 1500
    ? 0
    : displayedFps;
  const format = (value) => Number.isFinite(value) ? Math.max(0, Math.round(value)) : '--';
  document.getElementById('stat-fps').textContent =
    `${format(backendFps)}/${format(receivedFps)}/${format(rendered)} FPS`;
}

window.addEventListener('DOMContentLoaded', () => {
  initToolbar();
  monitorSelect?.addEventListener('change', (event) => switchMonitor(event.target.value));
  loadMonitors();
  startDisplayedFrameStats();
  initWebRTC();
});
