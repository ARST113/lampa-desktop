const fs = require("node:fs");
const path = require("node:path");
const { spawn } = require("node:child_process");
const { createServer } = require("node:net");
const { pathToFileURL } = require("node:url");

const exe =
  process.env.LAMPA_WINDOWS_EXE ||
  path.resolve(
    __dirname,
    "../../.tmp/cargo-target-windows/debug/lampa-desktop.exe",
  );
const media =
  process.env.LAMPA_DTS_QA ||
  path.resolve(__dirname, "../../.tmp/dts-51-qa.mkv");
const libmpv =
  process.env.LAMPA_LIBMPV ||
  path.resolve(__dirname, "../src-tauri/resources/libmpv-2.dll");
const scratchRoot = path.resolve(__dirname, "../../.tmp");
const scratch = path.join(scratchRoot, "tauri-native-" + Date.now());
const playbackHoldMs =
  Number.parseInt(process.env.LAMPA_NATIVE_LIVE_HOLD_MS || "0", 10) || 0;
const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));
let child;
let client;
let output = "";

function sanitize(text) {
  return String(text)
    .replace(
      /([?&](?:pidtor_ts|token|auth|key|password|sig|signature)=)[^&\s"'<>]+/gi,
      "$1[REDACTED]",
    )
    .replace(/(https?:\/\/)[^/\s@]+@/gi, "$1[REDACTED]@");
}

async function freePort() {
  const server = createServer();
  await new Promise((resolve, reject) => {
    server.once("error", reject);
    server.listen(0, "127.0.0.1", resolve);
  });
  const port = server.address().port;
  await new Promise((resolve, reject) => {
    server.close((error) => (error ? reject(error) : resolve()));
  });
  return port;
}

async function targets(port) {
  const response = await fetch(`http://127.0.0.1:${port}/json/list`, {
    signal: AbortSignal.timeout(1200),
  });
  return response.json();
}

async function waitForTarget(port, predicate, description) {
  const deadline = Date.now() + 60000;
  while (Date.now() < deadline) {
    let target;
    try {
      target = (await targets(port)).find(
        (entry) => entry.type === "page" && predicate(entry.url || ""),
      );
    } catch {
      target = undefined;
    }
    if (target) return target;
    await sleep(250);
  }
  throw new Error("Timed out waiting for " + description);
}

async function connect(target) {
  const ws = new WebSocket(target.webSocketDebuggerUrl);
  await new Promise((resolve, reject) => {
    const timer = setTimeout(
      () => reject(new Error("CDP WebSocket timed out")),
      5000,
    );
    ws.addEventListener(
      "open",
      () => {
        clearTimeout(timer);
        resolve();
      },
      { once: true },
    );
    ws.addEventListener(
      "error",
      () => {
        clearTimeout(timer);
        reject(new Error("CDP WebSocket failed"));
      },
      { once: true },
    );
  });
  let seq = 0;
  const pending = new Map();
  ws.addEventListener("message", (event) => {
    const packet = JSON.parse(event.data);
    const operation = pending.get(packet.id);
    if (!operation) return;
    pending.delete(packet.id);
    clearTimeout(operation.timer);
    if (packet.error) operation.reject(new Error(packet.error.message));
    else operation.resolve(packet.result);
  });
  function request(method, params = {}) {
    return new Promise((resolve, reject) => {
      const id = ++seq;
      const timer = setTimeout(() => {
        pending.delete(id);
        reject(new Error(`CDP ${method} timed out`));
      }, 60000);
      pending.set(id, { resolve, reject, timer });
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
      if (result.exceptionDetails) {
        throw new Error(
          result.exceptionDetails.exception?.description ||
            result.exceptionDetails.text,
        );
      }
      return result.result.value;
    },
  };
}

async function invoke(command, request = {}) {
  try {
    return await client.evaluate(
      `globalThis.__lampaNativeQa.invoke(${JSON.stringify(command)}, ${JSON.stringify(request)})`,
    );
  } catch (error) {
    throw new Error(`${command} failed: ${sanitize(error.message || error)}`, {
      cause: error,
    });
  }
}

async function waitForStatus(predicate, description, sessionId) {
  const deadline = Date.now() + 30000;
  let last;
  while (Date.now() < deadline) {
    try {
      last = await invoke(
        "native_player_status",
        sessionId ? { sessionId } : {},
      );
      if (predicate(last)) return last;
    } catch (error) {
      last = { error: sanitize(error.message || error) };
    }
    await sleep(200);
  }
  throw new Error(
    `Timed out waiting for ${description}: ${JSON.stringify(last)}`,
  );
}

async function screenshot(name) {
  await client.request("Page.enable");
  const capture = await client.request("Page.captureScreenshot", {
    format: "png",
  });
  fs.writeFileSync(
    path.join(scratch, name + ".png"),
    Buffer.from(capture.data, "base64"),
  );
}

function trackEvidence(track) {
  return {
    id: track.id,
    codec: track.codec,
    selected: track.selected,
    channels: track.channels,
    sampleRate: track.sampleRate,
    width: track.width,
    height: track.height,
  };
}

async function main() {
  if (process.platform !== "win32") {
    throw new Error("This live test requires Windows/WebView2");
  }
  for (const [label, file] of [
    ["EXE", exe],
    ["DTS QA media", media],
    ["libmpv", libmpv],
  ]) {
    if (!fs.existsSync(file)) throw new Error(`${label} is missing: ${file}`);
  }
  fs.mkdirSync(path.join(scratch, "profile", "LampaData"), { recursive: true });
  fs.mkdirSync(path.join(scratch, "webview2"), { recursive: true });
  fs.writeFileSync(
    path.join(scratch, "profile", "LampaData", "config.json"),
    JSON.stringify({
      lampaUrl: "https://lampac.art/",
      fullscreenMode: "never",
      profileMarker: { history: ["preserve-me"] },
    }),
    "utf8",
  );
  const port = await freePort();
  child = spawn(exe, [], {
    cwd: path.dirname(exe),
    env: {
      ...process.env,
      NODE_ENV: "",
      PORTABLE_EXECUTABLE_DIR: path.join(scratch, "profile"),
      WEBVIEW2_USER_DATA_FOLDER: path.join(scratch, "webview2"),
      WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS: `--remote-debugging-port=${port}`,
      LAMPA_LIBMPV: libmpv,
      RUST_LOG: "warn",
      TEMP: scratch,
      TMP: scratch,
    },
    stdio: ["ignore", "pipe", "pipe"],
  });
  for (const stream of [child.stdout, child.stderr]) {
    stream.on("data", (chunk) => {
      output = (output + chunk.toString()).slice(-16000);
    });
  }

  const remoteTarget = await waitForTarget(
    port,
    (url) => {
      try {
        return new URL(url).hostname === "lampac.art";
      } catch {
        return false;
      }
    },
    "lampac.art page",
  );
  client = await connect(remoteTarget);
  let ui;
  const uiDeadline = Date.now() + 60000;
  while (Date.now() < uiDeadline) {
    try {
      ui = await client.evaluate(`({
        origin: location.origin,
        title: document.title,
        hasLampa: Boolean(window.Lampa?.Player),
        hasNative: Boolean(window.LampaNativePlayer?.__lampaNativePlayer),
        hasInvoke: Boolean(window.__TAURI__?.core?.invoke)
      })`);
      if (
        ui.origin === "https://lampac.art" &&
        ui.hasLampa &&
        ui.hasNative &&
        ui.hasInvoke
      ) {
        break;
      }
    } catch {
      ui = undefined;
    }
    await sleep(250);
  }
  if (
    !ui?.hasLampa ||
    !ui.hasNative ||
    !ui.hasInvoke ||
    ui.origin !== "https://lampac.art"
  ) {
    throw new Error(
      "Lampa native UI did not become ready: " + JSON.stringify(ui),
    );
  }
  await client.evaluate(`globalThis.__lampaNativeQa = {
    invoke: (command, request) => window.__TAURI__.core.invoke(command, { request })
  }`);
  await screenshot("ui-ready");
  await invoke("native_player_command", { action: "stop", payload: {} });

  const capabilities = await invoke("native_player_capabilities", {});
  if (!capabilities.available || !capabilities.supported) {
    throw new Error("Native libmpv capabilities are unavailable");
  }
  const requestId = "qa-dts-" + Date.now();
  const started = await invoke("native_player_play", {
    requestId,
    url: pathToFileURL(media).href,
    title: "DTS 5.1 native QA",
    volume: 0.35,
    autoplay: true,
    rect: { x: 60, y: 60, width: 960, height: 540 },
    window_label: "main",
  });
  const playing = await waitForStatus(
    (status) =>
      status.backend === "windows-libmpv" &&
      status.ready === true &&
      status.paused === false &&
      status.currentTime > 0.5,
    "DTS playback",
    started.sessionId,
  );
  const selectedAudio = playing.audio.find((track) => track.selected);
  if (
    !playing.audioOutput ||
    !selectedAudio ||
    !["dts", "dts-hd"].includes(String(selectedAudio.codec).toLowerCase()) ||
    selectedAudio.channels !== 6 ||
    selectedAudio.sampleRate !== 48000 ||
    playing.video.length === 0
  ) {
    throw new Error(
      "DTS native output did not match the QA contract: " +
        JSON.stringify(playing),
    );
  }
  await screenshot("ui-native-playing");

  await invoke("native_player_command", {
    action: "pause",
    payload: {},
    sessionId: started.sessionId,
  });
  const paused = await waitForStatus(
    (status) => status.paused === true && status.state === "paused",
    "pause",
    started.sessionId,
  );
  await sleep(500);
  const pausedLater = await invoke("native_player_status", {
    sessionId: started.sessionId,
  });
  if (Math.abs(pausedLater.currentTime - paused.currentTime) > 0.35) {
    throw new Error("Playback time advanced while paused");
  }
  await screenshot("ui-native-paused");
  if (playbackHoldMs > 0) {
    console.log(`LAMPA_NATIVE_QA_READY ${scratch}`);
    await sleep(playbackHoldMs);
  }

  await invoke("native_player_command", {
    action: "seek",
    payload: { time: 8 },
    sessionId: started.sessionId,
  });
  const sought = await waitForStatus(
    (status) => Math.abs(status.currentTime - 8) < 0.75,
    "seek to 8 seconds",
    started.sessionId,
  );
  await invoke("native_player_command", {
    action: "play",
    payload: {},
    sessionId: started.sessionId,
  });
  const resumed = await waitForStatus(
    (status) => status.paused === false && status.currentTime > 8.4,
    "resume",
    started.sessionId,
  );
  const stopped = await invoke("native_player_command", {
    action: "stop",
    payload: {},
    sessionId: started.sessionId,
    requestId,
  });
  const idle = await waitForStatus(
    (status) => status.backend === "none" && status.state === "idle",
    "idle after stop",
  );
  if (stopped.state !== "stopped" || idle.state !== "idle") {
    throw new Error(
      "Native stop did not return stopped and then idle: " +
        JSON.stringify({ stopped, idle }),
    );
  }

  const cancelId = "qa-cancel-" + Date.now();
  const cancelRequest = {
    requestId: cancelId,
    url: pathToFileURL(path.join(scratch, "missing.mkv")).href,
    window_label: "main",
  };
  const cancellation = await client.evaluate(`(async () => {
    const invoke = globalThis.__lampaNativeQa.invoke;
    const play = ${JSON.stringify(cancelRequest)};
    const stop = { action: "stop", payload: {}, requestId: ${JSON.stringify(cancelId)} };
    const outcome = (promise) => promise.then(
      (value) => ({ ok: true, value }),
      (error) => ({ ok: false, error: String(error) })
    );
    const [firstPlay, firstStop] = await Promise.all([
      outcome(invoke("native_player_play", play)),
      outcome(invoke("native_player_command", stop))
    ]);
    const latePlay = await outcome(invoke("native_player_play", play));
    const status = await outcome(invoke("native_player_status", {}));
    return { firstPlay, firstStop, latePlay, status };
  })()`);
  if (
    cancellation.latePlay.ok ||
    !cancellation.latePlay.error.includes("cancelled before startup") ||
    !cancellation.status.ok ||
    cancellation.status.value.state !== "idle"
  ) {
    throw new Error(
      "Cancelled play was not rejected: " + JSON.stringify(cancellation),
    );
  }

  const saved = JSON.parse(
    fs.readFileSync(
      path.join(scratch, "profile", "LampaData", "config.json"),
      "utf8",
    ),
  );
  const summary = {
    scratch,
    ui,
    capabilities: {
      backend: capabilities.backend,
      supported: capabilities.supported,
      softwareDecode: capabilities.softwareDecode,
      dts: capabilities.codecs.dts,
      dtsHd: capabilities.codecs["dts-hd"],
      truehd: capabilities.codecs.truehd,
    },
    playback: {
      sessionId: started.sessionId,
      backend: playing.backend,
      state: playing.state,
      audioOutput: playing.audioOutput,
      hwdec: playing.hwdec,
      currentTime: playing.currentTime,
      duration: playing.duration,
      volume: playing.volume,
      audio: playing.audio.map(trackEvidence),
      video: playing.video.map(trackEvidence),
    },
    controls: {
      pausedAt: paused.currentTime,
      pausedLaterAt: pausedLater.currentTime,
      soughtTo: sought.currentTime,
      resumedAt: resumed.currentTime,
      stopState: stopped.state,
      stopped: stopped.state === "stopped" && idle.state === "idle",
      idle: idle.state,
    },
    cancellation: {
      latePlayRejected: !cancellation.latePlay.ok,
      error: cancellation.latePlay.error,
      finalState: cancellation.status.value.state,
    },
    profilePreserved: saved.profileMarker?.history?.[0] === "preserve-me",
    logs: sanitize(output.trim().slice(-2000)),
  };
  fs.writeFileSync(
    path.join(scratch, "summary.json"),
    JSON.stringify(summary, null, 2),
  );
  console.log(JSON.stringify(summary, null, 2));
  if (!summary.profilePreserved)
    throw new Error("Native QA replaced unrelated profile data");
}

main()
  .catch((error) => {
    console.error(sanitize(error.stack || error));
    if (output.trim())
      console.error("App logs:\n" + sanitize(output.slice(-4000)));
    process.exitCode = 1;
  })
  .finally(async () => {
    if (client) client.ws.close();
    if (child && child.exitCode === null && child.signalCode === null) {
      const exited = new Promise((resolve) => child.once("exit", resolve));
      child.kill();
      await Promise.race([exited, sleep(1500)]);
      if (child.exitCode === null && child.signalCode === null) {
        spawn("taskkill", ["/PID", String(child.pid), "/T", "/F"], {
          stdio: "ignore",
          windowsHide: true,
        }).unref();
      }
    }
  });
