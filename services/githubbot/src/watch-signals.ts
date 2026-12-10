import type { GithubbotFetch } from "./types";

/**
 * Signal kinds emitted by `githubbot` under the `github.*` namespace.
 * Each ingress bot owns its own `<source>.<event>` literals locally alongside
 * its webhook mapper; `centaur-watch` validates the namespaced grammar without
 * hardcoding provider event names.
 */
export type GithubWatchSignalKind =
  | "github.pr_sync"
  | "github.ci_failed"
  | "github.ci_passed"
  | "github.review_submitted"
  | "github.comment"
  | "github.pr_closed";

export type WatchSignalPayload = {
  kind: GithubWatchSignalKind;
  resource_key?: string;
  repo?: string;
  head_sha?: string;
  /** Set `false` for silent metadata syncs (e.g. `github.pr_sync` updating `head_sha`). */
  wake?: boolean;
  /** Set `true` when the resource reached a terminal state and the watch should auto-expire. */
  terminal?: boolean;
  /** Coalescing debounce window in seconds before preparing a wake dispatch. */
  debounce_seconds?: number;
};

export type WatchRelayConfig = {
  apiUrl: string;
  apiKey?: string;
  botUserId?: string;
  botUserName?: string;
  denyRepos?: string[];
  allowedRepos?: string[];
  fetch?: GithubbotFetch;
  timeoutMs?: number;
};

export class WatchSignalRelayError extends Error {
  readonly status: number;

  constructor(message: string, status = 502) {
    super(message);
    this.name = "WatchSignalRelayError";
    this.status = status;
  }
}

export const WATCH_SIGNAL_EVENTS = new Set([
  "pull_request",
  "pull_request_review",
  "pull_request_review_comment",
  "issue_comment",
  "check_suite",
  "workflow_run",
  "status",
]);

const DEFAULT_RELAY_TIMEOUT_MS = 2_000;
const CI_DEBOUNCE_SECONDS = 30;
const HUMAN_DEBOUNCE_SECONDS = 5;
const FAILURE_CONCLUSIONS = new Set([
  "failure",
  "timed_out",
  "action_required",
  "startup_failure",
]);

function asRecord(value: unknown): Record<string, unknown> | undefined {
  return value && typeof value === "object" && !Array.isArray(value)
    ? (value as Record<string, unknown>)
    : undefined;
}

function asNonEmptyString(value: unknown): string | undefined {
  if (typeof value !== "string") return undefined;
  const trimmed = value.trim();
  return trimmed.length > 0 ? trimmed : undefined;
}

function asPositiveInt(value: unknown): number | undefined {
  return typeof value === "number" && Number.isInteger(value) && value > 0
    ? value
    : undefined;
}

function normalizeRepoList(repos?: string[]): Set<string> | undefined {
  if (!repos || repos.length === 0) return undefined;
  const normalized = repos
    .map((entry) => entry.trim().toLowerCase())
    .filter((entry) => entry.length > 0);
  return normalized.length > 0 ? new Set(normalized) : undefined;
}

export function isRepoAllowedForWatch(
  repo: string,
  denyRepos?: string[],
  allowedRepos?: string[],
): boolean {
  const normalized = repo.trim().toLowerCase();
  const deny = normalizeRepoList(denyRepos);
  if (deny?.has(normalized)) return false;
  const allow = normalizeRepoList(allowedRepos);
  if (allow && !allow.has(normalized)) return false;
  return true;
}

function isBotSender(
  payload: Record<string, unknown>,
  botUserId?: string,
  botUserName?: string,
): boolean {
  const sender = asRecord(payload.sender);
  if (!sender) return false;
  if (botUserId) {
    const senderId =
      typeof sender.id === "number" || typeof sender.id === "string"
        ? String(sender.id)
        : undefined;
    if (senderId === botUserId.trim()) return true;
  }
  if (botUserName) {
    const login = asNonEmptyString(sender.login)?.toLowerCase();
    if (login && login === botUserName.trim().toLowerCase()) return true;
  }
  return false;
}

