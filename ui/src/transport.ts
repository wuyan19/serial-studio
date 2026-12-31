import type { AddressNotice, Macro, PortInfo, Script, SerialConfig, SshHost, SshOpenError } from "./types";
import { Channel, invoke } from "@tauri-apps/api/core";
import { getMode, getRemoteFromUrl, loadConn, tauriInvoke } from "./lib";
import type { PortGroupsOperation, PortGroupsSnapshot } from "./port-groups";
import type { LibraryChanges, LibraryKind, LibrarySnapshot } from "./library-protocol";
import type { SshFileOperation, SshFileResult } from "./ssh-files";

export interface SshTestResult {
  ok: boolean;
  message: string;
  ssh?: SshOpenError;
}

/** acquire 结果：区分首开与附加（附加时 config 为端口实际配置，请求的配置被忽略）。 */
export interface AcquiredResult {
  port: string;
  /** true = 本次真正打开（首开）；false = 附加到已开端口 */
  opened: boolean;
  /** 端口当前实际生效的配置 */
  config: SerialConfig;
  /** 当前持有者数（含自己） */
  holders: number;
}

/** open 失败的结构化载荷:ssh 分类存在时前端弹交互闭环(重输密码/指纹确认)。 */
export interface OpenError {
  message: string;
  ssh?: SshOpenError;
}

/** 数据面传输抽象：屏蔽 IPC/WS 协议差异。组件只懂领域（port/bytes/macro）。 */
export interface Transport {
  /** 本 transport 的设备域（local = "local"；远程 = ownerId）。pid 定型单源：
   *  事件回流与列表 ingest 都按 wireToPid(devId, 线名) 计键，open 侧手拼 pid 的
   *  调用方（如 SSH 新建终端）必须经它对齐，否则与事件键错位丢数据。 */
  readonly devId: string;
  /** 触发一次端口列表拉取；数据经 onPorts 回调推送（推送模型，避免请求-响应竞态丢回复）。 */
  list(): Promise<void>;
  /** 端口列表更新回调（list 响应或服务端推送均经此）。后到覆盖先到——最新数据胜出。 */
  onPorts(cb: (ports: PortInfo[]) => void): () => void;
  open(port: string, config: SerialConfig): Promise<AcquiredResult>;
  /** 设置端口别名（空串 = 清除）。写 ports.json，跟随端口所在机器。
   *  open 命令不碰磁盘——rename / 首开带别名都走此入口。 */
  setAlias(port: string, alias: string): Promise<void>;
  close(port: string): Promise<void>;
  /** 强制关闭:踢掉远程客户端(WS/MCP)。仅本地可用。 */
  forceClose(port: string): Promise<void>;
  write(port: string, data: string): Promise<void>;
  runMacro(name: string, port: string, macro: Macro, runId: string): Promise<void>;
  runScript(name: string, port: string, script: Script, args: Record<string, string>, runId: string): Promise<void>;
  /** 停止运行中的脚本(按 runId)。set abort flag,脚本经 sleep 轮询秒级退出。 */
  stopScript(runId: string): Promise<void>;
  /** 暂停运行中的脚本(按 runId)。set paused flag,脚本线程冻结于字节码边界,脚本状态不丢。 */
  pauseScript(runId: string): Promise<void>;
  /** 继续已暂停的脚本(按 runId)。clear paused flag,从暂停点原处继续。 */
  resumeScript(runId: string): Promise<void>;
  /** 停止运行中的宏(按 runId)。复用 script_runs 表,set abort flag → 宏经 Delay/Expect 退出。 */
  stopMacro(runId: string): Promise<void>;
  onData(cb: (port: string, data: Uint8Array) => void): () => void;
  onPortOpened(cb: (port: string) => void): () => void;
  onPortClosed(cb: (port: string) => void): () => void;
  /** 设备意外断开(USB 拔出):前端保留 tab 可重连(区别于 onPortClosed 的删 tab)。 */
  onPortDisconnected(cb: (port: string) => void): () => void;
  /** 端口被服务端强制关闭(踢):连接保留,清占用且不自动重开(主动重开允许)。
   *  仅远程 transport 会收到——本地窗口属 keep 集合,永不被踢。 */
  onKicked(cb: (port: string) => void): () => void;
  /** 远程设备在线状态快照变化(设备上下线/增删)。本地:后端 devices-changed 事件;远程:透传远端 ss 的 devices 消息。 */
  onDevices(cb: TransportEventsMap["devices"]): () => void;
  /** 主动拉一次设备在线快照(订阅 onDevices 后调用)。事件是增量推送,窗口加载/
   *  刷新后早已在线的设备不会再发事件——不补拉初始态,设备卡会永悬"连接中…"。 */
  listDevices(): Promise<void>;
  /** 换址通知:绑定 MAC 的连接原地址不可达,后端已自动经找回地址连上或给出候选待选。
   *  仅桌面本地形态会收到(候选依赖本机邻居表,Web/远程窗口不涉及)。 */
  onAddress(cb: (notice: AddressNotice) => void): () => void;
  /** 持有者数量变化（有人加入/退出，端口未关）。 */
  onHolders(cb: (port: string, holders: number) => void): () => void;
  /** 端口元数据（别名等）变更——重新拉取端口列表（别的客户端改了别名时及时同步）。 */
  onMetaChanged(cb: () => void): () => void;
  /** 脚本库(scripts.json)变更——重新 load_scripts(MCP/Tauri 写入后及时同步,不必重启)。 */
  onScriptsChanged(cb: () => void): () => void;
  getLibrary(kind: LibraryKind): Promise<LibrarySnapshot>;
  patchLibrary(kind: LibraryKind, changes: LibraryChanges): Promise<LibrarySnapshot>;
  getPortGroups(): Promise<PortGroupsSnapshot>;
  updatePortGroups(operation: PortGroupsOperation): Promise<PortGroupsSnapshot>;
  onPortGroups(cb: (snapshot: PortGroupsSnapshot) => void): () => void;
  onError(cb: (msg: string) => void): () => void;
  onMacroResult(cb: (runId: string | undefined, name: string, success: boolean, msg: string) => void): () => void;
  onScriptResult(cb: (runId: string | undefined, name: string, success: boolean, msg: string) => void): () => void;
  /** 脚本 log() 实时输出。前端按 runId 路由到对应运行实例的日志区(MCP 触发的 run_id="" 由调用方过滤)。 */
  onScriptLog(cb: (runId: string, message: string) => void): () => void;
  onConnectedChange(cb: (connected: boolean) => void): () => void;
  /** 服务版本号 + 是否启用远程脚本执行（关于页 + 脚本 UI 显隐）。本地恒 enableScripting=true。 */
  getVersion(): Promise<{ version: string; enableScripting: boolean }>;
  /** 脚本编写 SKILL 全文(嵌入二进制；「脚本指南」对话框展示 / 复制给外部 Agent)。 */
  getScriptSkill(): Promise<string>;
  // ===== SSH 设备管理面（注册表在所连 server 侧；数据经 onSshHosts 推送/回执） =====
  /** SSH 注册表快照回调（sshList 回执 / sshSave 后回推）。 */
  onSshHosts(cb: (hosts: SshHost[]) => void): () => void;
  /** SSH 测试连接结果回调（多客户端同步）。 */
  onSshTestResult(cb: (hostId: string, ok: boolean, message: string) => void): () => void;
  /** 触发一次 SSH 注册表拉取；数据经 onSshHosts 回调推送（与 list 同推送模型）。 */
  sshList(): Promise<void>;
  /** 全量覆盖注册表（内存权威；后端先落盘再同步会话池）。 */
  sshSave(hosts: SshHost[]): Promise<void>;
  /** 测试连接（建连+认证+即拆）；结果也经 onSshTestResult 推送。 */
  sshTest(hostId: string): Promise<SshTestResult>;
  resolveDevice(id: string, ssh: boolean): Promise<string[]>;
  sshFiles(hostId: string, operation: SshFileOperation): Promise<SshFileResult>;
  /** 分配下一个空闲实例名（shell / shell@N，最小空闲）。 */
  sshNextInstance(hostId: string, base: string): Promise<string>;
  /** 信任 SSH 服务器指纹(确认弹窗的"信任并连接"):直连记录即断。返回记录的指纹。 */
  sshTrustHost(hostId: string, fingerprint: string): Promise<string>;
  /** PTY 尺寸变更（SSH 实例消费；其它端口后端静默成功）。 */
  resize(port: string, cols: number, rows: number): Promise<void>;
  dispose(): void;
}

