#[cfg(not(target_os = "android"))]
mod ipc_client;

#[cfg(target_os = "android")]
mod android_service;
#[cfg(target_os = "android")]
pub mod android_vpn;

#[cfg(not(target_os = "android"))]
use ipc_client::send_daemon_request;

#[cfg(target_os = "android")]
use android_service::AndroidInnernetService;
#[cfg(target_os = "android")]
use std::sync::Arc;
#[cfg(target_os = "android")]
use std::time::Duration;

use serde_json::json;
use std::fs;
use tauri::{AppHandle, Manager};
use tauri_plugin_notification::NotificationExt;

#[cfg(not(target_os = "android"))]
use tauri::{
    menu::{Menu, MenuItem},
    tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent},
    Emitter, WindowEvent,
};
#[cfg(not(target_os = "android"))]
use tauri_plugin_autostart::ManagerExt;

#[tauri::command]
fn is_mobile() -> bool {
    cfg!(any(target_os = "android", target_os = "ios"))
}

#[tauri::command]
async fn get_networks(app: AppHandle) -> Result<serde_json::Value, String> {
    #[cfg(not(target_os = "android"))]
    {
        let _ = app;
        send_daemon_request(json!({
            "action": "list_networks"
        }))
        .await
    }
    #[cfg(target_os = "android")]
    {
        let svc = app.state::<Arc<AndroidInnernetService>>();
        let list = svc.list_networks().map_err(|e| e.to_string())?;
        serde_json::to_value(list).map_err(|e| e.to_string())
    }
}

#[tauri::command]
async fn get_status(app: AppHandle, interface: String) -> Result<serde_json::Value, String> {
    #[cfg(not(target_os = "android"))]
    {
        let _ = app;
        send_daemon_request(json!({
            "action": "get_status",
            "payload": {
                "interface": interface
            }
        }))
        .await
    }
    #[cfg(target_os = "android")]
    {
        let svc = app.state::<Arc<AndroidInnernetService>>();
        let status = svc.get_status(&interface).map_err(|e| e.to_string())?;
        serde_json::to_value(status).map_err(|e| e.to_string())
    }
}

#[tauri::command]
async fn toggle_connect(
    app: AppHandle,
    interface: String,
    enable: bool,
) -> Result<serde_json::Value, String> {
    #[cfg(not(target_os = "android"))]
    {
        let _ = app;
        let action = if enable { "up" } else { "down" };
        send_daemon_request(json!({
            "action": action,
            "payload": {
                "interface": interface
            }
        }))
        .await
    }
    #[cfg(target_os = "android")]
    {
        let svc = app.state::<Arc<AndroidInnernetService>>();
        if enable {
            svc.up(&interface).await.map_err(|e| e.to_string())?;
        } else {
            svc.down(&interface).await.map_err(|e| e.to_string())?;
        }
        Ok(json!({ "success": true }))
    }
}

#[tauri::command]
async fn get_peers(app: AppHandle, interface: String) -> Result<serde_json::Value, String> {
    #[cfg(not(target_os = "android"))]
    {
        let _ = app;
        send_daemon_request(json!({
            "action": "get_peers",
            "payload": {
                "interface": interface
            }
        }))
        .await
    }
    #[cfg(target_os = "android")]
    {
        let svc = app.state::<Arc<AndroidInnernetService>>();
        let peers = svc.get_peers(&interface).map_err(|e| e.to_string())?;
        serde_json::to_value(peers).map_err(|e| e.to_string())
    }
}

#[tauri::command]
async fn fetch_sync(app: AppHandle, interface: String) -> Result<serde_json::Value, String> {
    #[cfg(not(target_os = "android"))]
    {
        let _ = app;
        send_daemon_request(json!({
            "action": "fetch",
            "payload": {
                "interface": interface
            }
        }))
        .await
    }
    #[cfg(target_os = "android")]
    {
        let svc = app.state::<Arc<AndroidInnernetService>>();
        svc.fetch_sync(&interface).await.map_err(|e| e.to_string())?;
        Ok(json!({ "success": true }))
    }
}

