// SPDX-License-Identifier: GPL-3.0-or-later
// TermOS in a browser (D-184). What TermOS draws comes as runs of cells and is
// painted on a canvas; keys and clicks go back. Everything others wrote is put
// in as text, never as markup.
"use strict";

const $ = (id) => document.getElementById(id);
const el = (tag, cls, text) => {
  const e = document.createElement(tag);
  if (cls) e.className = cls;
  if (text !== undefined) e.textContent = text;
  return e;
};
const MAC = /Mac|iPhone|iPad/.test(navigator.platform);
const TOUCH = matchMedia("(pointer: coarse)").matches;
const BG = 0x14161c;

// ----- what the address brought along ------------------------------------
// It stays out of the history, and never goes to the server by itself.
const hash = new URLSearchParams(location.hash.slice(1));
let code = hash.get("code");
// A link stays with its tab, so that the page can be loaded again.
if (hash.get("look")) sessionStorage.setItem("look", hash.get("look"));
else if (code) sessionStorage.removeItem("look");
const link = sessionStorage.getItem("look");
// The half of what signs this device in that only this page can read: a
// browser shows the cookie, the other half, to other ports of a computer too.
const own = () => localStorage.getItem("key") ?? "";
if (location.hash) history.replaceState(null, "", location.pathname);

let me = null;
let session = null;
let rights = "look";

// ----- colours -------------------------------------------------------------
const ANSI = ["#2a2e3a", "#f7768e", "#9ece6a", "#e0af68", "#7aa2f7", "#bb9af7", "#7dcfff", "#c0caf5",
  "#565f89", "#ff8fa3", "#b5e48c", "#ffd08a", "#9dbcff", "#d0b3ff", "#a5e1ff", "#ffffff"];
const FG = "#dfe3ee";
const hex = (n) => "#" + n.toString(16).padStart(6, "0");
function color(n, none) {
  if (n < 0) return none;
  if (n < 16) return ANSI[n];
  if (n < 232) {
    const v = [0, 95, 135, 175, 215, 255], i = n - 16;
    return hex((v[Math.floor(i / 36)] << 16) | (v[Math.floor(i / 6) % 6] << 8) | v[i % 6]);
  }
  if (n < 256) { const g = 8 + (n - 232) * 10; return hex((g << 16) | (g << 8) | g); }
  return hex(n & 0xffffff);
}
const BOLD = 1, DIM = 2, ITALIC = 4, LINES = 0xf8, REVERSE = 512, HIDDEN = 1024, STRIKE = 2048;
function style([fg, bg, ul, attrs, url]) {
  let f = color(fg, FG), b = color(bg, hex(BG));
  if (attrs & REVERSE) [f, b] = [b, f];
  return { f, b, u: color(ul, f), attrs, url };
}

// ----- the screen ------------------------------------------------------------
const canvas = $("canvas"), paper = $("paper"), ctx = canvas.getContext("2d", { alpha: false });
const FONT = "ui-monospace, 'SF Mono', Menlo, Consolas, 'DejaVu Sans Mono', 'Liberation Mono', monospace";
let fontSize = Number(localStorage.getItem("font")) || (TOUCH ? 12 : 14);
let cols = 0, rows = 0, cells = [], styles = [], cursor = null, links = new Map();
let images = new Map(), parts = new Map(), placed = [];
let cw = 8, ch = 16, base = 12, dpr = 1, drawn = 0;
// What the canvas has as its font; it forgets it with each new size.
let font = "";
const PLAIN = style([-1, -1, -1, 0, 0]);

function measure(size) {
  dpr = window.devicePixelRatio || 1;
  ctx.font = `${size * dpr}px ${FONT}`;
  font = "";
  const m = ctx.measureText("MMMMMMMMMM");
  cw = Math.max(1, Math.round(m.width / 10));
  ch = Math.max(1, Math.round(size * dpr * 1.25));
  const up = m.fontBoundingBoxAscent ?? size * dpr, down = m.fontBoundingBoxDescent ?? 0;
  base = Math.round((ch - up - down) / 2 + up);
  drawn = size;
}

// Who types gives the session this window's size; who looks sees it as it is.
function room() {
  measure(fontSize);
  const r = paper.getBoundingClientRect();
  return { cols: Math.floor((r.width * dpr) / cw), rows: Math.floor((r.height * dpr) / ch) };
}

