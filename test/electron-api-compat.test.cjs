const { test } = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");

const source = fs.readFileSync(
  path.join(__dirname, "../src/compat/electron-api.js"),
  "utf8",
);
const flush = () => new Promise((resolve) => setImmediate(resolve));

function setup({
  invoke = async () => true,
  listen,
  userAgent = "Desktop",
  beforeLoad,
} = {}) {
  const listeners = new Map();
  const errors = [];
  let removed = 0;
  const emit = (name, payload) => listeners.get(name)?.({ payload });
  const register = async (name, callback) => {
    listeners.set(name, callback);
    return () => {
      removed++;
      listeners.delete(name);
    };
  };
  const context = vm.createContext({
    console: { error: (...args) => errors.push(args) },
    navigator: { userAgent },
    __TAURI__: {
      core: { invoke },
      event: {
        listen: listen
          ? (name, callback) => listen(name, callback, register)
          : register,
      },
    },
  });
  beforeLoad?.(context);
  vm.runInContext(source, context);
  return { context, listeners, errors, emit, removed: () => removed };
}

test("nativePlayer is lazy, returns the current bridge and keeps the API frozen", () => {
  let getterReads = 0;
  const { context } = setup({
    beforeLoad(window) {
      Object.defineProperty(window, "LampaNativePlayer", {
        configurable: true,
        get() {
          getterReads++;
          return undefined;
        },
      });
    },
  });
  assert.equal(getterReads, 0);
  assert.equal(Object.isFrozen(context.electronAPI), true);
  assert.equal(
    Object.getOwnPropertyDescriptor(context.electronAPI, "nativePlayer")
      .configurable,
    false,
  );
  assert.throws(() => context.electronAPI.nativePlayer, /LampaNativePlayer/);
  assert.equal(getterReads, 1);

  const nativePlayer = { play() {} };
  Object.defineProperty(context, "LampaNativePlayer", {
    configurable: true,
    value: nativePlayer,
  });
  assert.equal(context.electronAPI.nativePlayer, nativePlayer);
  assert.equal(Object.isFrozen(context.electronAPI), true);
});

test("filesystem compatibility never returns a truthy Promise from existsSync", async () => {
  const calls = [];
  const { context } = setup({
    invoke: async (command, args) => {
      calls.push([command, args.filePath]);
      return args.filePath === "present";
    },
  });
  const bridge = context.require("fs");
  assert.throws(() => bridge.existsSync("absent"), {
    code: "ERR_SYNC_FS_UNSUPPORTED",
  });
  assert.equal(calls.length, 0);
  assert.equal(await bridge.existsAsync("present"), true);
  assert.equal(await bridge.existsAsync("absent"), false);
  assert.deepEqual(calls, [
    ["fs_exists_sync", "present"],
    ["fs_exists_sync", "absent"],
  ]);
});

test("filesystem IPC errors and nonboolean responses are not masked", async () => {
  const bad = setup({ invoke: async () => ({ exists: false }) });
  await assert.rejects(
    bad.context.require("fs").existsAsync("x"),
    /Invalid filesystem/,
  );
  const denied = setup({
    invoke: async () => {
      throw new Error("denied");
    },
  });
  await assert.rejects(denied.context.require("fs").existsAsync("x"), /denied/);
});

test("Tauri event API forwards payloads including null and unsubscribes once", async () => {
  const h = setup();
  const values = [];
  const off = h.context.electronAPI.torrServer.onOutput((value) =>
    values.push(value),
  );
  await off.ready;
  h.emit("torrserver-output", null);
  h.emit("torrserver-output", { line: "ready" });
  off();
  off();
  h.emit("torrserver-output", "late");
  assert.deepEqual(values, [null, { line: "ready" }]);
  assert.equal(h.removed(), 1);
});

test("unsubscribe before asynchronous listener registration cleans up once", async () => {
  let resolve;
  const gate = new Promise((done) => {
    resolve = done;
  });
  const h = setup({
    listen: async (name, callback, register) => {
      await gate;
      return register(name, callback);
    },
  });
  const off = h.context.electronAPI.subtitles.onData(() =>
    assert.fail("late callback"),
  );
  off();
  resolve();
  await off.ready;
  off();
  assert.equal(h.listeners.size, 0);
  assert.equal(h.removed(), 1);
});

