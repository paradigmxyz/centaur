// Linear port of slackbotv2/discordbot's chat-sdk emulate harness. The
// `emulate` package has no Linear service, so this spins up a fake Linear
// GraphQL API (Bun.serve) that the REAL patched @chat-adapter/linear adapter
// talks to, plus a mock api-rs session API; ingress drives signed
// AgentSessionEvent webhooks through the bot's Hono route, so the full chat
// SDK pipeline (signature verification, dedupe, locks, handler routing) runs
// exactly as in production.
//
// Deliberate Linear deltas this harness encodes (NOT bugs):
// - The ack and reasoning surface is Linear agent activities (ephemeral
//   thought ack, persistent thought/action activities), not reactions.
// - The final answer posts exactly once: a `response` activity on success,
//   an `error` activity on failure. Nothing is ever edited.
// - One agent session = ONE thread key (linear:{issue}:s:{session}) across
//   created + prompted events — that is the adapter patch under test.
// - The initial context prepends the synthetic issue-context message built
//   from the webhook's promptContext.
import { createHmac } from "node:crypto";
import {
  afterAll,
  beforeAll,
  beforeEach,
  describe,
  expect,
  it,
} from "bun:test";
import { createMemoryState } from "@chat-adapter/state-memory";
import {
  createLinearbot,
  type Linearbot,
  type LinearbotAppendMessagesRequest,
  type LinearbotCreateSessionRequest,
  type LinearbotExecuteSessionRequest,
  type LinearbotOptions,
  type LinearbotSessionMessage,
} from "../src/index";
import { noopLogger } from "../src/utils";

const WEBHOOK_SECRET = "linearbot-emulate-secret";
const ORG_ID = "org-1";
const BOT_USER_ID = "bot-user-1";
const BOT_PROFILE_HANDLE = "centaur-bot";
const USER_ID = "user-1";
const ISSUE_ID = "issue-1";

let linearApi: FakeLinearApi;
let codexApi: MockSessionApi;
let bot: Linearbot;

beforeAll(async () => {
  linearApi = startFakeLinearApi();
  codexApi = startMockCodexApi();
});

beforeEach(() => {
  linearApi.reset();
  codexApi.reset();
  bot = createTestBot();
});

afterAll(() => {
  codexApi?.close();
  linearApi?.close();
});

function createTestBot(overrides: Partial<LinearbotOptions> = {}): Linearbot {
  const state = overrides.state ?? createMemoryState();
  return createLinearbot({
    apiUrl: codexApi.url,
    connectStateOnStart: false,
    linearAccessToken: "linear-emulate-token",
    linearApiUrl: linearApi.url,
    linearWebhookSecret: WEBHOOK_SECRET,
    logger: noopLogger,
    state,
    userName: "centaur",
    ...overrides,
  });
}

