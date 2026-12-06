use crate::host::{
    build_direct_http_client, configure_hidden_command, fallback_cached_bootstrap_peers,
    find_easytier_core, patch_stream_settings_with_emit, resolve_bootstrap_peers_direct, unix_now,
    HandshakeResponse, HostManager, StreamSettings, HANDSHAKE_PORT, HOST_RPC_PORT,
    MOONLIGHT_HTTPS_PORT,
};
use crate::protocol::{derive_mesh_credentials, sign_handshake, sign_host_action};
use rand::Rng;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{CertificateError, DigitallySignedStruct, SignatureScheme};
use serde::Serialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::io;
use std::net::{IpAddr, TcpListener as StdTcpListener, UdpSocket};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tauri::{AppHandle, LogicalSize, WebviewUrl, WebviewWindow, WebviewWindowBuilder, WindowEvent};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::process::{Child, Command};
use tokio::sync::{oneshot, Mutex};
use tokio::task::{JoinHandle, JoinSet};
use tokio_rustls::TlsConnector;

#[derive(Debug, Clone, Serialize)]
pub struct ConnectResult {
    pub label: String,
    pub hostname: String,
    pub access_pin: String,
    pub local_url: String,
}

const SESSION_POLL: Duration = Duration::from_millis(250);
const STOP_TIMEOUT: Duration = Duration::from_secs(2);
const SESSION_END_TIMEOUT: Duration = Duration::from_millis(750);
const CONNECTION_CANCELLED: &str = "远程连接已取消";
const MAX_CLIPBOARD_BYTES: usize = 1024 * 1024;
const WINDOW_CONTROL_PATH: &str = "/__homelook__/window";

enum SessionPhase {
    Starting(oneshot::Sender<()>),
    Active {
        primary_window: WebviewWindow,
        split_windows: HashMap<String, WebviewWindow>,
        failed_split_window: Option<WebviewWindow>,
        proxy_task: JoinHandle<()>,
        end_lock_meta: (u16, String),
        end_notified: AtomicBool,
    },
    Stopping(Option<JoinHandle<()>>),
}

struct SessionProxyMeta {
    device_id: String,
    generation: u64,
    passcode: String,
    hostname: String,
    local_port: u16,
    fwd_hs: u16,
    stream_settings_json: String,
    stream_context: Value,
    window_token: String,
    session_state: Arc<Mutex<SessionManager>>,
    host_state: Arc<Mutex<HostManager>>,
}

impl SessionProxyMeta {
    fn primary_label(&self) -> String {
        format!("session-{}-{}", self.device_id, self.generation)
    }

    fn local_url(&self) -> String {
        format!("http://localhost:{}", self.local_port)
    }

    fn init_script(&self, label: &str) -> String {
        let mut context = self.stream_context.clone();
        context["windowLabel"] = json!(label);
        build_direct_stream_init_js(&self.stream_settings_json, &context.to_string())
    }
}

struct SessionHandle {
    generation: u64,
    easytier_child: Option<Child>,
    kill_requested: bool,
    phase: SessionPhase,
}

impl SessionHandle {
    fn begin_stopping(&mut self) -> Option<(u16, String)> {
        if matches!(self.phase, SessionPhase::Stopping(_)) {
            return None;
        }
        if let SessionPhase::Active {
            primary_window,
            split_windows,
            failed_split_window,
            proxy_task,
            end_lock_meta,
            end_notified,
        } = std::mem::replace(&mut self.phase, SessionPhase::Stopping(None)) {
            proxy_task.abort();
            self.phase = SessionPhase::Stopping(Some(proxy_task));
            for window in split_windows.into_values().chain(failed_split_window) {
                let _ = window.close();
            }
            let _ = primary_window.close();
            if !end_notified.swap(true, Ordering::AcqRel) {
                return Some(end_lock_meta);
            }
        }
        None
    }

    fn start_kill(&mut self) -> io::Result<()> {
        if self.kill_requested {
            return Ok(());
        }
        if let Some(child) = &mut self.easytier_child {
            if child.try_wait()?.is_none() {
                child.start_kill()?;
                self.kill_requested = true;
            }
        }
        Ok(())
    }

    async fn wait_for_terminated_child(
        &mut self,
        deadline: tokio::time::Instant,
        kill_error: Option<io::Error>,
    ) -> Result<(), String> {
        if let Some(child) = &mut self.easytier_child {
            // On Windows the process may exit before the kill request reaches it.
            match tokio::time::timeout_at(deadline, child.wait()).await {
                Ok(Ok(_)) => self.easytier_child = None,
                Ok(Err(error)) => return Err(format!("等待 EasyTier 退出失败: {error}")),
                Err(_) => {
                    return Err(match kill_error {
                        Some(error) => format!("等待 EasyTier 退出超时，终止进程失败: {error}"),
                        None => "等待 EasyTier 退出超时".into(),
                    });
                }
            }
        }
        Ok(())
    }

    async fn finish_stopping(
        &mut self,
        deadline: tokio::time::Instant,
        kill_error: Option<io::Error>,
    ) -> Result<(), String> {
        self.wait_for_terminated_child(deadline, kill_error).await?;
        if let SessionPhase::Stopping(Some(proxy_task)) = &mut self.phase {
            let _ = tokio::time::timeout_at(deadline, proxy_task)
                .await
                .map_err(|_| "等待本地代理退出超时".to_string())?;
            self.phase = SessionPhase::Stopping(None);
        }
        Ok(())
    }
}

pub struct SessionManager {
    sessions: HashMap<String, SessionHandle>,
    next_generation: u64,
}

impl SessionManager {
    pub fn new() -> Arc<Mutex<Self>> {
        Arc::new(Mutex::new(Self {
            sessions: HashMap::new(),
            next_generation: 0,
        }))
    }

    async fn close_session(&mut self, device_id: &str) -> Result<(), String> {
        let Some(session) = self.sessions.get_mut(device_id) else {
            return Ok(());
        };
        if let Some((port, passcode)) = session.begin_stopping() {
            let _ = send_host_action(port, &passcode, "session_end", SESSION_END_TIMEOUT).await;
        }
        let kill_error = session.start_kill().err();
        session.finish_stopping(tokio::time::Instant::now() + STOP_TIMEOUT, kill_error).await?;
        self.sessions.remove(device_id);
        Ok(())
    }

    fn session_mut(&mut self, device_id: &str, generation: u64) -> Option<&mut SessionHandle> {
        self.sessions.get_mut(device_id).filter(|session| session.generation == generation)
    }

