// journey.mjs: play a fixed user journey against a running app and check real outcomes step by step.
// From the Basecamp headless kit (MIT, (c) 2026 Alisher Sherali, see LICENSE here), plus this app's commands: fake, checkfake,
// clickid, sendrequest, refusedrequest, reopen, waitover, newcomputer, halfpress, type, tabs.
//   QML_INSPECTOR_PORT=<port> node journey.mjs <file.journey> [--out <dir>] [--run <RUN>]
// Prints one line per step and writes <out>/<journey>.result.json. Exit 0 = every check passed.
// Journey file, one command a line (blank lines and # comments ignored):
//   step <title>                  start a named step (results are reported per step)
//   click <sel>                   click the first visible match (sel: name, name@N = Nth visible, name%Text = exact text)
//   clicktext <visible text>      click by visible text (last resort: it can hit a hidden page)
//   scrollto <sel>                scroll the nearest scrollable parent so the item is in view (rows below the fold)
//   xy <x> <y>                    click at window coordinates (native widgets with no objectName, e.g. a tab's x)
//   set <sel> <text>              set a field's text (what typing would produce)
//   on <sel> :: <js>              evaluate one expression on the item (side effects allowed)
//   eval <js>                     evaluate in the first QML engine
//   expect <sel> :: <js>          poll until the expression on the item is truthy (default timeout 15 s)
//   expectvisible <sel>           poll until a visible match exists
//   expectgone <sel>              poll until no visible match exists
//   showtext <sel> :: <js>        evaluate <js> on the item (it must give a string, e.g. the text a model property says is
//                                 shown), then poll until an item whose text is exactly that string is on screen,
//                                 scrolling its scrollable parent to it (for text with no objectName)
//   fittext <sel> :: <js>         like showtext, and the item must also lie inside the window's width and its text must
//                                 not be wider than the item (nothing cut off at a narrow width)
//   expecteval <js>               poll until the expression in the first engine is truthy
//   timeout <ms>                  default timeout for the expect* commands that follow
//   wait <ms>
//   shot <name>                   screenshot to <out>/<journey>.<name>.png
//   resize <W> <H>                resize the run's window (needs --run; mac: resize-mac.sh, linux: resize.sh)
// On the first failure the journey stops, takes <journey>.FAIL.png and reports the step and the reason.
import { readFileSync, writeFileSync, mkdirSync, renameSync } from "node:fs";
import { basename, dirname, join, resolve } from "node:path";
import { execFileSync, spawn } from "node:child_process";
import { fileURLToPath } from "node:url";
import { FRAMEWORK } from "./_env.mjs";

const HERE = dirname(fileURLToPath(import.meta.url));
const argv = process.argv.slice(2);
const file = argv.find((a) => !a.startsWith("--") && !argv[argv.indexOf(a) - 1]?.startsWith("--"));
const opt = (k, d) => { const i = argv.indexOf(k); return i >= 0 ? argv[i + 1] : d; };
if (!file) { console.error("usage: node journey.mjs <file.journey> [--out dir] [--run RUN]"); process.exit(2); }
const OUT = resolve(opt("--out", process.env.SHOTS || ".")); mkdirSync(OUT, { recursive: true });
const RUN = opt("--run", process.env.RUN || "");
// The kit's start/stop script for this system. On Linux the caller exports ENV="HOME=… XDG_DATA_HOME=…", so a restart keeps the run's HOME.
const BCRUN = join(HERE, process.platform === "darwin" ? "mac/bc-run-mac.sh" : "bc-run.sh");
const NAME = basename(file).replace(/\.journey$/, "");

const { Inspector, App } = await import(FRAMEWORK);
let insp = new Inspector();
let app = new App(insp);
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

