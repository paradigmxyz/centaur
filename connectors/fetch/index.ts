import type { Ctx } from "../centaur";
import { dispositionFilename, downloadTo, outputPath, safeFilename } from "../_lib/files";

// Generic HTTP/HTTPS fetch and file download connector. Requests go through
// the principal's iron-proxy like every other connector.

const DEFAULT_USER_AGENT =
  "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/136.0.0.0 Safari/537.36";
const DEFAULT_ACCEPT = "*/*";
const DEFAULT_ACCEPT_LANGUAGE = "en-US,en;q=0.9";

function hasHeader(headers: Record<string, string>, name: string): boolean {
  return Object.keys(headers).some((key) => key.toLowerCase() === name);
}

function requestHeaders(headers?: Record<string, string>): Record<string, string> {
  const out: Record<string, string> = headers ? { ...headers } : {};
  if (!hasHeader(out, "user-agent")) out["user-agent"] = DEFAULT_USER_AGENT;
  if (!hasHeader(out, "accept")) out["accept"] = DEFAULT_ACCEPT;
  if (!hasHeader(out, "accept-language")) out["accept-language"] = DEFAULT_ACCEPT_LANGUAGE;
  return out;
}

/** Response from an HTTP GET request. */
export interface FetchResponse {
  url: string;
  status: number;
  ok: boolean;
  content_type?: string;
  headers: Record<string, string>;
  body: string;
  truncated?: boolean;
}

/** Metadata from an HTTP HEAD request. */
export interface HeadResponse {
  url: string;
  status: number;
  ok: boolean;
  content_type?: string;
  content_length?: number;
  filename?: string;
  headers: Record<string, string>;
}

/** A file downloaded to disk under the files root. */
export interface DownloadedFile {
  url: string;
  /** Absolute path in a sandbox workspace, or relative path in an ephemeral scratch dir. */
  path: string;
  bytes: number;
  mime_type?: string;
}

function validateUrl(raw: string): string {
  const url = raw.trim();
  if (!/^https?:\/\/\S+$/i.test(url)) {
    throw new Error("url must be an http:// or https:// URL");
  }
  return url;
}

function filenameFromUrl(url: string): string {
  const withoutQuery = url.split(/[?#]/, 1)[0];
  const pathPart = withoutQuery.replace(/^https?:\/\/[^/]*/i, "");
  const segments = pathPart.split("/").filter(Boolean);
  const last = segments[segments.length - 1];
  if (!last) return "download";
  try {
    return safeFilename(decodeURIComponent(last), "download");
  } catch {
    return safeFilename(last, "download");
  }
}

/**
 * Download a URL (such as a PDF, image, or archive) straight to disk under the
 * files root, streaming past the 10 MiB response limit (up to 100 MiB).
 * `path` says where to save it (relative to the files root or absolute inside
 * it; default `downloads/fetch/<filename>` derived from the URL). `headers`
 * adds optional request headers; `timeout_ms` overrides the default 5-minute
 * download timeout (up to 600000). Returns the saved `path`, `bytes`, and
 * `mime_type` — pass `path` to another connector such as `archiver.upload` to
 * parse or extract it. Throws on non-2xx responses.
 *
 * @requires files
 */
export async function download(
  args: { url: string; path?: string; headers?: Record<string, string>; timeout_ms?: number },
  ctx: Ctx,
): Promise<DownloadedFile> {
  const url = validateUrl(args.url);
  const target = outputPath(args.path, "fetch", filenameFromUrl(url));
  const saved = await downloadTo(ctx, url, target, "fetch.download", {
    headers: requestHeaders(args.headers),
    ...(args.timeout_ms !== undefined ? { timeout_ms: args.timeout_ms } : {}),
  });
  return { url, ...saved };
}

/**
 * Fetch a URL over HTTP/HTTPS and return its response body as text (for web
 * pages, JSON, XML, CSV, or plain text; up to 10 MiB). Use `download` instead
 * for PDFs, images, or other binary/large files. `headers` adds optional
 * request headers; `max_chars` truncates the returned `body` to at most that
 * many characters (setting `truncated: true`); `timeout_ms` overrides the
 * default request timeout (up to 600000). Throws on non-2xx responses.
 */
export async function get(
  args: { url: string; headers?: Record<string, string>; max_chars?: number; timeout_ms?: number },
  ctx: Ctx,
): Promise<FetchResponse> {
  const url = validateUrl(args.url);
  const res = await ctx.fetch(url, {
    method: "GET",
    headers: requestHeaders(args.headers),
    ...(args.timeout_ms !== undefined ? { timeout_ms: args.timeout_ms } : {}),
  });
  const text = await res.text();
  if (!res.ok) {
    throw new Error(`HTTP ${res.status} fetching ${url}: ${text.slice(0, 1000)}`);
  }
  const contentType = res.headers["content-type"];
  const truncated = args.max_chars !== undefined && args.max_chars >= 0 && text.length > args.max_chars;
  const body = truncated ? text.slice(0, args.max_chars) : text;
  return {
    url,
    status: res.status,
    ok: res.ok,
    ...(contentType ? { content_type: contentType } : {}),
    headers: res.headers,
    body,
    ...(truncated ? { truncated: true } : {}),
  };
}

/**
 * Send an HTTP HEAD request to inspect status, `content_type`, `content_length`,
 * `filename` (from `Content-Disposition`, if present), and `headers` without
 * downloading the response body. Does not throw on 4xx/5xx responses.
 */
export async function head(
  args: { url: string; headers?: Record<string, string>; timeout_ms?: number },
  ctx: Ctx,
): Promise<HeadResponse> {
  const url = validateUrl(args.url);
  const res = await ctx.fetch(url, {
    method: "HEAD",
    headers: requestHeaders(args.headers),
    ...(args.timeout_ms !== undefined ? { timeout_ms: args.timeout_ms } : {}),
  });
  const contentType = res.headers["content-type"];
  const rawLength = res.headers["content-length"];
  const parsedLength = rawLength !== undefined && /^\d+$/.test(rawLength.trim())
    ? Number.parseInt(rawLength.trim(), 10)
    : undefined;
  const filename = dispositionFilename(res.headers["content-disposition"]);
  return {
    url,
    status: res.status,
    ok: res.ok,
    ...(contentType ? { content_type: contentType } : {}),
    ...(parsedLength !== undefined ? { content_length: parsedLength } : {}),
    ...(filename ? { filename } : {}),
    headers: res.headers,
  };
}
