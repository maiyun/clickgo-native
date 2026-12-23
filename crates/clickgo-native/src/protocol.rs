use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, OnceLock};

use axum::Router;
use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::Response as AxumResponse;
use axum::routing::{get, post};
use axum::Json;
use clickgo_native_core::error::{NativeError, NativeResult};
use clickgo_native_core::manifest::Manifest;
use clickgo_native_core::update::resolve_active_hot_cga;
use serde::Deserialize;
use serde_json::json;
use tauri_plugin_clipboard_manager::ClipboardExt;

use crate::bridge::{BridgeRequest, BridgeResponse, RegisteredCommand, invoke_bridge};
use crate::window::HostHandle;

const DEFAULT_ICON_PNG: &[u8] = include_bytes!("../assets/icon.png");

/// Virtual mount mapping a URL prefix to either a local directory or a single local file.
#[derive(Debug, Clone)]
pub struct ProtocolMount {
    pub prefix: String,
    pub root: PathBuf,
}

type BridgeTarget = Arc<OnceLock<(HostHandle, Arc<HashMap<String, RegisteredCommand>>)>>;

#[derive(Clone)]
pub struct LocalServerHandle {
    pub origin: String,
    pub asset_prefix: String,
    pub bridge_secret: String,
    bridge_target: BridgeTarget,
}

impl LocalServerHandle {
    pub fn bind_bridge(
        &self,
        host: HostHandle,
        custom_commands: Arc<HashMap<String, RegisteredCommand>>,
    ) {
        let _ = self.bridge_target.set((host, custom_commands));
    }
}

#[derive(Clone)]
struct AssetServerState {
    web_root: PathBuf,
    app_data_dir: PathBuf,
    mounts: Arc<Vec<ProtocolMount>>,
    manifest: Manifest,
    origin: String,
    asset_prefix: String,
    bridge_secret: String,
    bridge_target: BridgeTarget,
}

/// Start a loopback-only (`127.0.0.1:0`) HTTP server providing read-only application assets
/// behind a per-process random path prefix, the host-managed splash/boot entry page, and the
/// authenticated `/__cg_host/invoke` bridge.
pub fn start_local_asset_server(
    web_root: PathBuf,
    app_data_dir: PathBuf,
    mounts: Vec<ProtocolMount>,
    manifest: Manifest,
) -> NativeResult<LocalServerHandle> {
    let std_listener = std::net::TcpListener::bind("127.0.0.1:0")
        .map_err(|e| NativeError::Network(format!("failed to bind local asset server: {e}")))?;
    std_listener
        .set_nonblocking(true)
        .map_err(|e| NativeError::Network(e.to_string()))?;
    let addr = std_listener
        .local_addr()
        .map_err(|e| NativeError::Network(e.to_string()))?;

    let asset_prefix = format!("s_{}", uuid::Uuid::new_v4().simple());
    let bridge_secret = format!(
        "sec_{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    );
    let bridge_target = Arc::new(OnceLock::new());

    let origin = format!("http://{addr}");
    let state = AssetServerState {
        web_root,
        app_data_dir,
        mounts: Arc::new(mounts),
        manifest,
        origin: origin.clone(),
        asset_prefix: asset_prefix.clone(),
        bridge_secret: bridge_secret.clone(),
        bridge_target: Arc::clone(&bridge_target),
    };

    let router = Router::new()
        .route("/__cg_host/invoke", post(handle_bridge_http))
        .route("/__cg_host/clipboard/read", post(handle_clipboard_read_http))
        .route("/__cg_host/clipboard/write", post(handle_clipboard_write_http))
        .route("/__cg_host/splash/drag", post(handle_splash_drag_http))
        .route("/__cg_host/splash/close", post(handle_splash_close_http))
        .fallback(get(serve_asset_http))
        .with_state(state);

    tauri::async_runtime::spawn(async move {
        if let Ok(listener) = tokio::net::TcpListener::from_std(std_listener) {
            let _ = axum::serve(listener, router).await;
        }
    });

    Ok(LocalServerHandle {
        origin,
        asset_prefix,
        bridge_secret,
        bridge_target,
    })
}

fn verify_bridge_headers(
    state: &AssetServerState,
    headers: &HeaderMap,
) -> Result<(), (StatusCode, Json<BridgeResponse>)> {
    if let Some(host) = headers.get(header::HOST).and_then(|v| v.to_str().ok())
        && !is_loopback_host(host)
    {
        return Err((
            StatusCode::FORBIDDEN,
            Json(BridgeResponse::err(NativeError::InvalidSession)),
        ));
    }
    if let Some(origin) = headers.get(header::ORIGIN).and_then(|v| v.to_str().ok())
        && origin != state.origin
    {
        return Err((
            StatusCode::FORBIDDEN,
            Json(BridgeResponse::err(NativeError::InvalidSession)),
        ));
    }

    let valid_secret = headers
        .get("x-cg-host-secret")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| constant_time_eq(v.as_bytes(), state.bridge_secret.as_bytes()));
    if !valid_secret {
        return Err((
            StatusCode::FORBIDDEN,
            Json(BridgeResponse::err(NativeError::InvalidSession)),
        ));
    }
    Ok(())
}

