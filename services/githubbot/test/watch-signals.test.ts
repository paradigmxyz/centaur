import { createHmac } from "node:crypto";
import { describe, expect, test } from "bun:test";
import { createMemoryState } from "@chat-adapter/state-memory";
import { createGithubbot } from "../src/index";
import {
  isRepoAllowedForWatch,
  mapGithubWebhookToWatchSignals,
  relayWatchSignals,
  WatchSignalRelayError,
} from "../src/watch-signals";

function signBody(body: string, secret: string): string {
  return `sha256=${createHmac("sha256", secret).update(body, "utf8").digest("hex")}`;
}

describe("watch-signals mapper", () => {
  test("maps pull_request synchronize to silent github.pr_sync even from bot sender", () => {
    const signals = mapGithubWebhookToWatchSignals(
      "pull_request",
      {
        action: "synchronize",
        repository: { full_name: "Org/Repo" },
        sender: { id: 99, login: "github-bot" },
        pull_request: {
          number: 42,
          head: { sha: "ABCDEF0123456789" },
        },
      },
      { botUserId: "99", botUserName: "github-bot" },
    );
    expect(signals).toEqual([
      {
        kind: "github.pr_sync",
        resource_key: "github:pr:org/repo#42",
        head_sha: "abcdef0123456789",
        wake: false,
      },
    ]);
  });

  test("maps pull_request closed to terminal github.pr_closed", () => {
    const signals = mapGithubWebhookToWatchSignals("pull_request", {
      action: "closed",
      repository: { full_name: "org/repo" },
      pull_request: { number: 7 },
    });
    expect(signals).toEqual([
      {
        kind: "github.pr_closed",
        resource_key: "github:pr:org/repo#7",
        terminal: true,
        debounce_seconds: 0,
      },
    ]);
  });

  test("maps review and PR comments while filtering bot self-echo", () => {
    expect(
      mapGithubWebhookToWatchSignals(
        "pull_request_review",
        {
          action: "submitted",
          repository: { full_name: "org/repo" },
          sender: { id: 10, login: "alice" },
          pull_request: { number: 12 },
          review: { body: "never forwarded" },
        },
        { botUserId: "99", botUserName: "centaur-bot" },
      ),
    ).toEqual([
      {
        kind: "github.review_submitted",
        resource_key: "github:pr:org/repo#12",
        debounce_seconds: 5,
      },
    ]);

    // Bot's own review is skipped.
    expect(
      mapGithubWebhookToWatchSignals(
        "pull_request_review",
        {
          action: "submitted",
          repository: { full_name: "org/repo" },
          sender: { id: 99, login: "centaur-bot" },
          pull_request: { number: 12 },
        },
        { botUserId: "99", botUserName: "centaur-bot" },
      ),
    ).toEqual([]);

    // Plain issue comment (no issue.pull_request) is ignored; PR comment emits github.comment.
    expect(
      mapGithubWebhookToWatchSignals("issue_comment", {
        action: "created",
        repository: { full_name: "org/repo" },
        sender: { id: 10, login: "alice" },
        issue: { number: 5 },
      }),
    ).toEqual([]);

    expect(
      mapGithubWebhookToWatchSignals("issue_comment", {
        action: "created",
        repository: { full_name: "org/repo" },
        sender: { id: 10, login: "alice" },
        issue: { number: 5, pull_request: { url: "https://example.test/pr/5" } },
      }),
    ).toEqual([
      {
        kind: "github.comment",
        resource_key: "github:pr:org/repo#5",
        debounce_seconds: 5,
      },
    ]);
  });

  test("maps Buildkite / GitHub status events by repo + head_sha without PR numbers", () => {
    expect(
      mapGithubWebhookToWatchSignals("status", {
        state: "pending",
        sha: "deadbeef01",
        repository: { full_name: "org/repo" },
      }),
    ).toEqual([]);

    expect(
      mapGithubWebhookToWatchSignals("status", {
        state: "failure",
        sha: "DEADBEEF01",
        repository: { full_name: "Org/Repo" },
        description: "sensitive build text never forwarded",
      }),
    ).toEqual([
      {
        kind: "github.ci_failed",
        repo: "org/repo",
        head_sha: "deadbeef01",
        debounce_seconds: 30,
      },
    ]);

    expect(
      mapGithubWebhookToWatchSignals("status", {
        state: "success",
        sha: "deadbeef01",
        repository: { full_name: "org/repo" },
      }),
    ).toEqual([
      {
        kind: "github.ci_passed",
        repo: "org/repo",
        head_sha: "deadbeef01",
        debounce_seconds: 30,
      },
    ]);
  });

  test("maps check_suite and workflow_run conclusions and falls back to repo + head_sha", () => {
    expect(
      mapGithubWebhookToWatchSignals("check_suite", {
        action: "completed",
        repository: { full_name: "org/repo" },
        check_suite: {
          conclusion: "timed_out",
          head_sha: "1122334455",
          pull_requests: [{ number: 3 }, { number: 4 }],
        },
      }),
    ).toEqual([
      {
        kind: "github.ci_failed",
        resource_key: "github:pr:org/repo#3",
        head_sha: "1122334455",
        debounce_seconds: 30,
      },
      {
        kind: "github.ci_failed",
        resource_key: "github:pr:org/repo#4",
        head_sha: "1122334455",
        debounce_seconds: 30,
      },
    ]);

    expect(
      mapGithubWebhookToWatchSignals("workflow_run", {
        action: "completed",
        repository: { full_name: "org/repo" },
        workflow_run: {
          conclusion: "success",
          head_sha: "1122334455",
          pull_requests: [],
        },
      }),
    ).toEqual([
      {
        kind: "github.ci_passed",
        repo: "org/repo",
        head_sha: "1122334455",
        debounce_seconds: 30,
      },
    ]);
  });

  test("enforces optional repo deny/allow lists", () => {
    expect(isRepoAllowedForWatch("org/secret", ["org/secret"], undefined)).toBe(
      false,
    );
    expect(
      isRepoAllowedForWatch("org/public", ["org/secret"], ["org/public"]),
    ).toBe(true);
    expect(
      isRepoAllowedForWatch("org/other", undefined, ["org/public"]),
    ).toBe(false);
  });
});

