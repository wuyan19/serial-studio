import "./mac-binding.css";
import { useId, useEffect, useRef, useState } from "react";
import type { DiscoveryCandidate } from "../types";
import { tauriInvoke } from "../lib";
import { ConfigRow } from "./primitives";

type Lookup = { mac?: string; readAt: number; candidates: DiscoveryCandidate[] };
/** 主动扫描前展示的本机网络范围。hosts=0 且带 skipped 的条目不会扫描。 */
type Scope = { interface: number; address: string; prefix: number; name: string; hosts: number; skipped?: string };
type Scan = { status: "completed" | "cancelled" | "unsupported"; scope: Scope[]; lookup: Lookup };
type Progress = { sent: number; total: number; waitMs: number };
/** 扫描面板：先展示范围等用户确认，进行中显示进度且可取消。 */
type ScanPanel = { phase: "scope"; scope: Scope[]; selected?: number } | { phase: "running"; network: Scope; progress: Progress };

function subnet(s: Scope) {
  const octets = s.address.split(".").map((part, i) =>
    Number(part) & (255 << Math.min(8, Math.max(0, 8 * (i + 1) - s.prefix))));
  return octets.join(".") + "/" + s.prefix;
}

const usable = (c: DiscoveryCandidate) => c.reachable && !c.ambiguous;
const sourceOf = (c: DiscoveryCandidate) => c.source === "arp" ? "ARP 扫描" : "邻居表";
const timeOf = (seconds: number) => new Date(seconds * 1000).toLocaleTimeString();
const stateOf = (c: DiscoveryCandidate) => c.ambiguous ? " · 归属不明" : !c.reachable ? " · 缓存未确认" : "";

export function validMac(mac?: string) {
  if (mac === undefined) return true;
  return /^[\da-f]{2}([:-])[\da-f]{2}(?:\1[\da-f]{2}){4}$/i.test(mac)
    && (parseInt(mac.slice(0, 2), 16) & 1) === 0 && !/^00([:-]00){5}$/.test(mac);
}

const lookupMac = (mac: string) => tauriInvoke<Lookup>("device_neighbor_lookup", { mac });

/** 详情只读。父级以设备及绑定地址为 key，切换目标时丢弃旧查询。 */
export function DetailMac({ host, mac, copyBtn }: {
  host: string; mac?: string;
  copyBtn: (tag: string, text: string, title: string) => React.ReactNode;
}) {
  const [result, setResult] = useState<Lookup | "busy" | { error: string }>();
  if (!mac) return <ConfigRow label="MAC 地址">
    <span className="detail-mac__note">未绑定，可在编辑连接时设置</span>
  </ConfigRow>;
  const query = async () => {
    setResult("busy");
    try { setResult(await lookupMac(mac)); }
    catch (error) { setResult({ error: error instanceof Error ? error.message : String(error) }); }
  };
  return <>
    <ConfigRow label="MAC 地址">
      <span className="detail-row detail-mac">
        <span className="detail-row__value">{mac}</span>
        <span className="detail-mac__actions">
          {copyBtn(mac, mac, "复制 MAC 地址")}
          <button type="button" className="btn btn--ghost" disabled={result === "busy" || !validMac(mac)}
            title="仅读取本机邻居表，不发起扫描" onClick={query}>
            {result === "busy" ? "查询中…" : "查找 IP"}
          </button>
        </span>
      </span>
    </ConfigRow>
    {!validMac(mac) && <p className="dialog__hint">MAC 地址无效，请编辑连接后重试。</p>}
    {result && result !== "busy" && <div className="detail-mac__results" role="status">
      {"error" in result ? <>查询失败：{result.error}</> : <>
        <div className="detail-mac__note">本机邻居表 · {timeOf(result.readAt)} · {result.candidates.length} 条记录</div>
        {!result.candidates.length && <div>未找到匹配的 IP，设备可能仍在线。</div>}
        {result.candidates.map(c => <div className="detail-row" key={c.interface + "/" + c.ip}>
          <span className="detail-row__value">
            <strong>{c.ip}</strong>{c.ip === host && " · 当前配置"}
            <span className="detail-mac__note">接口 {c.interface} · {timeOf(c.observedAt)}{stateOf(c)}</span>
          </span>
          {usable(c) && copyBtn(c.interface + "/" + c.ip, c.ip, "复制 IP")}
        </div>)}
      </>}
    </div>}
  </>;
}

type Connection = { id: string; port: number; ssh: boolean };
type OnlineBinding = { ip: string; mac: string };

