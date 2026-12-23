use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use clickgo_native_core::error::{NativeError, NativeResult};
use clickgo_native_core::manifest::{Manifest, TrayConfig, TrayMenuItemConfig};
use clickgo_native_core::NativeServices;
use serde_json::{Value, json};
use tauri::menu::{CheckMenuItemBuilder, Menu, MenuBuilder, MenuItemBuilder};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, DragDropEvent, Manager, WebviewUrl, WebviewWindowBuilder, WindowEvent};

pub const MAIN_WINDOW_LABEL: &str = "main";
pub const TRAY_ID: &str = "clickgo-main-tray";

/// Normalize Rust OS name to ClickGo JS platform convention (`win32` / `darwin` / `linux`).
pub(crate) fn js_platform_name() -> &'static str {
    match std::env::consts::OS {
        "windows" => "win32",
        "macos" => "darwin",
        other => other,
    }
}

/// Shared runtime host handle accessible from both the Tauri bridge and custom developer Rust code.
#[derive(Clone)]
pub struct HostHandle {
    pub app: AppHandle,
    pub services: NativeServices,
    pub manifest: Manifest,
    pub web_root: PathBuf,
    pub asset_origin: String,
    pub asset_prefix: String,
    pub bridge_secret: String,
    pub explicit_quit: Arc<AtomicBool>,
    pub close_allowed: Arc<AtomicBool>,
    pub form_ready: Arc<AtomicBool>,
    pub pending_events: Arc<Mutex<Vec<Value>>>,
    pub next_event_id: Arc<AtomicU64>,
}

impl HostHandle {
    /// Emit a global host/system event to the active WebView window.
    pub fn emit_event(&self, event_name: &str, payload: &Value) {
        self.emit_internal(None, event_name, payload);
    }

    /// Emit a task-scoped event (e.g. fs.watch, net.ws, net.tcp) restricted to one taskId.
    pub fn emit_to_task(&self, task_id: &str, event_name: &str, payload: &Value) {
        self.emit_internal(Some(task_id), event_name, payload);
    }

    /// Queue a GUI launch event (and any existing file path arguments as `openFiles`) so cold-start
    /// and reopened windows can drain them without missing events fired before WebView boot.
    pub fn queue_launch_event(&self, source: &str, args: Vec<String>, cwd: String) {
        let request_id = self.next_event_id.fetch_add(1, Ordering::SeqCst) + 1;
        let mut to_push = vec![json!({
            "type": "launch",
            "event": {
                "requestId": request_id,
                "source": source,
                "args": args,
                "cwd": cwd,
            }
        })];

        if self.manifest.open_files {
            let cwd_path = PathBuf::from(&cwd);
            let boot = self.services.sessions.boot_token();
            let mut files = Vec::new();
            for arg in &args {
                if arg.starts_with('-') || arg.trim().is_empty() {
                    continue;
                }
                let candidate = {
                    let p = PathBuf::from(arg);
                    if p.is_absolute() { p } else { cwd_path.join(p) }
                };
                if candidate.is_file() {
                    let _ = self.services.sessions.grant_user_path(&boot, &candidate, false);
                    files.push(candidate.to_string_lossy().into_owned());
                }
            }
            if !files.is_empty() {
                to_push.push(json!({
                    "type": "openFiles",
                    "paths": files,
                    "info": {
                        "requestId": request_id,
                        "source": source,
                    }
                }));
            }
        }

        self.pending_events.lock().unwrap().extend(to_push);
        self.emit_event("system.events.notify", &json!(true));
    }

    /// Queue an OS file-open / drag-drop event and grant implicit single-path read access.
    pub fn queue_open_files(&self, source: &str, paths: Vec<PathBuf>) {
        if !self.manifest.open_files || paths.is_empty() {
            return;
        }
        let request_id = self.next_event_id.fetch_add(1, Ordering::SeqCst) + 1;
        let boot = self.services.sessions.boot_token();
        let mut list = Vec::with_capacity(paths.len());
        for path in paths {
            let _ = self.services.sessions.grant_user_path(&boot, &path, false);
            list.push(path.to_string_lossy().into_owned());
        }
        self.pending_events.lock().unwrap().push(json!({
            "type": "openFiles",
            "paths": list,
            "info": {
                "requestId": request_id,
                "source": source,
            }
        }));
        self.emit_event("system.events.notify", &json!(true));
    }

