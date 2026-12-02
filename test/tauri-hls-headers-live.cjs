// Live proof that header-gated HLS plays through the native player.
// Two origins are used on purpose:
//   A) serves the master playlist with a RELATIVE segment,
//   B) serves an ABSOLUTE segment URL referenced by that playlist.
// Both refuse any request without the Referer header, so playback succeeds only
// when the loopback proxy routes the manifest children and attaches headers.
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const http = require("node:http");
const { spawn } = require("node:child_process");
const { listen, until, sleep, login } = require("./tauri-torrent-stream-live.cjs");

// Local CDP client: the shared helper cannot report console output, and a
// rejected play call is invisible without it.
async function connectLogging(target, logs) {
  const ws = new WebSocket(target.webSocketDebuggerUrl);
  await new Promise((resolve, reject) => {
    ws.addEventListener("open", resolve, { once: true });
    ws.addEventListener("error", reject, { once: true });
  });
  let seq = 0;
  const pending = new Map();
  ws.addEventListener("message", (event) => {
    const packet = JSON.parse(event.data);
    if (packet.method === "Runtime.consoleAPICalled") {
      logs.push({
        kind: packet.params.type,
        text: (packet.params.args || [])
          .map((arg) => (arg.value !== undefined ? String(arg.value) : arg.description || arg.type))
          .join(" "),
      });
    }
    if (packet.method === "Runtime.exceptionThrown") {
      logs.push({
        kind: "exception",
        text:
          packet.params.exceptionDetails?.exception?.description ||
          packet.params.exceptionDetails?.text,
      });
    }
    const op = pending.get(packet.id);
    if (!op) return;
    pending.delete(packet.id);
    clearTimeout(op.timer);
    if (packet.error) op.reject(new Error(packet.error.message));
    else op.resolve(packet.result);
  });
  const send = (method, params) =>
    new Promise((resolve, reject) => {
      const id = ++seq;
      const timer = setTimeout(() => {
        pending.delete(id);
        reject(new Error("CDP timeout: " + method));
      }, 45000);
      pending.set(id, { resolve, reject, timer });
      ws.send(JSON.stringify({ id, method, params }));
    });
  await send("Runtime.enable", {});
  return {
    close: () => ws.close(),
    async evaluate(expression) {
      const result = await send("Runtime.evaluate", {
        expression,
        awaitPromise: true,
        returnByValue: true,
      });
      if (result.exceptionDetails) {
        throw new Error(
          result.exceptionDetails.exception?.description || result.exceptionDetails.text,
        );
      }
      return result.result.value;
    },
  };
}

const exe = process.env.LAMPA_WINDOWS_EXE;
const media = process.env.LAMPA_HLS_QA
  ? path.join(process.env.LAMPA_HLS_QA, "seg1.ts")
  : path.resolve(__dirname, "../../.tmp/hls-qa/seg1.ts");
const scratch = path.resolve(__dirname, "../../.tmp/tauri-hls-headers-" + Date.now());
const REFERER = "https://player.test/";

