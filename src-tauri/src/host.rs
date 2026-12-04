use crate::protocol::{
    clean_device_id, derive_mesh_credentials, generate_device_id, generate_passcode,
    verify_handshake, DEFAULT_BOOTSTRAP_PEERS,
};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, SignatureScheme};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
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
    pub access_pin: String,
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
    p2p_active: bool,
    access_pin: String,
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
        if config.bootstrap_peers.is_empty() {
            config.bootstrap_peers = DEFAULT_BOOTSTRAP_PEERS.iter().map(|s| s.to_string()).collect();
        }

        let mgr = Self {
            config,
            config_path,
            app_data_dir: base_dir,
            easytier_child: None,
            moonlight_child: None,
            host_status: "stopped".to_string(),
            tun_mode: "tun".to_string(),
            p2p_active: false,
            access_pin: String::new(),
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
            access_pin: self.access_pin.clone(),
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
        self.config.bootstrap_peers = if peers.is_empty() {
            DEFAULT_BOOTSTRAP_PEERS.iter().map(|s| s.to_string()).collect()
        } else {
            peers
        };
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
    #[cfg(not(windows))]
    let _ = cmd;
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

    // 1. Start MoonlightWeb
    let mw_dir = app_data_dir.join("moonlightweb");
    let _ = std::fs::create_dir_all(&mw_dir);
    let mw_cfg = mw_dir.join("settings.json");
    let mw_log = mw_dir.join("server.log");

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

    // 2. Start EasyTier Host (try TUN first, fall back to --no-tun --use-smoltcp)
    let mut et_mode = "tun".to_string();
    let mut et_child_opt = None;
    if let Some(et_bin) = find_easytier_core(app) {
        match spawn_easytier_host(&et_bin, &creds.host_ip, &creds.network_name, &creds.network_secret, &cfg.bootstrap_peers, false).await {
            Ok(child) => {
                et_child_opt = Some(child);
            }
            Err(_) => {
                et_mode = "no-tun".to_string();
                match spawn_easytier_host(&et_bin, &creds.host_ip, &creds.network_name, &creds.network_secret, &cfg.bootstrap_peers, true).await {
                    Ok(child) => et_child_opt = Some(child),
                    Err(e) => {
                        let mut mgr = state.lock().await;
                        mgr.last_error = Some(format!("启动 EasyTier 失败: {e}"));
                    }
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
    }

    // 3. Probe MoonlightWeb TLS cert SHA-256 and PIN
    if mw_ok {
        for _ in 0..12 {
            if let Ok(fp) = probe_local_cert_sha256(MOONLIGHT_HTTPS_PORT).await {
                let mut mgr = state.lock().await;
                mgr.cert_sha256 = fp;
                break;
            }
            tokio::time::sleep(Duration::from_millis(400)).await;
        }
        if let Some(mw_bin) = find_moonlightweb(app) {
            if let Some(pin) = query_moonlightweb_pin(&mw_bin, &mw_cfg).await {
                let mut mgr = state.lock().await;
                mgr.access_pin = pin;
            }
        }
    }

    let mut mgr = state.lock().await;
    if mgr.easytier_child.is_some() && mgr.moonlight_child.is_some() {
        mgr.host_status = "ready".to_string();
    } else if mgr.easytier_child.is_some() {
        mgr.host_status = "ready".to_string();
    } else {
        mgr.host_status = "error".to_string();
    }
    let _ = app.emit("homelook://state", mgr.ui_state());
}

async fn spawn_easytier_host(
    et_bin: &Path,
    host_ip: &str,
    network_name: &str,
    network_secret: &str,
    bootstrap_peers: &[String],
    no_tun: bool,
) -> Result<Child, String> {
    let mut cmd = Command::new(et_bin);
    configure_hidden_command(&mut cmd);
    cmd.args([
        "--instance-name",
        "homelook-host",
        "--rpc-portal",
        &format!("127.0.0.1:{HOST_RPC_PORT}"),
        "-i",
        host_ip,
        "--network-name",
        network_name,
        "--network-secret",
        network_secret,
        "--latency-first",
        "--enable-ipv6",
    ]);
    for peer in bootstrap_peers {
        cmd.arg("-p").arg(peer);
    }
    if no_tun {
        cmd.args([
            "--no-tun",
            "--use-smoltcp",
            "--port-forward",
            &format!("tcp://0.0.0.0:{HANDSHAKE_PORT}/127.0.0.1:{HANDSHAKE_PORT}"),
            "--port-forward",
            &format!("tcp://0.0.0.0:{MOONLIGHT_HTTPS_PORT}/127.0.0.1:{MOONLIGHT_HTTPS_PORT}"),
            "--port-forward",
            &format!("tcp://0.0.0.0:{MOONLIGHT_WS_PORT}/127.0.0.1:{MOONLIGHT_WS_PORT}"),
            "--port-forward",
            "udp://0.0.0.0:48550/127.0.0.1:48550",
        ]);
    }
    let mut child = cmd.spawn().map_err(|e| e.to_string())?;
    tokio::time::sleep(Duration::from_millis(1200)).await;
    if let Ok(Some(status)) = child.try_wait() {
        return Err(format!("easytier-core exited immediately with {status}"));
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
            &rustls::crypto::ring::default_provider().signature_verification_algorithms,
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
            &rustls::crypto::ring::default_provider().signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        rustls::crypto::ring::default_provider()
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
        loop {
            interval.tick().await;
            let mut changed = false;
            let mut p2p = false;
            if let Some(cli) = find_easytier_cli(&app) {
                let mut cmd = Command::new(cli);
                configure_hidden_command(&mut cmd);
                cmd.args(["--rpc-portal", &format!("127.0.0.1:{HOST_RPC_PORT}"), "peer"]);
                if let Ok(out) = tokio::time::timeout(Duration::from_secs(2), cmd.output()).await {
                    if let Ok(res) = out {
                        let txt = String::from_utf8_lossy(&res.stdout).to_ascii_lowercase();
                        if txt.contains("p2p") {
                            p2p = true;
                        }
                    }
                }
            }
            {
                let mut mgr = state.lock().await;
                if mgr.p2p_active != p2p {
                    mgr.p2p_active = p2p;
                    changed = true;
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