async fn handle_bridge_http(
    State(state): State<AssetServerState>,
    headers: HeaderMap,
    Json(request): Json<BridgeRequest>,
) -> (StatusCode, Json<BridgeResponse>) {
    if let Err(resp) = verify_bridge_headers(&state, &headers) {
        return resp;
    }

    let Some((host, custom_commands)) = state.bridge_target.get() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(BridgeResponse::err(NativeError::Internal(
                "host bridge not ready".into(),
            ))),
        );
    };

    let resp = invoke_bridge(host, custom_commands, request).await;
    (StatusCode::OK, Json(resp))
}

/// Native clipboard read endpoint backing WebView `navigator.clipboard.readText()` so Windows
/// WebView2 and macOS WKWebView never pop up browser origin permission prompts.
/// Enforces the host manifest ceiling (`system.clipboard.read`).
async fn handle_clipboard_read_http(
    State(state): State<AssetServerState>,
    headers: HeaderMap,
) -> (StatusCode, Json<BridgeResponse>) {
    if let Err(resp) = verify_bridge_headers(&state, &headers) {
        return resp;
    }
    let Some((host, _)) = state.bridge_target.get() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(BridgeResponse::err(NativeError::Internal(
                "host bridge not ready".into(),
            ))),
        );
    };
    let boot = host.services.sessions.boot_token();
    let allowed = host
        .services
        .sessions
        .authenticate(&boot)
        .and_then(|auth| auth.check("system.clipboard.read"));
    if let Err(err) = allowed {
        return (StatusCode::FORBIDDEN, Json(BridgeResponse::err(err)));
    }
    // Empty or non-text clipboard returns "" cleanly, matching Web Clipboard readText semantics.
    let text = host.app.clipboard().read_text().unwrap_or_default();
    (StatusCode::OK, Json(BridgeResponse::ok(json!(text))))
}

#[derive(Deserialize)]
struct ClipboardWritePayload {
    text: String,
}

/// Native clipboard write endpoint backing WebView `navigator.clipboard.writeText()`.
/// Enforces the host manifest ceiling (`system.clipboard.write`).
async fn handle_clipboard_write_http(
    State(state): State<AssetServerState>,
    headers: HeaderMap,
    Json(payload): Json<ClipboardWritePayload>,
) -> (StatusCode, Json<BridgeResponse>) {
    if let Err(resp) = verify_bridge_headers(&state, &headers) {
        return resp;
    }
    let Some((host, _)) = state.bridge_target.get() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(BridgeResponse::err(NativeError::Internal(
                "host bridge not ready".into(),
            ))),
        );
    };
    let boot = host.services.sessions.boot_token();
    let allowed = host
        .services
        .sessions
        .authenticate(&boot)
        .and_then(|auth| auth.check("system.clipboard.write"));
    if let Err(err) = allowed {
        return (StatusCode::FORBIDDEN, Json(BridgeResponse::err(err)));
    }
    match host.app.clipboard().write_text(payload.text) {
        Ok(()) => (StatusCode::OK, Json(BridgeResponse::ok(json!(true)))),
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(BridgeResponse::err(NativeError::Internal(err.to_string()))),
        ),
    }
}

