mod host;
mod net;
mod storage;
mod system;
mod update;

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use clickgo_native_core::error::{ErrorPayload, NativeError, NativeResult};
use clickgo_native_core::session::AuthGuard;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::window::HostHandle;

/// Request envelope sent from `window.__CLICKGO_HOST__.invoke(...)`.
#[derive(Debug, Deserialize)]
pub struct BridgeRequest {
    pub token: String,
    pub command: String,
    #[serde(default)]
    pub payload: Value,
}

/// Response envelope returned to `window.__CLICKGO_HOST__`.
#[derive(Debug, Serialize)]
pub struct BridgeResponse {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<ErrorPayload>,
}

impl BridgeResponse {
    pub fn ok(data: Value) -> Self {
        Self {
            ok: true,
            data: Some(data),
            error: None,
        }
    }

    pub fn err(err: NativeError) -> Self {
        Self {
            ok: false,
            data: None,
            error: Some(err.to_payload()),
        }
    }
}

/// Context passed to custom developer Rust command handlers.
#[derive(Clone)]
pub struct CommandContext {
    pub host: HostHandle,
    pub session_token: String,
    auth: AuthGuard,
}

impl CommandContext {
    pub fn auth(&self) -> &AuthGuard {
        &self.auth
    }

    pub fn app_id(&self) -> &str {
        &self.auth.app_id
    }

    pub fn task_id(&self) -> &str {
        &self.auth.task_id
    }

    pub fn emit(&self, event_name: &str, payload: &Value) {
        self.host.emit_event(event_name, payload);
    }
}

#[derive(Clone)]
pub enum CommandAuthMode {
    Public,
    BootOnly,
    Permissions(Vec<String>),
}

pub type CustomCommandHandler = Arc<
    dyn Fn(CommandContext, Value) -> Pin<Box<dyn Future<Output = NativeResult<Value>> + Send>>
        + Send
        + Sync,
>;

#[derive(Clone)]
pub struct RegisteredCommand {
    pub auth_mode: CommandAuthMode,
    pub handler: CustomCommandHandler,
}

/// Direct Rust entrypoint invoked by the authenticated loopback bridge endpoint.
pub async fn invoke_bridge(
    host: &HostHandle,
    custom_commands: &HashMap<String, RegisteredCommand>,
    request: BridgeRequest,
) -> BridgeResponse {
    match dispatch(host, custom_commands, request).await {
        Ok(data) => BridgeResponse::ok(data),
        Err(err) => BridgeResponse::err(err),
    }
}

async fn dispatch(
    host: &HostHandle,
    custom_commands: &HashMap<String, RegisteredCommand>,
    req: BridgeRequest,
) -> NativeResult<Value> {
    let auth = host.services.sessions.authenticate(&req.token)?;

    // Check custom developer Rust commands first (`ext.*`).
    if let Some(custom) = custom_commands.get(&req.command) {
        match &custom.auth_mode {
            CommandAuthMode::Public => {}
            CommandAuthMode::BootOnly => auth.require_boot()?,
            CommandAuthMode::Permissions(perms) => {
                for p in perms {
                    auth.check(p)?;
                }
            }
        }
        let ctx = CommandContext {
            host: host.clone(),
            session_token: req.token,
            auth,
        };
        return (custom.handler)(ctx, req.payload).await;
    }

    let cmd = req.command.as_str();
    if cmd.starts_with("host.")
        || cmd.starts_with("window.")
        || cmd.starts_with("tray.")
        || cmd.starts_with("mcp.")
    {
        return host::dispatch(host, &auth, &req.token, cmd, req.payload).await;
    }
    if cmd.starts_with("system.") {
        return system::dispatch(host, &auth, &req.token, cmd, req.payload).await;
    }
    if cmd.starts_with("fs.")
        || cmd.starts_with("appdata.")
        || cmd.starts_with("storage.")
        || cmd.starts_with("secret.")
        || cmd.starts_with("db.")
    {
        return storage::dispatch(host, &auth, &req.token, cmd, req.payload).await;
    }
    if cmd.starts_with("net.") {
        return net::dispatch(host, &auth, &req.token, cmd, req.payload).await;
    }
    if cmd.starts_with("update.") {
        return update::dispatch(host, &auth, cmd).await;
    }
    Err(NativeError::NotFound(format!("unknown command `{cmd}`")))
}

pub(super) fn parse_payload<T: for<'de> Deserialize<'de>>(value: Value) -> NativeResult<T> {
    serde_json::from_value(value).map_err(|e| NativeError::InvalidParam(e.to_string()))
}

pub(super) fn default_true() -> bool {
    true
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct HandlePayload {
    pub(super) handle_id: String,
}

/// Run a blocking OS call on a dedicated thread outside Tokio's runtime context so
/// synchronous subprocesses and `keyring`'s Linux `async-secret-service` backend never block
/// or deadlock Tokio worker threads.
pub(super) async fn run_off_tokio<F, T>(f: F) -> NativeResult<T>
where
    F: FnOnce() -> T + Send + 'static,
    T: Send + 'static,
{
    let (tx, rx) = tokio::sync::oneshot::channel();
    std::thread::spawn(move || {
        let _ = tx.send(f());
    });
    rx.await
        .map_err(|_| NativeError::Internal("background worker thread terminated unexpectedly".into()))
}
