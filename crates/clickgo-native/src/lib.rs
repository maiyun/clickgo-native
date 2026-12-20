pub mod bridge;
pub mod protocol;
pub mod window;

pub use clickgo_native_core as core;

use std::collections::HashMap;
use std::future::Future;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use clickgo_native_core::error::{NativeError, NativeResult};
use clickgo_native_core::manifest::Manifest;
use clickgo_native_core::NativeServices;
use serde_json::Value;
use tauri::{Manager, RunEvent};

pub use bridge::{CommandAuthMode, CommandContext, CustomCommandHandler, RegisteredCommand};
pub use protocol::ProtocolMount;
pub use window::HostHandle;

type SetupHook = Box<dyn FnOnce(HostHandle) -> NativeResult<()> + Send>;

/// Entry builder for both the prebuilt universal shell and custom Rust desktop apps.
pub struct ClickGoApp {
    manifest: Option<Manifest>,
    manifest_file: Option<PathBuf>,
    web_root: Option<PathBuf>,
    clickgo_url: Option<String>,
    mounts: Vec<ProtocolMount>,
    app_data_dir: Option<PathBuf>,
    custom_commands: HashMap<String, RegisteredCommand>,
    setup_hooks: Vec<SetupHook>,
}

impl ClickGoApp {
    pub fn builder() -> Self {
        Self {
            manifest: None,
            manifest_file: None,
            web_root: None,
            clickgo_url: None,
            mounts: Vec::new(),
            app_data_dir: None,
            custom_commands: HashMap::new(),
            setup_hooks: Vec::new(),
        }
    }

    pub fn manifest(mut self, manifest: Manifest) -> Self {
        self.manifest = Some(manifest);
        self
    }

    pub fn manifest_file(mut self, path: impl Into<PathBuf>) -> Self {
        self.manifest_file = Some(path.into());
        self
    }

    pub fn web_root(mut self, path: impl Into<PathBuf>) -> Self {
        self.web_root = Some(path.into());
        self
    }

    /// Override the ClickGo runtime ESM entry URL used by the built-in splash shell.
    pub fn clickgo_url(mut self, url: impl Into<String>) -> Self {
        self.clickgo_url = Some(url.into());
        self
    }

    /// Mount an extra local directory or single file under `/<prefix>` on the local asset server.
    pub fn mount(mut self, prefix: impl Into<String>, root: impl Into<PathBuf>) -> Self {
        self.mounts.push(ProtocolMount {
            prefix: prefix.into(),
            root: root.into(),
        });
        self
    }

    pub fn app_data_dir(mut self, path: impl Into<PathBuf>) -> Self {
        self.app_data_dir = Some(path.into());
        self
    }

    /// Register a custom Rust command (`ext.<namespace>.<action>`) exposed to WebView `.cga` apps.
    pub fn command(self, name: impl Into<String>) -> CommandBuilder {
        CommandBuilder {
            app: self,
            name: name.into(),
            auth_mode: CommandAuthMode::Permissions(Vec::new()),
        }
    }

    /// Run custom headless Rust initialization (e.g. background folder sync, MCP tools) on startup.
    pub fn on_setup<F>(mut self, hook: F) -> Self
    where
        F: FnOnce(HostHandle) -> NativeResult<()> + Send + 'static,
    {
        self.setup_hooks.push(Box::new(hook));
        self
    }

