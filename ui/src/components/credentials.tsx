import { useId, useLayoutEffect, useEffect, useImperativeHandle, useMemo, useRef, useState } from "react";
import type { DeviceLink } from "../device-links";
import { tauriInvoke } from "../lib";

import { IconGear, IconChevronDown, IconLock, IconPlus, IconChevronRight, IconTrash } from "../icons";
import { ConfigRow } from "./primitives";
import "./credentials.css";
export type Purpose = "login" | "sudo" | "interactive" | "key_passphrase";
const labelsByPurpose = { login: "SSH 登录", sudo: "sudo 提权", key_passphrase: "私钥解密", interactive: "Agent 交互式代填" };
type Usage = [credentialId: string, purpose: Purpose, label: string, hostId: string];

// Match device-manager ownership. Neither nicknames nor addresses identify devices.
function deviceIndex(references: Usage[], links: DeviceLink[]) {
  const owners = new Map(links.flatMap(link => link.members.map(key => [key, link] as const)));
  const devices = new Map<string, Set<DeviceLink | string>>();
  const names = new Map<string, string[]>();
  for (const [id, , label, hostId] of references) {
    const group = devices.get(id) ?? new Set<DeviceLink | string>();
    const owner = owners.get(`ssh:${hostId}`);
    group.add(owner ?? hostId);
    const terms = names.get(id) ?? [];
    terms.push(label, owner?.name ?? "");
    names.set(id, terms);
    devices.set(id, group);
  }
  return { devices, names };
}

function matches(entry: Entry, term: string, names?: string[]) {
  return !term || [entry.name, entry.description, ...(names ?? [])].some(s => s?.toLowerCase().includes(term));
}

// 仅在当前输入框保留草稿，避免将密码同步到 HTML value 属性。
function usePasswordDraft() {
  const ref = useRef<HTMLInputElement>(null);
  const [filled, setFilled] = useState(false);
  const clear = () => {
    if (ref.current) ref.current.value = "";
    setFilled(false);
  };
  return { ref, filled, clear, onChange: () => setFilled(!!ref.current?.value) };
}

const duplicateName = "密码名称已存在，请换一个名称。";
function credentialError(error: unknown) {
  // 不直接显示可能包含敏感内容的底层错误。
  switch (error) {
    case "名称已存在": return duplicateName;
    case "无法更新密码目录": return "无法更新密码目录，请检查配置目录的写入权限。";
    case "密码为空、过长或包含控制符": return "密码为空、过长或包含控制符，请重新输入。";
    case "请先解除 SSH 设备引用": return "请先在 SSH 设备中解除此密码的引用。";
    case "名称或说明无效": return "请检查密码名称和说明的长度及格式。";
    default: return "操作失败，请检查系统凭据库是否可用后重试。";
  }
}

