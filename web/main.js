// The page: the front panel (drawn by the same Rust code as the native window, in its own wasm
// instance), the pointer and keyboard input, the firmware and clock pickers, and the audio graph
// that runs the emulator. Every firmware boots from its whole update package (.fwsc), unpacked
// in the wasm: a catalog entry's fetched from its author's site, or one opened from this
// computer (M-VAVE's own: their server does not let other pages fetch it).
import { fetchPackage, hubNewcomers, hubCardUrl } from "./fwsc.js";
import { SaveStore, packageHash, changedSectors, packSectors, exportSave, importSave } from "./persistence.js";
import { tryOutOf, loadTryOut } from "./tryout.js";

const CLOCKS = [60, 80, 100, 120, 160, 200, 240];
// The device this page is for: the FM-1 (index.html) or the SMK-37 (smk37/index.html, <html
// data-device="smk37">): its catalog, words and panel. A package says which board it runs on, and
// the panel follows it (an SMK-37 package opened on the FM-1 page gets the SMK-37's).
const DEVICE = document.documentElement.dataset.device === "smk37" ? "smk37" : "fm1";
const DEV = DEVICE === "smk37"
  ? { product: "M-VAVE SMK-37", board: 1, key: "smk37.", stock: "SMK-37 Pro_016.fwsc", stockFile: /^SMK-37 (Pro|Elite)_\d+( \(\d+\))?\.fwsc$/i,
      other: { name: "FM-1", href: "../" } }
  : { product: "M-VAVE FM-1", board: 0, key: "fm1.", stock: "FM-1.fwsc", stockFile: /^FM-1( \(\d+\))?\.fwsc$/i,
      other: { name: "SMK-37", href: "smk37/" } };
const params = new URLSearchParams(location.search);
const stored = (k) => { try { return localStorage.getItem(k); } catch { return null; } };
const store = (k, v) => { try { v == null ? localStorage.removeItem(k) : localStorage.setItem(k, v); } catch { /* private mode */ } };

// What the page cannot do without (its list of firmwares, the emulator's module): when one does not load, the status
// line says so and Start is off; the page would otherwise sit there with a Start that does nothing.
async function needed(what, load) {
  try { return await load(); } catch (error) {
    document.getElementById("status").textContent = `${what} did not load (${error.message}): reload the page to try again`;
    document.getElementById("start").disabled = true;
    throw error;
  }
}
const loaded = (r) => { if (!r.ok) throw new Error(`HTTP ${r.status}`); return r; };
const catalog = await needed("the list of firmwares", async () => loaded(await fetch("firmwares.json")).json());
// The Hub's firmwares not in the file yet, listed last as not yet run here (none when the Hub
// does not answer in time; the read goes on for the package fallback). The SMK-37's list is its own.
let hubWait;
const newcomers = DEVICE === "fm1"
  ? await Promise.race([hubNewcomers(catalog), new Promise((ok) => { hubWait = setTimeout(() => ok([]), 3000); })]).finally(() => clearTimeout(hubWait))
  : [];
catalog.firmwares.push(...newcomers);
const byId = new Map(catalog.firmwares.map((f) => [f.id, f]));
// the FM-1 Firmware Hub's ids too, where they differ (its cards link here with ?fw=<its id>)
for (const f of catalog.firmwares) if (f.hub && !byId.has(f.hub)) byId.set(f.hub, f);
// ?embed=1: only the device and its controls, for a window on another site (the inline script in
// <head> set data-embed before the first paint; style.css hides the rest). It does not change the
// firmware this browser starts with on the full page.
const EMBED = document.documentElement.hasAttribute("data-embed");
// ?chip=uc25hq80 (or new): the FM-1 with the flash part of units sold since autumn 2026 (UC25HQ80,
// JEDEC B3 60 14) in place of the stock Puya P25Q80: a firmware that knows only the Puya keeps its
// saves in RAM there, as on those units. For firmware authors to try theirs.
const CHIP = ["uc25hq80", "new"].includes((params.get("chip") || "").toLowerCase()) ? "uc25hq80" : "p25q80";
// ?package=URL: a package on another site (https), for a page that lists firmware this one does not
// (mutant.cloud's "Try", other hubs, older versions); &name= names it. It plays like a catalog entry,
// its saved flash kept by its package as every firmware's is, and is not added to the list for later.
const linked = linkedFirmware(params);
if (linked) byId.set(linked.id, linked);
let fw = linked || byId.get(params.get("fw")) || byId.get(stored(DEV.key + "fw")) || byId.get(catalog.default) || catalog.firmwares[0];
// ?flash= / ?script=: a try-out of that firmware (web/tryout.js), from this site's own files: a session of its
// own (this browser's saved flash neither loaded nor saved), started at once where the browser lets it play
let tryOut = null, tryOutError = null;
try {
  tryOut = tryOutOf(params, location.href);
  if (tryOut) Object.assign(tryOut, { fw, files: null, told: null });
} catch (error) { tryOutError = `try-out: ${error.message}`; }
// how the try-out goes, to the page that embeds this one when it is on this origin (never elsewhere)
function tell(state, text = "") {
  if (typeof window === "undefined" || window.parent === window) return;
  try { window.parent.postMessage({ source: "fm1-emu", type: "tryout", state, text }, location.origin); } catch { /* not ours */ }
}
// the last part of a link's path: its file name, where it has one. It is decoded and then split
// again: a link can carry its path in one part with the slashes written %2F (a storage bucket's
// object name), and the parts before the last can be a share's key.
function lastPart(url) {
  let part = url.pathname.split("/").pop();
  // (a malformed escape: the name as written, but for its written slashes)
  try { part = decodeURIComponent(part); } catch { part = part.replace(/%2f/gi, "/").replace(/%5c/gi, "\\"); }
  return part.split(/[/\\]/).pop() || url.host;
}
function linkedFirmware(q) {
  let url;
  try { url = new URL(q.get("package")); } catch { return null; }
  if (url.protocol !== "https:") return null;
  const name = q.get("name") || lastPart(url).replace(/\.fwsc$/i, "");
  return { id: "link", name, version: "", author: "", license: "", about: "",
    repo: url.href, package: url.href, link: true };
}
function endTryOut() {
  if (!tryOut) return;
  tryOut = null;
  const q = new URLSearchParams(location.search);
  q.delete("flash");
  q.delete("script");
  history.replaceState(null, "", `?${q}`);
}
// ?mhz= or the clock kept from the last visit: a whole number of MHz within the clocks offered (one between two of them
// is listed with them). Anything else is no clock: it would go to the machine as it is (not a number: 0 MHz; a huge one:
// a quantum of audio that takes minutes to emulate).
const clockOf = (v) => { const c = Number(v); return Number.isInteger(c) && c >= CLOCKS[0] && c <= CLOCKS[CLOCKS.length - 1] ? c : null; };
// A firmware runs at its package's catalog minimum when that is above the picked clock;
// the pick stays apart so the next firmware runs at it again.
let pickedMhz = clockOf(params.get("mhz")) ?? clockOf(stored("fm1.mhz")) ?? 100;
let mhz = pickedMhz, floorMhz = 0;
// the audio buffer: "interactive" (small: keys answer quickly) unless this device needed a larger
// one ("playback", offered when the sound drops out with time to spare; ?latency= overrides)
// (an AudioContext refuses any other word)
const latencyOf = (v) => (["interactive", "balanced", "playback"].includes(v) ? v : null);
let latency = latencyOf(params.get("latency")) || latencyOf(stored("fm1.latency")) || "interactive";

// whether the browser read that option: one without support for latencyHint (Firefox) never does
let bufferRead = false;

const canvas = document.getElementById("panel");
const ctx = canvas.getContext("2d");
const status = document.getElementById("status");
const startBtn = document.getElementById("start");
const fwSel = document.getElementById("fw");
const mhzSel = document.getElementById("mhz");
const about = document.getElementById("about");
const title = document.getElementById("title");
const openInput = document.getElementById("open");
const bankInput = document.getElementById("bank");
const bankName = document.getElementById("bankname");
const diskInput = document.getElementById("disk");
const diskName = document.getElementById("diskname");
let diskImage = null;
const themeSel = document.getElementById("theme");
const saveStatus = document.getElementById("save-status");
const saveStore = new SaveStore();
const memoryRecords = new Map();
const saveMessage = (text, failed = false) => { saveStatus.textContent = text; saveStatus.dataset.error = String(failed); };
const saveFailure = error => saveMessage(`Not saved in browser: ${error.message}. Export a backup to keep your changes.`, true);

const wasm = await needed("the emulator", async () => loaded(await fetch("fm1_web.wasm")).arrayBuffer());   // the worklet gets its own copy
// (the panel's instance runs no machine: its JIT import is never called)
const ui = (await needed("the emulator", () => WebAssembly.instantiate(wasm, { env: { fm1_jit_compile: () => 0 } }))).instance.exports;
// the panel drawn: 0 the FM-1's, 1 the SMK-37's (setBoard; the canvas takes its size)
let W = 0, H = 0, board = -1;
// the 3D view when it shows (panel3d.js), and what follows a change of board (set below)
let view3d = null, boardChanged = null;
// --above: what sits over the panel in the player (its title, the screen's controls, a warning)
// when the player is scrolled to the top of the window, as by the Play link. From the player, not
// the page's top: the opening and the header above the player scroll away. The big screen does
// not count: the panel goes below it at its full size.
const player = document.getElementById("play");
const fitPanel = () => {
  const bigScreen = document.getElementById("big");
  const big = bigScreen.hidden ? 0 : (bigScreen.getBoundingClientRect().height || 0) + 12;
  const above = canvas.parentElement.getBoundingClientRect().top - player.getBoundingClientRect().top - big;
  document.documentElement.style.setProperty("--above", `${Math.round(above + 12)}px`);   // (12: html's scroll-padding-top)
};
{
  const ro = new ResizeObserver(fitPanel);
  ro.observe(document.querySelector(".deck-head"));
  ro.observe(document.querySelector(".view"));
  ro.observe(document.getElementById("perfwarn"));
}
fitPanel();

let node = null;
let frame = null;            // the latest LCD + LEDs from the audio thread
const down = new Uint8Array(64);           // keys and buttons held (FM-1: matrix ids 0..40; SMK-37: keys 0..36, buttons 37..54)
const encClicks = new Int32Array(8);
const turning = new Uint32Array(9);
const POT_REST = 900;                      // MASTER on a machine just booted (fm1-soc's periph.rs)
let pot = POT_REST;
// SMK-37: its analog inputs as set (pads 0..15, faders 16..19, the pitch / mod wheel 20 / 21)
const PITCH_REST = 535, MOD_REST = 629;
const analog = new Uint16Array(23);
analog[20] = PITCH_REST;
analog[21] = MOD_REST;
function setBoard(b) {
  if (b === board) return;
  board = b;
  ui.panel_board(b);
  W = ui.panel_width();
  H = ui.panel_height();
  canvas.width = W;
  canvas.height = H;
  // the synth's width follows the room left below the header and the bar (index.html's canvas rule)
  document.documentElement.style.setProperty("--aspect", String(W / H));
  document.documentElement.dataset.board = b ? "smk37" : "fm1";
  down.fill(0);
  encClicks.fill(0);
  boardChanged?.();
}
setBoard(DEV.board);