const wireEncoder = new TextEncoder();
const portDecoder = new TextDecoder();

function binaryWrite(port: string, data: string): Uint8Array | null {
  const name = wireEncoder.encode(port);
  if (!name.length || name.length > 255) return null;
  const payload = wireEncoder.encode(data);
  const frame = new Uint8Array(9 + name.length + payload.length);
  frame[0] = name.length;
  frame.set(name, 1);
  frame.set(payload, 9 + name.length);
  return frame;
}

/** 解 Binary 数据帧：`[port_len:u8][port UTF-8][data]`。data 为零拷贝视图，直接喂 xterm。 */
function decodeDataFrame(buf: ArrayBuffer): { port: string; data: Uint8Array } {
  const bytes = new Uint8Array(buf);
  const portLen = bytes[0];
  const port = portDecoder.decode(bytes.subarray(1, 1 + portLen));
  const data = bytes.subarray(1 + portLen);
  return { port, data };
}

/** 心跳 / 重连参数。 */
const PING_INTERVAL = 10_000;  // 应用层 ping 周期（浏览器 WS API 不暴露协议层 ping，只能自备）
const PONG_TIMEOUT = 20_000;   // 无任何入站帧超过此时长 → 认为连接已死，主动 close 触发重连
const RECONNECT_BASE = 1_000;  // 退避基数 1s（服务端秒级重启时第一次重试就赶上）
const RECONNECT_CAP = 30_000;  // 退避上限
const STABLE_RESET = 10_000;   // open 后稳定此时长 → 退避归零（防服务端抖动引发快速重连风暴）

/** 在途请求的 resolve/reject 对：断连 / dispose 时统一 reject，防 Promise 永悬。 */
interface Controller<T> { resolve: (v: T) => void; reject: (e: Error) => void }

// ===== 事件目录（单一数据源） =====

/** Transport 事件回调签名目录。新增事件：此处加签名 + TransportEvents 加 on* 方法，
 *  两个实现（Local/Remote）自动获得——此前 handlers 表与 on* 方法族在两实现各抄一份，
 *  每加一个事件要改 4 处。 */
export interface TransportEventsMap {
  data: (port: string, data: Uint8Array) => void;
  ports: (ports: PortInfo[]) => void;
  opened: (port: string) => void;
  closed: (port: string) => void;
  disconnected: (port: string) => void;
  kicked: (port: string) => void;
  devices: (devices: { id: string; online: boolean; host?: string; port?: number }[]) => void;
  address: (notice: AddressNotice) => void;
  holders: (port: string, holders: number) => void;
  metaChanged: () => void;
  scriptsChanged: () => void;
  portGroups: (snapshot: PortGroupsSnapshot) => void;
  error: (msg: string) => void;
  macroResult: (runId: string | undefined, name: string, success: boolean, msg: string) => void;
  scriptResult: (runId: string | undefined, name: string, success: boolean, msg: string) => void;
  scriptLog: (runId: string, message: string) => void;
  connected: (connected: boolean) => void;
  /** SSH 注册表快照（sshList 回执 / sshSave 后回推 / 列表刷新）。 */
  sshHosts: (hosts: SshHost[]) => void;
  /** SSH 测试连接结果（管理弹窗状态列）。 */
  sshTestResult: (hostId: string, ok: boolean, message: string) => void;
}

type HandlerSets = { [K in keyof TransportEventsMap]: Set<TransportEventsMap[K]> };

/** on* 方法族 + 订阅集合的共用底座（Local/Remote 继承）。 */
abstract class TransportEventBase {
  protected handlers: HandlerSets = {
    data: new Set(),
    ports: new Set(),
    opened: new Set(),
    closed: new Set(),
    disconnected: new Set(),
    kicked: new Set(),
    holders: new Set(),
    metaChanged: new Set(),
    scriptsChanged: new Set(),
    portGroups: new Set(),
    error: new Set(),
    macroResult: new Set(),
    scriptResult: new Set(),
    scriptLog: new Set(),
    connected: new Set(),
    devices: new Set(),
    address: new Set(),
    sshHosts: new Set(),
    sshTestResult: new Set(),
  };

