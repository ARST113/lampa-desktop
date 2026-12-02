const { test } = require("node:test");
const assert = require("node:assert/strict");
const {
  createHarness,
  deferred,
  once,
  plain,
  waitFor,
} = require("./helpers.cjs");

function setup(t, options = {}) {
  const harness = createHarness({ init: false, ...options });
  t.after(() => harness.destroy());
  return harness;
}

function commands(harness, action) {
  return harness.invokes.filter(
    (entry) =>
      entry.command === "native_player_command" &&
      (!action || entry.payload.action === action),
  );
}

test("native IPC wraps each payload in the Tauri request argument", async (t) => {
  const harness = setup(t);
  const player = harness.window.LampaNativePlayer;

  await player.play({ url: "https://example.test/a.mp4", startTime: 7 });
  harness.emitNative({ type: "ready", data: {} });
  await player.command("pause", {});
  await player.status();
  await player.capabilities();
  await player.destroy();

  for (const entry of harness.invokes) {
    assert.deepEqual(Object.keys(entry.tauriPayload), ["request"]);
    assert.equal(entry.payload, entry.tauriPayload.request);
  }
  assert.deepEqual(
    plain(
      harness.invokes.find(
        (entry) => entry.command === "native_player_capabilities",
      ).tauriPayload,
    ),
    { request: null },
  );
  assert.equal(
    harness.invokes.find((entry) => entry.command === "native_player_play")
      .payload.startTime,
    7,
  );
  assert.equal(
    harness.invokes.find((entry) => entry.command === "native_player_status")
      .payload.sessionId,
    "native-2",
  );
});

test("native-only default launches native, normalizes events and reports status", async (t) => {
  const harness = setup(t);
  const player = harness.window.LampaNativePlayer;
  const ready = once(player, "ready");
  const timeupdate = once(player, "timeupdate");
  const durationchange = once(player, "durationchange");

  const started = await player.play({
    url: "https://example.test/movie.mkv",
    title: "Movie",
    startTime: 3,
    headers: { Referer: "https://example.test" },
    subtitles: [{ url: "https://example.test/ru.srt", label: "RU" }],
  });
  assert.equal(started.backend, "native");
  assert.equal(started.state, "starting");
  assert.deepEqual(
    plain(
      harness.invokes.find((entry) => entry.command === "native_player_play")
        .payload,
    ),
    {
      requestId: started.sessionId,
      url: "https://example.test/movie.mkv",
      title: "Movie",
      startTime: 3,
      headers: { Referer: "https://example.test" },
      subtitles: [{ url: "https://example.test/ru.srt", label: "RU" }],
    },
  );

  harness.emitNative({ event: "ready", payload: { state: "ready" } });
  assert.equal((await ready).backend, "native");
  harness.emitNative({
    event: "timeupdate",
    payload: { position_ms: 12500, duration_ms: 60000, paused: false },
  });
  const time = await timeupdate;
  assert.equal(time.currentTime, 12.5);
  assert.equal(time.duration, 60);
  assert.equal((await durationchange).duration, 60);

  harness.setInvokeHandler(async (command) => {
    if (command === "native_player_status") {
      return {
        state: "playing",
        currentTime: 14,
        duration: 60,
        fullscreen: false,
      };
    }
    throw new Error("Unexpected command " + command);
  });
  const status = await player.status();
  assert.equal(status.currentTime, 14);
  assert.equal(status.state, "playing");
  assert.equal(status.sessionId, started.sessionId);
});

test("validated artwork reaches native IPC without changing existing payloads", async (t) => {
  const harness = setup(t);
  const player = harness.window.LampaNativePlayer;
  const thumbnail = "https://images.example.test/poster.jpg?token=abc&sig=def";
  await player.play({
    url: "https://example.test/movie.mkv",
    thumbnail,
  });
  const payload = plain(
    harness.invokes.find((entry) => entry.command === "native_player_play")
      .payload,
  );
  assert.equal(payload.thumbnail, thumbnail);
});

test("Android state becomes timeupdate and converts camelCase playback fields", async (t) => {
  const harness = setup(t);
  const player = harness.window.LampaNativePlayer;
  const updates = [];
  player.on("timeupdate", (detail) => updates.push(detail));
  await player.play({ url: "https://example.test/android.mp4" });

  harness.emitNative({
    event: "state",
    payload: {
      state: "paused",
      backend: "media3",
      playing: false,
      paused: true,
      positionMs: 12500,
      durationMs: 60000,
    },
  });
  harness.emitNative({
    event: "state",
    payload: {
      state: "buffering",
      backend: "media3",
      playing: false,
      paused: true,
      positionMs: 13000,
      durationMs: 60000,
    },
  });
  await harness.flush();

  assert.equal(updates.length, 2);
  assert.equal(updates[0].currentTime, 12.5);
  assert.equal(updates[0].duration, 60);
  assert.equal(updates[0].positionMs, 12500);
  assert.equal(updates[0].paused, true);
  assert.equal(updates[0].state, "paused");
  assert.equal(updates[1].state, "buffering");
  harness.setInvokeHandler(async (command) => {
    if (command === "native_player_status") {
      return {
        state: "buffering",
        paused: true,
        positionMs: 13000,
        durationMs: 60000,
      };
    }
    throw new Error("Unexpected command " + command);
  });
  assert.equal((await player.status()).state, "buffering");
  assert.equal((await player.status()).currentTime, 13);
  assert.equal(
    harness.window.LampaPlayerCompat.EVENTS.includes("state"),
    false,
  );
});

