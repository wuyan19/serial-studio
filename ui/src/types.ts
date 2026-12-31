import { Terminal } from "@xterm/xterm";
import { FitAddon } from "@xterm/addon-fit";
import { SearchAddon } from "@xterm/addon-search";

/** 端口复合键 = `${devId}::${name}`（设备域 devId + 裸端口名）。本地与远程端口可能同名，
 *  靠 devId 区分；编解码见 lib.ts 的 portIdOf / parsePortId。运行时即 string，此处仅语义化。 */
export type PortId = string;

/** 端口行的属主设备视图(与后端 DeviceView 对齐;老 server 缺省整体 absent)。
 *  id=稳定主键, label=已解析展示名(昵称优先), detail=完整地址(悬停/详情),
 *  via=hub 够到该设备的途径("local"|"remote"|"ssh"), online 仅 remote 有值。 */
export interface DeviceView {
  id: string;
  label: string;
  detail?: string;
  via: string;
  online?: boolean | null;
}

export interface PortInfo {
  name: string;
  /** 系统枚举的硬件说明，只用于展示和搜索。 */
  hardware?: string;
  opened: boolean;
  /** 当前持有者数（多端共享时 >1） */
  holders: number;
  /** 用户自定义别名（描述端口下连接的设备）；无则为 undefined。后端注入。 */
  alias?: string;
  /** 设备已断开(USB 拔出)但占有权保留、可重连(后端 PortInfo.disconnected)。 */
  disconnected?: boolean;
  locked?: boolean;
  access_tls_port?: number;
  /** 端点类别："serial"|"ssh"(字符串枚举,后端为 exec/tcp 留空间)。缺省 = 老
   *  server,消费方回退字符串推断(见 App 的 isNonSerialPid 等)。 */
  kind?: string;
  /** 运行实例序号(n = shell@N 实例行)；缺省 = 端点定义行/串口行。 */
  instance?: number;
  /** 属主设备(原始属主,非连接桶;级联经后端改写恒为绝对属主)。 */
  device?: DeviceView;
}

/** 列表桶内条目：PortInfo + ingest 定型的 pid(单源——事件回流键同源,
 *  消费方不再各自 bucketPidOf 反算)。 */
export type PortRow = PortInfo & { pid: PortId };

/** 宏步骤（判别联合，与后端 MacroStep 对齐） */
export type MacroStep =
  | { type: "send"; data: string; format: string; auto_newline: boolean }
  | { type: "delay"; ms: number }
  | { type: "expect"; pattern: string; timeout_ms: number }
  | { type: "clear" };
export type StepType = MacroStep["type"];

export interface Macro {
  description?: string;
  /** 分组名(侧栏按组折叠);空 = 未分组。 */
  group?: string;
  steps: MacroStep[];
}

export interface MacroResult {
  /** 运行实例 id(对齐 ScriptResult)。停止路由 + 结果回看;"请先选端口"等本地错误无。 */
  runId?: string;
  name: string;
  success: boolean;
  message: string;
}

/** 一个 JS 脚本定义(与后端 ss_core::Script 对齐)。code 为 JS 源码。 */
/** 脚本运行时参数定义(string / select / file),与后端 ss_core::ScriptParam 对齐。 */
export interface ScriptParam {
  /** 脚本里 args.<name> 取值的键名。 */
  name: string;
  /** UI 标签;缺省用 name。 */
  label?: string;
  /** "string" | "select" | "file"(file = 宿主机文件路径,采集时带浏览按钮)。 */
  type: "string" | "select" | "file";
  /** 缺省值(运行收集时预填)。 */
  default?: string;
  /** select 的可选项;string/file 留空。 */
  options?: string[];
}

export interface Script {
  description?: string;
  /** 分组名(侧栏按组折叠);空 = 未分组。 */
  group?: string;
  /** 声明的运行时参数(持久化);运行收集的值经 runScript 的 args 参数注入,不入库。 */
  params?: ScriptParam[];
  code: string;
}

/** 脚本执行结果(与 MacroResult 同构)。runId 供前端按运行实例路由(停止/并发区分)。 */
export interface ScriptResult {
  runId?: string;
  name: string;
  success: boolean;
  message: string;
}

/** 脚本运行卡片:贯穿 running→done(单卡片,并发各自,就地切换)。logs 为 log() 实时累积。
 *  paused 为前端本地态(pause/resume 后端无推送,由本端发起即知;结果到达后随 done 失效)。 */
export interface ScriptRunCard {
  name: string;
  devId: string;
  status: "running" | "done";
  success?: boolean;
  message?: string;
  logs: string[];
  paused?: boolean;
}

/** 宏运行卡片:贯穿 running→done(宏无 log,无 logs)。 */
export interface MacroRunCard {
  name: string;
  devId: string;
  status: "running" | "done";
  success?: boolean;
  message?: string;
}