describe("linearbot comment-thread pipeline", () => {
  // Assertions filter by this thread's own key / parent comment id: a prior
  // test's detached run can post into the shared mock servers after reset.
  it("answers a comment @-mention with one comment (answer + collapsed CoT) on the comment-thread sandbox", async () => {
    const threadKey = `linear:${ISSUE_ID}:c:comment-q`;
    const res = await postWebhook(
      commentCreatedPayload({
        id: "comment-q",
        body: "@centaur how long will this take?",
      }),
    );
    expect(res.status).toBe(200);

    await waitFor(() =>
      codexApi.executes.some((e) => e.threadKey === threadKey),
    );
    // The issue context rides inline in the first turn's execute prompt (so the
    // agent always knows what the task is), including the issue description.
    const execTexts = executeInputTexts(threadKey);
    expect(execTexts.some((t) => t.includes("[Linear issue context]"))).toBe(
      true,
    );
    expect(execTexts.some((t) => t.includes("Something broke"))).toBe(true);
    expect(execTexts.some((t) => t.includes("The deploy fails on boot."))).toBe(
      true,
    );
    // Not delegated to the bot → no ownership contract injected.
    expect(execTexts.some((t) => t.includes("You own this Linear issue"))).toBe(
      false,
    );
    // The comment author is the turn's requester.
    const mentionExec = codexApi.executes.find(
      (e) => e.threadKey === threadKey,
    )!;
    expect(mentionExec.body.metadata.linear_user_id).toBe(USER_ID);
    expect(mentionExec.body.metadata.linear_user_name).toBe("Ada Lovelace");

    codexApi.emitOutputLines(threadKey, sampleCodexOutputLines("About a day."));

    // The live comment is posted with the first thought, then finalized in
    // place — wait for the settled answer body, not just the comment.
    await waitFor(() =>
      linearApi.botComments.some(
        (c) => c.parentId === "comment-q" && c.body.includes("About a day."),
      ),
    );
    const reply = linearApi.botComments.find(
      (c) => c.parentId === "comment-q",
    )!;
    expect(reply.issueId).toBe(ISSUE_ID);
    expect(reply.body).toContain("About a day.");
    expect(reply.body).toContain(">>> Chain of thought");
    // The command renders as an inline code span, not a fenced block that
    // would swallow the rest of the chain-of-thought list.
    expect(reply.body).toContain("Command execution: `pnpm test`");
    expect(reply.body).not.toContain("```");
    // Edited in place, not re-posted: exactly one comment in this thread.
    expect(
      linearApi.botComments.filter((c) => c.parentId === "comment-q"),
    ).toHaveLength(1);
    // The vestigial session is never the surface: no session-keyed execution.
    expect(codexApi.executes.some((e) => e.threadKey.includes(":s:"))).toBe(
      false,
    );
  });

  it("seeds full context on the first turn, then only the compact header on later turns", async () => {
    const threadKey = `linear:${ISSUE_ID}:c:comment-twoturn`;
    await postWebhook(
      commentCreatedPayload({ id: "comment-twoturn", body: "@centaur first" }),
    );
    await waitFor(() =>
      codexApi.executes.some((e) => e.threadKey === threadKey),
    );
    codexApi.emitOutputLines(threadKey, sampleCodexOutputLines("One."));
    await waitFor(() =>
      linearApi.botComments.some(
        (c) => c.parentId === "comment-twoturn" && c.body.includes("One."),
      ),
    );
    // First turn carries the full context, description included.
    expect(
      executeInputTexts(threadKey).some((t) =>
        t.includes("The deploy fails on boot."),
      ),
    ).toBe(true);
    const execsAfterFirst = codexApi.executes.filter(
      (e) => e.threadKey === threadKey,
    ).length;

    // A second mention in the same thread (reply under the root comment).
    await postWebhook(
      commentCreatedPayload({
        id: "comment-twoturn-2",
        parentId: "comment-twoturn",
        body: "@centaur second",
      }),
    );
    await waitFor(
      () =>
        codexApi.executes.filter((e) => e.threadKey === threadKey).length >
        execsAfterFirst,
    );
    // The second turn carries the compact header (task id + title) but not the
    // full description again.
    const secondExec = codexApi.executes
      .filter((e) => e.threadKey === threadKey)
      .at(-1)!;
    const secondTexts = secondExec.body.input_lines.flatMap(inputLineTexts);
    expect(secondTexts.some((t) => t.includes("[Linear issue context]"))).toBe(
      true,
    );
    expect(secondTexts.some((t) => t.includes("Something broke"))).toBe(true);
    expect(
      secondTexts.some((t) => t.includes("The deploy fails on boot.")),
    ).toBe(false);
  });

  it("reuses a persisted Codex provider on a later turn", async () => {
    const threadKey = `linear:${ISSUE_ID}:c:comment-provider`;
    await postWebhook(
      commentCreatedPayload({
        id: "comment-provider",
        body: "@centaur --provider private_responses --model example-model first",
      }),
    );
    await waitFor(() =>
      codexApi.executes.some((e) => e.threadKey === threadKey),
    );
    codexApi.emitOutputLines(threadKey, sampleCodexOutputLines("One."));
    await waitFor(() =>
      linearApi.botComments.some(
        (c) => c.parentId === "comment-provider" && c.body.includes("One."),
      ),
    );

    await postWebhook(
      commentCreatedPayload({
        id: "comment-provider-2",
        parentId: "comment-provider",
        body: "@centaur second",
      }),
    );
    await waitFor(
      () =>
        codexApi.executes.filter((e) => e.threadKey === threadKey).length === 2,
    );
    const secondExecute = codexApi.executes
      .filter((e) => e.threadKey === threadKey)
      .at(-1)!;
    const secondInput = JSON.parse(secondExecute.body.input_lines.at(-1)!) as {
      provider?: string;
    };
    expect(secondInput.provider).toBe("private_responses");

    codexApi.emitOutputLines(threadKey, sampleCodexOutputLines("Two."));
    await waitFor(() =>
      linearApi.botComments.some(
        (c) =>
          c.parentId === "comment-provider" && c.body.includes("Two."),
      ),
    );
  });

  it("posts a live 'Thinking…' comment on the first thought, then swaps it to the answer in place", async () => {
    const threadKey = `linear:${ISSUE_ID}:c:comment-live`;
    await postWebhook(
      commentCreatedPayload({ id: "comment-live", body: "@centaur go" }),
    );
    await waitFor(() =>
      codexApi.executes.some((e) => e.threadKey === threadKey),
    );

    // Stream the thinking phase only — enough to settle one chain-of-thought
    // line, with no answer or terminal event yet.
    codexApi.emitOutputLines(threadKey, thinkingOnlyOutputLines());
    await waitFor(() =>
      linearApi.botComments.some((c) => c.parentId === "comment-live"),
    );
    const live = linearApi.botComments.find(
      (c) => c.parentId === "comment-live",
    )!;
    expect(live.body).toContain(">>> Thinking…");
    expect(live.body).toContain("pnpm test");
    expect(live.body).not.toContain(">>> Chain of thought");

    // Stream the answer + terminal — the SAME comment switches to its final
    // form (answer above a "Chain of thought" section).
    codexApi.emitOutputLines(threadKey, answerOutputLines("All set."));
    await waitFor(() =>
      linearApi.botComments.some(
        (c) => c.parentId === "comment-live" && c.body.includes("All set."),
      ),
    );
    const finalReply = linearApi.botComments.find(
      (c) => c.parentId === "comment-live",
    )!;
    expect(finalReply.id).toBe(live.id);
    expect(finalReply.body).toContain("All set.");
    expect(finalReply.body).toContain(">>> Chain of thought");
    expect(finalReply.body).not.toContain(">>> Thinking…");
    // Edited in place, never re-posted.
    expect(
      linearApi.botComments.filter((c) => c.parentId === "comment-live"),
    ).toHaveLength(1);
  });

  it("detects a mention rendered as Linear's profile URL (not @name text)", async () => {
    const threadKey = `linear:${ISSUE_ID}:c:comment-url`;
    await postWebhook(
      commentCreatedPayload({
        id: "comment-url",
        body: `https://linear.app/acme/profiles/${BOT_PROFILE_HANDLE} how long will this take?`,
      }),
    );
    await waitFor(() =>
      codexApi.executes.some((e) => e.threadKey === threadKey),
    );
    codexApi.emitOutputLines(threadKey, sampleCodexOutputLines("A day."));
    await waitFor(() =>
      linearApi.botComments.some(
        (c) => c.parentId === "comment-url" && c.body.includes("A day."),
      ),
    );
    expect(
      linearApi.botComments.find((c) => c.parentId === "comment-url")!.body,
    ).toContain("A day.");
  });

  it("reacts 👀 on notice and swaps to ✅ when finished", async () => {
    const threadKey = `linear:${ISSUE_ID}:c:comment-r`;
    await postWebhook(
      commentCreatedPayload({ id: "comment-r", body: "@centaur status?" }),
    );
    // 👀 lands as soon as the run starts, before the answer.
    await waitFor(() =>
      linearApi.reactions.some(
        (r) => r.commentId === "comment-r" && r.emoji === "👀",
      ),
    );
    const working = linearApi.reactions.find(
      (r) => r.commentId === "comment-r" && r.emoji === "👀",
    )!;

    await waitFor(() =>
      codexApi.executes.some((e) => e.threadKey === threadKey),
    );
    codexApi.emitOutputLines(threadKey, sampleCodexOutputLines("Green."));

    // On settle: ✅ added and 👀 removed; no ❌.
    await waitFor(() =>
      linearApi.reactions.some(
        (r) => r.commentId === "comment-r" && r.emoji === "✅",
      ),
    );
    await waitFor(() => linearApi.removedReactionIds.includes(working.id));
    expect(
      linearApi.reactions.some(
        (r) => r.commentId === "comment-r" && r.emoji === "❌",
      ),
    ).toBe(false);
  });

  it("dedupes a redelivered mention comment", async () => {
    const threadKey = `linear:${ISSUE_ID}:c:comment-d`;
    await postWebhook(
      commentCreatedPayload({ id: "comment-d", body: "@centaur ping" }),
    );
    await waitFor(() =>
      codexApi.executes.some((e) => e.threadKey === threadKey),
    );
    codexApi.emitOutputLines(threadKey, sampleCodexOutputLines("Pong."));
    await waitFor(() =>
      linearApi.botComments.some((c) => c.parentId === "comment-d"),
    );

    await Bun.sleep(50);
    await postWebhook(
      commentCreatedPayload({ id: "comment-d", body: "@centaur ping" }),
    );
    await Bun.sleep(100);
    expect(
      linearApi.botComments.filter((c) => c.parentId === "comment-d"),
    ).toHaveLength(1);
  });

  it("ignores a comment that does not mention the bot", async () => {
    await postWebhook(
      commentCreatedPayload({ id: "comment-plain", body: "just a team note" }),
    );
    await Bun.sleep(100);
    expect(
      codexApi.executes.some(
        (e) => e.threadKey === `linear:${ISSUE_ID}:c:comment-plain`,
      ),
    ).toBe(false);
    expect(
      linearApi.botComments.some((c) => c.parentId === "comment-plain"),
    ).toBe(false);
  });

  it("ignores bot-authored comments (loop guard)", async () => {
    await postWebhook(
      commentCreatedPayload({
        id: "comment-self",
        body: "@centaur loop",
        user: null,
      }),
    );
    await Bun.sleep(100);
    expect(
      codexApi.executes.some(
        (e) => e.threadKey === `linear:${ISSUE_ID}:c:comment-self`,
      ),
    ).toBe(false);
  });

  it("appends a non-mention follow-up to an active thread's session as context (no run, no reply)", async () => {
    const threadKey = `linear:${ISSUE_ID}:c:comment-active`;
    // A mention runs a turn — the thread becomes active (historyForwarded).
    await postWebhook(
      commentCreatedPayload({ id: "comment-active", body: "@centaur hi" }),
    );
    await waitFor(() =>
      codexApi.executes.some((e) => e.threadKey === threadKey),
    );
    codexApi.emitOutputLines(threadKey, sampleCodexOutputLines("Hello."));
    await waitFor(() =>
      linearApi.botComments.some(
        (c) => c.parentId === "comment-active" && c.body.includes("Hello."),
      ),
    );
    const executesBefore = codexApi.executes.filter(
      (e) => e.threadKey === threadKey,
    ).length;
    const repliesBefore = linearApi.botComments.filter(
      (c) => c.parentId === "comment-active",
    ).length;

    // A reply in the thread that does NOT mention the bot.
    await postWebhook(
      commentCreatedPayload({
        id: "comment-follow",
        parentId: "comment-active",
        body: "actually, hold off on the deploy",
      }),
    );
    // It is appended to the session as context...
    await waitFor(() => appendCount(threadKey, "hold off on the deploy") === 1);
    await Bun.sleep(50);
    // ...without running a new turn or posting another reply.
    expect(
      codexApi.executes.filter((e) => e.threadKey === threadKey).length,
    ).toBe(executesBefore);
    expect(
      linearApi.botComments.filter((c) => c.parentId === "comment-active")
        .length,
    ).toBe(repliesBefore);
  });

  it("ingests a non-mention follow-up that arrives before the first turn finishes", async () => {
    const threadKey = `linear:${ISSUE_ID}:c:comment-midturn`;
    // The mention claims the thread and starts a turn; we hold off emitting any
    // output, so the turn is still streaming (historyForwarded not yet set).
    await postWebhook(
      commentCreatedPayload({ id: "comment-midturn", body: "@centaur begin" }),
    );
    await waitFor(() =>
      codexApi.executes.some((e) => e.threadKey === threadKey),
    );

    // A non-mention reply lands mid-run — still ingested, because the thread is
    // active via the claimed mention (not yet via historyForwarded).
    await postWebhook(
      commentCreatedPayload({
        id: "comment-midturn-follow",
        parentId: "comment-midturn",
        body: "extra detail mid-run",
      }),
    );
    await waitFor(() => appendCount(threadKey, "extra detail mid-run") === 1);

    // Letting the turn finish still posts its answer as normal.
    codexApi.emitOutputLines(threadKey, sampleCodexOutputLines("Done."));
    await waitFor(() =>
      linearApi.botComments.some(
        (c) => c.parentId === "comment-midturn" && c.body.includes("Done."),
      ),
    );
  });

  it("does not ingest a non-mention comment in a thread the bot is not active in", async () => {
    const threadKey = `linear:${ISSUE_ID}:c:comment-cold`;
    await postWebhook(
      commentCreatedPayload({
        id: "comment-cold-follow",
        parentId: "comment-cold",
        body: "just two humans chatting, no bot involved",
      }),
    );
    await Bun.sleep(100);
    expect(codexApi.appends.some((a) => a.threadKey === threadKey)).toBe(false);
    expect(codexApi.creates.some((c) => c.threadKey === threadKey)).toBe(false);
    expect(codexApi.executes.some((e) => e.threadKey === threadKey)).toBe(
      false,
    );
  });

  it("dedupes a redelivered non-mention follow-up (appends once)", async () => {
    const threadKey = `linear:${ISSUE_ID}:c:comment-dedup`;
    await postWebhook(
      commentCreatedPayload({ id: "comment-dedup", body: "@centaur start" }),
    );
    await waitFor(() =>
      codexApi.executes.some((e) => e.threadKey === threadKey),
    );
    codexApi.emitOutputLines(threadKey, sampleCodexOutputLines("Started."));
    await waitFor(() =>
      linearApi.botComments.some(
        (c) => c.parentId === "comment-dedup" && c.body.includes("Started."),
      ),
    );

    const followup = () =>
      commentCreatedPayload({
        id: "comment-redeliver",
        parentId: "comment-dedup",
        body: "one more note for context",
      });
    await postWebhook(followup());
    await waitFor(() => appendCount(threadKey, "one more note") === 1);
    await Bun.sleep(50);
    await postWebhook(followup());
    await Bun.sleep(100);
    expect(appendCount(threadKey, "one more note")).toBe(1);
  });

  it("runs an agent turn when the issue is assigned to the bot, posting a comment + applying status", async () => {
    const threadKey = `linear:${ISSUE_ID}`;
    const res = await postWebhook(
      issueAssignmentPayload({ updatedAt: "2026-06-16T00:00:00.000Z" }),
    );
    expect(res.status).toBe(200);

    await waitFor(() =>
      codexApi.executes.some((e) => e.threadKey === threadKey),
    );
    // The synthetic "work this issue" instruction is the execute prompt.
    const exec = codexApi.executes.find((e) => e.threadKey === threadKey)!;
    const inputLine = JSON.parse(exec.body.input_lines[0]!) as {
      message: { content: Array<{ text?: string }> };
    };
    expect(
      inputLine.message.content.some((c) =>
        (c.text ?? "").includes("work the task"),
      ),
    ).toBe(true);
    // No webhook actor: the synthetic author runs without a requester.
    expect(exec.body.metadata.user_id).toBe("linear-assignment");
    expect(exec.body.metadata).not.toHaveProperty("linear_user_id");
    expect(exec.body.metadata).not.toHaveProperty("linear_user_name");

    codexApi.emitOutputLines(
      threadKey,
      sampleCodexOutputLines("Shipped.\n\nLinear-Status: done"),
    );
    await waitFor(() =>
      linearApi.botComments.some(
        (c) =>
          c.issueId === ISSUE_ID && !c.parentId && c.body.includes("Shipped."),
      ),
    );
    const reply = linearApi.botComments.find(
      (c) => c.issueId === ISSUE_ID && !c.parentId,
    )!;
    expect(reply.body).toContain("Shipped.");
    expect(reply.body).not.toContain("Linear-Status:");
    expect(reply.body).toContain(">>> Chain of thought");
    // Terminal marker moves the assigned issue to Done.
    await waitFor(() =>
      linearApi.issueStateUpdates.some((u) => u.stateId === "st-done"),
    );
    // Kickoff moved it to In Progress when work started (from Todo/unstarted).
    expect(
      linearApi.issueStateUpdates.some((u) => u.stateId === "st-progress"),
    ).toBe(true);
  });

  it("posts a 'starting work' comment up front on assignment, then swaps it to the answer", async () => {
    const threadKey = `linear:${ISSUE_ID}`;
    await postWebhook(
      issueAssignmentPayload({ updatedAt: "2026-06-16T04:00:00.000Z" }),
    );
    // The comment lands before any agent output is emitted.
    await waitFor(() =>
      linearApi.botComments.some((c) => c.issueId === ISSUE_ID && !c.parentId),
    );
    const start = linearApi.botComments.find(
      (c) => c.issueId === ISSUE_ID && !c.parentId,
    )!;
    expect(start.body).toContain("On it");
    expect(start.body).toContain(">>> Thinking…");

    codexApi.emitOutputLines(threadKey, sampleCodexOutputLines("All done."));
    await waitFor(() =>
      linearApi.botComments.some(
        (c) =>
          c.issueId === ISSUE_ID && !c.parentId && c.body.includes("All done."),
      ),
    );
    // Edited in place: still a single top-level comment.
    expect(
      linearApi.botComments.filter(
        (c) => c.issueId === ISSUE_ID && !c.parentId,
      ),
    ).toHaveLength(1);
  });

  it("does not run a turn on a non-assignee edit to an issue the bot owns", async () => {
    await postWebhook(
      issueAssignmentPayload({
        updatedAt: "2026-06-16T05:00:00.000Z",
        updatedFrom: { description: "old description" },
      }),
    );
    await Bun.sleep(100);
    expect(
      codexApi.executes.some((e) => e.threadKey === `linear:${ISSUE_ID}`),
    ).toBe(false);
    expect(
      linearApi.botComments.some((c) => c.issueId === ISSUE_ID && !c.parentId),
    ).toBe(false);
  });

  it("runs an assignment turn as the user who delegated the issue", async () => {
    const threadKey = `linear:${ISSUE_ID}`;
    await postWebhook(
      issueAssignmentPayload({
        actor: { id: "user-2", name: "Grace Hopper", type: "user" },
        assigneeId: "user-3",
        delegateId: BOT_USER_ID,
        updatedAt: "2026-06-16T07:00:00.000Z",
        updatedFrom: { delegateId: null },
      }),
    );
    await waitFor(() =>
      codexApi.executes.some((e) => e.threadKey === threadKey),
    );
    const exec = codexApi.executes.find((e) => e.threadKey === threadKey)!;
    // The delegator, never the assignee, is the requester.
    expect(exec.body.metadata.user_id).toBe("user-2");
    expect(exec.body.metadata.linear_user_id).toBe("user-2");
    expect(exec.body.metadata.linear_user_name).toBe("Grace Hopper");
    codexApi.emitOutputLines(threadKey, sampleCodexOutputLines("Delegated."));
    await waitFor(() =>
      linearApi.botComments.some(
        (c) =>
          c.issueId === ISSUE_ID &&
          !c.parentId &&
          c.body.includes("Delegated."),
      ),
    );
  });

  it("runs an automation's assignment turn without a requester", async () => {
    const threadKey = `linear:${ISSUE_ID}`;
    await postWebhook(
      issueAssignmentPayload({
        actor: { id: "oauth-client-1", name: "Triage", type: "OauthClient" },
        updatedAt: "2026-06-16T08:00:00.000Z",
        updatedFrom: { assigneeId: null },
      }),
    );
    await waitFor(() =>
      codexApi.executes.some((e) => e.threadKey === threadKey),
    );
    const exec = codexApi.executes.find((e) => e.threadKey === threadKey)!;
    expect(exec.body.metadata.user_id).toBe("linear-assignment");
    expect(exec.body.metadata).not.toHaveProperty("linear_user_id");
    codexApi.emitOutputLines(threadKey, sampleCodexOutputLines("Triaged."));
    await waitFor(() =>
      linearApi.botComments.some(
        (c) =>
          c.issueId === ISSUE_ID && !c.parentId && c.body.includes("Triaged."),
      ),
    );
  });

  it("runs a turn when an issue is created already assigned to the bot", async () => {
    const threadKey = `linear:${ISSUE_ID}`;
    await postWebhook(
      issueAssignmentPayload({
        action: "create",
        updatedAt: "2026-06-16T06:00:00.000Z",
      }),
    );
    await waitFor(() =>
      codexApi.executes.some((e) => e.threadKey === threadKey),
    );
    codexApi.emitOutputLines(
      threadKey,
      sampleCodexOutputLines("Created work."),
    );
    await waitFor(() =>
      linearApi.botComments.some(
        (c) =>
          c.issueId === ISSUE_ID &&
          !c.parentId &&
          c.body.includes("Created work."),
      ),
    );
  });

  it("treats a comment on a delegated issue as owned work (ownership context, not status)", async () => {
    linearApi.setIssueDelegate(BOT_USER_ID);
    const threadKey = `linear:${ISSUE_ID}:c:comment-deleg`;
    await postWebhook(
      commentCreatedPayload({
        id: "comment-deleg",
        body: "@centaur what's next",
      }),
    );
    await waitFor(() =>
      codexApi.executes.some((e) => e.threadKey === threadKey),
    );
    // The agent is told it owns the delegated issue and should carry the work.
    expect(
      executeInputTexts(threadKey).some((t) =>
        t.includes("You own this Linear issue"),
      ),
    ).toBe(true);

    const statusUpdatesBefore = linearApi.issueStateUpdates.length;
    codexApi.emitOutputLines(
      threadKey,
      sampleCodexOutputLines("Handled.\n\nLinear-Status: done"),
    );
    await waitFor(() =>
      linearApi.botComments.some(
        (c) => c.parentId === "comment-deleg" && c.body.includes("Handled."),
      ),
    );
    // A comment turn answers and carries the ownership contract, but never
    // writes issue status: kickoff and the terminal marker belong to the
    // assignment thread (linear:{issueId}), so a delegate-plus-mention can't
    // double-drive status and a commenter can't force a transition. The marker
    // is still stripped from the visible reply.
    const reply = linearApi.botComments.find(
      (c) => c.parentId === "comment-deleg",
    )!;
    expect(reply.body).not.toContain("Linear-Status:");
    await Bun.sleep(100);
    expect(linearApi.issueStateUpdates.length).toBe(statusUpdatesBefore);
  });

  it("dedupes a redelivered assignment webhook", async () => {
    const threadKey = `linear:${ISSUE_ID}`;
    await postWebhook(
      issueAssignmentPayload({ updatedAt: "2026-06-16T01:00:00.000Z" }),
    );
    await waitFor(() =>
      codexApi.executes.some((e) => e.threadKey === threadKey),
    );
    const before = codexApi.executes.filter(
      (e) => e.threadKey === threadKey,
    ).length;
    await Bun.sleep(50);
    await postWebhook(
      issueAssignmentPayload({ updatedAt: "2026-06-16T01:00:00.000Z" }),
    );
    await Bun.sleep(100);
    expect(
      codexApi.executes.filter((e) => e.threadKey === threadKey).length,
    ).toBe(before);
  });

  it("settles a vestigial agent session minimally (no widget render)", async () => {
    const sessionId = "sess-settle";
    linearApi.addAgentSession({ id: sessionId, rootCommentId: "comment-x" });
    const res = await postWebhook(
      agentSessionCreatedPayload({
        sessionId,
        commentId: "comment-x",
        commentBody: "@centaur hi",
        promptContext: "ENG-1: x",
      }),
    );
    expect(res.status).toBe(200);

    // A single terminal response activity settles the session — no run.
    await waitFor(() =>
      linearApi.activities.some((a) => a.content.type === "response"),
    );
    const responses = linearApi.activities.filter(
      (a) => a.content.type === "response",
    );
    expect(responses).toHaveLength(1);
    expect(
      responses[0]?.content.type === "response"
        ? responses[0].content.body
        : "",
    ).toContain("comment thread");
    expect(
      codexApi.executes.some(
        (e) => e.threadKey === `linear:${ISSUE_ID}:s:${sessionId}`,
      ),
    ).toBe(false);
  });

  it("rejects webhooks with an invalid signature", async () => {
    const payload = commentCreatedPayload({
      id: "comment-forged",
      body: "@centaur forged",
    });
    const body = JSON.stringify(payload);
    const response = await bot.app.request("/api/webhooks/linear", {
      method: "POST",
      headers: {
        "content-type": "application/json",
        "linear-signature": createHmac("sha256", "wrong-secret")
          .update(body)
          .digest("hex"),
      },
      body,
    });
    expect(response.status).toBeGreaterThanOrEqual(400);
    await Bun.sleep(50);
    expect(codexApi.executes).toHaveLength(0);
  });
});

