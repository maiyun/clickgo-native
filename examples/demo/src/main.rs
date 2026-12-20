#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use clickgo_native::core::error::NativeError;
use clickgo_native::core::mcp::McpToolSpec;
use clickgo_native::ClickGoApp;
use serde::Deserialize;
use serde_json::{Value, json};

#[derive(Default)]
struct DemoDaemonState {
    ticks: AtomicU64,
    sync_enabled: AtomicBool,
    bound_buckets: Mutex<Vec<String>>,
}

fn main() {
    let resolved = clickgo_native::resolve_default_web_root();
    let web_root = if resolved.join("manifest.json").exists() {
        resolved
    } else {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("web")
    };
    let daemon = Arc::new(DemoDaemonState {
        ticks: AtomicU64::new(0),
        sync_enabled: AtomicBool::new(true),
        bound_buckets: Mutex::new(Vec::new()),
    });

    let daemon_setup = Arc::clone(&daemon);
    let daemon_status = Arc::clone(&daemon);
    let daemon_toggle = Arc::clone(&daemon);
    let daemon_bucket = Arc::clone(&daemon);

    let mut app = ClickGoApp::builder()
        .web_root(web_root)
        // Custom Rust headless background loop + local MCP server:
        // Keeps running even after the WebView window is closed!
        .on_setup(move |host| {
            let daemon_bg = Arc::clone(&daemon_setup);
            let host_bg = host.clone();
            tauri::async_runtime::spawn(async move {
                let mut interval = tokio::time::interval(std::time::Duration::from_secs(1));
                loop {
                    interval.tick().await;
                    let sync_on = daemon_bg.sync_enabled.load(Ordering::SeqCst);
                    let count = if sync_on {
                        daemon_bg.ticks.fetch_add(1, Ordering::SeqCst) + 1
                    } else {
                        daemon_bg.ticks.load(Ordering::SeqCst)
                    };
                    host_bg.emit_event(
                        "ext.demo.tick",
                        &json!({
                            "ticks": count,
                            "syncEnabled": sync_on
                        }),
                    );
                }
            });

            // Register a headless MCP tool backed directly by Rust daemon state.
            let daemon_mcp = Arc::clone(&daemon_setup);
            let host_mcp = host.clone();
            host.services.mcp.register_tool(McpToolSpec {
                name: "demo_daemon_status".into(),
                description: "Read the headless Rust sync daemon status even when GUI is closed".into(),
                input_schema: json!({ "type": "object", "properties": {} }),
            });
            tauri::async_runtime::spawn(async move {
                let _ = host_mcp
                    .services
                    .mcp
                    .start(
                        host_mcp.manifest.name.clone(),
                        host_mcp.manifest.version.clone(),
                        Arc::new(move |tool, _args| {
                            let d = Arc::clone(&daemon_mcp);
                            Box::pin(async move {
                                match tool.as_str() {
                                    "demo_daemon_status" => Ok(json!({
                                        "ticks": d.ticks.load(Ordering::SeqCst),
                                        "syncEnabled": d.sync_enabled.load(Ordering::SeqCst),
                                        "boundBuckets": d.bound_buckets.lock().unwrap().clone(),
                                    })),
                                    other => Err(NativeError::NotFound(format!(
                                        "unknown MCP tool `{other}`"
                                    ))),
                                }
                            })
                        }),
                    )
                    .await;
            });

            Ok(())
        })
        // 1) Public custom Rust command: any authenticated .cga task can inspect daemon status.
        .command("ext.demo.daemonStatus")
        .public()
        .handle(move |_ctx, _payload| {
            let d = Arc::clone(&daemon_status);
            async move {
                Ok(json!({
                    "ticks": d.ticks.load(Ordering::SeqCst),
                    "syncEnabled": d.sync_enabled.load(Ordering::SeqCst),
                    "boundBuckets": d.bound_buckets.lock().unwrap().clone(),
                }))
            }
        })
        // 2) Declarative permission check: requires `ext.demo.control` (or `ext.demo.*` / `root`).
        .command("ext.demo.toggleSync")
        .require("ext.demo.control")
        .handle(move |ctx, _payload| {
            let d = Arc::clone(&daemon_toggle);
            async move {
                let prev = d.sync_enabled.load(Ordering::SeqCst);
                let next = !prev;
                d.sync_enabled.store(next, Ordering::SeqCst);
                let ticks = d.ticks.load(Ordering::SeqCst);
                ctx.emit(
                    "ext.demo.tick",
                    &json!({
                        "ticks": ticks,
                        "syncEnabled": next
                    }),
                );
                let _ = ctx.host.update_tray(
                    Some(if next {
                        "ClickGo Demo - Sync Active".into()
                    } else {
                        "ClickGo Demo - Sync Paused".into()
                    }),
                    None,
                );
                Ok(json!({
                    "syncEnabled": next,
                    "changedBy": ctx.app_id(),
                }))
            }
        })
        // 3) Declarative + scoped business resource check (`scope.resources`), inspired by brapi.
        .command("ext.demo.bindBucket")
        .require("ext.demo.write")
        .handle(move |ctx, payload: Value| {
            let d = Arc::clone(&daemon_bucket);
            async move {
                #[derive(Deserialize)]
                #[serde(rename_all = "camelCase")]
                struct Req {
                    tenant_id: String,
                    bucket: String,
                }
                let req: Req = serde_json::from_value(payload)
                    .map_err(|e| NativeError::InvalidParam(e.to_string()))?;
                let resource = format!("{}/{}", req.tenant_id, req.bucket);
                ctx.auth().check_resource("ext.demo.bucket", &resource)?;

                let mut list = d.bound_buckets.lock().unwrap();
                if !list.contains(&resource) {
                    list.push(resource.clone());
                }
                Ok(json!({
                    "bound": resource,
                    "all": list.clone(),
                }))
            }
        });

    // Optional local ClickGo runtime mount for testing unreleased ClickGo builds.
    if let Ok(local_clickgo) = std::env::var("CLICKGO_LOCAL_DIR") {
        let dir = PathBuf::from(local_clickgo);
        if dir.exists() {
            app = app
                .mount("_clickgo", dir)
                .clickgo_url("./_clickgo/index.js");
        }
    }

    if let Err(err) = app.run(tauri::generate_context!()) {
        eprintln!("ClickGo Native Demo error: {err}");
        std::process::exit(1);
    }
}
