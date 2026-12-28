use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;
use tauri::AppHandle;
#[cfg(any(windows, target_os = "macos"))]
use tauri::Manager;
#[cfg(any(windows, target_os = "macos"))]
use tokio::sync::oneshot;
use tokio::sync::watch;

static APP_HANDLE: OnceLock<AppHandle> = OnceLock::new();
static APP_DATA_DIR: OnceLock<PathBuf> = OnceLock::new();
static CURTAIN_ACTIVE: AtomicBool = AtomicBool::new(false);
static PHYSICAL_EXCLUDED: AtomicBool = AtomicBool::new(false);
static PHYSICAL_EXCLUSION_VERIFIED: AtomicBool = AtomicBool::new(false);
static CURTAIN_CHANGES: OnceLock<watch::Sender<bool>> = OnceLock::new();
static PHYSICAL_EXCLUSION_DRIFT: OnceLock<watch::Sender<u64>> = OnceLock::new();
const BRIGHTNESS_BACKUP_FILE: &str = "brightness_backup.json";

#[cfg(any(windows, target_os = "macos"))]
fn brightness_backup_path() -> Option<PathBuf> {
    APP_DATA_DIR.get().map(|dir| dir.join(BRIGHTNESS_BACKUP_FILE))
}

pub fn init_display_recovery(app_data_dir: &Path) {
    let _ = APP_DATA_DIR.set(app_data_dir.to_path_buf());
    let _ = std::fs::remove_file(app_data_dir.join("display_topology_backup.json"));
    #[cfg(any(windows, target_os = "macos"))]
    {
        let backup_path = app_data_dir.join(BRIGHTNESS_BACKUP_FILE);
        if backup_path.is_file() {
            platform::recover_brightness_from_disk(&backup_path);
        }
    }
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

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UnlockOutcome {
    Unlocked,
    WrongPassword,
    Failed(String),
}

pub fn is_screen_locked() -> bool {
    #[cfg(target_os = "macos")]
    {
        platform::lockscreen::is_screen_locked()
    }
    #[cfg(not(target_os = "macos"))]
    {
        false
    }
}

pub fn unlock_macos_screen(password: &str, target_user: Option<&str>) -> UnlockOutcome {
    #[cfg(target_os = "macos")]
    {
        platform::lockscreen::unlock_screen(password, target_user)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (password, target_user);
        UnlockOutcome::Failed("仅支持 macOS 锁屏解锁".to_string())
    }
}

pub fn is_privacy_curtain_active() -> bool {
    CURTAIN_ACTIVE.load(Ordering::Acquire)
}

pub fn is_physical_display_excluded() -> bool {
    PHYSICAL_EXCLUDED.load(Ordering::Acquire)
}

pub fn is_physical_exclusion_verified() -> bool {
    PHYSICAL_EXCLUSION_VERIFIED.load(Ordering::Acquire)
}

pub(crate) fn set_physical_exclusion_state(excluded: bool, verified: bool) {
    PHYSICAL_EXCLUDED.store(excluded, Ordering::Release);
    PHYSICAL_EXCLUSION_VERIFIED.store(excluded && verified, Ordering::Release);
    #[cfg(windows)]
    if excluded && verified {
        platform::ensure_display_watcher_started();
    }
}

#[allow(dead_code)]
fn physical_exclusion_drift() -> &'static watch::Sender<u64> {
    PHYSICAL_EXCLUSION_DRIFT.get_or_init(|| watch::channel(0).0)
}

#[allow(dead_code)]
pub(crate) fn subscribe_physical_exclusion_drift() -> watch::Receiver<u64> {
    physical_exclusion_drift().subscribe()
}

#[cfg(windows)]
#[allow(dead_code)]
pub(crate) fn notify_physical_exclusion_drift() {
    let tx = physical_exclusion_drift();
    let next = tx.borrow().wrapping_add(1);
    tx.send_replace(next);
}

const DPI_SCALE_STEPS: [u32; 12] = [100, 125, 150, 175, 200, 225, 250, 300, 350, 400, 450, 500];

pub(crate) fn compute_dpi_scale_rel(target_percent: u32, min_rel: i32, max_rel: i32) -> (i32, u32) {
    let min_rel = min_rel.min(0);
    let max_rel = max_rel.max(min_rel);
    let recommended_idx = (-min_rel) as usize;
    if target_percent == 0 {
        let clamped_rel = 0_i32.clamp(min_rel, max_rel);
        let applied_idx = (clamped_rel - min_rel).clamp(0, (DPI_SCALE_STEPS.len() - 1) as i32) as usize;
        return (clamped_rel, DPI_SCALE_STEPS[applied_idx]);
    }
    let target_idx = DPI_SCALE_STEPS
        .iter()
        .enumerate()
        .min_by_key(|(_, step)| step.abs_diff(target_percent))
        .map(|(idx, _)| idx)
        .unwrap_or(recommended_idx.min(DPI_SCALE_STEPS.len() - 1));
    let desired_rel = (target_idx as i32 + min_rel).clamp(min_rel, max_rel);
    let applied_idx = (desired_rel - min_rel).clamp(0, (DPI_SCALE_STEPS.len() - 1) as i32) as usize;
    (desired_rel, DPI_SCALE_STEPS[applied_idx])
}

#[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MacVirtualDisplayLayout {
    pub base_width: u32,
    pub base_height: u32,
    pub refresh_hz: u32,
    pub scale_percent: u32,
    pub logical_width: u32,
    pub logical_height: u32,
    pub pixel_width: u32,
    pub pixel_height: u32,
}

#[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
pub fn compute_macos_hidpi_layout(
    base_width: u32,
    base_height: u32,
    refresh_hz: u32,
    scale_percent: u32,
) -> MacVirtualDisplayLayout {
    let base_w = base_width.clamp(640, 4096) & !1;
    let base_h = base_height.clamp(480, 2560) & !1;
    // macOS displays & CGVirtualDisplay max out at 120 Hz (ProMotion); never create 240 Hz modes.
    let hz = refresh_hz.clamp(30, 120);
    let effective_scale = if scale_percent == 0 {
        if base_w >= 3200 {
            200
        } else if base_w >= 2400 {
            150
        } else {
            100
        }
    } else {
        crate::protocol::sanitize_remote_dpi_scale(scale_percent).clamp(100, 300)
    };
    // Apple Silicon CGVirtualDisplay HiDPI 2x safe ceiling: 3072x1728 logical -> 6144x3456 px.
    let max_logical_w = 3072u32;
    let max_logical_h = 1728u32;
    let mut lw = ((base_w as f64 * 100.0) / effective_scale as f64).round() as u32;
    let mut lh = ((base_h as f64 * 100.0) / effective_scale as f64).round() as u32;
    if lw > max_logical_w || lh > max_logical_h {
        let ratio = (max_logical_w as f64 / lw.max(1) as f64)
            .min(max_logical_h as f64 / lh.max(1) as f64);
        lw = ((lw as f64 * ratio).round() as u32).max(640);
        lh = ((lh as f64 * ratio).round() as u32).max(480);
    }
    lw = ((lw.clamp(640, max_logical_w)) + 1) & !1;
    if lw > max_logical_w {
        lw = max_logical_w & !1;
    }
    lh = ((lh.clamp(480, max_logical_h)) + 1) & !1;
    if lh > max_logical_h {
        lh = max_logical_h & !1;
    }
    MacVirtualDisplayLayout {
        base_width: base_w,
        base_height: base_h,
        refresh_hz: hz,
        scale_percent: effective_scale,
        logical_width: lw,
        logical_height: lh,
        pixel_width: lw * 2,
        pixel_height: lh * 2,
    }
}