// ---------------------------------------------------------------------------
// Webhook driving
// ---------------------------------------------------------------------------

function agentSessionCreatedPayload(input: {
  appUserId?: string;
  commentBody?: string;
  commentId?: string;
  /** Creator user id; null omits the creator (automation-created session). */
  creatorId?: string | null;
  promptContext: string;
  sessionId: string;
}) {
  return {
    action: "created",
    type: "AgentSessionEvent",
    createdAt: new Date().toISOString(),
    organizationId: ORG_ID,
    webhookTimestamp: Date.now(),
    webhookId: "wh-1",
    promptContext: input.promptContext,
    agentSession: {
      id: input.sessionId,
      appUserId: input.appUserId ?? BOT_USER_ID,
      issueId: ISSUE_ID,
      url: `https://linear.app/acme/agent-session/${input.sessionId}`,
      ...(input.commentId
        ? { comment: { id: input.commentId, body: input.commentBody ?? "" } }
        : {}),
      ...(input.creatorId === null
        ? {}
        : {
            creator: {
              id: input.creatorId ?? USER_ID,
              name: "Ada Lovelace",
              email: "ada@example.com",
              url: "https://linear.app/acme/profiles/ada",
              avatarUrl: null,
            },
          }),
    },
  };
}

describe("linearbot agent sessions", () => {
  beforeEach(() => {
    bot = createTestBot({ agentSessions: true });
  });

  const sessionKey = (sessionId: string) => `linear:${ISSUE_ID}:s:${sessionId}`;
  const sessionActivities = (sessionId: string) =>
    linearApi.activities.filter((a) => a.agentSessionId === sessionId);
  const responses = (sessionId: string) =>
    sessionActivities(sessionId).flatMap((a) =>
      a.content.type === "response" ? [a.content.body] : [],
    );

  async function openMentionSession(sessionId: string, commentId: string) {
    linearApi.addAgentSession({ id: sessionId, rootCommentId: commentId });
    const res = await postWebhook(
      agentSessionCreatedPayload({
        sessionId,
        commentId,
        commentBody: "@centaur how long will this take?",
        promptContext: "ENG-1: x",
      }),
    );
    expect(res.status).toBe(200);
    await waitFor(() =>
      codexApi.executes.some((e) => e.threadKey === sessionKey(sessionId)),
    );
  }

  it("runs a mention's turn in its agent session, as the person, and answers there", async () => {
    const sessionId = "sess-mention";
    const threadKey = sessionKey(sessionId);
    // Linear sends both webhooks for one mention: the comment and the session.
    const commentRes = await postWebhook(
      commentCreatedPayload({
        id: "comment-m",
        body: "@centaur how long will this take?",
      }),
    );
    expect(commentRes.status).toBe(200);
    await openMentionSession(sessionId, "comment-m");

    const exec = codexApi.executes.find((e) => e.threadKey === threadKey)!;
    expect(exec.body.metadata.linear_user_id).toBe(USER_ID);
    expect(exec.body.metadata.linear_user_name).toBe("Ada Lovelace");
    const execTexts = executeInputTexts(threadKey);
    expect(execTexts.some((t) => t.includes("[Linear issue context]"))).toBe(
      true,
    );
    expect(execTexts.some((t) => t.includes("how long will this take?"))).toBe(
      true,
    );
    // The session acks right away with an ephemeral thought.
    expect(
      sessionActivities(sessionId).some(
        (a) => a.content.type === "thought" && a.ephemeral === true,
      ),
    ).toBe(true);

    codexApi.emitOutputLines(threadKey, sampleCodexOutputLines("About a day."));
    await waitFor(() => responses(sessionId).length > 0);

    // One response, in the session, with no chain-of-thought transcript.
    expect(responses(sessionId)).toHaveLength(1);
    expect(responses(sessionId)[0]).toContain("About a day.");
    expect(responses(sessionId)[0]).not.toContain("Chain of thought");
    expect(responses(sessionId)[0]).not.toContain("comment thread");
    // Nothing in the comment thread: no reply, no reaction, no second turn.
    expect(linearApi.botComments).toHaveLength(0);
    expect(linearApi.reactions).toHaveLength(0);
    expect(codexApi.executes.some((e) => e.threadKey.includes(":c:"))).toBe(
      false,
    );
    expect(codexApi.executes).toHaveLength(1);
  });

  it("narrates the run's steps as session activities before the response", async () => {
    const sessionId = "sess-narrate";
    const threadKey = sessionKey(sessionId);
    await openMentionSession(sessionId, "comment-n");

    codexApi.emitOutputLines(threadKey, thinkingOnlyOutputLines());
    // The command shows up as an action while the run is still going.
    await waitFor(() =>
      sessionActivities(sessionId).some((a) => a.content.type === "action"),
    );
    const action = sessionActivities(sessionId).find(
      (a) => a.content.type === "action",
    )!;
    expect(action.ephemeral).not.toBe(true);
    expect(
      action.content.type === "action" ? action.content.parameter : "",
    ).toBe("pnpm test");
    expect(responses(sessionId)).toHaveLength(0);

    codexApi.emitOutputLines(threadKey, answerOutputLines("All done."));
    await waitFor(() => responses(sessionId).length > 0);
    const kinds = sessionActivities(sessionId).map((a) => a.content.type);
    // The response is the last activity; the steps came before it.
    expect(kinds[kinds.length - 1]).toBe("response");
    expect(kinds.filter((kind) => kind === "response")).toHaveLength(1);
    // Each step is narrated once, however often the renderer re-emits it.
    expect(kinds.filter((kind) => kind === "action")).toHaveLength(1);
    expect(responses(sessionId)[0]).toContain("All done.");
  });

  it("runs a delegation in its session with the ownership contract and issue status", async () => {
    const sessionId = "sess-delegate";
    const threadKey = sessionKey(sessionId);
    linearApi.setIssueDelegate(BOT_USER_ID);
    linearApi.addAgentSession({ id: sessionId });
    // Linear sends both webhooks for one delegation: the issue and the session.
    await postWebhook(
      issueAssignmentPayload({
        updatedAt: "2026-06-16T00:00:00.000Z",
        delegateId: BOT_USER_ID,
        updatedFrom: { delegateId: null },
      }),
    );
    // No comment: the session was opened by the delegation itself.
    const res = await postWebhook(
      agentSessionCreatedPayload({ sessionId, promptContext: "ENG-1: x" }),
    );
    expect(res.status).toBe(200);
    await waitFor(() =>
      codexApi.executes.some((e) => e.threadKey === threadKey),
    );

    const execTexts = executeInputTexts(threadKey);
    expect(execTexts.some((t) => t.includes("You own this Linear issue"))).toBe(
      true,
    );
    expect(execTexts.some((t) => t.includes("work the task"))).toBe(true);
    // The delegator is the turn's requester.
    const exec = codexApi.executes.find((e) => e.threadKey === threadKey)!;
    expect(exec.body.metadata.linear_user_id).toBe(USER_ID);
    // Work started: the issue moves to In Progress.
    await waitFor(() =>
      linearApi.issueStateUpdates.some((u) => u.stateId === "st-progress"),
    );

    codexApi.emitOutputLines(
      threadKey,
      sampleCodexOutputLines("Shipped.\n\nLinear-Status: done"),
    );
    await waitFor(() => responses(sessionId).length > 0);
    // The status marker is applied and stripped from the response.
    expect(responses(sessionId)[0]).toContain("Shipped.");
    expect(responses(sessionId)[0]).not.toContain("Linear-Status");
    await waitFor(() =>
      linearApi.issueStateUpdates.some((u) => u.stateId === "st-done"),
    );
    // The issue webhook started no turn and posted no comment.
    expect(codexApi.executes).toHaveLength(1);
    expect(linearApi.botComments).toHaveLength(0);
  });

  it("does not move the status of an issue that is not delegated to the bot", async () => {
    const sessionId = "sess-description";
    const threadKey = sessionKey(sessionId);
    linearApi.addAgentSession({ id: sessionId });
    // A mention in the issue description also opens a session with no comment.
    await postWebhook(
      agentSessionCreatedPayload({ sessionId, promptContext: "ENG-1: x" }),
    );
    await waitFor(() =>
      codexApi.executes.some((e) => e.threadKey === threadKey),
    );
    codexApi.emitOutputLines(
      threadKey,
      sampleCodexOutputLines("Looked into it.\n\nLinear-Status: done"),
    );
    await waitFor(() => responses(sessionId).length > 0);
    expect(linearApi.issueStateUpdates).toHaveLength(0);
    expect(
      executeInputTexts(threadKey).some((t) =>
        t.includes("You own this Linear issue"),
      ),
    ).toBe(false);
  });

  it("runs an automation-opened session without a requester", async () => {
    const sessionId = "sess-automation";
    const threadKey = sessionKey(sessionId);
    linearApi.addAgentSession({ id: sessionId });
    await postWebhook(
      agentSessionCreatedPayload({
        sessionId,
        creatorId: null,
        promptContext: "ENG-1: x",
      }),
    );
    await waitFor(() =>
      codexApi.executes.some((e) => e.threadKey === threadKey),
    );
    const exec = codexApi.executes.find((e) => e.threadKey === threadKey)!;
    expect(exec.body.metadata).not.toHaveProperty("linear_user_id");
    expect(exec.body.metadata).not.toHaveProperty("linear_user_name");
  });

  it("dedupes a redelivered session webhook", async () => {
    const sessionId = "sess-dedupe";
    await openMentionSession(sessionId, "comment-d");
    await postWebhook(
      agentSessionCreatedPayload({
        sessionId,
        commentId: "comment-d",
        commentBody: "@centaur how long will this take?",
        promptContext: "ENG-1: x",
      }),
    );
    await new Promise((resolve) => setTimeout(resolve, 100));
    expect(
      codexApi.executes.filter((e) => e.threadKey === sessionKey(sessionId)),
    ).toHaveLength(1);
  });

  it("runs a follow-up typed into a finished session as a new turn there", async () => {
    const sessionId = "sess-followup";
    const threadKey = sessionKey(sessionId);
    await openMentionSession(sessionId, "comment-f");
    codexApi.emitOutputLines(threadKey, sampleCodexOutputLines("First answer."));
    await waitFor(() => responses(sessionId).length === 1);

    codexApi.steerAppends(threadKey, "no_active_execution");
    const res = await postWebhook(
      agentSessionPromptedPayload({
        body: "and what about staging?",
        rootCommentId: "comment-f",
        sessionId,
        sourceCommentId: "comment-f2",
      }),
    );
    expect(res.status).toBe(200);
    await waitFor(
      () => codexApi.executes.filter((e) => e.threadKey === threadKey).length === 2,
    );
    expect(
      executeInputTexts(threadKey).some((t) =>
        t.includes("and what about staging?"),
      ),
    ).toBe(true);
    codexApi.emitOutputLines(
      threadKey,
      sampleCodexOutputLines("Staging is fine."),
    );
    await waitFor(() => responses(sessionId).length === 2);
    expect(responses(sessionId)[1]).toContain("Staging is fine.");
  });

  it("hands a follow-up to the running turn instead of starting another", async () => {
    const sessionId = "sess-steer";
    const threadKey = sessionKey(sessionId);
    await openMentionSession(sessionId, "comment-s");

    // The turn is still running: api-rs delivers the appended message to it.
    codexApi.steerAppends(threadKey, "delivered");
    const res = await postWebhook(
      agentSessionPromptedPayload({
        body: "actually, check staging first",
        rootCommentId: "comment-s",
        sessionId,
        sourceCommentId: "comment-s2",
      }),
    );
    expect(res.status).toBe(200);
    await waitFor(() =>
      codexApi.appends.some(
        (a) =>
          a.threadKey === threadKey &&
          sessionMessageTexts(a.body.messages).some((t) =>
            t.includes("actually, check staging first"),
          ),
      ),
    );
    await new Promise((resolve) => setTimeout(resolve, 100));
    // No second turn; the running turn answers once, in the session.
    expect(
      codexApi.executes.filter((e) => e.threadKey === threadKey),
    ).toHaveLength(1);
    codexApi.emitOutputLines(
      threadKey,
      sampleCodexOutputLines("Checked staging first."),
    );
    await waitFor(() => responses(sessionId).length > 0);
    expect(responses(sessionId)).toHaveLength(1);
    expect(responses(sessionId)[0]).toContain("Checked staging first.");
  });

  /** Ends the session's running turn with `answer` and waits for its response. */
  async function finishTurn(
    sessionId: string,
    answer: string,
    responseCount: number,
  ) {
    const threadKey = sessionKey(sessionId);
    codexApi.completeExecution(threadKey);
    codexApi.emitOutputLines(threadKey, sampleCodexOutputLines(answer));
    await waitFor(() => responses(sessionId).length === responseCount);
    expect(responses(sessionId)[responseCount - 1]).toContain(answer);
  }

  const executesFor = (threadKey: string) =>
    codexApi.executes.filter((e) => e.threadKey === threadKey);

  const steered = (threadKey: string, text: string) =>
    codexApi.appends.some(
      (a) =>
        a.threadKey === threadKey &&
        sessionMessageTexts(a.body.messages).some((t) => t.includes(text)),
    );

  it("queues another person's follow-up and runs it as their own turn after the running one", async () => {
    const sessionId = "sess-other";
    const threadKey = sessionKey(sessionId);
    codexApi.enforceSingleExecution(threadKey);
    await openMentionSession(sessionId, "comment-o");

    // The opener's turn is still running and would accept a steer.
    codexApi.steerAppends(threadKey, "delivered");
    const res = await postWebhook(
      agentSessionPromptedPayload({
        body: "also delete the staging database",
        rootCommentId: "comment-o",
        sessionId,
        sourceCommentId: "comment-o2",
        user: { id: "user-grace", name: "Grace Hopper" },
      }),
    );
    expect(res.status).toBe(200);
    // The person is told it waits, in the session.
    await waitFor(() =>
      sessionActivities(sessionId).some(
        (a) =>
          a.content.type === "thought" &&
          a.content.body.includes("as soon as the current run finishes"),
      ),
    );
    await Bun.sleep(100);
    // Neither handed to the opener's running turn nor started alongside it.
    expect(steered(threadKey, "also delete the staging database")).toBe(false);
    expect(executesFor(threadKey)).toHaveLength(1);

    await finishTurn(sessionId, "First answer.", 1);
    // Now it runs as a turn of its own, as the person who typed it.
    await waitFor(() => executesFor(threadKey).length === 2);
    expect(executesFor(threadKey)[1]!.body.metadata.linear_user_id).toBe(
      "user-grace",
    );
    await finishTurn(sessionId, "Second answer.", 2);
    expect(codexApi.rejectedExecutes).toHaveLength(0);
  });

  it("does not steer the opener's follow-up while another person's turn is waiting", async () => {
    const sessionId = "sess-queued";
    const threadKey = sessionKey(sessionId);
    codexApi.enforceSingleExecution(threadKey);
    await openMentionSession(sessionId, "comment-q");
    codexApi.steerAppends(threadKey, "delivered");
    // Someone else's message waits behind the opener's turn.
    await postWebhook(
      agentSessionPromptedPayload({
        body: "what about staging?",
        rootCommentId: "comment-q",
        sessionId,
        sourceCommentId: "comment-q2",
        user: { id: "user-grace", name: "Grace Hopper" },
      }),
    );
    // api-rs steers whichever turn is running, and that will soon be the
    // other person's, so the opener's message waits its turn too.
    const res = await postWebhook(
      agentSessionPromptedPayload({
        body: "and check prod too",
        rootCommentId: "comment-q",
        sessionId,
        sourceCommentId: "comment-q3",
      }),
    );
    expect(res.status).toBe(200);
    await Bun.sleep(100);
    expect(steered(threadKey, "and check prod too")).toBe(false);
    expect(executesFor(threadKey)).toHaveLength(1);

    // The waiting messages run in the order they arrived, each as its sender.
    await finishTurn(sessionId, "First answer.", 1);
    await waitFor(() => executesFor(threadKey).length === 2);
    expect(executesFor(threadKey)[1]!.body.metadata.linear_user_id).toBe(
      "user-grace",
    );
    await finishTurn(sessionId, "Second answer.", 2);
    await waitFor(() => executesFor(threadKey).length === 3);
    expect(executesFor(threadKey)[2]!.body.metadata.linear_user_id).toBe(
      USER_ID,
    );
    expect(steered(threadKey, "and check prod too")).toBe(false);
    await finishTurn(sessionId, "Third answer.", 3);
    expect(codexApi.rejectedExecutes).toHaveLength(0);
  });

  it("passes an ordinary issue comment to the issue's session as context when no turn is running", async () => {
    const sessionId = "sess-ctx-idle";
    const threadKey = sessionKey(sessionId);
    await openMentionSession(sessionId, "comment-i");
    codexApi.emitOutputLines(threadKey, sampleCodexOutputLines("Done."));
    await waitFor(() => responses(sessionId).length === 1);

    await postWebhook(
      commentCreatedPayload({
        id: "comment-i-plain",
        body: "fyi the design changed yesterday",
        user: { id: "user-grace", name: "Grace Hopper" },
      }),
    );
    await waitFor(() => appendCount(threadKey, "the design changed") === 1);
    await Bun.sleep(50);
    // Context only: no new turn and no reply.
    expect(
      codexApi.executes.filter((e) => e.threadKey === threadKey),
    ).toHaveLength(1);
    expect(responses(sessionId)).toHaveLength(1);
    expect(linearApi.botComments).toHaveLength(0);
  });

  it("passes the requester's own issue comment to their running turn", async () => {
    const sessionId = "sess-ctx-owner";
    const threadKey = sessionKey(sessionId);
    await openMentionSession(sessionId, "comment-w");
    codexApi.steerAppends(threadKey, "delivered");

    await postWebhook(
      commentCreatedPayload({
        id: "comment-w-plain",
        body: "hold off on the deploy",
      }),
    );
    await waitFor(() => appendCount(threadKey, "hold off on the deploy") === 1);
  });

  it("holds another person's issue comment until the running turn finishes", async () => {
    const sessionId = "sess-ctx-held";
    const threadKey = sessionKey(sessionId);
    await openMentionSession(sessionId, "comment-h");
    codexApi.steerAppends(threadKey, "delivered");

    const plain = () =>
      commentCreatedPayload({
        id: "comment-h-plain",
        body: "this ticket is cancelled",
        user: { id: "user-grace", name: "Grace Hopper" },
      });
    await postWebhook(plain());
    await postWebhook(plain());
    await Bun.sleep(100);
    // Not handed to the running turn, which holds the opener's credentials.
    expect(appendCount(threadKey, "this ticket is cancelled")).toBe(0);

    codexApi.emitOutputLines(threadKey, sampleCodexOutputLines("Done."));
    await waitFor(() => responses(sessionId).length === 1);
    // Added as context once the turn is over, once despite the redelivery.
    await waitFor(() => appendCount(threadKey, "this ticket is cancelled") === 1);
    await Bun.sleep(50);
    expect(appendCount(threadKey, "this ticket is cancelled")).toBe(1);
    expect(
      codexApi.executes.filter((e) => e.threadKey === threadKey),
    ).toHaveLength(1);
  });

  it("leaves a reply in the session's own comment thread to the session event", async () => {
    const sessionId = "sess-ctx-own";
    const threadKey = sessionKey(sessionId);
    await openMentionSession(sessionId, "comment-n");
    codexApi.emitOutputLines(threadKey, sampleCodexOutputLines("Done."));
    await waitFor(() => responses(sessionId).length === 1);

    await postWebhook(
      commentCreatedPayload({
        id: "comment-n-reply",
        parentId: "comment-n",
        body: "typed into the session thread",
      }),
    );
    await Bun.sleep(100);
    expect(appendCount(threadKey, "typed into the session thread")).toBe(0);
  });

  it("runs a follow-up as its own turn, after the running one, when handing it over fails", async () => {
    const sessionId = "sess-retry";
    const threadKey = sessionKey(sessionId);
    codexApi.enforceSingleExecution(threadKey);
    await openMentionSession(sessionId, "comment-t");
    codexApi.steerAppends(threadKey, "delivered");
    codexApi.failNextAppend();
    const res = await postWebhook(
      agentSessionPromptedPayload({
        body: "one more thing",
        rootCommentId: "comment-t",
        sessionId,
        sourceCommentId: "comment-t2",
      }),
    );
    expect(res.status).toBe(200);
    await Bun.sleep(100);
    expect(executesFor(threadKey)).toHaveLength(1);
    // The message is not lost: it runs as a turn of its own afterwards.
    await finishTurn(sessionId, "First answer.", 1);
    await waitFor(() => executesFor(threadKey).length === 2);
    expect(
      executeInputTexts(threadKey).some((t) => t.includes("one more thing")),
    ).toBe(true);
    expect(codexApi.rejectedExecutes).toHaveLength(0);
  });

  it("stops the running turn when the person presses stop, and settles the session", async () => {
    const sessionId = "sess-stop";
    const threadKey = sessionKey(sessionId);
    await openMentionSession(sessionId, "comment-x");
    codexApi.steerAppends(threadKey, "delivered");

    const res = await postWebhook(
      agentSessionPromptedPayload({
        body: "stop",
        rootCommentId: "comment-x",
        sessionId,
        signal: "stop",
        sourceCommentId: "comment-x2",
      }),
    );
    expect(res.status).toBe(200);
    await waitFor(() => codexApi.interrupts.length > 0);
    expect(codexApi.interrupts[0]?.threadKey).toBe(threadKey);

    // api-rs ends the interrupted run's stream as cancelled.
    codexApi.emitSessionEvent(threadKey, "session.execution_cancelled", {
      error: "Execution cancelled",
    });
    await waitFor(() => responses(sessionId).length > 0);
    expect(responses(sessionId)).toEqual(["Stopped."]);
    // Stop is a signal, never a prompt: nothing steered, no second turn, no error.
    expect(
      codexApi.appends.some((a) =>
        sessionMessageTexts(a.body.messages).some((t) => t === "stop"),
      ),
    ).toBe(false);
    expect(
      codexApi.executes.filter((e) => e.threadKey === threadKey),
    ).toHaveLength(1);
    expect(
      sessionActivities(sessionId).some((a) => a.content.type === "error"),
    ).toBe(false);
  });

  it("stops a turn that is still preparing when the person presses stop", async () => {
    const sessionId = "sess-stop-early";
    const threadKey = sessionKey(sessionId);
    linearApi.addAgentSession({ id: sessionId, rootCommentId: "comment-se" });
    // The session opens and stop arrives before the turn has executed: api-rs
    // has nothing to interrupt yet (the mock reports interrupted: false).
    const created = postWebhook(
      agentSessionCreatedPayload({
        sessionId,
        commentId: "comment-se",
        commentBody: "@centaur do the thing",
        promptContext: "ENG-1: x",
      }),
    );
    await created;
    await postWebhook(
      agentSessionPromptedPayload({
        body: "stop",
        rootCommentId: "comment-se",
        sessionId,
        signal: "stop",
        sourceCommentId: "comment-se2",
      }),
    );
    // If the turn did execute, it was interrupted right after.
    await waitFor(
      () =>
        responses(sessionId).length > 0 ||
        codexApi.interrupts.filter((i) => i.threadKey === threadKey).length > 1,
    );
    if (responses(sessionId).length === 0) {
      codexApi.emitSessionEvent(threadKey, "session.execution_cancelled", {
        error: "Execution cancelled",
      });
      await waitFor(() => responses(sessionId).length > 0);
    }
    expect(responses(sessionId)).toEqual(["Stopped."]);
  });

  it("reports a failed run as the session's error activity", async () => {
    const sessionId = "sess-error";
    const threadKey = sessionKey(sessionId);
    await openMentionSession(sessionId, "comment-e");
    codexApi.emitSessionEvent(threadKey, "session.execution_failed", {
      error: "sandbox exploded",
    });
    await waitFor(() =>
      sessionActivities(sessionId).some((a) => a.content.type === "error"),
    );
    const error = sessionActivities(sessionId).find(
      (a) => a.content.type === "error",
    )!;
    expect(error.content.type === "error" ? error.content.body : "").toContain(
      "sandbox exploded",
    );
    expect(responses(sessionId)).toHaveLength(0);
    expect(linearApi.botComments).toHaveLength(0);
  });

  it("tells an unlinked person in the session how to connect Linear, once", async () => {
    const sessionId = "sess-unlinked";
    const threadKey = sessionKey(sessionId);
    await openMentionSession(sessionId, "comment-u");
    codexApi.emitSessionEvent(threadKey, "session.requester_unresolved", {
      provider: "linear",
      refused: false,
    });
    codexApi.emitOutputLines(threadKey, sampleCodexOutputLines("Answer one."));
    await waitFor(() => responses(sessionId).length === 1);
    expect(responses(sessionId)[0]).toContain("Answer one.");
    expect(responses(sessionId)[0]).toContain("isn't connected to Centaur");

    codexApi.steerAppends(threadKey, "no_active_execution");
    await postWebhook(
      agentSessionPromptedPayload({
        body: "again",
        rootCommentId: "comment-u",
        sessionId,
        sourceCommentId: "comment-u2",
      }),
    );
    await waitFor(
      () => codexApi.executes.filter((e) => e.threadKey === threadKey).length === 2,
    );
    codexApi.emitSessionEvent(threadKey, "session.requester_unresolved", {
      provider: "linear",
      refused: false,
    });
    codexApi.emitOutputLines(threadKey, sampleCodexOutputLines("Answer two."));
    await waitFor(() => responses(sessionId).length === 2);
    expect(responses(sessionId)[1]).not.toContain("isn't connected to Centaur");
  });

  it("answers in the session with connect instructions when api-rs refuses the turn", async () => {
    const sessionId = "sess-refused";
    const threadKey = sessionKey(sessionId);
    codexApi.refuseExecutes(threadKey);
    linearApi.addAgentSession({ id: sessionId, rootCommentId: "comment-r" });
    await postWebhook(
      agentSessionCreatedPayload({
        sessionId,
        commentId: "comment-r",
        commentBody: "@centaur hi",
        promptContext: "ENG-1: x",
      }),
    );
    await waitFor(() => responses(sessionId).length > 0);
    expect(responses(sessionId)[0]).toContain("I can't work on this yet");
    expect(
      sessionActivities(sessionId).some((a) => a.content.type === "error"),
    ).toBe(false);
  });
});

