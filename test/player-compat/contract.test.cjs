const { test } = require("node:test");
const assert = require("node:assert/strict");
const { createHarness, plain } = require("./helpers.cjs");

function contract() {
  const harness = createHarness({ load: false });
  harness.load("contract.js");
  return harness;
}

test("contract is installed as a classic script with stable events and commands", () => {
  const { window } = contract();
  assert.equal(typeof window.LampaPlayerCompat, "object");
  assert.equal(window.LampaPlayerCompat.contractVersion, 1);
  assert.deepEqual(Array.from(window.LampaPlayerCompat.EVENTS), [
    "timeupdate",
    "durationchange",
    "ended",
    "error",
    "tracks",
    "subtitle",
    "ready",
    "fullscreen",
  ]);
  assert.deepEqual(Array.from(window.LampaPlayerCompat.COMMANDS), [
    "play",
    "pause",
    "stop",
    "seek",
    "volume",
    "speed",
    "fullscreen",
    "audio_track",
    "subtitle_track",
    "subtitle",
  ]);
  assert.deepEqual(Array.from(window.LampaPlayerCompat.MODES), ["native"]);
});

test("play requests normalize headers, subtitles, mode and start time", () => {
  const { window } = contract();
  const C = window.LampaPlayerCompat;
  const request = C.normalizePlayRequest({
    url: " https://example.test/movie.mkv ",
    title: 42,
    startTime: "12.5",
    headers: [{ name: "Referer", value: "https://example.test" }],
    subtitles: [
      "https://example.test/ru.srt",
      {
        url: "/en.vtt",
        title: "EN",
        offsetSeconds: "-1.5",
        default: true,
        type: "text/vtt",
      },
    ],
    audioTrack: 1,
    subtitleTrack: "external:0",
    volume: "0.4",
    playbackRate: "1.25",
    autoPlay: false,
    mute: true,
    fullscreen: true,
    rect: { x: 10, y: 20, width: 640, height: 360 },
    windowLabel: "main",
  });
  assert.equal(request.url, " https://example.test/movie.mkv ");
  assert.equal(request.title, "42");
  assert.equal(request.startTime, 12.5);
  assert.equal(request.headers.Referer, "https://example.test");
  assert.equal(request.subtitles[1].label, "EN");
  assert.equal(request.subtitles[1].offset, -1.5);
  assert.equal(request.subtitles[1].default, true);
  assert.equal(request.subtitles[1].type, "text/vtt");
  assert.equal(request.audio_track, 1);
  assert.equal(request.subtitle_track, "external:0");
  assert.equal(request.volume, 0.4);
  assert.equal(request.rate, 1.25);
  assert.equal(request.autoplay, false);
  assert.equal(request.muted, true);
  assert.equal(request.fullscreen, true);
  assert.deepEqual(plain(request.rect), {
    x: 10,
    y: 20,
    width: 640,
    height: 360,
  });
  assert.equal(request.window_label, "main");
  assert.equal(request.mode, undefined);
  assert.deepEqual(
    plain(C.normalizePlayRequest({ url: "x", subtitles: false }).subtitles),
    [],
  );
  assert.throws(() => C.normalizePlayRequest({ url: "x", subtitles: true }), {
    code: "ERR_PLAY_SUBTITLES",
  });
  assert.equal(
    C.normalizePlayRequest({ url: "x", mode: "NATIVE" }).mode,
    "native",
  );
  assert.throws(() => C.normalizePlayRequest({ url: "x", mode: "WEB" }), {
    code: "ERR_PLAYER_MODE",
  });
  assert.throws(() => C.normalizePlayRequest({ url: "x", mode: "auto" }), {
    code: "ERR_PLAYER_MODE",
  });
  assert.throws(() => C.normalizePlayRequest({ url: "" }), {
    code: "ERR_PLAY_URL",
  });
  assert.throws(() => C.normalizePlayRequest({ url: "x", startTime: -1 }), {
    code: "ERR_PLAY_START_TIME",
  });
  assert.throws(
    () => C.normalizePlayRequest({ url: "x", headers: { Token: {} } }),
    { code: "ERR_PLAY_HEADERS" },
  );
  assert.throws(
    () =>
      C.normalizePlayRequest({
        url: "x",
        subtitles: [{ url: "/ru.srt", offset: 3601 }],
      }),
    { code: "ERR_PLAY_SUBTITLES" },
  );
  assert.throws(
    () =>
      C.normalizePlayRequest({
        url: "x",
        subtitles: [{ url: "/ru.srt", default: "yes" }],
      }),
    { code: "ERR_PLAY_SUBTITLES" },
  );
  assert.throws(() => C.normalizePlayRequest({ url: "x", volume: 2 }), {
    code: "ERR_PLAY_VOLUME",
  });
  assert.throws(() => C.normalizePlayRequest({ url: "x", rate: 0 }), {
    code: "ERR_PLAY_RATE",
  });
  assert.throws(() => C.normalizePlayRequest({ url: "x", audio_track: 1.5 }), {
    code: "ERR_PLAY_TRACK",
  });
});

