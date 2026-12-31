// @vitest-environment happy-dom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { Approvals, InteractiveCredentials, CredentialPicker } from "./credentials";
import { tauriInvoke } from "../lib";
import { LinkedSshEditor } from "./device-manager";
import { SshEditDialog, SshHostForm } from "./dialogs";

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

const sharedHost = {
  id: "ssh-a", username: "root", host: "a.local", port: 22, endpoints: [],
  auth: { type: "shared" as const, credentialId: "pw", fingerprint: "pin" },
  sudo: { id: "pw", fingerprint: "pin" },
};
const sharedEntry = { id: "pw", name: "lab", purposes: ["login", "sudo"], description: "", require_confirmation: true };
const catalog = {
  credentials: [sharedEntry],
  references: [["pw", "login", "同名", "ssh-b"], ["pw", "sudo", "同名", "ssh-a"]],
};

async function typeSearch(input: HTMLInputElement, text: string) {
  await act(async () => {
    Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")!.set!.call(input, text);
    input.dispatchEvent(new Event("input", { bubbles: true }));
  });
}

it("combines device, purpose and association filters and restores the filtered list", async () => {
  vi.mocked(tauriInvoke).mockResolvedValue({
    ...catalog, credentials: [sharedEntry, { ...sharedEntry, id: "other", name: "spare" },
      { id: "legacy", name: "legacy" }],
  });
  await act(async () => root.render(<InteractiveCredentials links={[
    { id: "group", name: "Factory", members: ["ssh:ssh-a"] },
  ]} />));
  const search = container.querySelector<HTMLInputElement>('[aria-label="搜索密码"]')!;
  const entries = () => [...container.querySelectorAll(".cred-entry bdi")].map(e => e.textContent);
  await typeSearch(search, "factory");
  expect(entries()).toEqual(["lab"]);
  await typeSearch(search, "同名");
  expect(entries()).toEqual(["lab"]);
  await typeSearch(search, "");
  const purpose = container.querySelector<HTMLSelectElement>('[aria-label="筛选用途"]')!;
  async function filter(value: string) {
    await act(async () => {
      purpose.value = value;
      purpose.dispatchEvent(new Event("change", { bubbles: true }));
    });
  }
  await filter("interactive");
  expect(entries()).toEqual(["legacy"]);
  await filter("sudo");
  expect(entries()).toEqual(["lab", "spare"]);
  await act(async () => container.querySelectorAll<HTMLButtonElement>(".cred-filters button")[2].click());
  expect(entries()).toEqual(["spare"]);
  await act(async () => container.querySelector<HTMLButtonElement>(".cred-entry")!.click());
  await act(async () => [...container.querySelectorAll("button")].find(b => b.textContent === "取消")!.click());
  expect(entries()).toEqual(["spare"]);
});

it("searches only compatible SSH secrets and commits by ID on Enter, never on Escape or blur", async () => {
  const change = vi.fn();
  vi.mocked(tauriInvoke).mockResolvedValue({ credentials: [
    sharedEntry, { ...sharedEntry, name: "gateway", description: "Office", id: "second" },
    { ...sharedEntry, name: "Office", purposes: ["sudo"], id: "other" },
  ]});
  await act(async () => root.render(<CredentialPicker purpose="login" value="pw" onChange={change} onEditing={vi.fn()} />));
  const combo = container.querySelector<HTMLInputElement>('[role="combobox"]')!;
  const key = (key: string) => act(async () => {
    combo.dispatchEvent(new KeyboardEvent("keydown", { bubbles: true, key }));
  });
  await act(async () => { combo.focus(); combo.click(); });
  await typeSearch(combo, "office");
  expect(container.querySelectorAll('[role="option"]')).toHaveLength(1);
  await key("Escape");
  expect(combo.value).toBe("lab");
  await typeSearch(combo, "missing");
  await key("Enter");
  await act(async () => combo.blur());
  expect(change).not.toHaveBeenCalled();
  expect(combo.value).toBe("lab");
  await typeSearch(combo, "a");
  await key("ArrowDown");
  await key("Enter");
  expect(change).toHaveBeenCalledWith("second");
});

