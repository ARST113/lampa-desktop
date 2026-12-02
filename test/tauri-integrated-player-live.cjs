// Exercise the genuine Lampa player UI against a local, generated codec sample.
// The configured server is read without copying any user profile or credentials.
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const http = require("node:http");
const { spawn, execFileSync } = require("node:child_process");
const { listen, until, nativeWindows, connect, sleep, login } = require("./tauri-torrent-stream-live.cjs");
const exe = process.env.LAMPA_WINDOWS_EXE;
const media = process.env.LAMPA_DTS_QA || path.resolve(__dirname, "../../.tmp/dts-51-qa.mkv");
const scratch = path.resolve(__dirname, "../../.tmp/tauri-integrated-player-" + Date.now());

function capture(pid, name, dir = scratch) {
  const command = `Add-Type -AssemblyName System.Drawing
Add-Type -TypeDefinition @'
using System; using System.Runtime.InteropServices;
public static class ScreenQA {
 [StructLayout(LayoutKind.Sequential)] public struct RECT { public int Left,Top,Right,Bottom; }
 [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr h,out RECT r);
 [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr h);
 [DllImport("user32.dll")] public static extern bool SetProcessDPIAware();
}
'@
[void][ScreenQA]::SetProcessDPIAware()
$h=(Get-Process -Id ${Number(pid)}).MainWindowHandle
[void][ScreenQA]::SetForegroundWindow($h)
Start-Sleep -Milliseconds 250
$r=New-Object ScreenQA+RECT
[void][ScreenQA]::GetWindowRect($h,[ref]$r)
$bmp=New-Object Drawing.Bitmap ($r.Right-$r.Left),($r.Bottom-$r.Top)
$g=[Drawing.Graphics]::FromImage($bmp)
$g.CopyFromScreen($r.Left,$r.Top,0,0,$bmp.Size)
$bmp.Save('${path.join(dir,name+".png").replace(/'/g,"''")}',[Drawing.Imaging.ImageFormat]::Png)
$g.Dispose();$bmp.Dispose()`;
  execFileSync("powershell.exe", ["-NoProfile", "-NonInteractive", "-Command", command], { windowsHide: true, env: { ...process.env, TEMP: dir, TMP: dir } });
}

