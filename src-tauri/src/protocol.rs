use hmac::{Hmac, Mac};
use qrcode::{render::svg, QrCode};
use rand::Rng;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::net::IpAddr;

type HmacSha256 = Hmac<Sha256>;

pub const DEFAULT_BOOTSTRAP_PEERS: &[&str] = &[
    "udp://183.230.36.171:11010",
];

pub const LAN_DISCOVERY_PORT: u16 = 48446;

pub const LEGACY_DEAD_PEERS: &[&str] = &[
    "public.easytier.cn",
    "public.easytier.top",
    "et1.fuis.top",
    "225284.xyz",
];

pub fn validate_bootstrap_peers(peers: &[String]) -> Result<(), String> {
    for raw in peers {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let parsed = url::Url::parse(trimmed)
            .map_err(|_| format!("节点地址格式无效: {trimmed}"))?;
        if !matches!(
            parsed.scheme(),
            "tcp" | "udp" | "ws" | "wss" | "wg" | "quic" | "ring"
        ) {
            return Err(format!("不支持的节点协议 ({}): {trimmed}", parsed.scheme()));
        }
        if parsed.host_str().map(str::trim).unwrap_or("").is_empty() {
            return Err(format!("节点地址缺少主机名: {trimmed}"));
        }
    }
    Ok(())
}

pub fn sanitize_bootstrap_peers(peers: Vec<String>) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut cleaned = Vec::new();
    for raw in peers {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let lower = trimmed.to_ascii_lowercase();
        if LEGACY_DEAD_PEERS.iter().any(|dead| lower.contains(dead)) {
            continue;
        }
        if seen.insert(lower) {
            cleaned.push(trimmed.to_string());
        }
    }
    if cleaned.is_empty() {
        DEFAULT_BOOTSTRAP_PEERS.iter().map(|s| (*s).to_string()).collect()
    } else {
        cleaned
    }
}

pub fn is_fake_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let oct = v4.octets();
            // Reject RFC 2544 / Clash Fake-IP 198.18.0.0/15
            oct[0] == 198 && (oct[1] == 18 || oct[1] == 19)
        }
        IpAddr::V6(_) => false,
    }
}

pub fn is_usable_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            if v4.is_unspecified()
                || v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_broadcast()
                || v4.is_multicast()
            {
                return false;
            }
            let oct = v4.octets();
            if is_fake_ip(ip) {
                return false;
            }
            if oct[0] == 100 && (oct[1] & 0b1100_0000) == 0b0100_0000 {
                return false;
            }
            true
        }
        IpAddr::V6(v6) => !v6.is_unspecified() && !v6.is_loopback() && !v6.is_multicast(),
    }
}

const PASSCODE_ALPHABET: &[u8] = b"23456789ABCDEFGHJKLMNPQRSTUVWXYZ";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MeshCredentials {
    pub device_id: String,
    pub network_name: String,
    pub network_secret: String,
    pub host_ip: String,
    pub subnet_prefix: String,
}

impl MeshCredentials {
    pub fn controller_ip(&self, salt_byte: u8) -> String {
        let last_octet = 2u8 + (salt_byte % 250);
        format!("{}.{}", self.subnet_prefix, last_octet)
    }
}

pub fn clean_device_id(raw: &str) -> String {
    raw.chars().filter(|c| c.is_ascii_digit()).collect()
}

pub fn generate_device_id() -> String {
    let mut rng = rand::thread_rng();
    let first: u8 = rng.gen_range(1..=9);
    let rest: u32 = rng.gen_range(0..100_000_000);
    format!("{}{:08}", first, rest)
}

pub fn generate_passcode() -> String {
    let mut rng = rand::thread_rng();
    (0..6)
        .map(|_| {
            let idx = rng.gen_range(0..PASSCODE_ALPHABET.len());
            PASSCODE_ALPHABET[idx] as char
        })
        .collect()
}