  onData(cb: TransportEventsMap["data"]) {
    this.handlers.data.add(cb);
    return () => { this.handlers.data.delete(cb); };
  }
  onPorts(cb: TransportEventsMap["ports"]) {
    this.handlers.ports.add(cb);
    return () => { this.handlers.ports.delete(cb); };
  }
  onPortOpened(cb: TransportEventsMap["opened"]) {
    this.handlers.opened.add(cb);
    return () => { this.handlers.opened.delete(cb); };
  }
  onPortClosed(cb: TransportEventsMap["closed"]) {
    this.handlers.closed.add(cb);
    return () => { this.handlers.closed.delete(cb); };
  }
  onPortDisconnected(cb: TransportEventsMap["disconnected"]) {
    this.handlers.disconnected.add(cb);
    return () => { this.handlers.disconnected.delete(cb); };
  }
  onKicked(cb: TransportEventsMap["kicked"]) {
    this.handlers.kicked.add(cb);
    return () => { this.handlers.kicked.delete(cb); };
  }
  onDevices(cb: TransportEventsMap["devices"]) {
    this.handlers.devices.add(cb);
    return () => { this.handlers.devices.delete(cb); };
  }
  onAddress(cb: TransportEventsMap["address"]) {
    this.handlers.address.add(cb);
    return () => { this.handlers.address.delete(cb); };
  }
  onHolders(cb: TransportEventsMap["holders"]) {
    this.handlers.holders.add(cb);
    return () => { this.handlers.holders.delete(cb); };
  }
  onError(cb: TransportEventsMap["error"]) {
    this.handlers.error.add(cb);
    return () => { this.handlers.error.delete(cb); };
  }
  onMetaChanged(cb: TransportEventsMap["metaChanged"]) {
    this.handlers.metaChanged.add(cb);
    return () => { this.handlers.metaChanged.delete(cb); };
  }
  onScriptsChanged(cb: TransportEventsMap["scriptsChanged"]) {
    this.handlers.scriptsChanged.add(cb);
    return () => { this.handlers.scriptsChanged.delete(cb); };
  }
  onPortGroups(cb: TransportEventsMap["portGroups"]) {
    this.handlers.portGroups.add(cb);
    return () => { this.handlers.portGroups.delete(cb); };
  }
  onMacroResult(cb: TransportEventsMap["macroResult"]) {
    this.handlers.macroResult.add(cb);
    return () => { this.handlers.macroResult.delete(cb); };
  }
  onScriptResult(cb: TransportEventsMap["scriptResult"]) {
    this.handlers.scriptResult.add(cb);
    return () => { this.handlers.scriptResult.delete(cb); };
  }
  onScriptLog(cb: TransportEventsMap["scriptLog"]) {
    this.handlers.scriptLog.add(cb);
    return () => { this.handlers.scriptLog.delete(cb); };
  }
  onConnectedChange(cb: TransportEventsMap["connected"]) {
    this.handlers.connected.add(cb);
    return () => { this.handlers.connected.delete(cb); };
  }
  onSshHosts(cb: TransportEventsMap["sshHosts"]) {
    this.handlers.sshHosts.add(cb);
    return () => { this.handlers.sshHosts.delete(cb); };
  }
  onSshTestResult(cb: TransportEventsMap["sshTestResult"]) {
    this.handlers.sshTestResult.add(cb);
    return () => { this.handlers.sshTestResult.delete(cb); };
  }
}

/** WS 实现（远程/Web 模式）。封装 WS 协议细节（控制 JSON + 数据 Binary 帧）+ 自愈重连 + 心跳。
 *  服务端重启 / 强杀 / 断电后：指数退避自动重连 → 重连成功重新 list + (由 App 层) 重放开过的端口。 */
export class RemoteTransport extends TransportEventBase implements Transport {
  readonly devId: string; // = ownerId(接口注释见 Transport.devId)
  private host: string;
  private portNum: number;
  private secure: boolean;
  /** 本 transport 所属的远程设备 id(${ownerId}:: 前缀的口属于远端 ss 本机,线上
   *  剥此前缀;其它首段(如 SSH 设备键 sshUuid::shell)是远端 server 内部键,整键
   *  透传——此前无条件剥首段,web 形态的 SSH 端口 open 会打到裸名上查无此口)。 */
  private ownerId: string;
  private ws!: WebSocket;
  private binaryWriteV1 = false;
  /** open 回复按 port 路由：并发 open（重连后重放多端口）各取各的回复，不串台。
   *  旧实现是单槽，并发 open 时后写覆盖前写 → 只末个 caller 拿到结果、其余 Promise 永悬。 */
  private openResolvers = new Map<string, Controller<AcquiredResult>>();
  private versionController: Controller<{ version: string; enableScripting: boolean }> | null = null;
  private scriptSkillController: Controller<string> | null = null;
  /** SSH 管理面在途请求：ssh_list 单槽（快照语义）；test/next 按 host_id 路由（可并发）。 */
  private sshListController: Controller<void> | null = null;
  private resolutionId = 0;
  private resolutions = new Map<string, Controller<string[]>>();
  private sshTestControllers = new Map<string, Controller<SshTestResult>>();
  private sshInstanceControllers = new Map<string, Controller<string>>();
  private portGroupsRequests = new Map<string, Controller<PortGroupsSnapshot> & { timer: ReturnType<typeof setTimeout> }>();
  private portGroupsRequestId = 0;
  private libraryRequests = new Map<string, Controller<LibrarySnapshot> & { timer: ReturnType<typeof setTimeout> }>();
  private libraryRequestId = 0;
  private fileRequests = new Map<string, Controller<SshFileResult> & { timer: ReturnType<typeof setTimeout> }>();
  private fileRequestId = 0;
  /** WS 就绪 promise：send() 据此等待 open，避免 CONNECTING 态 send 抛 InvalidStateError。每次重连重建。 */
  private openPromise!: Promise<void>;
  private openResolve: () => void = () => {};
  /** 主动 dispose 置 true → onclose 不再触发重连。 */
  private closed = false;
  private reconnectTimer: ReturnType<typeof setTimeout> | null = null;
  private reconnectAttempts = 0;
  private pingInterval: ReturnType<typeof setInterval> | null = null;
  private pongTimer: ReturnType<typeof setTimeout> | null = null;
  private stableTimer: ReturnType<typeof setTimeout> | null = null;

  constructor(host: string, port: number, ownerId: string, secure = false) {
    super();
    this.host = host;
    this.portNum = port;
    this.secure = secure;
    this.ownerId = ownerId;
    this.devId = ownerId;
    this.connect();
  }

  /** 建立 WS + 绑事件。构造与每次重连都走这里；openPromise 在此重建供 send() 等待新一轮 open。 */
  private connect() {
    if (this.closed) return; // dispose 后漏过 clearTimers 的退避回调不再新建连接
    const host = this.host.includes(":") && !this.host.startsWith("[") ? `[${this.host}]` : this.host;
    const ws = new WebSocket(`${this.secure ? "wss" : "ws"}://${host}:${this.portNum}/ws?access_ui=1`);
    ws.binaryType = "arraybuffer"; // 数据帧 Binary，控制帧 Text
    this.ws = ws;
    this.binaryWriteV1 = false;
    this.openPromise = new Promise<void>((resolve) => { this.openResolve = resolve; });
    this.wire(ws);
  }