export function CredentialPicker({ purpose, value, onChange, onEditing, onManage, revision, focusPurpose }: {
  onManage?: (id: string, trigger: HTMLButtonElement) => void;
  revision?: number;
  focusPurpose?: Purpose;
  purpose: Purpose; value: string; onChange: (id: string) => void; onEditing: (active: boolean) => void;
}) {
  const [rows, setRows] = useState<Entry[]>([]);
  const [name, setName] = useState("");
  const password = usePasswordDraft();
  const [adding, setAdding] = useState(false);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  useEffect(() => {
    let current = true;
    setError("");
    manage({ action: "list" }).then(info => {
      if (current) setRows(info.credentials);
    }).catch(() => { if (current) setError("无法读取密码管理器"); });
    return () => { current = false; };
  }, [revision]);
  useEffect(() => {
    if (!adding) return;
    onEditing(true);
    return () => onEditing(false);
  }, [adding, onEditing]);
  const close = () => { password.clear(); setName(""); setAdding(false); setError(""); };
  const create = async () => {
    setBusy(true);
    try {
      const info = await manage({ action: "save", name: name.trim(), password: password.ref.current?.value, purposes: [purpose], require_confirmation: true });
      const row = info.credentials.find(c => c.name === name.trim());
      if (!row) throw new Error();
      setRows(info.credentials);
      onChange(row.id);
      close();
    } catch (e) {
      setError(credentialError(e));
    } finally { setBusy(false); }
  };
  const [search, setSearch] = useState<string | null>(null);
  const [active, setActive] = useState(0);
  const listId = useId();
  const options = useRef<HTMLDivElement>(null);
  const pointerActive = useRef(false);
  const open = search !== null && !adding;
  const choices = rows.filter(c => c.purposes?.includes(purpose));
  const empty = purpose === "login" ? "选择登录密码" : purpose === "sudo" ? "仅尝试免密 sudo" : "无需解密密码";
  const selected = value ? choices.find(c => c.id === value)?.name ?? "引用不可用" : empty;
  const term = search?.trim().toLowerCase();
  const results = term ? choices.filter(c => matches(c, term)) : [{ id: "", name: empty, description: "" }, ...choices];
  const choose = (id: string) => { onChange(id); setSearch(null); };
  const start = () => {
    setSearch("");
    setActive(Math.max(0, results.findIndex(c => c.id === value)));
  };
  useLayoutEffect(() => {
    if (open) options.current?.scrollIntoView?.({ block: "nearest" });
  }, [open]);
  useLayoutEffect(() => {
    if (open && !pointerActive.current) options.current?.children[active]?.scrollIntoView?.({ block: "nearest" });
    pointerActive.current = false;
  }, [open, active, search]);
  return <div className="ssh-picker">
    <div className="cred-inline" data-own-enter="">
      <div className="cred-combo">
        <input role="combobox" autoFocus={focusPurpose === purpose} className="field" aria-label={labelsByPurpose[purpose]}
          autoComplete="off" aria-expanded={open} aria-autocomplete="list" aria-controls={open ? listId : undefined}
          aria-activedescendant={open && results[active] ? listId + "-" + active : undefined}
          data-own-dialog-keys={open ? "" : undefined} disabled={adding}
          value={search ?? selected} title={selected} placeholder="搜索名称或说明"
          onFocus={e => e.currentTarget.select()} onClick={() => { if (!open) start(); }}
          onBlur={() => setSearch(null)}
          onChange={e => { setSearch(e.target.value); setActive(0); }}
          onKeyDown={e => {
            if (e.nativeEvent.isComposing) return;
            if (e.key === "Escape" && open) { e.preventDefault(); e.stopPropagation(); setSearch(null); }
            if (e.key === "Enter") {
              e.preventDefault();
              if (!open) start();
              else if (results[active]) choose(results[active].id);
            }
            if (e.key === "ArrowDown" || e.key === "ArrowUp") {
              e.preventDefault();
              if (!open) start();
              else setActive(i => Math.max(0, Math.min(results.length - 1, i + (e.key === "ArrowDown" ? 1 : -1))));
            }
          }} />
        <IconChevronDown />
      </div>
      {!adding && value && onManage && rows.some(row => row.id === value) &&
        <button type="button" className="btn btn--ghost" onClick={e => onManage(value, e.currentTarget)}>管理密码</button>}
      {!adding && <button data-own-enter="" type="button" className="btn btn--ghost" onClick={() => setAdding(true)}>新建</button>}
    </div>
    {open && <div role="listbox" id={listId} ref={options} className="cred-options" aria-label={labelsByPurpose[purpose]}
      onMouseDown={e => e.preventDefault()}>
      {results.map((item, index) => <div key={item.id} role="option" id={listId + "-" + index}
        aria-selected={item.id === value} data-active={index === active}
        onPointerMove={e => {
          if (e.pointerType === "mouse" && index !== active) {
            pointerActive.current = true;
            setActive(index);
          }
        }}
        onClick={() => choose(item.id)}>
        <bdi>{item.name}</bdi>{item.description && <small>{item.description}</small>}
      </div>)}
      {!results.length && <div role="status">没有匹配的密码</div>}
    </div>}
    {adding && <fieldset data-own-dialog-keys="" disabled={busy} className="cred-fields" onKeyDown={e => {
      if (e.key === "Escape" && !busy) close();
    }}>
      <legend>新建密码</legend>
      <input autoFocus className="field" aria-label="密码名称" placeholder="密码名称" value={name}
        aria-invalid={error === duplicateName} onChange={e => { setName(e.target.value); setError(""); }} />
      {error === duplicateName && <p role="alert" className="cred-warning">{error}</p>}
      <input className="field" aria-label="新密码" type="password" autoComplete="new-password" placeholder="输入密码" ref={password.ref} onChange={password.onChange} />
      <p className="dialog__hint">立即保存到密码管理器，仅用于 {labelsByPurpose[purpose]}。取消设备编辑不会删除密码。</p>
      <div className="cred-inline">
        <button type="button" className="btn btn--ghost" onClick={close}>取消</button>
        <button type="button" className="btn btn--primary" disabled={!password.filled || !name.trim()} onClick={() => void create()}>保存密码</button>
      </div>
    </fieldset>}
    {error && error !== duplicateName && <p role="alert" className="cred-warning">{error}</p>}
  </div>;
}

