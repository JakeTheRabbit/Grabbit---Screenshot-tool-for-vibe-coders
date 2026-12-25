// Cutting in the video editor: trim the start, delete the red part, undo, pull the edge back out, export.
// Makes its own test clip with ffmpeg. Usage: node video-cut-check.mjs
import { execFileSync } from "node:child_process";
import { mkdirSync } from "node:fs";
import { join } from "node:path";
import { demo, open, root, sleep } from "./lib.mjs";

mkdirSync(join(root, "app/node_modules/.studio"), { recursive: true });
const vid = join(root, "app/node_modules/.studio/cut.mp4");
execFileSync("ffmpeg", ["-v", "error", "-y", "-f", "lavfi", "-i", "testsrc2=s=640x360:r=30:d=20", "-f", "lavfi", "-i", "sine=d=20", "-pix_fmt", "yuv420p", "-g", "15", "-c:a", "aac", "-movflags", "+faststart", vid]);
const p = await open("video.html", { width: 1400, height: 860, dpr: 1 });
await sleep(500);
await p.ev(`__studio.emit("host", { type: "load", name: "cut", path: ${JSON.stringify(vid)}, url: "/node_modules/.studio/cut.mp4", duration: 20, fps: 30, width: 640, height: 360, hasAudio: true, bytes: 1 })`);
await p.waitFor(`document.querySelector("video")?.readyState >= 2 && !!document.querySelector(".alane svg path")`, 20000);

const fails = [];
const ok = (name, v, got) => { console.log(`${v ? "PASS" : "FAIL"} ${name}${v ? "" : ` (${JSON.stringify(got)})`}`); if (!v) fails.push(name); };
const near = (a, b, d = 0.15) => Math.abs(a - b) < d;
const press = async (k) => { await p.ev(`dispatchEvent(new KeyboardEvent("keydown", ${JSON.stringify(k)}))`); await sleep(300); };
const go = async (t) => { await p.ev(`document.querySelector("video").currentTime = ${t}`); await sleep(400); };
const now = () => p.ev(`document.querySelector("video").currentTime`);
const state = async () => JSON.parse(await p.ev(`JSON.stringify((() => { const q = (s) => [...document.querySelectorAll(s)], tr = document.querySelector(".track").getBoundingClientRect();
  return { gaps: q(".strip .gap").length, track: tr.width, x: tr.left, y: tr.top, segs: q(".strip .seg").map((e) => { const r = e.getBoundingClientRect(); return [r.left - tr.left, r.width]; }),
    len: q(".tc")[1].textContent, tc: q(".tc")[0].textContent, trash: !q("button.tool").find((b) => b.getAttribute("aria-label") === "Delete").disabled }; })())`));
const segments = async () => {
  await p.ev(`__studio.calls.length = 0`);
  await press({ key: "c", ctrlKey: true });
  await p.waitFor(`__studio.calls.some(([c, a]) => a?.msg?.type === "export")`);
  const m = JSON.parse(await p.ev(`JSON.stringify(__studio.calls.find(([c, a]) => a?.msg?.type === "export")[1].msg)`));
  await p.ev(`__studio.emit("host", { type: "done", ok: true, note: "Copied" })`);
  await sleep(200);
  return m.segments;
};

await go(8); await press({ key: "i" });
let s = await state();
ok("trim start leaves a red part, and the trash works with one part", s.gaps === 1 && s.trash, s);
let x = await segments();
ok("copy sends only the kept part", x.length === 1 && near(x[0][0], 8) && near(x[0][1], 20), x);
await press({ key: "Delete" }); s = await state();
ok("Delete removes the red part and closes up", s.gaps === 0 && s.segs.length === 1 && near(s.segs[0][0], 0, 2) && near(s.segs[0][1], s.track, 2), s);
ok("the timeline is 12 s long, playhead at 0", s.len === "00:00:12:00" && s.tc === "00:00:00:00", s);
await p.shot(join(demo, "out/video-cut-check.png"));
await p.click(s.x + s.track / 2, s.y + 60); await sleep(400);
ok("scrubbing to the middle lands in the kept part", near(await now(), 14, 0.3), await now());
await press({ key: "Home" }); await press({ key: "ArrowLeft" });
ok("stepping back can't enter the deleted part", near(await now(), 8), await now());
x = await segments();
ok("copy still sends the kept part", x.length === 1 && near(x[0][0], 8) && near(x[0][1], 20), x);
await press({ key: "z", ctrlKey: true }); s = await state();
ok("undo brings the red part back", s.gaps === 1 && s.len === "00:00:20:00", s);
await press({ key: "y", ctrlKey: true });

// A hole in the middle: click the red part, delete it, play across it.
await go(12); await press({ key: "s" }); await go(15); await press({ key: "s" }); await go(13);
s = await state(); await p.click(s.x + s.segs[1][0] + s.segs[1][1] / 2, s.y + 60); await sleep(300);
await press({ key: "Delete" }); s = await state();
ok("deleting the middle part leaves it red", s.gaps === 1 && s.segs.length === 2, s);
await p.click(s.x + s.segs[0][1] + 30, s.y + 60); await sleep(300);
ok("clicking the red part selects it", await p.ev(`!!document.querySelector(".strip .gap.sel")`));
await press({ key: "Delete" }); s = await state();
ok("Delete closes the hole (4 s + 5 s)", s.gaps === 0 && s.len === "00:00:09:00" && near(s.segs[1][0], s.segs[0][1], 2), s);
await go(11.6); await p.ev(`(() => { const v = document.querySelector("video"); v.muted = true; return v.play(); })()`); await sleep(1500); await p.ev(`document.querySelector("video").pause()`);
ok("playback jumps the hole", (await now()) > 15 && (await now()) < 17.5, await now());
x = await segments();
ok("copy sends both parts", x.length === 2 && near(x[0][1], 12) && near(x[1][0], 15), x);
s = await state(); await p.drag(s.x + s.segs[0][1] - 4, s.y + 60, s.x + s.segs[0][1] - 4 + s.track / 9, s.y + 60); await sleep(400);
x = await segments(); s = await state();
ok("pulling an edge out brings 1 s back", near(x[0][1], 13) && s.gaps === 0 && s.len.startsWith("00:00:10"), [x, s]);
console.log(p.errors.join("\n") || "no page errors");
await p.close();
process.exit(fails.length || p.errors.length ? 1 : 0);
