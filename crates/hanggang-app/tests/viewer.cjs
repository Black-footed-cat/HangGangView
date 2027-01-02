// Run with Node 22+ and jsdom 27 on NODE_PATH. No production JS dependencies.
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const { JSDOM } = require("jsdom");

const html = fs.readFileSync(path.join(__dirname, "../ui/index.html"), "utf8");
const script = html.split("<script>")[1].split("</script>")[0];
new Function(script);

function mount(native) {
  const { window } = new JSDOM(html, { runScripts: "outside-only", pretendToBeVisual: true });
  const messages = [];
  const errors = [];
  window.addEventListener("error", e => errors.push(e.error));
  if (native) window.ipc = { postMessage: s => messages.push(JSON.parse(s)) };
  const context = new Proxy({}, { get: () => () => ({ addColorStop() {} }) });
  window.HTMLCanvasElement.prototype.getContext = () => context;
  let bounds;
  window.HTMLElement.prototype.getBoundingClientRect = () => bounds;
  function resize(width, height) {
    bounds = { left: 0, top: 0, width, height };
    window.dispatchEvent(new window.Event("resize"));
  }
  resize(1000, 600);
  window.eval(script);
  const $ = selector => window.document.querySelector(selector);
  const all = selector => [...window.document.querySelectorAll(selector)];
  const key = key => window.dispatchEvent(new window.KeyboardEvent("keydown", { key }));
  const ids = () => all(".tile").map(el => el.dataset.peerId);
  const layout = expected => assert.equal($(".tile-grid")?.dataset.layout, expected);
  const mouse = (selector, type, opts = {}) => {
    const EventType = type === "wheel" ? window.WheelEvent
      : type.startsWith("pointer") ? window.PointerEvent : window.MouseEvent;
    $(selector).dispatchEvent(new EventType(type, { bubbles: true, ...opts }));
  };
  const close = () => {
    window.close();
    assert.deepEqual(errors, []);
  };
  return { window, messages, $, all, key, mouse, ids, layout, resize, close };
}

