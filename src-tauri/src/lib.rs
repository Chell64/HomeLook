mod autostart;
mod credentials;
mod host;
mod native_ui;
mod protocol;
mod proxy;
mod transfer;
mod tray;
mod updater;
mod vdd_client;
mod vdd_protocol;
mod virtual_mic;
mod wol;

use crate::host::{
    apply_security_settings, apply_stream_settings_with_emit, open_host_permission,
    prepare_focus_server, spawn_monitor_loop, start_focus_server, start_handshake_server,
    start_or_restart_host, try_acquire_primary_or_focus_existing, update_host, HostManager,
    MobileWebAccess, PeerProbeResult, SingleInstanceResult, StreamSettings, UiState,
};
use crate::proxy::{connect_to_remote, ConnectResult, SessionManager};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use tauri::{AppHandle, Emitter, Manager, RunEvent, State, WindowEvent};
use tokio::sync::{Mutex, Notify};

#[derive(Clone)]
struct AppShared {
    host: Arc<Mutex<HostManager>>,
    sessions: Arc<Mutex<SessionManager>>,
    exit: Arc<ExitCoordinator>,
    vdd_lifecycle: Arc<Mutex<()>>,
    autostart_update: Arc<Mutex<()>>,
}

const RUNNING: u8 = 0;
const CLEANING_UP: u8 = 1;
const EXIT_APPROVED: u8 = 2;

struct ExitCoordinator {
    phase: AtomicU8,
    force_exit: AtomicBool,
    quit_stops_services: AtomicBool,
    connections: AtomicUsize,
    connections_changed: Notify,
}

impl Default for ExitCoordinator {
    fn default() -> Self {
        Self {
            phase: AtomicU8::new(RUNNING),
            force_exit: AtomicBool::new(false),
            quit_stops_services: AtomicBool::new(true),
            connections: AtomicUsize::new(0),
            connections_changed: Notify::new(),
        }
    }
}

impl ExitCoordinator {
    fn begin_connection(&self) -> Result<ConnectionGuard<'_>, String> {
        self.connections.fetch_add(1, Ordering::SeqCst);
        let guard = ConnectionGuard(self);
        if self.phase.load(Ordering::SeqCst) == RUNNING {
            Ok(guard)
        } else {
            Err("HomeLook 正在退出".into())
        }
    }

    async fn wait_for_connections(&self) {
        loop {
            let changed = self.connections_changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if self.connections.load(Ordering::SeqCst) == 0 {
                return;
            }
            changed.await;
        }
    }
}

struct ConnectionGuard<'a>(&'a ExitCoordinator);

impl Drop for ConnectionGuard<'_> {
    fn drop(&mut self) {
        self.0.connections.fetch_sub(1, Ordering::SeqCst);
        self.0.connections_changed.notify_waiters();
    }
}

#[tauri::command]
async fn get_state(shared: State<'_, AppShared>) -> Result<UiState, String> {
    Ok(shared.host.lock().await.ui_state())
}

#[tauri::command]
async fn check_for_updates() -> Result<updater::UpdateInfo, String> {
    updater::check_latest_release().await
}

#[tauri::command]
async fn open_release_page(release_url: String) -> Result<(), String> {
    updater::open_release_page(&release_url).await
}

#[tauri::command]
async fn set_host_enabled(
    app: AppHandle,
    shared: State<'_, AppShared>,
    enabled: bool,
) -> Result<UiState, String> {
    update_host(&app, &shared.host, true, |mgr| {
        mgr.set_enabled_flag(enabled);
        Ok(())
    }).await
}

#[tauri::command]
async fn rotate_passcode(app: AppHandle, shared: State<'_, AppShared>) -> Result<UiState, String> {
    update_host(&app, &shared.host, false, |mgr| {
        mgr.rotate_passcode();
        Ok(())
    }).await
}

#[tauri::command]
async fn set_custom_passcode(
    app: AppHandle,
    shared: State<'_, AppShared>,
    passcode: String,
) -> Result<UiState, String> {
    update_host(&app, &shared.host, false, |mgr| {
        mgr.set_custom_passcode(&passcode)?;
        Ok(())
    }).await
}

#[tauri::command]
async fn save_stream_settings(
    app: AppHandle,
    shared: State<'_, AppShared>,
    settings: StreamSettings,
) -> Result<UiState, String> {
    apply_stream_settings_with_emit(&app, &shared.host, settings).await
}

#[tauri::command]
async fn set_window_theme(app: AppHandle, dark: bool) -> Result<(), String> {
    native_ui::apply_main_window_effects(&app, dark).await
}

