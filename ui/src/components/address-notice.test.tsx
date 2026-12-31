// @vitest-environment happy-dom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { AddressNoticeDialog, RecoveredAddress } from "./address-notice";
import type { AddressNotice } from "../types";

type Candidate = AddressNotice["candidates"][number];
const candidate = (ip: string, patch: Partial<Candidate> = {}): Candidate => ({
  ip, interface: 9, reachable: true, ambiguous: false, source: "neighbor", observedAt: 100, ...patch,
});
const notice = (patch: Partial<AddressNotice> = {}): AddressNotice => ({
  kind: "ssh", id: "h1", origin: "session", host: "192.0.2.20", reason: "连接超时", candidates: [], ...patch,
});
let node: HTMLDivElement;
let root: Root;
beforeEach(() => {
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  node = document.createElement("div");
  root = createRoot(node);
});
afterEach(() => {
  act(() => root.unmount());
  vi.unstubAllGlobals();
});
const click = (text: string, index = 0) => act(async () => {
  const match = [...node.querySelectorAll("button")].filter((b) => b.textContent === text)[index];
  if (!match) throw new Error(`没有按钮「${text}」`);
  match.dispatchEvent(new MouseEvent("click", { bubbles: true }));
});

it("lists every new address once and lets the user choose without touching anything on its own", async () => {
  const once = vi.fn();
  const use = vi.fn();
  const ignore = vi.fn();
  act(() => root.render(<AddressNoticeDialog notice={notice({ candidates: [candidate("192.0.2.42"), candidate("192.0.2.43")] })}
    label="pi@192.0.2.20" onConnectOnce={once} onUse={use} onIgnore={ignore} />));
  expect(node.textContent).toContain("pi@192.0.2.20");
  expect(node.textContent).toContain("配置的地址 192.0.2.20 无法连接。连接超时");
  for (const ip of ["192.0.2.42", "192.0.2.43"]) {
    expect(node.textContent!.split(ip)).toHaveLength(2); // 每个地址只出现一次
    expect(node.textContent).toContain(ip);
  }
  expect(once).not.toHaveBeenCalled(); // 展示不等于选择:不自动连接
  expect(use).not.toHaveBeenCalled();
  await click("连接一次", 1);
  expect(once).toHaveBeenCalledWith("192.0.2.43");
  expect(use).not.toHaveBeenCalled();
  expect(node.textContent).toContain("保存后生效");
  await click("编辑连接地址", 0);
  expect(use).toHaveBeenCalledWith("192.0.2.42");
  await click("关闭");
  expect(ignore).toHaveBeenCalledTimes(1);
});

it("offers remote services a change of address only, never an automatic connection", async () => {
  const use = vi.fn(), ignore = vi.fn();
  act(() => root.render(<AddressNoticeDialog notice={notice({ kind: "remote", candidates: [candidate("192.0.2.42", { source: "arp" })] })}
    label="车间网关" onConnectOnce={vi.fn()} onUse={use} onIgnore={ignore} />));
  expect([...node.querySelectorAll("button")].map((b) => b.textContent)).toEqual(["更新地址并重连", "保持断开"]);
  expect(node.textContent).toContain("停止自动重试");
  await click("更新地址并重连");
  expect(use).toHaveBeenCalledWith("192.0.2.42");
  await click("保持断开");
  expect(ignore).toHaveBeenCalledOnce();
  expect(node.textContent).toContain("ARP 扫描");
  expect(node.textContent).not.toContain("连接一次");
});

it("gives no choice for unconfirmed or ambiguous addresses, and explains when there is nothing to offer", () => {
  act(() => root.render(<AddressNoticeDialog notice={notice({ candidates: [
    candidate("192.0.2.42", { reachable: false }), candidate("192.0.2.43", { ambiguous: true }),
  ] })} label="pi" onConnectOnce={vi.fn()} onUse={vi.fn()} onIgnore={vi.fn()} />));
  expect(node.textContent).toContain("缓存未确认");
  expect(node.textContent).toContain("归属不明");
  expect([...node.querySelectorAll("button")].map((b) => b.textContent)).toEqual(["关闭"]);
  act(() => root.render(<AddressNoticeDialog notice={notice({ reason: "配置地址已被其它设备占用" })}
    label="pi" onUse={vi.fn()} onIgnore={vi.fn()} />));
  expect(node.textContent).toContain("没有找到绑定 MAC 的其它地址");
  expect(node.textContent).toContain("配置地址已被其它设备占用");
});

