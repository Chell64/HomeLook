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
use std::collections::HashSet;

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

fn free_loopback_udp_port() -> Result<u16, String> {
    let sock = std::net::UdpSocket::bind("127.0.0.1:0").map_err(|e| e.to_string())?;
    sock.local_addr().map(|a| a.port()).map_err(|e| e.to_string())
}

async fn bind_preferred_loopback_listener(device_id: &str) -> Result<TcpListener, String> {
    let preferred = 49200u16 + ((device_id.parse::<u64>().unwrap_or(0) % 10000) as u16);
    if let Ok(l) = TcpListener::bind(("127.0.0.1", preferred)).await {
        return Ok(l);
    }
    TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|e| format!("绑定本地代理端口失败: {e}"))
}

async fn spawn_easytier_client(
    et_bin: &Path,
    instance_name: &str,
    client_ip: &str,
    target_ip: &str,
    network_name: &str,
    network_secret: &str,
    bootstrap_peers: &[String],
) -> Result<(Child, u16, u16, u16), String> {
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
            return Ok((child, 0, 0, 0));
        }
    }

    let fwd_hs = free_loopback_port()?;
    let fwd_https = free_loopback_port()?;
    let fwd_media_udp = free_loopback_udp_port().unwrap_or(0);
    let child = try_spawn_client(
        et_bin,
        instance_name,
        client_ip,
        target_ip,
        network_name,
        network_secret,
        bootstrap_peers,
        Some((fwd_hs, fwd_https, fwd_media_udp)),
    )
    .await?;
    Ok((child, fwd_hs, fwd_https, fwd_media_udp))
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
    no_tun_ports: Option<(u16, u16, u16)>,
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
    if let Some((fwd_hs, fwd_https, fwd_media_udp)) = no_tun_ports {
        cmd.args([
            "--no-tun",
            "--use-smoltcp",
            "--port-forward",
            &format!("tcp://127.0.0.1:{fwd_hs}/{target_ip}:{HANDSHAKE_PORT}"),
            "--port-forward",
            &format!("tcp://127.0.0.1:{fwd_https}/{target_ip}:{MOONLIGHT_HTTPS_PORT}"),
        ]);
        if fwd_media_udp > 0 {
            cmd.args([
                "--port-forward",
                &format!("udp://127.0.0.1:{fwd_media_udp}/{target_ip}:48550"),
            ]);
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

    let (mut et_child, fwd_hs, fwd_https, fwd_media_udp) = spawn_easytier_client(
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

    let (local_port, proxy_task) = start_tls_loopback_proxy(
        &creds.device_id,
        upstream_host,
        upstream_port,
        expected_sha256,
    )
    .await?;
    let local_url = format!("http://127.0.0.1:{local_port}");

    let raw_pin = hs.access_pin.trim();
    let valid_pin = raw_pin.len() == 6 && raw_pin.chars().all(|c| c.is_ascii_digit());
    let safe_pin = if valid_pin { raw_pin } else { "" };

    let title = if safe_pin.is_empty() {
        format!("HomeLook — {}", hs.hostname)
    } else {
        format!("HomeLook — {} (PIN: {})", hs.hostname, safe_pin)
    };

    let parsed_url = url::Url::parse(&local_url).map_err(|e| e.to_string())?;
    let init_js = format!(
        r#"(function() {{
  window.__HOMELOOK_PROXY__ = true;
  try {{ localStorage.setItem("mw_self_stream_warn", "off"); }} catch (_) {{}}
  const pin = "{safe_pin}";
  if (pin) {{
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
    setTimeout(() => clearInterval(timer), 25000);
  }}
  const mediaPort = {fwd_media_udp};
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
}})();"#
    );
    let win = WebviewWindowBuilder::new(app, &label, WebviewUrl::External(parsed_url))
        .title(&title)
        .inner_size(1280.0, 800.0)
        .resizable(true)
        .initialization_script(&init_js)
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
    device_id: &str,
    upstream_host: String,
    upstream_port: u16,
    expected_sha256: [u8; 32],
) -> Result<(u16, JoinHandle<()>), String> {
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
        .timeout(Duration::from_secs(20))
        .build()
        .map_err(|e| format!("初始化本地 HTTP 连接池失败: {e}"))?;

    let listener = bind_preferred_loopback_listener(device_id).await?;
    let local_port = listener.local_addr().map_err(|e| e.to_string())?.port();

    let handle = tokio::spawn(async move {
        let connector = TlsConnector::from(tls_cfg_ws);
        loop {
            let Ok((client_sock, _)) = listener.accept().await else {
                break;
            };
            let _ = client_sock.set_nodelay(true);
            let hc = http_client.clone();
            let conn = connector.clone();
            let host = upstream_host.clone();
            tokio::spawn(async move {
                let _ = handle_proxy_client(client_sock, hc, conn, &host, upstream_port).await;
            });
        }
    });

    Ok((local_port, handle))
}

