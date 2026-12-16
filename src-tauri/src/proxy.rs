use crate::host::{
    build_direct_http_client, configure_hidden_command, fallback_cached_bootstrap_peers,
    find_easytier_cli, find_easytier_core, patch_stream_settings_with_emit, resolve_bootstrap_peers_direct, unix_now,
    HandshakeResponse, HostManager, StreamSettings, HANDSHAKE_PORT, HOST_RPC_PORT, MOONLIGHT_HTTPS_PORT,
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
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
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
const MAX_CLIPBOARD_IMAGE_BYTES: usize = 16 * 1024 * 1024;
const WINDOW_CONTROL_PATH: &str = "/__homelook__/window";

enum SessionPhase {
    Starting(oneshot::Sender<()>),
    Active {
        primary_window: WebviewWindow,
        split_windows: HashMap<String, WebviewWindow>,
        failed_split_window: Option<WebviewWindow>,
        proxy_task: JoinHandle<()>,
        first_frame: Option<oneshot::Sender<()>>,
        tunnel_command: Box<Command>,
        end_lock_meta: (u16, String),
        session_id: String,
        end_notified: AtomicBool,
        last_privacy_gen: Arc<AtomicU64>,
        vdd_needs_exit: Arc<AtomicBool>,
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
    route: TunnelRoute,
    stream_context: Value,
    window_token: String,
    last_privacy_gen: Arc<AtomicU64>,
    vdd_action_lock: Mutex<()>,
    vdd_needs_exit: Arc<AtomicBool>,
    session_id: String,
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

    fn init_script(&self, label: &str, settings: &StreamSettings) -> String {
        let mut context = self.stream_context.clone();
        context["windowLabel"] = json!(label);
        context["rawStreamSettings"] = json!(settings);
        context["moonlightSettings"] = Value::Object(settings.to_moonlight_json());
        build_direct_stream_init_js(&context.to_string())
    }
}

struct SessionEndNotification {
    port: u16,
    passcode: String,
    session_id: String,
    privacy_gen: u64,
    vdd_needs_exit: bool,
}

impl SessionEndNotification {
    async fn send(self) {
        if self.vdd_needs_exit {
            let _ = send_host_action_json(
                self.port, &self.passcode, &self.session_id, "vdd_exit", SESSION_END_TIMEOUT,
            ).await;
        }
        send_session_end(self.port, &self.passcode, &self.session_id, self.privacy_gen, true).await;
    }
}

struct SessionHandle {
    generation: u64,
    easytier_child: Option<Child>,
    kill_requested: bool,
    phase: SessionPhase,
    pending_end: Option<oneshot::Receiver<SessionEndNotification>>,
}

impl SessionHandle {
    fn begin_stopping(&mut self) -> Option<SessionEndNotification> {
        if matches!(self.phase, SessionPhase::Stopping(_)) {
            return None;
        }
        if let SessionPhase::Active {
            primary_window,
            split_windows,
            failed_split_window,
            proxy_task,
            end_lock_meta: (port, passcode),
            session_id,
            end_notified,
            last_privacy_gen,
            vdd_needs_exit,
            ..
        } = std::mem::replace(&mut self.phase, SessionPhase::Stopping(None)) {
            let gen = last_privacy_gen.load(Ordering::Acquire);
            proxy_task.abort();
            self.phase = SessionPhase::Stopping(Some(proxy_task));
            for window in split_windows.into_values().chain(failed_split_window) {
                let _ = window.close();
            }
            let _ = primary_window.close();
            if !end_notified.swap(true, Ordering::AcqRel) {
                return Some(SessionEndNotification {
                    port, passcode, session_id, privacy_gen: gen,
                    vdd_needs_exit: vdd_needs_exit.load(Ordering::Acquire),
                });
            }
        }
        None
    }

    async fn stop_and_take_end_notification(&mut self) -> Option<SessionEndNotification> {
        let active_end = self.begin_stopping();
        match self.pending_end.take() {
            Some(pending_end) => pending_end.await.ok(),
            None => active_end,
        }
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
        if let Some(notification) = session.stop_and_take_end_notification().await {
            notification.send().await;
        }
        let kill_error = session.start_kill().err();
        session.finish_stopping(tokio::time::Instant::now() + STOP_TIMEOUT, kill_error).await?;
        self.sessions.remove(device_id);
        Ok(())
    }

    fn session_mut(&mut self, device_id: &str, generation: u64) -> Option<&mut SessionHandle> {
        self.sessions.get_mut(device_id).filter(|session| session.generation == generation)
    }

    #[cfg(test)]
    fn close_all_sync(&mut self) {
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
        if let Some(notification) = session.stop_and_take_end_notification().await {
            notifications.spawn(notification.send());
        }
    }
    let _ = tokio::time::timeout(SESSION_END_TIMEOUT * 3, async {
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

async fn close_session_generation(state: Arc<Mutex<SessionManager>>, device_id: String, generation: u64) {
    let mut manager = state.lock().await;
    if manager.session_mut(&device_id, generation).is_some() {
        // The reaper retries if the tunnel or proxy hasn't stopped yet.
        let _ = manager.close_session(&device_id).await;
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
            // The loopback window can restart a lost tunnel on the original ports.
            SessionPhase::Active { proxy_task, .. } => proxy_task.is_finished(),
            SessionPhase::Stopping(_) => true,
        };
        if should_stop && manager.close_session(&device_id).await.is_ok() {
            return;
        }
    }
}

async fn request_host_action(
    port: u16,
    passcode: &str,
    session_id: &str,
    action: &str,
    timeout: Duration,
) -> (Option<u16>, Option<Value>) {
    let Ok(client) = build_direct_http_client(timeout) else {
        return (None, None);
    };
    let ts = unix_now();
    let sig = sign_host_action(passcode, action, ts);
    let url = format!(
        "http://127.0.0.1:{port}/api/host-action?action={action}&ts={ts}&sig={sig}&session={session_id}",
    );
    let Ok(resp) = client.get(url).send().await else {
        return (None, None);
    };
    let status = resp.status();
    if !status.is_success() {
        return (Some(status.as_u16()), None);
    }
    let body = resp.json::<Value>().await.ok();
    (Some(status.as_u16()), body)
}

async fn send_host_action_status_json(
    port: u16,
    passcode: &str,
    session_id: &str,
    action: &str,
    timeout: Duration,
) -> (Option<u16>, Option<Value>) {
    let (status, body) = request_host_action(port, passcode, session_id, action, timeout).await;
    (status, body.filter(|body| body["ok"].as_bool() == Some(true)))
}

async fn send_host_action_json(
    port: u16,
    passcode: &str,
    session_id: &str,
    action: &str,
    timeout: Duration,
) -> Option<Value> {
    send_host_action_status_json(port, passcode, session_id, action, timeout).await.1
}

async fn send_session_end(
    port: u16,
    passcode: &str,
    session_id: &str,
    gen: u64,
    allow_legacy_fallback: bool,
) {
    let action = format!("session_end:{gen}");
    let (status, body) =
        send_host_action_status_json(port, passcode, session_id, &action, SESSION_END_TIMEOUT).await;
    if body.is_none() {
        let retry_action = match status {
            Some(400) if allow_legacy_fallback => "session_end",
            Some(400) => return,
            _ => &action,
        };
        let _ = send_host_action_json(port, passcode, session_id, retry_action, SESSION_END_TIMEOUT).await;
    }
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

struct TunnelRoute {
    cli: Option<PathBuf>,
    rpc: u16,
    host_ip: String,
}

impl TunnelRoute {
    async fn read(&self) -> Option<Value> {
        let mut cmd = Command::new(self.cli.as_ref()?);
        configure_hidden_command(&mut cmd);
        cmd.kill_on_drop(true).args([
            "--rpc-portal", &format!("127.0.0.1:{}", self.rpc), "-o", "json", "peer",
        ]);
        let output = tokio::time::timeout(Duration::from_millis(900), cmd.output()).await.ok()?.ok()?;
        if !output.status.success() {
            return None;
        }
        parse_tunnel_route(&output.stdout, &self.host_ip)
    }
}

fn parse_tunnel_route(peers: &[u8], host_ip: &str) -> Option<Value> {
    let peers: Vec<Value> = serde_json::from_slice(peers).ok()?;
    let peer = peers.iter().find(|entry| {
        ["ipv4", "cidr"].iter().any(|key| {
            entry[*key].as_str().and_then(|ip| ip.trim().split('/').next()) == Some(host_ip)
        })
    })?;
    let cost = peer["cost"].as_str()?.trim().to_ascii_lowercase();
    let path = match cost.split('(').next()?.trim() {
        "p2p" | "direct" => "direct",
        "relay" | "relayed" => "relay",
        _ if cost.parse::<u32>().is_ok_and(|hops| hops > 1) => "relay",
        _ => return None,
    };
    Some(json!({ "path": path, "rttMs": peer["lat_ms"], "loss": peer["loss_rate"] }))
}

struct ClientTunnel {
    command: Box<Command>,
    rpc: u16,
    handshake: u16,
    https: u16,
    media: u16,
}

fn spawn_easytier_client(
    et_bin: &Path,
    instance_name: &str,
    client_ip: &str,
    target_ip: &str,
    network_name: &str,
    network_secret: &str,
    bootstrap_peers: &[String],
) -> Result<(Child, ClientTunnel), String> {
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
    Ok((child, ClientTunnel {
        command: Box::new(cmd), rpc, handshake: fwd_hs, https: fwd_https, media: fwd_media_udp,
    }))
}

fn handshake_url(port: u16, passcode: &str, session_id: &str) -> String {
    let ts = unix_now();
    let sig = sign_handshake(passcode, ts);
    format!("http://127.0.0.1:{port}/api/handshake?ts={ts}&sig={sig}&session={session_id}")
}

fn safe_pin(pin: &str) -> &str {
    let pin = pin.trim();
    if pin.len() == 6 && pin.bytes().all(|c| c.is_ascii_digit()) { pin } else { "" }
}

async fn reprobe_handshake(meta: &SessionProxyMeta) -> Value {
    let Ok(client) = build_direct_http_client(Duration::from_secs(4)) else {
        return json!({ "ok": false });
    };
    let url = handshake_url(meta.fwd_hs, &meta.passcode, &meta.session_id);
    let Ok(response) = client.get(url).send().await else {
        return json!({ "ok": false });
    };
    if !response.status().is_success() {
        return json!({ "ok": false, "refused": response.status() == reqwest::StatusCode::UNAUTHORIZED });
    }
    let Ok(hs) = response.json::<HandshakeResponse>().await else {
        return json!({ "ok": false });
    };
    if !hs.cert_sha256.trim().eq_ignore_ascii_case(meta.stream_context["certSha256"].as_str().unwrap_or("")) {
        return json!({ "ok": false, "refused": true });
    }
    json!({ "ok": true, "safePin": safe_pin(&hs.access_pin) })
}

async fn wait_for_remote_handshake(
    state: &Arc<Mutex<SessionManager>>,
    device_id: &str,
    generation: u64,
    port: u16,
    passcode: &str,
    session_id: &str,
    cancel_rx: &mut oneshot::Receiver<()>,
) -> Result<HandshakeResponse, String> {
    let http_client = build_direct_http_client(Duration::from_secs(10))?;
    let handshake_attempted = Arc::new(AtomicBool::new(false));
    let handshake = async {
        let mut failed_attempts = 0;
        loop {
            let url = handshake_url(port, passcode, session_id);
            handshake_attempted.store(true, Ordering::Release);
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
    let result = tokio::select! {
        biased;
        _ = cancel_rx => Err(CONNECTION_CANCELLED.to_string()),
        error = check_child => error,
        result = tokio::time::timeout(Duration::from_secs(25), handshake) => {
            result.unwrap_or_else(|_| Err("P2P 握手超时，请确认对方在线且验证码正确".to_string()))
        }
    };
    if result.is_err() && handshake_attempted.load(Ordering::Acquire) {
        send_session_end(port, passcode, session_id, 0, false).await;
    }
    result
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
    let (pending_end_tx, pending_end_rx) = oneshot::channel();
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
            pending_end: Some(pending_end_rx),
        });
        generation
    };
    tokio::spawn(reap_session(Arc::clone(session_state), device_id.to_string(), generation));

    let start_tunnel = async {
        let resolved_peers = tokio::time::timeout(
            Duration::from_secs(8),
            resolve_bootstrap_peers_direct(&cfg.bootstrap_peers),
        )
        .await
        .unwrap_or_else(|_| fallback_cached_bootstrap_peers(&cfg.bootstrap_peers));
        if resolved_peers.is_empty() {
            return Err("无法解析任何可信的 EasyTier 引导节点".into());
        }
        let mut manager = session_state.lock().await;
        let session = manager.session_mut(device_id, generation)
            .filter(|session| matches!(session.phase, SessionPhase::Starting(_)))
            .ok_or_else(|| CONNECTION_CANCELLED.to_string())?;
        let salt: u8 = rand::thread_rng().gen();
        let (child, tunnel) = spawn_easytier_client(
            &et_bin,
            &format!("homelook-client-{device_id}"),
            &creds.controller_ip(salt),
            &creds.host_ip,
            &creds.network_name,
            &creds.network_secret,
            &resolved_peers,
        )?;
        session.easytier_child = Some(child);
        Ok(tunnel)
    };

    let connect = async {
        let tunnel = tokio::select! {
            biased;
            _ = &mut cancel_rx => Err(CONNECTION_CANCELLED.to_string()),
            result = start_tunnel => result,
        }?;
        let fwd_hs = tunnel.handshake;
        let session_id = hex::encode(rand::thread_rng().gen::<[u8; 16]>());
        let hs = wait_for_remote_handshake(
            session_state, device_id, generation, fwd_hs, passcode, &session_id, &mut cancel_rx,
        ).await?;
        // Publish cleanup before any further await so stopping can notify through the live tunnel.
        let _ = pending_end_tx.send(SessionEndNotification {
            port: fwd_hs, passcode: passcode.to_owned(), session_id: session_id.clone(),
            privacy_gen: 0, vdd_needs_exit: hs.virtual_display_active,
        });
        let expected_sha256: [u8; 32] = hex::decode(hs.cert_sha256.trim())
            .map_err(|_| "远端证书指纹格式无效".to_string())?
            .try_into()
            .map_err(|_| "远端证书指纹长度无效".to_string())?;

        let route = TunnelRoute {
            cli: find_easytier_cli(app), rpc: tunnel.rpc, host_ip: creds.host_ip.clone(),
        };
        let (controller_monitors, initial_route) = tokio::join!(controller_monitor_count(app), route.read());
        let mut manager = session_state.lock().await;
        let session = manager.session_mut(device_id, generation)
            .filter(|session| matches!(session.phase, SessionPhase::Starting(_)))
            .ok_or_else(|| CONNECTION_CANCELLED.to_string())?;
        let (ipv4, ipv6) = bind_loopback_listeners(device_id)
            .map_err(|e| format!("绑定本地代理端口失败: {e}"))?;
        let local_port = ipv4.local_addr().map_err(|e| e.to_string())?.port();
        let window_token = hex::encode(rand::thread_rng().gen::<[u8; 32]>());
        let last_privacy_gen = Arc::new(AtomicU64::new(0));
        let vdd_needs_exit = Arc::new(AtomicBool::new(hs.virtual_display_active));
        let meta = Arc::new(SessionProxyMeta {
            device_id: device_id.to_owned(),
            generation,
            passcode: passcode.to_owned(),
            hostname: hs.hostname.clone(),
            local_port,
            fwd_hs,
            route,
            stream_context: json!({
                "safePin": safe_pin(&hs.access_pin),
                "mediaPort": tunnel.media,
                "tunnel": true,
                "route": initial_route,
                "hostName": hs.hostname,
                "remoteOs": hs.os,
                "controllerOs": std::env::consts::OS,
                "controllerMonitors": controller_monitors,
                "initialFullscreen": false,
                "certSha256": hex::encode(expected_sha256),
                "defaultPrivacyMode": cfg.default_privacy_mode || hs.default_privacy_mode,
                "virtualDisplayReady": hs.virtual_display_ready,
                "virtualDisplayActive": hs.virtual_display_active,
                "defaultVirtualDisplay": cfg.default_virtual_display || hs.default_virtual_display,
                "inputPermissionOk": hs.input_permission_ok,
                "origin": format!("http://localhost:{local_port}"),
                "windowToken": window_token,
            }),
            window_token,
            last_privacy_gen: Arc::clone(&last_privacy_gen),
            vdd_action_lock: Mutex::new(()),
            vdd_needs_exit: Arc::clone(&vdd_needs_exit),
            session_id: session_id.clone(),
            session_state: Arc::clone(session_state),
            host_state: Arc::clone(host_state),
        });
        let label = meta.primary_label();
        let local_url = meta.local_url();
        let proxy_task = start_tls_loopback_proxy(
            app.clone(), meta.clone(), (ipv4, ipv6), tunnel.https, expected_sha256,
        )?;
        let open_window = || {
            let parsed_url = url::Url::parse(&local_url).map_err(|e| e.to_string())?;
            WebviewWindowBuilder::new(app, &label, WebviewUrl::External(parsed_url))
                .title(format!("HomeLook 远控 — {}", hs.hostname))
                .inner_size(1280.0, 800.0)
                .resizable(true)
                .disable_drag_drop_handler()
                .initialization_script(&meta.init_script(&label, &cfg.stream_settings))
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
                tauri::async_runtime::spawn(close_session_generation(
                    Arc::clone(&session_ref), device_ref.clone(), generation,
                ));
            }
        });
        let (first_frame, rendered) = oneshot::channel();
        session.pending_end = None;
        session.phase = SessionPhase::Active {
            primary_window: win,
            split_windows: HashMap::new(),
            failed_split_window: None,
            proxy_task,
            first_frame: Some(first_frame),
            tunnel_command: tunnel.command,
            end_lock_meta: (fwd_hs, passcode.to_owned()),
            end_notified: AtomicBool::new(false),
            last_privacy_gen,
            vdd_needs_exit,
            session_id,
        };
        // connect_remote returning success is the main window's "connected" signal.
        // Release the manager before the webview posts its first frame or closes.
        drop(manager);
        tokio::time::timeout(Duration::from_secs(180), rendered).await
            .map_err(|_| "等待远程桌面首帧超时".to_string())?
            .map_err(|_| CONNECTION_CANCELLED.to_string())?;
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

fn build_direct_stream_init_js(hl_ctx_json: &str) -> String {
    let max_upload_bytes = crate::transfer::MAX_UPLOAD_BYTES;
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
  const defaultPrivacyMode = !isSplitWindow && Boolean(ctx.defaultPrivacyMode);
  let privacyModeActive = false;
  let cachedDisplays = [];
  let splitOpen = false;
  let openingSplit = false;
  const wantsOthersOff = () => false;
  let splitFailed = false;
  let onSplitFailure;
  // These preferences belong to the controller. The host's stream settings
  // are shared by other controllers and are refreshed on each new session.
  const inputKey = "mw-hl-input";
  const streamKey = "mw-streaming-settings";
  function readStored(key) {{
    let raw;
    try {{ raw = localStorage.getItem(key); }} catch (_) {{ return null; }}
    try {{
      const saved = JSON.parse(raw);
      if (saved && typeof saved === "object" && !Array.isArray(saved)) return saved;
    }} catch (_) {{}}
    return {{}};
  }}
  function mergeStored(key, patch) {{
    const saved = readStored(key);
    if (!saved) return null;
    if (Object.keys(patch).some(k => saved[k] !== patch[k])) {{
      try {{ localStorage.setItem(key, JSON.stringify({{ ...saved, ...patch }})); }}
      catch (_) {{ return null; }}
    }}
    return {{ ...saved, ...patch }};
  }}
  function controllerInputs(saved) {{
    return {{ swap: saved?.swap === true, mic: saved?.mic === true, gamepad: saved?.gamepad !== false }};
  }}
  let inputPrefs = controllerInputs(readStored(inputKey));
  function streamInputs({{ mic, gamepad }} = inputPrefs) {{
    return {{
      ...(mic === undefined ? {{}} : {{ mic_chosen: mic, mic_enabled: mic, mic }}),
      ...(gamepad === undefined ? {{}} : {{ gamepad_enabled: gamepad }})
    }};
  }}
  try {{
    localStorage.setItem("mw_self_stream_warn", "off");
    const desired = {{ ...ctx.moonlightSettings, ...streamInputs(), quality_preset: ctx.rawStreamSettings?.quality_preset }};
    if (!isSplitWindow) desired.others_off = wantsOthersOff();
    mergeStored(streamKey, desired);
    if (!isSplitWindow) {{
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

  const {{ hostName }} = ctx;
  let safePin = ctx.safePin;
  const launchRates = new WeakMap();
  const viewAttempts = new WeakMap();
  let reconnect = null;
  let closingSent = false;
  let launchEpoch = 0;
  let prepareLaunch = settings => ({{ settings, adaptive: false }});

  function postWindowAction(action, fields = {{}}, keepalive = false) {{
    return fetch("/__homelook__/window", {{
      method: "POST",
      keepalive,
      headers: {{ "Content-Type": "application/json", "X-HomeLook-Window": ctx.windowToken }},
      body: JSON.stringify({{ ...fields, action, windowLabel: ctx.windowLabel }})
    }}).then(r => r.json()).catch(() => null);
  }}

  async function refreshSplitStatus() {{
    const result = await postWindowAction("split_status");
    if (typeof result?.open === "boolean") splitOpen = result.open;
    return splitOpen;
  }}

  const vddNamePattern = /mtt1337|vdd\s+by\s+mtt|moonlightweb\s+virtual|mttvdd/i;

  function displayNameText(model, name) {{
    return [name, model?.displayName, model?.name, model?.device?.model, model?.device?.key]
      .filter(Boolean).join(" ");
  }}

  function isVirtualDisplay(model, id, name) {{
    if (typeof model?.device?.screen === "string" || model?.isHostApp || model?.is_host_app || model?.hostApp) return false;
    const text = displayNameText(model, name);
    return String(id) === "1000"
      || model?.isVirtualDisplay === true
      || model?.isMadeForStream === true
      || model?.device?.display === "virtual"
      || model?.device?.virtual === true
      || model?.device?.key === "moonlightweb-virtual-display"
      || vddNamePattern.test(text)
      || /idddesk|iddesk|iddsample|iddcx|parsecvda|amyuni|gameviewer|virtual[\s_-]*(desktop|display|monitor|screen|adapter|driver)|虚拟(?:桌面|显示器|屏幕|屏)|串流专属/i.test(text);
  }}

  function isAppModelVirtual(model) {{
    return isVirtualDisplay(model, model?.id, model?.displayName || model?.name);
  }}

  function isModelHostApp(model, virtual = isAppModelVirtual(model)) {{
    return Boolean(model?.isHostApp || model?.is_host_app || model?.hostApp
      || typeof model?.device?.screen === "string"
      || (model && !model.device && !virtual));
  }}

  function isModelOff(model) {{
    const device = model?.device;
    const deviceOff = device?.isOff ?? device?.off ?? device?.disabled
      ?? (device?.active === false || device?.enabled === false || device?.state === "off");
    return Boolean(model?.isOff ?? model?.off ?? model?.is_off ?? model?.disabled
      ?? (model?.active === false || model?.state === "off" || deviceOff));
  }}

  function findAppModel(app, id) {{
    const key = String(id);
    const matches = model => String(model.id) === key;
    const selectedHost = app?._selectedHost;
    const streamHost = app?._lastStreamHost;
    const hostEntry = app?.hostListView?.appsByHost?.[nativeHostUuid];
    const hostModel = hostEntry?.apps?.find(matches);
    return (hostEntry?.fromCache !== true && hostModel)
      || (selectedHost?.uuid === nativeHostUuid && selectedHost.apps?.find(matches))
      || (streamHost?.uuid === nativeHostUuid && streamHost.apps?.find(matches))
      || hostModel;
  }}

  window.__HOMELOOK_CONFIGURE_BACKEND__ = backend => {{
    const launch = backend?.launchApp;
    if (typeof launch !== "function") return;
    backend.launchApp = async function(host, id, settings = {{}}) {{
      const epoch = launchEpoch;
      const attemptId = reconnect?.attempt?.id ?? 0;
      const requested = settings.stream_bitrate;
      const prepared = prepareLaunch(settings);
      settings = prepared.settings;
      const start = async options => {{
        if (closingSent || epoch !== launchEpoch) throw new Error("串流启动已取消");
        const result = await launch.call(this, host, id, options);
        if (result && typeof result === "object") {{
          viewAttempts.set(result, attemptId);
          if (options.stream_bitrate > 0) {{
            launchRates.set(result, {{ requested, effective: options.stream_bitrate, adaptive: prepared.adaptive }});
          }}
        }}
        return result;
      }};
      if (isSplitWindow) {{
        if (splitFailed) return {{ status: "dual_unavailable" }};
        const result = await start({{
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
        settings = {{ ...settings, others_off: wantsOthersOff() }};
      }}
      return start(settings);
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
    const retryButton = document.getElementById("hl-btn-retry");
    const closeButton = document.getElementById("hl-btn-close");
    retryButton.onclick = () => location.reload();
    closeButton.onclick = closeRemoteWindow;

    const zone = document.createElement("div");
    zone.id = "homelook-capsule-zone";
    zone.innerHTML = `
      <div class="hl-capsule-handle"></div>
      <div id="homelook-capsule">
        <button type="button" class="hl-cap-btn hl-cap-host" id="hl-cap-host" aria-controls="hl-stream-popover" aria-expanded="false" aria-label="串流设置"></button>
        <span class="hl-cap-status" id="hl-cap-status"></span>
        <button type="button" class="hl-cap-btn" id="hl-cap-screen" style="display:none">切屏</button>
        <button type="button" class="hl-cap-btn" id="hl-cap-split" style="display:none">分屏</button>
        <button type="button" class="hl-cap-btn" id="hl-cap-vdd" style="display:none">虚拟屏</button>
        <button type="button" class="hl-cap-btn" id="hl-cap-privacy">隐私屏</button>
        <button type="button" class="hl-cap-btn" id="hl-cap-keys" aria-controls="hl-keys" aria-expanded="false">快捷按键</button>
        <button type="button" class="hl-cap-btn" id="hl-cap-clip" title="发送本地剪贴板文本">剪贴板</button>
        <button type="button" class="hl-cap-btn" id="hl-cap-sound">声音</button>
        <button type="button" class="hl-cap-btn" id="hl-cap-stats">统计</button>
        <button type="button" class="hl-cap-btn" id="hl-cap-mini">小窗</button>
        <button type="button" class="hl-cap-btn" id="hl-cap-fs">全屏</button>
        <button type="button" class="hl-cap-btn hl-cap-danger" id="hl-cap-quit">断开</button>
      </div>
      <div id="hl-keys" hidden>
        <div class="hl-sp-toggles">
          <button type="button" class="hl-cap-btn" id="hl-cap-cad">Ctrl+Alt+Del</button>
          <button type="button" class="hl-cap-btn" id="hl-cap-lock">Win+L · 锁屏</button>
          <button type="button" class="hl-cap-btn" id="hl-cap-tab">Alt+Tab</button>
          <label><input id="hl-swap" type="checkbox">Cmd ↔ Ctrl 映射</label>
          <button type="button" class="hl-cap-btn" id="hl-cap-ime" aria-controls="hl-ime-bar" aria-pressed="false">本地输入法栏</button>
          <button type="button" class="hl-cap-btn" id="hl-image-send" title="本机 → 被控端">同步图片剪贴板</button>
          <button type="button" class="hl-cap-btn" id="hl-image-read">取回被控端图片</button>
        </div>
      </div>
      <div id="hl-stream-popover" hidden>
        <div class="hl-sp-grid">
          <label>画质<select id="hl-sp-quality">
            <option value="smooth">流畅 20M</option><option value="hd">高清 40M</option>
            <option value="original">原画 60M</option><option value="custom">自定义 (CBR)</option>
          </select></label>
          <label id="hl-sp-bitrate-field" hidden>码率 (Mbps)<input id="hl-sp-bitrate" type="number" min="5" max="120" step="1" required></label>
          <label>分辨率<select id="hl-sp-resolution">
            <option value="device">匹配窗口</option><option value="source">匹配源画面</option>
            <option value="1080p">1080P</option><option value="1440p">1440P</option><option value="2160p">2160P</option>
          </select></label>
          <label>帧率<select id="hl-sp-fps">
            <option value="0">自动</option><option value="30">30</option><option value="60">60</option>
            <option value="120">120</option><option value="144">144</option>
            <option value="240">240</option>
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
            <label><input id="hl-sp-mic" type="checkbox"><span id="hl-mic-state">麦克风透传</span></label>
            <label><input id="hl-sp-gamepad" type="checkbox">手柄透传</label>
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
    const inputLayer = document.createElement("div");
    inputLayer.id = "hl-input-layer";
    inputLayer.innerHTML = `
      <div id="hl-drop" hidden>松开发送到被控端下载目录</div>
      <div id="hl-ime-bar" hidden>
        <input id="hl-ime" type="text" aria-label="本地输入法" placeholder="本地输入，回车发送" autocomplete="off" spellcheck="false">
        <button type="button" class="hl-cap-btn" id="hl-ime-close" aria-label="关闭输入法栏">×</button>
      </div>`;
    document.body.appendChild(inputLayer);
    const hostButton = document.getElementById("hl-cap-host");
    const streamStatus = document.getElementById("hl-cap-status");
    hostButton.textContent = hostName;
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
    const vddButton = document.getElementById("hl-cap-vdd");
    const preAcquiredVdd = !isSplitWindow && ctx.virtualDisplayActive === true;
    const vddAvailable = preAcquiredVdd || (!isSplitWindow && Boolean(ctx.virtualDisplayReady));
    vddButton.style.display = vddAvailable ? "inline-flex" : "none";
    const splitButton = document.getElementById("hl-cap-split");
    const permBanner = document.getElementById("hl-perm-banner");
    const toast = document.getElementById("hl-toast");
    privacyButton.hidden = isSplitWindow;
    document.getElementById("hl-cap-cad").hidden = ctx.remoteOs === "macos";
    if (ctx.remoteOs === "macos") document.getElementById("hl-cap-lock").textContent = "锁屏";
    let permDismissed = false;
    document.getElementById("hl-perm-close").onclick = () => {{
      permDismissed = true;
      permBanner.hidden = true;
    }};
    let toastTimer;
    let noticeUntil = 0;
    function showToast(text, duration = 2200) {{
      if (text === "已应用" && Date.now() < noticeUntil) return;
      toast.textContent = text;
      toast.hidden = false;
      clearTimeout(toastTimer);
      toastTimer = setTimeout(() => {{ toast.hidden = true; }}, duration);
    }}
    const checkedFormats = new WeakSet();
    const pendingDowngrades = new Set();
    let pendingApply = null;
    window.__HOMELOOK_ON_DOWNGRADE__ = reasons => {{
      reasons.forEach(reason => pendingDowngrades.add(reason));
    }};
    function showStreamNotice(reasons, failure, success) {{
      const notice = reasons?.join("；");
      if (notice || failure) {{
        noticeUntil = Date.now() + 4500;
        showToast(failure && notice ? failure + "（" + notice + "）" : failure || notice, 4500);
      }} else if (success) showToast(success);
    }}
    function launchDowngrades(app, view, reasons) {{
      if (checkedFormats.has(view)) return [];
      checkedFormats.add(view);
      const notices = [...new Set([...(reasons || []), ...pendingDowngrades])];
      pendingDowngrades.clear();
      const settings = app._lastStreamingSettings;
      const hdr = view._hdrEnabled ?? app._nativeFormat?.hdr ?? settings?.hdr_enabled;
      const chroma = view._yuv444 ?? settings?.chroma_444_enabled;
      if (draftStreamSettings.hdr && hdr === false && !notices.some(s => /HDR|SDR/.test(s))) {{
        notices.push("当前屏幕或编解码器不支持 HDR，已回退至 SDR");
      }}
      if (draftStreamSettings.chroma_444 && chroma === false && !notices.some(s => s.includes("4:4:4"))) {{
        notices.push("当前编解码器不支持 4:4:4，已回退至 4:2:0");
      }}
      return notices;
    }}
    function settleApply(app, view) {{
      if (!pendingApply) return;
      const {{ target, downgrades, deadline }} = pendingApply;
      if (hasLiveFrame && view === target) {{
        showStreamNotice(launchDowngrades(app, view, downgrades), null, "已应用");
      }} else if (Date.now() >= deadline || (view !== target && app._standbyView !== target) || reconnect) {{
        showStreamNotice(downgrades, "串流设置已保存，重新连接失败");
      }} else return;
      pendingApply = null;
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
    let privacyChanging = false;
    let privacyCoverageUnverified = false;
    let nullCurtainPolls = 0;
    let activePrivacyGen = 0;
    let clientPrivacySeq = 0;
    let nextPrivacyPoll = 0;

    function refreshPrivacyButton() {{
      privacyButton.classList.toggle("is-active", privacyModeActive && !privacyCoverageUnverified);
      privacyButton.title = privacyCoverageUnverified ? "物理屏隐私遮罩未确认" : "";
      privacyButton.setAttribute("aria-pressed", String(privacyModeActive));
    }}
    function syncOthersOff(app) {{
      mergeStored(streamKey, {{ others_off: false }});
      if (app?._lastStreamingSettings) app._lastStreamingSettings.others_off = false;
    }}
    function updatePrivacyMode(enabled, privacyGen = 0) {{
      privacyModeActive = enabled;
      privacyCoverageUnverified = false;
      nullCurtainPolls = 0;
      activePrivacyGen = enabled ? privacyGen : 0;
      nextPrivacyPoll = Date.now() + 4000;
      refreshPrivacyButton();
    }}
    async function setPrivacyCurtain(app, enabled, current = () => !closingSent) {{
      const seq = ++clientPrivacySeq;
      privacyChanging = true;
      if (enabled) playCrtTransition();
      const res = await postWindowAction("set_privacy_curtain", enabled ? {{
        enabled: true, excludePhysical: false
      }} : {{
        enabled: false, ...(activePrivacyGen > 0 ? {{ privacyGen: activePrivacyGen }} : {{}})
      }});
      privacyChanging = false;
      if (seq !== clientPrivacySeq || !current()) return false;
      if (!res?.ok || res.curtainActive !== enabled) {{
        showToast(enabled ? "无法开启隐私屏" : "无法关闭隐私屏");
        return false;
      }}
      updatePrivacyMode(enabled, res.privacyGen);
      syncOthersOff(app);
      return true;
    }}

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
    let currentDisplayIdx = 0;
    let queuedDisplayId = null;
    let ignoredView = null;
    let activeViewRef = null;
    let streamViewEnteredAt = 0;
    let viewConnectedAt = 0;
    let viewGapStartedAt = 0;
    let relaunchStartedAt = 0;
    let startedViewEpoch = -1;
    let reconnectViewCount = 0;
    let lastLaunchEpoch = 0;
    let pendingSwitch = null;
    const vddDiscoveryTimeout = 26000;
    let vddState = preAcquiredVdd ? "active" : "off";
    const vddBusy = () => vddState === "entering" || vddState === "exiting";
    let defaultVddPending = vddAvailable && !preAcquiredVdd && ctx.defaultVirtualDisplay === true;
    let previousPhysicalDisplayId = null;
    let vddTransition = null;
    let vddCleanup = null;
    const guardedApps = new WeakSet();
    const scaledViews = new WeakSet();
    const presetBitrates = {{ smooth: 20, hd: 40, original: 60 }};
    let draftStreamSettings = normalizeStreamDraft(ctx.rawStreamSettings || {{}});
    let displayScale;
    const popover = document.getElementById("hl-stream-popover");
    const keys = document.getElementById("hl-keys");
    const keysButton = document.getElementById("hl-cap-keys");
    const micField = document.getElementById("hl-sp-mic");
    const padField = document.getElementById("hl-sp-gamepad");
    const applyButton = document.getElementById("hl-sp-apply");
    popover.onkeydown = popover.onkeyup = keys.onkeydown = keys.onkeyup = event => {{
      event.stopPropagation();
      if (event.key === "Escape" && !applyButton.disabled) closePopover();
    }};
    const fields = Object.fromEntries(Object.entries({{
      quality_preset: "quality", bitrate_mbps: "bitrate", resolution: "resolution",
      fps: "fps", scale_mode: "scale", video_codec: "codec", chroma_444: "chroma",
      hdr: "hdr", mute_host_audio: "mute",
    }}).map(([key, id]) => [key, document.getElementById("hl-sp-" + id)]));
    const toggleFields = ["chroma_444", "hdr", "mute_host_audio"];
    function clampBitrate(value) {{
      const bitrate = Number(value ?? presetBitrates.original);
      return Number.isFinite(bitrate) ? Math.min(120, Math.max(5, Math.round(bitrate))) : presetBitrates.original;
    }}
    function normalizeStreamDraft(settings) {{
      const preset = settings.quality_preset;
      return {{
        ...settings,
        quality_preset: preset === "custom" || Object.hasOwn(presetBitrates, preset) ? preset : "original",
        bitrate_mbps: clampBitrate(settings.bitrate_mbps),
      }};
    }}
    let hasLiveFrame = false;
    let nextAttemptId = 0;
    const retiredViews = new WeakSet();
    let route = ctx.route ?? ctx.connectionPath;
    let icePath = null;
    let sampleView, mediaStats, nextSample = 0, nextRouteCheck = 0;
    let badSamples = 0, goodSamples = 0, congested = false;
    function connectionPath() {{
      const path = String(route?.path ?? route ?? "").toLowerCase();
      if (icePath) return icePath;
      if (/relay|turn/.test(path)) return "relay";
      if (/^(direct|lan|p2p)$/.test(path)) return "direct";
      return null;
    }}
    function adaptiveBitrate(settings) {{
      // Leave custom CBR and Moonlight's own dynamic bitrate controller alone.
      return settings?.stream_bitrate_auto !== true
        && (settings?.quality_preset ?? draftStreamSettings.quality_preset) !== "custom";
    }}
    function limitedRate(kbps, adaptive) {{
      return adaptive && (connectionPath() === "relay" || congested)
        ? Math.min(kbps, 24000) : kbps;
    }}
    // Clamp only the outgoing request. Moonlight's settings and saved CBR remain the user's ceiling.
    prepareLaunch = settings => {{
      // MoonlightWeb checks browser support before launch. Preserve its veto.
      const mic = inputPrefs.mic && settings.mic_enabled !== false;
      settings = {{ ...settings, ...streamInputs(), mic, mic_enabled: mic }};
      const adaptive = adaptiveBitrate(settings);
      const rate = limitedRate(settings.stream_bitrate, adaptive);
      if (rate > 0 && rate < settings.stream_bitrate) {{
        settings = {{ ...settings, stream_bitrate: rate, stream_bitrate_auto: false }};
      }}
      return {{ settings, adaptive }};
    }};
    function configuredRate() {{
      return presetBitrates[draftStreamSettings.quality_preset] ?? draftStreamSettings.bitrate_mbps;
    }}
    function streamRate(app) {{
      const launched = launchRates.get(app?.streamView);
      if (launched) return launched;
      const requested = app?._degradeOverrides?.stream_bitrate || app?._lastStreamingSettings?.stream_bitrate || configuredRate() * 1000;
      return {{ requested, effective: requested, adaptive: adaptiveBitrate(app?._lastStreamingSettings) }};
    }}
    function codecName(codec) {{
      const name = String(codec ?? "").toLowerCase().replace(/^video\//, "").replace(".", "");
      if (/^(hevc|h265|hev1|hvc1)/.test(name)) return "HEVC";
      if (/^(av1|av01)/.test(name)) return "AV1";
      if (/^(h264|avc)/.test(name)) return "H.264";
      if (/^vp[89]$/.test(name)) return name.toUpperCase();
      return null;
    }}
    function refreshStreamStatusBadge(app = window.__HOMELOOK_APP__) {{
      const view = app?.streamView;
      const live = hasLiveFrame && view && (codecName(sampleView === view && mediaStats?.codec) || codecName(view.videoCodec));
      const configured = codecName(draftStreamSettings.video_codec) || "自动";
      const codec = live ? "实况 " + live : "配置 " + configured;
      const path = connectionPath();
      const pathLabel = path === "relay" ? "中继" : path === "direct" ? "直连" : "路径未知";
      const {{ requested, effective }} = streamRate(app);
      const rate = effective / 1000 + "M";
      const bitrate = effective < requested
        ? (path === "relay" ? "中继自适应 " : pathLabel + " · 弱网自适应 ") + rate
        : pathLabel + " · " + (app?._lastStreamingSettings?.stream_bitrate_auto ? "动态" : "CBR " + rate);
      const status = codec + " · " + bitrate;
      if (streamStatus.textContent !== status) streamStatus.textContent = status;
      hostButton.title = hostName + " · 串流设置 · " + status + "（配置 " + configured + " · CBR " + configuredRate() + "M）";
    }}
    function readMediaStats(report, sample) {{
      let pair, selected, inbound;
      report.forEach(stat => {{
        if (stat.type === "transport" && stat.selectedCandidatePairId) selected = report.get(stat.selectedCandidatePairId);
        if (stat.type === "candidate-pair" && (stat.selected || (stat.nominated && stat.state === "succeeded"))) pair = stat;
        if (stat.type === "inbound-rtp" && (stat.kind ?? stat.mediaType) === "video" && !stat.isRemote
            && (!inbound || stat.bytesReceived > inbound.bytesReceived)) inbound = stat;
      }});
      pair = selected || pair;
      if (pair) {{
        const local = report.get(pair.localCandidateId);
        const remote = report.get(pair.remoteCandidateId);
        const types = [local?.candidateType, remote?.candidateType];
        const address = remote?.address ?? remote?.ip;
        // The injected loopback ICE candidate can itself be carried over an EasyTier relay.
        if (types.includes("relay")) icePath = "relay";
        else if (types.every(t => ["host", "srflx", "prflx"].includes(t))) {{
          icePath = ctx.tunnel && (!address || address === "127.0.0.1" || address === "::1") ? null : "direct";
        }}
      }}
      let loss;
      if (inbound) {{
        sample.codec = report.get(inbound.codecId)?.mimeType;
        const prev = sample.previous;
        if (prev && prev.id === inbound.id) {{
          const received = inbound.packetsReceived - prev.packetsReceived;
          const lost = Math.max(0, inbound.packetsLost - prev.packetsLost);
          if (received >= 0 && received + lost > 0) loss = lost / (received + lost);
        }}
        sample.previous = inbound;
      }}
      return {{ rtt: pair?.currentRoundTripTime * 1000, loss }};
    }}
    function observeQuality(rtt, loss) {{
      if (!Number.isFinite(rtt) && !Number.isFinite(loss)) return;
      const poor = rtt >= 180 || loss >= 0.05;
      badSamples = poor ? badSamples + 1 : 0;
      goodSamples = !poor && !(rtt > 120 || loss > 0.02) ? goodSamples + 1 : 0;
      if (badSamples >= 3) congested = true;
      if (goodSamples >= 5) congested = false;
    }}
    async function sampleNetwork(app, view, now) {{
      const pc = view.webrtc?.pc ?? view.pc;
      if (view !== sampleView || mediaStats?.pc !== pc) {{
        sampleView = view;
        mediaStats = {{ pc }};
        nextSample = 0;
        if (!pc) icePath = null;
      }}
      if (now < nextSample || mediaStats.pending) return;
      nextSample = now + 2000;
      const sample = mediaStats;
      sample.pending = true;
      const current = () => sample === mediaStats && view === app.streamView && hasLiveFrame && !closingSent && !reconnect;
      try {{
        let tunnelStats;
        if (ctx.tunnel && now >= nextRouteCheck) {{
          nextRouteCheck = now + 6000;
          const status = await postWindowAction("tunnel_status");
          if (!current()) return;
          if (status?.tunnelDown) return beginReconnect(app, 3, Date.now());
          if (status?.route) {{
            route = status.route;
            const loss = String(route.loss);
            tunnelStats = {{ rtt: parseFloat(route.rttMs), loss: parseFloat(loss) / (loss.endsWith("%") ? 100 : 1) }};
          }}
        }}
        let media;
        if (pc?.getStats) {{
          let report;
          try {{ report = await pc.getStats(); }} catch (_) {{}}
          if (!current()) return;
          if (report) media = readMediaStats(report, sample);
        }}
        observeQuality(Number.isFinite(media?.rtt) ? media.rtt : tunnelStats?.rtt, media?.loss ?? tunnelStats?.loss);
        refreshStreamStatusBadge(app);
        const {{ requested, effective, adaptive }} = streamRate(app);
        const target = limitedRate(requested, adaptive);
        if (sample.rateTarget !== target) {{
          sample.rateTarget = target;
          sample.rateFailures = sample.retryAt = 0;
        }}
        if (target === effective || !canSwitch(app) || vddBusy() || openingSplit
            || typeof app._relaunchTransport !== "function" || now < sample.retryAt || sample.rateFailures > 3) return;
        // sample.pending serializes launches. Retry an unchanged view after 2, 4 and 8 seconds.
        try {{
          await app._relaunchTransport(app._transportIndex || 0);
        }} catch (_) {{}}
        if (current()) {{
          sample.rateFailures++;
          if (sample.rateFailures > 3) showToast("网络码率调整失败");
          else sample.retryAt = Date.now() + 2000 * 2 ** (sample.rateFailures - 1);
        }}
      }} finally {{
        sample.pending = false;
      }}
    }}
    function applyDisplayScale(mode) {{
      displayScale = mode === "fill" ? "fill" : "contain";
      try {{ localStorage.setItem("mw-hl-display-scale", displayScale); }} catch (_) {{}}
      document.body.classList.toggle("hl-scale-fill", displayScale === "fill");
      window.__HOMELOOK_APP__?.streamView?._invalidateMediaRect?.();
    }}
    applyDisplayScale(draftStreamSettings.scale_mode);
    refreshStreamStatusBadge();

    function refreshBitrateField() {{
      document.getElementById("hl-sp-bitrate-field").hidden = fields.quality_preset.value !== "custom";
    }}
    fields.quality_preset.onchange = refreshBitrateField;
    function closePopover() {{
      popover.hidden = true;
      keys.hidden = true;
      zone.classList.remove("is-pinned");
      hostButton.setAttribute("aria-expanded", "false");
      keysButton.setAttribute("aria-expanded", "false");
      window.__HOMELOOK_APP__?.streamView?._refocusCapture?.();
    }}
    keysButton.onclick = () => {{
      if (applyButton.disabled) return;
      const open = keys.hidden;
      closePopover();
      if (!open) return;
      keys.hidden = false;
      zone.classList.add("is-pinned");
      keysButton.setAttribute("aria-expanded", "true");
    }};
    window.addEventListener("pointerdown", event => {{
      if (!keys.hidden && !zone.contains(event.target)) closePopover();
    }}, true);
    hostButton.onclick = () => {{
      if (applyButton.disabled) return;
      if (!popover.hidden) return closePopover();
      if (!keys.hidden) closePopover();
      refreshMicField();
      padField.checked = inputPrefs.gamepad;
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
      const mic = micField.checked, gamepad = padField.checked;
      const micChanged = mic !== micChecked;
      const padChanged = gamepad !== inputPrefs.gamepad;
      const scaleChanged = nextSettings.scale_mode !== displayScale;
      if (!coreChanged && !scaleChanged && !micChanged && !padChanged) return closePopover();
      const app = window.__HOMELOOK_APP__;
      if ((coreChanged || micChanged) && (!canSwitch(app) || openingSplit || vddBusy())) return showToast("请在画面稳定后重试");
      if (micChanged && mic && (globalThis.isSecureContext === false || !globalThis.navigator?.mediaDevices?.getUserMedia)) {{
        refreshMicField();
        return showToast("当前窗口不支持麦克风");
      }}

      const previousScale = displayScale;
      applyButton.disabled = true;
      applyDisplayScale(nextSettings.scale_mode);
      const patch = !coreChanged
        ? {{ scale_mode: nextSettings.scale_mode }}
        : Object.fromEntries(Object.keys(fields).map(key => [key, nextSettings[key]]));
      const res = coreChanged || scaleChanged
        ? await postWindowAction("save_stream_settings", {{ settings: patch }})
        : {{ ok: true }};
      applyButton.disabled = false;
      if (!res?.ok) {{
        applyDisplayScale(previousScale);
        return showToast(coreChanged ? "保存串流设置失败" : "保存缩放模式失败");
      }}
      draftStreamSettings = normalizeStreamDraft(res.streamSettings || {{ ...draftStreamSettings, ...patch }});
      if (micChanged || padChanged) {{
        saveInputPrefs({{ ...(micChanged ? {{ mic }} : {{}}), ...(padChanged ? {{ gamepad }} : {{}}) }});
      }}
      closePopover();
      if (!coreChanged && !micChanged) {{
        showToast("已应用");
        return;
      }}

      const settings = {{ ...app._lastStreamingSettings, ...res.moonlight, ...streamInputs(),
        quality_preset: draftStreamSettings.quality_preset, others_off: wantsOthersOff() }};
      if (typeof window.__HOMELOOK_CLAMP_STREAM_SETTINGS__ === "function") {{
        try {{
          await window.__HOMELOOK_CLAMP_STREAM_SETTINGS__(settings, app._lastStreamHost, app);
        }} catch (_) {{}}
      }}
      const downgrades = settings._hlDowngrades;
      pendingDowngrades.clear();
      delete settings._hlDowngrades;
      // The clamp may have awaited hardware checks while the other window changed inputs.
      Object.assign(settings, streamInputs());
      if (coreChanged) {{
        const coreKeys = [...Object.keys(res.moonlight || {{}}), "quality_preset", "codec_auto"];
        mergeStored(streamKey, Object.fromEntries(coreKeys.map(key => [key, settings[key]])));
      }}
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
      refreshStreamStatusBadge(app);
      if (closingSent || app.state !== "streaming") {{
        showStreamNotice(downgrades, null, "已保存串流设置");
        return;
      }}
      const index = app._transportIndex || 0;
      const seamless = !isSplitWindow && !splitOpen && !privacyModeActive && app._dualSupported !== false
        && !app._relaunching && !app._standbyView && !app._standbyLaunching && typeof app._seamlessRelaunch === "function";
      showToast("正在应用串流参数并重连");
      const previousView = app.streamView;
      let reconnectFailure;
      try {{
        const relaunch = seamless ? app._seamlessRelaunch(index) : app._relaunchTransport(index);
        scheduleTick();
        await relaunch;
        if (app.state !== "streaming" || (!app.streamView && !app._standbyView) || reconnect) {{
          reconnectFailure = "串流设置已保存，重连未完成";
        }}
      }} catch (_) {{
        reconnectFailure = "串流设置已保存，重新连接失败";
      }}
      refreshStreamStatusBadge(app);
      const target = app._standbyView || app.streamView;
      if (!reconnectFailure && target !== previousView) {{
        pendingApply = {{ target, downgrades, deadline: Date.now() + firstFrameWait }};
        scheduleTick(0);
      }} else {{
        showStreamNotice(downgrades, reconnectFailure, "已应用");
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
      const hostEntry = app.hostListView?.appsByHost?.[nativeHostUuid];
      const models = hostEntry?.apps;
      const useHostModels = hostEntry?.fromCache !== true && models?.length && findNativeLaunchHost(app);
      const displays = [];
      for (const root of roots) {{
        for (const el of document.querySelectorAll(root + cardSelector)) {{
          const hostCard = el.closest(".host-card");
          if (hostCard && hostCard.getAttribute("data-uuid") !== nativeHostUuid) continue;
          const id = el.getAttribute("data-app-id");
          if (!id) continue;
          const hostModel = models?.find(model => String(model.id) === id);
          if (useHostModels && !hostModel) continue;
          const model = hostModel || findAppModel(app, id);
          const name = el.querySelector(".app-card-name")?.textContent?.trim() || "";
          const virtual = isVirtualDisplay(model, id, name);
          if (isModelHostApp(model, virtual) || isModelOff(model)) continue;
          if (el.querySelector(".app-card-image img")) continue;
          if (!el.querySelector(".app-card-image--host") && !virtual) continue;
          displays.push({{ id, label: name || "屏幕", virtual, el }});
        }}
        if (displays.length) break;
      }}
      if (useHostModels) {{
        for (const model of models) {{
          const id = String(model.id);
          const virtual = isAppModelVirtual(model);
          if (!isModelHostApp(model, virtual) && !isModelOff(model) && !displays.some(card => card.id === id)) {{
            displays.push({{ id, label: model.displayName || model.name || "屏幕", virtual, el: null }});
          }}
        }}
      }}
      return displays;
    }}

    function physicalDisplaysOf(list = cachedDisplays) {{
      return list.filter(card => !card.virtual && !card.off);
    }}

    function refreshScreenButton() {{
      const btn = document.getElementById("hl-cap-screen");
      if (!btn) return;
      btn.disabled = vddState !== "off";
      const physicals = physicalDisplaysOf();
      const activeCard = cachedDisplays[currentDisplayIdx];
      const rawIdx = physicals.findIndex(card => card.id === activeCard?.id);
      const physIdx = rawIdx >= 0 ? rawIdx : 0;
      splitButton.disabled = isSplitWindow || !(ctx.controllerMonitors >= 2) || physicals.length < 2;
      splitButton.style.display = splitButton.disabled ? "none" : "inline-flex";
      if (physicals.length > 1) {{
        btn.style.display = "inline-flex";
        btn.textContent = "切屏 (" + (physIdx + 1) + "/" + physicals.length + ")";
      }} else {{
        btn.style.display = "none";
      }}
    }}

    function attemptCurrent(attempt) {{
      return attempt && reconnect?.attempt === attempt && !closingSent
        && !attempt.failed && Date.now() < attempt.deadline;
    }}
    function mayStartView(source) {{
      if (closingSent || retiredViews.has(source)) return false;
      if (!reconnect) return true;
      const attempt = reconnect.attempt;
      return attemptCurrent(attempt) && attempt.launched && source !== ignoredView
        && (!viewAttempts.has(source) || viewAttempts.get(source) === attempt.id);
    }}
    function bindView(view, source) {{
      if (!view || !mayStartView(view)) return false;
      bindStreamInput(view);
      const attempt = reconnect?.attempt;
      const id = viewAttempts.get(view) ?? viewAttempts.get(source) ?? attempt?.id ?? 0;
      viewAttempts.set(view, id);
      attempt?.views.add(view);
      if (launchRates.has(source)) launchRates.set(view, launchRates.get(source));
      return true;
    }}

    // MoonlightWeb's async methods keep their receiver across awaits.
    function guardedReceiver(app, epoch) {{
      const isCurrent = () => !closingSent && epoch === launchEpoch;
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
          if (!isCurrent()) return true;
          if (key === "streamView" && value && !bindView(value)) return true;
          return Reflect.set(target, key, value);
        }}
      }});
    }}
    function installLaunchGuards(app) {{
      if (guardedApps.has(app)) return;
      guardedApps.add(app);

      const startView = app._startStreamView;
      const createView = app._createStreamView;
      if (typeof createView === "function") {{
        app._createStreamView = function(result, ...args) {{
          if (!mayStartView(result)) return null;
          const view = createView.call(this, result, ...args);
          bindView(view, result);
          return view;
        }};
      }}
      const transportFailed = app._onTransportFailed;
      if (typeof transportFailed === "function") {{
        app._onTransportFailed = function(reason) {{
          // A recovery owns its own retry budget, including failures reported asynchronously.
          if (!reconnect) return transportFailed.call(this, reason);
          if (["certificate_changed", "key_refused", "host_key_missing", "reconnect_refused"].includes(reason)) {{
            return void disconnect("远端拒绝重连");
          }}
          if (reconnect.attempt) reconnect.attempt.failed = true;
        }};
      }}
      const linkLost = app._onLiveLinkLost;
      if (typeof linkLost === "function") {{
        app._onLiveLinkLost = function(view) {{
          if (!everStreamed || switchingScreen) return linkLost.call(this, view);
          if (view === app.streamView && !view._takenOver && !view._manualQuitting && !app._relaunching) {{
            beginReconnect(app, view.webrtc?.pc ? 1 : 2, Date.now());
          }}
        }};
      }}
      if (typeof startView === "function") {{
        app._startStreamView = function(...args) {{
          if (!mayStartView(args[0])) return;
          const result = startView.apply(this, args);
          bindView(this.streamView, args[0]);
          startedViewEpoch = launchEpoch;
          return result;
        }};
      }}
      const launch = app.launchApp;
      if (typeof launch === "function") {{
        app.launchApp = function(...args) {{
          if (closingSent || (reconnect && !reconnect.attempt?.launched)) return;
          if (app.state === "launching" || app.state === "streaming") {{
            return launch.apply(this, args);
          }}
          const epoch = ++launchEpoch;
          lastLaunchEpoch = epoch;
          return launch.apply(guardedReceiver(app, epoch), args);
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
          const result = await relaunch.apply(guardedReceiver(app, epoch), args);
          if (isCurrent() && app.state === "streaming" && app.streamView) startedViewEpoch = epoch;
          return isCurrent() ? result : null;
        }};
      }}
      const seamless = app._seamlessRelaunch;
      if (typeof seamless === "function") {{
        app._seamlessRelaunch = function(index) {{
          if (isSplitWindow || splitOpen || openingSplit || privacyModeActive) {{
            return app._relaunchTransport?.(index);
          }}
          return seamless.call(guardedReceiver(app, launchEpoch), index);
        }};
      }}
      const screenChanged = app._onClientScreenChanged;
      if (typeof screenChanged === "function") {{
        app._onClientScreenChanged = function(...args) {{
          if (vddState === "off") return screenChanged.apply(this, args);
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
      const epoch = ++launchEpoch;
      app._relaunching = false;
      try {{
        if (view && !wasIgnored) await view.quit?.({{ silent: true }});
      }} catch (_) {{}}
      if (epoch !== launchEpoch || closingSent) return;
      if (!view || wasIgnored || app.state === "launching" || app.state === "streaming") {{
        try {{
          await guardedReceiver(app, epoch)._abortStreamStartup?.();
        }} catch (_) {{}}
      }}
    }}

    function stopForRecovery(app) {{
      if (stoppingStream) return;
      stoppingStream = true;
      void stopStream(app).finally(() => {{ stoppingStream = false; }});
    }}

    function findNativeLaunchHost(app) {{
      return [app._selectedHost, app._lastStreamHost].find(host => host?.uuid === nativeHostUuid)
        || app.hostListView?.hosts?.find(host => host.uuid === nativeHostUuid);
    }}

    function launchDisplay(app, cards, display, now, isFallback = false) {{
      let liveEl = display.el && display.el.isConnected !== false ? display.el : null;
      if (!liveEl && display.el) {{
        liveEl = queryDisplayCards(app).find(card => card.id === display.id)?.el || null;
        if (liveEl?.isConnected === false) liveEl = null;
      }}
      const host = liveEl ? null : findNativeLaunchHost(app);
      const model = liveEl ? null : findAppModel(app, display.id);
      if (!liveEl && (!host || !model || isModelHostApp(model) || isModelOff(model)
        || typeof app.launchApp !== "function")) return false;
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
      if (!reconnect) showVeil("正在开启桌面画面", display.label, false);
      if (liveEl) liveEl.click();
      else void app.launchApp(host, model);
      return true;
    }}

    function recoverDisplay(app, now) {{
      if (everStreamed && !switchingScreen && !vddBusy() && !fallbackAttemptAt) {{
        return beginReconnect(app, 2, now);
      }}
      if (isSplitWindow) {{
        stopWatchdog();
        showVeil("无法建立分屏画面", "请检查网络后重试", true);
        stopForRecovery(app);
        return;
      }}
      if (vddState === "entering") return failVirtualDisplay(app, vddTransition);
      if (vddState === "active" && cachedDisplays[currentDisplayIdx]?.virtual) return exitVirtualDisplay(app);
      const latest = queryDisplayCards(app);
      const physicalStillPresent = latest.length === 0 || latest.some(card => !card.virtual);
      const cards = physicalStillPresent
        ? [...latest, ...cachedDisplays.filter(card => !latest.some(other => other.id === card.id))]
        : latest;
      const untried = cards.filter(card => !card.off && !triedDisplayIds.has(card.id) && card.id !== queuedDisplayId);
      const allowVirtual = !privacyModeActive && !physicalDisplaysOf(cards).length;
      const next = physicalDisplaysOf(untried)[0] || (allowVirtual && untried.find(card => card.virtual));
      if (next) {{
        fallbackAttemptAt = now;
        queuedDisplayId = next.id;
        showVeil("正在开启桌面画面", next.label, false);
      }} else {{
        disconnectVirtualDisplay();
        stopWatchdog();
        showVeil("建立桌面画面失败", "请检查网络或编解码状态后重试", true);
      }}
      stopForRecovery(app);
    }}

    function fastSwitchDisplay(app, nextCard, forceInPlace = false) {{
      const nextModel = findAppModel(app, nextCard.id);
      function applyLaunchOverrides() {{
        lastLaunchEpoch = ++launchEpoch;
        app._lastStreamApp = nextModel;
        app._sizeOnVirtualDisplay = Boolean(nextModel?.isMadeForStream || nextCard?.virtual);
        if (app._lastStreamingSettings) app._lastStreamingSettings.others_off = wantsOthersOff();
        currentDisplayIdx = cachedDisplays.findIndex(card => card.id === nextCard.id);
        refreshScreenButton();
      }}

      const index = app._transportIndex || 0;
      if (!forceInPlace && !isSplitWindow && !splitOpen && !openingSplit && !privacyModeActive
          && app.state === "streaming" && app._dualSupported !== false
          && typeof app._seamlessRelaunch === "function"
          && !app._standbyView && !app._standbyLaunching && nextModel) {{
        pendingSwitch = {{
          view: app.streamView, app: app._lastStreamApp, index: currentDisplayIdx,
          sizeOnVirtualDisplay: app._sizeOnVirtualDisplay
        }};
        applyLaunchOverrides();
        scheduleTick();
        showToast("正在切换至 " + nextCard.label);
        void Promise.resolve(app._seamlessRelaunch(index)).catch(() => {{
          if (pendingSwitch && app.state === "streaming") fastSwitchDisplay(app, nextCard, true);
        }});
        return;
      }}
      if (app.state === "streaming" && !app._relaunching && typeof app._relaunchTransport === "function" && nextModel) {{
        pendingSwitch = null;
        switchingScreen = true;
        launchAttemptAt = relaunchStartedAt = Date.now();
        triedDisplayIds.clear();
        triedDisplayIds.add(nextCard.id);
        applyLaunchOverrides();
        scheduleTick();
        showToast("正在切换至 " + nextCard.label);
        void Promise.resolve(app._relaunchTransport(index)).catch(() => {{}});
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
      return app?.state === "streaming" && !closingSent && !reconnect && !pendingApply && !switchingScreen && !pendingSwitch
        && !privacyChanging && !applyButton.disabled
        && !app._relaunching && !app._standbyView && !app._standbyLaunching;
    }}

    function setVddState(state) {{
      vddState = state;
      vddButton.disabled = vddBusy();
      const pressed = state === "active" || state === "exiting";
      vddButton.classList.toggle("is-active", pressed);
      vddButton.setAttribute("aria-pressed", String(pressed));
      refreshScreenButton();
    }}

    function releaseVirtualDisplay() {{
      if (vddCleanup) return vddCleanup;
      const needsExit = vddState === "active" || vddState === "exiting" || vddTransition?.requested;
      clearTimeout(vddTransition?.timeout);
      vddTransition = null;
      setVddState(needsExit ? "exiting" : "off");
      if (!needsExit) return;
      vddCleanup = postWindowAction("vdd_exit", {{}}, true).then(result => {{
        if (result?.ok === true) {{
          setVddState("off");
        }} else {{
          setVddState("active");
          showToast("虚拟屏退出未确认，请点击重试");
        }}
      }}).finally(() => {{ vddCleanup = null; }});
      return vddCleanup;
    }}

    function switchVddStream(app, cards, display) {{
      if (vddTransition) {{
        vddTransition.displayId = display.id;
        vddTransition.view = app.streamView;
      }}
      cachedDisplays = cards;
      fastSwitchDisplay(app, display, true);
    }}

    function restorePhysicalDisplay(app) {{
      const latest = queryDisplayCards(app);
      const cards = physicalDisplaysOf(latest).length ? latest : cachedDisplays;
      const physicals = physicalDisplaysOf(cards);
      const display = physicals.find(card => card.id === previousPhysicalDisplayId) || physicals[0];
      if (display) switchVddStream(app, cards, display);
      return Boolean(display);
    }}

    function failVirtualDisplay(app, transition, rejected = false) {{
      if (transition !== vddTransition) return;
      void releaseVirtualDisplay();
      if (transition.displayId) restorePhysicalDisplay(app);
      showToast(rejected ? "无法开启虚拟屏，已保留物理屏" : "虚拟屏启动超时，已保留物理屏");
    }}

    async function enterVirtualDisplay(app) {{
      if (!vddAvailable || vddState !== "off" || vddCleanup || openingSplit || !canSwitch(app)) return;
      defaultVddPending = false;
      const transition = vddTransition = {{}};
      setVddState("entering");
      await new Promise(resolve => setTimeout(resolve, 350));
      if (vddTransition !== transition) return;
      transition.timeout = setTimeout(() => failVirtualDisplay(app, transition), vddDiscoveryTimeout);
      const ratio = window.devicePixelRatio || 1;
      const evenClamped = (size, min, max) => Math.max(min, Math.min(max, Math.round(size * ratio) & ~1));
      const width = evenClamped(window.innerWidth, 1280, 3840);
      const height = evenClamped(window.innerHeight, 720, 2400);
      const streamFps = Number(app._lastStreamingSettings?.stream_fps) || Number(draftStreamSettings.fps) || 60;
      const fps = Math.max(30, Math.min(240, Math.round(streamFps)));
      try {{
        transition.requested = true;
        const result = await postWindowAction(`vdd_enter:${{width}}x${{height}}@${{fps}}`);
        if (result?.ok !== true) return failVirtualDisplay(app, transition, result?.ok === false);
        while (vddTransition === transition) {{
          const entry = await app.hostListView?._refreshApps?.(nativeHostUuid);
          if (vddTransition !== transition) return;
          const cards = queryDisplayCards(app);
          const models = new Map((entry?.fromCache === true ? [] : entry?.apps ?? [])
            .map(model => [String(model.id), model]));
          // The built-in virtual display card can be present before the VDD lease starts.
          const display = cards.find(card => card.virtual && card.id !== "1000" && models.has(card.id)
            && vddNamePattern.test(displayNameText(models.get(card.id), card.label)));
          if (display && canSwitch(app)) {{
            const current = cachedDisplays[currentDisplayIdx];
            previousPhysicalDisplayId = current && !current.virtual ? current.id : physicalDisplaysOf(cards)[0]?.id;
            clearTimeout(transition.timeout);
            transition.timeout = setTimeout(() => failVirtualDisplay(app, transition), connectTimeout);
            switchVddStream(app, cards, display);
            return;
          }}
          await new Promise(resolve => setTimeout(resolve, 250));
        }}
      }} catch (_) {{
        failVirtualDisplay(app, transition);
      }}
    }}

    function exitVirtualDisplay(app) {{
      if (vddState !== "active" || closingSent) return;
      if (!cachedDisplays[currentDisplayIdx]?.virtual) return releaseVirtualDisplay();
      setVddState("exiting");
      vddTransition = {{}};
      if (!restorePhysicalDisplay(app)) return releaseVirtualDisplay();
      vddTransition.timeout = setTimeout(releaseVirtualDisplay, connectTimeout);
    }}

    function disconnectVirtualDisplay() {{
      defaultVddPending = false;
      if (vddState !== "off") void releaseVirtualDisplay();
    }}

    setVddState(vddState);
    vddButton.onclick = () => {{
      const app = window.__HOMELOOK_APP__;
      if (vddState === "active") return exitVirtualDisplay(app);
      return enterVirtualDisplay(app);
    }};
    window.addEventListener("pagehide", unloadStream);
    window.addEventListener("beforeunload", unloadStream);

    async function switchDisplay() {{
      const app = window.__HOMELOOK_APP__;
      const physicals = physicalDisplaysOf();
      if (!canSwitch(app) || physicals.length < 2 || openingSplit || vddState !== "off") return;
      if (splitOpen) await refreshSplitStatus();
      const nextPhysicals = physicalDisplaysOf();
      if (!canSwitch(app) || openingSplit || nextPhysicals.length < 2 || vddState !== "off") return;
      const activeCard = cachedDisplays[currentDisplayIdx];
      const rawIdx = nextPhysicals.findIndex(card => card.id === activeCard?.id);
      const physIdx = rawIdx >= 0 ? rawIdx : 0;
      fastSwitchDisplay(app, nextPhysicals[(physIdx + 1) % nextPhysicals.length]);
    }}
    document.getElementById("hl-cap-screen").onclick = switchDisplay;

    splitButton.onclick = async () => {{
      const app = window.__HOMELOOK_APP__;
      if (!(ctx.controllerMonitors >= 2)) return showToast("控制端仅有一台显示器，无法开启分屏");
      const physicals = physicalDisplaysOf();
      if (isSplitWindow || openingSplit || !canSwitch(app) || physicals.length < 2 || vddBusy()) return;
      openingSplit = true;
      try {{
        await refreshSplitStatus();
        if (!canSwitch(app)) return;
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
      if (isSplitWindow || !canSwitch(app)) return;
      const enabled = !privacyModeActive;
      if (await setPrivacyCurtain(app, enabled) && !closingSent) {{
        showToast(enabled ? "已开启隐私屏保护" : "已关闭隐私屏");
      }}
    }};

    const swap = document.getElementById("hl-swap");
    const micLabel = document.getElementById("hl-mic-state");
    let micCapture = null;
    let micChecked = false;
    function refreshMicField(keepDraft = false) {{
      // A saved opt-in is not evidence that this window is sending audio.
      const state = inputPrefs.mic ? micCapture?.state ?? "waiting" : "off";
      const edited = keepDraft && !popover.hidden && micField.checked !== micChecked;
      const waiting = state === "waiting" || state === "pending";
      micChecked = waiting || state === "live";
      if (!edited) {{
        micField.indeterminate = waiting;
        micField.checked = micChecked;
      }}
      micLabel.textContent = ({{
        waiting: "麦克风待连接", pending: "麦克风开启中", live: "麦克风透传中",
        denied: "麦克风未授权", error: "麦克风不可用", muted: "麦克风已静音"
      }})[state] || "麦克风透传";
    }}
    function micUplink(app, view) {{
      return view?._mic ?? view?._micUplink ?? app?._micUplink;
    }}
    function muteMic(mic) {{
      if (!mic) return;
      try {{
        if (mic.setMuted) Promise.resolve(mic.setMuted(true)).catch(() => mic.close?.());
        else mic.close?.();
      }} catch (_) {{ mic.close?.(); }}
    }}
    function setMicState(capture, state) {{
      capture.observed = capture.mic?.state;
      capture.state = state;
      refreshMicField(true);
      if (state === "denied") showToast("麦克风权限被拒绝，请允许访问后重试");
      if (state === "error") showToast("麦克风透传失败，请检查设备和被控端支持");
    }}
    async function syncMicCapture(app, view) {{
      if (!inputPrefs.mic || closingSent || view._standby) return;
      const mic = micUplink(app, view);
      // Enabling the preference cannot add an uplink to an already negotiated view.
      if (!mic && !micCapture && view === activeViewRef) return;
      if (micCapture?.view === view && micCapture.mic === mic) {{
        // Respect later mutes from Moonlight's own shortcut. Never re-open on every tick.
        if (micCapture.state !== "pending" && mic?.state && mic.state !== micCapture.observed) {{
          setMicState(micCapture, mic.state);
        }}
        return;
      }}
      const capture = micCapture = {{ view, mic, state: "pending" }};
      // A promoted standby may already be opening its inherited live microphone.
      if (mic?.state === "idle" && mic.muted === false) return setMicState(capture, "waiting");
      if (["live", "denied", "error"].includes(mic?.state)) return setMicState(capture, mic.state);
      if (!mic?.setMuted) return setMicState(capture, "error");
      refreshMicField(true);
      let state;
      try {{
        const sending = await mic.setMuted(false);
        const live = mic.state ? mic.state === "live" : sending === true;
        state = live ? "live" : mic.state === "denied" ? "denied" : "error";
      }} catch (error) {{
        state = ["NotAllowedError", "SecurityError"].includes(error?.name) ? "denied" : "error";
      }}
      if (capture !== micCapture || closingSent || app.streamView !== view || micUplink(app, view) !== mic) return;
      if (state !== "live" && mic.muted === false) muteMic(mic);
      setMicState(capture, state);
    }}
    function syncInputPrefs(saved) {{
      const app = window.__HOMELOOK_APP__;
      const previous = inputPrefs;
      inputPrefs = controllerInputs(saved);
      const changed = {{}};
      if (previous.swap !== inputPrefs.swap) {{
        app?.streamView?._releaseAllPhysKeys?.();
        swap.checked = inputPrefs.swap;
      }}
      if (previous.gamepad !== inputPrefs.gamepad) {{
        padField.checked = changed.gamepad = inputPrefs.gamepad;
        syncGamepad(app?.streamView);
        syncGamepad(app?._standbyView);
      }}
      if (previous.mic !== inputPrefs.mic) {{
        changed.mic = inputPrefs.mic;
        micCapture = null;
        if (!inputPrefs.mic) {{
          muteMic(micUplink(app, app?.streamView));
          muteMic(micUplink(null, app?._standbyView));
        }}
        refreshMicField();
      }}
      if (app?._lastStreamingSettings) Object.assign(app._lastStreamingSettings, streamInputs(changed));
    }}
    function saveInputPrefs(patch) {{
      const saved = mergeStored(inputKey, patch);
      if ("mic" in patch || "gamepad" in patch) mergeStored(streamKey, streamInputs(patch));
      syncInputPrefs(saved || {{ ...inputPrefs, ...patch }});
    }}
    swap.checked = inputPrefs.swap;
    swap.onchange = () => saveInputPrefs({{ swap: swap.checked }});
    window.addEventListener("storage", event => {{
      if (event.key !== inputKey && event.key !== null) return;
      // Another write may have overtaken the queued event.
      const saved = readStored(inputKey);
      if (saved) syncInputPrefs(saved);
    }});
    const swapName = name => name === "Meta" ? "Control" : name === "Control" ? "Meta" : name;
    // Map at Moonlight's keyboard handler, before it records held keys. This
    // leaves browser shortcuts, native paste events and local edits untouched.
    function mappedKey(event) {{
      const key = swapName(event.key);
      const code = event.code?.replace(/^(Meta|Control)(?=Left|Right)/, swapName);
      const keyCode = key === "Control" ? 17 : key === "Meta" ? (code === "MetaRight" ? 92 : 91) : event.keyCode;
      const overrides = {{ key, code, keyCode, which: keyCode, ctrlKey: event.metaKey, metaKey: event.ctrlKey, hlSwapped: true }};
      if (event.getModifierState) overrides.getModifierState = name => event.getModifierState(swapName(name));
      return new Proxy(event, {{
        get(target, prop) {{
          if (Object.hasOwn(overrides, prop)) return overrides[prop];
          const value = target[prop];
          return typeof value === "function" ? value.bind(target) : value;
        }}
      }});
    }}
    function syncGamepad(view) {{
      // Moonlight also applies pending holds when its lazy manager starts.
      if (inputPrefs.gamepad) view?._releasePads?.("homelook");
      else view?._holdPads?.("homelook");
    }}
    const inputViews = new WeakSet();
    function bindStreamInput(view) {{
      if (inputViews.has(view)) return;
      inputViews.add(view);
      if (!inputPrefs.gamepad) syncGamepad(view);
      for (const method of ["handleKeyDown", "handleKeyUp"]) {{
        const handle = view[method];
        if (typeof handle !== "function") continue;
        view[method] = function(event) {{
          if (!inputPrefs.swap || event.isComposing || event.target === ime) return handle.call(this, event);
          if (this._appleKeyboard && method === "handleKeyUp" && event.key === "Meta") {{
            this._releaseKeysHeldUnderMeta?.();
          }}
          return handle.call(this, mappedKey(event));
        }};
      }}
    }}

    const imeBar = document.getElementById("hl-ime-bar");
    const ime = document.getElementById("hl-ime");
    const imeButton = document.getElementById("hl-cap-ime");
    function toggleIme(open) {{
      closePopover();
      imeBar.hidden = !open;
      imeButton.setAttribute("aria-pressed", String(open));
      imeButton.classList.toggle("is-active", open);
      const view = window.__HOMELOOK_APP__?.streamView;
      if (open) {{
        view?._releaseAllPhysKeys?.();
        ime.focus();
      }} else {{
        ime.blur();
        view?._focusKeyField?.();
      }}
    }}
    imeButton.onclick = () => toggleIme(imeBar.hidden);
    document.getElementById("hl-ime-close").onclick = () => toggleIme(false);
    let composing = false;
    function sendImeText() {{
      const text = ime.value;
      if (!text || composing || imeBar.hidden) return;
      const view = window.__HOMELOOK_APP__?.streamView;
      if (!hasLiveFrame || !view?.webrtc?.send) return showToast("请在画面稳定后重试");
      if (view._sendTextInput) view._sendTextInput(text);
      else view.webrtc.send({{ type: "textinput", text }});
      ime.value = "";
    }}
    ime.oncompositionstart = () => {{ composing = true; }};
    ime.oncompositionend = () => {{ composing = false; }};
    imeBar.onkeyup = imeBar.onkeypress = event => event.stopPropagation();
    imeBar.onkeydown = event => {{
      event.stopPropagation();
      if (composing || event.isComposing || event.keyCode === 229) return;
      if (event.key === "Enter" || event.key === "Escape") {{
        event.preventDefault();
        if (event.key === "Enter") sendImeText();
        else toggleIme(false);
      }}
    }};

    document.getElementById("hl-cap-lock").onclick = async () => {{
      closePopover();
      const privacySeq = ++clientPrivacySeq;
      const result = await postWindowAction("lock_remote");
      showToast(result?.ok ? "已锁定远程主机" : "远程锁屏失败");
      if (result?.ok && !isSplitWindow && privacySeq === clientPrivacySeq && !privacyChanging
          && result.curtainActive === false && result.curtainDesired !== true) {{
        updatePrivacyMode(false);
      }}
    }};

    const imagePath = "/homelook/clipboard-image";
    const maxPng = {MAX_CLIPBOARD_IMAGE_BYTES};
    const maxUpload = {max_upload_bytes};
    async function transfer(path, body) {{
      const response = await fetch(path, {{
        method: body ? "POST" : "GET", body, cache: "no-store",
        headers: {{ "X-HomeLook-Window": ctx.windowToken, ...(body && {{
          "Content-Type": path === imagePath ? "image/png" : "application/octet-stream"
        }}) }}
      }});
      if (!response.ok || response.status === 204) throw new Error("传输失败");
      return response;
    }}
    const drop = document.getElementById("hl-drop");
    const draggingFiles = event => Array.from(event.dataTransfer?.types || []).includes("Files");
    function dragOver(event) {{
      if (!draggingFiles(event)) return;
      event.preventDefault();
      event.dataTransfer.dropEffect = "copy";
      drop.hidden = false;
    }}
    window.addEventListener("dragenter", dragOver, true);
    window.addEventListener("dragover", dragOver, true);
    window.addEventListener("dragleave", event => {{
      if (!event.relatedTarget) drop.hidden = true;
    }}, true);
    window.addEventListener("dragend", () => {{ drop.hidden = true; }}, true);
    let uploadQueue = Promise.resolve();
    async function uploadFiles(files) {{
      let failures = 0;
      for (const [i, file] of files.entries()) {{
        if (closingSent) return;
        try {{
          if (file.size > maxUpload) throw new Error("文件过大");
          showToast("正在发送 " + (i + 1) + "/" + files.length + " · " + file.name, 600000);
          // Fetch reads the File directly. Keep only one upload in flight.
          const result = await transfer("/homelook/file-upload?name=" + encodeURIComponent(file.name), file);
          const saved = await result.json();
          if (!saved.ok) throw new Error("发送失败");
          showToast("已发送 " + (saved.saved_name || file.name) + " 到被控端下载目录");
        }} catch (_) {{
          failures++;
          showToast((file.size > maxUpload ? "超过 " + maxUpload / 1048576 + " MB · " : "发送失败 · ") + file.name);
        }}
      }}
      if (files.length > 1 && failures) showToast("已发送 " + (files.length - failures) + " 个文件，" + failures + " 个失败");
    }}
    window.addEventListener("drop", event => {{
      drop.hidden = true;
      const files = Array.from(event.dataTransfer?.files || []);
      if (!files.length && !draggingFiles(event)) return;
      event.preventDefault();
      event.stopPropagation();
      uploadQueue = uploadQueue.then(() => uploadFiles(files));
      return uploadQueue;
    }}, true);

    async function sendPng(png, pasteView) {{
      if (!png || png.type !== "image/png" || !png.size) return showToast("剪贴板没有 PNG 图片");
      if (png.size > maxPng) return showToast("图片不能超过 16 MB");
      try {{
        await transfer(imagePath, png);
        // Empty text replays the chord against the host clipboard. Never
        // replay into a different view if the transport changed mid-upload.
        if (pasteView?._clipboardEnabled && pasteView === window.__HOMELOOK_APP__?.streamView && !closingSent) {{
          pasteView.webrtc.send({{ type: "clipboardpaste", text: "", injectCtrl: true }});
        }}
        showToast("已同步图片剪贴板");
      }} catch (_) {{ showToast("同步图片失败"); }}
    }}
    window.addEventListener("paste", event => {{
      const view = window.__HOMELOOK_APP__?.streamView;
      if (!view || event.target === ime || (event.target !== view._keyField && event.target?.closest?.(
        "input, textarea, select, [contenteditable=true], #homelook-capsule-zone, #hl-ime-bar"
      ))) return;
      const data = event.clipboardData;
      const png = Array.from(data?.files || []).find(file => file.type === "image/png")
        || Array.from(data?.items || []).find(item => item.type === "image/png")?.getAsFile();
      if (!png) return; // Moonlight handles text pastes.
      event.preventDefault();
      event.stopImmediatePropagation();
      const pending = view._pendingPasteKey;
      if (pending) {{
        clearTimeout(pending.timer);
        view._pendingPasteKey = null;
        view._suppressPasteKeyUpCode = pending.code;
        if (pending.injectCtrl) view._releaseHeldMeta?.();
        else view._releaseHeldModifiers?.();
      }}
      return sendPng(png, view);
    }}, true);
    document.getElementById("hl-image-send").onclick = async () => {{
      closePopover();
      try {{
        const items = await navigator.clipboard.read();
        const item = items.find(entry => entry.types.includes("image/png"));
        await sendPng(await item?.getType("image/png"));
      }} catch (_) {{ showToast("无法读取图片，请在画面中粘贴"); }}
    }};
    document.getElementById("hl-image-read").onclick = async () => {{
      closePopover();
      try {{
        // Start the write within the click gesture, including on WebKit.
        const image = new ClipboardItem({{ "image/png": transfer(imagePath).then(r => r.blob()) }});
        await navigator.clipboard.write([image]);
        showToast("已取回被控端图片");
      }} catch (_) {{ showToast("无法取回被控端图片"); }}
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
      closePopover();
      const sv = window.__HOMELOOK_APP__ && window.__HOMELOOK_APP__.streamView;
      if (ctx.remoteOs !== "macos" && typeof sv?.webrtc?.send === "function") {{
        sv.webrtc.send({{ type: "secureattention" }});
      }}
    }};
    document.getElementById("hl-cap-tab").onclick = () => {{
      closePopover();
      const view = window.__HOMELOOK_APP__?.streamView;
      if (!view?.webrtc?.send) return;
      view._releaseHeldModifiers?.();
      const key = (type, keyCode, altKey) => {{
        const event = {{ type, keyCode, altKey, code: "", key: "", ctrlKey: false, shiftKey: false, metaKey: false }};
        if (view._sendKeyEvent) view._sendKeyEvent(event);
        else view.webrtc.send(event);
      }};
      key("keydown", 18, true);
      key("keydown", 9, true);
      key("keyup", 9, true);
      key("keyup", 18, false);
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
      if (vddState === "off") app?._onClientScreenChanged?.(window.__HOMELOOK_DEVICE_PIXEL_SIZE__?.());
    }}
    function applyPrivacyStatus(state, privacySeq) {{
      if (closingSent || privacySeq !== clientPrivacySeq || !privacyModeActive || privacyChanging) return;
      if (typeof state?.curtainActive !== "boolean") {{
        if (++nullCurtainPolls === 3 && !privacyCoverageUnverified) {{
          privacyCoverageUnverified = true;
          refreshPrivacyButton();
          showToast("与被控端隐私状态失联");
        }}
        return;
      }}
      nullCurtainPolls = 0;
      if (!state.curtainActive && state.curtainDesired !== true) {{
        updatePrivacyMode(false);
        showToast("宿主已关闭隐私屏保护");
        return;
      }}
      const unverified = !state.curtainActive;
      if (privacyCoverageUnverified === unverified) return;
      privacyCoverageUnverified = unverified;
      refreshPrivacyButton();
      showToast(unverified ? "物理屏隐私遮罩未确认，正在重新保护" : "物理屏隐私保护已恢复");
    }}
    function applyWindowState(state) {{
      if (closingSent || !state?.ok) return;
      if (typeof state.controllerMonitors === "number") {{
        ctx.controllerMonitors = state.controllerMonitors;
        refreshScreenButton();
      }}
      if (typeof state.mini === "boolean") miniButton.classList.toggle("is-active", state.mini);
      if (state.streamSettings) {{
        draftStreamSettings = normalizeStreamDraft(state.streamSettings);
        applyDisplayScale(draftStreamSettings.scale_mode);
        refreshStreamStatusBadge();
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
    function onViewportResize() {{
      if (closingSent) return;
      clearTimeout(resizeTimer);
      resizeTimer = setTimeout(() => {{
        if (ctx.controllerOs === "macos" && (window.__HOMELOOK_APP__?.state === "streaming"
            || globalThis.__HOMELOOK_FULLSCREEN__)) refreshViewport();
        void syncWindowState();
      }}, 100);
    }}
    window.addEventListener("resize", onViewportResize);
    function watchPixelRatio() {{
      const query = window.matchMedia?.(`(resolution: ${{window.devicePixelRatio}}dppx)`);
      query?.addEventListener?.("change", () => {{
        watchPixelRatio();
        onViewportResize();
      }}, {{ once: true }});
    }}
    if (ctx.controllerOs === "macos") watchPixelRatio();
    async function toggleWindowMode(action) {{
      const res = await postWindowAction(action);
      if (res?.ok) {{
        ++windowStateRequest;
        applyWindowState(res);
      }}
    }}
    miniButton.onclick = () => toggleWindowMode("toggle_mini");
    fullscreenButton.onclick = () => toggleWindowMode("toggle_fullscreen");

    function cancelLaunchWork() {{
      switchingScreen = false;
      closingSent = true;
      ++clientPrivacySeq;
      ++launchEpoch;
      pendingSwitch = pendingApply = null;
      reconnect = null;
      stopWatchdog();
      clearTimeout(resizeTimer);
      for (const timer of viewportTimers) clearTimeout(timer);
      disconnectVirtualDisplay();
    }}
    function unloadStream() {{
      if (closingSent) return;
      const app = window.__HOMELOOK_APP__;
      const attempt = reconnect?.attempt;
      const starting = app?.state === "launching" || app?._relaunching || app?._standbyLaunching
        || (app?.state === "streaming" && !hasLiveFrame);
      cancelLaunchWork();
      if (attempt) discardAttempt(app, attempt);
      if (starting) {{
        try {{ Promise.resolve(app._abortStreamStartup?.()).catch(() => {{}}); }} catch (_) {{}}
      }}
    }}
    async function closeRemoteWindow() {{
      const result = await postWindowAction("close", {{}}, true);
      if (result?.ok) return;
      retryButton.hidden = true;
      closeButton.onclick = closeRemoteWindow;
      closeButton.textContent = "重试关闭";
      showVeil("窗口未能自动关闭", "请重试或手动关闭窗口", true);
    }}
    async function disconnect(reason = "正在断开连接") {{
      if (closingSent) return;
      cancelLaunchWork();
      showVeil(reason, "", false);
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
      await closeRemoteWindow();
    }}
    document.getElementById("hl-cap-quit").onclick = () => disconnect();

    let tickTimer;
    let watchdogStopped = false;
    let frameAcknowledged = isSplitWindow;
    let reportingFrame = false;
    let connectedView = null;
    let mutedSince = 0;
    function dropLevel(view, now) {{
      const transport = view?.webrtc;
      const pc = transport?.pc ?? view?.pc;
      const usesSocket = !pc || transport?._wssMode || transport?._wsFallback;
      if (transport?.ws?.readyState >= 2 || (usesSocket && transport?.signalingWs?.readyState >= 2)) return 2;
      if (view?.connected === false && (view._everConnected || connectedView === view)) return pc ? 1 : 2;
      const broken = state => ["failed", "disconnected", "closed"].includes(state);
      if (broken(pc?.connectionState) || broken(pc?.iceConnectionState)) return 1;
      const track = view?.videoEl?.srcObject?.getVideoTracks?.()[0]
        ?? pc?.getReceivers?.().find(receiver => receiver.track?.kind === "video")?.track;
      if (view?.videoEl?.ended || track?.readyState === "ended") return 1;
      if (!track?.muted || view !== activeViewRef) mutedSince = 0;
      else if (!mutedSince) mutedSince = now;
      return mutedSince && now - mutedSince >= 3000 ? 1 : 0;
    }}
    const tunnelDelays = [1000, 2000, 4000, 8000];
    function showRecovery() {{
      const {{ level, tries, attempt }} = reconnect;
      const title = ["", "正在恢复视频画面...", "正在重连远程桌面...", "正在重连隧道..."][level];
      const limit = level === 3 ? tunnelDelays.length : 2;
      showVeil(title, hostName + " · " + (tries + (attempt ? 0 : 1)) + "/" + limit, true);
      document.getElementById("hl-veil-spinner").style.display = "block";
      retryButton.hidden = level !== 3;
      retryButton.disabled = Boolean(attempt);
      retryButton.textContent = "立即重连";
      closeButton.textContent = "断开";
    }}
    function beginReconnect(app, level, now) {{
      if (reconnect || closingSent || watchdogStopped) return;
      if (level === 1 && typeof app._relaunchTransport !== "function") level = 2;
      ++launchEpoch;
      hasLiveFrame = false;
      ignoredView = app.streamView || activeViewRef;
      reconnect = {{
        level, tries: 0, at: now + (level === 3 ? tunnelDelays[0] : 0),
        displayId: cachedDisplays[currentDisplayIdx]?.id ?? targetDisplayId,
        privacyRequired: privacyModeActive || defaultPrivacyMode || privacyChanging,
      }};
      closeButton.onclick = () => disconnect();
      retryButton.onclick = () => {{
        if (!reconnect || reconnect.attempt) return;
        reconnect.at = Date.now();
        scheduleTick(0);
      }};
      showRecovery();
      scheduleTick(0);
    }}
    async function launchReconnect(app, state, attempt, cards, display) {{
      attempt.starting = true;
      const current = () => attemptCurrent(attempt);
      try {{
        // The handshake can outlive the host's curtain. Confirm it again for every launch.
        if (state.privacyRequired || privacyModeActive) {{
          if (privacyChanging || !await setPrivacyCurtain(app, true, current)) {{
            attempt.failed = true;
            return;
          }}
        }}
        if (!current()) return;
        attempt.launched = true;
        attempt.deadline = Date.now() + 12000;
        if (state.level === 1) {{
          await guardedReceiver(app, launchEpoch)._relaunchTransport(app._transportIndex || 0);
          if (current() && viewAttempts.get(app.streamView) !== attempt.id) attempt.failed = true;
        }} else if (!launchDisplay(app, cards, display, Date.now())) {{
          attempt.failed = true;
        }}
      }} catch (_) {{
        if (current()) attempt.failed = true;
      }}
    }}
    async function attemptReconnect(app, state, attempt) {{
      if (state.level === 1) return launchReconnect(app, state, attempt);
      try {{
        const response = await postWindowAction("reprobe_handshake");
        if (!attemptCurrent(attempt)) return;
        if (response?.refused) return disconnect("远程身份验证失败，已断开");
        if (!response?.ok) {{
          attempt.failed = true;
          return;
        }}
        if (response.safePin) {{
          safePin = response.safePin;
          pinSubmitted = false;
        }}
        if (app.state === "streaming" || app.state === "launching") await stopStream(app);
        if (attemptCurrent(attempt)) attempt.ready = true;
      }} catch (_) {{
        if (attemptCurrent(attempt)) attempt.failed = true;
      }}
    }}
    function discardAttempt(app, attempt) {{
      ++launchEpoch;
      attempt.failed = true;
      pendingDowngrades.clear();
      cancelFrameProbe();
      app._relaunching = false;
      if (attempt.launched && app.streamView && app.streamView !== ignoredView) {{
        attempt.views.add(app.streamView);
      }}
      for (const view of attempt.views) {{
        retiredViews.add(view);
        if (app.streamView === view) app.streamView = null;
        if (app._standbyView === view) app._standbyView = null;
        try {{
          const stopped = view.quit ? view.quit({{ silent: true }}) : view.destroy?.();
          Promise.resolve(stopped).catch(() => {{}});
        }} catch (_) {{}}
      }}
      if (!closingSent && attempt.launched && app.state === "launching") {{
        try {{ Promise.resolve(guardedReceiver(app, launchEpoch)._abortStreamStartup?.()).catch(() => {{}}); }} catch (_) {{}}
      }}
    }}
    function advanceReconnect(app, now, inDisplayList) {{
      const state = reconnect;
      const attempt = state.attempt;
      if (attempt) {{
        if (attemptCurrent(attempt) && attempt.ready && inDisplayList && !attempt.starting) {{
          const cards = queryDisplayCards(app);
          const display = cards.find(card => card.id === state.displayId);
          if (display) void launchReconnect(app, state, attempt, cards, display);
        }} else if (attempt.launched && inDisplayList) attempt.failed = true;
        if (!attempt.failed && now < attempt.deadline) return;
        state.attempt = null;
        discardAttempt(app, attempt);
        if (state.level === 3 && state.tries >= tunnelDelays.length) {{
          return void disconnect("重连失败，正在断开");
        }}
        if (state.level < 3 && (state.tries >= 2 || (state.level === 1 && !app.streamView && inDisplayList))) {{
          state.level++;
          state.tries = 0;
        }}
        state.at = now + (state.level === 3 ? tunnelDelays[state.tries] : 350);
        showRecovery();
      }}
      if (now < state.at) return;
      state.tries++;
      ignoredView = app.streamView || ignoredView;
      state.attempt = {{ id: ++nextAttemptId, views: new Set(), deadline: now + 12000 }};
      showRecovery();
      void attemptReconnect(app, state, state.attempt);
    }}
    function finishReconnect() {{
      reconnect = null;
      retryButton.hidden = retryButton.disabled = false;
      retryButton.textContent = "重试";
      retryButton.onclick = () => location.reload();
      closeButton.textContent = "关闭";
      closeButton.onclick = closeRemoteWindow;
    }}
    let frameProbe = null;
    function cancelFrameProbe() {{
      const probe = frameProbe;
      frameProbe = null;
      if (probe && !probe.rendered) probe.video.cancelVideoFrameCallback?.(probe.handle);
    }}
    function hasRenderedFrame(view) {{
      const video = view?.videoEl;
      if (frameProbe && (frameProbe.view !== view || frameProbe.video !== video || view?._firstFrameRendered)) {{
        cancelFrameProbe();
      }}
      if (view?._firstFrameRendered === true) return true;
      if (typeof video?.requestVideoFrameCallback !== "function") return false;
      if (!frameProbe) {{
        const probe = frameProbe = {{ view, video, rendered: false }};
        probe.handle = video.requestVideoFrameCallback(() => {{
          if (frameProbe !== probe || closingSent || view.videoEl !== video
              || window.__HOMELOOK_APP__?.streamView !== view) return;
          probe.rendered = true;
          scheduleTick(0);
        }});
      }}
      return frameProbe.rendered;
    }}
    function stopWatchdog() {{
      watchdogStopped = true;
      clearTimeout(tickTimer);
      cancelFrameProbe();
    }}
    function scheduleTick(delay) {{
      clearTimeout(tickTimer);
      if (watchdogStopped) return;
      const app = window.__HOMELOOK_APP__;
      const steady = hasLiveFrame && !switchingScreen && !pendingSwitch
        && !app?._relaunching && !app?._standbyView && !app?._standbyLaunching;
      tickTimer = setTimeout(() => {{
        try {{
          tick();
        }} catch (_) {{
        }} finally {{
          scheduleTick();
        }}
      }}, delay ?? (steady ? 1000 : 150));
    }}
    function tick() {{
      const now = Date.now();
      const app = window.__HOMELOOK_APP__;
      const isStreaming = app?.state === "streaming";
      const inDisplayList = app?.state === "host_list" || app?.state === "app_list";
      const streamEndedInDisplayList = inDisplayList && everStreamed && !switchingScreen && !fallbackAttemptAt;
      const view = app?.streamView;
      refreshPermissionBanner(app);
      if (app) installLaunchGuards(app);
      if (view) bindStreamInput(view);
      if (privacyModeActive && !privacyChanging && !reconnect && !streamEndedInDisplayList && now >= nextPrivacyPoll) {{
        nextPrivacyPoll = now + 4000;
        const privacySeq = clientPrivacySeq;
        const windowRequest = windowStateRequest;
        void postWindowAction("window_state", {{ includeCurtain: true }}).then(state => {{
          applyPrivacyStatus(state, privacySeq);
          if (windowRequest === windowStateRequest) applyWindowState(state);
        }});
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
          app._sizeOnVirtualDisplay = pendingSwitch.sizeOnVirtualDisplay;
          currentDisplayIdx = pendingSwitch.index;
          refreshScreenButton();
          showToast("切屏失败");
        }}
        pendingSwitch = null;
      }}
      const dropped = view ? dropLevel(view, now) : 0;
      if (view?.connected === true) connectedView = view;
      // Metadata and buffered video don't prove that this launch presented a frame.
      const attempt = reconnect?.attempt;
      const eligible = isStreaming && queuedDisplayId === null && view && !dropped && !retiredViews.has(view)
        && (view !== ignoredView || (!reconnect && startedViewEpoch === launchEpoch))
        && (!reconnect || (attemptCurrent(attempt) && attempt.launched && viewAttempts.get(view) === attempt.id))
        && !app._relaunching;
      hasLiveFrame = hasRenderedFrame(eligible ? view : null);
      refreshStreamStatusBadge(app);
      settleApply(app, view);
      if (hasLiveFrame) {{
        if (reconnect) finishReconnect();
        if (!checkedFormats.has(view)) showStreamNotice(launchDowngrades(app, view));
        void syncMicCapture(app, view);
        if (!frameAcknowledged && !reportingFrame) {{
          reportingFrame = true;
          void postWindowAction("first_frame").then(result => {{
            frameAcknowledged = result?.ok === true;
            reportingFrame = false;
          }});
        }}
        everStreamed = true;
        switchingScreen = false;
        fallbackAttemptAt = 0;
        ignoredView = null;
        activeViewRef = view;
        streamViewEnteredAt = now;
        viewConnectedAt = viewGapStartedAt = relaunchStartedAt = reconnectViewCount = 0;
        hideVeil();
        void sampleNetwork(app, view, now);
        if (vddTransition?.displayId && vddTransition.displayId === cachedDisplays[currentDisplayIdx]?.id
            && view !== vddTransition.view) {{
          if (vddState === "entering") {{
            clearTimeout(vddTransition.timeout);
            vddTransition = null;
            setVddState("active");
          }} else if (vddState === "exiting") {{
            void releaseVirtualDisplay();
          }}
        }}
        if (defaultVddPending) void enterVirtualDisplay(app);
        return;
      }}

      const input = document.getElementById("login-pin-input");
      const btn = document.getElementById("btn-login-unlock");
      if (safePin && !pinSubmitted && input && btn && !input.disabled && (!reconnect || reconnect.attempt?.ready)) {{
        input.value = safePin;
        input.dispatchEvent(new Event("input", {{ bubbles: true }}));
        input.dispatchEvent(new Event("change", {{ bubbles: true }}));
        if (!btn.disabled) {{
          btn.click();
          pinSubmitted = true;
        }}
      }}
      if (reconnect) {{
        advanceReconnect(app, now, inDisplayList);
        return;
      }}
      if (everStreamed && !switchingScreen && !fallbackAttemptAt && !pendingSwitch && !app?._relaunching) {{
        if (activeViewRef?._takenOver || (streamEndedInDisplayList && activeViewRef?._manualQuitting)) {{
          return void disconnect("远控已结束");
        }}
        if (streamEndedInDisplayList || app?.state === "login") return beginReconnect(app, 2, now);
        if (isStreaming && dropped) return beginReconnect(app, dropped, now);
        if (isStreaming && !view && !relaunchStartedAt) return beginReconnect(app, 2, now);
      }}
      if (queuedDisplayId !== null) {{
        if (inDisplayList && !stoppingStream) {{
          const cards = queryDisplayCards(app);
          const display = cards.find(card => card.id === queuedDisplayId);
          if (display && launchDisplay(app, cards, display, now, fallbackAttemptAt !== 0)) return;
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
        if (launchAttemptAt) {{
          const listWait = switchingScreen || fallbackAttemptAt ? launchTimeout : 6000;
          if (now - (fallbackAttemptAt || launchAttemptAt) >= listWait) recoverDisplay(app, now);
          return;
        }}
        if (!displayListEnteredAt) displayListEnteredAt = now;
        const elapsed = now - displayListEnteredAt;
        const cards = queryDisplayCards(app);
        const physicals = physicalDisplaysOf(cards);
        const display = isSplitWindow ? physicals.find(card => card.id === targetDisplayId)
          : vddState === "active" ? cards.find(card => card.virtual && card.id !== "1000"
              && vddNamePattern.test(displayNameText(findAppModel(app, card.id), card.label)))
            || cards.find(card => card.virtual && card.id !== "1000")
          : physicals[0] || (!defaultPrivacyMode && cards[0]);
        if (display && defaultPrivacyMode && !privacyModeActive) {{
          if (!privacyChanging) {{
            void setPrivacyCurtain(app, true).then(ok => {{
              if (closingSent) return;
              if (ok) {{
                scheduleTick(0);
              }} else {{
                stopWatchdog();
                document.getElementById("hl-btn-retry").hidden = true;
                showVeil("无法开启隐私屏", "物理屏幕隐私保护未确认，已停止自动发起串流", true);
              }}
            }});
          }}
          return;
        }}
        if (display && launchDisplay(app, cards, display, now)) return;
        if (elapsed >= 15000) {{
          stopWatchdog();
          const hint = defaultPrivacyMode ? "请确认被控端已连接物理显示器" : "请确认被控端已连接显示器或已启用虚拟屏";
          showVeil("未检测到可用桌面显示器", hint, true);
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
        let keepalive = async {
            let mut interval = tokio::time::interval(Duration::from_secs(20));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            interval.tick().await;
            loop {
                interval.tick().await;
                let _ = send_host_action_json(
                    meta.fwd_hs, &meta.passcode, &meta.session_id, "privacy_status", Duration::from_secs(2),
                ).await;
            }
        };
        // Keep in-flight pings across listener wakeups and drop them with the proxy task.
        tokio::pin!(keepalive);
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
                _ = &mut keepalive => break,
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

const FILE_UPLOAD_PATH: &str = "/homelook/file-upload";
const CLIPBOARD_IMAGE_PATH: &str = "/homelook/clipboard-image";
const PNG_SIGNATURE: &[u8] = b"\x89PNG\r\n\x1a\n";

enum Transfer {
    Upload(String),
    SetImage,
    GetImage,
}

impl Transfer {
    fn parse(
        method: &str,
        target: &str,
        headers: &[(&str, &str)],
        token: &str,
    ) -> Result<(Self, usize), reqwest::StatusCode> {
        use reqwest::StatusCode as Status;
        let mut length = None;
        let mut authorized = false;
        for &(name, value) in headers {
            if name.eq_ignore_ascii_case("X-HomeLook-Window") {
                authorized = value == token;
            } else if name.eq_ignore_ascii_case("Content-Length") {
                if length.is_some() || !value.bytes().all(|b| b.is_ascii_digit()) {
                    return Err(Status::BAD_REQUEST);
                }
                length = Some(value.parse::<usize>().map_err(|_| Status::BAD_REQUEST)?);
            } else if name.eq_ignore_ascii_case("Transfer-Encoding") || name.eq_ignore_ascii_case("Upgrade") {
                return Err(Status::BAD_REQUEST);
            }
        }
        if !authorized {
            return Err(Status::FORBIDDEN);
        }
        let (path, query) = target.split_once('?').unwrap_or((target, ""));
        let (transfer, limit) = match (method, path) {
            ("POST", FILE_UPLOAD_PATH) => {
                let name = url::form_urlencoded::parse(query.as_bytes())
                    .find(|(key, value)| key == "name" && !value.is_empty())
                    .ok_or(Status::BAD_REQUEST)?.1;
                (Self::Upload(name.into_owned()), crate::transfer::MAX_UPLOAD_BYTES)
            }
            ("POST", CLIPBOARD_IMAGE_PATH) => (Self::SetImage, MAX_CLIPBOARD_IMAGE_BYTES),
            ("GET", CLIPBOARD_IMAGE_PATH) if length.unwrap_or(0) == 0 => return Ok((Self::GetImage, 0)),
            _ => return Err(Status::METHOD_NOT_ALLOWED),
        };
        let length = length.ok_or(Status::LENGTH_REQUIRED)?;
        if length > limit {
            return Err(Status::PAYLOAD_TOO_LARGE);
        }
        Ok((transfer, length))
    }

    // Rebuild the query so the page can supply only the filename.
    fn request(
        &self,
        http: &reqwest::Client,
        port: u16,
        passcode: &str,
        session: &str,
        ts: u64,
    ) -> reqwest::RequestBuilder {
        let (action, path) = match self {
            Self::Upload(name) => ("file_upload", format!("/api/files/upload?name={}&", encode_uri_component(name))),
            Self::SetImage => ("clipboard_image_set", "/api/clipboard/image?".into()),
            Self::GetImage => ("clipboard_image_get", "/api/clipboard/image?".into()),
        };
        let sig = sign_host_action(passcode, action, ts);
        let url = format!("http://127.0.0.1:{port}{path}ts={ts}&sig={sig}&session={session}");
        match self {
            Self::Upload(_) => http.post(url).timeout(Duration::from_secs(610))
                .header("Content-Type", "application/octet-stream"),
            Self::SetImage => http.post(url).header("Content-Type", "image/png"),
            Self::GetImage => http.get(url),
        }
    }

    async fn forward(
        &self,
        client: &mut (impl tokio::io::AsyncRead + Unpin),
        request: impl FnOnce() -> reqwest::RequestBuilder,
        mut body: Vec<u8>,
        length: usize,
    ) -> Result<Vec<u8>, reqwest::StatusCode> {
        use reqwest::StatusCode as Status;
        // The digest precedes the payload on the wire. Bound simultaneous
        // large buffers across windows and hash each chunk as it arrives.
        static UPLOAD: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);
        let upload = matches!(self, Self::Upload(_));
        let _permit = if upload {
            Some(UPLOAD.acquire().await.map_err(|_| Status::SERVICE_UNAVAILABLE)?)
        } else {
            None
        };
        body.truncate(length);
        body.try_reserve_exact(length - body.len()).map_err(|_| Status::SERVICE_UNAVAILABLE)?;
        let mut digest = Sha256::new();
        if upload {
            digest.update(&body);
        }
        while body.len() < length {
            let start = body.len();
            let mut chunk = client.take((length - start).min(64 * 1024) as u64);
            let n = tokio::time::timeout(Duration::from_secs(15), chunk.read_buf(&mut body))
                .await.map_err(|_| Status::REQUEST_TIMEOUT)?.map_err(|_| Status::BAD_REQUEST)?;
            if n == 0 {
                return Err(Status::BAD_REQUEST);
            }
            if upload {
                digest.update(&body[start..]);
            }
        }
        // Sign after reading the upload, within the host's timestamp window.
        let mut req = request();
        if upload {
            req = req.header("X-HomeLook-Sha256", hex::encode(digest.finalize()));
        } else if matches!(self, Self::SetImage) && !body.starts_with(PNG_SIGNATURE) {
            return Err(Status::UNSUPPORTED_MEDIA_TYPE);
        }
        if !matches!(self, Self::GetImage) {
            req = req.header("Content-Length", length).body(body);
        }
        let response = req.send().await.map_err(|_| Status::BAD_GATEWAY)?;
        if response.status() != Status::OK {
            return Err(response.status());
        }
        let image = matches!(self, Self::GetImage);
        let max = if image { MAX_CLIPBOARD_IMAGE_BYTES } else { 64 * 1024 };
        if response.content_length().is_none_or(|len| len > max as u64) {
            return Err(Status::BAD_GATEWAY);
        }
        let bytes = response.bytes().await.map_err(|_| Status::BAD_GATEWAY)?;
        if image && !bytes.starts_with(PNG_SIGNATURE) {
            return Err(Status::BAD_GATEWAY);
        }
        Ok(bytes.to_vec())
    }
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

        let path_only = target_path.split('?').next().unwrap_or(target_path);
        if matches!(path_only, FILE_UPLOAD_PATH | CLIPBOARD_IMAGE_PATH) {
            let result = match Transfer::parse(method_str, target_path, &raw_headers, &meta.window_token) {
                Ok((transfer, length)) => {
                    let request = || transfer.request(
                        &http_client, meta.fwd_hs, &meta.passcode, &meta.session_id, unix_now(),
                    );
                    transfer.forward(&mut client, request, carry, length).await
                }
                Err(status) => Err(status),
            };
            let (status, body) = match result {
                Ok(bytes) => (reqwest::StatusCode::OK, bytes),
                Err(status) => (status, Vec::new()),
            };
            let mime = if method_str == "GET" { "image/png" } else { "application/json" };
            let head = format!(
                "HTTP/1.1 {status}\r\nContent-Type: {mime}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
                body.len()
            );
            client.write_all(head.as_bytes()).await.map_err(|e| e.to_string())?;
            return client.write_all(&body).await.map_err(|e| e.to_string());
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
    settings: &StreamSettings,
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
        .disable_drag_drop_handler()
        .initialization_script(&meta.init_script(&label, settings))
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
    let vdd_enter = valid_vdd_enter_action(action);
    let vdd_action = vdd_enter || action == "vdd_exit";
    let _vdd_action_guard = if vdd_action {
        Some(meta.vdd_action_lock.lock().await)
    } else {
        None
    };
    let controller_monitors = if matches!(action, "window_state" | "toggle_fullscreen" | "open_split") {
        controller_monitor_count(app).await
    } else {
        1
    };
    // Snapshot both the draft and Moonlight settings together, outside the session lock.
    let split_settings = if action == "open_split" {
        Some(meta.host_state.lock().await.config_snapshot().stream_settings)
    } else {
        None
    };
    let (win, is_split) = {
        let mut manager = meta.session_state.lock().await;
        let Some(SessionHandle {
            phase: SessionPhase::Active {
                primary_window, split_windows, failed_split_window, first_frame, tunnel_command, ..
            },
            easytier_child,
            ..
        }) = manager.session_mut(&meta.device_id, meta.generation) else {
            return json!({ "ok": false });
        };
        let window = if win_label == primary_window.label() {
            match action {
                "first_frame" => {
                    if let Some(ready) = first_frame.take() {
                        let _ = ready.send(());
                    }
                    return json!({ "ok": true });
                }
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
                    let Some(settings) = split_settings else { return json!({ "ok": false }) };
                    return match open_split_window(app, meta, &settings, display_id, &name) {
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
        };
        if vdd_action && (window.1 || (meta.stream_context["virtualDisplayReady"] != true
            && (vdd_enter || !meta.vdd_needs_exit.load(Ordering::Acquire)))) {
            return json!({ "ok": false });
        }
        if matches!(action, "tunnel_status" | "reprobe_handshake")
            && !matches!(easytier_child.as_mut().map(Child::try_wait), Some(Ok(None)))
        {
            if action == "tunnel_status" {
                return json!({ "ok": false, "tunnelDown": true });
            }
            // Reuse the existing loopback forwards, including the pinned HTTPS proxy.
            let Ok(child) = tunnel_command.spawn() else {
                return json!({ "ok": false });
            };
            *easytier_child = Some(child);
        }
        // Record the lease request before close_session can tear down the proxy.
        if vdd_enter {
            meta.vdd_needs_exit.store(true, Ordering::Release);
        }
        window
    };
    match action {
        _ if vdd_action => {
            let timeout = Duration::from_secs(if vdd_enter { 26 } else { 12 });
            let (_, result) = request_host_action(
                meta.fwd_hs, &meta.passcode, &meta.session_id, action, timeout,
            ).await;
            let ok = result.as_ref().and_then(|body| body["ok"].as_bool());
            // An enter failure can leave a lease that still needs to be released.
            if !vdd_enter && ok == Some(true) {
                meta.vdd_needs_exit.store(false, Ordering::Release);
            }
            result.unwrap_or(Value::Null)
        }
        "tunnel_status" => json!({ "ok": true, "route": meta.route.read().await }),
        "reprobe_handshake" => reprobe_handshake(meta).await,
        "window_state" => {
            let status = if !is_split && body["includeCurtain"].as_bool() == Some(true) {
                send_host_action_json(
                    meta.fwd_hs, &meta.passcode, &meta.session_id, "privacy_status", Duration::from_millis(800),
                ).await
            } else {
                None
            };
            json!({
                "ok": true,
                "fullscreen": win.is_fullscreen().unwrap_or(false),
                "controllerMonitors": controller_monitors,
                "curtainActive": status.as_ref().and_then(|v| v["curtain_active"].as_bool()),
                "curtainDesired": status.as_ref().and_then(|v| v["curtain_desired"].as_bool()),
            })
        }
        "close" => {
            let closed = win.close().or_else(|_| win.destroy()).is_ok();
            if !is_split {
                // close_session aborts the proxy's client JoinSet, including this handler.
                // Give session_end an independent task even if no Destroyed event arrives.
                tokio::spawn(close_session_generation(
                    Arc::clone(&meta.session_state), meta.device_id.clone(), meta.generation,
                ));
            }
            json!({ "ok": closed })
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
            let data = send_host_action_json(
                meta.fwd_hs, &meta.passcode, &meta.session_id, "lock_screen", Duration::from_millis(6500),
            ).await;
            let ok = data.as_ref().and_then(|v| v["ok"].as_bool()) == Some(true);
            let curtain_active = data.as_ref().and_then(|v| v["curtain_active"].as_bool());
            json!({
                "ok": ok,
                "curtainActive": curtain_active,
                "curtainDesired": data.as_ref().and_then(|v| v["curtain_desired"].as_bool()),
            })
        }
        "set_privacy_curtain" if !is_split => {
            let enabled = body["enabled"].as_bool() == Some(true);
            let timeout = Duration::from_millis(4500);
            let privacy_gen = body["privacyGen"].as_u64().filter(|&g| g > 0);
            let previous_gen = privacy_gen.unwrap_or_else(|| meta.last_privacy_gen.load(Ordering::Acquire));
            let guarded_action;
            let (action, fallback) = match (enabled, privacy_gen) {
                (true, _) => ("privacy_on_curtain_only", None),
                (false, Some(gen)) => {
                    guarded_action = format!("privacy_off:{gen}");
                    (guarded_action.as_str(), Some("privacy_off"))
                }
                (false, None) => ("privacy_off", None),
            };
            let (status, mut data) =
                send_host_action_status_json(meta.fwd_hs, &meta.passcode, &meta.session_id, action, timeout).await;
            if let (Some(400), Some(fallback)) = (status, fallback) {
                data = send_host_action_json(meta.fwd_hs, &meta.passcode, &meta.session_id, fallback, timeout).await;
            }
            let curtain_active = data.as_ref().and_then(|v| v["curtain_active"].as_bool());
            let curtain_desired = data.as_ref().and_then(|v| v["curtain_desired"].as_bool());
            let ok = curtain_active == Some(enabled) && (enabled || curtain_desired != Some(true));
            let confirmed_gen = data.as_ref().and_then(|v| v["privacy_gen"].as_u64()).unwrap_or(0);
            if ok {
                if confirmed_gen > 0 {
                    meta.last_privacy_gen.fetch_max(confirmed_gen, Ordering::AcqRel);
                } else {
                    let _ = meta.last_privacy_gen.compare_exchange(
                        previous_gen, 0, Ordering::AcqRel, Ordering::Acquire,
                    );
                }
            }
            json!({
                "ok": ok,
                "enabled": enabled,
                "curtainActive": curtain_active.unwrap_or(false),
                "curtainDesired": curtain_desired,
                "privacyGen": confirmed_gen,
            })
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

fn valid_vdd_enter_action(action: &str) -> bool {
    let Some((size, fps)) = action.strip_prefix("vdd_enter:").and_then(|mode| mode.split_once('@')) else {
        return false;
    };
    let Some((width, height)) = size.split_once('x') else { return false };
    let in_range = |value: &str, min: u32, max: u32, even: bool| -> bool {
        value.bytes().all(|byte| byte.is_ascii_digit()) && value.parse::<u32>().is_ok_and(|value| {
            (min..=max).contains(&value) && (!even || value % 2 == 0)
        })
    };
    in_range(width, 1280, 3840, true) && in_range(height, 720, 2400, true) && in_range(fps, 30, 240, false)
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
#homelook-capsule-zone [hidden], #homelook-veil [hidden], #hl-input-layer [hidden] {
  display: none !important;
}
#hl-drop, #hl-ime-bar {
  position: fixed;
  z-index: 2147483646;
  display: flex;
  align-items: center;
  background: rgba(15, 23, 42, .92);
  color: #f1f5f9;
  border-radius: 12px;
}
#hl-drop {
  inset: 12px;
  pointer-events: none;
  justify-content: center;
  border: 2px dashed #7dd3fc;
  background: rgba(8, 47, 73, .78);
  font: 600 16px system-ui;
}
#hl-ime-bar {
  bottom: 24px;
  left: 50%;
  transform: translateX(-50%);
  width: min(430px, calc(100vw - 32px));
  box-sizing: border-box;
  padding: 6px;
  border: 1px solid rgba(125, 211, 252, .45);
  box-shadow: 0 6px 24px rgba(0, 0, 0, .4);
}
#hl-ime {
  flex: 1;
  min-width: 0;
  border: 0;
  padding: 5px 8px;
  color: inherit;
  background: transparent;
  font: 15px system-ui;
  user-select: text;
  -webkit-user-select: text;
}
#hl-ime-close { font-size: 16px; }
#hl-stream-popover, #hl-keys {
  box-sizing: border-box;
  width: min(340px, calc(100vw - 24px));
  max-height: calc(100vh - 72px);
  overflow-y: auto;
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
#hl-keys .hl-sp-toggles { justify-content: space-evenly; }
.hl-os-macos #hl-stream-popover, .hl-os-macos #hl-keys {
  border-radius: 18px;
  background: rgba(37, 42, 54, .74);
  -webkit-backdrop-filter: saturate(140%) blur(20px);
  backdrop-filter: saturate(140%) blur(20px);
  box-shadow: inset 0 1px rgba(255, 255, 255, .16), 0 12px 32px rgba(0, 0, 0, .35);
}
.hl-os-windows #hl-stream-popover, .hl-os-windows #hl-keys {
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
.hl-sp-toggles label:has(:checked:not(:indeterminate)) {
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
  box-sizing: border-box;
  max-width: min(420px, calc(100vw - 24px));
  overflow-wrap: anywhere;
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
.hl-cap-status {
  border-radius: 999px;
  padding: 3px 7px;
  background: rgba(255, 255, 255, .08);
  color: #94a3b8;
  font-size: 11px;
  white-space: nowrap;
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
  const downgrades = [];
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
  if (streamingSettings.hdr_enabled && typeof hdrClientCapability === 'function') {
    const cap = await hdrClientCapability();
    if (!cap?.ok) {
      streamingSettings.hdr_enabled = false;
      downgrades.push((cap?.reason ? cap.reason + '，' : '') + '当前屏幕或解码器不支持 HDR，已回退至 SDR');
    }
  }
  if (codecAuto && (streamingSettings.video_codec === 'h264' || streamingSettings.video_codec === 'av1')) {
    if (streamingSettings.video_codec === 'av1' && streamingSettings.chroma_444_enabled) {
      streamingSettings.video_codec = 'h264';
    }
    if (streamingSettings.hdr_enabled) {
      downgrades.push('当前自动编码不支持 HDR，已回退至 SDR');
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
    const compat = cap && chroma444Codec(streamingSettings.video_codec, cap);
    if (compat) streamingSettings.video_codec = compat;
    else {
      streamingSettings.chroma_444_enabled = false;
      downgrades.push((cap?.reason ? cap.reason + '，' : '') + '当前编码器或解码器不支持 4:4:4，已回退至 4:2:0');
    }
  }
  if (downgrades.length) {
    streamingSettings._hlDowngrades = downgrades;
    window.__HOMELOOK_ON_DOWNGRADE__?.(downgrades);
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
            // With swapped keys the physical Command key presents as Ctrl.
            // Keep macOS paste detection and missing-keyup handling on Command.
            let script = format!("{before}{timer}{body}25000);{rest}")
                .replace("this._appleKeyboard ? e.metaKey && !e.ctrlKey : e.ctrlKey",
                    "this._appleKeyboard && !e.hlSwapped ? e.metaKey && !e.ctrlKey : e.ctrlKey")
                .replace("this._appleKeyboard && e.metaKey && !StreamView.MODIFIER_CODES.has(e.code)",
                    "this._appleKeyboard && (e.hlSwapped ? e.ctrlKey : e.metaKey) && !StreamView.MODIFIER_CODES.has(e.code)");
            Some(script.into_bytes())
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
  apps = models, launch, search = "", context = {}, appBindings = {},
  storage = new Map([["mw-streaming-settings", '{"others_off":true}']]), onAction, onTransfer
} = {}) {
  const nativeHost = "moonlightweb-native-host";
  const launches = [], actions = [], stopped = [], keepaliveActions = [];
  let now = 1;
  let nextTimer = 0;
  let mockPrivacyGen = 0;
  let mockCurtainActive = false;
  const timers = new Map();
  const listeners = new Map();
  const requests = [];
  const delays = [];
  const elements = new Map();
  function defaultAction({ action, enabled, excludePhysical, includeCurtain }) {
    if (action === "window_state" && includeCurtain) {
      return { ok: true, curtainActive: mockCurtainActive, curtainDesired: mockCurtainActive };
    }
    if (action !== "set_privacy_curtain") return { ok: true };
    if (enabled) {
      assert.equal(excludePhysical, false);
      mockPrivacyGen++;
    }
    mockCurtainActive = enabled;
    return { ok: true, curtainActive: enabled, curtainDesired: enabled, privacyGen: enabled ? mockPrivacyGen : 0 };
  }
  function element() {
    return {
      style: {}, disabled: false, value: "", innerHTML: "", attributes: new Map(),
      dispatchEvent() {},
      get max() { return this.attributes.get("max") ?? ""; },
      setAttribute(name, value) { this.attributes.set(name, value); },
      focus() { this.focused = true; },
      blur() { this.focused = false; },
      reportValidity() { return true; },
      classList: {
        names: new Set(),
        add(name) { this.names.add(name); },
        remove(name) { this.names.delete(name); },
        contains(name) { return this.names.has(name); },
        toggle(name, enabled) { enabled ? this.add(name) : this.remove(name); }
      }
    };
  }
  function select(list) {
    return list.map(card => ({
      get isConnected() { return card.isConnected !== false; },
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
    init() {},
    hostListView: {
      appsByHost: { [nativeHost]: { apps } },
      clearLaunching() { stopped.push("clear"); }
    },
    transition(state) { this.state = state; },
    async launchApp(hostOrId, model) {
      const id = model ? String(model.id) : hostOrId;
      if (model) launches.push(id);
      this.transition("launching");
      this._startupAborted = false;
      try {
        if (launch) await launch(this, id, hostOrId, model);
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
    devicePixelRatio: 1,
    matchMedia(query) {
      return { addEventListener: (_, fn) => listeners.set(query, fn) };
    },
    addEventListener: (name, fn) => listeners.set(name, fn)
  };
  window.top = window;
  const initScript = initTemplate.replace(defaultContext, () => JSON.stringify({
    ...JSON.parse(defaultContext), ...context
  }));
  const body = element();
  body.appendChild = node => {
    elements.set(node.id, node);
    for (const match of node.innerHTML.matchAll(/<[^>]+ id="([^"]+)"[^>]*>/g)) {
      const el = element();
      el.hidden = /\shidden[\s>]/.test(match[0]);
      for (const [, name, value] of match[0].matchAll(/([\w-]+)="([^"]*)"/g)) el.setAttribute(name, value);
      elements.set(match[1], el);
    }
  };
  const sandbox = vm.createContext({
    ...appBindings, MoonlightApp: app, window, URLSearchParams,
    devicePixelSize: () => ({ width: 1920, height: 1200 }),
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
    fetch(url, opts) {
      if (url !== "/__homelook__/window") {
        actions.push(url);
        if (onTransfer) return Promise.resolve(onTransfer(url, opts));
        return Promise.resolve({ ok: false });
      }
      const data = JSON.parse(opts.body);
      actions.push(data.action);
      if (opts.keepalive) keepaliveActions.push(data.action);
      requests.push(data);
      return Promise.resolve({ json: async () => onAction?.(data, now) ?? defaultAction(data) });
    }
  });
  vm.runInContext(initScript, sandbox);
  vm.runInContext(appScript, sandbox);

  return {
    app, window, body, launches, actions, requests, delays, elements, element, stopped, storage, keepaliveActions,
    fullscreen: () => sandbox.__HOMELOOK_FULLSCREEN__,
    resize: () => listeners.get("resize")(),
    emit: (name, event) => listeners.get(name)(event),
    changePixelRatio(ratio) {
      const query = "(resolution: " + window.devicePixelRatio + "dppx)";
      window.devicePixelRatio = ratio;
      listeners.get(query)();
    },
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
        // Drain asynchronous fetch, quit/abort and relaunch callbacks between polls.
        await new Promise(setImmediate);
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
  assert.ok(!sim.actions.includes("first_frame"));
  wss._firstFrameRendered = true;
  await sim.runTo(76200);
  assert.equal(sim.hidden(), true);
  assert.deepEqual(sim.stopped, []);
  assert.deepEqual(sim.launches, ["1"]);
  sim.app.state = "app_list";
  await sim.runTo(77400);
  assert.deepEqual(sim.actions, ["window_state", "first_frame", "reprobe_handshake"]);
  assert.equal(sim.hidden(), false);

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
  fallback.app.streamView.videoEl = { readyState: 2, videoWidth: 1920, videoHeight: 1080, paused: false };
  fallback.app.streamView._firstFrameRendered = true;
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
  assert.deepEqual(afterLive.launches, ["1", "1"]);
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

  const fastCards = [physical, secondPhysical, { ...virtual, id: "1000" }];
  const fast = setup({
    appCards: fastCards, hostCards: fastCards,
    apps: [...models, { id: 1000, device: { display: "virtual" } }]
  });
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

  assert.equal(fast.app._sizeOnVirtualDisplay, false);
  assert.equal(fast.elements.get("hl-cap-screen").textContent, "切屏 (1/2)");
  assert.deepEqual(fast.stopped, []);

  await fast.elements.get("hl-cap-privacy").onclick();
  fast.app._dualSupported = true;
  await fast.elements.get("hl-cap-screen").onclick();
  assert.deepEqual(switches.at(-1), ["in-place", 2, 3, false]);
  await fast.runTo(1200);
  assert.equal(fast.elements.get("hl-cap-screen").textContent, "切屏 (2/2)");
  await fast.elements.get("hl-cap-screen").onclick();
  assert.deepEqual(switches.at(-1), ["in-place", 2, 1, false]);
  await fast.runTo(1400);
  assert.equal(fast.elements.get("hl-cap-screen").textContent, "切屏 (1/2)");
  assert.equal(fast.elements.get("hl-cap-privacy").classList.contains("is-active"), true);

  const splitStorage = new Map([["mw-streaming-settings", '{"others_off":true,"stream_bitrate":60000,"quality_preset":"original"}']]);
  const split = setup({
    appCards: [...cards, secondPhysical], search: "?hl_display=3&hl_slot=1", storage: splitStorage,
    context: { route: "relay", moonlightSettings: customCbrSettings,
      rawStreamSettings: { quality_preset: "custom", bitrate_mbps: 100 } }
  });
  await split.runTo(300);
  assert.deepEqual(split.launches, ["3"]);
  assert.deepEqual(JSON.parse(splitStorage.get("mw-streaming-settings")),
    { ...customCbrSettings, others_off: true, quality_preset: "custom",
      mic_chosen: false, mic_enabled: false, mic: false, gamepad_enabled: true });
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
      return { status: id === "3" ? "streaming" : "dual_unavailable" };
    }
  };
  split.configure(backend);
  assert.deepEqual(Array.from(backend.quitBeaconBodies("native")), [slot1]);
  assert.deepEqual(Array.from(backend.quitBeaconBodies("other")), []);
  await backend.quitApp("native", { session_slot: 0 });
  assert.equal(quit[0].session_slot, 1);
  assert.equal(quit[0].client_uniqueid, "id-1");
  await backend.launchApp("native", "3", { others_off: true, session_slot: 0 });
  assert.equal(splitLaunch[0][1].session_slot, 1);
  assert.equal(splitLaunch[0][1].standby, true);
  assert.equal(splitLaunch[0][1].others_off, false);
  split.elements.get("hl-cap-host").onclick();
  assert.equal(split.elements.get("hl-sp-quality").value, "custom");
  assert.equal(split.elements.get("hl-sp-bitrate").value, "100");
  for (const [request, expected] of [
    [{ stream_bitrate: 100000, stream_bitrate_auto: false }, 100000],
    [{ stream_bitrate: 60000, quality_preset: "original", stream_bitrate_auto: false }, 24000],
    [{ stream_bitrate: 60000, quality_preset: "original", stream_bitrate_auto: true }, 60000],
  ]) {
    await backend.launchApp("native", "3", request);
    assert.equal(splitLaunch.at(-1)[1].stream_bitrate, expected);
  }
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
    }
  });
  await controller.runTo(300);
  controller.app._startStreamView({ _firstFrameRendered: true });
  await controller.runTo(600);
  await controller.elements.get("hl-cap-privacy").onclick();
  assert.equal(controller.elements.get("hl-toast").textContent, "已开启隐私屏保护");
  const opening = controller.elements.get("hl-cap-split").onclick();
  await new Promise(setImmediate);
  assert.equal(controller.requests.find(r => r.action === "open_split").display_id, "3");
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
  assert.equal(controller.elements.get("hl-toast").textContent, "已关闭隐私屏");
  assert.equal(JSON.parse(controller.storage.get("mw-streaming-settings")).others_off, false);
  splitOpen = false;
  await primaryBackend.launchApp("native", "1");
  assert.equal(primarySettings[1].standby, undefined);
  await controller.elements.get("hl-cap-privacy").onclick();
  assert.equal(JSON.parse(controller.storage.get("mw-streaming-settings")).others_off, false);

  const mac = setup({ context: { remoteOs: "macos", inputPermissionOk: false } });
  assert.equal(mac.elements.get("hl-perm-banner").hidden, false);
  assert.equal(mac.elements.get("hl-cap-cad").hidden, true);
  mac.app.hostListView.hosts = [{ uuid: "moonlightweb-native-host", nativeDisplay: { input_permission: true } }];
  await mac.runTo(300);
  assert.equal(mac.elements.get("hl-perm-banner").hidden, true);
}

async function checkDisplayDetection() {
  const nativeHost = "moonlightweb-native-host";
  const virtualCard = { id: "1000", name: "HomeLook", art: "none" };
  const virtualModel = { id: 1000, name: "HomeLook" };
  const physicalModel = { id: 1, name: "Display 1", device: { display: "external" } };
  const launcher = { id: 13, name: "Virtual Desktop Utility", device: { screen: "primary" } };

  const ordinaryHeadless = setup({ appCards: [virtualCard], hostCards: [virtualCard], apps: [virtualModel] });
  await ordinaryHeadless.runTo(300);
  assert.deepEqual(ordinaryHeadless.launches, ["1000"]);

  const privateHeadless = setup({
    context: { defaultPrivacyMode: true }, appCards: [virtualCard], hostCards: [virtualCard], apps: [virtualModel]
  });
  await privateHeadless.runTo(15500);
  assert.deepEqual(privateHeadless.launches, []);
  assert.deepEqual(privateHeadless.actions, ["window_state"]);
  assert.equal(privateHeadless.elements.get("hl-veil-sub").textContent, "请确认被控端已连接物理显示器");

  const host = { uuid: nativeHost };
  const offDisplay = { id: 3, name: "Display 2", device: { off: true } };
  const freshModels = setup({
    appCards: [virtualCard, ordinaryApps[3], secondPhysical], hostCards: [],
    apps: [physicalModel, offDisplay, launcher],
    launch(app, id, launchHost, model) {
      assert.equal(launchHost, host);
      assert.equal(model, physicalModel);
      app._startStreamView({ _firstFrameRendered: true });
    }
  });
  freshModels.app._selectedHost = host;
  await freshModels.runTo(600);
  assert.deepEqual(freshModels.launches, ["1"]);
  assert.equal(freshModels.elements.get("hl-cap-screen").style.display, "none");
}

async function checkCurtainPrivacy() {
  const nativeHost = "moonlightweb-native-host";
  const virtualCard = { id: "1000", name: "VDD by MTT", art: "host" };
  const physicalModel = { id: 1, name: "Display 1", device: true };
  const virtualModel = { id: 1000, name: "VDD by MTT", device: { display: "virtual" } };
  const opening = deferred();
  const launches = [];
  const startup = setup({
    context: { defaultPrivacyMode: true, virtualDisplayReady: true },
    appCards: [{ ...physical, name: "Display 1" }, virtualCard],
    hostCards: [virtualCard],
    apps: [physicalModel, virtualModel],
    onAction: ({ action }) => action === "set_privacy_curtain" ? opening.promise : undefined,
    launch(app, id) {
      app._lastStreamApp = physicalModel;
      app._startStreamView({ _firstFrameRendered: true });
      return backend.launchApp("native", id, { others_off: true });
    }
  });
  const backend = { launchApp: (_, id, settings) => launches.push([id, settings.others_off]) };
  startup.configure(backend);
  startup.app.hostListView.appsByHost[nativeHost].fromCache = true;
  await startup.runTo(151);
  assert.deepEqual(startup.launches, []);
  assert.deepEqual(startup.requests[1], { action: "set_privacy_curtain", enabled: true, excludePhysical: false });
  assert.equal(startup.elements.get("hl-crt-fx").classList.contains("is-playing"), true);
  opening.resolve({ ok: true, curtainActive: true, privacyGen: 5 });
  await new Promise(setImmediate);
  await startup.runTo(300);
  assert.deepEqual(startup.launches, ["1"]);
  assert.deepEqual(launches, [["1", false]]);
  assert.equal(startup.elements.get("hl-cap-privacy").attributes.get("aria-pressed"), "true");
  assert.equal(JSON.parse(startup.storage.get("mw-streaming-settings")).others_off, false);
  assert.deepEqual(startup.actions, ["window_state", "set_privacy_curtain"]);

  const noVdd = setup({ context: { defaultPrivacyMode: true, virtualDisplayReady: true }, appCards: [physical] });
  await noVdd.runTo(151);
  assert.deepEqual(noVdd.launches, ["1"]);
  assert.deepEqual(noVdd.actions, ["window_state", "set_privacy_curtain"]);

  const manual = setup({
    appCards: [physical, secondPhysical, virtualCard], apps: [...models, virtualModel],
    launch(app) {
      app._lastStreamApp = physicalModel;
      app._lastStreamingSettings = { others_off: true };
      app._sizeOnVirtualDisplay = false;
      app._startStreamView({ _firstFrameRendered: true });
    }
  });
  await manual.runTo(300);
  const view = manual.app.streamView;
  manual.app._relaunchTransport = () => assert.fail("privacy changed the stream");
  const button = manual.elements.get("hl-cap-privacy");
  await button.onclick();
  assert.equal(button.classList.contains("is-active"), true);
  assert.equal(manual.elements.get("hl-toast").textContent, "已开启隐私屏保护");
  assert.equal(manual.elements.get("hl-cap-screen").style.display, "inline-flex");
  assert.equal(manual.elements.get("hl-cap-split").style.display, "inline-flex");
  await manual.runTo(5000);
  await button.onclick();
  assert.equal(button.classList.contains("is-active"), false);
  assert.equal(manual.elements.get("hl-toast").textContent, "已关闭隐私屏");
  assert.equal(manual.app.streamView, view);
  assert.equal(manual.app._lastStreamApp, physicalModel);
  assert.equal(manual.app._sizeOnVirtualDisplay, false);
  assert.equal(manual.app._lastStreamingSettings.others_off, false);
  assert.deepEqual(manual.launches, ["1"]);
  assert.deepEqual(manual.requests, [
    { action: "window_state" },
    { action: "set_privacy_curtain", enabled: true, excludePhysical: false },
    { action: "first_frame" },
    { action: "window_state", includeCurtain: true },
    { action: "set_privacy_curtain", enabled: false, privacyGen: 1 }
  ]);
  assert.deepEqual(manual.actions, manual.requests.map(request => request.action));

  const fallback = setup({
    context: { defaultPrivacyMode: true },
    appCards: [physical, secondPhysical, virtualCard], apps: [...models, virtualModel],
    launch(app, id) {
      if (id === "3") app._startStreamView({ _firstFrameRendered: true });
    }
  });
  await fallback.runTo(31000);
  assert.deepEqual(fallback.launches, ["1", "3"]);
}

async function checkVirtualDisplay() {
  const nativeHost = "moonlightweb-native-host";
  const builtIn = { id: 1000, name: "MoonlightWeb Virtual Display", isMadeForStream: true };
  const gameViewer = { id: 6, name: "GameViewer Virtual Display" };
  const mtt = { id: 7, name: "VDD by MTT", device: { model: "VDD by MTT" } };
  const enterAction = "vdd_enter:3024x1964@240";
  const failureToast = "虚拟屏启动超时，已保留物理屏";
  const retryToast = "虚拟屏退出未确认，请点击重试";
  const vddActions = sim => sim.actions.filter(action => action.startsWith("vdd_"));

  function streaming({
    context, search, onAction, existingDisplays = [gameViewer], discoveredDisplay = mtt, frameReady = () => true
  } = {}) {
    const apps = [models[1], models[3], builtIn, ...existingDisplays];
    const sim = setup({
      context: { virtualDisplayReady: true, controllerOs: "macos", ...context }, search, onAction,
      appCards: [physical, secondPhysical], hostCards: [physical, secondPhysical], apps,
      launch(app, id) {
        app._lastStreamHost = { uuid: nativeHost };
        app._lastStreamApp = apps.find(model => String(model.id) === id);
        app._lastStreamingSettings = { stream_fps: 240 };
        app._startStreamView({ _firstFrameRendered: true });
      }
    });
    const switches = [];
    let refreshes = 0;
    let redraws = 0;
    sim.window.innerWidth = 1512;
    sim.window.innerHeight = 982;
    sim.changePixelRatio(2);
    sim.app._onClientScreenChanged = () => assert.fail("viewport changes relaunched an enabled VDD");
    sim.app.hostListView._refreshApps = async uuid => {
      assert.equal(uuid, nativeHost);
      const refreshed = { apps: discoveredDisplay && ++refreshes > 1
        ? [...apps.filter(model => model.id !== discoveredDisplay.id), discoveredDisplay] : apps };
      sim.app.hostListView.appsByHost[uuid] = refreshed;
      return refreshed;
    };
    sim.app._dualSupported = false;
    sim.app._relaunchTransport = function() {
      const id = this._lastStreamApp.id;
      switches.push(id);
      this._startStreamView({
        _firstFrameRendered: frameReady(id), _invalidateMediaRect: () => redraws++
      });
    };
    return { ...sim, switches, redraws: () => redraws, button: sim.elements.get("hl-cap-vdd") };
  }

  for (const options of [
    { context: { virtualDisplayReady: false, defaultVirtualDisplay: true } },
    { context: { defaultVirtualDisplay: true }, search: "?hl_display=3&hl_slot=1" }
  ]) {
    const hidden = streaming(options);
    assert.equal(hidden.button.style.display, "none");
    await hidden.runTo(2000);
    assert.deepEqual(vddActions(hidden), []);
  }

  let physicalFrameReady = true;
  const headless = setup({
    context: { virtualDisplayReady: true, virtualDisplayActive: true, defaultVirtualDisplay: true },
    appCards: [], hostCards: [], apps: [builtIn, gameViewer, mtt],
    launch: app => app._startStreamView({ _firstFrameRendered: true })
  });
  headless.app._selectedHost = { uuid: nativeHost };
  await headless.runTo(2500);
  assert.deepEqual(headless.launches, ["7"]);
  assert.equal(headless.elements.get("hl-cap-vdd").attributes.get("aria-pressed"), "true");
  assert.deepEqual(vddActions(headless), []);
  headless.emit("beforeunload");
  headless.emit("pagehide");
  assert.deepEqual(vddActions(headless), ["vdd_exit"]);

  const exitReply = deferred();
  let exitAttempts = 0;
  const mac = streaming({
    frameReady: id => id === mtt.id || physicalFrameReady,
    onAction: ({ action }) => action === "vdd_exit" && ++exitAttempts === 1 ? exitReply.promise : undefined
  });
  assert.equal(mac.button.style.display, "inline-flex");
  await mac.runTo(500);
  assert.deepEqual(vddActions(mac), []);
  await mac.elements.get("hl-cap-screen").onclick();
  await mac.runTo(700);
  mac.window.innerHeight = 950;
  const entering = mac.button.onclick();
  await mac.runTo(900);
  mac.window.innerHeight = 982;
  mac.resize();
  await mac.button.onclick();
  await mac.runTo(1049);
  assert.deepEqual(vddActions(mac), []);
  await mac.runTo(1500);
  await entering;
  assert.deepEqual(vddActions(mac), [enterAction]);
  assert.deepEqual(mac.switches, [3, mtt.id]);
  assert.equal(mac.button.attributes.get("aria-pressed"), "true");
  assert.equal(mac.elements.get("hl-cap-privacy").attributes.get("aria-pressed"), "false");

  const redrawsBeforeNotch = mac.redraws();
  mac.window.innerHeight = 949;
  mac.resize();
  await mac.runTo(1700);
  mac.changePixelRatio(1);
  await mac.runTo(1850);
  assert.equal(mac.redraws() - redrawsBeforeNotch, 2);
  assert.deepEqual(vddActions(mac), [enterAction]);
  await mac.elements.get("hl-cap-privacy").onclick();
  assert.equal(mac.button.attributes.get("aria-pressed"), "true");
  physicalFrameReady = false;
  mac.button.onclick();
  assert.deepEqual(mac.switches, [3, mtt.id, 3]);
  await mac.runTo(14500);
  assert.deepEqual(vddActions(mac), [enterAction]);
  mac.app.streamView._firstFrameRendered = true;
  await mac.runTo(14800);
  assert.deepEqual(vddActions(mac), [enterAction, "vdd_exit"]);
  assert.equal(mac.button.attributes.get("aria-pressed"), "true");
  assert.equal(mac.button.disabled, true);
  exitReply.resolve({ ok: false });
  await new Promise(setImmediate);
  assert.equal(mac.button.attributes.get("aria-pressed"), "true");
  assert.equal(mac.button.disabled, false);
  assert.equal(mac.app._lastStreamApp.id, 3);
  assert.equal(mac.elements.get("hl-toast").textContent, retryToast);
  await mac.button.onclick();
  assert.deepEqual(mac.switches, [3, mtt.id, 3]);
  assert.deepEqual(vddActions(mac), [enterAction, "vdd_exit", "vdd_exit"]);
  assert.equal(mac.button.attributes.get("aria-pressed"), "false");
  assert.equal(mac.elements.get("hl-cap-privacy").attributes.get("aria-pressed"), "true");

  const available = streaming({ existingDisplays: [gameViewer, mtt], discoveredDisplay: null });
  await available.runTo(500);
  void available.button.onclick();
  await available.runTo(1500);
  assert.deepEqual(available.switches, [mtt.id]);
  assert.equal(available.button.attributes.get("aria-pressed"), "true");

  const delayedActivation = deferred();
  const delayed = streaming({
    onAction: ({ action }) => action === enterAction ? delayedActivation.promise : undefined
  });
  await delayed.runTo(500);
  void delayed.button.onclick();
  await delayed.runTo(24850);
  assert.deepEqual(vddActions(delayed), [enterAction]);
  delayedActivation.resolve({ ok: true });
  await new Promise(setImmediate);
  await delayed.runTo(26000);
  assert.deepEqual(vddActions(delayed), [enterAction]);
  assert.deepEqual(delayed.switches, [mtt.id]);
  assert.equal(delayed.button.attributes.get("aria-pressed"), "true");

  const refused = streaming({ onAction: ({ action }) => action.startsWith("vdd_enter:") ? { ok: false } : undefined });
  await refused.runTo(500);
  refused.window.innerWidth = 2001;
  refused.window.innerHeight = 351;
  void refused.button.onclick();
  await refused.runTo(900);
  assert.deepEqual(vddActions(refused), ["vdd_enter:3840x720@240", "vdd_exit"]);
  assert.deepEqual(refused.switches, []);
  assert.equal(refused.button.disabled, false);
  assert.equal(refused.button.attributes.get("aria-pressed"), "false");
  assert.equal(refused.elements.get("hl-toast").textContent, "无法开启虚拟屏，已保留物理屏");
  const screenButton = refused.elements.get("hl-cap-screen");
  assert.equal(screenButton.disabled, false);
  await screenButton.onclick();
  assert.deepEqual(refused.switches, [3]);
  refused.emit("pagehide");
  assert.deepEqual(vddActions(refused), ["vdd_enter:3840x720@240", "vdd_exit"]);

  const cancelled = streaming();
  await cancelled.runTo(500);
  void cancelled.button.onclick();
  cancelled.emit("pagehide");
  await cancelled.runTo(900);
  assert.deepEqual(vddActions(cancelled), []);
  assert.equal(cancelled.button.attributes.get("aria-pressed"), "false");

  for (const failedReply of [{ ok: false }, null]) {
    let exitAttempts = 0;
    const unconfirmed = streaming({
      onAction({ action }) {
        if (action === enterAction || (action === "vdd_exit" && ++exitAttempts === 1)) {
          return Promise.resolve(failedReply);
        }
      }
    });
    await unconfirmed.runTo(500);
    void unconfirmed.button.onclick();
    await unconfirmed.runTo(900);
    assert.deepEqual(vddActions(unconfirmed), [enterAction, "vdd_exit"]);
    assert.equal(unconfirmed.button.disabled, false);
    assert.equal(unconfirmed.button.attributes.get("aria-pressed"), "true");
    assert.equal(unconfirmed.elements.get("hl-toast").textContent, retryToast);
    await unconfirmed.button.onclick();
    assert.deepEqual(vddActions(unconfirmed), [enterAction, "vdd_exit", "vdd_exit"]);
    assert.deepEqual(unconfirmed.switches, []);
    assert.equal(unconfirmed.button.attributes.get("aria-pressed"), "false");
    assert.equal(unconfirmed.elements.get("hl-cap-screen").disabled, false);
  }

  const hostReply = deferred();
  const newVirtual = { id: 8, name: "Display 8", isVirtualDisplay: true };
  for (const options of [
    { onAction: ({ action }) => action.startsWith("vdd_enter:") ? hostReply.promise : undefined },
    { discoveredDisplay: null },
    { discoveredDisplay: newVirtual }
  ]) {
    const stalled = streaming(options);
    await stalled.runTo(500);
    void stalled.button.onclick();
    await stalled.runTo(26849);
    assert.deepEqual(vddActions(stalled), [enterAction]);
    await stalled.runTo(26850);
    assert.deepEqual(vddActions(stalled), [enterAction, "vdd_exit"]);
    assert.equal(stalled.button.disabled, false);
    assert.equal(stalled.button.attributes.get("aria-pressed"), "false");
    assert.equal(stalled.app._lastStreamApp.id, 1);
    assert.equal(stalled.elements.get("hl-toast").textContent, failureToast);
    assert.deepEqual(stalled.switches, []);
    if (options.onAction) {
      hostReply.resolve({ ok: true });
      await stalled.runTo(27500);
      assert.deepEqual(stalled.switches, []);
    }
  }

  for (const receivesFrame of [true, false]) {
    const slow = streaming({ frameReady: id => id !== mtt.id });
    await slow.runTo(500);
    void slow.button.onclick();
    await slow.runTo(receivesFrame ? 25000 : 26099);
    assert.deepEqual(slow.switches, [mtt.id]);
    assert.deepEqual(vddActions(slow), [enterAction]);
    assert.equal(slow.button.disabled, true);
    if (receivesFrame) {
      slow.app.streamView._firstFrameRendered = true;
      await slow.runTo(26400);
      assert.deepEqual(slow.switches, [mtt.id]);
      assert.deepEqual(vddActions(slow), [enterAction]);
      assert.equal(slow.button.attributes.get("aria-pressed"), "true");
    } else {
      await slow.runTo(26100);
      assert.deepEqual(slow.switches, [mtt.id, 1]);
      assert.deepEqual(vddActions(slow), [enterAction, "vdd_exit"]);
      assert.equal(slow.button.attributes.get("aria-pressed"), "false");
      assert.equal(slow.elements.get("hl-toast").textContent, failureToast);
    }
  }

  for (const disconnect of ["quit", "app_list", "pagehide", "beforeunload"]) {
    const automatic = streaming({ context: { defaultVirtualDisplay: true } });
    await automatic.runTo(500);
    assert.deepEqual(vddActions(automatic), []);
    await automatic.runTo(1500);
    assert.deepEqual(vddActions(automatic), [enterAction]);
    assert.equal(automatic.button.attributes.get("aria-pressed"), "true");
    if (disconnect === "quit") await automatic.elements.get("hl-cap-quit").onclick();
    else if (disconnect === "app_list") {
      automatic.app.transition("app_list");
      automatic.app.streamView = null;
      await automatic.runTo(2800);
      assert.deepEqual(vddActions(automatic), [enterAction]);
      assert.ok(!automatic.actions.includes("close"));
    } else automatic.emit(disconnect);
    automatic.emit("beforeunload");
    automatic.emit("pagehide");
    assert.deepEqual(vddActions(automatic), [enterAction, "vdd_exit"]);
    assert.deepEqual(automatic.keepaliveActions, disconnect === "quit" ? ["vdd_exit", "close"] : ["vdd_exit"]);
    if (automatic.actions.includes("close")) {
      assert.ok(automatic.actions.indexOf("vdd_exit") < automatic.actions.indexOf("close"));
    }
  }

  for (const cancel of [false, true]) {
    const pending = deferred();
    let probes = 0;
    const lost = streaming({
      context: { defaultVirtualDisplay: true },
      onAction({ action }) {
        if (action === "reprobe_handshake") {
          probes++;
          if (cancel && probes === 3) return pending.promise;
          return { ok: false };
        }
      }
    });
    await lost.runTo(1500);
    lost.app.transition("app_list");
    lost.app.streamView = null;
    await lost.runTo(5000);
    assert.deepEqual(vddActions(lost), [enterAction]);
    assert.equal(lost.elements.get("hl-veil-title").textContent, "正在重连隧道...");
    if (cancel) {
      assert.equal(probes, 3);
      await lost.elements.get("hl-btn-close").onclick();
      pending.resolve({ ok: true });
    }
    await lost.runTo(40000);
    assert.equal(probes, cancel ? 3 : 6);
    assert.deepEqual(vddActions(lost), [enterAction, "vdd_exit"]);
    assert.ok(lost.actions.indexOf("vdd_exit") < lost.actions.indexOf("close"));
    assert.deepEqual(lost.launches, ["1"]);
  }
}

async function checkWindowState() {
  const mac = setup({ context: { controllerOs: "macos" } });
  await mac.runTo(300);
  let refreshes = 0;
  mac.app._startStreamView({ _firstFrameRendered: true, _invalidateMediaRect: () => refreshes++ });
  mac.changePixelRatio(2);
  mac.resize();
  await mac.runTo(400);
  assert.equal(refreshes, 1);
  mac.changePixelRatio(1);
  await mac.runTo(500);
  assert.equal(refreshes, 2);

  let fullscreen = false;
  let monitors = 1;
  const sim = setup({
    appCards: [...cards, secondPhysical],
    context: { controllerMonitors: monitors },
    onAction({ action }) {
      if (action === "split_status") return { ok: true, open: false };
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
  assert.equal(split.disabled, true);
  await split.onclick();
  assert.deepEqual(sim.actions, ["window_state", "first_frame"]);
  assert.match(sim.elements.get("hl-toast").textContent, /无法开启分屏/);

  monitors = 2;
  sim.resize();
  await sim.runTo(650);
  sim.resize();
  await sim.runTo(749);
  assert.deepEqual(sim.actions, ["window_state", "first_frame"]);
  await sim.runTo(750);
  assert.deepEqual(sim.actions, ["window_state", "first_frame", "window_state"]);
  assert.equal(split.style.display, "inline-flex");
  assert.equal(split.disabled, false);
  await split.onclick();
  assert.deepEqual(sim.requests.at(-1), { action: "open_split", display_id: "3", display_name: "Secondary Monitor" });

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

  let status = { curtainActive: false, curtainDesired: true };
  const dropped = setup({
    context: { defaultPrivacyMode: true },
    launch(app) { app._startStreamView({ _firstFrameRendered: true }); },
    onAction: ({ action, includeCurtain }) =>
      action === "window_state" && includeCurtain ? { ok: true, ...status } : undefined
  });
  await dropped.runTo(600);
  const droppedButton = dropped.elements.get("hl-cap-privacy");
  const view = dropped.app.streamView;
  assert.equal(droppedButton.classList.contains("is-active"), true);
  await dropped.runTo(5000);
  assert.equal(droppedButton.classList.contains("is-active"), false);
  assert.equal(droppedButton.attributes.get("aria-pressed"), "true");
  status = { curtainActive: true, curtainDesired: true };
  await dropped.runTo(9000);
  assert.equal(droppedButton.classList.contains("is-active"), true);
  status = { curtainActive: false, curtainDesired: false };
  await dropped.runTo(13000);
  assert.equal(droppedButton.attributes.get("aria-pressed"), "false");
  assert.equal(dropped.elements.get("hl-toast").textContent, "宿主已关闭隐私屏保护");
  await dropped.runTo(18000);
  assert.equal(dropped.app.streamView, view);
  assert.deepEqual(dropped.launches, ["1"]);
  assert.deepEqual(dropped.actions, ["window_state", "set_privacy_curtain", "first_frame", ...Array(3).fill("window_state")]);

  const pendingStatus = deferred();
  const staleStatus = setup({
    context: { defaultPrivacyMode: true },
    launch(app) { app._startStreamView({ _firstFrameRendered: true }); },
    onAction: ({ action, includeCurtain }) =>
      action === "window_state" && includeCurtain ? pendingStatus.promise : undefined
  });
  await staleStatus.runTo(5000);
  const staleButton = staleStatus.elements.get("hl-cap-privacy");
  await staleButton.onclick();
  await staleButton.onclick();
  pendingStatus.resolve({ ok: true, curtainActive: false, curtainDesired: false });
  await new Promise(setImmediate);
  assert.equal(staleButton.classList.contains("is-active"), true);
  assert.deepEqual(staleStatus.launches, ["1"]);

  const relaunch = setup({ context: { defaultPrivacyMode: true } });
  const launchSettings = [];
  const backend = { launchApp: (_, __, settings) => launchSettings.push(settings) };
  relaunch.configure(undefined);
  relaunch.configure(backend);
  relaunch.app._lastStreamingSettings = { others_off: true };
  relaunch.app._restoreLiveQuality = function() { this._lastStreamingSettings.others_off = true; };
  relaunch.app._seamlessRelaunch = () => assert.fail("privacy must use an in-place relaunch");
  relaunch.app._relaunchTransport = index => backend.launchApp("native", "1", { index, others_off: true });
  await relaunch.runTo(300);
  assert.equal(relaunch.app._lastStreamingSettings.others_off, false);
  relaunch.app._restoreLiveQuality();
  await relaunch.app._seamlessRelaunch(2);
  assert.equal(relaunch.app._lastStreamingSettings.others_off, false);
  assert.equal(launchSettings[0].others_off, false);
  assert.equal(launchSettings[0].index, 2);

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

async function checkStreamInput() {
  const sent = [], pads = [], keys = [], launches = [];
  const sim = setup({
    context: { controllerOs: "macos", remoteOs: "windows" },
    appBindings: { navigator: { mediaDevices: { getUserMedia() {} } } },
  });
  const el = id => sim.elements.get(id);
  const view = {
    _firstFrameRendered: true, _appleKeyboard: true, webrtc: { send: msg => sent.push({ ...msg }) },
    handleKeyDown(e) {
      e.preventDefault();
      keys.push([e.key, e.code, e.keyCode, e.ctrlKey, e.metaKey, e.getModifierState("Control")]);
    },
    handleKeyUp(e) { keys.push([e.key, e.code, e.keyCode, e.ctrlKey, e.metaKey]); },
    _holdPads: source => pads.push("hold " + source),
    _releasePads: source => pads.push("release " + source)
  };
  await sim.runTo(300);
  sim.app._startStreamView(view);
  await sim.runTo(600);
  const cmd = {
    key: "Meta", code: "MetaRight", keyCode: 92, metaKey: true, ctrlKey: false,
    getModifierState(name) { return name === "Meta"; },
    preventDefault() { this.prevented = true; }
  };
  view.handleKeyDown(cmd);
  assert.deepEqual(keys.pop(), ["Meta", "MetaRight", 92, false, true, false]);
  el("hl-cap-keys").onclick();
  assert.equal(el("hl-keys").hidden, false);
  el("hl-swap").checked = true;
  el("hl-swap").onchange();
  view.handleKeyDown(cmd);
  assert.deepEqual(keys.pop(), ["Control", "ControlRight", 17, true, false, true]);
  view.handleKeyDown({ ...cmd, key: "a", code: "KeyA", keyCode: 65 });
  assert.deepEqual(keys.pop(), ["a", "KeyA", 65, true, false, true]);
  view.handleKeyUp({ ...cmd, metaKey: false });
  assert.deepEqual(keys.pop(), ["Control", "ControlRight", 17, false, false]);
  view.handleKeyUp({ key: "Control", code: "ControlLeft", metaKey: false, ctrlKey: false });
  assert.deepEqual(keys.pop(), ["Meta", "MetaLeft", 91, false, false]);
  el("hl-cap-cad").onclick();
  assert.equal(el("hl-keys").hidden, true);
  assert.deepEqual(sent.pop(), { type: "secureattention" });
  el("hl-cap-keys").onclick();
  el("hl-cap-tab").onclick();
  assert.deepEqual(sent.splice(0).map(m => [m.type, m.keyCode, m.altKey]), [
    ["keydown", 18, true], ["keydown", 9, true], ["keyup", 9, true], ["keyup", 18, false]
  ]);
  el("hl-cap-keys").onclick();
  await el("hl-cap-lock").onclick();
  assert.equal(sim.actions.at(-1), "lock_remote");

  const bar = el("hl-ime-bar"), ime = el("hl-ime");
  el("hl-cap-ime").onclick();
  assert.equal(bar.hidden, false);
  assert.equal(ime.focused, true);
  const enter = { key: "Enter", stopPropagation() {}, preventDefault() {} };
  ime.oncompositionstart();
  ime.value = "zhongwen";
  bar.onkeydown(enter);
  assert.equal(sent.length, 0);
  ime.value = "中文输入";
  ime.oncompositionend({ data: ime.value });
  await sim.runTo(610);
  assert.equal(sent.length, 0);
  assert.equal(ime.value, "中文输入");
  bar.onkeydown({ ...enter, isComposing: true });
  bar.onkeydown({ ...enter, keyCode: 229 });
  assert.equal(sent.length, 0);
  assert.equal(ime.value, "中文输入");
  ime.value += "。";
  bar.onkeydown(enter);
  assert.equal(ime.value, "");
  ime.value = "日本語 한글 🌙";
  bar.onkeydown(enter);
  assert.deepEqual(sent, [{ type: "textinput", text: "中文输入。" }, { type: "textinput", text: "日本語 한글 🌙" }]);
  assert.equal(ime.value, "");
  el("hl-ime-close").onclick();
  assert.equal(bar.hidden, true);

  sim.app._lastStreamingSettings = {};
  const backend = { launchApp: async (_, id, opts) => { launches.push(opts); return {}; } };
  sim.configure(backend);
  sim.app._seamlessRelaunch = () => backend.launchApp("host", "1", sim.app._lastStreamingSettings);
  el("hl-cap-host").onclick();
  assert.equal(el("hl-sp-mic").checked, false);
  assert.equal(el("hl-sp-gamepad").checked, true);
  el("hl-sp-mic").checked = true;
  el("hl-sp-gamepad").checked = false;
  await el("hl-sp-apply").onclick();
  assert.equal(launches.length, 1);
  assert.equal(launches[0].mic_enabled && launches[0].mic && launches[0].mic_chosen, true);
  assert.equal(launches[0].gamepad_enabled, false);
  assert.deepEqual(pads, ["hold homelook"]);
  const restored = setup({ storage: sim.storage });
  restored.elements.get("hl-cap-host").onclick();
  assert.equal(restored.elements.get("hl-sp-mic").checked, true);
  assert.equal(restored.elements.get("hl-sp-gamepad").checked, false);
  assert.equal(restored.elements.get("hl-swap").checked, true);
  const settings = JSON.parse(sim.storage.get("mw-streaming-settings"));
  assert.equal(settings.mic && settings.mic_enabled && settings.mic_chosen, true);
  assert.equal(settings.gamepad_enabled, false);
  // The old view is still visible while the new microphone leg starts.
  await sim.runTo(1700);
  assert.doesNotMatch(el("hl-toast").textContent, /麦克风透传失败/);
  const micCalls = [], permission = deferred();
  const mic = { state: "muted", async setMuted(muted) {
    micCalls.push(muted);
    if (!muted) await permission.promise;
    this.state = muted ? "muted" : "live";
    return !muted;
  } };
  sim.app._startStreamView({ _mic: mic, _releasePads: view._releasePads,
    _holdPads: source => pads.push("new " + source) });
  await sim.runTo(2800);
  assert.deepEqual(micCalls, []);
  sim.app.streamView._firstFrameRendered = true;
  await sim.runTo(4200);
  assert.deepEqual(micCalls, [false]);
  assert.equal(el("hl-sp-mic").indeterminate, true);
  permission.resolve();
  await sim.runTo(5600);
  el("hl-cap-host").onclick();
  assert.equal(el("hl-sp-mic").checked, true);
  assert.equal(el("hl-sp-mic").indeterminate, false);
  assert.equal(el("hl-mic-state").textContent, "麦克风透传中");
  el("hl-sp-gamepad").checked = true;
  await el("hl-sp-apply").onclick();
  assert.deepEqual(pads, ["hold homelook", "new homelook", "release homelook"]);
  assert.equal(launches.length, 1);
  mic.state = "muted";
  await sim.runTo(7000);
  assert.deepEqual(micCalls, [false]);
  assert.equal(el("hl-sp-mic").checked, false);
}

async function checkMicrophoneRecovery() {
  const storage = new Map([["mw-hl-input", '{"mic":true}']]);
  const sim = setup({ storage });
  const el = id => sim.elements.get(id);
  await sim.runTo(300);
  let attempts = 0;
  const denied = { state: "muted", async setMuted(muted) {
    attempts++;
    this.state = "denied";
    return false;
  } };
  sim.app._startStreamView({ _firstFrameRendered: true, _mic: denied });
  await sim.runTo(2000);
  el("hl-cap-host").onclick();
  assert.equal(attempts, 1);
  assert.equal(el("hl-sp-mic").checked, false);
  assert.equal(el("hl-sp-mic").indeterminate, false);
  assert.match(el("hl-toast").textContent, /麦克风权限/);
  const pending = deferred();
  sim.app._startStreamView({ _firstFrameRendered: true, _mic: { setMuted: () => pending.promise } });
  await sim.runTo(3200);
  assert.equal(el("hl-sp-mic").indeterminate, true);
  const calls = [];
  sim.app._micUplink = { async setMuted(value) { calls.push(value); return !value; } };
  sim.app._startStreamView({ _firstFrameRendered: true });
  await sim.runTo(4300);
  pending.reject(new Error("old stream"));
  await new Promise(setImmediate);
  assert.equal(el("hl-sp-mic").checked, true);
  assert.equal(el("hl-sp-mic").indeterminate, false);
  storage.set("mw-hl-input", '{"mic":false}');
  sim.emit("storage", { key: "mw-hl-input" });
  assert.equal(el("hl-sp-mic").checked, false);
  await sim.runTo(5600);
  assert.deepEqual(calls, [false, true]);
  sim.app._micUplink = null;
  storage.set("mw-hl-input", '{"mic":true}');
  sim.emit("storage", { key: "mw-hl-input" });
  sim.app._startStreamView({ _firstFrameRendered: true, _mic: {
    async setMuted() { throw new Error("device lost"); }
  } });
  await sim.runTo(6800);
  assert.equal(el("hl-sp-mic").checked, false);
  assert.match(el("hl-toast").textContent, /麦克风透传失败/);
  const request = deferred(), toggles = [];
  sim.app._startStreamView({ _firstFrameRendered: true, _mic: {
    setMuted(value) { toggles.push(value); return value ? false : request.promise; }
  } });
  await sim.runTo(8000);
  storage.set("mw-hl-input", '{"mic":false}');
  sim.emit("storage", { key: "mw-hl-input" });
  request.resolve(true);
  await new Promise(setImmediate);
  assert.deepEqual(toggles, [false, true]);
  assert.equal(el("hl-sp-mic").checked, false);
}

async function checkSharedInputs() {
  const storage = new Map([["mw-hl-input", '{"extra":7}']]);
  const main = setup({ storage, appBindings: { navigator: { mediaDevices: { getUserMedia() {} } } } });
  const split = setup({ storage, search: "?hl_slot=1&hl_display=1" });
  const prefs = () => JSON.parse(storage.get("mw-hl-input"));
  const settings = () => JSON.parse(storage.get("mw-streaming-settings"));
  const holds = [];
  let released = 0;
  await main.runTo(300);
  main.app._lastStreamingSettings = {};
  main.app._startStreamView({
    _firstFrameRendered: true, _releaseAllPhysKeys() { released++; },
    _holdPads: source => holds.push(source), _releasePads: source => holds.push("-" + source)
  });
  main.app._standbyView = { _holdPads: source => holds.push("standby " + source) };
  const el = id => main.elements.get(id);
  el("hl-cap-host").onclick();
  // Both windows opened before either edit. Delay delivery of the storage event.
  const swap = split.elements.get("hl-swap");
  swap.checked = true;
  swap.onchange();
  assert.deepEqual(prefs(), { extra: 7, swap: true });
  storage.set("mw-streaming-settings", JSON.stringify({ ...settings(), mic: true, other: 42 }));
  el("hl-sp-gamepad").checked = false;
  await el("hl-sp-apply").onclick();
  assert.deepEqual(prefs(), { extra: 7, swap: true, gamepad: false });
  assert.equal(settings().gamepad_enabled, false);
  assert.equal(settings().mic, true);
  assert.equal(settings().other, 42);
  assert.equal(el("hl-swap").checked, true);
  assert.equal(released, 1);
  // A stale window changing swap must not revert the gamepad preference.
  swap.checked = false;
  swap.onchange();
  assert.deepEqual(prefs(), { extra: 7, swap: false, gamepad: false });
  main.emit("storage", { key: "mw-hl-input", newValue: '{"swap":true}' });
  assert.equal(el("hl-swap").checked, false);
  assert.equal(released, 2);
  assert.deepEqual(holds, ["homelook", "standby homelook"]);
  split.elements.get("hl-cap-host").onclick();
  split.elements.get("hl-sp-gamepad").checked = true;
  await split.elements.get("hl-sp-apply").onclick();
  main.emit("storage", { key: "mw-hl-input" });
  assert.equal(el("hl-sp-gamepad").checked, true);
  assert.equal(main.app._lastStreamingSettings.gamepad_enabled, true);
  assert.equal(holds.at(-1), "-homelook");
  main.app._standbyView = null;
  main.app._seamlessRelaunch = () => {};
  el("hl-cap-host").onclick();
  el("hl-sp-mic").checked = true;
  split.elements.get("hl-cap-host").onclick();
  split.elements.get("hl-sp-gamepad").checked = false;
  await split.elements.get("hl-sp-apply").onclick();
  await el("hl-sp-apply").onclick();
  assert.deepEqual(prefs(), { extra: 7, swap: false, gamepad: false, mic: true });
  assert.equal(settings().gamepad_enabled, false);
  assert.equal(settings().other, 42);
  assert.equal(settings().mic_enabled, true);
  split.emit("storage", { key: "mw-hl-input" });
  assert.equal(split.elements.get("hl-sp-mic").indeterminate, true);
}

async function checkStreamTransfers() {
  const sent = [], transfers = [], writes = [];
  const png = { type: "image/png", size: 16 * 1024 * 1024 };
  const item = { types: ["image/png"], getType: async () => png };
  const sim = setup({
    context: { windowToken: "window-test" },
    appBindings: {
      ClipboardItem: class { constructor(data) { this.data = data; } },
      navigator: { clipboard: { read: async () => [item], write: async ([image]) => writes.push(await image.data["image/png"]) } }
    },
    onAction: ({ action }) => action === "read_clipboard" ? { ok: true, text: "纯文本" } : undefined,
    onTransfer(url, opts) {
      transfers.push({ url, ...opts });
      return { ok: true, status: 200, json: async () => ({ ok: true }), blob: async () => png };
    }
  });
  await sim.runTo(300);
  const view = { _firstFrameRendered: true, _clipboardEnabled: true,
    webrtc: { send: msg => sent.push({ ...msg }) }, _applyHostClipboard() {} };
  sim.app._startStreamView(view);
  await sim.runTo(600);
  const file = { name: "报告 + & #.pdf", size: 5 }, other = { name: "b", size: 0 };
  const drag = { dataTransfer: { types: ["Files"], files: [file, other] },
    preventDefault() { this.blocked = true; }, stopPropagation() {} };
  sim.emit("dragover", drag);
  assert.equal(sim.elements.get("hl-drop").hidden, false);
  assert.equal(drag.dataTransfer.dropEffect, "copy");
  await sim.emit("drop", drag);
  assert.equal(drag.blocked, true);
  assert.equal(sim.elements.get("hl-drop").hidden, true);
  assert.deepEqual(transfers.map(t => [t.method, t.url, t.body]), [
    ["POST", "/homelook/file-upload?name=" + encodeURIComponent(file.name), file],
    ["POST", "/homelook/file-upload?name=b", other]
  ]);
  const toast = sim.elements.get("hl-toast");
  assert.equal(toast.textContent, "已发送 b 到被控端下载目录");
  const paste = { clipboardData: { items: [{ type: "image/png", getAsFile: () => png }] },
    preventDefault() { this.blocked = true; }, stopImmediatePropagation() {} };
  view._pendingPasteKey = { code: "KeyV" };
  await sim.emit("paste", paste);
  assert.equal(paste.blocked, true);
  assert.equal(view._pendingPasteKey, null);
  assert.equal(view._suppressPasteKeyUpCode, "KeyV");
  assert.deepEqual(sent.pop(), { type: "clipboardpaste", text: "", injectCtrl: true });
  await sim.emit("paste", { ...paste, clipboardData: { files: [{ ...png, size: png.size + 1 }] } });
  assert.match(toast.textContent, /16 MB/);
  await sim.elements.get("hl-image-send").onclick();
  await sim.elements.get("hl-image-read").onclick();
  assert.deepEqual(writes, [png]);
  assert.deepEqual(transfers.slice(2).map(t => [t.method, t.url, t.body]), [
    ["POST", "/homelook/clipboard-image", png], ["POST", "/homelook/clipboard-image", png],
    ["GET", "/homelook/clipboard-image", undefined]
  ]);
  assert.ok(transfers.every(t => t.headers["X-HomeLook-Window"] === "window-test"));
  sim.emit("paste", { clipboardData: { items: [{ type: "text/plain" }] } });
  await sim.elements.get("hl-cap-clip").onclick();
  assert.deepEqual(sent.pop(), { type: "clipboardpaste", text: "纯文本", injectCtrl: true });
  view._applyHostClipboard("从远端复制");
  assert.equal(sim.requests.at(-1).text, "从远端复制");
}

async function checkStreamSettings() {
  const requested = [];
  let hdrSupported = false;
  const legacySettings = { ...JSON.parse(defaultContext).rawStreamSettings, quality_preset: "auto", bitrate_mbps: 150 };
  const sim = setup({
    context: { rawStreamSettings: legacySettings },
    appBindings: {
      CODEC_AUTO: "auto",
      autoLaunchCodec: () => "h264",
      hdrClientCapability: async () => ({ ok: hdrSupported }),
      chroma444ClientCapability: async () => ({ hevc: false, h264: false, decode: false }),
      chroma444Codec: (codec, cap) => cap[codec] ? codec : null,
    },
    onAction({ action, settings, scaleMode }) {
      if (action === "window_state" || action === "first_frame") return { ok: true };
      if (action === "save_scale_mode") {
        requested.push({ action, scaleMode });
        return { ok: true, scaleMode };
      }
      assert.equal(action, "save_stream_settings");
      requested.push(settings);
      const moonlight = {
        ...(settings.quality_preset === "custom" ? customCbrSettings : {}),
        stream_fps: settings.fps,
        video_codec: settings.video_codec,
        hdr_enabled: settings.hdr,
        chroma_444_enabled: settings.chroma_444,
      };
      return { ok: true, streamSettings: settings, moonlight };
    }
  });
  const media = { getBoundingClientRect: () => ({ left: 5, top: 6, width: 1400, height: 900 }) };
  const containRect = { left: 5, top: 56, width: 1400, height: 800 };
  let invalidated = 0, refocused = 0, relaunches = 0;
  sim.app._seamlessRelaunch = () => { relaunches++; };
  sim.app._lastStreamHost = { backendType: "native" };
  sim.app._lastStreamingSettings = { stream_fps: 60 };
  sim.app._degradeOverrides = { stream_height: 720 };
  await sim.runTo(300);
  const badge = sim.elements.get("hl-cap-status");
  assert.equal(badge.textContent, "配置 HEVC · 路径未知 · CBR 60M");
  const view = {
    _firstFrameRendered: true, videoEl: media, videoCodec: "video/H.264",
    _computeMediaRect: () => containRect,
    _invalidateMediaRect: () => invalidated++,
    _refocusCapture: () => refocused++
  };
  sim.app._startStreamView(view);
  await sim.runTo(600);
  assert.equal(view._computeMediaRect(media), containRect);
  const host = sim.elements.get("hl-cap-host");
  assert.equal(badge.textContent, "实况 H.264 · 路径未知 · CBR 60M");
  assert.match(host.title, /实况 H\.264 .*配置 HEVC · CBR 60M/);
  const popover = sim.elements.get("hl-stream-popover");
  const quality = sim.elements.get("hl-sp-quality");
  const bitrate = sim.elements.get("hl-sp-bitrate");
  const markup = sim.elements.get("homelook-capsule-zone").innerHTML;
  const options = markup.match(/<select id="hl-sp-quality">([\s\S]*?)<\/select>/)[1];
  assert.deepEqual([...options.matchAll(/<option value="([^"]+)">([^<]+)<\/option>/g)].map(([, value, label]) => [value, label]), [
    ["smooth", "流畅 20M"], ["hd", "高清 40M"], ["original", "原画 60M"], ["custom", "自定义 (CBR)"],
  ]);
  assert.equal(bitrate.max, "120");
  const scale = sim.elements.get("hl-sp-scale");
  const fps = sim.elements.get("hl-sp-fps");
  const apply = sim.elements.get("hl-sp-apply");
  host.onclick();
  assert.equal(popover.hidden, false);
  assert.equal(quality.value, "original");
  assert.equal(bitrate.value, "120");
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
  quality.value = "custom";
  quality.onchange();
  assert.equal(sim.elements.get("hl-sp-bitrate-field").hidden, false);
  bitrate.value = "100";
  await apply.onclick();
  const storedSettings = () => JSON.parse(sim.storage.get("mw-streaming-settings"));
  assert.equal(requested[2].bitrate_mbps, 100);
  assert.equal(storedSettings().stream_bitrate, 100000);
  assert.equal(storedSettings().stream_bitrate_auto, false);
  assert.equal(badge.textContent, "实况 H.264 · 路径未知 · CBR 100M");

  const relaunch = deferred();
  sim.app._seamlessRelaunch = () => relaunch.promise;
  const notices = [];
  sim.window.__HOMELOOK_ON_DOWNGRADE__ = reasons => notices.push([...reasons]);
  host.onclick();
  sim.elements.get("hl-sp-hdr").checked = true;
  sim.elements.get("hl-sp-chroma").checked = true;
  const applying = apply.onclick();
  await new Promise(setImmediate);
  const toast = sim.elements.get("hl-toast");
  assert.equal(toast.textContent, "正在应用串流参数并重连");
  assert.equal(storedSettings().hdr_enabled, false);
  assert.equal(storedSettings().chroma_444_enabled, false);
  assert.equal(Object.hasOwn(storedSettings(), "_hlDowngrades"), false);
  assert.equal(notices.length, 1);
  assert.equal(notices[0].length, 2);
  relaunch.resolve();
  await applying;
  assert.equal(toast.textContent, notices[0].join("；"));
  assert.match(toast.textContent, /回退至 SDR.*回退至 4:2:0/);
  await sim.runTo(5000);
  assert.equal(toast.hidden, false);
  await sim.runTo(5100);
  assert.equal(toast.hidden, true);

  sim.app._seamlessRelaunch = async () => { throw new Error("reconnect failed"); };
  host.onclick();
  fps.value = "60";
  await apply.onclick();
  assert.equal(notices.length, 2);
  assert.equal(toast.textContent, `串流设置已保存，重新连接失败（${notices[1].join("；")}）`);

  hdrSupported = true;
  const autoSettings = { hdr_enabled: true, video_codec: "auto" };
  await sim.window.__HOMELOOK_CLAMP_STREAM_SETTINGS__(autoSettings, sim.app._lastStreamHost, sim.app);
  assert.equal(autoSettings.hdr_enabled, false);
  assert.deepEqual(notices[2], ["当前自动编码不支持 HDR，已回退至 SDR"]);

  // A successful standby /start says nothing about presentation or the granted format.
  sim.app._seamlessRelaunch = async () => {
    sim.app._standbyView = { _firstFrameRendered: false, _hdrEnabled: false };
  };
  host.onclick();
  fps.value = "120";
  await apply.onclick();
  await sim.runTo(5600);
  assert.equal(toast.textContent, "正在应用串流参数并重连");
  sim.app._standbyView = null;
  await sim.runTo(5800);
  assert.match(toast.textContent, /重新连接失败.*4:4:4/);
  host.onclick();
  fps.value = "144";
  await apply.onclick();
  sim.app.streamView = sim.app._standbyView;
  sim.app._standbyView = null;
  sim.app.streamView._firstFrameRendered = true;
  await sim.runTo(6100);
  assert.match(toast.textContent, /4:4:4.*HDR.*回退至 SDR/);
}

async function checkFirstFrameAndNotices() {
  const raw = { ...JSON.parse(defaultContext).rawStreamSettings, hdr: true, chroma_444: true };
  const sim = setup({ context: { rawStreamSettings: raw } });
  await sim.runTo(300);
  const view = sim.view("webrtc-media-udp", true);
  view.canvas = { width: 1920, height: 1080 };
  view._hdrEnabled = view._yuv444 = false;
  sim.app._lastStreamingSettings = { hdr_enabled: true, chroma_444_enabled: true };
  sim.app._startStreamView(view);
  await sim.runTo(1000);
  assert.equal(sim.hidden(), false);
  let present;
  view._firstFrameRendered = false;
  view.videoEl = { readyState: 2, videoWidth: 1920, videoHeight: 1080, paused: false,
    requestVideoFrameCallback(callback) { present = callback; return 1; } };
  await sim.runTo(2000);
  assert.ok(!sim.actions.includes("first_frame"));
  assert.equal(sim.hidden(), false);
  const toast = sim.elements.get("hl-toast");
  assert.equal(toast.hidden, true);
  await sim.runTo(2101);
  assert.ok(!sim.actions.includes("first_frame"));
  present();
  await sim.runTo(2150);
  assert.equal(sim.hidden(), true);
  assert.match(toast.textContent, /HDR.*回退至 SDR.*4:4:4.*回退至 4:2:0/);
  const notice = toast.textContent;
  sim.elements.get("hl-cap-host").onclick();
  sim.elements.get("hl-sp-scale").value = "fill";
  await sim.elements.get("hl-sp-apply").onclick();
  assert.equal(toast.textContent, notice);
  await sim.runTo(6600);
  assert.equal(toast.hidden, false);
  await sim.runTo(6601);
  assert.equal(toast.hidden, true);
  assert.equal(sim.actions.filter(a => a === "first_frame").length, 1);

  const split = setup({ search: "?hl_display=1&hl_slot=1" });
  await split.runTo(300);
  split.app._startStreamView({ _firstFrameRendered: true });
  await split.runTo(600);
  assert.equal(split.hidden(), true);
  assert.ok(!split.actions.includes("first_frame"));
}

async function checkSmartNetwork() {
  function network({ path, custom = false, tunnel = false } = {}) {
    const link = { type: "host", rtt: 0.03, loss: 0, received: 0, lost: 0, path };
    const rates = [];
    const pc = {
      async getStats() {
        link.received += 100 - link.loss;
        link.lost += link.loss;
        return new Map([
          ["transport", { type: "transport", selectedCandidatePairId: "used" }],
          ["used", { type: "candidate-pair", currentRoundTripTime: link.rtt, localCandidateId: "l", remoteCandidateId: "r" }],
          ["unused", { type: "candidate-pair", nominated: true, state: "succeeded", localCandidateId: "turn" }],
          ["turn", { candidateType: "relay" }],
          ["l", { candidateType: "host" }],
          ["r", { candidateType: link.type, address: tunnel ? "127.0.0.1" : "192.168.0.1" }],
          ["audio", { type: "inbound-rtp", kind: "audio", codecId: "opus" }],
          ["video", { id: "v", type: "inbound-rtp", mediaType: "video", codecId: "codec",
            packetsReceived: link.received, packetsLost: link.lost }],
          ["codec", { type: "codec", mimeType: "video/AV1" }]
        ]);
      }
    };
    const raw = JSON.parse(defaultContext).rawStreamSettings;
    if (custom) Object.assign(raw, { quality_preset: "custom", bitrate_mbps: 100 });
    const backend = {
      async launchApp(host, id, settings) {
        rates.push(settings.stream_bitrate);
        return { status: "streaming" };
      }
    };
    const sim = setup({
      context: { rawStreamSettings: raw, route: { path }, tunnel },
      onAction: ({ action }) => action === "tunnel_status" ? { ok: true, route: { path: link.path } } : undefined,
      launch: app => app._relaunchTransport(0)
    });
    sim.configure(backend);
    sim.app._lastStreamingSettings = { stream_bitrate: custom ? 100000 : 60000, stream_bitrate_auto: false };
    sim.app._createStreamView = () => ({ _firstFrameRendered: true, videoCodec: "h264", webrtc: { pc } });
    sim.app._relaunchTransport = async function() {
      const result = await backend.launchApp("native", "1", this._lastStreamingSettings);
      this._startStreamView(this._createStreamView(result));
    };
    return { ...sim, rates, link, badge: sim.elements.get("hl-cap-status") };
  }

  const direct = network();
  await direct.runTo(1000);
  assert.equal(direct.badge.textContent, "实况 AV1 · 直连 · CBR 60M");
  assert.deepEqual(direct.rates, [60000]);
  direct.link.type = "relay";
  await direct.runTo(4000);
  assert.deepEqual(direct.rates, [60000, 24000]);
  assert.equal(direct.badge.textContent, "实况 AV1 · 中继自适应 24M");
  assert.match(direct.elements.get("hl-cap-host").title, /配置 HEVC · CBR 60M/);
  direct.link.type = "srflx";
  await direct.runTo(8500);
  assert.deepEqual(direct.rates, [60000, 24000, 60000]);

  const relay = network({ path: "relay", tunnel: true });
  await relay.runTo(5000);
  assert.deepEqual(relay.rates, [24000]);
  assert.equal(relay.app._lastStreamingSettings.stream_bitrate, 60000);
  assert.match(relay.badge.textContent, /中继自适应 24M/);
  relay.link.path = "p2p";
  await relay.runTo(8500);
  assert.deepEqual(relay.rates, [24000, 60000]);
  assert.match(relay.badge.textContent, /直连 · CBR 60M/);

  for (const metric of ["loss", "rtt"]) {
    const weak = network();
    await weak.runTo(1000);
    weak.link[metric] = metric === "loss" ? 8 : 0.21;
    await weak.runTo(5000);
    assert.deepEqual(weak.rates, [60000]);
    await weak.runTo(8000);
    assert.deepEqual(weak.rates, [60000, 24000]);
    assert.match(weak.badge.textContent, /直连 · 弱网自适应 24M/);
    weak.link.loss = 0;
    weak.link.rtt = 0.03;
    await weak.runTo(20500);
    assert.deepEqual(weak.rates, [60000, 24000, 60000]);
  }
  const custom = network({ path: "relay", custom: true, tunnel: true });
  custom.link.rtt = 0.4;
  await custom.runTo(10000);
  assert.deepEqual(custom.rates, [100000]);
  assert.match(custom.badge.textContent, /中继 · CBR 100M/);

  const explicitCustom = network({ path: "relay", tunnel: true });
  explicitCustom.app._lastStreamingSettings.quality_preset = "custom";
  await explicitCustom.runTo(6000);
  assert.deepEqual(explicitCustom.rates, [60000]);
  for (const succeed of [true, false]) {
    const flaky = network();
    await flaky.runTo(1000);
    const relaunch = flaky.app._relaunchTransport;
    let attempts = 0;
    flaky.app._relaunchTransport = function() {
      attempts++;
      if (attempts === 1) throw Error("temporary failure");
      if (succeed && attempts === 3) return relaunch.call(this);
      // A resolved promise can also leave the old view in place.
    };
    flaky.link.type = "relay";
    await flaky.runTo(7000);
    assert.equal(attempts, 2);
    await flaky.runTo(40000);
    assert.equal(attempts, succeed ? 3 : 4);
    assert.deepEqual(flaky.rates, succeed ? [60000, 24000] : [60000]);
  }
}

async function checkReconnect() {
  const track = { kind: "video", readyState: "live" };
  const soft = setup();
  await soft.runTo(300);
  soft.app._startStreamView({ _firstFrameRendered: true, webrtc: { pc: { getReceivers: () => [{ track }] } } });
  await soft.runTo(600);
  let attempts = 0;
  soft.app._relaunchTransport = () => {
    if (++attempts === 1) throw Error("dropped");
    soft.app._startStreamView(soft.view("webrtc-media-udp", true));
  };
  track.readyState = "ended";
  await soft.runTo(3000);
  assert.equal(attempts, 2);
  assert.equal(soft.hidden(), false);
  assert.ok(!soft.actions.includes("reprobe_handshake"));
  soft.app.streamView._firstFrameRendered = true;
  await soft.runTo(3500);
  assert.equal(soft.hidden(), true);
  assert.deepEqual(soft.actions, ["window_state", "first_frame"]);

  const times = [];
  let allow = false;
  const sim = setup({
    launch: app => app._startStreamView({ _firstFrameRendered: true, webrtc: { pc: { connectionState: "connected" } } }),
    onAction({ action }, now) {
      if (action === "reprobe_handshake") {
        times.push(now);
        return { ok: allow };
      }
    }
  });
  await sim.runTo(600);
  let failed = 0;
  sim.app._relaunchTransport = async () => { failed++; throw Error("offline"); };
  sim.app.streamView.webrtc.pc.connectionState = "failed";
  await sim.runTo(3600);
  assert.equal(failed, 2);
  assert.equal(times.length, 2);
  assert.equal(sim.hidden(), false);
  assert.equal(sim.elements.get("hl-veil-title").textContent, "正在重连隧道...");
  const retry = sim.elements.get("hl-btn-retry");
  assert.equal(retry.textContent, "立即重连");
  assert.equal(sim.elements.get("hl-btn-close").textContent, "断开");
  await sim.runTo(7500);
  assert.equal(times.length, 4);
  assert.ok(times[2] - times[1] >= 1000 && times[3] - times[2] >= 2000);
  assert.ok(!sim.actions.includes("close"));
  allow = true;
  retry.onclick();
  await sim.runTo(8200);
  assert.equal(times.length, 5);
  assert.equal(sim.hidden(), true);
  assert.deepEqual(sim.launches, ["1", "1"]);
  assert.ok(!sim.actions.includes("close"));
  assert.equal(sim.actions.filter(action => action === "first_frame").length, 1);

  const ws = setup({ launch: app => app._startStreamView({ _firstFrameRendered: true, webrtc: { ws: { readyState: 1 } } }) });
  await ws.runTo(600);
  ws.app.streamView.webrtc.ws.readyState = 3;
  await ws.runTo(2200);
  assert.deepEqual(ws.actions, ["window_state", "first_frame", "reprobe_handshake"]);
  assert.deepEqual(ws.launches, ["1", "1"]);
  assert.equal(ws.hidden(), true);

  const tunnel = setup({
    context: { tunnel: true },
    launch(app) { app._startStreamView({ _firstFrameRendered: true }); },
    onAction({ action }) {
      if (action === "tunnel_status") return { ok: false, tunnelDown: true };
      if (action === "reprobe_handshake") return { ok: false };
    }
  });
  await tunnel.runTo(900);
  assert.equal(tunnel.hidden(), false);
  assert.equal(tunnel.elements.get("hl-veil-title").textContent, "正在重连隧道...");
  await tunnel.runTo(2000);
  assert.deepEqual(tunnel.actions, ["window_state", "first_frame", "tunnel_status", "reprobe_handshake"]);
  await tunnel.elements.get("hl-btn-close").onclick();
  await tunnel.runTo(30000);
  assert.equal(tunnel.actions.at(-1), "close");
  assert.equal(tunnel.actions.filter(a => a === "reprobe_handshake").length, 1);
}

async function checkRecoveryGuards() {
  for (const defaultPrivacyMode of [false, true]) {
    const confirmation = deferred();
    let checks = 0, launches = 0;
    const sim = setup({
      context: { defaultPrivacyMode, rawStreamSettings: { hdr: true, chroma_444: true } },
      launch(app) {
        const supported = ++launches === 1;
        app._startStreamView({ _firstFrameRendered: true, webrtc: { ws: { readyState: 1 } },
          _hdrEnabled: supported, _yuv444: supported });
      },
      onAction({ action }) {
        if (action !== "set_privacy_curtain" || ++checks === 1) return;
        return checks === 2 ? { ok: true, curtainActive: false } : confirmation.promise;
      }
    });
    await sim.runTo(600);
    if (!defaultPrivacyMode) await sim.elements.get("hl-cap-privacy").onclick();
    sim.app.streamView.webrtc.ws.readyState = 3;
    await sim.runTo(3500);
    assert.equal(checks, 3);
    assert.deepEqual(sim.launches, ["1"]);
    assert.equal(sim.hidden(), false);
    confirmation.resolve({ ok: true, curtainActive: true, privacyGen: 3 });
    await new Promise(setImmediate);
    await sim.runTo(4000);
    assert.deepEqual(sim.launches, ["1", "1"]);
    assert.equal(sim.hidden(), true);
    const toast = sim.elements.get("hl-toast");
    assert.match(toast.textContent, /HDR.*4:4:4/);
    await sim.runTo(10000);
    assert.equal(toast.hidden, true);
    assert.equal(sim.actions.filter(action => action === "first_frame").length, 1);
  }

  for (const failure of ["timeout", "transport"]) {
    let lateFrame, cancelled = 0;
    const failed = { _firstFrameRendered: false, videoEl: {
      requestVideoFrameCallback(callback) { lateFrame = callback; return 7; },
      cancelVideoFrameCallback(handle) { cancelled = handle; }
    }};
    const replacement = { _firstFrameRendered: false };
    let attempts = 0;
    const sim = setup({
      launch: app => app._startStreamView({ _firstFrameRendered: true, webrtc: { pc: {} } })
    });
    failed.quit = () => sim.stopped.push("failed view");
    sim.app._onTransportFailed = () => assert.fail("unguarded transport failure");
    sim.app._relaunchTransport = function() {
      this._startStreamView(++attempts === 1 ? failed : replacement);
    };
    await sim.runTo(600);
    sim.app.streamView.webrtc.pc.connectionState = "failed";
    await sim.runTo(1800);
    assert.equal(sim.app.streamView, failed);
    if (failure === "transport") {
      sim.app._onTransportFailed("offline");
      failed._firstFrameRendered = true;
    }
    const afterRetry = failure === "timeout" ? 15000 : 3000;
    await sim.runTo(afterRetry);
    assert.equal(attempts, 2);
    assert.deepEqual(sim.stopped, ["failed view"]);
    assert.equal(cancelled, 7);
    failed._firstFrameRendered = true;
    lateFrame();
    sim.app._startStreamView(failed);
    await sim.runTo(afterRetry + 300);
    assert.equal(sim.app.streamView, replacement);
    assert.equal(sim.hidden(), false);
    replacement._firstFrameRendered = true;
    await sim.runTo(afterRetry + 600);
    assert.equal(sim.hidden(), true);
  }

  // A new handshake must not adopt a timed-out display launch or its late completion.
  const delayedStart = deferred();
  const abandoned = { _firstFrameRendered: false };
  const next = { _firstFrameRendered: false };
  let starts = 0;
  const hard = setup({
    async launch(app) {
      if (++starts === 1) {
        app._startStreamView({ _firstFrameRendered: true, webrtc: { ws: { readyState: 1 } } });
      } else if (starts === 2) {
        app._startStreamView(abandoned);
        await delayedStart.promise;
        app._startStreamView({ _firstFrameRendered: true });
      } else {
        app._startStreamView(next);
      }
    }
  });
  abandoned.quit = () => hard.stopped.push("retired");
  await hard.runTo(600);
  hard.app.streamView.webrtc.ws.readyState = 3;
  await hard.runTo(15000);
  assert.deepEqual(hard.launches, ["1", "1", "1"]);
  assert.equal(hard.stopped.filter(item => item === "retired").length, 1);
  abandoned._firstFrameRendered = true;
  delayedStart.resolve();
  await hard.runTo(15500);
  assert.equal(hard.app.streamView, next);
  assert.equal(hard.hidden(), false);
  next._firstFrameRendered = true;
  await hard.runTo(16000);
  assert.equal(hard.hidden(), true);

  for (const event of ["pagehide", "beforeunload"]) {
    const pending = deferred();
    const startup = setup({ launch: async app => {
      await pending.promise;
      app._startStreamView({ _firstFrameRendered: true });
    } });
    await startup.runTo(300);
    startup.emit(event);
    pending.resolve();
    await new Promise(setImmediate);
    await startup.runTo(60000);
    assert.deepEqual(startup.stopped, ["abort"]);
    assert.deepEqual(startup.actions, ["window_state"]);
    assert.equal(startup.app.streamView, null);

    const handshake = deferred();
    const lost = setup({
      launch: app => app._startStreamView({ _firstFrameRendered: true, webrtc: { ws: { readyState: 1 } } }),
      onAction: ({ action }) => action === "reprobe_handshake" ? handshake.promise : undefined
    });
    await lost.runTo(600);
    lost.app.streamView.webrtc.ws.readyState = 3;
    await lost.runTo(2000);
    lost.emit(event);
    handshake.resolve({ ok: true });
    await new Promise(setImmediate);
    await lost.runTo(60000);
    assert.deepEqual(lost.launches, ["1"]);
    assert.deepEqual(lost.actions, ["window_state", "first_frame", "reprobe_handshake"]);
  }

  const closeFailed = setup({ onAction: ({ action }) => action === "close" ? { ok: false } : undefined });
  await closeFailed.runTo(300);
  await closeFailed.elements.get("hl-cap-quit").onclick();
  assert.equal(closeFailed.elements.get("hl-veil-title").textContent, "窗口未能自动关闭");
  assert.deepEqual(closeFailed.keepaliveActions, ["close"]);
}

let simulationCompleted = false;
process.once("beforeExit", () => {
  if (!process.exitCode) assert.ok(simulationCompleted, "display simulation did not finish");
});
run().then(checkDisplayDetection).then(checkCurtainPrivacy).then(checkVirtualDisplay).then(checkWindowState)
  .then(checkPrivacyAcknowledgement).then(checkStreamSettings).then(checkStreamInput)
  .then(checkMicrophoneRecovery).then(checkSharedInputs).then(checkStreamTransfers)
  .then(checkFirstFrameAndNotices).then(checkSmartNetwork).then(checkReconnect).then(checkRecoveryGuards)
  .then(() => { simulationCompleted = true; })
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
        if let Some(code) = output.status.code() {
            println!("NODE_EXIT: {code}");
        }
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    }

    #[test]
    fn transfer_routes_require_window_token_and_sign_distinct_actions() {
        use reqwest::StatusCode as Status;
        let http = build_direct_http_client(Duration::from_secs(2)).unwrap();
        let path = CLIPBOARD_IMAGE_PATH;
        let auth = ("X-HomeLook-Window", "test-window");
        assert_eq!(Transfer::parse("GET", path, &[], auth.1).err(), Some(Status::FORBIDDEN));
        let large = (MAX_CLIPBOARD_IMAGE_BYTES + 1).to_string();
        assert_eq!(Transfer::parse("POST", path, &[auth, ("Content-Length", &large)], auth.1).err(),
            Some(Status::PAYLOAD_TOO_LARGE));
        for (method, action, length) in [("GET", "clipboard_image_get", "0"), ("POST", "clipboard_image_set", "16777216")] {
            let (route, _) = Transfer::parse(method, path, &[auth, ("Content-Length", length)], auth.1).unwrap();
            let req = route.request(&http, 49200, "test", "s1", 123).build().unwrap();
            assert_eq!(req.method().as_str(), method);
            let sig = sign_host_action("test", action, 123);
            assert_eq!(req.url().as_str(), format!("http://127.0.0.1:49200/api/clipboard/image?ts=123&sig={sig}&session=s1"));
        }
    }

    #[tokio::test]
    async fn forwards_binary_upload_with_digest_including_header_read_ahead() {
        let http = build_direct_http_client(Duration::from_secs(3)).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let data = b"\0\xff\r\n\r\nHi";
        let name = encode_uri_component("报告 + &.pdf");
        let target = format!("{FILE_UPLOAD_PATH}?name={name}&ts=0&session=other");
        let headers = [("X-HomeLook-Window", "local"), ("Content-Length", "8")];
        let (route, length) = Transfer::parse("POST", &target, &headers, "local").unwrap();
        let host = async {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut bytes = Vec::new();
            loop {
                assert_ne!(stream.read_buf(&mut bytes).await.unwrap(), 0);
                let Some(end) = find_double_crlf(&bytes) else { continue };
                if bytes.len() < end + 4 + data.len() { continue; }
                let head = std::str::from_utf8(&bytes[..end]).unwrap();
                let sig = sign_host_action("test", "file_upload", 123);
                assert!(head.starts_with(&format!("POST /api/files/upload?name={name}&ts=123&sig={sig}&session=s1 HTTP/1.1")));
                assert!(head.to_ascii_lowercase().contains(&format!("x-homelook-sha256: {}", hex::encode(Sha256::digest(data)))));
                assert!(!head.to_ascii_lowercase().contains("x-homelook-window"));
                assert_eq!(&bytes[end + 4..], data);
                stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}").await.unwrap();
                break;
            }
        };
        let request = || route.request(&http, port, "test", "s1", 123);
        let mut tail = &data[3..];
        let forward = route.forward(&mut tail, request, data[..3].to_vec(), length);
        let (body, ()) = tokio::time::timeout(Duration::from_secs(5), async { tokio::join!(forward, host) }).await.unwrap();
        assert_eq!(body.unwrap(), b"{}");
    }

    #[test]
    fn checks_target_route_and_vdd_refresh_bounds() {
        let peers = br#"[{"ipv4":"10.1.1.10","cost":"p2p"},{"ipv4":"10.1.1.1/24","cost":"Relay(2)","lat_ms":210}]"#;
        let route = parse_tunnel_route(peers, "10.1.1.1").unwrap();
        assert_eq!(route["path"], "relay");
        assert_eq!(route["rttMs"], 210);
        assert_eq!(parse_tunnel_route(peers, "10.1.1.10").unwrap()["path"], "direct");
        assert!(parse_tunnel_route(peers, "10.1.1.2").is_none());
        for rate in [29, 30, 120, 144, 240, 241] {
            assert_eq!(valid_vdd_enter_action(&format!("vdd_enter:1920x1080@{rate}")), (30..=240).contains(&rate));
        }
    }

    #[test]
    fn display_launch_and_transport_recovery() {
        let context = json!({
            "origin": "http://localhost:49200", "hostName": "Test host", "safePin": "123456",
            "controllerMonitors": 2, "rawStreamSettings": crate::host::StreamSettings::default(),
        });
        let init = serde_json::to_string(&build_direct_stream_init_js(&context.to_string())).unwrap();
        let app_script = rewrite_moonlight_asset("/js/app.js", b"MoonlightApp.init();").unwrap();
        let app_script = serde_json::to_string(std::str::from_utf8(&app_script).unwrap()).unwrap();
        let custom_cbr_settings = crate::host::StreamSettings {
            quality_preset: "custom".into(),
            bitrate_mbps: 100,
            ..Default::default()
        }.to_moonlight_json();
        let custom_cbr_settings = serde_json::to_string(&custom_cbr_settings).unwrap();
        // Inject context overrides into separate copies of the initialization script.
        let context = serde_json::to_string(&context.to_string()).unwrap();
        run_node(&format!(
            "const initTemplate = {init};\nconst defaultContext = {context};\n\
             const appScript = {app_script};\nconst customCbrSettings = {custom_cbr_settings};\n{DISPLAY_SIMULATION}"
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
    async fn cancelled_handshake_does_not_fall_back_on_http_400() {
        use tokio::io::{AsyncBufReadExt, BufReader};

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (cancel_tx, mut cancel_rx) = oneshot::channel();
        let state = SessionManager::new();
        // Closing a session holds this lock while waiting for startup cleanup.
        let _manager = state.lock().await;
        let handshake = wait_for_remote_handshake(
            &state, "target", 1, port, "passcode", "test-session", &mut cancel_rx,
        );
        let host = async {
            let (stream, _) = listener.accept().await.unwrap();
            let mut handshake_stream = BufReader::new(stream);
            let mut request = String::new();
            handshake_stream.read_line(&mut request).await.unwrap();
            assert!(request.starts_with("GET /api/handshake?"));
            assert!(request.contains("&session=test-session HTTP/1.1"));
            drop(cancel_tx);

            let (stream, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(stream);
            request.clear();
            stream.read_line(&mut request).await.unwrap();
            assert!(request.starts_with("GET /api/host-action?action=session_end:0&"));
            assert!(request.contains("&session=test-session HTTP/1.1"));
            loop {
                request.clear();
                assert_ne!(stream.read_line(&mut request).await.unwrap(), 0);
                if request == "\r\n" {
                    break;
                }
            }
            stream.get_mut().write_all(
                b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            ).await.unwrap();
        };

        tokio::time::timeout(Duration::from_secs(5), async {
            tokio::pin!(handshake);
            tokio::select! {
                biased;
                _ = &mut handshake => panic!("handshake returned before session_end was sent"),
                () = host => {}
            }
            tokio::select! {
                biased;
                _ = listener.accept() => panic!("cancelled handshake retried session_end after HTTP 400"),
                result = &mut handshake => assert_eq!(result.err().as_deref(), Some(CONNECTION_CANCELLED)),
            }
        }).await.unwrap();
    }

    #[tokio::test]
    async fn stopping_startup_retries_session_end_before_removing_the_session() {
        use tokio::io::{AsyncBufReadExt, BufReader};

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (cancel_tx, cancel_rx) = oneshot::channel();
        let (pending_end_tx, pending_end_rx) = oneshot::channel();
        let state = SessionManager::new();
        state.lock().await.sessions.insert("target".into(), SessionHandle {
            generation: 1,
            easytier_child: None,
            kill_requested: false,
            phase: SessionPhase::Starting(cancel_tx),
            pending_end: Some(pending_end_rx),
        });

        let host = async {
            assert!(cancel_rx.await.is_err());
            assert!(pending_end_tx.send(SessionEndNotification {
                port, passcode: "passcode".into(), session_id: "test-session".into(),
                privacy_gen: 0, vdd_needs_exit: true,
            }).is_ok());
            for (action, status, body) in [
                ("vdd_exit", "200 OK", r#"{"ok":true}"#),
                ("session_end:0", "503 Service Unavailable", ""),
                ("session_end:0", "200 OK", r#"{"ok":true}"#),
            ] {
                let (stream, _) = listener.accept().await.unwrap();
                let mut stream = BufReader::new(stream);
                let mut request = String::new();
                stream.read_line(&mut request).await.unwrap();
                assert!(request.starts_with(&format!("GET /api/host-action?action={action}&")));
                assert!(request.contains("&session=test-session HTTP/1.1"));
                loop {
                    request.clear();
                    assert_ne!(stream.read_line(&mut request).await.unwrap(), 0);
                    if request == "\r\n" {
                        break;
                    }
                }
                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len(),
                );
                stream.get_mut().write_all(response.as_bytes()).await.unwrap();
            }
        };
        let close = async {
            close_session_generation(Arc::clone(&state), "target".into(), 0).await;
            assert!(state.lock().await.session_mut("target", 1).is_some());
            close_session_generation(Arc::clone(&state), "target".into(), 1).await;
        };
        tokio::time::timeout(Duration::from_secs(5), async {
            tokio::pin!(close);
            tokio::select! {
                biased;
                () = &mut close => panic!("startup closed before session_end was acknowledged"),
                () = host => {}
            }
            close.await;
        }).await.unwrap();
        assert!(state.lock().await.sessions.is_empty());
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
                pending_end: None,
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
