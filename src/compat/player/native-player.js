(function (root) {
  "use strict";

  if (root.LampaNativePlayer && root.LampaNativePlayer.__lampaNativePlayer) {
    return;
  }
  if (!root.LampaPlayerCompat) {
    throw new Error("LampaPlayerCompat contract must be loaded first");
  }

  var C = root.LampaPlayerCompat;
  var configured = C.readOptions(root);
  var options = {
    mode: "native",
    invokeTimeout: 10000,
    commandTimeout: 10000,
    statusTimeout: 5000,
    readyTimeout: 180000,
  };
  Object.keys(options).forEach(function (key) {
    if (key === "mode") {
      options.mode = C.normalizeMode(configured.mode, "native");
    } else if (C.finiteNumber(configured[key]) > 0) {
      options[key] = Number(configured[key]);
    }
  });

  var bus = C.createEventBus(root.EventTarget);
  var current = null;
  var sessionCounter = 0;
  var invokeQueue = Promise.resolve();
  var commandQueue = Promise.resolve();
  var launchQueue = Promise.resolve();
  var pendingLaunches = new Map();
  var disposed = false;
  var tauriUnsubscribe = null;
  var tauriListenInFlight = null;
  var tauriListenSource = null;
  var lastCapabilities = null;

  function getInvoke() {
    var tauri = root.__TAURI__;
    return tauri && tauri.core && typeof tauri.core.invoke === "function"
      ? tauri.core.invoke.bind(tauri.core)
      : null;
  }

  function getListen() {
    var tauri = root.__TAURI__;
    if (!tauri) return null;
    if (tauri.event && typeof tauri.event.listen === "function") {
      return tauri.event.listen.bind(tauri.event);
    }
    if (tauri.core && typeof tauri.core.listen === "function") {
      return tauri.core.listen.bind(tauri.core);
    }
    if (typeof tauri.listen === "function") return tauri.listen.bind(tauri);
    return null;
  }

  function enqueueInvoke(task) {
    var result = invokeQueue.then(task);
    invokeQueue = result.catch(function () {});
    return result;
  }

  function nativeInvoke(command, payload, timeout, code, label, immediate) {
    var invoke = getInvoke();
    if (!invoke) {
      return Promise.reject(
        new C.PlayerError(
          "ERR_NATIVE_UNAVAILABLE",
          "Tauri invoke is unavailable",
        ),
      );
    }
    var task = function () {
      var promise;
      try {
        promise = invoke(command, {
          request: payload === undefined ? null : payload,
        });
      } catch (error) {
        promise = Promise.reject(error);
      }
      return C.withTimeout(promise, timeout, code, label);
    };
    return immediate ? task() : enqueueInvoke(task);
  }

  function ensureTauriListener() {
    if (disposed || tauriUnsubscribe || tauriListenInFlight) {
      return tauriListenInFlight || Promise.resolve(tauriUnsubscribe);
    }
    var listen = getListen();
    if (!listen || tauriListenSource === root.__TAURI__) {
      return Promise.resolve(null);
    }
    tauriListenSource = root.__TAURI__;
    var pending;
    try {
      pending = listen("native-player-event", handleTauriEvent);
    } catch (error) {
      tauriListenSource = null;
      return Promise.reject(error);
    }
    tauriListenInFlight = Promise.resolve(pending)
      .then(function (unsubscribe) {
        tauriListenInFlight = null;
        if (disposed) {
          if (typeof unsubscribe === "function") unsubscribe();
          return null;
        }
        tauriUnsubscribe =
          typeof unsubscribe === "function" ? unsubscribe : null;
        return tauriUnsubscribe;
      })
      .catch(function (error) {
        tauriListenInFlight = null;
        tauriListenSource = null;
        throw error;
      });
    return tauriListenInFlight;
  }

  function queueEarlyNativeEvent(session, type, data, sessionId) {
    if (!session.pendingNativeEvents) session.pendingNativeEvents = [];
    // Bound memory if a broken backend streams metadata for a long launch.
    // Initial subtitle/tracks events are queued first and remain preserved.
    if (session.pendingNativeEvents.length >= 256) return;
    session.pendingNativeEvents.push({
      type: type,
      data: data,
      sessionId: sessionId,
    });
  }

  function flushEarlyNativeEvents(session) {
    var events = session.pendingNativeEvents || [];
    session.pendingNativeEvents = [];
    events.forEach(function (entry) {
      if (!isCurrent(session)) return;
      if (
        entry.sessionId !== undefined &&
        entry.sessionId !== session.nativeId &&
        entry.sessionId !== session.id
      ) {
        return;
      }
      handleNativeEvent(session, entry.type, entry.data);
    });
  }

  function playbackData(data) {
    var source = C.isObject(data) ? data : {};
    var normalized = Object.assign({}, source);
    // Android присылает camelCase; сохраняем исходный payload и добавляем
    // snakeCase-алиасы для общего контракта.
    if (
      source.positionMs !== undefined &&
      normalized.position_ms === undefined
    ) {
      normalized.position_ms = source.positionMs;
    }
    if (
      source.durationMs !== undefined &&
      normalized.duration_ms === undefined
    ) {
      normalized.duration_ms = source.durationMs;
    }
    return C.playbackData(normalized);
  }

  function handleTauriEvent(event) {
    if (disposed) return;
    var normalized = C.normalizeNativeEvent(event);
    var type = normalized.type.toLowerCase();
    if (type === "subs") type = "subtitle";
    if (type === "time_update" || type === "state") type = "timeupdate";
    if (type === "duration") type = "durationchange";
    var released = type === "released";
    if (!released && C.EVENTS.indexOf(type) === -1) return;

    var session = current;
    if (!session || session.backend !== "native" || session.invalidated) return;
    if (normalized.sessionId !== undefined) {
      if (session.nativeId !== undefined) {
        if (
          normalized.sessionId !== session.nativeId &&
          normalized.sessionId !== session.id
        ) {
          return;
        }
      } else if (normalized.sessionId !== session.id) {
        // prepare() can emit subtitle/tracks before native_player_play returns
        // its android-N id. Keep the envelope until the response tells us which
        // generation it belongs to; stale generations are discarded on flush.
        queueEarlyNativeEvent(
          session,
          type,
          normalized.data,
          normalized.sessionId,
        );
        return;
      }
    }
    handleNativeEvent(session, type, normalized.data);
  }

  function eventBase(session, data) {
    return Object.assign({}, data || {}, {
      sessionId: session.id,
      backend: session.backend,
      mode: session.mode,
    });
  }

  function emit(session, name, data) {
    if (disposed || !session || session.invalidated) return;
    var detail = eventBase(session, data);
    bus.emit(name, detail);
    C.dispatchCustomEvent("lampa-native-player:" + name, detail);
  }

  function updatePosition(session, data, deferDuration) {
    var currentTime = C.finiteNumber(data.currentTime);
    var duration = C.finiteNumber(data.duration);
    if (currentTime !== null && currentTime >= 0) {
      session.lastPosition = currentTime;
    }
    if (!deferDuration && duration !== null && duration >= 0) {
      session.duration = duration;
    }
    if (typeof data.paused === "boolean") session.paused = data.paused;
    else if (typeof data.playing === "boolean") session.paused = !data.playing;
  }

  function updateDuration(session, data) {
    var next = C.finiteNumber(data.duration);
    if (next === null || next < 0 || next === session.duration) return false;
    session.duration = next;
    emit(session, "durationchange", playbackData(data));
    return true;
  }

  function clearReadyTimer(session) {
    if (!session.readyTimer) return;
    root.clearTimeout(session.readyTimer);
    session.readyTimer = null;
  }

  function markNativeReady(session, data, implicit) {
    if (
      session.invalidated ||
      session.backend !== "native" ||
      session.readyEmitted ||
      session.state === "ended" ||
      session.state === "error" ||
      (implicit &&
        typeof data.state === "string" &&
        data.state &&
        ["ready", "playing", "paused"].indexOf(data.state) === -1)
    ) {
      return;
    }
    clearReadyTimer(session);
    session.readyEmitted = true;
    if (typeof data.state === "string" && data.state) {
      session.state = data.state;
    } else if (typeof data.paused === "boolean") {
      session.state = data.paused ? "paused" : "playing";
    } else if (typeof data.playing === "boolean") {
      session.state = data.playing ? "playing" : "paused";
    } else {
      session.state = "ready";
    }
    emit(
      session,
      "ready",
      Object.assign(playbackData(data), { implicit: implicit }),
    );
  }

  function emitEnded(session, data) {
    if (session.endedEmitted || session.state === "error") return;
    clearReadyTimer(session);
    var duration = C.finiteNumber(data.duration);
    if (duration !== null && duration >= 0) {
      session.lastPosition = duration;
    }
    session.state = "ended";
    session.paused = true;
    session.endedEmitted = true;
    emit(
      session,
      "ended",
      Object.assign({}, data, { currentTime: session.lastPosition }),
    );
  }

  function armNativeReady(session) {
    clearReadyTimer(session);
    session.readyTimer = root.setTimeout(function () {
      session.readyTimer = null;
      if (!isCurrent(session) || session.readyEmitted) return;
      handleNativeFailure(
        session,
        new C.PlayerError(
          "ERR_NATIVE_READY_TIMEOUT",
          "Native player did not become ready in time",
        ),
      );
    }, options.readyTimeout);
  }

  function errorDetail(error, recovered, extra) {
    var normalized = C.toError(error);
    return Object.assign(
      {
        code: normalized.code,
        message: normalized.message,
        error: normalized,
        recovered: Boolean(recovered),
      },
      extra || {},
    );
  }

  function emitError(session, error, recovered, extra) {
    var normalized = C.toError(error);
    if (!recovered && session.finalErrorEmitted) return;
    if (!recovered) session.finalErrorEmitted = true;
    session.lastError = normalized;
    emit(session, "error", errorDetail(normalized, recovered, extra));
  }

  function fail(session, error, emitFailure) {
    if (!isCurrent(session)) {
      throw new C.PlayerError(
        "ERR_STALE_SESSION",
        "Player session is no longer active",
      );
    }
    clearReadyTimer(session);
    session.state = "error";
    session.paused = true;
    var normalized = C.toError(error);
    if (emitFailure !== false) emitError(session, normalized, false);
    throw normalized;
  }

  function handleNativeEvent(session, type, rawData) {
    if (type === "released") {
      if (!isCurrent(session)) return;
      // Back/finish is a terminal native event. Clear current before notifying
      // integration code so the same URL can immediately start a new session.
      current = null;
      invalidate(session);
      return;
    }
    var data = playbackData(rawData);
    if (type === "error") {
      var reason =
        data.error !== undefined
          ? data.error
          : data.code || data.error_code
            ? data
            : data.message || data;
      if (data.fatal === false) {
        if (isCurrent(session) && session.state !== "error" && session.state !== "ended") {
          emit(session, "error", errorDetail(reason, false, { fatal: false }));
        }
      } else {
        handleNativeFailure(session, reason);
      }
      return;
    }
    if (type === "ended") {
      emitEnded(session, data);
      return;
    }
    if (session.state === "ended" || session.state === "error") return;
    if (type === "ready") {
      updatePosition(session, data);
      markNativeReady(session, data, false);
      return;
    }
    if (type === "timeupdate") {
      updatePosition(session, data, true);
      updateDuration(session, data);
      markNativeReady(session, data, true);
      if (typeof data.state === "string" && data.state) {
        session.state = data.state;
      } else if (typeof data.paused === "boolean") {
        session.state = data.paused ? "paused" : "playing";
      } else if (typeof data.playing === "boolean") {
        session.state = data.playing ? "playing" : "paused";
      }
      if (session.state === "ended") emitEnded(session, data);
      emit(session, "timeupdate", data);
      return;
    }
    if (type === "durationchange") {
      updatePosition(session, data, true);
      markNativeReady(session, data, true);
      updateDuration(session, data);
      return;
    }
    if (type === "fullscreen") {
      var fullscreen =
        typeof data.fullscreen === "boolean" ? data.fullscreen : data.enabled;
      if (typeof fullscreen === "boolean") {
        session.fullscreen = fullscreen;
        data.fullscreen = fullscreen;
      }
      emit(session, "fullscreen", data);
      return;
    }
    if (type === "tracks") {
      var tracks = C.normalizeTracks(
        data.tracks !== undefined ? data.tracks : data,
      );
      emit(session, "tracks", {
        tracks: tracks,
        audio: C.normalizeTracks(data.audio),
        subtitles: C.normalizeTracks(data.subtitles),
      });
      return;
    }
    if (type === "subtitle") {
      var subtitles = C.normalizeTracks(
        data.subtitles !== undefined
          ? data.subtitles
          : data.subs !== undefined
            ? data.subs
            : data.tracks,
      );
      emit(session, "subtitle", {
        subtitles: subtitles,
        track: data.track,
        url: data.url,
        index: data.index,
        enabled: data.enabled,
      });
    }
  }

  function isCurrent(session) {
    return !disposed && current === session && !session.invalidated;
  }

  async function queryCapabilities() {
    ensureTauriListener().catch(function () {});
    var invoke = getInvoke();
    if (!invoke) {
      lastCapabilities = C.normalizeCapabilities({
        available: false,
        supported: false,
        source: "unavailable",
        reason: "Tauri invoke is unavailable",
      });
      return lastCapabilities;
    }
    try {
      var raw = await nativeInvoke(
        "native_player_capabilities",
        undefined,
        options.invokeTimeout,
        "ERR_NATIVE_CAPABILITIES_TIMEOUT",
        "native_player_capabilities",
      );
      lastCapabilities = C.normalizeCapabilities(raw);
    } catch (error) {
      lastCapabilities = C.normalizeCapabilities({
        available: false,
        supported: false,
        source: "error",
        reason: C.toError(error).message,
      });
    }
    return lastCapabilities;
  }

  function nativeStatusData(raw) {
    if (!C.isObject(raw)) return {};
    if (C.isObject(raw.status)) return playbackData(raw.status);
    if (C.isObject(raw.data)) return playbackData(raw.data);
    return playbackData(raw);
  }

  function applyNativeStatus(session, raw) {
    var data = nativeStatusData(raw);
    updatePosition(session, data);
    if (
      session.state !== "ended" &&
      session.state !== "error" &&
      typeof data.state === "string" &&
      data.state
    ) {
      session.state = data.state;
    }
    if (typeof data.fullscreen === "boolean")
      session.fullscreen = data.fullscreen;
    var playbackId =
      C.isObject(raw) &&
      (raw.sessionId || raw.playbackId || raw.session_id || raw.playback_id);
    if (playbackId !== undefined && !session.nativeId)
      session.nativeId = playbackId;
    return data;
  }

  function waitForNativeLaunch(session) {
    if (session.nativeId !== undefined) return Promise.resolve();
    var launch = pendingLaunches.get(session.fingerprint);
    return launch ? launch.catch(function () {}) : Promise.resolve();
  }

  function stopNative(session, bestEffort) {
    var invoke = getInvoke();
    if (!invoke || session.backend !== "native") return Promise.resolve();
    var sessionId = session.nativeId;
    return nativeInvoke(
      "native_player_command",
      {
        action: "stop",
        payload: {},
        sessionId: sessionId,
        requestId: session.id,
      },
      options.commandTimeout,
      "ERR_NATIVE_COMMAND_TIMEOUT",
      "native_player_command(stop)",
      true,
    ).catch(function (error) {
      if (bestEffort) return null;
      throw error;
    });
  }

  function handleNativeFailure(session, reason) {
    if (
      !isCurrent(session) ||
      session.state === "ended" ||
      session.finalErrorEmitted
    ) {
      return;
    }
    clearReadyTimer(session);
    session.state = "error";
    session.paused = true;
    emitError(session, reason, false);
    // A terminal backend failure or ready timeout must release the native
    // window, outstanding HTTP requests and decoder, even if Lampa never stops.
    void stopNative(session, true);
  }

  function invalidate(session) {
    if (!session || session.invalidated) return;
    notifyStopped(session);
    session.invalidated = true;
    session.pendingNativeEvents = [];
    clearReadyTimer(session);
    session.state = "stopped";
    session.paused = true;
  }

  async function stopPrevious() {
    var previous = current;
    if (!previous) return;
    current = null;
    invalidate(previous);
    if (previous.backend === "native") {
      await stopNative(previous, true);
    }
  }

  function notifyStopped(session) {
    if (
      session.stopNotified ||
      session.state === "ended" ||
      session.state === "error"
    )
      return;
    session.stopNotified = true;
    if (
      session.integration &&
      typeof session.integration.onStop === "function"
    ) {
      session.integration.onStop(
        eventBase(session, {
          currentTime: session.lastPosition,
          duration: session.duration,
        }),
      );
    }
  }

  async function startSession(request, fingerprint, integration) {
    if (disposed) {
      throw new C.PlayerError(
        "ERR_PLAYER_DISPOSED",
        "Player has been disposed",
      );
    }
    await stopPrevious();
    if (disposed) {
      throw new C.PlayerError(
        "ERR_PLAYER_DISPOSED",
        "Player has been disposed",
      );
    }

    var session = {
      id: "lampa-native-" + Date.now() + "-" + ++sessionCounter,
      nativeId: undefined,
      fingerprint: fingerprint,
      request: request,
      integration: integration,
      mode: request.mode || options.mode,
      backend: "none",
      state: "starting",
      paused: false,
      readyEmitted: false,
      endedEmitted: false,
      finalErrorEmitted: false,
      lastPosition: request.startTime,
      duration: null,
      fullscreen: request.fullscreen === true,
      invalidated: false,
      pendingNativeEvents: [],
    };
    current = session;
    if (integration && typeof integration.onSession === "function") {
      integration.onSession(session.id);
    }

    var capabilities = await queryCapabilities();
    if (!isCurrent(session)) {
      throw new C.PlayerError(
        "ERR_STALE_SESSION",
        "Player session is no longer active",
      );
    }
    if (!capabilities.available || !capabilities.supported) {
      fail(
        session,
        new C.PlayerError(
          capabilities.available
            ? "ERR_NATIVE_UNSUPPORTED"
            : "ERR_NATIVE_UNAVAILABLE",
          capabilities.reason || "Native player is unavailable or unsupported",
        ),
      );
    }

    session.backend = "native";
    var payload = {
      requestId: session.id,
      url: request.url,
      title: request.title,
      startTime: request.startTime,
      headers: request.headers,
      subtitles: request.subtitles,
      audio_track: request.audio_track,
      subtitle_track: request.subtitle_track,
      volume: request.volume,
      rate: request.rate,
      autoplay: request.autoplay,
      muted: request.muted,
      fullscreen: request.fullscreen,
      rect: request.rect,
      window_label: request.window_label,
    };
    if (request.thumbnail !== undefined) {
      payload.thumbnail = request.thumbnail;
    }
    var result;
    try {
      result = await nativeInvoke(
        "native_player_play",
        payload,
        options.invokeTimeout,
        "ERR_NATIVE_PLAY_TIMEOUT",
        "native_player_play",
      );
    } catch (error) {
      if (!isCurrent(session)) {
        throw new C.PlayerError(
          "ERR_STALE_SESSION",
          "Player session is no longer active",
        );
      }
      fail(session, error);
    }
    if (C.isObject(result)) {
      var playbackId =
        result.sessionId ||
        result.playbackId ||
        result.session_id ||
        result.playback_id;
      if (playbackId !== undefined) session.nativeId = playbackId;
    }
    if (!isCurrent(session)) {
      throw new C.PlayerError(
        "ERR_STALE_SESSION",
        "Player session is no longer active",
      );
    }
    var status = nativeStatusData(result);
    applyNativeStatus(session, result);
    flushEarlyNativeEvents(session);
    if (!isCurrent(session)) {
      throw new C.PlayerError(
        "ERR_STALE_SESSION",
        "Player session is no longer active",
      );
    }
    if (["ready", "playing", "paused"].indexOf(session.state) !== -1) {
      markNativeReady(session, status, false);
    } else {
      armNativeReady(session);
    }
    return snapshot(session);
  }

  function snapshot(session) {
    if (!session) {
      return {
        sessionId: null,
        backend: "none",
        state: "idle",
        mode: options.mode,
        requestedMode: options.mode,
        url: "",
        title: "",
        currentTime: 0,
        duration: null,
        paused: true,
        fullscreen: false,
        ready: false,
      };
    }
    return {
      sessionId: session.id,
      nativeId: session.nativeId,
      backend: session.backend,
      state: session.state,
      mode: options.mode,
      requestedMode: session.mode,
      url: session.request.url,
      title: session.request.title,
      currentTime: session.lastPosition || 0,
      duration: session.duration,
      paused: session.paused,
      fullscreen: session.fullscreen,
      ready: session.readyEmitted,
      stale: false,
    };
  }

  function play(request, integration) {
    var normalized;
    try {
      normalized = C.normalizePlayRequest(request);
    } catch (error) {
      return Promise.reject(error);
    }
    if (disposed) {
      return Promise.reject(
        new C.PlayerError("ERR_PLAYER_DISPOSED", "Player has been disposed"),
      );
    }
    var fingerprint = C.requestFingerprint(normalized);
    if (pendingLaunches.has(fingerprint))
      return pendingLaunches.get(fingerprint);

    var requestedMode = normalized.mode || options.mode;
    if (
      current &&
      !current.invalidated &&
      current.fingerprint === fingerprint &&
      current.mode === requestedMode &&
      ["starting", "ready", "playing", "paused"].indexOf(current.state) !== -1
    ) {
      return Promise.resolve(snapshot(current));
    }

    var pending = launchQueue.then(function () {
      return startSession(normalized, fingerprint, integration);
    });
    launchQueue = pending.catch(function () {});
    pendingLaunches.set(fingerprint, pending);
    function cleanup() {
      if (pendingLaunches.get(fingerprint) === pending) {
        pendingLaunches.delete(fingerprint);
      }
    }
    pending.then(cleanup, cleanup);
    return pending;
  }

  function command(action, payload) {
    var normalized;
    try {
      normalized = C.normalizeCommand(action, payload);
    } catch (error) {
      return Promise.reject(error);
    }
    if (disposed) {
      return Promise.reject(
        new C.PlayerError("ERR_PLAYER_DISPOSED", "Player has been disposed"),
      );
    }
    var session = current;
    if (normalized.action === "stop") {
      if (!session || session.invalidated) {
        return Promise.resolve({
          action: "stop",
          stopped: true,
          backend: "none",
        });
      }
      var backend = session.backend;
      current = null;
      invalidate(session);
      var stopping = (
        backend === "native" ? stopNative(session) : Promise.resolve()
      ).then(function () {
        return {
          action: "stop",
          stopped: true,
          backend: backend,
          sessionId: session.id,
        };
      });
      commandQueue = stopping.catch(function () {});
      return stopping;
    }
    if (!session || session.invalidated) {
      return Promise.reject(
        new C.PlayerError(
          "ERR_NO_SESSION",
          "There is no active player session",
        ),
      );
    }
    var launchCommand =
      session.state === "starting" &&
      (normalized.action === "play" || normalized.action === "pause");
    if (session.state === "starting" && !launchCommand) {
      return Promise.reject(
        new C.PlayerError("ERR_PLAYER_BUSY", "Player is still starting"),
      );
    }
    if (["ended", "error", "stopped"].indexOf(session.state) !== -1) {
      return Promise.reject(
        new C.PlayerError(
          "ERR_NO_SESSION",
          "There is no active player session",
        ),
      );
    }

    var expectedBackend = launchCommand ? "native" : session.backend;
    var pending = commandQueue.then(async function () {
      if (launchCommand && session.nativeId === undefined) {
        await waitForNativeLaunch(session);
      }
      if (!isCurrent(session) || session.backend !== expectedBackend) {
        throw new C.PlayerError(
          "ERR_STALE_COMMAND",
          "Player session changed before the command ran",
        );
      }
      if (expectedBackend === "native") {
        ensureTauriListener().catch(function () {});
        var result = await nativeInvoke(
          "native_player_command",
          {
            action: normalized.action,
            payload: normalized.payload,
            sessionId: session.nativeId,
          },
          options.commandTimeout,
          "ERR_NATIVE_COMMAND_TIMEOUT",
          "native_player_command(" + normalized.action + ")",
        );
        applyNativeStatus(session, result);
        if (
          normalized.action === "fullscreen" &&
          session.fullscreen !== normalized.payload.fullscreen
        ) {
          session.fullscreen = normalized.payload.fullscreen;
          emit(session, "fullscreen", {
            fullscreen: session.fullscreen,
            source: "command",
          });
        }
        if (normalized.action === "subtitle") {
          emit(
            session,
            "subtitle",
            Object.assign({ source: "command" }, normalized.payload),
          );
        }
        return {
          action: normalized.action,
          payload: normalized.payload,
          backend: "native",
          sessionId: session.id,
          result: result,
        };
      }
      throw new C.PlayerError(
        "ERR_NATIVE_UNAVAILABLE",
        "The active session has no native backend",
      );
    });
    commandQueue = pending.catch(function () {});
    return pending.catch(function (error) {
      if (
        isCurrent(session) &&
        expectedBackend === "native" &&
        error.code !== "ERR_STALE_COMMAND"
      ) {
        session.lastError = C.toError(error);
        if (normalized.action === "play") {
          clearReadyTimer(session);
          session.state = "error";
          session.paused = true;
          session.finalErrorEmitted = true;
        }
        emit(session, "error", {
          code: session.lastError.code,
          message: session.lastError.message,
          error: session.lastError,
          recovered: false,
          command: normalized.action,
          fatal: normalized.action === "play",
        });
      }
      throw error;
    });
  }

  async function status() {
    if (disposed) {
      throw new C.PlayerError(
        "ERR_PLAYER_DISPOSED",
        "Player has been disposed",
      );
    }
    var session = current;
    if (!session) return snapshot(null);
    if (session.backend !== "native") return snapshot(session);
    if (session.state === "ended" || session.state === "error") {
      return snapshot(session);
    }

    var result = snapshot(session);
    try {
      var raw = await nativeInvoke(
        "native_player_status",
        { sessionId: session.nativeId },
        options.statusTimeout,
        "ERR_NATIVE_STATUS_TIMEOUT",
        "native_player_status",
        true,
      );
      if (!isCurrent(session)) return snapshot(current);
      applyNativeStatus(session, raw);
      result = snapshot(session);
    } catch (error) {
      if (isCurrent(session)) {
        result = snapshot(session);
        result.stale = true;
        result.statusError = C.toError(error).message;
      } else {
        result = snapshot(current);
      }
    }
    return result;
  }

  async function capabilities() {
    if (disposed) {
      throw new C.PlayerError(
        "ERR_PLAYER_DISPOSED",
        "Player has been disposed",
      );
    }
    return queryCapabilities();
  }

  function configure(patch) {
    if (disposed) {
      throw new C.PlayerError(
        "ERR_PLAYER_DISPOSED",
        "Player has been disposed",
      );
    }
    if (!C.isObject(patch)) {
      throw new C.PlayerError(
        "ERR_PLAYER_CONFIG",
        "configure expects an object",
      );
    }
    Object.keys(patch).forEach(function (key) {
      if (key === "mode") {
        options.mode = C.normalizeMode(patch.mode, options.mode);
      } else if (Object.prototype.hasOwnProperty.call(options, key)) {
        var value = C.finiteNumber(patch[key]);
        if (value === null || value <= 0) {
          throw new C.PlayerError(
            "ERR_PLAYER_CONFIG",
            key + " must be a finite positive number",
          );
        }
        options[key] = value;
      }
    });
    return Object.assign({}, options);
  }

  function setMode(mode) {
    options.mode = C.normalizeMode(mode, options.mode);
    return options.mode;
  }

  function destroy() {
    if (disposed) return Promise.resolve();
    var session = current;
    disposed = true;
    current = null;
    if (session) invalidate(session);
    bus.destroy();

    var stopping =
      session && session.backend === "native"
        ? stopNative(session, true)
        : Promise.resolve();
    pendingLaunches.clear();
    if (typeof tauriUnsubscribe === "function") {
      try {
        tauriUnsubscribe();
      } catch {
        // The listener may already be gone during teardown.
      }
      tauriUnsubscribe = null;
    }
    if (tauriListenInFlight) {
      stopping = Promise.all([
        stopping,
        tauriListenInFlight.catch(function () {}),
      ]);
    }
    return Promise.resolve(stopping).then(function () {
      return { destroyed: true };
    });
  }

  var api = {
    __lampaNativePlayer: true,
    contractVersion: 1,
    play: play,
    command: command,
    status: status,
    capabilities: capabilities,
    on: bus.on,
    off: bus.off,
    configure: configure,
    setMode: setMode,
    destroy: destroy,
  };
  root.LampaNativePlayer = api;
})(typeof window !== "undefined" ? window : globalThis);
