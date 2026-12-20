use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use serde_json::Value;

use crate::error::{NativeError, NativeResult};
use crate::manifest::validate_app_id;

/// Persistent JSON key-value store isolated per namespace (`host` or `app:<appId>`).
/// Writes atomically via temp file replacement to prevent corruption on abrupt exit.
#[derive(Clone)]
pub struct StorageManager {
    root_dir: PathBuf,
    lock: Arc<Mutex<()>>,
}

impl StorageManager {
    pub fn new(app_data_dir: PathBuf) -> Self {
        Self {
            root_dir: app_data_dir.join("storage"),
            lock: Arc::new(Mutex::new(())),
        }
    }

    fn file_path(&self, app_id: Option<&str>) -> NativeResult<PathBuf> {
        match app_id {
            None => Ok(self.root_dir.join("host.json")),
            Some(id) => {
                validate_app_id(id)?;
                Ok(self.root_dir.join("apps").join(format!("{id}.json")))
            }
        }
    }

    fn read_map(&self, path: &PathBuf) -> NativeResult<BTreeMap<String, Value>> {
        if !path.exists() {
            return Ok(BTreeMap::new());
        }
        let raw = std::fs::read_to_string(path)?;
        let map: BTreeMap<String, Value> = serde_json::from_str(&raw)
            .map_err(|e| NativeError::Internal(format!("corrupt storage file: {e}")))?;
        Ok(map)
    }

    fn write_map(&self, path: &PathBuf, map: &BTreeMap<String, Value>) -> NativeResult<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let tmp = path.with_extension(format!("tmp.{}", uuid::Uuid::new_v4().simple()));
        let bytes = serde_json::to_vec_pretty(map)
            .map_err(|e| NativeError::Internal(format!("serialize storage failed: {e}")))?;
        if let Err(err) = std::fs::write(&tmp, bytes) {
            let _ = std::fs::remove_file(&tmp);
            return Err(err.into());
        }
        if let Err(err) = std::fs::rename(&tmp, path) {
            let _ = std::fs::remove_file(&tmp);
            return Err(err.into());
        }
        Ok(())
    }

    pub fn get(&self, app_id: Option<&str>, key: &str) -> NativeResult<Option<Value>> {
        let _guard = self.lock.lock().unwrap();
        let path = self.file_path(app_id)?;
        let map = self.read_map(&path)?;
        Ok(map.get(key).cloned())
    }

    pub fn set(&self, app_id: Option<&str>, key: &str, value: Value) -> NativeResult<()> {
        let _guard = self.lock.lock().unwrap();
        let path = self.file_path(app_id)?;
        let mut map = self.read_map(&path)?;
        map.insert(key.to_string(), value);
        self.write_map(&path, &map)
    }

    pub fn remove(&self, app_id: Option<&str>, key: &str) -> NativeResult<bool> {
        let _guard = self.lock.lock().unwrap();
        let path = self.file_path(app_id)?;
        let mut map = self.read_map(&path)?;
        let existed = map.remove(key).is_some();
        if existed {
            self.write_map(&path, &map)?;
        }
        Ok(existed)
    }

    pub fn keys(&self, app_id: Option<&str>) -> NativeResult<Vec<String>> {
        let _guard = self.lock.lock().unwrap();
        let path = self.file_path(app_id)?;
        let map = self.read_map(&path)?;
        Ok(map.keys().cloned().collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn storage_isolates_host_and_apps() {
        let dir = std::env::temp_dir().join(format!("cg-store-{}", uuid::Uuid::new_v4().simple()));
        let mgr = StorageManager::new(dir.clone());

        mgr.set(None, "theme", Value::String("dark".into())).unwrap();
        mgr.set(Some("net.maiyun.a"), "theme", Value::String("light".into()))
            .unwrap();

        assert_eq!(
            mgr.get(None, "theme").unwrap(),
            Some(Value::String("dark".into()))
        );
        assert_eq!(
            mgr.get(Some("net.maiyun.a"), "theme").unwrap(),
            Some(Value::String("light".into()))
        );
        assert_eq!(mgr.get(Some("net.maiyun.b"), "theme").unwrap(), None);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
