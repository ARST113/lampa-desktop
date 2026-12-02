const { test } = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");
const {
  createHarness,
  createListener,
  createStorage,
  plain,
  waitFor,
} = require("./helpers.cjs");

const projectRoot = path.resolve(__dirname, "../..");
const managedScript = path.join(
  projectRoot,
  "src/compat/plugins/managed-plugins.js",
);
const managedSource = fs.readFileSync(managedScript, "utf8");
const sourceUrl = "https://arst113.github.io/log/NewTorrents.js";
const normalizedUrl = sourceUrl.toLowerCase();
const unrelatedUrl = "https://example.test/other.js";

function normalize(value) {
  return String(value || "")
    .split("#")[0]
    .split("?")[0]
    .toLowerCase();
}

function storedPlugins(storage) {
  const raw = storage.getItem("plugins");
  if (raw === null) return [];
  try {
    return JSON.parse(raw);
  } catch {
    return null;
  }
}

function matches(storage) {
  return (storedPlugins(storage) || []).filter((entry) => {
    const url =
      typeof entry === "string" ? entry : entry.__lampacSourceUrl || entry.url;
    return normalize(url) === normalizedUrl;
  });
}

function localEntry(overrides = {}) {
  return {
    url: sourceUrl,
    status: 1,
    name: "NewTorrents",
    author: "ARST113",
    ...overrides,
  };
}

function managedEntry(overrides = {}) {
  return {
    ...localEntry({
      name: "Server title",
      author: "admin",
      descr: "keep server metadata",
      __lampacManaged: true,
      __lampacSourceUrl: sourceUrl,
      __lampacServerDisabled: false,
    }),
    ...overrides,
  };
}

function createManagedHarness(t, options = {}) {
  const initial = {};
  Object.entries(options.storage || {}).forEach(([key, value]) => {
    initial[key] = typeof value === "string" ? value : JSON.stringify(value);
  });
  const storage = createStorage(initial);
  const appListener = createListener();
  const storageListener = createListener();
  const errors = [];
  const writes = [];
  const addCalls = [];
  const pushCalls = [];
  const deniedCalls = [];
  const loaded = new Set(options.loaded || []);
  let initCalls = 0;
  let runtime = storedPlugins(storage) || [];

  const document = new EventTarget();
  document.createElement = (name) => {
    assert.equal(name, "a", "managed initializer must not inject scripts");
    const anchor = {};
    let href = "";
    Object.defineProperties(anchor, {
      href: {
        get: () => href,
        set(value) {
          href = value;
          const parsed = new URL(value, context.location.origin);
          ["protocol", "host", "hostname", "pathname", "search"].forEach(
            (key) => {
              Object.defineProperty(anchor, key, {
                configurable: true,
                get: () => parsed[key],
              });
            },
          );
        },
      },
    });
    return anchor;
  };

  const context = {
    console: {
      warn(...args) {
        errors.push(args.map(String).join(" "));
      },
    },
    setTimeout,
    clearTimeout,
    EventTarget,
    Event,
    CustomEvent,
    location: {
      origin: options.origin || "https://lampac.art",
      host: options.host || "lampac.art",
      hostname: "lampac.art",
      protocol: "https:",
    },
    localStorage: storage,
    document,
    appready: options.appready === true,
    lampac_profile_plugins_ready: options.profileReady !== false,
    lampac_profile_plugins: options.profile || {},
    lampac_plugin_loader_installed: options.loaderInstalled !== false,
  };
  context.window = context;
  context.self = context;
  context.globalThis = context;
  vm.createContext(context);

  function defaultAllowed(url) {
    const target = normalize(url);
    const profile = context.lampac_profile_plugins_ready
      ? context.lampac_profile_plugins
      : JSON.parse(storage.getItem("lampac_profile_blocked") || "{}");
    if (
      Object.entries(profile).some(
        ([key, value]) => normalize(key) === target && value === false,
      )
    ) {
      return false;
    }
    const preferences = JSON.parse(
      storage.getItem("lampac_plugin_preferences") || "{}",
    );
    return !Object.entries(preferences).some(
      ([key, value]) =>
        normalize(key) === target &&
        (Number(value) === 0 || Number(value) === -1),
    );
  }

  context.lampacPluginAllowed = options.allowed || defaultAllowed;

  function buildLampa() {
    const lampaStorage = {
      get(key, fallback) {
        const raw = storage.getItem(key);
        if (raw === null) return fallback;
        try {
          return JSON.parse(raw);
        } catch {
          return raw;
        }
      },
      set(key, value) {
        writes.push(key);
        storage.setItem(
          key,
          typeof value === "string" ? value : JSON.stringify(value),
        );
        storageListener.send("change", { name: key });
      },
      field(key) {
        return storage.getItem(key);
      },
      listener: storageListener,
    };

    const plugins = {
      get() {
        return runtime.slice();
      },
      init() {
        initCalls++;
        runtime = storedPlugins(storage) || [];
      },
      add(entry) {
        addCalls.push(plain(entry));
        if (entry.status == 0 || context.lampacPluginAllowed(entry.url)) {
          runtime.push(entry);
          lampaStorage.set("plugins", runtime);
          plugins.push(entry);
        } else {
          deniedCalls.push(plain(entry));
        }
        return entry;
      },
      push(entry) {
        pushCalls.push(plain(entry));
        if (entry.status == 1 && !context.lampacPluginAllowed(entry.url)) {
          deniedCalls.push(plain(entry));
          return;
        }
        if (entry.status == 1) loaded.add(entry.url);
      },
      loaded() {
        return Array.from(loaded);
      },
    };

    context.Lampa = {
      Storage: lampaStorage,
      Plugins: plugins,
      Listener: appListener,
    };
    return context.Lampa;
  }

  if (options.lampa !== false) buildLampa();

  function load() {
    vm.runInContext(managedSource, context, { filename: managedScript });
  }

  load();
  const api = context.LampaManagedPlugins;
  t.after(() => api?.destroy());

  async function flush() {
    await new Promise((resolve) => setTimeout(resolve, 5));
    await new Promise((resolve) => setTimeout(resolve, 5));
  }

  return {
    context,
    storage,
    appListener,
    storageListener,
    errors,
    writes,
    addCalls,
    pushCalls,
    deniedCalls,
    api,
    load,
    flush,
    buildLampa,
    get initCalls() {
      return initCalls;
    },
    async ready() {
      context.appready = true;
      appListener.send("app", { type: "ready" });
      await flush();
    },
    async sync() {
      api?.sync();
      await flush();
    },
  };
}

