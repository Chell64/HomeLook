use crate::credentials;
use crate::{transfer, wol};
use crate::protocol::{
    clean_device_id, derive_mesh_credentials, generate_device_id, generate_passcode,
    is_fake_ip, is_usable_public_ip, parse_host_action, sanitize_bootstrap_peers, verify_handshake,
    verify_host_action as verify_host_action_request, HostAction, PrivacyAction,
    DEFAULT_BOOTSTRAP_PEERS,
};
use crate::vdd_protocol::{VddStatus, DEFAULT_LEASE_TTL_SECS};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, SignatureScheme};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{self, File, TryLockError};
use std::io::{self, Read, Write};
use std::net::{IpAddr, SocketAddr, TcpListener as StdListener, UdpSocket};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock, Weak};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tauri::{AppHandle, Emitter, Manager};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::process::{Child, Command};
use tokio::sync::{watch, Mutex};
use tokio::time::{sleep, timeout};
use tokio_rustls::TlsConnector;

pub const HANDSHAKE_PORT: u16 = 48444;
pub const EASYTIER_LISTEN_PORT: u16 = 48445;
pub const MOONLIGHT_HTTPS_PORT: u16 = 48443;
pub const MOONLIGHT_HTTP_PORT: u16 = 48080;
pub const MOONLIGHT_WS_PORT: u16 = 48001;
pub const HOST_RPC_PORT: u16 = 15888;
const MOONLIGHT_PORTS: [u16; 3] = [MOONLIGHT_HTTPS_PORT, MOONLIGHT_HTTP_PORT, MOONLIGHT_WS_PORT];
const PROBE_TIMEOUT: Duration = Duration::from_secs(2);
const STARTUP_TIMEOUT: Duration = Duration::from_secs(20);
const STOP_TIMEOUT: Duration = Duration::from_secs(5);
const RETRY_DELAY: Duration = Duration::from_secs(15);
const ISSUED_PIN_TTL: Duration = Duration::from_secs(30);
const MAX_LIVE_SESSIONS: usize = 16;
const MAX_ENDED_SESSIONS: usize = 32;
const LIVE_SESSION_TTL: Duration = Duration::from_secs(90);
const PRIVACY_ACTION_TIMEOUT: Duration = Duration::from_millis(3600);
const VDD_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(8);
const APP_IDENTIFIER: &str = "io.homelook.app";

fn normalize_detected_hostname(raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_end_matches(".local").trim();
    if trimmed.is_empty() || trimmed.parse::<IpAddr>().is_ok() {
        return None;
    }
    Some(trimmed.to_string())
}

fn local_hostname() -> String {
    #[cfg(target_os = "macos")]
    {
        for key in ["ComputerName", "LocalHostName"] {
            if let Ok(output) = std::process::Command::new("/usr/sbin/scutil")
                .args(["--get", key])
                .output()
            {
                if output.status.success() {
                    if let Some(name) =
                        normalize_detected_hostname(&String::from_utf8_lossy(&output.stdout))
                    {
                        return name;
                    }
                }
            }
        }
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        if let Ok(contents) = std::fs::read_to_string("/etc/hostname") {
            if let Some(name) = normalize_detected_hostname(&contents) {
                return name;
            }
        }
    }
    std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .ok()
        .and_then(|value| normalize_detected_hostname(&value))
        .unwrap_or_else(|| {
            if cfg!(target_os = "macos") {
                "HomeLook-Mac".to_string()
            } else {
                "HomeLook-PC".to_string()
            }
        })
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct StreamSettings {
    pub quality_preset: String,
    pub bitrate_mbps: u32,
    pub fps: u32,
    pub resolution: String,
    pub custom_width: u32,
    pub custom_height: u32,
    pub scale_mode: String,
    pub scale_percent: u32,
    pub remote_dpi_scale: u32,
    pub performance_mode: String,
    pub video_codec: String,
    pub chroma_444: bool,
    pub hdr: bool,
    pub gaming_mode: bool,
    pub mute_host_audio: bool,
    pub audio_source: String,
    pub video_enhancement: bool,
    // The save command accepts StreamSettings. Keep sparse input separate from
    // serde defaults and out of persisted settings and UI snapshots.
    #[serde(skip_serializing)]
    pub(crate) patch: Option<Map<String, Value>>,
}

impl Default for StreamSettings {
    fn default() -> Self {
        Self {
            quality_preset: "original".to_string(),
            bitrate_mbps: 60,
            fps: 60,
            resolution: "device".to_string(),
            custom_width: 1920,
            custom_height: 1080,
            scale_mode: "contain".to_string(),
            scale_percent: 100,
            remote_dpi_scale: 0,
            performance_mode: "balanced".to_string(),
            video_codec: "auto".to_string(),
            chroma_444: false,
            hdr: false,
            gaming_mode: false,
            mute_host_audio: true,
            audio_source: "system".to_string(),
            video_enhancement: false,
            patch: None,
        }
    }
}

impl StreamSettings {
    fn fields(&self) -> Result<Map<String, Value>, String> {
        match serde_json::to_value(self).map_err(|e| e.to_string())? {
            Value::Object(fields) => Ok(fields),
            _ => Err("串流设置格式无效".into()),
        }
    }

    fn merged(&self, patch: &Map<String, Value>) -> Result<Self, String> {
        let mut fields = self.fields()?;
        for (key, value) in patch {
            if let Some(field) = fields.get_mut(key) {
                *field = value.clone();
            }
        }
        let mut next: Self =
            serde_json::from_value(Value::Object(fields)).map_err(|e| e.to_string())?;
        next.bitrate_mbps = next.bitrate_mbps.clamp(5, 120);
        if !matches!(
            next.quality_preset.as_str(),
            "auto" | "smooth" | "hd" | "original" | "custom"
        ) {
            next.quality_preset = "original".to_string();
        }
        if !matches!(
            next.resolution.as_str(),
            "device" | "source" | "1080p" | "1440p" | "2160p" | "custom"
        ) {
            next.resolution = "device".to_string();
        }
        next.custom_width = next.custom_width.clamp(640, 4096) & !1;
        next.custom_height = next.custom_height.clamp(480, 2560) & !1;
        if !matches!(next.video_codec.as_str(), "auto" | "hevc" | "av1" | "h264") {
            next.video_codec = "auto".to_string();
        }
        if next.fps != 0 {
            next.fps = next.fps.clamp(30, 240);
        }
        if next.audio_source != "focused" {
            next.audio_source = "system".to_string();
        }
        if !matches!(
            next.scale_mode.as_str(),
            "contain" | "fill" | "native" | "custom"
        ) {
            next.scale_mode = "contain".to_string();
        }
        next.scale_percent = next.scale_percent.clamp(50, 200);
        next.remote_dpi_scale = crate::protocol::sanitize_remote_dpi_scale(next.remote_dpi_scale);
        if !matches!(
            next.performance_mode.as_str(),
            "balanced" | "latency" | "quality"
        ) {
            next.performance_mode = "balanced".to_string();
        }
        let asked_perf = patch.get("performance_mode").and_then(Value::as_str);
        let asked_heavy = patch.get("chroma_444").and_then(Value::as_bool) == Some(true)
            || patch.get("hdr").and_then(Value::as_bool) == Some(true)
            || patch.get("video_enhancement").and_then(Value::as_bool) == Some(true);
        if next.performance_mode == "latency" {
            if asked_perf != Some("latency") && asked_heavy {
                next.performance_mode = "balanced".to_string();
            } else {
                next.chroma_444 = false;
                next.hdr = false;
                next.video_enhancement = false;
            }
        }
        // Browser WebCodecs/MoonlightWeb cannot decode 10-bit 4:4:4 HDR simultaneously.
        if next.hdr && next.chroma_444 {
            let asked_chroma = patch.get("chroma_444").and_then(Value::as_bool) == Some(true);
            let asked_hdr = patch.get("hdr").and_then(Value::as_bool) == Some(true);
            if asked_chroma && !asked_hdr {
                next.hdr = false;
            } else {
                next.chroma_444 = false;
            }
        }
        Ok(next)
    }

    fn display_size(&self) -> (u32, u32) {
        match self.resolution.as_str() {
            "1440p" => (2560, 1440),
            "2160p" => (3840, 2160),
            "custom" => (
                self.custom_width.clamp(640, 4096) & !1,
                self.custom_height.clamp(480, 2560) & !1,
            ),
            _ => (1920, 1080),
        }
    }

    pub fn to_moonlight_json(&self) -> Map<String, Value> {
        let effective_mbps = match self.quality_preset.as_str() {
            "smooth" => 20,
            "hd" => 40,
            "original" => 60,
            "custom" => self.bitrate_mbps.clamp(5, 120),
            _ => 60,
        };
        let (cw, ch) = self.display_size();
        let res_mode = match self.resolution.as_str() {
            "source" => "auto",
            "1080p" | "1440p" | "2160p" => "fixed",
            "custom" => "custom",
            _ => "device",
        };
        let codec = match self.video_codec.as_str() {
            "hevc" | "av1" | "h264" => self.video_codec.as_str(),
            _ => "auto",
        };
        let audio_src = if self.audio_source == "focused" {
            "focused"
        } else {
            "all"
        };
        let is_latency = self.performance_mode == "latency";
        let is_quality = self.performance_mode == "quality";
        let chroma_444 = !is_latency && self.chroma_444;
        let hdr = !is_latency && self.hdr;
        let enhance = !is_latency && self.video_enhancement;
        let mut map = Map::new();
        map.insert("stream_bitrate".to_string(), json!(effective_mbps * 1000));
        map.insert("stream_bitrate_auto".to_string(), json!(false));
        map.insert("stream_fps".to_string(), json!(self.fps));
        map.insert("stream_resolution".to_string(), json!(res_mode));
        map.insert("stream_custom_width".to_string(), json!(cw));
        map.insert("stream_custom_height".to_string(), json!(ch));
        map.insert("stream_height".to_string(), json!(ch));
        map.insert("video_codec".to_string(), json!(codec));
        map.insert("chroma_444_enabled".to_string(), json!(chroma_444));
        map.insert("hdr_enabled".to_string(), json!(hdr));
        map.insert("gaming_mode".to_string(), json!(self.gaming_mode));
        map.insert("mute_host_audio".to_string(), json!(self.mute_host_audio));
        map.insert("audio_source".to_string(), json!(audio_src));
        map.insert(
            "video_enhancement".to_string(),
            json!(if enhance { "on" } else { "off" }),
        );
        map.insert("video_enhancement_algo".to_string(), json!("auto"));
        if is_latency {
            map.insert("tearing_enabled".to_string(), json!(true));
            map.insert("tearing_default_v2".to_string(), json!(true));
            map.insert("video_worker".to_string(), json!("off"));
        } else if is_quality {
            map.insert("tearing_enabled".to_string(), json!(false));
            map.insert("tearing_default_v2".to_string(), json!(true));
        }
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
    #[serde(default)]
    pub mac_address: Option<String>,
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
    pub auto_lock_on_disconnect: bool,
    pub default_privacy_mode: bool,
    #[serde(default)]
    pub default_virtual_display: bool,
    #[serde(default = "default_true")]
    pub quit_stops_services: bool,
    pub migrated_v023_defaults: bool,
    #[serde(default)]
    pub migrated_v028_defaults: bool,
    #[serde(default)]
    pub migrated_v032_udp_peers: bool,
    #[serde(default)]
    pub migrated_v033_codec_auto: bool,
    #[serde(default)]
    pub migrated_v034_udp_relays: bool,
    #[serde(default)]
    pub migrated_v035_pure_udp_relays: bool,
    #[serde(default)]
    pub migrated_v036_clean_weiai_udp: bool,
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
            auto_lock_on_disconnect: true,
            default_privacy_mode: false,
            default_virtual_display: false,
            quit_stops_services: true,
            migrated_v023_defaults: false,
            migrated_v028_defaults: false,
            migrated_v032_udp_peers: false,
            migrated_v033_codec_auto: false,
            migrated_v034_udp_relays: false,
            migrated_v035_pure_udp_relays: false,
            migrated_v036_clean_weiai_udp: false,
        }
    }
}

fn apply_v023_config_migration(config: &mut PersistedConfig) {
    if !config.migrated_v023_defaults {
        config.auto_lock_on_disconnect = true;
        config.stream_settings.chroma_444 = false;
        config.migrated_v023_defaults = true;
    }
    if !matches!(
        config.stream_settings.scale_mode.as_str(),
        "contain" | "fill" | "native" | "custom"
    ) {
        config.stream_settings.scale_mode = "contain".to_string();
    }
}

fn apply_v028_config_migration(config: &mut PersistedConfig) {
    if !config.migrated_v028_defaults {
        if config.stream_settings.quality_preset == "auto" {
            config.stream_settings.quality_preset = "original".to_string();
            config.stream_settings.bitrate_mbps = 60;
        }
        if config.stream_settings.video_codec == "auto" {
            config.stream_settings.video_codec = "hevc".to_string();
        }
        config.migrated_v028_defaults = true;
    }
}

fn apply_v032_udp_peers_migration(config: &mut PersistedConfig) {
    if config.migrated_v032_udp_peers {
        return;
    }
    let sanitized = sanitize_bootstrap_peers(config.bootstrap_peers.clone());
    // If the remaining peers are only the legacy TCP-only built-in servers, upgrade them
    // to the new UDP+TCP defaults while preserving any user-added custom relays.
    let only_legacy_builtin_tcp = !sanitized.is_empty()
        && sanitized.iter().all(|peer| {
            let lower = peer.to_ascii_lowercase();
            lower == "tcp://easytier.weiai.org.cn:11010" || lower == "tcp://183.230.36.171:11010"
        });
    if only_legacy_builtin_tcp {
        config.bootstrap_peers = DEFAULT_BOOTSTRAP_PEERS.iter().map(|s| (*s).to_string()).collect();
    } else {
        config.bootstrap_peers = sanitized;
    }
    config.migrated_v032_udp_peers = true;
}

fn apply_v033_codec_auto_migration(config: &mut PersistedConfig) {
    if config.migrated_v033_codec_auto {
        return;
    }
    // Earlier builds forced "auto" -> "hevc"; restore smart hardware codec auto-matching once.
    if config.stream_settings.video_codec == "hevc" {
        config.stream_settings.video_codec = "auto".to_string();
    }
    config.migrated_v033_codec_auto = true;
}

fn apply_v034_udp_relays_migration(config: &mut PersistedConfig) {
    if config.migrated_v034_udp_relays {
        return;
    }
    // `tcp://easytier.weiai.org.cn:11010` refuses UDP and hijacks `--latency-first` onto a
    // TCP-only relay, causing severe TCP-over-UDP head-of-line stalls for WebRTC video streams.
    // Upgrade untouched built-in lists to the UDP-safe default set while preserving custom relays.
    let sanitized = sanitize_bootstrap_peers(config.bootstrap_peers.clone());
    let only_builtin_peers = !sanitized.is_empty()
        && sanitized.iter().all(|peer| {
            matches!(
                peer.to_ascii_lowercase().as_str(),
                "udp://183.230.36.171:11010"
                    | "tcp://183.230.36.171:11010"
                    | "udp://easytier.weiai.org.cn:11010"
                    | "tcp://easytier.weiai.org.cn:11010"
            )
        });
    if only_builtin_peers {
        config.bootstrap_peers = DEFAULT_BOOTSTRAP_PEERS.iter().map(|s| (*s).to_string()).collect();
    } else {
        config.bootstrap_peers = sanitized;
    }
    config.migrated_v034_udp_relays = true;
}

fn apply_v035_pure_udp_relays_migration(config: &mut PersistedConfig) {
    if config.migrated_v035_pure_udp_relays {
        return;
    }
    // Connecting both `udp://183.230.36.171:11010` and `tcp://183.230.36.171:11010` causes
    // EasyTier (`tunnel: tcp,udp`) to shift WebRTC packets onto TCP under public-relay rate
    // policing, producing 3-4s TCP head-of-line LinkFreezes. Keep built-in defaults pure UDP.
    let sanitized = sanitize_bootstrap_peers(config.bootstrap_peers.clone());
    let only_builtin_peers = !sanitized.is_empty()
        && sanitized.iter().all(|peer| {
            matches!(
                peer.to_ascii_lowercase().as_str(),
                "udp://183.230.36.171:11010"
                    | "tcp://183.230.36.171:11010"
                    | "udp://easytier.weiai.org.cn:11010"
                    | "tcp://easytier.weiai.org.cn:11010"
            )
        });
    if only_builtin_peers {
        config.bootstrap_peers = DEFAULT_BOOTSTRAP_PEERS.iter().map(|s| (*s).to_string()).collect();
    } else {
        config.bootstrap_peers = sanitized;
    }
    config.migrated_v035_pure_udp_relays = true;
}

fn apply_v036_clean_weiai_udp_migration(config: &mut PersistedConfig) {
    if config.migrated_v036_clean_weiai_udp {
        return;
    }
    config.bootstrap_peers.retain(|peer| {
        !peer.trim().eq_ignore_ascii_case("udp://easytier.weiai.org.cn:11010")
    });
    if config.bootstrap_peers.is_empty() {
        config.bootstrap_peers = DEFAULT_BOOTSTRAP_PEERS.iter().map(|s| (*s).to_string()).collect();
    }
    config.migrated_v036_clean_weiai_udp = true;
}

fn write_synced(path: &Path, bytes: &[u8], create_new: bool) -> io::Result<()> {
    let mut options = File::options();
    options.write(true).create(true).truncate(true).create_new(create_new);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    let result = file.write_all(bytes)
        .and_then(|()| file.flush())
        .and_then(|()| file.sync_all());
    if create_new && result.is_err() {
        drop(file);
        let _ = fs::remove_file(path);
    }
    result
}

fn preserve_corrupt_state(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let snapshot = path.with_extension("json.corrupt");
    if snapshot.is_file() {
        return Ok(());
    }
    // Never expose a partial snapshot or reuse a temp file left by an interrupted write.
    let tmp = path.with_extension(format!("json.corrupt.{:016x}.tmp", rand::random::<u64>()));
    write_synced(&tmp, bytes, true)?;
    let published = fs::hard_link(&tmp, &snapshot);
    let _ = fs::remove_file(&tmp);
    match published {
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists && snapshot.is_file() => Ok(()),
        result => result,
    }
}

#[cfg(windows)]
fn replace_state_file(source: &Path, destination: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    const MOVEFILE_REPLACE_EXISTING: u32 = 1;
    const MOVEFILE_WRITE_THROUGH: u32 = 8;
    #[link(name = "kernel32")]
    extern "system" {
        fn MoveFileExW(source: *const u16, destination: *const u16, flags: u32) -> i32;
    }
    let wide = |path: &Path| path.as_os_str().encode_wide().chain([0]).collect::<Vec<_>>();
    let (source, destination) = (wide(source), wide(destination));
    let flags = MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH;
    if unsafe { MoveFileExW(source.as_ptr(), destination.as_ptr(), flags) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(not(windows))]
fn replace_state_file(source: &Path, destination: &Path) -> io::Result<()> {
    fs::rename(source, destination)
}

fn primary_state(path: &Path) -> io::Result<Option<(PersistedConfig, Vec<u8>)>> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    match serde_json::from_slice(&bytes) {
        Ok(config) => Ok(Some((config, bytes))),
        Err(_) => {
            // Keep the first broken snapshot, including invalid UTF-8, across restarts.
            preserve_corrupt_state(path, &bytes)?;
            Ok(None)
        }
    }
}

fn load_state(path: &Path, load_passcode: impl Fn(&str) -> Option<String>) -> PersistedConfig {
    let mut config = primary_state(path)
        .unwrap_or_else(|error| {
            eprintln!("读取或保留主配置失败: {error}");
            None
        })
        .map(|(config, _)| config)
        .or_else(|| {
            let bytes = fs::read(path.with_extension("json.bak")).ok()?;
            serde_json::from_slice(&bytes).ok()
        })
        .unwrap_or_else(|| PersistedConfig {
            migrated_v023_defaults: true,
            migrated_v028_defaults: true,
            migrated_v032_udp_peers: true,
            migrated_v033_codec_auto: true,
            migrated_v034_udp_relays: true,
            migrated_v035_pure_udp_relays: true,
            migrated_v036_clean_weiai_udp: true,
            ..PersistedConfig::default()
        });
    for peer in &mut config.recent_peers {
        if peer.passcode.is_empty() {
            if let Some(passcode) = load_passcode(&peer.device_id) {
                peer.passcode = passcode;
            }
        }
    }
    config
}

fn save_state(
    path: &Path,
    config: &PersistedConfig,
    store_passcode: impl Fn(&str, &str) -> Result<(), String>,
) -> io::Result<()> {
    let previous = primary_state(path)?;
    let mut persisted = config.clone();
    let mut secured = HashSet::new();
    for peer in &mut persisted.recent_peers {
        if !peer.passcode.is_empty() && store_passcode(&peer.device_id, &peer.passcode).is_ok() {
            secured.insert(clean_device_id(&peer.device_id));
            peer.passcode.clear();
        }
    }
    let tmp = path.with_extension("json.tmp");
    write_synced(&tmp, &serde_json::to_vec_pretty(&persisted)?, false)?;
    let backup_path = path.with_extension("json.bak");
    let rotate = previous.is_some();
    // A recovered backup may itself be the legacy file being migrated.
    let backup = previous.or_else(|| {
        if secured.is_empty() {
            return None;
        }
        let bytes = fs::read(&backup_path).ok()?;
        Some((serde_json::from_slice(&bytes).ok()?, bytes))
    });
    if let Some((config, mut bytes)) = backup {
        // Keep the original bytes unless they would reintroduce a migrated secret.
        let mut redact = config.recent_peers.iter().enumerate()
            .filter(|(_, peer)| {
                !peer.passcode.is_empty() && secured.contains(&clean_device_id(&peer.device_id))
            })
            .peekable();
        let migrating = redact.peek().is_some();
        if migrating {
            let mut document: Value = serde_json::from_slice(&bytes)?;
            for (index, _) in redact {
                document["recent_peers"][index]["passcode"] = json!("");
            }
            bytes = serde_json::to_vec_pretty(&document)?;
        }
        if rotate || migrating {
            let backup_tmp = path.with_extension("json.bak.tmp");
            write_synced(&backup_tmp, &bytes, false)?;
            replace_state_file(&backup_tmp, &backup_path)?;
        }
    }
    replace_state_file(&tmp, path)?;
    #[cfg(unix)]
    if let Some(parent) = path.parent() {
        File::open(parent)?.sync_all()?;
    }
    Ok(())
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
    pub auto_lock_on_disconnect: bool,
    pub default_privacy_mode: bool,
    pub default_virtual_display: bool,
    pub autostart_enabled: bool,
    pub prelogin_unlock_supported: bool,
    pub prelogin_unlock_enabled: bool,
    pub quit_stops_services: bool,
    pub screen_recording_ok: bool,
    pub accessibility_ok: bool,
    pub virtual_display_supported: bool,
    pub virtual_display_installed: bool,
    pub virtual_mic_supported: bool,
    pub virtual_mic_installed: bool,
    pub virtual_mic_device: Option<String>,
    pub virtual_mic_needs_reboot: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HandshakeResponse {
    pub hostname: String,
    pub os: String,
    #[serde(default, deserialize_with = "deserialize_peer_mac")]
    pub mac_address: Option<String>,
    pub https_port: u16,
    pub access_pin: String,
    pub cert_sha256: String,
    #[serde(default = "default_true")]
    pub input_permission_ok: bool,
    #[serde(default)]
    pub virtual_display_ready: bool,
    #[serde(default)]
    pub virtual_display_active: bool,
    #[serde(default)]
    pub default_privacy_mode: bool,
    #[serde(default)]
    pub default_virtual_display: bool,
    #[serde(default)]
    pub vdd_width: Option<u32>,
    #[serde(default)]
    pub vdd_height: Option<u32>,
    #[serde(default)]
    pub vdd_refresh_hz: Option<u32>,
    #[serde(default)]
    pub vdd_scale_percent: Option<u32>,
    #[serde(default)]
    pub screen_locked: bool,
    #[serde(default)]
    pub prelogin: bool,
}

// The proxy records a peer only after the first frame, using the original four
// arguments. Scope the extra handshake metadata to that connection's future.
tokio::task_local! {
    pub(crate) static CONNECTING_MAC: std::cell::RefCell<Option<String>>;
}

fn deserialize_peer_mac<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    let mac = Option::<String>::deserialize(d)?.filter(|s| wol::parse_mac(s).is_ok());
    let _ = CONNECTING_MAC.try_with(|slot| slot.replace(mac.clone()));
    Ok(mac)
}

#[derive(Debug, Clone, Serialize)]
pub struct PeerProbeResult {
    pub peer: String,
    pub reachable: bool,
    pub rtt_ms: Option<u64>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct MobileWebAccess {
    pub url: String,
    pub pin: String,
    pub qr_svg: String,
    pub release_id: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum PinUse {
    Mobile(u32),
    Desktop(Instant, Option<String>),
}

fn default_true() -> bool {
    true
}

#[derive(Clone, Copy)]
struct Disconnect {
    handshake_gen: u64,
    should_lock: bool,
}

pub struct HostManager {
    hostname: String,
    mac_address: Option<String>,
    config: PersistedConfig,
    config_path: PathBuf,
    app_data_dir: PathBuf,
    easytier_child: Option<Arc<ManagedChild>>,
    moonlight_child: Option<Arc<ManagedChild>>,
    host_status: String,
    tun_mode: String,
    easytier_ports: Option<EasyTierPorts>,
    p2p_active: bool,
    relay_online: bool,
    access_pin: String,
    web_url: String,
    cert_sha256: String,
    last_error: Option<String>,
    screen_recording_ok: bool,
    accessibility_ok: bool,
    virtual_display_supported: bool,
    virtual_display_installed: bool,
    vdd_lease_id: Option<String>,
    vdd_lease_owner_session: Option<String>,
    vdd_heartbeat_cancel: Option<watch::Sender<bool>>,
    vdd_pending_release: Option<String>,
    handshake_bound: bool,
    focus_token: String,
    pin_use: Option<PinUse>,
    last_remote_activity: Option<Instant>,
    live_sessions: Vec<(String, Instant)>,
    ended_sessions: VecDeque<String>,
    legacy_session_seen_at: Option<Instant>,
    pending_disconnect: Option<Disconnect>,
    active_remote_session: Option<String>,
    active_session_handshake_gen: u64,
    handshake_generation: u64,
    curtain_owner_sessions: Vec<(String, u64)>,
    legacy_curtain_owner: Option<u64>,
    curtain_owner_handshake_gen: u64,
    curtain_action_lock: Arc<Mutex<()>>,
    lifecycle_lock: Arc<Mutex<()>>,
    lifecycle_generation: u64,
    generation_changed: watch::Sender<u64>,
    shutting_down: bool,
    pending_settings: bool,
    retry_after: Option<Instant>,
    #[cfg(windows)]
    recovery: windows_process::Recovery,
    #[cfg(unix)]
    unix_recovery: unix_process::Recovery,
    #[cfg(any(windows, unix))]
    recover_on_shutdown: bool,
    #[cfg(any(windows, unix))]
    sweep_when_disabled: bool,
    #[cfg(any(windows, unix))]
    sweep_client_orphans_on_startup: bool,
}

impl HostManager {
    pub fn load(_app: &AppHandle, focus_token: String, handshake_bound: bool) -> Arc<Mutex<Self>> {
        let base_dir = instance_dir();
        let _ = std::fs::create_dir_all(&base_dir);
        crate::native_ui::init_display_recovery(&base_dir);
        let config_path = base_dir.join("state.json");

        let mut config = load_state(&config_path, credentials::load_peer_passcode);
        apply_v023_config_migration(&mut config);
        apply_v028_config_migration(&mut config);
        apply_v032_udp_peers_migration(&mut config);
        apply_v033_codec_auto_migration(&mut config);
        apply_v034_udp_relays_migration(&mut config);
        apply_v035_pure_udp_relays_migration(&mut config);
        apply_v036_clean_weiai_udp_migration(&mut config);

        if clean_device_id(&config.device_id).len() != 9 {
            config.device_id = generate_device_id();
        }
        if config.passcode.trim().len() < 4 {
            config.passcode = generate_passcode();
        }
        config.bootstrap_peers = sanitize_bootstrap_peers(config.bootstrap_peers.clone());

        #[cfg(windows)]
        let recovery = windows_process::Recovery::new(_app, &base_dir, &config.device_id);
        #[cfg(unix)]
        let unix_recovery = {
            let recovery = unix_process::Recovery::new(&base_dir, &config.device_id);
            let _ = UNIX_RECOVERY_FALLBACK.set(recovery.clone());
            recovery
        };
        let mgr = Self::new(
            base_dir,
            config_path,
            config,
            focus_token,
            handshake_bound,
            #[cfg(windows)]
            recovery,
            #[cfg(unix)]
            unix_recovery,
        );
        mgr.save_best_effort();
        Arc::new(Mutex::new(mgr))
    }

    fn new(
        base_dir: PathBuf,
        config_path: PathBuf,
        config: PersistedConfig,
        focus_token: String,
        handshake_bound: bool,
        #[cfg(windows)] recovery: windows_process::Recovery,
        #[cfg(unix)] unix_recovery: unix_process::Recovery,
    ) -> Self {
        Self {
            hostname: local_hostname(),
            mac_address: None,
            config,
            config_path,
            #[cfg(windows)]
            recovery,
            #[cfg(unix)]
            unix_recovery,
            #[cfg(any(windows, unix))]
            recover_on_shutdown: true,
            #[cfg(any(windows, unix))]
            sweep_when_disabled: false,
            #[cfg(any(windows, unix))]
            sweep_client_orphans_on_startup: true,
            app_data_dir: base_dir,
            easytier_child: None,
            moonlight_child: None,
            host_status: "stopped".to_string(),
            tun_mode: "no-tun".to_string(),
            easytier_ports: None,
            p2p_active: false,
            relay_online: false,
            access_pin: String::new(),
            web_url: String::new(),
            cert_sha256: String::new(),
            last_error: None,
            screen_recording_ok: !cfg!(target_os = "macos"),
            accessibility_ok: !cfg!(target_os = "macos"),
            virtual_display_supported: false,
            virtual_display_installed: false,
            vdd_lease_id: None,
            vdd_lease_owner_session: None,
            vdd_heartbeat_cancel: None,
            vdd_pending_release: None,
            handshake_bound,
            focus_token,
            pin_use: None,
            last_remote_activity: None,
            live_sessions: Vec::new(),
            ended_sessions: VecDeque::new(),
            legacy_session_seen_at: None,
            pending_disconnect: None,
            active_remote_session: None,
            active_session_handshake_gen: 0,
            handshake_generation: 0,
            curtain_owner_sessions: Vec::new(),
            legacy_curtain_owner: None,
            curtain_owner_handshake_gen: 0,
            curtain_action_lock: Arc::new(Mutex::new(())),
            lifecycle_lock: Arc::new(Mutex::new(())),
            lifecycle_generation: 0,
            generation_changed: watch::channel(0).0,
            shutting_down: false,
            pending_settings: true,
            retry_after: None,
        }
    }

    fn save_sync(&self) -> io::Result<()> {
        save_state(&self.config_path, &self.config, credentials::store_peer_passcode)
            .inspect_err(|error| eprintln!("保存 HomeLook 配置失败: {error}"))
    }

    fn save_best_effort(&self) {
        let _ = self.save_sync();
    }

    fn prune_stale_live_sessions(&mut self, now: Instant) {
        self.prune_stale_live_sessions_excluding(now, None, false);
    }

    fn prune_stale_live_sessions_excluding(
        &mut self,
        now: Instant,
        keep_session: Option<&str>,
        keep_legacy_session: bool,
    ) {
        let had_sessions = self.has_live_sessions();
        if !keep_legacy_session
            && self.legacy_session_seen_at.is_some_and(|last_activity| {
                now.saturating_duration_since(last_activity) > LIVE_SESSION_TTL
            })
        {
            self.legacy_session_seen_at = None;
            self.legacy_curtain_owner = None;
        }
        self.live_sessions.retain(|(session, last_activity)| {
            keep_session == Some(session.as_str())
                || now.saturating_duration_since(*last_activity) <= LIVE_SESSION_TTL
        });
        self.curtain_owner_sessions.retain(|(owner, _)| {
            self.live_sessions.iter().any(|(sid, _)| sid == owner)
        });
        self.active_remote_session = self.live_sessions.last().map(|(sid, _)| sid.clone());
        let vdd_owner_is_live = match self.vdd_lease_owner_session.as_deref() {
            Some(owner) => self.live_sessions.iter().any(|(sid, _)| sid == owner),
            None => self.legacy_session_seen_at.is_some(),
        };
        if self.vdd_lease_id.is_some() && !vdd_owner_is_live {
            self.cancel_active_vdd_lease();
        }
        // A handshake or request can observe the last expiry before the monitor does.
        if had_sessions && !self.has_live_sessions() {
            self.queue_disconnect();
        }
    }

    fn queue_disconnect(&mut self) {
        self.pending_disconnect = Some(Disconnect {
            handshake_gen: self.handshake_generation,
            should_lock: self.config.auto_lock_on_disconnect,
        });
    }

    fn disconnect_live_sessions(&mut self) {
        if self.has_live_sessions() {
            self.clear_remote_session();
            self.queue_disconnect();
        }
    }

    fn has_live_sessions(&self) -> bool {
        !self.live_sessions.is_empty() || self.legacy_session_seen_at.is_some()
    }

    fn record_session_handshake(&mut self, req_session: Option<&str>) {
        if self.session_has_ended(req_session) {
            return;
        }
        self.pending_disconnect = None;
        let now = Instant::now();
        self.handshake_generation = self.handshake_generation.wrapping_add(1);
        if let Some(sid) = req_session {
            self.register_live_session(sid, now);
        } else {
            self.legacy_session_seen_at = Some(now);
            if self.live_sessions.is_empty() {
                self.active_session_handshake_gen = self.handshake_generation;
            }
        }
        self.last_remote_activity = Some(now);
    }

    fn register_live_session(&mut self, sid: &str, now: Instant) {
        self.pending_disconnect = None;
        self.live_sessions.retain(|(session, _)| session != sid);
        self.live_sessions.push((sid.to_string(), now));
        let overflow = self.live_sessions.len().saturating_sub(MAX_LIVE_SESSIONS);
        self.live_sessions.drain(..overflow);
        self.active_remote_session = Some(sid.to_string());
        self.active_session_handshake_gen = self.handshake_generation;
    }

    fn session_has_ended(&self, req_session: Option<&str>) -> bool {
        req_session.is_some_and(|sid| self.ended_sessions.iter().any(|session| session == sid))
    }

    #[must_use]
    fn accept_action_session(
        &mut self,
        action: &HostAction,
        req_session: Option<&str>,
        now: Instant,
    ) -> bool {
        if self.session_has_ended(req_session) {
            return false;
        }
        if matches!(action, HostAction::SessionEndGen(_)) {
            // Keep the ending session live while pruning other stale sessions.
            self.prune_stale_live_sessions_excluding(now, req_session, req_session.is_none());
            return true;
        }
        self.prune_stale_live_sessions(now);
        self.pending_disconnect = None;
        let Some(sid) = req_session else {
            self.legacy_session_seen_at = Some(now);
            return true;
        };
        self.refresh_live_session(sid, now);
        true
    }

    fn refresh_live_session(&mut self, sid: &str, now: Instant) {
        if let Some((_, last_activity)) = self
            .live_sessions
            .iter_mut()
            .find(|(session, _)| session == sid)
        {
            *last_activity = now;
        } else if self.live_sessions.is_empty() {
            self.register_live_session(sid, now);
        } else {
            // A resumed session must not displace the latest handshake at the end.
            if self.live_sessions.len() == MAX_LIVE_SESSIONS {
                self.live_sessions.remove(0);
            }
            self.live_sessions.insert(0, (sid.to_string(), now));
        }
    }

    fn should_preserve_existing_exclusion_on_enable(
        &self,
        req_session: Option<&str>,
        prepare_backup: bool,
        physical_excluded: bool,
    ) -> bool {
        !prepare_backup
            && physical_excluded
            && (self
                .curtain_owner_sessions
                .iter()
                .any(|(owner, _)| Some(owner.as_str()) != req_session)
                || (req_session.is_some() && self.legacy_curtain_owner.is_some()))
    }

    fn set_curtain_owner(&mut self, req_session: Option<String>, generation: u64) {
        if let Some(sid) = req_session {
            if let Some((_, owner_gen)) = self
                .curtain_owner_sessions
                .iter_mut()
                .find(|(owner, _)| owner == &sid)
            {
                *owner_gen = generation;
            } else {
                self.curtain_owner_sessions.push((sid, generation));
            }
        } else {
            self.legacy_curtain_owner = Some(generation);
        }
    }

    fn finish_curtain_enable(
        &mut self,
        req_session: Option<String>,
        action_handshake_gen: u64,
        outcome: &Result<crate::native_ui::PrivacyCurtainOutcome, &'static str>,
    ) {
        let Ok(status) = outcome else {
            return;
        };
        if (status.curtain_active || status.curtain_desired)
            && !self.session_has_ended(req_session.as_deref())
        {
            self.set_curtain_owner(req_session, status.privacy_gen);
            self.curtain_owner_handshake_gen = action_handshake_gen;
        }
    }

    fn clear_curtain_owner(&mut self) {
        self.curtain_owner_sessions.clear();
        self.legacy_curtain_owner = None;
        self.curtain_owner_handshake_gen = 0;
    }

    fn clear_remote_session(&mut self) {
        self.pending_disconnect = None;
        self.last_remote_activity = None;
        self.clear_curtain_owner();
        self.live_sessions.clear();
        self.legacy_session_seen_at = None;
        self.active_remote_session = None;
        self.active_session_handshake_gen = 0;
        crate::native_ui::restore_remote_dpi_scales();
    }

    pub fn ui_state(&self) -> UiState {
        let host_ip = derive_mesh_credentials(&self.config.device_id, &self.config.passcode)
            .map(|c| c.host_ip)
            .unwrap_or_else(|_| "--".to_string());
        let virtual_mic = crate::virtual_mic::detect_virtual_mic();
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
            auto_lock_on_disconnect: self.config.auto_lock_on_disconnect,
            default_privacy_mode: self.config.default_privacy_mode,
            default_virtual_display: self.config.default_virtual_display,
            autostart_enabled: crate::autostart::is_autostart_enabled(),
            prelogin_unlock_supported: crate::autostart::is_prelogin_unlock_supported(),
            prelogin_unlock_enabled: crate::autostart::is_prelogin_unlock_enabled(),
            quit_stops_services: self.config.quit_stops_services,
            screen_recording_ok: self.screen_recording_ok,
            accessibility_ok: self.accessibility_ok,
            virtual_display_supported: self.virtual_display_supported,
            virtual_display_installed: self.virtual_display_installed,
            virtual_mic_supported: virtual_mic.supported,
            virtual_mic_installed: virtual_mic.installed,
            virtual_mic_device: virtual_mic.device_name,
            virtual_mic_needs_reboot: virtual_mic.needs_reboot,
        }
    }

    pub fn quit_stops_services(&self) -> bool {
        self.config.quit_stops_services
    }

    pub fn set_quit_stops_services(&mut self, enabled: bool) {
        self.config.quit_stops_services = enabled;
        self.save_best_effort();
    }

    fn apply_capabilities(&mut self, caps: HostCapabilities) -> bool {
        let changed = self.screen_recording_ok != caps.screen_recording_ok
            || self.accessibility_ok != caps.accessibility_ok;
        self.screen_recording_ok = caps.screen_recording_ok;
        self.accessibility_ok = caps.accessibility_ok;
        if !crate::vdd_client::is_supported() {
            let (supported, installed) = if crate::native_ui::is_macos_vdd_supported() {
                (true, true)
            } else {
                (caps.virtual_display_supported, caps.virtual_display_installed)
            };
            let vdd_changed = self.set_vdd_capabilities(supported, Some(installed));
            return changed || vdd_changed;
        }
        changed
    }

    fn set_vdd_capabilities(&mut self, supported: bool, installed: Option<bool>) -> bool {
        let installed = installed.unwrap_or(self.virtual_display_installed);
        let changed = self.virtual_display_supported != supported
            || self.virtual_display_installed != installed;
        self.virtual_display_supported = supported;
        self.virtual_display_installed = installed;
        changed
    }

    fn has_vdd_lease(&self) -> bool {
        self.vdd_lease_id.is_some() || self.vdd_pending_release.is_some()
    }

    fn virtual_display_ready(&self) -> bool {
        self.virtual_display_supported && self.virtual_display_installed
    }

    #[cfg(test)]
    fn headless_vdd_mode(&self, physical_displays: usize) -> Option<(u32, u32, u32)> {
        (physical_displays == 0 && self.virtual_display_ready() && self.vdd_lease_id.is_none())
            .then(|| self.stream_vdd_mode())
    }

    #[cfg(any(windows, target_os = "macos", test))]
    fn stream_vdd_mode(&self) -> (u32, u32, u32) {
        let settings = &self.config.stream_settings;
        let (width, height) = settings.display_size();
        let refresh_hz = match settings.fps {
            0 => 60,
            fps => fps.clamp(30, 240),
        };
        (width, height, refresh_hz)
    }

    fn needs_disconnect_cleanup(&self) -> bool {
        self.pending_disconnect.is_some()
            || (self.vdd_pending_release.is_some() && !self.has_live_sessions())
    }

    fn authorized_vdd_session<'a>(
        &'a self,
        req_session: Option<&'a str>,
    ) -> Result<Option<&'a str>, String> {
        let caller = req_session.or(self.active_remote_session.as_deref());
        if self.vdd_lease_id.is_some() && self.vdd_lease_owner_session.as_deref() != caller {
            return Err("虚拟屏正被其他会话使用".into());
        }
        Ok(caller)
    }

    fn cancel_active_vdd_lease(&mut self) {
        self.vdd_heartbeat_cancel.take();
        self.vdd_lease_owner_session = None;
        crate::native_ui::set_virtual_workspace_guard(None);
        if let Some(lease_id) = self.vdd_lease_id.take() {
            self.vdd_pending_release = Some(lease_id);
        }
    }

    async fn release_active_vdd_lease(&mut self) -> Result<(), String> {
        self.cancel_active_vdd_lease();
        #[cfg(target_os = "macos")]
        {
            if self.vdd_pending_release.is_some() || crate::native_ui::macos_vdd_is_active() {
                let _ = tokio::task::spawn_blocking(crate::native_ui::macos_vdd_exit).await;
                self.vdd_pending_release = None;
            }
            return Ok(());
        }
        #[cfg(not(target_os = "macos"))]
        if let Some(lease_id) = self.vdd_pending_release.clone() {
            if crate::native_ui::is_physical_display_excluded() {
                let restore_id = lease_id.clone();
                match tokio::task::spawn_blocking(move || {
                    crate::vdd_client::set_physical_excluded(restore_id, false)
                })
                .await
                {
                    Ok(Ok(status)) if !status.physical_excluded => {
                        crate::native_ui::set_physical_exclusion_state(false, false);
                    }
                    Ok(Ok(_)) => {}
                    Ok(Err(error)) => {
                        eprintln!(
                            "释放虚拟显示器前恢复物理显示器失败(将由服务清理兜底): {error}"
                        );
                    }
                    Err(error) => {
                        eprintln!(
                            "释放虚拟显示器前恢复物理显示器任务失败(将由服务清理兜底): {error}"
                        );
                    }
                }
            }
            tokio::task::spawn_blocking(move || crate::vdd_client::release(lease_id))
                .await
                .map_err(|error| error.to_string())??;
            crate::native_ui::set_physical_exclusion_state(false, false);
            self.vdd_pending_release = None;
        }
        Ok(())
    }

    // The caller holds both the curtain and host locks until the display is safe.
    async fn release_before_restore(&mut self) -> Result<bool, &'static str> {
        let release = self.release_active_vdd_lease().await;
        self.lock_after_release(release, try_lock_workstation).await
    }

    async fn lock_after_release(
        &mut self,
        release: Result<(), String>,
        lock: impl AsyncFnOnce() -> bool,
    ) -> Result<bool, &'static str> {
        release.map_err(|error| {
            eprintln!("释放虚拟显示器失败: {error}");
            "503 Service Unavailable"
        })?;
        let should_lock = self.pending_disconnect.is_some_and(|pending| {
            pending.should_lock && self.can_retry_session_end_lock(pending.handshake_gen)
        });
        let locked = should_lock && lock().await;
        if should_abort_on_lock_failure(should_lock, locked) {
            // Windows and macOS keep the curtain and retry on the next monitor tick.
            // Unsupported platforms cannot retry a lock or display a curtain.
            #[cfg(not(any(windows, target_os = "macos")))]
            self.clear_remote_session();
            return Err("500 Internal Server Error");
        }
        if let Some(pending) = &mut self.pending_disconnect {
            // A curtain retry must not lock the workstation twice.
            pending.should_lock = false;
        }
        Ok(locked)
    }

    async fn finish_disconnect(
        &mut self,
        app: &AppHandle,
    ) -> Result<(bool, crate::native_ui::PrivacyCurtainOutcome), &'static str> {
        // A leftover curtain or VDD needs retries even if no session requested a lock.
        self.pending_disconnect.get_or_insert(Disconnect {
            handshake_gen: self.handshake_generation,
            should_lock: false,
        });
        let locked = self.release_before_restore().await?;
        let restored = timeout(
            PRIVACY_ACTION_TIMEOUT,
            crate::native_ui::disable_privacy_curtain_for_gen(app, None),
        )
        .await
        .unwrap_or(Err("privacy curtain update timed out"));
        match restored {
            Ok(outcome) if should_clear_curtain_owner_on_disable(&outcome) => {
                self.clear_remote_session();
                Ok((locked, outcome))
            }
            Ok(_) => Err("503 Service Unavailable"),
            Err(error) => {
                eprintln!("结束远程会话后恢复显示失败: {error}");
                Err("503 Service Unavailable")
            }
        }
    }

    async fn restore_host_display(&mut self, app: Option<&AppHandle>) -> Result<(), String> {
        self.disconnect_live_sessions();
        let restored = if let Some(app) = app {
            self.finish_disconnect(app).await.map(|_| ())
        } else {
            // Shutdown has no app handle and may already be leaving the UI event loop.
            self.release_before_restore().await.map(|_| {
                crate::native_ui::clear_privacy_curtain_sync();
                self.clear_remote_session();
            })
        };
        restored.map_err(|status| format!("结束远程会话时恢复显示失败 ({status})"))
    }

    fn update_permission_status(&mut self, health: NativeHealth) -> bool {
        self.host_status = match (self.host_status.as_str(), health) {
            ("needs_permission", NativeHealth::Ready) => "ready".into(),
            ("ready", NativeHealth::NeedsPermission) => "needs_permission".into(),
            _ => return false,
        };
        true
    }

    fn save_recent_peers(&mut self, peers: Vec<RecentPeer>) -> io::Result<()> {
        let previous = std::mem::replace(&mut self.config.recent_peers, peers);
        if let Err(error) = self.save_sync() {
            self.config.recent_peers = previous;
            return Err(error);
        }
        for peer in previous {
            if !self.config.recent_peers.iter().any(|p| p.device_id == peer.device_id) {
                credentials::delete_peer_passcode(&peer.device_id);
            }
        }
        Ok(())
    }

    /// Returns the save error, if any, without changing the previous history on failure.
    pub fn record_recent_peer(
        &mut self,
        device_id: &str,
        passcode: &str,
        hostname: &str,
        os: &str,
    ) -> Option<io::Error> {
        let clean = clean_device_id(device_id);
        let mut peers = self.config.recent_peers.clone();
        let mac_address = CONNECTING_MAC.try_with(|slot| slot.take()).ok().flatten()
            .or_else(|| peers.iter().find(|p| p.device_id == clean)?.mac_address.clone());
        peers.retain(|p| p.device_id != clean);
        peers.insert(
            0,
            RecentPeer {
                device_id: clean,
                passcode: passcode.to_uppercase(),
                hostname: hostname.to_string(),
                os: os.to_string(),
                mac_address,
                last_used: unix_now(),
            },
        );
        peers.truncate(12);
        self.save_recent_peers(peers).err()
    }

    /// Returns the save error, if any, leaving the peer and its credential intact.
    pub fn remove_recent_peer(&mut self, device_id: &str) -> Option<io::Error> {
        let clean = clean_device_id(device_id);
        let mut peers = self.config.recent_peers.clone();
        peers.retain(|p| p.device_id != clean);
        self.save_recent_peers(peers).err()
    }

    pub fn set_bootstrap_peers(&mut self, peers: Vec<String>) {
        self.config.bootstrap_peers = sanitize_bootstrap_peers(peers);
        self.save_best_effort();
    }

    pub fn bootstrap_peers(&self) -> Vec<String> {
        self.config.bootstrap_peers.clone()
    }

    fn show_mobile_pin(&mut self, pin: &str, release_id: u32) {
        // Displaying the same PIN must neither extend nor release a desktop handshake.
        if self.access_pin == pin && matches!(self.pin_use, Some(PinUse::Desktop(..))) {
            return;
        }
        pin.clone_into(&mut self.access_pin);
        self.pin_use = Some(PinUse::Mobile(release_id));
    }

    pub fn release_mobile_web_pin(&mut self, release_id: u32) {
        if self.pin_use == Some(PinUse::Mobile(release_id)) {
            self.pin_use = None;
        }
    }

    pub fn recent_peer_mac(&self, device_id: &str) -> Result<String, String> {
        let clean = clean_device_id(device_id);
        self.config.recent_peers.iter().find(|peer| peer.device_id == clean)
            .ok_or("未找到最近连接的设备")?
            .mac_address.clone().ok_or_else(|| "设备未提供 MAC 地址，请重新连接后再试".into())
    }

    pub fn rotate_passcode(&mut self) -> String {
        self.config.passcode = generate_passcode();
        self.save_best_effort();
        self.config.passcode.clone()
    }

    pub fn set_custom_passcode(&mut self, raw: &str) -> Result<String, String> {
        let cleaned = normalize_custom_passcode(raw)?;
        self.config.passcode = cleaned.clone();
        self.save_best_effort();
        Ok(cleaned)
    }

    pub fn set_enabled_flag(&mut self, enabled: bool) {
        self.config.host_enabled = enabled;
        self.save_best_effort();
    }

    pub fn config_snapshot(&self) -> PersistedConfig {
        self.config.clone()
    }

    fn invalidate_startup(&mut self) {
        self.lifecycle_generation += 1;
        self.generation_changed.send_replace(self.lifecycle_generation);
    }

    fn reset_status(&mut self, status: &str) {
        self.host_status = status.to_string();
        self.p2p_active = false;
        self.relay_online = false;
        self.web_url.clear();
        self.cert_sha256.clear();
        self.access_pin.clear();
        self.pin_use = None;
        self.last_error = None;
    }

    pub fn stop_children_sync(&mut self) {
        self.request_shutdown();
        #[cfg(target_os = "macos")]
        crate::native_ui::macos_vdd_exit();
        if !self.has_vdd_lease() && self.pending_disconnect.is_none() {
            crate::native_ui::clear_privacy_curtain_sync();
        }
        let mut stopped = true;
        for slot in [&mut self.moonlight_child, &mut self.easytier_child] {
            if let Some(managed) = slot {
                let result = managed.child.try_lock().is_ok_and(|mut child| child.stop_sync().is_ok());
                if result {
                    *slot = None;
                } else {
                    stopped = false;
                }
            }
        }
        if stopped {
            #[cfg(any(windows, unix))]
            let _ = save_process_records(self);
            self.easytier_ports = None;
            self.reset_status("stopped");
        }
    }

    pub fn has_running_children(&self) -> bool {
        self.moonlight_child.is_some() || self.easytier_child.is_some()
    }

    pub fn request_shutdown(&mut self) {
        self.shutting_down = true;
        self.invalidate_startup();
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

const BOOTSTRAP_CACHE_TTL: Duration = Duration::from_secs(300);
type BootstrapCache = HashMap<String, (Instant, Vec<IpAddr>)>;
static BOOTSTRAP_CACHE: OnceLock<std::sync::Mutex<BootstrapCache>> = OnceLock::new();

fn bootstrap_cache() -> &'static std::sync::Mutex<BootstrapCache> {
    BOOTSTRAP_CACHE.get_or_init(Default::default)
}

fn cached_ips(cache: &BootstrapCache, host: &str, now: Instant) -> Vec<IpAddr> {
    cache
        .get(host)
        .filter(|(expiry, _)| *expiry > now)
        .map(|(_, ips)| ips.clone())
        .unwrap_or_default()
}

fn update_bootstrap_cache(
    cache: &mut BootstrapCache,
    host: &str,
    v4: Option<Vec<IpAddr>>,
    v6: Option<Vec<IpAddr>>,
    now: Instant,
) {
    let mut ips = v4.iter().chain(&v6).flatten().copied().collect::<Vec<_>>();
    if v4.is_none() || v6.is_none() {
        if ips.is_empty() {
            return;
        }
        let prior = cached_ips(cache, host, now);
        ips.extend(prior.into_iter().filter(|ip| {
            (ip.is_ipv4() && v4.is_none()) || (ip.is_ipv6() && v6.is_none())
        }));
        // A failed lookup cannot extend the lifetime of addresses we did not verify.
        if let Some((expiry, _)) = cache.get(host).filter(|(expiry, _)| *expiry > now) {
            cache.insert(host.to_string(), (*expiry, ips));
            return;
        }
    }
    cache.insert(host.to_string(), (now + BOOTSTRAP_CACHE_TTL, ips));
}

async fn doh_family(client: &reqwest::Client, host: &str, rr: u64) -> Option<Vec<IpAddr>> {
    for endpoint in [
        "https://223.5.5.5/resolve",
        "https://223.6.6.6/resolve",
        "https://1.1.1.1/dns-query",
    ] {
        let Ok(resp) = client
            .get(endpoint)
            .header("Accept", "application/dns-json")
            .query(&[("name", host), ("type", if rr == 1 { "A" } else { "AAAA" })])
            .send()
            .await
        else {
            continue;
        };
        if !resp.status().is_success() {
            continue;
        }
        let Ok(body) = resp.json::<Value>().await else {
            continue;
        };
        match body.get("Status").and_then(Value::as_u64) {
            Some(0) => {
                let ips = body["Answer"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|answer| answer["type"].as_u64() == Some(rr))
                    .filter_map(|answer| answer["data"].as_str()?.parse::<IpAddr>().ok())
                    .filter(|ip| ip.is_ipv4() == (rr == 1) && is_usable_public_ip(*ip))
                    .collect();
                return Some(ips);
            }
            Some(3) => return Some(Vec::new()),
            _ => continue,
        }
    }
    None
}

fn socket_peer(url: &url::Url) -> bool {
    matches!(url.scheme(), "tcp" | "udp" | "quic" | "wg" | "faketcp")
}

fn select_probe_public_addrs(ips: Vec<IpAddr>, port: u16) -> Vec<SocketAddr> {
    let mut unique = HashSet::new();
    let ips: Vec<_> = ips
        .into_iter()
        .filter(|ip| is_usable_public_ip(*ip) && unique.insert(*ip))
        .collect();
    let v4 = ips.iter().filter(|ip| ip.is_ipv4()).take(2);
    let v6 = ips.iter().filter(|ip| ip.is_ipv6()).take(1);
    v4.chain(v6).map(|ip| SocketAddr::new(*ip, port)).collect()
}

async fn resolve_probe_addrs(host: &str, port: u16) -> Result<Vec<SocketAddr>, String> {
    if let Ok(ip) = host.parse::<IpAddr>() {
        if is_fake_ip(ip) {
            return Err("拒绝代理虚假 IP".into());
        }
        return Ok(vec![SocketAddr::new(ip, port)]);
    }
    let cached = {
        let cache = bootstrap_cache().lock().unwrap_or_else(|e| e.into_inner());
        cached_ips(&cache, host, Instant::now())
    };
    let cached_addrs = select_probe_public_addrs(cached, port);
    if !cached_addrs.is_empty() {
        return Ok(cached_addrs);
    }
    if let Ok(client) = build_direct_http_client(Duration::from_millis(2500)) {
        let (v4, v6) = tokio::join!(doh_family(&client, host, 1), doh_family(&client, host, 28));
        if v4.is_some() || v6.is_some() {
            let resolved = {
                let mut cache = bootstrap_cache().lock().unwrap_or_else(|e| e.into_inner());
                let now = Instant::now();
                cache.retain(|_, (expiry, _)| *expiry > now);
                update_bootstrap_cache(&mut cache, host, v4, v6, now);
                cached_ips(&cache, host, now)
            };
            let addrs = select_probe_public_addrs(resolved, port);
            if !addrs.is_empty() {
                return Ok(addrs);
            }
        }
    }
    // Fallback for private/LAN domains when public DoH is unreachable, while still blocking Fake-IP.
    let mut unique = HashSet::new();
    let addrs: Vec<SocketAddr> = tokio::net::lookup_host((host, port))
        .await
        .map_err(|e| e.to_string())?
        .filter(|addr| !is_fake_ip(addr.ip()) && unique.insert(*addr))
        .collect();
    if addrs.is_empty() {
        return Err("域名解析被代理劫持或无可用地址".into());
    }
    Ok(addrs)
}

async fn probe_bootstrap_peer(peer: &str) -> Result<u64, String> {
    let url = url::Url::parse(peer.trim()).map_err(|e| e.to_string())?;
    if !matches!(url.scheme(), "tcp" | "udp" | "ws" | "wss" | "http" | "https") {
        return Err("不支持测速".into());
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err("中继地址无效".into());
    }
    let host = url.host_str().ok_or("缺少中继主机名")?.trim_matches(['[', ']']);
    let port = url.port_or_known_default().filter(|p| *p != 0).ok_or("中继端口无效")?;
    let addrs = timeout(Duration::from_millis(2500), resolve_probe_addrs(host, port))
        .await
        .map_err(|_| "域名解析超时")??;
    let start = Instant::now();
    timeout(Duration::from_millis(2500), TcpStream::connect(addrs.as_slice()))
        .await
        .map_err(|_| "连接超时")?
        .map_err(|e| match e.kind() {
            io::ErrorKind::TimedOut => "连接超时".to_string(),
            _ => e.to_string(),
        })?;
    Ok(start.elapsed().as_millis() as u64)
}

pub async fn probe_bootstrap_peers_list(peers: Vec<String>) -> Vec<PeerProbeResult> {
    let mut results: Vec<_> = peers.into_iter().map(|peer| PeerProbeResult {
        peer, reachable: false, rtt_ms: None, error: None,
    }).collect();
    let mut pending = tokio::task::JoinSet::new();
    let mut next = 0;
    while next < results.len() || !pending.is_empty() {
        while next < results.len() && pending.len() < 32 {
            let index = next;
            let peer = results[index].peer.clone();
            pending.spawn(async move { (index, probe_bootstrap_peer(&peer).await) });
            next += 1;
        }
        if let Some(Ok((index, outcome))) = pending.join_next().await {
            let result = &mut results[index];
            result.reachable = outcome.is_ok();
            match outcome {
                Ok(ms) => result.rtt_ms = Some(ms),
                Err(error) => result.error = Some(error),
            }
        }
    }
    results
}

pub fn fallback_cached_bootstrap_peers(peers: &[String]) -> Vec<String> {
    let cache = bootstrap_cache().lock().unwrap_or_else(|e| e.into_inner());
    let now = Instant::now();
    let mut seen = HashSet::new();
    let mut resolved = Vec::new();

    for peer in peers.iter().map(|s| s.trim()) {
        let Ok(url) = url::Url::parse(peer) else {
            continue;
        };
        let Some(host) = url.host_str() else {
            continue;
        };
        if matches!(url.scheme(), "ws" | "wss") {
            if seen.insert(peer.to_string()) {
                resolved.push(peer.to_string());
            }
            continue;
        }
        if !socket_peer(&url) {
            continue;
        }
        let Some(port) = url.port() else {
            continue;
        };
        if let Ok(ip) = host.trim_matches(['[', ']']).parse::<IpAddr>() {
            if !is_fake_ip(ip) && !ip.is_unspecified() && !ip.is_loopback()
                && seen.insert(peer.to_string())
            {
                resolved.push(peer.to_string());
            }
            continue;
        }

        let ips = cached_ips(&cache, host, now);
        let mut unique = HashSet::new();
        let ips: Vec<_> = ips.into_iter().filter(|ip| unique.insert(*ip)).collect();
        let v4 = ips.iter().filter(|ip| ip.is_ipv4()).take(2);
        let v6 = ips.iter().filter(|ip| ip.is_ipv6()).take(1);
        for ip in v4.chain(v6) {
            let uri = format!("{}://{}", url.scheme(), SocketAddr::new(*ip, port));
            if seen.insert(uri.clone()) {
                resolved.push(uri);
            }
        }
    }
    resolved
}

pub async fn resolve_bootstrap_peers_direct(peers: &[String]) -> Vec<String> {
    if let Ok(client) = build_direct_http_client(PROBE_TIMEOUT) {
        let mut lookups = tokio::task::JoinSet::new();
        let mut seen = HashSet::new();
        for peer in peers {
            let Ok(url) = url::Url::parse(peer.trim()) else {
                continue;
            };
            if !socket_peer(&url) {
                continue;
            }
            if let Some(url::Host::Domain(host)) = url.host() {
                if !seen.insert(host.to_string()) {
                    continue;
                }
                let (host, client) = (host.to_string(), client.clone());
                lookups.spawn(async move {
                    let (v4, v6) = tokio::join!(doh_family(&client, &host, 1), doh_family(&client, &host, 28));
                    (host, v4, v6)
                });
            }
        }
        while let Some(result) = lookups.join_next().await {
            if let Ok((host, v4, v6)) = result {
                let mut cache = bootstrap_cache().lock().unwrap_or_else(|e| e.into_inner());
                let now = Instant::now();
                cache.retain(|_, (expiry, _)| *expiry > now);
                update_bootstrap_cache(&mut cache, &host, v4, v6, now);
            }
        }
    }
    fallback_cached_bootstrap_peers(peers)
}

pub fn prepare_moonlightweb_config(mw_cfg: &Path, stream_settings: &StreamSettings) -> io::Result<()> {
    let map = std::fs::read_to_string(mw_cfg)
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default();
    let settings = build_moonlight_settings(map, stream_settings);
    fs::write(mw_cfg, serde_json::to_vec_pretty(&settings)?)
}

fn build_moonlight_native_tuning(performance_mode: &str) -> &'static str {
    // Keep the 20 ms Opus cadence on Windows, including latency mode. Hold the
    // encoder briefly when the SCTP queue fills instead of dropping references.
    // Software pacing stalls FrameSender at low relay bitrates, so omit pace=.
    if cfg!(windows) {
        match performance_mode {
            "quality" => {
                "preset=6,multipass=full,aq=1,taq=1,vbv=4,nvminqp=15,sctpburst=10,sctpbuf=256,linkhold=35,retrcut=20,ovfgood=0,audioframe=20,pregate=1"
            }
            _ => {
                "preset=5,multipass=full,aq=1,taq=1,vbv=3,sctpburst=10,sctpbuf=256,linkhold=35,retrcut=20,ovfgood=0,audioframe=20,pregate=1"
            }
        }
    } else {
        // Leave macOS/Linux audio framing at MoonlightWeb's native default: forcing audioframe=20
        // conflicts with ScreenCaptureKit's audio tap cadence and triggers late-burst waits/drops.
        "sctpburst=10,retrcut=20,ovfgood=0,pregate=1"
    }
}

fn build_moonlight_settings(mut map: Map<String, Value>, stream_settings: &StreamSettings) -> Value {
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
    map.insert("upnp_enabled".to_string(), json!(false));
    map.remove("public_ip");
    map.retain(|key, _| !key.starts_with("rendezvous_"));

    for (k, v) in stream_settings.to_moonlight_json() {
        map.insert(k, v);
    }
    map.insert(
        "native_tuning".to_string(),
        json!(build_moonlight_native_tuning(&stream_settings.performance_mode)),
    );
    map.insert("virtual_display".to_string(), json!(false));
    map.insert("virtual_display_enabled".to_string(), json!(false));
    map.insert("virtual_display_exclusive".to_string(), json!(false));

    Value::Object(map)
}

fn spawn_moonlight_process(mw_bin: &Path, mw_cfg: &Path, mw_log: &Path) -> Result<Child, String> {
    let mut cmd = Command::new(mw_bin);
    configure_hidden_command(&mut cmd);
    cmd.kill_on_drop(true);
    #[cfg(unix)]
    cmd.process_group(0);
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

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum NativeHealth {
    Ready,
    NeedsPermission,
    Missing,
    #[default]
    Unavailable,
}

impl NativeHealth {
    fn is_alive(self) -> bool {
        matches!(self, Self::Ready | Self::NeedsPermission)
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct HostCapabilities {
    health: NativeHealth,
    screen_recording_ok: bool,
    accessibility_ok: bool,
    virtual_display_supported: bool,
    virtual_display_installed: bool,
}

impl HostCapabilities {
    fn from_probe(host_found: bool, display: &Value, native: &Value) -> Self {
        let screen_recording_ok = display["state"].as_str() != Some("no_capture_permission")
            && native["needs_permission"].as_bool() != Some(true);
        let accessibility_ok = display["input_permission"].as_bool() != Some(false)
            && native["needs_input_permission"].as_bool() != Some(true);
        let virtual_display = &display["virtual_display"];
        let health = if !screen_recording_ok {
            NativeHealth::NeedsPermission
        } else if host_found {
            NativeHealth::Ready
        } else {
            NativeHealth::Missing
        };
        Self {
            health,
            screen_recording_ok,
            accessibility_ok,
            virtual_display_supported: virtual_display["supported"]
                .as_bool()
                .or_else(|| native["virtual_display_supported"].as_bool())
                .unwrap_or(false),
            virtual_display_installed: virtual_display["installed"].as_bool().unwrap_or(false),
        }
    }
}

static MW_LOCAL_CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
static CACHED_ADMIN_KEY: OnceLock<std::sync::Mutex<Option<String>>> = OnceLock::new();

fn mw_local_client() -> Option<&'static reqwest::Client> {
    if let Some(client) = MW_LOCAL_CLIENT.get() {
        return Some(client);
    }
    let client = reqwest::Client::builder()
        .no_proxy()
        .danger_accept_invalid_certs(true)
        .timeout(PROBE_TIMEOUT)
        .build()
        .ok()?;
    let _ = MW_LOCAL_CLIENT.set(client);
    MW_LOCAL_CLIENT.get()
}

fn admin_key_cache() -> &'static std::sync::Mutex<Option<String>> {
    CACHED_ADMIN_KEY.get_or_init(|| std::sync::Mutex::new(None))
}

fn invalidate_admin_key_cache() {
    if let Ok(mut guard) = admin_key_cache().lock() {
        *guard = None;
    }
}

struct MoonlightApi {
    client: reqwest::Client,
    base: String,
    admin_key: tokio::sync::Mutex<Option<String>>,
}

impl MoonlightApi {
    async fn local(port: u16) -> Option<Self> {
        let client = mw_local_client()?.clone();
        let base = format!("https://127.0.0.1:{port}");
        let cached = admin_key_cache().lock().ok().and_then(|g| g.clone());
        let api = Self {
            client,
            base,
            admin_key: tokio::sync::Mutex::new(cached),
        };
        if api.admin_key.lock().await.is_none() {
            let _ = api.refresh_admin_key().await;
        }
        Some(api)
    }

    async fn refresh_admin_key(&self) -> Option<String> {
        let resp = self
            .client
            .get(format!("{}/api/admin/token", self.base))
            .send()
            .await
            .ok()?
            .error_for_status()
            .ok()?
            .json::<Value>()
            .await
            .ok()?;
        let token = resp["token"]
            .as_str()
            .filter(|k| !k.is_empty())
            .map(str::to_owned)?;
        *self.admin_key.lock().await = Some(token.clone());
        if let Ok(mut guard) = admin_key_cache().lock() {
            *guard = Some(token.clone());
        }
        Some(token)
    }

    async fn authenticate(&self, request: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        let key = self.admin_key.lock().await.clone();
        match key {
            Some(key) => request.header("X-MW-Admin-Key", key),
            None => request,
        }
    }

    async fn get(&self, path: &str) -> Option<Value> {
        let url = format!("{}{path}", self.base);
        let resp = self.authenticate(self.client.get(&url)).await.send().await.ok()?;
        let resp = if matches!(resp.status().as_u16(), 401 | 403) && self.refresh_admin_key().await.is_some() {
            self.authenticate(self.client.get(&url)).await.send().await.ok()?
        } else {
            resp
        };
        resp.error_for_status().ok()?.json().await.ok()
    }

    async fn post(&self, path: &str, value: Value) -> Option<reqwest::Response> {
        let url = format!("{}{path}", self.base);
        let resp = self.authenticate(self.client.post(&url)).await.json(&value).send().await.ok()?;
        let resp = if matches!(resp.status().as_u16(), 401 | 403) && self.refresh_admin_key().await.is_some() {
            self.authenticate(self.client.post(&url)).await.json(&value).send().await.ok()?
        } else {
            resp
        };
        resp.error_for_status().ok()
    }

    async fn probe_capabilities(&self) -> HostCapabilities {
        // The local admin key also authorizes GET /api/hosts before the first PIN login.
        let Some(body) = self.get("/api/hosts").await else {
            return HostCapabilities::default();
        };
        let Some(hosts) = body["hosts"].as_array() else {
            return HostCapabilities::default();
        };
        let host = hosts.iter().find(|host| {
            host["uuid"].as_str() == Some("moonlightweb-native-host")
                || host["backendType"].as_str() == Some("native")
                || host["backend_type"].as_str() == Some("native")
        });
        let display = host.map_or(&Value::Null, |host| &host["nativeDisplay"]);
        let setup = if cfg!(target_os = "macos")
            || display["state"].as_str().is_none()
            || display["input_permission"].as_bool().is_none()
        {
            self.get("/api/setup/status").await.unwrap_or(Value::Null)
        } else {
            Value::Null
        };
        HostCapabilities::from_probe(host.is_some(), display, &setup["native"])
    }

    async fn fresh_pin(&self, prior: Option<&str>) -> Option<String> {
        let response = self.post("/api/admin/pin/generate", json!({})).await?;
        if let Ok(body) = response.json::<Value>().await {
            if let Some(pin) = pin_value(&body) {
                return (Some(pin) != prior && body["pin_consumed"].as_bool() != Some(true))
                    .then(|| pin.to_string());
            }
        }

        // Some versions omit the PIN in the successful generation response.
        let status = self.get("/api/auth/status").await?;
        let pin = pin_value(&status)?;
        (Some(pin) != prior && status["pin_consumed"].as_bool() != Some(true))
            .then(|| pin.to_string())
    }

    async fn ensure_pin(&self) -> Option<String> {
        let auth = self.get("/api/auth/status").await;
        if let Some(pin) = auth.as_ref().and_then(unconsumed_pin) {
            return Some(pin.to_string());
        }
        self.fresh_pin(auth.as_ref().and_then(pin_value)).await
    }

    async fn apply_settings(&self, settings: &StreamSettings) -> bool {
        self.post("/api/settings/streaming", Value::Object(settings.to_moonlight_json()))
            .await.is_some()
    }
}

fn pin_value(status: &Value) -> Option<&str> {
    status["pin"].as_str().map(str::trim)
        .filter(|pin| pin.len() == 6 && pin.bytes().all(|digit| digit.is_ascii_digit()))
}

fn unconsumed_pin(status: &Value) -> Option<&str> {
    if status["pin_consumed"].as_bool() == Some(false) {
        pin_value(status)
    } else {
        None
    }
}

fn mobile_url(lan: Option<std::net::Ipv4Addr>, config: &PersistedConfig) -> Result<String, String> {
    let ip = match lan {
        Some(ip) => ip.to_string(),
        None => derive_mesh_credentials(&config.device_id, &config.passcode)?.host_ip,
    };
    Ok(format!("https://{ip}:{MOONLIGHT_HTTPS_PORT}"))
}

pub async fn mobile_web_access(state: &Arc<Mutex<HostManager>>) -> Result<MobileWebAccess, String> {
    const UNAVAILABLE: &str = "被控服务尚未就绪";
    let lan = tokio::task::spawn_blocking(wol::primary_lan_ip).await.ok().flatten();
    let lifecycle = state.lock().await.lifecycle_lock.clone();
    let _operation = lifecycle.try_lock().map_err(|_| "被控服务忙，请稍后重试")?;
    let ready = |mgr: &HostManager| {
        mgr.config.host_enabled && !mgr.shutting_down && mgr.host_status == "ready"
    };
    let (url, generation) = {
        let mgr = state.lock().await;
        if !ready(&mgr) {
            return Err(UNAVAILABLE.into());
        }
        (mobile_url(lan, &mgr.config)?, mgr.lifecycle_generation)
    };
    // Keep the PIN out of browser history and the QR payload. Do not rotate
    // an unconsumed PIN that a desktop handshake may still be using.
    let qr_svg = crate::protocol::render_qr_svg(&url)?;
    let api = MoonlightApi::local(MOONLIGHT_HTTPS_PORT).await.ok_or(UNAVAILABLE)?;
    let status = api.get("/api/auth/status").await.ok_or(UNAVAILABLE)?;
    let pin = match unconsumed_pin(&status) {
        Some(pin) => pin.to_owned(),
        None => api.fresh_pin(pin_value(&status)).await.ok_or("无法获取访问 PIN")?,
    };
    let mut mgr = state.lock().await;
    if !ready(&mgr) || mgr.lifecycle_generation != generation {
        return Err(UNAVAILABLE.into());
    }
    let release_id = rand::random();
    mgr.show_mobile_pin(&pin, release_id);
    Ok(MobileWebAccess { url, pin, qr_svg, release_id })
}

fn issued_pin_is_protected(prior: &str, elapsed: Duration, status: Option<&Value>) -> bool {
    if elapsed >= ISSUED_PIN_TTL {
        return false;
    }
    let Some(status) = status else {
        return true;
    };
    if status["pin_consumed"].as_bool() == Some(true) {
        return false;
    }
    pin_value(status).is_none_or(|pin| pin == prior)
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

// Windows process verification and orphan recovery.
#[cfg(windows)]
mod windows_process {
    use super::*;
    use std::ffi::c_void;
    use std::mem::{size_of, zeroed};
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle, RawHandle};

    const QUERY: u32 = 0x1000;
    const SYNCHRONIZE: u32 = 0x0010_0000;
    const TERMINATE: u32 = 1;
    const PROCESS_SET_QUOTA: u32 = 0x0100;
    const PROCESS_TERMINATE: u32 = 0x0001;
    const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x0000_2000;
    const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION: u32 = 9;

    #[repr(C)]
    struct JobObjectBasicLimitInformation {
        per_process_user_time_limit: i64,
        per_job_user_time_limit: i64,
        limit_flags: u32,
        minimum_working_set_size: usize,
        maximum_working_set_size: usize,
        active_process_limit: u32,
        affinity: usize,
        priority_class: u32,
        scheduling_class: u32,
    }

    #[repr(C)]
    struct IoCounters {
        read_operation_count: u64,
        write_operation_count: u64,
        other_operation_count: u64,
        read_transfer_count: u64,
        write_transfer_count: u64,
        other_transfer_count: u64,
    }

    #[repr(C)]
    struct JobObjectExtendedLimitInformation {
        basic_limit_information: JobObjectBasicLimitInformation,
        io_info: IoCounters,
        process_memory_limit: usize,
        job_memory_limit: usize,
        peak_process_memory_used: usize,
        peak_job_memory_used: usize,
    }

    #[repr(C)]
    struct FileTime {
        low: u32,
        high: u32,
    }

    impl FileTime {
        fn ticks(&self) -> u64 {
            (u64::from(self.high) << 32) | u64::from(self.low)
        }
    }

    #[repr(C)]
    struct ProcessEntry {
        size: u32,
        usage: u32,
        pid: u32,
        heap: usize,
        module: u32,
        threads: u32,
        parent: u32,
        priority: i32,
        flags: u32,
        exe: [u16; 260],
    }

    #[repr(C)]
    struct UnicodeString {
        length: u16,
        capacity: u16,
        buffer: *const u16,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn OpenProcess(access: u32, inherit: i32, pid: u32) -> RawHandle;
        fn QueryFullProcessImageNameW(handle: RawHandle, flags: u32, buffer: *mut u16, len: *mut u32) -> i32;
        fn GetProcessTimes(handle: RawHandle, born: *mut FileTime, exit: *mut FileTime, kernel: *mut FileTime, user: *mut FileTime) -> i32;
        fn GetSystemTimeAsFileTime(time: *mut FileTime);
        fn CreateToolhelp32Snapshot(flags: u32, pid: u32) -> RawHandle;
        fn Process32FirstW(snapshot: RawHandle, entry: *mut ProcessEntry) -> i32;
        fn Process32NextW(snapshot: RawHandle, entry: *mut ProcessEntry) -> i32;
        fn WaitForSingleObject(handle: RawHandle, millis: u32) -> u32;
        fn TerminateProcess(handle: RawHandle, code: u32) -> i32;
        fn CreateJobObjectW(attrs: *const c_void, name: *const u16) -> RawHandle;
        fn SetInformationJobObject(job: RawHandle, class: u32, info: *const c_void, len: u32) -> i32;
        fn AssignProcessToJobObject(job: RawHandle, process: RawHandle) -> i32;
        fn TerminateJobObject(job: RawHandle, exit_code: u32) -> i32;
        fn LocalFree(memory: *mut c_void) -> *mut c_void;
    }

    #[link(name = "ntdll")]
    extern "system" {
        fn NtQueryInformationProcess(handle: RawHandle, class: u32, data: *mut c_void, len: u32, needed: *mut u32) -> i32;
    }

    #[link(name = "shell32")]
    extern "system" {
        fn CommandLineToArgvW(command: *const u16, argc: *mut i32) -> *mut *const u16;
    }

    #[link(name = "iphlpapi")]
    extern "system" {
        fn GetExtendedTcpTable(buffer: *mut c_void, size: *mut u32, ordered: i32, family: u32, class: u32, reserved: u32) -> u32;
        fn GetExtendedUdpTable(buffer: *mut c_void, size: *mut u32, ordered: i32, family: u32, class: u32, reserved: u32) -> u32;
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
    struct Identity {
        pid: u32,
        birth_time: u64,
    }

    struct PinnedProcess {
        identity: Identity,
        handle: OwnedHandle,
    }

    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
    pub(super) struct Record {
        root: Identity,
        exe: String,
        marker: (String, String),
        fixed_ports: Vec<u16>,
    }

    pub(super) struct TrackedProcess {
        root: PinnedProcess,
        record: Record,
        descendants: HashMap<u32, PinnedProcess>,
        job: Option<OwnedHandle>,
    }

    pub(super) fn assign_kill_job(pid: u32) -> Option<OwnedHandle> {
        unsafe {
            let raw_job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if raw_job.is_null() {
                return None;
            }
            let job = OwnedHandle::from_raw_handle(raw_job);
            let mut info: JobObjectExtendedLimitInformation = zeroed();
            info.basic_limit_information.limit_flags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            if SetInformationJobObject(
                job.as_raw_handle(),
                JOB_OBJECT_EXTENDED_LIMIT_INFORMATION,
                (&info as *const JobObjectExtendedLimitInformation).cast(),
                size_of::<JobObjectExtendedLimitInformation>() as u32,
            ) == 0
            {
                return None;
            }
            let raw_proc = OpenProcess(PROCESS_SET_QUOTA | PROCESS_TERMINATE, 0, pid);
            if raw_proc.is_null() {
                return None;
            }
            let proc_handle = OwnedHandle::from_raw_handle(raw_proc);
            if AssignProcessToJobObject(job.as_raw_handle(), proc_handle.as_raw_handle()) == 0 {
                return None;
            }
            Some(job)
        }
    }

    pub(super) fn terminate_kill_job(job: &OwnedHandle) {
        unsafe {
            let _ = TerminateJobObject(job.as_raw_handle(), 1);
        }
    }

    fn normalize(path: &str) -> String {
        let path = path.replace('/', "\\").to_lowercase();
        if let Some(unc) = path.strip_prefix(r"\\?\unc\") {
            return format!(r"\\{unc}");
        }
        path.trim_start_matches(r"\\?\").to_string()
    }

    fn path_name(path: &Path) -> String {
        normalize(&path.canonicalize().unwrap_or_else(|_| path.to_path_buf()).to_string_lossy())
    }

    fn open(pid: u32, access: u32) -> io::Result<PinnedProcess> {
        let raw = unsafe { OpenProcess(access, 0, pid) };
        if raw.is_null() {
            return Err(io::Error::last_os_error());
        }
        // OpenProcess transfers ownership, and the handle pins the PID until dropped.
        let handle = unsafe { OwnedHandle::from_raw_handle(raw) };
        let (mut born, mut exit, mut kernel, mut user) = unsafe { (zeroed(), zeroed(), zeroed(), zeroed()) };
        if unsafe { GetProcessTimes(raw, &mut born, &mut exit, &mut kernel, &mut user) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(PinnedProcess { identity: Identity { pid, birth_time: born.ticks() }, handle })
    }

    fn image(process: &PinnedProcess) -> io::Result<String> {
        let mut path = vec![0u16; 32768];
        let mut len = path.len() as u32;
        if unsafe { QueryFullProcessImageNameW(process.handle.as_raw_handle(), 0, path.as_mut_ptr(), &mut len) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(normalize(&String::from_utf16_lossy(&path[..len as usize])))
    }

    fn parent_pid(process: &PinnedProcess) -> Option<u32> {
        // PROCESS_BASIC_INFORMATION ends with UniqueProcessId and InheritedFromUniqueProcessId.
        let mut info = [0usize; 6];
        let status = unsafe {
            NtQueryInformationProcess(process.handle.as_raw_handle(), 0, info.as_mut_ptr().cast(),
                size_of::<[usize; 6]>() as u32, std::ptr::null_mut())
        };
        (status == 0).then_some(info[5] as u32)
    }

    fn command_line(process: &PinnedProcess) -> io::Result<Vec<String>> {
        const PROCESS_COMMAND_LINE: u32 = 60;
        const ACCESS_DENIED: i32 = 0xc000_0022u32 as i32;
        let raw = process.handle.as_raw_handle();
        let mut needed = 0u32;
        unsafe { NtQueryInformationProcess(raw, PROCESS_COMMAND_LINE, std::ptr::null_mut(), 0, &mut needed) };
        let mut data = vec![0usize; (needed as usize).div_ceil(size_of::<usize>()).max(32)];
        let size = (data.len() * size_of::<usize>()) as u32;
        let status = unsafe {
            NtQueryInformationProcess(raw, PROCESS_COMMAND_LINE, data.as_mut_ptr().cast(), size, &mut needed)
        };
        if status == ACCESS_DENIED {
            return Err(io::Error::from_raw_os_error(5));
        }
        if status < 0 {
            return Err(io::Error::other(format!("读取进程命令行失败 ({status:#x})")));
        }
        // The returned UNICODE_STRING points inside the aligned output buffer.
        let line = unsafe { &*data.as_ptr().cast::<UnicodeString>() };
        let offset = (line.buffer as usize).checked_sub(data.as_ptr() as usize);
        let len = usize::from(line.length);
        if len % 2 != 0 || !offset.is_some_and(|start| {
            start % 2 == 0 && start <= size as usize && len <= size as usize - start
        }) {
            return Err(io::Error::other("进程命令行长度无效"));
        }
        let mut command = unsafe { std::slice::from_raw_parts(line.buffer, len / 2) }.to_vec();
        command.push(0);
        let mut count = 0;
        let argv = unsafe { CommandLineToArgvW(command.as_ptr(), &mut count) };
        if argv.is_null() {
            return Err(io::Error::last_os_error());
        }
        let mut args = Vec::with_capacity(count as usize);
        for index in 0..count as usize {
            let arg = unsafe { *argv.add(index) };
            let mut len = 0;
            while unsafe { *arg.add(len) } != 0 {
                len += 1;
            }
            args.push(String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(arg, len) }));
        }
        unsafe { LocalFree(argv.cast()) };
        Ok(args)
    }

    fn is_worker_service_args(args: &[String]) -> bool {
        args.iter().any(|arg| arg == "--worker-service")
    }

    fn is_client_easytier_args(args: &[String]) -> bool {
        args.windows(2).any(|pair| {
            pair[0] == "--instance-name"
                && pair[1]
                    .strip_prefix("homelook-client-")
                    .is_some_and(|rest| {
                        !rest.is_empty()
                            && rest
                                .bytes()
                                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
                    })
        })
    }

    fn marker_matches(args: &[String], marker: &(String, String)) -> bool {
        args.windows(2).any(|pair| {
            pair[0] == marker.0 && if marker.0 == "--config" {
                normalize(&pair[1]) == marker.1
            } else {
                pair[1] == marker.1
            }
        })
    }

    fn snapshot() -> io::Result<(Vec<ProcessEntry>, u64)> {
        let handle = unsafe { CreateToolhelp32Snapshot(2, 0) };
        if handle as isize == -1 {
            return Err(io::Error::last_os_error());
        }
        let snapshot = unsafe { OwnedHandle::from_raw_handle(handle) };
        let mut entry: ProcessEntry = unsafe { zeroed() };
        entry.size = size_of::<ProcessEntry>() as u32;
        if unsafe { Process32FirstW(snapshot.as_raw_handle(), &mut entry) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut entries = Vec::new();
        loop {
            let mut next: ProcessEntry = unsafe { zeroed() };
            next.size = size_of::<ProcessEntry>() as u32;
            entries.push(entry);
            if unsafe { Process32NextW(snapshot.as_raw_handle(), &mut next) } == 0 {
                break;
            }
            entry = next;
        }
        let mut captured = unsafe { zeroed::<FileTime>() };
        unsafe { GetSystemTimeAsFileTime(&mut captured) };
        Ok((entries, captured.ticks()))
    }

    fn exe_name(entry: &ProcessEntry) -> String {
        let end = entry.exe.iter().position(|&c| c == 0).unwrap_or(entry.exe.len());
        String::from_utf16_lossy(&entry.exe[..end]).to_lowercase()
    }

    pub(super) fn track(pid: u32, exe: &Path, flag: &str, value: &str, fixed_ports: Vec<u16>) -> io::Result<TrackedProcess> {
        let root = open(pid, QUERY | SYNCHRONIZE)?;
        let marker = (flag.to_string(), if flag == "--config" { normalize(value) } else { value.to_string() });
        let record = Record { root: root.identity, exe: path_name(exe), marker, fixed_ports };
        let job = assign_kill_job(pid);
        Ok(TrackedProcess { root, record, descendants: HashMap::new(), job })
    }

    impl TrackedProcess {
        pub(super) fn record(&self) -> Record {
            self.record.clone()
        }

        pub(super) fn refresh(&mut self) -> io::Result<()> {
            let root_exited = exited(&self.root, 0)?;
            descendants(self, root_exited)
        }
    }

    fn descendants(process: &mut TrackedProcess, root_exited: bool) -> io::Result<()> {
        let (entries, captured) = snapshot()?;
        let root = process.root.identity;
        let expected_name = process.record.exe.rsplit('\\').next().unwrap_or_default();
        loop {
            let previous = process.descendants.len();
            for entry in &entries {
                if entry.pid == root.pid || process.descendants.contains_key(&entry.pid) {
                    continue;
                }
                let parent_born = if entry.parent == root.pid {
                    Some(root.birth_time)
                } else {
                    process.descendants.get(&entry.parent).map(|p| p.identity.birth_time)
                };
                let name = exe_name(entry);
                let marker_candidate = root_exited && name == expected_name;
                if parent_born.is_none() && !marker_candidate {
                    continue;
                }
                let Ok(child) = open(entry.pid, QUERY | SYNCHRONIZE) else {
                    continue;
                };
                let born = child.identity.birth_time;
                if !(root.birth_time..=captured).contains(&born) {
                    continue;
                }
                let is_moonlight = name == "moonlightweb.exe";
                let args = if is_moonlight || marker_candidate {
                    command_line(&child).ok()
                } else {
                    None
                };
                if is_moonlight && args.as_deref().is_some_and(is_worker_service_args) {
                    continue;
                }
                let linked = parent_born.is_some_and(|parent| born >= parent)
                    && parent_pid(&child) == Some(entry.parent);
                let marked = marker_candidate
                    && image(&child).is_ok_and(|exe| exe == process.record.exe)
                    && args.is_some_and(|args| marker_matches(&args, &process.record.marker));
                if linked || marked {
                    process.descendants.insert(entry.pid, child);
                }
            }
            if previous == process.descendants.len() {
                return Ok(());
            }
        }
    }

    fn exited(process: &PinnedProcess, millis: u32) -> io::Result<bool> {
        match unsafe { WaitForSingleObject(process.handle.as_raw_handle(), millis) } {
            0 => Ok(true),
            258 => Ok(false),
            _ => Err(io::Error::last_os_error()),
        }
    }

    fn terminate(process: &PinnedProcess, deadline: Instant) -> io::Result<()> {
        if exited(process, 0)? {
            return Ok(());
        }
        let result = open(process.identity.pid, TERMINATE | QUERY | SYNCHRONIZE).and_then(|kill| {
            if kill.identity != process.identity {
                return Err(io::Error::other("进程身份已变化"));
            }
            if unsafe { TerminateProcess(kill.handle.as_raw_handle(), 1) } == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
        let remaining = deadline.saturating_duration_since(Instant::now()).as_millis() as u32;
        if exited(process, remaining)? {
            return Ok(());
        }
        result?;
        Err(io::Error::new(io::ErrorKind::TimedOut, format!("进程 {} 未退出", process.identity.pid)))
    }

    pub(super) fn taskkill(pid: u32, duration: Duration) -> io::Result<std::process::ExitStatus> {
        use std::os::windows::process::CommandExt;
        let exe = std::env::var_os("SystemRoot")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\Windows"))
            .join("System32").join("taskkill.exe");
        let mut kill = std::process::Command::new(exe)
            .creation_flags(0x0800_0000)
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()?;
        let deadline = Instant::now() + duration;
        loop {
            if let Some(status) = kill.try_wait()? {
                return Ok(status);
            }
            if Instant::now() >= deadline {
                kill.kill()?;
                kill.wait()?;
                return Err(io::Error::new(io::ErrorKind::TimedOut, "taskkill 超时"));
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    pub(super) fn kill_verified(process: &mut TrackedProcess, duration: Duration) -> io::Result<()> {
        let deadline = Instant::now() + duration;
        process.refresh()?;
        if let Some(job) = process.job.take() {
            unsafe {
                let _ = TerminateJobObject(job.as_raw_handle(), 1);
            }
        }
        let root_result = if exited(&process.root, 0)? {
            Ok(())
        } else {
            let result = taskkill(process.root.identity.pid, duration / 2);
            if exited(&process.root, 0)? {
                Ok(())
            } else {
                // The root is still pinned. Fall back to its verified native handle.
                terminate(&process.root, deadline).and_then(|()| match result {
                    Ok(status) if status.success() => Ok(()),
                    Ok(status) => Err(io::Error::other(format!("taskkill 未完成进程树清理 ({status})"))),
                    Err(error) => Err(error),
                })
            }
        };
        process.refresh()?;
        let mut workers = Ok(());
        for child in process.descendants.values() {
            if let Err(error) = terminate(child, deadline) {
                workers = Err(error);
            }
        }
        root_result.and(workers)
    }

    fn port_owners(ports: &[u16]) -> io::Result<HashSet<u32>> {
        let mut owners = HashSet::new();
        if ports.is_empty() {
            return Ok(owners);
        }
        for (family, tcp, width, port_at, pid_at, state_at) in [
            (2, true, 6, 2, 5, Some(0)),
            (23, true, 14, 5, 13, Some(12)),
            (2, false, 3, 1, 2, None),
            (23, false, 7, 5, 6, None),
        ] {
            if !tcp && !ports.contains(&EASYTIER_LISTEN_PORT) {
                continue;
            }
            let mut size = 0u32;
            let query = |buf, size| unsafe {
                if tcp {
                    GetExtendedTcpTable(buf, size, 0, family, 3, 0)
                } else {
                    GetExtendedUdpTable(buf, size, 0, family, 1, 0)
                }
            };
            query(std::ptr::null_mut(), &mut size);
            let mut retries = 0;
            loop {
                let mut data = vec![0u32; (size as usize).div_ceil(4).max(1)];
                match query(data.as_mut_ptr().cast(), &mut size) {
                    0 => {
                        const MIB_TCP_STATE_LISTEN: u32 = 2;
                        for row in data[1..].chunks_exact(width).take(data[0] as usize) {
                            if state_at.is_some_and(|state| row[state] != MIB_TCP_STATE_LISTEN) {
                                continue;
                            }
                            let port = u16::from_be(row[port_at] as u16);
                            if ports.contains(&port) && (tcp || port == EASYTIER_LISTEN_PORT) {
                                owners.insert(row[pid_at]);
                            }
                        }
                        break;
                    }
                    122 if retries < 3 => retries += 1,
                    // IPv6 tables are optional on systems with IPv6 disabled.
                    50 | 87 if family == 23 => break,
                    code => return Err(io::Error::from_raw_os_error(code as i32)),
                }
            }
        }
        Ok(owners)
    }

    fn terminate_verified_pid(
        pid: u32,
        expected_exe: &str,
        marker: &(String, String),
        expected_identity: Option<Identity>,
        owns_port: bool,
    ) -> io::Result<()> {
        let root = match open(pid, QUERY | SYNCHRONIZE) {
            Ok(root) => root,
            Err(error) if error.raw_os_error() == Some(87) => return Ok(()),
            Err(error) if error.kind() == io::ErrorKind::PermissionDenied && !owns_port => return Ok(()),
            Err(error) => return Err(error),
        };
        if expected_identity.is_some_and(|expected| expected != root.identity) || exited(&root, 0)? {
            return Ok(());
        }
        let verified = (|| -> io::Result<bool> {
            if image(&root)? != expected_exe {
                return Ok(false);
            }
            let args = command_line(&root)?;
            if expected_exe.rsplit('\\').next() == Some("moonlightweb.exe")
                && is_worker_service_args(&args)
            {
                return Ok(false);
            }
            Ok(marker_matches(&args, marker))
        })();
        match verified {
            Ok(true) => {}
            Ok(false) => return Ok(()),
            Err(_) if exited(&root, 0)? => return Ok(()),
            Err(error) if error.kind() == io::ErrorKind::PermissionDenied && !owns_port => return Ok(()),
            Err(error) => return Err(error),
        }
        let record = Record {
            root: root.identity,
            exe: expected_exe.to_string(),
            marker: marker.clone(),
            fixed_ports: Vec::new(),
        };
        kill_verified(&mut TrackedProcess { root, record, descendants: HashMap::new(), job: None }, STOP_TIMEOUT)
    }

    #[derive(Clone)]
    #[cfg_attr(test, derive(Default))]
    pub(super) struct Recovery {
        records: PathBuf,
        moonlight: Option<String>,
        easytier: Option<String>,
        config_marker: (String, String),
        easytier_marker: (String, String),
    }

    impl Recovery {
        pub(super) fn new(app: &AppHandle, base: &Path, device_id: &str) -> Self {
            let moonlight_config = base.join("moonlightweb").join("settings.json");
            Self {
                records: base.join("host.pids"),
                moonlight: find_moonlightweb(app).as_deref().map(path_name),
                easytier: find_easytier_core(app).as_deref().map(path_name),
                config_marker: ("--config".into(), normalize(&moonlight_config.to_string_lossy())),
                easytier_marker: ("--instance-name".into(), format!("homelook-host-{device_id}")),
            }
        }

        pub(super) fn save(&self, records: &[Record]) -> io::Result<()> {
            if records.is_empty() {
                return match fs::remove_file(&self.records) {
                    Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
                    result => result,
                };
            }
            let temp = self.records.with_extension("pids.tmp");
            fs::write(&temp, serde_json::to_vec(records)?)?;
            fs::rename(temp, &self.records)
        }

        fn read(&self) -> io::Result<Vec<Record>> {
            match fs::read(&self.records) {
                Ok(raw) => match serde_json::from_slice(&raw) {
                    Ok(records) => Ok(records),
                    Err(_) => {
                        self.save(&[])?;
                        Ok(Vec::new())
                    }
                },
                Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
                Err(error) => Err(error),
            }
        }

        fn recover_moonlight_ports(&self, exe: &str) -> io::Result<()> {
            let owners = port_owners(&MOONLIGHT_PORTS)?;
            let (entries, _) = snapshot()?;
            let name = exe.rsplit('\\').next().unwrap_or_default();
            for entry in entries {
                if owners.contains(&entry.pid) && exe_name(&entry) == name {
                    terminate_verified_pid(entry.pid, exe, &self.config_marker, None, true)?;
                }
            }
            Ok(())
        }

        pub(super) fn recover_client_orphans(&self) -> io::Result<()> {
            let Some(exe) = self.easytier.as_deref() else {
                return Ok(());
            };
            let (entries, _) = snapshot()?;
            let name = exe.rsplit('\\').next().unwrap_or_default();
            for entry in entries.into_iter().filter(|entry| exe_name(entry) == name) {
                let root = match open(entry.pid, QUERY | SYNCHRONIZE) {
                    Ok(root) => root,
                    Err(error) if error.raw_os_error() == Some(87) => continue,
                    Err(error) if error.kind() == io::ErrorKind::PermissionDenied => continue,
                    Err(error) => return Err(error),
                };
                if exited(&root, 0)? {
                    continue;
                }
                let matched = image(&root).is_ok_and(|img| img == exe)
                    && command_line(&root).is_ok_and(|args| is_client_easytier_args(&args));
                if !matched {
                    continue;
                }
                let record = Record {
                    root: root.identity,
                    exe: exe.to_string(),
                    marker: ("--instance-name".into(), "homelook-client-".into()),
                    fixed_ports: Vec::new(),
                };
                kill_verified(
                    &mut TrackedProcess { root, record, descendants: HashMap::new(), job: None },
                    STOP_TIMEOUT,
                )?;
            }
            Ok(())
        }

        pub(super) fn recover(&self, moonlight: bool, easytier: bool) -> io::Result<()> {
            let records = self.read()?;
            if !records.is_empty() {
                let moonlight_owners = if moonlight && self.moonlight.is_some() {
                    port_owners(&MOONLIGHT_PORTS)?
                } else {
                    HashSet::new()
                };
                let (entries, _) = snapshot()?;
                for record in records {
                    let moonlight_match = moonlight && record.marker == self.config_marker
                        && Some(record.exe.as_str()) == self.moonlight.as_deref();
                    let easytier_match = easytier && record.marker == self.easytier_marker
                        && Some(record.exe.as_str()) == self.easytier.as_deref();
                    if !moonlight_match && !easytier_match {
                        continue;
                    }
                    let name = record.exe.rsplit('\\').next().unwrap_or_default();
                    if entries.iter().any(|entry| entry.pid == record.root.pid && exe_name(entry) == name) {
                        let owns_port = moonlight_match && moonlight_owners.contains(&record.root.pid);
                        terminate_verified_pid(record.root.pid, &record.exe, &record.marker, Some(record.root), owns_port)?;
                    }
                }
            }
            if let Some(exe) = self.moonlight.as_deref().filter(|_| moonlight) {
                self.recover_moonlight_ports(exe)?;
            }
            if let Some(exe) = self.easytier.as_deref().filter(|_| easytier) {
                let (entries, _) = snapshot()?;
                let name = exe.rsplit('\\').next().unwrap_or_default();
                let legacy_marker = ("--instance-name".into(), "homelook-host".into());
                for entry in entries.iter().filter(|entry| exe_name(entry) == name) {
                    for marker in [&self.easytier_marker, &legacy_marker] {
                        terminate_verified_pid(entry.pid, exe, marker, None, false)?;
                    }
                }
            }
            Ok(())
        }
    }

    #[test]
    fn test_is_worker_service_args() {
        let worker = ["MoonlightWeb.exe", "--worker-service"].map(String::from);
        let headless = ["MoonlightWeb.exe", "--autostart", "--config", "settings.json"]
            .map(String::from);
        assert!(is_worker_service_args(&worker));
        assert!(!is_worker_service_args(&headless));
        let client = ["easytier-core.exe", "--instance-name", "homelook-client-123456789"].map(String::from);
        let host = ["easytier-core.exe", "--instance-name", "homelook-host-123456789"].map(String::from);
        assert!(is_client_easytier_args(&client));
        assert!(!is_client_easytier_args(&host));
    }
}

#[cfg(windows)]
pub(crate) fn assign_windows_kill_job(pid: u32) -> Option<std::os::windows::io::OwnedHandle> {
    windows_process::assign_kill_job(pid)
}

#[cfg(windows)]
pub(crate) fn terminate_windows_kill_job(job: &std::os::windows::io::OwnedHandle) {
    windows_process::terminate_kill_job(job);
}

#[cfg(unix)]
pub(crate) mod unix_signal {
    use std::io;

    pub(crate) const SIGTERM: i32 = 15;
    pub(crate) const SIGKILL: i32 = 9;

    extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
        fn getpgrp() -> i32;
    }

    pub(crate) fn kill_pgid(pgid: u32, sig: i32) -> io::Result<()> {
        let Ok(pgid) = i32::try_from(pgid) else {
            return Ok(());
        };
        if pgid <= 1 || pgid == unsafe { getpgrp() } {
            return Ok(());
        }
        let rc = unsafe { kill(-pgid, sig) };
        if rc == 0 {
            return Ok(());
        }
        let err = io::Error::last_os_error();
        // ESRCH is 3 on macOS and Linux.
        if err.raw_os_error() == Some(3) {
            return Ok(());
        }
        Err(err)
    }
}

#[cfg(any(unix, test))]
mod unix_orphan {
    use serde::{Deserialize, Serialize};
    use std::collections::HashSet;

    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
    pub(super) struct PidRecord {
        pub pid: u32,
        pub pgid: u32,
        pub role: String,
        pub marker: String,
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    pub(super) struct PsEntry {
        pub pid: u32,
        pub pgid: u32,
        pub command: String,
    }

    pub(super) fn parse_ps_output(stdout: &str) -> Vec<PsEntry> {
        let mut entries = Vec::new();
        for line in stdout.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Some((pid_str, rest)) = trimmed.split_once(char::is_whitespace) else {
                continue;
            };
            let rest = rest.trim_start();
            let Some((pgid_str, cmd)) = rest.split_once(char::is_whitespace) else {
                continue;
            };
            let cmd = cmd.trim();
            if cmd.is_empty() {
                continue;
            }
            if let (Ok(pid), Ok(pgid)) = (pid_str.parse::<u32>(), pgid_str.parse::<u32>()) {
                entries.push(PsEntry { pid, pgid, command: cmd.to_string() });
            }
        }
        entries
    }

    fn command_exe_basename(command: &str) -> &str {
        let head = command.split(" --").next().unwrap_or(command).trim();
        let path_part = head.rsplit('/').next().unwrap_or(head);
        path_part.split_whitespace().next().unwrap_or(path_part)
    }

    fn has_exact_flag(command: &str, flag: &str) -> bool {
        let needle = format!(" {flag}");
        let mut rest = command;
        while let Some(pos) = rest.find(&needle) {
            let after = &rest[pos + needle.len()..];
            if after.is_empty() || after.starts_with(' ') {
                return true;
            }
            rest = &rest[pos + 1..];
        }
        false
    }

    fn has_flag_value(command: &str, flag: &str, value: &str) -> bool {
        if value.is_empty() {
            return false;
        }
        let needle = format!(" {flag} {value}");
        let mut rest = command;
        while let Some(pos) = rest.find(&needle) {
            let after = &rest[pos + needle.len()..];
            if after.is_empty() || after.starts_with(' ') {
                return true;
            }
            rest = &rest[pos + 1..];
        }
        false
    }

    fn has_flag_prefix(command: &str, flag: &str, prefix: &str) -> bool {
        let needle = format!(" {flag} {prefix}");
        let mut rest = command;
        while let Some(pos) = rest.find(&needle) {
            let after = &rest[pos + needle.len()..];
            let suffix = after.split(' ').next().unwrap_or("");
            if !suffix.is_empty()
                && suffix
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
            {
                return true;
            }
            rest = &rest[pos + 1..];
        }
        false
    }

    fn is_moonlight_group_member(command: &str) -> bool {
        if has_exact_flag(command, "--worker-service") {
            return false;
        }
        let head = command.split(" --").next().unwrap_or(command).to_ascii_lowercase();
        let basename = head.rsplit('/').next().unwrap_or(&head);
        basename.starts_with("streamworker") || basename.starts_with("moonlightweb")
    }

    pub(super) fn matches_owned_process(
        command: &str,
        mw_cfg: &str,
        host_instance: &str,
        moonlight: bool,
        easytier_host: bool,
        easytier_client: bool,
    ) -> bool {
        let exe = command_exe_basename(command).to_ascii_lowercase();
        if moonlight && exe == "moonlightweb" {
            return !has_exact_flag(command, "--worker-service")
                && has_flag_value(command, "--config", mw_cfg);
        }
        if exe == "easytier-core" {
            if easytier_host
                && (has_flag_value(command, "--instance-name", host_instance)
                    || has_flag_value(command, "--instance-name", "homelook-host"))
            {
                return true;
            }
            if easytier_client && has_flag_prefix(command, "--instance-name", "homelook-client-") {
                return true;
            }
        }
        false
    }

    pub(super) fn select_target_pgids(
        entries: &[PsEntry],
        records: &[PidRecord],
        self_pid: u32,
        mw_cfg: &str,
        host_instance: &str,
        moonlight: bool,
        easytier_host: bool,
        easytier_client: bool,
    ) -> Vec<u32> {
        let self_pgid = entries.iter().find(|e| e.pid == self_pid).map(|e| e.pgid);
        let mut seen = HashSet::new();
        let mut targets = Vec::new();
        for entry in entries {
            if entry.pid == self_pid || entry.pgid <= 1 || Some(entry.pgid) == self_pgid {
                continue;
            }
            let direct = matches_owned_process(
                &entry.command,
                mw_cfg,
                host_instance,
                moonlight,
                easytier_host,
                easytier_client,
            );
            let group_descendant = moonlight
                && records.iter().any(|rec| {
                    rec.role == "moonlight"
                        && rec.marker == mw_cfg
                        && rec.pid > 1
                        && rec.pgid > 1
                        && (rec.pgid == entry.pgid || rec.pid == entry.pid)
                        && is_moonlight_group_member(&entry.command)
                });
            if (direct || group_descendant) && seen.insert(entry.pgid) {
                targets.push(entry.pgid);
            }
        }
        targets
    }
}

#[cfg(unix)]
mod unix_process {
    use super::unix_orphan::{parse_ps_output, select_target_pgids, PidRecord, PsEntry};
    use super::unix_signal::{kill_pgid, SIGKILL, SIGTERM};
    use std::fs;
    use std::io;
    use std::path::{Path, PathBuf};
    use std::time::{Duration, Instant};

    #[derive(Clone)]
    #[cfg_attr(test, derive(Default))]
    pub(super) struct Recovery {
        records: PathBuf,
        mw_cfg: String,
        host_instance: String,
    }

    impl Recovery {
        pub(super) fn new(base: &Path, device_id: &str) -> Self {
            let moonlight_config = base.join("moonlightweb").join("settings.json");
            Self {
                records: base.join("host.pids"),
                mw_cfg: moonlight_config.to_string_lossy().into_owned(),
                host_instance: format!("homelook-host-{device_id}"),
            }
        }

        pub(super) fn save(&self, records: &[PidRecord]) -> io::Result<()> {
            if records.is_empty() {
                return match fs::remove_file(&self.records) {
                    Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
                    result => result,
                };
            }
            let temp = self.records.with_extension("pids.tmp");
            fs::write(&temp, serde_json::to_vec(records)?)?;
            fs::rename(temp, &self.records)
        }

        fn read(&self) -> io::Result<Vec<PidRecord>> {
            match fs::read(&self.records) {
                Ok(raw) => match serde_json::from_slice(&raw) {
                    Ok(records) => Ok(records),
                    Err(_) => {
                        self.save(&[])?;
                        Ok(Vec::new())
                    }
                },
                Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
                Err(error) => Err(error),
            }
        }

        fn snapshot() -> io::Result<Vec<PsEntry>> {
            let output = std::process::Command::new("ps")
                .args(["-axww", "-o", "pid=,pgid=,command="])
                .output()?;
            if !output.status.success() {
                return Err(io::Error::other(format!("ps 执行失败 ({})", output.status)));
            }
            Ok(parse_ps_output(&String::from_utf8_lossy(&output.stdout)))
        }

        pub(super) fn recover(
            &self,
            moonlight: bool,
            easytier_host: bool,
            easytier_client: bool,
        ) -> io::Result<()> {
            let records = self.read()?;
            let self_pid = std::process::id();
            let find_targets = || -> io::Result<Vec<u32>> {
                let entries = Self::snapshot()?;
                Ok(select_target_pgids(
                    &entries,
                    &records,
                    self_pid,
                    &self.mw_cfg,
                    &self.host_instance,
                    moonlight,
                    easytier_host,
                    easytier_client,
                ))
            };
            let targets = find_targets()?;
            if targets.is_empty() {
                if moonlight && easytier_host {
                    self.save(&[])?;
                }
                return Ok(());
            }
            for &pgid in &targets {
                let _ = kill_pgid(pgid, SIGTERM);
            }
            let grace_deadline = Instant::now() + Duration::from_millis(1500);
            while Instant::now() < grace_deadline {
                if find_targets()?.is_empty() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            // Always follow up with SIGKILL to each process group so lingering workers cannot survive.
            for &pgid in &targets {
                let _ = kill_pgid(pgid, SIGKILL);
            }
            let kill_deadline = Instant::now() + Duration::from_millis(1500);
            loop {
                if find_targets()?.is_empty() {
                    if moonlight && easytier_host {
                        self.save(&[])?;
                    }
                    return Ok(());
                }
                if Instant::now() >= kill_deadline {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "仍有残留的 HomeLook 子进程未退出",
                    ));
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct EasyTierPorts {
    rpc: u16,
    v4: u16,
    v6: Option<u16>,
}

impl EasyTierPorts {
    #[cfg(windows)]
    fn fixed(self) -> Vec<u16> {
        let mut fixed = Vec::new();
        if self.rpc == HOST_RPC_PORT {
            fixed.push(HOST_RPC_PORT);
        }
        if self.v4 == EASYTIER_LISTEN_PORT || self.v6 == Some(EASYTIER_LISTEN_PORT) {
            fixed.push(EASYTIER_LISTEN_PORT);
        }
        fixed
    }
}

fn ipv6_unavailable(error: &io::Error) -> bool {
    matches!(error.kind(), io::ErrorKind::AddrNotAvailable | io::ErrorKind::Unsupported)
        || matches!(error.raw_os_error(), Some(43 | 47 | 93 | 97 | 10043 | 10047))
}

fn retry_port_bind(error: &io::Error) -> bool {
    matches!(error.kind(), io::ErrorKind::AddrInUse | io::ErrorKind::PermissionDenied)
}

fn tcp_port_released(port: u16) -> bool {
    let v4_free = StdListener::bind(("0.0.0.0", port)).is_ok();
    if !v4_free {
        return false;
    }
    match StdListener::bind(("::", port)) {
        Ok(_) => true,
        Err(error) => ipv6_unavailable(&error),
    }
}

async fn wait_for_ports(probe: impl Fn() -> bool) -> Result<(), String> {
    let start = Instant::now();
    while !probe() {
        if start.elapsed() >= STOP_TIMEOUT {
            return Err("子进程端口未释放".into());
        }
        sleep(Duration::from_millis(100)).await;
    }
    Ok(())
}

async fn wait_for_fixed_easytier_ports(ports: EasyTierPorts) -> Result<(), String> {
    wait_for_ports(|| {
        let rpc_free = ports.rpc != HOST_RPC_PORT || StdListener::bind(("127.0.0.1", ports.rpc)).is_ok();
        let v4_free = ports.v4 != EASYTIER_LISTEN_PORT
            || (StdListener::bind(("0.0.0.0", ports.v4)).is_ok() && UdpSocket::bind(("0.0.0.0", ports.v4)).is_ok());
        let v6_free = ports.v6 != Some(EASYTIER_LISTEN_PORT)
            || (StdListener::bind(("::", EASYTIER_LISTEN_PORT)).is_ok()
                && UdpSocket::bind(("::", EASYTIER_LISTEN_PORT)).is_ok());
        rpc_free && v4_free && v6_free
    }).await
}

fn pick_listen_port(addr: &str, preferred: u16) -> io::Result<(StdListener, UdpSocket)> {
    for candidate in std::iter::once(preferred).chain(std::iter::repeat_n(0, 12)) {
        let listener = match StdListener::bind((addr, candidate)) {
            Ok(listener) => listener,
            Err(error) if retry_port_bind(&error) => continue,
            Err(error) => return Err(error),
        };
        let port = listener.local_addr()?.port();
        if matches!(port, HOST_RPC_PORT | HANDSHAKE_PORT) {
            continue;
        }
        match UdpSocket::bind((addr, port)) {
            Ok(socket) => return Ok((listener, socket)),
            Err(error) if retry_port_bind(&error) => continue,
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::new(io::ErrorKind::AddrInUse, "没有可用的 EasyTier 监听端口"))
}

fn pick_dual_stack_listen_ports() -> io::Result<EasyTierPorts> {
    let (v4, _udp4) = pick_listen_port("0.0.0.0", EASYTIER_LISTEN_PORT)?;
    let v6_pair = match pick_listen_port("::", EASYTIER_LISTEN_PORT) {
        Ok(pair) => Some(pair),
        Err(error) if ipv6_unavailable(&error) || retry_port_bind(&error) => None,
        Err(error) => return Err(error),
    };
    let v6 = v6_pair.as_ref().map(|(tcp, _)| tcp.local_addr().map(|addr| addr.port())).transpose()?;
    let rpc = match StdListener::bind(("127.0.0.1", HOST_RPC_PORT)) {
        Err(error) if retry_port_bind(&error) => StdListener::bind(("127.0.0.1", 0))?,
        result => result?,
    };
    Ok(EasyTierPorts { rpc: rpc.local_addr()?.port(), v4: v4.local_addr()?.port(), v6 })
}

struct ManagedChild {
    #[cfg(windows)]
    record: Option<windows_process::Record>,
    #[cfg(unix)]
    unix_record: Option<unix_orphan::PidRecord>,
    child: Mutex<HostChild>,
}

struct HostChild {
    process: Child,
    #[cfg(windows)]
    tree: Option<Arc<std::sync::Mutex<windows_process::TrackedProcess>>>,
    #[cfg(unix)]
    pgid: Option<u32>,
}

impl ManagedChild {
    fn new(process: Child, exe: &Path, flag: &str, marker: &str, ports: Vec<u16>) -> Arc<Self> {
        #[cfg(windows)]
        let tracked = process.id().and_then(|pid| {
            windows_process::track(pid, exe, flag, marker, ports).map_err(|error| {
                eprintln!("记录子进程身份失败 ({pid}): {error}");
            }).ok()
        });
        #[cfg(unix)]
        let pgid = process.id();
        #[cfg(unix)]
        let unix_record = pgid.map(|pid| unix_orphan::PidRecord {
            pid,
            pgid: pid,
            role: if flag == "--config" { "moonlight" } else { "easytier" }.to_string(),
            marker: marker.to_string(),
        });
        #[cfg(not(windows))]
        let _ = (exe, ports);
        #[cfg(not(any(windows, unix)))]
        let _ = (flag, marker);
        Arc::new(Self {
            #[cfg(windows)]
            record: tracked.as_ref().map(windows_process::TrackedProcess::record),
            #[cfg(unix)]
            unix_record,
            child: Mutex::new(HostChild {
                process,
                #[cfg(windows)]
                tree: tracked.map(|tree| Arc::new(std::sync::Mutex::new(tree))),
                #[cfg(unix)]
                pgid,
            }),
        })
    }
}

impl HostChild {
    fn running(&mut self) -> io::Result<bool> {
        self.process.try_wait().map(|status| status.is_none())
    }

    async fn kill_and_wait(&mut self) -> Result<(), String> {
        let running = self.running().map_err(|e| e.to_string())?;
        #[cfg(windows)]
        {
            if let Some(tree) = self.tree.clone() {
                tokio::task::spawn_blocking(move || {
                    let mut tree = tree.lock().map_err(|e| e.to_string())?;
                    windows_process::kill_verified(&mut tree, STOP_TIMEOUT).map_err(|e| e.to_string())
                }).await.map_err(|e| e.to_string())??;
            } else if running {
                if let Some(pid) = self.process.id() {
                    let kill = tokio::task::spawn_blocking(move || windows_process::taskkill(pid, STOP_TIMEOUT / 2))
                        .await.map_err(|e| e.to_string())?;
                    if self.running().map_err(|e| e.to_string())? {
                        let status = kill.map_err(|e| e.to_string())?;
                        if !status.success() {
                            return Err(format!("taskkill 未完成进程树清理 ({status})"));
                        }
                    }
                }
            }
        }
        #[cfg(unix)]
        let mut reaped = false;
        #[cfg(unix)]
        if let Some(pgid) = self.pgid {
            if running {
                let _ = unix_signal::kill_pgid(pgid, unix_signal::SIGTERM);
                if matches!(timeout(Duration::from_millis(1500), self.process.wait()).await, Ok(Ok(_))) {
                    reaped = true;
                }
            }
            // Always follow up with SIGKILL to the process group even if the leader exited,
            // so any lingering StreamWorker or helper in the group cannot survive.
            let _ = unix_signal::kill_pgid(pgid, unix_signal::SIGKILL);
        }
        #[cfg(unix)]
        if reaped {
            return Ok(());
        }
        if running && self.running().map_err(|e| e.to_string())? {
            self.process.start_kill().map_err(|e| e.to_string())?;
        }
        timeout(STOP_TIMEOUT, self.process.wait()).await
            .map_err(|_| "等待子进程退出超时".to_string())?
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    fn stop_sync(&mut self) -> io::Result<()> {
        let running = self.running()?;
        #[cfg(windows)]
        {
            if let Some(tree) = &self.tree {
                let mut tree = tree.try_lock().map_err(|e| io::Error::other(e.to_string()))?;
                windows_process::kill_verified(&mut tree, Duration::from_millis(800))?;
            } else if running {
                if let Some(pid) = self.process.id() {
                    let result = windows_process::taskkill(pid, Duration::from_millis(400));
                    if self.running()? && !result?.success() {
                        return Err(io::Error::other("taskkill 未完成进程树清理"));
                    }
                }
            }
        }
        #[cfg(unix)]
        if let Some(pgid) = self.pgid {
            if running {
                let _ = unix_signal::kill_pgid(pgid, unix_signal::SIGTERM);
                let grace = Instant::now() + Duration::from_millis(250);
                while self.running()? && Instant::now() < grace {
                    std::thread::sleep(Duration::from_millis(20));
                }
            }
            let _ = unix_signal::kill_pgid(pgid, unix_signal::SIGKILL);
        }
        if running && self.running()? {
            self.process.start_kill()?;
        }
        let deadline = Instant::now() + Duration::from_millis(600);
        while self.running()? {
            if Instant::now() >= deadline {
                return Err(io::Error::new(io::ErrorKind::TimedOut, "等待子进程退出超时"));
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        Ok(())
    }
}

#[cfg(windows)]
fn save_process_records(mgr: &HostManager) -> Result<(), String> {
    let records: Vec<_> = [&mgr.moonlight_child, &mgr.easytier_child]
        .into_iter().flatten()
        .filter_map(|child| child.record.clone())
        .collect();
    mgr.recovery.save(&records).map_err(|e| format!("保存 host.pids 失败: {e}"))
}

#[cfg(unix)]
fn save_process_records(mgr: &HostManager) -> Result<(), String> {
    let records: Vec<_> = [&mgr.moonlight_child, &mgr.easytier_child]
        .into_iter().flatten()
        .filter_map(|child| child.unix_record.clone())
        .collect();
    mgr.unix_recovery.save(&records).map_err(|e| format!("保存 host.pids 失败: {e}"))
}

async fn child_running(child: &Option<Arc<ManagedChild>>) -> bool {
    let Some(child) = child else {
        return false;
    };
    let mut child = child.child.lock().await;
    let running = child.running().unwrap_or(false);
    #[cfg(windows)]
    if let Some(tree) = child.tree.clone() {
        let _ = tokio::task::spawn_blocking(move || {
            if let Ok(mut tree) = tree.lock() {
                let _ = tree.refresh();
            }
        })
        .await;
    }
    running
}

async fn child_running_fast(child: &Option<Arc<ManagedChild>>) -> bool {
    let Some(child) = child else {
        return false;
    };
    child.child.lock().await.running().unwrap_or(false)
}

async fn stop_children(state: &Arc<Mutex<HostManager>>, moonlight_only: bool) -> Result<(), String> {
    invalidate_admin_key_cache();
    let (mw, et) = {
        let mgr = state.lock().await;
        (mgr.moonlight_child.clone(), mgr.easytier_child.clone().filter(|_| !moonlight_only))
    };
    let mut errors = Vec::new();
    for (moonlight, child) in [(true, mw), (false, et)] {
        let Some(child) = child else { continue };
        let result = child.child.lock().await.kill_and_wait().await;
        match result {
            Ok(()) => {
                let mut mgr = state.lock().await;
                if moonlight {
                    mgr.moonlight_child = None;
                } else {
                    mgr.easytier_child = None;
                }
            }
            Err(error) => {
                let name = if moonlight { "MoonlightWeb" } else { "EasyTier" };
                errors.push(format!("{name}: {error}"));
            }
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join("，"))
    }
}

fn spawn_easytier_host(
    et_bin: &Path,
    instance: &str,
    ports: EasyTierPorts,
    creds: &crate::protocol::MeshCredentials,
    bootstrap_peers: &[String],
) -> Result<Child, String> {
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
        "--instance-name", instance,
        "--rpc-portal", &format!("127.0.0.1:{}", ports.rpc),
        "-i", &format!("{}/24", creds.host_ip),
        "--network-name", &creds.network_name,
        "--network-secret", &creds.network_secret,
        "--default-protocol", "udp",
        "--latency-first", "--multi-thread", "--multi-thread-count", "4",
        "--bind-device", bind_device,
        "--enable-kcp-proxy", "--need-p2p",
        "--disable-tcp-hole-punching", "true",
        "--stun-servers", "txt:stun.easytier.cn",
        "--stun-servers", "stun.chat.bilibili.com:3478",
        "--stun-servers-v6", "txt:stun-v6.easytier.cn",
        // User-space smoltcp handles inbound virtual IP traffic natively without host port-forwarding.
        "--no-tun", "--use-smoltcp",
    ]);
    for scheme in ["tcp", "udp"] {
        cmd.arg("-l").arg(format!("{scheme}://0.0.0.0:{}", ports.v4));
        if let Some(port) = ports.v6 {
            cmd.arg("-l").arg(format!("{scheme}://[::]:{port}"));
        }
    }
    if let (Some(port), Some(v6)) = (ports.v6, crate::wol::primary_global_ipv6()) {
        cmd.arg("--mapped-listeners")
            .arg(format!("udp://[{v6}]:{port}"));
    }
    for peer in bootstrap_peers {
        cmd.arg("-p").arg(peer);
    }
    cmd.spawn().map_err(|e| format!("启动 EasyTier 失败: {e}"))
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

fn ensure_vdd_connection() -> Result<VddStatus, String> {
    let pid = std::process::id();
    match crate::vdd_client::status() {
        Ok(status) if status.service_running && status.owner_pid == Some(pid) => Ok(status),
        _ => crate::vdd_client::ensure_service_started(pid),
    }
}

async fn refresh_vdd_capabilities(app: &AppHandle, host: &Arc<Mutex<HostManager>>, start: bool) {
    if !crate::vdd_client::is_supported() {
        return;
    }
    let generation = {
        let mgr = host.lock().await;
        if mgr.shutting_down || !mgr.config.host_enabled {
            return;
        }
        mgr.lifecycle_generation
    };
    let status = tokio::task::spawn_blocking(if start {
        ensure_vdd_connection
    } else {
        crate::vdd_client::status
    }).await;
    let installed = match status {
        Ok(Ok(status)) => Some(status.mttvdd_installed),
        Ok(Err(error)) if start => {
            eprintln!("虚拟显示器服务启动失败: {error}");
            None
        }
        _ => None,
    };
    let mut mgr = host.lock().await;
    if !mgr.shutting_down && mgr.config.host_enabled && mgr.lifecycle_generation == generation
        && mgr.set_vdd_capabilities(true, installed)
    {
        let _ = app.emit("homelook://state", mgr.ui_state());
    }
}

pub async fn start_or_restart_host(app: &AppHandle, state: &Arc<Mutex<HostManager>>) {
    let generation = state.lock().await.lifecycle_generation;
    restart_generation(app, state, generation, false, false).await;
}

pub async fn update_host(
    app: &AppHandle,
    state: &Arc<Mutex<HostManager>>,
    sweep_disabled: bool,
    update: impl FnOnce(&mut HostManager) -> Result<(), String>,
) -> Result<UiState, String> {
    let generation = {
        let mut mgr = state.lock().await;
        if mgr.shutting_down {
            return Err("HomeLook 正在退出".into());
        }
        update(&mut mgr)?;
        mgr.invalidate_startup();
        let enabled = mgr.config.host_enabled;
        #[cfg(any(windows, unix))]
        if sweep_disabled && !enabled {
            mgr.sweep_when_disabled = true;
        }
        mgr.reset_status(if enabled { "starting" } else { "stopped" });
        let _ = app.emit("homelook://state", mgr.ui_state());
        mgr.lifecycle_generation
    };
    restart_generation(app, state, generation, false, sweep_disabled).await;
    Ok(state.lock().await.ui_state())
}

async fn restart_generation(
    app: &AppHandle,
    state: &Arc<Mutex<HostManager>>,
    generation: u64,
    moonlight_only: bool,
    sweep_disabled: bool,
) {
    let lifecycle = state.lock().await.lifecycle_lock.clone();
    let _operation = lifecycle.lock().await;
    {
        let mut mgr = state.lock().await;
        if mgr.shutting_down || mgr.lifecycle_generation != generation {
            return;
        }
        let enabled = mgr.config.host_enabled;
        mgr.reset_status(if enabled { "starting" } else { "stopped" });
        let _ = app.emit("homelook://state", mgr.ui_state());
    }
    let result = restart_processes(app, state, generation, moonlight_only, sweep_disabled).await;
    let mut mgr = state.lock().await;
    if mgr.shutting_down || mgr.lifecycle_generation != generation {
        return;
    }
    mgr.retry_after = Some(Instant::now() + RETRY_DELAY);
    if let Err(error) = result {
        mgr.reset_status("error");
        mgr.last_error = Some(error);
    }
    let _ = app.emit("homelook://state", mgr.ui_state());
}

async fn restart_processes(
    app: &AppHandle,
    state: &Arc<Mutex<HostManager>>,
    generation: u64,
    moonlight_only: bool,
    sweep_disabled: bool,
) -> Result<(), String> {
    let (cfg, old_ports, mut changes) = {
        let mgr = state.lock().await;
        if mgr.shutting_down || mgr.lifecycle_generation != generation {
            return Ok(());
        }
        (mgr.config_snapshot(), mgr.easytier_ports, mgr.generation_changed.subscribe())
    };
    let moonlight_only = moonlight_only && cfg.host_enabled;
    let display = {
        let lock = state.lock().await.curtain_action_lock.clone();
        let _curtain_action = lock.lock().await;
        let mut mgr = state.lock().await;
        if mgr.shutting_down || mgr.lifecycle_generation != generation {
            return Ok(());
        }
        if !moonlight_only || mgr.has_live_sessions() || mgr.pending_disconnect.is_some()
            || mgr.has_vdd_lease()
        {
            mgr.restore_host_display(Some(app)).await
        } else {
            Ok(())
        }
    };
    let children = stop_children(state, moonlight_only).await;
    if !cfg.host_enabled {
        let services = stop_host_services(state, display).await;
        children.and(services)?;
    } else {
        display?;
        children?;
    }

    #[cfg(windows)]
    if cfg.host_enabled || sweep_disabled || state.lock().await.sweep_when_disabled {
        let recover_easytier = !moonlight_only;
        let (recovery, sweep_clients) = {
            let mut mgr = state.lock().await;
            mgr.recover_on_shutdown = true;
            let sweep_clients = std::mem::replace(&mut mgr.sweep_client_orphans_on_startup, false);
            (mgr.recovery.clone(), sweep_clients)
        };
        tokio::task::spawn_blocking(move || {
            recovery.recover(true, recover_easytier)?;
            if sweep_clients {
                recovery.recover_client_orphans()?;
            }
            Ok::<(), io::Error>(())
        })
            .await.map_err(|e| e.to_string())?
            .map_err(|e| format!("清理旧的被控进程失败: {e}"))?;
        let mut mgr = state.lock().await;
        save_process_records(&mgr)?;
        mgr.recover_on_shutdown = cfg.host_enabled;
        if mgr.lifecycle_generation == generation {
            mgr.sweep_when_disabled = false;
        }
    }
    #[cfg(unix)]
    if cfg.host_enabled || sweep_disabled || state.lock().await.sweep_when_disabled {
        let recover_easytier = !moonlight_only;
        let (recovery, sweep_clients) = {
            let mut mgr = state.lock().await;
            mgr.recover_on_shutdown = true;
            let sweep_clients = std::mem::replace(&mut mgr.sweep_client_orphans_on_startup, false);
            (mgr.unix_recovery.clone(), sweep_clients)
        };
        tokio::task::spawn_blocking(move || recovery.recover(true, recover_easytier, sweep_clients))
            .await.map_err(|e| e.to_string())?
            .map_err(|e| format!("清理旧的被控进程失败: {e}"))?;
        let mut mgr = state.lock().await;
        save_process_records(&mgr)?;
        mgr.recover_on_shutdown = cfg.host_enabled;
        if mgr.lifecycle_generation == generation {
            mgr.sweep_when_disabled = false;
        }
    }
    #[cfg(not(any(windows, unix)))]
    let _ = sweep_disabled;

    if !cfg.host_enabled || *changes.borrow_and_update() != generation {
        if !moonlight_only && !cfg.host_enabled {
            state.lock().await.easytier_ports = None;
        }
        return Ok(());
    }
    // Await service startup under the lifecycle lock. Cancelling a blocking SCM
    // call in the select below could let it finish after a subsequent disable.
    refresh_vdd_capabilities(app, state, true).await;
    let start = async {
        if !moonlight_only {
            if let Some(ports) = old_ports {
                wait_for_fixed_easytier_ports(ports).await.map_err(|e| format!("EasyTier: {e}"))?;
                state.lock().await.easytier_ports = None;
            }
        }
        wait_for_ports(|| MOONLIGHT_PORTS.into_iter().all(tcp_port_released))
            .await.map_err(|e| format!("MoonlightWeb: {e}"))?;
        start_children(app, state, &cfg, generation, moonlight_only).await
    };
    let result = tokio::select! {
        biased;
        _ = changes.changed() => return Ok(()),
        result = start => result,
    };
    if let Err(error) = result {
        return match stop_children(state, moonlight_only).await {
            Ok(()) => Err(error),
            Err(cleanup) => Err(format!("{error}；清理失败: {cleanup}")),
        };
    }
    apply_pending_settings(state).await;
    Ok(())
}

async fn start_children(
    app: &AppHandle,
    state: &Arc<Mutex<HostManager>>,
    cfg: &PersistedConfig,
    generation: u64,
    moonlight_only: bool,
) -> Result<(), String> {
    let mw_bin = find_moonlightweb(app).ok_or("未找到 MoonlightWeb 核心程序")?;
    let easytier = if moonlight_only {
        None
    } else {
        let bin = find_easytier_core(app).ok_or("未找到 EasyTier 核心程序")?;
        let creds = derive_mesh_credentials(&cfg.device_id, &cfg.passcode)?;
        let peers = resolve_bootstrap_peers_direct(&cfg.bootstrap_peers).await;
        if peers.is_empty() {
            return Err("没有可用的 EasyTier 引导节点".into());
        }
        Some((bin, creds, peers))
    };

    let (mw, et, ports) = {
        let mut mgr = state.lock().await;
        if mgr.shutting_down || mgr.lifecycle_generation != generation {
            return Ok(());
        }
        if !mgr.handshake_bound {
            return Err(format!("握手端口 {HANDSHAKE_PORT} 尚未就绪"));
        }
        // Start MoonlightWeb as a headless core, using the latest persisted stream settings.
        let mw_dir = mgr.app_data_dir.join("moonlightweb");
        fs::create_dir_all(&mw_dir).map_err(|e| e.to_string())?;
        let mw_cfg = mw_dir.join("settings.json");
        let mw_log = mw_dir.join("server.log");
        prepare_moonlightweb_config(&mw_cfg, &mgr.config.stream_settings)
            .map_err(|e| format!("保存 MoonlightWeb 设置失败: {e}"))?;
        #[cfg(windows)]
        match tokio::task::spawn_blocking(crate::vdd_client::ensure_moonlight_worker_started).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => eprintln!("启动 MoonlightWeb Worker 失败: {error}"),
            Err(error) => eprintln!("启动 MoonlightWeb Worker 任务失败: {error}"),
        }
        let child = spawn_moonlight_process(&mw_bin, &mw_cfg, &mw_log)?;
        mgr.moonlight_child = Some(ManagedChild::new(
            child, &mw_bin, "--config", &mw_cfg.to_string_lossy(), MOONLIGHT_PORTS.to_vec(),
        ));
        mgr.pending_settings = true;
        #[cfg(any(windows, unix))]
        save_process_records(&mgr)?;

        if let Some((et_bin, creds, peers)) = easytier {
            let ports = pick_dual_stack_listen_ports().map_err(|e| format!("选择 EasyTier 端口失败: {e}"))?;
            let instance = format!("homelook-host-{}", cfg.device_id);
            let child = spawn_easytier_host(&et_bin, &instance, ports, &creds, &peers)?;
            #[cfg(windows)]
            let fixed = ports.fixed();
            #[cfg(not(windows))]
            let fixed = Vec::new();
            mgr.easytier_child = Some(ManagedChild::new(child, &et_bin, "--instance-name", &instance, fixed));
            mgr.easytier_ports = Some(ports);
            #[cfg(any(windows, unix))]
            save_process_records(&mgr)?;
        }
        (mgr.moonlight_child.clone(), mgr.easytier_child.clone(), mgr.easytier_ports)
    };
    let ports = ports.ok_or("EasyTier 端口未就绪")?;
    if !moonlight_only {
        timeout(STARTUP_TIMEOUT, wait_for_easytier(&et, ports.rpc)).await
            .map_err(|_| "等待 EasyTier 启动超时".to_string())??;
    }
    let (pin, cert, caps) = timeout(STARTUP_TIMEOUT, wait_for_moonlight(&mw, &et)).await
        .map_err(|_| "等待 MoonlightWeb 原生主机、证书和 PIN 就绪超时".to_string())??;

    let mut mgr = state.lock().await;
    if mgr.lifecycle_generation == generation && !mgr.shutting_down && mgr.handshake_bound {
        mgr.access_pin = pin;
        mgr.cert_sha256 = cert;
        mgr.web_url = format!("https://127.0.0.1:{MOONLIGHT_HTTPS_PORT}");
        mgr.apply_capabilities(caps);
        mgr.host_status = if caps.health == NativeHealth::NeedsPermission {
            "needs_permission".into()
        } else {
            "ready".into()
        };
    }
    Ok(())
}

async fn wait_for_easytier(child: &Option<Arc<ManagedChild>>, rpc: u16) -> Result<(), String> {
    loop {
        if !child_running(child).await {
            return Err("EasyTier 启动时退出".into());
        }
        if matches!(timeout(Duration::from_millis(250), TcpStream::connect(("127.0.0.1", rpc))).await, Ok(Ok(_))) {
            return Ok(());
        }
        sleep(Duration::from_millis(200)).await;
    }
}

async fn wait_for_moonlight(
    mw: &Option<Arc<ManagedChild>>,
    et: &Option<Arc<ManagedChild>>,
) -> Result<(String, String, HostCapabilities), String> {
    loop {
        let (mw_running, et_running) = tokio::join!(child_running(mw), child_running(et));
        if !mw_running {
            return Err("MoonlightWeb 启动时退出".into());
        }
        if !et_running {
            return Err("EasyTier 启动时退出".into());
        }
        let (api, cert) = tokio::join!(
            MoonlightApi::local(MOONLIGHT_HTTPS_PORT),
            timeout(PROBE_TIMEOUT, probe_local_cert_sha256(MOONLIGHT_HTTPS_PORT)),
        );
        if let (Some(api), Ok(Ok(cert))) = (api, cert) {
            let caps = api.probe_capabilities().await;
            if !cert.is_empty() && caps.health.is_alive() {
                if let Some(pin) = api.ensure_pin().await {
                    if child_running(mw).await && child_running(et).await {
                        return Ok((pin, cert, caps));
                    }
                }
            }
        }
        sleep(Duration::from_millis(200)).await;
    }
}

pub async fn apply_stream_settings_with_emit(
    app: &AppHandle,
    state: &Arc<Mutex<HostManager>>,
    settings: StreamSettings,
) -> Result<UiState, String> {
    let patch = match settings.patch {
        Some(patch) => patch,
        None => settings.fields()?, // Older clients send a complete settings object.
    };
    patch_stream_settings_with_emit(app, state, &patch).await
}

pub async fn patch_stream_settings_with_emit(
    app: &AppHandle,
    state: &Arc<Mutex<HostManager>>,
    patch: &Map<String, Value>,
) -> Result<UiState, String> {
    let (merged, core_changed, lifecycle) = {
        let mut mgr = state.lock().await;
        if mgr.shutting_down {
            return Err("HomeLook 正在退出".into());
        }
        let next = mgr.config.stream_settings.merged(patch)?;
        let core_changed = patch.keys().any(|key| key != "scale_mode");
        mgr.config.stream_settings = next;
        if core_changed {
            mgr.pending_settings = true;
        }
        mgr.save_best_effort();
        let ui = mgr.ui_state();
        let _ = app.emit("homelook://state", &ui);
        (ui, core_changed, mgr.lifecycle_lock.clone())
    };
    if !core_changed {
        return Ok(merged);
    }
    {
        let _operation = lifecycle.lock().await;
        apply_pending_settings(state).await;
    }
    let ui = state.lock().await.ui_state();
    let _ = app.emit("homelook://state", &ui);
    Ok(ui)
}

pub async fn apply_security_settings(
    app: &AppHandle,
    state: &Arc<Mutex<HostManager>>,
    auto_lock_on_disconnect: bool,
    default_privacy_mode: bool,
    default_virtual_display: impl Into<Option<bool>>,
) -> Result<UiState, String> {
    let mut mgr = state.lock().await;
    mgr.config.auto_lock_on_disconnect = auto_lock_on_disconnect;
    mgr.config.default_privacy_mode = default_privacy_mode;
    if let Some(enabled) = default_virtual_display.into() {
        mgr.config.default_virtual_display = enabled;
    }
    mgr.save_best_effort();
    let ui = mgr.ui_state();
    let _ = app.emit("homelook://state", &ui);
    Ok(ui)
}

pub async fn open_host_permission(
    app: &AppHandle,
    state: &Arc<Mutex<HostManager>>,
    kind: &str,
) -> Result<UiState, String> {
    let path = match kind {
        "screen" => "/api/system/open-screen-recording",
        "accessibility" => "/api/system/open-accessibility",
        _ => return Err("无效的权限类型".into()),
    };
    let (generation, mw) = {
        let mgr = state.lock().await;
        (mgr.lifecycle_generation, mgr.moonlight_child.clone())
    };
    let api = MoonlightApi::local(MOONLIGHT_HTTPS_PORT).await;
    if let Some(api) = &api {
        let _ = api.post(path, json!({})).await;
    }
    #[cfg(target_os = "macos")]
    {
        let url = if kind == "screen" {
            "x-apple.systempreferences:com.apple.preference.security?Privacy_ScreenCapture"
        } else {
            "x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility"
        };
        let _ = tokio::task::spawn_blocking(move || std::process::Command::new("open").arg(url).status()).await;
    }

    sleep(Duration::from_millis(250)).await;
    let caps = match api {
        Some(api) => api.probe_capabilities().await,
        None => HostCapabilities::default(),
    };
    let mut mgr = state.lock().await;
    if caps.health != NativeHealth::Unavailable && !mgr.shutting_down
        && mgr.config.host_enabled && mgr.lifecycle_generation == generation
        && same_child(&mgr.moonlight_child, &mw)
    {
        mgr.apply_capabilities(caps);
        mgr.update_permission_status(caps.health);
    }
    let ui = mgr.ui_state();
    let _ = app.emit("homelook://state", &ui);
    Ok(ui)
}

async fn apply_pending_settings(state: &Arc<Mutex<HostManager>>) {
    let (settings, generation, mut changes) = {
        let mgr = state.lock().await;
        if !mgr.pending_settings || mgr.shutting_down {
            return;
        }
        if !mgr.config.host_enabled {
            let dir = mgr.app_data_dir.join("moonlightweb");
            if fs::create_dir_all(&dir).is_ok() {
                let _ = prepare_moonlightweb_config(&dir.join("settings.json"), &mgr.config.stream_settings);
            }
            return;
        }
        if mgr.host_status != "ready" {
            return;
        }
        (mgr.config.stream_settings.clone(), mgr.lifecycle_generation, mgr.generation_changed.subscribe())
    };
    let apply = async {
        match MoonlightApi::local(MOONLIGHT_HTTPS_PORT).await {
            Some(api) => api.apply_settings(&settings).await,
            None => false,
        }
    };
    let applied = tokio::select! {
        biased;
        _ = changes.changed() => false,
        applied = apply => applied,
    };
    if applied {
        let mut mgr = state.lock().await;
        if mgr.lifecycle_generation == generation && mgr.config.stream_settings == settings {
            mgr.pending_settings = false;
        }
    }
}

pub async fn shutdown_host(state: &Arc<Mutex<HostManager>>) -> Result<(), String> {
    let (lifecycle, curtain_lock) = {
        let mut mgr = state.lock().await;
        mgr.request_shutdown();
        (mgr.lifecycle_lock.clone(), mgr.curtain_action_lock.clone())
    };
    let _operation = lifecycle.lock().await;
    let _curtain_action = curtain_lock.lock().await;
    let display = state.lock().await.restore_host_display(None).await;
    let children = async {
        stop_children(state, false).await?;
        #[cfg(windows)]
        {
            let recovery = {
                let mgr = state.lock().await;
                mgr.recover_on_shutdown.then(|| mgr.recovery.clone())
            };
            if let Some(recovery) = recovery {
                tokio::task::spawn_blocking(move || recovery.recover(true, true))
                    .await.map_err(|e| e.to_string())?
                    .map_err(|e| format!("清理旧的被控进程失败: {e}"))?;
            }
        }
        #[cfg(unix)]
        {
            let recovery = {
                let mgr = state.lock().await;
                mgr.recover_on_shutdown.then(|| mgr.unix_recovery.clone())
            };
            if let Some(recovery) = recovery {
                tokio::task::spawn_blocking(move || recovery.recover(true, true, false))
                    .await.map_err(|e| e.to_string())?
                    .map_err(|e| format!("清理旧的被控进程失败: {e}"))?;
            }
        }
        let mut mgr = state.lock().await;
        #[cfg(any(windows, unix))]
        {
            save_process_records(&mgr)?;
            mgr.recover_on_shutdown = false;
        }
        mgr.easytier_ports = None;
        mgr.reset_status("stopped");
        Ok::<(), String>(())
    }
    .await;
    let services = stop_host_services(state, display).await;
    children.and(services)
}

#[cfg(unix)]
static UNIX_RECOVERY_FALLBACK: std::sync::OnceLock<unix_process::Recovery> =
    std::sync::OnceLock::new();

pub(crate) fn sweep_all_unix_orphans_sync() {
    #[cfg(unix)]
    if let Some(recovery) = UNIX_RECOVERY_FALLBACK.get() {
        if let Err(error) = recovery.recover(true, true, true) {
            eprintln!("[HomeLook] 同步清理残留子进程失败: {error}");
        }
    }
}

pub(crate) async fn sweep_client_orphans(state: &Arc<Mutex<HostManager>>) -> Result<(), String> {
    #[cfg(windows)]
    {
        let recovery = state.lock().await.recovery.clone();
        tokio::task::spawn_blocking(move || recovery.recover_client_orphans())
            .await
            .map_err(|e| e.to_string())?
            .map_err(|e| format!("清理残留客户端 EasyTier 失败: {e}"))
    }
    #[cfg(unix)]
    {
        let recovery = state.lock().await.unix_recovery.clone();
        tokio::task::spawn_blocking(move || recovery.recover(false, false, true))
            .await
            .map_err(|e| e.to_string())?
            .map_err(|e| format!("清理残留客户端 EasyTier 失败: {e}"))
    }
    #[cfg(not(any(windows, unix)))]
    {
        let _ = state;
        Ok(())
    }
}

async fn stop_host_services(
    state: &Arc<Mutex<HostManager>>,
    display: Result<(), String>,
) -> Result<(), String> {
    // The clients enforce their own deadlines. Join both calls before a new
    // lifecycle operation can restart either service.
    let (vdd, worker) = tokio::join!(
        tokio::task::spawn_blocking(crate::vdd_client::stop_service),
        tokio::task::spawn_blocking(crate::vdd_client::stop_moonlight_worker_service),
    );
    let vdd = vdd.map_err(|error| error.to_string()).and_then(|result| result);
    let worker = worker.map_err(|error| error.to_string()).and_then(|result| result);
    let mut mgr = state.lock().await;
    mgr.set_vdd_capabilities(false, Some(false));
    if vdd.is_ok() {
        mgr.vdd_pending_release = None;
        if let Err(error) = display {
            if !mgr.shutting_down && mgr.pending_disconnect.is_some() {
                // Finish stopping the disabled host. The monitor owns the remaining cleanup.
                mgr.last_error = Some(error);
            } else if mgr.pending_disconnect.is_some_and(|pending| pending.should_lock) {
                return Err(error);
            } else {
                crate::native_ui::clear_privacy_curtain_sync();
                mgr.clear_remote_session();
            }
        }
    }
    match (vdd, worker) {
        (Err(vdd), Err(worker)) => Err(format!("{vdd}；{worker}")),
        (vdd, worker) => vdd.and(worker),
    }
}

pub async fn resume_host_after_failed_shutdown(state: &Arc<Mutex<HostManager>>, message: &str) {
    let mut mgr = state.lock().await;
    mgr.shutting_down = false;
    mgr.host_status = "error".into();
    mgr.last_error = Some(message.to_string());
    mgr.retry_after = Some(Instant::now() + Duration::from_secs(30));
}

pub fn spawn_monitor_loop(app: AppHandle, state: Arc<Mutex<HostManager>>) {
    tokio::spawn(async move {
        let (lifecycle, curtain_lock) = {
            let mgr = state.lock().await;
            (mgr.lifecycle_lock.clone(), mgr.curtain_action_lock.clone())
        };
        let mut unhealthy_ticks = 0u8;
        let mut no_peer_curtain_ticks = 0u8;
        let mut observed_generation = None;
        let cli = find_easytier_cli(&app);
        let mut curtain_rx = crate::native_ui::subscribe_privacy_curtain();

        loop {
            let curtain_active = crate::native_ui::is_privacy_curtain_active();
            let waiting_ready = {
                let mgr = state.lock().await;
                !mgr.config.host_enabled || mgr.host_status != "ready" || mgr.needs_disconnect_cleanup()
            };
            let wait_for = Duration::from_secs(if curtain_active || waiting_ready { 3 } else { 12 });
            tokio::select! {
                _ = sleep(wait_for) => {}
                _ = curtain_rx.changed() => {}
            }

            let (generation, mw, et, ports, subnet, prev_p2p, prev_relay) = {
                // Serialize retries with service shutdown, including after Host is disabled.
                let _operation = lifecycle.lock().await;
                let _curtain_action = curtain_lock.lock().await;
                let mut mgr = state.lock().await;
                if mgr.shutting_down || mgr.host_status == "starting" {
                    unhealthy_ticks = 0;
                    no_peer_curtain_ticks = 0;
                    continue;
                }
                if mgr.needs_disconnect_cleanup() {
                    if let Err(status) = mgr.finish_disconnect(&app).await {
                        eprintln!("断开后恢复显示失败 ({status})");
                        continue;
                    }
                    if !mgr.config.host_enabled && mgr.host_status == "stopped"
                        && mgr.last_error.take().is_some()
                    {
                        let _ = app.emit("homelook://state", mgr.ui_state());
                    }
                }
                if !mgr.config.host_enabled {
                    unhealthy_ticks = 0;
                    no_peer_curtain_ticks = 0;
                    continue;
                }
                let subnet = derive_mesh_credentials(&mgr.config.device_id, &mgr.config.passcode)
                    .map(|creds| format!("{}.", creds.subnet_prefix)).unwrap_or_default();
                (
                    mgr.lifecycle_generation,
                    mgr.moonlight_child.clone(),
                    mgr.easytier_child.clone(),
                    mgr.easytier_ports,
                    subnet,
                    mgr.p2p_active,
                    mgr.relay_online,
                )
            };
            if observed_generation != Some(generation) {
                observed_generation = Some(generation);
                unhealthy_ticks = 0;
                no_peer_curtain_ticks = 0;
            }

            let (mw_running, et_running) =
                tokio::join!(child_running_fast(&mw), child_running_fast(&et));
            let capability_probe = async {
                if !mw_running {
                    return HostCapabilities::default();
                }
                match MoonlightApi::local(MOONLIGHT_HTTPS_PORT).await {
                    Some(api) => api.probe_capabilities().await,
                    None => HostCapabilities::default(),
                }
            };
            let relay_probe = async {
                if let (true, Some(cli), Some(ports)) = (et_running, cli.as_deref(), ports) {
                    return easytier_status(cli, ports.rpc, &subnet).await;
                }
                None
            };
            let (caps, et_status) = tokio::join!(capability_probe, relay_probe);
            let (p2p, relay) = match et_status {
                Some((p2p, relay, _)) => (p2p, relay),
                None if !et_running => (false, false),
                None => (prev_p2p, prev_relay),
            };
            let health = caps.health;
            let (restart, moonlight_only, pending, retry_vdd_probe) = {
                let _curtain_action = curtain_lock.lock().await;
                let mut mgr = state.lock().await;
                if mgr.shutting_down || mgr.lifecycle_generation != generation || mgr.host_status == "starting"
                    || !same_child(&mgr.moonlight_child, &mw) || !same_child(&mgr.easytier_child, &et)
                {
                    unhealthy_ticks = 0;
                    no_peer_curtain_ticks = 0;
                    continue;
                }
                mgr.prune_stale_live_sessions(Instant::now());
                if mgr.has_live_sessions() {
                    crate::native_ui::pulse_display_keep_awake();
                }
                let curtain_active = crate::native_ui::is_privacy_curtain_active();
                let child_dead = !mw_running || !et_running;
                let mut restore_display =
                    mgr.has_vdd_lease() && (child_dead || !mgr.has_live_sessions());
                if child_dead {
                    no_peer_curtain_ticks = 0;
                    restore_display |= curtain_active || mgr.has_live_sessions();
                } else if curtain_active {
                    match et_status {
                        Some((_, _, true)) => no_peer_curtain_ticks = 0,
                        Some((_, _, false)) => {
                            let recent_remote = mgr.last_remote_activity
                                .is_some_and(|at| at.elapsed() < Duration::from_secs(15));
                            if recent_remote {
                                no_peer_curtain_ticks = 0;
                            } else {
                                no_peer_curtain_ticks = no_peer_curtain_ticks.saturating_add(1);
                                if no_peer_curtain_ticks >= 4 {
                                    restore_display = true;
                                    no_peer_curtain_ticks = 0;
                                }
                            }
                        }
                        None => {}
                    }
                } else {
                    no_peer_curtain_ticks = 0;
                }
                if restore_display {
                    mgr.disconnect_live_sessions();
                }
                if mgr.pending_disconnect.is_some() || restore_display {
                    if let Err(status) = mgr.finish_disconnect(&app).await {
                        eprintln!("断开后恢复显示失败 ({status})");
                        continue;
                    }
                } else if mgr.vdd_pending_release.is_some() {
                    if let Err(error) = mgr.release_active_vdd_lease().await {
                        eprintln!("释放虚拟显示器失败: {error}");
                    }
                }
                if !mw_running || health.is_alive() {
                    unhealthy_ticks = 0;
                } else {
                    unhealthy_ticks = unhealthy_ticks.saturating_add(1);
                }
                let cooled_down = mgr.retry_after.is_none_or(|after| Instant::now() >= after);
                let restart = cooled_down && (child_dead || unhealthy_ticks >= 3
                    || (mgr.host_status == "error" && health == NativeHealth::Ready));
                let caps_changed = health != NativeHealth::Unavailable && mgr.apply_capabilities(caps);
                let status_changed = child_dead && matches!(mgr.host_status.as_str(), "ready" | "needs_permission");
                if status_changed {
                    mgr.host_status = "error".into();
                    mgr.last_error = Some(if !et_running { "EasyTier 已退出" } else { "MoonlightWeb 已退出" }.into());
                }
                let permission_status_changed = !child_dead && mgr.update_permission_status(health);
                if mgr.p2p_active != p2p || mgr.relay_online != relay || status_changed
                    || caps_changed || permission_status_changed
                {
                    mgr.p2p_active = p2p;
                    mgr.relay_online = relay;
                    let _ = app.emit("homelook://state", mgr.ui_state());
                }
                let moonlight_only = et_running && (!mw_running || unhealthy_ticks >= 3);
                (
                    restart,
                    moonlight_only,
                    mgr.pending_settings && health == NativeHealth::Ready,
                    mgr.virtual_display_supported && !mgr.virtual_display_installed,
                )
            };
            if restart {
                unhealthy_ticks = 0;
                restart_generation(&app, &state, generation, moonlight_only, false).await;
            } else if pending {
                if let Ok(_operation) = lifecycle.try_lock() {
                    apply_pending_settings(&state).await;
                };
            }
            if retry_vdd_probe {
                refresh_vdd_capabilities(&app, &state, false).await;
            }
        }
    });
}

fn same_child(current: &Option<Arc<ManagedChild>>, observed: &Option<Arc<ManagedChild>>) -> bool {
    match (current, observed) {
        (Some(a), Some(b)) => Arc::ptr_eq(a, b),
        (None, None) => true,
        _ => false,
    }
}

fn parse_easytier_status(stdout: &str, subnet: &str) -> (bool, bool, bool) {
    let trimmed = stdout.trim_start();
    if trimmed.starts_with('[') {
        if let Ok(entries) = serde_json::from_str::<Vec<Value>>(trimmed) {
            let mut p2p = false;
            let mut relay = false;
            let mut mesh_peer = false;
            for entry in entries {
                let cost = entry["cost"].as_str().unwrap_or("").trim().to_ascii_lowercase();
                if cost.is_empty() || cost == "local" || cost == "-" {
                    continue;
                }
                let direct = cost == "p2p" || cost.starts_with("p2p(");
                let on_subnet = !subnet.is_empty()
                    && (entry["ipv4"].as_str().unwrap_or("").starts_with(subnet)
                        || entry["cidr"].as_str().unwrap_or("").starts_with(subnet));
                relay = true;
                p2p |= direct && on_subnet;
                mesh_peer |= on_subnet;
            }
            return (p2p, relay, mesh_peer);
        }
    }

    let text = stdout.to_ascii_lowercase();
    let mut p2p = false;
    let mut relay = false;
    let mut mesh_peer = false;
    for line in text.lines() {
        let mut tokens = line
            .split(|c: char| c.is_whitespace() || c == '|')
            .filter(|tok| !tok.is_empty());
        if tokens.clone().any(|tok| tok == "local") {
            continue;
        }
        let direct = tokens.clone().any(|tok| tok == "p2p" || tok.starts_with("p2p("));
        let hop_relayed = line.contains('|')
            && line.split('|').nth(3).is_some_and(|col| {
                let cost = col.trim();
                !cost.is_empty() && cost.chars().all(|c| c.is_ascii_digit())
            });
        let relayed = hop_relayed || tokens.any(|tok| tok == "relay" || tok.starts_with("relay("));
        relay |= direct || relayed;
        let on_subnet = !subnet.is_empty() && line.contains(subnet);
        p2p |= direct && on_subnet;
        mesh_peer |= (direct || relayed) && on_subnet;
    }
    (p2p, relay, mesh_peer)
}

async fn easytier_status(cli: &Path, rpc: u16, subnet: &str) -> Option<(bool, bool, bool)> {
    let mut cmd = Command::new(cli);
    configure_hidden_command(&mut cmd);
    cmd.kill_on_drop(true);
    cmd.args(["--rpc-portal", &format!("127.0.0.1:{rpc}"), "-o", "json", "peer"]);
    let Ok(Ok(result)) = timeout(PROBE_TIMEOUT, cmd.output()).await else {
        return None;
    };
    if !result.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&result.stdout);
    Some(parse_easytier_status(&text, subnet))
}

fn instance_dir() -> PathBuf {
    dirs::config_dir().unwrap_or_else(|| PathBuf::from(".")).join(APP_IDENTIFIER)
}

pub enum SingleInstanceResult {
    Acquired(File),
    FocusedExisting,
    Unavailable(String),
}

#[derive(Serialize, Deserialize)]
struct InstancePort {
    port: u16,
    token: String,
}

pub fn try_acquire_primary_or_focus_existing() -> SingleInstanceResult {
    use SingleInstanceResult::*;

    let dir = instance_dir();
    let lock = match fs::create_dir_all(&dir).and_then(|()| {
        File::options().read(true).write(true).create(true).truncate(false).open(dir.join("instance.lock"))
    }) {
        Ok(lock) => lock,
        Err(error) => return Unavailable(format!("无法打开 HomeLook 实例锁: {error}")),
    };
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(3) {
        match lock.try_lock() {
            Ok(()) => return Acquired(lock),
            Err(TryLockError::WouldBlock) => {}
            Err(TryLockError::Error(error)) => return Unavailable(format!("无法锁定 HomeLook 实例: {error}")),
        }
        if let Some(endpoint) = fs::read(dir.join("instance.port")).ok()
            .and_then(|raw| serde_json::from_slice::<InstancePort>(&raw).ok())
            .filter(|endpoint| endpoint.token.len() == 64 && endpoint.token.bytes().all(|c| c.is_ascii_hexdigit()))
        {
            // Try the dedicated loopback sentinel before the fixed handshake port.
            for port in [endpoint.port, HANDSHAKE_PORT] {
                let budget = Duration::from_secs(3).saturating_sub(start.elapsed())
                    .min(Duration::from_millis(150));
                if !budget.is_zero() && wake_existing(port, &endpoint.token, budget) {
                    return FocusedExisting;
                }
            }
        }
        std::thread::sleep(Duration::from_millis(80));
    }
    Unavailable("HomeLook 实例锁在 3 秒内未释放，且未收到有效的窗口唤醒响应".into())
}

fn wake_existing(port: u16, token: &str, budget: Duration) -> bool {
    let Ok(mut stream) = std::net::TcpStream::connect_timeout(&SocketAddr::from(([127, 0, 0, 1], port)), budget) else {
        return false;
    };
    if stream.set_read_timeout(Some(budget)).is_err() || stream.set_write_timeout(Some(budget)).is_err() {
        return false;
    }
    let request = format!("GET /api/focus?token={token} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n");
    if stream.write_all(request.as_bytes()).is_err() {
        return false;
    }
    let mut response = String::new();
    let _ = stream.take(2048).read_to_string(&mut response);
    focus_confirmed(&response)
}

fn focus_confirmed(response: &str) -> bool {
    let Some((headers, _)) = response.split_once("\r\n\r\n") else {
        return false;
    };
    let mut lines = headers.lines();
    let mut status = lines.next().unwrap_or_default().split_ascii_whitespace();
    matches!(status.next(), Some("HTTP/1.0" | "HTTP/1.1"))
        && status.next() == Some("204")
        && lines.filter_map(|line| line.split_once(':'))
            .any(|(name, value)| name.eq_ignore_ascii_case("X-HomeLook-Focus") && value.trim() == "1")
}

pub fn prepare_focus_server() -> io::Result<(StdListener, Option<StdListener>, String)> {
    let sentinel = StdListener::bind(("127.0.0.1", 0))?;
    sentinel.set_nonblocking(true)?;
    let endpoint = InstancePort {
        port: sentinel.local_addr()?.port(),
        token: hex::encode(rand::random::<[u8; 32]>()),
    };
    let dir = instance_dir();
    let temp = dir.join("instance.port.tmp");
    fs::write(&temp, serde_json::to_vec(&endpoint)?)?;
    fs::rename(temp, dir.join("instance.port"))?;
    let handshake = bind_handshake().ok();
    Ok((sentinel, handshake, endpoint.token))
}

fn bind_handshake() -> io::Result<StdListener> {
    let listener = StdListener::bind(("0.0.0.0", HANDSHAKE_PORT))?;
    listener.set_nonblocking(true)?;
    Ok(listener)
}

pub fn start_focus_server(app: AppHandle, state: Arc<Mutex<HostManager>>, listener: StdListener) {
    tauri::async_runtime::spawn(async move {
        match TcpListener::from_std(listener) {
            Ok(listener) => serve_listener(app, state, listener, false).await,
            Err(error) => eprintln!("无法启动 HomeLook 唤醒服务: {error}"),
        }
    });
}

pub fn start_handshake_server(app: AppHandle, state: Arc<Mutex<HostManager>>, prebound: Option<StdListener>) {
    let host = state.clone();
    tauri::async_runtime::spawn(async move {
        if let Ok(mac) = tokio::task::spawn_blocking(wol::detect_primary_mac).await {
            host.lock().await.mac_address = mac;
        }
    });
    let lan_state = state.clone();
    tauri::async_runtime::spawn(async move {
        serve_lan_discovery(lan_state).await;
    });
    tauri::async_runtime::spawn(async move {
        let mut candidate = prebound;
        loop {
            let listener = candidate.take().map_or_else(bind_handshake, Ok).and_then(TcpListener::from_std);
            state.lock().await.handshake_bound = listener.is_ok();
            match listener {
                Ok(listener) => {
                    serve_listener(app.clone(), state.clone(), listener, true).await;
                    state.lock().await.handshake_bound = false;
                }
                Err(_) => sleep(Duration::from_secs(1)).await,
            }
        }
    });
}

async fn serve_lan_discovery(state: Arc<Mutex<HostManager>>) {
    let Ok(socket) = tokio::net::UdpSocket::bind(("0.0.0.0", crate::protocol::LAN_DISCOVERY_PORT)).await else {
        return;
    };
    let mut buf = [0u8; 128];
    loop {
        let Ok((len, src)) = socket.recv_from(&mut buf).await else {
            sleep(Duration::from_millis(100)).await;
            continue;
        };
        if len != 48 || &buf[..5] != b"HLAN1" || crate::protocol::is_fake_ip(src.ip()) {
            continue;
        }
        let (device_id, passcode, et_v4_port) = {
            let mgr = state.lock().await;
            if mgr.shutting_down || !mgr.config.host_enabled || mgr.host_status != "ready" {
                continue;
            }
            let Some(port) = mgr.easytier_ports.map(|p| p.v4).filter(|&p| p != 0) else {
                continue;
            };
            (mgr.config.device_id.clone(), mgr.config.passcode.clone(), port)
        };
        let Ok(creds) = derive_mesh_credentials(&device_id, &passcode) else {
            continue;
        };
        if let Some(nonce) = crate::protocol::verify_lan_probe(&buf[..len], &creds, unix_now()) {
            let ack = crate::protocol::build_lan_ack(&creds, &nonce, et_v4_port);
            let _ = socket.send_to(&ack, src).await;
        }
    }
}

async fn serve_listener(app: AppHandle, state: Arc<Mutex<HostManager>>, listener: TcpListener, handshake: bool) {
    loop {
        match listener.accept().await {
            Ok((mut socket, peer)) => {
                let (app, state) = (app.clone(), state.clone());
                tokio::spawn(async move {
                    let _ = serve_request(&app, &state, &mut socket, peer, handshake).await;
                });
            }
            Err(_) => sleep(Duration::from_millis(100)).await,
        }
    }
}

#[cfg(windows)]
pub fn lock_local_workstation() -> Result<(), String> {
    #[link(name = "user32")]
    extern "system" {
        fn LockWorkStation() -> i32;
    }
    if unsafe { LockWorkStation() } == 0 {
        Err("锁屏失败".into())
    } else {
        Ok(())
    }
}

#[cfg(target_os = "macos")]
pub fn lock_local_workstation() -> Result<(), String> {
    use std::ffi::{c_char, c_int, c_void};

    const RTLD_LAZY: c_int = 1;
    extern "C" {
        fn dlopen(path: *const c_char, mode: c_int) -> *mut c_void;
        fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
        fn dlclose(handle: *mut c_void) -> c_int;
    }

    unsafe {
        let path = c"/System/Library/PrivateFrameworks/login.framework/Versions/Current/login";
        let handle = dlopen(path.as_ptr(), RTLD_LAZY);
        if !handle.is_null() {
            let symbol = dlsym(handle, c"SACLockScreenImmediate".as_ptr());
            let result = if symbol.is_null() {
                None
            } else {
                // Call the symbol with its C ABI before unloading the framework.
                let lock_screen: unsafe extern "C" fn() -> i32 = std::mem::transmute(symbol);
                Some(lock_screen())
            };
            dlclose(handle);
            if result == Some(0) {
                return Ok(());
            }
        }
    }

    let cgsession = Path::new("/System/Library/CoreServices/Menu Extras/User.menu/Contents/Resources/CGSession");
    if cgsession.is_file()
        && std::process::Command::new(cgsession)
            .arg("-suspend")
            .status()
            .is_ok_and(|status| status.success())
    {
        return Ok(());
    }
    Err("macOS 锁屏失败，SACLockScreenImmediate 和 CGSession 均未成功".into())
}

#[cfg(not(any(windows, target_os = "macos")))]
pub fn lock_local_workstation() -> Result<(), String> {
    Err("当前系统暂不支持锁屏".into())
}

async fn read_request_head(mut reader: impl tokio::io::AsyncRead + Unpin) -> io::Result<Option<(Vec<u8>, usize)>> {
    let mut request = Vec::new();
    let mut chunk = [0; 1024];
    loop {
        let read = reader.read(&mut chunk).await?;
        if read == 0 {
            return Ok(None);
        }
        let start = request.len().saturating_sub(3);
        request.extend_from_slice(&chunk[..read]);
        if let Some(pos) = request[start..].windows(4).position(|end| end == b"\r\n\r\n") {
            let end = start + pos + 4;
            return Ok((end <= 8192).then_some((request, end)));
        }
        if request.len() >= 8192 {
            return Ok(None);
        }
    }
}

async fn serve_request(
    app: &AppHandle,
    state: &Arc<Mutex<HostManager>>,
    socket: &mut TcpStream,
    peer: SocketAddr,
    handshake: bool,
) -> io::Result<()> {
    let receive = read_request_head(&mut *socket);
    let Some((request, end)) = timeout(Duration::from_secs(5), receive).await.unwrap_or(Ok(None))? else {
        return Ok(());
    };
    let (head, prefix) = request.split_at(end);
    let Ok(request) = std::str::from_utf8(head) else {
        return respond(socket, "400 Bad Request", "", "").await;
    };
    let mut first = request.lines().next().unwrap_or_default().split_whitespace();
    let method = first.next();
    let uri = first.next().unwrap_or_default();
    let (path, query) = uri.split_once('?').unwrap_or((uri, ""));
    if handshake {
        if matches!((method, path), (Some("POST"), "/api/unlock")) {
            return serve_unlock(state, socket, query, request, prefix).await;
        }
        if path == "/api/unlock" {
            return respond(socket, "405 Method Not Allowed", "", "").await;
        }
        let action = match (method, path) {
            (Some("POST"), "/api/files/upload") => Some("file_upload"),
            (Some("GET"), "/api/clipboard/image") => Some("clipboard_image_get"),
            (Some("POST"), "/api/clipboard/image") => Some("clipboard_image_set"),
            (_, "/api/files/upload" | "/api/clipboard/image") => {
                return respond(socket, "405 Method Not Allowed", "", "").await;
            }
            _ => None,
        };
        if let Some(action) = action {
            return serve_transfer(state, socket, action, query, request, prefix).await;
        }
    }
    if method != Some("GET") {
        return respond(socket, "405 Method Not Allowed", "", "").await;
    }
    match path {
        "/api/focus" => {
            let focus = timeout(Duration::from_millis(220), serve_focus(app, state, peer, query)).await.unwrap_or(false);
            if focus {
                respond(socket, "204 No Content", "X-HomeLook-Focus: 1\r\n", "").await
            } else {
                respond(socket, "503 Service Unavailable", "", "").await
            }
        }
        "/api/handshake" if handshake => {
            match serve_handshake(state, query, issue_handshake_pin).await {
                Ok(payload) => {
                    let body = serde_json::to_string(&payload)?;
                    respond(socket, "200 OK", "Content-Type: application/json\r\n", &body).await
                }
                Err(status) => respond(socket, status, "", "").await,
            }
        }
        "/api/host-action" if handshake => {
            match serve_host_action(app, state, query).await {
                Ok(payload) => {
                    let body = payload.to_string();
                    respond(socket, "200 OK", "Content-Type: application/json\r\n", &body).await
                }
                Err(status) => respond(socket, status, "", "").await,
            }
        }
        _ => respond(socket, "404 Not Found", "", "").await,
    }
}

const MAX_CLIPBOARD_BYTES: usize = 16 * 1024 * 1024;
const MAX_UNLOCK_BODY_BYTES: usize = 512;
const BAD_REQUEST: &str = "400 Bad Request";
const TOO_LARGE: &str = "413 Payload Too Large";

// The protocol verifier's allowlist only covers /api/host-action. The binary and
// unlock POST routes use the same signer and window, with their own fixed actions.
fn verify_host_action(passcode: &str, action: &str, ts: u64, sig: &str, now: u64) -> bool {
    if !matches!(
        action,
        "file_upload" | "clipboard_image_get" | "clipboard_image_set" | "unlock_screen"
    ) {
        return verify_host_action_request(passcode, action, ts, sig, now);
    }
    if now.abs_diff(ts) > 120 {
        return false;
    }
    type Tag = hmac::digest::CtOutput<hmac::Hmac<Sha256>>;
    let mut actual = [0u8; 32];
    let mut expected = [0u8; 32];
    hex::decode_to_slice(sig, &mut actual).is_ok()
        && hex::decode_to_slice(crate::protocol::sign_host_action(passcode, action, ts), &mut expected).is_ok()
        && Tag::new(actual.into()) == Tag::new(expected.into())
}

struct UnlockRateLimiter {
    failed_at: VecDeque<Instant>,
}

impl UnlockRateLimiter {
    const WINDOW: Duration = Duration::from_secs(60);
    const MAX_FAILURES: usize = 5;

    const fn new() -> Self {
        Self { failed_at: VecDeque::new() }
    }

    fn is_limited(&mut self, now: Instant) -> bool {
        while let Some(&ts) = self.failed_at.front() {
            if now.saturating_duration_since(ts) > Self::WINDOW {
                self.failed_at.pop_front();
            } else {
                break;
            }
        }
        self.failed_at.len() >= Self::MAX_FAILURES
    }

    fn record_failure(&mut self, now: Instant) {
        let _ = self.is_limited(now);
        self.failed_at.push_back(now);
    }

    fn clear(&mut self) {
        self.failed_at.clear();
    }
}

fn unlock_rate_limiter() -> &'static std::sync::Mutex<UnlockRateLimiter> {
    static LIMITER: OnceLock<std::sync::Mutex<UnlockRateLimiter>> = OnceLock::new();
    LIMITER.get_or_init(|| std::sync::Mutex::new(UnlockRateLimiter::new()))
}

fn parse_unlock_password(bytes: &[u8]) -> Option<String> {
    let parsed: Value = serde_json::from_slice(bytes).ok()?;
    let password = parsed["password"].as_str()?;
    if password.is_empty() || password.len() > 256 || password.contains('\0') {
        return None;
    }
    Some(password.to_string())
}

async fn read_unlock_password(
    socket: &mut TcpStream,
    request: &str,
    prefix: &[u8],
) -> Result<String, &'static str> {
    let (length, _, expect_continue) = transfer_headers(request, MAX_UNLOCK_BODY_BYTES)?;
    if prefix.len() > length {
        return Err(BAD_REQUEST);
    }
    if expect_continue {
        socket.write_all(b"HTTP/1.1 100 Continue\r\n\r\n").await.map_err(|_| BAD_REQUEST)?;
    }
    let mut body = AsyncReadExt::chain(prefix, &mut *socket);
    let mut buf = vec![0u8; length];
    timeout(Duration::from_secs(5), body.read_exact(&mut buf))
        .await
        .map_err(|_| "408 Request Timeout")?
        .map_err(|_| BAD_REQUEST)?;
    parse_unlock_password(&buf).ok_or(BAD_REQUEST)
}

async fn handle_unlock_attempt(password: String, target_user: Option<String>) -> (&'static str, Value) {
    static UNLOCK_LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    let _serial = UNLOCK_LOCK.get_or_init(|| Mutex::new(())).lock().await;
    if unlock_rate_limiter().lock().unwrap_or_else(|e| e.into_inner()).is_limited(Instant::now()) {
        return (
            "429 Too Many Requests",
            json!({
                "ok": false,
                "unlocked": false,
                "screen_locked": true,
                "error": "密码错误次数过多，请 1 分钟后重试",
            }),
        );
    }
    let prelogin = target_user.is_some();
    let outcome = tokio::task::spawn_blocking(move || {
        crate::native_ui::unlock_macos_screen(&password, target_user.as_deref())
    })
    .await
    .unwrap_or_else(|e| crate::native_ui::UnlockOutcome::Failed(format!("解锁任务异常: {e}")));

    match outcome {
        crate::native_ui::UnlockOutcome::Unlocked => {
            unlock_rate_limiter().lock().unwrap_or_else(|e| e.into_inner()).clear();
            (
                "200 OK",
                json!({
                    "ok": true,
                    "unlocked": true,
                    "screen_locked": false,
                    "prelogin_handoff": prelogin,
                }),
            )
        }
        crate::native_ui::UnlockOutcome::WrongPassword => {
            unlock_rate_limiter()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .record_failure(Instant::now());
            (
                "200 OK",
                json!({
                    "ok": false,
                    "unlocked": false,
                    "wrong_password": true,
                    "screen_locked": true,
                    "error": "密码错误，请重试",
                }),
            )
        }
        crate::native_ui::UnlockOutcome::Failed(error) => (
            "200 OK",
            json!({
                "ok": false,
                "unlocked": false,
                "screen_locked": crate::native_ui::is_screen_locked() || prelogin,
                "error": error,
            }),
        ),
    }
}

async fn serve_unlock(
    state: &Arc<Mutex<HostManager>>,
    socket: &mut TcpStream,
    query: &str,
    request: &str,
    prefix: &[u8],
) -> io::Result<()> {
    const JSON: &str = "Content-Type: application/json\r\nCache-Control: no-store\r\n";
    let authorized = {
        let mgr = state.lock().await;
        authorize_transfer(&mgr, "unlock_screen", query).is_ok()
    };
    if !authorized {
        return respond(socket, "401 Unauthorized", "", "").await;
    }
    let password = match read_unlock_password(socket, request, prefix).await {
        Ok(pw) => pw,
        Err(status) => return respond(socket, status, "", "").await,
    };
    let (status, payload) = handle_unlock_attempt(password, None).await;
    respond(socket, status, JSON, &payload.to_string()).await
}

fn authorize_transfer(mgr: &HostManager, action: &str, query: &str) -> Result<Option<String>, &'static str> {
    let (mut ts, mut sig, mut name) = (None, None, None);
    for (key, value) in url::form_urlencoded::parse(query.as_bytes()) {
        match key.as_ref() {
            "ts" => ts = value.parse::<u64>().ok(),
            "sig" => sig = Some(value),
            "name" => name = Some(value.into_owned()),
            _ => {}
        }
    }
    if !mgr.config.host_enabled || mgr.shutting_down
        || mgr.session_has_ended(parse_session_param(query))
        || !ts.zip(sig).is_some_and(|(ts, sig)| {
            verify_host_action(&mgr.config.passcode, action, ts, &sig, unix_now())
        })
    {
        return Err("401 Unauthorized");
    }
    if action == "file_upload" && name.as_deref().is_none_or(str::is_empty) {
        return Err(BAD_REQUEST);
    }
    Ok(name)
}

fn transfer_headers(request: &str, limit: usize) -> Result<(usize, Option<&str>, bool), &'static str> {
    let (mut length, mut sha256, mut expect_continue) = (None, None, false);
    for line in request.lines().skip(1).take_while(|line| !line.is_empty()) {
        let (key, value) = line.split_once(':').ok_or(BAD_REQUEST)?;
        let value = value.trim();
        match key.trim().to_ascii_lowercase().as_str() {
            "content-length" if length.is_none() && value.bytes().all(|b| b.is_ascii_digit()) => {
                length = Some(value.parse::<usize>().map_err(|_| BAD_REQUEST)?);
            }
            "x-homelook-sha256" if sha256.is_none() => sha256 = Some(value),
            "content-length" | "x-homelook-sha256" | "transfer-encoding" => return Err(BAD_REQUEST),
            "expect" if value.eq_ignore_ascii_case("100-continue") => expect_continue = true,
            "expect" => return Err("417 Expectation Failed"),
            _ => {}
        }
    }
    let length = length.ok_or("411 Length Required")?;
    if length > limit {
        return Err(TOO_LARGE);
    }
    Ok((length, sha256, expect_continue))
}

async fn serve_transfer(
    state: &Arc<Mutex<HostManager>>,
    socket: &mut TcpStream,
    action: &str,
    query: &str,
    request: &str,
    prefix: &[u8],
) -> io::Result<()> {
    const JSON: &str = "Content-Type: application/json\r\nCache-Control: no-store\r\n";
    static SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(4);
    let authorized = {
        let mgr = state.lock().await;
        authorize_transfer(&mgr, action, query)
    };
    let name = match authorized {
        Ok(name) => name,
        Err(status) => return respond(socket, status, "", "").await,
    };
    let Ok(_slot) = SLOTS.try_acquire() else {
        return respond(socket, "429 Too Many Requests", "", "").await;
    };
    if action == "clipboard_image_get" {
        return match clipboard_png(None).await {
            Ok(png) if png.is_empty() => respond(socket, "204 No Content", "", "").await,
            Ok(png) => respond_bytes(socket, "200 OK", "Content-Type: image/png\r\nCache-Control: no-store\r\n", &png).await,
            Err(status) => respond(socket, status, "", "").await,
        };
    }
    let upload = action == "file_upload";
    let limit = if upload { transfer::MAX_UPLOAD_BYTES } else { MAX_CLIPBOARD_BYTES };
    let (length, hash, expect_continue) = match transfer_headers(request, limit) {
        Ok(fields) => fields,
        Err(status) => return respond(socket, status, "", "").await,
    };
    if prefix.len() > length {
        return respond(socket, BAD_REQUEST, "", "").await;
    }
    if expect_continue {
        socket.write_all(b"HTTP/1.1 100 Continue\r\n\r\n").await?;
    }
    // The final header read may also have received arbitrary binary body bytes.
    let mut body = AsyncReadExt::chain(prefix, &mut *socket);
    if upload {
        let Some(dir) = dirs::download_dir() else {
            return respond(socket, "503 Service Unavailable", "", "").await;
        };
        let save = transfer::save_uploaded_file(&dir, name.as_deref().unwrap_or_default(), body, length, hash);
        match timeout(Duration::from_secs(600), save).await {
            Ok(Ok(saved)) => {
                let mut payload = serde_json::to_value(saved)?;
                payload["ok"] = json!(true);
                respond(socket, "200 OK", JSON, &payload.to_string()).await
            }
            Ok(Err(e)) => {
                let status = match e.kind() {
                    io::ErrorKind::InvalidInput | io::ErrorKind::UnexpectedEof => BAD_REQUEST,
                    io::ErrorKind::InvalidData => "422 Unprocessable Entity",
                    _ => "500 Internal Server Error",
                };
                respond(socket, status, "", "").await
            }
            Err(_) => respond(socket, "408 Request Timeout", "", "").await,
        }
    } else {
        let mut png = vec![0; length];
        match timeout(Duration::from_secs(30), body.read_exact(&mut png)).await {
            Ok(Ok(_)) => {}
            Ok(Err(_)) => return respond(socket, BAD_REQUEST, "", "").await,
            Err(_) => return respond(socket, "408 Request Timeout", "", "").await,
        }
        match clipboard_png(Some(png)).await {
            Ok(_) => respond(socket, "200 OK", JSON, r#"{"ok":true}"#).await,
            Err(status) => respond(socket, status, "", "").await,
        }
    }
}

#[cfg(windows)]
fn clipboard_command(write: bool) -> Command {
    // Use the STA clipboard API and binary standard streams. No user data is
    // interpolated into the command or passed through a text encoding.
    const SET: &str = r#"
        $stream = [IO.MemoryStream]::new()
        [Console]::OpenStandardInput().CopyTo($stream)
        $stream.Position = 0
        $image = [Drawing.Image]::FromStream($stream)
        $stream.Position = 0
        $data = [Windows.Forms.DataObject]::new()
        $data.SetImage($image)
        $data.SetData('PNG', $false, $stream)
        [Windows.Forms.Clipboard]::SetDataObject($data, $true)
    "#;
    const GET: &str = r#"
        $stream = [Windows.Forms.Clipboard]::GetData('PNG')
        if ($stream -isnot [IO.MemoryStream]) {
            $image = [Windows.Forms.Clipboard]::GetImage()
            if ($null -eq $image) { exit 0 }
            $stream = [IO.MemoryStream]::new()
            $image.Save($stream, [Drawing.Imaging.ImageFormat]::Png)
        }
        $stream.WriteTo([Console]::OpenStandardOutput())
    "#;
    let mut cmd = Command::new("powershell.exe");
    cmd.args(["-NoProfile", "-NonInteractive", "-STA", "-Command"])
        .arg(format!("$ErrorActionPreference='Stop'; Add-Type -AssemblyName System.Windows.Forms,System.Drawing; {}",
            if write { SET } else { GET }));
    cmd
}

#[cfg(target_os = "macos")]
fn clipboard_command(write: bool) -> Command {
    let script = if write {
        r#"const data = $.NSFileHandle.fileHandleWithStandardInput.readDataToEndOfFile;
           pb.clearContents;
           if (!pb.setDataForType(data, $.NSPasteboardTypePNG)) throw Error("pasteboard");"#
    } else {
        r#"let data = pb.dataForType($.NSPasteboardTypePNG);
           if (!data) {
               const tiff = pb.dataForType($.NSPasteboardTypeTIFF);
               if (tiff) data = $.NSBitmapImageRep.imageRepWithData(tiff).representationUsingTypeProperties(4, $({}));
           }
           if (data) $.NSFileHandle.fileHandleWithStandardOutput.writeData(data);"#
    };
    let mut cmd = Command::new("/usr/bin/osascript");
    cmd.args(["-l", "JavaScript", "-e"])
        .arg(format!("ObjC.import('AppKit'); const pb = $.NSPasteboard.generalPasteboard; {script}"));
    cmd
}

#[cfg(not(any(windows, target_os = "macos")))]
fn clipboard_command(write: bool) -> Command {
    if std::env::var_os("WAYLAND_DISPLAY").is_some() {
        let mut cmd = Command::new(if write { "wl-copy" } else { "wl-paste" });
        cmd.args(["--type", "image/png"]);
        if !write {
            cmd.arg("--no-newline");
        }
        cmd
    } else {
        let mut cmd = Command::new("xclip");
        cmd.args(["-selection", "clipboard", "-t", "image/png", if write { "-i" } else { "-o" }]);
        cmd
    }
}

fn png_dimensions_allowed(bytes: &[u8]) -> bool {
    if !bytes.starts_with(b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR") || bytes.len() < 33 {
        return false;
    }
    let width = u32::from_be_bytes(bytes[16..20].try_into().unwrap());
    let height = u32::from_be_bytes(bytes[20..24].try_into().unwrap());
    // Limit decoded memory before passing compressed input to an image decoder.
    width > 0 && height > 0 && u64::from(width) * u64::from(height) <= 32 * 1024 * 1024
}

async fn clipboard_png(input: Option<Vec<u8>>) -> Result<Vec<u8>, &'static str> {
    use std::process::Stdio;
    const FAILED: &str = "503 Service Unavailable";
    const INVALID: &str = "415 Unsupported Media Type";
    let mut cmd = clipboard_command(input.is_some());
    configure_hidden_command(&mut cmd);
    cmd.kill_on_drop(true).stderr(Stdio::null());
    if input.is_some() {
        cmd.stdin(Stdio::piped()).stdout(Stdio::null());
    } else {
        cmd.stdin(Stdio::null()).stdout(Stdio::piped());
    }
    timeout(Duration::from_secs(10), async {
        let mut output = Vec::new();
        if let Some(png) = input {
            if png.len() > MAX_CLIPBOARD_BYTES {
                return Err(TOO_LARGE);
            }
            let png = tokio::task::spawn_blocking(move || {
                if !png_dimensions_allowed(&png) || tauri::image::Image::from_bytes(&png).is_err() {
                    return Err(INVALID);
                }
                Ok(png)
            }).await.map_err(|_| FAILED)??;
            let mut child = cmd.spawn().map_err(|_| FAILED)?;
            let mut stdin = child.stdin.take().ok_or(FAILED)?;
            stdin.write_all(&png).await.map_err(|_| FAILED)?;
            drop(stdin);
            if !child.wait().await.map_err(|_| FAILED)?.success() {
                return Err(FAILED);
            }
        } else {
            let mut child = cmd.spawn().map_err(|_| FAILED)?;
            child.stdout.take().ok_or(FAILED)?.take(MAX_CLIPBOARD_BYTES as u64 + 1)
                .read_to_end(&mut output).await.map_err(|_| FAILED)?;
            if output.len() > MAX_CLIPBOARD_BYTES {
                return Err(TOO_LARGE);
            }
            if !child.wait().await.map_err(|_| FAILED)?.success() {
                return Err(FAILED);
            }
            if !output.is_empty() && !png_dimensions_allowed(&output) {
                return Err(INVALID);
            }
        }
        Ok(output)
    }).await.map_err(|_| "504 Gateway Timeout")?
}

fn host_action_payload(locked: bool, outcome: crate::native_ui::PrivacyCurtainOutcome) -> Value {
    json!({
        "ok": true,
        "locked": locked,
        "screen_locked": crate::native_ui::is_screen_locked(),
        "curtain_active": outcome.curtain_active,
        "curtain_desired": outcome.curtain_desired,
        "backup_ready": outcome.backup_ready,
        "topology_restored": outcome.topology_restored,
        "layout_complete": outcome.layout_complete,
        "privacy_gen": outcome.privacy_gen,
        "physicalExcluded": crate::native_ui::is_physical_exclusion_verified(),
    })
}

async fn respond(socket: &mut TcpStream, status: &str, headers: &str, body: &str) -> io::Result<()> {
    respond_bytes(socket, status, headers, body.as_bytes()).await
}

async fn respond_bytes(socket: &mut TcpStream, status: &str, headers: &str, body: &[u8]) -> io::Result<()> {
    let response = format!("HTTP/1.1 {status}\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n", body.len());
    timeout(Duration::from_secs(5), async {
        socket.write_all(response.as_bytes()).await?;
        socket.write_all(body).await
    })
        .await
        .map_err(|_| io::Error::from(io::ErrorKind::TimedOut))?
}

async fn serve_focus(app: &AppHandle, state: &Arc<Mutex<HostManager>>, peer: SocketAddr, query: &str) -> bool {
    let (authorized, restore_lease_id) = {
        let mgr = state.lock().await;
        let authorized = !mgr.shutting_down && peer.ip().is_loopback() && query.strip_prefix("token=") == Some(mgr.focus_token.as_str());
        let restore_lease_id = (authorized && crate::native_ui::is_physical_display_excluded())
            .then(|| mgr.vdd_lease_id.clone().or_else(|| mgr.vdd_pending_release.clone()))
            .flatten();
        (authorized, restore_lease_id)
    };
    if !authorized {
        return false;
    }
    if let Some(lease_id) = restore_lease_id {
        if let Ok(Ok(status)) = tokio::task::spawn_blocking(move || {
            crate::vdd_client::set_physical_excluded(lease_id, false)
        })
        .await
        {
            if !status.physical_excluded {
                crate::native_ui::set_physical_exclusion_state(false, false);
            }
        }
    }
    let (sent, received) = tokio::sync::oneshot::channel();
    let handle = app.clone();
    if app.run_on_main_thread(move || {
        crate::native_ui::clear_privacy_curtain_sync();
        let _ = sent.send(crate::tray::focus_main_window(&handle));
    }).is_err() {
        return false;
    }
    received.await.unwrap_or(false)
}

#[cfg(any(windows, test))]
fn is_virtual_display(id: &str, description: &str) -> bool {
    let id = id.to_ascii_uppercase();
    let description = description.to_ascii_uppercase();
    id.split(['\\', '#']).any(|part| part == "MTT1337")
        || id.contains("RDPIDD")
        || id.contains("VIRTUAL")
        || ["VIRTUAL", "REMOTE DISPLAY", "SPACEDESK", "MTTVDD"]
            .iter()
            .any(|name| description.contains(name))
}

#[cfg(windows)]
fn count_active_physical_displays() -> usize {
    const DISPLAY_DEVICE_ACTIVE: u32 = 1;
    const DISPLAY_DEVICE_MIRRORING_DRIVER: u32 = 8;
    const DISPLAY_DEVICE_REMOTE: u32 = 0x0400_0000;
    const EDD_GET_DEVICE_INTERFACE_NAME: u32 = 1;

    #[repr(C)]
    struct DisplayDevice {
        size: u32,
        name: [u16; 32],
        description: [u16; 128],
        flags: u32,
        id: [u16; 128],
        key: [u16; 128],
    }

    #[link(name = "user32")]
    extern "system" {
        fn EnumDisplayDevicesW(
            adapter: *const u16,
            index: u32,
            device: *mut DisplayDevice,
            flags: u32,
        ) -> i32;
    }

    fn devices(adapter: Option<&DisplayDevice>) -> impl Iterator<Item = DisplayDevice> + '_ {
        (0..).map_while(move |index| {
            let mut device: DisplayDevice = unsafe { std::mem::zeroed() };
            device.size = std::mem::size_of::<DisplayDevice>() as u32;
            let (name, flags) = match adapter {
                Some(adapter) => (adapter.name.as_ptr(), EDD_GET_DEVICE_INTERFACE_NAME),
                None => (std::ptr::null(), 0),
            };
            (unsafe { EnumDisplayDevicesW(name, index, &mut device, flags) } != 0)
                .then_some(device)
        })
        .filter(|device| {
            let text = |s: &[u16]| {
                String::from_utf16_lossy(&s[..s.iter().position(|&c| c == 0).unwrap_or(s.len())])
            };
            device.flags & DISPLAY_DEVICE_ACTIVE != 0
                && device.flags & (DISPLAY_DEVICE_MIRRORING_DRIVER | DISPLAY_DEVICE_REMOTE) == 0
                && !is_virtual_display(&text(&device.id), &text(&device.description))
        })
    }

    // An attached adapter alone does not imply that its panel is active (e.g. a closed lid).
    devices(None).map(|adapter| devices(Some(&adapter)).count()).sum()
}

async fn enter_vdd(
    state: &Arc<Mutex<HostManager>>,
    req_session: Option<&str>,
    width: u32,
    height: u32,
    refresh_hz: u32,
    scale_percent: u32,
) -> Result<Value, String> {
    let (generation, owner_session) = {
        #[cfg_attr(not(target_os = "macos"), allow(unused_mut))]
        let mut mgr = state.lock().await;
        let owner_session = mgr.authorized_vdd_session(req_session)?.map(str::to_owned);
        if !crate::vdd_client::is_supported() && !crate::native_ui::is_macos_vdd_supported() {
            return Err("当前系统不支持虚拟显示器服务".into());
        }
        if mgr.shutting_down || mgr.host_status != "ready" {
            return Err("被控服务尚未就绪".into());
        }
        #[cfg(target_os = "macos")]
        mgr.cancel_active_vdd_lease();
        (mgr.lifecycle_generation, owner_session)
    };
    #[cfg(target_os = "macos")]
    {
        let layout = tokio::task::spawn_blocking(move || {
            crate::native_ui::macos_vdd_enter(width, height, refresh_hz, scale_percent)
        })
        .await
        .map_err(|error| error.to_string())??;
        let mut mgr = state.lock().await;
        if mgr.shutting_down || mgr.lifecycle_generation != generation {
            let _ = tokio::task::spawn_blocking(crate::native_ui::macos_vdd_exit).await;
            return Err("被控服务状态已更新".into());
        }
        let lease_id = hex::encode(rand::random::<[u8; 16]>());
        mgr.vdd_lease_id = Some(lease_id.clone());
        mgr.vdd_lease_owner_session = owner_session;
        mgr.vdd_pending_release = None;
        return Ok(json!({
            "ok": true,
            "virtual_active": true,
            "hidpi": true,
            "lease_id": lease_id,
            "width": layout.base_width,
            "height": layout.base_height,
            "refresh_hz": layout.refresh_hz,
            "scale_percent": layout.scale_percent,
            "logical_width": layout.logical_width,
            "logical_height": layout.logical_height,
            "pixel_width": layout.pixel_width,
            "pixel_height": layout.pixel_height,
        }));
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = scale_percent;
        acquire_vdd_lease(state, generation, owner_session, width, height, refresh_hz).await
    }
}

fn append_vdd_diagnostic(base_dir: &Path, line: &str) {
    use std::io::Write;
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    if let Ok(mut file) = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(base_dir.join("vdd.log"))
    {
        let _ = writeln!(file, "[{ts}] {line}");
    }
}

// Both manual entry and cold start hold curtain_action_lock until the lease is tracked.
async fn acquire_vdd_lease(
    state: &Arc<Mutex<HostManager>>,
    generation: u64,
    owner_session: Option<String>,
    width: u32,
    height: u32,
    refresh_hz: u32,
) -> Result<Value, String> {
    let owner_pid = std::process::id();
    tokio::task::spawn_blocking(ensure_vdd_connection)
        .await
        .map_err(|error| error.to_string())??;
    let lease_id = {
        let mut mgr = state.lock().await;
        if mgr.shutting_down || mgr.lifecycle_generation != generation {
            return Err("被控服务状态已更新".into());
        }
        if let Some(cancel) = mgr.vdd_heartbeat_cancel.take() {
            let _ = cancel.send(true);
        }
        mgr.vdd_lease_id
            .clone()
            .unwrap_or_else(|| hex::encode(rand::random::<[u8; 16]>()))
    };
    let acquire_id = lease_id.clone();
    // The pipe client bounds each RPC. Wait for acquire to finish before sending cleanup.
    let acquired = tokio::task::spawn_blocking(move || {
        crate::vdd_client::acquire(
            acquire_id,
            owner_pid,
            width,
            height,
            refresh_hz,
            DEFAULT_LEASE_TTL_SECS,
        )
    })
    .await
    .map_err(|error| error.to_string())
    .and_then(|result| result);

    let mut mgr = state.lock().await;
    let result = acquired.and_then(|status| {
        if mgr.shutting_down || mgr.lifecycle_generation != generation {
            return Err("被控服务状态已更新".into());
        }
        if !status.virtual_active || status.active_lease_id.as_deref() != Some(lease_id.as_str()) {
            return Err("虚拟显示器未激活".into());
        }
        Ok(status)
    });
    match result {
        Ok(status) => {
            mgr.set_vdd_capabilities(true, Some(status.mttvdd_installed));
        }
        Err(error) => {
            append_vdd_diagnostic(&mgr.app_data_dir, &format!("acquire {width}x{height}@{refresh_hz} failed: {error}"));
            if error.contains("another VDD lease is active") || error.contains("owned by another process") {
                return Err(error);
            }
            mgr.vdd_pending_release = Some(lease_id);
            return match mgr.release_active_vdd_lease().await {
                Ok(()) => Err(error),
                Err(cleanup) => Err(format!("{error}；释放虚拟显示器失败: {cleanup}")),
            };
        }
    }
    let (cancel, rx) = watch::channel(false);
    mgr.vdd_lease_id = Some(lease_id.clone());
    mgr.vdd_lease_owner_session = owner_session;
    mgr.vdd_heartbeat_cancel = Some(cancel);
    crate::native_ui::set_virtual_workspace_guard(Some(lease_id.clone()));
    crate::native_ui::pulse_display_keep_awake();
    tokio::spawn(heartbeat_vdd(
        Arc::downgrade(state),
        lease_id.clone(),
        owner_pid,
        rx,
    ));
    Ok(json!({
        "ok": true,
        "virtual_active": true,
        "lease_id": lease_id,
        "width": width,
        "height": height,
        "refresh_hz": refresh_hz,
    }))
}

async fn heartbeat_vdd(
    state: Weak<Mutex<HostManager>>,
    lease_id: String,
    owner_pid: u32,
    mut cancel: watch::Receiver<bool>,
) {
    let first_tick = tokio::time::Instant::now() + VDD_HEARTBEAT_INTERVAL;
    let mut ticks = tokio::time::interval_at(first_tick, VDD_HEARTBEAT_INTERVAL);

    loop {
        tokio::select! {
            biased;
            _ = cancel.changed() => return,
            _ = ticks.tick() => {}
        }

        // Keep attached physical displays out of idle DP Deep Sleep while virtual streaming runs.
        crate::native_ui::pulse_display_keep_awake();

        let heartbeat_lease_id = lease_id.clone();
        let heartbeat = tokio::task::spawn_blocking(move || {
            crate::vdd_client::heartbeat(heartbeat_lease_id, owner_pid, DEFAULT_LEASE_TTL_SECS)
        })
        .await;
        let heartbeat = match heartbeat {
            Ok(heartbeat) => heartbeat,
            Err(error) => {
                eprintln!("虚拟显示器租约续期失败: {error}");
                continue;
            }
        };
        if !vdd_heartbeat_lost_lease(&lease_id, heartbeat) {
            continue;
        }

        if let Some(state) = state.upgrade() {
            let mut mgr = state.lock().await;
            if mgr.vdd_lease_id.as_deref() == Some(lease_id.as_str()) {
                mgr.vdd_lease_id = None;
                mgr.vdd_lease_owner_session = None;
                mgr.vdd_heartbeat_cancel = None;
                crate::native_ui::set_physical_exclusion_state(false, false);
                crate::native_ui::set_virtual_workspace_guard(None);
            }
        }
        break;
    }
}

fn vdd_heartbeat_lost_lease(lease_id: &str, heartbeat: Result<VddStatus, String>) -> bool {
    match heartbeat {
        Ok(status) => !status.virtual_active || status.active_lease_id.as_deref() != Some(lease_id),
        Err(error) => {
            eprintln!("虚拟显示器租约续期失败: {error}");
            // The pipe client returns transport errors and service rejections as strings.
            let retryable_prefixes = [
                "连接 ",
                "发送虚拟显示器请求失败: ",
                "读取虚拟显示器响应失败: ",
                "虚拟显示器响应无效: ",
                "read VDD request: ",
            ];
            !retryable_prefixes.iter().any(|prefix| error.starts_with(*prefix))
                && !matches!(
                    error.as_str(),
                    "虚拟显示器请求写入不完整"
                        | "虚拟显示器响应提前结束"
                        | "虚拟显示器响应过长"
                        | "VDD pipe request timed out"
                )
        }
    }
}

fn vdd_fallback(error: String) -> Value {
    json!({ "ok": false, "virtual_active": false, "fallback": "physical", "error": error })
}

fn parse_session_param(query: &str) -> Option<&str> {
    query
        .split('&')
        .filter_map(|pair| pair.strip_prefix("session="))
        .last()
        .filter(|session| {
            (1..=64).contains(&session.len())
                && session
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
        })
}

#[derive(Debug, PartialEq, Eq)]
enum SessionEndDecision {
    Ignore,
    Apply {
        disable_gen: Option<u64>,
        allow_lock: bool,
    },
}

fn evaluate_session_end(
    req_session: Option<&str>,
    was_live: bool,
    named_sessions_live: bool,
    legacy_sessions_remaining: bool,
    was_curtain_owner: bool,
    other_curtain_owners_remaining: bool,
    expected_gen: Option<u64>,
) -> SessionEndDecision {
    if other_curtain_owners_remaining
        || (!was_live && (!was_curtain_owner || (req_session.is_none() && named_sessions_live)))
    {
        return SessionEndDecision::Ignore;
    }
    let other_sessions_live = named_sessions_live || legacy_sessions_remaining;
    SessionEndDecision::Apply {
        disable_gen: if was_curtain_owner || !other_sessions_live {
            None
        } else {
            expected_gen.filter(|&generation| generation > 0)
        },
        allow_lock: !other_sessions_live,
    }
}

struct SessionEnd {
    should_lock: bool,
    disable_gen: Option<u64>,
    handshake_gen_to_clear: Option<u64>,
    was_live: bool,
    owner_gen: Option<u64>,
    evicted_ended_session: Option<String>,
}

impl HostManager {
    fn release_curtain_owner(&mut self, req_session: Option<&str>) -> Option<u64> {
        if let Some(sid) = req_session {
            let index = self
                .curtain_owner_sessions
                .iter()
                .position(|(owner, _)| owner == sid)?;
            Some(self.curtain_owner_sessions.remove(index).1)
        } else {
            self.legacy_curtain_owner.take()
        }
    }

    fn prepare_manual_privacy_disable(
        &mut self,
        req_session: Option<&str>,
        expected_gen: Option<u64>,
        current_native_gen: u64,
    ) -> Option<PrivacyAction> {
        let owner_gen = match req_session {
            Some(sid) => self
                .curtain_owner_sessions
                .iter()
                .find_map(|(owner, generation)| (owner == sid).then_some(*generation)),
            None => self.legacy_curtain_owner,
        };
        if expected_gen
            .zip(owner_gen)
            .is_some_and(|(requested, recorded)| recorded > 0 && requested != recorded)
        {
            return None;
        }
        self.release_curtain_owner(req_session);
        if !self.curtain_owner_sessions.is_empty() || self.legacy_curtain_owner.is_some() {
            return None;
        }
        let disable_gen = if owner_gen.is_some() {
            // Another owner may have advanced the native generation since this owner enabled it.
            (current_native_gen > 0).then_some(current_native_gen)
        } else {
            expected_gen
        };
        Some(PrivacyAction::Disable(disable_gen))
    }

    fn prepare_session_end(
        &mut self,
        req_session: Option<&str>,
        expected_gen: Option<u64>,
    ) -> Option<SessionEnd> {
        let owner_gen = self.release_curtain_owner(req_session);
        let mut evicted_ended_session = None;
        let was_live = if let Some(sid) = req_session {
            let previous_live_count = self.live_sessions.len();
            self.live_sessions.retain(|(session, _)| session != sid);
            self.active_remote_session = self.live_sessions.last().map(|(session, _)| session.clone());
            if !self.ended_sessions.iter().any(|session| session == sid) {
                if self.ended_sessions.len() == MAX_ENDED_SESSIONS {
                    evicted_ended_session = self.ended_sessions.pop_front();
                }
                self.ended_sessions.push_back(sid.to_string());
            }
            self.live_sessions.len() < previous_live_count
        } else {
            self.legacy_session_seen_at.take().is_some()
        };
        // The display owner may leave while another session still owns the curtain.
        if was_live && self.vdd_lease_owner_session.as_deref() == req_session {
            self.cancel_active_vdd_lease();
        }
        let SessionEndDecision::Apply {
            disable_gen,
            allow_lock,
        } = evaluate_session_end(
            req_session,
            was_live,
            !self.live_sessions.is_empty(),
            self.legacy_session_seen_at.is_some(),
            owner_gen.is_some(),
            !self.curtain_owner_sessions.is_empty() || self.legacy_curtain_owner.is_some(),
            expected_gen,
        ) else {
            return None;
        };
        if allow_lock {
            self.queue_disconnect();
        }
        Some(SessionEnd {
            should_lock: allow_lock && self.config.auto_lock_on_disconnect,
            disable_gen,
            handshake_gen_to_clear: allow_lock.then_some(self.handshake_generation),
            was_live,
            owner_gen,
            evicted_ended_session,
        })
    }

    fn rollback_failed_session_end(&mut self, req_session: Option<&str>, end: SessionEnd) {
        let now = Instant::now();
        if end.handshake_gen_to_clear == Some(self.handshake_generation) {
            self.pending_disconnect = None;
        }
        if let Some(sid) = req_session {
            self.ended_sessions.retain(|session| session != sid);
            if let Some(evicted) = end.evicted_ended_session {
                self.ended_sessions.push_front(evicted);
            }
            if end.was_live || end.owner_gen.is_some() {
                self.refresh_live_session(sid, now);
            }
        } else if end.was_live {
            self.legacy_session_seen_at = Some(now);
        }
        if let Some(owner_gen) = end.owner_gen {
            self.set_curtain_owner(req_session.map(str::to_string), owner_gen);
        }
    }

    fn can_retry_session_end_lock(&mut self, expected_handshake_gen: u64) -> bool {
        self.prune_stale_live_sessions(Instant::now());
        self.config.auto_lock_on_disconnect
            && self.live_sessions.is_empty()
            && self.legacy_session_seen_at.is_none()
            && expected_handshake_gen == self.handshake_generation
    }

    fn finish_session_end(&mut self, session_end: SessionEnd, curtain_disabled: bool) {
        if session_end.handshake_gen_to_clear == Some(self.handshake_generation)
            && self.live_sessions.is_empty()
            && self.legacy_session_seen_at.is_none()
        {
            self.clear_remote_session();
        } else if session_end.handshake_gen_to_clear.is_none() || curtain_disabled {
            self.clear_curtain_owner();
        }
    }
}

fn should_abort_on_lock_failure(should_lock: bool, locked: bool) -> bool {
    should_lock && !locked
}

async fn try_lock_workstation() -> bool {
    matches!(tokio::task::spawn_blocking(lock_local_workstation).await, Ok(Ok(())))
}

fn should_clear_curtain_owner_on_disable(outcome: &crate::native_ui::PrivacyCurtainOutcome) -> bool {
    !outcome.curtain_active && !outcome.curtain_desired
}

async fn serve_host_action(
    app: &AppHandle,
    state: &Arc<Mutex<HostManager>>,
    query: &str,
) -> Result<Value, &'static str> {
    let mut action = None;
    let mut ts = None;
    let mut sig = None;
    let req_session = parse_session_param(query);
    for (key, value) in query.split('&').filter_map(|pair| pair.split_once('=')) {
        match key {
            "action" => action = Some(value),
            "ts" => ts = value.parse::<u64>().ok(),
            "sig" => sig = Some(value),
            _ => {}
        }
    }
    let (Some(action), Some(ts), Some(sig)) = (action, ts, sig) else {
        return Err("401 Unauthorized");
    };
    let parsed_action = parse_host_action(action);
    // Serialize display changes with privacy operations and session teardown.
    let _curtain_action = if matches!(
        parsed_action,
        Ok(HostAction::LockScreen | HostAction::SessionEndGen(_) | HostAction::Privacy(_)
            | HostAction::VddEnter { .. } | HostAction::VddExit
            | HostAction::VddExcludePhysical | HostAction::VddRestorePhysical)
    ) {
        let lock = state.lock().await.curtain_action_lock.clone();
        Some(lock.lock_owned().await)
    } else {
        None
    };
    let (locked, privacy_action, session_end, pending_owner, exclude_vdd_lease) = {
        let mut mgr = state.lock().await;
        if !mgr.config.host_enabled || mgr.shutting_down
            || !crate::protocol::verify_host_action_signature(&mgr.config.passcode, action, ts, sig, unix_now())
        {
            return Err("401 Unauthorized");
        }
        let parsed_action = parsed_action?;
        let accepted = mgr.accept_action_session(&parsed_action, req_session, Instant::now());
        let retry_disconnect = matches!(parsed_action, HostAction::SessionEndGen(_))
            && mgr.pending_disconnect.is_some();
        if !accepted && !retry_disconnect {
            return Ok(match parsed_action {
                HostAction::VddEnter { .. } | HostAction::VddExcludePhysical => {
                    vdd_fallback("远程会话已结束".into())
                }
                HostAction::VddRestorePhysical => json!({ "ok": true, "physical_excluded": false }),
                HostAction::SetDpiScale { .. } => json!({ "ok": false, "error": "远程会话已结束" }),
                HostAction::VddExit if mgr.has_vdd_lease() => {
                    json!({"ok": false, "error": "远程会话已结束"})
                }
                HostAction::VddExit => json!({ "ok": true, "virtual_active": false }),
                _ => host_action_payload(false, crate::native_ui::privacy_curtain_status_detailed()),
            });
        }
        let mut session_end = None;
        let (should_lock, privacy_action) = match parsed_action {
            HostAction::LockScreen => (true, PrivacyAction::Disable(None)),
            HostAction::SessionEndGen(expected_gen) => {
                let end = mgr.prepare_session_end(req_session, expected_gen);
                if mgr.pending_disconnect.is_some() {
                    let (locked, status) = mgr.finish_disconnect(app).await?;
                    return Ok(host_action_payload(locked, status));
                }
                let Some(end) = end else {
                    if mgr.vdd_pending_release.is_some() {
                        if let Err(error) = mgr.release_active_vdd_lease().await {
                            eprintln!("结束远程会话时释放虚拟显示器失败: {error}");
                            return Err("503 Service Unavailable");
                        }
                    }
                    return Ok(host_action_payload(false, crate::native_ui::privacy_curtain_status_detailed()));
                };
                let action = (end.should_lock, PrivacyAction::Disable(end.disable_gen));
                session_end = Some(end);
                action
            }
            HostAction::PrivacyStatus => {
                mgr.last_remote_activity = Some(Instant::now());
                return Ok(host_action_payload(false, crate::native_ui::privacy_curtain_status_detailed()));
            }
            HostAction::Privacy(PrivacyAction::Disable(expected_gen)) => {
                mgr.last_remote_activity = Some(Instant::now());
                let status = crate::native_ui::privacy_curtain_status_detailed();
                let Some(privacy_action) =
                    mgr.prepare_manual_privacy_disable(req_session, expected_gen, status.privacy_gen)
                else {
                    return Ok(host_action_payload(false, status));
                };
                (false, privacy_action)
            }
            HostAction::Privacy(privacy_action) => {
                if mgr.host_status != "ready" {
                    return Err("503 Service Unavailable");
                }
                mgr.last_remote_activity = Some(Instant::now());
                if let PrivacyAction::Enable { prepare_backup: false } = privacy_action {
                    let physical_excluded = crate::native_ui::is_physical_display_excluded();
                    if mgr.should_preserve_existing_exclusion_on_enable(
                        req_session,
                        false,
                        physical_excluded,
                    ) {
                        let status = crate::native_ui::privacy_curtain_status_detailed();
                        let action_handshake_gen = mgr.handshake_generation;
                        mgr.finish_curtain_enable(
                            req_session.map(str::to_string),
                            action_handshake_gen,
                            &Ok(status),
                        );
                        return Ok(host_action_payload(false, status));
                    }
                    if physical_excluded {
                        if let Some(lease_id) = mgr.vdd_lease_id.clone() {
                            let restored = tokio::task::spawn_blocking(move || {
                                crate::vdd_client::set_physical_excluded(lease_id, false)
                            })
                            .await
                            .map_err(|error| error.to_string())
                            .and_then(|res| res);
                            match restored {
                                Ok(status) if !status.physical_excluded => {
                                    crate::native_ui::set_physical_exclusion_state(false, false);
                                }
                                Ok(_) => {
                                    eprintln!("切回物理屏时恢复物理显示器失败: 服务仍报告处于断开状态");
                                    return Err("503 Service Unavailable");
                                }
                                Err(error) => {
                                    eprintln!("切回物理屏时恢复物理显示器失败: {error}");
                                    return Err("503 Service Unavailable");
                                }
                            }
                        } else {
                            crate::native_ui::set_physical_exclusion_state(false, false);
                        }
                    }
                }
                (false, privacy_action)
            }
            HostAction::VddEnter { width, height, refresh_hz, scale_percent } => {
                mgr.last_remote_activity = Some(Instant::now());
                drop(mgr);
                return Ok(enter_vdd(state, req_session, width, height, refresh_hz, scale_percent)
                    .await
                    .unwrap_or_else(vdd_fallback));
            }
            HostAction::VddExit => {
                mgr.last_remote_activity = Some(Instant::now());
                if let Err(error) = mgr.authorized_vdd_session(req_session) {
                    return Ok(json!({ "ok": false, "error": error }));
                }
                return Ok(match mgr.release_active_vdd_lease().await {
                    Ok(()) => json!({ "ok": true, "virtual_active": false }),
                    Err(error) => json!({ "ok": false, "error": error }),
                });
            }
            HostAction::VddExcludePhysical => {
                mgr.last_remote_activity = Some(Instant::now());
                if let Err(error) = mgr.authorized_vdd_session(req_session) {
                    return Ok(json!({ "ok": false, "physical_excluded": false, "error": error }));
                }
                let Some(lease_id) = mgr.vdd_lease_id.clone() else {
                    return Ok(json!({ "ok": false, "physical_excluded": false, "error": "虚拟显示器未激活" }));
                };
                drop(mgr);
                // Keep physical DP/USB-C displays attached so they never enter No-Signal DP Deep
                // Sleep and trigger HPD reconnect loops. Instead, ensure MTT1337 is Primary (0,0)
                // and continuously relocate open windows (including elevated ones via the VDD
                // service) from physical monitors onto MTT1337.
                crate::native_ui::set_physical_exclusion_state(false, false);
                crate::native_ui::set_virtual_workspace_guard(Some(lease_id));
                crate::native_ui::pulse_display_keep_awake();
                let result = tokio::task::spawn_blocking(crate::native_ui::prepare_virtual_workspace)
                    .await
                    .map_err(|error| error.to_string())
                    .and_then(|res| res);
                return Ok(match result {
                    Ok(moved) => json!({
                        "ok": true,
                        "physical_excluded": false,
                        "workspace_focused": true,
                        "moved_windows": moved,
                    }),
                    Err(error) => {
                        eprintln!("虚拟屏主屏/窗口迁移失败: {error}");
                        json!({ "ok": false, "physical_excluded": false, "error": error })
                    }
                });
            }
            HostAction::VddRestorePhysical => {
                mgr.last_remote_activity = Some(Instant::now());
                if let Err(error) = mgr.authorized_vdd_session(req_session) {
                    return Ok(json!({ "ok": false, "physical_excluded": crate::native_ui::is_physical_display_excluded(), "error": error }));
                }
                let Some(lease_id) = mgr.vdd_lease_id.clone() else {
                    crate::native_ui::set_physical_exclusion_state(false, false);
                    return Ok(json!({ "ok": true, "physical_excluded": false }));
                };
                drop(mgr);
                let result = tokio::task::spawn_blocking(move || {
                    crate::vdd_client::set_physical_excluded(lease_id, false)
                })
                .await
                .map_err(|error| error.to_string())
                .and_then(|res| res);
                return Ok(match result {
                    Ok(status) if !status.physical_excluded => {
                        crate::native_ui::set_physical_exclusion_state(false, false);
                        json!({ "ok": true, "physical_excluded": false })
                    }
                    Ok(_) => json!({ "ok": false, "physical_excluded": true }),
                    Err(error) => {
                        eprintln!("虚拟屏恢复物理屏失败: {error}");
                        json!({ "ok": false, "physical_excluded": true, "error": error })
                    }
                });
            }
            HostAction::SetDpiScale { percent } => {
                mgr.last_remote_activity = Some(Instant::now());
                drop(mgr);
                let result = tokio::task::spawn_blocking(move || {
                    crate::native_ui::set_remote_dpi_scale(percent)
                })
                .await
                .map_err(|error| error.to_string())
                .and_then(|res| res);
                return Ok(match result {
                    Ok(applied) => json!({ "ok": true, "dpi_scale": applied }),
                    Err(error) => json!({ "ok": false, "error": error }),
                });
            }
        };
        if matches!(privacy_action, PrivacyAction::Disable(_)) {
            if mgr.vdd_pending_release.is_some() {
                if let Err(error) = mgr.release_active_vdd_lease().await {
                    eprintln!("结束远程会话时释放虚拟显示器失败: {error}");
                    if let Some(end) = session_end {
                        mgr.rollback_failed_session_end(req_session, end);
                    }
                    return Err("503 Service Unavailable");
                }
            } else if crate::native_ui::is_physical_display_excluded() {
                if let Some(lease_id) = mgr.vdd_lease_id.clone() {
                    let restored = tokio::task::spawn_blocking(move || {
                        crate::vdd_client::set_physical_excluded(lease_id, false)
                    })
                    .await
                    .map_err(|error| error.to_string())
                    .and_then(|res| res);
                    match restored {
                        Ok(status) if !status.physical_excluded => {
                            crate::native_ui::set_physical_exclusion_state(false, false);
                        }
                        Ok(_) => {
                            eprintln!("恢复物理显示器失败: 服务仍报告物理显示器处于断开状态");
                            if !should_lock {
                                if let Some(end) = session_end {
                                    mgr.rollback_failed_session_end(req_session, end);
                                }
                                return Err("503 Service Unavailable");
                            }
                        }
                        Err(error) => {
                            eprintln!("恢复物理显示器失败: {error}");
                            if !should_lock {
                                if let Some(end) = session_end {
                                    mgr.rollback_failed_session_end(req_session, end);
                                }
                                return Err("503 Service Unavailable");
                            }
                        }
                    }
                } else {
                    crate::native_ui::set_physical_exclusion_state(false, false);
                }
            }
        }
        let locked = should_lock && try_lock_workstation().await;
        if should_abort_on_lock_failure(should_lock, locked) {
            return Err("500 Internal Server Error");
        }
        if session_end.is_none() && locked {
            mgr.last_remote_activity = Some(Instant::now());
        }
        let pending_owner = matches!(privacy_action, PrivacyAction::Enable { .. })
            .then(|| (req_session.map(str::to_string), mgr.handshake_generation));
        let exclude_vdd_lease = matches!(privacy_action, PrivacyAction::Exclude(_))
            .then(|| mgr.vdd_lease_id.clone())
            .flatten();
        (locked, privacy_action, session_end, pending_owner, exclude_vdd_lease)
    };
    let disabling = matches!(privacy_action, PrivacyAction::Disable(_));
    let action_timeout = if matches!(privacy_action, PrivacyAction::Exclude(_)) {
        Duration::from_secs(crate::vdd_protocol::VDD_CLIENT_RELEASE_TIMEOUT_SECS)
    } else {
        PRIVACY_ACTION_TIMEOUT
    };
    let outcome = timeout(action_timeout, async {
        match privacy_action {
            PrivacyAction::Enable { prepare_backup } => {
                crate::native_ui::apply_privacy_curtain_detailed(app, true, prepare_backup).await
            }
            PrivacyAction::Exclude(generation) => {
                crate::native_ui::exclude_privacy_physical_displays(
                    app,
                    generation,
                    exclude_vdd_lease,
                )
                .await
            }
            PrivacyAction::Disable(generation) => {
                crate::native_ui::disable_privacy_curtain_for_gen(app, generation).await
            }
        }
    })
    .await
    .unwrap_or(Err("privacy curtain update timed out"));

    if let Some((req_session_owned, action_handshake_gen)) = pending_owner {
        state
            .lock()
            .await
            .finish_curtain_enable(req_session_owned, action_handshake_gen, &outcome);
    }

    let outcome = match outcome {
        Ok(outcome) => Ok(outcome),
        Err(error) if locked => {
            eprintln!("锁屏后恢复显示拓扑延后重试: {error}");
            Ok(crate::native_ui::privacy_curtain_status_detailed())
        }
        Err(error) => {
            eprintln!("隐私操作 {action} 失败: {error}");
            Err("503 Service Unavailable")
        }
    };
    let curtain_disabled =
        disabling && outcome.as_ref().is_ok_and(should_clear_curtain_owner_on_disable);
    if let Some(end) = session_end {
        let mut mgr = state.lock().await;
        if outcome.is_err() && !locked {
            mgr.rollback_failed_session_end(req_session, end);
        } else {
            mgr.finish_session_end(end, curtain_disabled);
        }
    } else if curtain_disabled {
        state.lock().await.clear_curtain_owner();
    }
    outcome.map(|outcome| host_action_payload(locked, outcome))
}

#[derive(Debug, PartialEq, Eq)]
enum DesktopPinAction {
    Reuse,
    Protect,
    IssueFresh,
}

fn decide_desktop_pin(
    prior: &str,
    elapsed: Duration,
    owner_session: Option<&str>,
    req_session: Option<&str>,
    status: Option<&Value>,
) -> DesktopPinAction {
    if !issued_pin_is_protected(prior, elapsed, status) {
        return DesktopPinAction::IssueFresh;
    }
    if req_session.is_some()
        && owner_session == req_session
        && status.and_then(unconsumed_pin) == Some(prior)
    {
        return DesktopPinAction::Reuse;
    }
    DesktopPinAction::Protect
}

async fn issue_handshake_pin(
    previous: Option<PinUse>,
    current_pin: String,
    req_session: Option<String>,
) -> Option<String> {
    let api = MoonlightApi::local(MOONLIGHT_HTTPS_PORT).await?;
    match previous {
        Some(PinUse::Mobile(_)) => {
            // An open QR dialog can share a confirmed, unused PIN with an authenticated desktop.
            let status = api.get("/api/auth/status").await;
            if status.as_ref().and_then(unconsumed_pin) == Some(current_pin.as_str()) {
                return Some(current_pin);
            }
        }
        Some(PinUse::Desktop(issued, owner_session)) if issued.elapsed() < ISSUED_PIN_TTL => {
            let status = api.get("/api/auth/status").await;
            match decide_desktop_pin(
                &current_pin,
                issued.elapsed(),
                owner_session.as_deref(),
                req_session.as_deref(),
                status.as_ref(),
            ) {
                DesktopPinAction::Reuse => return Some(current_pin),
                DesktopPinAction::Protect => return None,
                DesktopPinAction::IssueFresh => {}
            }
        }
        _ => {}
    }
    api.fresh_pin(Some(&current_pin)).await
}

fn build_handshake_response(mgr: &HostManager) -> HandshakeResponse {
    HandshakeResponse {
        hostname: mgr.hostname.clone(),
        os: std::env::consts::OS.to_string(),
        mac_address: mgr.mac_address.clone(),
        https_port: MOONLIGHT_HTTPS_PORT,
        access_pin: String::new(),
        cert_sha256: mgr.cert_sha256.clone(),
        input_permission_ok: mgr.accessibility_ok,
        virtual_display_ready: mgr.virtual_display_ready(),
        virtual_display_active: false,
        default_privacy_mode: mgr.config.default_privacy_mode,
        default_virtual_display: mgr.config.default_virtual_display,
        vdd_width: None,
        vdd_height: None,
        vdd_refresh_hz: None,
        vdd_scale_percent: None,
        screen_locked: crate::native_ui::is_screen_locked(),
        prelogin: false,
    }
}

async fn serve_handshake<F>(
    state: &Arc<Mutex<HostManager>>,
    query: &str,
    issue_pin: impl FnOnce(Option<PinUse>, String, Option<String>) -> F,
) -> Result<HandshakeResponse, &'static str>
where
    F: std::future::Future<Output = Option<String>>,
{
    const UNAVAILABLE: &str = "503 Service Unavailable";
    let req_session = parse_session_param(query);
    let mut ts = None;
    let mut sig = None;
    let mut hint_w: Option<u32> = None;
    let mut hint_h: Option<u32> = None;
    let mut hint_fps: Option<u32> = None;
    let mut hint_scale: Option<u32> = None;
    let mut want_vdd = false;
    let mut is_reprobe = false;
    for (key, value) in query.split('&').filter_map(|pair| pair.split_once('=')) {
        match key {
            "ts" => ts = value.parse::<u64>().ok(),
            "sig" => sig = Some(value),
            "vw" => hint_w = value.parse::<u32>().ok().filter(|&v| v > 0),
            "vh" => hint_h = value.parse::<u32>().ok().filter(|&v| v > 0),
            "vfps" => hint_fps = value.parse::<u32>().ok().filter(|&v| v > 0),
            "vscale" => hint_scale = value.parse::<u32>().ok().filter(|&v| crate::protocol::is_valid_remote_dpi_scale(v)),
            "wvdd" => want_vdd = value == "1",
            "reprobe" => is_reprobe = value == "1",
            _ => {}
        }
    }
    let lifecycle = state.lock().await.lifecycle_lock.clone();
    let _operation = lifecycle.try_lock().map_err(|_| UNAVAILABLE)?;
    let (mut response, previous, current_pin, generation) = {
        let mut mgr = state.lock().await;
        if mgr.session_has_ended(req_session) {
            return Err(UNAVAILABLE);
        }
        mgr.prune_stale_live_sessions(Instant::now());
        if !mgr.config.host_enabled || mgr.shutting_down || !mgr.handshake_bound {
            return Err(UNAVAILABLE);
        }
        if !ts.zip(sig).is_some_and(|(ts, sig)| verify_handshake(&mgr.config.passcode, ts, sig, unix_now())) {
            return Err("401 Unauthorized");
        }
        if mgr.host_status != "ready" {
            return Err(UNAVAILABLE);
        }
        let response = build_handshake_response(&mgr);
        (response, mgr.pin_use.clone(), mgr.access_pin.clone(), mgr.lifecycle_generation)
    };
    // Keep the PIN deadline separate. Cancelling a blocking VDD acquire would lose its lease ID.
    timeout(Duration::from_millis(3750), async {
        if response.cert_sha256.is_empty() {
            response.cert_sha256 = timeout(PROBE_TIMEOUT, probe_local_cert_sha256(MOONLIGHT_HTTPS_PORT))
                .await.map_err(|_| UNAVAILABLE)?.map_err(|_| UNAVAILABLE)?;
            if response.cert_sha256.is_empty() {
                return Err(UNAVAILABLE);
            }
        }
        response.access_pin = issue_pin(previous, current_pin, req_session.map(str::to_owned))
            .await
            .ok_or(UNAVAILABLE)?;
        Ok(())
    }).await.map_err(|_| UNAVAILABLE)??;

    #[cfg(any(windows, target_os = "macos"))]
    let display = {
        #[cfg(windows)]
        let physical_displays = || async {
            tokio::task::spawn_blocking(count_active_physical_displays)
                .await
                .map_err(|_| UNAVAILABLE)
        };
        #[cfg(target_os = "macos")]
        let physical_displays = || async { Ok::<usize, &'static str>(1) };
        let should_preacquire = !is_reprobe
            && response.virtual_display_ready
            && !response.screen_locked
            && (if cfg!(windows) {
                let n = physical_displays().await?;
                if n == 0 {
                    true
                } else {
                    response.default_virtual_display || want_vdd
                }
            } else {
                response.default_virtual_display || want_vdd
            });
        if should_preacquire {
            let lock = state.lock().await.curtain_action_lock.clone();
            let guard = lock.lock_owned().await;
            Some((guard, physical_displays().await?))
        } else {
            None
        }
    };
    let valid_session = |mgr: &HostManager| {
        !mgr.shutting_down && mgr.config.host_enabled && mgr.lifecycle_generation == generation
            && !mgr.session_has_ended(req_session)
    };
    let mut mgr = state.lock().await;
    if !valid_session(&mgr) {
        return Err(UNAVAILABLE);
    }
    #[cfg(any(windows, target_os = "macos"))]
    if let Some((_, physical_count)) = display.as_ref().map(|(g, n)| (g, *n)) {
        let should_acquire = mgr.virtual_display_ready()
            && mgr.vdd_lease_id.is_none()
            && (physical_count == 0 || mgr.config.default_virtual_display || want_vdd);
        if should_acquire {
            let (fallback_w, fallback_h, fallback_hz) = if physical_count == 0 {
                mgr.stream_vdd_mode()
            } else {
                (1920, 1080, 60)
            };
            let (raw_w, raw_h, raw_hz) = (
                hint_w.unwrap_or(fallback_w),
                hint_h.unwrap_or(fallback_h),
                hint_fps.unwrap_or(fallback_hz),
            );
            let (width, height, refresh_hz) = crate::vdd_protocol::sanitize_dimensions(raw_w, raw_h, raw_hz);
            let scale_percent = hint_scale.unwrap_or(0);
            drop(mgr);
            match enter_vdd(state, req_session, width, height, refresh_hz, scale_percent).await {
                Ok(info) => {
                    response.vdd_width = info["width"].as_u64().map(|v| v as u32).or(Some(width));
                    response.vdd_height = info["height"].as_u64().map(|v| v as u32).or(Some(height));
                    response.vdd_refresh_hz = info["refresh_hz"].as_u64().map(|v| v as u32).or(Some(refresh_hz));
                    response.vdd_scale_percent = info["scale_percent"].as_u64().map(|v| v as u32);
                }
                Err(error) => {
                    if cfg!(windows) && physical_count == 0 {
                        eprintln!("无实体显示器，预启动虚拟显示器失败: {error}");
                        return Err(UNAVAILABLE);
                    }
                    eprintln!("默认虚拟屏预启动失败，将回退至实体显示器: {error}");
                }
            }
            mgr = state.lock().await;
            if !valid_session(&mgr) {
                mgr.cancel_active_vdd_lease();
                return Err(UNAVAILABLE);
            }
        }
    }
    mgr.pin_use = Some(PinUse::Desktop(Instant::now(), req_session.map(str::to_owned)));
    mgr.access_pin.clone_from(&response.access_pin);
    mgr.cert_sha256.clone_from(&response.cert_sha256);
    mgr.record_session_handshake(req_session);
    // A cold start can acquire the lease after the initial capability snapshot.
    response.virtual_display_active = mgr.vdd_lease_id.is_some()
        && mgr.vdd_lease_owner_session.as_deref() == req_session;
    Ok(response)
}

#[cfg(target_os = "macos")]
pub fn run_prelogin_host(target_user: String) {
    crate::protocol::install_crypto_provider();
    let rt = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(error) => {
            eprintln!("[HomeLook PreLogin] 启动运行时失败: {error}");
            return;
        }
    };
    rt.block_on(async move {
        let config_path = PathBuf::from(format!(
            "/Users/{target_user}/Library/Application Support/{APP_IDENTIFIER}/state.json"
        ));
        let mut config = load_state(&config_path, |_| None);
        apply_v032_udp_peers_migration(&mut config);
        apply_v033_codec_auto_migration(&mut config);
        apply_v034_udp_relays_migration(&mut config);
        apply_v035_pure_udp_relays_migration(&mut config);
        apply_v036_clean_weiai_udp_migration(&mut config);
        if !config.host_enabled || clean_device_id(&config.device_id).len() != 9 || config.passcode.trim().len() < 4 {
            return;
        }
        let Ok(creds) = derive_mesh_credentials(&config.device_id, &config.passcode) else {
            return;
        };
        let Some(et_bin) = std::env::current_exe().ok().and_then(|exe| {
            let macos_dir = exe.parent()?;
            [
                macos_dir.join("../Resources/resources/bin/easytier/easytier-core"),
                macos_dir.join("../Resources/bin/easytier/easytier-core"),
            ]
            .into_iter()
            .find(|p| p.is_file())
        }) else {
            eprintln!("[HomeLook PreLogin] 未找到 easytier-core");
            return;
        };
        let Ok(ports) = pick_dual_stack_listen_ports() else {
            eprintln!("[HomeLook PreLogin] 分配 EasyTier 端口失败");
            return;
        };
        let peers = sanitize_bootstrap_peers(config.bootstrap_peers.clone());
        let resolved = timeout(Duration::from_secs(8), resolve_bootstrap_peers_direct(&peers))
            .await
            .unwrap_or_else(|_| fallback_cached_bootstrap_peers(&peers));
        let peer_args = if resolved.is_empty() { peers } else { resolved };
        let instance = format!("homelook-prelogin-{}", creds.device_id);
        let mut et_child = match spawn_easytier_host(&et_bin, &instance, ports, &creds, &peer_args) {
            Ok(child) => child,
            Err(error) => {
                eprintln!("[HomeLook PreLogin] {error}");
                return;
            }
        };
        let listener = match bind_handshake().and_then(TcpListener::from_std) {
            Ok(listener) => listener,
            Err(error) => {
                eprintln!("[HomeLook PreLogin] 绑定握手端口失败: {error}");
                let _ = et_child.start_kill();
                let _ = et_child.wait().await;
                return;
            }
        };

        let hostname = local_hostname();
        let passcode = Arc::new(config.passcode.clone());
        let user_arc = Arc::new(target_user);
        let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok();
        let mut sigint = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt()).ok();

        loop {
            tokio::select! {
                _ = async {
                    if let Some(s) = sigterm.as_mut() { s.recv().await; }
                    else { std::future::pending::<()>().await; }
                } => break,
                _ = async {
                    if let Some(s) = sigint.as_mut() { s.recv().await; }
                    else { std::future::pending::<()>().await; }
                } => break,
                accepted = listener.accept() => {
                    let Ok((mut socket, _)) = accepted else {
                        sleep(Duration::from_millis(100)).await;
                        continue;
                    };
                    let passcode = Arc::clone(&passcode);
                    let user = Arc::clone(&user_arc);
                    let hostname = hostname.clone();
                    tokio::spawn(async move {
                        let _ = serve_prelogin_request(&mut socket, &passcode, &user, &hostname).await;
                    });
                }
            }
        }
        if let Some(pid) = et_child.id() {
            let _ = unix_signal::kill_pgid(pid, unix_signal::SIGTERM);
        }
        let _ = timeout(Duration::from_millis(800), et_child.wait()).await;
        if let Some(pid) = et_child.id() {
            let _ = unix_signal::kill_pgid(pid, unix_signal::SIGKILL);
        }
        let _ = et_child.start_kill();
    });
}

#[cfg(target_os = "macos")]
async fn serve_prelogin_request(
    socket: &mut TcpStream,
    passcode: &str,
    target_user: &str,
    hostname: &str,
) -> io::Result<()> {
    const JSON: &str = "Content-Type: application/json\r\nCache-Control: no-store\r\n";
    let Some((request, end)) = timeout(Duration::from_secs(5), read_request_head(&mut *socket))
        .await
        .unwrap_or(Ok(None))?
    else {
        return Ok(());
    };
    let (head, prefix) = request.split_at(end);
    let Ok(head_str) = std::str::from_utf8(head) else {
        return respond(socket, BAD_REQUEST, "", "").await;
    };
    let mut first = head_str.lines().next().unwrap_or_default().split_whitespace();
    let method = first.next();
    let uri = first.next().unwrap_or_default();
    let (path, query) = uri.split_once('?').unwrap_or((uri, ""));
    let (mut ts, mut sig) = (None, None);
    for (k, v) in query.split('&').filter_map(|p| p.split_once('=')) {
        match k {
            "ts" => ts = v.parse::<u64>().ok(),
            "sig" => sig = Some(v),
            _ => {}
        }
    }
    match (method, path) {
        (Some("GET"), "/api/handshake") => {
            if !ts.zip(sig).is_some_and(|(ts, sig)| verify_handshake(passcode, ts, sig, unix_now())) {
                return respond(socket, "401 Unauthorized", "", "").await;
            }
            let payload = HandshakeResponse {
                hostname: hostname.to_string(),
                os: "macos".to_string(),
                mac_address: None,
                https_port: MOONLIGHT_HTTPS_PORT,
                access_pin: String::new(),
                cert_sha256: "0".repeat(64),
                input_permission_ok: true,
                virtual_display_ready: false,
                virtual_display_active: false,
                default_privacy_mode: false,
                default_virtual_display: false,
                vdd_width: None,
                vdd_height: None,
                vdd_refresh_hz: None,
                vdd_scale_percent: None,
                screen_locked: true,
                prelogin: true,
            };
            let body = serde_json::to_string(&payload)?;
            respond(socket, "200 OK", JSON, &body).await
        }
        (Some("POST"), "/api/unlock") => {
            if !ts
                .zip(sig)
                .is_some_and(|(ts, sig)| verify_host_action(passcode, "unlock_screen", ts, sig, unix_now()))
            {
                return respond(socket, "401 Unauthorized", "", "").await;
            }
            let password = match read_unlock_password(socket, head_str, prefix).await {
                Ok(pw) => pw,
                Err(status) => return respond(socket, status, "", "").await,
            };
            let (status, payload) = handle_unlock_attempt(password, Some(target_user.to_string())).await;
            respond(socket, status, JSON, &payload.to_string()).await
        }
        (Some("GET"), "/api/host-action") => {
            // Allow privacy_status polling while waiting on LoginWindow unlock.
            let action = query
                .split('&')
                .filter_map(|p| p.split_once('='))
                .find_map(|(k, v)| (k == "action").then_some(v));
            let Some(action) = action else {
                return respond(socket, "401 Unauthorized", "", "").await;
            };
            if !ts
                .zip(sig)
                .is_some_and(|(ts, sig)| verify_host_action(passcode, action, ts, sig, unix_now()))
            {
                return respond(socket, "401 Unauthorized", "", "").await;
            }
            let body = json!({
                "ok": true,
                "locked": false,
                "screen_locked": true,
                "prelogin": true,
                "curtain_active": false,
                "curtain_desired": false,
                "privacy_gen": 0,
                "physicalExcluded": false,
            })
            .to_string();
            respond(socket, "200 OK", JSON, &body).await
        }
        _ => respond(socket, "404 Not Found", "", "").await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn with_test_state(test: impl FnOnce(&Path)) {
        let dir = std::env::temp_dir().join(format!("homelook-state-{:016x}", rand::random::<u64>()));
        fs::create_dir(&dir).unwrap();
        test(&dir.join("state.json"));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn atomic_save_keeps_previous_state_until_replacement_succeeds() {
        with_test_state(|path| {
            let mut config = PersistedConfig::default();
            save_state(path, &config, |_, _| unreachable!()).unwrap();
            let first = fs::read(path).unwrap();
            assert!(!path.with_extension("json.bak").exists());
            config.host_enabled = false;
            let blocked = path.with_extension("json.bak.tmp");
            fs::create_dir(&blocked).unwrap();
            assert!(save_state(path, &config, |_, _| unreachable!()).is_err());
            assert_eq!(fs::read(path).unwrap(), first);
            fs::remove_dir(&blocked).unwrap();
            save_state(path, &config, |_, _| unreachable!()).unwrap();
            assert_eq!(fs::read(path.with_extension("json.bak")).unwrap(), first);
            assert!(!load_state(path, |_| None).host_enabled);
            assert!(!path.with_extension("json.tmp").exists());
            assert!(!blocked.exists());
        });
    }

    #[test]
    fn corrupt_primary_recovers_backup_without_rotating_in_bad_data() {
        with_test_state(|path| {
            let config = PersistedConfig::default();
            let backup = path.with_extension("json.bak");
            let bytes = serde_json::to_vec(&config).unwrap();
            fs::write(&backup, &bytes).unwrap();
            fs::write(path, b"{\"device_id\":").unwrap();
            let recovered = load_state(path, |_| None);
            assert_eq!(recovered.device_id, config.device_id);
            assert_eq!(recovered.passcode, config.passcode);
            save_state(path, &recovered, |_, _| unreachable!()).unwrap();
            assert_eq!(fs::read(&backup).unwrap(), bytes);
            assert_eq!(load_state(path, |_| None).device_id, config.device_id);
        });
    }

    #[test]
    fn corrupt_state_preserves_first_snapshot_even_without_a_backup() {
        with_test_state(|path| {
            let corrupt = path.with_extension("json.corrupt");
            fs::write(path, b"invalid\xff").unwrap();
            assert_eq!(load_state(path, |_| None).device_id.len(), 9);
            fs::write(path, b"also invalid").unwrap();
            let _ = load_state(path, |_| None);
            assert_eq!(fs::read(corrupt).unwrap(), b"invalid\xff");
        });
    }

    #[test]
    fn failed_corrupt_snapshot_publication_leaves_no_temp_and_can_retry() {
        with_test_state(|path| {
            let corrupt = path.with_extension("json.corrupt");
            fs::write(path, b"invalid\xff").unwrap();
            fs::create_dir(&corrupt).unwrap();
            assert!(primary_state(path).is_err());
            assert_eq!(fs::read_dir(path.parent().unwrap()).unwrap().count(), 2);
            fs::remove_dir(&corrupt).unwrap();
            assert!(primary_state(path).unwrap().is_none());
            assert_eq!(fs::read(&corrupt).unwrap(), b"invalid\xff");
            assert_eq!(fs::read_dir(path.parent().unwrap()).unwrap().count(), 2);
        });
    }

    #[test]
    fn failed_peer_removal_and_eviction_keep_saved_history() {
        with_test_state(|path| {
            let mut mgr = session_test_manager();
            mgr.config_path = path.to_path_buf();
            mgr.config.recent_peers = (0..12).map(|id| RecentPeer {
                device_id: id.to_string(),
                passcode: String::new(),
                hostname: String::new(),
                os: String::new(),
                mac_address: None,
                last_used: 0,
            }).collect();
            mgr.save_sync().unwrap();
            let saved = fs::read(path).unwrap();
            let peers = serde_json::to_value(&mgr.config.recent_peers).unwrap();
            fs::create_dir(path.with_extension("json.tmp")).unwrap();
            assert!(mgr.remove_recent_peer("0").is_some());
            assert_eq!(serde_json::to_value(&mgr.config.recent_peers).unwrap(), peers);
            assert!(mgr.record_recent_peer("12", "", "new", "").is_some());
            assert_eq!(serde_json::to_value(&mgr.config.recent_peers).unwrap(), peers);
            assert_eq!(fs::read(path).unwrap(), saved);
        });
    }

    #[test]
    fn recovered_legacy_backup_migrates_peer_secrets_without_losing_unknown_fields() {
        with_test_state(|path| {
            let backup = path.with_extension("json.bak");
            let legacy = json!({
                "future_setting": 42,
                "recent_peers": [{
                    "device_id": "123456789", "passcode": "peer-secret",
                    "hostname": "peer", "last_used": 1
                }]
            });
            fs::write(&backup, legacy.to_string()).unwrap();
            fs::write(path, "broken").unwrap();
            let config = load_state(path, |_| None);
            save_state(path, &config, |_, _| Ok(())).unwrap();
            let saved: Value = serde_json::from_slice(&fs::read(backup).unwrap()).unwrap();
            assert_eq!(saved["future_setting"], 42);
            assert_eq!(saved["recent_peers"][0]["passcode"], "");
        });
    }

    #[test]
    fn recent_peer_migration_redacts_both_snapshots_and_hydrates_only_empty_passcodes() {
        with_test_state(|path| {
            let mut config = PersistedConfig::default();
            config.recent_peers.push(RecentPeer {
                device_id: "123456789".into(),
                passcode: "peer-secret".into(),
                hostname: "peer".into(),
                os: String::new(),
                mac_address: None,
                last_used: 1,
            });
            save_state(path, &config, |_, _| Err("unsupported".into())).unwrap();
            let legacy = load_state(path, |_| panic!("plaintext must take precedence"));
            assert_eq!(legacy.recent_peers[0].passcode, "peer-secret");
            save_state(path, &legacy, |id, passcode| {
                assert_eq!((id, passcode), ("123456789", "peer-secret"));
                Ok(())
            }).unwrap();
            assert_eq!(legacy.recent_peers[0].passcode, "peer-secret");
            for file in [path.to_owned(), path.with_extension("json.bak")] {
                let saved: Value = serde_json::from_slice(&fs::read(file).unwrap()).unwrap();
                assert_eq!(saved["recent_peers"][0]["passcode"], "");
            }
            let hydrated = load_state(path, |id| {
                assert_eq!(id, "123456789");
                Some("peer-secret".into())
            });
            assert_eq!(hydrated.recent_peers[0].passcode, "peer-secret");
            assert!(load_state(path, |_| None).recent_peers[0].passcode.is_empty());
        });
    }

    #[test]
    fn queued_stream_patches_preserve_changes_from_the_other_window() {
        let apply = |current: &StreamSettings, patch: Value| {
            let input: StreamSettings = serde_json::from_value(json!({ "patch": patch })).unwrap();
            current.merged(input.patch.as_ref().unwrap()).unwrap()
        };
        let first = apply(&StreamSettings::default(), json!({"bitrate_mbps": 72, "hdr": true}));
        let remote = apply(&first, json!({"scale_mode": "fill", "fps": 240, "hdr": false}));
        let last = apply(&remote, json!({"bitrate_mbps": 95, "mute_host_audio": false}));
        assert_eq!(last.bitrate_mbps, 95);
        assert!(!last.mute_host_audio);
        assert_eq!(last.scale_mode, "fill");
        assert_eq!(last.fps, 240);
        assert!(!last.hdr);
        assert!(!last.fields().unwrap().contains_key("patch"));
    }

    #[test]
    fn test_stream_settings_to_moonlight_json() {
        let mut ss = StreamSettings::default();
        assert_eq!(ss.quality_preset, "original");
        assert_eq!(ss.bitrate_mbps, 60);
        assert_eq!(ss.video_codec, "auto");
        let map = ss.to_moonlight_json();
        assert_eq!(map["stream_bitrate"], 60000);
        assert_eq!(map["stream_bitrate_auto"], false);
        assert_eq!(map["video_codec"], "auto");

        ss.fps = 120;
        ss.resolution = "1440p".to_string();
        ss.video_enhancement = true;
        ss.audio_source = "focused".to_string();

        let map = ss.to_moonlight_json();
        assert_eq!(map.get("stream_fps"), Some(&json!(120)));
        assert_eq!(map.get("stream_resolution"), Some(&json!("fixed")));
        assert_eq!(map.get("stream_custom_width"), Some(&json!(2560)));
        assert_eq!(map.get("stream_custom_height"), Some(&json!(1440)));
        assert_eq!(map.get("stream_height"), Some(&json!(1440)));
        assert_eq!(map.get("video_codec"), Some(&json!("auto")));
        assert_eq!(map.get("video_enhancement"), Some(&json!("on")));
        assert_eq!(map.get("audio_source"), Some(&json!("focused")));
        assert!(!map.contains_key("upnp_enabled"));

        for (preset, mbps, expected_kbps) in [
            ("smooth", 60, 20000),
            ("hd", 60, 40000),
            ("original", 25, 60000),
            ("custom", 4, 5000),
            ("custom", 5, 5000),
            ("custom", 75, 75000),
            ("custom", 120, 120000),
            ("custom", 121, 120000),
            ("auto", 25, 60000),
            ("unknown", 25, 60000),
        ] {
            ss.quality_preset = preset.to_string();
            ss.bitrate_mbps = mbps;
            let map = ss.to_moonlight_json();
            assert_eq!(map["stream_bitrate"], expected_kbps, "{preset} ({mbps} Mbps)");
            assert_eq!(map["stream_bitrate_auto"], false, "{preset}");
        }
    }

    #[test]
    fn test_adaptive_resolutions_and_system_audio() {
        let mut settings = StreamSettings::default();
        assert_eq!(settings.to_moonlight_json()["stream_resolution"], "device");
        assert_eq!(settings.to_moonlight_json()["audio_source"], "all");
        settings.resolution = "source".into();
        assert_eq!(settings.to_moonlight_json()["stream_resolution"], "auto");
    }

    #[test]
    fn test_prepare_moonlightweb_config_disables_internet_and_notices() {
        let tmp_path = std::env::temp_dir().join(format!(
            "homelook-test-mw-{}.json",
            rand::random::<u64>()
        ));
        let existing = json!({
            "internet_access_enabled": true,
            "stream_notifications": true,
            "upnp_enabled": true,
            "rendezvous_server": "stale",
            "virtual_display_enabled": true,
            "virtual_display_exclusive": true,
        });
        fs::write(&tmp_path, existing.to_string()).unwrap();
        let ss = StreamSettings::default();
        prepare_moonlightweb_config(&tmp_path, &ss).unwrap();
        let parsed: Value = serde_json::from_str(&std::fs::read_to_string(&tmp_path).unwrap()).unwrap();
        let _ = std::fs::remove_file(&tmp_path);

        assert_eq!(parsed.get("internet_access_enabled"), Some(&json!(false)));
        assert_eq!(parsed.get("stream_notifications"), Some(&json!(false)));
        assert_eq!(parsed.get("native_host_enabled"), Some(&json!(true)));
        assert_eq!(parsed.get("virtual_display_enabled"), Some(&json!(false)));
        assert_eq!(parsed.get("virtual_display_exclusive"), Some(&json!(false)));
        assert_eq!(parsed.get("setup_completed"), Some(&json!(true)));
        assert_eq!(parsed.get("upnp_enabled"), Some(&json!(false)));
        assert!(parsed.get("rendezvous_server").is_none());
    }

    #[test]
    fn build_moonlight_settings_keeps_internal_vdd_disabled() {
        let existing = Map::from_iter([
            ("virtual_display_enabled".into(), json!(true)),
            ("virtual_display_exclusive".into(), json!(true)),
        ]);
        let settings = build_moonlight_settings(existing, &StreamSettings::default());
        assert_eq!(settings["virtual_display_enabled"], json!(false));
        assert_eq!(settings["virtual_display_exclusive"], json!(false));
        let tuning = settings["native_tuning"].as_str().unwrap_or("");
        assert!(!tuning.contains("pace="));
        assert!(tuning.contains("sctpburst=10"));
        assert!(tuning.contains("retrcut=20"));
        assert!(tuning.contains("ovfgood=0"));
        assert!(tuning.contains("pregate=1"));
        if cfg!(windows) {
            assert!(tuning.contains("audioframe=20"));
            assert!(tuning.contains("multipass=full"));
            assert!(tuning.contains("aq=1"));
            assert!(tuning.contains("taq=1"));
            assert!(tuning.contains("vbv=3"));
        } else {
            assert!(!tuning.contains("audioframe="));
        }
    }

    #[test]
    fn windows_tuning_uses_longer_audio_frames_and_guards_the_send_queue() {
        for (mode, preset) in [("latency", "preset=5"), ("balanced", "preset=5"), ("quality", "preset=6")] {
            let tuning = build_moonlight_native_tuning(mode);
            let options = tuning.split(',').collect::<Vec<_>>();
            for item in [preset, "audioframe=20", "sctpbuf=256", "linkhold=35"] {
                assert_eq!(options.contains(&item), cfg!(windows), "{mode}: {item}");
            }
            assert!(!tuning.contains("audioframe=10"));
            assert!(!tuning.contains("pace="));
        }
    }

    #[test]
    fn privacy_actions_parse_guarded_generations() {
        assert_eq!(
            parse_host_action("privacy_off"),
            Ok(HostAction::Privacy(PrivacyAction::Disable(None)))
        );
        assert_eq!(
            parse_host_action("privacy_off:42"),
            Ok(HostAction::Privacy(PrivacyAction::Disable(Some(42))))
        );
        assert_eq!(
            parse_host_action("privacy_exclude_physical:42"),
            Ok(HostAction::Privacy(PrivacyAction::Exclude(42)))
        );
        for action in [
            "privacy_off:",
            "privacy_off:0",
            "privacy_exclude_physical",
            "privacy_exclude_physical:",
            "privacy_exclude_physical:0",
            "privacy_exclude_physical:-1",
            "privacy_exclude_physical:abc",
            "privacy_exclude_physical:18446744073709551616",
        ] {
            assert_eq!(parse_host_action(action), Err("400 Bad Request"), "{action}");
        }
    }

    #[test]
    fn parses_session_param() {
        assert_eq!(parse_session_param("ts=1&sig=x&session=s2"), Some("s2"));
        assert_eq!(parse_session_param("ts=1&sig=x"), None);
        assert_eq!(parse_session_param("session="), None);
        assert_eq!(parse_session_param("session=s.2"), None);

        let session = "a".repeat(64);
        assert_eq!(
            parse_session_param(&format!("session={session}")),
            Some(session.as_str())
        );
        assert_eq!(parse_session_param(&format!("session={session}a")), None);
    }

    #[test]
    fn session_end_parses_optional_generation() {
        assert_eq!(
            parse_host_action("session_end"),
            Ok(HostAction::SessionEndGen(None))
        );
        assert_eq!(
            parse_host_action("session_end:0"),
            Ok(HostAction::SessionEndGen(Some(0)))
        );
        assert_eq!(
            parse_host_action("session_end:17"),
            Ok(HostAction::SessionEndGen(Some(17)))
        );
        for action in ["session_end:", "session_end:abc"] {
            assert_eq!(parse_host_action(action), Err("400 Bad Request"), "{action}");
        }
    }

    #[test]
    fn vdd_actions_parse_and_sanitize_dimensions() {
        assert_eq!(
            parse_host_action("vdd_enter:3024x1898@120"),
            Ok(HostAction::VddEnter { width: 3024, height: 1898, refresh_hz: 120, scale_percent: 0 })
        );
        assert_eq!(
            parse_host_action("vdd_enter:3840x2160@120s200"),
            Ok(HostAction::VddEnter { width: 3840, height: 2160, refresh_hz: 120, scale_percent: 200 })
        );
        assert_eq!(
            parse_host_action("vdd_enter:1999x3001@12"),
            Ok(HostAction::VddEnter { width: 1998, height: 2560, refresh_hz: 30, scale_percent: 0 })
        );
        assert_eq!(parse_host_action("vdd_exit"), Ok(HostAction::VddExit));
    }

    #[test]
    fn vdd_actions_reject_malformed_arguments() {
        for action in [
            "vdd_enter",
            "vdd_enter:",
            "vdd_enter:3024x1898",
            "vdd_enter:3024x@120",
            "vdd_enter:+3024x1898@120",
            "vdd_enter:3024x1898@120@60",
            "vdd_enter:4294967296x1898@120",
            "vdd_exit:3024x1898@120",
        ] {
            assert_eq!(parse_host_action(action), Err("400 Bad Request"), "{action}");
        }
    }

    #[test]
    fn binary_actions_are_independently_signed_and_host_gated() {
        let mut mgr = session_test_manager();
        let now = unix_now();
        for action in ["file_upload", "clipboard_image_get", "clipboard_image_set"] {
            let sig = crate::protocol::sign_host_action(&mgr.config.passcode, action, now);
            let query = format!("name=%E5%9B%BE%2B1.png&ts={now}&sig={sig}&session=live");
            assert_eq!(authorize_transfer(&mgr, action, &query).unwrap().as_deref(), Some("图+1.png"));
            assert!(!verify_host_action(&mgr.config.passcode, action, now, &sig, now + 121));
            let other = if action == "clipboard_image_get" { "clipboard_image_set" } else { "clipboard_image_get" };
            assert!(authorize_transfer(&mgr, other, &query).is_err());
            mgr.config.host_enabled = false;
            assert!(authorize_transfer(&mgr, action, &query).is_err());
            mgr.config.host_enabled = true;
            mgr.ended_sessions.push_back("live".into());
            assert!(authorize_transfer(&mgr, action, &query).is_err());
            mgr.ended_sessions.clear();
        }
    }

    #[tokio::test]
    async fn transfer_keeps_binary_prefix_and_rejects_ambiguous_lengths() {
        let data = b"POST /api/files/upload HTTP/1.1\r\ncontent-length: 4\r\nX-HomeLook-SHA256: abc\r\n\r\n\0\xff\r\n";
        let (request, end) = read_request_head(&data[..]).await.unwrap().unwrap();
        let head = std::str::from_utf8(&request[..end]).unwrap();
        assert_eq!(&request[end..], b"\0\xff\r\n");
        assert_eq!(transfer_headers(head, 4), Ok((4, Some("abc"), false)));
        assert_eq!(transfer_headers(head, 3), Err(TOO_LARGE));
        for headers in ["Content-Length: 1\r\nContent-Length: 2", "Transfer-Encoding: chunked", "Content-Length: -1"] {
            assert_eq!(transfer_headers(&format!("POST / HTTP/1.1\r\n{headers}\r\n\r\n"), 4), Err(BAD_REQUEST));
        }
        assert_eq!(clipboard_png(Some(b"not a png".to_vec())).await, Err("415 Unsupported Media Type"));
    }

    #[tokio::test]
    async fn probes_preserve_order_and_time_only_tcp_transports() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let supported = ["tcp", "udp", "ws", "wss", "http", "https"];
        let unsupported = ["quic", "wg", "faketcp"];
        let mut peers: Vec<_> = supported.iter().chain(&unsupported)
            .map(|scheme| format!("{scheme}://{addr}")).collect();
        peers.push("tcp://missing-port".into());
        let results = probe_bootstrap_peers_list(peers.clone()).await;
        assert_eq!(results.len(), peers.len());
        for (i, result) in results.iter().enumerate() {
            assert_eq!(result.peer, peers[i]);
            assert_eq!(result.reachable, i < supported.len());
            assert_eq!(result.rtt_ms.is_some(), result.reachable);
            let expected = if i < supported.len() {
                None
            } else if i < supported.len() + unsupported.len() {
                Some("不支持测速")
            } else {
                Some("中继端口无效")
            };
            assert_eq!(result.error.as_deref(), expected);
        }
    }

    #[test]
    fn mobile_access_prefers_lan_and_falls_back_to_mesh() {
        let cfg = PersistedConfig::default();
        let lan = "192.168.2.3".parse().unwrap();
        assert_eq!(mobile_url(Some(lan), &cfg).unwrap(), "https://192.168.2.3:48443");
        let mesh = derive_mesh_credentials(&cfg.device_id, &cfg.passcode).unwrap();
        assert_eq!(mobile_url(None, &cfg).unwrap(), format!("https://{}:48443", mesh.host_ip));
    }

    #[test]
    fn only_the_current_mobile_dialog_can_release_its_pin() {
        let mut mgr = session_test_manager();
        mgr.show_mobile_pin("123456", 1);
        mgr.show_mobile_pin("123456", 2);
        mgr.release_mobile_web_pin(1);
        assert_eq!(mgr.pin_use, Some(PinUse::Mobile(2)));
        mgr.release_mobile_web_pin(2);
        assert_eq!(mgr.pin_use, None);
        assert_eq!(mgr.access_pin, "123456");
    }

    #[tokio::test]
    async fn mobile_pin_handoff_preserves_desktop_protection() {
        let mut mgr = session_test_manager();
        mgr.host_status = "ready".into();
        mgr.cert_sha256 = "test-cert".into();
        mgr.show_mobile_pin("123456", 1);
        let ts = unix_now();
        let sig = crate::protocol::sign_handshake(&mgr.config.passcode, ts);
        let state = Arc::new(Mutex::new(mgr));
        let query = format!("ts={ts}&sig={sig}&session=A");
        let response = serve_handshake(&state, &query, |previous, pin, _| async move {
            assert_eq!(previous, Some(PinUse::Mobile(1)));
            Some(pin)
        }).await.unwrap();
        assert_eq!(response.access_pin, "123456");
        let mut mgr = state.lock().await;
        let issued = mgr.pin_use.clone();
        assert!(matches!(issued, Some(PinUse::Desktop(_, _))));
        mgr.release_mobile_web_pin(1);
        mgr.show_mobile_pin("123456", 2);
        mgr.release_mobile_web_pin(2);
        assert_eq!(mgr.pin_use, issued);
    }

    #[test]
    fn handshake_mac_persists_and_survives_an_older_peer_reconnect() {
        with_test_state(|path| {
            let mut mgr = session_test_manager();
            mgr.config_path = path.to_owned();
            let mac = "02:11:22:33:44:55";
            mgr.mac_address = Some(mac.into());
            let response = serde_json::to_value(build_handshake_response(&mgr)).unwrap();
            CONNECTING_MAC.sync_scope(Default::default(), || {
                let hs: HandshakeResponse = serde_json::from_value(response).unwrap();
                assert_eq!(hs.mac_address.as_deref(), Some(mac));
                assert!(mgr.record_recent_peer("123456789", "", &hs.hostname, &hs.os).is_none());
            });
            assert!(mgr.record_recent_peer("123456789", "", "older", "linux").is_none());
            assert_eq!(mgr.recent_peer_mac("123456789").unwrap(), mac);
            let config: PersistedConfig = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
            assert_eq!(config.recent_peers[0].mac_address.as_deref(), Some(mac));
        });
    }

    #[test]
    fn signed_host_actions_round_trip_through_request_verification() {
        let ts = 1_700_000_000;
        for action in [
            "privacy_off:42", "privacy_exclude_physical:42", "session_end:17",
            "vdd_enter:2560x1440@120", "privacy_on", "privacy_on_curtain_only",
            "privacy_off", "privacy_status", "lock_screen", "vdd_exit", "session_end",
        ] {
            let sig = crate::protocol::sign_host_action("K9M4PQ", action, ts);
            assert!(verify_host_action_request("k9m4pq", action, ts, &sig, ts), "{action}");
            assert!(parse_host_action(action).is_ok(), "{action}");
        }
    }

    #[test]
    fn vdd_enter_signature_covers_the_requested_mode() {
        let ts = 1_700_000_000;
        let passcode = "K9M4PQ";
        let action = "vdd_enter:3024x1898@120";
        let sig = crate::protocol::sign_host_action(passcode, action, ts);
        assert!(verify_host_action_request(passcode, action, ts, &sig, ts));
        assert!(!verify_host_action_request(passcode, "vdd_enter:3024x1898@60", ts, &sig, ts));
        assert!(!verify_host_action_request(passcode, action, ts, &sig, ts + 121));
    }

    fn session_test_manager() -> HostManager {
        HostManager::new(
            PathBuf::new(),
            PathBuf::new(),
            PersistedConfig {
                auto_lock_on_disconnect: true,
                ..PersistedConfig::default()
            },
            String::new(),
            true,
            #[cfg(windows)]
            windows_process::Recovery::default(),
            #[cfg(unix)]
            unix_process::Recovery::default(),
        )
    }

    fn live_session_ids(mgr: &HostManager) -> Vec<&str> {
        mgr.live_sessions.iter().map(|(sid, _)| sid.as_str()).collect()
    }

    #[test]
    fn cold_start_only_acquires_an_available_unleased_vdd_without_physical_displays() {
        let mut mgr = session_test_manager();
        assert_eq!(mgr.headless_vdd_mode(0), None);
        mgr.set_vdd_capabilities(true, Some(false));
        assert_eq!(mgr.headless_vdd_mode(0), None);
        mgr.set_vdd_capabilities(true, Some(true));
        assert_eq!(mgr.headless_vdd_mode(1), None);
        assert_eq!(mgr.headless_vdd_mode(2), None);
        assert_eq!(mgr.headless_vdd_mode(0), Some((1920, 1080, 60)));
        // Default virtual display enters via shell.js with the client's real viewport size
        // rather than stalling handshake when a physical display is present.
        mgr.config.default_virtual_display = true;
        assert_eq!(mgr.headless_vdd_mode(1), None);
        assert_eq!(mgr.headless_vdd_mode(0), Some((1920, 1080, 60)));
        mgr.config.default_virtual_display = false;
        mgr.config.stream_settings.resolution = "1440p".into();
        for (fps, hz) in [(0, 60), (15, 30), (144, 144), (240, 240), (360, 240)] {
            mgr.config.stream_settings.fps = fps;
            assert_eq!(mgr.headless_vdd_mode(0), Some((2560, 1440, hz)));
        }
        mgr.vdd_lease_id = Some("existing".into());
        assert_eq!(mgr.headless_vdd_mode(0), None);
    }

    #[test]
    fn stream_settings_merged_clamps_values_and_resolves_hdr_444_conflict() {
        let base = StreamSettings::default();
        let patch = serde_json::json!({
            "quality_preset": "custom",
            "bitrate_mbps": 999,
            "fps": 500,
            "hdr": true,
            "chroma_444": true
        });
        let merged = base.merged(patch.as_object().unwrap()).unwrap();
        assert_eq!(merged.quality_preset, "custom");
        assert_eq!(merged.bitrate_mbps, 120);
        assert_eq!(merged.fps, 240);
        assert!(merged.hdr);
        assert!(!merged.chroma_444);

        let flip = serde_json::json!({ "chroma_444": true });
        let merged2 = merged.merged(flip.as_object().unwrap()).unwrap();
        assert!(merged2.chroma_444);
        assert!(!merged2.hdr);
    }

    #[test]
    fn physical_display_filter_excludes_virtual_panels() {
        assert!(is_virtual_display(r"\\?\DISPLAY#MTT1337#3&1234", "Generic Monitor"));
        assert!(is_virtual_display(r"MONITOR\mtt1337\0001", ""));
        assert!(is_virtual_display("ROOT\\DISPLAY\\0001", "Virtual Display Adapter"));
        assert!(!is_virtual_display(r"MONITOR\MTT13370\0001", "Generic Monitor"));
        assert!(!is_virtual_display(r"\\?\DISPLAY#DEL4098#1", "Dell LCD"));
    }

    #[test]
    fn ending_display_owner_stops_heartbeat_even_with_other_sessions() {
        for owner in [Some("owner"), None] {
            let mut mgr = session_test_manager();
            mgr.record_session_handshake(owner);
            mgr.record_session_handshake(Some("other"));
            mgr.vdd_lease_id = Some("lease".into());
            mgr.vdd_lease_owner_session = owner.map(str::to_owned);
            let (cancel, heartbeat) = watch::channel(false);
            mgr.vdd_heartbeat_cancel = Some(cancel);

            mgr.prepare_session_end(owner, None);

            assert!(mgr.has_live_sessions());
            assert!(heartbeat.has_changed().is_err());
            assert!(mgr.vdd_lease_id.is_none());
            assert_eq!(mgr.vdd_pending_release.as_deref(), Some("lease"));
        }
    }

    #[test]
    fn vdd_heartbeat_checks_display_and_lease_identity() {
        for (virtual_active, active_lease_id, lost) in [
            (true, Some("lease"), false),
            (false, Some("lease"), true),
            (true, Some("another_lease"), true),
            (true, None, true),
        ] {
            let status = VddStatus {
                virtual_active,
                active_lease_id: active_lease_id.map(str::to_owned),
                ..VddStatus::default()
            };
            assert_eq!(vdd_heartbeat_lost_lease("lease", Ok(status)), lost);
        }
    }

    #[test]
    fn vdd_heartbeat_distinguishes_rejection_from_transport_failure() {
        for error in ["no matching unexpired VDD lease", "service is stopping"] {
            assert!(vdd_heartbeat_lost_lease("lease", Err(error.into())));
        }
        for error in [
            "读取虚拟显示器响应失败: timed out",
            "虚拟显示器响应提前结束",
            "VDD pipe request timed out",
        ] {
            assert!(!vdd_heartbeat_lost_lease("lease", Err(error.into())));
        }
    }

    #[tokio::test]
    async fn vdd_enter_from_another_session_preserves_active_lease() {
        let mut mgr = session_test_manager();
        mgr.host_status = "ready".into();
        let now = Instant::now();
        mgr.register_live_session("owner", now);
        mgr.register_live_session("caller", now);
        mgr.vdd_lease_id = Some("lease".into());
        mgr.vdd_lease_owner_session = Some("owner".into());
        let (cancel, heartbeat) = watch::channel(false);
        mgr.vdd_heartbeat_cancel = Some(cancel);
        let state = Arc::new(Mutex::new(mgr));

        let response = enter_vdd(&state, Some("caller"), 1920, 1080, 60, 0)
            .await
            .unwrap_or_else(vdd_fallback);
        assert_eq!(
            response,
            json!({
                "ok": false,
                "virtual_active": false,
                "fallback": "physical",
                "error": "虚拟屏正被其他会话使用",
            })
        );

        let mut mgr = state.lock().await;
        assert_eq!(
            mgr.authorized_vdd_session(Some("owner")).unwrap(),
            Some("owner")
        );
        assert!(mgr.authorized_vdd_session(None).is_err());
        assert_eq!(mgr.vdd_lease_id.as_deref(), Some("lease"));
        assert_eq!(mgr.vdd_lease_owner_session.as_deref(), Some("owner"));
        assert!(mgr.vdd_pending_release.is_none());
        assert!(heartbeat.has_changed().is_ok());

        mgr.register_live_session("owner", now);
        assert_eq!(mgr.authorized_vdd_session(None).unwrap(), Some("owner"));
    }

    #[test]
    fn expiring_the_vdd_owner_queues_release_while_another_session_is_live() {
        let mut mgr = session_test_manager();
        let now = Instant::now();
        mgr.register_live_session("owner", now - LIVE_SESSION_TTL - Duration::from_secs(1));
        mgr.register_live_session("caller", now);
        mgr.vdd_lease_id = Some("lease".into());
        mgr.vdd_lease_owner_session = Some("owner".into());

        mgr.prune_stale_live_sessions(now);

        assert!(mgr.vdd_lease_id.is_none());
        assert!(mgr.vdd_lease_owner_session.is_none());
        assert_eq!(mgr.vdd_pending_release.as_deref(), Some("lease"));
        assert!(!mgr.needs_disconnect_cleanup());
        assert_eq!(mgr.authorized_vdd_session(None).unwrap(), Some("caller"));
    }

    #[tokio::test]
    async fn disabled_host_retries_release_then_locks_once_before_curtain_cleanup() {
        let mut mgr = session_test_manager();
        mgr.record_session_handshake(Some("owner"));
        mgr.config.host_enabled = false;
        mgr.disconnect_live_sessions();
        mgr.vdd_pending_release = Some("lease".into());

        let result = mgr.lock_after_release(Err("offline".into()), async || {
            panic!("must not lock before release")
        }).await;
        assert_eq!(result, Err("503 Service Unavailable"));
        assert_eq!(mgr.vdd_pending_release.as_deref(), Some("lease"));
        assert!(mgr.pending_disconnect.unwrap().should_lock);

        mgr.vdd_pending_release = None;
        #[cfg(any(windows, target_os = "macos"))]
        {
            let result = mgr.lock_after_release(Ok(()), async || false).await;
            assert_eq!(result, Err("500 Internal Server Error"));
            assert!(mgr.pending_disconnect.unwrap().should_lock);
        }
        assert!(mgr.needs_disconnect_cleanup());
        assert_eq!(mgr.lock_after_release(Ok(()), async || true).await, Ok(true));
        assert!(!mgr.pending_disconnect.unwrap().should_lock);
        assert!(mgr.needs_disconnect_cleanup());
        let retry = mgr.lock_after_release(Ok(()), async || panic!("duplicate lock")).await;
        assert_eq!(retry, Ok(false));
        mgr.clear_remote_session();
        assert!(!mgr.needs_disconnect_cleanup());
    }

    #[test]
    fn vdd_status_probe_failure_preserves_installation_state() {
        let mut mgr = session_test_manager();
        assert!(mgr.set_vdd_capabilities(true, None));
        assert!(mgr.virtual_display_supported);
        assert!(!mgr.virtual_display_installed);

        assert!(mgr.set_vdd_capabilities(true, Some(true)));
        assert!(!mgr.set_vdd_capabilities(true, None));
        assert!(mgr.virtual_display_installed);

        assert!(mgr.set_vdd_capabilities(true, Some(false)));
        assert!(!mgr.virtual_display_installed);
    }

    #[test]
    fn expiring_the_last_live_session_obeys_auto_lock_even_without_a_lease_or_curtain() {
        for enabled in [true, false] {
            for session in [Some("controller"), None] {
                let mut mgr = session_test_manager();
                mgr.config.auto_lock_on_disconnect = enabled;
                mgr.record_session_handshake(session);
                let deadline = mgr.last_remote_activity.unwrap() + LIVE_SESSION_TTL;
                mgr.prune_stale_live_sessions(deadline);
                assert!(mgr.pending_disconnect.is_none());
                mgr.prune_stale_live_sessions(deadline + Duration::from_millis(1));
                let end = mgr.pending_disconnect.unwrap();
                assert_eq!(end.should_lock, enabled);
                assert_eq!(end.handshake_gen, mgr.handshake_generation);
                assert!(!mgr.has_live_sessions());
                mgr.clear_remote_session();
                mgr.prune_stale_live_sessions(deadline + Duration::from_secs(1));
                assert!(mgr.pending_disconnect.is_none());
            }
        }
    }

    #[test]
    fn expiry_is_pending_only_until_a_live_session_resumes() {
        let mut mgr = session_test_manager();
        let now = Instant::now();
        mgr.register_live_session("expired", now - LIVE_SESSION_TTL - Duration::from_secs(1));
        mgr.legacy_session_seen_at = Some(now);
        mgr.prune_stale_live_sessions(now);
        assert!(mgr.pending_disconnect.is_none());
        let later = now + LIVE_SESSION_TTL + Duration::from_secs(1);
        assert!(mgr.accept_action_session(&HostAction::SessionEndGen(None), Some("other"), later));
        assert!(mgr.pending_disconnect.unwrap().should_lock);
        assert!(mgr.accept_action_session(&HostAction::PrivacyStatus, Some("resumed"), later));
        assert!(mgr.pending_disconnect.is_none());
        mgr.disconnect_live_sessions();
        assert!(mgr.pending_disconnect.unwrap().should_lock);
        mgr.record_session_handshake(None);
        assert!(mgr.pending_disconnect.is_none());
    }

    #[test]
    fn expiring_the_last_live_session_queues_vdd_release() {
        let mut mgr = session_test_manager();
        let now = Instant::now();
        let expired = now - LIVE_SESSION_TTL - Duration::from_secs(1);
        mgr.register_live_session("expired", expired);
        mgr.legacy_session_seen_at = Some(now);
        mgr.vdd_lease_id = Some("lease".into());
        let (cancel, heartbeat) = watch::channel(false);
        mgr.vdd_heartbeat_cancel = Some(cancel);

        mgr.prune_stale_live_sessions(now);
        assert_eq!(mgr.vdd_lease_id.as_deref(), Some("lease"));
        assert!(heartbeat.has_changed().is_ok());

        mgr.prune_stale_live_sessions(now + LIVE_SESSION_TTL + Duration::from_secs(1));
        mgr.register_live_session("new", Instant::now());
        assert!(mgr.vdd_lease_id.is_none());
        assert_eq!(mgr.vdd_pending_release.as_deref(), Some("lease"));
        assert!(heartbeat.has_changed().is_err());
    }

    fn session_test_status(curtain_active: bool) -> crate::native_ui::PrivacyCurtainOutcome {
        crate::native_ui::PrivacyCurtainOutcome {
            curtain_active,
            curtain_desired: curtain_active,
            backup_ready: curtain_active,
            topology_restored: !curtain_active,
            layout_complete: true,
            privacy_gen: if curtain_active { 17 } else { 0 },
        }
    }

    fn set_test_curtain_owner(mgr: &mut HostManager, session: &str) {
        set_test_curtain_owner_for_gen(mgr, session, 17);
    }

    fn set_test_curtain_owner_for_gen(mgr: &mut HostManager, session: &str, privacy_gen: u64) {
        mgr.finish_curtain_enable(
            Some(session.to_string()),
            mgr.handshake_generation,
            &Ok(crate::native_ui::PrivacyCurtainOutcome {
                privacy_gen,
                ..session_test_status(true)
            }),
        );
    }

    #[test]
    fn curtain_owner_is_cleared_only_when_the_curtain_is_inactive_and_undesired() {
        let mut status = session_test_status(false);
        status.curtain_desired = true;
        assert!(!should_clear_curtain_owner_on_disable(&status));

        status.curtain_desired = false;
        assert!(should_clear_curtain_owner_on_disable(&status));

        status.curtain_active = true;
        assert!(!should_clear_curtain_owner_on_disable(&status));
    }

    #[test]
    fn curtain_only_enable_preserves_another_sessions_exclusion() {
        let mut mgr = session_test_manager();
        mgr.record_session_handshake(Some("A"));
        set_test_curtain_owner(&mut mgr, "A");
        mgr.record_session_handshake(Some("B"));

        assert!(mgr.should_preserve_existing_exclusion_on_enable(Some("B"), false, true));
        let status = session_test_status(true);
        mgr.finish_curtain_enable(Some("B".into()), mgr.handshake_generation, &Ok(status));

        assert_eq!(mgr.curtain_owner_sessions, [("A".into(), 17), ("B".into(), 17)]);
        assert!(mgr.prepare_manual_privacy_disable(Some("B"), Some(17), 17).is_none());
        assert_eq!(mgr.curtain_owner_sessions, [("A".into(), 17)]);
    }

    #[test]
    fn curtain_only_enable_checks_exclusion_and_other_owners() {
        let mut mgr = session_test_manager();
        assert!(!mgr.should_preserve_existing_exclusion_on_enable(Some("B"), false, true));

        mgr.record_session_handshake(Some("A"));
        set_test_curtain_owner(&mut mgr, "A");
        assert!(!mgr.should_preserve_existing_exclusion_on_enable(Some("A"), false, true));
        assert!(!mgr.should_preserve_existing_exclusion_on_enable(Some("B"), false, false));
        assert!(!mgr.should_preserve_existing_exclusion_on_enable(Some("B"), true, true));
        assert!(mgr.should_preserve_existing_exclusion_on_enable(None, false, true));
    }

    #[test]
    fn curtain_only_enable_counts_legacy_privacy_as_a_distinct_owner() {
        let mut mgr = session_test_manager();
        mgr.record_session_handshake(None);
        mgr.finish_curtain_enable(None, mgr.handshake_generation, &Ok(session_test_status(true)));

        assert!(mgr.should_preserve_existing_exclusion_on_enable(Some("B"), false, true));
        assert!(!mgr.should_preserve_existing_exclusion_on_enable(None, false, true));
    }

    #[test]
    fn failed_curtain_enable_preserves_the_owner() {
        let mut mgr = session_test_manager();
        mgr.record_session_handshake(Some("A"));
        set_test_curtain_owner(&mut mgr, "A");
        mgr.record_session_handshake(Some("B"));
        let action_handshake_gen = mgr.handshake_generation;

        mgr.finish_curtain_enable(
            Some("B".to_string()),
            action_handshake_gen,
            &Err("privacy curtain update failed"),
        );

        assert_eq!(mgr.curtain_owner_sessions, [("A".into(), 17)]);
        assert_eq!(mgr.curtain_owner_handshake_gen, 1);
    }

    #[test]
    fn curtain_enable_claims_ownership_despite_a_concurrent_handshake() {
        let mut mgr = session_test_manager();
        mgr.record_session_handshake(Some("A"));
        set_test_curtain_owner(&mut mgr, "A");
        mgr.record_session_handshake(Some("B"));
        let action_handshake_gen = mgr.handshake_generation;
        mgr.record_session_handshake(Some("C"));

        let mut status = session_test_status(false);
        status.curtain_desired = true;
        let outcome = Ok(status);
        mgr.finish_curtain_enable(Some("B".to_string()), action_handshake_gen, &outcome);
        assert_eq!(mgr.curtain_owner_sessions, [("A".into(), 17), ("B".into(), 0)]);
        assert_eq!(mgr.curtain_owner_handshake_gen, action_handshake_gen);
        assert_eq!(mgr.active_remote_session.as_deref(), Some("C"));
    }

    #[test]
    fn session_end_locks_when_the_curtain_owner_leaves_last() {
        let mut mgr = session_test_manager();
        mgr.record_session_handshake(Some("A"));
        set_test_curtain_owner(&mut mgr, "A");
        mgr.record_session_handshake(Some("B"));
        assert!(mgr.prepare_session_end(Some("B"), Some(17)).is_none());
        assert_eq!(live_session_ids(&mgr), ["A"]);
        assert_eq!(mgr.active_remote_session.as_deref(), Some("A"));
        assert_eq!(mgr.curtain_owner_sessions, [("A".into(), 17)]);

        let end = mgr.prepare_session_end(Some("A"), Some(12)).unwrap();
        assert!(end.should_lock);
        assert_eq!(end.disable_gen, None);
        mgr.finish_session_end(end, true);
        assert!(mgr.live_sessions.is_empty());
        assert_eq!(mgr.active_remote_session, None);
        assert!(mgr.curtain_owner_sessions.is_empty());
        assert!(mgr.prepare_session_end(Some("A"), None).is_none());
    }

    #[test]
    fn disconnecting_one_curtain_owner_preserves_the_other_owners_privacy() {
        let mut mgr = session_test_manager();
        mgr.record_session_handshake(Some("A"));
        set_test_curtain_owner(&mut mgr, "A");
        mgr.record_session_handshake(Some("B"));
        set_test_curtain_owner(&mut mgr, "B");
        set_test_curtain_owner_for_gen(&mut mgr, "B", 19);
        assert_eq!(mgr.curtain_owner_sessions, [("A".into(), 17), ("B".into(), 19)]);

        assert!(mgr.prepare_session_end(Some("B"), Some(19)).is_none());
        assert_eq!(mgr.curtain_owner_sessions, [("A".into(), 17)]);
        assert_eq!(live_session_ids(&mgr), ["A"]);

        let end = mgr.prepare_session_end(Some("A"), Some(17)).unwrap();
        assert!(end.should_lock);
        assert_eq!(end.disable_gen, None);
        mgr.finish_session_end(end, true);
        assert!(mgr.curtain_owner_sessions.is_empty());
        assert_eq!(mgr.curtain_owner_handshake_gen, 0);
    }

    #[test]
    fn manually_disabling_one_curtain_owner_preserves_the_other_owners_privacy() {
        let mut mgr = session_test_manager();
        mgr.record_session_handshake(Some("A"));
        set_test_curtain_owner(&mut mgr, "A");
        mgr.record_session_handshake(Some("B"));
        set_test_curtain_owner(&mut mgr, "B");
        assert_eq!(mgr.curtain_owner_sessions, [("A".into(), 17), ("B".into(), 17)]);

        assert_eq!(mgr.prepare_manual_privacy_disable(Some("B"), Some(17), 17), None);
        assert_eq!(mgr.curtain_owner_sessions, [("A".into(), 17)]);
        assert_eq!(live_session_ids(&mgr), ["A", "B"]);
    }

    #[test]
    fn remaining_curtain_owner_can_manually_disable_with_an_older_generation() {
        let mut mgr = session_test_manager();
        mgr.record_session_handshake(Some("A"));
        set_test_curtain_owner_for_gen(&mut mgr, "A", 2);
        mgr.record_session_handshake(Some("B"));
        set_test_curtain_owner_for_gen(&mut mgr, "B", 4);

        assert!(mgr.prepare_session_end(Some("B"), Some(4)).is_none());
        assert_eq!(mgr.curtain_owner_sessions, [("A".into(), 2)]);
        assert_eq!(
            mgr.prepare_manual_privacy_disable(Some("A"), Some(2), 4),
            Some(PrivacyAction::Disable(Some(4)))
        );
        assert!(mgr.curtain_owner_sessions.is_empty());
    }

    #[test]
    fn stale_manual_privacy_disable_preserves_reenabled_curtain_ownership() {
        let mut mgr = session_test_manager();
        mgr.record_session_handshake(Some("A"));
        set_test_curtain_owner_for_gen(&mut mgr, "A", 2);
        assert_eq!(
            mgr.prepare_manual_privacy_disable(Some("A"), Some(2), 2),
            Some(PrivacyAction::Disable(Some(2)))
        );
        set_test_curtain_owner_for_gen(&mut mgr, "A", 6);

        assert_eq!(mgr.prepare_manual_privacy_disable(Some("A"), Some(2), 6), None);
        assert_eq!(mgr.curtain_owner_sessions, [("A".into(), 6)]);
        assert_eq!(
            mgr.prepare_manual_privacy_disable(Some("A"), Some(6), 6),
            Some(PrivacyAction::Disable(Some(6)))
        );
    }

    #[test]
    fn manual_privacy_disable_checks_legacy_ownership_and_non_owner_generation() {
        let mut mgr = session_test_manager();
        mgr.record_session_handshake(None);
        mgr.finish_curtain_enable(None, mgr.handshake_generation, &Ok(session_test_status(true)));

        assert_eq!(mgr.prepare_manual_privacy_disable(Some("A"), Some(2), 17), None);
        assert_eq!(mgr.prepare_manual_privacy_disable(None, Some(2), 17), None);
        assert_eq!(mgr.legacy_curtain_owner, Some(17));
        assert_eq!(
            mgr.prepare_manual_privacy_disable(None, Some(17), 21),
            Some(PrivacyAction::Disable(Some(21)))
        );
        assert_eq!(mgr.legacy_curtain_owner, None);
        assert_eq!(
            mgr.prepare_manual_privacy_disable(None, Some(2), 21),
            Some(PrivacyAction::Disable(Some(2)))
        );
    }

    #[test]
    fn expired_curtain_owner_does_not_block_teardown_when_last_live_session_ends() {
        let mut mgr = session_test_manager();
        mgr.record_session_handshake(Some("A"));
        set_test_curtain_owner(&mut mgr, "A");
        mgr.record_session_handshake(Some("B"));
        let now = mgr.live_sessions[1].1;
        mgr.live_sessions[0].1 = now - LIVE_SESSION_TTL - Duration::from_secs(1);

        mgr.prune_stale_live_sessions(now);
        assert_eq!(live_session_ids(&mgr), ["B"]);
        assert!(mgr.curtain_owner_sessions.is_empty());

        let end = mgr.prepare_session_end(Some("B"), Some(17)).unwrap();
        assert!(end.should_lock);
        assert_eq!(end.disable_gen, None);
    }

    #[test]
    fn legacy_curtain_owner_keeps_privacy_when_named_owner_disconnects() {
        let mut mgr = session_test_manager();
        mgr.record_session_handshake(None);
        mgr.finish_curtain_enable(None, mgr.handshake_generation, &Ok(session_test_status(true)));
        mgr.record_session_handshake(Some("A"));
        set_test_curtain_owner(&mut mgr, "A");

        assert!(mgr.prepare_session_end(Some("A"), Some(17)).is_none());
        assert_eq!(mgr.legacy_curtain_owner, Some(17));

        let end = mgr.prepare_session_end(None, Some(17)).unwrap();
        assert!(end.should_lock);
        assert_eq!(end.disable_gen, None);
        assert_eq!(mgr.legacy_curtain_owner, None);
    }

    #[test]
    fn curtain_owner_teardown_preserves_another_live_session() {
        let mut mgr = session_test_manager();
        mgr.record_session_handshake(Some("A"));
        set_test_curtain_owner(&mut mgr, "A");
        mgr.record_session_handshake(Some("B"));

        let b_activity = mgr.last_remote_activity;
        let end = mgr.prepare_session_end(Some("A"), Some(17)).unwrap();
        assert!(!end.should_lock);
        assert_eq!(end.disable_gen, None);

        mgr.finish_session_end(end, true);
        assert!(mgr.curtain_owner_sessions.is_empty());
        assert_eq!(mgr.curtain_owner_handshake_gen, 0);
        assert_eq!(live_session_ids(&mgr), ["B"]);
        assert_eq!(mgr.active_remote_session.as_deref(), Some("B"));
        assert_eq!(mgr.active_session_handshake_gen, 2);
        assert_eq!(mgr.last_remote_activity, b_activity);
    }

    #[test]
    fn desired_curtain_survives_non_owner_session_end_while_inactive() {
        let mut mgr = session_test_manager();
        mgr.record_session_handshake(Some("A"));
        let mut status = session_test_status(true);
        status.curtain_active = false;
        mgr.finish_curtain_enable(Some("A".into()), mgr.handshake_generation, &Ok(status));
        mgr.record_session_handshake(Some("B"));
        mgr.record_session_handshake(None);

        for session in [Some("B"), None] {
            assert!(mgr.prepare_session_end(session, Some(0)).is_none());
            assert_eq!(mgr.curtain_owner_sessions, [("A".into(), 17)]);
        }
        assert_eq!(live_session_ids(&mgr), ["A"]);
        assert!(mgr.legacy_session_seen_at.is_none());
    }

    #[test]
    fn named_session_disconnect_can_lock_after_legacy_session_expires() {
        let mut mgr = session_test_manager();
        mgr.record_session_handshake(None);
        mgr.finish_curtain_enable(None, mgr.handshake_generation, &Ok(session_test_status(true)));
        mgr.record_session_handshake(Some("B"));
        let now = mgr.live_sessions[0].1;
        mgr.legacy_session_seen_at = Some(now - LIVE_SESSION_TTL - Duration::from_secs(1));

        assert!(mgr.accept_action_session(&HostAction::SessionEndGen(Some(0)), Some("B"), now));
        assert!(mgr.legacy_session_seen_at.is_none());
        assert_eq!(mgr.legacy_curtain_owner, None);

        let end = mgr.prepare_session_end(Some("B"), Some(0)).unwrap();
        assert!(end.should_lock);
        assert!(mgr.live_sessions.is_empty());
    }

    #[test]
    fn legacy_session_end_preserves_a_named_session_without_a_curtain() {
        let mut mgr = session_test_manager();
        mgr.record_session_handshake(Some("B"));
        mgr.record_session_handshake(None);

        let end = mgr.prepare_session_end(None, None).unwrap();
        assert!(!end.should_lock);
        mgr.finish_session_end(end, true);
        assert!(mgr.legacy_session_seen_at.is_none());
        assert!(mgr.prepare_session_end(None, None).is_none());
        assert_eq!(live_session_ids(&mgr), ["B"]);
        assert_eq!(mgr.active_remote_session.as_deref(), Some("B"));
        assert_eq!(mgr.active_session_handshake_gen, 1);
        assert_eq!(mgr.handshake_generation, 2);
    }

    #[test]
    fn legacy_handshake_retries_end_once() {
        let mut mgr = session_test_manager();
        mgr.record_session_handshake(None);
        mgr.record_session_handshake(None);
        assert!(mgr.legacy_session_seen_at.is_some());
        let end = mgr.prepare_session_end(None, None).unwrap();
        assert!(end.should_lock);
        assert!(mgr.legacy_session_seen_at.is_none());
        assert!(mgr.prepare_session_end(None, None).is_none());
    }

    #[test]
    fn legacy_session_and_curtain_owner_expire_after_last_activity() {
        let mut mgr = session_test_manager();
        mgr.record_session_handshake(None);
        mgr.finish_curtain_enable(None, mgr.handshake_generation, &Ok(session_test_status(true)));
        let seen = mgr.legacy_session_seen_at.unwrap();
        let refreshed = seen + LIVE_SESSION_TTL;
        assert!(mgr.accept_action_session(&HostAction::PrivacyStatus, None, refreshed));
        mgr.prune_stale_live_sessions(refreshed + LIVE_SESSION_TTL);
        assert_eq!(mgr.legacy_session_seen_at, Some(refreshed));
        assert_eq!(mgr.legacy_curtain_owner, Some(17));

        mgr.prune_stale_live_sessions(refreshed + LIVE_SESSION_TTL + Duration::from_millis(1));
        assert!(mgr.legacy_session_seen_at.is_none());
        assert_eq!(mgr.legacy_curtain_owner, None);
    }

    #[test]
    fn late_non_handshake_actions_preserve_the_order_of_live_sessions() {
        let mut mgr = session_test_manager();
        mgr.record_session_handshake(Some("A"));
        mgr.record_session_handshake(Some("B"));

        let now = Instant::now();
        for action in ["privacy_on", "privacy_status", "privacy_off", "lock_screen"] {
            let action = parse_host_action(action).unwrap();
            assert!(mgr.accept_action_session(&action, Some("A"), now));
            assert_eq!(live_session_ids(&mgr), ["A", "B"]);
            assert_eq!(mgr.live_sessions[0].1, now);
            assert_eq!(mgr.active_remote_session.as_deref(), Some("B"));
            assert_eq!(mgr.active_session_handshake_gen, 2);
        }
    }

    #[test]
    fn privacy_status_resumes_a_pruned_session_until_its_last_disconnect() {
        let mut mgr = session_test_manager();
        mgr.record_session_handshake(Some("A"));
        mgr.record_session_handshake(Some("B"));
        let now = Instant::now();
        mgr.live_sessions[0].1 = now - LIVE_SESSION_TTL - Duration::from_secs(1);
        mgr.prune_stale_live_sessions(now);
        assert_eq!(live_session_ids(&mgr), ["B"]);

        assert!(mgr.accept_action_session(&HostAction::PrivacyStatus, Some("A"), now));
        assert_eq!(live_session_ids(&mgr), ["A", "B"]);
        assert_eq!(mgr.live_sessions[0].1, now);
        assert_eq!(mgr.active_remote_session.as_deref(), Some("B"));

        let end = mgr.prepare_session_end(Some("B"), None).unwrap();
        assert!(!end.should_lock);
        mgr.finish_session_end(end, true);
        let end = mgr.prepare_session_end(Some("A"), None).unwrap();
        assert!(end.should_lock);
    }

    #[test]
    fn ended_session_actions_are_rejected_before_dispatch() {
        let mut mgr = session_test_manager();
        mgr.record_session_handshake(Some("A"));
        let end = mgr.prepare_session_end(Some("A"), None).unwrap();
        mgr.finish_session_end(end, true);
        mgr.record_session_handshake(Some("B"));
        set_test_curtain_owner(&mut mgr, "B");
        let live = mgr.live_sessions.clone();
        let later = live[0].1 + LIVE_SESSION_TTL + Duration::from_secs(1);

        for action in [
            "privacy_status",
            "privacy_off",
            "privacy_on",
            "privacy_on_curtain_only",
            "privacy_exclude_physical:17",
            "lock_screen",
            "session_end",
        ] {
            let parsed = parse_host_action(action).unwrap();
            assert!(!mgr.accept_action_session(&parsed, Some("A"), later), "{action}");
            assert_eq!(mgr.live_sessions, live);
            assert_eq!(mgr.curtain_owner_sessions, [("B".into(), 17)]);
        }
        set_test_curtain_owner(&mut mgr, "A");
        assert_eq!(mgr.curtain_owner_sessions, [("B".into(), 17)]);
    }

    #[tokio::test]
    async fn handshake_reports_only_the_requesting_sessions_active_vdd_lease() {
        let mut mgr = session_test_manager();
        mgr.host_status = "ready".into();
        mgr.cert_sha256 = "test-cert".into();
        let ts = unix_now();
        let sig = crate::protocol::sign_handshake(&mgr.config.passcode, ts);
        let state = Arc::new(Mutex::new(mgr));
        let query = |sid: &str| format!("ts={ts}&sig={sig}&session={sid}");

        // Simulate a lease acquired after the initial handshake snapshot.
        let response = serve_handshake(&state, &query("A"), |_, _, _| async {
            let mut mgr = state.lock().await;
            mgr.vdd_lease_id = Some("lease".into());
            mgr.vdd_lease_owner_session = Some("A".into());
            Some("123456".into())
        }).await.unwrap();
        assert!(response.virtual_display_active);
        for (sid, active) in [("B", false), ("A", true)] {
            let response = serve_handshake(&state, &query(sid), |_, _, _| async { Some("123456".into()) })
                .await.unwrap();
            assert_eq!(response.virtual_display_active, active);
        }
        state.lock().await.cancel_active_vdd_lease();
        let response = serve_handshake(&state, &query("A"), |_, _, _| async { Some("123456".into()) })
            .await.unwrap();
        assert!(!response.virtual_display_active);
    }

    #[tokio::test]
    async fn ended_session_cannot_handshake_but_a_fresh_session_can() {
        let mut mgr = session_test_manager();
        mgr.host_status = "ready".into();
        mgr.cert_sha256 = "test-cert".into();
        mgr.virtual_display_installed = true;
        mgr.record_session_handshake(Some("A"));
        assert!(mgr.prepare_session_end(Some("A"), None).is_some());
        let handshake_generation = mgr.handshake_generation;
        let last_remote_activity = mgr.last_remote_activity;

        mgr.record_session_handshake(Some("A"));
        assert!(mgr.session_has_ended(Some("A")));
        assert!(mgr.live_sessions.is_empty());
        assert_eq!(mgr.handshake_generation, handshake_generation);
        assert_eq!(mgr.last_remote_activity, last_remote_activity);

        let ts = unix_now();
        let sig = crate::protocol::sign_handshake(&mgr.config.passcode, ts);
        let state = Arc::new(Mutex::new(mgr));
        let ended_query = format!("ts={ts}&sig={sig}&session=A");
        let result = serve_handshake(&state, &ended_query, |_, _, _| async {
            panic!("ended sessions must be rejected before PIN issuance");
        })
        .await;
        assert_eq!(result.unwrap_err(), "503 Service Unavailable");
        {
            let mgr = state.lock().await;
            assert!(mgr.session_has_ended(Some("A")));
            assert!(mgr.live_sessions.is_empty());
        }

        let fresh_query = format!("ts={ts}&sig={sig}&session=B");
        let result = serve_handshake(&state, &fresh_query, |_, _, _| async { Some("123456".into()) })
            .await
            .unwrap();
        assert_eq!(result.access_pin, "123456");
        assert!(!result.virtual_display_ready);
        let mgr = state.lock().await;
        assert!(mgr.session_has_ended(Some("A")));
        assert_eq!(live_session_ids(&mgr), ["B"]);
    }

    #[tokio::test]
    async fn session_ended_during_pin_issuance_cannot_handshake() {
        let mut mgr = session_test_manager();
        mgr.host_status = "ready".into();
        mgr.cert_sha256 = "test-cert".into();
        mgr.record_session_handshake(Some("A"));
        let ts = unix_now();
        let sig = crate::protocol::sign_handshake(&mgr.config.passcode, ts);
        let query = format!("ts={ts}&sig={sig}&session=A");
        let state = Arc::new(Mutex::new(mgr));

        let result = serve_handshake(&state, &query, |_, _, _| async {
            let mut mgr = state.lock().await;
            let action = HostAction::SessionEndGen(None);
            assert!(mgr.accept_action_session(&action, Some("A"), Instant::now()));
            let end = mgr.prepare_session_end(Some("A"), None).unwrap();
            mgr.finish_session_end(end, true);
            Some("123456".into())
        })
        .await;
        assert_eq!(result.unwrap_err(), "503 Service Unavailable");
        let mgr = state.lock().await;
        assert!(mgr.session_has_ended(Some("A")));
        assert!(mgr.live_sessions.is_empty());
        assert!(mgr.pin_use.is_none());
    }

    #[test]
    fn silent_named_session_can_end_and_auto_lock_after_other_named_sessions_expire() {
        let mut mgr = session_test_manager();
        mgr.record_session_handshake(Some("stale"));
        mgr.record_session_handshake(Some("active"));
        let last_activity = mgr.last_remote_activity.unwrap();
        let now = last_activity + LIVE_SESSION_TTL + Duration::from_secs(1);

        assert!(mgr.accept_action_session(
            &HostAction::SessionEndGen(Some(17)),
            Some("active"),
            now,
        ));
        assert_eq!(mgr.live_sessions, [("active".into(), last_activity)]);
        assert!(mgr.legacy_session_seen_at.is_none());
        // Without a curtain owner, this named session can only end if it was live.
        let end = mgr.prepare_session_end(Some("active"), Some(17)).unwrap();
        assert!(end.should_lock);
        assert!(mgr.live_sessions.is_empty());
    }

    #[test]
    fn silent_legacy_session_can_end_after_named_sessions_expire() {
        let mut mgr = session_test_manager();
        mgr.record_session_handshake(Some("stale"));
        mgr.record_session_handshake(None);
        let last_activity = mgr.legacy_session_seen_at.unwrap();
        let now = last_activity + LIVE_SESSION_TTL + Duration::from_secs(1);

        assert!(mgr.accept_action_session(&HostAction::SessionEndGen(None), None, now));
        assert!(mgr.live_sessions.is_empty());
        assert_eq!(mgr.legacy_session_seen_at, Some(last_activity));
        let end = mgr.prepare_session_end(None, None).unwrap();
        assert!(end.should_lock);
        assert!(mgr.legacy_session_seen_at.is_none());
    }

    #[test]
    fn stale_session_does_not_block_auto_lock_on_disconnect() {
        let mut mgr = session_test_manager();
        mgr.record_session_handshake(Some("A"));
        mgr.record_session_handshake(Some("B"));
        let now = Instant::now();
        mgr.live_sessions[1].1 = now - LIVE_SESSION_TTL;

        mgr.prune_stale_live_sessions(now);
        assert_eq!(live_session_ids(&mgr), ["A", "B"]);
        mgr.prune_stale_live_sessions(now + Duration::from_millis(1));
        assert_eq!(live_session_ids(&mgr), ["A"]);
        assert_eq!(mgr.active_remote_session.as_deref(), Some("A"));

        let end = mgr.prepare_session_end(Some("A"), None).unwrap();
        assert!(end.should_lock);
    }

    #[test]
    fn handshake_tracks_only_the_last_sixteen_distinct_sessions() {
        let mut mgr = session_test_manager();
        for index in 0..=MAX_LIVE_SESSIONS {
            mgr.record_session_handshake(Some(&index.to_string()));
        }
        mgr.record_session_handshake(Some("1"));

        let expected: Vec<_> = (2..=MAX_LIVE_SESSIONS)
            .chain(std::iter::once(1))
            .map(|index| index.to_string())
            .collect();
        assert_eq!(live_session_ids(&mgr), expected);
        assert_eq!(mgr.active_remote_session.as_deref(), Some("1"));
    }

    #[test]
    fn lock_failure_aborts_only_when_lock_is_required() {
        assert!(should_abort_on_lock_failure(true, false));
        assert!(!should_abort_on_lock_failure(false, false));
        assert!(!should_abort_on_lock_failure(true, true));
    }

    #[test]
    fn session_end_respects_auto_lock_on_disconnect_setting() {
        let mut mgr = session_test_manager();
        mgr.config.auto_lock_on_disconnect = false;
        mgr.record_session_handshake(Some("A"));

        let end = mgr.prepare_session_end(Some("A"), None).unwrap();
        assert!(!end.should_lock);
        mgr.finish_session_end(end, true);
        assert!(mgr.last_remote_activity.is_none());
    }

    #[test]
    fn failed_named_session_end_restores_live_session_and_owner_for_retry() {
        let mut mgr = session_test_manager();
        mgr.ended_sessions = (0..MAX_ENDED_SESSIONS).map(|id| id.to_string()).collect();
        mgr.record_session_handshake(Some("A"));
        set_test_curtain_owner(&mut mgr, "A");
        mgr.record_session_handshake(Some("B"));
        let action = HostAction::SessionEndGen(Some(17));

        assert!(mgr.accept_action_session(&action, Some("A"), Instant::now()));
        let end = mgr.prepare_session_end(Some("A"), Some(17)).unwrap();
        assert!(!end.should_lock);
        assert!(mgr.session_has_ended(Some("A")));
        assert_eq!(live_session_ids(&mgr), ["B"]);
        assert!(mgr.curtain_owner_sessions.is_empty());

        mgr.rollback_failed_session_end(Some("A"), end);
        assert!(!mgr.session_has_ended(Some("A")));
        assert_eq!(mgr.ended_sessions.len(), MAX_ENDED_SESSIONS);
        assert!(mgr.session_has_ended(Some("0")));
        assert_eq!(live_session_ids(&mgr), ["A", "B"]);
        assert_eq!(mgr.curtain_owner_sessions, [("A".into(), 17)]);

        assert!(mgr.accept_action_session(&action, Some("A"), Instant::now()));
        let retry = mgr.prepare_session_end(Some("A"), Some(17)).unwrap();
        assert_eq!(retry.disable_gen, None);
        mgr.finish_session_end(retry, true);
        assert!(!mgr.accept_action_session(&action, Some("A"), Instant::now()));
        assert_eq!(live_session_ids(&mgr), ["B"]);
    }

    #[test]
    fn failed_legacy_session_end_restores_consumed_session_and_owner_for_retry() {
        let mut mgr = session_test_manager();
        mgr.config.auto_lock_on_disconnect = false;
        mgr.record_session_handshake(None);
        mgr.finish_curtain_enable(None, mgr.handshake_generation, &Ok(session_test_status(true)));
        let action = HostAction::SessionEndGen(Some(17));

        assert!(mgr.accept_action_session(&action, None, Instant::now()));
        let end = mgr.prepare_session_end(None, Some(17)).unwrap();
        assert!(!end.should_lock);
        assert!(mgr.legacy_session_seen_at.is_none());
        assert!(mgr.legacy_curtain_owner.is_none());

        mgr.rollback_failed_session_end(None, end);
        assert!(mgr.legacy_session_seen_at.is_some());
        assert_eq!(mgr.legacy_curtain_owner, Some(17));
        assert!(mgr.accept_action_session(&action, None, Instant::now()));
        let retry = mgr.prepare_session_end(None, Some(17)).unwrap();
        mgr.finish_session_end(retry, true);
        assert!(mgr.prepare_session_end(None, Some(17)).is_none());
    }

    #[test]
    fn last_legacy_session_can_retry_a_failed_disconnect_lock() {
        let mut mgr = session_test_manager();
        mgr.record_session_handshake(None);
        let handshake_gen = mgr.handshake_generation;

        assert!(mgr.accept_action_session(&HostAction::SessionEndGen(None), None, Instant::now()));
        let end = mgr.prepare_session_end(None, None).unwrap();
        assert!(end.should_lock);
        assert!(should_abort_on_lock_failure(end.should_lock, false));
        assert_eq!(end.handshake_gen_to_clear, Some(handshake_gen));
        assert!(mgr.legacy_session_seen_at.is_none());
        assert!(mgr.can_retry_session_end_lock(handshake_gen));
    }

    #[test]
    fn session_end_lock_retry_requires_no_live_session_and_an_unchanged_handshake() {
        let mut mgr = session_test_manager();
        mgr.record_session_handshake(Some("B"));
        assert!(!mgr.can_retry_session_end_lock(1));

        mgr.live_sessions[0].1 = Instant::now() - LIVE_SESSION_TTL - Duration::from_secs(1);
        assert!(mgr.can_retry_session_end_lock(1));
        assert!(mgr.live_sessions.is_empty());
        assert_eq!(mgr.active_remote_session, None);
        assert!(!mgr.can_retry_session_end_lock(0));

        mgr.legacy_session_seen_at = Some(Instant::now());
        assert!(!mgr.can_retry_session_end_lock(1));
        mgr.legacy_session_seen_at = None;
        mgr.config.auto_lock_on_disconnect = false;
        assert!(!mgr.can_retry_session_end_lock(1));
    }

    #[test]
    fn host_action_payload_serializes_physical_exclusion() {
        let body = host_action_payload(false, session_test_status(true));
        assert!(body["physicalExcluded"].is_boolean());

        // Windows native tests can change the global verification state concurrently.
        #[cfg(not(windows))]
        {
            let verified = crate::native_ui::is_physical_exclusion_verified();
            assert!(!verified);
            assert_eq!(body["physicalExcluded"].as_bool(), Some(verified));
        }
    }

    #[test]
    fn host_action_payload_serializes_curtain_desired_independently() {
        for curtain_desired in [false, true] {
            let outcome = crate::native_ui::PrivacyCurtainOutcome {
                curtain_active: !curtain_desired,
                curtain_desired,
                backup_ready: true,
                topology_restored: false,
                layout_complete: false,
                privacy_gen: 17,
            };
            let body = host_action_payload(false, outcome);
            assert_eq!(body["curtain_active"], json!(!curtain_desired));
            assert_eq!(body["curtain_desired"], json!(curtain_desired));
        }
    }

    #[test]
    fn session_end_decision_checks_legacy_owner_membership_and_generation() {
        assert_eq!(
            evaluate_session_end(Some("B"), true, true, false, true, true, Some(17)),
            SessionEndDecision::Ignore
        );
        assert_eq!(
            evaluate_session_end(None, false, true, false, true, false, None),
            SessionEndDecision::Ignore
        );
        assert_eq!(
            evaluate_session_end(Some("A"), false, false, false, false, false, None),
            SessionEndDecision::Ignore
        );
        assert_eq!(
            evaluate_session_end(None, false, false, false, false, false, Some(0)),
            SessionEndDecision::Ignore
        );
        assert_eq!(
            evaluate_session_end(None, true, false, false, false, false, Some(17)),
            SessionEndDecision::Apply {
                disable_gen: None,
                allow_lock: true,
            }
        );
        assert_eq!(
            evaluate_session_end(Some("A"), true, true, true, false, false, Some(12)),
            SessionEndDecision::Apply {
                disable_gen: Some(12),
                allow_lock: false,
            }
        );
    }

    #[test]
    fn missing_capture_permission_keeps_moonlight_alive() {
        let native = json!({"needs_permission": true, "virtual_display_supported": true});
        let caps = HostCapabilities::from_probe(false, &Value::Null, &native);
        assert_eq!(caps.health, NativeHealth::NeedsPermission);
        assert!(caps.health.is_alive());
        assert!(!caps.screen_recording_ok);
        assert!(caps.virtual_display_supported);
        assert!(!caps.virtual_display_installed);

        let display = json!({"state": "no_capture_permission"});
        let caps = HostCapabilities::from_probe(true, &display, &Value::Null);
        assert_eq!(caps.health, NativeHealth::NeedsPermission);
    }

    #[test]
    fn missing_accessibility_keeps_host_ready_to_stream() {
        let display = json!({
            "input_permission": false,
            "virtual_display": {"supported": true, "installed": true},
        });
        let caps = HostCapabilities::from_probe(true, &display, &Value::Null);
        assert_eq!(caps.health, NativeHealth::Ready);
        assert!(caps.screen_recording_ok);
        assert!(!caps.accessibility_ok);
        assert!(caps.virtual_display_installed);

        let native = json!({"needs_input_permission": true});
        let caps = HostCapabilities::from_probe(true, &Value::Null, &native);
        assert_eq!(caps.health, NativeHealth::Ready);
        assert!(!caps.accessibility_ok);
    }

    #[test]
    fn handshake_defaults_capabilities_for_older_hosts() {
        let response: HandshakeResponse = serde_json::from_value(json!({
            "hostname": "HomeLook-PC",
            "os": "windows",
            "https_port": MOONLIGHT_HTTPS_PORT,
            "access_pin": "123456",
            "cert_sha256": "fingerprint",
        })).unwrap();
        assert!(response.input_permission_ok);
        assert!(response.mac_address.is_none());
        assert!(!response.virtual_display_ready);
        assert!(!response.virtual_display_active);
        assert!(!response.default_privacy_mode);
        assert!(!response.default_virtual_display);
    }

    #[test]
    fn handshake_serializes_vdd_readiness_and_preference() {
        let mut mgr = session_test_manager();
        assert!(!mgr.config.default_virtual_display);
        mgr.config.default_virtual_display = true;
        mgr.set_vdd_capabilities(true, Some(false));
        let response = serde_json::to_value(build_handshake_response(&mgr)).unwrap();
        assert_eq!(response["virtual_display_ready"], json!(false));
        assert_eq!(response["default_virtual_display"], json!(true));

        mgr.set_vdd_capabilities(true, Some(true));
        let response = serde_json::to_value(build_handshake_response(&mgr)).unwrap();
        assert_eq!(response["virtual_display_ready"], json!(true));
    }

    #[test]
    fn partial_doh_failure_preserves_cached_ipv4_peers() {
        let now = Instant::now();
        let host = "relay.example";
        let ipv4 = "203.0.113.1".parse().unwrap();
        let ipv6 = "2001:db8::1".parse().unwrap();
        let mut cache = BootstrapCache::new();
        update_bootstrap_cache(&mut cache, host, Some(vec![ipv4]), Some(vec![]), now);
        update_bootstrap_cache(&mut cache, host, None, Some(vec![]), now);
        assert_eq!(cached_ips(&cache, host, now), vec![ipv4]);
        update_bootstrap_cache(&mut cache, host, None, Some(vec![ipv6]), now);
        assert_eq!(cached_ips(&cache, host, now), vec![ipv6, ipv4]);
        update_bootstrap_cache(&mut cache, host, Some(vec![]), Some(vec![]), now);
        assert!(cached_ips(&cache, host, now).is_empty());
    }

    #[test]
    fn protects_an_issued_pin_until_consumed_or_expired() {
        let pending = json!({"pin": "123456", "pin_consumed": false});
        let consumed = json!({"pin": "123456", "pin_consumed": true});
        let replaced = json!({"pin": "345678", "pin_consumed": false});
        let elapsed = Duration::from_secs(29);
        assert!(issued_pin_is_protected("123456", elapsed, Some(&pending)));
        assert!(issued_pin_is_protected("123456", elapsed, None));
        assert!(!issued_pin_is_protected("123456", Duration::from_secs(1), Some(&consumed)));
        assert!(!issued_pin_is_protected("123456", elapsed, Some(&replaced)));
        assert!(!issued_pin_is_protected("123456", Duration::from_secs(30), Some(&pending)));

        assert_eq!(
            decide_desktop_pin("123456", Duration::from_secs(5), Some("A"), Some("A"), Some(&pending)),
            DesktopPinAction::Reuse
        );
        assert_eq!(
            decide_desktop_pin("123456", Duration::from_secs(5), Some("A"), Some("B"), Some(&pending)),
            DesktopPinAction::Protect
        );
        assert_eq!(
            decide_desktop_pin("123456", Duration::from_secs(5), Some("A"), None, Some(&pending)),
            DesktopPinAction::Protect
        );
        assert_eq!(
            decide_desktop_pin("123456", Duration::from_secs(5), Some("A"), Some("A"), None),
            DesktopPinAction::Protect
        );
        assert_eq!(
            decide_desktop_pin("123456", Duration::from_secs(5), Some("A"), Some("A"), Some(&consumed)),
            DesktopPinAction::IssueFresh
        );
        assert_eq!(
            decide_desktop_pin("123456", Duration::from_secs(30), Some("A"), Some("A"), Some(&pending)),
            DesktopPinAction::IssueFresh
        );
    }

    #[tokio::test]
    async fn probe_bootstrap_peer_rejects_fake_ip_and_filters_public_addrs() {
        assert_eq!(
            probe_bootstrap_peer("tcp://198.18.1.44:11010").await,
            Err("拒绝代理虚假 IP".to_string())
        );
        let filtered = select_probe_public_addrs(
            vec![
                "198.18.1.44".parse().unwrap(),
                "198.19.0.1".parse().unwrap(),
                "127.0.0.1".parse().unwrap(),
                "10.0.0.1".parse().unwrap(),
                "183.230.36.171".parse().unwrap(),
                "2001:db8::1".parse().unwrap(),
            ],
            11010,
        );
        assert_eq!(
            filtered,
            vec![
                "183.230.36.171:11010".parse().unwrap(),
                "[2001:db8::1]:11010".parse().unwrap(),
            ]
        );
    }

    #[test]
    fn focus_requires_status_and_header() {
        assert!(focus_confirmed("HTTP/1.1 204 No Content\r\nX-HomeLook-Focus: 1\r\n\r\n"));
        assert!(!focus_confirmed("HTTP/1.1 204 No Content\r\n\r\n"));
        assert!(!focus_confirmed("HTTP/1.1 200 OK\r\nX-HomeLook-Focus: 1\r\n\r\n"));
    }

    #[test]
    fn test_normalize_custom_passcode_validation() {
        assert_eq!(normalize_custom_passcode(" ab-12 ").unwrap(), "AB12");
        assert_eq!(normalize_custom_passcode("k9m4pq88").unwrap(), "K9M4PQ88");
        assert!(normalize_custom_passcode("123").is_err());
        assert_eq!(normalize_custom_passcode("123456789").unwrap_err().is_empty(), false);
    }

    #[test]
    fn test_custom_resolution_scaling_and_performance_modes() {
        let base = StreamSettings::default();
        let patch: Map<String, Value> = serde_json::from_value(json!({
            "resolution": "custom",
            "custom_width": 2561,
            "custom_height": 1601,
            "scale_mode": "custom",
            "scale_percent": 135,
            "remote_dpi_scale": 148,
            "performance_mode": "latency",
            "chroma_444": true,
            "hdr": true,
            "video_enhancement": true,
        }))
        .unwrap();
        let merged = base.merged(&patch).unwrap();
        assert_eq!(merged.resolution, "custom");
        assert_eq!(merged.custom_width, 2560);
        assert_eq!(merged.custom_height, 1600);
        assert_eq!(merged.scale_mode, "custom");
        assert_eq!(merged.scale_percent, 135);
        assert_eq!(merged.remote_dpi_scale, 150);
        assert_eq!(merged.performance_mode, "latency");
        assert!(!merged.chroma_444);
        assert!(!merged.hdr);
        assert!(!merged.video_enhancement);

        let mw = merged.to_moonlight_json();
        assert_eq!(mw["stream_resolution"], "custom");
        assert_eq!(mw["stream_custom_width"], 2560);
        assert_eq!(mw["stream_custom_height"], 1600);
        assert_eq!(mw["chroma_444_enabled"], false);
        assert_eq!(mw["hdr_enabled"], false);
        assert_eq!(mw["video_enhancement"], "off");
        assert_eq!(mw["tearing_enabled"], true);
        assert_eq!(mw["video_worker"], "off");

        let quality_patch: Map<String, Value> = serde_json::from_value(json!({
            "performance_mode": "quality",
            "video_enhancement": true,
            "scale_mode": "native",
        }))
        .unwrap();
        let quality = merged.merged(&quality_patch).unwrap();
        assert_eq!(quality.performance_mode, "quality");
        assert_eq!(quality.scale_mode, "native");
        assert!(quality.video_enhancement);
        let qmw = quality.to_moonlight_json();
        assert_eq!(qmw["video_enhancement"], "on");
        assert_eq!(qmw["tearing_enabled"], false);
    }

    #[test]
    fn test_v028_config_migration() {
        let mut legacy: PersistedConfig = serde_json::from_str(
            r#"{"stream_settings":{"quality_preset":"auto","bitrate_mbps":25,"video_codec":"auto"}}"#,
        )
        .unwrap();
        assert!(!legacy.migrated_v028_defaults);
        apply_v028_config_migration(&mut legacy);
        assert!(legacy.migrated_v028_defaults);
        assert_eq!(legacy.stream_settings.quality_preset, "original");
        assert_eq!(legacy.stream_settings.bitrate_mbps, 60);
        assert_eq!(legacy.stream_settings.video_codec, "hevc");

        for preset in ["smooth", "hd", "original", "custom"] {
            let settings = StreamSettings {
                quality_preset: preset.to_string(),
                bitrate_mbps: 77,
                video_codec: "av1".to_string(),
                ..StreamSettings::default()
            };
            let mut config = PersistedConfig {
                stream_settings: settings.clone(),
                ..PersistedConfig::default()
            };
            apply_v028_config_migration(&mut config);
            assert!(config.migrated_v028_defaults);
            assert_eq!(config.stream_settings, settings);
        }

        let mut migrated: PersistedConfig = serde_json::from_str(
            r#"{"migrated_v028_defaults":true,"stream_settings":{"quality_preset":"auto","bitrate_mbps":25,"video_codec":"auto"}}"#,
        )
        .unwrap();
        let settings = migrated.stream_settings.clone();
        apply_v028_config_migration(&mut migrated);
        assert!(migrated.migrated_v028_defaults);
        assert_eq!(migrated.stream_settings, settings);
    }

    #[test]
    fn test_v023_config_migration_and_easytier_status_parsing() {
        let mut legacy: PersistedConfig = serde_json::from_str(
            r#"{"auto_lock_on_disconnect":false,"stream_settings":{"chroma_444":true,"scale_mode":"invalid"}}"#,
        )
        .unwrap();
        assert!(!legacy.migrated_v023_defaults);
        apply_v023_config_migration(&mut legacy);
        assert!(legacy.migrated_v023_defaults);
        assert!(legacy.auto_lock_on_disconnect);
        assert!(!legacy.stream_settings.chroma_444);
        assert_eq!(legacy.stream_settings.scale_mode, "contain");

        let mut migrated: PersistedConfig = serde_json::from_str(
            r#"{"migrated_v023_defaults":true,"auto_lock_on_disconnect":false,"stream_settings":{"scale_mode":"fill"}}"#,
        )
        .unwrap();
        apply_v023_config_migration(&mut migrated);
        assert!(!migrated.auto_lock_on_disconnect);
        assert_eq!(migrated.stream_settings.scale_mode, "fill");

        assert_eq!(
            parse_easytier_status("10.144.1.1 local\ntcp://relay:11010 relay", "10.144.1."),
            (false, true, false)
        );
        assert_eq!(
            parse_easytier_status("10.144.1.2/24 peer p2p", "10.144.1."),
            (true, true, true)
        );
        assert_eq!(
            parse_easytier_status("10.144.1.2/24 peer relay", "10.144.1."),
            (false, true, true)
        );
        assert_eq!(
            parse_easytier_status("10.144.1.2/24 controller.local p2p", "10.144.1."),
            (true, true, true)
        );
        assert_eq!(
            parse_easytier_status(
                r#"[
                    {"cidr":"10.65.145.1/24","ipv4":"10.65.145.1","cost":"Local"},
                    {"cidr":"","ipv4":"","cost":"p2p","hostname":"PublicServer_et2"}
                ]"#,
                "10.65.145."
            ),
            (false, true, false)
        );
        assert_eq!(
            parse_easytier_status(
                r#"[
                    {"cidr":"10.65.145.1/24","ipv4":"10.65.145.1","cost":"Local"},
                    {"cidr":"10.65.145.88/24","ipv4":"10.65.145.88","cost":"p2p"}
                ]"#,
                "10.65.145."
            ),
            (true, true, true)
        );
        assert_eq!(
            parse_easytier_status(
                r#"[
                    {"cidr":"10.65.145.1/24","ipv4":"10.65.145.1","cost":"Local"},
                    {"cidr":"","ipv4":"10.65.145.88","cost":"2"}
                ]"#,
                "10.65.145."
            ),
            (false, true, true)
        );
        assert_eq!(
            parse_easytier_status(
                "| 10.65.145.88/24 | MacBook | 2 | 20.1 |",
                "10.65.145."
            ),
            (false, true, true)
        );
    }

    #[test]
    fn unix_orphan_matching_verifies_argv_and_protects_unrelated_processes() {
        let mw_cfg = "/Users/alice/Library/Application Support/com.homelook.app/moonlightweb/settings.json";
        let host_instance = "homelook-host-123456789";
        let ps_output = format!(
            "\
  100   100 /Applications/HomeLook.app/Contents/MacOS/homelook
  201   201 /Applications/HomeLook.app/Contents/Resources/bin/moonlightweb/MoonlightWeb --autostart --https-port 48443 --config {mw_cfg} --log /tmp/server.log
  202   201 /Applications/HomeLook.app/Contents/Resources/bin/moonlightweb/StreamWorker --port 48443
  203   203 /Applications/HomeLook.app/Contents/Resources/bin/moonlightweb/MoonlightWeb --worker-service --config {mw_cfg}
  204   204 /Applications/OtherApp/MoonlightWeb --autostart --config /Users/alice/other/settings.json
  301   301 /Applications/HomeLook.app/Contents/Resources/bin/easytier/easytier-core --instance-name {host_instance} --no-tun
  302   302 /Applications/HomeLook.app/Contents/Resources/bin/easytier/easytier-core --instance-name homelook-host --no-tun
  303   303 /Applications/HomeLook.app/Contents/Resources/bin/easytier/easytier-core --instance-name homelook-client-987654321 --no-tun
  304   304 /usr/local/bin/easytier-core --instance-name other-mesh --no-tun
  305   100 /Applications/HomeLook.app/Contents/Resources/bin/easytier/easytier-core --instance-name {host_instance} --no-tun
  306     1 /Applications/HomeLook.app/Contents/Resources/bin/easytier/easytier-core --instance-name {host_instance} --no-tun
  401   400 /Applications/HomeLook.app/Contents/Resources/bin/moonlightweb/StreamWorker 48443
  402   400 /usr/bin/python3 unrelated.py
"
        );
        let entries = unix_orphan::parse_ps_output(&ps_output);
        assert_eq!(entries.len(), 13);

        // Host-only sweep (moonlight + easytier_host, no client):
        let records = vec![unix_orphan::PidRecord {
            pid: 400,
            pgid: 400,
            role: "moonlight".into(),
            marker: mw_cfg.into(),
        }];
        let host_targets = unix_orphan::select_target_pgids(
            &entries,
            &records,
            100,
            mw_cfg,
            host_instance,
            true,
            true,
            false,
        );
        // Must include 201 (MoonlightWeb), 301 (host), 302 (legacy host), 400 (orphaned StreamWorker
        // whose recorded MoonlightWeb leader exited). Must EXCLUDE 100 (self pgid), 1 (pgid <= 1),
        // 203 (--worker-service), 204 (other config), 303 (client), 304 (other easytier).
        assert_eq!(host_targets, vec![201, 301, 302, 400]);

        // Client-only sweep:
        let client_targets = unix_orphan::select_target_pgids(
            &entries,
            &records,
            100,
            mw_cfg,
            host_instance,
            false,
            false,
            true,
        );
        assert_eq!(client_targets, vec![303]);

        // Startup full sweep (host + client):
        let all_targets = unix_orphan::select_target_pgids(
            &entries,
            &records,
            100,
            mw_cfg,
            host_instance,
            true,
            true,
            true,
        );
        assert_eq!(all_targets, vec![201, 301, 302, 303, 400]);
    }

    #[test]
    fn normalize_hostname_rejects_ips_and_strips_local_suffix() {
        assert_eq!(normalize_detected_hostname("Workstation-Pro.local\n"), Some("Workstation-Pro".into()));
        assert_eq!(normalize_detected_hostname("  Workstation Pro  "), Some("Workstation Pro".into()));
        assert_eq!(normalize_detected_hostname("192.0.2.39"), None);
        assert_eq!(normalize_detected_hostname("   "), None);
    }

    #[test]
    fn v032_migration_upgrades_legacy_tcp_defaults_and_preserves_custom_peers() {
        let mut legacy = PersistedConfig {
            bootstrap_peers: vec![
                "tcp://easytier.weiai.org.cn:11010".into(),
                "tcp://et1.fuis.top:11010".into(),
                "tcp://183.230.36.171:11010".into(),
                "tcp://225284.xyz:11010".into(),
            ],
            migrated_v032_udp_peers: false,
            ..PersistedConfig::default()
        };
        apply_v032_udp_peers_migration(&mut legacy);
        assert!(legacy.migrated_v032_udp_peers);
        assert_eq!(
            legacy.bootstrap_peers,
            DEFAULT_BOOTSTRAP_PEERS.iter().map(|s| (*s).to_string()).collect::<Vec<_>>()
        );

        let mut custom = PersistedConfig {
            bootstrap_peers: vec![
                "tcp://my-relay.example.com:11010".into(),
                "tcp://et1.fuis.top:11010".into(),
            ],
            migrated_v032_udp_peers: false,
            ..PersistedConfig::default()
        };
        apply_v032_udp_peers_migration(&mut custom);
        assert_eq!(custom.bootstrap_peers, vec!["tcp://my-relay.example.com:11010".to_string()]);

        let mut legacy_codec = PersistedConfig {
            stream_settings: StreamSettings {
                video_codec: "hevc".to_string(),
                ..StreamSettings::default()
            },
            migrated_v033_codec_auto: false,
            ..PersistedConfig::default()
        };
        apply_v033_codec_auto_migration(&mut legacy_codec);
        assert!(legacy_codec.migrated_v033_codec_auto);
        assert_eq!(legacy_codec.stream_settings.video_codec, "auto");

        let mut pinned_h264 = PersistedConfig {
            stream_settings: StreamSettings {
                video_codec: "h264".to_string(),
                ..StreamSettings::default()
            },
            migrated_v033_codec_auto: false,
            ..PersistedConfig::default()
        };
        apply_v033_codec_auto_migration(&mut pinned_h264);
        assert_eq!(pinned_h264.stream_settings.video_codec, "h264");

        let mut v032_defaults = PersistedConfig {
            bootstrap_peers: vec![
                "udp://183.230.36.171:11010".into(),
                "tcp://183.230.36.171:11010".into(),
                "udp://easytier.weiai.org.cn:11010".into(),
                "tcp://easytier.weiai.org.cn:11010".into(),
            ],
            migrated_v034_udp_relays: false,
            ..PersistedConfig::default()
        };
        apply_v034_udp_relays_migration(&mut v032_defaults);
        assert!(v032_defaults.migrated_v034_udp_relays);
        assert_eq!(
            v032_defaults.bootstrap_peers,
            DEFAULT_BOOTSTRAP_PEERS.iter().map(|s| (*s).to_string()).collect::<Vec<_>>()
        );
        assert!(!v032_defaults.bootstrap_peers.iter().any(|p| p == "tcp://easytier.weiai.org.cn:11010"));
        assert!(!v032_defaults.bootstrap_peers.iter().any(|p| p == "tcp://183.230.36.171:11010"));

        let mut v034_defaults = PersistedConfig {
            bootstrap_peers: vec![
                "udp://183.230.36.171:11010".into(),
                "tcp://183.230.36.171:11010".into(),
                "udp://easytier.weiai.org.cn:11010".into(),
            ],
            migrated_v034_udp_relays: true,
            migrated_v035_pure_udp_relays: false,
            ..PersistedConfig::default()
        };
        apply_v035_pure_udp_relays_migration(&mut v034_defaults);
        assert!(v034_defaults.migrated_v035_pure_udp_relays);
        assert_eq!(
            v034_defaults.bootstrap_peers,
            DEFAULT_BOOTSTRAP_PEERS.iter().map(|s| (*s).to_string()).collect::<Vec<_>>()
        );

        let mut custom_v034 = PersistedConfig {
            bootstrap_peers: vec![
                "tcp://easytier.weiai.org.cn:11010".into(),
                "udp://my-node.example.com:11010".into(),
            ],
            migrated_v034_udp_relays: false,
            ..PersistedConfig::default()
        };
        apply_v034_udp_relays_migration(&mut custom_v034);
        assert_eq!(
            custom_v034.bootstrap_peers,
            vec![
                "tcp://easytier.weiai.org.cn:11010".to_string(),
                "udp://my-node.example.com:11010".to_string(),
            ]
        );

        let mut v035_defaults = PersistedConfig {
            bootstrap_peers: vec![
                "udp://183.230.36.171:11010".into(),
                "udp://easytier.weiai.org.cn:11010".into(),
            ],
            migrated_v035_pure_udp_relays: true,
            migrated_v036_clean_weiai_udp: false,
            ..PersistedConfig::default()
        };
        apply_v036_clean_weiai_udp_migration(&mut v035_defaults);
        assert!(v035_defaults.migrated_v036_clean_weiai_udp);
        assert_eq!(v035_defaults.bootstrap_peers, vec!["udp://183.230.36.171:11010".to_string()]);

        let mut only_dead = PersistedConfig {
            bootstrap_peers: vec!["udp://easytier.weiai.org.cn:11010".into()],
            migrated_v036_clean_weiai_udp: false,
            ..PersistedConfig::default()
        };
        apply_v036_clean_weiai_udp_migration(&mut only_dead);
        assert_eq!(
            only_dead.bootstrap_peers,
            DEFAULT_BOOTSTRAP_PEERS.iter().map(|s| (*s).to_string()).collect::<Vec<_>>()
        );
    }

    #[test]
    fn unlock_password_parser_and_rate_limiter_enforce_bounds() {
        assert_eq!(parse_unlock_password(br#"{"password":"secret"}"#), Some("secret".into()));
        assert_eq!(parse_unlock_password(br#"{"password":""}"#), None);
        assert_eq!(parse_unlock_password(br#"{"password":"a\u0000b"}"#), None);
        assert_eq!(parse_unlock_password(b"not-json"), None);

        let mut limiter = UnlockRateLimiter::new();
        let t0 = Instant::now();
        for i in 0..5 {
            assert!(!limiter.is_limited(t0 + Duration::from_secs(i)));
            limiter.record_failure(t0 + Duration::from_secs(i));
        }
        assert!(limiter.is_limited(t0 + Duration::from_secs(10)));
        assert!(!limiter.is_limited(t0 + Duration::from_secs(70)));
        limiter.clear();
        assert!(!limiter.is_limited(t0 + Duration::from_secs(10)));
    }
}