  /** 绑事件。每个 handler 用捕获的 socket 做 stale 守卫——旧 WS 关闭时不应触发新连接的重连/状态。 */
  private wire(ws: WebSocket) {
    ws.onopen = () => {
      if (this.ws !== ws) return; // stale：这是已废弃的旧连接
      this.openResolve(); // send() 解除等待
      this.reconnectAttempts = 0;
      this.handlers.connected.forEach((cb) => cb(true));
      this.startHeartbeat(ws);
      // 稳定连接后归零退避：服务端抖动（连上即断）不会被无限快速重连
      if (this.stableTimer) clearTimeout(this.stableTimer);
      this.stableTimer = setTimeout(() => {
        if (this.ws === ws) this.reconnectAttempts = 0;
      }, STABLE_RESET);
    };
    ws.onclose = () => {
      if (this.ws !== ws) return; // stale
      this.rejectPending(new Error("连接已断开"));
      this.clearTimers();
      this.handlers.connected.forEach((cb) => cb(false));
      if (!this.closed) this.scheduleReconnect();
    };
    ws.onerror = () => {
      // 只日志：onclose 必在 onerror 之后触发且只一次，这里再调度重连会双触发
    };
    ws.onmessage = (e) => {
      if (this.ws !== ws) return;
      // 任意入站帧 = TCP 双向通，等价收到 pong → 清 pong 超时（空闲时才靠显式 ping 探活）
      this.clearPongTimer();
      // 数据帧 Binary（[port_len][port][data]），控制帧 Text(JSON)
      if (typeof e.data !== "string") {
        const { port, data } = decodeDataFrame(e.data);
        this.handlers.data.forEach((cb) => cb(port, data));
        return;
      }
      const msg = JSON.parse(e.data);
      switch (msg.type) {
        case "library_result": {
          const request = this.libraryRequests.get(msg.request_id);
          if (request) {
            clearTimeout(request.timer);
            this.libraryRequests.delete(msg.request_id);
            if (msg.error) request.reject(new Error(String(msg.error)));
            else if (msg.items && typeof msg.items === "object" && !Array.isArray(msg.items) && typeof msg.server_id === "string") {
              request.resolve({ items: msg.items, serverId: msg.server_id });
            } else request.reject(new Error("宏 / 脚本库返回了无效响应"));
          }
          break;
        }
        case "port_groups_changed":
          this.handlers.portGroups.forEach((cb) => cb(msg.snapshot as PortGroupsSnapshot));
          break;
        case "port_groups_result": {
          const request = this.portGroupsRequests.get(msg.request_id);
          if (request) {
            clearTimeout(request.timer);
            this.portGroupsRequests.delete(msg.request_id);
            if (msg.error) request.reject(new Error(String(msg.error)));
            else if (msg.snapshot) request.resolve(msg.snapshot as PortGroupsSnapshot);
            else request.reject(new Error("分组服务返回了无效响应"));
          }
          break;
        }
        case "ports":
          // 推送模型：每个 ports 消息都推给所有订阅者（后到覆盖先到，避免 resolver 丢回复）
          this.handlers.ports.forEach((cb) => cb(msg.ports as PortInfo[]));
          break;
        case "opened":
          this.handlers.opened.forEach((cb) => cb(msg.port));
          break;
        case "closed":
          this.handlers.closed.forEach((cb) => cb(msg.port));
          break;
        case "disconnected":
          this.handlers.disconnected.forEach((cb) => cb(msg.port));
          break;
        case "kicked":
          this.handlers.kicked.forEach((cb) => cb(msg.port));
          break;
        case "acquired": {
          // 按 port 路由：并发 open（重连后重放）各取各的回复，不再串台
          const c = this.openResolvers.get(msg.port);
          if (c) {
            c.resolve({ port: msg.port, opened: msg.opened, config: msg.config, holders: msg.holders });
            this.openResolvers.delete(msg.port);
          }
          break;
        }
        case "holders":
          this.handlers.holders.forEach((cb) => cb(msg.port, msg.holders));
          break;
        case "meta_changed":
          this.handlers.metaChanged.forEach((cb) => cb());
          break;
        case "devices":
          // 远端 ss 的设备快照(其注册的远程设备)——透传给上层(web/远窗形态可见级联设备)
          this.handlers.devices.forEach((cb) => cb(msg.devices ?? []));
          break;
        case "scripts_changed":
          this.handlers.scriptsChanged.forEach((cb) => cb());
          break;
        case "error": {
          const openErr: OpenError = {
            message: msg.message as string,
            ssh: msg.ssh as SshOpenError | undefined,
          };
          // 在途 open 的失败回执(port 匹配 wire name)→ reject 该 open(此前 Promise
          // 永悬,认证失败只 toast 不闭环)
          const wire = typeof msg.port === "string" ? msg.port : null;
          if (wire && this.openResolvers.has(wire)) {
            this.openResolvers.get(wire)!.reject(Object.assign(new Error(openErr.message), openErr));
            this.openResolvers.delete(wire);
          } else {
            this.handlers.error.forEach((cb) => cb(msg.message));
          }
          break;
        }
        case "macro_result":
          this.handlers.macroResult.forEach((cb) =>
            cb(msg.run_id, msg.name, msg.success, msg.message)
          );
          break;
        case "version":
          this.binaryWriteV1 = msg.binary_write_v1 === true;
          if (this.versionController) {
            this.versionController.resolve({ version: msg.version, enableScripting: !!msg.enable_scripting });
            this.versionController = null;
          }
          break;
        case "script_skill":
          if (this.scriptSkillController) {
            this.scriptSkillController.resolve(msg.text as string);
            this.scriptSkillController = null;
          }
          break;
        case "script_result":
          this.handlers.scriptResult.forEach((cb) => cb(msg.run_id, msg.name, msg.success, msg.message));
          break;
        case "script_log":
          this.handlers.scriptLog.forEach((cb) => cb(msg.run_id, msg.message));
          break;
        case "pong":
          break; // 已由"任意入站帧重置 pong 超时"兜底，显式分支仅作协议标记
        case "ssh_hosts":
          // 推送模型（同 ports）：每条消息推给所有订阅者 + 唤醒在途 sshList
          this.handlers.sshHosts.forEach((cb) => cb(msg.hosts as SshHost[]));
          if (this.sshListController) {
            this.sshListController.resolve();
            this.sshListController = null;
          }
          break;
        case "ssh_resolved":
          this.resolutions.get(msg.request_id)?.resolve(msg.ips);
          break;
        case "ssh_test_result": {
          const r: SshTestResult = { ok: !!msg.ok, message: (msg.message as string) ?? "" };
          if (msg.ssh) r.ssh = msg.ssh as SshOpenError;
          this.handlers.sshTestResult.forEach((cb) => cb(msg.host_id, r.ok, r.message));
          this.sshTestControllers.get(msg.host_id)?.resolve(r);
          this.sshTestControllers.delete(msg.host_id);
          break;
        }
        case "ssh_instance": {
          this.sshInstanceControllers.get(msg.host_id)?.resolve(msg.name as string);
          this.sshInstanceControllers.delete(msg.host_id);
          break;
        }
        case "ssh_files_result": {
          const pending = this.fileRequests.get(msg.request_id);
          if (!pending) break;
          clearTimeout(pending.timer);
          this.fileRequests.delete(msg.request_id);
          if (msg.error || !msg.result) pending.reject(new Error(msg.error || "文件服务返回了无效结果"));
          else pending.resolve(msg.result as SshFileResult);
          break;
        }
      }
    };
  }

