# ClickGo Native v4（Rust + Tauri 2）

ClickGo Native v4 彻底告别 Electron，采用纯 Rust + Tauri v2 重构为**同源单内核、双形态分发**的桌面宿主：

- **`crates/clickgo-native-core`**：无 GUI 依赖的纯 Rust 核心工具库与权限引擎（点分通配 + JSON Scope 约束 + `root`、不可伪造会话令牌、长连接句柄归属校验与自动回收、FS/分片读写/Hash、防抖文件监听、按 `appId` 隔离的 Storage/Keyring/SQLite、HTTP/流式传输/WebSocket/TCP、本地 MCP 服务）。
- **`crates/clickgo-native`**：Tauri v2 宿主库，提供 `ClickGoApp::builder()`、仅监听本机回环的只读静态服务与 256-bit 密钥鉴权桥接（`window.__CLICKGO_HOST__`，支持任务定向事件隔离，不暴露 `__TAURI__`）、动态系统托盘与无窗口后台常驻（`quitOnClose: false` 关闭窗口即销毁 WebView 释放内存，后台 Rust 与 MCP 持续运行），以及自定义 Rust 命令注册（`ext.<ns>.<action>`）。
- **`crates/clickgo-native-shell`**：官方预编译通用免 Rust 壳二进制，纯前端 `.cga` 应用无需安装 Rust 工具链即可打包。
- **`examples/demo`**：加载真实编译产物 `app.cga` 的交互式桌面 Demo，展示高权限与受限插件双会话对比、动态审批弹窗、选文件隐式授权、无窗托盘后台、SQLite 隔离、文件监听、TCP 回环、本地 MCP 与自定义 Rust 扩展。

## 快速运行

```sh
# 运行核心库单元测试（无需图形库）
cargo test -p clickgo-native-core

# 启动真实 .cga 综合桌面 Demo（Linux 需先安装 Tauri v2 系统开发库）
cargo run -p clickgo-native-demo

# 使用通用免 Rust 壳直接加载应用目录
cargo run -p clickgo-native-shell -- --app-dir ./examples/demo/web
```
