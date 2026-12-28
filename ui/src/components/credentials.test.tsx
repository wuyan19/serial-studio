// @vitest-environment happy-dom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { Approvals, InteractiveCredentials, SudoCredential } from "./credentials";
import { tauriInvoke } from "../lib";

vi.mock("../lib", () => ({ tauriInvoke: vi.fn() }));

let root: Root;
let container: HTMLElement;
beforeEach(() => {
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  container = document.createElement("div");
  document.body.appendChild(container);
  root = createRoot(container);
});
afterEach(() => {
  act(() => root.unmount());
  container.remove();
  vi.resetAllMocks();
  vi.unstubAllGlobals();
});

it("only offers a single approval for unverified clients and sends the frozen request id", async () => {
  vi.mocked(tauriInvoke).mockResolvedValueOnce([{
    id: "request-id", operation: { action: "restart_service", service: "demo.service" },
    target: "test@example.local:22", fingerprint: "SHA256:pin", authenticated: false, status: "approval_required",
  }]);
  await act(async () => root.render(<Approvals />));
  expect(container.textContent).toContain("demo.service");
  expect(container.textContent).toContain("SHA256:pin");
  expect(container.textContent).not.toContain("5 分钟");
  await act(async () => container.querySelector<HTMLButtonElement>(".btn--primary")!.click());
  expect(tauriInvoke).toHaveBeenLastCalledWith("credential_decide", { id: "request-id", decision: "once" });
});

it("never renders a stored value or a backend error containing a secret", async () => {
  vi.mocked(tauriInvoke).mockResolvedValueOnce({ configured: true, target: "test@example.local:22", fingerprint: "pin" });
  await act(async () => root.render(<SudoCredential hostId="host" />));
  const input = container.querySelector<HTMLInputElement>("input")!;
  expect(input.type).toBe("password");
  expect(input.value).toBe("");
  const sentinel = crypto.randomUUID();
  vi.mocked(tauriInvoke).mockRejectedValueOnce(new Error(sentinel));
  await act(async () => {
    Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")!.set!.call(input, sentinel);
    input.dispatchEvent(new Event("input", { bubbles: true }));
  });
  await act(async () => container.querySelector<HTMLButtonElement>("button")!.click());
  expect(container.textContent).toContain("无法访问凭据");
  expect(container.innerHTML.includes(sentinel)).toBe(false);
  expect(input.value).toBe("");
});

it("approves an existing password once without a second handoff", async () => {
  const request = { id: "interactive-test/1", operation: { action: "interactive" }, credential: "enable",
    preview: "Password:", target: "COM7", authenticated: true, status: "pending" };
  vi.mocked(tauriInvoke).mockResolvedValueOnce([request]);
  await act(async () => root.render(<Approvals />));
  expect(container.textContent).toContain("Password:");
  expect(container.querySelector('input[type="password"]')).toBeNull();
  await act(async () => container.querySelector<HTMLButtonElement>(".btn--primary")!.click());
  expect(tauriInvoke).toHaveBeenLastCalledWith("interactive_answer", { id: request.id, decision: "once", answer:{require_confirmation:true} });
});

it("prompts locally for an unknown name and does not save by default", async () => {
  const request = { id: "interactive-test/2", operation: { action: "interactive" }, credential: "new",
    target: "COM7", missing: true, status: "pending" };
  vi.mocked(tauriInvoke).mockResolvedValueOnce([request]).mockResolvedValueOnce({credentials:[]});
  await act(async () => root.render(<Approvals />));
  expect(container.querySelector('input[type="password"]')).not.toBeNull();
  expect(container.querySelector<HTMLInputElement>('input[type="checkbox"]')!.checked).toBe(false);
  expect(container.textContent).toContain("仅使用一次");
  await act(async () => container.querySelector<HTMLInputElement>('input[type="checkbox"]')!.click());
  expect(container.querySelector<HTMLInputElement>('input[aria-label="保存名称"]')!.value).toBe("new");
});

it("keeps named credential enrollment on the desktop and clears the input on failure", async () => {
  vi.mocked(tauriInvoke).mockResolvedValueOnce({
    credentials: [{ id: "e", name: "enable", description: "test", require_confirmation: true }],
  });
  await act(async () => root.render(<InteractiveCredentials />));
  expect(container.querySelector('input[type="password"]')).toBeNull();
  await act(async () => container.querySelector<HTMLButtonElement>('[aria-label="编辑 enable"]')!.click());
  const input = container.querySelector<HTMLInputElement>('input[type="password"]')!;
  expect(input.value).toBe("");
  const secret = crypto.randomUUID();
  vi.mocked(tauriInvoke).mockRejectedValueOnce(new Error(secret));
  await act(async () => {
    Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")!.set!.call(input, secret);
    input.dispatchEvent(new Event("input", { bubbles: true }));
  });
  await act(async () => container.querySelector<HTMLButtonElement>(".btn--primary")!.click());
  expect(vi.mocked(tauriInvoke).mock.calls[1]?.[0]).toBe("interactive_credentials");
  expect(input.value).toBe("");
  expect(container.innerHTML.includes(secret)).toBe(false);
  expect(container.textContent).toContain("操作失败");
});

it("saves unverified direct use independently from listing", async () => {
  const unverified = { allow_list: false, allow_auto: false };
  vi.mocked(tauriInvoke).mockResolvedValueOnce({ credentials: [], unverified });
  await act(async () => root.render(<InteractiveCredentials />));
  const checks = container.querySelectorAll<HTMLInputElement>(".cred-policy-settings input");
  expect([...checks].map(c => c.checked)).toEqual([false, false]);
  const changed = { ...unverified, allow_auto: true };
  vi.mocked(tauriInvoke).mockResolvedValueOnce({ credentials: [], unverified: changed });
  await act(async () => checks[1].click());
  expect(tauriInvoke).toHaveBeenLastCalledWith("interactive_credentials", {
    edit: { action: "policy", unverified: changed },
  });
  expect([...checks].map(c => c.checked)).toEqual([false, true]);
  expect(container.textContent).toContain("即使列表已隐藏");
  vi.mocked(tauriInvoke).mockRejectedValueOnce(new Error("failed"));
  await act(async () => checks[0].click());
  expect(checks[0].checked).toBe(false);
  expect(container.textContent).toContain("权限保存失败");
});

it("labels an unverified request and offers one-time approval only", async () => {
  vi.mocked(tauriInvoke).mockResolvedValueOnce([{
    id: "unverified/1", operation: { action: "interactive" }, target: "COM7",
    credential: "enable", status: "pending", unverified: true, authenticated: false,
  }]);
  await act(async () => root.render(<Approvals />));
  expect(container.textContent).toContain("未验证客户端");
  expect(container.textContent).not.toContain("本机请求");
  expect(container.querySelector('input[type="checkbox"]')).toBeNull();
});