// The size at which the whole session fits, for who looks; A+ goes beyond it.
let zoom = 0;
function fit() {
  if (rights === "all" || !cols) return measure(fontSize);
  const w = paper.clientWidth, h = paper.clientHeight;
  measure(10);
  const byWidth = (w * dpr * 10) / (cw * cols), byHeight = (h * dpr * 10) / (ch * rows);
  const whole = TOUCH ? byWidth : Math.min(byWidth, byHeight);
  measure(Math.max(3, Math.min(40, whole * 1.15 ** zoom)));
  // Cells are whole pixels, so that can be a little too much.
  for (let s = drawn; zoom === 0 && cw * cols > w * dpr + 1 && s > 3; s *= 0.97) measure(s);
}

function resized() {
  const w = cols * cw, h = rows * ch;
  if (canvas.width !== w || canvas.height !== h) {
    canvas.width = w; canvas.height = h;
    font = "";
    canvas.style.width = `${w / dpr}px`; canvas.style.height = `${h / dpr}px`;
  }
  paint(0, rows);
}

const blank = () => ({ s: " ", w: 1, y: PLAIN });
function grid(c, r) {
  cols = c; rows = r;
  cells = Array.from({ length: r }, () => Array.from({ length: c }, blank));
}

function frame(f) {
  const fresh = f.clear || f.c !== cols || f.r !== rows;
  if (fresh) { grid(f.c, f.r); placed = []; }
  if (f.restyle) styles = [];
  for (const y of f.y ?? []) styles.push(style(y));
  const touched = new Set();
  for (const [row, col, ...runs] of f.s) {
    const line = cells[row];
    if (!line) continue;
    touched.add(row);
    let x = col;
    for (let i = 0; i < runs.length; i += 2) {
      const y = styles[runs[i]] ?? PLAIN, text = runs[i + 1];
      for (const l of text) {
        const [s, w] = typeof l === "string" ? [l, 1] : l;
        if (x < cols) line[x] = { s, w, y };
        for (let k = 1; k < w && x + k < cols; k++) line[x + k] = { s: "", w: 0, y };
        x += w;
      }
    }
  }
  if (f.l) links = new Map(f.l);
  const was = cursor;
  cursor = f.u ?? null;
  for (const c of [was, cursor]) if (c) touched.add(c[1]);
  if (f.i) {
    for (const p of [...placed, ...f.i]) for (let y = p[2]; y < p[2] + p[4]; y++) touched.add(y);
    placed = f.i;
  }
  for (const p of placed) {
    for (let y = p[2]; y < p[2] + p[4]; y++) {
      if (touched.has(y)) { for (let k = p[2]; k < p[2] + p[4]; k++) touched.add(k); break; }
    }
  }
  if (fresh) { fit(); resized(); } else {
    for (const y of touched) paint(y, y + 1, true);
    pictures();
  }
  if (TOUCH && rights !== "all" && fresh && !paper.scrollTop) paper.scrollTop = paper.scrollHeight;
}

function paint(from, to, later) {
  for (let y = from; y < to; y++) {
    const line = cells[y];
    if (!line) continue;
    // Backgrounds first: letters may reach over their cell.
    for (let x = 0; x < cols;) {
      const b = line[x].y.b;
      let n = 1;
      while (x + n < cols && line[x + n].y.b === b) n++;
      ctx.fillStyle = b;
      ctx.fillRect(x * cw, y * ch, n * cw, ch);
      x += n;
    }
    for (let x = 0; x < cols; x++) letter(line[x], x, y);
  }
  if (cursor && cursor[1] >= from && cursor[1] < to) point();
  if (!later) pictures();
}

function letter(c, x, y, over) {
  const { attrs } = c.y, px = x * cw, py = y * ch, w = Math.max(1, c.w) * cw;
  if (c.w && c.s !== " " && !(attrs & HIDDEN)) {
    ctx.fillStyle = over ?? c.y.f;
    ctx.globalAlpha = attrs & DIM ? 0.6 : 1;
    if (!lines(c.s, px, py, w)) {
      const want = `${attrs & ITALIC ? "italic " : ""}${attrs & BOLD ? "bold " : ""}${drawn * dpr}px ${FONT}`;
      if (want !== font) { ctx.font = want; font = want; }
      ctx.fillText(c.s, px, py + base, w);
    }
    ctx.globalAlpha = 1;
  }
  const thick = Math.max(1, Math.round(ch / 16));
  if (attrs & LINES) { ctx.fillStyle = c.y.u; ctx.fillRect(px, py + Math.min(ch - thick, base + thick), w, thick); }
  if (attrs & STRIKE) { ctx.fillStyle = c.y.f; ctx.fillRect(px, py + Math.round(ch * 0.55), w, thick); }
}

