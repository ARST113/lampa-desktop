const test = require("node:test");
const assert = require("node:assert/strict");
const vm = require("node:vm");
const fs = require("node:fs");
const path = require("node:path");
const code = fs.readFileSync(path.join(__dirname, "../../src/compat/player/windows-tube.js"), "utf8");

function harness() {
  const listeners = new Map(), commands = [], requests = [];
  let tube, nextId = 0;
  const document = {
    createElement: () => new EventTarget(),
    getElementById: () => true,
    querySelector: () => null,
    documentElement: { classList: { add() {}, remove() {} } }
  };
  const root = {
    __LAMPA_WINDOWS_TUBE__: true,
    document, Event, DOMException, URL, setTimeout, clearTimeout,
    setInterval: () => 1, clearInterval() {}, addEventListener() {},
    $: el => el,
    Lampa: {
      Player: { playdata: () => ({}) },
      PlayerVideo: { registerTube: value => { tube = value; } }
    },
    LampaCompatInitializer: { requestFromLampa: data => ({ ...data }) },
    LampaNativePlayer: {
      on(type, fn) {
        if (!listeners.has(type)) listeners.set(type, new Set());
        listeners.get(type).add(fn);
        return () => listeners.get(type).delete(fn);
      },
      async play(request, options) {
        requests.push(request);
        options.onSession(++nextId);
      },
      async command(action, payload) { commands.push({ action, payload }); }
    }
  };
  root.top = root;
  root.window = root;
  vm.runInNewContext(code, root);
  const create = () => tube.create(() => {});
  const emit = (type, fields = {}, id = nextId) => {
    for (const fn of listeners.get(type) || []) fn({
      sessionId: id, currentTime: 10, duration: 120, paused: false,
      seeking: false, buffering: false, state: "playing", ...fields
    });
  };
  return { create, emit, commands, requests, verify: tube.verify };
}

test("mpv leaves trailer pages to the YouTube tube even when registered first", () => {
  const { verify } = harness();
  for (const url of [
    "https://www.youtube.com/watch?v=JeldQrJB4l4",
    "https://m.youtube.com/watch?v=JeldQrJB4l4&t=30",
    "https://youtube.com/embed/JeldQrJB4l4",
    "http://youtu.be/JeldQrJB4l4",
  ]) assert.equal(verify(url), false, url);
});

test("mpv still handles files and direct streams with YouTube in the path or query", () => {
  const { verify } = harness();
  for (const url of [
    "file:///C:/videos/youtube.com.mp4",
    "http://127.0.0.1:8090/stream.m3u8?source=https://youtu.be/test",
    "https://youtube.com.example.org/movie.mpd",
    "https://example.org/movie.mkv",
  ]) assert.equal(verify(url), true, url);
  assert.equal(verify("magnet:?xt=abc"), false);
});
const flush = () => new Promise(resolve => setImmediate(resolve));
function start(h) {
  const v = h.create();
  v.src = "http://example.test/movie.mp4";
  v.load();
  h.emit("ready");
  return v;
}

test("Watch Together receives one pause/play event per action, even with native echoes", async () => {
  const h = harness(), v = start(h), events = [];
  try {
    for (const type of ["pause", "play", "playing", "waiting"]) v.addEventListener(type, () => events.push(type));
    await v.pause();
    h.emit("timeupdate");
    assert.equal(v.paused, true);
    h.emit("timeupdate", { paused: true, state: "paused" });
    await v.play();
    h.emit("timeupdate", { paused: true, state: "paused" });
    h.emit("timeupdate");
    assert.deepEqual(events.filter(x => x === "pause" || x === "play"), ["pause", "play"]);
    assert.deepEqual(h.commands.map(x => x.action), ["pause", "play"]);
  } finally { v.destroy(); }
});

test("Watch Together receives seek target immediately and stale position cannot undo it", async () => {
  const h = harness(), v = start(h), events = [];
  try {
    v.addEventListener("seeking", () => events.push(["seeking", v.currentTime]));
    v.addEventListener("seeked", () => events.push(["seeked", v.currentTime]));
    v.currentTime = 50;
    assert.equal(v.readyState, 2);
    h.emit("timeupdate", { currentTime: 10 });
    assert.equal(v.currentTime, 50);
    await flush();
    h.emit("timeupdate", { currentTime: 10, seeking: true });
    h.emit("timeupdate", { currentTime: 50, seeking: false });
    assert.deepEqual(events, [["seeking", 50], ["seeked", 50]]);
    assert.equal(v.readyState, 4);
  } finally { v.destroy(); }
});

test("rate correction emits ratechange once per distinct speed", async () => {
  const h = harness(), v = start(h), rates = [];
  try {
    v.addEventListener("ratechange", () => rates.push(v.playbackRate));
    v.playbackRate = 0.98;
    v.playbackRate = 0.98;
    v.playbackRate = 1;
    v.playbackRate = Infinity;
    await flush();
    assert.deepEqual(rates, [0.98, 1]);
    assert.deepEqual(h.commands.map(x => x.payload.speed), [0.98, 1]);
  } finally { v.destroy(); }
});

test("buffering does not emit pause or play and recovery emits playing", () => {
  const h = harness(), v = start(h), events = [];
  try {
    for (const type of ["pause", "play", "waiting", "playing"]) v.addEventListener(type, () => events.push(type));
    h.emit("timeupdate", { buffering: true, state: "buffering" });
    assert.equal(v.readyState, 2);
    h.emit("timeupdate");
    assert.deepEqual(events, ["waiting", "playing"]);
  } finally { v.destroy(); }
});

test("paused startup and old-session events are isolated", () => {
  const h = harness(), old = start(h), v = h.create(), events = [];
  try {
    v.src = "http://example.test/other.mp4";
    v.pause();
    v.addEventListener("playing", () => events.push("playing"));
    v.load();
    assert.equal(h.requests[1].autoplay, false);
    h.emit("ready", {}, 1);
    assert.equal(v.readyState, 0);
    h.emit("ready", { paused: true, state: "paused" });
    assert.equal(v.paused, true);
    assert.equal(v.readyState, 4);
    assert.deepEqual(events, []);
  } finally { old.destroy(); v.destroy(); }
});
