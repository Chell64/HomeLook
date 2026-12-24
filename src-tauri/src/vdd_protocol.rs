// The app and service compile this module independently during the service rollout.
#![allow(dead_code)]

use serde::{Deserialize, Serialize};
use std::fmt::Write;

pub const VDD_SERVICE_NAME: &str = "HomeLookVddService";
pub const VDD_PIPE_NAME: &str = r"\\.\pipe\HomeLookVddService";
pub const VDD_SETTINGS_PATH: &str = r"C:\VirtualDisplayDriver\vdd_settings.xml";
pub const VDD_CCD_BACKUP_PATH: &str = r"C:\VirtualDisplayDriver\.homelook_ccd_backup.json";
pub const DEFAULT_LEASE_TTL_SECS: u64 = 25;

pub const VDD_DISABLE_WAIT_SECS: u64 = 6;
pub const VDD_ENABLE_WAIT_SECS: u64 = 10;
pub const VDD_CLIENT_ACQUIRE_TIMEOUT_SECS: u64 = 20;
pub const VDD_CLIENT_RELEASE_TIMEOUT_SECS: u64 = 10;
pub const VDD_CLIENT_RPC_TIMEOUT_SECS: u64 = 5;

pub fn sanitize_dimensions(width: u32, height: u32, refresh_hz: u32) -> (u32, u32, u32) {
    (
        width.clamp(640, 4096) & !1,
        height.clamp(480, 2560) & !1,
        refresh_hz.clamp(30, 240),
    )
}