// Frames and blocks join their neighbours only when they fill the cell: fonts
// leave gaps. Each is the weight of its arms: left, up, right, down.
const BOX = {};
for (const [arms, of] of Object.entries({
  1010: "─╌┄┈", 2020: "━╍┅┉", "0101": "│╎┆┊", "0202": "┃╏┇┋", "0011": "┌╭", "0022": "┏", 1001: "┐╮", 2002: "┓",
  "0110": "└╰", "0220": "┗", 1100: "┘╯", 2200: "┛", "0111": "├", "0222": "┣", 1101: "┤", 2202: "┫",
  1011: "┬", 2022: "┳", 1110: "┴", 2220: "┻", 1111: "┼", 2222: "╋", 1000: "╴", "0100": "╵", "0010": "╶", "0001": "╷",
  3030: "═", "0303": "║", "0033": "╔", 3003: "╗", "0330": "╚", 3300: "╝", "0333": "╠", 3303: "╣", 3033: "╦", 3330: "╩", 3333: "╬",
})) for (const c of of) BOX[c] = [...arms].map(Number);
const EIGHTHS = "▁▂▃▄▅▆▇█", LEFTS = "▏▎▍▌▋▊▉", QUARTERS = { "▖": 4, "▗": 8, "▘": 1, "▙": 13, "▚": 9, "▛": 7, "▜": 11, "▝": 2, "▞": 6, "▟": 14 };
function lines(s, x, y, w) {
  const arms = BOX[s];
  const r = (a, b, c, d) => ctx.fillRect(Math.round(a), Math.round(b), Math.round(a + c) - Math.round(a), Math.round(b + d) - Math.round(b));
  if (arms) {
    const t = Math.max(1, Math.round(ch / 16)), mx = x + Math.floor(w / 2), my = y + Math.floor(ch / 2);
    const arm = (weight, dir) => {
      if (!weight) return;
      const thick = weight === 2 ? t * 2 : t, offs = weight === 3 ? [-t, t] : [0];
      for (const o of offs) {
        const e = thick + (weight === 3 ? t : 0);
        if (dir === 0) ctx.fillRect(x, my + o, mx - x + e, thick);
        if (dir === 1) ctx.fillRect(mx + o, y, thick, my - y + e);
        if (dir === 2) ctx.fillRect(mx - (weight === 3 ? t : 0), my + o, x + w - mx + (weight === 3 ? t : 0), thick);
        if (dir === 3) ctx.fillRect(mx + o, my - (weight === 3 ? t : 0), thick, y + ch - my + (weight === 3 ? t : 0));
      }
    };
    arms.forEach(arm);
    return true;
  }
  let i = EIGHTHS.indexOf(s);
  if (i >= 0) { r(x, y + ch - (ch * (i + 1)) / 8, w, (ch * (i + 1)) / 8); return true; }
  i = LEFTS.indexOf(s);
  if (i >= 0) { r(x, y, (w * (i + 1)) / 8, ch); return true; }
  if (s === "▀") { r(x, y, w, ch / 2); return true; }
  if (s === "▐") { r(x + w / 2, y, w / 2, ch); return true; }
  i = "░▒▓".indexOf(s);
  if (i >= 0) { const a = ctx.globalAlpha; ctx.globalAlpha = a * (i + 1) * 0.25; r(x, y, w, ch); ctx.globalAlpha = a; return true; }
  const q = QUARTERS[s];
  if (q) {
    for (const [bit, a, b] of [[1, 0, 0], [2, 1, 0], [4, 0, 1], [8, 1, 1]]) if (q & bit) r(x + (a * w) / 2, y + (b * ch) / 2, w / 2, ch / 2);
    return true;
  }
  return false;
}

function point() {
  const [x, y, shape] = cursor, c = cells[y]?.[x];
  if (!c) return;
  const t = Math.max(1, Math.round(cw / 6)), w = Math.max(1, c.w) * cw;
  ctx.fillStyle = FG;
  if (shape === "bar") ctx.fillRect(x * cw, y * ch, t, ch);
  else if (shape === "underline") ctx.fillRect(x * cw, (y + 1) * ch - t, w, t);
  else { ctx.fillRect(x * cw, y * ch, w, ch); letter(c, x, y, hex(BG)); }
}

