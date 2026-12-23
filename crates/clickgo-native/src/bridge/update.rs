use std::path::PathBuf;

use clickgo_native_core::error::{NativeError, NativeResult};
use clickgo_native_core::session::AuthGuard;
use clickgo_native_core::update::{InstallAction, UpdateState};
use serde_json::Value;
use tauri::Manager;
use tauri_plugin_opener::OpenerExt;

use crate::window::{HostHandle, MAIN_WINDOW_LABEL};

#[cfg(any(target_os = "linux", target_os = "macos"))]
use super::run_off_tokio;

fn emit_update_state(host: &HostHandle, st: &UpdateState) {
    host.emit_event("update.state", &serde_json::to_value(st).unwrap());
}

fn mark_failed(host: &HostHandle) {
    let host_cb = host.clone();
    host.services.update.mark_install_failed(move |st| {
        emit_update_state(&host_cb, st);
    });
}

/// Dispatch `update.*` commands (state, check, download, install).
pub(super) async fn dispatch(
    host: &HostHandle,
    auth: &AuthGuard,
    cmd: &str,
) -> NativeResult<Value> {
    auth.check("update.control")?;
    match cmd {
        "update.state" => Ok(serde_json::to_value(host.services.update.state()).unwrap()),
        "update.check" => {
            let host_cb = host.clone();
            let state = host
                .services
                .update
                .check(move |st| emit_update_state(&host_cb, st))
                .await;
            Ok(serde_json::to_value(state).unwrap())
        }
        "update.download" => {
            let host_cb = host.clone();
            let state = host
                .services
                .update
                .download(move |st| emit_update_state(&host_cb, st))
                .await;
            Ok(serde_json::to_value(state).unwrap())
        }
        "update.install" => {
            let host_cb = host.clone();
            let (state, install_action) = host
                .services
                .update
                .prepare_install(move |st| emit_update_state(&host_cb, st));
            if let Some(action) = install_action {
                let host_install = host.clone();
                tauri::async_runtime::spawn(async move {
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                    execute_install_action(host_install, action).await;
                });
            }
            Ok(serde_json::to_value(state).unwrap())
        }
        _ => Err(NativeError::NotFound(format!("unknown command `{cmd}`"))),
    }
}

async fn execute_install_action(host: HostHandle, action: InstallAction) {
    match action {
        InstallAction::LaunchInstaller(path) => launch_installer(&host, path).await,
        InstallAction::ReloadHotCga(_) => {
            let leaked = host.services.sessions.clear_webview_sessions();
            host.services.release_handles(leaked);
            if let Some(win) = host.app.get_webview_window(MAIN_WINDOW_LABEL) {
                let _ = win.eval("window.location.reload()");
            }
        }
    }
}

async fn launch_installer(host: &HostHandle, path: PathBuf) {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();

    #[cfg(target_os = "linux")]
    if ext == "appimage"
        && let Some(target_appimage) = std::env::var_os("APPIMAGE")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute() && p.is_file())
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
            host.quit();
        } else {
            mark_failed(host);
        }
        return;
    }

    #[cfg(target_os = "linux")]
    if ext == "deb" {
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
                host.quit();
                return;
            }
            clickgo_native_core::update::DebInstallOutcome::Failed => {
                mark_failed(host);
                return;
            }
            clickgo_native_core::update::DebInstallOutcome::NotSupported => {}
        }
    }

    #[cfg(target_os = "macos")]
    if matches!(ext.as_str(), "dmg" | "zip")
        && let Some(target_app) = std::env::current_exe()
            .ok()
            .and_then(|p| clickgo_native_core::update::detect_macos_app_bundle(&p))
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
                host.quit();
                return;
            }
            clickgo_native_core::update::MacInstallOutcome::Failed => {
                mark_failed(host);
                return;
            }
            clickgo_native_core::update::MacInstallOutcome::NotSupported => {}
        }
    }

    #[cfg(target_os = "windows")]
    if ext == "exe" {
        let spawn_res = std::process::Command::new(&path)
            .args(["/S", "/UPDATED"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn();
        if spawn_res.is_ok() {
            host.quit();
        } else {
            mark_failed(host);
        }
        return;
    }

    let open_res = host
        .app
        .opener()
        .open_path(path.to_string_lossy().into_owned(), None::<&str>);
    if open_res.is_err() {
        mark_failed(host);
        return;
    }
    host.quit();
}
