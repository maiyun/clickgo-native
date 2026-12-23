use std::path::PathBuf;

use clickgo_native_core::error::{NativeError, NativeResult};
use clickgo_native_core::manifest::TrayMenuItemConfig;
use clickgo_native_core::permission::PermissionRule;
use clickgo_native_core::session::AuthGuard;
use serde::Deserialize;
use serde_json::{Value, json};
use tauri::{LogicalSize, Manager};
use tauri_plugin_dialog::{DialogExt, MessageDialogButtons, MessageDialogKind};

use crate::window::{HostHandle, MAIN_WINDOW_LABEL, js_platform_name};

use super::parse_payload;

/// Dispatch `host.*`, `window.*`, `tray.*`, and `mcp.*` commands.
pub(super) async fn dispatch(
    host: &HostHandle,
    auth: &AuthGuard,
    token: &str,
    cmd: &str,
    payload: Value,
) -> NativeResult<Value> {
    match cmd {
        // ================
        // host.* (session, permissions, lifecycle)
        // ================
        "host.info" => Ok(json!({
            "id": host.manifest.id,
            "name": host.manifest.name,
            "version": host.manifest.version,
            "protocolVersion": "4.0",
            "platform": std::env::consts::OS,
            "arch": std::env::consts::ARCH,
            "appDataDir": host.services.app_data_dir.to_string_lossy(),
            "tempDir": std::env::temp_dir().to_string_lossy(),
            "taskId": auth.task_id,
            "appId": auth.app_id,
        })),
        "host.commandEntry" => {
            auth.require_boot()?;
            let command = std::env::current_exe()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default();
            Ok(json!({
                "name": host.manifest.name,
                "platform": js_platform_name(),
                "command": command,
                "args": [],
                "startup": if host.manifest.mcp.auto_start { "auto" } else { "existing" },
                "mcp": {
                    "enabled": host.manifest.mcp.enabled,
                    "discovery": host.manifest.mcp.discovery,
                },
            }))
        }
        "host.session.register" => {
            if !auth.is_boot {
                auth.check("host.session.register")?;
            }
            #[derive(Deserialize)]
            #[serde(rename_all = "camelCase")]
            struct P {
                task_id: String,
                app_id: String,
                #[serde(default)]
                permissions: Vec<PermissionRule>,
            }
            let p: P = parse_payload(payload)?;
            let (reg, evicted_handles) = host.services.sessions.register_task(
                token,
                p.task_id,
                p.app_id,
                p.permissions,
            )?;
            if !evicted_handles.is_empty() {
                host.services.release_handles(evicted_handles);
            }
            Ok(serde_json::to_value(reg).unwrap())
        }
        "host.session.unregister" => {
            if !auth.is_boot {
                auth.check("host.session.unregister")?;
            }
            #[derive(Deserialize)]
            #[serde(rename_all = "camelCase")]
            struct P {
                task_id: String,
            }
            let p: P = parse_payload(payload)?;
            let handles = host
                .services
                .sessions
                .unregister_task(token, &p.task_id)?;
            let count = handles.len();
            host.services.release_handles(handles);
            Ok(json!({ "releasedHandles": count }))
        }
        "host.permission.check" => {
            #[derive(Deserialize)]
            struct P {
                action: String,
                #[serde(default)]
                path: Option<String>,
                #[serde(default)]
                url: Option<String>,
                #[serde(default)]
                host: Option<String>,
                #[serde(default)]
                resource: Option<String>,
            }
            let p: P = parse_payload(payload)?;
            let res = if let Some(path) = p.path {
                auth.check_path(&p.action, &PathBuf::from(path)).map(|_| ())
            } else if let Some(url) = p.url {
                auth.check_url(&p.action, &url).map(|_| ())
            } else if let Some(h) = p.host {
                auth.check_host(&p.action, &h)
            } else if let Some(r) = p.resource {
                auth.check_resource(&p.action, &r)
            } else {
                auth.check(&p.action)
            };
            Ok(json!({
                "allowed": res.is_ok(),
                "error": res.err().map(|e| e.to_payload()),
            }))
        }
        "host.permission.request" => {
            #[derive(Deserialize)]
            #[serde(rename_all = "camelCase")]
            struct P {
                rules: Vec<PermissionRule>,
                #[serde(default)]
                reason: Option<String>,
            }
            let p: P = parse_payload(payload)?;
            let summary = serde_json::to_string_pretty(&p.rules).unwrap_or_default();
            let msg = match p.reason {
                Some(r) => format!(
                    "App `{}` requests additional permissions:\n\n{}\n\nReason: {}",
                    auth.app_id, summary, r
                ),
                None => format!(
                    "App `{}` requests additional permissions:\n\n{}",
                    auth.app_id, summary
                ),
            };
            let app_dialog = host.app.clone();
            let title = format!("{} - Permission Request", host.manifest.name);
            let approved = tokio::task::spawn_blocking(move || {
                app_dialog
                    .dialog()
                    .message(msg)
                    .title(title)
                    .kind(MessageDialogKind::Warning)
                    .buttons(MessageDialogButtons::OkCancelCustom(
                        "Allow".into(),
                        "Deny".into(),
                    ))
                    .blocking_show()
            })
            .await
            .map_err(|e| NativeError::Internal(e.to_string()))?;

            if !approved {
                return Ok(json!({ "approved": false }));
            }
            let effective = host.services.sessions.grant_rules(token, p.rules)?;
            Ok(json!({ "approved": true, "granted": effective }))
        }
        "host.quit" => {
            auth.check("window.control")?;
            let host_quit = host.clone();
            // Defer shutdown by a tick so the HTTP response finishes cleanly before WebView teardown.
            tauri::async_runtime::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                host_quit.quit();
            });
            Ok(json!(true))
        }

        // ================
        // window.*
        // ================
        "window.state" => {
            auth.check("window.state")?;
            let Some(win) = host.app.get_webview_window(MAIN_WINDOW_LABEL) else {
                return Ok(json!({ "exists": false }));
            };
            let size = win.inner_size().ok();
            Ok(json!({
                "exists": true,
                "maximized": win.is_maximized().unwrap_or(false),
                "minimized": win.is_minimized().unwrap_or(false),
                "visible": win.is_visible().unwrap_or(false),
                "width": size.map(|s| s.width),
                "height": size.map(|s| s.height),
            }))
        }
        "window.setTitle" => {
            auth.check("window.control")?;
            #[derive(Deserialize)]
            struct P {
                title: String,
            }
            let p: P = parse_payload(payload)?;
            if let Some(win) = host.app.get_webview_window(MAIN_WINDOW_LABEL) {
                win.set_title(&p.title)
                    .map_err(|e| NativeError::Internal(e.to_string()))?;
            }
            Ok(json!(true))
        }
        "window.setSize" => {
            auth.check("window.control")?;
            #[derive(Deserialize)]
            struct P {
                width: f64,
                height: f64,
                #[serde(default)]
                center: bool,
            }
            let p: P = parse_payload(payload)?;
            host.resize_window(p.width, p.height, p.center).await?;
            Ok(json!(true))
        }
        "window.setMinSize" => {
            auth.check("window.control")?;
            #[derive(Deserialize)]
            struct P {
                width: f64,
                height: f64,
            }
            let p: P = parse_payload(payload)?;
            host.form_ready.store(true, std::sync::atomic::Ordering::SeqCst);
            if let Some(win) = host.app.get_webview_window(MAIN_WINDOW_LABEL) {
                let min = if p.width > 0.0 && p.height > 0.0 {
                    Some(LogicalSize::new(p.width, p.height))
                } else {
                    None
                };
                win.set_min_size(min)
                    .map_err(|e| NativeError::Internal(e.to_string()))?;
            }
            Ok(json!(true))
        }
        "window.minimize" => {
            auth.check("window.control")?;
            if let Some(win) = host.app.get_webview_window(MAIN_WINDOW_LABEL) {
                win.minimize()
                    .map_err(|e| NativeError::Internal(e.to_string()))?;
            }
            Ok(json!(true))
        }
        "window.maximize" => {
            auth.check("window.control")?;
            if let Some(win) = host.app.get_webview_window(MAIN_WINDOW_LABEL) {
                win.maximize()
                    .map_err(|e| NativeError::Internal(e.to_string()))?;
            }
            Ok(json!(true))
        }
        "window.unmaximize" => {
            auth.check("window.control")?;
            if let Some(win) = host.app.get_webview_window(MAIN_WINDOW_LABEL) {
                win.unmaximize()
                    .map_err(|e| NativeError::Internal(e.to_string()))?;
            }
            Ok(json!(true))
        }
        "window.restore" => {
            auth.check("window.control")?;
            if let Some(win) = host.app.get_webview_window(MAIN_WINDOW_LABEL) {
                let _ = win.unminimize();
                let _ = win.unmaximize();
                let _ = win.show();
                let _ = win.set_focus();
            }
            Ok(json!(true))
        }
        "window.activate" => {
            auth.check("window.control")?;
            if let Some(win) = host.app.get_webview_window(MAIN_WINDOW_LABEL) {
                let _ = win.unminimize();
                let _ = win.show();
                let _ = win.set_focus();
            }
            Ok(json!(true))
        }
        "window.maximizable" => {
            auth.check("window.control")?;
            #[derive(Deserialize)]
            struct P {
                value: bool,
            }
            let p: P = parse_payload(payload)?;
            if let Some(win) = host.app.get_webview_window(MAIN_WINDOW_LABEL) {
                let _ = win.set_maximizable(p.value);
            }
            Ok(json!(true))
        }
        "window.isMax" => {
            auth.check("window.state")?;
            let max = host
                .app
                .get_webview_window(MAIN_WINDOW_LABEL)
                .and_then(|w| w.is_maximized().ok())
                .unwrap_or(false);
            Ok(json!(max))
        }
        "window.toggleMaximize" => {
            auth.check("window.control")?;
            if let Some(win) = host.app.get_webview_window(MAIN_WINDOW_LABEL) {
                if win.is_maximized().unwrap_or(false) {
                    win.unmaximize()
                        .map_err(|e| NativeError::Internal(e.to_string()))?;
                } else {
                    win.maximize()
                        .map_err(|e| NativeError::Internal(e.to_string()))?;
                }
            }
            Ok(json!(true))
        }
        "window.startDragging" => {
            auth.check("window.control")?;
            host.start_window_dragging()?;
            Ok(json!(true))
        }
        "window.enterMain" => {
            auth.check("window.control")?;
            host.enter_main_window().await?;
            Ok(json!(true))
        }
        "window.close" => {
            auth.check("window.control")?;
            host.close_window()?;
            Ok(json!(true))
        }

        // ================
        // tray.* & mcp.*
        // ================
        "tray.update" => {
            auth.check("tray.manage")?;
            #[derive(Deserialize)]
            struct P {
                #[serde(default)]
                tooltip: Option<String>,
                #[serde(default)]
                menu: Option<Vec<TrayMenuItemConfig>>,
            }
            let p: P = parse_payload(payload)?;
            host.update_tray(p.tooltip, p.menu)?;
            Ok(json!(true))
        }
        "mcp.info" => {
            auth.check("mcp.info")?;
            Ok(serde_json::to_value(host.services.mcp.info()).unwrap())
        }

        _ => Err(NativeError::NotFound(format!("unknown command `{cmd}`"))),
    }
}