#[tauri::command]
async fn install_invite(app: AppHandle, invite_toml: String) -> Result<serde_json::Value, String> {
    #[cfg(not(target_os = "android"))]
    {
        let _ = app;
        send_daemon_request(json!({
            "action": "install_invite",
            "payload": {
                "invite_toml": invite_toml,
                "listen_port": serde_json::Value::Null
            }
        }))
        .await
    }
    #[cfg(target_os = "android")]
    {
        let svc = app.state::<Arc<AndroidInnernetService>>();
        let iface = svc
            .install_invite(&invite_toml)
            .await
            .map_err(|e| e.to_string())?;
        Ok(json!({ "interface": iface }))
    }
}

#[tauri::command]
async fn import_config(app: AppHandle, config_toml: String) -> Result<serde_json::Value, String> {
    #[cfg(not(target_os = "android"))]
    {
        let _ = (app, config_toml);
        Err("Direct .conf import is only supported on Android; use an invitation .toml on desktop.".to_string())
    }
    #[cfg(target_os = "android")]
    {
        let svc = app.state::<Arc<AndroidInnernetService>>();
        let iface = svc
            .import_config(&config_toml)
            .await
            .map_err(|e| e.to_string())?;
        Ok(json!({ "interface": iface }))
    }
}

#[tauri::command]
async fn read_invite_file(path: String) -> Result<String, String> {
    fs::read_to_string(&path).map_err(|e| format!("Failed to read file {}: {}", path, e))
}

#[tauri::command]
async fn get_last_crash(app: AppHandle) -> Result<Option<String>, String> {
    #[cfg(target_os = "android")]
    {
        let base_dir = app
            .path()
            .app_data_dir()
            .or_else(|_| app.path().app_local_data_dir())
            .unwrap_or_else(|_| {
                std::path::PathBuf::from("/data/user/0/no.tonari.innernet.desktop/files")
            })
            .join("innernet");
        let path = base_dir.join("last_crash.txt");
        if path.exists() {
            Ok(fs::read_to_string(&path).ok())
        } else {
            Ok(None)
        }
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = app;
        Ok(None)
    }
}

#[tauri::command]
async fn clear_last_crash(app: AppHandle) -> Result<(), String> {
    #[cfg(target_os = "android")]
    {
        let base_dir = app
            .path()
            .app_data_dir()
            .or_else(|_| app.path().app_local_data_dir())
            .unwrap_or_else(|_| {
                std::path::PathBuf::from("/data/user/0/no.tonari.innernet.desktop/files")
            })
            .join("innernet");
        let _ = fs::remove_file(base_dir.join("last_crash.txt"));
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = app;
    }
    Ok(())
}

#[tauri::command]
async fn pick_mobile_file() -> Result<Option<String>, String> {
    #[cfg(target_os = "android")]
    {
        tauri::async_runtime::spawn_blocking(android_vpn::pick_file_content)
            .await
            .map_err(|e| format!("File picker task error: {}", e))?
            .map_err(|e| e.to_string())
    }
    #[cfg(not(target_os = "android"))]
    {
        Ok(None)
    }
}

#[tauri::command]
async fn hide_window(app: AppHandle) -> Result<(), String> {
    #[cfg(not(target_os = "android"))]
    if let Some(window) = app.get_webview_window("main") {
        window.hide().map_err(|e| e.to_string())?;
    }
    #[cfg(target_os = "android")]
    let _ = app;
    Ok(())
}

#[tauri::command]
async fn minimize_window(app: AppHandle) -> Result<(), String> {
    #[cfg(not(target_os = "android"))]
    if let Some(window) = app.get_webview_window("main") {
        window.minimize().map_err(|e| e.to_string())?;
    }
    #[cfg(target_os = "android")]
    let _ = app;
    Ok(())
}

#[tauri::command]
async fn drag_window(app: AppHandle) -> Result<(), String> {
    #[cfg(not(target_os = "android"))]
    if let Some(window) = app.get_webview_window("main") {
        window.start_dragging().map_err(|e| e.to_string())?;
    }
    #[cfg(target_os = "android")]
    let _ = app;
    Ok(())
}