  /** 退避重连：2^n × ±20% jitter，cap 30s，无限重试。终止方式：删设备 / 折叠设备卡 → effect teardown → dispose。 */
  private scheduleReconnect() {
    if (this.reconnectTimer) clearTimeout(this.reconnectTimer);
    const base = Math.min(RECONNECT_BASE * 2 ** this.reconnectAttempts, RECONNECT_CAP);
    const jitter = base * (0.8 + Math.random() * 0.4); // ±20% 防多设备同步重连雷暴
    this.reconnectTimer = setTimeout(() => {
      this.reconnectAttempts++;
      this.connect();
    }, jitter);
  }

  /** 应用层心跳：浏览器 WS 不能发协议层 ping，只能自备 ping/pong 探活（应对服务端强杀/断电不发 Close frame）。 */
  private startHeartbeat(ws: WebSocket) {
    if (this.pingInterval) clearInterval(this.pingInterval);
    this.pingInterval = setInterval(() => {
      // 非 OPEN 跳过本轮：重连窗口里 send() 会 await openPromise 挂住，等发出去时 pong 早超时了
      if (this.ws !== ws || this.ws.readyState !== WebSocket.OPEN) return;
      // 排一个 pong 超时：下一轮 ping 前若无任何入站帧（pong 或数据）→ 认为连接已死
      this.clearPongTimer();
      this.pongTimer = setTimeout(() => {
        if (this.ws === ws) {
          try { this.ws.close(); } catch { /* 已关闭 */ }
          // close() → onclose → scheduleReconnect；此处不再直接调度，否则双触发
        }
      }, PONG_TIMEOUT);
      this.send(JSON.stringify({ action: "ping" }));
    }, PING_INTERVAL);
  }

  private clearPongTimer() {
    if (this.pongTimer) { clearTimeout(this.pongTimer); this.pongTimer = null; }
  }

  /** 清所有定时器（心跳 / 退避 / 稳定检测）。onclose 与 dispose 共用。 */
  private clearTimers() {
    if (this.reconnectTimer) { clearTimeout(this.reconnectTimer); this.reconnectTimer = null; }
    if (this.pingInterval) { clearInterval(this.pingInterval); this.pingInterval = null; }
    this.clearPongTimer();
    if (this.stableTimer) { clearTimeout(this.stableTimer); this.stableTimer = null; }
  }

  /** reject 所有在途请求（断连 / dispose），防 getVersion/getScriptSkill/open 的 Promise 永悬。 */
  private rejectPending(err: Error) {
    this.fileRequests.forEach((request) => { clearTimeout(request.timer); request.reject(err); });
    this.fileRequests.clear();
    this.libraryRequests.forEach((request) => { clearTimeout(request.timer); request.reject(err); });
    this.libraryRequests.clear();
    this.portGroupsRequests.forEach((request) => { clearTimeout(request.timer); request.reject(err); });
    this.portGroupsRequests.clear();
    this.openResolvers.forEach((c) => c.reject(err));
    this.openResolvers.clear();
    this.versionController?.reject(err);
    this.versionController = null;
    this.scriptSkillController?.reject(err);
    this.scriptSkillController = null;
    this.sshListController?.reject(err);
    this.sshListController = null;
    this.sshTestControllers.forEach((c) => c.reject(err));
    this.sshTestControllers.clear();
    this.resolutions.forEach((c) => c.reject(err));
    this.resolutions.clear();
    this.sshInstanceControllers.forEach((c) => c.reject(err));
    this.sshInstanceControllers.clear();
  }

  /** 统一发送出口：等 WS open 后再 send，消除裸 ws.send 在 CONNECTING 态抛异常的隐患。重连期间自然等待。 */
  private async send(payload: string) {
    if (this.closed) throw new Error("transport disposed");
    await this.openPromise;
    this.ws.send(payload);
  }

  /** 完整 pid → 远端侧线名：仅剥本 transport 所属设备(ownerId)的前缀;其余整键
   *  透传(远端 server 的 SSH 端口键、级联键由远端自己解析)。 */
  private wireName(pid: string): string {
    const prefix = `${this.ownerId}::`;
    return pid.startsWith(prefix) ? pid.slice(prefix.length) : pid;
  }