/// Host-owned splash drag endpoint that works immediately before ClickGo finishes loading.
/// Automatically deactivated once the main Form enters (`form_ready == true`).
async fn handle_splash_drag_http(
    State(state): State<AssetServerState>,
    headers: HeaderMap,
) -> (StatusCode, Json<BridgeResponse>) {
    if let Err(resp) = verify_bridge_headers(&state, &headers) {
        return resp;
    }
    let Some((host, _)) = state.bridge_target.get() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(BridgeResponse::err(NativeError::Internal(
                "host bridge not ready".into(),
            ))),
        );
    };
    if host.form_ready.load(std::sync::atomic::Ordering::SeqCst) {
        return (
            StatusCode::FORBIDDEN,
            Json(BridgeResponse::err(NativeError::PermissionDenied(
                "splash inactive".into(),
            ))),
        );
    }
    match host.start_window_dragging() {
        Ok(()) => (StatusCode::OK, Json(BridgeResponse::ok(json!(true)))),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, Json(BridgeResponse::err(err))),
    }
}

/// Host-owned splash close endpoint that works even if remote ClickGo CDN fails or hangs.
/// Automatically deactivated once the main Form enters (`form_ready == true`).
async fn handle_splash_close_http(
    State(state): State<AssetServerState>,
    headers: HeaderMap,
) -> (StatusCode, Json<BridgeResponse>) {
    if let Err(resp) = verify_bridge_headers(&state, &headers) {
        return resp;
    }
    let Some((host, _)) = state.bridge_target.get() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(BridgeResponse::err(NativeError::Internal(
                "host bridge not ready".into(),
            ))),
        );
    };
    if host.form_ready.load(std::sync::atomic::Ordering::SeqCst) {
        return (
            StatusCode::FORBIDDEN,
            Json(BridgeResponse::err(NativeError::PermissionDenied(
                "splash inactive".into(),
            ))),
        );
    }
    match host.close_window() {
        Ok(()) => (StatusCode::OK, Json(BridgeResponse::ok(json!(true)))),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, Json(BridgeResponse::err(err))),
    }
}

async fn serve_asset_http(
    State(state): State<AssetServerState>,
    req: Request,
) -> AxumResponse {
    if let Some(host) = req.headers().get(header::HOST).and_then(|v| v.to_str().ok())
        && !is_loopback_host(host)
    {
        return status_response(StatusCode::FORBIDDEN, "Forbidden");
    }

    let trimmed = req.uri().path().trim_start_matches('/');
    let prefix_slash = format!("{}/", state.asset_prefix);
    let rel = if trimmed == state.asset_prefix {
        ""
    } else if let Some(rest) = trimmed.strip_prefix(&prefix_slash) {
        rest
    } else {
        return status_response(StatusCode::NOT_FOUND, "Not Found");
    };

    // Always serve the host-managed splash and boot page for the entry document.
    if rel.is_empty() || rel.eq_ignore_ascii_case("index.html") {
        let html = render_default_shell_html(&state.web_root, &state.manifest);
        return bytes_response(html.into_bytes(), "text/html; charset=utf-8");
    }

    // Never expose internal host manifest.json (permissions, update endpoints, etc.) over HTTP.
    if is_manifest_path(rel) {
        return status_response(StatusCode::FORBIDDEN, "Forbidden");
    }

    // Host-managed boot script & fallback icon for the built-in splash page.
    if rel == "__cg_default/boot.js" {
        return bytes_response(
            include_bytes!("default_boot.js").to_vec(),
            "application/javascript; charset=utf-8",
        );
    }
    if rel == "__cg_default/icon.png" {
        return bytes_response(DEFAULT_ICON_PNG.to_vec(), "image/png");
    }

    // Serve activated `.cga` hot-update overlay from `<appDataDir>/hot-update/` when strictly
    // newer than the bundled app version (never mutating the read-only install directory).
    let app_rel = state.manifest.app.trim_start_matches('/');
    if rel == app_rel
        && let Some(hot_cga) =
            resolve_active_hot_cga(&state.app_data_dir, &state.manifest.version, app_rel)
        && let Ok(bytes) = tokio::fs::read(&hot_cga).await
    {
        return bytes_response(bytes, "application/octet-stream");
    }

    match read_asset(&state.web_root, &state.mounts, rel).await {
        Ok((bytes, mime)) => bytes_response(bytes, &mime),
        Err(StatusCode::FORBIDDEN) => status_response(StatusCode::FORBIDDEN, "Forbidden"),
        Err(_) => status_response(StatusCode::NOT_FOUND, &format!("Not Found: {rel}")),
    }
}