type Approval = {
  id: string;
  target: string;
  fingerprint: string;
  authenticated: boolean;
  unverified?: boolean;
  missing?: boolean;
  submit?: boolean;
  description?: string;
  credential?: string;
  reason?: string;
  preview?: string;
  operation: {
    action: "interactive" | "sudo_check" | "service_status" | "restart_service";
    service?: string;
  };
  status: string;
  remaining: number | null;
};
const labels = {
  interactive: "交互式密码代填",
  sudo_check: "验证 sudo 权限",
  service_status: "检查服务状态",
  restart_service: "重启服务",
};

export function Approvals() {
  const [requests, setRequests] = useState<Approval[]>([]);
  const [error, setError] = useState("");
  useEffect(() => {
    let disposed = false;
    let timer: ReturnType<typeof setTimeout>;
    async function refresh() {
      try {
        const rows = await tauriInvoke<Approval[]>("credential_requests");
        if (!disposed && Array.isArray(rows)) setRequests(rows);
      } catch {
        if (!disposed) setRequests([]);
      }
      if (!disposed) timer = setTimeout(refresh, 1500);
    }
    void refresh();
    return () => {
      disposed = true;
      clearTimeout(timer);
    };
  }, []);
  if (!requests.length) return null;
  return (
    <aside aria-label="Agent 授权" className="cred-requests">
      {requests.map((r) => {
        if (r.operation.action === "interactive")
          return (
            <PasswordPrompt
              key={r.id}
              request={r}
              done={() => setRequests((old) => old.filter((x) => x.id !== r.id))}
            />
          );
        const decide = async (decision: string) => {
          try {
            await tauriInvoke("credential_decide", { id: r.id, decision });
            setRequests((old) => old.filter((x) => x.id !== r.id));
            setError("");
          } catch {
            setError("授权已失效或操作失败，请核对当前请求");
          }
        };
        return (
          <div className="dialog cred-request" key={r.id}>
            <h3 className="dialog__title">
              <IconLock /> Agent 授权
            </h3>
            <div className="dialog__sub">
              {labels[r.operation.action]} {r.operation.service}
            </div>
            <ConfigRow label="主机">
              <bdi>{r.target}</bdi>
            </ConfigRow>
            <ConfigRow label="指纹">
              <bdi className="cred-pin">{r.fingerprint}</bdi>
            </ConfigRow>
            <ConfigRow label="来源">
              {r.authenticated ? "已验证客户端" : "未验证，仅允许你发起的请求"}
            </ConfigRow>
            <p className="dialog__hint">请求 ID · {r.id}</p>
            {error && <p role="alert">{error}</p>}
            <div className="btn-row">
              {r.status === "approval_required" ? (
                <>
                  <button className="btn btn--ghost" onClick={() => void decide("deny")}>
                    拒绝
                  </button>
                  {r.authenticated && (
                    <button className="btn btn--ghost" onClick={() => void decide("timed")}>
                      相同操作允许 5 分钟
                    </button>
                  )}
                  <button className="btn btn--primary" onClick={() => void decide("once")}>
                    仅此一次
                  </button>
                </>
              ) : (
                <>
                  <span>{r.remaining != null ? "授权剩余 " + r.remaining + " 秒" : "正在执行"}</span>
                  <button className="btn btn--ghost" onClick={() => void decide("revoke")}>
                    撤销
                  </button>
                </>
              )}
            </div>
          </div>
        );
      })}
    </aside>
  );
}

