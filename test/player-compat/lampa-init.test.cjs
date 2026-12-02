const { test } = require("node:test");
const assert = require("node:assert/strict");
const { createHarness, onceDom, plain, waitFor } = require("./helpers.cjs");

function setup(t, options = {}) {
  const harness = createHarness(options);
  t.after(() => harness.destroy());
  return harness;
}

function loadAll(harness) {
  harness.load("contract.js", "native-player.js", "lampa-init.js");
}

function nativePlays(harness) {
  return harness.invokes.filter(
    (entry) => entry.command === "native_player_play",
  );
}

test("defaults fill only missing keys and preserve profiles and player choice", (t) => {
  const harness = setup(t, {
    load: false,
    storage: {
      platform: "electron",
      device_name: "Saved TV",
      player_torrent: "other",
      profile: "family",
      "profile.family.position": "42",
    },
  });
  harness.window.app_init_defaults = {
    platform: "electron",
    device_name: "Saved TV",
    player_torrent: "other",
    poster: "keep-poster",
  };
  const before = harness.storage.snapshot();
  harness.load("contract.js", "lampa-init.js");

  assert.deepEqual(harness.storage.snapshot(), before);
  assert.deepEqual(plain(harness.window.LampaCompatInitializer.defaults()), {
    platform: "electron",
    device_name: "Saved TV",
    player_torrent: "other",
    poster: "keep-poster",
  });
  assert.equal(harness.window.electronAPI.toggleFullscreenCalls, 0);
});

test("missing defaults use tauri, configured device and normalize innner", (t) => {
  const harness = setup(t, {
    load: false,
    storage: { profile: "personal", "profile.personal.theme": "dark" },
    compatOptions: {
      playerTorrent: "innner",
      deviceName: "Living Room TV",
    },
  });
  harness.load("contract.js", "lampa-init.js");

  assert.deepEqual(plain(harness.window.app_init_defaults), {
    platform: "tauri",
    device_name: "Living Room TV",
    player_torrent: "inner",
  });
  assert.deepEqual(harness.storage.snapshot(), {
    profile: "personal",
    "profile.personal.theme": "dark",
    platform: "tauri",
    device_name: "Living Room TV",
    player_torrent: "inner",
  });
});

test("storage failures do not prevent in-memory defaults", (t) => {
  const harness = setup(t, { load: false });
  harness.window.localStorage = {
    getItem() {
      throw new Error("Storage disabled");
    },
    setItem() {
      throw new Error("Storage full");
    },
  };
  assert.doesNotThrow(() => harness.load("contract.js", "lampa-init.js"));
  assert.equal(harness.window.app_init_defaults.platform, "tauri");
  assert.equal(harness.window.app_init_defaults.player_torrent, "inner");
  assert.equal(harness.window.app_init_defaults.device_name, "Win32");
});

test("initializer waits for Lampa without replacing window.Lampa", async (t) => {
  const harness = setup(t, {
    lampa: false,
    load: false,
    compatOptions: { pollInterval: 5, initTimeout: 500 },
  });
  const descriptor = Object.getOwnPropertyDescriptor(harness.window, "Lampa");
  assert.equal(descriptor, undefined);
  loadAll(harness);
  assert.equal(harness.window.Lampa, undefined);
  assert.equal(harness.playerListener.count("create"), 0);

  const ready = onceDom(harness.document, "lampa-compat-ready");
  const lampa = harness.setLampa();
  await ready;
  assert.equal(harness.window.Lampa, lampa);
  assert.equal(harness.playerListener.count("create"), 1);
});

test("installation retries when Lampa appears before native-player.js", async (t) => {
  const harness = setup(t, {
    load: false,
    compatOptions: { pollInterval: 5, initTimeout: 500 },
  });
  harness.load("contract.js", "lampa-init.js");
  assert.equal(harness.playerListener.count("create"), 1);
  assert.equal(harness.errors.length, 1);

  const ready = onceDom(harness.document, "lampa-compat-ready");
  harness.load("native-player.js");
  await ready;
  assert.equal(harness.playerListener.count("create"), 1);
});