function demo() {
  const { window, $, all, key, mouse, ids, layout, resize, close } = mount(false);
  const scene = name => $(`[data-scene="${name}"]`).click();
  const select = value => $(`[data-pref][value="${value}"]`).click();
  const screens = ["minsu", "jihun", "hyunwoo", "__self__"];
  const jump = i => all("#peerSwitcher button")[i].click();
  const drag = (x, y) => {
    mouse(".split-gutter", "pointerdown");
    mouse(".split-gutter", "pointermove", { clientX: x, clientY: y });
    mouse(".split-gutter", "pointerup");
  };
  const ratio = n => assert.equal($(".split-gutter").getAttribute("aria-valuenow"), String(n));
  layout("trio");
  jump(1); jump(2); assert.deepEqual(ids(), ["jihun"]);
  $(".tile").click(); assert.deepEqual(ids(), ["jihun"]);
  mouse(".tile-hud", "dblclick"); layout("single");
  mouse(".tile", "dblclick"); layout("trio");
  mouse("#peerSwitcher", "wheel", { deltaY: -1 }); assert.deepEqual(ids(), ["__self__"]);
  mouse("#peerSwitcher", "wheel", { deltaY: 1 }); layout("trio");
  $(".tile").click(); layout("single");
  mouse(".tile", "mouseup", { button: 3 }); layout("trio");
  for (let i = 0; i < 4; i++) {
    key(String(i + 1));
    assert.deepEqual(ids(), [screens[i]]);
    key(String(i + 1)); layout("trio");
  }
  key("ArrowLeft"); assert.deepEqual(ids(), ["__self__"]);
  key("ArrowRight"); assert.deepEqual(ids(), ["minsu"]);
  key("0"); layout("trio");
  key("ArrowRight"); assert.deepEqual(ids(), ["minsu"]);
  key("Escape"); layout("trio");
  jump(2); jump(0); layout("trio");
  assert.equal(all(".peer-pill [data-mute]").length, 3);
  assert.equal(all(".tile-hud [data-mute]").length, 0);
  $("[data-mute=jihun]").click();
  const mutedIds = () => all(".tile.muted").map(el => el.dataset.peerId);
  key("M");
  assert.deepEqual(mutedIds(), ["jihun"]);
  assert.equal($("#masterMutedPill").hidden, false);
  assert.ok($("#dockMixer").classList.contains("master-muted"));
  key("M");
  assert.equal($("#masterMutedPill").hidden, true);
  assert.deepEqual(mutedIds(), ["jihun"]);
  $("#dockMixer").click(); $("#muteAll").click();
  assert.equal($("#muteAll").getAttribute("aria-pressed"), "true");
  $("#muteAll").click();
  assert.deepEqual(mutedIds(), ["jihun"]);
  key("H"); assert.ok($("#appShell").classList.contains("minimal-hud"));
  scene("split"); layout("horizontal");
  drag(100, 0); ratio(35); drag(999, 0); ratio(65);
  mouse(".split-gutter", "dblclick"); ratio(50);
  resize(749, 600); layout("vertical"); drag(0, 20); ratio(35);
  resize(750, 600); layout("horizontal");
  $("#dockView").click(); select("vertical"); layout("vertical");
  resize(600, 900); select("horizontal"); layout("horizontal");
  scene("live"); layout("stack"); resize(1000, 600); layout("trio");
  scene("solo-live"); layout("single"); assert.deepEqual(ids(), ["__self__"]);
  scene("live"); $("#dockPreview").click(); jump(4);
  assert.deepEqual(ids(), ["__self__"]); jump(0);
  assert.ok($("#selfPreview").hidden);
  scene("quad"); layout("quad"); assert.deepEqual(ids(), screens);
  assert.ok($("#selfPreview").hidden);
  scene("spotlight"); layout("spotlight"); ratio(74);
  all(".tile")[2].click(); assert.equal(ids()[0], "hyunwoo");
  drag(999, 0); ratio(82); drag(1, 0); ratio(55);
  mouse(".split-gutter", "dblclick"); ratio(74);
  scene("view"); select("Cover"); assert.ok($("#appShell").classList.contains("cover"));
  $('[data-pref="includeSelfInGrid"]').click(); assert.deepEqual(ids(), screens);
  scene("live"); jump(2); $("#btnPip").click();
  $('[data-pip-peer="minsu"]').click(); $("#pipExitBtn").click(); jump(3);
  $("#btnPip").click(); assert.deepEqual(ids(), ["hyunwoo"]);
  scene("live");
  for (let i = 0; i < 3; i++) $("[data-pause]").click();
  assert.equal($(".waiting-title").textContent, "모든 팀원 화면이 일시정지됨");
  assert.equal(all(".resume").length, 3);
  $(".resume").click(); layout("single");
  $("[data-pause]").click();
  $("#resumeAll").click(); layout("trio");
  scene("lobby");
  assert.equal($(".squad-row .dot"), null);
  assert.equal($(".squad-role").textContent, "방장");
  assert.equal($(".squad-status").textContent, "방금 전");
  for (const chip of all(".demo-chip")) chip.click();
  close();
}

