use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::error::{NativeError, NativeResult};
use crate::manifest::validate_app_id;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FileStat {
    pub path: String,
    pub is_file: bool,
    pub is_dir: bool,
    pub is_symlink: bool,
    pub size: u64,
    pub modified_ms: Option<u64>,
    pub created_ms: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DirEntryInfo {
    pub name: String,
    pub path: String,
    pub is_file: bool,
    pub is_dir: bool,
    pub size: u64,
    pub modified_ms: Option<u64>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum HashAlgorithm {
    Blake3,
    Sha256,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChunkReadResult {
    pub data_base64: String,
    pub bytes_read: usize,
    pub total_size: u64,
    pub eof: bool,
}

fn system_time_ms(t: std::io::Result<std::time::SystemTime>) -> Option<u64> {
    t.ok()
        .and_then(|st| st.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as u64)
}

/// Inspect file or directory metadata.
pub async fn stat(path: PathBuf) -> NativeResult<FileStat> {
    tokio::task::spawn_blocking(move || {
        let meta = std::fs::metadata(&path)?;
        let sym = std::fs::symlink_metadata(&path)
            .map(|m| m.file_type().is_symlink())
            .unwrap_or(false);
        Ok(FileStat {
            path: path.to_string_lossy().into_owned(),
            is_file: meta.is_file(),
            is_dir: meta.is_dir(),
            is_symlink: sym,
            size: meta.len(),
            modified_ms: system_time_ms(meta.modified()),
            created_ms: system_time_ms(meta.created()),
        })
    })
    .await
    .map_err(|e| NativeError::Internal(e.to_string()))?
}

/// Read an entire UTF-8 text file.
pub async fn read_text(path: PathBuf) -> NativeResult<String> {
    tokio::fs::read_to_string(&path)
        .await
        .map_err(NativeError::from)
}

/// Read raw bytes from a file (encoded as base64 for IPC callers if needed).
pub async fn read_bytes(path: PathBuf) -> NativeResult<Vec<u8>> {
    tokio::fs::read(&path).await.map_err(NativeError::from)
}

/// Write UTF-8 text to a file, creating parent directories when requested.
pub async fn write_text(path: PathBuf, content: String, create_parents: bool) -> NativeResult<()> {
    if create_parents
        && let Some(parent) = path.parent()
    {
        tokio::fs::create_dir_all(parent).await?;
    }
    tokio::fs::write(&path, content.as_bytes()).await?;
    Ok(())
}

/// Write raw bytes to a file, creating parent directories when requested.
pub async fn write_bytes(path: PathBuf, bytes: Vec<u8>, create_parents: bool) -> NativeResult<()> {
    if create_parents
        && let Some(parent) = path.parent()
    {
        tokio::fs::create_dir_all(parent).await?;
    }
    tokio::fs::write(&path, bytes).await?;
    Ok(())
}

/// Read a single chunk at `offset` (up to `length` bytes) without loading the whole file.
pub async fn read_chunk(
    path: PathBuf,
    offset: u64,
    length: usize,
) -> NativeResult<ChunkReadResult> {
    let clamped = length.min(16 * 1024 * 1024);
    tokio::task::spawn_blocking(move || {
        let mut file = std::fs::File::open(&path)?;
        let total_size = file.metadata()?.len();
        file.seek(SeekFrom::Start(offset))?;
        let mut buf = vec![0u8; clamped];
        let bytes_read = file.read(&mut buf)?;
        buf.truncate(bytes_read);
        let eof = offset.saturating_add(bytes_read as u64) >= total_size;
        Ok(ChunkReadResult {
            data_base64: BASE64.encode(&buf),
            bytes_read,
            total_size,
            eof,
        })
    })
    .await
    .map_err(|e| NativeError::Internal(e.to_string()))?
}

/// Write a chunk at `offset` without loading the entire file into memory.
pub async fn write_chunk(path: PathBuf, offset: u64, data: Vec<u8>) -> NativeResult<usize> {
    tokio::task::spawn_blocking(move || {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(&path)?;
        file.seek(SeekFrom::Start(offset))?;
        file.write_all(&data)?;
        Ok(data.len())
    })
    .await
    .map_err(|e| NativeError::Internal(e.to_string()))?
}

/// List entries inside a directory.
pub async fn list_dir(path: PathBuf) -> NativeResult<Vec<DirEntryInfo>> {
    tokio::task::spawn_blocking(move || {
        let mut entries = Vec::new();
        for item in std::fs::read_dir(&path)? {
            let entry = item?;
            let entry_path = entry.path();
            // Fall back to symlink metadata so a single broken symlink does not fail the whole listing.
            let meta = match entry.metadata().or_else(|_| std::fs::symlink_metadata(&entry_path)) {
                Ok(m) => m,
                Err(_) => continue,
            };
            entries.push(DirEntryInfo {
                name: entry.file_name().to_string_lossy().into_owned(),
                path: entry_path.to_string_lossy().into_owned(),
                is_file: meta.is_file(),
                is_dir: meta.is_dir(),
                size: meta.len(),
                modified_ms: system_time_ms(meta.modified()),
            });
        }
        entries.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(entries)
    })
    .await
    .map_err(|e| NativeError::Internal(e.to_string()))?
}

/// Create directory (optionally recursive).
pub async fn mkdir(path: PathBuf, recursive: bool) -> NativeResult<()> {
    if recursive {
        tokio::fs::create_dir_all(&path).await?;
    } else {
        tokio::fs::create_dir(&path).await?;
    }
    Ok(())
}

/// Move or rename a file or directory.
pub async fn rename(from: PathBuf, to: PathBuf) -> NativeResult<()> {
    tokio::fs::rename(&from, &to).await?;
    Ok(())
}

/// Copy a file to a new destination, creating parent directories if needed.
pub async fn copy_file(from: PathBuf, to: PathBuf) -> NativeResult<u64> {
    if let Some(parent) = to.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    let copied = tokio::fs::copy(&from, &to).await?;
    Ok(copied)
}

/// Remove a file or directory.
pub async fn remove(path: PathBuf, recursive: bool) -> NativeResult<()> {
    let meta = tokio::fs::symlink_metadata(&path).await?;
    if meta.is_dir() {
        if recursive {
            tokio::fs::remove_dir_all(&path).await?;
        } else {
            tokio::fs::remove_dir(&path).await?;
        }
    } else {
        tokio::fs::remove_file(&path).await?;
    }
    Ok(())
}

/// Stream-hash a file on disk using BLAKE3 or SHA-256 without buffering the full file in RAM.
pub async fn hash_file(path: PathBuf, algo: HashAlgorithm) -> NativeResult<String> {
    tokio::task::spawn_blocking(move || hash_file_sync(&path, algo))
        .await
        .map_err(|e| NativeError::Internal(e.to_string()))?
}

pub fn hash_file_sync(path: &Path, algo: HashAlgorithm) -> NativeResult<String> {
    let mut file = std::fs::File::open(path)?;
    let mut buf = [0u8; 64 * 1024];
    match algo {
        HashAlgorithm::Blake3 => {
            let mut hasher = blake3::Hasher::new();
            loop {
                let n = file.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                hasher.update(&buf[..n]);
            }
            Ok(hasher.finalize().to_hex().to_string())
        }
        HashAlgorithm::Sha256 => {
            let mut hasher = Sha256::new();
            loop {
                let n = file.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                hasher.update(&buf[..n]);
            }
            Ok(hex::encode(hasher.finalize()))
        }
    }
}

/// Resolve a ClickGo `/appdata/...` relative path strictly inside `<app_data_dir>/appdata/<app_id>/`.
/// Rejects path traversal, invalid segments, and symlink escapes outside the app sandbox root.
pub fn resolve_appdata_path(
    app_data_dir: &Path,
    app_id: &str,
    rel_path: &str,
    allow_root: bool,
) -> NativeResult<PathBuf> {
    validate_app_id(app_id)?;
    let root = app_data_dir.join("appdata").join(app_id);
    std::fs::create_dir_all(&root)?;
    let canon_root = std::fs::canonicalize(&root)?;

    let mut target = canon_root.clone();
    let mut depth = 0usize;
    for seg in rel_path.split(['/', '\\']) {
        if seg.is_empty() {
            continue;
        }
        if seg == "." || seg == ".." || seg.contains('\0') || seg.contains(':') {
            return Err(NativeError::PermissionDenied(format!(
                "invalid appdata path `{rel_path}`"
            )));
        }
        target.push(seg);
        depth += 1;
        if target.exists() {
            let resolved = std::fs::canonicalize(&target)?;
            if !resolved.starts_with(&canon_root) {
                return Err(NativeError::PermissionDenied(format!(
                    "appdata path escapes sandbox `{rel_path}`"
                )));
            }
        }
    }
    if depth == 0 && !allow_root {
        return Err(NativeError::PermissionDenied(
            "cannot modify appdata root directly".into(),
        ));
    }
    Ok(target)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn chunk_and_hash_work() {
        let dir = std::env::temp_dir().join(format!("cg-fs-test-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("sample.bin");

        write_chunk(file.clone(), 0, b"hello ".to_vec())
            .await
            .unwrap();
        write_chunk(file.clone(), 6, b"clickgo!".to_vec())
            .await
            .unwrap();

        let chunk = read_chunk(file.clone(), 6, 8).await.unwrap();
        let decoded = BASE64.decode(chunk.data_base64).unwrap();
        assert_eq!(decoded, b"clickgo!");
        assert!(chunk.eof);

        let b3 = hash_file(file.clone(), HashAlgorithm::Blake3).await.unwrap();
        let expected_b3 = blake3::hash(b"hello clickgo!").to_hex().to_string();
        assert_eq!(b3, expected_b3);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn appdata_path_sandbox_isolates_and_blocks_traversal() {
        let dir = std::env::temp_dir().join(format!("cg-appdata-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();

        let p = resolve_appdata_path(&dir, "com.example.app", "/history/projects.json", false).unwrap();
        assert!(p.ends_with(Path::new("appdata").join("com.example.app").join("history").join("projects.json")));

        let root = resolve_appdata_path(&dir, "com.example.app", "/", true).unwrap();
        assert!(root.ends_with(Path::new("appdata").join("com.example.app")));
        assert!(resolve_appdata_path(&dir, "com.example.app", "/", false).is_err());
        assert!(resolve_appdata_path(&dir, "com.example.app", "/../other/secret.json", false).is_err());
        assert!(resolve_appdata_path(&dir, "com.example.app", "C:/Windows/win.ini", false).is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
