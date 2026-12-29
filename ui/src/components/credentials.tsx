import { useEffect, useImperativeHandle, useState } from "react";
import { tauriInvoke } from "../lib";

import { IconLock, IconPlus, IconChevronRight, IconTrash } from "../icons";
import { ConfigRow } from "./primitives";
import "./credentials.css";
export type Purpose = "login" | "sudo" | "interactive" | "key_passphrase";
const labelsByPurpose = { login: "SSH 登录", sudo: "sudo 提权", key_passphrase: "私钥解密", interactive: "Agent 交互式代填" };
type Usage = [string, Purpose, string];
export function CredentialPicker({ purpose, value, onChange, onEditing }: {
  purpose: Purpose; value: string; onChange: (id: string) => void; onEditing: (active: boolean) => void;
}) {
  const [rows, setRows] = useState<Entry[]>([]);
  const [name, setName] = useState("");
  const [password, setPassword] = useState("");
  const [adding, setAdding] = useState(false);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  useEffect(() => {
    let current = true;
    manage({ action: "list" }).then(info => {
      if (current) setRows(info.credentials);
    }).catch(() => { if (current) setError("无法读取密码管理器"); });
    return () => { current = false; };
  }, []);
  useEffect(() => {
    if (!adding) return;
    onEditing(true);
    return () => onEditing(false);
  }, [adding, onEditing]);
  const close = () => { setPassword(""); setName(""); setAdding(false); setError(""); };
  const create = async () => {
    setBusy(true);
    setPassword("");
    try {
      const info = await manage({ action: "save", name: name.trim(), password, purposes: [purpose], require_confirmation: true });
      const row = info.credentials.find(c => c.name === name.trim());
      if (!row) throw new Error();
      setRows(info.credentials);
      onChange(row.id);
      close();
    } catch {
      setError("保存失败，请检查名称是否重复及凭据库状态。");
    } finally { setBusy(false); }
  };
  const choices = rows.filter(c => c.purposes?.includes(purpose));
  return <div className="ssh-picker">
    <div className="cred-inline" data-own-enter="">
      <select className="field-select" aria-label={labelsByPurpose[purpose]} value={value} disabled={adding}
        onChange={e => onChange(e.target.value)}>
        <option value="">{purpose === "login" ? "选择登录密码" : purpose === "sudo" ? "仅尝试免密 sudo" : "无需解密密码"}</option>
        {value && !choices.some(c => c.id === value) && <option value={value}>引用不可用</option>}
        {choices.map(c => <option key={c.id} value={c.id}>{c.name}</option>)}
      </select>
      {!adding && <button data-own-enter="" type="button" className="btn btn--ghost" onClick={() => setAdding(true)}>新建</button>}
    </div>
    {adding && <fieldset data-own-dialog-keys="" disabled={busy} className="cred-fields" onKeyDown={e => {
      if (e.key === "Escape" && !busy) close();
    }}>
      <legend>新建密码</legend>
      <input autoFocus className="field" aria-label="密码名称" placeholder="密码名称" value={name} onChange={e => setName(e.target.value)} />
      <input className="field" aria-label="新密码" type="password" autoComplete="new-password" placeholder="输入密码" value={password} onChange={e => setPassword(e.target.value)} />
      <p className="dialog__hint">立即保存到密码管理器，仅用于 {labelsByPurpose[purpose]}。取消设备编辑不会删除密码。</p>
      <div className="cred-inline">
        <button type="button" className="btn btn--ghost" onClick={close}>取消</button>
        <button type="button" className="btn btn--primary" disabled={!password || !name.trim()} onClick={() => void create()}>保存密码</button>
      </div>
    </fieldset>}
    {error && <p role="alert" className="cred-warning">{error}</p>}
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

export function InteractiveCredentials({ backRef }: { backRef?: React.Ref<() => boolean> }) {
  const [rows, setRows] = useState<Entry[]>([]);
  const [id, setId] = useState<string>();
  const [name, setName] = useState("");
  const [description, setDescription] = useState("");
  const [secret, setSecret] = useState("");
  const [purposes, setPurposes] = useState<Purpose[]>(["interactive"]);
  const [references, setReferences] = useState<Usage[]>([]);
  const usage = references.filter(([ref]) => ref === id);
  const [confirm, setConfirm] = useState(true);
  const [policy, setPolicy] = useState<UnverifiedPolicy>();
  const [query, setQuery] = useState("");
  const [busy, setBusy] = useState(false);
  const [message, setMessage] = useState("");
  const [view, setView] = useState<"list" | "edit" | "delete">("list");
  const back = () => {
    if (busy) return;
    if (view === "delete") return setView("edit");
    select();
  };
  useImperativeHandle(backRef, () => () => {
    if (view !== "list") back();
    else if (query) setQuery("");
    else return false;
    return true;
  });
  const select = (row?: Entry) => {
    setView("list");
    setId(row?.id);
    setName(row?.name ?? "");
    setDescription(row?.description ?? "");
    setPurposes(row?.purposes ?? ["interactive"]);
    setConfirm(row?.require_confirmation ?? true);
    setSecret("");
    setMessage("");
  };
  const update = async (action: "list" | "save" | "delete" | "policy", unverified?: UnverifiedPolicy) => {
    setBusy(true);
    setSecret("");
    try {
      const info = await manage(
        action === "save"
          ? {
              action,
              id,
              name: name.trim(),
              description,
              password: secret || undefined,
              purposes,
              require_confirmation: confirm,
            }
          : action === "policy"
            ? { action, unverified }
            : { action, id },
      );
      setRows(info.credentials);
      setPolicy(info.unverified);
      setReferences(info.references ?? []);
      select();
      if (action === "save") setQuery("");
      if (action !== "list") setMessage(action === "delete" ? "已删除" : "已保存");
    } catch {
      setMessage(
        action === "policy"
          ? "权限保存失败，请检查配置目录。"
          : "操作失败，请检查名称是否重复及系统凭据库是否可用",
      );
    } finally {
      setBusy(false);
    }
  };
  useEffect(() => {
    void update("list");
  }, []);
  const visible = rows.filter((c) =>
    (c.name + " " + c.description).toLowerCase().includes(query.trim().toLowerCase()),
  );
  const edit = (row?: Entry) => {
    select(row);
    setView("edit");
  };
  return (
    <div className="cred-manager">
      {view === "list" ? (
        <>
          <div className="cred-inline">
            <input
              className="field"
              aria-label="搜索密码"
              placeholder="搜索密码名称或说明"
              value={query}
              onChange={(e) => setQuery(e.target.value)}
            />
            <button className="btn btn--primary" disabled={busy} onClick={() => edit()}>
              <IconPlus /> 添加密码
            </button>
          </div>
          <div className="cred-list">
            {visible.map((c) => (
              <button
                key={c.id}
                className="cred-entry"
                disabled={busy}
                onClick={() => edit(c)}
                aria-label={"编辑 " + c.name}
              >
                <span>
                  <bdi>{c.name}</bdi>
                  {c.description && <small>{c.description}</small>}
                </span>
                <span className="cred-policy" data-auto={!c.require_confirmation}>
                  {c.purposes && !c.purposes.includes("interactive") ? "仅 SSH" : c.require_confirmation ? "每次确认" : "免确认"}
                </span>
                <IconChevronRight />
              </button>
            ))}
            {!visible.length && (
              <div className="cred-empty">
                {busy ? "正在读取…" : rows.length ? "没有匹配的密码" : "还没有保存密码"}
              </div>
            )}
          </div>
          <p role="status" className="cred-status">
            {message || "共 " + visible.length + " 项"}
          </p>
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
        <fieldset disabled={busy} className="cred-fields">
          <div className="dialog__sub">{id ? "编辑密码" : "添加密码"}</div>
          <ConfigRow label="名称">
            <input
              autoFocus
              className="field"
              aria-label="密码名称"
              value={name}
              maxLength={42}
              placeholder="名称，例如 esg-enable"
              onChange={(e) => setName(e.target.value)}
            />
          </ConfigRow>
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
              value={secret}
              placeholder={id ? "留空保留原密码" : "输入密码"}
              onChange={(e) => setSecret(e.target.value)}
            />
          </ConfigRow>
          <p className="dialog__hint">允许交互式代填后，Agent 可见名称和说明。请勿在其中填写密码。</p>
          <hr className="dialog__divider" />
          <ConfigRow label="允许用途">
            <div>
              {(Object.keys(labelsByPurpose) as Purpose[]).map(p => (
                <label className="dlg-settings__check" key={p}>
                  <input type="checkbox" checked={purposes.includes(p)} disabled={usage.some(([, used]) => used === p)}
                    onChange={e => setPurposes(e.target.checked ? [...purposes, p] : purposes.filter(x => x !== p))} />
                  {labelsByPurpose[p]}
                </label>
              ))}
            </div>
          </ConfigRow>
          {!!usage.length && <ConfigRow label="设备引用"><div>
            {usage.map(([, p, host], i) => <div key={i}>{host} · {labelsByPurpose[p]}</div>)}
            <p className="dialog__hint">如需删除或关闭已引用的用途，请先在设备中解除引用。</p>
          </div></ConfigRow>}
          {purposes.includes("interactive") && <ConfigRow label="代填授权">
            <div>
              <Confirmation value={confirm} change={setConfirm} />
            </div>
          </ConfigRow>}
          {message && <p role="alert">{message}</p>}
          <div className="btn-row">
            {id && (
              <button
                className="btn btn--danger cred-remove" disabled={usage.length > 0}
                onClick={() => {
                  setSecret("");
                  setMessage("");
                  setView("delete");
                }}
              >
                <IconTrash /> 删除
              </button>
            )}
            <button className="btn btn--ghost" onClick={back}>
              取消
            </button>
            <button
              className="btn btn--primary"
              disabled={!purposes.length || (!id && !secret) || !name.trim()}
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
