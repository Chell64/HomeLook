use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, UdpSocket};

pub fn parse_mac(mac: &str) -> Result<[u8; 6], String> {
    let mac = mac.trim();
    let invalid = || "MAC 地址格式无效".to_string();
    let mut bytes = [0; 6];
    if mac.len() == 12 {
        hex::decode_to_slice(mac, &mut bytes).map_err(|_| invalid())?;
    } else {
        let sep = if mac.contains(':') { ':' } else { '-' };
        let mut parts = mac.split(sep);
        for byte in &mut bytes {
            let part = parts.next().ok_or_else(invalid)?;
            if part.len() != 2 || !part.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(invalid());
            }
            *byte = u8::from_str_radix(part, 16).map_err(|_| invalid())?;
        }
        if parts.next().is_some() {
            return Err(invalid());
        }
    }
    Ok(bytes)
}

pub fn build_magic_packet(mac: [u8; 6]) -> [u8; 102] {
    let mut packet = [0xff; 102];
    for copy in packet[6..].chunks_exact_mut(6) {
        copy.copy_from_slice(&mac);
    }
    packet
}

pub fn send_wol(mac: &str) -> Result<(), String> {
    let packet = build_magic_packet(parse_mac(mac)?);
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).map_err(|e| e.to_string())?;
    socket.set_broadcast(true).map_err(|e| e.to_string())?;
    let send = |port| socket.send_to(&packet, (Ipv4Addr::BROADCAST, port));
    let (first, second) = (send(9), send(7));
    first
        .or(second)
        .map(|_| ())
        .map_err(|e| format!("无法广播唤醒包: {e}"))
}

// A connected UDP socket selects the default route without sending a packet.
fn default_lan_ip() -> Option<Ipv4Addr> {
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).ok()?;
    socket.connect((Ipv4Addr::new(192, 0, 2, 1), 9)).ok()?;
    match socket.local_addr().ok()?.ip() {
        IpAddr::V4(ip) if ip.is_private() => Some(ip),
        _ => None,
    }
}

pub fn default_route_is_fake_ip() -> bool {
    let Ok(socket) = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)) else {
        return false;
    };
    if socket.connect((Ipv4Addr::new(223, 5, 5, 5), 80)).is_err() {
        return false;
    }
    socket
        .local_addr()
        .ok()
        .is_some_and(|addr| crate::protocol::is_fake_ip(addr.ip()))
}

fn is_global_unicast_ipv6(ip: Ipv6Addr) -> bool {
    let segs = ip.segments();
    // Global unicast 2000::/3 (excludes ::, ::1, fe80::/10 link-local, fc00::/7 ULA, ff00::/8 multicast)
    // and rejects RFC 3849 documentation prefix 2001:db8::/32.
    (segs[0] & 0xe000) == 0x2000 && !(segs[0] == 0x2001 && segs[1] == 0x0db8)
}

pub fn primary_global_ipv6() -> Option<Ipv6Addr> {
    let socket = UdpSocket::bind((Ipv6Addr::UNSPECIFIED, 0)).ok()?;
    socket
        .connect((Ipv6Addr::new(0x2400, 0x3200, 0, 0, 0, 0, 0, 1), 53))
        .ok()?;
    match socket.local_addr().ok()?.ip() {
        IpAddr::V6(ip) if is_global_unicast_ipv6(ip) => Some(ip),
        _ => None,
    }
}

pub fn primary_lan_ip() -> Option<Ipv4Addr> {
    let preferred = default_lan_ip();
    #[cfg(windows)]
    if let Some((ip, _)) = windows_lan_adapter(preferred) {
        return Some(ip);
    }
    preferred
}

fn is_valid_hardware_mac(bytes: [u8; 6]) -> bool {
    // Reject all-zero, multicast, and Apple's privacy-redacted placeholder 02:00:00:00:00:00.
    bytes != [0; 6]
        && (bytes[0] & 1) == 0
        && bytes != [0x02, 0x00, 0x00, 0x00, 0x00, 0x00]
}

pub fn detect_primary_mac() -> Option<String> {
    let bytes = primary_adapter_mac()?;
    if !is_valid_hardware_mac(bytes) {
        return None;
    }
    Some(bytes.map(|b| format!("{b:02X}")).join(":"))
}

#[cfg(windows)]
fn primary_adapter_mac() -> Option<[u8; 6]> {
    windows_lan_adapter(default_lan_ip()).map(|(_, mac)| mac)
}