test("reloading classic scripts is idempotent and keeps one create listener", (t) => {
  const harness = setup(t, { load: false });
  loadAll(harness);
  const contract = harness.window.LampaPlayerCompat;
  const player = harness.window.LampaNativePlayer;
  const initializer = harness.window.LampaCompatInitializer;
  const playlist = harness.lampa.Player.playlist;
  const playpause = harness.lampa.PlayerVideo.playpause;
  loadAll(harness);

  assert.equal(harness.window.LampaPlayerCompat, contract);
  assert.equal(harness.window.LampaNativePlayer, player);
  assert.equal(harness.window.LampaCompatInitializer, initializer);
  assert.equal(harness.lampa.Player.playlist, playlist);
  assert.equal(harness.lampa.PlayerVideo.playpause, playpause);
  assert.equal(harness.playerListener.count("create"), 1);
});

test("повторный init переносит обёртки на новый объект Lampa без дублей", async (t) => {
  const harness = setup(t);
  const previous = harness.lampa;
  const lampa = harness.setLampa();
  assert.equal(harness.window.LampaCompatInitializer.init(), true);
  const playlist = lampa.Player.playlist;
  const playpause = lampa.PlayerVideo.playpause;
  assert.equal(harness.window.LampaCompatInitializer.init(), true);
  assert.equal(lampa.Player.playlist, playlist);
  assert.equal(lampa.PlayerVideo.playpause, playpause);
  assert.equal(previous.Player.listener.count("create"), 1);
  assert.equal(lampa.Player.listener.count("create"), 1);

  const list = ["https://example.test/one.mp4"];
  assert.equal(lampa.Player.playlist(list), lampa.Player);
  assert.equal(lampa.Player.playlistCalls.length, 1);
  assert.equal(lampa.PlayerVideo.playpause(), "playpause");
  assert.equal(lampa.PlayerVideoCalls.length, 1);
});

test("wrapped Player.play routes valid requests native without invoking the original player", async (t) => {
  const harness = setup(t);
  const card = { id: 42, title: "Card title" };
  const data = {
    url: "https://example.test/movie.mkv",
    card,
    timeline: { time: 18 },
    headers: { Referer: "https://example.test" },
    subtitles: [{ url: "/ru.srt", name: "Русские полные", language: "ru" }],
  };

  await harness.lampa.Player.play(data);
  await waitFor(() => nativePlays(harness).length === 1);
  assert.equal(harness.originalPlayCalls.length, 0);
  assert.equal(harness.lampa.Player.createCalls.length, 0);
  assert.equal(harness.lampa.Player.playdata(), null);
  assert.equal(harness.opened, false);
  assert.equal(harness.html5Creations, 0);
  const nativePayload = plain(nativePlays(harness)[0].payload);
  assert.match(nativePayload.requestId, /^lampa-native-\d+-\d+$/);
  delete nativePayload.requestId;
  assert.deepEqual(nativePayload, {
    url: data.url,
    title: "Card title",
    startTime: 18,
    headers: {
      Referer: "https://example.test",
      "User-Agent": "Tauri Windows",
    },
    subtitles: [
      {
        url: "/ru.srt",
        name: "Русские полные",
        label: "Русские полные",
        language: "ru",
        lang: "ru",
      },
    ],
  });
});

test("Lampa artwork prefers card backdrops and resolves TMDB paths through Lampa.Api.img", async (t) => {
  const harness = setup(t);
  const imageCalls = [];
  harness.lampa.Api = {
    img(source, size) {
      imageCalls.push({ source, size });
      return "https://image.tmdb.org/t/p/" + size + source;
    },
  };
  await harness.lampa.Player.play({
    url: "https://example.test/movie.mkv",
    card: {
      backdrop_path: "/backdrop.jpg",
      poster_path: "/poster.jpg",
      background_image: "https://images.example.test/background.jpg",
    },
    thumbnail: "https://images.example.test/fallback.jpg",
  });
  await waitFor(() => nativePlays(harness).length === 1);
  assert.equal(
    nativePlays(harness)[0].payload.thumbnail,
    "https://image.tmdb.org/t/p/w1280/backdrop.jpg",
  );
  assert.deepEqual(imageCalls, [{ source: "/backdrop.jpg", size: "w1280" }]);
  assert.equal(harness.originalPlayCalls.length, 0);
  assert.equal(harness.html5Creations, 0);
});