test("implicit ready ignores Android loading, buffering and idle states", async (t) => {
  const harness = setup(t);
  const player = harness.window.LampaNativePlayer;
  const ready = [];
  player.on("ready", (detail) => ready.push(detail));
  await player.play({ url: "https://example.test/android-loading.mp4" });

  ["loading", "buffering", "idle"].forEach((state) => {
    ["state", "timeupdate", "durationchange"].forEach((event) => {
      harness.emitNative({
        event,
        payload: { state, currentTime: 0, duration: 100 },
      });
    });
  });
  await harness.flush();
  assert.equal(ready.length, 0);

  harness.emitNative({
    event: "state",
    payload: { state: "playing", paused: false, currentTime: 1, duration: 100 },
  });
  await harness.flush();
  assert.equal(ready.length, 1);
  assert.equal(ready[0].implicit, true);
  assert.equal(ready[0].state, "playing");
});

test("native tracks, subtitle and fullscreen events keep their payloads", async (t) => {
  const harness = setup(t);
  const player = harness.window.LampaNativePlayer;
  const tracks = once(player, "tracks");
  const subtitle = once(player, "subtitle");
  const fullscreen = once(player, "fullscreen");
  await player.play({ url: "https://example.test/a.mp4" });
  harness.emitNative({ type: "ready", data: {} });

  harness.emitNative({
    type: "tracks",
    payload: {
      tracks: [{ id: 2, label: "RU" }],
      audio: [{ id: 1, language: "en" }],
      subtitles: [{ url: "/ru.srt" }],
    },
  });
  const trackDetail = await tracks;
  assert.equal(trackDetail.tracks[0].trackId, 2);
  assert.equal(trackDetail.audio[0].lang, "en");
  assert.equal(trackDetail.subtitles[0].url, "/ru.srt");

  harness.emitNative({
    event: "subs",
    payload: { subs: [{ url: "/ru.srt", label: "RU" }], enabled: true },
  });
  assert.equal((await subtitle).subtitles[0].label, "RU");
  harness.emitNative({
    type: "fullscreen",
    payload: { fullscreen: true },
  });
  assert.equal((await fullscreen).fullscreen, true);
  harness.setInvokeHandler(async (command) => {
    if (command === "native_player_status") {
      return { state: "playing", fullscreen: true };
    }
    throw new Error("Unexpected command " + command);
  });
  assert.equal((await player.status()).fullscreen, true);
});

test("initial playback options and track commands reach the native backend", async (t) => {
  const harness = setup(t);
  const player = harness.window.LampaNativePlayer;
  const started = await player.play({
    url: "https://example.test/movie.mkv",
    audio_track: 1,
    subtitle_track: "external:0",
    subtitles: [
      {
        url: "/ru.srt",
        label: "RU",
        offset: -1.5,
        default: true,
        mime: "application/x-subrip",
      },
    ],
    volume: 0.4,
    rate: 1.25,
    autoplay: false,
    muted: true,
    fullscreen: true,
    rect: { x: 10, y: 20, width: 640, height: 360 },
    window_label: "main",
  });
  assert.equal(started.fullscreen, true);
  const payload = harness.invokes.find(
    (entry) => entry.command === "native_player_play",
  ).payload;
  assert.equal(payload.audio_track, 1);
  assert.equal(payload.subtitle_track, "external:0");
  assert.equal(payload.volume, 0.4);
  assert.equal(payload.rate, 1.25);
  assert.equal(payload.autoplay, false);
  assert.equal(payload.muted, true);
  assert.equal(payload.fullscreen, true);
  assert.equal(payload.window_label, "main");
  assert.deepEqual(plain(payload.rect), {
    x: 10,
    y: 20,
    width: 640,
    height: 360,
  });
  assert.deepEqual(plain(payload.subtitles), [
    {
      url: "/ru.srt",
      label: "RU",
      offset: -1.5,
      default: true,
      mime: "application/x-subrip",
    },
  ]);

  harness.emitNative({ type: "ready", data: { state: "paused" } });
  await player.command("audio_track", { track: 2 });
  await player.command("subtitle_track", { track: "off" });
  assert.deepEqual(plain(commands(harness, "audio_track")[0].payload), {
    action: "audio_track",
    payload: { track: 2 },
    sessionId: started.nativeId,
  });
  assert.deepEqual(plain(commands(harness, "subtitle_track")[0].payload), {
    action: "subtitle_track",
    payload: { track: "off" },
    sessionId: started.nativeId,
  });
});

test("on/off, unsubscribe and document CustomEvents share one detail contract", async (t) => {
  const harness = setup(t);
  const player = harness.window.LampaNativePlayer;
  const seen = [];
  const callback = (detail) => seen.push(detail);
  const unsubscribe = player.on("ready", callback);
  const domEvents = [];
  const onDom = (event) => domEvents.push(event.detail);
  harness.document.addEventListener("lampa-native-player:ready", onDom);

  await player.play({ url: "https://example.test/a.mp4" });
  harness.emitNative({ type: "ready", data: { state: "ready" } });
  await harness.flush();
  assert.equal(seen.length, 1);
  assert.equal(domEvents.length, 1);
  assert.equal(domEvents[0].sessionId, seen[0].sessionId);

  assert.equal(player.off("ready", callback), true);
  assert.equal(player.off("ready", callback), false);
  harness.emitNative({ type: "ready", data: {} });
  await harness.flush();
  assert.equal(seen.length, 1);

  const off = player.on("fullscreen", () => {});
  off();
  off();
  harness.document.removeEventListener("lampa-native-player:ready", onDom);
  unsubscribe();
});

