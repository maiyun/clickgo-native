use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use rusqlite::config::DbConfig;
use rusqlite::limits::Limit;
use rusqlite::types::{Value as SqlValue, ValueRef};
use rusqlite::{Connection, params_from_iter};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use uuid::Uuid;

use crate::error::{NativeError, NativeResult};
use crate::manifest::validate_app_id;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SqlExecResult {
    pub rows_affected: usize,
    pub last_insert_rowid: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SqlQueryResult {
    pub columns: Vec<String>,
    pub rows: Vec<Map<String, Value>>,
}

/// Manages bundled SQLite connections with WAL enabled by default.
/// Supports sandboxed per-app databases (`db.app`) and arbitrary paths (`db.open`).
#[derive(Clone)]
pub struct DbManager {
    root_dir: PathBuf,
    conns: Arc<Mutex<HashMap<String, Arc<Mutex<Connection>>>>>,
}

impl DbManager {
    pub fn new(app_data_dir: PathBuf) -> Self {
        Self {
            root_dir: app_data_dir.join("db"),
            conns: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Open a sandboxed SQLite database isolated under `<app_data>/db/<appId>/<name>.sqlite`.
    pub fn open_app_db(&self, app_id: &str, name: &str) -> NativeResult<String> {
        validate_app_id(app_id)?;
        validate_db_name(name)?;
        let path = self
            .root_dir
            .join(app_id)
            .join(format!("{name}.sqlite"));
        self.open_path(&path)
    }

    /// Open a SQLite database at an explicit filesystem path (or `:memory:` for Rust callers).
    pub fn open_path(&self, path: &Path) -> NativeResult<String> {
        if path != Path::new(":memory:")
            && let Some(parent) = path.parent()
        {
            std::fs::create_dir_all(parent)?;
        }
        let conn = if path == Path::new(":memory:") {
            Connection::open_in_memory()
        } else {
            Connection::open(path)
        }
        .map_err(|e| NativeError::Database(e.to_string()))?;

        // Harden SQLite against cross-database / arbitrary-file escape via ATTACH (load_extension is disabled at compile time).
        conn.set_limit(Limit::SQLITE_LIMIT_ATTACHED, 0);
        let _ = conn.set_db_config(DbConfig::SQLITE_DBCONFIG_DEFENSIVE, true);

        let _ = conn.pragma_update(None, "journal_mode", "WAL");
        let _ = conn.pragma_update(None, "foreign_keys", "ON");
        let _ = conn.busy_timeout(std::time::Duration::from_secs(5));

        let handle_id = format!("db_{}", Uuid::new_v4().simple());
        self.conns
            .lock()
            .unwrap()
            .insert(handle_id.clone(), Arc::new(Mutex::new(conn)));
        Ok(handle_id)
    }

    fn get_conn(&self, handle_id: &str) -> NativeResult<Arc<Mutex<Connection>>> {
        self.conns
            .lock()
            .unwrap()
            .get(handle_id)
            .cloned()
            .ok_or_else(|| NativeError::HandleNotFound(handle_id.to_string()))
    }

    /// Execute a write/DDL SQL statement with JSON positional parameters.
    pub async fn execute(
        &self,
        handle_id: &str,
        sql: String,
        params: Vec<Value>,
    ) -> NativeResult<SqlExecResult> {
        let conn = self.get_conn(handle_id)?;
        tokio::task::spawn_blocking(move || {
            let guard = conn.lock().unwrap();
            let bound = json_to_sql_params(&params);
            let rows_affected = guard
                .execute(&sql, params_from_iter(bound))
                .map_err(|e| NativeError::Database(e.to_string()))?;
            let last_insert_rowid = guard.last_insert_rowid();
            Ok(SqlExecResult {
                rows_affected,
                last_insert_rowid,
            })
        })
        .await
        .map_err(|e| NativeError::Internal(e.to_string()))?
    }

    /// Run a SELECT query and return rows as JSON objects.
    pub async fn query(
        &self,
        handle_id: &str,
        sql: String,
        params: Vec<Value>,
    ) -> NativeResult<SqlQueryResult> {
        let conn = self.get_conn(handle_id)?;
        tokio::task::spawn_blocking(move || {
            let guard = conn.lock().unwrap();
            let mut stmt = guard
                .prepare(&sql)
                .map_err(|e| NativeError::Database(e.to_string()))?;
            let columns: Vec<String> = stmt
                .column_names()
                .iter()
                .map(|c| c.to_string())
                .collect();
            let bound = json_to_sql_params(&params);
            let mut rows_iter = stmt
                .query(params_from_iter(bound))
                .map_err(|e| NativeError::Database(e.to_string()))?;

            let mut rows = Vec::new();
            while let Some(row) = rows_iter
                .next()
                .map_err(|e| NativeError::Database(e.to_string()))?
            {
                let mut obj = Map::with_capacity(columns.len());
                for (idx, col) in columns.iter().enumerate() {
                    let val = row
                        .get_ref(idx)
                        .map_err(|e| NativeError::Database(e.to_string()))?;
                    obj.insert(col.clone(), sql_ref_to_json(val));
                }
                rows.push(obj);
            }
            Ok(SqlQueryResult { columns, rows })
        })
        .await
        .map_err(|e| NativeError::Internal(e.to_string()))?
    }

    pub fn close(&self, handle_id: &str) -> bool {
        self.conns.lock().unwrap().remove(handle_id).is_some()
    }
}

fn validate_db_name(name: &str) -> NativeResult<()> {
    let valid = !name.is_empty()
        && name.len() <= 64
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'));
    if valid {
        Ok(())
    } else {
        Err(NativeError::InvalidParam(format!(
            "invalid database name `{name}`"
        )))
    }
}

fn json_to_sql_params(params: &[Value]) -> Vec<SqlValue> {
    params
        .iter()
        .map(|v| match v {
            Value::Null => SqlValue::Null,
            Value::Bool(b) => SqlValue::Integer(if *b { 1 } else { 0 }),
            Value::Number(n) => {
                if let Some(i) = n.as_i64() {
                    SqlValue::Integer(i)
                } else if let Some(f) = n.as_f64() {
                    SqlValue::Real(f)
                } else {
                    SqlValue::Text(n.to_string())
                }
            }
            Value::String(s) => SqlValue::Text(s.clone()),
            other => SqlValue::Text(other.to_string()),
        })
        .collect()
}

fn sql_ref_to_json(val: ValueRef<'_>) -> Value {
    match val {
        ValueRef::Null => Value::Null,
        ValueRef::Integer(i) => Value::from(i),
        ValueRef::Real(f) => Value::from(f),
        ValueRef::Text(bytes) => Value::String(String::from_utf8_lossy(bytes).into_owned()),
        ValueRef::Blob(bytes) => Value::String(format!("base64:{}", BASE64.encode(bytes))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn sqlite_app_db_crud() {
        let dir = std::env::temp_dir().join(format!("cg-db-{}", uuid::Uuid::new_v4().simple()));
        let mgr = DbManager::new(dir.clone());
        let handle = mgr.open_app_db("net.maiyun.demo", "sync_index").unwrap();

        mgr.execute(
            &handle,
            "CREATE TABLE files (id INTEGER PRIMARY KEY, path TEXT NOT NULL, hash TEXT)".into(),
            vec![],
        )
        .await
        .unwrap();

        let ins = mgr
            .execute(
                &handle,
                "INSERT INTO files (path, hash) VALUES (?1, ?2)".into(),
                vec![Value::from("/docs/a.md"), Value::from("abc123")],
            )
            .await
            .unwrap();
        assert_eq!(ins.rows_affected, 1);

        let res = mgr
            .query(&handle, "SELECT path, hash FROM files".into(), vec![])
            .await
            .unwrap();
        assert_eq!(res.rows.len(), 1);
        assert_eq!(res.rows[0]["path"], Value::from("/docs/a.md"));

        assert!(mgr.close(&handle));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn sqlite_blocks_attach_database_escape() {
        let dir = std::env::temp_dir().join(format!("cg-db-sec-{}", uuid::Uuid::new_v4().simple()));
        let mgr = DbManager::new(dir.clone());
        let handle = mgr.open_app_db("net.maiyun.plugin", "main").unwrap();
        let target = dir.join("escaped.sqlite");
        let sql = format!("ATTACH DATABASE '{}' AS escaped", target.display());
        let res = mgr.execute(&handle, sql, vec![]).await;
        assert!(res.is_err(), "ATTACH DATABASE must be blocked");
        assert!(!target.exists(), "ATTACH must not create external files");
        assert!(mgr.close(&handle));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