test("Lampa artwork resolves relative URLs, skips unsafe images and keeps valid query strings", async (t) => {
  const harness = setup(t);
  await harness.lampa.Player.play({
    url: "https://example.test/movie.mkv",
    movie: {
      desktopBackdrop: "https://user:pass@images.example.test/unsafe.jpg",
      background_image:
        "//images.example.test/background.jpg?token=abc&sig=def",
    },
  });
  await waitFor(() => nativePlays(harness).length === 1);
  assert.equal(
    nativePlays(harness)[0].payload.thumbnail,
    "https://images.example.test/background.jpg?token=abc&sig=def",
  );

  await harness.lampa.Player.play({
    url: "https://example.test/movie-2.mkv",
    movie: { img: "/art/poster.jpg" },
  });
  await waitFor(() => nativePlays(harness).length === 2);
  assert.equal(
    nativePlays(harness)[1].payload.thumbnail,
    "https://tauri.localhost/art/poster.jpg",
  );
});

test("Lampa false subtitles mean no external subtitle files", async (t) => {
  const harness = setup(t);
  await harness.lampa.Player.play({
    url: "https://example.test/movie.mkv",
    subtitles: false,
  });
  await waitFor(() => nativePlays(harness).length === 1);
  assert.deepEqual(plain(nativePlays(harness)[0].payload.subtitles), []);
  assert.equal(harness.originalPlayCalls.length, 0);
  assert.equal(harness.html5Creations, 0);
});

test("Player.create aborts synchronously before native work starts", async (t) => {
  const harness = setup(t);
  const data = { url: "https://example.test/direct-create.mp4" };
  let aborted = false;
  harness.playerListener.send("create", {
    data,
    abort() {
      aborted = true;
    },
  });

  assert.equal(aborted, true);
  assert.equal(nativePlays(harness).length, 0);
  await waitFor(() => nativePlays(harness).length === 1);
  assert.equal(harness.originalPlayCalls.length, 0);
  assert.equal(harness.html5Creations, 0);
});

test("a pre-captured original Player.play is stopped by the create abort guard", async (t) => {
  const harness = setup(t, { load: false });
  const originalPlay = harness.lampa.Player.play;
  loadAll(harness);
  const data = { url: "https://example.test/pre-captured.mp4" };
  await originalPlay(data);
  await waitFor(() => nativePlays(harness).length === 1);

  assert.equal(harness.lampa.Player.createCalls.length, 1);
  assert.equal(harness.lampa.Player.createCalls[0].aborted, true);
  assert.equal(harness.originalPlayCalls.length, 1);
  assert.equal(harness.html5Creations, 0);
  assert.equal(harness.opened, false);
});

test("Lampa requests add missing WebView User-Agent and current-origin Referer", async (t) => {
  const harness = setup(t);
  await harness.lampa.Player.play({
    url: "https://example.test/default-headers.mp4",
  });
  await waitFor(() => nativePlays(harness).length === 1);
  assert.deepEqual(plain(nativePlays(harness)[0].payload.headers), {
    "User-Agent": "Tauri Windows",
    Referer: "https://tauri.localhost",
  });
});

test("TorrServer credentials authorize only the configured server origin", async (t) => {
  const harness = setup(t, {
    storage: {
      torrserver_auth: "true",
      torrserver_use_link: "one",
      torrserver_url: "https://ts.example.test",
      torrserver_login: "user",
      torrserver_password: "pässword",
    },
  });
  await harness.lampa.Player.play({
    url: "https://ts.example.test/stream/movie.mkv?link=test&index=0&play",
  });
  await waitFor(() => nativePlays(harness).length === 1);
  assert.deepEqual(plain(nativePlays(harness)[0].payload.headers), {
    Authorization:
      "Basic " + Buffer.from("user:pässword", "utf8").toString("base64"),
    "User-Agent": "Tauri Windows",
    Referer: "https://tauri.localhost",
  });

  await harness.lampa.Player.play({
    url: "https://media.example.test/movie.mkv?next=https://ts.example.test",
  });
  await waitFor(() => nativePlays(harness).length === 2);
  assert.equal(
    Object.keys(nativePlays(harness)[1].payload.headers).some(
      (name) => name.toLowerCase() === "authorization",
    ),
    false,
  );
});