    #[allow(dead_code)]
    pub fn close_all_sync(&mut self) {
        for session in self.sessions.values_mut() {
            let _ = session.begin_stopping();
            let _ = session.start_kill();
        }
        let deadline = std::time::Instant::now() + Duration::from_millis(500);
        loop {
            self.sessions.retain(|_, session| {
                if let Some(child) = &mut session.easytier_child {
                    if matches!(child.try_wait(), Ok(Some(_))) {
                        session.easytier_child = None;
                    }
                }
                let proxy_running = matches!(&session.phase,
                    SessionPhase::Stopping(Some(task)) if !task.is_finished());
                session.easytier_child.is_some() || proxy_running
            });
            if self.sessions.is_empty() || std::time::Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

pub async fn shutdown_all_sessions(state: &Arc<Mutex<SessionManager>>) -> Result<(), String> {
    let mut manager = state.lock().await;
    let mut notifications = JoinSet::new();
    for session in manager.sessions.values_mut() {
        if let Some((port, passcode)) = session.begin_stopping() {
            notifications.spawn(async move {
                send_host_action(port, &passcode, "session_end", SESSION_END_TIMEOUT).await
            });
        }
    }
    let _ = tokio::time::timeout(SESSION_END_TIMEOUT, async {
        while notifications.join_next().await.is_some() {}
    }).await;
    notifications.abort_all();

    let mut kill_errors = HashMap::new();
    for (device_id, session) in &mut manager.sessions {
        if let Err(error) = session.start_kill() {
            kill_errors.insert(device_id.clone(), error);
        }
    }
    let deadline = tokio::time::Instant::now() + STOP_TIMEOUT;
    let mut failures = Vec::new();
    let mut stopped = Vec::new();
    for (device_id, session) in &mut manager.sessions {
        match session.finish_stopping(deadline, kill_errors.remove(device_id)).await {
            Ok(()) => stopped.push(device_id.clone()),
            Err(error) => failures.push(format!("{device_id}: {error}")),
        }
    }
    for device_id in stopped {
        manager.sessions.remove(&device_id);
    }
    if failures.is_empty() {
        Ok(())
    } else {
        Err(failures.join("；"))
    }
}

async fn reap_session(state: Arc<Mutex<SessionManager>>, device_id: String, generation: u64) {
    loop {
        tokio::time::sleep(SESSION_POLL).await;
        let mut manager = state.lock().await;
        let Some(session) = manager.session_mut(&device_id, generation) else {
            return;
        };
        let should_stop = match &session.phase {
            SessionPhase::Starting(cancel_tx) => cancel_tx.is_closed(),
            SessionPhase::Active { proxy_task, .. } => {
                proxy_task.is_finished()
                    || !matches!(session.easytier_child.as_mut().map(Child::try_wait), Some(Ok(None)))
            }
            SessionPhase::Stopping(_) => true,
        };
        if should_stop && manager.close_session(&device_id).await.is_ok() {
            return;
        }
    }
}

async fn send_host_action_json(
    port: u16,
    passcode: &str,
    action: &str,
    timeout: Duration,
) -> Option<Value> {
    let client = build_direct_http_client(timeout).ok()?;
    let ts = unix_now();
    let sig = sign_host_action(passcode, action, ts);
    let url = format!("http://127.0.0.1:{port}/api/host-action?action={action}&ts={ts}&sig={sig}");
    let resp = client.get(url).send().await.ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let body = resp.json::<Value>().await.ok()?;
    (body["ok"].as_bool() == Some(true)).then_some(body)
}

async fn send_host_action(port: u16, passcode: &str, action: &str, timeout: Duration) -> bool {
    send_host_action_json(port, passcode, action, timeout).await.is_some()
}

#[derive(Debug)]
struct PinnedSha256Verifier {
    expected_sha256: [u8; 32],
}

impl ServerCertVerifier for PinnedSha256Verifier {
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
        let actual: [u8; 32] = hasher.finalize().into();
        if actual == self.expected_sha256 {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(rustls::Error::InvalidCertificate(
                CertificateError::ApplicationVerificationFailure,
            ))
        }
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

fn retry_port_bind(error: &io::Error) -> bool {
    matches!(error.kind(), io::ErrorKind::AddrInUse | io::ErrorKind::PermissionDenied)
}

fn ipv6_unavailable(error: &io::Error) -> bool {
    matches!(error.kind(), io::ErrorKind::AddrNotAvailable | io::ErrorKind::Unsupported)
        || matches!(error.raw_os_error(), Some(43 | 47 | 93 | 97 | 10043 | 10047))
}

fn bind_loopback_listeners(device_id: &str) -> io::Result<(TcpListener, Option<TcpListener>)> {
    let preferred = 49200 + (device_id.parse::<u64>().unwrap_or(0) % 10000) as u16;
    let mut bind_retries = 0;
    for candidate in std::iter::once(preferred).chain(std::iter::repeat(0).take(64)) {
        let pair = (|| {
            let ipv4 = StdTcpListener::bind(("127.0.0.1", candidate))?;
            let port = ipv4.local_addr()?.port();
            let ipv6 = match StdTcpListener::bind(("::1", port)) {
                Ok(listener) => Some(listener),
                Err(error) if ipv6_unavailable(&error) => None,
                // An ephemeral IPv4 port may already be in use on ::1.
                Err(error) if error.kind() == io::ErrorKind::AddrInUse => return Ok(None),
                Err(error) => return Err(error),
            };
            ipv4.set_nonblocking(true)?;
            if let Some(listener) = &ipv6 {
                listener.set_nonblocking(true)?;
            }
            Ok(Some((
                TcpListener::from_std(ipv4)?,
                ipv6.map(TcpListener::from_std).transpose()?,
            )))
        })();
        match pair {
            Ok(Some(listeners)) => return Ok(listeners),
            Ok(None) => continue,
            Err(error) if retry_port_bind(&error) && bind_retries < 8 => bind_retries += 1,
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::new(io::ErrorKind::AddrInUse, "没有可用的本地代理端口"))
}

fn bind_mesh_listeners(addr: &str, excluded: &[u16]) -> io::Result<(StdTcpListener, UdpSocket)> {
    for _ in 0..8 {
        let tcp = match StdTcpListener::bind((addr, 0)) {
            Ok(listener) => listener,
            Err(error) if retry_port_bind(&error) => continue,
            Err(error) => return Err(error),
        };
        let port = tcp.local_addr()?.port();
        if excluded.contains(&port) {
            continue;
        }
        match UdpSocket::bind((addr, port)) {
            Ok(udp) => return Ok((tcp, udp)),
            Err(error) if retry_port_bind(&error) => continue,
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::new(io::ErrorKind::AddrInUse, "没有可用的 EasyTier 监听端口"))
}

fn spawn_easytier_client(
    et_bin: &Path,
    instance_name: &str,
    client_ip: &str,
    target_ip: &str,
    network_name: &str,
    network_secret: &str,
    bootstrap_peers: &[String],
) -> Result<(Child, u16, u16, u16), String> {
    let (rpc, fwd_hs, fwd_https, fwd_media_udp, v4_listen, v6_listen) = (|| -> io::Result<_> {
        let rpc = StdTcpListener::bind("127.0.0.1:0")?;
        let handshake = StdTcpListener::bind("127.0.0.1:0")?;
        let https = StdTcpListener::bind("127.0.0.1:0")?;
        let rpc_port = rpc.local_addr()?.port();
        let hs_port = handshake.local_addr()?.port();
        let https_port = https.local_addr()?.port();
        let mut excluded = vec![HOST_RPC_PORT, rpc_port, hs_port, https_port];
        let mut media = None;
        for _ in 0..8 {
            match UdpSocket::bind("127.0.0.1:0") {
                Ok(socket) if !excluded.contains(&socket.local_addr()?.port()) => {
                    media = Some(socket);
                    break;
                }
                Ok(_) => continue,
                Err(error) if retry_port_bind(&error) => continue,
                Err(_) => break,
            }
        }
        let media_port = media.as_ref().map(UdpSocket::local_addr).transpose()?.map_or(0, |a| a.port());
        excluded.push(media_port);
        let (tcp4, _udp4) = bind_mesh_listeners("0.0.0.0", &excluded)?;
        let v4_port = tcp4.local_addr()?.port();
        excluded.push(v4_port);
        // BSD may bind [::] as dual-stack. Give it a different port from 0.0.0.0.
        let v6_port = bind_mesh_listeners("::", &excluded)
            .ok()
            .and_then(|(tcp, _)| tcp.local_addr().ok().map(|addr| addr.port()));
        Ok((rpc_port, hs_port, https_port, media_port, v4_port, v6_port))
    })()
    .map_err(|e| format!("分配 EasyTier 客户端端口失败: {e}"))?;

    let mut cmd = Command::new(et_bin);
    configure_hidden_command(&mut cmd);
    cmd.kill_on_drop(true);
    cmd.args([
        "--instance-name", instance_name,
        "--rpc-portal", &format!("127.0.0.1:{rpc}"),
        "-i", &format!("{client_ip}/24"),
        "--network-name", network_name,
        "--network-secret", network_secret,
        "--latency-first", "--multi-thread",
        "--bind-device", "false", "--no-tun", "--use-smoltcp",
        "--port-forward", &format!("tcp://127.0.0.1:{fwd_hs}/{target_ip}:{HANDSHAKE_PORT}"),
        "--port-forward", &format!("tcp://127.0.0.1:{fwd_https}/{target_ip}:{MOONLIGHT_HTTPS_PORT}"),
    ]);
    if fwd_media_udp != 0 {
        cmd.arg("--port-forward")
            .arg(format!("udp://127.0.0.1:{fwd_media_udp}/{target_ip}:48550"));
    }
    for scheme in ["tcp", "udp"] {
        cmd.arg("-l").arg(format!("{scheme}://0.0.0.0:{v4_listen}"));
        if let Some(port) = v6_listen {
            cmd.arg("-l").arg(format!("{scheme}://[::]:{port}"));
        }
    }
    for peer in bootstrap_peers {
        cmd.arg("-p").arg(peer);
    }
    let child = cmd.spawn().map_err(|e| format!("启动客户端 EasyTier 失败: {e}"))?;
    Ok((child, fwd_hs, fwd_https, fwd_media_udp))
}

async fn wait_for_remote_handshake(
    state: &Arc<Mutex<SessionManager>>,
    device_id: &str,
    generation: u64,
    port: u16,
    passcode: &str,
) -> Result<HandshakeResponse, String> {
    let http_client = build_direct_http_client(Duration::from_secs(10))?;
    let handshake = async {
        let mut failed_attempts = 0;
        loop {
            let ts = unix_now();
            let sig = sign_handshake(passcode, ts);
            let url = format!("http://127.0.0.1:{port}/api/handshake?ts={ts}&sig={sig}");
            if let Ok(resp) = http_client.get(&url).send().await {
                if resp.status().is_success() {
                    if let Ok(parsed) = resp.json::<HandshakeResponse>().await {
                        return Ok(parsed);
                    }
                } else if resp.status() == reqwest::StatusCode::UNAUTHORIZED {
                    return Err("验证码错误".to_string());
                }
            }
            failed_attempts += 1;
            tokio::time::sleep(Duration::from_millis(if failed_attempts <= 12 { 250 } else { 800 })).await;
        }
    };
    let check_child = async {
        let mut poll = tokio::time::interval(SESSION_POLL);
        loop {
            poll.tick().await;
            let mut manager = state.lock().await;
            let child = manager.session_mut(device_id, generation)
                .and_then(|session| session.easytier_child.as_mut())
                .ok_or_else(|| CONNECTION_CANCELLED.to_string())?;
            if let Some(status) = child.try_wait().map_err(|e| format!("检查 EasyTier 状态失败: {e}"))? {
                return Err(format!("EasyTier 提前退出: {status}"));
            }
        }
    };
    tokio::select! {
        biased;
        error = check_child => error,
        result = tokio::time::timeout(Duration::from_secs(25), handshake) => {
            result.map_err(|_| "P2P 握手超时，请确认对方在线且验证码正确".to_string())?
        }
    }
}

pub async fn connect_to_remote(
    app: &AppHandle,
    host_state: &Arc<Mutex<HostManager>>,
    session_state: &Arc<Mutex<SessionManager>>,
    device_id: &str,
    passcode: &str,
) -> Result<ConnectResult, String> {
    let creds = derive_mesh_credentials(device_id, passcode)?;
    let cfg = host_state.lock().await.config_snapshot();
    let device_id = creds.device_id.as_str();
    if device_id == cfg.device_id {
        return Err("不能连接本机设备码".into());
    }

    let et_bin = find_easytier_core(app).ok_or_else(|| "未找到 EasyTier 核心程序".to_string())?;
    let (cancel_tx, mut cancel_rx) = oneshot::channel();
    let generation = {
        let mut manager = session_state.lock().await;
        // Allow one session per remote device.
        manager.close_session(device_id).await?;
        manager.next_generation += 1;
        let generation = manager.next_generation;
        manager.sessions.insert(device_id.to_string(), SessionHandle {
            generation,
            easytier_child: None,
            kill_requested: false,
            phase: SessionPhase::Starting(cancel_tx),
        });
        generation
    };
    tokio::spawn(reap_session(Arc::clone(session_state), device_id.to_string(), generation));

    let open_session = async {
        let resolved_peers = tokio::time::timeout(
            Duration::from_secs(8),
            resolve_bootstrap_peers_direct(&cfg.bootstrap_peers),
        )
        .await
        .unwrap_or_else(|_| fallback_cached_bootstrap_peers(&cfg.bootstrap_peers));
        if resolved_peers.is_empty() {
            return Err("无法解析任何可信的 EasyTier 引导节点".into());
        }
        let (fwd_hs, fwd_https, fwd_media_udp) = {
            let mut manager = session_state.lock().await;
            let session = manager.session_mut(device_id, generation)
                .filter(|session| matches!(session.phase, SessionPhase::Starting(_)))
                .ok_or_else(|| CONNECTION_CANCELLED.to_string())?;
            let salt: u8 = rand::thread_rng().gen();
            let (child, hs, https, media) = spawn_easytier_client(
                &et_bin,
                &format!("homelook-client-{device_id}"),
                &creds.controller_ip(salt),
                &creds.host_ip,
                &creds.network_name,
                &creds.network_secret,
                &resolved_peers,
            )?;
            session.easytier_child = Some(child);
            (hs, https, media)
        };
        let hs = wait_for_remote_handshake(session_state, device_id, generation, fwd_hs, passcode).await?;
        Ok((hs, fwd_hs, fwd_https, fwd_media_udp))
    };

    let connect = async {
        let (hs, fwd_hs, fwd_https, fwd_media_udp) = tokio::select! {
            biased;
            _ = &mut cancel_rx => Err(CONNECTION_CANCELLED.to_string()),
            result = open_session => result,
        }?;
        let expected_sha256: [u8; 32] = hex::decode(hs.cert_sha256.trim())
            .map_err(|_| "远端证书指纹格式无效".to_string())?
            .try_into()
            .map_err(|_| "远端证书指纹长度无效".to_string())?;

        let controller_monitors = controller_monitor_count(app).await;
        let mut manager = session_state.lock().await;
        let session = manager.session_mut(device_id, generation)
            .filter(|session| matches!(session.phase, SessionPhase::Starting(_)))
            .ok_or_else(|| CONNECTION_CANCELLED.to_string())?;
        let (ipv4, ipv6) = bind_loopback_listeners(device_id)
            .map_err(|e| format!("绑定本地代理端口失败: {e}"))?;
        let local_port = ipv4.local_addr().map_err(|e| e.to_string())?.port();
        let raw_pin = hs.access_pin.trim();
        let safe_pin = if raw_pin.len() == 6 && raw_pin.bytes().all(|c| c.is_ascii_digit()) {
            raw_pin
        } else {
            ""
        };
        let window_token = hex::encode(rand::thread_rng().gen::<[u8; 32]>());
        let meta = Arc::new(SessionProxyMeta {
            device_id: device_id.to_owned(),
            generation,
            passcode: passcode.to_owned(),
            hostname: hs.hostname.clone(),
            local_port,
            fwd_hs,
            stream_settings_json: Value::Object(cfg.stream_settings.to_moonlight_json()).to_string(),
            stream_context: json!({
                "safePin": safe_pin,
                "mediaPort": fwd_media_udp,
                "hostName": hs.hostname,
                "remoteOs": hs.os,
                "controllerOs": std::env::consts::OS,
                "controllerMonitors": controller_monitors,
                "initialFullscreen": false,
                "rawStreamSettings": cfg.stream_settings,
                "certSha256": hex::encode(expected_sha256),
                "defaultPrivacyMode": cfg.default_privacy_mode || hs.default_privacy_mode,
                "inputPermissionOk": hs.input_permission_ok,
                "virtualDisplayReady": hs.virtual_display_ready,
                "origin": format!("http://localhost:{local_port}"),
                "windowToken": window_token,
            }),
            window_token,
            session_state: Arc::clone(session_state),
            host_state: Arc::clone(host_state),
        });
        let label = meta.primary_label();
        let local_url = meta.local_url();
        let proxy_task = start_tls_loopback_proxy(
            app.clone(), meta.clone(), (ipv4, ipv6), fwd_https, expected_sha256,
        )?;
        let open_window = || {
            let parsed_url = url::Url::parse(&local_url).map_err(|e| e.to_string())?;
            WebviewWindowBuilder::new(app, &label, WebviewUrl::External(parsed_url))
                .title(format!("HomeLook 远控 — {}", hs.hostname))
                .inner_size(1280.0, 800.0)
                .resizable(true)
                .initialization_script(&meta.init_script(&label))
                .build()
                .map_err(|e| format!("打开控屏窗口失败: {e}"))
        };

        let win = match open_window() {
            Ok(win) => win,
            Err(error) => {
                proxy_task.abort();
                session.phase = SessionPhase::Stopping(Some(proxy_task));
                return Err(error);
            }
        };
        let session_ref = Arc::clone(session_state);
        let device_ref = device_id.to_string();
        win.on_window_event(move |event| {
            if matches!(event, WindowEvent::Destroyed) {
                let state = Arc::clone(&session_ref);
                let device = device_ref.clone();
                tauri::async_runtime::spawn(async move {
                    let mut manager = state.lock().await;
                    if manager.session_mut(&device, generation).is_some() {
                        let _ = manager.close_session(&device).await;
                    }
                });
            }
        });
        session.phase = SessionPhase::Active {
            primary_window: win,
            split_windows: HashMap::new(),
            failed_split_window: None,
            proxy_task,
            end_lock_meta: (fwd_hs, passcode.to_owned()),
            end_notified: AtomicBool::new(false),
        };
        Ok((hs, label, local_url))
    };

    let (hs, label, local_url) = match connect.await {
        Ok(result) => result,
        Err(error) => {
            let mut manager = session_state.lock().await;
            if manager.session_mut(device_id, generation).is_some() {
                if let Err(cleanup) = manager.close_session(device_id).await {
                    return Err(format!("{error}；{cleanup}"));
                }
            }
            return Err(error);
        }
    };

    host_state.lock().await.record_recent_peer(device_id, passcode, &hs.hostname, &hs.os);
    Ok(ConnectResult { label, hostname: hs.hostname, access_pin: hs.access_pin, local_url })
}

async fn controller_monitor_count(app: &AppHandle) -> usize {
    #[cfg(target_os = "macos")]
    {
        let (tx, rx) = oneshot::channel();
        if app.run_on_main_thread(move || { let _ = tx.send(macos_monitor_count()); }).is_ok() {
            if let Ok(Ok(Some(count))) = tokio::time::timeout(Duration::from_millis(500), rx).await {
                return count;
            }
        }
    }
    app.available_monitors().map(|monitors| {
        let physical = monitors.iter().filter(|monitor| {
            !monitor.name().is_some_and(|name| {
                is_virtual_display_name(name) || windows_virtual_display(name)
            })
        }).count();
        physical.max(1)
    }).unwrap_or(1)
}

fn is_virtual_display_name(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    [
        "moonlightweb",
        "virtual",
        "mtt1337",
        "vdd by mtt",
        "iddsample",
        "iddcx",
        "parsecvda",
        "amyuni",
    ]
    .iter()
    .any(|needle| name.contains(needle))
}

#[cfg(target_os = "macos")]
fn macos_monitor_count() -> Option<usize> {
    use std::ffi::{c_char, c_void, CStr};
    type Objc = *mut c_void;
    type Sel = *const c_void;
    #[link(name = "objc")]
    extern "C" {
        fn objc_getClass(name: *const c_char) -> Objc;
        fn sel_registerName(name: *const c_char) -> Sel;
        fn objc_msgSend();
    }

    // Tao uses a model number as the name on macOS. Read NSScreen's localized name.
    unsafe {
        let msg = objc_msgSend as *const ();
        let send: unsafe extern "C" fn(Objc, Sel) -> Objc = std::mem::transmute(msg);
        let count: unsafe extern "C" fn(Objc, Sel) -> usize = std::mem::transmute(msg);
        let at: unsafe extern "C" fn(Objc, Sel, usize) -> Objc = std::mem::transmute(msg);
        let responds: unsafe extern "C" fn(Objc, Sel, Sel) -> bool = std::mem::transmute(msg);
        let utf8: unsafe extern "C" fn(Objc, Sel) -> *const c_char = std::mem::transmute(msg);
        let screens = send(objc_getClass(c"NSScreen".as_ptr()), sel_registerName(c"screens".as_ptr()));
        let total = count(screens, sel_registerName(c"count".as_ptr()));
        if total == 0 {
            return None;
        }
        let object_at = sel_registerName(c"objectAtIndex:".as_ptr());
        let responds_to = sel_registerName(c"respondsToSelector:".as_ptr());
        let localized_name = sel_registerName(c"localizedName".as_ptr());
        let utf8_string = sel_registerName(c"UTF8String".as_ptr());
        let physical = (0..total).filter(|&index| {
            let screen = at(screens, object_at, index);
            if !responds(screen, responds_to, localized_name) {
                return true;
            }
            let name = utf8(send(screen, localized_name), utf8_string);
            name.is_null() || !is_virtual_display_name(&CStr::from_ptr(name).to_string_lossy())
        }).count();
        Some(physical.max(1))
    }
}

#[cfg(not(windows))]
fn windows_virtual_display(_name: &str) -> bool {
    false
}

#[cfg(windows)]
fn windows_virtual_display(name: &str) -> bool {
    #[repr(C)]
    struct DisplayDevice {
        size: u32,
        name: [u16; 32],
        description: [u16; 128],
        state: u32,
        id: [u16; 128],
        key: [u16; 128],
    }
    #[link(name = "user32")]
    extern "system" {
        fn EnumDisplayDevicesW(parent: *const u16, index: u32, device: *mut DisplayDevice, flags: u32) -> i32;
    }
    fn device_string(text: &[u16]) -> String {
        let len = text.iter().position(|&unit| unit == 0).unwrap_or(text.len());
        String::from_utf16_lossy(&text[..len])
    }

    // Tao reports GDI names on Windows, so inspect the adapter and monitor descriptions/IDs.
    const EDD_GET_DEVICE_INTERFACE_NAME: u32 = 0x0000_0001;
    let mut device: DisplayDevice = unsafe { std::mem::zeroed() };
    device.size = std::mem::size_of::<DisplayDevice>() as u32;
    for index in 0.. {
        if unsafe { EnumDisplayDevicesW(std::ptr::null(), index, &mut device, 0) } == 0 {
            break;
        }
        if !device_string(&device.name).eq_ignore_ascii_case(name) {
            continue;
        }
        if is_virtual_display_name(&device_string(&device.description))
            || is_virtual_display_name(&device_string(&device.id))
        {
            return true;
        }
        let adapter = device.name;
        for index in 0.. {
            device.size = std::mem::size_of::<DisplayDevice>() as u32;
            if unsafe { EnumDisplayDevicesW(adapter.as_ptr(), index, &mut device, 0) } == 0 {
                break;
            }
            const DISPLAY_DEVICE_ACTIVE: u32 = 1;
            if device.state & DISPLAY_DEVICE_ACTIVE == 0 {
                continue;
            }
            if is_virtual_display_name(&device_string(&device.description))
                || is_virtual_display_name(&device_string(&device.id))
            {
                return true;
            }
            let mut iface: DisplayDevice = unsafe { std::mem::zeroed() };
            iface.size = std::mem::size_of::<DisplayDevice>() as u32;
            if unsafe {
                EnumDisplayDevicesW(
                    adapter.as_ptr(),
                    index,
                    &mut iface,
                    EDD_GET_DEVICE_INTERFACE_NAME,
                )
            } != 0
                && (is_virtual_display_name(&device_string(&iface.description))
                    || is_virtual_display_name(&device_string(&iface.id)))
            {
                return true;
            }
        }
        break;
    }
    false
}

fn build_direct_stream_init_js(stream_settings_json: &str, hl_ctx_json: &str) -> String {
    format!(
        r###"(function() {{
  const ctx = {hl_ctx_json};
  if (location.origin !== ctx.origin || window.top !== window) return;
  window.__HOMELOOK_PROXY__ = true;
  globalThis.__HOMELOOK_FULLSCREEN__ = Boolean(ctx.initialFullscreen);
  const params = new URLSearchParams(location.search);
  const targetDisplayId = params.get("hl_display");
  const targetSlot = Number(params.get("hl_slot"));
  const isSplitWindow = targetSlot === 1 && Boolean(targetDisplayId);
  const nativeHostUuid = "moonlightweb-native-host";
  let privacyModeActive = !isSplitWindow && Boolean(ctx.defaultPrivacyMode);
  let hasVirtualCard = Boolean(ctx.virtualDisplayReady);
  let cachedDisplays = [];
  let privacyChanging = false;
  let curtainActive = false;
  let pendingPhysicalReturn = false;
  const wantsOthersOff = () => privacyModeActive && hasVirtualCard;
  let splitOpen = false;
  let openingSplit = false;
  let splitFailed = false;
  let onSplitFailure;
  try {{
    localStorage.setItem("mw_self_stream_warn", "off");
    if (!isSplitWindow) {{
      const desired = {stream_settings_json};
      desired.others_off = wantsOthersOff();
      localStorage.setItem("mw-streaming-settings", JSON.stringify(desired));
      if (ctx.certSha256) {{
        const previous = localStorage.getItem("mw-hl-cert");
        if (previous && previous !== ctx.certSha256) localStorage.removeItem("mw-hl-bind:mw-bind-v1");
        localStorage.setItem("mw-hl-cert", ctx.certSha256);
      }}
    }}
  }} catch (_) {{}}

  const mediaPort = ctx.mediaPort;
  if (mediaPort > 0 && typeof RTCPeerConnection === "function") {{
    const proto = RTCPeerConnection.prototype;
    const origAdd = proto.addIceCandidate;
    const injected = new WeakSet();
    proto.addIceCandidate = function(cand) {{
      const res = origAdd.apply(this, arguments);
      if (cand && typeof cand.candidate === "string" && cand.candidate.length > 0 && !injected.has(this)) {{
        injected.add(this);
        const extra = {{
          candidate: "candidate:999 1 UDP 2130706430 127.0.0.1 " + mediaPort + " typ host",
          sdpMid: cand.sdpMid || "0",
          sdpMLineIndex: cand.sdpMLineIndex != null ? cand.sdpMLineIndex : 0
        }};
        try {{
          Promise.resolve(origAdd.call(this, extra)).catch(function() {{}});
        }} catch (_) {{}}
      }}
      return res;
    }};
  }}

  const {{ safePin, hostName }} = ctx;

  function postWindowAction(action, fields = {{}}) {{
    return fetch("/__homelook__/window", {{
      method: "POST",
      headers: {{ "Content-Type": "application/json", "X-HomeLook-Window": ctx.windowToken }},
      body: JSON.stringify({{ ...fields, action, windowLabel: ctx.windowLabel }})
    }}).then(r => r.json()).catch(() => null);
  }}

  async function refreshSplitStatus() {{
    const result = await postWindowAction("split_status");
    if (typeof result?.open === "boolean") splitOpen = result.open;
    return splitOpen;
  }}

  window.__HOMELOOK_CONFIGURE_BACKEND__ = backend => {{
    const launch = backend?.launchApp;
    if (typeof launch !== "function") return;
    backend.launchApp = async function(host, id, settings = {{}}) {{
      if (isSplitWindow) {{
        if (splitFailed) return {{ status: "dual_unavailable" }};
        const result = await launch.call(this, host, id, {{
          ...settings, standby: true, session_slot: 1,
          client_uniqueid: backend.clientUniqueIdForSlot(1), others_off: false
        }});
        if (result?.status === "dual_unavailable") {{
          splitFailed = true;
          void postWindowAction("split_failed");
          onSplitFailure?.();
        }}
        return result;
      }}
      if (splitOpen && await refreshSplitStatus()) {{
        settings = {{
          ...settings, standby: true, session_slot: 0,
          client_uniqueid: backend.clientUniqueIdForSlot(0), others_off: false
        }};
      }} else {{
        const isVirtualTarget = Boolean(
          cachedDisplays.some(card => String(card.id) === String(id) && card.virtual)
          || String(id) === "1000"
          || (() => {{
            const currentApp = window.__HOMELOOK_APP__;
            const models = currentApp?.hostListView?.appsByHost?.[nativeHostUuid]?.apps
              || (currentApp?._selectedHost?.uuid === nativeHostUuid ? currentApp._selectedHost.apps : null)
              || (currentApp?._lastStreamHost?.uuid === nativeHostUuid ? currentApp._lastStreamHost.apps : null);
            const model = Array.isArray(models) ? models.find(a => String(a.id) === String(id)) : null;
            return model?.isMadeForStream === true
              || model?.device?.key === "moonlightweb-virtual-display"
              || model?.device?.display === "virtual"
              || (currentApp?._lastStreamApp && String(currentApp._lastStreamApp.id) === String(id)
                && currentApp._lastStreamApp.isMadeForStream === true);
          }})()
        );
        settings = {{ ...settings, others_off: privacyModeActive && (hasVirtualCard || isVirtualTarget) }};
      }}
      return launch.call(this, host, id, settings);
    }};
    if (!isSplitWindow) return;

    const quit = backend.quitApp;
    if (typeof quit === "function") {{
      backend.quitApp = function(host, settings = {{}}) {{
        if (splitFailed) return Promise.resolve();
        return quit.call(this, host, {{
          ...settings, session_slot: 1, client_uniqueid: backend.clientUniqueIdForSlot(1)
        }});
      }};
    }}
    const beaconBodies = backend.quitBeaconBodies;
    if (typeof beaconBodies === "function") {{
      backend.quitBeaconBodies = function(...args) {{
        if (splitFailed) return [];
        return beaconBodies.apply(this, args).filter(body => body && body.session_slot === 1);
      }};
    }}
  }};

  function initShell() {{
    if (document.getElementById("homelook-veil")) return;

    const veil = document.createElement("div");
    veil.id = "homelook-veil";
    veil.innerHTML = `
      <div class="hl-veil-card">
        <div class="hl-spinner" id="hl-veil-spinner"></div>
        <div class="hl-veil-title" id="hl-veil-title">正在连接远程桌面</div>
        <div class="hl-veil-sub" id="hl-veil-sub"></div>
        <div class="hl-veil-actions" id="hl-veil-actions" style="display:none">
          <button type="button" class="hl-vbtn hl-vbtn-primary" id="hl-btn-retry">重试</button>
          <button type="button" class="hl-vbtn" id="hl-btn-close">关闭</button>
        </div>
      </div>`;
    document.body.appendChild(veil);
    document.getElementById("hl-veil-sub").textContent = hostName + " · 正在建立媒体通道";
    document.getElementById("hl-btn-retry").onclick = () => location.reload();
    document.getElementById("hl-btn-close").onclick = () => void postWindowAction("close");

    const zone = document.createElement("div");
    zone.id = "homelook-capsule-zone";
    zone.innerHTML = `
      <div class="hl-capsule-handle"></div>
      <div id="homelook-capsule">
        <button type="button" class="hl-cap-btn hl-cap-host" id="hl-cap-host" aria-controls="hl-stream-popover" aria-expanded="false" aria-label="串流设置"></button>
        <button type="button" class="hl-cap-btn" id="hl-cap-screen" style="display:none">切屏</button>
        <button type="button" class="hl-cap-btn" id="hl-cap-split" style="display:none">分屏</button>
        <button type="button" class="hl-cap-btn" id="hl-cap-privacy">隐私屏</button>
        <button type="button" class="hl-cap-btn" id="hl-cap-lock">锁屏</button>
        <button type="button" class="hl-cap-btn" id="hl-cap-clip">剪贴板</button>
        <button type="button" class="hl-cap-btn" id="hl-cap-sound">声音</button>
        <button type="button" class="hl-cap-btn" id="hl-cap-cad">Ctrl+Alt+Del</button>
        <button type="button" class="hl-cap-btn" id="hl-cap-stats">统计</button>
        <button type="button" class="hl-cap-btn" id="hl-cap-mini">小窗</button>
        <button type="button" class="hl-cap-btn" id="hl-cap-fs">全屏</button>
        <button type="button" class="hl-cap-btn hl-cap-danger" id="hl-cap-quit">断开</button>
      </div>
      <div id="hl-stream-popover" hidden>
        <div class="hl-sp-grid">
          <label>画质<select id="hl-sp-quality">
            <option value="auto">自动</option><option value="smooth">流畅 10M</option>
            <option value="hd">高清 25M</option><option value="original">原画 50M</option>
            <option value="custom">自定义</option>
          </select></label>
          <label id="hl-sp-bitrate-field" hidden>码率 (Mbps)<input id="hl-sp-bitrate" type="number" min="5" max="150" step="1" required></label>
          <label>分辨率<select id="hl-sp-resolution">
            <option value="device">匹配窗口</option><option value="source">匹配源画面</option>
            <option value="1080p">1080P</option><option value="1440p">1440P</option><option value="2160p">2160P</option>
          </select></label>
          <label>帧率<select id="hl-sp-fps">
            <option value="0">自动</option><option value="30">30</option><option value="60">60</option>
            <option value="120">120</option><option value="144">144</option>
          </select></label>
          <label>画面缩放<select id="hl-sp-scale">
            <option value="contain">等比适应</option><option value="fill">铺满全屏</option>
          </select></label>
          <label>编码<select id="hl-sp-codec">
            <option value="auto">自动</option><option value="hevc">HEVC</option>
            <option value="av1">AV1</option><option value="h264">H.264</option>
          </select></label>
          <div class="hl-sp-toggles">
            <label><input id="hl-sp-chroma" type="checkbox">4:4:4</label>
            <label><input id="hl-sp-hdr" type="checkbox">HDR</label>
            <label><input id="hl-sp-mute" type="checkbox">被控端静音</label>
          </div>
        </div>
        <div class="hl-sp-actions">
          <button type="button" class="hl-cap-btn" id="hl-sp-cancel">取消</button>
          <button type="button" class="hl-cap-btn is-active" id="hl-sp-apply">应用</button>
        </div>
      </div>
      <div id="hl-perm-banner" role="status" hidden>
        对方 Mac 未开启「辅助功能」权限，鼠标键盘暂不可控 — 请在 Mac 端 HomeLook 点击「开启辅助功能」
        <button type="button" id="hl-perm-close" aria-label="关闭权限提示">×</button>
      </div>
      <div id="hl-toast" role="status" hidden></div>`;
    document.body.appendChild(zone);
    const hostButton = document.getElementById("hl-cap-host");
    hostButton.textContent = hostName;
    hostButton.title = hostName + " · 串流设置";
    if (ctx.controllerOs === "macos" || ctx.controllerOs === "windows") {{
      document.body.classList.add("hl-os-" + ctx.controllerOs);
    }}
    const crt = document.createElement("div");
    crt.id = "hl-crt-fx";
    crt.innerHTML = '<div class="hl-crt-beam"></div>';
    crt.setAttribute("aria-hidden", "true");
    document.body.appendChild(crt);
    crt.onanimationend = event => {{
      if (event.target === crt) crt.classList.remove("is-playing");
    }};
    function playCrtTransition() {{
      crt.classList.remove("is-playing");
      void crt.offsetWidth;
      crt.classList.add("is-playing");
    }}

    const privacyButton = document.getElementById("hl-cap-privacy");
    const splitButton = document.getElementById("hl-cap-split");
    const permBanner = document.getElementById("hl-perm-banner");
    const toast = document.getElementById("hl-toast");
    privacyButton.hidden = isSplitWindow;
    document.getElementById("hl-cap-cad").hidden = ctx.remoteOs === "macos";
    let permDismissed = false;
    document.getElementById("hl-perm-close").onclick = () => {{
      permDismissed = true;
      permBanner.hidden = true;
    }};
    let toastTimer;
    function showToast(text) {{
      toast.textContent = text;
      toast.hidden = false;
      clearTimeout(toastTimer);
      toastTimer = setTimeout(() => {{ toast.hidden = true; }}, 2200);
    }}
    function refreshPermissionBanner(app) {{
      const currentHost = app?.hostListView?.hosts?.find?.(host => host.uuid === nativeHostUuid);
      const permission = app?._selectedHost?.nativeDisplay?.input_permission
        ?? currentHost?.nativeDisplay?.input_permission
        ?? app?._lastStreamHost?.nativeDisplay?.input_permission;
      if (permission === true) permDismissed = false;
      permBanner.hidden = permDismissed || !(permission === false
        || (permission !== true && ctx.remoteOs === "macos" && ctx.inputPermissionOk === false));
    }}
    function refreshPrivacyButton() {{
      privacyButton.classList.toggle("is-active", privacyModeActive);
      privacyButton.setAttribute("aria-pressed", String(privacyModeActive));
    }}
    function syncOthersOff(app) {{
      const enabled = wantsOthersOff();
      try {{
        const settings = JSON.parse(localStorage.getItem("mw-streaming-settings") || "{{}}");
        settings.others_off = enabled;
        localStorage.setItem("mw-streaming-settings", JSON.stringify(settings));
      }} catch (_) {{}}
      if (app?._lastStreamingSettings) app._lastStreamingSettings.others_off = enabled;
      refreshPrivacyButton();
    }}
    async function setPrivacyCurtain(app, enabled, previous = privacyModeActive) {{
      privacyChanging = true;
      if (enabled) {{
        privacyModeActive = true;
        refreshPrivacyButton();
        playCrtTransition();
      }}
      const res = await postWindowAction("set_privacy_curtain", {{ enabled }});
      privacyChanging = false;
      const confirmed = Boolean(res?.ok && (typeof res.curtainActive !== "boolean" || res.curtainActive === enabled));
      if (!confirmed) {{
        privacyModeActive = previous;
        syncOthersOff(app);
        showToast(enabled ? "无法开启隐私屏" : "无法关闭隐私屏");
        return false;
      }}
      curtainActive = enabled;
      privacyModeActive = enabled;
      if (enabled) nextPrivacyPoll = Date.now() + 4000;
      syncOthersOff(app);
      return true;
    }}

    let privacyBootstrapPending = false;
    let nextPrivacyPoll = Date.now() + 4000;
    let lastPhysicalDisplayId = null;
    let splitDisplayId = null;
    let nextSplitPoll = 0;
    const launchTimeout = 30000;
    const connectTimeout = 25000;
    const firstFrameWait = 30000;
    const bootstrapDeadline = Date.now() + launchTimeout;
    const triedDisplayIds = new Set();
    let pinSubmitted = false;
    let launchAttemptAt = 0;
    let fallbackAttemptAt = 0;
    let displayListEnteredAt = 0;
    let everStreamed = false;
    let switchingScreen = false;
    let stoppingStream = false;
    let closingSent = false;
    let currentDisplayIdx = 0;
    let queuedDisplayId = null;
    let ignoredView = null;
    let activeViewRef = null;
    let streamViewEnteredAt = 0;
    let viewConnectedAt = 0;
    let viewGapStartedAt = 0;
    let relaunchStartedAt = 0;
    let reconnectViewCount = 0;
    let launchEpoch = 0;
    let lastLaunchEpoch = 0;
    let pendingSwitch = null;
    const guardedApps = new WeakSet();
    const scaledViews = new WeakSet();
    let draftStreamSettings = ctx.rawStreamSettings || {{}};
    let displayScale;
    const popover = document.getElementById("hl-stream-popover");
    const applyButton = document.getElementById("hl-sp-apply");
    popover.onkeydown = popover.onkeyup = event => event.stopPropagation();
    const fields = Object.fromEntries(Object.entries({{
      quality_preset: "quality", bitrate_mbps: "bitrate", resolution: "resolution",
      fps: "fps", scale_mode: "scale", video_codec: "codec", chroma_444: "chroma",
      hdr: "hdr", mute_host_audio: "mute",
    }}).map(([key, id]) => [key, document.getElementById("hl-sp-" + id)]));
    const toggleFields = ["chroma_444", "hdr", "mute_host_audio"];
    function applyDisplayScale(mode) {{
      displayScale = mode === "fill" ? "fill" : "contain";
      try {{ localStorage.setItem("mw-hl-display-scale", displayScale); }} catch (_) {{}}
      document.body.classList.toggle("hl-scale-fill", displayScale === "fill");
      window.__HOMELOOK_APP__?.streamView?._invalidateMediaRect?.();
    }}
    applyDisplayScale(draftStreamSettings.scale_mode);

    function refreshBitrateField() {{
      document.getElementById("hl-sp-bitrate-field").hidden = fields.quality_preset.value !== "custom";
    }}
    fields.quality_preset.onchange = refreshBitrateField;
    function closePopover() {{
      popover.hidden = true;
      zone.classList.remove("is-pinned");
      hostButton.setAttribute("aria-expanded", "false");
      window.__HOMELOOK_APP__?.streamView?._refocusCapture?.();
    }}
    hostButton.onclick = () => {{
      if (applyButton.disabled) return;
      if (!popover.hidden) return closePopover();
      for (const [key, field] of Object.entries(fields)) {{
        if (toggleFields.includes(key)) field.checked = Boolean(draftStreamSettings[key]);
        else field.value = String(draftStreamSettings[key] ?? "");
      }}
      fields.scale_mode.value = displayScale;
      refreshBitrateField();
      popover.hidden = false;
      zone.classList.add("is-pinned");
      hostButton.setAttribute("aria-expanded", "true");
      fields.quality_preset.focus();
    }};
    document.getElementById("hl-sp-cancel").onclick = () => {{
      if (!applyButton.disabled) closePopover();
    }};
    applyButton.onclick = async () => {{
      if (applyButton.disabled) return;
      const nextSettings = {{ ...draftStreamSettings }};
      for (const [key, field] of Object.entries(fields)) {{
        nextSettings[key] = toggleFields.includes(key) ? field.checked : field.value;
      }}
      nextSettings.fps = Number(nextSettings.fps);
      nextSettings.bitrate_mbps = Number(nextSettings.bitrate_mbps);
      if (nextSettings.quality_preset === "custom" && !fields.bitrate_mbps.reportValidity()) return;
      const coreChanged = Object.keys(fields).some(key =>
        key !== "scale_mode" && nextSettings[key] !== draftStreamSettings[key]);
      if (!coreChanged && nextSettings.scale_mode === displayScale) return closePopover();
      const app = window.__HOMELOOK_APP__;
      if (coreChanged && (!canSwitch(app) || openingSplit)) return showToast("请在画面稳定后重试");

      const previousScale = displayScale;
      applyButton.disabled = true;
      applyDisplayScale(nextSettings.scale_mode);
      const patch = !coreChanged
        ? {{ scale_mode: nextSettings.scale_mode }}
        : Object.fromEntries(Object.keys(fields).map(key => [key, nextSettings[key]]));
      const res = await postWindowAction("save_stream_settings", {{ settings: patch }});
      applyButton.disabled = false;
      if (!res?.ok) {{
        applyDisplayScale(previousScale);
        return showToast(coreChanged ? "保存串流设置失败" : "保存缩放模式失败");
      }}
      draftStreamSettings = res.streamSettings || {{ ...draftStreamSettings, ...patch }};
      closePopover();
      if (!coreChanged) {{
        showToast("已应用");
        return;
      }}

      const settings = {{ ...app._lastStreamingSettings, ...res.moonlight, others_off: wantsOthersOff() }};
      if (typeof window.__HOMELOOK_CLAMP_STREAM_SETTINGS__ === "function") {{
        try {{
          await window.__HOMELOOK_CLAMP_STREAM_SETTINGS__(settings, app._lastStreamHost, app);
        }} catch (_) {{}}
      }}
      try {{ localStorage.setItem("mw-streaming-settings", JSON.stringify(settings)); }} catch (_) {{}}
      // Recompute the native launch fields that are normally resolved by launchApp.
      app._fpsAuto = draftStreamSettings.fps === 0;
      delete settings.stream_fps_max;
      app._applyResolvedFps?.(settings);
      const size = window.__HOMELOOK_RESOLVE_STREAM_SIZE__?.({{
        mode: settings.stream_resolution,
        height: settings.stream_height,
      }}, {{
        nativeHost: true,
        virtualDisplay: app._lastStreamApp?.isMadeForStream === true,
      }});
      if (size) {{
        const bounded = app._applyPixelBudget?.(settings, size, settings.stream_resolution, app._fpsAuto) || size;
        app._applyResolvedSize?.(settings, bounded);
        app._sizeFollowsScreen = size.followsScreen && app._lastStreamApp?.isGamescope !== true;
      }}
      if (app._lastStreamingSettings) Object.assign(app._lastStreamingSettings, settings);
      else app._lastStreamingSettings = settings;
      if (!settings.stream_fps_max) delete app._lastStreamingSettings.stream_fps_max;
      app._degradeOverrides = null;
      if (closingSent || app.state !== "streaming") {{
        showToast("已保存串流设置");
        return;
      }}
      const index = app._transportIndex || 0;
      const seamless = !isSplitWindow && !splitOpen && !privacyModeActive && app._dualSupported !== false
        && !app._relaunching && !app._standbyView && !app._standbyLaunching && typeof app._seamlessRelaunch === "function";
      showToast("正在应用串流参数并重连");
      try {{
        const relaunch = seamless ? app._seamlessRelaunch(index) : app._relaunchTransport?.(index);
        scheduleTick();
        await relaunch;
        showToast(app.state === "streaming" ? "已应用" : "串流设置已保存，重连未完成");
      }} catch (_) {{
        showToast("串流设置已保存，重新连接失败");
      }}
    }};

    refreshPrivacyButton();
    refreshPermissionBanner(window.__HOMELOOK_APP__);

    function showVeil(title, sub, showErrorActions) {{
      const t = document.getElementById("hl-veil-title");
      const s = document.getElementById("hl-veil-sub");
      const sp = document.getElementById("hl-veil-spinner");
      const act = document.getElementById("hl-veil-actions");
      if (t) t.textContent = title;
      if (s) s.textContent = sub || "";
      if (sp) sp.style.display = showErrorActions ? "none" : "block";
      if (act) act.style.display = showErrorActions ? "flex" : "none";
      veil.classList.remove("is-hidden");
    }}

    function hideVeil() {{
      veil.classList.add("is-hidden");
    }}

    function queryDisplayCards(app) {{
      const nativeSelector = '#view-hosts .host-card[data-uuid="moonlightweb-native-host"]';
      const appHostUuid = app._nav?.mainState?.hostUuid;
      if (app.state === "app_list" && appHostUuid && appHostUuid !== nativeHostUuid) return [];
      const cardSelector = " .app-card:not(.app-card--off)";
      const roots = app.state === "app_list"
        ? ["#view-apps", "#main-content .apps-grid", nativeSelector]
        : [nativeSelector];
      const models = app.hostListView?.appsByHost?.[nativeHostUuid]?.apps
        || (app._selectedHost?.uuid === nativeHostUuid ? app._selectedHost.apps : null)
        || (app._lastStreamHost?.uuid === nativeHostUuid ? app._lastStreamHost.apps : null);

      for (const root of roots) {{
        const displays = [];
        for (const el of document.querySelectorAll(root + cardSelector)) {{
          const hostCard = el.closest(".host-card");
          if (hostCard && hostCard.getAttribute("data-uuid") !== nativeHostUuid) continue;
          const id = el.getAttribute("data-app-id");
          if (!id) continue;
          const model = Array.isArray(models) ? models.find(a => String(a.id) === String(id)) : null;
          if (model && ((!model.device && !model.isMadeForStream) || model.isHostApp)) continue;
          const name = el.querySelector(".app-card-name")?.textContent?.trim() || "";
          const virtual = Boolean(model?.isMadeForStream || model?.device?.key === "moonlightweb-virtual-display"
            || model?.device?.display === "virtual"
            || model?.device?.virtual === true
            || /moonlightweb\s+virtual|vdd\s+by\s+mtt|virtual[\s_-]*(desktop|display|monitor|screen)|虚拟(?:桌面|显示器|屏幕)/i.test(name));
          if (el.querySelector(".app-card-image img")) continue;
          if (!el.querySelector(".app-card-image--host") && !virtual) continue;
          displays.push({{ id, label: name || "屏幕", virtual, el }});
        }}
        if (displays.length) return displays.sort((a, b) => Number(a.virtual) - Number(b.virtual));
      }}
      return [];
    }}

    function physicalDisplaysOf(list = cachedDisplays) {{
      return list.filter(card => !card.virtual);
    }}

    function refreshScreenButton() {{
      const btn = document.getElementById("hl-cap-screen");
      if (!btn) return;
      const physicals = physicalDisplaysOf();
      const activeCard = cachedDisplays[currentDisplayIdx];
      const rawIdx = physicals.findIndex(card => card.id === activeCard?.id);
      const physIdx = rawIdx >= 0 ? rawIdx : 0;
      splitButton.style.display = !isSplitWindow && !privacyModeActive && ctx.controllerMonitors >= 2 && physicals.length >= 2
        ? "inline-flex" : "none";
      if (!privacyModeActive && physicals.length > 1) {{
        btn.style.display = "inline-flex";
        btn.textContent = "切屏 (" + (physIdx + 1) + "/" + physicals.length + ")";
      }} else {{
        btn.style.display = "none";
      }}
    }}

    function installLaunchGuards(app) {{
      if (guardedApps.has(app)) return;
      guardedApps.add(app);

      // MoonlightWeb's async methods keep their receiver across awaits.
      function guardedReceiver(isCurrent, epoch) {{
        return new Proxy(app, {{
          get(target, key, receiver) {{
            if (key === "_homeLookMayQuitAbortedLaunch") return epoch === lastLaunchEpoch;
            if (!isCurrent()) {{
              if (key === "_startupAborted") return true;
              if (key === "streamView" || key === "hostListView") return null;
            }}
            const value = Reflect.get(target, key, receiver);
            if (typeof value !== "function") return value;
            return (...args) => {{
              if (isCurrent()) return value.apply(receiver, args);
            }};
          }},
          set(target, key, value) {{
            return !isCurrent() || Reflect.set(target, key, value);
          }}
        }});
      }}

      const launch = app.launchApp;
      if (typeof launch === "function") {{
        app.launchApp = function(...args) {{
          if (app.state === "launching" || app.state === "streaming") {{
            return launch.apply(this, args);
          }}
          const epoch = ++launchEpoch;
          lastLaunchEpoch = epoch;
          return launch.apply(guardedReceiver(() => epoch === launchEpoch, epoch), args);
        }};
      }}
      const relaunch = app._doRelaunchTransport;
      if (typeof relaunch === "function") {{
        app._doRelaunchTransport = async function(...args) {{
          const epoch = launchEpoch;
          const isCurrent = () => epoch === launchEpoch;
          if (isCurrent()) {{
            relaunchStartedAt = Date.now();
            viewGapStartedAt = Date.now();
          }}
          const result = await relaunch.apply(guardedReceiver(isCurrent, epoch), args);
          return isCurrent() ? result : null;
        }};
      }}
      const seamless = app._seamlessRelaunch;
      if (typeof seamless === "function") {{
        app._seamlessRelaunch = function(index) {{
          if (isSplitWindow || splitOpen || openingSplit || privacyModeActive) {{
            return app._relaunchTransport?.(index);
          }}
          return seamless.call(this, index);
        }};
      }}
      const restore = app._restoreLiveQuality;
      if (typeof restore === "function") {{
        app._restoreLiveQuality = function(...args) {{
          const result = restore.apply(this, args);
          if (!isSplitWindow && this._lastStreamingSettings) {{
            this._lastStreamingSettings.others_off = wantsOthersOff();
          }}
          return result;
        }};
      }}
    }}

    async function stopStream(app) {{
      const view = app.streamView;
      const wasIgnored = view === ignoredView;
      ignoredView = view || ignoredView;
      ++launchEpoch;
      app._relaunching = false;
      try {{
        if (view && !wasIgnored) await view.quit?.({{ silent: true }});
      }} catch (_) {{}}
      if (!view || wasIgnored || app.state === "launching" || app.state === "streaming") {{
        try {{
          await app._abortStreamStartup?.();
        }} catch (_) {{}}
      }}
    }}

    function stopForRecovery(app) {{
      if (stoppingStream) return;
      stoppingStream = true;
      void stopStream(app).finally(() => {{ stoppingStream = false; }});
    }}

    function launchDisplay(cards, display, now, isFallback = false) {{
      cachedDisplays = cards;
      currentDisplayIdx = cards.indexOf(display);
      refreshScreenButton();
      triedDisplayIds.add(display.id);
      queuedDisplayId = null;
      launchAttemptAt = now;
      fallbackAttemptAt = isFallback ? now : 0;
      activeViewRef = null;
      streamViewEnteredAt = viewConnectedAt = viewGapStartedAt = relaunchStartedAt = 0;
      reconnectViewCount = 0;
      if (!display.virtual) lastPhysicalDisplayId = display.id;
      showVeil("正在开启桌面画面", display.label, false);
      display.el.click();
    }}

    function recoverDisplay(app, now) {{
      if (isSplitWindow) {{
        stopWatchdog();
        showVeil("无法建立分屏画面", "请检查网络后重试", true);
        stopForRecovery(app);
        return;
      }}
      const latest = queryDisplayCards(app);
      const physicalStillPresent = latest.length === 0 || latest.some(card => !card.virtual);
      const cards = physicalStillPresent
        ? [...latest, ...cachedDisplays.filter(card => !latest.some(other => other.id === card.id))]
        : latest;
      const untried = cards.filter(card => !triedDisplayIds.has(card.id) && card.id !== queuedDisplayId);
      const allowVirtual = privacyModeActive || !cards.some(card => !card.virtual);
      const allowPhysical = !privacyModeActive || (curtainActive && !hasVirtualCard);
      const next = (allowVirtual && untried.find(card => card.virtual))
        || (allowPhysical && untried.find(card => !card.virtual));
      if (next) {{
        fallbackAttemptAt = now;
        queuedDisplayId = next.id;
        showVeil("正在开启桌面画面", next.label, false);
      }} else {{
        stopWatchdog();
        showVeil("建立桌面画面失败", "请检查网络或编解码状态后重试", true);
      }}
      stopForRecovery(app);
    }}

    function fastSwitchDisplay(app, nextCard, forceInPlace = false) {{
      const nextModel = (app?._selectedHost?.apps || app?._lastStreamHost?.apps)
        ?.find(a => String(a.id) === String(nextCard.id))
        || app?.hostListView?.appsByHost?.[nativeHostUuid]?.apps?.find(a => String(a.id) === String(nextCard.id));
      function applyLaunchOverrides() {{
        lastLaunchEpoch = ++launchEpoch;
        app._lastStreamApp = nextModel;
        if (app._lastStreamingSettings) app._lastStreamingSettings.others_off = wantsOthersOff();
        currentDisplayIdx = cachedDisplays.findIndex(card => card.id === nextCard.id);
        refreshScreenButton();
      }}

      const index = app._transportIndex || 0;
      if (!forceInPlace && !isSplitWindow && !splitOpen && !openingSplit && !privacyModeActive
          && app.state === "streaming" && app._dualSupported !== false
          && typeof app._seamlessRelaunch === "function"
          && !app._standbyView && !app._standbyLaunching && nextModel) {{
        pendingSwitch = {{ view: app.streamView, app: app._lastStreamApp, index: currentDisplayIdx }};
        applyLaunchOverrides();
        scheduleTick();
        showToast("正在切换至 " + nextCard.label);
        void Promise.resolve(app._seamlessRelaunch(index)).catch(() => {{
          if (pendingSwitch && app.state === "streaming") fastSwitchDisplay(app, nextCard, true);
        }});
        return;
      }}
      if (app.state === "streaming" && typeof app._relaunchTransport === "function" && nextModel) {{
        pendingSwitch = null;
        switchingScreen = true;
        launchAttemptAt = relaunchStartedAt = Date.now();
        triedDisplayIds.clear();
        triedDisplayIds.add(nextCard.id);
        applyLaunchOverrides();
        scheduleTick();
        showToast("正在切换至 " + nextCard.label);
        void app._relaunchTransport(index);
        return;
      }}
      switchingScreen = true;
      launchAttemptAt = Date.now();
      fallbackAttemptAt = 0;
      triedDisplayIds.clear();
      queuedDisplayId = nextCard.id;
      scheduleTick();
      showVeil("正在切换屏幕", nextCard.label, false);
      stopForRecovery(app);
    }}

    function canSwitch(app) {{
      return app?.state === "streaming" && !closingSent && !switchingScreen && !pendingSwitch
        && !privacyChanging && !applyButton.disabled && !app._relaunching && !app._standbyView && !app._standbyLaunching;
    }}

    document.getElementById("hl-cap-screen").onclick = async () => {{
      const app = window.__HOMELOOK_APP__;
      const physicals = physicalDisplaysOf();
      if (!canSwitch(app) || physicals.length < 2 || openingSplit) return;
      if (privacyModeActive) return showToast("关闭隐私屏后即可切屏");
      if (splitOpen) await refreshSplitStatus();
      const nextPhysicals = physicalDisplaysOf();
      if (!canSwitch(app) || openingSplit || privacyModeActive || nextPhysicals.length < 2) return;
      const activeCard = cachedDisplays[currentDisplayIdx];
      const rawIdx = nextPhysicals.findIndex(card => card.id === activeCard?.id);
      const physIdx = rawIdx >= 0 ? rawIdx : 0;
      fastSwitchDisplay(app, nextPhysicals[(physIdx + 1) % nextPhysicals.length]);
    }};

    splitButton.onclick = async () => {{
      const app = window.__HOMELOOK_APP__;
      if (ctx.controllerMonitors < 2) return showToast("控制端仅有一台显示器，无法开启分屏");
      const physicals = physicalDisplaysOf();
      if (isSplitWindow || openingSplit || !canSwitch(app) || physicals.length < 2) return;
      if (privacyModeActive) return showToast("关闭隐私屏后即可分屏");
      openingSplit = true;
      try {{
        await refreshSplitStatus();
        const activeCard = cachedDisplays[currentDisplayIdx];
        const nextPhysicals = physicalDisplaysOf();
        const display = (splitOpen && nextPhysicals.find(card => card.id === splitDisplayId))
          || nextPhysicals.find(card => card.id !== activeCard?.id);
        if (!display) {{
          showToast("被控端仅有一台物理显示器，无法开启分屏");
          return;
        }}
        if (!splitOpen && app._activeSlot === 1) {{
          // The upstream seamless switch can leave the primary on slot 1.
          // Move it back before reserving slot 1 for the second window.
          await app._relaunchTransport?.(app._transportIndex || 0);
          if (app.state !== "streaming" || app._activeSlot !== 0) {{
            showToast("当前画面无法开启分屏");
            return;
          }}
        }}
        const result = await postWindowAction("open_split", {{ display_id: display.id, display_name: display.label }});
        if (result?.ok) {{
          splitOpen = true;
          splitDisplayId = display.id;
        }} else {{
          if (result?.single_monitor) {{
            void syncWindowState();
            showToast("控制端仅有一台显示器，无法开启分屏");
          }} else {{
            showToast(result?.split_busy ? "请先关闭当前分屏窗口" : "无法打开分屏窗口");
          }}
        }}
      }} catch (_) {{
        showToast("无法打开分屏窗口");
      }} finally {{
        openingSplit = false;
      }}
    }};

    privacyButton.onclick = async () => {{
      const app = window.__HOMELOOK_APP__;
      if (isSplitWindow) return;
      if (splitOpen && !openingSplit) await refreshSplitStatus();
      if (splitOpen || openingSplit) {{
        showToast("关闭分屏窗口后即可开启隐私屏");
        return;
      }}
      if (!canSwitch(app)) return;
      const updated = queryDisplayCards(app);
      const enabled = !privacyModeActive;
      const current = cachedDisplays[currentDisplayIdx];
      let cards = updated.length ? updated : cachedDisplays;
      let target = null;
      if (enabled) {{
        pendingPhysicalReturn = false;
        target = cards.find(card => card.virtual);
        hasVirtualCard = Boolean(target);
        if (current && !current.virtual) lastPhysicalDisplayId = current.id;
      }} else if (current?.virtual) {{
        // A powered-off physical display may be absent from the latest list.
        cards = [...cards, ...cachedDisplays.filter(card => !cards.some(next => next.id === card.id))];
        target = cards.find(card => card.id === lastPhysicalDisplayId && !card.virtual)
          || cards.find(card => !card.virtual) || current;
      }}
      if (!await setPrivacyCurtain(app, enabled) || closingSent) return;
      if (target) {{
        cachedDisplays = cards;
        fastSwitchDisplay(app, target, true);
      }} else {{
        showToast(enabled ? "已开启隐私屏保护" : "已关闭隐私屏");
      }}
    }};

    function isAppModelVirtual(model) {{
      return Boolean(model?.isMadeForStream || model?.device?.key === "moonlightweb-virtual-display"
        || model?.device?.display === "virtual" || model?.device?.virtual === true);
    }}

    function exitPrivacyToPhysical(app, toastText) {{
      curtainActive = false;
      privacyModeActive = false;
      const current = cachedDisplays[currentDisplayIdx];
      syncOthersOff(app);
      refreshScreenButton();
      const onVirtual = Boolean(current?.virtual || isAppModelVirtual(app?._lastStreamApp)
        || String(app?._lastStreamApp?.id ?? "") === "1000");
      if (onVirtual && !closingSent) {{
        if (!canSwitch(app)) {{
          pendingPhysicalReturn = true;
          if (toastText) showToast(toastText);
          return;
        }}
        pendingPhysicalReturn = false;
        const updated = queryDisplayCards(app);
        const baseCards = updated.length ? updated : cachedDisplays;
        const cards = [...baseCards, ...cachedDisplays.filter(card => !baseCards.some(next => next.id === card.id))];
        const target = cards.find(card => card.id === lastPhysicalDisplayId && !card.virtual)
          || cards.find(card => !card.virtual);
        if (target) {{
          cachedDisplays = cards;
          fastSwitchDisplay(app, target, true);
        }}
      }}
      if (toastText) showToast(toastText);
    }}

    document.getElementById("hl-cap-lock").onclick = async () => {{
      const result = await postWindowAction("lock_remote");
      if (result?.ok && !isSplitWindow && result.curtainActive === false && privacyModeActive) {{
        exitPrivacyToPhysical(window.__HOMELOOK_APP__, null);
      }}
      showToast(result?.ok ? "已锁定远程主机" : "远程锁屏失败");
    }};

    document.getElementById("hl-cap-clip").onclick = async () => {{
      const sv = window.__HOMELOOK_APP__?.streamView;
      if (!sv?._clipboardEnabled || typeof sv.webrtc?.send !== "function") {{
        return showToast("当前连接未启用剪贴板");
      }}
      const result = await postWindowAction("read_clipboard");
      if (!result?.ok) return showToast("读取本地剪贴板失败");
      if (!result.text) return showToast("本地剪贴板没有文本");
      if (sv !== window.__HOMELOOK_APP__?.streamView) return;
      sv.webrtc.send({{ type: "clipboardpaste", text: result.text, injectCtrl: true }});
      sv._refocusCapture?.();
    }};

    document.getElementById("hl-cap-sound").onclick = () => {{
      const sv = window.__HOMELOOK_APP__ && window.__HOMELOOK_APP__.streamView;
      if (!sv || typeof sv.toggleMute !== "function") return;
      const muted = sv.toggleMute();
      const btn = document.getElementById("hl-cap-sound");
      if (btn) {{
        btn.textContent = muted ? "已静音" : "声音";
        btn.classList.toggle("is-muted", Boolean(muted));
      }}
      if (typeof sv._refocusCapture === "function") sv._refocusCapture();
    }};

    document.getElementById("hl-cap-cad").onclick = () => {{
      const sv = window.__HOMELOOK_APP__ && window.__HOMELOOK_APP__.streamView;
      if (sv && sv.webrtc && typeof sv.webrtc.send === "function") {{
        sv.webrtc.send({{ type: "secureattention" }});
      }}
      if (sv && typeof sv._refocusCapture === "function") sv._refocusCapture();
    }};

    document.getElementById("hl-cap-stats").onclick = () => {{
      const sv = window.__HOMELOOK_APP__ && window.__HOMELOOK_APP__.streamView;
      if (sv && typeof sv._toggleStatsFromMenu === "function") {{
        sv._toggleStatsFromMenu();
      }}
      if (sv && typeof sv._refocusCapture === "function") sv._refocusCapture();
    }};

    const fullscreenButton = document.getElementById("hl-cap-fs");
    const miniButton = document.getElementById("hl-cap-mini");
    let windowStateRequest = 0;
    let resizeTimer;
    let viewportTimers = [];
    function refreshViewport() {{
      const app = window.__HOMELOOK_APP__;
      app?.streamView?._invalidateMediaRect?.();
      app?._onClientScreenChanged?.(window.__HOMELOOK_DEVICE_PIXEL_SIZE__?.());
    }}
    function applyWindowState(state) {{
      if (!state?.ok) return;
      if (typeof state.controllerMonitors === "number") {{
        ctx.controllerMonitors = state.controllerMonitors;
        refreshScreenButton();
      }}
      if (typeof state.mini === "boolean") miniButton.classList.toggle("is-active", state.mini);
      if (state.streamSettings) {{
        draftStreamSettings = state.streamSettings;
        applyDisplayScale(draftStreamSettings.scale_mode);
      }}
      if (state.curtainActive === false && !privacyChanging && !isSplitWindow && privacyModeActive) {{
        exitPrivacyToPhysical(window.__HOMELOOK_APP__, "宿主已关闭隐私屏保护");
      }}
      if (typeof state.fullscreen === "boolean" && state.fullscreen !== globalThis.__HOMELOOK_FULLSCREEN__) {{
        globalThis.__HOMELOOK_FULLSCREEN__ = state.fullscreen;
        fullscreenButton.classList.toggle("is-active", state.fullscreen);
        for (const timer of viewportTimers) clearTimeout(timer);
        viewportTimers = [setTimeout(refreshViewport, 250), setTimeout(refreshViewport, 800)];
      }}
    }}
    async function syncWindowState() {{
      const request = ++windowStateRequest;
      const res = await postWindowAction("window_state");
      if (request === windowStateRequest) applyWindowState(res);
    }}
    window.addEventListener("resize", () => {{
      clearTimeout(resizeTimer);
      resizeTimer = setTimeout(syncWindowState, 100);
    }});
    async function toggleWindowMode(action) {{
      const res = await postWindowAction(action);
      if (res?.ok) {{
        ++windowStateRequest;
        applyWindowState(res);
      }}
    }}
    miniButton.onclick = () => toggleWindowMode("toggle_mini");
    fullscreenButton.onclick = () => toggleWindowMode("toggle_fullscreen");

    document.getElementById("hl-cap-quit").onclick = async () => {{
      switchingScreen = false;
      everStreamed = true;
      closingSent = true;
      stopWatchdog();
      showVeil("正在断开连接", "", false);
      const app = window.__HOMELOOK_APP__;
      const sv = app && app.streamView;
      try {{
        if (sv && typeof sv.quit === "function") {{
          await Promise.race([sv.quit({{ silent: true }}), new Promise(r => setTimeout(r, 900))]);
        }} else {{
          app?._abortStreamStartup?.();
          if (typeof window.__HOMELOOK_QUIT_HOST__ === "function") {{
            await Promise.race([window.__HOMELOOK_QUIT_HOST__(nativeHostUuid), new Promise(r => setTimeout(r, 900))]);
          }}
        }}
      }} catch (_) {{}}
      await postWindowAction("close");
    }};

    let tickTimer;
    let watchdogStopped = false;
    let hasLiveFrame = false;
    function stopWatchdog() {{
      watchdogStopped = true;
      clearTimeout(tickTimer);
    }}
    function scheduleTick() {{
      clearTimeout(tickTimer);
      if (watchdogStopped) return;
      const app = window.__HOMELOOK_APP__;
      const steady = hasLiveFrame && !switchingScreen && !pendingSwitch && !pendingPhysicalReturn
        && !app?._relaunching && !app?._standbyView && !app?._standbyLaunching;
      tickTimer = setTimeout(() => {{
        try {{
          tick();
        }} catch (_) {{
        }} finally {{
          scheduleTick();
        }}
      }}, steady ? 1000 : 150);
    }}
    function tick() {{
      const now = Date.now();
      const app = window.__HOMELOOK_APP__;
      const isStreaming = app?.state === "streaming";
      const inDisplayList = app?.state === "host_list" || app?.state === "app_list";
      const view = app?.streamView;
      refreshPermissionBanner(app);
      if (app) installLaunchGuards(app);
      if (privacyModeActive && !privacyChanging && !isSplitWindow && now >= nextPrivacyPoll) {{
        nextPrivacyPoll = now + 4000;
        void postWindowAction("window_state", {{ includeCurtain: true }}).then(applyWindowState);
      }}
      if (pendingPhysicalReturn && !privacyModeActive && !isSplitWindow && !closingSent && canSwitch(app)) {{
        exitPrivacyToPhysical(app, null);
      }}
      if (splitOpen && !openingSplit && now >= nextSplitPoll) {{
        nextSplitPoll = now + 1000;
        void refreshSplitStatus();
      }}
      if (view && !view._hlClipHooked && typeof view._applyHostClipboard === "function") {{
        view._hlClipHooked = true;
        const apply = view._applyHostClipboard.bind(view);
        view._applyHostClipboard = text => {{
          void postWindowAction("write_clipboard", {{ text }});
          return apply(text);
        }};
      }}
      if (view && !scaledViews.has(view) && typeof view._computeMediaRect === "function") {{
        scaledViews.add(view);
        const computeRect = view._computeMediaRect;
        view._computeMediaRect = function(el, ...args) {{
          if (displayScale === "fill") {{
            const rect = (el || this.videoEl || this.canvas)?.getBoundingClientRect?.();
            if (rect) return {{ left: rect.left, top: rect.top, width: rect.width, height: rect.height }};
          }}
          return computeRect.call(this, el, ...args);
        }};
        view._invalidateMediaRect?.();
      }}
      if (pendingSwitch && !app?._standbyLaunching && !app?._standbyView && !app?._relaunching) {{
        if (view === pendingSwitch.view) {{
          app._lastStreamApp = pendingSwitch.app;
          currentDisplayIdx = pendingSwitch.index;
          refreshScreenButton();
          showToast("切屏失败");
        }}
        pendingSwitch = null;
      }}
      const video = view?.videoEl;
      hasLiveFrame = isStreaming && queuedDisplayId === null && view && view !== ignoredView
        && (view._firstFrameRendered === true
          || (video?.readyState >= 2 && !video.paused && !video.ended && video.videoWidth > 0));
      if (hasLiveFrame) {{
        everStreamed = true;
        switchingScreen = false;
        fallbackAttemptAt = 0;
        ignoredView = null;
        activeViewRef = view;
        streamViewEnteredAt = now;
        viewConnectedAt = viewGapStartedAt = relaunchStartedAt = reconnectViewCount = 0;
        hideVeil();
        return;
      }}

      const input = document.getElementById("login-pin-input");
      const btn = document.getElementById("btn-login-unlock");
      if (safePin && !pinSubmitted && input && btn && !input.disabled) {{
        input.value = safePin;
        input.dispatchEvent(new Event("input", {{ bubbles: true }}));
        input.dispatchEvent(new Event("change", {{ bubbles: true }}));
        if (!btn.disabled) {{
          btn.click();
          pinSubmitted = true;
        }}
      }}
      if (queuedDisplayId !== null) {{
        if (inDisplayList && !stoppingStream) {{
          const cards = queryDisplayCards(app);
          const display = cards.find(card => card.id === queuedDisplayId);
          if (display) {{
            launchDisplay(cards, display, now, fallbackAttemptAt !== 0);
            return;
          }}
        }}
        if (now - (fallbackAttemptAt || launchAttemptAt) >= launchTimeout) recoverDisplay(app, now);
        return;
      }}

      if (isStreaming) {{
        if (view !== activeViewRef) {{
          activeViewRef = view;
          streamViewEnteredAt = view ? now : 0;
          viewConnectedAt = 0;
          if (view && view !== ignoredView) {{
            reconnectViewCount += 1;
            viewGapStartedAt = 0;
          }} else if (!view) {{
            viewGapStartedAt = now;
          }}
        }}
        if (view?.connected === true) {{
          if (!viewConnectedAt) viewConnectedAt = now;
          if (reconnectViewCount > 7 || now - viewConnectedAt >= firstFrameWait) recoverDisplay(app, now);
        }} else if (view) {{
          if (reconnectViewCount > 7 || now - streamViewEnteredAt >= connectTimeout) recoverDisplay(app, now);
        }} else {{
          if (!viewGapStartedAt) viewGapStartedAt = now;
          const gapStart = Math.max(viewGapStartedAt || now, relaunchStartedAt || 0);
          if (reconnectViewCount > 6 || now - gapStart >= connectTimeout) recoverDisplay(app, now);
        }}
        return;
      }}

      if (inDisplayList) {{
        if (everStreamed && !switchingScreen && !fallbackAttemptAt) {{
          if (!closingSent) {{
            closingSent = true;
            stopWatchdog();
            showVeil("远控已结束", "", false);
            void postWindowAction("close");
          }}
          return;
        }}
        if (launchAttemptAt) {{
          const listWait = switchingScreen || fallbackAttemptAt ? launchTimeout : 6000;
          if (now - (fallbackAttemptAt || launchAttemptAt) >= listWait) recoverDisplay(app, now);
          return;
        }}
        if (!displayListEnteredAt) displayListEnteredAt = now;
        const cards = queryDisplayCards(app);
        let display = isSplitWindow ? cards.find(card => String(card.id) === targetDisplayId) : cards[0];
        if (display && privacyModeActive && !curtainActive) {{
          if (privacyBootstrapPending) return;
          const virtual = cards.find(card => card.virtual);
          hasVirtualCard = Boolean(virtual);
          if (virtual) {{
            lastPhysicalDisplayId = cards.find(card => !card.virtual)?.id ?? null;
            display = virtual;
          }}
          syncOthersOff(app);
          privacyBootstrapPending = true;
          void setPrivacyCurtain(app, true, false).then(ok => {{
            privacyBootstrapPending = false;
            if (closingSent) return;
            if (ok) {{
              launchDisplay(cards, display, Date.now());
            }} else {{
              stopWatchdog();
              document.getElementById("hl-btn-retry").hidden = true;
              showVeil("无法开启隐私屏", "物理屏幕隐私保护未确认，已停止自动发起串流", true);
            }}
          }});
          return;
        }}
        if (display) {{
          launchDisplay(cards, display, now);
        }} else if (now - displayListEnteredAt >= 15000) {{
          stopWatchdog();
          showVeil("未检测到可用桌面显示器", "请确认被控端已连接显示器或已启用虚拟屏", true);
        }}
        return;
      }}

      const attemptExpired = launchAttemptAt > 0 && now - (fallbackAttemptAt || launchAttemptAt) >= launchTimeout;
      if (app?.state === "launching" && attemptExpired) {{
        recoverDisplay(app, now);
      }} else if (!launchAttemptAt && now >= bootstrapDeadline && !input?.disabled) {{
        stopWatchdog();
        showVeil("连接远程桌面超时", "请检查被控端的连接状态后重试", true);
      }}
    }}

    onSplitFailure = () => {{
      stopWatchdog();
      document.getElementById("hl-btn-retry").hidden = true;
      showVeil("无法开启分屏", "被控端当前仅允许单路画面，无法开启分屏", true);
    }};
    if (splitFailed) onSplitFailure();
    else {{
      void syncWindowState();
      scheduleTick();
    }}
  }}

  if (document.readyState === "loading") {{
    document.addEventListener("DOMContentLoaded", initShell, {{ once: true }});
  }} else {{
    initShell();
  }}
}})();"###,
    )
}

fn start_tls_loopback_proxy(
    app: AppHandle,
    meta: Arc<SessionProxyMeta>,
    (ipv4, ipv6): (TcpListener, Option<TcpListener>),
    upstream_port: u16,
    expected_sha256: [u8; 32],
) -> Result<JoinHandle<()>, String> {
    let verifier = Arc::new(PinnedSha256Verifier { expected_sha256 });
    let tls_cfg_http = rustls::ClientConfig::builder()
        .dangerous()
        .with_custom_certificate_verifier(Arc::clone(&verifier) as Arc<dyn ServerCertVerifier>)
        .with_no_client_auth();
    let tls_cfg_ws = Arc::new(
        rustls::ClientConfig::builder()
            .dangerous()
            .with_custom_certificate_verifier(verifier)
            .with_no_client_auth(),
    );
    let http_client = reqwest::Client::builder()
        .no_proxy()
        .use_preconfigured_tls(tls_cfg_http)
        .http1_only()
        .pool_max_idle_per_host(8)
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(35))
        .build()
        .map_err(|e| format!("初始化本地 HTTP 连接池失败: {e}"))?;

    Ok(tokio::spawn(async move {
        let connector = TlsConnector::from(tls_cfg_ws);
        let mut clients = JoinSet::new();
        loop {
            let accepted = tokio::select! {
                result = ipv4.accept() => result,
                result = async {
                    match &ipv6 {
                        Some(listener) => listener.accept().await,
                        None => std::future::pending().await,
                    }
                } => result,
                _ = clients.join_next(), if !clients.is_empty() => continue,
            };
            let Ok((client_sock, _)) = accepted else {
                tokio::time::sleep(Duration::from_millis(50)).await;
                continue;
            };
            let _ = client_sock.set_nodelay(true);
            let hc = http_client.clone();
            let conn = connector.clone();
            let app_c = app.clone();
            let meta_c = Arc::clone(&meta);
            clients.spawn(async move {
                let _ = handle_proxy_client(
                    client_sock,
                    hc,
                    conn,
                    "127.0.0.1",
                    upstream_port,
                    app_c,
                    meta_c,
                )
                .await;
            });
        }
    }))
}

async fn handle_proxy_client(
    mut client: TcpStream,
    http_client: reqwest::Client,
    connector: TlsConnector,
    upstream_host: &str,
    upstream_port: u16,
    app: AppHandle,
    meta: Arc<SessionProxyMeta>,
) -> Result<(), String> {
    let mut carry: Vec<u8> = Vec::with_capacity(8192);
    let mut tmp = [0u8; 4096];
    let upstream_authority = format!("{upstream_host}:{upstream_port}");
    let upstream_origin = format!("https://{upstream_host}:{upstream_port}");

    loop {
        let header_end;
        loop {
            if let Some(pos) = find_double_crlf(&carry) {
                header_end = pos;
                break;
            }
            if carry.len() > 64 * 1024 {
                return Err("request headers too large".to_string());
            }
            let read_res = tokio::time::timeout(Duration::from_secs(15), client.read(&mut tmp))
                .await
                .map_err(|_| "client header read timeout".to_string())?;
            let n = read_res.map_err(|e| e.to_string())?;
            if n == 0 {
                return Ok(());
            }
            if carry.is_empty() && tmp[0] == 0x16 {
                return Err("unexpected TLS ClientHello on plain HTTP loopback".to_string());
            }
            carry.extend_from_slice(&tmp[..n]);
        }

        let head_str = String::from_utf8_lossy(&carry[..header_end]).to_string();
        carry.drain(..header_end + 4);

        let mut lines = head_str.split("\r\n");
        let first_line = lines.next().unwrap_or("");
        let mut req_parts = first_line.split_whitespace();
        let method_str = req_parts.next().unwrap_or("GET");
        let target_path = req_parts.next().unwrap_or("/");

        let mut is_ws = false;
        let mut content_len: usize = 0;
        let mut client_wants_close = false;
        let mut raw_headers: Vec<(&str, &str)> = Vec::new();
        for line in lines {
            if let Some((name, val)) = line.split_once(':') {
                let val_trim = val.trim();
                let lower = name.trim().to_ascii_lowercase();
                if lower == "upgrade" && val_trim.to_ascii_lowercase().contains("websocket") {
                    is_ws = true;
                } else if lower == "content-length" {
                    content_len = val_trim.parse().unwrap_or(0);
                } else if lower == "connection" && val_trim.to_ascii_lowercase().contains("close") {
                    client_wants_close = true;
                }
                raw_headers.push((name.trim(), val_trim));
            }
        }

        if is_ws {
            let upstream_tcp = TcpStream::connect((upstream_host, upstream_port))
                .await
                .map_err(|e| e.to_string())?;
            let _ = upstream_tcp.set_nodelay(true);
            let server_name = if let Ok(ip) = upstream_host.parse::<IpAddr>() {
                ServerName::IpAddress(ip.into())
            } else {
                ServerName::try_from("homelook.local").map_err(|e| e.to_string())?
            };
            let mut tls = connector
                .connect(server_name, upstream_tcp)
                .await
                .map_err(|e| e.to_string())?;

            let mut ws_req = format!("{first_line}\r\n");
            let mut saw_host = false;
            let mut saw_origin = false;
            for (name, val) in raw_headers {
                let lower = name.to_ascii_lowercase();
                if lower == "x-forwarded-proto" {
                    continue;
                } else if lower == "host" {
                    saw_host = true;
                    ws_req.push_str(&format!("Host: {upstream_authority}\r\n"));
                } else if lower == "origin" {
                    saw_origin = true;
                    ws_req.push_str(&format!("Origin: {upstream_origin}\r\n"));
                } else {
                    ws_req.push_str(&format!("{name}: {val}\r\n"));
                }
            }
            if !saw_host {
                ws_req.push_str(&format!("Host: {upstream_authority}\r\n"));
            }
            if !saw_origin {
                ws_req.push_str(&format!("Origin: {upstream_origin}\r\n"));
            }
            ws_req.push_str("\r\n");
            tls.write_all(ws_req.as_bytes()).await.map_err(|e| e.to_string())?;
            if !carry.is_empty() {
                tls.write_all(&carry).await.map_err(|e| e.to_string())?;
                carry.clear();
            }
            let _ = tokio::io::copy_bidirectional(&mut client, &mut tls).await;
            return Ok(());
        }

        let path_only = target_path.split('?').next().unwrap_or(target_path);
        let is_window_control = path_only == WINDOW_CONTROL_PATH;
        if is_window_control && (!method_str.eq_ignore_ascii_case("POST")
            || content_len > MAX_CLIPBOARD_BYTES * 6 + 4096
            || !raw_headers.iter().any(|(name, value)| {
                name.eq_ignore_ascii_case("X-HomeLook-Window") && *value == meta.window_token
            }))
        {
            client.write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .await.map_err(|e| e.to_string())?;
            return Ok(());
        }
        while carry.len() < content_len {
            let n = tokio::time::timeout(Duration::from_secs(15), client.read(&mut tmp))
                .await
                .map_err(|_| "client body read timeout".to_string())?
                .map_err(|e| e.to_string())?;
            if n == 0 {
                return Ok(());
            }
            carry.extend_from_slice(&tmp[..n]);
        }
        let req_body: Vec<u8> = if content_len > 0 {
            carry.drain(..content_len).collect()
        } else {
            Vec::new()
        };

        let req_method = reqwest::Method::from_bytes(method_str.as_bytes())
            .unwrap_or(reqwest::Method::GET);
        if is_window_control {
            let resp_json = match serde_json::from_slice::<Value>(&req_body) {
                Ok(body) => {
                    let win_label = body["windowLabel"].as_str().unwrap_or_default();
                    handle_window_control_action(&app, win_label, &meta, &body).await
                }
                Err(_) => json!({ "ok": false }),
            };
            let body_str = resp_json.to_string();
            let conn_hdr = if client_wants_close { "close" } else { "keep-alive" };
            let out = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nCache-Control: no-store\r\nContent-Length: {}\r\nConnection: {}\r\n\r\n{}",
                body_str.len(),
                conn_hdr,
                body_str
            );
            client.write_all(out.as_bytes()).await.map_err(|e| e.to_string())?;
            client.flush().await.map_err(|e| e.to_string())?;
            if client_wants_close {
                return Ok(());
            }
            continue;
        }

        let is_rewritten_asset = matches!(
            path_only,
            "/" | "/index.html" | "/js/app.js" | "/js/util/pairingCrypto.js"
                | "/js/util/StreamResolution.js" | "/js/ui/StreamView.js"
        );
        let url = format!("{upstream_origin}{target_path}");
        let mut req_builder = http_client.request(req_method, &url);
        let skip_req: HashSet<&'static str> = [
            "host",
            "connection",
            "keep-alive",
            "transfer-encoding",
            "content-length",
            "x-forwarded-proto",
        ]
        .into_iter()
        .collect();
        for (name, val) in raw_headers {
            let lower = name.to_ascii_lowercase();
            if skip_req.contains(lower.as_str()) {
                continue;
            }
            if is_rewritten_asset
                && matches!(
                    lower.as_str(),
                    "if-none-match" | "if-modified-since" | "accept-encoding"
                )
            {
                continue;
            }
            let out_val = if lower == "origin" {
                upstream_origin.as_str()
            } else {
                val
            };
            req_builder = req_builder.header(name, out_val);
        }
        if is_rewritten_asset {
            req_builder = req_builder.header(reqwest::header::ACCEPT_ENCODING, "identity");
        }
        if !req_body.is_empty() {
            req_builder = req_builder.body(req_body);
        }

        match req_builder.send().await {
            Ok(resp) => {
                let status = resp.status();
                let resp_headers = resp.headers().clone();
                let raw_body = resp.bytes().await.unwrap_or_default();
                let body_bytes = if is_rewritten_asset && status.is_success() {
                    rewrite_moonlight_asset(path_only, &raw_body)
                        .unwrap_or_else(|| raw_body.to_vec())
                } else {
                    raw_body.to_vec()
                };
                let reason = status.canonical_reason().unwrap_or("OK");
                let mut out = format!("HTTP/1.1 {} {}\r\n", status.as_u16(), reason);
                for (name, val) in resp_headers.iter() {
                    let lower = name.as_str().to_ascii_lowercase();
                    if matches!(
                        lower.as_str(),
                        "transfer-encoding"
                            | "content-length"
                            | "connection"
                            | "keep-alive"
                            | "strict-transport-security"
                            | "content-security-policy"
                    ) {
                        continue;
                    }
                    if is_rewritten_asset
                        && matches!(lower.as_str(), "etag" | "last-modified" | "cache-control")
                    {
                        continue;
                    }
                    let Ok(val_str) = val.to_str() else {
                        continue;
                    };
                    if lower == "set-cookie" {
                        let cleaned = val_str
                            .replace("; Secure", "")
                            .replace("; secure", "")
                            .replace(";Secure", "")
                            .replace(";secure", "")
                            .replace("SameSite=None", "SameSite=Lax")
                            .replace("samesite=none", "SameSite=Lax");
                        out.push_str(&format!("{}: {}\r\n", name.as_str(), cleaned));
                    } else {
                        out.push_str(&format!("{}: {}\r\n", name.as_str(), val_str));
                    }
                }
                if is_rewritten_asset {
                    out.push_str("Cache-Control: no-store\r\n");
                }
                let conn_hdr = if client_wants_close { "close" } else { "keep-alive" };
                out.push_str(&format!(
                    "Content-Length: {}\r\nConnection: {}\r\n\r\n",
                    body_bytes.len(),
                    conn_hdr
                ));
                client.write_all(out.as_bytes()).await.map_err(|e| e.to_string())?;
                if !body_bytes.is_empty() {
                    client.write_all(&body_bytes).await.map_err(|e| e.to_string())?;
                }
                client.flush().await.map_err(|e| e.to_string())?;
                if client_wants_close {
                    return Ok(());
                }
            }
            Err(e) => {
                let msg = format!("upstream proxy error: {e}");
                let err_resp = format!(
                    "HTTP/1.1 502 Bad Gateway\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    msg.len(),
                    msg
                );
                let _ = client.write_all(err_resp.as_bytes()).await;
                let _ = client.flush().await;
                return Err(msg);
            }
        }
    }
}

