mod host;
mod native_ui;
mod protocol;
mod proxy;
mod tray;

use crate::host::{
    apply_security_settings, apply_stream_settings_with_emit, open_host_permission,
    prepare_focus_server, spawn_monitor_loop, start_focus_server, start_handshake_server,
    start_or_restart_host, try_acquire_primary_or_focus_existing, update_host, HostManager,
    SingleInstanceResult, StreamSettings, UiState,
};
use crate::proxy::{connect_to_remote, ConnectResult, SessionManager};
use std::sync::atomic::{AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use tauri::{AppHandle, Manager, RunEvent, State, WindowEvent};
use tokio::sync::{Mutex, Notify};

#[derive(Clone)]
struct AppShared {
    host: Arc<Mutex<HostManager>>,
    sessions: Arc<Mutex<SessionManager>>,
    exit: Arc<ExitCoordinator>,
}

const RUNNING: u8 = 0;
const CLEANING_UP: u8 = 1;
const EXIT_APPROVED: u8 = 2;

#[derive(Default)]
struct ExitCoordinator {
    phase: AtomicU8,
    connections: AtomicUsize,
    connections_changed: Notify,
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
async fn save_security_settings(
    app: AppHandle,
    shared: State<'_, AppShared>,
    auto_lock_on_disconnect: bool,
    default_privacy_mode: bool,
) -> Result<UiState, String> {
    apply_security_settings(&app, &shared.host, auto_lock_on_disconnect, default_privacy_mode).await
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
async fn connect_remote(
    app: AppHandle,
    shared: State<'_, AppShared>,
    device_id: String,
    passcode: String,
) -> Result<ConnectResult, String> {
    let _connection = shared.exit.begin_connection()?;
    connect_to_remote(&app, &shared.host, &shared.sessions, &device_id, &passcode).await
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let _primary_lock = match try_acquire_primary_or_focus_existing() {
        SingleInstanceResult::Acquired(lock) => lock,
        SingleInstanceResult::FocusedExisting => return,
        SingleInstanceResult::Unavailable(error) => {
            eprintln!("{error}");
            return;
        }
    };
    crate::protocol::install_crypto_provider();

    let shared_slot = Arc::new(OnceLock::<AppShared>::new());
    let setup_slot = shared_slot.clone();
    let app = tauri::Builder::default()
        .setup(move |app| {
            let handle = app.handle().clone();
            let (focus, handshake, token) = prepare_focus_server()?;
            let host = HostManager::load(&handle, token, handshake.is_some());
            let shared = AppShared {
                host: host.clone(),
                sessions: SessionManager::new(),
                exit: Arc::new(ExitCoordinator::default()),
            };
            let _ = setup_slot.set(shared.clone());
            app.manage(shared);

            tray::setup_tray(&handle)?;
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
            tauri::async_runtime::spawn(async move {
                start_or_restart_host(&handle, &host).await;
                spawn_monitor_loop(handle, host);
            });

            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            get_state,
            set_host_enabled,
            rotate_passcode,
            set_custom_passcode,
            save_stream_settings,
            set_window_theme,
            save_security_settings,
            open_permission_settings,
            save_bootstrap_peers,
            remove_recent_peer,
            connect_remote
        ])
        .build(tauri::generate_context!())
        .expect("error while building HomeLook");

    let handle = app.handle().clone();
    let mut exit_code = app.run_return(|handle, event| match event {
        #[cfg(target_os = "macos")]
        RunEvent::Reopen { .. } => {
            native_ui::clear_privacy_curtain_sync();
            tray::reveal_main_window(handle);
        }
        RunEvent::ExitRequested { api, .. } => {
            native_ui::clear_privacy_curtain_sync();
            if let Some(shared) = handle.try_state::<AppShared>() {
                if shared.exit.phase.load(Ordering::SeqCst) != EXIT_APPROVED {
                    api.prevent_exit();
                    tray::request_exit(handle);
                }
            }
        }
        RunEvent::Exit => {
            native_ui::clear_privacy_curtain_sync();
            if let Some(shared) = handle.try_state::<AppShared>() {
                if shared.exit.phase.load(Ordering::SeqCst) != EXIT_APPROVED {
                    shared.exit.phase.store(CLEANING_UP, Ordering::SeqCst);
                    if let Ok(mut host) = shared.host.try_lock() {
                        host.request_shutdown();
                    }
                }
            }
        }
        _ => {}
    });
    if let Some(shared) = shared_slot.get().cloned()
        .or_else(|| handle.try_state::<AppShared>().map(|state| state.inner().clone()))
    {
        if shared.exit.phase.load(Ordering::SeqCst) != EXIT_APPROVED {
            if let Err(error) = tauri::async_runtime::block_on(tray::cleanup_for_exit(&shared)) {
                eprintln!("HomeLook 退出清理失败: {error}");
                exit_code = exit_code.max(1);
            }
        }
    }
    if exit_code != 0 {
        std::process::exit(exit_code);
    }
}
