use std::collections::HashMap;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::error::{NativeError, NativeResult};
use crate::permission::PermissionRule;

/// Application manifest (`manifest.json`) shared by the prebuilt universal shell
/// and custom Rust desktop applications.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Manifest {
    /// Stable reverse-DNS application identifier (e.g. `net.maiyun.demo`).
    pub id: String,
    /// Display name of the desktop software.
    pub name: String,
    /// Semantic version string.
    #[serde(default = "default_version")]
    pub version: String,
    /// Relative entry document served by the local loopback asset server.
    /// When the file does not exist under `web_root`, the host serves its built-in minimal splash & boot page.
    #[serde(default = "default_entry")]
    pub entry: String,
    /// Main `.cga` package loaded by the built-in boot page when no custom `index.html` is provided.
    #[serde(default = "default_app_cga")]
    pub app: String,
    /// Optional relative icon path displayed on the built-in splash screen (e.g. `logo.png`).
    #[serde(default)]
    pub icon: Option<String>,
    /// ClickGo web runtime settings used by the built-in boot page.
    #[serde(default)]
    pub clickgo: ClickGoRuntimeConfig,
    /// Main window configuration.
    #[serde(default)]
    pub window: WindowConfig,
    /// System tray configuration.
    #[serde(default)]
    pub tray: TrayConfig,
    /// Host ceiling permissions: maximum capability set allowed for WebView `.cga` apps.
    #[serde(default)]
    pub permissions: Vec<PermissionRule>,
    /// Pre-grant strategy for `.cga` tasks before user prompting.
    #[serde(default)]
    pub pregrant: PregrantConfig,
    /// Enforce single running GUI instance.
    #[serde(default = "default_true")]
    pub single_instance: bool,
    /// Forward file association, CLI args, and window file drops to apps.
    #[serde(default = "default_true")]
    pub open_files: bool,
    /// Local Streamable HTTP / stdio MCP settings.
    #[serde(default)]
    pub mcp: McpConfig,
    /// Software auto-update settings (disabled by default; never configured from WebView).
    #[serde(default)]
    pub update: UpdateConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WindowConfig {
    #[serde(default = "default_width")]
    pub width: f64,
    #[serde(default = "default_height")]
    pub height: f64,
    #[serde(default = "default_min_width")]
    pub min_width: f64,
    #[serde(default = "default_min_height")]
    pub min_height: f64,
    #[serde(default = "default_splash_width")]
    pub splash_width: f64,
    #[serde(default = "default_splash_height")]
    pub splash_height: f64,
    #[serde(default = "default_true")]
    pub frame: bool,
    #[serde(default = "default_true")]
    pub resizable: bool,
    #[serde(default = "default_true")]
    pub show_on_start: bool,
    /// When false, closing the window destroys the WebView while keeping the Rust process & tray alive.
    #[serde(default = "default_true")]
    pub quit_on_close: bool,
    /// Disable Linux WebKitGTK DMA-BUF renderer by default to avoid exit/teardown SIGSEGV on some drivers.
    #[serde(default = "default_true")]
    pub disable_linux_dmabuf: bool,
    #[serde(default)]
    pub background: Option<String>,
}

