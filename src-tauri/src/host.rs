use crate::protocol::{
    clean_device_id, derive_mesh_credentials, generate_device_id, generate_passcode,
    is_fake_ip, is_usable_public_ip, sanitize_bootstrap_peers, verify_handshake,
    DEFAULT_BOOTSTRAP_PEERS,
};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, SignatureScheme};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tauri::{AppHandle, Emitter, Manager};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::process::{Child, Command};
use tokio::sync::Mutex;
use tokio_rustls::TlsConnector;

pub const HANDSHAKE_PORT: u16 = 48444;
pub const EASYTIER_LISTEN_PORT: u16 = 48445;
pub const MOONLIGHT_HTTPS_PORT: u16 = 48443;
pub const MOONLIGHT_HTTP_PORT: u16 = 48080;
pub const MOONLIGHT_WS_PORT: u16 = 48001;
pub const HOST_RPC_PORT: u16 = 15888;

fn local_hostname() -> String {
    std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .unwrap_or_else(|_| "HomeLook-PC".to_string())
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct StreamSettings {
    pub quality_preset: String,
    pub bitrate_mbps: u32,
    pub fps: u32,
    pub resolution: String,
    pub video_codec: String,
    pub chroma_444: bool,
    pub hdr: bool,
    pub gaming_mode: bool,
    pub mute_host_audio: bool,
    pub audio_source: String,
    pub video_enhancement: bool,
}

impl Default for StreamSettings {
    fn default() -> Self {
        Self {
            quality_preset: "auto".to_string(),
            bitrate_mbps: 25,
            fps: 60,
            resolution: "device".to_string(),
            video_codec: "auto".to_string(),
            chroma_444: true,
            hdr: false,
            gaming_mode: false,
            mute_host_audio: true,
            audio_source: "system".to_string(),
            video_enhancement: false,
        }
    }
}

impl StreamSettings {
    pub fn to_moonlight_json(&self) -> Map<String, Value> {
        let effective_mbps = match self.quality_preset.as_str() {
            "smooth" => 10,
            "hd" => 25,
            "original" => 50,
            "custom" => self.bitrate_mbps.clamp(5, 150),
            _ => 25,
        };
        let (res_mode, cw, ch) = match self.resolution.as_str() {
            "source" => ("source", 1920u32, 1080u32),
            "1080p" => ("custom", 1920u32, 1080u32),
            "1440p" => ("custom", 2560u32, 1440u32),
            "2160p" => ("custom", 3840u32, 2160u32),
            _ => ("device", 1920u32, 1080u32),
        };
        let codec = match self.video_codec.as_str() {
            "hevc" | "av1" | "h264" => self.video_codec.as_str(),
            _ => "auto",
        };
        let audio_src = if self.audio_source == "focused" {
            "focused"
        } else {
            "system"
        };
        let mut map = Map::new();
        map.insert("stream_bitrate".to_string(), json!(effective_mbps * 1000));
        map.insert(
            "stream_bitrate_auto".to_string(),
            json!(self.quality_preset == "auto"),
        );
        map.insert("stream_fps".to_string(), json!(self.fps));
        map.insert("stream_resolution".to_string(), json!(res_mode));
        map.insert("stream_custom_width".to_string(), json!(cw));
        map.insert("stream_custom_height".to_string(), json!(ch));
        map.insert("stream_height".to_string(), json!(ch));
        map.insert("video_codec".to_string(), json!(codec));
        map.insert("chroma_444_enabled".to_string(), json!(self.chroma_444));
        map.insert("hdr_enabled".to_string(), json!(self.hdr));
        map.insert("gaming_mode".to_string(), json!(self.gaming_mode));
        map.insert("mute_host_audio".to_string(), json!(self.mute_host_audio));
        map.insert("audio_source".to_string(), json!(audio_src));
        map.insert(
            "video_enhancement".to_string(),
            json!(if self.video_enhancement { "on" } else { "off" }),
        );
        map.insert("video_enhancement_algo".to_string(), json!("auto"));
        map
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecentPeer {
    pub device_id: String,
    pub passcode: String,
    pub hostname: String,
    #[serde(default)]
    pub os: String,
    pub last_used: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct PersistedConfig {
    pub device_id: String,
    pub passcode: String,
    pub host_enabled: bool,
    pub bootstrap_peers: Vec<String>,
    pub recent_peers: Vec<RecentPeer>,
    pub stream_settings: StreamSettings,
}

impl Default for PersistedConfig {
    fn default() -> Self {
        Self {
            device_id: generate_device_id(),
            passcode: generate_passcode(),
            host_enabled: true,
            bootstrap_peers: DEFAULT_BOOTSTRAP_PEERS.iter().map(|s| s.to_string()).collect(),
            recent_peers: Vec::new(),
            stream_settings: StreamSettings::default(),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct UiState {
    pub hostname: String,
    pub os: String,
    pub device_id: String,
    pub passcode: String,
    pub host_enabled: bool,
    pub host_status: String,
    pub tun_mode: String,
    pub host_ip: String,
    pub p2p_active: bool,
    pub relay_online: bool,
    pub access_pin: String,
    pub web_url: String,
    pub bootstrap_peers: Vec<String>,
    pub recent_peers: Vec<RecentPeer>,
    pub stream_settings: StreamSettings,
    pub last_error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HandshakeResponse {
    pub hostname: String,
    pub os: String,
    pub https_port: u16,
    pub access_pin: String,
    pub cert_sha256: String,
}

pub struct HostManager {
    hostname: String,
    config: PersistedConfig,
    config_path: PathBuf,
    app_data_dir: PathBuf,
    easytier_child: Option<Child>,
    moonlight_child: Option<Child>,
    host_status: String,
    tun_mode: String,
    rpc_port: u16,
    p2p_active: bool,
    relay_online: bool,
    access_pin: String,
    web_url: String,
    cert_sha256: String,
    last_error: Option<String>,
    handshake_started: bool,
}

impl HostManager {
    pub fn load(app: &AppHandle) -> Arc<Mutex<Self>> {
        let base_dir = app
            .path()
            .app_config_dir()
            .unwrap_or_else(|_| dirs::config_dir().unwrap_or_else(|| PathBuf::from(".")).join("HomeLook"));
        let _ = std::fs::create_dir_all(&base_dir);
        let config_path = base_dir.join("state.json");

        let mut config: PersistedConfig = std::fs::read_to_string(&config_path)
            .ok()
            .and_then(|raw| serde_json::from_str(&raw).ok())
            .unwrap_or_default();

        if clean_device_id(&config.device_id).len() != 9 {
            config.device_id = generate_device_id();
        }
        if config.passcode.trim().len() < 4 {
            config.passcode = generate_passcode();
        }
        config.bootstrap_peers = sanitize_bootstrap_peers(config.bootstrap_peers.clone());

        let mgr = Self {
            hostname: local_hostname(),
            config,
            config_path,
            app_data_dir: base_dir,
            easytier_child: None,
            moonlight_child: None,
            host_status: "stopped".to_string(),
            tun_mode: "tun".to_string(),
            rpc_port: HOST_RPC_PORT,
            p2p_active: false,
            relay_online: false,
            access_pin: String::new(),
            web_url: String::new(),
            cert_sha256: String::new(),
            last_error: None,
            handshake_started: false,
        };
        mgr.save_sync();
        Arc::new(Mutex::new(mgr))
    }

    fn save_sync(&self) {
        if let Ok(json) = serde_json::to_string_pretty(&self.config) {
            let _ = std::fs::write(&self.config_path, json);
        }
    }

    pub fn ui_state(&self) -> UiState {
        let host_ip = derive_mesh_credentials(&self.config.device_id, &self.config.passcode)
            .map(|c| c.host_ip)
            .unwrap_or_else(|_| "--".to_string());
        UiState {
            hostname: self.hostname.clone(),
            os: std::env::consts::OS.to_string(),
            device_id: self.config.device_id.clone(),
            passcode: self.config.passcode.clone(),
            host_enabled: self.config.host_enabled,
            host_status: self.host_status.clone(),
            tun_mode: self.tun_mode.clone(),
            host_ip,
            p2p_active: self.p2p_active,
            relay_online: self.relay_online,
            access_pin: self.access_pin.clone(),
            web_url: self.web_url.clone(),
            bootstrap_peers: self.config.bootstrap_peers.clone(),
            recent_peers: self.config.recent_peers.clone(),
            stream_settings: self.config.stream_settings.clone(),
            last_error: self.last_error.clone(),
        }
    }

    pub fn record_recent_peer(&mut self, device_id: &str, passcode: &str, hostname: &str, os: &str) {
        let clean = clean_device_id(device_id);
        let now = unix_now();
        self.config.recent_peers.retain(|p| p.device_id != clean);
        self.config.recent_peers.insert(
            0,
            RecentPeer {
                device_id: clean,
                passcode: passcode.to_uppercase(),
                hostname: hostname.to_string(),
                os: os.to_string(),
                last_used: now,
            },
        );
        self.config.recent_peers.truncate(12);
        self.save_sync();
    }

    pub fn remove_recent_peer(&mut self, device_id: &str) {
        let clean = clean_device_id(device_id);
        self.config.recent_peers.retain(|p| p.device_id != clean);
        self.save_sync();
    }

    pub fn set_bootstrap_peers(&mut self, peers: Vec<String>) {
        self.config.bootstrap_peers = sanitize_bootstrap_peers(peers);
        self.save_sync();
    }

    pub fn rotate_passcode(&mut self) -> String {
        self.config.passcode = generate_passcode();
        self.save_sync();
        self.config.passcode.clone()
    }

    pub fn set_custom_passcode(&mut self, raw: &str) -> Result<String, String> {
        let cleaned = normalize_custom_passcode(raw)?;
        self.config.passcode = cleaned.clone();
        self.save_sync();
        Ok(cleaned)
    }

    pub fn set_stream_settings(&mut self, settings: StreamSettings) {
        self.config.stream_settings = settings;
        self.save_sync();
        self.sync_moonlight_config_file();
    }

    pub fn sync_moonlight_config_file(&self) {
        let mw_dir = self.app_data_dir.join("moonlightweb");
        let _ = std::fs::create_dir_all(&mw_dir);
        let mw_cfg = mw_dir.join("settings.json");
        prepare_moonlightweb_config(&mw_cfg, &self.config.stream_settings);
    }

    pub fn set_enabled_flag(&mut self, enabled: bool) {
        self.config.host_enabled = enabled;
        self.save_sync();
    }

    pub fn config_snapshot(&self) -> PersistedConfig {
        self.config.clone()
    }

    pub fn stop_moonlight_only_sync(&mut self) {
        if let Some(mut c) = self.moonlight_child.take() {
            let _ = c.start_kill();
        }
    }

    pub fn stop_children_sync(&mut self) {
        if let Some(mut c) = self.easytier_child.take() {
            let _ = c.start_kill();
        }
        if let Some(mut c) = self.moonlight_child.take() {
            let _ = c.start_kill();
        }
        self.host_status = "stopped".to_string();
        self.p2p_active = false;
        self.relay_online = false;
        self.web_url.clear();
    }
}

pub fn normalize_custom_passcode(raw: &str) -> Result<String, String> {
    let cleaned: String = raw
        .trim()
        .to_uppercase()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect();
    if !(4..=8).contains(&cleaned.len()) {
        return Err("验证码需为 4-8 位字母或数字".to_string());
    }
    Ok(cleaned)
}

pub fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub fn configure_hidden_command(cmd: &mut Command) {
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    for key in [
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "ALL_PROXY",
        "http_proxy",
        "https_proxy",
        "all_proxy",
    ] {
        cmd.env_remove(key);
    }
    cmd.env("NO_PROXY", "*").env("no_proxy", "*");
}

pub fn build_direct_http_client(timeout: Duration) -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .no_proxy()
        .timeout(timeout)
        .build()
        .map_err(|e| e.to_string())
}

fn pick_rpc_port(preferred: u16) -> u16 {
    if std::net::TcpListener::bind(("127.0.0.1", preferred)).is_ok() {
        preferred
    } else if let Ok(l) = std::net::TcpListener::bind(("127.0.0.1", 0)) {
        l.local_addr().map(|a| a.port()).unwrap_or(preferred)
    } else {
        preferred
    }
}

pub async fn is_process_elevated() -> bool {
    #[cfg(windows)]
    {
        let mut cmd = Command::new("fltMC.exe");
        configure_hidden_command(&mut cmd);
        cmd.output()
            .await
            .map(|o| o.status.success())
            .unwrap_or(false)
    }
    #[cfg(not(windows))]
    {
        let mut cmd = Command::new("id");
        cmd.arg("-u");
        configure_hidden_command(&mut cmd);
        cmd.output()
            .await
            .ok()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim() == "0")
            .unwrap_or(false)
    }
}

async fn doh_resolve_ips(client: &reqwest::Client, host: &str) -> Option<Vec<IpAddr>> {
    let mut ips = Vec::new();
    let mut saw_response = false;

    for (qtype, expected_rr) in [("A", 1u64), ("AAAA", 28u64)] {
        for endpoint in ["https://223.5.5.5/resolve", "https://223.6.6.6/resolve"] {
            let url = format!("{endpoint}?name={host}&type={qtype}");
            let Ok(resp) = client.get(&url).send().await else {
                continue;
            };
            if !resp.status().is_success() {
                continue;
            }
            let Ok(val) = resp.json::<Value>().await else {
                continue;
            };
            saw_response = true;
            let status = val.get("Status").and_then(|s| s.as_u64()).unwrap_or(1);
            if status == 0 {
                if let Some(answers) = val.get("Answer").and_then(|a| a.as_array()) {
                    for ans in answers {
                        if ans.get("type").and_then(|t| t.as_u64()) != Some(expected_rr) {
                            continue;
                        }
                        if let Some(data) = ans.get("data").and_then(|d| d.as_str()) {
                            if let Ok(ip) = data.parse::<IpAddr>() {
                                if is_usable_public_ip(ip) && !ips.contains(&ip) {
                                    ips.push(ip);
                                }
                            }
                        }
                    }
                }
            }
            break;
        }
    }

    if saw_response {
        Some(ips)
    } else {
        None
    }
}

pub async fn resolve_bootstrap_peers_direct(peers: &[String]) -> Vec<String> {
    let doh_client = build_direct_http_client(Duration::from_millis(2500)).ok();
    let mut resolved = Vec::new();
    let mut seen = HashSet::new();

    let mut push_unique = |uri: String| {
        if seen.insert(uri.clone()) {
            resolved.push(uri);
        }
    };

    for raw in peers {
        let peer = raw.trim();
        if peer.is_empty() {
            continue;
        }
        let Ok(parsed) = url::Url::parse(peer) else {
            push_unique(peer.to_string());
            continue;
        };
        let scheme = parsed.scheme().to_ascii_lowercase();
        let Some(host_str) = parsed.host_str() else {
            push_unique(peer.to_string());
            continue;
        };
        let raw_socket_scheme = matches!(scheme.as_str(), "tcp" | "udp" | "quic" | "wg" | "faketcp");
        if !raw_socket_scheme {
            push_unique(peer.to_string());
            continue;
        }
        let Some(port) = parsed.port() else {
            push_unique(peer.to_string());
            continue;
        };

        let clean_host = host_str.trim_matches(|c| c == '[' || c == ']');
        if let Ok(ip) = clean_host.parse::<IpAddr>() {
            if !is_fake_ip(ip) && !ip.is_unspecified() && !ip.is_loopback() {
                push_unique(peer.to_string());
            }
            continue;
        }

        let mut resolved_for_host = false;
        if let Some(ref client) = doh_client {
            if let Some(ips) = doh_resolve_ips(client, clean_host).await {
                let mut v4_count = 0usize;
                let mut v6_count = 0usize;
                for ip in ips {
                    match ip {
                        IpAddr::V4(v4) if v4_count < 2 => {
                            v4_count += 1;
                            push_unique(format!("{scheme}://{v4}:{port}"));
                        }
                        IpAddr::V6(v6) if v6_count < 1 => {
                            v6_count += 1;
                            push_unique(format!("{scheme}://[{v6}]:{port}"));
                        }
                        _ => {}
                    }
                }
                resolved_for_host = true;
            }
        }

        if !resolved_for_host {
            if let Ok(addrs) = tokio::net::lookup_host((clean_host, port)).await {
                for addr in addrs {
                    let ip = addr.ip();
                    if !is_fake_ip(ip) && !ip.is_unspecified() && !ip.is_loopback() {
                        match ip {
                            IpAddr::V4(v4) => push_unique(format!("{scheme}://{v4}:{port}")),
                            IpAddr::V6(v6) => push_unique(format!("{scheme}://[{v6}]:{port}")),
                        }
                        break;
                    }
                }
            }
        }
    }

    if resolved.is_empty() {
        peers.to_vec()
    } else {
        resolved
    }
}

pub fn prepare_moonlightweb_config(mw_cfg: &Path, stream_settings: &StreamSettings) {
    let mut map: Map<String, Value> = std::fs::read_to_string(mw_cfg)
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default();

    map.insert("http_port".to_string(), json!(MOONLIGHT_HTTP_PORT));
    map.insert("https_port".to_string(), json!(MOONLIGHT_HTTPS_PORT));
    map.insert("setup_completed".to_string(), json!(true));
    map.insert("native_host_enabled".to_string(), json!(true));

    // Strictly run MoonlightWeb as headless local core: disable public rendezvous, tray notices & telemetry
    map.insert("internet_access_enabled".to_string(), json!(false));
    map.insert("stream_notifications".to_string(), json!(false));
    map.insert("session_metrics_enabled".to_string(), json!(false));
    map.insert("update_relay_enabled".to_string(), json!(false));
    map.insert("ice_tcp_passive".to_string(), json!(true));
    map.remove("public_ip");

    for (k, v) in stream_settings.to_moonlight_json() {
        map.insert(k, v);
    }

    if let Ok(pretty) = serde_json::to_string_pretty(&Value::Object(map)) {
        let _ = std::fs::write(mw_cfg, pretty);
    }
}

fn spawn_moonlight_process(mw_bin: &Path, mw_cfg: &Path, mw_log: &Path) -> Result<Child, String> {
    let mut cmd = Command::new(mw_bin);
    configure_hidden_command(&mut cmd);
    // MW_SERVICE=1 suppresses MoonlightWeb's own TrayManager, desktop shortcuts & browser auto-open
    // while keeping native capture/encode active in the current desktop session.
    cmd.env("MW_SERVICE", "1");
    cmd.args([
        "--autostart",
        "--https-port",
        &MOONLIGHT_HTTPS_PORT.to_string(),
        "--http-port",
        &MOONLIGHT_HTTP_PORT.to_string(),
        "--ws-port",
        &MOONLIGHT_WS_PORT.to_string(),
    ])
    .arg("--config")
    .arg(mw_cfg)
    .arg("--log")
    .arg(mw_log);

    cmd.spawn().map_err(|e| format!("启动 MoonlightWeb 失败: {e}"))
}

fn build_local_mw_https_client() -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .no_proxy()
        .danger_accept_invalid_certs(true)
        .timeout(Duration::from_secs(4))
        .build()
        .map_err(|e| e.to_string())
}

async fn mw_admin_post(
    client: &reqwest::Client,
    url: &str,
    admin_token: Option<&str>,
    body: Value,
) -> Option<Value> {
    let mut req = client.post(url).json(&body);
    if let Some(tok) = admin_token {
        req = req.header("X-MW-Admin-Key", tok);
    }
    let resp = req.send().await.ok()?;
    if !resp.status().is_success() {
        return None;
    }
    resp.json::<Value>().await.ok()
}

async fn mw_admin_delete(client: &reqwest::Client, url: &str, admin_token: Option<&str>) {
    let mut req = client.delete(url);
    if let Some(tok) = admin_token {
        req = req.header("X-MW-Admin-Key", tok);
    }
    let _ = req.send().await;
}

fn is_valid_6_digit_pin(s: &str) -> bool {
    s.len() == 6 && s.chars().all(|c| c.is_ascii_digit())
}

pub async fn sync_moonlightweb_local_core(
    https_port: u16,
    stream_settings: Option<&StreamSettings>,
) -> (Option<String>, bool) {
    let Ok(client) = build_local_mw_https_client() else {
        return (None, true);
    };
    let base = format!("https://127.0.0.1:{https_port}");

    let admin_token = match client.get(format!("{base}/api/admin/token")).send().await {
        Ok(r) if r.status().is_success() => r
            .json::<Value>()
            .await
            .ok()
            .and_then(|v| v.get("token").and_then(|t| t.as_str()).map(str::to_string))
            .filter(|s| !s.is_empty()),
        _ => None,
    };

    if let Ok(resp) = client.get(format!("{base}/api/setup/status")).send().await {
        if let Ok(setup) = resp.json::<Value>().await {
            if setup.get("setup_completed").and_then(|v| v.as_bool()) == Some(false) {
                let _ = mw_admin_post(
                    &client,
                    &format!("{base}/api/setup/apply"),
                    admin_token.as_deref(),
                    json!({"internet_access": false, "autostart": false}),
                )
                .await;
            }
        }
    }

    if let Some(ss) = stream_settings {
        let _ = mw_admin_post(
            &client,
            &format!("{base}/api/settings/streaming"),
            admin_token.as_deref(),
            Value::Object(ss.to_moonlight_json()),
        )
        .await;
        let _ = mw_admin_post(
            &client,
            &format!("{base}/api/admin/settings"),
            admin_token.as_deref(),
            json!({"stream_notifications": false}),
        )
        .await;
    }

    // Purge stale Sunshine/GameStream entries and detect whether moonlightweb-native-host is alive.
    let mut native_host_healthy = true;
    if let Ok(resp) = client.get(format!("{base}/api/hosts")).send().await {
        if resp.status().is_success() {
            if let Ok(val) = resp.json::<Value>().await {
                let hosts = val
                    .get("hosts")
                    .and_then(|v| v.as_array())
                    .cloned()
                    .unwrap_or_default();
                let mut has_native = false;
                for h in &hosts {
                    let uuid = h.get("uuid").and_then(|v| v.as_str()).unwrap_or("");
                    let backend = h.get("backendType").and_then(|v| v.as_str()).unwrap_or("");
                    if uuid == "moonlightweb-native-host" || backend == "native" {
                        has_native = true;
                    } else if !uuid.is_empty() {
                        mw_admin_delete(
                            &client,
                            &format!("{base}/api/hosts/{uuid}"),
                            admin_token.as_deref(),
                        )
                        .await;
                    }
                }
                if !has_native {
                    if let Ok(nresp) = client.get(format!("{base}/api/native/status")).send().await {
                        if let Ok(nval) = nresp.json::<Value>().await {
                            if nval.get("enabled").and_then(|v| v.as_bool()) != Some(false) {
                                native_host_healthy = false;
                            }
                        }
                    }
                }
            }
        }
    }

    let mut access_pin: Option<String> = None;
    if let Ok(resp) = client.get(format!("{base}/api/auth/status")).send().await {
        if let Ok(auth) = resp.json::<Value>().await {
            let cur_pin = auth
                .get("pin")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .unwrap_or("");
            let consumed = auth
                .get("pin_consumed")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            if is_valid_6_digit_pin(cur_pin) && !consumed {
                access_pin = Some(cur_pin.to_string());
            } else {
                if let Some(gen_val) = mw_admin_post(
                    &client,
                    &format!("{base}/api/admin/pin/generate"),
                    admin_token.as_deref(),
                    json!({}),
                )
                .await
                {
                    if let Some(p) = gen_val
                        .get("pin")
                        .and_then(|v| v.as_str())
                        .map(str::trim)
                        .filter(|p| is_valid_6_digit_pin(p))
                    {
                        access_pin = Some(p.to_string());
                    }
                }
                if access_pin.is_none() {
                    if let Ok(r2) = client.get(format!("{base}/api/auth/status")).send().await {
                        if let Ok(a2) = r2.json::<Value>().await {
                            access_pin = a2
                                .get("pin")
                                .and_then(|v| v.as_str())
                                .map(str::trim)
                                .filter(|p| is_valid_6_digit_pin(p))
                                .map(str::to_string);
                        }
                    }
                }
            }
        }
    }

    (access_pin, native_host_healthy)
}

fn resource_candidates(app: &AppHandle, rel: &str) -> Vec<PathBuf> {
    let mut list = Vec::new();
    if let Ok(dir) = app.path().resource_dir() {
        list.push(dir.join("resources").join(rel));
        list.push(dir.join(rel));
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(parent) = exe.parent() {
            list.push(parent.join("resources").join(rel));
            list.push(parent.join(rel));
        }
    }
    list
}

pub fn find_easytier_core(app: &AppHandle) -> Option<PathBuf> {
    let bin_name = if cfg!(windows) {
        "easytier-core.exe"
    } else {
        "easytier-core"
    };
    for p in resource_candidates(app, &format!("bin/easytier/{bin_name}")) {
        if p.is_file() {
            return Some(p);
        }
    }
    which_in_path(bin_name)
}

pub fn find_easytier_cli(app: &AppHandle) -> Option<PathBuf> {
    let bin_name = if cfg!(windows) {
        "easytier-cli.exe"
    } else {
        "easytier-cli"
    };
    for p in resource_candidates(app, &format!("bin/easytier/{bin_name}")) {
        if p.is_file() {
            return Some(p);
        }
    }
    which_in_path(bin_name)
}

pub fn find_moonlightweb(app: &AppHandle) -> Option<PathBuf> {
    #[cfg(windows)]
    {
        for p in resource_candidates(app, "bin/moonlightweb/MoonlightWeb.exe") {
            if p.is_file() {
                return Some(p);
            }
        }
        if let Ok(pf) = std::env::var("ProgramFiles") {
            let p = PathBuf::from(pf).join("MoonlightWeb").join("MoonlightWeb.exe");
            if p.is_file() {
                return Some(p);
            }
        }
        if let Ok(local) = std::env::var("LOCALAPPDATA") {
            let p = PathBuf::from(local)
                .join("Programs")
                .join("MoonlightWeb")
                .join("MoonlightWeb.exe");
            if p.is_file() {
                return Some(p);
            }
        }
        which_in_path("MoonlightWeb.exe")
    }
    #[cfg(target_os = "macos")]
    {
        for p in resource_candidates(app, "bin/moonlightweb/MoonlightWeb.app/Contents/MacOS/MoonlightWeb") {
            if p.is_file() {
                return Some(p);
            }
        }
        let sys = PathBuf::from("/Applications/MoonlightWeb.app/Contents/MacOS/MoonlightWeb");
        if sys.is_file() {
            return Some(sys);
        }
        which_in_path("moonlightweb")
    }
    #[cfg(all(not(windows), not(target_os = "macos")))]
    {
        for p in resource_candidates(app, "bin/moonlightweb/moonlightweb") {
            if p.is_file() {
                return Some(p);
            }
        }
        which_in_path("moonlightweb")
    }
}

fn which_in_path(name: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

pub async fn start_or_restart_host(app: &AppHandle, state: &Arc<Mutex<HostManager>>) {
    let (enabled, cfg, app_data_dir, need_handshake) = {
        let mut mgr = state.lock().await;
        mgr.stop_children_sync();
        if !mgr.config.host_enabled {
            let ui = mgr.ui_state();
            let _ = app.emit("homelook://state", ui);
            return;
        }
        mgr.host_status = "starting".to_string();
        mgr.last_error = None;
        let need_hs = !mgr.handshake_started;
        mgr.handshake_started = true;
        let ui = mgr.ui_state();
        let _ = app.emit("homelook://state", ui);
        (
            mgr.config.host_enabled,
            mgr.config.clone(),
            mgr.app_data_dir.clone(),
            need_hs,
        )
    };

    if !enabled {
        return;
    }

    if need_handshake {
        let app_clone = app.clone();
        let state_clone = Arc::clone(state);
        tokio::spawn(async move {
            run_handshake_server(app_clone, state_clone).await;
        });
    }

    let creds = match derive_mesh_credentials(&cfg.device_id, &cfg.passcode) {
        Ok(c) => c,
        Err(e) => {
            let mut mgr = state.lock().await;
            mgr.host_status = "error".to_string();
            mgr.last_error = Some(e);
            let _ = app.emit("homelook://state", mgr.ui_state());
            return;
        }
    };

    // 1. Start MoonlightWeb (headless core only: MW_SERVICE=1 suppresses upstream tray/shortcuts/browser)
    let mw_dir = app_data_dir.join("moonlightweb");
    let _ = std::fs::create_dir_all(&mw_dir);
    let mw_cfg = mw_dir.join("settings.json");
    let mw_log = mw_dir.join("server.log");
    prepare_moonlightweb_config(&mw_cfg, &cfg.stream_settings);

    let mut mw_ok = false;
    if let Some(mw_bin) = find_moonlightweb(app) {
        match spawn_moonlight_process(&mw_bin, &mw_cfg, &mw_log) {
            Ok(child) => {
                let mut mgr = state.lock().await;
                mgr.moonlight_child = Some(child);
                mw_ok = true;
            }
            Err(e) => {
                let mut mgr = state.lock().await;
                mgr.last_error = Some(e);
            }
        }
    } else {
        let mut mgr = state.lock().await;
        mgr.last_error = Some("未找到 MoonlightWeb 核心程序".to_string());
    }

    // 2. Resolve bootstrap peers via Direct DoH (bypassing Fake-IP DNS) and start EasyTier Host
    let resolved_peers = resolve_bootstrap_peers_direct(&cfg.bootstrap_peers).await;
    let elevated = is_process_elevated().await;
    let rpc_port = pick_rpc_port(HOST_RPC_PORT);
    let mut et_mode = if elevated { "tun" } else { "no-tun" }.to_string();
    let mut et_child_opt = None;

    if let Some(et_bin) = find_easytier_core(app) {
        if elevated {
            match spawn_easytier_host(
                &et_bin,
                rpc_port,
                &creds.host_ip,
                &creds.network_name,
                &creds.network_secret,
                &resolved_peers,
                false,
            )
            .await
            {
                Ok(child) => et_child_opt = Some(child),
                Err(_) => {
                    et_mode = "no-tun".to_string();
                    match spawn_easytier_host(
                        &et_bin,
                        rpc_port,
                        &creds.host_ip,
                        &creds.network_name,
                        &creds.network_secret,
                        &resolved_peers,
                        true,
                    )
                    .await
                    {
                        Ok(child) => et_child_opt = Some(child),
                        Err(e) => {
                            let mut mgr = state.lock().await;
                            mgr.last_error = Some(format!("启动 EasyTier 失败: {e}"));
                        }
                    }
                }
            }
        } else {
            match spawn_easytier_host(
                &et_bin,
                rpc_port,
                &creds.host_ip,
                &creds.network_name,
                &creds.network_secret,
                &resolved_peers,
                true,
            )
            .await
            {
                Ok(child) => et_child_opt = Some(child),
                Err(e) => {
                    let mut mgr = state.lock().await;
                    mgr.last_error = Some(format!("启动 EasyTier 失败: {e}"));
                }
            }
        }
    } else {
        let mut mgr = state.lock().await;
        mgr.last_error = Some("未找到 EasyTier 核心程序".to_string());
    }

    if et_child_opt.is_some() {
        let mut mgr = state.lock().await;
        mgr.easytier_child = et_child_opt;
        mgr.tun_mode = et_mode;
        mgr.rpc_port = rpc_port;
    }

    // 3. Probe MoonlightWeb TLS cert SHA-256, sync settings & active PIN, purge stale hosts
    if mw_ok {
        for _ in 0..12 {
            if let Ok(fp) = probe_local_cert_sha256(MOONLIGHT_HTTPS_PORT).await {
                let mut mgr = state.lock().await;
                mgr.cert_sha256 = fp;
                break;
            }
            tokio::time::sleep(Duration::from_millis(400)).await;
        }
        let (pin_opt, _) =
            sync_moonlightweb_local_core(MOONLIGHT_HTTPS_PORT, Some(&cfg.stream_settings)).await;
        if let Some(pin) = pin_opt {
            state.lock().await.access_pin = pin;
        } else if let Some(mw_bin) = find_moonlightweb(app) {
            if let Some(pin) = query_moonlightweb_pin(&mw_bin, &mw_cfg).await {
                state.lock().await.access_pin = pin;
            }
        }
    }

    let mut mgr = state.lock().await;
    if mgr.easytier_child.is_some() {
        mgr.host_status = "ready".to_string();
    } else {
        mgr.host_status = "error".to_string();
    }
    let _ = app.emit("homelook://state", mgr.ui_state());
}

pub async fn bounce_moonlight_only(app: &AppHandle, state: &Arc<Mutex<HostManager>>) {
    let (enabled, app_data_dir, stream_settings) = {
        let mut mgr = state.lock().await;
        if !mgr.config.host_enabled {
            return;
        }
        mgr.stop_moonlight_only_sync();
        mgr.cert_sha256.clear();
        (
            mgr.config.host_enabled,
            mgr.app_data_dir.clone(),
            mgr.config.stream_settings.clone(),
        )
    };
    if !enabled {
        return;
    }

    tokio::time::sleep(Duration::from_millis(200)).await;

    let mw_dir = app_data_dir.join("moonlightweb");
    let _ = std::fs::create_dir_all(&mw_dir);
    let mw_cfg = mw_dir.join("settings.json");
    let mw_log = mw_dir.join("server.log");
    prepare_moonlightweb_config(&mw_cfg, &stream_settings);

    let Some(mw_bin) = find_moonlightweb(app) else {
        return;
    };
    match spawn_moonlight_process(&mw_bin, &mw_cfg, &mw_log) {
        Ok(child) => {
            state.lock().await.moonlight_child = Some(child);
        }
        Err(e) => {
            state.lock().await.last_error = Some(e);
            return;
        }
    }

    for _ in 0..10 {
        if let Ok(fp) = probe_local_cert_sha256(MOONLIGHT_HTTPS_PORT).await {
            state.lock().await.cert_sha256 = fp;
            break;
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
    let (pin_opt, _) =
        sync_moonlightweb_local_core(MOONLIGHT_HTTPS_PORT, Some(&stream_settings)).await;
    if let Some(pin) = pin_opt {
        state.lock().await.access_pin = pin;
    } else if let Some(pin) = query_moonlightweb_pin(&mw_bin, &mw_cfg).await {
        state.lock().await.access_pin = pin;
    }
}

fn pick_easytier_listen_port() -> u16 {
    let v4_tcp = std::net::TcpListener::bind(("0.0.0.0", EASYTIER_LISTEN_PORT)).is_ok();
    let v4_udp = std::net::UdpSocket::bind(("0.0.0.0", EASYTIER_LISTEN_PORT)).is_ok();
    let v6_tcp = std::net::TcpListener::bind(("::", EASYTIER_LISTEN_PORT)).is_ok();
    let v6_udp = std::net::UdpSocket::bind(("::", EASYTIER_LISTEN_PORT)).is_ok();
    if v4_tcp && v4_udp && v6_tcp && v6_udp {
        EASYTIER_LISTEN_PORT
    } else {
        0
    }
}

async fn spawn_easytier_host(
    et_bin: &Path,
    rpc_port: u16,
    host_ip: &str,
    network_name: &str,
    network_secret: &str,
    bootstrap_peers: &[String],
    no_tun: bool,
) -> Result<Child, String> {
    let mut cmd = Command::new(et_bin);
    configure_hidden_command(&mut cmd);
    let cidr_ip = format!("{host_ip}/24");
    let rpc_addr = format!("127.0.0.1:{rpc_port}");
    let listen_port = pick_easytier_listen_port();
    let l_v4_tcp = format!("tcp://0.0.0.0:{listen_port}");
    let l_v4_udp = format!("udp://0.0.0.0:{listen_port}");
    let l_v6_tcp = format!("tcp://[::]:{listen_port}");
    let l_v6_udp = format!("udp://[::]:{listen_port}");
    cmd.args([
        "--instance-name",
        "homelook-host",
        "--rpc-portal",
        &rpc_addr,
        "-i",
        &cidr_ip,
        "--network-name",
        network_name,
        "--network-secret",
        network_secret,
        "--latency-first",
        "--multi-thread",
        "--enable-kcp-proxy",
        "--bind-device",
        "true",
        "-l",
        &l_v4_tcp,
        "-l",
        &l_v4_udp,
        "-l",
        &l_v6_tcp,
        "-l",
        &l_v6_udp,
    ]);
    for peer in bootstrap_peers {
        cmd.arg("-p").arg(peer);
    }
    if no_tun {
        // User-space smoltcp handles inbound virtual IP traffic natively without host port-forwarding
        cmd.args(["--no-tun", "--use-smoltcp"]);
    }
    let mut child = cmd.spawn().map_err(|e| e.to_string())?;
    for _ in 0..8 {
        tokio::time::sleep(Duration::from_millis(250)).await;
        if let Ok(Some(status)) = child.try_wait() {
            return Err(format!("easytier-core exited early with {status}"));
        }
    }
    Ok(child)
}

async fn query_moonlightweb_pin(mw_bin: &Path, mw_cfg: &Path) -> Option<String> {
    for flag in ["--status", "--new-pin"] {
        let mut cmd = Command::new(mw_bin);
        configure_hidden_command(&mut cmd);
        cmd.args(["--https-port", &MOONLIGHT_HTTPS_PORT.to_string()])
            .arg("--config")
            .arg(mw_cfg)
            .arg(flag);
        if let Ok(out) = cmd.output().await {
            let text = format!(
                "{}\n{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            if let Some(pin) = extract_6_digit_pin(&text) {
                return Some(pin);
            }
        }
    }
    None
}

fn extract_6_digit_pin(text: &str) -> Option<String> {
    for line in text.lines() {
        let lower = line.to_ascii_lowercase();
        if lower.contains("pin") || line.chars().all(|c| c.is_ascii_digit() || c.is_whitespace()) {
            let digits: String = line.chars().filter(|c| c.is_ascii_digit()).collect();
            if digits.len() == 6 {
                return Some(digits);
            }
            for tok in line.split(|c: char| !c.is_ascii_digit()) {
                if tok.len() == 6 {
                    return Some(tok.to_string());
                }
            }
        }
    }
    None
}

#[derive(Debug)]
struct CaptureVerifier {
    captured: Arc<std::sync::Mutex<Option<String>>>,
}

impl ServerCertVerifier for CaptureVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let mut hasher = Sha256::new();
        hasher.update(end_entity.as_ref());
        let fp = hex::encode(hasher.finalize());
        if let Ok(mut guard) = self.captured.lock() {
            *guard = Some(fp);
        }
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &crate::protocol::crypto_provider().signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &crate::protocol::crypto_provider().signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        crate::protocol::crypto_provider()
            .signature_verification_algorithms
            .supported_schemes()
    }
}

pub async fn probe_local_cert_sha256(port: u16) -> Result<String, String> {
    let captured = Arc::new(std::sync::Mutex::new(None));
    let verifier = Arc::new(CaptureVerifier {
        captured: Arc::clone(&captured),
    });
    let tls_cfg = rustls::ClientConfig::builder()
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_no_client_auth();
    let connector = TlsConnector::from(Arc::new(tls_cfg));
    let stream = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .map_err(|e| e.to_string())?;
    let name = ServerName::try_from("localhost").map_err(|e| e.to_string())?;
    let _ = connector
        .connect(name, stream)
        .await
        .map_err(|e| e.to_string())?;
    let fp = captured
        .lock()
        .ok()
        .and_then(|g| g.clone())
        .ok_or_else(|| "no certificate observed".to_string())?;
    Ok(fp)
}

pub fn spawn_monitor_loop(app: AppHandle, state: Arc<Mutex<HostManager>>) {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(5));
        let mut restart_cooldown: u8 = 0;
        let mut mw_bounce_cooldown: u8 = 0;
        loop {
            interval.tick().await;
            if restart_cooldown > 0 {
                restart_cooldown -= 1;
            }
            if mw_bounce_cooldown > 0 {
                mw_bounce_cooldown -= 1;
            }

            let (enabled, rpc_port, subnet_dot, dead_et, dead_mw) = {
                let mut mgr = state.lock().await;
                let dead = if mgr.config.host_enabled {
                    match mgr.easytier_child.as_mut() {
                        Some(child) => matches!(child.try_wait(), Ok(Some(_)) | Err(_)),
                        None => true,
                    }
                } else {
                    false
                };
                let mw_dead = if mgr.config.host_enabled {
                    match mgr.moonlight_child.as_mut() {
                        Some(child) => matches!(child.try_wait(), Ok(Some(_)) | Err(_)),
                        None => true,
                    }
                } else {
                    false
                };
                let prefix = derive_mesh_credentials(&mgr.config.device_id, &mgr.config.passcode)
                    .map(|c| format!("{}.", c.subnet_prefix))
                    .unwrap_or_default();
                (mgr.config.host_enabled, mgr.rpc_port, prefix, dead, mw_dead)
            };

            if enabled && dead_et && restart_cooldown == 0 {
                restart_cooldown = 3;
                start_or_restart_host(&app, &state).await;
                continue;
            }

            if enabled && dead_mw && mw_bounce_cooldown == 0 {
                mw_bounce_cooldown = 4;
                bounce_moonlight_only(&app, &state).await;
                let ui = state.lock().await.ui_state();
                let _ = app.emit("homelook://state", ui);
                continue;
            }

            let mut changed = false;
            let mut p2p = false;
            let mut relay_online = false;
            if enabled {
                if let Some(cli) = find_easytier_cli(&app) {
                    let mut cmd = Command::new(cli);
                    configure_hidden_command(&mut cmd);
                    cmd.args(["--rpc-portal", &format!("127.0.0.1:{rpc_port}"), "peer"]);
                    if let Ok(out) = tokio::time::timeout(Duration::from_secs(2), cmd.output()).await {
                        if let Ok(res) = out {
                            let txt = String::from_utf8_lossy(&res.stdout).to_ascii_lowercase();
                            for line in txt.lines() {
                                let has_tunnel = line.contains("p2p") || line.contains("relay");
                                if !has_tunnel {
                                    continue;
                                }
                                relay_online = true;
                                if !subnet_dot.is_empty()
                                    && line.contains(&subnet_dot)
                                    && !line.contains("local")
                                    && line.contains("p2p")
                                {
                                    p2p = true;
                                }
                            }
                        }
                    }
                }
            }
            let (mw_pin_opt, native_healthy) = if enabled {
                sync_moonlightweb_local_core(MOONLIGHT_HTTPS_PORT, None).await
            } else {
                (None, true)
            };

            if enabled && !native_healthy && mw_bounce_cooldown == 0 {
                mw_bounce_cooldown = 4;
                bounce_moonlight_only(&app, &state).await;
                let ui = state.lock().await.ui_state();
                let _ = app.emit("homelook://state", ui);
                continue;
            }

            {
                let mut mgr = state.lock().await;
                if mgr.p2p_active != p2p {
                    mgr.p2p_active = p2p;
                    changed = true;
                }
                if mgr.relay_online != relay_online {
                    mgr.relay_online = relay_online;
                    changed = true;
                }
                if let Some(pin) = mw_pin_opt {
                    if mgr.access_pin != pin {
                        mgr.access_pin = pin;
                        changed = true;
                    }
                }
                if mgr.cert_sha256.is_empty() && mgr.moonlight_child.is_some() {
                    drop(mgr);
                    if let Ok(fp) = probe_local_cert_sha256(MOONLIGHT_HTTPS_PORT).await {
                        let mut mgr2 = state.lock().await;
                        mgr2.cert_sha256 = fp;
                        changed = true;
                    }
                }
            }
            if changed {
                let ui = state.lock().await.ui_state();
                let _ = app.emit("homelook://state", ui);
            }
        }
    });
}

async fn run_handshake_server(app: AppHandle, state: Arc<Mutex<HostManager>>) {
    let Ok(listener) = TcpListener::bind(("0.0.0.0", HANDSHAKE_PORT)).await else {
        return;
    };
    let hostname = local_hostname();

    loop {
        let Ok((mut sock, _)) = listener.accept().await else {
            break;
        };
        let state_ref = Arc::clone(&state);
        let app_ref = app.clone();
        let host_label = hostname.clone();
        tokio::spawn(async move {
            let mut buf = [0u8; 2048];
            let Ok(n) = sock.read(&mut buf).await else {
                return;
            };
            let req = String::from_utf8_lossy(&buf[..n]);
            let first_line = req.lines().next().unwrap_or("");
            let path = first_line.split_whitespace().nth(1).unwrap_or("");
            if !path.starts_with("/api/handshake") {
                let _ = sock
                    .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                    .await;
                return;
            }

            let query = path.split_once('?').map(|(_, q)| q).unwrap_or("");
            let mut ts = None;
            let mut sig = None;
            for pair in query.split('&') {
                if let Some((k, v)) = pair.split_once('=') {
                    match k {
                        "ts" => ts = v.parse::<u64>().ok(),
                        "sig" => sig = Some(v),
                        _ => {}
                    }
                }
            }

            let (passcode, mut access_pin, mut cert_sha256) = {
                let mgr = state_ref.lock().await;
                (
                    mgr.config.passcode.clone(),
                    mgr.access_pin.clone(),
                    mgr.cert_sha256.clone(),
                )
            };

            let valid = match (ts, sig) {
                (Some(t), Some(s)) => verify_handshake(&passcode, t, s, unix_now()),
                _ => false,
            };

            if !valid {
                let _ = sock
                    .write_all(b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                    .await;
                return;
            }

            let (fresh_pin, native_healthy) =
                sync_moonlightweb_local_core(MOONLIGHT_HTTPS_PORT, None).await;
            if !native_healthy {
                bounce_moonlight_only(&app_ref, &state_ref).await;
                let mgr = state_ref.lock().await;
                access_pin = mgr.access_pin.clone();
                cert_sha256 = mgr.cert_sha256.clone();
            } else if let Some(pin) = fresh_pin {
                access_pin = pin.clone();
                state_ref.lock().await.access_pin = pin;
            }

            if cert_sha256.is_empty() {
                if let Ok(fp) = probe_local_cert_sha256(MOONLIGHT_HTTPS_PORT).await {
                    cert_sha256 = fp.clone();
                    state_ref.lock().await.cert_sha256 = fp;
                }
            }
            if !is_valid_6_digit_pin(&access_pin) {
                access_pin.clear();
            }
            if access_pin.is_empty() {
                if let Some(mw_bin) = find_moonlightweb(&app_ref) {
                    let mw_cfg = state_ref.lock().await.app_data_dir.join("moonlightweb").join("settings.json");
                    if let Some(pin) = query_moonlightweb_pin(&mw_bin, &mw_cfg).await {
                        access_pin = pin.clone();
                        state_ref.lock().await.access_pin = pin;
                    }
                }
            }

            let payload = HandshakeResponse {
                hostname: host_label,
                os: std::env::consts::OS.to_string(),
                https_port: MOONLIGHT_HTTPS_PORT,
                access_pin,
                cert_sha256,
            };
            let body = serde_json::to_string(&payload).unwrap_or_default();
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = sock.write_all(resp.as_bytes()).await;
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_stream_settings_to_moonlight_json() {
        let mut ss = StreamSettings::default();
        ss.quality_preset = "original".to_string();
        ss.fps = 120;
        ss.resolution = "1440p".to_string();
        ss.video_codec = "hevc".to_string();
        ss.video_enhancement = true;
        ss.audio_source = "focused".to_string();

        let map = ss.to_moonlight_json();
        assert_eq!(map.get("stream_bitrate"), Some(&json!(50000)));
        assert_eq!(map.get("stream_bitrate_auto"), Some(&json!(false)));
        assert_eq!(map.get("stream_fps"), Some(&json!(120)));
        assert_eq!(map.get("stream_resolution"), Some(&json!("custom")));
        assert_eq!(map.get("stream_custom_width"), Some(&json!(2560)));
        assert_eq!(map.get("stream_custom_height"), Some(&json!(1440)));
        assert_eq!(map.get("video_codec"), Some(&json!("hevc")));
        assert_eq!(map.get("video_enhancement"), Some(&json!("on")));
        assert_eq!(map.get("audio_source"), Some(&json!("focused")));
    }

    #[test]
    fn test_prepare_moonlightweb_config_disables_internet_and_notices() {
        let tmp_path = std::env::temp_dir().join(format!(
            "homelook-test-mw-{}.json",
            unix_now()
        ));
        let _ = std::fs::write(&tmp_path, r#"{"internet_access_enabled":true,"stream_notifications":true}"#);
        let ss = StreamSettings::default();
        prepare_moonlightweb_config(&tmp_path, &ss);
        let parsed: Value = serde_json::from_str(&std::fs::read_to_string(&tmp_path).unwrap()).unwrap();
        let _ = std::fs::remove_file(&tmp_path);

        assert_eq!(parsed.get("internet_access_enabled"), Some(&json!(false)));
        assert_eq!(parsed.get("stream_notifications"), Some(&json!(false)));
        assert_eq!(parsed.get("native_host_enabled"), Some(&json!(true)));
        assert_eq!(parsed.get("setup_completed"), Some(&json!(true)));
    }

    #[test]
    fn test_normalize_custom_passcode_validation() {
        assert_eq!(normalize_custom_passcode(" ab-12 ").unwrap(), "AB12");
        assert_eq!(normalize_custom_passcode("k9m4pq88").unwrap(), "K9M4PQ88");
        assert!(normalize_custom_passcode("123").is_err());
        assert!(normalize_custom_passcode("123456789").is_err());
    }
}