test("spawn waits for all subscriptions and forwards immediate output and exit", async () => {
  let resolve;
  const gate = new Promise((done) => {
    resolve = done;
  });
  let invoked = false;
  const h = setup({
    listen: async (name, callback, register) => {
      await gate;
      return register(name, callback);
    },
    invoke: async (command, { id }) => {
      invoked = true;
      assert.equal(command, "child_process_spawn");
      assert.equal(h.listeners.size, 4);
      h.emit(`child-process-spawn-stdout-${id}`, "output");
      h.emit(`child-process-spawn-exit-${id}`, null);
    },
  });
  const child = h.context.require("child_process").spawn("ffprobe");
  const output = [];
  const exits = [];
  child.stdout.on("data", (data) => output.push(data));
  child.on("exit", (code) => exits.push(code));
  await flush();
  assert.equal(invoked, false);
  resolve();
  await flush();
  assert.deepEqual(output, ["output"]);
  assert.deepEqual(exits, [null]);
  assert.equal(h.listeners.size, 0);
  assert.equal(h.removed(), 4);
});

test("failed listener registration prevents spawn and cleans successful listeners", async () => {
  const h = setup({
    listen: async (name, callback, register) => {
      if (name.includes("stderr")) throw new Error("listener denied");
      return register(name, callback);
    },
    invoke: async () => assert.fail("spawn must not run"),
  });
  const child = h.context.require("child_process").spawn("ffprobe");
  const errors = [];
  child.on("error", (error) => errors.push(error.message));
  await flush();
  assert.deepEqual(errors, ["listener denied"]);
  assert.equal(h.listeners.size, 0);
  assert.equal(h.removed(), 3);
});

test("AndroidJS is absent outside the native Android client", () => {
  const { context } = setup();
  assert.equal(context.AndroidJS, undefined);
});

test("AndroidJS exposes only the supported native feature level", () => {
  const { context } = setup({
    userAgent: "Mozilla/5.0 (Linux; Android) Lampa_Client/1.6.0-ac3.24",
  });
  assert.equal(typeof context.AndroidJS.saveBookmarks, "function");
  assert.equal(context.AndroidJS.appVersion(), "24");
  assert.equal(context.AndroidJS.openBrowser, undefined);
  assert.equal(context.AndroidJS.voiceStart, undefined);
  assert.equal(
    vm.runInContext(
      "typeof AndroidJS !== 'undefined' && typeof AndroidJS.saveBookmarks === 'function' && AndroidJS.appVersion()",
      context,
    ),
    "24",
  );
});

test("AndroidJS openPlayer routes through Lampa's native playback guard", async () => {
  const { context } = setup({
    userAgent: "Mozilla/5.0 (Linux; Android) Lampa_Client/1.6.0-ac3.24",
  });
  const calls = [];
  context.Lampa = {
    Player: {
      play(request) {
        calls.push(JSON.parse(JSON.stringify(request)));
      },
    },
  };
  await context.AndroidJS.openPlayer(
    "https://example.test/movie.mp4",
    JSON.stringify({ title: "Movie", startTime: 12 }),
  );
  assert.deepEqual(calls, [
    { title: "Movie", startTime: 12, url: "https://example.test/movie.mp4" },
  ]);
});

test("AndroidJS native requests return responses through Lampa callbacks", async () => {
  const { context } = setup({
    userAgent: "Mozilla/5.0 (Linux; Android) Lampa_Client/1.6.0-ac3.24",
  });
  const callbacks = [];
  context.fetch = async () => ({
    ok: true,
    text: async () => '{"Results":[]}',
  });
  context.Lampa = {
    Android: {
      httpCall(index, callback) {
        callbacks.push({
          index,
          callback,
          response: context.AndroidJS.getResp(index),
        });
      },
    },
  };
  await context.AndroidJS.httpReq(
    JSON.stringify({ url: "https://example.test/api", timeout: 1000 }),
    7,
  );
  assert.deepEqual(callbacks, [
    { index: "7", callback: "complite", response: '{"Results":[]}' },
  ]);
});
