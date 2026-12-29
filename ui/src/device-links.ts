import { useCallback, useEffect, useRef, useState } from "react";
import { tauriInvoke } from "./lib";
import type { RemoteDevice, SshHost } from "./types";

export type ConnectionKey = `ssh:${string}` | `service:${string}`;
export type DeviceLink = { id: string; name: string; primaryHost?: string; alternateHosts?: string[]; members: ConnectionKey[] };
export type DeviceConnection = { key: ConnectionKey; name: string; address: string } & (
  | { kind: "ssh"; source: SshHost }
  | { kind: "service"; source: RemoteDevice }
);
export type ManagedDevice = { name: string; link?: DeviceLink; connections: DeviceConnection[] };

function normalized(host: string) {
  const value = host.trim().toLowerCase().replace(/\.$/, "");
  if (value.includes(":")) {
    try { return new URL("http://[" + value + "]").hostname; } catch { /* compare literally */ }
  }
  return value;
}

export function primary(d: ManagedDevice) {
  return d.link?.primaryHost ?? d.connections[0].source.host;
}

export function registered(d: ManagedDevice, host: string) {
  return [primary(d), ...d.link?.alternateHosts ?? []].some(h => normalized(h) === normalized(host));
}

export function pending(d: ManagedDevice) {
  return !!d.link && ((!d.link.primaryHost && d.link.members.length > 1) ||
    d.connections.some(c => !registered(d, c.source.host)));
}

export function confirmDevice(d: ManagedDevice, keep: DeviceConnection[]): DeviceLink {
  if (!d.link || !keep.length || keep.filter(c => c.kind === "service").length > 1 ||
      d.connections.length !== d.link.members.length) throw new Error("请核对所有连接，最多保留一个远程服务");
  const addresses = [...new Map(keep.map(c => [normalized(c.source.host), c.source.host])).values()];
  return { ...d.link, members: keep.map(c => c.key), primaryHost: addresses[0], alternateHosts: addresses.slice(1) };
}

// Unlinked connections are implicit devices. Address equality never implies ownership.
export function inventory(hosts: SshHost[], remotes: RemoteDevice[], links: DeviceLink[]): ManagedDevice[] {
  const all: DeviceConnection[] = [
    ...hosts.map((h): DeviceConnection => ({
      key: `ssh:${h.id}`, kind: "ssh", source: h, name: h.nickname?.trim() || `${h.username}@${h.host}`,
      address: `${h.username}@${h.host}:${h.port}`,
    })),
    ...remotes.map((r): DeviceConnection => ({
      key: `service:${r.id}`, kind: "service", source: r, name: r.nickname?.trim() || `${r.host}:${r.port}`,
      address: `${r.host}:${r.port}`,
    })),
  ];
  const owners = new Map(links.flatMap(link => link.members.map(key => [key, link] as const)));
  const devices = new Map<string, ManagedDevice>();
  for (const c of all) {
    const link = owners.get(c.key);
    const id = link?.id ?? c.key;
    const device = devices.get(id) ?? { link, name: link?.name ?? c.name, connections: [] as DeviceConnection[] };
    device.connections.push(c);
    devices.set(id, device);
  }
  return [...devices.values()];
}

export function withoutMember(links: DeviceLink[], key: ConnectionKey) {
  return links.map(d => ({ ...d, members: d.members.filter(k => k !== key) })).filter(d => d.members.length);
}

// Keep temporarily unavailable connections in the file. Only explicit changes remove references.
export function associate(links: DeviceLink[], device: ManagedDevice, name: string, add?: ConnectionKey, host?: string) {
  const current = links.find(d => d.id === device.link?.id);
  const members = current?.members ?? device.connections.map(c => c.key);
  if (pending(device)) throw new Error("请先核对设备归属");
  if (add?.startsWith("service:") && members.some(k => k.startsWith("service:"))) throw new Error("此设备已有远程服务");
  if (host && !registered(device, host)) throw new Error("请先添加同机地址，其他主机请单独建设备");
  const next: DeviceLink = {
    primaryHost: primary(device), alternateHosts: current?.alternateHosts ?? [],
    id: device.link?.id ?? crypto.randomUUID(), name: name.trim(),
    members: add ? [...members, add] : members,
  };
  const rest = add ? withoutMember(links, add) : links;
  return [...rest.filter(d => d.id !== next.id), next];
}

export function rekeyServices(links: DeviceLink[], renamed: Map<string, string>): DeviceLink[] {
  return links.map(d => ({ ...d, members: d.members.map((key): ConnectionKey => {
    const id = key.startsWith("service:") && renamed.get(key.slice(8));
    return id ? `service:${id}` : key;
  }) }));
}

export type UpdateLinks = (change: (links: DeviceLink[]) => DeviceLink[]) => Promise<void>;

// Keep writes ordered with the initial load and handshake-driven service ID changes.
export function useDeviceLinks(local: boolean, report: (message: string) => void) {
  const [links, setLinks] = useState<DeviceLink[]>([]);
  const [problem, setProblem] = useState("");
  const current = useRef<DeviceLink[] | undefined>(undefined);
  const queue = useRef(Promise.resolve());
  const adopted = useRef(new Map<string, string>());
  useEffect(() => {
    if (!local) return;
    queue.current = queue.current.then(async () => {
      try {
        const loaded = await tauriInvoke<DeviceLink[]>("load_device_links");
        current.current = loaded;
        setLinks(loaded);
      } catch (e) {
        setProblem(String(e));
        report(String(e));
      }
    });
  }, [local, report]);
  const update = useCallback<UpdateLinks>((change) => {
    const task = queue.current.then(async () => {
      if (!current.current) throw new Error("设备关联不可用，请检查 device-links.json");
      const next = rekeyServices(change(current.current), adopted.current);
      if (JSON.stringify(next) === JSON.stringify(current.current)) return;
      await tauriInvoke("save_device_links", { devices: next });
      current.current = next;
      setLinks(next);
    });
    queue.current = task.catch(() => {});
    return task;
  }, []);
  const adopt = useCallback((renamed: Map<string, string>) => {
    // A handshake can finish while an editor still references the provisional ID.
    for (const [from, to] of renamed) {
      for (const [old, id] of adopted.current) if (id === from) adopted.current.set(old, to);
      adopted.current.set(from, to);
    }
    return update(list => list);
  }, [update]);
  return { links, problem, update, adopt };
}