const evalOn = async (id, expression) => {
  const r = await insp.send("evaluate", id ? { objectId: id, expression } : { expression });
  if (r.error) throw new Error(r.error);
  return r.result !== undefined ? r.result : r;
};
// "On screen": QML visible, not transparent, its window not hidden, and its centre inside the window and inside
// every clipping parent (a scrolled-out list row is not on screen). Basecamp hosts each section in its own
// widget, and a hidden section keeps visible === true; only its window's visibility drops to 0 (Hidden).
const ON_SCREEN = '(function(){ if (!(this.visible === true && this.opacity > 0)) return false; var w = this.Window ? this.Window.window : null; if (w && w.visibility === 0) return false; var cx = this.width / 2, cy = this.height / 2; if (w) { var p = this.mapToItem(null, cx, cy); if (p.x < 0 || p.y < 0 || p.x > this.Window.width || p.y > this.Window.height) return false; } for (var a = this.parent; a; a = a.parent) { if (a.clip) { var q = this.mapToItem(a, cx, cy); if (q.x < 0 || q.y < 0 || q.x > a.width || q.y > a.height) return false; } } return true }).call(this)';
const truthy = (v) => v === true || v === "true" || (typeof v === "number" && v !== 0) || (typeof v === "string" && v !== "" && v !== "false" && v !== "0");
// The same selector rules as ui.mjs; returns null instead of throwing when nothing visible matches.
const findVisible = async (sel) => {
  const pm = /^(?:([A-Za-z][A-Za-z0-9]*):)?([A-Za-z][A-Za-z0-9]*)=(.*?)(?:@(\d+))?$/.exec(sel);
  if (pm) {
    let skip = pm[4] ? +pm[4] : 0;
    for (const m of (await app.findByProperty(pm[2], pm[3])).matches || []) {
      if (pm[1] && !(m.type === pm[1] || String(m.type).startsWith(pm[1] + "_"))) continue;
      try {
        if ((await evalOn(m.id, ON_SCREEN)) !== true) continue;
        if (skip === 0) return m.id;
        skip--;
      } catch { /* not an Item */ }
    }
    return null;
  }
  const pc = sel.indexOf("%");
  const at = pc > 0 ? -1 : sel.lastIndexOf("@");
  const name = pc > 0 ? sel.slice(0, pc) : at > 0 ? sel.slice(0, at) : sel;
  const want = pc > 0 ? sel.slice(pc + 1) : null;
  let skip = at > 0 ? +sel.slice(at + 1) : 0;
  for (const m of (await app.findByProperty("objectName", name)).matches || []) {
    try {
      if ((await evalOn(m.id, ON_SCREEN)) !== true) continue;
      if (want !== null && (await evalOn(m.id, "String(text)")) !== want) continue;
      if (skip === 0) return m.id;
      skip--;
    } catch { /* not an Item */ }
  }
  return null;
};
// Any shown match (QML visible, window not hidden), ignoring clipping: what scrollto needs to find a row below the fold.
const SHOWN = '(function(){ return this.visible === true && !(this.Window && this.Window.window && this.Window.window.visibility === 0) }).call(this)';
const findShown = async (sel) => {
  const pm = /^(?:([A-Za-z][A-Za-z0-9]*):)?([A-Za-z][A-Za-z0-9]*)=(.*?)(?:@(\d+))?$/.exec(sel);
  if (pm) {
    for (const m of (await app.findByProperty(pm[2], pm[3])).matches || []) {
      if (pm[1] && !(m.type === pm[1] || String(m.type).startsWith(pm[1] + "_"))) continue;
      try { if ((await evalOn(m.id, SHOWN)) === true) return m.id; } catch { /* not an Item */ }
    }
    return null;
  }
  const name = sel.split(/[@%]/)[0];
  for (const m of (await app.findByProperty("objectName", name)).matches || []) {
    try { if ((await evalOn(m.id, SHOWN)) === true) return m.id; } catch { /* not an Item */ }
  }
  return null;
};
const FITS = '(function(){ var l = this.mapToItem(null, 0, 0).x, r = this.mapToItem(null, this.width, 0).x; return l >= 0 && r <= this.Window.width && (this.contentWidth === undefined || this.contentWidth <= this.width + 1) }).call(this)';
const SCROLL_INTO_VIEW = '(function(){ for (var a = this.parent; a; a = a.parent) { if (a.contentY !== undefined && a.contentHeight !== undefined && a.height > 0) { var p = this.mapToItem(a.contentItem || a, 0, 0); a.contentY = Math.max(0, Math.min(p.y - a.height / 2 + this.height / 2, a.contentHeight - a.height)); return "ok" } } return "no scrollable parent" }).call(this)';
const HALF_HIDE = '(function(){ for (var f = this.parent; f && f.contentY === undefined; f = f.parent) {} if (!f) return "no page to scroll"; var y = this.mapToItem(f.contentItem, 0, 0).y + this.height / 2 - f.height; if (y < 0 || y > f.contentHeight - f.height) return "the fold can not cut it: " + y; f.contentY = y; Qt.createQmlObject(\'import QtQuick; Item { objectName: "journey.spot"; width: 2; height: 2 }\', this).y = this.height / 4; this.children[this.children.length - 1].x = Math.min(this.width / 2, 40); return "half " + y }).call(this)';
const need = async (sel) => { const id = await findVisible(sel); if (!id) throw new Error(`no visible ${sel}`); return id; };
// A person scrolls to a control below the fold before reading or pressing it (Linux's window is 800 high, the Macs' 900).
const inView = async (sel) => { const v = await findVisible(sel); if (v) return v; const id = await findShown(sel); if (!id) return null;
  if ((await evalOn(id, SCROLL_INTO_VIEW)) !== "ok") return null; await sleep(300); return findVisible(sel); };
