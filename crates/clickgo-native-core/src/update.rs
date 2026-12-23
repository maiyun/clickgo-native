use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;

use crate::manifest::UpdateConfig;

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
enum PendingKind {
    App,
    Cga,
}

impl PendingKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::App => "app",
            Self::Cga => "cga",
        }
    }
}

#[derive(Debug, Clone)]
struct PendingUpdate {
    kind: PendingKind,
    version: String,
    url: String,
    sha256: String,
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
        let disabled_reason = compute_disabled_reason(&config);
        let initial = match disabled_reason {
            Some(reason) => UpdateState {
                status: "disabled".into(),
                current_version: current_version.clone(),
                version: None,
                kind: None,
                progress: None,
                reason: Some(reason.into()),
                error_code: None,
            },
            None => UpdateState {
                status: "idle".into(),
                current_version: current_version.clone(),
                version: None,
                kind: None,
                progress: None,
                reason: None,
                error_code: None,
            },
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
            guard.public = UpdateState {
                status: "checking".into(),
                current_version: self.current_version.clone(),
                version: None,
                kind: None,
                progress: None,
                reason: None,
                error_code: None,
            };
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
                    status: "available".into(),
                    current_version: self.current_version.clone(),
                    version: Some(version),
                    kind: Some(kind),
                    progress: None,
                    reason: None,
                    error_code: None,
                };
            }
            Ok(None) => {
                guard.pending = None;
                guard.downloaded_file = None;
                guard.public = UpdateState {
                    status: "up-to-date".into(),
                    current_version: self.current_version.clone(),
                    version: None,
                    kind: None,
                    progress: None,
                    reason: None,
                    error_code: None,
                };
            }
            Err(()) => {
                guard.public = UpdateState {
                    status: "error".into(),
                    current_version: self.current_version.clone(),
                    version: None,
                    kind: None,
                    progress: None,
                    reason: None,
                    error_code: Some("check-failed".into()),
                };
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
                guard.public = UpdateState {
                    status: "error".into(),
                    current_version: self.current_version.clone(),
                    version: None,
                    kind: None,
                    progress: None,
                    reason: None,
                    error_code: Some("not-ready".into()),
                };
                let st = guard.public.clone();
                drop(guard);
                on_state(&st);
                return st;
            };
            guard.in_flight_download = true;
            guard.public = UpdateState {
                status: "downloading".into(),
                current_version: self.current_version.clone(),
                version: Some(pending.version.clone()),
                kind: Some(pending.kind.as_str().to_string()),
                progress: Some(UpdateProgress {
                    percent: 0.0,
                    transferred: 0,
                    total: 0,
                    bytes_per_second: 0,
                }),
                reason: None,
                error_code: None,
            };
            on_state(&guard.public);
            pending
        };

        let download_result = self.download_and_verify(&pending, &on_state).await;

        let mut guard = self.inner.lock().unwrap();
        guard.in_flight_download = false;
        match download_result {
            Ok(path) => {
                guard.downloaded_file = Some(path);
                guard.public = UpdateState {
                    status: "downloaded".into(),
                    current_version: self.current_version.clone(),
                    version: Some(pending.version),
                    kind: Some(pending.kind.as_str().to_string()),
                    progress: None,
                    reason: None,
                    error_code: None,
                };
            }
            Err(()) => {
                guard.downloaded_file = None;
                guard.public = UpdateState {
                    status: "error".into(),
                    current_version: self.current_version.clone(),
                    version: Some(pending.version),
                    kind: Some(pending.kind.as_str().to_string()),
                    progress: None,
                    reason: None,
                    error_code: Some("download-failed".into()),
                };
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
            guard.public = UpdateState {
                status: "error".into(),
                current_version: self.current_version.clone(),
                version: guard.public.version.clone(),
                kind: guard.public.kind.clone(),
                progress: None,
                reason: None,
                error_code: Some("not-ready".into()),
            };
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
                        guard.public = UpdateState {
                            status: "error".into(),
                            current_version: self.current_version.clone(),
                            version: Some(pending.version),
                            kind: Some("cga".into()),
                            progress: None,
                            reason: None,
                            error_code: Some("install-failed".into()),
                        };
                        let st = guard.public.clone();
                        drop(guard);
                        on_state(&st);
                        return (st, None);
                    }
                }
            }
        };

        guard.public = UpdateState {
            status: "restarting".into(),
            current_version: self.current_version.clone(),
            version: Some(pending.version),
            kind: Some(pending.kind.as_str().to_string()),
            progress: None,
            reason: None,
            error_code: None,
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
        guard.public = UpdateState {
            status: "error".into(),
            current_version: self.current_version.clone(),
            version: guard.public.version.clone(),
            kind: guard.public.kind.clone(),
            progress: None,
            reason: None,
            error_code: Some("install-failed".into()),
        };
        let st = guard.public.clone();
        drop(guard);
        on_state(&st);
        st
    }

    fn set_disabled(&self, reason: &str) -> UpdateState {
        let mut guard = self.inner.lock().unwrap();
        guard.public = UpdateState {
            status: "disabled".into(),
            current_version: self.current_version.clone(),
            version: None,
            kind: None,
            progress: None,
            reason: Some(reason.into()),
            error_code: None,
        };
        guard.public.clone()
    }
}

/// Canonical `(platform, arch)` pair matching `clickgo-compiler` & GitHub Releases naming:
/// `("win" | "mac" | "linux", "x64" | "arm64")`.
pub fn current_platform_arch() -> (&'static str, &'static str) {
    let platform = match std::env::consts::OS {
        "windows" => "win",
        "macos" => "mac",
        _ => "linux",
    };
    let arch = match std::env::consts::ARCH {
        "aarch64" => "arm64",
        "x86_64" => "x64",
        other => other,
    };
    (platform, arch)
}

