import { needsCode, serviceState, sshState, type ConnectionState } from "../connection-state";
import { useRef, useState } from "react";
import { IconClose, IconCopy, IconUnlink, IconEdit, IconGlobe, IconLink, IconTrash, IconPlus, IconSsh, IconWinMax, IconWinRestore } from "../icons";
import { confirmDevice, primary, pending, registered, associate, inventory, withoutMember, type ConnectionKey, type DeviceConnection, type DeviceLink, type ManagedDevice, type UpdateLinks } from "../device-links";
import type { RemoteDevice, SshHost, SshTestState } from "../types";
import type { Purpose } from "./credentials";
import { RemoteDialog, SshHostForm, sshAuthLabel } from "./dialogs";
import { useDialogA11y, useDialogKeys } from "./primitives";
import "./settings-page.css";
import "./device-manager.css";

/** `host`：打开编辑器时带入的建议地址（换址提示的「编辑连接地址」），由用户保存后才生效。 */
export type ManagerTarget = { key?: ConnectionKey; action?: "edit" | "duplicate"; host?: string };
interface Props {
  target: ManagerTarget;
  hosts: SshHost[];
  remotes: RemoteDevice[];
  links: DeviceLink[];
  problem: string;
  update: UpdateLinks;
  online: Record<string, boolean | undefined>;
  sshConnection?: (id: string) => ConnectionState;
  serviceConnection?: (dev: RemoteDevice) => ConnectionState;
  testOf: (id: string) => SshTestState | undefined;
  saveSsh: (host: SshHost, isNew: boolean) => Promise<void>;
  saveService: (dev: RemoteDevice, isNew: boolean) => Promise<void>;
  onTest: (host: SshHost) => void;
  onOpen: (id: string) => void;
  onDelete: (host: SshHost) => void;
  onRemove: (dev: RemoteDevice) => void;
  onReconnect: (dev: RemoteDevice) => void;
  onDisconnect: (dev: RemoteDevice) => void;
  onVerify: (dev: RemoteDevice) => void;
  onClose: () => void;
}

type Editor =
  | { mode: "new" }
  | { mode: "ssh"; initial?: SshHost; duplicate?: boolean; parent?: ManagedDevice; host?: string }
  | { mode: "service"; initial?: RemoteDevice; parent?: ManagedDevice; host?: string }
  | { mode: "link" | "rename" | "review"; kind?: DeviceConnection["kind"]; parent: ManagedDevice };

function edit(c: DeviceConnection, duplicate = false, host?: string): Editor {
  return c.kind === "ssh"
    ? { mode: "ssh", initial: c.source, duplicate, host }
    : { mode: "service", initial: c.source, host };
}

function matches(device: ManagedDevice, text: string) {
  return [device.name, primary(device), ...device.link?.alternateHosts ?? [], ...device.connections.flatMap(c => [c.name, c.address,
    c.kind === "service" ? "远程服务 Serial Studio" : "SSH " + (c.source.auth.type === "config" ? c.source.auth.alias : "")])]
    .some(value => value.toLowerCase().includes(text.trim().toLowerCase()));
}

function summary(d: ManagedDevice) {
  const ssh = d.connections.filter(c => c.kind === "ssh").length;
  const services = d.connections.length - ssh;
  return [ssh && (ssh > 1 ? ssh + " 条 SSH" : "SSH"), services && (services > 1 ? services + " 个服务" : "远程服务")].filter(Boolean).join(" · ");
}

function ServiceEditor({ defaultHost, suggestedHost, initial, remotes, onSave, back }: {
  defaultHost?: string; suggestedHost?: string; initial?: RemoteDevice; remotes: RemoteDevice[];
  onSave: (r: RemoteDevice) => void; back: () => void;
}) {
  // 建议地址盖过原地址(来自换址提示),其余字段沿用原配置;保存前不产生任何影响
  const [input, setInput] = useState({
    host: defaultHost ?? "", port: 18700, ...initial,
    ...(suggestedHost ? { host: suggestedHost } : {}), nickname: initial?.nickname ?? "",
  });
  return <RemoteDialog embedded editing={!!initial} original={initial} allowSecure input={input} onChange={setInput}
    existing={remotes.filter(r => r.id !== initial?.id).map(r => r.host + ":" + r.port)}
    onCancel={back} onConfirm={() => onSave({ ...input, id: initial?.id ?? crypto.randomUUID(), host: input.host.trim(), nickname: input.nickname.trim() || undefined })} />;
}