it("opens an exact SSH reference, preserves the password draft and refreshes usages after unlinking", async () => {
  vi.mocked(tauriInvoke).mockResolvedValue(catalog);
  const saveSsh = vi.fn().mockResolvedValue(undefined);
  await act(async () => root.render(<InteractiveCredentials renderHost={(hostId, purpose, close) =>
    <LinkedSshEditor hosts={[sharedHost]} links={[]} remotes={[]} update={vi.fn()} saveSsh={saveSsh}
      hostId={hostId} purpose={purpose} close={close} />} />));
  await act(async () => container.querySelector<HTMLButtonElement>(".cred-entry")!.click());
  const password = container.querySelector<HTMLInputElement>('input[type="password"]')!;
  password.value = crypto.randomUUID();
  await act(async () => container.querySelectorAll<HTMLButtonElement>(".cred-host")[1].click());
  const sudo = container.querySelector<HTMLInputElement>('[role="combobox"][aria-label="sudo 提权"]')!;
  expect(sudo.closest("details")?.open).toBe(true);
  await act(async () => sudo.click());
  await act(async () => container.querySelector<HTMLElement>('[role="option"]')!.click());
  vi.mocked(tauriInvoke).mockResolvedValueOnce({ ...catalog, references: catalog.references.slice(0, 1) });
  await act(async () => container.querySelector<HTMLButtonElement>(".ssh-form > .btn-row .btn--primary")!.click());
  expect(saveSsh).toHaveBeenCalledWith(expect.objectContaining({ id: "ssh-a", sudo: undefined }), false);
  expect(container.querySelectorAll(".cred-host")).toHaveLength(1);
  expect(container.querySelector('input[type="password"]')).toBe(password);
  expect(password.value).toBeTruthy();
  expect(container.innerHTML).not.toContain(password.value);
});

it("edits the chosen credential and refreshes both SSH pickers without saving the SSH draft", async () => {
  const invoke = vi.mocked(tauriInvoke).mockResolvedValue(catalog);
  const save = vi.fn();
  await act(async () => root.render(<SshHostForm embedded initial={sharedHost} existing={[sharedHost]}
    onBack={vi.fn()} backLabel="取消" onSave={save} />));
  const name = container.querySelector<HTMLInputElement>('[aria-label="昵称"]')!;
  await act(async () => {
    Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")!.set!.call(name, "draft");
    name.dispatchEvent(new Event("input", { bubbles: true }));
  });
  await act(async () => container.querySelector<HTMLButtonElement>(".ssh-picker button")!.click());
  expect(container.querySelector<HTMLInputElement>('[aria-label="密码名称"]')!.value).toBe("lab");
  invoke.mockResolvedValue({ credentials: [{ ...sharedEntry, name: "updated" }] });
  await act(async () => container.querySelector<HTMLButtonElement>(".cred-manager .btn--primary")!.click());
  expect(invoke).toHaveBeenCalledWith("interactive_credentials", { edit: expect.objectContaining({ action: "save", id: "pw" }) });
  expect([...container.querySelectorAll<HTMLInputElement>('.ssh-picker [role="combobox"]')].map(o => o.value)).toEqual(["updated", "updated"]);
  expect(container.querySelector<HTMLInputElement>('[aria-label="昵称"]')!.value).toBe("draft");
  expect(save).not.toHaveBeenCalled();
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
  await act(async () => container.querySelector<HTMLInputElement>('[role="combobox"]')!.click());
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
  vi.mocked(tauriInvoke).mockRejectedValueOnce("名称已存在");
  await act(async () => container.querySelector<HTMLButtonElement>(".btn--primary")!.click());
  expect(container.querySelector('[aria-label="密码名称"]')?.getAttribute("aria-invalid")).toBe("true");
  expect(container.querySelector<HTMLInputElement>('input[type="password"]')!.value).toBe(secret);
  expect(container.innerHTML).not.toContain(secret);
  vi.mocked(tauriInvoke).mockResolvedValueOnce({credentials: [...rows, {id:"c", name:"new", purposes:["login"]}]});
  await act(async () => container.querySelector<HTMLButtonElement>(".btn--primary")!.click());
  expect(change).toHaveBeenCalledWith("c");
  expect(editing).toHaveBeenLastCalledWith(false);
  expect(container.innerHTML.includes(secret)).toBe(false);
  expect(tauriInvoke).toHaveBeenLastCalledWith("interactive_credentials", {edit:expect.objectContaining({purposes:["login"], require_confirmation:true})});
});