#[tauri::command]
async fn ping_peer(app: AppHandle, ip: String) -> Result<f64, String> {
    #[cfg(not(target_os = "android"))]
    {
        let _ = app;
        let res = send_daemon_request(json!({
            "action": "ping",
            "payload": {
                "ip": ip
            }
        }))
        .await?;

        res.as_f64()
            .ok_or_else(|| "Invalid latency response from daemon".to_string())
    }
    #[cfg(target_os = "android")]
    {
        let svc = app.state::<Arc<AndroidInnernetService>>();
        let parsed: std::net::IpAddr = ip
            .parse()
            .map_err(|e| format!("Invalid IP address '{}': {}", ip, e))?;
        svc.ping(parsed).await.map_err(|e| e.to_string())
    }
}

#[tauri::command]
async fn is_autostart_enabled(app: AppHandle) -> Result<bool, String> {
    #[cfg(not(target_os = "android"))]
    {
        app.autolaunch().is_enabled().map_err(|e| e.to_string())
    }
    #[cfg(target_os = "android")]
    {
        let _ = app;
        Ok(false)
    }
}

#[tauri::command]
async fn toggle_autostart(app: AppHandle, enable: bool) -> Result<bool, String> {
    #[cfg(not(target_os = "android"))]
    {
        let autolaunch = app.autolaunch();
        if enable {
            autolaunch.enable().map_err(|e| e.to_string())?;
        } else {
            autolaunch.disable().map_err(|e| e.to_string())?;
        }
        autolaunch.is_enabled().map_err(|e| e.to_string())
    }
    #[cfg(target_os = "android")]
    {
        let _ = (app, enable);
        Ok(false)
    }
}

#[tauri::command]
async fn update_tray_status(
    app: AppHandle,
    is_connected: bool,
    interface: Option<String>,
    ip: Option<String>,
) -> Result<(), String> {
    #[cfg(not(target_os = "android"))]
    if let Some(tray) = app.tray_by_id("main-tray") {
        let (icon, tooltip) = if is_connected {
            let iface_str = interface.unwrap_or_else(|| "Connected".to_string());
            let ip_str = ip.map(|i| format!(" ({})", i)).unwrap_or_default();
            (
                tauri::include_image!("icons/32x32.png"),
                format!("innernet - {}{}", iface_str, ip_str),
            )
        } else {
            (
                tauri::include_image!("icons/32x32-disconnected.png"),
                "innernet - Disconnected".to_string(),
            )
        };

        tray.set_icon(Some(icon)).map_err(|e| e.to_string())?;
        tray.set_tooltip(Some(tooltip)).map_err(|e| e.to_string())?;
    }
    #[cfg(target_os = "android")]
    let _ = (app, is_connected, interface, ip);
    Ok(())
}