#[tauri::command]
async fn set_autostart(
    app: AppHandle,
    shared: State<'_, AppShared>,
    enabled: bool,
) -> Result<UiState, String> {
    let _update = shared.autostart_update.lock().await;
    tokio::task::spawn_blocking(move || autostart::set_autostart_enabled(enabled))
        .await
        .map_err(|error| error.to_string())??;
    let ui = shared.host.lock().await.ui_state();
    let _ = app.emit("homelook://state", &ui);
    Ok(ui)
}

#[tauri::command]
async fn set_prelogin_unlock(
    app: AppHandle,
    shared: State<'_, AppShared>,
    enabled: bool,
) -> Result<UiState, String> {
    let _update = shared.autostart_update.lock().await;
    tokio::task::spawn_blocking(move || autostart::set_prelogin_unlock_enabled(enabled))
        .await
        .map_err(|error| error.to_string())??;
    let ui = shared.host.lock().await.ui_state();
    let _ = app.emit("homelook://state", &ui);
    Ok(ui)
}

#[tauri::command]
async fn set_quit_stops_services(
    app: AppHandle,
    shared: State<'_, AppShared>,
    enabled: bool,
) -> Result<UiState, String> {
    shared.exit.quit_stops_services.store(enabled, Ordering::SeqCst);
    let ui = {
        let mut mgr = shared.host.lock().await;
        mgr.set_quit_stops_services(enabled);
        mgr.ui_state()
    };
    let _ = app.emit("homelook://state", &ui);
    Ok(ui)
}

#[tauri::command]
async fn request_app_quit(app: AppHandle, shared: State<'_, AppShared>) -> Result<(), String> {
    if shared.exit.quit_stops_services.load(Ordering::SeqCst) {
        tray::request_forced_exit(&app);
    } else if let Some(main_win) = app.get_webview_window("main") {
        let _ = main_win.hide();
    }
    Ok(())
}

#[tauri::command]
async fn save_security_settings(
    app: AppHandle,
    shared: State<'_, AppShared>,
    auto_lock_on_disconnect: bool,
    default_privacy_mode: bool,
    default_virtual_display: Option<bool>,
) -> Result<UiState, String> {
    apply_security_settings(
        &app,
        &shared.host,
        auto_lock_on_disconnect,
        default_privacy_mode,
        default_virtual_display,
    )
    .await
}

#[tauri::command]
async fn open_permission_settings(
    app: AppHandle,
    shared: State<'_, AppShared>,
    kind: String,
) -> Result<UiState, String> {
    open_host_permission(&app, &shared.host, &kind).await
}

#[tauri::command]
async fn save_bootstrap_peers(
    app: AppHandle,
    shared: State<'_, AppShared>,
    peers: Vec<String>,
) -> Result<UiState, String> {
    protocol::validate_bootstrap_peers(&peers)?;
    update_host(&app, &shared.host, false, |mgr| {
        mgr.set_bootstrap_peers(peers);
        Ok(())
    }).await
}

#[tauri::command]
async fn remove_recent_peer(
    shared: State<'_, AppShared>,
    device_id: String,
) -> Result<UiState, String> {
    let mut mgr = shared.host.lock().await;
    mgr.remove_recent_peer(&device_id);
    Ok(mgr.ui_state())
}

#[tauri::command]
async fn wake_recent_peer(shared: State<'_, AppShared>, device_id: String) -> Result<(), String> {
    let mac = shared.host.lock().await.recent_peer_mac(&device_id)?;
    tokio::task::spawn_blocking(move || wol::send_wol(&mac))
        .await
        .map_err(|e| e.to_string())?
}

#[tauri::command]
async fn probe_bootstrap_peers(shared: State<'_, AppShared>) -> Result<Vec<PeerProbeResult>, String> {
    let peers = shared.host.lock().await.bootstrap_peers();
    Ok(host::probe_bootstrap_peers_list(peers).await)
}

#[tauri::command]
async fn get_mobile_web_access(shared: State<'_, AppShared>) -> Result<MobileWebAccess, String> {
    host::mobile_web_access(&shared.host).await
}

#[tauri::command]
async fn release_mobile_web_pin(shared: State<'_, AppShared>, release_id: u32) -> Result<(), String> {
    shared.host.lock().await.release_mobile_web_pin(release_id);
    Ok(())
}

