// @vitest-environment happy-dom
import { act, useState } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { Channel } from "@tauri-apps/api/core";
import { DetailMac, MacBinding, validMac } from "./mac-binding";
import { tauriInvoke } from "../lib";

vi.mock("../lib", () => ({ tauriInvoke: vi.fn() }));
// 扫描进度经 IPC Channel 回推:这里只保留回调,由测试按需触发。工厂在 import 之前求值,
// 所以用工厂内的局部类,不引用模块顶部的 Channel。
vi.mock("@tauri-apps/api/core", () => {
  class MockChannel {
    static latest: { onmessage: (progress: unknown) => void } | undefined;
    onmessage: (progress: unknown) => void;
    constructor(onmessage: (progress: unknown) => void) {
      this.onmessage = onmessage;
      MockChannel.latest = this;
    }
  }
  return { Channel: MockChannel };
});
const mac = "02:00:00:00:00:11";
const host = "192.0.2.1";
const candidate = (n: number, patch: Record<string, unknown> = {}) => ({
  ip: "192.0.2." + n, interface: 2, reachable: true, ambiguous: false, source: "neighbor", observedAt: 100, ...patch,
});
const result = { mac, readAt: 100, candidates: [2, 3, 4, 5].map(n => candidate(n, {
  reachable: n !== 4, ambiguous: n === 5,
})) };
const scope = [
  { interface: 9, address: "192.0.2.1", prefix: 24, name: "以太网", hosts: 254 },
  { interface: 7, address: "169.254.8.9", prefix: 16, name: "Tailscale", hosts: 0, skipped: "链路本地地址，未获取到网络配置" },
];
let node: HTMLDivElement;
let root: Root;
beforeEach(() => {
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  node = document.createElement("div");
  root = createRoot(node);
  vi.mocked(tauriInvoke).mockImplementation(async (command: string) => {
    if (command === "device_scan_scope") return scope;
    throw new Error("unexpected " + command);
  });
});
afterEach(() => {
  act(() => root.unmount());
  vi.resetAllMocks();
  vi.unstubAllGlobals();
});

const button = (text: string) => [...node.querySelectorAll("button")].find((b) => b.textContent === text)!;
const click = (target: Element) => act(async () => target.dispatchEvent(new MouseEvent("click", { bubbles: true })));
const progress = (value: unknown) =>
  act(async () => { (Channel as unknown as { latest?: { onmessage(p: unknown): void } }).latest?.onmessage(value); });
const scanArgs = () => vi.mocked(tauriInvoke).mock.calls.filter(([command]) => command === "device_neighbor_scan").map(([, args]) => args);

const detail = (value?: string) => <DetailMac host={host} mac={value}
  copyBtn={(_, text) => <button>复制 {text}</button>} />;

it("only reads the bound MAC on demand and offers copies for confirmed, unambiguous addresses", async () => {
  act(() => root.render(detail()));
  expect(node.textContent).toContain("未绑定");
  expect(button("查找 IP")).toBeUndefined();
  act(() => root.render(detail(mac)));
  expect(button("复制 " + mac)).toBeTruthy();
  expect(tauriInvoke).not.toHaveBeenCalled();
  vi.mocked(tauriInvoke).mockResolvedValueOnce({ ...result, candidates: [candidate(1), ...result.candidates] });
  await click(button("查找 IP"));
  expect(tauriInvoke).toHaveBeenCalledExactlyOnceWith("device_neighbor_lookup", { mac });
  expect(node.textContent).toContain("当前配置");
  expect(node.textContent).toContain("缓存未确认");
  expect(node.textContent).toContain("归属不明");
  expect(button("复制 192.0.2.2")).toBeTruthy();
  expect(button("复制 192.0.2.4")).toBeUndefined();
  expect(button("复制 192.0.2.5")).toBeUndefined();
});

it("allows retry after an error and distinguishes empty records from offline status", async () => {
  act(() => root.render(detail(mac)));
  vi.mocked(tauriInvoke).mockRejectedValueOnce("无法读取").mockResolvedValueOnce({ ...result, candidates: [] });
  await click(button("查找 IP"));
  expect(node.textContent).toContain("查询失败");
  await click(button("查找 IP"));
  expect(node.textContent).not.toContain("查询失败");
  expect(node.textContent).toContain("设备可能仍在线");
  expect(scanArgs()).toEqual([]);
});

