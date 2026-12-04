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
pub const MOONLIGHT_HTTPS_PORT: u16 = 48443;
pub const MOONLIGHT_HTTP_PORT: u16 = 48080;
pub const MOONLIGHT_WS_PORT: u16 = 48001;
pub const HOST_RPC_PORT: u16 = 15888;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecentPeer {
    pub device_id: String,
    pub passcode: String,
    pub hostname: String,
    pub last_used: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PersistedConfig {
    pub device_id: String,
    pub passcode: String,
    pub host_enabled: bool,
    pub bootstrap_peers: Vec<String>,
    pub recent_peers: Vec<RecentPeer>,
}

impl Default for PersistedConfig {
    fn default() -> Self {
        Self {
            device_id: generate_device_id(),
            passcode: generate_passcode(),
            host_enabled: true,
            bootstrap_peers: DEFAULT_BOOTSTRAP_PEERS.iter().map(|s| s.to_string()).collect(),
            recent_peers: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct UiState {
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
            last_error: self.last_error.clone(),
        }
    }

    pub fn record_recent_peer(&mut self, device_id: &str, passcode: &str, hostname: &str) {
        let clean = clean_device_id(device_id);
        let now = unix_now();
        self.config.recent_peers.retain(|p| p.device_id != clean);
        self.config.recent_peers.insert(
            0,
            RecentPeer {
                device_id: clean,
                passcode: passcode.to_uppercase(),
                hostname: hostname.to_string(),
                last_used: now,
            },
        );
        self.config.recent_peers.truncate(5);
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

    pub fn set_enabled_flag(&mut self, enabled: bool) {
        self.config.host_enabled = enabled;
        self.save_sync();
    }

    pub fn config_snapshot(&self) -> PersistedConfig {
        self.config.clone()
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

async fn doh_resolve_ipv4(client: &reqwest::Client, host: &str) -> Option<Vec<IpAddr>> {
    for endpoint in ["https://223.5.5.5/resolve", "https://223.6.6.6/resolve"] {
        let url = format!("{endpoint}?name={host}&type=A");
        let Ok(resp) = client.get(&url).send().await else {
            continue;
        };
        if !resp.status().is_success() {
            continue;
        }
        let Ok(val) = resp.json::<Value>().await else {
            continue;
        };
        let status = val.get("Status").and_then(|s| s.as_u64()).unwrap_or(1);
        if status == 3 {
            // Authoritative NXDOMAIN; do not fall back to poisoned Fake-IP OS resolver
            return Some(Vec::new());
        }
        if status == 0 {
            let mut ips = Vec::new();
            if let Some(answers) = val.get("Answer").and_then(|a| a.as_array()) {
                for ans in answers {
                    if ans.get("type").and_then(|t| t.as_u64()) != Some(1) {
                        continue;
                    }
                    if let Some(data) = ans.get("data").and_then(|d| d.as_str()) {
                        if let Ok(ip) = data.parse::<IpAddr>() {
                            if is_usable_public_ip(ip) {
                                ips.push(ip);
                            }
                        }
                    }
                }
            }
            return Some(ips);
        }
    }
    None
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
            if let Some(ips) = doh_resolve_ipv4(client, clean_host).await {
                for ip in ips.into_iter().take(2) {
                    push_unique(format!("{scheme}://{ip}:{port}"));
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

fn prepare_moonlightweb_config(mw_cfg: &Path) {
    let mut map: Map<String, Value> = std::fs::read_to_string(mw_cfg)
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default();

    map.insert("http_port".to_string(), json!(MOONLIGHT_HTTP_PORT));
    map.insert("https_port".to_string(), json!(MOONLIGHT_HTTPS_PORT));
    map.insert("setup_completed".to_string(), json!(true));
    map.insert("native_host_enabled".to_string(), json!(true));

    if map
        .get("homelook_web_provisioned_v1")
        .and_then(|v| v.as_bool())
        != Some(true)
    {
        map.insert("internet_access_enabled".to_string(), json!(true));
        map.insert("homelook_web_provisioned_v1".to_string(), json!(true));
        map.remove("public_ip");
        if !map.contains_key("internet_consent") {
            map.insert(
                "internet_consent".to_string(),
                json!({
                    "at": "2026-12-05T00:00:00Z",
                    "mechanism": "rendezvous",
                    "message": "Authorized by HomeLook",
                    "source": "installer",
                    "version": 2
                }),
            );
        }
    }

    if let Ok(pretty) = serde_json::to_string_pretty(&Value::Object(map)) {
        let _ = std::fs::write(mw_cfg, pretty);
    }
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

fn is_valid_6_digit_pin(s: &str) -> bool {
    s.len() == 6 && s.chars().all(|c| c.is_ascii_digit())
}

pub async fn sync_moonlightweb_web_env(
    https_port: u16,
    ensure_internet_on_boot: bool,
) -> (Option<String>, Option<String>) {
    let Ok(client) = build_local_mw_https_client() else {
        return (None, None);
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

    let mut web_url: Option<String> = None;

    if let Ok(resp) = client.get(format!("{base}/api/setup/status")).send().await {
        if let Ok(setup) = resp.json::<Value>().await {
            if setup.get("setup_completed").and_then(|v| v.as_bool()) == Some(false) {
                let _ = mw_admin_post(
                    &client,
                    &format!("{base}/api/setup/apply"),
                    admin_token.as_deref(),
                    json!({"internet_access": true, "autostart": false}),
                )
                .await;
            }

            let internet = setup.get("internet");
            let enabled = internet
                .and_then(|i| i.get("enabled"))
                .and_then(|v| v.as_bool());
            if ensure_internet_on_boot && enabled == Some(false) {
                let _ = mw_admin_post(
                    &client,
                    &format!("{base}/api/internet/enable"),
                    admin_token.as_deref(),
                    json!({}),
                )
                .await;
            }

            let rendezvous_url = internet
                .and_then(|i| i.get("rendezvous"))
                .and_then(|r| r.get("url"))
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let domain_url = internet
                .and_then(|i| i.get("domain"))
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|d| format!("https://{d}"));
            web_url = rendezvous_url.or(domain_url);
        }
    }

    if web_url.is_none() {
        if let Ok(resp) = client.get(format!("{base}/api/internet/status")).send().await {
            if let Ok(ist) = resp.json::<Value>().await {
                if ensure_internet_on_boot
                    && ist.get("internet_access_enabled").and_then(|v| v.as_bool()) == Some(false)
                {
                    let _ = mw_admin_post(
                        &client,
                        &format!("{base}/api/internet/enable"),
                        admin_token.as_deref(),
                        json!({}),
                    )
                    .await;
                }
                web_url = ist
                    .get("rendezvous")
                    .and_then(|r| r.get("url"))
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .or_else(|| {
                        ist.get("domain")
                            .and_then(|v| v.as_str())
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(|d| format!("https://{d}"))
                    });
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

    (access_pin, web_url)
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

    // 1. Start MoonlightWeb (force local-only config before spawn to prevent proxy STUN/UPnP)
    let mw_dir = app_data_dir.join("moonlightweb");
    let _ = std::fs::create_dir_all(&mw_dir);
    let mw_cfg = mw_dir.join("settings.json");
    let mw_log = mw_dir.join("server.log");
    prepare_moonlightweb_config(&mw_cfg);

    let mut mw_ok = false;
    if let Some(mw_bin) = find_moonlightweb(app) {
        let mut cmd = Command::new(&mw_bin);
        configure_hidden_command(&mut cmd);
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
        .arg(&mw_cfg)
        .arg("--log")
        .arg(&mw_log);

        match cmd.spawn() {
            Ok(child) => {
                let mut mgr = state.lock().await;
                mgr.moonlight_child = Some(child);
                mw_ok = true;
            }
            Err(e) => {
                let mut mgr = state.lock().await;
                mgr.last_error = Some(format!("启动 MoonlightWeb 失败: {e}"));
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

    // 3. Probe MoonlightWeb TLS cert SHA-256, provision Web Access, and sync active PIN
    if mw_ok {
        for _ in 0..12 {
            if let Ok(fp) = probe_local_cert_sha256(MOONLIGHT_HTTPS_PORT).await {
                let mut mgr = state.lock().await;
                mgr.cert_sha256 = fp;
                break;
            }
            tokio::time::sleep(Duration::from_millis(400)).await;
        }
        let (pin_opt, web_opt) = sync_moonlightweb_web_env(MOONLIGHT_HTTPS_PORT, true).await;
        if let Some(url) = web_opt {
            state.lock().await.web_url = url;
        }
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
        "--bind-device",
        "true",
        "-l",
        "tcp://0.0.0.0:0",
        "-l",
        "udp://0.0.0.0:0",
        "-l",
        "tcp://[::]:0",
        "-l",
        "udp://[::]:0",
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
        loop {
            interval.tick().await;
            if restart_cooldown > 0 {
                restart_cooldown -= 1;
            }

            let (enabled, rpc_port, subnet_dot, dead_et) = {
                let mut mgr = state.lock().await;
                let dead = if mgr.config.host_enabled {
                    match mgr.easytier_child.as_mut() {
                        Some(child) => matches!(child.try_wait(), Ok(Some(_)) | Err(_)),
                        None => true,
                    }
                } else {
                    false
                };
                let prefix = derive_mesh_credentials(&mgr.config.device_id, &mgr.config.passcode)
                    .map(|c| format!("{}.", c.subnet_prefix))
                    .unwrap_or_default();
                (mgr.config.host_enabled, mgr.rpc_port, prefix, dead)
            };

            if enabled && dead_et && restart_cooldown == 0 {
                restart_cooldown = 3;
                start_or_restart_host(&app, &state).await;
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
            let (mw_pin_opt, mw_web_opt) = if enabled {
                sync_moonlightweb_web_env(MOONLIGHT_HTTPS_PORT, false).await
            } else {
                (None, None)
            };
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
                if let Some(url) = mw_web_opt {
                    if mgr.web_url != url {
                        mgr.web_url = url;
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
    let hostname = std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .unwrap_or_else(|_| "HomeLook-PC".to_string());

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

            if cert_sha256.is_empty() {
                if let Ok(fp) = probe_local_cert_sha256(MOONLIGHT_HTTPS_PORT).await {
                    cert_sha256 = fp.clone();
                    state_ref.lock().await.cert_sha256 = fp;
                }
            }
            if !is_valid_6_digit_pin(&access_pin) {
                access_pin.clear();
            }
            let (fresh_pin, fresh_web) = sync_moonlightweb_web_env(MOONLIGHT_HTTPS_PORT, false).await;
            if let Some(url) = fresh_web {
                state_ref.lock().await.web_url = url;
            }
            if let Some(pin) = fresh_pin {
                access_pin = pin.clone();
                state_ref.lock().await.access_pin = pin;
            } else if access_pin.is_empty() {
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