pub fn render_vdd_settings_xml(width: u32, height: u32, refresh_hz: u32) -> String {
    let (width, height, refresh_hz) = sanitize_dimensions(width, height, refresh_hz);
    let mut xml = String::from(concat!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n",
        "<vdd_settings>\n",
        "  <monitors><count>1</count></monitors>\n",
        "  <gpu><friendlyname>default</friendlyname></gpu>\n",
        "  <global>\n",
    ));
    let global_rates = [240, 60, 90, 144, 120];
    for rate in global_rates
        .into_iter()
        .chain(std::iter::once(refresh_hz).filter(|rate| !global_rates.contains(rate)))
    {
        writeln!(xml, "    <g_refresh_rate>{rate}</g_refresh_rate>").unwrap();
    }
    xml.push_str("  </global>\n  <resolutions>\n");
    let fallbacks = [(1920, 1080), (2560, 1440), (3840, 2160), (1280, 720)];
    let modes = std::iter::once((width, height, refresh_hz)).chain(
        fallbacks
            .into_iter()
            .filter(|size| *size != (width, height))
            .map(|(w, h)| (w, h, 60)),
    );
    for (w, h, rate) in modes {
        writeln!(
            xml,
            "    <resolution><width>{w}</width><height>{h}</height><refresh_rate>{rate}</refresh_rate></resolution>"
        )
        .unwrap();
    }
    xml.push_str(concat!(
        "  </resolutions>\n",
        "  <options>\n",
        "    <CustomEdid>false</CustomEdid>\n",
        "    <PreventSpoof>false</PreventSpoof>\n",
        "    <EdidCeaOverride>false</EdidCeaOverride>\n",
        "    <HardwareCursor>true</HardwareCursor>\n",
        "    <SDR10bit>false</SDR10bit>\n",
        "    <HDRPlus>false</HDRPlus>\n",
        "    <logging>false</logging>\n",
        "    <debuglogging>false</debuglogging>\n",
        "  </options>\n",
        "</vdd_settings>\n",
    ));
    xml
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum VddRequest {
    Status,
    RegisterOwner {
        owner_pid: u32,
    },
    Acquire {
        lease_id: String,
        owner_pid: u32,
        width: u32,
        height: u32,
        refresh_hz: u32,
        ttl_secs: u64,
    },
    Heartbeat {
        lease_id: String,
        owner_pid: u32,
        ttl_secs: u64,
    },
    Release {
        lease_id: String,
    },
    SetPhysicalExcluded {
        lease_id: String,
        excluded: bool,
    },
    RelocateWindows {
        lease_id: String,
    },
    CleanupOrphaned,
    Shutdown,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
pub struct VddStatus {
    pub service_running: bool,
    pub mttvdd_installed: bool,
    pub virtual_active: bool,
    pub active_lease_id: Option<String>,
    pub owner_pid: Option<u32>,
    pub width: u32,
    pub height: u32,
    pub refresh_hz: u32,
    #[serde(default)]
    pub physical_excluded: bool,
    pub last_error: Option<String>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct VddResponse {
    pub ok: bool,
    pub status: VddStatus,
    pub error: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn acquire_timeout_leaves_time_for_both_display_transitions() {
        const {
            assert!(VDD_CLIENT_ACQUIRE_TIMEOUT_SECS > VDD_DISABLE_WAIT_SECS + VDD_ENABLE_WAIT_SECS);
        }
    }

    #[test]
    fn release_timeout_leaves_time_to_restore_settings_after_disable() {
        const {
            assert!(VDD_CLIENT_RELEASE_TIMEOUT_SECS > VDD_DISABLE_WAIT_SECS);
        }
    }

    #[test]
    fn dimensions_are_clamped_and_rounded_down() {
        assert_eq!(sanitize_dimensions(0, 0, 0), (640, 480, 30));
        assert_eq!(sanitize_dimensions(1999, 1081, 75), (1998, 1080, 75));
        assert_eq!(
            sanitize_dimensions(u32::MAX, u32::MAX, u32::MAX),
            (4096, 2560, 240)
        );
    }

    #[test]
    fn settings_prefer_the_requested_mode_without_duplicating_fallbacks() {
        let xml = render_vdd_settings_xml(1921, 1081, 75);
        assert!(xml.starts_with("<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<vdd_settings>"));
        assert!(xml.contains("<monitors><count>1</count></monitors>"));
        assert!(xml.contains("<gpu><friendlyname>default</friendlyname></gpu>"));
        assert!(xml.contains("<HardwareCursor>true</HardwareCursor>"));
        assert!(xml.contains("<CustomEdid>false</CustomEdid>"));
        let rates: Vec<_> = xml
            .lines()
            .filter_map(|line| line.trim().strip_prefix("<g_refresh_rate>"))
            .map(|line| line.strip_suffix("</g_refresh_rate>").unwrap())
            .collect();
        assert_eq!(rates, ["240", "60", "90", "144", "120", "75"]);
        let modes: Vec<_> = xml
            .lines()
            .filter_map(|line| line.trim().strip_prefix("<resolution>"))
            .collect();
        assert_eq!(modes.len(), 4);
        for (mode, (width, height, rate)) in modes.iter().zip([
            (1920, 1080, 75),
            (2560, 1440, 60),
            (3840, 2160, 60),
            (1280, 720, 60),
        ]) {
            assert_eq!(
                *mode,
                format!("<width>{width}</width><height>{height}</height><refresh_rate>{rate}</refresh_rate></resolution>")
            );
        }
        let standard = render_vdd_settings_xml(640, 480, 60);
        assert_eq!(
            standard
                .matches("<g_refresh_rate>60</g_refresh_rate>")
                .count(),
            1
        );
        assert_eq!(standard.matches("<resolution>").count(), 5);
    }

    #[test]
    fn requests_preserve_their_wire_tags_and_fields() {
        use serde_json::json;

        let cases = [
            json!({"op": "status"}),
            json!({"op": "register_owner", "owner_pid": 42}),
            json!({"op": "acquire", "lease_id": "demo", "owner_pid": 42,
                "width": 1920, "height": 1080, "refresh_hz": 60, "ttl_secs": 25}),
            json!({"op": "heartbeat", "lease_id": "demo", "owner_pid": 42, "ttl_secs": 25}),
            json!({"op": "release", "lease_id": "demo"}),
            json!({"op": "set_physical_excluded", "lease_id": "demo", "excluded": true}),
            json!({"op": "set_physical_excluded", "lease_id": "demo", "excluded": false}),
            json!({"op": "relocate_windows", "lease_id": "demo"}),
            json!({"op": "cleanup_orphaned"}),
            json!({"op": "shutdown"}),
        ];
        for wire in cases {
            let request: VddRequest = serde_json::from_value(wire.clone()).unwrap();
            assert_eq!(serde_json::to_value(request).unwrap(), wire);
        }
    }

    #[test]
    fn response_round_trips_as_one_json_line() {
        let response = VddResponse {
            ok: true,
            status: VddStatus {
                service_running: true,
                mttvdd_installed: true,
                virtual_active: true,
                active_lease_id: Some("demo".into()),
                owner_pid: Some(42),
                width: 1920,
                height: 1080,
                refresh_hz: 60,
                physical_excluded: true,
                last_error: None,
            },
            error: None,
        };
        let line = serde_json::to_string(&response).unwrap() + "\n";
        assert_eq!(line.lines().count(), 1);
        assert_eq!(
            serde_json::from_str::<VddResponse>(&line).unwrap(),
            response
        );
    }

    #[test]
    fn status_defaults_physical_excluded_when_absent_from_legacy_wire() {
        let raw = r#"{"service_running":true,"mttvdd_installed":true,"virtual_active":true,"active_lease_id":"demo","owner_pid":42,"width":1920,"height":1080,"refresh_hz":60,"last_error":null}"#;
        let status: VddStatus = serde_json::from_str(raw).unwrap();
        assert!(!status.physical_excluded);
        assert!(status.virtual_active);
    }
}
