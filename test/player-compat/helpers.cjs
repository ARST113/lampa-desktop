const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");

const scriptsRoot = path.resolve(__dirname, "../../src/compat/player");

function createListener() {
  const listeners = new Map();
  return {
    follow(name, callback) {
      String(name)
        .split(",")
        .forEach((event) => {
          const entries = listeners.get(event) || [];
          if (!entries.includes(callback)) entries.push(callback);
          listeners.set(event, entries);
        });
      return this;
    },
    add(name, callback) {
      return this.follow(name, callback);
    },
    remove(name, callback) {
      const entries = listeners.get(name) || [];
      const index = entries.indexOf(callback);
      if (index !== -1) entries.splice(index, 1);
      return this;
    },
    off(name, callback) {
      return this.remove(name, callback);
    },
    has(name, callback) {
      return (listeners.get(name) || []).includes(callback);
    },
    send(name, payload = {}) {
      (listeners.get(name) || [])
        .slice()
        .forEach((callback) => callback(payload));
      return this;
    },
    count(name) {
      return (listeners.get(name) || []).length;
    },
  };
}

function createStorage(initial) {
  const values = new Map(Object.entries(initial || {}));
  return {
    getItem(key) {
      return values.has(String(key)) ? values.get(String(key)) : null;
    },
    setItem(key, value) {
      values.set(String(key), String(value));
    },
    removeItem(key) {
      values.delete(String(key));
    },
    clear() {
      values.clear();
    },
    key(index) {
      return Array.from(values.keys())[index] ?? null;
    },
    get length() {
      return values.size;
    },
    snapshot() {
      return Object.fromEntries(values);
    },
  };
}