test("managed initializer is inert outside the lampac.art origin", (t) => {
  const harness = createManagedHarness(t, {
    origin: "https://example.test",
    storage: { plugins: [localEntry()] },
  });
  assert.equal(harness.api, undefined);
  assert.equal(harness.context.LampaManagedPlugins, undefined);
  assert.equal(
    harness.storage.getItem("plugins"),
    JSON.stringify([localEntry()]),
  );
  assert.equal(harness.writes.length, 0);
});

test("initializer waits for Lampa and registers once through Lampa.Plugins.add", async (t) => {
  const harness = createManagedHarness(t, { lampa: false });
  assert.equal(harness.storage.getItem("plugins"), null);
  harness.buildLampa();
  await waitFor(() => harness.appListener.count("app") === 1);
  assert.equal(harness.storage.getItem("plugins"), null);

  await harness.ready();
  assert.equal(matches(harness.storage).length, 1);
  assert.deepEqual(matches(harness.storage)[0], localEntry());
  assert.equal(harness.addCalls.length, 1);
  assert.equal(harness.pushCalls.length, 1);
  assert.deepEqual(harness.writes, ["plugins"]);

  const api = harness.api;
  harness.load();
  await harness.sync();
  assert.equal(harness.api, api);
  assert.equal(matches(harness.storage).length, 1);
  assert.equal(harness.addCalls.length, 1);
  assert.equal(harness.pushCalls.length, 1);
});

