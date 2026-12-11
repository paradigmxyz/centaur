import type { ChatSDKStreamChunk } from "@centaur/rendering";
import type { Logger, Thread } from "chat";
import { parseLarkThreadKey } from "./lark-allowlist";
import type {
  LarkbotApiMessage,
  LarkbotRendererSource,
  LarkChannelLike,
} from "./types";
import {
  errorMessage,
  isJsonObject,
  nowMs,
  sliceSurrogateSafe,
  stringValue,
} from "./utils";

export type LarkNarratorChunk = Exclude<
  ChatSDKStreamChunk,
  { type: "markdown_text" }
>;

/** Terminal state the run's reaction settles into. */
export type LarkNarratorOutcome = "done" | "failed" | "retrying" | "stopped";

// Valid Lark/Feishu `emoji_type` identifiers supported by `@larksuite/vercel-chat-adapter`.
export const LARK_REACTION_WORKING = "Typing";
export const LARK_REACTION_DONE = "DONE";
export const LARK_REACTION_FAILED = "CrossMark";
export const LARK_REACTION_RATE_LIMITED = "OneSecond";
export const LARK_REACTION_CONTENTLESS = "WHAT";
export const LARK_REACTION_STEERED = "OK";
export const LARK_REACTION_STOPPED = "OK";

const NARRATOR_MESSAGE_MAX_CHARS = 3_500;
const NARRATOR_BLURB_MAX_CHARS = 600;
const NARRATOR_TASK_DETAIL_MAX_CHARS = 120;
const NARRATOR_HEADER_MAX_CHARS = 64;
const NARRATOR_SUMMARY_MAX_CHARS = 50;
const NARRATOR_MIN_POST_GAP_MS = 1_500;
const NARRATOR_MIN_CARD_UPDATE_GAP_MS = 1_200;
const NARRATOR_DEFAULT_HEARTBEAT_MS = 4_000;
const NARRATOR_DEFAULT_ELAPSED_REFRESH_MS = 5_000;
const NARRATOR_MAX_POSTS = 12;
const NARRATOR_MAX_CARD_UPDATES = 120;
const NARRATOR_MAX_VISIBLE_TASKS = 8;
const NARRATOR_MIN_BLURB_CHARS_ASCII = 12;
const NARRATOR_MIN_BLURB_CHARS_CJK = 4;
const CJK_PATTERN = /[\u3400-\u9fff]/;

type ProgressTaskStatus = "pending" | "in_progress" | "complete" | "error";

type ProgressTask = {
  id: string;
  title: string;
  status: ProgressTaskStatus;
  detail?: string;
};

type ProgressCardState = "running" | "done" | "failed" | "retrying" | "stopped";

export type LarkNarratorOptions = {
  channel?: LarkChannelLike | null;
  /** Interval in ms to refresh elapsed time on an active progress card; 0 disables. */
  elapsedRefreshMs?: number;
  /** Optional compact metadata footer rendered on the progress card (e.g. harness / model). */
  footerNote?: string;
  /** Delay before posting an initial waiting card if no progress arrives yet; 0 disables. */
  initialHeartbeatMs?: number;
  logger: Logger;
  maxPosts?: number;
  minPostGapMs?: number;
  /** Optional callback invoked when CardKit progress card creation degrades to postMessage. */
  onCardkitFallback?: () => void;
  /** Reply inside a Lark topic thread when sending the progress card. */
  replyInThread?: boolean;
  /** Centaur session thread key carried in the card's Stop button payload. */
  sessionThreadKey?: string;
  /** Show interactive Stop button on the live progress card. Defaults to true. */
  showStopButton?: boolean;
  /** Enable in-place CardKit 2.0 progress card updates when channel supports CardKit. */
  useProgressCard?: boolean;
};