    /// Atomically drain queued system events so each event is delivered at most once.
    pub fn drain_system_events(&self) -> Vec<Value> {
        let mut guard = self.pending_events.lock().unwrap();
        std::mem::take(&mut *guard)
    }

    fn emit_internal(&self, target_task_id: Option<&str>, event_name: &str, payload: &Value) {
        if self.explicit_quit.load(Ordering::SeqCst) {
            return;
        }
        let Some(win) = self.app.get_webview_window(MAIN_WINDOW_LABEL) else {
            return;
        };
        let Ok(name_json) = serde_json::to_string(event_name) else {
            return;
        };
        let Ok(payload_json) = serde_json::to_string(payload) else {
            return;
        };
        let Ok(target_json) = serde_json::to_string(&target_task_id) else {
            return;
        };
        let script = format!(
            "if (window.__CLICKGO_HOST_DISPATCH__) {{ window.__CLICKGO_HOST_DISPATCH__({name_json}, {payload_json}, {target_json}); }}"
        );
        if let Err(err) = win.eval(&script) {
            tracing::warn!("emit_event `{event_name}` eval failed: {err}");
        }
    }

    /// Load the runtime window/tray icon from `web_root` (`manifest.icon` or `icon.png`) first
    /// so prebuilt universal shell apps display their own app icon without recompiling Rust.
    pub fn resolve_app_icon(&self) -> Option<tauri::image::Image<'static>> {
        let mut candidates = Vec::new();
        if let Some(rel) = &self.manifest.icon {
            let trimmed = rel.trim().trim_start_matches('/');
            if !trimmed.is_empty() {
                candidates.push(self.web_root.join(trimmed));
            }
        }
        candidates.push(self.web_root.join("icon.png"));