test("identical concurrent and active play calls do not start duplicate sessions", async (t) => {
  const harness = setup(t);
  const player = harness.window.LampaNativePlayer;
  const first = player.play({
    url: "https://example.test/a.mp4",
    startTime: 10,
  });
  const second = player.play({
    url: "https://example.test/a.mp4",
    startTime: 10,
  });
  assert.equal(first, second);
  const started = await first;
  harness.emitNative({ type: "ready", data: {} });
  const repeated = await player.play({
    url: "https://example.test/a.mp4",
    startTime: 10,
  });
  assert.equal(repeated.sessionId, started.sessionId);
  assert.equal(
    harness.invokes.filter((entry) => entry.command === "native_player_play")
      .length,
    1,
  );
});

test("changed play tracks or window geometry start a new native session", async (t) => {
  const harness = setup(t);
  const player = harness.window.LampaNativePlayer;
  const first = await player.play({
    url: "https://example.test/a.mp4",
    audio_track: 1,
    rect: { x: 0, y: 0, width: 640, height: 360 },
  });
  harness.emitNative({ type: "ready", data: { state: "playing" } });

  const second = await player.play({
    url: "https://example.test/a.mp4",
    audio_track: 2,
    rect: { x: 0, y: 0, width: 800, height: 450 },
  });
  assert.notEqual(second.sessionId, first.sessionId);
  assert.equal(
    harness.invokes.filter((entry) => entry.command === "native_player_play")
      .length,
    2,
  );
  const payload = harness.invokes.filter(
    (entry) => entry.command === "native_player_play",
  )[1].payload;
  assert.equal(payload.audio_track, 2);
  assert.deepEqual(plain(payload.rect), {
    x: 0,
    y: 0,
    width: 800,
    height: 450,
  });
});

test("play after ended starts a fresh native session", async (t) => {
  const harness = setup(t);
  const player = harness.window.LampaNativePlayer;
  const first = await player.play({ url: "https://example.test/a.mp4" });
  harness.emitNative({ type: "ready", data: { state: "playing" } });
  harness.emitNative({
    type: "ended",
    payload: { currentTime: 100, duration: 100 },
  });
  await harness.flush();

  assert.equal((await player.status()).state, "ended");
  await assert.rejects(player.command("play", {}), { code: "ERR_NO_SESSION" });

  const replayReady = once(player, "ready");
  const second = await player.play({ url: "https://example.test/a.mp4" });
  assert.notEqual(second.sessionId, first.sessionId);
  assert.equal(second.state, "starting");
  assert.equal(
    harness.invokes.filter((entry) => entry.command === "native_player_play")
      .length,
    2,
  );

  harness.emitNative({
    type: "ready",
    payload: { sessionId: second.nativeId, state: "playing" },
  });
  assert.equal((await replayReady).sessionId, second.sessionId);
  assert.equal(harness.html5Creations, 0);
});

test("Android ended state emits ended once in either event order and allows replay", async (t) => {
  const harness = setup(t);
  const player = harness.window.LampaNativePlayer;
  const ended = [];
  player.on("ended", (detail) => ended.push(detail));
  const first = await player.play({
    url: "https://example.test/android-end.mp4",
  });
  harness.emitNative({ type: "ready", data: { state: "playing" } });

  harness.emitNative({
    event: "state",
    payload: {
      state: "ended",
      paused: true,
      positionMs: 100000,
      durationMs: 100000,
    },
  });
  harness.emitNative({ event: "ended", payload: { duration: 100 } });
  harness.emitNative({ event: "ended", payload: { duration: 100 } });
  await harness.flush();

  const firstEnded = ended.filter(
    (detail) => detail.sessionId === first.sessionId,
  );
  assert.equal(firstEnded.length, 1);
  assert.equal(firstEnded[0].state, "ended");
  assert.equal(firstEnded[0].currentTime, 100);
  assert.equal((await player.status()).state, "ended");
  await assert.rejects(player.command("play", {}), { code: "ERR_NO_SESSION" });

  const replayReady = once(player, "ready");
  const second = await player.play({
    url: "https://example.test/android-end.mp4",
  });
  assert.notEqual(second.sessionId, first.sessionId);
  assert.equal(second.state, "starting");
  assert.equal(
    harness.invokes.filter((entry) => entry.command === "native_player_play")
      .length,
    2,
  );
  harness.emitNative({
    type: "ready",
    payload: { sessionId: second.nativeId, state: "playing" },
  });
  assert.equal((await replayReady).sessionId, second.sessionId);

  harness.emitNative({
    event: "ended",
    payload: { sessionId: second.nativeId, duration: 100 },
  });
  harness.emitNative({
    event: "state",
    payload: {
      sessionId: second.nativeId,
      state: "ended",
      paused: true,
      positionMs: 100000,
      durationMs: 100000,
    },
  });
  harness.emitNative({
    event: "ended",
    payload: { sessionId: second.nativeId, duration: 100 },
  });
  await harness.flush();

  const secondEnded = ended.filter(
    (detail) => detail.sessionId === second.sessionId,
  );
  assert.equal(secondEnded.length, 1);
  assert.equal(ended.length, 2);
});

