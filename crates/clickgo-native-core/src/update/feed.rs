use std::path::Path;

use crate::manifest::UpdateConfig;

use super::installer::detect_macos_app_bundle;
use super::{PendingKind, PendingUpdate, UpdateFeed};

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

pub(super) fn detect_linux_package_kind(
    appimage_env: Option<&str>,
    exe_path: Option<&Path>,
) -> Option<&'static str> {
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

pub(super) fn select_pending_update(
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

pub(super) fn select_pending_update_for(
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

pub(super) fn validate_update_url(raw: &str, allow_in_dev: bool) -> Result<url::Url, ()> {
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

pub(super) fn extract_safe_installer_ext(raw_url: &str) -> Result<String, ()> {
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

pub(super) fn extract_cga_ext(raw_url: &str) -> Result<String, ()> {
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

pub(super) fn detect_managed_store(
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

pub(super) fn compute_disabled_reason(cfg: &UpdateConfig) -> Option<&'static str> {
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