test("TorrServer preload URLs switch to play without rewriting other origins or signatures", async (t) => {
  const harness = setup(t, {
    storage: {
      torrserver_use_link: "one",
      torrserver_url: "https://ts.example.test",
    },
  });
  const signedUrl =
    "https://ts.example.test/stream/movie.mkv?link=test&index=0&pidtor_ts=a%2Fb%3D&preload";
  await harness.lampa.Player.play({ url: signedUrl });
  await waitFor(() => nativePlays(harness).length === 1);
  assert.equal(
    nativePlays(harness)[0].payload.url,
    "https://ts.example.test/stream/movie.mkv?link=test&index=0&pidtor_ts=a%2Fb%3D&play",
  );

  const foreignUrl =
    "https://media.example.test/movie.mkv?next=https://ts.example.test&preload";
  await harness.lampa.Player.play({ url: foreignUrl });
  await waitFor(() => nativePlays(harness).length === 2);
  assert.equal(nativePlays(harness)[1].payload.url, foreignUrl);
});

test("TorrServer secondary server auth preserves an explicit Authorization header", async (t) => {
  const harness = setup(t, {
    storage: {
      torrserver_auth: "true",
      torrserver_use_link: "two",
      torrserver_url_two: "https://ts-two.example.test",
      torrserver_login: "second",
      torrserver_password: "secret",
    },
  });
  await harness.lampa.Player.play({
    url: "https://ts-two.example.test/stream/movie.mkv",
    headers: { authorization: "Bearer explicit" },
  });
  await waitFor(() => nativePlays(harness).length === 1);
  assert.deepEqual(plain(nativePlays(harness)[0].payload.headers), {
    authorization: "Bearer explicit",
    "User-Agent": "Tauri Windows",
    Referer: "https://tauri.localhost",
  });
});

test("disabled TorrServer auth does not add credentials", async (t) => {
  const harness = setup(t, {
    storage: {
      torrserver_auth: false,
      torrserver_url: "https://ts.example.test",
      torrserver_login: "user",
      torrserver_password: "secret",
    },
  });
  await harness.lampa.Player.play({
    url: "https://ts.example.test/stream/movie.mkv",
  });
  await waitFor(() => nativePlays(harness).length === 1);
  assert.equal(
    Object.keys(nativePlays(harness)[0].payload.headers).some(
      (name) => name.toLowerCase() === "authorization",
    ),
    false,
  );
});

test("explicit custom headers preserve spelling and values without defaults", async (t) => {
  const harness = setup(t);
  const headers = {
    "user-agent": "Custom WebView",
    referer: "https://custom.example/",
    Authorization: "Bearer token",
  };
  await harness.lampa.Player.play({
    url: "https://example.test/custom-headers.mp4",
    headers,
  });
  await waitFor(() => nativePlays(harness).length === 1);
  assert.deepEqual(plain(nativePlays(harness)[0].payload.headers), headers);
  assert.deepEqual(headers, {
    "user-agent": "Custom WebView",
    referer: "https://custom.example/",
    Authorization: "Bearer token",
  });
});

test("an explicit User-Agent suppresses only that default", async (t) => {
  const harness = setup(t);
  await harness.lampa.Player.play({
    url: "https://example.test/explicit-agent.mp4",
    headers: { "USER-AGENT": "Explicit Agent", "X-Token": "keep" },
  });
  await waitFor(() => nativePlays(harness).length === 1);
  assert.deepEqual(plain(nativePlays(harness)[0].payload.headers), {
    "USER-AGENT": "Explicit Agent",
    "X-Token": "keep",
    Referer: "https://tauri.localhost",
  });
});

test("explicit web mode is rejected without native or HTML5 playback", async (t) => {
  const harness = setup(t);
  await assert.rejects(
    harness.lampa.Player.play({
      url: "https://example.test/movie.mp4",
      mode: "web",
    }),
    { code: "ERR_PLAYER_MODE" },
  );
  assert.equal(harness.invokes.length, 0);
  assert.equal(harness.originalPlayCalls.length, 0);
  assert.equal(harness.html5Creations, 0);
  assert.equal(harness.opened, false);
});

test("invalid Player.create requests still abort and report an error", async (t) => {
  const harness = setup(t);
  const compatErrors = [];
  harness.document.addEventListener("lampa-compat-error", (event) => {
    compatErrors.push(event.detail);
  });
  let abortCount = 0;
  harness.playerListener.send("create", {
    data: { url: "" },
    abort() {
      abortCount++;
    },
  });

  assert.equal(abortCount, 1);
  assert.equal(compatErrors.length, 1);
  assert.equal(compatErrors[0].phase, "player-create");
  assert.equal(compatErrors[0].code, "ERR_PLAY_URL");
  assert.equal(harness.notices.length, 1);
  assert.equal(harness.invokes.length, 0);
  assert.equal(harness.html5Creations, 0);
});