test("stop before play resolves cancels the launch without guessing a native id", async (t) => {
  const harness = setup(t);
  const player = harness.window.LampaNativePlayer;
  const playGate = deferred();
  let playCalls = 0;
  let stoppedNativeId;
  harness.setInvokeHandler(async (command, payload) => {
    if (command === "native_player_capabilities") {
      return { available: true, supported: true };
    }
    if (command === "native_player_play") {
      playCalls++;
      return playCalls === 1
        ? playGate.promise
        : { sessionId: "native-replay", state: "loading" };
    }
    if (command === "native_player_command" && payload.action === "stop") {
      stoppedNativeId = payload.sessionId;
      return { sessionId: "android-next", state: "released", playing: false };
    }
    if (command === "native_player_status") return { state: "playing" };
    throw new Error("Unexpected command " + command);
  });

  const launching = player.play({ url: "https://example.test/pending.mp4" });
  const launchRejection = assert.rejects(launching, {
    code: "ERR_STALE_SESSION",
  });
  await waitFor(() =>
    harness.invokes.some((entry) => entry.command === "native_player_play"),
  );
  const stopping = player.command("stop", {});
  await waitFor(() => commands(harness, "stop").length === 1);
  assert.equal(stoppedNativeId, undefined);
  assert.equal((await stopping).stopped, true);
  assert.equal(commands(harness, "stop")[0].payload.sessionId, undefined);
  const launch = harness.invokes.find(
    (entry) => entry.command === "native_player_play",
  );
  assert.ok(launch.payload.requestId);
  assert.equal(
    commands(harness, "stop")[0].payload.requestId,
    launch.payload.requestId,
  );
  assert.equal((await player.status()).state, "idle");

  playGate.resolve({ sessionId: "native-pending", state: "loading" });
  await launchRejection;
  assert.equal(stoppedNativeId, undefined);

  await harness.flush();
  const replay = await player.play({ url: "https://example.test/pending.mp4" });
  assert.equal(replay.nativeId, "native-replay");
  assert.equal(playCalls, 2);
  assert.equal(harness.html5Creations, 0);
});

test("status can observe an in-flight native launch without waiting for play", async (t) => {
  const harness = setup(t);
  const player = harness.window.LampaNativePlayer;
  const playGate = deferred();
  harness.setInvokeHandler(async (command) => {
    if (command === "native_player_capabilities") {
      return { available: true, supported: true };
    }
    if (command === "native_player_play") return playGate.promise;
    if (command === "native_player_status") {
      return { sessionId: "native-loading", state: "loading" };
    }
    throw new Error("Unexpected command " + command);
  });

  const launching = player.play({
    url: "https://example.test/pending-status.mp4",
  });
  await waitFor(() =>
    harness.invokes.some((entry) => entry.command === "native_player_play"),
  );
  const duringLaunch = await player.status();
  assert.equal(duringLaunch.state, "loading");
  assert.equal(duringLaunch.nativeId, "native-loading");
  assert.equal(
    harness.invokes.find((entry) => entry.command === "native_player_status")
      .payload.sessionId,
    undefined,
  );

  playGate.resolve({ sessionId: "native-loading", state: "loading" });
  await launching;
});

test("native released invalidates a Back session and allows the same URL replay", async (t) => {
  const harness = setup(t);
  const player = harness.window.LampaNativePlayer;
  let playCalls = 0;
  const stopped = [];
  harness.setInvokeHandler(async (command) => {
    if (command === "native_player_capabilities") {
      return { available: true, supported: true };
    }
    if (command === "native_player_play") {
      playCalls++;
      return { sessionId: "native-" + playCalls, state: "loading" };
    }
    if (command === "native_player_status") return { state: "playing" };
    if (command === "native_player_command") return { state: "released" };
    throw new Error("Unexpected command " + command);
  });

  const first = await player.play(
    { url: "https://example.test/back.mp4" },
    { onStop: (detail) => stopped.push(detail) },
  );
  harness.emitNative({ type: "ready", payload: { state: "playing" } });
  harness.emitNative({
    type: "timeupdate",
    payload: { sessionId: first.nativeId, paused: false, position_ms: 5000 },
  });
  harness.emitNative({
    type: "released",
    payload: { sessionId: first.nativeId, backend: "none" },
  });
  await harness.flush();
  assert.equal(stopped.length, 1);
  assert.equal(stopped[0].sessionId, first.sessionId);
  assert.equal((await player.status()).backend, "none");

  const second = await player.play({ url: "https://example.test/back.mp4" });
  assert.notEqual(second.sessionId, first.sessionId);
  assert.equal(second.nativeId, "native-2");
  assert.equal(playCalls, 2);

  harness.emitNative({
    type: "released",
    payload: { sessionId: first.nativeId, backend: "none" },
  });
  await harness.flush();
  assert.equal(stopped.length, 1);
  assert.equal((await player.status()).sessionId, second.sessionId);
});