        for path in candidates {
            if let Ok(bytes) = std::fs::read(&path)
                && let Ok(img) = tauri::image::Image::from_bytes(&bytes)
            {
                return Some(img.to_owned());
            }
        }
        self.app.default_window_icon().map(|img| {
            tauri::image::Image::new_owned(img.rgba().to_vec(), img.width(), img.height())
        })
    }

    /// Open the main WebView window (creating a fresh WebView if previously destroyed) or focus it.
    pub fn open_or_focus_window(&self) -> NativeResult<()> {
        if let Some(win) = self.app.get_webview_window(MAIN_WINDOW_LABEL) {
            let _ = win.unminimize();
            let _ = win.show();
            let _ = win.set_focus();
            return Ok(());
        }

        self.close_allowed.store(false, Ordering::SeqCst);
        self.form_ready.store(false, Ordering::SeqCst);

        let cfg = &self.manifest.window;
        let use_builtin_splash = !cfg.frame;
        let url_str = format!("{}/{}/", self.asset_origin, self.asset_prefix);
        let parsed = url_str
            .parse()
            .map_err(|e| NativeError::InvalidParam(format!("invalid entry url `{url_str}`: {e}")))?;

        let boot_token_json = serde_json::to_string(&self.services.sessions.boot_token())
            .map_err(|e| NativeError::Internal(e.to_string()))?;
        let origin_json = serde_json::to_string(&self.asset_origin)
            .map_err(|e| NativeError::Internal(e.to_string()))?;
        let secret_json = serde_json::to_string(&self.bridge_secret)
            .map_err(|e| NativeError::Internal(e.to_string()))?;
        let platform_json = serde_json::to_string(js_platform_name())
            .map_err(|e| NativeError::Internal(e.to_string()))?;
        let frame_json = if cfg.frame { "true" } else { "false" };
        let can_update_json = if self.services.update.is_capability_available() { "true" } else { "false" };
        let init_script = include_str!("host_js.js")
            .replace("__CG_BOOT_TOKEN__", &boot_token_json)
            .replace("__CG_ASSET_ORIGIN__", &origin_json)
            .replace("__CG_BRIDGE_SECRET__", &secret_json)
            .replace("__CG_PLATFORM__", &platform_json)
            .replace("__CG_HAS_FRAME__", frame_json)
            .replace("__CG_CAN_UPDATE__", can_update_json);

        let (init_w, init_h, init_resizable) = if use_builtin_splash {
            (cfg.splash_width, cfg.splash_height, false)
        } else {
            (cfg.width, cfg.height, cfg.resizable)
        };

        // On Linux, `decorations(false)` calls `gtk_window_set_decorated(FALSE)` which strips
        // GTK3 CSD shadows under Wayland/Mutter. Build frameless Linux windows initially decorated
        // and unmapped so we can attach a 0px hidden titlebar before realization (preserving native
        // CSD drop shadows and resize handles), then show synchronously right after `build()`.
        #[cfg(target_os = "linux")]
        let use_linux_csd_shadow = !cfg.frame;
        #[cfg(not(target_os = "linux"))]
        let use_linux_csd_shadow = false;

        let mut builder =
            WebviewWindowBuilder::new(&self.app, MAIN_WINDOW_LABEL, WebviewUrl::External(parsed))
                .title(&self.manifest.name)
                .inner_size(init_w, init_h)
                .decorations(if use_linux_csd_shadow { true } else { cfg.frame })
                .resizable(init_resizable)
                .center()
                // Show immediately with native `background_color` pre-fill so Linux WebKitGTK and
                // macOS WKWebView never stall hidden-window rAF ticks on cold start.
                .visible(!use_linux_csd_shadow)
                .initialization_script(&init_script);

        let bg_str = cfg.background.as_deref().unwrap_or("oklch(.7 .2 43)");
        if let Some(bg_color) = parse_css_color(bg_str) {
            builder = builder.background_color(bg_color);
        }

        if !use_builtin_splash {
            builder = builder.min_inner_size(cfg.min_width, cfg.min_height);
        }

        if let Some(icon) = self.resolve_app_icon() {
            builder = builder.icon(icon).map_err(|e| NativeError::Internal(e.to_string()))?;
        }

        let win = builder
            .build()
            .map_err(|e| NativeError::Internal(format!("failed to create window: {e}")))?;

        #[cfg(target_os = "linux")]
        if use_linux_csd_shadow {
            apply_linux_frameless_csd_shadow(&win);
            let _ = win.show();
            let _ = win.set_focus();
        }

        let host_for_events = self.clone();
        let last_maximized = AtomicBool::new(false);
        win.on_window_event(move |event| match event {
            WindowEvent::CloseRequested { api, .. } => {
                if !host_for_events.manifest.window.frame
                    && host_for_events.form_ready.load(Ordering::SeqCst)
                    && !host_for_events.explicit_quit.load(Ordering::SeqCst)
                    && !host_for_events.close_allowed.load(Ordering::SeqCst)
                {
                    api.prevent_close();
                    host_for_events.emit_event("window.closeRequested", &json!(true));
                }
            }
            WindowEvent::Resized(_) => {
                if let Some(w) = host_for_events.app.get_webview_window(MAIN_WINDOW_LABEL) {
                    let is_max = w.is_maximized().unwrap_or(false);
                    if last_maximized.swap(is_max, Ordering::SeqCst) != is_max {
                        let ev = if is_max { "window.maximize" } else { "window.unmaximize" };
                        host_for_events.emit_event(ev, &json!(true));
                    }
                }
            }
            WindowEvent::Destroyed => {
                // Reclaim all WebView-owned handles when the window is destroyed (headless mode).
                let leaked = host_for_events.services.sessions.clear_webview_sessions();
                host_for_events.services.release_handles(leaked);
                if host_for_events.explicit_quit.load(Ordering::SeqCst) {
                    host_for_events.app.exit(0);
                }
            }
            WindowEvent::DragDrop(DragDropEvent::Drop { paths, .. }) => {
                host_for_events.queue_open_files("drop", paths.clone());
            }
            _ => {}
        });

        Ok(())
    }

    /// Resize the main window and optionally center it on the active monitor's work area.
    /// On Linux Wayland, compositors ignore `set_position`/`center` on already-mapped windows,
    /// so centering after a size jump (e.g. splash -> main Form) unmaps, resizes, and remaps
    /// the window so the compositor places the new size dead center.
    pub async fn resize_window(&self, width: f64, height: f64, center: bool) -> NativeResult<()> {
        let Some(win) = self.app.get_webview_window(MAIN_WINDOW_LABEL) else {
            return Ok(());
        };
        let cfg = &self.manifest.window;
        self.form_ready.store(true, Ordering::SeqCst);

        #[cfg(target_os = "linux")]
        let is_wayland = std::env::var_os("WAYLAND_DISPLAY").is_some()
            && std::env::var("GDK_BACKEND").ok().as_deref() != Some("x11");
        #[cfg(not(target_os = "linux"))]
        let is_wayland = false;

        if center && is_wayland {
            let _ = win.hide();
            let _ = win.set_resizable(cfg.resizable);
            win.set_size(tauri::LogicalSize::new(width, height))
                .map_err(|e| NativeError::Internal(e.to_string()))?;
            tokio::time::sleep(std::time::Duration::from_millis(30)).await;
            let _ = win.show();
            let _ = win.set_focus();
            return Ok(());
        }

        let _ = win.set_resizable(cfg.resizable);
        win.set_size(tauri::LogicalSize::new(width, height))
            .map_err(|e| NativeError::Internal(e.to_string()))?;

        if center {
            let monitor = win
                .current_monitor()
                .ok()
                .flatten()
                .or_else(|| win.primary_monitor().ok().flatten());
            if let Some(m) = monitor {
                let scale = m.scale_factor();
                let area = m.work_area();
                let phys_w = (width * scale).round() as i32;
                let phys_h = (height * scale).round() as i32;
                let x = area.position.x + ((area.size.width as i32 - phys_w) / 2).max(0);
                let y = area.position.y + ((area.size.height as i32 - phys_h) / 2).max(0);
                let _ = win.set_position(tauri::PhysicalPosition::new(x, y));
            } else {
                let _ = win.center();
            }
        }
        Ok(())
    }

    /// Transition from compact splash dimensions to the configured main window dimensions.
    pub async fn enter_main_window(&self) -> NativeResult<()> {
        let Some(win) = self.app.get_webview_window(MAIN_WINDOW_LABEL) else {
            return Ok(());
        };
        let cfg = &self.manifest.window;
        if cfg.min_width > 0.0 && cfg.min_height > 0.0 {
            let _ = win.set_min_size(Some(tauri::LogicalSize::new(cfg.min_width, cfg.min_height)));
        }
        self.resize_window(cfg.width, cfg.height, true).await
    }

    /// Begin native OS window dragging for the main frameless window.
    pub fn start_window_dragging(&self) -> NativeResult<()> {
        if let Some(win) = self.app.get_webview_window(MAIN_WINDOW_LABEL) {
            win.start_dragging()
                .map_err(|e| NativeError::Internal(e.to_string()))?;
            #[cfg(target_os = "linux")]
            {
                let win_release = win.clone();
                tauri::async_runtime::spawn(async move {
                    tokio::time::sleep(std::time::Duration::from_millis(15)).await;
                    release_linux_webview_pointer(&win_release);
                });
            }
        }
        Ok(())
    }

    /// Close the main WebView window. When `quitOnClose` is false, destroys WebView and keeps Rust alive.
    pub fn close_window(&self) -> NativeResult<()> {
        self.close_allowed.store(true, Ordering::SeqCst);
        if let Some(win) = self.app.get_webview_window(MAIN_WINDOW_LABEL) {
            win.close()
                .map_err(|e| NativeError::Internal(e.to_string()))?;
        }
        Ok(())
    }

    /// Exit the entire native process cleanly, letting the WebView tear down before exiting.
    pub fn quit(&self) {
        if self.explicit_quit.swap(true, Ordering::SeqCst) {
            return;
        }
        self.services.mcp.stop();
        let leaked = self.services.sessions.clear_webview_sessions();
        self.services.release_handles(leaked);

        if let Some(win) = self.app.get_webview_window(MAIN_WINDOW_LABEL) {
            let app_fallback = self.app.clone();
            let _ = win.close();
            // Fallback exit in case the platform does not emit Destroyed promptly.
            tauri::async_runtime::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                app_fallback.exit(0);
            });
        } else {
            self.app.exit(0);
        }
    }

    /// Create or update the system tray tooltip and dynamic menu.
    pub fn update_tray(
        &self,
        tooltip: Option<String>,
        menu_items: Option<Vec<TrayMenuItemConfig>>,
    ) -> NativeResult<()> {
        if let Some(tray) = self.app.tray_by_id(TRAY_ID) {
            if let Some(tip) = tooltip {
                tray.set_tooltip(Some(tip))
                    .map_err(|e| NativeError::Internal(e.to_string()))?;
            }
            if let Some(items) = menu_items {
                let menu = build_tray_menu(&self.app, &items)?;
                tray.set_menu(Some(menu))
                    .map_err(|e| NativeError::Internal(e.to_string()))?;
            }
            return Ok(());
        }

        let cfg = TrayConfig {
            enabled: true,
            tooltip: tooltip.or_else(|| Some(self.manifest.name.clone())),
            menu: menu_items.unwrap_or_default(),
        };
        init_tray(self, &cfg)
    }
}

