import { needsCode, sshState, useServiceActions } from "./connection-state";
import { useCallback, useEffect, useMemo, useReducer, useRef, useState } from "react";
import { DeviceManager, LinkedSshEditor, type ManagerTarget } from "./components/device-manager";
import { inventory, pending, useDeviceLinks, withoutMember } from "./device-links";
import type {
  ActionId,
  AddressNotice,
  ConnConfig,
  CaptureSession,
  Macro,
  PaneDir,
  PaneHalf,
  PaneNode,
  PortId,
  PortInfo,
  PortRow,
  RemoteDevice,
  Script,
  ScriptRunCard,
  MacroRunCard,
  SerialConfig,
  SrvSettings,
  SshHost,
  SshOpenError,
  SshTestState,
  TermInstance,
} from "./types";
import { leafGroupIds } from "./pane-tree";
import {
  DEFAULT_CONFIG,
  alignRemotesId,
  copyText,
  defaultCaptureName,
  displayPortName,
  downloadJson,
  getMode,
  initConn,
  isTauri,
  loadConfig,
  loadScriptArgs,
  mergeChunks,
  parsePortId,
  persistMacros,
  validateRemoteNickname,
  persistScriptArgs,
  persistScripts,
  portIdOf,
  sanitizeFileName,
  saveConfig,
  saveConn,
  sshTabTarget,
  tauriInvoke,
  wireToPid,
} from "./lib";
import { initialSession, sessionReducer } from "./store";
import {
  isMacroLike,
  isScriptLike,
  loadMacros,
  loadScripts,
  type LibrarySpec,
  useNamedLibrary,
} from "./library";
import { LocalTransport, RemoteTransport, type OpenError, type Transport } from "./transport";
import { usePortGroups } from "./use-port-groups";
import { sharedLibrarySource } from "./shared-library";
import type { DeviceShareAddress } from "./device-share";
import { useShareClipboard } from "./use-share-clipboard";
import { DeviceShareDialog } from "./components/device-share";
import { ConnectionColorsDialog } from "./components/connection-colors-dialog";
import { connectionColorKey, loadConnectionColors, saveConnectionColors, type ConnectionColors } from "./connection-colors";
import { AccessDialog } from "./components/access-dialog";
import { accessOrigin, DEFAULT_ACCESS_PORT, fetchAccessStatus, logoutWebAccess, verifyWebAccess, type PublicAccessStatus } from "./access";
import {
  AddressNoticeDialog,
  RecoveredAddress,
  ConfirmDialog,
  ExportMacrosDialog,
  ExportScriptsDialog,
  GroupView,
  MacroEditor,
  MacroPalette,
  ScriptPalette,
  PortPalette,
  newStep,
  CompositePortLabel,
  RemoteDialog,
  DeviceDetailDialog,
  type DeviceDetailInfo,
  PortDetailDialog,
  type PortDetailInfo,
  RunCards,
  ScriptEditor,
  ScriptRunParamsDialog,
  ScriptSkillDialog,
  SearchBar,
  SerialConfigDialog,
  SettingsPage,
  SshAuthDialog,
  SshManagerDialog,
  SshEditDialog,
  SshTrustDialog,
  sshAuthLabel,
  TermView,
  validateMacro,
  type SettingsCategoryId,
} from "./components";
import {
  PORT_LIST_VIEW_KEY, loadPortListView, MacroRow, NamedLibraryPanel, PortsPanel,
  ScriptRow, type PortGroupView, type PortListView,
} from "./components/sidebar";
import { Approvals } from "./components/credentials";
import { SshFileWorkspace } from "./components/ssh-file-workspace";
import { TitleBar } from "./components/titlebar";
import { ContextMenu, type ContextMenuItem } from "./components/context-menu";
import { ConnectionLauncher, WorkspaceSettingsMenu, WorkspaceSidebar, type WorkspacePanel } from "./components/workspace";
import {
  IconAlert,
  IconClose,
  IconInfo,
  IconPower,
  IconTrash,
} from "./icons";
import { getTheme, subscribe, themeDefOf, toggleTheme, type Theme } from "./theme";
import { eventToCombo, findAction } from "./shortcuts";

type Activity = { rx: number; tx: number };

/** 把 SerialConfig 渲染成仪器读数字符串：115200 8N1 · LF */
function formatConfig(c: SerialConfig): string {
  const db = ({ eight: "8", seven: "7", six: "6", five: "5" } as Record<string, string>)[c.data_bits] ?? c.data_bits;
  const sb = ({ one: "1", two: "2" } as Record<string, string>)[c.stop_bits] ?? c.stop_bits;
  const pa = ({ none: "N", odd: "O", even: "E" } as Record<string, string>)[c.parity] ?? c.parity;
  const le = ({ lf: "LF", crlf: "CRLF", cr: "CR" } as Record<string, string>)[c.line_ending] ?? c.line_ending.toUpperCase();
  return `${c.baud_rate} ${db}${pa}${sb} · ${le}`;
}

/**
 * 双通道 TX/RX 活动指示——签名元素。
 * rAF 轮询读取活动时间戳（来自真实数据面：onData=RX，onWrite=TX），
 * 命令式刷新 LED 的 data-active，避免每帧 React 重渲染。
 * prefers-reduced-motion 下 CSS 关闭过渡，LED 仍如实反映流量（只是不脉动）。
 */
function Leds({ port, activityRef }: { port: string; activityRef: React.MutableRefObject<Map<string, Activity>> }) {
  const rxRef = useRef<HTMLSpanElement>(null);
  const txRef = useRef<HTMLSpanElement>(null);
  useEffect(() => {
    let raf = 0;
    const THRESHOLD = 280;
    const loop = () => {
      const e = activityRef.current.get(port);
      const now = performance.now();
      const rxOn = !!e && now - e.rx < THRESHOLD;
      const txOn = !!e && now - e.tx < THRESHOLD;
      if (rxRef.current) rxRef.current.setAttribute("data-active", String(rxOn));
      if (txRef.current) txRef.current.setAttribute("data-active", String(txOn));
      raf = requestAnimationFrame(loop);
    };
    raf = requestAnimationFrame(loop);
    return () => cancelAnimationFrame(raf);
  }, [port, activityRef]);
  return (
    <div className="txrx">
      <div className="txrx__group">
        <span className="led" data-dir="rx" ref={rxRef} />
        <span className="txrx__label rx">RX</span>
      </div>
      <div className="txrx__group">
        <span className="led" data-dir="tx" ref={txRef} />
        <span className="txrx__label tx">TX</span>
      </div>
    </div>
  );
}

/** 宏库差异面（模块级常量：仅依赖导入，引用稳定，供 useNamedLibrary 挂载加载不重跑）。 */
const MACRO_SPEC: LibrarySpec<Macro> = {
  label: "宏",
  isItemLike: isMacroLike,
  validateItem: (m) => validateMacro(m),
  newItem: () => ({ description: "", steps: [newStep("send")] }),
  importBase: "导入的宏",
  importHint: '导入失败：未找到有效宏（需 {"名称": {steps:[...]}} 或单个宏）',
  collapsedKey: "macro-groups-collapsed",
  load: loadMacros,
  persist: persistMacros,
};

/** 脚本库差异面。 */
const SCRIPT_SPEC: LibrarySpec<Script> = {
  label: "脚本",
  isItemLike: isScriptLike,
  validateItem: (s) => (s.code.trim() ? null : "脚本代码不能为空"),
  newItem: () => ({ code: "// 在此写 JS 脚本\n" }),
  importBase: "导入的脚本",
  importHint: '导入失败：未找到有效脚本（需 {"名称": {code:"..."}} 或单个脚本）',
  collapsedKey: "script-groups-collapsed",
  load: loadScripts,
  persist: persistScripts,
};

/** Web/远程窗口：把单连接配置派生为单设备列表（id 固定 "remote"，无 localStorage 持久化）。 */
function initRemoteFromConn(c: ConnConfig): RemoteDevice[] {
  return [{ id: "remote", host: c.host, port: c.port, securePort: c.secure ? c.port : undefined }];
}

type AddressTarget = { label: string; ssh?: SshHost; device?: RemoteDevice };

/** 换址通知对应的连接（按 id 实时查本地注册表）：ssh 回退 user@host，远程服务回退 host:port。
 *  连接已被删除时返回 undefined——通知随之失效。 */
function addressTarget(notice: AddressNotice, hosts: SshHost[], remotes: RemoteDevice[]): AddressTarget | undefined {
  if (notice.kind === "ssh") {
    const ssh = hosts.find((h) => h.id === notice.id);
    return ssh && { label: ssh.nickname?.trim() || `${ssh.username}@${ssh.host}`, ssh };
  }
  const device = remotes.find((d) => d.id === notice.id);
  return device && { label: device.nickname?.trim() || `${device.host}:${device.port}`, device };
}

/**
 * Serial Studio 前端主组件（Tauri 与浏览器共用）。
 * 数据面走 Transport（本地 IPC / 远程 WS），控制面走 Tauri invoke。
 * 仪器风布局：活动栏 + 可收起次侧栏 + 通道条 + 主终端区。
 */
type SshIssue = { error: SshOpenError } & ({ pid: PortId } | { hostId: string });

