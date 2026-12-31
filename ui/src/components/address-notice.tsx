import { useRef, useState } from "react";
import type { AddressNotice } from "../types";
import { IconAlert, IconCheck } from "../icons";
import { useDialogA11y, useDialogKeys } from "./primitives";

const ipv4 = /^(?:\d{1,3}\.){3}\d{1,3}$/;
function ChangedIp({ host, ip }: { host: string; ip: string }) {
  const old = host.split(".");
  if (!ipv4.test(host)) return <strong>{ip}</strong>;
  return <strong>{ip.split(".").map((part, i) =>
    <span key={i}>{i > 0 && "."}{part === old[i] ? part : <mark>{part}</mark>}</span>)}</strong>;
}

/** 成功提示不抢终端焦点。选择保留原地址不会提交任何改动。 */
export function RecoveredAddress({ notice, label, expires, onSave, onDismiss }: {
  notice: AddressNotice;
  label: string;
  expires?: number;
  onSave: (id: string, token: string) => Promise<void>;
  onDismiss: () => void;
}) {
  const [saving, setSaving] = useState(false);
  const [error, setError] = useState("");
  const { id, host, used, saveToken } = notice;
  if (notice.kind !== "ssh" || !used || !saveToken) return null;
  const save = async () => {
    if (saving) return;
    setSaving(true);
    setError("");
    try {
      await onSave(id, saveToken);
      onDismiss();
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
      setSaving(false);
    }
  };
  return <aside className="toast recovered-address" aria-label="已找回 SSH 地址">
    <div className="recovery-title" role="status"><IconCheck /> SSH 已通过新 IP 连接</div>
    <strong className="recovery-label">{label}</strong>
    <dl className="address-diff">
      <dt>原地址</dt><dd>{host}</dd>
      <dt>本次连接</dt><dd><ChangedIp host={host} ip={used} /></dd>
    </dl>
    <div className="recovery-hint">
      {!ipv4.test(host) && "保存后将直接使用 IP，不再解析原主机名。"}
      保存会登记已核验的主机指纹，不会中断当前终端。
    </div>
    {error && <div role="alert">保存失败：{error}</div>}
    <div className="btn-row">
      {expires && <small title="本次快捷保存的有效期为 5 分钟">
        {new Date(expires).toLocaleTimeString([], { hour12: false })} 前可保存
      </small>}
      <button type="button" data-own-enter className="btn btn--ghost" disabled={saving} onClick={onDismiss}>暂不更新</button>
      <button type="button" data-own-enter className="btn btn--primary" disabled={saving} onClick={() => void save()}>
        {saving ? "保存中…" : error ? "重试保存" : "更新并保存"}
      </button>
    </div>
  </aside>;
}

const usable = (ip: AddressNotice["candidates"][number]) => ip.reachable && !ip.ambiguous;
const describe = (c: AddressNotice["candidates"][number]) =>
  `${c.source === "arp" ? "ARP 扫描" : "邻居表"} ${new Date(c.observedAt * 1000).toLocaleTimeString()}`
  + (c.ambiguous ? " · 归属不明" : !c.reachable ? " · 缓存未确认" : "");

/** 换址提示：绑定 MAC 的连接原地址不可达。后端只会在"SSH 且唯一候选、主机指纹与原
 *  信任记录一致"时自动重连；其余情况都列出找到的新地址，由用户核对后选择——远程服务
 *  的连接身份就是 URL 里的主机，不自动切换。相同 MAC 不能证明每个地址都提供同一服务。 */
export function AddressNoticeDialog({ notice, label, onConnectOnce, onUse, onIgnore, fixedReason }: {
  notice: AddressNotice;
  /** 设备展示名。 */
  label: string;
  /** SSH 专有：下一次连接临时改拨选定地址，不修改配置。不传则不提供。 */
  onConnectOnce?: (ip: string) => void;
  /** 核对后修改连接的目标地址（走原有的目标变更校验与保存流程）。 */
  onUse?: (ip: string) => void | Promise<void>;
  /** 关闭提示。远程服务同时保持断开，不再自动重试。 */
  onIgnore: () => void;
  /** 目标地址不在这里决定（如来自本机 SSH Config）：只展示找到的地址，说明去哪里改。 */
  fixedReason?: string;
}) {
  const [pending, setPending] = useState<string>();
  const [failure, setFailure] = useState<{ ip: string; message: string }>();
  useDialogKeys({ onClose: () => { if (!pending) onIgnore(); } });
  const dialogRef = useRef<HTMLDivElement>(null);
  useDialogA11y(dialogRef);
  const { candidates } = notice;
  const remote = notice.kind === "remote";
  const once = !remote && !fixedReason ? onConnectOnce : undefined;
  const change = !fixedReason ? onUse : undefined;
  const apply = async (ip: string) => {
    if (!change || pending) return;
    setPending(ip);
    setFailure(undefined);
    try { await change(ip); }
    catch (e) { setFailure({ ip, message: e instanceof Error ? e.message : String(e) }); }
    finally { setPending(undefined); }
  };
  const action = remote ? "更新地址并重连" : "编辑连接地址";
  return (
    <div className="dialog-overlay">
      <div ref={dialogRef} role="alertdialog" aria-modal="true" aria-label="设备地址已变化"
        className="dialog address-notice" onClick={(e) => e.stopPropagation()}>
        <h3 className="dialog__title"><IconAlert /> 设备地址已变化？</h3>
        <div className="dialog__sub">{label}</div>
        <p className="dialog__hint">
          配置的地址 <strong>{notice.host}</strong> 无法连接。{notice.reason}
        </p>
        {candidates.length > 0 ? (
          <>
            <p className="dialog__hint">以下地址匹配绑定的 MAC，请先核对设备身份。</p>
            {candidates.map((c) => (
              <div className="address-choice" key={c.interface + "/" + c.ip}>
                <div>
                  <ChangedIp host={notice.host} ip={c.ip} />
                  <div className="recovery-hint">{describe(c)} · 接口 {c.interface}</div>
                </div>
                <div className="address-actions">
                  {once && usable(c) && (
                    <button data-own-enter type="button" className="btn btn--ghost"
                      title="只对下一次同类操作的连接生效，不修改配置"
                      onClick={() => once(c.ip)}>连接一次</button>
                  )}
                  {change && usable(c) && (
                    <button data-own-enter type="button" className="btn btn--primary" disabled={!!pending}
                      title={remote ? "保存新地址并尝试重新连接" : "打开编辑表单，保存后生效"}
                      onClick={() => void apply(c.ip)}>{pending === c.ip ? "保存中…" : action}</button>
                  )}
                </div>
                {failure?.ip === c.ip && <div role="alert">修改地址失败：{failure.message}</div>}
              </div>
            ))}
          </>
        ) : (
          <p className="dialog__hint">没有找到绑定 MAC 的其它地址。请核对 MAC 绑定。</p>
        )}
        {fixedReason && <p className="dialog__hint">{fixedReason}</p>}
        {(once || change) && candidates.some(usable) && (
          <p className="dialog__hint">
            {once && "「连接一次」只对下一次同类操作生效，不修改配置。"}
            {change && (remote ? "更新后将立即保存新地址并尝试重新连接。" : "编辑时会填入新地址，保存后生效。")}
          </p>
        )}
        {remote && <p className="dialog__hint">选择「保持断开」或按 Esc 将停止自动重试，之后可手动重连。</p>}
        <div className="btn-row">
          <button type="button" className="btn btn--ghost" disabled={!!pending} onClick={onIgnore}>{remote ? "保持断开" : "关闭"}</button>
        </div>
      </div>
    </div>
  );
}