/// Build the initial OS system tray icon and wire click / menu events.
pub fn init_tray(host: &HostHandle, cfg: &TrayConfig) -> NativeResult<()> {
    let items = if cfg.menu.is_empty() {
        default_tray_menu(&host.manifest.name)
    } else {
        cfg.menu.clone()
    };
    let menu = build_tray_menu(&host.app, &items)?;
    let tip = cfg
        .tooltip
        .clone()
        .unwrap_or_else(|| host.manifest.name.clone());

    let host_for_menu = host.clone();
    let host_for_click = host.clone();

    let mut builder = TrayIconBuilder::with_id(TRAY_ID)
        .menu(&menu)
        .tooltip(&tip)
        .show_menu_on_left_click(false)
        .on_menu_event(move |_app, event| {
            let id = event.id().as_ref().to_string();
            match id.as_str() {
                "__cg_show__" => {
                    let _ = host_for_menu.open_or_focus_window();
                }
                "__cg_quit__" => {
                    host_for_menu.quit();
                }
                _ => {
                    host_for_menu.emit_event("tray.menu", &json!({ "id": id }));
                }
            }
        })
        .on_tray_icon_event(move |_tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                let _ = host_for_click.open_or_focus_window();
                host_for_click.emit_event("tray.click", &json!({ "button": "left" }));
            }
        });

    if let Some(icon) = host.resolve_app_icon() {
        builder = builder.icon(icon);
    }

    builder
        .build(&host.app)
        .map_err(|e| NativeError::Internal(format!("failed to create tray icon: {e}")))?;

    Ok(())
}