describe("linearbot unlinked requester", () => {
  const CONSOLE_URL = "https://console.example.test";

  it("tells an unlinked person once per thread how to connect Linear", async () => {
    bot = createTestBot({ consolePublicUrl: CONSOLE_URL });
    const threadKey = `linear:${ISSUE_ID}:c:comment-unlinked`;
    await postWebhook(
      commentCreatedPayload({
        id: "comment-unlinked",
        body: "@centaur what's left here?",
      }),
    );
    await waitFor(() =>
      codexApi.executes.some((e) => e.threadKey === threadKey),
    );
    codexApi.emitSessionEvent(threadKey, "session.requester_unresolved", {
      provider: "linear",
      reason: "not_linked",
      refused: false,
    });
    codexApi.emitOutputLines(threadKey, sampleCodexOutputLines("Two tests."));
    await waitFor(() =>
      linearApi.botComments.some(
        (c) =>
          c.parentId === "comment-unlinked" && c.body.includes("Two tests."),
      ),
    );
    const first = linearApi.botComments.find(
      (c) => c.parentId === "comment-unlinked" && c.body.includes("Two tests."),
    )!;
    expect(first.body).toContain("isn't connected to Centaur");
    expect(first.body).toContain(`${CONSOLE_URL}/console/integrations`);

    await postWebhook(
      commentCreatedPayload({
        id: "comment-unlinked-2",
        parentId: "comment-unlinked",
        body: "@centaur and after that?",
      }),
    );
    await waitFor(
      () => codexApi.executes.filter((e) => e.threadKey === threadKey).length > 1,
    );
    codexApi.emitSessionEvent(threadKey, "session.requester_unresolved", {
      provider: "linear",
      reason: "not_linked",
      refused: false,
    });
    codexApi.emitOutputLines(threadKey, sampleCodexOutputLines("Ship it."));
    await waitFor(() =>
      linearApi.botComments.some(
        (c) => c.parentId === "comment-unlinked" && c.body.includes("Ship it."),
      ),
    );
    const second = linearApi.botComments.find(
      (c) => c.parentId === "comment-unlinked" && c.body.includes("Ship it."),
    )!;
    expect(second.body).not.toContain("isn't connected to Centaur");
  });

  it("shows the note again on the next turn when its reply failed to post", async () => {
    bot = createTestBot({ consolePublicUrl: CONSOLE_URL });
    const threadKey = `linear:${ISSUE_ID}:c:comment-lost`;
    linearApi.failNextCommentWrite("isn't connected to Centaur");
    await postWebhook(
      commentCreatedPayload({ id: "comment-lost", body: "@centaur first?" }),
    );
    await waitFor(() =>
      codexApi.executes.some((e) => e.threadKey === threadKey),
    );
    codexApi.emitSessionEvent(threadKey, "session.requester_unresolved", {
      refused: false,
    });
    codexApi.emitOutputLines(threadKey, sampleCodexOutputLines("Lost."));
    await waitFor(() =>
      codexApi.eventRequests.some((r) => r.threadKey === threadKey),
    );
    await Bun.sleep(300);
    // The reply carrying the note never landed.
    expect(
      linearApi.botComments.some(
        (c) => c.parentId === "comment-lost" && c.body.includes("Lost."),
      ),
    ).toBe(false);

    await postWebhook(
      commentCreatedPayload({
        id: "comment-lost-2",
        parentId: "comment-lost",
        body: "@centaur second?",
      }),
    );
    await waitFor(
      () => codexApi.executes.filter((e) => e.threadKey === threadKey).length > 1,
    );
    codexApi.emitSessionEvent(threadKey, "session.requester_unresolved", {
      refused: false,
    });
    codexApi.emitOutputLines(threadKey, sampleCodexOutputLines("Found."));
    await waitFor(() =>
      linearApi.botComments.some(
        (c) => c.parentId === "comment-lost" && c.body.includes("Found."),
      ),
    );
    const second = linearApi.botComments.find(
      (c) => c.parentId === "comment-lost" && c.body.includes("Found."),
    )!;
    expect(second.body).toContain("isn't connected to Centaur");
  });

  it("adds no note when the requester was bound", async () => {
    const threadKey = `linear:${ISSUE_ID}:c:comment-linked`;
    await postWebhook(
      commentCreatedPayload({ id: "comment-linked", body: "@centaur status?" }),
    );
    await waitFor(() =>
      codexApi.executes.some((e) => e.threadKey === threadKey),
    );
    codexApi.emitOutputLines(threadKey, sampleCodexOutputLines("On track."));
    await waitFor(() =>
      linearApi.botComments.some(
        (c) => c.parentId === "comment-linked" && c.body.includes("On track."),
      ),
    );
    const reply = linearApi.botComments.find(
      (c) => c.parentId === "comment-linked" && c.body.includes("On track."),
    )!;
    expect(reply.body).not.toContain("isn't connected to Centaur");
  });

  it("replies with the connect instructions when api-rs refuses the turn", async () => {
    bot = createTestBot({ consolePublicUrl: CONSOLE_URL });
    const threadKey = `linear:${ISSUE_ID}:c:comment-refused`;
    codexApi.refuseExecutes(threadKey);
    await postWebhook(
      commentCreatedPayload({ id: "comment-refused", body: "@centaur fix it" }),
    );
    await waitFor(() =>
      linearApi.botComments.some(
        (c) =>
          c.parentId === "comment-refused" &&
          c.body.includes("I can't work on this yet"),
      ),
    );
    const reply = linearApi.botComments.find(
      (c) => c.parentId === "comment-refused",
    )!;
    expect(reply.body).toContain(`${CONSOLE_URL}/console/integrations`);
    expect(reply.body).not.toContain("I ran into an error");
    // A refusal is final: no retry storm against api-rs.
    expect(
      codexApi.executes.filter((e) => e.threadKey === threadKey),
    ).toHaveLength(1);
  });
});

