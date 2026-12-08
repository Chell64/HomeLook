use crate::host::{resume_host_after_failed_shutdown, shutdown_host, update_host};
use crate::proxy::shutdown_all_sessions;
use crate::{vdd_client, AppShared, CLEANING_UP, EXIT_APPROVED, RUNNING};
use std::sync::atomic::Ordering;
use std::time::Duration;
use tauri::menu::{Menu, MenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Emitter, Manager};

pub fn setup_tray(app: &AppHandle) -> tauri::Result<()> {
    let show_item = MenuItem::with_id(app, "show", "打开 HomeLook", true, None::<&str>)?;
    let toggle_item = MenuItem::with_id(app, "toggle_host", "切换被控开关", true, None::<&str>)?;
    let quit_item = MenuItem::with_id(app, "quit", "退出", true, None::<&str>)?;
    let menu = Menu::with_items(app, &[&show_item, &toggle_item, &quit_item])?;

    let mut builder = TrayIconBuilder::new()
        .menu(&menu)
        .tooltip("HomeLook")
        .show_menu_on_left_click(false)
        .on_menu_event(|app, event| match event.id().as_ref() {
            "show" => reveal_main_window(app),
            "toggle_host" => {
                if let Some(shared) = app.try_state::<AppShared>() {
                    let app = app.clone();
                    let host = shared.host.clone();
                    tauri::async_runtime::spawn(async move {
                        let _ = update_host(&app, &host, true, |mgr| {
                            mgr.set_enabled_flag(!mgr.config_snapshot().host_enabled);
                            Ok(())
                        }).await;
                    });
                }
            }
            "quit" => request_exit(app),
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

pub fn reveal_main_window(app: &AppHandle) {
    focus_main_window(app);
}

pub(crate) fn focus_main_window(app: &AppHandle) -> bool {
    let Some(win) = app.get_webview_window("main") else {
        return false;
    };
    let _ = win.unminimize();
    win.show().is_ok() && win.set_focus().is_ok()
}

pub(crate) fn request_exit(app: &AppHandle) {
    let Some(shared) = app.try_state::<AppShared>() else {
        return;
    };
    let shared = shared.inner().clone();
    if shared.exit.phase.compare_exchange(RUNNING, CLEANING_UP, Ordering::SeqCst, Ordering::SeqCst).is_err() {
        return;
    }
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        match cleanup_for_exit(&shared).await {
            Ok(()) => {
                shared.exit.phase.store(EXIT_APPROVED, Ordering::SeqCst);
                app.exit(0);
            }
            Err(error) => {
                let message = format!("退出清理失败: {error}");
                resume_host_after_failed_shutdown(&shared.host, &message).await;
                let ui = shared.host.lock().await.ui_state();
                let _ = app.emit("homelook://state", ui);
                if let Some(window) = app.get_webview_window("main") {
                    let _ = window.show();
                    let _ = window.set_focus();
                }
                eprintln!("{message}");
                shared.exit.phase.store(RUNNING, Ordering::SeqCst);
            }
        }
    });
}

async fn cleanup_sessions_for_exit(shared: &AppShared) -> Result<(), String> {
    let in_flight = shared.exit.connections.load(Ordering::SeqCst);
    shutdown_all_sessions(&shared.sessions).await?;
    if in_flight != 0 {
        tokio::time::timeout(Duration::from_secs(3), shared.exit.wait_for_connections())
            .await.map_err(|_| "仍有远程连接正在关闭".to_string())?;
        shutdown_all_sessions(&shared.sessions).await?;
    }
    Ok(())
}

pub(crate) async fn cleanup_for_exit(shared: &AppShared) -> Result<(), String> {
    let (mut host, sessions) = tokio::join!(shutdown_host(&shared.host), cleanup_sessions_for_exit(shared));
    if host.is_err() {
        let state = shared.host.clone();
        let child_stopped = tokio::task::spawn_blocking(move || {
            let Ok(mut host) = state.try_lock() else { return false };
            host.stop_children_sync();
            !host.has_running_children()
        }).await.unwrap_or(false);
        if child_stopped {
            host = shutdown_host(&shared.host).await;
        }
    }
    match (host, sessions) {
        (Ok(()), Ok(())) if !shared.host.lock().await.has_running_children() => Ok(()),
        (Ok(()), Ok(())) => Err("仍有被控进程在运行".into()),
        (Err(err), Ok(())) | (Ok(()), Err(err)) => Err(err),
        (Err(host), Err(sessions)) => Err(format!("{host}；{sessions}")),
    }?;

    // Finish startup first. Shutdown asks the service to release its lease before exiting.
    let _vdd = shared.vdd_lifecycle.lock().await;
    tokio::task::spawn_blocking(|| {
        let vdd_stopped = vdd_client::stop_service();
        let worker_stopped = vdd_client::stop_moonlight_worker_service();
        match (vdd_stopped, worker_stopped) {
            (Ok(()), Ok(())) => Ok(()),
            (Err(error), Ok(())) | (Ok(()), Err(error)) => Err(error),
            (Err(vdd), Err(worker)) => Err(format!("{vdd}；{worker}")),
        }
    })
    .await
    .map_err(|error| error.to_string())?
}
