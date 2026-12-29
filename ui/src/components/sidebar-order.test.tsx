// @vitest-environment happy-dom
import { act, type ComponentProps } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { PortsPanel, type PortGroupView } from "./sidebar";
import type { PortRow } from "../types";

const row = (pid: string, alias = pid): PortRow => ({ pid, name: pid, alias, opened: false, holders: 0 });
const groups: PortGroupView[] = [
  { devId: "a", label: "Device A", ports: [row("a::COM1", "match 1"), row("a::COM2", "hidden"), row("a::COM3", "match 3")] },
  { devId: "ssh", label: "Lab SSH", kind: "ssh", ports: [row("ssh::shell")] },
  { devId: "b", label: "Device B", ports: [row("b::COM1")] },
];
const deviceScope = (id: string) => JSON.stringify(["device", id]);
const groupScope = (name: string) => JSON.stringify(["group", name]);
const serialId = (pid: string) => JSON.stringify(["serial", pid]);
const sshId = JSON.stringify(["ssh", "ssh"]);

function transfer(types: string[] = []) {
  const values = new Map<string, string>();
  return {
    types: [...types], files: { length: types.includes("Files") ? 1 : 0 }, effectAllowed: "all", dropEffect: "none",
    setData(type: string, value: string) { values.set(type, value); if (!this.types.includes(type)) this.types.push(type); },
    getData(type: string) { return values.get(type) ?? ""; },
  };
}