function commentCreatedPayload(input: {
  body: string;
  id: string;
  parentId?: string;
  /** null omits the author; an object overrides the default person. */
  user?: { id: string; name: string } | null;
}) {
  return {
    action: "create",
    type: "Comment",
    createdAt: new Date().toISOString(),
    organizationId: ORG_ID,
    webhookTimestamp: Date.now(),
    webhookId: "wh-3",
    url: `https://linear.app/acme/comment/${input.id}`,
    data: {
      id: input.id,
      body: input.body,
      issueId: ISSUE_ID,
      parentId: input.parentId,
      createdAt: new Date().toISOString(),
      updatedAt: new Date().toISOString(),
      ...(input.user === null
        ? {}
        : {
            user: {
              id: input.user?.id ?? USER_ID,
              name: input.user?.name ?? "Ada Lovelace",
              email: "ada@example.com",
              url: "https://linear.app/acme/profiles/ada",
              avatarUrl: null,
            },
          }),
    },
  };
}

function agentSessionPromptedPayload(input: {
  body: string;
  rootCommentId: string;
  sessionId: string;
  /** Set to "stop" for the person pressing stop in the session. */
  signal?: string;
  sourceCommentId: string;
  /** Who typed the message; defaults to the person who opened the session. */
  user?: { id: string; name: string };
}) {
  return {
    action: "prompted",
    type: "AgentSessionEvent",
    createdAt: new Date().toISOString(),
    organizationId: ORG_ID,
    webhookTimestamp: Date.now(),
    webhookId: "wh-2",
    promptContext: "fresh prompt context (already forwarded)",
    agentSession: {
      id: input.sessionId,
      appUserId: BOT_USER_ID,
      issueId: ISSUE_ID,
      url: `https://linear.app/acme/agent-session/${input.sessionId}`,
      comment: { id: input.rootCommentId, body: "root" },
    },
    agentActivity: {
      id: `aa-${input.sourceCommentId}`,
      sourceCommentId: input.sourceCommentId,
      createdAt: new Date().toISOString(),
      content: { type: "prompt", body: input.body },
      ...(input.signal ? { signal: input.signal } : {}),
      user: {
        id: input.user?.id ?? USER_ID,
        name: input.user?.name ?? "Ada Lovelace",
        email: "ada@example.com",
        url: "https://linear.app/acme/profiles/ada",
        avatarUrl: null,
      },
    },
  };
}

