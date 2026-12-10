import type { Ctx } from "../centaur";

// Session-scoped watch management through Centaur's API server. iron-proxy injects the
// `centaur-sandbox` bearer token on the wire; api-rs enforces that the caller's principal owns
// the target session.

const DEFAULT_CENTAUR_API = "http://api:8000";

/**
 * Canonical namespaced `<source>.<event>` signal kinds. Kept in lockstep with
 * `crates/centaur-watch` and `packages/watch-events` by the Rust parity test.
 */
export type WatchSignalKind =
  | "github.pr_sync"
  | "github.ci_failed"
  | "github.ci_passed"
  | "github.review_submitted"
  | "github.comment"
  | "github.pr_closed"
  | "watch.fallback";

export type WatchStatus = "active" | "paused" | "released" | "expired";

/** A durable session watch subscription. */
export interface SessionWatch {
  id: string;
  principal: string;
  resource_key: string;
  role: string;
  thread_key: string;
  requester_id: string | null;
  status: WatchStatus;
  head_sha: string | null;
  pending_kinds: WatchSignalKind[];
  expire_on_dispatch: boolean;
  not_before: string | null;
  fallback_at: string;
  expires_at: string;
  created_at: string;
  updated_at: string;
}

export interface ClaimWatchArgs {
  /** Canonical resource key, e.g. `github:pr:org/repo#42`. */
  resource_key: string;
  /** Session thread key; defaults to `ctx.context.thread_key` when running inside a session sandbox. */
  thread_key?: string;
  /** Watch role scoped per principal + resource, e.g. `pr-shepherd` or `reviewer` (default: `default`). */
  role?: string;
  /** Current commit SHA (7-64 hex chars) used to match commit-level CI status webhooks. */
  head_sha?: string;
  /** Lifetime in seconds (60 to 604800; default 86400). */
  ttl_seconds?: number;
  /** Fallback reconciliation interval in seconds (default 900). */
  fallback_seconds?: number;
}

export interface UpdateWatchArgs {
  /** Watch ID (`wat_...`). */
  watch_id: string;
  /** Session thread key; defaults to `ctx.context.thread_key` when running inside a session sandbox. */
  thread_key?: string;
  /** Updated commit SHA after pushing a new commit. */
  head_sha?: string;
  /** New TTL in seconds from now. */
  ttl_seconds?: number;
  /** Set true to resume a paused watch. */
  resume?: boolean;
}

export interface ListWatchesArgs {
  /** Session thread key; defaults to `ctx.context.thread_key` when running inside a session sandbox. */
  thread_key?: string;
}

export interface ReleaseWatchArgs {
  /** Watch ID (`wat_...`). */
  watch_id: string;
  /** Session thread key; defaults to `ctx.context.thread_key` when running inside a session sandbox. */
  thread_key?: string;
}

function baseUrl(ctx: Ctx): string {
  const raw = (ctx.env.CENTAUR_API_URL || DEFAULT_CENTAUR_API).trim().replace(/\/+$/, "");
  if (raw && !raw.startsWith("http://") && !raw.startsWith("https://")) {
    return `http://${raw}`;
  }
  return raw;
}

function resolveThreadKey(explicit: string | undefined, ctx: Ctx): string {
  const key = (explicit ?? ctx.context?.thread_key ?? "").trim();
  if (!key) {
    throw new Error(
      "thread_key is required when not running inside a session sandbox with ctx.context.thread_key",
    );
  }
  return key;
}

function headers(ctx: Ctx, hasBody: boolean): Record<string, string> {
  const result: Record<string, string> = { accept: "application/json" };
  const bearer = (ctx.env.CENTAUR_API_BEARER_TOKEN || "").trim();
  if (bearer) result.authorization = `Bearer ${bearer}`;
  if (hasBody) result["content-type"] = "application/json";
  return result;
}

async function request(
  ctx: Ctx,
  path: string,
  options: { method?: string; data?: unknown } = {},
): Promise<any> {
  const res = await ctx.fetch(baseUrl(ctx) + path, {
    method: options.method ?? "GET",
    headers: headers(ctx, options.data !== undefined),
    body: options.data === undefined ? undefined : JSON.stringify(options.data),
  });
  const text = await res.text();
  if (!res.ok) {
    throw new Error(`centaur-watch returned HTTP ${res.status}: ${text.slice(0, 1000)}`);
  }
  return text ? JSON.parse(text) : undefined;
}

/**
 * Claim or refresh a watch for a session on `(principal, resource_key, role)`.
 * The session will wake automatically when matching external signals arrive.
 */
export async function claim(
  args: ClaimWatchArgs,
  ctx: Ctx,
): Promise<{ watch: SessionWatch }> {
  const threadKey = resolveThreadKey(args.thread_key, ctx);
  const payload = await request(
    ctx,
    `/api/session/${encodeURIComponent(threadKey)}/watches`,
    {
      method: "PUT",
      data: {
        resource_key: args.resource_key,
        ...(args.role !== undefined ? { role: args.role } : {}),
        ...(args.head_sha !== undefined ? { head_sha: args.head_sha } : {}),
        ...(args.ttl_seconds !== undefined ? { ttl_seconds: args.ttl_seconds } : {}),
        ...(args.fallback_seconds !== undefined ? { fallback_seconds: args.fallback_seconds } : {}),
      },
    },
  );
  return { watch: payload.watch as SessionWatch };
}

/**
 * Update an existing watch's `head_sha`, extend its TTL, or resume a paused watch.
 */
export async function update(
  args: UpdateWatchArgs,
  ctx: Ctx,
): Promise<{ watch: SessionWatch }> {
  const threadKey = resolveThreadKey(args.thread_key, ctx);
  const payload = await request(
    ctx,
    `/api/session/${encodeURIComponent(threadKey)}/watches/${encodeURIComponent(args.watch_id)}`,
    {
      method: "PATCH",
      data: {
        ...(args.head_sha !== undefined ? { head_sha: args.head_sha } : {}),
        ...(args.ttl_seconds !== undefined ? { ttl_seconds: args.ttl_seconds } : {}),
        ...(args.resume !== undefined ? { resume: args.resume } : {}),
      },
    },
  );
  return { watch: payload.watch as SessionWatch };
}

/**
 * List active and paused watches owned by the calling principal on a session thread.
 */
export async function list(
  args: ListWatchesArgs,
  ctx: Ctx,
): Promise<{ watches: SessionWatch[] }> {
  const threadKey = resolveThreadKey(args.thread_key, ctx);
  const payload = await request(
    ctx,
    `/api/session/${encodeURIComponent(threadKey)}/watches`,
    { method: "GET" },
  );
  return { watches: (payload.watches ?? []) as SessionWatch[] };
}

/**
 * Release an active or paused watch so the session stops waking on future signals.
 */
export async function release(
  args: ReleaseWatchArgs,
  ctx: Ctx,
): Promise<{ watch: SessionWatch }> {
  const threadKey = resolveThreadKey(args.thread_key, ctx);
  const payload = await request(
    ctx,
    `/api/session/${encodeURIComponent(threadKey)}/watches/${encodeURIComponent(args.watch_id)}`,
    { method: "DELETE" },
  );
  return { watch: payload.watch as SessionWatch };
}
