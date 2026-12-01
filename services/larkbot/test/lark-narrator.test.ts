import { describe, expect, it } from "bun:test";
import type { Thread } from "chat";
import {
  LARK_REACTION_DONE,
  LARK_REACTION_FAILED,
  LARK_REACTION_WORKING,
  LarkNarrator,
} from "../src/lark-narrator";
import type { LarkbotApiMessage } from "../src/types";
import { noopLogger } from "../src/utils";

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
  // Validates start/finish reaction transitions (Typing -> DONE), blockquote formatting of activity summaries, and deduplication of repeated statuses.
  it("manages Typing -> DONE reactions and posts deduplicated blockquote progress", async () => {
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
    narrator.status("Checking repository tests"); // duplicate dropped
    narrator.status("short"); // below min length dropped
    await narrator.finish("done");

    expect(posts).toEqual(["> Checking repository tests"]);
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

  // Ensures in-stream error tasks downgrade a "done" outcome to CrossMark and retrying preserves Typing without throwing on reaction failures.
  it("downgrades done with error task to CrossMark and preserves Typing on retry", async () => {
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

    const failedNarrator = LarkNarrator.start(thread, makeMessage(), {
      logger: noopLogger,
      minPostGapMs: 0,
    });
    failedNarrator.update({
      id: "task-1",
      status: "error",
      title: "Tool failed",
      type: "task_update",
    });
    await failedNarrator.finish("done");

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
});
