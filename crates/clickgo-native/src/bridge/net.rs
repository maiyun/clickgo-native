use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use clickgo_native_core::error::{NativeError, NativeResult};
use clickgo_native_core::net::http::{HttpRequestOptions, UrlValidator};
use clickgo_native_core::session::{AuthGuard, HandleKind};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::window::HostHandle;

use super::{HandlePayload, parse_payload};

fn default_put() -> String {
    "PUT".into()
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SendDataPayload {
    handle_id: String,
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    data_base64: Option<String>,
}

/// Dispatch `net.*` commands (HTTP, file transfer, WebSocket, TCP).
pub(super) async fn dispatch(
    host: &HostHandle,
    auth: &AuthGuard,
    token: &str,
    cmd: &str,
    payload: Value,
) -> NativeResult<Value> {
    match cmd {
        "net.http.request" => {
            let opts: HttpRequestOptions = parse_payload(payload)?;
            auth.check_url("net.http.request", &opts.url)?;
            let auth_hop = auth.clone();
            let validator: UrlValidator = Arc::new(move |url| {
                auth_hop
                    .check_url("net.http.request", url.as_str())
                    .map(|_| ())
            });
            let res = host
                .services
                .http
                .request_checked(opts, Some(validator))
                .await?;
            Ok(serde_json::to_value(res).unwrap())
        }
        "net.http.download" => {
            #[derive(Deserialize)]
            struct P {
                url: String,
                dest: PathBuf,
                #[serde(default)]
                headers: HashMap<String, String>,
            }
            let p: P = parse_payload(payload)?;
            auth.check_url("net.http.transfer", &p.url)?;
            let safe_dest = auth.check_path("fs.write", &p.dest)?;
            let auth_hop = auth.clone();
            let validator: UrlValidator = Arc::new(move |url| {
                auth_hop
                    .check_url("net.http.transfer", url.as_str())
                    .map(|_| ())
            });
            let host_cb = host.clone();
            let task_id = auth.task_id.clone();
            let res = host
                .services
                .http
                .download_file_checked(p.url, safe_dest, p.headers, Some(validator), move |prog| {
                    host_cb.emit_to_task(
                        &task_id,
                        "net.http.progress",
                        &serde_json::to_value(prog).unwrap(),
                    );
                })
                .await?;
            Ok(serde_json::to_value(res).unwrap())
        }
        "net.http.upload" => {
            #[derive(Deserialize)]
            struct P {
                url: String,
                #[serde(default = "default_put")]
                method: String,
                source: PathBuf,
                #[serde(default)]
                headers: HashMap<String, String>,
            }
            let p: P = parse_payload(payload)?;
            auth.check_url("net.http.transfer", &p.url)?;
            let safe_src = auth.check_path("fs.read", &p.source)?;
            let host_cb = host.clone();
            let task_id = auth.task_id.clone();
            let res = host
                .services
                .http
                .upload_file(p.url, p.method, safe_src, p.headers, move |prog| {
                    host_cb.emit_to_task(
                        &task_id,
                        "net.http.progress",
                        &serde_json::to_value(prog).unwrap(),
                    );
                })
                .await?;
            Ok(serde_json::to_value(res).unwrap())
        }
        "net.ws.connect" => {
            #[derive(Deserialize)]
            struct P {
                url: String,
                #[serde(default)]
                headers: HashMap<String, String>,
            }
            let p: P = parse_payload(payload)?;
            let parsed_ws = auth.check_url("net.ws", &p.url)?;
            if !matches!(parsed_ws.scheme(), "ws" | "wss") {
                return Err(NativeError::ScopeDenied {
                    action: "net.ws".into(),
                    target: parsed_ws.to_string(),
                });
            }
            let host_cb = host.clone();
            let task_id = auth.task_id.clone();
            let handle_id = host
                .services
                .ws
                .connect(p.url, p.headers, move |ev| {
                    host_cb.emit_to_task(&task_id, "net.ws.event", &serde_json::to_value(ev).unwrap());
                })
                .await?;
            host.services
                .sessions
                .track_handle(token, HandleKind::Ws, handle_id.clone());
            Ok(json!({ "handleId": handle_id }))
        }
        "net.ws.send" => {
            let p: SendDataPayload = parse_payload(payload)?;
            host.services
                .sessions
                .assert_owns_handle(token, HandleKind::Ws, &p.handle_id)?;
            if let Some(b64) = p.data_base64 {
                let bytes = BASE64
                    .decode(b64)
                    .map_err(|e| NativeError::InvalidParam(e.to_string()))?;
                host.services.ws.send_binary(&p.handle_id, bytes)?;
            } else if let Some(txt) = p.text {
                host.services.ws.send_text(&p.handle_id, txt)?;
            } else {
                return Err(NativeError::InvalidParam(
                    "either `text` or `dataBase64` is required".into(),
                ));
            }
            Ok(json!(true))
        }
        "net.ws.close" => {
            let p: HandlePayload = parse_payload(payload)?;
            host.services
                .sessions
                .assert_owns_handle(token, HandleKind::Ws, &p.handle_id)?;
            host.services
                .sessions
                .untrack_handle(token, HandleKind::Ws, &p.handle_id);
            Ok(json!(host.services.ws.close(&p.handle_id)))
        }
        "net.tcp.connect" => {
            #[derive(Deserialize)]
            struct P {
                addr: String,
            }
            let p: P = parse_payload(payload)?;
            auth.check_host("net.tcp.connect", &p.addr)?;
            let host_cb = host.clone();
            let task_id = auth.task_id.clone();
            let handle_id = host
                .services
                .tcp
                .connect(p.addr, move |ev| {
                    host_cb.emit_to_task(&task_id, "net.tcp.event", &serde_json::to_value(ev).unwrap());
                })
                .await?;
            host.services
                .sessions
                .track_handle(token, HandleKind::TcpClient, handle_id.clone());
            Ok(json!({ "handleId": handle_id }))
        }
        "net.tcp.listen" => {
            #[derive(Deserialize)]
            struct P {
                addr: String,
            }
            let p: P = parse_payload(payload)?;
            auth.check_host("net.tcp.listen", &p.addr)?;
            let host_cb = host.clone();
            let task_id = auth.task_id.clone();
            let owner_token = token.to_string();
            let info = host
                .services
                .tcp
                .listen(p.addr, move |ev| {
                    if let Some(child_id) = &ev.child_handle_id {
                        host_cb.services.sessions.track_handle(
                            &owner_token,
                            HandleKind::TcpClient,
                            child_id.clone(),
                        );
                    }
                    host_cb.emit_to_task(&task_id, "net.tcp.event", &serde_json::to_value(ev).unwrap());
                })
                .await?;
            host.services.sessions.track_handle(
                token,
                HandleKind::TcpListener,
                info.handle_id.clone(),
            );
            Ok(serde_json::to_value(info).unwrap())
        }
        "net.tcp.write" => {
            let p: SendDataPayload = parse_payload(payload)?;
            host.services.sessions.assert_owns_handle(
                token,
                HandleKind::TcpClient,
                &p.handle_id,
            )?;
            let data = if let Some(b64) = p.data_base64 {
                BASE64
                    .decode(b64)
                    .map_err(|e| NativeError::InvalidParam(e.to_string()))?
            } else if let Some(txt) = p.text {
                txt.into_bytes()
            } else {
                return Err(NativeError::InvalidParam(
                    "either `text` or `dataBase64` is required".into(),
                ));
            };
            host.services.tcp.write(&p.handle_id, data)?;
            Ok(json!(true))
        }
        "net.tcp.close" => {
            let p: HandlePayload = parse_payload(payload)?;
            let is_client = host
                .services
                .sessions
                .assert_owns_handle(token, HandleKind::TcpClient, &p.handle_id)
                .is_ok();
            let is_listener = !is_client
                && host
                    .services
                    .sessions
                    .assert_owns_handle(token, HandleKind::TcpListener, &p.handle_id)
                    .is_ok();
            if !is_client && !is_listener {
                return Err(NativeError::PermissionDenied(format!(
                    "handle `{}` is not owned by session `{}`",
                    p.handle_id, auth.task_id
                )));
            }
            host.services
                .sessions
                .untrack_handle(token, HandleKind::TcpClient, &p.handle_id);
            host.services
                .sessions
                .untrack_handle(token, HandleKind::TcpListener, &p.handle_id);
            let closed = host.services.tcp.close_client(&p.handle_id)
                || host.services.tcp.close_listener(&p.handle_id);
            Ok(json!(closed))
        }
        _ => Err(NativeError::NotFound(format!("unknown command `{cmd}`"))),
    }
}
