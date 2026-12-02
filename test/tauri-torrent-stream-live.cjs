// Windows integration test: a local HTTP server emulates slow TorrServer startup
// and byte-range streaming using a small, existing codec QA sample.
const assert = require("node:assert/strict");
const fs = require("node:fs");
const http = require("node:http");
const path = require("node:path");
const { spawn, execFileSync } = require("node:child_process");

const exe = process.env.LAMPA_WINDOWS_EXE;
const media = process.env.LAMPA_DTS_QA || path.resolve(__dirname, "../../.tmp/dts-51-qa.mkv");
const libmpv = path.resolve(__dirname, "../src-tauri/resources/libmpv-2.dll");
const scratch = path.resolve(__dirname, "../../.tmp/tauri-torrent-stream-" + Date.now());
const delay = Number(process.env.LAMPA_STREAM_DELAY_MS || 23000);
const sleep = (ms) => new Promise(resolve => setTimeout(resolve, ms));

async function listen(server) {
  await new Promise(resolve => server.listen(0, "127.0.0.1", resolve));
  return server.address().port;
}

async function until(fn, description, ms = 60000) {
  const end = Date.now() + ms;
  let last;
  do {
    try { if (last = await fn()) return last; } catch (error) { last = String(error); }
    await sleep(200);
  } while (Date.now() < end);
  throw new Error(description + ": " + JSON.stringify(last));
}

function nativeWindows(pid, scratchDir = scratch) {
  const script = `Add-Type -TypeDefinition @'
using System;
using System.Text;
using System.Collections.Generic;
using System.Runtime.InteropServices;
public static class NativeVideoCheck {
  private delegate bool EnumProc(IntPtr h, IntPtr l);
  [DllImport("user32.dll")] private static extern bool EnumWindows(EnumProc fn, IntPtr l);
  [DllImport("user32.dll")] private static extern bool EnumChildWindows(IntPtr parent, EnumProc fn, IntPtr l);
  [DllImport("user32.dll")] private static extern uint GetWindowThreadProcessId(IntPtr h, out uint pid);
  [DllImport("user32.dll", CharSet=CharSet.Unicode)] private static extern int GetWindowText(IntPtr h, StringBuilder s, int max);
  [DllImport("user32.dll")] private static extern bool IsWindowVisible(IntPtr h);
  public static int[] Count(uint target) {
    int total=0, visible=0, topLevel=0;
    Func<IntPtr,bool> count=(h)=>{uint pid; GetWindowThreadProcessId(h,out pid); if(pid!=target)return false; var s=new StringBuilder(256); GetWindowText(h,s,256); if(s.ToString()!="Lampa native video")return false; total++; if(IsWindowVisible(h))visible++; return true;};
    EnumWindows((h,l)=> { uint pid; GetWindowThreadProcessId(h,out pid); if(pid==target){if(count(h))topLevel++; EnumChildWindows(h,(c,p)=>{count(c);return true;},IntPtr.Zero);} return true; },IntPtr.Zero);
    return new int[]{total,visible,topLevel};
  }
}
'@
[NativeVideoCheck]::Count(${Number(pid)}) -join ','`;
  const result = execFileSync("powershell.exe", ["-NoProfile", "-NonInteractive", "-Command", script], { encoding: "utf8", windowsHide: true, env: { ...process.env, TEMP: scratchDir, TMP: scratchDir } });
  const [total, visible, topLevel] = result.trim().split(",").map(Number);
  return { total, visible, topLevel };
}

async function connect(target) {
  const ws = new WebSocket(target.webSocketDebuggerUrl);
  await new Promise((resolve, reject) => {
    ws.addEventListener("open", resolve, { once: true });
    ws.addEventListener("error", reject, { once: true });
  });
  let seq = 0;
  const pending = new Map();
  ws.addEventListener("message", event => {
    const packet = JSON.parse(event.data);
    const op = pending.get(packet.id);
    if (!op) return;
    pending.delete(packet.id);
    clearTimeout(op.timer);
    if (packet.error) op.reject(new Error(packet.error.message)); else op.resolve(packet.result);
  });
  return {
    close: () => ws.close(),
    async evaluate(expression) {
      const result = await new Promise((resolve, reject) => {
        const id = ++seq;
        const timer = setTimeout(() => { pending.delete(id); reject(new Error("CDP timeout")); }, 45000);
        pending.set(id, { resolve, reject, timer });
        ws.send(JSON.stringify({ id, method: "Runtime.evaluate", params: { expression, awaitPromise: true, returnByValue: true } }));
      });
      if (result.exceptionDetails) throw new Error(result.exceptionDetails.exception?.description || result.exceptionDetails.text);
      return result.result.value;
    },
  };
}