test("native subtitle and tracks events before play resolves are replayed once", async (t) => {
  const harness = setup(t);
  const player = harness.window.LampaNativePlayer;
  const playGate = deferred();
  const subtitles = [];
  const tracks = [];
  player.on("subtitle", (detail) => subtitles.push(detail));
  player.on("tracks", (detail) => tracks.push(detail));
  harness.setInvokeHandler(async (command) => {
    if (command === "native_player_capabilities") {
      return { available: true, supported: true };
    }
    if (command === "native_player_play") return playGate.promise;
    throw new Error("Unexpected command " + command);
  });

  const launching = player.play({
    url: "https://example.test/early.mp4",
    subtitles: [{ url: "https://example.test/ru.srt", label: "RU" }],
  });
  await waitFor(() => harness.tauriListenerCount === 1);
  await waitFor(() =>
    harness.invokes.some((entry) => entry.command === "native_player_play"),
  );
  harness.emitNative({
    type: "subtitle",
    payload: {
      sessionId: "native-stale",
      subtitles: [{ url: "/stale.srt" }],
    },
  });
  harness.emitNative({
    type: "subtitle",
    payload: {
      sessionId: "native-early",
      subtitles: [{ url: "/ru.srt", label: "RU" }],
      enabled: true,
    },
  });
  harness.emitNative({
    type: "tracks",
    payload: {
      sessionId: "native-early",
      tracks: [{ id: "audio-en", label: "English" }],
      subtitles: [{ id: "text-ru", label: "RU" }],
    },
  });
  await harness.flush();
  assert.equal(subtitles.length, 0);
  assert.equal(tracks.length, 0);

  playGate.resolve({ sessionId: "native-early", state: "loading" });
  const started = await launching;
  await harness.flush();
  assert.equal(started.nativeId, "native-early");
  assert.equal(subtitles.length, 1);
  assert.equal(subtitles[0].subtitles[0].label, "RU");
  assert.equal(tracks.length, 1);
  assert.equal(tracks[0].tracks[0].trackId, "audio-en");
  assert.equal(tracks[0].subtitles[0].trackId, "text-ru");
});

test("pause and resume wait for an in-flight play instead of losing the command", async (t) => {
  const harness = setup(t);
  const player = harness.window.LampaNativePlayer;
  const playGate = deferred();
  harness.setInvokeHandler(async (command, payload) => {
    if (command === "native_player_capabilities") {
      return { available: true, supported: true };
    }
    if (command === "native_player_play") return playGate.promise;
    if (command === "native_player_command") {
      return {
        sessionId: "native-loading",
        state: "loading",
        playing: payload.action === "play",
      };
    }
    throw new Error("Unexpected command " + command);
  });

  const launching = player.play({ url: "https://example.test/loading.mp4" });
  await waitFor(() =>
    harness.invokes.some((entry) => entry.command === "native_player_play"),
  );
  const pauseOutcome = player.command("pause", {}).then(
    (value) => ({ value }),
    (error) => ({ error }),
  );
  playGate.resolve({ sessionId: "native-loading", state: "loading" });
  await launching;
  const paused = await pauseOutcome;
  assert.equal(paused.error, undefined);
  assert.equal(paused.value.action, "pause");
  assert.equal(
    commands(harness, "pause")[0].payload.sessionId,
    "native-loading",
  );

  const resumed = await player.command("play", {});
  assert.equal(resumed.action, "play");
  assert.equal(
    commands(harness, "play")[0].payload.sessionId,
    "native-loading",
  );
  assert.equal(harness.html5Creations, 0);
});

test("a failed native stop is not reported as successful", async (t) => {
  const harness = setup(t);
  const player = harness.window.LampaNativePlayer;
  await player.play({ url: "https://example.test/stop-error.mp4" });
  harness.setInvokeHandler(async (command, payload) => {
    if (command === "native_player_command" && payload.action === "stop") {
      throw new Error("Native player is still loading");
    }
    throw new Error("Unexpected command " + command);
  });

  await assert.rejects(player.command("stop", {}), {
    message: "Native player is still loading",
  });
  assert.equal(commands(harness, "stop").length, 1);
  assert.equal((await player.status()).state, "idle");
});

test("destroy stops an in-flight launch immediately without guessing a native id", async (t) => {
  const harness = setup(t);
  const player = harness.window.LampaNativePlayer;
  const playGate = deferred();
  let stoppedNativeId;
  harness.setInvokeHandler(async (command, payload) => {
    if (command === "native_player_capabilities") {
      return { available: true, supported: true };
    }
    if (command === "native_player_play") return playGate.promise;
    if (command === "native_player_command" && payload.action === "stop") {
      stoppedNativeId = payload.sessionId;
      return { sessionId: "android-next", state: "released" };
    }
    throw new Error("Unexpected command " + command);
  });

  const launching = player.play({ url: "https://example.test/destroying.mp4" });
  const launchRejection = assert.rejects(launching, {
    code: "ERR_STALE_SESSION",
  });
  await waitFor(() =>
    harness.invokes.some((entry) => entry.command === "native_player_play"),
  );
  const destroying = player.destroy();
  await waitFor(() => commands(harness, "stop").length === 1);
  assert.equal(stoppedNativeId, undefined);
  assert.equal((await destroying).destroyed, true);
  assert.equal(commands(harness, "stop")[0].payload.sessionId, undefined);
  const launch = harness.invokes.find(
    (entry) => entry.command === "native_player_play",
  );
  assert.ok(launch.payload.requestId);
  assert.equal(
    commands(harness, "stop")[0].payload.requestId,
    launch.payload.requestId,
  );

  playGate.resolve({ sessionId: "native-destroying", state: "loading" });
  await launchRejection;
  assert.equal(stoppedNativeId, undefined);
});