fn default_tray_menu(app_name: &str) -> Vec<TrayMenuItemConfig> {
    vec![
        TrayMenuItemConfig {
            id: "__cg_show__".into(),
            label: format!("Open {app_name}"),
            disabled: false,
            checked: None,
            separator: false,
        },
        TrayMenuItemConfig {
            id: "__cg_sep__".into(),
            label: String::new(),
            disabled: false,
            checked: None,
            separator: true,
        },
        TrayMenuItemConfig {
            id: "__cg_quit__".into(),
            label: "Quit".into(),
            disabled: false,
            checked: None,
            separator: false,
        },
    ]
}

fn build_tray_menu(
    app: &AppHandle,
    items: &[TrayMenuItemConfig],
) -> NativeResult<Menu<tauri::Wry>> {
    let mut builder = MenuBuilder::new(app);
    for item in items {
        if item.separator {
            builder = builder.separator();
            continue;
        }
        if let Some(checked) = item.checked {
            let entry = CheckMenuItemBuilder::with_id(&item.id, &item.label)
                .checked(checked)
                .enabled(!item.disabled)
                .build(app)
                .map_err(|e| NativeError::Internal(e.to_string()))?;
            builder = builder.item(&entry);
        } else {
            let entry = MenuItemBuilder::with_id(&item.id, &item.label)
                .enabled(!item.disabled)
                .build(app)
                .map_err(|e| NativeError::Internal(e.to_string()))?;
            builder = builder.item(&entry);
        }
    }
    builder
        .build()
        .map_err(|e| NativeError::Internal(e.to_string()))
}