it.each([true, false])("tests the current SSH draft without saving (new=%s)", async isNew => {
  const host = { id: "lab", host: "old.local", username: "root", port: 22, auth: { type: "agent" as const }, endpoints: [] };
  const onSave = vi.fn();
  const invoke = vi.mocked(tauriInvoke).mockResolvedValue({ credentials: [] });
  await act(async () => root.render(<SshHostForm initial={isNew ? null : host} existing={[host]}
    onSave={onSave} onBack={vi.fn()} backLabel="取消" />));
  const button = () => container.querySelector<HTMLButtonElement>(".ssh-test-btn")!;
  const change = async (value: string) => {
    const input = container.querySelector<HTMLInputElement>('input[aria-label="主机"]')!;
    await act(async () => {
      Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")!.set!.call(input, value);
      input.dispatchEvent(new Event("input", { bubbles: true }));
    });
  };
  expect(button().disabled).toBe(isNew);
  await change("new.local");
  invoke.mockResolvedValueOnce("SHA256:test");
  await act(async () => button().click());
  const draft = expect.objectContaining({ id: isNew ? "" : "lab", host: "new.local", username: "root", port: 22 });
  expect(invoke).toHaveBeenLastCalledWith("ssh_test_draft", { draft, verified: undefined });
  expect(container.textContent).toContain("SHA256:test");
  invoke.mockResolvedValueOnce(null);
  await act(async () => button().click());
  expect(invoke).toHaveBeenLastCalledWith("ssh_test_draft", { draft, verified: "SHA256:test" });
  expect(container.textContent).toContain("登录成功");
  await change("next.local");
  expect(container.textContent).not.toContain("登录成功");
  let finish!: () => void;
  invoke.mockImplementationOnce(() => new Promise(resolve => { finish = () => resolve(null); }));
  await act(async () => button().click());
  expect(button().disabled).toBe(true);
  await change("final.local");
  invoke.mockRejectedValueOnce("认证失败");
  await act(async () => button().click());
  await act(async () => finish());
  expect(container.textContent).toContain("认证失败");
  expect(container.textContent).not.toContain("登录成功");
  expect(onSave).not.toHaveBeenCalled();
});

