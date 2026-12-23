use std::path::PathBuf;

use clickgo_native_core::error::{NativeError, NativeResult};
use clickgo_native_core::session::AuthGuard;
use serde::Deserialize;
use serde_json::{Value, json};
use tauri_plugin_autostart::ManagerExt as AutostartExt;
use tauri_plugin_clipboard_manager::ClipboardExt;
use tauri_plugin_dialog::{DialogExt, FileDialogBuilder, MessageDialogButtons, MessageDialogKind};
use tauri_plugin_notification::NotificationExt;
use tauri_plugin_opener::OpenerExt;

use crate::window::HostHandle;

use super::parse_payload;

#[derive(Deserialize)]
struct FileFilter {
    name: String,
    accept: Vec<String>,
}

fn configure_file_dialog<R: tauri::Runtime>(
    mut builder: FileDialogBuilder<R>,
    title: Option<String>,
    path: Option<String>,
    default_name: Option<String>,
    filters: &[FileFilter],
) -> FileDialogBuilder<R> {
    if let Some(t) = title {
        builder = builder.set_title(t);
    }
    if let Some(dir) = path {
        builder = builder.set_directory(dir);
    }
    if let Some(name) = default_name {
        builder = builder.set_file_name(name);
    }
    for filter in filters {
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
}

/// Dispatch `system.*` commands (events, dialogs, notifications, clipboard, URL opener, autostart).
pub(super) async fn dispatch(
    host: &HostHandle,
    auth: &AuthGuard,
    token: &str,
    cmd: &str,
    payload: Value,
) -> NativeResult<Value> {
    match cmd {
        "system.events.drain" => {
            auth.require_boot()?;
            Ok(json!(host.drain_system_events()))
        }
        "system.dialog.open" => {
            auth.check("system.dialog")?;
            #[derive(Deserialize)]
            struct P {
                #[serde(default)]
                title: Option<String>,
                #[serde(default)]
                path: Option<String>,
                #[serde(default)]
                filters: Vec<FileFilter>,
                #[serde(default)]
                directory: bool,
                #[serde(default)]
                multiple: bool,
            }
            let p: P = parse_payload(payload)?;
            let app_dialog = host.app.clone();
            let paths: Vec<PathBuf> = tokio::task::spawn_blocking(move || {
                let builder = configure_file_dialog(
                    app_dialog.dialog().file(),
                    p.title,
                    p.path,
                    None,
                    &p.filters,
                );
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
                let _ = host.services.sessions.grant_user_path(token, &path, false);
                out.push(path.to_string_lossy().into_owned());
            }
            Ok(json!(out))
        }
        "system.dialog.save" => {
            auth.check("system.dialog")?;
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
                filters: Vec<FileFilter>,
            }
            let p: P = parse_payload(payload)?;
            let app_dialog = host.app.clone();
            let picked = tokio::task::spawn_blocking(move || {
                configure_file_dialog(
                    app_dialog.dialog().file(),
                    p.title,
                    p.path,
                    p.default_name,
                    &p.filters,
                )
                .blocking_save_file()
                .and_then(|fp| fp.into_path().ok())
            })
            .await
            .map_err(|e| NativeError::Internal(e.to_string()))?;
            if let Some(path) = picked {
                let _ = host.services.sessions.grant_user_path(token, &path, true);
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
            let p: P = parse_payload(payload)?;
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
            let p: P = parse_payload(payload)?;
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
            let p: P = parse_payload(payload)?;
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
            let p: P = parse_payload(payload)?;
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
            let p: P = parse_payload(payload)?;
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
        _ => Err(NativeError::NotFound(format!("unknown command `{cmd}`"))),
    }
}