  async list() {
    await this.send(JSON.stringify({ action: "list" }));
  }
  private async requestPortGroups(operation?: PortGroupsOperation): Promise<PortGroupsSnapshot> {
    if (this.closed || this.ws.readyState !== WebSocket.OPEN) throw new Error("服务尚未连接");
    const request_id = `groups-${++this.portGroupsRequestId}`;
    return new Promise<PortGroupsSnapshot>((resolve, reject) => {
      const timer = setTimeout(() => {
        this.portGroupsRequests.delete(request_id);
        reject(new Error("分组请求超时，请刷新确认保存结果"));
      }, 10_000);
      this.portGroupsRequests.set(request_id, { resolve, reject, timer });
      try {
        this.ws.send(JSON.stringify(operation
          ? { action: "port_groups_update", request_id, operation }
          : { action: "port_groups_get", request_id }));
      } catch (error) {
        clearTimeout(timer);
        this.portGroupsRequests.delete(request_id);
        reject(error);
      }
    });
  }
  getPortGroups() { return this.requestPortGroups(); }
  updatePortGroups(operation: PortGroupsOperation) { return this.requestPortGroups(operation); }
  private async requestLibrary(kind: LibraryKind, changes?: LibraryChanges): Promise<LibrarySnapshot> {
    if (this.closed || this.ws.readyState !== WebSocket.OPEN) throw new Error("服务尚未连接");
    const request_id = `library-${++this.libraryRequestId}`;
    return new Promise<LibrarySnapshot>((resolve, reject) => {
      const timer = setTimeout(() => {
        this.libraryRequests.delete(request_id);
        reject(new Error("宏 / 脚本库请求超时，请刷新确认保存结果"));
      }, 10_000);
      this.libraryRequests.set(request_id, { resolve, reject, timer });
      try {
        this.ws.send(JSON.stringify(changes
          ? { action: "library_patch", request_id, kind, changes }
          : { action: "library_get", request_id, kind }));
      } catch (error) {
        clearTimeout(timer);
        this.libraryRequests.delete(request_id);
        reject(error);
      }
    });
  }
  getLibrary(kind: LibraryKind) { return this.requestLibrary(kind); }
  patchLibrary(kind: LibraryKind, changes: LibraryChanges) { return this.requestLibrary(kind, changes); }
  /** 远程形态无需主动拉:服务端 WS 打开即推 Devices 快照(ws.rs 会话入口),设备
   *  上下线再增量推送。此处空实现仅为满足接口——调用方订阅后统一触发一次。 */
  async listDevices() {}
  async resolveDevice(id: string, ssh: boolean) {
    if (!ssh) return [];
    const request_id = String(++this.resolutionId);
    let timer: ReturnType<typeof setTimeout> | undefined;
    return new Promise<string[]>((resolve, reject) => {
      this.resolutions.set(request_id, { resolve, reject });
      timer = setTimeout(() => reject(new Error("解析超时")), 9000);
      void this.send(JSON.stringify({ action: "ssh_resolve", host_id: id, request_id })).catch(reject);
    }).finally(() => {
      clearTimeout(timer);
      this.resolutions.delete(request_id);
    });
  }
  onPorts(cb: (ports: PortInfo[]) => void) {
    this.handlers.ports.add(cb);
    return () => { this.handlers.ports.delete(cb); };
  }
  async open(port: string, config: SerialConfig) {
    const state = this.ws.readyState;
    if (state !== WebSocket.OPEN && state !== WebSocket.CONNECTING) throw new Error("连接已断开");
    const wire = this.wireName(port);
    return new Promise<AcquiredResult>((resolve, reject) => {
      const request = { resolve, reject };
      this.openResolvers.set(wire, request);
      // A disconnect can reject the request before send finishes waiting for the handshake.
      void this.send(JSON.stringify({ action: "open", port: wire, config })).catch((error) => {
        if (this.openResolvers.get(wire) !== request) return;
        this.openResolvers.delete(wire);
        reject(error);
      });
    });
  }
  async close(port: string) {
    await this.send(JSON.stringify({ action: "close", port: this.wireName(port) }));
  }
  async setAlias(port: string, alias: string) {
    await this.send(JSON.stringify({ action: "set_alias", port: this.wireName(port), alias }));
  }
  async forceClose(_port: string) {
    // 强制关闭是本地特权，远程不可用（防止远程误操作踢掉他人）
    throw new Error("强制关闭仅本地可用");
  }
  async write(port: string, data: string) {
    const ws = this.ws;
    if (this.closed || ws.readyState !== WebSocket.OPEN) {
      this.handlers.error.forEach((cb) => cb("连接已断开，输入未发送"));
      return;
    }
    const wire = this.wireName(port);
    const frame = this.binaryWriteV1 ? binaryWrite(wire, data) : null;
    ws.send(frame ?? JSON.stringify({ action: "write", port: wire, data, encoding: "text" }));
  }
  async runMacro(name: string, port: string, macro: Macro, runId: string) {
    await this.send(JSON.stringify({ action: "run_macro", name, port: this.wireName(port), macro, run_id: runId }));
  }
  async runScript(name: string, port: string, script: Script, args: Record<string, string>, runId: string) {
    await this.send(JSON.stringify({ action: "run_script", name, port: this.wireName(port), script, args, run_id: runId }));
  }
  async stopScript(runId: string) {
    await this.send(JSON.stringify({ action: "stop_script", run_id: runId }));
  }
  async pauseScript(runId: string) {
    await this.send(JSON.stringify({ action: "pause_script", run_id: runId }));
  }
  async resumeScript(runId: string) {
    await this.send(JSON.stringify({ action: "resume_script", run_id: runId }));
  }
  async stopMacro(runId: string) {
    await this.send(JSON.stringify({ action: "stop_macro", run_id: runId }));
  }
  async getVersion() {
    const result = new Promise<{ version: string; enableScripting: boolean }>((resolve, reject) => {
      this.versionController = { resolve, reject };
    });
    await this.send(JSON.stringify({ action: "version" }));
    return result;
  }
  async getScriptSkill() {
    const result = new Promise<string>((resolve, reject) => {
      this.scriptSkillController = { resolve, reject };
    });
    await this.send(JSON.stringify({ action: "get_script_skill" }));
    return result;
  }
  async sshList() {
    const result = new Promise<void>((resolve, reject) => {
      this.sshListController = { resolve, reject };
    });
    await this.send(JSON.stringify({ action: "ssh_list" }));
    await result; // 数据经 onSshHosts 已推;此处等回执防"发送即成功"的假完成
  }
  async sshSave(hosts: SshHost[]) {
    if (hosts.some(h => h.sudo || !["key","agent"].includes(h.auth.type))) throw new Error("含密码的 SSH 设备请在本机主窗口管理");
    await this.send(JSON.stringify({ action: "ssh_save", hosts }));
    // 成功回执是 ssh_hosts(推送已更新订阅者);失败是 error 消息(经 onError)。
    // 此处不再等回执——save 后 UI 状态由前端持有,推送仅同步其它客户端。
  }
  async sshTest(hostId: string) {
    const result = new Promise<SshTestResult>((resolve, reject) => {
      this.sshTestControllers.set(hostId, { resolve, reject });
    });
    await this.send(JSON.stringify({ action: "ssh_test", host_id: hostId }));
    return result;
  }
  async sshFiles(hostId: string, operation: SshFileOperation): Promise<SshFileResult> {
    if (this.closed || this.ws.readyState !== WebSocket.OPEN) throw new Error("服务尚未连接");
    const request_id = `files-${++this.fileRequestId}`;
    return new Promise<SshFileResult>((resolve, reject) => {
      const timer = setTimeout(() => {
        this.fileRequests.delete(request_id);
        reject(new Error("SSH 文件请求超时，请重新打开文件面板"));
      }, 45_000);
      this.fileRequests.set(request_id, { resolve, reject, timer });
      try { this.ws.send(JSON.stringify({ action: "ssh_files", request_id, host_id: hostId, operation })); }
      catch (error) {
        clearTimeout(timer);
        this.fileRequests.delete(request_id);
        reject(error);
      }
    });
  }
  async sshNextInstance(hostId: string, base: string) {
    const result = new Promise<string>((resolve, reject) => {
      this.sshInstanceControllers.set(hostId, { resolve, reject });
    });
    await this.send(JSON.stringify({ action: "ssh_next_instance", host_id: hostId, base }));
    return result;
  }
  async sshTrustHost(hostId: string) {
    // 成功回执 Ok(message="trusted <fp>"),失败走 error(onError toast);此处以
    // 发送成功为准,指纹回显取 message 前缀——简化:等 Ok 需新增路由,收益低。
    await this.send(JSON.stringify({ action: "ssh_trust_host", host_id: hostId }));
    return "";
  }
  async resize(port: string, cols: number, rows: number) {
    await this.send(JSON.stringify({ action: "resize", port: this.wireName(port), cols, rows }));
  }

  override onConnectedChange(cb: (connected: boolean) => void) {
    const un = super.onConnectedChange(cb);
    // 订阅即回报当前状态：晚订阅者（重连期间挂载的组件）能立即拿到“已连接”
    if (this.ws.readyState === WebSocket.OPEN) cb(true);
    return un;
  }

