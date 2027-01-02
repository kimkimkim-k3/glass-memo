use std::sync::Mutex;

use tauri::menu::{CheckMenuItem, Menu, MenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Emitter, Manager, WindowEvent, Wry};
use serde::Serialize;
use tauri_plugin_autostart::MacosLauncher;
use tauri_plugin_autostart::ManagerExt as AutostartExt;
use tauri_plugin_updater::UpdaterExt;

/// Always-on-top flag mirrored in Rust so the tray menu and the pin button stay in sync.
struct AppState {
    always_on_top: Mutex<bool>,
}

impl Default for AppState {
    fn default() -> Self {
        Self {
            always_on_top: Mutex::new(true),
        }
    }
}

/// Handle to the tray "항상 위 고정" check item.
struct TrayCheck(CheckMenuItem<Wry>);

fn show_main(app: &AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.show();
        let _ = window.unminimize();
        let _ = window.set_focus();
    }
}

/// Safety valve for click-through mode: releases the cursor lock, restores the window
/// and tells the web UI so its lock button stays in sync.
fn release_click_through(app: &AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.set_ignore_cursor_events(false);
    }
    show_main(app);
    let _ = app.emit("click-through-changed", false);
}

/// Applies the always-on-top flag to the window and keeps state + tray check item in sync.
fn apply_aot(app: &AppHandle, enabled: bool) -> bool {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.set_always_on_top(enabled);
    }
    if let Ok(mut guard) = app.state::<AppState>().always_on_top.lock() {
        *guard = enabled;
    }
    if let Some(tray) = app.try_state::<TrayCheck>() {
        let _ = tray.0.set_checked(enabled);
    }
    enabled
}

/// Pin button (fallback path) and tray toggle: applies the flag and tells the web UI.
#[tauri::command]
fn set_always_on_top(app: AppHandle, enabled: bool) -> bool {
    let value = apply_aot(&app, enabled);
    let _ = app.emit("aot-changed", value);
    value
}

/// Called after the web UI itself set the window flag, to sync tray/state without echoing an event.
#[tauri::command]
fn sync_aot(app: AppHandle, enabled: bool) -> bool {
    apply_aot(&app, enabled)
}

/// Sets the whole-window opacity (60–100 %) with the Win32 layered-window attribute.
#[tauri::command]
fn set_window_opacity(window: tauri::WebviewWindow, percent: f64) -> Result<(), String> {
    let clamped = percent.clamp(60.0, 100.0);
    #[cfg(target_os = "windows")]
    {
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            GetWindowLongPtrW, SetLayeredWindowAttributes, SetWindowLongPtrW, GWL_EXSTYLE,
            LWA_ALPHA, WS_EX_LAYERED,
        };
        if let Ok(hwnd) = window.hwnd() {
            let alpha = ((clamped * 255.0) / 100.0).round() as u8;
            unsafe {
                let native: windows_sys::Win32::Foundation::HWND = (hwnd.0 as isize) as _;
                let ex = GetWindowLongPtrW(native, GWL_EXSTYLE);
                SetWindowLongPtrW(native, GWL_EXSTYLE, ex | WS_EX_LAYERED as isize);
                let ok = SetLayeredWindowAttributes(native, 0, alpha, LWA_ALPHA);
                if ok == 0 {
                    return Err("SetLayeredWindowAttributes failed".to_string());
                }
            }
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = (window, clamped);
    }
    Ok(())
}

#[tauri::command]
fn get_autostart(app: AppHandle) -> Result<bool, String> {
    app.autolaunch().is_enabled().map_err(|e| e.to_string())
}

#[tauri::command]
fn set_autostart(app: AppHandle, enabled: bool) -> Result<bool, String> {
    let manager = app.autolaunch();
    if enabled {
        manager.enable()
    } else {
        manager.disable()
    }
    .map_err(|e| e.to_string())?;
    manager.is_enabled().map_err(|e| e.to_string())
}

/// What the web UI needs to know about an available update.
#[derive(Clone, Debug, Serialize)]
struct UpdateInfo {
    version: String,
    date: Option<String>,
    body: Option<String>,
}

/// Emitted on the `update-progress` event while an update package downloads.
#[derive(Clone, Debug, Serialize)]
struct UpdateProgress {
    downloaded: u64,
    total: Option<u64>,
}

/// Asks GitHub Releases (`latest.json`) whether a newer signed version exists.
/// Returns `Ok(None)` when this is already the latest version.
#[tauri::command]
async fn check_update(app: AppHandle) -> Result<Option<UpdateInfo>, String> {
    let updater = app.updater().map_err(|e| e.to_string())?;
    match updater.check().await {
        Ok(Some(update)) => Ok(Some(UpdateInfo {
            version: update.version.clone(),
            date: update.date.map(|d| d.to_string()),
            body: update.body.clone(),
        })),
        Ok(None) => Ok(None),
        Err(e) => Err(e.to_string()),
    }
}