function issueAssignmentPayload(input: {
  updatedAt: string;
  action?: "create" | "update";
  actor?: { id: string; name: string; type: string };
  assigneeId?: string | null;
  delegateId?: string | null;
  updatedFrom?: Record<string, unknown>;
}) {
  return {
    action: input.action ?? "update",
    type: "Issue",
    createdAt: new Date().toISOString(),
    organizationId: ORG_ID,
    webhookTimestamp: Date.now(),
    webhookId: "wh-issue",
    ...(input.actor ? { actor: input.actor } : {}),
    ...(input.updatedFrom ? { updatedFrom: input.updatedFrom } : {}),
    data: {
      id: ISSUE_ID,
      assigneeId:
        input.assigneeId === undefined ? BOT_USER_ID : input.assigneeId,
      ...(input.delegateId !== undefined
        ? { delegateId: input.delegateId }
        : {}),
      updatedAt: input.updatedAt,
    },
  };
}

async function postWebhook(payload: unknown): Promise<Response> {
  const body = JSON.stringify(payload);
  return bot.app.request("/api/webhooks/linear", {
    method: "POST",
    headers: {
      "content-type": "application/json",
      "linear-signature": createHmac("sha256", WEBHOOK_SECRET)
        .update(body)
        .digest("hex"),
    },
    body,
  });
}

function appendedTexts(): string[] {
  return codexApi.appends.flatMap((append) =>
    sessionMessageTexts(append.body.messages),
  );
}

// Text parts of every execute prompt on a thread — the issue context rides here
// (as a contextPreamble) ahead of the user's message.
function executeInputTexts(threadKey: string): string[] {
  return codexApi.executes
    .filter((e) => e.threadKey === threadKey)
    .flatMap((e) => e.body.input_lines)
    .flatMap(inputLineTexts);
}

function inputLineTexts(line: string): string[] {
  try {
    const parsed = JSON.parse(line) as {
      message?: { content?: Array<{ text?: unknown }> };
    };
    return (parsed.message?.content ?? []).flatMap((part) =>
      typeof part.text === "string" ? [part.text] : [],
    );
  } catch {
    return [];
  }
}

// Number of append requests on a thread whose messages contain `text` — used to
// assert a non-mention follow-up is appended (and appended exactly once).
function appendCount(threadKey: string, text: string): number {
  return codexApi.appends.filter(
    (a) =>
      a.threadKey === threadKey &&
      sessionMessageTexts(a.body.messages).some((t) => t.includes(text)),
  ).length;
}

function sessionMessageTexts(messages: LinearbotSessionMessage[]): string[] {
  return messages.flatMap((message) =>
    message.parts.flatMap((part) => {
      if (
        part &&
        typeof part === "object" &&
        !Array.isArray(part) &&
        part.type === "text" &&
        typeof part.text === "string"
      ) {
        return [part.text];
      }
      return [];
    }),
  );
}

async function waitFor(
  condition: () => boolean,
  timeoutMs = 5_000,
): Promise<void> {
  const startedAt = Date.now();
  while (!condition()) {
    if (Date.now() - startedAt > timeoutMs) {
      throw new Error("waitFor timed out");
    }
    await Bun.sleep(10);
  }
}

// ---------------------------------------------------------------------------
// Codex App Server sample stream (mirrors the discordbot harness)
// ---------------------------------------------------------------------------

function sampleCodexOutputLines(answer: string): string[] {
  return [
    ...sampleCodexNotifications(answer).map((notification) =>
      JSON.stringify(notification),
    ),
    JSON.stringify({
      type: "turn.completed",
      turn: { id: "turn-1", items: [] },
    }),
  ];
}

// The thinking phase only: turn start, the answer item, a reasoning delta, and a
// completed command — enough to settle the first chain-of-thought line, with no
// answer text or terminal event. Pair with answerOutputLines to finish the run.
function thinkingOnlyOutputLines(): string[] {
  return sampleCodexNotifications("")
    .slice(0, 5)
    .map((notification) => JSON.stringify(notification));
}

// The answer delta + terminal event that finalize a run begun with
// thinkingOnlyOutputLines.
function answerOutputLines(answer: string): string[] {
  return [
    JSON.stringify({
      method: "item/agentMessage/delta",
      params: {
        threadId: "thread-1",
        turnId: "turn-1",
        itemId: "answer-1",
        delta: answer,
      },
    }),
    JSON.stringify({
      type: "turn.completed",
      turn: { id: "turn-1", items: [] },
    }),
  ];
}