function pictures() {
  for (const [id, x, y, w, h, sx, sy, sw, sh] of placed) {
    const img = images.get(id);
    if (img && sw && sh) ctx.drawImage(img, sx, sy, sw, sh, x * cw, y * ch, w * cw, h * ch);
  }
}

async function picture(buf) {
  const v = new DataView(buf), id = v.getUint32(0, true), last = v.getUint8(4) === 1;
  const all = parts.get(id) ?? [];
  all.push(buf.slice(5));
  if (!last) { parts.set(id, all); return; }
  parts.delete(id);
  try {
    images.set(id, await createImageBitmap(new Blob(all, { type: "image/png" })));
    pictures();
  } catch { /* its place stays empty */ }
}

// ----- the connection --------------------------------------------------------
let ws = null, wait = 1000, again = 0, waiting = [];
const say = (m) => { if (ws?.readyState === WebSocket.OPEN) ws.send(JSON.stringify(m)); };
const line = (text) => { $("line").textContent = text ?? ""; $("line").hidden = !text; };

function connect() {
  clearTimeout(again);
  if (ws) { ws.onclose = null; ws.close(); }
  const at = new URL("/live", location.href);
  at.protocol = at.protocol === "https:" ? "wss:" : "ws:";
  if (session) at.searchParams.set("session", session);
  // `+` would be a letter there.
  ws = new WebSocket(at.href.replaceAll("+", "%20"));
  ws.binaryType = "arraybuffer";
  waiting = [];
  ws.onopen = () => {
    if (link) say({ t: "link", token: link });
    const r = room();
    say({
      t: "hello", key: link ? undefined : own(), cols: Math.max(1, r.cols), rows: Math.max(1, r.rows), cell: [cw, ch], bg: BG,
      calm: matchMedia("(prefers-reduced-motion: reduce)").matches,
    });
  };
  ws.onmessage = (e) => {
    if (typeof e.data !== "string") { picture(e.data); return; }
    const m = JSON.parse(e.data);
    if (m.t === "frame") {
      // Drawn when the browser draws: a page nobody sees asks for no more.
      if (waiting.push(m) === 1) requestAnimationFrame(draw);
    } else (HEARD[m.t] ?? (() => {}))(m);
  };
  ws.onclose = () => lost("The connection was lost. Trying again…");
}

function draw() {
  const all = waiting;
  waiting = [];
  for (const f of all) { frame(f); say({ t: "shown" }); }
}

function lost(why) {
  ws = null;
  line(why);
  clearTimeout(again);
  if (document.hidden) return;
  again = setTimeout(connect, wait);
  wait = Math.min(wait * 2, 15000);
}

const HEARD = {
  hello(m) {
    wait = 1000;
    line();
    session = m.session;
    rights = m.rights;
    images = new Map(); parts = new Map(); styles = []; cols = 0;
    images.clear();
    const types = rights === "all";
    $("screen").classList.toggle("types", types);
    $("keys").hidden = !types;
    $("bar").hidden = !(types && TOUCH) || $("screen").hidden;
    $("tab-agents").hidden = rights === "look";
    $("rights").textContent = types ? "" : link ? "shared, to look at" : "looking";
    $("more").hidden = Boolean(link);
    document.title = `${m.session} · TermOS`;
    sessions();
    if (types && !TOUCH) $("keys").focus();
  },
  bye(m) {
    ws.onclose = null;
    ws.close();
    if (m.why === "again") { connect(); return; }
    if (link) { sessionStorage.removeItem("look"); ended(m.why); return; }
    if (m.why === "sign-in" || m.why === "signed out") { start(); return; }
    // The session ended, say: another one may be there.
    session = null;
    lost(`${m.why}. Trying again…`);
  },
  free(m) { images.get(m.id)?.close(); images.delete(m.id); },
  async copy(m) {
    try { await navigator.clipboard.writeText(m.text); toast("Copied"); }
    catch { toast("Copied in TermOS", "Copy here too", () => navigator.clipboard?.writeText(m.text)); }
  },
  open(m) {
    let url;
    try { url = new URL(m.url); } catch { return; }
    if (!["http:", "https:", "mailto:"].includes(url.protocol)) return;
    toast(url.href, "Open", () => window.open(url.href, "_blank", "noopener,noreferrer"));
  },
  bell() { navigator.vibrate?.(40); },
  agents(m) { agents(m.rows); },
  answered(m) {
    // Not taken: it can be answered again, if it is still there.
    if (m.error) { toast(m.error); waits.get(m.q)?.(); }
    waits.delete(m.q);
    pause();
  },
};

