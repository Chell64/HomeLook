use crate::host::{start_or_restart_host, HostManager};
use crate::proxy::SessionManager;
use std::sync::Arc;
use tauri::menu::{Menu, MenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Manager};
use tokio::sync::Mutex;

pub fn setup_tray(
    app: &AppHandle,
    host_state: Arc<Mutex<HostManager>>,
    session_state: Arc<Mutex<SessionManager>>,
) -> tauri::Result<()> {
    let show_item = MenuItem::with_id(app, "show", "打开 HomeLook", true, None::<&str>)?;
    let toggle_item = MenuItem::with_id(app, "toggle_host", "切换被控开关", true, None::<&str>)?;
    let quit_item = MenuItem::with_id(app, "quit", "退出", true, None::<&str>)?;
    let menu = Menu::with_items(app, &[&show_item, &toggle_item, &quit_item])?;

    let mut builder = TrayIconBuilder::new()
        .menu(&menu)
        .tooltip("HomeLook")
        .show_menu_on_left_click(false)
        .on_menu_event(move |app, event| match event.id().as_ref() {
            "show" => reveal_main_window(app),
            "toggle_host" => {
                let app_c = app.clone();
                let hs = Arc::clone(&host_state);
                tauri::async_runtime::spawn(async move {
                    let _ = {
                        let mut mgr = hs.lock().await;
                        let v = !mgr.config_snapshot().host_enabled;
                        mgr.set_enabled_flag(v);
                    };
                    start_or_restart_host(&app_c, &hs).await;
                });
            }
            "quit" => {
                let hs = Arc::clone(&host_state);
                let ss = Arc::clone(&session_state);
                tauri::async_runtime::spawn(async move {
                    hs.lock().await.stop_children_sync();
                    ss.lock().await.close_all_sync();
                });
                app.exit(0);
            }
            _ => {}
        })
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                reveal_main_window(tray.app_handle());
            }
        });

    if let Some(icon) = app.default_window_icon().cloned() {
        builder = builder.icon(icon);
    }

    builder.build(app)?;
    Ok(())
}

fn reveal_main_window(app: &AppHandle) {
    if let Some(win) = app.get_webview_window("main") {
        let _ = win.show();
        let _ = win.unminimize();
        let _ = win.set_focus();
    }
}
