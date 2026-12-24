use crate::host::{
    resume_host_after_failed_shutdown, shutdown_host, sweep_client_orphans, update_host,
};
use crate::proxy::shutdown_all_sessions;
use crate::{AppShared, CLEANING_UP, EXIT_APPROVED, RUNNING};
use std::sync::atomic::Ordering;
use std::time::Duration;
use tauri::menu::{Menu, MenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Emitter, Manager};

pub fn setup_tray(app: &AppHandle) -> tauri::Result<()> {
    let show_item = MenuItem::with_id(app, "show", "打开 HomeLook", true, None::<&str>)?;
    let toggle_item = MenuItem::with_id(app, "toggle_host", "切换被控开关", true, None::<&str>)?;
    let quit_item = MenuItem::with_id(app, "quit", "完全退出并停止服务", true, None::<&str>)?;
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
            "quit" => request_forced_exit(app),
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

pub(crate) fn request_forced_exit(app: &AppHandle) {
    if let Some(shared) = app.try_state::<AppShared>() {
        shared.exit.force_exit.store(true, Ordering::SeqCst);
    }
    request_exit(app);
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
            Ok(()) => app.exit(0),
            Err(error) => {
                let message = format!("退出清理失败: {error}");
                eprintln!("[HomeLook] {message}");
                resume_host_after_failed_shutdown(&shared.host, &message).await;
                let ui = shared.host.lock().await.ui_state();
                let _ = app.emit("homelook://state", ui);
                if let Some(window) = app.get_webview_window("main") {
                    let _ = window.show();
                    let _ = window.set_focus();
                }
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
    // Finish startup first. shutdown_host releases the lease and stops both services.
    let _vdd = shared.vdd_lifecycle.lock().await;
    // The run loop's final cleanup may have waited here for the tray exit task.
    if shared.exit.phase.load(Ordering::SeqCst) == EXIT_APPROVED {
        return Ok(());
    }
    let (mut host, sessions) = tokio::join!(
        shutdown_host(&shared.host),
        cleanup_sessions_for_exit(shared)
    );
    if sessions.is_ok() {
        if let Err(error) = sweep_client_orphans(&shared.host).await {
            eprintln!("[HomeLook] 清理残留客户端隧道失败: {error}");
        }
    }
    if let Err(error) = &mut host {
        // Reap remaining children without retrying service shutdown or losing its error.
        let mut state = shared.host.clone().lock_owned().await;
        if state.has_running_children() {
            if let Err(join_error) =
                tokio::task::spawn_blocking(move || state.stop_children_sync()).await
            {
                *error = format!("{error}；停止被控进程任务失败: {join_error}");
            }
        }
    }
    match (host, sessions) {
        (Ok(()), Ok(())) if shared.host.lock().await.has_running_children() => {
            Err("仍有被控进程在运行".into())
        }
        (Ok(()), Ok(())) => {
            shared.exit.phase.store(EXIT_APPROVED, Ordering::SeqCst);
            Ok(())
        }
        (Err(err), Ok(())) | (Ok(()), Err(err)) => Err(err),
        (Err(host), Err(sessions)) => Err(format!("{host}；{sessions}")),
    }
}

pub(crate) fn stop_all_sync(shared: &AppShared) {
    let host_deadline = std::time::Instant::now() + Duration::from_millis(400);
    let mut host_stopped = false;
    while std::time::Instant::now() < host_deadline {
        if let Ok(mut mgr) = shared.host.try_lock() {
            mgr.stop_children_sync();
            host_stopped = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(15));
    }
    if !host_stopped {
        eprintln!("[HomeLook] 同步退出清理未能获取主机锁，继续停止客户端隧道");
    }
    let session_deadline = std::time::Instant::now() + Duration::from_millis(400);
    while std::time::Instant::now() < session_deadline {
        if let Ok(mut sessions) = shared.sessions.try_lock() {
            sessions.close_all_sync();
            break;
        }
        std::thread::sleep(Duration::from_millis(15));
    }
    crate::host::sweep_all_unix_orphans_sync();
}
