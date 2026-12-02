(function (root) {
  "use strict";

  if (root.LampaPlayerCompat && root.LampaPlayerCompat.contractVersion === 1) {
    return;
  }

  var EVENTS = [
    "timeupdate",
    "durationchange",
    "ended",
    "error",
    "tracks",
    "subtitle",
    "ready",
    "fullscreen",
  ];
  var COMMANDS = [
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
  ];
  var MODES = ["native"];

  function PlayerError(code, message, details, cause) {
    Error.call(this, message);
    this.name = "LampaNativePlayerError";
    this.code = code || "ERR_NATIVE_PLAYER";
    this.message = message || "Native player error";
    this.details = details || {};
    if (cause !== undefined) this.cause = cause;
    if (Error.captureStackTrace) Error.captureStackTrace(this, PlayerError);
  }

  PlayerError.prototype = Object.create(Error.prototype);
  PlayerError.prototype.constructor = PlayerError;

  function isObject(value) {
    return value !== null && typeof value === "object";
  }

  function own(object, key) {
    return Object.prototype.hasOwnProperty.call(object, key);
  }

  function setOwn(object, key, value) {
    Object.defineProperty(object, key, {
      configurable: true,
      enumerable: true,
      writable: true,
      value: value,
    });
  }

  function finiteNumber(value) {
    if (value === null || value === undefined || value === "") return null;
    if (typeof value === "string" && value.trim() === "") return null;
    var number = Number(value);
    return Number.isFinite(number) ? number : null;
  }

  function normalizeTrackValue(value, field) {
    if (typeof value === "number") {
      if (Number.isInteger(value) && value >= -1 && value <= 4294967295) {
        return value;
      }
    } else if (typeof value === "string" && value.trim()) {
      return value;
    }
    throw new PlayerError(
      "ERR_PLAY_TRACK",
      field + " must be a stream index, external:N, or off",
    );
  }

  function firstNumber(object, keys, scale) {
    for (var i = 0; i < keys.length; i++) {
      if (!own(object, keys[i])) continue;
      var number = finiteNumber(object[keys[i]]);
      if (number !== null) {
        return scale && /_ms$/.test(keys[i]) ? number / 1000 : number;
      }
    }
    return null;
  }

  function errorMessage(error) {
    if (!error) return "Unknown error";
    if (typeof error === "string") return error;
    if (error.message) return String(error.message);
    if (typeof error.error === "string") return error.error;
    try {
      return JSON.stringify(error);
    } catch {
      return String(error);
    }
  }

  function toError(error, code, prefix) {
    if (error instanceof PlayerError) return error;
    var nested = isObject(error) && isObject(error.error) ? error.error : error;
    var errorCode =
      (isObject(nested) && (nested.code || nested.error_code)) ||
      (typeof error === "string" && error) ||
      code ||
      "ERR_NATIVE_PLAYER";
    var message = errorMessage(nested || error);
    if (prefix && message.indexOf(prefix) !== 0) message = prefix + message;
    return new PlayerError(String(errorCode), message, {
      original: isObject(error) ? error : undefined,
    });
  }

  function withTimeout(promise, timeout, code, label) {
    var milliseconds = Number(timeout);
    return new Promise(function (resolve, reject) {
      var settled = false;
      var timer = root.setTimeout(function () {
        if (settled) return;
        settled = true;
        reject(
          new PlayerError(
            code,
            (label || "Operation") + " timed out after " + milliseconds + " ms",
          ),
        );
      }, milliseconds);

      Promise.resolve(promise).then(
        function (value) {
          if (settled) return;
          settled = true;
          root.clearTimeout(timer);
          resolve(value);
        },
        function (error) {
          if (settled) return;
          settled = true;
          root.clearTimeout(timer);
          reject(error);
        },
      );
    });
  }

  function normalizeMode(mode, defaultMode) {
    if (mode === undefined || mode === null || mode === "") {
      if (
        defaultMode === undefined ||
        defaultMode === null ||
        defaultMode === ""
      ) {
        return "native";
      }
      mode = defaultMode;
    }
    var normalized = String(mode).toLowerCase();
    if (MODES.indexOf(normalized) === -1) {
      throw new PlayerError(
        "ERR_PLAYER_MODE",
        "Unsupported player mode: " + mode,
      );
    }
    return normalized;
  }

  function normalizeHeaders(headers) {
    var result = {};
    if (headers === undefined || headers === null) return result;
    if (!isObject(headers)) {
      throw new PlayerError("ERR_PLAY_HEADERS", "headers must be an object");
    }

    var entries = headers;
    if (Array.isArray(headers)) {
      entries = {};
      headers.forEach(function (header, index) {
        if (!isObject(header) || typeof header.name !== "string") {
          throw new PlayerError(
            "ERR_PLAY_HEADERS",
            "headers[" + index + "] must contain a name",
          );
        }
        setOwn(entries, header.name, header.value);
      });
    }

    Object.keys(entries).forEach(function (name) {
      var value = entries[name];
      if (value === undefined || value === null) return;
      if (typeof value === "object") {
        throw new PlayerError(
          "ERR_PLAY_HEADERS",
          "Header " + name + " must have a scalar value",
        );
      }
      setOwn(result, name, String(value));
    });
    return result;
  }

  function normalizeSubtitles(subtitles) {
    if (subtitles === undefined || subtitles === null || subtitles === false) {
      return [];
    }
    if (!Array.isArray(subtitles)) {
      throw new PlayerError("ERR_PLAY_SUBTITLES", "subtitles must be an array");
    }
    return subtitles.map(function (subtitle, index) {
      var item = typeof subtitle === "string" ? { url: subtitle } : subtitle;
      if (!isObject(item) || typeof item.url !== "string" || !item.url.trim()) {
        throw new PlayerError(
          "ERR_PLAY_SUBTITLES",
          "subtitles[" + index + "] must contain a non-empty url",
        );
      }
      var result = { url: item.url };
      [
        "title",
        "label",
        "name",
        "lang",
        "language",
        "mime",
        "type",
        "id",
        "index",
      ].forEach(function (key) {
        if (item[key] !== undefined && item[key] !== null) {
          result[key] = item[key];
        }
      });
      if (
        ["offset", "offset_sec", "offsetSeconds"].some(function (key) {
          return own(item, key);
        })
      ) {
        var offset = firstNumber(item, [
          "offset",
          "offset_sec",
          "offsetSeconds",
        ]);
        if (offset === null || offset < -3600 || offset > 3600) {
          throw new PlayerError(
            "ERR_PLAY_SUBTITLES",
            "subtitles[" + index + "].offset must be between -3600 and 3600",
          );
        }
        result.offset = offset;
      }
      if (own(item, "default")) {
        if (typeof item.default !== "boolean") {
          throw new PlayerError(
            "ERR_PLAY_SUBTITLES",
            "subtitles[" + index + "].default must be a boolean",
          );
        }
        result.default = item.default;
      }
      if (
        !result.label ||
        (typeof result.label === "string" && !result.label.trim())
      ) {
        var displayName = [result.title, result.name].find(function (value) {
          return typeof value === "string" && value.trim();
        });
        if (displayName) result.label = displayName;
      }
      if (!result.lang && result.language) result.lang = result.language;
      return result;
    });
  }

  function normalizeThumbnail(value) {
    if (value === undefined || value === null) return undefined;
    if (typeof value !== "string") {
      throw new PlayerError("ERR_PLAY_THUMBNAIL", "thumbnail must be a string");
    }
    if (
      new root.TextEncoder().encode(value).length > 16 * 1024 ||
      value.split("").some(function (character) {
        var code = character.charCodeAt(0);
        return code <= 0x1f || (code >= 0x7f && code <= 0x9f);
      })
    ) {
      throw new PlayerError(
        "ERR_PLAY_THUMBNAIL",
        "thumbnail must be a non-empty URL of at most 16 KiB without control characters",
      );
    }
    var thumbnail = value.trim();
    if (!thumbnail) {
      throw new PlayerError(
        "ERR_PLAY_THUMBNAIL",
        "thumbnail must be a non-empty URL",
      );
    }
    var parsed;
    try {
      parsed = new root.URL(thumbnail);
    } catch {
      throw new PlayerError(
        "ERR_PLAY_THUMBNAIL",
        "thumbnail must be an absolute URL",
      );
    }
    if (
      (parsed.protocol !== "http:" && parsed.protocol !== "https:") ||
      !parsed.hostname ||
      parsed.username ||
      parsed.password
    ) {
      throw new PlayerError(
        "ERR_PLAY_THUMBNAIL",
        "thumbnail must use http or https, include a host, and omit userinfo",
      );
    }
    return thumbnail;
  }

  function redactThumbnail(value) {
    try {
      var parsed = new root.URL(value);
      return parsed.protocol + "//" + parsed.host + parsed.pathname;
    } catch {
      return "[invalid-artwork]";
    }
  }

  function normalizePlayRequest(request) {
    if (!isObject(request)) {
      throw new PlayerError("ERR_PLAY_REQUEST", "play expects an object");
    }
    if (typeof request.url !== "string" || !request.url.trim()) {
      throw new PlayerError("ERR_PLAY_URL", "play expects a non-empty url");
    }
    var startTime = finiteNumber(request.startTime);
    if (startTime === null && request.startTime !== undefined) {
      throw new PlayerError(
        "ERR_PLAY_START_TIME",
        "startTime must be a finite non-negative number",
      );
    }
    if (startTime !== null && startTime < 0) {
      throw new PlayerError(
        "ERR_PLAY_START_TIME",
        "startTime must be a finite non-negative number",
      );
    }
    var result = {
      url: request.url,
      title:
        request.title === undefined || request.title === null
          ? ""
          : String(request.title),
      startTime: startTime === null ? 0 : startTime,
      headers: normalizeHeaders(request.headers),
      subtitles: normalizeSubtitles(request.subtitles),
      mode:
        request.mode === undefined ||
        request.mode === null ||
        request.mode === ""
          ? undefined
          : normalizeMode(request.mode),
    };

    if (request.thumbnail !== undefined && request.thumbnail !== null) {
      result.thumbnail = normalizeThumbnail(request.thumbnail);
    }

    var audioTrack =
      request.audio_track !== undefined
        ? request.audio_track
        : request.audioTrack;
    var subtitleTrack =
      request.subtitle_track !== undefined
        ? request.subtitle_track
        : request.subtitleTrack;
    if (audioTrack !== undefined && audioTrack !== null) {
      result.audio_track = normalizeTrackValue(audioTrack, "audio_track");
    }
    if (subtitleTrack !== undefined && subtitleTrack !== null) {
      result.subtitle_track = normalizeTrackValue(
        subtitleTrack,
        "subtitle_track",
      );
    }
    if (request.volume !== undefined) {
      var volume = finiteNumber(request.volume);
      if (volume === null || volume < 0 || volume > 1) {
        throw new PlayerError(
          "ERR_PLAY_VOLUME",
          "volume must be a number from 0 to 1",
        );
      }
      result.volume = volume;
    }
    var rate =
      request.rate !== undefined
        ? request.rate
        : request.speed !== undefined
          ? request.speed
          : request.playbackRate;
    if (rate !== undefined) {
      var normalizedRate = finiteNumber(rate);
      if (
        normalizedRate === null ||
        normalizedRate < 0.05 ||
        normalizedRate > 16
      ) {
        throw new PlayerError(
          "ERR_PLAY_RATE",
          "playback rate must be between 0.05 and 16",
        );
      }
      result.rate = normalizedRate;
    }
    [
      ["autoplay", ["autoplay", "autoPlay"]],
      ["muted", ["muted", "mute"]],
      ["fullscreen", ["fullscreen"]],
    ].forEach(function (entry) {
      var key = entry[1].find(function (name) {
        return request[name] !== undefined;
      });
      if (key === undefined) return;
      if (typeof request[key] !== "boolean") {
        throw new PlayerError("ERR_PLAY_OPTION", key + " must be a boolean");
      }
      result[entry[0]] = request[key];
    });
    if (request.rect !== undefined && request.rect !== null) {
      if (!isObject(request.rect) || Array.isArray(request.rect)) {
        throw new PlayerError("ERR_PLAY_RECT", "rect must be an object");
      }
      result.rect = request.rect;
    }
    var windowLabel =
      request.window_label !== undefined
        ? request.window_label
        : request.windowLabel;
    if (windowLabel !== undefined) {
      if (typeof windowLabel !== "string" || !windowLabel.trim()) {
        throw new PlayerError(
          "ERR_PLAY_WINDOW",
          "window_label must be a non-empty string",
        );
      }
      result.window_label = windowLabel;
    }
    return result;
  }

  function requestFingerprint(request) {
    var headers = Object.keys(request.headers)
      .sort()
      .map(function (name) {
        return [name, request.headers[name]];
      });
    return JSON.stringify([
      request.url,
      request.title,
      request.startTime,
      headers,
      request.subtitles,
      request.mode,
      request.audio_track,
      request.subtitle_track,
      request.volume,
      request.rate,
      request.autoplay,
      request.muted,
      request.fullscreen,
      request.rect,
      request.window_label,
      request.thumbnail ? redactThumbnail(request.thumbnail) : null,
    ]);
  }

  function normalizeCommand(action, payload) {
    var normalizedAction = String(action || "").toLowerCase();
    if (normalizedAction === "resume") normalizedAction = "play";
    if (normalizedAction === "subtitles") normalizedAction = "subtitle";
    if (COMMANDS.indexOf(normalizedAction) === -1) {
      throw new PlayerError(
        "ERR_PLAYER_COMMAND",
        "Unsupported player command: " + action,
      );
    }
    if (payload === undefined) payload = {};
    if (!isObject(payload) || Array.isArray(payload)) {
      throw new PlayerError(
        "ERR_PLAYER_COMMAND",
        "Command payload must be an object",
      );
    }

    var result = { action: normalizedAction, payload: {} };
    if (["play", "pause", "stop"].indexOf(normalizedAction) !== -1) {
      return result;
    }
    if (normalizedAction === "seek") {
      var position = firstNumber(payload, ["position", "time", "currentTime"]);
      if (position === null || position < 0) {
        throw new PlayerError(
          "ERR_PLAYER_COMMAND",
          "seek expects a finite non-negative position",
        );
      }
      result.payload.position = position;
    } else if (normalizedAction === "volume") {
      var volume = finiteNumber(payload.volume);
      if (volume === null || volume < 0 || volume > 1) {
        throw new PlayerError(
          "ERR_PLAYER_COMMAND",
          "volume expects a number from 0 to 1",
        );
      }
      result.payload.volume = volume;
    } else if (normalizedAction === "speed") {
      var speed = finiteNumber(payload.speed);
      if (speed === null || speed <= 0) {
        throw new PlayerError(
          "ERR_PLAYER_COMMAND",
          "speed expects a finite positive number",
        );
      }
      result.payload.speed = speed;
    } else if (normalizedAction === "fullscreen") {
      var fullscreen =
        typeof payload === "boolean" ? payload : payload.fullscreen;
      if (fullscreen === undefined) fullscreen = payload.enabled;
      if (typeof fullscreen !== "boolean") {
        throw new PlayerError(
          "ERR_PLAYER_COMMAND",
          "fullscreen expects a boolean fullscreen/enabled value",
        );
      }
      result.payload.fullscreen = fullscreen;
    } else if (
      normalizedAction === "audio_track" ||
      normalizedAction === "subtitle_track"
    ) {
      var track =
        payload.track !== undefined
          ? payload.track
          : payload.index !== undefined
            ? payload.index
            : payload.id;
      result.payload.track = normalizeTrackValue(track, normalizedAction);
    } else if (normalizedAction === "subtitle") {
      if (payload.subtitles !== undefined) {
        result.payload.subtitles = normalizeSubtitles(payload.subtitles);
        if (typeof payload.enabled === "boolean") {
          result.payload.enabled = payload.enabled;
        }
        return result;
      }
      if (typeof payload.enabled === "boolean") {
        result.payload.enabled = payload.enabled;
      }
      if (payload.url !== undefined) {
        var subtitles = normalizeSubtitles([payload]);
        Object.keys(subtitles[0]).forEach(function (key) {
          result.payload[key] = subtitles[0][key];
        });
      }
      ["index", "id"].forEach(function (key) {
        if (payload[key] !== undefined) result.payload[key] = payload[key];
      });
      if (!own(result.payload, "enabled") && !result.payload.url) {
        throw new PlayerError(
          "ERR_PLAYER_COMMAND",
          "subtitle expects url, subtitles, index/id or enabled",
        );
      }
    }
    return result;
  }

  function playbackData(data) {
    var source = isObject(data) ? data : {};
    var result = Object.assign({}, source);
    var currentTime = firstNumber(
      source,
      [
        "currentTime",
        "current",
        "time",
        "position",
        "position_sec",
        "position_ms",
      ],
      true,
    );
    var duration = firstNumber(
      source,
      ["duration", "duration_sec", "duration_ms"],
      true,
    );
    if (currentTime !== null && currentTime >= 0) {
      result.currentTime = currentTime;
    }
    if (duration !== null && duration >= 0) result.duration = duration;
    return result;
  }

  function normalizeTracks(value) {
    var source = value;
    if (isObject(source) && Array.isArray(source.tracks))
      source = source.tracks;
    if (isObject(source) && Array.isArray(source.subtitles)) {
      source = source.subtitles;
    }
    if (source === undefined || source === null) return [];
    if (!Array.isArray(source) && typeof source.length !== "number") return [];

    return Array.prototype.map.call(source, function (track, index) {
      if (typeof track === "string") return { index: index, title: track };
      if (!isObject(track)) return { index: index };
      var result = Object.assign({}, track);
      if (result.index === undefined) result.index = index;
      if (result.id !== undefined && result.trackId === undefined) {
        result.trackId = result.id;
      }
      if (!result.title && (result.label || result.name))
        result.title = result.label || result.name;
      if (!result.lang && result.language) result.lang = result.language;
      return result;
    });
  }

  function normalizeNativeEvent(event) {
    var envelope = isObject(event) ? event : {};
    if (
      envelope.type === "native-player-event" &&
      envelope.detail !== undefined &&
      isObject(envelope.detail)
    ) {
      envelope = envelope.detail;
    }
    var outerType =
      envelope.type ||
      envelope.name ||
      (envelope.event && envelope.event !== "native-player-event"
        ? envelope.event
        : null);
    var payload = own(envelope, "payload") ? envelope.payload : envelope;
    if (isObject(payload) && payload.event === "native-player-event") {
      payload = payload.payload;
    }
    if (typeof payload === "string") {
      return {
        type: outerType || payload,
        data: {},
        sessionId:
          envelope.sessionId ||
          envelope.playbackId ||
          envelope.session_id ||
          envelope.playback_id,
      };
    }
    if (!isObject(payload)) {
      return { type: outerType || "", data: {}, sessionId: undefined };
    }
    var type =
      payload.type ||
      payload.name ||
      payload.event ||
      payload.action ||
      outerType;
    var data = payload.data !== undefined ? payload.data : payload.payload;
    if (data === undefined) data = payload;
    var sessionId =
      payload.sessionId ||
      payload.playbackId ||
      payload.session_id ||
      payload.playback_id ||
      envelope.sessionId ||
      envelope.playbackId ||
      envelope.session_id ||
      envelope.playback_id;
    if (!sessionId && isObject(data)) {
      sessionId =
        data.sessionId ||
        data.playbackId ||
        data.session_id ||
        data.playback_id;
    }
    return {
      type: String(type || ""),
      data: playbackData(data),
      sessionId: sessionId,
    };
  }

  function normalizeCapabilities(raw) {
    var source = isObject(raw) ? raw : {};
    var available =
      typeof source.available === "boolean"
        ? source.available
        : typeof source.native === "boolean"
          ? source.native
          : typeof source.tauri === "boolean"
            ? source.tauri
            : false;
    var supported =
      available &&
      (source.supported === true ||
        (source.supported === undefined && source.native === true));
    var commands = Array.isArray(source.commands)
      ? source.commands.filter(function (command) {
          return COMMANDS.indexOf(command) !== -1;
        })
      : COMMANDS.slice();
    var events = Array.isArray(source.events)
      ? source.events.filter(function (event) {
          return EVENTS.indexOf(event) !== -1;
        })
      : EVENTS.slice();
    return {
      available: available,
      supported: available && supported,
      native: available,
      platform: source.platform || source.os || "",
      commands: commands,
      events: events,
      headers: source.headers !== false,
      source: source.source || "tauri",
      reason: source.reason,
      raw: source,
    };
  }

  function readOptions(root) {
    var globalOptions = isObject(root.LampaNativePlayerOptions)
      ? root.LampaNativePlayerOptions
      : {};
    var compatOptions = isObject(root.LampaPlayerCompatOptions)
      ? root.LampaPlayerCompatOptions
      : {};
    var nested = isObject(compatOptions.nativePlayer)
      ? compatOptions.nativePlayer
      : {};
    return Object.assign(
      {
        mode: "native",
        invokeTimeout: 10000,
        commandTimeout: 10000,
        statusTimeout: 5000,
        readyTimeout: 180000,
      },
      nested,
      globalOptions,
    );
  }

  function createEventBus(eventTarget) {
    var listeners = {};
    var registrations = {};
    var active = true;
    var target = typeof eventTarget === "function" ? new eventTarget() : null;

    function valid(name, callback) {
      if (EVENTS.indexOf(name) === -1) {
        throw new PlayerError(
          "ERR_PLAYER_EVENT",
          "Unsupported player event: " + name,
        );
      }
      if (typeof callback !== "function") {
        throw new PlayerError(
          "ERR_PLAYER_EVENT",
          "callback must be a function",
        );
      }
    }

    return {
      on: function (name, callback) {
        valid(name, callback);
        if (!active) return function () {};
        var wrapper = function (event) {
          callback(event.detail, event);
        };
        var registration = { callback: callback, wrapper: wrapper };
        (registrations[name] || (registrations[name] = [])).push(registration);
        if (target) {
          target.addEventListener(name, wrapper);
        } else {
          (listeners[name] || (listeners[name] = [])).push(registration);
        }
        var subscribed = true;
        return function () {
          if (!subscribed) return;
          subscribed = false;
          removeRegistration(name, registration);
        };
      },
      off: function (name, callback) {
        valid(name, callback);
        var removed = false;
        (registrations[name] || []).slice().forEach(function (registration) {
          if (registration.callback !== callback) return;
          removeRegistration(name, registration);
          removed = true;
        });
        return removed;
      },
      emit: function (name, detail) {
        if (!active) return null;
        var event;
        if (root.CustomEvent) {
          event = new root.CustomEvent(name, { detail: detail });
        } else if (root.Event) {
          event = new root.Event(name);
          try {
            Object.defineProperty(event, "detail", { value: detail });
          } catch {
            event.detail = detail;
          }
        } else {
          event = { type: name, detail: detail };
        }
        if (target) {
          target.dispatchEvent(event);
        } else {
          (listeners[name] || []).slice().forEach(function (entry) {
            try {
              entry.wrapper(event);
            } catch (error) {
              if (root.console) root.console.error("Player listener", error);
            }
          });
        }
        return event;
      },
      destroy: function () {
        active = false;
        Object.keys(registrations).forEach(function (name) {
          (registrations[name] || []).slice().forEach(function (registration) {
            removeRegistration(name, registration);
          });
        });
        registrations = {};
        listeners = {};
      },
    };

    function removeRegistration(name, registration) {
      if (target) target.removeEventListener(name, registration.wrapper);
      var entries = listeners[name] || [];
      var index = entries.indexOf(registration);
      if (index !== -1) entries.splice(index, 1);
      var all = registrations[name] || [];
      index = all.indexOf(registration);
      if (index !== -1) all.splice(index, 1);
    }
  }

  function dispatchCustomEvent(name, detail) {
    var target = root.document || root;
    if (!target || typeof target.dispatchEvent !== "function") return;
    var EventConstructor = root.CustomEvent || root.Event;
    if (!EventConstructor) return;
    var event =
      root.CustomEvent && typeof root.CustomEvent === "function"
        ? new root.CustomEvent(name, { detail: detail })
        : new EventConstructor(name);
    if (!root.CustomEvent) {
      try {
        Object.defineProperty(event, "detail", { value: detail });
      } catch {
        event.detail = detail;
      }
    }
    target.dispatchEvent(event);
  }

  function subscribe(listener, name, callback) {
    if (!listener) return function () {};
    if (typeof listener.follow === "function") {
      listener.follow(name, callback);
      return function () {
        if (typeof listener.remove === "function")
          listener.remove(name, callback);
      };
    }
    if (typeof listener.add === "function") {
      listener.add(name, callback);
      return function () {
        if (typeof listener.remove === "function")
          listener.remove(name, callback);
      };
    }
    if (typeof listener.on === "function") {
      listener.on(name, callback);
      return function () {
        if (typeof listener.off === "function") listener.off(name, callback);
        else if (typeof listener.removeListener === "function") {
          listener.removeListener(name, callback);
        }
      };
    }
    return function () {};
  }

  function sendLampa(listener, name, payload) {
    if (!listener) return false;
    if (typeof listener.send === "function") {
      listener.send(name, payload);
      return true;
    }
    if (typeof listener.emit === "function") {
      listener.emit(name, payload);
      return true;
    }
    return false;
  }

  root.LampaPlayerCompat = {
    contractVersion: 1,
    EVENTS: EVENTS,
    COMMANDS: COMMANDS,
    MODES: MODES,
    PlayerError: PlayerError,
    isObject: isObject,
    own: own,
    finiteNumber: finiteNumber,
    toError: toError,
    withTimeout: withTimeout,
    normalizeMode: normalizeMode,
    normalizeHeaders: normalizeHeaders,
    normalizeSubtitles: normalizeSubtitles,
    normalizeThumbnail: normalizeThumbnail,
    normalizePlayRequest: normalizePlayRequest,
    requestFingerprint: requestFingerprint,
    normalizeCommand: normalizeCommand,
    playbackData: playbackData,
    normalizeTracks: normalizeTracks,
    normalizeNativeEvent: normalizeNativeEvent,
    normalizeCapabilities: normalizeCapabilities,
    readOptions: readOptions,
    dispatchCustomEvent: dispatchCustomEvent,
    createEventBus: createEventBus,
    subscribe: subscribe,
    sendLampa: sendLampa,
  };
})(typeof window !== "undefined" ? window : globalThis);