export interface TermInstance {
  term: Terminal;
  fit: FitAddon;
  /** 串口内搜索（Ctrl+F）。随 xterm 实例常驻，搜的是该端口的 scrollback。 */
  search: SearchAddon;
}

// ===== 终端记录落盘(capture:串口 RX 流写文件;桌面 local 形态,会话级不持久化) =====

/** 单端口记录会话状态(终端底部条渲染模型)。id = 后端 CaptureFiles 句柄号,
 *  idle(未选文件)时缺省。命名避开 log:与软件自身诊断日志(tracing)区分。 */
export interface CaptureSession {
  id?: number;
  /** 已选文件完整路径(idle 时为空串)。 */
  path: string;
  /** 默认建议文件名(idle 态输入框 placeholder)。 */
  defaultName: string;
  state: "idle" | "recording" | "paused" | "error";
  /** error 态的错误摘要(写盘失败等)。 */
  error?: string;
}

export interface SerialConfig {
  baud_rate: number;
  data_bits: string;
  stop_bits: string;
  parity: string;
  flow_control: string;
  line_ending: string;
}

export interface ConnConfig {
  host: string;
  port: number;
  secure?: boolean;
}

/** 已知的远程设备（桌面端持久化于配置目录 remotes.json；Web/远程窗口由 connConfig 派生单设备，不持久化）。
 *  id 即 devId，用于端口复合键。 */
export interface RemoteDevice {
  mac?: string;
  /** 稳定主键（UUID），作为 devId 用于端口复合键。 */
  id: string;
  host: string;
  port: number;
  /** 可选昵称；空则 UI 回退 host:port。 */
  nickname?: string;
  securePort?: number;
  verifyHttp?: boolean;
  tlsOnly?: boolean;
}

/** 设备发现：绑定 MAC 的一个候选地址（与后端 discovery::Candidate 对齐，camelCase）。
 *  source = "neighbor" 系统邻居表（被动观测）/ "arp" 用户主动发起的扫描；
 *  reachable = false 表示缓存未确认；ambiguous = true 表示同一 IP 出现在多个本机出口或
 *  被多个 MAC 认领——归属不明，不用于换址。 */
export interface DiscoveryCandidate {
  ip: string;
  interface: number;
  reachable: boolean;
  ambiguous: boolean;
  source: "neighbor" | "arp";
  observedAt: number;
}

/** 换址通知（仅桌面主窗口）：绑定 MAC 的连接原地址不可达时由后端发出。
 *  used 有值 = 已自动经找回地址连上（SSH 且唯一候选、主机指纹与原信任记录一致）；
 *  否则给出候选等待用户核对选择。远程服务恒不自动切换。 */
export interface AddressNotice {
  kind: "ssh" | "remote";
  /** SSH 设备 id 或远程设备 id。 */
  id: string;
  /** 发起连接的入口，决定"连接一次"之后重试什么。 */
  origin: "session" | "test" | "files" | "exec";
  /** 配置中的主机地址。 */
  host: string;
  /** 原目标的失败摘要（自动找回成功时为空）。 */
  reason: string;
  candidates: DiscoveryCandidate[];
  used?: string;
  saveToken?: string;
}

/** SSH 设备认证方式。本机凭据通过 ID 引用，旧版密码字段只兼容旧请求。 */
export type SshAuth =
  | { type: "auto"; keys?: string[]; identitiesOnly?: boolean }
  | { type: "config"; alias: string }
  | { type: "shared"; credentialId: string; fingerprint?: string }
  | { type: "encrypted"; keyPath: string; credentialId: string; fingerprint?: string }
  | { type: "key"; keyPath: string }
  | { type: "agent" }
  | { type: "password"; password: string };

/** SSH 设备端点：设备上一个可打开的会话目标（复合键 `${deviceId}::${name}` 的端口段）。
 *  设备=连接身份与生命周期（认证/连接/测试）；端点=连上之后打开什么。
 *  v1 仅 shell（交互终端），由系统默认生成、暂不可增删；alias 同串口别名（侧栏
 *  铅笔编辑，显示「别名(shell)」）。规划中：exec(命令通道) / serial(远端串口直连)。 */
export type SshEndpoint = { name: string; type: "shell"; alias?: string };

/** SSH 设备：远程主机的终端会话提供方（像串口一样打开的"端口"来源）。
 *  每台设备一张卡，卡内端点各占一行。
 *  注册表在 server 侧（ssh_hosts.json，凭据不落前端存储），UI 经 transport 的
 *  sshList/sshSave 读写全量；线格式与后端 SshHostRecord 对齐（camelCase）。 */