async function main() {
  assert.equal(process.platform, "win32");
  assert.ok(exe && fs.existsSync(exe), "Set LAMPA_WINDOWS_EXE to the new executable");
  assert.ok(fs.existsSync(media), media);
  const size = fs.statSync(media).size;
  let firstMedia = true;
  let firstResponseAt = 0;
  const requests = [];
  const server = http.createServer(async (req, res) => {
    if (req.url === "/") { res.writeHead(200, { "Content-Type": "text/html" }); res.end("<!doctype html><title>Lampa stream QA</title><style>html,body{background:transparent;color:white;margin:0}b{position:fixed;bottom:15%;left:10%;font:32px sans-serif;background:#222;padding:16px}</style><body><b>Native video + web controls</b></body>"); return; }
    if (req.url === "/error") { res.writeHead(503); res.end("Unavailable"); return; }
    if (!req.url.startsWith("/stream/movie.mkv?")) { res.writeHead(404); res.end(); return; }
    const q = new URL(req.url, "http://127.0.0.1").searchParams;
    requests.push({ range: req.headers.range || null, authorized: req.headers.authorization === "Basic dGVzdDp0ZXN0", play: q.has("play"), signed: q.get("pidtor_ts") === "a/b=" });
    if (!requests.at(-1).authorized) { res.writeHead(401); res.end(); return; }
    if (firstMedia) { firstMedia = false; await sleep(delay); firstResponseAt = Date.now(); }
    if (res.destroyed) return;
    const range = /^bytes=(\d+)-(\d*)$/.exec(req.headers.range || "");
    const start = range ? Number(range[1]) : 0;
    const end = range && range[2] ? Math.min(Number(range[2]), size - 1) : size - 1;
    if (start >= size || end < start) { res.writeHead(416, { "Content-Range": `bytes */${size}` }); res.end(); return; }
    res.writeHead(range ? 206 : 200, { "Content-Type": "video/x-matroska", "Accept-Ranges": "bytes", "Content-Length": end-start+1, ...(range ? { "Content-Range": `bytes ${start}-${end}/${size}` } : {}) });
    if (req.method === "HEAD") res.end(); else fs.createReadStream(media, { start, end }).pipe(res);
  });
  const origin = `http://127.0.0.1:${await listen(server)}`;
  const portSocket = http.createServer();
  const cdpPort = await listen(portSocket);
  await new Promise(resolve => portSocket.close(resolve));
  fs.mkdirSync(path.join(scratch, "profile/LampaData"), { recursive: true });
  fs.mkdirSync(path.join(scratch, "webview2"), { recursive: true });
  fs.writeFileSync(path.join(scratch, "profile/LampaData/config.json"), JSON.stringify({ lampaUrl: origin + "/", fullscreenMode: "never" }));
  const child = spawn(exe, [], { cwd: path.dirname(exe), env: { ...process.env, NODE_ENV: "", PORTABLE_EXECUTABLE_DIR: path.join(scratch, "profile"), WEBVIEW2_USER_DATA_FOLDER: path.join(scratch, "webview2"), WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS: `--remote-debugging-port=${cdpPort} --remote-allow-origins=*`, LAMPA_LIBMPV: libmpv, RUST_LOG: "warn", TEMP: scratch, TMP: scratch }, stdio: ["ignore", "pipe", "pipe"] });
  for (const stream of [child.stdout, child.stderr]) stream.on("data", data => fs.appendFileSync(path.join(scratch, "app.log"), data));
  let client;
  try {
    const target = await until(async () => (await (await fetch(`http://127.0.0.1:${cdpPort}/json/list`, { signal: AbortSignal.timeout(1000) })).json()).find(x => x.type === "page" && x.url.startsWith(origin)), "WebView target");
    client = await connect(target);
    await until(() => client.evaluate("!!window.LampaNativePlayer && !!window.__TAURI__?.core?.invoke"), "native bridge");
    await client.evaluate(`(async()=>{window.qaEvents=[]; window.qaNative=[]; await __TAURI__.event.listen('native-player-event', e=>{const p=e.payload; if(['ready','error','ended'].includes(p.type))qaNative.push({type:p.type,sessionId:p.sessionId,code:p.data?.code,state:p.data?.state});}); LampaNativePlayer.on('error', e=>qaEvents.push({type:'error',code:e.code})); LampaNativePlayer.on('ready', e=>qaEvents.push({type:'ready'})); return true;})()`);
    const startedAt = Date.now();
    const play = client.evaluate(`LampaNativePlayer.play(${JSON.stringify({ url: origin + "/stream/movie.mkv?link=fixture&index=0&pidtor_ts=a%2Fb%3D&play", headers: { Authorization: "Basic dGVzdDp0ZXN0", Referer: origin }, title: "Slow stream QA", autoplay: true, rect: { x: 60, y: 60, width: 960, height: 540 } })})`);
    await until(() => requests.length > 0, "first upstream request", 15000);
    const during = nativeWindows(child.pid);
    assert.ok(during.total >= 1, JSON.stringify(during));
    assert.equal(during.visible, 0, "Native window must stay hidden while the server is buffering");
    assert.equal(during.topLevel, 0, "Native video must be a child of Lampa");
    await play;
    const playing = await until(async () => {
      const status = await client.evaluate("__TAURI__.core.invoke('native_player_status',{request:{}})");
      return status.ready && status.currentTime > 0.5 && status.paused === false ? status : false;
    }, "slow HTTP playback", delay + 35000);
    const shown = nativeWindows(child.pid);
    assert.ok(shown.visible >= 1, JSON.stringify(shown));
    assert.equal(shown.topLevel, 0);
    assert.ok(firstResponseAt - startedAt >= delay - 100, "Initial response did not exercise slow startup");
    assert.ok(requests.every(x => x.authorized && x.play && x.signed));
    assert.ok(requests.some(x => x.range));
    if (process.env.LAMPA_RENDER_QA === "1") {
      await client.evaluate("LampaNativePlayer.command('pause',{})");
      await sleep(200);
      require("./tauri-integrated-player-live.cjs").capture(child.pid,"transparent-native-video",scratch);
    }
    if (process.env.LAMPA_RENDER_QA === "2") {
      const capture = require("./tauri-integrated-player-live.cjs").capture;
      await client.evaluate("LampaNativePlayer.command('pause',{})");
      const script = `Add-Type -TypeDefinition @'
using System; using System.Text; using System.Runtime.InteropServices;
public static class RenderQA {
 public delegate bool EnumProc(IntPtr h,IntPtr l);
 [DllImport("user32.dll")] public static extern bool EnumChildWindows(IntPtr p,EnumProc f,IntPtr l);
 [DllImport("user32.dll",CharSet=CharSet.Unicode)] public static extern int GetWindowText(IntPtr h,StringBuilder s,int n);
 [DllImport("user32.dll",CharSet=CharSet.Unicode)] public static extern int GetClassName(IntPtr h,StringBuilder s,int n);
 [DllImport("user32.dll")] public static extern IntPtr GetParent(IntPtr h);
 [DllImport("user32.dll")] public static extern int GetWindowLong(IntPtr h,int n);
 [DllImport("user32.dll")] public static extern int SetWindowLong(IntPtr h,int n,int v);
 [DllImport("user32.dll")] public static extern bool SetWindowPos(IntPtr h,IntPtr after,int x,int y,int w,int hh,uint flags);
 [DllImport("user32.dll")] public static extern IntPtr SetParent(IntPtr h,IntPtr p);
 [DllImport("user32.dll")] public static extern bool IsWindowVisible(IntPtr h);
 public static void Dump(IntPtr root,bool change) {
  EnumChildWindows(root,(h,l)=>{var s=new StringBuilder(128);var c=new StringBuilder(128);GetWindowText(h,s,128);GetClassName(h,c,128);int style=GetWindowLong(h,-16); Console.WriteLine(h.ToInt64()+" parent="+GetParent(h).ToInt64()+" class="+c+" title="+s+" style="+style.ToString("X8")+" visible="+IsWindowVisible(h)); if(change && s.ToString()=="Lampa native video"){SetWindowLong(h,-16,style&~0x04000000);SetWindowPos(h,new IntPtr(1),0,0,0,0,0x33);} return true;},IntPtr.Zero);
 }
}
'@
$h=(Get-Process -Id ${Number(child.pid)}).MainWindowHandle
[RenderQA]::Dump($h,$true)`;
      console.log(execFileSync("powershell.exe",["-NoProfile","-NonInteractive","-Command",script],{encoding:"utf8",windowsHide:true,env:{...process.env,TEMP:scratch,TMP:scratch}}));
      await client.evaluate("LampaNativePlayer.command('play',{})"); await sleep(500);
      capture(child.pid,"no-sibling-clipping",scratch);
      await client.evaluate("LampaNativePlayer.command('pause',{})");
    }
    console.log(JSON.stringify({slowStream: "PASS", delay, during, shown, position: playing.currentTime}));
    await client.evaluate("LampaNativePlayer.command('stop',{})");
    await until(() => nativeWindows(child.pid).total === 0, "native window released after stop");
    await client.evaluate(`LampaNativePlayer.play(${JSON.stringify({ url: origin + "/error", headers: { Referer: origin } })})`);
    try { await until(() => client.evaluate("qaEvents.some(e=>e.type==='error')"), "fatal HTTP error", 10000); }
    catch(error) {
      console.error(JSON.stringify(await client.evaluate(`(async()=>{const s=await __TAURI__.core.invoke('native_player_status',{request:{}}); const b=await LampaNativePlayer.status(); return {events:qaEvents, nativeEvents:qaNative, state:s.state, ready:s.ready, sessionId:s.sessionId, bridgeState:b.state};})()`)));
      throw error;
    }
    await until(() => nativeWindows(child.pid).total === 0, "native window released after failure");
    console.log(JSON.stringify({ result: "PASS", delayMs: delay, windowDuringBuffering: during, windowDuringPlayback: shown, position: playing.currentTime, audio: playing.audio?.filter(x=>x.selected).map(x=>x.codec), rangeRequests: requests.length, releasedOnError: true, scratch }, null, 2));
  } finally {
    client?.close();
    child.kill();
    server.closeAllConnections();
    server.close();
  }
}

