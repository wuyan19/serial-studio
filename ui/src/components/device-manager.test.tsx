// @vitest-environment happy-dom
import { act, type ComponentProps } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { sshState } from "../connection-state";
import { DeviceManager } from "./device-manager";
import { tauriInvoke } from "../lib";
import { associate, inventory, rekeyServices, useDeviceLinks, withoutMember, type DeviceLink } from "../device-links";
import type { SshHost } from "../types";

vi.mock("../lib", async importOriginal => ({
  ...await importOriginal<typeof import("../lib")>(),
  tauriInvoke: vi.fn(async () => ({ credentials: [] })), getMode: () => "local",
}));

const host: SshHost = {
  id: "one", nickname: "Eddie", host: "eddie-server.local", username: "demo", port: 22, endpoints: [],
  auth: {type: "shared", credentialId: "private-ref", fingerprint: "private-pin"},
  sudo: {id: "sudo-ref", fingerprint: "private-pin"},
};
const service = { id: "one", host: host.host, port: 18700, securePort: 18701, tlsOnly: true };
const link: DeviceLink = { id: "group", primaryHost: host.host, alternateHosts: [], name: "Eddie", members: ["ssh:one", "service:one"] };
let root: Root;
let el: HTMLElement;
let props: ComponentProps<typeof DeviceManager>;
beforeEach(() => {
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  el = document.createElement("div");
  document.body.appendChild(el);
  root = createRoot(el);
  props = {
    hosts: [host], remotes: [service], links: [], target: {}, problem: "", online: {one: true},
    update: vi.fn(async change => { props.links = change(props.links); }),
    testOf: () => undefined, onOpen: vi.fn(), onTest: vi.fn(), onClose: vi.fn(),
    onDelete: vi.fn(), onDisconnect: vi.fn(), onReconnect: vi.fn(), onRemove: vi.fn(), onVerify: vi.fn(),
    saveService: vi.fn(), saveSsh: vi.fn(),
  };
});
afterEach(() => {
  act(() => root.unmount());
  el.remove();
  vi.unstubAllGlobals();
  vi.clearAllMocks();
});
async function render() { await act(async () => root.render(<DeviceManager {...props} />)); }
async function click(label: string, within: ParentNode = el) {
  const btn = [...within.querySelectorAll("button")].find(b => (b.getAttribute("aria-label") || b.textContent?.trim()) === label);
  if (!btn) throw new Error("missing " + label);
  await act(async () => btn.click());
}
const rows = () => el.querySelectorAll(".dm-connection");

it("keeps legacy devices separate, including identical address and ID across protocols", () => {
  const devices = inventory([host], [service], []);
  expect(devices).toHaveLength(2);
  const next = associate([], devices[0], "My device", "service:one");
  expect(next).toEqual([{...link, name:"My device", id: expect.any(String)}]);
  expect(inventory([host],[service],next)).toHaveLength(1);
  const aligned = rekeyServices(next, new Map([["one","learned"]]));
  expect(aligned[0].members).toEqual(["ssh:one","service:learned"]);
  expect(withoutMember(aligned,"ssh:one")[0].members).toEqual(["service:learned"]);
  expect(withoutMember(withoutMember(aligned,"ssh:one"),"service:learned")).toEqual([]);
});

it("links and detaches existing connections without rewriting credentials, routes or trust", async () => {
  await render();
  expect(el.querySelectorAll(".dm-items button")).toHaveLength(2);
  expect(el.innerHTML).not.toContain("private-ref");
  await click("使用已有服务");
  const select = el.querySelector("select")!;
  await act(async () => {
    select.value = "service:one";
    select.dispatchEvent(new Event("change", {bubbles: true}));
  });
  await click("确认关联");
  expect(props.links).toEqual([{...link, id: expect.any(String)}]);
  await render();
  expect(rows()).toHaveLength(2);
  await click("测试连接");
  expect(props.onTest).toHaveBeenCalledWith(host);
  await click("断开");
  expect(props.onDisconnect).toHaveBeenCalledWith(service);
  await click("拆为独立设备", rows()[1]);
  expect(props.links[0].members).toEqual(["ssh:one"]);
  expect(props.saveSsh).not.toHaveBeenCalled();
  expect(props.saveService).not.toHaveBeenCalled();
  expect(props.onRemove).not.toHaveBeenCalled();
});