it.each([true, false])("fills the draft from the live peer of a hostname (ssh=%s)", async (ssh) => {
  const connection = { id: "node", port: ssh ? 22 : 18700, ssh };
  function Editor() {
    const [value, setValue] = useState<string>();
    return <MacBinding host="node.local" connection={connection} mac={value} onChange={setValue} />;
  }
  vi.mocked(tauriInvoke).mockResolvedValue({ ip: "192.0.2.44", mac });
  act(() => root.render(<Editor />));
  expect(tauriInvoke).not.toHaveBeenCalled();
  await click(button("绑定当前设备"));
  expect(tauriInvoke).toHaveBeenCalledExactlyOnceWith("device_online_binding", { ...connection, host: "node.local" });
  expect(node.querySelector("input")?.value).toBe(mac);
  expect(node.textContent).toContain("192.0.2.44");
  expect(node.textContent).toContain("保存后生效");
  expect(button("绑定当前设备")).toBeUndefined();
});

it("does not fill an offline target or reuse a reply after switching devices", async () => {
  const connection = { id: "node", port: 22, ssh: true };
  const change = vi.fn();
  vi.mocked(tauriInvoke).mockRejectedValueOnce("未找到在线会话");
  act(() => root.render(<MacBinding host={host} connection={connection} onChange={change} />));
  await click(button("绑定当前设备"));
  expect(node.textContent).toContain("未找到在线会话");
  let finish!: (value: { ip: string; mac: string }) => void;
  vi.mocked(tauriInvoke).mockReturnValueOnce(new Promise(resolve => { finish = resolve; }));
  await click(button("绑定当前设备"));
  act(() => root.render(<MacBinding host={host} connection={{ ...connection, id: "other" }} onChange={change} />));
  await act(async () => finish({ ip: host, mac }));
  expect(change).not.toHaveBeenCalled();
  act(() => root.render(<MacBinding host={host} onChange={change} />));
  expect(button("绑定当前设备")).toBeUndefined();
});

it("allows clearing a binding and rejects invalid addresses", () => {
  expect(validMac(undefined)).toBe(true);
  expect(validMac(mac)).toBe(true);
  expect(validMac("02-aa-00-00-00-01")).toBe(true);
  for (const invalid of ["00:00:00:00:00:00","01:00:00:00:00:00","aa:bb","02:00:00:00:00:gg"])
    expect(validMac(invalid)).toBe(false);
});

it("does not choose between IPs, and disables unconfirmed and ambiguous results", async () => {
  const select = vi.fn();
  vi.mocked(tauriInvoke).mockResolvedValue(result);
  act(() => root.render(<MacBinding host={host} mac={mac} onChange={vi.fn()} onSelect={select} />));
  expect(tauriInvoke).not.toHaveBeenCalled();
  await click(button("查找 IP"));
  expect(tauriInvoke).toHaveBeenCalledWith("device_neighbor_lookup", { mac });
  expect(select).not.toHaveBeenCalled();
  const fill = [...node.querySelectorAll("button")].filter((b) => b.textContent === "填入地址");
  expect(fill).toHaveLength(2); // 缓存未确认(.4)与归属不明(.5)不给填入
  for (const row of result.candidates) expect(node.textContent).toContain(row.ip);
  await click(fill[1]);
  expect(select).toHaveBeenCalledWith("192.0.2.3");
});

it("ignores a late lookup when the target changes", async () => {
  const change = vi.fn();
  let finish!: (value: typeof result) => void;
  vi.mocked(tauriInvoke).mockReturnValue(new Promise(resolve => { finish = resolve; }));
  act(() => root.render(<MacBinding host={host} onChange={change} />));
  await click(button("获取 MAC"));
  expect(tauriInvoke).toHaveBeenCalledWith("device_neighbor_lookup", { peer: host });
  act(() => root.render(<MacBinding host="node.local" onChange={change} />));
  await act(async () => finish(result));
  expect(change).not.toHaveBeenCalled();
  expect(button("获取 MAC").disabled).toBe(true);
});

it.each([true, false])("only suggests available actions when IP lookup misses (existing=%s)", async existing => {
  vi.mocked(tauriInvoke).mockResolvedValueOnce({ candidates: [] });
  const connection = existing ? { id: "node", port: 22, ssh: true } : undefined;
  act(() => root.render(<MacBinding host={host} connection={connection} onChange={vi.fn()} />));
  await click(button("获取 MAC"));
  const hint = node.querySelector('[role="status"]')!.textContent!;
  expect(hint).toContain("手动填写");
  expect(hint).not.toContain("扫描");
  expect(hint.includes("绑定当前设备")).toBe(existing);
});