test("allowed server-managed metadata is preserved without writes or duplicates", async (t) => {
  const entry = managedEntry();
  const plugins = [localEntry({ url: unrelatedUrl }), entry];
  const harness = createManagedHarness(t, {
    appready: true,
    storage: {
      plugins,
      lampac_profile_blocked: { [normalizedUrl]: true },
      lampac_plugin_preferences: { [normalizedUrl]: 1 },
    },
    loaded: [sourceUrl],
  });
  const before = harness.storage.snapshot();
  await harness.flush();

  assert.equal(harness.storage.getItem("plugins"), before.plugins);
  assert.deepEqual(matches(harness.storage), [entry]);
  assert.equal(harness.writes.length, 0);
  assert.equal(harness.addCalls.length, 0);
  assert.equal(harness.pushCalls.length, 0);
  assert.deepEqual(plain(harness.api.status()), {
    url: sourceUrl,
    present: true,
    managed: true,
    status: 1,
    blocked: false,
    loaded: true,
    destroyed: false,
  });

  harness.load();
  await harness.sync();
  assert.equal(matches(harness.storage).length, 1);
  assert.equal(harness.writes.length, 0);
});

test("the requested plugin overrides only its profile block without mutating the server map", async (t) => {
  const profile = { [normalizedUrl]: false, [unrelatedUrl]: false };
  const harness = createManagedHarness(t, {
    appready: true,
    profile,
    storage: {
      plugins: [],
      lampac_profile_blocked: profile,
      lampac_plugin_preferences: { [normalizedUrl]: 1 },
    },
  });
  await harness.flush();

  assert.equal(profile[normalizedUrl], false);
  assert.notEqual(harness.context.lampac_profile_plugins, profile);
  assert.equal(harness.context.lampac_profile_plugins[normalizedUrl], true);
  assert.equal(harness.context.lampac_profile_plugins[unrelatedUrl], false);
  assert.equal(matches(harness.storage).length, 1);
  assert.equal(harness.addCalls.length, 1);
  assert.equal(harness.pushCalls.length, 1);
  assert.deepEqual(harness.writes, ["plugins"]);
  assert.deepEqual(plain(harness.api.status()), {
    url: sourceUrl,
    present: true,
    managed: false,
    status: 1,
    blocked: false,
    loaded: true,
    destroyed: false,
    policy: "user-requested-override",
  });
});

test("cached profile blocks apply until a fresh profile map is ready", async (t) => {
  const harness = createManagedHarness(t, {
    appready: true,
    profileReady: false,
    profile: {},
    storage: {
      plugins: [],
      lampac_profile_blocked: { [normalizedUrl]: false },
      lampac_plugin_preferences: { [normalizedUrl]: 1 },
    },
  });
  await harness.flush();
  assert.equal(harness.addCalls.length, 0);
  assert.equal(harness.api.status().blocked, true);

  harness.context.lampac_profile_plugins_ready = true;
  harness.context.lampac_profile_plugins[normalizedUrl] = true;
  harness.storageListener.send("change", { name: "lampac_profile_blocked" });
  await harness.flush();
  assert.equal(matches(harness.storage).length, 1);
  assert.equal(harness.addCalls.length, 1);
});

test("the requested plugin re-enables only its disabled Lampac preference", async (t) => {
  for (const value of [0, -1, "0", "-1"]) {
    await t.test("preference " + value, async (subtest) => {
      const entry = localEntry();
      const harness = createManagedHarness(subtest, {
        appready: true,
        storage: {
          plugins: [entry],
          lampac_profile_blocked: {},
          lampac_plugin_preferences: { [normalizedUrl]: value },
        },
      });
      const before = harness.storage.getItem("plugins");
      await harness.flush();
      assert.equal(harness.storage.getItem("plugins"), before);
      assert.equal(
        JSON.parse(harness.storage.getItem("lampac_plugin_preferences"))[
          normalizedUrl
        ],
        1,
      );
      assert.equal(harness.addCalls.length, 0);
      assert.equal(harness.pushCalls.length, 1);
      assert.equal(harness.api.status().blocked, false);
      assert.equal(harness.api.status().policy, "user-requested-override");
      assert.deepEqual(harness.writes, ["lampac_plugin_preferences"]);
    });
  }
});

test("server-disabled metadata wins over an enabled duplicate", async (t) => {
  const entry = managedEntry({ status: 0, __lampacServerDisabled: true });
  const harness = createManagedHarness(t, {
    appready: true,
    storage: {
      plugins: [localEntry(), entry],
      lampac_profile_blocked: { [normalizedUrl]: true },
      lampac_plugin_preferences: { [normalizedUrl]: 1 },
    },
  });
  await harness.flush();

  assert.deepEqual(matches(harness.storage), [entry]);
  assert.equal(harness.addCalls.length, 0);
  assert.equal(harness.pushCalls.length, 0);
  assert.equal(harness.initCalls, 1);
  assert.deepEqual(harness.writes, ["plugins"]);
});