#[cfg(windows)]
fn windows_lan_adapter(preferred: Option<Ipv4Addr>) -> Option<(Ipv4Addr, [u8; 6])> {
    use std::os::windows::process::CommandExt;
    let output = std::process::Command::new("ipconfig.exe")
        .arg("/all")
        .creation_flags(0x0800_0000)
        .output()
        .ok()?;
    select_windows_adapter(&String::from_utf8_lossy(&output.stdout), preferred)
}

#[cfg(any(windows, test))]
fn select_windows_adapter(text: &str, preferred: Option<Ipv4Addr>) -> Option<(Ipv4Addr, [u8; 6])> {
    // A VPN can own the default route without having a LAN hardware address.
    // Match IPv4 and MAC within a single adapter, without localized field names.
    let mut mac = None;
    let mut fallback = None;
    for line in text.lines() {
        if !line.is_empty() && !line.starts_with(char::is_whitespace) {
            mac = None;
            continue;
        }
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        if let Ok(bytes) = parse_mac(value) {
            if is_valid_hardware_mac(bytes) {
                mac = Some(bytes);
            }
        }
        if !key.contains("IPv4") {
            continue;
        }
        let addr = value
            .trim()
            .split(['(', ' '])
            .next()
            .and_then(|v| v.parse::<Ipv4Addr>().ok());
        if let (Some(ip), Some(bytes)) = (addr.filter(Ipv4Addr::is_private), mac) {
            if Some(ip) == preferred {
                return Some((ip, bytes));
            }
            fallback.get_or_insert((ip, bytes));
        }
    }
    fallback
}

#[cfg(target_os = "macos")]
fn primary_adapter_mac() -> Option<[u8; 6]> {
    let route = std::process::Command::new("/sbin/route")
        .args(["-n", "get", "default"])
        .output()
        .ok()
        .filter(|output| output.status.success())
        .and_then(|output| String::from_utf8(output.stdout).ok());
    let interface = route.as_deref().and_then(macos_default_interface).unwrap_or("en0");
    if let Some(mac) = std::process::Command::new("/sbin/ifconfig")
        .arg(interface)
        .output()
        .ok()
        .filter(|output| output.status.success())
        .and_then(|output| macos_interface_mac(&String::from_utf8_lossy(&output.stdout)))
        .filter(|&bytes| is_valid_hardware_mac(bytes))
    {
        return Some(mac);
    }
    // VPN utun routes lack a hardware MAC and macOS GUI apps may receive redacted 02:00:00:00:00:00
    // from ifconfig; fall back to hardware port table matching the interface or en0.
    let ports = std::process::Command::new("/usr/sbin/networksetup")
        .arg("-listallhardwareports")
        .output()
        .ok()
        .filter(|output| output.status.success())
        .map(|output| String::from_utf8_lossy(&output.stdout).into_owned())?;
    macos_hardware_port_mac(&ports, interface)
}

#[cfg(any(target_os = "macos", test))]
fn macos_hardware_port_mac(output: &str, preferred_iface: &str) -> Option<[u8; 6]> {
    let mut current_device: Option<&str> = None;
    let mut en0_mac = None;
    let mut fallback_mac = None;
    for line in output.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with("Hardware Port:") {
            current_device = None;
            continue;
        }
        if let Some(dev) = trimmed.strip_prefix("Device:") {
            current_device = Some(dev.trim());
            continue;
        }
        if let Some(addr) = trimmed.strip_prefix("Ethernet Address:") {
            let Ok(bytes) = parse_mac(addr.trim()) else {
                continue;
            };
            if !is_valid_hardware_mac(bytes) {
                continue;
            }
            if current_device == Some(preferred_iface) {
                return Some(bytes);
            }
            if current_device == Some("en0") {
                en0_mac.get_or_insert(bytes);
            } else if current_device.is_some_and(|d| d.starts_with("en")) {
                fallback_mac.get_or_insert(bytes);
            }
        }
    }
    en0_mac.or(fallback_mac)
}

#[cfg(any(target_os = "macos", test))]
fn macos_default_interface(route: &str) -> Option<&str> {
    route.lines().find_map(|line| {
        line.trim_start().strip_prefix("interface:")?.split_whitespace().next()
    })
}

#[cfg(any(target_os = "macos", test))]
fn macos_interface_mac(ifconfig: &str) -> Option<[u8; 6]> {
    ifconfig.lines().find_map(|line| {
        let mut fields = line.split_whitespace();
        if fields.next()? != "ether" {
            return None;
        }
        parse_mac(fields.next()?).ok()
    })
}

#[cfg(target_os = "linux")]
fn primary_adapter_mac() -> Option<[u8; 6]> {
    let routes = std::fs::read_to_string("/proc/net/route").ok()?;
    routes.lines().find_map(|line| {
        let mut fields = line.split_whitespace();
        let interface = fields.next()?;
        if fields.next()? != "00000000" {
            return None;
        }
        let mac = std::fs::read_to_string(format!("/sys/class/net/{interface}/address")).ok()?;
        parse_mac(&mac).ok()
    })
}