    /// Launch the Tauri v2 runtime with the caller's `tauri::generate_context!()`.
    pub fn run(self, mut context: tauri::Context<tauri::Wry>) -> NativeResult<()> {
        let web_root = match self.web_root {
            Some(dir) => dir,
            None => resolve_default_web_root(),
        };

        let mut manifest = match (self.manifest, self.manifest_file) {
            (Some(m), _) => m,
            (None, Some(path)) => Manifest::load_from_file(&path)?,
            (None, None) => Manifest::load_from_file(&web_root.join("manifest.json"))?,
        };
        if let Some(url) = self.clickgo_url {
            manifest.clickgo.url = Some(url);
        }

        // Sync Tauri runtime metadata with `manifest.json` so prebuilt universal-shell
        // apps get isolated single-instance locks, autostart entries, and notifications.
        {
            let cfg = context.config_mut();
            if !manifest.id.trim().is_empty() {
                cfg.identifier = manifest.id.clone();
            }
            if !manifest.name.trim().is_empty() {
                cfg.product_name = Some(manifest.name.clone());
            }
            if !manifest.version.trim().is_empty() {
                cfg.version = Some(manifest.version.clone());
            }
        }

        // Guard against Linux WebKitGTK DMA-BUF teardown SIGSEGV on Wayland/GPU drivers
        // when enabled in manifest and not overridden via environment variable.
        #[cfg(target_os = "linux")]
        if manifest.window.disable_linux_dmabuf
            && std::env::var_os("WEBKIT_DISABLE_DMABUF_RENDERER").is_none()
        {
            // SAFETY: invoked at process startup before spawning background threads.
            unsafe {
                std::env::set_var("WEBKIT_DISABLE_DMABUF_RENDERER", "1");
            }
        }

        let _ = tracing_subscriber::fmt()
            .with_env_filter(
                tracing_subscriber::EnvFilter::try_from_default_env()
                    .unwrap_or_else(|_| "clickgo_native=info".into()),
            )
            .try_init();

        let app_data_dir = self.app_data_dir.unwrap_or_else(|| {
            dirs::data_local_dir()
                .unwrap_or_else(std::env::temp_dir)
                .join("clickgo-native")
                .join(&manifest.id)
        });

        let services = NativeServices::new(manifest.clone(), app_data_dir)?;
        let custom_commands = Arc::new(self.custom_commands);
        let setup_hooks = self.setup_hooks;
        let explicit_quit = Arc::new(AtomicBool::new(false));

        let mounts_server = self.mounts;
        let quit_on_close = manifest.window.quit_on_close;
        let explicit_quit_run = Arc::clone(&explicit_quit);

        let mut tauri_builder = tauri::Builder::default()
            .plugin(tauri_plugin_dialog::init())
            .plugin(tauri_plugin_notification::init())
            .plugin(tauri_plugin_clipboard_manager::init())
            .plugin(tauri_plugin_opener::init())
            .plugin(tauri_plugin_autostart::init(
                tauri_plugin_autostart::MacosLauncher::LaunchAgent,
                None,
            ));

        if manifest.single_instance {
            tauri_builder = tauri_builder.plugin(tauri_plugin_single_instance::init(
                |app, args, cwd| {
                    if let Some(host) = app.try_state::<HostHandle>() {
                        let _ = host.open_or_focus_window();
                        let biz_args = filter_internal_cli_args(args.into_iter().skip(1));
                        host.queue_launch_event("second-instance", biz_args, cwd);
                    }
                },
            ));
        }

        let app = tauri_builder
            .setup(move |app| {
                let server = protocol::start_local_asset_server(
                    web_root.clone(),
                    services.app_data_dir.clone(),
                    mounts_server,
                    manifest.clone(),
                )
                .map_err(|e| std::io::Error::other(e.to_string()))?;

                let host = HostHandle {
                    app: app.handle().clone(),
                    services,
                    manifest: manifest.clone(),
                    web_root,
                    asset_origin: server.origin.clone(),
                    asset_prefix: server.asset_prefix.clone(),
                    bridge_secret: server.bridge_secret.clone(),
                    explicit_quit: Arc::clone(&explicit_quit),
                    close_allowed: Arc::new(AtomicBool::new(false)),
                    form_ready: Arc::new(AtomicBool::new(false)),
                    pending_events: Arc::new(Mutex::new(Vec::new())),
                    next_event_id: Arc::new(AtomicU64::new(0)),
                };

                let startup_args = filter_internal_cli_args(std::env::args().skip(1));
                let startup_cwd = std::env::current_dir()
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_default();
                host.queue_launch_event("startup", startup_args, startup_cwd);

                server.bind_bridge(host.clone(), custom_commands);
                app.manage(host.clone());

                if manifest.tray.enabled {
                    window::init_tray(&host, &manifest.tray)
                        .map_err(|e| std::io::Error::other(e.to_string()))?;
                }

                for hook in setup_hooks {
                    hook(host.clone()).map_err(|e| std::io::Error::other(e.to_string()))?;
                }

                if manifest.window.show_on_start {
                    host.open_or_focus_window()
                        .map_err(|e| std::io::Error::other(e.to_string()))?;
                }

                Ok(())
            })
            .build(context)
            .map_err(|e| NativeError::Internal(format!("tauri build failed: {e}")))?;

        app.run(move |_app_handle, event| {
            if let RunEvent::ExitRequested { api, .. } = event
                && !quit_on_close
                && !explicit_quit_run.load(Ordering::SeqCst)
            {
                // Keep Rust background tasks & system tray alive after WebView window closes.
                api.prevent_exit();
            }
        });

        Ok(())
    }
}

