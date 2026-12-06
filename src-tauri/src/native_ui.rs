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

#[cfg(target_os = "macos")]
const CURTAIN_PREFIX: &str = "hl-privacy-curtain-";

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

pub fn clear_privacy_curtain_sync() {
    #[cfg(windows)]
    {
        platform::clear_curtain_sync();
        set_curtain_active(false);
    }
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

pub async fn set_privacy_curtain_checked(app: &AppHandle, enabled: bool) -> Result<bool, &'static str> {
    let _ = APP_HANDLE.set(app.clone());
    #[cfg(windows)]
    {
        let _ = app;
        struct WindowsCancelGuard(Option<u64>);
        impl Drop for WindowsCancelGuard {
            fn drop(&mut self) {
                if let Some(gen) = self.0.take() {
                    platform::cancel_curtain_gen(gen);
                    set_curtain_active(false);
                }
            }
        }
        let gen = platform::bump_curtain_gen();
        let mut guard = WindowsCancelGuard(enabled.then_some(gen));
        let result = tokio::task::spawn_blocking(move || platform::set_curtain(enabled, gen))
            .await
            .map_err(|_| "privacy curtain update was interrupted")?;
        guard.0 = None;
        match result {
            Ok(active) => {
                set_curtain_active(active);
                Ok(active)
            }
            Err(error) => {
                set_curtain_active(false);
                Err(error)
            }
        }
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
            return Ok(false);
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
                set_curtain_active(true);
                Ok(true)
            }
            Err(err) => Err(err),
        }
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let _ = app;
        if !enabled {
            set_curtain_active(false);
            return Ok(false);
        }
        Err("privacy curtains are unavailable on this platform")
    }
}

#[cfg(any(windows, target_os = "macos"))]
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

#[cfg(windows)]
mod platform {
    use super::{is_virtual_display_name, set_curtain_active};
    use std::ffi::c_void;
    use std::ptr::{null, null_mut};
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::{mpsc, Mutex, OnceLock};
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
    const DISPLAY_DEVICE_ACTIVE: u32 = 0x0000_0001;
    const EDD_GET_DEVICE_INTERFACE_NAME: u32 = 0x0000_0001;
    const SW_SHOWNOACTIVATE: i32 = 4;
    const BLACK_BRUSH: i32 = 4;

    const WM_DESTROY: u32 = 0x0002;
    const WM_PAINT: u32 = 0x000F;
    const WM_DISPLAYCHANGE: u32 = 0x007E;
    const WM_TIMER: u32 = 0x0113;
    const WM_APP_APPLY: u32 = 0x8001;
    const CRT_TIMER_ID: usize = 1;
    const RESYNC_TIMER_ID: usize = 2;
    const CRT_DURATION_MS: u64 = 420;

    static DESIRED_ENABLED: AtomicBool = AtomicBool::new(false);
    static DESIRED_GEN: AtomicU64 = AtomicU64::new(0);
    static CURTAIN_WORKER: OnceLock<Result<isize, &'static str>> = OnceLock::new();
    static CURTAIN_STATE: Mutex<CurtainState> = Mutex::new(CurtainState {
        cmd_hwnd: 0,
        windows: Vec::new(),
    });

    struct CurtainState {
        cmd_hwnd: isize,
        windows: Vec<isize>,
    }

    struct ApplyCommand {
        enable: bool,
        gen: u64,
        reply: Option<mpsc::SyncSender<Result<bool, &'static str>>>,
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
    struct Rect {
        left: i32,
        top: i32,
        right: i32,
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
    struct DisplayDevice {
        size: u32,
        name: [u16; 32],
        description: [u16; 128],
        state: u32,
        id: [u16; 128],
        key: [u16; 128],
    }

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
    }

    #[link(name = "user32")]
    extern "system" {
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
            device: *const u16,
            index: u32,
            info: *mut DisplayDevice,
            flags: u32,
        ) -> i32;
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