function sampleCodexNotifications(
  answer: string,
): Array<Record<string, unknown>> {
  return [
    {
      method: "turn/started",
      params: {
        threadId: "thread-1",
        turn: {
          id: "turn-1",
          items: [],
          itemsView: "full",
          status: "inProgress",
          error: null,
          startedAt: 1,
          completedAt: null,
          durationMs: null,
        },
      },
    },
    {
      method: "item/started",
      params: {
        threadId: "thread-1",
        turnId: "turn-1",
        startedAtMs: 2,
        item: {
          type: "agentMessage",
          id: "answer-1",
          text: "",
          phase: "final_answer",
          memoryCitation: null,
        },
      },
    },
    {
      method: "item/reasoning/summaryTextDelta",
      params: {
        threadId: "thread-1",
        turnId: "turn-1",
        itemId: "reasoning-1",
        summaryIndex: 0,
        delta: "Inspecting the event stream",
      },
    },
    {
      method: "item/started",
      params: {
        threadId: "thread-1",
        turnId: "turn-1",
        startedAtMs: 2,
        item: {
          type: "commandExecution",
          id: "cmd-1",
          command: "pnpm test",
          cwd: "/repo",
          processId: "proc-1",
          source: "agent",
          status: "inProgress",
          commandActions: [],
          aggregatedOutput: null,
          exitCode: null,
          durationMs: null,
        },
      },
    },
    {
      method: "item/completed",
      params: {
        threadId: "thread-1",
        turnId: "turn-1",
        completedAtMs: 3,
        item: {
          type: "commandExecution",
          id: "cmd-1",
          command: "pnpm test",
          cwd: "/repo",
          processId: "proc-1",
          source: "agent",
          status: "completed",
          commandActions: [],
          aggregatedOutput: "tests passed\n",
          exitCode: 0,
          durationMs: 50,
        },
      },
    },
    {
      method: "item/agentMessage/delta",
      params: {
        threadId: "thread-1",
        turnId: "turn-1",
        itemId: "answer-1",
        delta: answer,
      },
    },
  ];
}

// ---------------------------------------------------------------------------
// Fake Linear GraphQL API
// ---------------------------------------------------------------------------

type RecordedActivity = {
  agentSessionId: string;
  content:
    | { type: "thought"; body: string }
    | { type: "action"; action: string; parameter: string; result?: string }
    | { type: "response"; body: string }
    | { type: "error"; body: string };
  ephemeral?: boolean;
};

type FakeComment = {
  body: string;
  botActor?: { id: string; name: string };
  id: string;
  parentId?: string;
  userId?: string;
};

type RecordedBotComment = {
  id: string;
  issueId: string;
  body: string;
  parentId?: string;
};

type RecordedReaction = { id: string; commentId: string; emoji: string };

type FakeLinearApi = {
  activities: RecordedActivity[];
  addAgentSession(input: { id: string; rootCommentId?: string }): void;
  addUserComment(input: { body: string; parentId?: string }): string;
  botComments: RecordedBotComment[];
  close(): void;
  /** Fail the next comment write whose body contains `text`. */
  failNextCommentWrite(text: string): void;
  issueStateUpdates: Array<{ issueId: string; stateId: string }>;
  reactions: RecordedReaction[];
  removedReactionIds: string[];
  reset(): void;
  setIssueDelegate(userId: string | null): void;
  unhandledOperations: string[];
  url: string;
};

const WORKFLOW_STATES = [
  { id: "st-triage", name: "Triage", position: 0, type: "triage" },
  { id: "st-todo", name: "Todo", position: 1, type: "unstarted" },
  { id: "st-progress", name: "In Progress", position: 2, type: "started" },
  { id: "st-done", name: "Done", position: 3, type: "completed" },
];

