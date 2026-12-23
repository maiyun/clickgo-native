# ClickGo Native

<p align="center"><img src="https://raw.githubusercontent.com/maiyun/clickgo-native/master/crates/clickgo-native/assets/icon.png" width="100" height="100" alt="ClickGo Native"></p>
<p align="center">
    <a href="https://github.com/maiyun/clickgo-native/blob/master/LICENSE">
        <img alt="License" src="https://img.shields.io/github/license/maiyun/clickgo-native?color=blue" />
    </a>
    <a href="https://crates.io/crates/clickgo-native">
        <img alt="Crates.io" src="https://img.shields.io/crates/v/clickgo-native?color=brightgreen" />
    </a>
    <a href="https://github.com/maiyun/clickgo-native/releases">
        <img alt="GitHub releases" src="https://img.shields.io/github/v/release/maiyun/clickgo-native?color=brightgreen&logo=github" />
    </a>
    <a href="https://github.com/maiyun/clickgo-native/issues">
        <img alt="GitHub issues" src="https://img.shields.io/github/issues/maiyun/clickgo-native?color=blue&logo=github" />
    </a>
</p>

[简体中文](./doc/README.sc.md)

Run [ClickGo](https://github.com/maiyun/clickgo) applications natively on Windows, macOS, and Linux, powered by Rust and Tauri.

## Two Ways to Build Desktop Apps

### 1. Standard ClickGo Apps (No Rust Required)

If your app is built purely with ClickGo (`.cga`), you do not need to install Rust. Add a `manifest.json` alongside your app and use [ClickGo Compiler](https://github.com/maiyun/clickgo-compiler) to run or package it directly:

```sh
npm i clickgo-compiler -g

# Run directly
clickgo --run .

# Build installers for target platforms
clickgo --native --platform linux --format deb,tar.gz
clickgo --native --platform win --format zip,nsis
clickgo --native --platform mac --arch arm64 --format dmg,zip
```

**`manifest.json` example:**

```json
{
    "id": "net.example.myapp",
    "name": "My ClickGo App",
    "version": "1.0.0",
    "app": "app.cga",
    "clickgo": {
        "version": "10.0.0"
    },
    "window": {
        "width": 1120,
        "height": 740,
        "frame": false,
        "quitOnClose": true
    },
    "tray": {
        "enabled": false
    },
    "permissions": [
        "window.*",
        "system.*",
        "storage.app",
        "db.app",
        "update.*",
        {
            "allow": "fs.*",
            "scope": {
                "paths": ["$APP_DATA/**", "$DOCUMENTS/**"],
                "deny": ["**/.env", "**/.ssh/**"]
            }
        }
    ],
    "pregrant": "all",
    "update": {
        "enabled": false,
        "endpoint": "https://github.com/OWNER/REPO/releases/latest/download/latest.json"
    },
    "build": {
        "outDir": "release",
        "icon": "./icon.png",
        "shellVersion": "x.x.x",
        "description": "My ClickGo desktop application",
        "author": "Author <dev@example.com>",
        "categories": ["Utility"]
    }
}
```

ClickGo Native manages the entry page automatically, rendering a built-in frameless splash screen using your app name, splash logo (`window.splashLogo`, falling back to the main app icon), and background color before handing over to your ClickGo `Form`.

### 2. Custom Rust Desktop Apps

When your software needs headless background services (such as folder sync after the window is closed), native hardware integrations, or custom business commands, add `clickgo-native` to your Rust project:

```toml
[dependencies]
clickgo-native = "4"
serde_json = "1"
tauri = { version = "2", features = ["tray-icon", "image-png"] }

[build-dependencies]
tauri-build = "2"
```

```rust
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use clickgo_native::ClickGoApp;
use serde_json::json;

fn main() {
    ClickGoApp::builder()
        .on_setup(|host| {
            // Start headless background tasks or register MCP tools here.
            // They continue running when `window.quitOnClose` is false.
            let _ = host;
            Ok(())
        })
        .command("ext.sync.status")
        .public()
        .handle(|_ctx, _payload| async move {
            Ok(json!({ "status": "idle" }))
        })
        .command("ext.sync.start")
        .require("ext.sync.control")
        .handle(|ctx, _payload| async move {
            ctx.emit("ext.sync.changed", &json!({ "running": true }));
            Ok(json!(true))
        })
        .run(tauri::generate_context!())
        .expect("failed to launch application");
}
```

Then run or package with `clickgo --run .` / `clickgo --native .` (or `cargo run` / `cargo build --release`).

## Features

- **Window & Tray**: Frameless window controls, dynamic system tray tooltip and menu, single-instance focus, file associations, drag-and-drop file open, and optional background persistence when the window closes (`quitOnClose: false`).
- **Permissions**: Host-level permission ceiling (`manifest.json`), dot-separated wildcards (`fs.*`, `net.http.*`, `root`), scoped path/URL/host/resource rules with `deny` precedence, interactive approval dialogs, and implicit single-path grants from OS file pickers and drops.
- **Local IO & Data**: Async file operations, chunked read/write, BLAKE3/SHA-256 streaming hashes, debounced directory watching, app-isolated JSON storage, OS keyring secrets, and bundled SQLite.
- **Networking**: CORS-free HTTP requests, streaming file uploads/downloads with progress and cancellation, WebSockets with custom headers, and TCP clients/listeners.
- **Local MCP & Updates**: Built-in loopback Streamable HTTP MCP server for AI agents and SHA-256 verified software updates.

## Software Updates & `.cga` Hot Updates

Set `update.enabled: true` and point `update.endpoint` to an HTTPS `latest.json` hosted on GitHub Releases (`https://github.com/<owner>/<repo>/releases/latest/download/latest.json`) or a CDN (`{platform}` and `{arch}` placeholders are also supported):

```json
{
    "version": "1.1.0",
    "notes": "Release notes",
    "platforms": {
        "win-x64":              { "url": "https://.../app-1.1.0-win-x64-setup.exe", "sha256": "<64-hex>" },
        "win-arm64":            { "url": "https://.../app-1.1.0-win-arm64-setup.exe", "sha256": "<64-hex>" },
        "mac-arm64":            { "url": "https://.../app-1.1.0-mac-arm64.dmg", "sha256": "<64-hex>" },
        "mac-x64":              { "url": "https://.../app-1.1.0-mac-x64.dmg", "sha256": "<64-hex>" },
        "linux-x64":            { "url": "https://.../app-1.1.0-linux-x64.AppImage", "sha256": "<64-hex>" },
        "linux-x64-deb":        { "url": "https://.../app_1.1.0_amd64.deb", "sha256": "<64-hex>" },
        "linux-x64-appimage":   { "url": "https://.../app-1.1.0-linux-x64.AppImage", "sha256": "<64-hex>" },
        "linux-arm64":          { "url": "https://.../app-1.1.0-linux-arm64.AppImage", "sha256": "<64-hex>" },
        "linux-arm64-deb":      { "url": "https://.../app_1.1.0_arm64.deb", "sha256": "<64-hex>" },
        "linux-arm64-appimage": { "url": "https://.../app-1.1.0-linux-arm64.AppImage", "sha256": "<64-hex>" }
    },
    "cga": {
        "version": "1.1.1",
        "url": "https://.../app.cga",
        "sha256": "<64-hex>"
    }
}
```

- **Full desktop package (`version` + `platforms`)**: compared against `manifest.json`'s `version`. Whenever `version` is newer and a matching platform installer exists, `clickgo.native.checkUpdates()` / `downloadUpdate()` / `installUpdate()` takes precedence, verifies SHA-256, and installs/launches the update. On Linux, the host automatically matches the running package format (`linux-{arch}-deb` for `/usr/` `.deb` installs and `linux-{arch}-appimage` with atomic in-place `$APPIMAGE` replacement for AppImage installs, falling back to `linux-{arch}`).
- **Frontend `.cga` hot update (`cga.version` + `cga.url`)**: only triggered when the top-level desktop `version` stays unchanged and `cga.version` is newer. Keep `version` at the current desktop release and bump only `cga` when publishing a `.cga`-only hot update; the host verifies SHA-256, writes to the user data overlay, and reloads the window without modifying the installation directory.

## Running the Example

```sh
# Run headless core tests
cargo test -p clickgo-native-core

# Launch the interactive desktop demo (custom Rust host)
cargo run -p clickgo-native-demo

# Launch any app directory directly with the universal shell
cargo run -p clickgo-native-shell -- --app-dir ./examples/demo/web
```

## License

Published under the [Apache-2.0](./LICENSE) license.