// ---------------------------------------------------------------- firmware and clock
for (const f of catalog.firmwares) if (!f.untested) fwSel.add(new Option(`${f.name} ${f.version}`, f.id));
if (newcomers.length) {
  const group = document.createElement("optgroup");
  group.label = "New on the Hub, not yet run here";
  for (const f of newcomers) group.append(new Option(`${f.name} ${f.version}`, f.id));
  fwSel.append(group);
}
if (linked) fwSel.add(new Option(`${linked.name} (from a link)`, linked.id), 0);
for (const c of new Set([...CLOCKS, mhz].sort((a, b) => a - b))) mhzSel.add(new Option(`${c} MHz`, c));
fwSel.value = fw.id;
mhzSel.value = mhz;

// theme picker: the Rust side exposes the list and switches the panel art
if (themeSel) {
  const n = ui.panel_theme_count();
  const names = [];
  for (let i = 0; i < n; i++) {
    const ptr = ui.panel_theme_name(i);
    const mem = new Uint8Array(ui.memory.buffer);
    let end = ptr;
    while (mem[end]) end++;
    const name = new TextDecoder().decode(mem.subarray(ptr, end));
    names.push(name);
    themeSel.add(new Option(name, name));
  }
  const saved = stored(DEV.key + "theme");
  const idx = saved !== null ? names.indexOf(saved) : -1;
  if (idx >= 0) {
    themeSel.value = saved;
    ui.panel_theme(idx);
  }
  themeSel.addEventListener("change", () => {
    const i = names.indexOf(themeSel.value);
    if (i >= 0) ui.panel_theme(i);
    store(DEV.key + "theme", themeSel.value);
  });
}

// pictures of the firmwares' screens beside this page (tools/firmware_shots.py): each card's, and
// the wall at the top; by the start of the picture's hash, so a new picture is fetched again
let shots = {};
try { shots = await (await fetch("shots/shots.json")).json(); } catch { /* (no pictures here: cards without) */ }
const shotUrl = (id) => (shots[id]?.v ? `shots/${encodeURIComponent(id)}.webp?v=${shots[id].v}` : null);
const picture = (id, cls) => {
  const img = document.createElement("img");
  Object.assign(img, { src: shotUrl(id), alt: "", loading: "lazy", decoding: "async", width: 240, height: 240 });
  if (cls) img.className = cls;
  return img;
};

// the guide's firmware list, one card per catalog entry; "Play" picks it like the select does
const NO_NOTE = "MIDI: no sound from a plain note-on";
const MIDI_NOTES = {
  mvave: "MIDI: channel 2 in the emulator (not yet checked on a real FM-1)",
  "mvave-v15": "MIDI: channel 2 in the emulator (not yet checked on a real FM-1)",
  felucca: "MIDI: its parts play on channels 1–4",
  choralroot: NO_NOTE, hortator: NO_NOTE, "sloop-alg": NO_NOTE, x0x: NO_NOTE,
};
const cards = new Map();
const hubCard = (f) => hubCardUrl(f.hub);
const UNTESTED = "New on the Hub: not yet run in the emulator, so it may not work here";
// the FM-1 page: which entries have an SMK-37 build (that catalog names them)
const twins = new Map();
if (DEVICE === "fm1") {
  try {
    for (const s of (await (await fetch("smk37/firmwares.json")).json()).firmwares) if (s.fm1) twins.set(s.fm1, s.id);
  } catch { /* (no SMK-37 catalog next to this page: no links) */ }
}
{
  const el = (tag, cls, ...kids) => {
    const e = document.createElement(tag);
    if (cls) e.className = cls;
    e.append(...kids);
    return e;
  };
  const link = (href, text) => Object.assign(document.createElement("a"), { href, textContent: text });
  const list = document.getElementById("fwlist");
  for (const f of catalog.firmwares) {
    const play = el("button", "", "Play");
    play.type = "button";
    play.setAttribute("aria-label", `Play ${f.name}`);
    play.addEventListener("click", () => {
      if (fw.id !== f.id) {
        fwSel.value = f.id;
        fwSel.dispatchEvent(new Event("change"));
      }
      scrollTo({ top: 0, behavior: matchMedia("(prefers-reduced-motion: reduce)").matches ? "auto" : "smooth" });
    });
    const links = el("div", "links");
    if (f.byo) links.append(link(f.download, `download ${DEV.stock}`), link(f.repo, "notes ↗"));
    else {
      links.append(link(f.repo, `source · ${f.license} ↗`));
      // the Hub's card has the details and installs it on a real FM-1; the author's installer otherwise
      if (f.hub) links.append(link(hubCard(f), "details & install on the Hub ↗"));
      else if (f.installer) links.append(link(f.installer, "install ↗"));
    }
    // the same firmware on the other device (an SMK-37 build's `fm1`, or an FM-1 entry it names)
    const twin = DEVICE === "smk37" ? f.fm1 : twins.get(f.id);
    if (twin) links.append(link(`${DEV.other.href}?fw=${twin}`, `also on the ${DEV.other.name}`));
    const by = [f.author + (f.base ? ` (${f.base})` : ""), f.porter && `SMK-37 port: ${f.porter}`].filter(Boolean).join(" · ");
    // its screen, clicked like Play (for the mouse; the keyboard has the Play button)
    const pic = shotUrl(f.id) ? [el("div", "pic", picture(f.id))] : [];
    if (pic.length) pic[0].addEventListener("click", () => play.click());
    const card = el("li", pic.length ? "has-pic" : "", ...pic,
      el("div", "head", el("b", "", f.name), el("span", "dim", f.version), play),
      el("div", "by", by),
      el("p", "what", f.byo && DEVICE === "fm1" ? "M-VAVE's current version (V16 since October 2026), the one its update page " +
        "installs. Bring your own copy (see below); V15 plays from the card before this one." : f.about));
    if (DEVICE === "fm1" && MIDI_NOTES[f.id]) card.append(el("div", "midi", MIDI_NOTES[f.id]));
    if (f.untested) card.append(el("div", "untested", UNTESTED));
    card.append(links);
    card.dataset.find = [f.name, f.version, f.author, f.base, f.porter, f.about].filter(Boolean).join(" ").toLowerCase();
    list.append(card);
    cards.set(f.id, card);
  }

  // the search over the cards: every word somewhere in a card's name, version, author or description
  const search = document.getElementById("fwsearch"), found = document.getElementById("fwcount");
  const count = (n) => `${n} firmware${n === 1 ? "" : "s"}`;
  found.textContent = count(catalog.firmwares.length);
  search.addEventListener("input", () => {
    const words = search.value.toLowerCase().split(/\s+/).filter(Boolean);
    let n = 0;
    for (const card of cards.values()) {
      card.hidden = !words.every((w) => card.dataset.find.includes(w));
      if (!card.hidden) n++;
    }
    found.textContent = words.length ? `${count(n)} of ${catalog.firmwares.length}` : count(n);
  });

  // the opening: the catalog's counts, and the wall of its screens (those that show the firmware
  // itself: tools/firmware_shots.json keeps an error screen off it), in a fixed order so it looks
  // the same at every visit; each column twice over, for the drift's loop. The counts are of the
  // firmwares that run here: not the Hub's newcomers, which nobody has run here yet.
  const runs = catalog.firmwares.filter((f) => !f.untested);
  const all = runs.length, own = runs.filter((f) => f.byo || f.author === "M-VAVE").length;
  document.getElementById("hero-count").textContent = String(all);
  document.getElementById("hero-community").textContent = String(all - own);
  const wall = document.getElementById("wall");
  const onWall = catalog.firmwares.filter((f) => shotUrl(f.id) && shots[f.id].wall !== false)
    .map((f, i) => [(i * 37) % 101, f]).sort((a, b) => a[0] - b[0]).map(([, f]) => f);
  const COLS = 6, PER = 8;
  if (onWall.length >= COLS * 2) {
    for (let c = 0; c < COLS; c++) {
      const mine = onWall.filter((_, i) => i % COLS === c).slice(0, PER);
      wall.append(el("div", "col", ...[...mine, ...mine].map((f) => picture(f.id))));
    }
  } else wall.hidden = true;
}
const heroPlay = document.getElementById("hero-play");

// Cached packages are pinned to their exact bytes. Checking for updates is explicit.
const packages = new Map();
let localFw = null;
class NeedFile extends Error {}
async function keptEntry(id) {
  try { return await saveStore.entry(DEV.key + id); }
  catch (error) { saveFailure(error); return null; }
}
async function packageOf(f) {
  if (f.id === "local") return { bytes: f.bytes, url: null };
  if (packages.has(f.id)) return packages.get(f.id);
  const kept = !f.link && await keptEntry(f.id);   // (a link's entry is whichever link ran last)
  if (kept) {
    const got = { bytes: kept.package, url: kept.url };
    packages.set(f.id, got);
    return got;
  }
  if (f.byo) {
    // Migration: old versions stored only uploaded stock packages, by catalog ID.
    let bytes;
    try { bytes = await saveStore.get("packages", f.id); } catch (error) { saveFailure(error); }
    if (!bytes) throw new NeedFile();
    const got = { bytes, url: null };
    packages.set(f.id, got);
    return got;
  }
  const got = await fetchPackage(f);
  packages.set(f.id, got);
  noteVersion(f, got.version);
  return got;
}
// A package that had gone came as the one the Hub lists now: show the version that runs.
function noteVersion(f, version) {
  if (!version || version === f.version) return;
  f.version = version;
  const opt = [...fwSel.options].find((o) => o.value === f.id);
  if (opt) opt.text = `${f.name} ${f.version}`;
  cards.get(f.id)?.querySelector(".head .dim")?.replaceChildren(f.version);
  if (f === fw) showFirmware();
}
const keptLocal = await keptEntry("local");
if (keptLocal) {
  localFw = { id: "local", name: keptLocal.name, version: "", bytes: keptLocal.package };
  fwSel.add(new Option(`${localFw.name} (your file)`, "local"), 0);
  if (params.get("fw") === "local" || (!params.has("fw") && stored(DEV.key + "fw") === "local")) { fw = localFw; fwSel.value = "local"; }
}
for (const f of catalog.firmwares.filter(f => f.byo)) {
  try { await packageOf(f); } catch { /* user has not opened a stock package yet */ }
}
let bank = null;                           // a DX7 32-voice bank for the stock firmware, or null