async fn handle_proxy_client(
    mut client: TcpStream,
    http_client: reqwest::Client,
    connector: TlsConnector,
    upstream_host: &str,
    upstream_port: u16,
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
        let path_only = target_path.split('?').next().unwrap_or(target_path);
        let is_rewritten_js = matches!(path_only, "/js/app.js" | "/js/util/pairingCrypto.js");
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
            if is_rewritten_js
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
        if !req_body.is_empty() {
            req_builder = req_builder.body(req_body);
        }

        match req_builder.send().await {
            Ok(resp) => {
                let status = resp.status();
                let resp_headers = resp.headers().clone();
                let raw_body = resp.bytes().await.unwrap_or_default();
                let body_bytes = if is_rewritten_js && status.is_success() {
                    rewrite_moonlight_js(path_only, &raw_body).unwrap_or_else(|| raw_body.to_vec())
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
                    if is_rewritten_js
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
                if is_rewritten_js {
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

fn rewrite_moonlight_js(path_only: &str, raw: &[u8]) -> Option<Vec<u8>> {
    let text = std::str::from_utf8(raw).ok()?;
    match path_only {
        "/js/util/pairingCrypto.js" => Some(
            text.replace(
                "export function onPlainLoopback(loc = globalThis.location) {",
                "export function onPlainLoopback(loc = globalThis.location) { if (globalThis.__HOMELOOK_PROXY__) return false;",
            )
            .into_bytes(),
        ),
        "/js/app.js" => Some(
            text.replace(
                "if (window.location.protocol === 'http:' && !this._plainHttpTv) {",
                "if (window.location.protocol === 'http:' && !this._plainHttpTv && !window.__HOMELOOK_PROXY__) {",
            )
            .replace(
                "if (window.location.protocol === 'http:' && (await this._initPlainHttpTv())) return;",
                "if (window.location.protocol === 'http:' && !window.__HOMELOOK_PROXY__ && (await this._initPlainHttpTv())) return;",
            )
            .into_bytes(),
        ),
        _ => None,
    }
}

fn find_double_crlf(data: &[u8]) -> Option<usize> {
    data.windows(4).position(|w| w == b"\r\n\r\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_rewrite_moonlight_js_bypasses_plain_http_gate() {
        let pc = b"export function onPlainLoopback(loc = globalThis.location) { return loc.protocol === 'http:'; }";
        let out_pc = String::from_utf8(
            rewrite_moonlight_js("/js/util/pairingCrypto.js", pc).unwrap(),
        )
        .unwrap();
        assert!(out_pc.contains("if (globalThis.__HOMELOOK_PROXY__) return false;"));

        let app_js = b"if (window.location.protocol === 'http:' && (await this._initPlainHttpTv())) return;\nif (window.location.protocol === 'http:' && !this._plainHttpTv) { this._renderInsecureGate(main); }";
        let out_app =
            String::from_utf8(rewrite_moonlight_js("/js/app.js", app_js).unwrap()).unwrap();
        assert!(out_app.contains("!window.__HOMELOOK_PROXY__ && (await this._initPlainHttpTv())"));
        assert!(out_app.contains("!this._plainHttpTv && !window.__HOMELOOK_PROXY__"));
    }
}
