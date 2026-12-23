use std::path::PathBuf;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use clickgo_native_core::error::{NativeError, NativeResult};
use clickgo_native_core::fs::{self, HashAlgorithm};
use clickgo_native_core::session::{AuthGuard, HandleKind};
use clickgo_native_core::watch::WatchOptions;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::window::HostHandle;

use super::{HandlePayload, default_true, parse_payload, run_off_tokio};

fn default_hash_algo() -> HashAlgorithm {
    HashAlgorithm::Blake3
}

fn default_db_name() -> String {
    "default".into()
}

#[derive(Deserialize)]
struct KeyPayload {
    key: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SqlPayload {
    handle_id: String,
    sql: String,
    #[serde(default)]
    params: Vec<Value>,
}

/// Shared file-operation dispatcher used by both unrestricted local disk (`fs.*`)
/// and per-app sandboxed private files (`appdata.*`).
async fn dispatch_file_op(
    host: &HostHandle,
    auth: &AuthGuard,
    sandboxed: bool,
    action: &str,
    payload: Value,
) -> NativeResult<Value> {
    if sandboxed {
        auth.check("storage.app")?;
    }
    let resolve = |raw: &str, fs_action: &str, allow_root: bool| -> NativeResult<PathBuf> {
        if sandboxed {
            fs::resolve_appdata_path(&host.services.app_data_dir, &auth.app_id, raw, allow_root)
        } else {
            auth.check_path(fs_action, &PathBuf::from(raw))
        }
    };

    match action {
        "stat" => {
            #[derive(Deserialize)]
            struct P {
                path: String,
            }
            let p: P = parse_payload(payload)?;
            let safe = resolve(&p.path, "fs.read", true)?;
            Ok(serde_json::to_value(fs::stat(safe).await?).unwrap())
        }
        "readText" => {
            #[derive(Deserialize)]
            struct P {
                path: String,
            }
            let p: P = parse_payload(payload)?;
            let safe = resolve(&p.path, "fs.read", false)?;
            Ok(json!(fs::read_text(safe).await?))
        }
        "writeText" => {
            #[derive(Deserialize)]
            #[serde(rename_all = "camelCase")]
            struct P {
                path: String,
                content: String,
                #[serde(default = "default_true")]
                create_parents: bool,
            }
            let p: P = parse_payload(payload)?;
            let safe = resolve(&p.path, "fs.write", false)?;
            fs::write_text(safe, p.content, p.create_parents).await?;
            Ok(json!(true))
        }
        "readBase64" => {
            #[derive(Deserialize)]
            struct P {
                path: String,
            }
            let p: P = parse_payload(payload)?;
            let safe = resolve(&p.path, "fs.read", false)?;
            let bytes = fs::read_bytes(safe).await?;
            Ok(json!(BASE64.encode(bytes)))
        }
        "writeBase64" => {
            #[derive(Deserialize)]
            #[serde(rename_all = "camelCase")]
            struct P {
                path: String,
                data_base64: String,
                #[serde(default = "default_true")]
                create_parents: bool,
            }
            let p: P = parse_payload(payload)?;
            let safe = resolve(&p.path, "fs.write", false)?;
            let bytes = BASE64
                .decode(&p.data_base64)
                .map_err(|e| NativeError::InvalidParam(format!("invalid base64: {e}")))?;
            fs::write_bytes(safe, bytes, p.create_parents).await?;
            Ok(json!(true))
        }
        "listDir" => {
            #[derive(Deserialize)]
            struct P {
                path: String,
            }
            let p: P = parse_payload(payload)?;
            let safe = resolve(&p.path, "fs.read", true)?;
            Ok(serde_json::to_value(fs::list_dir(safe).await?).unwrap())
        }
        "mkdir" => {
            #[derive(Deserialize)]
            struct P {
                path: String,
                #[serde(default = "default_true")]
                recursive: bool,
            }
            let p: P = parse_payload(payload)?;
            let safe = resolve(&p.path, "fs.write", false)?;
            fs::mkdir(safe, p.recursive).await?;
            Ok(json!(true))
        }
        "remove" => {
            #[derive(Deserialize)]
            struct P {
                path: String,
                #[serde(default)]
                recursive: bool,
            }
            let p: P = parse_payload(payload)?;
            let safe = resolve(&p.path, "fs.remove", false)?;
            fs::remove(safe, p.recursive).await?;
            Ok(json!(true))
        }
        "rename" => {
            #[derive(Deserialize)]
            struct P {
                from: String,
                to: String,
            }
            let p: P = parse_payload(payload)?;
            let safe_from = resolve(&p.from, "fs.remove", false)?;
            let safe_to = resolve(&p.to, "fs.write", false)?;
            fs::rename(safe_from, safe_to).await?;
            Ok(json!(true))
        }
        "copyFile" => {
            #[derive(Deserialize)]
            struct P {
                from: String,
                to: String,
            }
            let p: P = parse_payload(payload)?;
            let safe_from = resolve(&p.from, "fs.read", false)?;
            let safe_to = resolve(&p.to, "fs.write", false)?;
            fs::copy_file(safe_from, safe_to).await?;
            Ok(json!(true))
        }
        _ => {
            let prefix = if sandboxed { "appdata" } else { "fs" };
            Err(NativeError::NotFound(format!("unknown command `{prefix}.{action}`")))
        }
    }
}

/// Dispatch `fs.*`, `appdata.*`, `storage.*`, `secret.*`, and `db.*` commands.
pub(super) async fn dispatch(
    host: &HostHandle,
    auth: &AuthGuard,
    token: &str,
    cmd: &str,
    payload: Value,
) -> NativeResult<Value> {
    if let Some(action) = cmd.strip_prefix("appdata.") {
        return dispatch_file_op(host, auth, true, action, payload).await;
    }

    match cmd {
        // ================
        // fs.* (extra disk-only commands)
        // ================
        "fs.readChunk" => {
            #[derive(Deserialize)]
            struct P {
                path: PathBuf,
                offset: u64,
                length: usize,
            }
            let p: P = parse_payload(payload)?;
            let safe = auth.check_path("fs.read", &p.path)?;
            Ok(serde_json::to_value(fs::read_chunk(safe, p.offset, p.length).await?).unwrap())
        }
        "fs.hash" => {
            #[derive(Deserialize)]
            struct P {
                path: PathBuf,
                #[serde(default = "default_hash_algo")]
                algorithm: HashAlgorithm,
            }
            let p: P = parse_payload(payload)?;
            let safe = auth.check_path("fs.hash", &p.path)?;
            Ok(json!(fs::hash_file(safe, p.algorithm).await?))
        }
        "fs.watch" => {
            let mut opts: WatchOptions = parse_payload(payload)?;
            opts.path = auth.check_path("fs.watch", &opts.path)?;
            let host_cb = host.clone();
            let task_id = auth.task_id.clone();
            let handle_id = host.services.watch.watch(opts, move |ev| {
                host_cb.emit_to_task(&task_id, "fs.watch.event", &serde_json::to_value(ev).unwrap());
            })?;
            host.services
                .sessions
                .track_handle(token, HandleKind::Watch, handle_id.clone());
            Ok(json!({ "handleId": handle_id }))
        }
        "fs.unwatch" => {
            let p: HandlePayload = parse_payload(payload)?;
            host.services
                .sessions
                .assert_owns_handle(token, HandleKind::Watch, &p.handle_id)?;
            host.services
                .sessions
                .untrack_handle(token, HandleKind::Watch, &p.handle_id);
            Ok(json!(host.services.watch.unwatch(&p.handle_id)))
        }
        _ if cmd.starts_with("fs.") => {
            let action = &cmd["fs.".len()..];
            dispatch_file_op(host, auth, false, action, payload).await
        }

        // ================
        // storage.* & secret.* (auto-isolated by appId)
        // ================
        "storage.get" => {
            auth.check("storage.app")?;
            let p: KeyPayload = parse_payload(payload)?;
            let val = host.services.storage.get(Some(&auth.app_id), &p.key)?;
            Ok(json!({ "exists": val.is_some(), "value": val }))
        }
        "storage.set" => {
            auth.check("storage.app")?;
            #[derive(Deserialize)]
            struct P {
                key: String,
                value: Value,
            }
            let p: P = parse_payload(payload)?;
            host.services
                .storage
                .set(Some(&auth.app_id), &p.key, p.value)?;
            Ok(json!(true))
        }
        "storage.remove" => {
            auth.check("storage.app")?;
            let p: KeyPayload = parse_payload(payload)?;
            Ok(json!(
                host.services.storage.remove(Some(&auth.app_id), &p.key)?
            ))
        }
        "storage.keys" => {
            auth.check("storage.app")?;
            Ok(json!(host.services.storage.keys(Some(&auth.app_id))?))
        }
        "secret.isAvailable" => {
            let secret = host.services.secret.clone();
            let available = run_off_tokio(move || secret.is_available()).await?;
            Ok(json!(available))
        }
        "secret.get" => {
            auth.check("secret.app")?;
            let p: KeyPayload = parse_payload(payload)?;
            let secret = host.services.secret.clone();
            let app_id = auth.app_id.clone();
            let val = run_off_tokio(move || secret.get(Some(&app_id), &p.key)).await??;
            Ok(json!(val))
        }
        "secret.set" => {
            auth.check("secret.app")?;
            #[derive(Deserialize)]
            struct P {
                key: String,
                value: String,
            }
            let p: P = parse_payload(payload)?;
            let secret = host.services.secret.clone();
            let app_id = auth.app_id.clone();
            run_off_tokio(move || secret.set(Some(&app_id), &p.key, &p.value)).await??;
            Ok(json!(true))
        }
        "secret.remove" => {
            auth.check("secret.app")?;
            let p: KeyPayload = parse_payload(payload)?;
            let secret = host.services.secret.clone();
            let app_id = auth.app_id.clone();
            let removed = run_off_tokio(move || secret.remove(Some(&app_id), &p.key)).await??;
            Ok(json!(removed))
        }

        // ================
        // db.* (SQLite)
        // ================
        "db.openApp" => {
            auth.check("db.app")?;
            #[derive(Deserialize)]
            struct P {
                #[serde(default = "default_db_name")]
                name: String,
            }
            let p: P = parse_payload(payload)?;
            let handle_id = host.services.db.open_app_db(&auth.app_id, &p.name)?;
            host.services
                .sessions
                .track_handle(token, HandleKind::Db, handle_id.clone());
            Ok(json!({ "handleId": handle_id }))
        }
        "db.openFile" => {
            #[derive(Deserialize)]
            struct P {
                path: PathBuf,
            }
            let p: P = parse_payload(payload)?;
            let safe = auth.check_path("db.open", &p.path)?;
            let handle_id = host.services.db.open_path(&safe)?;
            host.services
                .sessions
                .track_handle(token, HandleKind::Db, handle_id.clone());
            Ok(json!({ "handleId": handle_id }))
        }
        "db.execute" => {
            let p: SqlPayload = parse_payload(payload)?;
            host.services
                .sessions
                .assert_owns_handle(token, HandleKind::Db, &p.handle_id)?;
            let res = host
                .services
                .db
                .execute(&p.handle_id, p.sql, p.params)
                .await?;
            Ok(serde_json::to_value(res).unwrap())
        }
        "db.query" => {
            let p: SqlPayload = parse_payload(payload)?;
            host.services
                .sessions
                .assert_owns_handle(token, HandleKind::Db, &p.handle_id)?;
            let res = host
                .services
                .db
                .query(&p.handle_id, p.sql, p.params)
                .await?;
            Ok(serde_json::to_value(res).unwrap())
        }
        "db.close" => {
            let p: HandlePayload = parse_payload(payload)?;
            host.services
                .sessions
                .assert_owns_handle(token, HandleKind::Db, &p.handle_id)?;
            host.services
                .sessions
                .untrack_handle(token, HandleKind::Db, &p.handle_id);
            Ok(json!(host.services.db.close(&p.handle_id)))
        }
        _ => Err(NativeError::NotFound(format!("unknown command `{cmd}`"))),
    }
}