test("play fingerprints include tracks, playback options and window geometry", () => {
  const { window } = contract();
  const C = window.LampaPlayerCompat;
  const base = {
    url: "https://example.test/movie.mkv",
    audio_track: 1,
    subtitle_track: "off",
    volume: 0.5,
    rate: 1.5,
    fullscreen: false,
    rect: { x: 0, y: 0, width: 640, height: 360 },
    window_label: "main",
  };
  const first = C.requestFingerprint(C.normalizePlayRequest(base));
  assert.equal(
    first,
    C.requestFingerprint(C.normalizePlayRequest({ ...base })),
  );
  assert.notEqual(
    first,
    C.requestFingerprint(C.normalizePlayRequest({ ...base, audio_track: 2 })),
  );
  assert.notEqual(
    first,
    C.requestFingerprint(
      C.normalizePlayRequest({ ...base, rect: { ...base.rect, width: 800 } }),
    ),
  );
});

test("thumbnail validation preserves signed query strings and enforces the byte limit", () => {
  const { window } = contract();
  const C = window.LampaPlayerCompat;
  const prefix = "https://images.example.test/";
  const exactLimit = prefix + "a".repeat(16 * 1024 - Buffer.byteLength(prefix));
  const signed = "https://images.example.test/backdrop.jpg?token=abc&sig=def";
  assert.equal(C.normalizeThumbnail(signed), signed);
  assert.equal(C.normalizeThumbnail(exactLimit), exactLimit);
  assert.equal(
    C.normalizePlayRequest({ url: "x", thumbnail: signed }).thumbnail,
    signed,
  );
  assert.equal(
    C.normalizePlayRequest({ url: "x", thumbnail: null }).thumbnail,
    undefined,
  );
  for (const thumbnail of [
    exactLimit + "a",
    "https://user:pass@images.example.test/poster.jpg",
    "https://",
    "file:///poster.jpg",
    "https://images.example.test/poster.jpg\n",
    42,
  ]) {
    assert.throws(() => C.normalizeThumbnail(thumbnail), {
      code: "ERR_PLAY_THUMBNAIL",
    });
  }
});

test("play fingerprints redact thumbnail query strings and userinfo", () => {
  const { window } = contract();
  const C = window.LampaPlayerCompat;
  const fingerprint = C.requestFingerprint(
    C.normalizePlayRequest({
      url: "https://example.test/movie.mkv",
      thumbnail: "https://images.example.test/backdrop.jpg?token=abc&sig=def",
    }),
  );
  assert.match(fingerprint, /https:\/\/images\.example\.test\/backdrop\.jpg/);
  assert.doesNotMatch(fingerprint, /token|sig|abc|def/);
});

test("native envelopes and millisecond positions normalize without changing seconds", () => {
  const { window } = contract();
  const C = window.LampaPlayerCompat;
  const event = C.normalizeNativeEvent({
    event: "native-player-event",
    payload: {
      event: "timeupdate",
      sessionId: "native-1",
      payload: { position_ms: 12500, duration_ms: 60000, paused: false },
    },
  });
  assert.equal(event.type, "timeupdate");
  assert.equal(event.sessionId, "native-1");
  assert.equal(event.data.currentTime, 12.5);
  assert.equal(event.data.duration, 60);
  assert.equal(event.data.paused, false);
  assert.equal(
    C.playbackData({ currentTime: 7, duration_sec: 90 }).currentTime,
    7,
  );
  const nested = C.normalizeNativeEvent({
    event: "native-player-event",
    payload: {
      event: "timeupdate",
      data: { session_id: "native-9", currentTime: 4 },
    },
  });
  assert.equal(nested.sessionId, "native-9");
  assert.equal(nested.data.currentTime, 4);
});