function createHarness(options = {}) {
  const errors = [];
  const invokes = [];
  const notices = [];
  const storage = createStorage(options.storage);
  const tauriEvents = new EventTarget();
  const playerListener = createListener();
  const lampaListener = createListener();
  const document = new EventTarget();
  document.fullscreenElement = null;
  document.webkitFullscreenElement = null;
  document.exitFullscreen = async () => {
    document.fullscreenElement = null;
  };
  document.documentElement = {
    requestFullscreen: async () => {
      document.fullscreenElement = document.documentElement;
    },
  };

  let video = null;
  let html5Creations = 0;
  let opened = false;
  let playData = null;
  let closeCount = 0;
  let tauriListenerCount = 0;
  let activeInvokes = 0;
  let maxActiveInvokes = 0;
  let invokeHandler = options.invokeHandler;

  const context = {
    console: {
      log() {},
      warn(...args) {
        errors.push(args.map(String).join(" "));
      },
      error(...args) {
        errors.push(args.map(String).join(" "));
      },
    },
    setTimeout,
    clearTimeout,
    setInterval,
    clearInterval,
    queueMicrotask,
    btoa,
    TextEncoder,
    URL,
    EventTarget,
    Event,
    CustomEvent,
    navigator: options.navigator || {
      platform: "Win32",
      userAgent: "Tauri Windows",
    },
    location: {
      href: "https://tauri.localhost/",
      origin: "https://tauri.localhost",
      hostname: "tauri.localhost",
      host: "tauri.localhost",
      protocol: "https:",
    },
    localStorage: storage,
    document,
  };
  context.window = context;
  context.self = context;
  context.globalThis = context;
  if (options.nativePlayerOptions) {
    context.LampaNativePlayerOptions = options.nativePlayerOptions;
  }
  if (options.compatOptions) {
    context.LampaPlayerCompatOptions = options.compatOptions;
  }
  vm.createContext(context);

  if (options.tauri !== false) {
    const tauri = {
      core: {
        async invoke(command, payload) {
          const nativeCommand =
            /^native_player_(capabilities|play|command|status)$/.test(command);
          const request = nativeCommand ? payload.request : payload;
          invokes.push({ command, payload: request, tauriPayload: payload });
          activeInvokes++;
          maxActiveInvokes = Math.max(maxActiveInvokes, activeInvokes);
          try {
            if (invokeHandler) return await invokeHandler(command, request);
            if (command === "native_player_capabilities") {
              return { available: true, supported: true, platform: "windows" };
            }
            if (command === "native_player_play") {
              return {
                sessionId: "native-" + invokes.length,
                state: "starting",
              };
            }
            if (command === "native_player_status") {
              return { state: opened ? "playing" : "idle", currentTime: 0 };
            }
            if (command === "native_player_command")
              return { state: "playing" };
            throw new Error("Unexpected Tauri command: " + command);
          } finally {
            activeInvokes--;
          }
        },
      },
      event: {
        async listen(name, callback) {
          if (name !== "native-player-event")
            throw new Error("Unexpected event");
          tauriListenerCount++;
          const wrapper = (event) => callback(event);
          tauriEvents.addEventListener(name, wrapper);
          return () => {
            tauriEvents.removeEventListener(name, wrapper);
            tauriListenerCount--;
          };
        },
      },
    };
    context.__TAURI__ = tauri;
  }

  if (options.electronAPI !== null) {
    context.electronAPI = Object.assign(
      {
        toggleFullscreenCalls: 0,
        setFullscreenCalls: [],
        toggleFullscreen() {
          context.electronAPI.toggleFullscreenCalls++;
        },
        async setFullscreenMode(value) {
          context.electronAPI.setFullscreenCalls.push(value);
        },
      },
      options.electronAPI || {},
    );
  }

  function buildLampa() {
    const playCalls = [];
    const createCalls = [];
    const playlistCalls = [];
    const videoCalls = [];

    const player = {
      listener: playerListener,
      createCalls,
      playCalls,
      playlistCalls,
      play(data) {
        playCalls.push(data);
        let aborted = false;
        playerListener.send("create", {
          data,
          abort() {
            aborted = true;
          },
        });
        createCalls.push({ data, aborted });
        if (aborted) return Promise.resolve();
        opened = true;
        playData = data;
        html5Creations++;
        video = { element: "video" };
        playerListener.send("start", data);
        playerListener.send("ready", data);
        return Promise.resolve();
      },
      close() {
        if (!opened) return;
        closeCount++;
        opened = false;
        playerListener.send("destroy", {});
        playerListener.send("close", { data: playData });
      },
      playlist(list) {
        playlistCalls.push(list);
        return this;
      },
      opened: () => opened,
      playdata: () => playData,
    };

    const playerVideo = {};
    ["playpause", "play", "pause", "to", "rewind", "speed", "volume"].forEach(
      (name) => {
        playerVideo[name] = (...args) => {
          videoCalls.push({ name, args });
          return name;
        };
      },
    );

    const lampa = {
      Listener: lampaListener,
      Player: player,
      PlayerVideo: playerVideo,
      PlayerVideoCalls: videoCalls,
      Storage: {
        get(key, fallback) {
          return storage.getItem(key) ?? fallback;
        },
        set(key, value) {
          storage.setItem(key, value);
        },
        field(key) {
          return storage.getItem(key);
        },
        value(key, fallback) {
          return storage.getItem(key) ?? fallback;
        },
      },
      Noty: {
        show(message, type) {
          notices.push({ message, type });
        },
      },
    };
    context.Lampa = lampa;
    return lampa;
  }

  const lampa = options.lampa === false ? null : buildLampa();

  function load(...names) {
    names.forEach((name) => {
      const filename = path.join(scriptsRoot, name);
      vm.runInContext(fs.readFileSync(filename, "utf8"), context, { filename });
    });
  }

  if (options.load !== false) {
    load("contract.js", "native-player.js");
    if (options.init !== false) load("lampa-init.js");
  }

  const harness = {
    context,
    window: context,
    document,
    storage,
    invokes,
    notices,
    errors,
    lampa,
    playerListener,
    lampaListener,
    load,
    buildLampa,
    setLampa() {
      harness.lampa = buildLampa();
      return harness.lampa;
    },
    emitNative(payload) {
      tauriEvents.dispatchEvent(
        new CustomEvent("native-player-event", { detail: payload }),
      );
    },
    get video() {
      return video;
    },
    get html5Creations() {
      return html5Creations;
    },
    get originalPlayCalls() {
      return harness.lampa ? harness.lampa.Player.playCalls : [];
    },
    get playlistCalls() {
      return harness.lampa ? harness.lampa.Player.playlistCalls : [];
    },
    get videoCalls() {
      return harness.lampa ? harness.lampa.PlayerVideoCalls : [];
    },
    get opened() {
      return opened;
    },
    get closeCount() {
      return closeCount;
    },
    get tauriListenerCount() {
      return tauriListenerCount;
    },
    get maxActiveInvokes() {
      return maxActiveInvokes;
    },
    setInvokeHandler(handler) {
      invokeHandler = handler;
    },
    async flush() {
      await new Promise((resolve) => setImmediate(resolve));
      await new Promise((resolve) => setImmediate(resolve));
    },
    async destroy() {
      context.LampaCompatInitializer?.destroy();
      await context.LampaNativePlayer?.destroy();
      await harness.flush();
    },
  };
  return harness;
}

function plain(value) {
  return JSON.parse(JSON.stringify(value));
}

function deferred() {
  let resolve;
  let reject;
  const promise = new Promise((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

function once(player, event) {
  return new Promise((resolve) => {
    const unsubscribe = player.on(event, (detail) => {
      unsubscribe();
      resolve(detail);
    });
  });
}

function onceDom(target, name) {
  return new Promise((resolve) => {
    const handler = (event) => {
      target.removeEventListener(name, handler);
      resolve(event.detail);
    };
    target.addEventListener(name, handler);
  });
}

async function waitFor(predicate, timeout = 1000) {
  const started = Date.now();
  while (!predicate()) {
    if (Date.now() - started >= timeout)
      throw new Error("Timed out waiting for condition");
    await new Promise((resolve) => setTimeout(resolve, 5));
  }
}

module.exports = {
  createHarness,
  createListener,
  createStorage,
  deferred,
  once,
  onceDom,
  waitFor,
  plain,
};