#[tauri::command]
async fn install_virtual_mic(
    app: AppHandle,
    shared: State<'_, AppShared>,
) -> Result<UiState, String> {
    crate::virtual_mic::install_virtual_mic().await?;
    let ui = shared.host.lock().await.ui_state();
    let _ = app.emit("homelook://state", ui.clone());
    Ok(ui)
}

#[tauri::command]
async fn connect_remote(
    app: AppHandle,
    shared: State<'_, AppShared>,
    device_id: String,
    passcode: String,
) -> Result<ConnectResult, String> {
    let _connection = shared.exit.begin_connection()?;
    host::CONNECTING_MAC
        .scope(
            Default::default(),
            connect_to_remote(&app, &shared.host, &shared.sessions, &device_id, &passcode),
        )
        .await
}

#[cfg(target_os = "macos")]
fn dispatch_macos_remote_menu(handle: &AppHandle, action: &str) {
    let windows = handle.webview_windows();
    let target = windows
        .iter()
        .find(|(label, win)| {
            label.starts_with("session-") && win.is_focused().unwrap_or(false)
        })
        .or_else(|| {
            windows
                .iter()
                .find(|(label, _)| label.starts_with("session-") && !label.contains("-split-"))
        })
        .or_else(|| windows.iter().find(|(label, _)| label.starts_with("session-")));
    if let Some((_, win)) = target {
        if let Ok(arg) = serde_json::to_string(action) {
            let _ = win.eval(&format!("window.__HOMELOOK_MENU_ACTION__?.({arg});"));
        }
    }
}