test("invalid and late wrapped play calls fail closed without HTML5", async (t) => {
  const harness = setup(t);
  await assert.rejects(harness.lampa.Player.play({}), {
    code: "ERR_PLAY_URL",
  });
  harness.window.LampaCompatInitializer.destroy();
  await harness.window.LampaNativePlayer.destroy();
  await assert.rejects(
    harness.lampa.Player.play({ url: "https://example.test/late.mp4" }),
    { code: "ERR_LAMPA_COMPAT_DISPOSED" },
  );
  await assert.rejects(
    harness.window.LampaNativePlayer.play({
      url: "https://example.test/late-native.mp4",
    }),
    { code: "ERR_PLAYER_DISPOSED" },
  );

  assert.equal(harness.invokes.length, 0);
  assert.equal(harness.originalPlayCalls.length, 0);
  assert.equal(harness.html5Creations, 0);
  assert.equal(harness.opened, false);
});

test("CardResume-compatible events carry card data and throttle updates", async (t) => {
  const harness = setup(t, {
    compatOptions: { resumeInterval: 25 },
  });
  const cards = [];
  const domEvents = [];
  harness.lampa.Listener.follow("card", (payload) => cards.push(payload));
  harness.document.addEventListener("lampa-card-resume", (event) => {
    domEvents.push(event.detail);
  });
  const card = { id: 7, title: "Resume me" };
  const data = {
    url: "https://example.test/resume.mp4",
    title: "Resume me",
    card,
    timeline: { time: 5 },
  };

  await harness.lampa.Player.play(data);
  await waitFor(() => nativePlays(harness).length === 1);
  harness.emitNative({
    event: "ready",
    payload: { state: "ready" },
  });
  await harness.flush();
  assert.equal(cards[0].type, "resume");
  assert.equal(cards[0].card, card);
  assert.equal(cards[0].data, data);
  assert.equal(cards[0].position, 5);
  assert.equal(cards[0].backend, "native");
  assert.equal(domEvents[0].sessionId, cards[0].sessionId);

  harness.emitNative({
    event: "timeupdate",
    payload: { currentTime: 20, duration: 100 },
  });
  harness.emitNative({
    event: "timeupdate",
    payload: { currentTime: 21, duration: 100 },
  });
  await harness.flush();
  assert.equal(
    cards.filter((payload) => payload.type === "resume:update").length,
    1,
  );
  assert.equal(cards[1].position, 20);

  const firstUpdateAt = Date.now();
  await waitFor(() => Date.now() - firstUpdateAt >= 25);
  harness.emitNative({
    event: "timeupdate",
    payload: { currentTime: 22, duration: 100 },
  });
  await harness.flush();
  assert.equal(
    cards.filter((payload) => payload.type === "resume:update").length,
    2,
  );

  harness.emitNative({ event: "ended", payload: { duration: 100 } });
  await harness.flush();
  const last = cards[cards.length - 1];
  assert.equal(last.type, "resume:end");
  assert.equal(last.reason, "ended");
  assert.equal(last.position, 100);
  assert.equal(last.duration, 100);
});

test("resume:update несёт paused/state и пауза не подавляется throttle", async (t) => {
  const harness = setup(t, {
    compatOptions: { resumeInterval: 60000 },
  });
  const cards = [];
  harness.lampa.Listener.follow("card", (payload) => cards.push(payload));
  await harness.lampa.Player.play({
    url: "https://example.test/resume-state.mp4",
    timeline: { time: 5 },
  });
  await waitFor(() => nativePlays(harness).length === 1);

  harness.emitNative({
    event: "ready",
    payload: {
      state: "playing",
      playing: true,
      paused: false,
      positionMs: 5000,
      durationMs: 100000,
    },
  });
  harness.emitNative({
    event: "timeupdate",
    payload: { currentTime: 6, duration: 100, paused: false, state: "playing" },
  });
  harness.emitNative({
    event: "state",
    payload: {
      state: "paused",
      playing: false,
      paused: true,
      positionMs: 7000,
      durationMs: 100000,
      backend: "media3",
    },
  });
  harness.emitNative({ event: "ended", payload: { duration: 100 } });
  await harness.flush();

  const ready = cards.find((payload) => payload.type === "resume");
  assert.equal(ready.position, 5);
  assert.equal(ready.duration, 100);
  assert.equal(ready.paused, false);
  assert.equal(ready.state, "playing");
  const updates = cards.filter((payload) => payload.type === "resume:update");
  assert.equal(updates.length, 2);
  assert.equal(updates[1].position, 7);
  assert.equal(updates[1].paused, true);
  assert.equal(updates[1].state, "paused");
  const end = cards.find((payload) => payload.type === "resume:end");
  assert.equal(end.paused, true);
  assert.equal(end.state, "ended");
});