let loadedUrl = null;                      // the package the running machine came from

function showFirmware() {
  title.textContent = `${DEV.product} · ${fw.name} (emulated)`;
  heroPlay.textContent = `Play ${fw.name}`;
  for (const [id, card] of cards) {
    card.classList.toggle("on", id === fw.id);
    card.querySelector("button").textContent = id === fw.id ? "Selected" : "Play";
  }
  const b = document.createElement("b");
  b.textContent = `${fw.name} ${fw.version}`.trim();
  let parts;
  if (fw.id === "local") {
    parts = [b, "Opened from this computer; kept with its saved flash after Start."];
  } else if (fw.link) {
    parts = [b, "From a link: not in this page's list, so it may not run here."];
  } else if (fw.byo) {
    const dl = document.createElement("a");
    dl.href = fw.download;
    dl.textContent = `download ${DEV.stock} from M-VAVE`;
    const doc = document.createElement("a");
    doc.href = fw.repo;
    doc.textContent = "how it runs";
    const have = packages.has(fw.id) ? " Your copy is kept in this browser; open another .fwsc to replace it." :
      " Then click \u201cOpen .fwsc\u2026\u201d (or drop the file on the synth); this browser keeps it for next time.";
    parts = [b, "M-VAVE's own firmware. This page does not host it and cannot fetch it: ", dl, "." + have +
      (DEVICE === "fm1" ? " It starts with a small patch bank of the emulator's own; \u201cDX7 bank\u2026\u201d loads a 32-voice .syx · " :
        " (A MIDI controller: its notes go to USB / Bluetooth MIDI, so no sound here; slower than real time in the browser so far.) · "), doc];
  } else {
    const links = document.createElement("span");
    links.className = "links";
    const a = document.createElement("a");
    a.href = fw.repo;
    a.textContent = `source · ${fw.license} ↗`;
    links.append(a);
    if (fw.hub) {
      const h = document.createElement("a");
      h.href = hubCard(fw);
      h.textContent = "on the Hub ↗";
      links.append(h);
    }
    const what = document.createElement("span");
    what.className = "what";
    what.textContent = fw.about;
    parts = [b, `by ${fw.author}`, links, what];
    if (fw.untested) {
      const note = document.createElement("span");
      note.className = "untested";
      note.textContent = UNTESTED + ".";
      parts.push(" ", note);
    }
  }
  if (loadedUrl) {
    const p = document.createElement("a");
    p.href = loadedUrl;
    p.textContent = loadedUrl.replace(/\/$/, "").split("/").pop();   // April OS: its installer page
    parts.push(" Running ", p, ".");
  }
  about.replaceChildren(...parts);
  for (const o of mhzSel.options) o.disabled = Number(o.value) < floorMhz;
  mhzSel.title = !floorMhz ? "" : `This firmware needs at least ${floorMhz} MHz` +
    (mhz > pickedMhz ? `; ${pickedMhz} MHz stays picked for the others` : "");
  const q = new URLSearchParams(location.search);
  q.set("fw", fw.id);
  q.set("mhz", pickedMhz);
  if (!fw.link) { q.delete("package"); q.delete("name"); }
  history.replaceState(null, "", `?${q}`);
  const full = new URLSearchParams(fw.id === "local" ? "" : { fw: fw.id });
  if (fw.link) for (const k of ["package", "name"]) if (q.has(k)) full.set(k, q.get(k));
  if (tryOut) for (const k of ["flash", "script"]) if (q.has(k)) full.set(k, q.get(k));
  document.getElementById("fullpage").href = `./${String(full) ? `?${full}` : ""}`;
}
showFirmware();

fwSel.addEventListener("change", () => {
  fw = byId.get(fwSel.value) || localFw;
  endTryOut();
  loadedUrl = null; floorMhz = 0;
  if (!EMBED && !fw.link) store(DEV.key + "fw", fw.id);   // a link is not kept: the next visit has the last pick
  showFirmware();
  fwSel.blur();                 // back to playing from the keyboard
  if (node) boot();
});
mhzSel.addEventListener("change", () => {
  pickedMhz = mhz = Number(mhzSel.value);
  store("fm1.mhz", pickedMhz);
  showFirmware();
  mhzSel.blur();
  if (node) boot();
});

// a package from this computer: the file picker or a drop on the panel. With M-VAVE's entry
// chosen, or a file named like theirs, it is that entry's copy and is kept for next time.
async function openLocal(file) {
  if (!file) return;
  const mv = catalog.firmwares.find((f) => f.byo);
  if (mv && (fw.byo || DEV.stockFile.test(file.name))) {
    const bytes = new Uint8Array(await file.arrayBuffer());
    packages.set(mv.id, { bytes, url: null });
    fw = mv;
    fwSel.value = mv.id;
    if (!EMBED) store(DEV.key + "fw", mv.id);
    loadedUrl = null; floorMhz = 0;
    showFirmware();
    if (node) boot();
    else status.textContent = `${file.name} ready: click Start`;
    return;
  }
  localFw = { id: "local", name: file.name.replace(/\.fwsc$/i, ""), version: "", bytes: new Uint8Array(await file.arrayBuffer()) };
  let opt = [...fwSel.options].find((o) => o.value === "local");
  if (!opt) fwSel.add(opt = new Option("", "local"), 0);
  opt.text = `${localFw.name} (your file)`;
  fwSel.value = "local";
  fw = localFw;
  if (!EMBED) store(DEV.key + "fw", "local");
  loadedUrl = null; floorMhz = 0;
  showFirmware();
  if (node) boot();
  else status.textContent = `${file.name} ready: click Start`;
}
openInput.addEventListener("change", () => { openLocal(openInput.files[0]); openInput.value = ""; });
bankInput.addEventListener("change", async () => {
  const file = bankInput.files[0];
  bankInput.value = "";
  if (!file) return;
  bank = new Uint8Array(await file.arrayBuffer());
  bankName.textContent = file.name;
  if (node) boot();
});
if (diskInput) diskInput.addEventListener("change", async () => {
  const file = diskInput.files[0];
  diskInput.value = "";
  if (!file) return;
  diskImage = new Uint8Array(await file.arrayBuffer());
  if (diskName) diskName.textContent = file.name;
  if (node) boot();
});
const stage = document.querySelector(".stage");
stage.addEventListener("dragover", (e) => { e.preventDefault(); });
stage.addEventListener("drop", (e) => {
  e.preventDefault();
  const file = [...e.dataTransfer.files].find((f) => /\.(fwsc|syx|img)$/i.test(f.name));
  if (!file) return;
  if (/\.syx$/i.test(file.name)) {
    file.arrayBuffer().then((b) => { bank = new Uint8Array(b); bankName.textContent = file.name; if (node) boot(); });
  } else if (/\.img$/i.test(file.name)) {
    file.arrayBuffer().then((b) => { diskImage = new Uint8Array(b); if (diskName) diskName.textContent = file.name; if (node) boot(); });
  } else {
    openLocal(file);
  }
});

// ---------------------------------------------------------------- the screen, for eyes that need more
// Big screen: the LCD again above the panel, as large as the page allows. Colours: the screen's
// pixels by their brightness in two colours of strong contrast, on the big screen and the panel's.
// Both are remembered for both devices.
const SCHEMES = { yellow: [[0, 0, 0], [255, 221, 0]], white: [[0, 0, 0], [255, 255, 255]], paper: [[255, 255, 255], [0, 0, 0]] };
const bigBtn = document.getElementById("bigscreen");
const big = document.getElementById("big");
const colourSel = document.getElementById("colours");
const lcdRaw = new Uint16Array(240 * 240), lcdOut = new Uint16Array(240 * 240);
let haveLcd = false, recolour = null, bigImg = null, rgba = null;
const rgb565 = (p) => [(p >> 11) * 255 / 31, ((p >> 5) & 63) * 255 / 63, (p & 31) * 255 / 31];
function setColours(name) {
  const sc = SCHEMES[name];
  colourSel.value = sc ? name : "";
  recolour = null;
  if (sc) {
    // brightness (the eye's, a quarter of the way to its brightest primary, so that blue text
    // still shows): its darkest tenth to the background, anything over half lit the full colour
    recolour = new Uint16Array(65536);
    for (let p = 0; p < 65536; p++) {
      const [r, g, b] = rgb565(p), luma = 0.2126 * r + 0.7152 * g + 0.0722 * b;
      const t = Math.min(1, Math.max(0, ((luma + (Math.max(r, g, b) - luma) / 4) / 255 - 0.1) / 0.45));
      const [R, G, B] = sc[0].map((bg, i) => bg + (sc[1][i] - bg) * t);
      recolour[p] = (Math.round(R * 31 / 255) << 11) | (Math.round(G * 63 / 255) << 5) | Math.round(B * 31 / 255);
    }
  }
  store("fm1.colours", sc ? name : "");
  if (haveLcd) showLcd();
}
function setBig(on) {
  big.hidden = !on;
  bigBtn.setAttribute("aria-pressed", String(on));
  document.documentElement.toggleAttribute?.("data-big", on);
  store("fm1.bigscreen", on ? "1" : "");
  fitPanel();
  if (on && haveLcd) showLcd();
}
// the latest screen (lcdRaw) to the panel's, recoloured, and to the big screen when it shows
function showLcd() {
  const out = recolour ? lcdOut : lcdRaw;
  if (recolour) for (let i = 0; i < out.length; i++) out[i] = recolour[lcdRaw[i]];
  new Uint16Array(ui.memory.buffer, ui.panel_lcd(), 240 * 240).set(out);
  view3d?.lcd(out);
  if (big.hidden) return;
  if (!rgba) {
    rgba = new Uint32Array(65536);         // (ImageData's bytes: R, G, B, A, little-endian)
    for (let p = 0; p < 65536; p++) { const [r, g, b] = rgb565(p).map(Math.round); rgba[p] = 0xff000000 | (b << 16) | (g << 8) | r; }
    bigImg = new ImageData(240, 240);
  }
  const px = new Uint32Array(bigImg.data.buffer);
  for (let i = 0; i < out.length; i++) px[i] = rgba[out[i]];
  big.getContext("2d").putImageData(bigImg, 0, 0);
}
for (const [v, t] of [["", "As the firmware draws it"], ["yellow", "Yellow on black"], ["white", "White on black"], ["paper", "Black on white"]])
  colourSel.add(new Option(t, v));
setColours(stored("fm1.colours") || "");
setBig(stored("fm1.bigscreen") === "1");
bigBtn.addEventListener("click", () => setBig(big.hidden));
colourSel.addEventListener("change", () => setColours(colourSel.value));

