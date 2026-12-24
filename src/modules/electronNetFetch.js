// Electron's Chromium network stack avoids the Node.js bundled Undici parser.
// Node 24's global fetch can crash the main process on a paused HTTP/1 parser
// when a peer closes its connection (nodejs/undici#5360).
async function electronNetFetch(input, options = {}) {
  const { app } = require("electron");
  if (!app.isReady()) {
    throw new Error("Electron network requests require app.whenReady()");
  }
  // Keep the custom http(s) handler (subtitle observation and OPTIONS)
  // out of control-plane requests, preventing recursive interception.
  const abort = new AbortController();
  // protocol.handle does not report renderer cancellation before headers.
  // Bound that orphaned request without putting a deadline on video playback.
  const headersTimeout = setTimeout(
    () =>
      abort.abort(
        new DOMException("Server response timed out", "TimeoutError"),
      ),
    30000,
  );
  headersTimeout.unref();
  let response;
  try {
    response = await requestHTTP(input, {
      ...options,
      signal: AbortSignal.any(
        [abort.signal, input?.signal, options.signal].filter(Boolean),
      ),
      bypassCustomProtocolHandlers: true,
    });
  } finally {
    clearTimeout(headersTimeout);
  }
  if (!response.body) return response;

  // Cancelling Electron's response reader alone destroys the IncomingMessage,
  // but leaves its ClientRequest/socket alive. Abort that request explicitly
  // when protocol.handle's consumer stops playback or cancels a preload.
  const reader = response.body.getReader();
  let finished = false;
  const body = new ReadableStream(
    {
      async pull(controller) {
        try {
          const { done, value } = await reader.read();
          if (finished) return;
          if (done) {
            finished = true;
            reader.releaseLock();
            controller.close();
          } else controller.enqueue(value);
        } catch (error) {
          if (!finished) {
            finished = true;
            reader.releaseLock();
            controller.error(error);
          }
          abort.abort(error);
        }
      },
      async cancel(reason) {
        finished = true;
        abort.abort(reason);
        await reader.cancel(reason).catch(() => {});
        reader.releaseLock();
      },
    },
    { highWaterMark: 0 },
  );
  return new Response(body, {
    status: response.status,
    statusText: response.statusText,
    headers: response.headers,
  });
}

module.exports = { electronNetFetch };

// protocol.handle supplies Chromium's referrer separately from the headers.
// Constructing a Request with a new signal resets it to about:client, while
// net.request reads the Referer header. YouTube rejects missing identity (153).
function restoreYouTubeReferer(input, init, req) {
  const referrer = init.referrer ?? input.referrer;
  const policy = init.referrerPolicy ?? input.referrerPolicy;
  if (
    req.method !== "GET" ||
    req.headers.has("referer") ||
    typeof referrer !== "string" ||
    !referrer.startsWith("https://yumata.github.io/") ||
    policy === "no-referrer" ||
    policy === "same-origin"
  )
    return;

  const url = new URL(req.url);
  if (
    (url.origin === "https://www.youtube.com" ||
      url.origin === "https://www.youtube-nocookie.com") &&
    url.pathname.startsWith("/embed/")
  ) {
    req.headers.set("Referer", new URL(referrer).origin + "/");
  }
}

/*
Copyright (c) Electron contributors
Copyright (c) 2013-2020 GitHub Inc.

Permission is hereby granted, free of charge, to any person obtaining
a copy of this software and associated documentation files (the
"Software"), to deal in the Software without restriction, including
without limitation the rights to use, copy, modify, merge, publish,
distribute, sublicense, and/or sell copies of the Software, and to
permit persons to whom the Software is furnished to do so, subject to
the following conditions:

The above copyright notice and this permission notice shall be
included in all copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND,
EXPRESS OR IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF
MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND
NONINFRINGEMENT. IN NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE
LIABLE FOR ANY CLAIM, DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION
OF CONTRACT, TORT OR OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION
WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.
*/
// HTTP(S) adapter based on Electron 44.4.4 fetchWithSession (MIT).
// The request stays on Chromium's default session. In 44.4.4 the built-in
// net.fetch can throw *outside* its promise when headers are not ByteStrings.
function requestHTTP(input, init) {
  const { Readable, Writable } = require("node:stream");
  const { net, session } = require("electron");
  return new Promise((resolve, reject) => {
    const req = new Request(input, init);
    const signal = req.signal;
    if (signal.aborted) {
      if (req.body) req.body.cancel(signal.reason).catch(() => {});
      reject(signal.reason);
      return;
    }
    const origin = req.headers.get("origin") ?? undefined;
    const r = net.request({
      session: session.defaultSession,
      method: req.method,
      url: req.url,
      origin,
      credentials:
        req.credentials === "same-origin" && !origin
          ? "include"
          : req.credentials,
      cache: req.cache,
      redirect: req.redirect,
      referrerPolicy: req.referrerPolicy,
      bypassCustomProtocolHandlers: true,
    });
    let stopped = false;
    const fail = (error) => {
      if (stopped) return;
      stopped = true;
      signal.removeEventListener("abort", onAbort);
      reject(error);
      r.abort();
    };
    const onAbort = () => fail(signal.reason);
    signal.addEventListener("abort", onAbort, { once: true });
    r.on("error", (error) => {
      stopped = true;
      signal.removeEventListener("abort", onAbort);
      reject(error);
    });
    r.once("response", (resp) => {
      if (stopped) return;
      resp.once("close", () => signal.removeEventListener("abort", onAbort));
      try {
        const headers = new Headers();
        for (const [name, value] of Object.entries(resp.headers)) {
          const text = Array.isArray(value) ? value.join(", ") : value;
          // Lampac's optional server label can begin with an emoji. The
          // Chromium response is usable but Headers.set requires ByteString.
          // Preserve valid labels and never discard policy or cookie fields.
          if (
            name.toLowerCase() === "x-lampac-server" &&
            /[\u0100-\uffff]/.test(text)
          )
            continue;
          headers.set(name, text);
        }
        const empty =
          req.method === "HEAD" ||
          [101, 204, 205, 304].includes(resp.statusCode);
        const body = empty ? null : Readable.toWeb(resp);
        const response = new Response(body, {
          headers,
          status: resp.statusCode,
          statusText: resp.statusMessage,
        });
        if (empty) resp.resume();
        resolve(response);
      } catch (error) {
        fail(error);
      }
    });
    try {
      restoreYouTubeReferer(input, init, req);
      if (req.mode && (req.mode !== "cors" || origin))
        r.setHeader("Sec-Fetch-Mode", req.mode);
      for (const [key, value] of req.headers) r.setHeader(key, value);
      if (req.body) {
        req.body.pipeTo(Writable.toWeb(r), { signal }).catch(fail);
      } else {
        r.end();
      }
    } catch (error) {
      fail(error);
    }
  });
}