fn render_default_shell_html(web_root: &Path, manifest: &Manifest) -> String {
    let bg = manifest
        .window
        .background
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.contains(['<', '>', ';', '{', '}']))
        .unwrap_or("oklch(.7 .2 43)");
    let icon_src = manifest
        .window
        .splash_logo
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| manifest.icon.as_deref().map(str::trim).filter(|s| !s.is_empty()))
        .map(|s| format!("./{}", s.trim_start_matches("./").trim_start_matches('/')))
        .or_else(|| {
            if web_root.join("icon.png").is_file() {
                Some("./icon.png".to_string())
            } else {
                None
            }
        })
        .unwrap_or_else(|| "./__cg_default/icon.png".to_string());

    let app_name_html = escape_html(&manifest.name);
    let cdn_json = serde_json::to_string(&manifest.clickgo.cdn).unwrap_or_else(|_| "\"\"".into());
    let url_json = serde_json::to_string(&manifest.clickgo.resolved_module_url())
        .unwrap_or_else(|_| "\"\"".into());
    let app_file_json =
        serde_json::to_string(&manifest.app).unwrap_or_else(|_| "\"app.cga\"".into());
    let app_id_json = serde_json::to_string(&manifest.id).unwrap_or_else(|_| "\"\"".into());

    include_str!("default_shell.html")
        .replace("__CG_APP_NAME_HTML__", &app_name_html)
        .replace("__CG_SPLASH_BG__", bg)
        .replace("__CG_SPLASH_ICON__", &escape_html(&icon_src))
        .replace("__CG_CLICKGO_CDN_JSON__", &cdn_json)
        .replace("__CG_CLICKGO_URL_JSON__", &url_json)
        .replace("__CG_APP_FILE_JSON__", &app_file_json)
        .replace("__CG_APP_ID_JSON__", &app_id_json)
}

fn escape_html(input: &str) -> String {
    input
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

fn bytes_response(bytes: Vec<u8>, mime: &str) -> AxumResponse {
    let mut resp = AxumResponse::new(Body::from(bytes));
    *resp.status_mut() = StatusCode::OK;
    if let Ok(val) = HeaderValue::from_str(mime) {
        resp.headers_mut().insert(header::CONTENT_TYPE, val);
    }
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    resp
}

fn is_loopback_host(host: &str) -> bool {
    let trimmed = host.trim();
    if let Some(rest) = trimmed.strip_prefix("[::1]") {
        return rest.is_empty() || rest.starts_with(':');
    }
    let name = trimmed.split(':').next().unwrap_or_default();
    matches!(name, "127.0.0.1" | "localhost")
}

fn is_manifest_path(rel: &str) -> bool {
    let trimmed = rel.trim_start_matches("./").trim_start_matches('/');
    trimmed.eq_ignore_ascii_case("manifest.json")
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

fn status_response(code: StatusCode, text: &str) -> AxumResponse {
    let mut resp = AxumResponse::new(Body::from(text.to_string()));
    *resp.status_mut() = code;
    resp
}

async fn read_asset(
    web_root: &Path,
    mounts: &[ProtocolMount],
    rel: &str,
) -> Result<(Vec<u8>, String), StatusCode> {
    let target = resolve_mount_or_root(web_root, mounts, rel).ok_or(StatusCode::FORBIDDEN)?;
    if target.is_dir() {
        return Err(StatusCode::NOT_FOUND);
    }
    let bytes = tokio::fs::read(&target)
        .await
        .map_err(|_| StatusCode::NOT_FOUND)?;
    let mime = mime_guess::from_path(&target)
        .first_or_octet_stream()
        .essence_str()
        .to_string();
    Ok((bytes, mime))
}

fn resolve_mount_or_root(web_root: &Path, mounts: &[ProtocolMount], rel: &str) -> Option<PathBuf> {
    for mount in mounts {
        let prefix = mount.prefix.trim_matches('/');
        if prefix.is_empty() {
            continue;
        }
        if rel == prefix {
            return Some(mount.root.clone());
        }
        if let Some(rest) = rel.strip_prefix(&format!("{prefix}/"))
            && mount.root.is_dir()
        {
            return resolve_safe_path(&mount.root, rest);
        }
    }
    resolve_safe_path(web_root, rel)
}

fn resolve_safe_path(root: &Path, rel: &str) -> Option<PathBuf> {
    let mut joined = root.to_path_buf();
    for comp in Path::new(rel).components() {
        match comp {
            Component::Normal(seg) => joined.push(seg),
            Component::CurDir => {}
            _ => return None,
        }
    }
    if let (Ok(canon_root), Ok(canon_target)) = (std::fs::canonicalize(root), std::fs::canonicalize(&joined))
        && !canon_target.starts_with(&canon_root)
    {
        return None;
    }
    Some(joined)
}
