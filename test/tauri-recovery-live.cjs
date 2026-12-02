// Windows-only live regression: recovery from an unreachable Lampa URL.
// Uses an isolated portable profile, never the user's installed profile.
const fs = require("node:fs");
const path = require("node:path");
const { spawn } = require("node:child_process");

const exe =
  process.env.LAMPA_WINDOWS_EXE ||
  path.resolve(
    __dirname,
    "../src-tauri/target/x86_64-pc-windows-msvc/release/lampa-desktop.exe",
  );
const scratchRoot = path.resolve(__dirname, "../../.tmp");
const scratch = path.join(scratchRoot, "tauri-recovery-" + Date.now());
const port = Number(process.env.LAMPA_CDP_PORT || 9223);
const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));
const deadline = Date.now() + 60000;
let child;

async function targets() {
  const response = await fetch("http://127.0.0.1:" + port + "/json/list", {
    signal: AbortSignal.timeout(1200),
  });
  return response.json();
}

async function waitForTarget(predicate, description) {
  while (Date.now() < deadline) {
    try {
      const target = (await targets()).find(
        (entry) => entry.type === "page" && predicate(entry.url || ""),
      );
      if (target) return target;
    } catch {}
    await sleep(250);
  }
  throw new Error("Timed out waiting for " + description);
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
    const operation = pending.get(packet.id);
    if (!operation) return;
    pending.delete(packet.id);
    if (packet.error) operation.reject(new Error(packet.error.message));
    else operation.resolve(packet.result);
  });
  function request(method, params = {}) {
    return new Promise((resolve, reject) => {
      const id = ++seq;
      pending.set(id, { resolve, reject });
      ws.send(JSON.stringify({ id, method, params }));
    });
  }
  return {
    ws,
    request,
    async evaluate(expression) {
      const result = await request("Runtime.evaluate", {
        expression,
        awaitPromise: true,
        returnByValue: true,
        userGesture: true,
      });
      if (result.exceptionDetails)
        throw new Error(
          result.exceptionDetails.exception?.description ||
            result.exceptionDetails.text,
        );
      return result.result.value;
    },
  };
}

async function screenshot(client, name) {
  await client.request("Page.enable");
  const capture = await client.request("Page.captureScreenshot", {
    format: "png",
  });
  fs.writeFileSync(
    path.join(scratch, name + ".png"),
    Buffer.from(capture.data, "base64"),
  );
}

async function main() {
  if (process.platform !== "win32")
    throw new Error("This live test requires Windows/WebView2");
  if (!fs.existsSync(exe))
    throw new Error("Build the Windows Tauri EXE first: " + exe);
  fs.mkdirSync(path.join(scratch, "profile", "LampaData"), {
    recursive: true,
  });
  fs.mkdirSync(path.join(scratch, "webview2"), { recursive: true });
  const configPath = path.join(scratch, "profile", "LampaData", "config.json");
  fs.writeFileSync(
    configPath,
    JSON.stringify({
      lampaUrl: "http://127.0.0.1:9/",
      fullscreenMode: "never",
      profileMarker: { history: ["preserve-me"] },
    }),
    "utf8",
  );
  const env = {
    ...process.env,
    NODE_ENV: "",
    PORTABLE_EXECUTABLE_DIR: path.join(scratch, "profile"),
    WEBVIEW2_USER_DATA_FOLDER: path.join(scratch, "webview2"),
    WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS:
      "--remote-debugging-port=" + port + " --remote-allow-origins=*",
    TEMP: scratch,
    TMP: scratch,
  };
  child = spawn(exe, [], {
    cwd: path.dirname(exe),
    env,
    stdio: ["ignore", "pipe", "pipe"],
  });
  let output = "";
  for (const stream of [child.stdout, child.stderr]) {
    stream.on("data", (chunk) => {
      output += chunk.toString();
    });
  }

  const localTarget = await waitForTarget(
    (url) => /tauri\.localhost/.test(url),
    "local Tauri recovery page",
  );
  const local = await connect(localTarget);
  const before = await local.evaluate(`({
    url: location.href,
    heading: document.querySelector('h1')?.textContent,
    error: document.querySelector('#message-text')?.textContent,
    hasInvoke: Boolean(window.__TAURI__?.core?.invoke),
    buttons: [...document.querySelectorAll('button')].map(el => el.textContent.trim())
  })`);
  await screenshot(local, "recovery");
  if (!before.url.includes("recovery.html") || !before.hasInvoke)
    throw new Error("Recovery page did not expose the local Tauri API");
  if (!before.buttons.some((text) => text.includes("lampa.mx")))
    throw new Error("Recovery button is missing");
  await local.evaluate("document.getElementById('default').click()");

  const remoteTarget = await waitForTarget(
    (url) => /lampa\.mx/.test(url),
    "Lampa after pressing the recovery button",
  );
  local.ws.close();
  const remote = await connect(remoteTarget);
  let remoteReady;
  for (let i = 0; i < 60; i++) {
    try {
      remoteReady = await remote.evaluate(`({
        url: location.href,
        title: document.title,
        hasLampa: Boolean(window.Lampa?.Player),
        hasIPC: Boolean(window.__TAURI__?.core?.invoke),
        hasNative: Boolean(window.LampaNativePlayer?.__lampaNativePlayer)
      })`);
      if (remoteReady?.hasLampa && remoteReady?.hasIPC && remoteReady?.hasNative)
        break;
    } catch {}
    await sleep(250);
  }
  await screenshot(remote, "recovered");
  remote.ws.close();
  const saved = JSON.parse(fs.readFileSync(configPath, "utf8"));
  const summary = { before, remoteReady, savedUrl: saved.lampaUrl,
    profilePreserved: saved.profileMarker?.history?.[0] === "preserve-me",
    scratch, errors: output.trim().slice(-1000) };
  console.log(JSON.stringify(summary, null, 2));
  if (!remoteReady?.hasLampa || !remoteReady?.hasIPC || !remoteReady?.hasNative)
    throw new Error("Lampa did not become ready after recovery");
  if (!saved.lampaUrl.startsWith("http://lampa.mx"))
    throw new Error("Recovered Lampa URL was not saved");
  if (!summary.profilePreserved)
    throw new Error("Recovery replaced unrelated profile history");
}

main()
  .catch((error) => {
    console.error(error.stack || error);
    process.exitCode = 1;
  })
  .finally(async () => {
    if (child && child.exitCode === null) {
      child.kill();
      await sleep(600);
      if (child.exitCode === null) {
        spawn("taskkill", ["/PID", String(child.pid), "/T", "/F"], {
          stdio: "ignore",
        });
      }
    }
  });