// Verify actual on-screen pixels, not just the decoder status.
function assertVisibleVideo(name, dir = scratch) {
  const file = path.join(dir,name+".png").replace(/'/g,"''");
  const command = `Add-Type -AssemblyName System.Drawing
$img=New-Object Drawing.Bitmap '${file}'
$red=0;$green=0;$blue=0;$cyan=0;$magenta=0
for($y=[int]($img.Height*0.25);$y -lt $img.Height*0.7;$y+=16){for($x=[int]($img.Width*0.07);$x -lt $img.Width*0.93;$x+=16){$c=$img.GetPixel($x,$y);if($c.R -gt 100 -and $c.G -lt 65 -and $c.B -lt 65){$red++};if($c.G -gt 100 -and $c.R -lt 65 -and $c.B -lt 65){$green++};if($c.B -gt 100 -and $c.R -lt 65 -and $c.G -lt 65){$blue++};if($c.G -gt 100 -and $c.B -gt 100 -and $c.R -lt 65){$cyan++};if($c.R -gt 100 -and $c.B -gt 100 -and $c.G -lt 65){$magenta++}}}
$img.Dispose(); @($red,$green,$blue,$cyan,$magenta) -join ','`;
  const values=execFileSync("powershell.exe",["-NoProfile","-NonInteractive","-Command",command],{encoding:"utf8",windowsHide:true,env:{...process.env,TEMP:dir,TMP:dir}}).trim().split(",").map(Number);
  assert.ok(values.filter(n=>n>20).length>=4,`Video bars missing from captured window: ${values}`);
  return values;
}

async function main() {
  assert.ok(exe && fs.existsSync(exe), "Set LAMPA_WINDOWS_EXE");
  assert.ok(fs.existsSync(media), media);
  let url = process.env.LAMPA_TEST_SERVER;
  if (!url) {
    const config = path.join(process.env.APPDATA, "com.lampa.desktop", "config.json");
    url = JSON.parse(fs.readFileSync(config, "utf8")).lampaUrl;
  }
  const origin = new URL(url).origin;
  fs.mkdirSync(path.join(scratch,"profile/LampaData"), { recursive: true });
  fs.mkdirSync(path.join(scratch,"webview2"), { recursive: true });
  fs.writeFileSync(path.join(scratch,"profile/LampaData/config.json"), JSON.stringify({ lampaUrl: url, fullscreenMode: "never" }));
  const size = fs.statSync(media).size;
  const server = http.createServer((req,res) => {
    if (!req.url.startsWith("/sample.mkv")) { res.writeHead(404); res.end(); return; }
    const range = /^bytes=(\d+)-(\d*)$/.exec(req.headers.range || "");
    const start = range ? Number(range[1]) : 0;
    const end = range && range[2] ? Math.min(Number(range[2]),size-1) : size-1;
    if (start >= size || end < start) { res.writeHead(416,{"Content-Range":`bytes */${size}`}); res.end(); return; }
    res.writeHead(range ? 206 : 200, { "Content-Type":"video/x-matroska", "Accept-Ranges":"bytes", "Content-Length":end-start+1, ...(range ? {"Content-Range":`bytes ${start}-${end}/${size}`} : {}) });
    if (req.method === "HEAD") res.end(); else fs.createReadStream(media,{start,end}).pipe(res);
  });
  const stream = `http://127.0.0.1:${await listen(server)}/sample.mkv`;
  const socket = http.createServer(); const port = await listen(socket); await new Promise(resolve=>socket.close(resolve));
  const child = spawn(exe, [], { cwd: path.dirname(exe), env: { ...process.env, NODE_ENV:"", PORTABLE_EXECUTABLE_DIR:path.join(scratch,"profile"), WEBVIEW2_USER_DATA_FOLDER:path.join(scratch,"webview2"), WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS:`--remote-debugging-port=${port} --remote-allow-origins=*`, LAMPA_LIBMPV:path.resolve(__dirname,"../src-tauri/resources/libmpv-2.dll"), TEMP:scratch, TMP:scratch }, stdio:["ignore","pipe","pipe"] });
  for (const pipe of [child.stdout,child.stderr]) pipe.on("data",data=>fs.appendFileSync(path.join(scratch,"app.log"),data));
  let client;
  try {
    const target=await until(async()=> (await (await fetch(`http://127.0.0.1:${port}/json/list`,{signal:AbortSignal.timeout(1000)})).json()).find(x=>x.type==="page" && x.url.startsWith(origin)),"Lampa document",45000);
    client=await connect(target);
    // The isolated profile has not chosen a language. Seed only language, as
    // Lampa does in its welcome screen; no settings from the user's profile.
    await until(()=>client.evaluate(`location.protocol.startsWith('http') && location.hostname!=='tauri.localhost' && !!document.body && !!window.Lampa && typeof localStorage.getItem('language')!=='undefined'`),"Lampa document storage",30000);
    await client.evaluate(`if (!localStorage.getItem('language')) { localStorage.setItem('language','ru'); localStorage.setItem('tmdb_lang','ru'); setTimeout(()=>location.reload(),50); } true`);
    await login(client);
    await until(()=>client.evaluate(`window.appready===true && !!window.Lampa?.PlayerVideo?.verifyTube && !!Lampa.PlayerVideo.verifyTube(${JSON.stringify(stream)}) && !!Lampa.Player?.render?.()?.length`),"Real Lampa registered the MPV tube",60000);
    const initial=await client.evaluate(`({tube:Lampa.PlayerVideo.verifyTube(${JSON.stringify(stream)}).name,hasPanel:typeof Lampa.PlayerPanel.show==='function',opened:Lampa.Player.opened(),player:Lampa.Storage.get('player')})`);
    assert.equal(initial.tube,"mpv");
    await client.evaluate(`Lampa.Storage.set('player_timecode','again');Lampa.Player.runas('inner');Lampa.Player.play({url:${JSON.stringify(stream)}, title:'MPV integration test', timeline:{time:0,percent:0,duration:12}, card:{id:0,title:'MPV integration test'}});true`);
    const playing=await until(()=>client.evaluate(`(async()=>{const s=await __TAURI__.core.invoke('native_player_status',{request:{}});return s.ready && s.currentTime>0.3 && Lampa.Player.opened() && document.documentElement.classList.contains('lampa-native-mpv-ready') ? {position:s.currentTime,state:s.state,codec:s.audio?.filter(x=>x.selected).map(x=>x.codec),element:Lampa.PlayerVideo.video().tagName,controller:Lampa.Controller.enabled().name} : false})()`),"Lampa UI and native playback",45000);
    assert.equal(playing.element,"DIV");
    assert.ok(playing.position>0);
    const surfaces=nativeWindows(child.pid,scratch);
    assert.equal(surfaces.topLevel,0);
    assert.equal(surfaces.visible,1);
    await client.evaluate("Lampa.PlayerVideo.pause(); Lampa.PlayerPanel.show();true");
    await until(()=>client.evaluate(`(async()=>{const s=await __TAURI__.core.invoke('native_player_status',{request:{}});return s.paused && document.querySelector('.player').classList.contains('player--panel-visible')})()`),"Pause through the original Lampa controls",10000);
    capture(child.pid,"lampa-player-controls");
    const videoPixels=assertVisibleVideo("lampa-player-controls");
    if (process.env.LAMPA_UI_DIAGNOSTIC === "1") {
      console.log(JSON.stringify(await client.evaluate(`({classes:document.documentElement.className,layers:document.elementsFromPoint(innerWidth/2,innerHeight/2).map(e=>({tag:e.tagName,id:e.id,cl:e.className,bg:getComputedStyle(e).backgroundColor,bgi:getComputedStyle(e).backgroundImage,vis:getComputedStyle(e).visibility,opacity:getComputedStyle(e).opacity})),player:document.querySelector('.player').outerHTML.slice(0,200)})`)));
      await client.evaluate(`let s=document.createElement('style');s.id='qa-transparent';s.textContent='html,body,body *{background-color:transparent!important;background-image:none!important;box-shadow:none!important;} html,body{background:transparent!important;} .player-video__overlay{display:none!important;}';document.head.appendChild(s);true`);
      await sleep(500);
      capture(child.pid,"lampa-player-transparent-debug");
      await client.evaluate("document.getElementById('qa-transparent').remove();true");
    }
    await client.evaluate("Lampa.PlayerVideo.video().currentTime=4;true");
    const seeked=await until(()=>client.evaluate(`(async()=>{const s=await __TAURI__.core.invoke('native_player_status',{request:{}});return Math.abs(s.currentTime-4)<0.6 ? s.currentTime : false})()`),"Seek via the original video interface",10000);
    await client.evaluate("Lampa.PlayerVideo.play(); true");
    await until(()=>client.evaluate(`(async()=>{const s=await __TAURI__.core.invoke('native_player_status',{request:{}});return !s.paused && s.currentTime>4.1})()`),"Resume through Lampa",10000);
    await client.evaluate("Lampa.Player.close(); true");
    await until(()=>client.evaluate(`(async()=>{const s=await __TAURI__.core.invoke('native_player_status',{request:{}});return s.state==='idle' && !Lampa.Player.opened() && !document.documentElement.classList.contains('lampa-native-mpv')})()`),"Close and restore library",10000);
    assert.equal(nativeWindows(child.pid,scratch).total,0);
    console.log(JSON.stringify({result:"PASS",initial,playing,surfaces,videoPixels,seeked,closed:true,scratch},null,2));
  } catch (error) {
    if (client) try { console.error(JSON.stringify(await client.evaluate(`(async()=>{const s=await __TAURI__.core.invoke('native_player_status',{request:{}});return {state:s.state,ready:s.ready,currentTime:s.currentTime,paused:s.paused,appready:window.appready,opened:Lampa.Player.opened(),classes:document.documentElement.className,controller:Lampa.Controller.enabled().name,video:Lampa.PlayerVideo.video()?.tagName,body:document.body.innerText.slice(0,350)}})()`))); } catch {}
    throw error;
  } finally { client?.close(); child.kill(); server.closeAllConnections();server.close(); }
}
module.exports = { capture, assertVisibleVideo };
if (require.main === module) main().catch(error=>{console.error(error.message);process.exitCode=1;});
