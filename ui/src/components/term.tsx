/** 终端区：xterm 实例池（TermView，DOM reparent 跨 group 保 scrollback）、
editor group（标签栏 + 终端区 + 拖拽分栏）、终端内搜索条。 */
import { useCallback, useEffect, useLayoutEffect, useRef, useState, type CSSProperties, type ReactNode } from "react";
import { Terminal } from "@xterm/xterm";
import { FitAddon } from "@xterm/addon-fit";
import { SearchAddon } from "@xterm/addon-search";
import type { Group, PaneHalf, ShortcutMap, TermInstance } from "../types";
import type { PortAttempt } from "../store";
import { copyText, displayPortName, readClipboardText } from "../lib";
import { installCursorPreview } from "../cursor-preview";
import { installSelectionCopy } from "../term-selection";
import { getTheme, subscribe, themeDefOf, type Theme } from "../theme";
import { getFontSize, subscribeFont, zoomIn, zoomOut, resetFontSize } from "../term-font";
import { eventToCombo, formatCombo, getBindings, subscribeBindings } from "../shortcuts";
import { IconAlert, IconAppMark, IconChevronDown, IconChevronUp, IconClose, IconPlug } from "../icons";
import { InlineAliasInput, PortLabel } from "./primitives";
import { ContextMenu, type ContextMenuItem } from "./context-menu";
import { TabOverflow } from "./tab-overflow";

// ===== 终端视图 =====

/** 空态提示条的键帽：动作被解绑（combo 空）时不渲染键帽只留文字，避免"—"残影。 */
const HintKbd = ({ combo }: { combo: string }) => (combo ? <kbd>{formatCombo(combo)}</kbd> : null);

// xterm 配色在 theme.ts 注册表里集中定义(canvas 不吃 CSS 变量,只能给纯色);
// 此处仅按当前主题取定义,不再持有本地映射表——新增主题无需改本文件。
const MONO_STACK =
  "'IBM Plex Mono', 'Cascadia Mono', 'JetBrains Mono', Consolas, ui-monospace, monospace";

function termThemeFor(t: Theme, cursorColor?: string) {
  const theme = themeDefOf(t).term;
  return cursorColor ? { ...theme, cursor: cursorColor } : theme;
}