it("keeps advanced SSH settings when folded and reports invalid MAC drafts in the summary", async () => {
  vi.mocked(tauriInvoke).mockResolvedValue({ credentials: [] });
  const onCommit = vi.fn();
  const host = {
    id: "lab", host: "edge.local", username: "root", port: 22, auth: { type: "agent" as const },
    mac: "02:00:00:00:00:11", sudo: { id: "a", fingerprint: "pin" }, allowLegacyMac: true, endpoints: [],
  };
  await act(async () => root.render(<SshEditDialog host={host} existing={[host]} onCommit={onCommit} onClose={vi.fn()} />));
  const sections = [...container.querySelectorAll("details")];
  expect(sections.map(d => d.open)).toEqual([false, false, false]);
  const summaries = sections.map(d => d.querySelector("summary")!);
  expect(summaries[0].textContent).toContain(host.mac);
  expect(summaries[1].textContent).toContain("已配置 sudo 密码");
  expect(summaries[2].textContent).toContain("HMAC-SHA1");
  const save = container.querySelector<HTMLButtonElement>(".ssh-form > .btn-row .btn--primary")!;
  const draft = async (value: string) => {
    sections[0].open = true;
    const input = sections[0].querySelector("input")!;
    await act(async () => {
      Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")!.set!.call(input, value);
      input.dispatchEvent(new Event("input", { bubbles: true }));
    });
    sections[0].open = false;
  };
  await draft("02:00");
  expect(summaries[0].textContent).toContain("格式有误");
  expect(save.disabled).toBe(true);
  await draft("");
  expect(summaries[0].textContent).toContain("待解除绑定");
  await draft("02:00:00:00:00:22");
  expect(summaries[0].textContent).toContain("待保存");
  await act(async () => save.click());
  expect(onCommit).toHaveBeenCalledWith(expect.objectContaining({ mac: "02:00:00:00:00:22", sudo: host.sudo, allowLegacyMac: true }), false);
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
  expect(container.textContent).toContain("网卡 MAC 地址");
  expect(container.textContent).toContain("SSH 消息认证算法（HMAC-SHA1）");
  expect(container.querySelector("details")?.open).toBe(false);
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

it("shows allowed uses and counts devices independently of SSH labels and repeated bindings", async () => {
  vi.mocked(tauriInvoke).mockResolvedValueOnce({
    credentials: [
      { id: "a", name: "lab", purposes: ["login", "sudo", "key_passphrase"], require_confirmation: false },
      { id: "b", name: "legacy", require_confirmation: true },
      { id: "c", name: "mixed", purposes: ["login", "interactive"], require_confirmation: false },
    ],
    references: [
      ["a", "login", "same", "1"], ["a", "sudo", "same", "1"],
      ["a", "key_passphrase", "other", "2"], ["a", "login", "same", "3"],
      ["c", "login", "same", "4"],
    ],
  });
  await act(async () => root.render(<InteractiveCredentials links={[
    { id: "group", name: "Lab", members: ["ssh:1", "ssh:2", "service:3"] },
  ]} />));
  const [lab, legacy, mixed] = container.querySelectorAll<HTMLButtonElement>(".cred-entry");
  expect([...lab.querySelectorAll(".cred-tag")].map(tag => tag.textContent)).toEqual(["SSH 登录", "sudo 提权", "私钥解密"]);
  expect(lab.textContent).toContain("关联 2 台设备");
  expect(lab.textContent).not.toContain("免确认");
  expect(legacy.textContent).toContain("Agent 交互式代填");
  expect(legacy.textContent).toContain("每次确认");
  expect(legacy.textContent).toContain("未关联设备");
  expect(mixed.textContent).toContain("免确认");
  expect(mixed.textContent).toContain("关联 1 台设备");
  await act(async () => lab.click());
  expect(container.textContent).toContain("关联 2 台设备 · 4 处引用");
  expect(container.querySelector<HTMLButtonElement>(".cred-remove")!.disabled).toBe(true);
});

it("defaults global creation to SSH login only and clears a cancelled draft", async () => {
  vi.mocked(tauriInvoke).mockResolvedValue({ credentials: [] });
  await act(async () => root.render(<InteractiveCredentials />));
  const click = (label: string) => act(async () => [...container.querySelectorAll("button")].find(b => b.textContent?.trim() === label)!.click());
  await click("添加密码");
  const purposes = [...container.querySelectorAll<HTMLInputElement>('input[type="checkbox"]:checked')];
  expect(purposes.map(c => c.closest("label")?.textContent?.trim())).toEqual(["SSH 登录"]);
  const input = container.querySelector<HTMLInputElement>('input[type="password"]')!;
  input.value = crypto.randomUUID();
  await click("取消");
  expect(input.value).toBe("");
  await click("添加密码");
  expect(container.querySelector<HTMLInputElement>('input[type="password"]')!.value).toBe("");
});

it("retains a failed edit only in the input, retries with the same password and preserves legacy purposes", async () => {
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
  expect(input.value).toBe(secret);
  expect(container.innerHTML).not.toContain(secret);
  expect(container.textContent).toContain("操作失败");
  vi.mocked(tauriInvoke).mockResolvedValueOnce({ credentials: [] });
  await act(async () => container.querySelector<HTMLButtonElement>(".btn--primary")!.click());
  expect(tauriInvoke).toHaveBeenLastCalledWith("interactive_credentials", {
    edit: expect.objectContaining({ password: secret, purposes: ["interactive"] }),
  });
  expect(input.value).toBe("");
});

it("saves unverified direct use independently from listing", async () => {
  const unverified = { allow_list: false, allow_auto: false };
  vi.mocked(tauriInvoke).mockResolvedValueOnce({ credentials: [], unverified });
  await act(async () => root.render(<InteractiveCredentials />));
  expect(container.querySelector(".cred-policy-settings")).toBeNull();
  await act(async () => container.querySelector<HTMLButtonElement>(".cred-security")!.click());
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
