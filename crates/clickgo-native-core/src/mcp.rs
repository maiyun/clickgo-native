use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::routing::post;
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::oneshot;
use uuid::Uuid;

use crate::error::{NativeError, NativeResult};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpInfo {
    pub transport: &'static str,
    pub url: String,
    pub token: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpToolSpec {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
}

pub type McpToolExecutor = Arc<
    dyn Fn(String, Value) -> Pin<Box<dyn Future<Output = NativeResult<Value>> + Send>>
        + Send
        + Sync,
>;

struct RunningMcp {
    info: McpInfo,
    shutdown: Option<oneshot::Sender<()>>,
}

/// Loopback-only Streamable HTTP MCP server backed by Rust `axum`.
/// Runs even when no GUI window is open, enabling headless CLI/AI agent control.
#[derive(Clone, Default)]
pub struct McpServerManager {
    running: Arc<Mutex<Option<RunningMcp>>>,
    tools: Arc<Mutex<Vec<McpToolSpec>>>,
}

#[derive(Clone)]
struct McpState {
    token: String,
    software_name: String,
    software_version: String,
    tools: Arc<Mutex<Vec<McpToolSpec>>>,
    executor: McpToolExecutor,
}

impl McpServerManager {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register_tool(&self, spec: McpToolSpec) {
        let mut guard = self.tools.lock().unwrap();
        guard.retain(|t| t.name != spec.name);
        guard.push(spec);
    }

    pub fn info(&self) -> Option<McpInfo> {
        self.running.lock().unwrap().as_ref().map(|r| r.info.clone())
    }

    pub async fn start(
        &self,
        software_name: String,
        software_version: String,
        executor: McpToolExecutor,
    ) -> NativeResult<McpInfo> {
        if let Some(existing) = self.info() {
            return Ok(existing);
        }

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(|e| NativeError::Network(format!("failed to bind MCP loopback: {e}")))?;
        let addr = listener
            .local_addr()
            .map_err(|e| NativeError::Network(e.to_string()))?;
        let token = format!("mcp_{}", Uuid::new_v4().simple());
        let info = McpInfo {
            transport: "streamable-http",
            url: format!("http://{addr}/mcp"),
            token: token.clone(),
        };

        let state = McpState {
            token,
            software_name,
            software_version,
            tools: Arc::clone(&self.tools),
            executor,
        };

        let app = Router::new()
            .route("/mcp", post(handle_mcp_rpc))
            .with_state(state);

        let (tx, rx) = oneshot::channel::<()>();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app)
                .with_graceful_shutdown(async move {
                    let _ = rx.await;
                })
                .await;
        });

        *self.running.lock().unwrap() = Some(RunningMcp {
            info: info.clone(),
            shutdown: Some(tx),
        });
        Ok(info)
    }

    pub fn stop(&self) {
        if let Some(mut running) = self.running.lock().unwrap().take()
            && let Some(tx) = running.shutdown.take()
        {
            let _ = tx.send(());
        }
    }
}

async fn handle_mcp_rpc(
    State(state): State<McpState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> (StatusCode, Json<Value>) {
    // Reject DNS-rebinding Host headers and cross-origin browser requests.
    if let Some(host) = headers.get("host").and_then(|v| v.to_str().ok())
        && !is_loopback_host(host)
    {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({ "error": "forbidden host" })),
        );
    }
    if let Some(origin) = headers.get("origin").and_then(|v| v.to_str().ok())
        && !is_loopback_origin(origin)
    {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({ "error": "forbidden origin" })),
        );
    }

    let expected = format!("Bearer {}", state.token);
    let authorized = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| constant_time_eq(v.as_bytes(), expected.as_bytes()));

    if !authorized {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": "unauthorized" })),
        );
    }

    let id = body.get("id").cloned().unwrap_or(Value::Null);
    let method = body
        .get("method")
        .and_then(|v| v.as_str())
        .unwrap_or_default();

    let result = match method {
        "initialize" => Ok(json!({
            "protocolVersion": "2025-03-26",
            "capabilities": { "tools": {} },
            "serverInfo": {
                "name": state.software_name,
                "version": state.software_version
            }
        })),
        "notifications/initialized" | "ping" => Ok(json!({})),
        "tools/list" => {
            let tools = state.tools.lock().unwrap().clone();
            Ok(json!({ "tools": tools }))
        }
        "tools/call" => {
            let params = body.get("params").cloned().unwrap_or(Value::Null);
            let tool_name = params
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string();
            let args = params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            (state.executor)(tool_name, args).await.map(|data| {
                json!({
                    "content": [{
                        "type": "text",
                        "text": serde_json::to_string_pretty(&data).unwrap_or_default()
                    }]
                })
            })
        }
        _ => Err(NativeError::NotFound(format!("unknown MCP method `{method}`"))),
    };

    match result {
        Ok(res) => (
            StatusCode::OK,
            Json(json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": res
            })),
        ),
        Err(err) => (
            StatusCode::OK,
            Json(json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": {
                    "code": -32000,
                    "message": err.to_string(),
                    "data": err.to_payload()
                }
            })),
        ),
    }
}

fn is_loopback_host(host: &str) -> bool {
    let trimmed = host.trim();
    if let Some(rest) = trimmed.strip_prefix("[::1]") {
        return rest.is_empty() || rest.starts_with(':');
    }
    let name = trimmed.split(':').next().unwrap_or_default();
    matches!(name, "127.0.0.1" | "localhost")
}

fn is_loopback_origin(origin: &str) -> bool {
    url::Url::parse(origin)
        .ok()
        .is_some_and(|u| matches!(u.host_str(), Some("127.0.0.1" | "localhost" | "::1" | "[::1]")))
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}