function mapConclusionToCiKind(
  conclusion: unknown,
): "github.ci_passed" | "github.ci_failed" | undefined {
  const value = asNonEmptyString(conclusion)?.toLowerCase();
  if (!value) return undefined;
  if (value === "success") return "github.ci_passed";
  if (FAILURE_CONCLUSIONS.has(value)) return "github.ci_failed";
  return undefined;
}

function prKey(repo: string, prNumber: number): string {
  return `github:pr:${repo}#${prNumber}`;
}

function mapPrListOrSha(
  kind: "github.ci_passed" | "github.ci_failed",
  repo: string,
  pullRequests: unknown,
  headSha: string | undefined,
): WatchSignalPayload[] {
  const signals: WatchSignalPayload[] = [];
  if (Array.isArray(pullRequests) && pullRequests.length > 0) {
    const seen = new Set<number>();
    for (const item of pullRequests) {
      const prNumber = asPositiveInt(asRecord(item)?.number);
      if (!prNumber || seen.has(prNumber)) continue;
      seen.add(prNumber);
      signals.push({
        kind,
        resource_key: prKey(repo, prNumber),
        ...(headSha ? { head_sha: headSha } : {}),
        debounce_seconds: CI_DEBOUNCE_SECONDS,
      });
    }
    if (signals.length > 0) return signals;
  }
  if (headSha) {
    return [
      {
        kind,
        repo,
        head_sha: headSha,
        debounce_seconds: CI_DEBOUNCE_SECONDS,
      },
    ];
  }
  return [];
}

/**
 * Pure, pointer-only mapper from a GitHub webhook payload to `centaur-watch`
 * signals. Never forwards comment text, build logs, or other free-text fields.
 */
export function mapGithubWebhookToWatchSignals(
  eventType: string,
  rawPayload: unknown,
  options?: {
    botUserId?: string;
    botUserName?: string;
    denyRepos?: string[];
    allowedRepos?: string[];
  },
): WatchSignalPayload[] {
  const payload = asRecord(rawPayload);
  if (!payload) return [];

  const repo = asNonEmptyString(
    asRecord(payload.repository)?.full_name,
  )?.toLowerCase();
  if (!repo) return [];
  if (!isRepoAllowedForWatch(repo, options?.denyRepos, options?.allowedRepos)) {
    return [];
  }

  const action = asNonEmptyString(payload.action)?.toLowerCase();

  switch (eventType) {
    case "pull_request": {
      const pr = asRecord(payload.pull_request);
      const prNumber = asPositiveInt(pr?.number);
      if (!prNumber) return [];
      if (action === "synchronize") {
        // Always update head_sha even on self-pushes so commit-level `status`
        // webhooks match the latest SHA without scheduling a wake turn.
        const headSha = asNonEmptyString(asRecord(pr?.head)?.sha)?.toLowerCase();
        if (!headSha) return [];
        return [
          {
            kind: "github.pr_sync",
            resource_key: prKey(repo, prNumber),
            head_sha: headSha,
            wake: false,
          },
        ];
      }
      if (action === "closed") {
        return [
          {
            kind: "github.pr_closed",
            resource_key: prKey(repo, prNumber),
            terminal: true,
            debounce_seconds: 0,
          },
        ];
      }
      return [];
    }

    case "pull_request_review": {
      if (action !== "submitted") return [];
      if (isBotSender(payload, options?.botUserId, options?.botUserName)) {
        return [];
      }
      const prNumber = asPositiveInt(asRecord(payload.pull_request)?.number);
      if (!prNumber) return [];
      return [
        {
          kind: "github.review_submitted",
          resource_key: prKey(repo, prNumber),
          debounce_seconds: HUMAN_DEBOUNCE_SECONDS,
        },
      ];
    }

    case "pull_request_review_comment": {
      if (action !== "created") return [];
      if (isBotSender(payload, options?.botUserId, options?.botUserName)) {
        return [];
      }
      const prNumber = asPositiveInt(asRecord(payload.pull_request)?.number);
      if (!prNumber) return [];
      return [
        {
          kind: "github.comment",
          resource_key: prKey(repo, prNumber),
          debounce_seconds: HUMAN_DEBOUNCE_SECONDS,
        },
      ];
    }

    case "issue_comment": {
      if (action !== "created") return [];
      if (isBotSender(payload, options?.botUserId, options?.botUserName)) {
        return [];
      }
      const issue = asRecord(payload.issue);
      // Only PR comments (GitHub sets `issue.pull_request` on PR issue_comments).
      if (!issue || !issue.pull_request) return [];
      const prNumber = asPositiveInt(issue.number);
      if (!prNumber) return [];
      return [
        {
          kind: "github.comment",
          resource_key: prKey(repo, prNumber),
          debounce_seconds: HUMAN_DEBOUNCE_SECONDS,
        },
      ];
    }

    case "check_suite": {
      if (action !== "completed") return [];
      const suite = asRecord(payload.check_suite);
      const kind = mapConclusionToCiKind(suite?.conclusion);
      if (!kind) return [];
      const headSha = asNonEmptyString(suite?.head_sha)?.toLowerCase();
      return mapPrListOrSha(kind, repo, suite?.pull_requests, headSha);
    }

    case "workflow_run": {
      if (action !== "completed") return [];
      const run = asRecord(payload.workflow_run);
      const kind = mapConclusionToCiKind(run?.conclusion);
      if (!kind) return [];
      const headSha = asNonEmptyString(run?.head_sha)?.toLowerCase();
      return mapPrListOrSha(kind, repo, run?.pull_requests, headSha);
    }

    case "status": {
      const state = asNonEmptyString(payload.state)?.toLowerCase();
      const kind =
        state === "success"
          ? "github.ci_passed"
          : state === "failure" || state === "error"
            ? "github.ci_failed"
            : undefined;
      if (!kind) return [];
      const headSha = asNonEmptyString(payload.sha)?.toLowerCase();
      if (!headSha) return [];
      return [
        {
          kind,
          repo,
          head_sha: headSha,
          debounce_seconds: CI_DEBOUNCE_SECONDS,
        },
      ];
    }

    default:
      return [];
  }
}

