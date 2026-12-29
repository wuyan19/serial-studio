# Serial Studio

[English](README.md) · **简体中文**

<p><img src="crates/tauri-app/icons/icon.png" width="84" alt="Serial Studio 图标"></p>

![release](https://img.shields.io/github/v/release/wuyan19/serial-studio)
![Tauri](https://img.shields.io/badge/Tauri-2.x-blue)
![Rust](https://img.shields.io/badge/Rust-2021-orange)
![React](https://img.shields.io/badge/React-18-61dafb)
![License](https://img.shields.io/badge/license-MIT-green)

**设备调试工作台 —— 串口 / SSH 终端、宏与脚本、MCP 供 AI 接入。本地桌面 / Web 浏览器 / 远程设备。基于 Tauri + Rust + React。**

Serial Studio 让你从桌面应用、局域网内任意浏览器，或由 LLM 经 MCP 驱动来调试设备——串口直连、
SSH 登录远端 Linux、或把开发板经远程设备协议级联进来，后端都是同一套 Rust 核心。多个客户端可
共享同一端口，重复交互能写成宏，端口还能标注设备别名。

<p align="center"><img src="docs/screenshot.png" width="720" alt="Serial Studio 界面截图"></p>

---

> **姊妹项目 —— [devicerack](crates/devicerack/README.zh-CN.md)。** 本仓库在一套 Rust 底座上
> 承载两个产品：Serial Studio（本 README，连接侧的串口/SSH 调试工作台）与 devicerack——
> 设备侧的网络设备管理平台（设备注册表、拓扑、独占租约、设备本体论 MCP 工具面；独立 UI
> 与桌面壳见 `ui-rack/`、`crates/devicerack-tauri/`）。

---

## ✨ 功能特性

- **多端口终端** —— 多端口并发，标签页切换或分栏并排，基于 xterm.js。
- **端口共享** —— 多窗口 / 多客户端可 attach 到同一端口。首开者配置生效，后来者加入收发。
  强制关闭可踢掉所有持有者。
- **宏** —— 步骤序列（`send` / `delay` / `expect` / `clear`），可导入 / 导出 JSON，
  跨机器分享。
- **脚本** —— 宏不够用时用 JS 写完整控制流（重试 / 分支 / 循环 / 解析）。脚本跑在已打开的端口上，传可选 port 参数即可用一个脚本驱动多个串口；声明运行时参数后，运行时弹窗收集，换参数重跑无需改代码。运行中可暂停 / 继续。
- **串口别名** —— 给端口标注所连设备，如 `GPS (COM7)`。
- **SSH 终端** —— 登录远端 Linux（服务器 / 路由器 / OpenWrt），终端与串口并列同窗；文件面板
  优先 SFTP，BusyBox / Dropbear 自动回退 SSH 兼容模式，支持浏览、预览、拖拽上传与下载。
- **远程设备级联** —— 注册远端设备（完整 serial-studio 或板上几十 KB 的 bridge），端口以
  `昵称::端口名` 汇入本机，Web UI / 脚本 / MCP 统一寻址，可多级级联。
- **三种使用形态：**
  - **本地** 桌面应用（IPC 直连，绕过网络）。
  - **Web** —— 浏览器开 `http://host:port/`，界面内嵌在二进制里。
  - **远程** —— 从桌面应用开一个远程窗口连到另一台机器的 Serial Studio。
- **MCP** —— 把端口暴露给 LLM：工具覆盖读写、搜索、状态与脚本，可用端口名
  **或别名** 寻址，远程设备端口同样直达。
- **Telnet** —— 兼容老式终端客户端。

## 🧱 架构

控制面和数据面刻意分离：

- **控制面**（Tauri IPC）—— 配置、服务生命周期、别名与宏的持久化。
- **数据面**（axum）—— WebSocket、MCP、Telnet、SSH、远程设备级联；串口侧共用
  同一套 `SerialManager` + `EventBus`。

### Crate 划分

| Crate | 职责 |
|---|---|
| `ss-core` | 串口管理器：端口占有权（acquire / release / force-close）、接收缓冲、宏执行器、QuickJS 脚本引擎（含暂停 / 继续）。纯运行时——不碰持久化、不碰 UI。 |
| `ss-server` | axum WS / MCP / Telnet / SSH / 远程设备级联 + 内嵌 SPA（`rust-embed`）。Tauri 外壳和独立二进制共用。 |
| `serial-studio`（`tauri-app`） | Tauri 外壳——服务监督 + 控制面命令。 |

## 🛠 技术栈

Tauri 2 · Rust（edition 2021，axum、serialport、tokio）· React 18 · TypeScript · Vite · xterm.js

## 📋 环境要求

- Rust（stable）
- Node.js（构建前端）
- Windows：WebView2（Win 10/11 已预装）
- 一个串口（真实或虚拟）

## 🚀 快速开始

在仓库根目录运行以下命令。根目录的 `.taurignore` 让 Tauri 默认选择 Serial Studio。
如需启动 devicerack，请进入 `crates/devicerack-tauri` 目录运行 `cargo tauri dev`。

```bash
# 安装前端依赖
npm install --prefix ui

# 构建前端和 release 二进制
cargo tauri build

# 或开发模式（前端热重载）
cargo tauri dev
```

release 产物为 `serial-studio.exe`。

## 📖 用法

- **桌面** —— 运行 `serial-studio.exe`。
- **Web / 浏览器** —— 应用启动一个服务（WS `18700`、Telnet `18701`）。局域网内任意机器
  开 `http://<host>:18700/`，界面由二进制直接提供。
- **远程窗口** —— 从桌面应用里开一个远程窗口，连接另一台 Serial Studio 主机。
- **Headless** —— `serial-studio.exe --no-gui` 只跑后台服务（无窗口）。

> **首次运行（未签名构建）：** release 暂未做代码签名。
> - **macOS** —— 会被 Gatekeeper 拦截。拖进 `/Applications` 后去掉隔离标记：
>   ```bash
>   xattr -dr com.apple.quarantine "/Applications/Serial Studio.app"
>   ```
> - **Windows** —— SmartScreen 提示，点「更多信息 → 仍要运行」。

> **关于更新：** Windows 与 Linux 版本支持应用内自动更新（帮助 → 关于 → 检查更新）。
> **macOS 不支持自动更新** —— 未经 Apple 公证的 app 自更新替换后会被 Gatekeeper 再次拦截，
> 请到 [Releases](https://github.com/wuyan19/serial-studio/releases) 页手动下载新 `.dmg`。

### Linux Server 无头升级

首次使用时，从 [Releases](https://github.com/wuyan19/serial-studio/releases) 下载支持以下参数的 AppImage，使用固定文件名并添加执行权限。v0.24.1 及更早的版本需要先手动升级一次。

```bash
./serial-studio.AppImage --check-update          # 仅检查版本
./serial-studio.AppImage --update                # 原地升级后退出
./serial-studio.AppImage --no-gui --auto-update  # 启动前检查一次，随后运行后台服务
```

更新会先访问 GitHub，失败后尝试镜像。程序校验签名、版本和架构后才替换原文件，运行用户需要对所在目录有写权限。手动升级失败时返回非零退出码。已有进程仍运行原版本，重启服务后生效。

systemd 可使用 `ExecStart=/opt/serial-studio/serial-studio.AppImage --no-gui --auto-update`。启动时若更新成功，会直接运行新版；检查、下载或验签失败则继续运行当前版本。若不希望网络请求延迟服务启动，只使用 `--no-gui`，在维护时手动升级并重启。

## ⚙️ 配置

运行时配置放在二进制同目录：

| 文件 | 内容 |
|---|---|
| `settings.json` | 服务监听地址 / 端口、`enable_scripting` 等开关 |
| `ports.json` | 端口元数据（别名等） |
| `macros.json` | 宏 |
| `scripts.json` | 脚本库 |
| `remotes.json` | 远程服务连接 |
| `device-links.json` | 桌面设备名称与 SSH、远程服务的关联 |
| `groups.json` | 端口分组 |
| `ssh_hosts.json` / `ssh_known_hosts.json` | SSH 主机与指纹 |

## 🤖 MCP

`POST /mcp` 使用 JSON-RPC。通过 `tools/list` 查看端口开关、读写、搜索、脚本和凭据代用工具。端口可以使用名称或别名。

桌面端点击齿轮上方的地球图标打开「设备与连接」。每台主机支持多个 SSH 登录和一个远程服务。通过「使用已有配置」选择同机连接，跨主机入口请使用分组。相同地址不会自动合并。解除关联不会断开连接或更改端口键。详见[设备与连接](docs/window-layout.md#设备与连接)。

SSH 设备支持引用本机 `~/.ssh/config` 或导入为手动配置。Windows 桌面端在 SSH 设备编辑页选择登录、私钥解密和 sudo 密码，统一由「设置 → 密码管理」按用途管理。仅开启交互式代填的密码可由 MCP 申请使用。Agent 使用 `port_open` 登录已登记的端点，通过 `auth_actions`、`auth_run`、`auth_status` 请求审批和查询提权结果。请勿在聊天、脚本或工具参数中传入密码。「设置」→「密码管理」支持全局密码及每条密码独立确认。本机串口、WSS 远程公开串口和 SSH 共用 `credential_list`、`credential_request`、`credential_status`、`credential_cancel`。未验证 MCP 客户端默认不可查看列表且每次使用都要确认。可分别开启列表查询及直接使用免确认密码。未保存的密码可在桌面临时输入或保存。仅向可信程序和节点代填。详见[凭据代用说明](docs/agent-credentials.md)。

两个 prompt：`serial_usage_guide`（工具面工作流）与 `serial_script_guide`（脚本 API 与约束）。

### 从 Claude Code 接入

```bash
claude mcp add --scope user --transport http SerialStudio http://<host>:18700/mcp
```

把 `<host>` 换成运行 Serial Studio 的机器(`127.0.0.1` 为本地桌面应用)。其他 MCP 客户端
(Claude Desktop 等):添加指向同一 URL 的 HTTP MCP server。

### 原始 JSON-RPC

请求需带 `Accept: application/json, text/event-stream`。先调用 `initialize`，从响应头
读取 `Mcp-Session-Id`，后续请求都带上该头。请求结果从 SSE 的 `data:` 事件读取，
通知返回 HTTP 202 空响应。主动 DELETE 或空闲超时后，服务端异步释放该会话持有的端口和租约。
下面是握手后的工具调用示例。

```jsonc
{
  "jsonrpc": "2.0", "id": 1, "method": "tools/call",
  "params": { "name": "serial_send", "arguments": { "port": "GPS", "data": "AT", "timeout_ms": 1000 } }
}
```

## 🔌 开发板接入（自定义设备端）

不跑完整 serial-studio 也能把开发板串口接进来：任意 Linux 板子上跑一个小程序实现
「远程设备协议」的设备端子集，hub 侧 UI 注册设备地址后，端口即以 `昵称::端口名`
出现在 Web UI / 脚本 / MCP 工具里——AI agent 经 MCP 直达板子串口。

- 协议契约：[docs/device-protocol.md](docs/device-protocol.md)（握手 / 消息集 / 二进制数据帧布局）
- 参考实现：[examples/ss-board-bridge.c](examples/ss-board-bridge.c)——单文件 C、纯 libc，
  `musl-gcc -O2 -static` 一条命令出几十 KB 静态二进制，任何架构通用。
- 预编译：Release 页附带 x86_64 / aarch64 / armv7 / riscv64 静态二进制（含 sha256 清单），
  scp 到板子即可用，无需编译；mips/mipsel 请源码编译（一条 musl-gcc 命令，见文档）。

## 🔒 安全提示

服务默认监听 `0.0.0.0` 且**默认无鉴权**。任何能访问到端口的人都能打开 / 发送数据到你的串口，
并读取其输出。超出可信局域网的范围时，请在 `settings.json` 改绑 `127.0.0.1`，或置于
防火墙 / VPN 之后。

**远程访问验证**（设置 → 远程访问验证，默认关闭）可为指定连接启用保护：远端客户端须输入
轮换一次性验证码（默认 5 分钟刷新）才能访问受保护连接；HTTPS 默认启用，明文 HTTP 需显式
允许；受保护连接禁止经 Telnet 与 MCP 访问，脚本库 / 共享库在保护模式下仅限本机编辑。

远程 JS 脚本执行（WS `run_script` / MCP `serial_debug_script`、`serial_run_script`）受
`settings.json` 的 `enable_scripting` 开关控制，**默认关闭**。开启后任何可达客户端都能对
串口执行 JS。沙箱暴露串口原语（`send`/`expect`/`clear`/`sleep`）与**宿主机文件读写**
（`read_file`/`write_file`/`append_file` 等），无网络、进程访问。不可信网络请保持关闭。

脚本库四工具（`serial_save_script` / `serial_get_script` / `serial_list_scripts` /
`serial_delete_script`）属数据管理，**不受 `enable_scripting` 限制、始终可访问**：任何
可达客户端都能读取已保存脚本的 code 全文（可能含宿主机路径、内网地址、账号等注释）、
覆盖或删除它。同样遵循可信局域网原则。

## 📁 项目结构

```
serial-studio/
├─ crates/
│  ├─ core/        # ss-core: 串口管理器 + 端口占有权 + 宏 + 脚本引擎
│  ├─ server/      # ss-server: axum WS/MCP/Telnet/SSH/设备级联 + 内嵌 SPA
│  └─ tauri-app/   # serial-studio: Tauri 外壳（控制面）
├─ ui/             # React + TS + Vite 前端
└─ Cargo.toml      # workspace
```

## 🤝 参与贡献

欢迎提 Issue 和 PR。项目较小——改动请控制范围，并尽量贴合现有代码风格。

## 📄 许可证

MIT —— 见 [LICENSE](LICENSE)。
