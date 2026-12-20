use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use futures_util::StreamExt;
use reqwest::header::{AUTHORIZATION, COOKIE, HeaderMap, HeaderName, HeaderValue, LOCATION, PROXY_AUTHORIZATION};
use reqwest::{Client, Method, StatusCode};
use serde::{Deserialize, Serialize};
use tokio::io::AsyncWriteExt;
use tokio::sync::watch;
use url::Url;
use uuid::Uuid;

use crate::error::{NativeError, NativeResult};

/// Optional callback invoked before each HTTP request and every redirect hop to enforce URL scopes.
pub type UrlValidator = Arc<dyn Fn(&Url) -> NativeResult<()> + Send + Sync>;

const MAX_REDIRECTS: usize = 10;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HttpRequestOptions {
    pub url: String,
    #[serde(default = "default_get")]
    pub method: String,
    #[serde(default)]
    pub headers: HashMap<String, String>,
    /// UTF-8 request body string.
    #[serde(default)]
    pub body: Option<String>,
    /// Base64-encoded binary request body (takes precedence over `body`).
    #[serde(default)]
    pub body_base64: Option<String>,
    /// Request timeout in milliseconds (default 30s).
    #[serde(default = "default_timeout_ms")]
    pub timeout_ms: u64,
    /// When true, response body is returned as base64 instead of UTF-8 text.
    #[serde(default)]
    pub binary: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HttpResponseData {
    pub status: u16,
    pub ok: bool,
    pub url: String,
    pub headers: HashMap<String, String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub body_base64: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TransferProgress {
    pub transfer_id: String,
    pub direction: &'static str,
    pub transferred: u64,
    pub total: Option<u64>,
    pub done: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TransferResult {
    pub transfer_id: String,
    pub status: u16,
    pub bytes: u64,
    pub path: String,
}

fn default_get() -> String {
    "GET".into()
}

fn default_timeout_ms() -> u64 {
    30_000
}

/// HTTP client supporting CORS-free requests and zero-buffer disk streaming uploads/downloads
/// with cancellation handles.
#[derive(Clone)]
pub struct HttpManager {
    client: Client,
    active_transfers: Arc<Mutex<HashMap<String, watch::Sender<bool>>>>,
}

impl Default for HttpManager {
    fn default() -> Self {
        Self::new()
    }
}

impl HttpManager {
    pub fn new() -> Self {
        let client = Client::builder()
            .user_agent(format!("ClickGoNative/{}", env!("CARGO_PKG_VERSION")))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("failed to build reqwest client");
        Self {
            client,
            active_transfers: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub fn client(&self) -> &Client {
        &self.client
    }

    /// Perform an HTTP request directly from Rust (bypasses WebView CORS restrictions).
    pub async fn request(&self, opts: HttpRequestOptions) -> NativeResult<HttpResponseData> {
        self.request_checked(opts, None).await
    }

    /// Perform an HTTP request while re-validating every redirect hop with `validator`.
    pub async fn request_checked(
        &self,
        opts: HttpRequestOptions,
        validator: Option<UrlValidator>,
    ) -> NativeResult<HttpResponseData> {
        let mut method = Method::from_bytes(opts.method.trim().to_uppercase().as_bytes())
            .map_err(|e| NativeError::InvalidParam(format!("invalid HTTP method: {e}")))?;
        let mut headers = build_headers(&opts.headers)?;
        let mut body_bytes = if let Some(b64) = opts.body_base64 {
            Some(
                BASE64
                    .decode(b64)
                    .map_err(|e| NativeError::InvalidParam(format!("invalid bodyBase64: {e}")))?,
            )
        } else {
            opts.body.map(String::into_bytes)
        };

        let mut current_url = parse_http_url(&opts.url)?;
        let timeout = Duration::from_millis(opts.timeout_ms);
        let resp = {
            let mut hops = 0usize;
            loop {
                if let Some(check) = &validator {
                    check(&current_url)?;
                }
                let mut req = self
                    .client
                    .request(method.clone(), current_url.clone())
                    .headers(headers.clone())
                    .timeout(timeout);
                if let Some(bytes) = &body_bytes {
                    req = req.body(bytes.clone());
                }
                let resp = req
                    .send()
                    .await
                    .map_err(|e| NativeError::Network(e.to_string()))?;

                if is_redirect_status(resp.status())
                    && let Some(loc) = resp.headers().get(LOCATION).and_then(|v| v.to_str().ok())
                {
                    if hops >= MAX_REDIRECTS {
                        return Err(NativeError::Network("too many HTTP redirects".into()));
                    }
                    let next_url = resolve_redirect_url(&current_url, loc)?;
                    if next_url.origin() != current_url.origin() {
                        strip_sensitive_headers(&mut headers);
                    }
                    if resp.status() == StatusCode::SEE_OTHER
                        || (matches!(
                            resp.status(),
                            StatusCode::MOVED_PERMANENTLY | StatusCode::FOUND
                        ) && method == Method::POST)
                    {
                        method = Method::GET;
                        body_bytes = None;
                    }
                    current_url = next_url;
                    hops += 1;
                    continue;
                }
                break resp;
            }
        };

        let status = resp.status().as_u16();
        let ok = resp.status().is_success();
        let final_url = resp.url().to_string();
        let mut resp_headers = HashMap::new();
        for (k, v) in resp.headers() {
            if let Ok(val) = v.to_str() {
                resp_headers.insert(k.as_str().to_string(), val.to_string());
            }
        }

        let bytes = resp
            .bytes()
            .await
            .map_err(|e| NativeError::Network(e.to_string()))?;

        let (body, body_base64) = if opts.binary {
            (None, Some(BASE64.encode(&bytes)))
        } else {
            (Some(String::from_utf8_lossy(&bytes).into_owned()), None)
        };

        Ok(HttpResponseData {
            status,
            ok,
            url: final_url,
            headers: resp_headers,
            body,
            body_base64,
        })
    }

    /// Stream-download a remote URL directly to disk without buffering the file in memory.
    pub async fn download_file<F>(
        &self,
        url: String,
        dest: PathBuf,
        headers: HashMap<String, String>,
        on_progress: F,
    ) -> NativeResult<TransferResult>
    where
        F: Fn(TransferProgress) + Send + Sync + 'static,
    {
        self.download_file_checked(url, dest, headers, None, on_progress)
            .await
    }

    /// Stream-download a remote URL to disk while re-validating every redirect hop with `validator`.
    pub async fn download_file_checked<F>(
        &self,
        url: String,
        dest: PathBuf,
        headers: HashMap<String, String>,
        validator: Option<UrlValidator>,
        on_progress: F,
    ) -> NativeResult<TransferResult>
    where
        F: Fn(TransferProgress) + Send + Sync + 'static,
    {
        let transfer_id = format!("xfer_{}", Uuid::new_v4().simple());
        let (cancel_tx, cancel_rx) = watch::channel(false);
        self.active_transfers
            .lock()
            .unwrap()
            .insert(transfer_id.clone(), cancel_tx);

        let result = self
            .download_inner(
                DownloadRequest {
                    transfer_id: &transfer_id,
                    url,
                    dest,
                    headers,
                    validator,
                },
                cancel_rx,
                on_progress,
            )
            .await;

        self.active_transfers.lock().unwrap().remove(&transfer_id);
        result
    }

    async fn download_inner<F>(
        &self,
        req: DownloadRequest<'_>,
        cancel_rx: watch::Receiver<bool>,
        on_progress: F,
    ) -> NativeResult<TransferResult>
    where
        F: Fn(TransferProgress) + Send + Sync + 'static,
    {
        let transfer_id = req.transfer_id;
        let dest = req.dest;
        if let Some(parent) = dest.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        let mut req_headers = build_headers(&req.headers)?;
        let mut current_url = parse_http_url(&req.url)?;
        let resp = {
            let mut hops = 0usize;
            loop {
                if let Some(check) = &req.validator {
                    check(&current_url)?;
                }
                let resp = self
                    .client
                    .get(current_url.clone())
                    .headers(req_headers.clone())
                    .send()
                    .await
                    .map_err(|e| NativeError::Network(e.to_string()))?;
                if is_redirect_status(resp.status())
                    && let Some(loc) = resp.headers().get(LOCATION).and_then(|v| v.to_str().ok())
                {
                    if hops >= MAX_REDIRECTS {
                        return Err(NativeError::Network("too many HTTP redirects".into()));
                    }
                    let next_url = resolve_redirect_url(&current_url, loc)?;
                    if next_url.origin() != current_url.origin() {
                        strip_sensitive_headers(&mut req_headers);
                    }
                    current_url = next_url;
                    hops += 1;
                    continue;
                }
                break resp;
            }
        };

        let status = resp.status().as_u16();
        let total = resp.content_length();
        let mut file = tokio::fs::File::create(&dest).await?;
        let mut stream = resp.bytes_stream();
        let mut transferred: u64 = 0;

        while let Some(item) = stream.next().await {
            if *cancel_rx.borrow() {
                drop(file);
                let _ = tokio::fs::remove_file(&dest).await;
                return Err(NativeError::Cancelled);
            }
            let chunk = match item {
                Ok(c) => c,
                Err(e) => {
                    drop(file);
                    let _ = tokio::fs::remove_file(&dest).await;
                    return Err(NativeError::Network(e.to_string()));
                }
            };
            if let Err(e) = file.write_all(&chunk).await {
                drop(file);
                let _ = tokio::fs::remove_file(&dest).await;
                return Err(NativeError::from(e));
            }
            transferred += chunk.len() as u64;
            on_progress(TransferProgress {
                transfer_id: transfer_id.to_string(),
                direction: "download",
                transferred,
                total,
                done: false,
            });
        }
        if let Err(e) = file.flush().await {
            drop(file);
            let _ = tokio::fs::remove_file(&dest).await;
            return Err(NativeError::from(e));
        }
        on_progress(TransferProgress {
            transfer_id: transfer_id.to_string(),
            direction: "download",
            transferred,
            total,
            done: true,
        });

        Ok(TransferResult {
            transfer_id: transfer_id.to_string(),
            status,
            bytes: transferred,
            path: dest.to_string_lossy().into_owned(),
        })
    }

    /// Stream-upload a local file directly from disk to a remote HTTP endpoint.
    pub async fn upload_file<F>(
        &self,
        url: String,
        method: String,
        source: PathBuf,
        headers: HashMap<String, String>,
        on_progress: F,
    ) -> NativeResult<TransferResult>
    where
        F: Fn(TransferProgress) + Send + Sync + 'static,
    {
        let transfer_id = format!("xfer_{}", Uuid::new_v4().simple());
        let (cancel_tx, cancel_rx) = watch::channel(false);
        self.active_transfers
            .lock()
            .unwrap()
            .insert(transfer_id.clone(), cancel_tx);

        let result = self
            .upload_inner(
                UploadRequest {
                    transfer_id: &transfer_id,
                    url,
                    method,
                    source,
                    headers,
                },
                cancel_rx,
                on_progress,
            )
            .await;

        self.active_transfers.lock().unwrap().remove(&transfer_id);
        result
    }

    async fn upload_inner<F>(
        &self,
        req: UploadRequest<'_>,
        cancel_rx: watch::Receiver<bool>,
        on_progress: F,
    ) -> NativeResult<TransferResult>
    where
        F: Fn(TransferProgress) + Send + Sync + 'static,
    {
        let _ = parse_http_url(&req.url)?;
        let http_method = Method::from_bytes(req.method.trim().to_uppercase().as_bytes())
            .map_err(|e| NativeError::InvalidParam(format!("invalid HTTP method: {e}")))?;
        let file = tokio::fs::File::open(&req.source).await?;
        let total = file.metadata().await?.len();

        let id_for_stream = req.transfer_id.to_string();
        let reader = tokio::io::BufReader::new(file);
        let progress_cb = Arc::new(on_progress);
        let progress_cb_stream = Arc::clone(&progress_cb);
        let cancel_check = cancel_rx.clone();

        let body_stream = futures_util::stream::unfold(
            (reader, 0u64, cancel_rx),
            move |(mut rdr, mut sent, rx)| {
                let id = id_for_stream.clone();
                let cb = Arc::clone(&progress_cb_stream);
                async move {
                    use tokio::io::AsyncReadExt;
                    if *rx.borrow() {
                        return Some((
                            Err(std::io::Error::new(
                                std::io::ErrorKind::Interrupted,
                                "cancelled",
                            )),
                            (rdr, sent, rx),
                        ));
                    }
                    let mut buf = vec![0u8; 64 * 1024];
                    match rdr.read(&mut buf).await {
                        Ok(0) => None,
                        Ok(n) => {
                            buf.truncate(n);
                            sent += n as u64;
                            cb(TransferProgress {
                                transfer_id: id,
                                direction: "upload",
                                transferred: sent,
                                total: Some(total),
                                done: false,
                            });
                            Some((Ok(buf), (rdr, sent, rx)))
                        }
                        Err(e) => Some((Err(e), (rdr, sent, rx))),
                    }
                }
            },
        );

        let req_headers = build_headers(&req.headers)?;
        let resp = match self
            .client
            .request(http_method, &req.url)
            .headers(req_headers)
            .body(reqwest::Body::wrap_stream(body_stream))
            .send()
            .await
        {
            Ok(resp) => resp,
            Err(e) => {
                if *cancel_check.borrow() {
                    return Err(NativeError::Cancelled);
                }
                return Err(NativeError::Network(e.to_string()));
            }
        };

        let status = resp.status().as_u16();
        progress_cb(TransferProgress {
            transfer_id: req.transfer_id.to_string(),
            direction: "upload",
            transferred: total,
            total: Some(total),
            done: true,
        });

        Ok(TransferResult {
            transfer_id: req.transfer_id.to_string(),
            status,
            bytes: total,
            path: req.source.to_string_lossy().into_owned(),
        })
    }

    pub fn cancel(&self, transfer_id: &str) -> bool {
        if let Some(tx) = self.active_transfers.lock().unwrap().get(transfer_id) {
            let _ = tx.send(true);
            return true;
        }
        false
    }
}

struct DownloadRequest<'a> {
    transfer_id: &'a str,
    url: String,
    dest: PathBuf,
    headers: HashMap<String, String>,
    validator: Option<UrlValidator>,
}

struct UploadRequest<'a> {
    transfer_id: &'a str,
    url: String,
    method: String,
    source: PathBuf,
    headers: HashMap<String, String>,
}

fn parse_http_url(raw: &str) -> NativeResult<Url> {
    let parsed = Url::parse(raw)
        .map_err(|e| NativeError::InvalidParam(format!("invalid url `{raw}`: {e}")))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(NativeError::ScopeDenied {
            action: "net.http".into(),
            target: parsed.to_string(),
        });
    }
    Ok(parsed)
}

fn is_redirect_status(status: StatusCode) -> bool {
    matches!(
        status,
        StatusCode::MOVED_PERMANENTLY
            | StatusCode::FOUND
            | StatusCode::SEE_OTHER
            | StatusCode::TEMPORARY_REDIRECT
            | StatusCode::PERMANENT_REDIRECT
    )
}

fn resolve_redirect_url(current: &Url, location: &str) -> NativeResult<Url> {
    let next = current
        .join(location)
        .map_err(|e| NativeError::Network(format!("invalid redirect location `{location}`: {e}")))?;
    if !matches!(next.scheme(), "http" | "https") {
        return Err(NativeError::ScopeDenied {
            action: "net.http".into(),
            target: next.to_string(),
        });
    }
    Ok(next)
}

fn strip_sensitive_headers(headers: &mut HeaderMap) {
    headers.remove(AUTHORIZATION);
    headers.remove(COOKIE);
    headers.remove(PROXY_AUTHORIZATION);
}

fn build_headers(map: &HashMap<String, String>) -> NativeResult<HeaderMap> {
    let mut headers = HeaderMap::new();
    for (k, v) in map {
        let name = HeaderName::from_bytes(k.as_bytes())
            .map_err(|e| NativeError::InvalidParam(format!("invalid header name `{k}`: {e}")))?;
        let val = HeaderValue::from_str(v)
            .map_err(|e| NativeError::InvalidParam(format!("invalid header value for `{k}`: {e}")))?;
        headers.insert(name, val);
    }
    Ok(headers)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::Router;
    use axum::response::Redirect;
    use axum::routing::get;

    #[tokio::test]
    async fn redirect_hop_revalidates_url_scope() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let secret_url = format!("http://{addr}/secret");
        let secret_clone = secret_url.clone();
        let app = Router::new()
            .route(
                "/start",
                get(move || async move { Redirect::temporary(&secret_clone) }),
            )
            .route("/secret", get(|| async { "TOP-SECRET" }));
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let http = HttpManager::new();
        let allowed_prefix = format!("http://{addr}/start");
        let validator: UrlValidator = Arc::new(move |u: &Url| {
            if u.as_str() == allowed_prefix {
                Ok(())
            } else {
                Err(NativeError::ScopeDenied {
                    action: "net.http.request".into(),
                    target: u.to_string(),
                })
            }
        });

        let res = http
            .request_checked(
                HttpRequestOptions {
                    url: format!("http://{addr}/start"),
                    method: "GET".into(),
                    headers: HashMap::new(),
                    body: None,
                    body_base64: None,
                    timeout_ms: 5_000,
                    binary: false,
                },
                Some(validator),
            )
            .await;

        assert!(
            matches!(res, Err(NativeError::ScopeDenied { .. })),
            "redirect to out-of-scope URL must be blocked, got: {res:?}"
        );

        server.abort();
    }
}