describe("connection list drag ordering", () => {
  let container: HTMLDivElement;
  let root: Root;
  let props: ComponentProps<typeof PortsPanel>;
  beforeEach(() => {
    vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
    const storage = new Map<string, string>();
    vi.stubGlobal("localStorage", {
      getItem: (key: string) => storage.get(key) ?? null,
      setItem: (key: string, value: string) => { storage.set(key, value); },
      clear: () => storage.clear(),
    });
    container = document.createElement("div"); document.body.appendChild(container);
    root = createRoot(container);
    props = {
      portGroups: groups, remotes: [], portCollapsed: new Set(), activePort: "", openPorts: [], aliasEditPort: null,
      grouping: { names: ["Work", "Other"], collapsed: [], assignments: { "a::COM1": ["Work"], "a::COM2": ["Work"], "a::COM3": ["Work"], "b::COM1": ["Other"] }, sshAssignments: { ssh: ["Work"] } },
      groupsReady: true, groupsError: "", onUpdateGroups: vi.fn(async () => {}), onToggleCustomGroup: vi.fn(),
      listView: "default", orderScope: "fixture", onTogglePortGroup: vi.fn(), onSetAliasEdit: vi.fn(), onTriggerPort: vi.fn(),
      onCommitAlias: vi.fn(), onCancelAlias: vi.fn(), onForceClose: vi.fn(), onReconnectRemote: vi.fn(), onDisconnectRemote: vi.fn(),
      onRemoveRemote: vi.fn(), onRenameRemote: vi.fn(), onShowDeviceDetail: vi.fn(), onSshAction: vi.fn(), onNewSshTerminal: vi.fn(),
      onClosePort: vi.fn(), onCopyPortKey: vi.fn(), onShowPortDetail: vi.fn(), onRefresh: vi.fn(),
    };
  });
  afterEach(async () => {
    await act(async () => root.unmount()); container.remove(); localStorage.clear(); vi.unstubAllGlobals();
  });
  async function render(changes: Partial<typeof props> = {}) {
    props = { ...props, ...changes }; await act(async () => root.render(<PortsPanel {...props} />));
  }
  function items(scope: string) { return [...container.querySelectorAll<HTMLElement>("[data-sort-scope]")].filter(el => el.dataset.sortScope === scope); }
  function ids(scope: string) { return items(scope).map(el => el.dataset.sortId); }
  function item(scope: string, id: string) {
    const found = items(scope).find(el => el.dataset.sortId === id);
    if (!found) throw new Error(`Missing ${scope} / ${id}`);
    return found;
  }
  it("shows and searches hardware without changing the port identity or alias", async () => {
    const usb = { ...row("a::COM1", "GPS"), hardware: "USB-SERIAL CH340" };
    await render({ portGroups: [{ ...groups[0], ports: [usb, row("a::COM2")] }] });
    expect(container.querySelectorAll(".port-item__hardware")).toHaveLength(1);
    await render({ query: "ch340" });
    const el = item(deviceScope("a"), serialId(usb.pid));
    expect(el.textContent).toContain("GPS");
    expect(el.textContent).toContain("COM1");
    expect(el.querySelector(".port-item__name + .port-item__hardware")?.textContent).toBe("CH340");
    expect(el.title).toContain(usb.hardware);
    expect(ids(deviceScope("a"))).toEqual([serialId(usb.pid)]);
    await act(async () => el.querySelector<HTMLElement>(".port-item")!.click());
    expect(props.onTriggerPort).toHaveBeenCalledWith(usb.pid);
  });

  it.each([
    ["CP2102N USB to UART Bridge", "CP2102N"],
    ["FTDI FT232 系列 USB 转串口", "FT232"],
    ["PL2303 USB 转串口", "PL2303"],
    ["CH340/CH341 USB 转串口", "CH340/CH341"],
    ["Bluetooth 蓝牙串口", "蓝牙"],
    ["USB 串口 ABCD:0001", "ABCD:0001"],
    ["Lab Console", "Lab Console"],
  ])("keeps %s compact and preserves the full tooltip", async (hardware, label) => {
    const port = { ...row("a::COM1"), hardware };
    await render({ portGroups: [{ ...groups[0], ports: [port] }] });
    const el = item(deviceScope("a"), serialId(port.pid));
    expect(el.querySelector(".port-item__hardware")?.textContent).toBe(label);
    expect(el.title).toContain(hardware);
  });

  async function dispatch(el: HTMLElement, type: string, data: ReturnType<typeof transfer>, after = false) {
    const event = new Event(type, { bubbles: true, cancelable: true });
    Object.defineProperties(event, { dataTransfer: { value: data }, clientY: { value: after ? 90 : 10 } });
    await act(async () => el.dispatchEvent(event));
    return event;
  }
  async function drag(source: HTMLElement, target: HTMLElement, after = false) {
    const data = transfer();
    vi.spyOn(target, "getBoundingClientRect").mockReturnValue({ top: 0, height: 100 } as DOMRect);
    await dispatch(source, "dragstart", data);
    await dispatch(target, "dragover", data, after);
    const drop = await dispatch(target, "drop", data, after);
    await dispatch(source, "dragend", data);
    return drop;
  }

  it("moves SSH and serial device headers together, saves order and restores it after remount", async () => {
    await render();
    await drag(item("devices", "ssh"), item("devices", "a"));
    expect(ids("devices")).toEqual(["ssh", "a", "b"]);
    await drag(item("devices", "ssh"), item("devices", "b"), true);
    expect(ids("devices")).toEqual(["a", "b", "ssh"]);
    await act(async () => root.unmount()); root = createRoot(container); await render();
    expect(ids("devices")).toEqual(["a", "b", "ssh"]);
    expect(props.onTriggerPort).not.toHaveBeenCalled(); expect(props.onSshAction).not.toHaveBeenCalled();
  });

  it("groups only explicit device links, preserving live routes, search and shared groups", async () => {
    await render({
      links: [{ id: "machine", name: "Eddie", members: ["ssh:ssh", "service:a"] }],
      remotes: [{ id: "a", host: "eddie-server.local", port: 18700 }],
      portCollapsed: new Set(["device:machine"]),
    });
    expect(ids("devices")).toEqual(["device:machine", "b"]);
    expect(ids(deviceScope("device:machine"))).toEqual([]);
    await render({ query: "eddie" });
    const scope = deviceScope("device:machine");
    expect(ids(scope)).toEqual([...groups[0].ports.map(p => serialId(p.pid)), sshId]);
    expect(item("devices", "device:machine").querySelector(".macro-group__count")?.textContent).toBe("4");
    expect(container.querySelector(".connection-tree__children .port-group")).toBeNull();
    await act(async () => item(scope, serialId("a::COM1")).querySelector<HTMLElement>(".port-item")!.click());
    expect(props.onTriggerPort).toHaveBeenCalledWith("a::COM1");
    await act(async () => item(scope, sshId).querySelector("button")!.click());
    expect(props.onTriggerPort).toHaveBeenCalledWith("ssh::shell");
    await render({ query: "", listView: "groups" });
    expect(ids(groupScope("Work"))).toContain(sshId);
    expect(ids(groupScope("Work"))).toContain(serialId("a::COM1"));
  });

  it("shows each relayed SSH under the device that provides its route", async () => {
    const remoteA = { id: "a", host: "192.168.20.42", port: 18718 };
    const remoteB = { id: "b", host: "192.0.2.4", port: 18700 };
    const first = row("a::relayed::shell");
    const second = row("b::relayed::shell");
    const relayed: PortGroupView = {
      devId: "relayed", label: "root@192.168.20.175", kind: "ssh", external: true,
      ports: [first, row("a::relayed::shell@2"), second],
    };
    await render({ portGroups: [...groups, relayed], remotes: [remoteA, remoteB], activePort: second.pid });
    const relayId = JSON.stringify(["ssh", "relayed"]);
    expect(ids("devices")).toEqual(["a", "ssh", "b"]);
    expect(ids(deviceScope("a"))).toContain(relayId);
    expect(ids(deviceScope("b"))).toContain(relayId);
    expect(item(deviceScope("a"), relayId).dataset.active).toBe("false");
    expect(item(deviceScope("b"), relayId).dataset.active).toBe("true");
    await act(async () => item(deviceScope("a"), relayId).querySelector("button")!.click());
    expect(props.onTriggerPort).toHaveBeenCalledWith(first.pid);

    await render({ portCollapsed: new Set(["a"]) });
    expect(ids(deviceScope("a"))).toEqual([]);
    await render({ query: "20.175" });
    expect(ids(deviceScope("a"))).toEqual([relayId]);
    expect(ids(deviceScope("b"))).toEqual([relayId]);
    await render({
      query: "", listView: "groups",
      grouping: { ...props.grouping, sshAssignments: { relayed: ["Work"] } },
    });
    expect(ids(groupScope("Work")).filter((id) => id === relayId)).toEqual([relayId]);
  });

  it("orders serial children only inside their device and rejects child-to-header drops", async () => {
    await render();
    await drag(item(deviceScope("a"), serialId("a::COM3")), item(deviceScope("a"), serialId("a::COM1")));
    expect(ids(deviceScope("a"))).toEqual(["a::COM3", "a::COM1", "a::COM2"].map(serialId));
    const snapshot = localStorage.getItem("serial-studio-connection-order-v1:fixture");
    expect((await drag(item(deviceScope("a"), serialId("a::COM1")), item(deviceScope("b"), serialId("b::COM1")))).defaultPrevented).toBe(false);
    expect((await drag(item(deviceScope("a"), serialId("a::COM1")), item("devices", "b"))).defaultPrevented).toBe(false);
    expect(localStorage.getItem("serial-studio-connection-order-v1:fixture")).toBe(snapshot);
  });

  it("moves group headers and mixed group members without changing membership", async () => {
    await render({ listView: "groups" });
    await drag(item("groups", "Other"), item("groups", "Work"));
    expect(ids("groups")).toEqual(["Other", "Work"]);
    await drag(item(groupScope("Work"), sshId), item(groupScope("Work"), serialId("a::COM1")));
    expect(ids(groupScope("Work"))[0]).toBe(sshId);
    expect((await drag(item(groupScope("Work"), sshId), item(groupScope("Other"), serialId("b::COM1")))).defaultPrevented).toBe(false);
    expect(ids(groupScope("Other"))).toEqual([serialId("b::COM1")]);
    expect(props.onUpdateGroups).not.toHaveBeenCalled();
  });

  it("keeps hidden siblings when ordering filtered children and isolates server preferences", async () => {
    await render({ query: "match" });
    await drag(item(deviceScope("a"), serialId("a::COM3")), item(deviceScope("a"), serialId("a::COM1")));
    await render({ query: "" });
    expect(ids(deviceScope("a"))).toEqual(["a::COM3", "a::COM1", "a::COM2"].map(serialId));
    await render({ orderScope: "another-server" });
    expect(ids(deviceScope("a"))).toEqual(groups[0].ports.map(port => serialId(port.pid)));
    await render({ orderScope: "fixture" });
    expect(ids(deviceScope("a"))[0]).toBe(serialId("a::COM3"));
  });

  it("does not reorder from editing text or an external file drop", async () => {
    await render({ aliasEditPort: "a::COM1" });
    const editing = item(deviceScope("a"), serialId("a::COM1"));
    expect(editing.getAttribute("draggable")).toBe("false");
    const input = editing.querySelector<HTMLInputElement>("input")!;
    expect((await dispatch(input, "dragstart", transfer())).defaultPrevented).toBe(true);
    const files = transfer(["Files"]);
    const target = item("devices", "ssh");
    expect((await dispatch(target, "dragover", files)).defaultPrevented).toBe(false);
    expect((await dispatch(target, "drop", files)).defaultPrevented).toBe(false);
    expect(ids("devices")).toEqual(["a", "ssh", "b"]);
    expect(localStorage.getItem("serial-studio-connection-order-v1:fixture")).toBeNull();
    expect(props.onTriggerPort).not.toHaveBeenCalled();
    expect(props.onUpdateGroups).not.toHaveBeenCalled();
  });
});