fn encode_uri_component(value: &str) -> String {
    use std::fmt::Write;

    let mut encoded = String::new();
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            encoded.push(char::from(byte));
        } else {
            let _ = write!(encoded, "%{byte:02X}");
        }
    }
    encoded
}

fn open_split_window(
    app: &AppHandle,
    meta: &SessionProxyMeta,
    display_id: &str,
    display_name: &str,
) -> Result<WebviewWindow, String> {
    let url = url::Url::parse(&format!(
        "{}/?hl_display={}&hl_slot=1",
        meta.local_url(), encode_uri_component(display_id),
    )).map_err(|error| error.to_string())?;
    let label = format!("{}-split-{:016x}", meta.primary_label(), rand::random::<u64>());
    let win = WebviewWindowBuilder::new(app, &label, WebviewUrl::External(url))
        .title(format!("HomeLook 分屏 — {} ({display_name})", meta.hostname))
        .inner_size(1100.0, 720.0)
        .resizable(true)
        .initialization_script(&meta.init_script(&label))
        .build()
        .map_err(|error| error.to_string())?;
    let state = Arc::downgrade(&meta.session_state);
    let generation = meta.generation;
    let device_id = meta.device_id.clone();
    let display_id = display_id.to_owned();
    win.on_window_event(move |event| {
        if !matches!(event, WindowEvent::Destroyed) {
            return;
        }
        let Some(state) = state.upgrade() else { return };
        let (device_id, display_id, label) = (device_id.clone(), display_id.clone(), label.clone());
        tauri::async_runtime::spawn(async move {
            let mut manager = state.lock().await;
            if let Some(SessionHandle {
                phase: SessionPhase::Active { split_windows, failed_split_window, .. },
                ..
            }) = manager.session_mut(&device_id, generation) {
                if split_windows.get(&display_id).is_some_and(|win| win.label() == label) {
                    split_windows.remove(&display_id);
                }
                if failed_split_window.as_ref().is_some_and(|win| win.label() == label) {
                    *failed_split_window = None;
                }
            }
        });
    });
    Ok(win)
}

