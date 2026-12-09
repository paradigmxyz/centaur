// Connector realm, fresh for every call. Evaluates to the `ctx` passed to the
// connector function. `host.fetch` is bound by the host to this call.
(() => {
  const { host, toBytes, sleep, context } = globalThis.__common;
  const env = Object.freeze({ ...globalThis.__env });
  const asOf = typeof globalThis.__as_of === "string" ? globalThis.__as_of : null;
  delete globalThis.__common;
  delete globalThis.__env;
  delete globalThis.__as_of;

  class Response {
    #body;
    constructor(status, headers, body) {
      this.status = status;
      this.ok = status >= 200 && status < 300;
      this.headers = headers;
      this.#body = body;
    }
    async bytes() { return new Uint8Array(this.#body); }
    async text() { return host.utf8Decode(new Uint8Array(this.#body)); }
    async json() { return JSON.parse(await this.text()); }
  }

  // A request body: bytes, or parts (strings, bytes, `{ file }`) the host
  // joins, so file contents never pass through this realm.
  const isFilePart = (value) => value !== null && typeof value === "object" && typeof value.file === "string";
  const bodyPart = (value) => (isFilePart(value) ? { file: value.file } : toBytes(value));
  const requestBody = (body) => {
    if (body === undefined || body === null) return undefined;
    if (Array.isArray(body)) return body.map(bodyPart);
    return bodyPart(body);
  };
  const requestHeaders = (init) => {
    const headers = {};
    for (const [key, value] of Object.entries(init.headers ?? {})) {
      if (value !== undefined && value !== null) headers[key] = String(value);
    }
    return JSON.stringify(headers);
  };
  // 0 means the default (the call's remaining time, at most 60 s).
  const requestTimeout = (init) => Math.max(0, Number(init.timeout_ms ?? 0) || 0);

  const fetch = async (url, init = {}) => {
    const method = String(init.method ?? "GET").toUpperCase();
    const body = requestBody(init.body);
    const raw = body === undefined
      ? await host.fetch(String(url), method, requestHeaders(init), requestTimeout(init))
      : await host.fetch(String(url), method, requestHeaders(init), requestTimeout(init), body);
    return new Response(raw.status, JSON.parse(raw.headers), raw.body);
  };

  // A text WebSocket bound to this call. The host owns the socket; this is a
  // handle it closes when the call ends.
  const wait = (timeout_ms) => Math.max(0, Number(timeout_ms ?? 0) || 0);
  const websocket = async (url, init = {}) => {
    const id = await host.wsConnect(String(url), wait(init.timeout_ms));
    return Object.freeze({
      send: (text) => host.wsSend(id, String(text)),
      recv: async (timeout_ms) => (await host.wsRecv(id, wait(timeout_ms))) ?? null,
      close: () => host.wsClose(id),
    });
  };

  // The files capability; `null` unless the runner was started with --files-dir.
  const files = typeof host.filesRead !== "function" ? null : Object.freeze({
    read: async (path) => (await host.filesRead(String(path))).data,
    readText: async (path) => host.utf8Decode((await host.filesRead(String(path))).data),
    write: (path, data) => host.filesWrite(String(path), toBytes(data)),
    stat: (path) => host.filesStat(String(path)),
    download: async (url, path, init = {}) => {
      const method = String(init.method ?? "GET").toUpperCase();
      const body = requestBody(init.body);
      const raw = body === undefined
        ? await host.filesDownload(String(url), String(path), method, requestHeaders(init), requestTimeout(init))
        : await host.filesDownload(String(url), String(path), method, requestHeaders(init), requestTimeout(init), body);
      const ok = raw.status >= 200 && raw.status < 300;
      return Object.freeze({ ...raw, ok, headers: JSON.parse(raw.headers) });
    },
    pdfInfo: async (path) => JSON.parse(await host.filesPdfInfo(String(path))),
    pdfText: async (path, options = {}) => {
      const opts = options ?? {};
      const pageArg = (name, value) => {
        if (value === undefined || value === null) return null;
        if (typeof value !== "number") throw new TypeError(`${name} must be a number`);
        return value;
      };
      if (opts.layout !== undefined && opts.layout !== null && typeof opts.layout !== "boolean") {
        throw new TypeError("layout must be a boolean");
      }
      return JSON.parse(
        await host.filesPdfText(
          String(path),
          pageArg("first_page", opts.first_page),
          pageArg("last_page", opts.last_page),
          opts.layout === true,
        ),
      );
    },
  });

  const base64 = Object.freeze({
    encode: (data, options = {}) => host.base64Encode(toBytes(data), Boolean(options.url)),
    decode: (text) => host.base64Decode(String(text)),
    decodeText: (text) => host.utf8Decode(host.base64Decode(String(text))),
  });

  return Object.freeze({
    fetch,
    websocket,
    env,
    context,
    asOf,
    sleep,
    base64,
    files,
    gzip: (data) => host.gzip(toBytes(data)),
    gunzip: (data) => host.gunzip(toBytes(data)),
  });
})();