// ---------------------------------------------------------------- drawing
let leds = null;                           // the latest LED levels (the 3D view's)
function draw() {
  const mem = () => ui.memory.buffer;
  if (frame) {
    if (frame.lcd) {
      lcdRaw.set(frame.lcd);
      haveLcd = true;
      frame.lcd = null;
      showLcd();
    }
    new Float32Array(mem(), ui.panel_leds(), 41).set(frame.leds);
    leds = frame.leds;
    if (frame.pads) for (let p = 0; p < 16; p++) ui.panel_set(5, p, frame.pads[p]);
  }
  for (let i = 0; i < 64; i++) ui.panel_set(0, i, down[i]);
  for (let i = 0; i < 8; i++) ui.panel_set(1, i, encClicks[i]);
  ui.panel_set(2, 0, pot);
  for (let i = 0; i < 9; i++) {
    ui.panel_set(3, i, turning[i]);
    if (turning[i]) turning[i]--;
  }
  if (board === 1) for (let i = 0; i < 23; i++) ui.panel_set(4, i, analog[i]);
  if (view3d) {
    view3d.draw({ down, leds, encClicks, pot });
    requestAnimationFrame(draw);
    return;
  }
  const p = ui.panel_draw();
  if (p) ctx.putImageData(new ImageData(new Uint8ClampedArray(mem(), p, W * H * 4), W, H), 0, 0);
  requestAnimationFrame(draw);
}
requestAnimationFrame(draw);
// a browser short of memory drops what a canvas holds, and a still panel is not drawn again by itself
canvas.addEventListener("contextrestored", () => ui.panel_redraw());
document.addEventListener("visibilitychange", () => {
  if (document.visibilityState === "visible") ui.panel_redraw();
});

// ---------------------------------------------------------------- input to the machine
const send = (m) => node && node.port.postMessage(m);
function setKey(id, on) {
  if (down[id] === (on ? 1 : 0)) return;
  down[id] = on ? 1 : 0;
  send({ type: "key", id, down: on });
}
function turn(i, clicks) {
  encClicks[i] += clicks;
  turning[i] = 10;
  send({ type: "enc", enc: ui.panel_enc_id(i), clicks });
}
function setPot(v) {
  pot = Math.max(0, Math.min(1023, Math.round(v)));
  turning[7] = 10;                           // (the FM-1's knob 7: its pot; the SMK-37's K8)
  send({ type: "pot", value: pot });
}
// SMK-37: an analog input (a pad's force, a fader, a wheel)
function setAnalog(i, v) {
  v = Math.max(0, Math.min(1023, Math.round(v)));
  if (analog[i] === v) return;
  analog[i] = v;
  send({ type: "analog", idx: i, value: v });
}
// SMK-37: the velocity of the next keys, as the time between a key's two contacts: 0 (softest)
// .. 1 (hardest) -> 80 ms .. 2 ms (the stock curve: full below ~4 ms, the least above ~100 ms)
function setVelocity(f) {
  send({ type: "vel", us: Math.round(Math.exp(Math.log(80000) + (Math.log(2000) - Math.log(80000)) * Math.max(0, Math.min(1, f)))) });
}
const NKEY = 37, BTN0 = 37;

// pointer: keys and buttons held while pressed (drag across keys: glissando), knobs dragged
// up / down or scrolled, MASTER as a pot. Every pointer on its own, so on a touch screen
// several fingers play a chord, or hold a key while one turns a knob. With a mouse there is
// one pointer, so Shift + click leaves a key or button held when the mouse lets go (for a chord,
// or a firmware's gesture: one button held while another is pressed); a click on it, or Esc,
// lets it go.
const at = (e) => {
  const r = canvas.getBoundingClientRect();
  return [(e.clientX - r.left) * (W / r.width), (e.clientY - r.top) * (H / r.height)];
};
// what is under the pointer (panel_hit's numbers), and its height for a knob's drag: on the flat
// panel in its pixels, in the 3D view in the page's
const hitOf = (e) => (view3d ? view3d.hit(e.clientX, e.clientY) : ui.panel_hit(...at(e)));
const yOf = (e) => (view3d ? e.clientY : at(e)[1]);
const holds = new Uint8Array(64);          // pointers holding each key / button
function press(id) { if (holds[id]++ === 0) setKey(id, true); }
function unpress(id) { if (holds[id] && --holds[id] === 0) setKey(id, false); }
const stuck = new Uint8Array(64);          // keys / buttons left held by a Shift + click
function unstick(id) { if (stuck[id]) { stuck[id] = 0; unpress(id); } }
function unstickAll() { for (let id = 0; id < 64; id++) unstick(id); }
const pointers = new Map();                // pointerId -> { grab, lastY, acc, held }
function onDown(e) {
  const y = yOf(e);
  const p = { grab: hitOf(e), lastY: y, acc: 0, held: -1, stick: false };
  pointers.set(e.pointerId, p);
  e.currentTarget.setPointerCapture(e.pointerId);
  if (p.grab >= 100 && p.grab < 200) {
    // a key or button left held: this click lets it go, and presses nothing
    if (stuck[p.grab - 100]) { unstick(p.grab - 100); p.grab = -1; return; }
    p.held = p.grab - 100;
    p.stick = e.shiftKey;
    // SMK-37: a key hit further down sounds harder
    if (board === 1 && p.held < NKEY) setVelocity(ui.panel_hit_y());
    press(p.held);
  } else if (board === 1 && p.grab >= 200) slide(p, y);
}
// SMK-37: a pad pressed (harder the lower it is hit), a fader or a wheel dragged
function slide(p, y) {
  if (p.grab < 300) setAnalog(p.grab - 200, 700);
  else if (p.grab < 400) setAnalog(16 + p.grab - 300, ui.panel_slide(p.grab - 300, y));
  else setAnalog(p.grab === 400 ? 20 : 21, ui.panel_slide(p.grab === 400 ? 4 : 5, y));
}
function onMove(e) {
  const p = pointers.get(e.pointerId);
  if (!p || p.grab < 0) return;
  const y = yOf(e);
  const keys = board === 1 ? [0, NKEY] : [14, 41];
  if (p.grab >= 100 && p.grab < 200 && p.held >= keys[0] && p.held < keys[1]) {
    if (p.stick) return;                       // a key being left held stays the one clicked
    const h = hitOf(e);                        // glissando over the note keys
    if (h >= 100 + keys[0] && h < 100 + keys[1] && h - 100 !== p.held) {
      unpress(p.held);
      p.held = h - 100;
      if (board === 1) setVelocity(ui.panel_hit_y());
      press(p.held);
    }
  } else if (board === 1 && p.grab >= 300) {
    slide(p, y);
  } else if (p.grab >= 0 && p.grab < (board === 1 ? 8 : 7)) {
    p.acc += p.lastY - y;
    while (p.acc >= 12) { p.acc -= 12; turn(p.grab, 1); }
    while (p.acc <= -12) { p.acc += 12; turn(p.grab, -1); }
  } else if (board === 0 && p.grab === 7) {
    setPot(pot + (p.lastY - y) * 4);
  }
  p.lastY = y;
}
const release = (e) => {
  const p = pointers.get(e.pointerId);
  if (!p) return;
  // (a Shift + click: the pointer's hold stays as the key's, until a click on it or Esc)
  if (p.held >= 0) { if (p.stick && !stuck[p.held]) stuck[p.held] = 1; else unpress(p.held); }
  if (board === 1 && p.grab >= 200 && p.grab < 216) setAnalog(p.grab - 200, 0);   // a pad let go
  if (board === 1 && p.grab === 400) setAnalog(20, PITCH_REST);                   // the pitch wheel springs back
  pointers.delete(e.pointerId);
};
let wheelAcc = 0;
function onWheel(e) {
  const h = hitOf(e);
  if (board === 1 && h >= 300 && h < 304) {          // SMK-37: a fader scrolled
    e.preventDefault();
    setAnalog(16 + h - 300, analog[16 + h - 300] - e.deltaY * 2);
    return;
  }
  if (h < 0 || h > 7) return;
  e.preventDefault();
  if (board === 0 && h === 7) { setPot(pot - e.deltaY * 0.5); return; }
  wheelAcc -= e.deltaY;
  while (wheelAcc >= 40) { wheelAcc -= 40; turn(h, 1); }
  while (wheelAcc <= -40) { wheelAcc += 40; turn(h, -1); }
}
// the panel's input, on the flat panel and on the 3D view's canvas when it shows
function listen(el) {
  el.addEventListener("pointerdown", onDown);
  el.addEventListener("pointermove", onMove);
  el.addEventListener("pointerup", release);
  el.addEventListener("pointercancel", release);
  el.addEventListener("lostpointercapture", release);
  el.addEventListener("wheel", onWheel, { passive: false });
}
listen(canvas);

// ---------------------------------------------------------------- the 3D view (FM-1 only)
// The FM-1 as a 3D model (web/panel3d.js, three.js from a CDN), in place of the flat panel; the
// flat panel again if it cannot load. Remembered for this browser.
const btn3d = document.getElementById("view3d");
let loading3d = null;
async function set3d(on) {
  on = on && board === 0;
  btn3d.hidden = board !== 0;
  btn3d.setAttribute("aria-pressed", String(on));
  if (!on) { view3d?.remove(); view3d = null; return; }
  if (view3d || loading3d) return;          // (shown, or on its way: one view only)
  btn3d.disabled = true;
  try {
    loading3d = import("./panel3d.js").then(({ panel3d }) => panel3d(canvas));
    const view = await loading3d;
    if (btn3d.getAttribute("aria-pressed") !== "true") { view.remove(); return; }
    view3d = view;
    listen(view3d.canvas);
    if (haveLcd) showLcd();
  } catch (error) {
    btn3d.setAttribute("aria-pressed", "false");
    status.textContent = `3D view not loaded (${error.message}): the flat panel`;
  } finally {
    btn3d.disabled = false;
    loading3d = null;
  }
}
btn3d.addEventListener("click", () => {
  const on = !view3d;
  store("fm1.view3d", on ? "1" : "");
  set3d(on);
});
// ?view=3d / ?view=flat: that view this once (a link to it), not kept
const want3d = () => (params.has("view") ? params.get("view") === "3d" : stored("fm1.view3d") === "1");
set3d(want3d());
boardChanged = () => set3d(want3d());   // the SMK-37 has no 3D model: its flat panel