function ended(why) {
  $("desk").hidden = true;
  $("door").hidden = false;
  $("door").replaceChildren(el("h1", "", "TermOS"), el("p", "", why));
}

let hide = 0;
function toast(text, action, f) {
  const t = $("toast"), b = t.querySelector("button");
  t.querySelector("span").textContent = text;
  b.hidden = !action;
  b.textContent = action ?? "";
  b.onclick = () => { t.hidden = true; f?.(); };
  t.hidden = false;
  clearTimeout(hide);
  hide = setTimeout(() => { t.hidden = true; }, action ? 10000 : 3500);
}

// ----- keys and clicks -------------------------------------------------------
const keys = $("keys");
// Something to delete: a phone's keyboard says nothing of a Backspace else.
const REST = "\u200b\u200b";
let held = 0;
const rest = () => { keys.value = REST; keys.setSelectionRange(REST.length, REST.length); };
function press(k, m = 0) {
  say({ t: "key", k, m: m | held });
  if (held) { held = 0; for (const b of document.querySelectorAll("[data-mod]")) b.setAttribute("aria-pressed", "false"); }
}
function typed(text) {
  const all = [...text.replaceAll("\u200b", "")];
  if (all.length > 64) { say({ t: "paste", text: all.join("") }); return; }
  for (const c of all) press(c === "\n" ? "Enter" : c === "\t" ? "Tab" : c);
}
const NAMED = new Set(["Enter", "Tab", "Backspace", "Escape", "ArrowLeft", "ArrowRight", "ArrowUp", "ArrowDown",
  "Home", "End", "PageUp", "PageDown", "Insert", "Delete"]);
const mods = (e) => (e.shiftKey ? 1 : 0) | (e.ctrlKey ? 2 : 0) | (e.altKey ? 4 : 0) | (e.metaKey ? 8 : 0);

keys.addEventListener("keydown", (e) => {
  if (e.isComposing || e.keyCode === 229) return;
  // The browser's own: copying, pasting and its shortcuts on a Mac.
  if (e.metaKey) return;
  if (e.ctrlKey && e.shiftKey && /^[cvi]$/i.test(e.key)) return;
  const named = NAMED.has(e.key) || /^F\d+$/.test(e.key);
  if (named) { e.preventDefault(); press(e.key, mods(e)); return; }
  if (e.getModifierState("AltGraph") || !(e.ctrlKey || e.altKey)) return;
  let k = e.key;
  // A Mac's Option key writes other letters.
  if (MAC && e.altKey) k = /^Key([A-Z])$/.exec(e.code)?.[1].toLowerCase() ?? /^Digit(\d)$/.exec(e.code)?.[1] ?? k;
  if ([...k].length !== 1) return;
  e.preventDefault();
  press(k, mods(e));
});
keys.addEventListener("input", (e) => {
  if (e.isComposing) return;
  if (e.inputType?.startsWith("delete")) press("Backspace");
  else if (e.inputType === "insertLineBreak") press("Enter");
  else typed(e.data ?? keys.value);
  rest();
});
keys.addEventListener("compositionend", (e) => { typed(e.data); rest(); });
keys.addEventListener("paste", (e) => {
  e.preventDefault();
  const text = e.clipboardData.getData("text/plain");
  if (text) say({ t: "paste", text });
});
keys.addEventListener("focus", () => { rest(); say({ t: "focus", on: true }); });
keys.addEventListener("blur", () => say({ t: "focus", on: false }));