async fn handle_window_control_action(
    app: &AppHandle,
    win_label: &str,
    meta: &SessionProxyMeta,
    body: &Value,
) -> Value {
    let action = body["action"].as_str().unwrap_or_default();
    let controller_monitors = if matches!(action, "window_state" | "toggle_fullscreen" | "open_split") {
        controller_monitor_count(app).await
    } else {
        1
    };
    let (win, is_split) = {
        let mut manager = meta.session_state.lock().await;
        let Some(SessionHandle {
            phase: SessionPhase::Active { primary_window, split_windows, failed_split_window, .. },
            ..
        }) = manager.session_mut(&meta.device_id, meta.generation) else {
            return json!({ "ok": false });
        };
        if win_label == primary_window.label() {
            match action {
                "split_status" => return json!({ "ok": true, "open": !split_windows.is_empty() }),
                "open_split" => {
                    if controller_monitors < 2 {
                        return json!({ "ok": false, "single_monitor": true });
                    }
                    let Some(display_id) = body["display_id"].as_str()
                        .filter(|id| !id.is_empty() && id.len() <= 256) else {
                        return json!({ "ok": false });
                    };
                    if let Some(existing) = split_windows.get(display_id) {
                        let _ = existing.set_focus();
                        return json!({ "ok": true, "reused": true });
                    }
                    if !split_windows.is_empty() {
                        return json!({ "ok": false, "split_busy": true });
                    }
                    if let Some(failed) = failed_split_window.take() {
                        let _ = failed.close();
                    }
                    let name: String = body["display_name"].as_str()
                        .unwrap_or("屏幕").chars().take(128).collect();
                    return match open_split_window(app, meta, display_id, &name) {
                        Ok(window) => {
                            split_windows.insert(display_id.to_owned(), window);
                            json!({ "ok": true, "reused": false })
                        }
                        Err(_) => json!({ "ok": false }),
                    };
                }
                _ => (primary_window.clone(), false),
            }
        } else if let Some((id, window)) = split_windows.iter().find(|(_, win)| win.label() == win_label) {
            if action == "split_failed" {
                let id = id.clone();
                *failed_split_window = split_windows.remove(&id);
                return json!({ "ok": true });
            }
            (window.clone(), true)
        } else if let Some(window) = failed_split_window.as_ref().filter(|win| win.label() == win_label) {
            (window.clone(), true)
        } else {
            return json!({ "ok": false });
        }
    };
    match action {
        "window_state" => {
            let curtain_active = if !is_split && body["includeCurtain"].as_bool() == Some(true) {
                send_host_action_json(meta.fwd_hs, &meta.passcode, "privacy_status", Duration::from_millis(800))
                    .await
                    .and_then(|v| v["curtain_active"].as_bool())
            } else {
                None
            };
            json!({
                "ok": true,
                "fullscreen": win.is_fullscreen().unwrap_or(false),
                "controllerMonitors": controller_monitors,
                "curtainActive": curtain_active,
            })
        }
        "close" => {
            let _ = win.close();
            serde_json::json!({ "ok": true })
        }
        "toggle_fullscreen" => {
            let next_fs = !win.is_fullscreen().unwrap_or(false);
            if next_fs {
                let _ = win.set_always_on_top(false);
            }
            if win.set_fullscreen(next_fs).is_err() {
                return json!({ "ok": false });
            }
            json!({
                "ok": true, "fullscreen": next_fs, "mini": false,
                "controllerMonitors": controller_monitors,
            })
        }
        "toggle_mini" => {
            let next_mini = !win.is_always_on_top().unwrap_or(false);
            if next_mini {
                let _ = win.set_fullscreen(false);
                let _ = win.set_size(LogicalSize::new(480.0_f64, 270.0_f64));
                let _ = win.set_always_on_top(true);
            } else {
                let _ = win.set_always_on_top(false);
                let (width, height) = if is_split { (1100.0, 720.0) } else { (1280.0, 800.0) };
                let _ = win.set_size(LogicalSize::new(width, height));
                let _ = win.center();
            }
            serde_json::json!({ "ok": true, "mini": next_mini, "fullscreen": false })
        }
        "lock_remote" => {
            let data = send_host_action_json(meta.fwd_hs, &meta.passcode, "lock_screen", Duration::from_secs(3)).await;
            let ok = data.as_ref().and_then(|v| v["ok"].as_bool()) == Some(true);
            let curtain_active = data.as_ref().and_then(|v| v["curtain_active"].as_bool());
            json!({ "ok": ok, "curtainActive": curtain_active })
        }
        "set_privacy_curtain" if !is_split => {
            let enabled = body["enabled"].as_bool().unwrap_or(false);
            let action = if enabled { "privacy_on" } else { "privacy_off" };
            let data = send_host_action_json(meta.fwd_hs, &meta.passcode, action, Duration::from_secs(4)).await;
            let curtain_active = data.as_ref().and_then(|v| v["curtain_active"].as_bool());
            let ok = data.is_some() && curtain_active == Some(enabled);
            json!({ "ok": ok, "enabled": enabled, "curtainActive": curtain_active.unwrap_or(false) })
        }
        "save_stream_settings" => {
            let Some(patch) = body["settings"].as_object() else {
                return json!({ "ok": false, "error": "invalid stream settings object" });
            };
            match patch_stream_settings_with_emit(app, &meta.host_state, patch).await {
                Ok(state) => json!({
                    "ok": true,
                    "moonlight": state.stream_settings.to_moonlight_json(),
                    "streamSettings": state.stream_settings,
                }),
                Err(error) => json!({ "ok": false, "error": error }),
            }
        }
        "write_clipboard" => {
            let Some(text) = body["text"].as_str().filter(|text| text.len() <= MAX_CLIPBOARD_BYTES) else {
                return json!({ "ok": false });
            };
            json!({ "ok": write_clipboard(&win, text).await })
        }
        "read_clipboard" => match read_clipboard().await {
            Some(text) => json!({ "ok": true, "text": text }),
            None => json!({ "ok": false, "text": "" }),
        },
        _ => json!({ "ok": false }),
    }
}