  dispose() {
    // closed 守卫阻止随后 onclose 触发的重连；清所有定时器防旧 transport 在被 effect 丢弃后仍后台重连
    // （否则内存泄漏 + 旧 session 占着端口不释放，服务端 release_all 只在 WS 真断时触发）。
    this.closed = true;
    this.clearTimers();
    this.rejectPending(new Error("transport disposed"));
    try { this.ws.close(); } catch { /* 已关闭 */ }
  }
}

/** IPC 实现（本地模式）：Tauri invoke 命令 + event 监听。绕过 WS，进程内直连。 */
export class LocalTransport extends TransportEventBase implements Transport {
  resolveDevice(id: string, ssh: boolean) {
    return tauriInvoke<string[]>("resolve_device", { id, ssh });
  }
  readonly devId = "local"; // 接口注释见 Transport.devId
  private unlisten: Array<() => void> = [];
  /** dispose 已发生标记。setupEvents 逐个 `await listen()` 注册(异步),若 dispose
   *  先于注册完成发生(StrictMode 双挂载/effect 快速拆建),晚到的注册经 track 立即
   *  撤销——否则挂在已死实例上,事件回调永不清理成僵尸监听。 */
  private disposed = false;
  /** per-port 字节流通道。Channel 无需 unlisten，关闭走 close_port_stream 摘除。 */
  private streamChannels = new Map<string, Channel<ArrayBuffer>>();
  private inputs = new Map<string, { queued: string; done: Promise<void> }>();
  private configurationEventsReady: Promise<void>;
  private eventsReady: Promise<void>;
  private cleanup?: Promise<void>;
  private pendingUnlisten: Promise<void>[] = [];

  // Tauri 将注销函数声明为返回 void，运行时可能实际返回 Promise。
  private async unregister(un: () => void) {
    try { await un(); } catch (e) { console.error("本地事件注销失败", e); }
  }

  /** 登记注销函数;实例已销毁则注册即撤销。 */
  private track(un: () => void) {
    if (this.disposed) this.pendingUnlisten.push(this.unregister(un));
    else this.unlisten.push(un);
  }

  constructor() {
    super();
    this.eventsReady = this.setupEvents();
    this.configurationEventsReady = import("@tauri-apps/api/event").then(async ({ listen }) => {
      if (this.disposed) return;
      this.track(await listen("scripts-changed", () => this.handlers.scriptsChanged.forEach((cb) => cb())));
      if (this.disposed) return;
      this.track(await listen<PortGroupsSnapshot>("port-groups-changed", (event) =>
        this.handlers.portGroups.forEach((cb) => cb(event.payload))));
    });
    void this.configurationEventsReady.catch(() => {});
  }

  private setupEvents() {
    const setup = async () => {
      const { listen } = await import("@tauri-apps/api/event");
      const on = async <T>(name: string, handler: import("@tauri-apps/api/event").EventCallback<T>) => {
        if (!this.disposed) this.track(await listen<T>(name, handler));
      };
      // 数据走 per-port Channel 直传（open 时建），不再 listen("serial-data")。
      await on<string>("serial-opened", (e) =>
        this.handlers.opened.forEach((cb) => cb(e.payload)));
      await on<string>("serial-closed", (e) => {
        this.inputs.delete(e.payload);
        this.handlers.closed.forEach((cb) => cb(e.payload));
      });
      await on<string>("serial-disconnected", (e) => {
        this.inputs.delete(e.payload);
        this.handlers.disconnected.forEach((cb) => cb(e.payload));
      });
      await on<{ port: string; holders: number }>("serial-holders", (e) =>
        this.handlers.holders.forEach((cb) => cb(e.payload.port, e.payload.holders)));
      await on<{ message: string }>("serial-error", (e) =>
        this.handlers.error.forEach((cb) => cb(e.payload.message)));
      await on<{ run_id?: string; name: string; success: boolean; message: string }>(
        "macro-result",
        (e) =>
          this.handlers.macroResult.forEach((cb) =>
            cb(e.payload.run_id, e.payload.name, e.payload.success, e.payload.message)
          )
      );
      await on<{ run_id?: string; name: string; success: boolean; message: string }>(
        "script-result",
        (e) =>
          this.handlers.scriptResult.forEach((cb) =>
            cb(e.payload.run_id, e.payload.name, e.payload.success, e.payload.message)
          )
      );
      await on<{ run_id: string; message: string }>("script-log", (e) =>
        this.handlers.scriptLog.forEach((cb) => cb(e.payload.run_id, e.payload.message))
      );
      await on("ports-meta-changed", () =>
        this.handlers.metaChanged.forEach((cb) => cb()));
      await on("devices-changed", () => { void this.listDevices(); });
      await on<AddressNotice>("device-address", (e) =>
        this.handlers.address.forEach((cb) => cb(e.payload)));
    };
    return setup().catch((e) => console.error("本地事件订阅失败", e));
  }