async function saveConnection(devices: ManagedDevice[], key: ConnectionKey, host: string, commit: () => Promise<void>, update: UpdateLinks) {
  const owner = devices.find(d => d.link && d.connections.some(c => c.key === key));
  const split = owner && !pending(owner) && !registered(owner, host);
  await commit();
  if (split) {
    try { await update(links => withoutMember(links, key)); }
    catch { return "地址已保存，设备归属待核对"; }
  }
}

export function LinkedSshEditor(p: Pick<Props, "hosts" | "links" | "remotes" | "update" | "saveSsh"> & {
  hostId: string; purpose: Purpose; close: (saved: boolean) => void;
}) {
  const [initial] = useState(() => p.hosts.find(h => h.id === p.hostId));
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  const [warning, setWarning] = useState("");
  const devices = inventory(p.hosts, p.remotes, p.links);
  const key = `ssh:${p.hostId}` as const;
  const owner = devices.find(d => d.link && d.connections.some(c => c.key === key));
  const back = () => { if (!busy) p.close(!!warning); };
  const save = async (host: SshHost) => {
    if (busy) return;
    setBusy(true);
    setError("");
    try {
      const issue = await saveConnection(devices, key, host.host, () => p.saveSsh(host, false), p.update);
      if (issue) setWarning(issue);
      else p.close(true);
    } catch (e) { setError(e instanceof Error ? e.message : String(e)); }
    finally { setBusy(false); }
  };
  if (!initial || warning) return <LinkedSshNotice message={warning || "未找到该 SSH 连接，请返回并刷新密码管理。"} back={back} />;
  return <fieldset disabled={busy} className="cred-fields" data-native-controls="">
    {owner && !pending(owner) && <p className="dialog__hint">若改为未登记的地址，保存后该连接将成为独立设备。</p>}
    <SshHostForm embedded initial={initial} fromCredential={p.purpose} existing={p.hosts}
      onBack={back} backLabel="返回密码" onSave={save} />
    {error && <p role="alert">{error}</p>}
    {busy && <p role="status">正在保存…</p>}
  </fieldset>;
}

function LinkedSshNotice({ message, back }: { message: string; back: () => void }) {
  useDialogKeys({ onClose: back });
  return <>
    <p role="alert">{message}</p>
    <button autoFocus className="btn btn--ghost" onClick={back}>返回密码</button>
  </>;
}