// computer keyboard: A W S E D F T G Y H U J K O L P ; ' = C4..F5, Z X OCT- OCT+, Space PLAY,
// Shift+Space REC, 1..0 FX SEL ENV LFO EDIT GLO HOME SAVE ARP SEQ, arrows / , . encoders. SMK-37:
// the same notes (keys 12..29), Z X OCTAVE- / +, Space SEQ PLAY, Shift+Space SEQ REC, 1..8 the top
// pads, arrows K1 / K2, , . K3. (REC was R, in the gap of the black keys' row: a slip started a
// recording.)
const PIANO = "awsedftgyhujkolp;'";
const BUTTONS = [
  { z: 0, x: 1, " ": 12, "shift ": 13, 1: 2, 2: 3, 3: 4, 4: 5, 5: 6, 6: 7, 7: 8, 8: 9, 9: 10, 0: 11 },
  { z: BTN0 + 4, x: BTN0 + 5, " ": BTN0 + 16, "shift ": BTN0 + 17 },
];
// what each held key pressed, by its place on the keyboard: Space lets go of REC or PLAY, whichever it
// pressed, whether or not Shift is still held
const held = new Map();
const ENC_KEYS = { ArrowLeft: [0, -1], ArrowRight: [0, 1], ArrowDown: [1, -1], ArrowUp: [1, 1], ",": [2, -1], ".": [2, 1] };
function keyId(k, shift = false) {
  const i = PIANO.indexOf(k.toLowerCase());
  if (i >= 0) return (board === 1 ? 12 : 21) + i;
  const map = BUTTONS[board === 1 ? 1 : 0];
  const b = (k === " " && shift ? map["shift "] : undefined) ?? map[k.toLowerCase()];
  return b === undefined ? -1 : b;
}
const padKey = (k) => (board === 1 && /^[1-8]$/.test(k) ? Number(k) - 1 : -1);
addEventListener("keydown", (e) => {
  if (e.key === "Escape") { unstickAll(); return; }
  if (e.metaKey || e.ctrlKey || e.target instanceof HTMLSelectElement) return;
  if (ENC_KEYS[e.key]) { e.preventDefault(); turn(...ENC_KEYS[e.key]); return; }
  const pad = padKey(e.key);
  if (pad >= 0) { e.preventDefault(); if (!e.repeat) setAnalog(pad, 700); return; }
  const id = keyId(e.key, e.shiftKey);
  if (id < 0 || e.repeat) return;
  e.preventDefault();
  if (board === 1 && id < NKEY) setVelocity(0.75);
  held.set(e.code, id);
  setKey(id, true);
});
addEventListener("keyup", (e) => {
  const pad = padKey(e.key);
  if (pad >= 0) { setAnalog(pad, 0); return; }
  const id = held.get(e.code) ?? keyId(e.key, e.shiftKey);
  held.delete(e.code);
  // (a key the mouse holds, or left held by a Shift + click, stays down: its click or Esc lets it go)
  if (id >= 0 && !holds[id]) setKey(id, false);
});

// ---------------------------------------------------------------- MIDI in (Web MIDI)
// The chosen input(s) play the synth through its MIDI IN jack (UART1 at 31250 baud in the
// emulator). Access is asked for only once an input is picked (Chrome asks the visitor), and on
// Start when one was picked on an earlier visit. Channel: channel messages rewritten to one
// channel (0 = as sent).
const midiSel = document.getElementById("midi");
const midiChSel = document.getElementById("midich");
const midiAct = document.getElementById("midiact");
let midi = null, midiAsked = null, midiActOff = 0;
let midiCh = Number(stored("fm1.midich") || 0);
for (let c = 1; c <= 16; c++) midiChSel.add(new Option(String(c), c));
midiChSel.value = midiCh;
const midiWant = () => stored("fm1.midi") || "";
if (!navigator.requestMIDIAccess) {
  midiSel.disabled = midiChSel.disabled = true;
  document.getElementById("midiin").title = "this browser has no Web MIDI (Chrome, Edge and Firefox do)";
}
function midiMessage(e) {
  const d = e.data;
  if (!d.length || !node) return;
  const bytes = Array.from(d);
  if (midiCh && bytes[0] >= 0x80 && bytes[0] < 0xf0) bytes[0] = (bytes[0] & 0xf0) | (midiCh - 1);
  if (board === 1) {
    // the SMK-37 has no MIDI in jack: notes C3..C6 play its keys (the velocity as the time between
    // the contacts), the pitch bend and the mod wheel its wheels
    const st = bytes[0] & 0xf0, k = bytes[1] - 48;
    if ((st === 0x90 || st === 0x80) && k >= 0 && k < NKEY) {
      const on = st === 0x90 && bytes[2] > 0;
      if (on) setVelocity((bytes[2] - 1) / 126);
      if (on || !holds[k]) setKey(k, on);       // (a note off leaves a key the mouse holds)
    } else if (st === 0xe0) {
      const bend = ((bytes[2] << 7) | bytes[1]) - 8192;
      setAnalog(20, PITCH_REST + (bend >= 0 ? bend / 8191 * (640 - PITCH_REST) : bend / 8192 * (PITCH_REST - 445)));
    } else if (st === 0xb0 && bytes[1] === 1) {
      setAnalog(21, MOD_REST - bytes[2] / 127 * (MOD_REST - 474));
    }
  } else {
    send({ type: "midi", bytes });
  }
  if (bytes[0] < 0xf8) {
    midiAct.classList.add("on");
    clearTimeout(midiActOff);
    midiActOff = setTimeout(() => midiAct.classList.remove("on"), 120);
  }
}
// listen to the wanted inputs only; the list follows devices coming and going
function midiConnect() {
  if (!midi) return;
  const want = midiSel.value;
  const names = [...midi.inputs.values()].map((i) => i.name);
  for (const o of [...midiSel.options]) if (o.value !== "" && o.value !== "*" && !names.includes(o.value)) o.remove();
  for (const n of names) if (![...midiSel.options].some((o) => o.value === n)) midiSel.add(new Option(n, n));
  if ([...midiSel.options].some((o) => o.value === want)) midiSel.value = want;
  for (const input of midi.inputs.values())
    input.onmidimessage = want === "*" || want === input.name ? midiMessage : null;
}
async function midiOpen() {
  if (midi || !navigator.requestMIDIAccess) return midiConnect();
  midiAsked ||= navigator.requestMIDIAccess().then((m) => {
    midi = m;
    midi.onstatechange = midiConnect;
  }, () => {
    midiAsked = null;
    midiSel.value = "";
    status.textContent = "MIDI: access was not given";
  });
  await midiAsked;
  midiConnect();
}
{
  const want = midiWant();
  if (want && want !== "*") midiSel.add(new Option(want, want));
  midiSel.value = want;
}
midiSel.addEventListener("change", () => {
  store("fm1.midi", midiSel.value);
  if (midiSel.value) midiOpen(); else midiConnect();
});
midiChSel.addEventListener("change", () => {
  midiCh = Number(midiChSel.value);
  store("fm1.midich", midiCh);
});