pub fn is_macos_vdd_supported() -> bool {
    cfg!(target_os = "macos")
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn macos_vdd_enter(
    width: u32,
    height: u32,
    refresh_hz: u32,
    scale_percent: u32,
) -> Result<MacVirtualDisplayLayout, String> {
    #[cfg(target_os = "macos")]
    {
        platform::vdisplay::enter(width, height, refresh_hz, scale_percent)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (width, height, refresh_hz, scale_percent);
        Err("仅 macOS 支持 CGVirtualDisplay HiDPI 虚拟屏".to_string())
    }
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn macos_vdd_exit() {
    #[cfg(target_os = "macos")]
    platform::vdisplay::destroy();
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn macos_vdd_is_active() -> bool {
    #[cfg(target_os = "macos")]
    {
        platform::vdisplay::is_active()
    }
    #[cfg(not(target_os = "macos"))]
    {
        false
    }
}

pub fn set_remote_dpi_scale(percent: u32) -> Result<u32, String> {
    #[cfg(windows)]
    {
        platform::set_remote_dpi_scale(percent)
    }
    #[cfg(target_os = "macos")]
    {
        platform::vdisplay::set_dpi_scale(percent)
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        if percent == 0 {
            return Ok(0);
        }
        Err("当前系统暂不支持远程系统 DPI 缩放".to_string())
    }
}

pub fn restore_remote_dpi_scales() {
    #[cfg(windows)]
    platform::restore_remote_dpi_scales();
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct HardwareDecoderSupport {
    pub av1: Option<bool>,
    pub hevc: Option<bool>,
    pub h264: Option<bool>,
}

pub fn probe_hardware_decoders() -> HardwareDecoderSupport {
    #[cfg(target_os = "macos")]
    {
        platform::probe_hardware_decoders()
    }
    #[cfg(not(target_os = "macos"))]
    {
        HardwareDecoderSupport::default()
    }
}

pub fn prepare_virtual_workspace() -> Result<usize, String> {
    #[cfg(windows)]
    {
        platform::prepare_virtual_workspace()
    }
    #[cfg(not(windows))]
    {
        Ok(0)
    }
}

pub fn set_virtual_workspace_guard(lease_id: Option<String>) {
    #[cfg(windows)]
    platform::set_virtual_workspace_guard(lease_id);
    #[cfg(not(windows))]
    let _ = lease_id;
}

pub fn pulse_display_keep_awake() {
    #[cfg(windows)]
    platform::pulse_display_keep_awake();
}

pub fn set_window_opacity(app: &AppHandle, window: &tauri::WebviewWindow, alpha: f64) -> Result<(), String> {
    let clamped = alpha.clamp(0.35, 1.0);
    #[cfg(any(windows, target_os = "macos"))]
    {
        let target = window.clone();
        let _ = app.run_on_main_thread(move || {
            let _ = platform::set_window_opacity(&target, clamped);
        });
        Ok(())
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let _ = (app, window, clamped);
        Ok(())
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

fn curtain_only_outcome(
    curtain_active: bool,
    curtain_desired: bool,
    privacy_gen: u64,
) -> PrivacyCurtainOutcome {
    PrivacyCurtainOutcome {
        curtain_active,
        curtain_desired,
        backup_ready: false,
        topology_restored: false,
        layout_complete: true,
        privacy_gen,
    }
}

pub fn privacy_curtain_status_detailed() -> PrivacyCurtainOutcome {
    #[cfg(any(windows, target_os = "macos"))]
    let mut outcome = platform::curtain_status();
    #[cfg(not(any(windows, target_os = "macos")))]
    let mut outcome = curtain_only_outcome(is_privacy_curtain_active(), false, 0);
    if is_physical_display_excluded() {
        outcome.backup_ready = true;
    }
    outcome
}

pub async fn exclude_privacy_physical_displays(
    _app: &AppHandle,
    gen: u64,
    vdd_lease_id: Option<String>,
) -> Result<PrivacyCurtainOutcome, &'static str> {
    let status = privacy_curtain_status_detailed();
    if gen != 0 && status.privacy_gen != 0 && status.privacy_gen != gen {
        return Err("privacy curtain update was superseded");
    }
    if !status.curtain_desired {
        return Ok(status);
    }
    #[cfg(windows)]
    {
        // Keep physical DP/USB-C monitors attached so they never enter No-Signal DP Deep Sleep
        // and trigger 13-15s HPD/MUX reconnect storms. Instead, ensure MTT1337 is Windows primary
        // (0,0), relocate visible user windows onto MTT1337, and cover physical monitors with the
        // topmost black privacy curtain.
        set_physical_exclusion_state(false, false);
        if let Some(lease_id) = vdd_lease_id {
            platform::set_virtual_workspace_guard(Some(lease_id));
            match tokio::task::spawn_blocking(platform::prepare_virtual_workspace).await {
                Ok(Ok(_)) => {
                    platform::pulse_display_keep_awake();
                    platform::request_curtain_resync();
                }
                Ok(Err(error)) => {
                    eprintln!("虚拟屏主屏/窗口迁移失败(保留物理屏隐私遮罩): {error}");
                }
                Err(error) => {
                    eprintln!("虚拟屏主屏/窗口迁移任务异常: {error}");
                }
            }
        }
        Ok(privacy_curtain_status_detailed())
    }
    #[cfg(not(windows))]
    {
        let _ = vdd_lease_id;
        Ok(status)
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
    assert_eq!(
        curtain_only_outcome(false, false, 0),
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

#[cfg(test)]
#[test]
fn physical_display_exclusion_is_disabled() {
    assert!(!is_physical_display_excluded());
    assert!(!is_physical_exclusion_verified());
}

#[cfg(test)]
#[test]
fn startup_removes_only_the_legacy_display_backup() {
    let timestamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("homelook-curtain-test-{timestamp}"));
    std::fs::create_dir(&dir).unwrap();
    let backup = dir.join("display_topology_backup.json");
    let other = dir.join("settings.json");
    // Cleanup must also work on malformed snapshots and be safe to call again.
    std::fs::write(&backup, "invalid snapshot").unwrap();
    std::fs::write(&other, "{}").unwrap();
    init_display_recovery(&dir);
    init_display_recovery(&dir);
    assert!(!backup.exists());
    assert_eq!(std::fs::read_to_string(&other).unwrap(), "{}");
    std::fs::remove_file(other).unwrap();
    std::fs::remove_dir(dir).unwrap();
}

    #[allow(dead_code)]
    pub(crate) fn ascii_to_macos_vk(ch: char) -> Option<(u16, bool)> {
        let pair = match ch {
            'a' => (0, false),   'A' => (0, true),
            's' => (1, false),   'S' => (1, true),
            'd' => (2, false),   'D' => (2, true),
            'f' => (3, false),   'F' => (3, true),
            'h' => (4, false),   'H' => (4, true),
            'g' => (5, false),   'G' => (5, true),
            'z' => (6, false),   'Z' => (6, true),
            'x' => (7, false),   'X' => (7, true),
            'c' => (8, false),   'C' => (8, true),
            'v' => (9, false),   'V' => (9, true),
            'b' => (11, false),  'B' => (11, true),
            'q' => (12, false),  'Q' => (12, true),
            'w' => (13, false),  'W' => (13, true),
            'e' => (14, false),  'E' => (14, true),
            'r' => (15, false),  'R' => (15, true),
            'y' => (16, false),  'Y' => (16, true),
            't' => (17, false),  'T' => (17, true),
            '1' => (18, false),  '!' => (18, true),
            '2' => (19, false),  '@' => (19, true),
            '3' => (20, false),  '#' => (20, true),
            '4' => (21, false),  '$' => (21, true),
            '6' => (22, false),  '^' => (22, true),
            '5' => (23, false),  '%' => (23, true),
            '=' => (24, false),  '+' => (24, true),
            '9' => (25, false),  '(' => (25, true),
            '7' => (26, false),  '&' => (26, true),
            '-' => (27, false),  '_' => (27, true),
            '8' => (28, false),  '*' => (28, true),
            '0' => (29, false),  ')' => (29, true),
            ']' => (30, false),  '}' => (30, true),
            'o' => (31, false),  'O' => (31, true),
            'u' => (32, false),  'U' => (32, true),
            '[' => (33, false),  '{' => (33, true),
            'i' => (34, false),  'I' => (34, true),
            'p' => (35, false),  'P' => (35, true),
            'l' => (37, false),  'L' => (37, true),
            'j' => (38, false),  'J' => (38, true),
            '\'' => (39, false), '"' => (39, true),
            'k' => (40, false),  'K' => (40, true),
            ';' => (41, false),  ':' => (41, true),
            '\\' => (42, false), '|' => (42, true),
            ',' => (43, false),  '<' => (43, true),
            '/' => (44, false),  '?' => (44, true),
            'n' => (45, false),  'N' => (45, true),
            'm' => (46, false),  'M' => (46, true),
            '.' => (47, false),  '>' => (47, true),
            ' ' => (49, false),
            '`' => (50, false),  '~' => (50, true),
            _ => return None,
        };
        Some(pair)
    }

    #[cfg(test)]
    #[test]
    fn macos_ascii_vk_table_covers_all_printable_ascii() {
        for byte in 0x20u8..=0x7Eu8 {
            let ch = byte as char;
            let mapped = ascii_to_macos_vk(ch);
            assert!(mapped.is_some(), "missing macOS virtual key for {:?}", ch);
        }
        assert_eq!(ascii_to_macos_vk('0'), Some((29, false)));
        assert_eq!(ascii_to_macos_vk('A'), Some((0, true)));
        assert_eq!(ascii_to_macos_vk('a'), Some((0, false)));
        assert_eq!(ascii_to_macos_vk('@'), Some((19, true)));
        assert_eq!(ascii_to_macos_vk('你'), None);
    }

    #[cfg(test)]
    #[test]
    fn macos_hidpi_layout_computes_retina_modes_and_caps_gpu_bounds() {
        let k4_auto = compute_macos_hidpi_layout(3840, 2160, 120, 0);
        assert_eq!((k4_auto.scale_percent, k4_auto.logical_width, k4_auto.logical_height, k4_auto.pixel_width, k4_auto.pixel_height),
            (200, 1920, 1080, 3840, 2160));
        let k2_auto = compute_macos_hidpi_layout(2560, 1440, 120, 0);
        assert_eq!((k2_auto.scale_percent, k2_auto.logical_width, k2_auto.logical_height, k2_auto.pixel_width, k2_auto.pixel_height),
            (150, 1708, 960, 3416, 1920));
        let k2_200 = compute_macos_hidpi_layout(2560, 1440, 120, 200);
        assert_eq!((k2_200.logical_width, k2_200.logical_height, k2_200.pixel_width, k2_200.pixel_height),
            (1280, 720, 2560, 1440));
        let k4_100 = compute_macos_hidpi_layout(3840, 2160, 60, 100);
        assert!(k4_100.pixel_width <= 6144 && k4_100.pixel_height <= 3456);
        assert_eq!(k4_100.pixel_width % 2, 0);
        assert_eq!(k4_100.pixel_height % 2, 0);
        let k4_240 = compute_macos_hidpi_layout(3840, 2160, 240, 0);
        assert_eq!(k4_240.refresh_hz, 120);
    }

    pub fn clear_privacy_curtain_sync() {
    #[cfg(any(windows, target_os = "macos"))]
    platform::clear_curtain_sync();
    #[cfg(not(any(windows, target_os = "macos")))]
    set_curtain_active(false);
}

// Retain the compatibility entry point alongside the detailed host API.
#[allow(dead_code)]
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
struct CurtainGeneration {
    last_issued: u64,
    requested: u64,
    applied: u64,
}

#[cfg(any(windows, target_os = "macos", test))]
impl CurtainGeneration {
    const fn new() -> Self {
        Self {
            last_issued: 0,
            requested: 0,
            applied: 0,
        }
    }

    fn request(&mut self) -> u64 {
        // Reserve the following generation for cleanup if this request is cancelled.
        self.last_issued += 2;
        self.requested = self.last_issued;
        self.requested
    }

    fn apply(&mut self, gen: u64) -> bool {
        if self.requested != gen {
            return false;
        }
        self.applied = gen;
        true
    }

    fn disable(&mut self, gen: u64, guarded: bool) -> bool {
        if self.requested != gen || (guarded && self.applied != gen) {
            return false;
        }
        self.applied = 0;
        true
    }

    fn cancel(&mut self, gen: u64) -> Option<u64> {
        if self.requested != gen {
            return None;
        }
        if self.applied != 0 && self.applied < gen {
            self.requested = self.applied;
            return None;
        }
        self.requested = gen + 1;
        Some(self.requested)
    }

    fn status(&self, active: bool) -> PrivacyCurtainOutcome {
        curtain_only_outcome(active, self.applied != 0, self.applied)
    }
}

#[cfg(test)]
#[test]
fn guarded_disable_preserves_other_generations() {
    let mut state = CurtainGeneration::new();
    let old = state.request();
    assert!(state.apply(old));
    let new = state.request();
    assert!(!state.disable(old, true));
    assert!(!state.disable(new, true));
    assert!(state.apply(new));
    assert!(!state.disable(old, true));
    assert!(state.disable(new, true));
    assert!(!state.status(false).curtain_desired);
    assert_eq!(state.status(false).privacy_gen, 0);
}

#[cfg(test)]
#[test]
fn cancelled_enable_keeps_an_earlier_curtain_and_cleans_up_its_own_generation() {
    let mut state = CurtainGeneration::new();
    let old = state.request();
    assert!(state.apply(old));
    let cancelled = state.request();
    assert_eq!(state.cancel(cancelled), None);
    assert!(!state.apply(cancelled));
    assert_eq!(state.status(true), curtain_only_outcome(true, true, old));
    assert!(state.disable(old, true));

    let pending = state.request();
    let cleanup = state.cancel(pending).unwrap();
    assert!(!state.apply(pending));
    let latest = state.request();
    assert!(latest > cleanup);
    assert!(!state.disable(cleanup, false));
    assert!(state.apply(latest));
    assert_eq!(state.cancel(latest), Some(latest + 1));
    assert!(state.disable(latest + 1, false));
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
        platform::set_curtain(app, false, Some(gen)).await
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        apply_privacy_curtain_detailed(app, false, false).await
    }
}

pub async fn apply_privacy_curtain_detailed(
    app: &AppHandle,
    enabled: bool,
    _prepare_backup: bool,
) -> Result<PrivacyCurtainOutcome, &'static str> {
    let _ = APP_HANDLE.set(app.clone());
    #[cfg(windows)]
    {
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
        let result = tokio::task::spawn_blocking(move || platform::set_curtain(enabled, gen))
            .await
            .map_err(|_| "privacy curtain update was interrupted")?;
        guard.0 = None;
        result
    }
    #[cfg(target_os = "macos")]
    {
        platform::set_curtain(app, enabled, None).await
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let _ = app;
        if !enabled {
            set_curtain_active(false);
            return Ok(curtain_only_outcome(false, false, 0));
        }
        Err("privacy curtains are unavailable on this platform")
    }
}

#[cfg(windows)]
mod platform {
    use super::{
        brightness_backup_path, is_privacy_curtain_active, set_curtain_active, CurtainGeneration,
        PrivacyCurtainOutcome,
    };
    use std::collections::VecDeque;
    use std::ffi::c_void;
    use std::path::Path;
    use std::ptr::null;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{mpsc, Mutex, OnceLock};
    use std::time::{Duration, Instant};
    use tauri::WebviewWindow;

    const GWL_EXSTYLE: i32 = -20;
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
    const SW_SHOWMAXIMIZED: u32 = 3;
    const SW_SHOWNOACTIVATE: i32 = 4;
    const SW_SHOWMINIMIZED: u32 = 2;
    const BLACK_BRUSH: i32 = 4;
    const HWND_TOPMOST: isize = -1;
    const SWP_NOSIZE: u32 = 0x0001;
    const SWP_NOMOVE: u32 = 0x0002;
    const SWP_NOZORDER: u32 = 0x0004;
    const SWP_NOACTIVATE: u32 = 0x0010;
    const SWP_SHOWWINDOW: u32 = 0x0040;
    const SWP_ASYNCWINDOWPOS: u32 = 0x4000;
    const MONITOR_DEFAULTTONEAREST: u32 = 2;
    const MONITORINFOF_PRIMARY: u32 = 1;
    const DISPLAY_DEVICE_ACTIVE: u32 = 1;
    const EDD_GET_DEVICE_INTERFACE_NAME: u32 = 1;
    const DWMWA_CLOAKED: u32 = 14;
    const ES_SYSTEM_REQUIRED: u32 = 0x0000_0001;
    const ES_DISPLAY_REQUIRED: u32 = 0x0000_0002;
    const WM_IME_CONTROL: u32 = 0x0283;
    const IMC_SETCONVERSIONMODE: usize = 0x0002;
    const IMC_SETOPENSTATUS: usize = 0x0006;
    const IMC_CLOSESTATUSWINDOW: usize = 0x0021;
    const SMTO_ABORTIFHUNG: u32 = 0x0002;
    const EVENT_SYSTEM_FOREGROUND: u32 = 0x0003;
    const EVENT_SYSTEM_MOVESIZEEND: u32 = 0x000B;
    const EVENT_SYSTEM_MINIMIZEEND: u32 = 0x0017;
    const EVENT_OBJECT_SHOW: u32 = 0x8002;
    const OBJID_WINDOW: i32 = 0;
    const GA_ROOT: u32 = 2;
    const GUI_INMOVESIZE: u32 = 0x0002;
    const ERROR_ACCESS_DENIED: i32 = 5;
    const WINEVENT_OUTOFCONTEXT: u32 = 0x0000;

    const WM_DESTROY: u32 = 0x0002;
    const WM_PAINT: u32 = 0x000F;
    const WM_DISPLAYCHANGE: u32 = 0x007E;
    const WM_TIMER: u32 = 0x0113;
    const WM_APP_APPLY: u32 = 0x8001;
    const WM_APP_RESYNC: u32 = 0x8002;
    const WM_APP_WORKSPACE_GUARD: u32 = 0x8003;
    const RESYNC_TIMER_ID: usize = 2;
    const GUARD_TIMER_ID: usize = 4;
    const WORKSPACE_GUARD_TIMER_ID: usize = 5;
    const WORKSPACE_RESYNC_TIMER_ID: usize = 6;
    const COMMAND_TIMEOUT: Duration = Duration::from_millis(3200);
    const GUARD_INTERVAL_MS: u32 = 1500;
    const WORKSPACE_GUARD_INTERVAL_MS: u32 = 1500;
    const WORKSPACE_RESYNC_DELAY_MS: u32 = 250;

    static CURTAIN_WORKER: OnceLock<Result<isize, &'static str>> = OnceLock::new();
    static PENDING_WORKER_COMMANDS: Mutex<VecDeque<CurtainCommand>> = Mutex::new(VecDeque::new());
    static WORKSPACE_GUARD_ACTIVE: AtomicBool = AtomicBool::new(false);
    static WORKSPACE_GUARD_LEASE: Mutex<Option<String>> = Mutex::new(None);
    static ELEVATED_RELOCATE_LIMITER: Mutex<ElevatedRelocateLimiter> =
        Mutex::new(ElevatedRelocateLimiter::new());
    static CURTAIN_STATE: Mutex<CurtainState> = Mutex::new(CurtainState {
        cmd_hwnd: 0,
        generation: CurtainGeneration::new(),
        windows: Vec::new(),
        win_event_hook: 0,
        workspace_hooks: Vec::new(),
    });

    struct CurtainState {
        cmd_hwnd: isize,
        generation: CurtainGeneration,
        windows: Vec<isize>,
        win_event_hook: isize,
        workspace_hooks: Vec<isize>,
    }

    struct ElevatedRelocateLimiter {
        in_flight: bool,
        last_attempt_at: Option<Instant>,
        last_sig: Vec<(isize, Rect)>,
        same_sig_attempts: u32,
    }

    impl ElevatedRelocateLimiter {
        const NEW_SIG_COOLDOWN: Duration = Duration::from_millis(300);
        const SAME_SIG_COOLDOWN: Duration = Duration::from_millis(3000);
        const MAX_SAME_SIG_ATTEMPTS: u32 = 2;

        const fn new() -> Self {
            Self {
                in_flight: false,
                last_attempt_at: None,
                last_sig: Vec::new(),
                same_sig_attempts: 0,
            }
        }

        fn try_begin(&mut self, now: Instant, sig: &[(isize, Rect)]) -> bool {
            if self.in_flight || sig.is_empty() {
                return false;
            }
            if sig == self.last_sig.as_slice() {
                if self.same_sig_attempts >= Self::MAX_SAME_SIG_ATTEMPTS {
                    return false;
                }
                if self
                    .last_attempt_at
                    .is_some_and(|prev| now.saturating_duration_since(prev) < Self::SAME_SIG_COOLDOWN)
                {
                    return false;
                }
                self.same_sig_attempts += 1;
            } else {
                if self
                    .last_attempt_at
                    .is_some_and(|prev| now.saturating_duration_since(prev) < Self::NEW_SIG_COOLDOWN)
                {
                    return false;
                }
                self.last_sig = sig.to_vec();
                self.same_sig_attempts = 1;
            }
            self.in_flight = true;
            self.last_attempt_at = Some(now);
            true
        }

        fn finish(&mut self) {
            self.in_flight = false;
        }

        fn reset(&mut self) {
            self.in_flight = false;
            self.last_attempt_at = None;
            self.last_sig.clear();
            self.same_sig_attempts = 0;
        }
    }

    #[derive(Clone, Copy)]
    enum CurtainAction {
        Enable,
        Disable,
        DisableForGeneration,
    }

    type CurtainResult = Result<PrivacyCurtainOutcome, &'static str>;

    struct CurtainCommand {
        action: CurtainAction,
        gen: u64,
        reply: Option<mpsc::SyncSender<CurtainResult>>,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    struct Rect {
        left: i32,
        top: i32,
        right: i32,
        bottom: i32,
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    struct ActiveMonitorInfo {
        hmonitor: isize,
        rect: Rect,
        work: Rect,
        is_primary: bool,
        is_virtual: bool,
        device_name: String,
    }

    #[derive(Default)]
    struct MonitorEnumeration {
        monitors: Vec<ActiveMonitorInfo>,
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
    #[derive(Clone, Copy)]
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
        private: u32,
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
    struct DisplayDeviceW {
        size: u32,
        name: [u16; 32],
        description: [u16; 128],
        flags: u32,
        id: [u16; 128],
        key: [u16; 128],
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct WindowPlacement {
        length: u32,
        flags: u32,
        show_cmd: u32,
        min_position: Point,
        max_position: Point,
        normal_position: Rect,
    }

    #[repr(C)]
    struct GuiThreadInfo {
        cb_size: u32,
        flags: u32,
        hwnd_active: isize,
        hwnd_focus: isize,
        hwnd_capture: isize,
        hwnd_menu_owner: isize,
        hwnd_move_size: isize,
        hwnd_caret: isize,
        rc_caret: Rect,
    }

    #[link(name = "dwmapi")]
    extern "system" {
        fn DwmExtendFrameIntoClientArea(hwnd: isize, margins: *const Margins) -> i32;
        fn DwmSetWindowAttribute(hwnd: isize, attr: u32, value: *const c_void, size: u32) -> i32;
        fn DwmGetWindowAttribute(hwnd: isize, attr: u32, value: *mut c_void, size: u32) -> i32;
    }

    #[link(name = "gdi32")]
    extern "system" {
        fn GetStockObject(index: i32) -> isize;
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn GetModuleHandleW(module_name: *const u16) -> isize;
        fn SetThreadExecutionState(es_flags: u32) -> u32;
        fn CreateFileW(
            file_name: *const u16,
            desired_access: u32,
            share_mode: u32,
            security_attributes: *const c_void,
            creation_disposition: u32,
            flags_and_attributes: u32,
            template_file: isize,
        ) -> isize;
        fn DeviceIoControl(
            device: isize,
            io_control_code: u32,
            in_buffer: *const c_void,
            in_buffer_size: u32,
            out_buffer: *mut c_void,
            out_buffer_size: u32,
            bytes_returned: *mut u32,
            overlapped: *mut c_void,
        ) -> i32;
        fn CloseHandle(handle: isize) -> i32;
    }

    #[repr(C)]
    struct PhysicalMonitor {
        handle: isize,
        description: [u16; 128],
    }

    #[link(name = "dxva2")]
    extern "system" {
        fn GetNumberOfPhysicalMonitorsFromHMONITOR(hmonitor: isize, count: *mut u32) -> i32;
        fn GetPhysicalMonitorsFromHMONITOR(
            hmonitor: isize,
            array_size: u32,
            array: *mut PhysicalMonitor,
        ) -> i32;
        fn DestroyPhysicalMonitors(array_size: u32, array: *mut PhysicalMonitor) -> i32;
        fn GetVCPFeatureAndVCPFeatureReply(
            monitor: isize,
            vcp_code: u8,
            vcp_type: *mut u32,
            current_value: *mut u32,
            maximum_value: *mut u32,
        ) -> i32;
        fn SetVCPFeature(monitor: isize, vcp_code: u8, new_value: u32) -> i32;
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
        fn IsWindowVisible(hwnd: isize) -> i32;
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
        fn EnumDisplayDevicesW(
            adapter: *const u16,
            index: u32,
            device: *mut DisplayDeviceW,
            flags: u32,
        ) -> i32;
        fn EnumWindows(
            callback: unsafe extern "system" fn(isize, isize) -> i32,
            lparam: isize,
        ) -> i32;
        fn IsIconic(hwnd: isize) -> i32;
        fn IsZoomed(hwnd: isize) -> i32;
        fn GetWindowPlacement(hwnd: isize, placement: *mut WindowPlacement) -> i32;
        fn SetWindowPlacement(hwnd: isize, placement: *const WindowPlacement) -> i32;
        fn MonitorFromWindow(hwnd: isize, flags: u32) -> isize;
        fn GetClassNameW(hwnd: isize, class_name: *mut u16, max_count: i32) -> i32;
        fn SetWindowPos(
            hwnd: isize,
            insert_after: isize,
            x: i32,
            y: i32,
            cx: i32,
            cy: i32,
            flags: u32,
        ) -> i32;
        fn GetForegroundWindow() -> isize;
        fn SendMessageTimeoutW(
            hwnd: isize,
            msg: u32,
            wparam: usize,
            lparam: isize,
            flags: u32,
            timeout: u32,
            result: *mut usize,
        ) -> isize;
        fn SetWinEventHook(
            event_min: u32,
            event_max: u32,
            hmod_win_event_proc: isize,
            pfn_win_event_proc: unsafe extern "system" fn(
                isize,
                u32,
                isize,
                i32,
                i32,
                u32,
                u32,
            ),
            id_process: u32,
            id_thread: u32,
            dw_flags: u32,
        ) -> isize;
        fn UnhookWinEvent(h_win_event_hook: isize) -> i32;
        fn GetAncestor(hwnd: isize, flags: u32) -> isize;
        fn GetGUIThreadInfo(id_thread: u32, info: *mut GuiThreadInfo) -> i32;
    }

    #[link(name = "imm32")]
    extern "system" {
        fn ImmGetDefaultIMEWnd(hwnd: isize) -> isize;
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

    fn wide_slice_to_string(slice: &[u16]) -> String {
        String::from_utf16_lossy(slice.split(|&c| c == 0).next().unwrap_or_default())
    }

    fn is_virtual_display_text(id: &str, description: &str) -> bool {
        let id = id.to_ascii_uppercase();
        let desc = description.to_ascii_uppercase();
        id.split(['\\', '#']).any(|part| part == "MTT1337")
            || id.contains("MTTVDD")
            || id.contains("RDPIDD")
            || ["VDD BY MTT", "MOONLIGHTWEB VIRTUAL", "MTTVDD"]
                .iter()
                .any(|needle| desc.contains(needle))
    }

    fn is_virtual_monitor_device(device_name: &[u16; 32]) -> bool {
        for index in 0..8u32 {
            let mut dev: DisplayDeviceW = unsafe { std::mem::zeroed() };
            dev.size = std::mem::size_of::<DisplayDeviceW>() as u32;
            let ok = unsafe {
                EnumDisplayDevicesW(
                    device_name.as_ptr(),
                    index,
                    &mut dev,
                    EDD_GET_DEVICE_INTERFACE_NAME,
                )
            };
            if ok == 0 {
                break;
            }
            if dev.flags & DISPLAY_DEVICE_ACTIVE == 0 {
                continue;
            }
            if is_virtual_display_text(
                &wide_slice_to_string(&dev.id),
                &wide_slice_to_string(&dev.description),
            ) {
                return true;
            }
        }
        false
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
            let is_virtual = is_virtual_monitor_device(&info.device);
            enumeration.monitors.push(ActiveMonitorInfo {
                hmonitor: monitor,
                rect: info.monitor,
                work: info.work,
                is_primary: (info.flags & MONITORINFOF_PRIMARY) != 0,
                is_virtual,
                device_name: wide_slice_to_string(&info.device),
            });
        }
        1
    }

    fn collect_active_monitors() -> Result<Vec<ActiveMonitorInfo>, &'static str> {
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
            return Err("could not enumerate active monitors");
        }
        Ok(enumeration.monitors)
    }

    fn select_privacy_monitor_rects(monitors: &[ActiveMonitorInfo]) -> Vec<Rect> {
        // Virtual displays (MTT1337) do not exist physically on the desk, so only cover
        // physical monitors. When physical monitors stay attached alongside a virtual primary
        // display, covering only physical monitors hides the desk screen completely while
        // avoiding No-Signal DP Deep Sleep HPD reconnect loops.
        let has_virtual = monitors.iter().any(|m| m.is_virtual);
        if has_virtual {
            monitors
                .iter()
                .filter(|m| !m.is_virtual)
                .map(|m| m.rect)
                .collect()
        } else {
            monitors.iter().map(|m| m.rect).collect()
        }
    }

    fn collect_privacy_monitors() -> Result<Vec<Rect>, &'static str> {
        Ok(select_privacy_monitor_rects(&collect_active_monitors()?))
    }

    #[cfg(test)]
    fn collect_monitors() -> Result<Vec<Rect>, &'static str> {
        collect_privacy_monitors()
    }

    fn destroy_curtain_window(hwnd: isize) {
        unsafe {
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

    mod brightness {
        use super::{
            brightness_backup_path, collect_active_monitors, is_privacy_curtain_active, wide,
            CloseHandle, CreateFileW, DestroyPhysicalMonitors, DeviceIoControl,
            GetNumberOfPhysicalMonitorsFromHMONITOR, GetPhysicalMonitorsFromHMONITOR,
            GetVCPFeatureAndVCPFeatureReply, PhysicalMonitor, SetVCPFeature,
        };
        use serde::{Deserialize, Serialize};
        use std::ffi::c_void;
        use std::path::Path;
        use std::ptr::{null, null_mut};
        use std::sync::Mutex;

        const GENERIC_READ: u32 = 0x8000_0000;
        const GENERIC_WRITE: u32 = 0x4000_0000;
        const FILE_SHARE_READ: u32 = 0x0000_0001;
        const FILE_SHARE_WRITE: u32 = 0x0000_0002;
        const OPEN_EXISTING: u32 = 3;
        const INVALID_HANDLE_VALUE: isize = -1;
        const IOCTL_VIDEO_QUERY_DISPLAY_BRIGHTNESS: u32 = 0x0023_0498;
        const IOCTL_VIDEO_SET_DISPLAY_BRIGHTNESS: u32 = 0x0023_049C;
        const DISPLAYPOLICY_BOTH: u8 = 3;
        // DDC/CI VCP 0x10 = Luminance (Brightness). Never send 0xD6 (DPMS off) so DP HPD never drops.
        const VCP_LUMINANCE: u8 = 0x10;

        #[repr(C)]
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
        pub(super) struct LcdBrightness {
            pub policy: u8,
            pub ac: u8,
            pub dc: u8,
        }

        #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
        pub(super) struct DdcEntry {
            pub device_name: String,
            pub monitor_index: usize,
            pub brightness: u32,
        }

        #[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
        pub(super) struct WindowsBrightnessBackup {
            pub lcd: Option<LcdBrightness>,
            pub ddc: Vec<DdcEntry>,
        }

        static BRIGHTNESS_OP_LOCK: Mutex<()> = Mutex::new(());
        static SAVED_BRIGHTNESS: Mutex<Option<WindowsBrightnessBackup>> = Mutex::new(None);

        fn open_lcd_handle() -> Option<isize> {
            let path = wide(r"\\.\LCD");
            let handle = unsafe {
                CreateFileW(
                    path.as_ptr(),
                    GENERIC_READ | GENERIC_WRITE,
                    FILE_SHARE_READ | FILE_SHARE_WRITE,
                    null(),
                    OPEN_EXISTING,
                    0,
                    0,
                )
            };
            if handle == 0 || handle == INVALID_HANDLE_VALUE {
                None
            } else {
                Some(handle)
            }
        }

        fn query_lcd_brightness() -> Option<LcdBrightness> {
            let handle = open_lcd_handle()?;
            let mut value = LcdBrightness {
                policy: 0,
                ac: 0,
                dc: 0,
            };
            let mut returned = 0u32;
            let ok = unsafe {
                DeviceIoControl(
                    handle,
                    IOCTL_VIDEO_QUERY_DISPLAY_BRIGHTNESS,
                    null(),
                    0,
                    (&mut value as *mut LcdBrightness).cast::<c_void>(),
                    std::mem::size_of::<LcdBrightness>() as u32,
                    &mut returned,
                    null_mut(),
                )
            };
            unsafe {
                let _ = CloseHandle(handle);
            }
            (ok != 0 && returned >= 3).then_some(value)
        }

        fn set_lcd_brightness(ac: u8, dc: u8) -> bool {
            let Some(handle) = open_lcd_handle() else {
                return false;
            };
            let target = LcdBrightness {
                policy: DISPLAYPOLICY_BOTH,
                ac: ac.min(100),
                dc: dc.min(100),
            };
            let mut returned = 0u32;
            let ok = unsafe {
                DeviceIoControl(
                    handle,
                    IOCTL_VIDEO_SET_DISPLAY_BRIGHTNESS,
                    (&target as *const LcdBrightness).cast::<c_void>(),
                    std::mem::size_of::<LcdBrightness>() as u32,
                    null_mut(),
                    0,
                    &mut returned,
                    null_mut(),
                )
            };
            unsafe {
                let _ = CloseHandle(handle);
            }
            ok != 0
        }

        fn with_physical_ddc_monitors(mut visit: impl FnMut(&str, usize, isize)) {
            let Ok(monitors) = collect_active_monitors() else {
                return;
            };
            for monitor in monitors.into_iter().filter(|m| !m.is_virtual) {
                let mut count = 0u32;
                let got_count =
                    unsafe { GetNumberOfPhysicalMonitorsFromHMONITOR(monitor.hmonitor, &mut count) };
                if got_count == 0 || count == 0 || count > 16 {
                    continue;
                }
                let mut list: Vec<PhysicalMonitor> = (0..count)
                    .map(|_| PhysicalMonitor {
                        handle: 0,
                        description: [0u16; 128],
                    })
                    .collect();
                let got_list = unsafe {
                    GetPhysicalMonitorsFromHMONITOR(monitor.hmonitor, count, list.as_mut_ptr())
                };
                if got_list == 0 {
                    continue;
                }
                for (index, item) in list.iter().enumerate() {
                    // dxva2 physical monitor handles are 0-based indices (0 is valid for the first monitor).
                    visit(&monitor.device_name, index, item.handle);
                }
                unsafe {
                    let _ = DestroyPhysicalMonitors(count, list.as_mut_ptr());
                }
            }
        }

        fn save_backup_to_disk(backup: &WindowsBrightnessBackup) {
            let Some(path) = brightness_backup_path() else {
                return;
            };
            if let Ok(bytes) = serde_json::to_vec(backup) {
                let _ = std::fs::write(&path, bytes);
            }
        }

        fn remove_backup_from_disk(path: Option<&Path>) {
            if let Some(path) = path {
                let _ = std::fs::remove_file(path);
            } else if let Some(path) = brightness_backup_path() {
                let _ = std::fs::remove_file(path);
            }
        }

        fn apply_restore(backup: &WindowsBrightnessBackup) {
            if let Some(lcd) = backup.lcd {
                let _ = set_lcd_brightness(lcd.ac, lcd.dc);
            }
            if !backup.ddc.is_empty() {
                with_physical_ddc_monitors(|device_name, index, handle| {
                    if let Some(entry) = backup
                        .ddc
                        .iter()
                        .find(|e| e.device_name == device_name && e.monitor_index == index)
                    {
                        unsafe {
                            let _ = SetVCPFeature(handle, VCP_LUMINANCE, entry.brightness);
                        }
                    }
                });
            }
        }

        pub(super) fn dim_for_privacy() {
            if cfg!(test) {
                return;
            }
            let _guard = BRIGHTNESS_OP_LOCK.lock().unwrap_or_else(|p| p.into_inner());
            if !is_privacy_curtain_active() {
                return;
            }
            {
                let saved = SAVED_BRIGHTNESS.lock().unwrap_or_else(|p| p.into_inner());
                if saved.is_some() {
                    // Never overwrite the original pre-privacy brightness backup with 0.
                    return;
                }
            }
            let mut backup = WindowsBrightnessBackup::default();
            if let Some(lcd) = query_lcd_brightness() {
                if lcd.ac > 0 || lcd.dc > 0 {
                    backup.lcd = Some(lcd);
                }
            }
            with_physical_ddc_monitors(|device_name, index, handle| {
                let mut vcp_type = 0u32;
                let mut current = 0u32;
                let mut max_val = 0u32;
                let ok = unsafe {
                    GetVCPFeatureAndVCPFeatureReply(
                        handle,
                        VCP_LUMINANCE,
                        &mut vcp_type,
                        &mut current,
                        &mut max_val,
                    )
                };
                if ok != 0 && current > 0 && max_val > 0 {
                    backup.ddc.push(DdcEntry {
                        device_name: device_name.to_string(),
                        monitor_index: index,
                        brightness: current,
                    });
                }
            });
            if backup.lcd.is_none() && backup.ddc.is_empty() {
                return;
            }
            save_backup_to_disk(&backup);
            *SAVED_BRIGHTNESS.lock().unwrap_or_else(|p| p.into_inner()) = Some(backup.clone());
            // Re-check after potentially slow DDC reads so a rapid disable never gets stuck at 0.
            if !is_privacy_curtain_active() {
                let restore = SAVED_BRIGHTNESS.lock().unwrap_or_else(|p| p.into_inner()).take();
                if let Some(restore) = restore {
                    apply_restore(&restore);
                }
                remove_backup_from_disk(None);
                return;
            }
            if backup.lcd.is_some() {
                let _ = set_lcd_brightness(0, 0);
            }
            if !backup.ddc.is_empty() {
                with_physical_ddc_monitors(|device_name, index, handle| {
                    if backup
                        .ddc
                        .iter()
                        .any(|e| e.device_name == device_name && e.monitor_index == index)
                    {
                        unsafe {
                            let _ = SetVCPFeature(handle, VCP_LUMINANCE, 0);
                        }
                    }
                });
            }
        }

        pub(super) fn restore_sync() {
            if cfg!(test) {
                return;
            }
            let _guard = BRIGHTNESS_OP_LOCK.lock().unwrap_or_else(|p| p.into_inner());
            let mut backup = SAVED_BRIGHTNESS.lock().unwrap_or_else(|p| p.into_inner()).take();
            if backup.is_none() {
                if let Some(path) = brightness_backup_path() {
                    if let Ok(bytes) = std::fs::read(&path) {
                        backup = serde_json::from_slice::<WindowsBrightnessBackup>(&bytes).ok();
                    }
                }
            }
            if let Some(backup) = backup {
                apply_restore(&backup);
            }
            remove_backup_from_disk(None);
        }

        pub(super) fn recover_from_disk(path: &Path) {
            if cfg!(test) {
                let _ = std::fs::remove_file(path);
                return;
            }
            let _guard = BRIGHTNESS_OP_LOCK.lock().unwrap_or_else(|p| p.into_inner());
            if let Ok(bytes) = std::fs::read(path) {
                if let Ok(backup) = serde_json::from_slice::<WindowsBrightnessBackup>(&bytes) {
                    apply_restore(&backup);
                }
            }
            remove_backup_from_disk(Some(path));
        }

        pub(super) fn schedule_dim() {
            if cfg!(test) {
                return;
            }
            let _ = std::thread::Builder::new()
                .name("homelook-brightness-dim".to_string())
                .spawn(dim_for_privacy);
        }

        pub(super) fn schedule_restore() {
            if cfg!(test) {
                return;
            }
            let _ = std::thread::Builder::new()
                .name("homelook-brightness-restore".to_string())
                .spawn(restore_sync);
        }
    }

    pub(super) fn recover_brightness_from_disk(path: &Path) {
        brightness::recover_from_disk(path);
    }

    fn paint_true_black(hdc: isize, width: i32, height: i32) {
        let black = unsafe { GetStockObject(BLACK_BRUSH) };
        let full = Rect {
            left: 0,
            top: 0,
            right: width.max(0),
            bottom: height.max(0),
        };
        unsafe { FillRect(hdc, &full, black) };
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
                    paint_true_black(hdc, width, height);
                }
                EndPaint(hwnd, &ps);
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
            layered_ok
                && SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE) != 0
                && is_capture_excluded(hwnd)
        };
        if !ok {
            destroy_curtain_window(hwnd);
            return Err("could not configure capture-excluded click-through privacy curtain");
        }
        Ok(hwnd)
    }

    fn is_capture_excluded(hwnd: isize) -> bool {
        let mut affinity = 0;
        (unsafe { GetWindowDisplayAffinity(hwnd, &mut affinity) }) != 0
            && affinity == WDA_EXCLUDEFROMCAPTURE
    }

    fn curtain_covers_monitor(hwnd: isize, monitor: Rect) -> bool {
        let mut rect = Rect::default();
        (unsafe { IsWindowVisible(hwnd) != 0 && GetWindowRect(hwnd, &mut rect) != 0 })
            && rect == monitor
            && is_capture_excluded(hwnd)
    }

    fn foreground_is_on_virtual_monitor(fg: isize) -> bool {
        let Ok(monitors) = collect_active_monitors() else {
            return false;
        };
        if !monitors.iter().any(|m| m.is_virtual) {
            return false;
        }
        let hmon = unsafe { MonitorFromWindow(fg, MONITOR_DEFAULTTONEAREST) };
        monitors.iter().any(|m| m.is_virtual && m.hmonitor == hmon)
    }

    fn close_foreground_ime() {
        unsafe {
            let fg = GetForegroundWindow();
            if fg == 0 || foreground_is_on_virtual_monitor(fg) {
                return;
            }
            let ime_wnd = ImmGetDefaultIMEWnd(fg);
            if ime_wnd == 0 {
                return;
            }
            let mut result = 0usize;
            // Switch Microsoft Pinyin (0x0804) to alphanumeric conversion mode (0) and close open/status state.
            let _ = SendMessageTimeoutW(
                ime_wnd,
                WM_IME_CONTROL,
                IMC_SETCONVERSIONMODE,
                0,
                SMTO_ABORTIFHUNG,
                100,
                &mut result,
            );
            let _ = SendMessageTimeoutW(
                ime_wnd,
                WM_IME_CONTROL,
                IMC_SETOPENSTATUS,
                0,
                SMTO_ABORTIFHUNG,
                100,
                &mut result,
            );
            let _ = SendMessageTimeoutW(
                ime_wnd,
                WM_IME_CONTROL,
                IMC_CLOSESTATUSWINDOW,
                0,
                SMTO_ABORTIFHUNG,
                100,
                &mut result,
            );
        }
    }

    unsafe extern "system" fn foreground_hook(
        _hook: isize,
        _event: u32,
        _hwnd: isize,
        _id_object: i32,
        _id_child: i32,
        _event_thread: u32,
        _event_time: u32,
    ) {
        if is_privacy_curtain_active() {
            close_foreground_ime();
        }
    }

    fn install_foreground_hook() {
        let already_installed = CURTAIN_STATE
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .win_event_hook
            != 0;
        if already_installed {
            return;
        }
        let hook = unsafe {
            SetWinEventHook(
                EVENT_SYSTEM_FOREGROUND,
                EVENT_SYSTEM_FOREGROUND,
                0,
                foreground_hook,
                0,
                0,
                WINEVENT_OUTOFCONTEXT,
            )
        };
        if hook != 0 {
            CURTAIN_STATE
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .win_event_hook = hook;
        }
    }

    fn uninstall_foreground_hook() {
        let hook = {
            let mut state = CURTAIN_STATE.lock().unwrap_or_else(|p| p.into_inner());
            std::mem::replace(&mut state.win_event_hook, 0)
        };
        if hook != 0 {
            unsafe {
                let _ = UnhookWinEvent(hook);
            }
        }
    }

    unsafe extern "system" fn workspace_win_event_hook(
        _hook: isize,
        event: u32,
        hwnd: isize,
        id_object: i32,
        id_child: i32,
        _event_thread: u32,
        _event_time: u32,
    ) {
        if !WORKSPACE_GUARD_ACTIVE.load(Ordering::Acquire) || hwnd == 0 {
            return;
        }
        if event == EVENT_OBJECT_SHOW && (id_object != OBJID_WINDOW || id_child != 0) {
            return;
        }
        let root = GetAncestor(hwnd, GA_ROOT);
        let target = if root != 0 { root } else { hwnd };
        let Ok(monitors) = collect_active_monitors() else {
            return;
        };
        let Some(vdd) = monitors.iter().find(|m| m.is_virtual) else {
            return;
        };
        if monitors.iter().all(|m| m.is_virtual) {
            return;
        }
        if let RelocateOutcome::AccessDenied(rect) =
            relocate_single_window(target, &monitors, vdd, dragged_hwnd())
        {
            dispatch_elevated_relocate_if_needed(vec![(target, rect)], false);
        }
    }

    fn install_workspace_hooks() {
        let already = !CURTAIN_STATE
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .workspace_hooks
            .is_empty();
        if already {
            return;
        }
        let events = [
            (EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_FOREGROUND),
            (EVENT_SYSTEM_MOVESIZEEND, EVENT_SYSTEM_MOVESIZEEND),
            (EVENT_SYSTEM_MINIMIZEEND, EVENT_SYSTEM_MINIMIZEEND),
            (EVENT_OBJECT_SHOW, EVENT_OBJECT_SHOW),
        ];
        let mut installed = Vec::with_capacity(events.len());
        for (min_ev, max_ev) in events {
            let hook = unsafe {
                SetWinEventHook(
                    min_ev,
                    max_ev,
                    0,
                    workspace_win_event_hook,
                    0,
                    0,
                    WINEVENT_OUTOFCONTEXT,
                )
            };
            if hook != 0 {
                installed.push(hook);
            }
        }
        CURTAIN_STATE
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .workspace_hooks = installed;
    }

    fn uninstall_workspace_hooks() {
        let hooks = {
            let mut state = CURTAIN_STATE.lock().unwrap_or_else(|p| p.into_inner());
            std::mem::take(&mut state.workspace_hooks)
        };
        for hook in hooks {
            if hook != 0 {
                unsafe {
                    let _ = UnhookWinEvent(hook);
                }
            }
        }
    }

    fn stop_workspace_timers(hwnd: isize) {
        for id in [WORKSPACE_GUARD_TIMER_ID, WORKSPACE_RESYNC_TIMER_ID] {
            unsafe { KillTimer(hwnd, id) };
        }
    }

    fn workspace_guard_sweep() {
        if !WORKSPACE_GUARD_ACTIVE.load(Ordering::Acquire) {
            return;
        }
        let Ok(monitors) = collect_active_monitors() else {
            return;
        };
        let Some(vdd) = monitors.iter().find(|m| m.is_virtual) else {
            return;
        };
        if monitors.iter().all(|m| m.is_virtual) {
            return;
        }
        if !vdd.is_primary {
            let _ = dpi_scale::ensure_virtual_display_primary();
        }
        if let Ok((_, denied)) = relocate_windows_to_virtual_display_detailed() {
            if !denied.is_empty() {
                dispatch_elevated_relocate_if_needed(denied, false);
            }
        }
    }

    pub(super) fn set_virtual_workspace_guard(lease_id: Option<String>) {
        let active = lease_id.is_some();
        *WORKSPACE_GUARD_LEASE
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = lease_id;
        WORKSPACE_GUARD_ACTIVE.store(active, Ordering::Release);
        if !active {
            ELEVATED_RELOCATE_LIMITER
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .reset();
        }
        let hwnd = if active {
            worker_hwnd().unwrap_or(0)
        } else {
            CURTAIN_STATE
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .cmd_hwnd
        };
        if hwnd != 0 {
            unsafe {
                let _ = PostMessageW(hwnd, WM_APP_WORKSPACE_GUARD, usize::from(active), 0);
            }
        }
    }

    fn reassert_curtain_topmost(hwnd: isize) {
        unsafe {
            let _ = SetWindowPos(
                hwnd,
                HWND_TOPMOST,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW,
            );
        }
    }

    fn sync_curtain_windows(monitors: &[Rect], initial_enable: bool) -> Result<(), &'static str> {
        let mut remaining = {
            let mut state = CURTAIN_STATE.lock().unwrap_or_else(|p| p.into_inner());
            std::mem::take(&mut state.windows)
        };
        let mut windows = Vec::with_capacity(monitors.len());
        let mut result = Ok(());
        for &rect in monitors {
            let existing = remaining
                .iter()
                .position(|&hwnd| curtain_covers_monitor(hwnd, rect));
            let hwnd = if let Some(index) = existing {
                let hwnd = remaining.swap_remove(index);
                if !initial_enable {
                    reassert_curtain_topmost(hwnd);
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
                ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                reassert_curtain_topmost(hwnd);
                InvalidateRect(hwnd, null(), 0);
                UpdateWindow(hwnd);
            }
            if !curtain_covers_monitor(hwnd, rect) {
                destroy_curtain_window(hwnd);
                result = Err("could not verify privacy curtain coverage");
                continue;
            }
            windows.push(hwnd);
        }
        if result.is_err() {
            // Keep existing coverage until every current monitor has a replacement.
            windows.extend(remaining);
        } else {
            for hwnd in remaining {
                destroy_curtain_window(hwnd);
            }
        }
        let has_windows = !windows.is_empty();
        CURTAIN_STATE
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .windows = windows;
        // Only switch host IME to alphanumeric once when the privacy curtain turns on;
        // never override the user's host IME periodically on GUARD_TIMER_ID ticks.
        if has_windows && initial_enable {
            close_foreground_ime();
        }
        result
    }

    pub(super) fn curtain_status() -> PrivacyCurtainOutcome {
        let state = CURTAIN_STATE.lock().unwrap_or_else(|p| p.into_inner());
        state.generation.status(is_privacy_curtain_active())
    }

    fn stop_curtain_timers(hwnd: isize) {
        for id in [RESYNC_TIMER_ID, GUARD_TIMER_ID] {
            unsafe { KillTimer(hwnd, id) };
        }
    }

    fn enable_curtain(hwnd: isize, gen: u64) -> CurtainResult {
        if CURTAIN_STATE
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .generation
            .requested
            != gen
        {
            return Err("privacy curtain update was superseded");
        }
        let result = collect_privacy_monitors().and_then(|monitors| {
            if unsafe { SetTimer(hwnd, GUARD_TIMER_ID, GUARD_INTERVAL_MS, null()) } == 0 {
                return Err("could not monitor privacy curtain coverage");
            }
            sync_curtain_windows(&monitors, true)
        });
        if let Err(error) = result {
            cancel_curtain_gen(gen);
            return Err(error);
        }
        let outcome = {
            let mut state = CURTAIN_STATE.lock().unwrap_or_else(|p| p.into_inner());
            if !state.generation.apply(gen) {
                return Err("privacy curtain update was superseded");
            }
            set_curtain_active(true);
            state.generation.status(true)
        };
        install_foreground_hook();
        brightness::schedule_dim();
        Ok(outcome)
    }

    fn disable_curtain(hwnd: isize, gen: u64, guarded: bool) -> CurtainResult {
        {
            let mut state = CURTAIN_STATE.lock().unwrap_or_else(|p| p.into_inner());
            if !state.generation.disable(gen, guarded) {
                return if guarded {
                    Ok(state.generation.status(is_privacy_curtain_active()))
                } else {
                    Err("privacy curtain update was superseded")
                };
            }
            set_curtain_active(false);
        }
        uninstall_foreground_hook();
        stop_curtain_timers(hwnd);
        destroy_all_curtain_windows();
        brightness::schedule_restore();
        Ok(curtain_status())
    }

    fn resync_curtain() {
        let covered = collect_privacy_monitors()
            .and_then(|monitors| sync_curtain_windows(&monitors, false))
            .is_ok();
        set_curtain_active(covered);
    }

    pub(super) fn request_curtain_resync() {
        let hwnd = CURTAIN_STATE
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .cmd_hwnd;
        if hwnd != 0 && curtain_status().curtain_desired {
            unsafe {
                let _ = PostMessageW(hwnd, WM_APP_RESYNC, 0, 0);
            }
        }
    }

    fn run_command(hwnd: isize, action: CurtainAction, gen: u64) -> CurtainResult {
        match action {
            CurtainAction::Enable => enable_curtain(hwnd, gen),
            CurtainAction::Disable => disable_curtain(hwnd, gen, false),
            CurtainAction::DisableForGeneration => disable_curtain(hwnd, gen, true),
        }
    }

    unsafe extern "system" fn cmd_wnd_proc(
        hwnd: isize,
        msg: u32,
        wparam: usize,
        lparam: isize,
    ) -> isize {
        match msg {
            WM_APP_APPLY => {
                loop {
                    let pending = PENDING_WORKER_COMMANDS
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .pop_front();
                    let Some(cmd) = pending else { break };
                    let result = run_command(hwnd, cmd.action, cmd.gen);
                    if let Some(reply) = cmd.reply {
                        let _ = reply.send(result);
                    }
                }
                0
            }
            WM_APP_RESYNC => {
                if curtain_status().curtain_desired {
                    resync_curtain();
                }
                0
            }
            WM_APP_WORKSPACE_GUARD => {
                if WORKSPACE_GUARD_ACTIVE.load(Ordering::Acquire) {
                    install_workspace_hooks();
                    SetTimer(
                        hwnd,
                        WORKSPACE_GUARD_TIMER_ID,
                        WORKSPACE_GUARD_INTERVAL_MS,
                        null(),
                    );
                    SetTimer(
                        hwnd,
                        WORKSPACE_RESYNC_TIMER_ID,
                        WORKSPACE_RESYNC_DELAY_MS,
                        null(),
                    );
                } else {
                    uninstall_workspace_hooks();
                    stop_workspace_timers(hwnd);
                }
                0
            }
            WM_DISPLAYCHANGE => {
                if curtain_status().curtain_desired {
                    SetTimer(hwnd, RESYNC_TIMER_ID, 25, null());
                }
                if WORKSPACE_GUARD_ACTIVE.load(Ordering::Acquire) {
                    SetTimer(
                        hwnd,
                        WORKSPACE_RESYNC_TIMER_ID,
                        WORKSPACE_RESYNC_DELAY_MS,
                        null(),
                    );
                }
                if super::is_physical_display_excluded() {
                    super::notify_physical_exclusion_drift();
                }
                0
            }
            WM_TIMER if matches!(wparam, RESYNC_TIMER_ID | GUARD_TIMER_ID) => {
                let desired = curtain_status().curtain_desired;
                if wparam == RESYNC_TIMER_ID || !desired {
                    KillTimer(hwnd, wparam);
                }
                if desired {
                    resync_curtain();
                }
                0
            }
            WM_TIMER if matches!(wparam, WORKSPACE_RESYNC_TIMER_ID | WORKSPACE_GUARD_TIMER_ID) => {
                let active = WORKSPACE_GUARD_ACTIVE.load(Ordering::Acquire);
                if wparam == WORKSPACE_RESYNC_TIMER_ID || !active {
                    KillTimer(hwnd, wparam);
                }
                if active {
                    workspace_guard_sweep();
                    if wparam == WORKSPACE_RESYNC_TIMER_ID && curtain_status().curtain_desired {
                        resync_curtain();
                    }
                }
                0
            }
            WM_DESTROY => {
                uninstall_foreground_hook();
                uninstall_workspace_hooks();
                stop_curtain_timers(hwnd);
                stop_workspace_timers(hwnd);
                destroy_all_curtain_windows();
                brightness::restore_sync();
                0
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }

    pub(super) fn ensure_display_watcher_started() {
        let _ = worker_hwnd();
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
        CURTAIN_STATE
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .generation
            .request()
    }

    pub(super) fn cancel_curtain_gen(gen: u64) {
        let (hwnd, cleanup) = {
            let mut state = CURTAIN_STATE.lock().unwrap_or_else(|p| p.into_inner());
            (state.cmd_hwnd, state.generation.cancel(gen))
        };
        if let Some(gen) = cleanup.filter(|_| hwnd != 0) {
            let _ = post_command(
                hwnd,
                CurtainCommand {
                    action: CurtainAction::Disable,
                    gen,
                    reply: None,
                },
            );
        }
    }

    fn post_command(hwnd: isize, command: CurtainCommand) -> Result<(), &'static str> {
        // Keep the queue locked until posting succeeds so an earlier wake cannot take this command on failure.
        let mut pending = PENDING_WORKER_COMMANDS
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        pending.push_back(command);
        if unsafe { PostMessageW(hwnd, WM_APP_APPLY, 0, 0) } == 0 {
            pending.pop_back();
            return Err("could not dispatch privacy curtain command");
        }
        Ok(())
    }

    fn request_command(action: CurtainAction, gen: u64) -> CurtainResult {
        let hwnd = if matches!(action, CurtainAction::Enable) {
            worker_hwnd()?
        } else {
            let state = CURTAIN_STATE.lock().unwrap_or_else(|p| p.into_inner());
            if state.cmd_hwnd == 0 {
                return Ok(state.generation.status(is_privacy_curtain_active()));
            }
            state.cmd_hwnd
        };
        let (tx, rx) = mpsc::sync_channel(1);
        post_command(
            hwnd,
            CurtainCommand {
                action,
                gen,
                reply: Some(tx),
            },
        )?;
        rx.recv_timeout(COMMAND_TIMEOUT)
            .map_err(|_| "privacy curtain update was interrupted or timed out")?
    }

    pub(super) fn set_curtain(enable: bool, gen: u64) -> CurtainResult {
        if !enable {
            return request_command(CurtainAction::Disable, gen);
        }
        let result = request_command(CurtainAction::Enable, gen);
        if result.is_err() {
            cancel_curtain_gen(gen);
        }
        result
    }

    pub(super) fn request_guarded_disable(gen: u64) -> CurtainResult {
        request_command(CurtainAction::DisableForGeneration, gen)
    }

    pub(super) fn clear_curtain_sync() {
        if let Err(error) = set_curtain(false, bump_curtain_gen()) {
            eprintln!("清除 Windows 隐私遮罩失败: {error}");
        }
        brightness::restore_sync();
    }

    mod dpi_scale {
        use super::super::compute_dpi_scale_rel;
        use std::collections::HashMap;
        use std::mem::{size_of, zeroed};
        use std::sync::{Mutex, OnceLock};

        const ERROR_SUCCESS: i32 = 0;
        const ERROR_INSUFFICIENT_BUFFER: i32 = 122;
        const QDC_ONLY_ACTIVE_PATHS: u32 = 0x0000_0002;
        const SDC_USE_SUPPLIED_DISPLAY_CONFIG: u32 = 0x0000_0020;
        const SDC_APPLY: u32 = 0x0000_0080;
        const SDC_ALLOW_CHANGES: u32 = 0x0000_0400;
        const DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE: u32 = 1;
        const DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME: i32 = 2;
        const DISPLAYCONFIG_DEVICE_INFO_GET_DPI_SCALE: i32 = -3;
        const DISPLAYCONFIG_DEVICE_INFO_SET_DPI_SCALE: i32 = -4;

        #[repr(C)]
        #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
        struct Luid {
            low_part: u32,
            high_part: i32,
        }

        #[repr(C)]
        #[derive(Clone, Copy, Default)]
        struct DisplayConfigRational {
            numerator: u32,
            denominator: u32,
        }

        #[repr(C)]
        #[derive(Clone, Copy, Default)]
        struct DisplayConfigPathSourceInfo {
            adapter_id: Luid,
            id: u32,
            mode_info_idx: u32,
            status_flags: u32,
        }

        #[repr(C)]
        #[derive(Clone, Copy, Default)]
        struct DisplayConfigPathTargetInfo {
            adapter_id: Luid,
            id: u32,
            mode_info_idx: u32,
            output_technology: u32,
            rotation: u32,
            scaling: u32,
            refresh_rate: DisplayConfigRational,
            scan_line_ordering: u32,
            target_available: i32,
            status_flags: u32,
        }

        #[repr(C)]
        #[derive(Clone, Copy, Default)]
        struct DisplayConfigPathInfo {
            source_info: DisplayConfigPathSourceInfo,
            target_info: DisplayConfigPathTargetInfo,
            flags: u32,
        }

        #[repr(C)]
        #[derive(Clone, Copy)]
        pub(super) struct DisplayConfigModeInfo {
            pub(super) info_type: u32,
            id: u32,
            adapter_id: Luid,
            pub(super) payload: [u32; 12],
        }

        #[repr(C)]
        #[derive(Clone, Copy, Default)]
        struct DisplayConfigDeviceInfoHeader {
            kind: i32,
            size: u32,
            adapter_id: Luid,
            id: u32,
        }

        #[repr(C)]
        #[derive(Clone, Copy)]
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

        #[repr(C)]
        #[derive(Clone, Copy, Default)]
        struct DisplayConfigSourceDpiScaleGet {
            header: DisplayConfigDeviceInfoHeader,
            min_scale_rel: i32,
            cur_scale_rel: i32,
            max_scale_rel: i32,
        }

        #[repr(C)]
        #[derive(Clone, Copy, Default)]
        struct DisplayConfigSourceDpiScaleSet {
            header: DisplayConfigDeviceInfoHeader,
            scale_rel: i32,
        }

        #[link(name = "user32")]
        extern "system" {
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
            fn DisplayConfigGetDeviceInfo(request_packet: *mut DisplayConfigDeviceInfoHeader) -> i32;
            fn DisplayConfigSetDeviceInfo(set_packet: *const DisplayConfigDeviceInfoHeader) -> i32;
            fn SetDisplayConfig(
                num_path_array_elements: u32,
                path_array: *const DisplayConfigPathInfo,
                num_mode_info_array_elements: u32,
                mode_info_array: *const DisplayConfigModeInfo,
                flags: u32,
            ) -> i32;
        }

        static SAVED_ORIGINAL_DPI: OnceLock<Mutex<HashMap<(Luid, u32), i32>>> = OnceLock::new();

        fn saved_dpi_map() -> &'static Mutex<HashMap<(Luid, u32), i32>> {
            SAVED_ORIGINAL_DPI.get_or_init(|| Mutex::new(HashMap::new()))
        }

        fn wide_string(slice: &[u16]) -> String {
            String::from_utf16_lossy(slice.split(|&c| c == 0).next().unwrap_or_default())
        }

        fn query_active_paths() -> Result<(Vec<DisplayConfigPathInfo>, Vec<DisplayConfigModeInfo>), String> {
            for _ in 0..4 {
                let mut path_count = 0u32;
                let mut mode_count = 0u32;
                let status = unsafe {
                    GetDisplayConfigBufferSizes(
                        QDC_ONLY_ACTIVE_PATHS,
                        &mut path_count,
                        &mut mode_count,
                    )
                };
                if status != ERROR_SUCCESS {
                    return Err(format!("GetDisplayConfigBufferSizes 失败 ({status})"));
                }
                let mut paths = vec![DisplayConfigPathInfo::default(); path_count as usize];
                let mut modes = vec![unsafe { zeroed::<DisplayConfigModeInfo>() }; mode_count as usize];
                let status = unsafe {
                    QueryDisplayConfig(
                        QDC_ONLY_ACTIVE_PATHS,
                        &mut path_count,
                        paths.as_mut_ptr(),
                        &mut mode_count,
                        modes.as_mut_ptr(),
                        std::ptr::null_mut(),
                    )
                };
                if status == ERROR_INSUFFICIENT_BUFFER {
                    continue;
                }
                if status != ERROR_SUCCESS {
                    return Err(format!("QueryDisplayConfig 失败 ({status})"));
                }
                paths.truncate(path_count as usize);
                modes.truncate(mode_count as usize);
                return Ok((paths, modes));
            }
            Err("QueryDisplayConfig 缓冲区持续变化".into())
        }

        fn is_virtual_target(path: &DisplayConfigPathInfo) -> bool {
            let mut info: DisplayConfigTargetDeviceName = unsafe { zeroed() };
            info.header = DisplayConfigDeviceInfoHeader {
                kind: DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME,
                size: size_of::<DisplayConfigTargetDeviceName>() as u32,
                adapter_id: path.target_info.adapter_id,
                id: path.target_info.id,
            };
            let status = unsafe { DisplayConfigGetDeviceInfo(&mut info.header) };
            if status != ERROR_SUCCESS {
                return false;
            }
            let friendly = wide_string(&info.monitor_friendly_device_name).to_ascii_lowercase();
            let device_path = wide_string(&info.monitor_device_path).to_ascii_lowercase();
            friendly.contains("mtt1337")
                || friendly.contains("vdd by mtt")
                || friendly.contains("moonlightweb")
                || device_path.contains("mtt1337")
                || device_path.contains("mttvdd")
        }

        fn is_primary_source(path: &DisplayConfigPathInfo, modes: &[DisplayConfigModeInfo]) -> bool {
            let idx = path.source_info.mode_info_idx as usize;
            let Some(mode) = modes.get(idx) else {
                return false;
            };
            mode.info_type == DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE
                && mode.payload[3] as i32 == 0
                && mode.payload[4] as i32 == 0
        }

        fn get_source_dpi(adapter_id: Luid, source_id: u32) -> Result<DisplayConfigSourceDpiScaleGet, String> {
            let mut packet = DisplayConfigSourceDpiScaleGet {
                header: DisplayConfigDeviceInfoHeader {
                    kind: DISPLAYCONFIG_DEVICE_INFO_GET_DPI_SCALE,
                    size: size_of::<DisplayConfigSourceDpiScaleGet>() as u32,
                    adapter_id,
                    id: source_id,
                },
                ..Default::default()
            };
            let status = unsafe { DisplayConfigGetDeviceInfo(&mut packet.header) };
            if status != ERROR_SUCCESS {
                return Err(format!("读取显示器 DPI 失败 ({status})"));
            }
            Ok(packet)
        }

        fn set_source_dpi_rel(adapter_id: Luid, source_id: u32, scale_rel: i32) -> Result<(), String> {
            let packet = DisplayConfigSourceDpiScaleSet {
                header: DisplayConfigDeviceInfoHeader {
                    kind: DISPLAYCONFIG_DEVICE_INFO_SET_DPI_SCALE,
                    size: size_of::<DisplayConfigSourceDpiScaleSet>() as u32,
                    adapter_id,
                    id: source_id,
                },
                scale_rel,
            };
            let status = unsafe { DisplayConfigSetDeviceInfo(&packet.header) };
            if status != ERROR_SUCCESS {
                return Err(format!("设置显示器 DPI 失败 ({status})"));
            }
            Ok(())
        }

        pub(super) fn set_remote_dpi_scale(percent: u32) -> Result<u32, String> {
            let (paths, modes) = query_active_paths()?;
            let mut target_path = None;
            let mut target_is_virtual = false;
            for path in &paths {
                if is_virtual_target(path) {
                    target_path = Some(*path);
                    target_is_virtual = true;
                    break;
                }
            }
            if target_path.is_none() {
                target_path = paths
                    .iter()
                    .find(|path| is_primary_source(path, &modes))
                    .or_else(|| paths.first())
                    .copied();
            }
            let Some(path) = target_path else {
                return Err("未找到活动显示器".into());
            };
            let adapter_id = path.source_info.adapter_id;
            let source_id = path.source_info.id;
            let current = get_source_dpi(adapter_id, source_id)?;

            if percent == 0 {
                if !target_is_virtual {
                    let saved = saved_dpi_map()
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .remove(&(adapter_id, source_id));
                    if let Some(orig_rel) = saved {
                        let clamped = orig_rel.clamp(current.min_scale_rel, current.max_scale_rel);
                        set_source_dpi_rel(adapter_id, source_id, clamped)?;
                        let idx = (clamped - current.min_scale_rel)
                            .clamp(0, (super::super::DPI_SCALE_STEPS.len() - 1) as i32)
                            as usize;
                        return Ok(super::super::DPI_SCALE_STEPS[idx]);
                    }
                    return Ok(0);
                }
                let (rel, applied) = compute_dpi_scale_rel(0, current.min_scale_rel, current.max_scale_rel);
                if current.cur_scale_rel != rel {
                    set_source_dpi_rel(adapter_id, source_id, rel)?;
                }
                return Ok(applied);
            }

            if !target_is_virtual {
                saved_dpi_map()
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .entry((adapter_id, source_id))
                    .or_insert(current.cur_scale_rel);
            }
            let (rel, applied) = compute_dpi_scale_rel(percent, current.min_scale_rel, current.max_scale_rel);
            if current.cur_scale_rel != rel {
                set_source_dpi_rel(adapter_id, source_id, rel)?;
            }
            Ok(applied)
        }

        pub(super) fn restore_remote_dpi_scales() {
            let entries: Vec<_> = saved_dpi_map()
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .drain()
                .collect();
            for ((adapter_id, source_id), orig_rel) in entries {
                if let Ok(current) = get_source_dpi(adapter_id, source_id) {
                    let clamped = orig_rel.clamp(current.min_scale_rel, current.max_scale_rel);
                    if current.cur_scale_rel != clamped {
                        let _ = set_source_dpi_rel(adapter_id, source_id, clamped);
                    }
                }
            }
        }

        pub(super) fn shift_source_positions_for_primary(
            modes: &mut [DisplayConfigModeInfo],
            target_mode_idx: usize,
        ) -> Option<(i32, i32)> {
            let target = modes.get(target_mode_idx)?;
            if target.info_type != DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE {
                return None;
            }
            let dx = target.payload[3] as i32;
            let dy = target.payload[4] as i32;
            if dx == 0 && dy == 0 {
                return Some((0, 0));
            }
            for mode in modes.iter_mut() {
                if mode.info_type == DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE {
                    let x = (mode.payload[3] as i32).wrapping_sub(dx);
                    let y = (mode.payload[4] as i32).wrapping_sub(dy);
                    mode.payload[3] = x as u32;
                    mode.payload[4] = y as u32;
                }
            }
            Some((dx, dy))
        }

        pub(super) fn ensure_virtual_display_primary() -> Result<bool, String> {
            let (paths, mut modes) = query_active_paths()?;
            let Some(vdd_path) = paths.iter().find(|path| is_virtual_target(path)) else {
                return Ok(false);
            };
            let idx = vdd_path.source_info.mode_info_idx as usize;
            let Some((dx, dy)) = shift_source_positions_for_primary(&mut modes, idx) else {
                return Ok(false);
            };
            if dx == 0 && dy == 0 {
                // Already primary at (0, 0) — avoid touching SetDisplayConfig unnecessarily.
                return Ok(false);
            }
            // Keep ALL active paths (including physical DP/USB-C monitors) attached so they never
            // lose signal and enter DP Deep Sleep; never pass SDC_SAVE_TO_DATABASE.
            let status = unsafe {
                SetDisplayConfig(
                    paths.len() as u32,
                    paths.as_ptr(),
                    modes.len() as u32,
                    modes.as_ptr(),
                    SDC_APPLY | SDC_USE_SUPPLIED_DISPLAY_CONFIG | SDC_ALLOW_CHANGES,
                )
            };
            if status != ERROR_SUCCESS {
                return Err(format!("将虚拟屏设为主显示器失败 ({status})"));
            }
            std::thread::sleep(std::time::Duration::from_millis(120));
            Ok(true)
        }

        #[cfg(test)]
        pub(super) fn assert_layouts() {
            assert_eq!(size_of::<DisplayConfigPathInfo>(), 72);
            assert_eq!(size_of::<DisplayConfigModeInfo>(), 64);
            assert_eq!(size_of::<DisplayConfigDeviceInfoHeader>(), 20);
            assert_eq!(size_of::<DisplayConfigTargetDeviceName>(), 420);
            assert_eq!(size_of::<DisplayConfigSourceDpiScaleGet>(), 32);
            assert_eq!(size_of::<DisplayConfigSourceDpiScaleSet>(), 24);
        }
    }

    pub(super) fn set_remote_dpi_scale(percent: u32) -> Result<u32, String> {
        dpi_scale::set_remote_dpi_scale(percent)
    }

    pub(super) fn restore_remote_dpi_scales() {
        dpi_scale::restore_remote_dpi_scales();
    }

    pub(super) fn pulse_display_keep_awake() {
        unsafe {
            // Non-continuous pulse resets Windows' display idle timeout safely across worker threads.
            let _ = SetThreadExecutionState(ES_DISPLAY_REQUIRED | ES_SYSTEM_REQUIRED);
        }
    }

    fn fit_rect_into_work_area(win_rect: Rect, src_work: Rect, dst_work: Rect) -> Rect {
        let dst_w = (dst_work.right - dst_work.left).max(1);
        let dst_h = (dst_work.bottom - dst_work.top).max(1);
        let min_w = 160.min(dst_w);
        let min_h = 120.min(dst_h);
        let win_w = (win_rect.right - win_rect.left).clamp(min_w, dst_w);
        let win_h = (win_rect.bottom - win_rect.top).clamp(min_h, dst_h);
        let rel_x = win_rect.left.saturating_sub(src_work.left);
        let rel_y = win_rect.top.saturating_sub(src_work.top);
        let max_left = (dst_work.right - win_w).max(dst_work.left);
        let max_top = (dst_work.bottom - win_h).max(dst_work.top);
        let left = dst_work.left.saturating_add(rel_x).clamp(dst_work.left, max_left);
        let top = dst_work.top.saturating_add(rel_y).clamp(dst_work.top, max_top);
        Rect {
            left,
            top,
            right: left + win_w,
            bottom: top + win_h,
        }
    }

    fn should_skip_relocate_class(class_name: &str) -> bool {
        matches!(
            class_name,
            "Shell_TrayWnd"
                | "Shell_SecondaryTrayWnd"
                | "Progman"
                | "WorkerW"
                | "NotifyIconOverflowWindow"
                | "TopLevelWindowForOverflowXamlIsland"
                | "DV2ControlHost"
                | "HomeLookPrivacyCurtain"
                | "HomeLookPrivacyCmd"
                | "IME"
                | "MSCTFIME UI"
                | "MsgrIMEWindowClass"
                | "EdgeUiInputTopWndClass"
                | "Windows.UI.Core.CoreWindow"
        )
    }

    enum RelocateOutcome {
        Skipped,
        Moved,
        AccessDenied(Rect),
    }

    fn dragged_hwnd() -> isize {
        let mut info: GuiThreadInfo = unsafe { std::mem::zeroed() };
        info.cb_size = std::mem::size_of::<GuiThreadInfo>() as u32;
        if unsafe { GetGUIThreadInfo(0, &mut info) } != 0 && (info.flags & GUI_INMOVESIZE) != 0 {
            if info.hwnd_move_size != 0 {
                return info.hwnd_move_size;
            }
            return info.hwnd_capture;
        }
        0
    }

    fn last_error_is_access_denied() -> bool {
        std::io::Error::last_os_error().raw_os_error() == Some(ERROR_ACCESS_DENIED)
    }

    struct RelocateCtx {
        monitors: Vec<ActiveMonitorInfo>,
        vdd: ActiveMonitorInfo,
        drag_hwnd: isize,
        moved: usize,
        access_denied: Vec<(isize, Rect)>,
    }

    fn rect_center_in(rect: Rect, bounds: Rect) -> bool {
        let cx = rect.left + (rect.right - rect.left) / 2;
        let cy = rect.top + (rect.bottom - rect.top) / 2;
        cx >= bounds.left && cx < bounds.right && cy >= bounds.top && cy < bounds.bottom
    }

    unsafe fn relocate_single_window(
        hwnd: isize,
        monitors: &[ActiveMonitorInfo],
        vdd: &ActiveMonitorInfo,
        drag_hwnd: isize,
    ) -> RelocateOutcome {
        if drag_hwnd != 0 && hwnd == drag_hwnd {
            return RelocateOutcome::Skipped;
        }
        if IsWindowVisible(hwnd) == 0 {
            return RelocateOutcome::Skipped;
        }
        let ex_style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
        if ex_style & (WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE) != 0 {
            return RelocateOutcome::Skipped;
        }
        let mut cloaked: u32 = 0;
        if DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            (&mut cloaked as *mut u32).cast(),
            std::mem::size_of::<u32>() as u32,
        ) == 0
            && cloaked != 0
        {
            return RelocateOutcome::Skipped;
        }
        let mut cls_buf = [0u16; 128];
        let cls_len = GetClassNameW(hwnd, cls_buf.as_mut_ptr(), cls_buf.len() as i32);
        if cls_len > 0 {
            let class_name = String::from_utf16_lossy(&cls_buf[..cls_len as usize]);
            if should_skip_relocate_class(&class_name) {
                return RelocateOutcome::Skipped;
            }
        }
        if IsIconic(hwnd) != 0 {
            let mut wp: WindowPlacement = std::mem::zeroed();
            wp.length = std::mem::size_of::<WindowPlacement>() as u32;
            if GetWindowPlacement(hwnd, &mut wp) != 0
                && wp.normal_position.right > wp.normal_position.left
                && wp.normal_position.bottom > wp.normal_position.top
                && !rect_center_in(wp.normal_position, vdd.rect)
            {
                let orig = wp.normal_position;
                let src_work = monitors
                    .iter()
                    .find(|m| !m.is_virtual && rect_center_in(orig, m.rect))
                    .map(|m| m.work)
                    .unwrap_or(orig);
                wp.normal_position = fit_rect_into_work_area(orig, src_work, vdd.work);
                wp.show_cmd = SW_SHOWMINIMIZED;
                if SetWindowPlacement(hwnd, &wp) != 0 {
                    return RelocateOutcome::Moved;
                }
                if last_error_is_access_denied() {
                    return RelocateOutcome::AccessDenied(orig);
                }
            }
            return RelocateOutcome::Skipped;
        }

        let mut rect = Rect::default();
        if GetWindowRect(hwnd, &mut rect) == 0
            || rect.right <= rect.left
            || rect.bottom <= rect.top
        {
            return RelocateOutcome::Skipped;
        }
        let hmon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        if hmon == vdd.hmonitor {
            return RelocateOutcome::Skipped;
        }
        let src_work = monitors
            .iter()
            .find(|m| m.hmonitor == hmon)
            .map(|m| m.work)
            .unwrap_or(rect);

        if IsZoomed(hwnd) != 0 {
            let mut wp: WindowPlacement = std::mem::zeroed();
            wp.length = std::mem::size_of::<WindowPlacement>() as u32;
            if GetWindowPlacement(hwnd, &mut wp) != 0 {
                wp.normal_position =
                    fit_rect_into_work_area(wp.normal_position, src_work, vdd.work);
                wp.show_cmd = SW_SHOWNOACTIVATE as u32;
                if SetWindowPlacement(hwnd, &wp) != 0 {
                    wp.show_cmd = SW_SHOWMAXIMIZED;
                    let _ = SetWindowPlacement(hwnd, &wp);
                    return RelocateOutcome::Moved;
                }
                if last_error_is_access_denied() {
                    return RelocateOutcome::AccessDenied(rect);
                }
            }
            return RelocateOutcome::Skipped;
        }

        let target = fit_rect_into_work_area(rect, src_work, vdd.work);
        if SetWindowPos(
            hwnd,
            0,
            target.left,
            target.top,
            target.right - target.left,
            target.bottom - target.top,
            SWP_NOZORDER | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS,
        ) != 0
        {
            return RelocateOutcome::Moved;
        }
        if last_error_is_access_denied() {
            return RelocateOutcome::AccessDenied(rect);
        }
        RelocateOutcome::Skipped
    }

    unsafe extern "system" fn relocate_window_proc(hwnd: isize, lparam: isize) -> i32 {
        let ctx = &mut *(lparam as *mut RelocateCtx);
        match relocate_single_window(hwnd, &ctx.monitors, &ctx.vdd, ctx.drag_hwnd) {
            RelocateOutcome::Moved => ctx.moved += 1,
            RelocateOutcome::AccessDenied(rect) => ctx.access_denied.push((hwnd, rect)),
            RelocateOutcome::Skipped => {}
        }
        1
    }

    fn relocate_windows_to_virtual_display_detailed() -> Result<(usize, Vec<(isize, Rect)>), String>
    {
        let monitors = collect_active_monitors().map_err(str::to_string)?;
        let Some(vdd) = monitors.iter().find(|m| m.is_virtual).cloned() else {
            return Ok((0, Vec::new()));
        };
        if monitors.iter().all(|m| m.is_virtual) {
            return Ok((0, Vec::new()));
        }
        let mut ctx = RelocateCtx {
            monitors,
            vdd,
            drag_hwnd: dragged_hwnd(),
            moved: 0,
            access_denied: Vec::new(),
        };
        unsafe {
            let _ = EnumWindows(
                relocate_window_proc,
                (&mut ctx as *mut RelocateCtx) as isize,
            );
        }
        ctx.access_denied.sort_by_key(|&(hwnd, _)| hwnd);
        Ok((ctx.moved, ctx.access_denied))
    }

    fn dispatch_elevated_relocate_if_needed(mut denied: Vec<(isize, Rect)>, sync_call: bool) {
        if cfg!(test) || denied.is_empty() {
            return;
        }
        let Some(lease_id) = WORKSPACE_GUARD_LEASE
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
        else {
            return;
        };
        denied.sort_by_key(|&(hwnd, _)| hwnd);
        let allowed = ELEVATED_RELOCATE_LIMITER
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .try_begin(Instant::now(), &denied);
        if !allowed {
            return;
        }
        let run = move || {
            if let Err(error) = crate::vdd_client::relocate_windows(lease_id) {
                eprintln!("提权虚拟屏窗口迁移失败: {error}");
            }
            ELEVATED_RELOCATE_LIMITER
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .finish();
        };
        if sync_call {
            run();
        } else if std::thread::Builder::new()
            .name("homelook-vdd-relocate".to_string())
            .spawn(run)
            .is_err()
        {
            ELEVATED_RELOCATE_LIMITER
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .finish();
        }
    }

    pub(super) fn prepare_virtual_workspace() -> Result<usize, String> {
        let _ = dpi_scale::ensure_virtual_display_primary()?;
        let (moved, denied) = relocate_windows_to_virtual_display_detailed()?;
        if !denied.is_empty() {
            dispatch_elevated_relocate_if_needed(denied, true);
        }
        if curtain_status().curtain_desired {
            request_curtain_resync();
        }
        Ok(moved)
    }

    pub(super) fn set_window_opacity(window: &WebviewWindow, alpha: f64) -> Result<(), String> {
        let hwnd = window.hwnd().map_err(|e| e.to_string())?.0 as isize;
        unsafe {
            let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
            if alpha >= 0.995 {
                if ex & WS_EX_LAYERED != 0 {
                    SetLayeredWindowAttributes(hwnd, 0, 255, LWA_ALPHA);
                    SetWindowLongPtrW(hwnd, GWL_EXSTYLE, (ex & !WS_EX_LAYERED) as isize);
                }
            } else {
                if ex & WS_EX_LAYERED == 0 {
                    SetWindowLongPtrW(hwnd, GWL_EXSTYLE, (ex | WS_EX_LAYERED) as isize);
                }
                let byte = (alpha * 255.0).round().clamp(90.0, 255.0) as u8;
                SetLayeredWindowAttributes(hwnd, 0, byte, LWA_ALPHA);
            }
        }
        Ok(())
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn dpi_scale_structs_and_relative_math_are_exact() {
            dpi_scale::assert_layouts();
            assert_eq!(std::mem::size_of::<MonitorInfoExW>(), 104);
            assert_eq!(std::mem::size_of::<DisplayDeviceW>(), 840);
            assert_eq!(std::mem::size_of::<WindowPlacement>(), 44);
            #[cfg(target_pointer_width = "64")]
            assert_eq!(std::mem::size_of::<GuiThreadInfo>(), 72);
            assert_eq!(super::super::compute_dpi_scale_rel(125, -4, 2), (-3, 125));
            assert_eq!(super::super::compute_dpi_scale_rel(100, -4, 2), (-4, 100));
            assert_eq!(super::super::compute_dpi_scale_rel(200, -4, 2), (0, 200));
            assert_eq!(super::super::compute_dpi_scale_rel(0, -4, 2), (0, 200));
            assert_eq!(super::super::compute_dpi_scale_rel(250, 0, 3), (3, 175));
            assert_eq!(super::super::compute_dpi_scale_rel(150, -2, 2), (0, 150));
        }

        #[test]
        fn privacy_curtain_covers_only_physical_monitors_when_virtual_display_is_active() {
            let phys = ActiveMonitorInfo {
                hmonitor: 1,
                rect: Rect { left: -3840, top: 0, right: 0, bottom: 2160 },
                work: Rect { left: -3840, top: 0, right: 0, bottom: 2112 },
                is_primary: false,
                is_virtual: false,
                device_name: r"\\.\DISPLAY1".to_string(),
            };
            let vdd = ActiveMonitorInfo {
                hmonitor: 2,
                rect: Rect { left: 0, top: 0, right: 3024, bottom: 1898 },
                work: Rect { left: 0, top: 0, right: 3024, bottom: 1850 },
                is_primary: true,
                is_virtual: true,
                device_name: r"\\.\DISPLAY37".to_string(),
            };
            assert_eq!(
                select_privacy_monitor_rects(&[phys.clone(), vdd.clone()]),
                vec![phys.rect]
            );
            assert_eq!(select_privacy_monitor_rects(&[vdd]), Vec::<Rect>::new());
            assert_eq!(select_privacy_monitor_rects(&[phys.clone()]), vec![phys.rect]);

            let backup = brightness::WindowsBrightnessBackup {
                lcd: Some(brightness::LcdBrightness { policy: 2, ac: 50, dc: 50 }),
                ddc: vec![brightness::DdcEntry {
                    device_name: r"\\.\DISPLAY1".to_string(),
                    monitor_index: 0,
                    brightness: 90,
                }],
            };
            let encoded = serde_json::to_vec(&backup).unwrap();
            let decoded: brightness::WindowsBrightnessBackup =
                serde_json::from_slice(&encoded).unwrap();
            assert_eq!(decoded, backup);
        }

        #[test]
        fn fit_rect_clamps_and_relocates_windows_into_virtual_work_area() {
            let src_work = Rect { left: -3840, top: 0, right: 0, bottom: 2112 };
            let dst_work = Rect { left: 0, top: 0, right: 3024, bottom: 1850 };
            let normal = Rect { left: -3640, top: 100, right: -1640, bottom: 1300 };
            assert_eq!(
                fit_rect_into_work_area(normal, src_work, dst_work),
                Rect { left: 200, top: 100, right: 2200, bottom: 1300 }
            );
            let oversized = Rect { left: -3800, top: 20, right: -100, bottom: 2050 };
            assert_eq!(
                fit_rect_into_work_area(oversized, src_work, dst_work),
                Rect { left: 0, top: 0, right: 3024, bottom: 1850 }
            );
        }

        #[test]
        fn elevated_relocate_limiter_debounces_and_caps_retries() {
            let mut limiter = ElevatedRelocateLimiter::new();
            let t0 = Instant::now();
            let sig_a = [(101isize, Rect { left: -3840, top: 0, right: -1920, bottom: 1213 })];
            let sig_b = [(202isize, Rect { left: -3200, top: 100, right: -2000, bottom: 900 })];

            assert!(!limiter.try_begin(t0, &[]));
            assert!(limiter.try_begin(t0, &sig_a));
            // Rejects concurrent dispatch while in flight.
            assert!(!limiter.try_begin(t0 + Duration::from_secs(10), &sig_b));
            limiter.finish();
            // Rejects same signature before SAME_SIG_COOLDOWN.
            assert!(!limiter.try_begin(t0 + Duration::from_millis(500), &sig_a));
            // Allows second retry for same signature after SAME_SIG_COOLDOWN.
            assert!(limiter.try_begin(t0 + Duration::from_secs(4), &sig_a));
            limiter.finish();
            // Caps retries for an immutable stubborn window.
            assert!(!limiter.try_begin(t0 + Duration::from_secs(20), &sig_a));
            // Allows immediate dispatch (after NEW_SIG_COOLDOWN) when a different window appears.
            assert!(limiter.try_begin(t0 + Duration::from_secs(5), &sig_b));
            limiter.reset();
            assert!(limiter.try_begin(t0 + Duration::from_secs(5), &sig_a));
        }

        #[test]
        fn shift_source_positions_moves_virtual_display_to_origin() {
            let mut modes = vec![
                unsafe { std::mem::zeroed::<dpi_scale::DisplayConfigModeInfo>() },
                unsafe { std::mem::zeroed::<dpi_scale::DisplayConfigModeInfo>() },
            ];
            modes[0].info_type = 1;
            modes[0].payload[3] = 0;
            modes[0].payload[4] = 0;
            modes[1].info_type = 1;
            modes[1].payload[3] = 3840;
            modes[1].payload[4] = 120;

            assert_eq!(
                dpi_scale::shift_source_positions_for_primary(&mut modes, 1),
                Some((3840, 120))
            );
            assert_eq!(modes[1].payload[3] as i32, 0);
            assert_eq!(modes[1].payload[4] as i32, 0);
            assert_eq!(modes[0].payload[3] as i32, -3840);
            assert_eq!(modes[0].payload[4] as i32, -120);
            // Calling again is a no-op once already at origin.
            assert_eq!(
                dpi_scale::shift_source_positions_for_primary(&mut modes, 1),
                Some((0, 0))
            );
        }

        #[test]
        fn windows_cover_every_active_monitor_and_exclude_capture() {
            struct Cleanup;
            impl Drop for Cleanup {
                fn drop(&mut self) {
                    clear_curtain_sync();
                }
            }
            let _cleanup = Cleanup;
            let gen = bump_curtain_gen();
            let status = set_curtain(true, gen).unwrap();
            assert!(status.curtain_active);
            assert_eq!(status.privacy_gen, gen);
            let monitors = collect_monitors().unwrap();
            assert!(!monitors.is_empty());
            {
                let state = CURTAIN_STATE.lock().unwrap();
                assert_eq!(state.windows.len(), monitors.len());
                for monitor in monitors {
                    assert!(state
                        .windows
                        .iter()
                        .any(|&hwnd| curtain_covers_monitor(hwnd, monitor)));
                }
            }
            assert_eq!(request_guarded_disable(gen + 1).unwrap(), status);
            assert!(!request_guarded_disable(gen).unwrap().curtain_active);
            assert!(CURTAIN_STATE.lock().unwrap().windows.is_empty());
        }
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use super::{
        brightness_backup_path, is_privacy_curtain_active, set_curtain_active, CurtainGeneration,
        PrivacyCurtainOutcome, APP_HANDLE,
    };
    use std::ffi::{c_char, c_int, c_void, CStr};
    use std::path::Path;
    use std::ptr::null_mut;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Mutex, Once, OnceLock};
    use tauri::{AppHandle, WebviewWindow};
    use tokio::sync::oneshot;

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

    static GENERATION: Mutex<CurtainGeneration> = Mutex::new(CurtainGeneration::new());
    static CURTAIN_WINDOWS: Mutex<Vec<usize>> = Mutex::new(Vec::new());
    static RECONFIG_REGISTERED: Once = Once::new();
    static REFRESH_QUEUED: AtomicBool = AtomicBool::new(false);
    const NS_WINDOW_SHARING_NONE: usize = 0;

    #[link(name = "AppKit", kind = "framework")]
    extern "C" {}

    #[link(name = "VideoToolbox", kind = "framework")]
    extern "C" {
        fn VTIsHardwareDecodeSupported(codec_type: u32) -> u8;
    }

    pub(super) fn probe_hardware_decoders() -> super::HardwareDecoderSupport {
        let av1 = unsafe { VTIsHardwareDecodeSupported(u32::from_be_bytes(*b"av01")) != 0 };
        let hevc = unsafe { VTIsHardwareDecodeSupported(u32::from_be_bytes(*b"hvc1")) != 0 };
        let h264 = unsafe { VTIsHardwareDecodeSupported(u32::from_be_bytes(*b"avc1")) != 0 };
        super::HardwareDecoderSupport {
            av1: Some(av1),
            hevc: Some(hevc),
            h264: Some(h264),
        }
    }

    #[link(name = "CoreGraphics", kind = "framework")]
    extern "C" {
        fn CGDisplayRegisterReconfigurationCallback(
            callback: unsafe extern "C" fn(u32, u32, *mut c_void),
            user_info: *mut c_void,
        ) -> i32;
        fn CGGetOnlineDisplayList(
            max_displays: u32,
            online_displays: *mut u32,
            display_count: *mut u32,
        ) -> i32;
    }

    extern "C" {
        fn dlopen(path: *const c_char, mode: c_int) -> *mut c_void;
        fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
    }

    #[link(name = "objc")]
    extern "C" {
        fn objc_getClass(name: *const c_char) -> Id;
        fn sel_registerName(name: *const c_char) -> Sel;
        fn objc_msgSend();
        #[cfg(target_arch = "x86_64")]
        fn objc_msgSend_stret();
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
            f(
                rect.as_mut_ptr(),
                object,
                sel_registerName(selector.as_ptr()),
            );
            rect.assume_init()
        }
    }

    unsafe fn is_virtual_screen(screen: Id) -> bool {
        let sel = sel_registerName(c"localizedName".as_ptr());
        if send!(screen, c"respondsToSelector:", sel => Sel; ObjcBool) == false as ObjcBool {
            return false;
        }
        let name_obj = send!(screen, c"localizedName"; Id);
        if name_obj.is_null() {
            return false;
        }
        let utf8 = send!(name_obj, c"UTF8String"; *const c_char);
        if utf8.is_null() {
            return false;
        }
        let name = CStr::from_ptr(utf8).to_string_lossy().to_ascii_lowercase();
        name.contains("moonlightweb") || name.contains("virtual")
    }

    mod brightness {
        use super::{
            brightness_backup_path, dlopen, dlsym, is_privacy_curtain_active,
            CGGetOnlineDisplayList,
        };
        use serde::{Deserialize, Serialize};
        use std::ffi::c_int;
        use std::path::Path;
        use std::sync::{Mutex, OnceLock};

        const RTLD_LAZY: c_int = 1;

        #[derive(Clone, Copy)]
        struct DisplayServicesApi {
            get: unsafe extern "C" fn(u32, *mut f32) -> i32,
            set: unsafe extern "C" fn(u32, f32) -> i32,
        }

        #[derive(Clone, Debug, Default, Serialize, Deserialize)]
        struct MacBrightnessBackup {
            displays: Vec<(u32, f32)>,
        }

        static API: OnceLock<Option<DisplayServicesApi>> = OnceLock::new();
        static OP_LOCK: Mutex<()> = Mutex::new(());
        static SAVED: Mutex<Option<MacBrightnessBackup>> = Mutex::new(None);

        fn api() -> Option<DisplayServicesApi> {
            *API.get_or_init(|| unsafe {
                let path =
                    c"/System/Library/PrivateFrameworks/DisplayServices.framework/DisplayServices";
                let handle = dlopen(path.as_ptr(), RTLD_LAZY);
                if handle.is_null() {
                    return None;
                }
                let get_sym = dlsym(handle, c"DisplayServicesGetBrightness".as_ptr());
                let set_sym = dlsym(handle, c"DisplayServicesSetBrightness".as_ptr());
                if get_sym.is_null() || set_sym.is_null() {
                    return None;
                }
                Some(DisplayServicesApi {
                    get: std::mem::transmute(get_sym),
                    set: std::mem::transmute(set_sym),
                })
            })
        }

        fn online_displays() -> Vec<u32> {
            let mut ids = [0u32; 16];
            let mut count = 0u32;
            let err = unsafe {
                CGGetOnlineDisplayList(ids.len() as u32, ids.as_mut_ptr(), &mut count)
            };
            if err != 0 {
                return Vec::new();
            }
            ids[..(count as usize).min(ids.len())].to_vec()
        }

        fn apply_restore(api: DisplayServicesApi, backup: &MacBrightnessBackup) {
            for &(display_id, level) in &backup.displays {
                let clamped = level.clamp(0.05, 1.0);
                unsafe {
                    let _ = (api.set)(display_id, clamped);
                }
            }
        }

        pub(super) fn dim_for_privacy() {
            if cfg!(test) {
                return;
            }
            let Some(api) = api() else {
                return;
            };
            let _guard = OP_LOCK.lock().unwrap_or_else(|p| p.into_inner());
            if !is_privacy_curtain_active() {
                return;
            }
            if let Some(existing) = SAVED.lock().unwrap_or_else(|p| p.into_inner()).clone() {
                // Re-enforce 0.0 nits after display mode/mirror reconfigurations without
                // clobbering the user's pre-privacy brightness backup.
                for &(display_id, _) in &existing.displays {
                    unsafe {
                        let _ = (api.set)(display_id, 0.0);
                    }
                }
                return;
            }
            let mut entries = Vec::new();
            for display_id in online_displays() {
                let mut current = 0.0f32;
                let rc = unsafe { (api.get)(display_id, &mut current) };
                if rc == 0 && current.is_finite() && current > 0.01 {
                    entries.push((display_id, current.clamp(0.05, 1.0)));
                }
            }
            if entries.is_empty() {
                return;
            }
            let backup = MacBrightnessBackup { displays: entries };
            if let Some(path) = brightness_backup_path() {
                if let Ok(bytes) = serde_json::to_vec(&backup) {
                    let _ = std::fs::write(path, bytes);
                }
            }
            *SAVED.lock().unwrap_or_else(|p| p.into_inner()) = Some(backup.clone());
            for &(display_id, _) in &backup.displays {
                unsafe {
                    let _ = (api.set)(display_id, 0.0);
                }
            }
        }

        pub(super) fn restore_sync() {
            if cfg!(test) {
                return;
            }
            let _guard = OP_LOCK.lock().unwrap_or_else(|p| p.into_inner());
            let mut backup = SAVED.lock().unwrap_or_else(|p| p.into_inner()).take();
            if backup.is_none() {
                if let Some(path) = brightness_backup_path() {
                    if let Ok(bytes) = std::fs::read(&path) {
                        backup = serde_json::from_slice::<MacBrightnessBackup>(&bytes).ok();
                    }
                }
            }
            if let (Some(api), Some(backup)) = (api(), backup) {
                apply_restore(api, &backup);
            }
            if let Some(path) = brightness_backup_path() {
                let _ = std::fs::remove_file(path);
            }
        }

        pub(super) fn recover_from_disk(path: &Path) {
            if cfg!(test) {
                let _ = std::fs::remove_file(path);
                return;
            }
            let _guard = OP_LOCK.lock().unwrap_or_else(|p| p.into_inner());
            if let Ok(bytes) = std::fs::read(path) {
                if let (Some(api), Ok(backup)) = (api(), serde_json::from_slice(&bytes)) {
                    apply_restore(api, &backup);
                }
            }
            let _ = std::fs::remove_file(path);
        }
    }

    pub(super) fn recover_brightness_from_disk(path: &Path) {
        brightness::recover_from_disk(path);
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

    pub(super) fn curtain_status() -> PrivacyCurtainOutcome {
        GENERATION
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .status(is_privacy_curtain_active())
    }

    unsafe fn release_curtain_windows(handles: Vec<usize>) {
        for ptr in handles {
            let ns_window = ptr as Id;
            if !ns_window.is_null() {
                send!(ns_window, c"orderOut:", null_mut() => Id; ());
                send!(ns_window, c"close"; ());
                send!(ns_window, c"release"; ());
            }
        }
    }

    unsafe fn create_native_black_curtain(frame: Rect) -> Result<usize, &'static str> {
        let win_cls = objc_getClass(c"NSWindow".as_ptr());
        let allocated = send!(win_cls, c"alloc"; Id);
        if allocated.is_null() {
            return Err("could not allocate macOS privacy curtain");
        }
        // NSWindowStyleMaskBorderless = 0, NSBackingStoreBuffered = 2
        let ns_window = send!(
            allocated,
            c"initWithContentRect:styleMask:backing:defer:",
            frame => Rect,
            0usize => usize,
            2usize => usize,
            false as ObjcBool => ObjcBool;
            Id
        );
        if ns_window.is_null() {
            return Err("could not create macOS privacy curtain");
        }
        let color_class = objc_getClass(c"NSColor".as_ptr());
        let black = send!(color_class, c"blackColor"; Id);
        send!(ns_window, c"setReleasedWhenClosed:", false as ObjcBool => ObjcBool; ());
        send!(ns_window, c"setOpaque:", true as ObjcBool => ObjcBool; ());
        send!(ns_window, c"setHasShadow:", false as ObjcBool => ObjcBool; ());
        send!(ns_window, c"setBackgroundColor:", black => Id; ());
        send!(ns_window, c"setSharingType:", NS_WINDOW_SHARING_NONE => usize; ());
        send!(ns_window, c"setIgnoresMouseEvents:", true as ObjcBool => ObjcBool; ());
        send!(ns_window, c"setLevel:", 1000 => isize; ());
        send!(ns_window, c"setCollectionBehavior:", (1 << 0) | (1 << 4) | (1 << 8) => usize; ());
        send!(ns_window, c"orderFrontRegardless"; ());
        Ok(ns_window as usize)
    }

    fn sync_curtain_windows(gen: u64, initial_enable: bool) -> Result<(), &'static str> {
        let new_handles = unsafe {
            let class = objc_getClass(c"NSScreen".as_ptr());
            let screens = send!(class, c"screens"; Id);
            let count = send!(screens, c"count"; usize);
            if count == 0 {
                return Err("could not enumerate macOS monitors");
            }
            let all_screens: Vec<Id> = (0..count)
                .map(|index| send!(screens, c"objectAtIndex:", index => usize; Id))
                .collect();
            let physical_screens: Vec<Id> = all_screens
                .iter()
                .copied()
                .filter(|&screen| !is_virtual_screen(screen))
                .collect();
            let targets = if physical_screens.is_empty() {
                all_screens
            } else {
                physical_screens
            };
            let mut created = Vec::with_capacity(targets.len());
            for screen in targets {
                let frame = rect(screen, c"frame");
                match create_native_black_curtain(frame) {
                    Ok(handle) => created.push(handle),
                    Err(error) => {
                        release_curtain_windows(created);
                        return Err(error);
                    }
                }
            }
            created
        };

        let current = {
            let mut state = GENERATION.lock().unwrap_or_else(|p| p.into_inner());
            if initial_enable {
                state.apply(gen)
            } else {
                state.applied == gen
            }
        };
        if !current {
            unsafe {
                release_curtain_windows(new_handles);
            }
            return Err("privacy curtain update was superseded");
        }
        let previous = {
            let mut guard = CURTAIN_WINDOWS.lock().unwrap_or_else(|p| p.into_inner());
            std::mem::replace(&mut *guard, new_handles)
        };
        unsafe {
            release_curtain_windows(previous);
        }
        set_curtain_active(true);
        brightness::dim_for_privacy();
        Ok(())
    }

    unsafe extern "C" fn display_reconfig_cb(_display: u32, flags: u32, _user: *mut c_void) {
        // kCGDisplayBeginConfigurationFlag == 1; react only after reconfiguration finishes.
        if flags & 1 != 0 || !curtain_status().curtain_desired {
            return;
        }
        if REFRESH_QUEUED.swap(true, Ordering::AcqRel) {
            return;
        }
        if let Some(app) = APP_HANDLE.get() {
            if app
                .run_on_main_thread(move || {
                    REFRESH_QUEUED.store(false, Ordering::Release);
                    let gen = curtain_status().privacy_gen;
                    if gen != 0 && sync_curtain_windows(gen, false).is_err() {
                        set_curtain_active(false);
                    }
                })
                .is_ok()
            {
                return;
            }
        }
        REFRESH_QUEUED.store(false, Ordering::Release);
    }

    fn disable_curtain(gen: u64, guarded: bool) {
        {
            let mut state = GENERATION.lock().unwrap_or_else(|p| p.into_inner());
            if !state.disable(gen, guarded) {
                return;
            }
            set_curtain_active(false);
        }
        let handles = {
            let mut guard = CURTAIN_WINDOWS.lock().unwrap_or_else(|p| p.into_inner());
            std::mem::take(&mut *guard)
        };
        unsafe {
            release_curtain_windows(handles);
        }
        brightness::restore_sync();
    }

    struct CancelEnable<'a> {
        app: &'a AppHandle,
        gen: Option<u64>,
    }

    impl Drop for CancelEnable<'_> {
        fn drop(&mut self) {
            if let Some(gen) = self.gen {
                let cleanup = GENERATION
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .cancel(gen);
                if let Some(gen) = cleanup {
                    let _ = self
                        .app
                        .run_on_main_thread(move || disable_curtain(gen, false));
                }
            }
        }
    }

    pub(super) async fn set_curtain(
        app: &AppHandle,
        enabled: bool,
        expected_gen: Option<u64>,
    ) -> Result<PrivacyCurtainOutcome, &'static str> {
        let gen = expected_gen.unwrap_or_else(|| {
            GENERATION
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .request()
        });
        let mut guard = CancelEnable {
            app,
            gen: enabled.then_some(gen),
        };
        let (sent, received) = oneshot::channel();
        app.run_on_main_thread(move || {
            let result = if enabled {
                if sent.is_closed()
                    || GENERATION
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .requested
                        != gen
                {
                    let _ = sent.send(Err("privacy curtain update was superseded"));
                    return;
                }
                RECONFIG_REGISTERED.call_once(|| unsafe {
                    CGDisplayRegisterReconfigurationCallback(display_reconfig_cb, null_mut());
                });
                sync_curtain_windows(gen, true)
            } else {
                disable_curtain(gen, expected_gen.is_some());
                Ok(())
            };
            let _ = sent.send(result.map(|()| curtain_status()));
        })
        .map_err(|_| "could not schedule macOS privacy curtain update")?;
        let status = received
            .await
            .map_err(|_| "macOS privacy curtain update was interrupted")??;
        guard.gen = None;
        Ok(status)
    }

    pub(super) fn clear_curtain_sync() {
        let gen = GENERATION
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .request();
        brightness::restore_sync();
        if let Some(app) = APP_HANDLE.get() {
            let _ = app.run_on_main_thread(move || disable_curtain(gen, false));
        }
    }

    pub(super) fn set_window_opacity(window: &WebviewWindow, alpha: f64) -> Result<(), String> {
        let ns_window = window.ns_window().map_err(|e| e.to_string())?;
        if ns_window.is_null() {
            return Err("未找到 macOS 窗口句柄".to_string());
        }
        unsafe {
            send!(ns_window as Id, c"setAlphaValue:", alpha => f64; ());
        }
        Ok(())
    }

    pub(super) mod lockscreen {
        use super::super::{ascii_to_macos_vk, UnlockOutcome};
        use super::{objc_getClass, objc_msgSend, sel_registerName, Id, ObjcBool, Sel};
        use std::collections::VecDeque;
        use std::ffi::{c_char, c_void, CString};
        use std::ptr::{null, null_mut};
        use std::time::{Duration, Instant};

        const CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
        const IOPM_USER_ACTIVE_LOCAL: u32 = 0;
        const IOHID_PARAM_CONNECT_TYPE: u32 = 1;
        const IOHID_CAPS_LOCK_STATE: i32 = 1;
        const OD_NODE_TYPE_LOCAL_NODES: u32 = 0x2200;
        const CG_HID_EVENT_TAP: u32 = 0;
        const CG_EVENT_SOURCE_STATE_PRIVATE: i32 = -1;
        const CG_EVENT_FLAG_MASK_SHIFT: u64 = 0x0002_0000;
        const VK_RETURN: u16 = 36;
        const VK_DELETE: u16 = 51;

        #[link(name = "CoreFoundation", kind = "framework")]
        extern "C" {
            fn CFRelease(cf: *const c_void);
            fn CFStringCreateWithBytes(
                alloc: *const c_void,
                bytes: *const u8,
                num_bytes: isize,
                encoding: u32,
                is_external_representation: u8,
            ) -> *const c_void;
            fn CFDictionaryGetValue(dict: *const c_void, key: *const c_void) -> *const c_void;
            fn CFGetTypeID(cf: *const c_void) -> usize;
            fn CFBooleanGetTypeID() -> usize;
            fn CFBooleanGetValue(boolean: *const c_void) -> u8;
            fn CFArrayGetTypeID() -> usize;
            fn CFArrayGetCount(array: *const c_void) -> isize;
            fn CFArrayGetValueAtIndex(array: *const c_void, idx: isize) -> *const c_void;
            fn CFStringGetTypeID() -> usize;
            fn CFStringGetCString(
                the_string: *const c_void,
                buffer: *mut c_char,
                buffer_size: isize,
                encoding: u32,
            ) -> u8;
            static kCFBooleanTrue: *const c_void;
        }

        #[link(name = "CoreGraphics", kind = "framework")]
        extern "C" {
            fn CGSessionCopyCurrentDictionary() -> *const c_void;
            fn CGEventSourceCreate(state_id: i32) -> *const c_void;
            fn CGEventCreateKeyboardEvent(
                source: *const c_void,
                virtual_key: u16,
                key_down: bool,
            ) -> *mut c_void;
            fn CGEventKeyboardSetUnicodeString(
                event: *mut c_void,
                string_length: usize,
                unicode_string: *const u16,
            );
            fn CGEventSetFlags(event: *mut c_void, flags: u64);
            fn CGEventPost(tap: u32, event: *mut c_void);
        }

        #[link(name = "IOKit", kind = "framework")]
        extern "C" {
            fn IOPMAssertionDeclareUserActivity(
                assertion_name: *const c_void,
                user_type: u32,
                assertion_id: *mut u32,
            ) -> i32;
            fn IOServiceMatching(name: *const c_char) -> *mut c_void;
            fn IOServiceGetMatchingService(main_port: u32, matching: *mut c_void) -> u32;
            fn IOServiceOpen(
                service: u32,
                owning_task: u32,
                connect_type: u32,
                connect: *mut u32,
            ) -> i32;
            fn IOServiceClose(connect: u32) -> i32;
            fn IOObjectRelease(object: u32) -> i32;
            fn IOHIDGetModifierLockState(handle: u32, selector: i32, state: *mut bool) -> i32;
            fn IOHIDSetModifierLockState(handle: u32, selector: i32, state: bool) -> i32;
        }

        #[link(name = "ApplicationServices", kind = "framework")]
        extern "C" {
            fn AXIsProcessTrusted() -> u8;
            fn AXUIElementCreateApplication(pid: i32) -> *mut c_void;
            fn AXUIElementCopyAttributeValue(
                element: *mut c_void,
                attribute: *const c_void,
                value: *mut *mut c_void,
            ) -> i32;
            fn AXUIElementSetAttributeValue(
                element: *mut c_void,
                attribute: *const c_void,
                value: *const c_void,
            ) -> i32;
        }

        #[link(name = "Foundation", kind = "framework")]
        extern "C" {
            fn NSUserName() -> Id;
        }

        #[link(name = "OpenDirectory", kind = "framework")]
        extern "C" {}

        extern "C" {
            static mach_task_self_: u32;
        }

        macro_rules! send {
            ($object:expr, $selector:literal $(, $arg:expr => $ty:ty)* ; $ret:ty) => {{
                let f: unsafe extern "C" fn(Id, Sel $(, $ty)*) -> $ret =
                    std::mem::transmute(objc_msgSend as *const c_void);
                f($object, sel_registerName($selector.as_ptr()) $(, $arg)*)
            }};
        }

        struct CfGuard(*const c_void);
        impl Drop for CfGuard {
            fn drop(&mut self) {
                if !self.0.is_null() {
                    unsafe { CFRelease(self.0) };
                }
            }
        }

        unsafe fn cf_string(text: &str) -> Option<CfGuard> {
            let ptr = CFStringCreateWithBytes(
                null(),
                text.as_ptr(),
                text.len() as isize,
                CF_STRING_ENCODING_UTF8,
                0,
            );
            (!ptr.is_null()).then_some(CfGuard(ptr))
        }

        unsafe fn ns_string(text: &str) -> Option<Id> {
            let cstr = CString::new(text).ok()?;
            let cls = objc_getClass(c"NSString".as_ptr());
            let obj = send!(cls, c"stringWithUTF8String:", cstr.as_ptr() => *const c_char; Id);
            (!obj.is_null()).then_some(obj)
        }

        unsafe fn cf_string_to_rust(cf: *const c_void) -> Option<String> {
            if cf.is_null() || CFGetTypeID(cf) != CFStringGetTypeID() {
                return None;
            }
            let mut buf = [0u8; 512];
            if CFStringGetCString(
                cf,
                buf.as_mut_ptr().cast::<c_char>(),
                buf.len() as isize,
                CF_STRING_ENCODING_UTF8,
            ) == 0
            {
                return None;
            }
            let len = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
            String::from_utf8(buf[..len].to_vec()).ok()
        }

        pub(crate) fn is_screen_locked() -> bool {
            unsafe {
                let dict = CGSessionCopyCurrentDictionary();
                if dict.is_null() {
                    return false;
                }
                let _dict_guard = CfGuard(dict);
                let Some(key) = cf_string("CGSSessionScreenIsLocked") else {
                    return false;
                };
                let val = CFDictionaryGetValue(dict, key.0);
                !val.is_null()
                    && CFGetTypeID(val) == CFBooleanGetTypeID()
                    && CFBooleanGetValue(val) != 0
            }
        }

        fn verify_user_password(password: &str, target_user: Option<&str>) -> Result<bool, String> {
            unsafe {
                let session_cls = objc_getClass(c"ODSession".as_ptr());
                let node_cls = objc_getClass(c"ODNode".as_ptr());
                if session_cls.is_null() || node_cls.is_null() {
                    return Err("无法加载 OpenDirectory 验证服务".into());
                }
                let session = send!(session_cls, c"defaultSession"; Id);
                if session.is_null() {
                    return Err("无法打开 OpenDirectory 会话".into());
                }
                let mut err: Id = null_mut();
                let node = send!(
                    node_cls,
                    c"nodeWithSession:type:error:",
                    session => Id,
                    OD_NODE_TYPE_LOCAL_NODES => u32,
                    (&mut err as *mut Id) => *mut Id;
                    Id
                );
                if node.is_null() {
                    return Err("无法访问本机用户目录".into());
                }
                let Some(rec_type) = ns_string("dsRecTypeStandard:Users") else {
                    return Err("创建用户查询类型失败".into());
                };
                let user_ns = match target_user {
                    Some(u) if !u.trim().is_empty() => match ns_string(u.trim()) {
                        Some(s) => s,
                        None => return Err("用户名无效".into()),
                    },
                    _ => NSUserName(),
                };
                if user_ns.is_null() {
                    return Err("无法获取当前 macOS 用户名".into());
                }
                err = null_mut();
                let record = send!(
                    node,
                    c"recordWithRecordType:name:attributes:error:",
                    rec_type => Id,
                    user_ns => Id,
                    null_mut() => Id,
                    (&mut err as *mut Id) => *mut Id;
                    Id
                );
                if record.is_null() {
                    return Err("未找到对应的 macOS 用户账号".into());
                }
                let Some(pw_ns) = ns_string(password) else {
                    return Ok(false);
                };
                err = null_mut();
                let valid = send!(
                    record,
                    c"verifyPassword:error:",
                    pw_ns => Id,
                    (&mut err as *mut Id) => *mut Id;
                    ObjcBool
                );
                Ok(valid != false as ObjcBool)
            }
        }

        fn wake_display() {
            unsafe {
                if let Some(name) = cf_string("HomeLookRemoteUnlock") {
                    let mut assertion_id = 0u32;
                    let _ = IOPMAssertionDeclareUserActivity(
                        name.0,
                        IOPM_USER_ACTIVE_LOCAL,
                        &mut assertion_id,
                    );
                }
            }
        }

        fn clear_caps_lock() {
            unsafe {
                let matching = IOServiceMatching(c"IOHIDSystem".as_ptr());
                if matching.is_null() {
                    return;
                }
                let service = IOServiceGetMatchingService(0, matching);
                if service == 0 {
                    return;
                }
                let mut connect = 0u32;
                if IOServiceOpen(service, mach_task_self_, IOHID_PARAM_CONNECT_TYPE, &mut connect)
                    == 0
                {
                    let mut locked = false;
                    if IOHIDGetModifierLockState(connect, IOHID_CAPS_LOCK_STATE, &mut locked) == 0
                        && locked
                    {
                        let _ =
                            IOHIDSetModifierLockState(connect, IOHID_CAPS_LOCK_STATE, false);
                    }
                    let _ = IOServiceClose(connect);
                }
                let _ = IOObjectRelease(service);
            }
        }

        unsafe fn post_key(virtual_key: u16, flags: u64) {
            // Use an isolated private event source and explicitly set flags (including 0)
            // so stray Command/Control/Option modifiers never leak into loginwindow events.
            let src_ptr = CGEventSourceCreate(CG_EVENT_SOURCE_STATE_PRIVATE);
            let _src_guard = CfGuard(src_ptr);
            let src = if src_ptr.is_null() { null() } else { src_ptr };
            for down in [true, false] {
                let ev = CGEventCreateKeyboardEvent(src, virtual_key, down);
                if !ev.is_null() {
                    CGEventSetFlags(ev, flags);
                    CGEventPost(CG_HID_EVENT_TAP, ev);
                    CFRelease(ev.cast());
                }
                std::thread::sleep(Duration::from_millis(if down { 30 } else { 15 }));
            }
        }

        unsafe fn post_unicode_char(unit: u16) {
            let src_ptr = CGEventSourceCreate(CG_EVENT_SOURCE_STATE_PRIVATE);
            let _src_guard = CfGuard(src_ptr);
            let src = if src_ptr.is_null() { null() } else { src_ptr };
            for down in [true, false] {
                let ev = CGEventCreateKeyboardEvent(src, 0, down);
                if !ev.is_null() {
                    CGEventSetFlags(ev, 0);
                    CGEventKeyboardSetUnicodeString(ev, 1, &unit);
                    CGEventPost(CG_HID_EVENT_TAP, ev);
                    CFRelease(ev.cast());
                }
                std::thread::sleep(Duration::from_millis(if down { 25 } else { 15 }));
            }
        }

        unsafe fn loginwindow_pid() -> Option<i32> {
            let cls = objc_getClass(c"NSRunningApplication".as_ptr());
            let bundle = ns_string("com.apple.loginwindow")?;
            let apps = send!(cls, c"runningApplicationsWithBundleIdentifier:", bundle => Id; Id);
            if apps.is_null() {
                return None;
            }
            let count = send!(apps, c"count"; usize);
            if count == 0 {
                return None;
            }
            let app = send!(apps, c"objectAtIndex:", 0usize => usize; Id);
            if app.is_null() {
                return None;
            }
            let pid = send!(app, c"processIdentifier"; i32);
            (pid > 0).then_some(pid)
        }

        unsafe fn ax_attr_string(element: *mut c_void, attr_name: &str) -> Option<String> {
            let attr = cf_string(attr_name)?;
            let mut val: *mut c_void = null_mut();
            if AXUIElementCopyAttributeValue(element, attr.0, &mut val) != 0 || val.is_null() {
                return None;
            }
            let _guard = CfGuard(val.cast());
            cf_string_to_rust(val.cast())
        }

        unsafe fn focused_loginwindow_element(app_el: *mut c_void) -> Option<CfGuard> {
            let attr = cf_string("AXFocusedUIElement")?;
            let mut focused: *mut c_void = null_mut();
            if AXUIElementCopyAttributeValue(app_el, attr.0, &mut focused) == 0
                && !focused.is_null()
            {
                return Some(CfGuard(focused.cast()));
            }
            None
        }

        unsafe fn write_ax_password_verified(
            element: *mut c_void,
            focus_attr: *const c_void,
            val_attr: *const c_void,
            empty_cf: *const c_void,
            pw_cf: *const c_void,
        ) -> bool {
            let _ = AXUIElementSetAttributeValue(element, focus_attr, kCFBooleanTrue);
            let _ = AXUIElementSetAttributeValue(element, val_attr, empty_cf);
            std::thread::sleep(Duration::from_millis(50));
            if AXUIElementSetAttributeValue(element, val_attr, pw_cf) != 0 {
                return false;
            }
            std::thread::sleep(Duration::from_millis(100));
            // Verify the secure field actually accepted the write before pressing Return.
            // On Touch ID / modern lock screens, writing to a hidden field returns 0 yet leaves
            // AXValue empty, and pressing Return on an empty field opens the Password Hint UI.
            let mut readback: *mut c_void = null_mut();
            if AXUIElementCopyAttributeValue(element, val_attr, &mut readback) == 0
                && !readback.is_null()
            {
                let _guard = CfGuard(readback.cast());
                if let Some(value) = cf_string_to_rust(readback.cast()) {
                    if value.is_empty() {
                        return false;
                    }
                }
            }
            true
        }

        fn inject_password_by_ax(password: &str) -> bool {
            unsafe {
                let Some(pid) = loginwindow_pid() else {
                    return false;
                };
                let app_el = AXUIElementCreateApplication(pid);
                if app_el.is_null() {
                    return false;
                }
                let _app_guard = CfGuard(app_el.cast());
                let Some(empty_cf) = cf_string("") else {
                    return false;
                };
                let Some(pw_cf) = cf_string(password) else {
                    return false;
                };
                let Some(val_attr) = cf_string("AXValue") else {
                    return false;
                };
                let Some(focus_attr) = cf_string("AXFocused") else {
                    return false;
                };

                for attempt in 0..2 {
                    // Send Delete (kVK_Delete=51) FIRST to unhide the Touch ID lock screen's
                    // password box and dismiss any password-hint overlay without submitting or
                    // inserting a character, then re-fetch AXFocusedUIElement.
                    post_key(VK_DELETE, 0);
                    std::thread::sleep(Duration::from_millis(220));

                    if let Some(focused) = focused_loginwindow_element(app_el) {
                        if write_ax_password_verified(
                            focused.0 as *mut c_void,
                            focus_attr.0,
                            val_attr.0,
                            empty_cf.0,
                            pw_cf.0,
                        ) {
                            std::thread::sleep(Duration::from_millis(60));
                            post_key(VK_RETURN, 0);
                            return true;
                        }
                    }

                    // Fallback: BFS over AXWindows -> AXChildren for AXSecureTextField/AXTextField.
                    let (Some(windows_attr), Some(children_attr)) =
                        (cf_string("AXWindows"), cf_string("AXChildren"))
                    else {
                        return false;
                    };
                    let mut win_arr: *mut c_void = null_mut();
                    if AXUIElementCopyAttributeValue(app_el, windows_attr.0, &mut win_arr) == 0
                        && !win_arr.is_null()
                    {
                        let _win_guard = CfGuard(win_arr.cast());
                        if CFGetTypeID(win_arr.cast()) == CFArrayGetTypeID() {
                            let mut owned_arrays: Vec<CfGuard> = Vec::new();
                            let mut queue: VecDeque<*mut c_void> = VecDeque::new();
                            for i in 0..CFArrayGetCount(win_arr.cast()) {
                                let item = CFArrayGetValueAtIndex(win_arr.cast(), i);
                                if !item.is_null() {
                                    queue.push_back(item as *mut c_void);
                                }
                            }
                            let mut visited = 0usize;
                            while let Some(node) = queue.pop_front() {
                                visited += 1;
                                if visited > 140 {
                                    break;
                                }
                                let subrole =
                                    ax_attr_string(node, "AXSubrole").unwrap_or_default();
                                let role = ax_attr_string(node, "AXRole").unwrap_or_default();
                                if subrole == "AXSecureTextField" || role == "AXTextField" {
                                    if write_ax_password_verified(
                                        node,
                                        focus_attr.0,
                                        val_attr.0,
                                        empty_cf.0,
                                        pw_cf.0,
                                    ) {
                                        std::thread::sleep(Duration::from_millis(60));
                                        post_key(VK_RETURN, 0);
                                        return true;
                                    }
                                }
                                let mut kids: *mut c_void = null_mut();
                                if AXUIElementCopyAttributeValue(node, children_attr.0, &mut kids)
                                    == 0
                                    && !kids.is_null()
                                {
                                    if CFGetTypeID(kids.cast()) == CFArrayGetTypeID() {
                                        for i in 0..CFArrayGetCount(kids.cast()) {
                                            let child = CFArrayGetValueAtIndex(kids.cast(), i);
                                            if !child.is_null() {
                                                queue.push_back(child as *mut c_void);
                                            }
                                        }
                                    }
                                    owned_arrays.push(CfGuard(kids.cast()));
                                }
                            }
                        }
                    }

                    if attempt == 0 {
                        std::thread::sleep(Duration::from_millis(160));
                    }
                }
                false
            }
        }

        fn inject_password_by_events(password: &str) {
            unsafe {
                // Reveal password box (and dismiss any hint overlay) using neutral Delete,
                // never Cmd+A (which could leak Command modifier flags on lock screen).
                post_key(VK_DELETE, 0);
                std::thread::sleep(Duration::from_millis(220));
                for _ in 0..2 {
                    post_key(VK_DELETE, 0);
                }
                std::thread::sleep(Duration::from_millis(50));

                for ch in password.chars() {
                    if let Some((vk, shifted)) = ascii_to_macos_vk(ch) {
                        let flags = if shifted { CG_EVENT_FLAG_MASK_SHIFT } else { 0 };
                        post_key(vk, flags);
                    } else {
                        let mut buf = [0u16; 2];
                        for unit in ch.encode_utf16(&mut buf).iter().copied() {
                            post_unicode_char(unit);
                        }
                    }
                }
                std::thread::sleep(Duration::from_millis(80));
                post_key(VK_RETURN, 0);
            }
        }

        fn wait_until_unlocked(timeout: Duration) -> bool {
            let deadline = Instant::now() + timeout;
            while Instant::now() < deadline {
                if !is_screen_locked() {
                    return true;
                }
                std::thread::sleep(Duration::from_millis(150));
            }
            !is_screen_locked()
        }

        pub(crate) fn unlock_screen(password: &str, target_user: Option<&str>) -> UnlockOutcome {
            if password.is_empty() || password.contains('\0') {
                return UnlockOutcome::WrongPassword;
            }
            match verify_user_password(password, target_user) {
                Ok(false) => return UnlockOutcome::WrongPassword,
                Err(error) => return UnlockOutcome::Failed(error),
                Ok(true) => {}
            }
            let prelogin = target_user.is_some();
            if !prelogin && !is_screen_locked() {
                return UnlockOutcome::Unlocked;
            }
            if !prelogin && unsafe { AXIsProcessTrusted() } == 0 {
                return UnlockOutcome::Failed(
                    "Mac 端尚未授予 HomeLook 辅助功能权限，请在「系统设置 → 隐私与安全性 → 辅助功能」中开启"
                        .into(),
                );
            }
            wake_display();
            std::thread::sleep(Duration::from_millis(350));
            clear_caps_lock();

            if inject_password_by_ax(password) {
                if prelogin {
                    std::thread::sleep(Duration::from_millis(600));
                    return UnlockOutcome::Unlocked;
                }
                if wait_until_unlocked(Duration::from_millis(2500)) {
                    return UnlockOutcome::Unlocked;
                }
            }

            // Stage B: fallback to real macOS ANSI virtual keycodes (with isolated private event
            // source and explicit flags) + Return.
            clear_caps_lock();
            inject_password_by_events(password);
            if prelogin {
                std::thread::sleep(Duration::from_millis(600));
                return UnlockOutcome::Unlocked;
            }
            if wait_until_unlocked(Duration::from_millis(3200)) {
                return UnlockOutcome::Unlocked;
            }
            UnlockOutcome::Failed(
                "密码已验证，但未能触发锁屏解锁（请确认 Mac 端已授予 HomeLook 辅助功能权限）"
                    .into(),
            )
        }
    }

    pub(super) mod vdisplay {
        use super::super::{compute_macos_hidpi_layout, MacVirtualDisplayLayout};
        use super::{objc_getClass, objc_msgSend, sel_registerName, string, Id, ObjcBool, Sel};
        use std::ffi::{c_char, c_void};
        use std::ptr::null_mut;
        use std::sync::Mutex;
        use std::time::Duration;

        #[repr(C)]
        #[derive(Clone, Copy)]
        struct Size {
            width: f64,
            height: f64,
        }

        // 0x484C = "HL" ("HomeLook"). MoonlightWeb reports this as device.key = "18508-1-1".
        const HOMELOOK_VENDOR_ID: u32 = 0x484C;
        const HOMELOOK_PRODUCT_ID: u32 = 0x0001;
        const HOMELOOK_SERIAL_NUM: u32 = 0x0001;
        const MAX_PIXELS_WIDE: u32 = 6144;
        const MAX_PIXELS_HIGH: u32 = 3456;
        const CG_CONFIGURE_FOR_SESSION: u32 = 1;
        const K_CG_NULL_DIRECT_DISPLAY: u32 = 0;

        #[link(name = "CoreGraphics", kind = "framework")]
        extern "C" {
            fn CGBeginDisplayConfiguration(config: *mut *mut c_void) -> i32;
            fn CGConfigureDisplayOrigin(config: *mut c_void, display: u32, x: i32, y: i32) -> i32;
            fn CGConfigureDisplayMirrorOfDisplay(
                config: *mut c_void,
                display: u32,
                master: u32,
            ) -> i32;
            fn CGCompleteDisplayConfiguration(config: *mut c_void, option: u32) -> i32;
            fn CGCancelDisplayConfiguration(config: *mut c_void) -> i32;
            fn CGGetOnlineDisplayList(
                max_displays: u32,
                online_displays: *mut u32,
                display_count: *mut u32,
            ) -> i32;
            fn CGDisplayMirrorsDisplay(display: u32) -> u32;
            fn CGDisplayVendorNumber(display: u32) -> u32;
            fn CGMainDisplayID() -> u32;
        }

        extern "C" {
            fn dispatch_queue_create(label: *const c_char, attr: *const c_void) -> *mut c_void;
            fn dispatch_release(object: *mut c_void);
        }

        macro_rules! send {
            ($object:expr, $selector:literal $(, $arg:expr => $ty:ty)* ; $ret:ty) => {{
                let f: unsafe extern "C" fn(Id, Sel $(, $ty)*) -> $ret =
                    std::mem::transmute(objc_msgSend as *const c_void);
                f($object, sel_registerName($selector.as_ptr()) $(, $arg)*)
            }};
        }

        struct ActiveMacVdd {
            display_ptr: usize,
            queue_ptr: usize,
            display_id: u32,
            layout: MacVirtualDisplayLayout,
        }

        static VDD_STATE: Mutex<Option<ActiveMacVdd>> = Mutex::new(None);

        unsafe fn apply_hidpi_mode(display: Id, layout: MacVirtualDisplayLayout) -> bool {
            let settings_cls = objc_getClass(c"CGVirtualDisplaySettings".as_ptr());
            let mode_cls = objc_getClass(c"CGVirtualDisplayMode".as_ptr());
            let array_cls = objc_getClass(c"NSArray".as_ptr());
            if settings_cls.is_null() || mode_cls.is_null() || array_cls.is_null() {
                return false;
            }
            let mode_alloc = send!(mode_cls, c"alloc"; Id);
            let mode = send!(
                mode_alloc,
                c"initWithWidth:height:refreshRate:",
                layout.logical_width => u32,
                layout.logical_height => u32,
                layout.refresh_hz as f64 => f64;
                Id
            );
            if mode.is_null() {
                return false;
            }
            let mode_ptr = mode;
            let modes = send!(
                array_cls,
                c"arrayWithObjects:count:",
                (&mode_ptr as *const Id) => *const Id,
                1usize => usize;
                Id
            );
            let settings_alloc = send!(settings_cls, c"alloc"; Id);
            let settings = send!(settings_alloc, c"init"; Id);
            if settings.is_null() || modes.is_null() {
                send!(mode, c"release"; ());
                if !settings.is_null() {
                    send!(settings, c"release"; ());
                }
                return false;
            }
            send!(settings, c"setHiDPI:", 1u32 => u32; ());
            send!(settings, c"setModes:", modes => Id; ());
            let ok = send!(display, c"applySettings:", settings => Id; ObjcBool) != false as ObjcBool;
            send!(settings, c"release"; ());
            send!(mode, c"release"; ());
            ok
        }

        unsafe fn online_display_ids() -> Vec<u32> {
            let mut ids = [0u32; 16];
            let mut count = 0u32;
            if CGGetOnlineDisplayList(ids.len() as u32, ids.as_mut_ptr(), &mut count) != 0 {
                return Vec::new();
            }
            ids[..(count as usize).min(ids.len())].to_vec()
        }

        /// Mirrors all online physical displays onto `display_id` (master = HomeLook Virtual Display)
        /// so macOS collapses all Spaces, open windows, Dock, Menu Bar, and pointer bounds into one
        /// unified HiDPI virtual workspace instead of creating an empty extended secondary desktop.
        unsafe fn unify_workspace_on_virtual_display(display_id: u32) {
            let mut online = Vec::new();
            for _ in 0..10 {
                online = online_display_ids();
                if online.contains(&display_id) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(80));
            }
            let physicals: Vec<u32> = online
                .into_iter()
                .filter(|&d| d != display_id && CGDisplayVendorNumber(d) != HOMELOOK_VENDOR_ID)
                .collect();

            if !physicals.is_empty()
                && CGMainDisplayID() == display_id
                && physicals
                    .iter()
                    .all(|&d| CGDisplayMirrorsDisplay(d) == display_id)
            {
                return;
            }

            for attempt in 0..2 {
                let mut cfg: *mut c_void = null_mut();
                if CGBeginDisplayConfiguration(&mut cfg) != 0 || cfg.is_null() {
                    return;
                }
                let mut ok = CGConfigureDisplayOrigin(cfg, display_id, 0, 0) == 0;
                for &phys in &physicals {
                    if CGConfigureDisplayMirrorOfDisplay(cfg, phys, display_id) != 0 {
                        ok = false;
                    }
                }
                if ok {
                    let _ = CGCompleteDisplayConfiguration(cfg, CG_CONFIGURE_FOR_SESSION);
                } else {
                    let _ = CGCancelDisplayConfiguration(cfg);
                    return;
                }
                if physicals.is_empty() {
                    return;
                }
                std::thread::sleep(Duration::from_millis(150));
                if physicals
                    .iter()
                    .all(|&d| CGDisplayMirrorsDisplay(d) == display_id)
                {
                    return;
                }
                if attempt == 0 {
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
        }

        unsafe fn unmirror_from_virtual_display(display_id: u32) {
            let mirrored: Vec<u32> = online_display_ids()
                .into_iter()
                .filter(|&d| d != display_id && CGDisplayMirrorsDisplay(d) == display_id)
                .collect();
            if mirrored.is_empty() {
                return;
            }
            let mut cfg: *mut c_void = null_mut();
            if CGBeginDisplayConfiguration(&mut cfg) != 0 || cfg.is_null() {
                return;
            }
            for phys in mirrored {
                let _ = CGConfigureDisplayMirrorOfDisplay(cfg, phys, K_CG_NULL_DIRECT_DISPLAY);
            }
            let _ = CGCompleteDisplayConfiguration(cfg, CG_CONFIGURE_FOR_SESSION);
        }

        pub(crate) fn is_active() -> bool {
            VDD_STATE
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .is_some()
        }

        pub(crate) fn enter(
            width: u32,
            height: u32,
            refresh_hz: u32,
            scale_percent: u32,
        ) -> Result<MacVirtualDisplayLayout, String> {
            let layout = compute_macos_hidpi_layout(width, height, refresh_hz, scale_percent);
            let mut guard = VDD_STATE.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(active) = guard.as_mut() {
                let ok = unsafe { apply_hidpi_mode(active.display_ptr as Id, layout) };
                if !ok {
                    return Err("更新 macOS HiDPI 虚拟屏参数失败".to_string());
                }
                active.layout = layout;
                let did = active.display_id;
                drop(guard);
                std::thread::sleep(Duration::from_millis(120));
                unsafe { unify_workspace_on_virtual_display(did) };
                return Ok(layout);
            }

            unsafe {
                let desc_cls = objc_getClass(c"CGVirtualDisplayDescriptor".as_ptr());
                let disp_cls = objc_getClass(c"CGVirtualDisplay".as_ptr());
                if desc_cls.is_null() || disp_cls.is_null() {
                    return Err("当前 macOS 版本不支持 CGVirtualDisplay".to_string());
                }
                let queue = dispatch_queue_create(c"io.homelook.vdd".as_ptr(), std::ptr::null());
                if queue.is_null() {
                    return Err("创建 macOS 虚拟屏调度队列失败".to_string());
                }
                let desc_alloc = send!(desc_cls, c"alloc"; Id);
                let desc = send!(desc_alloc, c"init"; Id);
                if desc.is_null() {
                    dispatch_release(queue);
                    return Err("初始化 macOS 虚拟屏描述符失败".to_string());
                }
                let width_mm = 597.0_f64;
                let height_mm =
                    (width_mm * (layout.base_height as f64 / layout.base_width.max(1) as f64))
                        .clamp(200.0, 600.0);
                let name = string(c"HomeLook Virtual Display");
                send!(desc, c"setVendorID:", HOMELOOK_VENDOR_ID => u32; ());
                send!(desc, c"setProductID:", HOMELOOK_PRODUCT_ID => u32; ());
                send!(desc, c"setSerialNum:", HOMELOOK_SERIAL_NUM => u32; ());
                send!(desc, c"setName:", name => Id; ());
                send!(desc, c"setMaxPixelsWide:", MAX_PIXELS_WIDE => u32; ());
                send!(desc, c"setMaxPixelsHigh:", MAX_PIXELS_HIGH => u32; ());
                send!(
                    desc,
                    c"setSizeInMillimeters:",
                    Size { width: width_mm, height: height_mm } => Size;
                    ()
                );
                send!(desc, c"setQueue:", queue => *mut c_void; ());

                let disp_alloc = send!(disp_cls, c"alloc"; Id);
                let display = send!(disp_alloc, c"initWithDescriptor:", desc => Id; Id);
                send!(desc, c"release"; ());
                if display.is_null() {
                    dispatch_release(queue);
                    return Err("创建 macOS HiDPI 虚拟屏失败".to_string());
                }
                let applied = apply_hidpi_mode(display, layout);
                let display_id = send!(display, c"displayID"; u32);
                if !applied || display_id == 0 {
                    send!(display, c"release"; ());
                    dispatch_release(queue);
                    return Err("应用 macOS HiDPI 虚拟屏模式失败".to_string());
                }
                *guard = Some(ActiveMacVdd {
                    display_ptr: display as usize,
                    queue_ptr: queue as usize,
                    display_id,
                    layout,
                });
                drop(guard);
                std::thread::sleep(Duration::from_millis(120));
                unify_workspace_on_virtual_display(display_id);
                Ok(layout)
            }
        }

        pub(crate) fn set_dpi_scale(percent: u32) -> Result<u32, String> {
            let (did, scale) = {
                let mut guard = VDD_STATE.lock().unwrap_or_else(|p| p.into_inner());
                let Some(active) = guard.as_mut() else {
                    if percent == 0 {
                        return Ok(0);
                    }
                    return Err("请先开启虚拟屏后再调整 macOS HiDPI 缩放".to_string());
                };
                let next_layout = compute_macos_hidpi_layout(
                    active.layout.base_width,
                    active.layout.base_height,
                    active.layout.refresh_hz,
                    percent,
                );
                let ok = unsafe { apply_hidpi_mode(active.display_ptr as Id, next_layout) };
                if !ok {
                    return Err("切换 macOS HiDPI 缩放比例失败".to_string());
                }
                active.layout = next_layout;
                (active.display_id, next_layout.scale_percent)
            };
            unsafe { unify_workspace_on_virtual_display(did) };
            Ok(scale)
        }

        pub(crate) fn destroy() {
            let active = VDD_STATE.lock().unwrap_or_else(|p| p.into_inner()).take();
            if let Some(active) = active {
                unsafe {
                    unmirror_from_virtual_display(active.display_id);
                    if active.display_ptr != 0 {
                        send!(active.display_ptr as Id, c"release"; ());
                    }
                    if active.queue_ptr != 0 {
                        dispatch_release(active.queue_ptr as *mut c_void);
                    }
                }
            }
        }
    }
}