export function MacBinding({ host, mac, onChange, onSelect, connection }: {
  connection?: Connection;
  host: string; mac?: string; onChange: (value?: string) => void; onSelect?: (ip: string) => void;
}) {
  const group = useId();
  const [queried, setQueried] = useState(false);
  const [result, setResult] = useState<Lookup>();
  const [message, setMessage] = useState("");
  const [busy, setBusy] = useState(false);
  const [panel, setPanel] = useState<ScanPanel>();
  const request = useRef(0);
  const [bound, setBound] = useState<OnlineBinding>();
  // 远程表单在查询期间可能修改昵称等字段，始终向最新表单提交结果。
  const change = useRef(onChange);
  useEffect(() => { change.current = onChange; }, [onChange]);
  /** 进行中的扫描所属的请求序号。面板关闭、解绑或目标变化时取消它——迟到的结果
   *  不得覆盖当前面板，也不该继续向网段发探测。 */
  const scanning = useRef(0);
  useEffect(() => {
    setQueried(false);
    setResult(undefined);
    setBusy(false);
    setMessage("");
    setPanel(undefined);
    return () => {
      request.current++;
      if (scanning.current) {
        scanning.current = 0;
        void tauriInvoke("device_neighbor_scan_cancel").catch(() => {});
      }
    };
  }, [mac, host, connection?.id, connection?.port, connection?.ssh]);
  useEffect(() => { setBound(undefined); }, [host, connection?.id, connection?.port, connection?.ssh]);
  useEffect(() => { if (bound && bound.mac !== mac) setBound(undefined); }, [mac, bound]);
  const ipv4 = /^(?:\d{1,3}\.){3}\d{1,3}$/.test(host)
    && host.split(".").every(n => Number(n) <= 255 && String(Number(n)) === n);
  const lookup = async (online = false) => {
    const current = ++request.current;
    setBusy(true);
    setQueried(false);
    setResult(undefined);
    setMessage("");
    try {
      if (online && connection) {
        const binding = await tauriInvoke<OnlineBinding>("device_online_binding", { ...connection, host });
        if (current !== request.current) return;
        change.current(binding.mac);
        setBound(binding);
        return;
      }
      const data = await (mac ? lookupMac(mac) : tauriInvoke<Lookup>("device_neighbor_lookup", { peer: host }));
      if (current !== request.current) return;
      if (!mac && data.mac) change.current(data.mac);
      else if (!data.candidates.length) setMessage(mac
        ? "本机没有可用记录，设备可能仍在线。"
        : "未获取到 MAC 地址。请确认设备与本机在同一局域网后重试，或手动填写网卡 MAC 地址。"
          + (connection ? "设备在线时也可点击「绑定当前设备」。" : ""));
      else setResult(data);
    } catch (error) {
      if (current === request.current) setMessage(String(error));
    } finally {
      if (current === request.current) {
        setBusy(false);
        setQueried(!!mac);
      }
    }
  };
  /** 第一步：只读取并展示扫描范围，不发包。 */
  const prepare = async () => {
    const current = ++request.current;
    setBusy(true);
    setMessage("");
    try {
      const scope = await tauriInvoke<Scope[]>("device_scan_scope");
      if (current === request.current) setPanel({ phase: "scope", scope });
    } catch (error) {
      if (current === request.current) setMessage(`读取本机网络范围失败：${String(error)}`);
    } finally {
      if (current === request.current) setBusy(false);
    }
  };
  /** 第二步：用户确认范围后才开始扫描。完成前只展示进度，不展示半截结果。 */
  const start = async () => {
    if (panel?.phase !== "scope" || panel.selected === undefined || scanning.current) return;
    const { scope: preview, selected } = panel;
    const network = preview[selected];
    if (!network?.hosts || network.skipped) return;
    const current = ++request.current;
    setResult(undefined);
    setMessage("");
    setPanel({ phase: "running", network, progress: { sent: 0, total: network.hosts, waitMs: 0 } });
    scanning.current = current;
    try {
      const { Channel } = await import("@tauri-apps/api/core");
      if (current !== request.current) return;
      const onProgress = new Channel<Progress>((progress) => {
        if (current === request.current) {
          setPanel((prev) => prev?.phase === "running" ? { ...prev, progress } : prev);
        }
      });
      const scan = await tauriInvoke<Scan>("device_neighbor_scan", { mac, preview, selected, onProgress });
      if (current !== request.current) return;
      setPanel(undefined);
      if (scan.status === "cancelled") setMessage("已取消，未完成的结果不采用。");
      else if (scan.status === "unsupported") setMessage(`当前网络不支持主动扫描：${unsupported(scan.scope)}`);
      else if (!scan.lookup.candidates.length) setMessage(`${subnet(network)} 未发现匹配地址，设备可能仍在线。`);
      else setResult(scan.lookup);
    } catch (error) {
      if (current === request.current) {
        setPanel(undefined);
        setMessage(`发现失败：${String(error)}`);
      }
    } finally {
      if (scanning.current === current) scanning.current = 0;
    }
  };
  /** 取消立即生效:作废本次扫描,后端稍后回的是"已取消"还是恰好已完成的结果都不采用。 */
  const cancel = () => {
    request.current++;
    scanning.current = 0;
    setPanel(undefined);
    setMessage("已取消，未完成的结果不采用。");
    void tauriInvoke("device_neighbor_scan_cancel").catch(() => {});
  };
  const choice = panel?.phase === "scope" && panel.selected !== undefined ? panel.scope[panel.selected] : undefined;
  const progress = panel?.phase === "running" ? panel.progress : undefined;
  return <>
    <ConfigRow label="网卡 MAC 地址">
      <input className="field" aria-label="MAC 地址" value={mac ?? ""} placeholder="可选，清空即解绑"
        autoComplete="off" spellCheck={false} aria-invalid={!validMac(mac)}
        onChange={e => onChange(e.target.value.trim().toUpperCase().replace(/-/g, ":") || undefined)} />
      <button data-own-enter type="button" className="btn btn--ghost" disabled={busy || !!panel || (mac ? !validMac(mac) : !ipv4)}
        title={mac ? "刷新系统邻居表中的匹配记录" : "根据填写的直连 IPv4 地址查询系统邻居表"}
        onClick={() => void lookup()}>{busy && !panel ? "查询中…" : mac ? "查找 IP" : "获取 MAC"}</button>
    </ConfigRow>
    {connection && !mac && <div className="row">
      <button data-own-enter type="button" className="btn btn--ghost" disabled={busy || !!panel}
        onClick={() => void lookup(true)}>绑定当前设备</button>
      <span className="dialog__hint" style={{ margin: 0 }}>从在线连接获取 MAC，保存后生效</span>
    </div>}
    {bound && mac === bound.mac && <p role="status" className="dialog__hint">
      已从在线对端 {bound.ip} 填入 MAC，保存后生效。
    </p>}
    {!validMac(mac) && <p className="dialog__hint" role="alert">请输入单播 MAC 地址，如 02:00:00:00:00:11。</p>}
    {mac && validMac(mac) && !panel && <p className="dialog__hint">
      {queried ? "查找 IP 仅读取已有记录。选择地址只会修改当前表单。" : "连接失败时只查询已有记录，不会自动扫描。点击「查找 IP」可查看记录或手动扫描。"}
    </p>}
    {message && <p role="status" className="dialog__hint">{message}</p>}
    {panel?.phase === "scope" && <fieldset className="mac-scope">
      <legend>手动 ARP 扫描</legend>
      <p>请选择一个你有权管理的直连网段。确认后会产生局域网流量。</p>
      {!panel.scope.length && <p role="status">没有可用的直连 IPv4 网络</p>}
      {panel.scope.map((s, index) => <label key={index} className="mac-network">
        <input type="radio" name={group} data-own-enter disabled={!!s.skipped || !s.hosts}
          checked={panel.selected === index} onChange={() => setPanel({ ...panel, selected: index })} />
        <span><strong>{s.name}</strong> · {subnet(s)}<small>本机 {s.address}{s.skipped && " · " + s.skipped}</small></span>
        {!!s.hosts && <span>{s.hosts} 个地址</span>}
      </label>)}
      <div className="btn-row">
        <button data-own-enter type="button" className="btn btn--ghost" onClick={() => setPanel(undefined)}>取消</button>
        <button data-own-enter type="button" className="btn btn--primary" disabled={!choice}
          onClick={() => void start()}>{choice ? `扫描所选网段（${choice.hosts} 个地址）` : "扫描所选网段"}</button>
      </div>
    </fieldset>}
    {panel?.phase === "running" && progress && <div role="status" className="mac-running">
      <strong>{panel.network.name} · {subnet(panel.network)}</strong>
      <progress value={progress.sent} max={progress.total} />
      <p className="dialog__hint">{progress.waitMs > 0
        ? `已探测 ${progress.sent}/${progress.total}，等待应答 ${Math.ceil(progress.waitMs / 1000)} 秒…`
        : `扫描中… 已探测 ${progress.sent}/${progress.total}`}</p>
      <div className="btn-row" style={{ marginTop: 8 }}>
        <button type="button" className="btn btn--ghost" onClick={cancel}>取消</button>
      </div>
    </div>}
    {!panel && result && <div role="status">
      <p className="dialog__hint">{result.candidates.some(c => c.source === "arp") ? "发现结果" : "邻居表"} · {timeOf(result.readAt)}</p>
      {result.candidates.map(c => <div className="row" key={c.interface + "/" + c.ip}>
        <span>{c.ip} · 接口 {c.interface}{c.ip === host && " · 当前配置"} · {sourceOf(c)} {timeOf(c.observedAt)}{stateOf(c)}</span>
        {onSelect && c.ip !== host && usable(c) &&
          <button data-own-enter type="button" className="btn btn--ghost" onClick={() => onSelect(c.ip)}>填入地址</button>}
      </div>)}
    </div>}
    {queried && mac && validMac(mac) && !panel && <button data-own-enter type="button" className="btn btn--ghost"
      disabled={busy} onClick={prepare}>手动扫描…</button>}
  </>;
}

/** 把不可扫描的原因拼成一句话；一条都没有时给出通用说明。 */
function unsupported(scope: Scope[]) {
  const reasons = [...new Set(scope.map(s => s.skipped).filter((r): r is string => !!r))];
  return reasons.length ? reasons.join("；") : "没有可用的直连 IPv4 网络";
}
