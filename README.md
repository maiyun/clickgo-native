# ClickGo Native (v4 - Rust + Tauri 2)

[简体中文](./doc/README.sc.md)

ClickGo Native v4 is a ground-up Rust + Tauri v2 desktop host for ClickGo (`.cga`) applications.

## Architecture

- **`crates/clickgo-native-core`**: Pure Rust headless primitives with zero GUI dependency — fine-grained permission engine (dot-separated wildcards + scoped JSON rules + `root`), session registry with handle ownership enforcement and automatic cleanup, FS/chunked IO/BLAKE3+SHA256 hash, debounced FS watcher, isolated JSON storage & OS keyring secrets, bundled WAL SQLite, CORS-free HTTP + disk-streaming upload/download, WebSocket, TCP, and loopback Streamable HTTP MCP server.
- **`crates/clickgo-native`**: Tauri v2 desktop host library providing `ClickGoApp::builder()`, a loopback-only read-only asset server (`http://127.0.0.1:<port>`) with authenticated `/__cg_host/invoke` bridge (`window.__CLICKGO_HOST__`, task-scoped event routing, no `__TAURI__` exposure), dynamic system tray & headless window lifecycle (`quitOnClose: false` destroys the WebView while keeping Rust tasks & MCP alive), and declarative/scoped custom Rust command registration (`ext.<ns>.<action>`).
- **`crates/clickgo-native-shell`**: Prebuilt universal Rust runtime shell for packaging `.cga` apps without installing a Rust toolchain.
- **`examples/demo`**: Interactive desktop demo running an actual compiled ClickGo `.cga` package (`examples/demo/web/app.cga`), showcasing multi-session permissions, dynamic approval prompts, user-picked implicit file grants, headless Rust daemon + tray persistence, SQLite isolation, FS watcher, TCP loopback, MCP, and custom `ext.demo.*` Rust extensions.

## Quick Start

```sh
# 1. Run core unit tests (no GUI libs required)
cargo test -p clickgo-native-core

# 2. Run the interactive desktop demo with real ClickGo .cga (requires Tauri v2 OS deps)
cargo run -p clickgo-native-demo

# 3. Run the universal zero-Rust shell against any app directory with manifest.json
cargo run -p clickgo-native-shell -- --app-dir ./examples/demo/web
```

## License

Apache-2.0. See [LICENSE](./LICENSE).