    fn is_virtual_gdi_name(name: &str) -> bool {
        if is_virtual_display_name(name) {
            return true;
        }
        let mut device: DisplayDevice = unsafe { std::mem::zeroed() };
        device.size = std::mem::size_of::<DisplayDevice>() as u32;
        for index in 0.. {
            if unsafe { EnumDisplayDevicesW(null(), index, &mut device, 0) } == 0 {
                break;
            }
            if device_string(&device.name).eq_ignore_ascii_case(name) {
                if is_virtual_display_name(&device_string(&device.description))
                    || is_virtual_display_name(&device_string(&device.id))
                {
                    return true;
                }
                let adapter = device.name;
                for monitor_index in 0.. {
                    device.size = std::mem::size_of::<DisplayDevice>() as u32;
                    if unsafe { EnumDisplayDevicesW(adapter.as_ptr(), monitor_index, &mut device, 0) }
                        == 0
                    {
                        break;
                    }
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
                            monitor_index,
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
        }
        false
    }

    struct EnumResults {
        physical: Vec<Rect>,
        virtual_count: usize,
    }

    unsafe extern "system" fn enum_monitor_proc(
        monitor: isize,
        _hdc: isize,
        _rect: *mut Rect,
        data: isize,
    ) -> i32 {
        let results = &mut *(data as *mut EnumResults);
        let mut info: MonitorInfoExW = std::mem::zeroed();
        info.size = std::mem::size_of::<MonitorInfoExW>() as u32;
        if GetMonitorInfoW(monitor, &mut info) != 0 {
            let gdi_name = device_string(&info.device);
            if is_virtual_gdi_name(&gdi_name) {
                results.virtual_count += 1;
            } else {
                results.physical.push(info.monitor);
            }
        }
        1
    }

    fn collect_monitors() -> EnumResults {
        let mut results = EnumResults {
            physical: Vec::new(),
            virtual_count: 0,
        };
        unsafe {
            EnumDisplayMonitors(
                0,
                null(),
                enum_monitor_proc,
                (&mut results as *mut EnumResults) as isize,
            );
        }
        results
    }

    fn destroy_all_curtain_windows() {
        let hwnds = {
            let mut guard = CURTAIN_STATE.lock().unwrap_or_else(|p| p.into_inner());
            std::mem::take(&mut guard.windows)
        };
        for hwnd in hwnds {
            unsafe {
                let _ = KillTimer(hwnd, CRT_TIMER_ID);
                let _ = DestroyWindow(hwnd);
            }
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
                    (ps.paint.right - ps.paint.left, ps.paint.bottom - ps.paint.top)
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

    fn apply_curtain_on_worker_thread(enable: bool, gen: Option<u64>) -> Result<bool, &'static str> {
        if let Some(expected_gen) = gen {
            if DESIRED_GEN.load(Ordering::Acquire) != expected_gen {
                if !enable {
                    destroy_all_curtain_windows();
                }
                return Err("privacy curtain update was superseded");
            }
        }
        DESIRED_ENABLED.store(enable, Ordering::Release);
        destroy_all_curtain_windows();
        if !enable {
            set_curtain_active(false);
            return Ok(false);
        }

        let monitors = collect_monitors();
        if monitors.physical.is_empty() {
            // Keep armed whenever 0 active physical monitors exist (e.g. others_off, mode switch,
            // closed laptop lid, or headless host) so WM_DISPLAYCHANGE immediately covers any
            // physical monitor that turns back on without disarming privacy state.
            let _ = monitors.virtual_count;
            set_curtain_active(true);
            return Ok(true);
        }

        let class_name = wide("HomeLookPrivacyCurtain");
        let title = wide("HomeLookPrivacy");
        let hinstance = unsafe { GetModuleHandleW(null()) };
        let animate = gen.is_some();
        let start_ms = if animate {
            unsafe { GetTickCount64().max(1) }
        } else {
            0
        };
        let mut created = Vec::with_capacity(monitors.physical.len());

        for rect in monitors.physical {
            let width = (rect.right - rect.left).max(1);
            let height = (rect.bottom - rect.top).max(1);
            let hwnd = unsafe {
                CreateWindowExW(
                    CURTAIN_EXSTYLE,
                    class_name.as_ptr(),
                    title.as_ptr(),
                    WS_POPUP,
                    rect.left,
                    rect.top,
                    width,
                    height,
                    0,
                    0,
                    hinstance,
                    null(),
                )
            };
            if hwnd == 0 {
                for old in created {
                    unsafe {
                        let _ = KillTimer(old, CRT_TIMER_ID);
                        let _ = DestroyWindow(old);
                    }
                }
                DESIRED_ENABLED.store(false, Ordering::Release);
                set_curtain_active(false);
                return Err("could not create privacy curtain window");
            }
            created.push(hwnd);

            let ok = unsafe {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, start_ms as isize);
                let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
                let layered_ok = (ex & CURTAIN_EXSTYLE) == CURTAIN_EXSTYLE
                    && SetLayeredWindowAttributes(hwnd, 0, 255, LWA_ALPHA) != 0;
                let mut affinity = 0u32;
                let capture_ok = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE) != 0
                    && GetWindowDisplayAffinity(hwnd, &mut affinity) != 0
                    && affinity == WDA_EXCLUDEFROMCAPTURE;
                if layered_ok && capture_ok {
                    ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                    if animate {
                        SetTimer(hwnd, CRT_TIMER_ID, 16, null());
                    }
                    InvalidateRect(hwnd, null(), 0);
                    true
                } else {
                    false
                }
            };
            if !ok {
                for old in created {
                    unsafe {
                        let _ = KillTimer(old, CRT_TIMER_ID);
                        let _ = DestroyWindow(old);
                    }
                }
                DESIRED_ENABLED.store(false, Ordering::Release);
                set_curtain_active(false);
                return Err("could not configure capture-excluded click-through privacy curtain");
            }
        }

        CURTAIN_STATE
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .windows = created;
        if let Some(expected_gen) = gen {
            if DESIRED_GEN.load(Ordering::Acquire) != expected_gen {
                DESIRED_ENABLED.store(false, Ordering::Release);
                destroy_all_curtain_windows();
                set_curtain_active(false);
                return Err("privacy curtain update was superseded");
            }
        }
        set_curtain_active(true);
        Ok(true)
    }

    unsafe extern "system" fn cmd_wnd_proc(
        hwnd: isize,
        msg: u32,
        wparam: usize,
        lparam: isize,
    ) -> isize {
        match msg {
            WM_APP_APPLY => {
                if lparam != 0 {
                    let cmd = Box::from_raw(lparam as *mut ApplyCommand);
                    if !cmd.enable {
                        let _ = KillTimer(hwnd, RESYNC_TIMER_ID);
                    }
                    let res = apply_curtain_on_worker_thread(cmd.enable, Some(cmd.gen));
                    if let Some(reply) = cmd.reply {
                        let _ = reply.send(res);
                    }
                }
                0
            }
            WM_DISPLAYCHANGE => {
                if DESIRED_ENABLED.load(Ordering::Acquire) {
                    let _ = apply_curtain_on_worker_thread(true, None);
                    SetTimer(hwnd, RESYNC_TIMER_ID, 400, null());
                }
                0
            }
            WM_TIMER if wparam == RESYNC_TIMER_ID => {
                let _ = KillTimer(hwnd, RESYNC_TIMER_ID);
                if DESIRED_ENABLED.load(Ordering::Acquire) {
                    let _ = apply_curtain_on_worker_thread(true, None);
                }
                0
            }
            WM_DESTROY => {
                let _ = KillTimer(hwnd, RESYNC_TIMER_ID);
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
                        let _ = ready_tx.send(Err("could not register privacy curtain window class"));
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
        DESIRED_GEN.fetch_add(1, Ordering::AcqRel) + 1
    }

    pub(super) fn cancel_curtain_gen(gen: u64) {
        if DESIRED_GEN
            .compare_exchange(gen, gen + 1, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            clear_curtain_sync();
        }
    }

    pub(super) fn set_curtain(enable: bool, gen: u64) -> Result<bool, &'static str> {
        if DESIRED_GEN.load(Ordering::Acquire) != gen {
            return Err("privacy curtain update was superseded");
        }
        let hwnd = worker_hwnd()?;
        let (tx, rx) = mpsc::sync_channel(1);
        let ptr = Box::into_raw(Box::new(ApplyCommand {
            enable,
            gen,
            reply: Some(tx),
        }));
        if unsafe { PostMessageW(hwnd, WM_APP_APPLY, 0, ptr as isize) } == 0 {
            unsafe { drop(Box::from_raw(ptr)) };
            return Err("could not dispatch privacy curtain command");
        }
        match rx.recv_timeout(std::time::Duration::from_secs(2)) {
            Ok(result) => result,
            Err(_) => {
                cancel_curtain_gen(gen);
                Err("privacy curtain update timed out")
            }
        }
    }

    pub(super) fn clear_curtain_sync() {
        let gen = bump_curtain_gen();
        DESIRED_ENABLED.store(false, Ordering::Release);
        let hwnd = CURTAIN_STATE
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .cmd_hwnd;
        if hwnd != 0 {
            let ptr = Box::into_raw(Box::new(ApplyCommand {
                enable: false,
                gen,
                reply: None,
            }));
            if unsafe { PostMessageW(hwnd, WM_APP_APPLY, 0, ptr as isize) } == 0 {
                unsafe { drop(Box::from_raw(ptr)) };
            }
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
            guard.armed = false;
            guard.active_gen = guard.active_gen.saturating_add(1);
            restore_locked(&mut guard);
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
        guard.armed = false;
        guard.active_gen = guard.active_gen.saturating_add(1);
        restore_locked(&mut guard);
    }
}