it("distinguishes an empty cache from a failed read", async () => {
  vi.mocked(tauriInvoke).mockResolvedValueOnce({ candidates: [] }).mockRejectedValueOnce("读取失败");
  act(() => root.render(<MacBinding host={host} mac={mac} onChange={vi.fn()} />));
  await click(button("查找 IP"));
  expect(node.textContent).toContain("没有可用记录");
  await click(button("查找 IP"));
  expect(node.textContent).toContain("读取失败");
});

async function preview() {
  await click(button("查找 IP"));
  await click(button("手动扫描…"));
}
async function confirmNetwork() {
  await act(async () => node.querySelector<HTMLInputElement>('input[type="radio"]')!.click());
  await click(button("扫描所选网段（254 个地址）"));
}

it("requires an explicit single selection even on repeat and never scans from lookup", async () => {
  const networks = [...scope, { interface: 3, address: "198.51.100.134", prefix: 25, name: "Wi-Fi", hosts: 125 }];
  vi.mocked(tauriInvoke).mockImplementation(async cmd => {
    if (cmd === "device_neighbor_lookup") return result;
    if (cmd === "device_scan_scope") return networks;
    throw "本机网络已变化，请重新选择网段并确认。";
  });
  act(() => root.render(<MacBinding host={host} mac={mac} onChange={vi.fn()} />));
  expect(button("手动扫描…")).toBeUndefined();
  expect(tauriInvoke).not.toHaveBeenCalled();
  await preview();
  const radios = node.querySelectorAll<HTMLInputElement>('input[type="radio"]');
  expect(button("扫描所选网段").disabled).toBe(true);
  expect(radios[1].disabled).toBe(true);
  expect(node.textContent).toContain("198.51.100.128/25");
  await act(async () => radios[0].click());
  await act(async () => radios[2].click());
  expect(radios[0].checked).toBe(false);
  expect(scanArgs()).toHaveLength(0);
  await click(button("扫描所选网段（125 个地址）"));
  expect(scanArgs()).toEqual([{ mac, selected: 2, preview: networks, onProgress: expect.anything() }]);
  expect(node.textContent).toContain("本机网络已变化");
  await click(button("手动扫描…"));
  expect(button("扫描所选网段").disabled).toBe(true);
  expect(scanArgs()).toHaveLength(1);
});

it("shows the network scope first and scans only after confirmation", async () => {
  let finish!: (value: unknown) => void;
  vi.mocked(tauriInvoke).mockImplementation(async (command: string) => {
    if (command === "device_neighbor_lookup") return { candidates: [] };
    if (command === "device_scan_scope") return scope;
    if (command === "device_neighbor_scan") return new Promise(resolve => { finish = resolve; });
    throw new Error("unexpected " + command);
  });
  act(() => root.render(<MacBinding host={host} mac={mac} onChange={vi.fn()} />));
  await preview();
  expect(tauriInvoke).toHaveBeenCalledWith("device_scan_scope");
  expect(scanArgs()).toHaveLength(0); // 先看范围,不发包
  expect(node.textContent).toContain("以太网 · 192.0.2.0/24");
  expect(node.textContent).toContain("254 个地址");
  expect(node.textContent).toContain("链路本地地址，未获取到网络配置");
  expect(button("查找 IP").disabled).toBe(true); // 范围确认期间不做别的查询

  await confirmNetwork();
  expect(scanArgs()).toEqual([{ mac, selected: 0, preview: scope, onProgress: expect.anything() }]);
  expect(node.textContent).toContain("扫描中… 已探测 0/254");
  expect(node.textContent).not.toContain("192.0.2.1/24"); // 进行中不展示半截结果
  await progress({ sent: 128, total: 254, waitMs: 0 });
  expect(node.textContent).toContain("已探测 128/254");
  await progress({ sent: 254, total: 254, waitMs: 5300 });
  expect(node.textContent).toContain("等待应答 6 秒");

  await act(async () => finish({ status: "completed", scope, lookup: {
    readAt: 200, candidates: [candidate(42, { source: "arp", observedAt: 199 })],
  } }));
  expect(node.textContent).toContain("发现结果");
  expect(node.textContent).toContain("192.0.2.42");
  expect(node.textContent).toContain("ARP 扫描");
  expect(button("手动扫描…").disabled).toBe(false); // 结束后可再次发起
});

it("keeps the scope step cancellable and refuses to start when nothing can be scanned", async () => {
  vi.mocked(tauriInvoke).mockImplementation(async (command: string) =>
    command === "device_scan_scope" ? scope.slice(1) : { candidates: [] });
  act(() => root.render(<MacBinding host={host} mac={mac} onChange={vi.fn()} />));
  await preview();
  expect(button("扫描所选网段").disabled).toBe(true);
  await click(button("取消"));
  expect(node.textContent).not.toContain("扫描所选网段");
  expect(scanArgs()).toHaveLength(0);
});