fn sha256_bytes(input: &str) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(input.as_bytes());
    hasher.finalize().into()
}

fn sha256_hex(input: &str) -> String {
    hex::encode(sha256_bytes(input))
}

pub fn derive_mesh_credentials(device_id: &str, passcode: &str) -> Result<MeshCredentials, String> {
    let clean_id = clean_device_id(device_id);
    if clean_id.len() != 9 {
        return Err("设备码必须为 9 位数字".to_string());
    }
    let clean_pass = passcode.trim().to_uppercase();
    if clean_pass.len() < 4 {
        return Err("验证码长度无效".to_string());
    }

    let net_hex = sha256_hex(&format!("homelook-net:{clean_id}"));
    let sec_hex = sha256_hex(&format!("homelook-sec:{clean_id}:{clean_pass}"));
    let ip_digest = sha256_bytes(&format!("homelook-ip:{clean_id}"));

    let oct2 = 64u8 + (ip_digest[0] % 60);
    let oct3 = 1u8 + (ip_digest[1] % 253);
    let subnet_prefix = format!("10.{oct2}.{oct3}");
    let host_ip = format!("{subnet_prefix}.1");

    Ok(MeshCredentials {
        device_id: clean_id,
        network_name: format!("hl-{}", &net_hex[..16]),
        network_secret: sec_hex[..24].to_string(),
        host_ip,
        subnet_prefix,
    })
}

pub fn sign_handshake(passcode: &str, ts: u64) -> String {
    let key = passcode.trim().to_uppercase();
    let mut mac = HmacSha256::new_from_slice(key.as_bytes()).expect("HMAC accepts any key size");
    mac.update(format!("homelook-handshake:{ts}").as_bytes());
    hex::encode(mac.finalize().into_bytes())
}

