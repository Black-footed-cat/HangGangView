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
  key("M"); assert.equal(all(".tile.muted").length, 3);
  $("#dockMixer").click(); $("#muteAll").click();
  assert.equal(all(".tile.muted").length, 0);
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
  for (const chip of all(".demo-chip")) chip.click();
  close();
}

async function native() {
  const { window, $, messages, key, mouse, layout, close } = mount(true);
  const patch = () => ({ mode: "room", peers: [
    { id: "a", name: "A", videoLive: true, volume: 62, ready: false },
    { id: "b", name: "B", videoLive: true, volume: 52, ready: true },
  ], selectedWindowTitle: "Missing from top 20", isMaximized: true });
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
  assert.equal($(".source-name").textContent, "Missing from top 20");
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

demo();
native().then(() => console.log("Viewer scenarios and native IPC checks passed"));