async function native() {
  const { window, $, messages, key, mouse, layout, close } = mount(true);
  const patch = () => ({ mode: "room", peers: [
    { id: "a", name: "A", videoLive: true, volume: 62, ready: false },
    { id: "b", name: "B", videoLive: true, volume: 52, ready: true },
  ], selectedWindowTitle: "Previously selected", isMaximized: true });
  const update = window.__hgv.update;
  update(patch());
  layout("horizontal");
  const banner = $("#noticeBanner");
  const visible = () => window.getComputedStyle(banner).display !== "none";
  const notice = "방장이 나가 <A>님이 새 방장이 되었습니다";
  assert.equal(visible(), false);
  update({ notice });
  assert.equal(visible(), true);
  assert.equal(banner.textContent.trim(), notice);
  assert.ok(banner.querySelector(".dot.mint"));
  update({ notice: "" });
  assert.equal(visible(), false);
  update({ notice });
  const sent = messages.length;
  banner.click();
  assert.equal(messages.length, sent);
  update({ notice });
  assert.equal(visible(), false);
  update({ notice: "" });
  update({ notice, error: "연결 오류" });
  assert.equal(visible(), false);
  update({ error: "" });
  assert.equal(visible(), true);
  update({ notice: "" });
  assert.ok($("#appShell").classList.contains("maximized"));
  assert.equal($(".source-name").textContent, "Previously selected");
  update({ selectedWindowId: 42, windows: [{ id: 42, title: "Fresh title" }] });
  assert.equal($(".source-name").textContent, "Fresh title");
  $("#dockMixer").click();
  const slider = $("[data-mx-vol=a]");
  const change = value => {
    slider.value = value;
    slider.dispatchEvent(new window.Event("input"));
    update(patch());
    assert.equal($(".pct").textContent, value + "%");
    assert.equal($("[data-vol=a]").value, String(value));
  };
  mouse("[data-mx-vol=a]", "pointerdown"); change(91);
  mouse("[data-mx-vol=a]", "pointerup"); slider.focus(); change(101);
  slider.dispatchEvent(new window.KeyboardEvent("keydown", { key: "ArrowLeft", bubbles: true }));
  layout("horizontal");
  key("F11"); assert.equal(messages.at(-1).type, "maximize");
  mouse(".split-gutter", "pointerdown");
  mouse(".split-gutter", "pointermove", { clientX: 700 });
  update({ splitRatio: 0.48 });
  mouse(".split-gutter", "pointerup");
  assert.deepEqual(messages.at(-1), { type: "setViewPrefs", splitRatio: 0.65 });
  key("h"); assert.deepEqual(messages.at(-1), { type: "setViewPrefs", minimalHud: true });
  const tick = () => new Promise(resolve => window.requestAnimationFrame(resolve));
  await tick();
  window.__hgv.requestLayout(); await tick();
  assert.equal(messages.filter(m => m.type === "tileRects").length, 2);
  await new Promise(resolve => setTimeout(resolve, 370));
  update(patch()); assert.equal(slider.value, "62");

  const reports = () => messages.filter(m => m.type === "setPipPeer").map(m => m.peerId);
  update({ ...patch(), pipMode: true, focusedPeerId: "b", live: true, selfPreview: true });
  update(patch());
  assert.deepEqual(reports(), ["b"]);
  assert.equal($('[data-pip-peer="__self__"]'), null);
  $('[data-pip-peer="a"]').click();
  assert.deepEqual(reports(), ["b", "a"]);
  const paused = patch();
  paused.peers[0].paused = true;
  update(paused);
  update({ peers: [] });
  update({ live: false });
  assert.deepEqual(reports(), ["b", "a", "b", "__self__", null]);
  update({ ...patch(), pipMode: false, focusedPeerId: "a" });
  update({ pipMode: true });
  assert.equal(reports().at(-1), "a");
  close();
}