const wrap = (js) => `(function(){ return (${js}) }).call(this)`;
const split2 = (s) => { const i = s.indexOf(" :: "); if (i < 0) throw new Error(`expected "<sel> :: <js>" in: ${s}`); return [s.slice(0, i).trim(), s.slice(i + 4).trim()]; };
const shot = async (name) => {
  const r = await app.screenshot(); const img = r.image || (r.result && r.result.image);
  const p = join(OUT, `${NAME}.${name}.png`); writeFileSync(p, Buffer.from(img, "base64")); return p;
};
// A person clicks what is there; a page just opened gets up to 5 s to draw its buttons.
const soon = async (a) => { for (let i = 0; i < 20 && !(await findVisible(a)); i++) await new Promise((r) => setTimeout(r, 250)); };
// A person presses what stands still. The inspector works out where the control is, then queues the press: when the page is laid
// out in between (a button above it went, a text got shorter), the press lands where the control was.
const still = async (id) => { for (let i = 0, was = ""; i < 30; i++) { const now = String(await evalOn(id, '(function(){ var p = this.mapToItem(null, 0, 0); return [p.x, p.y, this.width, this.height].map(Math.round).join() }).call(this)')); if (now === was) return; was = now; await sleep(60); } };
let TIMEOUT = 15000;
const poll = async (what, fn) => {
  const t0 = Date.now(); let last = "";
  while (Date.now() - t0 < TIMEOUT) {
    try { if (await fn()) return; } catch (e) { last = e.message; }
    await sleep(250);
  }
  throw new Error(`timed out after ${TIMEOUT} ms waiting for ${what}${last ? ` (${last.slice(0, 160)})` : ""}`);
};

