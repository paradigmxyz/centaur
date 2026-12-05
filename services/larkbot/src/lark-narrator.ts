import type { ChatSDKStreamChunk } from "@centaur/rendering";
import type { Logger, Thread } from "chat";
import type { LarkbotApiMessage } from "./types";
import { errorMessage, nowMs, sliceSurrogateSafe } from "./utils";

export type LarkNarratorChunk = Exclude<
  ChatSDKStreamChunk,
  { type: "markdown_text" }
>;

/** Terminal state the run's reaction settles into. */
export type LarkNarratorOutcome = "done" | "failed" | "retrying";

// Valid Lark/Feishu `emoji_type` identifiers supported by `@larksuite/vercel-chat-adapter`.
export const LARK_REACTION_WORKING = "Typing";
export const LARK_REACTION_DONE = "DONE";
export const LARK_REACTION_FAILED = "CrossMark";
export const LARK_REACTION_RATE_LIMITED = "OneSecond";
export const LARK_REACTION_CONTENTLESS = "WHAT";

const NARRATOR_MESSAGE_MAX_CHARS = 3_500;
const NARRATOR_BLURB_MAX_CHARS = 600;
const NARRATOR_MIN_POST_GAP_MS = 1_500;
const NARRATOR_MAX_POSTS = 12;
const NARRATOR_MIN_BLURB_CHARS = 12;

export type LarkNarratorOptions = {
  logger: Logger;
  maxPosts?: number;
  minPostGapMs?: number;
};

/**
 * Append-only progress narrator for Lark threads:
 * - Immediately adds a `Typing` reaction on the triggering message.
 * - Posts server-side activity summaries and reasoning blurbs as blockquote
 *   progress messages (throttled and capped to respect Lark rate limits).
 * - Settles the reaction to `DONE` or `CrossMark` on completion while clearing
 *   `Typing`, or keeps `Typing` on retry.
 */
export class LarkNarrator {
  private readonly thread: Thread;
  private readonly logger: Logger;
  private readonly minPostGapMs: number;
  private readonly maxPosts: number;
  private readonly reactionMessageId: string;
  private pendingParts = new Map<string, string>();
  private queuedBlurbs: string[] = [];
  private lastStatus = "";
  private postedCount = 0;
  private droppedBlurbs = 0;
  private lastPostAtMs = 0;
  private sawError = false;
  private timer: ReturnType<typeof setTimeout> | null = null;
  private chain: Promise<void> = Promise.resolve();
  private finished = false;

  private constructor(
    thread: Thread,
    message: LarkbotApiMessage,
    options: LarkNarratorOptions,
  ) {
    this.thread = thread;
    this.logger = options.logger;
    this.minPostGapMs = options.minPostGapMs ?? NARRATOR_MIN_POST_GAP_MS;
    this.maxPosts = options.maxPosts ?? NARRATOR_MAX_POSTS;
    this.reactionMessageId = message.id;
  }

  /** Adds the working reaction (best-effort) and returns the narrator. */
  static start(
    thread: Thread,
    message: LarkbotApiMessage,
    options: LarkNarratorOptions,
  ): LarkNarrator {
    const narrator = new LarkNarrator(thread, message, options);
    narrator.enqueueReaction("add", LARK_REACTION_WORKING);
    return narrator;
  }

  /** Post server-side activity summaries (`renderer.status`), dropping empties and repeats. */
  status(text: string): void {
    if (this.finished) return;
    const trimmed = text.trim();
    if (!trimmed || trimmed === this.lastStatus) return;
    this.lastStatus = trimmed;
    if (trimmed.length < NARRATOR_MIN_BLURB_CHARS) return;
    this.queuedBlurbs.push(truncateBlurb(trimmed));
    this.schedulePost();
  }

  update(chunk: LarkNarratorChunk): void {
    if (this.finished) return;
    if (chunk.type !== "task_update") return;
    if (chunk.status === "error") this.sawError = true;
    if (chunk.title === "Thinking") {
      if (chunk.details) this.pendingParts.set(chunk.id, chunk.details);
      if (
        chunk.status === "complete" ||
        this.pendingText().length >= NARRATOR_BLURB_MAX_CHARS
      ) {
        this.flushPending();
      }
      return;
    }
    this.flushPending();
  }