/**
 * Synchronously relays mapped watch signals to `POST /api/internal/watch/signals`.
 * Throws `WatchSignalRelayError` on non-2xx responses or transport/timeout errors
 * so the webhook handler returns 502 and GitHub retries delivery.
 */
export async function relayWatchSignals(
  eventType: string,
  rawBody: string,
  config: WatchRelayConfig,
): Promise<number> {
  if (!WATCH_SIGNAL_EVENTS.has(eventType)) return 0;

  let parsed: unknown;
  try {
    parsed = JSON.parse(rawBody);
  } catch {
    return 0;
  }

  const signals = mapGithubWebhookToWatchSignals(eventType, parsed, {
    botUserId: config.botUserId,
    botUserName: config.botUserName,
    denyRepos: config.denyRepos,
    allowedRepos: config.allowedRepos,
  });
  if (signals.length === 0) return 0;

  const fetchFn = config.fetch ?? fetch;
  const baseUrl = config.apiUrl.endsWith("/")
    ? config.apiUrl
    : `${config.apiUrl}/`;
  const url = new URL("api/internal/watch/signals", baseUrl).toString();
  const headers: Record<string, string> = {
    "content-type": "application/json",
  };
  if (config.apiKey) {
    headers.authorization = `Bearer ${config.apiKey}`;
  }
  const timeoutMs = config.timeoutMs ?? DEFAULT_RELAY_TIMEOUT_MS;

  for (const signal of signals) {
    let response: Response;
    try {
      response = await fetchFn(url, {
        method: "POST",
        headers,
        body: JSON.stringify(signal),
        signal: AbortSignal.timeout(timeoutMs),
      });
    } catch (error) {
      throw new WatchSignalRelayError(
        `watch signal relay network error: ${error instanceof Error ? error.message : String(error)}`,
        502,
      );
    }
    if (!response.ok) {
      throw new WatchSignalRelayError(
        `watch signal relay returned HTTP ${response.status}`,
        response.status === 503 ? 503 : 502,
      );
    }
  }

  return signals.length;
}