export function TermView({
  port,
  cursorColor,
  visible,
  focused,
  targetContainer,
  onWrite,
  onReady,
  onResize,
  disconnected,
  onReconnect,
  recbar,
  recCtl,
}: {
  port: string;
  cursorColor?: string;
  visible: boolean;
  focused: boolean;
  /** 所属 group 的终端容器：本组件根 div 用 appendChild 挪进去（DOM reparent）。
   *  跨 group 搬 tab 只换此目标、组件不重建、xterm 实例不动 → 保 scrollback。 */
  targetContainer: HTMLElement | null;
  onWrite: (port: string, data: string) => void;
  onReady: (inst: TermInstance | null) => void;
  /** fit 后尺寸上报（SSH PTY window_change；后端对非 SSH 端口静默）。 */
  onResize?: (port: string, cols: number, rows: number) => void;
  /** 该端口是否处于设备断开态(单键 R 重连仅此态触发)。 */
  disconnected?: boolean;
  /** 单键 R 重连回调(TermView 在断开态拦截 R)。 */
  onReconnect?: () => void;
  /** 底部记录条(local 形态才有;undefined = 不渲染)。 */
  recbar?: TermRecBar;
  /** 记录条显隐控制(右键菜单项;undefined = 该形态无记录条,菜单不含此项)。 */
  recCtl?: { visible: boolean; toggle: () => void };
}) {
  // 根 div = reparent 单元(DOM 在 term-pool 与 group 容器间搬移);内层才是 xterm open
  // 容器——根改 flex column 后底部要给记录条留位,xterm 必须住在 flex:1 的内层里。
  const rootRef = useRef<HTMLDivElement>(null);
  const containerRef = useRef<HTMLDivElement>(null);
  const fitRef = useRef<FitAddon | null>(null);
  const termRef = useRef<Terminal | null>(null);
  const cursorPreview = useRef<ReturnType<typeof installCursorPreview> | null>(null);
  /** 右键菜单锚点(null = 关闭)。坐标为 viewport 系,ContextMenu 组件 fixed 定位直接用。 */
  const [ctxMenu, setCtxMenu] = useState<{ x: number; y: number } | null>(null);
  // 断开态 + 重连回调经 ref:customKeyEventHandler 在 [port] effect 内,直接闭包 props 会 stale
  const disconnectedRef = useRef(disconnected ?? false);
  const onReconnectRef = useRef(onReconnect);
  useEffect(() => {
    disconnectedRef.current = disconnected ?? false;
    if (disconnected) cursorPreview.current?.reset();
  }, [disconnected]);
  useEffect(() => { onReconnectRef.current = onReconnect; }, [onReconnect]);
  // onResize 同理:fit 触发点分散(挂载/字体就绪/RO),ref 防闭包 stale
  const onResizeRef = useRef(onResize);
  useEffect(() => { onResizeRef.current = onResize; }, [onResize]);
  // fit + 尺寸上报(PTY window_change;SSH 通道消费)。所有 fit 触发点统一走此
  // (挂载/字体/字号/聚焦/RO)——尺寸不变时后端幂等,多报无害,漏报才错位。
  const fitAndReport = useCallback(() => {
    fitRef.current?.fit();
    const t = termRef.current;
    if (t) onResizeRef.current?.(port, t.cols, t.rows);
  }, [port]);

  // DOM reparent：把本根 div 挪到所属 group 的终端容器。targetContainer 变（跨 group 搬）→ 重挪。
  // 用 useLayoutEffect：在 paint 前挪，避免 term-pool 闪现；xterm 实例不重建，canvas 跟随根 div 移动。
  useLayoutEffect(() => {
    const el = rootRef.current;
    if (el && targetContainer && el.parentNode !== targetContainer) {
      targetContainer.appendChild(el);
    }
    return () => {
      // 卸载（或换 target 重 reparent）前把根 div 移回 term-pool：React 按 fiber 记忆的位置
      // (term-pool) removeChild，若此时 DOM 在 group 容器里会找不到节点 → 崩溃白屏。先归位再删。
      const el2 = rootRef.current;
      const pool = document.querySelector(".term-pool");
      if (el2 && pool && el2.parentNode !== pool) pool.appendChild(el2);
    };
  }, [targetContainer]);

  useEffect(() => {
    const container = containerRef.current;
    if (!container) return;
    const term = new Terminal({
      fontFamily: MONO_STACK,
      fontSize: getFontSize(),
      lineHeight: 1.3,
      cursorBlink: true,
      cursorStyle: "bar",
      theme: termThemeFor(getTheme(), cursorColor),
      allowProposedApi: true,
      scrollback: 10000,
      // 保持关闭：xterm 默认会因任意 keydown(含单独按 Ctrl)把滚动位置打回最新，属误触。
      // "输入回底"改由 onData 显式触发(见下方 onData)，只在真正产生待发送数据时滚底。
      scrollOnUserInput: false,
      minimumContrastRatio: 4.5, // WCAG AA：兜底所有 ANSI 着色文本对比度（提纯前景之外的第二道闸）
      rightClickSelectsWord: true, // PuTTY 式右键选词（选中即复制配合，双通道取词）
    });
    const fit = new FitAddon();
    const search = new SearchAddon();
    term.loadAddon(fit);
    term.loadAddon(search);
    term.open(container);
    // 字体缩放：combo 实时读注册表（改键即时生效，免重建终端）。
    // terminal 作用域，不经全局 listener / 菜单；不匹配一律放行给 xterm 作串口输入。
    term.attachCustomKeyEventHandler((e) => {
      if (e.type !== "keydown") return true;
      const combo = eventToCombo(e);
      if (!combo) return true;
      const m = getBindings();
      if (combo === m["zoom.in"].combo) {
        e.preventDefault();
        zoomIn();
        return false;
      }
      if (combo === m["zoom.out"].combo) {
        e.preventDefault();
        zoomOut();
        return false;
      }
      if (combo === m["zoom.reset"].combo) {
        e.preventDefault();
        resetFontSize();
        return false;
      }
      // 单键 R 重连:仅断开态触发(connected 态 R 是普通串口输入,放行)
      if (disconnectedRef.current && combo === m["port.reconnect"].combo) {
        e.preventDefault();
        onReconnectRef.current?.();
        return false;
      }
      return true;
    });
    fitRef.current = fit;
    termRef.current = term;
    onReady({ term, fit, search });
    const stopSelectionCopy = installSelectionCopy(term, container);
    const preview = installCursorPreview(term);
    cursorPreview.current = preview;
    const disposable = term.onData((data) => {
      if (disconnectedRef.current) return;
      // 任何输入(字符/回车/退格/控制序列)都回到底部：onData 只在真正产生待发送数据时触发，
      // 单独修饰键不会到这里，故在此滚底不会重现 scrollOnUserInput=true 的"按 Ctrl 误跳"。
      // 滚到底后设备回显到达会自然跟随。
      if (term.buffer.active.viewportY !== term.buffer.active.baseY) term.scrollToBottom();
      onWrite(port, data);
      preview.input(data);
    });
    if (focused) term.focus();
    const timer = requestAnimationFrame(() => {
      if (container.isConnected && container.clientWidth > 0) fitAndReport();
    });
    // Web 字体(Plex Mono)晚于终端就位时,字符格尺寸随重测改变而容器尺寸不变——
    // RO 不触发、xterm 也不自动 refit,终端会以旧格尺寸的高度溢出容器(曾盖住底部通道条)。
    // 字体批次就位后补一次 fit;alive 防卸载后迟到回调。
    let alive = true;
    const refit = () => {
      if (!alive) return;
      try {
        fitAndReport();
      } catch {
        /* 容器未可见 */
      }
    };
    document.fonts?.addEventListener("loadingdone", refit);
    document.fonts?.ready.then(refit);
    return () => {
      alive = false;
      document.fonts?.removeEventListener("loadingdone", refit);
      cancelAnimationFrame(timer);
      cursorPreview.current = null;
      preview.dispose();
      disposable.dispose();
      stopSelectionCopy();
      term.dispose();
      fitRef.current = null;
      termRef.current = null;
      onReady(null);
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [port]);

  // 主题切换 → 同步 xterm canvas 配色（canvas 不吃 CSS 变量）
  useEffect(() => {
    const apply = (theme: Theme) => {
      if (termRef.current) termRef.current.options.theme = termThemeFor(theme, cursorColor);
    };
    apply(getTheme());
    return subscribe(apply);
  }, [cursorColor, port]);

  // 字号变化（Ctrl + +/-/0）→ 应用到本终端并 fit() 重排列数
  useEffect(() => {
    return subscribeFont((n) => {
      const term = termRef.current;
      if (!term) return;
      term.options.fontSize = n;
      try {
        fitAndReport();
      } catch {
        /* ignore */
      }
    });
  }, [fitAndReport]);

  // 聚焦本终端（聚焦 group 的活动 tab）：fit 重排列 + 抢焦点
  useEffect(() => {
    if (focused && fitRef.current) {
      const timer = setTimeout(() => {
        try {
          fitAndReport();
          termRef.current?.focus();
        } catch {
          /* ignore */
        }
      }, 0);
      return () => clearTimeout(timer);
    }
  }, [focused, fitAndReport]);

  // 右键菜单项:复制(选中时)/粘贴/记录条显隐。xterm 的选词监听在 .xterm 元素上
  // 先触发,这里只接管"弹什么菜单"(preventDefault 掉 WebView 默认菜单)。
  const openCtxMenu = (e: React.MouseEvent) => {
    e.preventDefault();
    setCtxMenu({ x: e.clientX, y: e.clientY });
  };
  const buildCtxItems = (): ContextMenuItem[] => {
    const sel = termRef.current?.getSelection() ?? "";
    const items: ContextMenuItem[] = [
      { label: "复制", disabled: !sel, onSelect: () => void copyText(sel) },
      {
        label: "粘贴",
        disabled: disconnected,
        onSelect: () => {
          void readClipboardText().then((text) => {
            if (!text || disconnectedRef.current) return;
            // 粘贴等价键盘输入但不经 onData(Ctrl+V 原生粘贴才走 onData)，回底需单独补
            termRef.current?.scrollToBottom();
            onWrite(port, text);
          });
        },
      },
    ];
    if (recCtl) {
      items.push({ sep: true }, { label: recCtl.visible ? "隐藏 记录条" : "显示 记录条", onSelect: recCtl.toggle });
    }
    return items;
  };

  // 容器尺寸变化（窗口缩放、分栏拖动、兄弟 group 坍缩）→ 重排可见终端。
  // 替代原「仅 active 挂 window resize」：分栏下多个终端同时可见，window resize 抓不到分栏尺寸变化。
  useEffect(() => {
    const el = containerRef.current;
    if (!el) return;
    const ro = new ResizeObserver(() => {
      if (!visible) return; // display:none 时尺寸为 0，fit 会算错/抛
      try {
        fitAndReport();
      } catch {
        /* ignore */
      }
    });
    ro.observe(el);
    return () => ro.disconnect();
  }, [visible, fitAndReport]);

  return (
    <div
      ref={rootRef}
      className="termview-root"
      onContextMenu={openCtxMenu}
      style={{
        position: "absolute",
        inset: 0,
        display: visible ? "flex" : "none",
        flexDirection: "column",
      }}
    >
      {/* xterm open 容器:占满根内剩余空间(记录条占底部);fit() 量测的是此层尺寸 */}
      <div ref={containerRef} className="termview-term" style={{ flex: "1 1 auto", minHeight: 0 }} />
      {recbar && <RecBar bar={recbar} />}
      {ctxMenu && (
        <ContextMenu
          x={ctxMenu.x}
          y={ctxMenu.y}
          items={buildCtxItems()}
          onClose={(reason) => {
            setCtxMenu(null);
            // Escape 关闭时把焦点还给终端(点菜单项不抢焦,无需善后;点外则尊重用户去向)
            if (reason === "escape") termRef.current?.focus();
          }}
        />
      )}
    </div>
  );
}


// ===== 终端记录落盘条 =====

/** 记录条渲染模型 + 动作(App 组装;local 形态才有)。 */
export interface TermRecBar {
  state: "idle" | "recording" | "paused" | "error";
  /** 已选文件完整路径(idle 为空串,输入框只读展示)。 */
  path: string;
  /** 默认建议文件名(idle 态 placeholder)。 */
  defaultName: string;
  error?: string;
  /** 打开原生保存对话框选位置(选中即开始记录)。 */
  onSelect: () => void;
  /** 记录中 → 暂停;暂停/错误 → 继续(同一文件追加)。 */
  onToggle: () => void;
}

const RECBAR_STATE_LABEL: Record<TermRecBar["state"], string> = {
  idle: "未在记录",
  recording: "记录中",
  paused: "已暂停",
  error: "记录出错",
};

function RecBar({ bar }: { bar: TermRecBar }) {
  const active = bar.state !== "idle";
  return (
    <div className="recbar" data-state={bar.state}>
      <span
        className="recbar__dot"
        title={bar.error ?? RECBAR_STATE_LABEL[bar.state]}
        aria-label={RECBAR_STATE_LABEL[bar.state]}
      />
      <input
        className="recbar__input"
        value={active ? bar.path : ""}
        placeholder={bar.defaultName}
        readOnly
        title={bar.error ?? (active ? bar.path : `建议文件名:${bar.defaultName}`)}
        spellCheck={false}
        aria-label="记录文件路径"
      />
      {bar.state === "error" && <span className="recbar__err">{bar.error}</span>}
      <button
        className="recbar__btn"
        onClick={bar.onSelect}
        title={
          active
            ? "更换记录文件(当前文件收尾保存)"
            : "选择记录文件位置,开始实时写入收到的数据"
        }
      >
        {active ? "更改…" : "开始记录…"}
      </button>
      {active && bar.state !== "error" && (
        <button
          className="recbar__btn recbar__btn--toggle"
          onClick={bar.onToggle}
          title={bar.state === "recording" ? "暂停记录(数据不再写入)" : "继续记录(追加到当前文件)"}
        >
          {bar.state === "recording" ? "⏸ 暂停" : "▶ 继续"}
        </button>
      )}
    </div>
  );
}


// ===== editor group（一个「标签栏 + 终端区」分栏格子） =====

/** 计算拖拽落点相对容器的四半区（扩宏 DnD rect 中点到二维：|dx|/w vs |dy|/h 判主方向）。 */
function dropHalfOf(clientX: number, clientY: number, el: HTMLElement): PaneHalf {
  const r = el.getBoundingClientRect();
  const dx = (clientX - r.left) - r.width / 2;
  const dy = (clientY - r.top) - r.height / 2;
  return Math.abs(dx) / r.width > Math.abs(dy) / r.height
    ? (dx > 0 ? "right" : "left")
    : (dy > 0 ? "down" : "up");
}

/** 一个分栏格子：自己的标签栏 + 终端区（模型 = VS Code 的 editor group）。
 *  受控视图——端口数据与生命周期在 App，本组件不持有。
 *  TermView 由 App 经 DOM reparent 挪入终端容器（不在此直渲染），跨 group 搬 tab 不重建、保 scrollback。
 *  终端区拖拽用原生事件（reparent 后合成事件不冒泡到此容器）。 */
export function GroupView({
  group,
  focused,
  aliasEditTab,
  aliasOf,
  tabColorOf,
  sourceLabelOf,
  disconnectedOf,
  portAttempts,
  onReconnectTab,
  onSwitchTab,
  onCloseTab,
  onRenameTab,
  onTabContextMenu,
  onCommitAlias,
  onCancelAlias,
  onFocusGroup,
  onWrite,
  onReady,
  searchOpen,
  searchFocusRequest,
  activeTerm,
  onCloseSearch,
  onDragOverHalf,
  onDragLeave,
  onDropHalf,
  onDropOnTabs,
  dropHint,
  termContainerRef,
  fileTools,
  filePanel,
}: {
  group: Group;
  focused: boolean;
  aliasEditTab: { port: string } | null;
  aliasOf: (port: string) => string | undefined;
  tabColorOf?: (port: string) => string | undefined;
  /** Tab 来源标识（多设备时非本地端口后缀设备昵称/地址）；undefined = 不显示。 */
  sourceLabelOf?: (port: string) => string | undefined;
  /** 该端口是否处于"设备断开"态(灰显 + 显示重连按钮)。 */
  disconnectedOf?: (port: string) => boolean;
  portAttempts?: ReadonlyMap<string, PortAttempt>;
  /** 重连断开的 tab。 */
  onReconnectTab?: (port: string) => void;
  onSwitchTab: (port: string) => void;
  onCloseTab: (port: string) => void;
  onRenameTab: (port: string) => void;
  onTabContextMenu: (port: string, position: { x: number; y: number }) => void;
  onCommitAlias: (port: string, alias: string) => void;
  onCancelAlias: () => void;
  onFocusGroup: () => void;
  onWrite: (port: string, data: string) => void;
  onReady: (port: string, inst: TermInstance | null) => void;
  searchOpen: boolean;
  searchFocusRequest?: number;
  activeTerm: TermInstance | undefined;
  onCloseSearch: () => void;
  /** 拖拽悬停在 group 终端区：上报 groupId + 半区（高亮）。 */
  onDragOverHalf: (groupId: string, half: PaneHalf) => void;
  /** 拖拽离开 / 结束：清高亮。 */
  onDragLeave: () => void;
  /** 拖拽落到 group 终端区半区：创建新 group 并分裂。 */
  onDropHalf: (port: string, srcGroupId: string, dstGroupId: string, half: PaneHalf) => void;
  /** 当前拖拽高亮提示（{overGroupId, overHalf} | null）。 */
  dropHint: { overGroupId: string; overHalf: PaneHalf } | null;
  /** Insert at a gap in the destination's original tab order, before removing the source. */
  onDropOnTabs: (port: string, srcGroupId: string, dstGroupId: string, index?: number) => void;
  /** 终端容器 DOM 就绪/卸载上报（App 把 TermView 经 DOM reparent 挪入，跨 group 搬 tab 保 scrollback）。 */
  termContainerRef: (el: HTMLDivElement | null) => void;
  fileTools?: ReactNode;
  filePanel?: ReactNode;
}) {
  const attempt = portAttempts?.get(group.activePort);
  const connectionStatus = attempt?.status ?? (group.activePort && disconnectedOf?.(group.activePort) ? "disconnected" : undefined);
  const connectionSource = connectionStatus && sourceLabelOf?.(group.activePort);
  const connectionTitle = connectionStatus === "opening" ? "正在连接…" : connectionStatus === "failed" ? "连接失败" : "连接已断开";
  const termRef = useRef<HTMLDivElement>(null);
  const tabsRef = useRef<HTMLDivElement>(null);
  const [tabDropIndex, setTabDropIndex] = useState<number | null>(null);
  useEffect(() => {
    const clearTabDrop = () => setTabDropIndex(null);
    window.addEventListener("dragend", clearTabDrop);
    window.addEventListener("drop", clearTabDrop);
    return () => {
      window.removeEventListener("dragend", clearTabDrop);
      window.removeEventListener("drop", clearTabDrop);
    };
  }, []);
  const insertionIndex = (clientX: number) => {
    const tabs = Array.from(tabsRef.current?.querySelectorAll<HTMLElement>(".tab") ?? []);
    const index = tabs.findIndex(tab => {
      const rect = tab.getBoundingClientRect();
      return clientX < rect.left + rect.width / 2;
    });
    return index === -1 ? tabs.length : index;
  };
  // 标签溢出时,激活 tab 可能滚出可视区(侧栏切换/新开端口),把它滚回来。
  // 手动算 scrollLeft 而非 scrollIntoView(inline):后者会连带滚动外层可滚祖先。
  useLayoutEffect(() => {
    const el = tabsRef.current;
    const tab = el?.querySelector<HTMLElement>(".tab[data-active='true']");
    if (!el || !tab) return;
    const t = tab.getBoundingClientRect();
    const b = el.getBoundingClientRect();
    if (t.left < b.left) el.scrollLeft += t.left - b.left;
    else if (t.right > b.right) el.scrollLeft += t.right - b.right;
  }, [group.activePort]);
  // 空状态快捷键提示用:跟随改键(只在有空 tab 的格子短暂存在,订阅成本可忽略)
  const [bindings, setBindings] = useState<ShortcutMap>(() => getBindings());
  useEffect(() => subscribeBindings(setBindings), []);
  // 拖拽回调走 ref：listener 只挂一次（[group.id]），避 prop 每渲染变化导致 stale
  const dndRef = useRef({ onDragOverHalf, onDragLeave, onDropHalf, onFocusGroup });
  dndRef.current = { onDragOverHalf, onDragLeave, onDropHalf, onFocusGroup };
  useLayoutEffect(() => {
    const el = termRef.current;
    if (!el) return;
    termContainerRef(el); // 容器就绪上报（卸载清），App 据此 reparent TermView
    // 点终端区聚焦本 group：reparent 后 TermView 的合成 mousedown 不冒泡到此（同 DnD），用原生监听
    const onDown = () => dndRef.current.onFocusGroup();
    el.addEventListener("mousedown", onDown);
    // 原生 DnD：reparent 后 TermView DOM 在此容器，但合成事件不冒泡到此（React 树父是 App/池），必须原生监听
    const onOver = (ev: DragEvent) => {
      ev.preventDefault();
      if (ev.dataTransfer) ev.dataTransfer.dropEffect = "move";
      dndRef.current.onDragOverHalf(group.id, dropHalfOf(ev.clientX, ev.clientY, el));
    };
    const onLeave = () => dndRef.current.onDragLeave();
    const onDropEv = (ev: DragEvent) => {
      ev.preventDefault();
      const raw = ev.dataTransfer?.getData("text/x-port") ?? "";
      if (raw) {
        try {
          const { port, src } = JSON.parse(raw) as { port: string; src: string };
          dndRef.current.onDropHalf(port, src, group.id, dropHalfOf(ev.clientX, ev.clientY, el));
        } catch {
          /* ignore */
        }
      }
      dndRef.current.onDragLeave();
    };
    el.addEventListener("dragover", onOver);
    el.addEventListener("dragleave", onLeave);
    el.addEventListener("drop", onDropEv);
    return () => {
      termContainerRef(null);
      // 卸载前把 reparent 进来的 TermView 根 div 移回 term-pool：否则本容器删除会带走它们，
      // React 随后卸载 TermView 时 DOM 已不在预期父节点 → 崩溃白屏
      const pool = document.querySelector(".term-pool");
      if (pool) el.querySelectorAll<HTMLElement>(".termview-root").forEach((t) => pool.appendChild(t));
      el.removeEventListener("mousedown", onDown);
      el.removeEventListener("dragover", onOver);
      el.removeEventListener("dragleave", onLeave);
      el.removeEventListener("drop", onDropEv);
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [group.id]);
  return (
    <div className="group" data-focused={focused} onMouseDownCapture={onFocusGroup}>
      <div className="group__tab-row" data-empty={group.ports.length === 0 ? "true" : undefined}>
        <TabOverflow scrollRef={tabsRef}>
        <div
          ref={tabsRef}
          className="group__tabs tab-bar"
          onWheel={(e) => {
            // 竖向滚轮转横向滚动:标签栏只有横向溢出,Chromium 默认不做这个映射(Shift+滚轮才行,用户难发现)
            if (Math.abs(e.deltaY) > Math.abs(e.deltaX)) e.currentTarget.scrollLeft += e.deltaY;
          }}
          onDragOver={(e) => {
            if (e.dataTransfer.types.includes("text/x-port")) {
              e.preventDefault();
              e.dataTransfer.dropEffect = "move";
              setTabDropIndex(insertionIndex(e.clientX));
              onDragLeave();
            }
          }}
          onDragLeave={(e) => {
            if (!(e.relatedTarget instanceof Node) || !e.currentTarget.contains(e.relatedTarget)) setTabDropIndex(null);
          }}
          onDrop={(e) => {
            e.preventDefault();
            setTabDropIndex(null);
            onDragLeave();
            const raw = e.dataTransfer.getData("text/x-port");
            if (raw) {
              try {
                const { port, src } = JSON.parse(raw) as { port: string; src: string };
                if (typeof port === "string" && typeof src === "string") onDropOnTabs(port, src, group.id, insertionIndex(e.clientX));
              } catch {
                /* ignore */
              }
            }
          }}
        >
          {group.ports.map((port, index) => {
            const isActive = port === group.activePort;
            const editingThis = aliasEditTab?.port === port;
            const portName = displayPortName(port); // 多级复合键也只显示串口名(设备归属由 source 标签表达)
            const src = sourceLabelOf?.(port);
            const disconnected = disconnectedOf?.(port) ?? false;
            const status = portAttempts?.get(port)?.status;
            const tabColor = tabColorOf?.(port);
            return (
              <div
                key={port}
                className="tab"
                style={tabColor ? { "--tab-accent": tabColor } as CSSProperties : undefined}
                data-active={isActive}
                data-disconnected={disconnected ? "true" : undefined}
                data-connection={status}
                data-editing={editingThis ? "true" : undefined}
                data-drop-before={tabDropIndex === index ? "true" : undefined}
                data-drop-after={tabDropIndex === group.ports.length && index === group.ports.length - 1 ? "true" : undefined}
                draggable={!editingThis}
                onDragStart={(e) => {
                  e.dataTransfer.effectAllowed = "move";
                  e.dataTransfer.setData("text/x-port", JSON.stringify({ port, src: group.id }));
                  e.dataTransfer.setData("text/plain", port); // 部分 webview 需 text/plain 才进 drop
                }}
                onDragEnd={() => { setTabDropIndex(null); onDragLeave(); }}
                onClick={() => {
                  if (!editingThis) onSwitchTab(port);
                }}
                onDoubleClick={() => { if (!status) onRenameTab(port); }}
                onContextMenu={(e) => {
                  if (editingThis) return;
                  e.preventDefault();
                  if (status) return;
                  onSwitchTab(port);
                  onTabContextMenu(port, { x: e.clientX, y: e.clientY });
                }}
                title={status === "opening" ? "正在连接…" : status === "failed" ? "连接失败" : disconnected ? "连接已断开" : `切换 ${portName}${src ? " · " + src : ""}（双击改名）`}
              >
                <span className="tab__dot" />
                <span className="tab__name">
                  {editingThis ? (
                    <InlineAliasInput
                      initial={aliasOf(port) ?? ""}
                      placeholder={`为 ${portName} 设置别名`}
                      onCommit={(alias) => onCommitAlias(port, alias)}
                      onCancel={onCancelAlias}
                    />
                  ) : (
                    <>
                      <PortLabel name={portName} alias={aliasOf(port)} />
                      {src && <span className="tab__src">{src}</span>}
                    </>
                  )}
                </span>
                <span
                  className="tab__btn tab__btn--close"
                  onClick={(e) => {
                    e.stopPropagation();
                    onCloseTab(port);
                  }}
                  title={`关闭 ${portName}`}
                >
                  <IconClose />
                </span>
                {disconnected && !status && (
                  <span
                    className="tab__btn tab__btn--reconnect"
                    onClick={(e) => {
                      e.stopPropagation();
                      onReconnectTab?.(port);
                    }}
                    title={`重连 ${portName}${bindings["port.reconnect"].combo ? ` (${formatCombo(bindings["port.reconnect"].combo)})` : ""}`}
                  >
                    <IconPlug />
                  </span>
                )}
              </div>
            );
          })}
        </div>
        </TabOverflow>
        {fileTools}
      </div>
      <div className="group__body">
        <div ref={termRef} className="group__term term-area">
          {/* TermView 由 App 经 DOM reparent(appendChild)挪入此容器（不在本组件渲染），
              跨 group 搬 tab 不重建、保 scrollback。拖拽用原生事件（见 useLayoutEffect）。 */}
          {group.ports.length === 0 && (
            <div className="term-empty">
              <IconAppMark className="term-empty__icon" />
              {/* 快捷键提示:用当前实际绑定(改键后跟随)。用 <kbd> 元素吃 .term-empty kbd
                  现成样式——span.kbd 会撞上改键对话框 .kbd 基类的 min-width:96px 被撑爆。
                  动作被解绑(combo 空)时不渲染键帽,只留文字——不显示"—"残影 */}
              <div className="term-empty__hint">
                <span className="term-empty__row"><span>打开连接</span><HintKbd combo={bindings["port.palette"].combo} /></span>
                <span className="term-empty__row"><span>执行宏</span><HintKbd combo={bindings["macro.palette"].combo} /></span>
                <span className="term-empty__row"><span>执行脚本</span><HintKbd combo={bindings["script.palette"].combo} /></span>
              </div>
            </div>
          )}
          {connectionStatus && (
            <div className="term-connection" data-state={connectionStatus}>
              <div className="term-connection__card">
                <div role={connectionStatus === "opening" ? "status" : "alert"}>
                  <div className="term-connection__title">
                    {connectionStatus === "opening" ? <span className="term-connection__spinner" aria-hidden="true" /> : <IconAlert />}
                    {connectionTitle}
                  </div>
                  <p className="term-connection__target">
                    <PortLabel name={displayPortName(group.activePort)} alias={aliasOf(group.activePort)} />
                    {connectionSource && <> · {connectionSource}</>}
                  </p>
                  {attempt?.status === "failed" && <p className="term-connection__error">{attempt.message}</p>}
                </div>
                {connectionStatus !== "opening" && (
                  <button className="btn" aria-keyshortcuts="Enter" onClick={() => onReconnectTab?.(group.activePort)}>重试连接</button>
                )}
              </div>
            </div>
          )}
          {focused && searchOpen && activeTerm?.search && (
            <SearchBar searchAddon={activeTerm.search} term={activeTerm.term} focusRequest={searchFocusRequest} onClose={onCloseSearch} />
          )}
          {/* 拖拽落点四半区高亮 */}
          {dropHint?.overGroupId === group.id && <div className="group__dropzone" data-half={dropHint.overHalf} />}
        </div>
        {filePanel}
      </div>
    </div>
  );
}


// ===== 终端内搜索（Ctrl+F） =====

/** 搜索高亮配色(xterm 要求纯 #RRGGBB)——同样收编进 theme.ts 注册表,按主题取定义。 */
function searchDecorations(t: Theme) {
  return themeDefOf(t).search;
}

export function SearchBar({
  searchAddon,
  term,
  focusRequest,
  onClose,
}: {
  searchAddon: SearchAddon;
  term: Terminal;
  focusRequest?: number;
  onClose: () => void;
}) {
  const [query, setQuery] = useState("");
  const [caseSensitive, setCaseSensitive] = useState(false);
  const [regex, setRegex] = useState(false);
  const [wholeWord, setWholeWord] = useState(false);
  const [index, setIndex] = useState(0);
  const [count, setCount] = useState(0);
  const [error, setError] = useState(false);
  const inputRef = useRef<HTMLInputElement>(null);

  const doSearch = useCallback(
    (dir: "next" | "prev", incremental = false) => {
      if (!query) {
        searchAddon.clearDecorations();
        setIndex(0);
        setCount(0);
        setError(false);
        return;
      }
      const opts = {
        regex,
        caseSensitive,
        wholeWord,
        incremental,
        decorations: searchDecorations(getTheme()),
      };
      try {
        if (dir === "next") {
          // 无既有命中时，把选区种子播到当前视口顶部：addon 的 findNext 默认从 row 0
          // （scrollback 最开头）起搜，这里让它从"当前可见窗口"起搜，符合直觉。
          // 该 select 在同一次同步调用内被 addon 读到后立即 clearSelection 清掉，不会闪现。
          if (!term.getSelectionPosition()) {
            term.select(0, term.buffer.active.viewportY, 1);
          }
          searchAddon.findNext(query, opts);
        } else {
          searchAddon.findPrevious(query, opts);
        }
        setError(false);
      } catch {
        setError(true); // 多半是非法正则
      }
    },
    [query, regex, caseSensitive, wholeWord, searchAddon, term]
  );

  // 输入/选项变化 → 重新搜索（增量）
  useEffect(() => {
    doSearch("next", true);
  }, [doSearch]);

  // 主题切换 → 重绘高亮（配色随主题）
  useEffect(() => subscribe(() => doSearch("next", true)), [doSearch]);

  // 命中计数
  useEffect(() => {
    const d = searchAddon.onDidChangeResults((e) => {
      setIndex(e.resultIndex);
      setCount(e.resultCount);
    });
    return () => d.dispose();
  }, [searchAddon]);

  // Repeated search commands refocus the existing input without losing its query.
  useEffect(() => {
    inputRef.current?.focus();
    inputRef.current?.select();
  }, [focusRequest, term]);

  // 关闭/卸载时清掉高亮与选区，恢复终端原状
  useEffect(() => {
    return () => {
      try {
        searchAddon.clearDecorations();
      } catch {
        /* addon 可能正随终端一起销毁 */
      }
    };
  }, [searchAddon]);

  const next = () => {
    doSearch("next");
    inputRef.current?.focus();
  };
  const prev = () => {
    doSearch("prev");
    inputRef.current?.focus();
  };

  const countText = !query ? "" : count === 0 ? "无匹配" : index < 0 ? `${count}+` : `${index + 1} / ${count}`;

  return (
    <div className="searchbar">
      <button className="searchbar__toggle" data-on={caseSensitive} onClick={() => setCaseSensitive((v) => !v)} title="区分大小写" aria-label="区分大小写" aria-pressed={caseSensitive}>
        Aa
      </button>
      <button className="searchbar__toggle" data-on={regex} onClick={() => setRegex((v) => !v)} title="正则表达式" aria-label="正则表达式" aria-pressed={regex}>
        .*
      </button>
      <button className="searchbar__toggle" data-on={wholeWord} onClick={() => setWholeWord((v) => !v)} title="整词" aria-label="整词匹配" aria-pressed={wholeWord}>
        W
      </button>
      <input
        ref={inputRef}
        className={`searchbar__input${error ? " searchbar__input--err" : ""}`}
        value={query}
        onChange={(e) => setQuery(e.target.value)}
        autoCapitalize="off"
        onKeyDown={(e) => {
          if (e.key === "Enter") {
            e.preventDefault();
            if (e.shiftKey) prev();
            else next();
          } else if (e.key === "Escape") {
            e.preventDefault();
            onClose();
          }
        }}
        placeholder="搜索终端…"
        spellCheck={false}
      />
      <span className="searchbar__count">{countText}</span>
      <button className="searchbar__btn" onClick={prev} title="上一个 (Shift+Enter)" aria-label="上一个匹配">
        <IconChevronUp />
      </button>
      <button className="searchbar__btn" onClick={next} title="下一个 (Enter)" aria-label="下一个匹配">
        <IconChevronDown />
      </button>
      <button className="searchbar__btn searchbar__close" onClick={onClose} title="关闭 (Esc)" aria-label="关闭搜索">
        <IconClose />
      </button>
    </div>
  );
}