describe("watch-signals synchronous webhook relay", () => {
  test("relays synchronously before returning 200 and returns 503 on upstream 503", async () => {
    const secret = "test-webhook-secret";
    const posted: Array<{ url: string; auth: string | null; body: unknown }> =
      [];
    let failNext = false;

    const { app } = createGithubbot({
      apiUrl: "http://api.test",
      apiKey: "githubbot-secret",
      botUserId: "99",
      userName: "centaur-bot",
      token: "ghp_test",
      webhookSecret: secret,
      state: createMemoryState(),
      connectStateOnStart: false,
      watchSignals: true,
      fetch: async (input, init) => {
        const url = String(input);
        if (url.endsWith("/api/internal/watch/signals")) {
          if (failNext) {
            return new Response("upstream down", { status: 503 });
          }
          const headers = new Headers(init?.headers);
          posted.push({
            url,
            auth: headers.get("authorization"),
            body: JSON.parse(String(init?.body ?? "{}")),
          });
          return new Response(
            JSON.stringify({ ok: true, matched_watches: 1 }),
            { status: 200 },
          );
        }
        return new Response("ok", { status: 200 });
      },
    });

    const body = JSON.stringify({
      state: "failure",
      sha: "aabbccdd11",
      repository: { full_name: "org/repo" },
    });

    const okRes = await app.request("/api/webhooks/github", {
      method: "POST",
      headers: {
        "content-type": "application/json",
        "x-github-event": "status",
        "x-github-delivery": "del-1",
        "x-hub-signature-256": signBody(body, secret),
      },
      body,
    });
    expect(okRes.status).toBe(200);
    expect(posted).toEqual([
      {
        url: "http://api.test/api/internal/watch/signals",
        auth: "Bearer githubbot-secret",
        body: {
          kind: "github.ci_failed",
          repo: "org/repo",
          head_sha: "aabbccdd11",
          debounce_seconds: 30,
        },
      },
    ]);

    failNext = true;
    const failRes = await app.request("/api/webhooks/github", {
      method: "POST",
      headers: {
        "content-type": "application/json",
        "x-github-event": "status",
        "x-github-delivery": "del-2",
        "x-hub-signature-256": signBody(body, secret),
      },
      body,
    });
    expect(failRes.status).toBe(503);
  });

  test("relayWatchSignals throws WatchSignalRelayError on network errors", async () => {
    await expect(
      relayWatchSignals(
        "status",
        JSON.stringify({
          state: "failure",
          sha: "aabbccdd11",
          repository: { full_name: "org/repo" },
        }),
        {
          apiUrl: "http://api.test",
          fetch: async () => {
            throw new Error("connection refused");
          },
        },
      ),
    ).rejects.toBeInstanceOf(WatchSignalRelayError);
  });
});