#[cfg(windows)]
async fn write_clipboard(window: &WebviewWindow, text: &str) -> bool {
    let owner = match window.hwnd() {
        Ok(hwnd) => hwnd.0 as usize,
        Err(_) => return false,
    };
    let text = text.to_owned();
    tokio::task::spawn_blocking(move || windows_clipboard::write(owner, &text))
        .await.unwrap_or(false)
}

#[cfg(windows)]
async fn read_clipboard() -> Option<String> {
    tokio::task::spawn_blocking(windows_clipboard::read).await.ok().flatten()
}

#[cfg(windows)]
mod windows_clipboard {
    use super::MAX_CLIPBOARD_BYTES;
    use std::{ffi::c_void, ptr, thread, time::Duration};

    type Handle = *mut c_void;
    const CF_UNICODETEXT: u32 = 13;
    const GMEM_MOVEABLE: u32 = 0x0002;

    #[link(name = "user32")]
    extern "system" {
        fn OpenClipboard(owner: Handle) -> i32;
        fn EmptyClipboard() -> i32;
        fn SetClipboardData(format: u32, memory: Handle) -> Handle;
        fn IsClipboardFormatAvailable(format: u32) -> i32;
        fn GetClipboardData(format: u32) -> Handle;
        fn CloseClipboard() -> i32;
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn GlobalAlloc(flags: u32, size: usize) -> Handle;
        fn GlobalSize(memory: Handle) -> usize;
        fn GlobalLock(memory: Handle) -> Handle;
        fn GlobalUnlock(memory: Handle) -> i32;
        fn GlobalFree(memory: Handle) -> Handle;
    }

    struct Clipboard;

    impl Clipboard {
        fn open(owner: Handle) -> Option<Self> {
            for attempt in 0..=3 {
                if unsafe { OpenClipboard(owner) } != 0 {
                    return Some(Self);
                }
                if attempt < 3 {
                    thread::sleep(Duration::from_millis(10));
                }
            }
            None
        }
    }

    impl Drop for Clipboard {
        fn drop(&mut self) {
            unsafe { CloseClipboard() };
        }
    }

    pub fn write(owner: usize, text: &str) -> bool {
        if text.contains('\0') {
            return false;
        }
        let utf16: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
        unsafe {
            let memory = GlobalAlloc(GMEM_MOVEABLE, utf16.len() * std::mem::size_of::<u16>());
            if memory.is_null() {
                return false;
            }
            let dest = GlobalLock(memory).cast::<u16>();
            if !dest.is_null() {
                ptr::copy_nonoverlapping(utf16.as_ptr(), dest, utf16.len());
                GlobalUnlock(memory);
                if let Some(_clipboard) = Clipboard::open(owner as Handle) {
                    if EmptyClipboard() != 0 && !SetClipboardData(CF_UNICODETEXT, memory).is_null() {
                        // SetClipboardData transfers ownership to the system.
                        return true;
                    }
                }
            }
            GlobalFree(memory);
            false
        }
    }