pub fn verify_handshake(passcode: &str, ts: u64, sig_hex: &str, now_unix: u64) -> bool {
    if now_unix.abs_diff(ts) > 120 {
        return false;
    }
    let Ok(sig_bytes) = hex::decode(sig_hex.trim()) else {
        return false;
    };
    let key = passcode.trim().to_uppercase();
    let Ok(mut mac) = HmacSha256::new_from_slice(key.as_bytes()) else {
        return false;
    };
    mac.update(format!("homelook-handshake:{ts}").as_bytes());
    mac.verify_slice(&sig_bytes).is_ok()
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum PrivacyAction {
    Enable { prepare_backup: bool },
    Exclude(u64),
    Disable(Option<u64>),
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum HostAction {
    LockScreen,
    SessionEndGen(Option<u64>),
    PrivacyStatus,
    Privacy(PrivacyAction),
    VddEnter { width: u32, height: u32, refresh_hz: u32, scale_percent: u32 },
    VddExit,
    VddExcludePhysical,
    VddRestorePhysical,
    SetDpiScale { percent: u32 },
}

pub(crate) fn is_valid_remote_dpi_scale(percent: u32) -> bool {
    matches!(percent, 0 | 100 | 125 | 150 | 175 | 200 | 225 | 250 | 300)
}

pub(crate) fn sanitize_remote_dpi_scale(percent: u32) -> u32 {
    const ALLOWED: [u32; 8] = [100, 125, 150, 175, 200, 225, 250, 300];
    if percent == 0 {
        return 0;
    }
    ALLOWED
        .into_iter()
        .min_by_key(|step| step.abs_diff(percent))
        .unwrap_or(100)
}

pub(crate) fn parse_host_action(action: &str) -> Result<HostAction, &'static str> {
    use HostAction::Privacy;
    const BAD_REQUEST: &str = "400 Bad Request";
    fn decimal<T: std::str::FromStr>(value: &str) -> Result<T, &'static str> {
        if !value.bytes().all(|byte| byte.is_ascii_digit()) {
            return Err(BAD_REQUEST);
        }
        value.parse().map_err(|_| BAD_REQUEST)
    }
    let generation = |value| match decimal::<u64>(value)? {
        0 => Err(BAD_REQUEST),
        value => Ok(value),
    };
    let (name, suffix) = action
        .split_once(':')
        .map_or((action, None), |(name, suffix)| (name, Some(suffix)));
    match (name, suffix) {
        ("lock_screen", None) => Ok(HostAction::LockScreen),
        ("session_end", suffix) => Ok(HostAction::SessionEndGen(suffix.map(decimal).transpose()?)),
        ("privacy_status", None) => Ok(HostAction::PrivacyStatus),
        ("privacy_on" | "privacy_on_curtain_only", None) => Ok(Privacy(PrivacyAction::Enable {
            prepare_backup: name == "privacy_on",
        })),
        ("privacy_off", suffix) => Ok(Privacy(PrivacyAction::Disable(
            suffix.map(generation).transpose()?,
        ))),
        ("privacy_exclude_physical", Some(value)) => {
            Ok(Privacy(PrivacyAction::Exclude(generation(value)?)))
        }
        ("vdd_enter", Some(mode)) => {
            let (dimensions, rate_and_scale) = mode.split_once('@').ok_or(BAD_REQUEST)?;
            let (width, height) = dimensions.split_once('x').ok_or(BAD_REQUEST)?;
            let (refresh_hz, scale_percent) = match rate_and_scale.split_once('s') {
                Some((fps, scale)) => {
                    let scale = decimal::<u32>(scale)?;
                    if !is_valid_remote_dpi_scale(scale) {
                        return Err(BAD_REQUEST);
                    }
                    (fps, scale)
                }
                None => (rate_and_scale, 0),
            };
            let (width, height, refresh_hz) = crate::vdd_protocol::sanitize_dimensions(
                decimal(width)?, decimal(height)?, decimal(refresh_hz)?,
            );
            Ok(HostAction::VddEnter { width, height, refresh_hz, scale_percent })
        }
        ("vdd_exit", None) => Ok(HostAction::VddExit),
        ("exclude_physical", None) => Ok(HostAction::VddExcludePhysical),
        ("restore_physical", None) => Ok(HostAction::VddRestorePhysical),
        ("set_dpi_scale", Some(value)) => {
            let percent = decimal::<u32>(value)?;
            if !is_valid_remote_dpi_scale(percent) {
                return Err(BAD_REQUEST);
            }
            Ok(HostAction::SetDpiScale { percent })
        }
        _ => Err(BAD_REQUEST),
    }
}

fn host_action_mac(passcode: &str, action: &str, ts: u64) -> HmacSha256 {
    let key = passcode.trim().to_uppercase();
    let mut mac = HmacSha256::new_from_slice(key.as_bytes()).expect("HMAC accepts any key size");
    // Authenticate the original wire value, including any unsanitized arguments.
    mac.update(format!("homelook-action-v1:{action}:{ts}").as_bytes());
    mac
}

pub fn sign_host_action(passcode: &str, action: &str, ts: u64) -> String {
    hex::encode(host_action_mac(passcode, action, ts).finalize().into_bytes())
}

pub(crate) fn verify_host_action_signature(
    passcode: &str,
    action: &str,
    ts: u64,
    sig_hex: &str,
    now_unix: u64,
) -> bool {
    if now_unix.abs_diff(ts) > 120 {
        return false;
    }
    let Ok(sig_bytes) = hex::decode(sig_hex.trim()) else {
        return false;
    };
    host_action_mac(passcode, action, ts).verify_slice(&sig_bytes).is_ok()
}

pub fn verify_host_action(passcode: &str, action: &str, ts: u64, sig_hex: &str, now_unix: u64) -> bool {
    parse_host_action(action).is_ok()
        && verify_host_action_signature(passcode, action, ts, sig_hex, now_unix)
}