const BUTTONS = ["left", "middle", "right"];
const at = (e) => {
  const r = canvas.getBoundingClientRect();
  const x = Math.floor(((e.clientX - r.left) * dpr) / cw), y = Math.floor(((e.clientY - r.top) * dpr) / ch);
  return { x: Math.max(0, Math.min(cols - 1, x)), y: Math.max(0, Math.min(rows - 1, y)) };
};
let down = null, last = "";
const mouse = (k, e) => say({ t: "mouse", k, ...at(e), m: mods(e) });
const types = () => rights === "all";
canvas.addEventListener("pointerdown", (e) => {
  if (!types()) return;
  e.preventDefault();
  if (e.pointerType === "touch") { down = { touch: true, y: e.clientY, moved: false }; return; }
  keys.focus();
  canvas.setPointerCapture(e.pointerId);
  down = { button: BUTTONS[e.button] ?? "left" };
  mouse(`down-${down.button}`, e);
});
canvas.addEventListener("pointermove", (e) => {
  if (!types()) return;
  if (down?.touch) {
    const step = (ch / dpr) * 1.5, by = e.clientY - down.y;
    if (Math.abs(by) < step) return;
    down.moved = true;
    down.y = e.clientY;
    mouse(by > 0 ? "wheelup" : "wheeldown", e);
    return;
  }
  const p = at(e), here = `${p.x},${p.y}`;
  if (here === last) return;
  last = here;
  mouse(down ? `drag-${down.button}` : "move", e);
});
const up = (e) => {
  if (!types() || !down) return;
  if (!down.touch) mouse(`up-${down.button}`, e);
  else if (!down.moved && e.type === "pointerup") { mouse("down-left", e); mouse("up-left", e); keys.focus(); }
  down = null;
};
canvas.addEventListener("pointerup", up);
canvas.addEventListener("pointercancel", up);
canvas.addEventListener("contextmenu", (e) => { if (types()) e.preventDefault(); });
let turned = 0;
canvas.addEventListener("wheel", (e) => {
  if (!types()) return;
  e.preventDefault();
  turned += e.deltaMode === 1 ? e.deltaY * 20 : e.deltaY;
  while (Math.abs(turned) >= 40) { mouse(turned > 0 ? "wheeldown" : "wheelup", e); turned -= Math.sign(turned) * 40; }
}, { passive: false });

for (const b of document.querySelectorAll("#bar button")) {
  // The keyboard stays open.
  b.addEventListener("pointerdown", (e) => e.preventDefault());
  b.addEventListener("click", () => {
    if (b.dataset.key) { press(b.dataset.key); return; }
    held ^= Number(b.dataset.mod);
    b.setAttribute("aria-pressed", String(Boolean(held & Number(b.dataset.mod))));
  });
}

let settle = 0;
new ResizeObserver(() => {
  clearTimeout(settle);
  settle = setTimeout(() => {
    if ($("screen").hidden) return;
    if (types()) { const r = room(); if (r.cols > 0 && r.rows > 0) say({ t: "resize", ...r }); }
    else if (cols) { fit(); resized(); }
  }, 80);
}).observe(paper);

function size(by) {
  if (types()) {
    fontSize = Math.max(7, Math.min(32, fontSize + by));
    localStorage.setItem("font", String(fontSize));
    say({ t: "resize", ...room() });
  } else zoom = Math.max(0, Math.min(12, zoom + by));
  if (cols) { fit(); resized(); }
}
$("smaller").onclick = () => size(-1);
$("larger").onclick = () => size(1);

// ----- agents ----------------------------------------------------------------
const KINDS = {
  permission: "May it do this?", question: "It asks:", plan: "Is this plan right?",
  "sign-in": "It wants you to sign in:", address: "May it go to this address?", other: "It asks:",
};
const STATES = { asking: "needs you", failed: "failed", done: "is done", finished: "finished", working: "works", idle: "waits for a message", running: "runs" };
const shown = new Map(), waits = new Map();
const ago = (s) => s < 60 ? "now" : s < 3600 ? `${Math.floor(s / 60)} min` : `${Math.floor(s / 3600)} h`;

// After a tap, and when the cards have moved, no button works for a moment: a
// finger on its way was meant for what was there before.
let still = 0;
const looks = new Set();
function pause() {
  still = Date.now() + 700;
  for (const look of looks) look();
  setTimeout(() => { for (const look of looks) look(); }, 720);
}
const places = () => [...document.querySelectorAll(".choices")].map((c) => Math.round(c.getBoundingClientRect().top + $("agents").scrollTop)).join();

