import type { Ctx } from "../centaur";

const DEFAULT_BASE = "http://centaur-console:3000";
const SUBAGENTS_PATH = "/api/v1/sandbox/subagents";

export interface SubagentResult {
  id: string;
  thread_key: string;
  execution_id?: string | null;
  status: string;
  bot?: string | null;
  queued?: boolean;
  done?: boolean;
  output?: string | null;
  error?: string | null;
  elapsed_ms?: number;
  interrupted?: boolean;
  [field: string]: unknown;
}

async function post(ctx: Ctx, path: string, body: Record<string, unknown>): Promise<SubagentResult> {
  const raw = (ctx.env.CENTAUR_CONSOLE_URL || DEFAULT_BASE).trim().replace(/\/+$/, "");
  const base = raw && !raw.startsWith("http://") && !raw.startsWith("https://") ? `http://${raw}` : raw;
  const headers: Record<string, string> = {
    accept: "application/json",
    "content-type": "application/json",
  };
  const bearer = (ctx.env.CENTAUR_CONSOLE_BEARER_TOKEN || "").trim();
  if (bearer) headers.authorization = `Bearer ${bearer}`;

  const res = await ctx.fetch(base + path, { method: "POST", headers, body: JSON.stringify(body) });
  const text = await res.text();
  if (!res.ok) throw new Error(`centaur-subagents returned HTTP ${res.status}: ${text.slice(0, 1000)}`);
  const payload = text ? (JSON.parse(text) as { data?: SubagentResult }) : undefined;
  if (!payload?.data || typeof payload.data !== "object" || Array.isArray(payload.data)) {
    throw new Error("centaur-subagents response did not include a data object");
  }
  return payload.data;
}

/**
 * Spawn a Centaur `nanocode` subagent running under your principal.
 * Non-blocking by default for `Promise.all` fan-out; pass `wait: true` to block (up to 120s).
 */
export async function spawn(
  args: {
    /** Self-contained task prompt for the subagent. */
    prompt: string;
    /** Optional Console bot slug (applies that bot's prompt/model preset under your principal). */
    bot?: string;
    /** When true, wait for the turn to complete before returning. */
    wait?: boolean;
    /** Wait timeout in seconds when `wait: true` (default 60, max 120). */
    timeout_secs?: number;
  },
  ctx: Ctx,
): Promise<SubagentResult> {
  const body: Record<string, unknown> = { prompt: args.prompt };
  if (args.bot !== undefined) body.bot = args.bot;
  const spawned = await post(ctx, SUBAGENTS_PATH, body);
  if (!args.wait) return spawned;
  const waited = await wait({ id: spawned.id, timeout_secs: args.timeout_secs }, ctx);
  return { ...spawned, ...waited };
}

/**
 * Wait for a subagent's turn to finish, or pass `timeout_secs: 0` for a non-blocking
 * status/output snapshot. Bounded to 120s per call; repeat if `done` is false.
 */
export async function wait(
  args: {
    /** Subagent ID returned by `spawn` (`sa_...`). */
    id: string;
    /** Seconds to wait (`0` for non-blocking check, default 60, max 120). */
    timeout_secs?: number;
  },
  ctx: Ctx,
): Promise<SubagentResult> {
  const body: Record<string, unknown> = {};
  if (args.timeout_secs !== undefined) body.timeout_secs = args.timeout_secs;
  return post(ctx, `${SUBAGENTS_PATH}/${encodeURIComponent(args.id.trim())}/wait`, body);
}

/**
 * Send a follow-up message to a subagent. Starts immediately if idle, or queues
 * behind the active turn. Pass `wait: true` to block until completion.
 */
export async function send(
  args: {
    /** Subagent ID returned by `spawn` (`sa_...`). */
    id: string;
    /** Follow-up message. */
    message: string;
    /** When true, wait for the turn to complete before returning. */
    wait?: boolean;
    /** Wait timeout in seconds when `wait: true` (default 60, max 120). */
    timeout_secs?: number;
  },
  ctx: Ctx,
): Promise<SubagentResult> {
  const sent = await post(ctx, `${SUBAGENTS_PATH}/${encodeURIComponent(args.id.trim())}/message`, {
    message: args.message,
  });
  if (!args.wait) return sent;
  const waited = await wait({ id: sent.id, timeout_secs: args.timeout_secs }, ctx);
  return { ...sent, ...waited };
}

/** Interrupt a subagent's active turn. */
export async function interrupt(
  args: {
    /** Subagent ID returned by `spawn` (`sa_...`). */
    id: string;
    /** Optional cancellation reason. */
    reason?: string;
  },
  ctx: Ctx,
): Promise<SubagentResult> {
  const body: Record<string, unknown> = {};
  if (args.reason !== undefined) body.reason = args.reason;
  return post(ctx, `${SUBAGENTS_PATH}/${encodeURIComponent(args.id.trim())}/interrupt`, body);
}
