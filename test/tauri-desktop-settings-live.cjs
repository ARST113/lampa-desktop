// Windows/WebView2 integration test using two independent local HTTP origins.
const assert = require("node:assert/strict");
const fs = require("node:fs");
const http = require("node:http");
const path = require("node:path");
const { spawn, execFileSync } = require("node:child_process");

const exe = process.env.LAMPA_WINDOWS_EXE || path.resolve(__dirname, "../src-tauri/target/x86_64-pc-windows-msvc/release/lampa-desktop.exe");
const scratch = path.resolve(__dirname, "../../.tmp/tauri-desktop-settings-" + Date.now());
const port = Number(process.env.LAMPA_CDP_PORT || 9235);
const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

function assertNoNativeMenu(pid) {
  const result = execFileSync("powershell.exe", ["-NoProfile", "-NonInteractive", "-Command", `
    Add-Type -TypeDefinition 'using System; using System.Runtime.InteropServices; public static class WindowMenuCheck { [DllImport("user32.dll")] public static extern IntPtr GetMenu(IntPtr hWnd); }'
    $window = (Get-Process -Id ${Number(pid)} -ErrorAction Stop).MainWindowHandle
    if ($window -eq [IntPtr]::Zero) { throw 'Main window not found' }
    [WindowMenuCheck]::GetMenu($window).ToInt64()
  `], { encoding: "utf8", windowsHide: true, env: { ...process.env, TEMP: scratch, TMP: scratch } });
  assert.equal(result.trim(), "0", "The Windows window must not have a native menu");
}

function fixture(name) {
  return `<!DOCTYPE html><html><head><title>${name}</title></head><body>
  <div data-name="player_nw_path">External path</div><div data-name="player_find">Find player</div>
  <script>
  localStorage.setItem('player', 'vlc');
  localStorage.setItem('player_iptv', 'other');
  localStorage.setItem('player_torrent', 'other');
  localStorage.setItem('history', 'preserve');
  const listeners = {};
  window.Lampa = {
    Params: { values: {}, select(key, options) { this.values[key] = options; } },
    Storage: { get: (key) => localStorage.getItem(key), set(key, val) { localStorage.setItem(key, val); listeners.change?.({name:key}); }, listener: {follow(key, fn) {listeners[key]=fn;}} },
    SettingsApi: {
      addComponent(config) { const section = document.createElement('section'); section.id = config.component; section.textContent = config.name; document.body.append(section); },
      addParam(config) { const button = document.createElement('button'); button.id = config.param.name; button.textContent = config.field.name; button.onclick = config.onChange; document.getElementById(config.component).append(button); }
    },
    Listener: {follow(key, fn) {listeners[key]=fn;}}, Settings: {listener: {follow(key, fn) {listeners[key]=fn;}}}
  };
  window.appready = true;
  </script></body></html>`;
}

async function server(name) {
  const app = http.createServer((request, response) => {
    response.writeHead(200, { "Content-Type": "text/html; charset=utf-8" });
    response.end(fixture(name));
  });
  await new Promise((resolve) => app.listen(0, "127.0.0.1", resolve));
  return { app, url: `http://127.0.0.1:${app.address().port}/` };
}

async function waitForTarget(predicate) {
  for (let i = 0; i < 150; i++) {
    try {
      const entries = await (await fetch(`http://127.0.0.1:${port}/json/list`, { signal: AbortSignal.timeout(1000) })).json();
      const target = entries.find((entry) => entry.type === "page" && predicate(entry.url));
      if (target) return target;
    } catch {}
    await sleep(200);
  }
  throw new Error("Timed out waiting for WebView2 target");
}

async function connect(target) {
  const ws = new WebSocket(target.webSocketDebuggerUrl);
  await new Promise((resolve, reject) => {
    ws.addEventListener("open", resolve, { once: true });
    ws.addEventListener("error", reject, { once: true });
  });
  let seq = 0;
  const pending = new Map();
  ws.addEventListener("message", (event) => {
    const packet = JSON.parse(event.data);
    const request = pending.get(packet.id);
    if (!request) return;
    pending.delete(packet.id);
    if (packet.error) request.reject(new Error(packet.error.message));
    else request.resolve(packet.result);
  });
  const request = (method, params = {}) => new Promise((resolve, reject) => {
    const id = ++seq;
    const timer = setTimeout(() => { pending.delete(id); reject(new Error("CDP timeout: " + method)); }, 15000);
    pending.set(id, { resolve: (value) => { clearTimeout(timer); resolve(value); }, reject: (error) => { clearTimeout(timer); reject(error); } });
    ws.send(JSON.stringify({ id, method, params }));
  });
  return {
    close: () => ws.close(),
    async shortcut() {
      await request("Input.dispatchKeyEvent", { type: "rawKeyDown", key: "L", code: "KeyL", windowsVirtualKeyCode: 76, modifiers: 10 });
    },
    async evaluate(expression) {
      const result = await request("Runtime.evaluate", { expression, awaitPromise: true, returnByValue: true, userGesture: true });
      if (result.exceptionDetails) throw new Error(result.exceptionDetails.exception?.description || result.exceptionDetails.text);
      return result.result.value;
    },
    async screenshot(name) {
      const { data } = await request("Page.captureScreenshot", { format: "png" });
      fs.writeFileSync(path.join(scratch, name + ".png"), Buffer.from(data, "base64"));
    },
  };
}

