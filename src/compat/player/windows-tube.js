(function (root) {
  "use strict";
  if (!root.__LAMPA_WINDOWS_TUBE__ || root.top !== root) return;
  const CLASS = "lampa-native-mpv";
  const READY = "lampa-native-mpv-ready";
  const backend = root.LampaNativePlayer;
  const hidden = new Map();
  let active = null;
  let registered = null;
  let sweepTimer;

  function installStyle() {
    if (document.getElementById("lampa-native-mpv-style")) return;
    const style = document.createElement("style");
    style.id = "lampa-native-mpv-style";
    style.textContent = `
      html.${CLASS}, html.${CLASS} body, html.${CLASS} .player { background: #000 !important; }
      html.${READY}, html.${READY} body, html.${READY} .player,
      html.${READY} .player-video, html.${READY} .player-video__display,
      html.${READY} .player-video__video { background: transparent !important; }
      html.${CLASS} .wrap__left, html.${CLASS} .menu { visibility:hidden!important;opacity:0!important;pointer-events:none!important; }
      html.${READY} .player-video__overlay { background: transparent !important; }
      html.${CLASS} .player-video__video { display:block;width:100%;height:100%; }
    `;
    (document.head || document.documentElement).appendChild(style);
  }

  // Hide full-screen layers behind the real Lampa player, including the
  // torrent picker. Restore their exact inline styles on exit.
  function sweep() {
    const player = document.querySelector(".player");
    if (!player || !document.body) return;
    function inspect(el) {
      if (el === player || hidden.has(el)) return;
      if (el.contains(player)) { Array.from(el.children).forEach(inspect); return; }
      const style = root.getComputedStyle(el);
      if (style.display === "none" || style.visibility === "hidden") return;
      const z = Number.parseInt(style.zIndex, 10) || 0;
      if (z > 50) return; // Lampa's own settings/track menus above the player
      const r = el.getBoundingClientRect();
      if (r.width < root.innerWidth * 0.5 || r.height < root.innerHeight * 0.5) return;
      const saved = {};
      for (const [key, val] of [["visibility", "hidden"], ["opacity", "0"], ["pointer-events", "none"]]) {
        saved[key] = [el.style.getPropertyValue(key), el.style.getPropertyPriority(key)];
        el.style.setProperty(key, val, "important");
      }
      hidden.set(el, saved);
    }
    Array.from(document.body.children).forEach(inspect);
  }

  function enter() {
    installStyle();
    document.documentElement.classList.add(CLASS);
    document.documentElement.classList.remove(READY);
    sweep();
    clearInterval(sweepTimer);
    sweepTimer = root.setInterval(sweep, 250);
  }

  function leave() {
    clearInterval(sweepTimer);
    document.documentElement.classList.remove(CLASS, READY);
    hidden.forEach((saved, el) => {
      Object.entries(saved).forEach(([key, [val, priority]]) => {
        el.style.removeProperty(key);
        if (val) el.style.setProperty(key, val, priority);
      });
    });
    hidden.clear();
  }

  function createTube(L) {
    const el = document.createElement("div");
    el.className = "player-video__video";
    const playback = L.Player.playdata?.() || {};
    const state = { src: "", time: 0, duration: 0, width: 0, height: 0, paused: true,
      volume: 1, muted: false, rate: 1, audio: [], subs: [], ready: false,
      waiting: true, destroyed: false, started: false, session: null, error: null,
      seek: null, seeking: false, ended: false, buffered: [], cacheBytes: null,
      cacheBufferingState: null, buffering: false, nativeState: "loading",
      pendingSubOff: null, failed: false, launch: null, pauseIntent: null,
      seekIntent: null, playing: false, lastNativeTime: 0 };
    const subscriptions = [];
    const emit = (type, extra) => {
      if (state.destroyed) return;
      const event = new Event(type);
      if (extra) Object.assign(event, extra);
      el.dispatchEvent(event);
    };
    const define = (name, get, set) => Object.defineProperty(el, name, { configurable: true, get, set: set || (() => {}) });
    function matches(event) { return !state.destroyed && active === el && state.session && event.sessionId === state.session; }
    function bind(type, handler) { subscriptions.push(backend.on(type, event => { if (matches(event)) handler(event); })); }
    function fail(error) {
      if (state.destroyed || state.failed) return;
      state.failed = true;
      state.paused = true;
      state.error = { code: 3, message: error?.message || String(error || "MPV: ошибка воспроизведения") };
      document.documentElement.classList.remove(READY);
      emit("error");
      L.Noty?.show?.(state.error.message);
    }
    function command(action, payload = {}, onError) {
      if (!state.started || state.destroyed || active !== el) return Promise.resolve();
      // Lampa calls play() immediately after load(), before the asynchronous
      // native session even has an id. Queue UI changes behind that launch.
      return Promise.resolve(state.launch).then(() => {
        if (state.destroyed || state.failed || active !== el) return;
        return backend.command(action, payload);
      }).catch(error => {
        if (!state.destroyed && !state.failed) {
          if (onError) onError(error);
          L.Noty?.show?.(error.message || String(error));
        }
        return false;
      });
    }
    function update(event) {
      const previousPaused = state.paused;
      const previousSeeking = state.seeking;
      const seek = state.seekIntent;
      if (Number.isFinite(event.currentTime)) state.lastNativeTime = event.currentTime;
      if (seek && seek.ack && event.seeking === false &&
          Number.isFinite(event.currentTime) && (seek.observed || Math.abs(event.currentTime - seek.target) < 1)) {
        clearTimeout(seek.timer);
        state.seekIntent = null;
      }
      if (seek && event.seeking === true) seek.observed = true;
      if (!state.seekIntent && Number.isFinite(event.currentTime)) state.time = event.currentTime;
      if (Number.isFinite(event.duration)) state.duration = event.duration;
      if (typeof event.paused === "boolean") {
        if (state.pauseIntent && state.pauseIntent.value === event.paused) state.pauseIntent = null;
        if (!state.pauseIntent) state.paused = event.paused;
      }
      if (typeof event.state === "string") state.nativeState = event.state;
      if (typeof event.seeking === "boolean") state.seeking = !!state.seekIntent || event.seeking;
      if (typeof event.buffering === "boolean") state.buffering = event.buffering;
      const previousRanges = JSON.stringify(state.buffered);
      const previousBytes = state.cacheBytes;
      const previousPercent = state.cacheBufferingState;
      if (Array.isArray(event.bufferedRanges)) {
        state.buffered = event.bufferedRanges.filter(r => Array.isArray(r) &&
          Number.isFinite(r[0]) && Number.isFinite(r[1]) && r[0] >= 0 && r[1] > r[0]);
      }
      if ("cacheBytes" in event) state.cacheBytes = event.cacheBytes;
      if ("cacheBufferingState" in event) state.cacheBufferingState = event.cacheBufferingState;
      if (previousRanges !== JSON.stringify(state.buffered) || previousBytes !== state.cacheBytes ||
          previousPercent !== state.cacheBufferingState) emit("progress");
      if (previousSeeking !== state.seeking) emit(state.seeking ? "seeking" : "seeked");
      if (previousPaused !== state.paused && state.ready && !state.ended) emit(state.paused ? "pause" : "play");
    }
    function playbackEvents() {
      if (!state.ready) return;
      const waiting = state.buffering || state.seeking || state.nativeState === "buffering" || state.nativeState === "loading";
      if (waiting && !state.waiting) emit("waiting");
      const playing = !waiting && !state.paused && !state.ended;
      if (!waiting && state.waiting) emit("canplay");
      if (playing && !state.playing) emit("playing");
      state.waiting = waiting;
      state.playing = playing;
    }
    function trackList(list, subtitle) {
      return (list || []).map((track, i) => {
        const key = track.external ? (track.id || `external:${track.index}`) : track.index;
        const item = { index: i, language: track.language || track.lang || "", label: track.label || track.title || `Дорожка ${i+1}`, selected: !!track.selected, extra: { codec: track.codec } };
        if (subtitle) Object.defineProperty(item, "mode", { enumerable: true, get: () => item.selected ? "showing" : "disabled", set(value) {
          clearTimeout(state.pendingSubOff);
          if (value === "showing") { state.subs.forEach(t => t.selected = t === item); command("subtitle_track", { track: key }); }
          else if (item.selected) { item.selected = false; state.pendingSubOff = setTimeout(() => command("subtitle_track", { track: "off" }), 0); }
        } });
        else Object.defineProperty(item, "enabled", { enumerable: true, get: () => item.selected, set(value) {
          if (value) { state.audio.forEach(t => t.selected = t === item); command("audio_track", { track: key }); }
        } });
        return item;
      });
    }
    function setTracks(event) {
      if (Array.isArray(event.audio)) state.audio = trackList(event.audio, false);
      if (Array.isArray(event.subtitles)) state.subs = trackList(event.subtitles, true);
      const video = event.tracks?.find(t => (t.kind || t.type) === "video" && t.selected);
      if (video) { state.width = Number(video.width) || 0; state.height = Number(video.height) || 0; }
      try { L.PlayerPanel?.setTranslate?.({ tracks: state.audio.slice(), subs: state.subs.slice() }); } catch {}
      if (state.ready) {
        L.PlayerVideo.listener?.send?.("subs", { subs: state.subs });
        emit("durationchange");
      }
    }
    bind("tracks", setTracks);
    bind("subtitle", setTracks);
    bind("ready", event => {
      update(event);
      if (state.ready) return;
      state.ready = true;
      document.documentElement.classList.add(READY);
      sweep();
      emit("loadedmetadata"); emit("durationchange"); emit("loadeddata");
      playbackEvents();
      emit("timeupdate");
      try {
        const levels = Array.isArray(event.levels) ? event.levels : [];
        if (levels.length > 1 && L.PlayerPanel && typeof L.PlayerPanel.setLevels === "function") {
          L.PlayerPanel.setLevels(levels.map((level, index) => ({
            quality: level.name,
            title: level.name || `Качество ${index + 1}`,
            url: level.url,
            change_quality: true,
            selected: index === 0,
          })), "auto");
        }
      } catch {}
    });
    bind("durationchange", event => { update(event); if (state.ready) emit("durationchange"); });
    bind("timeupdate", event => {
      update(event);
      if (!state.ready) return;
      playbackEvents();
      emit("timeupdate");
    });
    bind("ended", event => { state.ended = true; update(event); state.paused = true; state.playing = false; emit("ended"); });
    bind("error", event => { if (event.fatal !== false) fail(event.error || event); });

    define("src", () => state.src, value => { state.src = String(value || ""); });
    define("currentSrc", () => state.src);
    define("currentTime", () => state.time, value => {
      if (!Number.isFinite(Number(value))) return;
      const time = Math.min(state.duration > 0 ? state.duration : Infinity, Math.max(0, Number(value)));
      state.time = time; state.seek = time;
      if (state.started) {
        if (state.seekIntent) clearTimeout(state.seekIntent.timer);
        const intent = { target: time, ack: false, observed: false };
        state.seekIntent = intent;
        state.seeking = true;
        state.playing = false;
        const cancel = () => {
          if (state.seekIntent !== intent || state.destroyed) return;
          clearTimeout(intent.timer);
          state.seekIntent = null;
          state.seeking = false;
          state.time = state.lastNativeTime;
          emit("seeked");
        };
        intent.timer = setTimeout(cancel, 160000);
        emit("seeking");
        command("seek", { position: time }, cancel).then(result => {
          if (state.seekIntent === intent && result !== false) intent.ack = true;
        });
      }
    });
    define("duration", () => state.duration);
    define("paused", () => state.paused);
    define("videoWidth", () => state.width);
    define("videoHeight", () => state.height);
    define("error", () => state.error);
    define("readyState", () => !state.ready ? 0 : state.buffering || state.seeking ? 2 : 4);
    define("networkState", () => state.waiting ? 2 : 1);
    define("seeking", () => state.seeking);
    define("ended", () => state.ended);
    define("nativeBufferState", () => ({
      state: state.nativeState, cacheBytes: state.cacheBytes,
      cacheBufferingState: state.cacheBufferingState, buffering: state.buffering,
      seeking: state.seeking
    }));
    define("buffered", () => {
      const ranges = state.buffered.slice();
      const get = (index, edge) => {
        if (!Number.isInteger(index) || index < 0 || index >= ranges.length) throw new DOMException("Invalid range index", "IndexSizeError");
        return ranges[index][edge];
      };
      return { length: ranges.length, start: index => get(index, 0), end: index => get(index, 1) };
    });
    define("seekable", () => ({ length: state.duration > 0 ? 1 : 0, start: () => 0, end: () => state.duration }));
    define("audioTracks", () => state.audio);
    define("textTracks", () => state.subs);
    define("volume", () => state.volume, value => { state.volume = Math.max(0, Math.min(1, Number(value) || 0)); command("volume", { volume: state.muted ? 0 : state.volume }); });
    define("muted", () => state.muted, value => { state.muted = !!value; command("volume", { volume: state.muted ? 0 : state.volume }); });
    define("playbackRate", () => state.rate, value => {
      const rate = Number(value);
      if (!Number.isFinite(rate) || rate < 0.25 || rate > 4 || rate === state.rate) return;
      state.rate = rate;
      command("speed", { speed: rate });
      emit("ratechange");
    });
    el.canPlayType = () => "maybe";
    el.speed = value => { el.playbackRate = value; };
    function setPaused(paused) {
      if (state.paused === paused && state.started) return Promise.resolve();
      const changed = state.paused !== paused;
      state.paused = paused;
      const intent = { value: paused };
      state.pauseIntent = intent;
      if (paused) state.playing = false;
      if (changed) emit(paused ? "pause" : "play");
      return command(paused ? "pause" : "play", {}, () => {
        if (state.pauseIntent === intent) state.pauseIntent = null;
      });
    }
    el.play = () => setPaused(false);
    el.pause = () => setPaused(true);
    el.load = () => {
      if (state.destroyed || state.started || !state.src) return;
      enter();
      state.started = true;
      state.paused = state.pauseIntent?.value ?? false;
      emit("waiting");
      try {
        const request = root.LampaCompatInitializer.requestFromLampa({ ...playback, url: state.src });
        const policy = L.Storage?.field?.("player_timecode");
        const tl = playback.timeline;
        if (state.seek !== null) request.startTime = state.seek;
        else if (policy === "again" || tl?.waiting_for_user || tl?.stop_recording || tl?.continued_bloc || (policy === "ask" && Number(tl?.percent) > 0) || Number(tl?.percent) >= 90) request.startTime = 0;
        Object.assign(request, { volume: state.volume, muted: state.muted, rate: state.rate, autoplay: !state.paused, fullscreen: false });
        state.launch = backend.play(request, { onSession(id) {
          state.session = id;
          if (state.destroyed && !active) backend.command("stop", {}).catch(() => {});
        } }).catch(fail);
      } catch (error) { fail(error); }
    };
    el.destroy = () => {
      if (state.destroyed) return;
      state.destroyed = true;
      clearTimeout(state.pendingSubOff);
      if (state.seekIntent) clearTimeout(state.seekIntent.timer);
      subscriptions.forEach(unsubscribe => unsubscribe());
      if (active === el) { active = null; leave(); if (state.started) backend.command("stop", {}).catch(() => {}); }
    };
    return el;
  }

  function acceptsSource(src) {
    // Lampa selects the first matching tube. The bundled mpv has ytdl
    // disabled, so leave YouTube pages to Lampa's own iframe player.
    let url;
    try { url = new URL(src); } catch { return false; }
    if (url.protocol === "file:") return true;
    if (url.protocol !== "http:" && url.protocol !== "https:") return false;
    return !/(^|\.)(youtube\.com|youtu\.be)\.?$/i.test(url.hostname);
  }

  function install() {
    const L = root.Lampa;
    if (!L?.PlayerVideo?.registerTube || !L.Player || !root.$ || !backend) return false;
    if (registered === L.PlayerVideo) return true;
    L.PlayerVideo.registerTube({ name: "mpv", verify: acceptsSource, create(callback) {
      if (active) active.destroy();
      const tube = createTube(L); active = tube;
      callback(tube); return root.$(tube);
    } });
    registered = L.PlayerVideo;
    return true;
  }
  const timer = root.setInterval(() => { if (install()) root.clearInterval(timer); }, 100);
  root.addEventListener("pagehide", () => { if (active) active.destroy(); });
  install();
})(window);
