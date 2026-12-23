use std::collections::HashMap;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use clickgo_native_core::error::{ErrorPayload, NativeError, NativeResult};
use clickgo_native_core::fs::{self, HashAlgorithm};
use clickgo_native_core::manifest::TrayMenuItemConfig;
use clickgo_native_core::net::http::{HttpRequestOptions, UrlValidator};
use clickgo_native_core::permission::PermissionRule;
use clickgo_native_core::session::{AuthGuard, HandleKind};
use clickgo_native_core::update::InstallAction;
use clickgo_native_core::watch::WatchOptions;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tauri::{LogicalSize, Manager};
use tauri_plugin_autostart::ManagerExt as AutostartExt;
use tauri_plugin_clipboard_manager::ClipboardExt;
use tauri_plugin_dialog::{DialogExt, MessageDialogButtons, MessageDialogKind};
use tauri_plugin_notification::NotificationExt;
use tauri_plugin_opener::OpenerExt;

use crate::window::{HostHandle, MAIN_WINDOW_LABEL, js_platform_name};

/// Request envelope sent from `window.__CLICKGO_HOST__.invoke(...)`.
#[derive(Debug, Deserialize)]
pub struct BridgeRequest {
    pub token: String,
    pub command: String,
    #[serde(default)]
    pub payload: Value,
}

/// Response envelope returned to `window.__CLICKGO_HOST__`.
#[derive(Debug, Serialize)]
pub struct BridgeResponse {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<ErrorPayload>,
}

impl BridgeResponse {
    pub fn ok(data: Value) -> Self {
        Self {
            ok: true,
            data: Some(data),
            error: None,
        }
    }

    pub fn err(err: NativeError) -> Self {
        Self {
            ok: false,
            data: None,
            error: Some(err.to_payload()),
        }
    }
}

/// Context passed to custom developer Rust command handlers.
#[derive(Clone)]
pub struct CommandContext {
    pub host: HostHandle,
    pub session_token: String,
    auth: AuthGuard,
}

impl CommandContext {
    pub fn auth(&self) -> &AuthGuard {
        &self.auth
    }

    pub fn app_id(&self) -> &str {
        &self.auth.app_id
    }

    pub fn task_id(&self) -> &str {
        &self.auth.task_id
    }

    pub fn emit(&self, event_name: &str, payload: &Value) {
        self.host.emit_event(event_name, payload);
    }
}

#[derive(Clone)]
pub enum CommandAuthMode {
    Public,
    BootOnly,
    Permissions(Vec<String>),
}

pub type CustomCommandHandler = Arc<
    dyn Fn(CommandContext, Value) -> Pin<Box<dyn Future<Output = NativeResult<Value>> + Send>>
        + Send
        + Sync,
>;

#[derive(Clone)]
pub struct RegisteredCommand {
    pub auth_mode: CommandAuthMode,
    pub handler: CustomCommandHandler,
}

/// Direct Rust entrypoint invoked by the authenticated loopback bridge endpoint.
pub async fn invoke_bridge(
    host: &HostHandle,
    custom_commands: &HashMap<String, RegisteredCommand>,
    request: BridgeRequest,
) -> BridgeResponse {
    match dispatch(host, custom_commands, request).await {
        Ok(data) => BridgeResponse::ok(data),
        Err(err) => BridgeResponse::err(err),
    }
}