// lampac.art asks fresh WebView profiles to authenticate before Lampa is usable.
// The public CUB login is password-based; tests seed it here instead of copying
// a real user profile.
async function login(client, password = process.env.LAMPA_CUB_PASSWORD || "codex") {
  const isGate = async () => {
    try {
      return await client.evaluate(
        "document.body.innerText.includes('Вход по паролю') || document.body.innerText.includes('Аккаунт в CUB')",
      );
    } catch {
      return false;
    }
  };
  if (!(await isGate())) {
    try {
      await until(isGate, "login gate", 45000);
    } catch {
      return; // No gate: the profile is already authenticated.
    }
  }
  await client.evaluate(
    `(() => { const el = [...document.querySelectorAll('.simple-button')].find(el => /Вход по паролю/.test(el.textContent || '')); if (el) { el.click(); return true; } return false; })()`,
  );
  await until(
    () => client.evaluate("!!document.querySelector('input.simple-keyboard-input')"),
    "password prompt",
    20000,
  );
  await client.evaluate(
    `(() => { const i = document.querySelector('input.simple-keyboard-input'); const setter = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value').set; setter.call(i, ${JSON.stringify(password)}); i.dispatchEvent(new Event('input', { bubbles: true })); const b = document.querySelector('.simple-keyboard-buttons__enter'); if (b) b.click(); return true; })()`,
  );
  await until(
    () =>
      client.evaluate(
        "!document.body.innerText.includes('Вход по паролю') && window.appready === true",
      ),
    "authenticated Lampa",
    90000,
  );
}

module.exports = { listen, until, nativeWindows, connect, sleep, login };
if (require.main === module) main().catch(error => { console.error(error); process.exitCode = 1; });