fn lan_probe_mac(creds: &MeshCredentials, ts: u64, nonce: &[u8; 16]) -> HmacSha256 {
    let mut mac = HmacSha256::new_from_slice(creds.network_secret.as_bytes())
        .expect("HMAC accepts any key size");
    mac.update(b"lan_probe");
    mac.update(creds.network_name.as_bytes());
    mac.update(&ts.to_be_bytes());
    mac.update(nonce);
    mac
}

fn lan_ack_mac(creds: &MeshCredentials, nonce: &[u8; 16], et_v4_port: u16) -> HmacSha256 {
    let mut mac = HmacSha256::new_from_slice(creds.network_secret.as_bytes())
        .expect("HMAC accepts any key size");
    mac.update(b"lan_ack");
    mac.update(nonce);
    mac.update(&et_v4_port.to_be_bytes());
    mac
}

pub fn build_lan_probe(creds: &MeshCredentials, ts: u64, nonce: &[u8; 16]) -> [u8; 48] {
    let mut packet = [0u8; 48];
    packet[..5].copy_from_slice(b"HLAN1");
    packet[5..13].copy_from_slice(&ts.to_be_bytes());
    packet[13..29].copy_from_slice(nonce);
    let tag = lan_probe_mac(creds, ts, nonce).finalize().into_bytes();
    packet[29..48].copy_from_slice(&tag[..19]);
    packet
}

pub fn verify_lan_probe(packet: &[u8], creds: &MeshCredentials, now: u64) -> Option<[u8; 16]> {
    if packet.len() != 48 || &packet[..5] != b"HLAN1" {
        return None;
    }
    let ts = u64::from_be_bytes(packet[5..13].try_into().ok()?);
    if now.abs_diff(ts) > 60 {
        return None;
    }
    let nonce: [u8; 16] = packet[13..29].try_into().ok()?;
    let tag = lan_probe_mac(creds, ts, &nonce).finalize().into_bytes();
    let mut diff = 0u8;
    for (&a, &b) in tag[..19].iter().zip(&packet[29..48]) {
        diff |= a ^ b;
    }
    (diff == 0).then_some(nonce)
}

pub fn build_lan_ack(creds: &MeshCredentials, nonce: &[u8; 16], et_v4_port: u16) -> [u8; 40] {
    let mut packet = [0u8; 40];
    packet[..5].copy_from_slice(b"HLOK1");
    packet[5..21].copy_from_slice(nonce);
    packet[21..23].copy_from_slice(&et_v4_port.to_be_bytes());
    let tag = lan_ack_mac(creds, nonce, et_v4_port).finalize().into_bytes();
    packet[23..40].copy_from_slice(&tag[..17]);
    packet
}

pub fn verify_lan_ack(packet: &[u8], creds: &MeshCredentials, expected_nonce: &[u8; 16]) -> Option<u16> {
    if packet.len() != 40 || &packet[..5] != b"HLOK1" {
        return None;
    }
    let nonce: [u8; 16] = packet[5..21].try_into().ok()?;
    if &nonce != expected_nonce {
        return None;
    }
    let et_v4_port = u16::from_be_bytes(packet[21..23].try_into().ok()?);
    if et_v4_port == 0 {
        return None;
    }
    let tag = lan_ack_mac(creds, &nonce, et_v4_port).finalize().into_bytes();
    let mut diff = 0u8;
    for (&a, &b) in tag[..17].iter().zip(&packet[23..40]) {
        diff |= a ^ b;
    }
    (diff == 0).then_some(et_v4_port)
}

#[allow(dead_code)]
pub fn render_qr_svg(content: &str) -> Result<String, String> {
    let code = QrCode::new(content.as_bytes()).map_err(|e| format!("生成二维码失败: {e}"))?;
    Ok(code
        .render::<svg::Color>()
        .min_dimensions(180, 180)
        .dark_color(svg::Color("#0f172a"))
        .light_color(svg::Color("#ffffff"))
        .build())
}

#[allow(deprecated)]
pub fn crypto_provider() -> rustls::crypto::CryptoProvider {
    rustls::crypto::ring::default_provider()
}

