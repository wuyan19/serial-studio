# Serial Studio

**English** · [简体中文](README.zh-CN.md)

<p><img src="crates/tauri-app/icons/icon.png" width="84" alt="Serial Studio icon"></p>

![release](https://img.shields.io/github/v/release/wuyan19/serial-studio)
![Tauri](https://img.shields.io/badge/Tauri-2.x-blue)
![Rust](https://img.shields.io/badge/Rust-2021-orange)
![React](https://img.shields.io/badge/React-18-61dafb)
![License](https://img.shields.io/badge/license-MIT-green)

**A device-debugging workbench — serial & SSH terminals, macros & scripting, MCP for AI agents.
Desktop, web, and remote devices. Built with Tauri + Rust + React.**

Serial Studio lets you talk to devices from a polished desktop app, from any
browser on your network, or driven by an LLM over MCP — over serial, over SSH into
remote Linux, or through boards cascaded in via the remote-device protocol — all backed
by the same Rust core. Multiple clients can share a single port, you can script
repetitive exchanges as macros, and label ports with device aliases.

<p align="center"><img src="docs/screenshot.png" width="720" alt="Serial Studio screenshot"></p>

---

> **Sister project — [devicerack](crates/devicerack/README.md).** This repository hosts two
> products on one core: Serial Studio (this README, the connection-side serial & SSH workbench)
> and devicerack, a device-side network-device management platform (device registry, topologies,
> occupancy leases, device-ontology MCP tools; own UI and desktop shell under `ui-rack/` and
> `crates/devicerack-tauri/`).

---

## ✨ Features

- **Multi-port terminal** — concurrent ports in tabs or split side-by-side, powered by xterm.js.
- **Port sharing** — multiple windows / clients attach to the same port. The first opener's
  config wins; later clients join read/write. Force-close kicks every holder off.
- **Macros** — step sequences (`send` / `delay` / `expect` / `clear`), importable / exportable
  as JSON so they travel between machines.
- **Scripting** — full JS control flow (retry / branching / loops / parsing) for what macros can't express. Runs on the open port; pass a port arg to drive several ports from one script. Declare runtime parameters and they're collected in a popup, so reruns need no code edits.
Running scripts can be paused and resumed.
- **Port aliases** — label a port with the device it connects, e.g. `GPS (COM7)`.
- **SSH terminals** — log into remote Linux (servers, routers, OpenWrt) side by side with
  serial; a file panel prefers SFTP and falls back to an SSH compatibility mode for
  BusyBox/Dropbear — browse, preview, drag-drop upload, folder download. Host
  fingerprints verified.
- **Remote device cascade** — register remote devices (a full serial-studio or a
  few-dozen-KB bridge on the board); their ports appear locally as `nickname::port`,
  addressable from the Web UI, scripts and MCP alike, and can cascade multiple levels.
- **Three ways in:**
  - **Local** desktop app (IPC, bypasses the network entirely).
  - **Web** — open `http://host:port/` in a browser; the UI is embedded in the binary.
  - **Remote** — connect a desktop window to another machine's Serial Studio.
- **MCP** — expose ports to LLMs: tools covering I/O, search, status and scripting,
  addressable by port name **or** alias; remote-device ports included.
- **Telnet** — works with classic terminal clients.

## 🧱 Architecture

Control plane and data plane are deliberately separated:

- **Control plane** (Tauri IPC) — settings, service lifecycle, alias & macro persistence.
- **Data plane** (axum) — WebSocket, MCP, Telnet, SSH, remote-device cascade; the
  serial side shares one `SerialManager` + `EventBus`.

### Crates

| Crate | Role |
|---|---|
| `ss-core` | Serial manager: port ownership (acquire / release / force-close), RX buffer, macro runner, QuickJS script engine (with pause/resume). Pure runtime — no persistence, no UI. |
| `ss-server` | axum WS / MCP / Telnet / SSH / remote-device cascade + embedded SPA (`rust-embed`). Shared by the Tauri shell and the standalone binary. |
| `serial-studio` (`tauri-app`) | The Tauri shell — service supervisor + control-plane commands. |

## 🛠 Tech stack

Tauri 2 · Rust (edition 2021, axum, serialport, tokio) · React 18 · TypeScript · Vite · xterm.js

## 📋 Requirements

- Rust (stable)
- Node.js (for the frontend)
- Windows: WebView2 (preinstalled on Win 10/11)
- A serial port (real or virtual)

## 🚀 Getting started

Run these commands from the repository root, where `.taurignore` makes Serial Studio
the default Tauri app. To launch devicerack, run `cargo tauri dev` from `crates/devicerack-tauri`.

```bash
# install frontend dependencies
npm install --prefix ui

# build frontend + release binary
cargo tauri build

# or run in dev (hot-reload frontend)
cargo tauri dev
```

The release artifact is `serial-studio.exe`.

## 📖 Usage

- **Desktop** — run `serial-studio.exe`.
- **Web / in-browser** — the app runs a server (WS `18700`, Telnet `18701`). From any machine
  on the LAN, open `http://<host>:18700/`; the UI is served from the binary itself.
- **Remote window** — from the desktop app, open a remote window to another Serial Studio host.
- **Headless** — `serial-studio.exe --no-gui` runs only the backend (no window).

> **First run (unsigned build):** releases aren't code-signed yet.
> - **macOS** — Gatekeeper blocks it. After dragging to `/Applications`, strip the quarantine flag:
>   ```bash
>   xattr -dr com.apple.quarantine "/Applications/Serial Studio.app"
>   ```
> - **Windows** — SmartScreen warns; click *More info → Run anyway*.

> **Updates:** Windows and Linux builds self-update in-app (Help → About → Check for updates).
> **macOS does not auto-update** — without Apple notarization, a self-replaced `.app` gets
> re-blocked by Gatekeeper, so grab the new `.dmg` from the
> [Releases](https://github.com/wuyan19/serial-studio/releases) page manually.

### Headless updates on Linux Server

Download an AppImage with these options from [Releases](https://github.com/wuyan19/serial-studio/releases), give it a stable filename and make it executable. Versions up to and including v0.24.1 require one manual upgrade first.

```bash
./serial-studio.AppImage --check-update          # Check only
./serial-studio.AppImage --update                # Update in place and exit
./serial-studio.AppImage --no-gui --auto-update  # Check once before starting the service
```

The updater tries GitHub first and falls back to a mirror. It verifies the signature, version and architecture before replacing the file. The account running the update needs write access to the containing directory. Manual updates exit with a nonzero status on failure. Restart any running service to use the new version.

For systemd, use `ExecStart=/opt/serial-studio/serial-studio.AppImage --no-gui --auto-update`. A successful update starts the new version. If the check, download or verification fails, the current version starts. To avoid network delays at startup, use `--no-gui` alone and update manually during maintenance.

## ⚙️ Configuration

Runtime config lives next to the binary:

| File | Holds |
|---|---|
| `settings.json` | server listen address / ports, `enable_scripting` and other switches |
| `ports.json` | per-port metadata (aliases) |
| `macros.json` | macros |
| `scripts.json` | script library |
| `remotes.json` | remote services |
| `device-links.json` | desktop device names and references to SSH and remote service connections |
| `groups.json` | port groups |
| `ssh_hosts.json` / `ssh_known_hosts.json` | SSH hosts & fingerprints |

## 🤖 MCP

`POST /mcp` speaks JSON-RPC. Use `tools/list` for the current tool set, including port
ownership, I/O, search, scripting and the script library. The `port` argument accepts a port name or alias.

Open **Devices & connections** using the globe above Settings on desktop. Add SSH accounts
and up to one remote Serial Studio service per host. Use groups for cross-host workflows.
Matching hostnames stay separate by default. Unlinking preserves sessions and port keys.

For SSH, use `port_open` with a registered endpoint. The desktop editor can reference a Host in
`~/.ssh/config` or import its supported settings. On Windows, select stored credentials for
login, private key decryption and sudo. Only credentials enabled for interactive input are
available to MCP credential tools. Use `auth_actions`, `auth_run` and `auth_status`
for approved sudo checks, service status and restarts. Never paste passwords into chat, scripts
or tool arguments. On desktop, **Settings → Password Manager** stores global named credentials for
local serial, remote public serial over WSS and SSH. Use `credential_list`, `credential_request`,
`credential_status` and `credential_cancel`. Each password has its own confirmation policy.
For unverified MCP clients, listing credentials and applying passwords marked for automatic use are separate opt-ins. By default, the list is hidden and each request needs approval.
Unknown names prompt for one-time input or optional saving. Only use trusted programs and relays. See [credential handling](docs/agent-credentials.md).

Two prompts: `serial_usage_guide` (tool workflow) and `serial_script_guide`
(scripting API and constraints).

### Connect from Claude Code

```bash
claude mcp add --scope user --transport http SerialStudio http://<host>:18700/mcp
```

Replace `<host>` with the machine running Serial Studio (`127.0.0.1` for the local app).
Other MCP clients (Claude Desktop, etc.): add an HTTP MCP server pointing at the same URL.

### Raw JSON-RPC

```jsonc
{
  "jsonrpc": "2.0", "id": 1, "method": "tools/call",
  "params": { "name": "serial_send", "arguments": { "port": "GPS", "data": "AT", "timeout_ms": 1000 } }
}
```

Handshake first: `initialize` returns the session's `Mcp-Session-Id` header — echo it
back on every follow-up request (with `Accept: application/json, text/event-stream`);
read the JSON-RPC result from the SSE data event. Notifications get an empty 202.
DELETE and idle expiry trigger asynchronous cleanup of ports and leases held by the
session ID. Resources held under a separate explicit tool token retain their own lifetime.

## 🔌 Board integration (custom device side)

You don't need the full serial-studio on the board: implement the device-side subset of the
remote-device protocol with a tiny program, register the board's address in the hub UI, and its
UARTs show up as `nickname::port` everywhere — Web UI, scripts and MCP tools (agents reach the
board straight through MCP).

- Protocol contract: [docs/device-protocol.md](docs/device-protocol.md) (handshake / messages / binary data frames)
- Reference implementation: [examples/ss-board-bridge.c](examples/ss-board-bridge.c) — single-file C,
  libc only, `musl-gcc -O2 -static` produces a small static binary for any architecture.
- Prebuilt: static binaries for x86_64 / aarch64 / armv7 / riscv64 (plus a sha256 manifest)
  are attached to every Release — scp one to the board and run. For mips/mipsel, compile
  from source with a single musl-gcc command (see the protocol doc).

## 🔒 Security note

The server binds `0.0.0.0` by default and carries **no authentication by default**. Anyone who
can reach the port can open / send to your serial ports and read their output. Bind to `127.0.0.1`
in `settings.json`, or sit behind a firewall / VPN, for anything beyond a trusted LAN.

**Remote access verification** (Settings → Remote access, off by default) protects selected
connections: remote clients must enter a rotating one-time code (refreshed every 5 minutes by
default) before opening them. HTTPS is on by default with explicit opt-in for plain HTTP;
protected connections reject Telnet and MCP access, and the script / shared libraries become
local-edit-only while protection is on.

Remote JS scripting (WS `run_script` / MCP `serial_debug_script` + `serial_run_script`) is gated by `enable_scripting`
in `settings.json`, **off by default**. When enabled, any reachable client can execute JS
against your serial ports. The script sandbox exposes the serial primitives
(`send`/`expect`/`clear`/`sleep`) **and host-file read/write** (`read_file`/`write_file`/
`append_file` etc.) — there is no network or process access. Keep it disabled on untrusted
networks.

The script library tools (`serial_save_script` / `serial_get_script` / `serial_list_scripts` /
`serial_delete_script`) are data management and **always accessible** regardless of
`enable_scripting`: any reachable client can read saved script code (which may embed host
paths, LAN addresses, or credentials in comments), overwrite, or delete it. Same trusted-LAN
rule applies.

## 📁 Project layout

```
serial-studio/
├─ crates/
│  ├─ core/        # ss-core: serial manager + port ownership + macros + script engine
│  ├─ server/      # ss-server: axum WS/MCP/Telnet/SSH/device cascade + embedded SPA
│  └─ tauri-app/   # serial-studio: Tauri shell (control plane)
├─ ui/             # React + TS + Vite frontend
└─ Cargo.toml      # workspace
```

## 🤝 Contributing

Issues and pull requests welcome. This is a small project — keep changes scoped and match the
existing style.

## 📄 License

MIT — see [LICENSE](LICENSE).