test("native ended включает следующий элемент playlist_next без HTML5 и дубля", async (t) => {
  const harness = setup(t, { storage: { playlist_next: "true" } });
  const firstUrl = "https://example.test/series-1.mp4";
  const secondUrl = "https://example.test/series-2.mp4";
  const playlist = [
    { url: firstUrl },
    { url: secondUrl, title: "Series episode 2" },
  ];
  const card = { id: 12, title: "Series" };
  const movie = { id: 12, title: "Series movie" };
  const headers = { Referer: "https://example.test/", "X-Token": "keep" };
  const subtitles = [{ url: "https://example.test/ru.srt", language: "ru" }];
  await harness.lampa.Player.play({
    url: firstUrl,
    card,
    movie,
    title: "Series",
    headers,
    subtitles,
    timeline: { time: 45, hash: "episode-1" },
    position: 45,
  });
  await waitFor(() => nativePlays(harness).length === 1);
  harness.lampa.Player.playlist(playlist);
  assert.equal(harness.playlistCalls.length, 1);
  assert.equal(harness.playlistCalls[0], playlist);

  harness.emitNative({
    event: "ready",
    payload: { state: "playing", paused: false, currentTime: 45 },
  });
  harness.emitNative({ event: "ended", payload: { duration: 100 } });
  harness.emitNative({ event: "ended", payload: { duration: 100 } });
  await waitFor(() => nativePlays(harness).length === 2);
  await harness.flush();

  assert.equal(nativePlays(harness).length, 2);
  assert.equal(harness.originalPlayCalls.length, 0);
  assert.equal(harness.html5Creations, 0);
  const next = plain(nativePlays(harness)[1].payload);
  assert.equal(next.url, secondUrl);
  assert.equal(next.startTime, 0);
  assert.equal(next.title, "Series episode 2");
  assert.notEqual(next.title, "Series");
  assert.equal(next.headers.Referer, headers.Referer);
  assert.equal(next.headers["X-Token"], "keep");
  assert.deepEqual(next.subtitles, [
    {
      url: "https://example.test/ru.srt",
      language: "ru",
      lang: "ru",
    },
  ]);

  harness.emitNative({
    event: "ready",
    payload: { state: "playing", paused: false, currentTime: 0 },
  });
  harness.emitNative({ event: "ended", payload: { duration: 100 } });
  harness.emitNative({ event: "ended", payload: { duration: 100 } });
  await harness.flush();
  assert.equal(nativePlays(harness).length, 2);
});

test("PlayerVideo делегирует native команды и вызывает original вне сессии", async (t) => {
  const harness = setup(t);
  const video = harness.lampa.PlayerVideo;
  assert.equal(video.playpause(), "playpause");
  assert.equal(video.play(), "play");
  assert.equal(video.pause(), "pause");
  assert.equal(video.to(3), "to");
  assert.equal(video.rewind(), "rewind");
  assert.equal(video.speed(2), "speed");
  assert.equal(video.volume(0.5), "volume");
  const originalCalls = harness.videoCalls.length;
  assert.equal(harness.invokes.length, 0);

  await harness.lampa.Player.play({
    url: "https://example.test/controls.mp4",
    timeline: { time: 12 },
  });
  await waitFor(() => nativePlays(harness).length === 1);
  harness.emitNative({
    event: "ready",
    payload: { state: "paused", paused: true, currentTime: 12, duration: 100 },
  });
  await video.playpause();
  await video.play();
  await video.pause();
  await video.to(42);
  await video.speed("default");
  await video.volume(1.8);
  harness.emitNative({
    event: "timeupdate",
    payload: { state: "paused", paused: true, currentTime: 42, duration: 100 },
  });
  await video.rewind();
  await harness.flush();

  const commands = harness.invokes
    .filter((entry) => entry.command === "native_player_command")
    .map((entry) => ({
      action: entry.payload.action,
      payload: plain(entry.payload.payload),
    }));
  assert.deepEqual(commands, [
    { action: "play", payload: {} },
    { action: "play", payload: {} },
    { action: "pause", payload: {} },
    { action: "seek", payload: { position: 42 } },
    { action: "speed", payload: { speed: 1 } },
    { action: "volume", payload: { volume: 1 } },
    { action: "seek", payload: { position: 32 } },
  ]);
  assert.equal(harness.videoCalls.length, originalCalls);

  harness.emitNative({ event: "ended", payload: { duration: 100 } });
  await harness.flush();
  assert.equal(video.to(9), "to");
  assert.equal(harness.videoCalls.length, originalCalls + 1);
  assert.equal(
    harness.invokes.filter((entry) => entry.command === "native_player_command")
      .length,
    commands.length,
  );
});

