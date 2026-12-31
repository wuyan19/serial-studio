import { afterEach, expect, it, vi } from "vitest";
import { Window } from "happy-dom";
import type { Terminal } from "@xterm/xterm";
import { installCursorPreview } from "./cursor-preview";

function fixture() {
  vi.useFakeTimers();
  const doc = new Window().document;
  vi.stubGlobal("document", doc);
  const screen = doc.createElement("div");
  const cell = { getWidth: () => 1, isInvisible: () => 0, isInverse: () => 0 };
  const line = {
    text: "abcd",
    isWrapped: false,
    getCell: (i: number) => ({ ...cell, getChars: () => line.text[i - 4] ?? "" }),
    translateToString: (_trim: boolean, i: number) => line.text.slice(i - 4),
  };
  const b = { type: "normal", baseY: 0, viewportY: 0, cursorX: 4, cursorY: 2, getLine: () => line };
  const dispose = vi.fn();
  let render = () => {};
  const term = {
    element: { querySelector: () => screen },
    buffer: { active: b },
    cols: 100,
    rows: 10,
    options: {},
    onRender(cb: () => void) { render = cb; return { dispose }; },
    onResize: () => ({ dispose }),
    onScroll: () => ({ dispose }),
  };
  const preview = installCursorPreview(term as unknown as Terminal);
  preview.input("abcd");
  b.cursorX = 8;
  return {
    ...preview,
    b, cell, line, render, screen,
    x: () => screen.classList.contains("cursor-preview") ? screen.querySelector("i")?.style.left : undefined,
  };
}

afterEach(() => {
  vi.unstubAllGlobals();
  vi.clearAllTimers();
  vi.useRealTimers();
});

it("previews repeated arrows and direction changes without editing the terminal", () => {
  const p = fixture();
  p.input("\x1b[D");
  p.input("\x1bOD");
  expect(p.x()).toBe("6%");
  expect(p.b.cursorX).toBe(8);
  p.input("\x1bOC");
  expect(parseFloat(p.x()!)).toBeCloseTo(7);
  p.b.cursorX = 6;
  p.render();
  expect(p.x()).toBeDefined();
  p.b.cursorX = 7;
  p.render();
  expect(p.x()).toBeUndefined();
  p.dispose();
});

it("keeps the preview inside the input and cancels on edits, divergence or timeout", () => {
  const p = fixture();
  p.input("\x1b[C");
  expect(p.x()).toBeUndefined();
  for (let i = 0; i < 6; i++) p.input("\x1b[D");
  expect(p.x()).toBe("4%");
  p.input("z");
  expect(p.x()).toBeUndefined();
  const mismatch = fixture();
  mismatch.input("\x1b[D");
  mismatch.b.cursorX = 2;
  mismatch.render();
  expect(mismatch.x()).toBeUndefined();
  const stale = fixture();
  stale.input("\x1b[D");
  vi.advanceTimersByTime(350);
  expect(stale.x()).toBeUndefined();
});

it("defers to xterm in alternate buffers, scrollback, wrapped lines and wide cells", () => {
  const alternate = fixture();
  alternate.b.type = "alternate";
  const scrolled = fixture();
  scrolled.b.baseY = 1;
  const wrapped = fixture();
  wrapped.line.isWrapped = true;
  const wide = fixture();
  wide.cell.getWidth = () => 2;
  for (const p of [alternate, scrolled, wrapped, wide]) {
    p.input("\x1b[D");
    expect(p.x()).toBeUndefined();
  }
});

it("clears a pending preview when the terminal is disposed", () => {
  const p = fixture();
  p.input("\x1b[D");
  p.dispose();
  expect(p.x()).toBeUndefined();
  expect(vi.getTimerCount()).toBe(0);
});

it("previews backspace and forward delete from visible cells and reconciles merged echoes", () => {
  const p = fixture();
  p.input("\x1b[D");
  p.input("\x1b[D");
  p.input("\x7f");
  expect(p.x()).toBe("5%");
  expect(p.screen.textContent).toBe("cd");
  p.input("\x1b[3~");
  expect(p.x()).toBe("5%");
  expect(p.screen.textContent).toBe("d");
  expect(p.line.text).toBe("abcd");
  p.line.text = "ad";
  p.b.cursorX = 5;
  p.render();
  expect(p.x()).toBeUndefined();
  expect(p.screen.textContent).toBe("");
  p.input("\x1b[C");
  expect(p.x()).toBe("6%");
  p.dispose();
});

it("never prints unconfirmed input or hidden text", () => {
  const p = fixture();
  p.input("private");
  expect(p.screen.textContent).toBe("");
  p.cell.isInvisible = () => 1;
  p.input("\b");
  expect(p.x()).toBeUndefined();
  expect(p.screen.textContent).toBe("");
  p.dispose();
});

it("allows edits in a command recalled from history without crossing the prompt", () => {
  const p = fixture();
  p.input("\x1b[A");
  p.line.text = "previous";
  p.b.cursorX = 12;
  p.render();
  p.input("\x1b[D");
  p.input("\b");
  expect(p.x()).toBe("10%");
  expect(p.screen.textContent).toBe("s");
  p.reset();
  expect(p.screen.textContent).toBe("");
});

it("does not mask output after the tracked command", () => {
  const p = fixture();
  p.line.text = "abcd unrelated";
  p.input("\x7f");
  expect(p.x()).toBeUndefined();
  expect(p.screen.textContent).toBe("");
});

it("continues previewing deletions when a serial console overwrites the tail with spaces", () => {
  const p = fixture();
  for (const len of [3, 2, 1, 0]) {
    p.input("\x7f");
    expect(parseFloat(p.x()!)).toBeCloseTo(4 + len);
    p.b.cursorX--;
    p.line.text = "abcd".slice(0, len).padEnd(4);
    p.render();
    expect(p.x()).toBeUndefined();
  }
  p.dispose();
});