it("exposes management actions directly for the correct connection", async () => {
  props.links = [link];
  await render();
  const [ssh, remote] = rows();
  expect(ssh.querySelector('[aria-label="复制为新设备"]')).toBeTruthy();
  expect(remote.querySelector('[aria-label="复制为新设备"]')).toBeNull();
  await click("删除连接", ssh);
  expect(props.onDelete).toHaveBeenCalledWith(host);
  expect(props.onRemove).not.toHaveBeenCalled();
  await click("删除连接", remote);
  expect(props.onRemove).toHaveBeenCalledWith(service);
});

it("keeps the remote service editor open on failure, retaining the ID and WSS mode", async () => {
  props.links = [link];
  props.saveService = vi.fn().mockRejectedValueOnce(new Error("save failed")).mockResolvedValueOnce(undefined);
  await render();
  await click("编辑",rows()[1]);
  expect(el.querySelectorAll('[role="dialog"]')).toHaveLength(1);
  await click("保存");
  expect(el.textContent).toContain("save failed");
  expect(el.querySelector<HTMLInputElement>('[aria-label="地址"]')?.value).toBe(host.host);
  await click("保存");
  expect(props.saveService).toHaveBeenCalledWith(service,false);
  expect(rows()).toHaveLength(2);
  expect(props.update).not.toHaveBeenCalled();
});

it("adds a service to the selected SSH device only after successful save", async () => {
  props.remotes = [];
  props.saveService = vi.fn().mockRejectedValueOnce(new Error("offline")).mockResolvedValueOnce(undefined);
  await render();
  await click("添加服务");
  const input = el.querySelector<HTMLInputElement>('[aria-label="地址"]')!;
  await act(async () => {
    Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")!.set!.call(input,"test.local");
    input.dispatchEvent(new Event("input",{bubbles:true}));
  });
  await click("添加");
  expect(props.saveService).not.toHaveBeenCalled();
  expect(el.textContent).toContain("地址不同");
  await act(async () => {
    Object.getOwnPropertyDescriptor(HTMLInputElement.prototype,"value")!.set!.call(input,host.host);
    input.dispatchEvent(new Event("input",{bubbles:true}));
  });
  await click("添加");
  expect(props.update).not.toHaveBeenCalled();
  await click("添加");
  const saved = vi.mocked(props.saveService).mock.calls[1][0];
  expect(props.links[0].members).toEqual(["ssh:one", "service:" + saved.id]);
});

it("isolates association failures from already saved connections", async () => {
  props.update = vi.fn().mockRejectedValue(new Error("write failed"));
  props.target = {key: "service:one"};
  await render();
  await click("添加登录");
  const input = el.querySelector<HTMLInputElement>('[aria-label="主机"]')!;
  await act(async () => {
    Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")!.set!.call(input,host.host);
    input.dispatchEvent(new Event("input",{bubbles:true}));
  });
  await click("保存");
  expect(props.saveSsh).toHaveBeenCalledOnce();
  expect(el.textContent).toContain("连接已单独保存");
  expect(el.querySelector(".dialog--ssh")).toBeNull();
});

it("serializes adoption, failed updates and retries without writing SSH credentials", async () => {
  const invoke = vi.mocked(tauriInvoke);
  invoke.mockResolvedValueOnce([link]);
  const report = vi.fn();
  let state!: ReturnType<typeof useDeviceLinks>;
  function Inventory() {
    state = useDeviceLinks(true, report);
    return null;
  }
  await act(async () => root.render(<Inventory />));
  expect(invoke).toHaveBeenCalledOnce();
  const original = inventory([host], [service], state.links)[0];
  await act(async () => {
    await state.adopt(new Map([["one", "final"]]));
    invoke.mockRejectedValueOnce(new Error("disk full"));
    await expect(state.update(list => associate(list, original, "Renamed"))).rejects.toThrow("disk full");
  });
  expect(state.links[0].name).toBe("Eddie");
  await act(async () => state.update(list => associate(list, original, "Renamed")));
  expect(invoke).toHaveBeenLastCalledWith("save_device_links", {
    devices: [{id:"group",primaryHost:host.host,alternateHosts:[],name:"Renamed",members:["ssh:one","service:final"]}],
  });
});