test("deduplication keeps the first server-managed record and unrelated plugins", async (t) => {
  const keeper = managedEntry();
  const duplicate = managedEntry({ name: "Duplicate", status: 0 });
  const unrelated = localEntry({ url: unrelatedUrl, name: "Other" });
  const harness = createManagedHarness(t, {
    appready: true,
    storage: {
      plugins: [localEntry(), unrelated, keeper, duplicate],
      lampac_profile_blocked: {},
      lampac_plugin_preferences: { [normalizedUrl]: 1 },
    },
    loaded: [sourceUrl],
  });
  await harness.flush();

  assert.deepEqual(storedPlugins(harness.storage), [unrelated, keeper]);
  assert.deepEqual(matches(harness.storage), [keeper]);
  assert.equal(harness.addCalls.length, 0);
  assert.equal(harness.pushCalls.length, 0);
  assert.deepEqual(harness.writes, ["plugins"]);
});

test("URL case, query and source-url variants identify one registration", async (t) => {
  const versionedUrl = sourceUrl + "?v=2.1.1";
  const entry = managedEntry({
    url: versionedUrl,
    __lampacSourceUrl: normalizedUrl + "?v=2.1.1",
  });
  const harness = createManagedHarness(t, {
    appready: true,
    storage: {
      plugins: [entry],
      lampac_profile_blocked: { [normalizedUrl]: true },
      lampac_plugin_preferences: { [normalizedUrl]: 1 },
    },
  });
  const before = harness.storage.getItem("plugins");
  await harness.flush();

  assert.equal(harness.storage.getItem("plugins"), before);
  assert.equal(harness.addCalls.length, 0);
  assert.equal(harness.pushCalls.length, 1);
  assert.equal(harness.pushCalls[0].url, versionedUrl);
  await harness.sync();
  assert.equal(harness.pushCalls.length, 1);
});

test("local registration survives reload without duplication or Lampac metadata", async (t) => {
  const first = createManagedHarness(t, { appready: true });
  await first.flush();
  assert.equal(matches(first.storage).length, 1);

  const second = createManagedHarness(t, {
    appready: true,
    storage: first.storage.snapshot(),
  });
  await second.flush();
  assert.equal(matches(second.storage).length, 1);
  assert.equal(second.addCalls.length, 0);
  assert.equal(second.pushCalls.length, 1);
  assert.deepEqual(matches(second.storage)[0], localEntry());
  assert.equal(
    Object.hasOwn(matches(second.storage)[0], "__lampacManaged"),
    false,
  );
  assert.equal(
    Object.hasOwn(matches(second.storage)[0], "__lampacSourceUrl"),
    false,
  );
  assert.equal(
    Object.hasOwn(matches(second.storage)[0], "__lampacServerDisabled"),
    false,
  );
});

test("malformed plugin storage is not overwritten and can recover on a later sync", async (t) => {
  const harness = createManagedHarness(t, {
    appready: true,
    storage: {
      plugins: "not-json",
      lampac_profile_blocked: {},
      lampac_plugin_preferences: {},
    },
  });
  await harness.flush();
  assert.equal(harness.storage.getItem("plugins"), "not-json");
  assert.equal(harness.addCalls.length, 0);
  assert.equal(harness.errors.length, 1);

  harness.storage.setItem("plugins", JSON.stringify([localEntry()]));
  await harness.sync();
  assert.equal(matches(harness.storage).length, 1);
  assert.equal(harness.pushCalls.length, 1);
  assert.equal(harness.errors.length, 1);
});