export function DeviceManager(p: Props) {
  const devices = inventory(p.hosts, p.remotes, p.links);
  const [selected, select] = useState(p.target.key);
  const [query, search] = useState("");
  const visible = devices.filter(d => matches(d, query));
  const device = visible.find(d => d.connections.some(c => c.key === selected)) ?? visible[0];
  const [editor, setEditor] = useState<Editor | null>(() => {
    const action = p.target.action;
    const c = device?.connections.find(c => c.key === selected);
    return c && action ? edit(c, action === "duplicate", p.target.host) : null;
  });
  const [name, setName] = useState("");
  const [aliases, setAliases] = useState("");
  const [keep, setKeep] = useState<ConnectionKey[]>([]);
  const [member, setMember] = useState<ConnectionKey>();
  const [max, setMax] = useState(false);
  const [busy, setBusy] = useState(false);
  const saving = useRef(false);
  const [error, setError] = useState("");
  const dialog = useRef<HTMLDivElement>(null);
  const pane = useRef<HTMLDivElement>(null);
  const show = (next: Editor | null) => {
    if (busy) return;
    setError("");
    setEditor(next);
    setMember(undefined);
    setAliases(next && "parent" in next ? next.parent?.link?.alternateHosts?.join(", ") ?? "" : "");
    if (next?.mode === "review") setKeep(next.parent.connections.map(c => c.key));
    if (next?.mode === "link" || next?.mode === "rename") setName(next.parent.name);
    if (pane.current) pane.current.scrollTop = 0;
  };
  const back = () => show(null);
  const close = () => { if (!busy) p.onClose(); };
  useDialogKeys({ onClose: () => editor ? back() : close() });
  useDialogA11y(dialog);

  const run = async (action: () => Promise<void>) => {
    if (saving.current) return;
    saving.current = true;
    setBusy(true);
    setError("");
    try { await action(); back(); }
    catch (e) { setError(e instanceof Error ? e.message : String(e)); }
    finally { saving.current = false; setBusy(false); }
  };
  const save = (key: ConnectionKey, host: string, commit: () => Promise<void>, parent?: ManagedDevice) => void run(async () => {
    if (parent && !registered(parent, host)) throw new Error("地址不同。请先在设备信息中添加同机地址，其他主机请单独建设备。");
    const issue = await saveConnection(devices, key, host, commit, p.update);
    if (issue) { back(); throw new Error(issue); }
    search("");
    select(key);
    if (parent) {
      try { await p.update(links => associate(links, parent, parent.name, key, host)); }
      catch (e) { back(); throw new Error("连接已单独保存，关联失败。 " + String(e)); }
    }
  });

  function row(c: DeviceConnection, d: ManagedDevice) {
    const id = c.source.id;
    const online = p.online[id];
    const test = c.kind === "ssh" ? p.testOf(id) : undefined;
    const status = c.kind === "service" ? p.serviceConnection?.(c.source) ?? serviceState(c.source, online)
      : p.sshConnection?.(id) ?? sshState(0);
    const busy = status.tone === "busy";
    const verify = c.kind === "service" && !online && needsCode(c.source);
    const detail = c.kind === "ssh" ? sshAuthLabel(c.source.auth) + (c.source.auth.type === "config" ? " · " + c.source.auth.alias : "") + (c.source.sudo ? " · 已配置 sudo" : "")
      : c.source.securePort ? (c.source.tlsOnly ? "WSS" : "HTTPS 验证") + " · " + c.source.securePort : c.source.verifyHttp ? "HTTP 验证" : "未启用验证";
    return <section key={c.key} className="dm-connection" aria-label={c.address}>
      <span className="dm-symbol">{c.kind === "ssh" ? <IconSsh /> : <IconGlobe />}</span>
      <div className="dm-main">
        <strong>{c.address}</strong>
        <div className="dm-meta">
          <small className="dm-state" role="status" data-state={status.tone}>{status.label}</small>
          <small>{c.source.nickname && c.source.nickname !== d.name && c.source.nickname + " · "}{detail}</small>
        </div>
        {status.message && <p role="alert">{status.message}</p>}
        {test && <div className="dm-feedback" role={test.status === "fail" ? "alert" : "status"} data-state={test.status}>
          {test.status === "testing" ? "正在测试连接…" : test.status === "ok" ? "上次测试通过" : "测试失败" + (test.message ? " · " + test.message : "")}
        </div>}
      </div>
      <div className="dm-toolbar">
        <div className="dm-actions">
          {c.kind === "ssh" ? <>
            <button className="btn" disabled={busy} onClick={() => { close(); p.onOpen(id); }}>打开终端</button>
            <button className="btn btn--ghost" disabled={test?.status === "testing"} onClick={() => p.onTest(c.source)}>测试连接</button>
          </> : <>
            <button className="btn" disabled={busy} onClick={() => online ? p.onDisconnect(c.source) : p.onReconnect(c.source)}>
              {online ? "断开" : verify ? "验证并连接" : "连接"}
            </button>
            {!verify && <button className="btn btn--ghost" disabled={busy} onClick={() => p.onVerify(c.source)}>访问验证</button>}
          </>}
        </div>
        <div className="dm-management">
          <button className="icon-btn" title="编辑" aria-label="编辑" onClick={() => show(edit(c))}><IconEdit /></button>
          {c.kind === "ssh" && <button className="icon-btn" title="复制为新设备" aria-label="复制为新设备" onClick={() => show(edit(c, true))}><IconCopy /></button>}
          {d.link && !pending(d) && <button className="icon-btn" title="拆为独立设备" aria-label="拆为独立设备" onClick={() => void run(() => p.update(links => withoutMember(links, c.key)))}><IconUnlink /></button>}
          <button className="icon-btn dm-danger" title="删除连接" aria-label="删除连接" onClick={() => c.kind === "ssh" ? p.onDelete(c.source) : p.onRemove(c.source)}><IconTrash /></button>
        </div>
      </div>
    </section>;
  }

  const options = () => <div className="dm-actions">
    <button className="btn" onClick={() => show({ mode: "ssh" })}><IconPlus /> SSH</button>
    <button className="btn" onClick={() => show({ mode: "service" })}><IconPlus /> 远程服务</button>
  </div>;

  function content() {
    if (editor?.mode === "ssh") return <SshHostForm links={p.links} defaultHost={editor.parent && primary(editor.parent)} suggestedHost={editor.host} embedded initial={editor.initial ?? null} existing={p.hosts}
      duplicate={editor.duplicate} onBack={back} backLabel="取消" onSave={h => {
        const host = { ...h, id: h.id || crypto.randomUUID() };
        save(`ssh:${host.id}`, host.host, () => p.saveSsh(host, !h.id), editor.parent);
      }} />;
    if (editor?.mode === "service") return <ServiceEditor defaultHost={editor.parent && primary(editor.parent)} suggestedHost={editor.host} remotes={p.remotes} initial={editor.initial}
      back={back} onSave={r => save(`service:${r.id}`, r.host, () => p.saveService(r, !editor.initial), editor.parent)} />;
    if (editor?.mode === "review") {
      const d = editor.parent;
      const chosen = d.connections.filter(c => keep.includes(c.key));
      const missing = d.link!.members.length !== d.connections.length;
      return <>
        <h3 className="dialog__title">核对「{d.name}」</h3>
        <p className="dialog__hint">只勾选同一主机的连接，最多保留一个远程服务。未勾选的连接将独立展示。不同主机请使用分组。</p>
        {d.connections.map(c => <label className="dm-choice" key={c.key}>
          <input type="checkbox" checked={keep.includes(c.key)} onChange={e => setKeep(e.target.checked ? [...keep,c.key] : keep.filter(k => k !== c.key))}/>
          {c.kind === "ssh" ? sshAuthLabel(c.source.auth) : "远程服务"} · {c.address}
        </label>)}
        {missing && <p role="alert">部分连接尚未加载，已保留原有记录。</p>}
        <div className="btn-row">
          <button className="btn btn--ghost" onClick={back}>取消</button>
          <button className="btn" disabled={missing} onClick={() => void run(() => p.update(list => list.filter(l => l.id !== d.link!.id)))}>全部拆为独立设备</button>
          <button className="btn btn--primary" disabled={missing || !chosen.length || chosen.filter(c => c.kind === "service").length > 1}
            onClick={() => void run(async () => {
              await p.update(list => list.map(l => l.id === d.link!.id ? confirmDevice(d,chosen) : l));
              select(chosen[0].key);
            })}>确认同一主机</button>
        </div>
      </>;
    }
    if (editor?.mode === "link" || editor?.mode === "rename") {
      const parent = editor.parent;
      const linking = editor.mode === "link";
      const candidates = devices.flatMap(d => d.connections.filter(c => c.kind === editor.kind && registered(parent,c.source.host) && !parent.connections.some(x => x.key === c.key)).map(c => ({ d, c })));
      const other = candidates.find(x => x.c.key === member);
      return <form onSubmit={e => {
        e.preventDefault();
        if (!name.trim() || (linking && !other)) return;
        void run(async () => {
          await p.update(links => {
            const next = associate(links, parent, name, member, other?.c.source.host);
            if (!linking) {
              const record = next[next.length - 1];
              record.alternateHosts = aliases.split(/[,，\s]+/).filter(Boolean);
              if (parent.connections.some(c => !registered({...parent,link:record},c.source.host))) throw new Error("仍有连接使用该地址，请先拆分连接");
            }
            return next;
          });
          search(""); select(parent.connections[0].key);
        });
      }}>
        <h3 className="dialog__title">{linking ? "使用已有配置" : "编辑设备信息"}</h3>
        <label className="dm-field">设备名称<input className="field" autoFocus maxLength={256} required value={name} onChange={e => setName(e.target.value)} /></label>
        {!linking && <>
          <p>主地址　{primary(parent)}</p>
          <label className="dm-field">添加同机地址<input className="field" value={aliases} placeholder="其他 IP 或域名，用逗号分隔" onChange={e => setAliases(e.target.value)}/></label>
          <p className="dialog__hint">保存即确认这些地址属于同一主机。不同主机请使用分组。</p>
        </>}
        {linking && <p className="dialog__hint">仅列出与 {primary(parent)} 或已登记同机地址匹配的配置。</p>}
        {linking && <label className="dm-field">选择连接
          <select className="field-select" value={member ?? ""} onChange={e => setMember(e.target.value as ConnectionKey)}>
            <option value="">{candidates.length ? "请选择…" : "暂无其他连接"}</option>
            {candidates.map(({ d, c }) => <option key={c.key} value={c.key}>{d.name} · {c.kind === "ssh" ? "SSH" : "远程服务"} · {c.address}</option>)}
          </select>
        </label>}
        {other?.d.link && <p className="cred-warning">此连接将从「{other.d.name}」移至当前设备。</p>}
        <p className="dialog__hint">仅改变设备列表中的显示方式。连接地址、凭据和脚本使用的端口键保持不变。</p>
        <div className="btn-row">
          <button type="button" className="btn btn--ghost" onClick={back}>取消</button>
          <button className="btn btn--primary" disabled={!name.trim() || (linking && !other)}>{linking ? "确认关联" : "保存"}</button>
        </div>
      </form>;
    }
    if (editor || !devices.length) return <>
      <h3 className="dialog__title">新建设备</h3>
      <p className="dialog__hint">先添加一条连接。之后可以为同一台设备添加其他 SSH 账号或 Serial Studio 服务。</p>
      {options()}
      {editor && <div className="btn-row"><button className="btn btn--ghost" onClick={back}>取消</button></div>}
    </>;
    if (!device) return <p className="dialog__hint">没有匹配的设备或连接</p>;
    return <>
      <div className="dm-heading"><h3>{device.name}</h3>
        <button className="icon-btn" aria-label="编辑设备信息" title="编辑设备信息" disabled={!!p.problem || pending(device)} onClick={() => show({ mode: "rename", parent: device })}><IconEdit /></button>
      </div>
      <p className="dm-context">{pending(device) ? "首条连接地址" : "主机地址"}　{[primary(device), ...device.link?.alternateHosts ?? []].join(" · ")}</p>
      {pending(device) && <div className="dm-line dm-review">
        <small>待核对 · 确认这些连接是否属于同一主机</small>
        <button className="btn" onClick={() => show({mode:"review", parent:device})}>核对归属</button>
      </div>}
      {(["ssh","service"] as const).map(kind => {
        const entries = device.connections.filter(c => c.kind === kind);
        const full = kind === "service" && (entries.length || device.link?.members.some(k => k.startsWith("service:")));
        return <section key={kind} className="dm-section">
          <div className="dm-line">
            <strong>{kind === "ssh" ? "SSH 登录" : "远程服务"}</strong>
            {!full && !pending(device) && !p.problem && <div className="dm-actions">
              <button className="btn btn--ghost" aria-label={kind === "ssh" ? "使用已有 SSH" : "使用已有服务"} onClick={() => show({mode:"link",kind,parent:device})}>使用已有配置</button>
              <button className="btn" onClick={() => show({mode:kind,parent:device})}><IconPlus/>{kind === "ssh" ? "添加登录" : "添加服务"}</button>
            </div>}
          </div>
          {entries.map(c => row(c,device))}
          {full && !entries.length && <small>服务配置暂不可用</small>}
        </section>;
      })}
    </>;
  }

  const creating = editor && (editor.mode === "new" ||
    ((editor.mode === "ssh" || editor.mode === "service") && !editor.initial && !editor.parent));
  return <div className="dialog-overlay">
    <div ref={dialog} role="dialog" aria-modal="true" aria-label="设备与连接"
      className={"dialog dialog--max dlg-settings dm" + (max ? "" : " dlg-settings--compact")}>
      <div className="dlg-settings__titlebar" data-own-enter="">
        <span className="dlg-settings__titlebar-title"><IconLink /> 设备与连接</span>
        <div className="dlg-settings__actions">
          <button className="dlg-settings__btn" aria-label={max ? "还原" : "最大化"} onClick={() => setMax(!max)}>{max ? <IconWinRestore /> : <IconWinMax />}</button>
          <button className="dlg-settings__btn" aria-label="关闭" disabled={busy} onClick={close}><IconClose /></button>
        </div>
      </div>
      <div className="dlg-settings__body">
        <nav className="dlg-settings__toc dm-nav" aria-label="设备列表" data-own-enter="">
          <div className="dm-tools">
            <input className="field" aria-label="搜索设备" placeholder="搜索设备、地址或账号" value={query} disabled={!!editor || busy} onChange={e => search(e.target.value)} />
          </div>
          <button className="btn btn--ghost dm-create" disabled={!!editor || busy} onClick={() => show({ mode: "new" })}><IconPlus />新建设备</button>
          <div className="dm-items">
            {visible.map(d => <button key={d.link?.id ?? d.connections[0].key} className="dlg-settings__toc-item"
              data-active={d === device && !creating}
              title={d.connections.map(c => c.address).join("\n")} disabled={!!editor || busy}
              onClick={() => { select(d.connections[0].key); back(); }}>
              <span>{d.name}</span><small>{pending(d) ? "待核对 · " : ""}{summary(d)}</small>
            </button>)}
          </div>
        </nav>
        <div ref={pane} className="dlg-settings__list dm-pane">
          {p.problem && <p role="alert">{p.problem}</p>}
          <fieldset disabled={busy} className="dm-body" data-native-controls="">
            {editor && (editor.mode === "ssh" || editor.mode === "service") && editor.parent &&
              <p className="dm-context">添加到「{editor.parent.name}」</p>}
            {(editor?.mode === "ssh" || editor?.mode === "service") && editor.initial && device?.link && !pending(device) &&
              <p className="dm-context">若改为未登记的地址，保存后该连接将成为独立设备。</p>}
            {content()}
          </fieldset>
          {error && <p role="alert">{error}</p>}
          {busy && <p role="status">正在保存…</p>}
        </div>
      </div>
    </div>
  </div>;
}