/// Fluent builder for registering a custom Rust command with declarative authorization.
pub struct CommandBuilder {
    app: ClickGoApp,
    name: String,
    auth_mode: CommandAuthMode,
}

impl CommandBuilder {
    /// Require a single permission identifier (e.g. `"ext.sync.control"`).
    pub fn require(mut self, permission: impl Into<String>) -> Self {
        self.auth_mode = CommandAuthMode::Permissions(vec![permission.into()]);
        self
    }

    /// Require all listed permission identifiers.
    pub fn require_all(mut self, permissions: &[&str]) -> Self {
        self.auth_mode = CommandAuthMode::Permissions(
            permissions.iter().map(|s| (*s).to_string()).collect(),
        );
        self
    }

    /// Allow any authenticated `.cga` task session to invoke this command.
    pub fn public(mut self) -> Self {
        self.auth_mode = CommandAuthMode::Public;
        self
    }

    /// Restrict this command to the trusted Boot session only.
    pub fn boot_only(mut self) -> Self {
        self.auth_mode = CommandAuthMode::BootOnly;
        self
    }

    /// Attach an async Rust handler receiving `CommandContext` and JSON `Value`.
    pub fn handle<F, Fut>(mut self, f: F) -> ClickGoApp
    where
        F: Fn(CommandContext, Value) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = NativeResult<Value>> + Send + 'static,
    {
        let handler: CustomCommandHandler = Arc::new(move |ctx, payload| Box::pin(f(ctx, payload)));
        self.app.custom_commands.insert(
            self.name,
            RegisteredCommand {
                auth_mode: self.auth_mode,
                handler,
            },
        );
        self.app
    }
}

/// Strip shell-internal flags (`--app-dir`, `--mount`) before forwarding business args to `.cga` apps.
fn filter_internal_cli_args<I: IntoIterator<Item = String>>(args: I) -> Vec<String> {
    let mut out = Vec::new();
    let mut skip_next = false;
    for arg in args {
        if skip_next {
            skip_next = false;
            continue;
        }
        if arg == "--app-dir" || arg == "--mount" {
            skip_next = true;
            continue;
        }
        if arg.starts_with("--app-dir=") || arg.starts_with("--mount=") {
            continue;
        }
        out.push(arg);
    }
    out
}

/// Locate a bundled `web/` directory adjacent to the executable (installed packaged app layout).
/// Returns `Some(dir)` when the binary is part of a packaged desktop app, or `None` when running
/// as the standalone universal shell / dev runner.
pub fn find_bundled_web_root() -> Option<PathBuf> {
    let raw_exe = std::env::current_exe().ok()?;
    let exe = std::fs::canonicalize(&raw_exe).unwrap_or(raw_exe);
    let dir = exe.parent()?;
    let mut candidates = vec![
        dir.join("web"),
        dir.join("app"),
        dir.join("resources").join("web"),
        dir.join("..").join("Resources").join("web"),
    ];
    if let Some(stem) = exe.file_stem().and_then(|s| s.to_str()) {
        candidates.push(dir.join("..").join("share").join(stem).join("web"));
        candidates.push(dir.join("..").join("lib").join(stem).join("web"));
    }
    candidates
        .into_iter()
        .find(|candidate| candidate.join("manifest.json").exists())
}

/// Resolve the web/app bundle directory for installed apps and the universal prebuilt shell.
/// For packaged apps with an adjacent bundled `web/manifest.json`, the bundled directory always
/// takes precedence so external `--app-dir` arguments cannot hijack an installed app.
/// For the standalone universal shell (`clickgo --run` / dev), honors `--app-dir <path>` -> `<cwd>/web` -> `<cwd>`.
pub fn resolve_default_web_root() -> PathBuf {
    if let Some(bundled) = find_bundled_web_root() {
        return bundled;
    }

    let args: Vec<String> = std::env::args().collect();
    for (idx, arg) in args.iter().enumerate() {
        if arg == "--app-dir"
            && let Some(val) = args.get(idx + 1)
        {
            return PathBuf::from(val);
        }
        if let Some(val) = arg.strip_prefix("--app-dir=") {
            return PathBuf::from(val);
        }
    }

    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let cwd_web = cwd.join("web");
    if cwd_web.join("manifest.json").exists() {
        return cwd_web;
    }
    cwd
}
