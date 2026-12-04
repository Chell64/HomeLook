mod host;
mod protocol;
mod proxy;
mod tray;

use crate::host::{
    spawn_monitor_loop, start_or_restart_host, sync_moonlightweb_local_core, HostManager,
    StreamSettings, UiState, MOONLIGHT_HTTPS_PORT,
};
use crate::proxy::{connect_to_remote, ConnectResult, SessionManager};
use std::sync::Arc;
use tauri::{AppHandle, Emitter, Manager, RunEvent, State, WindowEvent};
use tokio::sync::Mutex;

struct AppShared {
    host: Arc<Mutex<HostManager>>,
    sessions: Arc<Mutex<SessionManager>>,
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
    {
        let mut mgr = shared.host.lock().await;
        mgr.set_enabled_flag(enabled);
    }
    start_or_restart_host(&app, &shared.host).await;
    Ok(shared.host.lock().await.ui_state())
}

#[tauri::command]
async fn rotate_passcode(app: AppHandle, shared: State<'_, AppShared>) -> Result<UiState, String> {
    {
        let mut mgr = shared.host.lock().await;
        mgr.rotate_passcode();
    }
    start_or_restart_host(&app, &shared.host).await;
    Ok(shared.host.lock().await.ui_state())
}

#[tauri::command]
async fn set_custom_passcode(
    app: AppHandle,
    shared: State<'_, AppShared>,
    passcode: String,
) -> Result<UiState, String> {
    {
        let mut mgr = shared.host.lock().await;
        mgr.set_custom_passcode(&passcode)?;
    }
    start_or_restart_host(&app, &shared.host).await;
    Ok(shared.host.lock().await.ui_state())
}

#[tauri::command]
async fn save_stream_settings(
    shared: State<'_, AppShared>,
    settings: StreamSettings,
) -> Result<UiState, String> {
    {
        let mut mgr = shared.host.lock().await;
        mgr.set_stream_settings(settings.clone());
    }
    let _ = sync_moonlightweb_local_core(MOONLIGHT_HTTPS_PORT, Some(&settings)).await;
    Ok(shared.host.lock().await.ui_state())
}

#[tauri::command]
async fn save_bootstrap_peers(
    app: AppHandle,
    shared: State<'_, AppShared>,
    peers: Vec<String>,
) -> Result<UiState, String> {
    {
        let mut mgr = shared.host.lock().await;
        mgr.set_bootstrap_peers(peers);
    }
    start_or_restart_host(&app, &shared.host).await;
    Ok(shared.host.lock().await.ui_state())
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
    connect_to_remote(&app, &shared.host, &shared.sessions, &device_id, &passcode).await
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    crate::protocol::install_crypto_provider();

    let app = tauri::Builder::default()
        .setup(|app| {
            let handle = app.handle().clone();
            let host_mgr = HostManager::load(&handle);
            let session_mgr = SessionManager::new();

            app.manage(AppShared {
                host: Arc::clone(&host_mgr),
                sessions: Arc::clone(&session_mgr),
            });

            tray::setup_tray(&handle, Arc::clone(&host_mgr), Arc::clone(&session_mgr))?;

            if let Some(main_win) = app.get_webview_window("main") {
                let win_clone = main_win.clone();
                main_win.on_window_event(move |event| {
                    if let WindowEvent::CloseRequested { api, .. } = event {
                        api.prevent_close();
                        let _ = win_clone.hide();
                    }
                });
            }

            let startup_app = handle.clone();
            let startup_host = Arc::clone(&host_mgr);
            tauri::async_runtime::spawn(async move {
                start_or_restart_host(&startup_app, &startup_host).await;
                let ui = startup_host.lock().await.ui_state();
                let _ = startup_app.emit("homelook://state", ui);
                spawn_monitor_loop(startup_app, startup_host);
            });

            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            get_state,
            set_host_enabled,
            rotate_passcode,
            set_custom_passcode,
            save_stream_settings,
            save_bootstrap_peers,
            remove_recent_peer,
            connect_remote
        ])
        .build(tauri::generate_context!())
        .expect("error while building HomeLook");

    app.run(|app_handle, event| {
        if let RunEvent::Exit = event {
            if let Some(shared) = app_handle.try_state::<AppShared>() {
                if let Ok(mut mgr) = shared.host.try_lock() {
                    mgr.stop_children_sync();
                };
                if let Ok(mut sm) = shared.sessions.try_lock() {
                    sm.close_all_sync();
                };
            }
        }
    });
}