  /** Flushes remaining blurbs and settles the triggering message's reaction. Never throws. */
  async finish(outcome: LarkNarratorOutcome): Promise<void> {
    if (this.finished) return;
    this.finished = true;
    if (this.timer) {
      clearTimeout(this.timer);
      this.timer = null;
    }
    this.flushPendingText();
    this.enqueueBlurbPost();
    const failed =
      outcome === "failed" || (outcome === "done" && this.sawError);
    if (outcome !== "retrying") {
      this.enqueueReaction(
        "add",
        failed ? LARK_REACTION_FAILED : LARK_REACTION_DONE,
      );
      this.enqueueReaction("remove", LARK_REACTION_WORKING);
    }
    await this.chain;
    if (this.droppedBlurbs) {
      this.logger.debug("larkbot_narrator_blurbs_dropped", {
        dropped: this.droppedBlurbs,
      });
    }
  }

  private pendingText(): string {
    return Array.from(this.pendingParts.values()).join("").trim();
  }

  private flushPending(): void {
    this.flushPendingText();
    this.schedulePost();
  }

  private flushPendingText(): void {
    const text = this.pendingText();
    this.pendingParts = new Map();
    if (text.length < NARRATOR_MIN_BLURB_CHARS) return;
    this.queuedBlurbs.push(truncateBlurb(text));
  }

  private schedulePost(): void {
    if (this.timer || !this.queuedBlurbs.length) return;
    const delayMs = Math.max(
      0,
      this.minPostGapMs - (nowMs() - this.lastPostAtMs),
    );
    this.timer = setTimeout(() => {
      this.timer = null;
      this.enqueueBlurbPost();
    }, delayMs);
  }

  private enqueueBlurbPost(): void {
    if (!this.queuedBlurbs.length) return;
    if (this.postedCount >= this.maxPosts) {
      this.droppedBlurbs += this.queuedBlurbs.length;
      this.queuedBlurbs = [];
      return;
    }
    const blurbs = this.queuedBlurbs;
    this.queuedBlurbs = [];
    this.postedCount += 1;
    this.lastPostAtMs = nowMs();
    const content = clipMessage(
      blurbs.map((blurb) => quoteProgress(blurb)).join("\n\n"),
    );
    this.chain = this.chain.then(async () => {
      try {
        await this.thread.adapter.postMessage(this.thread.id, {
          raw: content,
        });
      } catch (error) {
        this.logger.warn("larkbot_narrator_post_failed", {
          error: errorMessage(error),
        });
      }
    });
  }

  private enqueueReaction(action: "add" | "remove", emoji: string): void {
    this.chain = this.chain.then(() =>
      reactToLarkMessage(
        this.thread,
        { action, emoji, messageId: this.reactionMessageId },
        this.logger,
      ),
    );
  }
}

/** Best-effort reaction helper through the Lark adapter; never throws. */
export async function reactToLarkMessage(
  thread: Pick<Thread, "adapter" | "id">,
  input: {
    action?: "add" | "remove";
    emoji: string;
    messageId: string;
  },
  logger: Logger,
): Promise<void> {
  const action = input.action ?? "add";
  try {
    if (action === "remove") {
      await thread.adapter.removeReaction(
        thread.id,
        input.messageId,
        input.emoji,
      );
    } else {
      await thread.adapter.addReaction(thread.id, input.messageId, input.emoji);
    }
  } catch (error) {
    logger.warn("larkbot_reaction_failed", {
      action,
      emoji: input.emoji,
      error: errorMessage(error),
      message_id: input.messageId,
    });
  }
}

function quoteProgress(text: string): string {
  return text
    .split("\n")
    .map((line) => (line.trim() ? `> ${line.trim()}` : ""))
    .join("\n")
    .replace(/\n{3,}/g, "\n\n");
}

function truncateBlurb(text: string): string {
  if (text.length <= NARRATOR_BLURB_MAX_CHARS) return text;
  return `${sliceSurrogateSafe(text, NARRATOR_BLURB_MAX_CHARS - 1).trimEnd()}…`;
}

function clipMessage(content: string): string {
  if (content.length <= NARRATOR_MESSAGE_MAX_CHARS) return content;
  return sliceSurrogateSafe(content, NARRATOR_MESSAGE_MAX_CHARS);
}
