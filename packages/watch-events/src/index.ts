/**
 * Shared TypeScript wire contract for `centaur-watch`, kept in 1:1 lockstep with
 * `crates/centaur-watch` via `packages/watch-events/signal-kinds.json` drift tests.
 */

export const GITHUB_WATCH_SIGNAL_KINDS = [
  "github.pr_sync",
  "github.ci_failed",
  "github.ci_passed",
  "github.review_submitted",
  "github.comment",
  "github.pr_closed",
] as const;

export const WATCH_SYSTEM_SIGNAL_KINDS = ["watch.fallback"] as const;

export const ALL_WATCH_SIGNAL_KINDS = [
  ...GITHUB_WATCH_SIGNAL_KINDS,
  ...WATCH_SYSTEM_SIGNAL_KINDS,
] as const;

export type GithubWatchSignalKind = (typeof GITHUB_WATCH_SIGNAL_KINDS)[number];
export type WatchSystemSignalKind = (typeof WATCH_SYSTEM_SIGNAL_KINDS)[number];
export type WatchSignalKind = GithubWatchSignalKind | WatchSystemSignalKind;

export type WatchStatus = "active" | "paused" | "released" | "expired";
export type WatchDispatchPhase =
  | "prepared"
  | "submitted"
  | "completed"
  | "failed"
  | "delivered";

/** Pointer-only payload accepted by `POST /api/internal/watch/signals`. */
export type InboundWatchSignal<
  K extends WatchSignalKind = WatchSignalKind,
> = {
  kind: K;
  resource_key?: string;
  repo?: string;
  head_sha?: string;
  /** Override whether the signal wakes the session (defaults to the kind's canonical behavior). */
  wake?: boolean;
  /** Override whether the signal auto-expires the watch on dispatch. */
  terminal?: boolean;
  /** Override coalescing debounce window in seconds (`0..=300`). */
  debounce_seconds?: number;
};

/** Durable session subscription row returned by `/api/session/{thread_key}/watches`. */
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

/** Outbox handoff row polled from `watch.watch_dispatches` by channel bots. */
export type WatchDispatchRow = {
  id: string;
  thread_key: string;
  execution_id: string;
  resource_key: string;
  role: string;
  kinds: WatchSignalKind[];
};
