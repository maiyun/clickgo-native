use std::path::{Path, PathBuf};

use super::feed::is_newer_version;
use super::{HotUpdateMeta, PendingUpdate};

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

pub(super) fn read_active_hot_meta(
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

pub(super) fn activate_hot_cga(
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