impl Default for WindowConfig {
    fn default() -> Self {
        Self {
            width: default_width(),
            height: default_height(),
            min_width: default_min_width(),
            min_height: default_min_height(),
            splash_width: default_splash_width(),
            splash_height: default_splash_height(),
            frame: true,
            resizable: true,
            show_on_start: true,
            quit_on_close: true,
            disable_linux_dmabuf: true,
            background: None,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TrayConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub tooltip: Option<String>,
    #[serde(default)]
    pub menu: Vec<TrayMenuItemConfig>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TrayMenuItemConfig {
    pub id: String,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub disabled: bool,
    #[serde(default)]
    pub checked: Option<bool>,
    #[serde(default)]
    pub separator: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum PregrantConfig {
    /// `"all"` pre-grants every permission within host ceiling; `"none"` pre-grants nothing.
    Mode(PregrantMode),
    /// Per-app pre-grant rules plus a default fallback list for unlisted `.cga` apps.
    Detailed {
        #[serde(default)]
        default: Vec<PermissionRule>,
        #[serde(default)]
        apps: HashMap<String, Vec<PermissionRule>>,
    },
}

impl Default for PregrantConfig {
    fn default() -> Self {
        Self::Mode(PregrantMode::None)
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum PregrantMode {
    All,
    None,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClickGoRuntimeConfig {
    #[serde(default = "default_clickgo_version")]
    pub version: String,
    #[serde(default = "default_clickgo_cdn")]
    pub cdn: String,
    /// Optional explicit ESM entry URL overriding `${cdn}/npm/clickgo@${version}/dist/index.js`.
    #[serde(default)]
    pub url: Option<String>,
}

impl Default for ClickGoRuntimeConfig {
    fn default() -> Self {
        Self {
            version: default_clickgo_version(),
            cdn: default_clickgo_cdn(),
            url: None,
        }
    }
}

impl ClickGoRuntimeConfig {
    pub fn resolved_module_url(&self) -> String {
        if let Some(url) = &self.url
            && !url.trim().is_empty()
        {
            return url.trim().to_string();
        }
        format!(
            "{}/npm/clickgo@{}/dist/index.js",
            self.cdn.trim_end_matches('/'),
            self.version
        )
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_true")]
    pub discovery: bool,
    #[serde(default)]
    pub auto_start: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateConfig {
    /// Explicitly enable software updates for this desktop binary.
    #[serde(default)]
    pub enabled: bool,
    /// Trusted JSON update manifest URL (`{ version, url, sha256, notes? }`).
    #[serde(default)]
    pub endpoint: Option<String>,
    /// Mark this build as portable (updates are disabled and report reason `portable`).
    #[serde(default)]
    pub portable: bool,
    /// Allow update checks in debug/development builds (default false).
    #[serde(default)]
    pub allow_in_dev: bool,
}

impl Manifest {
    pub fn load_from_file(path: &Path) -> NativeResult<Self> {
        let raw = std::fs::read_to_string(path).map_err(|e| {
            NativeError::NotFound(format!("failed to read manifest `{}`: {e}", path.display()))
        })?;
        let manifest: Self = serde_json::from_str(&raw).map_err(|e| {
            NativeError::InvalidParam(format!("invalid manifest `{}`: {e}", path.display()))
        })?;
        validate_app_id(&manifest.id)?;
        Ok(manifest)
    }

    /// Resolve pre-granted permission rules for a given `.cga` appId.
    pub fn pregrant_for(&self, app_id: &str) -> Vec<PermissionRule> {
        match &self.pregrant {
            PregrantConfig::Mode(PregrantMode::All) => self.permissions.clone(),
            PregrantConfig::Mode(PregrantMode::None) => Vec::new(),
            PregrantConfig::Detailed { default, apps } => {
                let mut rules = default.clone();
                if let Some(app_rules) = apps.get(app_id) {
                    rules.extend(app_rules.iter().cloned());
                }
                rules
            }
        }
    }
}

/// Validate reverse-DNS / safe identifier used to isolate storage, secret, and SQLite files.
pub fn validate_app_id(app_id: &str) -> NativeResult<()> {
    let valid = !app_id.is_empty()
        && app_id.len() <= 128
        && app_id
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphanumeric())
        && app_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
    if valid {
        Ok(())
    } else {
        Err(NativeError::InvalidParam(format!(
            "invalid appId `{app_id}`"
        )))
    }
}

fn default_version() -> String {
    "0.1.0".into()
}

fn default_entry() -> String {
    "index.html".into()
}

fn default_app_cga() -> String {
    "app.cga".into()
}

fn default_clickgo_version() -> String {
    "9.0.0".into()
}

fn default_clickgo_cdn() -> String {
    "https://cdn.jsdelivr.net".into()
}

fn default_true() -> bool {
    true
}

fn default_width() -> f64 {
    1120.0
}

fn default_height() -> f64 {
    740.0
}

fn default_min_width() -> f64 {
    640.0
}

fn default_min_height() -> f64 {
    420.0
}

fn default_splash_width() -> f64 {
    600.0
}

fn default_splash_height() -> f64 {
    400.0
}