/// Expand `{platform}` and `{arch}` placeholders in `manifest.update.endpoint`.
pub fn expand_endpoint_template(endpoint: &str) -> String {
    let (platform, arch) = current_platform_arch();
    endpoint
        .replace("{platform}", platform)
        .replace("{arch}", arch)
}

/// Resolve an activated `.cga` hot-update file under `<appDataDir>/hot-update/` if present
/// and strictly newer than `bundled_app_version` (preventing stale hot updates from overriding
/// a freshly reinstalled newer desktop application).
pub fn resolve_active_hot_cga(
    app_data_dir: &Path,
    bundled_app_version: &str,
    app_file: &str,
) -> Option<PathBuf> {
    let meta = read_active_hot_meta(app_data_dir, bundled_app_version, app_file)?;
    let target = app_data_dir.join("hot-update").join(&meta.file_name);
    target.is_file().then_some(target)
}

fn read_active_hot_meta(
    app_data_dir: &Path,
    bundled_app_version: &str,
    app_file: &str,
) -> Option<HotUpdateMeta> {
    let meta_path = app_data_dir.join("hot-update").join("meta.json");
    let raw = std::fs::read_to_string(meta_path).ok()?;
    let meta: HotUpdateMeta = serde_json::from_str(&raw).ok()?;
    let norm_meta = meta.app_file.trim_start_matches('/');
    let norm_req = app_file.trim_start_matches('/');
    if norm_meta != norm_req {
        return None;
    }
    if meta.file_name.contains(['/', '\\']) || meta.file_name.is_empty() {
        return None;
    }
    if !is_newer_version(bundled_app_version, &meta.version) {
        return None;
    }
    Some(meta)
}

fn activate_hot_cga(
    app_data_dir: &Path,
    app_file: &str,
    pending: &PendingUpdate,
    staged_cga: &Path,
) -> Result<PathBuf, ()> {
    let hot_dir = app_data_dir.join("hot-update");
    std::fs::create_dir_all(&hot_dir).map_err(|_| ())?;
    let file_name = "app.cga".to_string();
    let dest_cga = hot_dir.join(&file_name);
    let tmp_cga = hot_dir.join(format!("app.cga.tmp.{}", uuid::Uuid::new_v4().simple()));
    std::fs::copy(staged_cga, &tmp_cga).map_err(|_| ())?;
    if std::fs::rename(&tmp_cga, &dest_cga).is_err() {
        let _ = std::fs::remove_file(&tmp_cga);
        return Err(());
    }

    let meta = HotUpdateMeta {
        version: pending.version.clone(),
        sha256: pending.sha256.clone(),
        app_file: app_file.trim_start_matches('/').to_string(),
        file_name,
    };
    let meta_bytes = serde_json::to_vec_pretty(&meta).map_err(|_| ())?;
    let meta_path = hot_dir.join("meta.json");
    let tmp_meta = hot_dir.join(format!("meta.json.tmp.{}", uuid::Uuid::new_v4().simple()));
    if std::fs::write(&tmp_meta, meta_bytes).is_err() {
        let _ = std::fs::remove_file(&tmp_meta);
        return Err(());
    }
    if std::fs::rename(&tmp_meta, &meta_path).is_err() {
        let _ = std::fs::remove_file(&tmp_meta);
        return Err(());
    }
    Ok(dest_cga)
}

/// Detect the Linux packaging flavor of the currently running process so updates stay
/// within the same installation ecosystem (`.deb` upgrades `.deb`; `.AppImage` upgrades `.AppImage`).
pub fn current_linux_package_kind() -> Option<&'static str> {
    if std::env::consts::OS != "linux" {
        return None;
    }
    let appimage_env = std::env::var("APPIMAGE").ok();
    let exe_path = std::env::current_exe().ok();
    detect_linux_package_kind(appimage_env.as_deref(), exe_path.as_deref())
}

fn detect_linux_package_kind(appimage_env: Option<&str>, exe_path: Option<&Path>) -> Option<&'static str> {
    if appimage_env.is_some_and(|v| !v.trim().is_empty()) {
        return Some("appimage");
    }
    if exe_path.is_some_and(|p| p.starts_with("/usr/")) {
        return Some("deb");
    }
    None
}

/// Ordered `platforms` keys to probe in `latest.json` (format-specific key first on Linux,
/// falling back to the generic `{platform}-{arch}` key for backwards compatibility).
pub fn platform_lookup_keys(platform: &str, arch: &str, linux_kind: Option<&str>) -> Vec<String> {
    let base = format!("{platform}-{arch}");
    if platform == "linux"
        && let Some(kind) = linux_kind
    {
        return vec![format!("linux-{arch}-{kind}"), base];
    }
    vec![base]
}

/// Atomically replace a running Linux `.AppImage` file in place with a freshly verified update,
/// avoiding AppImageLauncher creating duplicate desktop entries from a temporary downloads path.
pub fn try_replace_appimage(downloaded: &Path, target_appimage: &Path) -> Result<(), std::io::Error> {
    if !target_appimage.is_absolute() || !target_appimage.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "target AppImage path must be an existing absolute file",
        ));
    }
    let parent = target_appimage.parent().ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "target AppImage has no parent directory")
    })?;
    let file_name = target_appimage
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("app.AppImage");
    let temp_sibling = parent.join(format!(".{file_name}.update.{}.tmp", uuid::Uuid::new_v4().simple()));
    std::fs::copy(downloaded, &temp_sibling)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Err(err) = std::fs::set_permissions(&temp_sibling, std::fs::Permissions::from_mode(0o755)) {
            let _ = std::fs::remove_file(&temp_sibling);
            return Err(err);
        }
    }
    if let Err(err) = std::fs::rename(&temp_sibling, target_appimage) {
        let _ = std::fs::remove_file(&temp_sibling);
        return Err(err);
    }
    Ok(())
}

