use std::path::PathBuf;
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
    #[serde(skip_serializing_if = "Option::is_none")]
    pub progress: Option<UpdateProgress>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
}

/// Expected JSON update feed returned by `manifest.update.endpoint`.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateFeed {
    pub version: String,
    pub url: String,
    pub sha256: String,
    #[serde(default)]
    pub notes: Option<String>,
}

#[derive(Clone)]
struct InnerState {
    public: UpdateState,
    pending_feed: Option<UpdateFeed>,
    downloaded_file: Option<PathBuf>,
    in_flight_check: bool,
    in_flight_download: bool,
}

/// Software-level update coordinator with integrity verification (SHA-256) and concurrency guards.
#[derive(Clone)]
pub struct UpdateManager {
    config: UpdateConfig,
    current_version: String,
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
                progress: None,
                reason: Some(reason.into()),
                error_code: None,
            },
            None => UpdateState {
                status: "idle".into(),
                current_version: current_version.clone(),
                version: None,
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
            updates_dir: app_data_dir.join("updates"),
            client,
            inner: Arc::new(Mutex::new(InnerState {
                public: initial,
                pending_feed: None,
                downloaded_file: None,
                in_flight_check: false,
                in_flight_download: false,
            })),
        }
    }

    /// Return the current public update state snapshot.
    pub fn state(&self) -> UpdateState {
        self.inner.lock().unwrap().public.clone()
    }

    /// Check the configured trusted update feed for a newer version.
    pub async fn check<F>(&self, on_state: F) -> UpdateState
    where
        F: Fn(&UpdateState) + Send + Sync + 'static,
    {
        if let Some(reason) = compute_disabled_reason(&self.config) {
            let st = self.set_disabled(reason);
            on_state(&st);
            return st;
        }
        let Some(endpoint) = self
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
                progress: None,
                reason: None,
                error_code: None,
            };
            on_state(&guard.public);
        }

        let allow_dev = self.config.allow_in_dev;
        let result = async {
            let endpoint_url = validate_update_url(&endpoint, allow_dev)?;
            let resp = self.client.get(endpoint_url).send().await.map_err(|_| ())?;
            if !resp.status().is_success() {
                return Err(());
            }
            validate_update_url(resp.url().as_str(), allow_dev)?;
            let feed: UpdateFeed = resp.json().await.map_err(|_| ())?;
            if feed.version.trim().is_empty()
                || feed.url.trim().is_empty()
                || feed.sha256.trim().len() != 64
            {
                return Err(());
            }
            validate_update_url(&feed.url, allow_dev)?;
            extract_safe_installer_ext(&feed.url)?;
            Ok(feed)
        }
        .await;

        let mut guard = self.inner.lock().unwrap();
        guard.in_flight_check = false;
        match result {
            Ok(feed) => {
                if is_newer_version(&self.current_version, &feed.version) {
                    let version = feed.version.clone();
                    guard.pending_feed = Some(feed);
                    guard.downloaded_file = None;
                    guard.public = UpdateState {
                        status: "available".into(),
                        current_version: self.current_version.clone(),
                        version: Some(version),
                        progress: None,
                        reason: None,
                        error_code: None,
                    };
                } else {
                    guard.pending_feed = None;
                    guard.downloaded_file = None;
                    guard.public = UpdateState {
                        status: "up-to-date".into(),
                        current_version: self.current_version.clone(),
                        version: None,
                        progress: None,
                        reason: None,
                        error_code: None,
                    };
                }
            }
            Err(()) => {
                guard.public = UpdateState {
                    status: "error".into(),
                    current_version: self.current_version.clone(),
                    version: None,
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

    /// Download the previously discovered update package and verify its SHA-256 digest.
    pub async fn download<F>(&self, on_state: F) -> UpdateState
    where
        F: Fn(&UpdateState) + Send + Sync + 'static,
    {
        if let Some(reason) = compute_disabled_reason(&self.config) {
            let st = self.set_disabled(reason);
            on_state(&st);
            return st;
        }

        let feed = {
            let mut guard = self.inner.lock().unwrap();
            if guard.in_flight_download || guard.public.status == "downloaded" || guard.public.status == "restarting" {
                return guard.public.clone();
            }
            let Some(feed) = guard.pending_feed.clone() else {
                guard.public = UpdateState {
                    status: "error".into(),
                    current_version: self.current_version.clone(),
                    version: None,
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
                version: Some(feed.version.clone()),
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
            feed
        };

        let download_result = self.download_and_verify(&feed, &on_state).await;

        let mut guard = self.inner.lock().unwrap();
        guard.in_flight_download = false;
        match download_result {
            Ok(path) => {
                guard.downloaded_file = Some(path);
                guard.public = UpdateState {
                    status: "downloaded".into(),
                    current_version: self.current_version.clone(),
                    version: Some(feed.version),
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
                    version: Some(feed.version),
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

    async fn download_and_verify<F>(&self, feed: &UpdateFeed, on_state: &F) -> Result<PathBuf, ()>
    where
        F: Fn(&UpdateState),
    {
        tokio::fs::create_dir_all(&self.updates_dir)
            .await
            .map_err(|_| ())?;

        let allow_dev = self.config.allow_in_dev;
        let download_url = validate_update_url(&feed.url, allow_dev)?;
        let ext = extract_safe_installer_ext(&feed.url)?;
        let safe_ver: String = feed
            .version
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') { c } else { '_' })
            .collect();
        let target_path = self.updates_dir.join(format!("update-{safe_ver}.{ext}"));
        let temp_path = self.updates_dir.join(format!("update-{safe_ver}.{ext}.part"));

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
        if !actual_sha.eq_ignore_ascii_case(feed.sha256.trim()) {
            let _ = tokio::fs::remove_file(&temp_path).await;
            return Err(());
        }

        if tokio::fs::rename(&temp_path, &target_path).await.is_err() {
            let _ = tokio::fs::remove_file(&temp_path).await;
            return Err(());
        }
        Ok(target_path)
    }

    /// Transition from `downloaded` to `restarting` and return the verified local installer path.
    pub fn prepare_install<F>(&self, on_state: F) -> (UpdateState, Option<PathBuf>)
    where
        F: Fn(&UpdateState),
    {
        if let Some(reason) = compute_disabled_reason(&self.config) {
            let st = self.set_disabled(reason);
            on_state(&st);
            return (st, None);
        }

        let mut guard = self.inner.lock().unwrap();
        let ready_path = if guard.public.status == "downloaded" {
            guard.downloaded_file.clone().filter(|p| p.exists())
        } else {
            None
        };

        let Some(path) = ready_path else {
            guard.public = UpdateState {
                status: "error".into(),
                current_version: self.current_version.clone(),
                version: guard.public.version.clone(),
                progress: None,
                reason: None,
                error_code: Some("not-ready".into()),
            };
            let st = guard.public.clone();
            drop(guard);
            on_state(&st);
            return (st, None);
        };

        guard.public = UpdateState {
            status: "restarting".into(),
            current_version: self.current_version.clone(),
            version: guard.public.version.clone(),
            progress: None,
            reason: None,
            error_code: None,
        };
        let st = guard.public.clone();
        drop(guard);
        on_state(&st);
        (st, Some(path))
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
            progress: None,
            reason: Some(reason.into()),
            error_code: None,
        };
        guard.public.clone()
    }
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

fn compute_disabled_reason(cfg: &UpdateConfig) -> Option<&'static str> {
    if !cfg.enabled {
        return Some("not-enabled");
    }
    if cfg.portable {
        return Some("portable");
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
        let feed_json = serde_json::json!({
            "version": "4.1.0",
            "url": pkg_url,
            "sha256": digest,
        })
        .to_string();

        let payload_clone = payload.clone();
        let app = Router::new()
            .route("/feed.json", get(move || async move { feed_json.clone() }))
            .route("/pkg.AppImage", get(move || async move { payload_clone.clone() }));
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
        assert_eq!(checked.version.as_deref(), Some("4.1.0"));

        let downloaded = mgr.download(|_| {}).await;
        assert_eq!(downloaded.status, "downloaded");

        let (restarting, file) = mgr.prepare_install(|_| {});
        assert_eq!(restarting.status, "restarting");
        let file = file.expect("verified installer path");
        assert_eq!(std::fs::read(&file).unwrap(), payload);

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
        // Production rejects plain HTTP (even loopback) and non-installer extensions.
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
    }
}
