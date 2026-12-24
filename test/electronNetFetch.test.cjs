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
        setHeader() {},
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
  return function exchange(headers) {
    const promise = module.exports.electronNetFetch(
      "https://example.invalid/plugin.js",
    );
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
