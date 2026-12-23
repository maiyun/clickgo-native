use std::path::{Path, PathBuf};

use axum::{Router, routing::get};
use sha2::{Digest, Sha256};

use crate::manifest::UpdateConfig;

use super::feed::{
    detect_linux_package_kind, detect_managed_store, extract_cga_ext, extract_safe_installer_ext,
    select_pending_update_for, validate_update_url,
};
use super::*;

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