/// Attach a 0px hidden titlebar widget to an unrealized Linux `GtkWindow` so GTK3 enters CSD mode
/// (drawing native compositor shadows & resize grips on Wayland/Ubuntu) without rendering any OS
/// titlebar. Zeroes the CSD `decoration` corner radius so square WebKitGTK corners align cleanly
/// with the native shadow frame. Falls back to `set_decorated(false)` if already realized.
#[cfg(target_os = "linux")]
fn apply_linux_frameless_csd_shadow(win: &tauri::WebviewWindow) {
    use gtk::prelude::*;
    use std::sync::Once;

    static CSD_CSS_INIT: Once = Once::new();

    let Ok(gtk_win) = win.gtk_window() else {
        return;
    };
    if gtk_win.is_realized() {
        tracing::warn!(
            "Linux GtkWindow already realized before CSD setup; falling back to undecorated mode"
        );
        gtk_win.set_decorated(false);
        return;
    }

    gtk_win.style_context().add_class("cg-frameless-csd");
    if let Some(screen) = WidgetExt::screen(&gtk_win) {
        CSD_CSS_INIT.call_once(|| {
            let provider = gtk::CssProvider::new();
            let _ = provider.load_from_data(
                b"window.cg-frameless-csd,
window.cg-frameless-csd.background,
window.cg-frameless-csd.csd,
window.cg-frameless-csd decoration,
window.cg-frameless-csd.csd decoration {
    border-radius: 0;
}
window.cg-frameless-csd .titlebar {
    min-height: 0;
    min-width: 0;
    padding: 0;
    margin: 0;
    border: none;
    background: transparent;
    box-shadow: none;
}",
            );
            gtk::StyleContext::add_provider_for_screen(
                &screen,
                &provider,
                gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
            );
        });
    }

    let empty_titlebar = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    empty_titlebar.set_no_show_all(true);
    empty_titlebar.hide();
    gtk_win.set_titlebar(Some(&empty_titlebar));
}

/// Best-effort conversion of common CSS background color notations (`#hex`, `rgb(...)`, `hsl(...)`,
/// `oklch(...)`) into an opaque `tauri::window::Color` for native WebView surface pre-fill.
fn parse_css_color(raw: &str) -> Option<tauri::window::Color> {
    let s = raw.trim().to_ascii_lowercase();
    if let Some(hex) = s.strip_prefix('#') {
        if hex.len() == 3 {
            let r = u8::from_str_radix(&hex[0..1], 16).ok()? * 17;
            let g = u8::from_str_radix(&hex[1..2], 16).ok()? * 17;
            let b = u8::from_str_radix(&hex[2..3], 16).ok()? * 17;
            return Some(tauri::window::Color(r, g, b, 255));
        }
        if hex.len() >= 6 {
            let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
            let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
            let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
            return Some(tauri::window::Color(r, g, b, 255));
        }
        return None;
    }
    if let Some(inner) = s.strip_prefix("rgb(").and_then(|v| v.strip_suffix(')')) {
        let parts: Vec<f64> = inner
            .split(|c: char| c == ',' || c.is_whitespace())
            .filter(|t| !t.is_empty())
            .filter_map(|t| t.trim_end_matches('%').parse::<f64>().ok())
            .collect();
        if parts.len() >= 3 {
            return Some(tauri::window::Color(
                parts[0].clamp(0.0, 255.0).round() as u8,
                parts[1].clamp(0.0, 255.0).round() as u8,
                parts[2].clamp(0.0, 255.0).round() as u8,
                255,
            ));
        }
        return None;
    }
    if let Some(inner) = s.strip_prefix("hsl(").and_then(|v| v.strip_suffix(')')) {
        let parts: Vec<f64> = inner
            .split(|c: char| c == ',' || c.is_whitespace())
            .filter(|t| !t.is_empty())
            .filter_map(|t| t.trim_end_matches("deg").trim_end_matches('%').parse::<f64>().ok())
            .collect();
        if parts.len() >= 3 {
            let h = ((parts[0] % 360.0) + 360.0) % 360.0;
            let sat = (parts[1] / 100.0).clamp(0.0, 1.0);
            let light = (parts[2] / 100.0).clamp(0.0, 1.0);
            let c = (1.0 - (2.0 * light - 1.0).abs()) * sat;
            let x = c * (1.0 - ((h / 60.0) % 2.0 - 1.0).abs());
            let m = light - c / 2.0;
            let (r1, g1, b1) = match h as u32 {
                0..=59 => (c, x, 0.0),
                60..=119 => (x, c, 0.0),
                120..=179 => (0.0, c, x),
                180..=239 => (0.0, x, c),
                240..=299 => (x, 0.0, c),
                _ => (c, 0.0, x),
            };
            return Some(tauri::window::Color(
                ((r1 + m) * 255.0).clamp(0.0, 255.0).round() as u8,
                ((g1 + m) * 255.0).clamp(0.0, 255.0).round() as u8,
                ((b1 + m) * 255.0).clamp(0.0, 255.0).round() as u8,
                255,
            ));
        }
        return None;
    }
    if let Some(inner) = s.strip_prefix("oklch(").and_then(|v| v.strip_suffix(')')) {
        let raw_parts: Vec<&str> = inner
            .split(|c: char| c == ',' || c == '/' || c.is_whitespace())
            .filter(|t| !t.is_empty())
            .collect();
        if raw_parts.len() >= 3 {
            let l = if let Some(p) = raw_parts[0].strip_suffix('%') {
                p.parse::<f64>().ok()? / 100.0
            } else {
                raw_parts[0].parse::<f64>().ok()?
            };
            let c = raw_parts[1].parse::<f64>().ok()?;
            let h_rad = raw_parts[2].trim_end_matches("deg").parse::<f64>().ok()?.to_radians();
            let a = c * h_rad.cos();
            let b_ok = c * h_rad.sin();
            let l_ = l + 0.396_337_777_4 * a + 0.215_803_757_3 * b_ok;
            let m_ = l - 0.105_561_345_8 * a - 0.063_854_172_8 * b_ok;
            let s_ = l - 0.089_484_177_5 * a - 1.291_485_548_0 * b_ok;
            let l3 = l_ * l_ * l_;
            let m3 = m_ * m_ * m_;
            let s3 = s_ * s_ * s_;
            let to_srgb = |lin: f64| -> u8 {
                let clamped = lin.clamp(0.0, 1.0);
                let v = if clamped <= 0.003_130_8 {
                    12.92 * clamped
                } else {
                    1.055 * clamped.powf(1.0 / 2.4) - 0.055
                };
                (v * 255.0).clamp(0.0, 255.0).round() as u8
            };
            let r = to_srgb(4.076_741_662_1 * l3 - 3.307_711_591_3 * m3 + 0.230_969_929_2 * s3);
            let g = to_srgb(-1.268_438_004_6 * l3 + 2.609_757_401_1 * m3 - 0.341_319_396_5 * s3);
            let b = to_srgb(-0.004_196_086_3 * l3 - 0.703_418_614_7 * m3 + 1.707_614_701_0 * s3);
            return Some(tauri::window::Color(r, g, b, 255));
        }
    }
    None
}