/// Normalize a Linux `current_exe()` path captured before a package upgrade, stripping any
/// `" (deleted)"` suffix that `/proc/self/exe` may expose if the binary was already replaced.
pub fn normalize_linux_exe_path(exe: &Path) -> Option<PathBuf> {
    let raw = exe.to_string_lossy();
    let trimmed = raw.strip_suffix(" (deleted)").unwrap_or(&raw);
    let path = PathBuf::from(trimmed);
    if path.is_absolute() { Some(path) } else { None }
}

/// Outcome of attempting a silent elevated `.deb` installation on Linux via `pkexec dpkg -i`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DebInstallOutcome {
    /// Package was installed successfully; caller should relaunch and quit.
    Installed,
    /// User cancelled elevation or `dpkg` returned a non-zero exit status; keep app open.
    Failed,
    /// System lacks `pkexec` or `dpkg`; caller should fall back to `open_path`.
    NotSupported,
}

/// Check whether an executable exists on `PATH` (or at an absolute path).
#[cfg(target_os = "linux")]
fn has_executable(name: &str) -> bool {
    let candidate = Path::new(name);
    if candidate.is_absolute() {
        return candidate.is_file();
    }
    std::env::var_os("PATH").is_some_and(|paths| {
        std::env::split_paths(&paths).any(|dir| dir.join(name).is_file())
    })
}

/// Install a verified Linux `.deb` package via `pkexec dpkg -i -- <deb>` so the user only sees
/// the native Polkit password prompt instead of GNOME Software, with no network apt/flathub delay.
#[cfg(target_os = "linux")]
pub fn try_install_deb_via_pkexec(deb_path: &Path) -> DebInstallOutcome {
    let is_deb = deb_path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("deb"));
    if !is_deb || !deb_path.is_file() || !has_executable("pkexec") || !has_executable("dpkg") {
        return DebInstallOutcome::NotSupported;
    }
    match std::process::Command::new("pkexec")
        .args(["dpkg", "-i", "--"])
        .arg(deb_path)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
    {
        Ok(status) if status.success() => DebInstallOutcome::Installed,
        Ok(_) => DebInstallOutcome::Failed,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => DebInstallOutcome::NotSupported,
        Err(_) => DebInstallOutcome::Failed,
    }
}

/// Detect the enclosing macOS `.app` bundle path when running from an installed
/// `<App>.app/Contents/MacOS/<binary>`, rejecting read-only `/Volumes/` mounts and
/// Gatekeeper `AppTranslocation` paths where in-place replacement is impossible.
pub fn detect_macos_app_bundle(exe: &Path) -> Option<PathBuf> {
    let macos_dir = exe.parent()?;
    if macos_dir.file_name()?.to_str()? != "MacOS" {
        return None;
    }
    let contents_dir = macos_dir.parent()?;
    if contents_dir.file_name()?.to_str()? != "Contents" {
        return None;
    }
    let bundle = contents_dir.parent()?;
    if !bundle.is_absolute()
        || !bundle
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("app"))
    {
        return None;
    }
    let bundle_str = bundle.to_string_lossy();
    if bundle.starts_with("/Volumes/") || bundle_str.contains("/AppTranslocation/") {
        return None;
    }
    Some(bundle.to_path_buf())
}

/// Locate a single valid `.app` bundle (containing `Contents/Info.plist`) directly inside `dir`.
pub fn find_app_bundle_in_dir(dir: &Path) -> Option<PathBuf> {
    let entries = std::fs::read_dir(dir).ok()?;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir()
            && path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("app"))
            && path.join("Contents").join("Info.plist").is_file()
        {
            return Some(path);
        }
    }
    None
}

/// Atomically swap `staged_dir` (already located on the same filesystem as `target_dir`) into
/// `target_dir` using a sibling backup directory, rolling back automatically on error.
pub fn replace_directory_atomically(staged_dir: &Path, target_dir: &Path) -> Result<(), std::io::Error> {
    if !staged_dir.is_dir() || !target_dir.is_absolute() || !target_dir.is_dir() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "staged and target paths must be existing directories",
        ));
    }
    let parent = target_dir.parent().ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "target directory has no parent")
    })?;
    let name = target_dir
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("app.app");
    let backup = parent.join(format!(".{name}.backup.{}", uuid::Uuid::new_v4().simple()));
    std::fs::rename(target_dir, &backup)?;
    if let Err(err) = std::fs::rename(staged_dir, target_dir) {
        let _ = std::fs::rename(&backup, target_dir);
        return Err(err);
    }
    let _ = std::fs::remove_dir_all(&backup);
    Ok(())
}

/// POSIX single-quote escaping for safely embedding literal paths in elevated shell commands.
pub fn shell_single_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// Escape a string for embedding inside an AppleScript double-quoted string literal.
pub fn escape_applescript_string(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

/// Outcome of attempting an automatic in-place macOS `.app` replacement from `.dmg` or `.zip`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MacInstallOutcome {
    /// Target `.app` bundle was replaced successfully; caller should relaunch it and quit.
    Installed(PathBuf),
    /// Extraction, elevation, or replacement failed (or user cancelled password prompt).
    Failed,
    /// Archive format or running environment is not eligible for in-place replacement.
    NotSupported,
}