#[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
fn primary_adapter_mac() -> Option<[u8; 6]> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn macos_uses_the_default_route_interface_even_when_it_has_no_mac() {
        let route = "   route to: default\n    gateway: 192.168.1.1\n  interface: en7\n";
        assert_eq!(macos_default_interface(route), Some("en7"));
        assert_eq!(macos_default_interface("  interface:   \n"), None);
        assert_eq!(
            macos_interface_mac("en7: flags=8863\n\tether 02:11:22:33:44:55\n"),
            Some([2, 17, 34, 51, 68, 85])
        );
        assert_eq!(macos_default_interface("interface: utun2"), Some("utun2"));
        assert_eq!(macos_interface_mac("utun2: flags=8051\n\tinet 10.0.0.1"), None);
        assert!(!is_valid_hardware_mac([0x02, 0x00, 0x00, 0x00, 0x00, 0x00]));
        assert!(is_valid_hardware_mac([0x02, 0xaa, 0xbb, 0xcc, 0xdd, 0x02]));

        let ports = "\
Hardware Port: Ethernet Adapter (en4)\n\
Device: en4\n\
Ethernet Address: 02:aa:bb:cc:dd:01\n\n\
Hardware Port: Wi-Fi\n\
Device: en0\n\
Ethernet Address: 02:aa:bb:cc:dd:02\n";
        assert_eq!(
            macos_hardware_port_mac(ports, "utun7"),
            Some([0x02, 0xaa, 0xbb, 0xcc, 0xdd, 0x02])
        );
        assert_eq!(
            macos_hardware_port_mac(ports, "en4"),
            Some([0x02, 0xaa, 0xbb, 0xcc, 0xdd, 0x01])
        );
    }

    #[test]
    fn vpn_without_a_mac_falls_back_to_the_lan_adapter() {
        let text = "VPN:\n   IPv4 Address : 10.1.1.1(Preferred)\n\
                    LAN:\n   物理地址 : 02-11-22-33-44-55\n   IPv4 地址 : 192.168.1.4(首选)\n\
                    WiFi:\n   MAC : 02-11-22-33-44-66\n   IPv4 Address : 192.168.2.3";
        let vpn = Some(Ipv4Addr::new(10, 1, 1, 1));
        let wifi = Some(Ipv4Addr::new(192, 168, 2, 3));
        assert_eq!(
            select_windows_adapter(text, vpn).unwrap().0,
            Ipv4Addr::new(192, 168, 1, 4)
        );
        assert_eq!(select_windows_adapter(text, wifi).unwrap().1[5], 0x66);
    }

    #[test]
    fn parses_common_mac_formats_and_rejects_malformed_input() {
        for mac in ["00:11:22:ab:CD:ef", " 00-11-22-AB-CD-EF ", "001122abcdef"] {
            assert_eq!(parse_mac(mac).unwrap(), [0, 17, 34, 171, 205, 239]);
        }
        for mac in [
            "",
            "00:11:22:33:44",
            "0:11:22:33:44:55",
            "00:11:22:33:44:gg",
            "00:11-22:33:44:55",
            "00:11:22:33:44:55:66",
            "0011223344zz",
        ] {
            assert!(parse_mac(mac).is_err());
        }
    }

    #[test]
    fn packet_contains_sync_bytes_and_sixteen_copies() {
        let mac = [0x02, 1, 2, 3, 4, 5];
        let packet = build_magic_packet(mac);
        assert_eq!(packet.len(), 102);
        assert_eq!(&packet[..6], &[0xff; 6]);
        assert_eq!(packet[6..], mac.repeat(16));
    }

    #[test]
    fn global_unicast_ipv6_filter_rejects_local_and_ula() {
        assert!(is_global_unicast_ipv6("2400:3200::1".parse().unwrap()));
        assert!(is_global_unicast_ipv6("2606:4700:4700::1111".parse().unwrap()));
        assert!(!is_global_unicast_ipv6("::1".parse().unwrap()));
        assert!(!is_global_unicast_ipv6("::".parse().unwrap()));
        assert!(!is_global_unicast_ipv6("fe80::1".parse().unwrap()));
        assert!(!is_global_unicast_ipv6("fd12:3456::1".parse().unwrap()));
        assert!(!is_global_unicast_ipv6("fc00::1".parse().unwrap()));
        assert!(!is_global_unicast_ipv6("2001:db8::1".parse().unwrap()));
        assert!(!is_global_unicast_ipv6("ff02::1".parse().unwrap()));
    }
}