it("separates no match, cancelled, unsupported and failed scans", async () => {
  const outcomes: [unknown, string][] = [
    [{ status: "completed", scope, lookup: { readAt: 1, candidates: [] } }, "未发现匹配地址"],
    [{ status: "cancelled", scope, lookup: { readAt: 1, candidates: [] } }, "已取消"],
    [{ status: "unsupported", scope: scope.slice(1), lookup: { readAt: 1, candidates: [] } }, "当前网络不支持主动扫描：链路本地地址"],
    ["boom", "发现失败：boom"],
  ];
  for (const [outcome, text] of outcomes) {
    vi.mocked(tauriInvoke).mockImplementation(async (command: string) => {
      if (command === "device_neighbor_lookup") return { candidates: [] };
      if (command === "device_scan_scope") return scope;
      if (command === "device_neighbor_scan") {
        if (typeof outcome === "string") throw outcome;
        return outcome;
      }
      throw new Error("unexpected " + command);
    });
    await act(async () => root.render(<MacBinding host={host} mac={mac} onChange={vi.fn()} />));
    await preview();
    await confirmNetwork();
    expect(node.textContent).toContain(text);
    expect(node.textContent).not.toContain("扫描中");
  }
});

it("cancels a running scan on request and ignores whatever comes back late", async () => {
  let finish!: (value: unknown) => void;
  vi.mocked(tauriInvoke).mockImplementation(async (command: string) => {
    if (command === "device_neighbor_lookup") return { candidates: [] };
    if (command === "device_scan_scope") return scope;
    if (command === "device_neighbor_scan") return new Promise(resolve => { finish = resolve; });
    if (command === "device_neighbor_scan_cancel") return undefined;
    throw new Error("unexpected " + command);
  });
  act(() => root.render(<MacBinding host={host} mac={mac} onChange={vi.fn()} />));
  await preview();
  await confirmNetwork();
  expect(button("取消")).toBeDefined();
  await click(button("取消"));
  expect(tauriInvoke).toHaveBeenCalledWith("device_neighbor_scan_cancel");
  const found = { status: "completed", scope, lookup: { readAt: 1, candidates: [candidate(42)] } };
  await act(async () => finish(found)); // 用户已取消:即便后端晚到的是完整结果也不采用
  expect(node.textContent).not.toContain("192.0.2.42");
  expect(button("手动扫描…").disabled).toBe(false);
});

it("cancels the scan when the binding or target changes, or the panel closes", async () => {
  const finish: Array<(value: unknown) => void> = [];
  vi.mocked(tauriInvoke).mockImplementation(async (command: string) => {
    if (command === "device_neighbor_lookup") return { candidates: [] };
    if (command === "device_scan_scope") return scope;
    if (command === "device_neighbor_scan") return new Promise(resolve => { finish.push(resolve); });
    if (command === "device_neighbor_scan_cancel") return undefined;
    throw new Error("unexpected " + command);
  });
  const found = { status: "completed", scope, lookup: { readAt: 1, candidates: [candidate(42)] } };
  act(() => root.render(<MacBinding host={host} mac={mac} onChange={vi.fn()} />));
  await preview();
  await confirmNetwork();
  // 改绑到另一台设备:旧扫描的探测不应继续,结果也不属于新目标
  act(() => root.render(<MacBinding host="192.0.2.9" mac={mac} onChange={vi.fn()} />));
  expect(tauriInvoke).toHaveBeenCalledWith("device_neighbor_scan_cancel");
  await act(async () => finish[0](found));
  expect(node.textContent).not.toContain("192.0.2.42");

  await preview();
  await confirmNetwork();
  await act(async () => root.render(<MacBinding host="192.0.2.9" onChange={vi.fn()} />)); // 解绑
  expect(tauriInvoke).toHaveBeenCalledWith("device_neighbor_scan_cancel");
  await act(async () => finish[1](found));
  expect(node.querySelector('input[aria-label="MAC 地址"]')!.getAttribute("value") ?? "").toBe("");
  expect(node.textContent).not.toContain("192.0.2.42");

  await act(async () => root.render(<MacBinding host="192.0.2.9" mac={mac} onChange={vi.fn()} />));
  await preview();
  await confirmNetwork();
  const cancels = () => vi.mocked(tauriInvoke).mock.calls.filter(([command]) => command === "device_neighbor_scan_cancel").length;
  const before = cancels();
  act(() => root.unmount()); // 对话框关闭
  expect(cancels()).toBe(before + 1);
  root = createRoot(node = document.createElement("div")); // afterEach 仍会 unmount
});
