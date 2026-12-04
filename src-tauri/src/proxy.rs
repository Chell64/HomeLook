use crate::host::{
    build_direct_http_client, configure_hidden_command, find_easytier_core, is_process_elevated,
    resolve_bootstrap_peers_direct, unix_now, HandshakeResponse, HostManager, HANDSHAKE_PORT,
    MOONLIGHT_HTTPS_PORT,
};
use crate::protocol::{derive_mesh_credentials, sign_handshake};
use rand::Rng;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{CertificateError, DigitallySignedStruct, SignatureScheme};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::net::IpAddr;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tauri::{AppHandle, WebviewUrl, WebviewWindowBuilder, WindowEvent};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::process::{Child, Command};
use tokio::sync::Mutex;
use tokio::task::JoinHandle;
use tokio_rustls::TlsConnector;

#[derive(Debug, Clone, Serialize)]
pub struct ConnectResult {
    pub label: String,
    pub hostname: String,
    pub access_pin: String,
    pub local_url: String,
}

pub struct SessionHandle {
    pub easytier_child: Child,
    pub proxy_task: JoinHandle<()>,
}

pub struct SessionManager {
    sessions: HashMap<String, SessionHandle>,
}

impl SessionManager {
    pub fn new() -> Arc<Mutex<Self>> {
        Arc::new(Mutex::new(Self {
            sessions: HashMap::new(),
        }))
    }

    pub async fn close_session(&mut self, label: &str) {
        if let Some(mut handle) = self.sessions.remove(label) {
            handle.proxy_task.abort();
            let _ = handle.easytier_child.start_kill();
        }
    }