// ---------------------------------------------------------------- is the device keeping up?
// Two measures, per second: the load (the share of the audio thread's time the emulation takes,
// timed in the worklet; over ~100% and the sound must break up) and the drift of the audio
// clock against the wall clock (getOutputTimestamp: the output falls behind when quanta come
// late, also with a load below 100% when the buffer is too small for this device's hiccups).
// Some seconds of either, once the JIT has warmed up, bring up a warning that offers the fix.
// The speed shown is the emulator's own: emulated time per time spent emulating (as
// `node web/bench.mjs` and `fm1-live --bench` print it); at 1x a device just keeps up.
const warnBox = document.getElementById("perfwarn");
// The highest clock each firmware (id@version) ran out of time at during this visit: below it the
// emulated chip is too slow for the firmware, on any device (the audio blocks it leaves unfilled,
// fm1_starved), so the advice offers none of those clocks. Kept for the visit only: the clock the
// user settles on is stored, and a firmware or emulator update can change where the floor is.
const outOfTime = new Map();
const fwKey = () => `${fw.id}@${fw.version || fw.name}`;   // (every package from this computer is "local")
// The advice offers no clock below the catalog's minimum either (tools/clock_floors.py), which
// holds only for the package it was measured on: another build of the firmware can need more or less.
const minMhzOf = (f, hash) => f.minMhz && hash.slice(0, 16) === f.minMhzPackage ? f.minMhz : 0;
const catalogMin = () => running ? minMhzOf(fw, running.record.hash) : 0;
const perf = {
  reset() {
    this.busy = 0; this.span = 0; this.emulated = 0; this.idle = 0; this.idleShare = 0; this.worst = 0;
    this.secs = 0; this.bad = 0; this.drops = 0; this.loads = []; this.speeds = []; this.drift = 0;
    this.stamp = null; this.jit = null; this.dismissed = false;
    this.starved = 0; this.starvedTotal = 0; this.starvedSecs = 0; this.starvedRun = 0;
    warnBox.hidden = true;
  },
  add(m) {
    this.busy += m.busy;
    this.span += (m.quanta * m.frames) / 44.1;     // ms of audio those quanta stand for
    this.emulated += m.emulated ?? 0;              // ms of emulated time they ran
    this.idle += m.idle ?? 0;                      // of which idle skipping jumped over
    this.starved += m.starved ?? 0;                // audio blocks the firmware left unfilled
    if (m.worst > this.worst) this.worst = m.worst;
    this.jit = m.jit;
  },
  load() { return this.loads.length ? this.loads[this.loads.length - 1] : 0; },
  loadText() { return this.loads.length ? `${Math.round(100 * this.load())}%` : "…"; },
  speed() { return this.speeds.length ? this.speeds[this.speeds.length - 1] : NaN; },
  speedText() { return Number.isFinite(this.speed()) ? `${this.speed().toFixed(this.speed() < 10 ? 1 : 0)}x real time` : "…"; },
  // once a second: close the window, judge it
  second(m) {
    if (this.span > 0) this.loads.push(this.busy / this.span);
    // (a whole-millisecond worklet clock: a second's quanta still add up to a fair figure)
    if (this.busy > 0 && this.emulated > 0) this.speeds.push(this.emulated / this.busy);
    if (this.emulated > 0) this.idleShare = Math.min(1, this.idle / this.emulated);
    if (this.loads.length > 30) this.loads.shift();
    if (this.speeds.length > 30) this.speeds.shift();
    const starved = this.starved;
    this.busy = 0; this.span = 0; this.emulated = 0; this.idle = 0; this.starved = 0;
    const ts = ac.getOutputTimestamp?.();
    let drift = 0;
    if (ts && ts.contextTime > 0) {
      if (this.stamp) {
        const wall = (ts.performanceTime - this.stamp.performanceTime) / 1000;
        if (wall > 0.5) drift = 1 - (ts.contextTime - this.stamp.contextTime) / wall;
      }
      this.stamp = ts;
    }
    this.drift = drift;
    if (++this.secs <= 3 || m.halted) return;      // (the first seconds: booting, compiling)
    if (starved > 0) {
      this.starvedTotal += starved;
      this.starvedSecs++;
      outOfTime.set(fwKey(), Math.max(mhz, outOfTime.get(fwKey()) ?? 0));
    }
    this.starvedRun = starved > 0 ? this.starvedRun + 1 : 0;
    const over = this.load() > 0.95, late = drift > 0.02;
    if (late) this.drops++;
    this.bad = over || late ? this.bad + 1 : 0;
    const hungry = this.starvedRun >= 2;
    if ((hungry || this.bad >= 3) && warnBox.hidden && !this.dismissed) this.warn(over, hungry);
  },
  // A lower clock that brings the load down to ~80%, if one does. The cost of emulating a
  // second is a fixed part (about a quarter at the clocks offered: the peripherals, the audio, the
  // JIT's dispatch) and the cycles the firmware runs, which a lower clock cuts only where the
  // firmware runs more of them than the lower clock has: the time it idles is skipped (fm1_soc's
  // skip_idle), so a firmware that mostly idles (M-VAVE's: 70-80% of the time at 120-240 MHz)
  // does the same work at any clock, and a lower one does not help it (measured: 2.6x real time
  // at 60 MHz, 2.4x at 240; Felucca 5.0x at 60 MHz, 2.0x at 240).
  lowerClock(load) {
    const FIXED = 0.25, busy = mhz * (1 - this.idleShare);   // MHz of cycles the firmware runs
    const at = (c) => load * (FIXED + (1 - FIXED) * Math.min(busy, c) / Math.max(busy, 1));
    const clocks = this.lowerClocks();
    const lower = clocks.filter((c) => at(c) <= 0.8);
    const pick = lower.length ? lower[lower.length - 1] : clocks[0];
    return pick && at(pick) < 0.85 * load ? pick : null;     // only where it clearly helps
  },
  lowerClocks() {
    return CLOCKS.filter((c) => c < mhz && c > (outOfTime.get(fwKey()) ?? 0) && c >= catalogMin());
  },
  warn(over, hungry) {
    const load = this.load();
    const pick = over && !hungry ? this.lowerClock(load) : null;
    const text = document.getElementById("perfwarn-text");
    const fix = document.getElementById("perfwarn-fix");
    // (a debugger attached, as DevTools open, runs the WebAssembly 3-4x slower)
    const devtools = " If the browser's developer tools are open, close them: they slow the emulator down 3-4x.";
    fix.hidden = false;
    if (hungry) {
      // (a higher clock costs this device more; overloaded already, it would only trade one dropout for another)
      const up = over ? null : CLOCKS.find((c) => c > Math.max(mhz, outOfTime.get(fwKey()) ?? 0) && c >= catalogMin());
      text.textContent = `${fw.name} runs out of time at ${mhz} MHz: the emulated chip is too slow for it, so its ` +
        `own sound breaks up, on any device.` + (up ? " The real FM-1 runs at 240 MHz." : !over ?
          " No higher clock gives it enough, the desktop version too." :
          ` This device can't run it faster in real time. A faster device or the desktop version will play it.`);
      fix.hidden = !up;
      if (up) {
        fix.textContent = `Use ${up} MHz`;
        fix.onclick = () => { setClock(up); };
      }
    } else if (over && pick) {
      text.textContent = `This device can't run ${fw.name} at ${mhz} MHz in real time (it needs ${Math.round(100 * load)}% ` +
        `of the audio thread), so the sound breaks up. It needs less at a lower clock.` + devtools;
      fix.textContent = `Use ${pick} MHz`;
      fix.onclick = () => { setClock(pick); };
    } else if (over) {
      // (a lower clock exists but would not help: say why)
      const why = !this.lowerClocks().length ? "" : this.idleShare >= 0.3
        ? " A lower clock would not help: the emulator skips the time this firmware idles, so it costs about the same at any clock."
        : " A lower clock would help only a little.";
      text.textContent = `This device can't run ${fw.name} at ${mhz} MHz in real time (it needs ` +
        `${Math.round(100 * load)}% of the audio thread), so the sound breaks up.` + why + devtools +
        ` A faster device or the desktop version will play it.`;
      fix.hidden = true;
    } else if (latency !== "playback") {
      text.textContent = `The sound drops out although the emulator has time to spare (load ${Math.round(100 * load)}%): ` +
        `this device's audio buffer is too small for it. A larger one adds a little delay to the keys.`;
      fix.textContent = "Use a larger audio buffer";
      fix.onclick = () => { setLatency("playback"); };
    } else {
      text.textContent = `The sound drops out on this device, even with the larger audio buffer (load ${Math.round(100 * load)}%).`;
      fix.hidden = true;
    }
    warnBox.hidden = false;
  },
  // for a public bug report: what ran, what the device is and how it kept up, as a Markdown code block.
  // What it holds is listed for the user in index.html and smk37/index.html (#perfwarn-copy's title).
  report(processor) {
    const r = (v, d = 0) => (Number.isFinite(v) ? v.toFixed(d) : "?");
    const loads = this.loads.map((l) => Math.round(100 * l)), jit = this.jit;
    const on = running || { fw, mhz }, firmware = [on.fw.id, on.fw.version];
    // (a link's name is anyone's text: a backtick in it could end the code block)
    const quoted = (s) => JSON.stringify(s.replaceAll("`", "'").slice(0, 60));
    if (on.fw.id === "local") firmware.push(quoted(on.fw.name));
    if (on.fw.link) {
      // (any other part of the address can be a share's key, the last one too unless it is a .fwsc file;
      // a link without &name= is named after that last part)
      const url = new URL(on.fw.package), last = lastPart(url);
      if (on.fw.name !== last) firmware.push(quoted(on.fw.name));
      firmware.push(`from ${url.origin}${/\.fwsc$/i.test(last) ? `, file ${quoted(last)}` : ""}`);
    }
    const build = /[?&]v=([\w.-]+)/.exec(document.querySelector('script[src^="main.js"]')?.src)?.[1];
    return [
      "```",
      `FM-1 emulator report (${location.origin}${location.pathname} · build ${build ?? "?"})`,
      `firmware: ${firmware.filter(Boolean).join(" ")} · package ${running?.record.hash.slice(0, 16) ?? "?"} · ` +
        `clock ${on.mhz} MHz · JIT ${params.get("jit") === "0" ? "off" : "on"}` +
        (CHIP === "p25q80" ? "" : ` · flash ${CHIP}`),
      `browser: ${navigator.userAgent}`,
      `cores: ${navigator.hardwareConcurrency ?? "?"} · memory: ${navigator.deviceMemory ?? "?"} GB · processor: ${processor ||
        (/Macintosh/.test(navigator.userAgent) ? "? (browsers say Intel on every Mac)" : "?")}`,
      `audio: ${ac ? `${ac.sampleRate} Hz, buffer "${latency}"${bufferRead ? "" : " (this browser did not read it)"}, ` +
        `base latency ${r(1000 * (ac.baseLatency ?? NaN), 1)} ms, ` +
        `output latency ${r(1000 * (ac.outputLatency ?? NaN), 1)} ms` : "not started"}`,
      `speed (emulated time per time spent emulating, last ${this.speeds.length} s): ${this.speeds.map((v) => r(v, 2)).join(" ")}x real time`,
      `load (last ${loads.length} s): ${loads.join(" ")}% · worst quantum since the audio started ${r(this.worst, 1)} ms of ${r(128 / 44.1, 1)}`,
      `audio clock drift: ${r(100 * this.drift, 1)}% · seconds with drops: ${this.drops} · idle skipped: ${r(100 * this.idleShare)}% of the time`,
      `firmware out of time: ${this.starvedSecs} s, ${this.starvedTotal} audio blocks not computed in time (its own sound ` +
        `breaks up at this clock, on any device)`,
      `jit: ${jit ? `${jit.regions} regions compiled, ${jit.failed} failed${jit.error ? ` (${jit.error})` : ""} · ` +
        `compiling took ${r(jit.compileMs)} ms, the longest ${r(jit.compileMaxMs, 1)} ms` : "?"}`,
      `emulated: ${frame ? r(frame.ms / 1000, 1) : "?"} s · short audio quanta: ${frame?.short ?? "?"}`,
      "```",
    ].join("\n");
  },
};
document.getElementById("perfwarn-copy").addEventListener("click", async (e) => {
  const b = e.currentTarget, ua = navigator.userAgentData;
  // (awaited only where there is one: Safari copies only while it still handles the click)
  const processor = ua?.getHighEntropyValues && (await ua.getHighEntropyValues(["architecture"]).catch(() => null))?.architecture;
  const text = perf.report(processor);
  try {
    await navigator.clipboard.writeText(text);
    b.textContent = "Copied";
  } catch {
    prompt("Copy this report:", text);     // (no clipboard access: let them copy it)
  }
  setTimeout(() => { b.textContent = "Copy a report"; }, 2000);
});
document.getElementById("perfwarn-close").addEventListener("click", () => {
  warnBox.hidden = true;
  perf.dismissed = true;
});
function setClock(c) {
  pickedMhz = mhz = c;
  if (![...mhzSel.options].some((o) => Number(o.value) === c)) mhzSel.add(new Option(`${c} MHz`, c));
  mhzSel.value = c;
  store("fm1.mhz", c);
  showFirmware();
  boot();
}
async function setLatency(l) {
  const was = latency;
  try {
    await bootQueue;
    await flushRunning(true);
    latency = l;
    // a larger buffer needs a new audio context: rebuild the graph, boot again
    node.port.onmessage = null;
    node.disconnect();
    node = null;
    running = null;
    await ac.close();
    await startAudio();
    store("fm1.latency", l);              // (kept once there is a graph with it)
    if (await boot()) return await ac.resume();
  } catch (error) {
    status.textContent = `the audio buffer was not changed: ${error.message}`;
    // no graph came of it: the buffer is the one it was, for the graph Start makes, and a context half made is closed
    if (!node) {
      latency = was;
      if (ac) { ac.close().catch(() => {}); ac = null; }
    }
  }
  // Not done. The old machine still there (its flash could not be read): it plays on. None (the old graph is
  // closed, the new one or its boot failed): Start makes one again.
  if (running) node.port.postMessage({ type: "resume" });
  else { startBtn.hidden = false; startBtn.disabled = false; }
}

// ---------------------------------------------------------------- audio: start on a click
let ac = null, last = null, bootSeq = 0, booting = 0;
// the boot whose machine the page shows (its screen, LEDs and status line): the latest asked for, or, when that one
// failed and left the machine before it running, that machine's; and what the failed one said, kept in the status line
let showing = 0, bootFailed = "";

let bootQueue = Promise.resolve(), running = null, requestId = 0;
const sessions = new Map(), bootWaiters = new Map(), snapshotWaiters = new Map();