/**
 * Live progress & thinking narrator for Lark threads:
 * - Immediately adds a `Typing` reaction on the triggering message.
 * - When CardKit 2.0 is available on the channel (`createCard` / `send` /
 *   `updateCardById`), renders a single in-place updating progress card showing
 *   server activity summaries, reasoning/commentary excerpts, plan title, and
 *   live tool/command steps — avoiding group chat spam.
 * - Falls back cleanly to throttled blockquote `postMessage` updates when
 *   CardKit is disabled or unavailable.
 * - Settles the reaction to `DONE` or `CrossMark` on completion while clearing
 *   `Typing`, or keeps `Typing` on retry.
 */
export class LarkNarrator {
  private readonly thread: Thread;
  private readonly logger: Logger;
  private readonly channel: LarkChannelLike | null;
  private readonly minPostGapMs: number;
  private readonly maxPosts: number;
  private readonly reactionMessageId: string;
  private readonly startedAtMs: number;
  private readonly elapsedRefreshMs: number;
  private readonly footerNote?: string;
  private readonly onCardkitFallback?: () => void;
  private readonly replyInThread: boolean;
  private readonly sessionThreadKey: string;
  private readonly showStopButton: boolean;
  private cardMode: boolean;

  private pendingParts = new Map<string, string>();
  private thinkingById = new Map<string, string>();
  private latestThinkingId: string | null = null;
  private tasksById = new Map<string, ProgressTask>();
  private postedFallbackTaskIds = new Set<string>();
  private planTitle = "";
  private latestStatus = "";
  private queuedBlurbs: string[] = [];
  private lastStatus = "";
  private postedCount = 0;
  private droppedBlurbs = 0;
  private lastFlushAtMs = 0;
  private answerStarted = false;

  private cardId: string | null = null;
  private cardSequence = 0;
  private cardUpdateCount = 0;
  private lastCardSignature = "";
  private cardDirty = false;
  private heartbeatTriggered = false;

  private timer: ReturnType<typeof setTimeout> | null = null;
  private heartbeatTimer: ReturnType<typeof setTimeout> | null = null;
  private elapsedTimer: ReturnType<typeof setInterval> | null = null;
  private chain: Promise<void> = Promise.resolve();
  private finished = false;

