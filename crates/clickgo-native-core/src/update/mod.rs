mod feed;
mod hot;
mod installer;
#[cfg(test)]
mod tests;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;

use crate::manifest::UpdateConfig;

pub use feed::{
    current_linux_package_kind, current_platform_arch, detect_managed_store_env,
    expand_endpoint_template, is_newer_version, platform_lookup_keys,
};
pub use hot::resolve_active_hot_cga;
#[cfg(target_os = "linux")]
pub use installer::try_install_deb_via_pkexec;
#[cfg(target_os = "macos")]
pub use installer::try_install_macos_bundle;
pub use installer::{
    DebInstallOutcome, MacInstallOutcome, detect_macos_app_bundle, escape_applescript_string,
    find_app_bundle_in_dir, normalize_linux_exe_path, replace_directory_atomically,
    shell_single_quote, try_replace_appimage,
};

use feed::{
    compute_disabled_reason, extract_cga_ext, extract_safe_installer_ext, select_pending_update,
    validate_update_url,
};
use hot::{activate_hot_cga, read_active_hot_meta};

/// Download progress snapshot exposed to WebView apps.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct UpdateProgress {
    pub percent: f64,
    pub transferred: u64,
    pub total: u64,
    pub bytes_per_second: u64,
}

/// Public software-level update state. Never contains update URLs, credentials, or local file paths.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct UpdateState {
    pub status: String,
    pub current_version: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// `"app"` for full desktop installer update, `"cga"` for hot `.cga` bundle update.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub progress: Option<UpdateProgress>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
}

impl UpdateState {
    fn base(status: &str, current_version: &str) -> Self {
        Self {
            status: status.into(),
            current_version: current_version.into(),
            version: None,
            kind: None,
            progress: None,
            reason: None,
            error_code: None,
        }
    }

    fn disabled(current_version: &str, reason: &str) -> Self {
        Self {
            reason: Some(reason.into()),
            ..Self::base("disabled", current_version)
        }
    }

    fn error(
        current_version: &str,
        version: Option<String>,
        kind: Option<String>,
        code: &str,
    ) -> Self {
        Self {
            version,
            kind,
            error_code: Some(code.into()),
            ..Self::base("error", current_version)
        }
    }
}

/// Per-platform installer artifact inside a multi-platform `latest.json`.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlatformArtifact {
    pub url: String,
    pub sha256: String,
}

/// Optional `.cga` hot-update entry inside `latest.json` (replaces only the frontend `.cga`
/// via an overlay under `<appDataDir>/hot-update/` without touching the install directory).
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CgaUpdateFeed {
    pub version: String,
    pub url: String,
    pub sha256: String,
    #[serde(default)]
    pub notes: Option<String>,
}

/// Expected JSON update feed returned by `manifest.update.endpoint`.
/// Supports:
/// - Multi-platform `platforms["win-x64" | "win-arm64" | "mac-arm64" | "mac-x64" | "linux-x64" | "linux-arm64"]`
/// - Linux format-specific keys (`linux-{arch}-deb`, `linux-{arch}-appimage`) matched to the running install type
/// - Single-platform top-level `url` + `sha256`
/// - Optional `.cga` hot-update block (`cga`)
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateFeed {
    #[serde(default)]
    pub version: Option<String>,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub sha256: Option<String>,
    #[serde(default)]
    pub platforms: HashMap<String, PlatformArtifact>,
    #[serde(default)]
    pub cga: Option<CgaUpdateFeed>,
    #[serde(default)]
    pub notes: Option<String>,
}

/// Metadata persisted alongside an activated `.cga` hot update in `<appDataDir>/hot-update/meta.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HotUpdateMeta {
    pub version: String,
    pub sha256: String,
    pub app_file: String,
    pub file_name: String,
}

/// Action returned by `UpdateManager::prepare_install` instructing the Tauri host how to finish installation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstallAction {
    /// Launch a verified OS installer and gracefully quit the host process.
    LaunchInstaller(PathBuf),
    /// A verified `.cga` hot update has been activated in `<appDataDir>/hot-update/`; reload the WebView.
    ReloadHotCga(PathBuf),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PendingKind {
    App,
    Cga,
}

impl PendingKind {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::App => "app",
            Self::Cga => "cga",
        }
    }
}

#[derive(Debug, Clone)]
pub(super) struct PendingUpdate {
    pub(super) kind: PendingKind,
    pub(super) version: String,
    pub(super) url: String,
    pub(super) sha256: String,
}