test("ошибка PlayerVideo показывается через Noty без rejection наружу", async (t) => {
  const harness = setup(t);
  harness.setInvokeHandler(async (command) => {
    if (command === "native_player_capabilities")
      return { available: true, supported: true };
    if (command === "native_player_play") return { sessionId: "native-ui" };
    if (command === "native_player_command")
      throw new Error("UI command failed");
    throw new Error("Unexpected command " + command);
  });
  await harness.lampa.Player.play({
    url: "https://example.test/ui-error.mp4",
  });
  await waitFor(() => nativePlays(harness).length === 1);
  harness.emitNative({
    event: "ready",
    payload: { state: "paused", paused: true },
  });

  await assert.doesNotReject(harness.lampa.PlayerVideo.volume(0.5));
  await harness.flush();
  assert.equal(harness.notices.length, 1);
  assert.match(harness.notices[0].message, /UI command failed/);
  assert.equal(harness.originalPlayCalls.length, 0);
  assert.equal(harness.html5Creations, 0);
});

test("native errors fail closed, show Noty and never recurse into Lampa.Player.play", async (t) => {
  const harness = setup(t);
  const cards = [];
  harness.lampa.Listener.follow("card", (payload) => cards.push(payload));
  const card = { id: 91, title: "Native failure" };
  await harness.lampa.Player.play({
    url: "https://example.test/native-error.mp4",
    title: "Native failure",
    card,
    timeline: { time: 3, hash: "episode-91" },
  });
  await waitFor(() => nativePlays(harness).length === 1);
  harness.emitNative({
    type: "timeupdate",
    payload: { currentTime: 27, duration: 90 },
  });
  harness.emitNative({
    type: "error",
    payload: { code: "ERR_DECODER", message: "Decoder failed" },
  });
  await harness.flush();

  const end = cards.find((payload) => payload.type === "resume:end");
  assert.equal(end.reason, "error");
  assert.equal(end.code, "ERR_DECODER");
  assert.equal(end.position, 27);
  assert.equal(end.card, card);
  assert.equal(
    cards.some((payload) => payload.type === "resume:fallback"),
    false,
  );
  assert.equal(harness.notices.length, 1);
  assert.match(harness.notices[0].message, /Decoder failed/);
  assert.equal(harness.originalPlayCalls.length, 0);
  assert.equal(harness.html5Creations, 0);
  assert.equal(harness.opened, false);
  assert.equal(nativePlays(harness).length, 1);
  assert.equal(
    (await harness.window.LampaNativePlayer.status()).state,
    "error",
  );
});