/// Extract a verified macOS `.dmg` or `.zip` update and replace `target_app` in place without
/// opening a Finder window. Uses atomic user-level swap when `target_app`'s parent is writable,
/// falling back to a single native macOS admin authorization prompt when needed.
#[cfg(target_os = "macos")]
pub fn try_install_macos_bundle(archive: &Path, target_app: &Path) -> MacInstallOutcome {
    let ext = match archive.extension().and_then(|e| e.to_str()) {
        Some(e) if e.eq_ignore_ascii_case("dmg") => "dmg",
        Some(e) if e.eq_ignore_ascii_case("zip") => "zip",
        _ => return MacInstallOutcome::NotSupported,
    };
    if !archive.is_file() || !target_app.is_absolute() || !target_app.is_dir() {
        return MacInstallOutcome::NotSupported;
    }
    let Some(target_parent) = target_app.parent() else {
        return MacInstallOutcome::NotSupported;
    };
    let stage_root = archive
        .parent()
        .unwrap_or_else(|| Path::new("/tmp"))
        .join(format!("mac-stage-{}", uuid::Uuid::new_v4().simple()));
    if std::fs::create_dir_all(&stage_root).is_err() {
        return MacInstallOutcome::Failed;
    }
    let staged_app = stage_root.join("App.app");

    let extracted_ok = if ext == "dmg" {
        let mount_dir = stage_root.join("mnt");
        if std::fs::create_dir_all(&mount_dir).is_err() {
            let _ = std::fs::remove_dir_all(&stage_root);
            return MacInstallOutcome::Failed;
        }
        let attached = std::process::Command::new("hdiutil")
            .args(["attach", "-nobrowse", "-readonly", "-noautoopen", "-mountpoint"])
            .arg(&mount_dir)
            .arg(archive)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        let copied = if attached {
            find_app_bundle_in_dir(&mount_dir).is_some_and(|src_app| {
                std::process::Command::new("ditto")
                    .arg(&src_app)
                    .arg(&staged_app)
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .status()
                    .is_ok_and(|s| s.success())
            })
        } else {
            false
        };
        if attached {
            let _ = std::process::Command::new("hdiutil")
                .args(["detach", "-force"])
                .arg(&mount_dir)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status();
        }
        copied
    } else {
        let extract_dir = stage_root.join("unzip");
        if std::fs::create_dir_all(&extract_dir).is_err() {
            let _ = std::fs::remove_dir_all(&stage_root);
            return MacInstallOutcome::Failed;
        }
        let unzipped = std::process::Command::new("ditto")
            .args(["-x", "-k"])
            .arg(archive)
            .arg(&extract_dir)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        if unzipped {
            find_app_bundle_in_dir(&extract_dir).is_some_and(|src_app| {
                std::fs::rename(&src_app, &staged_app).is_ok()
            })
        } else {
            false
        }
    };

    if !extracted_ok || !staged_app.join("Contents").join("Info.plist").is_file() {
        let _ = std::fs::remove_dir_all(&stage_root);
        return MacInstallOutcome::Failed;
    }

    // Best-effort removal of quarantine attribute so Gatekeeper doesn't block self-update.
    let _ = std::process::Command::new("xattr")
        .args(["-dr", "com.apple.quarantine"])
        .arg(&staged_app)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();

    let bundle_name = target_app
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("App.app");
    let sibling_new = target_parent.join(format!(".{bundle_name}.new.{}", uuid::Uuid::new_v4().simple()));

    // First try unprivileged copy + atomic swap in target_parent (works for ~/Applications and admin users).
    let sibling_copied = std::process::Command::new("ditto")
        .arg(&staged_app)
        .arg(&sibling_new)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    if sibling_copied {
        let swapped = replace_directory_atomically(&sibling_new, target_app).is_ok();
        let _ = std::fs::remove_dir_all(&sibling_new);
        let _ = std::fs::remove_dir_all(&stage_root);
        return if swapped {
            MacInstallOutcome::Installed(target_app.to_path_buf())
        } else {
            MacInstallOutcome::Failed
        };
    }
    let _ = std::fs::remove_dir_all(&sibling_new);

    // Parent directory requires admin privileges (e.g. non-admin user on /Applications):
    // prompt once via native macOS administrator authorization dialog.
    let backup = target_parent.join(format!(".{bundle_name}.backup.{}", uuid::Uuid::new_v4().simple()));
    let q_staged = shell_single_quote(&staged_app.to_string_lossy());
    let q_new = shell_single_quote(&sibling_new.to_string_lossy());
    let q_target = shell_single_quote(&target_app.to_string_lossy());
    let q_backup = shell_single_quote(&backup.to_string_lossy());
    let shell_cmd = format!(
        "set -e; ditto {q_staged} {q_new}; mv {q_target} {q_backup}; \
         if ! mv {q_new} {q_target}; then mv {q_backup} {q_target}; rm -rf {q_new}; exit 1; fi; \
         rm -rf {q_backup}"
    );
    let script = format!(
        "do shell script \"{}\" with administrator privileges",
        escape_applescript_string(&shell_cmd)
    );
    let elevated_ok = std::process::Command::new("osascript")
        .args(["-e", &script])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    let _ = std::fs::remove_dir_all(&stage_root);
    if elevated_ok {
        MacInstallOutcome::Installed(target_app.to_path_buf())
    } else {
        MacInstallOutcome::Failed
    }
}

fn select_pending_update(
    feed: &UpdateFeed,
    current_app_ver: &str,
    current_cga_ver: &str,
    allow_dev: bool,
) -> Result<Option<PendingUpdate>, ()> {
    let (platform, arch) = current_platform_arch();
    let linux_kind = current_linux_package_kind();
    select_pending_update_for(
        feed,
        current_app_ver,
        current_cga_ver,
        allow_dev,
        platform,
        arch,
        linux_kind,
    )
}