function agents(all) {
  const was = places();
  const asking = all.filter((a) => a.state === "asking").length;
  $("asking").textContent = asking;
  $("asking").hidden = !asking;
  $("no-agents").hidden = all.length > 0;
  const keep = new Set();
  let before = null;
  for (const a of all) {
    keep.add(a.k);
    // Only what is new is made anew: what the user reads stays where it is.
    const same = JSON.stringify([a.state, a.title, a.folder, a.session, a.note, a.progress, a.behind, a.q?.id, a.q?.can]);
    let c = shown.get(a.k);
    if (c?.same !== same) {
      const e = card(a);
      if (c) c.e.replaceWith(e);
      c = { same, e };
      shown.set(a.k, c);
    }
    const next = before ? before.nextSibling : $("cards").firstChild;
    if (next !== c.e) $("cards").insertBefore(c.e, next);
    before = c.e;
  }
  for (const [k, c] of shown) if (!keep.has(k)) { c.e.remove(); shown.delete(k); }
  if (places() !== was) pause();
}

function card(a) {
  const c = el("article", `card ${a.state}`);
  const h = el("h2", "", a.name);
  const how = a.state === "working" && a.progress !== undefined ? `works, ${a.progress}%` : STATES[a.state] ?? a.state;
  h.append(el("span", "", a.state === "asking" ? how : `${how} · ${ago(a.secs)}`));
  c.append(h);
  const where = [a.folder, a.session && `session ${a.session}`].filter(Boolean).join(" · ");
  if (where) c.append(el("p", "", where));
  if (a.title) c.append(el("p", "", a.title));
  if (a.note) c.append(el("p", "", a.note));
  if (a.q) c.append(...question(a.q));
  if (a.behind) c.append(el("p", "", `${a.behind} more after this one`));
  return c;
}

function question(q) {
  const asks = el("div", "asks");
  asks.tabIndex = 0;
  asks.append(el("pre", "", q.text));
  for (const [label, text] of q.more) asks.append(el("h3", "", label), el("pre", "", text));
  const head = el("h3", "", KINDS[q.kind] ?? KINDS.other);
  if (!q.can) {
    const why = q.cut ? "Not all of it can be shown here, so answer it where it is asked." : "Answer it where it is asked.";
    return [head, asks, el("p", "", why)];
  }
  const row = el("div", "choices");
  const button = (word, text, cls) => {
    const b = el("button", cls, text);
    b.onclick = () => {
      if (Date.now() < still) return;
      given = true;
      say({ t: "answer", q: q.id, a: word });
      b.textContent = `${text}…`;
      waits.set(q.id, () => { given = false; b.textContent = text; });
      pause();
    };
    row.append(b);
    return b;
  };
  button("deny", "Deny", "deny");
  const yes = [button("allow", "Allow", "allow")];
  if (q.always) yes.push(button("always", "Always", "allow"));
  // Yes only to what was there to read, all of it, and not to a question that
  // came up under the finger.
  const hint = el("p", "", "Scroll to the end to allow it.");
  hint.hidden = true;
  for (const b of row.children) b.disabled = true;
  let read = false, calm = false, given = false;
  const look = () => {
    if (!asks.isConnected) { if (calm) looks.delete(look); return; }
    read ||= asks.clientHeight > 0 && asks.scrollTop + asks.clientHeight >= asks.scrollHeight - 4;
    const on = calm && !given && Date.now() >= still;
    hint.hidden = read || !calm;
    row.firstChild.disabled = !on;
    for (const b of yes) b.disabled = !(on && read);
  };
  looks.add(look);
  asks.addEventListener("scroll", look);
  let timer = 0;
  new IntersectionObserver((seen, o) => {
    if (!asks.isConnected) { o.disconnect(); return; }
    clearTimeout(timer);
    if (seen.at(-1).isIntersecting) timer = setTimeout(() => { calm = true; look(); }, 700);
  }).observe(asks);
  return [head, asks, hint, row];
}

// ----- views, sessions, notifications ------------------------------------------
function view(name) {
  for (const n of ["screen", "agents"]) {
    $(n).hidden = n !== name;
    $(`tab-${n}`).setAttribute("aria-selected", String(n === name));
  }
  $("bar").hidden = !(types() && TOUCH && name === "screen");
}
$("tab-screen").onclick = () => { view("screen"); if (types() && !TOUCH) keys.focus(); };
$("tab-agents").onclick = () => view("agents");
$("more").onclick = () => {
  const open = $("menu").hidden;
  $("menu").hidden = !open;
  $("more").setAttribute("aria-expanded", String(open));
};