type Entry = { purposes?: Purpose[]; id: string; name: string; description: string; require_confirmation: boolean };
type UnverifiedPolicy = { allow_list: boolean; allow_auto: boolean };
const manage = (edit: Record<string, unknown>) =>
  tauriInvoke<{ credentials: Entry[]; references?: Usage[]; unverified: UnverifiedPolicy }>("interactive_credentials", { edit });

function Confirmation({ value, change }: { value: boolean; change: (value: boolean) => void }) {
  return (
    <>
      <label className="dlg-settings__check">
        <input type="checkbox" checked={value} onChange={(e) => change(e.target.checked)} /> 每次使用前确认
      </label>
      {!value && (
        <p role="note" className="cred-warning">
          允许 Agent 在任何有写权限的终端直接输入。程序可以保存或转发密码，仅对可信环境开启免确认。
        </p>
      )}
    </>
  );
}

export function InteractiveCredentials({ backRef, links, focused, renderHost }: {
  backRef?: React.Ref<() => boolean>;
  links?: DeviceLink[];
  focused?: { id: string; required: Purpose[]; close: (saved: boolean) => void };
  renderHost?: (hostId: string, purpose: Purpose, close: (saved: boolean) => void) => React.ReactNode;
}) {
  const [target, setTarget] = useState<{ hostId: string; purpose: Purpose; trigger: HTMLButtonElement }>();
  const returnFromHost = async (saved: boolean) => {
    setTarget(undefined);
    const trigger = target?.trigger;
    const restoreFocus = () => requestAnimationFrame(() => {
      if (trigger?.isConnected) trigger.focus();
      else secret.ref.current?.focus();
    });
    if (!saved) { restoreFocus(); return; }
    setBusy(true);
    try {
      const info = await manage({ action: "list" });
      setRows(info.credentials);
      setReferences(info.references ?? []);
      setMessage("SSH 连接已保存");
    } catch {
      setMessage("SSH 连接已保存，引用刷新失败，请重新打开密码管理。");
    } finally { setBusy(false); restoreFocus(); }
  };
  const [rows, setRows] = useState<Entry[]>([]);
  const [id, setId] = useState<string>();
  const [name, setName] = useState("");
  const [description, setDescription] = useState("");
  const secret = usePasswordDraft();
  const [purposes, setPurposes] = useState<Purpose[]>(["login"]);
  const [references, setReferences] = useState<Usage[]>([]);
  const { devices, names } = useMemo(() => deviceIndex(references, links ?? []), [references, links]);
  const usage = references.filter(([ref]) => ref === id);
  const [confirm, setConfirm] = useState(true);
  const [policy, setPolicy] = useState<UnverifiedPolicy>();
  const [query, setQuery] = useState("");
  const [busy, setBusy] = useState(false);
  const [message, setMessage] = useState("");
  const [view, setView] = useState<"list" | "edit" | "delete" | "policy">("list");
  const [purpose, setPurpose] = useState<Purpose | "">("");
  const [association, setAssociation] = useState<"all" | "linked" | "free">("all");
  const list = useRef<HTMLDivElement>(null);
  const scrollTop = useRef(0);
  useLayoutEffect(() => {
    if (list.current) list.current.scrollTop = scrollTop.current;
  }, [view]);
  useLayoutEffect(() => {
    scrollTop.current = 0;
    if (list.current) list.current.scrollTop = 0;
  }, [query, purpose, association]);
  const back = () => {
    if (busy) return;
    if (focused) return focused.close(false);
    if (view === "delete") return setView("edit");
    select();
  };
  useImperativeHandle(backRef, () => () => {
    if (focused || view !== "list") back();
    else if (query) setQuery("");
    else if (purpose || association !== "all") { setPurpose(""); setAssociation("all"); }
    else return false;
    return true;
  });
  const select = (row?: Entry) => {
    setView("list");
    setId(row?.id);
    setName(row?.name ?? "");
    setDescription(row?.description ?? "");
    setPurposes(row ? row.purposes ?? ["interactive"] : ["login"]);
    setConfirm(row?.require_confirmation ?? true);
    secret.clear();
    setMessage("");
  };
  const update = async (action: "list" | "save" | "delete" | "policy", unverified?: UnverifiedPolicy) => {
    setBusy(true);
    try {
      const info = await manage(
        action === "save"
          ? {
              action,
              id,
              name: name.trim(),
              description,
              password: secret.ref.current?.value || undefined,
              purposes,
              require_confirmation: confirm,
            }
          : action === "policy"
            ? { action, unverified }
            : { action, id },
      );
      setRows(info.credentials);
      if (focused && action === "save") {
        secret.clear();
        focused.close(true);
        return;
      }
      setPolicy(info.unverified);
      setReferences(info.references ?? []);
      if (focused) {
        const row = info.credentials.find(c => c.id === focused.id);
        if (row) edit(row);
        else setMessage("密码已不可用，请返回重新选择。");
        return;
      }
      if (action !== "policy") select();
      if (action === "save" && !id) {
        setQuery("");
        setPurpose("");
        setAssociation("all");
        scrollTop.current = 0;
      }
      if (action !== "list") setMessage(action === "delete" ? "已删除" : "已保存");
    } catch (e) {
      setMessage(
        action === "policy"
          ? "权限保存失败，请检查配置目录。"
          : credentialError(e),
      );
    } finally {
      setBusy(false);
    }
  };
  useEffect(() => {
    void update("list");
  }, []);
  const term = query.trim().toLowerCase();
  const filtered = rows.filter(c => (!purpose || (c.purposes ?? ["interactive"]).includes(purpose))
    && matches(c, term, names.get(c.id)));
  const linked = filtered.filter(c => devices.has(c.id)).length;
  const visible = association === "all" ? filtered : filtered.filter(c => devices.has(c.id) === (association === "linked"));
  const edit = (row?: Entry) => {
    select(row);
    setView("edit");
  };
  return (
    <div className="cred-manager">
      {target && <div className="cred-linked-ssh">{renderHost?.(target.hostId, target.purpose, returnFromHost)}</div>}
      {focused && view === "list" ? <>
        <p role="status">{message || "正在读取密码…"}</p>
        <button autoFocus className="btn btn--ghost" onClick={() => focused.close(false)}>返回 SSH 连接</button>
      </> : view === "list" ? (
        <>
          <div className="cred-tools">
            <input
              className="field"
              aria-label="搜索密码"
              placeholder="搜索名称、说明或关联设备"
              value={query}
              onChange={(e) => setQuery(e.target.value)}
            />
            <select className="field-select" aria-label="筛选用途" value={purpose}
              onChange={e => setPurpose(e.target.value as Purpose | "")}>
              <option value="">全部用途</option>
              {Object.entries(labelsByPurpose).map(([key, label]) => <option key={key} value={key}>{label}</option>)}
            </select>
            <button className="btn btn--primary" disabled={busy} onClick={() => edit()}>
              <IconPlus /> 添加密码
            </button>
          </div>
          <div className="cred-filters" role="group" aria-label="关联状态">
            {([["all", "全部", filtered.length], ["linked", "已关联", linked], ["free", "未关联", filtered.length - linked]] as const)
              .map(([key, label, count]) => <button key={key} aria-pressed={association === key}
                onClick={() => setAssociation(key)}>{label} <span>{count}</span></button>)}
          </div>
          <div className="cred-list" ref={list} onScroll={e => { scrollTop.current = e.currentTarget.scrollTop; }}>
            {visible.map((c) => {
              const allowed = c.purposes ?? ["interactive"];
              const count = devices.get(c.id)?.size ?? 0;
              return <button
                key={c.id}
                className="cred-entry"
                disabled={busy}
                onClick={() => edit(c)}
                aria-label={"编辑 " + c.name}
                aria-describedby={`cred-meta-${c.id} cred-count-${c.id}`}
              >
                <span>
                  <span className="cred-summary"><bdi>{c.name}</bdi>
                    {c.description && <small title={c.description}>{c.description}</small>}
                  </span>
                  <span className="cred-tags" id={`cred-meta-${c.id}`}>
                    {allowed.map(p => <span key={p} className="cred-tag">{labelsByPurpose[p]}</span>)}
                    {allowed.includes("interactive") && <span className="cred-policy" data-auto={!c.require_confirmation}>
                      {c.require_confirmation ? "每次确认" : "免确认"}
                    </span>}
                  </span>
                </span>
                <span id={`cred-count-${c.id}`} className="cred-count" data-empty={!count}>
                  {count ? `关联 ${count} 台设备` : "未关联设备"}
                </span>
                <IconChevronRight />
              </button>;
            })}
            {!visible.length && (
              <div className="cred-empty">
                {busy ? "正在读取…" : rows.length ? "没有匹配的密码" : "还没有保存密码"}
              </div>
            )}
          </div>
          <div className="cred-footer">
            <span role="status" className="cred-status">{message || "共 " + visible.length + " 项"}</span>
            {policy && <button className="cred-security" disabled={busy} onClick={() => { setMessage(""); setView("policy"); }}>
              <IconGear />安全设置
            </button>}
          </div>
        </>
      ) : view === "policy" ? (
        <>
          <button className="btn btn--ghost" disabled={busy} onClick={back}>返回密码列表</button>
          {policy && (
            <fieldset className="cred-fields cred-policy-settings" disabled={busy}>
              <legend>未验证的 MCP 客户端</legend>
              <p className="dialog__hint">
                适用于局域网 HTTP 等未验证来源。本机回环客户端和已验证的 HTTPS 客户端按每条密码的设置使用。
              </p>
              <label className="dlg-settings__check">
                <input
                  type="checkbox"
                  checked={policy.allow_list}
                  onChange={(e) => void update("policy", { ...policy, allow_list: e.target.checked })}
                />
                允许查看密码名称、说明和确认策略
              </label>
              <label className="dlg-settings__check">
                <input
                  type="checkbox"
                  checked={policy.allow_auto}
                  onChange={(e) => void update("policy", { ...policy, allow_auto: e.target.checked })}
                />
                允许直接使用标为「免确认」的密码
              </label>
              <p className={policy.allow_auto ? "cred-warning" : "dialog__hint"}>
                {policy.allow_auto
                  ? "任何能访问 MCP 的客户端都可直接代填免确认密码，即使列表已隐藏。仅在可信网络开启。"
                  : "关闭时，未验证客户端每次申请密码都需要你确认。"}
              </p>
            </fieldset>
          )}
          <p role="status" className="cred-status">{message}</p>
        </>
      ) : view === "delete" ? (
        <>
          <div className="dialog__sub">
            删除密码「<bdi>{rows.find((row) => row.id === id)?.name}</bdi>」？
          </div>
          <p className="dialog__hint">删除后无法恢复，所有终端都将无法使用此密码。</p>
          {message && <p role="alert">{message}</p>}
          <div className="btn-row">
            <button className="btn btn--ghost" disabled={busy} onClick={back}>
              取消
            </button>
            <button className="btn btn--danger-solid" disabled={busy} onClick={() => void update("delete")}>
              确认删除
            </button>
          </div>
        </>
      ) : (
        <fieldset hidden={!!target} disabled={busy || !!target} className="cred-fields">
          <div className="dialog__sub">{id ? "编辑密码" : "添加密码"}</div>
          <ConfigRow label="名称">
            <input
              autoFocus
              className="field"
              aria-label="密码名称"
              value={name}
              maxLength={42}
              placeholder="名称，例如 esg-enable"
              aria-invalid={message === duplicateName}
              onChange={(e) => { setName(e.target.value); setMessage(""); }}
            />
          </ConfigRow>
          {message === duplicateName && <p role="alert" className="cred-warning">{message}</p>}
          <ConfigRow label="说明">
            <input
              className="field"
              aria-label="用途说明"
              value={description}
              maxLength={160}
              placeholder="用途说明（可选）"
              onChange={(e) => setDescription(e.target.value)}
            />
          </ConfigRow>
          <ConfigRow label="密码">
            <input
              className="field"
              type="password"
              aria-label="密码"
              autoComplete="new-password"
              ref={secret.ref}
              placeholder={id ? "留空保留原密码" : "输入密码"}
              onChange={secret.onChange}
            />
          </ConfigRow>
          <p className="dialog__hint">允许交互式代填后，Agent 可见名称和说明。请勿在其中填写密码。</p>
          <hr className="dialog__divider" />
          <ConfigRow label="允许用途">
            <div>
              {(Object.keys(labelsByPurpose) as Purpose[]).map(p => (
                <label className="dlg-settings__check" key={p}>
                  <input type="checkbox" checked={purposes.includes(p)} disabled={focused?.required.includes(p) || usage.some(([, used]) => used === p)}
                    onChange={e => setPurposes(e.target.checked ? [...purposes, p] : purposes.filter(x => x !== p))} />
                  {labelsByPurpose[p]}
                </label>
              ))}
            </div>
          </ConfigRow>
          {id && !!usage.length && <ConfigRow label="设备引用"><div className="cred-refs">
            <strong>关联 {devices.get(id)?.size} 台设备 · {usage.length} 处引用</strong>
            {usage.map(([, p, host, hostId], i) => renderHost && hostId ?
              <button key={hostId + p} type="button" className="cred-host" title="编辑 SSH 连接"
                onClick={e => setTarget({ hostId, purpose: p, trigger: e.currentTarget })}>
                <bdi>{host}</bdi><span>{labelsByPurpose[p]}</span><IconChevronRight />
              </button> : <div key={i}>{host} · {labelsByPurpose[p]}</div>)}
            {!focused && <p className="dialog__hint">如需删除或关闭已引用的用途，请先在设备中解除引用。</p>}
          </div></ConfigRow>}
          {purposes.includes("interactive") && <ConfigRow label="代填授权">
            <div>
              <Confirmation value={confirm} change={setConfirm} />
            </div>
          </ConfigRow>}
          {focused && <p className="dialog__hint">保存后立即对所有引用生效。当前连接所选用途已锁定。</p>}
          {message && message !== duplicateName && <p role={message === "SSH 连接已保存" ? "status" : "alert"}>{message}</p>}
          <div className="btn-row">
            {id && !focused && (
              <button
                className="btn btn--danger cred-remove" disabled={usage.length > 0}
                onClick={() => {
                  secret.clear();
                  setMessage("");
                  setView("delete");
                }}
              >
                <IconTrash /> 删除
              </button>
            )}
            <button className="btn btn--ghost" onClick={back}>
              {focused ? "返回 SSH 连接" : "取消"}
            </button>
            <button
              className="btn btn--primary"
              disabled={!purposes.length || (!id && !secret.filled) || !name.trim()}
              onClick={() => void update("save")}
            >
              保存
            </button>
          </div>
        </fieldset>
      )}
    </div>
  );
}