function controlsAndTelemetry() {
  const { window, $, all, key, mouse, messages, close } = mount(true);
  const { update, updateTelemetry, updateThumbs } = window.__hgv;
  const peers = [
    { id: "a", name: "A", videoLive: true, volume: 62, muted: true, ready: true },
    { id: "b", name: "B", videoLive: true, volume: 52, muted: false, ready: true },
  ];
  update({ mode: "room", peers, live: true, isMaximized: true, activeReceivers: 2, bitrateMbps: "6.1" });
  assert.equal($(".tb-bitrate").textContent, "1080p60 · 6.1M ×2 (12.2M)");
  assert.match($(".tb-status.live").title, /12\.2 Mbps/);
  key("M");
  assert.deepEqual(messages.at(-1), { type: "toggleMasterMute" });
  update({ masterMuted: true });
  assert.equal($("#masterMutedPill").hidden, false);
  assert.equal($("#masterMutedPill").textContent, "전체 음소거 · M");
  $("#dockMixer").click();
  assert.equal($("#muteAll").getAttribute("aria-pressed"), "true");
  $("#muteAll").click();
  update({ masterMuted: false });
  assert.equal(messages.filter(m => m.type === "toggleMasterMute").length, 2);
  assert.equal(messages.filter(m => m.type === "mute").length, 0);
  assert.deepEqual(all(".tile.muted").map(el => el.dataset.peerId), ["a"]);
  assert.equal($("#masterMutedPill").hidden, true);
  $("#dockCloseMixer").click();

  const stats = [
    { id: "a", ready: true, path: "direct", rtt: 12, fps: 60, res: "1080p" },
    { id: "b", ready: true, path: "relay", rtt: 78, fps: 0, recovering: true, staleMs: 2500 },
  ];
  const tile = $('[data-peer-id="b"]');
  updateTelemetry({ activeReceivers: 3, bitrateMbps: "3.6", uploadMbps: "10.7", peers: stats });
  assert.match($(".tb-bitrate").textContent, /3\.6M ×3 \(10\.7M\)/);
  assert.equal($(".tile-hud .tile-stats").textContent, "직결 · 12ms · 60fps");
  assert.ok($(".tile-hud .dot.mint"));
  assert.equal(tile.querySelector(".tile-stats").textContent, "릴레이 · 78ms · 0fps");
  assert.ok(tile.querySelector(".tile-hud .dot.amber"));
  const badge = tile.querySelector(".tile-stale");
  assert.equal(badge.hidden, false);
  assert.equal(badge.textContent, "영상 복구 중 · 2.5초");
  assert.ok(badge.querySelector(".dot.amber.pulse"));
  updateTelemetry({ activeReceivers: 1, peers: [{ ...stats[1], path: "", recovering: false, fps: 30 }] });
  assert.equal($(".tb-bitrate").textContent, "1080p60 · 3.6M");
  assert.equal(badge.hidden, true);
  assert.equal(tile.querySelector(".tile-stats").textContent, "78ms · 30fps");
  assert.equal(tile.querySelector(".tile-stats .dot").hidden, true);
  assert.equal($(".tile-hud [data-mute]"), null);

  mouse("#titlebar", "mousedown", { clientX: 800 });
  mouse("#titlebar", "mousemove", { clientX: 805 });
  assert.deepEqual(messages.at(-1), { type: "dragWindow", anchorRatio: 0.8 });

  const monitor = { id: 42, title: "모니터 1 · 주 화면 (2560×1440)", isMonitor: true, exe: "전체 모니터" };
  const windows = Array.from({ length: 30 }, (_, i) => ({ id: i + 42, title: "Game " + i }));
  Object.assign(windows[0], { pid: 777, exe: "EscapeFromTarkov.exe" });
  Object.assign(windows[1], { pid: 777, exe: "EscapeFromTarkov.exe" });
  Object.assign(windows[2], { pid: 888, title: "<untrusted>" });
  update({ windows: [monitor, ...windows], gameAudio: false });
  $("#dockSource").click();
  assert.equal(all(".source-card").length, 31);
  assert.ok($(".audio-source").hidden);
  assert.equal($(".source-title").textContent, monitor.title);
  assert.equal($(".source-tag").textContent, "모니터");
  assert.match($(".monitor-warning").textContent, /바탕화면 노출 주의/);
  updateThumbs({ m42: "data:image/png;base64,AA==" });
  assert.equal($(".win-thumb").hidden, false);
  assert.equal(all(".win-thumb")[1].hidden, true);
  $(".source-card").click();
  assert.deepEqual(messages.at(-1), { type: "selectWindow", hwnd: 42, isMonitor: true });
  update({ selectedWindowId: 42, selectedIsMonitor: true });
  assert.equal($(".source-name").textContent, monitor.title);
  assert.equal($("#dockAudio").disabled, false);
  assert.equal($("#dockAudio span").textContent, "게임 소리 없음");
  $("#dockAudio").click();
  assert.equal(messages.at(-1).type, "refreshWindows");
  const select = $("#audioSource");
  assert.equal(window.document.activeElement, select);
  assert.ok(!$(".audio-source").hidden);
  assert.ok($(".audio-source svg"));
  assert.deepEqual([...select.options].map(option => option.value), ["0", "777", "888"]);
  assert.equal(select.options[0].textContent, "게임 소리 없음");
  assert.match(select.options[1].textContent, /EscapeFromTarkov\.exe/);
  assert.equal(select.options[2].textContent, "<untrusted>");
  const choose = pid => {
    select.value = String(pid);
    select.dispatchEvent(new window.Event("change", { bubbles: true }));
    assert.deepEqual(messages.at(-1), { type: "selectAudioSource", pid });
  };
  choose(777);
  update({ audioSourcePid: 777, audioSourceTitle: "EscapeFromTarkov.exe", gameAudio: true });
  assert.equal($("#audioSource"), select);
  assert.equal(select.value, "777");
  assert.equal($("#dockAudio span").textContent, "EscapeFromTarkov.exe");
  assert.ok($("#dockAudio").classList.contains("mint"));
  // Refreshing the picker can omit every window of a minimized game.
  const beforeRefresh = messages.length;
  update({ windows: [monitor, ...windows.slice(2)] });
  assert.equal($("#dockAudio span").textContent, "EscapeFromTarkov.exe");
  assert.ok($("#dockAudio").classList.contains("mint"));
  assert.equal(messages.length, beforeRefresh);
  update({ windows: [monitor, ...windows] });
  assert.equal(select.value, "777");
  choose(0);
  update({ audioSourcePid: 0, audioSourceTitle: "", gameAudio: false });
  assert.equal(select.value, "0");
  assert.ok(!$("#dockAudio").classList.contains("mint"));
  const hiddenThumbs = () => all(".win-thumb").every(img => img.hidden && !img.hasAttribute("src"));
  assert.ok(hiddenThumbs());
  assert.equal($(".monitor-warning").textContent, "모니터 공유 중 · 개인정보 보호를 위해 썸네일 숨김");
  updateThumbs({ m42: "data:image/png;base64,AA==", 42: "data:image/png;base64,AQ==" });
  assert.ok(hiddenThumbs());
  choose(777);
  update({ audioSourcePid: 777, audioSourceTitle: "EscapeFromTarkov.exe", gameAudio: true });
  update({ live: false, audioSourcePid: 0, audioSourceTitle: "", gameAudio: false });
  assert.equal(select.value, "0");
  assert.equal($("#dockAudio span").textContent, "게임 소리 없음");
  assert.deepEqual(messages.at(-1), { type: "refreshWindows" });
  // A stale worker patch from a private session must never be cached.
  assert.ok(hiddenThumbs());
  updateThumbs({ m42: "data:image/png;base64,AA==", 42: "data:image/png;base64,AQ==" });
  assert.equal(all(".win-thumb:not([hidden])").length, 2);
  update({ live: true });
  assert.ok(hiddenThumbs());
  all(".source-card")[1].click();
  assert.deepEqual(messages.at(-1), { type: "selectWindow", hwnd: 42 });
  update({ selectedIsMonitor: false, gameAudio: false });
  assert.ok(!$("#dockAudio").classList.contains("mint"));
  assert.equal(messages.filter(m => m.type === "toggleAudio").length, 0);
  assert.equal($("#dockAudio").disabled, false);
  assert.equal($(".source-name").textContent, "Game 0");
  $("#dockAudio").click();
  assert.deepEqual(messages.at(-1), { type: "toggleAudio" });
  $("#dockSource").click();
  assert.ok($(".audio-source").hidden);
  assert.ok(hiddenThumbs());
  updateThumbs({ m42: "data:image/png;base64,AA==", 42: "data:image/png;base64,AQ==" });
  assert.equal(all(".win-thumb:not([hidden])").length, 2);
  assert.match($(".monitor-warning").textContent, /바탕화면 노출 주의/);
  close();
}