#[derive(Clone)]
struct InnerState {
    public: UpdateState,
    pending: Option<PendingUpdate>,
    downloaded_file: Option<PathBuf>,
    in_flight_check: bool,
    in_flight_download: bool,
}

/// Software-level update coordinator supporting multi-platform `latest.json`, `{platform}`/`{arch}`
/// endpoint templates, SHA-256 verification, and atomic `.cga` hot-update overlays.
#[derive(Clone)]
pub struct UpdateManager {
    config: UpdateConfig,
    current_version: String,
    app_file: String,
    app_data_dir: PathBuf,
    updates_dir: PathBuf,
    client: reqwest::Client,
    inner: Arc<Mutex<InnerState>>,
}

impl UpdateManager {
    pub fn new(config: UpdateConfig, current_version: String, app_data_dir: PathBuf) -> Self {
        let initial = match compute_disabled_reason(&config) {
            Some(reason) => UpdateState::disabled(&current_version, reason),
            None => UpdateState::base("idle", &current_version),
        };
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(300))
            .build()
            .unwrap_or_default();

        Self {
            config,
            current_version,
            app_file: "app.cga".into(),
            updates_dir: app_data_dir.join("updates"),
            app_data_dir,
            client,
            inner: Arc::new(Mutex::new(InnerState {
                public: initial,
                pending: None,
                downloaded_file: None,
                in_flight_check: false,
                in_flight_download: false,
            })),
        }
    }

    /// Set the relative `.cga` filename from `manifest.app` (defaults to `"app.cga"`).
    pub fn with_app_file(mut self, app_file: String) -> Self {
        let cleaned = app_file.trim_start_matches('/').trim().to_string();
        if !cleaned.is_empty() {
            self.app_file = cleaned;
        }
        self
    }

    /// Return whether self-update capability should be exposed to the WebView (false when
    /// disabled in manifest, running as a portable build, or managed by an app store/sandbox).
    pub fn is_capability_available(&self) -> bool {
        let guard = self.inner.lock().unwrap();
        !matches!(
            guard.public.reason.as_deref(),
            Some("not-enabled" | "portable" | "store")
        )
    }

    /// Return the current public update state snapshot.
    pub fn state(&self) -> UpdateState {
        self.inner.lock().unwrap().public.clone()
    }

    /// Effective `.cga` version currently running (`max(bundled_app_version, active_hot_cga_version)`).
    fn effective_cga_version(&self) -> String {
        if let Some(meta) = read_active_hot_meta(&self.app_data_dir, &self.current_version, &self.app_file) {
            return meta.version;
        }
        self.current_version.clone()
    }

    /// Check the configured trusted update feed for a newer desktop package or `.cga` hot update.
    pub async fn check<F>(&self, on_state: F) -> UpdateState
    where
        F: Fn(&UpdateState) + Send + Sync + 'static,
    {
        if let Some(reason) = compute_disabled_reason(&self.config) {
            let st = self.set_disabled(reason);
            on_state(&st);
            return st;
        }
        let Some(raw_endpoint) = self
            .config
            .endpoint
            .as_ref()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
        else {
            let st = self.set_disabled("not-enabled");
            on_state(&st);
            return st;
        };

        {
            let mut guard = self.inner.lock().unwrap();
            if guard.in_flight_check || guard.in_flight_download || guard.public.status == "restarting" {
                return guard.public.clone();
            }
            guard.in_flight_check = true;
            guard.public = UpdateState::base("checking", &self.current_version);
            on_state(&guard.public);
        }

        let endpoint = expand_endpoint_template(&raw_endpoint);
        let allow_dev = self.config.allow_in_dev;
        let current_app_ver = self.current_version.clone();
        let current_cga_ver = self.effective_cga_version();
        let result = async {
            let endpoint_url = validate_update_url(&endpoint, allow_dev)?;
            let resp = self.client.get(endpoint_url).send().await.map_err(|_| ())?;
            if !resp.status().is_success() {
                return Err(());
            }
            validate_update_url(resp.url().as_str(), allow_dev)?;
            let feed: UpdateFeed = resp.json().await.map_err(|_| ())?;
            select_pending_update(&feed, &current_app_ver, &current_cga_ver, allow_dev)
        }
        .await;

        let mut guard = self.inner.lock().unwrap();
        guard.in_flight_check = false;
        match result {
            Ok(Some(pending)) => {
                let version = pending.version.clone();
                let kind = pending.kind.as_str().to_string();
                guard.pending = Some(pending);
                guard.downloaded_file = None;
                guard.public = UpdateState {
                    version: Some(version),
                    kind: Some(kind),
                    ..UpdateState::base("available", &self.current_version)
                };
            }
            Ok(None) => {
                guard.pending = None;
                guard.downloaded_file = None;
                guard.public = UpdateState::base("up-to-date", &self.current_version);
            }
            Err(()) => {
                guard.public = UpdateState::error(&self.current_version, None, None, "check-failed");
            }
        }
        let snapshot = guard.public.clone();
        drop(guard);
        on_state(&snapshot);
        snapshot
    }

    /// Download the previously discovered update package (installer or `.cga`) and verify its SHA-256 digest.
    pub async fn download<F>(&self, on_state: F) -> UpdateState
    where
        F: Fn(&UpdateState) + Send + Sync + 'static,
    {
        if let Some(reason) = compute_disabled_reason(&self.config) {
            let st = self.set_disabled(reason);
            on_state(&st);
            return st;
        }

        let pending = {
            let mut guard = self.inner.lock().unwrap();
            if guard.in_flight_download || guard.public.status == "downloaded" || guard.public.status == "restarting" {
                return guard.public.clone();
            }
            let Some(pending) = guard.pending.clone() else {
                guard.public = UpdateState::error(&self.current_version, None, None, "not-ready");
                let st = guard.public.clone();
                drop(guard);
                on_state(&st);
                return st;
            };
            guard.in_flight_download = true;
            guard.public = UpdateState {
                version: Some(pending.version.clone()),
                kind: Some(pending.kind.as_str().to_string()),
                progress: Some(UpdateProgress {
                    percent: 0.0,
                    transferred: 0,
                    total: 0,
                    bytes_per_second: 0,
                }),
                ..UpdateState::base("downloading", &self.current_version)
            };
            on_state(&guard.public);
            pending
        };

        let download_result = self.download_and_verify(&pending, &on_state).await;

        let mut guard = self.inner.lock().unwrap();
        guard.in_flight_download = false;
        let kind = Some(pending.kind.as_str().to_string());
        match download_result {
            Ok(path) => {
                guard.downloaded_file = Some(path);
                guard.public = UpdateState {
                    version: Some(pending.version),
                    kind,
                    ..UpdateState::base("downloaded", &self.current_version)
                };
            }
            Err(()) => {
                guard.downloaded_file = None;
                guard.public = UpdateState::error(
                    &self.current_version,
                    Some(pending.version),
                    kind,
                    "download-failed",
                );
            }
        }
        let snapshot = guard.public.clone();
        drop(guard);
        on_state(&snapshot);
        snapshot
    }

    async fn download_and_verify<F>(&self, pending: &PendingUpdate, on_state: &F) -> Result<PathBuf, ()>
    where
        F: Fn(&UpdateState),
    {
        tokio::fs::create_dir_all(&self.updates_dir)
            .await
            .map_err(|_| ())?;

        let allow_dev = self.config.allow_in_dev;
        let download_url = validate_update_url(&pending.url, allow_dev)?;
        let ext = match pending.kind {
            PendingKind::App => extract_safe_installer_ext(&pending.url)?,
            PendingKind::Cga => extract_cga_ext(&pending.url)?,
        };
        let safe_ver: String = pending
            .version
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') { c } else { '_' })
            .collect();
        let prefix = match pending.kind {
            PendingKind::App => "update",
            PendingKind::Cga => "cga",
        };
        let target_path = self.updates_dir.join(format!("{prefix}-{safe_ver}.{ext}"));
        let temp_path = self.updates_dir.join(format!("{prefix}-{safe_ver}.{ext}.part"));

        let resp = self.client.get(download_url).send().await.map_err(|_| ())?;
        if !resp.status().is_success() {
            return Err(());
        }
        validate_update_url(resp.url().as_str(), allow_dev)?;
        let total = resp.content_length().unwrap_or(0);
        let mut file = tokio::fs::File::create(&temp_path).await.map_err(|_| ())?;
        let mut stream = resp.bytes_stream();
        let mut hasher = Sha256::new();
        let mut transferred: u64 = 0;
        let started = Instant::now();
        let mut last_emit = Instant::now();

        while let Some(chunk_res) = stream.next().await {
            let chunk = match chunk_res {
                Ok(c) => c,
                Err(_) => {
                    let _ = tokio::fs::remove_file(&temp_path).await;
                    return Err(());
                }
            };
            if file.write_all(&chunk).await.is_err() {
                let _ = tokio::fs::remove_file(&temp_path).await;
                return Err(());
            }
            hasher.update(&chunk);
            transferred = transferred.saturating_add(chunk.len() as u64);

            if last_emit.elapsed() >= Duration::from_millis(120) {
                last_emit = Instant::now();
                let elapsed_secs = started.elapsed().as_secs_f64().max(0.001);
                let bps = (transferred as f64 / elapsed_secs) as u64;
                let percent = if total > 0 {
                    ((transferred as f64 / total as f64) * 100.0).clamp(0.0, 100.0)
                } else {
                    0.0
                };
                let snapshot = {
                    let mut guard = self.inner.lock().unwrap();
                    guard.public.progress = Some(UpdateProgress {
                        percent,
                        transferred,
                        total,
                        bytes_per_second: bps,
                    });
                    guard.public.clone()
                };
                on_state(&snapshot);
            }
        }

        if file.flush().await.is_err() {
            let _ = tokio::fs::remove_file(&temp_path).await;
            return Err(());
        }
        drop(file);

        let actual_sha = hex::encode(hasher.finalize());
        if !actual_sha.eq_ignore_ascii_case(pending.sha256.trim()) {
            let _ = tokio::fs::remove_file(&temp_path).await;
            return Err(());
        }

        if tokio::fs::rename(&temp_path, &target_path).await.is_err() {
            let _ = tokio::fs::remove_file(&temp_path).await;
            return Err(());
        }
        Ok(target_path)
    }

    /// Transition from `downloaded` to `restarting` and return the host install action:
    /// - Full app update -> `InstallAction::LaunchInstaller(path)`
    /// - `.cga` hot update -> atomically activates `<appDataDir>/hot-update/` and returns `InstallAction::ReloadHotCga(path)`
    pub fn prepare_install<F>(&self, on_state: F) -> (UpdateState, Option<InstallAction>)
    where
        F: Fn(&UpdateState),
    {
        if let Some(reason) = compute_disabled_reason(&self.config) {
            let st = self.set_disabled(reason);
            on_state(&st);
            return (st, None);
        }

        let mut guard = self.inner.lock().unwrap();
        let ready = if guard.public.status == "downloaded" {
            guard
                .downloaded_file
                .clone()
                .filter(|p| p.exists())
                .zip(guard.pending.clone())
        } else {
            None
        };

        let Some((path, pending)) = ready else {
            guard.public = UpdateState::error(
                &self.current_version,
                guard.public.version.clone(),
                guard.public.kind.clone(),
                "not-ready",
            );
            let st = guard.public.clone();
            drop(guard);
            on_state(&st);
            return (st, None);
        };

        let action = match pending.kind {
            PendingKind::App => InstallAction::LaunchInstaller(path),
            PendingKind::Cga => {
                match activate_hot_cga(&self.app_data_dir, &self.app_file, &pending, &path) {
                    Ok(active_path) => InstallAction::ReloadHotCga(active_path),
                    Err(()) => {
                        guard.public = UpdateState::error(
                            &self.current_version,
                            Some(pending.version),
                            Some("cga".into()),
                            "install-failed",
                        );
                        let st = guard.public.clone();
                        drop(guard);
                        on_state(&st);
                        return (st, None);
                    }
                }
            }
        };

        guard.public = UpdateState {
            version: Some(pending.version),
            kind: Some(pending.kind.as_str().to_string()),
            ..UpdateState::base("restarting", &self.current_version)
        };
        let st = guard.public.clone();
        drop(guard);
        on_state(&st);
        (st, Some(action))
    }

    /// Report an asynchronous install launch failure and revert from `restarting`.
    pub fn mark_install_failed<F>(&self, on_state: F) -> UpdateState
    where
        F: Fn(&UpdateState),
    {
        let mut guard = self.inner.lock().unwrap();
        guard.public = UpdateState::error(
            &self.current_version,
            guard.public.version.clone(),
            guard.public.kind.clone(),
            "install-failed",
        );
        let st = guard.public.clone();
        drop(guard);
        on_state(&st);
        st
    }

    fn set_disabled(&self, reason: &str) -> UpdateState {
        let mut guard = self.inner.lock().unwrap();
        guard.public = UpdateState::disabled(&self.current_version, reason);
        guard.public.clone()
    }
}
