// @vitest-environment happy-dom
import { act } from "react";
import { createRoot } from "react-dom/client";
import { expect, it, vi } from "vitest";
import { SettingsPage } from "./settings-page";

vi.mock("../lib", async (importOriginal) => ({
  ...await importOriginal<typeof import("../lib")>(),
  isTauri: () => true,
  tauriInvoke: vi.fn().mockResolvedValue({ credentials: [] }),
}));

it("renders password management in the settings pane and keeps Escape inside editing", async () => {
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  const container = document.body.appendChild(document.createElement("div"));
  const root = createRoot(container);
  const onClose = vi.fn();
  const render = (showServer: boolean) => root.render(
    <SettingsPage initialCategory="appearance" version="test" connConfig={{ host: "localhost", port: 18700 }}
      srvSettings={null} onConnChange={vi.fn()} onSaveSrv={vi.fn()} showServer={showServer} onClose={onClose} />
  );
  try {
    await act(async () => render(false));
    expect(container.textContent).not.toContain("密码管理");
    await act(async () => render(true));
    const open = [...container.querySelectorAll<HTMLButtonElement>("nav button")]
      .find(button => button.textContent === "密码管理")!;
    await act(async () => open.click());
    expect(open.getAttribute("aria-current")).toBe("page");
    const pane = container.querySelector('.dlg-settings__list [data-cat="credentials"]')!;
    expect(pane.querySelector('[aria-label="搜索密码"]')).toBeTruthy();
    expect(container.querySelectorAll('[role="dialog"]')).toHaveLength(1);
    await act(async () => pane.querySelector<HTMLButtonElement>(".btn--primary")!.click());
    expect(pane.querySelector('input[type="password"]')).toBeTruthy();
    await act(async () => { window.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape" })); });
    expect(pane.querySelector('input[type="password"]')).toBeNull();
    expect(pane.querySelector('[aria-label="搜索密码"]')).toBeTruthy();
    expect(onClose).not.toHaveBeenCalled();
    await act(async () => container.querySelector<HTMLButtonElement>("nav button")!.click());
    expect(container.querySelector('[data-cat="credentials"]')).toBeNull();
  } finally {
    act(() => root.unmount());
    container.remove();
    vi.unstubAllGlobals();
  }
});