export interface SshHost {
  mac?: string;
  /** 稳定主键（UUID），作为 devId 用于端口复合键。 */
  id: string;
  host: string;
  port: number;
  username: string;
  /** 可选昵称；空则 UI 回退 user@host。 */
  nickname?: string;
  auth: SshAuth;
  sudo?: { id: string; fingerprint: string };
  allowLegacyMac?: boolean;
  /** 端点列表（至少含 shell；空缺兜底在 server 侧 ensure_default_endpoints）。 */
  endpoints: SshEndpoint[];
}

/** SSH open 失败的结构化分类(与后端 ssh::SshOpenError 对齐,tag=kind/字段 camelCase)。
 *  前端据此弹交互闭环:auth_failed → 重输密码;host_key_unknown → 首连指纹确认;
 *  host_key_changed → 红色警告确认。 */
export type SshOpenError =
  | { kind: "auth_failed"; method: string }
  | { kind: "host_key_unknown"; fingerprint: string; keyType: string }
  | { kind: "host_key_changed"; known: string; received: string; keyType: string }
  | { kind: "other"; message: string };

export interface SshTestState {
  status: "testing" | "ok" | "fail";
  message?: string;
}

export interface SrvSettings {
  ws_host: string;
  ws_port: number;
  telnet_port: number;
  /** 是否允许远程(WS/MCP)执行脚本。远程客户端经 version 握手拿到。 */
  enable_scripting: boolean;
  /** 脚本 log() 输出自动落盘到 配置目录/script-logs/。每次运行时读,改动立即生效。 */
  script_log_to_disk: boolean;
}

// ===== 快捷键（可改键；唯一真相源在 shortcuts.ts） =====

/**
 * 快捷键动作 id。与 shortcuts.ts 的 DEFAULT_BINDINGS 键严格对齐——
 * 漏写一个即编译错，借此强制两处同步。
 */
export type ActionId =
  | "search.open"
  | "theme.toggle"
  | "port.refresh"
  | "settings.open"
  | "about.open"
  | "remote.open"
  | "activity.toggle-ports"
  | "activity.toggle-macros"
  | "activity.toggle-scripts"
  | "port.close-active"
  | "macro.palette"
  | "script.palette"
  | "port.palette"
  | "tab.select"
  | "tab.next"
  | "tab.prev"
  | "zoom.in"
  | "zoom.out"
  | "zoom.reset"
  | "port.reconnect";

/**
 * 作用域：
 * - global   = 全局窗口监听 + 桌面菜单 accelerator（焦点/模态抑制由 App 控制）
 * - terminal = 仅 xterm 聚焦时生效（字体缩放），不进菜单、不经全局 listener
 */
export type BindingScope = "global" | "terminal";

/**
 * 单条绑定。combo 规范形如 "mod+shift+f"：小写、修饰符在前、主键在后。
 * mod = 平台主修饰符（Win/Linux Ctrl、Mac ⌘）：匹配用 ctrlKey||metaKey，
 * 序列化成 Tauri accelerator 的 CmdOrCtrl（OS 按平台展开），配置天然跨平台。
 * 空 combo = 未绑定（动作仍可在桌面菜单点选，只是无快捷键）。
 */
export interface KeyBinding {
  combo: string;
  scope: BindingScope;
  /**
   * 正则源（如 "^mod\\+alt\\+(\\d)$"）。存在即表示这是一族键对应一个动作的**参数化绑定**：
   * findAction 精确等值落空后，用 new RegExp(pattern) 匹配 combo，捕获组作为 arg 透传给 handler。
   * 此类绑定无单一 combo（combo 留空），不可改键、不进菜单 accelerator。例：Ctrl+Alt+1..9 切标签页。
   */
  pattern?: string;
}

/** action → 绑定。 */
export type ShortcutMap = Record<ActionId, KeyBinding>;

// ===== 窗口分栏（editor group + 布局树） =====

/** editor group：一个「标签栏 + 终端区」格子（模型 = VS Code 的 editor group）。
 *  端口全局唯一归属一个 group（不扇出）：一个 port 只在一个 group 的 ports 里。 */
export interface Group {
  id: string;
  /** 该 group 内的 tab（端口复合键 PortId），有序；端口全局唯一归属。 */
  ports: PortId[];
  /** 本 group 当前显示的端口复合键（空串 = 无 tab）。 */
  activePort: PortId;
}

/** 分栏方向：row=左右排列（主轴 X），col=上下排列（主轴 Y）。 */
export type PaneDir = "row" | "col";

/** 拖拽落点半区（决定分裂方向与侧）：left/right→row，up/down→col。 */
export type PaneHalf = "up" | "down" | "left" | "right";

/** 布局树节点（纯数据，可序列化、可单测）：叶子=一个 group，分裂=两子树 + 比例。
 *  ratio ∈ (0,1)：children[0] 占比；分栏拖动（后续 Phase）只改 ratio。 */
export type PaneNode =
  | { type: "leaf"; groupId: string }
  | { type: "split"; dir: PaneDir; ratio: number; children: [PaneNode, PaneNode] };