it("only reports the addresses when the target comes from SSH Config", () => {
  act(() => root.render(<AddressNoticeDialog notice={notice({ candidates: [candidate("192.0.2.42")] })} label="lab"
    onIgnore={vi.fn()} fixedReason="该连接的目标地址由本机 SSH Config 决定，请在那里修改。" />));
  expect(node.textContent).toContain("192.0.2.42");
  expect(node.textContent).toContain("请在那里修改");
  expect([...node.querySelectorAll("button")].map((b) => b.textContent)).toEqual(["关闭"]);
});

it("shows both addresses and only saves the authenticated result after confirmation", async () => {
  const save = vi.fn().mockResolvedValue(undefined);
  const dismiss = vi.fn();
  const item = notice({ used: "192.0.2.42", saveToken: "offer-1" });
  act(() => root.render(<RecoveredAddress notice={item} label="lab" onSave={save} onDismiss={dismiss} />));
  expect(node.textContent).toContain(item.host);
  expect(node.textContent).toContain(item.used);
  expect(node.querySelector("mark")?.textContent).toBe("42");
  expect(node.textContent).not.toContain("不再解析");
  expect(save).not.toHaveBeenCalled();
  await click("暂不更新");
  expect(dismiss).toHaveBeenCalledOnce();
  expect(save).not.toHaveBeenCalled();
  await click("更新并保存");
  expect(save).toHaveBeenCalledExactlyOnceWith("h1", "offer-1");
  expect(dismiss).toHaveBeenCalledTimes(2);
});

it("keeps failed saves visible and never offers an unverified or remote address", async () => {
  const save = vi.fn().mockRejectedValue("新 IP 已登记其他主机指纹");
  const dismiss = vi.fn();
  const render = (item: AddressNotice) => act(() => root.render(
    <RecoveredAddress notice={item} label="lab" onSave={save} onDismiss={dismiss} />));
  render(notice({ used: "192.0.2.42" }));
  expect(node.querySelector("button")).toBeNull();
  render(notice({ kind: "remote", used: "192.0.2.42", saveToken: "unused" }));
  expect(node.querySelector("button")).toBeNull();
  render(notice({ used: "192.0.2.42", saveToken: "offer" }));
  await click("更新并保存");
  expect(node.querySelector('[role="alert"]')?.textContent).toContain("其他主机指纹");
  expect(dismiss).not.toHaveBeenCalled();
  save.mockResolvedValueOnce(undefined);
  await click("重试保存");
  expect(save).toHaveBeenLastCalledWith("h1", "offer");
  expect(dismiss).toHaveBeenCalledOnce();
});

it("explains hostname replacement and prevents duplicate submissions while saving", async () => {
  let finish!: () => void;
  const save = vi.fn(() => new Promise<void>(resolve => { finish = resolve; }));
  const dismiss = vi.fn();
  const item = notice({ host: "board.local", used: "192.0.2.42", saveToken: "offer" });
  act(() => root.render(<RecoveredAddress notice={item} label="lab" expires={Date.now() + 300000}
    onSave={save} onDismiss={dismiss} />));
  expect(node.textContent).toContain("不再解析原主机名");
  expect(node.textContent).toContain("前可保存");
  await click("更新并保存");
  expect([...node.querySelectorAll("button")].map(b => b.disabled)).toEqual([true, true]);
  expect(dismiss).not.toHaveBeenCalled();
  await act(async () => finish());
  expect(dismiss).toHaveBeenCalledOnce();
});

it("locks all remote choices and Escape until the save finishes, then shows errors beside the chosen IP", async () => {
  let fail!: (e: Error) => void;
  const save = vi.fn(() => new Promise<void>((_, reject) => { fail = reject; }));
  const ignore = vi.fn();
  const item = notice({ kind: "remote", candidates: [candidate("192.0.2.42"), candidate("192.0.2.43")] });
  act(() => root.render(<AddressNoticeDialog notice={item} label="lab" onUse={save} onIgnore={ignore} />));
  await click("更新地址并重连", 1);
  expect([...node.querySelectorAll("button")].map(b => b.disabled)).toEqual([true, true, true]);
  window.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape" }));
  expect(ignore).not.toHaveBeenCalled();
  await act(async () => fail(new Error("该服务地址已存在")));
  expect(node.querySelector('[role="alert"]')?.parentElement?.textContent).toContain("192.0.2.43");
  expect(node.querySelector('[role="alert"]')?.textContent).toContain("该服务地址已存在");
  expect([...node.querySelectorAll("button")].map(b => b.disabled)).toEqual([false, false, false]);
});
