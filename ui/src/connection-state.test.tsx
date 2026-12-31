// @vitest-environment happy-dom
import { act } from "react";
import { createRoot } from "react-dom/client";
import { expect, it, vi } from "vitest";
import { useServiceActions } from "./connection-state";

it("waits for snapshots, suppresses duplicate requests and accepts a late connection", async () => {
  vi.useFakeTimers();
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  const dev = { id: "hub", host: "lab", port: 1234 };
  const notify = vi.fn();
  const request = vi.fn(async () => {});
  let actions!: ReturnType<typeof useServiceActions>;
  function Panel({ online }: { online: boolean }) {
    actions = useServiceActions([dev], { hub: online }, notify);
    return null;
  }
  const root = createRoot(document.createElement("div"));
  try {
    act(() => root.render(<Panel online={false} />));
    await act(async () => {
      actions.run(dev, true, request);
      actions.run(dev, true, request);
    });
    expect(request).toHaveBeenCalledTimes(1);
    expect(actions.state(dev).label).toBe("连接中…");
    expect(notify).not.toHaveBeenCalled();
    act(() => { vi.advanceTimersByTime(15000); });
    expect(actions.state(dev).message).toContain("尚未确认连接");
    act(() => root.render(<Panel online />));
    expect(actions.state(dev)).toEqual({ label: "已连接", tone: "ok" });
    await act(async () => actions.run(dev, false, async () => { throw "设备忙"; }));
    expect(actions.state(dev).message).toContain("设备忙");
    expect(actions.state(dev).label).toBe("已连接");
    await act(async () => actions.run(dev, false, request));
    act(() => root.render(<Panel online={false} />));
    expect(notify).toHaveBeenCalledWith(true, "lab 已断开");
    await act(async () => actions.run(dev, true, request));
    dev.host = "updated";
    act(() => root.render(<Panel online={false} />));
    notify.mockClear();
    act(() => { vi.advanceTimersByTime(15000); });
    expect(notify).not.toHaveBeenCalled();
    expect(actions.state(dev).label).toBe("未连接");
  } finally {
    act(() => root.unmount());
    vi.useRealTimers();
    vi.unstubAllGlobals();
  }
});
