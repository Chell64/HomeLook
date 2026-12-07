use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;
#[cfg(any(windows, target_os = "macos"))]
use tauri::Manager;
use tauri::AppHandle;
#[cfg(any(windows, target_os = "macos"))]
use tokio::sync::oneshot;
use tokio::sync::watch;

static APP_HANDLE: OnceLock<AppHandle> = OnceLock::new();
static CURTAIN_ACTIVE: AtomicBool = AtomicBool::new(false);
static CURTAIN_CHANGES: OnceLock<watch::Sender<bool>> = OnceLock::new();
#[cfg(windows)]
static DISPLAY_RECOVERY_DIR: OnceLock<std::path::PathBuf> = OnceLock::new();
#[cfg(all(windows, test))]
static CURTAIN_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(target_os = "macos")]
const CURTAIN_PREFIX: &str = "hl-privacy-curtain-";

pub fn init_display_recovery(app_data_dir: &std::path::Path) {
    #[cfg(windows)]
    {
        let _ = DISPLAY_RECOVERY_DIR.set(app_data_dir.to_path_buf());
        platform::queue_display_recovery();
    }
    #[cfg(not(windows))]
    let _ = app_data_dir;
}

pub fn init_main_window_effects(app: &AppHandle, dark: bool) {
    let _ = APP_HANDLE.set(app.clone());
    #[cfg(any(windows, target_os = "macos"))]
    {
        let handle = app.clone();
        let _ = app.run_on_main_thread(move || {
            if let Some(window) = handle.get_webview_window("main") {
                if let Err(error) = platform::apply_effects(&window, dark) {
                    eprintln!("应用主窗口原生效果失败: {error}");
                }
            }
        });
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    let _ = (app, dark);
}

pub async fn apply_main_window_effects(app: &AppHandle, dark: bool) -> Result<(), String> {
    let _ = APP_HANDLE.set(app.clone());
    #[cfg(any(windows, target_os = "macos"))]
    {
        let (sent, received) = oneshot::channel();
        let handle = app.clone();
        app.run_on_main_thread(move || {
            let result = match handle.get_webview_window("main") {
                Some(window) => platform::apply_effects(&window, dark),
                None => Err("未找到主窗口".to_string()),
            };
            let _ = sent.send(result);
        })
        .map_err(|error| format!("调度主窗口效果失败: {error}"))?;
        received
            .await
            .map_err(|_| "主窗口效果更新被中断".to_string())?
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let _ = (app, dark);
        Ok(())
    }
}

pub fn is_privacy_curtain_active() -> bool {
    CURTAIN_ACTIVE.load(Ordering::Acquire)
}

pub fn is_physical_display_excluded() -> bool {
    #[cfg(windows)]
    {
        platform::is_physical_display_excluded()
    }
    #[cfg(not(windows))]
    {
        false
    }
}

#[cfg_attr(not(windows), allow(dead_code))]
pub fn is_physical_exclusion_verified() -> bool {
    #[cfg(windows)]
    {
        platform::is_physical_exclusion_verified()
    }
    #[cfg(not(windows))]
    {
        false
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PrivacyCurtainOutcome {
    pub curtain_active: bool,
    pub curtain_desired: bool,
    pub backup_ready: bool,
    pub topology_restored: bool,
    pub layout_complete: bool,
    pub privacy_gen: u64,
}

#[cfg(not(windows))]
fn curtain_only_outcome(curtain_active: bool, privacy_gen: u64) -> PrivacyCurtainOutcome {
    PrivacyCurtainOutcome {
        curtain_active,
        curtain_desired: cfg!(target_os = "macos") && curtain_active,
        backup_ready: false,
        topology_restored: false,
        layout_complete: true,
        privacy_gen,
    }
}

pub fn privacy_curtain_status_detailed() -> PrivacyCurtainOutcome {
    #[cfg(windows)]
    {
        platform::curtain_status()
    }
    #[cfg(not(windows))]
    {
        let active = is_privacy_curtain_active();
        #[cfg(target_os = "macos")]
        let gen = if active { platform::current_generation() } else { 0 };
        #[cfg(not(target_os = "macos"))]
        let gen = 0;
        curtain_only_outcome(active, gen)
    }
}

pub async fn exclude_privacy_physical_displays(
    app: &AppHandle,
    expected_gen: u64,
) -> Result<PrivacyCurtainOutcome, &'static str> {
    let _ = app;
    #[cfg(windows)]
    {
        tokio::task::spawn_blocking(move || platform::request_exclusion(expected_gen))
            .await
            .map_err(|_| "privacy curtain exclusion was interrupted")?
    }
    #[cfg(not(windows))]
    {
        let _ = expected_gen;
        Ok(privacy_curtain_status_detailed())
    }
}

fn curtain_changes() -> &'static watch::Sender<bool> {
    CURTAIN_CHANGES.get_or_init(|| watch::channel(false).0)
}

pub(crate) fn subscribe_privacy_curtain() -> watch::Receiver<bool> {
    curtain_changes().subscribe()
}

fn set_curtain_active(active: bool) {
    if CURTAIN_ACTIVE.swap(active, Ordering::AcqRel) != active {
        curtain_changes().send_replace(active);
    }
}

#[cfg(test)]
#[test]
fn idle_curtain_reports_no_backup_or_pending_layout() {
    #[cfg(windows)]
    let _guard = CURTAIN_TEST_LOCK.lock().unwrap();
    assert_eq!(
        privacy_curtain_status_detailed(),
        PrivacyCurtainOutcome {
            curtain_active: false,
            curtain_desired: false,
            backup_ready: false,
            topology_restored: false,
            layout_complete: true,
            privacy_gen: 0,
        }
    );
}

#[cfg(all(test, not(windows)))]
#[test]
fn physical_displays_are_not_excluded_on_non_windows() {
    assert!(!is_physical_display_excluded());
    assert!(!is_physical_exclusion_verified());
}

pub fn clear_privacy_curtain_sync() {
    #[cfg(windows)]
    platform::clear_curtain_sync();
    #[cfg(target_os = "macos")]
    {
        platform::cancel_and_restore_sync();
        set_curtain_active(false);
        if let Some(app) = APP_HANDLE.get() {
            let handle = app.clone();
            let _ = app.run_on_main_thread(move || {
                close_macos_crt_windows(&handle);
            });
        }
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    set_curtain_active(false);
}

pub fn set_privacy_curtain(app: &AppHandle, enabled: bool) {
    let _ = APP_HANDLE.set(app.clone());
    let handle = app.clone();
    tauri::async_runtime::spawn(async move {
        let _ = set_privacy_curtain_checked(&handle, enabled).await;
    });
}

pub async fn set_privacy_curtain_checked(
    app: &AppHandle,
    enabled: bool,
) -> Result<bool, &'static str> {
    set_privacy_curtain_mode_checked(app, enabled, enabled).await
}

pub async fn set_privacy_curtain_mode_checked(
    app: &AppHandle,
    enabled: bool,
    allow_exclude: bool,
) -> Result<bool, &'static str> {
    let outcome = if enabled {
        apply_privacy_curtain_detailed(app, true, allow_exclude).await?
    } else {
        disable_privacy_curtain_for_gen(app, None).await?
    };
    Ok(outcome.curtain_active)
}

#[cfg(any(windows, target_os = "macos", test))]
fn can_disable_generation(expected: u64, armed: bool, desired: u64, applied: u64) -> bool {
    !armed || (desired == expected && applied == expected)
}

#[cfg(any(windows, test))]
fn disarm_curtain_flags(
    enabled: &AtomicBool,
    allow_exclude: &AtomicBool,
    backup_ready: &AtomicBool,
    failure_streak: &std::sync::atomic::AtomicU32,
) {
    enabled.store(false, Ordering::Release);
    allow_exclude.store(false, Ordering::Release);
    backup_ready.store(false, Ordering::Release);
    failure_streak.store(0, Ordering::Release);
}

#[cfg(test)]
#[test]
fn guarded_disable_preserves_other_armed_generations() {
    assert!(!can_disable_generation(7, true, 8, 8));
    assert!(!can_disable_generation(7, true, 8, 7));
    assert!(!can_disable_generation(7, true, 7, 6));
    assert!(can_disable_generation(7, true, 7, 7));
    assert!(can_disable_generation(7, false, 8, 8));
}

#[cfg(test)]
#[test]
fn disarming_curtain_clears_exclusion_request_and_permits_later_cleanup() {
    let armed = AtomicBool::new(true);
    let exclude = AtomicBool::new(true);
    let ready = AtomicBool::new(true);
    let failures = std::sync::atomic::AtomicU32::new(5);
    disarm_curtain_flags(&armed, &exclude, &ready, &failures);
    assert!(!armed.load(Ordering::Acquire));
    assert!(!exclude.load(Ordering::Acquire));
    assert!(!ready.load(Ordering::Acquire));
    assert_eq!(failures.load(Ordering::Acquire), 0);
    assert!(can_disable_generation(1, armed.load(Ordering::Acquire), 2, 2));
}

pub async fn disable_privacy_curtain_for_gen(
    app: &AppHandle,
    expected_gen: Option<u64>,
) -> Result<PrivacyCurtainOutcome, &'static str> {
    let Some(gen) = expected_gen else {
        return apply_privacy_curtain_detailed(app, false, false).await;
    };
    if gen == 0 {
        return Err("invalid privacy curtain generation");
    }
    #[cfg(windows)]
    {
        tokio::task::spawn_blocking(move || platform::request_guarded_disable(gen))
            .await
            .map_err(|_| "privacy curtain update was interrupted")?
    }
    #[cfg(target_os = "macos")]
    {
        let (sent, received) = oneshot::channel();
        let handle = app.clone();
        app.run_on_main_thread(move || {
            if platform::disarm_for_generation(gen) {
                close_macos_crt_windows(&handle);
            }
            let _ = sent.send(privacy_curtain_status_detailed());
        })
        .map_err(|_| "could not schedule macOS privacy curtain close")?;
        received.await.map_err(|_| "could not close macOS privacy curtain windows")
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        apply_privacy_curtain_detailed(app, false, false).await
    }
}

pub async fn apply_privacy_curtain_detailed(
    app: &AppHandle,
    enabled: bool,
    prepare_backup: bool,
) -> Result<PrivacyCurtainOutcome, &'static str> {
    let _ = APP_HANDLE.set(app.clone());
    #[cfg(not(windows))]
    let _ = prepare_backup;
    #[cfg(windows)]
    {
        let _ = app;
        struct WindowsCancelGuard(Option<u64>);
        impl Drop for WindowsCancelGuard {
            fn drop(&mut self) {
                if let Some(gen) = self.0.take() {
                    platform::cancel_curtain_gen(gen);
                }
            }
        }
        let gen = platform::bump_curtain_gen();
        let mut guard = WindowsCancelGuard(enabled.then_some(gen));
        let result =
            tokio::task::spawn_blocking(move || platform::set_curtain(enabled, prepare_backup, gen))
                .await
                .map_err(|_| "privacy curtain update was interrupted")?;
        guard.0 = None;
        result
    }
    #[cfg(target_os = "macos")]
    {
        if !enabled {
            platform::cancel_and_restore_sync();
            set_curtain_active(false);
            let (sent, received) = oneshot::channel();
            let handle = app.clone();
            app.run_on_main_thread(move || {
                close_macos_crt_windows(&handle);
                let _ = sent.send(());
            })
            .map_err(|_| "could not schedule macOS privacy curtain close")?;
            received
                .await
                .map_err(|_| "could not close macOS privacy curtain windows")?;
            return Ok(curtain_only_outcome(false, 0));
        }

        let gen = platform::current_generation() + 1;
        // Guard prepares and arms the macOS hardware-blackout critical section atomically.
        struct MacCancelGuard {
            gen: Option<u64>,
            app: AppHandle,
        }
        impl Drop for MacCancelGuard {
            fn drop(&mut self) {
                if let Some(gen) = self.gen.take() {
                    if platform::cancel_if_generation(gen) {
                        set_curtain_active(false);
                        let handle = self.app.clone();
                        let _ = self.app.run_on_main_thread(move || {
                            close_macos_crt_windows(&handle);
                        });
                    }
                }
            }
        }

        let gen = platform::begin_generation(gen);
        let mut guard = MacCancelGuard {
            gen: Some(gen),
            app: app.clone(),
        };
        let (prep_tx, prep_rx) = oneshot::channel();
        let handle = app.clone();
        app.run_on_main_thread(move || {
            if !platform::is_armed_generation(gen) || prep_tx.is_closed() {
                close_macos_crt_windows(&handle);
                return;
            }
            let res = platform::prepare_and_show_crt(&handle, gen);
            if prep_tx.send(res).is_err() {
                close_macos_crt_windows(&handle);
                let _ = platform::cancel_if_generation(gen);
            }
        })
        .map_err(|_| "could not schedule privacy curtain update")?;

        let displays = prep_rx
            .await
            .map_err(|_| "privacy curtain update was interrupted")??;

        tokio::time::sleep(std::time::Duration::from_millis(420)).await;

        let (fin_tx, fin_rx) = oneshot::channel();
        let handle = app.clone();
        if app
            .run_on_main_thread(move || {
                close_macos_crt_windows(&handle);
                if !platform::is_armed_generation(gen) || fin_tx.is_closed() {
                    let _ = platform::cancel_if_generation(gen);
                    let _ = fin_tx.send(Err("privacy curtain update was superseded"));
                    return;
                }
                let res = platform::apply_hardware_blackout(&displays, gen);
                if fin_tx.send(res).is_err() {
                    let _ = platform::cancel_if_generation(gen);
                }
            })
            .is_err()
        {
            return Err("could not schedule privacy curtain update");
        }

        match fin_rx
            .await
            .map_err(|_| "privacy curtain update was interrupted")?
        {
            Ok(()) => {
                guard.gen = None;
                platform::activate_generation(gen)?;
                Ok(curtain_only_outcome(true, gen))
            }
            Err(err) => Err(err),
        }
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let _ = app;
        if !enabled {
            set_curtain_active(false);
            return Ok(curtain_only_outcome(false, 0));
        }
        Err("privacy curtains are unavailable on this platform")
    }
}

#[cfg(any(windows, target_os = "macos", test))]
fn is_virtual_display_name(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    [
        "moonlightweb",
        "virtual",
        "mtt1337",
        "vdd by mtt",
        "mttvdd",
        "iddesk",
        "idddesk",
        "iddsample",
        "iddcx",
        "parsecvda",
        "amyuni",
        "gameviewer",
    ]
    .iter()
    .any(|needle| name.contains(needle))
}

#[cfg(target_os = "macos")]
fn close_macos_crt_windows(app: &AppHandle) {
    for (label, window) in app.webview_windows() {
        if label.starts_with(CURTAIN_PREFIX) {
            let _ = window.hide();
            if window.destroy().is_err() {
                let _ = window.close();
            }
        }
    }
}

#[cfg(target_os = "macos")]
const CRT_CURTAIN_INIT_JS: &str = r#"
(() => {
  function start() {
    const body = document.body;
    if (!body) return;
    Object.assign(document.documentElement.style, { background: '#000000', overflow: 'hidden' });
    Object.assign(body.style, { margin: '0', background: '#000000', overflow: 'hidden' });
    const phosphor = document.createElement('div');
    Object.assign(phosphor.style, {
      position: 'fixed', inset: '0', pointerEvents: 'none', opacity: '0',
      background: 'radial-gradient(ellipse at center, #fff 0%, #dcffe8 35%, #73ab91 85%, #233832 100%)',
      willChange: 'transform, opacity',
    });
    body.append(phosphor);
    requestAnimationFrame(() => {
      const collapse = phosphor.animate([
        { transform: 'scale(1, 1)', opacity: 0.9, offset: 0 },
        { transform: 'scale(1, 0.004)', opacity: 1, offset: 0.52 },
        { transform: 'scale(0.008, 0.004)', opacity: 1, offset: 0.83 },
        { transform: 'scale(0.008, 0.004)', opacity: 0, offset: 1 },
      ], { duration: 400, fill: 'forwards' });
      collapse.onfinish = () => phosphor.remove();
    });
  }
  if (document.body) start();
  else document.addEventListener('DOMContentLoaded', start, { once: true });
})();
"#;

#[cfg(any(windows, test))]
mod ccd {
    use std::collections::HashMap;
    use std::mem::{align_of, size_of};

    const DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE: u32 = 1;
    const DISPLAYCONFIG_PATH_MODE_IDX_INVALID: u32 = u32::MAX;
    pub(super) const DISPLAYCONFIG_PATH_ACTIVE: u32 = 0x0000_0001;
    const MAX_RESYNC_FAILURE_STREAK: u32 = 5;

