const { test } = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");

const source = fs.readFileSync(path.join(__dirname, "../src/compat/desktop-settings.js"), "utf8");

function fixture(hostname = "example.test") {
  const values = new Map([["player", "vlc"], ["player_iptv", "mpv"], ["player_torrent", "other"], ["history", "keep"]]);
  const calls = [];
  const components = [];
  const params = [];
  const events = {};
  const styles = new Map();
  const storage = {
    get: (name) => values.get(name),
    set(name, value) { values.set(name, value); events.change?.({ name }); },
    listener: { follow(name, callback) { events[name] = callback; } },
  };
  const window = {
    location: { protocol: "https:", hostname },
    localStorage: { setItem: (name, value) => values.set(name, value) },
    app_init_defaults: { device_name: "preserved", player: "other" },
    document: {
      getElementById: (id) => styles.get(id),
      createElement: () => ({}),
      head: { appendChild: (element) => styles.set(element.id, element) },
    },
    addEventListener(name, callback) { events[name] = callback; },
    __TAURI__: { core: { invoke: async (name) => calls.push(name) } },
    Lampa: {
      SettingsApi: { addComponent: (component) => components.push(component), addParam: (param) => params.push(param) },
      Params: { values: {}, select(name, options) { this.values[name] = options; } },
      Storage: storage,
      Listener: { follow(name, callback) { events[name] = callback; } },
      Settings: { listener: { follow(name, callback) { events[name] = callback; } } },
    },
  };
  vm.runInNewContext(source, { window });
  return { window, values, calls, components, params, events, styles };
}

test("desktop settings keep the profile and migrate every playback category to the built-in player", () => {
  const f = fixture();
  for (const key of ["player", "player_iptv", "player_torrent"]) {
    assert.equal(f.values.get(key), "inner");
    assert.equal(f.window.app_init_defaults[key], "inner");
    assert.deepEqual(Object.keys(f.window.Lampa.Params.values[key]), ["inner"]);
    f.window.Lampa.Storage.set(key, "other");
    assert.equal(f.values.get(key), "inner");
  }
  assert.equal(f.values.get("history"), "keep");
  assert.equal(f.window.app_init_defaults.device_name, "preserved");
  f.window.Lampa.Params.values.player = { inner: "Inner", vlc: "VLC" };
  f.events.open({ name: "player" });
  assert.deepEqual(Object.keys(f.window.Lampa.Params.values.player), ["inner"]);
});

test("address setting and keyboard shortcut open the local native editor, never change the address directly", async () => {
  const f = fixture();
  assert.equal(f.components.length, 1);
  assert.equal(f.params[0].component, f.components[0].component);
  await f.params[0].onChange();
  let prevented = false;
  f.events.keydown({ ctrlKey: true, shiftKey: true, code: "KeyL", preventDefault() { prevented = true; } });
  assert.equal(prevented, true);
  assert.deepEqual(f.calls, ["app_open_address_editor", "app_open_address_editor"]);
});

test("local recovery document stays independent of the remote desktop settings plugin", () => {
  const f = fixture("tauri.localhost");
  assert.equal(f.values.get("player"), "vlc");
  assert.equal(f.components.length, 0);
});