#[cfg(target_os = "macos")]
fn setup_macos_menu(app: &tauri::App) -> tauri::Result<()> {
    use tauri::menu::{MenuBuilder, PredefinedMenuItem, SubmenuBuilder};

    let about = PredefinedMenuItem::about(app, Some("关于 HomeLook"), None)?;
    let hide = PredefinedMenuItem::hide(app, Some("隐藏 HomeLook"))?;
    let hide_others = PredefinedMenuItem::hide_others(app, Some("隐藏其他"))?;
    let show_all = PredefinedMenuItem::show_all(app, Some("全部显示"))?;
    let quit = PredefinedMenuItem::quit(app, Some("退出 HomeLook"))?;
    let app_menu = SubmenuBuilder::new(app, "HomeLook")
        .item(&about)
        .separator()
        .item(&hide)
        .item(&hide_others)
        .item(&show_all)
        .separator()
        .item(&quit)
        .build()?;

    let undo = PredefinedMenuItem::undo(app, Some("撤销"))?;
    let redo = PredefinedMenuItem::redo(app, Some("重做"))?;
    let cut = PredefinedMenuItem::cut(app, Some("剪切"))?;
    let copy = PredefinedMenuItem::copy(app, Some("拷贝"))?;
    let paste = PredefinedMenuItem::paste(app, Some("粘贴"))?;
    let select_all = PredefinedMenuItem::select_all(app, Some("全选"))?;
    let edit_menu = SubmenuBuilder::new(app, "编辑")
        .item(&undo)
        .item(&redo)
        .separator()
        .item(&cut)
        .item(&copy)
        .item(&paste)
        .item(&select_all)
        .build()?;

    let remote_menu = SubmenuBuilder::new(app, "远控")
        .text("remote_toggle_bar", "显示/隐藏工具栏")
        .text("remote_stream_settings", "串流设置…")
        .text("remote_keys", "快捷组合键…")
        .text("remote_clipboard", "剪贴板…")
        .separator()
        .text("remote_privacy", "隐私屏")
        .text("remote_vdd", "虚拟屏")
        .text("remote_stats", "性能统计")
        .separator()
        .text("remote_fullscreen", "切换全屏")
        .text("remote_mini", "切换小窗")
        .separator()
        .text("remote_disconnect", "断开远控")
        .build()?;

    let minimize = PredefinedMenuItem::minimize(app, Some("最小化"))?;
    let maximize = PredefinedMenuItem::maximize(app, Some("缩放"))?;
    let close_window = PredefinedMenuItem::close_window(app, Some("关闭窗口"))?;
    let window_menu = SubmenuBuilder::new(app, "窗口")
        .item(&minimize)
        .item(&maximize)
        .item(&close_window)
        .build()?;

    let menu = MenuBuilder::new(app)
        .items(&[&app_menu, &edit_menu, &remote_menu, &window_menu])
        .build()?;
    app.set_menu(menu)?;
    app.on_menu_event(|handle, event| {
        let action = match event.id().as_ref() {
            "remote_toggle_bar" => "toggle_bar",
            "remote_stream_settings" => "stream_settings",
            "remote_keys" => "keys",
            "remote_clipboard" => "clipboard",
            "remote_privacy" => "privacy",
            "remote_vdd" => "vdd",
            "remote_stats" => "stats",
            "remote_fullscreen" => "fullscreen",
            "remote_mini" => "mini",
            "remote_disconnect" => "disconnect",
            _ => return,
        };
        dispatch_macos_remote_menu(handle, action);
    });
    Ok(())
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    #[cfg(target_os = "macos")]
    {
        let args: Vec<String> = std::env::args().collect();
        if args.iter().any(|arg| arg == "--prelogin-host") {
            let user = args
                .windows(2)
                .find_map(|pair| (pair[0] == "--user").then(|| pair[1].clone()))
                .or_else(|| std::env::var("USER").ok())
                .unwrap_or_default();
            if !user.trim().is_empty() {
                host::run_prelogin_host(user);
            }
            return;
        }
    }
    let _primary_lock = match try_acquire_primary_or_focus_existing() {
        SingleInstanceResult::Acquired(lock) => lock,
        SingleInstanceResult::FocusedExisting => return,
        SingleInstanceResult::Unavailable(error) => {
            eprintln!("{error}");
            return;
        }
    };
    crate::protocol::install_crypto_provider();

    let mut context = tauri::generate_context!();
    if autostart::launched_from_autostart() {
        // Set visibility before Tauri creates the window so login never flashes it.
        if let Some(main) = context
            .config_mut()
            .app
            .windows
            .iter_mut()
            .find(|win| win.label == "main")
        {
            main.visible = false;
        }
    }
    let shared_slot = Arc::new(OnceLock::<AppShared>::new());
    let setup_slot = shared_slot.clone();
    let app = tauri::Builder::default()
        .setup(move |app| {
            let handle = app.handle().clone();
            let (focus, handshake, token) = prepare_focus_server()?;
            let host = HostManager::load(&handle, token, handshake.is_some());
            let initial_quit_stops = tauri::async_runtime::block_on(async {
                host.lock().await.quit_stops_services()
            });
            let exit = Arc::new(ExitCoordinator::default());
            exit.quit_stops_services.store(initial_quit_stops, Ordering::SeqCst);
            let shared = AppShared {
                host: host.clone(),
                sessions: SessionManager::new(),
                exit,
                vdd_lifecycle: Arc::new(Mutex::new(())),
                autostart_update: Arc::new(Mutex::new(())),
            };
            let _ = setup_slot.set(shared.clone());
            app.manage(shared.clone());

            tray::setup_tray(&handle)?;
            #[cfg(target_os = "macos")]
            setup_macos_menu(app)?;
            native_ui::init_main_window_effects(&handle, true);

            if let Some(main_win) = app.get_webview_window("main") {
                let win_clone = main_win.clone();
                main_win.on_window_event(move |event| {
                    if let WindowEvent::CloseRequested { api, .. } = event {
                        api.prevent_close();
                        let _ = win_clone.hide();
                    }
                });
            }

            start_focus_server(handle.clone(), host.clone(), focus);
            start_handshake_server(handle.clone(), host.clone(), handshake);
            #[cfg(unix)]
            {
                let signal_handle = handle.clone();
                tauri::async_runtime::spawn(async move {
                    use tokio::signal::unix::{signal, SignalKind};
                    let mut sigterm = signal(SignalKind::terminate()).ok();
                    let mut sigint = signal(SignalKind::interrupt()).ok();
                    match (sigterm.as_mut(), sigint.as_mut()) {
                        (Some(term), Some(int)) => {
                            tokio::select! {
                                _ = term.recv() => eprintln!("[HomeLook] 收到 SIGTERM，正在优雅退出"),
                                _ = int.recv() => eprintln!("[HomeLook] 收到 SIGINT，正在优雅退出"),
                            }
                            tray::request_forced_exit(&signal_handle);
                        }
                        (Some(term), None) => {
                            if term.recv().await.is_some() {
                                eprintln!("[HomeLook] 收到 SIGTERM，正在优雅退出");
                                tray::request_forced_exit(&signal_handle);
                            }
                        }
                        (None, Some(int)) => {
                            if int.recv().await.is_some() {
                                eprintln!("[HomeLook] 收到 SIGINT，正在优雅退出");
                                tray::request_forced_exit(&signal_handle);
                            }
                        }
                        (None, None) => {}
                    }
                });
            }
            tauri::async_runtime::spawn(async move {
                if vdd_client::is_supported() {
                    let _vdd = shared.vdd_lifecycle.lock().await;
                    // shutdown_host takes the host lock before stopping the service.
                    let host_state = shared.host.lock().await;
                    if host_state.config_snapshot().host_enabled {
                        let exit = shared.exit.clone();
                        let started = tokio::task::spawn_blocking(move || {
                            if exit.phase.load(Ordering::SeqCst) != RUNNING {
                                return;
                            }
                            if let Err(error) =
                                vdd_client::ensure_service_started(std::process::id())
                            {
                                eprintln!("虚拟显示器服务启动失败: {error}");
                            }
                            if exit.phase.load(Ordering::SeqCst) == RUNNING {
                                if let Err(error) = vdd_client::ensure_moonlight_worker_started() {
                                    eprintln!("MoonlightWeb Worker 启动失败: {error}");
                                }
                            }
                        })
                        .await;
                        if let Err(error) = started {
                            eprintln!("服务启动任务失败: {error}");
                        }
                    }
                }
                if shared.exit.phase.load(Ordering::SeqCst) != RUNNING {
                    return;
                }
                start_or_restart_host(&handle, &host).await;
                let _ = handle.emit("homelook://state", host.lock().await.ui_state());
                spawn_monitor_loop(handle, host);
            });

            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            get_state,
            check_for_updates,
            open_release_page,
            set_host_enabled,
            rotate_passcode,
            set_custom_passcode,
            save_stream_settings,
            set_window_theme,
            set_autostart,
            set_prelogin_unlock,
            set_quit_stops_services,
            request_app_quit,
            save_security_settings,
            open_permission_settings,
            save_bootstrap_peers,
            remove_recent_peer,
            wake_recent_peer,
            probe_bootstrap_peers,
            get_mobile_web_access,
            release_mobile_web_pin,
            install_virtual_mic,
            connect_remote
        ])
        .build(context)
        .expect("error while building HomeLook");

    let handle = app.handle().clone();
    let mut exit_code = app.run_return(|handle, event| match event {
        #[cfg(target_os = "macos")]
        RunEvent::Reopen { .. } => {
            native_ui::clear_privacy_curtain_sync();
            tray::reveal_main_window(handle);
        }
        RunEvent::ExitRequested { api, .. } => {
            if let Some(shared) = handle.try_state::<AppShared>() {
                if shared.exit.phase.load(Ordering::SeqCst) != EXIT_APPROVED {
                    api.prevent_exit();
                    let should_stop = shared.exit.force_exit.load(Ordering::SeqCst)
                        || shared.exit.quit_stops_services.load(Ordering::SeqCst);
                    if should_stop {
                        tray::request_exit(handle);
                    } else if let Some(main_win) = handle.get_webview_window("main") {
                        let _ = main_win.hide();
                    }
                }
            }
        }
        RunEvent::Exit => {
            if let Some(shared) = handle.try_state::<AppShared>() {
                if shared.exit.phase.load(Ordering::SeqCst) != EXIT_APPROVED {
                    native_ui::clear_privacy_curtain_sync();
                    tray::stop_all_sync(&shared);
                    #[cfg(target_os = "macos")]
                    shared.exit.phase.store(EXIT_APPROVED, Ordering::SeqCst);
                }
            }
        }
        _ => {}
    });
    if let Some(shared) = shared_slot.get().cloned()
        .or_else(|| handle.try_state::<AppShared>().map(|state| state.inner().clone()))
    {
        let phase = shared.exit.phase.load(Ordering::SeqCst);
        if phase == CLEANING_UP {
            // tray::request_exit is already running (may hold vdd_lifecycle or close windows);
            // avoid re-entering block_on(cleanup_for_exit) on the main thread.
            eprintln!("[HomeLook] 退出清理进行中，执行有界同步进程停止以防死锁");
            tray::stop_all_sync(&shared);
        } else if phase != EXIT_APPROVED {
            shared.exit.phase.store(CLEANING_UP, Ordering::SeqCst);
            let cleanup = tauri::async_runtime::block_on(tokio::time::timeout(
                std::time::Duration::from_secs(6),
                tray::cleanup_for_exit(&shared),
            ))
            .unwrap_or_else(|_| Err("退出清理超时".to_string()));
            if let Err(error) = cleanup {
                eprintln!("HomeLook 退出清理失败: {error}");
                tray::stop_all_sync(&shared);
                exit_code = exit_code.max(1);
            }
        }
    }
    if exit_code != 0 {
        std::process::exit(exit_code);
    }
}