test("unknown sessions cannot update a previous CardResume context", async (t) => {
  const harness = setup(t);
  const cards = [];
  harness.lampa.Listener.follow("card", (payload) => cards.push(payload));
  const card = { id: 1 };
  await harness.lampa.Player.play({
    url: "https://example.test/first.mp4",
    card,
  });
  await waitFor(() => nativePlays(harness).length === 1);
  await harness.flush();
  harness.emitNative({ type: "ready", payload: {} });
  await harness.flush();
  assert.equal(cards[0].card, card);
  const player = harness.window.LampaNativePlayer;
  const second = await player.play({ url: "https://example.test/direct.mp4" });
  const before = cards.length;
  const directEvents = [];
  player.on("ready", (detail) => directEvents.push(detail.sessionId));
  player.on("timeupdate", (detail) => directEvents.push(detail.sessionId));
  player.on("ended", (detail) => directEvents.push(detail.sessionId));
  harness.emitNative({
    type: "ready",
    sessionId: second.nativeId,
    payload: {},
  });
  harness.emitNative({
    type: "timeupdate",
    sessionId: second.nativeId,
    payload: { currentTime: 85 },
  });
  harness.emitNative({
    type: "ended",
    sessionId: second.nativeId,
    payload: { duration: 100 },
  });
  await harness.flush();
  assert.deepEqual(directEvents, [
    second.sessionId,
    second.sessionId,
    second.sessionId,
  ]);
  assert.equal(cards.length, before);
  assert.equal(
    cards.filter((payload) => payload.type === "resume:end").length,
    1,
  );
});

test("queued launches retain the originating card even when ready arrives before play resolves", async (t) => {
  const harness = setup(t);
  const cards = [];
  harness.lampa.Listener.follow("card", (payload) => cards.push(payload));
  let count = 0;
  harness.setInvokeHandler(async (command) => {
    if (command === "native_player_capabilities")
      return { available: true, supported: true };
    if (command === "native_player_play") {
      harness.emitNative({ type: "ready", payload: {} });
      return { sessionId: "native-" + ++count, state: "ready" };
    }
    if (command === "native_player_command") return {};
    throw new Error("Unexpected command " + command);
  });
  const first = { id: 1 };
  const second = { id: 2 };
  await Promise.all([
    harness.lampa.Player.play({
      url: "https://example.test/first.mp4",
      card: first,
    }),
    harness.lampa.Player.play({
      url: "https://example.test/second.mp4",
      card: second,
    }),
  ]);
  await waitFor(
    () => cards.filter((payload) => payload.type === "resume").length === 2,
  );
  assert.deepEqual(
    cards
      .filter((payload) => payload.type === "resume")
      .map((payload) => payload.card),
    [first, second],
  );
  harness.emitNative({ type: "ended", payload: { duration: 100 } });
  harness.emitNative({ type: "ended", payload: { duration: 100 } });
  await harness.flush();
  assert.equal(
    cards.filter(
      (payload) => payload.type === "resume:end" && payload.card === second,
    ).length,
    1,
  );
});

test("nonfatal native command errors do not end CardResume", async (t) => {
  const harness = setup(t);
  const cards = [];
  harness.lampa.Listener.follow("card", (payload) => cards.push(payload));
  harness.setInvokeHandler(async (command) => {
    if (command === "native_player_capabilities") {
      return { available: true, supported: true };
    }
    if (command === "native_player_play") return { sessionId: "native-1" };
    if (command === "native_player_command") throw new Error("Volume failed");
    throw new Error("Unexpected command " + command);
  });
  await harness.lampa.Player.play({
    url: "https://example.test/movie.mp4",
    title: "Movie",
  });
  await waitFor(() => nativePlays(harness).length === 1);
  harness.emitNative({ type: "ready", data: {} });
  await harness.flush();
  await assert.rejects(
    harness.window.LampaNativePlayer.command("volume", { volume: 0.5 }),
    { message: "Volume failed" },
  );
  await harness.flush();

  assert.deepEqual(
    cards.map((payload) => payload.type),
    ["resume"],
  );
  assert.equal(harness.notices.length, 0);
});

test("destroy removes native subscriptions but keeps a fail-closed play guard", async (t) => {
  const harness = setup(t);
  const cards = [];
  harness.lampa.Listener.follow("card", (payload) => cards.push(payload));
  assert.equal(harness.playerListener.count("create"), 1);
  harness.window.LampaCompatInitializer.destroy();
  harness.window.LampaCompatInitializer.destroy();
  assert.equal(harness.playerListener.count("create"), 1);

  await assert.rejects(
    harness.lampa.Player.play({
      url: "https://example.test/ordinary.mp4",
      title: "Ordinary",
    }),
    { code: "ERR_LAMPA_COMPAT_DISPOSED" },
  );
  await harness.flush();
  assert.equal(harness.opened, false);
  assert.equal(harness.html5Creations, 0);
  assert.equal(nativePlays(harness).length, 0);
  assert.equal(cards.length, 0);
});
