pub mod db;
pub mod error;
pub mod fs;
pub mod manifest;
pub mod mcp;
pub mod net;
pub mod permission;
pub mod secret;
pub mod session;
pub mod storage;
pub mod update;
pub mod watch;

use std::path::PathBuf;

use db::DbManager;
use error::NativeResult;
use manifest::Manifest;
use mcp::McpServerManager;
use net::http::HttpManager;
use net::tcp::TcpManager;
use net::ws::WsManager;
use permission::ScopeVars;
use secret::SecretManager;
use session::{HandleKind, OwnedHandle, SessionManager};
use storage::StorageManager;
use update::UpdateManager;
use watch::WatchManager;

/// Unified bundle of all headless Rust native services.
/// Both the Tauri host and custom developer Rust background code reuse this directly.
#[derive(Clone)]
pub struct NativeServices {
    pub app_data_dir: PathBuf,
    pub sessions: SessionManager,
    pub watch: WatchManager,
    pub storage: StorageManager,
    pub secret: SecretManager,
    pub db: DbManager,
    pub http: HttpManager,
    pub ws: WsManager,
    pub tcp: TcpManager,
    pub mcp: McpServerManager,
    pub update: UpdateManager,
}

impl NativeServices {
    pub fn new(manifest: Manifest, app_data_dir: PathBuf) -> NativeResult<Self> {
        std::fs::create_dir_all(&app_data_dir)?;
        let vars = ScopeVars::from_system(app_data_dir.clone());
        let software_id = manifest.id.clone();
        let update = UpdateManager::new(
            manifest.update.clone(),
            manifest.version.clone(),
            app_data_dir.clone(),
        )
        .with_app_file(manifest.app.clone());
        let sessions = SessionManager::new(manifest, vars)?;

        Ok(Self {
            watch: WatchManager::new(),
            storage: StorageManager::new(app_data_dir.clone()),
            secret: SecretManager::new(software_id),
            db: DbManager::new(app_data_dir.clone()),
            http: HttpManager::new(),
            ws: WsManager::new(),
            tcp: TcpManager::new(),
            mcp: McpServerManager::new(),
            update,
            app_data_dir,
            sessions,
        })
    }

    /// Release all handles previously owned by an ended task or closed WebView.
    pub fn release_handles(&self, handles: Vec<OwnedHandle>) {
        for handle in handles {
            match handle.kind {
                HandleKind::Watch => {
                    self.watch.unwatch(&handle.id);
                }
                HandleKind::Db => {
                    self.db.close(&handle.id);
                }
                HandleKind::Ws => {
                    self.ws.close(&handle.id);
                }
                HandleKind::TcpClient => {
                    self.tcp.close_client(&handle.id);
                }
                HandleKind::TcpListener => {
                    self.tcp.close_listener(&handle.id);
                }
                HandleKind::Transfer => {
                    self.http.cancel(&handle.id);
                }
            }
        }
    }
}