function sameSectors(a, b) {
  return a.length === b.length && a.every((s, i) => {
    if (s.at !== b[i].at) return false;
    const left = new DataView(s.data.buffer, s.data.byteOffset, s.data.byteLength);
    const right = new DataView(b[i].data.buffer, b[i].data.byteOffset, b[i].data.byteLength);
    for (let at = 0; at < s.data.length; at += 4) if (left.getUint32(at) !== right.getUint32(at)) return false;
    return true;
  });
}
function saveSnapshot(session, flash, flashRevision) {
  session.flash = flash;
  const sectors = changedSectors(session.base, flash);
  if (session.ephemeral) {                 // a try-out: kept for an export, never stored
    session.record = { ...session.record, sectors };
    if (running === session) saveMessage("A try-out: not saved in this browser (Export a backup keeps it)");
    return Promise.resolve();
  }
  session.record = { ...session.record, sectors };
  memoryRecords.set(session.record.hash, session.record);
  if (!session.forceSave && session.revision && sameSectors(session.persistedSectors || [], sectors)) {
    session.pending = Promise.resolve(session.pending).then(() => saveStore.remember(session.record.hash, session.entry));
    session.pending.then(() => { if (running === session) saveMessage("Saved in this browser"); })
      .catch(error => { if (running === session) saveFailure(error); });
    return session.pending;
  }
  session.record.unsaved = true;
  if (running === session) saveMessage("Saving…");
  const record = session.record;
  session.pending = (session.pending || Promise.resolve()).catch(() => {}).then(async () => {
    const { unsaved: _unsaved, ...stored } = record;
    const revision = await saveStore.save({ ...stored, revision: session.revision }, session.entry);
    session.revision = revision;
    record.unsaved = false;
    session.persistedSectors = record.sectors;
    session.forceSave = false;
    session.record.revision = revision;
    // Keep the newest memory snapshot, even when an earlier transaction has just completed.
    const latest = memoryRecords.get(record.hash);
    if (latest) latest.revision = revision;
    if (running === session && session.record === record && session.observedRevision === flashRevision) saveMessage("Saved in this browser");
  });
  session.pending.catch(error => { if (running === session) saveFailure(error); });
  return session.pending;
}

async function flushRunning(pause = false) {
  const session = running;
  if (!session) return;
  if (ac.state === "suspended") await ac.resume();
  const request = ++requestId;
  const response = new Promise((resolve, reject) => {
    const timer = setTimeout(() => {
      snapshotWaiters.delete(request);
      node?.port.postMessage({ type: "cancel-snapshot", request });
      reject(new Error("flash snapshot timed out"));
    }, 10000);
    snapshotWaiters.set(request, { seq: session.seq, resolve, reject, timer });
  });
  node.port.postMessage({ type: "snapshot", seq: session.seq, request, pause });
  await response;
  // A storage failure leaves the snapshot in memory, available for export and retry.
  await session.pending?.catch(() => {});
}

// Serialize machine replacement, including the snapshot of the old machine. Requests that
// became obsolete while downloading are skipped; every actual boot receives an acknowledgement.
function boot(options = {}) {
  const seq = showing = ++bootSeq, f = fw, picked = pickedMhz;
  // (the picks as stored for the next visit, which are those that ask for this machine: while it runs, a later pick
  // that does not boot gives them back. Not the firmware in a window on another site, which stores none: it is the
  // full page's)
  const kept = [...(EMBED ? [] : [DEV.key + "fw"]), "fm1.mhz"].map((k) => [k, stored(k)]);
  bootFailed = "";
  const task = async () => {
    if (seq !== bootSeq) return false;
    const importedBank = bank;
    let got, trying = null;
    try {
      got = await packageOf(f);
      if (tryOut && tryOut.fw === f && !options.imported) {
        tell("loading");
        try {
          trying = tryOut.files ||= await loadTryOut(tryOut, fetch);
        } catch (error) {             // (the firmware boots as it would without the try-out)
          tell("error", error.message);
          tryOutError = `try-out: ${error.message}`;
          endTryOut();
        }
      }
      const hash = await packageHash(got.bytes);
      const floor = minMhzOf(f, hash), clock = Math.max(picked, floor);
      let record = trying ? null : memoryRecords.get(hash);
      if (!record && !trying) {
        try { record = await saveStore.load(hash); } catch (error) { saveFailure(error); }
      }
      if (seq !== bootSeq) return false;
      await flushRunning(true);
      // flushRunning may have updated this firmware's most recent snapshot.
      record = trying ? null : options.imported
        ? { ...options.imported, revision: memoryRecords.get(hash)?.revision || options.imported.revision }
        : memoryRecords.get(hash) || record;
      if (options.reset) record = { ...record, sectors: [] };
      const sectors = trying ? trying.sectors : record?.sectors || [];
      const session = { seq, fw: f, mhz: clock, picked, floor, kept, ephemeral: !!trying, forceSave: !!(options.reset || options.imported || record?.unsaved),
        persistedSectors: record?.sectors || [], entry: DEV.key + f.id, revision: record?.revision || 0,
        record: { version: 1, hash, name: f.name, byo: !!(f.byo || record?.byo), device: DEVICE, package: got.bytes, url: got.url,
          sectors, revision: record?.revision || 0 } };
      sessions.set(seq, session);
      loadedUrl = got.url;
      mhz = clock;
      floorMhz = floor;
      mhzSel.value = clock;
      showFirmware();
      // every key let go on the machine that runs, before the page forgets it holds them: if this
      // boot fails, that machine plays on, and a key left held would sound with nothing to let it go
      for (let id = 0; id < 64; id++) if (down[id]) setKey(id, false);
      down.fill(0); holds.fill(0); stuck.fill(0); pointers.clear(); encClicks.fill(0);
      frame = last = null;
      booting = seq;
      perf.reset();
      const ready = new Promise((resolve, reject) => {
        const timer = setTimeout(() => {
          bootWaiters.delete(seq);
          running = null;
          node?.port.postMessage({ type: "cancel-boot", seq });
          reject(new Error("firmware boot timed out"));
        }, 30000);
        bootWaiters.set(seq, { resolve, reject, timer });
      });
      node.port.postMessage({ type: "boot", seq, wasm: wasm.slice(0), package: got.bytes.slice().buffer,
        sectors: packSectors(sectors).buffer, syx: importedBank ? importedBank.slice().buffer : null,
        script: trying?.script ? new TextEncoder().encode(trying.script).buffer : null,
        disk: diskImage ? diskImage.slice().buffer : null,
        mhz: clock, jit: params.get("jit") !== "0", chip: CHIP,
        // (?ahead=0: each quantum emulates only for its own frames, as before the even pace)
        ahead: params.has("ahead") ? Number(params.get("ahead")) : undefined });
      status.textContent = `booting ${f.name}…`;
      if (trying) { tryOut.told = null; tell("booting"); }
      await ready;
      if (bank === importedBank) bank = null; // imports seed flash once; saved edits win on later boots
      return true;
    } catch (error) {
      if (bank === importedBank) bank = null;
      booting = 0;
      node?.port.postMessage({ type: "resume" });
      if (seq === bootSeq) {
        status.textContent = error instanceof NeedFile
          ? `${f.name}: open your ${DEV.stock} to boot it` : `${f.name}: ${error.message}`;
        if (running) {
          bootFailed = status.textContent;
          // M-VAVE's entry without its file stays picked: what it says of where its file is found stays shown, and
          // the file opened next is its copy. The machine that plays is shown meanwhile, named in the status line.
          if (error instanceof NeedFile) show(running);
          else backTo(running);
        }
      }
      if (trying) tell("error", error.message);
      return false;
    }
  };
  bootQueue = bootQueue.then(task, task);
  return bootQueue;
}

// A boot that failed left the machine before it running (the worklet keeps it until the next one has booted): the page
// is that machine's again, the firmware and the clock picked back to its own, so that what is shown is what plays, and
// what the next visit opens is what it would have opened before the pick. (Not for M-VAVE's entry waiting for its
// file, which stays picked: boot.)
function backTo(session) {
  fw = session.fw;
  mhz = session.mhz;
  pickedMhz = session.picked;
  floorMhz = session.floor;
  show(session);
  for (const [k, v] of session.kept) store(k, v);
  if (fw.id === "local") {
    localFw = fw;
    const opt = [...fwSel.options].find((o) => o.value === "local");
    if (opt) opt.text = `${fw.name} (your file)`;
  } else {
    // its entry's package is the one it runs: not one opened or fetched in its place for the boot that failed (a file
    // the emulator refused as M-VAVE's copy), which the entry's next boot would be given
    packages.set(fw.id, { bytes: session.record.package, url: session.record.url });
  }
  fwSel.value = fw.id;
  mhzSel.value = mhz;
  loadedUrl = session.record.url;
  // (a link is its package and name in the address, which the pick that failed took out of it)
  if (fw.link) {
    const q = new URLSearchParams(location.search);
    q.set("package", fw.package);
    q.set("name", fw.name);
    history.replaceState(null, "", `?${q}`);
  }
  showFirmware();
}

// A booted machine becomes the one the page shows: the panel is its board's, and the controls that stay where they
// were put are sent to it as the page shows them, a new machine having its own defaults (MASTER only once it was
// turned: a try-out's script may set it from its first millisecond). Once for each machine: when it boots, or, for
// one that booted while a later pick was waiting, when that pick fails and the page goes back to it.
function show(session) {
  showing = session.seq;
  if (session.shown) return;
  session.shown = true;
  setBoard(session.board);
  if (session.board === 1) for (let i = 16; i < 22; i++) send({ type: "analog", idx: i, value: analog[i] });
  else if (pot !== POT_REST) send({ type: "pot", value: pot });
}

// the audio graph: a context with the chosen buffer, the emulator's worklet node in it
async function startAudio(auto = false) {
  bufferRead = false;
  ac = new AudioContext({ sampleRate: 44100, get latencyHint() { bufferRead = true; return latency; } });
  // (auto: without a click, only where the browser lets this page play: else the context is closed again)
  if (auto && ac.state !== "running" && !await new Promise((resolve) => {
    const timer = setTimeout(() => resolve(false), 500);
    ac.onstatechange = () => { if (ac.state === "running") { clearTimeout(timer); resolve(true); } };
  })) {
    ac.onstatechange = null;
    await ac.close();
    ac = null;
    return false;
  }
  // (a browser has the audio worklet only for a page it trusts: one from https, or from this computer. Over plain
  // http from another one, as a build tried from a second device, there is none, and nothing to run the emulator in)
  if (!ac.audioWorklet) throw new Error("this page is not on https or localhost, and the browser gives such a page no audio worklet to run the emulator in");
  await ac.audioWorklet.addModule("worklet.js");
  node = new AudioWorkletNode(ac, "fm1", { numberOfInputs: 0, outputChannelCount: [2] });
  node.connect(ac.destination);
  node.port.onmessage = onWorklet;
  perf.reset();
  // Boot now waits for a worklet acknowledgement; let its thread run even on browsers
  // that create an AudioContext suspended until the Start gesture is resumed explicitly.
  await ac.resume();
  return true;
}