async function sessions() {
  if (link) return;
  me = await ask("/api/me") ?? me;
  const s = $("sessions");
  s.hidden = (me?.sessions?.length ?? 0) < 2;
  s.replaceChildren(...(me?.sessions ?? []).map((n) => {
    const o = el("option", "", n);
    o.selected = n === session;
    return o;
  }));
  offer();
}
$("sessions").onchange = (e) => { session = e.target.value; connect(); };

const standalone = () => navigator.standalone || matchMedia("(display-mode: standalone)").matches;
function offer(text) {
  const can = "serviceWorker" in navigator && "PushManager" in window && "Notification" in window;
  const b = $("alerts"), p = $("alerts-say");
  b.hidden = rights === "look" || !can;
  b.textContent = me?.alerts ? "No more notifications here" : "Tell me when an agent needs me";
  if (text !== undefined) p.textContent = text;
  else if (rights === "look") p.textContent = "";
  else if (!can && /iPhone|iPad/.test(navigator.userAgent) && !standalone()) p.textContent = "For notifications, add this page to the Home Screen first (Share, then Add to Home Screen) and open it from there.";
  else if (!can) p.textContent = "This browser shows no notifications at this address. They need an address with a certificate that the browser trusts.";
  else p.textContent = "";
}
const bytes = (s) => Uint8Array.from(atob(s.replaceAll("-", "+").replaceAll("_", "/")), (c) => c.charCodeAt(0));
$("alerts").onclick = async () => {
  try {
    const reg = await navigator.serviceWorker.register("/worker.js");
    await navigator.serviceWorker.ready;
    const old = await reg.pushManager.getSubscription();
    await old?.unsubscribe();
    if (me?.alerts) { await post("/api/alerts", null); me.alerts = false; offer("Switched off."); return; }
    if (await Notification.requestPermission() !== "granted") { offer("The browser does not allow notifications for this page. Its settings can change that."); return; }
    const sub = await reg.pushManager.subscribe({ userVisibleOnly: true, applicationServerKey: bytes(me.signer) });
    const { endpoint, keys: k } = sub.toJSON();
    await post("/api/alerts", { endpoint, p256dh: k.p256dh, auth: k.auth });
    me.alerts = true;
    offer("This device is told when an agent waits for you, fails or is done.");
  } catch (e) { offer(`That did not work: ${e.message}`); }
};
navigator.serviceWorker?.addEventListener("message", (e) => { if (e.data === "agents" && rights !== "look") view("agents"); });
$("sign-out").onclick = async () => {
  try { await (await navigator.serviceWorker?.getRegistration())?.unregister(); } catch { /* there was none */ }
  await post("/api/sign-out", null).catch(() => {});
  localStorage.removeItem("key");
  if (ws) { ws.onclose = null; ws.close(); ws = null; }
  start();
};

// ----- signing in ----------------------------------------------------------------
async function ask(path) {
  try { const r = await fetch(path, { headers: { "x-termos-key": own() } }); return r.ok ? await r.json() : null; } catch { return null; }
}
async function post(path, body) {
  const r = await fetch(path, { method: "POST", headers: { "content-type": "application/json", "x-termos-key": own() }, body: JSON.stringify(body) });
  const v = await r.json().catch(() => ({}));
  if (!r.ok) throw new Error(v.error ?? `TermOS said ${r.status}`);
  return v;
}
$("sign-in").onsubmit = async (e) => {
  e.preventDefault();
  $("door-says").textContent = "";
  try {
    const { key } = await post("/api/sign-in", { code: $("code").value });
    localStorage.setItem("key", key);
    $("code").value = "";
    start();
  }
  catch (err) { $("door-says").textContent = err.message; $("code").select(); }
};

async function start() {
  if (link) { $("desk").hidden = false; connect(); return; }
  me = await ask("/api/me");
  if (!me) { line("TermOS cannot be reached. Trying again…"); again = setTimeout(start, wait); wait = Math.min(wait * 2, 15000); return; }
  line();
  $("door").hidden = me.in;
  $("desk").hidden = !me.in;
  $("menu").hidden = true;
  if (me.in) { rights = me.rights; connect(); if (hash.has("agents") && rights !== "look") view("agents"); return; }
  view("screen");
  if (code) { $("code").value = code; code = null; $("sign-in").requestSubmit(); } else $("code").focus();
}
document.addEventListener("visibilitychange", () => {
  if (!document.hidden && !ws && !$("desk").hidden) { wait = 1000; connect(); }
});
addEventListener("online", () => { if (!ws && !$("desk").hidden) connect(); });
start();
