// @vitest-environment happy-dom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { Approvals, InteractiveCredentials, CredentialPicker } from "./credentials";
import { tauriInvoke } from "../lib";
import { SshEditDialog } from "./dialogs";

vi.mock("../lib", () => ({ tauriInvoke: vi.fn(), getMode: () => "local" }));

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

it("filters the picker by usage and creates an SSH-only credential", async () => {
  const editing = vi.fn(), change = vi.fn();
  const rows = [{id:"a", name:"ssh-login", purposes:["login"]}, {id:"b", name:"interactive", purposes:["interactive"]}];
  vi.mocked(tauriInvoke).mockResolvedValueOnce({credentials: rows});
  await act(async () => root.render(<CredentialPicker purpose="login" value="" onChange={change} onEditing={editing} />));
  expect(container.textContent).toContain("ssh-login");
  expect(container.textContent).not.toContain("interactive");
  await act(async () => container.querySelector<HTMLButtonElement>("button")!.click());
  expect(editing).toHaveBeenLastCalledWith(true);
  const secret = crypto.randomUUID();
  await act(async () => {
    for (const input of container.querySelectorAll("input")) {
      Object.getOwnPropertyDescriptor(HTMLInputElement.prototype,"value")!.set!.call(input,input.type==="password" ? secret : "new");
      input.dispatchEvent(new Event("input",{bubbles:true}));
    }
  });
  vi.mocked(tauriInvoke).mockResolvedValueOnce({credentials: [...rows, {id:"c", name:"new", purposes:["login"]}]});
  await act(async () => container.querySelector<HTMLButtonElement>(".btn--primary")!.click());
  expect(change).toHaveBeenCalledWith("c");
  expect(editing).toHaveBeenLastCalledWith(false);
  expect(container.innerHTML.includes(secret)).toBe(false);
  expect(tauriInvoke).toHaveBeenLastCalledWith("interactive_credentials", {edit:expect.objectContaining({purposes:["login"], require_confirmation:true})});
});

it("saves a live Host reference or imports all identities without copying secrets", async () => {
  const onCommit = vi.fn();
  const profile = { host: "server.local", username: "demo", port: 2200, keys: ["/a", "/b"], identitiesOnly: true };
  vi.mocked(tauriInvoke).mockImplementation(async (cmd, args) =>
    cmd === "ssh_profiles" ? (args?.alias ? profile : ["lab"]) : { credentials: [] });
  await act(async () => root.render(<SshEditDialog
    host={{id:"lab",host:"previous.local",username:"demo",port:22,auth:{type:"agent"},endpoints:[]}}
    existing={[]} onCommit={onCommit} onClose={() => {}} />));
  async function click(label: string) {
    await act(async () => Array.from(container.querySelectorAll("button")).find(b => b.textContent === label)!.click());
  }
  await click("本机 SSH Config");
  const select = container.querySelector<HTMLSelectElement>('select[aria-label="Host"]')!;
  await act(async () => {
    select.value = "lab";
    select.dispatchEvent(new Event("change", { bubbles: true }));
  });
  await click("保存");
  expect(onCommit).toHaveBeenLastCalledWith(expect.objectContaining({
    host: profile.host, port: profile.port, auth: {type:"config",alias:"lab"},
  }), false);
  await click("导入为手动配置");
  await click("保存");
  expect(onCommit).toHaveBeenLastCalledWith(expect.objectContaining({
    host: profile.host, port: profile.port, auth: {type:"auto",keys:profile.keys,identitiesOnly:true},
  }), false);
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