    pub fn read() -> Option<String> {
        let _clipboard = Clipboard::open(ptr::null_mut())?;
        unsafe {
            if IsClipboardFormatAvailable(CF_UNICODETEXT) == 0 {
                return Some(String::new());
            }
            let memory = GetClipboardData(CF_UNICODETEXT);
            if memory.is_null() {
                return None;
            }
            let len = (GlobalSize(memory) / std::mem::size_of::<u16>()).min(MAX_CLIPBOARD_BYTES + 1);
            let text = GlobalLock(memory).cast::<u16>();
            if text.is_null() {
                return None;
            }
            let units = std::slice::from_raw_parts(text, len);
            let value = units.iter().position(|&unit| unit == 0)
                .and_then(|end| String::from_utf16(&units[..end]).ok())
                .filter(|text| text.len() <= MAX_CLIPBOARD_BYTES);
            GlobalUnlock(memory);
            value
        }
    }
}

#[cfg(target_os = "macos")]
const CLIPBOARD_TIMEOUT: Duration = Duration::from_millis(1500);

#[cfg(target_os = "macos")]
async fn write_clipboard(_window: &WebviewWindow, text: &str) -> bool {
    tokio::time::timeout(CLIPBOARD_TIMEOUT, async {
        let mut child = Command::new("/usr/bin/pbcopy")
            .env("LC_ALL", "en_US.UTF-8")
            .stdin(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;
        if let Some(mut stdin) = child.stdin.take() {
            stdin.write_all(text.as_bytes()).await?;
        }
        child.wait().await.map(|status| status.success())
    }).await.is_ok_and(|result| result.unwrap_or(false))
}

#[cfg(target_os = "macos")]
async fn read_clipboard() -> Option<String> {
    tokio::time::timeout(CLIPBOARD_TIMEOUT, async {
        let mut child = Command::new("/usr/bin/pbpaste")
            .env("LC_ALL", "en_US.UTF-8")
            .stdout(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn().ok()?;
        let mut bytes = Vec::new();
        child.stdout.take()?.take((MAX_CLIPBOARD_BYTES + 1) as u64)
            .read_to_end(&mut bytes).await.ok()?;
        if bytes.len() > MAX_CLIPBOARD_BYTES || !child.wait().await.ok()?.success() {
            return None;
        }
        String::from_utf8(bytes).ok()
    }).await.ok().flatten()
}

#[cfg(not(any(windows, target_os = "macos")))]
async fn write_clipboard(_window: &WebviewWindow, _text: &str) -> bool {
    false
}

#[cfg(not(any(windows, target_os = "macos")))]
async fn read_clipboard() -> Option<String> {
    None
}

const HOMELOOK_DIRECT_CSS: &str = r#"<style id="homelook-direct-css">
.app-header, .app-footer, .remote-access-banner, #view-hosts, .login-view, .setup-view, .admin-view, .settings-view, .stream-header, .btn-stream-fs, #btn-bmc, .discord-fab {
  display: none !important;
}
html, body, #app, #main-content {
  background: #090d16 !important;
  margin: 0 !important;
  padding: 0 !important;
  position: fixed !important;
  inset: 0 !important;
  width: 100% !important;
  height: 100% !important;
  overflow: hidden !important;
}
.stream-overlay {
  inset: 0 !important;
  background: #090d16 !important;
}
.stream-canvas-area {
  position: fixed !important;
  inset: 0 !important;
  width: 100% !important;
  height: 100% !important;
}
.hl-scale-fill .stream-canvas, .hl-scale-fill .stream-video {
  object-fit: fill !important;
}
#hl-crt-fx {
  position: fixed;
  inset: 0;
  z-index: 2147483645;
  pointer-events: none;
  background: #000;
  opacity: 0;
  display: grid;
  place-items: center;
}
#hl-crt-fx.is-playing {
  animation: hl-crt-blackout 420ms ease both;
}
.hl-crt-beam {
  width: 100%;
  height: 100%;
  background: radial-gradient(ellipse, #f8fdff, #bbd7f4 60%, #64788e);
  opacity: 0;
}
.is-playing .hl-crt-beam {
  animation: hl-crt-collapse 420ms ease-in both;
}
@keyframes hl-crt-blackout {
  0% { opacity: 0; }
  14%, 82% { opacity: 1; }
  100% { opacity: 0; }
}
@keyframes hl-crt-collapse {
  0% { opacity: 0; transform: scale(1); }
  14% { opacity: .65; transform: scale(1, .68); }
  48% { opacity: 1; transform: scale(1, .008); }
  72% { opacity: 1; transform: scale(.008, .005); }
  85%, 100% { opacity: 0; transform: scale(0); }
}
#homelook-veil {
  position: fixed;
  inset: 0;
  z-index: 2147483640;
  background: radial-gradient(circle at 50% 38%, rgba(30, 41, 59, 0.96), #090d16 78%);
  display: flex;
  align-items: center;
  justify-content: center;
  transition: opacity 0.25s ease;
  font-family: -apple-system, BlinkMacSystemFont, "Segoe UI Variable", "PingFang SC", "Microsoft YaHei", sans-serif;
}
#homelook-veil.is-hidden {
  opacity: 0;
  pointer-events: none;
}
.hl-veil-card {
  display: flex;
  flex-direction: column;
  align-items: center;
  gap: 12px;
  color: #f8fafc;
  text-align: center;
}
.hl-spinner {
  width: 32px;
  height: 32px;
  border-radius: 50%;
  border: 2.5px solid rgba(148, 163, 184, 0.25);
  border-top-color: #38bdf8;
  animation: hl-spin 0.8s linear infinite;
}
@keyframes hl-spin { to { transform: rotate(360deg); } }
.hl-veil-title {
  font-size: 16px;
  font-weight: 600;
  letter-spacing: 0.01em;
}
.hl-veil-sub {
  font-size: 12px;
  color: #94a3b8;
}
.hl-veil-actions {
  display: flex;
  gap: 10px;
  margin-top: 6px;
}
.hl-vbtn {
  border: 1px solid rgba(255, 255, 255, 0.16);
  background: rgba(255, 255, 255, 0.08);
  color: #e2e8f0;
  border-radius: 8px;
  padding: 6px 16px;
  font-size: 12px;
  font-weight: 600;
  cursor: pointer;
}
.hl-vbtn-primary {
  background: #0ea5e9;
  border-color: #0ea5e9;
  color: #ffffff;
}
#homelook-capsule-zone {
  position: fixed;
  top: 0;
  left: 50%;
  transform: translateX(-50%);
  z-index: 2147483647;
  padding: 0 28px 18px 28px;
  display: flex;
  flex-direction: column;
  align-items: center;
  font-family: -apple-system, BlinkMacSystemFont, "Segoe UI Variable", "PingFang SC", "Microsoft YaHei", sans-serif;
}
.hl-capsule-handle {
  width: 68px;
  height: 5px;
  margin-top: 4px;
  border-radius: 999px;
  background: rgba(255, 255, 255, 0.34);
  backdrop-filter: blur(8px);
  transition: opacity 0.2s ease, transform 0.2s ease;
}
#homelook-capsule {
  margin-top: 6px;
  display: flex;
  align-items: center;
  gap: 4px;
  padding: 5px 8px;
  border-radius: 999px;
  background: rgba(15, 23, 42, 0.86);
  border: 1px solid rgba(255, 255, 255, 0.14);
  box-shadow: 0 10px 30px rgba(0, 0, 0, 0.45);
  backdrop-filter: blur(18px);
  opacity: 0;
  transform: translateY(-10px);
  pointer-events: none;
  transition: opacity 0.18s ease, transform 0.18s ease;
}
#homelook-capsule-zone:hover #homelook-capsule,
#homelook-capsule-zone.is-pinned #homelook-capsule,
#homelook-capsule-zone:focus-within #homelook-capsule {
  opacity: 1;
  transform: translateY(0);
  pointer-events: auto;
}
#homelook-capsule-zone:hover .hl-capsule-handle {
  opacity: 0.15;
}
#homelook-capsule-zone [hidden], #homelook-veil [hidden] {
  display: none !important;
}
#hl-stream-popover {
  box-sizing: border-box;
  width: min(340px, calc(100vw - 24px));
  margin-top: 6px;
  padding: 12px;
  border: 1px solid rgba(255, 255, 255, .18);
  border-radius: 14px;
  background: rgba(23, 30, 43, .92);
  box-shadow: 0 12px 32px rgba(0, 0, 0, .4);
  color: #f1f5f9;
  color-scheme: dark;
  font-size: 12px;
}
.hl-os-macos #hl-stream-popover {
  border-radius: 18px;
  background: rgba(37, 42, 54, .74);
  -webkit-backdrop-filter: saturate(140%) blur(20px);
  backdrop-filter: saturate(140%) blur(20px);
  box-shadow: inset 0 1px rgba(255, 255, 255, .16), 0 12px 32px rgba(0, 0, 0, .35);
}
.hl-os-windows #hl-stream-popover {
  border-radius: 8px;
  background: rgba(32, 32, 32, .84);
  backdrop-filter: blur(20px);
}
.hl-sp-grid {
  display: grid;
  grid-template-columns: repeat(2, minmax(0, 1fr));
  gap: 8px;
}
.hl-sp-grid > label {
  display: grid;
  gap: 4px;
}
.hl-sp-grid select, #hl-sp-bitrate {
  width: 100%;
  min-width: 0;
  box-sizing: border-box;
  border: 1px solid rgba(255, 255, 255, .16);
  border-radius: 6px;
  background: #242c3b;
  color: inherit;
  padding: 4px 6px;
  font: inherit;
}
.hl-sp-toggles, .hl-sp-actions {
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  gap: 6px;
}
.hl-sp-toggles {
  grid-column: 1 / -1;
}
.hl-sp-toggles label {
  display: inline-flex;
  align-items: center;
  gap: 4px;
  padding: 3px 6px;
  border-radius: 999px;
}
.hl-sp-toggles label:has(:checked) {
  background: rgba(14, 165, 233, .28);
  color: #bae6fd;
}
.hl-sp-toggles input {
  margin: 0;
  accent-color: #38bdf8;
}
.hl-sp-actions {
  justify-content: flex-end;
  margin-top: 8px;
}
#hl-perm-banner, #hl-toast {
  margin-top: 6px;
  border-radius: 8px;
  padding: 7px 10px;
  color: #e2e8f0;
  background: rgba(15, 23, 42, 0.92);
  font-size: 12px;
  text-align: center;
}
#hl-perm-banner {
  color: #fde68a;
  pointer-events: none;
}
#hl-perm-close {
  margin-left: 4px;
  border: 0;
  background: transparent;
  color: inherit;
  cursor: pointer;
  pointer-events: auto;
}
#hl-toast {
  pointer-events: none;
}
.hl-cap-btn.hl-cap-host {
  display: block;
  font-size: 11px;
  font-weight: 600;
  color: #cbd5e1;
  padding: 4px 8px;
  max-width: 150px;
  white-space: nowrap;
  overflow: hidden;
  text-overflow: ellipsis;
}
.hl-cap-host[aria-expanded="true"] {
  background: rgba(255, 255, 255, .13);
}
.hl-cap-btn {
  display: inline-flex;
  align-items: center;
  border: none;
  background: transparent;
  color: #e2e8f0;
  font-size: 11px;
  font-weight: 600;
  padding: 4px 9px;
  border-radius: 999px;
  cursor: pointer;
  white-space: nowrap;
}
.hl-cap-btn:hover {
  background: rgba(255, 255, 255, 0.13);
}
.hl-cap-btn.is-active {
  background: rgba(14, 165, 233, 0.28);
  color: #7dd3fc;
}
.hl-cap-btn.is-muted {
  color: #fca5a5;
}
.hl-cap-danger {
  color: #fda4af;
}
.hl-cap-danger:hover {
  background: rgba(244, 63, 94, 0.26);
  color: #ffffff;
}
</style></head>"#;

fn rewrite_pairing_crypto(script: &str) -> String {
    script
        .replacen(
            "export function onPlainLoopback(loc = globalThis.location) {",
            "export function onPlainLoopback(loc = globalThis.location) { if (globalThis.__HOMELOOK_PROXY__) return false;",
            1,
        )
        .replacen(
            "crypto.subtle.generateKey(ALGORITHM, false, ['sign', 'verify'])",
            "crypto.subtle.generateKey(ALGORITHM, Boolean(globalThis.__HOMELOOK_PROXY__), ['sign', 'verify'])",
            1,
        )
        .replacen(
            "function openDb() {",
            "function openDb() {\n    if (globalThis.__HOMELOOK_PROXY__) return Promise.resolve({ __hlLocal: true, close() {} });",
            1,
        )
        .replacen(
            "function dbGet(db, key) {",
            r#"function dbGet(db, key) {
    if (db && db.__hlLocal) return (async () => {
        const storageKey = 'mw-hl-bind:' + key;
        const raw = localStorage.getItem(storageKey);
        if (raw === null) return undefined;
        try {
            const parsed = JSON.parse(raw);
            if (typeof parsed?.spki !== 'string' || !parsed.spki) throw new Error('Missing SPKI');
            const publicKeySpki = base64ToBytes(parsed.spki);
            const privateKey = await crypto.subtle.importKey('jwk', parsed.jwk, ALGORITHM, true, ['sign']);
            return { privateKey, publicKeySpki, hostPublicKey: parsed.hostPublicKey || null, hostId: parsed.hostId || null };
        } catch (_) {
            localStorage.removeItem(storageKey);
            return undefined;
        }
    })();"#,
            1,
        )
        .replacen(
            "function dbPut(db, key, value) {",
            r#"function dbPut(db, key, value) {
    if (db && db.__hlLocal) return (async () => {
        const storageKey = 'mw-hl-bind:' + key;
        if (!value) {
            localStorage.removeItem(storageKey);
            return;
        }
        const jwk = await crypto.subtle.exportKey('jwk', value.privateKey);
        localStorage.setItem(storageKey, JSON.stringify({
            jwk, spki: bytesToBase64(value.publicKeySpki),
            hostPublicKey: value.hostPublicKey || null, hostId: value.hostId || null
        }));
    })();"#,
            1,
        )
        .replacen(
            "if (!globalThis.crypto?.subtle || !globalThis.indexedDB)",
            "if (!globalThis.crypto?.subtle || (!globalThis.indexedDB && !globalThis.__HOMELOOK_PROXY__))",
            1,
        )
        .replacen(
            "if (!hostPublicKeyBase64 || !globalThis.indexedDB)",
            "if (!hostPublicKeyBase64 || (!globalThis.indexedDB && !globalThis.__HOMELOOK_PROXY__))",
            1,
        )
        .replacen(
            "if (onPlainLoopback() || !globalThis.indexedDB) return;",
            "if (onPlainLoopback() || (!globalThis.indexedDB && !globalThis.__HOMELOOK_PROXY__)) return;",
            1,
        )
}

fn rewrite_stream_resolution(text: &str) -> String {
    text.replacen(
        "export function devicePixelSize(win) {",
        r#"export function devicePixelSize(win) {
    if (globalThis.__HOMELOOK_PROXY__ && globalThis.__HOMELOOK_FULLSCREEN__) {
        const w = win || globalThis.window;
        const iw = w?.innerWidth, ih = w?.innerHeight;
        if (iw > 0 && ih > 0) {
            const dpr = w.devicePixelRatio > 0 ? w.devicePixelRatio : 1;
            const a = Math.round(iw * dpr) & ~1, b = Math.round(ih * dpr) & ~1;
            if (a > 0 && b > 0) return { width: Math.max(a, b), height: Math.min(a, b) };
        }
    }"#,
        1,
    )
}

fn rewrite_moonlight_asset(path_only: &str, raw: &[u8]) -> Option<Vec<u8>> {
    let text = std::str::from_utf8(raw).ok()?;
    match path_only {
        "/" | "/index.html" => {
            if text.contains("homelook-direct-css") {
                return None;
            }
            Some(text.replace("</head>", HOMELOOK_DIRECT_CSS).into_bytes())
        }
        "/js/util/pairingCrypto.js" => Some(rewrite_pairing_crypto(text).into_bytes()),
        "/js/util/StreamResolution.js" => Some(rewrite_stream_resolution(text).into_bytes()),
        "/js/app.js" => Some(
            text.replace(
                "if (window.location.protocol === 'http:' && !this._plainHttpTv) {",
                "if (window.location.protocol === 'http:' && !this._plainHttpTv && !window.__HOMELOOK_PROXY__) {",
            )
            .replace(
                "if (window.location.protocol === 'http:' && (await this._initPlainHttpTv())) return;",
                "if (window.location.protocol === 'http:' && !window.__HOMELOOK_PROXY__ && (await this._initPlainHttpTv())) return;",
            )
            .replace(
                "await BackendClient.quitApp(host.uuid, { session_slot: 0 });",
                "if (this?._homeLookMayQuitAbortedLaunch !== false) { await BackendClient.quitApp(host.uuid, { session_slot: typeof result !== 'undefined' && result && typeof result.slot === 'number' ? result.slot : 0 }); }",
            )
            .replace(
                "MoonlightApp.init();",
                r#"window.__HOMELOOK_APP__ = typeof MoonlightApp !== 'undefined' ? MoonlightApp : undefined;
window.__HOMELOOK_DEVICE_PIXEL_SIZE__ = typeof devicePixelSize !== 'undefined' ? devicePixelSize : undefined;
window.__HOMELOOK_RESOLVE_STREAM_SIZE__ = typeof resolveStreamSize !== 'undefined' ? resolveStreamSize : undefined;
window.__HOMELOOK_CLAMP_STREAM_SETTINGS__ = async function(streamingSettings, host, appInstance) {
  if (!streamingSettings || typeof streamingSettings !== 'object') return streamingSettings;
  const targetApp = appInstance || window.__HOMELOOK_APP__;
  const nativeHost = !(host && host.backendType && host.backendType !== 'native');
  let codecAuto = typeof CODEC_AUTO !== 'undefined' && streamingSettings.video_codec === CODEC_AUTO;
  if (targetApp?._plainHttpTv && typeof plainHttpLaunchCodec === 'function') {
    const tvCodec = plainHttpLaunchCodec(streamingSettings.video_codec);
    if (tvCodec !== streamingSettings.video_codec) {
      codecAuto = true;
      streamingSettings.video_codec = tvCodec;
    }
  } else if (codecAuto && typeof autoLaunchCodec === 'function') {
    const failed = typeof hevcFailedHere === 'function' && hevcFailedHere();
    const av1 = failed && typeof av1HardwareHere === 'function'
      ? { hardware: await av1HardwareHere({ gecko: typeof IS_GECKO !== 'undefined' && IS_GECKO }), gecko: typeof IS_GECKO !== 'undefined' && IS_GECKO }
      : {};
    streamingSettings.video_codec = autoLaunchCodec(host?.serverCodecModeSupport || 0, undefined, undefined, undefined, av1);
  }
  if (targetApp) targetApp._codecAuto = codecAuto;
  streamingSettings.codec_auto = codecAuto === true;
  if (typeof applyPyrowaveChoice === 'function' && host) {
    applyPyrowaveChoice(streamingSettings, host, {});
  }
  if (streamingSettings.hdr_enabled && !nativeHost && typeof hdrClientCapability === 'function') {
    const cap = await hdrClientCapability();
    if (!cap?.ok) streamingSettings.hdr_enabled = false;
  }
  if (codecAuto && (streamingSettings.video_codec === 'h264' || streamingSettings.video_codec === 'av1')) {
    if (streamingSettings.video_codec === 'av1' && streamingSettings.chroma_444_enabled) {
      streamingSettings.video_codec = 'h264';
    }
    streamingSettings.hdr_enabled = false;
  }
  if (typeof hdrLaunchCodec === 'function') {
    const hdrOn = streamingSettings.hdr_enabled === true;
    const enhanced = streamingSettings.video_enhancement === 'on';
    const autoAv1 = codecAuto && hdrOn && enhanced;
    streamingSettings.video_codec = hdrLaunchCodec(streamingSettings.video_codec, hdrOn, {
      auto: autoAv1,
      enhanced,
      hostAv1Hdr: typeof SCM_AV1_MAIN10 !== 'undefined' ? (((host?.serverCodecModeSupport || 0) & SCM_AV1_MAIN10) !== 0) : false,
      av1Software: autoAv1 && typeof av1HdrSoftwareDecode === 'function' ? await av1HdrSoftwareDecode() : false,
    });
  }
  if (streamingSettings.chroma_444_enabled && typeof chroma444ClientCapability === 'function' && typeof chroma444Codec === 'function') {
    const cap = await chroma444ClientCapability();
    const compat = chroma444Codec(streamingSettings.video_codec, cap);
    if (!compat) streamingSettings.chroma_444_enabled = false;
    else streamingSettings.video_codec = compat;
  }
  return streamingSettings;
};
window.__HOMELOOK_CONFIGURE_BACKEND__?.(typeof BackendClient !== 'undefined' ? BackendClient : undefined);
window.__HOMELOOK_QUIT_HOST__ = hostId => typeof BackendClient !== 'undefined' && typeof BackendClient.quitApp === 'function' ? BackendClient.quitApp(hostId) : Promise.resolve();
window.__HOMELOOK_APP__?.init();"#,
            )
            .into_bytes(),
        ),
        "/js/ui/StreamView.js" => {
            let timer = "this._noVideoTimer = setTimeout(";
            let (before, after) = text.split_once(timer)?;
            let (body, rest) = after.split_once("15000);")?;
            if !body.contains("No video 15s after connect") {
                return None;
            }
            let body = body.replace("No video 15s after connect", "No video 25s after connect");
            Some(format!("{before}{timer}{body}25000);{rest}").into_bytes())
        }
        _ => None,
    }
}