const cmds = {
  click: async (a) => { await inView(a); await soon(a); const id = await need(a); await still(id); const r = await insp.send("click", { objectId: id }); if (r.error) throw new Error(r.error); },
  scrollto: async (a) => { await poll(`${a} to scroll into view`, async () => {
      const id = await findShown(a); if (!id) return false;
      const r = await evalOn(id, SCROLL_INTO_VIEW); if (r !== "ok") throw new Error(`scrollto ${a}: ${r}`);
      await sleep(300); return !!(await findVisible(a)); }); },
  xy: async (a) => { const [x, y] = a.split(/\s+/).map(Number); const r = await insp.send("click", { x, y }); if (r.error) throw new Error(r.error); },
  clicktext: async (a) => { const r = await app.click(a); if (r && r.error) throw new Error(r.error); },
  set: async (a) => { const i = a.indexOf(" "); const sel = i < 0 ? a : a.slice(0, i); const text = i < 0 ? "" : a.slice(i + 1);
    await evalOn(await need(sel), `(function(){ this.text = ${JSON.stringify(text)}; return "x" }).call(this)`); },
  on: async (a) => { const [sel, js] = split2(a); await evalOn(await need(sel), wrap(js)); },
  eval: async (a) => { await evalOn(null, a); },
  expect: async (a) => { const [sel, js] = split2(a); await poll(`${sel} :: ${js}`, async () => { const id = await inView(sel); return id && truthy(await evalOn(id, wrap(js))); }); },
  showtext: async (a, fit) => { const [sel, js] = split2(a); await poll(`${sel} :: ${js} to be shown`, async () => {
      const id = await findVisible(sel) || await findShown(sel); if (!id) return false;
      const want = await evalOn(id, wrap(`String(${js})`)); if (!want) throw new Error(`${js} is empty`);
      for (const m of (await app.findByProperty("text", want)).matches || []) {
        try {
          if ((await evalOn(m.id, SHOWN)) !== true) continue;
          if ((await evalOn(m.id, ON_SCREEN)) !== true) { await evalOn(m.id, SCROLL_INTO_VIEW); await sleep(300); }
          if ((await evalOn(m.id, ON_SCREEN)) !== true) continue;
          if (fit && (await evalOn(m.id, FITS)) !== true) throw new Error(`"${want.slice(0, 60)}" is cut off or outside the window`);
          return true;
        } catch (e) { if (/cut off/.test(e.message)) throw e; /* not an Item */ }
      }
      return false; }); },
  fittext: async (a) => cmds.showtext(a, true),
  expectvisible: async (a) => { await poll(`${a} visible`, async () => !!(await inView(a))); },
  expectgone: async (a) => { await poll(`${a} gone`, async () => !(await findVisible(a))); },
  expecteval: async (a) => { await poll(a, async () => truthy(await evalOn(null, a))); },
  // chunkv2 additions: dump prints a value to the log (CIDs, fees); typefile types a secret read from a file
  // (never printed, never in the journey: only the file path is).
  dump: async (a) => { const [sel, js] = split2(a); const v = await evalOn(await need(sel), wrap(`String(${js})`)); console.log(`DUMP ${js} = ${v}`); },
  typefile: async (a) => { const i = a.indexOf(" "); const sel = a.slice(0, i), file = a.slice(i + 1).trim();
    const id = await need(sel); const secret = readFileSync(file, "utf8").replace(/\n+$/, ""); let pre = "";
    try { for (const ch of secret) { pre += ch; await evalOn(id, `(function(){ this.text = ${JSON.stringify(pre)}; return "x" }).call(this)`); await sleep(60); } }
    catch { throw new Error(`typefile into ${sel} failed (details withheld)`); } },
  // bridge night additions. fake <path> [json]: call the loopback fake backend; reopen: close and open the app
  // again on the same profile; checkfake <js on `state`>: poll the fake backend's state.
  fake: async (a) => { const i = a.indexOf(" "); const path = i < 0 ? a : a.slice(0, i); const body = i < 0 ? "{}" : a.slice(i + 1);
    const r = await fetch(`http://127.0.0.1:${process.env.FAKE_BACKEND_PORT || 3899}/${path}`, { method: "POST", body }); const t = await r.text(); if (!r.ok) throw new Error(`fake ${path}: ${t}`); console.log(`FAKE ${path} ${t.slice(0, 200)}`); },
  checkfake: async (a) => { await poll(`fake state: ${a}`, async () => { const state = await (await fetch(`http://127.0.0.1:${process.env.FAKE_BACKEND_PORT || 3899}/state`)).json(); return new Function("state", `return (${a})`)(state); }); },
  // sendrequest <sel> :: <js>: the person's Ethereum wallet sends the steps of the request shown (its real call data).
  sendrequest: async (a) => { const [sel, js] = split2(a); const steps = await evalOn(await need(sel), wrap(`JSON.stringify(${js})`)); await cmds.fake(`act/send {"steps":${steps}}`); },
  // refusedrequest <word> <sel> :: <js>: the same, and the chain must refuse it with this word.
  refusedrequest: async (a) => { const i = a.indexOf(" "), word = a.slice(0, i); let e = ""; await cmds.sendrequest(a.slice(i + 1)).catch((x) => { e = String(x); }); if (!e.includes(word)) throw new Error(`not refused with ${word}: ${e || "it was taken"}`); console.log("REFUSED " + word); },
  // newcomputer: the app opens with nothing of LEZ Bridge on its disk, on this run's throwaway profile.
  newcomputer: async () => { insp.disconnect(); const mac = BCRUN; const env = { ...process.env, RUN };
    execFileSync("/bin/bash", [mac, "term"], { stdio: "ignore", env }); if (!RUN || !process.env.HEADLESS_ROOT) throw new Error("no throwaway profile");
    const d = join(process.env.HEADLESS_ROOT, "headless-ui-runs", RUN, "home/.config/logos-lez-bridge"); readFileSync(join(d, "positions.json")); renameSync(d, d + "-first-computer"); mkdirSync(d);
    for (const f of ["config.json", "config.json.deployment"]) try { writeFileSync(join(d, f), readFileSync(join(d + "-first-computer", f))); } catch {} // which (played) bridge to use: the test's setting, not the person's
    execFileSync("/bin/bash", [mac, "restart"], { stdio: "ignore", env }); await sleep(4000); insp = new Inspector(); app = new App(insp); },
  // clickid <sel> :: <js giving an objectName>: click a control whose name holds an id made at run time.
  clickid: async (a) => { const [sel, js] = split2(a); const n = await evalOn(await need(sel), wrap(js)); await cmds.scrollto(String(n)).catch(() => {}); await cmds.click(String(n)); },
  reopen: async () => { insp.disconnect(); const mac = BCRUN;
    execFileSync("/bin/bash", [mac, "term"], { stdio: "ignore", env: { ...process.env, RUN } }); execFileSync("/bin/bash", [mac, "restart"], { stdio: "ignore", env: { ...process.env, RUN } });
    await sleep(4000); insp = new Inspector(); app = new App(insp); },
  // waitover: close the app, end the random waits stored in this run's throwaway profile, open it again.
  waitover: async () => { insp.disconnect(); const mac = BCRUN; const env = { ...process.env, RUN };
    execFileSync("/bin/bash", [mac, "term"], { stdio: "ignore", env });
    const f = join(process.env.HEADLESS_ROOT, "headless-ui-runs", RUN, "home/.config/logos-lez-bridge/positions.json"); const p = JSON.parse(readFileSync(f, "utf8")); const now = Math.floor(Date.now() / 1000); let n = 0;
    const walk = (o) => { if (!o || typeof o !== "object") return; if (o.claim_after > now) { o.claim_after = now - 1; n++; } if (o.release_after > now) { o.release_delay_s = 1; o.release_base = o.releasable_at ?? o.release_base; o.release_after = o.release_base + 1; n++; } Object.values(o).forEach(walk); };
    walk(p); if (!n) throw new Error("no stored wait to end"); writeFileSync(f, JSON.stringify(p, null, 2)); console.log(`ended ${n} stored wait(s)`);
    execFileSync("/bin/bash", [mac, "restart"], { stdio: "ignore", env }); await sleep(4000); insp = new Inspector(); app = new App(insp); },
  // halfpress <sel>: scroll until the lower half of the control is below the fold, then press the mouse on the half that
  // is seen, without scrolling to it first. The press and the release come at one place of the window, as a hand gives them.
  halfpress: async (a) => { const id = await findShown(a); if (!id) throw new Error(`no ${a}`);
    const r = String(await evalOn(id, HALF_HIDE)); if (!r.startsWith("half ")) throw new Error(`halfpress ${a}: ${r}`); await sleep(300);
    const spot = ((await app.findByProperty("objectName", "journey.spot")).matches || []).pop(); if (!spot) throw new Error("no spot to press");
    const c = await insp.send("click", { objectId: spot.id }); if (c.error) throw new Error(c.error); await sleep(400);
    const now = String(await evalOn(id, '(function(){ for (var f = this.parent; f && f.contentY === undefined; f = f.parent) {} return f.contentY }).call(this)'));
    await evalOn(spot.id, "(function(){ this.objectName = ''; this.destroy(); return 'x' }).call(this)"); console.log(`HALFPRESS ${a} ${r}, after the click ${now}`);
    if (Math.abs(+now - +r.slice(5)) > 1) throw new Error(`halfpress ${a}: the page moved from ${r.slice(5)} to ${now} under the mouse`); },
  // type <text>: into the text field that has the keyboard, whichever it is (the inspector's own sendKeys types nothing in a window without a screen).
  type: async (a) => { const r = String(await evalOn(await need("bridge.nav.settings"), `(function(){ var i = this.Window.activeFocusItem; if (!i || i.cursorPosition === undefined) return "no text field has the keyboard"; i.insert(i.cursorPosition, ${JSON.stringify(a)}); return "ok" }).call(this)`)); if (r !== "ok") throw new Error(`type: ${r}`); },
  // tabs <n>: the real Tab key (n < 0: Shift+Tab) through the compositor's keyboard. After each, the control with the focus is on screen.
  tabs: async (a) => { const bin = process.env.WTYPE; if (!bin) throw new Error("no WTYPE: the real keyboard needs Linux");
    const at = '(function(){ var i = this.Window.activeFocusItem; if (!i) return ""; var y = i.mapToItem(null, 0, 0).y; return (i.objectName || i.text || "?") + "|" + (y >= 0 && y + Math.min(i.height, 40) <= this.Window.height) }).call(this)';
    // One wtype for all of them: its keyboard is the compositor's only one, and the window needs a moment to learn of it.
    const root = await need("bridge.nav.settings"), seen = new Set(), off = [], keys = Array(Math.abs(+a)).fill([...(+a < 0 ? ["-M", "shift", "-k", "Tab", "-m", "shift"] : ["-k", "Tab"]), "-s", "500"]).flat();
    const p = spawn(bin, ["-s", "1500", ...keys], { stdio: "ignore" }); let done = false; p.on("exit", () => { done = true; });
    while (!done) { const r = String(await evalOn(root, at)); await sleep(120); const again = String(await evalOn(root, at)); if (r === again) { seen.add(r.split("|")[0]); if (r.endsWith("|false") && !off.includes(r)) off.push(r); } }
    console.log(`TABS ${a}: ${seen.size} controls, off screen: ${off.join(", ") || "none"}`);
    if (seen.size < Math.min(12, Math.abs(+a) / 2)) throw new Error(`Tab reached only ${[...seen].join(", ")}`); if (off.length) throw new Error(`off screen: ${off.join(", ")}`); },
  timeout: async (a) => { TIMEOUT = +a; },
  wait: async (a) => { await sleep(+a); },
  shot: async (a) => { await shot(a); },
  resize: async (a) => {
    if (!RUN) throw new Error("resize needs --run <RUN>");
    const [w, h] = a.split(/\s+/);
    const mac = process.platform === "darwin";
    execFileSync("/bin/bash", [join(HERE, mac ? "mac/resize-mac.sh" : "resize.sh"), RUN, w, h], { stdio: "ignore" });
    await sleep(800);
  },
};

