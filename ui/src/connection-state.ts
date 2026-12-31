import { useEffect, useRef, useState } from "react";
import type { RemoteDevice } from "./types";

export interface ConnectionState {
  label: string;
  tone: "idle" | "busy" | "ok" | "fail";
  message?: string;
}

export function sshState(active: number, opening = false, failure?: string): ConnectionState {
  if (active) return { label: `已连接 · ${active} 个会话`, tone: "ok" };
  if (opening) return { label: "连接中…", tone: "busy" };
  if (failure) return { label: "连接失败", tone: "fail", message: failure };
  return { label: "未连接", tone: "idle" };
}

export function needsCode(dev: RemoteDevice) {
  return (dev.securePort !== undefined && !dev.tlsOnly) || !!dev.verifyHttp;
}

function endpoint(dev: RemoteDevice) {
  return JSON.stringify([dev.host, dev.port, dev.securePort, !!dev.tlsOnly, !!dev.verifyHttp]);
}

interface Operation {
  endpoint: string;
  target: boolean;
  deadline: number;
  error?: string;
}

export function serviceState(dev: RemoteDevice, online?: boolean, op?: Operation): ConnectionState {
  if (op && op.endpoint === endpoint(dev) && online !== op.target) {
    if (!op.error) return { label: op.target ? "连接中…" : "断开中…", tone: "busy" };
    return { label: online ? "已连接" : "未连接", tone: online ? "ok" : "idle", message: op.error };
  }
  if (online) return { label: "已连接", tone: "ok" };
  if (online === undefined) return { label: "状态待确认", tone: "idle" };
  return { label: needsCode(dev) ? "待验证" : "未连接", tone: "idle" };
}

// IPC 成功只说明命令已受理。等设备快照确认，超时也不推断后台已停止重试。
export function useServiceActions(remotes: RemoteDevice[], online: Record<string, boolean | undefined>,
  notify: (ok: boolean, text: string) => void) {
  const [ops, setOps] = useState(new Map<string, Operation>());
  const current = useRef(ops);
  function write(id: string, op?: Operation) {
    const next = new Map(current.current);
    if (op) next.set(id, op);
    else next.delete(id);
    current.current = next;
    setOps(next);
  }
  function run(dev: RemoteDevice, target: boolean, request?: () => Promise<unknown>) {
    const old = current.current.get(dev.id);
    if (old && !old.error) return;
    const op = { target, endpoint: endpoint(dev), deadline: Date.now() + 15000 };
    write(dev.id, op);
    void request?.().catch(e => {
      if (current.current.get(dev.id) !== op) return;
      const error = (target ? "连接请求失败：" : "断开请求失败：") + String(e);
      write(dev.id, { ...op, error });
      notify(false, (dev.nickname || dev.host) + " · " + error);
    });
  }
  useEffect(() => {
    const timers: number[] = [];
    for (const [id, op] of ops) {
      if (current.current.get(id) !== op) continue;
      const dev = remotes.find(d => d.id === id && endpoint(d) === op.endpoint);
      if (!dev || online[id] === op.target) {
        write(id);
        if (dev && !op.error) notify(true, (dev.nickname || dev.host) + (op.target ? " 已连接" : " 已断开"));
      } else if (!op.error) {
        timers.push(window.setTimeout(() => {
          if (current.current.get(id) !== op) return;
          const error = op.target ? "尚未确认连接，请检查服务和地址。" : "尚未确认断开，请检查服务状态。";
          write(id, { ...op, error });
          notify(false, (dev.nickname || dev.host) + " · " + error);
        }, Math.max(0, op.deadline - Date.now())));
      }
    }
    return () => timers.forEach(id => window.clearTimeout(id));
  }, [ops, remotes, online, notify]);
  return { run, state: (dev: RemoteDevice) => serviceState(dev, online[dev.id], ops.get(dev.id)) };
}