/// On Linux Wayland/GTK3, `gtk_window_begin_move_drag` hands pointer grab to the compositor so
/// WebKitGTK never receives `GDK_BUTTON_RELEASE`, causing the next click on any button to be
/// swallowed while WebKit resets its stuck button state. Sending a synthetic off-element
/// `ButtonRelease` directly to the `WebKitWebView` widget clears that state without interrupting
/// the active compositor drag.
#[cfg(target_os = "linux")]
fn release_linux_webview_pointer(win: &tauri::WebviewWindow) {
    use gtk::gdk;
    use gtk::glib::translate::ToGlibPtr;
    use gtk::prelude::*;

    let _ = win.with_webview(|wv| {
        let webview = wv.inner();
        let Some(gdk_win) = webview.window() else {
            return;
        };
        let mut ev = gdk::Event::new(gdk::EventType::ButtonRelease);
        if let Some(pointer) = gdk_win
            .display()
            .default_seat()
            .and_then(|seat| seat.pointer())
        {
            ev.set_device(Some(&pointer));
        }
        if let Ok(mut btn) = ev.downcast::<gdk::EventButton>() {
            {
                let raw = btn.as_mut();
                raw.window = gdk_win.to_glib_full();
                raw.send_event = 1;
                raw.time = gdk::ffi::GDK_CURRENT_TIME as u32;
                raw.x = -1.0;
                raw.y = -1.0;
                raw.button = 1;
                raw.state = gdk::ModifierType::BUTTON1_MASK.bits();
            }
            webview.event(&btn);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_css_splash_colors() {
        assert_eq!(parse_css_color("#ff6600"), Some(tauri::window::Color(255, 102, 0, 255)));
        assert_eq!(parse_css_color("#0f8"), Some(tauri::window::Color(0, 255, 136, 255)));
        assert_eq!(parse_css_color("rgb(10, 20, 30)"), Some(tauri::window::Color(10, 20, 30, 255)));
        assert!(parse_css_color("hsl(167, 62%, 54%)").is_some());
        assert!(parse_css_color("oklch(.7 .2 43)").is_some());
    }
}