function PasswordPrompt({ request: r, done }: { request: Approval; done: () => void }) {
  const [rows, setRows] = useState<Entry[]>([]);
  const [selected, setSelected] = useState("");
  const [name, setName] = useState(r.credential ?? "");
  const [secret, setSecret] = useState("");
  const [save, setSave] = useState(false);
  const [confirm, setConfirm] = useState(true);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  useEffect(() => {
    if (r.missing)
      void manage({ action: "list" })
        .then((info) => setRows(info.credentials.filter(c => !c.purposes || c.purposes.includes("interactive"))))
        .catch(() => {});
  }, [r.missing]);
  const answer = async (decision: "deny" | "once" | "provide") => {
    setBusy(true);
    setSecret("");
    try {
      const payload =
        decision === "deny"
          ? {}
          : decision === "once"
            ? { require_confirmation: confirm }
            : selected
              ? { selected_id: selected }
              : { password: secret, save_as: save ? name.trim() : undefined, require_confirmation: confirm };
      await tauriInvoke("interactive_answer", { id: r.id, decision, answer: payload });
      done();
    } catch {
      setError("未能完成请求，请检查终端状态及密码名称");
    } finally {
      setBusy(false);
    }
  };
  return (
    <div
      className="dialog cred-request"
      role="dialog"
      aria-label="Agent 密码请求"
      onKeyDown={(e) => e.stopPropagation()}
    >
      <h3 className="dialog__title">
        <IconLock /> Agent 密码请求{" "}
        <small className={r.unverified ? "cred-source-warning" : undefined}>
          {r.unverified ? "未验证客户端" : r.authenticated ? "已验证客户端" : "本机请求"}
        </small>
      </h3>
      <div className="dialog__sub">{r.missing ? "提供密码" : "允许使用密码？"}</div>
      <ConfigRow label="终端">
        <bdi>{r.target}</bdi>
        <small>{r.submit ? "自动回车" : "不回车"}</small>
      </ConfigRow>
      <ConfigRow label="名称">
        <bdi>{r.credential || "未指定"}</bdi>
        {r.missing && r.credential && <small>未保存</small>}
      </ConfigRow>
      {r.description && (
        <ConfigRow label="说明">
          <bdi>{r.description}</bdi>
        </ConfigRow>
      )}
      <ConfigRow label="请求理由">
        <bdi>{r.reason || "未填写"}</bdi>
      </ConfigRow>
      <pre>{r.preview || "暂无终端输出"}</pre>
      <p className="dialog__hint">理由和提示可能伪造，仅向可信程序发送密码。</p>
      <hr className="dialog__divider" />
      <fieldset disabled={busy} className="cred-fields">
        {r.missing ? (
          <>
            {rows.length > 0 && (
              <ConfigRow label="使用">
                <select
                  className="field-select"
                  aria-label="选择已有密码"
                  value={selected}
                  onChange={(e) => {
                    setSelected(e.target.value);
                    setSecret("");
                  }}
                >
                  <option value="">手动输入</option>
                  {rows.map((c) => (
                    <option key={c.id} value={c.id}>
                      {c.name}
                    </option>
                  ))}
                </select>
              </ConfigRow>
            )}
            {!selected && (
              <>
                <ConfigRow label="密码">
                  <input
                    type="password"
                    className="field"
                    aria-label="临时密码"
                    placeholder="输入密码"
                    autoComplete="new-password"
                    value={secret}
                    onChange={(e) => setSecret(e.target.value)}
                  />
                </ConfigRow>
                <label className="dlg-settings__check">
                  <input type="checkbox" checked={save} onChange={(e) => setSave(e.target.checked)} />{" "}
                  保存到密码管理器
                </label>
                {save && (
                  <>
                    <ConfigRow label="保存为">
                      <input
                        className="field"
                        maxLength={42}
                        aria-label="保存名称"
                        value={name}
                        onChange={(e) => setName(e.target.value)}
                        placeholder="名称对 Agent 可见"
                      />
                    </ConfigRow>
                    <Confirmation value={confirm} change={setConfirm} />
                  </>
                )}
              </>
            )}
          </>
        ) : r.unverified ? (
          <p className="cred-warning">请确认请求由你发起。本次允许不会更改密码的确认策略。</p>
        ) : (
          <Confirmation value={confirm} change={setConfirm} />
        )}
        {error && <p role="alert">{error}</p>}
        <div className="btn-row">
          <button className="btn btn--ghost" onClick={() => void answer("deny")}>
            拒绝
          </button>
          <button
            className="btn btn--primary"
            disabled={r.missing && !selected && (!secret || (save && !name.trim()))}
            onClick={() => void answer(r.missing ? "provide" : "once")}
          >
            {r.missing && !selected && !save
              ? "仅使用一次"
              : r.missing && !selected
                ? "保存并使用"
                : "允许使用"}
          </button>
        </div>
      </fieldset>
    </div>
  );
}