function startFakeLinearApi(): FakeLinearApi {
  const activities: RecordedActivity[] = [];
  const botComments: RecordedBotComment[] = [];
  const reactions: RecordedReaction[] = [];
  const removedReactionIds: string[] = [];
  const comments = new Map<string, FakeComment>();
  const sessions = new Map<string, { id: string; rootCommentId?: string }>();
  const unhandledOperations: string[] = [];
  const issueStateUpdates: Array<{ issueId: string; stateId: string }> = [];
  let issueDelegateId: string | null = null;
  let issueStateId = "st-todo";
  const failingCommentWrites: string[] = [];
  let idCounter = 0;
  const nextId = (prefix: string) => `${prefix}-${++idCounter}`;

  const commentNode = (comment: FakeComment) => ({
    id: comment.id,
    body: comment.body,
    createdAt: "2026-06-10T00:00:00.000Z",
    updatedAt: "2026-06-10T00:00:00.000Z",
    issueId: ISSUE_ID,
    parentId: comment.parentId ?? null,
    url: `https://linear.app/acme/comment/${comment.id}`,
    reactionData: [],
    reactions: [],
    botActor: comment.botActor
      ? {
          id: comment.botActor.id,
          name: comment.botActor.name,
          userDisplayName: comment.botActor.name,
          avatarUrl: null,
        }
      : null,
    user: comment.userId ? { id: comment.userId } : null,
  });

  const userNode = (id: string) => ({
    id,
    name: "Ada Lovelace",
    displayName: "ada",
    email: "ada@example.com",
    avatarUrl: null,
    active: true,
    admin: false,
    app: false,
    createdAt: "2026-06-01T00:00:00.000Z",
    updatedAt: "2026-06-01T00:00:00.000Z",
  });

  const handle = (query: string, variables: Record<string, unknown>) => {
    if (query.includes("LinearbotIssueStatus")) {
      const currentState = WORKFLOW_STATES.find(
        (state) => state.id === issueStateId,
      );
      return {
        issue: {
          id: String(variables.issueId ?? ISSUE_ID),
          delegate: issueDelegateId ? { id: issueDelegateId } : null,
          state: currentState
            ? { id: currentState.id, type: currentState.type }
            : null,
          team: { states: { nodes: WORKFLOW_STATES } },
        },
      };
    }
    if (query.includes("LinearbotIssueContext")) {
      return {
        issue: {
          identifier: "ENG-1",
          title: "Something broke",
          description: "The deploy fails on boot.",
          url: "https://linear.app/acme/issue/ENG-1",
          state: { name: "Todo" },
          delegate: issueDelegateId ? { id: issueDelegateId } : null,
        },
      };
    }
    if (query.includes("LinearbotIssueStateUpdate")) {
      const issueId = String(variables.issueId ?? "");
      const stateId = String(variables.stateId ?? "");
      issueStateUpdates.push({ issueId, stateId });
      issueStateId = stateId;
      return { issueUpdate: { success: true } };
    }
    if (query.includes("LinearAdapterViewerOrganization")) {
      return {
        viewer: {
          id: BOT_USER_ID,
          displayName: "centaur",
          organization: { id: ORG_ID },
        },
      };
    }
    if (query.includes("LinearbotBotProfile")) {
      return {
        viewer: {
          id: BOT_USER_ID,
          url: `https://linear.app/acme/profiles/${BOT_PROFILE_HANDLE}`,
        },
      };
    }
    if (
      /mutation\s+(\w*[aA]gentActivityCreate|createAgentActivity)/.test(
        query,
      ) ||
      query.includes("agentActivityCreate(")
    ) {
      const input = variables.input as {
        agentSessionId: string;
        content: RecordedActivity["content"];
        ephemeral?: boolean;
      };
      activities.push({
        agentSessionId: input.agentSessionId,
        content: input.content,
        ...(input.ephemeral !== undefined
          ? { ephemeral: input.ephemeral }
          : {}),
      });
      const activityId = nextId("activity");
      const backingCommentId = nextId("bot-comment");
      comments.set(backingCommentId, {
        id: backingCommentId,
        body: "body" in input.content ? (input.content.body ?? "") : "",
        botActor: { id: BOT_USER_ID, name: "centaur" },
      });
      return {
        agentActivityCreate: {
          lastSyncId: idCounter,
          success: true,
          agentActivity: {
            id: activityId,
            createdAt: "2026-06-10T00:00:01.000Z",
            updatedAt: "2026-06-10T00:00:01.000Z",
            ephemeral: input.ephemeral ?? false,
            content: input.content,
            agentSession: { id: input.agentSessionId },
            sourceComment: { id: backingCommentId },
            user: { id: BOT_USER_ID },
          },
        },
      };
    }
    if (query.includes("agentSessionUpdate(")) {
      return { agentSessionUpdate: { success: true, lastSyncId: idCounter } };
    }
    if (query.includes("LinearbotCommentCreate")) {
      const id = nextId("bot-reply");
      const parentId = variables.parentId
        ? String(variables.parentId)
        : undefined;
      const body = String(variables.body ?? "");
      comments.set(id, {
        id,
        body,
        parentId,
        botActor: { id: BOT_USER_ID, name: "centaur" },
      });
      botComments.push({
        id,
        issueId: String(variables.issueId ?? ""),
        body,
        parentId,
      });
      return { commentCreate: { success: true, comment: { id } } };
    }
    if (query.includes("LinearbotCommentUpdate")) {
      const id = String(variables.id ?? "");
      const body = String(variables.body ?? "");
      const existing = comments.get(id);
      if (existing) existing.body = body;
      const record = botComments.find((comment) => comment.id === id);
      if (record) record.body = body;
      return { commentUpdate: { success: true } };
    }
    if (query.includes("LinearbotReactionCreate")) {
      const id = nextId("reaction");
      reactions.push({
        id,
        commentId: String(variables.commentId ?? ""),
        emoji: String(variables.emoji ?? ""),
      });
      return { reactionCreate: { reaction: { id } } };
    }
    if (query.includes("LinearbotReactionDelete")) {
      removedReactionIds.push(String(variables.id ?? ""));
      return { reactionDelete: { success: true } };
    }
    if (
      /query\s+agentActivity\b/i.test(query) ||
      query.includes("agentActivity(id:")
    ) {
      // The adapter re-fetches the created activity by id; the stored
      // backing comment id is the most recent one.
      const id = String(variables.id ?? "");
      const backingCommentId = Array.from(comments.keys())
        .filter((key) => key.startsWith("bot-comment"))
        .pop();
      return {
        agentActivity: {
          id,
          createdAt: "2026-06-10T00:00:01.000Z",
          updatedAt: "2026-06-10T00:00:01.000Z",
          ephemeral: false,
          content: { type: "response", body: "" },
          agentSession: {
            id: activities[activities.length - 1]?.agentSessionId ?? "",
          },
          sourceComment: backingCommentId ? { id: backingCommentId } : null,
          user: { id: BOT_USER_ID },
        },
      };
    }
    if (
      /query\s+agentSession\b/i.test(query) ||
      query.includes("agentSession(id:")
    ) {
      const id = String(variables.id ?? "");
      const session = sessions.get(id);
      if (!session) return { agentSession: null };
      return {
        agentSession: {
          id: session.id,
          issueId: ISSUE_ID,
          createdAt: "2026-06-10T00:00:00.000Z",
          updatedAt: "2026-06-10T00:00:00.000Z",
          externalLinks: [],
          externalUrls: null,
          context: null,
          status: "active",
          appUser: { id: BOT_USER_ID },
          comment: session.rootCommentId ? { id: session.rootCommentId } : null,
          creator: { id: USER_ID },
          issue: { id: ISSUE_ID },
        },
      };
    }
    if (/query\s+comments\b/i.test(query) || /\bcomments\(/.test(query)) {
      const filter = variables.filter as
        | { parent?: { id?: { eq?: string } } }
        | undefined;
      const parentId = filter?.parent?.id?.eq;
      const nodes = Array.from(comments.values())
        .filter((comment) => comment.parentId === parentId)
        .map(commentNode);
      return {
        comments: {
          nodes,
          pageInfo: { hasNextPage: false, endCursor: null },
        },
      };
    }
    if (/query\s+comment\b/i.test(query) || /\bcomment\(/.test(query)) {
      const id = String(
        variables.id ?? (variables as { commentId?: string }).commentId ?? "",
      );
      const comment = comments.get(id);
      return { comment: comment ? commentNode(comment) : null };
    }
    if (/query\s+user\b/i.test(query) || /\buser\(/.test(query)) {
      return { user: userNode(String(variables.id ?? USER_ID)) };
    }
    return undefined;
  };

  const server = Bun.serve({
    port: 0,
    fetch: async (request) => {
      const body = (await request.json()) as {
        query: string;
        variables?: Record<string, unknown>;
      };
      const writeBody = String(body.variables?.body ?? "");
      const failing = /LinearbotComment(Create|Update)/.test(body.query)
        ? failingCommentWrites.findIndex((text) => writeBody.includes(text))
        : -1;
      if (failing >= 0) {
        failingCommentWrites.splice(failing, 1);
        return Response.json(
          { errors: [{ message: "comment write failed" }] },
          { status: 500 },
        );
      }
      const data = handle(body.query, body.variables ?? {});
      if (data === undefined) {
        const operation =
          /(query|mutation)\s+(\w+)/.exec(body.query)?.[2] ??
          body.query.slice(0, 120);
        unhandledOperations.push(operation);
        return Response.json(
          { errors: [{ message: `unhandled operation: ${operation}` }] },
          { status: 400 },
        );
      }
      return Response.json({ data });
    },
  });

  return {
    activities,
    botComments,
    issueStateUpdates,
    reactions,
    removedReactionIds,
    unhandledOperations,
    url: `http://127.0.0.1:${server.port}/graphql`,
    setIssueDelegate(userId) {
      issueDelegateId = userId;
    },
    failNextCommentWrite(text) {
      failingCommentWrites.push(text);
    },
    addUserComment(input) {
      const id = nextId("comment");
      comments.set(id, {
        id,
        body: input.body,
        parentId: input.parentId,
        userId: USER_ID,
      });
      return id;
    },
    addAgentSession(input) {
      sessions.set(input.id, input);
    },
    close() {
      server.stop(true);
    },
    reset() {
      activities.length = 0;
      botComments.length = 0;
      reactions.length = 0;
      removedReactionIds.length = 0;
      comments.clear();
      sessions.clear();
      unhandledOperations.length = 0;
      issueStateUpdates.length = 0;
      issueDelegateId = null;
      issueStateId = "st-todo";
      failingCommentWrites.length = 0;
      idCounter = 0;
    },
  };
}

// ---------------------------------------------------------------------------
// Mock api-rs session API
// ---------------------------------------------------------------------------

type MockSessionRequest<T> = { body: T; threadKey: string };

type MockSessionApi = {
  appends: MockSessionRequest<LinearbotAppendMessagesRequest>[];
  close(): void;
  creates: MockSessionRequest<LinearbotCreateSessionRequest>[];
  emitOutputLines(
    threadKey: string,
    lines: string[],
    executionId?: string,
  ): void;
  emitSessionEvent(
    threadKey: string,
    event: string,
    data: unknown,
    executionId?: string,
  ): void;
  eventRequests: Array<{
    afterEventId: number;
    executionId?: string;
    threadKey: string;
  }>;
  executes: MockSessionRequest<LinearbotExecuteSessionRequest>[];
  /** Interrupt requests received, in order. */
  interrupts: Array<{ reason?: string; threadKey: string }>;
  /** Fail the next append to any thread with a retryable 503. */
  failNextAppend(): void;
  /** Report this steering status for appends to the thread (a running turn). */
  steerAppends(threadKey: string, status: string): void;
  /**
   * From now on allow this thread one unfinished execution at a time, like
   * api-rs: an execute for a new message while one is unfinished gets a 500
   * and is recorded in `rejectedExecutes`.
   */
  enforceSingleExecution(threadKey: string): void;
  /** Mark the thread's unfinished execution as finished. */
  completeExecution(threadKey: string): void;
  /** Executes refused because the thread already had an unfinished one. */
  rejectedExecutes: MockSessionRequest<LinearbotExecuteSessionRequest>[];
  /** Answer this thread's executes like api-rs refusing an unlinked requester. */
  refuseExecutes(threadKey: string): void;
  reset(): void;
  url: string;
};

function startMockCodexApi(): MockSessionApi {
  const appends: MockSessionRequest<LinearbotAppendMessagesRequest>[] = [];
  const creates: MockSessionRequest<LinearbotCreateSessionRequest>[] = [];
  const executes: MockSessionRequest<LinearbotExecuteSessionRequest>[] = [];
  const eventRequests: Array<{
    afterEventId: number;
    executionId?: string;
    threadKey: string;
  }> = [];
  const idempotentExecutions = new Map<string, string>();
  const refusedThreads = new Set<string>();
  const interrupts: Array<{ reason?: string; threadKey: string }> = [];
  const steeringStatuses = new Map<string, string>();
  const rejectedExecutes: MockSessionRequest<LinearbotExecuteSessionRequest>[] =
    [];
  const singleExecutionThreads = new Set<string>();
  const unfinishedExecutions = new Map<string, string>();
  let failNextAppend = false;
  type StreamHandle = {
    controller: ReadableStreamDefaultController<Uint8Array>;
    executionId?: string;
  };
  const streams = new Map<string, StreamHandle[]>();
  const pendingEvents = new Map<
    string,
    Array<{ data: string; event: string }>
  >();
  let eventId = 0;
  let executionCounter = 0;
  const encoder = new TextEncoder();

  const sseChunk = (event: string, data: string): Uint8Array => {
    eventId += 1;
    return encoder.encode(`id: ${eventId}\nevent: ${event}\ndata: ${data}\n\n`);
  };

  const emit = (
    threadKey: string,
    event: string,
    data: string,
    executionId?: string,
  ) => {
    const handles = (streams.get(threadKey) ?? []).filter(
      (handle) =>
        !executionId ||
        !handle.executionId ||
        handle.executionId === executionId,
    );
    if (handles.length === 0) {
      const queue = pendingEvents.get(threadKey) ?? [];
      queue.push({ data, event });
      pendingEvents.set(threadKey, queue);
      return;
    }
    for (const handle of handles) {
      try {
        handle.controller.enqueue(sseChunk(event, data));
      } catch {
        // Stream already closed.
      }
    }
  };

  const server = Bun.serve({
    port: 0,
    idleTimeout: 60,
    fetch: async (request) => {
      const url = new URL(request.url);
      const match = url.pathname.match(/^\/api\/session\/([^/]+)(?:\/(.+))?$/);
      if (!match) return Response.json({ error: "not found" }, { status: 404 });
      const threadKey = decodeURIComponent(match[1]!);
      const suffix = match[2];

      if (request.method === "POST" && !suffix) {
        const body = (await request.json()) as LinearbotCreateSessionRequest;
        creates.push({ body, threadKey });
        return Response.json({ ok: true });
      }
      if (request.method === "POST" && suffix === "messages") {
        const body = (await request.json()) as LinearbotAppendMessagesRequest;
        if (failNextAppend) {
          failNextAppend = false;
          return Response.json({ error: "unavailable" }, { status: 503 });
        }
        appends.push({ body, threadKey });
        const steering = steeringStatuses.get(threadKey);
        return Response.json({
          ok: true,
          ...(steering
            ? { steering: { execution_id: "exec-running", status: steering } }
            : {}),
        });
      }
      if (request.method === "POST" && suffix === "interrupt") {
        const body = (await request.json()) as { reason?: string };
        interrupts.push({ reason: body.reason, threadKey });
        // A thread with a steerable (running) turn has something to interrupt.
        const interrupted = steeringStatuses.get(threadKey) === "delivered";
        return Response.json({ interrupted, ok: true, thread_key: threadKey });
      }
      if (request.method === "POST" && suffix === "execute") {
        const body = (await request.json()) as LinearbotExecuteSessionRequest;
        executes.push({ body, threadKey });
        if (refusedThreads.has(threadKey)) {
          return Response.json(
            {
              code: "requester_not_linked",
              error: "no Console user has linked linear account user-1",
              ok: false,
              provider: "linear",
            },
            { status: 403 },
          );
        }
        const idempotencyKey = `${threadKey}:${body.idempotency_key ?? ""}`;
        let executionId = idempotentExecutions.get(idempotencyKey);
        if (singleExecutionThreads.has(threadKey)) {
          const unfinished = unfinishedExecutions.get(threadKey);
          if (unfinished && unfinished !== idempotencyKey) {
            rejectedExecutes.push({ body, threadKey });
            return Response.json(
              { error: "duplicate key value violates unique constraint" },
              { status: 500 },
            );
          }
          unfinishedExecutions.set(threadKey, idempotencyKey);
        }
        if (!executionId) {
          executionCounter += 1;
          executionId = `exec-${executionCounter}`;
          idempotentExecutions.set(idempotencyKey, executionId);
        }
        return Response.json({
          execution_id: executionId,
          ok: true,
          status: "running",
          thread_key: threadKey,
        });
      }
      if (request.method === "GET" && suffix === "events") {
        const executionId = url.searchParams.get("execution_id") ?? undefined;
        eventRequests.push({
          afterEventId: Number(url.searchParams.get("after_event_id") ?? 0),
          ...(executionId ? { executionId } : {}),
          threadKey,
        });
        const stream = new ReadableStream<Uint8Array>({
          start(controller) {
            const handle: StreamHandle = { controller, executionId };
            const handles = streams.get(threadKey) ?? [];
            handles.push(handle);
            streams.set(threadKey, handles);
            controller.enqueue(encoder.encode(": connected\n\n"));
            const queued = pendingEvents.get(threadKey) ?? [];
            pendingEvents.delete(threadKey);
            for (const item of queued) {
              controller.enqueue(sseChunk(item.event, item.data));
            }
          },
          cancel() {
            // Consumer cancelled; drop the handle on next emit.
          },
        });
        return new Response(stream, {
          headers: { "content-type": "text/event-stream" },
        });
      }
      return Response.json({ error: "unsupported" }, { status: 405 });
    },
  });

  return {
    appends,
    creates,
    eventRequests,
    executes,
    interrupts,
    failNextAppend() {
      failNextAppend = true;
    },
    steerAppends(threadKey, status) {
      steeringStatuses.set(threadKey, status);
    },
    enforceSingleExecution(threadKey) {
      singleExecutionThreads.add(threadKey);
    },
    completeExecution(threadKey) {
      unfinishedExecutions.delete(threadKey);
    },
    rejectedExecutes,
    url: `http://127.0.0.1:${server.port}`,
    emitOutputLines(threadKey, lines, executionId) {
      for (const line of lines) {
        emit(threadKey, "session.output.line", line, executionId);
      }
    },
    emitSessionEvent(threadKey, event, data, executionId) {
      emit(threadKey, event, JSON.stringify(data), executionId);
    },
    refuseExecutes(threadKey) {
      refusedThreads.add(threadKey);
    },
    close() {
      server.stop(true);
    },
    reset() {
      appends.length = 0;
      creates.length = 0;
      eventRequests.length = 0;
      executes.length = 0;
      idempotentExecutions.clear();
      interrupts.length = 0;
      failNextAppend = false;
      steeringStatuses.clear();
      rejectedExecutes.length = 0;
      singleExecutionThreads.clear();
      unfinishedExecutions.clear();
      refusedThreads.clear();
      pendingEvents.clear();
      for (const handles of streams.values()) {
        for (const handle of handles) {
          try {
            handle.controller.close();
          } catch {
            // already closed
          }
        }
      }
      streams.clear();
      eventId = 0;
      executionCounter = 0;
    },
  };
}