    pub(super) fn should_reuse_existing_backup(
        captured_in_session: bool,
        physical_excluded: bool,
        live_physical_paths: usize,
        retained_fallback: bool,
        live_monitors_subset_of_saved: bool,
    ) -> bool {
        captured_in_session
            || physical_excluded
            || live_physical_paths == 0
            || (retained_fallback && live_monitors_subset_of_saved)
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default, PartialEq, Eq, Hash, Debug)]
    #[derive(serde::Serialize, serde::Deserialize)]
    pub(super) struct Luid {
        pub low_part: u32,
        pub high_part: i32,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
    #[derive(serde::Serialize, serde::Deserialize)]
    pub(super) struct DisplayConfigRational {
        numerator: u32,
        denominator: u32,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
    #[derive(serde::Serialize, serde::Deserialize)]
    pub(super) struct DisplayConfigPathSourceInfo {
        pub adapter_id: Luid,
        pub id: u32,
        mode_info_idx: u32,
        status_flags: u32,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
    #[derive(serde::Serialize, serde::Deserialize)]
    pub(super) struct DisplayConfigPathTargetInfo {
        pub adapter_id: Luid,
        pub id: u32,
        mode_info_idx: u32,
        pub output_technology: u32,
        pub rotation: u32,
        pub scaling: u32,
        pub refresh_rate: DisplayConfigRational,
        scan_line_ordering: u32,
        target_available: i32,
        status_flags: u32,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
    #[derive(serde::Serialize, serde::Deserialize)]
    pub(super) struct DisplayConfigPathInfo {
        pub source_info: DisplayConfigPathSourceInfo,
        pub target_info: DisplayConfigPathTargetInfo,
        pub flags: u32,
    }

    // The Win32 mode union contains a 64-bit video signal frequency.
    #[repr(C, align(8))]
    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    #[derive(serde::Serialize, serde::Deserialize)]
    pub(super) struct DisplayConfigModeInfo {
        info_type: u32,
        id: u32,
        adapter_id: Luid,
        #[serde(with = "mode_bytes")]
        data: [u8; 48],
    }

    mod mode_bytes {
        use serde::{Deserialize, Deserializer, Serialize, Serializer};

        pub fn serialize<S: Serializer>(data: &[u8; 48], serializer: S) -> Result<S::Ok, S::Error> {
            data.as_slice().serialize(serializer)
        }

        pub fn deserialize<'de, D: Deserializer<'de>>(
            deserializer: D,
        ) -> Result<[u8; 48], D::Error> {
            Vec::<u8>::deserialize(deserializer)?
                .try_into()
                .map_err(|_| serde::de::Error::custom("expected 48 CCD mode bytes"))
        }
    }

    const _: () = {
        assert!(size_of::<Luid>() == 8);
        assert!(size_of::<DisplayConfigRational>() == 8);
        assert!(size_of::<DisplayConfigPathSourceInfo>() == 20);
        assert!(size_of::<DisplayConfigPathTargetInfo>() == 48);
        assert!(size_of::<DisplayConfigPathInfo>() == 72);
        assert!(size_of::<DisplayConfigModeInfo>() == 64);
        assert!(align_of::<DisplayConfigModeInfo>() == 8);
    };

    #[derive(Clone, PartialEq, Eq, Debug)]
    #[derive(serde::Serialize, serde::Deserialize)]
    pub(super) struct StableTargetDescriptor {
        pub output_technology: u32,
        pub edid_manufacture_id: u16,
        pub edid_product_code_id: u16,
        pub connector_instance: u32,
        pub monitor_friendly_device_name: String,
        pub monitor_device_path: String,
        pub rotation: u32,
        pub scaling: u32,
        pub refresh_rate: DisplayConfigRational,
        pub source_geometry: Option<[u8; 20]>,
        #[serde(default)]
        pub source_group: u32,
    }

    #[derive(serde::Serialize, serde::Deserialize)]
    pub(super) struct TopologySnapshot {
        pub paths: Vec<DisplayConfigPathInfo>,
        pub modes: Vec<DisplayConfigModeInfo>,
        #[serde(default, deserialize_with = "deserialize_stable_targets")]
        pub stable_targets: Vec<StableTargetDescriptor>,
        #[serde(default = "default_exclusion_started")]
        pub exclusion_started: bool,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub(super) struct Rect {
        pub left: i32,
        pub top: i32,
        pub right: i32,
        pub bottom: i32,
    }

    #[cfg_attr(not(windows), allow(dead_code))]
    pub(super) fn saved_snapshot_rects(snapshot: &TopologySnapshot) -> Vec<Rect> {
        let mut rects = Vec::new();
        for geom in snapshot.stable_targets.iter().filter_map(|t| t.source_geometry) {
            let width = u32::from_le_bytes(geom[0..4].try_into().unwrap());
            let height = u32::from_le_bytes(geom[4..8].try_into().unwrap());
            if width == 0 || height == 0 || width > i32::MAX as u32 || height > i32::MAX as u32 {
                continue;
            }
            let left = i32::from_le_bytes(geom[12..16].try_into().unwrap());
            let top = i32::from_le_bytes(geom[16..20].try_into().unwrap());
            let rect = Rect {
                left,
                top,
                right: left.saturating_add(width as i32),
                bottom: top.saturating_add(height as i32),
            };
            if !rects.contains(&rect) {
                rects.push(rect);
            }
        }
        rects
    }

    pub(super) fn sync_physical_restore_coverage(
        pre_rects: &[Rect],
        sync: impl FnOnce(&[Rect]) -> Result<(), &'static str>,
    ) -> Result<(), &'static str> {
        if pre_rects.is_empty() {
            return Err("could not detect physical monitor rects before restore");
        }
        sync(pre_rects)
    }

    fn default_exclusion_started() -> bool {
        true
    }

    pub(super) fn allow_background_recovery(
        desired_enabled: bool,
        recovery_authorized: bool,
    ) -> bool {
        !desired_enabled && recovery_authorized
    }

    pub(super) fn should_skip_stranded_restore(
        snapshot: Option<&TopologySnapshot>,
        active_physical_paths: Option<usize>,
    ) -> bool {
        snapshot.is_some_and(|saved| !saved.exclusion_started)
            && active_physical_paths.is_some_and(|count| count > 0)
    }

    fn deserialize_stable_targets<'de, D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Vec<StableTargetDescriptor>, D::Error> {
        let value = <serde_json::Value as serde::Deserialize>::deserialize(deserializer)?;
        let targets = serde_json::from_value(value).unwrap_or_default();
        Ok(stable_target_descriptors(targets))
    }

    pub(super) fn descriptor_has_identity(d: &StableTargetDescriptor) -> bool {
        !d.monitor_device_path.is_empty()
            || !d.monitor_friendly_device_name.is_empty()
            || d.edid_manufacture_id != 0
            || d.edid_product_code_id != 0
    }

    pub(super) fn stable_target_descriptors(
        targets: Vec<StableTargetDescriptor>,
    ) -> Vec<StableTargetDescriptor> {
        if targets.iter().all(descriptor_has_identity) {
            targets
        } else {
            Vec::new()
        }
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(super) enum PeriodicCoverage {
        DestroyAll,
        KeepAndRetry,
        MergeAndRetry,
        Sync,
    }

    pub(super) fn initial_curtain_coverage_confirmed(ccd_known: bool, rect_count: usize) -> bool {
        ccd_known || rect_count > 0
    }

    pub(super) fn periodic_coverage(
        bounds: Option<usize>,
        sources: Option<usize>,
        _excluded: bool,
    ) -> PeriodicCoverage {
        match bounds {
            Some(0) if sources == Some(0) => PeriodicCoverage::DestroyAll,
            None | Some(0) => PeriodicCoverage::KeepAndRetry,
            Some(count) if count < sources.unwrap_or(0) => PeriodicCoverage::MergeAndRetry,
            Some(_) => PeriodicCoverage::Sync,
        }
    }

    pub(super) fn should_degrade_after_resync_streak(streak: u32) -> bool {
        streak >= MAX_RESYNC_FAILURE_STREAK
    }

    pub(super) fn should_disable_on_enable_failure(was_protected: bool) -> bool {
        !was_protected
    }

    pub(super) fn should_preserve_curtain_on_coverage_failure(
        physical_excluded: bool,
        live_physical_paths: Option<usize>,
    ) -> bool {
        physical_excluded && live_physical_paths == Some(0)
    }

    pub(super) fn validate_curtain_generation(
        expected: u64,
        enabled: bool,
        desired: u64,
        applied: u64,
    ) -> Result<(), &'static str> {
        if expected == 0 || !enabled || expected != desired || expected != applied {
            return Err("privacy curtain generation mismatch");
        }
        Ok(())
    }

    pub(super) fn needs_topology_restore(excluded: bool, retained_fallback: bool) -> bool {
        excluded || retained_fallback
    }

    fn mode_source_position(mode: &DisplayConfigModeInfo) -> (i32, i32) {
        let x = i32::from_le_bytes(mode.data[12..16].try_into().unwrap());
        let y = i32::from_le_bytes(mode.data[16..20].try_into().unwrap());
        (x, y)
    }

    pub(super) fn source_mode_geometry(
        path: &DisplayConfigPathInfo,
        modes: &[DisplayConfigModeInfo],
    ) -> Option<[u8; 20]> {
        modes
            .get(path.source_info.mode_info_idx as usize)
            .filter(|mode| mode.info_type == DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE)
            .and_then(|mode| mode.data[..20].try_into().ok())
    }

    fn source_key(path: &DisplayConfigPathInfo) -> (Luid, u32) {
        (path.source_info.adapter_id, path.source_info.id)
    }

    fn target_key(path: &DisplayConfigPathInfo) -> (Luid, u32) {
        let target = &path.target_info;
        (target.adapter_id, target.id)
    }

    pub(super) fn source_groups(paths: &[DisplayConfigPathInfo]) -> Vec<u32> {
        let mut groups = HashMap::new();
        paths
            .iter()
            .map(|path| {
                let next_group = groups.len() as u32;
                *groups.entry(source_key(path)).or_insert(next_group)
            })
            .collect()
    }

    pub(super) fn snapshot_matches_exact(
        snapshot: &TopologySnapshot,
        active_physical_paths: &[DisplayConfigPathInfo],
        active_modes: &[DisplayConfigModeInfo],
    ) -> bool {
        if snapshot.paths.is_empty() || active_physical_paths.len() != snapshot.paths.len() {
            return false;
        }
        snapshot.paths.iter().all(|saved| {
            let Some(active) = active_physical_paths
                .iter()
                .find(|active| target_key(active) == target_key(saved))
            else {
                return false;
            };
            active.source_info.adapter_id == saved.source_info.adapter_id
                && active.source_info.id == saved.source_info.id
                && active.target_info.rotation == saved.target_info.rotation
                && active.target_info.scaling == saved.target_info.scaling
                && active.target_info.refresh_rate == saved.target_info.refresh_rate
                && source_mode_geometry(saved, &snapshot.modes)
                    == source_mode_geometry(active, active_modes)
        })
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    pub(super) enum RestoreRefreshRate {
        Saved,
        Unspecified,
    }

    pub(super) enum RestoreOutcome {
        MatchedSnapshot,
        FallbackPhysicalActive,
        Failed,
    }

    #[derive(Default)]
    pub(super) struct ActiveCcd {
        pub physical_paths: Vec<DisplayConfigPathInfo>,
        pub virtual_paths: Vec<DisplayConfigPathInfo>,
        pub modes: Vec<DisplayConfigModeInfo>,
        #[cfg(windows)]
        pub virtual_by_gdi_name: HashMap<String, bool>,
    }

    impl ActiveCcd {
        pub(super) fn restored_topology(
            &self,
            snapshot: Option<&TopologySnapshot>,
            refresh_rate: RestoreRefreshRate,
            descriptors: impl FnOnce(
                &[DisplayConfigPathInfo],
                &[DisplayConfigModeInfo],
            ) -> Vec<StableTargetDescriptor>,
        ) -> RestoreOutcome {
            if self.physical_paths.is_empty() {
                return RestoreOutcome::Failed;
            }
            let Some(saved) = snapshot.filter(|_| self.virtual_paths.is_empty()) else {
                return RestoreOutcome::FallbackPhysicalActive;
            };
            let targets = if saved.stable_targets.is_empty() {
                Vec::new()
            } else {
                descriptors(&self.physical_paths, &self.modes)
            };
            if snapshot_matches_with_descriptors(
                saved,
                &self.physical_paths,
                &self.modes,
                &targets,
                refresh_rate,
            ) {
                RestoreOutcome::MatchedSnapshot
            } else {
                RestoreOutcome::FallbackPhysicalActive
            }
        }
    }

    impl StableTargetDescriptor {
        fn matches(&self, actual: &Self, refresh_rate: RestoreRefreshRate) -> bool {
            self.same_monitor(actual)
                && self.rotation == actual.rotation
                && self.scaling == actual.scaling
                && (refresh_rate == RestoreRefreshRate::Unspecified
                    || self.refresh_rate == actual.refresh_rate)
                && self.source_geometry == actual.source_geometry
        }

        fn same_monitor(&self, actual: &Self) -> bool {
            if !self.monitor_device_path.is_empty() && !actual.monitor_device_path.is_empty() {
                return self
                    .monitor_device_path
                    .eq_ignore_ascii_case(&actual.monitor_device_path);
            }
            (self.edid_manufacture_id != 0
                || self.edid_product_code_id != 0
                || !self.monitor_friendly_device_name.is_empty())
                && self.output_technology == actual.output_technology
                && self.edid_manufacture_id == actual.edid_manufacture_id
                && self.edid_product_code_id == actual.edid_product_code_id
                && self.connector_instance == actual.connector_instance
                && self.monitor_friendly_device_name == actual.monitor_friendly_device_name
        }
    }

    pub(super) fn live_monitors_are_saved(
        snapshot: &TopologySnapshot,
        live_paths: &[DisplayConfigPathInfo],
        live_descriptors: &[StableTargetDescriptor],
    ) -> bool {
        if live_paths.is_empty() || live_paths.len() > snapshot.paths.len() {
            return false;
        }
        if snapshot.stable_targets.is_empty() {
            return live_paths.iter().all(|live| {
                snapshot.paths.iter().any(|saved| {
                    saved.target_info.adapter_id == live.target_info.adapter_id
                        && saved.target_info.id == live.target_info.id
                })
            });
        }
        snapshot.stable_targets.len() == snapshot.paths.len()
            && live_descriptors.len() == live_paths.len()
            && live_descriptors.iter().all(|live| {
                snapshot
                    .stable_targets
                    .iter()
                    .any(|saved| saved.same_monitor(live))
            })
    }

    pub(super) fn snapshot_matches_with_descriptors(
        snapshot: &TopologySnapshot,
        active_physical_paths: &[DisplayConfigPathInfo],
        active_modes: &[DisplayConfigModeInfo],
        active_descriptors: &[StableTargetDescriptor],
        refresh_rate: RestoreRefreshRate,
    ) -> bool {
        if snapshot.stable_targets.is_empty() {
            return snapshot_matches_exact(snapshot, active_physical_paths, active_modes);
        }
        if snapshot.stable_targets.len() != snapshot.paths.len()
            || active_descriptors.len() != snapshot.stable_targets.len()
            || active_physical_paths.len() != snapshot.paths.len()
        {
            return false;
        }

        select_matching_paths(
            &snapshot.stable_targets,
            active_physical_paths,
            |saved, index| saved.matches(&active_descriptors[index], refresh_rate),
        )
        .is_some()
    }

    fn select_matching_paths(
        saved: &[StableTargetDescriptor],
        paths: &[DisplayConfigPathInfo],
        matches: impl Fn(&StableTargetDescriptor, usize) -> bool,
    ) -> Option<Vec<usize>> {
        let candidates: Vec<Vec<usize>> = saved
            .iter()
            .map(|target| {
                (0..paths.len())
                    .filter(|&index| matches(target, index))
                    .collect()
            })
            .collect();
        if candidates.iter().any(Vec::is_empty) {
            return None;
        }
        let mut selected = Vec::with_capacity(saved.len());
        assign_matching_paths(saved, paths, &candidates, &mut selected).then_some(selected)
    }

    fn assign_matching_paths(
        saved: &[StableTargetDescriptor],
        paths: &[DisplayConfigPathInfo],
        candidates: &[Vec<usize>],
        selected: &mut Vec<usize>,
    ) -> bool {
        let index = selected.len();
        let Some(options) = candidates.get(index) else {
            return true;
        };
        // A descriptor without a device path may match more than one target.
        for &option in options {
            let path = &paths[option];
            let compatible = selected.iter().enumerate().all(|(previous, &assigned)| {
                let assigned = &paths[assigned];
                let same_group = saved[previous].source_group == saved[index].source_group;
                target_key(assigned) != target_key(path)
                    && (source_key(assigned) == source_key(path)) == same_group
            });
            if compatible {
                selected.push(option);
                if assign_matching_paths(saved, paths, candidates, selected) {
                    return true;
                }
                selected.pop();
            }
        }
        false
    }

    pub(super) fn remap_snapshot_to_available_paths(
        snapshot: &TopologySnapshot,
        available_paths: &[DisplayConfigPathInfo],
        available_descriptors: &[StableTargetDescriptor],
    ) -> Option<(Vec<DisplayConfigPathInfo>, Vec<DisplayConfigModeInfo>)> {
        if snapshot.stable_targets.is_empty()
            || snapshot.stable_targets.len() != snapshot.paths.len()
            || available_paths.len() != available_descriptors.len()
        {
            return None;
        }
        let selected = select_matching_paths(
            &snapshot.stable_targets,
            available_paths,
            |saved, index| {
                available_paths[index].target_info.target_available != 0
                    && saved.same_monitor(&available_descriptors[index])
            },
        )?;
        let mut modes = Vec::new();
        let mut source_modes = HashMap::new();
        let paths = selected
            .into_iter()
            .zip(&snapshot.stable_targets)
            .map(|(index, saved)| {
                let path = &available_paths[index];
                let (adapter_id, id) = source_key(path);
                let mode_info_idx = saved.source_geometry.map_or(
                    DISPLAYCONFIG_PATH_MODE_IDX_INVALID,
                    |geometry| {
                        *source_modes.entry((adapter_id, id)).or_insert_with(|| {
                            let mut data = [0; 48];
                            data[..20].copy_from_slice(&geometry);
                            let index = modes.len() as u32;
                            modes.push(DisplayConfigModeInfo {
                                info_type: DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE,
                                id,
                                adapter_id,
                                data,
                            });
                            index
                        })
                    },
                );
                DisplayConfigPathInfo {
                    source_info: DisplayConfigPathSourceInfo {
                        adapter_id,
                        id,
                        mode_info_idx,
                        ..Default::default()
                    },
                    target_info: DisplayConfigPathTargetInfo {
                        adapter_id: path.target_info.adapter_id,
                        id: path.target_info.id,
                        mode_info_idx: DISPLAYCONFIG_PATH_MODE_IDX_INVALID,
                        output_technology: path.target_info.output_technology,
                        rotation: saved.rotation,
                        scaling: saved.scaling,
                        // CCD requires a zero refresh rate with unspecified scan-line ordering.
                        refresh_rate: DisplayConfigRational {
                            numerator: 0,
                            denominator: 0,
                        },
                        scan_line_ordering: 0,
                        ..Default::default()
                    },
                    flags: DISPLAYCONFIG_PATH_ACTIVE,
                }
            })
            .collect();
        Some((paths, modes))
    }

    pub(super) enum SnapshotRestorePaths {
        Saved,
        Remapped(Vec<DisplayConfigPathInfo>, Vec<DisplayConfigModeInfo>),
        NoMatch,
    }

    pub(super) fn snapshot_restore_paths(
        snapshot: &TopologySnapshot,
        query_available: impl FnOnce() -> Result<
            (Vec<DisplayConfigPathInfo>, Vec<StableTargetDescriptor>),
            i32,
        >,
    ) -> SnapshotRestorePaths {
        if snapshot.stable_targets.is_empty() {
            return SnapshotRestorePaths::Saved;
        }
        match query_available() {
            Ok((paths, descriptors)) => {
                match remap_snapshot_to_available_paths(snapshot, &paths, &descriptors) {
                    Some((paths, modes)) => SnapshotRestorePaths::Remapped(paths, modes),
                    None => SnapshotRestorePaths::NoMatch,
                }
            }
            Err(_) => SnapshotRestorePaths::Saved,
        }
    }

    pub(super) fn compact_subset_topology(
        paths: &[DisplayConfigPathInfo],
        modes: &[DisplayConfigModeInfo],
    ) -> (Vec<DisplayConfigPathInfo>, Vec<DisplayConfigModeInfo>) {
        let mut paths = paths.to_vec();
        let mut new_modes = Vec::new();
        let mut remapped = vec![DISPLAYCONFIG_PATH_MODE_IDX_INVALID; modes.len()];
        for path in &mut paths {
            for idx in [
                &mut path.source_info.mode_info_idx,
                &mut path.target_info.mode_info_idx,
            ] {
                if *idx == DISPLAYCONFIG_PATH_MODE_IDX_INVALID {
                    continue;
                }
                let Some(new_idx) = remapped.get_mut(*idx as usize) else {
                    *idx = DISPLAYCONFIG_PATH_MODE_IDX_INVALID;
                    continue;
                };
                if *new_idx == DISPLAYCONFIG_PATH_MODE_IDX_INVALID {
                    *new_idx = new_modes.len() as u32;
                    new_modes.push(modes[*idx as usize]);
                }
                *idx = *new_idx;
            }
        }

        let mut source_positions = new_modes
            .iter()
            .filter(|mode| mode.info_type == DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE)
            .map(mode_source_position);
        let Some((origin_x, origin_y)) = source_positions.next() else {
            return (paths, new_modes);
        };
        if (origin_x, origin_y) != (0, 0) && !source_positions.any(|position| position == (0, 0)) {
            for mode in new_modes
                .iter_mut()
                .filter(|mode| mode.info_type == DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE)
            {
                let (x, y) = mode_source_position(mode);
                mode.data[12..16].copy_from_slice(&x.saturating_sub(origin_x).to_le_bytes());
                mode.data[16..20].copy_from_slice(&y.saturating_sub(origin_y).to_le_bytes());
            }
        }
        (paths, new_modes)
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn enable_failure_preserves_an_existing_curtain() {
            assert!(!should_disable_on_enable_failure(true));
        }

        #[test]
        fn enable_failure_cleans_up_a_first_attempt() {
            assert!(should_disable_on_enable_failure(false));
        }

        #[test]
        fn physical_restore_requires_successful_precoverage() {
            let restore = |()| -> Result<(), &'static str> {
                panic!("physical restoration must wait for successful precoverage")
            };
            assert_eq!(
                sync_physical_restore_coverage(&[], |_| panic!("no physical rects to cover"))
                    .and_then(restore),
                Err("could not detect physical monitor rects before restore"),
            );

            let rects = [Rect {
                right: 1920,
                bottom: 1080,
                ..Rect::default()
            }];
            let error = "could not configure capture-excluded click-through privacy curtain";
            assert_eq!(
                sync_physical_restore_coverage(&rects, |rects_to_cover| {
                    assert_eq!(rects_to_cover, &rects);
                    Err(error)
                })
                .and_then(restore),
                Err(error),
            );
        }

        #[test]
        fn backup_reuse_preserves_session_snapshot_and_matching_fallback() {
            assert!(should_reuse_existing_backup(true, false, 1, false, false));
            assert!(should_reuse_existing_backup(false, true, 2, false, false));
            assert!(should_reuse_existing_backup(false, false, 0, false, false));
            assert!(should_reuse_existing_backup(false, false, 1, true, true));
            assert!(should_reuse_existing_backup(false, false, 2, true, true));
            assert!(!should_reuse_existing_backup(false, false, 2, true, false));
            assert!(!should_reuse_existing_backup(false, false, 1, false, true));
        }

        #[test]
        fn matches_known_virtual_display_names() {
            use super::super::is_virtual_display_name;

            for name in [
                "MoonlightWeb Virtual Display",
                "VDD by MTT",
                "DISPLAY#MTT1337",
                "MttVDD",
                "Root\\MttVDD",
                "IdDesk Device",
                "IddDesk Device",
                "GameViewer Virtual Display Adapter",
                "GameViewer Adapter",
            ] {
                assert!(is_virtual_display_name(name), "{name}");
            }
            for name in ["hidden", "QSN-CBB", "NVIDIA GeForce", "MNG007DA6-4"] {
                assert!(!is_virtual_display_name(name), "{name}");
            }
        }

        fn path(source: u32, target: u32) -> DisplayConfigPathInfo {
            let mut path = DisplayConfigPathInfo::default();
            path.source_info.mode_info_idx = source;
            path.target_info.mode_info_idx = target;
            path
        }

        fn mode(info_type: u32, x: i32, y: i32) -> DisplayConfigModeInfo {
            let mut data = [0; 48];
            data[12..16].copy_from_slice(&x.to_le_bytes());
            data[16..20].copy_from_slice(&y.to_le_bytes());
            DisplayConfigModeInfo {
                info_type,
                id: 0,
                adapter_id: Luid::default(),
                data,
            }
        }

        fn dual_monitor_snapshot() -> TopologySnapshot {
            let mut primary = path(0, DISPLAYCONFIG_PATH_MODE_IDX_INVALID);
            primary.target_info.id = 1;
            let mut secondary = path(1, DISPLAYCONFIG_PATH_MODE_IDX_INVALID);
            secondary.source_info.id = 1;
            secondary.target_info.id = 2;
            TopologySnapshot {
                paths: vec![primary, secondary],
                modes: vec![mode(1, 0, 0), mode(1, 2560, 0)],
                stable_targets: Vec::new(),
                exclusion_started: false,
            }
        }

        fn described_snapshot() -> TopologySnapshot {
            let mut snapshot = dual_monitor_snapshot();
            snapshot.stable_targets = snapshot
                .paths
                .iter()
                .zip(source_groups(&snapshot.paths))
                .enumerate()
                .map(|(index, (path, source_group))| StableTargetDescriptor {
                    output_technology: 5,
                    edid_manufacture_id: 42,
                    edid_product_code_id: 100,
                    connector_instance: index as u32,
                    monitor_friendly_device_name: "QSN-CBB".to_string(),
                    monitor_device_path: format!(r"DISPLAY\QSN\{index}"),
                    rotation: 1,
                    scaling: 1,
                    refresh_rate: DisplayConfigRational {
                        numerator: 60,
                        denominator: 1,
                    },
                    source_geometry: source_mode_geometry(path, &snapshot.modes),
                    source_group,
                })
                .collect();
            snapshot
        }

        #[test]
        fn saved_snapshot_rects_deduplicates_and_skips_missing_or_zero_dimensions() {
            let mut snapshot = described_snapshot();
            let template = snapshot.stable_targets[0].clone();
            snapshot.stable_targets.clear();
            for (width, height) in [(1920u32, 1080u32), (1920, 1080), (0, 1080), (1920, 0)] {
                let mut geom = [0; 20];
                geom[0..4].copy_from_slice(&width.to_le_bytes());
                geom[4..8].copy_from_slice(&height.to_le_bytes());
                geom[12..16].copy_from_slice(&(-1920i32).to_le_bytes());
                snapshot.stable_targets.push(StableTargetDescriptor {
                    source_geometry: Some(geom),
                    ..template.clone()
                });
            }
            snapshot.stable_targets.push(StableTargetDescriptor { source_geometry: None, ..template });
            assert_eq!(
                saved_snapshot_rects(&snapshot),
                vec![Rect { left: -1920, top: 0, right: 0, bottom: 1080 }]
            );
        }

        fn paths_with_new_adapters(snapshot: &TopologySnapshot) -> Vec<DisplayConfigPathInfo> {
            let mut active_paths = snapshot.paths.clone();
            for path in &mut active_paths {
                path.source_info.adapter_id.low_part += 1;
                path.target_info.adapter_id.low_part += 1;
            }
            active_paths
        }

        #[test]
        fn saved_monitors_match_after_partial_restore() {
            let snapshot = described_snapshot();
            let live_paths = paths_with_new_adapters(&snapshot);
            let mut live_descriptors = snapshot.stable_targets.clone();
            live_descriptors[1].refresh_rate.numerator = 30;

            assert!(live_monitors_are_saved(&snapshot, &live_paths, &live_descriptors));
            assert!(live_monitors_are_saved(
                &snapshot,
                &live_paths[1..],
                &live_descriptors[1..],
            ));
            assert!(!live_monitors_are_saved(&snapshot, &live_paths, &[]));

            live_descriptors[1].monitor_device_path = r"DISPLAY\OTHER\0".into();
            assert!(!live_monitors_are_saved(&snapshot, &live_paths, &live_descriptors));
        }

        #[test]
        fn legacy_backup_matches_saved_ccd_target_ids() {
            let snapshot = dual_monitor_snapshot();
            assert!(live_monitors_are_saved(&snapshot, &snapshot.paths, &[]));
            assert!(live_monitors_are_saved(&snapshot, &snapshot.paths[1..], &[]));
            assert!(!live_monitors_are_saved(
                &snapshot,
                &paths_with_new_adapters(&snapshot),
                &[],
            ));
        }

        #[test]
        fn stable_targets_require_a_hardware_identity_for_every_path() {
            let mut snapshot = described_snapshot();
            let mut blank = snapshot.stable_targets[1].clone();
            blank.monitor_device_path.clear();
            blank.monitor_friendly_device_name.clear();
            blank.edid_manufacture_id = 0;
            blank.edid_product_code_id = 0;
            assert!(!descriptor_has_identity(&blank));
            for identified in [
                StableTargetDescriptor { monitor_device_path: "path".into(), ..blank.clone() },
                StableTargetDescriptor { monitor_friendly_device_name: "QSN".into(), ..blank.clone() },
                StableTargetDescriptor { edid_manufacture_id: 42, ..blank.clone() },
                StableTargetDescriptor { edid_product_code_id: 100, ..blank.clone() },
            ] {
                assert!(descriptor_has_identity(&identified));
            }
            assert!(stable_target_descriptors(Vec::new()).is_empty());
            assert_eq!(
                stable_target_descriptors(snapshot.stable_targets.clone()),
                snapshot.stable_targets
            );
            snapshot.stable_targets[1] = blank;
            let backup = serde_json::to_value(&snapshot).unwrap();
            snapshot.stable_targets = stable_target_descriptors(snapshot.stable_targets);
            assert!(snapshot.stable_targets.is_empty());
            let loaded: TopologySnapshot = serde_json::from_value(backup).unwrap();
            assert!(loaded.stable_targets.is_empty());
            assert!(snapshot_matches_with_descriptors(
                &snapshot, &snapshot.paths, &snapshot.modes, &[], RestoreRefreshRate::Saved,
            ));
            assert!(!snapshot_matches_with_descriptors(
                &snapshot, &paths_with_new_adapters(&snapshot), &snapshot.modes, &[],
                RestoreRefreshRate::Saved,
            ));
        }

        #[test]
        fn initial_coverage_requires_known_ccd_or_physical_rects() {
            assert!(!initial_curtain_coverage_confirmed(false, 0));
            assert!(initial_curtain_coverage_confirmed(true, 0));
            assert!(initial_curtain_coverage_confirmed(false, 1));
        }

        #[test]
        fn periodic_resync_retains_coverage_during_display_changes() {
            use PeriodicCoverage::*;
            assert_eq!(periodic_coverage(None, Some(0), true), KeepAndRetry);
            assert_eq!(periodic_coverage(Some(0), None, true), KeepAndRetry);
            assert_eq!(periodic_coverage(Some(0), Some(1), true), KeepAndRetry);
            assert_eq!(periodic_coverage(Some(0), Some(0), false), DestroyAll);
            assert_eq!(periodic_coverage(Some(1), Some(2), false), MergeAndRetry);
            assert_eq!(periodic_coverage(Some(2), Some(2), false), Sync);
            assert_eq!(periodic_coverage(Some(0), Some(0), true), DestroyAll);
        }

        #[test]
        fn periodic_resync_degrades_after_five_consecutive_failures() {
            for streak in 0..5 {
                assert!(!should_degrade_after_resync_streak(streak));
            }
            assert!(should_degrade_after_resync_streak(5));
            assert!(should_degrade_after_resync_streak(6));
        }

        #[test]
        fn coverage_failure_preserves_curtain_only_with_verified_physical_exclusion() {
            assert!(should_preserve_curtain_on_coverage_failure(true, Some(0)));
            for (excluded, live_paths) in [
                (true, Some(1)),
                (true, None),
                (false, Some(0)),
                (false, Some(1)),
                (false, None),
            ] {
                assert!(!should_preserve_curtain_on_coverage_failure(excluded, live_paths));
            }
        }

        #[test]
        fn curtain_updates_require_the_enabled_applied_generation() {
            assert_eq!(validate_curtain_generation(7, true, 7, 7), Ok(()));
            for (expected, enabled, desired, applied) in [
                (0, true, 0, 0),
                (7, false, 7, 7),
                (7, true, 8, 7),
                (7, true, 7, 6),
            ] {
                assert_eq!(
                    validate_curtain_generation(expected, enabled, desired, applied),
                    Err("privacy curtain generation mismatch")
                );
            }
        }

        #[test]
        fn cancel_skips_restore_unless_exclusion_or_recovery_is_pending() {
            assert!(!needs_topology_restore(false, false));
            assert!(needs_topology_restore(true, false));
            assert!(needs_topology_restore(false, true));
        }

        #[test]
        fn identical_runtime_paths_cannot_mask_a_replacement_monitor() {
            let snapshot = described_snapshot();
            let mut actual = snapshot.stable_targets.clone();
            actual[0].edid_product_code_id += 1;
            actual[0].monitor_device_path.push_str("-replacement");
            assert!(snapshot_matches_exact(&snapshot, &snapshot.paths, &snapshot.modes));
            assert!(!snapshot_matches_with_descriptors(
                &snapshot, &snapshot.paths, &snapshot.modes, &actual,
                RestoreRefreshRate::Saved,
            ));
        }

        #[test]
        fn matches_stable_descriptors_after_runtime_luids_change() {
            let snapshot = described_snapshot();
            let mut active_paths = paths_with_new_adapters(&snapshot);
            let mut active_descriptors = snapshot.stable_targets.clone();
            active_descriptors[0]
                .monitor_device_path
                .make_ascii_lowercase();
            active_paths.reverse();
            active_descriptors.reverse();
            assert!(!snapshot_matches_exact(
                &snapshot,
                &active_paths,
                &snapshot.modes
            ));
            assert!(snapshot_matches_with_descriptors(
                &snapshot,
                &active_paths,
                &snapshot.modes,
                &active_descriptors,
                RestoreRefreshRate::Saved,
            ));
        }

        #[test]
        fn matches_identical_monitor_models_one_to_one_with_their_own_geometry() {
            for use_device_path in [true, false] {
                let mut snapshot = described_snapshot();
                snapshot.stable_targets[1].refresh_rate.numerator = 75;
                if use_device_path {
                    snapshot.stable_targets[1].connector_instance = 0;
                } else {
                    for target in &mut snapshot.stable_targets {
                        target.monitor_device_path.clear();
                    }
                }
                let active_paths = paths_with_new_adapters(&snapshot);
                let matches = |active_descriptors: &[StableTargetDescriptor]| {
                    snapshot_matches_with_descriptors(
                        &snapshot,
                        &active_paths,
                        &snapshot.modes,
                        active_descriptors,
                        RestoreRefreshRate::Saved,
                    )
                };
                let mut actual = snapshot.stable_targets.clone();
                assert!(matches(&actual));

                actual[0].source_geometry = snapshot.stable_targets[1].source_geometry;
                actual[1].source_geometry = snapshot.stable_targets[0].source_geometry;
                assert!(!matches(&actual));

                actual.clone_from(&snapshot.stable_targets);
                actual[0].source_geometry.as_mut().unwrap()[0] ^= 1;
                assert!(!matches(&actual));

                actual.clone_from(&snapshot.stable_targets);
                actual[0].refresh_rate = snapshot.stable_targets[1].refresh_rate;
                actual[1].refresh_rate = snapshot.stable_targets[0].refresh_rate;
                assert!(!matches(&actual));

                actual.clone_from(&snapshot.stable_targets);
                actual[1] = actual[0].clone();
                assert!(!matches(&actual));
            }
        }

        #[test]
        fn does_not_reuse_the_same_active_descriptor() {
            let mut snapshot = described_snapshot();
            let active_paths = paths_with_new_adapters(&snapshot);
            let active_descriptors = snapshot.stable_targets.clone();
            snapshot.stable_targets[1] = snapshot.stable_targets[0].clone();
            assert!(!snapshot_matches_with_descriptors(
                &snapshot,
                &active_paths,
                &snapshot.modes,
                &active_descriptors,
                RestoreRefreshRate::Saved,
            ));
        }

        #[test]
        fn matches_a_missing_device_path_without_consuming_the_only_exact_identity() {
            let mut snapshot = described_snapshot();
            let active_paths = paths_with_new_adapters(&snapshot);
            snapshot.stable_targets[1].source_geometry = snapshot.stable_targets[0].source_geometry;
            snapshot.stable_targets[1].connector_instance = 0;
            let mut active_descriptors = snapshot.stable_targets.clone();
            snapshot.stable_targets[0].monitor_device_path.clear();
            assert!(snapshot_matches_with_descriptors(
                &snapshot,
                &active_paths,
                &snapshot.modes,
                &active_descriptors,
                RestoreRefreshRate::Saved,
            ));
            active_descriptors.reverse();
            assert!(snapshot_matches_with_descriptors(
                &snapshot,
                &active_paths,
                &snapshot.modes,
                &active_descriptors,
                RestoreRefreshRate::Saved,
            ));
        }

        #[test]
        fn snapshot_restore_prefers_remapped_paths_and_modes() {
            let snapshot = described_snapshot();
            let mut available = paths_with_new_adapters(&snapshot);
            for path in &mut available {
                path.target_info.target_available = 1;
                path.target_info.id += 10;
                path.source_info.id += 20;
            }
            let expected = available.clone();
            let restore = snapshot_restore_paths(&snapshot, || {
                Ok((available, snapshot.stable_targets.clone()))
            });
            let SnapshotRestorePaths::Remapped(paths, modes) = restore else {
                panic!("expected stable targets to select remapped topology");
            };
            assert_eq!(paths.len(), expected.len());
            for (path, expected) in paths.iter().zip(expected) {
                assert_eq!(target_key(path), target_key(&expected));
                let mode = &modes[path.source_info.mode_info_idx as usize];
                assert_eq!((mode.adapter_id, mode.id), source_key(&expected));
            }
        }

        #[test]
        fn snapshot_restore_uses_saved_paths_only_without_descriptors_or_a_query_result() {
            let legacy = dual_monitor_snapshot();
            assert!(matches!(
                snapshot_restore_paths(&legacy, || panic!("unexpected CCD query")),
                SnapshotRestorePaths::Saved
            ));
            let snapshot = described_snapshot();
            assert!(matches!(
                snapshot_restore_paths(&snapshot, || Err(122)),
                SnapshotRestorePaths::Saved
            ));
            assert!(matches!(
                snapshot_restore_paths(&snapshot, || Ok((Vec::new(), Vec::new()))),
                SnapshotRestorePaths::NoMatch
            ));
        }

        #[test]
        fn remapped_layout_accepts_windows_selected_refresh_only_with_all_saved_displays() {
            use RestoreOutcome::{FallbackPhysicalActive, MatchedSnapshot};
            use RestoreRefreshRate::{Saved, Unspecified};

            let mut snapshot = described_snapshot();
            for (index, target) in snapshot.stable_targets.iter_mut().enumerate() {
                let mode = &mut snapshot.modes[index];
                mode.data[..4].copy_from_slice(&2560u32.to_le_bytes());
                mode.data[4..8].copy_from_slice(&1440u32.to_le_bytes());
                target.source_geometry = Some(mode.data[..20].try_into().unwrap());
                snapshot.paths[index].target_info.refresh_rate = target.refresh_rate;
            }
            let mut available = paths_with_new_adapters(&snapshot);
            for path in &mut available {
                path.target_info.target_available = 1;
            }
            let (physical_paths, modes) =
                remap_snapshot_to_available_paths(&snapshot, &available, &snapshot.stable_targets)
                    .unwrap();
            let mut ccd = ActiveCcd {
                physical_paths,
                modes,
                ..ActiveCcd::default()
            };
            for path in &mut ccd.physical_paths {
                assert_eq!(path.target_info.refresh_rate, DisplayConfigRational::default());
                path.target_info.refresh_rate = DisplayConfigRational {
                    numerator: 144,
                    denominator: 1,
                };
            }
            let check = |ccd: &ActiveCcd, rate, targets: &[StableTargetDescriptor]| {
                ccd.restored_topology(Some(&snapshot), rate, |paths, modes| {
                    paths.iter()
                        .zip(targets)
                        .map(|(path, target)| StableTargetDescriptor {
                            source_geometry: source_mode_geometry(path, modes),
                            refresh_rate: path.target_info.refresh_rate,
                            ..target.clone()
                        })
                        .collect()
                })
            };
            let targets = &snapshot.stable_targets;
            assert!(matches!(check(&ccd, Saved, targets), FallbackPhysicalActive));
            assert!(matches!(check(&ccd, Unspecified, targets), MatchedSnapshot));

            let mut replaced = targets.clone();
            replaced[1].monitor_device_path.push_str("-replacement");
            assert!(matches!(check(&ccd, Unspecified, &replaced), FallbackPhysicalActive));

            ccd.virtual_paths.push(DisplayConfigPathInfo::default());
            assert!(matches!(check(&ccd, Unspecified, targets), FallbackPhysicalActive));
            ccd.virtual_paths.clear();
            let saved_mode = ccd.modes[1];
            ccd.modes[1].data[12..16].copy_from_slice(&0i32.to_le_bytes());
            assert!(matches!(check(&ccd, Unspecified, targets), FallbackPhysicalActive));
            ccd.modes[1] = saved_mode;
            ccd.physical_paths.pop();
            assert!(matches!(check(&ccd, Unspecified, targets), FallbackPhysicalActive));
        }

        #[test]
        fn remaps_extended_displays_after_reboot_with_distinct_sources_and_saved_geometry() {
            let snapshot = described_snapshot();
            let mut available = paths_with_new_adapters(&snapshot);
            for path in &mut available {
                path.target_info.target_available = 1;
                path.target_info.id += 10;
                path.target_info.output_technology = 5;
                path.source_info.id += 20;
            }
            let mut alternate = available[0];
            alternate.source_info.id = available[1].source_info.id;
            available.insert(0, alternate);
            let mut descriptors = snapshot.stable_targets.clone();
            descriptors.insert(0, descriptors[0].clone());
            descriptors[1].monitor_device_path.make_ascii_lowercase();
            for descriptor in &mut descriptors {
                descriptor.source_geometry = None;
            }

            let (paths, modes) =
                remap_snapshot_to_available_paths(&snapshot, &available, &descriptors).unwrap();
            assert_eq!(paths.len(), 2);
            assert_eq!(modes.len(), 2);
            for (index, path) in paths.iter().enumerate() {
                let expected = &available[index + 1];
                let saved = &snapshot.stable_targets[index];
                assert_eq!(source_key(path), source_key(expected));
                assert_eq!(target_key(path), target_key(expected));
                assert_eq!(path.flags, DISPLAYCONFIG_PATH_ACTIVE);
                assert_eq!(
                    path.target_info.output_technology,
                    expected.target_info.output_technology
                );
                assert_eq!(path.target_info.rotation, saved.rotation);
                assert_eq!(path.target_info.scaling, saved.scaling);
                assert_eq!(
                    path.target_info.mode_info_idx,
                    DISPLAYCONFIG_PATH_MODE_IDX_INVALID
                );
                assert_eq!(path.target_info.scan_line_ordering, 0);
                assert_eq!(
                    path.target_info.refresh_rate,
                    DisplayConfigRational {
                        numerator: 0,
                        denominator: 0,
                    }
                );
                assert_eq!(source_mode_geometry(path, &modes), saved.source_geometry);
                assert_eq!((modes[index].adapter_id, modes[index].id), source_key(path));
            }

            available[2].target_info.target_available = 0;
            assert!(
                remap_snapshot_to_available_paths(&snapshot, &available, &descriptors).is_none()
            );
        }

        #[test]
        fn remaps_cloned_displays_to_a_shared_source_and_mode() {
            let mut snapshot = described_snapshot();
            snapshot.paths[1].source_info = snapshot.paths[0].source_info;
            snapshot.stable_targets[1].source_group = snapshot.stable_targets[0].source_group;
            snapshot.stable_targets[1].source_geometry = snapshot.stable_targets[0].source_geometry;
            let mut available = paths_with_new_adapters(&snapshot);
            for path in &mut available {
                path.target_info.target_available = 1;
            }
            let mut alternate = available[1];
            alternate.source_info.id += 1;
            available.insert(1, alternate);
            let mut descriptors = snapshot.stable_targets.clone();
            descriptors.push(descriptors[1].clone());

            let (paths, modes) =
                remap_snapshot_to_available_paths(&snapshot, &available, &descriptors).unwrap();
            assert_eq!(modes.len(), 1);
            assert_eq!(source_key(&paths[0]), source_key(&paths[1]));
            assert_eq!(
                paths[0].source_info.mode_info_idx,
                paths[1].source_info.mode_info_idx
            );
            assert_eq!(
                source_mode_geometry(&paths[1], &modes),
                snapshot.stable_targets[1].source_geometry
            );

            let mut extended = paths;
            extended[1].source_info.id += 1;
            assert!(!snapshot_matches_with_descriptors(
                &snapshot,
                &extended,
                &modes,
                &snapshot.stable_targets,
                RestoreRefreshRate::Saved,
            ));
        }

        #[test]
        fn missing_or_corrupt_descriptors_only_allow_an_exact_match() {
            let mut snapshot = dual_monitor_snapshot();
            let active_paths = paths_with_new_adapters(&snapshot);
            assert!(snapshot_matches_with_descriptors(
                &snapshot,
                &snapshot.paths,
                &snapshot.modes,
                &[],
                RestoreRefreshRate::Saved,
            ));
            assert!(!snapshot_matches_with_descriptors(
                &snapshot,
                &active_paths,
                &snapshot.modes,
                &[],
                RestoreRefreshRate::Saved,
            ));

            snapshot.stable_targets = described_snapshot().stable_targets;
            snapshot.stable_targets.truncate(1);
            assert!(!snapshot_matches_with_descriptors(
                &snapshot,
                &active_paths,
                &snapshot.modes,
                &snapshot.stable_targets,
                RestoreRefreshRate::Saved,
            ));

            snapshot.stable_targets = described_snapshot().stable_targets;
            for target in &mut snapshot.stable_targets {
                target.monitor_device_path.clear();
                target.monitor_friendly_device_name.clear();
                target.edid_manufacture_id = 0;
                target.edid_product_code_id = 0;
            }
            assert!(!snapshot_matches_with_descriptors(
                &snapshot,
                &active_paths,
                &snapshot.modes,
                &snapshot.stable_targets,
                RestoreRefreshRate::Saved,
            ));
        }

        #[test]
        fn background_recovery_requires_authorization_and_privacy_off() {
            assert!(!allow_background_recovery(false, false));
            assert!(allow_background_recovery(false, true));
            assert!(!allow_background_recovery(true, false));
            assert!(!allow_background_recovery(true, true));
        }

        #[test]
        fn stranded_restore_skips_only_when_exclusion_never_started_and_a_physical_path_is_active() {
            let snapshot = described_snapshot();
            let mut backup = serde_json::to_value(&snapshot).unwrap();
            assert_eq!(backup["exclusion_started"], false);
            let saved: TopologySnapshot = serde_json::from_value(backup.clone()).unwrap();
            assert!(!should_skip_stranded_restore(Some(&saved), Some(0)));
            assert!(!should_skip_stranded_restore(Some(&saved), None));
            assert!(should_skip_stranded_restore(Some(&saved), Some(1)));
            assert_eq!(saved.paths, snapshot.paths);
            assert_eq!(saved.modes, snapshot.modes);
            assert_eq!(saved.stable_targets, snapshot.stable_targets);

            backup["exclusion_started"] = true.into();
            let saved: TopologySnapshot = serde_json::from_value(backup.clone()).unwrap();
            assert!(!should_skip_stranded_restore(Some(&saved), Some(1)));

            backup.as_object_mut().unwrap().remove("exclusion_started");
            let saved: TopologySnapshot = serde_json::from_value(backup).unwrap();
            assert!(saved.exclusion_started);
            assert!(!should_skip_stranded_restore(Some(&saved), Some(1)));
            assert!(!should_skip_stranded_restore(None, Some(1)));
        }

        #[test]
        fn loads_older_backups_and_ignores_malformed_descriptor_data() {
            let snapshot = described_snapshot();
            let mut backup = serde_json::to_value(&snapshot).unwrap();
            let loaded: TopologySnapshot = serde_json::from_value(backup.clone()).unwrap();
            assert_eq!(loaded.stable_targets, snapshot.stable_targets);

            let targets = backup
                .as_object_mut()
                .unwrap()
                .remove("stable_targets")
                .unwrap();
            let loaded: TopologySnapshot = serde_json::from_value(backup.clone()).unwrap();
            assert!(loaded.stable_targets.is_empty());
            assert!(snapshot_matches_exact(
                &loaded,
                &snapshot.paths,
                &snapshot.modes
            ));

            backup["stable_targets"] = targets;
            backup["stable_targets"][0]["source_geometry"] = serde_json::json!([0]);
            let loaded: TopologySnapshot = serde_json::from_value(backup).unwrap();
            assert!(loaded.stable_targets.is_empty());
            assert!(snapshot_matches_exact(
                &loaded,
                &snapshot.paths,
                &snapshot.modes
            ));
        }

        #[test]
        fn matches_the_saved_dual_monitor_layout() {
            let snapshot = dual_monitor_snapshot();
            let mut active_paths = snapshot.paths.clone();
            active_paths.reverse();
            assert!(snapshot_matches_exact(
                &snapshot,
                &active_paths,
                &snapshot.modes,
            ));
        }

        #[test]
        fn rejects_a_layout_with_a_missing_monitor() {
            let snapshot = dual_monitor_snapshot();
            assert!(!snapshot_matches_exact(
                &snapshot,
                &snapshot.paths[..1],
                &snapshot.modes,
            ));
        }

        #[test]
        fn rejects_a_layout_with_an_extra_monitor() {
            let snapshot = dual_monitor_snapshot();
            let mut active_paths = snapshot.paths.clone();
            let mut extra = active_paths[0];
            extra.target_info.id = 3;
            active_paths.push(extra);
            assert!(!snapshot_matches_exact(
                &snapshot,
                &active_paths,
                &snapshot.modes,
            ));
        }

        #[test]
        fn rejects_a_layout_with_swapped_monitor_positions() {
            let snapshot = dual_monitor_snapshot();
            let active_modes = [mode(1, 2560, 0), mode(1, 0, 0)];
            assert!(!snapshot_matches_exact(
                &snapshot,
                &snapshot.paths,
                &active_modes,
            ));
        }

        #[test]
        fn rejects_changed_source_resolution_or_pixel_format() {
            let snapshot = dual_monitor_snapshot();
            for (field, offset) in [("width", 0), ("height", 4), ("pixel format", 8)] {
                let mut active_modes = snapshot.modes.clone();
                active_modes[0].data[offset] ^= 1;
                assert!(
                    !snapshot_matches_exact(&snapshot, &snapshot.paths, &active_modes),
                    "accepted changed source {field}"
                );
            }
        }

        #[test]
        fn rejects_changed_target_rotation_scaling_or_refresh_rate() {
            let snapshot = dual_monitor_snapshot();
            let mut active_paths = snapshot.paths.clone();
            let saved_target = snapshot.paths[0].target_info;
            for changed_target in [
                DisplayConfigPathTargetInfo {
                    rotation: 2,
                    ..saved_target
                },
                DisplayConfigPathTargetInfo {
                    scaling: 2,
                    ..saved_target
                },
                DisplayConfigPathTargetInfo {
                    refresh_rate: DisplayConfigRational {
                        numerator: 60,
                        denominator: 1,
                    },
                    ..saved_target
                },
            ] {
                active_paths[0].target_info = changed_target;
                assert!(!snapshot_matches_exact(
                    &snapshot,
                    &active_paths,
                    &snapshot.modes,
                ));
            }
        }

        #[test]
        fn rejects_a_missing_or_invalid_active_source_mode() {
            let snapshot = dual_monitor_snapshot();
            let mut active_paths = snapshot.paths.clone();
            let mut active_modes = snapshot.modes.clone();
            let target_index = active_modes.len() as u32;
            active_modes.push(mode(2, 0, 0));
            for index in [
                DISPLAYCONFIG_PATH_MODE_IDX_INVALID,
                target_index + 1,
                target_index,
            ] {
                active_paths[0].source_info.mode_info_idx = index;
                assert!(
                    !snapshot_matches_exact(&snapshot, &active_paths, &active_modes),
                    "accepted invalid source mode index {index}"
                );
            }
        }

        #[test]
        fn compacts_shared_modes_and_rebases_the_primary_display() {
            let invalid = DISPLAYCONFIG_PATH_MODE_IDX_INVALID;
            let target = mode(2, 42, 100);
            let modes = [
                mode(1, 0, 0),
                target,
                mode(1, -1920, 1080),
                mode(1, 0, 1000),
            ];
            let (paths, modes) =
                compact_subset_topology(&[path(2, 1), path(2, invalid), path(3, 99)], &modes);
            assert_eq!(paths, [path(0, 1), path(0, invalid), path(2, invalid)]);
            assert_eq!(modes, [mode(1, 0, 0), target, mode(1, 1920, -80)]);
        }

        #[test]
        fn preserves_positions_if_a_kept_source_is_already_primary() {
            let modes = [mode(1, 1920, -100), mode(1, 0, 0)];
            let invalid = DISPLAYCONFIG_PATH_MODE_IDX_INVALID;
            let paths = [path(0, invalid), path(1, invalid)];
            assert_eq!(
                compact_subset_topology(&paths, &modes),
                (paths.to_vec(), modes.to_vec())
            );
        }
    }
}

#[cfg(windows)]
mod platform {
    use super::ccd::{
        allow_background_recovery, compact_subset_topology, initial_curtain_coverage_confirmed,
        live_monitors_are_saved, saved_snapshot_rects, Rect,
        needs_topology_restore, periodic_coverage, should_degrade_after_resync_streak,
        should_disable_on_enable_failure,
        should_preserve_curtain_on_coverage_failure,
        should_reuse_existing_backup, should_skip_stranded_restore,
        snapshot_restore_paths, source_groups, source_mode_geometry, sync_physical_restore_coverage,
        validate_curtain_generation,
        ActiveCcd, DisplayConfigModeInfo, DisplayConfigPathInfo, Luid, PeriodicCoverage, RestoreOutcome,
        RestoreRefreshRate, SnapshotRestorePaths,
        StableTargetDescriptor, TopologySnapshot, DISPLAYCONFIG_PATH_ACTIVE,
    };
    use super::{
        is_privacy_curtain_active, is_virtual_display_name, set_curtain_active, PrivacyCurtainOutcome,
        DISPLAY_RECOVERY_DIR,
    };
    use std::collections::VecDeque;
    use std::ffi::c_void;
    use std::fs;
    use std::io::{self, Write};
    use std::path::{Path, PathBuf};
    use std::ptr::{null, null_mut};
    use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
    use std::sync::{mpsc, Mutex, OnceLock};
    use std::time::{Duration, Instant};
    use tauri::WebviewWindow;

    const GWL_EXSTYLE: i32 = -20;
    const GWLP_USERDATA: i32 = -21;
    const WS_POPUP: u32 = 0x8000_0000;
    const WS_EX_TOPMOST: u32 = 0x0000_0008;
    const WS_EX_TRANSPARENT: u32 = 0x0000_0020;
    const WS_EX_TOOLWINDOW: u32 = 0x0000_0080;
    const WS_EX_LAYERED: u32 = 0x0008_0000;
    const WS_EX_NOACTIVATE: u32 = 0x0800_0000;
    const CURTAIN_EXSTYLE: u32 =
        WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_TRANSPARENT | WS_EX_NOACTIVATE | WS_EX_LAYERED;

    const LWA_ALPHA: u32 = 0x0000_0002;
    const WDA_EXCLUDEFROMCAPTURE: u32 = 0x0000_0011;
    const SW_SHOWNOACTIVATE: i32 = 4;
    const BLACK_BRUSH: i32 = 4;

    const QDC_ALL_PATHS: u32 = 0x0000_0001;
    const QDC_ONLY_ACTIVE_PATHS: u32 = 0x0000_0002;
    const DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INDIRECT_VIRTUAL: u32 = 17;
    const DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME: u32 = 1;
    const DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME: u32 = 2;
    const ERROR_INSUFFICIENT_BUFFER: i32 = 122;
    const SDC_TOPOLOGY_INTERNAL: u32 = 0x0000_0001;
    const SDC_TOPOLOGY_EXTEND: u32 = 0x0000_0004;
    const SDC_TOPOLOGY_EXTERNAL: u32 = 0x0000_0008;
    const SDC_USE_SUPPLIED_DISPLAY_CONFIG: u32 = 0x0000_0020;
    const SDC_APPLY: u32 = 0x0000_0080;
    const SDC_ALLOW_CHANGES: u32 = 0x0000_0400;

    const WM_DESTROY: u32 = 0x0002;
    const WM_PAINT: u32 = 0x000F;
    const WM_DISPLAYCHANGE: u32 = 0x007E;
    const WM_TIMER: u32 = 0x0113;
    const WM_WTSSESSION_CHANGE: u32 = 0x02B1;
    const NOTIFY_FOR_THIS_SESSION: u32 = 0;
    const WTS_CONSOLE_CONNECT: usize = 0x1;
    const WTS_SESSION_UNLOCK: usize = 0x8;
    const WM_APP_APPLY: u32 = 0x8001;
    const WM_APP_RECOVER: u32 = 0x8002;
    const WM_APP_EXCLUDE: u32 = 0x8003;
    const CRT_TIMER_ID: usize = 1;
    const RESYNC_TIMER_ID: usize = 2;
    const EXCL_TIMER_ID: usize = 3;
    const GUARD_TIMER_ID: usize = 4;
    const RECOVER_TIMER_ID: usize = 5;
    const RECOVER_INTERVAL_MS: u32 = 2000;
    const MAX_RECOVER_ATTEMPTS: u32 = 30;
    const COMMAND_TIMEOUT: Duration = Duration::from_millis(3200);
    const CRT_DURATION_MS: u64 = 420;
    const GUARD_INTERVAL_MS: u32 = 1500;
    const TOPOLOGY_APPLY_INTERVAL_MS: u64 = 300;

    static DESIRED_ENABLED: AtomicBool = AtomicBool::new(false);
    static RECOVERY_AUTHORIZED: AtomicBool = AtomicBool::new(true);
    static ALLOW_TOPOLOGY_EXCLUDE: AtomicBool = AtomicBool::new(false);
    static PREPARE_TOPOLOGY_BACKUP: AtomicBool = AtomicBool::new(false);
    static BACKUP_READY: AtomicBool = AtomicBool::new(false);
    static LAST_TOPOLOGY_RESTORED: AtomicBool = AtomicBool::new(false);
    static LAST_LAYOUT_COMPLETE: AtomicBool = AtomicBool::new(true);
    static RECOVER_ATTEMPTS: AtomicU32 = AtomicU32::new(0);
    static RESYNC_FAILURE_STREAK: AtomicU32 = AtomicU32::new(0);
    static DESIRED_GEN: AtomicU64 = AtomicU64::new(0);
    static WORKER_TID: AtomicU32 = AtomicU32::new(0);
    static CRT_DEADLINE_MS: AtomicU64 = AtomicU64::new(0);
    static LAST_TOPOLOGY_APPLY_MS: AtomicU64 = AtomicU64::new(0);
    static PHYSICAL_EXCLUDED_BY_HOMELOOK: AtomicBool = AtomicBool::new(false);
    static PHYSICAL_EXCLUSION_VERIFIED: AtomicBool = AtomicBool::new(false);
    static RETAINED_FALLBACK_BACKUP: AtomicBool = AtomicBool::new(false);
    static CAPTURED_IN_CURRENT_SESSION: AtomicBool = AtomicBool::new(false);
    static SAVED_PHYSICAL_TOPOLOGY: Mutex<Option<TopologySnapshot>> = Mutex::new(None);
    static CURTAIN_WORKER: OnceLock<Result<isize, &'static str>> = OnceLock::new();
    static NEXT_WORKER_COMMAND_SEQ: AtomicU64 = AtomicU64::new(0);
    static PENDING_WORKER_COMMANDS: Mutex<VecDeque<(u64, CurtainCommand)>> =
        Mutex::new(VecDeque::new());
    static CURTAIN_STATE: Mutex<CurtainState> = Mutex::new(CurtainState {
        cmd_hwnd: 0,
        last_issued_gen: 0,
        applied_gen: 0,
        windows: Vec::new(),
    });

    struct CurtainState {
        cmd_hwnd: isize,
        last_issued_gen: u64,
        applied_gen: u64,
        windows: Vec<isize>,
    }

    #[derive(Clone, Copy)]
    enum CurtainAction {
        Enable { prepare_backup: bool },
        Disable,
        DisableForGeneration,
        Exclude { expires: Instant },
    }

    type CurtainResult = Result<PrivacyCurtainOutcome, &'static str>;

    struct CurtainCommand {
        action: CurtainAction,
        gen: u64,
        reply: Option<mpsc::SyncSender<CurtainResult>>,
    }

    impl RestoreOutcome {
        fn layout_result(&self) -> Result<(bool, bool), &'static str> {
            match self {
                Self::MatchedSnapshot => Ok((true, true)),
                Self::FallbackPhysicalActive => Ok((true, false)),
                Self::Failed => Err("could not restore physical displays"),
            }
        }

        fn completes_backup(&self, snapshot: Option<&TopologySnapshot>) -> bool {
            matches!(self, Self::MatchedSnapshot)
                || (matches!(self, Self::FallbackPhysicalActive)
                    && snapshot.is_some_and(|saved| saved.paths.is_empty()))
        }
    }

    impl ActiveCcd {
        fn add_path(
            &mut self,
            path: DisplayConfigPathInfo,
            gdi_name: &str,
            target_virtual: Option<bool>,
        ) {
            let is_virtual = target_virtual.unwrap_or(false);
            if !gdi_name.is_empty() {
                // A cloned GDI surface still needs a curtain if any attached target is physical.
                self.virtual_by_gdi_name
                    .entry(gdi_name.to_ascii_lowercase())
                    .and_modify(|all_virtual| *all_virtual &= is_virtual)
                    .or_insert(is_virtual);
            }
            if is_virtual {
                self.virtual_paths.push(path);
            } else {
                self.physical_paths.push(path);
            }
        }
    }

    #[derive(Default)]
    struct MonitorEnumeration {
        monitors: Vec<(Rect, String)>,
        info_failed: bool,
    }

    #[repr(C)]
    struct Margins {
        left: i32,
        right: i32,
        top: i32,
        bottom: i32,
    }

    #[repr(C)]
    struct Point {
        x: i32,
        y: i32,
    }

    #[repr(C)]
    struct Msg {
        hwnd: isize,
        message: u32,
        wparam: usize,
        lparam: isize,
        time: u32,
        pt: Point,
    }

    #[repr(C)]
    struct PaintStruct {
        hdc: isize,
        erase: i32,
        paint: Rect,
        restore: i32,
        inc_update: i32,
        reserved: [u8; 32],
    }

    #[repr(C)]
    struct WndClassExW {
        size: u32,
        style: u32,
        wnd_proc: unsafe extern "system" fn(isize, u32, usize, isize) -> isize,
        cls_extra: i32,
        wnd_extra: i32,
        instance: isize,
        icon: isize,
        cursor: isize,
        background: isize,
        menu_name: *const u16,
        class_name: *const u16,
        icon_sm: isize,
    }

    #[repr(C)]
    struct MonitorInfoExW {
        size: u32,
        monitor: Rect,
        work: Rect,
        flags: u32,
        device: [u16; 32],
    }

    #[repr(C)]
    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    struct DisplayConfigDeviceInfoHeader {
        info_type: u32,
        size: u32,
        adapter_id: Luid,
        id: u32,
    }

    #[repr(C)]
    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    struct DisplayConfigSourceDeviceName {
        header: DisplayConfigDeviceInfoHeader,
        view_gdi_device_name: [u16; 32],
    }

    #[repr(C)]
    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    struct DisplayConfigTargetDeviceName {
        header: DisplayConfigDeviceInfoHeader,
        flags: u32,
        output_technology: u32,
        edid_manufacture_id: u16,
        edid_product_code_id: u16,
        connector_instance: u32,
        monitor_friendly_device_name: [u16; 64],
        monitor_device_path: [u16; 128],
    }

    const _: () = {
        use std::mem::size_of;
        assert!(size_of::<DisplayConfigDeviceInfoHeader>() == 20);
        assert!(size_of::<DisplayConfigSourceDeviceName>() == 84);
        assert!(size_of::<DisplayConfigTargetDeviceName>() == 420);
    };

    #[link(name = "dwmapi")]
    extern "system" {
        fn DwmExtendFrameIntoClientArea(hwnd: isize, margins: *const Margins) -> i32;
        fn DwmSetWindowAttribute(hwnd: isize, attr: u32, value: *const c_void, size: u32) -> i32;
    }

    #[link(name = "gdi32")]
    extern "system" {
        fn GetStockObject(index: i32) -> isize;
        fn CreateSolidBrush(color: u32) -> isize;
        fn DeleteObject(obj: isize) -> i32;
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn GetModuleHandleW(module_name: *const u16) -> isize;
        fn GetTickCount64() -> u64;
        fn GetCurrentThreadId() -> u32;
    }

    #[link(name = "wtsapi32")]
    extern "system" {
        fn WTSRegisterSessionNotification(hwnd: isize, flags: u32) -> i32;
        fn WTSUnRegisterSessionNotification(hwnd: isize) -> i32;
    }

    #[link(name = "user32")]
    extern "system" {
        fn UpdateWindow(hwnd: isize) -> i32;
        fn RegisterClassExW(cls: *const WndClassExW) -> u16;
        fn CreateWindowExW(
            ex_style: u32,
            class_name: *const u16,
            window_name: *const u16,
            style: u32,
            x: i32,
            y: i32,
            width: i32,
            height: i32,
            parent: isize,
            menu: isize,
            instance: isize,
            param: *const c_void,
        ) -> isize;
        fn DestroyWindow(hwnd: isize) -> i32;
        fn ShowWindow(hwnd: isize, cmd_show: i32) -> i32;
        fn DefWindowProcW(hwnd: isize, msg: u32, wparam: usize, lparam: isize) -> isize;
        fn GetMessageW(msg: *mut Msg, hwnd: isize, min: u32, max: u32) -> i32;
        fn TranslateMessage(msg: *const Msg) -> i32;
        fn DispatchMessageW(msg: *const Msg) -> isize;
        fn PostMessageW(hwnd: isize, msg: u32, wparam: usize, lparam: isize) -> i32;
        fn SetTimer(hwnd: isize, id: usize, elapse_ms: u32, timer_proc: *const c_void) -> usize;
        fn KillTimer(hwnd: isize, id: usize) -> i32;
        fn InvalidateRect(hwnd: isize, rect: *const Rect, erase: i32) -> i32;
        fn BeginPaint(hwnd: isize, ps: *mut PaintStruct) -> isize;
        fn EndPaint(hwnd: isize, ps: *const PaintStruct) -> i32;
        fn FillRect(hdc: isize, rect: *const Rect, brush: isize) -> i32;
        fn GetClientRect(hwnd: isize, rect: *mut Rect) -> i32;
        fn GetWindowRect(hwnd: isize, rect: *mut Rect) -> i32;
        #[cfg_attr(target_pointer_width = "32", link_name = "GetWindowLongW")]
        fn GetWindowLongPtrW(hwnd: isize, index: i32) -> isize;
        #[cfg_attr(target_pointer_width = "32", link_name = "SetWindowLongW")]
        fn SetWindowLongPtrW(hwnd: isize, index: i32, value: isize) -> isize;
        fn SetLayeredWindowAttributes(hwnd: isize, key: u32, alpha: u8, flags: u32) -> i32;
        fn SetWindowDisplayAffinity(hwnd: isize, affinity: u32) -> i32;
        fn GetWindowDisplayAffinity(hwnd: isize, affinity: *mut u32) -> i32;
        fn EnumDisplayMonitors(
            hdc: isize,
            clip: *const Rect,
            callback: unsafe extern "system" fn(isize, isize, *mut Rect, isize) -> i32,
            data: isize,
        ) -> i32;
        fn GetMonitorInfoW(monitor: isize, info: *mut MonitorInfoExW) -> i32;
        fn GetDisplayConfigBufferSizes(
            flags: u32,
            num_path_array_elements: *mut u32,
            num_mode_info_array_elements: *mut u32,
        ) -> i32;
        fn QueryDisplayConfig(
            flags: u32,
            num_path_array_elements: *mut u32,
            path_array: *mut DisplayConfigPathInfo,
            num_mode_info_array_elements: *mut u32,
            mode_info_array: *mut DisplayConfigModeInfo,
            current_topology_id: *mut u32,
        ) -> i32;
        fn SetDisplayConfig(
            num_path_array_elements: u32,
            path_array: *const DisplayConfigPathInfo,
            num_mode_info_array_elements: u32,
            mode_info_array: *const DisplayConfigModeInfo,
            flags: u32,
        ) -> i32;
        fn DisplayConfigGetDeviceInfo(request_packet: *mut c_void) -> i32;
    }

    fn set_dwm_attribute(hwnd: isize, attribute: u32, value: i32) -> i32 {
        unsafe { DwmSetWindowAttribute(hwnd, attribute, (&value as *const i32).cast(), 4) }
    }

    pub(super) fn apply_effects(window: &WebviewWindow, dark: bool) -> Result<(), String> {
        let hwnd = window
            .hwnd()
            .map_err(|error| format!("获取主窗口句柄失败: {error}"))?
            .0 as isize;
        let margins = Margins {
            left: -1,
            right: -1,
            top: -1,
            bottom: -1,
        };
        let frame_hr = unsafe { DwmExtendFrameIntoClientArea(hwnd, &margins) };
        if frame_hr != 0 {
            return Err(format!("扩展 DWM 玻璃边距失败 (0x{:08X})", frame_hr as u32));
        }
        let dark_hr = set_dwm_attribute(hwnd, 20, i32::from(dark));
        if dark_hr != 0 && set_dwm_attribute(hwnd, 19, i32::from(dark)) != 0 {
            return Err(format!("设置暗色标题栏属性失败 (0x{:08X})", dark_hr as u32));
        }
        let _ = set_dwm_attribute(hwnd, 33, 2);
        let mica_hr = set_dwm_attribute(hwnd, 38, 2);
        if mica_hr != 0 {
            let acrylic_hr = set_dwm_attribute(hwnd, 38, 3);
            if acrylic_hr != 0 {
                return Err(format!(
                    "设置系统毛玻璃/Mica材质失败 (0x{:08X} / 0x{:08X})",
                    mica_hr as u32, acrylic_hr as u32
                ));
            }
        }
        Ok(())
    }

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn device_string(text: &[u16]) -> String {
        let len = text.iter().position(|&unit| unit == 0).unwrap_or(text.len());
        String::from_utf16_lossy(&text[..len])
    }

    fn source_gdi_name(path: &DisplayConfigPathInfo) -> String {
        let mut request = DisplayConfigSourceDeviceName {
            header: DisplayConfigDeviceInfoHeader {
                info_type: DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
                size: std::mem::size_of::<DisplayConfigSourceDeviceName>() as u32,
                adapter_id: path.source_info.adapter_id,
                id: path.source_info.id,
            },
            view_gdi_device_name: [0; 32],
        };
        let rc = unsafe { DisplayConfigGetDeviceInfo(std::ptr::addr_of_mut!(request).cast()) };
        if rc == 0 {
            device_string(&request.view_gdi_device_name)
        } else {
            String::new()
        }
    }

    fn target_device_name(path: &DisplayConfigPathInfo) -> Option<DisplayConfigTargetDeviceName> {
        let mut request: DisplayConfigTargetDeviceName = unsafe { std::mem::zeroed() };
        request.header = DisplayConfigDeviceInfoHeader {
            info_type: DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME,
            size: std::mem::size_of::<DisplayConfigTargetDeviceName>() as u32,
            adapter_id: path.target_info.adapter_id,
            id: path.target_info.id,
        };
        let rc = unsafe { DisplayConfigGetDeviceInfo(std::ptr::addr_of_mut!(request).cast()) };
        (rc == 0).then_some(request)
    }

    fn stable_target_descriptors(
        paths: &[DisplayConfigPathInfo],
        modes: &[DisplayConfigModeInfo],
    ) -> Vec<StableTargetDescriptor> {
        super::ccd::stable_target_descriptors(query_target_descriptors(paths, modes))
    }

    fn query_target_descriptors(
        paths: &[DisplayConfigPathInfo],
        modes: &[DisplayConfigModeInfo],
    ) -> Vec<StableTargetDescriptor> {
        paths
            .iter()
            .zip(source_groups(paths))
            .map(|(path, source_group)| {
                let (
                    manufacture_id,
                    product_code_id,
                    connector_instance,
                    friendly_name,
                    device_path,
                ) = target_device_name(path)
                    .map(|name| {
                        (
                            name.edid_manufacture_id,
                            name.edid_product_code_id,
                            name.connector_instance,
                            device_string(&name.monitor_friendly_device_name),
                            device_string(&name.monitor_device_path),
                        )
                    })
                    .unwrap_or_default();
                let target = &path.target_info;
                StableTargetDescriptor {
                    output_technology: target.output_technology,
                    edid_manufacture_id: manufacture_id,
                    edid_product_code_id: product_code_id,
                    connector_instance,
                    monitor_friendly_device_name: friendly_name,
                    monitor_device_path: device_path,
                    rotation: target.rotation,
                    scaling: target.scaling,
                    refresh_rate: target.refresh_rate,
                    source_geometry: source_mode_geometry(path, modes),
                    source_group,
                }
            })
            .collect()
    }

    fn is_virtual_target(path: &DisplayConfigPathInfo) -> Option<bool> {
        if path.target_info.output_technology == DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INDIRECT_VIRTUAL {
            return Some(true);
        }
        let target = target_device_name(path)?;
        let friendly = device_string(&target.monitor_friendly_device_name);
        let dev_path = device_string(&target.monitor_device_path);
        if target.output_technology == DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INDIRECT_VIRTUAL
            || is_virtual_display_name(&friendly)
            || is_virtual_display_name(&dev_path)
        {
            return Some(true);
        }
        (!friendly.is_empty() || !dev_path.is_empty()).then_some(false)
    }

    fn query_ccd(
        flags: u32,
    ) -> Result<(Vec<DisplayConfigPathInfo>, Vec<DisplayConfigModeInfo>), i32> {
        for _ in 0..3 {
            let (mut path_count, mut mode_count) = (0, 0);
            let rc =
                unsafe { GetDisplayConfigBufferSizes(flags, &mut path_count, &mut mode_count) };
            if rc == ERROR_INSUFFICIENT_BUFFER {
                continue;
            }
            if rc != 0 {
                return Err(rc);
            }

            let mut paths = vec![DisplayConfigPathInfo::default(); path_count.max(1) as usize];
            let mut modes = vec![
                unsafe { std::mem::zeroed::<DisplayConfigModeInfo>() };
                mode_count.max(1) as usize
            ];
            let rc = unsafe {
                QueryDisplayConfig(
                    flags,
                    &mut path_count,
                    paths.as_mut_ptr(),
                    &mut mode_count,
                    modes.as_mut_ptr(),
                    null_mut(),
                )
            };
            if rc == ERROR_INSUFFICIENT_BUFFER {
                continue;
            }
            if rc != 0 {
                return Err(rc);
            }

            paths.truncate(path_count as usize);
            modes.truncate(mode_count as usize);
            return Ok((paths, modes));
        }
        Err(ERROR_INSUFFICIENT_BUFFER)
    }

    fn query_available_ccd() -> Result<(Vec<DisplayConfigPathInfo>, Vec<StableTargetDescriptor>), i32>
    {
        let (paths, modes) = query_ccd(QDC_ALL_PATHS)?;
        // Unidentified candidates must not prevent matching other available targets.
        let descriptors = query_target_descriptors(&paths, &modes);
        Ok((paths, descriptors))
    }

    fn query_active_ccd() -> Result<ActiveCcd, i32> {
        #[cfg(test)]
        if let Some(ccd) = tests::NEXT_ACTIVE_CCD.take() {
            return Ok(ccd);
        }

        let (paths, modes) = query_ccd(QDC_ONLY_ACTIVE_PATHS)?;
        let mut ccd = ActiveCcd {
            modes,
            ..ActiveCcd::default()
        };
        for path in paths
            .into_iter()
            .filter(|path| path.flags & DISPLAYCONFIG_PATH_ACTIVE != 0)
        {
            ccd.add_path(path, &source_gdi_name(&path), is_virtual_target(&path));
        }
        Ok(ccd)
    }

    fn ccd_confirms_physical_exclusion(ccd: &ActiveCcd) -> bool {
        !ccd.virtual_paths.is_empty() && ccd.physical_paths.is_empty()
    }

    fn distinct_physical_sources(ccd: &ActiveCcd) -> usize {
        ccd.physical_paths
            .iter()
            .map(|path| (path.source_info.adapter_id, path.source_info.id))
            .collect::<std::collections::HashSet<_>>()
            .len()
    }

    fn backup_path() -> Option<PathBuf> {
        DISPLAY_RECOVERY_DIR
            .get()
            .map(|dir| dir.join("display_topology_backup.json"))
    }

    fn write_topology_backup(path: &Path, snapshot: &TopologySnapshot) -> io::Result<()> {
        let temporary = path.with_extension("tmp");
        let result = (|| {
            let mut file = fs::File::create(&temporary)?;
            serde_json::to_writer(&mut file, snapshot)?;
            file.flush()?;
            file.sync_all()?;
            drop(file);
            fs::rename(&temporary, path)
        })();
        if result.is_err() {
            let _ = fs::remove_file(&temporary);
        }
        result
    }

    fn save_physical_topology(ccd: &ActiveCcd) -> bool {
        let Some(path) = backup_path() else {
            return false;
        };
        let mut saved = SAVED_PHYSICAL_TOPOLOGY
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if saved.as_ref().is_none_or(|snapshot| snapshot.paths.is_empty()) {
            // A previous fallback may have left the original layout on disk for another attempt.
            *saved = read_topology_backup(&path).filter(|snapshot| !snapshot.paths.is_empty());
        }
        if let Some(snapshot) = saved.as_ref().filter(|snapshot| {
            let retained_fallback = RETAINED_FALLBACK_BACKUP.load(Ordering::Acquire);
            let live_monitors_subset_of_saved = retained_fallback
                && live_monitors_are_saved(
                    snapshot,
                    &ccd.physical_paths,
                    &stable_target_descriptors(&ccd.physical_paths, &ccd.modes),
                );
            should_reuse_existing_backup(
                CAPTURED_IN_CURRENT_SESSION.load(Ordering::Acquire),
                super::is_physical_display_excluded(),
                ccd.physical_paths.len(),
                retained_fallback,
                live_monitors_subset_of_saved,
            )
        }) {
            if !path.is_file() {
                if let Err(error) = write_topology_backup(&path, snapshot) {
                    eprintln!("保存 Windows 显示拓扑失败: {error}");
                    return false;
                }
            }
            CAPTURED_IN_CURRENT_SESSION.store(true, Ordering::Release);
            return true;
        }
        if ccd.physical_paths.is_empty() {
            return false;
        }
        let (paths, modes) = compact_subset_topology(&ccd.physical_paths, &ccd.modes);
        let stable_targets = stable_target_descriptors(&paths, &modes);
        let snapshot = TopologySnapshot {
            paths,
            modes,
            stable_targets,
            exclusion_started: false,
        };
        if let Err(error) = write_topology_backup(&path, &snapshot) {
            eprintln!("保存 Windows 显示拓扑失败: {error}");
            return false;
        }
        *saved = Some(snapshot);
        RETAINED_FALLBACK_BACKUP.store(false, Ordering::Release);
        CAPTURED_IN_CURRENT_SESSION.store(true, Ordering::Release);
        true
    }

    fn prepare_physical_backup(ccd: Option<&ActiveCcd>) {
        let ready = ccd.is_some_and(|ccd| {
            ccd.physical_paths.is_empty() || save_physical_topology(ccd)
        });
        BACKUP_READY.store(ready, Ordering::Release);
    }

    fn mark_exclusion_started_on_disk() -> bool {
        let Some(path) = backup_path() else {
            return false;
        };
        let mut saved = SAVED_PHYSICAL_TOPOLOGY
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let Some(snapshot) = saved.as_mut() else {
            return false;
        };
        let previous = std::mem::replace(&mut snapshot.exclusion_started, true);
        if let Err(error) = write_topology_backup(&path, snapshot) {
            snapshot.exclusion_started = previous;
            eprintln!("更新 Windows 显示拓扑备份失败: {error}");
            return false;
        }
        true
    }

    fn read_topology_backup(path: &Path) -> Option<TopologySnapshot> {
        let result: io::Result<TopologySnapshot> = fs::read(path)
            .and_then(|bytes| serde_json::from_slice(&bytes).map_err(io::Error::from));
        match result {
            Ok(mut snapshot) => {
                if snapshot
                    .stable_targets
                    .iter()
                    .all(|target| target.source_group == 0)
                {
                    // Older backups omitted source groups. Recover them from the saved path IDs.
                    for (target, group) in snapshot
                        .stable_targets
                        .iter_mut()
                        .zip(source_groups(&snapshot.paths))
                    {
                        target.source_group = group;
                    }
                }
                Some(snapshot)
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => {
                eprintln!("读取 Windows 显示拓扑备份失败: {error}");
                None
            }
        }
    }

    fn remove_topology_backup(hwnd: isize, path: &Path) {
        match fs::remove_file(path) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => {
                eprintln!("清理 Windows 显示拓扑备份失败: {error}");
            }
            _ => {
                unsafe { KillTimer(hwnd, RECOVER_TIMER_ID) };
            }
        }
    }

    fn apply_display_config(
        paths: &[DisplayConfigPathInfo],
        modes: &[DisplayConfigModeInfo],
        flags: u32,
    ) -> i32 {
        #[cfg(test)]
        if let Some(result) = tests::mock_set_display_config(flags) {
            return result;
        }
        unsafe {
            SetDisplayConfig(
                paths.len() as u32,
                if paths.is_empty() {
                    null()
                } else {
                    paths.as_ptr()
                },
                modes.len() as u32,
                if modes.is_empty() {
                    null()
                } else {
                    modes.as_ptr()
                },
                flags,
            )
        }
    }

    fn apply_topology(
        paths: &[DisplayConfigPathInfo],
        modes: &[DisplayConfigModeInfo],
        allow_changes: bool,
    ) -> i32 {
        let mut flags = SDC_APPLY | SDC_USE_SUPPLIED_DISPLAY_CONFIG;
        if allow_changes {
            flags |= SDC_ALLOW_CHANGES;
        }
        apply_display_config(paths, modes, flags)
    }

    fn check_restored_topology(
        snapshot: Option<&TopologySnapshot>,
        refresh_rate: RestoreRefreshRate,
    ) -> RestoreOutcome {
        match query_active_ccd() {
            Ok(ccd) => ccd.restored_topology(snapshot, refresh_rate, stable_target_descriptors),
            Err(_) => RestoreOutcome::Failed,
        }
    }

    fn restore_physical_topology(
        snapshot: Option<&TopologySnapshot>,
        boot_recovery: bool,
        allow_generic_fallback: bool,
    ) -> Result<RestoreOutcome, &'static str> {
        match query_active_ccd() {
            Ok(ccd) => {
                if matches!(
                    ccd.restored_topology(snapshot, RestoreRefreshRate::Saved, stable_target_descriptors),
                    RestoreOutcome::MatchedSnapshot
                ) {
                    return Ok(RestoreOutcome::MatchedSnapshot);
                }
                if allow_generic_fallback
                    && boot_recovery
                    && snapshot.is_none_or(|s| s.paths.is_empty())
                    && !ccd.physical_paths.is_empty()
                {
                    return Ok(RestoreOutcome::FallbackPhysicalActive);
                }
            }
            Err(error) if boot_recovery => {
                eprintln!("检测 Windows 显示拓扑失败: {error}");
                return Err("could not detect active display topology");
            }
            Err(_) => {}
        }
        if let Some(s) = snapshot.filter(|s| !s.paths.is_empty()) {
            // While privacy is active, the curtains only precover the saved geometry.
            match snapshot_restore_paths(s, query_available_ccd) {
                SnapshotRestorePaths::Remapped(paths, modes) => {
                    if apply_topology(&paths, &modes, allow_generic_fallback) == 0 {
                        let outcome =
                            check_restored_topology(snapshot, RestoreRefreshRate::Unspecified);
                        if matches!(outcome, RestoreOutcome::MatchedSnapshot)
                            || (allow_generic_fallback
                                && matches!(outcome, RestoreOutcome::FallbackPhysicalActive))
                        {
                            return Ok(outcome);
                        }
                    }
                }
                SnapshotRestorePaths::NoMatch
                    if allow_generic_fallback
                        && boot_recovery
                        && query_active_ccd().is_ok_and(|ccd| {
                            !ccd.physical_paths.is_empty() && ccd.virtual_paths.is_empty()
                        }) =>
                {
                    return Ok(RestoreOutcome::FallbackPhysicalActive);
                }
                SnapshotRestorePaths::Saved
                    if apply_topology(&s.paths, &s.modes, allow_generic_fallback) == 0
                        && matches!(
                            check_restored_topology(snapshot, RestoreRefreshRate::Saved),
                            RestoreOutcome::MatchedSnapshot
                        ) =>
                {
                    return Ok(RestoreOutcome::MatchedSnapshot);
                }
                SnapshotRestorePaths::NoMatch | SnapshotRestorePaths::Saved => {}
            }
        }
        if !allow_generic_fallback {
            return Err("could not restore exact physical topology while privacy is active");
        }
        for topology in [
            SDC_TOPOLOGY_EXTEND,
            SDC_TOPOLOGY_EXTERNAL,
            SDC_TOPOLOGY_INTERNAL,
        ] {
            let rc = apply_display_config(&[], &[], SDC_APPLY | topology);
            if rc == 0 {
                let outcome = check_restored_topology(snapshot, RestoreRefreshRate::Saved);
                if !matches!(outcome, RestoreOutcome::Failed) {
                    return Ok(outcome);
                }
            }
        }
        let outcome = check_restored_topology(snapshot, RestoreRefreshRate::Saved);
        if matches!(outcome, RestoreOutcome::Failed) {
            eprintln!("Windows 显示拓扑恢复后未检测到活动物理显示器");
        }
        Ok(outcome)
    }

    fn restore_backup_topology_if_stranded(hwnd: isize) -> bool {
        unsafe { KillTimer(hwnd, RECOVER_TIMER_ID) };
        let Some(path) = backup_path().filter(|path| path.is_file()) else {
            return false;
        };
        if !allow_background_recovery(
            DESIRED_ENABLED.load(Ordering::Acquire),
            RECOVERY_AUTHORIZED.load(Ordering::Acquire),
        ) {
            return false;
        }
        let snapshot = read_topology_backup(&path);
        let active_physical_paths = query_active_ccd().ok().map(|ccd| ccd.physical_paths.len());
        if should_skip_stranded_restore(snapshot.as_ref(), active_physical_paths) {
            remove_topology_backup(hwnd, &path);
            RETAINED_FALLBACK_BACKUP.store(false, Ordering::Release);
            return false;
        }
        let outcome = restore_physical_topology(snapshot.as_ref(), true, true)
            .unwrap_or(RestoreOutcome::Failed);
        record_restoration(outcome.layout_result().unwrap_or((false, false)));
        if outcome.completes_backup(snapshot.as_ref()) {
            remove_topology_backup(hwnd, &path);
            *SAVED_PHYSICAL_TOPOLOGY.lock().unwrap_or_else(|p| p.into_inner()) = None;
        }
        if !matches!(outcome, RestoreOutcome::Failed) {
            PHYSICAL_EXCLUDED_BY_HOMELOOK.store(false, Ordering::Release);
        }
        let pending = path.is_file();
        RETAINED_FALLBACK_BACKUP.store(pending, Ordering::Release);
        pending && !DESIRED_ENABLED.load(Ordering::Acquire)
    }

    fn recover_on_worker_thread(hwnd: isize) {
        let attempts = RECOVER_ATTEMPTS.fetch_add(1, Ordering::AcqRel) + 1;
        if restore_backup_topology_if_stranded(hwnd) && attempts < MAX_RECOVER_ATTEMPTS {
            unsafe { SetTimer(hwnd, RECOVER_TIMER_ID, RECOVER_INTERVAL_MS, null()) };
        }
    }

    unsafe extern "system" fn enum_monitor_proc(
        monitor: isize,
        _hdc: isize,
        _rect: *mut Rect,
        data: isize,
    ) -> i32 {
        let enumeration = &mut *(data as *mut MonitorEnumeration);
        let mut info: MonitorInfoExW = std::mem::zeroed();
        info.size = std::mem::size_of::<MonitorInfoExW>() as u32;
        if GetMonitorInfoW(monitor, &mut info) == 0 {
            enumeration.info_failed = true;
        } else {
            enumeration
                .monitors
                .push((info.monitor, device_string(&info.device)));
        }
        1
    }

    fn is_virtual_surface(ccd: Option<&ActiveCcd>, gdi_name: &str) -> bool {
        ccd.and_then(|ccd| ccd.virtual_by_gdi_name.get(&gdi_name.to_ascii_lowercase()))
            .copied()
            .unwrap_or(false)
    }

    fn collect_monitors(ccd: Option<&ActiveCcd>) -> Result<Vec<Rect>, &'static str> {
        let mut enumeration = MonitorEnumeration::default();
        let enumerated = unsafe {
            EnumDisplayMonitors(
                0,
                null(),
                enum_monitor_proc,
                (&mut enumeration as *mut MonitorEnumeration) as isize,
            )
        };
        if enumerated == 0 || enumeration.info_failed {
            return Err("could not enumerate physical monitors");
        }
        Ok(enumeration
            .monitors
            .into_iter()
            .filter_map(|(rect, gdi_name)| (!is_virtual_surface(ccd, &gdi_name)).then_some(rect))
            .collect())
    }

    fn destroy_curtain_window(hwnd: isize) {
        unsafe {
            let _ = KillTimer(hwnd, CRT_TIMER_ID);
            let _ = DestroyWindow(hwnd);
        }
    }

    fn destroy_all_curtain_windows() {
        let hwnds = {
            let mut guard = CURTAIN_STATE.lock().unwrap_or_else(|p| p.into_inner());
            std::mem::take(&mut guard.windows)
        };
        for hwnd in hwnds {
            destroy_curtain_window(hwnd);
        }
    }

    fn rgb(r: u8, g: u8, b: u8) -> u32 {
        u32::from(r) | (u32::from(g) << 8) | (u32::from(b) << 16)
    }

    fn paint_crt_frame(hwnd: isize, hdc: isize, width: i32, height: i32) {
        let black = unsafe { GetStockObject(BLACK_BRUSH) };
        let full = Rect {
            left: 0,
            top: 0,
            right: width,
            bottom: height,
        };
        unsafe { FillRect(hdc, &full, black) };

        let start = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as u64;
        if start == 0 || width <= 0 || height <= 0 {
            return;
        }
        let elapsed = unsafe { GetTickCount64() }.saturating_sub(start);
        if elapsed >= CRT_DURATION_MS {
            return;
        }

        let t = (elapsed as f32) / (CRT_DURATION_MS as f32);
        let (bw, bh, intensity) = if t < 0.52 {
            let p = t / 0.52;
            let k = (1.0 - p).powi(2);
            let h = ((height as f32) * k).round().max(4.0) as i32;
            (width, h, 0.92f32)
        } else if t < 0.83 {
            let p = (t - 0.52) / 0.31;
            let k = (1.0 - p).powf(1.8);
            let w = ((width as f32) * k).round().max(12.0) as i32;
            (w, 4, 1.0f32)
        } else {
            let p = (t - 0.83) / 0.17;
            let w = (12.0 * (1.0 - p)).round().max(2.0) as i32;
            (w, 3, (1.0 - p).max(0.0))
        };

        let left = (width - bw) / 2;
        let top = (height - bh) / 2;
        let core = Rect {
            left,
            top,
            right: left + bw,
            bottom: top + bh,
        };
        let r = (220.0 * intensity).round().clamp(0.0, 255.0) as u8;
        let g = (255.0 * intensity).round().clamp(0.0, 255.0) as u8;
        let b = (232.0 * intensity).round().clamp(0.0, 255.0) as u8;
        unsafe {
            let brush = CreateSolidBrush(rgb(r, g, b));
            if brush != 0 {
                FillRect(hdc, &core, brush);
                DeleteObject(brush);
            }
        }
    }

    unsafe extern "system" fn curtain_wnd_proc(
        hwnd: isize,
        msg: u32,
        wparam: usize,
        lparam: isize,
    ) -> isize {
        match msg {
            WM_PAINT => {
                let mut ps: PaintStruct = std::mem::zeroed();
                let hdc = BeginPaint(hwnd, &mut ps);
                let mut client = Rect {
                    left: 0,
                    top: 0,
                    right: 0,
                    bottom: 0,
                };
                let (width, height) = if GetClientRect(hwnd, &mut client) != 0 {
                    (client.right - client.left, client.bottom - client.top)
                } else {
                    (
                        ps.paint.right - ps.paint.left,
                        ps.paint.bottom - ps.paint.top,
                    )
                };
                if hdc != 0 {
                    paint_crt_frame(hwnd, hdc, width, height);
                }
                EndPaint(hwnd, &ps);
                0
            }
            WM_TIMER if wparam == CRT_TIMER_ID => {
                let start = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as u64;
                if start == 0 || GetTickCount64().saturating_sub(start) >= CRT_DURATION_MS {
                    let _ = KillTimer(hwnd, CRT_TIMER_ID);
                }
                let _ = InvalidateRect(hwnd, null(), 0);
                0
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }

    fn create_curtain_window(rect: Rect) -> Result<isize, &'static str> {
        let class_name = wide("HomeLookPrivacyCurtain");
        let title = wide("HomeLookPrivacy");
        let hinstance = unsafe { GetModuleHandleW(null()) };
        let hwnd = unsafe {
            CreateWindowExW(
                CURTAIN_EXSTYLE,
                class_name.as_ptr(),
                title.as_ptr(),
                WS_POPUP,
                rect.left,
                rect.top,
                (rect.right - rect.left).max(1),
                (rect.bottom - rect.top).max(1),
                0,
                0,
                hinstance,
                null(),
            )
        };
        if hwnd == 0 {
            return Err("could not create privacy curtain window");
        }
        let ok = unsafe {
            let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
            let layered_ok = (ex & CURTAIN_EXSTYLE) == CURTAIN_EXSTYLE
                && SetLayeredWindowAttributes(hwnd, 0, 255, LWA_ALPHA) != 0;
            let mut affinity = 0u32;
            let capture_ok = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE) != 0
                && GetWindowDisplayAffinity(hwnd, &mut affinity) != 0
                && affinity == WDA_EXCLUDEFROMCAPTURE;
            layered_ok && capture_ok
        };
        if !ok {
            destroy_curtain_window(hwnd);
            return Err("could not configure capture-excluded click-through privacy curtain");
        }
        Ok(hwnd)
    }

    fn sync_curtain_windows(
        physical: &[Rect],
        start_ms: u64,
        keep_unmatched: bool,
    ) -> Result<(), &'static str> {
        let mut remaining = {
            let mut state = CURTAIN_STATE.lock().unwrap_or_else(|p| p.into_inner());
            std::mem::take(&mut state.windows)
        };
        let mut windows = Vec::with_capacity(physical.len());
        let mut result = Ok(());
        for &rect in physical {
            let existing = remaining.iter().position(|&hwnd| {
                let mut window_rect = Rect::default();
                let found = unsafe { GetWindowRect(hwnd, &mut window_rect) } != 0;
                found && window_rect == rect
            });
            let hwnd = if let Some(index) = existing {
                let hwnd = remaining.swap_remove(index);
                if start_ms == 0 {
                    windows.push(hwnd);
                    continue;
                }
                hwnd
            } else {
                match create_curtain_window(rect) {
                    Ok(hwnd) => hwnd,
                    Err(error) => {
                        result = Err(error);
                        continue;
                    }
                }
            };
            unsafe {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, start_ms as isize);
                ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                if start_ms != 0 {
                    SetTimer(hwnd, CRT_TIMER_ID, 16, null());
                }
                InvalidateRect(hwnd, null(), 0);
                if keep_unmatched {
                    UpdateWindow(hwnd);
                }
            }
            windows.push(hwnd);
        }
        if keep_unmatched || result.is_err() {
            windows.extend(remaining);
        } else {
            for hwnd in remaining {
                destroy_curtain_window(hwnd);
            }
        }
        CURTAIN_STATE
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .windows = windows;
        result
    }

    fn stop_curtain_timers(hwnd: isize) {
        for id in [RESYNC_TIMER_ID, EXCL_TIMER_ID, GUARD_TIMER_ID] {
            unsafe { KillTimer(hwnd, id) };
        }
    }

    fn restore_saved_physical_topology(
        hwnd: isize,
        allow_generic_fallback: bool,
    ) -> Result<(bool, bool), &'static str> {
        #[cfg(test)]
        assert!(
            !tests::FORBID_PHYSICAL_RESTORE.get(),
            "degradation attempted physical restoration"
        );
        #[cfg(test)]
        if let Some(outcome) = tests::NEXT_RESTORE_OUTCOME.take() {
            return outcome.layout_result();
        }

        let saved = SAVED_PHYSICAL_TOPOLOGY
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take();
        let file = backup_path();
        if !needs_topology_restore(
            super::is_physical_display_excluded(),
            RETAINED_FALLBACK_BACKUP.load(Ordering::Acquire),
        ) {
            if let Some(path) = file {
                remove_topology_backup(hwnd, &path);
            }
            return Ok((false, true));
        }

        let snapshot = saved.or_else(|| file.as_deref().and_then(read_topology_backup));
        let outcome = restore_physical_topology(snapshot.as_ref(), false, allow_generic_fallback);
        let complete = outcome
            .as_ref()
            .is_ok_and(|outcome| outcome.completes_backup(snapshot.as_ref()));
        if complete {
            if let Some(path) = file {
                remove_topology_backup(hwnd, &path);
            }
        } else {
            *SAVED_PHYSICAL_TOPOLOGY.lock().unwrap_or_else(|p| p.into_inner()) = snapshot;
        }
        if outcome
            .as_ref()
            .is_ok_and(|outcome| !matches!(outcome, RestoreOutcome::Failed))
        {
            PHYSICAL_EXCLUDED_BY_HOMELOOK.store(false, Ordering::Release);
            RETAINED_FALLBACK_BACKUP.store(!complete, Ordering::Release);
        }
        outcome?.layout_result()
    }

    fn record_restoration((restored, complete): (bool, bool)) {
        LAST_TOPOLOGY_RESTORED.store(restored, Ordering::Release);
        LAST_LAYOUT_COMPLETE.store(complete, Ordering::Release);
    }

    pub(super) fn is_physical_display_excluded() -> bool {
        PHYSICAL_EXCLUDED_BY_HOMELOOK.load(Ordering::Acquire)
    }

    pub(super) fn is_physical_exclusion_verified() -> bool {
        PHYSICAL_EXCLUSION_VERIFIED.load(Ordering::Acquire)
    }

    pub(super) fn curtain_status() -> PrivacyCurtainOutcome {
        let state = CURTAIN_STATE.lock().unwrap_or_else(|p| p.into_inner());
        let curtain_active = is_privacy_curtain_active();
        let curtain_desired = DESIRED_ENABLED.load(Ordering::Acquire);
        PrivacyCurtainOutcome {
            curtain_active,
            curtain_desired,
            privacy_gen: if curtain_active || curtain_desired {
                state.applied_gen
            } else {
                0
            },
            backup_ready: BACKUP_READY.load(Ordering::Acquire),
            topology_restored: LAST_TOPOLOGY_RESTORED.load(Ordering::Acquire),
            layout_complete: LAST_LAYOUT_COMPLETE.load(Ordering::Acquire),
        }
    }

    fn disarm_curtain(hwnd: isize) {
        {
            let mut state = CURTAIN_STATE.lock().unwrap_or_else(|p| p.into_inner());
            super::disarm_curtain_flags(
                &DESIRED_ENABLED,
                &ALLOW_TOPOLOGY_EXCLUDE,
                &BACKUP_READY,
                &RESYNC_FAILURE_STREAK,
            );
            state.applied_gen = 0;
        }
        stop_curtain_timers(hwnd);
    }

    fn disable_curtain(hwnd: isize) -> CurtainResult {
        disarm_curtain(hwnd);
        PHYSICAL_EXCLUSION_VERIFIED.store(false, Ordering::Release);
        PREPARE_TOPOLOGY_BACKUP.store(false, Ordering::Release);
        CAPTURED_IN_CURRENT_SESSION.store(false, Ordering::Release);
        CRT_DEADLINE_MS.store(0, Ordering::Release);
        set_curtain_active(false);
        destroy_all_curtain_windows();
        RECOVERY_AUTHORIZED.store(true, Ordering::Release);
        let restore_result = restore_saved_physical_topology(hwnd, true);
        record_restoration(restore_result.unwrap_or((false, false)));
        if (restore_result.is_err() || !LAST_LAYOUT_COMPLETE.load(Ordering::Acquire))
            && backup_path().as_deref().is_some_and(Path::is_file)
            && !DESIRED_ENABLED.load(Ordering::Acquire)
        {
            RECOVER_ATTEMPTS.store(0, Ordering::Release);
            unsafe {
                KillTimer(hwnd, RECOVER_TIMER_ID);
                SetTimer(hwnd, RECOVER_TIMER_ID, RECOVER_INTERVAL_MS, null());
            }
        }
        Ok(curtain_status())
    }

    fn degrade_unverified_curtain() -> CurtainResult {
        let ccd = query_active_ccd().ok();
        if !ccd.as_ref().is_some_and(ccd_confirms_physical_exclusion) {
            PHYSICAL_EXCLUSION_VERIFIED.store(false, Ordering::Release);
        }
        let live_physical_paths = ccd.as_ref().map(|ccd| ccd.physical_paths.len());
        RESYNC_FAILURE_STREAK.store(0, Ordering::Release);
        if should_preserve_curtain_on_coverage_failure(
            super::is_physical_display_excluded(),
            live_physical_paths,
        ) {
            return Ok(curtain_status());
        }
        set_curtain_active(false);
        Err("persistent physical monitor coverage failure")
    }

    fn exclude_physical_paths(ccd: &mut ActiveCcd, gen: u64) -> bool {
        let now = unsafe { GetTickCount64() };
        if !ALLOW_TOPOLOGY_EXCLUDE.load(Ordering::Acquire)
            || !BACKUP_READY.load(Ordering::Acquire)
            || now < CRT_DEADLINE_MS.load(Ordering::Acquire)
            || now.saturating_sub(LAST_TOPOLOGY_APPLY_MS.load(Ordering::Acquire))
                < TOPOLOGY_APPLY_INTERVAL_MS
            || !DESIRED_ENABLED.load(Ordering::Acquire)
            || ccd.virtual_paths.is_empty()
            || DESIRED_GEN.load(Ordering::Acquire) != gen
        {
            return false;
        }
        // A physical monitor may first appear after the initial virtual-only snapshot.
        if !save_physical_topology(ccd) {
            BACKUP_READY.store(false, Ordering::Release);
            return false;
        }
        let (paths, modes) = compact_subset_topology(&ccd.virtual_paths, &ccd.modes);
        if current_generation() != gen || !DESIRED_ENABLED.load(Ordering::Acquire) {
            return false;
        }
        if !mark_exclusion_started_on_disk() {
            BACKUP_READY.store(false, Ordering::Release);
            return false;
        }
        // A topology apply can start changing the layout before it has been verified.
        PHYSICAL_EXCLUDED_BY_HOMELOOK.store(true, Ordering::Release);
        let rc = apply_topology(&paths, &modes, true);
        if rc != 0 {
            eprintln!("排除 Windows 物理显示路径失败: {rc}");
            return false;
        }
        LAST_TOPOLOGY_APPLY_MS.store(unsafe { GetTickCount64() }, Ordering::Release);
        let readback = query_active_ccd().ok();
        let verified = readback.as_ref().is_some_and(ccd_confirms_physical_exclusion);
        PHYSICAL_EXCLUSION_VERIFIED.store(verified, Ordering::Release);
        if let Some(active) = readback {
            *ccd = active;
        }
        verified
    }

    fn precover_physical_restore() -> Result<(), &'static str> {
        #[cfg(test)]
        if let Some(result) = tests::NEXT_PRECOVER_RESULT.take() {
            return result;
        }
        let mut pre_rects = collect_monitors(query_active_ccd().ok().as_ref()).unwrap_or_default();
        let saved_rects = SAVED_PHYSICAL_TOPOLOGY
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .map(saved_snapshot_rects);
        let saved_rects = saved_rects.or_else(|| {
            backup_path().as_deref().and_then(read_topology_backup).as_ref().map(saved_snapshot_rects)
        });
        for rect in saved_rects.unwrap_or_default() {
            if !pre_rects.contains(&rect) {
                pre_rects.push(rect);
            }
        }
        // Use a completed CRT frame and preserve existing curtains until live verification.
        sync_physical_restore_coverage(&pre_rects, |rects| {
            sync_curtain_windows(rects, CRT_DURATION_MS, true)
        })
    }

    fn prepare_curtain(
        hwnd: isize,
        restore_physical: bool,
        was_protected: bool,
    ) -> Result<(), &'static str> {
        PHYSICAL_EXCLUSION_VERIFIED.store(false, Ordering::Release);
        if restore_physical {
            restore_saved_physical_topology(hwnd, false)?;
        }
        RECOVERY_AUTHORIZED.store(false, Ordering::Release);
        ALLOW_TOPOLOGY_EXCLUDE.store(false, Ordering::Release);
        BACKUP_READY.store(false, Ordering::Release);
        RESYNC_FAILURE_STREAK.store(0, Ordering::Release);
        // Leave the guard running while refreshing an existing curtain.
        for id in [RESYNC_TIMER_ID, EXCL_TIMER_ID, RECOVER_TIMER_ID] {
            unsafe { KillTimer(hwnd, id) };
        }
        CRT_DEADLINE_MS.store(0, Ordering::Release);
        record_restoration((false, true));
        if !was_protected {
            DESIRED_ENABLED.store(true, Ordering::Release);
            if unsafe { SetTimer(hwnd, GUARD_TIMER_ID, GUARD_INTERVAL_MS, null()) } == 0 {
                return Err("could not monitor privacy curtain coverage");
            }
        }
        Ok(())
    }

    fn resync_curtain(hwnd: isize, gen: u64) -> CurtainResult {
        check_curtain_generation(gen)?;
        let mut ccd = query_active_ccd().ok();
        let allow_exclude = ALLOW_TOPOLOGY_EXCLUDE.load(Ordering::Acquire);
        if !ccd.as_ref().is_some_and(ccd_confirms_physical_exclusion) {
            PHYSICAL_EXCLUSION_VERIFIED.store(false, Ordering::Release);
        }
        if (allow_exclude || PREPARE_TOPOLOGY_BACKUP.load(Ordering::Acquire))
            && !BACKUP_READY.load(Ordering::Acquire)
        {
            prepare_physical_backup(ccd.as_ref());
        }
        let exclusion_verified = allow_exclude
            && BACKUP_READY.load(Ordering::Acquire)
            && ccd.as_mut().is_some_and(|ccd| {
                ccd_confirms_physical_exclusion(ccd)
                    || (!ccd.physical_paths.is_empty() && exclude_physical_paths(ccd, gen))
            });
        PHYSICAL_EXCLUSION_VERIFIED.store(exclusion_verified, Ordering::Release);
        let bounds = collect_monitors(ccd.as_ref());
        let coverage = periodic_coverage(
            bounds.as_ref().ok().map(Vec::len),
            ccd.as_ref().map(distinct_physical_sources),
            super::is_physical_display_excluded(),
        );
        let verified = match (coverage, bounds) {
            (PeriodicCoverage::DestroyAll, _) => sync_curtain_windows(&[], 0, false).is_ok(),
            (PeriodicCoverage::Sync, Ok(rects)) => sync_curtain_windows(&rects, 0, false).is_ok(),
            (PeriodicCoverage::MergeAndRetry, Ok(rects)) => {
                let _ = sync_curtain_windows(&rects, 0, true);
                false
            }
            _ => false,
        };
        if verified {
            RESYNC_FAILURE_STREAK.store(0, Ordering::Release);
            if !is_privacy_curtain_active() {
                check_curtain_generation(gen)?;
                set_curtain_active(true);
            }
            return Ok(curtain_status());
        }
        let streak = RESYNC_FAILURE_STREAK.fetch_add(1, Ordering::AcqRel) + 1;
        if should_degrade_after_resync_streak(streak) {
            return degrade_unverified_curtain();
        }
        unsafe { SetTimer(hwnd, RESYNC_TIMER_ID, 200, null()) };
        Ok(curtain_status())
    }

    fn apply_curtain_on_worker_thread(
        hwnd: isize,
        prepare_backup: Option<bool>,
        gen: u64,
    ) -> CurtainResult {
        let Some(prepare_backup) = prepare_backup else {
            return resync_curtain(hwnd, gen);
        };
        let prev_applied_gen = CURTAIN_STATE
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .applied_gen;
        let was_protected = DESIRED_ENABLED.load(Ordering::Acquire) && prev_applied_gen > 0;
        let restore_physical = !prepare_backup && super::is_physical_display_excluded();
        if restore_physical {
            // Cover the saved layout before attempting to restore it.
            if let Err(err) = precover_physical_restore() {
                if prev_applied_gen > 0 && super::is_physical_display_excluded() {
                    let _ = DESIRED_GEN.compare_exchange(
                        gen,
                        prev_applied_gen,
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    );
                }
                return Err(err);
            }
        }
        let on_failure = |error| {
            if should_disable_on_enable_failure(was_protected) {
                if current_generation() == gen {
                    let _ = disable_curtain(hwnd);
                }
            } else {
                let _ = DESIRED_GEN.compare_exchange(
                    gen,
                    prev_applied_gen,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                );
            }
            error
        };
        prepare_curtain(hwnd, restore_physical, was_protected).map_err(on_failure)?;
        let ccd = query_active_ccd().ok();
        PREPARE_TOPOLOGY_BACKUP.store(prepare_backup, Ordering::Release);
        if prepare_backup {
            prepare_physical_backup(ccd.as_ref());
        }
        let physical = collect_monitors(ccd.as_ref()).map_err(on_failure)?;
        if !initial_curtain_coverage_confirmed(ccd.is_some(), physical.len()) {
            return Err(on_failure("could not confirm physical monitor coverage"));
        }
        if ccd.as_ref().is_some_and(|c| physical.len() < distinct_physical_sources(c)) {
            return Err(on_failure("incomplete physical monitor coverage"));
        }
        let start_ms = if !physical.is_empty() {
            unsafe { GetTickCount64().max(1) }
        } else {
            0
        };
        sync_curtain_windows(&physical, start_ms, false).map_err(on_failure)?;
        if start_ms != 0 {
            CRT_DEADLINE_MS.store(
                unsafe { GetTickCount64() } + CRT_DURATION_MS,
                Ordering::Release,
            );
        }
        {
            let mut state = CURTAIN_STATE.lock().unwrap_or_else(|p| p.into_inner());
            if !DESIRED_ENABLED.load(Ordering::Acquire) || current_generation() != gen {
                return Err("privacy curtain update was superseded");
            }
            // Keep armed whenever 0 active physical monitors exist (e.g. others_off, mode switch,
            // closed laptop lid, or headless host) so WM_DISPLAYCHANGE immediately covers any
            // physical monitor that turns back on without disarming privacy state.
            state.applied_gen = gen;
        }
        set_curtain_active(true);
        Ok(curtain_status())
    }

    fn check_curtain_generation(gen: u64) -> Result<(), &'static str> {
        let state = CURTAIN_STATE.lock().unwrap_or_else(|p| p.into_inner());
        validate_curtain_generation(
            gen,
            DESIRED_ENABLED.load(Ordering::Acquire),
            current_generation(),
            state.applied_gen,
        )
    }

    fn exclude_on_worker_thread(hwnd: isize, gen: u64, expires: Instant) -> CurtainResult {
        check_curtain_generation(gen)?;
        if !is_privacy_curtain_active() {
            return Err("privacy curtain generation mismatch");
        }
        if Instant::now() >= expires {
            return Err("privacy curtain exclusion timed out");
        }
        ALLOW_TOPOLOGY_EXCLUDE.store(true, Ordering::Release);
        let deadline = CRT_DEADLINE_MS.load(Ordering::Acquire);
        let now = unsafe { GetTickCount64() };
        if now < deadline {
            let delay = (deadline - now).min(CRT_DURATION_MS) as u32 + 10;
            unsafe { SetTimer(hwnd, EXCL_TIMER_ID, delay, null()) };
        }
        let outcome = resync_curtain(hwnd, gen)?;
        check_curtain_generation(gen)?;
        if super::is_physical_exclusion_verified() {
            Ok(outcome)
        } else {
            Err("physical display exclusion was not verified")
        }
    }

    fn run_command(hwnd: isize, action: CurtainAction, gen: u64) -> CurtainResult {
        match action {
            CurtainAction::Exclude { expires } => exclude_on_worker_thread(hwnd, gen, expires),
            CurtainAction::DisableForGeneration => {
                let applied = CURTAIN_STATE.lock().unwrap_or_else(|p| p.into_inner()).applied_gen;
                if super::can_disable_generation(
                    gen, DESIRED_ENABLED.load(Ordering::Acquire), current_generation(), applied,
                ) {
                    disable_curtain(hwnd)
                } else {
                    Ok(curtain_status())
                }
            }
            _ if current_generation() != gen => Err("privacy curtain update was superseded"),
            CurtainAction::Enable { prepare_backup } => {
                apply_curtain_on_worker_thread(hwnd, Some(prepare_backup), gen)
            }
            CurtainAction::Disable => disable_curtain(hwnd),
        }
    }

    unsafe extern "system" fn cmd_wnd_proc(
        hwnd: isize,
        msg: u32,
        wparam: usize,
        lparam: isize,
    ) -> isize {
        match msg {
            WM_APP_APPLY | WM_APP_EXCLUDE => {
                loop {
                    let pending = PENDING_WORKER_COMMANDS
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .pop_front();
                    let Some((_, cmd)) = pending else { break };
                    let res = run_command(hwnd, cmd.action, cmd.gen);
                    if let Some(reply) = cmd.reply {
                        let _ = reply.send(res);
                    }
                }
                0
            }
            WM_APP_RECOVER => {
                RECOVER_ATTEMPTS.store(0, Ordering::Release);
                recover_on_worker_thread(hwnd);
                0
            }
            WM_WTSSESSION_CHANGE if matches!(wparam, WTS_SESSION_UNLOCK | WTS_CONSOLE_CONNECT) => {
                if allow_background_recovery(
                    DESIRED_ENABLED.load(Ordering::Acquire),
                    RECOVERY_AUTHORIZED.load(Ordering::Acquire),
                ) {
                    RECOVER_ATTEMPTS.store(0, Ordering::Release);
                    recover_on_worker_thread(hwnd);
                }
                0
            }
            WM_TIMER if wparam == RECOVER_TIMER_ID => {
                recover_on_worker_thread(hwnd);
                0
            }
            WM_DISPLAYCHANGE => {
                let desired_enabled = DESIRED_ENABLED.load(Ordering::Acquire);
                if desired_enabled {
                    // Defer CCD work because SetDisplayConfig can itself send WM_DISPLAYCHANGE.
                    SetTimer(hwnd, RESYNC_TIMER_ID, 25, null());
                } else if allow_background_recovery(
                    desired_enabled,
                    RECOVERY_AUTHORIZED.load(Ordering::Acquire),
                ) && (RETAINED_FALLBACK_BACKUP.load(Ordering::Acquire)
                    || backup_path().as_deref().is_some_and(Path::is_file))
                {
                    RECOVER_ATTEMPTS.store(0, Ordering::Release);
                    SetTimer(hwnd, RECOVER_TIMER_ID, 300, null());
                }
                0
            }
            WM_TIMER if matches!(wparam, RESYNC_TIMER_ID | EXCL_TIMER_ID | GUARD_TIMER_ID) => {
                let enabled = DESIRED_ENABLED.load(Ordering::Acquire);
                if wparam != GUARD_TIMER_ID || !enabled {
                    let _ = KillTimer(hwnd, wparam);
                }
                if enabled {
                    let _ = apply_curtain_on_worker_thread(hwnd, None, current_generation());
                }
                0
            }
            WM_DESTROY => {
                WTSUnRegisterSessionNotification(hwnd);
                stop_curtain_timers(hwnd);
                KillTimer(hwnd, RECOVER_TIMER_ID);
                destroy_all_curtain_windows();
                0
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }

    fn worker_hwnd() -> Result<isize, &'static str> {
        *CURTAIN_WORKER.get_or_init(|| {
            let (ready_tx, ready_rx) = mpsc::sync_channel(1);
            std::thread::Builder::new()
                .name("homelook-privacy-curtain".to_string())
                .spawn(move || unsafe {
                    let hinstance = GetModuleHandleW(null());
                    let black = GetStockObject(BLACK_BRUSH);
                    let curtain_class = wide("HomeLookPrivacyCurtain");
                    // Explicitly zero window class style (NO CS_OWNDC) so WS_EX_LAYERED works cleanly.
                    let wc_curtain = WndClassExW {
                        size: std::mem::size_of::<WndClassExW>() as u32,
                        style: 0,
                        wnd_proc: curtain_wnd_proc,
                        cls_extra: 0,
                        wnd_extra: 0,
                        instance: hinstance,
                        icon: 0,
                        cursor: 0,
                        background: black,
                        menu_name: null(),
                        class_name: curtain_class.as_ptr(),
                        icon_sm: 0,
                    };
                    if RegisterClassExW(&wc_curtain) == 0 {
                        let _ =
                            ready_tx.send(Err("could not register privacy curtain window class"));
                        return;
                    }

                    let cmd_class = wide("HomeLookPrivacyCmd");
                    let wc_cmd = WndClassExW {
                        size: std::mem::size_of::<WndClassExW>() as u32,
                        style: 0,
                        wnd_proc: cmd_wnd_proc,
                        cls_extra: 0,
                        wnd_extra: 0,
                        instance: hinstance,
                        icon: 0,
                        cursor: 0,
                        background: 0,
                        menu_name: null(),
                        class_name: cmd_class.as_ptr(),
                        icon_sm: 0,
                    };
                    if RegisterClassExW(&wc_cmd) == 0 {
                        let _ = ready_tx.send(Err("could not register privacy command class"));
                        return;
                    }

                    let title = wide("HomeLookPrivacyCmd");
                    let cmd_hwnd = CreateWindowExW(
                        WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                        cmd_class.as_ptr(),
                        title.as_ptr(),
                        WS_POPUP,
                        0,
                        0,
                        0,
                        0,
                        0,
                        0,
                        hinstance,
                        null(),
                    );
                    if cmd_hwnd == 0 {
                        let _ = ready_tx.send(Err("could not create privacy command window"));
                        return;
                    }
                    let _ = WTSRegisterSessionNotification(cmd_hwnd, NOTIFY_FOR_THIS_SESSION);
                    WORKER_TID.store(GetCurrentThreadId(), Ordering::Release);
                    CURTAIN_STATE
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .cmd_hwnd = cmd_hwnd;
                    let _ = ready_tx.send(Ok(cmd_hwnd));

                    let mut msg: Msg = std::mem::zeroed();
                    while GetMessageW(&mut msg, 0, 0, 0) > 0 {
                        TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                })
                .map_err(|_| "could not start privacy curtain thread")?;

            ready_rx
                .recv()
                .map_err(|_| "privacy curtain thread exited unexpectedly")?
        })
    }

    pub(super) fn bump_curtain_gen() -> u64 {
        let mut state = CURTAIN_STATE.lock().unwrap_or_else(|p| p.into_inner());
        // Keep request generations monotonic across rollbacks and reserve gen + 1 for cleanup.
        state.last_issued_gen += 2;
        DESIRED_GEN.store(state.last_issued_gen, Ordering::Release);
        state.last_issued_gen
    }

    pub(super) fn current_generation() -> u64 {
        DESIRED_GEN.load(Ordering::Acquire)
    }

    fn prior_protected_generation(gen: u64, enabled: bool, applied_gen: u64) -> Option<u64> {
        (enabled && applied_gen > 0 && applied_gen < gen).then_some(applied_gen)
    }

    pub(super) fn cancel_curtain_gen(gen: u64) {
        let clear_gen = {
            let state = CURTAIN_STATE.lock().unwrap_or_else(|p| p.into_inner());
            let prior = prior_protected_generation(
                gen,
                DESIRED_ENABLED.load(Ordering::Acquire),
                state.applied_gen,
            );
            let next_gen = prior.unwrap_or(gen + 1);
            if DESIRED_GEN
                .compare_exchange(gen, next_gen, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
                || prior.is_some()
            {
                return;
            }
            next_gen
        };
        let _ = clear_curtain_for_gen(clear_gen, false);
    }

    pub(super) fn queue_display_recovery() {
        if DESIRED_ENABLED.load(Ordering::Acquire) {
            return;
        }
        CAPTURED_IN_CURRENT_SESSION.store(false, Ordering::Release);
        if !backup_path().is_some_and(|path| path.is_file()) {
            return;
        }
        match worker_hwnd() {
            Ok(hwnd) if unsafe { PostMessageW(hwnd, WM_APP_RECOVER, 0, 0) } != 0 => {}
            _ => eprintln!("无法调度 Windows 显示拓扑恢复"),
        }
    }

    fn post_command(hwnd: isize, command: CurtainCommand) -> Result<(), &'static str> {
        let message = match command.action {
            CurtainAction::Exclude { .. } => WM_APP_EXCLUDE,
            _ => WM_APP_APPLY,
        };
        let seq = NEXT_WORKER_COMMAND_SEQ.fetch_add(1, Ordering::Relaxed);
        // Keep the queue locked until posting succeeds so an earlier wake cannot take this command on failure.
        let mut pending = PENDING_WORKER_COMMANDS
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        pending.push_back((seq, command));
        if unsafe { PostMessageW(hwnd, message, 0, 0) } == 0 {
            pending.retain(|(queued_seq, _)| *queued_seq != seq);
            return Err("could not dispatch privacy curtain command");
        }
        Ok(())
    }

    fn request_command(action: CurtainAction, gen: u64) -> CurtainResult {
        if matches!(action, CurtainAction::Enable { .. } | CurtainAction::Disable)
            && current_generation() != gen
        {
            return Err("privacy curtain update was superseded");
        }
        let hwnd = worker_hwnd()?;
        let (tx, rx) = mpsc::sync_channel(1);
        post_command(
            hwnd,
            CurtainCommand {
                action,
                gen,
                reply: Some(tx),
            },
        )?;
        match rx.recv_timeout(COMMAND_TIMEOUT) {
            Ok(result) => result,
            Err(_) => {
                if matches!(action, CurtainAction::Enable { .. }) {
                    cancel_curtain_gen(gen);
                }
                Err("privacy curtain update timed out")
            }
        }
    }

    pub(super) fn set_curtain(enable: bool, prepare_backup: bool, gen: u64) -> CurtainResult {
        let action = if enable {
            CurtainAction::Enable { prepare_backup }
        } else {
            CurtainAction::Disable
        };
        request_command(action, gen)
    }

    pub(super) fn request_exclusion(gen: u64) -> CurtainResult {
        let expires = Instant::now() + COMMAND_TIMEOUT;
        request_command(CurtainAction::Exclude { expires }, gen)
    }

    pub(super) fn request_guarded_disable(gen: u64) -> CurtainResult {
        request_command(CurtainAction::DisableForGeneration, gen)
    }

    pub(super) fn clear_curtain_sync() {
        if let Err(error) = clear_curtain_for_gen(bump_curtain_gen(), true) {
            eprintln!("清除 Windows 隐私遮罩失败: {error}");
        }
    }

    fn clear_curtain_for_gen(gen: u64, wait_for_restore: bool) -> Result<(), &'static str> {
        let hwnd = {
            let mut state = CURTAIN_STATE.lock().unwrap_or_else(|p| p.into_inner());
            if current_generation() != gen {
                return Err("privacy curtain update was superseded");
            }
            DESIRED_ENABLED.store(false, Ordering::Release);
            state.applied_gen = 0;
            state.cmd_hwnd
        };
        if hwnd == 0 {
            return Ok(());
        }
        if unsafe { GetCurrentThreadId() } == WORKER_TID.load(Ordering::Acquire) {
            return run_command(hwnd, CurtainAction::Disable, gen).map(|_| ());
        }
        let (tx, rx) = mpsc::sync_channel(1);
        let command = CurtainCommand {
            action: CurtainAction::Disable,
            gen,
            reply: wait_for_restore.then_some(tx),
        };
        post_command(hwnd, command)?;
        if wait_for_restore {
            rx.recv_timeout(COMMAND_TIMEOUT)
                .map_err(|error| match error {
                    mpsc::RecvTimeoutError::Timeout => "privacy curtain restore timed out",
                    mpsc::RecvTimeoutError::Disconnected => "privacy curtain restore was interrupted",
                })??;
        }
        Ok(())
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::cell::{Cell, RefCell};

        thread_local! {
            pub(super) static FORBID_PHYSICAL_RESTORE: Cell<bool> = const { Cell::new(false) };
            pub(super) static NEXT_ACTIVE_CCD: Cell<Option<ActiveCcd>> = const { Cell::new(None) };
            pub(super) static NEXT_PRECOVER_RESULT: Cell<Option<Result<(), &'static str>>> = const { Cell::new(None) };
            pub(super) static NEXT_RESTORE_OUTCOME: Cell<Option<RestoreOutcome>> = const { Cell::new(None) };
            static DISPLAY_CONFIG_CALLS: RefCell<Option<Vec<u32>>> = const { RefCell::new(None) };
        }

        pub(super) fn mock_set_display_config(flags: u32) -> Option<i32> {
            DISPLAY_CONFIG_CALLS.with_borrow_mut(|calls| {
                calls.as_mut()?.push(flags);
                if flags == SDC_APPLY | SDC_TOPOLOGY_EXTEND {
                    NEXT_ACTIVE_CCD.set(Some(ActiveCcd {
                        physical_paths: vec![DisplayConfigPathInfo::default(); 2],
                        ..ActiveCcd::default()
                    }));
                    return Some(0);
                }
                Some(87) // ERROR_INVALID_PARAMETER
            })
        }

        fn saved_physical_snapshot() -> TopologySnapshot {
            TopologySnapshot {
                paths: vec![DisplayConfigPathInfo::default()],
                modes: Vec::new(),
                stable_targets: Vec::new(),
                exclusion_started: true,
            }
        }

        #[test]
        fn physical_display_exclusion_query_reflects_the_atomic_state() {
            use super::super::{
                is_physical_display_excluded, is_physical_exclusion_verified, CURTAIN_TEST_LOCK,
            };

            let _guard = CURTAIN_TEST_LOCK.lock().unwrap();
            let previous_excluded = PHYSICAL_EXCLUDED_BY_HOMELOOK.load(Ordering::Acquire);
            let previous_verified = PHYSICAL_EXCLUSION_VERIFIED.load(Ordering::Acquire);
            for excluded in [false, true] {
                for verified in [false, true] {
                    PHYSICAL_EXCLUDED_BY_HOMELOOK.store(excluded, Ordering::Release);
                    PHYSICAL_EXCLUSION_VERIFIED.store(verified, Ordering::Release);
                    assert_eq!(is_physical_display_excluded(), excluded);
                    assert_eq!(is_physical_exclusion_verified(), verified);
                    assert_eq!(
                        needs_topology_restore(is_physical_display_excluded(), false),
                        excluded
                    );
                }
            }
            PHYSICAL_EXCLUDED_BY_HOMELOOK.store(previous_excluded, Ordering::Release);
            PHYSICAL_EXCLUSION_VERIFIED.store(previous_verified, Ordering::Release);
        }

        #[test]
        fn cancel_enable_restores_the_prior_generation_or_disarms_the_first_attempt() {
            let _guard = super::super::CURTAIN_TEST_LOCK.lock().unwrap();
            let prior_gen = 6;
            let (previous_issued, previous_applied) = {
                let mut state = CURTAIN_STATE.lock().unwrap();
                (
                    std::mem::replace(&mut state.last_issued_gen, prior_gen),
                    std::mem::replace(&mut state.applied_gen, prior_gen),
                )
            };
            let previous_gen = DESIRED_GEN.swap(prior_gen, Ordering::AcqRel);
            let previous_enabled = DESIRED_ENABLED.swap(true, Ordering::AcqRel);

            let canceled = bump_curtain_gen();
            cancel_curtain_gen(canceled);
            let rolled_back = current_generation();
            let stayed_enabled = DESIRED_ENABLED.load(Ordering::Acquire);
            let retry = bump_curtain_gen();
            cancel_curtain_gen(canceled);
            let after_stale_cancel = current_generation();

            CURTAIN_STATE.lock().unwrap().applied_gen = 0;
            cancel_curtain_gen(retry);
            let after_first_attempt = current_generation();
            let disarmed = !DESIRED_ENABLED.load(Ordering::Acquire);
            {
                let mut state = CURTAIN_STATE.lock().unwrap();
                state.last_issued_gen = previous_issued;
                state.applied_gen = previous_applied;
            }
            DESIRED_GEN.store(previous_gen, Ordering::Release);
            DESIRED_ENABLED.store(previous_enabled, Ordering::Release);

            assert_eq!(rolled_back, prior_gen);
            assert!(stayed_enabled);
            assert!(retry > canceled);
            assert_eq!(after_stale_cancel, retry);
            assert_eq!(after_first_attempt, retry + 1);
            assert!(disarmed);
            assert!(PENDING_WORKER_COMMANDS.lock().unwrap().is_empty());
        }

        #[test]
        fn disable_reports_curtain_off_when_topology_restoration_fails() {
            use super::super::{CURTAIN_ACTIVE, CURTAIN_TEST_LOCK};

            let _guard = CURTAIN_TEST_LOCK.lock().unwrap();
            let previous = curtain_status();
            let previous_authorized = RECOVERY_AUTHORIZED.swap(false, Ordering::AcqRel);
            let previous_capture = CAPTURED_IN_CURRENT_SESSION.swap(true, Ordering::AcqRel);
            CURTAIN_ACTIVE.store(true, Ordering::Release);
            DESIRED_ENABLED.store(true, Ordering::Release);
            NEXT_RESTORE_OUTCOME.set(Some(RestoreOutcome::Failed));

            let result = disable_curtain(0);
            let still_captured = CAPTURED_IN_CURRENT_SESSION.swap(previous_capture, Ordering::AcqRel);
            CURTAIN_ACTIVE.store(previous.curtain_active, Ordering::Release);
            DESIRED_ENABLED.store(previous.curtain_desired, Ordering::Release);
            RECOVERY_AUTHORIZED.store(previous_authorized, Ordering::Release);
            record_restoration((previous.topology_restored, previous.layout_complete));

            assert!(matches!(
                result,
                Ok(PrivacyCurtainOutcome {
                    curtain_active: false,
                    curtain_desired: false,
                    topology_restored: false,
                    layout_complete: false,
                    ..
                })
            ));
            assert!(!still_captured);
        }

        #[test]
        fn coverage_failure_leaves_excluded_physical_displays_detached() {
            use super::super::{CURTAIN_ACTIVE, CURTAIN_TEST_LOCK};

            let _guard = CURTAIN_TEST_LOCK.lock().unwrap();
            let previous_excluded = PHYSICAL_EXCLUDED_BY_HOMELOOK.swap(true, Ordering::AcqRel);
            let previous_enabled = DESIRED_ENABLED.swap(true, Ordering::AcqRel);
            let previous_active = CURTAIN_ACTIVE.swap(true, Ordering::AcqRel);
            let previous_streak = RESYNC_FAILURE_STREAK.swap(5, Ordering::AcqRel);
            NEXT_ACTIVE_CCD.set(Some(ActiveCcd::default()));
            FORBID_PHYSICAL_RESTORE.set(true);
            let result = degrade_unverified_curtain();
            FORBID_PHYSICAL_RESTORE.set(false);
            let still_excluded =
                PHYSICAL_EXCLUDED_BY_HOMELOOK.swap(previous_excluded, Ordering::AcqRel);
            let still_enabled = DESIRED_ENABLED.swap(previous_enabled, Ordering::AcqRel);
            let still_active = CURTAIN_ACTIVE.swap(previous_active, Ordering::AcqRel);
            let streak = RESYNC_FAILURE_STREAK.swap(previous_streak, Ordering::AcqRel);

            assert!(result.unwrap().curtain_active);
            assert!(still_excluded);
            assert!(still_enabled);
            assert!(still_active);
            assert_eq!(streak, 0);
        }

        #[test]
        fn unverified_physical_coverage_keeps_the_curtain_armed_for_resync() {
            use super::super::{CURTAIN_ACTIVE, CURTAIN_TEST_LOCK};

            let _guard = CURTAIN_TEST_LOCK.lock().unwrap();
            let gen = 7;
            let previous_gen = DESIRED_GEN.swap(gen, Ordering::AcqRel);
            let previous_applied = {
                let mut state = CURTAIN_STATE.lock().unwrap();
                std::mem::replace(&mut state.applied_gen, gen)
            };
            let previous_excluded = PHYSICAL_EXCLUDED_BY_HOMELOOK.swap(false, Ordering::AcqRel);
            let previous_enabled = DESIRED_ENABLED.swap(true, Ordering::AcqRel);
            let previous_recovery = RECOVERY_AUTHORIZED.swap(false, Ordering::AcqRel);
            let previous_active = CURTAIN_ACTIVE.swap(true, Ordering::AcqRel);
            let previous_streak = RESYNC_FAILURE_STREAK.swap(5, Ordering::AcqRel);
            NEXT_ACTIVE_CCD.set(Some(ActiveCcd {
                physical_paths: vec![DisplayConfigPathInfo::default()],
                ..ActiveCcd::default()
            }));
            FORBID_PHYSICAL_RESTORE.set(true);
            let result = degrade_unverified_curtain();
            let status = curtain_status();
            let resync_generation = check_curtain_generation(gen);
            let exclusion = exclude_on_worker_thread(0, gen, Instant::now() + COMMAND_TIMEOUT);
            FORBID_PHYSICAL_RESTORE.set(false);
            let still_enabled = DESIRED_ENABLED.swap(previous_enabled, Ordering::AcqRel);
            let recovery_authorized = RECOVERY_AUTHORIZED.swap(previous_recovery, Ordering::AcqRel);
            let streak = RESYNC_FAILURE_STREAK.swap(previous_streak, Ordering::AcqRel);
            CURTAIN_ACTIVE.store(previous_active, Ordering::Release);
            PHYSICAL_EXCLUDED_BY_HOMELOOK.store(previous_excluded, Ordering::Release);
            DESIRED_GEN.store(previous_gen, Ordering::Release);
            CURTAIN_STATE.lock().unwrap().applied_gen = previous_applied;

            assert_eq!(result, Err("persistent physical monitor coverage failure"));
            assert!(!status.curtain_active);
            assert!(status.curtain_desired);
            assert_eq!(status.privacy_gen, gen);
            assert!(still_enabled);
            assert!(!recovery_authorized);
            assert_eq!(streak, 0);
            assert_eq!(resync_generation, Ok(()));
            assert_eq!(exclusion, Err("privacy curtain generation mismatch"));
        }

        #[test]
        fn precover_failure_preserves_the_excluded_curtain_generation() {
            let _guard = super::super::CURTAIN_TEST_LOCK.lock().unwrap();
            let applied_gen = 7;
            let new_gen = applied_gen + 1;
            let previous_gen = DESIRED_GEN.swap(new_gen, Ordering::AcqRel);
            let previous_applied = {
                let mut state = CURTAIN_STATE.lock().unwrap();
                std::mem::replace(&mut state.applied_gen, applied_gen)
            };
            let previous_excluded = PHYSICAL_EXCLUDED_BY_HOMELOOK.swap(true, Ordering::AcqRel);
            let previous_enabled = DESIRED_ENABLED.swap(true, Ordering::AcqRel);
            let error = "could not precover restored physical displays";
            NEXT_PRECOVER_RESULT.set(Some(Err(error)));

            let result = apply_curtain_on_worker_thread(0, Some(false), new_gen);
            let resync_generation = check_curtain_generation(applied_gen);

            DESIRED_ENABLED.store(previous_enabled, Ordering::Release);
            PHYSICAL_EXCLUDED_BY_HOMELOOK.store(previous_excluded, Ordering::Release);
            CURTAIN_STATE.lock().unwrap().applied_gen = previous_applied;
            DESIRED_GEN.store(previous_gen, Ordering::Release);

            assert_eq!(result, Err(error));
            assert_eq!(resync_generation, Ok(()));
        }

        #[test]
        fn failed_exact_restore_only_tries_extend_when_fallback_is_allowed() {
            let snapshot = saved_physical_snapshot();
            let supplied_config = SDC_APPLY | SDC_USE_SUPPLIED_DISPLAY_CONFIG;
            for (allow_generic_fallback, expected_calls, expected_result) in [
                (
                    false,
                    vec![supplied_config],
                    Err("could not restore exact physical topology while privacy is active"),
                ),
                (
                    true,
                    vec![
                        supplied_config | SDC_ALLOW_CHANGES,
                        SDC_APPLY | SDC_TOPOLOGY_EXTEND,
                    ],
                    Ok((true, false)),
                ),
            ] {
                NEXT_ACTIVE_CCD.set(Some(ActiveCcd::default()));
                DISPLAY_CONFIG_CALLS.replace(Some(Vec::new()));

                let result =
                    restore_physical_topology(Some(&snapshot), false, allow_generic_fallback)
                        .and_then(|outcome| outcome.layout_result());

                assert_eq!(DISPLAY_CONFIG_CALLS.take(), Some(expected_calls));
                assert_eq!(result, expected_result);
            }
        }

        #[test]
        fn failed_curtain_only_transition_keeps_exclusion_and_the_saved_topology() {
            let _guard = super::super::CURTAIN_TEST_LOCK.lock().unwrap();
            let applied_gen = 7;
            let new_gen = applied_gen + 1;
            let previous_gen = DESIRED_GEN.swap(new_gen, Ordering::AcqRel);
            let previous_applied = {
                let mut state = CURTAIN_STATE.lock().unwrap();
                std::mem::replace(&mut state.applied_gen, applied_gen)
            };
            let previous_enabled = DESIRED_ENABLED.swap(true, Ordering::AcqRel);
            let previous_excluded = PHYSICAL_EXCLUDED_BY_HOMELOOK.swap(true, Ordering::AcqRel);
            let snapshot = saved_physical_snapshot();
            let expected_paths = snapshot.paths.clone();
            let previous_snapshot = SAVED_PHYSICAL_TOPOLOGY.lock().unwrap().replace(snapshot);
            NEXT_PRECOVER_RESULT.set(Some(Ok(())));
            NEXT_ACTIVE_CCD.set(Some(ActiveCcd::default()));
            DISPLAY_CONFIG_CALLS.replace(Some(Vec::new()));

            let result = apply_curtain_on_worker_thread(0, Some(false), new_gen);
            let resync_generation = check_curtain_generation(applied_gen);

            let stayed_enabled = DESIRED_ENABLED.swap(previous_enabled, Ordering::AcqRel);
            let stayed_excluded =
                PHYSICAL_EXCLUDED_BY_HOMELOOK.swap(previous_excluded, Ordering::AcqRel);
            let retained_snapshot = std::mem::replace(
                &mut *SAVED_PHYSICAL_TOPOLOGY.lock().unwrap(),
                previous_snapshot,
            );
            CURTAIN_STATE.lock().unwrap().applied_gen = previous_applied;
            DESIRED_GEN.store(previous_gen, Ordering::Release);

            assert_eq!(
                DISPLAY_CONFIG_CALLS.take(),
                Some(vec![SDC_APPLY | SDC_USE_SUPPLIED_DISPLAY_CONFIG])
            );
            assert_eq!(
                result,
                Err("could not restore exact physical topology while privacy is active")
            );
            assert_eq!(resync_generation, Ok(()));
            assert!(stayed_enabled);
            assert!(stayed_excluded);
            assert_eq!(retained_snapshot.unwrap().paths, expected_paths);
        }

        #[test]
        fn exclusion_requires_an_active_curtain_and_a_current_confirmation() {
            let _guard = super::super::CURTAIN_TEST_LOCK.lock().unwrap();
            let gen = current_generation();
            let confirm = CurtainAction::Exclude {
                expires: Instant::now() + COMMAND_TIMEOUT,
            };
            assert_eq!(
                run_command(0, confirm, gen),
                Err("privacy curtain generation mismatch")
            );
            assert_eq!(
                run_command(0, confirm, gen + 1),
                Err("privacy curtain generation mismatch")
            );
            let expired = CurtainAction::Exclude { expires: Instant::now() };
            assert_eq!(
                run_command(0, expired, gen),
                Err("privacy curtain generation mismatch")
            );
            assert!(!ALLOW_TOPOLOGY_EXCLUDE.load(Ordering::Acquire));
        }

        #[test]
        fn exclusion_readback_requires_only_virtual_paths() {
            let mut ccd = ActiveCcd::default();
            assert!(!ccd_confirms_physical_exclusion(&ccd));

            let path = DisplayConfigPathInfo::default();
            ccd.add_path(path, "QSN-CBB", Some(false));
            assert!(!ccd_confirms_physical_exclusion(&ccd));

            ccd.add_path(path, "VDD by MTT", Some(true));
            assert!(!ccd_confirms_physical_exclusion(&ccd));

            ccd.physical_paths.clear();
            assert!(ccd_confirms_physical_exclusion(&ccd));
        }

        #[test]
        fn unknown_target_identity_keeps_virtual_named_surfaces_physical() {
            let gdi_name = "VDD by MTT";
            let mut ccd = ActiveCcd::default();
            assert!(!is_virtual_surface(None, gdi_name));
            assert!(!is_virtual_surface(Some(&ccd), gdi_name));

            let virtual_path = DisplayConfigPathInfo::default();
            ccd.add_path(virtual_path, gdi_name, Some(true));
            assert!(is_virtual_surface(Some(&ccd), gdi_name));

            let mut unknown_path = virtual_path;
            unknown_path.target_info.id = 1;
            ccd.add_path(unknown_path, &gdi_name.to_ascii_uppercase(), None);
            assert_eq!(ccd.physical_paths, vec![unknown_path]);
            assert_eq!(ccd.virtual_paths, vec![virtual_path]);
            assert!(!is_virtual_surface(Some(&ccd), gdi_name));
        assert!(!ccd_confirms_physical_exclusion(&ccd));
        }

        #[test]
        fn counts_physical_sources_even_when_gdi_names_are_missing() {
            let first = DisplayConfigPathInfo::default();
            let mut clone = first;
            clone.target_info.id = 1;
            let mut extended = first;
            extended.source_info.id = 1;
            extended.target_info.id = 2;
            let ccd = ActiveCcd {
                physical_paths: vec![first, clone, extended],
                ..ActiveCcd::default()
            };
            assert_eq!(distinct_physical_sources(&ccd), 2);
        }

        #[test]
        fn partial_restoration_preserves_the_layout_backup() {
            let snapshot = saved_physical_snapshot();
            use RestoreOutcome::{Failed, FallbackPhysicalActive, MatchedSnapshot};
            assert_eq!(MatchedSnapshot.layout_result(), Ok((true, true)));
            assert_eq!(FallbackPhysicalActive.layout_result(), Ok((true, false)));
            assert!(!FallbackPhysicalActive.completes_backup(Some(&snapshot)));
            assert!(Failed.layout_result().is_err());
        }
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use super::{
        close_macos_crt_windows, is_privacy_curtain_active, is_virtual_display_name,
        set_curtain_active, CRT_CURTAIN_INIT_JS, CURTAIN_PREFIX,
    };
    use std::collections::HashMap;
    use std::ffi::{c_char, c_int, c_void, CStr};
    use std::ptr::null_mut;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Mutex, OnceLock};
    use tauri::{AppHandle, Monitor, WebviewUrl, WebviewWindow, WebviewWindowBuilder};

    type Id = *mut c_void;
    type Sel = *mut c_void;
    #[cfg(target_arch = "aarch64")]
    type ObjcBool = bool;
    #[cfg(target_arch = "x86_64")]
    type ObjcBool = i8;

    #[repr(C)]
    struct Rect {
        origin: [f64; 2],
        size: [f64; 2],
    }

    #[derive(Clone, Copy)]
    struct DisplayServicesFns {
        can_change: unsafe extern "C" fn(u32) -> bool,
        get_brightness: unsafe extern "C" fn(u32, *mut f32) -> i32,
        set_brightness: unsafe extern "C" fn(u32, f32) -> i32,
    }

    const RTLD_LAZY: c_int = 1;
    struct BrightnessState {
        active_gen: u64,
        armed: bool,
        saved: HashMap<u32, f32>,
    }

    static DISPLAY_SERVICES: OnceLock<Option<DisplayServicesFns>> = OnceLock::new();
    static RECONFIG_REGISTERED: AtomicBool = AtomicBool::new(false);
    static BRIGHTNESS_STATE: OnceLock<Mutex<BrightnessState>> = OnceLock::new();

    fn brightness_lock() -> &'static Mutex<BrightnessState> {
        BRIGHTNESS_STATE.get_or_init(|| {
            Mutex::new(BrightnessState {
                active_gen: 0,
                armed: false,
                saved: HashMap::new(),
            })
        })
    }

    #[link(name = "AppKit", kind = "framework")]
    extern "C" {}

    #[link(name = "CoreGraphics", kind = "framework")]
    extern "C" {
        fn CGGetActiveDisplayList(
            max_displays: u32,
            active_displays: *mut u32,
            display_count: *mut u32,
        ) -> i32;
        fn CGDisplayRegisterReconfigurationCallback(
            callback: unsafe extern "C" fn(u32, u32, *mut c_void),
            user_info: *mut c_void,
        ) -> i32;
    }

    #[link(name = "objc")]
    extern "C" {
        fn objc_getClass(name: *const c_char) -> Id;
        fn sel_registerName(name: *const c_char) -> Sel;
        fn objc_msgSend();
        #[cfg(target_arch = "x86_64")]
        fn objc_msgSend_stret();
    }

    extern "C" {
        fn dlopen(path: *const c_char, mode: c_int) -> *mut c_void;
        fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
    }

    macro_rules! send {
        ($object:expr, $selector:literal $(, $arg:expr => $ty:ty)* ; $ret:ty) => {{
            let f: unsafe extern "C" fn(Id, Sel $(, $ty)*) -> $ret =
                std::mem::transmute(objc_msgSend as *const c_void);
            f($object, sel_registerName($selector.as_ptr()) $(, $arg)*)
        }};
    }

    unsafe fn string(value: &CStr) -> Id {
        let class = objc_getClass(c"NSString".as_ptr());
        send!(class, c"stringWithUTF8String:", value.as_ptr() => *const c_char; Id)
    }

    unsafe fn rect(object: Id, selector: &CStr) -> Rect {
        #[cfg(target_arch = "aarch64")]
        {
            let f: unsafe extern "C" fn(Id, Sel) -> Rect =
                std::mem::transmute(objc_msgSend as *const c_void);
            f(object, sel_registerName(selector.as_ptr()))
        }
        #[cfg(target_arch = "x86_64")]
        {
            let mut rect = std::mem::MaybeUninit::uninit();
            let f: unsafe extern "C" fn(*mut Rect, Id, Sel) =
                std::mem::transmute(objc_msgSend_stret as *const c_void);
            f(rect.as_mut_ptr(), object, sel_registerName(selector.as_ptr()));
            rect.assume_init()
        }
    }

    fn display_services() -> Option<DisplayServicesFns> {
        *DISPLAY_SERVICES.get_or_init(|| unsafe {
            let handle = dlopen(
                c"/System/Library/PrivateFrameworks/DisplayServices.framework/DisplayServices"
                    .as_ptr(),
                RTLD_LAZY,
            );
            if handle.is_null() {
                return None;
            }
            let can_change = dlsym(handle, c"DisplayServicesCanChangeBrightness".as_ptr());
            let get_brightness = dlsym(handle, c"DisplayServicesGetBrightness".as_ptr());
            let set_brightness = dlsym(handle, c"DisplayServicesSetBrightness".as_ptr());
            if can_change.is_null() || get_brightness.is_null() || set_brightness.is_null() {
                return None;
            }
            Some(DisplayServicesFns {
                can_change: std::mem::transmute(can_change),
                get_brightness: std::mem::transmute(get_brightness),
                set_brightness: std::mem::transmute(set_brightness),
            })
        })
    }

    unsafe fn screen_localized_name(screen: Id) -> Option<String> {
        let selector = sel_registerName(c"localizedName".as_ptr());
        if send!(screen, c"respondsToSelector:", selector => Sel; ObjcBool) == false as ObjcBool {
            return None;
        }
        let name = send!(screen, c"localizedName"; Id);
        if name.is_null() {
            return None;
        }
        let utf8 = send!(name, c"UTF8String"; *const c_char);
        (!utf8.is_null()).then(|| CStr::from_ptr(utf8).to_string_lossy().into_owned())
    }

    unsafe fn screen_display_id(screen: Id) -> Option<u32> {
        let desc = send!(screen, c"deviceDescription"; Id);
        if desc.is_null() {
            return None;
        }
        let key = string(c"NSScreenNumber");
        let num = send!(desc, c"objectForKey:", key => Id; Id);
        if num.is_null() {
            return None;
        }
        Some(send!(num, c"unsignedIntValue"; u32))
    }

    fn active_physical_display_ids() -> Vec<u32> {
        let mut ids = [0u32; 32];
        let mut count = 0u32;
        if unsafe { CGGetActiveDisplayList(32, ids.as_mut_ptr(), &mut count) } != 0 || count == 0 {
            return Vec::new();
        }
        let mut virtual_ids = Vec::new();
        unsafe {
            let class = objc_getClass(c"NSScreen".as_ptr());
            let screens = send!(class, c"screens"; Id);
            let total = send!(screens, c"count"; usize);
            for index in 0..total {
                let screen = send!(screens, c"objectAtIndex:", index => usize; Id);
                if let (Some(id), Some(name)) =
                    (screen_display_id(screen), screen_localized_name(screen))
                {
                    if is_virtual_display_name(&name) {
                        virtual_ids.push(id);
                    }
                }
            }
        }
        ids[..count as usize]
            .iter()
            .copied()
            .filter(|id| !virtual_ids.contains(id))
            .collect()
    }

    fn has_active_virtual_display() -> bool {
        unsafe {
            let class = objc_getClass(c"NSScreen".as_ptr());
            let screens = send!(class, c"screens"; Id);
            let total = send!(screens, c"count"; usize);
            (0..total).any(|index| {
                let screen = send!(screens, c"objectAtIndex:", index => usize; Id);
                screen_localized_name(screen)
                    .is_some_and(|name| is_virtual_display_name(&name))
            })
        }
    }

    unsafe fn native_screen(monitor: &Monitor) -> Option<Id> {
        let class = objc_getClass(c"NSScreen".as_ptr());
        let screens = send!(class, c"screens"; Id);
        let primary = send!(screens, c"firstObject"; Id);
        if primary.is_null() {
            return None;
        }
        let primary_height = rect(primary, c"frame").size[1];
        let scale = monitor.scale_factor();
        let x = f64::from(monitor.position().x) / scale;
        let y = f64::from(monitor.position().y) / scale;
        let count = send!(screens, c"count"; usize);
        (0..count)
            .map(|index| send!(screens, c"objectAtIndex:", index => usize; Id))
            .find(|&screen| {
                let frame = rect(screen, c"frame");
                let top = primary_height - frame.origin[1] - frame.size[1];
                (frame.origin[0] - x).abs() < 1.0 && (top - y).abs() < 1.0
            })
    }

    fn is_virtual_monitor(monitor: &Monitor) -> bool {
        unsafe {
            native_screen(monitor)
                .and_then(|screen| screen_localized_name(screen))
                .is_some_and(|name| is_virtual_display_name(&name))
        }
    }

    unsafe fn has_backdrop(content: Id, tag: Id) -> bool {
        let subviews = send!(content, c"subviews"; Id);
        let count = send!(subviews, c"count"; usize);
        (0..count).any(|index| {
            let view = send!(subviews, c"objectAtIndex:", index => usize; Id);
            let identifier = send!(view, c"identifier"; Id);
            !identifier.is_null()
                && send!(identifier, c"isEqualToString:", tag => Id; ObjcBool) != false as ObjcBool
        })
    }

    pub(super) fn apply_effects(window: &WebviewWindow, dark: bool) -> Result<(), String> {
        let ns_window = window
            .ns_window()
            .map_err(|error| format!("获取 macOS 窗口失败: {error}"))?;
        if ns_window.is_null() {
            return Err("获取 macOS 窗口失败".to_string());
        }
        unsafe {
            send!(ns_window, c"setTitlebarAppearsTransparent:", true as ObjcBool => ObjcBool; ());
            send!(ns_window, c"setTitleVisibility:", 1 => isize; ());
            let style = send!(ns_window, c"styleMask"; usize);
            send!(ns_window, c"setStyleMask:", style | (1 << 15) => usize; ());
            send!(ns_window, c"setOpaque:", false as ObjcBool => ObjcBool; ());
            let color_class = objc_getClass(c"NSColor".as_ptr());
            let clear = send!(color_class, c"clearColor"; Id);
            send!(ns_window, c"setBackgroundColor:", clear => Id; ());

            let appearance_class = objc_getClass(c"NSAppearance".as_ptr());
            let name = string(if dark {
                c"NSAppearanceNameDarkAqua"
            } else {
                c"NSAppearanceNameAqua"
            });
            let appearance = send!(appearance_class, c"appearanceNamed:", name => Id; Id);
            send!(ns_window, c"setAppearance:", appearance => Id; ());

            let content = send!(ns_window, c"contentView"; Id);
            if content.is_null() {
                return Err("macOS 窗口缺少 contentView".to_string());
            }
            let tag = string(c"homelook-backdrop");
            if has_backdrop(content, tag) {
                return Ok(());
            }
            let glass = objc_getClass(c"NSGlassEffectView".as_ptr());
            let class = if glass.is_null() {
                objc_getClass(c"NSVisualEffectView".as_ptr())
            } else {
                glass
            };
            let allocated = send!(class, c"alloc"; Id);
            let frame = rect(content, c"bounds");
            let backdrop = send!(allocated, c"initWithFrame:", frame => Rect; Id);
            if backdrop.is_null() {
                return Err("创建 macOS 玻璃背景视图失败".to_string());
            }
            if glass.is_null() {
                send!(backdrop, c"setMaterial:", 21 => isize; ());
                send!(backdrop, c"setBlendingMode:", 0 => isize; ());
                send!(backdrop, c"setState:", 1 => isize; ());
            } else {
                let corner = sel_registerName(c"setCornerRadius:".as_ptr());
                if send!(backdrop, c"respondsToSelector:", corner => Sel; ObjcBool)
                    != false as ObjcBool
                {
                    send!(backdrop, c"setCornerRadius:", 16.0 => f64; ());
                }
            }
            let _ = window.set_effects(None);
            send!(backdrop, c"setIdentifier:", tag => Id; ());
            send!(backdrop, c"setAutoresizingMask:", 18 => usize; ());
            send!(content, c"addSubview:positioned:relativeTo:", backdrop => Id, -1 => isize, null_mut() => Id; ());
            send!(backdrop, c"release"; ());
        }
        Ok(())
    }

    pub(super) fn begin_generation(_hint: u64) -> u64 {
        let mut guard = brightness_lock().lock().unwrap_or_else(|p| p.into_inner());
        guard.active_gen = guard.active_gen.saturating_add(1);
        guard.armed = true;
        guard.active_gen
    }

    pub(super) fn current_generation() -> u64 {
        brightness_lock()
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .active_gen
    }

    pub(super) fn is_armed_generation(gen: u64) -> bool {
        let guard = brightness_lock().lock().unwrap_or_else(|p| p.into_inner());
        guard.armed && guard.active_gen == gen
    }

    pub(super) fn activate_generation(gen: u64) -> Result<(), &'static str> {
        let guard = brightness_lock().lock().unwrap_or_else(|p| p.into_inner());
        if !guard.armed || guard.active_gen != gen {
            return Err("privacy curtain update was superseded");
        }
        set_curtain_active(true);
        Ok(())
    }

    pub(super) fn disarm_for_generation(gen: u64) -> bool {
        let mut guard = brightness_lock().lock().unwrap_or_else(|p| p.into_inner());
        if !super::can_disable_generation(gen, guard.armed, guard.active_gen, guard.active_gen) {
            return false;
        }
        disarm_locked(&mut guard);
        set_curtain_active(false);
        true
    }

    fn restore_locked(state: &mut BrightnessState) {
        if let Some(ds) = display_services() {
            for (id, level) in state.saved.drain() {
                unsafe {
                    let _ = (ds.set_brightness)(id, level);
                }
            }
        } else {
            state.saved.clear();
        }
    }

    pub(super) fn cancel_if_generation(gen: u64) -> bool {
        let mut guard = brightness_lock().lock().unwrap_or_else(|p| p.into_inner());
        if guard.active_gen == gen {
            disarm_locked(&mut guard);
            true
        } else {
            false
        }
    }

    unsafe extern "C" fn display_reconfig_cb(_display: u32, flags: u32, _user: *mut c_void) {
        // kCGDisplayBeginConfigurationFlag == 1; react only after reconfiguration finishes.
        if (flags & 1) != 0 {
            return;
        }
        let Some(ds) = display_services() else {
            cancel_and_restore_sync();
            set_curtain_active(false);
            return;
        };
        let mut guard = brightness_lock().lock().unwrap_or_else(|p| p.into_inner());
        if !guard.armed || !is_privacy_curtain_active() {
            return;
        }
        let ids = active_physical_display_ids();
        if ids.is_empty() {
            return;
        }
        if ids.iter().any(|&id| !(ds.can_change)(id)) {
            guard.armed = false;
            guard.active_gen = guard.active_gen.saturating_add(1);
            restore_locked(&mut guard);
            set_curtain_active(false);
            return;
        }
        for id in ids {
            if !guard.saved.contains_key(&id) {
                let mut prev = 0.0f32;
                if (ds.get_brightness)(id, &mut prev) != 0 {
                    guard.armed = false;
                    guard.active_gen = guard.active_gen.saturating_add(1);
                    restore_locked(&mut guard);
                    set_curtain_active(false);
                    return;
                }
                guard.saved.insert(id, prev);
            }
            if (ds.set_brightness)(id, 0.0) != 0 {
                guard.armed = false;
                guard.active_gen = guard.active_gen.saturating_add(1);
                restore_locked(&mut guard);
                set_curtain_active(false);
                return;
            }
        }
    }

    fn ensure_reconfig_registered() {
        if !RECONFIG_REGISTERED.swap(true, Ordering::AcqRel) {
            unsafe {
                let _ = CGDisplayRegisterReconfigurationCallback(display_reconfig_cb, null_mut());
            }
        }
    }

    pub(super) fn prepare_and_show_crt(app: &AppHandle, gen: u64) -> Result<Vec<u32>, &'static str> {
        let Some(ds) = display_services() else {
            return Err("DisplayServices framework is unavailable on this macOS build");
        };
        ensure_reconfig_registered();
        let display_ids = active_physical_display_ids();
        if display_ids.is_empty() {
            if has_active_virtual_display() {
                close_macos_crt_windows(app);
                return Ok(Vec::new());
            }
            return Err("no physical monitors for the privacy curtain");
        }
        {
            let mut guard = brightness_lock().lock().unwrap_or_else(|p| p.into_inner());
            if !guard.armed || guard.active_gen != gen {
                return Err("privacy curtain update was superseded");
            }
            for &id in &display_ids {
                if unsafe { !(ds.can_change)(id) } {
                    return Err("macOS display does not support hardware backlight blackout");
                }
            }
            for &id in &display_ids {
                if !guard.saved.contains_key(&id) {
                    let mut level = 0.0f32;
                    if unsafe { (ds.get_brightness)(id, &mut level) } != 0 {
                        return Err("could not read macOS display brightness");
                    }
                    guard.saved.insert(id, level);
                }
            }
        }

        close_macos_crt_windows(app);
        if let Ok(monitors) = app.available_monitors() {
            let physical: Vec<_> = monitors
                .into_iter()
                .filter(|monitor| {
                    !monitor.name().is_some_and(|n| is_virtual_display_name(n))
                        && !is_virtual_monitor(monitor)
                })
                .collect();
            for (index, monitor) in physical.into_iter().enumerate() {
                let position = monitor.position();
                let size = monitor.size();
                let scale = monitor.scale_factor();
                let Ok(window) = WebviewWindowBuilder::new(
                    app,
                    format!("{CURTAIN_PREFIX}{gen}-{index}"),
                    WebviewUrl::External("about:blank".parse().unwrap()),
                )
                .decorations(false)
                .transparent(false)
                .shadow(false)
                .always_on_top(true)
                .skip_taskbar(true)
                .focused(false)
                .focusable(false)
                .resizable(false)
                .visible(false)
                .position(f64::from(position.x) / scale, f64::from(position.y) / scale)
                .inner_size(f64::from(size.width) / scale, f64::from(size.height) / scale)
                .initialization_script(CRT_CURTAIN_INIT_JS)
                .build() else {
                    continue;
                };
                if let Ok(ns_window) = window.ns_window() {
                    if !ns_window.is_null() {
                        unsafe {
                            if let Some(screen) = native_screen(&monitor) {
                                let frame = rect(screen, c"frame");
                                send!(ns_window, c"setFrame:display:", frame => Rect, false as ObjcBool => ObjcBool; ());
                            }
                            send!(ns_window, c"setSharingType:", 0 => usize; ());
                            send!(ns_window, c"setIgnoresMouseEvents:", true as ObjcBool => ObjcBool; ());
                            send!(ns_window, c"setLevel:", 1000 => isize; ());
                            send!(ns_window, c"setCollectionBehavior:", (1 << 0) | (1 << 4) | (1 << 8) => usize; ());
                            let color_class = objc_getClass(c"NSColor".as_ptr());
                            let black = send!(color_class, c"blackColor"; Id);
                            send!(ns_window, c"setBackgroundColor:", black => Id; ());
                        }
                    }
                }
                let _ = window.show();
            }
        }
        Ok(display_ids)
    }

    pub(super) fn apply_hardware_blackout(display_ids: &[u32], gen: u64) -> Result<(), &'static str> {
        let Some(ds) = display_services() else {
            return Err("DisplayServices framework is unavailable");
        };
        let current = active_physical_display_ids();
        if current.is_empty() {
            if has_active_virtual_display() {
                return Ok(());
            }
            return Err("no physical monitors for the privacy curtain");
        }
        let mut guard = brightness_lock().lock().unwrap_or_else(|p| p.into_inner());
        if !guard.armed || guard.active_gen != gen {
            return Err("privacy curtain update was superseded");
        }
        for &id in &current {
            if unsafe { !(ds.can_change)(id) } {
                return Err("macOS display does not support hardware backlight blackout");
            }
            if !display_ids.contains(&id) && !guard.saved.contains_key(&id) {
                let mut level = 0.0f32;
                if unsafe { (ds.get_brightness)(id, &mut level) } != 0 {
                    return Err("could not read macOS display brightness");
                }
                guard.saved.insert(id, level);
            }
            if unsafe { (ds.set_brightness)(id, 0.0) } != 0 {
                return Err("could not set macOS display backlight brightness to zero");
            }
        }
        Ok(())
    }

    pub(super) fn cancel_and_restore_sync() {
        let mut guard = brightness_lock().lock().unwrap_or_else(|p| p.into_inner());
        disarm_locked(&mut guard);
    }

    fn disarm_locked(state: &mut BrightnessState) {
        state.armed = false;
        state.active_gen = state.active_gen.saturating_add(1);
        restore_locked(state);
    }
}