const lines = readFileSync(file, "utf8").split("\n").map((l) => l.trim()).filter((l) => l && !l.startsWith("#"));
const steps = []; let cur = null; let failed = null;
const begin = (title) => { cur = { step: title, ok: true, ms: 0 }; steps.push(cur); };
const t0all = Date.now();
for (const line of lines) {
  const sp = line.indexOf(" "); const cmd = sp < 0 ? line : line.slice(0, sp); const arg = sp < 0 ? "" : line.slice(sp + 1).trim();
  if (cmd === "step") { if (failed) break; begin(arg); continue; }
  if (!cur) begin("(start)");
  if (failed) break;
  const fn = cmds[cmd];
  const t0 = Date.now();
  try {
    if (!fn) throw new Error(`unknown command ${cmd}`);
    await fn(arg);
  } catch (e) {
    cur.ok = false; cur.error = `${line}: ${e.message}`.slice(0, 400);
    try { cur.shot = await shot("FAIL"); } catch { /* app may be gone */ }
    failed = cur;
  }
  cur.ms += Date.now() - t0;
}
const skipped = failed ? lines.filter((l) => l.startsWith("step ")).map((l) => l.slice(5).trim()).filter((t) => !steps.find((s) => s.step === t)) : [];
const result = { journey: NAME, ok: !failed, ms: Date.now() - t0all, steps, skipped };
for (const s of steps) console.log(`${s.ok ? "PASS" : "FAIL"} ${String(s.ms).padStart(6)} ms  ${s.step}${s.ok ? "" : `\n     ${s.error}`}`);
for (const s of skipped) console.log(`SKIP           ${s}`);
console.log(`${result.ok ? "PASSED" : "FAILED"} ${NAME} in ${(result.ms / 1000).toFixed(1)} s`);
writeFileSync(join(OUT, `${NAME}.result.json`), JSON.stringify(result, null, 1));
insp.disconnect();
process.exitCode = result.ok ? 0 : 1;