  private constructor(
    thread: Thread,
    message: LarkbotApiMessage,
    options: LarkNarratorOptions,
  ) {
    this.thread = thread;
    this.logger = options.logger;
    this.channel = options.channel ?? null;
    this.cardMode =
      options.useProgressCard !== false && canUseProgressCard(this.channel);
    this.minPostGapMs =
      options.minPostGapMs ??
      (this.cardMode ? NARRATOR_MIN_CARD_UPDATE_GAP_MS : NARRATOR_MIN_POST_GAP_MS);
    this.maxPosts = options.maxPosts ?? NARRATOR_MAX_POSTS;
    this.reactionMessageId = message.id;
    this.startedAtMs = nowMs();
    this.elapsedRefreshMs =
      options.elapsedRefreshMs ??
      (this.cardMode ? NARRATOR_DEFAULT_ELAPSED_REFRESH_MS : 0);
    this.footerNote = options.footerNote;
    this.onCardkitFallback = options.onCardkitFallback;
    this.replyInThread = options.replyInThread === true;
    this.sessionThreadKey = options.sessionThreadKey ?? thread.id;
    this.showStopButton = options.showStopButton !== false;

    const heartbeatMs =
      options.initialHeartbeatMs ??
      (this.cardMode ? NARRATOR_DEFAULT_HEARTBEAT_MS : 0);
    if (this.cardMode && heartbeatMs > 0) {
      this.heartbeatTimer = setTimeout(() => {
        this.heartbeatTimer = null;
        if (this.finished || this.answerStarted || this.cardId) return;
        this.heartbeatTriggered = true;
        this.cardDirty = true;
        this.flushNow();
      }, heartbeatMs);
      this.heartbeatTimer.unref?.();
    }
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

  /** Cancel the waiting heartbeat and flip an active progress card header to "Writing answer...". */
  markAnswerStarted(): void {
    if (this.answerStarted) return;
    this.answerStarted = true;
    this.clearHeartbeat();
    if (this.cardMode && this.cardId && !this.finished) {
      this.cardDirty = true;
      this.scheduleFlush();
    }
  }

  /** Record server-side activity summaries (`renderer.status`) or `session.progress_update`. */
  status(text: string): void {
    if (this.finished) return;
    const trimmed = text.trim();
    if (!trimmed || trimmed === this.lastStatus) return;
    this.lastStatus = trimmed;
    if (!meetsMinBlurbLength(trimmed)) return;
    this.latestStatus = truncateBlurb(trimmed);
    this.clearHeartbeat();
    if (this.cardMode) {
      this.cardDirty = true;
      this.scheduleFlush();
      return;
    }
    this.queuedBlurbs.push(this.latestStatus);
    this.scheduleFlush();
  }

  /** Record streamed reasoning summary or commentary text from Codex `session.output.line`. */
  thinking(
    itemId: string,
    text: string,
    mode: "delta" | "replace" = "delta",
  ): void {
    if (this.finished || !text) return;
    const prev = this.thinkingById.get(itemId) ?? "";
    const next = mode === "replace" ? text : prev + text;
    if (!next.trim() || next === prev) return;
    // Keep only the most recent window in memory so very long reasoning streams stay bounded.
    const bounded =
      next.length > NARRATOR_BLURB_MAX_CHARS * 4
        ? next.slice(-NARRATOR_BLURB_MAX_CHARS * 4)
        : next;
    this.thinkingById.set(itemId, bounded);
    this.latestThinkingId = itemId;
    this.clearHeartbeat();

    if (this.cardMode) {
      if (meetsMinBlurbLength(bounded.trim())) {
        this.cardDirty = true;
        this.scheduleFlush();
      }
      return;
    }

    this.pendingParts.set(itemId, bounded);
    if (
      mode === "replace" ||
      this.pendingText().length >= NARRATOR_BLURB_MAX_CHARS
    ) {
      this.flushPending();
    }
  }

  /** Record non-answer Chat SDK stream chunks (`task_update`, `plan_update`). */
  update(chunk: LarkNarratorChunk): void {
    if (this.finished) return;
    if (chunk.type === "plan_update") {
      const title = chunk.title.trim();
      if (!title || title === this.planTitle) return;
      this.planTitle = title;
      this.clearHeartbeat();
      if (this.cardMode) {
        this.cardDirty = true;
        this.scheduleFlush();
      }
      return;
    }
    if (chunk.type !== "task_update") return;
    if (chunk.title === "Thinking") {
      if (chunk.details) {
        this.thinking(
          chunk.id,
          chunk.details,
          chunk.status === "complete" ? "replace" : "delta",
        );
      }
      if (!this.cardMode && chunk.status === "complete") {
        this.flushPending();
      }
      return;
    }

    const detail = extractTaskDetailPreview(chunk.details);
    const prev = this.tasksById.get(chunk.id);
    const next: ProgressTask = {
      id: chunk.id,
      title: chunk.title.trim() || prev?.title || "Step",
      status: chunk.status,
      detail: detail ?? prev?.detail,
    };
    const changed =
      !prev ||
      prev.status !== next.status ||
      prev.title !== next.title ||
      prev.detail !== next.detail;
    this.tasksById.set(chunk.id, next);
    this.clearHeartbeat();

    if (this.cardMode) {
      if (changed) {
        this.cardDirty = true;
        this.scheduleFlush();
      }
      return;
    }

    this.flushPending();
    if (
      changed &&
      (next.status === "in_progress" || next.status === "error") &&
      !this.postedFallbackTaskIds.has(next.id)
    ) {
      this.postedFallbackTaskIds.add(next.id);
      const line = formatFallbackTaskLine(next);
      if (meetsMinBlurbLength(line)) {
        this.queuedBlurbs.push(truncateBlurb(line));
        this.scheduleFlush();
      }
    }
  }

  /** Flushes remaining progress/card updates and settles the triggering message's reaction. Never throws. */
  async finish(outcome: LarkNarratorOutcome): Promise<void> {
    if (this.finished) return;
    this.finished = true;
    this.clearHeartbeat();
    this.clearElapsedTimer();
    if (this.timer) {
      clearTimeout(this.timer);
      this.timer = null;
    }
    const failed = outcome === "failed";
    const stopped = outcome === "stopped";
    if (this.cardMode) {
      const terminalState: ProgressCardState =
        outcome === "retrying"
          ? "retrying"
          : stopped
            ? "stopped"
            : failed
              ? "failed"
              : "done";
      if (this.cardId || this.hasProgressContent()) {
        if (terminalState === "done" || terminalState === "failed") {
          for (const task of this.tasksById.values()) {
            if (task.status === "in_progress" || task.status === "pending") {
              task.status = terminalState === "failed" ? "error" : "complete";
            }
          }
        }
        this.enqueueCardSync(terminalState);
      }
    } else {
      this.flushPendingText();
      this.enqueueBlurbPost();
    }
    if (outcome !== "retrying") {
      this.enqueueReaction(
        "add",
        failed
          ? LARK_REACTION_FAILED
          : stopped
            ? LARK_REACTION_STOPPED
            : LARK_REACTION_DONE,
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

  private clearHeartbeat(): void {
    if (this.heartbeatTimer) {
      clearTimeout(this.heartbeatTimer);
      this.heartbeatTimer = null;
    }
  }

  private startElapsedTimer(): void {
    if (this.elapsedTimer || this.finished || this.elapsedRefreshMs <= 0) {
      return;
    }
    this.elapsedTimer = setInterval(() => {
      if (this.finished || !this.cardMode || !this.cardId) {
        this.clearElapsedTimer();
        return;
      }
      this.cardDirty = true;
      this.flushNow();
    }, this.elapsedRefreshMs);
    this.elapsedTimer.unref?.();
  }

  private clearElapsedTimer(): void {
    if (this.elapsedTimer) {
      clearInterval(this.elapsedTimer);
      this.elapsedTimer = null;
    }
  }

  private hasProgressContent(): boolean {
    return (
      Boolean(this.latestStatus) ||
      Boolean(this.latestThinkingExcerpt()) ||
      Boolean(this.planTitle) ||
      this.tasksById.size > 0 ||
      this.heartbeatTriggered
    );
  }

  private latestThinkingExcerpt(): string {
    if (!this.latestThinkingId) return "";
    const raw = (this.thinkingById.get(this.latestThinkingId) ?? "").trim();
    if (!meetsMinBlurbLength(raw)) return "";
    if (raw.length <= NARRATOR_BLURB_MAX_CHARS) return raw;
    return `…${raw.slice(-(NARRATOR_BLURB_MAX_CHARS - 1)).trimStart()}`;
  }

  private pendingText(): string {
    return Array.from(this.pendingParts.values()).join("").trim();
  }

  private flushPending(): void {
    this.flushPendingText();
    this.scheduleFlush();
  }

  private flushPendingText(): void {
    const text = this.pendingText();
    this.pendingParts = new Map();
    if (!meetsMinBlurbLength(text)) return;
    this.queuedBlurbs.push(truncateBlurb(text));
  }

  private scheduleFlush(): void {
    if (this.timer) return;
    if (this.cardMode && !this.cardDirty) return;
    if (!this.cardMode && !this.queuedBlurbs.length) return;
    const delayMs = Math.max(
      0,
      this.minPostGapMs - (nowMs() - this.lastFlushAtMs),
    );
    this.timer = setTimeout(() => {
      this.timer = null;
      this.flushNow();
    }, delayMs);
    this.timer.unref?.();
  }

  private flushNow(): void {
    if (this.cardMode) {
      if (!this.cardDirty) return;
      this.cardDirty = false;
      this.lastFlushAtMs = nowMs();
      this.enqueueCardSync("running");
      return;
    }
    this.enqueueBlurbPost();
  }

  private enqueueCardSync(state: ProgressCardState): void {
    const channel = this.channel;
    if (!canUseProgressCard(channel)) return;
    const { chatId, rootId } = parseLarkThreadKey(this.thread.id);
    if (!chatId) return;
    const cardJson = this.buildProgressCardJson(state);
    const signature = JSON.stringify(cardJson);
    const isTerminal = state !== "running";

    this.chain = this.chain.then(async () => {
      if (!this.cardMode) return;
      if (this.cardId && signature === this.lastCardSignature) return;
      if (!this.cardId) {
        try {
          const { cardId } = await channel.createCard!(cardJson);
          const sendOpts = rootId
            ? {
                replyTo: rootId,
                ...(this.replyInThread ? { replyInThread: true } : {}),
              }
            : undefined;
          await channel.send!(chatId, { cardId }, sendOpts);
          this.cardId = cardId;
          this.lastCardSignature = signature;
          if (!isTerminal) {
            this.startElapsedTimer();
          }
        } catch (error) {
          this.cardMode = false;
          this.clearElapsedTimer();
          this.onCardkitFallback?.();
          this.logger.warn("larkbot_narrator_card_fallback", {
            error: errorMessage(error),
            thread_id: this.thread.id,
          });
          const fallback = this.latestStatus || this.latestThinkingExcerpt();
          if (fallback) {
            await this.postFallbackMessage(quoteProgress(fallback));
          }
        }
        return;
      }
      if (!isTerminal && this.cardUpdateCount >= NARRATOR_MAX_CARD_UPDATES) {
        return;
      }
      try {
        this.cardSequence += 1;
        await channel.updateCardById!(this.cardId, cardJson, this.cardSequence);
        this.cardUpdateCount += 1;
        this.lastCardSignature = signature;
      } catch (error) {
        this.logger.warn("larkbot_narrator_card_update_failed", {
          error: errorMessage(error),
          sequence: this.cardSequence,
          thread_id: this.thread.id,
        });
      }
    });
  }

  private buildProgressCardJson(
    state: ProgressCardState,
  ): Record<string, unknown> {
    const elapsed = formatElapsed(Math.max(0, nowMs() - this.startedAtMs));
    const tasks = Array.from(this.tasksById.values());
    const stepCount = tasks.length;
    const warningSteps = tasks.filter((t) => t.status === "error").length;
    const stepSuffix =
      stepCount > 0
        ? ` · ${stepCount} ${stepCount === 1 ? "step" : "steps"}${
            state === "done" && warningSteps > 0
              ? ` (${warningSteps} ${warningSteps === 1 ? "warning" : "warnings"})`
              : ""
          }`
        : "";

    let headerTitle: string;
    let template: "wathet" | "green" | "red" | "orange";
    if (state === "done") {
      headerTitle = `✅ Done${stepSuffix} · ${elapsed}`;
      template = "green";
    } else if (state === "stopped") {
      headerTitle = `⏹ Stopped${stepSuffix} · ${elapsed}`;
      template = "orange";
    } else if (state === "failed") {
      headerTitle = `❌ Failed${stepSuffix} · ${elapsed}`;
      template = "red";
    } else if (state === "retrying") {
      headerTitle = `⏳ Retrying... · ${elapsed}`;
      template = "wathet";
    } else if (this.answerStarted) {
      headerTitle = `✍️ Writing answer... · ${elapsed}`;
      template = "wathet";
    } else {
      const headline = this.latestStatus
        ? truncateInline(this.latestStatus, NARRATOR_HEADER_MAX_CHARS - 16)
        : "Thinking...";
      headerTitle = `⏳ ${headline} · ${elapsed}`;
      template = "wathet";
    }

    const sections: string[] = [];
    if (this.planTitle) {
      sections.push(`**Plan:** ${this.planTitle}`);
    }
    const statusTruncatedInHeader =
      this.latestStatus.length > NARRATOR_HEADER_MAX_CHARS - 16;
    if (
      this.latestStatus &&
      (state !== "running" || statusTruncatedInHeader || this.answerStarted)
    ) {
      sections.push(quoteProgress(this.latestStatus));
    }
    const thinking = this.latestThinkingExcerpt();
    if (thinking && thinking !== this.latestStatus) {
      sections.push(quoteProgress(thinking));
    }

    if (tasks.length > 0) {
      const hiddenCount = Math.max(0, tasks.length - NARRATOR_MAX_VISIBLE_TASKS);
      const visible = tasks.slice(-NARRATOR_MAX_VISIBLE_TASKS);
      const lines: string[] = [];
      if (hiddenCount > 0) {
        lines.push(`… (+${hiddenCount} earlier ${hiddenCount === 1 ? "step" : "steps"})`);
      }
      for (const task of visible) {
        lines.push(formatTaskStepLine(task));
      }
      sections.push(lines.join("\n"));
    }

    const emptyBody =
      state === "done"
        ? "_Completed._"
        : state === "stopped"
          ? "_Stopped by user._"
          : state === "failed"
            ? "_Execution failed._"
            : "_Waiting for agent activity..._";
    const bodyMarkdown = clipMessage(sections.join("\n\n") || emptyBody);

    const elements: Array<Record<string, unknown>> = [];
    if ((state === "done" || state === "stopped") && sections.length > 0) {
      elements.push({
        tag: "collapsible_panel",
        expanded: false,
        header: {
          title: {
            tag: "plain_text",
            content:
              stepCount > 0
                ? `Execution trace (${stepCount} ${stepCount === 1 ? "step" : "steps"}, ${elapsed})`
                : `Execution trace (${elapsed})`,
          },
        },
        elements: [
          {
            tag: "markdown",
            content: bodyMarkdown,
          },
        ],
      });
    } else {
      elements.push({
        tag: "markdown",
        content: bodyMarkdown,
      });
    }

    if (state === "running" && this.showStopButton) {
      elements.push({
        tag: "button",
        text: { tag: "plain_text", content: "⏹ Stop" },
        type: "danger_filled",
        size: "small",
        value: {
          action: "stop_execution",
          sessionThreadKey: this.sessionThreadKey,
          threadId: this.thread.id,
        },
      });
    }

    if (this.footerNote) {
      elements.push({
        tag: "note",
        elements: [{ tag: "plain_text", content: this.footerNote }],
      });
    }

    return {
      schema: "2.0",
      config: {
        update_multi: true,
        summary: {
          content: truncateInline(headerTitle, NARRATOR_SUMMARY_MAX_CHARS),
        },
      },
      header: {
        title: {
          tag: "plain_text",
          content: truncateInline(headerTitle, NARRATOR_HEADER_MAX_CHARS),
        },
        template,
      },
      body: {
        elements,
      },
    };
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
    this.lastFlushAtMs = nowMs();
    const content = clipMessage(
      blurbs.map((blurb) => quoteProgress(blurb)).join("\n\n"),
    );
    this.chain = this.chain.then(() => this.postFallbackMessage(content));
  }

  private async postFallbackMessage(content: string): Promise<void> {
    try {
      await this.thread.adapter.postMessage(this.thread.id, {
        raw: content,
      });
    } catch (error) {
      this.logger.warn("larkbot_narrator_post_failed", {
        error: errorMessage(error),
      });
    }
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

/**
 * Tap raw SSE stream events before `@centaur/rendering` consumes them so Lark
 * can surface `session.progress_update`, Codex reasoning summaries, and
 * `commentary`-phase agent messages live while passing every event through
 * untouched.
 */
export async function* observeLarkProgressSource(
  source: AsyncIterable<LarkbotRendererSource>,
  narrator: Pick<LarkNarrator, "status" | "thinking">,
): AsyncIterable<LarkbotRendererSource> {
  const commentaryItemIds = new Set<string>();
  const summaryReasoningItemIds = new Set<string>();

  for await (const event of source) {
    observeSingleSourceEvent(
      event,
      narrator,
      commentaryItemIds,
      summaryReasoningItemIds,
    );
    yield event;
  }
}

function observeSingleSourceEvent(
  event: LarkbotRendererSource,
  narrator: Pick<LarkNarrator, "status" | "thinking">,
  commentaryItemIds: Set<string>,
  summaryReasoningItemIds: Set<string>,
): void {
  if (!event || typeof event !== "object") return;
  const eventKind =
    "eventKind" in event && typeof event.eventKind === "string"
      ? event.eventKind
      : "event" in event && typeof event.event === "string"
        ? event.event
        : "";

  if (eventKind === "session.progress_update") {
    const data = "data" in event ? event.data : event;
    if (isJsonObject(data)) {
      const text = stringValue(data.text) ?? stringValue(data.summary);
      if (text) narrator.status(text);
    }
    return;
  }

  if (eventKind === "session.steering_delivered") {
    narrator.status("Received follow-up guidance; updating run");
    return;
  }

  if (eventKind === "session.steering_failed") {
    narrator.status("Follow-up guidance could not reach the active run");
    return;
  }

  if (eventKind !== "session.output.line") return;
  const data = "data" in event ? event.data : undefined;
  const payload = parseOutputLinePayload(data);
  if (!payload) return;

  const method =
    stringValue(payload.method) ?? stringValue(payload.type) ?? "";
  const params = isJsonObject(payload.params) ? payload.params : payload;

  if (
    method === "item/reasoning/summaryTextDelta" ||
    method === "item.reasoning.summaryTextDelta"
  ) {
    const itemId =
      stringValue(params.itemId) ?? stringValue(params.item_id) ?? "reasoning";
    const delta = extractRawDelta(params);
    if (delta) {
      summaryReasoningItemIds.add(itemId);
      narrator.thinking(`reasoning:${itemId}`, delta, "delta");
    }
    return;
  }

  if (
    method === "item/reasoning/textDelta" ||
    method === "item.reasoning.textDelta"
  ) {
    const itemId =
      stringValue(params.itemId) ?? stringValue(params.item_id) ?? "reasoning";
    if (summaryReasoningItemIds.has(itemId)) return;
    const delta = extractRawDelta(params);
    if (delta) {
      narrator.thinking(`reasoning-raw:${itemId}`, delta, "delta");
    }
    return;
  }

  if (method === "item/started" || method === "item.started") {
    const item = isJsonObject(params.item) ? params.item : undefined;
    const itemId = stringValue(item?.id);
    if (
      item &&
      itemId &&
      itemId !== "larkbot-starting" &&
      isAgentMessageItem(item) &&
      stringValue(item.phase)?.toLowerCase() === "commentary"
    ) {
      commentaryItemIds.add(itemId);
    }
    return;
  }

  if (
    method === "item/agentMessage/delta" ||
    method === "item.agentMessage.delta"
  ) {
    const itemId =
      stringValue(params.itemId) ??
      stringValue(params.item_id) ??
      stringValue(params.id);
    if (!itemId || !commentaryItemIds.has(itemId)) return;
    const delta = extractRawDelta(params);
    if (delta) {
      narrator.thinking(`commentary:${itemId}`, delta, "delta");
    }
    return;
  }

  if (method === "item/completed" || method === "item.completed") {
    const item = isJsonObject(params.item) ? params.item : undefined;
    if (!item) return;
    const itemId = stringValue(item.id) ?? "item";
    if (itemId === "larkbot-starting") return;
    if (item.type === "reasoning") {
      const text =
        extractStringListText(item.summary) ||
        extractStringListText(item.content);
      if (text) {
        summaryReasoningItemIds.add(itemId);
        narrator.thinking(`reasoning:${itemId}`, text, "replace");
      }
      return;
    }
    if (
      isAgentMessageItem(item) &&
      (commentaryItemIds.has(itemId) ||
        stringValue(item.phase)?.toLowerCase() === "commentary")
    ) {
      const text = stringValue(item.text);
      if (text) {
        narrator.thinking(`commentary:${itemId}`, text, "replace");
      }
    }
  }
}

function parseOutputLinePayload(
  data: unknown,
): Record<string, unknown> | undefined {
  if (typeof data === "string") {
    const trimmed = data.trim();
    if (!trimmed.startsWith("{")) return undefined;
    try {
      const parsed = JSON.parse(trimmed);
      return isJsonObject(parsed) ? parsed : undefined;
    } catch {
      return undefined;
    }
  }
  if (isJsonObject(data)) {
    if (typeof data.raw === "string") return parseOutputLinePayload(data.raw);
    return data;
  }
  return undefined;
}

function extractRawDelta(params: Record<string, unknown>): string {
  if (typeof params.delta === "string") return params.delta;
  if (typeof params.text === "string") return params.text;
  return "";
}

function isAgentMessageItem(item: Record<string, unknown>): boolean {
  return item.type === "agentMessage" || item.type === "agent_message";
}

function extractStringListText(value: unknown): string {
  if (typeof value === "string") return value.trim();
  if (!Array.isArray(value)) return "";
  const parts: string[] = [];
  for (const entry of value) {
    if (typeof entry === "string" && entry.trim()) {
      parts.push(entry.trim());
    } else if (isJsonObject(entry)) {
      const text = stringValue(entry.text) ?? stringValue(entry.content);
      if (text) parts.push(text);
    }
  }
  return parts.join("\n").trim();
}

function canUseProgressCard(
  channel: LarkChannelLike | null | undefined,
): channel is LarkChannelLike {
  return (
    typeof channel?.createCard === "function" &&
    typeof channel?.send === "function" &&
    typeof channel?.updateCardById === "function"
  );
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

function extractTaskDetailPreview(details: string | undefined): string | undefined {
  if (!details) return undefined;
  const cleaned = details
    .replace(/^```[^\n]*\n?/, "")
    .replace(/\n?```$/, "")
    .replace(/\s+/g, " ")
    .trim();
  if (!cleaned) return undefined;
  return truncateInline(cleaned, NARRATOR_TASK_DETAIL_MAX_CHARS);
}

function formatTaskStepLine(task: ProgressTask): string {
  const icon =
    task.status === "complete"
      ? "✅"
      : task.status === "error"
        ? "❌"
        : "⏳";
  if (!task.detail) return `${icon} **${task.title}**`;
  const safeDetail = task.detail.replaceAll("`", "'");
  return `${icon} **${task.title}** — \`${safeDetail}\``;
}

function formatFallbackTaskLine(task: ProgressTask): string {
  const prefix = task.status === "error" ? "Failed:" : "Running:";
  return task.detail ? `${prefix} ${task.title} — ${task.detail}` : `${prefix} ${task.title}`;
}

function formatElapsed(ms: number): string {
  const totalSeconds = Math.max(0, Math.round(ms / 1000));
  if (totalSeconds < 60) return `${totalSeconds}s`;
  const minutes = Math.floor(totalSeconds / 60);
  const seconds = totalSeconds % 60;
  return `${minutes}m ${seconds}s`;
}

function quoteProgress(text: string): string {
  return text
    .split("\n")
    .map((line) => (line.trim() ? `> ${line.trim()}` : ""))
    .join("\n")
    .replace(/\n{3,}/g, "\n\n");
}

function truncateInline(text: string, maxChars: number): string {
  const oneLine = text.replace(/\s+/g, " ").trim();
  if (oneLine.length <= maxChars) return oneLine;
  return `${sliceSurrogateSafe(oneLine, maxChars - 1).trimEnd()}…`;
}

function truncateBlurb(text: string): string {
  if (text.length <= NARRATOR_BLURB_MAX_CHARS) return text;
  return `${sliceSurrogateSafe(text, NARRATOR_BLURB_MAX_CHARS - 1).trimEnd()}…`;
}

function meetsMinBlurbLength(text: string): boolean {
  const minChars = CJK_PATTERN.test(text)
    ? NARRATOR_MIN_BLURB_CHARS_CJK
    : NARRATOR_MIN_BLURB_CHARS_ASCII;
  return text.length >= minChars;
}

function clipMessage(content: string): string {
  if (content.length <= NARRATOR_MESSAGE_MAX_CHARS) return content;
  return sliceSurrogateSafe(content, NARRATOR_MESSAGE_MAX_CHARS);
}