pub fn install_crypto_provider() {
    let _ = crypto_provider().install_default();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_deterministic_mesh_credentials_and_subnet_bounds() {
        let a = derive_mesh_credentials("123 456 789", "ab34cd").unwrap();
        let b = derive_mesh_credentials("123-456-789", "AB34CD").unwrap();
        assert_eq!(a, b);
        assert!(a.network_name.starts_with("hl-"));
        assert_eq!(a.network_secret.len(), 24);

        let parts: Vec<u8> = a
            .host_ip
            .split('.')
            .map(|p| p.parse::<u8>().unwrap())
            .collect();
        assert_eq!(parts[0], 10);
        assert!((64..=123).contains(&parts[1]));
        assert!((1..=253).contains(&parts[2]));
        assert_eq!(parts[3], 1);

        let ctrl = a.controller_ip(42);
        let ctrl_parts: Vec<u8> = ctrl.split('.').map(|p| p.parse::<u8>().unwrap()).collect();
        assert_eq!(&ctrl_parts[..3], &parts[..3]);
        assert!((2..=251).contains(&ctrl_parts[3]));
    }

    #[test]
    fn test_distinct_ids_produce_distinct_networks() {
        let a = derive_mesh_credentials("123456789", "XYZ999").unwrap();
        let b = derive_mesh_credentials("987654321", "XYZ999").unwrap();
        assert_ne!(a.network_name, b.network_name);
        assert_ne!(a.network_secret, b.network_secret);
    }

    #[test]
    fn test_hmac_handshake_verification() {
        let ts = 1_700_000_000u64;
        let sig = sign_handshake("K9M4PQ", ts);
        assert!(verify_handshake("k9m4pq", ts, &sig, ts + 30));
        assert!(!verify_handshake("WRONG1", ts, &sig, ts + 30));
        assert!(!verify_handshake("K9M4PQ", ts, &sig, ts + 180));
        assert!(!verify_handshake("K9M4PQ", ts, "not-hex", ts));
    }

    #[test]
    fn test_hmac_host_action_verification() {
        let ts = 1_700_000_000;
        let sig = sign_host_action(" K9M4PQ ", "lock_screen", ts);
        assert!(verify_host_action("k9m4pq", "lock_screen", ts, &sig, ts + 120));
        assert!(!verify_host_action("K9M4PQ", "session_end", ts, &sig, ts));
        assert!(!verify_host_action("K9M4PQ", "lock_screen", ts, &sig, ts + 121));
        let handshake_sig = sign_handshake("K9M4PQ", ts);
        assert!(!verify_host_action("K9M4PQ", "lock_screen", ts, &handshake_sig, ts));
    }

    #[test]
    fn host_action_signatures_include_all_arguments() {
        let ts = 1_700_000_000;
        for (action, altered) in [
            ("privacy_off:42", "privacy_off"),
            ("privacy_exclude_physical:42", "privacy_exclude_physical:43"),
            ("session_end:17", "session_end:0"),
            ("vdd_enter:2560x1440@120", "vdd_enter:2561x1440@120"),
            ("set_dpi_scale:150", "set_dpi_scale:175"),
            ("set_dpi_scale:0", "set_dpi_scale:100"),
        ] {
            let sig = sign_host_action(" K9M4PQ ", action, ts);
            assert!(verify_host_action("k9m4pq", action, ts, &sig, ts), "{action}");
            assert!(!verify_host_action("k9m4pq", altered, ts, &sig, ts), "{altered}");
        }
    }

    #[test]
    fn test_hmac_host_action_rejects_invalid_actions() {
        let ts = 1_700_000_000;
        for action in ["", "lock:screen", "lock screen", "锁屏", "privacy_off:+1", "session_end:1:2", "set_dpi_scale:99", "set_dpi_scale:abc"] {
            let sig = sign_host_action("K9M4PQ", action, ts);
            assert!(!verify_host_action("K9M4PQ", action, ts, &sig, ts));
            assert!(verify_host_action_signature("K9M4PQ", action, ts, &sig, ts));
            assert!(!verify_host_action_signature("WRONG1", action, ts, &sig, ts));
            assert!(!verify_host_action_signature("K9M4PQ", action, ts, &sig, ts + 121));
        }
    }

    #[test]
    fn test_qr_svg_renders() {
        let svg = render_qr_svg("https://10.88.12.1:48443").unwrap();
        assert!(svg.contains("<svg"));
        assert!(svg.contains("</svg>"));
    }

    #[test]
    fn test_sanitize_bootstrap_peers_migrates_dead_defaults() {
        let migrated = sanitize_bootstrap_peers(vec![
            "tcp://public.easytier.cn:11010".to_string(),
            "tcp://public.easytier.top:11010".to_string(),
            "tcp://et1.fuis.top:11010".to_string(),
            "tcp://225284.xyz:11010".to_string(),
        ]);
        assert_eq!(migrated.len(), DEFAULT_BOOTSTRAP_PEERS.len());
        assert_eq!(migrated[0], DEFAULT_BOOTSTRAP_PEERS[0]);
        assert!(DEFAULT_BOOTSTRAP_PEERS.iter().any(|p| p.starts_with("udp://")));
        assert!(!DEFAULT_BOOTSTRAP_PEERS.contains(&"tcp://easytier.weiai.org.cn:11010"));

        let mixed = sanitize_bootstrap_peers(vec![
            "tcp://public.easytier.cn:11010".to_string(),
            "tcp://1.2.3.4:11010".to_string(),
            "tcp://1.2.3.4:11010".to_string(),
        ]);
        assert_eq!(mixed, vec!["tcp://1.2.3.4:11010".to_string()]);
    }

    #[test]
    fn test_usable_public_ip_rejects_fake_ip_and_local() {
        assert!(!is_usable_public_ip("198.18.1.44".parse().unwrap()));
        assert!(!is_usable_public_ip("198.19.0.1".parse().unwrap()));
        assert!(!is_usable_public_ip("127.0.0.1".parse().unwrap()));
        assert!(!is_usable_public_ip("10.64.1.1".parse().unwrap()));
        assert!(!is_usable_public_ip("100.64.0.1".parse().unwrap()));
        assert!(is_usable_public_ip("101.251.179.30".parse().unwrap()));
        assert!(is_usable_public_ip("183.230.36.171".parse().unwrap()));
    }

    #[test]
    fn lan_discovery_probe_and_ack_authenticate_and_reject_replay() {
        let creds = derive_mesh_credentials("123456789", "K9M4PQ").unwrap();
        let wrong = derive_mesh_credentials("123456789", "WRONG1").unwrap();
        let nonce = [7u8; 16];
        let ts = 1_700_000_000u64;

        let probe = build_lan_probe(&creds, ts, &nonce);
        assert_eq!(verify_lan_probe(&probe, &creds, ts + 30), Some(nonce));
        assert_eq!(verify_lan_probe(&probe, &wrong, ts), None);
        assert_eq!(verify_lan_probe(&probe, &creds, ts + 61), None);
        assert_eq!(verify_lan_probe(&probe[..47], &creds, ts), None);
        let mut tampered = probe;
        tampered[40] ^= 0x01;
        assert_eq!(verify_lan_probe(&tampered, &creds, ts), None);

        let ack = build_lan_ack(&creds, &nonce, 48445);
        assert_eq!(verify_lan_ack(&ack, &creds, &nonce), Some(48445));
        assert_eq!(verify_lan_ack(&ack, &wrong, &nonce), None);
        let mut other_nonce = nonce;
        other_nonce[0] ^= 0xff;
        assert_eq!(verify_lan_ack(&ack, &creds, &other_nonce), None);
        let zero_port = build_lan_ack(&creds, &nonce, 0);
        assert_eq!(verify_lan_ack(&zero_port, &creds, &nonce), None);
    }
}
