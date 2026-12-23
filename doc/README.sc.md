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

[English](../README.md)

让 [ClickGo](https://github.com/maiyun/clickgo) 应用原生运行在 Windows、macOS 与 Linux 桌面端，基于 Rust 与 Tauri 构建。

## 两种使用方式

### 1. 纯 ClickGo 前端应用（无需安装 Rust）

如果你的桌面应用完全由 ClickGo（`.cga`）编写，不需要安装 Rust 环境。只需准备一个 `manifest.json`，直接用 [ClickGo Compiler](https://github.com/maiyun/clickgo-compiler) 运行或跨平台打包即可：

```sh
npm i clickgo-compiler -g

# 直接启动运行
clickgo --run .

# 打包各平台安装包
clickgo --native --platform linux --format deb,tar.gz
clickgo --native --platform win --format zip,nsis
clickgo --native --platform mac --arch arm64 --format dmg,zip
```

**`manifest.json` 示例：**

```json
{
    "id": "net.example.myapp",
    "name": "My ClickGo App",
    "version": "1.0.0",
    "app": "app.cga",
    "clickgo": {
        "version": "10.3.0"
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
        "description": "我的 ClickGo 桌面应用",
        "author": "Author <dev@example.com>",
        "categories": ["Utility"]
    }
}
```

入口页由宿主统一托管，自动使用应用名称、启动页 Logo（`window.splashLogo`，未配置时回退到应用主图标）和背景色展示内置无边框启动页，加载完成后切换到 ClickGo 主窗体。

### 2. 自定义 Rust 桌面应用

如果应用需要无窗口后台常驻（如关闭窗口后继续执行文件夹同步）、硬件接入或自定义原生能力，可在 Rust 项目中直接引入 `clickgo-native`：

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
            // 在此启动无窗口后台任务或注册本地 MCP 工具。
            // 当 window.quitOnClose 为 false 时，关闭窗口后后台仍持续运行。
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

编写完成后同样可使用 `clickgo --run .` / `clickgo --native .`（或 `cargo run` / `cargo build --release`）运行与打包。

## 核心能力

- **窗口与系统托盘**：无边框窗体控制、动态托盘菜单与提示、单实例唤醒、文件关联与拖入打开，支持关闭窗口后后台常驻（`quitOnClose: false`）。
- **细粒度权限**：由 `manifest.json` 统一声明能力上限，支持通配（如 `fs.*`、`net.http.*`、`root`）、路径/URL/主机/业务资源作用域、显式拒绝优先、动态弹窗审批，以及系统文件选择器与拖拽带来的单路径隐式授权。
- **本地文件与数据**：异步文件读写与分片传输、BLAKE3/SHA-256 流式校验、防抖目录监听、按应用隔离的 JSON 存储、系统密钥链与内置 SQLite。
- **网络能力**：无跨域限制的 HTTP 请求、带进度与取消的流式上传下载、支持自定义请求头的 WebSocket 以及原生 TCP 客户端/监听。
- **本地 MCP 与更新**：内置本机 Streamable HTTP MCP 服务供 AI 客户端调用，支持带 SHA-256 校验的应用更新。

## 应用更新与 `.cga` 热更新

在 `manifest.json` 中开启 `update.enabled: true`，将 `update.endpoint` 指向托管在 GitHub Releases（`https://github.com/<owner>/<repo>/releases/latest/download/latest.json`）或 CDN 的 HTTPS 清单（`endpoint` 也支持 `{platform}` / `{arch}` 占位符）：

```json
{
    "version": "1.1.0",
    "notes": "更新说明",
    "platforms": {
        "win-x64":              { "url": "https://.../app-1.1.0-win-x64-setup.exe", "sha256": "<64位小写SHA256>" },
        "win-arm64":            { "url": "https://.../app-1.1.0-win-arm64-setup.exe", "sha256": "<64位小写SHA256>" },
        "mac-arm64":            { "url": "https://.../app-1.1.0-mac-arm64.dmg", "sha256": "<64位小写SHA256>" },
        "mac-x64":              { "url": "https://.../app-1.1.0-mac-x64.dmg", "sha256": "<64位小写SHA256>" },
        "linux-x64":            { "url": "https://.../app-1.1.0-linux-x64.AppImage", "sha256": "<64位小写SHA256>" },
        "linux-x64-deb":        { "url": "https://.../app_1.1.0_amd64.deb", "sha256": "<64位小写SHA256>" },
        "linux-x64-appimage":   { "url": "https://.../app-1.1.0-linux-x64.AppImage", "sha256": "<64位小写SHA256>" },
        "linux-arm64":          { "url": "https://.../app-1.1.0-linux-arm64.AppImage", "sha256": "<64位小写SHA256>" },
        "linux-arm64-deb":      { "url": "https://.../app_1.1.0_arm64.deb", "sha256": "<64位小写SHA256>" },
        "linux-arm64-appimage": { "url": "https://.../app-1.1.0-linux-arm64.AppImage", "sha256": "<64位小写SHA256>" }
    },
    "cga": {
        "version": "1.1.1",
        "url": "https://.../app.cga",
        "sha256": "<64位小写SHA256>"
    }
}
```

- **桌面整包更新（顶层 `version` + `platforms`）**：对比 `manifest.json` 的 `version`。只要顶层 `version` 更高且命中本机安装包，优先走整包更新（校验 SHA-256 后拉起系统安装包并退出）。Linux 下自动按当前安装形态匹配同格式更新包（`/usr/` 下的 `.deb` 优先取 `linux-{arch}-deb` 原地升级，`APPIMAGE` 优先取 `linux-{arch}-appimage` 并原子覆盖当前 AppImage 文件重启，均支持回退 `linux-{arch}`）。
- **纯前端 `.cga` 热更新（`cga.version` + `cga.url`）**：仅在顶层整包 `version` 保持不变、只有 `cga.version` 更高时触发。若只想热更 `.cga`，发版时保持顶层 `version` 为当前桌面壳版本、只更新 `cga` 字段即可；宿主校验 SHA-256 后写入用户数据覆盖层并刷新窗口，不修改只读安装目录。

## 运行仓库示例

```sh
# 运行核心库单元测试
cargo test -p clickgo-native-core

# 启动交互式桌面示例（自定义 Rust 宿主）
cargo run -p clickgo-native-demo

# 使用通用壳直接加载本地应用目录
cargo run -p clickgo-native-shell -- --app-dir ./examples/demo/web
```

## 许可

本库使用 [Apache-2.0](../LICENSE) 许可。