async fn dispatch(
    host: &HostHandle,
    custom_commands: &HashMap<String, RegisteredCommand>,
    req: BridgeRequest,
) -> NativeResult<Value> {
    let auth = host.services.sessions.authenticate(&req.token)?;

    // Check custom developer Rust commands first (`ext.*`).
    if let Some(custom) = custom_commands.get(&req.command) {
        match &custom.auth_mode {
            CommandAuthMode::Public => {}
            CommandAuthMode::BootOnly => auth.require_boot()?,
            CommandAuthMode::Permissions(perms) => {
                for p in perms {
                    auth.check(p)?;
                }
            }
        }
        let ctx = CommandContext {
            host: host.clone(),
            session_token: req.token,
            auth,
        };
        return (custom.handler)(ctx, req.payload).await;
    }

    // Built-in ClickGo Native commands (`<domain>.<action>`).
    match req.command.as_str() {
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
            let p: P = parse_payload(req.payload)?;
            let (reg, evicted_handles) = host.services.sessions.register_task(
                &req.token,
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
            let p: P = parse_payload(req.payload)?;
            let handles = host
                .services
                .sessions
                .unregister_task(&req.token, &p.task_id)?;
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
            let p: P = parse_payload(req.payload)?;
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
            let p: P = parse_payload(req.payload)?;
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
            let effective = host.services.sessions.grant_rules(&req.token, p.rules)?;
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
            let p: P = parse_payload(req.payload)?;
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
            let p: P = parse_payload(req.payload)?;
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
            let p: P = parse_payload(req.payload)?;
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
            let p: P = parse_payload(req.payload)?;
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
        // tray.*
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
            let p: P = parse_payload(req.payload)?;
            host.update_tray(p.tooltip, p.menu)?;
            Ok(json!(true))
        }

        // ================
        // system.*
        // ================
        "system.events.drain" => {
            auth.require_boot()?;
            Ok(json!(host.drain_system_events()))
        }
        "system.dialog.open" => {
            auth.check("system.dialog")?;
            #[derive(Deserialize)]
            struct Filter {
                name: String,
                accept: Vec<String>,
            }
            #[derive(Deserialize)]
            struct P {
                #[serde(default)]
                title: Option<String>,
                #[serde(default)]
                path: Option<String>,
                #[serde(default)]
                filters: Vec<Filter>,
                #[serde(default)]
                directory: bool,
                #[serde(default)]
                multiple: bool,
            }
            let p: P = parse_payload(req.payload)?;
            let app_dialog = host.app.clone();
            let paths: Vec<PathBuf> = tokio::task::spawn_blocking(move || {
                let mut builder = app_dialog.dialog().file();
                if let Some(t) = p.title {
                    builder = builder.set_title(t);
                }
                if let Some(dir) = p.path {
                    builder = builder.set_directory(dir);
                }
                for filter in &p.filters {
                    let exts: Vec<&str> = filter
                        .accept
                        .iter()
                        .map(|s| s.trim_start_matches('.'))
                        .collect();
                    if !exts.is_empty() {
                        builder = builder.add_filter(&filter.name, &exts);
                    }
                }
                if p.directory {
                    if p.multiple {
                        builder
                            .blocking_pick_folders()
                            .unwrap_or_default()
                            .into_iter()
                            .filter_map(|fp| fp.into_path().ok())
                            .collect()
                    } else {
                        builder
                            .blocking_pick_folder()
                            .and_then(|fp| fp.into_path().ok())
                            .into_iter()
                            .collect()
                    }
                } else if p.multiple {
                    builder
                        .blocking_pick_files()
                        .unwrap_or_default()
                        .into_iter()
                        .filter_map(|fp| fp.into_path().ok())
                        .collect()
                } else {
                    builder
                        .blocking_pick_file()
                        .and_then(|fp| fp.into_path().ok())
                        .into_iter()
                        .collect()
                }
            })
            .await
            .map_err(|e| NativeError::Internal(e.to_string()))?;

            // Implicit user-gesture grant: allow this session to read the exact user-picked paths.
            let mut out = Vec::with_capacity(paths.len());
            for path in paths {
                let _ = host
                    .services
                    .sessions
                    .grant_user_path(&req.token, &path, false);
                out.push(path.to_string_lossy().into_owned());
            }
            Ok(json!(out))
        }
        "system.dialog.save" => {
            auth.check("system.dialog")?;
            #[derive(Deserialize)]
            struct Filter {
                name: String,
                accept: Vec<String>,
            }
            #[derive(Deserialize)]
            #[serde(rename_all = "camelCase")]
            struct P {
                #[serde(default)]
                title: Option<String>,
                #[serde(default)]
                default_name: Option<String>,
                #[serde(default)]
                path: Option<String>,
                #[serde(default)]
                filters: Vec<Filter>,
            }
            let p: P = parse_payload(req.payload)?;
            let app_dialog = host.app.clone();
            let picked = tokio::task::spawn_blocking(move || {
                let mut builder = app_dialog.dialog().file();
                if let Some(t) = p.title {
                    builder = builder.set_title(t);
                }
                if let Some(dir) = p.path {
                    builder = builder.set_directory(dir);
                }
                if let Some(name) = p.default_name {
                    builder = builder.set_file_name(name);
                }
                for filter in &p.filters {
                    let exts: Vec<&str> = filter
                        .accept
                        .iter()
                        .map(|s| s.trim_start_matches('.'))
                        .collect();
                    if !exts.is_empty() {
                        builder = builder.add_filter(&filter.name, &exts);
                    }
                }
                builder
                    .blocking_save_file()
                    .and_then(|fp| fp.into_path().ok())
            })
            .await
            .map_err(|e| NativeError::Internal(e.to_string()))?;
            if let Some(path) = picked {
                let _ = host
                    .services
                    .sessions
                    .grant_user_path(&req.token, &path, true);
                return Ok(json!(path.to_string_lossy()));
            }
            Ok(Value::Null)
        }
        "system.dialog.message" => {
            auth.check("system.dialog")?;
            #[derive(Deserialize)]
            struct P {
                #[serde(default, rename = "type")]
                kind: Option<String>,
                #[serde(default)]
                title: Option<String>,
                #[serde(default)]
                message: String,
                #[serde(default)]
                detail: Option<String>,
                #[serde(default)]
                buttons: Vec<String>,
            }
            let p: P = parse_payload(req.payload)?;
            let body = match p.detail {
                Some(d) if !d.is_empty() && !p.message.is_empty() => format!("{}\n\n{}", p.message, d),
                Some(d) if !d.is_empty() => d,
                _ => p.message,
            };
            let kind = match p.kind.as_deref() {
                Some("error") => MessageDialogKind::Error,
                Some("warning") => MessageDialogKind::Warning,
                _ => MessageDialogKind::Info,
            };
            let buttons = match p.buttons.as_slice() {
                [] => MessageDialogButtons::Ok,
                [ok] => MessageDialogButtons::OkCustom(ok.clone()),
                [ok, cancel, ..] => MessageDialogButtons::OkCancelCustom(ok.clone(), cancel.clone()),
            };
            let title = p.title.unwrap_or_else(|| host.manifest.name.clone());
            let app_dialog = host.app.clone();
            let confirmed = tokio::task::spawn_blocking(move || {
                app_dialog
                    .dialog()
                    .message(body)
                    .title(title)
                    .kind(kind)
                    .buttons(buttons)
                    .blocking_show()
            })
            .await
            .map_err(|e| NativeError::Internal(e.to_string()))?;
            Ok(json!(if confirmed { 0 } else { 1 }))
        }
        "system.notify" => {
            auth.check("system.notify")?;
            #[derive(Deserialize)]
            struct P {
                title: String,
                body: String,
            }
            let p: P = parse_payload(req.payload)?;
            host.app
                .notification()
                .builder()
                .title(p.title)
                .body(p.body)
                .show()
                .map_err(|e| NativeError::Internal(e.to_string()))?;
            Ok(json!(true))
        }
        "system.clipboard.writeText" => {
            auth.check("system.clipboard.write")?;
            #[derive(Deserialize)]
            struct P {
                text: String,
            }
            let p: P = parse_payload(req.payload)?;
            host.app
                .clipboard()
                .write_text(p.text)
                .map_err(|e| NativeError::Internal(e.to_string()))?;
            Ok(json!(true))
        }
        "system.clipboard.readText" => {
            auth.check("system.clipboard.read")?;
            let text = host
                .app
                .clipboard()
                .read_text()
                .map_err(|e| NativeError::Internal(e.to_string()))?;
            Ok(json!(text))
        }
        "system.openUrl" => {
            #[derive(Deserialize)]
            struct P {
                url: String,
            }
            let p: P = parse_payload(req.payload)?;
            let parsed = auth.check_url("system.open", &p.url)?;
            if !matches!(parsed.scheme(), "http" | "https" | "mailto") {
                return Err(NativeError::ScopeDenied {
                    action: "system.open".into(),
                    target: parsed.to_string(),
                });
            }
            host.app
                .opener()
                .open_url(parsed.as_str(), None::<&str>)
                .map_err(|e| NativeError::Internal(e.to_string()))?;
            Ok(json!(true))
        }
        "system.autostart.get" => {
            auth.check("system.autostart")?;
            let enabled = host
                .app
                .autolaunch()
                .is_enabled()
                .map_err(|e| NativeError::Internal(e.to_string()))?;
            Ok(json!(enabled))
        }
        "system.autostart.set" => {
            auth.check("system.autostart")?;
            #[derive(Deserialize)]
            struct P {
                enabled: bool,
            }
            let p: P = parse_payload(req.payload)?;
            if p.enabled {
                host.app
                    .autolaunch()
                    .enable()
                    .map_err(|e| NativeError::Internal(e.to_string()))?;
            } else {
                host.app
                    .autolaunch()
                    .disable()
                    .map_err(|e| NativeError::Internal(e.to_string()))?;
            }
            Ok(json!(p.enabled))
        }

        // ================
        // fs.*
        // ================
        "fs.stat" => {
            #[derive(Deserialize)]
            struct P {
                path: PathBuf,
            }
            let p: P = parse_payload(req.payload)?;
            let safe = auth.check_path("fs.read", &p.path)?;
            Ok(serde_json::to_value(fs::stat(safe).await?).unwrap())
        }
        "fs.readText" => {
            #[derive(Deserialize)]
            struct P {
                path: PathBuf,
            }
            let p: P = parse_payload(req.payload)?;
            let safe = auth.check_path("fs.read", &p.path)?;
            Ok(json!(fs::read_text(safe).await?))
        }
        "fs.writeText" => {
            #[derive(Deserialize)]
            #[serde(rename_all = "camelCase")]
            struct P {
                path: PathBuf,
                content: String,
                #[serde(default = "default_true")]
                create_parents: bool,
            }
            let p: P = parse_payload(req.payload)?;
            let safe = auth.check_path("fs.write", &p.path)?;
            fs::write_text(safe, p.content, p.create_parents).await?;
            Ok(json!(true))
        }
        "fs.readBase64" => {
            #[derive(Deserialize)]
            struct P {
                path: PathBuf,
            }
            let p: P = parse_payload(req.payload)?;
            let safe = auth.check_path("fs.read", &p.path)?;
            let bytes = fs::read_bytes(safe).await?;
            Ok(json!(BASE64.encode(bytes)))
        }
        "fs.writeBase64" => {
            #[derive(Deserialize)]
            #[serde(rename_all = "camelCase")]
            struct P {
                path: PathBuf,
                data_base64: String,
                #[serde(default = "default_true")]
                create_parents: bool,
            }
            let p: P = parse_payload(req.payload)?;
            let safe = auth.check_path("fs.write", &p.path)?;
            let bytes = BASE64
                .decode(&p.data_base64)
                .map_err(|e| NativeError::InvalidParam(format!("invalid base64: {e}")))?;
            fs::write_bytes(safe, bytes, p.create_parents).await?;
            Ok(json!(true))
        }
        "fs.rename" => {
            #[derive(Deserialize)]
            #[serde(rename_all = "camelCase")]
            struct P {
                from: PathBuf,
                to: PathBuf,
            }
            let p: P = parse_payload(req.payload)?;
            let safe_from = auth.check_path("fs.remove", &p.from)?;
            let safe_to = auth.check_path("fs.write", &p.to)?;
            fs::rename(safe_from, safe_to).await?;
            Ok(json!(true))
        }
        "fs.copyFile" => {
            #[derive(Deserialize)]
            #[serde(rename_all = "camelCase")]
            struct P {
                from: PathBuf,
                to: PathBuf,
            }
            let p: P = parse_payload(req.payload)?;
            let safe_from = auth.check_path("fs.read", &p.from)?;
            let safe_to = auth.check_path("fs.write", &p.to)?;
            fs::copy_file(safe_from, safe_to).await?;
            Ok(json!(true))
        }
        "fs.readChunk" => {
            #[derive(Deserialize)]
            struct P {
                path: PathBuf,
                offset: u64,
                length: usize,
            }
            let p: P = parse_payload(req.payload)?;
            let safe = auth.check_path("fs.read", &p.path)?;
            Ok(serde_json::to_value(fs::read_chunk(safe, p.offset, p.length).await?).unwrap())
        }
        "fs.listDir" => {
            #[derive(Deserialize)]
            struct P {
                path: PathBuf,
            }
            let p: P = parse_payload(req.payload)?;
            let safe = auth.check_path("fs.read", &p.path)?;
            Ok(serde_json::to_value(fs::list_dir(safe).await?).unwrap())
        }
        "fs.mkdir" => {
            #[derive(Deserialize)]
            struct P {
                path: PathBuf,
                #[serde(default = "default_true")]
                recursive: bool,
            }
            let p: P = parse_payload(req.payload)?;
            let safe = auth.check_path("fs.write", &p.path)?;
            fs::mkdir(safe, p.recursive).await?;
            Ok(json!(true))
        }
        "fs.remove" => {
            #[derive(Deserialize)]
            struct P {
                path: PathBuf,
                #[serde(default)]
                recursive: bool,
            }
            let p: P = parse_payload(req.payload)?;
            let safe = auth.check_path("fs.remove", &p.path)?;
            fs::remove(safe, p.recursive).await?;
            Ok(json!(true))
        }
        "fs.hash" => {
            #[derive(Deserialize)]
            struct P {
                path: PathBuf,
                #[serde(default = "default_hash_algo")]
                algorithm: HashAlgorithm,
            }
            let p: P = parse_payload(req.payload)?;
            let safe = auth.check_path("fs.hash", &p.path)?;
            Ok(json!(fs::hash_file(safe, p.algorithm).await?))
        }
        "fs.watch" => {
            let mut opts: WatchOptions = parse_payload(req.payload)?;
            opts.path = auth.check_path("fs.watch", &opts.path)?;
            let host_cb = host.clone();
            let task_id = auth.task_id.clone();
            let handle_id = host.services.watch.watch(opts, move |ev| {
                host_cb.emit_to_task(&task_id, "fs.watch.event", &serde_json::to_value(ev).unwrap());
            })?;
            host.services
                .sessions
                .track_handle(&req.token, HandleKind::Watch, handle_id.clone());
            Ok(json!({ "handleId": handle_id }))
        }
        "fs.unwatch" => {
            #[derive(Deserialize)]
            #[serde(rename_all = "camelCase")]
            struct P {
                handle_id: String,
            }
            let p: P = parse_payload(req.payload)?;
            host.services
                .sessions
                .assert_owns_handle(&req.token, HandleKind::Watch, &p.handle_id)?;
            host.services
                .sessions
                .untrack_handle(&req.token, HandleKind::Watch, &p.handle_id);
            Ok(json!(host.services.watch.unwatch(&p.handle_id)))
        }

        // ================
        // storage.* & secret.* (auto-isolated by appId)
        // ================
        "storage.get" => {
            auth.check("storage.app")?;
            #[derive(Deserialize)]
            struct P {
                key: String,
            }
            let p: P = parse_payload(req.payload)?;
            let val = host.services.storage.get(Some(&auth.app_id), &p.key)?;
            Ok(json!({ "exists": val.is_some(), "value": val }))
        }
        "storage.set" => {
            auth.check("storage.app")?;
            #[derive(Deserialize)]
            struct P {
                key: String,
                value: Value,
            }
            let p: P = parse_payload(req.payload)?;
            host.services
                .storage
                .set(Some(&auth.app_id), &p.key, p.value)?;
            Ok(json!(true))
        }
        "storage.remove" => {
            auth.check("storage.app")?;
            #[derive(Deserialize)]
            struct P {
                key: String,
            }
            let p: P = parse_payload(req.payload)?;
            Ok(json!(
                host.services.storage.remove(Some(&auth.app_id), &p.key)?
            ))
        }
        "storage.keys" => {
            auth.check("storage.app")?;
            Ok(json!(host.services.storage.keys(Some(&auth.app_id))?))
        }

        // ================
        // appdata.* (sandboxed per-app private files under <appDataDir>/appdata/<appId>/)
        // ================
        "appdata.stat" => {
            auth.check("storage.app")?;
            #[derive(Deserialize)]
            struct P {
                path: String,
            }
            let p: P = parse_payload(req.payload)?;
            let safe = fs::resolve_appdata_path(&host.services.app_data_dir, &auth.app_id, &p.path, true)?;
            Ok(serde_json::to_value(fs::stat(safe).await?).unwrap())
        }
        "appdata.readText" => {
            auth.check("storage.app")?;
            #[derive(Deserialize)]
            struct P {
                path: String,
            }
            let p: P = parse_payload(req.payload)?;
            let safe = fs::resolve_appdata_path(&host.services.app_data_dir, &auth.app_id, &p.path, false)?;
            Ok(json!(fs::read_text(safe).await?))
        }
        "appdata.writeText" => {
            auth.check("storage.app")?;
            #[derive(Deserialize)]
            #[serde(rename_all = "camelCase")]
            struct P {
                path: String,
                content: String,
                #[serde(default = "default_true")]
                create_parents: bool,
            }
            let p: P = parse_payload(req.payload)?;
            let safe = fs::resolve_appdata_path(&host.services.app_data_dir, &auth.app_id, &p.path, false)?;
            fs::write_text(safe, p.content, p.create_parents).await?;
            Ok(json!(true))
        }
        "appdata.readBase64" => {
            auth.check("storage.app")?;
            #[derive(Deserialize)]
            struct P {
                path: String,
            }
            let p: P = parse_payload(req.payload)?;
            let safe = fs::resolve_appdata_path(&host.services.app_data_dir, &auth.app_id, &p.path, false)?;
            let bytes = fs::read_bytes(safe).await?;
            Ok(json!(BASE64.encode(bytes)))
        }
        "appdata.writeBase64" => {
            auth.check("storage.app")?;
            #[derive(Deserialize)]
            #[serde(rename_all = "camelCase")]
            struct P {
                path: String,
                data_base64: String,
                #[serde(default = "default_true")]
                create_parents: bool,
            }
            let p: P = parse_payload(req.payload)?;
            let safe = fs::resolve_appdata_path(&host.services.app_data_dir, &auth.app_id, &p.path, false)?;
            let bytes = BASE64
                .decode(&p.data_base64)
                .map_err(|e| NativeError::InvalidParam(format!("invalid base64: {e}")))?;
            fs::write_bytes(safe, bytes, p.create_parents).await?;
            Ok(json!(true))
        }
        "appdata.listDir" => {
            auth.check("storage.app")?;
            #[derive(Deserialize)]
            struct P {
                path: String,
            }
            let p: P = parse_payload(req.payload)?;
            let safe = fs::resolve_appdata_path(&host.services.app_data_dir, &auth.app_id, &p.path, true)?;
            Ok(serde_json::to_value(fs::list_dir(safe).await?).unwrap())
        }
        "appdata.mkdir" => {
            auth.check("storage.app")?;
            #[derive(Deserialize)]
            struct P {
                path: String,
                #[serde(default = "default_true")]
                recursive: bool,
            }
            let p: P = parse_payload(req.payload)?;
            let safe = fs::resolve_appdata_path(&host.services.app_data_dir, &auth.app_id, &p.path, false)?;
            fs::mkdir(safe, p.recursive).await?;
            Ok(json!(true))
        }
        "appdata.remove" => {
            auth.check("storage.app")?;
            #[derive(Deserialize)]
            struct P {
                path: String,
                #[serde(default)]
                recursive: bool,
            }
            let p: P = parse_payload(req.payload)?;
            let safe = fs::resolve_appdata_path(&host.services.app_data_dir, &auth.app_id, &p.path, false)?;
            fs::remove(safe, p.recursive).await?;
            Ok(json!(true))
        }
        "appdata.rename" => {
            auth.check("storage.app")?;
            #[derive(Deserialize)]
            struct P {
                from: String,
                to: String,
            }
            let p: P = parse_payload(req.payload)?;
            let safe_from = fs::resolve_appdata_path(&host.services.app_data_dir, &auth.app_id, &p.from, false)?;
            let safe_to = fs::resolve_appdata_path(&host.services.app_data_dir, &auth.app_id, &p.to, false)?;
            fs::rename(safe_from, safe_to).await?;
            Ok(json!(true))
        }
        "appdata.copyFile" => {
            auth.check("storage.app")?;
            #[derive(Deserialize)]
            struct P {
                from: String,
                to: String,
            }
            let p: P = parse_payload(req.payload)?;
            let safe_from = fs::resolve_appdata_path(&host.services.app_data_dir, &auth.app_id, &p.from, false)?;
            let safe_to = fs::resolve_appdata_path(&host.services.app_data_dir, &auth.app_id, &p.to, false)?;
            fs::copy_file(safe_from, safe_to).await?;
            Ok(json!(true))
        }
        "secret.isAvailable" => {
            let secret = host.services.secret.clone();
            let available = run_off_tokio(move || secret.is_available()).await?;
            Ok(json!(available))
        }
        "secret.get" => {
            auth.check("secret.app")?;
            #[derive(Deserialize)]
            struct P {
                key: String,
            }
            let p: P = parse_payload(req.payload)?;
            let secret = host.services.secret.clone();
            let app_id = auth.app_id.clone();
            let val = run_off_tokio(move || secret.get(Some(&app_id), &p.key)).await??;
            Ok(json!(val))
        }
        "secret.set" => {
            auth.check("secret.app")?;
            #[derive(Deserialize)]
            struct P {
                key: String,
                value: String,
            }
            let p: P = parse_payload(req.payload)?;
            let secret = host.services.secret.clone();
            let app_id = auth.app_id.clone();
            run_off_tokio(move || secret.set(Some(&app_id), &p.key, &p.value)).await??;
            Ok(json!(true))
        }
        "secret.remove" => {
            auth.check("secret.app")?;
            #[derive(Deserialize)]
            struct P {
                key: String,
            }
            let p: P = parse_payload(req.payload)?;
            let secret = host.services.secret.clone();
            let app_id = auth.app_id.clone();
            let removed = run_off_tokio(move || secret.remove(Some(&app_id), &p.key)).await??;
            Ok(json!(removed))
        }

        // ================
        // db.* (SQLite)
        // ================
        "db.openApp" => {
            auth.check("db.app")?;
            #[derive(Deserialize)]
            struct P {
                #[serde(default = "default_db_name")]
                name: String,
            }
            let p: P = parse_payload(req.payload)?;
            let handle_id = host.services.db.open_app_db(&auth.app_id, &p.name)?;
            host.services
                .sessions
                .track_handle(&req.token, HandleKind::Db, handle_id.clone());
            Ok(json!({ "handleId": handle_id }))
        }
        "db.openFile" => {
            #[derive(Deserialize)]
            struct P {
                path: PathBuf,
            }
            let p: P = parse_payload(req.payload)?;
            let safe = auth.check_path("db.open", &p.path)?;
            let handle_id = host.services.db.open_path(&safe)?;
            host.services
                .sessions
                .track_handle(&req.token, HandleKind::Db, handle_id.clone());
            Ok(json!({ "handleId": handle_id }))
        }
        "db.execute" => {
            #[derive(Deserialize)]
            #[serde(rename_all = "camelCase")]
            struct P {
                handle_id: String,
                sql: String,
                #[serde(default)]
                params: Vec<Value>,
            }
            let p: P = parse_payload(req.payload)?;
            host.services
                .sessions
                .assert_owns_handle(&req.token, HandleKind::Db, &p.handle_id)?;
            let res = host
                .services
                .db
                .execute(&p.handle_id, p.sql, p.params)
                .await?;
            Ok(serde_json::to_value(res).unwrap())
        }
        "db.query" => {
            #[derive(Deserialize)]
            #[serde(rename_all = "camelCase")]
            struct P {
                handle_id: String,
                sql: String,
                #[serde(default)]
                params: Vec<Value>,
            }
            let p: P = parse_payload(req.payload)?;
            host.services
                .sessions
                .assert_owns_handle(&req.token, HandleKind::Db, &p.handle_id)?;
            let res = host
                .services
                .db
                .query(&p.handle_id, p.sql, p.params)
                .await?;
            Ok(serde_json::to_value(res).unwrap())
        }
        "db.close" => {
            #[derive(Deserialize)]
            #[serde(rename_all = "camelCase")]
            struct P {
                handle_id: String,
            }
            let p: P = parse_payload(req.payload)?;
            host.services
                .sessions
                .assert_owns_handle(&req.token, HandleKind::Db, &p.handle_id)?;
            host.services
                .sessions
                .untrack_handle(&req.token, HandleKind::Db, &p.handle_id);
            Ok(json!(host.services.db.close(&p.handle_id)))
        }

        // ================
        // net.* (HTTP, Transfer, WebSocket, TCP)
        // ================
        "net.http.request" => {
            let opts: HttpRequestOptions = parse_payload(req.payload)?;
            auth.check_url("net.http.request", &opts.url)?;
            let auth_hop = auth.clone();
            let validator: UrlValidator = Arc::new(move |url| {
                auth_hop
                    .check_url("net.http.request", url.as_str())
                    .map(|_| ())
            });
            let res = host
                .services
                .http
                .request_checked(opts, Some(validator))
                .await?;
            Ok(serde_json::to_value(res).unwrap())
        }
        "net.http.download" => {
            #[derive(Deserialize)]
            struct P {
                url: String,
                dest: PathBuf,
                #[serde(default)]
                headers: HashMap<String, String>,
            }
            let p: P = parse_payload(req.payload)?;
            auth.check_url("net.http.transfer", &p.url)?;
            let safe_dest = auth.check_path("fs.write", &p.dest)?;
            let auth_hop = auth.clone();
            let validator: UrlValidator = Arc::new(move |url| {
                auth_hop
                    .check_url("net.http.transfer", url.as_str())
                    .map(|_| ())
            });
            let host_cb = host.clone();
            let task_id = auth.task_id.clone();
            let res = host
                .services
                .http
                .download_file_checked(p.url, safe_dest, p.headers, Some(validator), move |prog| {
                    host_cb.emit_to_task(
                        &task_id,
                        "net.http.progress",
                        &serde_json::to_value(prog).unwrap(),
                    );
                })
                .await?;
            Ok(serde_json::to_value(res).unwrap())
        }
        "net.http.upload" => {
            #[derive(Deserialize)]
            struct P {
                url: String,
                #[serde(default = "default_put")]
                method: String,
                source: PathBuf,
                #[serde(default)]
                headers: HashMap<String, String>,
            }
            let p: P = parse_payload(req.payload)?;
            auth.check_url("net.http.transfer", &p.url)?;
            let safe_src = auth.check_path("fs.read", &p.source)?;
            let host_cb = host.clone();
            let task_id = auth.task_id.clone();
            let res = host
                .services
                .http
                .upload_file(p.url, p.method, safe_src, p.headers, move |prog| {
                    host_cb.emit_to_task(
                        &task_id,
                        "net.http.progress",
                        &serde_json::to_value(prog).unwrap(),
                    );
                })
                .await?;
            Ok(serde_json::to_value(res).unwrap())
        }
        "net.ws.connect" => {
            #[derive(Deserialize)]
            struct P {
                url: String,
                #[serde(default)]
                headers: HashMap<String, String>,
            }
            let p: P = parse_payload(req.payload)?;
            let parsed_ws = auth.check_url("net.ws", &p.url)?;
            if !matches!(parsed_ws.scheme(), "ws" | "wss") {
                return Err(NativeError::ScopeDenied {
                    action: "net.ws".into(),
                    target: parsed_ws.to_string(),
                });
            }
            let host_cb = host.clone();
            let task_id = auth.task_id.clone();
            let handle_id = host
                .services
                .ws
                .connect(p.url, p.headers, move |ev| {
                    host_cb.emit_to_task(&task_id, "net.ws.event", &serde_json::to_value(ev).unwrap());
                })
                .await?;
            host.services
                .sessions
                .track_handle(&req.token, HandleKind::Ws, handle_id.clone());
            Ok(json!({ "handleId": handle_id }))
        }
        "net.ws.send" => {
            #[derive(Deserialize)]
            #[serde(rename_all = "camelCase")]
            struct P {
                handle_id: String,
                #[serde(default)]
                text: Option<String>,
                #[serde(default)]
                data_base64: Option<String>,
            }
            let p: P = parse_payload(req.payload)?;
            host.services
                .sessions
                .assert_owns_handle(&req.token, HandleKind::Ws, &p.handle_id)?;
            if let Some(b64) = p.data_base64 {
                let bytes = BASE64
                    .decode(b64)
                    .map_err(|e| NativeError::InvalidParam(e.to_string()))?;
                host.services.ws.send_binary(&p.handle_id, bytes)?;
            } else if let Some(txt) = p.text {
                host.services.ws.send_text(&p.handle_id, txt)?;
            } else {
                return Err(NativeError::InvalidParam(
                    "either `text` or `dataBase64` is required".into(),
                ));
            }
            Ok(json!(true))
        }
        "net.ws.close" => {
            #[derive(Deserialize)]
            #[serde(rename_all = "camelCase")]
            struct P {
                handle_id: String,
            }
            let p: P = parse_payload(req.payload)?;
            host.services
                .sessions
                .assert_owns_handle(&req.token, HandleKind::Ws, &p.handle_id)?;
            host.services
                .sessions
                .untrack_handle(&req.token, HandleKind::Ws, &p.handle_id);
            Ok(json!(host.services.ws.close(&p.handle_id)))
        }
        "net.tcp.connect" => {
            #[derive(Deserialize)]
            struct P {
                addr: String,
            }
            let p: P = parse_payload(req.payload)?;
            auth.check_host("net.tcp.connect", &p.addr)?;
            let host_cb = host.clone();
            let task_id = auth.task_id.clone();
            let handle_id = host
                .services
                .tcp
                .connect(p.addr, move |ev| {
                    host_cb.emit_to_task(&task_id, "net.tcp.event", &serde_json::to_value(ev).unwrap());
                })
                .await?;
            host.services
                .sessions
                .track_handle(&req.token, HandleKind::TcpClient, handle_id.clone());
            Ok(json!({ "handleId": handle_id }))
        }
        "net.tcp.listen" => {
            #[derive(Deserialize)]
            struct P {
                addr: String,
            }
            let p: P = parse_payload(req.payload)?;
            auth.check_host("net.tcp.listen", &p.addr)?;
            let host_cb = host.clone();
            let task_id = auth.task_id.clone();
            let owner_token = req.token.clone();
            let info = host
                .services
                .tcp
                .listen(p.addr, move |ev| {
                    if let Some(child_id) = &ev.child_handle_id {
                        host_cb.services.sessions.track_handle(
                            &owner_token,
                            HandleKind::TcpClient,
                            child_id.clone(),
                        );
                    }
                    host_cb.emit_to_task(&task_id, "net.tcp.event", &serde_json::to_value(ev).unwrap());
                })
                .await?;
            host.services.sessions.track_handle(
                &req.token,
                HandleKind::TcpListener,
                info.handle_id.clone(),
            );
            Ok(serde_json::to_value(info).unwrap())
        }
        "net.tcp.write" => {
            #[derive(Deserialize)]
            #[serde(rename_all = "camelCase")]
            struct P {
                handle_id: String,
                #[serde(default)]
                text: Option<String>,
                #[serde(default)]
                data_base64: Option<String>,
            }
            let p: P = parse_payload(req.payload)?;
            host.services.sessions.assert_owns_handle(
                &req.token,
                HandleKind::TcpClient,
                &p.handle_id,
            )?;
            let data = if let Some(b64) = p.data_base64 {
                BASE64
                    .decode(b64)
                    .map_err(|e| NativeError::InvalidParam(e.to_string()))?
            } else if let Some(txt) = p.text {
                txt.into_bytes()
            } else {
                return Err(NativeError::InvalidParam(
                    "either `text` or `dataBase64` is required".into(),
                ));
            };
            host.services.tcp.write(&p.handle_id, data)?;
            Ok(json!(true))
        }
        "net.tcp.close" => {
            #[derive(Deserialize)]
            #[serde(rename_all = "camelCase")]
            struct P {
                handle_id: String,
            }
            let p: P = parse_payload(req.payload)?;
            let is_client = host
                .services
                .sessions
                .assert_owns_handle(&req.token, HandleKind::TcpClient, &p.handle_id)
                .is_ok();
            let is_listener = !is_client
                && host
                    .services
                    .sessions
                    .assert_owns_handle(&req.token, HandleKind::TcpListener, &p.handle_id)
                    .is_ok();
            if !is_client && !is_listener {
                return Err(NativeError::PermissionDenied(format!(
                    "handle `{}` is not owned by session `{}`",
                    p.handle_id, auth.task_id
                )));
            }
            host.services
                .sessions
                .untrack_handle(&req.token, HandleKind::TcpClient, &p.handle_id);
            host.services
                .sessions
                .untrack_handle(&req.token, HandleKind::TcpListener, &p.handle_id);
            let closed = host.services.tcp.close_client(&p.handle_id)
                || host.services.tcp.close_listener(&p.handle_id);
            Ok(json!(closed))
        }

        // ================
        // mcp.*
        // ================
        "mcp.info" => {
            auth.check("mcp.info")?;
            Ok(serde_json::to_value(host.services.mcp.info()).unwrap())
        }

        // ================
        // update.*
        // ================
        "update.state" => {
            auth.check("update.control")?;
            Ok(serde_json::to_value(host.services.update.state()).unwrap())
        }
        "update.check" => {
            auth.check("update.control")?;
            let host_cb = host.clone();
            let state = host
                .services
                .update
                .check(move |st| {
                    host_cb.emit_event("update.state", &serde_json::to_value(st).unwrap());
                })
                .await;
            Ok(serde_json::to_value(state).unwrap())
        }
        "update.download" => {
            auth.check("update.control")?;
            let host_cb = host.clone();
            let state = host
                .services
                .update
                .download(move |st| {
                    host_cb.emit_event("update.state", &serde_json::to_value(st).unwrap());
                })
                .await;
            Ok(serde_json::to_value(state).unwrap())
        }
        "update.install" => {
            auth.check("update.control")?;
            let host_cb = host.clone();
            let (state, install_action) = host.services.update.prepare_install(move |st| {
                host_cb.emit_event("update.state", &serde_json::to_value(st).unwrap());
            });
            if let Some(action) = install_action {
                let host_install = host.clone();
                tauri::async_runtime::spawn(async move {
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                    match action {
                        InstallAction::LaunchInstaller(path) => {
                            #[cfg(target_os = "linux")]
                            if let Some(target_appimage) = std::env::var_os("APPIMAGE")
                                .map(PathBuf::from)
                                .filter(|p| p.is_absolute() && p.is_file())
                                && path
                                    .extension()
                                    .and_then(|e| e.to_str())
                                    .is_some_and(|e| e.eq_ignore_ascii_case("appimage"))
                                && clickgo_native_core::update::try_replace_appimage(&path, &target_appimage).is_ok()
                            {
                                let spawn_res = std::process::Command::new(&target_appimage)
                                    .env_remove("APPIMAGE")
                                    .env_remove("APPDIR")
                                    .env_remove("ARGV0")
                                    .env_remove("OWD")
                                    .stdin(std::process::Stdio::null())
                                    .stdout(std::process::Stdio::null())
                                    .stderr(std::process::Stdio::null())
                                    .spawn();
                                if spawn_res.is_ok() {
                                    let _ = std::fs::remove_file(&path);
                                    host_install.quit();
                                    return;
                                }
                                let host_fail = host_install.clone();
                                host_install.services.update.mark_install_failed(move |st| {
                                    host_fail.emit_event("update.state", &serde_json::to_value(st).unwrap());
                                });
                                return;
                            }
                            #[cfg(target_os = "linux")]
                            if path
                                .extension()
                                .and_then(|e| e.to_str())
                                .is_some_and(|e| e.eq_ignore_ascii_case("deb"))
                            {
                                // Capture executable path before `dpkg -i` overwrites it and /proc/self/exe
                                // gains a " (deleted)" suffix.
                                let relaunch_exe = std::env::current_exe()
                                    .ok()
                                    .and_then(|p| clickgo_native_core::update::normalize_linux_exe_path(&p));
                                let deb_for_install = path.clone();
                                let outcome = run_off_tokio(move || {
                                    clickgo_native_core::update::try_install_deb_via_pkexec(&deb_for_install)
                                })
                                .await
                                .unwrap_or(clickgo_native_core::update::DebInstallOutcome::Failed);
                                match outcome {
                                    clickgo_native_core::update::DebInstallOutcome::Installed => {
                                        let _ = std::fs::remove_file(&path);
                                        if let Some(exe) = relaunch_exe {
                                            let _ = std::process::Command::new(&exe)
                                                .stdin(std::process::Stdio::null())
                                                .stdout(std::process::Stdio::null())
                                                .stderr(std::process::Stdio::null())
                                                .spawn();
                                        }
                                        host_install.quit();
                                        return;
                                    }
                                    clickgo_native_core::update::DebInstallOutcome::Failed => {
                                        let host_fail = host_install.clone();
                                        host_install.services.update.mark_install_failed(move |st| {
                                            host_fail.emit_event("update.state", &serde_json::to_value(st).unwrap());
                                        });
                                        return;
                                    }
                                    clickgo_native_core::update::DebInstallOutcome::NotSupported => {
                                        // Fall through to system opener when pkexec/dpkg is unavailable.
                                    }
                                }
                            }
                            #[cfg(target_os = "macos")]
                            if let Some(target_app) = std::env::current_exe()
                                .ok()
                                .and_then(|p| clickgo_native_core::update::detect_macos_app_bundle(&p))
                                && path
                                    .extension()
                                    .and_then(|e| e.to_str())
                                    .is_some_and(|e| e.eq_ignore_ascii_case("dmg") || e.eq_ignore_ascii_case("zip"))
                            {
                                let archive_for_install = path.clone();
                                let app_for_install = target_app.clone();
                                let outcome = run_off_tokio(move || {
                                    clickgo_native_core::update::try_install_macos_bundle(
                                        &archive_for_install,
                                        &app_for_install,
                                    )
                                })
                                .await
                                .unwrap_or(clickgo_native_core::update::MacInstallOutcome::Failed);
                                match outcome {
                                    clickgo_native_core::update::MacInstallOutcome::Installed(bundle) => {
                                        let _ = std::fs::remove_file(&path);
                                        let pid = std::process::id().to_string();
                                        let _ = std::process::Command::new("/bin/sh")
                                            .args([
                                                "-c",
                                                "while kill -0 \"$1\" 2>/dev/null; do sleep 0.1; done; open \"$2\"",
                                                "_",
                                                &pid,
                                            ])
                                            .arg(&bundle)
                                            .stdin(std::process::Stdio::null())
                                            .stdout(std::process::Stdio::null())
                                            .stderr(std::process::Stdio::null())
                                            .spawn();
                                        host_install.quit();
                                        return;
                                    }
                                    clickgo_native_core::update::MacInstallOutcome::Failed => {
                                        let host_fail = host_install.clone();
                                        host_install.services.update.mark_install_failed(move |st| {
                                            host_fail.emit_event("update.state", &serde_json::to_value(st).unwrap());
                                        });
                                        return;
                                    }
                                    clickgo_native_core::update::MacInstallOutcome::NotSupported => {
                                        // Fall through to system opener when not running from a `.app` bundle.
                                    }
                                }
                            }
                            #[cfg(target_os = "windows")]
                            if path
                                .extension()
                                .and_then(|e| e.to_str())
                                .is_some_and(|e| e.eq_ignore_ascii_case("exe"))
                            {
                                let spawn_res = std::process::Command::new(&path)
                                    .args(["/S", "/UPDATED"])
                                    .stdin(std::process::Stdio::null())
                                    .stdout(std::process::Stdio::null())
                                    .stderr(std::process::Stdio::null())
                                    .spawn();
                                if spawn_res.is_ok() {
                                    host_install.quit();
                                    return;
                                }
                                let host_fail = host_install.clone();
                                host_install.services.update.mark_install_failed(move |st| {
                                    host_fail.emit_event("update.state", &serde_json::to_value(st).unwrap());
                                });
                                return;
                            }
                            let open_res = host_install
                                .app
                                .opener()
                                .open_path(path.to_string_lossy().into_owned(), None::<&str>);
                            if open_res.is_err() {
                                let host_fail = host_install.clone();
                                host_install.services.update.mark_install_failed(move |st| {
                                    host_fail.emit_event("update.state", &serde_json::to_value(st).unwrap());
                                });
                                return;
                            }
                            host_install.quit();
                        }
                        InstallAction::ReloadHotCga(_) => {
                            let leaked = host_install.services.sessions.clear_webview_sessions();
                            host_install.services.release_handles(leaked);
                            if let Some(win) = host_install.app.get_webview_window(MAIN_WINDOW_LABEL) {
                                let _ = win.eval("window.location.reload()");
                            }
                        }
                    }
                });
            }
            Ok(serde_json::to_value(state).unwrap())
        }

        unknown => Err(NativeError::NotFound(format!("unknown command `{unknown}`"))),
    }
}

fn parse_payload<T: for<'de> Deserialize<'de>>(value: Value) -> NativeResult<T> {
    serde_json::from_value(value).map_err(|e| NativeError::InvalidParam(e.to_string()))
}

fn default_true() -> bool {
    true
}

fn default_hash_algo() -> HashAlgorithm {
    HashAlgorithm::Blake3
}

fn default_db_name() -> String {
    "default".into()
}

fn default_put() -> String {
    "PUT".into()
}

/// Run a synchronous OS keyring call on a dedicated OS thread outside Tokio's runtime context
/// so `keyring`'s `async-secret-service` backend never deadlocks or panics on Linux.
async fn run_off_tokio<F, T>(f: F) -> NativeResult<T>
where
    F: FnOnce() -> T + Send + 'static,
    T: Send + 'static,
{
    let (tx, rx) = tokio::sync::oneshot::channel();
    std::thread::spawn(move || {
        let _ = tx.send(f());
    });
    rx.await
        .map_err(|_| NativeError::Internal("background worker thread terminated unexpectedly".into()))
}