export default function App() {
  // 运行形态（唯一判定点 lib.ts::getMode）：本地桌面 / 远程窗口 / Web
  const mode = getMode();
  const isRemote = mode === "remote-window";
  const isLocal = mode === "local";
  // ===== 会话状态（reducer）：transport 事件回调会读写的领域状态统一于此。
  // 事件回调只 dispatch（永不 stale），不再需要 per-state 的 ref 镜像。见 store.ts。
  const [session, dispatch] = useReducer(sessionReducer, initialSession);
  const { portsByDev, devOnline, openPorts, portAttempts, disconnectedPorts, portConfigs, groups, layout, focusedGroupId } = session;
  // 唯一的快照镜像：bindTransport（空依赖、只绑一次）读最新会话状态用（重连重放的端口清单）。
  const sessionRef = useRef(session);
  sessionRef.current = session;
  /** 宏运行卡片:runId → MacroRunCard(贯穿 running→done,并发各自,就地切换)。 */
  const [macroRuns, setMacroRuns] = useState<Map<string, MacroRunCard>>(new Map());
  // devOnline[devId]：该设备 WS/IPC 是否就绪，驱动折叠卡状态点（reducer 内）。
  /** 全局连接标志（兼容旧消费方：通道条/Web 远程提示）。本地看 devOnline["local"]，远程看任一就绪。 */
  const connected = isLocal ? !!devOnline["local"] : Object.values(devOnline).some(Boolean);
  /** editor-group 分栏：每个 group = 标签栏 + 终端区。端口唯一归属一个 group（不扇出）。reducer 内。 */
  /** 拖拽分栏时的落点高亮（{overGroupId, overHalf} | null；onDragEnd/Leave 清）。 */
  const [dropHint, setDropHint] = useState<{ overGroupId: string; overHalf: PaneHalf } | null>(null);
  /** group 终端容器 DOM 集合（GroupView 上报）。TermView 经 DOM reparent 挪入对应容器，
   *  跨 group 搬 tab 只换容器、组件不重建 → 保 scrollback。 */
  const [groupContainers, setGroupContainers] = useState<Map<string, HTMLDivElement>>(new Map());
  const setGroupContainer = useCallback((groupId: string, el: HTMLDivElement | null) => {
    setGroupContainers((prev) => {
      const m = new Map(prev);
      if (el) m.set(groupId, el);
      else m.delete(groupId);
      return m;
    });
  }, []);
  const [errorMsg, setErrorMsg] = useState("");
  const [notice, setNotice] = useState("");
  const [pendingPort, setPendingPort] = useState<string | null>(null);
  const [serialConfig, setSerialConfig] = useState<SerialConfig>(loadConfig);
  const [connConfig, setConnConfig] = useState<ConnConfig>(initConn);
  const [accessStatus, setAccessStatus] = useState<PublicAccessStatus | null>();
  const [accessCheck, setAccessCheck] = useState(0);
  const [accessError, setAccessError] = useState("");
  const [remoteAccess, setRemoteAccess] = useState<RemoteDevice | null>(null);
  const [webAccessOpen, setWebAccessOpen] = useState(false);
  const secureWeb = !isTauri() && location.protocol === "https:";
  const sameHttpService = location.protocol === "http:" && connConfig.host === location.hostname &&
    connConfig.port === Number(location.port || 80);
  const allowHttpVerification = !isTauri() && sameHttpService && accessStatus?.allow_http === true;
  const canOpenHttps = accessStatus?.https_available !== false;
  const showWebAccess = webAccessOpen && allowHttpVerification && !accessStatus?.authenticated;
  const webAccessRequired = secureWeb && accessStatus?.enabled === true && !accessStatus.authenticated;
  const webAccessWaiting = secureWeb && accessStatus === undefined;
  const readOnlySsh = !isLocal && accessStatus?.enabled === true;
  // 已知远程设备列表：桌面端先空（mount effect 异步 invoke load_remotes 填充，见下）；
  // Web/远程窗口由 connConfig 派生单设备（不持久化）。
  const [remotes, setRemotes] = useState<RemoteDevice[]>(() =>
    isLocal ? [] : initRemoteFromConn(connConfig),
  );
  // remotes 的快照镜像：cmdTransport 空依赖化后经此读最新列表(web 改连换 key)。
  const remotesRef = useRef(remotes);
  remotesRef.current = remotes;
  // 展开的远程设备卡（= 需要连接）。桌面端先空（mount effect 加载 remotes 后全展开 → 自动重连）；
  // Web/远程窗口默认展开其唯一设备。
  const [expandedRemotes, setExpandedRemotes] = useState<Set<string>>(() =>
    isLocal ? new Set() : new Set(["remote"]),
  );
  const [remoteOpen, setRemoteOpen] = useState(false);
  const [remotesReady, setRemotesReady] = useState(!isLocal);
  const [shareOpen, setShareOpen] = useState(false);
  const [sharedDevice, setSharedDevice] = useState<DeviceShareAddress | null>(null);
  const [remoteInput, setRemoteInput] = useState<{ host: string; port: number; nickname: string; mac?: string; securePort?: number; tlsOnly?: boolean; verifyHttp?: boolean }>({ host: "", port: 18700, nickname: "" });
  /** 设备详情弹窗：存 id 而非设备快照——App 侧按 id 实时查找注入，改名/状态变化即时刷新。 */
  /** 通用设备详情弹窗目标(remote/ssh 按 id 实时查本地注册表;meta = 级联补充卡,
   *  按 device.id 从端口行实时查元数据;local = 本机)。 */
  const [deviceDetail, setDeviceDetail] = useState<
    { kind: "remote" | "ssh" | "local" | "meta"; id?: string } | null
  >(null);
  /** 端口详情弹窗目标(按 pid 实时查行;行消失 → 弹窗自然关闭)。 */
  const [portDetail, setPortDetail] = useState<PortId | null>(null);
  // ===== SSH 设备（注册表在所连 server 侧；经 transport ssh_* 面读写） =====
  const [sshHosts, setSshHosts] = useState<SshHost[]>([]);
  const [manager, setManager] = useState<ManagerTarget | null>(null);
  const [sshReady, setSshReady] = useState(false);
  const [sshManagerOpen, setSshManagerOpen] = useState(false);
  /** 独立编辑弹窗的设备（右键「编辑设备」/认证失败弹窗直达，不经管理列表）；null = 关。 */
  const [sshEditDirect, setSshEditDirect] = useState<{ host: SshHost; duplicate?: boolean } | null>(null);
  const sshTesting = useRef(new Map<string, symbol>());
  const [sshTests, setSshTests] = useState<Map<string, SshTestState>>(new Map());
  /** SSH open 失败的交互闭环态：弹认证重输/指纹确认弹窗(host 按渲染时 id 现查,不存快照)。 */
  const [sshIssue, setSshIssue] = useState<SshIssue | null>(null);
  /** 换址通知队列(桌面本地形态):绑定 MAC 的连接原地址不可达,等用户核对候选地址。
   *  一次只弹一条;同一连接的新通知替换旧的(后端在用户决定前不会重复提示)。 */
  const [recovered, setRecovered] = useState<(AddressNotice & { expires: number })[]>([]);
  useEffect(() => {
    if (!recovered.length) return;
    const timer = window.setTimeout(() => {
      setRecovered(prev => prev.filter(item => item.expires > Date.now()));
    }, Math.max(0, recovered[0].expires - Date.now()));
    return () => window.clearTimeout(timer);
  }, [recovered]);
  const [addressNotices, setAddressNotices] = useState<AddressNotice[]>([]);
  // sshHosts 的快照镜像:bindTransport 空依赖、只绑一次,回调里读最新注册表用。
  const sshHostsRef = useRef(sshHosts);
  sshHostsRef.current = sshHosts;
  const [srvSettings, setSrvSettings] = useState<SrvSettings | null>(null);
  /** 设置页当前分类（null=关闭）。原 settings/about/shortcuts 三个模态开关合一。 */
  const [settingsCategory, setSettingsCategory] = useState<SettingsCategoryId | null>(null);
  /** 脚本运行卡片:runId → ScriptRunCard(贯穿 running→done,并发各自,就地切换)。logs 为 log() 实时累积。 */
  const [scriptRuns, setScriptRuns] = useState<Map<string, ScriptRunCard>>(new Map());
  /** 脚本上次运行参数(脚本名 → 键值):参数收集框预填,二次运行只改要动的参数。
   *  localStorage 持久化(三形态统一);点「运行」时写入,「取消」不写。 */
  const [scriptArgs, setScriptArgs] = useState<Record<string, Record<string, string>>>(loadScriptArgs);
  /** 未查看的失败结果 runId 集合(驱动活动栏红角标;打开对应面板即清——"查看"清偿提醒)。 */
  const [macroUnseen, setMacroUnseen] = useState<Set<string>>(new Set());
  const [scriptUnseen, setScriptUnseen] = useState<Set<string>>(new Set());
  // runs 的 ref 镜像:断线等事件回调里读"当前谁在 running"(避免 setState updater 内收集副作用的 StrictMode 双跑)
  const macroRunsRef = useRef<Map<string, MacroRunCard>>(new Map());
  const scriptRunsRef = useRef<Map<string, ScriptRunCard>>(new Map());
  useEffect(() => {
    macroRunsRef.current = macroRuns;
    scriptRunsRef.current = scriptRuns;
  }, [macroRuns, scriptRuns]);
  /** 当前展开日志的卡片 runId(null = 收起);一次展开一个卡片。 */
  const [expandedLog, setExpandedLog] = useState<string | null>(null);
  // ===== 终端记录落盘(capture)(local 形态;会话级不持久化,headless/web 不涉及) =====
  /** pid → 记录会话(终端底部条渲染模型)。 */
  const [captureSessions, setCaptureSessions] = useState<Map<PortId, CaptureSession>>(new Map());
  // ref 镜像:onData 热路径与 flush 定时器读最新态(回调闭包不 stale)。
  const captureSessionsRef = useRef(captureSessions);
  captureSessionsRef.current = captureSessions;
  /** pid → 待写字节队列(onData 入队,flush 定时器消费;与渲染解耦故只住 ref)。 */
  const captureQueuesRef = useRef(new Map<PortId, { chunks: Uint8Array[]; bytes: number }>());
  /** 在途写盘的口集合(同口单飞:上批未落盘前不发起下批,防同 id 并发写乱序)。 */
  const captureInflightRef = useRef(new Set<PortId>());
  /** 记录条显隐:按端口独立开关(右键菜单),会话级不持久化,**默认隐藏**——
   *  Map 缺项即隐藏,点开过的口记 true。全局偏好曾试过一版,"所有 tab 一起动"
   *  不符合直觉(各串口记录各的),改 per-port。 */
  const [recBarByPort, setRecBarByPort] = useState<Map<PortId, boolean>>(new Map());
  /** 切换某口的记录条显隐;其余端口不受影响。 */
  const toggleRecBar = useCallback((pid: PortId) => {
    setRecBarByPort((prev) => {
      const n = new Map(prev);
      n.set(pid, !(n.get(pid) ?? false));
      return n;
    });
  }, []);
  const setCaptureSession = useCallback((pid: PortId, s: CaptureSession | undefined) => {
    setCaptureSessions((prev) => {
      const n = new Map(prev);
      if (s) n.set(pid, s);
      else n.delete(pid);
      return n;
    });
  }, []);
  type ActivityView = "ports" | "macros" | "scripts" | null;
  // A null activity keeps the icon rail visible while the remembered panel stays mounted.
  const [activity, setActivity] = useState<ActivityView>("ports");
  const lastActivity = useRef<WorkspacePanel>("ports");
  if (activity) lastActivity.current = activity;
  const sidebarPanel = activity ?? lastActivity.current;
  const [sidebarQuery, setSidebarQuery] = useState("");
  const [connectionLauncherOpen, setConnectionLauncherOpen] = useState(false);
  /** 打开对应面板即视为"已查看" → 清未读红角标。 */
  useEffect(() => {
    if (activity === "macros") setMacroUnseen(new Set());
    if (activity === "scripts") setScriptUnseen(new Set());
  }, [activity]);
  /** 侧栏宽度(可拖动调整,localStorage 持久化,clamp 180–480)。 */
  const [sidebarWidth, setSidebarWidth] = useState(() => {
    const saved = Number(localStorage.getItem("sidebar-width"));
    return saved >= 180 && saved <= 480 ? saved : 280;
  });
  /** 连接列表视图(default/groups)。原属 PortsPanel 内部态,上提以驱动面板 ··· 菜单切换。 */
  const [listView, setListView] = useState<PortListView>(loadPortListView);
  useEffect(() => {
    try { localStorage.setItem(PORT_LIST_VIEW_KEY, listView); }
    catch { /* 持久化失败不影响切换 */ }
  }, [listView]);
  /** 分隔条(Splitter)行为参数(VS Code 手势模型,手感不对调这里):
   *  MIN_W/MAX_W 是「面板」宽度上下限(侧栏总宽 = 面板 + 图标栏 RAIL_W);
   *  COLLAPSE_X:展开态鼠标(相对卡片左缘)左推越过此线收起;
   *  EXPAND_DX:收起后自「武装点」(收起瞬间/按下时的鼠标位)右拖该距离才展开。
   *  展开阈值=武装点+80 ∈ (136,200) 恒大于 COLLAPSE_X → 两阈值无重叠区间,
   *  慢速拖动不会折叠↔展开来回震荡。 */
  const SPLITTER_RAIL_W = 56;
  const SPLITTER_MIN_W = 200;
  const SPLITTER_MAX_W = 480;
  const SPLITTER_COLLAPSE_X = 120;
  const SPLITTER_EXPAND_DX = 80;
  /** 串口分组折叠（本地卡 / 远程设备卡），key=devId，localStorage 持久化。 */
  const [portCollapsed, setPortCollapsed] = useState<Set<string>>(() => new Set(JSON.parse(localStorage.getItem("port-groups-collapsed") ?? "[]") as string[]));
  const togglePortGroup = (devId: string) =>
    setPortCollapsed((prev) => {
      const next = new Set(prev);
      if (next.has(devId)) next.delete(devId); else next.add(devId);
      localStorage.setItem("port-groups-collapsed", JSON.stringify([...next]));
      return next;
    });
  /** 脚本指南对话框;skillText 首次打开时拉取并缓存(null=未拉/拉取中),skillFailed 标记失败可重试。 */
  const [skillOpen, setSkillOpen] = useState(false);
  const [skillText, setSkillText] = useState<string | null>(null);
  const [skillFailed, setSkillFailed] = useState(false);
  const fetchSkill = useCallback(() => {
    setSkillText(null);
    setSkillFailed(false);
    // 注意:非本地态依赖 remotes[0] 同步派生自 connConfig(引用计数 effect 只换 transport 实例不换 id)
    const t = transportsRef.current.get(isLocal ? "local" : remotes[0]?.id ?? "");
    // transport 未建(如 Web 连接未就绪):置失败给出重试入口,而非永久「加载中…」
    if (!t) {
      setSkillFailed(true);
      return;
    }
    t.getScriptSkill().then(setSkillText).catch(() => setSkillFailed(true));
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [isLocal]);
  /** 待收集参数的脚本名(非 null=弹参数收集框);null=关闭。 */
  const [pendingRun, setPendingRun] = useState<string | null>(null);
  const [searchOpen, setSearchOpen] = useState(false);
  const [searchFocusRequest, setSearchFocusRequest] = useState(0);
  const [macroPaletteOpen, setMacroPaletteOpen] = useState(false);
  const [scriptPaletteOpen, setScriptPaletteOpen] = useState(false);
  const [portPaletteOpen, setPortPaletteOpen] = useState(false);
  /** 通用确认弹窗状态（替代原生 confirm）。null = 关闭。 */
  const [confirmState, setConfirmState] = useState<{
    title: string;
    icon?: React.ReactNode;
    message: string;
    confirmText: string;
    tone?: "primary" | "danger";
    onConfirm: () => void;
  } | null>(null);

  // ===== 宏/脚本库（泛型 useNamedLibrary，差异面见 MACRO_SPEC/SCRIPT_SPEC）=====
  // ui 三件套：确认弹窗 / 轻提示 / 错误横幅（库内部行为与文案由此触达宿主）。
  // 定时器先清旧的再设新的——否则第 2 条横幅会被第 1 条的旧定时器提前清掉（互踩）。
  const noticeTimer = useRef<number | null>(null);
  const errorTimer = useRef<number | null>(null);
  const libNotify = useCallback((msg: string, ms = 4000) => {
    setNotice(msg);
    if (noticeTimer.current !== null) clearTimeout(noticeTimer.current);
    noticeTimer.current = window.setTimeout(() => setNotice(""), ms);
  }, []);
  const libError = useCallback((msg: string, ms = 5000) => {
    setErrorMsg(msg);
    if (errorTimer.current !== null) clearTimeout(errorTimer.current);
    errorTimer.current = window.setTimeout(() => setErrorMsg(""), ms);
  }, []);
  const { links, problem: linksProblem, update: updateLinks, adopt: adoptLinks } = useDeviceLinks(isLocal, libError);
  // ===== 运行结果 toast:宏/脚本完成时若对应面板不可见,右下角浮出结果,点击打开面板;
  // 也承载连接反馈等无面板消息(panel 省略,点击仅关闭) =====
  type Toast = { id: number; ok: boolean; text: string; panel?: "macros" | "scripts" };
  const [toasts, setToasts] = useState<Toast[]>([]);
  const toastSeq = useRef(0);
  const pushToast = useCallback((ok: boolean, text: string, panel?: "macros" | "scripts") => {
    const id = ++toastSeq.current;
    setToasts((prev) => [...prev.slice(-3), { id, ok, text, panel }]); // 最多同时 4 条
    window.setTimeout(() => setToasts((prev) => prev.filter((t) => t.id !== id)), ok ? 3000 : 6000);
  }, []);
  const services = useServiceActions(remotes, devOnline, pushToast);
  // 事件回调里读当前活动面板(避免闭包过期;activityRef 已被 LED 活动时间戳占用,故名 activityViewRef)
  const activityViewRef = useRef<ActivityView>(null);
  // 最后展开的面板:分隔条拖窄自动折叠后,右拖再展开时还原到它(初始/兜底「连接」)
  const lastExpandedRef = useRef<NonNullable<ActivityView>>("ports");
  useEffect(() => {
    activityViewRef.current = activity;
    if (activity) lastExpandedRef.current = activity;
  }, [activity]);
  // 库内确认(删除/解散)onConfirm 完成后自动关弹窗——对齐重构前各 handler 末尾的 setConfirmState(null)
  const libConfirm = useCallback((s: {
    title: string;
    icon?: React.ReactNode;
    message: string;
    confirmText: string;
    tone?: "primary" | "danger";
    onConfirm: () => void | Promise<void>;
  }) => {
    setConfirmState({
      ...s,
      onConfirm: async () => {
        await s.onConfirm();
        setConfirmState(null);
      },
    });
  }, []);
  const libUI = useMemo(
    () => ({ confirm: libConfirm, notify: libNotify, error: libError }),
    [libConfirm, libNotify, libError]
  );
  // The command transport stays stable while library adapters follow the selected service.
  const transportsRef = useRef<Map<string, Transport>>(new Map());
  /** 命令面 transport:**按形态**而非 pid 的 devId 选择——桌面恒 local(远程设备的
   *  口由本地 manager 复合键路由到后端 DeviceClient,pid 直达);web/远窗恒唯一
   *  RemoteTransport(所有口都是所连远端的)。此前按 devId 选,远程设备/镜像口的
   *  devId 在 transportsRef 里查不到对应 transport,open/write 静默失败。
   *  remotes 经 ref 读取(web 改连换 key)——**绝不能进依赖**:本回调是
   *  cmdTransport→openPort→bindTransport 身份链的头,一旦随 remotes 变化,本地
   *  transport effect 会拆掉重建(注释自称"常驻"却守不住),重建窗口内后端
   *  devices-changed 等事件无人监听→首添设备卡死"连接中…";已开端口的 RX
   *  Channel 也随旧实例作废(串口变哑)。 */
  const cmdTransport = useCallback(
    (): Transport | undefined =>
      transportsRef.current.get(isLocal ? "local" : (remotesRef.current[0]?.id ?? "")),
    // isLocal 是模块常量(getMode 逐 render 同值);remotesRef 每 render 刷新
    // eslint-disable-next-line react-hooks/exhaustive-deps
    []
  );
  // Browser connections resolve the web origin outside the service. SSH resolves on its server.
  const detailHost = deviceDetail?.kind === "ssh"
    ? sshHosts.find((h) => h.id === deviceDetail.id)?.host
    : isLocal && deviceDetail?.kind === "remote" ? remotes.find((d) => d.id === deviceDetail.id)?.host : undefined;
  const [resolution, setResolution] = useState<{ host: string; ips: string[] }>();
  useEffect(() => {
    setResolution(undefined);
    const transport = cmdTransport();
    if (!detailHost || !deviceDetail?.id || !transport) return;
    let active = true;
    void transport.resolveDevice(deviceDetail.id, deviceDetail.kind === "ssh")
      .catch(() => [])
      .then((ips) => { if (active) setResolution({ host: detailHost, ips }); });
    return () => { active = false; };
  }, [cmdTransport, detailHost, deviceDetail, connected]);
  const resolvedRows = !detailHost ? [] : resolution?.host !== detailHost
    ? [{ label: "解析 IP", value: "解析中…" }]
    : resolution.ips.length === 0 ? [{ label: "解析 IP", value: "未能解析" }]
    : resolution.ips.filter((ip) => ip !== detailHost).map((ip) => ({
      label: ip.includes(":") ? "IPv6" : "IPv4", value: ip, copy: true,
    }));
  const libraryScope = isLocal ? "local" : `${remotes[0]?.host}:${remotes[0]?.port}`;
  const macroSource = useMemo(() => sharedLibrarySource<Macro>("macros", libraryScope, cmdTransport), [libraryScope, cmdTransport]);
  const scriptSource = useMemo(() => sharedLibrarySource<Script>("scripts", libraryScope, cmdTransport), [libraryScope, cmdTransport]);
  const macroLib = useNamedLibrary(MACRO_SPEC, libUI, macroSource);
  const scriptLib = useNamedLibrary(SCRIPT_SPEC, libUI, scriptSource);
  // 解构成 JSX 原名，侧栏/编辑器零改动
  const {
    items: macros,
    editing,
    editorName,
    editorItem: editorMacro,
    editorError,
    setEditorName,
    setEditorItem: setEditorMacro,
    openEditor: openMacroEditor,
    saveDef: saveMacroDef,
    askDelete: deleteMacro,
    renameItemGroup: renameMacroGroup,
    askDissolve: askDissolveMacroGroup,
    importFile: onImportFile,
    collapsed: macroCollapsed,
    toggleGroup: toggleMacroGroup,
    groupNames: macroGroupNames,
    reload: reloadMacros,
  } = macroLib;
  const {
    items: scripts,
    editing: editingScript,
    editorName: editorScriptName,
    setEditorName: setEditorScriptName,
    editorItem: editorScript,
    setEditorItem: setEditorScript,
    editorError: editorScriptError,
    openEditor: openScriptEditor,
    saveDef: saveScriptDef,
    askDelete: deleteScript,
    renameItemGroup: renameScriptGroup,
    askDissolve: askDissolveScriptGroup,
    importFile: onImportScripts,
    collapsed: scriptCollapsed,
    toggleGroup: toggleScriptGroup,
    groupNames: scriptGroupNames,
    reload: reloadScripts,
  } = scriptLib;
  /** 正在编辑别名的端口 + 触发位置（null = 未编辑）。
   *  where 必要：打开端口同时在「端口列表」和「tab 栏」两处出现，若都只按 port 判定，
   *  两处会各挂一个 InlineAliasInput 互抢焦点、随即互触 blur 全部关闭（表现为进不去编辑态）。
   *  where 把编辑态钉在触发处，杜绝两个 input 并存。 */
  const [aliasEdit, setAliasEdit] = useState<{ port: string; where: "list" | "tab" } | null>(null);
  const [connectionColors, setConnectionColors] = useState(() => isLocal ? loadConnectionColors() : new Map<string, ConnectionColors>());
  const [colorEdit, setColorEdit] = useState<{ key: string; label: string; draft: ConnectionColors } | null>(null);
  const [colorError, setColorError] = useState("");
  const [tabMenu, setTabMenu] = useState<{ port: PortId; groupId: string; x: number; y: number } | null>(null);
  useEffect(() => {
    if (tabMenu && !openPorts.includes(tabMenu.port)) setTabMenu(null);
  }, [tabMenu, openPorts]);
  const sshCreatingRef = useRef(false);
  const [sshCreating, setSshCreating] = useState(false);
  /** 宏批量导出对话框是否打开。 */
  const [exportMacrosOpen, setExportMacrosOpen] = useState(false);
  const [exportScriptsOpen, setExportScriptsOpen] = useState(false);
  const [version, setVersion] = useState("");
  const [scriptEnabled, setScriptEnabled] = useState(false);
  const [serviceError, setServiceError] = useState("");
  const [theme, setThemeState] = useState<Theme>(() => getTheme());

  /** 每设备 Transport 的回调取消函数（dispose 时清理）。 */
  const unsubsByDev = useRef<Map<string, (() => void)[]>>(new Map());
  /** 每远程设备上次连接地址（host:port）；变化时强制销毁重建（Web 改连接 / 编辑设备 host）。 */
  const remoteAddrRef = useRef<Map<string, string>>(new Map());
  const terminalsRef = useRef<Map<string, TermInstance>>(new Map());
  const importInputRef = useRef<HTMLInputElement>(null);
  const scriptImportInputRef = useRef<HTMLInputElement>(null);
  /** 端口 → 所属 group 反查（每 render 重建；端口唯一归属一个 group）。 */
  const groupOfPort: Map<string, string> = new Map();
  for (const g of Object.values(groups)) for (const p of g.ports) groupOfPort.set(p, g.id);
  /** 全局活动端口 = 聚焦 group 的活动端口（派生）。channel-strip / macro / 搜索等消费者零改动。 */
  const activePort = groups[focusedGroupId]?.activePort ?? "";

  // dev 不变量校验：INV-1 端口唯一归属、INV-3 layout 叶子集 == groups 键集
  useEffect(() => {
    if (!(import.meta as any).env?.DEV) return;
    const seen = new Set<string>();
    for (const g of Object.values(groups)) for (const p of g.ports) {
      if (seen.has(p)) console.error("[INV-1] 端口同时在多个 group:", p);
      seen.add(p);
    }
    const leaves = leafGroupIds(layout);
    const gkeys = Object.keys(groups);
    if (leaves.length !== gkeys.length || leaves.some((k) => !groups[k])) {
      console.error("[INV-3] layout 叶子 != groups:", leaves, gkeys);
    }
  }, [groups, layout]);
  /** 快捷键处理器表：每 render 用最新闭包刷新；dispatchAction 经 ref 读，菜单/action 闭包不陈旧。
   *  Partial：terminal 作用域（zoom）不经此 dispatch（在 xterm handler 内自处理）。 */
  const handlersRef = useRef<Partial<Record<ActionId, (arg?: string) => void>>>({});
  const dispatchAction = useCallback((action: ActionId, arg?: string) => {
    handlersRef.current[action]?.(arg);
  }, []);
  /** per-port 字节流活动时间戳——驱动 TX/RX LED。 */
  const activityRef = useRef<Map<string, Activity>>(new Map());
  const touch = (port: string, dir: "rx" | "tx") => {
    const e = activityRef.current.get(port) ?? { rx: 0, tx: 0 };
    e[dir] = performance.now();
    activityRef.current.set(port, e);
  };

  // Library visibility is independent from permission to execute remote scripts.
  const showScripts = true;

  /** pid → 列表行（经 sessionRef 直读最新态）：稳定回调（openPort 等）与 render
   *  作用域共用同一访问器——ingest 定型的 pid 与结构化元数据（kind/device）的
   *  唯一查询口。查不到（列表未到达/端口已移除）返回 undefined，调用方各自回退。 */
  const portRowOf = useCallback((pid: PortId): PortRow | undefined => {
    for (const rows of Object.values(sessionRef.current.portsByDev)) {
      const row = rows.find((r) => r.pid === pid);
      if (row) return row;
    }
    return undefined;
  }, []);
  const portInfoOf = (pid: PortId): PortInfo | undefined => portRowOf(pid);
  /** 端点是否无串口参数语义（SSH 等）：线上 kind 优先（kind!=="serial"）；老
   *  server 缺 kind 回退 pid 首段 ∈ sshHosts（桌面形态可靠；web 形态首段是连接桶，
   *  回退失灵——老 server + web 的误弹是已知遗留，升级 server 即愈）。 */
  const isNonSerialPid = (pid: PortId): boolean => {
    const k = portRowOf(pid)?.kind;
    return k !== undefined ? k !== "serial" : sshHosts.some((h) => h.id === parsePortId(pid).devId);
  };
  /** pid → SSH 设备（结构化 device.id 优先；老 server 回退首段）。认证/指纹闭环
   *  与 issue 弹窗共用——web 形态 pid 首段是连接桶，回退查不中。 */
  const sshHostOfPid = (pid: PortId): SshHost | undefined =>
    sshHosts.find((h) => h.id === (portRowOf(pid)?.device?.id ?? parsePortId(pid).devId));

  const colorKeyOf = (pid: PortId) => {
    const row = portRowOf(pid);
    const base = row ? undefined : portRowOf(pid.replace(/@\d+$/, ""));
    return connectionColorKey(pid, row ?? (base?.kind === "ssh" ? base : undefined), sshHostOfPid(pid)?.id);
  };
  const colorsOf = (pid: PortId) => {
    if (!isLocal || (!colorEdit && !connectionColors.size)) return undefined;
    const key = colorKeyOf(pid);
    return colorEdit?.key === key ? colorEdit.draft : connectionColors.get(key);
  };
  const editColors = (pid: PortId) => {
    const key = colorKeyOf(pid);
    const row = portRowOf(pid);
    const label = key.startsWith("ssh:")
      ? row?.device?.label ?? devLabelOf(pid) ?? displayPortName(pid)
      : row?.alias || displayPortName(pid);
    setColorError("");
    setColorEdit({ key, label, draft: connectionColors.get(key) ?? {} });
  };
  const saveColors = () => {
    if (!colorEdit) return;
    const { key, draft } = colorEdit;
    const next = new Map(connectionColors);
    if (draft.tab || draft.cursor) next.set(key, draft);
    else next.delete(key);
    try {
      saveConnectionColors(next);
      setConnectionColors(next);
      setColorEdit(null);
    } catch {
      setColorError("无法保存连接配色，请重试。");
    }
  };

  const openingPortsRef = useRef(new Map<PortId, {
    transport: Transport; config: SerialConfig; alias?: string; dismissed: boolean; releasing: boolean;
  }>());
  const openPort = useCallback(async (pid: PortId, config: SerialConfig, groupId?: string, alias?: string) => {
    const transport = cmdTransport();
    const previous = openingPortsRef.current.get(pid);
    if (previous && previous.transport === transport) {
      if (previous.dismissed && !previous.releasing) {
        previous.dismissed = false;
        dispatch({ type: "port_open_started", pid, config: previous.config, alias: previous.alias, groupId });
      }
      return;
    }
    dispatch({ type: "port_open_started", pid, config, alias, groupId });
    if (!transport) {
      dispatch({ type: "port_open_failed", pid, message: "服务尚未连接，请连接后重试。" });
      return;
    }
    const request = { transport, config, alias, dismissed: false, releasing: false };
    const hadPort = sessionRef.current.openPorts.includes(pid);
    openingPortsRef.current.set(pid, request);
    let acquired = false;
    try {
      const res = await transport.open(pid, config);
      acquired = true;
      if (request.dismissed || openingPortsRef.current.get(pid) !== request) return;
      if (cmdTransport() !== transport) {
        dispatch({ type: "port_open_failed", pid, message: "服务连接已变更，请重试。" });
        return;
      }
      dispatch({ type: "port_acquired", pid, config: res.config });
      if (!res.opened) {
        // 附加到已开端口：请求的 config 被忽略，告知实际配置。SSH 等非串口无
        // 波特率语义（线上 kind 判别；老 server 缺省按串口文案）。
        const k = portRowOf(pid)?.kind;
        libNotify(
          k !== undefined && k !== "serial"
            ? `已加入 ${displayPortName(pid)}（当前 ${res.holders} 人在线）。`
            : `已加入 ${displayPortName(pid)}（当前 ${res.holders} 人在线）；端口沿用既有配置 ${res.config.baud_rate} 波特、换行 ${res.config.line_ending.toUpperCase()}。如需修改配置，请强制关闭该端口后重新打开。`,
          8000
        );
      }
      if (alias !== undefined && res.opened) {
        void transport.setAlias(pid, alias).then(() => transport.list()).catch((e) => {
          libError(`设置别名失败：${String(e)}，请重试或检查配置目录写入权限`);
        });
      } else if (alias !== undefined) {
        libNotify("端口已被其它会话打开，本次别名未生效。");
      }
    } catch (e) {
      if (request.dismissed || openingPortsRef.current.get(pid) !== request) return;
      if (cmdTransport() !== transport) {
        dispatch({ type: "port_open_failed", pid, message: "服务连接已变更，请重试。" });
        return;
      }
      const ssh = (e as OpenError)?.ssh;
      const detail = e instanceof Error ? e.message : String(e);
      const message = ssh?.kind === "other" ? ssh.message : detail.replace(/^串口 .+? 打开失败: /, "");
      dispatch({ type: "port_open_failed", pid, message });
      if (ssh && ssh.kind !== "other") {
        setSshIssue({ pid, error: ssh });
      }
    } finally {
      if (request.dismissed && (acquired || hadPort) && cmdTransport() === transport) {
        request.releasing = true;
        await transport.close(pid).catch(() => {});
      }
      if (openingPortsRef.current.get(pid) === request) openingPortsRef.current.delete(pid);
    }
  }, [libNotify, libError, cmdTransport, portRowOf]);

  /** 取走该口记录队列的剩余积压并合并(状态转换点收尾用);空队列返回 null。
   *  只碰 ref,故 useCallback([]) 稳定。 */
  const takeCaptureQueue = useCallback((pid: PortId): Uint8Array | null => {
    const q = captureQueuesRef.current.get(pid);
    if (!q || q.chunks.length === 0) return null;
    const merged = mergeChunks(q.chunks);
    q.chunks = [];
    q.bytes = 0;
    return merged;
  }, []);

  /** 收尾某口记录会话:先等在途批落盘(立即 end 会与其共享 fd 交错——相邻两批顺序
   *  颠倒),再 capture_end 单命令原子完成 "尾批 + flush + 摘句柄"。onFail 供换文件
   *  路径 toast;关 tab 路径静默。换文件场景等待期间新会话的批会延长等待至兜底,
   *  属预期(保旧文件尾批顺序)。 */
  const finishCapture = useCallback(
    (pid: PortId, s: { id: number }, tail: Uint8Array | null, onFail?: (e: unknown) => void) => {
      void waitInflight(captureInflightRef.current, pid).then(() => {
        void tauriInvoke("capture_end", { id: s.id, data: tail ? Array.from(tail) : null }).catch((e) =>
          onFail?.(e),
        );
      });
    },
    [],
  );

/** 等某口在途批落盘(单飞标志清零):100ms 轮询,≤1s 兜底强制放行。
 *  只碰传入集合的读侧,不动标志本身——标志唯一属主是 flush 定时器的 .finally。 */
function waitInflight(inflight: Set<PortId>, pid: PortId): Promise<void> {
  return new Promise((resolve) => {
    let waits = 0;
    const step = () => {
      if (waits++ < 10 && inflight.has(pid)) {
        setTimeout(step, 100);
        return;
      }
      resolve();
    };
    step();
  });
}

/** 从分栏与端口清单移除端口（关端口共用：用户主动关 + 远端被关）。状态变更全在 reducer；
 *  此处仅清终端实例/活动时间戳等会话级资源（副作用不进 reducer）。 */
  const prunePort = useCallback((pid: PortId) => {
    const request = openingPortsRef.current.get(pid);
    if (request) request.dismissed = true;
    setSshIssue((issue) => issue && "pid" in issue && issue.pid === pid ? null : issue);
    terminalsRef.current.delete(pid);
    activityRef.current.delete(pid);
    // 记录会话收尾:等在途批落盘后,尾批积压 + flush + 摘句柄原子完成
    // (极端下 end 失败/忘调也无泄漏——句柄随进程退出由 OS 兜底)
    const ls = captureSessionsRef.current.get(pid);
    if (ls?.id !== undefined) {
      const tail = takeCaptureQueue(pid);
      finishCapture(pid, { id: ls.id }, tail);
    }
    captureSessionsRef.current.delete(pid);
    captureQueuesRef.current.delete(pid);
    // per-port 记录条显隐一并回收(默认隐藏语义:重开即全新状态,不残留上次的展开)
    setRecBarByPort((prev) => {
      const n = new Map(prev);
      n.delete(pid);
      return n;
    });
    dispatch({ type: "prune_port", pid });
  }, [finishCapture, setRecBarByPort, takeCaptureQueue]);

  /** 记录默认名的设备标识:结构化 device.label 优先(SSH/级联属主都有),回退
   *  remotes 昵称/键首段。本地口返回 undefined。 */
  const devLabelOf = useCallback((pid: PortId): string | undefined => {
    const d = portRowOf(pid)?.device;
    if (d && d.via !== "local") return d.label;
    const { devId } = parsePortId(pid);
    if (devId === "local") return undefined;
    return remotesRef.current.find((r) => r.id === devId)?.nickname ?? devId;
  }, [portRowOf]);

  /** 选记录文件(原生保存对话框)→ 开始记录。用户取消不动现状;换文件先收尾旧句柄。
   *  对话框悬停期间旧会话保持 recording:flush 定时器照常写旧文件,数据零丢失。 */
  const selectCaptureFile = useCallback(
    async (pid: PortId) => {
      const prev = captureSessionsRef.current.get(pid);
      const defaultName = prev?.defaultName ?? defaultCaptureName(pid, devLabelOf(pid));
      try {
        const t = await tauriInvoke<{ id: number; path: string } | null>("capture_begin", { defaultName });
        if (!t) return; // 用户取消
        // await 后重读:端口可能已在对话框悬停期间被移除(如设备断开触发 prunePort,
        // 当时 idle 无从清起)——立即收掉刚开的档,不得给死端口登记会话,否则句柄挂到
        // 进程退出,且同 pid 重开会无 UI 地静默续录
        if (!sessionRef.current.openPorts.includes(pid)) {
          void tauriInvoke("capture_end", { id: t.id, data: null }).catch(() => {});
          libNotify(`端口已关闭,未开始记录:${t.path}`);
          return;
        }
        // 仍有旧句柄(换文件)则 "尾批写旧文件 + flush + 摘句柄" 原子完成——两条 IPC
        // 会交错,单条不会
        const cur = captureSessionsRef.current.get(pid);
        if (cur?.id !== undefined && cur.id !== t.id) {
          const tail = takeCaptureQueue(pid);
          finishCapture(pid, { id: cur.id }, tail, (e) => libError(`旧记录收尾失败:${String(e)}`));
        }
        captureQueuesRef.current.set(pid, { chunks: [], bytes: 0 });
        setCaptureSession(pid, { id: t.id, path: t.path, defaultName, state: "recording" });
      } catch (e) {
        libError(`选择记录文件失败:${String(e)}`);
      }
    },
    [devLabelOf, libError, libNotify, setCaptureSession, takeCaptureQueue, finishCapture],
  );

  /** 记录中 → 暂停;暂停 → 继续(同一文件追加)。暂停路径与 finishCapture 同一保序
   *  纪律:先翻 paused 停止入队 → 等在途批落盘 → 补写尾批(记录=终端所见,已上屏
   *  数据不丢且顺序不乱);暂停期间 RX 照常上屏但不入队。尾批失败静默(磁盘类错误
   *  由定时器主路径 toast 报告)。 */
  const toggleCapture = useCallback(
    (pid: PortId) => {
      const s = captureSessionsRef.current.get(pid);
      if (!s || s.id === undefined || s.state === "error") return;
      if (s.state === "recording") {
        const tail = takeCaptureQueue(pid);
        setCaptureSession(pid, { ...s, state: "paused" });
        const id = s.id;
        void waitInflight(captureInflightRef.current, pid).then(() => {
          if (!tail) return;
          // 尾批也参与单飞协议(占标志):若用户在等待期点了"继续",定时器的新批次
          // 会因 has(pid) 被挡住,直到尾批落地——文件内顺序 = 终端所见顺序
          captureInflightRef.current.add(pid);
          void tauriInvoke("capture_write", { id, data: Array.from(tail) })
            .catch(() => {})
            .finally(() => captureInflightRef.current.delete(pid));
        });
      } else {
        setCaptureSession(pid, { ...s, state: "recording", error: undefined });
      }
    },
    [setCaptureSession, takeCaptureQueue],
  );

  const stopTabCapture = (pid: PortId) => {
    const current = captureSessionsRef.current.get(pid);
    const tail = takeCaptureQueue(pid);
    const next = new Map(captureSessionsRef.current);
    next.delete(pid);
    captureSessionsRef.current = next;
    setCaptureSession(pid, undefined);
    captureQueuesRef.current.delete(pid);
    if (current?.id !== undefined) {
      finishCapture(pid, { id: current.id }, tail, (e) => libError(`记录保存失败：${String(e)}`));
    }
  };

  const toggleTabCapture = (pid: PortId) => {
    if (!isLocal || !sessionRef.current.openPorts.includes(pid)) return;
    if (captureSessionsRef.current.get(pid)?.id !== undefined) {
      stopTabCapture(pid);
    } else {
      setRecBarByPort((previous) => new Map(previous).set(pid, true));
      void selectCaptureFile(pid);
    }
  };

  // 攒批刷盘:onData 热路径只入队(零 await),此处 500ms 定时合并追加。同口单飞
  // (上批在途则留到下 tick,防同 id 并发写乱序);写失败 → 停会话 + toast。
  useEffect(() => {
    if (!isLocal) return;
    const timer = setInterval(() => {
      for (const [pid, q] of captureQueuesRef.current) {
        if (q.chunks.length === 0 || captureInflightRef.current.has(pid)) continue;
        const s = captureSessionsRef.current.get(pid);
        if (!s || s.state !== "recording" || s.id === undefined) {
          // 暂停/删除态理论队列恒空(转换点已收尾);此处残留仅是错位瞬间,丢弃保平安
          q.chunks = [];
          q.bytes = 0;
          continue;
        }
        const merged = mergeChunks(q.chunks);
        q.chunks = [];
        q.bytes = 0;
        const { id } = s;
        captureInflightRef.current.add(pid);
        void tauriInvoke("capture_write", { id, data: Array.from(merged) })
          .catch((e) => {
            // 会话同一性校验:关 tab/换文件后迟到的失败不得误伤新会话或弹假警报
            const cur = captureSessionsRef.current.get(pid);
            if (cur?.id === id) {
              setCaptureSession(pid, { ...cur, state: "error", error: String(e) });
              libError(`记录写入失败(${displayPortName(pid)}),已停止记录:${String(e)}`);
            }
          })
          .finally(() => captureInflightRef.current.delete(pid));
      }
    }, 500);
    return () => clearInterval(timer);
  }, [isLocal, libError, setCaptureSession]);

  /** 把 Transport 的所有事件绑到指定 devId。事件回调只 dispatch（永不 stale），
   *  重连重放经 sessionRef 读最新会话状态。返回取消函数。 */
  const bindTransport = useCallback((devId: string, t: Transport): (() => void)[] => {
    /** 某 devId 掉线:运行中卡片转"已中止"失败态(不删除——结果可回看,而非静默蒸发)。
     *  只转 running——已完成(✓/✗)的结果是既成事实,断线不该把它翻写成失败。
     *  被中断的进未读角标;面板不可见时 toast(与自然完成的反馈通道对齐)。
     *  transport 断连(WS 整体)与设备离线(DeviceClient 单设备)两路共用。 */
    const abortRunningFor = (downDev: string) => {
      const interruptedMacros = [...macroRunsRef.current.entries()].filter(
        ([, c]) => c.devId === downDev && c.status === "running"
      );
      const interruptedScripts = [...scriptRunsRef.current.entries()].filter(
        ([, c]) => c.devId === downDev && c.status === "running"
      );
      if (interruptedMacros.length) {
        setMacroUnseen((prev) => new Set([...prev, ...interruptedMacros.map(([rid]) => rid)]));
        if (activityViewRef.current !== "macros") {
          pushToast(false, `连接断开，宏「${interruptedMacros.map(([, c]) => c.name).join("」「")}」已中止`, "macros");
        }
      }
      if (interruptedScripts.length) {
        setScriptUnseen((prev) => new Set([...prev, ...interruptedScripts.map(([rid]) => rid)]));
        if (activityViewRef.current !== "scripts") {
          pushToast(false, `连接断开，脚本「${interruptedScripts.map(([, c]) => c.name).join("」「")}」已中止`, "scripts");
        }
      }
      setScriptRuns((prev) => {
        const n = new Map(prev);
        for (const [rid, card] of n) {
          if (card.devId === downDev && card.status === "running") {
            n.set(rid, { ...card, status: "done", success: false, message: "连接断开，已中止" });
          }
        }
        return n;
      });
      setMacroRuns((prev) => {
        const n = new Map(prev);
        for (const [rid, card] of n) {
          if (card.devId === downDev && card.status === "running") {
            n.set(rid, { ...card, status: "done", success: false, message: "连接断开，已中止" });
          }
        }
        return n;
      });
    };
    /** 某 devId 上线:重放断开待重连的端口(首次连上时集合为空 → 空操作)。 */
    const replayDisconnected = (upDev: string) => {
      const st = sessionRef.current;
      for (const pid of st.disconnectedPorts) {
        if (parsePortId(pid).devId !== upDev || !st.openPorts.includes(pid)) continue;
        void openPort(pid, st.portConfigs[pid] ?? DEFAULT_CONFIG);
      }
    };
    // 补拉初始快照:事件是增量推送,窗口加载/刷新后早已在线的设备不会再发
    // 事件——不补拉,设备卡会永悬"连接中…"(此前只能手点重连触发 Offline/Online 沿)。
    // 远程形态为空实现(服务端 WS 打开即推快照)。
    void t.listDevices();
    return [
      t.onPorts((list) => dispatch({ type: "ports_listed", devId, ports: list })),
      t.onConnectedChange((conn) => {
        dispatch({ type: "dev_online", devId, online: conn });
        if (conn) {
          t.list();
          replayDisconnected(devId);
        } else {
          abortRunningFor(devId);
        }
      }),
      // 设备在线快照(桌面:后端 DeviceClientManager;远程:透传远端 ss 的设备表)。
      // 设备级上下线与 transport 级连接共用同一套中止/重放语义。
      t.onDevices((devices) => {
        // 桌面形态 id 对齐:后端握手学习把设备段名从占位 uuid 替换为对端实例 id
        // (段名=实例 id),Devices 推送随之带新 id。按 host:port 对齐 remotes 并写回
        // remotes.json(唯一写者仍是前端 save_remotes)。时序保证(后端先迁移后
        // online)使占位 id 从未有端口桶/打开的 tab——替换是纯增量,无需迁移键。
        if (isLocal) {
          const { list, renamed } = alignRemotesId(remotesRef.current, devices);
          if (renamed.size > 0) {
            remotesRef.current = list;
            setRemotes(list);
            // Device validation resolves the new instance ID from the persisted service list.
            void tauriInvoke("save_remotes", {remotes: list})
              .then(() => adoptLinks(renamed)).catch(e => libError(String(e)));
            // 折叠键跟随替换(旧占位 id 的展开态迁移到学习 id)
            setExpandedRemotes((prev) => {
              const next = new Set<string>();
              for (const id of prev) next.add(renamed.get(id) ?? id);
              return next;
            });
            // 详情弹窗若开着同一设备,跟随 id 替换(否则按旧 id 查找失败而静默关闭)
            setDeviceDetail((prev) =>
              prev?.kind === "remote" && prev.id ? { ...prev, id: renamed.get(prev.id) ?? prev.id } : prev
            );
          }
        }
        let anyOnline = false;
        for (const d of devices) {
          dispatch({ type: "dev_online", devId: d.id, online: d.online });
          if (d.online) {
            anyOnline = true;
            replayDisconnected(d.id);
          } else {
            abortRunningFor(d.id);
          }
        }
        // 列表是合并视图,刷新一次即可(勿在循环内逐设备拉——D 台在线会放大 D 倍)
        if (anyOnline) t.list();
      }),
      // 换址通知(仅桌面本地形态收到):后端已自动经找回地址连上 → 轻提示实际地址;
      // 否则排队,由用户核对候选后选择。
      t.onAddress((notice) => {
        const label = addressTarget(notice, sshHostsRef.current, remotesRef.current)?.label ?? notice.host;
        const expires = Date.now() + 5 * 60_000;
        setRecovered(prev => {
          const rest = prev.filter(n => n.kind !== notice.kind || n.id !== notice.id);
          return notice.used && notice.saveToken ? [...rest, { ...notice, expires }] : rest;
        });
        if (notice.used) {
          setAddressNotices(prev => prev.filter(n => n.kind !== notice.kind || n.id !== notice.id));
          if (notice.saveToken) return;
          const target = addressTarget(notice, sshHostsRef.current, remotesRef.current);
          const hint = target?.ssh?.auth.type === "config" ? "请在本机 SSH Config 中修改地址" : "如需保存，请编辑连接并核对凭据";
          libNotify("已通过 " + notice.used + " 连接「" + label + "」。" + hint, 8000);
          return;
        }
        setAddressNotices((prev) => [
          ...prev.filter((n) => n.kind !== notice.kind || n.id !== notice.id),
          notice,
        ]);
      }),
      t.onData((port, data) => {
        const pid = wireToPid(devId, port); // 本地线名即 pid;远程线名加设备前缀
        touch(pid, "rx"); // 签名：收到字节 → RX 亮
        terminalsRef.current.get(pid)?.term.write(data);
        // 记录入队(仅 recording 收;热路径只 push,写盘在 flush 定时器)。
        // data 是 decodeDataFrame 每帧新分配的数组,可直接留存。
        const ls = captureSessionsRef.current.get(pid);
        if (ls?.state === "recording" && data.length > 0) {
          const q = captureQueuesRef.current.get(pid) ?? { chunks: [], bytes: 0 };
          q.chunks.push(data);
          q.bytes += data.length;
          // 内存护栏:单口积压上限 8MB(UI 冻结/后台标签堆积时丢最旧保最新)
          while (q.bytes > 8 * 1024 * 1024 && q.chunks.length > 1) {
            const head = q.chunks[0]!;
            q.bytes -= head.length;
            q.chunks.shift();
          }
          captureQueuesRef.current.set(pid, q);
        }
      }),
      t.onPortOpened((port) => {
        t.list();
        // 端口重新可用(本会话 reopen 或别处)→ 清该 tab 断开标记。保留占有权方案下
        // holder 真在、物理层已重建,清红是正确的(非上一版的"假绿")。
        dispatch({ type: "port_opened_evt", devId, port });
      }),
      t.onPortClosed((port) => {
        // 端口全局关闭（末位释放/被强制关闭）：清掉本会话的标签、终端与分栏归属
        const pid = wireToPid(devId, port);
        if (sessionRef.current.openPorts.includes(pid) && !openingPortsRef.current.has(pid)) prunePort(pid);
        t.list();
      }),
      // 被服务端强制关闭(踢):连接保留,清 tab 并明示原因。tab 删除即移出 openPorts,
      // 此后任何重连重放都不含它(踢人不被自愈机制抢回);主动重开 = 侧栏重新点击。
      // 与广播 Closed 的到达次序无关——两侧 prune 幂等,toast 只由这里发。
      t.onKicked((port) => {
        const pid = wireToPid(devId, port);
        prunePort(pid);
        pushToast(false, `${displayPortName(pid)} 已被服务端强制关闭`);
        t.list();
      }),
      t.onPortDisconnected((port) => {
        // 设备物理断开:保留 tab(scrollback 可继续看),仅标"已断开"待手动重连。
        // 不动 openPorts/terminalsRef/groups——重连后 onData 自动接回同一 term。
        dispatch({ type: "port_disconnected_evt", devId, port });
        t.list();
      }),
      t.onHolders(() => t.list()),
      t.onMetaChanged(() => {
        // 别名等元数据变更（本机或别的客户端改的）→ 及时刷新，不必等串口事件
        t.list();
      }),
      t.onScriptsChanged(() => {
        // Macro and script changes share the server library invalidation channel.
        void reloadMacros();
        void reloadScripts();
      }),
      t.onError((msg) => {
        libError(msg);
      }),
      t.onMacroResult((runId, name, success, message) => {
        // 更新对应卡片 running→done(card 不在则忽略,理论上 runMacro 已 set)。
        if (!runId) return;
        setMacroRuns((prev) => {
          const card = prev.get(runId);
          if (!card) return prev;
          return new Map(prev).set(runId, { ...card, status: "done", success, message });
        });
        // 成功结果 3s 后自动消失;失败保留(× 手动关),避免错过错误。
        if (success) setTimeout(() => setMacroRuns((prev) => { const n = new Map(prev); n.delete(runId); return n; }), 3000);
        if (!success) setMacroUnseen((prev) => new Set(prev).add(runId)); // 红角标(打开面板清偿)
        // 面板不可见时浮 toast(命令面板跑宏最常见:activity 还停在 ports)
        if (activityViewRef.current !== "macros") {
          pushToast(success, `宏「${name}」${success ? "完成" : `失败：${message ?? ""}`}`, "macros");
        }
      }),
      t.onScriptResult((runId, name, success, message) => {
        if (!runId) return;
        setScriptRuns((prev) => {
          const card = prev.get(runId);
          if (!card) return prev;
          return new Map(prev).set(runId, { ...card, status: "done", success, message });
        });
        if (!success) setScriptUnseen((prev) => new Set(prev).add(runId));
        if (activityViewRef.current !== "scripts") {
          pushToast(success, `脚本「${name}」${success ? "完成" : `失败：${message ?? ""}`}`, "scripts");
        }
      }),
      t.onScriptLog((runId, message) => {
        // 未知 runId 忽略(防 MCP run_id="" 污染);每卡片 logs cap 1000(滚动)。
        if (!runId) return;
        setScriptRuns((prev) => {
          const card = prev.get(runId);
          if (!card) return prev;
          const logs = card.logs.length >= 1000 ? [...card.logs.slice(1), message] : [...card.logs, message];
          return new Map(prev).set(runId, { ...card, logs });
        });
      }),
    ];
  }, [openPort, prunePort, reloadMacros, reloadScripts, libError, pushToast, adoptLinks]);

  // 本地 Transport 常驻（devId="local"）：IPC 不随 connConfig 重连——重建会丢 per-port RX Channel，
  // 导致改服务监听设置后串口"变哑"（发得出收不到，重开才好）。重建窗口还会丢
  // devices-changed 等事件（首添设备卡"连接中…"的根因）——**不变量:bindTransport
  // 必须身份稳定**(其依赖链 openPort→cmdTransport 已 ref 化/空依赖,勿再引入状态依赖)。
  useEffect(() => {
    if (!isLocal) return;
    const devId = "local";
    const t = new LocalTransport();
    transportsRef.current.set(devId, t);
    unsubsByDev.current.set(devId, bindTransport(devId, t));
    return () => {
      unsubsByDev.current.get(devId)?.forEach((fn) => fn());
      unsubsByDev.current.delete(devId);
      t.dispose();
      transportsRef.current.delete(devId);
    };
  }, [isLocal, bindTransport]);

  // 设备卡状态收敛看门狗:任一设备非 online(undefined=未知悬"连接中…"/false=离线)
  // 时兜底轮询设备快照。devices-changed 事件链任何一环丢失(加载竞态/webview 事件
  // 异常/后端早于监听上线/快照 false 后 Online 沿丢失)都不再导致状态永悬——后端
  // 已连上而前端不知情时 ≤1s 自动对齐。配合 dev_online reducer 幂等,离线期间的
  // 周期轮询零重渲染;全部在线时每秒仅一次空扫描。
  useEffect(() => {
    if (!isLocal) return;
    const tick = setInterval(() => {
      const st = sessionRef.current;
      if (!remotes.some((r) => st.devOnline[r.id] !== true)) return;
      transportsRef.current.get("local")?.listDevices();
    }, 1000);
    return () => clearInterval(tick);
  }, [isLocal, remotes]);

  // SSH 注册表同步：命令面 transport 就绪 → 订阅推送 + 拉一次初值。注册表在所连
  // server 侧(桌面=本机 ss,web=远端 ss),meta 广播(别名变更等)驱动的重拉走通用
  // refreshPorts 路径;此处只管生命周期。connected 变化(重连)时重订阅重拉。
  useEffect(() => {
    if (!connected) return;
    const t = cmdTransport();
    if (!t) return;
    // ssh_hosts 变化(本端增删改/别的客户端写)后重拉端口列表:SSH 桶的端点行随
    // 注册表生灭,不重拉则被删设备的行残留(侧栏幽灵卡)。
    const un1 = t.onSshHosts((hosts) => {
      setSshHosts(hosts);
      setSshReady(true);
      t.list();
    });
    void t.sshList().catch(() => {/* 拉取失败:onError 已有通用提示 */});
    return () => {
      un1();
    };
    // cmdTransport 身份稳定(ref 化);connected 是唯一重订阅触发器
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [connected]);

  useEffect(() => {
    if (isLocal) return;
    let origin: string;
    try { origin = secureWeb ? location.origin : accessOrigin(connConfig.host, connConfig.port, false); }
    catch { return; }
    if (!secureWeb && origin !== location.origin) {
      setAccessStatus(null);
      setWebAccessOpen(false);
      return;
    }
    const controller = new AbortController();
    let checking = false;
    const check = async () => {
      if (checking) return;
      checking = true;
      try {
        const status = await fetchAccessStatus(origin, controller.signal);
        if (!controller.signal.aborted) {
          setAccessStatus(status);
          setAccessError("");
        }
      } catch {
        if (secureWeb && !controller.signal.aborted) setAccessError("无法确认远程访问状态，请重试");
      } finally { checking = false; }
    };
    void check();
    const timer = window.setInterval(() => void check(), 5_000);
    return () => { controller.abort(); window.clearInterval(timer); };
  }, [isLocal, secureWeb, connConfig.host, connConfig.port, accessCheck]);

  // Rebuild the WebSocket when an HTTP session gains or loses its authorization cookie.
  const httpAuthenticated = allowHttpVerification && accessStatus?.authenticated === true;
  // 远程 Transport 引用计数（按需）——仅 Web/远程窗口形态:前端直连远端 ss。
  // 桌面形态远程设备已下沉到后端(DeviceClientManager),本地只有 "local" 一个 transport,
  // 设备连接/重连/断开全由 Rust 侧管理,前端经 devices 事件观察状态。
  useEffect(() => {
    if (isLocal) return;
    // Web/远窗是单 transport 形态:所有口(含远端设备桶)都走它,恒保持连接——
    // 活跃 tab 计数按 pid 首段统计,远端设备的口不会计入本设备 id,不能作拆连依据。
    const wanted = new Set(webAccessRequired || webAccessWaiting ? [] : remotes.map((d) => d.id));
    const map = transportsRef.current;
    const addrMap = remoteAddrRef.current;
    const teardown = (id: string) => {
      unsubsByDev.current.get(id)?.forEach((fn) => fn());
      unsubsByDev.current.delete(id);
      map.get(id)?.dispose();
      map.delete(id);
      addrMap.delete(id);
      dispatch({ type: "dev_online", devId: id, online: false });
      dispatch({ type: "teardown_dev", devId: id });
    };
    const create = (d: RemoteDevice) => {
      const t = new RemoteTransport(d.host, d.securePort ?? d.port, d.id, d.securePort !== undefined);
      map.set(d.id, t);
      addrMap.set(d.id, `${d.host}:${d.port}:${d.securePort ?? ""}:${httpAuthenticated}`);
      unsubsByDev.current.set(d.id, bindTransport(d.id, t));
    };
    for (const d of remotes) {
      const existing = map.get(d.id);
      const addrChanged = addrMap.get(d.id) !== `${d.host}:${d.port}:${d.securePort ?? ""}:${httpAuthenticated}`;
      if (wanted.has(d.id)) {
        if (!existing) create(d);
        else if (addrChanged) {
          teardown(d.id);
          create(d);
        }
      } else if (existing) {
        teardown(d.id);
      }
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [remotes, bindTransport, webAccessRequired, webAccessWaiting, httpAuthenticated]);

  // Web/远程窗口：connConfig 变 → 同步单设备 remotes[0] 的 host/port（驱动上面的引用计数 effect 重连）。
  useEffect(() => {
    if (isLocal) return;
    setRemotes((prev) => {
      const r = prev[0];
      const securePort = connConfig.secure ? connConfig.port : undefined;
      if (r && r.host === connConfig.host && r.port === connConfig.port && r.securePort === securePort) return prev;
      return [{ id: r?.id ?? "remote", host: connConfig.host, port: connConfig.port, securePort }];
    });
  }, [isLocal, connConfig.host, connConfig.port, connConfig.secure]);

  useEffect(() => {
    if (!isLocal && !connected) return;
    void reloadMacros();
    void reloadScripts();
  }, [isLocal, connected, libraryScope, reloadMacros, reloadScripts]);

  const sharedGroups = usePortGroups(cmdTransport, isLocal || connected,
    isLocal ? "local" : `${remotes[0]?.host}:${remotes[0]?.port}`);

  // 改连反馈：设置页「应用并重连」后以 toast 报告结果(成功/超时失败),不再点了没反应。
  const [pendingConn, setPendingConn] = useState<string | null>(null);
  // 成功判定:pendingConn 置位后 connected 稳定为 true ≥800ms——给旧连接 teardown→重建留时间,
  // 否则 teardown 前的旧 connected=true 会立刻假成功;connected 后续翻转会重置这 800ms 等待。
  useEffect(() => {
    if (!pendingConn) return;
    const ok = window.setTimeout(() => {
      if (connected) {
        pushToast(true, `已连接 ${pendingConn}`);
        setPendingConn(null);
      }
    }, 800);
    return () => window.clearTimeout(ok);
  }, [pendingConn, connected, pushToast]);
  // 失败判定:8s 内未稳定连上
  useEffect(() => {
    if (!pendingConn) return;
    const fail = window.setTimeout(() => {
      pushToast(false, `连接 ${pendingConn} 失败，请检查地址/端口与防火墙`);
      setPendingConn(null);
    }, 8000);
    return () => window.clearTimeout(fail);
  }, [pendingConn, pushToast]);

  // 服务器配置：Tauri 控制面 invoke 读本地 settings.json(失败可从设置面板重试)
  const [srvFailed, setSrvFailed] = useState(false);
  const loadSrvSettings = useCallback(() => {
    setSrvFailed(false);
    tauriInvoke<SrvSettings>("get_settings")
      .then((s) => {
        setSrvSettings(s);
        if (!isRemote) {
          setConnConfig((c) => (c.port === s.ws_port ? c : { host: "127.0.0.1", port: s.ws_port }));
        }
      })
      .catch(() => setSrvFailed(true));
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);
  useEffect(() => {
    if (isTauri()) loadSrvSettings();
  }, [loadSrvSettings]);

  // 远程设备加载：桌面端 → invoke load_remotes（remotes.json 落盘）。设备在线快照
  // 不在此拉——transport 绑定时的 listDevices() 补拉已覆盖(见 bindTransport),此处
  // 再直连 invoke 是重复路径。Web/远程窗口不加载(由 connConfig 派生单设备,连接走
  // 前端 RemoteTransport)。
  useEffect(() => {
    if (!isLocal) return;
    tauriInvoke<RemoteDevice[]>("load_remotes")
      .then((loaded) => {
        remotesRef.current = loaded;
        setRemotes(loaded);
        setExpandedRemotes(new Set(loaded.map((r) => r.id)));
        setRemotesReady(true);
      })
      .catch((e) => console.error("加载远程设备失败", e));
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  useEffect(() => {
    let stale = false;
    setScriptEnabled(false);
    if (!isLocal && !connected) return;
    const t = cmdTransport();
    void t?.getVersion().then(({ version, enableScripting }) => {
      if (stale) return;
      setVersion(version);
      setScriptEnabled(enableScripting);
    }).catch(() => {});
    return () => { stale = true; };
  }, [isLocal, connected, libraryScope, cmdTransport]);

  // 侧栏宽度持久化(随用户走,localStorage)
  useEffect(() => {
    localStorage.setItem("sidebar-width", String(sidebarWidth));
  }, [sidebarWidth]);

  // 服务状态：本地服务启动失败（端口被占用等）时显示持久横幅。远程/Web 无本地服务。
  // start 是异步的：监听 service-status 事件 + 2s 后兜底查一次（避免“还在启动中”误报）。
  useEffect(() => {
    if (!isTauri() || isRemote) return;
    let unlisten: (() => void) | undefined;
    const check = () =>
      tauriInvoke<{ running: boolean }>("service_status")
        .then((s) =>
          setServiceError(
            s.running
              ? ""
              : "本地服务未启动（WS/Telnet 端口可能被占用）。本地串口仍可用，但无法被远程访问。"
          )
        )
        .catch(() => {});
    (async () => {
      const { listen } = await import("@tauri-apps/api/event");
      unlisten = await listen<{ running: boolean; error?: string }>("service-status", (e) => {
        if (e.payload.running) {
          setServiceError("");
        } else {
          setServiceError(
            `${e.payload.error ? e.payload.error + " " : ""}本地串口仍可用，但无法被远程访问。`
          );
        }
      });
    })();
    const timer = setTimeout(check, 2000);
    return () => {
      unlisten?.();
      clearTimeout(timer);
    };
  }, [isRemote]);

  // 主题：订阅 theme 模块，切换时同步菜单当前项勾选（入口图标固定为调色板）
  useEffect(() => subscribe(setThemeState), []);

  // 全局快捷键：单一 capture listener——combo 查 global 表 → dispatchAction。
  // 定义移至 modalOpen 计算之后（任一模态打开时不挂 listener，天然抑制——不抢对话框裸 Enter/Esc、不抢输入）。
  // 桌面若该 combo 已是菜单 accelerator，OS 先于 webview 拦截，listener 本就不会收到。

  // 原生菜单（B 层）暂不启用：Windows 上建菜单会占一条菜单栏，而所有全局快捷键已由
  // 上面的 listener 覆盖（菜单只是同一批动作的第二入口，属冗余）。要恢复原生菜单 /
  // accelerator，调 menu.ts 的 setupAppMenu(dispatch) 即可（web/远程模式自动 no-op）。
  // menu.ts 保留待用。

  // 切端口 / 关端口时收起搜索框（addon 已随实例销毁）
  useEffect(() => {
    setSearchOpen(false);
  }, [activePort]);

  /** 打开对话框确认：先 open，仅首开（opened=true）才落别名——与串口参数同逻辑（附加时别名忽略）。 */
  const confirmOpen = (config: SerialConfig, alias: string) => {
    const pid = pendingPort;
    if (!pid) return;
    saveConfig(config);
    setPendingPort(null);
    // 对话框打开时的初始别名(open 之前取——列表状态未变,最可靠)。
    // 语义:确认即最终状态——与初始值不同才写;**空串 = 清除**(后端 apply_alias
    // 把空串归一为清除)。此前"留空直接 return"把清空误当不设置,旧别名残留。
    const initial = (aliasOf(pid) ?? "").trim();
    const trimmed = alias.trim();
    void openPort(pid, config, undefined, trimmed !== initial ? trimmed : undefined);
  };

  /** 关端口：释放占有权 + 移除 tab（prune_port 全量状态变更在 reducer，prunePort 补清终端资源）。 */
  const closePort = (pid: PortId) => {
    // 关闭正在编辑别名的端口时退出编辑态：组件直接卸载会跳过 blur，否则 state 残留到端口列表
    if (aliasEdit?.port === pid) setAliasEdit(null);
    if (!openingPortsRef.current.has(pid) && openPorts.includes(pid)) void cmdTransport()?.close(pid);
    prunePort(pid);
  };

  const forceClosePort = (pid: PortId) => {
    setConfirmState({
      title: "强制关闭端口",
      icon: <IconPower />,
      message: `强制关闭 ${displayPortName(pid)}？将踢出远程持有者并关闭端口，对方不会再自动占用（可手动重开）。`,
      confirmText: "强制关闭",
      tone: "danger",
      onConfirm: async () => {
        const t = transportsRef.current.get("local");
        if (t) {
          try {
            await t.forceClose(pid); // 踢远程持有者（force_close_others）
            await t.close(pid);      // 本地释放（远程已踢 → 末位 → 拆毁端口）
          } catch {
            /* 端口可能已被 force_close 拆毁，忽略 */
          }
        }
        prunePort(pid); // 显式清本地 tab（不依赖 onPortClosed 事件）
        setConfirmState(null);
      },
    });
  };

  /** 在聚焦 group 内切活动端口（activePort 由 groups[focused].activePort 派生）。 */
  const switchPort = (port: string) => dispatch({ type: "switch_tab", groupId: focusedGroupId, port });

  // 标签页切换快捷键：Ctrl+Alt+1..9 直达、Ctrl+Alt+←/→ 循环。复用 switchPort +
  // 聚焦新终端（TermView display 切换不销毁，term 实例常驻 terminalsRef，可立即 focus）。
  const focusTab = (name: string) => terminalsRef.current.get(name)?.term.focus();
  const cycleTab = (dir: 1 | -1) => {
    const tabs = groups[focusedGroupId]?.ports ?? [];
    if (tabs.length < 2) return;
    const i = tabs.indexOf(activePort);
    const next = tabs[((i < 0 ? 0 : i) + dir + tabs.length) % tabs.length]; // 循环 wrap
    switchPort(next);
    focusTab(next);
  };
  const selectTab = (n: number) => {
    const tabs = groups[focusedGroupId]?.ports ?? [];
    if (!tabs.length) return;
    const idx = n === 0 ? tabs.length - 1 : n - 1; // 1..9→第 n 个，0→末个（浏览器惯例）
    const t = tabs[idx]; // 越界 → undefined → no-op
    if (t) {
      switchPort(t);
      focusTab(t);
    }
  };

  /** 在指定 group 内切活动端口 + 聚焦该 group（点 group 内 tab 触发）。
   *  与 switchPort（快捷键用，作用于聚焦 group）的区别：本函数接受 groupId 并聚焦它。 */
  const switchTabInGroup = (groupId: string, port: string) =>
    dispatch({ type: "switch_tab", groupId, port });

  /** 拖 tab 到某 group 终端区半区：新建 group（装该 port）并在目标 group 处分裂。
   *  half=left/right→row，up/down→col；right/down→新 group 在后（side=end）。
   *  port 从源 group 迁出；源 group 空（且非自分裂）→ 坍缩移除。newId 生成在 reducer（确定性）。 */
  const dropHalf = (port: string, srcGroupId: string, dstGroupId: string, half: PaneHalf) =>
    dispatch({ type: "drop_half", port, srcGroupId, dstGroupId, half });
  const onDragOverHalf = (groupId: string, half: PaneHalf) => setDropHint({ overGroupId: groupId, overHalf: half });
  const onPaneDragLeave = () => setDropHint(null);

  /** Reorder within a pane or insert across panes without remounting terminal instances. */
  const movePort = (port: string, srcGroupId: string, dstGroupId: string, index?: number) =>
    dispatch({ type: "move_port", port, srcGroupId, dstGroupId, index });

  /** 递归渲染分栏布局树：split→flex 容器(row/col + 比例 + 拖动手柄)，leaf→GroupView(标签栏+终端区)。
   *  path = 从根到此节点的子索引序列,供 set_split_ratio 定位(根 split 为 [])。 */
  const renderPane = (node: PaneNode, path: number[] = []) => {
    if (node.type === "split") {
      return (
        <div className={`pane-split pane-split--${node.dir}`}>
          <div className="pane-split__child" style={{ flex: node.ratio }}>
            {renderPane(node.children[0], [...path, 0])}
          </div>
          <PaneDivider
            dir={node.dir}
            onRatio={(r) => dispatch({ type: "set_split_ratio", path, ratio: r })}
          />
          <div className="pane-split__child" style={{ flex: 1 - node.ratio }}>
            {renderPane(node.children[1], [...path, 1])}
          </div>
        </div>
      );
    }
    const g = groups[node.groupId];
    if (!g) return null;
    const isFocused = node.groupId === focusedGroupId;
    const fileTarget = openPorts.includes(g.activePort) && !portAttempts.has(g.activePort)
      ? sshTabTarget(portRowOf(g.activePort), Boolean(sshHostOfPid(g.activePort)))
      : undefined;
    return (
      <SshFileWorkspace key={g.id} transport={cmdTransport()} hostId={fileTarget?.hostId}
        label={sshHostOfPid(g.activePort)?.nickname || fileTarget?.hostId || "SSH"}>
        {(fileTools, filePanel) => (
          <GroupView
            key={g.id}
            group={g}
            focused={isFocused}
            aliasEditTab={aliasEdit?.where === "tab" ? { port: aliasEdit.port } : null}
            aliasOf={aliasOf}
            tabColorOf={(pid) => colorsOf(pid)?.tab}
            sourceLabelOf={(pid) => {
              // 结构化 device 优先:非本机属主显 label;via=local 在 web 形态的实际提供方
              // 是所连 server(remotes[0] 派生条目),桌面本机口不标。老 server 回退首段查表。
              const d = portRowOf(pid)?.device;
              if (d) {
                if (d.via !== "local") return d.label;
                if (isLocal || remotes.length === 0) return undefined;
                const s = remotes[0];
                return s.nickname?.trim() || `${s.host}:${s.port}`;
              }
              if (remotes.length === 0) return undefined;
              const { devId } = parsePortId(pid);
              if (devId === "local") return undefined;
              const r = remotes.find((x) => x.id === devId);
              return r ? r.nickname?.trim() || `${r.host}:${r.port}` : undefined;
            }}
            disconnectedOf={(pid) => disconnectedPorts.has(pid)}
            portAttempts={portAttempts}
            onReconnectTab={reconnectPort}
            onSwitchTab={(port) => switchTabInGroup(node.groupId, port)}
            onCloseTab={closePort}
            onRenameTab={(port) => setAliasEdit({ port, where: "tab" })}
            onTabContextMenu={(port, position) => setTabMenu({ port, groupId: g.id, ...position })}
            onCommitAlias={commitAlias}
            onCancelAlias={() => setAliasEdit(null)}
            onFocusGroup={() => dispatch({ type: "set_focused_group", groupId: node.groupId })}
            onWrite={(p, data) => {
              touch(p, "tx");
              cmdTransport()?.write(p, data);
            }}
            onReady={(p, inst) => {
              if (inst) terminalsRef.current.set(p, inst);
              else terminalsRef.current.delete(p);
            }}
            searchOpen={searchOpen}
            searchFocusRequest={searchFocusRequest}
            activeTerm={isFocused ? activeTerm : undefined}
            onCloseSearch={() => {
              setSearchOpen(false);
              activeTerm?.term.focus();
            }}
            onDragOverHalf={onDragOverHalf}
            onDragLeave={onPaneDragLeave}
            onDropHalf={dropHalf}
            dropHint={dropHint}
            onDropOnTabs={movePort}
            termContainerRef={(el) => setGroupContainer(node.groupId, el)}
            fileTools={fileTools}
            filePanel={filePanel}
          />
        )}
      </SshFileWorkspace>
    );
  };

  /** 重连断开的 tab:复用 openPort(自带 dedup + onData 路由接回同一 term)。成功即 port_acquired,
   *  断开标记由 reducer 一并清除(失败保持断开态待手动重试)。 */
  const reconnectPort = (pid: PortId) => {
    const row = portRowOf(pid);
    if (row?.locked) {
      void openPortAccess(row);
      return;
    }
    const attempt = portAttempts.get(pid);
    return openPort(pid, attempt?.config ?? portConfigs[pid] ?? DEFAULT_CONFIG, undefined, attempt?.alias);
  };

  /** 触发某端口：已开则切过去；被他会话占着则附加；否则弹配置框。与点端口行同一流程，
   *  串口选择面板(Ctrl+I)的回车也走这里，避免两处复制三分支逻辑。
   *  串口/非串口的分野读线上 kind(isNonSerialPid)——与设备表无关,三种形态统一,
   *  不再有"pid 首段 ∈ sshHosts"的形态敏感猜测。 */
  const triggerPort = (pid: PortId) => {
    const info = portInfoOf(pid);
    if (info?.locked) {
      void openPortAccess(info);
      return;
    }
    const existingGroup = groupOfPort.get(pid);
    if (portAttempts.has(pid) && existingGroup) {
      switchTabInGroup(existingGroup, pid);
      return;
    }
    if (disconnectedPorts.has(pid)) {
      void reconnectPort(pid); // 断开 tab:重连(区别于"已开仅切 tab"的第一分支)
      return;
    }
    if (openPorts.includes(pid)) {
      // 已开：聚焦到端口所属 group 并切其 tab（端口可能不在当前聚焦 group，纯 switchPort 会 no-op）
      if (existingGroup) switchTabInGroup(existingGroup, pid);
      else switchPort(pid);
      if (pid === activePort) focusTab(pid);
    } else {
      if (info?.opened) void openPort(pid, serialConfig); // 被他会话占着：附加
      else if (isNonSerialPid(pid)) void openPort(pid, DEFAULT_CONFIG); // SSH 等非串口：直连(无配置框)
      else setPendingPort(pid); // 串口未开：弹配置框
    }
  };

  const runMacro = (name: string) => {
    if (!activePort || portAttempts.has(activePort)) {
      libError("请先选择并打开一个串口");
      return;
    }
    const runId = crypto.randomUUID();
    const devId = parsePortId(activePort).devId; // 卡片归属(展示用);命令面走形态 transport
    setMacroRuns((prev) => new Map(prev).set(runId, { name, devId, status: "running" }));
    cmdTransport()?.runMacro(name, activePort, macros[name], runId);
  };

  const doRun = (name: string, args: Record<string, string>) => {
    if (!isLocal && !scriptEnabled) {
      libError("该服务未开启远程脚本执行；可查看和编辑脚本，请在服务端设置中开启后运行");
      return;
    }
    // 有 tab 用其端口作主端口;无 tab → 主端口空(纯 sleep/log 脚本照跑便于调试流程;
    // 有缺省 send 的脚本则 send 抛"未指定端口")。脚本天生跨多端口,不绑 tab(区别于宏)。
    const mainPort = portAttempts.has(activePort) ? "" : activePort;
    const devId = mainPort ? parsePortId(mainPort).devId : isLocal ? "local" : (remotes[0]?.id ?? "");
    const transport = cmdTransport();
    if (!transport) {
      libError(isLocal ? "本地服务未就绪，无法运行脚本；请重启应用后重试" : "尚无可用连接，请先添加并连接一台远程设备");
      return;
    }
    const runId = crypto.randomUUID();
    setScriptRuns((prev) => new Map(prev).set(runId, { name, devId, status: "running", logs: [] }));
    setExpandedLog(runId); // 新运行自动展开:实时看进度;结束后同卡片继续展开看完整历史
    transport.runScript(name, mainPort, scripts[name], args, runId);
  };
  const runScript = (name: string) => {
    if (!isLocal && !scriptEnabled) {
      libError("该服务未开启远程脚本执行；可查看和编辑脚本，请在服务端设置中开启后运行");
      return;
    }
    // 脚本声明了参数 → 弹收集框;否则直接跑。
    if (scripts[name]?.params?.length) {
      setPendingRun(name);
      return;
    }
    doRun(name, {});
  };

  const openSecureAccess = async (suggestedPort?: number) => {
    if (secureWeb) {
      setAccessCheck((value) => value + 1);
      return;
    }
    try {
      const url = accessOrigin(connConfig.host, suggestedPort ?? accessStatus?.tls_port ?? DEFAULT_ACCESS_PORT, true);
      if (isTauri()) {
        const { openUrl } = await import("@tauri-apps/plugin-opener");
        await openUrl(url);
      } else {
        window.location.assign(url);
      }
    } catch {
      libError("无法打开目标设备的 HTTPS 验证页面");
    }
  };

  const openPortAccess = async (row: PortInfo) => {
    if (allowHttpVerification) {
      if (httpAuthenticated) { refreshPorts(); return; }
      setWebAccessOpen(true);
      return;
    }
    if (row.access_tls_port !== undefined || (accessStatus?.enabled && canOpenHttps) || secureWeb) {
      await openSecureAccess(row.access_tls_port);
      return;
    }
    try {
      const url = accessOrigin(connConfig.host, connConfig.port, false);
      if (isTauri()) {
        const { openUrl } = await import("@tauri-apps/plugin-opener");
        await openUrl(url);
      } else if (url !== location.origin) {
        window.location.assign(url);
      } else {
        setAccessCheck((value) => value + 1);
      }
    } catch { libError("无法打开目标设备的验证页面"); }
  };

  const saveService = async (dev: RemoteDevice, isNew: boolean) => {
    if (!remotesReady) throw new Error("远程服务列表尚未加载");
    const list = remotesRef.current;
    const old = list.find(r => r.id === dev.id);
    if (!isNew && !old) throw new Error("远程服务已变更，请重新打开编辑器");
    const others = list.filter(r => r.id !== dev.id);
    const error = validateRemoteNickname(dev.nickname ?? "", others);
    if (error) throw new Error(error);
    if (others.some(r => r.host === dev.host && r.port === dev.port)) throw new Error("该服务地址已存在");
    const changed = !old || dev.host !== old.host || dev.port !== old.port || dev.securePort !== old.securePort ||
      !!dev.tlsOnly !== !!old.tlsOnly || !!dev.verifyHttp !== !!old.verifyHttp;
    if (changed && old && [...groupOfPort.keys()].some(pid => parsePortId(pid).devId === dev.id)) {
      throw new Error("请先关闭该服务的终端标签，再修改地址或验证方式");
    }
    const next = isNew ? [...list, dev] : list.map(r => r.id === dev.id ? dev : r);
    await tauriInvoke("save_remotes", { remotes: next });
    remotesRef.current = next;
    setRemotes(next);
    if (isNew) setExpandedRemotes(prev => new Set(prev).add(dev.id));
    if (changed && ((dev.securePort !== undefined && !dev.tlsOnly) || dev.verifyHttp)) setRemoteAccess(dev);
  };
  // Share links and the remote-window dialog both add an independent connection.
  const addRemoteDevice = (input: Omit<RemoteDevice, "id">) => {
    const host = input.host.trim();
    if (!host || remotes.some(r => r.host === host && r.port === input.port)) return false;
    const dev: RemoteDevice = {
      id: crypto.randomUUID(), host, port: input.port, nickname: input.nickname?.trim() || undefined,
      mac: input.mac, securePort: input.securePort, tlsOnly: input.tlsOnly, verifyHttp: input.verifyHttp,
    };
    if (isLocal) void saveService(dev, true).catch(e => libError(String(e)));
    else {
      setRemotes(prev => [...prev, dev]);
      setExpandedRemotes(prev => new Set(prev).add(dev.id));
    }
    return true;
  };
  const addRemote = () => {
    if (!addRemoteDevice(remoteInput)) return;
    setRemoteInput({ host: "", port: 18700, nickname: "" });
    setRemoteOpen(false);
  };

  const loadShareAddresses = useCallback(async (): Promise<DeviceShareAddress[]> => {
    if (isLocal) return tauriInvoke<DeviceShareAddress[]>("get_share_addresses");
    if (!connected) throw new Error("设备尚未连接，请连接后再分享");
    return [{ host: connConfig.host, port: connConfig.port, secure: connConfig.secure }];
  }, [isLocal, connected, connConfig.host, connConfig.port, connConfig.secure]);

  /** 设备卡改名（空串 = 清除昵称，标题回退 host:port）。预校验 + updater 外持久化（同 addRemote）；
   * 落盘钩子 update_registry 对同 id 同地址仅昵称变 → 后端原地更新（连接不断，`新昵称::COM5` 寻址即时生效）。 */
  const renameRemote = (dev: RemoteDevice, nickname: string) => {
    const err = validateRemoteNickname(nickname, remotes.filter((r) => r.id !== dev.id));
    if (err) {
      libError(err);
      return;
    }
    const nick = nickname.trim() || undefined;
    if ((dev.nickname?.trim() || undefined) === nick) return; // 未变
    if (isLocal) void saveService({ ...dev, nickname: nick }, false).catch(e => libError(String(e)));
    else setRemotes(remotes.map(r => r.id === dev.id ? { ...r, nickname: nick } : r));
  };

  /** 删除远程设备：关其所有 Tab + 显式销毁 transport（引用计数 effect 不再遍历已删 devId）+ 移出列表。 */
  const removeRemote = (dev: RemoteDevice) => {
    setConfirmState({
      title: "删除远程服务",
      icon: <IconTrash />,
      message: `删除远程服务「${dev.nickname?.trim() || `${dev.host}:${dev.port}`}」？将关闭其所有打开的串口标签。`,
      confirmText: "删除",
      tone: "danger",
      onConfirm: async () => {
        setConfirmState(null);
        if (isLocal) {
          const next = remotesRef.current.filter(r => r.id !== dev.id);
          try { await tauriInvoke("save_remotes", { remotes: next }); }
          catch (e) { libError(String(e)); return; }
          remotesRef.current = next;
          void updateLinks(links => withoutMember(links, `service:${dev.id}`)).catch(e => libError(String(e)));
        }
        [...groupOfPort.keys()].filter((p) => parsePortId(p).devId === dev.id).forEach(prunePort);
        if (isLocal) {
          // 桌面:设备在后端——save_remotes 的落盘钩子触发 update_registry(断连+移除)
          dispatch({ type: "teardown_dev", devId: dev.id });
        } else {
          unsubsByDev.current.get(dev.id)?.forEach((fn) => fn());
          unsubsByDev.current.delete(dev.id);
          transportsRef.current.get(dev.id)?.dispose();
          transportsRef.current.delete(dev.id);
          remoteAddrRef.current.delete(dev.id);
          dispatch({ type: "teardown_dev", devId: dev.id });
        }
        setRemotes((prev) => prev.filter((r) => r.id !== dev.id));
        setExpandedRemotes((prev) => {
          const n = new Set(prev);
          n.delete(dev.id);
          return n;
        });
      },
    });
  };

  // ===== SSH 设备动作（注册表/测试/实例分配全走 transport——数据在所连 server 侧） =====

  const openRemoteManager = () => isLocal ? setManager({}) : setRemoteOpen(true);
  const saveSsh = async (host: SshHost, isNew: boolean) => {
    const transport = cmdTransport();
    if (!transport || (isLocal && !sshReady)) throw new Error("SSH 列表尚未就绪，请稍后重试");
    if (!isNew && !sshHosts.some(h => h.id === host.id)) throw new Error("该 SSH 连接已被删除");
    const next = isNew
      ? [...sshHosts, { ...host, id: host.id || crypto.randomUUID() }]
      : sshHosts.map(h => h.id === host.id ? host : h);
    await transport.sshSave(next);
    sshTesting.current.delete(host.id);
    setSshTests(prev => { const n = new Map(prev); n.delete(host.id); return n; });
  };

  const commitSshHost = async (host: SshHost, isNew: boolean) => {
    try {
      await saveSsh(host, isNew);
      return true;
    } catch (e) {
      libError(`保存 SSH 设备失败：${String(e)}`);
      return false;
    }
  };

  /** 删除 SSH 设备（确认弹窗拦截）。 */
  const deleteSshHost = (host: SshHost) => {
    setConfirmState({
      title: "删除 SSH 连接",
      icon: <IconTrash />,
      message: `删除 SSH 连接「${host.nickname?.trim() || `${host.username}@${host.host}`}」？`,
      confirmText: "删除",
      tone: "danger",
      onConfirm: () => {
        void (async () => {
          const next = sshHosts.filter((h) => h.id !== host.id);
          try {
            const transport = cmdTransport();
            if (!transport) throw new Error("连接不可用");
            await transport.sshSave(next);
            if (!isLocal) setSshHosts(next);
            sshTesting.current.delete(host.id);
            setSshTests(prev => { const n = new Map(prev); n.delete(host.id); return n; });
            if (isLocal) void updateLinks(links => withoutMember(links, `ssh:${host.id}`)).catch(e => libError(String(e)));
          } catch (e) {
            libError(`删除 SSH 连接失败：${String(e)}`);
          }
        })();
        setConfirmState(null);
      },
    });
  };

  // Keep verification and authentication actionable without opening a terminal.
  const testSsh = async (host: SshHost) => {
    const transport = cmdTransport();
    if (!transport) { libError("连接不可用，请先连接服务"); return; }
    if (sshTesting.current.has(host.id)) return;
    const token = Symbol();
    sshTesting.current.set(host.id, token);
    setSshTests((prev) => new Map(prev).set(host.id, { status: "testing" }));
    try {
      const r = await transport.sshTest(host.id);
      if (sshTesting.current.get(host.id) !== token || cmdTransport() !== transport) return;
      setSshTests((prev) => new Map(prev).set(host.id, { status: r.ok ? "ok" : "fail", message: r.message }));
      if (!r.ok && r.ssh && r.ssh.kind !== "other") {
        setSshIssue({ hostId: host.id, error: r.ssh });
      } else if (!r.ok && r.message) libError(`SSH 测试失败：${r.message}`);
    } catch (e) {
      if (sshTesting.current.get(host.id) !== token || cmdTransport() !== transport) return;
      setSshTests((prev) => new Map(prev).set(host.id, { status: "fail", message: String(e) }));
      libError(`SSH 测试失败：${String(e)}`);
    } finally {
      if (sshTesting.current.get(host.id) === token) {
        sshTesting.current.delete(host.id);
        if (cmdTransport() !== transport) setSshTests(prev => {
          const next = new Map(prev);
          next.delete(host.id);
          return next;
        });
      }
    }
  };

  /** 新建终端：先向 server 要空闲实例名（shell / shell@N）再走标准 open。
   *  pid 经 transport 域定型（wireToPid）——web 形态需 remote:: 前缀，与事件
   *  回流键同源；此前手拼 hostId::name 在 web 形态与数据帧键错位（终端哑）。 */
  const newShellSession = async (hostId: string, base = "shell", groupId?: string) => {
    if (sshCreatingRef.current) return;
    const transport = cmdTransport();
    if (!transport) { libError("连接不可用，请先连接服务"); return; }
    sshCreatingRef.current = true;
    setSshCreating(true);
    try {
      const name = await transport.sshNextInstance(hostId, base);
      if (name) {
        await openPort(wireToPid(transport.devId, portIdOf(hostId, name)), DEFAULT_CONFIG, groupId);
      }
    } catch (e) {
      libError(`新建终端失败：${String(e)}`);
    } finally {
      sshCreatingRef.current = false;
      setSshCreating(false);
    }
  };

  const sshIssueHost = (issue: SshIssue) => "hostId" in issue
    ? sshHosts.find((host) => host.id === issue.hostId)
    : sshHostOfPid(issue.pid);

  const retrySshAuth = async (issue: SshIssue, password: string, updateSaved: boolean) => {
    const host = sshIssueHost(issue);
    setSshIssue(null);
    if (!host) return;
    if (updateSaved) {
      if (!await commitSshHost({ ...host, auth: { type: "password", password } }, false)) return;
    }
    if ("hostId" in issue) await testSsh(host);
    else if (sessionRef.current.portAttempts.has(issue.pid)) await reconnectPort(issue.pid);
  };

  /** 指纹信任确认:记录指纹(直连即断)并立即重开。 */
  const trustSshHost = async (issue: SshIssue) => {
    const host = sshIssueHost(issue);
    setSshIssue(null);
    if (!host) return;
    const transport = cmdTransport();
    if (!transport) { libError("连接不可用，请先连接服务"); return; }
    try {
      const error = issue.error;
      if (error.kind !== "host_key_unknown" && error.kind !== "host_key_changed") return;
      await transport.sshTrustHost(host.id, error.kind === "host_key_unknown" ? error.fingerprint : error.received);
    } catch (e) {
      libError(`信任指纹失败：${String(e)}`);
      return;
    }
    if (cmdTransport() !== transport) return;
    if ("hostId" in issue) await testSsh(host);
    else if (sessionRef.current.portAttempts.has(issue.pid)) await reconnectPort(issue.pid);
  };

  // ===== 换址提示(绑定 MAC 的连接原地址不可达,见 discovery::Recovery) =====
  const saveRecovered = async (hostId: string, token: string, ip: string) => {
    await tauriInvoke("ssh_save_recovered", { hostId, token });
    try {
      await cmdTransport()?.sshList();
      libNotify(`已保存 SSH 地址，下次将连接 ${ip}`);
    } catch {
      libError("地址已保存，但 SSH 列表刷新失败，请重新打开设备管理");
    }
  };
  const dismissAddressNotice = (notice: AddressNotice) => {
    setAddressNotices((prev) => prev.filter((n) => n !== notice));
  };

  /** "连接一次":下一次 SSH 连接临时改拨选定地址(后端复核它仍属于绑定的设备,主机指纹
   *  照常按原目标核验),然后重试刚才发起的连接。不修改配置。 */
  const connectOnce = async (notice: AddressNotice, ip: string) => {
    try {
      await tauriInvoke("ssh_connect_once", { hostId: notice.id, ip, origin: notice.origin });
    } catch (e) {
      libError(`无法改用 ${ip}：${String(e)}`);
      return;
    }
    dismissAddressNotice(notice);
    if (notice.origin === "test") {
      const host = sshHostsRef.current.find((h) => h.id === notice.id);
      if (host) void testSsh(host);
    } else if (notice.origin === "session") {
      // 刚才失败的终端标签原地重试;没留下标签(如断线重放)则新开一个
      const failed = [...sessionRef.current.portAttempts]
        .filter(([pid, attempt]) => attempt.status === "failed" && parsePortId(pid).devId === notice.id)
        .map(([pid]) => pid);
      if (failed.length) failed.forEach((pid) => void reconnectPort(pid));
      else void newShellSession(notice.id);
    } else {
      libNotify(`下一次同类操作将改用 ${ip}，请重试刚才的操作。`);
    }
  };

  /** SSH 打开编辑表单并带入新地址(沿用目标变更校验,保存才生效);远程服务
   *  直接走原保存流程——后端随之按新地址重建连接。 */
  const useAddress = async (notice: AddressNotice, ip: string) => {
    if (notice.kind === "ssh") {
      dismissAddressNotice(notice);
      setManager({ key: `ssh:${notice.id}`, action: "edit", host: ip });
      return;
    }
    const device = remotesRef.current.find((d) => d.id === notice.id);
    if (!device || device.host !== notice.host) throw new Error("服务地址已变化，请重新核对");
    await saveService({ ...device, host: ip }, false);
    dismissAddressNotice(notice);
    libNotify(`已保存服务地址 ${ip}，正在尝试重连`);
  };

  /** 关闭提示时，远程服务保持断开(后端停止等待与重试),随时可手动重连。 */
  const ignoreAddressNotice = (notice: AddressNotice) => {
    dismissAddressNotice(notice);
    if (notice.kind === "remote") {
      void tauriInvoke("device_disconnect", { devId: notice.id }).catch((e) => libError(String(e)));
    }
  };

  /** 侧栏 SSH 卡菜单动作分发。 */
  const onSshAction = (devId: string, action: "connect" | "edit" | "duplicate" | "delete") => {
    const host = sshHosts.find((h) => h.id === devId);
    if (!host) return;
    if (readOnlySsh && action !== "connect") return;
    if (action === "connect") void newShellSession(devId);
    else if (action === "edit" || action === "duplicate") {
      if (isLocal) setManager({ key: `ssh:${host.id}`, action });
      else setSshEditDirect({ host, duplicate: action === "duplicate" });
    }
    else deleteSshHost(host);
  };

  /** 手动重连。桌面:后端删旧连接建新(device_connect);远程窗口/Web:前端重建 transport。 */
  const reconnectRemote = (dev: RemoteDevice) => {
    if (isLocal) {
      if (needsCode(dev)) { setRemoteAccess(dev); return; }
      services.run(dev, true, () => tauriInvoke("device_connect", { devId: dev.id }));
      return;
    }
    unsubsByDev.current.get(dev.id)?.forEach((fn) => fn());
    unsubsByDev.current.delete(dev.id);
    transportsRef.current.get(dev.id)?.dispose();
    transportsRef.current.delete(dev.id);
    remoteAddrRef.current.delete(dev.id);
    dispatch({ type: "teardown_dev", devId: dev.id });
    setExpandedRemotes((prev) => {
      const n = new Set(prev);
      n.add(dev.id);
      return n;
    });
  };

  /** 断开在线设备:有开着的 tab 先确认(一并关闭);无 tab 直接断。
   *  桌面:后端 device_disconnect(端口转断开态,tab 保留可重连);
   *  远程窗口/Web:关 tab + 移出 expandedRemotes → 引用计数 effect 自动 dispose。
   *  与「删除设备」的差别:保留设备定义,可随时重连。 */
  const disconnectRemote = (dev: RemoteDevice) => {
    const label = dev.nickname?.trim() || `${dev.host}:${dev.port}`;
    const tabs = [...groupOfPort.keys()].filter((p) => parsePortId(p).devId === dev.id);
    const doDisconnect = () => {
      if (isLocal) {
        // 后端断连;断开事件会经 devices-changed 到达,tab 保留(Rust 侧 drainer 标 disconnected)
        services.run(dev, false, () => tauriInvoke("device_disconnect", { devId: dev.id }));
        return;
      }
      tabs.forEach((pid) => prunePort(pid));
      setExpandedRemotes((prev) => {
        const n = new Set(prev);
        n.delete(dev.id);
        return n;
      });
    };
    if (tabs.length > 0 && !isLocal) {
      setConfirmState({
        title: "断开远程设备",
        icon: <IconPower />,
        message: `断开「${label}」？其 ${tabs.length} 个串口标签将关闭。设备仍保留在列表中，可随时重连。`,
        confirmText: "断开",
        tone: "danger",
        onConfirm: () => {
          doDisconnect();
          setConfirmState(null);
        },
      });
    } else {
      doDisconnect();
    }
  };

  const refreshPorts = (_devId?: string) => {
    // 列表来自形态 transport 的合并视图(web 下含远端设备桶),整体刷新
    cmdTransport()?.list();
  };

  const aliasOf = (pid: PortId) => portRowOf(pid)?.alias;

  /** 提交别名：统一走 set_alias（后端按端口键路由——本机写 ports.json，SSH 端点写
   *  注册表，远端设备转发；成功后 meta 广播驱动列表刷新）。空串 = 清除。 */
  const commitAlias = async (pid: PortId, alias: string) => {
    setAliasEdit(null);
    try {
      await cmdTransport()?.setAlias(pid, alias);
      refreshPorts();
    } catch (e) {
      libError(`设置别名失败：${String(e)}，请重试或检查配置目录写入权限`);
    }
  };

  const activeHolders = activePort ? portInfoOf(activePort)?.holders ?? 0 : 0;
  /** 活动栏角标:运行中(绿点)优先,否则有"未查看"的失败结果(红点,打开面板即清)。 */
  const macroRunning = [...macroRuns.values()].some((c) => c.status === "running");
  const macroFailed = [...macroRuns.entries()].some(([rid, c]) => c.status === "done" && !c.success && macroUnseen.has(rid));
  const scriptRunning = [...scriptRuns.values()].some((c) => c.status === "running");
  const scriptFailed = [...scriptRuns.entries()].some(([rid, c]) => c.status === "done" && !c.success && scriptUnseen.has(rid));
  /** 串口分组：本地卡（仅桌面）+ 远程设备卡（按 remotes 顺序）+ SSH 设备卡 + 补充卡。
   *  桶内行已带 pid（ingest 定型）；SSH 卡 kind="ssh"（lazy 连接——无 online，状态
   *  在 shell 行）。补充卡兜住 device 分桶产生、但本地表（remotes/sshHosts）查不到的
   *  属主——web 形态的级联设备、sshList 未同步的窗口期——行上 device 元数据即卡片
   *  信息，任何端口行都有卡可归，不静默丢失。 */
  const knownDevs = new Set<string>([
    ...(isLocal ? ["local"] : []),
    ...remotes.map((r) => r.id),
    ...sshHosts.map((h) => h.id),
  ]);
  const extraGroups: PortGroupView[] = Object.entries(portsByDev)
    .filter(([id]) => !knownDevs.has(id))
    .map(([id, ports]) => {
      const d = ports.find((p) => p.device?.id === id)?.device;
      return {
        devId: id,
        label: d?.label ?? id,
        detail: d?.detail,
        online: d?.online ?? undefined,
        kind: d?.via === "ssh" ? ("ssh" as const) : undefined,
        external: true,
        meta: d,
        ports,
      };
    });
  const sshAttempts = new Map<string, { opening: boolean; failure?: string }>();
  for (const [pid, attempt] of portAttempts) {
    const id = sshHostOfPid(pid)?.id;
    if (id && !sshAttempts.get(id)?.opening) {
      sshAttempts.set(id, attempt.status === "opening" ? { opening: true } : { opening: false, failure: attempt.message });
    }
  }
  const sshConnection = (id: string) => {
    const active = (portsByDev[id] ?? []).filter(p => p.opened && !p.disconnected && p.kind !== "serial").length;
    const attempt = sshAttempts.get(id);
    return sshState(active, attempt?.opening, attempt?.failure);
  };
  const portGroups: PortGroupView[] = [
    ...(isLocal ? [{ devId: "local", label: "本地", online: devOnline["local"], ports: portsByDev["local"] ?? [] }] : []),
    ...remotes.map((d) => ({
      devId: d.id,
      label: d.nickname?.trim() || `${d.host}:${d.port}`,
      online: devOnline[d.id],
      connection: services.state(d),
      ports: portsByDev[d.id] ?? [],
    })),
    // SSH 卡:端口行直接来自 server 侧 list(注册表端点行 + manager 快照的实例行
    // shell@N——opened/holders/disconnected 全是真实态)。行别名:端点写注册表,
    // 实例走内存表(铅笔对两类行都有效)。
    ...sshHosts.map((h) => ({
      devId: h.id,
      label: h.nickname?.trim() || `${h.username}@${h.host}`,
      detail: `${h.username}@${h.host}:${h.port}`,
      kind: "ssh" as const,
      connection: sshConnection(h.id),
      ports: portsByDev[h.id] ?? [],
    })),
    ...extraGroups,
  ];
  /** 平铺所有端口（行已带 pid），供 PortPalette 搜索选择。
   *  SSH 端点/实例也进面板——已是真实端口,选中即走 open。 */
  const allPorts: PortRow[] = portGroups.flatMap((g) => g.ports);
  /** 端口面板条目的设备标注（结构化优先）：行带 device 直接用——via=local 在 web
   *  形态标所连 server（remotes[0] 派生条目，它是实际提供方），桌面本机口不标；
   *  老 server 缺 device 回退拆首段查表。 */
  const portDeviceLabelOf = (p: PortRow): string | undefined => {
    const d = p.device;
    if (d) {
      if (d.via !== "local") return d.label;
      if (isLocal || remotes.length === 0) return undefined;
      const s = remotes[0];
      return s.nickname?.trim() || `${s.host}:${s.port}`;
    }
    const idx = p.name.indexOf("::");
    if (idx < 0) return undefined;
    const devId = p.name.slice(0, idx);
    const ssh = sshHosts.find((h) => h.id === devId);
    if (ssh) return ssh.nickname?.trim() || `${ssh.username}@${ssh.host}`;
    const r = remotes.find((x) => x.id === devId);
    return r ? r.nickname?.trim() || `${r.host}:${r.port}` : undefined;
  };
  const activeConfig = portAttempts.has(activePort) ? undefined : portConfigs[activePort];
  const activeTerm = portAttempts.has(activePort) ? undefined : terminalsRef.current.get(activePort);
  // 活动端口拆段:devId 优先换设备昵称,查无昵称/非本表设备(web 形态级联中段)
  // 退回裸 id;本地口("local")无前缀。悬停补 id+地址——与侧栏设备组标签的
  // tooltip 同一套信息。
  const { devId: activeDevId, name: activePortName } = parsePortId(activePort);
  const activeDev =
    activeDevId === "local" ? undefined : remotes.find((r) => r.id === activeDevId);
  /** 活动端口友好显示(通道条 / 宏与脚本面板标题共用):设备段=结构化 device
   *  优先(SSH/级联属主都有 label,悬停补 id · 地址;老 server 回退 remotes 昵称,
   *  兜底 uuid),本地口无前缀;端口段走 CompositePortLabel 的 PortLabel
   *  (串口别名优先,别名(真名))。 */
  const activePortDev = (() => {
    const d = portInfoOf(activePort)?.device;
    if (d && d.via !== "local")
      return { label: d.label, title: d.detail ? `${d.id} · ${d.detail}` : d.id };
    return activeDev
      ? { label: activeDev.nickname?.trim() || activeDev.id, title: `${activeDev.id} · ${activeDev.host}:${activeDev.port}` }
      : undefined;
  })();
  const activePortLabel = activePort ? (
    <CompositePortLabel dev={activePortDev} portName={activePortName} alias={aliasOf(activePort)} />
  ) : null;
  /** 通道条配置段:非串口(SSH 等)显属主地址 + PTY(结构化 device.detail 优先,
   *  老 server 回退首段查 sshHosts);串口/未知名 = null → 调用方显实际配置。 */
  const channelConfigText = (() => {
    if (!activePort || !isNonSerialPid(activePort)) return null;
    const detail = portInfoOf(activePort)?.device?.detail;
    if (detail) return `${detail} · PTY`;
    const h = sshHosts.find((x) => x.id === activeDevId);
    return h ? `${h.username}@${h.host}:${h.port} · PTY` : "PTY";
  })();

  const activeAttempt = portAttempts.get(activePort);
  const canRetryActivePort = !!activePort && (activeAttempt
    ? activeAttempt.status === "failed"
    : disconnectedPorts.has(activePort));

  // 快捷键处理器表（每 render 刷新最新闭包；dispatchAction 经 handlersRef 读，不陈旧）。
  handlersRef.current = {
    "search.open": () => {
      if (activePort && terminalsRef.current.has(activePort)) {
        setSearchOpen(true);
        setSearchFocusRequest((request) => request + 1);
      }
    },
    "theme.toggle": toggleTheme,
    "port.refresh": refreshPorts,
    "settings.open": () => setSettingsCategory("connection"),
    "about.open": () => setSettingsCategory("about"),
    "remote.open": openRemoteManager,
    "macro.palette": () => setMacroPaletteOpen(true),
    "script.palette": () => setScriptPaletteOpen(true),
    "port.palette": () => setPortPaletteOpen(true),
    "activity.toggle-ports": () => setActivity(activity === "ports" ? null : "ports"),
    "activity.toggle-macros": () => setActivity(activity === "macros" ? null : "macros"),
    "activity.toggle-scripts": () => setActivity(activity === "scripts" ? null : "scripts"),
    "port.close-active": () => {
      if (activePort) closePort(activePort);
    },
    "port.reconnect": () => {
      if (canRetryActivePort) void reconnectPort(activePort);
    },
    "tab.next": () => cycleTab(1),
    "tab.prev": () => cycleTab(-1),
    "tab.select": (arg) => selectTab(Number(arg)),
  };
  const modalOpen = !!(
    shareOpen || sharedDevice ||
    connectionLauncherOpen ||
    settingsCategory ||
    skillOpen ||
    pendingRun ||
    manager || remoteOpen ||
    remoteAccess ||
    webAccessRequired ||
    showWebAccess ||
    pendingPort ||
    aliasEdit ||
    colorEdit ||
    exportMacrosOpen ||
    confirmState ||
    editing ||
    editingScript ||
    macroPaletteOpen ||
    scriptPaletteOpen ||
    portPaletteOpen ||
    deviceDetail ||
    portDetail ||
    sshManagerOpen ||
    sshEditDirect ||
    sshIssue
  );
  /** 标签页右键菜单——不算模态,但同样要压住全局快捷键:
   *  菜单浮层 z-200 在对话框 z-100 之上,快捷键此时开对话框会开进菜单底下,Esc 仲裁方向错乱。 */
  const menuOpen = tabMenu !== null;

  useShareClipboard({ enabled: isLocal, ready: remotesReady, blocked: modalOpen || menuOpen, remotes, onShare: setSharedDevice });

  // 任一对话框模态打开 → 收起菜单(避免菜单浮层压在模态之上)
  useEffect(() => {
    if (modalOpen) {
      setTabMenu(null);
    }
  }, [modalOpen]);

  // 全局快捷键 listener：模态/菜单打开时不挂（天然抑制），关闭后重挂。capture 阶段拦截。
  useEffect(() => {
    if (modalOpen || menuOpen) return;
    const onKey = (e: KeyboardEvent) => {
      const t = e.target as HTMLElement | null;
      const combo = eventToCombo(e);
      if (!combo) return;
      const hit = findAction(combo, "global");
      const searchInput = t?.matches(".searchbar__input") && hit?.id === "search.open";
      // 焦点在表单控件时跳过（不抢输入）；但 xterm 聚焦时 e.target 是隐藏的
      // .xterm-helper-textarea（终端的输入/IME 代理），那属于“终端聚焦”而非“填表”，
      // 必须放行——否则终端一聚焦，所有全局快捷键失效。
      if (
        t &&
        (t.tagName === "INPUT" ||
          t.tagName === "TEXTAREA" ||
          t.tagName === "SELECT" ||
          t.isContentEditable) &&
        !t.closest(".xterm") && !searchInput
      ) {
        return;
      }
      if (
        combo === "enter" && canRetryActivePort && !e.isComposing &&
        !e.defaultPrevented && !document.querySelector(".ctx-menu")
      ) {
        const control = t?.closest?.('button, a[href], [role="button"], [role="menuitem"], [role="menuitemradio"]');
        if (!control || control.matches('.port-item-row[data-active="true"] .port-item, .term-connection__card button')) {
          e.preventDefault();
          e.stopPropagation();
          if (!e.repeat) dispatchAction("port.reconnect");
          return;
        }
      }
      if (hit) {
        e.preventDefault();
        e.stopPropagation();
        dispatchAction(hit.id, hit.arg);
      }
    };
    window.addEventListener("keydown", onKey, true);
    return () => window.removeEventListener("keydown", onKey, true);
  }, [dispatchAction, modalOpen, menuOpen, canRetryActivePort]);

  // 所有对话框关闭后,焦点送回活动终端(打开时焦点进了对话框,关掉后终端要重新接管输入)。
  // deps 只有 modalOpen:仅在模态关闭那一拍触发;闭包里的 activePort 即当时的活动端口。
  useEffect(() => {
    if (modalOpen) return;
    const id = window.setTimeout(() => {
      terminalsRef.current.get(activePort)?.term.focus();
    }, 0);
    return () => window.clearTimeout(id);
  }, [modalOpen]);

  const duplicateTarget = tabMenu ? sshTabTarget(portRowOf(tabMenu.port), Boolean(sshHostOfPid(tabMenu.port))) : undefined;
  const tabMenuItems: ContextMenuItem[] = tabMenu ? [
    { label: "重命名 tab", onSelect: () => setAliasEdit({ port: tabMenu.port, where: "tab" }) },
    ...(isLocal ? [{ label: "连接配色…", onSelect: () => editColors(tabMenu.port) }] : []),
    { label: "清空屏幕", onSelect: () => terminalsRef.current.get(tabMenu.port)?.term.clear() },
    { sep: true },
    {
      label: captureSessions.get(tabMenu.port)?.id !== undefined ? "停止日志记录" : "开启日志记录…",
      disabled: !isLocal,
      hint: isLocal ? undefined : "仅本地桌面",
      onSelect: () => toggleTabCapture(tabMenu.port),
    },
    ...(duplicateTarget ? [
      { sep: true },
      {
        label: "复制 tab",
        disabled: sshCreating,
        onSelect: () => void newShellSession(duplicateTarget.hostId, duplicateTarget.base, tabMenu.groupId),
      },
    ] : []),
  ] : [];

  return (
    <div className="app">
      {/* 自绘标题栏:仅 Tauri 桌面(本地/远程窗口);Web 模式浏览器自带窗口管理 */}
      {isTauri() && <TitleBar />}
      {!isLocal && !secureWeb && accessStatus?.enabled && !httpAuthenticated && <div className="access-banner">
        {accessStatus.scope === "all" ? "此设备的连接需要验证" : "部分连接需要验证"}
        {canOpenHttps && <button className="btn" onClick={() => void openSecureAccess()}>打开 HTTPS 验证页面</button>}
        {allowHttpVerification && <button className="btn" onClick={() => setWebAccessOpen(true)}>通过 HTTP 验证</button>}
      </div>}
      {secureWeb && accessError && <div className="access-banner" role="alert">
        {accessError}<button className="btn" onClick={() => setAccessCheck((value) => value + 1)}>重试</button>
      </div>}
      {(secureWeb || allowHttpVerification) && accessStatus?.enabled && accessStatus.authenticated && <div className="access-banner">
        {httpAuthenticated ? "已通过 HTTP 验证远程访问" : "已验证远程访问"}
        <button className="btn" onClick={() => void logoutWebAccess(allowHttpVerification).then(() => {
          setAccessStatus((status) => status && { ...status, authenticated: false });
          setAccessCheck((value) => value + 1);
        }).catch((error: Error) => libError(error.message))}>退出验证</button>
      </div>}
      <div className="app__body">
        <WorkspaceSidebar
          panel={sidebarPanel}
          collapsed={activity === null}
          onPanel={(panel) => { setActivity(current => current === panel ? null : panel); if (panel !== sidebarPanel) setSidebarQuery(""); }}
          showScripts={showScripts}
          counts={{ ports: portGroups.reduce((sum, group) => sum + (group.kind === "ssh" ? 1 : group.ports.length), 0), macros: Object.keys(macros).length, scripts: Object.keys(scripts).length }}
          running={{ macros: macroRunning, scripts: scriptRunning }}
          failed={{ macros: macroFailed, scripts: scriptFailed }}
          query={sidebarQuery}
          onQuery={setSidebarQuery}
          onNew={() => sidebarPanel === "ports"
            ? readOnlySsh ? setPortPaletteOpen(true) : setConnectionLauncherOpen(true)
            : sidebarPanel === "macros" ? openMacroEditor(null) : openScriptEditor(null)}
          onRemote={isTauri() ? openRemoteManager : undefined}
          remoteLabel={isLocal ? "设备与连接" : undefined}
          onShare={() => setShareOpen(true)}
          width={sidebarWidth}
          tools={<WorkspaceSettingsMenu onOpen={setSettingsCategory} />}
          view={sidebarPanel === "ports" ? {
            label: listView === "default" ? "按设备" : "按分组",
            items: [
              { label: "按设备", checked: listView === "default", onSelect: () => setListView("default") },
              { label: "按分组", checked: listView === "groups", onSelect: () => setListView("groups") },
            ],
          } : undefined}
          onRefresh={sidebarPanel === "ports" ? () => { refreshPorts(); sharedGroups.reload(); } : undefined}
          /* 面板 ··· 菜单:按当前面板组装(原各面板 section-head 上的动作迁此) */
          moreItems={
            sidebarPanel === "ports" ? undefined : sidebarPanel === "macros" ? [
              { label: "导入宏", onSelect: () => importInputRef.current?.click() },
              { label: "导出宏", disabled: Object.keys(macros).length === 0, onSelect: () => setExportMacrosOpen(true) },
            ] : [
              { label: "脚本编写指南", onSelect: () => { setSkillOpen(true); if (skillText === null) fetchSkill(); } },
              { sep: true },
              { label: "导入脚本", onSelect: () => scriptImportInputRef.current?.click() },
              { label: "导出脚本", disabled: Object.keys(scripts).length === 0, onSelect: () => setExportScriptsOpen(true) },
            ]
          }
        >
          {(!isTauri() || isRemote) && (
            <div className="sidebar__conn">
              <span className={`dot ${connected ? "on" : "off"}`} />
              {isRemote ? "远程" : "Web"} · {connConfig.host}:{connConfig.port}
            </div>
          )}

          {sidebarPanel === "ports" && (
            <PortsPanel
              orderScope={isLocal ? "local" : `${connConfig.host}:${connConfig.port}`}
              grouping={sharedGroups.grouping}
              groupsReady={sharedGroups.ready}
              groupsError={sharedGroups.error}
              onUpdateGroups={sharedGroups.update}
              onToggleCustomGroup={sharedGroups.toggleCollapsed}
              visible={activity !== null}
              portGroups={portGroups}
              links={inventory(sshHosts, remotes, links).flatMap(d => d.link && !pending(d) ? [d.link] : [])}
              onManage={isLocal ? key => setManager({ key }) : undefined}
              query={sidebarQuery}
              remotes={remotes}
              portCollapsed={portCollapsed}
              onTogglePortGroup={togglePortGroup}
              activePort={activePort}
              openPorts={openPorts}
              aliasEditPort={aliasEdit?.where === "list" ? aliasEdit.port : null}
              onSetAliasEdit={(pid) => setAliasEdit({ port: pid, where: "list" })}
              onTriggerPort={triggerPort}
              onCommitAlias={commitAlias}
              onCancelAlias={() => setAliasEdit(null)}
              onForceClose={forceClosePort}
              onReconnectRemote={reconnectRemote}
              onVerifyRemote={isLocal ? setRemoteAccess : undefined}
              onDisconnectRemote={disconnectRemote}
              onRemoveRemote={removeRemote}
              onRenameRemote={renameRemote}
              onShowDeviceDetail={(target) =>
                setDeviceDetail(
                  target.kind === "local"
                    ? { kind: "local" }
                    : target.kind === "remote"
                      ? { kind: "remote", id: target.dev.id }
                      : target.kind === "ssh"
                        ? { kind: "ssh", id: target.devId }
                        : { kind: "meta", id: target.device.id }
                )
              }
              onSshAction={onSshAction}
              readOnlySsh={readOnlySsh}
              onNewSshTerminal={(pid) => {
                const row = portRowOf(pid);
                if (row?.locked) { void openPortAccess(row); return; }
                const target = sshTabTarget(portRowOf(pid), Boolean(sshHostOfPid(pid)));
                if (target) void newShellSession(target.hostId, target.base);
              }}
              onClosePort={(pid) => closePort(pid)}
              onCopyPortKey={(row) => {
                void copyText(row.name).then((ok) => {
                  if (ok) libNotify(`已复制端口键：${row.name}`, 3000);
                  else libError(`复制失败，可右键「端口详情」手动复制：${row.name}`);
                });
              }}
              onShowPortDetail={(pid) => setPortDetail(pid)}
              onRefresh={() => { refreshPorts(); sharedGroups.reload(); }}
              listView={listView}
            />
          )}

          {sidebarPanel === "macros" && (
            <NamedLibraryPanel
              query={sidebarQuery}
              items={macros}
              hasItems={Object.keys(macros).length > 0}
              collapsed={macroCollapsed}
              onToggleGroup={toggleMacroGroup}
              onRenameGroup={renameMacroGroup}
              onDissolveGroup={askDissolveMacroGroup}
              importRef={importInputRef}
              onImportFile={onImportFile}
              emptyHint="暂无宏，点击上方“新建宏”添加"
              storageHint={!isLocal ? "宏库与所连服务共用，修改会同步到桌面及其他页面。" : undefined}
              renderRow={(name) => (
                <MacroRow
                  key={name}
                  name={name}
                  disabled={!activePort}
                  onRun={() => {
                    runMacro(name);
                    // 运行后焦点交还终端:否则焦点留在按钮上,回车会再次触发本按钮(重复运行宏)
                    activeTerm?.term.focus();
                  }}
                  onEdit={() => openMacroEditor(name)}
                  onDelete={() => deleteMacro(name)}
                />
              )}
            >
              <RunCards
                runs={macroRuns}
                kindLabel="宏"
                hasLogs={false}
                expandedLog={null}
                onToggleExpand={() => {}}
                onStop={(runId) => cmdTransport()?.stopMacro(runId)}
                onDismiss={(runId) => setMacroRuns((prev) => { const n = new Map(prev); n.delete(runId); return n; })}
              />
            </NamedLibraryPanel>
          )}

          {sidebarPanel === "scripts" && (
            <NamedLibraryPanel
              query={sidebarQuery}
              items={scripts}
              hasItems={Object.keys(scripts).length > 0}
              collapsed={scriptCollapsed}
              onToggleGroup={toggleScriptGroup}
              onRenameGroup={renameScriptGroup}
              onDissolveGroup={askDissolveScriptGroup}
              importRef={scriptImportInputRef}
              onImportFile={onImportScripts}
              emptyHint="暂无脚本，点击上方“新建脚本”添加"
              storageHint={!isLocal ? scriptEnabled ? "脚本库与所连服务共用，修改会同步到桌面及其他页面。" : "脚本库与所连服务共用；当前可查看和编辑，服务未开启远程脚本执行。" : undefined}
              renderRow={(name) => (
                <ScriptRow
                  key={name}
                  name={name}
                  onRun={() => {
                    runScript(name);
                    // 仅在不弹参数框时回焦终端;弹框场景焦点应进对话框(由 modalOpen effect 接管)
                    if (!scripts[name]?.params?.length) activeTerm?.term.focus();
                  }}
                  onEdit={() => openScriptEditor(name)}
                  onDelete={() => deleteScript(name)}
                />
              )}
            >
              <RunCards
                runs={scriptRuns}
                kindLabel="脚本"
                hasLogs
                expandedLog={expandedLog}
                onToggleExpand={(runId) => setExpandedLog((v) => (v === runId ? null : runId))}
                onStop={(runId) => cmdTransport()?.stopScript(runId)}
                onPauseToggle={(runId, nextPaused) => {
                  // 乐观更新卡片暂停态(后端无暂停事件推送,发起端即真相);结果到达后随 done 失效。
                  setScriptRuns((prev) => {
                    const card = prev.get(runId);
                    if (!card || card.status !== "running") return prev;
                    return new Map(prev).set(runId, { ...card, paused: nextPaused });
                  });
                  if (nextPaused) cmdTransport()?.pauseScript(runId);
                  else cmdTransport()?.resumeScript(runId);
                }}
                onDismiss={(runId) => {
                  setScriptRuns((prev) => { const n = new Map(prev); n.delete(runId); return n; });
                  if (expandedLog === runId) setExpandedLog(null);
                }}
              />
            </NamedLibraryPanel>
          )}
        </WorkspaceSidebar>
        {/* 分隔条(Splitter):两卡之间 4px 缝隙即分隔条本体,折叠态也保留。
            线位=clamp(鼠标−卡片左缘−图标栏宽, MIN_W, MAX_W)——线贴着鼠标走,不会越过;
            展开态左拖:线到最小宽停住,鼠标再左推越过 COLLAPSE_X 才收起;
            收起后右拖:自武装点 80px 才展开,展开瞬间线停在最小宽(鼠标右侧),
            鼠标追上线后继续跟手。宽度更新 rAF 合帧:高刷鼠标事件每帧最多渲染一次。 */}
        <div
          className="sidebar-resizer"
          onMouseDown={(e) => {
            e.preventDefault();
            const sidebarLeft = document.querySelector(".sidebar")!.getBoundingClientRect().left;
            // 折叠态在闭包内本地跟踪:setActivity 后读不到新值
            let collapsedNow = activity === null;
            // 展开「武装点」:收起瞬间(或折叠态按下时)的鼠标位,右拖 80px 才展开
            let expandArmedAt = e.clientX - sidebarLeft;
            document.body.style.cursor = "col-resize";
            document.body.style.userSelect = "none";
            const clampPanel = (x: number) =>
              Math.max(SPLITTER_MIN_W, Math.min(SPLITTER_MAX_W, x - SPLITTER_RAIL_W));
            let raf = 0;
            let pendingX: number | null = null;
            const flush = () => {
              raf = 0;
              if (pendingX === null) return;
              setSidebarWidth(clampPanel(pendingX));
              pendingX = null;
            };
            const onMove = (ev: MouseEvent) => {
              const x = ev.clientX - sidebarLeft;
              if (collapsedNow) {
                if (x > expandArmedAt + SPLITTER_EXPAND_DX) {
                  collapsedNow = false;
                  setActivity(lastExpandedRef.current);
                  setSidebarWidth(clampPanel(x));
                }
                return;
              }
              if (x < SPLITTER_COLLAPSE_X) {
                collapsedNow = true;
                expandArmedAt = x; // 从收起位置重新武装(展开阈值随之抬到收起点+80,无重叠)
                setActivity(null);
                return;
              }
              pendingX = x;
              if (!raf) raf = requestAnimationFrame(flush);
            };
            const onUp = () => {
              if (raf) cancelAnimationFrame(raf);
              flush(); // 补上合帧中最后一帧
              document.body.style.cursor = "";
              document.body.style.userSelect = "";
              window.removeEventListener("mousemove", onMove);
              window.removeEventListener("mouseup", onUp);
            };
            window.addEventListener("mousemove", onMove);
            window.addEventListener("mouseup", onUp);
          }}
          onDoubleClick={() => setSidebarWidth(280)}
          title="拖动调整宽度（双击重置；拖到最窄自动折叠，右拖展开）"
        />

      {/* main--solo:单分栏时 group 聚焦边框与卡片边框零间隙相邻会叠成 2px 双线,
          CSS 据此抑制 group 边框(分栏 ≥2 时仍需它作聚焦窗格指示) */}
      <main className={"main" + (leafGroupIds(layout).length === 1 ? " main--solo" : "")}>
        {serviceError && (
          <div className="banner banner--err" role="alert">
            <IconAlert /> {serviceError}
            <button className="banner__close" onClick={() => setServiceError("")} title="关闭" aria-label="关闭">
              <IconClose />
            </button>
          </div>
        )}

        {/* 分栏布局：递归渲染 layout（split→flex，leaf→GroupView 含标签栏+终端区） */}
        {renderPane(layout)}
        {/* TermView 实例池：固定渲染于此（offscreen 隐藏），DOM 由 TermView 经 appendChild
            挪入所属 group 的终端容器（DOM reparent）。跨 group 搬 tab 只换容器、组件不重建 → 保 scrollback。 */}
        {/* 运行结果 toast:面板不可见时的完成/失败反馈,点击跳对应面板 */}
        {toasts.length > 0 && (
          <div className="toast-area" aria-live="polite">
            {toasts.map((t) => (
              <button
                key={t.id}
                className={`toast toast--${t.ok ? "ok" : "err"}`}
                onClick={() => {
                  if (t.panel) setActivity(t.panel);
                  setToasts((prev) => prev.filter((x) => x.id !== t.id));
                }}
              >
                <span className="toast__mark">{t.ok ? "✓" : "✗"}</span>
                <span className="toast__text">{t.text}</span>
                {t.panel && <span className="toast__go">查看</span>}
              </button>
            ))}
          </div>
        )}

        <div className="term-pool" aria-hidden>
          {openPorts.map((port) => {
            const gid = groupOfPort.get(port);
            const g = gid ? groups[gid] : undefined;
            return (
              <TermView
                key={port}
                port={port}
                cursorColor={colorsOf(port)?.cursor}
                targetContainer={gid ? groupContainers.get(gid) ?? null : null}
                visible={!!g && g.activePort === port && !portAttempts.has(port)}
                focused={!!g && gid === focusedGroupId && g.activePort === port && !portAttempts.has(port)}
                onWrite={(p, data) => {
                  touch(p, "tx");
                  cmdTransport()?.write(p, data);
                }}
                onReady={(inst) => {
                  if (inst) terminalsRef.current.set(port, inst);
                  else terminalsRef.current.delete(port);
                }}
                onResize={(p, cols, rows) => {
                  void cmdTransport()?.resize(p, cols, rows).catch(() => {/* 断连期丢弃 */});
                }}
                disconnected={disconnectedPorts.has(port)}
                onReconnect={() => reconnectPort(port)}
                recbar={
                  isLocal && (recBarByPort.get(port) ?? false)
                    ? {
                        state: captureSessions.get(port)?.state ?? "idle",
                        path: captureSessions.get(port)?.path ?? "",
                        defaultName:
                          captureSessions.get(port)?.defaultName ??
                          defaultCaptureName(port, devLabelOf(port)),
                        error: captureSessions.get(port)?.error,
                        onSelect: () => void selectCaptureFile(port),
                        onToggle: () => toggleCapture(port),
                      }
                    : undefined
                }
                recCtl={
                  isLocal
                    ? { visible: recBarByPort.get(port) ?? false, toggle: () => toggleRecBar(port) }
                    : undefined
                }
              />
            );
          })}
        </div>
      </main>

      {tabMenu && <ContextMenu
        x={tabMenu.x} y={tabMenu.y} items={tabMenuItems}
        onClose={(reason) => { setTabMenu(null); if (reason === "escape" || reason === "item") activeTerm?.term.focus(); }}
      />}

      {colorEdit && <ConnectionColorsDialog
        label={colorEdit.label}
        colors={colorEdit.draft}
        defaults={{
          tab: getComputedStyle(document.documentElement).getPropertyValue("--accent").trim() || "#6a75d8",
          cursor: themeDefOf(theme).term.cursor ?? "#e0e0e0",
        }}
        error={colorError}
        onChange={(draft) => { setColorEdit({ ...colorEdit, draft }); setColorError(""); }}
        onSave={saveColors}
        onCancel={() => setColorEdit(null)}
      />}

      {connectionLauncherOpen && <ConnectionLauncher
        onClose={() => setConnectionLauncherOpen(false)}
        onSerial={() => { setConnectionLauncherOpen(false); setPortPaletteOpen(true); }}
        local={isLocal}
        onSsh={() => { setConnectionLauncherOpen(false); if (isLocal) setManager({}); else setSshManagerOpen(true); }}
      />}

      {/* 串口配置对话框（key=pendingPort：换端口重挂，别名输入状态重置） */}
      {pendingPort && (
        <SerialConfigDialog
          key={pendingPort}
          port={pendingPort}
          config={serialConfig}
          initialAlias={aliasOf(pendingPort) ?? ""}
          onChange={setSerialConfig}
          onConfirm={confirmOpen}
          onCancel={() => setPendingPort(null)}
        />
      )}

      {/* 宏批量导出对话框 */}
      {exportMacrosOpen && (
        <ExportMacrosDialog
          macros={macros}
          onConfirm={async (names) => {
            const obj: Record<string, Macro> = {};
            for (const n of names) obj[n] = macros[n];
            // 单选→「名.macro.json」(与编辑器内单导出同名)；多选/全选→默认集合名
            const filename =
              names.length === 1
                ? `${sanitizeFileName(names[0])}.macro.json`
                : "serial-studio-macros.json";
            try {
              const saved = await downloadJson(filename, obj);
              if (saved) setExportMacrosOpen(false); // 用户取消（saved=false）则保持对话框打开
            } catch (e) {
              libError(`导出失败：${String(e)}，请重试或更换保存位置`);
            }
          }}
          onCancel={() => setExportMacrosOpen(false)}
        />
      )}

      {/* 脚本批量导出对话框 */}
      {exportScriptsOpen && (
        <ExportScriptsDialog
          scripts={scripts}
          onConfirm={async (names) => {
            const obj: Record<string, Script> = {};
            for (const n of names) obj[n] = scripts[n];
            // 单选→「名.script.json」(与编辑器内单导出同名)；多选/全选→默认集合名
            const filename =
              names.length === 1
                ? `${sanitizeFileName(names[0])}.script.json`
                : "serial-studio-scripts.json";
            try {
              const saved = await downloadJson(filename, obj);
              if (saved) setExportScriptsOpen(false);
            } catch (e) {
              libError(`导出失败：${String(e)}，请重试或更换保存位置`);
            }
          }}
          onCancel={() => setExportScriptsOpen(false)}
        />
      )}

      {/* 设置页（VS Code 式：搜索 + 分类 + 列表，整合连接/快捷键/关于） */}
      {settingsCategory && (
        <SettingsPage
          initialCategory={settingsCategory}
          renderHost={isLocal ? (hostId, purpose, close) => <LinkedSshEditor hostId={hostId} purpose={purpose}
            hosts={sshHosts} remotes={remotes} links={links} update={updateLinks} saveSsh={saveSsh} close={close} /> : undefined}
          links={links}
          version={version}
          connConfig={connConfig}
          srvSettings={srvSettings}
          srvFailed={srvFailed}
          onRetrySrv={loadSrvSettings}
          showServer={isTauri() && !isRemote}
          onConnChange={(c) => {
            if (secureWeb && (c.host !== location.hostname || c.port !== Number(location.port || 443))) {
              try { window.location.assign(accessOrigin(c.host, c.port, true)); }
              catch { libError("服务地址无效"); }
              return;
            }
            saveConn(c);
            setConnConfig(c);
            // 不关页：反馈走页内「已应用」脉冲,连接结果走 toast(成功/超时失败,见 pendingConn effects)
            setPendingConn(`${c.host}:${c.port}`);
          }}
          onSaveSrv={async (s) => {
            if (!isTauri()) return;
            try {
              await tauriInvoke("apply_settings", { settings: s });
              setSrvSettings(s);
              setErrorMsg("");
              setConnConfig({ host: s.ws_host, port: s.ws_port });
            } catch (e) {
              libError(String(e));
            }
          }}
          onClose={() => setSettingsCategory(null)}
        />
      )}

      {skillOpen && (
        <ScriptSkillDialog text={skillText} failed={skillFailed} onRetry={fetchSkill} onClose={() => setSkillOpen(false)} />
      )}
      {pendingRun && scripts[pendingRun]?.params?.length && (
        <ScriptRunParamsDialog
          scriptName={pendingRun}
          params={scripts[pendingRun]!.params!}
          initialValues={scriptArgs[pendingRun]}
          onConfirm={(args) => {
            // 缓存实际提交的值(而非表单中间态),下次预填;取消不写,保留上次有效值
            const next = { ...scriptArgs, [pendingRun]: args };
            setScriptArgs(next);
            persistScriptArgs(next);
            setPendingRun(null);
            doRun(pendingRun, args);
          }}
          onCancel={() => setPendingRun(null)}
        />
      )}
      {macroPaletteOpen && (
        <MacroPalette
          macros={macros}
          activePort={activePort}
          onRun={runMacro}
          onClose={() => {
            setMacroPaletteOpen(false);
            // 关面板后焦点还给活动终端，否则执行完宏无法继续键入（同 SearchBar）
            activeTerm?.term.focus();
          }}
        />
      )}
      {scriptPaletteOpen && (
        <ScriptPalette
          scripts={scripts}
          activePort={activePort}
          onRun={runScript}
          onClose={() => {
            setScriptPaletteOpen(false);
            activeTerm?.term.focus();
          }}
        />
      )}
      {portPaletteOpen && (
        <PortPalette
          ports={allPorts}
          deviceOf={portDeviceLabelOf}
          onSelect={triggerPort}
          onClose={() => {
            setPortPaletteOpen(false);
            activeTerm?.term.focus();
          }}
        />
      )}
      {shareOpen && <DeviceShareDialog loadAddresses={loadShareAddresses} onClose={() => setShareOpen(false)} />}
      {sharedDevice && <ConfirmDialog
        title="添加分享的远程设备？"
        message={`剪贴板中发现设备分享链接：${sharedDevice.host}:${sharedDevice.port}。是否添加到远程设备列表？`}
        confirmText="添加设备"
        onConfirm={() => {
          const input = sharedDevice.secure ? { ...sharedDevice, securePort: sharedDevice.port } : sharedDevice;
          if (!addRemoteDevice(input)) libNotify("此设备已在远程设备列表中");
          setSharedDevice(null);
        }}
        onCancel={() => setSharedDevice(null)}
      />}
      {manager && isLocal && <DeviceManager
        key={JSON.stringify(manager)} target={manager} hosts={sshHosts} remotes={remotes}
        links={links} problem={linksProblem} update={updateLinks}
        online={devOnline} sshConnection={sshConnection} serviceConnection={services.state} testOf={id => sshTests.get(id)}
        saveSsh={saveSsh} saveService={saveService}
        onTest={testSsh} onOpen={id => onSshAction(id, "connect")} onDelete={deleteSshHost}
        onVerify={setRemoteAccess} onReconnect={reconnectRemote} onDisconnect={disconnectRemote}
        onRemove={removeRemote} onClose={() => setManager(null)}
      />}
      {remoteOpen && (
        <RemoteDialog
          input={remoteInput}
          onChange={setRemoteInput}
          onConfirm={addRemote}
          onCancel={() => setRemoteOpen(false)}
          existing={remotes.map((r) => `${r.host}:${r.port}`)}
          allowSecure={isLocal}
        />
      )}
      {(webAccessRequired || showWebAccess) && <AccessDialog label={location.host} insecure={showWebAccess}
        onCancel={showWebAccess ? () => setWebAccessOpen(false) : undefined} onVerify={async (code) => {
        await verifyWebAccess(code, allowHttpVerification);
        const status = await fetchAccessStatus(location.origin);
        if (!status?.authenticated) throw new Error("无法建立验证会话，请检查浏览器是否允许本站 Cookie");
        setAccessStatus(status);
        setWebAccessOpen(false);
        setAccessCheck((value) => value + 1);
      }} />}
      {remoteAccess && <AccessDialog key={remoteAccess.id} label={remoteAccess.nickname || remoteAccess.host} desktop={remoteAccess}
        onCancel={() => setRemoteAccess(null)} onVerify={async (code, options) => {
        const current = remotesRef.current.find((item) => item.id === remoteAccess.id);
        if (!current) throw new Error("此远程设备已移除，请重新添加");
        if (options?.securePort !== current.securePort || Boolean(options?.verifyHttp) !== Boolean(current.verifyHttp)) {
          const updated = remotesRef.current.map((item) => item.id === current.id ? { ...item, ...options } : item);
          await tauriInvoke("save_remotes", { remotes: updated });
          remotesRef.current = updated;
          setRemotes(updated);
        }
        await tauriInvoke("verify_remote_access", { devId: current.id, code });
        setRemoteAccess(null);
        if (!sessionRef.current.devOnline[current.id]) services.run({ ...current, ...options }, true);
        libNotify("远程设备已验证，正在连接…");
      }} />}
      {/* 通用设备详情(remote/SSH/本机):按 id 实时查找,设备被删 → info 为空 → 不渲染 */}
      {deviceDetail && (() => {
        let info: DeviceDetailInfo | null = null;
        if (deviceDetail.kind === "remote") {
          const dev = remotes.find((r) => r.id === deviceDetail.id);
          if (dev) {
            info = {
              icon: "globe",
              binding: isLocal ? { id: dev.id, host: dev.host, mac: dev.mac } : undefined,
              label: dev.nickname?.trim() || `${dev.host}:${dev.port}`,
              rows: [
                { label: "地址", value: `${dev.host}:${dev.port}`, copy: true },
                ...resolvedRows,
                { label: "昵称", value: dev.nickname?.trim() || "未设置" },
                { label: "设备 ID", value: dev.id, copy: true },
              ],
              online: devOnline[dev.id],
              statusNode: <><span className={devOnline[dev.id] ? "dot on" : "dot"} /> {services.state(dev).label}</>,
              ports: portsByDev[dev.id] ?? [],
              hint: "设备 ID 是该设备的稳定标识（MCP 寻址等用途），重连/改名不变。",
            };
          }
        } else if (deviceDetail.kind === "ssh") {
          const host = sshHosts.find((h) => h.id === deviceDetail.id);
          if (host) {
            const rows = portsByDev[host.id] ?? [];
            const connection = sshConnection(host.id);
            info = {
              icon: "ssh",
              binding: isLocal ? { id: host.id, host: host.host, mac: host.mac } : undefined,
              label: host.nickname?.trim() || `${host.username}@${host.host}`,
              rows: [
                { label: "地址", value: `${host.host}:${host.port}`, copy: true },
                ...resolvedRows,
                { label: "用户", value: host.username },
                { label: "认证", value: sshAuthLabel(host.auth) },
                { label: "设备 ID", value: host.id, copy: true },
                { label: "端点", value: host.endpoints.map((e) => e.alias?.trim() || e.name).join(" · ") || "—" },
              ],
              statusNode: <><span className={connection.tone === "ok" ? "dot on" : "dot"} /> {connection.label}</>,
              portsText:
                rows.map((p) => displayPortName(p.name)).join(" · ") ||
                host.endpoints.map((e) => e.alias?.trim() || e.name).join(" · "),
              ports: rows,
              hint: "连接按需建立（首次打开终端时连）；凭据仅存于所连 server，此处不显示。",
            };
          }
        } else if (deviceDetail.kind === "meta") {
          // 级联补充卡:属主注册在远程 server 上,本机无注册表条目——元数据/端口行
          // 实时取自端口列表(行上 device),查无(设备消失)→ 弹窗自然关闭。
          const meta = (() => {
            for (const rows of Object.values(portsByDev)) {
              const row = rows.find((r) => r.device?.id === deviceDetail.id);
              if (row?.device) return { device: row.device, ports: rows };
            }
            return undefined;
          })();
          if (meta) {
            const d = meta.device;
            const opened = meta.ports.filter((p) => p.opened).length;
            info = {
              icon: d.via === "ssh" ? "ssh" : "globe",
              label: d.label,
              rows: [
                ...(d.detail ? [{ label: "地址", value: d.detail, copy: true }] : []),
                { label: "设备 ID", value: d.id, copy: true },
                { label: "来源", value: d.via === "ssh" ? "SSH 设备（经远程 server 级联）" : "远程 server（级联）" },
              ],
              statusNode:
                d.via === "ssh" ? (
                  opened > 0 ? (
                    <><span className="dot on" /> 在线 · {opened} 个活动会话</>
                  ) : (
                    <><span className="dot" /> 空闲</>
                  )
                ) : d.online === true ? (
                  <><span className="dot on" /> 在线</>
                ) : d.online === false ? (
                  <><span className="dot off" /> 离线</>
                ) : (
                  <><span className="dot" /> 连接中…</>
                ),
              portsText: meta.ports.map((p) => displayPortName(p.name)).join(" · ") || "无可见端口",
              ports: meta.ports,
              hint: "该设备注册在所连的远程 server 上，此处为只读视图（管理需到那台 server）。",
            };
          }
        } else {
          info = {
            icon: "plug",
            label: "本地",
            rows: [{ label: "设备 ID", value: "local" }],
            online: true,
            ports: portsByDev["local"] ?? [],
          };
        }
        return info ? <DeviceDetailDialog info={info} onClose={() => setDeviceDetail(null)} /> : null;
      })()}
      {/* 端口详情:按 pid 实时查行(行消失/设备删除 → 不渲染,弹窗自然关闭)。
          端口键 = 服务端侧键(脚本/MCP 寻址值);类别/状态读结构化字段(老 server 回退推断)。 */}
      {portDetail && (() => {
        const row = portRowOf(portDetail);
        if (!row) return null;
        const d = row.device;
        const isSshRow = isNonSerialPid(portDetail);
        const cfg = portConfigs[portDetail];
        const info: PortDetailInfo = {
          icon: isSshRow ? "ssh" : "plug",
          label: row.alias?.trim() ? `${row.alias}（${displayPortName(row.name)}）` : displayPortName(row.name),
          rows: [
            { label: "端口键", value: row.name, copy: true },
            ...(row.hardware ? [{ label: "硬件信息", value: row.hardware }] : []),
            ...(d
              ? [
                  { label: "属主设备", value: d.label },
                  ...(d.detail ? [{ label: "设备地址", value: d.detail, copy: true }] : []),
                  { label: "设备 ID", value: d.id, copy: true },
                ]
              : []),
            {
              label: "类别",
              value: isSshRow
                ? row.instance != null
                  ? `SSH 终端（实例 @${row.instance}）`
                  : "SSH 端点"
                : "串口",
            },
            {
              label: "状态",
              value: row.disconnected
                ? "已断开（可重连）"
                : row.opened
                  ? `已打开 · ${row.holders} 人共享`
                  : "未打开",
            },
            ...(!isSshRow && cfg ? [{ label: "当前配置", value: formatConfig(cfg) }] : []),
          ],
        };
        return <PortDetailDialog info={info} onClose={() => setPortDetail(null)} />;
      })()}
      {isLocal && <Approvals />}
      {sshManagerOpen && !readOnlySsh && (
        <SshManagerDialog
          hosts={sshHosts}
          testOf={(id) => sshTests.get(id)}
          onCommit={commitSshHost}
          onDelete={deleteSshHost}
          onTest={testSsh}
          onClose={() => setSshManagerOpen(false)}
        />
      )}

      {/* 独立编辑弹窗：右键/认证失败直达，不经管理列表 */}
      {sshEditDirect && (
        <SshEditDialog
          host={sshEditDirect.host}
          duplicate={sshEditDirect.duplicate}
          existing={sshHosts}
          onCommit={commitSshHost}
          onClose={() => setSshEditDirect(null)}
        />
      )}

      {/* 宏编辑器 */}
      {editing && (
        <MacroEditor
          name={editorName}
          macro={editorMacro}
          error={editorError}
          isNew={editing.isNew}
          groups={macroGroupNames}
          onName={setEditorName}
          onMacroChange={setEditorMacro}
          onSave={saveMacroDef}
          onDelete={() => deleteMacro(editing.name)}
          onCancel={macroLib.closeEditor}
        />
      )}

      {/* 脚本编辑器 */}
      {editingScript && (
        <ScriptEditor
          name={editorScriptName}
          script={editorScript}
          error={editorScriptError}
          isNew={editingScript.isNew}
          groups={scriptGroupNames}
          onName={setEditorScriptName}
          onScriptChange={setEditorScript}
          onSave={saveScriptDef}
          onDelete={() => deleteScript(editingScript.name)}
          onCancel={scriptLib.closeEditor}
        />
      )}

      {/* 确认弹窗:必须排在所有对话框之后——overlay 同 z-index 时后来者居上,
          放前面会被编辑器盖住(如编辑器 dirty 确认弹在编辑器下层不可见) */}
      {sshIssue && (() => {
        const host = sshIssueHost(sshIssue);
        if (!host) return null;
        const { error } = sshIssue;
        const operation = "hostId" in sshIssue ? "test" : "connect";
        if (error.kind === "auth_failed") {
          return (
            <SshAuthDialog
              host={host}
              operation={operation}
              onRetryPassword={(pw, save) => void retrySshAuth(sshIssue, pw, save)}
              onEdit={() => {
                setSshIssue(null);
                onSshAction(host.id, "edit");
              }}
              onCancel={() => setSshIssue(null)}
            />
          );
        }
        if (error.kind === "host_key_unknown" || error.kind === "host_key_changed") {
          return (
            <SshTrustDialog
              host={host}
              operation={operation}
              error={error}
              onTrust={() => void trustSshHost(sshIssue)}
              onCancel={() => setSshIssue(null)}
            />
          );
        }
        return null;
      })()}
      {isLocal && (() => {
        const item = recovered.find(n => sshHosts.some(h => h.id === n.id && h.host === n.host && h.mac));
        const host = item && sshHosts.find(h => h.id === item.id);
        if (!item?.used || !host) return null;
        const ip = item.used;
        return <RecoveredAddress key={item.saveToken} notice={item} expires={item.expires}
          label={host.nickname?.trim() || host.username + "@" + host.host}
          onSave={(id, token) => saveRecovered(id, token, ip)}
          onDismiss={() => setRecovered(prev => prev.filter(n => n.saveToken !== item.saveToken))} />;
      })()}
      {/* 换址提示:一次一条,连接按 id 实时查注册表(已删除的通知自然失效) */}
      {(() => {
        const notice = addressNotices.find((n) => addressTarget(n, sshHosts, remotes));
        const target = notice && addressTarget(notice, sshHosts, remotes);
        if (!notice || !target) return null;
        // 目标地址来自本机 SSH Config 的连接:地址不在表单里,只展示找到的地址
        const fixed = target.ssh?.auth.type === "config";
        return <AddressNoticeDialog key={JSON.stringify([notice.kind, notice.id, notice.host, notice.candidates])}
          notice={notice}
          label={target.label}
          onConnectOnce={notice.kind === "ssh" && !fixed ? (ip) => void connectOnce(notice, ip) : undefined}
          onUse={fixed ? undefined : (ip) => useAddress(notice, ip)}
          fixedReason={fixed ? "该连接的目标地址由本机 SSH Config 决定，请在那里修改。" : undefined}
          onIgnore={() => ignoreAddressNotice(notice)} />;
      })()}
      {confirmState && (
        <ConfirmDialog
          title={confirmState.title}
          icon={confirmState.icon}
          message={confirmState.message}
          confirmText={confirmState.confirmText}
          tone={confirmState.tone}
          onConfirm={confirmState.onConfirm}
          onCancel={() => setConfirmState(null)}
        />
      )}
      </div>
      {/* 底部状态栏:服务状态 + 瞬时消息(错误/提示,原主区顶部 banner 迁此,自动消失) */}
      <footer className="statusbar">
        <span
          className={`statusbar__msg statusbar__conn${connected ? "" : " statusbar__conn--off"}`}
          title={connected ? "已连接" : "未连接"}
          aria-label={connected ? "已连接" : "未连接"}
        >
          <span className={`dot${connected ? " on" : ""}`} />
          {connected ? "已连接" : "未连接"}
        </span>
        {errorMsg && (
          <span className="statusbar__msg statusbar__msg--err" role="alert" title={errorMsg}>
            <IconAlert /> {errorMsg}
          </span>
        )}
        {notice && (
          <span className="statusbar__msg" role="status" title={notice}>
            <IconInfo /> {notice}
          </span>
        )}
        {/* 通道条(原主区底部迁此,置右):活动端口的仪器状态 + TX/RX LED */}
        {activePort && activeConfig && (
          <div className="channel-strip">
            <span className="channel-strip__port">
              {activePortLabel}
            </span>
            <span className="channel-strip__sep">·</span>
            <span className="channel-strip__config">
              {channelConfigText ?? formatConfig(activeConfig)}
            </span>
            {activeHolders > 0 && (
              <>
                <span className="channel-strip__sep">·</span>
                <span className="channel-strip__holders">● {activeHolders} 人</span>
              </>
            )}
            <Leds port={activePort} activityRef={activityRef} />
          </div>
        )}
      </footer>
    </div>
  );
}

/** 分栏拖动手柄:拖动按容器内坐标实时改比例(reducer 内 clamp 0.15–0.85),双击复位 0.5。
 *  容器取 parentElement(即 .pane-split)。手柄负边距悬浮在分界线上不占布局,
 *  比例直接按容器全宽算。拖动监听挂 window,组件卸载兜底移除
 *  (防拖动中布局坍缩/重构后悬空监听继续 dispatch 过期 path)。 */
function PaneDivider({ dir, onRatio }: { dir: PaneDir; onRatio: (r: number) => void }) {
  const cleanupRef = useRef<(() => void) | null>(null);
  useEffect(() => () => cleanupRef.current?.(), []);
  const start = (e: React.MouseEvent) => {
    if (e.button !== 0) return;
    e.preventDefault();
    const rect = (e.currentTarget.parentElement as HTMLElement).getBoundingClientRect();
    const move = (ev: MouseEvent) => {
      const total = dir === "row" ? rect.width : rect.height;
      const pos = dir === "row" ? ev.clientX - rect.left : ev.clientY - rect.top;
      onRatio(pos / total);
    };
    const up = () => {
      window.removeEventListener("mousemove", move);
      window.removeEventListener("mouseup", up);
      document.body.style.cursor = "";
      document.body.style.userSelect = "";
      cleanupRef.current = null;
    };
    cleanupRef.current = up;
    document.body.style.cursor = dir === "row" ? "col-resize" : "row-resize";
    document.body.style.userSelect = "none"; // 拖动期间禁选中(同侧栏拖宽)
    window.addEventListener("mousemove", move);
    window.addEventListener("mouseup", up);
  };
  return (
    <div
      className={`pane-divider pane-divider--${dir}`}
      onMouseDown={start}
      onDoubleClick={() => onRatio(0.5)}
      role="separator"
      aria-orientation={dir === "row" ? "vertical" : "horizontal"}
      title="拖动调整比例（双击复位）"
    />
  );
}