fn select_pending_update_for(
    feed: &UpdateFeed,
    current_app_ver: &str,
    current_cga_ver: &str,
    allow_dev: bool,
    platform: &str,
    arch: &str,
    linux_kind: Option<&str>,
) -> Result<Option<PendingUpdate>, ()> {
    let lookup_keys = platform_lookup_keys(platform, arch, linux_kind);

    // 1. Prefer full desktop app update if a newer version is available for this platform.
    if let Some(app_ver) = feed.version.as_deref().map(str::trim).filter(|s| !s.is_empty())
        && is_newer_version(current_app_ver, app_ver)
    {
        let artifact = lookup_keys
            .iter()
            .find_map(|key| feed.platforms.get(key))
            .map(|p| (p.url.as_str(), p.sha256.as_str()))
            .or(match (feed.url.as_deref(), feed.sha256.as_deref()) {
                (Some(u), Some(s)) => Some((u, s)),
                _ => None,
            });
        if let Some((url, sha)) = artifact {
            let url = url.trim();
            let sha = sha.trim();
            if url.is_empty() || !is_valid_sha256(sha) {
                return Err(());
            }
            validate_update_url(url, allow_dev)?;
            extract_safe_installer_ext(url)?;
            return Ok(Some(PendingUpdate {
                kind: PendingKind::App,
                version: app_ver.to_string(),
                url: url.to_string(),
                sha256: sha.to_string(),
            }));
        }
    }

    // 2. Otherwise check optional `.cga` hot update.
    if let Some(cga) = &feed.cga {
        let cga_ver = cga.version.trim();
        let cga_url = cga.url.trim();
        let cga_sha = cga.sha256.trim();
        if !cga_ver.is_empty() && is_newer_version(current_cga_ver, cga_ver) {
            if cga_url.is_empty() || !is_valid_sha256(cga_sha) {
                return Err(());
            }
            validate_update_url(cga_url, allow_dev)?;
            extract_cga_ext(cga_url)?;
            return Ok(Some(PendingUpdate {
                kind: PendingKind::Cga,
                version: cga_ver.to_string(),
                url: cga_url.to_string(),
                sha256: cga_sha.to_string(),
            }));
        }
    }

    // Reject completely empty/malformed feed with neither app nor cga metadata.
    let has_any_feed = feed.version.is_some()
        || !feed.platforms.is_empty()
        || feed.url.is_some()
        || feed.cga.is_some();
    if !has_any_feed {
        return Err(());
    }
    Ok(None)
}

fn is_valid_sha256(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn validate_update_url(raw: &str, allow_in_dev: bool) -> Result<url::Url, ()> {
    let parsed = url::Url::parse(raw.trim()).map_err(|_| ())?;
    if parsed.scheme() == "https" {
        return Ok(parsed);
    }
    if allow_in_dev
        && parsed.scheme() == "http"
        && matches!(parsed.host_str(), Some("127.0.0.1" | "localhost" | "::1" | "[::1]"))
    {
        return Ok(parsed);
    }
    Err(())
}

fn extract_safe_installer_ext(raw_url: &str) -> Result<String, ()> {
    let ext = raw_url
        .split('?')
        .next()
        .and_then(|s| s.rsplit('/').next())
        .and_then(|name| name.rsplit_once('.').map(|(_, e)| e))
        .ok_or(())?;
    let lower = ext.to_ascii_lowercase();
    const ALLOWED_EXTS: &[&str] = &[
        "exe", "msi", "dmg", "pkg", "deb", "rpm", "appimage", "zip", "tar", "gz",
    ];
    if ALLOWED_EXTS.contains(&lower.as_str()) {
        Ok(ext.to_string())
    } else {
        Err(())
    }
}

fn extract_cga_ext(raw_url: &str) -> Result<String, ()> {
    let ext = raw_url
        .split('?')
        .next()
        .and_then(|s| s.rsplit('/').next())
        .and_then(|name| name.rsplit_once('.').map(|(_, e)| e))
        .ok_or(())?;
    if ext.eq_ignore_ascii_case("cga") {
        Ok("cga".to_string())
    } else {
        Err(())
    }
}

/// Detect whether the running process is distributed/managed by a store or read-only sandbox
/// (Mac App Store, Linux Flatpak/Snap, Microsoft Store MSIX), where in-app self-updates and
/// executable hot-patching are forbidden by store policy and blocked by read-only mounts.
pub fn detect_managed_store_env() -> Option<&'static str> {
    let exe_path = std::env::current_exe().ok();
    let mas_sandbox = std::env::var_os("APP_SANDBOX_CONTAINER_ID")
        .is_some_and(|v| !v.is_empty());
    let flatpak_env = std::env::var_os("FLATPAK_ID").is_some_and(|v| !v.is_empty());
    let flatpak_info = Path::new("/.flatpak-info").exists();
    let snap_env = std::env::var_os("SNAP").is_some_and(|v| !v.is_empty());
    let mas_receipt = exe_path
        .as_deref()
        .and_then(detect_macos_app_bundle)
        .is_some_and(|bundle| bundle.join("Contents").join("_MASReceipt").join("receipt").is_file());
    detect_managed_store(
        std::env::consts::OS,
        exe_path.as_deref(),
        mas_sandbox || mas_receipt,
        flatpak_env || flatpak_info,
        snap_env,
    )
}

fn detect_managed_store(
    os: &str,
    exe_path: Option<&Path>,
    is_mas_or_sandbox: bool,
    is_flatpak: bool,
    is_snap: bool,
) -> Option<&'static str> {
    match os {
        "macos" if is_mas_or_sandbox => Some("store"),
        "linux" if is_flatpak || is_snap => Some("store"),
        "windows" => {
            let lower = exe_path.map(|p| p.to_string_lossy().to_ascii_lowercase());
            if lower.is_some_and(|s| s.contains("\\windowsapps\\") || s.contains("/windowsapps/")) {
                Some("store")
            } else {
                None
            }
        }
        _ => None,
    }
}

fn compute_disabled_reason(cfg: &UpdateConfig) -> Option<&'static str> {
    if !cfg.enabled {
        return Some("not-enabled");
    }
    if cfg.portable {
        return Some("portable");
    }
    if let Some(store_reason) = detect_managed_store_env() {
        return Some(store_reason);
    }
    if cfg!(debug_assertions) && !cfg.allow_in_dev {
        return Some("development");
    }
    None
}

