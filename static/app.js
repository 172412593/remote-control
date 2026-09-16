// LanFlow 主面板控制脚本
let selfInfo = { hostname: "...", ip: "127.0.0.1", port: 8888 };

async function fetchSelfInfo() {
  try {
    const res = await fetch('/api/info');
    if (res.ok) {
      selfInfo = await res.json();
      document.getElementById('self-hostname').textContent = selfInfo.hostname;
      document.getElementById('self-ip').textContent = selfInfo.ip;
      document.getElementById('self-port').textContent = selfInfo.port;
      document.getElementById('self-os').textContent = selfInfo.os;
    }
  } catch (err) {
    console.error("Failed to load self info", err);
  }
}

async function fetchPeers() {
  try {
    const res = await fetch('/api/peers');
    if (!res.ok) return;
    const data = await res.json();
    renderPeers(data.peers || []);
  } catch (err) {
    console.error("Failed to fetch peers", err);
  }
}

function renderPeers(peers) {
  const container = document.getElementById('peer-container');
  if (!peers || peers.length === 0) {
    container.innerHTML = `
      <div class="empty-peers">
        <div class="empty-icon">📡</div>
        <div class="empty-text">正在实时扫描局域网中的其他设备...</div>
        <div class="empty-subtext">
          只要在局域网内的其他电脑上启动 LanFlow，设备卡片将立即秒级弹现！双方无需进行任何复杂的网络配置或输入密码。
        </div>
      </div>
    `;
    return;
  }

  let html = '';
  peers.forEach(peer => {
    const isSelf = peer.is_self === true;
    html += `
      <div class="device-card">
        <div>
          <div class="device-header">
            <div class="device-icon">💻</div>
            <div class="device-meta">
              <h3>${escapeHtml(peer.hostname)}</h3>
              <div class="device-ip">${peer.ip}:${peer.port}</div>
            </div>
          </div>
          <div class="device-features">
            <span class="feature-tag">${isSelf ? '🖥️ 本机主机' : '🟢 在线'}</span>
            <span class="feature-tag">${peer.os || 'Windows'}</span>
            <span class="feature-tag">⚡ 60FPS 极速</span>
            <span class="feature-tag">🔊 声音同步</span>
          </div>
        </div>
        <div class="device-actions">
          <button class="btn btn-primary" onclick="launchViewer('${peer.ip}', ${peer.port}, false)">
            ${isSelf ? '⚡ 打开本机控制' : '⚡ 一键远程控制'}
          </button>
          <button class="btn btn-secondary" onclick="launchViewer('${peer.ip}', ${peer.port}, true)">
            👁️ 只读观看
          </button>
        </div>
      </div>
    `;
  });
  container.innerHTML = html;
}

function getSettings() {
  const preset = document.getElementById('setting-preset').value;
  const fps = document.getElementById('setting-fps').value;
  const bitrate = document.getElementById('setting-bitrate').value;
  const audio = document.getElementById('setting-audio').value;
  return { preset, fps, bitrate, audio };
}

function launchViewer(targetIp, targetPort, readOnly = false) {
  const { preset, fps, bitrate, audio } = getSettings();
  // Load the viewer from the target host itself. Otherwise the dashboard host
  // serves /viewer while viewer.js POSTs /offer to another origin, which the
  // browser blocks as a CORS request before WebRTC negotiation can begin.
  const host = targetIp.includes(':') && !targetIp.startsWith('[')
    ? `[${targetIp}]`
    : targetIp;
  const scheme = window.location.protocol === 'https:' ? 'https:' : 'http:';
  const url = `${scheme}//${host}:${encodeURIComponent(targetPort)}/viewer?host=${encodeURIComponent(targetIp)}&port=${encodeURIComponent(targetPort)}&preset=${encodeURIComponent(preset)}&fps=${encodeURIComponent(fps)}&bitrate=${encodeURIComponent(bitrate)}&audio=${encodeURIComponent(audio)}&readonly=${readOnly ? '1' : '0'}`;
  window.open(url, '_blank', 'noopener');
}

function connectManual() {
  const ip = document.getElementById('manual-ip').value.trim();
  const port = document.getElementById('manual-port').value.trim() || '8888';
  if (!ip) {
    alert("请输入对方电脑的局域网 IP 地址！");
    return;
  }
  const readOnly = document.getElementById('manual-readonly')?.checked === true;
  launchViewer(ip, port, readOnly);
}

function copyShareUrl() {
  const url = `http://${selfInfo.ip}:${selfInfo.port}/`;
  navigator.clipboard.writeText(url).then(() => {
    alert("控制链接已复制到剪贴板！\n" + url);
  }).catch(() => {
    alert("控制链接：" + url);
  });
}

function escapeHtml(text) {
  const div = document.createElement('div');
  div.textContent = text;
  return div.innerHTML;
}

window.addEventListener('DOMContentLoaded', () => {
  fetchSelfInfo();
  fetchPeers();
  setInterval(fetchPeers, 2000);
});
