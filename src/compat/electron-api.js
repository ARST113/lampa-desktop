(() => {
  "use strict";

  if (
    !globalThis.AndroidJS &&
    /Lampa_Client\//i.test(globalThis.navigator?.userAgent || "") &&
    typeof globalThis.MutationObserver === "function" &&
    globalThis.document &&
    !globalThis.__LAMPA_CARDS_READY_WATCHER__
  ) {
    globalThis.__LAMPA_CARDS_READY_WATCHER__ = true;
    watchCardsReady();
  }

  if (globalThis.electronAPI) return;

  function core() {
    const api = globalThis.__TAURI__?.core;
    if (!api?.invoke) {
      throw new Error("Tauri IPC недоступен в этом окне");
    }
    return api;
  }

  function invoke(command, args = {}) {
    try {
      return core().invoke(command, args);
    } catch (error) {
      return Promise.reject(error);
    }
  }

  function watchCardsReady() {
    const marker = "__LAMPA_CARDS_READY__";
    let originalTitle;
    let observer;

    const hasVisibleLoadedCard = () => {
      const cards = document.querySelectorAll(".card--loaded, .card.loaded");
      return Array.from(cards).some((card) => {
        if (!card.getClientRects().length) return false;
        const layer = card.closest(".layer");
        return (
          !layer ||
          layer.classList.contains("layer--visible") ||
          layer.classList.contains("layer--open")
        );
      });
    };

    const check = () => {
      if (!hasVisibleLoadedCard()) return;
      observer?.disconnect();
      document.removeEventListener("DOMContentLoaded", check);
      globalThis.__LAMPA_CARDS_READY__ = true;
      // A one-shot title signal avoids a JS bridge or repeated native evaluation.
      originalTitle = document.title;
      document.title = marker;
      setTimeout(() => {
        if (document.title === marker) document.title = originalTitle;
      }, 500);
    };

    observer = new MutationObserver(check);
    observer.observe(document, {
      childList: true,
      subtree: true,
      attributes: true,
      attributeFilter: ["class", "style"],
    });
    document.addEventListener("DOMContentLoaded", check);
    check();
  }

  if (
    !globalThis.AndroidJS &&
    /Lampa_Client\//i.test(globalThis.navigator?.userAgent || "")
  ) {
    const responses = new Map();
    const respond = (index, callback, body) => {
      const key = String(index);
      responses.set(key, body);
      if (responses.size > 64) responses.delete(responses.keys().next().value);
      globalThis.Lampa?.Android?.httpCall?.(key, callback);
    };
    const playInNative = (link, serialized) => {
      let data = {};
      try {
        data = serialized ? JSON.parse(serialized) : {};
      } catch {
        data = {};
      }
      if (!data || typeof data !== "object" || Array.isArray(data)) data = {};
      data.url = link;
      if (typeof globalThis.Lampa?.Player?.play !== "function") {
        return Promise.reject(new Error("Lampa Player is unavailable"));
      }
      return globalThis.Lampa.Player.play(data);
    };
    const openExternal = (link) => {
      try {
        const url = new URL(link);
        if (url.protocol !== "https:" && url.protocol !== "http:") return;
        const anchor = globalThis.document.createElement("a");
        anchor.href = url.href;
        anchor.target = "_blank";
        anchor.rel = "noopener noreferrer";
        anchor.click();
      } catch {
        return;
      }
    };

    Object.defineProperty(globalThis, "AndroidJS", {
      configurable: false,
      enumerable: true,
      writable: false,
      value: Object.freeze({
        appVersion: () => "24",
        saveBookmarks: () => {},
        exit: () => invoke("app_close_app"),
        openPlayer: playInNative,
        openTorrentLink: (link, serialized) => {
          if (/^https?:/i.test(link)) return playInNative(link, serialized);
          globalThis.Lampa?.Noty?.show(
            "Выберите файл в торренте для нативного воспроизведения",
          );
        },
        openYoutube: openExternal,
        clearDefaultPlayer: () => {},
        httpReq: async (serialized, index) => {
          let request;
          try {
            request = JSON.parse(serialized);
          } catch {
            respond(
              index,
              "error",
              JSON.stringify({ responseText: "Invalid native request" }),
            );
            return;
          }
          try {
            const headers =
              request.headers && typeof request.headers === "object"
                ? request.headers
                : {};
            const options = {
              method: String(
                request.method || (request.post_data ? "POST" : "GET"),
              ).toUpperCase(),
              headers,
              credentials: "include",
            };
            if (request.post_data != null) {
              options.body =
                typeof request.post_data === "string"
                  ? request.post_data
                  : JSON.stringify(request.post_data);
            }
            if (globalThis.AbortSignal?.timeout) {
              options.signal = globalThis.AbortSignal.timeout(
                Math.max(1, Number(request.timeout) || 30000),
              );
            }
            const response = await fetch(request.url, options);
            const body = await response.text();
            if (!response.ok) throw new Error(`HTTP ${response.status}`);
            respond(index, "complite", body);
          } catch (error) {
            respond(
              index,
              "error",
              JSON.stringify({
                status: 0,
                responseText: String(error?.message || error),
              }),
            );
          }
        },
        getResp: (index) => {
          const key = String(index);
          const body = responses.get(key) || "";
          responses.delete(key);
          return body;
        },
      }),
    });
  }

  function subscribe(eventName, callback) {
    let active = true;
    let off;
    const release = () => {
      const cleanup = off;
      off = undefined;
      if (cleanup) cleanup();
    };
    const ready = Promise.resolve().then(async () => {
      const events = globalThis.__TAURI__?.event;
      if (typeof events?.listen !== "function") {
        throw new Error("Tauri event API недоступен в этом окне");
      }
      off = await events.listen(eventName, (event) => {
        if (active)
          callback(event && "payload" in event ? event.payload : event);
      });
      if (!active) release();
    });
    void ready.catch((error) => {
      console.error(`Не удалось подписаться на ${eventName}`, error);
    });
    const unsubscribe = () => {
      active = false;
      release();
    };
    unsubscribe.ready = ready;
    return unsubscribe;
  }

  class EventEmitter {
    constructor() {
      this.listeners = new Map();
    }

    on(event, callback) {
      const callbacks = this.listeners.get(event) || [];
      callbacks.push(callback);
      this.listeners.set(event, callbacks);
      return this;
    }

    once(event, callback) {
      const wrapper = (...args) => {
        this.off(event, wrapper);
        callback(...args);
      };
      return this.on(event, wrapper);
    }

    off(event, callback) {
      const callbacks = this.listeners.get(event) || [];
      this.listeners.set(
        event,
        callbacks.filter((item) => item !== callback),
      );
      return this;
    }

    removeListener(event, callback) {
      return this.off(event, callback);
    }

    emit(event, ...args) {
      for (const callback of [...(this.listeners.get(event) || [])]) {
        callback(...args);
      }
      return this;
    }
  }

  function spawn(command, args = [], options) {
    const id = Math.random().toString(36).slice(2, 11);
    const child = new EventEmitter();
    child.stdout = new EventEmitter();
    child.stderr = new EventEmitter();

    let finished = false;
    const subscriptions = [];
    const finish = (event, value) => {
      if (finished) return;
      finished = true;
      for (const unsubscribe of subscriptions) unsubscribe();
      child.emit(event, value);
    };
    subscriptions.push(
      subscribe(`child-process-spawn-error-${id}`, (error) =>
        finish("error", error),
      ),
      subscribe(`child-process-spawn-exit-${id}`, (code) =>
        finish("exit", code),
      ),
      subscribe(`child-process-spawn-stdout-${id}`, (data) =>
        child.stdout.emit("data", data),
      ),
      subscribe(`child-process-spawn-stderr-${id}`, (data) =>
        child.stderr.emit("data", data),
      ),
    );

    Promise.all(subscriptions.map((subscription) => subscription.ready))
      .then(() => invoke("child_process_spawn", { id, command, args, options }))
      .catch((error) => finish("error", error));
    return child;
  }

  const api = {
    get nativePlayer() {
      const player = globalThis.LampaNativePlayer;
      if (!player || typeof player.play !== "function") {
        throw new Error(
          "LampaNativePlayer недоступен или не поддерживает native playback",
        );
      }
      return player;
    },
    closeApp: () => invoke("app_close_app"),
    toggleFullscreen: () => invoke("app_toggle_fullscreen"),
    getFullscreenMode: () => invoke("app_get_fullscreen_mode"),
    setFullscreenMode: (mode) => invoke("app_set_fullscreen_mode", { mode }),
    loadUrl: (url) => invoke("app_load_url", { url }),
    checkAppUpdates: () => invoke("app_check_updates"),
    openDevTools: () => invoke("app_open_dev_tools"),
    getAppVersion: () => invoke("app_get_app_version"),
    exportSettingsToCloud: () => invoke("export_settings_to_cloud"),
    importSettingsFromCloud: (id, pin) =>
      invoke("import_settings_from_cloud", { id, pin }),
    exportSettingsToFile: () => invoke("settings_export_to_file"),
    importSettingsFromFile: () => invoke("settings_import_from_file"),
    folder: {
      open: (path) => invoke("folder_open", { path }),
    },
    store: {
      get: (key) => invoke("store_get", { key }),
      set: (key, value) => invoke("store_set", { key, value }),
      has: (key) => invoke("store_has", { key }),
      delete: (key) => invoke("store_delete", { key }),
      snapshot: () => invoke("store_snapshot"),
    },
    torrServer: {
      start: (args) => invoke("torrserver_start", { args }),
      stop: () => invoke("torrserver_stop"),
      restart: (args) => invoke("torrserver_restart", { args }),
      reinstall: (args) => invoke("torrserver_reinstall", { args }),
      getStatus: () => invoke("torrserver_status"),
      getServerInfo: (port) => invoke("torrserver_server_info", { port }),
      checkGstSupport: (port) => invoke("torrserver_check_gst", { port }),
      download: (version) => invoke("torrserver_download", { version }),
      checkUpdate: () => invoke("torrserver_check_update"),
      update: () => invoke("torrserver_update"),
      uninstall: (keepData = false) =>
        invoke("torrserver_uninstall", { options: { keepData } }),
      isInstalled: () => invoke("torrserver_is_installed"),
      isRunning: async () => {
        const status = await invoke("torrserver_status");
        return status.running;
      },
      onOutput: (callback) => subscribe("torrserver-output", callback),
    },
    subtitles: {
      watch: (url) => invoke("subtitles_watch", { url }),
      unwatch: () => invoke("subtitles_unwatch"),
      seek: (time) => invoke("subtitles_seek", { time }),
      probe: (request) => invoke("subtitles_probe", { request }),
      extract: (request) => invoke("subtitles_extract", { request }),
      cancel: (id) => invoke("subtitles_cancel", { id }),
      onStream: (callback) => subscribe("desktop-subtitles-stream", callback),
      onData: (callback) => subscribe("desktop-subtitles-data", callback),
    },
  };

  function deepFreeze(value) {
    if (!value || typeof value !== "object" || Object.isFrozen(value))
      return value;
    Object.freeze(value);
    // Accessor-свойства не вычисляем: nativePlayer может появиться позже.
    Object.getOwnPropertyNames(value).forEach(function (key) {
      var descriptor = Object.getOwnPropertyDescriptor(value, key);
      if (
        descriptor &&
        Object.prototype.hasOwnProperty.call(descriptor, "value")
      ) {
        deepFreeze(descriptor.value);
      }
    });
    return value;
  }

  Object.defineProperty(globalThis, "electronAPI", {
    configurable: false,
    enumerable: true,
    writable: false,
    value: deepFreeze(api),
  });

  if (!globalThis.require) {
    Object.defineProperty(globalThis, "require", {
      configurable: false,
      enumerable: false,
      writable: false,
      value: (module) => {
        if (module === "fs") {
          return Object.freeze({
            // No synchronous filesystem IPC is available in Tauri's webview.
            // Throw rather than silently return a truthy Promise or stale cache.
            existsSync: () => {
              const error = new Error(
                "fs.existsSync is unavailable in Tauri; use await fs.existsAsync(path)",
              );
              error.code = "ERR_SYNC_FS_UNSUPPORTED";
              throw error;
            },
            existsAsync: async (path) => {
              const result = await invoke("fs_exists_sync", { filePath: path });
              if (typeof result !== "boolean")
                throw new TypeError("Invalid filesystem existence response");
              return result;
            },
          });
        }
        if (module === "child_process") {
          return Object.freeze({ spawn });
        }
        return undefined;
      },
    });
  }
})();
