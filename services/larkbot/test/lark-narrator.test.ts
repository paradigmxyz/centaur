import { describe, expect, it } from "bun:test";
import type { Thread } from "chat";
import {
  LARK_REACTION_DONE,
  LARK_REACTION_FAILED,
  LARK_REACTION_WORKING,
  LarkNarrator,
  observeLarkProgressSource,
} from "../src/lark-narrator";
import type {
  LarkbotApiMessage,
  LarkbotRendererSource,
  LarkChannelLike,
} from "../src/types";
import { noopLogger, toAsyncIterable } from "../src/utils";

function makeMessage(id = "om_trigger_1"): LarkbotApiMessage {
  return {
    attachments: [],
    author: {
      fullName: "Alice",
      isBot: false,
      isMe: false,
      userId: "ou_alice",
      userName: "Alice",
    },
    id,
    isMention: true,
    raw: {},
    text: "investigate this",
    threadId: "lark:oc_group_1:om_trigger_1",
    timestamp: "2026-12-01T00:00:00.000Z",
  };
}

describe("LarkNarrator", () => {
  // Validates start/finish reaction transitions (Typing -> DONE) and confirms no intermediate blockquote spam messages are posted when card transport is unavailable.
  it("manages Typing -> DONE reactions without posting blockquote spam when card transport is unavailable", async () => {
    const reactions: Array<{ action: string; messageId: string; emoji: string }> =
      [];
    const posts: string[] = [];
    const thread = {
      id: "lark:oc_group_1:om_trigger_1",
      adapter: {
        async addReaction(_tid: string, messageId: string, emoji: string) {
          reactions.push({ action: "add", messageId, emoji });
        },
        async removeReaction(_tid: string, messageId: string, emoji: string) {
          reactions.push({ action: "remove", messageId, emoji });
        },
        async postMessage(_tid: string, msg: { raw: string }) {
          posts.push(msg.raw);
          return { id: `om_post_${posts.length}`, threadId: _tid, raw: {} };
        },
      },
    } as unknown as Thread;

    const narrator = LarkNarrator.start(thread, makeMessage(), {
      logger: noopLogger,
      minPostGapMs: 0,
    });
    narrator.status("Checking repository tests");
    narrator.thinking("r1", "Inspecting failing assertions across modules");
    narrator.update({
      id: "cmd-1",
      status: "in_progress",
      title: "Command #1",
      type: "task_update",
    });
    await narrator.finish("done");

    expect(posts).toEqual([]);
    expect(reactions).toEqual([
      { action: "add", messageId: "om_trigger_1", emoji: LARK_REACTION_WORKING },
      { action: "add", messageId: "om_trigger_1", emoji: LARK_REACTION_DONE },
      {
        action: "remove",
        messageId: "om_trigger_1",
        emoji: LARK_REACTION_WORKING,
      },
    ]);
  });

  // Ensures intermediate tool step errors do not falsely fail a completed turn, while explicit "failed" settles to CrossMark, "stopped" settles cleanly, and "retrying" preserves Typing without throwing on reaction failures.
  it("keeps done green after transient step error, marks failed with CrossMark, and preserves Typing on retry", async () => {
    const reactions: Array<{ action: string; emoji: string }> = [];
    const thread = {
      id: "lark:oc_group_1:om_trigger_1",
      adapter: {
        async addReaction(_tid: string, _mid: string, emoji: string) {
          reactions.push({ action: "add", emoji });
        },
        async removeReaction(_tid: string, _mid: string, emoji: string) {
          reactions.push({ action: "remove", emoji });
          throw new Error("already removed");
        },
        async postMessage(_tid: string) {
          return { id: "om_1", threadId: _tid, raw: {} };
        },
      },
    } as unknown as Thread;

    const warnedNarrator = LarkNarrator.start(thread, makeMessage(), {
      logger: noopLogger,
      minPostGapMs: 0,
    });
    warnedNarrator.update({
      id: "task-1",
      status: "error",
      title: "grep exited 1",
      type: "task_update",
    });
    await warnedNarrator.finish("done");

    expect(reactions).toEqual([
      { action: "add", emoji: LARK_REACTION_WORKING },
      { action: "add", emoji: LARK_REACTION_DONE },
      { action: "remove", emoji: LARK_REACTION_WORKING },
    ]);

    reactions.length = 0;
    const failedNarrator = LarkNarrator.start(thread, makeMessage(), {
      logger: noopLogger,
      minPostGapMs: 0,
    });
    await failedNarrator.finish("failed");
    expect(reactions).toEqual([
      { action: "add", emoji: LARK_REACTION_WORKING },
      { action: "add", emoji: LARK_REACTION_FAILED },
      { action: "remove", emoji: LARK_REACTION_WORKING },
    ]);

    reactions.length = 0;
    const retryNarrator = LarkNarrator.start(thread, makeMessage(), {
      logger: noopLogger,
    });
    await retryNarrator.finish("retrying");
    expect(reactions).toEqual([{ action: "add", emoji: LARK_REACTION_WORKING }]);
  });

  // Validates CardKit 2.0 in-place progress card creation, monotonic sequence updates for plan/thinking/task steps, and green completion state.
  it("renders live thinking and tool steps into an in-place CardKit 2.0 progress card", async () => {
    const createdCards: Array<Record<string, unknown>> = [];
    const sentRefs: Array<{ to: string; cardId: string; opts?: unknown }> = [];
    const updatedCards: Array<{
      cardId: string;
      cardJson: Record<string, unknown>;
      sequence: number;
    }> = [];
    const channel: LarkChannelLike = {
      async createCard(cardJson) {
        createdCards.push(cardJson);
        return { cardId: "card_live_1" };
      },
      async send(to, input, opts) {
        sentRefs.push({
          to,
          cardId: "cardId" in input ? input.cardId : "",
          opts,
        });
        return { messageId: "om_card_msg_1" };
      },
      async updateCardById(cardId, cardJson, sequence) {
        updatedCards.push({ cardId, cardJson, sequence });
      },
    };
    const thread = {
      id: "lark:oc_group_1:om_trigger_1",
      adapter: {
        async addReaction() {},
        async removeReaction() {},
        async postMessage() {
          return { id: "om_post", threadId: "lark:oc_group_1:om_trigger_1", raw: {} };
        },
      },
    } as unknown as Thread;

    const narrator = LarkNarrator.start(thread, makeMessage(), {
      channel,
      initialHeartbeatMs: 0,
      logger: noopLogger,
      minPostGapMs: 0,
    });
    narrator.update({ type: "plan_update", title: "Triage crash loop" });
    narrator.thinking("r1", "Inspecting pod restarts and container logs");
    narrator.update({
      type: "task_update",
      id: "cmd-1",
      title: "Command #1",
      status: "in_progress",
      details: "```sh\nkubectl get pods -n prod\n```",
    });
    await new Promise((resolve) => setTimeout(resolve, 15));

    narrator.status("Checking previous container exit reason");
    narrator.update({
      type: "task_update",
      id: "cmd-1",
      title: "Command #1",
      status: "complete",
    });
    await narrator.finish("done");

    expect(createdCards).toHaveLength(1);
    expect(createdCards[0]?.schema).toBe("2.0");
    expect(createdCards[0]?.config).toEqual(
      expect.objectContaining({ update_multi: true }),
    );
    expect(sentRefs).toEqual([
      {
        to: "oc_group_1",
        cardId: "card_live_1",
        opts: { replyTo: "om_trigger_1" },
      },
    ]);
    expect(updatedCards.length).toBeGreaterThanOrEqual(1);
    expect(updatedCards.map((u) => u.sequence)).toEqual(
      updatedCards.map((_, i) => i + 1),
    );

    const finalCard = updatedCards[updatedCards.length - 1]!.cardJson as {
      header: { title: { content: string }; template: string };
      body: {
        elements: Array<{
          tag: string;
          expanded?: boolean;
          elements?: Array<{ content: string }>;
          content?: string;
        }>;
      };
    };
    expect(finalCard.header.template).toBe("green");
    expect(finalCard.header.title.content).toContain("Done · 1 step");
    const panel = finalCard.body.elements[0]!;
    expect(panel.tag).toBe("collapsible_panel");
    expect(panel.expanded).toBe(false);
    const body = panel.elements?.[0]?.content ?? "";
    expect(body).toContain("**Plan:** Triage crash loop");
    expect(body).toContain("Inspecting pod restarts and container logs");
    expect(body).toContain("✅ **Command #1** — `kubectl get pods -n prod`");
    // Live running card had Card JSON 2.0 Stop button with callback behaviors; completed card removes it.
    const initialElements = (
      createdCards[0] as {
        body: {
          elements: Array<{
            tag: string;
            value?: unknown;
            behaviors?: Array<{ type: string; value?: Record<string, unknown> }>;
          }>;
        };
      }
    ).body.elements;
    const stopButton = initialElements.find((e) => e.tag === "button");
    expect(stopButton).toBeDefined();
    expect(stopButton?.value).toBeUndefined();
    expect(stopButton?.behaviors).toEqual([
      {
        type: "callback",
        value: {
          action: "stop_execution",
          sessionThreadKey: "lark:oc_group_1:om_trigger_1",
          threadId: "lark:oc_group_1:om_trigger_1",
        },
      },
    ]);
    expect(finalCard.body.elements.some((e) => e.tag === "button")).toBe(false);
  });

  // Validates markAnswerStarted header transition, CJK short blurb support, stopped card state, and Card JSON 2.0 notation markdown footer (without deprecated note tags).
  it("switches header to Writing answer, accepts short CJK blurbs, and renders stopped state with Card 2.0 footer", async () => {
    const created: Array<Record<string, unknown>> = [];
    const updated: Array<{ cardJson: Record<string, unknown> }> = [];
    const channel: LarkChannelLike = {
      async createCard(cardJson) {
        created.push(cardJson);
        return { cardId: "card_zh_1" };
      },
      async send() {
        return { messageId: "om_zh_1" };
      },
      async updateCardById(_id, cardJson) {
        updated.push({ cardJson });
      },
    };
    const thread = {
      id: "lark:oc_group_1:om_zh_trigger",
      adapter: {
        async addReaction() {},
        async removeReaction() {},
        async postMessage() {
          return { id: "om_p", threadId: "lark:oc_group_1:om_zh_trigger", raw: {} };
        },
      },
    } as unknown as Thread;

    const narrator = LarkNarrator.start(thread, makeMessage("om_zh_trigger"), {
      channel,
      elapsedRefreshMs: 0,
      footerNote: "claudecode · claude-opus-5-5",
      initialHeartbeatMs: 0,
      logger: noopLogger,
      minPostGapMs: 0,
      useProgressCard: true,
    });
    // Short 6-char Chinese status passes CJK blurb threshold.
    narrator.status("正在查询日志");
    await new Promise((r) => setTimeout(r, 10));
    expect(created).toHaveLength(1);
    narrator.markAnswerStarted();
    await new Promise((r) => setTimeout(r, 10));
    const writingCard = updated[updated.length - 1]!.cardJson as {
      header: { title: { content: string } };
      body: {
        elements: Array<{
          tag: string;
          content?: string;
          text_size?: string;
        }>;
      };
    };
    expect(writingCard.header.title.content).toContain("Writing answer...");
    expect(writingCard.body.elements.some((e) => e.tag === "note")).toBe(false);
    expect(
      writingCard.body.elements.some(
        (e) =>
          e.tag === "markdown" &&
          e.text_size === "notation" &&
          e.content === "<font color='grey'>claudecode · claude-opus-5-5</font>",
      ),
    ).toBe(true);

    await narrator.finish("stopped");
    const stoppedCard = updated[updated.length - 1]!.cardJson as {
      header: { title: { content: string }; template: string };
    };
    expect(stoppedCard.header.template).toBe("orange");
    expect(stoppedCard.header.title.content).toContain("Stopped");
  });

  // Verifies waiting heartbeat cancellation, CardKit createCard fallback to a single in-place patched card, and zero text-message spam when all card APIs fail.
  it("handles heartbeat cancellation, falls back from CardKit to single-card patch, and never spams text messages", async () => {
    const created: Array<Record<string, unknown>> = [];
    const updated: Array<Record<string, unknown>> = [];
    const posts: string[] = [];
    const thread = {
      id: "lark:oc_group_1:om_trigger_1",
      adapter: {
        async addReaction() {},
        async removeReaction() {},
        async postMessage(_tid: string, msg: { raw: string }) {
          posts.push(msg.raw);
          return { id: `om_post_${posts.length}`, threadId: _tid, raw: {} };
        },
      },
    } as unknown as Thread;

    const okChannel: LarkChannelLike = {
      async createCard(cardJson) {
        created.push(cardJson);
        return { cardId: `card_${created.length}` };
      },
      async send() {
        return { messageId: "om_card" };
      },
      async updateCardById(_cardId, cardJson) {
        updated.push(cardJson);
      },
    };

    // Case 1: fast answer cancels heartbeat before any card is created.
    const fast = LarkNarrator.start(thread, makeMessage(), {
      channel: okChannel,
      initialHeartbeatMs: 30,
      logger: noopLogger,
    });
    fast.markAnswerStarted();
    await new Promise((resolve) => setTimeout(resolve, 45));
    await fast.finish("done");
    expect(created).toHaveLength(0);

    // Case 2: silent wait triggers heartbeat card, which settles cleanly on finish.
    const slow = LarkNarrator.start(thread, makeMessage(), {
      channel: okChannel,
      initialHeartbeatMs: 15,
      logger: noopLogger,
      minPostGapMs: 0,
    });
    await new Promise((resolve) => setTimeout(resolve, 35));
    await slow.finish("done");
    expect(created).toHaveLength(1);
    expect(updated).toHaveLength(1);
    expect(
      (updated[0] as { body: { elements: Array<{ content: string }> } }).body
        .elements[0]!.content,
    ).toBe("_Completed._");

    // Case 3: CardKit createCard failure degrades to a single in-place patched card (im.v1.message.patch) with zero extra posts.
    const sentPatchCards: Array<{ to: string; card: Record<string, unknown>; opts?: unknown }> = [];
    const patchedCards: Array<{ messageId: string; card: Record<string, unknown> }> = [];
    let cardkitFallbacks = 0;
    const patchFallbackChannel: LarkChannelLike = {
      async createCard() {
        throw new Error("cardkit scope missing");
      },
      async send(to, input, opts) {
        if ("card" in input) {
          sentPatchCards.push({ to, card: input.card, opts });
        }
        return { messageId: "om_patch_card_1" };
      },
      async updateCard(messageId, cardJson) {
        patchedCards.push({ messageId, card: cardJson });
      },
      async updateCardById() {},
    };
    const degradedToPatch = LarkNarrator.start(thread, makeMessage(), {
      channel: patchFallbackChannel,
      elapsedRefreshMs: 0,
      initialHeartbeatMs: 0,
      logger: noopLogger,
      minPostGapMs: 0,
      onCardkitFallback: () => {
        cardkitFallbacks += 1;
      },
    });
    degradedToPatch.status("Inspecting metrics across cluster nodes");
    await new Promise((resolve) => setTimeout(resolve, 10));
    degradedToPatch.thinking("r1", "Comparing WS-MM pod tail latencies");
    await new Promise((resolve) => setTimeout(resolve, 10));
    await degradedToPatch.finish("done");
    expect(cardkitFallbacks).toBe(1);
    expect(sentPatchCards).toHaveLength(1);
    expect(sentPatchCards[0]?.to).toBe("oc_group_1");
    expect(sentPatchCards[0]?.opts).toEqual({ replyTo: "om_trigger_1" });
    expect(patchedCards.length).toBeGreaterThanOrEqual(1);
    expect(patchedCards.every((p) => p.messageId === "om_patch_card_1")).toBe(true);
    const finalPatched = patchedCards[patchedCards.length - 1]!.card as {
      header: { template: string };
    };
    expect(finalPatched.header.template).toBe("green");
    expect(posts).toEqual([]);

    // Case 4: When CardKit and patch card both fail, narrator stays reaction-only without spamming text messages.
    const brokenChannel: LarkChannelLike = {
      async createCard() {
        throw new Error("cardkit scope missing");
      },
      async send() {
        throw new Error("send card failed");
      },
      async updateCard() {},
      async updateCardById() {},
    };
    const fullyDegraded = LarkNarrator.start(thread, makeMessage(), {
      channel: brokenChannel,
      initialHeartbeatMs: 0,
      logger: noopLogger,
      minPostGapMs: 0,
    });
    fullyDegraded.status("Inspecting metrics across cluster nodes");
    fullyDegraded.thinking("r2", "Checking pod restarts across prod");
    await fullyDegraded.finish("done");
    expect(posts).toEqual([]);
  });

  // Verifies observeLarkProgressSource taps progress updates, reasoning summaries, and commentary messages while ignoring final_answer and synthetic heartbeats and yielding all events untouched.
  it("taps SSE progress updates, reasoning deltas, and commentary via observeLarkProgressSource", async () => {
    const statuses: string[] = [];
    const thoughts: Array<{ id: string; text: string; mode: string }> = [];
    const inputEvents: LarkbotRendererSource[] = [
      {
        event: "session.progress_update",
        eventKind: "session.progress_update",
        data: { elapsed_secs: 30, text: "Found 3 restarts on api-0; checking logs" },
      },
      {
        event: "session.output.line",
        eventKind: "session.output.line",
        data: JSON.stringify({
          method: "item/reasoning/summaryTextDelta",
          params: { itemId: "r-1", delta: "Checking pod events" },
        }),
      },
      {
        event: "session.output.line",
        eventKind: "session.output.line",
        data: JSON.stringify({
          method: "item/reasoning/textDelta",
          params: { itemId: "r-1", delta: "raw text ignored once summary seen" },
        }),
      },
      {
        event: "session.output.line",
        eventKind: "session.output.line",
        data: JSON.stringify({
          method: "item/started",
          params: {
            item: { id: "c-1", type: "agentMessage", phase: "commentary" },
          },
        }),
      },
      {
        event: "session.output.line",
        eventKind: "session.output.line",
        data: JSON.stringify({
          method: "item/agentMessage/delta",
          params: { itemId: "c-1", delta: "Pulling previous container logs next." },
        }),
      },
      {
        event: "session.output.line",
        eventKind: "session.output.line",
        data: JSON.stringify({
          method: "item/started",
          params: {
            item: { id: "a-1", type: "agentMessage", phase: "final_answer" },
          },
        }),
      },
      {
        event: "session.output.line",
        eventKind: "session.output.line",
        data: JSON.stringify({
          method: "item/agentMessage/delta",
          params: { itemId: "a-1", delta: "Final answer should not narrate." },
        }),
      },
    ];

    const forwarded: LarkbotRendererSource[] = [];
    for await (const ev of observeLarkProgressSource(
      toAsyncIterable(inputEvents),
      {
        status: (text) => statuses.push(text),
        thinking: (id, text, mode = "delta") =>
          thoughts.push({ id, text, mode }),
      },
    )) {
      forwarded.push(ev);
    }

    expect(forwarded).toEqual(inputEvents);
    expect(statuses).toEqual(["Found 3 restarts on api-0; checking logs"]);
    expect(thoughts).toEqual([
      { id: "reasoning:r-1", text: "Checking pod events", mode: "delta" },
      {
        id: "commentary:c-1",
        text: "Pulling previous container logs next.",
        mode: "delta",
      },
    ]);
  });
});