    pub fn close_all_sync(&mut self) {
        for (_, mut handle) in self.sessions.drain() {
            handle.proxy_task.abort();
            let _ = handle.easytier_child.start_kill();
        }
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

fn free_loopback_port() -> Result<u16, String> {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").map_err(|e| e.to_string())?;
    listener.local_addr().map(|a| a.port()).map_err(|e| e.to_string())
}

async fn spawn_easytier_client(
    et_bin: &Path,
    instance_name: &str,
    client_ip: &str,
    target_ip: &str,
    network_name: &str,
    network_secret: &str,
    bootstrap_peers: &[String],
) -> Result<(Child, u16, u16), String> {
    let elevated = is_process_elevated().await;
    if elevated {
        if let Ok(child) = try_spawn_client(
            et_bin,
            instance_name,
            client_ip,
            target_ip,
            network_name,
            network_secret,
            bootstrap_peers,
            None,
        )
        .await
        {
            return Ok((child, 0, 0));
        }
    }

    let fwd_hs = free_loopback_port()?;
    let fwd_https = free_loopback_port()?;
    let child = try_spawn_client(
        et_bin,
        instance_name,
        client_ip,
        target_ip,
        network_name,
        network_secret,
        bootstrap_peers,
        Some((fwd_hs, fwd_https)),
    )
    .await?;
    Ok((child, fwd_hs, fwd_https))
}

#[allow(clippy::too_many_arguments)]
async fn try_spawn_client(
    et_bin: &Path,
    instance_name: &str,
    client_ip: &str,
    target_ip: &str,
    network_name: &str,
    network_secret: &str,
    bootstrap_peers: &[String],
    no_tun_ports: Option<(u16, u16)>,
) -> Result<Child, String> {
    let mut cmd = Command::new(et_bin);
    configure_hidden_command(&mut cmd);
    let rpc_port = free_loopback_port()?;
    let rpc_addr = format!("127.0.0.1:{rpc_port}");
    let cidr_ip = format!("{client_ip}/24");
    cmd.args([
        "--instance-name",
        instance_name,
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
    for p in bootstrap_peers {
        cmd.arg("-p").arg(p);
    }
    if let Some((fwd_hs, fwd_https)) = no_tun_ports {
        cmd.args([
            "--no-tun",
            "--use-smoltcp",
            "--port-forward",
            &format!("tcp://127.0.0.1:{fwd_hs}/{target_ip}:{HANDSHAKE_PORT}"),
            "--port-forward",
            &format!("tcp://127.0.0.1:{fwd_https}/{target_ip}:{MOONLIGHT_HTTPS_PORT}"),
        ]);
        for udp_port in [48550u16, 3478u16] {
            if std::net::UdpSocket::bind(("127.0.0.1", udp_port)).is_ok()
                && std::net::UdpSocket::bind(("::1", udp_port)).is_ok()
            {
                cmd.args([
                    "--port-forward",
                    &format!("udp://127.0.0.1:{udp_port}/{target_ip}:{udp_port}"),
                ]);
            }
        }
    }
    let mut child = cmd.spawn().map_err(|e| format!("启动客户端 EasyTier 失败: {e}"))?;
    for _ in 0..6 {
        tokio::time::sleep(Duration::from_millis(250)).await;
        if let Ok(Some(status)) = child.try_wait() {
            return Err(format!("EasyTier exited with {status}"));
        }
    }
    Ok(child)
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
    if creds.device_id == cfg.device_id {
        return Err("不能连接本机设备码".to_string());
    }

    let et_bin = find_easytier_core(app).ok_or_else(|| "未找到 EasyTier 核心程序".to_string())?;
    let resolved_peers = resolve_bootstrap_peers_direct(&cfg.bootstrap_peers).await;
    let salt: u8 = rand::thread_rng().gen();
    let client_ip = creds.controller_ip(salt);
    let label = format!("session-{}", &creds.device_id);
    let instance_name = format!("homelook-client-{}", &creds.device_id);

    // Close any prior session with same target label
    session_state.lock().await.close_session(&label).await;

    let (mut et_child, fwd_hs, fwd_https) = spawn_easytier_client(
        &et_bin,
        &instance_name,
        &client_ip,
        &creds.host_ip,
        &creds.network_name,
        &creds.network_secret,
        &resolved_peers,
    )
    .await?;

    let hs_host = if fwd_hs > 0 {
        format!("127.0.0.1:{fwd_hs}")
    } else {
        format!("{}:{HANDSHAKE_PORT}", creds.host_ip)
    };

    let http_client = build_direct_http_client(Duration::from_secs(3))?;

    let mut hs_resp: Option<HandshakeResponse> = None;
    for _ in 0..20 {
        let ts = unix_now();
        let sig = sign_handshake(passcode, ts);
        let url = format!("http://{hs_host}/api/handshake?ts={ts}&sig={sig}");
        if let Ok(resp) = http_client.get(&url).send().await {
            if resp.status().is_success() {
                if let Ok(parsed) = resp.json::<HandshakeResponse>().await {
                    hs_resp = Some(parsed);
                    break;
                }
            } else if resp.status() == reqwest::StatusCode::UNAUTHORIZED {
                let _ = et_child.start_kill();
                return Err("验证码错误".to_string());
            }
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }

    let hs = match hs_resp {
        Some(h) => h,
        None => {
            let _ = et_child.start_kill();
            return Err("P2P 握手超时，请确认对方在线且验证码正确".to_string());
        }
    };

    let cert_bytes = hex::decode(hs.cert_sha256.trim())
        .map_err(|_| "远端证书指纹格式无效".to_string())?;
    let expected_sha256: [u8; 32] = cert_bytes
        .try_into()
        .map_err(|_| "远端证书指纹长度无效".to_string())?;

    let upstream_host = if fwd_https > 0 {
        "127.0.0.1".to_string()
    } else {
        creds.host_ip.clone()
    };
    let upstream_port = if fwd_https > 0 {
        fwd_https
    } else {
        hs.https_port
    };

    let (local_port, proxy_task) =
        start_tls_loopback_proxy(upstream_host, upstream_port, expected_sha256).await?;
    let local_url = format!("http://localhost:{local_port}");

    let title = if hs.access_pin.is_empty() {
        format!("HomeLook — {}", hs.hostname)
    } else {
        format!("HomeLook — {} (PIN: {})", hs.hostname, hs.access_pin)
    };

    let parsed_url = url::Url::parse(&local_url).map_err(|e| e.to_string())?;
    let mut builder = WebviewWindowBuilder::new(app, &label, WebviewUrl::External(parsed_url))
        .title(&title)
        .inner_size(1280.0, 800.0)
        .resizable(true);
    let safe_pin = hs.access_pin.trim();
    if !safe_pin.is_empty() && safe_pin.chars().all(|c| c.is_ascii_alphanumeric()) {
        let auto_unlock_js = format!(
            r#"(function() {{
  const pin = "{safe_pin}";
  let done = false;
  const timer = setInterval(() => {{
    if (done) {{ clearInterval(timer); return; }}
    const input = document.getElementById("login-pin-input");
    const btn = document.getElementById("btn-login-unlock");
    if (input && btn && !input.disabled) {{
      done = true;
      clearInterval(timer);
      input.value = pin;
      input.dispatchEvent(new Event("input", {{ bubbles: true }}));
      input.dispatchEvent(new Event("change", {{ bubbles: true }}));
      setTimeout(() => {{ if (!btn.disabled) btn.click(); }}, 120);
    }}
  }}, 250);
  setTimeout(() => clearInterval(timer), 20000);
}})();"#
        );
        builder = builder.initialization_script(&auto_unlock_js);
    }
    let win = builder
        .build()
        .map_err(|e| format!("打开控屏窗口失败: {e}"))?;

    let session_ref = Arc::clone(session_state);
    let label_clone = label.clone();
    win.on_window_event(move |event| {
        if matches!(event, WindowEvent::Destroyed) {
            let s = Arc::clone(&session_ref);
            let l = label_clone.clone();
            tauri::async_runtime::spawn(async move {
                s.lock().await.close_session(&l).await;
            });
        }
    });

    session_state.lock().await.sessions.insert(
        label.clone(),
        SessionHandle {
            easytier_child: et_child,
            proxy_task,
        },
    );

    host_state
        .lock()
        .await
        .record_recent_peer(&creds.device_id, passcode, &hs.hostname);

    Ok(ConnectResult {
        label,
        hostname: hs.hostname,
        access_pin: hs.access_pin,
        local_url,
    })
}

async fn start_tls_loopback_proxy(
    upstream_host: String,
    upstream_port: u16,
    expected_sha256: [u8; 32],
) -> Result<(u16, JoinHandle<()>), String> {
    let verifier = Arc::new(PinnedSha256Verifier { expected_sha256 });
    let tls_cfg = Arc::new(
        rustls::ClientConfig::builder()
            .dangerous()
            .with_custom_certificate_verifier(verifier)
            .with_no_client_auth(),
    );
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|e| format!("绑定本地代理端口失败: {e}"))?;
    let local_port = listener.local_addr().map_err(|e| e.to_string())?.port();

    let handle = tokio::spawn(async move {
        let connector = TlsConnector::from(tls_cfg);
        loop {
            let Ok((client_sock, _)) = listener.accept().await else {
                break;
            };
            let conn = connector.clone();
            let host = upstream_host.clone();
            tokio::spawn(async move {
                let _ = handle_proxy_connection(client_sock, conn, &host, upstream_port).await;
            });
        }
    });

    Ok((local_port, handle))
}

async fn handle_proxy_connection(
    mut client: TcpStream,
    connector: TlsConnector,
    upstream_host: &str,
    upstream_port: u16,
) -> Result<(), String> {
    let mut buf = Vec::with_capacity(4096);
    let mut tmp = [0u8; 2048];
    let header_end;
    loop {
        let n = client.read(&mut tmp).await.map_err(|e| e.to_string())?;
        if n == 0 {
            return Ok(());
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = find_double_crlf(&buf) {
            header_end = pos;
            break;
        }
        if buf.len() > 64 * 1024 {
            return Err("request headers too large".to_string());
        }
    }

    let head_str = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let trailing = &buf[header_end + 4..];

    let is_ws = head_str
        .lines()
        .any(|l| l.to_ascii_lowercase().starts_with("upgrade:") && l.to_ascii_lowercase().contains("websocket"));

    let upstream_tcp = TcpStream::connect((upstream_host, upstream_port))
        .await
        .map_err(|e| e.to_string())?;
    let server_name = if let Ok(ip) = upstream_host.parse::<IpAddr>() {
        ServerName::IpAddress(ip.into())
    } else {
        ServerName::try_from("homelook.local").map_err(|e| e.to_string())?
    };
    let mut tls = connector
        .connect(server_name, upstream_tcp)
        .await
        .map_err(|e| e.to_string())?;

    if is_ws {
        let mut req_out = String::new();
        for (idx, line) in head_str.split("\r\n").enumerate() {
            if idx == 0 {
                req_out.push_str(line);
                req_out.push_str("\r\nX-Forwarded-Proto: https\r\n");
            } else {
                req_out.push_str(line);
                req_out.push_str("\r\n");
            }
        }
        req_out.push_str("\r\n");
        tls.write_all(req_out.as_bytes()).await.map_err(|e| e.to_string())?;
        if !trailing.is_empty() {
            tls.write_all(trailing).await.map_err(|e| e.to_string())?;
        }
        let _ = tokio::io::copy_bidirectional(&mut client, &mut tls).await;
        return Ok(());
    }

    // Standard HTTP request: force Connection: close and read exact Content-Length if present
    let mut content_len: usize = 0;
    let mut req_lines = Vec::new();
    for (idx, line) in head_str.split("\r\n").enumerate() {
        if idx == 0 {
            req_lines.push(line.to_string());
            continue;
        }
        let lower = line.to_ascii_lowercase();
        if lower.starts_with("connection:") {
            continue;
        }
        if let Some(val) = lower.strip_prefix("content-length:") {
            content_len = val.trim().parse().unwrap_or(0);
        }
        req_lines.push(line.to_string());
    }
    req_lines.push("Connection: close".to_string());
    req_lines.push("X-Forwarded-Proto: https".to_string());
    let req_head = format!("{}\r\n\r\n", req_lines.join("\r\n"));
    tls.write_all(req_head.as_bytes()).await.map_err(|e| e.to_string())?;

    let mut sent_body = trailing.len();
    if !trailing.is_empty() {
        tls.write_all(trailing).await.map_err(|e| e.to_string())?;
    }
    while sent_body < content_len {
        let n = client.read(&mut tmp).await.map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        tls.write_all(&tmp[..n]).await.map_err(|e| e.to_string())?;
        sent_body += n;
    }

    // Read upstream response headers and strip `; Secure` from Set-Cookie
    let mut resp_buf = Vec::with_capacity(8192);
    let resp_header_end;
    loop {
        let n = tls.read(&mut tmp).await.map_err(|e| e.to_string())?;
        if n == 0 {
            if !resp_buf.is_empty() {
                client.write_all(&resp_buf).await.map_err(|e| e.to_string())?;
            }
            return Ok(());
        }
        resp_buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = find_double_crlf(&resp_buf) {
            resp_header_end = pos;
            break;
        }
        if resp_buf.len() > 64 * 1024 {
            client.write_all(&resp_buf).await.map_err(|e| e.to_string())?;
            let _ = tokio::io::copy(&mut tls, &mut client).await;
            return Ok(());
        }
    }

    let resp_head_raw = String::from_utf8_lossy(&resp_buf[..resp_header_end]);
    let mut out_headers = Vec::new();
    for line in resp_head_raw.split("\r\n") {
        if line.to_ascii_lowercase().starts_with("set-cookie:") {
            let cleaned = line
                .replace("; Secure", "")
                .replace("; secure", "")
                .replace(";Secure", "")
                .replace(";secure", "");
            out_headers.push(cleaned);
        } else {
            out_headers.push(line.to_string());
        }
    }
    let resp_head = format!("{}\r\n\r\n", out_headers.join("\r\n"));
    client.write_all(resp_head.as_bytes()).await.map_err(|e| e.to_string())?;
    let resp_tail = &resp_buf[resp_header_end + 4..];
    if !resp_tail.is_empty() {
        client.write_all(resp_tail).await.map_err(|e| e.to_string())?;
    }
    let _ = tokio::io::copy(&mut tls, &mut client).await;
    Ok(())
}

fn find_double_crlf(data: &[u8]) -> Option<usize> {
    data.windows(4).position(|w| w == b"\r\n\r\n")
}
