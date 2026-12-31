// The shutter (Windows): checks that the native window shows the right picture and hands over to the picker page, and
// measures how soon the frozen screen is up. Windows only; needs bun (it calls user32 directly).
//
//   cd app && bunx tauri build --no-bundle --config '{"identifier":"app.grabbit.dev"}'
//   bun ../spikes/p22-shutter.mjs test                    every check below
//   bun ../spikes/p22-shutter.mjs bench [runs]            shutter on and off, pages kept ready
//   bun ../spikes/p22-shutter.mjs cold [runs]             the same, the first capture after a start
//
// The build needs its own identifier: with the normal one the installed Grabbit would answer instead. This starts a copy
// of the build with a throwaway config, stops only that copy, and moves neither the mouse nor your settings. Nothing
// it captures is kept. `test` puts one small picture on the clipboard, then puts back the text that was there.
import { dlopen, FFIType as T, ptr } from "bun:ffi";
import { copyFileSync, existsSync, mkdirSync, readdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { execFileSync, spawn } from "node:child_process";
import { join } from "node:path";

const [cmd = "test", n] = process.argv.slice(2);
const DIR = join(process.env.TEMP, "grabbit-shutter-test"), PORT = 9377;
const LOG = join(process.env.LOCALAPPDATA, "app.grabbit.dev", "logs", "grabbit.log");
const EXE = join(DIR, "grabbit-shutter-test.exe");
const built = process.env.GRABBIT_EXE ?? join(import.meta.dir, "..", "app", "src-tauri", "target", "release", "grabbit.exe");
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

const { symbols: u } = dlopen("user32.dll", {
  SetProcessDpiAwarenessContext: { args: [T.i64], returns: T.i32 },
  FindWindowExW: { args: [T.u64, T.u64, T.ptr, T.ptr], returns: T.u64 },
  GetWindowThreadProcessId: { args: [T.u64, T.ptr], returns: T.u32 },
  IsWindowVisible: { args: [T.u64], returns: T.i32 },
  GetWindowRect: { args: [T.u64, T.ptr], returns: T.i32 },
  PostMessageW: { args: [T.u64, T.u32, T.u64, T.i64], returns: T.i32 },
  GetForegroundWindow: { args: [], returns: T.u64 },
  GetLastInputInfo: { args: [T.ptr], returns: T.i32 },
  GetDC: { args: [T.u64], returns: T.u64 },
  ReleaseDC: { args: [T.u64, T.u64], returns: T.i32 },
  GetSystemMetrics: { args: [T.i32], returns: T.i32 },
  keybd_event: { args: [T.u8, T.u8, T.u32, T.u64], returns: T.void },
});
const { symbols: gdi } = dlopen("gdi32.dll", { GetPixel: { args: [T.u64, T.i32, T.i32], returns: T.u32 } });
const { symbols: k32 } = dlopen("kernel32.dll", { GetTickCount: { args: [], returns: T.u32 } });
u.SetProcessDpiAwarenessContext(-4n);

const wide = (s) => new Uint16Array([...s].map((c) => c.charCodeAt(0)).concat(0));
/** The visible top-level windows of a class that belong to our copy, with their place on the desktop. */
function windows(cls) {
  const name = wide(cls), out = [], pid = new Uint32Array(1), r = new Int32Array(4);
  for (let h = 0n; (h = BigInt(u.FindWindowExW(0n, h, ptr(name), null)));) {
    u.GetWindowThreadProcessId(h, ptr(pid));
    if (pid[0] !== app?.pid || !u.IsWindowVisible(h)) continue;
    u.GetWindowRect(h, ptr(r));
    out.push({ h, x: r[0], y: r[1], w: r[2] - r[0], h2: r[3] - r[1] });
  }
  return out;
}
const shutters = () => windows("GrabbitShutter");
const pagesUp = () => windows("Tauri Window");

/** Waits until nobody has touched the mouse or keyboard for a few seconds, so the test doesn't get in the way. */
async function quiet() {
  const info = new Uint32Array([8, 0]);
  for (let i = 0; i < 120; i++) { u.GetLastInputInfo(ptr(info)); if (((k32.GetTickCount() - info[1]) >>> 0) > 3000) return; await sleep(500); }
  throw new Error("the computer is in use; try again later");
}

let app;
async function startApp({ shutter = true, instant = true, hotkey = "" } = {}) {
  const cfg = join(DIR, "config");
  rmSync(cfg, { recursive: true, force: true });
  mkdirSync(join(DIR, "shots"), { recursive: true }); mkdirSync(cfg, { recursive: true });
  const hotkeys = { Capture: hotkey, CaptureScreen: "", CaptureRepeat: "", Record: "", ReplaySave: "", Steps: "", History: "" };
  writeFileSync(join(cfg, "settings.json"), JSON.stringify({ hotkeys, instant_capture: instant, auto_update: false, smart_names: false, index_text: false, save_folder: join(DIR, "shots"), video_folder: join(DIR, "shots"), hold_to_record_ms: 900 }));
  const env = { ...process.env, GRABBIT_CONFIG: cfg, WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS: `--remote-debugging-port=${PORT}` };
  if (!shutter) env.GRABBIT_NO_SHUTTER = "1"; else delete env.GRABBIT_NO_SHUTTER;
  app = spawn(EXE, [], { env, stdio: "ignore" });
  await sleep(instant ? 7000 : 2500);   // `prepare` trims memory 5 s in
  if (app.exitCode != null) throw new Error(`the app ended with ${app.exitCode}`);
}
async function stopApp() { if (!app) return; const done = new Promise((r) => app.once("exit", r)); app.kill(); await done; app = null; await sleep(700); }
const run = (arg) => spawn(EXE, [arg], { stdio: "ignore", env: { ...process.env, GRABBIT_CONFIG: join(DIR, "config") } });

const logText = () => { try { return readFileSync(LOG, "utf8"); } catch { return ""; } };
const ms = (s) => { const m = /([\d.]+)(ms|µs|s)\b/.exec(s); return Number(m[1]) * { ms: 1, "µs": 0.001, s: 1000 }[m[2]]; };
async function waitFor(f, limit = 6000) { const t = Date.now(); while (Date.now() - t < limit) { const v = await f(); if (v) return v; await sleep(20); } return null; }

const targets = async () => { try { return await (await fetch(`http://127.0.0.1:${PORT}/json`)).json(); } catch { return []; } };
async function ev(t, expression) {
  const ws = new WebSocket(t.webSocketDebuggerUrl);
  await new Promise((r, j) => { ws.onopen = r; ws.onerror = j; });
  const v = await new Promise((r) => { ws.onmessage = (e) => r(JSON.parse(e.data)); ws.send(JSON.stringify({ id: 1, method: "Runtime.evaluate", params: { expression, awaitPromise: true, returnByValue: true } })); });
  ws.close();
  if (v.result?.exceptionDetails) throw new Error(v.result.exceptionDetails.exception?.description ?? "page error");
  return v.result?.result?.value;
}
const STATE = `(() => { const q = (i) => document.getElementById(i); return { label: window.__TAURI_INTERNALS__.metadata.currentWindow.label, ready: document.body.classList.contains("ready"), bar: !q("bar").hidden, size: q("size").hidden ? "" : q("size").textContent, left: parseFloat(q("size").style.left), hint: q("hint").hidden ? "" : q("hint").textContent, focus: document.hasFocus(), k: devicePixelRatio, w: innerWidth }; })()`;
/** Pages still loading are left out. */
async function pages() { return (await Promise.all((await targets()).filter((t) => t.url.includes("picker.html")).map((t) => ev(t, STATE).then((s) => ({ t, ...s }), () => null)))).filter(Boolean); }

/** Without the pages of a capture over a capture. */
const basePages = async () => (await pages()).filter((x) => x.label.startsWith("picker-"));

const lp = (x, y) => BigInt(((y & 0xffff) << 16 | (x & 0xffff)) >>> 0);
const post = (s, m, w = 0, x = 0, y = 0) => u.PostMessageW(s.h, m, BigInt(w), lp(x, y));
const MOVE = 0x200, DOWN = 0x201, UP = 0x202, RDOWN = 0x204, KEY = 0x100, CTRL = 8, ESC = 0x1b;
function drag(s, x0, y0, x1, y1, mods = 0) {
  post(s, MOVE, mods, x0, y0); post(s, DOWN, mods | 1, x0, y0);
  for (let i = 1; i <= 6; i++) post(s, MOVE, mods | 1, x0 + (x1 - x0) * i / 6, y0 + (y1 - y0) * i / 6);
  post(s, UP, mods, x1, y1);
}

let failed = 0;
const check = (name, ok, extra = "") => { console.log(`${ok ? "PASS" : "FAIL"} ${name}${extra === "" ? "" : `  (${extra})`}`); if (!ok) failed++; };
const screens = u.GetSystemMetrics(80);   // SM_CMONITORS

/** Starts a capture and waits until every screen has its shutter. */
async function capture(arg = "capture") {
  await quiet();
  run(arg);
  if (!(await waitFor(() => shutters().length === screens))) throw new Error(`${shutters().length} shutters for ${screens} screens`);
  return shutters().sort((a, b) => a.x - b.x || a.y - b.y);
}
const gone = () => waitFor(() => !shutters().length && !pagesUp().length, 3000);
/** The page that took over, once the shutter has left every screen. */
const taken = () => waitFor(async () => !shutters().length && (await pages()).find((p) => p.bar), 5000);
async function close() { for (const t of (await targets()).filter((t) => t.url.includes("picker.html"))) await ev(t, "window.__TAURI_INTERNALS__.invoke('picker_cancel')").catch(() => {}); await gone(); await sleep(150); }

/** Compares points of what's on the monitor (dimmed by the shutter) with the captured frame. Only differences leave here. */
async function samePicture(s) {
  const page = (await waitFor(async () => { const p = await pages(); return p.length && p.every((x) => x.ready) ? p : null; }))[0].t;
  const pts = Array.from({ length: 48 }, (_, i) => [Math.floor(s.w * (0.04 + 0.92 * ((i * 0.618) % 1))), Math.floor(s.h2 * (0.12 + 0.84 * (i / 48)))]);
  const want = await ev(page, `(async () => { for (let i = 0; i < ${screens}; i++) { const f = await window.__TAURI_INTERNALS__.invoke("picker_info", { frame: i });
    if (f.x !== ${s.x} || f.y !== ${s.y}) continue;
    const b = new Uint8Array(await (await fetch("http://grabbit.localhost/frame/" + i)).arrayBuffer());
    return ${JSON.stringify(pts)}.map(([x, y]) => { const o = (y * f.width + x) * 4; return [b[o], b[o + 1], b[o + 2]]; }); } })()`);
  if (!want) return { bad: "frame not found" };
  const dc = u.GetDC(0n);
  let off = 0; const seen = new Set();
  pts.forEach(([x, y], i) => {
    const c = gdi.GetPixel(dc, s.x + x, s.y + y), got = [c & 255, c >> 8 & 255, c >> 16 & 255];
    seen.add(want[i].join());
    // Either dimmed by 42 % or, inside the window under the mouse, as it is.
    const d = (f) => Math.max(...got.map((v, j) => Math.abs(v - want[i][j] * f)));
    if (Math.min(d(0.58), d(1)) > 6) off++;
  });
  u.ReleaseDC(0n, dc);
  return { off, of: pts.length, colours: seen.size };
}

async function test() {
  await startApp({ hotkey: "Control+Alt+Shift+F24" });
  let s = await capture();
  check("a shutter on every screen", s.length === screens, s.map((x) => `${x.w}x${x.h2}@${x.x},${x.y}`).join(" "));
  for (const x of s) { const r = await samePicture(x); check(`right picture, right way up, on ${x.w}x${x.h2}`, r.off <= 3 && r.colours > 1, JSON.stringify(r)); }
  check("no picker page on screen yet", pagesUp().length === 0);
  check("a shutter has the keyboard", s.some((x) => x.h === BigInt(u.GetForegroundWindow())));
  post(s[0], KEY, ESC);
  check("Esc closes it", await gone());

  // Every screen, so scale and rotation are all covered.
  for (let i = 0; i < screens; i++) {
    s = await capture();
    drag(s[i], 300, 340, 700, 600);
    const p = await taken();
    check(`drag on screen ${i + 1} arrives exactly`, p?.size === "400 × 260" && Math.abs(p.left * p.k - 300) < 0.6, `${p?.size} at ${p && p.left * p.k}`);
    if (!i) { check("the page has the keyboard", await waitFor(async () => (await pages()).find((x) => x.bar)?.focus, 1500)); check("pages cover every screen", pagesUp().length >= screens, pagesUp().length); }
    await close();
  }

  s = await capture();
  const t0 = Date.now();
  drag(s[0], 900, 700, 500, 400);
  let p = await taken();
  check("dragging up and left", p?.size === "400 × 300", `${p?.size}, page up ${Date.now() - t0} ms after letting go`);
  await close();

  // Before the page can be ready: the drag is over the moment the first shutter shows.
  await quiet(); run("capture");
  const first = await waitFor(() => shutters()[0]);
  drag(first, 200, 200, 500, 400);
  p = await taken();
  check("a drag before the page is ready", p?.size === "300 × 200", p?.size);
  await close();

  s = await capture();
  post(s[0], KEY, 0x46);
  p = await taken();
  // The page works in CSS pixels, so with a fractional scale its own F can round to one pixel more.
  const [fw, fh] = (p?.size ?? "").split(" × ").map(Number);
  check("F takes the whole screen", Math.abs(fw - s[0].w) <= 1 && Math.abs(fh - s[0].h2) <= 1, p?.size);
  await close();

  s = await capture();
  drag(s[0], 200, 200, 600, 500);
  post(s[0], KEY, 0x27); post(s[0], KEY, 0x27);
  p = await taken();
  check("arrow keys typed during the handover move the area", p?.size === "400 × 300" && Math.abs(p.left - 200 / p.k - 2) < 0.1, p && p.left - 200 / p.k);
  await close();

  s = await capture();
  drag(s[0], 200, 200, 600, 500);
  post(s[0], KEY, ESC);
  await waitFor(() => !shutters().length);
  await sleep(300);
  const after = await pages();
  check("Esc typed during the handover drops the area", after.length === screens && after.every((x) => !x.bar && x.ready), JSON.stringify(after.map((x) => x.bar)));
  await close();

  // Sent the moment the shutter is up, which may be before the windows have been listed.
  for (let i = 0; i < screens; i++) {
    s = await capture();
    const at = [s[i].w >> 1, s[i].h2 >> 1];
    post(s[i], DOWN, 1, ...at); post(s[i], UP, 0, ...at);
    p = await taken();
    const want = p && await ev(p.t, `window.__TAURI_INTERNALS__.invoke("picker_info", { frame: 0 }).then((f) => { const s = ${JSON.stringify({ x: s[i].x, y: s[i].y, w: s[i].w, h: s[i].h2 })}, x = s.x + ${at[0]}, y = s.y + ${at[1]};
      const w = f.windows.find((w) => x >= w.x && y >= w.y && x < w.x + w.width && y < w.y + w.height);
      if (!w) return s.w + " × " + s.h;
      return (Math.min(s.x + s.w, w.x + w.width) - Math.max(s.x, w.x)) + " × " + (Math.min(s.y + s.h, w.y + w.height) - Math.max(s.y, w.y)); })`);
    check(`a click on screen ${i + 1} takes the window there, or all of it`, !!p && p.size === want, `${p?.size}, want ${want}`);
    await close();
  }

  s = await capture();
  post(s[0], RDOWN, 2, 300, 300);
  check("right-click closes it", await gone());

  s = await capture();
  drag(s[0], 100, 100, 101, 101);
  await sleep(300);
  check("a click without a drag still hands over", !!(await taken()));
  await close();

  s = await capture("record");
  drag(s[0], 300, 300, 700, 600);
  p = await taken();
  const rec = p && await ev(p.t, `document.querySelector("#bar .slot.primary span")?.textContent`);
  check("record mode: the wheel offers Record", rec === "Record", rec);
  await close();

  // The capture key again while the first shutter is up: a second picker over the first.
  // (A press while the first is still starting is ignored, as it always was.)
  s = await capture();
  await waitFor(async () => { const p = await pages(); return p.length === screens && p.every((x) => x.ready); });
  await sleep(300);
  run("capture");
  check("capture over a capture", await waitFor(async () => (await pages()).some((x) => x.label.startsWith("over-") && x.ready), 8000));
  await sleep(300);
  check("no shutter left behind it", shutters().length === 0);
  for (const x of await pages()) if (x.label.startsWith("over-")) { await ev(x.t, "window.__TAURI_INTERNALS__.invoke('picker_cancel')"); break; }
  await sleep(300);
  await close();

  // The real capture key (one nobody has), held down: the picker turns into the recording picker.
  await quiet();
  const keys = [0x11, 0x12, 0x10, 0x87];
  for (const k of keys) u.keybd_event(k, 0, 0, 0n);
  await sleep(1500);
  for (const k of keys.toReversed()) u.keybd_event(k, 0, 2, 0n);
  await waitFor(async () => (await pages()).every((x) => x.ready));
  const hints = (await pages()).filter((x) => x.label.startsWith("picker-")).map((x) => x.hint);
  check("holding the capture key turns it into Record", hints.length > 0 && hints.every((h) => h.startsWith("Drag the area to record")), hints[0]);
  await close();

  // Quick, repeated use leaves nothing on screen.
  let shown = 0;
  for (let i = 0; i < 6; i++) { run("capture"); const x = await waitFor(() => shutters()[0]); if (x) shown++; await sleep(i * 40); if (x) post(x, KEY, ESC); await gone(); await sleep(200); }
  await sleep(600);
  check("six quick cancels: each showed, nothing is left", shown === 6 && !shutters().length && !pagesUp().length, shown);

  // Closed right after the page took over, and again at once: the first one's late clean-up must not touch the second.
  let kept = 0;
  for (let i = 0; i < 6; i++) {
    s = await capture();
    drag(s[0], 300, 300, 600, 500);
    const pg = await waitFor(async () => pagesUp().length === screens && (await pages()).find((x) => x.bar));
    if (pg) await ev(pg.t, "window.__TAURI_INTERNALS__.invoke('picker_cancel')");
    run("capture");
    await waitFor(() => shutters().length === screens);
    await sleep(300);
    if (shutters().length === screens) kept++;
    if (shutters()[0]) post(shutters()[0], KEY, ESC);
    await gone();
    await sleep(200);
  }
  check("a capture straight after another keeps its shutter", kept === 6, `${kept} of 6`);

  // A page whose picture won't decode: it says so, and Esc still closes it.
  const all = (await targets()).filter((t) => t.url.includes("picker.html"));
  for (const t of all) await ev(t, `window.__real = window.createImageBitmap; window.createImageBitmap = () => Promise.reject(new Error("test"));`);
  s = await capture();
  post(s[0], KEY, 0x46);
  check("no picture: the page takes over with its message", await waitFor(async () => !shutters().length && pagesUp().length === screens && (await basePages()).every((x) => x.hint.startsWith("Couldn't open")), 6000));
  await ev(all[0], `void dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", code: "Escape" }))`);
  check("no picture: Esc closes it", await gone());
  for (const t of all) await ev(t, "window.createImageBitmap = window.__real; 1");

  // All the way: drag, Enter, a file and the clipboard.
  s = await capture();
  drag(s[0], 40, 40, 100, 80);
  await taken();
  const p2 = (await pages()).find((x) => x.bar);
  const before = readdirSync(join(DIR, "shots")).length, old = join(DIR, "clipboard.xml");
  const ps = (c) => execFileSync("powershell", ["-NoProfile", "-STA", "-Command", `Add-Type -AssemblyName System.Windows.Forms; ${c}`], { encoding: "utf8" }).trim();
  ps(`$o = @{}; foreach ($f in 'UnicodeText','HTML Format') { if ([Windows.Forms.Clipboard]::ContainsData($f)) { $o[$f] = [Windows.Forms.Clipboard]::GetData($f) } }; $o | Export-Clixml '${old}'`);
  await ev(p2.t, `dispatchEvent(new KeyboardEvent("keydown", { key: "Enter", code: "Enter" }))`);
  check("Enter copies and saves it", await waitFor(() => readdirSync(join(DIR, "shots")).length > before, 5000));
  check("everything closes after it", await gone());
  await sleep(300);
  const copied = ps("$i = [Windows.Forms.Clipboard]::GetImage(); if ($i) { \"$($i.Width)x$($i.Height)\" }");
  check("the picture is on the clipboard", copied === "60x40", copied);
  ps(`$o = Import-Clixml '${old}'; if ($o.Count) { $d = New-Object Windows.Forms.DataObject; foreach ($f in $o.Keys) { $d.SetData($f, [string]$o[$f]) }; [Windows.Forms.Clipboard]::SetDataObject($d, $true) }`);

  // One page crashed: the others carry on, and its screen isn't left covered.
  const dead = (await basePages())[0];
  const ws = new WebSocket(dead.t.webSocketDebuggerUrl); await new Promise((r) => { ws.onopen = r; }); ws.send(JSON.stringify({ id: 1, method: "Page.crash" })); await sleep(1500); ws.close();
  await quiet(); run("capture");
  await waitFor(() => shutters().length === screens);
  // (Which screen the dead page belonged to isn't known: drag on one, and if that one is dead the watchdog has to help.)
  drag(shutters()[0], 300, 300, 600, 500);
  check("a crashed page: no screen stays covered", await waitFor(() => !shutters().length, 7000));
  await stopApp();

  // Off, the page shows by itself as before.
  await startApp({ shutter: false });
  await quiet(); run("capture");
  check("shutter off: the page shows itself", await waitFor(() => pagesUp().length >= screens, 6000), pagesUp().length);
  check("shutter off: no native window", shutters().length === 0);
  await close();
  await stopApp();
}

const stats = (v) => { const s = [...v].sort((a, b) => a - b); return s.length ? `min ${s[0].toFixed(1)}  median ${((s[(s.length - 1) >> 1] + s[s.length >> 1]) / 2).toFixed(1)}  max ${s.at(-1).toFixed(1)} ms  (n=${s.length})` : "none"; };
/** One capture; how long until the first (under the mouse) and last shutter, or until the page was drawn. */
async function measure() {
  await quiet();
  const from = logText().length;
  run("capture");
  await waitFor(() => /picker shown after/.test(logText().slice(from)), 9000);
  await sleep(250);
  const lines = logText().slice(from).split("\n");
  const sh = lines.filter((l) => l.includes("shutter shown after")).map((l) => ({ ms: ms(l.split("shown after")[1]), here: l.includes("under the mouse") }));
  const page = lines.find((l) => l.includes("picker shown after"));
  if (process.env.TRACE) console.log(lines.filter((l) => l.includes("] TR ")||l.includes("shown after")).map((l) => l.split("INFO] ")[1]).join("\n") + "\n");
  await close();
  return { here: sh.find((x) => x.here)?.ms, last: sh.length ? Math.max(...sh.map((x) => x.ms)) : undefined, page: page && ms(page.split("shown after")[1]) };
}
async function bench(cold) {
  const runs = Number(n ?? (cold ? 4 : 12)), all = { on: [], off: [] };
  // Alternating, so a busy moment hits both alike.
  for (let block = 0; block < (cold ? runs : 2); block++) for (const mode of block % 2 ? ["off", "on"] : ["on", "off"]) {
    await startApp({ shutter: mode === "on", instant: !cold });
    for (let i = 0; i < (cold ? 1 : Math.ceil(runs / 2)); i++) all[mode].push(await measure());
    await stopApp();
  }
  const col = (m, k) => { const v = all[m].map((x) => x[k]).filter((x) => x != null), miss = all[m].length - v.length; return stats(v) + (miss ? `  MISSING ${miss}` : ""); };
  console.log(`${cold ? "first capture after a start" : "pages kept ready"}
  before (page drawn)                 ${col("off", "page")}
  after  (screen under the mouse up)  ${col("on", "here")}
  after  (every screen up)            ${col("on", "last")}
  after  (page drawn, behind it)      ${col("on", "page")}`);
}

if (!existsSync(built)) { console.error("build first, see the top of this file"); process.exit(2); }
mkdirSync(DIR, { recursive: true });
copyFileSync(built, EXE);
try {
  if (cmd === "test") { await test(); console.log(failed ? `${failed} FAILED` : "ALL PASS"); }
  else await bench(cmd === "cold");
} catch (e) { console.error("STOPPED:", e.message); failed++; } finally {
  await stopApp();
  rmSync(DIR, { recursive: true, force: true, maxRetries: 5, retryDelay: 300 });
}
process.exit(failed ? 1 : 0);