test("native commands are serialized and stale commands cannot affect a new session", async (t) => {
  const harness = setup(t);
  const player = harness.window.LampaNativePlayer;
  const pauseGate = deferred();
  harness.setInvokeHandler(async (command, payload) => {
    if (command === "native_player_capabilities") {
      return { available: true, supported: true };
    }
    if (command === "native_player_play") return { sessionId: "native-1" };
    if (command === "native_player_command" && payload.action === "pause") {
      return pauseGate.promise;
    }
    if (command === "native_player_command") return { state: "playing" };
    throw new Error("Unexpected command " + command);
  });

  await player.play({ url: "https://example.test/a.mp4" });
  harness.emitNative({ type: "ready", data: {} });
  const paused = player.command("pause", {});
  const seeked = player.command("seek", { position: 20 });
  await harness.flush();
  assert.equal(commands(harness).length, 1);
  assert.equal(harness.maxActiveInvokes, 1);
  pauseGate.resolve({ state: "paused" });
  await paused;
  await seeked;
  assert.deepEqual(
    Array.from(commands(harness), (entry) => entry.payload.action),
    ["pause", "seek"],
  );
  assert.equal(commands(harness, "seek")[0].payload.payload.position, 20);

  const nextStarted = await player.play({ url: "https://example.test/b.mp4" });
  assert.equal(nextStarted.sessionId, (await player.status()).sessionId);
  assert.equal(commands(harness, "stop").length, 1);
});

test("a command queued before a new session is rejected as stale", async (t) => {
  const harness = setup(t);
  const player = harness.window.LampaNativePlayer;
  const pauseGate = deferred();
  harness.setInvokeHandler(async (command, payload) => {
    if (command === "native_player_capabilities") {
      return { available: true, supported: true };
    }
    if (command === "native_player_play") {
      return {
        sessionId: payload.url.endsWith("/a.mp4") ? "native-a" : "native-b",
      };
    }
    if (command === "native_player_command" && payload.action === "pause") {
      return pauseGate.promise;
    }
    if (command === "native_player_command") return { state: "playing" };
    throw new Error("Unexpected command " + command);
  });

  await player.play({ url: "https://example.test/a.mp4" });
  harness.emitNative({ type: "ready", data: {} });
  const paused = player.command("pause", {});
  const stale = player.command("seek", { position: 20 });
  const staleRejection = assert.rejects(stale, { code: "ERR_STALE_COMMAND" });
  const next = player.play({ url: "https://example.test/b.mp4" });
  await harness.flush();
  assert.deepEqual(
    Array.from(commands(harness), (entry) => entry.payload.action).sort(),
    ["pause", "stop"],
  );

  pauseGate.resolve({ state: "paused" });
  await paused;
  await staleRejection;
  const started = await next;
  assert.equal(started.nativeId, "native-b");
  assert.equal((await player.status()).sessionId, started.sessionId);
  assert.equal(commands(harness, "seek").length, 0);
  assert.equal(commands(harness, "stop")[0].payload.sessionId, "native-a");
});

test("a timed out native command releases the command queue", async (t) => {
  const harness = setup(t, {
    nativePlayerOptions: { invokeTimeout: 50, commandTimeout: 30 },
  });
  const player = harness.window.LampaNativePlayer;
  harness.setInvokeHandler(async (command, payload) => {
    if (command === "native_player_capabilities") {
      return { available: true, supported: true };
    }
    if (command === "native_player_play") return { sessionId: "native-1" };
    if (command === "native_player_command" && payload.action === "pause") {
      return new Promise(() => {});
    }
    if (command === "native_player_command") return { state: "playing" };
    throw new Error("Unexpected command " + command);
  });
  await player.play({ url: "https://example.test/a.mp4" });
  harness.emitNative({ type: "ready", data: {} });
  const paused = player.command("pause", {});
  const seeked = player.command("seek", { position: 5 });
  await assert.rejects(paused, { code: "ERR_NATIVE_COMMAND_TIMEOUT" });
  await seeked;
  assert.equal(commands(harness, "seek").length, 1);
});

test("unsupported native capability fails closed without HTML5 playback", async (t) => {
  const harness = setup(t);
  harness.setInvokeHandler(async (command) => {
    if (command === "native_player_capabilities") {
      return { available: true, supported: false, reason: "No decoder" };
    }
    throw new Error("Native playback must not be invoked");
  });
  const player = harness.window.LampaNativePlayer;
  const failure = once(player, "error");
  await assert.rejects(
    player.play({
      url: "https://example.test/a.mp4",
      title: "A",
      startTime: 17,
      subtitles: [{ url: "/ru.srt", label: "RU" }],
    }),
    { code: "ERR_NATIVE_UNSUPPORTED" },
  );
  assert.equal((await failure).recovered, false);
  assert.equal(
    harness.invokes.some((entry) => entry.command === "native_player_play"),
    false,
  );
  assert.equal(harness.originalPlayCalls.length, 0);
  assert.equal(harness.html5Creations, 0);
  assert.equal(harness.lampa.Player.opened(), false);
  const status = await player.status();
  assert.equal(status.backend, "none");
  assert.equal(status.state, "error");
  assert.equal(Object.hasOwn(status, "fallbackReason"), false);
});

test("native play invocation errors are final and never start HTML5", async (t) => {
  const harness = setup(t);
  harness.setInvokeHandler(async (command) => {
    if (command === "native_player_capabilities") {
      return { available: true, supported: true };
    }
    if (command === "native_player_play") throw new Error("Source error");
    throw new Error("Unexpected command " + command);
  });
  const player = harness.window.LampaNativePlayer;
  const failure = once(player, "error");
  await assert.rejects(player.play({ url: "https://example.test/a.mp4" }), {
    message: "Source error",
  });
  assert.equal((await failure).recovered, false);
  assert.equal((await player.status()).state, "error");
  assert.equal(harness.originalPlayCalls.length, 0);
  assert.equal(harness.html5Creations, 0);
  assert.equal(
    harness.invokes.filter((entry) => entry.command === "native_player_play")
      .length,
    1,
  );
});

