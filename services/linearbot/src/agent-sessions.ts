import type { ChatSDKStreamChunk } from "@centaur/rendering";
import type { Logger } from "chat";

import type { LinearActivityClient } from "./types";

/**
 * Linear agent sessions: when the setting is on (the default), an agent session
 * that opens on an issue (an @-mention or a delegation) runs the turn in that
 * session's view. When it is off, the bot keeps the comment-thread model and
 * settles the session with a pointer to the comment thread.
 */

const ENABLED_VALUES = new Set(["true", "1", "yes", "on"]);
const DISABLED_VALUES = new Set(["false", "0", "no", "off"]);

/**
 * How a `LINEARBOT_AGENT_SESSIONS` value reads. Agent sessions are on unless
 * the value is `false`, `0`, `no` or `off` (any case). A value that is neither
 * a known on nor a known off value keeps the default (on) and is reported as
 * `unrecognized` so the caller can warn about a likely typo.
 */
export function agentSessionsEnabled(value: string | undefined): {
  enabled: boolean;
  unrecognized: boolean;
} {
  const normalized = value?.trim().toLowerCase() ?? "";
  if (DISABLED_VALUES.has(normalized)) {
    return { enabled: false, unrecognized: false };
  }
  return {
    enabled: true,
    unrecognized: normalized !== "" && !ENABLED_VALUES.has(normalized),
  };
}

const THOUGHT_MAX_CHARS = 2_000;
const ACTION_PARAMETER_MAX_CHARS = 500;
const ACTION_RESULT_MAX_CHARS = 1_500;
// Linear rate-limits mutations; a long run narrates its first steps and then
// goes quiet rather than failing the turn's final response.
const MAX_NARRATED_ACTIVITIES = 150;

/** The parts of a session thread key, `linear:{issueId}:s:{agentSessionId}`. */
export function parseSessionThreadKey(
  threadKey: string,
): { agentSessionId: string; issueId: string } | null {
  const match = /^linear:([^:]+):s:([^:]+)$/.exec(threadKey);
  return match ? { issueId: match[1]!, agentSessionId: match[2]! } : null;
}

/**
 * What a Linear webhook says about an agent session, read from the raw body:
 * whether it opens a session (`created`) or carries a message into one
 * (`prompted`), and whether that message is the person pressing stop.
 */
export function parseAgentSessionWebhook(rawBody: string): {
  action: "created" | "prompted";
  /** Root comment of the session's own comment thread, when it has one. */
  commentId?: string;
  issueId: string;
  stop: boolean;
  threadKey: string;
} | null {
  let payload: unknown;
  try {
    payload = JSON.parse(rawBody);
  } catch {
    return null;
  }
  if (!payload || typeof payload !== "object") return null;
  const event = payload as {
    action?: unknown;
    agentActivity?: { signal?: unknown } | null;
    agentSession?: {
      comment?: { id?: unknown } | null;
      id?: unknown;
      issue?: { id?: unknown } | null;
      issueId?: unknown;
    } | null;
    type?: unknown;
  };
  if (event.type !== "AgentSessionEvent") return null;
  if (event.action !== "created" && event.action !== "prompted") return null;
  const sessionId = event.agentSession?.id;
  const issueId = event.agentSession?.issueId ?? event.agentSession?.issue?.id;
  if (typeof sessionId !== "string" || typeof issueId !== "string") return null;
  const commentId = event.agentSession?.comment?.id;
  return {
    action: event.action,
    ...(typeof commentId === "string" && commentId ? { commentId } : {}),
    issueId,
    stop: event.action === "prompted" && event.agentActivity?.signal === "stop",
    threadKey: `linear:${issueId}:s:${sessionId}`,
  };
}

type TaskChunk = Extract<ChatSDKStreamChunk, { type: "task_update" }>;

/**
 * Narrates a streamed run into its agent session as it happens: each reasoning
 * step is a thought activity and each tool call is an action activity, posted
 * once when the step first shows up. The renderer only marks steps complete
 * when the whole run ends, so waiting for completion would show nothing live.
 * Agent sessions are append-only, so nothing is ever edited. The final answer
 * is not narrated here; the turn posts it as the response. Best-effort: a
 * failed activity write is logged and never fails the turn.
 */
export class SessionNarrator {
  private readonly narratedTaskIds = new Set<string>();
  private readonly taskDetails = new Map<string, string>();
  private posted = 0;

  constructor(
    private readonly client: LinearActivityClient,
    private readonly agentSessionId: string,
    private readonly logger: Logger,
  ) {}

  async update(chunk: ChatSDKStreamChunk): Promise<void> {
    if (chunk.type === "plan_update") {
      await this.post({ type: "thought", body: chunk.title });
      return;
    }
    if (chunk.type !== "task_update") return;
    if (chunk.details) this.taskDetails.set(chunk.id, chunk.details);
    // A failed step is reported once, by the turn's final error activity.
    if (chunk.status === "error") return;
    if (this.narratedTaskIds.has(chunk.id)) return;
    const detail = this.detailFor(chunk);
    if (chunk.title === "Thinking") {
      // A bare "Thinking" with no captured reasoning yet is noise; wait for it.
      if (!detail) return;
      this.narratedTaskIds.add(chunk.id);
      await this.post({
        type: "thought",
        body: truncate(detail, THOUGHT_MAX_CHARS),
      });
      return;
    }
    this.narratedTaskIds.add(chunk.id);
    const result =
      chunk.status === "complete" ? (chunk.output ?? "").trim() : "";
    await this.post({
      type: "action",
      action: chunk.title,
      parameter: truncate(flatten(detail), ACTION_PARAMETER_MAX_CHARS),
      ...(result ? { result: truncate(result, ACTION_RESULT_MAX_CHARS) } : {}),
    });
  }

  private detailFor(chunk: TaskChunk): string {
    return (this.taskDetails.get(chunk.id) ?? chunk.details ?? "").trim();
  }

  private async post(
    content:
      | { type: "thought"; body: string }
      | { type: "action"; action: string; parameter: string; result?: string },
  ): Promise<void> {
    if (this.posted >= MAX_NARRATED_ACTIVITIES) return;
    this.posted += 1;
    try {
      await this.client.createAgentActivity({
        agentSessionId: this.agentSessionId,
        content,
      });
    } catch (error) {
      this.logger.debug("linearbot_session_activity_failed", {
        error: error instanceof Error ? error.message : String(error),
      });
    }
  }
}

/** One line of plain text: code fences unwrapped, whitespace collapsed. */
function flatten(text: string): string {
  return text
    .replace(/```[^\n`]*\r?\n?([\s\S]*?)```/g, (_match, code) => String(code))
    .replace(/\s+/g, " ")
    .trim();
}

function truncate(text: string, max: number): string {
  return text.length > max ? `${text.slice(0, max).trimEnd()}…` : text;
}