test("external subtitle names survive play and command normalization", () => {
  const { window } = contract();
  const C = window.LampaPlayerCompat;
  const named = { url: "/ru.srt", name: "Русские — полные", language: "ru" };
  const expected = { ...named, label: named.name, lang: "ru" };
  assert.deepEqual(
    plain(C.normalizePlayRequest({ url: "x", subtitles: [named] }).subtitles),
    [expected],
  );
  assert.deepEqual(
    plain(C.normalizeCommand("subtitle", named).payload),
    expected,
  );
  assert.deepEqual(
    plain(
      C.normalizeCommand("subtitle", { subtitles: [named] }).payload.subtitles,
    ),
    [expected],
  );
  assert.equal(
    C.normalizePlayRequest({
      url: "x",
      subtitles: [{ ...named, title: "Title", label: "Label" }],
    }).subtitles[0].label,
    "Label",
  );
  assert.equal(
    C.normalizePlayRequest({ url: "x", subtitles: [{ ...named, label: " " }] })
      .subtitles[0].label,
    named.name,
  );
  assert.equal(C.normalizeTracks([{ name: named.name }])[0].title, named.name);
});

test("commands have one canonical payload contract", () => {
  const { window } = contract();
  const C = window.LampaPlayerCompat;
  assert.deepEqual(plain(C.normalizeCommand("resume", {})), {
    action: "play",
    payload: {},
  });
  assert.deepEqual(plain(C.normalizeCommand("seek", { time: "4.5" })), {
    action: "seek",
    payload: { position: 4.5 },
  });
  assert.deepEqual(plain(C.normalizeCommand("volume", { volume: 0 })), {
    action: "volume",
    payload: { volume: 0 },
  });
  assert.deepEqual(plain(C.normalizeCommand("fullscreen", { enabled: true })), {
    action: "fullscreen",
    payload: { fullscreen: true },
  });
  assert.deepEqual(plain(C.normalizeCommand("audio_track", { track: 2 })), {
    action: "audio_track",
    payload: { track: 2 },
  });
  assert.deepEqual(
    plain(C.normalizeCommand("subtitle_track", { index: "external:0" })),
    {
      action: "subtitle_track",
      payload: { track: "external:0" },
    },
  );
  assert.deepEqual(plain(C.normalizeCommand("subtitle_track", { id: "off" })), {
    action: "subtitle_track",
    payload: { track: "off" },
  });
  assert.throws(() => C.normalizeCommand("audio_track", {}), {
    code: "ERR_PLAY_TRACK",
  });
  assert.equal(
    C.normalizeCommand("subtitles", { url: "/ru.srt" }).payload.url,
    "/ru.srt",
  );
  assert.throws(() => C.normalizeCommand("next", {}), {
    code: "ERR_PLAYER_COMMAND",
  });
  assert.throws(() => C.normalizeCommand("volume", { volume: 2 }), {
    code: "ERR_PLAYER_COMMAND",
  });
});

test("track lists support arrays and array-like browser track objects", () => {
  const { window } = contract();
  const C = window.LampaPlayerCompat;
  const arrayLike = { 0: { label: "RU", language: "ru" }, length: 1 };
  assert.deepEqual(plain(C.normalizeTracks(arrayLike)), [
    { label: "RU", language: "ru", lang: "ru", index: 0, title: "RU" },
  ]);
  assert.deepEqual(
    plain(C.normalizeTracks({ subtitles: [{ url: "/ru.srt" }] })),
    [{ url: "/ru.srt", index: 0 }],
  );
});

test("capabilities fail closed unless native support is explicitly reported", () => {
  const { window } = contract();
  const C = window.LampaPlayerCompat;
  assert.equal(C.normalizeCapabilities({}).supported, false);
  assert.equal(C.normalizeCapabilities({ available: true }).supported, false);
  assert.equal(
    C.normalizeCapabilities({ available: true, supported: true }).supported,
    true,
  );
  const filtered = C.normalizeCapabilities({
    supported: true,
    commands: ["seek", "next"],
  });
  assert.equal(filtered.commands.length, 1);
  assert.equal(Object.hasOwn(filtered, "web"), false);
});

test("options default to native only and expose no HTML5 fallback hooks", () => {
  const { window } = contract();
  const C = window.LampaPlayerCompat;
  const options = C.readOptions(window);
  assert.equal(options.mode, "native");
  assert.equal(options.readyTimeout, 180000);
  assert.equal(Object.hasOwn(options, "webReadyTimeout"), false);
  assert.equal(C.markWebFallback, undefined);
  assert.equal(C.isWebFallback, undefined);
  assert.throws(() => C.normalizeMode("web"), { code: "ERR_PLAYER_MODE" });
  assert.throws(() => C.normalizeMode(undefined, "web"), {
    code: "ERR_PLAYER_MODE",
  });
});

test("contract loading is idempotent", () => {
  const harness = contract();
  const first = harness.window.LampaPlayerCompat;
  harness.load("contract.js");
  assert.equal(harness.window.LampaPlayerCompat, first);
});