test("web and auto modes are rejected while native mode remains supported", async (t) => {
  const harness = setup(t);
  const player = harness.window.LampaNativePlayer;
  assert.throws(() => player.setMode("web"), { code: "ERR_PLAYER_MODE" });
  assert.throws(() => player.setMode("auto"), { code: "ERR_PLAYER_MODE" });
  assert.throws(() => player.configure({ mode: "web" }), {
    code: "ERR_PLAYER_MODE",
  });
  await assert.rejects(
    player.play({ url: "https://example.test/a.mp4", mode: "web" }),
    {
      code: "ERR_PLAYER_MODE",
    },
  );
  assert.equal(player.setMode("native"), "native");
  assert.equal(harness.invokes.length, 0);
  assert.equal(harness.html5Creations, 0);
});

test("native playback errors are final and never recurse into Lampa.Player.play", async (t) => {
  const harness = setup(t);
  const player = harness.window.LampaNativePlayer;
  await player.play({ url: "https://example.test/a.mp4", startTime: 4 });
  harness.emitNative({
    type: "timeupdate",
    payload: { currentTime: 31, duration: 100, paused: false },
  });
  const failure = once(player, "error");
  harness.emitNative({
    type: "error",
    payload: { code: "ERR_DECODER", message: "Decoder failed" },
  });
  const error = await failure;
  assert.equal(error.code, "ERR_DECODER");
  assert.equal(error.recovered, false);
  assert.equal(error.fallback, undefined);
  assert.equal(commands(harness, "stop").length, 1);

  harness.emitNative({ type: "error", payload: { error: "Late error" } });
  harness.emitNative({ type: "ready", payload: {} });
  harness.emitNative({ type: "ended", payload: { duration: 100 } });
  await harness.flush();
  assert.equal(
    harness.invokes.filter((entry) => entry.command === "native_player_play")
      .length,
    1,
  );
  assert.equal(harness.originalPlayCalls.length, 0);
  assert.equal(harness.html5Creations, 0);
  const status = await player.status();
  assert.equal(status.backend, "native");
  assert.equal(status.state, "error");
  assert.equal(status.currentTime, 31);
});

test("native play command errors are final without HTML5 recursion", async (t) => {
  const harness = setup(t);
  harness.setInvokeHandler(async (command) => {
    if (command === "native_player_capabilities") {
      return { available: true, supported: true };
    }
    if (command === "native_player_play")
      return { sessionId: "native-command" };
    if (command === "native_player_command")
      throw new Error("Native resume failed");
    throw new Error("Unexpected command " + command);
  });
  const player = harness.window.LampaNativePlayer;
  await player.play({ url: "https://example.test/a.mp4" });
  harness.emitNative({ type: "ready", payload: {} });
  const failure = once(player, "error");
  await assert.rejects(player.command("play", {}), {
    message: "Native resume failed",
  });
  const detail = await failure;
  assert.equal(detail.command, "play");
  assert.equal(detail.fatal, true);
  assert.equal(detail.recovered, false);
  assert.equal((await player.status()).state, "error");
  assert.equal(harness.originalPlayCalls.length, 0);
  assert.equal(harness.html5Creations, 0);
});

test("native ready timeout is a final error without HTML5 fallback", async (t) => {
  const harness = setup(t, { nativePlayerOptions: { readyTimeout: 25 } });
  const player = harness.window.LampaNativePlayer;
  const failure = once(player, "error");
  await player.play({ url: "https://example.test/a.mp4" });
  assert.equal((await failure).code, "ERR_NATIVE_READY_TIMEOUT");
  assert.equal(commands(harness, "stop").length, 1);
  assert.equal((await player.status()).state, "error");
  assert.equal(harness.originalPlayCalls.length, 0);
  assert.equal(harness.html5Creations, 0);
  assert.equal(harness.lampa.Player.opened(), false);
});

test("an error state update before the fatal event still reports the error and releases the native player", async (t) => {
  const harness = setup(t);
  const player = harness.window.LampaNativePlayer;
  await player.play({ url: "https://example.test/stream.mkv" });
  const failure = once(player, "error");
  harness.emitNative({ type: "timeupdate", payload: { state: "error", paused: true, currentTime: 0 } });
  harness.emitNative({ type: "error", payload: { code: "ERR_MPV_END_FILE", message: "HTTP error", fatal: true } });
  assert.equal((await failure).code, "ERR_MPV_END_FILE");
  harness.emitNative({ type: "error", payload: { code: "ERR_MPV_END_FILE", message: "duplicate", fatal: true } });
  await harness.flush();
  assert.equal(commands(harness, "stop").length, 1);
  assert.equal((await player.status()).state, "error");
});