#[tauri::command]
async fn send_desktop_notification(
    app: AppHandle,
    title: String,
    body: String,
) -> Result<(), String> {
    app.notification()
        .builder()
        .title(title)
        .body(body)
        .show()
        .map_err(|e| e.to_string())
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    #[cfg(target_os = "android")]
    android_logger::init_once(
        android_logger::Config::default()
            .with_max_level(log::LevelFilter::Info)
            .with_tag("innernet"),
    );

    #[cfg(not(target_os = "android"))]
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();

    let builder = tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_notification::init());

    #[cfg(not(target_os = "android"))]
    let builder = builder
        .plugin(tauri_plugin_autostart::init(
            tauri_plugin_autostart::MacosLauncher::LaunchAgent,
            Some(vec!["--minimized"]),
        ))
        .setup(|app| {
            if std::env::args().any(|arg| arg == "--minimized") {
                if let Some(window) = app.get_webview_window("main") {
                    let _ = window.hide();
                }
            }
            let connect_item =
                MenuItem::with_id(app, "toggle_connect", "Toggle Connection", true, None::<&str>)?;
            let toggle_item =
                MenuItem::with_id(app, "toggle", "Show/Hide innernet", true, None::<&str>)?;
            let autostart_enabled = app.autolaunch().is_enabled().unwrap_or(false);
            let autostart_title = if autostart_enabled {
                "Start on Boot: Enabled"
            } else {
                "Start on Boot: Disabled"
            };
            let autostart_item =
                MenuItem::with_id(app, "toggle_autostart", autostart_title, true, None::<&str>)?;
            let quit_item = MenuItem::with_id(app, "quit", "Quit innernet", true, None::<&str>)?;
            let menu = Menu::with_items(
                app,
                &[&connect_item, &toggle_item, &autostart_item, &quit_item],
            )?;
            let icon = tauri::include_image!("icons/32x32.png");

            let tray = TrayIconBuilder::with_id("main-tray")
                .icon(icon)
                .menu(&menu)
                .show_menu_on_left_click(false)
                .tooltip("innernet")
                .on_menu_event(|app, event| match event.id.as_ref() {
                    "toggle_connect" => {
                        let _ = app.emit("tray-toggle-connect", ());
                    }
                    "toggle_autostart" => {
                        let autolaunch = app.autolaunch();
                        let currently_enabled = autolaunch.is_enabled().unwrap_or(false);
                        if currently_enabled {
                            let _ = autolaunch.disable();
                            log::info!("Autostart on boot disabled");
                        } else {
                            let _ = autolaunch.enable();
                            log::info!("Autostart on boot enabled");
                        }
                    }
                    "toggle" => {
                        if let Some(window) = app.get_webview_window("main") {
                            let is_visible = window.is_visible().unwrap_or(false);
                            let is_minimized = window.is_minimized().unwrap_or(false);
                            if is_visible && !is_minimized {
                                let _ = window.minimize();
                            } else {
                                let _ = window.show();
                                let _ = window.unminimize();
                                let _ = window.set_focus();
                            }
                        }
                    }
                    "quit" => {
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
                        let app = tray.app_handle();
                        if let Some(window) = app.get_webview_window("main") {
                            let is_visible = window.is_visible().unwrap_or(false);
                            let is_minimized = window.is_minimized().unwrap_or(false);
                            if is_visible && !is_minimized {
                                let _ = window.minimize();
                            } else {
                                let _ = window.show();
                                let _ = window.unminimize();
                                let _ = window.set_focus();
                            }
                        }
                    }
                })
                .build(app)?;

            app.manage(tray);

            Ok(())
        })
        .on_window_event(|window, event| {
            if let WindowEvent::CloseRequested { api, .. } = event {
                api.prevent_close();
                let _ = window.minimize();
            }
        });

    #[cfg(target_os = "android")]
    let builder = builder.setup(|app| {
        let base_dir = app
            .path()
            .app_data_dir()
            .or_else(|_| app.path().app_local_data_dir())
            .unwrap_or_else(|_| {
                std::path::PathBuf::from("/data/user/0/no.tonari.innernet.desktop/files")
            })
            .join("innernet");
        let crash_dir = base_dir.clone();
        std::panic::set_hook(Box::new(move |info| {
            let msg = format!("Rust panic: {}", info);
            log::error!("{}", msg);
            let _ = std::fs::create_dir_all(&crash_dir);
            let _ = std::fs::write(crash_dir.join("last_crash.txt"), msg);
        }));
        let service = Arc::new(AndroidInnernetService::new(base_dir));
        service.clone().spawn_refresher(Duration::from_secs(60));
        app.manage(service);
        Ok(())
    });

    builder
        .invoke_handler(tauri::generate_handler![
            is_mobile,
            get_last_crash,
            clear_last_crash,
            get_networks,
            get_status,
            toggle_connect,
            get_peers,
            fetch_sync,
            install_invite,
            import_config,
            read_invite_file,
            pick_mobile_file,
            hide_window,
            minimize_window,
            drag_window,
            is_autostart_enabled,
            toggle_autostart,
            ping_peer,
            update_tray_status,
            send_desktop_notification
        ])
        .run(tauri::generate_context!())
        .expect("error while running innernet application");
}