fn find_double_crlf(data: &[u8]) -> Option<usize> {
    data.windows(4).position(|w| w == b"\r\n\r\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    const DISPLAY_SIMULATION: &str = r###"const assert = require("node:assert/strict");
const vm = require("node:vm");
const ordinaryApps = [
  { id: "10", name: "Desktop Manager", art: "none" },
  { id: "11", name: "Desktop Manager", art: "image" },
  { id: "12", name: "Another App", art: "loading" },
  { id: "13", name: "Virtual Desktop Utility", art: "host" }
];
const physical = { id: "1", name: "Primary Monitor", art: "host" };
const secondPhysical = { id: "3", name: "Secondary Monitor", art: "host" };
const virtual = { id: "2", name: "VirtualDisplay", art: "host" };
const cards = [...ordinaryApps, virtual, physical];
const models = [
  { id: 13, device: true, isHostApp: true },
  { id: 1, device: true },
  { id: 2, device: true },
  { id: 3, device: true }
];

function deferred() {
  let resolve, reject;
  const promise = new Promise((yes, no) => { resolve = yes; reject = no; });
  return { promise, resolve, reject };
}

function setup({
  state = "app_list", hostUuid, appCards = cards, hostCards = cards,
  apps = models, launch, search = "", context = {}, storage = new Map(), onAction
} = {}) {
  const nativeHost = "moonlightweb-native-host";
  const launches = [], actions = [], stopped = [];
  let now = 1;
  let nextTimer = 0;
  const timers = new Map();
  const listeners = new Map();
  const requests = [];
  const delays = [];
  const elements = new Map();
  function element() {
    return {
      style: {}, disabled: false, value: "", innerHTML: "",
      dispatchEvent() {},
      setAttribute() {},
      focus() {},
      reportValidity() { return true; },
      classList: {
        names: new Set(),
        add(name) { this.names.add(name); },
        remove(name) { this.names.delete(name); },
        toggle(name, enabled) { enabled ? this.add(name) : this.remove(name); }
      }
    };
  }
  function select(list) {
    return list.map(card => ({
      closest: () => card.host ? { getAttribute: () => card.host } : null,
      getAttribute: key => key === "data-app-id" ? card.id : null,
      querySelector(selector) {
        if (selector === ".app-card-name") return { textContent: card.name };
        if (selector === ".app-card-image img" && ["image", "loading"].includes(card.art)) return {};
        if (selector === ".app-card-image--host" && ["host", "loading"].includes(card.art)) return {};
        return null;
      },
      click() {
        launches.push(card.id);
        void app.launchApp(card.id);
      }
    }));
  }
  const app = {
    state, streamView: null, _nav: { mainState: { hostUuid } },
    hostListView: {
      appsByHost: { [nativeHost]: { apps } },
      clearLaunching() { stopped.push("clear"); }
    },
    transition(state) { this.state = state; },
    async launchApp(id) {
      this.transition("launching");
      this._startupAborted = false;
      try {
        if (launch) await launch(this, id);
      } catch (_) {
        this.hostListView?.clearLaunching();
        this.transition("app_list");
        this.streamView = null;
      }
    },
    async _doRelaunchTransport(next) {
      this.streamView = null;
      const view = await next;
      if (!this._startupAborted) this._startStreamView(view);
    },
    _startStreamView(view) {
      this.streamView = view;
      this.transition("streaming");
    },
    async _abortStreamStartup() {
      stopped.push("abort");
      this._startupAborted = true;
      this.streamView = null;
      this.state = "app_list";
    }
  };
  const window = {
    __HOMELOOK_APP__: app,
    __HOMELOOK_DEVICE_PIXEL_SIZE__: () => ({ width: 1920, height: 1200 }),
    addEventListener: (name, fn) => listeners.set(name, fn)
  };
  window.top = window;
  const initScript = initTemplate.replace(defaultContext, () =>
    JSON.stringify({ ...JSON.parse(defaultContext), ...context }));
  const body = element();
  body.appendChild = node => {
    elements.set(node.id, node);
    for (const match of node.innerHTML.matchAll(/<[^>]+ id="([^"]+)"[^>]*>/g)) {
      elements.set(match[1], { ...element(), hidden: /\shidden[\s>]/.test(match[0]) });
    }
  };
  const sandbox = vm.createContext({
    window, URLSearchParams,
    location: { origin: "http://localhost:49200", search },
    localStorage: {
      getItem: key => storage.get(key) ?? null,
      setItem: (key, value) => storage.set(key, value),
      removeItem: key => storage.delete(key),
    },
    document: {
      getElementById: id => elements.get(id) || null,
      readyState: "complete",
      createElement: element,
      body,
      querySelectorAll(selector) {
        assert.ok(selector.endsWith(" .app-card:not(.app-card--off)"));
        if (selector.startsWith("#view-apps ")) return select(appCards);
        if (selector.startsWith("#main-content .apps-grid ")) return [];
        if (selector.startsWith('#view-hosts .host-card[data-uuid="moonlightweb-native-host"] ')) {
          return select(hostCards);
        }
        throw new Error("unscoped display query: " + selector);
      }
    },
    Date: { now: () => now },
    Event: class {},
    setTimeout(fn, ms) {
      delays.push(ms);
      timers.set(++nextTimer, { at: now + ms, fn });
      return nextTimer;
    },
    clearTimeout(id) { timers.delete(id); },
    fetch(url, { body }) {
      assert.equal(url, "/__homelook__/window");
      const data = JSON.parse(body);
      actions.push(data.action);
      requests.push(data);
      return Promise.resolve({ json: async () => onAction ? onAction(data) : { ok: true } });
    }
  });
  vm.runInContext(initScript, sandbox);

  return {
    app, window, body, launches, actions, requests, delays, elements, element, stopped, storage,
    fullscreen: () => sandbox.__HOMELOOK_FULLSCREEN__,
    resize: () => listeners.get("resize")(),
    configure: backend => window.__HOMELOOK_CONFIGURE_BACKEND__(backend),
    view(transport, connected = false) {
      return { transport, connected, async quit() { stopped.push("quit"); } };
    },
    hidden() { return elements.get("homelook-veil").classList.names.has("is-hidden"); },
    runTo: async time => {
      for (;;) {
        const [id, timer] = [...timers].sort((a, b) => a[1].at - b[1].at)[0] ?? [];
        if (!timer || timer.at > time) break;
        timers.delete(id);
        now = timer.at;
        timer.fn();
        // Flush asynchronous quit/abort and relaunch callbacks between polls.
        for (let flush = 0; flush < 12; flush++) await Promise.resolve();
      }
      now = time;
    }
  };
}

async function run() {
  const foreignCard = { id: "14", name: "Foreign display", art: "host", host: "another-host" };
  const sim = setup({
    appCards: [foreignCard, ...cards],
    hostCards: [{ id: "9", name: "Hidden display", art: "host" }]
  });
  await sim.runTo(300);
  assert.deepEqual(sim.launches, ["1"]);

  // Rung zero connects at 2s and its 25s no-video watchdog fires at 27s.
  const first = sim.view("webrtc-dc-udp");
  sim.app._startStreamView(first);
  await sim.runTo(2000);
  first.connected = true;
  await sim.runTo(27000);
  const firstGap = deferred();
  const retry = sim.app._doRelaunchTransport(firstGap.promise);
  assert.equal(sim.app.streamView, null);
  await sim.runTo(29000);
  firstGap.resolve(sim.view("webrtc-dc-udp"));
  await retry;
  // Leave time for the poll to observe each failed view, including rung zero's retry.
  for (const [time, transport] of [
    [30500, "webrtc-dc-tcp"],
    [32000, "webrtc-media-udp"],
    [33500, "webrtc-media-tcp"],
    [35000, "wss"]
  ]) {
    await sim.runTo(time);
    await sim.app._doRelaunchTransport(sim.view(transport));
  }
  const wss = sim.app.streamView;
  assert.equal(wss.connected, false);
  await sim.runTo(54000);
  wss.connected = true;
  await sim.runTo(76000);
  assert.equal(sim.hidden(), false);
  wss._firstFrameRendered = true;
  await sim.runTo(76200);
  assert.equal(sim.hidden(), true);
  assert.deepEqual(sim.stopped, []);
  assert.deepEqual(sim.launches, ["1"]);
  sim.app.state = "app_list";
  await sim.runTo(77400);
  assert.deepEqual(sim.actions, ["window_state", "close"]);

  const noModels = setup({ state: "host_list", apps: [], hostCards: [...ordinaryApps.slice(0, 3), virtual, physical] });
  await noModels.runTo(300);
  assert.deepEqual(noModels.launches, ["1"]);
  const otherHost = setup({ hostUuid: "another-host" });
  await otherHost.runTo(300);
  assert.deepEqual(otherHost.launches, []);

  // A stale catch cannot clear the new view after a timed-out /start.
  const late = deferred();
  const fallback = setup({
    appCards: [...cards, secondPhysical],
    launch: (app, id) => id === "1" ? late.promise : app._startStreamView({ connected: true })
  });
  await fallback.runTo(25000);
  assert.deepEqual(fallback.launches, ["1"]);
  assert.equal(fallback.app.pendingDisplayId, undefined);
  await fallback.runTo(31000);
  assert.deepEqual(fallback.launches, ["1", "3"]);
  late.reject(new Error("late /start rejection"));
  await fallback.runTo(33000);
  assert.equal(fallback.app.state, "streaming");
  assert.deepEqual(fallback.stopped, ["abort"]);
  fallback.app.streamView.videoEl = { readyState: 2, videoWidth: 1920, paused: false };
  await fallback.runTo(33200);
  assert.equal(fallback.hidden(), true);

  // An active transport gap may stall after a frame was already rendered.
  const afterLive = setup({ appCards: [...cards, secondPhysical] });
  await afterLive.runTo(300);
  afterLive.app._startStreamView({ _firstFrameRendered: true });
  await afterLive.runTo(700);
  const lateTransport = deferred();
  const stalled = afterLive.app._doRelaunchTransport(lateTransport.promise);
  await afterLive.runTo(25000);
  assert.deepEqual(afterLive.launches, ["1"]);
  await afterLive.runTo(27000);
  assert.deepEqual(afterLive.launches, ["1", "3"]);
  assert.deepEqual(afterLive.stopped, ["abort"]);
  lateTransport.resolve(afterLive.view("wss", true));
  await stalled;
  assert.equal(afterLive.app.streamView, null);

  const physicalOnlyRecovery = setup();
  await physicalOnlyRecovery.runTo(31000);
  assert.deepEqual(physicalOnlyRecovery.launches, ["1"]);
  assert.equal(physicalOnlyRecovery.elements.get("hl-veil-actions").style.display, "flex");

  const switchScreen = setup({ appCards: [...cards, secondPhysical] });
  await switchScreen.runTo(300);
  const live = switchScreen.view("wss");
  live._firstFrameRendered = true;
  switchScreen.app._startStreamView(live);
  await switchScreen.runTo(600);
  assert.equal(switchScreen.elements.get("hl-cap-screen").style.display, "inline-flex");
  assert.equal(switchScreen.elements.get("hl-cap-screen").textContent, "切屏 (1/2)");
  await switchScreen.elements.get("hl-cap-screen").onclick();
  await switchScreen.runTo(1300);
  assert.deepEqual(switchScreen.launches, ["1", "3"]);
  assert.deepEqual(switchScreen.stopped, ["quit", "abort"]);
  await switchScreen.runTo(25100);
  assert.equal(switchScreen.elements.get("hl-veil-actions").style.display, "none");
  await switchScreen.runTo(31500);
  assert.deepEqual(switchScreen.launches, ["1", "3", "1"]);
  await switchScreen.runTo(62000);
  assert.equal(switchScreen.elements.get("hl-veil-actions").style.display, "flex");

  // Single physical display + virtual display must never enable screen switch or split.
  const singlePhys = setup({ appCards: cards, hostCards: cards });
  await singlePhys.runTo(300);
  assert.equal(singlePhys.elements.get("hl-cap-screen").style.display, "none");
  assert.equal(singlePhys.elements.get("hl-cap-split").style.display, "none");

  const pin = setup({ state: "login" });
  const input = pin.element();
  const unlock = pin.element();
  let submissions = 0;
  unlock.click = () => { submissions++; input.disabled = true; };
  pin.elements.set("login-pin-input", input);
  pin.elements.set("btn-login-unlock", unlock);
  unlock.disabled = true;
  await pin.runTo(400);
  assert.equal(submissions, 0);
  unlock.disabled = false;
  await pin.runTo(32000);
  assert.equal(submissions, 1);
  assert.equal(input.value, "123456");
  assert.equal(pin.elements.get("hl-veil-actions").style.display, undefined);

  const fast = setup({ appCards: [...cards, secondPhysical] });
  await fast.runTo(300);
  const oldView = { _firstFrameRendered: true };
  fast.app._startStreamView(oldView);
  fast.app._transportIndex = 2;
  const switches = [];
  fast.app._seamlessRelaunch = function(index) {
    switches.push(["seamless", index, this._lastStreamApp.id]);
    this._standbyView = { _firstFrameRendered: true };
  };
  fast.app._promoteStandby = function() {
    this.streamView = this._standbyView;
    this._standbyView = null;
  };
  fast.app._relaunchTransport = function(index) {
    switches.push(["in-place", index, this._lastStreamApp.id, this._lastStreamingSettings.others_off]);
    this._startStreamView({ _firstFrameRendered: true });
  };
  fast.app._lastStreamingSettings = {};
  await fast.runTo(600);
  await fast.elements.get("hl-cap-screen").onclick();
  assert.deepEqual(switches, [["seamless", 2, 3]]);
  assert.equal(fast.app.streamView, oldView);
  assert.equal(fast.hidden(), true);
  fast.app._promoteStandby();
  await fast.runTo(800);
  fast.app._dualSupported = false;
  await fast.elements.get("hl-cap-screen").onclick();
  assert.deepEqual(switches.at(-1), ["in-place", 2, 1, false]);
  await fast.runTo(1000);

  const settings = () => JSON.parse(fast.storage.get("mw-streaming-settings"));
  const privacy = fast.elements.get("hl-cap-privacy");
  await privacy.onclick();
  assert.equal(settings().others_off, true);
  assert.equal(privacy.classList.names.has("is-active"), true);
  assert.deepEqual(switches.at(-1), ["in-place", 2, 2, true]);
  await fast.runTo(1200);
  await privacy.onclick();
  assert.equal(settings().others_off, false);
  assert.equal(privacy.classList.names.has("is-active"), false);
  assert.deepEqual(switches.at(-1), ["in-place", 2, 1, false]);
  assert.deepEqual(fast.stopped, []);

  // Model metadata identifies the virtual display even if its name is localized.
  const defaultPrivacy = setup({
    context: { defaultPrivacyMode: true, virtualDisplayReady: true },
    appCards: [physical, { ...virtual, name: "HomeLook" }],
    apps: [{ id: 1, device: true }, { id: 2, device: { key: "moonlightweb-virtual-display" } }]
  });
  await defaultPrivacy.runTo(300);
  assert.deepEqual(defaultPrivacy.launches, ["2"]);
  assert.equal(JSON.parse(defaultPrivacy.storage.get("mw-streaming-settings")).others_off, true);
  const privacyReq = defaultPrivacy.requests.find(r => r.action === "set_privacy_curtain");
  assert.ok(privacyReq);
  assert.equal(privacyReq.enabled, true);
  assert.equal(defaultPrivacy.elements.get("hl-crt-fx").classList.names.has("is-playing"), true);

  const splitStorage = new Map([["mw-streaming-settings", '{"others_off":true}']]);
  const split = setup({ search: "?hl_display=2&hl_slot=1", storage: splitStorage });
  await split.runTo(300);
  assert.deepEqual(split.launches, ["2"]);
  assert.equal(splitStorage.get("mw-streaming-settings"), '{"others_off":true}');
  assert.equal(split.elements.get("hl-cap-privacy").hidden, true);
  const quit = [], splitLaunch = [];
  const slot1 = { session_slot: 1, quit_ticket: "second" };
  const backend = {
    clientUniqueIdForSlot: slot => "id-" + slot,
    quitBeaconBodies: host => host === "native"
      ? [null, {}, { session_slot: 0, quit_ticket: "primary" }, slot1] : [{}],
    quitApp: async (_, data) => quit.push(data),
    launchApp: async (_, id, data) => {
      splitLaunch.push([id, data]);
      return { status: id === "2" ? "streaming" : "dual_unavailable" };
    }
  };
  split.configure(backend);
  assert.deepEqual(Array.from(backend.quitBeaconBodies("native")), [slot1]);
  assert.deepEqual(Array.from(backend.quitBeaconBodies("other")), []);
  await backend.quitApp("native", { session_slot: 0 });
  assert.equal(quit[0].session_slot, 1);
  assert.equal(quit[0].client_uniqueid, "id-1");
  await backend.launchApp("native", "2", { others_off: true, session_slot: 0 });
  assert.equal(splitLaunch[0][1].session_slot, 1);
  assert.equal(splitLaunch[0][1].standby, true);
  assert.equal(splitLaunch[0][1].others_off, false);
  await backend.launchApp("native", "1");
  assert.deepEqual(split.actions, ["window_state", "split_failed"]);
  assert.equal(split.elements.get("hl-veil-sub").textContent, "被控端当前仅允许单路画面，无法开启分屏");
  assert.deepEqual(Array.from(backend.quitBeaconBodies("native")), []);

  let splitOpen = false;
  const open = deferred();
  const controller = setup({
    appCards: [...cards, secondPhysical],
    onAction({ action }) {
      if (action === "split_status") return { ok: true, open: splitOpen };
      if (action === "open_split") return open.promise;
      return { ok: true };
    }
  });
  await controller.runTo(300);
  controller.app._startStreamView({ _firstFrameRendered: true });
  await controller.runTo(600);
  const opening = controller.elements.get("hl-cap-split").onclick();
  await controller.elements.get("hl-cap-privacy").onclick();
  assert.equal(controller.elements.get("hl-toast").textContent, "关闭分屏窗口后即可开启隐私屏");
  splitOpen = true;
  open.resolve({ ok: true });
  await opening;
  const primarySettings = [];
  const primaryBackend = {
    launchApp: async (_, __, settings) => primarySettings.push(settings),
    clientUniqueIdForSlot: slot => "primary-" + slot
  };
  controller.configure(primaryBackend);
  await primaryBackend.launchApp("native", "1");
  assert.equal(primarySettings[0].session_slot, 0);
  assert.equal(primarySettings[0].standby, true);
  await controller.elements.get("hl-cap-privacy").onclick();
  assert.equal(JSON.parse(controller.storage.get("mw-streaming-settings")).others_off, false);
  splitOpen = false;
  await primaryBackend.launchApp("native", "1");
  assert.equal(primarySettings[1].standby, undefined);
  await controller.elements.get("hl-cap-privacy").onclick();
  assert.equal(JSON.parse(controller.storage.get("mw-streaming-settings")).others_off, true);

  const mac = setup({ context: { remoteOs: "macos", inputPermissionOk: false } });
  assert.equal(mac.elements.get("hl-perm-banner").hidden, false);
  assert.equal(mac.elements.get("hl-cap-cad").hidden, true);
  mac.app.hostListView.hosts = [{ uuid: "moonlightweb-native-host", nativeDisplay: { input_permission: true } }];
  await mac.runTo(300);
  assert.equal(mac.elements.get("hl-perm-banner").hidden, true);
}

async function checkWindowState() {
  let fullscreen = false;
  let monitors = 1;
  const sim = setup({
    appCards: [...cards, secondPhysical],
    context: { controllerMonitors: monitors },
    onAction({ action }) {
      if (action === "toggle_fullscreen") {
        fullscreen = !fullscreen;
        monitors = 1;
      }
      return { ok: true, fullscreen, controllerMonitors: monitors };
    }
  });
  const updated = [];
  let invalidated = 0;
  sim.app._onClientScreenChanged = device => updated.push(device);
  await sim.runTo(300);
  sim.app._startStreamView({ _firstFrameRendered: true, _invalidateMediaRect: () => invalidated++ });
  await sim.runTo(600);
  assert.equal(sim.delays[0], 150);
  assert.equal(sim.delays.at(-1), 1000);
  const split = sim.elements.get("hl-cap-split");
  assert.equal(split.style.display, "none");
  await split.onclick();
  assert.deepEqual(sim.actions, ["window_state"]);
  assert.match(sim.elements.get("hl-toast").textContent, /无法开启分屏/);

  monitors = 2;
  sim.resize();
  await sim.runTo(650);
  sim.resize();
  await sim.runTo(749);
  assert.deepEqual(sim.actions, ["window_state"]);
  await sim.runTo(750);
  assert.deepEqual(sim.actions, ["window_state", "window_state"]);
  assert.equal(split.style.display, "inline-flex");

  await sim.elements.get("hl-cap-fs").onclick();
  assert.equal(sim.fullscreen(), true);
  assert.equal(split.style.display, "none");
  await sim.runTo(999);
  assert.equal(invalidated, 0);
  await sim.runTo(1000);
  assert.deepEqual(updated, [{ width: 1920, height: 1200 }]);
  await sim.runTo(1550);
  assert.equal(invalidated, 2);
  assert.equal(updated.length, 2);

  fullscreen = false;
  sim.resize();
  await sim.runTo(1650);
  assert.equal(sim.fullscreen(), false);
  await sim.runTo(2450);
  assert.equal(invalidated, 4);
  assert.equal(updated.length, 4);

  // A transient throw inside one tick must not kill future watchdog ticks.
  const tickCountBefore = sim.delays.length;
  sim.app._onClientScreenChanged = () => {};
  const brokenHost = sim.app.hostListView;
  Object.defineProperty(sim.app, "hostListView", {
    configurable: true,
    get() {
      Object.defineProperty(sim.app, "hostListView", { value: brokenHost, configurable: true, writable: true });
      throw new Error("transient hostListView read error");
    }
  });
  await sim.runTo(4500);
  assert.ok(sim.delays.length > tickCountBefore + 1);
}

async function checkPrivacyAcknowledgement() {
  let allow = false;
  const pendingOff = deferred();
  const sim = setup({
    appCards: [physical], hostCards: [physical],
    onAction({ action, enabled }) {
      if (action === "window_state") return { ok: true, fullscreen: true };
      if (action === "lock_screen" || action === "lock_remote") return { ok: true, curtainActive: false };
      assert.equal(action, "set_privacy_curtain");
      return enabled ? { ok: allow, curtainActive: allow } : pendingOff.promise;
    }
  });
  await sim.runTo(300);
  assert.equal(sim.fullscreen(), true);
  sim.app._startStreamView({ _firstFrameRendered: true });
  await sim.runTo(600);
  const button = sim.elements.get("hl-cap-privacy");
  await button.onclick();
  assert.equal(button.classList.names.has("is-active"), false);
  assert.equal(sim.elements.get("hl-toast").textContent, "无法开启隐私屏");
  allow = true;
  await button.onclick();
  assert.equal(button.classList.names.has("is-active"), true);
  await sim.elements.get("hl-cap-lock").onclick();
  assert.equal(button.classList.names.has("is-active"), false);
  await button.onclick();
  assert.equal(button.classList.names.has("is-active"), true);
  assert.deepEqual(sim.launches, ["1"]);
  const disabling = button.onclick();
  assert.equal(button.classList.names.has("is-active"), true);
  pendingOff.resolve({ ok: false });
  await disabling;
  assert.equal(button.classList.names.has("is-active"), true);
  assert.equal(sim.elements.get("hl-toast").textContent, "无法关闭隐私屏");

  const failedPhysical = setup({
    context: { defaultPrivacyMode: true },
    appCards: [physical],
    onAction: ({ action }) => action === "set_privacy_curtain" ? { ok: true, curtainActive: false } : { ok: true }
  });
  await failedPhysical.runTo(300);
  assert.deepEqual(failedPhysical.launches, []);
  assert.equal(failedPhysical.elements.get("hl-veil-title").textContent, "无法开启隐私屏");

  // H2/H4: Host-side curtain teardown syncs via window_state; unplugged physical fallback uses virtual display.
  let virtualHostOnly = false;
  const hostClearSim = setup({
    context: { defaultPrivacyMode: true, remoteOs: "macos" },
    appCards: [physical, secondPhysical],
    hostCards: [physical, secondPhysical],
    onAction: ({ action }) => action === "window_state" ? { ok: true, curtainActive: false } : { ok: true, curtainActive: true }
  });
  await hostClearSim.runTo(300);
  hostClearSim.app._startStreamView({ _firstFrameRendered: true });
  await hostClearSim.runTo(500);
  assert.equal(hostClearSim.elements.get("hl-cap-privacy").classList.names.has("is-active"), true);
  await hostClearSim.runTo(5500);
  assert.equal(hostClearSim.elements.get("hl-cap-privacy").classList.names.has("is-active"), false);

  const recoveryCards = [physical, secondPhysical, virtual];
  const virtualOnlyRecovery = setup({
    appCards: recoveryCards,
    hostCards: recoveryCards,
    launch: (app, id) => {
      if (id === "1") virtualHostOnly = true;
      else app._startStreamView({ connected: true, _firstFrameRendered: true });
    }
  });
  virtualOnlyRecovery.app.hostListView.hosts = [{ uuid: "moonlightweb-native-host", nativeDisplay: { input_permission: true } }];
  virtualOnlyRecovery.elements.get("view-apps");
  await virtualOnlyRecovery.runTo(300);
  recoveryCards.splice(0, 2);
  await virtualOnlyRecovery.runTo(32000);
  if (virtualHostOnly) assert.ok(virtualOnlyRecovery.launches.includes("2"));

  const defaultMac = setup({
    context: { defaultPrivacyMode: true, remoteOs: "macos" },
    appCards: [physical],
    onAction: () => ({ ok: true })
  });
  await defaultMac.runTo(300);
  assert.deepEqual(defaultMac.launches, ["1"]);
  assert.deepEqual(defaultMac.actions.filter(a => a !== "window_state"), ["set_privacy_curtain"]);
  assert.equal(defaultMac.elements.get("hl-cap-privacy").classList.names.has("is-active"), true);
  assert.equal(JSON.parse(defaultMac.storage.get("mw-streaming-settings")).others_off, false);

  const virtualPrivacy = setup({ context: { defaultPrivacyMode: true } });
  const launchSettings = [];
  const backend = { launchApp: (_, __, settings) => launchSettings.push(settings) };
  virtualPrivacy.configure(undefined);
  virtualPrivacy.configure(backend);
  virtualPrivacy.app._lastStreamingSettings = { others_off: false };
  virtualPrivacy.app._restoreLiveQuality = function() { this._lastStreamingSettings.others_off = false; };
  virtualPrivacy.app._seamlessRelaunch = () => assert.fail("privacy must use an in-place relaunch");
  virtualPrivacy.app._relaunchTransport = index => backend.launchApp("native", "2", { index, others_off: false });
  await virtualPrivacy.runTo(300);
  virtualPrivacy.app._restoreLiveQuality();
  await virtualPrivacy.app._seamlessRelaunch(2);
  assert.equal(virtualPrivacy.app._lastStreamingSettings.others_off, true);
  assert.equal(launchSettings[0].others_off, true);
  assert.equal(launchSettings[0].index, 2);

  // When host clears curtain while streaming Virtual Display mid-relaunch, controller defers and returns once switchable.
  const virtualRecoverSwitches = [];
  const virtualRecoverSim = setup({
    context: { defaultPrivacyMode: true, virtualDisplayReady: true },
    appCards: [physical, virtual],
    hostCards: [physical, virtual],
    onAction: ({ action }) => action === "window_state" ? { ok: true, curtainActive: false } : { ok: true, curtainActive: true }
  });
  virtualRecoverSim.app._lastStreamingSettings = { others_off: true };
  virtualRecoverSim.app._relaunchTransport = function() {
    virtualRecoverSwitches.push([this._lastStreamApp.id, this._lastStreamingSettings.others_off]);
    this._startStreamView({ _firstFrameRendered: true });
  };
  await virtualRecoverSim.runTo(300);
  virtualRecoverSim.app._startStreamView({ _firstFrameRendered: true });
  virtualRecoverSim.app._relaunching = true;
  await virtualRecoverSim.runTo(5500);
  assert.equal(virtualRecoverSim.elements.get("hl-cap-privacy").classList.names.has("is-active"), false);
  assert.deepEqual(virtualRecoverSwitches, []);
  virtualRecoverSim.app._relaunching = false;
  await virtualRecoverSim.runTo(5800);
  assert.deepEqual(virtualRecoverSwitches, [[1, false]]);

  // Quitting mid-relaunch (streamView === null) aborts startup and asks host to quit.
  const midRelaunchSim = setup();
  const quitHostTargets = [];
  midRelaunchSim.window.__HOMELOOK_QUIT_HOST__ = id => {
    quitHostTargets.push(id);
    return Promise.resolve();
  };
  await midRelaunchSim.runTo(300);
  midRelaunchSim.app.streamView = null;
  midRelaunchSim.app._relaunching = true;
  await midRelaunchSim.elements.get("hl-cap-quit").onclick();
  assert.deepEqual(midRelaunchSim.stopped, ["abort"]);
  assert.deepEqual(quitHostTargets, ["moonlightweb-native-host"]);
  assert.ok(midRelaunchSim.actions.includes("close"));
}

async function checkStreamSettings() {
  const requested = [];
  const sim = setup({
    onAction({ action, settings, scaleMode }) {
      if (action === "window_state") return { ok: true };
      if (action === "save_scale_mode") {
        requested.push({ action, scaleMode });
        return { ok: true, scaleMode };
      }
      assert.equal(action, "save_stream_settings");
      requested.push(settings);
      return { ok: true, streamSettings: settings, moonlight: { stream_fps: settings.fps } };
    }
  });
  const media = { getBoundingClientRect: () => ({ left: 5, top: 6, width: 1400, height: 900 }) };
  const containRect = { left: 5, top: 56, width: 1400, height: 800 };
  let invalidated = 0, refocused = 0, relaunches = 0;
  sim.app._seamlessRelaunch = () => { relaunches++; };
  sim.app._lastStreamingSettings = { stream_fps: 60 };
  sim.app._degradeOverrides = { stream_height: 720 };
  await sim.runTo(300);
  const view = {
    _firstFrameRendered: true, videoEl: media,
    _computeMediaRect: () => containRect,
    _invalidateMediaRect: () => invalidated++,
    _refocusCapture: () => refocused++
  };
  sim.app._startStreamView(view);
  await sim.runTo(600);
  assert.equal(view._computeMediaRect(media), containRect);
  const host = sim.elements.get("hl-cap-host");
  const popover = sim.elements.get("hl-stream-popover");
  const scale = sim.elements.get("hl-sp-scale");
  const fps = sim.elements.get("hl-sp-fps");
  const apply = sim.elements.get("hl-sp-apply");
  host.onclick();
  assert.equal(popover.hidden, false);
  fps.value = "30";
  sim.elements.get("hl-sp-cancel").onclick();
  assert.equal(popover.hidden, true);
  assert.equal(refocused, 1);
  host.onclick();
  assert.equal(fps.value, "60");
  scale.value = "fill";
  await apply.onclick();
  assert.deepEqual(requested[0], { scale_mode: "fill" });
  assert.equal(relaunches, 0);
  assert.equal(sim.storage.get("mw-hl-display-scale"), "fill");
  assert.equal(sim.body.classList.names.has("hl-scale-fill"), true);
  assert.ok(invalidated > 1);
  assert.deepEqual({ ...view._computeMediaRect() }, media.getBoundingClientRect());
  assert.deepEqual(sim.app._degradeOverrides, { stream_height: 720 });
  host.onclick();
  fps.value = "0";
  await apply.onclick();
  assert.equal(requested[1].fps, 0);
  assert.equal(sim.app._lastStreamingSettings.stream_fps, 0);
  assert.equal(sim.app._degradeOverrides, null);
  assert.equal(relaunches, 1);
  host.onclick();
  assert.equal(fps.value, "0");
}

run().then(checkWindowState).then(checkPrivacyAcknowledgement).then(checkStreamSettings)
  .catch(error => { console.error(error); process.exitCode = 1; });
"###;

    fn run_node(script: &str) {
        use std::io::Write;
        use std::process::{Command, Stdio};

        let mut node = match Command::new("node")
            .arg("-")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
        {
            Ok(child) => child,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return,
            Err(error) => panic!("could not start Node: {error}"),
        };
        node.stdin.take().unwrap()
            .write_all(script.as_bytes())
            .unwrap();
        let output = node.wait_with_output().unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    }

    #[test]
    fn display_launch_and_transport_recovery() {
        let context = json!({
            "origin": "http://localhost:49200", "hostName": "Test host", "safePin": "123456",
            "controllerMonitors": 2, "rawStreamSettings": StreamSettings::default(),
        });
        let init = serde_json::to_string(&build_direct_stream_init_js("{}", &context.to_string())).unwrap();
        // Inject context overrides into separate copies of the initialization script.
        let context = serde_json::to_string(&context.to_string()).unwrap();
        run_node(&format!(
            "const initTemplate = {init};\nconst defaultContext = {context};\n{DISPLAY_SIMULATION}"
        ));
    }

    const PAIRING_CRYPTO_FIXTURE: &str = r#"const ALGORITHM = { name: 'ECDSA', namedCurve: 'P-256' };
export function onPlainLoopback(loc = globalThis.location) { return loc.protocol === 'http:'; }
function openDb() { throw new Error('IndexedDB used'); }
function dbGet(db, key) { throw new Error('IndexedDB read'); }
function dbPut(db, key, value) { throw new Error('IndexedDB write'); }
const base64ToBytes = value => Uint8Array.from(atob(value), c => c.charCodeAt(0));
const bytesToBase64 = value => btoa(String.fromCharCode(...value));
async function identity() {
    if (onPlainLoopback()) throw new Error('plain loopback');
    if (!globalThis.crypto?.subtle || !globalThis.indexedDB) return null;
    const db = await openDb();
    let record = await dbGet(db, 'mw-bind-v1');
    if (!record) {
        const pair = await crypto.subtle.generateKey(ALGORITHM, false, ['sign', 'verify']);
        record = { privateKey: pair.privateKey, publicKeySpki: new Uint8Array([1, 2, 3]), hostId: 'host' };
        await dbPut(db, 'mw-bind-v1', record);
    }
    db.close();
    return record;
}
async function clearIdentity() {
    if (onPlainLoopback() || !globalThis.indexedDB) return;
    const db = await openDb();
    await dbPut(db, 'mw-bind-v1', undefined);
    db.close();
}"#;

    const PAIRING_CRYPTO_SIMULATION: &str = r#"const assert = require('node:assert/strict');
const vm = require('node:vm');
const key = 'mw-hl-bind:mw-bind-v1';
const storage = new Map();
const context = vm.createContext({
    location: { protocol: 'http:' },
    crypto: require('node:crypto').webcrypto, atob, btoa,
    localStorage: {
        getItem: key => storage.get(key) ?? null,
        setItem: (key, value) => storage.set(key, value),
        removeItem: key => storage.delete(key),
    }
});
vm.runInContext(pairingScript.replace('export function', 'function'), context);
async function run() {
    assert.equal(context.onPlainLoopback(), true);
    context.__HOMELOOK_PROXY__ = true;
    assert.equal(context.onPlainLoopback(), false);
    const db = await context.openDb();
    assert.equal(db.__hlLocal, true);
    assert.doesNotThrow(() => db.close());
    const generated = await context.identity();
    const saved = storage.get(key);
    const loaded = await context.identity();
    assert.equal(storage.get(key), saved);
    assert.equal(generated.privateKey.extractable, true);
    assert.equal(loaded.privateKey.extractable, true);
    assert.equal(loaded.hostId, 'host');
    assert.deepEqual(Array.from(loaded.publicKeySpki), [1, 2, 3]);
    for (const corrupt of ['{', JSON.stringify({ ...JSON.parse(saved), jwk: {} })]) {
        storage.set(key, corrupt);
        assert.equal(await context.dbGet(db, 'mw-bind-v1'), undefined);
        assert.equal(storage.has(key), false);
        storage.set(key, corrupt);
        assert.equal((await context.identity()).privateKey.type, 'private');
        assert.notEqual(storage.get(key), corrupt);
    }
    await context.clearIdentity();
    assert.equal(storage.has(key), false);
}
run().catch(error => { console.error(error); process.exitCode = 1; });"#;

    #[test]
    fn pairing_crypto_recovers_corrupt_local_identity() {
        let script = rewrite_moonlight_asset("/js/util/pairingCrypto.js", PAIRING_CRYPTO_FIXTURE.as_bytes()).unwrap();
        let script = serde_json::to_string(std::str::from_utf8(&script).unwrap()).unwrap();
        run_node(&format!("const pairingScript = {script};\n{PAIRING_CRYPTO_SIMULATION}"));
    }

    #[tokio::test]
    async fn shutdown_cancels_pending_sessions_and_allows_a_retry() {
        let state = SessionManager::new();
        for synchronous in [false, true] {
            let (cancel_tx, cancel_rx) = oneshot::channel();
            state.lock().await.sessions.insert("target".into(), SessionHandle {
                generation: 1,
                easytier_child: None,
                kill_requested: false,
                phase: SessionPhase::Starting(cancel_tx),
            });
            if synchronous {
                state.lock().await.close_all_sync();
            } else {
                shutdown_all_sessions(&state).await.unwrap();
            }
            assert!(cancel_rx.await.is_err());
            assert!(state.lock().await.sessions.is_empty());
        }
        shutdown_all_sessions(&state).await.unwrap();
    }

    #[test]
    fn test_rewrite_moonlight_asset_bypasses_gate_and_injects_direct_shell() {
        let html = b"<html><head><title>MoonlightWeb</title></head><body></body></html>";
        let out_html =
            String::from_utf8(rewrite_moonlight_asset("/", html).unwrap()).unwrap();
        assert!(out_html.contains("homelook-direct-css"));
        assert!(out_html.contains("#homelook-capsule"));

        let pc = b"export function onPlainLoopback(loc = globalThis.location) { return loc.protocol === 'http:'; }";
        let out_pc = String::from_utf8(
            rewrite_moonlight_asset("/js/util/pairingCrypto.js", pc).unwrap(),
        )
        .unwrap();
        assert!(out_pc.contains("if (globalThis.__HOMELOOK_PROXY__) return false;"));

        let app_js = b"if (window.location.protocol === 'http:' && (await this._initPlainHttpTv())) return;\nif (window.location.protocol === 'http:' && !this._plainHttpTv) { this._renderInsecureGate(main); }\nawait BackendClient.quitApp(host.uuid, { session_slot: 0 });\nMoonlightApp.init();";
        let out_app =
            String::from_utf8(rewrite_moonlight_asset("/js/app.js", app_js).unwrap()).unwrap();
        assert!(out_app.contains("!window.__HOMELOOK_PROXY__ && (await this._initPlainHttpTv())"));
        assert!(out_app.contains("!this._plainHttpTv && !window.__HOMELOOK_PROXY__"));
        assert!(out_app.contains("typeof MoonlightApp !== 'undefined' ? MoonlightApp : undefined"));
        assert!(out_app.contains("typeof BackendClient !== 'undefined' ? BackendClient : undefined"));
        assert!(out_app.contains("typeof devicePixelSize !== 'undefined' ? devicePixelSize : undefined"));
        assert!(out_app.contains("typeof resolveStreamSize !== 'undefined' ? resolveStreamSize : undefined"));
        assert!(out_app.contains("if (this?._homeLookMayQuitAbortedLaunch !== false)"));
        assert!(out_app.contains("typeof result !== 'undefined' && result && typeof result.slot === 'number' ? result.slot : 0"));
    }

    #[test]
    fn mismatched_moonlight_app_can_start_without_optional_bindings() {
        let script = rewrite_moonlight_asset("/js/app.js", b"MoonlightApp.init();").unwrap();
        let script = serde_json::to_string(std::str::from_utf8(&script).unwrap()).unwrap();
        let test = r#"
const assert = require('node:assert/strict');
const vm = require('node:vm');
let initialized = false;
const window = { __HOMELOOK_CONFIGURE_BACKEND__(backend) { assert.equal(backend, undefined); } };
vm.runInNewContext(script, { window });
vm.runInNewContext(script, { window, MoonlightApp: { init() { initialized = true; } } });
assert.equal(initialized, true);
assert.equal(window.__HOMELOOK_DEVICE_PIXEL_SIZE__, undefined);
assert.equal(window.__HOMELOOK_RESOLVE_STREAM_SIZE__, undefined);
"#;
        run_node(&format!("const script = {script};\n{test}"));
    }

    #[test]
    fn fullscreen_resolution_uses_even_viewport_pixels() {
        let source = b"export function devicePixelSize(win) { return (win || globalThis.window).screen; }";
        let script = rewrite_moonlight_asset("/js/util/StreamResolution.js", source).unwrap();
        let script = std::str::from_utf8(&script).unwrap().replace("export function", "function");
        let test = r#"
const assert = require('node:assert/strict');
globalThis.window = {
    screen: { width: 1512, height: 982 },
    innerWidth: 1441, innerHeight: 901, devicePixelRatio: 1.5,
};
globalThis.__HOMELOOK_FULLSCREEN__ = true;
assert.deepEqual(devicePixelSize(), window.screen);
globalThis.__HOMELOOK_PROXY__ = true;
assert.deepEqual(devicePixelSize(), { width: 2162, height: 1352 });
assert.deepEqual(devicePixelSize({ innerWidth: 701, innerHeight: 901 }), { width: 900, height: 700 });
assert.deepEqual(devicePixelSize({ innerWidth: 0, screen: window.screen }), window.screen);
globalThis.__HOMELOOK_FULLSCREEN__ = false;
assert.deepEqual(devicePixelSize(), window.screen);
"#;
        run_node(&format!("{script}\n{test}"));
    }

    #[test]
    fn rewrites_only_the_stream_first_frame_timer() {
        let script = b"setTimeout(before, 15000);\nthis._noVideoTimer = setTimeout(() => {\n    console.error('No video 15s after connect');\n  }, 15000);\nsetTimeout(after, 15000);";
        let rewritten = rewrite_moonlight_asset("/js/ui/StreamView.js", script).unwrap();
        assert_eq!(rewritten, b"setTimeout(before, 15000);\nthis._noVideoTimer = setTimeout(() => {\n    console.error('No video 25s after connect');\n  }, 25000);\nsetTimeout(after, 15000);".to_vec());
    }
}