it("keeps password entry confined to the credential picker when adding another login", async () => {
  props.target = {key:"service:one"};
  await render();
  await click("添加登录");
  await click("密码");
  await click("新建");
  const input = async (label: string, value: string) => {
    const field = el.querySelector<HTMLInputElement>(`input[aria-label="${label}"]`)!;
    await act(async () => {
      Object.getOwnPropertyDescriptor(HTMLInputElement.prototype,"value")!.set!.call(field,value);
      field.dispatchEvent(new Event("input",{bubbles:true}));
    });
  };
  const sentinel = crypto.randomUUID();
  await input("密码名称", "Login");
  await input("新密码", sentinel);
  vi.mocked(tauriInvoke).mockResolvedValueOnce({credentials:[{id:"ref",name:"Login",purposes:["login"]}]});
  await click("保存密码");
  await input("主机", host.host);
  await click("保存");
  const calls = vi.mocked(props.saveSsh).mock.calls;
  expect(calls[0][0].auth).toEqual({type:"shared",credentialId:"ref",fingerprint:""});
  expect(JSON.stringify([calls,props.links]).includes(sentinel)).toBe(false);
  expect(el.innerHTML.includes(sentinel)).toBe(false);
});

it("preserves ambiguous v1 entries until reviewed and requires a single service", async () => {
  props.remotes.push({...service,id:"two",host:"other.local"});
  props.links=[{id:"legacy",name:"Lab",members:["ssh:one","service:one","service:two"]}];
  await render();
  expect(props.update).not.toHaveBeenCalled();
  await click("核对归属");
  await click("确认同一主机");
  expect(props.update).not.toHaveBeenCalled();
  await act(async () => el.querySelectorAll<HTMLInputElement>('input[type=checkbox]')[2].click());
  await click("确认同一主机");
  expect(props.links).toEqual([{...link,id:"legacy",name:"Lab"}]);
  await render();
  expect(el.textContent).not.toContain("添加服务");
  expect(el.querySelectorAll(".dm-items button")).toHaveLength(2);
});

it("pre-fills host for additional logins and services", async () => {
  await render();
  await click("添加登录");
  expect(el.querySelector<HTMLInputElement>('[aria-label="主机"]')?.value).toBe(host.host);
  await click("取消");
  await click("添加服务");
  expect(el.querySelector<HTMLInputElement>('[aria-label="地址"]')?.value).toBe(host.host);
});

it("keeps host ownership explicit across aliases, stale targets and missing references", async () => {
  props.remotes = [{...service,host:"192.0.2.1"}];
  props.links = [{...link,alternateHosts:["192.0.2.1"]}];
  await render();
  expect(el.textContent).not.toContain("待核对");
  props.remotes = [{...service,host:"192.0.2.2"}];
  await render();
  expect(el.textContent).toContain("待核对");
  props.remotes = [];
  await render();
  expect(el.textContent).toContain("服务配置暂不可用");
  expect(el.textContent).not.toContain("添加服务");
  expect(props.update).not.toHaveBeenCalled();
});

it("does not list another host as a candidate or allow a second service", async () => {
  props.remotes = [{...service,host:"192.0.2.1"}];
  await render();
  await click("使用已有服务");
  expect(el.querySelectorAll("option")).toHaveLength(1);
  expect(() => associate([link], inventory([host],[service],[link])[0], "Eddie", "service:two")).toThrow("已有远程服务");
});

it("separates SSH tests from real sessions and service status even for equal IDs", async () => {
  props.links = [link];
  props.testOf = () => ({ status: "ok" });
  await render();
  expect(rows()[0].textContent).toContain("未连接");
  expect(rows()[0].textContent).toContain("上次测试通过");
  expect(rows()[1].textContent).toContain("已连接");
  props.sshConnection = () => sshState(2);
  props.testOf = () => ({ status: "fail", message: "认证失败" });
  props.serviceConnection = () => ({ label: "断开中…", tone: "busy" });
  await render();
  expect(rows()[0].textContent).toContain("已连接 · 2 个会话");
  expect(rows()[0].textContent).toContain("认证失败");
  expect(rows()[1].textContent).toContain("断开中…");
  await click("断开");
  expect(props.onDisconnect).not.toHaveBeenCalled();
});

it("offers one verification action for a disconnected protected service", async () => {
  props.links = [link];
  props.remotes = [{ ...service, tlsOnly: false }];
  props.online = { one: false };
  await render();
  expect(rows()[1].textContent).toContain("待验证");
  expect(rows()[1].textContent).not.toContain("访问验证");
  await click("验证并连接");
  expect(props.onReconnect).toHaveBeenCalledWith(props.remotes[0]);
});