  async list() {
    const ports = await tauriInvoke<PortInfo[]>("list_ports");
    this.handlers.ports.forEach((cb) => cb(ports));
  }
  async getPortGroups() {
    await this.configurationEventsReady;
    if (this.disposed) throw new Error("transport disposed");
    return tauriInvoke<PortGroupsSnapshot>("get_port_groups");
  }
  async getLibrary(kind: LibraryKind) {
    await this.configurationEventsReady;
    if (this.disposed) throw new Error("transport disposed");
    return tauriInvoke<LibrarySnapshot>("library_get", { kind });
  }
  async patchLibrary(kind: LibraryKind, changes: LibraryChanges) {
    await this.configurationEventsReady;
    if (this.disposed) throw new Error("transport disposed");
    return tauriInvoke<LibrarySnapshot>("library_patch", { kind, changes });
  }
  async updatePortGroups(operation: PortGroupsOperation) {
    await this.configurationEventsReady;
    if (this.disposed) throw new Error("transport disposed");
    return tauriInvoke<PortGroupsSnapshot>("update_port_groups", { operation });
  }
  /** 主动拉设备在线快照(事件只触发拉取,状态以后端为唯一真相)。 */
  async listDevices() {
    try {
      const devices = await tauriInvoke<{ id: string; online: boolean }[]>("list_devices");
      this.handlers.devices.forEach((cb) => cb(devices));
    } catch (e) {
      console.error("拉取设备状态失败", e);
    }
  }
  onPorts(cb: (ports: PortInfo[]) => void) {
    this.handlers.ports.add(cb);
    return () => { this.handlers.ports.delete(cb); };
  }
  async open(port: string, config: SerialConfig) {
    const chan = new Channel<ArrayBuffer>();
    // ≥1024B fetch 二进制 / <1024B eval new Uint8Array([..]).buffer，两侧都产出 ArrayBuffer。
    // new Uint8Array(buf) 是零拷贝视图，xterm.write 直接消费。
    chan.onmessage = (buf: ArrayBuffer) => {
      const bytes = new Uint8Array(buf);
      this.handlers.data.forEach((cb) => cb(port, bytes));
    };
    this.inputs.delete(port);
    this.streamChannels.set(port, chan);
    // 后端返回 AcquireResult 枚举：{kind:"opened"|"attached",config,holders,resolved}
    // (resolved=服务端解析后的 map 键;本地 UI 恒传真键,resolved≈port,此处不用)
    let r: { kind: string; config: SerialConfig; holders?: number };
    try {
      r = await tauriInvoke<{ kind: string; config: SerialConfig; holders?: number }>(
        "open_port_stream",
        { port, config, onEvent: chan }
      );
    } catch (e) {
      // 结构化错误载荷 {message, ssh?}(非 open 命令的其它 reject 保持纯文本兼容)
      const openErr: OpenError =
        typeof e === "object" && e !== null && "message" in (e as Record<string, unknown>)
          ? (e as unknown as OpenError)
          : { message: String(e) };
      throw Object.assign(new Error(openErr.message), openErr);
    }
    if (r.kind === "opened") {
      return { port, opened: true, config: r.config, holders: r.holders ?? 1 };
    }
    return { port, opened: false, config: r.config, holders: r.holders ?? 1 };
  }
  async close(port: string) {
    try {
      await this.inputs.get(port)?.done;
      await tauriInvoke("close_port_stream", { port });
    } finally {
      this.streamChannels.delete(port);
    }
  }
  async setAlias(port: string, alias: string) {
    await tauriInvoke("set_port_alias", { port, alias });
  }
  async forceClose(port: string) {
    this.inputs.delete(port);
    await tauriInvoke("force_close_port", { port });
    this.streamChannels.delete(port); // 后端 PortClosed 已摘，前端同步清引用
  }
  write(port: string, data: string): Promise<void> {
    if (this.disposed) return Promise.resolve();
    const active = this.inputs.get(port);
    if (active) {
      if (active.queued.length + data.length > 1024 * 1024) {
        this.handlers.error.forEach((cb) => cb("输入队列已满，本次输入未发送"));
        return Promise.resolve();
      }
      active.queued += data;
      return active.done;
    }
    const input = { queued: "", done: Promise.resolve() };
    this.inputs.set(port, input);
    input.done = (async () => {
      try {
        do {
          await invoke("write_port", { port, data });
          if (this.inputs.get(port) !== input) break;
          data = input.queued;
          input.queued = "";
        } while (data.length > 0);
      } catch (error) {
        if (!this.disposed) this.handlers.error.forEach((cb) => cb(String(error)));
      } finally {
        if (this.inputs.get(port) === input) this.inputs.delete(port);
      }
    })();
    return input.done;
  }
  async runMacro(name: string, port: string, macro: Macro, runId: string) {
    await tauriInvoke("run_macro", { name, port, macro, runId });
  }
  async runScript(name: string, port: string, script: Script, args: Record<string, string>, runId: string) {
    await tauriInvoke("run_script", { name, port, script, args, runId });
  }
  async stopScript(runId: string) {
    await tauriInvoke("stop_script", { runId });
  }
  async pauseScript(runId: string) {
    await tauriInvoke("pause_script", { runId });
  }
  async resumeScript(runId: string) {
    await tauriInvoke("resume_script", { runId });
  }
  async stopMacro(runId: string) {
    await tauriInvoke("stop_macro", { runId });
  }
  async getVersion() {
    const { getVersion } = await import("@tauri-apps/api/app");
    const version = await getVersion();
    return { version, enableScripting: true }; // 本地主权:脚本恒可用
  }
  async getScriptSkill() {
    return tauriInvoke<string>("get_script_skill");
  }
  async sshList() {
    const hosts = await tauriInvoke<SshHost[]>("ssh_list");
    this.handlers.sshHosts.forEach((cb) => cb(hosts)); // 推送语义对齐 Remote
  }
  async sshSave(hosts: SshHost[]) {
    const changed = hosts.find(h => (h.auth.type === "password" && h.auth.password) ||
      ((h.auth.type === "shared" || h.auth.type === "encrypted") && !h.auth.fingerprint) ||
      (h.sudo && !h.sudo.fingerprint));
    let verified: string | undefined;
    if (changed) {
      verified = await tauriInvoke<string>("ssh_login_probe", {
        host: changed.host, port: changed.port, legacy: !!changed.allowLegacyMac,
      });
      if (!window.confirm("请核对 SSH 主机指纹后再关联凭据\n" +
          changed.username + "@" + changed.host + ":" + changed.port + "\n" + verified +
          "\n允许有端点访问权的客户端使用此登录。")) throw new Error("已取消凭据绑定");
    }
    await tauriInvoke("ssh_save", { hosts, verified });
    await this.sshList();
  }
  async sshTest(hostId: string) {
    const [ok, message, ssh] = await tauriInvoke<[boolean, string, SshOpenError?]>("ssh_test", { hostId });
    this.handlers.sshTestResult.forEach((cb) => cb(hostId, ok, message));
    return ssh ? { ok, message, ssh } : { ok, message };
  }
  async sshNextInstance(hostId: string, base: string) {
    return tauriInvoke<string>("ssh_next_instance", { hostId, base });
  }
  async sshFiles(hostId: string, operation: SshFileOperation): Promise<SshFileResult> {
    if (this.disposed) throw new Error("transport disposed");
    return tauriInvoke<SshFileResult>("ssh_files", { hostId, operation });
  }
  async sshTrustHost(hostId: string, fingerprint: string) {
    return tauriInvoke<string>("ssh_trust_host", { hostId, fingerprint });
  }
  async resize(port: string, cols: number, rows: number) {
    await tauriInvoke("resize_port", { port, cols, rows });
  }

  override onConnectedChange(cb: (connected: boolean) => void) {
    const un = super.onConnectedChange(cb);
    cb(true); // IPC 永远已连接
    return un;
  }

  dispose() {
    if (this.cleanup) return this.cleanup;
    this.disposed = true;
    this.pendingUnlisten = this.unlisten.splice(0).map((fn) => this.unregister(fn));
    // 不调 close_port_stream：保持“端口随窗口 Destroyed 释放”的现有语义。
    // 仅清前端引用；后端通道由 Destroyed 的 remove_window 兜底。
    this.inputs.clear();
    this.streamChannels.clear();
    // 先等两个注册流程退出，再等待包括晚到监听在内的所有注销请求。
    this.cleanup = Promise.allSettled([this.eventsReady, this.configurationEventsReady])
      .then(async () => { await Promise.all(this.pendingUnlisten.splice(0)); });
    return this.cleanup;
  }
}

/** 按运行形态创建 Transport：本地 → IPC；远程窗口/Web → WS。形态判定唯一入口 getMode()。 */
export function createTransport(): Transport {
  if (getMode() === "local") return new LocalTransport();
  const { host, port, secure } = getRemoteFromUrl() ?? loadConn();
  return new RemoteTransport(host, port, "remote", secure);
}