function timedControls() {
  const { window, $, key, mouse, messages, close } = mount(true);
  const { update } = window.__hgv;
  // Advance the two user-facing deadlines without real sleeps or timing races in CI.
  const timers = new Map();
  const schedule = window.setTimeout.bind(window);
  const cancel = window.clearTimeout.bind(window);
  window.setTimeout = (fn, ms, ...args) => {
    if (ms !== 2800 && ms !== 3000) return schedule(fn, ms, ...args);
    timers.set(ms, fn);
    return -ms;
  };
  window.clearTimeout = id => id < 0 ? timers.delete(-id) : cancel(id);
  const fire = ms => {
    const fn = timers.get(ms);
    assert.ok(fn, "expected timer for " + ms);
    timers.delete(ms);
    fn();
  };
  const hidden = () => $("#appShell").classList.contains("dock-autohidden");
  update({ mode: "room", peers: [] });
  assert.ok(!timers.has(2800));
  update({ peers: [{ id: "a", videoLive: true, ready: true, name: "A", volume: 50 }] });
  fire(2800); assert.ok(hidden());
  update({ notice: "방장 변경" }); assert.ok(hidden());
  for (const target of ["[data-mute]", "[data-pause]", "[data-focus]", "#titlebar"]) {
    mouse(target, "pointerdown");
    assert.ok(hidden(), target);
  }
  update({ peers: ["a", "b"].map(id => ({ id, name: id, videoLive: true, ready: true, volume: 50 })) });
  mouse(".split-gutter", "pointerdown");
  assert.ok(hidden());
  mouse(".split-gutter", "pointerup");
  mouse("#workspace", "pointermove", { clientY: 50 }); assert.ok(hidden());
  mouse("#workspace", "pointermove", { clientY: window.innerHeight - 84 }); assert.ok(!hidden());
  fire(2800); key("m"); assert.ok(!hidden());
  mouse("#dockAnchor", "pointerenter"); assert.ok(!timers.has(2800));
  mouse("#dockAnchor", "pointerleave"); assert.ok(timers.has(2800));
  $("#dockView").click();
  assert.ok(!timers.has(2800));
  const pref = $('[data-pref="dockAutoHide"]');
  assert.equal(pref.getAttribute("aria-checked"), "true");
  pref.click();
  assert.deepEqual(messages.at(-1), { type: "setViewPrefs", dockAutoHide: false });
  assert.equal(pref.getAttribute("aria-checked"), "false");
  $("#dockView").click(); assert.ok(!timers.has(2800));
  update({ dockAutoHide: true }); fire(2800); assert.ok(hidden());
  update({ pipMode: true }); assert.ok(!hidden()); assert.ok(!timers.has(2800));
  update({ pipMode: false }); $("#dockMixer").click(); assert.ok(!timers.has(2800));
  $("#dockCloseMixer").click(); fire(2800);
  update({ dockAutoHide: false }); assert.ok(!hidden());
  const exit = () => $(".win-btn.close").click();
  const exits = () => messages.filter(m => m.type === "close").length;
  update({ live: true });
  exit(); assert.equal(exits(), 0);
  assert.equal($("#noticeText").textContent, "화면 공유 중입니다 · 3초 내 다시 누르면 종료됩니다");
  update({ notice: "새 방장" });
  assert.match($("#noticeText").textContent, /공유 중입니다/);
  fire(3000); assert.equal($("#noticeText").textContent, "새 방장");
  exit(); assert.equal(exits(), 0);
  exit(); assert.equal(exits(), 1);
  exit(); update({ live: false });
  assert.ok(!timers.has(3000));
  exit(); assert.equal(exits(), 2);
  close();
}

demo();
controlsAndTelemetry();
timedControls();
native().then(() => console.log("Viewer scenarios and native IPC checks passed"));
