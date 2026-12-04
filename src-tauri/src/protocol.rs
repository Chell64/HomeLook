use hmac::{Hmac, Mac};
use qrcode::{render::svg, QrCode};
use rand::Rng;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

type HmacSha256 = Hmac<Sha256>;

pub const DEFAULT_BOOTSTRAP_PEERS: &[&str] = &[
    "tcp://public.easytier.cn:11010",
    "tcp://public.easytier.top:11010",
];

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
    fn test_qr_svg_renders() {
        let svg = render_qr_svg("https://10.88.12.1:48443").unwrap();
        assert!(svg.contains("<svg"));
        assert!(svg.contains("</svg>"));
    }
}
