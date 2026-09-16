use anyhow::Result;
use log::{debug, info, warn};
use serde::Serialize;
use serde_json::Value;
use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const DISCOVERY_PORT: u16 = 58888;
const PEER_TIMEOUT: Duration = Duration::from_secs(6);

#[derive(Clone, Debug, Serialize)]
pub struct DeviceInfo {
    pub id: String,
    pub hostname: String,
    pub ip: String,
    pub port: u16,
    pub os: String,
}

#[derive(Clone, Debug)]
pub struct NetworkDiscovery {
    self_info: DeviceInfo,
    peers: Arc<Mutex<HashMap<String, PeerEntry>>>,
}

#[derive(Clone, Debug)]
struct PeerEntry {
    info: DeviceInfo,
    last_seen: SystemTime,
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

pub fn local_ip() -> IpAddr {
    for gateway in ["10.255.255.255:1", "192.168.1.1:1"] {
        if let Ok(sock) = UdpSocket::bind("0.0.0.0:0") {
            if sock.connect(gateway).is_ok() {
                if let Ok(addr) = sock.local_addr() {
                    return addr.ip();
                }
            }
        }
    }
    IpAddr::V4(Ipv4Addr::LOCALHOST)
}

impl NetworkDiscovery {
    pub fn start(port: u16) -> Result<Arc<Self>> {
        let id = format!("{:08x}", rand::random::<u32>());
        let self_info = DeviceInfo {
            id,
            hostname: std::env::var("COMPUTERNAME").unwrap_or_else(|_| "Unknown-PC".to_owned()),
            ip: local_ip().to_string(),
            port,
            os: "Windows".to_owned(),
        };
        let discovery = Arc::new(Self {
            self_info,
            peers: Arc::new(Mutex::new(HashMap::new())),
        });
        Self::spawn_listener(&discovery);
        Self::spawn_broadcaster(&discovery);
        info!(
            "LAN discovery started on UDP {DISCOVERY_PORT}, local IP {}",
            discovery.self_info.ip
        );
        Ok(discovery)
    }

    pub fn self_info(&self) -> DeviceInfo {
        self.self_info.clone()
    }

    pub fn peers(&self) -> Vec<DeviceInfo> {
        let now = SystemTime::now();
        let mut peers = self.peers.lock().expect("peer map poisoned");
        peers.retain(|_, entry| {
            now.duration_since(entry.last_seen).unwrap_or_default() <= PEER_TIMEOUT
        });
        let mut result: Vec<_> = peers.values().map(|entry| entry.info.clone()).collect();
        result.sort_by(|a, b| a.hostname.cmp(&b.hostname));
        result
    }

    fn spawn_listener(this: &Arc<Self>) {
        let this = Arc::clone(this);
        thread::Builder::new()
            .name("lanflow-discovery-listener".to_owned())
            .spawn(move || {
                let Ok(sock) = UdpSocket::bind(SocketAddr::from(([0, 0, 0, 0], DISCOVERY_PORT)))
                else {
                    warn!("could not bind LAN discovery UDP {DISCOVERY_PORT}");
                    return;
                };
                let _ = sock.set_read_timeout(Some(Duration::from_secs(1)));
                let mut buf = [0u8; 4096];
                loop {
                    match sock.recv_from(&mut buf) {
                        Ok((len, source)) => {
                            let Ok(value) = serde_json::from_slice::<Value>(&buf[..len]) else {
                                continue;
                            };
                            if value.get("proto").and_then(Value::as_str)
                                != Some("LanFlow-Discovery-v1")
                            {
                                continue;
                            }
                            if value.get("id").and_then(Value::as_str)
                                == Some(this.self_info.id.as_str())
                            {
                                continue;
                            }
                            let Some(id) = value.get("id").and_then(Value::as_str) else {
                                continue;
                            };
                            let info = DeviceInfo {
                                id: id.to_owned(),
                                hostname: value
                                    .get("hostname")
                                    .and_then(Value::as_str)
                                    .unwrap_or("Unknown")
                                    .to_owned(),
                                ip: if source.ip().is_loopback() {
                                    value
                                        .get("ip")
                                        .and_then(Value::as_str)
                                        .unwrap_or("127.0.0.1")
                                        .to_owned()
                                } else {
                                    source.ip().to_string()
                                },
                                port: value.get("port").and_then(Value::as_u64).unwrap_or(8888)
                                    as u16,
                                os: value
                                    .get("os")
                                    .and_then(Value::as_str)
                                    .unwrap_or("Windows")
                                    .to_owned(),
                            };
                            if let Ok(mut peers) = this.peers.lock() {
                                peers.insert(
                                    id.to_owned(),
                                    PeerEntry {
                                        info,
                                        last_seen: SystemTime::now(),
                                    },
                                );
                            }
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::TimedOut => {}
                        Err(error) => debug!("discovery receive error: {error}"),
                    }
                }
            })
            .ok();
    }

    fn spawn_broadcaster(this: &Arc<Self>) {
        let this = Arc::clone(this);
        thread::Builder::new()
            .name("lanflow-discovery-broadcaster".to_owned())
            .spawn(move || {
                let Ok(sock) = UdpSocket::bind("0.0.0.0:0") else {
                    return;
                };
                let _ = sock.set_broadcast(true);
                loop {
                    let mut payload = serde_json::to_value(&this.self_info).unwrap_or_default();
                    payload["proto"] = Value::String("LanFlow-Discovery-v1".to_owned());
                    payload["time"] = Value::from(now_secs());
                    if let Ok(data) = serde_json::to_vec(&payload) {
                        let _ = sock.send_to(&data, (Ipv4Addr::BROADCAST, DISCOVERY_PORT));
                        let parts: Vec<_> = this.self_info.ip.split('.').collect();
                        if parts.len() == 4 {
                            let subnet = format!(
                                "{}.{}.{}.255:{DISCOVERY_PORT}",
                                parts[0], parts[1], parts[2]
                            );
                            let _ = sock.send_to(&data, subnet);
                        }
                    }
                    thread::sleep(Duration::from_secs(2));
                }
            })
            .ok();
    }
}