/// Compare two semver-like version strings (`major.minor.patch[-pre]`).
pub fn is_newer_version(current: &str, candidate: &str) -> bool {
    let parse = |s: &str| -> (Vec<u64>, bool, String) {
        let trimmed = s.trim().trim_start_matches('v');
        let (core, pre) = match trimmed.split_once('-') {
            Some((c, p)) => (c, p.to_string()),
            None => (trimmed, String::new()),
        };
        let nums: Vec<u64> = core
            .split('.')
            .map(|part| part.parse::<u64>().unwrap_or(0))
            .collect();
        (nums, pre.is_empty(), pre)
    };
    let (c_nums, c_stable, c_pre) = parse(current);
    let (n_nums, n_stable, n_pre) = parse(candidate);
    let max_len = c_nums.len().max(n_nums.len());
    for i in 0..max_len {
        let a = *c_nums.get(i).unwrap_or(&0);
        let b = *n_nums.get(i).unwrap_or(&0);
        if b != a {
            return b > a;
        }
    }
    if c_stable != n_stable {
        // Stable release is newer than pre-release of the same core version.
        return n_stable;
    }
    compare_prerelease(&n_pre, &c_pre) == std::cmp::Ordering::Greater
}

fn compare_prerelease(a: &str, b: &str) -> std::cmp::Ordering {
    let mut a_parts = a.split('.');
    let mut b_parts = b.split('.');
    loop {
        match (a_parts.next(), b_parts.next()) {
            (Some(ap), Some(bp)) => {
                let ord = match (ap.parse::<u64>(), bp.parse::<u64>()) {
                    (Ok(an), Ok(bn)) => an.cmp(&bn),
                    (Ok(_), Err(_)) => std::cmp::Ordering::Less,
                    (Err(_), Ok(_)) => std::cmp::Ordering::Greater,
                    (Err(_), Err(_)) => ap.cmp(bp),
                };
                if ord != std::cmp::Ordering::Equal {
                    return ord;
                }
            }
            (Some(_), None) => return std::cmp::Ordering::Greater,
            (None, Some(_)) => return std::cmp::Ordering::Less,
            (None, None) => return std::cmp::Ordering::Equal,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Router, routing::get};

    #[test]
    fn semver_comparison_works() {
        assert!(is_newer_version("1.0.0", "1.0.1"));
        assert!(is_newer_version("1.2.3", "1.10.0"));
        assert!(is_newer_version("4.0.0-alpha.1", "4.0.0"));
        assert!(is_newer_version("4.0.0-alpha.1", "4.0.0-alpha.2"));
        assert!(is_newer_version("4.0.0-alpha.2", "4.0.0-alpha.10"));
        assert!(!is_newer_version("4.0.0-alpha.10", "4.0.0-alpha.2"));
        assert!(!is_newer_version("2.0.0", "1.9.9"));
        assert!(!is_newer_version("1.0.0", "1.0.0"));
    }

    #[tokio::test]
    async fn disabled_manager_reports_reason() {
        let dir = std::env::temp_dir().join(format!("cg-upd-dis-{}", uuid::Uuid::new_v4().simple()));
        let mgr = UpdateManager::new(UpdateConfig::default(), "4.0.0".into(), dir.clone());
        let st = mgr.check(|_| {}).await;
        assert_eq!(st.status, "disabled");
        assert_eq!(st.reason.as_deref(), Some("not-enabled"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn check_download_verify_and_prepare_install_roundtrip() {
        let dir = std::env::temp_dir().join(format!("cg-upd-ok-{}", uuid::Uuid::new_v4().simple()));
        let payload = b"clickgo-native-installer-binary-fixture".to_vec();
        let digest = hex::encode(Sha256::digest(&payload));

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let pkg_url = format!("http://{addr}/pkg.AppImage");
        let (platform, arch) = current_platform_arch();
        let platform_key = format!("{platform}-{arch}");
        let feed_json = serde_json::json!({
            "version": "4.1.0",
            "platforms": {
                platform_key: {
                    "url": pkg_url,
                    "sha256": digest,
                }
            }
        })
        .to_string();

        let payload_clone = payload.clone();
        let app = Router::new()
            .route(
                &format!("/feed-{platform}-{arch}.json"),
                get(move || async move { feed_json.clone() }),
            )
            .route("/pkg.AppImage", get(move || async move { payload_clone.clone() }));
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let cfg = UpdateConfig {
            enabled: true,
            endpoint: Some(format!("http://{addr}/feed-{{platform}}-{{arch}}.json")),
            portable: false,
            allow_in_dev: true,
        };
        let mgr = UpdateManager::new(cfg, "4.0.0".into(), dir.clone());

        let checked = mgr.check(|_| {}).await;
        assert_eq!(checked.status, "available");
        assert_eq!(checked.kind.as_deref(), Some("app"));
        assert_eq!(checked.version.as_deref(), Some("4.1.0"));

        let downloaded = mgr.download(|_| {}).await;
        assert_eq!(downloaded.status, "downloaded");
        assert_eq!(downloaded.kind.as_deref(), Some("app"));

        let (restarting, action) = mgr.prepare_install(|_| {});
        assert_eq!(restarting.status, "restarting");
        let Some(InstallAction::LaunchInstaller(file)) = action else {
            panic!("expected InstallAction::LaunchInstaller");
        };
        assert_eq!(std::fs::read(&file).unwrap(), payload);

        server.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn cga_hot_update_activates_overlay_and_respects_anti_rollback() {
        let dir = std::env::temp_dir().join(format!("cg-upd-cga-{}", uuid::Uuid::new_v4().simple()));
        let payload = b"-CGA-hot-updated-bundle-payload".to_vec();
        let digest = hex::encode(Sha256::digest(&payload));

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let feed_json = serde_json::json!({
            "version": "4.0.0",
            "cga": {
                "version": "4.0.5",
                "url": format!("http://{addr}/app.cga"),
                "sha256": digest,
            }
        })
        .to_string();

        let payload_clone = payload.clone();
        let app = Router::new()
            .route("/latest.json", get(move || async move { feed_json.clone() }))
            .route("/app.cga", get(move || async move { payload_clone.clone() }));
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let cfg = UpdateConfig {
            enabled: true,
            endpoint: Some(format!("http://{addr}/latest.json")),
            portable: false,
            allow_in_dev: true,
        };
        let mgr = UpdateManager::new(cfg, "4.0.0".into(), dir.clone()).with_app_file("app.cga".into());

        let checked = mgr.check(|_| {}).await;
        assert_eq!(checked.status, "available");
        assert_eq!(checked.kind.as_deref(), Some("cga"));
        assert_eq!(checked.version.as_deref(), Some("4.0.5"));

        let downloaded = mgr.download(|_| {}).await;
        assert_eq!(downloaded.status, "downloaded");

        let (restarting, action) = mgr.prepare_install(|_| {});
        assert_eq!(restarting.status, "restarting");
        let Some(InstallAction::ReloadHotCga(active_path)) = action else {
            panic!("expected InstallAction::ReloadHotCga");
        };
        assert_eq!(std::fs::read(&active_path).unwrap(), payload);

        // Active hot-update overlay resolves for bundled v4.0.0, and is superseded if reinstalled as v4.1.0.
        assert_eq!(
            resolve_active_hot_cga(&dir, "4.0.0", "app.cga").as_deref(),
            Some(active_path.as_path())
        );
        assert!(resolve_active_hot_cga(&dir, "4.1.0", "app.cga").is_none());

        // Subsequent check reports up-to-date because effective cga version is already 4.0.5.
        let mgr2 = UpdateManager::new(
            UpdateConfig {
                enabled: true,
                endpoint: Some(format!("http://{addr}/latest.json")),
                portable: false,
                allow_in_dev: true,
            },
            "4.0.0".into(),
            dir.clone(),
        );
        let checked_again = mgr2.check(|_| {}).await;
        assert_eq!(checked_again.status, "up-to-date");

        server.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn download_rejects_bad_sha256() {
        let dir = std::env::temp_dir().join(format!("cg-upd-bad-{}", uuid::Uuid::new_v4().simple()));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let feed_json = serde_json::json!({
            "version": "4.1.0",
            "url": format!("http://{addr}/pkg.AppImage"),
            "sha256": "0".repeat(64),
        })
        .to_string();

        let app = Router::new()
            .route("/feed.json", get(move || async move { feed_json.clone() }))
            .route("/pkg.AppImage", get(|| async { b"corrupted".to_vec() }));
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let cfg = UpdateConfig {
            enabled: true,
            endpoint: Some(format!("http://{addr}/feed.json")),
            portable: false,
            allow_in_dev: true,
        };
        let mgr = UpdateManager::new(cfg, "4.0.0".into(), dir.clone());
        let checked = mgr.check(|_| {}).await;
        assert_eq!(checked.status, "available");

        let downloaded = mgr.download(|_| {}).await;
        assert_eq!(downloaded.status, "error");
        assert_eq!(downloaded.error_code.as_deref(), Some("download-failed"));

        server.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn update_url_and_extension_hardening() {
        assert!(validate_update_url("https://updates.example.com/feed.json", false).is_ok());
        assert!(validate_update_url("http://updates.example.com/feed.json", false).is_err());
        assert!(validate_update_url("http://127.0.0.1:8080/feed.json", false).is_err());
        assert!(validate_update_url("http://127.0.0.1:8080/feed.json", true).is_ok());
        assert!(validate_update_url("http://evil.example.com/feed.json", true).is_err());

        assert!(extract_safe_installer_ext("https://cdn.example.com/app.AppImage").is_ok());
        assert!(extract_safe_installer_ext("https://cdn.example.com/setup.exe").is_ok());
        assert!(extract_safe_installer_ext("https://cdn.example.com/pwn.bat").is_err());
        assert!(extract_safe_installer_ext("https://cdn.example.com/pwn.sh").is_err());
        assert!(extract_safe_installer_ext("https://cdn.example.com/pwn.ps1").is_err());
        assert!(extract_cga_ext("https://cdn.example.com/app.cga").is_ok());
        assert!(extract_cga_ext("https://cdn.example.com/app.exe").is_err());
    }

    #[test]
    fn linux_format_detection_and_platform_key_matching() {
        assert_eq!(
            detect_linux_package_kind(Some("/home/user/Applications/App.AppImage"), Some(Path::new("/usr/lib/app/app"))),
            Some("appimage")
        );
        assert_eq!(
            detect_linux_package_kind(None, Some(Path::new("/usr/lib/clickgo-notepad/clickgo-notepad"))),
            Some("deb")
        );
        assert_eq!(
            detect_linux_package_kind(None, Some(Path::new("/home/user/clickgo-notepad/clickgo-notepad"))),
            None
        );

        let sha = "a".repeat(64);
        let feed: UpdateFeed = serde_json::from_value(serde_json::json!({
            "version": "4.0.1",
            "platforms": {
                "linux-x64": { "url": "https://cdn.example.com/app-4.0.1-linux-x64.AppImage", "sha256": sha },
                "linux-x64-deb": { "url": "https://cdn.example.com/app_4.0.1_amd64.deb", "sha256": sha },
                "linux-x64-appimage": { "url": "https://cdn.example.com/app-4.0.1-linux-x64.AppImage", "sha256": sha }
            }
        }))
        .unwrap();

        let deb_pick = select_pending_update_for(&feed, "4.0.0", "4.0.0", false, "linux", "x64", Some("deb"))
            .unwrap()
            .unwrap();
        assert!(deb_pick.url.ends_with(".deb"), "deb install must select linux-x64-deb");

        let appimage_pick =
            select_pending_update_for(&feed, "4.0.0", "4.0.0", false, "linux", "x64", Some("appimage"))
                .unwrap()
                .unwrap();
        assert!(
            appimage_pick.url.ends_with(".AppImage"),
            "AppImage install must select linux-x64-appimage"
        );

        // Backwards compatibility: legacy feed with only `linux-x64` falls back cleanly.
        let legacy_feed: UpdateFeed = serde_json::from_value(serde_json::json!({
            "version": "4.0.1",
            "platforms": {
                "linux-x64": { "url": "https://cdn.example.com/app_4.0.1_amd64.deb", "sha256": sha }
            }
        }))
        .unwrap();
        let fallback_pick =
            select_pending_update_for(&legacy_feed, "4.0.0", "4.0.0", false, "linux", "x64", Some("deb"))
                .unwrap()
                .unwrap();
        assert!(fallback_pick.url.ends_with(".deb"));
    }

    #[test]
    fn appimage_in_place_replacement_overwrites_atomically() {
        let dir = std::env::temp_dir().join(format!("cg-appimage-upd-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let existing = dir.join("ClickGoApp.AppImage");
        let downloaded = dir.join("update-4.0.1_abc.AppImage");
        std::fs::write(&existing, b"old-appimage-v4.0.0").unwrap();
        std::fs::write(&downloaded, b"new-appimage-v4.0.1").unwrap();

        try_replace_appimage(&downloaded, &existing).unwrap();
        assert_eq!(std::fs::read(&existing).unwrap(), b"new-appimage-v4.0.1");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&existing).unwrap().permissions().mode() & 0o111;
            assert_ne!(mode, 0, "replaced AppImage must be executable");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn linux_exe_normalization_strips_deleted_suffix() {
        assert_eq!(
            normalize_linux_exe_path(Path::new("/usr/bin/clickgo-notepad (deleted)")),
            Some(PathBuf::from("/usr/bin/clickgo-notepad"))
        );
        assert_eq!(
            normalize_linux_exe_path(Path::new("/usr/bin/clickgo-notepad")),
            Some(PathBuf::from("/usr/bin/clickgo-notepad"))
        );
        assert_eq!(normalize_linux_exe_path(Path::new("relative/bin")), None);
    }

    #[test]
    fn macos_app_bundle_detection_and_atomic_directory_swap() {
        assert_eq!(
            detect_macos_app_bundle(Path::new("/Applications/ClickGo Notepad.app/Contents/MacOS/clickgo-notepad")),
            Some(PathBuf::from("/Applications/ClickGo Notepad.app"))
        );
        assert_eq!(detect_macos_app_bundle(Path::new("/usr/local/bin/clickgo-notepad")), None);
        assert_eq!(
            detect_macos_app_bundle(Path::new("/Applications/NotAnApp/Contents/MacOS/clickgo-notepad")),
            None
        );
        assert_eq!(
            detect_macos_app_bundle(Path::new("/Volumes/ClickGo Notepad/ClickGo Notepad.app/Contents/MacOS/clickgo-notepad")),
            None,
            "Read-only mounted DMG volume must reject in-place replacement"
        );
        assert_eq!(
            detect_macos_app_bundle(Path::new(
                "/private/var/folders/ab/cd/T/AppTranslocation/1234/d/ClickGo Notepad.app/Contents/MacOS/clickgo-notepad"
            )),
            None,
            "Gatekeeper AppTranslocation path must reject in-place replacement"
        );

        let dir = std::env::temp_dir().join(format!("cg-mac-upd-{}", uuid::Uuid::new_v4().simple()));
        let extract = dir.join("extract");
        let junk = extract.join("Junk.app");
        let valid = extract.join("ClickGo Notepad.app");
        std::fs::create_dir_all(&junk).unwrap();
        std::fs::create_dir_all(valid.join("Contents")).unwrap();
        std::fs::write(valid.join("Contents").join("Info.plist"), b"<plist>v2</plist>").unwrap();
        assert_eq!(find_app_bundle_in_dir(&extract), Some(valid.clone()));

        let target = dir.join("ClickGo Notepad.app");
        std::fs::create_dir_all(target.join("Contents")).unwrap();
        std::fs::write(target.join("Contents").join("Info.plist"), b"<plist>v1</plist>").unwrap();

        replace_directory_atomically(&valid, &target).unwrap();
        assert_eq!(
            std::fs::read(target.join("Contents").join("Info.plist")).unwrap(),
            b"<plist>v2</plist>"
        );
        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().contains(".backup."))
            .collect();
        assert!(leftovers.is_empty(), "backup directory must be cleaned up after swap");

        assert_eq!(shell_single_quote("/Applications/My 'App'.app"), "'/Applications/My '\\''App'\\''.app'");
        assert_eq!(escape_applescript_string("a\"b\\c"), "a\\\"b\\\\c");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn store_and_sandbox_environments_disable_self_update() {
        assert_eq!(detect_managed_store("macos", None, true, false, false), Some("store"));
        assert_eq!(detect_managed_store("macos", None, false, false, false), None);
        assert_eq!(detect_managed_store("linux", None, false, true, false), Some("store"));
        assert_eq!(detect_managed_store("linux", None, false, false, true), Some("store"));
        assert_eq!(detect_managed_store("linux", None, false, false, false), None);
        assert_eq!(
            detect_managed_store(
                "windows",
                Some(Path::new(r"C:\Program Files\WindowsApps\App_1.0\app.exe")),
                false,
                false,
                false,
            ),
            Some("store")
        );
        assert_eq!(
            detect_managed_store(
                "windows",
                Some(Path::new(r"C:\Program Files\ClickGo Notepad\clickgo-notepad.exe")),
                false,
                false,
                false,
            ),
            None
        );
    }
}