// what the audio thread sends: the screen and LEDs with its timing, boot and error news
function onWorklet(e) {
  const m = e.data;
  if (m.type === "error") {
    if (m.fatal && running?.seq === m.seq) {
      running = null;
      for (const [id, pending] of snapshotWaiters) if (pending.seq === m.seq) {
        clearTimeout(pending.timer); snapshotWaiters.delete(id); pending.resolve();
      }
    }
    const waiter = bootWaiters.get(m.seq);
    if (waiter) { clearTimeout(waiter.timer); bootWaiters.delete(m.seq); waiter.reject(new Error(m.message)); }
    if (m.seq === showing) status.textContent = `${(sessions.get(m.seq)?.fw || fw).name}: ${m.message}`;
    return;
  }
  if (m.type === "flash-changed") {
    const session = sessions.get(m.seq);
    if (session) session.observedRevision = m.revision;
    if (session === running && !session.ephemeral) saveMessage("Saving…");
    return;
  }
  if (m.type === "snapshot") {
    const session = sessions.get(m.seq);
    if (session && m.flash) {
      session.observedRevision = m.revision;
      saveSnapshot(session, m.flash, m.revision);
    }
    const waiter = snapshotWaiters.get(m.request);
    if (waiter?.seq === m.seq) {
      clearTimeout(waiter.timer); snapshotWaiters.delete(m.request);
      if (m.error) waiter.reject(new Error(m.error)); else waiter.resolve();
    }
    return;
  }
  if (m.type === "booted") {
    const session = sessions.get(m.seq), waiter = bootWaiters.get(m.seq);
    if (!session || !waiter) return;
    running = session;
    session.board = m.board;
    for (const key of sessions.keys()) if (key !== m.seq) sessions.delete(key);
    session.base = m.base;
    session.observedRevision = m.revision;
    saveSnapshot(session, m.flash, m.revision);
    clearTimeout(waiter.timer); bootWaiters.delete(m.seq); waiter.resolve();
    if (m.seq === bootSeq) {
      booting = 0;
      show(session);
    }
    return;
  }
  if (m.type !== "frame" || booting || m.seq !== showing) return;
  if (running?.ephemeral && tryOut?.files && tryOut.told !== m.seq && m.ms >= tryOut.files.end + 500) {
    tryOut.told = m.seq;                          // (its input script has played: the machine is the visitor's)
    tell("playing");
  }
  // Preserve an update not yet drawn when a status-only message arrives.
  if (!m.lcd && frame?.lcd) m.lcd = frame.lcd;
  frame = m;
  perf.add(m);
  const now = performance.now();
  if (!last || now - last.t > 1000) {
    // the machine these frames are of: the firmware and the clock picked, but for M-VAVE's entry picked without its
    // file (boot). Then nothing is judged: a warning and the clock it offers would be of the pick (second() judges
    // no halted machine).
    const on = running?.seq === m.seq ? running : { fw, mhz };
    perf.second(on.fw === fw && on.mhz === mhz ? m : { halted: true });
    status.textContent = (tryOutError ? `${tryOutError} · ` : "") + (bootFailed ? `${bootFailed} · ` : "") +
      (m.halted ? `${on.fw.name}: the emulated CPU halted` :
      `${on.fw.name} · ${on.mhz} MHz · ${perf.speedText()} · load ${perf.loadText()} · ` +
      `${(m.ms / 1000).toFixed(1)} s`);
    // (hover: what the figures mean, the JIT's work in the audio thread, and the audio's health)
    status.title = [`speed: how much faster than real time the emulator runs this firmware on this device ` +
      `(emulated time per time spent emulating; below 1x the sound breaks up)`,
      `load: the share of the audio thread's time the emulator takes (over 100%: the sound breaks up)`,
      m.jit ? `JIT: ${m.jit.regions} regions compiled, ${m.jit.failed} failed${m.jit.error ? ` (${m.jit.error})` : ""}` : "",
      `${m.short} short audio quanta (the firmware's audio fell behind its own clock)`].filter(Boolean).join("\n");
    last = { t: now };
  }
}

async function start(auto = false) {
  startBtn.disabled = true;
  status.textContent = "starting audio…";
  if (!node && !await startAudio(auto)) {         // (auto: the browser wants a click first)
    startBtn.disabled = false;
    status.textContent = "click Start to play the try-out";
    tell("start");
    return;
  }
  const started = await boot();
  if (!started) { startBtn.disabled = false; return; }
  if (midiSel.value) midiOpen();                  // (an input picked on an earlier visit)
  await ac.resume();
  startBtn.hidden = true;
  // a phone on its side: the synth fills the screen, so bring all of it into view
  if (!auto && matchMedia("(orientation: landscape) and (max-height: 560px)").matches) canvas.scrollIntoView({ block: "center" });
}
// What keeps the audio from starting (worklet.js did not load, the device refuses the context) is said, and Start is
// there to try again, with a graph of its own.
const tryStart = (auto) => start(auto).catch((error) => {
  if (!node && ac) { ac.close().catch(() => {}); ac = null; }
  startBtn.disabled = false;
  status.textContent = `the audio did not start: ${error.message}`;
  if (tryOut) tell("error", error.message);
});
startBtn.addEventListener("click", () => tryStart());
if (tryOutError) status.textContent = tryOutError;
else if (tryOut) {
  saveMessage("A try-out: it starts from the firmware's own flash and is not saved in this browser");
  tryStart(true);
}

// Persistence controls use the running machine's identity, even while another firmware is selected.
const action = fn => async () => { try { await fn(); } catch (error) { saveFailure(error); } };
document.getElementById("save-now").addEventListener("click", action(async () => {
  if (!running) throw new Error("start a firmware first");
  await flushRunning();
}));
document.getElementById("export-save").addEventListener("click", action(async () => {
  if (!running) throw new Error("start a firmware first");
  await flushRunning();
  const record = running.record;
  const url = URL.createObjectURL(new Blob([exportSave(record)], { type: "application/json" }));
  const link = document.createElement("a");
  link.href = url;
  link.download = `${record.name.replace(/[^a-z0-9_-]/gi, '_')}.fm1save`;
  link.click();
  setTimeout(() => URL.revokeObjectURL(url), 1000);
}));
document.getElementById("import-save").addEventListener("change", action(async () => {
  const input = document.getElementById("import-save"), file = input.files[0];
  input.value = "";
  if (!file) return;
  if (file.size > 16 << 20) throw new Error("backup too large");
  const record = await importSave(await file.text(), async hash => {
    const kept = memoryRecords.get(hash) || await saveStore.load(hash);
    if (kept) return kept.package;
    if (localFw?.bytes && await packageHash(localFw.bytes) === hash) return localFw.bytes;
    for (const got of packages.values()) if (await packageHash(got.bytes) === hash) return got.bytes;
    return null;
  });
  if (!confirm(`Import “${record.name}”? This replaces any saved flash for the same firmware package.`)) return;
  await bootQueue;
  await flushRunning();
  let existing;
  try { existing = await saveStore.load(record.hash); } catch (error) { saveFailure(error); }
  record.byo ||= memoryRecords.get(record.hash)?.byo || existing?.byo || false;
  record.revision = memoryRecords.get(record.hash)?.revision || existing?.revision || 0;
  memoryRecords.set(record.hash, record);
  // Explicit imports are always a local entry, independent of the currently selected stock firmware.
  localFw = { id: "local", name: record.name, version: "", bytes: record.package };
  let opt = [...fwSel.options].find(o => o.value === "local");
  if (!opt) fwSel.add(opt = new Option("", "local"), 0);
  opt.text = `${record.name} (your file)`;
  fw = localFw; fwSel.value = "local";
  if (!EMBED) store(DEV.key + "fw", "local");
  bank = null;
  loadedUrl = null; floorMhz = 0;
  showFirmware();
  if (node) await boot({ imported: record });
  else status.textContent = `${record.name} backup ready: click Start`;
}));
document.getElementById("reset-save").addEventListener("click", action(async () => {
  if (!running || running.entry !== DEV.key + fw.id) throw new Error("start the selected firmware first");
  if (!confirm(`Reset saved settings and patches for “${running.record.name}”? Export a backup first if you want to keep them.`)) return;
  bank = null;
  await boot({ reset: true });
}));
document.getElementById("update-firmware").addEventListener("click", action(async () => {
  if (fw.id === "local" || fw.byo) throw new Error("open a new .fwsc file to update this firmware");
  const selected = fw;
  saveMessage(`Checking ${selected.name}…`);
  const got = await fetchPackage(selected);
  const hash = await packageHash(got.bytes);
  packages.set(selected.id, got);
  noteVersion(selected, got.version);
  if (fw !== selected) return;
  if (running?.record.hash === hash) { saveMessage("Firmware is up to date"); return; }
  if (node) await boot();
  else saveMessage("Firmware ready: click Start");
}));
document.addEventListener("visibilitychange", () => {
  if (document.visibilityState === "hidden" && running) flushRunning().catch(saveFailure);
});

// Closing a tab is best effort: the browser may terminate the worklet before its reply.
// Frequent quiet autosaves remain the durable fallback.
addEventListener("pagehide", () => {
  if (running) flushRunning().catch(saveFailure);
});

// Saved hashes remain accessible after catalog updates and subsequent local-file imports.
const savedVersions = document.getElementById("saved-versions");
document.getElementById("browse-saves").addEventListener("click", action(async () => {
  const records = new Map((await saveStore.list()).map(r => [r.hash, r]));
  for (const [hash, record] of memoryRecords) records.set(hash, record);
  savedVersions.replaceChildren();
  for (const record of records.values()) {
    if (record.device && record.device !== DEVICE) continue;
    savedVersions.add(new Option(`${record.name} · ${record.hash.slice(0, 12)}`, record.hash));
  }
  saveMessage(records.size ? "Choose a saved firmware, then Open saved firmware" : "No saved firmwares yet");
}));
document.getElementById("open-saved-version").addEventListener("click", action(async () => {
  const hash = savedVersions.value;
  const record = memoryRecords.get(hash) || await saveStore.load(hash);
  if (!record) throw new Error("choose a saved firmware first");
  await bootQueue;
  await flushRunning();
  localFw = { id: "local", name: record.name, version: "", bytes: record.package };
  let opt = [...fwSel.options].find(o => o.value === "local");
  if (!opt) fwSel.add(opt = new Option("", "local"), 0);
  opt.text = `${record.name} (saved version)`;
  fw = localFw; fwSel.value = "local";
  if (!EMBED) store(DEV.key + "fw", "local");
  bank = null; loadedUrl = null; floorMhz = 0; showFirmware();
  if (node) await boot();
  else status.textContent = `${record.name} saved version ready: click Start`;
}));
