const { test } = require("node:test");
const assert = require("node:assert/strict");
const { EventEmitter } = require("node:events");
const { Readable } = require("node:stream");
const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");

// Simulate Electron's asynchronous response event, including its UTF-16
// strings. No external plugin, user profile, or network access is needed.
function fixture() {
  const session = { defaultSession: {} };
  const requests = [];
  const net = {
    request(options) {
      assert.equal(options.bypassCustomProtocolHandlers, true);
      assert.equal(options.session, session.defaultSession);
      const req = Object.assign(new EventEmitter(), {
        headers: new Headers(),
        setHeader(name, value) {
          this.headers.set(name, value);
        },
        end() {},
        aborts: 0,
        abort() {
          this.aborts++;
        },
      });
      requests.push(req);
      return req;
    },
  };
  const module = { exports: {} };
  vm.runInNewContext(
    fs.readFileSync(
      path.join(__dirname, "../src/modules/electronNetFetch.js"),
      "utf8",
    ),
    {
      module,
      require: (name) =>
        name === "electron"
          ? { app: { isReady: () => true }, net, session }
          : require(name),
      Request,
      URL,
      Response,
      Headers,
      AbortController,
      AbortSignal,
      ReadableStream,
      DOMException,
      setTimeout,
      clearTimeout,
    },
  );
  return function exchange(
    headers,
    input = "https://example.invalid/plugin.js",
  ) {
    const promise = module.exports.electronNetFetch(input);
    promise.catch(() => {});
    const req = requests.at(-1);
    const response = Object.assign(
      Readable.from([Buffer.from("ok")], { objectMode: false }),
      { headers, statusCode: 200, statusMessage: "OK" },
    );
    assert.doesNotThrow(() => req.emit("response", response));
    return { req, promise };
  };
}

const embed = "https://www.youtube.com/embed/JeldQrJB4l4?enablejsapi=1";
const bridge = "https://yumata.github.io/lampa/youtube.html?private=1";

async function referer(url = embed, options = {}) {
  const input = new Request(url, { referrer: bridge, ...options });
  const { req, promise } = fixture()({}, input);
  await (await promise).text();
  return req.headers.get("referer");
}

test("YouTube embeds receive only the Lampa bridge origin", async () => {
  assert.equal(await referer(), "https://yumata.github.io/");
  assert.equal(
    await referer(embed.replace("youtube.com", "youtube-nocookie.com"), {
      referrer: "https://yumata.github.io/",
    }),
    "https://yumata.github.io/",
  );
});

test("preserve an explicit Referer and respect referrer restrictions", async () => {
  const existing = "https://example.invalid/";
  assert.equal(
    await referer(embed, { headers: { Referer: existing } }),
    existing,
  );
  for (const options of [
    { referrerPolicy: "no-referrer" },
    { referrerPolicy: "same-origin" },
    { referrer: "" },
    { referrer: "about:client" },
    { referrer: "https://yumata.github.io.example.invalid/" },
    { method: "POST" },
  ]) {
    assert.equal(await referer(embed, options), null);
  }
});

test("leave non-embed destinations alone", async () => {
  for (const url of [
    "https://www.youtube.com/iframe_api",
    "https://www.youtube.com/embedder/video",
    "https://www.youtube.com.example.invalid/embed/video",
    "https://www.youtube.com:8443/embed/video",
    "http://www.youtube.com/embed/video",
  ]) {
    assert.equal(await referer(url), null);
  }
});

test("a non-ByteString Lampac label does not hide the body or other headers", async () => {
  const exchange = fixture();
  const label = "\u{1f30d} QA";
  assert.equal(label.charCodeAt(0), 55356);
  const { req, promise } = exchange({
    "X-Lampac-Server": label,
    "content-type": "application/javascript",
    "content-security-policy": "default-src 'none'",
  });
  const result = await promise;
  assert.equal(result.headers.has("x-lampac-server"), false);
  assert.equal(result.headers.get("content-type"), "application/javascript");
  assert.equal(
    result.headers.get("content-security-policy"),
    "default-src 'none'",
  );
  assert.equal(await result.text(), "ok");
  assert.equal(req.aborts, 0);
});

test("valid Latin-1 server labels stay intact", async () => {
  const { promise } = fixture()({ "x-lampac-server": "caf\u00e9" });
  const result = await promise;
  assert.equal(result.headers.get("x-lampac-server"), "caf\u00e9");
  assert.equal(await result.text(), "ok");
});

test("unrelated invalid headers reject only the affected request", async () => {
  const exchange = fixture();
  const { req, promise } = exchange({ "x-other": "\u{1f30d}" });
  await assert.rejects(promise, TypeError);
  assert.equal(req.aborts, 1);
  assert.equal(await (await exchange({}).promise).text(), "ok");
});
