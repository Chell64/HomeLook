use crate::host::{
    build_direct_http_client, configure_hidden_command, fallback_cached_bootstrap_peers,
    find_easytier_cli, find_easytier_core, patch_stream_settings_with_emit,
    resolve_bootstrap_peers_direct, unix_now, HandshakeResponse, HostManager, StreamSettings,
    HANDSHAKE_PORT, HOST_RPC_PORT, MOONLIGHT_HTTPS_PORT,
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
const STOP_TIMEOUT: Duration = Duration::from_secs(4);
const SESSION_END_TIMEOUT: Duration = Duration::from_millis(2500);
const MAX_CACHED_ASSET_BYTES: usize = 4 * 1024 * 1024;
const MAX_TOTAL_ASSET_CACHE_BYTES: usize = 32 * 1024 * 1024;
const CONNECTION_CANCELLED: &str = "远程连接已取消";

type CachedAsset = Arc<(u16, String, Vec<(String, String)>, Vec<u8>)>;

#[derive(Default)]
struct AssetCache {
    total_bytes: usize,
    entries: HashMap<String, CachedAsset>,
}

impl AssetCache {
    fn get(&self, key: &str) -> Option<CachedAsset> {
        self.entries.get(key).cloned()
    }

    fn insert(&mut self, key: String, asset: CachedAsset) {
        let len = asset.3.len();
        if len > MAX_CACHED_ASSET_BYTES {
            return;
        }
        if let Some(prev) = self.entries.remove(&key) {
            self.total_bytes = self.total_bytes.saturating_sub(prev.3.len());
        }
        if self.total_bytes.saturating_add(len) > MAX_TOTAL_ASSET_CACHE_BYTES {
            return;
        }
        self.total_bytes += len;
        self.entries.insert(key, asset);
    }

    fn clear(&mut self) {
        self.entries.clear();
        self.total_bytes = 0;
    }
}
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
    pinned_cert: Arc<std::sync::Mutex<[u8; 32]>>,
    window_token: String,
    last_privacy_gen: Arc<AtomicU64>,
    vdd_action_lock: Mutex<()>,
    vdd_needs_exit: Arc<AtomicBool>,
    asset_cache: Arc<std::sync::Mutex<AssetCache>>,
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
        let stream_settings = json!({
            "rawStreamSettings": settings,
            "moonlightSettings": settings.to_moonlight_json(),
        });
        build_direct_stream_init_js(&context.to_string(), stream_settings)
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
        // HostAction::SessionEndGen atomically releases any active VDD lease, locks, and
        // clears the curtain under one curtain_action_lock acquisition. Avoid sending a
        // redundant blocking vdd_exit ahead of session_end, which stalls the host lock
        // and risks timing out session_end before easytier-core is terminated.
        let ended = send_session_end(
            self.port, &self.passcode, &self.session_id, self.privacy_gen, true,
        ).await;
        if !ended && self.vdd_needs_exit {
            let _ = send_host_action_json(
                self.port, &self.passcode, &self.session_id, "vdd_exit", SESSION_END_TIMEOUT,
            ).await;
        }
    }
}

struct SessionHandle {
    generation: u64,
    easytier_child: Option<Child>,
    #[cfg(unix)]
    easytier_pgid: Option<u32>,
    #[cfg(windows)]
    easytier_job: Option<std::os::windows::io::OwnedHandle>,
    kill_requested: bool,
    phase: SessionPhase,
    pending_end: Option<oneshot::Receiver<SessionEndNotification>>,
}

impl SessionHandle {
    fn new(
        generation: u64,
        phase: SessionPhase,
        pending_end: Option<oneshot::Receiver<SessionEndNotification>>,
    ) -> Self {
        Self {
            generation,
            easytier_child: None,
            #[cfg(unix)]
            easytier_pgid: None,
            #[cfg(windows)]
            easytier_job: None,
            kill_requested: false,
            phase,
            pending_end,
        }
    }

    fn attach_easytier_child(&mut self, child: Child) {
        let pid = child.id();
        self.easytier_child = Some(child);
        self.kill_requested = false;
        #[cfg(unix)]
        {
            self.easytier_pgid = pid;
        }
        #[cfg(windows)]
        {
            self.easytier_job = pid.and_then(crate::host::assign_windows_kill_job);
        }
        #[cfg(not(any(windows, unix)))]
        let _ = pid;
    }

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

    fn begin_stopping_without_windows(&mut self) {
        if matches!(self.phase, SessionPhase::Stopping(_)) {
            return;
        }
        match std::mem::replace(&mut self.phase, SessionPhase::Stopping(None)) {
            SessionPhase::Active { proxy_task, .. } => {
                proxy_task.abort();
                self.phase = SessionPhase::Stopping(Some(proxy_task));
            }
            SessionPhase::Starting(_) | SessionPhase::Stopping(_) => {}
        }
    }