async function main() {
  assert.ok(exe && fs.existsSync(exe), "Set LAMPA_WINDOWS_EXE");
  assert.ok(fs.existsSync(media), `HLS QA segment is missing: ${media}`);
  const segment = fs.readFileSync(media);

  let url = process.env.LAMPA_TEST_SERVER;
  if (!url) {
    const config = path.join(process.env.APPDATA, "com.lampa.desktop", "config.json");
    url = JSON.parse(fs.readFileSync(config, "utf8")).lampaUrl;
  }
  const origin = new URL(url).origin;

  const log = [];
  const seen = (server, req) => {
    const referer = req.headers.referer || null;
    log.push({ server, url: req.url, referer, authorized: referer === REFERER });
    return referer === REFERER;
  };
  const absolute = http.createServer((req, res) => {
    if (!seen("absolute", req)) {
      res.writeHead(403, { "Content-Length": 0 });
      res.end();
      return;
    }
    if (req.url.startsWith("/abs/seg2.ts")) {
      res.writeHead(200, { "Content-Type": "video/mp2t", "Content-Length": segment.length });
      res.end(segment);
      return;
    }
    res.writeHead(404, { "Content-Length": 0 });
    res.end();
  });
  const absolutePort = await listen(absolute);
  const playlist = [
    "#EXTM3U",
    "#EXT-X-VERSION:3",
    "#EXT-X-TARGETDURATION:2",
    "#EXT-X-MEDIA-SEQUENCE:0",
    "#EXTINF:2.0,",
    "seg1.ts",
    "#EXTINF:2.0,",
    `http://127.0.0.1:${absolutePort}/abs/seg2.ts`,
    "#EXT-X-ENDLIST",
    "",
  ].join("\n");
  const playlistBody = Buffer.from(playlist, "utf8");
  const manifest = http.createServer((req, res) => {
    if (!seen("manifest", req)) {
      res.writeHead(403, { "Content-Length": 0 });
      res.end();
      return;
    }
    if (req.url.startsWith("/live/master.m3u8")) {
      res.writeHead(200, {
        "Content-Type": "application/vnd.apple.mpegurl",
        "Content-Length": playlistBody.length,
      });
      res.end(playlistBody);
      return;
    }
    if (req.url.startsWith("/live/seg1.ts")) {
      res.writeHead(200, { "Content-Type": "video/mp2t", "Content-Length": segment.length });
      res.end(segment);
      return;
    }
    res.writeHead(404, { "Content-Length": 0 });
    res.end();
  });
  const stream = `http://127.0.0.1:${await listen(manifest)}/live/master.m3u8`;

  fs.mkdirSync(path.join(scratch, "profile/LampaData"), { recursive: true });
  fs.mkdirSync(path.join(scratch, "webview2"), { recursive: true });
  fs.writeFileSync(
    path.join(scratch, "profile/LampaData/config.json"),
    JSON.stringify({ lampaUrl: url, fullscreenMode: "never" }),
  );
  const socket = http.createServer();
  const port = await listen(socket);
  await new Promise((resolve) => socket.close(resolve));

  const child = spawn(exe, [], {
    cwd: path.dirname(exe),
    env: {
      ...process.env,
      NODE_ENV: "",
      PORTABLE_EXECUTABLE_DIR: path.join(scratch, "profile"),
      WEBVIEW2_USER_DATA_FOLDER: path.join(scratch, "webview2"),
      WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS: `--remote-debugging-port=${port} --remote-allow-origins=*`,
      LAMPA_LIBMPV: path.resolve(__dirname, "../src-tauri/resources/libmpv-2.dll"),
      TEMP: scratch,
      TMP: scratch,
    },
    stdio: ["ignore", "pipe", "pipe"],
  });
  for (const pipe of [child.stdout, child.stderr]) {
    pipe.on("data", (data) => fs.appendFileSync(path.join(scratch, "app.log"), data));
  }

  let client;
  const consoleLog = [];
  try {
    const target = await until(
      async () =>
        (
          await (
            await fetch(`http://127.0.0.1:${port}/json/list`, { signal: AbortSignal.timeout(1000) })
          ).json()
        ).find((entry) => entry.type === "page" && entry.url.startsWith(origin)),
      "Lampa document",
      60000,
    );
    client = await connectLogging(target, consoleLog);
    await until(
      () =>
        client.evaluate(
          "location.protocol.startsWith('http') && location.hostname!=='tauri.localhost' && !!document.body && !!window.Lampa && typeof localStorage.getItem('language')!=='undefined'",
        ),
      "Lampa document storage",
      45000,
    );
    await client.evaluate(
      "if (!localStorage.getItem('language')) { localStorage.setItem('language','ru'); localStorage.setItem('tmdb_lang','ru'); setTimeout(()=>location.reload(),50); } true",
    );
    await login(client);
    await until(
      () =>
        client.evaluate(
          `window.appready===true && !!window.Lampa?.PlayerVideo?.verifyTube && !!Lampa.PlayerVideo.verifyTube(${JSON.stringify(stream)}) && !!Lampa.Player?.render?.()?.length`,
        ),
      "Real Lampa registered the MPV tube",
      90000,
    );
    const playResult = await client.evaluate(
      `(async()=>{try{Lampa.Storage.set('player_timecode','again');Lampa.Player.runas('inner');await Lampa.Player.play({url:${JSON.stringify(stream)},headers:${JSON.stringify({ Referer: REFERER })},title:'HLS headers test',timeline:{time:0,percent:0,duration:4},card:{id:0,title:'HLS headers test'}});return 'resolved'}catch(error){return 'rejected: '+(error&&error.message||error)}})()`,
    );
    if (!String(playResult).startsWith("resolved")) {
      throw new Error(`Lampa.Player.play did not start: ${playResult}`);
    }
    const playing = await until(
      () =>
        client.evaluate(`(async()=>{const s=await __TAURI__.core.invoke('native_player_status',{request:{}});return s.ready && s.currentTime>0.3 && Lampa.Player.opened() && document.documentElement.classList.contains('lampa-native-mpv-ready') ? {position:s.currentTime,duration:s.duration,state:s.state,tube:Lampa.PlayerVideo.video().tagName} : false})()`),
      "native HLS playback",
      60000,
    );
    assert.equal(playing.tube, "DIV");
    assert.ok(playing.position > 0.3, "playback position did not advance");
    assert.ok(playing.duration >= 3.5, `manifest duration was ${playing.duration}`);

    const manifestRequests = log.filter((entry) => entry.server === "manifest");
    const absoluteRequests = log.filter((entry) => entry.server === "absolute");
    assert.ok(
      manifestRequests.some((entry) => entry.url.startsWith("/live/master.m3u8") && entry.authorized),
      `manifest was not fetched with headers: ${JSON.stringify(manifestRequests)}`,
    );
    assert.ok(
      manifestRequests.some((entry) => entry.url.startsWith("/live/seg1.ts") && entry.authorized),
      `relative segment was not fetched with headers: ${JSON.stringify(manifestRequests)}`,
    );
    assert.ok(
      absoluteRequests.some((entry) => entry.url.startsWith("/abs/seg2.ts") && entry.authorized),
      `absolute segment was not fetched with headers: ${JSON.stringify(absoluteRequests)}`,
    );

    await client.evaluate("Lampa.Player.close(); true");
    await until(
      () =>
        client.evaluate(`(async()=>{const s=await __TAURI__.core.invoke('native_player_status',{request:{}});return s.state==='idle' && !Lampa.Player.opened()})()`),
      "close and restore library",
      15000,
    );
    console.log(JSON.stringify({ result: "PASS", stream, playing, requests: log, scratch }, null, 2));
  } catch (error) {
    if (client) {
      try {
        console.error(
          JSON.stringify(
            await client.evaluate(`(async()=>{const s=await __TAURI__.core.invoke('native_player_status',{request:{}});return {state:s.state,ready:s.ready,currentTime:s.currentTime,error:s.error,appready:window.appready,opened:Lampa.Player.opened(),classes:document.documentElement.className,body:document.body.innerText.slice(0,300)}})()`),
          ),
        );
      } catch {}
    }
    console.error("requests:", JSON.stringify(log));
    console.error("console:", JSON.stringify(consoleLog));
    throw error;
  } finally {
    client?.close();
    child.kill();
    manifest.closeAllConnections();
    manifest.close();
    absolute.closeAllConnections();
    absolute.close();
  }
}

if (require.main === module) {
  main().catch((error) => {
    console.error(error.stack || error.message);
    process.exitCode = 1;
  });
}
