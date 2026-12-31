// @vitest-environment happy-dom
import { act } from "react";
import { createRoot } from "react-dom/client";
import { clearMocks, mockIPC, mockWindows } from "@tauri-apps/api/mocks";
import { emit } from "@tauri-apps/api/event";
import { expect, it, vi } from "vitest";
import App from "./App";

vi.mock("@tauri-apps/plugin-os", () => ({ platform: () => "windows" }));

it("routes remote address choices to remote settings and disconnect, never SSH", async () => {
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  const service = { id: "hub", host: "192.0.2.20", port: 18700, nickname: "Lab", mac: "02:00:00:00:00:11" };
  const invoke = vi.fn((command: string, _args?: unknown) => {
    if (command === "load_remotes") return [service];
    if (command === "get_port_groups") return { serverId: "lab", revision: 1, names: [], assignments: {}, sshAssignments: {} };
    if (command === "library_get") return { serverId: "lab", revision: 1, items: [] };
    return [];
  });
  mockWindows("main");
  mockIPC(invoke, { shouldMockEvents: true });
  const container = document.createElement("div");
  document.body.append(container);
  const root = createRoot(container);
  const ip = "192.0.2.42";
  const notify = () => act(async () => emit("device-address", {
    kind: "remote", id: service.id, origin: "session", host: service.host, reason: "连接超时",
    candidates: [{ ip, interface: 9, reachable: true, ambiguous: false, source: "neighbor", observedAt: 100 }],
  }));
  const dialog = () => container.querySelector<HTMLElement>('[aria-label="设备地址已变化"]');
  try {
    await act(async () => root.render(<App />));
    await notify();
    expect(dialog()?.textContent).toContain("保持断开");
    expect(dialog()?.textContent).not.toContain("连接一次");
    await act(async () => { dialog()!.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", bubbles: true })); });
    expect(invoke).toHaveBeenCalledWith("device_disconnect", { devId: service.id });
    expect(dialog()).toBeNull();
    await notify();
    const update = [...dialog()!.querySelectorAll("button")].find(b => b.textContent === "更新地址并重连")!;
    await act(async () => update.click());
    expect(invoke).toHaveBeenCalledWith("save_remotes", { remotes: [{ ...service, host: ip }] });
    expect(dialog()).toBeNull();
    expect(invoke.mock.calls.some(([cmd]) => cmd === "ssh_connect_once")).toBe(false);
  } finally {
    await act(async () => root.unmount());
    container.remove();
    clearMocks();
    vi.unstubAllGlobals();
  }
});