test("managed initializer contains no script injection or media playback path", () => {
  assert.doesNotMatch(managedSource, /\bfetch\s*\(/);
  assert.doesNotMatch(managedSource, /\beval\s*\(/);
  assert.doesNotMatch(managedSource, /createElement\(["']script["']\)/);
  assert.doesNotMatch(managedSource, /HTML(?:Media|Video|Audio)Element/);
  assert.doesNotMatch(managedSource, /(?:video|audio)\s*=/i);
  assert.doesNotMatch(managedSource, /Lampa\.Player\.play\s*=/);
});

test("Tauri loads managed registration after the native playback guard", () => {
  const app = fs.readFileSync(
    path.join(projectRoot, "src-tauri/src/app.rs"),
    "utf8",
  );
  const marker = "../../src/compat/plugins/managed-plugins.js";
  assert.equal(app.split(marker).length - 1, 1);
  const ordered = [
    "../../src/compat/electron-api.js",
    "../../src/compat/player/contract.js",
    "../../src/compat/player/native-player.js",
    "../../src/compat/player/lampa-init.js",
    marker,
  ];
  let previous = -1;
  ordered.forEach((script) => {
    const index = app.indexOf(script);
    assert.ok(index > previous, script + " is out of initialization order");
    previous = index;
  });
  assert.ok(app.indexOf(".on_navigation", previous) > previous);
});

test("plugin registration composes with the native guard without HTML5 fallback", async (t) => {
  const harness = createHarness({
    load: false,
    storage: {
      lampac_profile_blocked: {},
      lampac_plugin_preferences: {},
    },
  });
  t.after(() => harness.destroy());
  const context = harness.window;
  context.location.origin = "https://lampac.art";
  context.location.host = "lampac.art";
  context.document.createElement = (name) => {
    assert.equal(name, "a");
    const anchor = {};
    let href = "";
    Object.defineProperty(anchor, "href", {
      get: () => href,
      set(value) {
        href = value;
        const parsed = new URL(value, context.location.origin);
        ["protocol", "host", "hostname", "pathname", "search"].forEach(
          (key) => {
            Object.defineProperty(anchor, key, { get: () => parsed[key] });
          },
        );
      },
    });
    return anchor;
  };

  const storageListener = createListener();
  const loaded = new Set();
  let runtime = [];
  context.Lampa.Storage.listener = storageListener;
  context.Lampa.Storage.get = (key, fallback) => {
    const raw = harness.storage.getItem(key);
    if (raw === null) return fallback;
    try {
      return JSON.parse(raw);
    } catch {
      return raw;
    }
  };
  context.Lampa.Storage.set = (key, value) => {
    harness.storage.setItem(
      key,
      typeof value === "string" ? value : JSON.stringify(value),
    );
    storageListener.send("change", { name: key });
  };
  context.Lampa.Plugins = {
    get: () => runtime.slice(),
    init: () => {
      runtime = JSON.parse(harness.storage.getItem("plugins") || "[]");
    },
    add(entry) {
      runtime.push(entry);
      context.Lampa.Storage.set("plugins", runtime);
      context.Lampa.Plugins.push(entry);
    },
    push(entry) {
      const original = context.Lampa.Player.play;
      context.Lampa.Player.play = function (data) {
        data.launch_player = "inner";
        return original.apply(this, arguments);
      };
      loaded.add(entry.url);
    },
    loaded: () => Array.from(loaded),
  };
  context.lampac_profile_plugins_ready = true;
  context.lampac_profile_plugins = {};
  context.lampac_plugin_loader_installed = true;
  context.lampacPluginAllowed = () => true;

  harness.load("contract.js", "native-player.js", "lampa-init.js");
  vm.runInContext(managedSource, context, { filename: managedScript });
  t.after(() => context.LampaManagedPlugins.destroy());
  await waitFor(() => harness.playerListener.count("create") === 1);

  context.appready = true;
  harness.lampaListener.send("app", { type: "ready" });
  await waitFor(() => matches(harness.storage).length === 1);
  await harness.flush();

  const data = {
    url: "https://example.test/native-torrent-stream",
    card: { id: 1, title: "Native torrent" },
  };
  await harness.lampa.Player.play(data);
  await waitFor(
    () =>
      harness.invokes.filter((entry) => entry.command === "native_player_play")
        .length === 1,
  );

  assert.equal(data.launch_player, "inner");
  assert.equal(harness.originalPlayCalls.length, 0);
  assert.equal(harness.html5Creations, 0);
  assert.equal(harness.opened, false);
  assert.equal(harness.video, null);
});
