import type { Terminal } from "@xterm/xterm";

type Edit = { x: number; text: string };

export function installCursorPreview(term: Terminal) {
  const screen = term.element?.querySelector<HTMLElement>(".xterm-screen");
  const layer = document.createElement("div");
  const erase = document.createElement("span");
  const caret = document.createElement("i");
  layer.className = "terminal-preview";
  layer.setAttribute("aria-hidden", "true");
  layer.append(erase, caret);
  screen?.append(layer);
  let row = -1;
  let start = 0;
  let end = 0;
  let confirmed: Edit | undefined;
  let history = false;
  const pending: Edit[] = [];
  let timeout: ReturnType<typeof setTimeout> | undefined;
  let active: ReturnType<typeof setTimeout> | undefined;

  function clear() {
    if (timeout !== undefined) {
      clearTimeout(timeout);
      timeout = undefined;
      screen?.classList.remove("cursor-preview");
      erase.replaceChildren();
      erase.hidden = true;
    }
    confirmed = undefined;
    pending.length = 0;
  }

  function reset() {
    row = -1;
    history = false;
    clear();
    if (active !== undefined) {
      clearTimeout(active);
      active = undefined;
      screen?.classList.remove("input-active");
    }
  }

  function currentRow() {
    const b = term.buffer.active;
    if (b.type !== "normal" || b.viewportY !== b.baseY || b.cursorX >= term.cols) return -1;
    const index = b.baseY + b.cursorY;
    return b.getLine(index)?.isWrapped ? -1 : index;
  }

  function read(): Edit | undefined {
    const b = term.buffer.active;
    const line = b.getLine(row);
    if (!line || b.cursorX < start || b.cursorX > end || end >= term.cols) return;
    let text = "";
    for (let i = start; i < end; i++) {
      const cell = line.getCell(i);
      if (!cell || cell.getWidth() !== 1 || cell.isInvisible() || cell.isInverse()) return;
      const c = cell.getChars() || " ";
      if (!/^[ -~]$/.test(c)) return;
      text += c;
    }
    return { x: b.cursorX, text };
  }

  function show(edit: Edit) {
    const b = term.buffer.active;
    const theme = term.options.theme;
    if (!pending.length) {
      layer.style.top = b.cursorY * 100 / term.rows + "%";
      layer.style.height = 100 / term.rows + "%";
      caret.style.backgroundColor = theme?.cursor ?? "currentColor";
      erase.hidden = true;
    }
    caret.style.left = edit.x * 100 / term.cols + "%";
    const previous = pending[pending.length - 1] ?? confirmed;
    if (previous && previous.text !== edit.text) {
      let first = 0;
      while (first < edit.text.length && previous.text[first] === edit.text[first]) first++;
      const left = Math.min(first + start, erase.hidden ? end : Number(erase.dataset.left));
      erase.dataset.left = String(left);
      erase.style.left = left * 100 / term.cols + "%";
      erase.style.width = (end - left) * 100 / term.cols + "%";
      erase.style.backgroundColor = theme?.background ?? "#000";
      erase.style.color = theme?.foreground ?? "#fff";
      erase.style.fontFamily = term.options.fontFamily ?? "monospace";
      erase.style.fontSize = (term.options.fontSize ?? 15) + "px";
      erase.style.gridTemplateColumns = "repeat(" + (end - left) + ",1fr)";
      erase.replaceChildren(...Array.from(edit.text.slice(left - start), c => {
        const span = document.createElement("span");
        span.textContent = c;
        return span;
      }));
      erase.hidden = false;
    }
    pending.push(edit);
    screen?.classList.add("cursor-preview");
    clearTimeout(timeout);
    timeout = setTimeout(reset, 350);
  }

  function input(data: string) {
    if (!screen) return;
    const b = term.buffer.active;
    const here = currentRow();
    if (here < 0) return reset();
    if (/^\x1b(?:\[|O)[AB]$/.test(data)) {
      if (here !== row) start = b.cursorX;
      clear();
      row = here;
      history = true;
      return;
    }
    history = false;
    if (/^[ -~]+$/.test(data) && data.length <= term.cols) {
      if (here !== row || b.cursorX < start || b.cursorX > end) {
        reset();
        row = here;
        start = end = b.cursorX;
      } else if (pending.length) {
        end = start + pending[pending.length - 1].text.length;
        clear();
      }
      end = Math.min(term.cols, end + data.length);
      if (active === undefined) screen.classList.add("input-active");
      clearTimeout(active);
      active = setTimeout(() => {
        screen.classList.remove("input-active");
        active = undefined;
      }, 400);
      return;
    }
    const back = data === "\x7f" || data === "\b";
    const del = data === "\x1b[3~";
    const step = data === "\x1b[D" || data === "\x1bOD" ? -1
      : data === "\x1b[C" || data === "\x1bOC" ? 1 : 0;
    if ((!step && !back && !del) || row !== here || pending.length >= 64) return reset();
    if (!pending.length) confirmed = read();
    const from = pending[pending.length - 1] ?? confirmed;
    if (!from) return reset();
    const x = from.x + (back ? -1 : step);
    if (x < start || x > start + from.text.length) return;
    if (step) return show({ x, text: from.text });
    const i = x - start;
    if (i >= from.text.length) return;
    const line = b.getLine(here);
    if (!line || line.translateToString(true, end).trimEnd().length) return reset();
    show({ x, text: from.text.slice(0, i) + from.text.slice(i + 1) });
  }

  const render = term.onRender(() => {
    if (history) {
      if (currentRow() !== row || term.buffer.active.cursorX < start) return reset();
      end = term.buffer.active.cursorX;
      return;
    }
    if (!pending.length) return;
    if (currentRow() !== row) return reset();
    const actual = read();
    if (!actual) return reset();
    const matches = (edit: Edit) => edit.x === actual.x && edit.text.padEnd(end - start) === actual.text;
    const index = pending.findIndex(matches);
    if (index < 0) {
      if (!confirmed || !matches(confirmed)) reset();
      return;
    }
    confirmed = pending[index];
    pending.splice(0, index + 1);
    if (!pending.length) {
      end = start + confirmed.text.length;
      clear();
    }
  });
  const resize = term.onResize(reset);
  const scroll = term.onScroll(reset);
  return {
    input,
    reset,
    dispose() {
      reset();
      render.dispose();
      resize.dispose();
      scroll.dispose();
      layer.remove();
    },
  };
}
