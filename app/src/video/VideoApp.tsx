import { lazy, Suspense, useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import type { DrawingHandle, Timed } from "./VideoDrawing";
// Drawing on a video uses Excalidraw (1.3 MB): it loads the first time Draw is pressed.
const VideoDrawing = lazy(() => import("./VideoDrawing").then((m) => ({ default: m.VideoDrawing })));
import { save as saveDialog } from "@tauri-apps/plugin-dialog";
import { call, fileUrl, inTauri, onHostEvent, send } from "../bridge";
import { Icon, type IconName } from "../icons";

// Recording timeline: scrub, trim the ends, split, cut parts out. The edit is just a list of kept ranges;
// Grabbit's core (video.rs) renders them with ffmpeg, so nothing here touches the video file.

type Seg = { s: number; e: number; v?: number };   // v: playback speed of the part (1 = normal)
type Cue = { start: number; end: number; text: string };
type Social = { name: string; width: number; height: number };
type Meta = { social?: Social[]; cursor?: { moves: unknown[]; keys: unknown[] } | null; hasCaptions?: boolean; name: string; path?: string; url: string; duration: number; fps: number; width: number; height: number; hasAudio: boolean; bytes: number; hasSystem?: boolean; hasMic?: boolean };
type Target = "Full" | "Chat" | "Agent" | "Gif" | "Webp" | "Beautify" | `Social:${number}x${number}`;
type Action = "copy" | "save" | "saveAs" | "copyPath" | "closeSave" | "share";
type Sound = "All" | "System" | "Mic" | "None";
type HostMsg =
  | ({ type: "load" } & Meta)
  | { type: "keepAndClose" }
  | { type: "progress"; value: number; label: string }
  | { type: "done"; ok: boolean; note: string };

const MIN = 0.1; // shortest part, seconds
const post = (m: object) => void send(m);

function fmt(t: number, fine = true) {
  t = Math.max(0, t);
  const m = Math.floor(t / 60), s = t - m * 60;
  return `${m}:${fine ? s.toFixed(2).padStart(5, "0") : String(Math.floor(s)).padStart(2, "0")}`;
}
/** Timecode, hours:minutes:seconds:frames. */
const tc = (t: number, fps: number) => {
  const f = Math.max(0, Math.round(t * fps)), r = Math.max(1, Math.round(fps)), s = Math.floor(f / r);
  return [Math.floor(s / 3600), Math.floor(s / 60) % 60, s % 60, f % r].map((n) => String(n).padStart(2, "0")).join(":");
};
/** An editing tool: an icon, its name on hover (the first line of `tip`). */
function Tool({ icon, tip, on, big, ...b }: { icon: IconName; tip: string; on?: boolean; big?: boolean } & React.ButtonHTMLAttributes<HTMLButtonElement>) {
  return <button {...b} className={"tool" + (on ? " on" : "") + (big ? " big" : "")} aria-label={tip.split("\n")[0].replace(/ \(.*\)$/, "")} title={tip}><Icon name={icon} /></button>;
}
const key = (k: Seg[]) => k.map((g) => `${g.s.toFixed(3)}-${g.e.toFixed(3)}x${g.v ?? 1}`).join(",");
/** Take [a, b] ranges out of the kept parts (cut silences, cut a caption's stretch). */
const without = (k: Seg[], cuts: [number, number][]) => {
  let out = k;
  for (const [a, b] of cuts) out = out.flatMap((g) => g.e <= a || g.s >= b ? [g] : [{ ...g, e: Math.min(g.e, a) }, { ...g, s: Math.max(g.s, b) }]).filter((g) => g.e - g.s >= MIN);
  return out;
};
const FILLER = /^(?:[\s,.!?…-]*(?:um+|uh+|erm+|er|ah+|hmm+|mm+|like|you know)[\s,.!?…-]*)+$/i;

/** A button with a menu of related actions. */
function Drop({ label, primary, disabled, onMain, items }: { label: string; primary?: boolean; disabled?: boolean; onMain?: () => void; items: [string, () => void][] }) {
  const [open, setOpen] = useState(false);
  useEffect(() => {
    if (!open) return;
    const close = () => setOpen(false);
    setTimeout(() => addEventListener("click", close, { once: true }));
    return () => removeEventListener("click", close);
  }, [open]);
  return (
    <span className="drop">
      <button className={primary ? "primary" : ""} disabled={disabled} onClick={onMain ?? (() => setOpen(!open))}>{label}</button>
      {onMain && <button className={"caret" + (primary ? " primary" : "")} disabled={disabled} onClick={() => setOpen(!open)} aria-label={`More ${label}`}>▾</button>}
      {open && <div className="menu">{items.map(([t, f]) => <button key={t} onClick={() => { setOpen(false); f(); }}>{t}</button>)}</div>}
    </span>
  );
}
/** What lies between the kept parts. */
const gapsOf = (k: Seg[], dur: number) => {
  const out: Seg[] = [];
  let at = 0;
  for (const g of k) { if (g.s - at > 0.001) out.push({ s: at, e: g.s }); at = g.e; }
  if (dur - at > 0.001) out.push({ s: at, e: dur });
  return out;
};
/** The cut stretches deleted from the timeline: `closed` where it isn't kept. */
const hiddenOf = (k: Seg[], closed: Seg[], dur: number) =>
  gapsOf(k, dur).flatMap((g) => closed.map((c) => ({ s: Math.max(g.s, c.s), e: Math.min(g.e, c.e) }))).filter((g) => g.e - g.s > 0.001);
/** Joins touching ranges and sorts them. */
const union = (r: Seg[]) => {
  const out: Seg[] = [];
  for (const g of [...r].sort((a, b) => a.s - b.s)) {
    const last = out[out.length - 1];
    if (last && g.s <= last.e + 0.001) last.e = Math.max(last.e, g.e); else out.push({ s: g.s, e: g.e });
  }
  return out;
};
/** Recording time to timeline time (deleted stretches take no room), and back. */
const toView = (t: number, hidden: Seg[]) => hidden.reduce((v, h) => v - Math.max(0, Math.min(t, h.e) - h.s), t);
const fromView = (v: number, hidden: Seg[], dur: number) => {
  for (const h of hidden) { if (v < h.s || h.e > dur - 0.001) return Math.min(v, h.s); v += h.e - h.s; }
  return Math.min(v, dur);
};
type Edit = { keep: Seg[]; closed: Seg[] };
const total = (k: Seg[]) => k.reduce((a, g) => a + g.e - g.s, 0);
const clip = (k: Seg[], a: number, b: number) =>
  k.map((g) => ({ ...g, s: Math.max(g.s, a), e: Math.min(g.e, b) })).filter((g) => g.e - g.s >= MIN);

function once(el: HTMLElement, ev: string) {
  return new Promise<void>((r) => el.addEventListener(ev, () => r(), { once: true }));
}

/** Filmstrip frames, grabbed with a hidden second player so the main one never moves. */
async function makeThumbs(url: string, dur: number, n: number, got: (i: number, c: HTMLCanvasElement) => void, alive: () => boolean) {
  const v = document.createElement("video");
  v.muted = true;
  v.preload = "auto";
  v.src = url;
  await once(v, "loadeddata");
  const h = 72, w = Math.max(1, Math.round((h * v.videoWidth) / Math.max(1, v.videoHeight)));
  for (let i = 0; i < n && alive(); i++) {
    v.currentTime = Math.min(dur - 0.05, ((i + 0.5) * dur) / n);
    await once(v, "seeked");
    const c = document.createElement("canvas");
    c.width = w;
    c.height = h;
    c.getContext("2d")!.drawImage(v, 0, 0, w, h);
    got(i, c);
  }
  v.removeAttribute("src");
  v.load();
}

export function VideoApp() {
  const [meta, setMeta] = useState<Meta | null>(null);
  const [keep, setKeepState] = useState<Seg[]>([]);
  const [closed, setClosedState] = useState<Seg[]>([]);   // cut stretches deleted from the timeline
  const [sel, setSel] = useState<number | null>(null);
  const [selGap, setSelGap] = useState<number | null>(null);   // a cut stretch, by its start
  const [t, setT] = useState(0);
  const [playing, setPlaying] = useState(false);
  const [pps, setPps] = useState(100); // pixels per second
  const [fit, setFit] = useState(true);
  const [thumbs, setThumbs] = useState<HTMLCanvasElement[]>([]);
  const [busy, setBusy] = useState<{ label: string; value: number } | null>(null);
  const [note, setNote] = useState("");
  const [saved, setSaved] = useState("");
  const [sound, setSound] = useState<Sound>("All");
  const [drawing, setDrawing] = useState(false);
  const [items, setItems] = useState<Timed[]>([]);
  const [picked, setPicked] = useState<string[]>([]);
  const [drawVersion, setDrawVersion] = useState(0);
  const [savedDraw, setSavedDraw] = useState(0);
  const [box, setBox] = useState({ left: 0, top: 0, width: 1, height: 1 });
  const [fx, setFx] = useState({ zoom: false, clicks: false, keys: false });
  const [cues, setCues] = useState<Cue[] | null>(null);
  const [captionsOpen, setCaptionsOpen] = useState(false);
  const [burn, setBurn] = useState(false);
  const [targets, setTargets] = useState<string[]>([]);
  useEffect(() => { void call<string[]>("share_targets").then((t) => setTargets(t ?? [])); }, []);
  const stage = useRef<HTMLElement>(null);
  const draw = useRef<DrawingHandle | null>(null);
  const wantBlur = useRef(false);
  const drawEver = useRef(false);   // once loaded, the drawing layer stays (it holds the drawings)
  const itemsKey = useRef("");

  const video = useRef<HTMLVideoElement>(null);
  const scroller = useRef<HTMLDivElement>(null);
  const track = useRef<HTMLDivElement>(null);
  const keepRef = useRef(keep);
  const closedRef = useRef(closed);
  const past = useRef<Edit[]>([]);
  const future = useRef<Edit[]>([]);
  const drag = useRef<{ mode: "scrub" | "edge" | "note"; i: number; side: "s" | "e" | "move"; before: Seg[]; moved: boolean; x: number; wasPlaying: boolean; note?: Timed } | null>(null);
  const [dragging, setDragging] = useState(false);   // the timeline's scale holds still while an edge is dragged
  const lastAction = useRef<Action>("copy");
  keepRef.current = keep;
  closedRef.current = closed;
  const dur = meta?.duration ?? 0;
  const hidden = useMemo(() => hiddenOf(keep, closed, dur), [keep, closed, dur]);
  const shown = toView(dur, hidden);   // length of the timeline
  const X = (at: number) => toView(at, hidden) * pps;

  const setKeep = (k: Seg[]) => { keepRef.current = k; setKeepState(k); };
  const setClosed = (c: Seg[]) => { closedRef.current = c; setClosedState(c); };
  const commit = useCallback((next: Seg[], before = keepRef.current, close = closedRef.current) => {
    if (key(next) === key(before) && close === closedRef.current) return;
    past.current.push({ keep: before, closed: closedRef.current });
    future.current = [];
    setKeep(next);
    setClosed(close);
    setSelGap(null);
  }, []);
  const step = (from: Edit[], to: Edit[]) => {
    const p = from.pop();
    if (!p) return;
    to.push({ keep: keepRef.current, closed: closedRef.current });
    setKeep(p.keep);
    setClosed(p.closed);
    setSel(null);
    setSelGap(null);
  };
  const undo = () => step(past.current, future.current);
  const redo = () => step(future.current, past.current);

  // ---- host ----
  useEffect(() => {
    const onMsg = (m: HostMsg) => {
      if (m.type === "load") {
        if (!m.url && m.path) m.url = fileUrl(m.path);
        setMeta(m);
        const all = [{ s: 0, e: m.duration }];
        setKeep(all);
        setClosed([]);
        setSaved(key(all));
        document.title = `Grabbit — ${m.name}`;
      } else if (m.type === "progress") setBusy({ label: m.label, value: m.value });
      else if (m.type === "done") {
        setBusy(null);
        setNote(m.note);
        if (m.ok && lastAction.current !== "copy") { setSaved(key(keepRef.current)); setSavedDraw(drawVersionRef.current); }
      } else if (m.type === "keepAndClose") exportRef.current("closeSave", "Full");
    };
    const off = onHostEvent<HostMsg>(onMsg);
    // Outside WebView2 (dev): video.html?src=<url>
    const src = new URLSearchParams(location.search).get("src");
    if (!inTauri && src) {
      const v = document.createElement("video");
      v.src = src;
      v.addEventListener("loadedmetadata", () =>
        onMsg({ type: "load", name: src.split("/").pop() ?? "video", url: src, duration: v.duration, fps: 30, width: v.videoWidth, height: v.videoHeight, hasAudio: true, bytes: 0 }));
    }
    post({ type: "ready" });
    return off;
  }, []);

  const edited = !(keep.length === 1 && keep[0].s < 0.01 && keep[0].e > dur - 0.01 && (keep[0].v ?? 1) === 1);
  const drawVersionRef = useRef(0);
  drawVersionRef.current = drawVersion;
  useEffect(() => {
    if (meta) post({ type: "dirty", value: key(keep) !== saved || drawVersion !== savedDraw });
  }, [keep, saved, meta, drawVersion, savedDraw]);

  // Where the picture sits in the stage; the video and the drawing layer both use it. While drawing it shrinks to the
  // space inside Excalidraw's toolbar (top), style panel (left, 12.5rem on wide windows) and zoom/undo bar (bottom),
  // so none of them cover the picture.
  useLayoutEffect(() => {
    const el = stage.current;
    if (!el || !meta) return;
    const fitBox = () => {
      const W = el.clientWidth, H = el.clientHeight;
      const [t, r, b, l] = drawing ? [68, 16, 64, W >= 730 ? 232 : 16] : [0, 0, 0, 0];
      const k = Math.min((W - l - r) / meta.width, (H - t - b) / meta.height);
      const w = meta.width * k, h = meta.height * k;
      setBox({ left: l + (W - l - r - w) / 2, top: t + (H - t - b - h) / 2, width: w, height: h });
    };
    fitBox();
    const ro = new ResizeObserver(fitBox);
    ro.observe(el);
    return () => ro.disconnect();
  }, [meta, drawing]);

  // ---- filmstrip ----
  const thumbCount = useMemo(() => (meta ? Math.min(150, Math.max(8, Math.ceil(meta.duration * 2))) : 0), [meta]);
  useEffect(() => {
    if (!meta) return;
    let alive = true;
    const list: HTMLCanvasElement[] = [];
    makeThumbs(meta.url, meta.duration, thumbCount, (i, c) => { list[i] = c; setThumbs([...list]); }, () => alive).catch(() => {});
    return () => { alive = false; };
  }, [meta, thumbCount]);

  // ---- the sound's waveform for the A1 track (decoded at 8 kHz; long recordings skip it) ----
  const [wave, setWave] = useState("");
  useEffect(() => {
    if (!meta?.hasAudio || meta.duration > 900) return;
    let alive = true;
    (async () => {
      const a = await new OfflineAudioContext(1, 1, 8000).decodeAudioData(await (await fetch(meta.url)).arrayBuffer());
      const ch = a.getChannelData(0), n = Math.max(1, Math.ceil(meta.duration * 40)), step = ch.length / n, p: number[] = [];
      for (let i = 0; i < n; i++) { let m = 0; for (let j = Math.floor(i * step); j < (i + 1) * step; j++) m = Math.max(m, Math.abs(ch[j])); p.push(m); }
      const top = Math.max(...p, 1e-4);
      const y = p.map((v) => 0.48 * Math.sqrt(v / top));
      if (alive) setWave(`M0 .5${y.map((v, i) => `L${i} ${(0.5 - v).toFixed(3)}`).join("")}L${n} .5${[...y].reverse().map((v, k) => `L${n - 1 - k} ${(0.5 + v).toFixed(3)}`).join("")}Z|${n}`);
    })().catch(() => {});
    return () => { alive = false; };
  }, [meta]);

  // ---- zoom: fit the whole video unless the user zoomed ----
  useLayoutEffect(() => {
    if (!meta || !fit || !scroller.current) return;
    const fitNow = () => { if (!drag.current) setPps(Math.max(1, (scroller.current!.clientWidth - 40) / shown)); }; // 32 padding + the trim handles' overhang
    fitNow();
    const ro = new ResizeObserver(fitNow);
    ro.observe(scroller.current);
    return () => ro.disconnect();
  }, [meta, fit, shown, dragging]);

  const zoom = (f: number, around = video.current?.currentTime ?? 0) => {
    const sc = scroller.current;
    if (!sc || !meta) return;
    const fitPps = (sc.clientWidth - 32) / shown;
    const next = Math.min(400, Math.max(fitPps, pps * f));
    setFit(next <= fitPps * 1.001);
    const at = toView(around, hidden), screenX = at * pps - sc.scrollLeft;
    setPps(next);
    requestAnimationFrame(() => { sc.scrollLeft = at * next - screenX; });
  };

  // ---- playback: hop over cut parts, stop at the end of the last kept part ----
  useEffect(() => {
    if (!meta) return;
    let raf = 0;
    const loop = () => {
      const v = video.current;
      if (v) {
        let ct = v.currentTime;
        if (!v.paused) {
          const k = keepRef.current;
          if (!k.some((g) => ct >= g.s - 0.001 && ct < g.e)) {
            const next = k.find((g) => g.s > ct);
            if (next) v.currentTime = ct = next.s;
            else { v.pause(); v.currentTime = ct = k[k.length - 1].e; }
          }
        }
        setT((old) => (Math.abs(old - ct) > 0.001 ? ct : old));
        setPlaying(!v.paused);
      }
      raf = requestAnimationFrame(loop);
    };
    raf = requestAnimationFrame(loop);
    return () => cancelAnimationFrame(raf);
  }, [meta]);

  // Keep the playhead in view while playing.
  useEffect(() => {
    const sc = scroller.current;
    if (!sc || !playing) return;
    const x = X(t);
    if (x < sc.scrollLeft || x > sc.scrollLeft + sc.clientWidth - 40) sc.scrollLeft = x - 40;
  }, [t, pps, playing, hidden]);

  const seek = (to: number) => {
    const v = video.current;
    if (!v) return;
    to = Math.min(Math.max(0, to), dur);
    // Never into a deleted stretch: step over it, in the direction of travel.
    const h = hiddenOf(keepRef.current, closedRef.current, dur).find((g) => to > g.s - (g.s === 0 ? 1 : 0) && to < g.e);
    if (h) to = (to < v.currentTime && h.s > 0) || h.e > dur - 0.001 ? h.s : h.e;
    v.currentTime = to;
  };
  const togglePlay = () => {
    const v = video.current;
    if (!v) return;
    if (!v.paused) { v.pause(); return; }
    const k = keepRef.current, ct = v.currentTime;
    if (!k.some((g) => ct >= g.s && ct < g.e - 0.02)) seek((k.find((g) => g.s > ct) ?? k[0]).s);
    v.play();
  };

  // ---- edits ----
  const segAt = (at: number) => keepRef.current.findIndex((g) => at >= g.s && at <= g.e);
  const split = () => {
    const k = keepRef.current, i = segAt(t);
    if (i < 0 || t - k[i].s < MIN || k[i].e - t < MIN) { setNote("Move the playhead inside a part to split it"); return; }
    commit([...k.slice(0, i), { ...k[i], e: t }, { ...k[i], s: t }, ...k.slice(i + 1)]);
    setSel(i + 1);
  };
  const gaps = gapsOf(keep, dur);
  const cutShown = gaps.filter((g) => toView(g.e, hidden) - toView(g.s, hidden) > 0.001);   // still on the timeline, in red
  /** Deletes cut stretches from the timeline, so what's left closes up. */
  const close = (cuts: Seg[]) => {
    commit(keepRef.current, keepRef.current, union([...closedRef.current, ...cuts]));
    const v = video.current;
    if (v) seek(v.currentTime);
    setNote("Cut part deleted. Ctrl+Z brings it back.");
  };
  /** Delete: the selected cut stretch, else the selected part, else every cut stretch still showing. */
  const remove = () => {
    const k = keepRef.current, gap = cutShown.find((g) => g.s === selGap);
    if (gap) { close([gap]); return; }
    if (sel !== null && k.length > 1) { commit(k.filter((_, j) => j !== sel)); setSel(null); return; }
    if (cutShown.length) { close(cutShown); return; }
    const i = segAt(t);
    if (k.length === 1 || i < 0) { setNote("That's all that's left — trim its ends instead"); return; }
    commit(k.filter((_, j) => j !== i));
  };
  const trimBefore = () => { const n = clip(keepRef.current, t, dur); if (n.length) commit(n); };
  const trimAfter = () => { const n = clip(keepRef.current, 0, t); if (n.length) commit(n); };
  const reset = () => { commit([{ s: 0, e: dur }], keepRef.current, []); setSel(null); };
  const setSpeed = (v: number) => {
    if (sel === null) { setNote("Click a part first (split with S), then pick its speed"); return; }
    commit(keepRef.current.map((g, i) => (i === sel ? { ...g, v } : g)));
  };
  const cutSilences = async () => {
    setBusy({ label: "Finding quiet parts", value: 0.5 });
    try {
      const quiet = (await send<[number, number][]>({ type: "silences", path: meta!.path, min: 0.8 })) ?? [];
      // Keep a little either side so words aren't clipped.
      const cuts = quiet.map(([a, b]) => [a + 0.15, b - 0.15] as [number, number]).filter(([a, b]) => b - a > 0.3);
      if (!cuts.length) setNote("No long quiet parts found");
      else { commit(without(keepRef.current, cuts)); setNote(`Cut ${cuts.length} quiet part${cuts.length > 1 ? "s" : ""} (${fmt(cuts.reduce((x, [a, b]) => x + b - a, 0), false)}). Ctrl+Z undoes it.`); }
    } catch (e) { setNote(String(e)); }
    setBusy(null);
  };
  const makeCaptions = async () => {
    setCaptionsOpen(true);
    if (cues) return;
    try {
      const engine = await send<string>({ type: "captionEngine" });
      if (engine === "none") { setNote("Captions need ffmpeg 8 (with whisper) or an OpenAI key in Settings → AI"); setCaptionsOpen(false); return; }
      if (engine === "download") {
        if (!confirm("Captions run on this computer with a speech model (148 MB, downloaded once from Hugging Face). Download it now?")) { setCaptionsOpen(false); return; }
        await send({ type: "downloadModel" });
      }
      setBusy({ label: engine === "openai" ? "Transcribing with OpenAI" : "Transcribing on this computer", value: 0.5 });
      setCues((await send<Cue[]>({ type: "captions", path: meta!.path })) ?? []);
    } catch (e) { setNote(String(e)); setCaptionsOpen(false); }
    setBusy(null);
  };
  const saveCues = (next: Cue[]) => { setCues(next); void send({ type: "saveCaptions", path: meta!.path, cues: next }); };
  const cutFillers = () => {
    const f = (cues ?? []).filter((c) => FILLER.test(c.text)).map((c) => [c.start, c.end] as [number, number]);
    if (!f.length) { setNote("No filler-only lines found"); return; }
    commit(without(keepRef.current, f));
    setNote(`Cut ${f.length} filler line${f.length > 1 ? "s" : ""}`);
  };

  const shareTo = useRef<string | null>(null);
  const exportAs = async (action: Action, target: Target) => {
    if (busy || !meta) return;
    lastAction.current = action;
    setNote("");
    setBusy({ label: draw.current?.count() ? "Drawing the annotations" : "Starting…", value: 0 });
    let saveTo: string | null = null;
    if (action === "saveAs") {
      const ext = target === "Gif" ? "gif" : target === "Webp" ? "webp" : "mp4";
      saveTo = await saveDialog({ defaultPath: `${meta.name}.${ext}`, filters: [{ name: ext.toUpperCase(), extensions: [ext] }] });
      if (!saveTo) { setBusy(null); return; }
    }
    const { overlays, blurs } = (await draw.current?.bake()) ?? { overlays: [], blurs: [] };
    post({ type: "export", action, target, path: meta.path, saveTo, segments: keepRef.current.map((g) => [g.s, g.e, g.v ?? 1]), edited, sound, overlays, blurs,
      studio: fx, burnCaptions: burn && !!cues?.length, shareTo: shareTo.current });
  };
  const exportRef = useRef(exportAs);
  exportRef.current = exportAs;

  // ---- pointer: scrub anywhere, drag a part's edge to trim it ----
  const timeAt = (clientX: number) => {
    const r = track.current!.getBoundingClientRect();
    return fromView(Math.max(0, (clientX - r.left) / pps), hidden, dur);
  };
  const onDown = (e: React.PointerEvent) => {
    if (!meta || e.button !== 0) return;
    const el = e.target as HTMLElement;
    const v = video.current!;
    const wasPlaying = !v.paused;
    v.pause();
    (e.currentTarget as HTMLElement).setPointerCapture(e.pointerId);
    if (el.dataset.note) {
      const note = items.find((n) => n.id === el.dataset.note)!;
      drag.current = { mode: "note", i: -1, side: (el.dataset.side as "s" | "e" | undefined) ?? "move", before: keepRef.current, moved: false, x: e.clientX, wasPlaying, note };
      draw.current?.select(note.id);
      return;
    }
    if (el.dataset.edge) {
      const i = Number(el.dataset.i);
      drag.current = { mode: "edge", i, side: el.dataset.edge as "s" | "e", before: keepRef.current, moved: false, x: e.clientX, wasPlaying };
      setDragging(true);
      setSel(i);
      setSelGap(null);
      return;
    }
    drag.current = { mode: "scrub", i: -1, side: "s", before: keepRef.current, moved: false, x: e.clientX, wasPlaying };
    seek(timeAt(e.clientX));
  };
  const onMove = (e: React.PointerEvent) => {
    const d = drag.current;
    if (!d) return;
    if (Math.abs(e.clientX - d.x) > 3) d.moved = true;
    if (d.mode === "scrub") { seek(timeAt(e.clientX)); return; }
    if (d.mode === "note" && d.note) {
      const n = d.note, dt = (e.clientX - d.x) / pps;
      let from = n.from, to = n.to;
      if (d.side === "s") from = Math.min(Math.max(0, n.from + dt), n.to - MIN);
      else if (d.side === "e") to = Math.max(Math.min(dur, n.to + dt), n.from + MIN);
      else { const len = n.to - n.from; from = Math.min(Math.max(0, n.from + dt), dur - len); to = from + len; }
      draw.current?.setTimes(n.id, from, to);
      seek(d.side === "e" ? to - 0.001 : from);
      return;
    }
    // By how far the pointer moved, not where it is: pulling an edge out reopens a deleted stretch, which shifts the rest.
    const k = [...d.before], g = { ...k[d.i] }, at = g[d.side as "s" | "e"] + (e.clientX - d.x) / pps;
    if (d.side === "s") g.s = Math.min(Math.max(at, d.i > 0 ? k[d.i - 1].e : 0), g.e - MIN);
    else g.e = Math.max(Math.min(at, d.i < k.length - 1 ? k[d.i + 1].s : dur), g.s + MIN);
    k[d.i] = g;
    setKeep(k);
    seek(d.side === "s" ? g.s : g.e); // show the frame you're trimming to
  };
  const onUp = (e: React.PointerEvent) => {
    const d = drag.current;
    drag.current = null;
    setDragging(false);
    if (!d) return;
    if (d.mode === "note") { setDrawVersion((v) => v + 1); return; }
    if (d.mode === "edge") commit(keepRef.current, d.before);
    else if (!d.moved) {
      const at = timeAt(e.clientX), i = segAt(at);
      setSel(i >= 0 ? i : null);
      setSelGap(i >= 0 ? null : cutShown.find((g) => at >= g.s && at <= g.e)?.s ?? null);
    }
    if (d.wasPlaying && d.mode === "scrub") video.current?.play();
  };
  const onWheel = (e: React.WheelEvent) => {
    if (e.ctrlKey) { zoom(e.deltaY < 0 ? 1.25 : 0.8, timeAt(e.clientX)); return; }
    if (scroller.current && Math.abs(e.deltaY) > Math.abs(e.deltaX)) scroller.current.scrollLeft += e.deltaY;
  };

  // ---- keys ----
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (!meta || drawing) return;
      const ctrl = e.ctrlKey || e.metaKey, k = e.key.toLowerCase();
      const step = 1 / (meta.fps || 30);
      if (ctrl && k === "z") { e.shiftKey ? redo() : undo(); }
      else if (ctrl && k === "y") redo();
      else if (ctrl && k === "c") exportAs("copy", e.shiftKey ? "Chat" : "Full");
      else if (ctrl && k === "s") exportAs(e.shiftKey ? "saveAs" : "save", "Full");
      else if (ctrl) return;
      else if (k === " " || k === "k") togglePlay();
      else if (k === "arrowleft") seek(t - (e.shiftKey ? 1 : step));
      else if (k === "arrowright") seek(t + (e.shiftKey ? 1 : step));
      else if (k === "home") seek(keepRef.current[0].s);
      else if (k === "end") seek(keepRef.current[keepRef.current.length - 1].e);
      else if (k === "s") split();
      else if (k === "delete" || k === "backspace") remove();
      else if (k === "i") trimBefore();
      else if (k === "o") trimAfter();
      else if (k === "+" || k === "=") zoom(1.5);
      else if (k === "-") zoom(1 / 1.5);
      else if (k === "0") setFit(true);
      else if (k === "escape") { setSel(null); setSelGap(null); }
      else if (k === "d") setDrawing(true);
      else return;
      e.preventDefault();
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  });

  if (!meta) return <div className="loading">Loading video…</div>;

  // ---- layout numbers ----
  const width = Math.max(1, shown * pps);
  const steps = [0.1, 0.2, 0.5, 1, 2, 5, 10, 15, 30, 60, 120, 300, 600, 1800, 3600];
  const tick = steps.find((s) => s * pps >= 80) ?? 3600;
  const ticks: number[] = [];
  for (let x = 0; x <= shown + 1e-6; x += tick) ticks.push(x);
  const visible = gapsOf(hidden, dur);   // the stretches of the recording that are on the timeline
  const place = (g: Seg) => ({ left: X(g.s), width: X(g.e) - X(g.s) });
  const tw = dur / thumbCount;
  // Drawing bars stack in rows so overlapping spans stay readable.
  const rows: number[] = [];
  const A1 = 102, LANES = meta.hasAudio ? 142 : 104;
  const lanes = items.map((n) => {
    let r = rows.findIndex((end) => end <= n.from + 1e-6);
    if (r < 0) { r = rows.length; rows.push(0); }
    rows[r] = n.to;
    return { ...n, row: r };
  });

  return (
    <div className="app">
      <header>
        <div className="title">
          <strong>{meta.name}</strong>
          <span>{meta.width} × {meta.height} · {Math.round(meta.fps)} fps · {fmt(dur, false)}{meta.bytes ? ` · ${(meta.bytes / 1048576).toFixed(1)} MB` : ""}{meta.hasAudio ? "" : " · no sound"}</span>
        </div>
        <div className="actions">
          {(meta.hasSystem || meta.hasMic) && (
            <label className="sound" title="What sound goes into Copy / Save. Recordings keep system sound and the mic as separate tracks.">
              Sound
              <select value={sound} onChange={(e) => setSound(e.target.value as Sound)}>
                {meta.hasSystem && meta.hasMic && <option value="All">System + mic</option>}
                {meta.hasSystem && <option value="System">{meta.hasMic ? "System sound only" : "Sound"}</option>}
                {meta.hasMic && <option value="Mic">Microphone only</option>}
                <option value="None">No sound</option>
              </select>
            </label>
          )}
          <span className="sep" />
          <Drop label="Copy" primary disabled={!!busy} onMain={() => exportAs("copy", "Full")} items={[
            ["Copy for chat (≤ 94 MB)", () => exportAs("copy", "Chat")],
            ["Copy for a coding agent (≤ 48 MB, with transcript)", () => exportAs("copy", "Agent")],
            ["Copy as GIF", () => exportAs("copy", "Gif")],
            ["Copy as animated WebP", () => exportAs("copy", "Webp")],
            ["Copy path (saves first)", () => exportAs("copyPath", "Full")],
            ["Copy for AI: frames + what was said…", () => void call("voice_open", { path: "", video: meta.path, title: meta.name })],
          ]} />
          <Drop label="Save" disabled={!!busy} onMain={() => exportAs("save", "Full")} items={[
            ["Save as…", () => exportAs("saveAs", "Full")],
            ["Save with a background (styled)", () => exportAs("save", "Beautify")],
            ...(meta.social ?? []).map((x) => [`Save for ${x.name} (${x.width}×${x.height})`, () => exportAs("save", `Social:${x.width}x${x.height}`)] as [string, () => void]),
          ]} />
          <Drop label="Share" disabled={!!busy} items={targets.length ? targets.map((t) => [
            t === "obsidian" ? "Send to Obsidian" : `Upload to ${({ onedrive: "OneDrive", immich: "Immich", mega: "MEGA", s3: "S3" } as Record<string, string>)[t]} and copy link`,
            () => { shareTo.current = t; void exportAs("share", "Full").finally(() => { shareTo.current = null; }); },
          ] as [string, () => void]) : [["Set up sharing in Settings…", () => void call("open_settings_at", { section: "Sharing" })]]} />
        </div>
      </header>

      <section className="panel monitor">
        <div className="ptab"><span className="on">Program: {meta.name}</span></div>
        <main ref={stage} onClick={() => !drawing && togglePlay()}>
          <video ref={video} src={meta.url} preload="auto" style={{ left: box.left, top: box.top, width: box.width, height: box.height }} />
          {(drawEver.current ||= drawing) && <Suspense fallback={null}><VideoDrawing box={box} width={meta.width} height={meta.height} t={t} duration={dur} drawing={drawing}
            onItems={(list, sel) => {
              setItems(list);
              setPicked(sel);
              const k = list.map((n) => `${n.id}@${n.from.toFixed(3)}-${n.to.toFixed(3)}`).join();
              if (k !== itemsKey.current) { itemsKey.current = k; setDrawVersion((v) => v + 1); }   // selecting isn't an edit
            }}
            handle={(h) => { draw.current = h; if (h && wantBlur.current) { wantBlur.current = false; setTimeout(() => h.addBlur(), 50); } }} /></Suspense>}
          {!playing && !drawing && <div className="bigplay"><Icon name="play" /></div>}
        </main>
        <div className="transport">
          <span className="tc" title="Playhead (hours:minutes:seconds:frames)">{tc(toView(t, hidden), meta.fps)}</span>
          <span className="grow" />
          <Tool icon="skipBack" tip={"Go to start (Home)\nJump to the first kept frame"} onClick={() => seek(keep[0].s)} />
          <Tool icon="frameBack" tip={"Back one frame (←)\nShift+← goes back one second"} onClick={() => seek(t - 1 / meta.fps)} />
          <Tool big icon={playing ? "pause" : "play"} tip={playing ? "Pause (Space)" : "Play (Space)\nSkips the parts you cut"} onClick={togglePlay} />
          <Tool icon="frameFwd" tip={"Forward one frame (→)\nShift+→ goes forward one second"} onClick={() => seek(t + 1 / meta.fps)} />
          <Tool icon="skipFwd" tip={"Go to end (End)\nJump to the last kept frame"} onClick={() => seek(keep[keep.length - 1].e)} />
          <span className="grow" />
          <span className="tc dur" title="Length of the timeline">{tc(shown, meta.fps)}</span>
        </div>
      </section>

      <section className="panel tlpanel">
        <div className="ptab">
          <span className="on">Timeline</span>
          <span className="kept">{edited ? <>Keeps <b>{fmt(total(keep))}</b> of {fmt(dur)} · {keep.length} part{keep.length > 1 ? "s" : ""}</> : "Whole recording"}</span>
        </div>
        <div className="controls">
          <Tool icon="scissors" tip={"Split (S)\nSplit the part under the playhead in two"} onClick={split} />
          <Tool icon="trash" tip={"Delete (Delete)\nDelete the selected part. With nothing selected, deletes the cut (red) parts and closes the gaps"} onClick={remove} disabled={keep.length < 2 && !cutShown.length} />
          <Tool icon="trimStart" tip={"Trim start (I)\nCut everything before the playhead"} onClick={trimBefore} />
          <Tool icon="trimEnd" tip={"Trim end (O)\nCut everything after the playhead"} onClick={trimAfter} />
          <span className="sep" />
          <Tool icon="undo" tip="Undo (Ctrl+Z)" onClick={undo} disabled={!past.current.length} />
          <Tool icon="redo" tip="Redo (Ctrl+Y)" onClick={redo} disabled={!future.current.length} />
          <Tool icon="reset" tip={"Reset\nBack to the whole recording"} onClick={reset} disabled={!edited} />
          <span className="sep" />
          <Tool icon="pen" on={drawing} tip={drawing ? "Done drawing\nBack to the video keys" : "Draw (D)\nDraw on the video with Excalidraw. Each drawing shows for 4 s from the playhead; drag its bar on the timeline to change when."}
            onClick={() => { video.current?.pause(); setDrawing(!drawing); }} />
          <Tool icon="blur" tip={"Blur box\nBlur faces, emails and keys while its bar is under the playhead. Move and resize it like a drawing."}
            onClick={() => { video.current?.pause(); setDrawing(true); if (draw.current) setTimeout(() => draw.current?.addBlur(), 50); else wantBlur.current = true; }} />
          <span className="sep" />
          <label className="speed" title={"Speed\nPlayback speed of the selected part (click a part first)"}>
            <Icon name="gauge" />
            <select value={sel !== null ? String(keep[sel]?.v ?? 1) : ""} onChange={(e) => setSpeed(Number(e.target.value))} aria-label="Speed">
              {sel === null && <option value="">–</option>}
              {[0.5, 1, 1.5, 2, 4, 8].map((v) => <option key={v} value={v}>{v}×</option>)}
            </select>
          </label>
          {meta.hasAudio && <Tool icon="mute" tip={"Cut silences\nCut every quiet stretch longer than about a second"} onClick={cutSilences} />}
          {meta.hasAudio && <Tool icon="captions" on={captionsOpen} tip={"Captions\nWrite captions from the speech; edit them, cut lines out, burn them in"} onClick={() => (captionsOpen ? setCaptionsOpen(false) : makeCaptions())} />}
          {meta.cursor && (
            <span className="fx">
              <span className="sep" />
              <Tool icon="magnify" on={fx.zoom} tip={"Zoom on clicks\nZooms in where you clicked, applied when you copy or save"} onClick={() => setFx({ ...fx, zoom: !fx.zoom })} />
              <Tool icon="clickRing" on={fx.clicks} tip={"Click rings\nA ring wherever you clicked"} onClick={() => setFx({ ...fx, clicks: !fx.clicks })} />
              {(meta.cursor.keys?.length ?? 0) > 0 && <Tool icon="keyboard" on={fx.keys} tip={"Keys\nShows the keys you pressed"} onClick={() => setFx({ ...fx, keys: !fx.keys })} />}
            </span>
          )}
          <span className="grow" />
          <Tool icon="zoomOut" tip={"Zoom out (−)\nCtrl+wheel zooms too"} onClick={() => zoom(1 / 1.5)} />
          <Tool icon="fit" tip={"Fit (0)\nThe whole recording in view"} onClick={() => setFit(true)} />
          <Tool icon="magnify" tip={"Zoom in (+)\nCtrl+wheel zooms too"} onClick={() => zoom(1.5)} />
        </div>

        <div className="tl">
          <div className="heads">
            <span className="h v" style={{ top: 26, height: 72 }} title="Video track">V1</span>
            {meta.hasAudio && <span className="h a" style={{ top: A1, height: 34 }} title="Sound track">A1</span>}
            {rows.length > 0 && <span className="h d" style={{ top: LANES, height: rows.length * 22 - 4 }} title="Drawings and blur boxes">T1</span>}
          </div>
          <div className="timeline" ref={scroller} onWheel={onWheel}>
            <div className="track" ref={track} style={{ width, height: LANES + rows.length * 22 }} onPointerDown={onDown} onPointerMove={onMove} onPointerUp={onUp} onPointerCancel={onUp}>
              <div className="ruler">
                {ticks.map((x) => <span key={x} style={{ left: x * pps }}>{fmt(x, tick < 1)}</span>)}
              </div>
              <div className="strip">
                {Array.from({ length: thumbCount }, (_, i) => X((i + 1) * tw) - X(i * tw) > 0.01 && (
                  <div key={i} className="thumb" style={{ left: X(i * tw), width: X((i + 1) * tw) - X(i * tw) + 0.5 }}
                    ref={(el) => { const c = thumbs[i]; if (el && c && el.firstChild !== c) el.replaceChildren(c); }} />
                ))}
                {cutShown.map((g) => <div key={`g${g.s}`} className={"gap" + (selGap === g.s ? " sel" : "")} style={place(g)} />)}
                {keep.map((g, i) => (
                  <div key={`k${i}`} className={"seg" + (sel === i ? " sel" : "")} style={place(g)}>
                    <span className="clipname">{meta.name}</span>
                    {(g.v ?? 1) !== 1 && <span className="speedtag">{g.v}×</span>}
                    <div className="edge l" data-edge="s" data-i={i} title="Drag to trim" />
                    <div className="edge r" data-edge="e" data-i={i} title="Drag to trim" />
                  </div>
                ))}
              </div>
              {meta.hasAudio && (
                <div className="alane" style={{ top: A1 }}>
                  {keep.map((g, i) => <div key={i} className={"aclip" + (sel === i ? " sel" : "")} style={place(g)} />)}
                  {wave && visible.map((g) => (
                    <svg key={g.s} viewBox={`${(g.s / dur) * +wave.split("|")[1]} 0 ${((g.e - g.s) / dur) * +wave.split("|")[1]} 1`} preserveAspectRatio="none" style={place(g)}><path d={wave.split("|")[0]} /></svg>
                  ))}
                  {cutShown.map((g) => <div key={`g${g.s}`} className={"gap" + (selGap === g.s ? " sel" : "")} style={place(g)} />)}
                </div>
              )}
              {lanes.map((n) => (
                <div key={n.id} className={"note" + (picked.includes(n.id) ? " sel" : "")} data-note={n.id}
                  style={{ left: X(n.from), width: Math.max(6, X(n.to) - X(n.from)), top: LANES + n.row * 22 }}
                  title={`${n.label}: ${fmt(n.from)} – ${fmt(n.to)}. Drag to move, drag an end to change when it shows.`}>
                  <div className="nedge l" data-note={n.id} data-side="s" />
                  <span data-note={n.id}>{n.label}</span>
                  <div className="nedge r" data-note={n.id} data-side="e" />
                </div>
              ))}
              <div className="playhead" style={{ left: X(t) }}><i /></div>
            </div>
          </div>
        </div>
      </section>

      {captionsOpen && cues && (
        <aside className="captions">
          <header>
            <b>Captions</b>
            <label><input type="checkbox" checked={burn} onChange={(e) => setBurn(e.target.checked)} />Burn into the video</label>
            <button onClick={cutFillers} title="Cut lines that are only “um”, “uh”…">Cut fillers</button>
            <button onClick={() => setCaptionsOpen(false)} title="Close">×</button>
          </header>
          <div className="cues">
            {cues.length === 0 && <p>No speech found.</p>}
            {cues.map((c, i) => (
              <div key={i} className={"cue" + (t >= c.start && t < c.end ? " now" : "") + (keep.some((g) => g.s < c.end && g.e > c.start) ? "" : " cut")}>
                <button className="at" onClick={() => seek(c.start)}>{fmt(c.start, false)}</button>
                <input value={c.text} onChange={(e) => setCues(cues.map((x, j) => (j === i ? { ...x, text: e.target.value } : x)))} onBlur={() => saveCues(cues)} />
                <button title="Cut this stretch out of the video" onClick={() => commit(without(keepRef.current, [[c.start, c.end]]))}>✂</button>
              </div>
            ))}
          </div>
          <footer className="hint">Saved as {meta.name}.srt next to the video. Edit a line to fix it; ✂ cuts that part of the video.</footer>
        </aside>
      )}

      <footer>
        {busy ? (
          <>
            <span>{busy.label}… {Math.round(busy.value * 100)}%</span>
            <div className="bar"><div style={{ width: `${busy.value * 100}%` }} /></div>
            <button onClick={() => post({ type: "cancel" })}>Cancel</button>
          </>
        ) : (
          <span className={note ? "note" : "hint"}>
            {note || (drawing ? "Drawing: Excalidraw's tools and keys · new drawings show for 4 s from the playhead · scrub to place them · Done drawing to get the video keys back" : null) || "Space play · ← → frame (Shift = 1 s) · S split · click a part, then Delete · I / O trim start / end · drag a part's edge to trim · D draw · Ctrl+wheel zoom"}
          </span>
        )}
      </footer>
    </div>
  );
}