async function waitFor(client, expression) {
  for (let i = 0; i < 100; i++) {
    try { if (await client.evaluate(expression)) return; } catch {}
    await sleep(100);
  }
  throw new Error("Timed out: " + expression);
}

async function main() {
  assert.equal(process.platform, "win32");
  assert.ok(fs.existsSync(exe), exe);
  const first = await server("Lampa fixture A");
  const second = await server("Lampa fixture B");
  let child, client;
  try {
    fs.mkdirSync(path.join(scratch, "profile/LampaData"), { recursive: true });
    fs.mkdirSync(path.join(scratch, "webview2"), { recursive: true });
    const config = path.join(scratch, "profile/LampaData/config.json");
    fs.writeFileSync(config, JSON.stringify({ lampaUrl: first.url, fullscreenMode: "never", profileMarker: { history: ["preserve-me"] } }));
    child = spawn(exe, [], { cwd: path.dirname(exe), env: {
      ...process.env, NODE_ENV: "", PORTABLE_EXECUTABLE_DIR: path.join(scratch, "profile"), WEBVIEW2_USER_DATA_FOLDER: path.join(scratch, "webview2"),
      WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS: `--remote-debugging-port=${port} --remote-allow-origins=*`, TEMP: scratch, TMP: scratch,
    }, stdio: ["ignore", "pipe", "pipe"] });
    child.stdout.on("data", (data) => fs.appendFileSync(path.join(scratch, "app.log"), data));
    child.stderr.on("data", (data) => fs.appendFileSync(path.join(scratch, "app.log"), data));
    client = await connect(await waitForTarget((url) => url.startsWith(first.url)));
    await waitFor(client, "!!document.getElementById('tauri_lampa_address')");
    assertNoNativeMenu(child.pid);
    const state = await client.evaluate(`({ modes: ['player','player_iptv','player_torrent'].map(k => ({value: localStorage.getItem(k), options: Object.keys(Lampa.Params.values[k])})), oldUI: [...document.querySelectorAll('[data-name]')].map(e=>getComputedStyle(e).display), history: localStorage.getItem('history'), legacyAPI: typeof electronAPI.player })`);
    assert.deepEqual(state.modes, Array(3).fill({ value: "inner", options: ["inner"] }));
    assert.deepEqual(state.oldUI, ["none", "none"]);
    assert.equal(state.history, "preserve");
    assert.equal(state.legacyAPI, "undefined");
    assert.equal(await client.evaluate(`__TAURI__.core.invoke('player_get_all').then(()=>false,()=>true)`), true);
    assert.equal(await client.evaluate(`__TAURI__.core.invoke('store_set',{key:'lampaUrl',value:${JSON.stringify(second.url)}}).then(()=>false,()=>true)`), true);
    await client.evaluate("document.getElementById('tauri_lampa_address').click(); true");
    client.close();
    client = await connect(await waitForTarget((url) => url.includes("tauri.localhost/recovery.html") && url.includes("mode=settings")));
    await waitFor(client, "document.getElementById('url')?.value.length > 0");
    assert.equal(await client.evaluate("document.getElementById('url').value"), first.url);
    await client.screenshot("address-editor");
    await client.evaluate(`document.getElementById('url').value=${JSON.stringify(second.url)}; document.getElementById('open').click(); true`);
    client.close();
    client = await connect(await waitForTarget((url) => url.startsWith(second.url)));
    await waitFor(client, "!!document.getElementById('tauri_lampa_address')");
    assert.equal(await client.evaluate("electronAPI.store.get('lampaUrl')"), second.url);
    const saved = JSON.parse(fs.readFileSync(config, "utf8"));
    assert.equal(saved.lampaUrl, second.url);
    assert.equal(saved.profileMarker.history[0], "preserve-me");
    await client.evaluate("electronAPI.toggleFullscreen()");
    assertNoNativeMenu(child.pid);
    await client.shortcut();
    client.close();
    client = await connect(await waitForTarget((url) => url.includes("tauri.localhost/recovery.html") && url.includes("mode=settings")));
    await waitFor(client, "document.getElementById('url')?.value.length > 0");
    assert.equal(await client.evaluate("document.getElementById('url').value"), second.url);
    assertNoNativeMenu(child.pid);
    await client.screenshot("fullscreen-address-editor");
    console.log(JSON.stringify({ result: "PASS", modes: state.modes, savedUrl: saved.lampaUrl, profilePreserved: true, nativeMenu: false, fullscreenShortcut: true, scratch }, null, 2));
  } finally {
    client?.close();
    child?.kill();
    first.app.close();
    second.app.close();
  }
}

main().catch((error) => { console.error(error); process.exitCode = 1; });