    fn start_kill(&mut self) -> io::Result<()> {
        if self.kill_requested {
            return Ok(());
        }
        #[cfg(windows)]
        if let Some(job) = self.easytier_job.take() {
            crate::host::terminate_windows_kill_job(&job);
        }
        #[cfg(unix)]
        if let Some(pgid) = self.easytier_pgid {
            let running = match &mut self.easytier_child {
                Some(child) => child.try_wait()?.is_none(),
                None => false,
            };
            if running {
                let _ = crate::host::unix_signal::kill_pgid(pgid, crate::host::unix_signal::SIGTERM);
            } else {
                // Leader already exited; still SIGKILL the group to reap any stragglers.
                let _ = crate::host::unix_signal::kill_pgid(pgid, crate::host::unix_signal::SIGKILL);
                self.easytier_pgid = None;
            }
            self.kill_requested = true;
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

    #[cfg(unix)]
    fn force_kill_pgid(&mut self) {
        if let Some(pgid) = self.easytier_pgid.take() {
            let _ = crate::host::unix_signal::kill_pgid(pgid, crate::host::unix_signal::SIGKILL);
        }
        if let Some(child) = &mut self.easytier_child {
            if matches!(child.try_wait(), Ok(None)) {
                let _ = child.start_kill();
            }
        }
    }

    async fn wait_for_terminated_child(
        &mut self,
        deadline: tokio::time::Instant,
        kill_error: Option<io::Error>,
    ) -> Result<(), String> {
        #[cfg(unix)]
        if let Some(pgid) = self.easytier_pgid.take() {
            let mut reaped = false;
            if let Some(child) = &mut self.easytier_child {
                let grace = deadline.min(tokio::time::Instant::now() + Duration::from_millis(1500));
                if matches!(tokio::time::timeout_at(grace, child.wait()).await, Ok(Ok(_))) {
                    self.easytier_child = None;
                    reaped = true;
                }
            }
            // Always follow up with SIGKILL to the process group even if the leader exited.
            let _ = crate::host::unix_signal::kill_pgid(pgid, crate::host::unix_signal::SIGKILL);
            if reaped {
                return Ok(());
            }
            if let Some(child) = &mut self.easytier_child {
                if matches!(child.try_wait(), Ok(None)) {
                    let _ = child.start_kill();
                }
            }
        }
        if let Some(child) = &mut self.easytier_child {
            // On Windows the process may exit before the kill request reaches it.
            match tokio::time::timeout_at(deadline, child.wait()).await {
                Ok(Ok(_)) => {
                    self.easytier_child = None;
                    #[cfg(windows)]
                    {
                        self.easytier_job = None;
                    }
                }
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

    async fn begin_starting_session(
        &mut self,
        device_id: &str,
        cancel_tx: oneshot::Sender<()>,
        pending_end_rx: oneshot::Receiver<SessionEndNotification>,
    ) -> Result<u64, String> {
        if matches!(
            self.sessions.get(device_id).map(|session| &session.phase),
            Some(SessionPhase::Starting(_))
        ) {
            return Err("正在连接该设备，请稍候".to_string());
        }
        // Allow one session per remote device.
        self.close_session(device_id).await?;
        self.next_generation += 1;
        let generation = self.next_generation;
        self.sessions.insert(
            device_id.to_string(),
            SessionHandle::new(generation, SessionPhase::Starting(cancel_tx), Some(pending_end_rx)),
        );
        Ok(generation)
    }

    fn session_mut(&mut self, device_id: &str, generation: u64) -> Option<&mut SessionHandle> {
        self.sessions.get_mut(device_id).filter(|session| session.generation == generation)
    }

    pub(crate) fn close_all_sync(&mut self) {
        for session in self.sessions.values_mut() {
            session.begin_stopping_without_windows();
            let _ = session.start_kill();
        }
        #[cfg(unix)]
        {
            let grace = std::time::Instant::now() + Duration::from_millis(250);
            while std::time::Instant::now() < grace {
                let any_running = self.sessions.values_mut().any(|session| {
                    session
                        .easytier_child
                        .as_mut()
                        .is_some_and(|child| matches!(child.try_wait(), Ok(None)))
                });
                if !any_running {
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            for session in self.sessions.values_mut() {
                session.force_kill_pgid();
            }
        }
        let deadline = std::time::Instant::now() + Duration::from_millis(500);
        loop {
            self.sessions.retain(|_, session| {
                if let Some(child) = &mut session.easytier_child {
                    if matches!(child.try_wait(), Ok(Some(_))) {
                        session.easytier_child = None;
                        #[cfg(windows)]
                        {
                            session.easytier_job = None;
                        }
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
) -> bool {
    let action = format!("session_end:{gen}");
    let (status, body) =
        send_host_action_status_json(port, passcode, session_id, &action, SESSION_END_TIMEOUT).await;
    if body.is_some() {
        return true;
    }
    let retry_action = match status {
        Some(400 | 401) if allow_legacy_fallback => "session_end",
        Some(400 | 401) => return false,
        _ => &action,
    };
    send_host_action_json(port, passcode, session_id, retry_action, SESSION_END_TIMEOUT)
        .await
        .is_some()
}

#[derive(Debug)]
struct PinnedSha256Verifier {
    expected_sha256: Arc<std::sync::Mutex<[u8; 32]>>,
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
        let expected = *self.expected_sha256.lock().unwrap_or_else(|e| e.into_inner());
        if expected == [0u8; 32] {
            return Err(rustls::Error::InvalidCertificate(
                CertificateError::ApplicationVerificationFailure,
            ));
        }
        let mut hasher = Sha256::new();
        hasher.update(end_entity.as_ref());
        let actual: [u8; 32] = hasher.finalize().into();
        if actual == expected {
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

    async fn detect_stun_proxy_hijack(&self) -> bool {
        let Some(cli) = self.cli.as_ref() else {
            return false;
        };
        let mut cmd = Command::new(cli);
        configure_hidden_command(&mut cmd);
        cmd.kill_on_drop(true).args([
            "--rpc-portal", &format!("127.0.0.1:{}", self.rpc), "-o", "json", "node",
        ]);
        let Ok(Ok(output)) = tokio::time::timeout(Duration::from_millis(900), cmd.output()).await else {
            return false;
        };
        output.status.success() && has_conflicting_public_ipv4s(&output.stdout)
    }
}

fn has_conflicting_public_ipv4s(node_json: &[u8]) -> bool {
    let Ok(node) = serde_json::from_slice::<Value>(node_json) else {
        return false;
    };
    let Some(ips) = node["stun_info"]["public_ip"].as_array() else {
        return false;
    };
    let mut seen: Vec<std::net::Ipv4Addr> = Vec::new();
    for entry in ips {
        if let Some(ip) = entry.as_str().and_then(|s| s.trim().parse::<std::net::Ipv4Addr>().ok()) {
            if !seen.contains(&ip) {
                seen.push(ip);
                if seen.len() >= 2 {
                    return true;
                }
            }
        }
    }
    false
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
    let raw_proto = peer["tunnel_proto"]
        .as_str()
        .or_else(|| peer["tunnel"].as_str())
        .map(str::trim)
        .unwrap_or("")
        .to_ascii_lowercase();
    let proto = if raw_proto.contains("udp") {
        Some("udp")
    } else if raw_proto.contains("quic") {
        Some("quic")
    } else if raw_proto.contains("wg") {
        Some("wg")
    } else if raw_proto.contains("tcp") {
        Some("tcp")
    } else {
        None
    };
    Some(json!({ "path": path, "proto": proto, "rttMs": peer["lat_ms"], "loss": peer["loss_rate"] }))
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
    #[cfg(unix)]
    cmd.process_group(0);
    let bind_device = if crate::wol::default_route_is_fake_ip() {
        "false"
    } else {
        "true"
    };
    cmd.args([
        "--instance-name", instance_name,
        "--rpc-portal", &format!("127.0.0.1:{rpc}"),
        "-i", &format!("{client_ip}/24"),
        "--network-name", network_name,
        "--network-secret", network_secret,
        "--default-protocol", "udp",
        "--latency-first", "--multi-thread", "--multi-thread-count", "4",
        "--bind-device", bind_device, "--enable-kcp-proxy", "--need-p2p",
        "--disable-tcp-hole-punching", "true",
        "--stun-servers", "txt:stun.easytier.cn",
        "--stun-servers", "stun.chat.bilibili.com:3478",
        "--stun-servers-v6", "txt:stun-v6.easytier.cn",
        "--no-tun", "--use-smoltcp",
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
    if let (Some(port), Some(v6)) = (v6_listen, crate::wol::primary_global_ipv6()) {
        cmd.arg("--mapped-listeners")
            .arg(format!("udp://[{v6}]:{port}"));
    }
    for peer in bootstrap_peers {
        cmd.arg("-p").arg(peer);
    }
    let child = cmd.spawn().map_err(|e| format!("启动客户端 EasyTier 失败: {e}"))?;
    Ok((child, ClientTunnel {
        command: Box::new(cmd), rpc, handshake: fwd_hs, https: fwd_https, media: fwd_media_udp,
    }))
}

#[derive(Clone, Copy)]
struct VddHint {
    width: u32,
    height: u32,
    fps: u32,
    scale: u32,
    want_vdd: bool,
}

fn handshake_url(port: u16, passcode: &str, session_id: &str) -> String {
    let ts = unix_now();
    let sig = sign_handshake(passcode, ts);
    format!("http://127.0.0.1:{port}/api/handshake?ts={ts}&sig={sig}&session={session_id}")
}

fn handshake_url_with_vdd_hint(
    port: u16,
    passcode: &str,
    session_id: &str,
    hint: Option<VddHint>,
) -> String {
    let mut url = handshake_url(port, passcode, session_id);
    if let Some(h) = hint {
        let (w, height, fps) = crate::vdd_protocol::sanitize_dimensions(h.width, h.height, h.fps);
        let wvdd = u8::from(h.want_vdd);
        url.push_str(&format!("&vw={w}&vh={height}&vfps={fps}&vscale={}&wvdd={wvdd}", h.scale));
    }
    url
}

const PUBLIC_RELAY_SIZE: (u32, u32) = (1600, 900);
const MAC_DESKTOP_MIN: (u32, u32) = (1920, 1080);

// The handshake precedes OS discovery. For an unknown peer the client checks
// the returned platform and corrects the VDD before starting the first stream.
fn mac_desktop_hint(controller: &str, known_os: Option<&str>) -> bool {
    controller == "windows" && known_os == Some("macos")
}

fn mac_desktop_size(width: u32, height: u32, relay: bool, custom: bool, dpi: u32) -> (u32, u32) {
    let zoom = dpi.clamp(200, 300);
    let min_w = (MAC_DESKTOP_MIN.0 * zoom / 200 + 1) & !1;
    let min_h = (MAC_DESKTOP_MIN.1 * zoom / 200 + 1) & !1;
    if relay && !custom {
        return (min_w, min_h);
    }
    // A fit box can lose rows on ultrawide screens. Cover both dimensions,
    // keeping the requested aspect ratio even when it is not 16:9.
    let scale = (min_w as f64 / width as f64).max(min_h as f64 / height as f64);
    let scale = if relay { scale } else { scale.max(1.0) };
    let even = |n: u32| ((n as f64 * scale).round() as u32 + 1) & !1;
    (even(width).clamp(min_w, 4096), even(height).clamp(min_h, 2560))
}

fn public_relay_size(custom: bool, width: u32, height: u32) -> (u32, u32) {
    let (max_w, max_h) = PUBLIC_RELAY_SIZE;
    if !custom {
        return PUBLIC_RELAY_SIZE;
    }
    let scale = (max_w as f64 / width as f64).min(max_h as f64 / height as f64).min(1.0);
    let even = |n: u32| (n as f64 * scale).round() as u32 & !1;
    (even(width).max(640), even(height).max(480))
}

fn compute_handshake_vdd_hint(
    app: &AppHandle,
    cfg: &crate::host::PersistedConfig,
    public_relay: bool,
    mac_desktop: bool,
) -> VddHint {
    let s = &cfg.stream_settings;
    let primary = app.primary_monitor().ok().flatten();
    let dpr = primary.as_ref().map(|m| m.scale_factor()).unwrap_or(1.0).max(1.0);
    let (mut width, mut height) = match s.resolution.as_str() {
        "1080p" => (1920, 1080),
        "1440p" => (2560, 1440),
        "2160p" => (3840, 2160),
        "custom" => (s.custom_width.clamp(640, 4096) & !1, s.custom_height.clamp(480, 2560) & !1),
        _ => {
            if let Some(mon) = primary.as_ref() {
                let sz = mon.size();
                (sz.width.clamp(1280, 3840) & !1, sz.height.clamp(720, 2400) & !1)
            } else {
                let w = ((1280.0 * dpr).round() as u32).clamp(1280, 3840) & !1;
                let h = ((800.0 * dpr).round() as u32).clamp(720, 2400) & !1;
                (w, h)
            }
        }
    };
    let mut fps = if s.fps == 0 { 60 } else { s.fps.clamp(30, 240) };
    if public_relay {
        if !mac_desktop {
            (width, height) = public_relay_size(s.resolution == "custom", width, height);
        }
        // Capture every other refresh of a 60 Hz desktop for the 30 fps stream.
        fps = fps.min(60);
    } else if s.performance_mode == "latency"
        && !matches!(s.resolution.as_str(), "1080p" | "1440p" | "2160p" | "custom")
    {
        let cap_h = if fps >= 144 { 1080 } else { 1440 };
        if height > cap_h {
            width = ((width as f64 * cap_h as f64 / height as f64).round() as u32).max(640) & !1;
            height = cap_h & !1;
        }
    }
    let scale = if crate::protocol::is_valid_remote_dpi_scale(s.remote_dpi_scale) && s.remote_dpi_scale > 0 {
        s.remote_dpi_scale
    } else if public_relay && mac_desktop {
        // 1920x1080 at 150% is a 1280x720 workspace backed by 2560x1440 pixels.
        150
    } else if public_relay {
        100
    } else if dpr >= 1.75 {
        200
    } else if dpr >= 1.25 {
        150
    } else {
        100
    };
    if mac_desktop {
        (width, height) = mac_desktop_size(width, height, public_relay, s.resolution == "custom", scale);
    }
    VddHint {
        width,
        height,
        fps,
        scale,
        want_vdd: cfg.default_virtual_display,
    }
}

fn lan_broadcast_targets_for(ip: Option<std::net::Ipv4Addr>) -> Vec<std::net::SocketAddr> {
    let mut targets = Vec::new();
    if let Some(ip) = ip {
        if ip.is_private() && !crate::protocol::is_fake_ip(IpAddr::V4(ip)) {
            let oct = ip.octets();
            targets.push(std::net::SocketAddr::from((
                std::net::Ipv4Addr::new(oct[0], oct[1], oct[2], 255),
                crate::protocol::LAN_DISCOVERY_PORT,
            )));
        }
    }
    let global_bcast = std::net::SocketAddr::from((
        [255, 255, 255, 255],
        crate::protocol::LAN_DISCOVERY_PORT,
    ));
    if !targets.contains(&global_bcast) {
        targets.push(global_bcast);
    }
    targets
}

async fn discover_lan_peer(creds: &crate::protocol::MeshCredentials) -> Vec<String> {
    let nonce: [u8; 16] = rand::thread_rng().gen();
    let probe = crate::protocol::build_lan_probe(creds, unix_now(), &nonce);
    // Bind one UDP socket per physical LAN IPv4 so broadcast probes exit the real LAN adapter
    // directly instead of getting blackholed by a local VPN/Clash TUN default route, plus an
    // unbound 0.0.0.0 fallback. Retry once after 120ms to cover 5GHz Wi-Fi DTIM beacon intervals.
    let mut bind_plan: Vec<(std::net::Ipv4Addr, Vec<std::net::SocketAddr>)> = Vec::new();
    for ip in crate::wol::all_lan_ipv4s() {
        bind_plan.push((ip, lan_broadcast_targets_for(Some(ip))));
    }
    if let Ok(sock) = UdpSocket::bind("0.0.0.0:0") {
        if sock.connect("223.5.5.5:80").is_ok() {
            if let Ok(std::net::SocketAddr::V4(local)) = sock.local_addr() {
                let ip = *local.ip();
                if ip.is_private()
                    && !crate::protocol::is_fake_ip(IpAddr::V4(ip))
                    && !bind_plan.iter().any(|(existing, _)| *existing == ip)
                {
                    bind_plan.push((ip, lan_broadcast_targets_for(Some(ip))));
                }
            }
        }
    }
    let mut fallback_targets = lan_broadcast_targets_for(None);
    for (_, targets) in &bind_plan {
        for &t in targets {
            if !fallback_targets.contains(&t) {
                fallback_targets.push(t);
            }
        }
    }
    bind_plan.push((std::net::Ipv4Addr::UNSPECIFIED, fallback_targets));

    let (tx, mut rx) = tokio::sync::mpsc::channel::<(IpAddr, u16)>(4);
    let mut tasks = Vec::new();
    for (bind_ip, targets) in bind_plan {
        let Ok(socket) = tokio::net::UdpSocket::bind((bind_ip, 0)).await else {
            continue;
        };
        let _ = socket.set_broadcast(true);
        let creds = creds.clone();
        let tx = tx.clone();
        tasks.push(tokio::spawn(async move {
            let mut buf = [0u8; 128];
            let final_deadline = tokio::time::Instant::now() + Duration::from_millis(360);
            for round in 0..2 {
                for &target in &targets {
                    let _ = socket.send_to(&probe, target).await;
                }
                let round_deadline = if round == 0 {
                    (tokio::time::Instant::now() + Duration::from_millis(120)).min(final_deadline)
                } else {
                    final_deadline
                };
                while let Ok(Ok((len, src))) =
                    tokio::time::timeout_at(round_deadline, socket.recv_from(&mut buf)).await
                {
                    if crate::protocol::is_fake_ip(src.ip()) || src.ip().is_loopback() {
                        continue;
                    }
                    if let Some(port) = crate::protocol::verify_lan_ack(&buf[..len], &creds, &nonce) {
                        let _ = tx.send((src.ip(), port)).await;
                        return;
                    }
                }
            }
        }));
    }
    drop(tx);
    let found = rx.recv().await;
    for task in tasks {
        task.abort();
    }
    if let Some((ip, port)) = found {
        vec![format!("udp://{ip}:{port}"), format!("tcp://{ip}:{port}")]
    } else {
        Vec::new()
    }
}

fn safe_pin(pin: &str) -> &str {
    let pin = pin.trim();
    if pin.len() == 6 && pin.bytes().all(|c| c.is_ascii_digit()) { pin } else { "" }
}

async fn reprobe_handshake(meta: &SessionProxyMeta) -> Value {
    let Ok(client) = build_direct_http_client(Duration::from_secs(26)) else {
        return json!({ "ok": false });
    };
    let url = format!("{}&reprobe=1", handshake_url(meta.fwd_hs, &meta.passcode, &meta.session_id));
    let Ok(response) = client.get(url).send().await else {
        return json!({ "ok": false });
    };
    if !response.status().is_success() {
        return json!({ "ok": false, "refused": response.status() == reqwest::StatusCode::UNAUTHORIZED });
    }
    let Ok(hs) = response.json::<HandshakeResponse>().await else {
        return json!({ "ok": false });
    };
    let Ok(decoded) = hex::decode(hs.cert_sha256.trim()) else {
        return json!({ "ok": false, "refused": true });
    };
    let Ok(new_cert) = <[u8; 32]>::try_from(decoded) else {
        return json!({ "ok": false, "refused": true });
    };
    let mut cert_promoted = false;
    {
        let mut pinned = meta.pinned_cert.lock().unwrap_or_else(|e| e.into_inner());
        if *pinned == [0u8; 32] && !hs.prelogin && new_cert != [0u8; 32] {
            *pinned = new_cert;
            cert_promoted = true;
        } else if new_cert != *pinned {
            return json!({ "ok": false, "refused": true });
        }
    }
    if cert_promoted {
        if let Ok(mut cache) = meta.asset_cache.lock() {
            cache.clear();
        }
    }
    meta.vdd_needs_exit.store(hs.virtual_display_active, Ordering::Release);
    json!({
        "ok": true,
        "safePin": safe_pin(&hs.access_pin),
        "screenLocked": hs.screen_locked,
        "prelogin": hs.prelogin,
        "certPromoted": cert_promoted,
        "virtualDisplayActive": hs.virtual_display_active,
    })
}

async fn send_unlock_remote(
    port: u16,
    passcode: &str,
    session_id: &str,
    password: &str,
) -> Value {
    let Ok(client) = build_direct_http_client(Duration::from_secs(14)) else {
        return json!({ "ok": false, "error": "无法创建解锁连接" });
    };
    let ts = unix_now();
    let sig = sign_host_action(passcode, "unlock_screen", ts);
    let url = format!(
        "http://127.0.0.1:{port}/api/unlock?ts={ts}&sig={sig}&session={session_id}",
    );
    let Ok(resp) = client
        .post(url)
        .json(&json!({ "password": password }))
        .send()
        .await
    else {
        return json!({ "ok": false, "error": "远程解锁请求超时或通道已断开" });
    };
    let status = resp.status();
    if let Ok(body) = resp.json::<Value>().await {
        return body;
    }
    if status == reqwest::StatusCode::UNAUTHORIZED {
        return json!({ "ok": false, "error": "会话认证失败" });
    }
    if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
        return json!({ "ok": false, "error": "密码错误次数过多，请 1 分钟后重试" });
    }
    json!({ "ok": false, "error": format!("远程主机返回异常状态 ({})", status.as_u16()) })
}

#[cfg(test)]
async fn wait_for_remote_handshake(
    state: &Arc<Mutex<SessionManager>>,
    device_id: &str,
    generation: u64,
    port: u16,
    passcode: &str,
    session_id: &str,
    cancel_rx: &mut oneshot::Receiver<()>,
) -> Result<HandshakeResponse, String> {
    wait_for_remote_handshake_with_hint(
        state, device_id, generation, port, passcode, session_id, None, cancel_rx,
    ).await
}

async fn wait_for_remote_handshake_with_hint(
    state: &Arc<Mutex<SessionManager>>,
    device_id: &str,
    generation: u64,
    port: u16,
    passcode: &str,
    session_id: &str,
    vdd_hint: Option<VddHint>,
    cancel_rx: &mut oneshot::Receiver<()>,
) -> Result<HandshakeResponse, String> {
    let http_client = build_direct_http_client(Duration::from_secs(26))?;
    let handshake_attempted = Arc::new(AtomicBool::new(false));
    let handshake = async {
        let mut failed_attempts = 0;
        loop {
            let url = handshake_url_with_vdd_hint(port, passcode, session_id, vdd_hint);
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
        result = tokio::time::timeout(Duration::from_secs(35), handshake) => {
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
        manager.begin_starting_session(device_id, cancel_tx, pending_end_rx).await?
    };
    tokio::spawn(reap_session(Arc::clone(session_state), device_id.to_string(), generation));

    let start_tunnel = async {
        let (lan_peers, wan_peers) = tokio::join!(
            discover_lan_peer(&creds),
            async {
                tokio::time::timeout(
                    Duration::from_secs(8),
                    resolve_bootstrap_peers_direct(&cfg.bootstrap_peers),
                )
                .await
                .unwrap_or_else(|_| fallback_cached_bootstrap_peers(&cfg.bootstrap_peers))
            },
        );
        let lan_direct = !lan_peers.is_empty();
        let mut resolved_peers = Vec::with_capacity(lan_peers.len() + wan_peers.len());
        for peer in lan_peers.into_iter().chain(wan_peers) {
            if !resolved_peers.contains(&peer) {
                resolved_peers.push(peer);
            }
        }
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
        session.attach_easytier_child(child);
        Ok((tunnel, lan_direct))
    };

    let connect = async {
        let (tunnel, lan_direct) = tokio::select! {
            biased;
            _ = &mut cancel_rx => Err(CONNECTION_CANCELLED.to_string()),
            result = start_tunnel => result,
        }?;
        let fwd_hs = tunnel.handshake;
        let session_id = hex::encode(rand::thread_rng().gen::<[u8; 16]>());
        let using_public_relay = !cfg.bootstrap_peers.is_empty()
            && cfg.bootstrap_peers.iter().all(|peer| {
                let lower = peer.trim().to_ascii_lowercase();
                crate::protocol::DEFAULT_BOOTSTRAP_PEERS
                    .iter()
                    .any(|def| lower == *def)
                    || lower == "udp://easytier.weiai.org.cn:11010"
            });
        let known_os = cfg.recent_peers.iter().find(|peer| peer.device_id == device_id)
            .map(|peer| peer.os.as_str());
        let mac_desktop = mac_desktop_hint(std::env::consts::OS, known_os);
        let cap_public_relay_vdd = !lan_direct
            && using_public_relay
            && (mac_desktop || cfg.stream_settings.quality_preset != "custom");
        let vdd_hint = Some(compute_handshake_vdd_hint(app, &cfg, cap_public_relay_vdd, mac_desktop));
        let hs = wait_for_remote_handshake_with_hint(
            session_state, device_id, generation, fwd_hs, passcode, &session_id, vdd_hint, &mut cancel_rx,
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
        let stun_proxy_hijack = if initial_route.as_ref().and_then(|r| r["path"].as_str()) == Some("relay") {
            route.detect_stun_proxy_hijack().await
        } else {
            false
        };
        let mut manager = session_state.lock().await;
        let session = manager.session_mut(device_id, generation)
            .filter(|session| matches!(session.phase, SessionPhase::Starting(_)))
            .ok_or_else(|| CONNECTION_CANCELLED.to_string())?;
        let (ipv4, ipv6) = bind_loopback_listeners(device_id)
            .map_err(|e| format!("绑定本地代理端口失败: {e}"))?;
        let local_port = ipv4.local_addr().map_err(|e| e.to_string())?.port();
        let window_token = hex::encode(rand::thread_rng().gen::<[u8; 32]>());
        let pinned_cert = Arc::new(std::sync::Mutex::new(expected_sha256));
        let last_privacy_gen = Arc::new(AtomicU64::new(0));
        let vdd_needs_exit = Arc::new(AtomicBool::new(hs.virtual_display_active));
        let pre_acquired_vdd_mode = if hs.virtual_display_active {
            let (w, h, fps) = (
                hs.vdd_width.or_else(|| vdd_hint.map(|x| x.width)),
                hs.vdd_height.or_else(|| vdd_hint.map(|x| x.height)),
                hs.vdd_refresh_hz.or_else(|| vdd_hint.map(|x| x.fps)),
            );
            w.zip(h).zip(fps).map(|((width, height), fps)| {
                json!({
                    "width": width,
                    "height": height,
                    "fps": fps,
                    "scale": hs.vdd_scale_percent.or_else(|| vdd_hint.map(|x| x.scale)).unwrap_or(0),
                })
            })
        } else {
            None
        };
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
                "usingPublicRelay": using_public_relay,
                "lanDirect": lan_direct,
                "stunProxyHijack": stun_proxy_hijack,
                "route": initial_route,
                "hostName": hs.hostname,
                "remoteOs": hs.os,
                "controllerOs": std::env::consts::OS,
                "clientHardwareCodecs": crate::native_ui::probe_hardware_decoders(),
                "controllerMonitors": controller_monitors,
                "initialFullscreen": false,
                "certSha256": hex::encode(expected_sha256),
                "defaultPrivacyMode": cfg.default_privacy_mode || hs.default_privacy_mode,
                "virtualDisplayReady": hs.virtual_display_ready,
                "virtualDisplayActive": hs.virtual_display_active,
                "preAcquiredVddMode": pre_acquired_vdd_mode,
                "preAcquiredVddRelayCapped": hs.virtual_display_active && cap_public_relay_vdd,
                "defaultVirtualDisplay": cfg.default_virtual_display || hs.default_virtual_display,
                "inputPermissionOk": hs.input_permission_ok,
                "screenLocked": hs.screen_locked,
                "prelogin": hs.prelogin,
                "origin": format!("http://localhost:{local_port}"),
                "windowToken": window_token,
            }),
            pinned_cert: Arc::clone(&pinned_cert),
            window_token,
            last_privacy_gen: Arc::clone(&last_privacy_gen),
            vdd_action_lock: Mutex::new(()),
            vdd_needs_exit: Arc::clone(&vdd_needs_exit),
            asset_cache: Arc::new(std::sync::Mutex::new(AssetCache::default())),
            session_id: session_id.clone(),
            session_state: Arc::clone(session_state),
            host_state: Arc::clone(host_state),
        });
        let label = meta.primary_label();
        let local_url = meta.local_url();
        let proxy_task = start_tls_loopback_proxy(
            app.clone(), meta.clone(), (ipv4, ipv6), tunnel.https, pinned_cert,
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
        #[cfg(windows)]
        attach_windows_remote_menu(app, &win);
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

fn build_direct_stream_init_js(hl_ctx_json: &str, mut stream_settings: Value) -> String {
    stream_settings["publicRelaySize"] = json!(PUBLIC_RELAY_SIZE);
    stream_settings["macDesktopMin"] = json!(MAC_DESKTOP_MIN);
    stream_settings["maxPng"] = json!(MAX_CLIPBOARD_IMAGE_BYTES);
    stream_settings["maxUpload"] = json!(crate::transfer::MAX_UPLOAD_BYTES);
    let stream_settings_json = &stream_settings.to_string();
    // Keep the second substitution from rewriting a literal marker in a host name.
    let hl_ctx_json =
        &hl_ctx_json.replace("__STREAM_SETTINGS_JSON__", r"__STREAM_SETTINGS_JSON_\u005f");
    include_str!("proxy_assets/shell.js")
        .replace("__HL_CTX_JSON__", hl_ctx_json)
        .replace("__STREAM_SETTINGS_JSON__", stream_settings_json)
}

fn is_cacheable_static_get(method: &str, path_only: &str) -> bool {
    method.eq_ignore_ascii_case("GET")
        && (is_rewritten_moonlight_path(path_only)
            || path_only.starts_with("/js/")
            || path_only.starts_with("/css/")
            || path_only.starts_with("/locales/")
            || path_only.starts_with("/assets/")
            || path_only.starts_with("/fonts/"))
}

fn cache_control_for_static(path_only: &str) -> &'static str {
    if matches!(path_only, "/" | "/index.html") {
        "no-store"
    } else {
        "private, max-age=300"
    }
}

async fn fetch_and_cache_static_asset(
    http_client: &reqwest::Client,
    meta: &SessionProxyMeta,
    upstream_origin: &str,
    path_only: &str,
) {
    let url = format!("{upstream_origin}{path_only}");
    let is_rewritten = is_rewritten_moonlight_path(path_only);
    let mut req = http_client.get(&url);
    if is_rewritten {
        req = req.header(reqwest::header::ACCEPT_ENCODING, "identity");
    }
    let Ok(resp) = req.send().await else {
        return;
    };
    if !resp.status().is_success() {
        return;
    }
    let status = resp.status();
    let resp_headers = resp.headers().clone();
    let Ok(raw_body) = resp.bytes().await else {
        return;
    };
    let body_bytes = if is_rewritten {
        rewrite_moonlight_asset(path_only, &raw_body).unwrap_or_else(|| raw_body.to_vec())
    } else {
        raw_body.to_vec()
    };
    let mut saved_headers = Vec::new();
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
                | "etag"
                | "last-modified"
                | "cache-control"
        ) {
            continue;
        }
        if let Ok(val_str) = val.to_str() {
            saved_headers.push((name.as_str().to_string(), val_str.to_string()));
        }
    }
    let reason = status.canonical_reason().unwrap_or("OK").to_string();
    let entry = Arc::new((status.as_u16(), reason, saved_headers, body_bytes));
    if let Ok(mut cache) = meta.asset_cache.lock() {
        cache.insert(path_only.to_string(), entry);
    }
}

fn start_tls_loopback_proxy(
    app: AppHandle,
    meta: Arc<SessionProxyMeta>,
    (ipv4, ipv6): (TcpListener, Option<TcpListener>),
    upstream_port: u16,
    expected_sha256: Arc<std::sync::Mutex<[u8; 32]>>,
) -> Result<JoinHandle<()>, String> {
    let verifier = Arc::new(PinnedSha256Verifier {
        expected_sha256: Arc::clone(&expected_sha256),
    });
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
        .pool_max_idle_per_host(6)
        .pool_idle_timeout(Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(35))
        .build()
        .map_err(|e| format!("初始化本地 HTTP 连接池失败: {e}"))?;

    let prewarm_ready = *expected_sha256.lock().unwrap_or_else(|e| e.into_inner()) != [0u8; 32];
    if prewarm_ready {
        let prewarm_client = http_client.clone();
        let prewarm_meta = Arc::clone(&meta);
        let upstream_origin = format!("https://127.0.0.1:{upstream_port}");
        tokio::spawn(async move {
            const BOOT_ASSETS: &[&str] = &[
                "/",
                "/css/tokens.css",
                "/css/fonts.css",
                "/css/base.css",
                "/css/layout.css",
                "/css/components.css",
                "/css/stream.css",
                "/css/views/login.css",
                "/css/views/hosts.css",
                "/css/views/apps.css",
                "/js/app.js",
                "/js/api/BackendClient.js",
                "/js/api/WebRtcDataChannel.js",
                "/js/api/WebRtcMedia.js",
                "/js/audio/AudioPipeline.js",
                "/js/ui/HostListView.js",
                "/js/ui/LoginView.js",
                "/js/ui/StreamView.js",
                "/js/util/BrowserDetect.js",
                "/js/util/StreamResolution.js",
                "/js/util/CodecAuto.js",
                "/js/util/AutoBitrate.js",
                "/js/util/SliceQp.js",
                "/js/util/pairingCrypto.js",
                "/js/stream/FramePacer.js",
                "/js/stream/EnhancerGovernor.js",
                "/js/stream/VideoDecodeWorker.js",
                "/js/stream/renderers/WebGpuRenderer.js",
                "/js/stream/renderers/MwsrShader.js",
                "/js/stream/renderers/DeblockShader.js",
                "/locales/zh.json",
            ];
            let mut fetches = JoinSet::new();
            for &path in BOOT_ASSETS {
                let hc = prewarm_client.clone();
                let m = Arc::clone(&prewarm_meta);
                let origin = upstream_origin.clone();
                fetches.spawn(async move {
                    fetch_and_cache_static_asset(&hc, &m, &origin, path).await;
                });
            }
            while fetches.join_next().await.is_some() {}
        });
    }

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

        // Before Aqua MoonlightWeb starts (macOS LoginWindow prelogin unlock), serve a
        // lightweight shell HTML page so shell.js renders the unlock prompt instead of 502.
        if matches!(path_only, "/" | "/index.html")
            && *meta.pinned_cert.lock().unwrap_or_else(|e| e.into_inner()) == [0u8; 32]
        {
            let html = format!(
                "<!doctype html><html><head><meta charset=\"utf-8\"><title>HomeLook</title>{HOMELOOK_DIRECT_CSS}<body><div id=\"app\"></div></body></html>"
            );
            let conn_hdr = if client_wants_close { "close" } else { "keep-alive" };
            let out = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nCache-Control: no-store\r\nContent-Length: {}\r\nConnection: {}\r\n\r\n{}",
                html.len(),
                conn_hdr,
                html
            );
            client.write_all(out.as_bytes()).await.map_err(|e| e.to_string())?;
            client.flush().await.map_err(|e| e.to_string())?;
            if client_wants_close {
                return Ok(());
            }
            continue;
        }

        let is_rewritten_asset = is_rewritten_moonlight_path(path_only);
        let is_cacheable = is_cacheable_static_get(method_str, path_only);
        let cache_key = if target_path.contains('?') { target_path } else { path_only };
        if is_cacheable {
            let cached = meta.asset_cache.lock().ok().and_then(|c| c.get(cache_key));
            if let Some(entry) = cached {
                let (code, reason, headers, body_bytes) = entry.as_ref();
                let mut out = format!("HTTP/1.1 {code} {reason}\r\n");
                for (name, val) in headers {
                    out.push_str(&format!("{name}: {val}\r\n"));
                }
                out.push_str(&format!(
                    "Cache-Control: {}\r\n",
                    cache_control_for_static(path_only)
                ));
                let conn_hdr = if client_wants_close { "close" } else { "keep-alive" };
                out.push_str(&format!(
                    "Content-Length: {}\r\nConnection: {}\r\n\r\n",
                    body_bytes.len(),
                    conn_hdr
                ));
                client.write_all(out.as_bytes()).await.map_err(|e| e.to_string())?;
                if !body_bytes.is_empty() {
                    client.write_all(body_bytes).await.map_err(|e| e.to_string())?;
                }
                client.flush().await.map_err(|e| e.to_string())?;
                if client_wants_close {
                    return Ok(());
                }
                continue;
            }
        }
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
                let mut cache_headers = if is_cacheable && status.is_success() {
                    Some(Vec::new())
                } else {
                    None
                };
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
                    if (is_rewritten_asset || is_cacheable)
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
                        if let Some(ch) = cache_headers.as_mut() {
                            ch.push((name.as_str().to_string(), cleaned));
                        }
                    } else {
                        out.push_str(&format!("{}: {}\r\n", name.as_str(), val_str));
                        if let Some(ch) = cache_headers.as_mut() {
                            ch.push((name.as_str().to_string(), val_str.to_string()));
                        }
                    }
                }
                if is_cacheable {
                    out.push_str(&format!(
                        "Cache-Control: {}\r\n",
                        cache_control_for_static(path_only)
                    ));
                    if let Some(ch) = cache_headers {
                        if let Ok(mut cache) = meta.asset_cache.lock() {
                            cache.insert(
                                cache_key.to_string(),
                                Arc::new((status.as_u16(), reason.to_string(), ch, body_bytes.clone())),
                            );
                        }
                    }
                } else if is_rewritten_asset {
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

#[cfg(windows)]
fn attach_windows_remote_menu(app: &AppHandle, win: &WebviewWindow) {
    use tauri::menu::{MenuBuilder, SubmenuBuilder};
    let Ok(remote_menu) = SubmenuBuilder::new(app, "远控")
        .text("win_remote_stream_settings", "串流设置…")
        .text("win_remote_keys", "快捷组合键…")
        .text("win_remote_clipboard", "剪贴板…")
        .text("win_remote_ime", "本地输入法栏")
        .text("win_remote_stats", "性能统计")
        .separator()
        .text("win_remote_disconnect", "断开远控")
        .build()
    else {
        return;
    };
    let Ok(display_menu) = SubmenuBuilder::new(app, "画面")
        .text("win_remote_privacy", "隐私屏")
        .text("win_remote_vdd", "虚拟屏")
        .separator()
        .text("win_remote_fullscreen", "切换全屏")
        .text("win_remote_mini", "切换小窗")
        .text("win_remote_toggle_bar", "显示/隐藏工具栏")
        .build()
    else {
        return;
    };
    if let Ok(menu) = MenuBuilder::new(app)
        .items(&[&remote_menu, &display_menu])
        .build()
    {
        let _ = win.set_menu(menu);
        let target = win.clone();
        win.on_menu_event(move |_window, event| {
            let action = match event.id().as_ref() {
                "win_remote_toggle_bar" => "toggle_bar",
                "win_remote_stream_settings" => "stream_settings",
                "win_remote_keys" => "keys",
                "win_remote_clipboard" => "clipboard",
                "win_remote_privacy" => "privacy",
                "win_remote_vdd" => "vdd",
                "win_remote_fullscreen" => "fullscreen",
                "win_remote_mini" => "mini",
                "win_remote_ime" => "ime",
                "win_remote_stats" => "stats",
                "win_remote_disconnect" => "disconnect",
                _ => return,
            };
            let _ = target.eval(&format!("window.__HOMELOOK_MENU_ACTION__?.({action:?});"));
        });
    }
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
    #[cfg(windows)]
    attach_windows_remote_menu(app, &win);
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
    let vdd_action = vdd_enter
        || matches!(action, "vdd_exit" | "exclude_physical" | "restore_physical");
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
            #[cfg(unix)]
            easytier_pgid,
            #[cfg(windows)]
            easytier_job,
            kill_requested,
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
            let pid = child.id();
            *easytier_child = Some(child);
            *kill_requested = false;
            #[cfg(unix)]
            {
                *easytier_pgid = pid;
            }
            #[cfg(windows)]
            {
                *easytier_job = pid.and_then(crate::host::assign_windows_kill_job);
            }
            #[cfg(not(any(windows, unix)))]
            let _ = pid;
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
            if action == "vdd_exit" && ok == Some(true) {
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
                "mini": win.is_always_on_top().unwrap_or(false),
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
                let _ = crate::native_ui::set_window_opacity(app, &win, 1.0);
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
                if win.is_fullscreen().unwrap_or(false) {
                    let _ = win.set_fullscreen(false);
                    for _ in 0..17 {
                        if !win.is_fullscreen().unwrap_or(false) {
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(60)).await;
                    }
                }
                let _ = win.set_size(LogicalSize::new(480.0_f64, 270.0_f64));
                let _ = win.set_always_on_top(true);
            } else {
                let _ = win.set_always_on_top(false);
                let _ = crate::native_ui::set_window_opacity(app, &win, 1.0);
                let (width, height) = if is_split { (1100.0, 720.0) } else { (1280.0, 800.0) };
                let _ = win.set_size(LogicalSize::new(width, height));
                let _ = win.center();
            }
            serde_json::json!({ "ok": true, "mini": next_mini, "fullscreen": false })
        }
        "set_window_opacity" => {
            let opacity = body["opacity"]
                .as_f64()
                .filter(|v| v.is_finite())
                .unwrap_or(1.0)
                .clamp(0.35, 1.0);
            let ok = crate::native_ui::set_window_opacity(app, &win, opacity).is_ok();
            json!({ "ok": ok, "opacity": opacity })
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
        "lock_status" => {
            let data = send_host_action_json(
                meta.fwd_hs, &meta.passcode, &meta.session_id, "privacy_status", Duration::from_millis(2000),
            ).await;
            json!({
                "ok": data.is_some(),
                "screenLocked": data.as_ref().and_then(|v| v["screen_locked"].as_bool()).unwrap_or(false),
                "prelogin": data.as_ref().and_then(|v| v["prelogin"].as_bool()).unwrap_or(false),
            })
        }
        "unlock_remote" if !is_split => {
            let Some(password) = body["password"]
                .as_str()
                .filter(|pw| !pw.is_empty() && pw.len() <= 256 && !pw.contains('\0'))
            else {
                return json!({ "ok": false, "wrong_password": true, "error": "请输入登录密码" });
            };
            send_unlock_remote(meta.fwd_hs, &meta.passcode, &meta.session_id, password).await
        }
        "set_privacy_curtain" if !is_split => {
            let enabled = body["enabled"].as_bool() == Some(true);
            let exclude_physical = body["excludePhysical"].as_bool() == Some(true);
            let timeout = Duration::from_millis(4500);
            let privacy_gen = body["privacyGen"].as_u64().filter(|&g| g > 0);
            let previous_gen = privacy_gen.unwrap_or_else(|| meta.last_privacy_gen.load(Ordering::Acquire));
            let guarded_action;
            let (action, fallback) = match (enabled, exclude_physical, privacy_gen) {
                (true, true, _) => ("privacy_on", Some("privacy_on_curtain_only")),
                (true, false, _) => ("privacy_on_curtain_only", None),
                (false, _, Some(gen)) => {
                    guarded_action = format!("privacy_off:{gen}");
                    (guarded_action.as_str(), Some("privacy_off"))
                }
                (false, _, None) => ("privacy_off", None),
            };
            let (status, mut data) =
                send_host_action_status_json(meta.fwd_hs, &meta.passcode, &meta.session_id, action, timeout).await;
            if let (Some(400 | 401), Some(fallback)) = (status, fallback) {
                data = send_host_action_json(meta.fwd_hs, &meta.passcode, &meta.session_id, fallback, timeout).await;
            }
            let mut curtain_active = data.as_ref().and_then(|v| v["curtain_active"].as_bool());
            let mut curtain_desired = data.as_ref().and_then(|v| v["curtain_desired"].as_bool());
            let mut confirmed_gen = data.as_ref().and_then(|v| v["privacy_gen"].as_u64()).unwrap_or(0);
            let mut physical_excluded = false;
            let ok = curtain_active == Some(enabled) && (enabled || curtain_desired != Some(true));
            if ok && enabled && exclude_physical && confirmed_gen > 0 {
                let exclude_action = format!("privacy_exclude_physical:{confirmed_gen}");
                if let (Some(200), Some(ex_data)) = send_host_action_status_json(
                    meta.fwd_hs, &meta.passcode, &meta.session_id, &exclude_action, timeout,
                ).await {
                    if let Some(active) = ex_data["curtain_active"].as_bool() {
                        curtain_active = Some(active);
                    }
                    if let Some(desired) = ex_data["curtain_desired"].as_bool() {
                        curtain_desired = Some(desired);
                    }
                    if let Some(gen) = ex_data["privacy_gen"].as_u64().filter(|&g| g > 0) {
                        confirmed_gen = gen;
                    }
                    physical_excluded = ex_data["backup_ready"].as_bool() == Some(true);
                }
            }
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
                "physicalExcluded": physical_excluded,
            })
        }
        "set_dpi_scale" if !is_split => {
            let percent = body["percent"]
                .as_u64()
                .and_then(|v| u32::try_from(v).ok())
                .unwrap_or(0);
            if !crate::protocol::is_valid_remote_dpi_scale(percent) {
                return json!({ "ok": false, "error": "无效的缩放比例" });
            }
            let dpi_action = format!("set_dpi_scale:{percent}");
            let (_, result) = request_host_action(
                meta.fwd_hs,
                &meta.passcode,
                &meta.session_id,
                &dpi_action,
                Duration::from_secs(4),
            )
            .await;
            result.unwrap_or_else(|| json!({ "ok": false }))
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
    let Some((size, rate_and_scale)) = action.strip_prefix("vdd_enter:").and_then(|mode| mode.split_once('@')) else {
        return false;
    };
    let Some((width, height)) = size.split_once('x') else { return false };
    let (fps, scale_ok) = match rate_and_scale.split_once('s') {
        Some((fps, scale)) => {
            let ok = scale.bytes().all(|byte| byte.is_ascii_digit())
                && scale.parse::<u32>().is_ok_and(crate::protocol::is_valid_remote_dpi_scale);
            (fps, ok)
        }
        None => (rate_and_scale, true),
    };
    let in_range = |value: &str, min: u32, max: u32, even: bool| -> bool {
        value.bytes().all(|byte| byte.is_ascii_digit()) && value.parse::<u32>().is_ok_and(|value| {
            (min..=max).contains(&value) && (!even || value % 2 == 0)
        })
    };
    scale_ok
        && in_range(width, 640, 4096, true)
        && in_range(height, 480, 2560, true)
        && in_range(fps, 30, 240, false)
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

const HOMELOOK_DIRECT_CSS: &str = concat!(
    "<style id=\"homelook-direct-css\">\n",
    include_str!("proxy_assets/shell.css"),
    "</style></head>",
);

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
    const _hlCap = (sz) => {
        if (!sz || !globalThis.__HOMELOOK_PROXY__ || globalThis.__HOMELOOK_PERF_MODE__ !== 'latency') return sz;
        const capH = globalThis.__HOMELOOK_LATENCY_MAX_HEIGHT__ > 0 ? globalThis.__HOMELOOK_LATENCY_MAX_HEIGHT__ : 1440;
        if (!(sz.width > 0 && sz.height > 0) || sz.height <= capH) return sz;
        const h = capH & ~1;
        return { width: Math.max(640, Math.round((sz.width * h) / sz.height) & ~1), height: h };
    };
    if (globalThis.__HOMELOOK_PROXY__) {
        const w = win || globalThis.window;
        if (globalThis.__HOMELOOK_FULLSCREEN__) {
            const iw = w?.innerWidth, ih = w?.innerHeight;
            if (iw > 0 && ih > 0) {
                const dpr = w.devicePixelRatio > 0 ? w.devicePixelRatio : 1;
                const a = Math.round(iw * dpr) & ~1, b = Math.round(ih * dpr) & ~1;
                if (a > 0 && b > 0) return _hlCap({ width: Math.max(a, b), height: Math.min(a, b) });
            }
        }
        if (globalThis.__HOMELOOK_PERF_MODE__ === 'latency') {
            const s = w && w.screen;
            if (s && s.width > 0 && s.height > 0) {
                const dpr = w.devicePixelRatio > 0 ? w.devicePixelRatio : 1;
                const a = Math.round(s.width * dpr) & ~1, b = Math.round(s.height * dpr) & ~1;
                if (a > 0 && b > 0) return _hlCap({ width: Math.max(a, b), height: Math.min(a, b) });
            }
        }
    }"#,
        1,
    )
    .replacen(
        "                allowUpscale: true,\n                matchDisplay: true,\n                followsScreen: true,\n                fallback: autoBox(dev, touch, tv, maxHeight),",
        "                allowUpscale: !globalThis.__HOMELOOK_PROXY__,\n                matchDisplay: !globalThis.__HOMELOOK_PROXY__,\n                followsScreen: true,\n                fallback: autoBox(dev, touch, tv, maxHeight),",
        1,
    )
}

fn is_rewritten_moonlight_path(path_only: &str) -> bool {
    matches!(
        path_only,
        "/" | "/index.html"
            | "/js/app.js"
            | "/js/util/pairingCrypto.js"
            | "/js/util/StreamResolution.js"
            | "/js/util/BrowserDetect.js"
            | "/js/stream/VideoDecodeWorker.js"
            | "/js/ui/StreamView.js"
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
                "            } else if (this._codecAuto) {\n                // The browser is asked about its AV1 only where the answer counts.\n                const av1 = hevcFailedHere()\n                    ? { hardware: await av1HardwareHere({ gecko: IS_GECKO }), gecko: IS_GECKO }\n                    : {};\n                streamingSettings.video_codec = autoLaunchCodec(\n                    host.serverCodecModeSupport || 0,\n                    undefined,\n                    undefined,\n                    undefined,\n                    av1,\n                );",
                "            } else if (this._codecAuto) {\n                if (window.__HOMELOOK_PROXY__ && typeof window.__HOMELOOK_PROBE_HW_CODECS__ === 'function' && typeof window.__HOMELOOK_PICK_AUTO_CODEC__ === 'function') {\n                    const hw = await window.__HOMELOOK_PROBE_HW_CODECS__();\n                    streamingSettings.video_codec = window.__HOMELOOK_PICK_AUTO_CODEC__(host.serverCodecModeSupport || 0, hw, {\n                        hdr: streamingSettings.hdr_enabled === true,\n                        chroma444: streamingSettings.chroma_444_enabled === true,\n                        hevcFailed: typeof hevcFailedHere === 'function' && hevcFailedHere(),\n                        av1Failed: typeof av1FailedHere === 'function' && av1FailedHere(),\n                    });\n                } else {\n                    // The browser is asked about its AV1 only where the answer counts.\n                    const av1 = hevcFailedHere()\n                        ? { hardware: await av1HardwareHere({ gecko: IS_GECKO }), gecko: IS_GECKO }\n                        : {};\n                    streamingSettings.video_codec = autoLaunchCodec(\n                        host.serverCodecModeSupport || 0,\n                        undefined,\n                        undefined,\n                        undefined,\n                        av1,\n                    );\n                }\n            } else if (window.__HOMELOOK_PROXY__ && streamingSettings.video_codec === 'av1' && typeof window.__HOMELOOK_PROBE_HW_CODECS__ === 'function' && typeof window.__HOMELOOK_PICK_AUTO_CODEC__ === 'function') {\n                const hw = await window.__HOMELOOK_PROBE_HW_CODECS__();\n                if (!hw.av1) {\n                    const fallback = window.__HOMELOOK_PICK_AUTO_CODEC__(host.serverCodecModeSupport || 0, { ...hw, av1: false, av1_10bit: false }, {\n                        hdr: streamingSettings.hdr_enabled === true,\n                        chroma444: streamingSettings.chroma_444_enabled === true,\n                        hevcFailed: typeof hevcFailedHere === 'function' && hevcFailedHere(),\n                        av1Failed: true,\n                    });\n                    streamingSettings.video_codec = fallback;\n                    window.__HOMELOOK_ON_DOWNGRADE__?.(['本机不支持 AV1 硬件解码，已自动切换至 ' + (fallback === 'hevc' ? 'HEVC' : 'H.264') + ' 硬解']);\n                }",
            )
            .replace(
                "        const autoInstead =\n            streamingSettings.video_codec === 'h264' || streamingSettings.video_codec === 'av1';",
                "        const autoInstead =\n            streamingSettings.video_codec === 'h264' || (streamingSettings.video_codec === 'av1' && !(window.__HOMELOOK_PROXY__ && window.__HOMELOOK_HW_CODECS__?.av1_10bit === true));",
            )
            .replace(
                "            streamingSettings.hdr_enabled =\n                hdrOverride === true || (cap.ok && !this._nativeHdrDeclined);",
                "            streamingSettings.hdr_enabled =\n                hdrOverride === true || ((window.__HOMELOOK_PROXY__ ? streamingSettings.hdr_enabled === true && !streamingSettings.chroma_444_enabled : true) && cap.ok && !this._nativeHdrDeclined);",
            )
            .replace(
                "        settings.hdr_enabled = cap.ok && !this._nativeHdrDeclined;",
                "        settings.hdr_enabled = (window.__HOMELOOK_PROXY__ ? settings.hdr_enabled === true && !settings.chroma_444_enabled : true) && cap.ok && !this._nativeHdrDeclined;",
            )
            // Release builds discard the saved algorithm. Use the choice made
            // for this launch (including standby views). MediaTrack has no canvas.
            .replace(
                "const videoEnhancementAlgo = launchEnhancerAlgo(",
                r#"const hlEnhancer = internalTransport !== 'webrtc-media'
            && window.__HOMELOOK_VIEW_ENHANCER__?.(result);
        if (hlEnhancer) videoEnhancement = 'on';
        const videoEnhancementAlgo = hlEnhancer || launchEnhancerAlgo("#,
            )
            .replace(
                "fpsAuto: this._fpsAuto === true,",
                "fpsAuto: this._fpsAuto === true && !window.__HOMELOOK_VIEW_FPS_CAPPED__?.(result),",
            )
            .replace(
                "MoonlightApp.init();",
                r#"window.__HOMELOOK_APP__ = typeof MoonlightApp !== 'undefined' ? MoonlightApp : undefined;
window.__HOMELOOK_DEVICE_PIXEL_SIZE__ = typeof devicePixelSize !== 'undefined' ? devicePixelSize : undefined;
window.__HOMELOOK_RESOLVE_STREAM_SIZE__ = typeof resolveStreamSize !== 'undefined' ? resolveStreamSize : undefined;
window.__HOMELOOK_HDR_CAPABILITY__ = typeof hdrClientCapability !== 'undefined' ? hdrClientCapability : undefined;
window.__HOMELOOK_PICK_AUTO_CODEC__ = function(hostCodecs, hw, opts) {
  const mask = Number(hostCodecs) || 0;
  const o = opts || {};
  const wantHdr = o.hdr === true;
  const want444 = o.chroma444 === true;
  const hevcFailed = o.hevcFailed === true;
  const av1Failed = o.av1Failed === true;
  const SCM_MASK_HEVC = 0x0f00;
  const SCM_HEVC_MAIN10 = 0x0200;
  const SCM_MASK_AV1 = 0xf0000;
  const SCM_AV1_MAIN10 = 0x20000;
  const hostAv1 = wantHdr ? (mask & SCM_AV1_MAIN10) !== 0 : (mask & SCM_MASK_AV1) !== 0;
  const hostHevc = mask === 0 || (wantHdr ? (mask & SCM_HEVC_MAIN10) !== 0 : (mask & SCM_MASK_HEVC) !== 0);
  const clientAv1 = wantHdr ? hw?.av1_10bit === true : hw?.av1 === true;
  const clientHevc = wantHdr ? (hw?.hevc_10bit === true || hw?.hevc === true) : hw?.hevc !== false;
  if (!want444 && !av1Failed && hostAv1 && clientAv1) return 'av1';
  if (!hevcFailed && hostHevc && clientHevc) return 'hevc';
  return 'h264';
};
window.__HOMELOOK_PROBE_HW_CODECS__ = function(force) {
  if (!force && window.__HOMELOOK_HW_CODECS_PROMISE__) return window.__HOMELOOK_HW_CODECS_PROMISE__;
  const probe = (async () => {
    const native = window.__HOMELOOK_CONTEXT__?.clientHardwareCodecs || {};
    const vd = typeof VideoDecoder !== 'undefined' && typeof VideoDecoder.isConfigSupported === 'function' ? VideoDecoder : null;
    const mc = typeof navigator !== 'undefined' && navigator.mediaCapabilities && typeof navigator.mediaCapabilities.decodingInfo === 'function'
      ? navigator.mediaCapabilities : null;
    const isGecko = typeof IS_GECKO !== 'undefined' && IS_GECKO;
    const isWebKit = (typeof IS_WEBKIT !== 'undefined' && IS_WEBKIT)
      || (typeof navigator !== 'undefined'
        && /AppleWebKit/i.test(navigator.userAgent || '')
        && !/Chrome|Chromium|Edg|OPR|Firefox|FxiOS|CriOS/i.test(navigator.userAgent || ''));
    const withTimeout = (p, ms = 800) => Promise.race([
      Promise.resolve(p).catch(() => false),
      new Promise(resolve => setTimeout(() => resolve(false), ms)),
    ]);
    const askVd = async (strings, preferHw = true) => {
      if (!vd) return false;
      for (const codec of strings) {
        const cfg = {
          codec,
          codedWidth: 1920,
          codedHeight: 1080,
          ...(preferHw ? { hardwareAcceleration: 'prefer-hardware' } : {}),
        };
        const r = await withTimeout(vd.isConfigSupported(cfg).then(res => !!(res && res.supported)));
        if (r) return true;
      }
      return false;
    };
    const askMcPowerEfficient = async (contentType) => {
      if (!mc) return null;
      return withTimeout(
        mc.decodingInfo({
          type: 'media-source',
          video: { contentType, width: 1920, height: 1080, bitrate: 10e6, framerate: 60 },
        }).then(res => (res && typeof res.powerEfficient === 'boolean' ? !!(res.supported && res.powerEfficient) : null)),
      );
    };
    const probeAv1 = async (strings, contentType) => {
      if (native.av1 === false) return false;
      if (isGecko) {
        const pe = await askMcPowerEfficient(contentType);
        return pe === true;
      }
      const vdOk = (await askVd(strings, true))
        || (native.av1 === true && await askVd(strings, false));
      if (!vdOk) return false;
      if (native.av1 === true) return true;
      if (isWebKit) {
        const pe = await askMcPowerEfficient(contentType);
        return pe === true;
      }
      return true;
    };
    const probeHevc = async (strings) => {
      if (native.hevc === false) return false;
      if (vd) {
        if (await askVd(strings, true)) return true;
        if (native.hevc === true && await askVd(strings, false)) return true;
        return false;
      }
      return native.hevc === true;
    };
    const probeH264 = async () => {
      if (native.h264 === false) return false;
      if (!vd) return true;
      return (await askVd(['avc1.640033', 'avc1.42E01F'], true)) || (await askVd(['avc1.640033', 'avc1.42E01F'], false));
    };
    const [av1, av1_10bit, hevc, hevc_10bit, h264] = await Promise.all([
      probeAv1(['av01.0.08M.08', 'av01.0.12M.08'], 'video/mp4; codecs="av01.0.08M.08"'),
      probeAv1(['av01.0.08M.10', 'av01.0.12M.10'], 'video/mp4; codecs="av01.0.08M.10"'),
      probeHevc(['hvc1.1.6.L153.B0', 'hev1.1.6.L153.B0', 'hvc1.1.6.L123.B0']),
      probeHevc(['hvc1.2.4.L153.B0', 'hev1.2.4.L153.B0']),
      probeH264(),
    ]);
    const result = { av1, av1_10bit, hevc, hevc_10bit, h264, native };
    window.__HOMELOOK_HW_CODECS__ = result;
    return result;
  })();
  window.__HOMELOOK_HW_CODECS_PROMISE__ = probe;
  return probe;
};
window.__HOMELOOK_CLAMP_STREAM_SETTINGS__ = async function(streamingSettings, host, appInstance) {
  if (!streamingSettings || typeof streamingSettings !== 'object') return streamingSettings;
  const targetApp = appInstance || window.__HOMELOOK_APP__;
  const downgrades = [];
  const autoRequested = streamingSettings.video_codec === 'auto'
    || (typeof CODEC_AUTO !== 'undefined' && streamingSettings.video_codec === CODEC_AUTO);
  let codecAuto = autoRequested;
  const hw = await window.__HOMELOOK_PROBE_HW_CODECS__();
  const hostMask = host?.serverCodecModeSupport || 0;
  const hevcFailed = typeof hevcFailedHere === 'function' && hevcFailedHere();
  const av1Failed = typeof av1FailedHere === 'function' && av1FailedHere();
  if (targetApp?._plainHttpTv && typeof plainHttpLaunchCodec === 'function') {
    const tvCodec = plainHttpLaunchCodec(streamingSettings.video_codec);
    if (tvCodec !== streamingSettings.video_codec) {
      codecAuto = true;
      streamingSettings.video_codec = tvCodec;
    }
  } else if (codecAuto) {
    streamingSettings.video_codec = window.__HOMELOOK_PICK_AUTO_CODEC__(hostMask, hw, {
      hdr: streamingSettings.hdr_enabled === true,
      chroma444: streamingSettings.chroma_444_enabled === true,
      hevcFailed,
      av1Failed,
    });
  } else if (streamingSettings.video_codec === 'av1' && !hw.av1) {
    const fallback = window.__HOMELOOK_PICK_AUTO_CODEC__(hostMask, { ...hw, av1: false, av1_10bit: false }, {
      hdr: streamingSettings.hdr_enabled === true,
      chroma444: streamingSettings.chroma_444_enabled === true,
      hevcFailed,
      av1Failed: true,
    });
    streamingSettings.video_codec = fallback;
    downgrades.push('本机不支持 AV1 硬件解码，已自动切换至 ' + (fallback === 'hevc' ? 'HEVC' : 'H.264') + ' 硬解');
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
      const why = cap?.reason
        || (cap?.webgpu === false ? '当前窗口 WebView 暂不支持 WebGPU HDR'
          : cap?.display === false ? '当前显示器未开启 HDR'
          : cap?.decode === false ? '当前设备不支持 10-bit HDR 解码'
          : '当前屏幕或解码器不支持 HDR');
      downgrades.push(why + '，已回退至 SDR');
    }
  }
  if (codecAuto && streamingSettings.video_codec === 'h264' && streamingSettings.hdr_enabled) {
    downgrades.push('当前自动编码不支持 HDR，已回退至 SDR');
    streamingSettings.hdr_enabled = false;
  }
  if (codecAuto && streamingSettings.video_codec === 'av1') {
    if (streamingSettings.chroma_444_enabled) {
      streamingSettings.video_codec = hw.hevc && !hevcFailed ? 'hevc' : 'h264';
    } else if (streamingSettings.hdr_enabled && !hw.av1_10bit) {
      streamingSettings.video_codec = hw.hevc_10bit && !hevcFailed ? 'hevc' : 'h264';
      if (streamingSettings.video_codec === 'h264') {
        downgrades.push('当前自动编码不支持 HDR，已回退至 SDR');
        streamingSettings.hdr_enabled = false;
      }
    }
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
        "/js/util/BrowserDetect.js" => {
            let webkit_ua_needle =
                "    return /safari/i.test(ua) && !/chrome|chromium|crios|android|firefox|fxios|edg/i.test(ua);";
            let enhancer_needle =
                "    if (IS_IOS && hasWebGpu()) return 'mwsr' + mode;\n    return 'gl-mwsr' + mode;";
            let plain_needle =
                "export function plainPresenterIsWebGpu() {\n    return isEntryMaliGpu() && hasWebGpu();\n}";
            if !text.contains(webkit_ua_needle)
                && !text.contains(enhancer_needle)
                && !text.contains(plain_needle)
            {
                return None;
            }
            // macOS Tauri WKWebView omits "Safari/..." from its default userAgent ("AppleWebKit/605.1.15"),
            // and WebKit's Canvas2D.drawImage / WebGL2.texSubImage2D both stall the main thread for 20-35ms
            // reading back IOSurface VideoFrames. Recognize macOS WKWebView as IS_WEBKIT and route both
            // enhanced and plain ('off') WebKit streams to WebGPU (Metal importExternalTexture) when available.
            let mut patched = text.to_owned();
            if patched.contains(webkit_ua_needle) {
                patched = patched.replacen(
                    webkit_ua_needle,
                    "    return (/safari/i.test(ua) || (/applewebkit/i.test(ua) && /macintosh|mac os x/i.test(ua))) && !/chrome|chromium|crios|android|firefox|fxios|edg|opr/i.test(ua);",
                    1,
                );
            }
            if patched.contains(enhancer_needle) {
                patched = patched.replacen(
                    enhancer_needle,
                    "    if (IS_WEBKIT && hasWebGpu()) return 'mwsr' + mode;\n    if (IS_WEBKIT) return 'off';\n    return 'gl-mwsr' + mode;",
                    1,
                );
            }
            if patched.contains(plain_needle) {
                patched = patched.replacen(
                    plain_needle,
                    "export function plainPresenterIsWebGpu() {\n    return (IS_WEBKIT || isEntryMaliGpu()) && hasWebGpu();\n}",
                    1,
                );
            }
            Some(patched.into_bytes())
        }
        "/js/stream/VideoDecodeWorker.js" => {
            let phase_b = concat!(
                "        const cfg = cfgs[idx];\n",
                "        VideoDecoder.isConfigSupported(cfg)\n",
                "            .then((r) => {\n",
                "                if (r.supported) {\n",
                "                    try {\n",
                "                        S.decoder.configure(cfg);\n",
                "                        S.decoderConfigured = true;\n",
                "                        S.decoderConfiguring = false;\n",
                "                        S._noDescription = false;\n",
                "                        flushPendingFrames();\n",
                "                    } catch (e) {\n",
                "                        S.decoderConfiguring = false;\n",
                "                        handleHevcFallback();\n",
                "                    }\n",
                "                } else {\n",
                "                    tryNext(idx + 1);\n",
                "                }\n",
                "            })\n",
                "            .catch(() => tryNext(idx + 1));",
            );
            if !text.contains(phase_b) {
                return None;
            }
            let patched = text.replacen(
                phase_b,
                concat!(
                    "        const cfg = cfgs[idx];\n",
                    "        const hwCfg = { ...cfg, hardwareAcceleration: 'prefer-hardware' };\n",
                    "        const applyB = (chosen) => {\n",
                    "            try {\n",
                    "                S.decoder.configure(chosen);\n",
                    "                S.decoderConfigured = true;\n",
                    "                S.decoderConfiguring = false;\n",
                    "                S._noDescription = false;\n",
                    "                S._activeDecoderCfg = chosen;\n",
                    "                flushPendingFrames();\n",
                    "            } catch (e) {\n",
                    "                S.decoderConfiguring = false;\n",
                    "                handleHevcFallback();\n",
                    "            }\n",
                    "        };\n",
                    "        VideoDecoder.isConfigSupported(hwCfg)\n",
                    "            .then((hr) => hr && hr.supported\n",
                    "                ? applyB(hwCfg)\n",
                    "                : VideoDecoder.isConfigSupported(cfg).then((r) => (r && r.supported ? applyB(cfg) : tryNext(idx + 1))))\n",
                    "            .catch(() => tryNext(idx + 1));",
                ),
                1,
            );
            Some(patched.into_bytes())
        }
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
            let mut script = format!("{before}{timer}{body}25000);{rest}")
                // WebGPU's quality kernel supports a QP-sensitive input pass as
                // well as its final sharpening pass. Leave fine detail alone at low QP.
                .replace(
                    "this._mwsrDeblock = algo === 'mwsr' ? mwsrDeblock : null;",
                    "this._mwsrDeblock = algo === 'mwsr-q' && globalThis.__HOMELOOK_MAC_DESKTOP__ ? 'qp' : algo === 'mwsr' ? mwsrDeblock : null;",
                )
                .replace("this._appleKeyboard ? e.metaKey && !e.ctrlKey : e.ctrlKey",
                    "this._appleKeyboard && !e.hlSwapped ? e.metaKey && !e.ctrlKey : e.ctrlKey")
                .replace("this._appleKeyboard && e.metaKey && !StreamView.MODIFIER_CODES.has(e.code)",
                    "this._appleKeyboard && (e.hlSwapped ? e.ctrlKey : e.metaKey) && !StreamView.MODIFIER_CODES.has(e.code)")
                .replace(
                    "const tvSink = tvPresentsThroughSink({ tv: IS_TV, hdr, algo, forceCanvas2d, devCanvas2d });",
                    "const tvSink = tvPresentsThroughSink({ tv: IS_TV || (!IS_IOS && !wantWebGpu && typeof navigator !== 'undefined' && /AppleWebKit/i.test(navigator.userAgent || '') && !/Chrome|Chromium|Edg|OPR|Firefox|FxiOS|CriOS/i.test(navigator.userAgent || '') && !!videoSinkCtor()), hdr, algo, forceCanvas2d, devCanvas2d });",
                );
            // Safari / macOS WKWebView takes HEVC Phase B (AVCC with description). Probe and
            // configure prefer-hardware first and preserve _activeDecoderCfg for queue flushes.
            // Note: StreamView.js ends with a multi-line `.catch((err) => { ... })`, so match
            // up to the `.then(...)` closing paren so both single- and multi-line catch match.
            let phase_b = concat!(
                "            const cfg = cfgs[idx];\n",
                "            VideoDecoder.isConfigSupported(cfg)\n",
                "                .then((r) => {\n",
                "                    if (r.supported) {\n",
                "                        try {\n",
                "                            this.decoder.configure(cfg);\n",
                "                            this.decoderConfigured = true;\n",
                "                            this.decoderConfiguring = false;\n",
                "                            this._noDescription = false;\n",
                "                            console.log('[StreamView] Phase B OK: ' + cfg.codec);\n",
                "                            this.flushPendingFrames();\n",
                "                        } catch (e) {\n",
                "                            console.error('[StreamView] Phase B configure() fail:', e.message);\n",
                "                            this.decoderConfiguring = false;\n",
                "                            // configure() throw leaves decoder in unknown state — abort\n",
                "                            this._handleHevcFallback();\n",
                "                        }\n",
                "                    } else {\n",
                "                        tryNext(idx + 1);\n",
                "                    }\n",
                "                })",
            );
            if script.contains(phase_b) {
                script = script.replacen(
                    phase_b,
                    concat!(
                        "            const cfg = cfgs[idx];\n",
                        "            const hwCfg = { ...cfg, hardwareAcceleration: 'prefer-hardware' };\n",
                        "            const applyB = (chosen) => {\n",
                        "                try {\n",
                        "                    this.decoder.configure(chosen);\n",
                        "                    this.decoderConfigured = true;\n",
                        "                    this.decoderConfiguring = false;\n",
                        "                    this._noDescription = false;\n",
                        "                    this._activeDecoderCfg = chosen;\n",
                        "                    console.log('[StreamView] Phase B OK: ' + chosen.codec + ' hw=' + (chosen.hardwareAcceleration || 'none'));\n",
                        "                    this.flushPendingFrames();\n",
                        "                } catch (e) {\n",
                        "                    console.error('[StreamView] Phase B configure() fail:', e.message);\n",
                        "                    this.decoderConfiguring = false;\n",
                        "                    // configure() throw leaves decoder in unknown state — abort\n",
                        "                    this._handleHevcFallback();\n",
                        "                }\n",
                        "            };\n",
                        "            VideoDecoder.isConfigSupported(hwCfg)\n",
                        "                .then((hr) => hr && hr.supported\n",
                        "                    ? applyB(hwCfg)\n",
                        "                    : VideoDecoder.isConfigSupported(cfg).then((r) => (r && r.supported ? applyB(cfg) : tryNext(idx + 1))))",
                    ),
                    1,
                );
            }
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

    const DISPLAY_SIMULATION: &str = include_str!("proxy_assets/display_sim.js");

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
        let peers = br#"[{"ipv4":"10.1.1.10","cost":"p2p","tunnel_proto":"udp"},{"ipv4":"10.1.1.1/24","cost":"Relay(2)","lat_ms":210,"tunnel_proto":"tcp"}]"#;
        let route = parse_tunnel_route(peers, "10.1.1.1").unwrap();
        assert_eq!(route["path"], "relay");
        assert_eq!(route["proto"], "tcp");
        assert_eq!(route["rttMs"], 210);
        let direct = parse_tunnel_route(peers, "10.1.1.10").unwrap();
        assert_eq!(direct["path"], "direct");
        assert_eq!(direct["proto"], "udp");
        assert!(parse_tunnel_route(peers, "10.1.1.2").is_none());
        for rate in [29, 30, 120, 144, 240, 241] {
            assert_eq!(valid_vdd_enter_action(&format!("vdd_enter:1920x1080@{rate}")), (30..=240).contains(&rate));
        }
        assert!(valid_vdd_enter_action("vdd_enter:3840x2160@120s200"));
        assert!(valid_vdd_enter_action("vdd_enter:2560x1440@120s150"));
        assert!(!valid_vdd_enter_action("vdd_enter:2560x1440@120s133"));
    }

    #[test]
    fn detects_conflicting_public_ipv4s_from_easytier_node_json() {
        let hijacked = br#"{"stun_info":{"public_ip":["198.51.100.10","2001:db8::1","203.0.113.20"]}}"#;
        let clean = br#"{"stun_info":{"public_ip":["198.51.100.10","2001:db8::1"]}}"#;
        let duplicate = br#"{"stun_info":{"public_ip":["198.51.100.10","198.51.100.10"]}}"#;
        assert!(has_conflicting_public_ipv4s(hijacked));
        assert!(!has_conflicting_public_ipv4s(clean));
        assert!(!has_conflicting_public_ipv4s(duplicate));
        assert!(!has_conflicting_public_ipv4s(b"{}"));
        assert!(!has_conflicting_public_ipv4s(b"not-json"));
    }

    #[test]
    fn windows_requests_a_full_hd_mac_desktop_before_the_first_frame() {
        assert!(!mac_desktop_hint("windows", None));
        assert!(mac_desktop_hint("windows", Some("macos")));
        assert!(!mac_desktop_hint("macos", Some("windows")));
        assert!(!mac_desktop_hint("windows", Some("windows")));
        assert_eq!(mac_desktop_size(3840, 2160, true, false, 150), (1920, 1080));
        assert_eq!(mac_desktop_size(1500, 900, true, true, 150), (1920, 1152));
        assert_eq!(mac_desktop_size(2560, 1600, true, true, 150), (1920, 1200));
        assert_eq!(mac_desktop_size(1280, 720, false, false, 150), (1920, 1080));
        assert_eq!(mac_desktop_size(3840, 2160, false, false, 150), (3840, 2160));
        let (w, h) = mac_desktop_size(1920, 1080, true, false, 300);
        let zoomed = crate::native_ui::compute_macos_hidpi_layout(w, h, 60, 300);
        assert_eq!((zoomed.pixel_width, zoomed.pixel_height), (1920, 1080));
        let layout = crate::native_ui::compute_macos_hidpi_layout(1920, 1080, 60, 150);
        assert_eq!((layout.pixel_width, layout.pixel_height), (2560, 1440));
    }

    #[test]
    fn public_relay_vdd_fits_custom_modes_without_upscaling() {
        assert_eq!(public_relay_size(false, 3024, 1964), (1600, 900));
        assert_eq!(public_relay_size(true, 2560, 1600), (1440, 900));
        assert_eq!(public_relay_size(true, 3440, 1440), (1600, 670));
        assert_eq!(public_relay_size(true, 1280, 720), (1280, 720));
    }

    #[test]
    fn display_launch_and_transport_recovery() {
        let context = json!({
            "origin": "http://localhost:49200", "hostName": "Test host", "safePin": "123456",
            "controllerMonitors": 2, "rawStreamSettings": crate::host::StreamSettings::default(),
        });
        let init = build_direct_stream_init_js(&context.to_string(), json!({}));
        let init = serde_json::to_string(&init).unwrap();
        // Like the release renderer, use the original settings (not the POST
        // body) and resolve saved algorithms to auto before creating the view.
        let app_script = rewrite_moonlight_asset("/js/app.js", br#"
window.rendererFor = (result, streamingSettings, internalTransport) => {
    let videoEnhancement = streamingSettings.video_enhancement === 'on' ? 'on' : 'off';
    if (internalTransport === 'webrtc-media') videoEnhancement = 'off';
    const launchEnhancerAlgo = () => 'auto';
    const videoEnhancementAlgo = launchEnhancerAlgo(streamingSettings.video_enhancement_algo, false);
    return [videoEnhancement, videoEnhancementAlgo].join('/');
};
MoonlightApp.init();"#).unwrap();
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
    async fn session_end_falls_back_to_legacy_action_on_400_and_401() {
        use tokio::io::{AsyncBufReadExt, BufReader};

        for status_line in ["400 Bad Request", "401 Unauthorized"] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let host = async {
                for (expected_action, response) in [
                    (
                        "session_end:7",
                        format!("HTTP/1.1 {status_line}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"),
                    ),
                    (
                        "session_end",
                        "HTTP/1.1 200 OK\r\nContent-Length: 11\r\nConnection: close\r\n\r\n{\"ok\":true}".into(),
                    ),
                ] {
                    let (stream, _) = listener.accept().await.unwrap();
                    let mut stream = BufReader::new(stream);
                    let mut request = String::new();
                    stream.read_line(&mut request).await.unwrap();
                    assert!(
                        request.starts_with(&format!("GET /api/host-action?action={expected_action}&")),
                        "unexpected request: {request}"
                    );
                    loop {
                        request.clear();
                        assert_ne!(stream.read_line(&mut request).await.unwrap(), 0);
                        if request == "\r\n" {
                            break;
                        }
                    }
                    stream.get_mut().write_all(response.as_bytes()).await.unwrap();
                }
            };
            tokio::time::timeout(Duration::from_secs(5), async {
                tokio::join!(
                    send_session_end(port, "passcode", "test-session", 7, true),
                    host,
                );
            }).await.unwrap();
        }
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
        state.lock().await.sessions.insert(
            "target".into(),
            SessionHandle::new(1, SessionPhase::Starting(cancel_tx), Some(pending_end_rx)),
        );

        let host = async {
            assert!(cancel_rx.await.is_err());
            assert!(pending_end_tx.send(SessionEndNotification {
                port, passcode: "passcode".into(), session_id: "test-session".into(),
                privacy_gen: 0, vdd_needs_exit: true,
            }).is_ok());
            for (action, status, body) in [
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
    async fn duplicate_starting_session_is_rejected_without_cancelling_inflight_connect() {
        let state = SessionManager::new();
        let (cancel_tx_1, mut cancel_rx_1) = oneshot::channel();
        let (end_tx_1, end_rx_1) = oneshot::channel();
        let gen1 = state
            .lock()
            .await
            .begin_starting_session("123456789", cancel_tx_1, end_rx_1)
            .await
            .unwrap();
        assert_eq!(gen1, 1);

        let (cancel_tx_2, _cancel_rx_2) = oneshot::channel();
        let (_end_tx_2, end_rx_2) = oneshot::channel();
        let dup = state
            .lock()
            .await
            .begin_starting_session("123456789", cancel_tx_2, end_rx_2)
            .await;
        assert_eq!(dup.unwrap_err(), "正在连接该设备，请稍候");
        assert!(matches!(cancel_rx_1.try_recv(), Err(oneshot::error::TryRecvError::Empty)));

        drop(end_tx_1);
        shutdown_all_sessions(&state).await.unwrap();
        assert!(cancel_rx_1.await.is_err());
    }

    #[tokio::test]
    async fn shutdown_cancels_pending_sessions_and_allows_a_retry() {
        let state = SessionManager::new();
        for synchronous in [false, true] {
            let (cancel_tx, cancel_rx) = oneshot::channel();
            state.lock().await.sessions.insert(
                "target".into(),
                SessionHandle::new(1, SessionPhase::Starting(cancel_tx), None),
            );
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

        let app_js = b"if (window.location.protocol === 'http:' && (await this._initPlainHttpTv())) return;\nif (window.location.protocol === 'http:' && !this._plainHttpTv) { this._renderInsecureGate(main); }\nawait BackendClient.quitApp(host.uuid, { session_slot: 0 });\n            streamingSettings.hdr_enabled =\n                hdrOverride === true || (cap.ok && !this._nativeHdrDeclined);\n        settings.hdr_enabled = cap.ok && !this._nativeHdrDeclined;\nMoonlightApp.init();";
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
        assert!(out_app.contains("window.__HOMELOOK_PROXY__ ? streamingSettings.hdr_enabled === true && !streamingSettings.chroma_444_enabled : true"));
        assert!(out_app.contains("window.__HOMELOOK_PROXY__ ? settings.hdr_enabled === true && !settings.chroma_444_enabled : true"));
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
        let source = concat!(
            "export function devicePixelSize(win) { return (win || globalThis.window).screen; }\n",
            "export function resolveDevice(dev, touch, tv, maxHeight) {\n",
            "    return {\n",
            "                allowUpscale: true,\n",
            "                matchDisplay: true,\n",
            "                followsScreen: true,\n",
            "                fallback: autoBox(dev, touch, tv, maxHeight),\n",
            "    };\n",
            "}\n",
        ).as_bytes();
        let script = rewrite_moonlight_asset("/js/util/StreamResolution.js", source).unwrap();
        let script = std::str::from_utf8(&script).unwrap().replace("export function", "function");
        let test = r#"
const assert = require('node:assert/strict');
function autoBox() { return { width: 2216, height: 1440 }; }
globalThis.window = {
    screen: { width: 1512, height: 982 },
    innerWidth: 1441, innerHeight: 901, devicePixelRatio: 1.5,
};
globalThis.__HOMELOOK_FULLSCREEN__ = true;
assert.deepEqual(devicePixelSize(), window.screen);
assert.equal(resolveDevice().matchDisplay, true);
assert.equal(resolveDevice().allowUpscale, true);
globalThis.__HOMELOOK_PROXY__ = true;
assert.deepEqual(devicePixelSize(), { width: 2162, height: 1352 });
assert.equal(resolveDevice().matchDisplay, false);
assert.equal(resolveDevice().allowUpscale, false);
assert.deepEqual(devicePixelSize({ innerWidth: 701, innerHeight: 901 }), { width: 900, height: 700 });
assert.deepEqual(devicePixelSize({ innerWidth: 0, screen: window.screen }), window.screen);
globalThis.__HOMELOOK_FULLSCREEN__ = false;
assert.deepEqual(devicePixelSize(), window.screen);
globalThis.__HOMELOOK_PERF_MODE__ = 'latency';
globalThis.__HOMELOOK_LATENCY_MAX_HEIGHT__ = 1080;
globalThis.__HOMELOOK_FULLSCREEN__ = true;
assert.deepEqual(devicePixelSize({ innerWidth: 1512, innerHeight: 949, devicePixelRatio: 2 }), { width: 1720, height: 1080 });
globalThis.__HOMELOOK_FULLSCREEN__ = false;
assert.deepEqual(devicePixelSize({ screen: { width: 1512, height: 982 }, devicePixelRatio: 2 }), { width: 1662, height: 1080 });
globalThis.__HOMELOOK_PERF_MODE__ = 'balanced';
"#;
        run_node(&format!("{script}\n{test}"));
    }

    #[test]
    fn rewrites_only_the_stream_first_frame_timer() {
        let script = b"setTimeout(before, 15000);\nthis._noVideoTimer = setTimeout(() => {\n    console.error('No video 15s after connect');\n  }, 15000);\nsetTimeout(after, 15000);";
        let rewritten = rewrite_moonlight_asset("/js/ui/StreamView.js", script).unwrap();
        assert_eq!(rewritten, b"setTimeout(before, 15000);\nthis._noVideoTimer = setTimeout(() => {\n    console.error('No video 25s after connect');\n  }, 25000);\nsetTimeout(after, 15000);".to_vec());
    }

    #[test]
    fn browser_detect_routes_webkit_away_from_webgl_mwsr() {
        assert!(is_rewritten_moonlight_path("/js/util/BrowserDetect.js"));
        let src = concat!(
            "function detectWebKit(ua, IS_IOS = false) {\n",
            "    if (IS_IOS) return true;\n",
            "    return /safari/i.test(ua) && !/chrome|chromium|crios|android|firefox|fxios|edg/i.test(ua);\n",
            "}\n",
            "export function pickAutoEnhancer({ hdr = false } = {}) {\n",
            "    const mode = '';\n",
            "    if (IS_IOS && hasWebGpu()) return 'mwsr' + mode;\n",
            "    return 'gl-mwsr' + mode;\n",
            "}\n",
            "export function plainPresenterIsWebGpu() {\n",
            "    return isEntryMaliGpu() && hasWebGpu();\n",
            "}\n",
        ).as_bytes();
        let out = String::from_utf8(rewrite_moonlight_asset("/js/util/BrowserDetect.js", src).unwrap()).unwrap();
        let body = out.replace("export function", "function");
        let test = r#"
const assert = require('node:assert/strict');
// macOS WKWebView omits "Safari/..." from default UA; Chrome/Edge on macOS/Windows include Chrome/Edg.
assert.equal(detectWebKit('Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko)'), true);
assert.equal(detectWebKit('Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36'), false);
assert.equal(detectWebKit('Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36 Edg/131.0.0.0'), false);
let IS_WEBKIT = true, gpu = true, mali = false;
function hasWebGpu() { return gpu; }
function isEntryMaliGpu() { return mali; }
assert.equal(pickAutoEnhancer(), 'mwsr');
assert.equal(plainPresenterIsWebGpu(), true);
gpu = false;
assert.equal(pickAutoEnhancer(), 'off');
assert.equal(plainPresenterIsWebGpu(), false);
IS_WEBKIT = false; gpu = true;
assert.equal(pickAutoEnhancer(), 'gl-mwsr');
assert.equal(plainPresenterIsWebGpu(), false);
mali = true;
assert.equal(plainPresenterIsWebGpu(), true);
"#;
        run_node(&format!("{body}\n{test}"));
    }

    #[test]
    fn hevc_phase_b_prefers_hardware_decode_and_saves_active_cfg() {
        assert!(is_rewritten_moonlight_path("/js/ui/StreamView.js"));
        assert!(is_rewritten_moonlight_path("/js/stream/VideoDecodeWorker.js"));
        for path in [
            "/",
            "/index.html",
            "/js/app.js",
            "/js/util/pairingCrypto.js",
            "/js/util/StreamResolution.js",
            "/js/util/BrowserDetect.js",
            "/js/stream/VideoDecodeWorker.js",
            "/js/ui/StreamView.js",
        ] {
            assert!(is_rewritten_moonlight_path(path), "missing rewrite path {path}");
        }
        let sv_src = concat!(
            "function testStreamViewScope({ IS_TV, IS_IOS, wantWebGpu, hdr, algo, forceCanvas2d, devCanvas2d, tvPresentsThroughSink, videoSinkCtor, VideoDecoder, cfgs, tryNext }) {\n",
            "this._noVideoTimer = setTimeout(() => { console.error('No video 15s after connect'); }, 15000);\n",
            "        const tvSink = tvPresentsThroughSink({ tv: IS_TV, hdr, algo, forceCanvas2d, devCanvas2d });\n",
            "        const idx = 0;\n",
            "            const cfg = cfgs[idx];\n",
            "            VideoDecoder.isConfigSupported(cfg)\n",
            "                .then((r) => {\n",
            "                    if (r.supported) {\n",
            "                        try {\n",
            "                            this.decoder.configure(cfg);\n",
            "                            this.decoderConfigured = true;\n",
            "                            this.decoderConfiguring = false;\n",
            "                            this._noDescription = false;\n",
            "                            console.log('[StreamView] Phase B OK: ' + cfg.codec);\n",
            "                            this.flushPendingFrames();\n",
            "                        } catch (e) {\n",
            "                            console.error('[StreamView] Phase B configure() fail:', e.message);\n",
            "                            this.decoderConfiguring = false;\n",
            "                            // configure() throw leaves decoder in unknown state — abort\n",
            "                            this._handleHevcFallback();\n",
            "                        }\n",
            "                    } else {\n",
            "                        tryNext(idx + 1);\n",
            "                    }\n",
            "                })\n",
            "                .catch((err) => {\n",
            "                    console.error('[StreamView] Phase B isConfigSupported error:', err.message);\n",
            "                    tryNext(idx + 1);\n",
            "                });\n",
            "        return tvSink;\n",
            "}\n",
        );
        let sv_out = String::from_utf8(
            rewrite_moonlight_asset("/js/ui/StreamView.js", sv_src.as_bytes()).unwrap(),
        )
        .unwrap();
        assert!(sv_out.contains("hardwareAcceleration: 'prefer-hardware'"));
        assert!(sv_out.contains("this._activeDecoderCfg = chosen;"));
        assert!(!sv_out.contains("IS_WEBKIT"), "StreamView.js does not import IS_WEBKIT");

        let sv_json = serde_json::to_string(&sv_out).unwrap();
        let sv_exec_test = r#"
const assert = require('node:assert/strict');
const vm = require('node:vm');
(async () => {
  // Execute in strict VM explicitly WITHOUT IS_WEBKIT in global scope (matching StreamView.js imports).
  const ctx = {
    navigator: { userAgent: 'Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko)' },
    console,
    setTimeout: () => 1,
    clearTimeout: () => {},
  };
  vm.runInNewContext("'use strict';\n" + svCode + "\nglobalThis.fn = testStreamViewScope;", ctx);
  let configured = null;
  const self = {
    decoder: { configure: (c) => { configured = c; } },
    flushPendingFrames: () => {},
    _handleHevcFallback: () => { throw new Error('unexpected fallback'); },
  };
  // When WebGPU is active (wantWebGpu=true), tvSink stays false so WebGpuRenderer runs in worker.
  const sinkWithWebGpu = ctx.fn.call(self, {
    IS_TV: false, IS_IOS: false, wantWebGpu: true, hdr: false, algo: 'off',
    forceCanvas2d: false, devCanvas2d: false,
    tvPresentsThroughSink: (s) => s.tv === true && !s.hdr && s.algo === 'off',
    videoSinkCtor: () => function FakeSink() {},
    VideoDecoder: { isConfigSupported: async (c) => ({ supported: c.hardwareAcceleration === 'prefer-hardware' }) },
    cfgs: [{ codec: 'hvc1.1.6.L150.B0' }],
    tryNext: () => {},
  });
  assert.equal(sinkWithWebGpu, false);
  await new Promise((r) => setImmediate(r));
  assert.equal(configured.hardwareAcceleration, 'prefer-hardware');
  assert.equal(self._activeDecoderCfg.hardwareAcceleration, 'prefer-hardware');

  // When WebGPU is unavailable (wantWebGpu=false) and a main-thread videoSinkCtor exists on macOS WebKit, tvSink engages.
  const sinkFallback = ctx.fn.call(self, {
    IS_TV: false, IS_IOS: false, wantWebGpu: false, hdr: false, algo: 'off',
    forceCanvas2d: false, devCanvas2d: false,
    tvPresentsThroughSink: (s) => s.tv === true && !s.hdr && s.algo === 'off',
    videoSinkCtor: () => function FakeSink() {},
    VideoDecoder: { isConfigSupported: async () => ({ supported: true }) },
    cfgs: [{ codec: 'hvc1.1.6.L150.B0' }],
    tryNext: () => {},
  });
  assert.equal(sinkFallback, true);
})().catch((err) => { console.error(err); process.exit(1); });
"#;
        run_node(&format!("const svCode = {sv_json};\n{sv_exec_test}"));

        let wk_src = concat!(
            "        const cfg = cfgs[idx];\n",
            "        VideoDecoder.isConfigSupported(cfg)\n",
            "            .then((r) => {\n",
            "                if (r.supported) {\n",
            "                    try {\n",
            "                        S.decoder.configure(cfg);\n",
            "                        S.decoderConfigured = true;\n",
            "                        S.decoderConfiguring = false;\n",
            "                        S._noDescription = false;\n",
            "                        flushPendingFrames();\n",
            "                    } catch (e) {\n",
            "                        S.decoderConfiguring = false;\n",
            "                        handleHevcFallback();\n",
            "                    }\n",
            "                } else {\n",
            "                    tryNext(idx + 1);\n",
            "                }\n",
            "            })\n",
            "            .catch(() => tryNext(idx + 1));",
        );
        let wk_out = String::from_utf8(
            rewrite_moonlight_asset("/js/stream/VideoDecodeWorker.js", wk_src.as_bytes()).unwrap(),
        )
        .unwrap();
        assert!(wk_out.contains("hardwareAcceleration: 'prefer-hardware'"));
        assert!(wk_out.contains("S._activeDecoderCfg = chosen;"));
    }

    #[test]
    fn auto_codec_matcher_respects_m1_av1_veto_and_prefers_high_compression_hw() {
        let app_stub = concat!(
            "async function launchApp(host, streamingSettings) {\n",
            "            if (false) {\n",
            "            } else if (this._codecAuto) {\n",
            "                // The browser is asked about its AV1 only where the answer counts.\n",
            "                const av1 = hevcFailedHere()\n",
            "                    ? { hardware: await av1HardwareHere({ gecko: IS_GECKO }), gecko: IS_GECKO }\n",
            "                    : {};\n",
            "                streamingSettings.video_codec = autoLaunchCodec(\n",
            "                    host.serverCodecModeSupport || 0,\n",
            "                    undefined,\n",
            "                    undefined,\n",
            "                    undefined,\n",
            "                    av1,\n",
            "                );\n",
            "            }\n",
            "            return streamingSettings;\n",
            "}\n",
            "MoonlightApp.init();\n",
        );
        let script = rewrite_moonlight_asset("/js/app.js", app_stub.as_bytes()).unwrap();
        let script = serde_json::to_string(std::str::from_utf8(&script).unwrap()).unwrap();
        let test = r#"
const assert = require('node:assert/strict');
const vm = require('node:vm');
(async () => {
  // Case 1: Client without AV1 HW decode (native.av1=false) connecting to AV1+HEVC+H264 host (0x30301)
  // Deliberately omit `av1FailedHere` and `IS_WEBKIT` to mirror MoonlightWeb app.js imports.
  const m1Window = {
    __HOMELOOK_PROXY__: true,
    __HOMELOOK_CONTEXT__: { clientHardwareCodecs: { av1: false, hevc: true, h264: true } },
    __HOMELOOK_ON_DOWNGRADE__: (list) => { m1Window._downgrades = list; },
  };
  const m1Ctx = {
    window: m1Window,
    CODEC_AUTO: 'auto',
    IS_GECKO: false,
    hevcFailedHere: () => false,
    av1HardwareHere: async () => false,
    autoLaunchCodec: () => 'hevc',
    navigator: { userAgent: 'Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15' },
    VideoDecoder: {
      isConfigSupported: async () => ({ supported: true }),
    },
    setTimeout, clearTimeout,
  };
  vm.runInNewContext(script, m1Ctx);
  // Regression check: inline launchApp auto/manual-av1 branches must NOT throw ReferenceError
  // when app.js does not import `av1FailedHere` or `IS_WEBKIT`.
  const launchedAuto = await m1Ctx.launchApp.call(
    { _codecAuto: true },
    { serverCodecModeSupport: 0x30301 },
    { video_codec: 'auto', hdr_enabled: false, chroma_444_enabled: false },
  );
  assert.equal(launchedAuto.video_codec, 'hevc');
  const launchedManualAv1 = await m1Ctx.launchApp.call(
    { _codecAuto: false },
    { serverCodecModeSupport: 0x30301 },
    { video_codec: 'av1', hdr_enabled: false, chroma_444_enabled: false },
  );
  assert.equal(launchedManualAv1.video_codec, 'hevc');
  assert.ok(m1Window._downgrades.some(s => s.includes('AV1')));
  const m1Hw = await m1Window.__HOMELOOK_PROBE_HW_CODECS__();
  assert.equal(m1Hw.av1, false);
  assert.equal(m1Hw.hevc, true);
  const m1Auto = await m1Window.__HOMELOOK_CLAMP_STREAM_SETTINGS__(
    { video_codec: 'auto', hdr_enabled: false, chroma_444_enabled: false },
    { serverCodecModeSupport: 0x30301 },
    {},
  );
  assert.equal(m1Auto.video_codec, 'hevc');
  const m1ManualAv1 = await m1Window.__HOMELOOK_CLAMP_STREAM_SETTINGS__(
    { video_codec: 'av1', hdr_enabled: false, chroma_444_enabled: false },
    { serverCodecModeSupport: 0x30301 },
    {},
  );
  assert.equal(m1ManualAv1.video_codec, 'hevc');
  assert.ok(m1ManualAv1._hlDowngrades.some(s => s.includes('AV1')));

  // Case 2: Client with HW AV1 + HW HEVC -> AV1+HEVC host (0x30301) picks AV1; -> HEVC-only host (0x0301) picks HEVC
  const rtxWindow = {
    __HOMELOOK_CONTEXT__: { clientHardwareCodecs: { av1: null, hevc: null, h264: null } },
  };
  const rtxCtx = {
    window: rtxWindow,
    CODEC_AUTO: 'auto',
    VideoDecoder: {
      isConfigSupported: async (cfg) => ({ supported: cfg.hardwareAcceleration === 'prefer-hardware' }),
    },
    setTimeout, clearTimeout,
  };
  vm.runInNewContext(script, rtxCtx);
  const rtxToRtx = await rtxWindow.__HOMELOOK_CLAMP_STREAM_SETTINGS__(
    { video_codec: 'auto', hdr_enabled: false, chroma_444_enabled: false },
    { serverCodecModeSupport: 0x30301 },
    {},
  );
  assert.equal(rtxToRtx.video_codec, 'av1');
  const rtxToM1 = await rtxWindow.__HOMELOOK_CLAMP_STREAM_SETTINGS__(
    { video_codec: 'auto', hdr_enabled: false, chroma_444_enabled: false },
    { serverCodecModeSupport: 0x0301 },
    {},
  );
  assert.equal(rtxToM1.video_codec, 'hevc');

  // Case 3: Old client without AV1 or HEVC HW decode -> falls back to H.264
  const oldWindow = {
    __HOMELOOK_CONTEXT__: { clientHardwareCodecs: { av1: false, hevc: false, h264: true } },
  };
  vm.runInNewContext(script, {
    window: oldWindow,
    CODEC_AUTO: 'auto',
    VideoDecoder: { isConfigSupported: async (cfg) => ({ supported: cfg.codec.startsWith('avc1') }) },
    setTimeout, clearTimeout,
  });
  const oldRes = await oldWindow.__HOMELOOK_CLAMP_STREAM_SETTINGS__(
    { video_codec: 'auto', hdr_enabled: false, chroma_444_enabled: false },
    { serverCodecModeSupport: 0x30301 },
    {},
  );
  assert.equal(oldRes.video_codec, 'h264');
})().catch((err) => { console.error(err); process.exit(1); });
"#;
        run_node(&format!("const script = {script};\n{test}"));
    }

    #[test]
    fn rewritten_installed_moonlight_assets_parse_and_avoid_unimported_globals() {
        let candidates = [
            std::env::var_os("ProgramFiles")
                .map(|dir| std::path::PathBuf::from(dir).join("MoonlightWeb").join("frontend")),
            Some(std::path::PathBuf::from("/Applications/HomeLook.app/Contents/Resources/resources/moonlightweb/frontend")),
        ];
        let Some(frontend) = candidates.into_iter().flatten().find(|dir| dir.is_dir()) else {
            return;
        };
        let mut modules = Vec::new();
        for web_path in [
            "/js/app.js",
            "/js/util/pairingCrypto.js",
            "/js/util/StreamResolution.js",
            "/js/util/BrowserDetect.js",
            "/js/stream/VideoDecodeWorker.js",
            "/js/ui/StreamView.js",
        ] {
            let file_path = frontend.join(web_path.trim_start_matches('/'));
            if !file_path.is_file() {
                continue;
            }
            let raw = std::fs::read(&file_path).unwrap();
            let rewritten = rewrite_moonlight_asset(web_path, &raw)
                .unwrap_or_else(|| panic!("{web_path} was not rewritten by rewrite_moonlight_asset"));
            let code = String::from_utf8(rewritten).unwrap();
            if web_path == "/js/app.js" {
                assert!(code.contains("window.__HOMELOOK_VIEW_ENHANCER__?.(result)"));
                assert!(code.contains("window.__HOMELOOK_VIEW_FPS_CAPPED__?.(result)"));
            }
            if web_path == "/js/ui/StreamView.js" {
                assert!(code.contains("globalThis.__HOMELOOK_MAC_DESKTOP__ ? 'qp'"));
                assert!(
                    !code.contains("IS_WEBKIT"),
                    "rewritten StreamView.js must not reference unimported IS_WEBKIT"
                );
                assert!(code.contains("hardwareAcceleration: 'prefer-hardware'"));
                assert!(code.contains("this._activeDecoderCfg = chosen;"));
            }
            if web_path == "/js/util/BrowserDetect.js" {
                assert!(code.contains("(IS_WEBKIT || isEntryMaliGpu()) && hasWebGpu()"));
                assert!(code.contains("/applewebkit/i.test(ua)"));
            }
            modules.push(serde_json::json!({ "path": web_path, "code": code }));
        }
        assert!(!modules.is_empty());
        let payload = serde_json::to_string(&modules).unwrap();
        // Verify every rewritten ES module parses without SyntaxError in Node's ESM compiler.
        let check = r#"
const assert = require('node:assert/strict');
const { spawnSync } = require('node:child_process');
const inner = `
const fs = require('node:fs');
const vm = require('node:vm');
const mods = JSON.parse(fs.readFileSync(0, 'utf8'));
for (const m of mods) {
  new vm.SourceTextModule(m.code, { identifier: m.path });
}
`;
const res = spawnSync(process.execPath, ['--experimental-vm-modules', '-e', inner], {
  input: JSON.stringify(modules),
  encoding: 'utf8',
  maxBuffer: 16 * 1024 * 1024,
});
assert.equal(res.status, 0, res.stderr || res.stdout);
"#;
        run_node(&format!("const modules = {payload};\n{check}"));
    }
}
