(function (root) {
  "use strict";

  if (
    root.LampaCompatInitializer &&
    root.LampaCompatInitializer.__lampaCompatInit
  ) {
    return;
  }
  if (!root.LampaPlayerCompat) {
    throw new Error("LampaPlayerCompat contract must be loaded first");
  }

  var C = root.LampaPlayerCompat;
  var configured = C.isObject(root.LampaPlayerCompatOptions)
    ? root.LampaPlayerCompatOptions
    : {};
  var pollInterval =
    C.finiteNumber(configured.pollInterval) > 0
      ? Number(configured.pollInterval)
      : 50;
  var initTimeout =
    C.finiteNumber(configured.initTimeout) > 0
      ? Number(configured.initTimeout)
      : 30000;
  var resumeInterval =
    C.finiteNumber(configured.resumeInterval) > 0
      ? Number(configured.resumeInterval)
      : 5000;
  var deadline = Date.now() + initTimeout;
  var initialized = false;
  var disposed = false;
  var pollTimer = null;
  var guardedPlayer = null;
  var guardedPlay = null;
  var unsubscribeCreate = null;
  var nativeUnsubscribers = [];
  var contexts = new Map();
  var activeContext = null;
  var pendingPlaylist = null;
  var playlistOwner = null;
  var originalPlaylist = null;
  var guardedPlaylist = null;
  var videoOwner = null;
  var videoOriginals = Object.create(null);
  var videoWrappers = Object.create(null);
  var controlMethods = [
    "playpause",
    "play",
    "pause",
    "to",
    "rewind",
    "speed",
    "volume",
  ];

  function readStorage(key) {
    try {
      return root.localStorage ? root.localStorage.getItem(key) : null;
    } catch {
      return null;
    }
  }

  function writeDefault(key, value) {
    try {
      if (!root.localStorage || root.localStorage.getItem(key) !== null) return;
      root.localStorage.setItem(key, String(value));
    } catch {
      // Storage can be disabled or full. The in-memory defaults still apply.
    }
  }

  function playerSelection(value) {
    if (value === "innner" || value === "inner") return "inner";
    if (value === "other") return "other";
    return null;
  }

  function detectDeviceName() {
    var navigator = root.navigator || {};
    if (
      navigator.userAgentData &&
      typeof navigator.userAgentData.platform === "string" &&
      navigator.userAgentData.platform
    ) {
      return navigator.userAgentData.platform;
    }
    if (typeof navigator.platform === "string" && navigator.platform) {
      return navigator.platform;
    }
    if (/android/i.test(navigator.userAgent || "")) return "Android";
    return "Tauri";
  }

  function applyDefaults() {
    var existing = C.isObject(root.app_init_defaults)
      ? root.app_init_defaults
      : {};
    var storedDevice = readStorage("device_name");
    var storedPlayer =
      playerSelection(readStorage("player_torrent")) ||
      playerSelection(readStorage("player_innner"));
    var requestedPlayer = playerSelection(
      configured.playerTorrent !== undefined
        ? configured.playerTorrent
        : configured.player_torrent,
    );
    var selectedPlayer =
      requestedPlayer ||
      playerSelection(existing.player_torrent) ||
      playerSelection(existing.player_innner) ||
      storedPlayer ||
      "inner";
    var deviceName =
      existing.device_name ||
      configured.deviceName ||
      storedDevice ||
      detectDeviceName();

    if (!existing.platform) existing.platform = configured.platform || "tauri";
    if (!existing.device_name) existing.device_name = deviceName;
    if (!playerSelection(existing.player_torrent)) {
      existing.player_torrent = selectedPlayer;
    }
    root.app_init_defaults = existing;

    writeDefault("platform", existing.platform);
    writeDefault("device_name", existing.device_name);
    writeDefault("player_torrent", selectedPlayer);
    return Object.assign({}, existing);
  }

  var defaults = applyDefaults();

  function reportError(error, phase) {
    var normalized = C.toError(error, "ERR_LAMPA_COMPAT");
    C.dispatchCustomEvent("lampa-compat-error", {
      phase: phase || "init",
      code: normalized.code,
      message: normalized.message,
    });
    if (root.console && typeof root.console.warn === "function") {
      root.console.warn("Lampa compatibility:", normalized.message);
    }
  }

  function lampaReady() {
    return Boolean(
      root.Lampa && root.Lampa.Player && root.Lampa.Player.listener,
    );
  }

  function currentOrigin() {
    var location = root.location;
    if (!location) return "";
    if (
      typeof location.origin === "string" &&
      location.origin &&
      location.origin !== "null"
    ) {
      return location.origin;
    }
    if (typeof location.protocol !== "string" || !location.protocol) return "";
    var host = location.host || location.hostname;
    return host ? location.protocol + "//" + host : "";
  }

  function urlOrigin(value) {
    var match = /^([a-z][a-z0-9+.-]*:\/\/[^/?#]+)/i.exec(
      typeof value === "string" ? value.trim() : "",
    );
    return match ? match[1].toLowerCase() : "";
  }

  function configuredTorrServer() {
    try {
      var storage = root.Lampa && root.Lampa.Storage;
      if (
        !storage ||
        typeof storage.field !== "function" ||
        typeof storage.get !== "function"
      ) {
        return null;
      }
      return storage.get(
        storage.field("torrserver_use_link") === "two"
          ? "torrserver_url_two"
          : "torrserver_url",
      );
    } catch {
      return null;
    }
  }

  function torrServerAuthorization(url) {
    try {
      var storage = root.Lampa && root.Lampa.Storage;
      if (
        !storage ||
        typeof storage.field !== "function" ||
        typeof storage.get !== "function" ||
        !storage.field("torrserver_auth")
      ) {
        return null;
      }
      var server = configuredTorrServer();
      if (!server || urlOrigin(url) !== urlOrigin(server)) return null;
      var login = storage.get("torrserver_login");
      var password =
        typeof storage.value === "function"
          ? storage.value("torrserver_password")
          : storage.get("torrserver_password");
      if (
        login === undefined ||
        login === null ||
        password === undefined ||
        password === null
      ) {
        return null;
      }
      var bytes = new root.TextEncoder().encode(
        String(login) + ":" + String(password),
      );
      var binary = "";
      for (var i = 0; i < bytes.length; i++) {
        binary += String.fromCharCode(bytes[i]);
      }
      return "Basic " + root.btoa(binary);
    } catch {
      return null;
    }
  }

  function torrServerPlaybackUrl(url) {
    var server = configuredTorrServer();
    if (
      typeof url !== "string" ||
      !server ||
      urlOrigin(url) !== urlOrigin(server)
    ) {
      return url;
    }
    return url.replace(/([?&])preload(?=&|$)/i, "$1play");
  }

  function requestHeaders(headers, url) {
    var normalized = C.normalizeHeaders(headers);
    var names = Object.keys(normalized);
    function hasHeader(name) {
      return names.some(function (entry) {
        return entry.toLowerCase() === name.toLowerCase();
      });
    }
    var authorization = torrServerAuthorization(url);
    if (!hasHeader("Authorization") && authorization) {
      normalized.Authorization = authorization;
    }
    var userAgent = root.navigator && root.navigator.userAgent;
    if (
      !hasHeader("User-Agent") &&
      typeof userAgent === "string" &&
      userAgent
    ) {
      normalized["User-Agent"] = userAgent;
    }
    var referer = currentOrigin();
    if (!hasHeader("Referer") && referer) normalized.Referer = referer;
    return normalized;
  }

  function resolveArtwork(data, movie) {
    var candidates = [
      [data.desktopBackdrop, false],
      [movie.desktopBackdrop, false],
      [data.backdrop_path, true],
      [movie.backdrop_path, true],
      [data.background_image, false],
      [movie.background_image, false],
      [data.poster_path, true],
      [movie.poster_path, true],
      [data.img, false],
      [movie.img, false],
      [data.poster, false],
      [movie.poster, false],
      [data.thumbnail, false],
      [movie.thumbnail, false],
    ];
    for (var i = 0; i < candidates.length; i++) {
      var value = candidates[i][0];
      if (typeof value !== "string" || !value.trim()) continue;
      var source = value.trim();
      if (
        candidates[i][1] &&
        source.charAt(0) === "/" &&
        source.charAt(1) !== "/"
      ) {
        var api = root.Lampa && root.Lampa.Api;
        if (!api || typeof api.img !== "function") continue;
        try {
          source = String(api.img(source, "w1280"));
        } catch {
          continue;
        }
      }
      try {
        var absolute = new root.URL(source, root.location.href).href;
        return C.normalizeThumbnail(absolute);
      } catch {
        // Artwork is optional; an invalid higher-priority image must not block playback.
      }
    }
    return undefined;
  }

  function requestFromLampa(data) {
    if (!C.isObject(data)) {
      throw new C.PlayerError("ERR_PLAY_REQUEST", "play expects an object");
    }
    var movie = C.isObject(data.card)
      ? data.card
      : C.isObject(data.movie)
        ? data.movie
        : {};
    var timelineTime =
      data.timeline && C.isObject(data.timeline)
        ? C.finiteNumber(data.timeline.time)
        : null;
    var position = C.finiteNumber(data.position);
    var playbackUrl = torrServerPlaybackUrl(data.url);
    return C.normalizePlayRequest({
      url: playbackUrl,
      title: data.title || movie.title || movie.name || "",
      startTime:
        timelineTime !== null && timelineTime >= 0
          ? timelineTime
          : position !== null && position >= 0
            ? position
            : 0,
      headers: requestHeaders(data.headers, playbackUrl),
      subtitles: data.subtitles,
      thumbnail: resolveArtwork(data, movie),
      mode: data.mode,
    });
  }

  function notifyPlaybackError(error) {
    if (
      !root.Lampa ||
      !root.Lampa.Noty ||
      typeof root.Lampa.Noty.show !== "function"
    ) {
      return;
    }
    root.Lampa.Noty.show(C.toError(error).message, "error", 5000);
  }

  function showPlaybackError(error, phase) {
    var normalized = C.toError(error);
    reportError(normalized, phase || "player-create");
    notifyPlaybackError(normalized);
  }

  function rejectPlayback(error, phase) {
    var normalized = C.toError(error);
    showPlaybackError(normalized, phase);
    return Promise.reject(normalized);
  }

  function copyPlaylist(value) {
    return Array.isArray(value) ? value.slice() : null;
  }

  function playlistItemUrl(item) {
    if (typeof item === "string") return item;
    if (C.isObject(item) && typeof item.url === "string") return item.url;
    return "";
  }

  function explicitPlaylistIndex(data, length) {
    if (!C.isObject(data)) return null;
    var keys = ["playlist_index", "playlistIndex", "playlistPosition"];
    for (var i = 0; i < keys.length; i++) {
      var index = C.finiteNumber(data[keys[i]]);
      if (index !== null && index >= 0 && index < length && index % 1 === 0) {
        return index;
      }
    }
    return null;
  }

  function findPlaylistIndex(context, playlist) {
    if (!Array.isArray(playlist) || !playlist.length) return null;
    var explicit = explicitPlaylistIndex(context.data, playlist.length);
    if (explicit !== null) return explicit;
    var data = context.data || {};
    var urls = [data.url, context.url];
    for (var i = 0; i < urls.length; i++) {
      if (typeof urls[i] !== "string" || !urls[i]) continue;
      var expected = torrServerPlaybackUrl(urls[i]);
      for (var j = 0; j < playlist.length; j++) {
        var candidate = playlistItemUrl(playlist[j]);
        if (candidate && torrServerPlaybackUrl(candidate) === expected)
          return j;
      }
    }
    return null;
  }

  function rememberPlaylist(value) {
    var playlist = copyPlaylist(value);
    if (!playlist || disposed) return;
    if (activeContext && !activeContext.finished) {
      activeContext.playlist = playlist;
      activeContext.playlistIndex = findPlaylistIndex(activeContext, playlist);
    } else {
      // Плейлист может прийти до завершения async launch нового контекста.
      pendingPlaylist = playlist;
    }
  }

  function playlistNextEnabled() {
    try {
      var storage = root.Lampa && root.Lampa.Storage;
      if (!storage || typeof storage.field !== "function") return false;
      var value = storage.field("playlist_next");
      return value === true || value === 1 || value === "1" || value === "true";
    } catch {
      return false;
    }
  }

  function controlFailure(message) {
    var error = new C.PlayerError("ERR_LAMPA_PLAYER_CONTROL", message);
    notifyPlaybackError(error);
    return Promise.resolve();
  }

  function createVideoWrapper(name, original) {
    return function () {
      var context = activeContext;
      if (!context || context.finished || disposed) {
        return original.apply(this, arguments);
      }
      var action;
      var payload = {};
      if (name === "playpause") {
        action = context.paused === true ? "play" : "pause";
      } else if (name === "play") {
        action = "play";
      } else if (name === "pause") {
        action = "pause";
      } else if (name === "to") {
        var position = C.finiteNumber(arguments[0]);
        if (position === null || position < 0) {
          return controlFailure(
            "PlayerVideo.to ожидает неотрицательную позицию",
          );
        }
        action = "seek";
        payload.position = position;
      } else if (name === "rewind") {
        var requestedStep = C.finiteNumber(arguments[0]);
        var step = requestedStep === null ? 10 : Math.abs(requestedStep);
        var current = C.finiteNumber(context.position) || 0;
        action = "seek";
        payload.position = Math.max(0, current - step);
      } else if (name === "speed") {
        var speed = arguments[0];
        if (
          speed === undefined ||
          speed === null ||
          (typeof speed === "string" && speed.toLowerCase() === "default")
        ) {
          speed = 1;
        }
        speed = C.finiteNumber(speed);
        if (speed === null || speed <= 0) {
          return controlFailure(
            "PlayerVideo.speed ожидает положительную скорость",
          );
        }
        action = "speed";
        payload.speed = speed;
      } else if (name === "volume") {
        var volume = C.finiteNumber(arguments[0]);
        if (volume === null) {
          return controlFailure(
            "PlayerVideo.volume ожидает числовую громкость",
          );
        }
        action = "volume";
        payload.volume = Math.max(0, Math.min(1, volume));
      }
      if (!action) return original.apply(this, arguments);
      var pending;
      try {
        pending = root.LampaNativePlayer.command(action, payload);
      } catch (error) {
        pending = Promise.reject(error);
      }
      // Ошибки UI-команды не должны становиться unhandled rejection.
      return Promise.resolve(pending).catch(function (error) {
        notifyPlaybackError(error);
      });
    };
  }

  function installPlaylistGuard(player) {
    if (typeof player.playlist !== "function") return;
    if (playlistOwner !== player || player.playlist !== guardedPlaylist) {
      playlistOwner = player;
      originalPlaylist = player.playlist;
      guardedPlaylist = null;
    }
    if (player.playlist === guardedPlaylist) return;
    var original = originalPlaylist;
    guardedPlaylist = function (list) {
      rememberPlaylist(list);
      return original.apply(this, arguments);
    };
    player.playlist = guardedPlaylist;
  }

  function installControlSurface() {
    var video = root.Lampa && root.Lampa.PlayerVideo;
    if (!video || typeof video !== "object") return;
    if (videoOwner !== video) {
      videoOwner = video;
      videoOriginals = Object.create(null);
      videoWrappers = Object.create(null);
    }
    controlMethods.forEach(function (name) {
      var current = video[name];
      if (typeof current !== "function") return;
      if (current === videoWrappers[name]) return;
      videoOriginals[name] = current;
      videoWrappers[name] = createVideoWrapper(name, current);
      video[name] = videoWrappers[name];
    });
  }

  function startNative(request, data) {
    if (disposed) {
      return rejectPlayback(
        new C.PlayerError(
          "ERR_LAMPA_COMPAT_DISPOSED",
          "Lampa compatibility has been disposed",
        ),
        "player-play",
      );
    }
    var player = root.LampaNativePlayer;
    if (!player || typeof player.play !== "function") {
      return rejectPlayback(
        new C.PlayerError(
          "ERR_NATIVE_PLAYER_MISSING",
          "LampaNativePlayer is unavailable",
        ),
        "player-play",
      );
    }
    var playlist = copyPlaylist(data.playlist);
    if (!playlist && pendingPlaylist) playlist = pendingPlaylist;
    pendingPlaylist = null;
    var context = {
      data: data,
      card: data.card || data.movie || null,
      movie: data.card || data.movie || null,
      url: request.url,
      title: request.title,
      position: request.startTime,
      duration: null,
      paused: undefined,
      playing: undefined,
      state: "starting",
      playlist: playlist,
      playlistIndex: null,
      sessionId: null,
      lastResumeEvent: 0,
      advancing: false,
    };
    context.playlistIndex = findPlaylistIndex(context, playlist);
    activeContext = context;
    installControlSurface();
    var pending;
    try {
      pending = player.play(request, {
        data: data,
        onSession: function (sessionId) {
          if (disposed) return;
          context.sessionId = sessionId;
          if (!context.playlist && pendingPlaylist) {
            context.playlist = pendingPlaylist;
            context.playlistIndex = findPlaylistIndex(
              context,
              context.playlist,
            );
            pendingPlaylist = null;
          }
          contexts.set(sessionId, context);
          if (contexts.size > 20) {
            contexts.delete(contexts.keys().next().value);
          }
        },
        onStop: onNativeStopped,
      });
    } catch (error) {
      if (activeContext === context) activeContext = null;
      return rejectPlayback(error, "player-play");
    }
    return Promise.resolve(pending).catch(function (error) {
      if (activeContext === context && !context.sessionId) activeContext = null;
      if (!disposed && !context.finished) notifyPlaybackError(error);
      throw error;
    });
  }

  function onCreate(event) {
    if (!event) return;
    var canAbort = typeof event.abort === "function";
    if (canAbort) {
      try {
        // Abort before validation or any asynchronous native work. Lampa checks
        // this flag before its original HTML5 implementation can create video.
        event.abort();
      } catch (error) {
        showPlaybackError(error, "player-create-abort");
        return;
      }
    }

    var request;
    try {
      request = requestFromLampa(event.data);
    } catch (error) {
      showPlaybackError(error, "player-create");
      return;
    }
    if (!canAbort) {
      showPlaybackError(
        new C.PlayerError(
          "ERR_PLAYER_ABORT_UNAVAILABLE",
          "Lampa.Player.create did not provide an abort callback",
        ),
        "player-create",
      );
      return;
    }
    if (disposed) {
      showPlaybackError(
        new C.PlayerError(
          "ERR_LAMPA_COMPAT_DISPOSED",
          "Lampa compatibility has been disposed",
        ),
        "player-create",
      );
      return;
    }
    startNative(request, event.data).catch(function () {
      // The native player and Noty have already reported the failure.
    });
  }

  function guardedLampaPlay(data) {
    var request;
    try {
      request = requestFromLampa(data);
    } catch (error) {
      return rejectPlayback(error, "player-play");
    }
    return startNative(request, data);
  }

  function contextFor(detail) {
    return detail && contexts.get(detail.sessionId);
  }

  function playbackValues(context, detail) {
    detail = detail || {};
    var paused;
    if (typeof detail.paused === "boolean") {
      paused = detail.paused;
    } else if (typeof detail.playing === "boolean") {
      paused = !detail.playing;
    } else if (detail.state === "playing") {
      paused = false;
    } else if (
      detail.state === "paused" ||
      detail.state === "ended" ||
      detail.state === "stopped" ||
      detail.state === "error"
    ) {
      paused = true;
    } else {
      paused = context && context.paused;
    }
    var playing;
    if (typeof detail.playing === "boolean") {
      playing = detail.playing;
    } else if (typeof paused === "boolean") {
      playing = !paused;
    } else {
      playing = context && context.playing;
    }
    var state =
      typeof detail.state === "string" && detail.state
        ? detail.state
        : typeof paused === "boolean"
          ? paused
            ? "paused"
            : "playing"
          : context && context.state;
    return { paused: paused, playing: playing, state: state };
  }

  function applyPlaybackDetail(context, detail) {
    var values = playbackValues(context, detail);
    var changed =
      values.paused !== context.paused ||
      values.playing !== context.playing ||
      values.state !== context.state;
    var position = C.finiteNumber(detail && detail.currentTime);
    var duration = C.finiteNumber(detail && detail.duration);
    if (position !== null) context.position = position;
    if (duration !== null) context.duration = duration;
    context.paused = values.paused;
    context.playing = values.playing;
    context.state = values.state;
    return changed;
  }

  function resumePayload(context, detail, type, extra) {
    var values = playbackValues(context, detail);
    var position =
      detail && C.finiteNumber(detail.currentTime) !== null
        ? Number(detail.currentTime)
        : context && context.position;
    var duration =
      detail && C.finiteNumber(detail.duration) !== null
        ? Number(detail.duration)
        : context && context.duration;
    var payload = Object.assign(
      {
        type: type,
        card: context && context.card,
        movie: context && context.movie,
        data: context && context.data,
        url: (context && context.url) || (detail && detail.url),
        title: (context && context.title) || (detail && detail.title),
        position: position,
        duration: duration,
        paused: values.paused,
        playing: values.playing,
        state: values.state,
        sessionId:
          (detail && detail.sessionId) || (context && context.sessionId),
        backend: detail && detail.backend,
      },
      extra || {},
    );
    if (context) {
      context.position = payload.position;
      context.duration = payload.duration;
      context.paused = payload.paused;
      context.playing = payload.playing;
      context.state = payload.state;
      if (payload.sessionId) context.sessionId = payload.sessionId;
    }
    return payload;
  }

  function sendResume(context, detail, type, extra) {
    var payload = resumePayload(context, detail, type, extra);
    C.sendLampa(root.Lampa.Listener, "card", payload);
    C.dispatchCustomEvent("lampa-card-resume", payload);
    return payload;
  }

  function onNativeReady(detail) {
    installControlSurface();
    var context = contextFor(detail);
    if (context) sendResume(context, detail, "resume", { status: "ready" });
  }

  function onNativeTimeupdate(detail) {
    var context = contextFor(detail);
    if (!context) return;
    var changed = applyPlaybackDetail(context, detail);
    var now = Date.now();
    // Смена pause/play/buffering важнее периодического throttle.
    if (!changed && now - context.lastResumeEvent < resumeInterval) return;
    context.lastResumeEvent = now;
    sendResume(context, detail, "resume:update");
  }

  function playNextFromPlaylist(context) {
    if (disposed || !context || context.advancing || !playlistNextEnabled()) {
      return;
    }
    var playlist = context.playlist;
    if (!Array.isArray(playlist) || !playlist.length) return;
    var index =
      context.playlistIndex !== null && context.playlistIndex !== undefined
        ? context.playlistIndex
        : findPlaylistIndex(context, playlist);
    if (index === null || index < 0 || index + 1 >= playlist.length) return;
    var nextItem = playlist[index + 1];
    var nextUrl = playlistItemUrl(nextItem);
    if (!nextUrl) return;

    // Защищаемся от повторного ended и не вызываем оригинальный HTML5 play.
    context.advancing = true;
    var data = context.data || {};
    var nextData = C.isObject(nextItem) ? Object.assign({}, nextItem) : {};
    ["card", "movie", "title", "headers", "subtitles"].forEach(function (key) {
      if (nextData[key] === undefined && data[key] !== undefined) {
        nextData[key] = data[key];
      }
    });
    var nextTimeline = C.isObject(nextData.timeline)
      ? nextData.timeline
      : C.isObject(data.timeline)
        ? data.timeline
        : {};
    var timelineTime = C.isObject(nextData.timeline)
      ? C.finiteNumber(nextData.timeline.time)
      : null;
    if (timelineTime === null || timelineTime < 0) timelineTime = 0;
    var timeline = Object.assign({}, nextTimeline);
    timeline.time = timelineTime;
    nextData.url = nextUrl;
    nextData.timeline = timeline;
    nextData.position = timelineTime;
    nextData.startTime = timelineTime;
    nextData.playlist = playlist;
    nextData.playlist_index = index + 1;
    var lampa = root.Lampa;
    if (!lampa || !lampa.Player || typeof lampa.Player.play !== "function") {
      notifyPlaybackError(
        new C.PlayerError(
          "ERR_LAMPA_PLAYER_MISSING",
          "Lampa.Player недоступен для следующего элемента",
        ),
      );
      return;
    }
    installGuard();
    if (lampa.Player.play !== guardedPlay) {
      notifyPlaybackError(
        new C.PlayerError(
          "ERR_LAMPA_PLAY_GUARD",
          "Следующий элемент требует guarded Lampa.Player.play",
        ),
      );
      return;
    }
    try {
      var pending = lampa.Player.play(nextData);
      Promise.resolve(pending).catch(function () {
        // Guard уже показал ошибку; повторное уведомление не требуется.
      });
    } catch (error) {
      notifyPlaybackError(error);
    }
  }

  function onNativeEnded(detail) {
    var context = contextFor(detail);
    if (!context || context.finished) return;
    finishContext(detail, { reason: "ended" });
    playNextFromPlaylist(context);
  }

  function finishContext(detail, extra) {
    var context = contextFor(detail);
    if (!context || context.finished) return;
    contexts.delete(detail.sessionId);
    context.finished = true;
    if (activeContext === context) activeContext = null;
    var reason = (extra && extra.reason) || "stopped";
    var terminalState =
      reason === "ended" || reason === "error" ? reason : "stopped";
    sendResume(
      context,
      detail,
      "resume:end",
      Object.assign({}, extra, { paused: true, state: terminalState }),
    );
  }

  function onNativeStopped(detail) {
    finishContext(detail, { reason: "stopped" });
  }

  function onNativeError(detail) {
    var context = contextFor(detail);
    if (!context) return;
    if (detail.fatal === false) return;
    finishContext(detail, {
      reason: "error",
      code: detail.code,
      message: detail.message,
    });
    notifyPlaybackError(detail.error || detail.message);
  }

  function installGuard() {
    var lampaPlayer = root.Lampa && root.Lampa.Player;
    if (!lampaPlayer || !lampaPlayer.listener) return false;
    installPlaylistGuard(lampaPlayer);
    installControlSurface();
    if (guardedPlayer !== lampaPlayer) {
      if (unsubscribeCreate) unsubscribeCreate();
      guardedPlayer = lampaPlayer;
      guardedPlay = null;
      unsubscribeCreate = C.subscribe(lampaPlayer.listener, "create", onCreate);
    }
    if (
      typeof lampaPlayer.play === "function" &&
      lampaPlayer.play !== guardedPlay
    ) {
      guardedPlay = guardedLampaPlay;
      lampaPlayer.play = guardedPlay;
    }
    return true;
  }

  function install() {
    if (disposed || !lampaReady()) return false;
    installGuard();
    // Повторный init на новом объекте Lampa обновляет guard и UI-обёртки,
    // но не дублирует native-подписки.
    if (initialized) return true;
    var player = root.LampaNativePlayer;
    if (!player || typeof player.play !== "function") {
      reportError(
        new C.PlayerError(
          "ERR_NATIVE_PLAYER_MISSING",
          "LampaNativePlayer is unavailable",
        ),
        "install",
      );
      return false;
    }
    try {
      if (configured.mode !== undefined) player.setMode(configured.mode);
    } catch (error) {
      reportError(error, "mode");
    }
    nativeUnsubscribers = [
      player.on("ready", onNativeReady),
      player.on("timeupdate", onNativeTimeupdate),
      player.on("ended", onNativeEnded),
      player.on("error", onNativeError),
    ];
    installControlSurface();
    initialized = true;
    if (pollTimer) root.clearTimeout(pollTimer);
    pollTimer = null;
    C.dispatchCustomEvent("lampa-compat-ready", {
      platform: defaults.platform,
      defaults: Object.assign({}, defaults),
    });
    return true;
  }

  function scheduleInstall() {
    if (initialized || disposed) return;
    if (lampaReady()) {
      installGuard();
      if (install()) return;
    }
    if (Date.now() >= deadline) {
      reportError(
        new C.PlayerError(
          "ERR_LAMPA_READY_TIMEOUT",
          "window.Lampa did not appear in time",
        ),
        "wait-for-lampa",
      );
      return;
    }
    pollTimer = root.setTimeout(scheduleInstall, pollInterval);
  }

  function destroy() {
    if (disposed) return;
    disposed = true;
    if (pollTimer) root.clearTimeout(pollTimer);
    pollTimer = null;
    // Keep the create guard and wrapped play function after disposal so late
    // calls fail closed instead of falling through to Lampa's HTML5 player.
    nativeUnsubscribers.forEach(function (unsubscribe) {
      unsubscribe();
    });
    nativeUnsubscribers = [];
    contexts.clear();
    activeContext = null;
    pendingPlaylist = null;
  }

  var api = {
    __lampaCompatInit: true,
    requestFromLampa: requestFromLampa,
    init: install,
    destroy: destroy,
    defaults: function () {
      return Object.assign({}, defaults);
    },
  };
  root.LampaCompatInitializer = api;
  // Windows supplies the genuine Lampa PlayerVideo tube instead of aborting
  // Player.play. Android retains its existing native activity integration.
  if (!root.__LAMPA_WINDOWS_TUBE__) scheduleInstall();
})(typeof window !== "undefined" ? window : globalThis);