test("all playback commands stay on the native backend", async (t) => {
  const harness = setup(t);
  const player = harness.window.LampaNativePlayer;
  harness.setInvokeHandler(async (command, payload) => {
    if (command === "native_player_capabilities") {
      return { available: true, supported: true };
    }
    if (command === "native_player_play") return { sessionId: "native-all" };
    if (command === "native_player_command") {
      const action = payload.action;
      const values = payload.payload;
      return {
        state: action === "pause" ? "paused" : "playing",
        currentTime: values.position,
      };
    }
    if (command === "native_player_status") {
      return { state: "playing", currentTime: 12, fullscreen: true };
    }
    throw new Error("Unexpected command " + command);
  });
  await player.play({ url: "https://example.test/a.mp4" });
  harness.emitNative({ type: "ready", payload: {} });

  await player.command("play", {});
  await player.command("pause", {});
  await player.command("seek", { position: 12 });
  await player.command("volume", { volume: 0.4 });
  await player.command("speed", { speed: 1.5 });
  const fullscreen = once(player, "fullscreen");
  await player.command("fullscreen", { fullscreen: true });
  assert.equal((await fullscreen).fullscreen, true);
  const subtitle = once(player, "subtitle");
  await player.command("subtitle", { url: "/ru.srt", label: "RU" });
  assert.equal((await subtitle).url, "/ru.srt");
  const status = await player.status();
  assert.equal(status.currentTime, 12);
  assert.equal(status.fullscreen, true);
  await player.command("stop", {});

  assert.deepEqual(
    Array.from(commands(harness), (entry) => entry.payload.action),
    [
      "play",
      "pause",
      "seek",
      "volume",
      "speed",
      "fullscreen",
      "subtitle",
      "stop",
    ],
  );
  assert.equal(commands(harness, "seek")[0].payload.payload.position, 12);
  assert.equal(commands(harness, "volume")[0].payload.payload.volume, 0.4);
  assert.equal(commands(harness, "speed")[0].payload.payload.speed, 1.5);
  assert.equal(
    commands(harness, "fullscreen")[0].payload.payload.fullscreen,
    true,
  );
  assert.equal(commands(harness, "subtitle")[0].payload.payload.url, "/ru.srt");
  assert.equal(harness.originalPlayCalls.length, 0);
  assert.equal(harness.html5Creations, 0);
});

test("missing Tauri fails closed and status timeouts degrade safely", async (t) => {
  const harness = setup(t, { tauri: false });
  const player = harness.window.LampaNativePlayer;
  const capabilities = await player.capabilities();
  assert.equal(capabilities.available, false);
  assert.equal(Object.hasOwn(capabilities, "web"), false);
  await assert.rejects(player.play({ url: "https://example.test/a.mp4" }), {
    code: "ERR_NATIVE_UNAVAILABLE",
  });
  assert.equal((await player.status()).backend, "none");
  assert.equal((await player.status()).state, "error");
  assert.equal(harness.originalPlayCalls.length, 0);
  assert.equal(harness.html5Creations, 0);

  const nativeHarness = setup(t, {
    nativePlayerOptions: { statusTimeout: 20 },
  });
  const nativePlayer = nativeHarness.window.LampaNativePlayer;
  await nativePlayer.play({ url: "https://example.test/b.mp4" });
  nativeHarness.emitNative({ type: "ready", data: {} });
  nativeHarness.setInvokeHandler(async (command) => {
    if (command === "native_player_status") return new Promise(() => {});
    throw new Error("Unexpected command " + command);
  });
  const stale = await nativePlayer.status();
  assert.equal(stale.stale, true);
  assert.match(stale.statusError, /timed out/);
});

test("native events from another session are ignored and destroy unsubscribes Tauri", async (t) => {
  const harness = setup(t);
  const player = harness.window.LampaNativePlayer;
  let readyCount = 0;
  player.on("ready", () => readyCount++);
  const started = await player.play({ url: "https://example.test/a.mp4" });
  await waitFor(() => harness.tauriListenerCount === 1);
  harness.emitNative({
    event: "ready",
    sessionId: "another-session",
    payload: {},
  });
  await harness.flush();
  assert.equal(readyCount, 0);
  harness.emitNative({
    event: "ready",
    sessionId: started.nativeId,
    payload: {},
  });
  await harness.flush();
  assert.equal(readyCount, 1);
  await harness.destroy();
  assert.equal(harness.tauriListenerCount, 0);
  await assert.rejects(player.status(), { code: "ERR_PLAYER_DISPOSED" });
});

test("invalid requests, modes, events and commands reject without side effects", async (t) => {
  const harness = setup(t);
  const player = harness.window.LampaNativePlayer;
  await assert.rejects(player.play({}), { code: "ERR_PLAY_URL" });
  await assert.rejects(player.command("seek", { position: -1 }), {
    code: "ERR_PLAYER_COMMAND",
  });
  await assert.rejects(player.command("pause", {}), { code: "ERR_NO_SESSION" });
  assert.throws(() => player.setMode("external"), { code: "ERR_PLAYER_MODE" });
  assert.throws(() => player.setMode("web"), { code: "ERR_PLAYER_MODE" });
  await assert.rejects(
    player.play({ url: "https://example.test/a.mp4", mode: "auto" }),
    {
      code: "ERR_PLAYER_MODE",
    },
  );
  assert.throws(() => player.on("play", () => {}), {
    code: "ERR_PLAYER_EVENT",
  });
  assert.equal(harness.invokes.length, 0);
  assert.equal(harness.lampa.Player.opened(), false);
});

test("unsupported configured player modes reject instead of selecting a backend", () => {
  const harness = createHarness({
    load: false,
    nativePlayerOptions: { mode: "web" },
  });
  assert.throws(() => harness.load("contract.js", "native-player.js"), {
    code: "ERR_PLAYER_MODE",
  });
  assert.equal(harness.window.LampaNativePlayer, undefined);
  assert.equal(harness.html5Creations, 0);
});