/// Downloads the available update, verifies its signature and installs it.
/// Progress is sent to the web UI as `update-progress` events.
/// On Windows the installed update relaunches the app (the installer handles the restart).
#[tauri::command]
async fn install_update(app: AppHandle) -> Result<(), String> {
    let updater = app.updater().map_err(|e| e.to_string())?;
    let update = updater
        .check()
        .await
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "no update available".to_string())?;
    let handle = app.clone();
    let finish_handle = app.clone();
    let mut downloaded: u64 = 0;
    update
        .download_and_install(
            move |chunk, total| {
                downloaded += chunk as u64;
                let _ = handle.emit(
                    "update-progress",
                    UpdateProgress {
                        downloaded,
                        total,
                    },
                );
            },
            move || {
                let _ = finish_handle.emit("update-downloaded", ());
            },
        )
        .await
        .map_err(|e| e.to_string())?;
    Ok(())
}

/// Fallback restart used if the process plugin's relaunch command is unavailable.
#[tauri::command]
fn restart_app(app: AppHandle) {
    app.restart();
}

fn build_tray(app: &tauri::App) -> tauri::Result<CheckMenuItem<Wry>> {
    let open = MenuItem::with_id(app, "tray-open", "열기", true, None::<&str>)?;
    let aot = CheckMenuItem::with_id(app, "tray-aot", "항상 위 고정", true, true, None::<&str>)?;
    let ct = MenuItem::with_id(app, "tray-ct", "클릭 통과 해제", true, None::<&str>)?;
    let quit = MenuItem::with_id(app, "tray-quit", "종료", true, None::<&str>)?;
    let menu = Menu::with_items(app, &[&open, &aot, &ct, &quit])?;

    let mut builder = TrayIconBuilder::with_id("glass-memo")
        .menu(&menu)
        .tooltip("글래스 메모장")
        .show_menu_on_left_click(false)
        .on_menu_event(|app, event| match event.id.as_ref() {
            "tray-open" => show_main(app),
            "tray-aot" => {
                // Flip our own flag and re-apply the check mark explicitly (do not rely on
                // the menu item auto-toggling its check state).
                let current = app
                    .state::<AppState>()
                    .always_on_top
                    .lock()
                    .map(|g| *g)
                    .unwrap_or(true);
                let value = apply_aot(app, !current);
                let _ = app.emit("aot-changed", value);
            }
            "tray-ct" => release_click_through(app),
            "tray-quit" => app.exit(0),
            _ => {}
        })
        .on_tray_icon_event(|tray, event| {
            let restore = matches!(
                event,
                TrayIconEvent::Click {
                    button: MouseButton::Left,
                    button_state: MouseButtonState::Up,
                    ..
                } | TrayIconEvent::DoubleClick {
                    button: MouseButton::Left,
                    ..
                }
            );
            if restore {
                show_main(tray.app_handle());
            }
        });

    if let Some(icon) = app.default_window_icon() {
        builder = builder.icon(icon.clone());
    }

    builder.build(app)?;
    Ok(aot)
}

pub fn run() {
    tauri::Builder::default()
        // single-instance must come first: a second launch hands its args to this instance.
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            show_main(app);
        }))
        .plugin(tauri_plugin_autostart::init(
            MacosLauncher::LaunchAgent,
            Some(vec!["--minimized"]),
        ))
        .plugin(tauri_plugin_global_shortcut::Builder::new().build())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_process::init())
        .manage(AppState::default())
        .invoke_handler(tauri::generate_handler![
            set_always_on_top,
            sync_aot,
            set_window_opacity,
            get_autostart,
            set_autostart,
            check_update,
            install_update,
            restart_app
        ])
        .setup(|app| {
            let aot = build_tray(app)?;
            let _ = app.manage(TrayCheck(aot));

            // Started by Windows logon (autostart enabled): stay in the tray.
            if std::env::args().any(|arg| arg == "--minimized") {
                if let Some(window) = app.get_webview_window("main") {
                    let _ = window.hide();
                }
            }
            Ok(())
        })
        .on_window_event(|window, event| {
            // Closing the window (X) hides it to the tray; quit from the tray menu.
            if let WindowEvent::CloseRequested { api, .. } = event {
                api.prevent_close();
                let _ = window.hide();
            }
        })
        .run(tauri::generate_context!())
        .expect("error while running Glass Memo");
}
