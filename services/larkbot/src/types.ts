import type { RustSessionStreamEvent } from "@centaur/harness-events";
import type { CodexAppServerToChatStreamOptions } from "@centaur/rendering";
import type { LarkAdapter, LarkAdapterConfig } from "@larksuite/vercel-chat-adapter";
import type { Attachment, Chat, Logger, StateAdapter } from "chat";
import type { Hono } from "hono";

export type JsonPrimitive = string | number | boolean | null;
export type JsonValue = JsonPrimitive | JsonObject | JsonValue[];
export type JsonObject = { [key: string]: JsonValue | undefined };

export type LarkbotApiAuthor = {
  fullName: string;
  isBot: boolean | "unknown";
  isMe: boolean;
  userId: string;
  userName: string;
};

export type LarkbotApiAttachment = {
  dataBase64?: string;
  dataBase64Omitted?: string;
  fetchError?: string;
  fetchMetadata?: Record<string, string>;
  height?: number;
  mimeType?: string;
  name?: string;
  size?: number;
  type: Attachment["type"];
  url?: string;
  width?: number;
};

export type LarkbotApiMessage = {
  attachments: LarkbotApiAttachment[];
  author: LarkbotApiAuthor;
  id: string;
  isMention: boolean;
  raw: unknown;
  text: string;
  threadId: string;
  timestamp: string;
};

export type LarkbotSessionMessageRole =
  | "user"
  | "assistant"
  | "system"
  | "tool";

export type LarkbotSessionMessage = {
  client_message_id?: string;
  metadata: JsonObject;
  parts: JsonValue[];
  role: LarkbotSessionMessageRole;
};

export type LarkbotAppendMessagesRequest = {
  messages: LarkbotSessionMessage[];
};

export type LarkbotAppendSteeringStatus =
  | "delivered"
  | "delivery_unknown"
  | "no_active_execution"
  | "not_delivered";

export type LarkbotAppendSteering = {
  execution_id?: string;
  status: LarkbotAppendSteeringStatus;
};

export type LarkbotInterruptSessionResponse = {
  execution_id?: string | null;
  interrupted: boolean;
  ok: boolean;
  thread_key: string;
};

export type LarkbotCreateSessionRequest = {
  default_harness_type?: string;
  harness_type?: string;
  metadata: JsonObject;
  on_harness_conflict?: "restart";
  persona_id?: string;
};

export type LarkbotExecuteSessionRequest = {
  idempotency_key?: string;
  idle_timeout_ms?: number;
  input_lines: string[];
  max_duration_ms?: number;
  metadata: JsonObject;
};

export type LarkbotExecuteSessionResponse = {
  execution_id: string;
  ok: boolean;
  status: string;
  thread_key: string;
};

export type LarkbotFetch = (
  input: RequestInfo | URL,
  init?: RequestInit,
) => Promise<Response>;

export type LarkResourceDescriptor = {
  type: "image" | "file" | "audio" | "video" | "sticker";
  fileKey: string;
  fileName?: string;
};

export type LarkRawMessageMention = {
  id?: string | { open_id?: string; union_id?: string; user_id?: string };
  key?: string;
  name?: string;
};

export type LarkRawMessageItem = {
  body?: { content?: string };
  chat_id?: string;
  create_time?: string | number;
  deleted?: boolean;
  mentions?: LarkRawMessageMention[];
  message_id?: string;
  msg_type?: string;
  parent_id?: string;
  root_id?: string;
  sender?: {
    id?: string;
    id_type?: string;
    sender_name?: string;
    sender_type?: string;
  };
  thread_id?: string;
  upper_message_id?: string;
};

export type LarkRawClientLike = {
  im?: {
    v1?: {
      message?: {
        get?(payload?: {
          path: { message_id: string };
          params?: Record<string, string>;
        }): Promise<{ data?: { items?: LarkRawMessageItem[] } }>;
        list?(payload?: {
          params: {
            container_id: string;
            container_id_type: string;
            page_size?: number;
            sort_type?: "ByCreateTimeAsc" | "ByCreateTimeDesc";
          };
        }): Promise<{ data?: { items?: LarkRawMessageItem[] } }>;
      };
      messageResource?: {
        get?(payload: {
          path: { message_id: string; file_key: string };
          params: { type: "image" | "file" };
        }): Promise<unknown>;
      };
    };
  };
};

export type LarkCardActionEvent = {
  messageId: string;
  chatId: string;
  operator: {
    openId: string;
    userId?: string;
    name?: string;
  };
  action: {
    value: unknown;
    tag?: string;
    name?: string;
  };
};

export type LarkBotAddedEvent = {
  chatId: string;
  chatName?: string;
  operator?: {
    openId?: string;
    name?: string;
  };
};

/** Minimal channel surface used for resource downloads, history inspection, CardKit progress updates, and WebSocket liveness hooks. */
export type LarkChannelLike = {
  botIdentity?: { openId?: string };
  rawClient?: LarkRawClientLike;
  on?(event: "reconnecting", handler: () => void): (() => void) | void;
  on?(event: "reconnected", handler: () => void): (() => void) | void;
  on?(event: "error", handler: (error: unknown) => void): (() => void) | void;
  on?(
    event: "cardAction",
    handler: (
      evt: LarkCardActionEvent,
    ) =>
      | void
      | Record<string, unknown>
      | Promise<void | Record<string, unknown>>,
  ): (() => void) | void;
  on?(
    event: "botAdded",
    handler: (evt: LarkBotAddedEvent) => void | Promise<void>,
  ): (() => void) | void;
  fetchRawMessage?(
    messageId: string,
    opts?: { cardContentType?: "user_card_content" | string | null },
  ): Promise<LarkRawMessageItem[]>;
  createCard?(cardJson: Record<string, unknown>): Promise<{ cardId: string }>;
  send?(
    to: string,
    input:
      | { cardId: string }
      | { card: Record<string, unknown> }
      | { markdown: string },
    opts?: { replyTo?: string; replyInThread?: boolean },
  ): Promise<{ messageId: string }>;
  updateCard?(
    messageId: string,
    cardJson: Record<string, unknown>,
  ): Promise<void>;
  updateCardById?(
    cardId: string,
    cardJson: Record<string, unknown>,
    sequence: number,
  ): Promise<void>;
  downloadResourceWithMeta?(
    messageId: string,
    fileKey: string,
    type: "image" | "file",
  ): Promise<{ buffer: Buffer; contentType?: string }>;
};

export type LarkbotScheduleEntry = {
  chatId: string;
  /** Optional weekday filter (0 = Sunday .. 6 = Saturday); omit to run every day. */
  days?: number[];
  harnessType?: string;
  model?: string;
  name: string;
  personaId?: string;
  prompt: string;
  reasoning?: string;
  /** 24-hour local wall-clock time `"HH:MM"`. */
  time: string;
  /** IANA timezone (e.g. `"Asia/Hong_Kong"`). Defaults to `"UTC"`. */
  timezone?: string;
};

export type LarkChatDefaultConfigLike = {
  harnessType?: string;
  model?: string;
  personaId?: string;
  provider?: string;
  reasoning?: string;
};

export type LarkbotOptions = {
  /** TTL after which a persisted `activeExecution` flag is treated as stale. */
  activeExecutionTtlMs?: number;
  /** Optional JSON file polled for hot-reloaded chat/dm/user/triggerBot allowlists. */
  allowlistFile?: string;
  apiKey?: string;
  apiUrl: string;
  appId: string;
  appSecret: string;
  /** Test hook forwarded to `createLarkAdapter` to inject a fake channel. */
  channelFactory?: LarkAdapterConfig["channelFactory"];
  /** Comma/space-separated Lark group `chat_id`s (`oc_*`). Empty denies all group chats. */
  chatAllowlist?: readonly string[];
  /** Per-chat default harness/model/persona/reasoning overrides (`"*"` acts as fallback). */
  chatDefaults?: Record<string, LarkChatDefaultConfigLike>;
  /** Default harness requested when creating a new session (omits explicit override so personas still win). */
  defaultHarnessType?: string;
  /** Comma/space-separated Lark user `open_id`s (`ou_*`) permitted to DM the bot. Empty denies DMs. */
  dmAllowlist?: readonly string[];
  /** DM session grouping: `"chat"` shares one continuous session per DM (use `/new` to reset); `"thread"` isolates each top-level message. Defaults to `"thread"` for backward compatibility unless configured. */
  dmSessionMode?: "chat" | "thread";
  /** Open-platform domain: `"lark"`, `"feishu"`, or an `http(s)://` origin. */
  domain?: string;
  /** Download received message resources into base64 attachments. Defaults to true. */
  downloadAttachments?: boolean;
  fetch?: LarkbotFetch;
  /** Per-request timeout in ms for outbound Lark REST API calls. Defaults to 30000. */
  httpTimeoutMs?: number;
  idleTimeoutMs?: number;
  /** Optional bearer token enabling `POST /internal/trigger` for scheduled/proactive runs. */
  internalTriggerToken?: string;
  /** Liveness probe for `/health`; reflects the WebSocket connection state. */
  isGatewayActive?: () => boolean;
  /** Enable `@larksuite/channel` WebSocket keepalive watchdog. Defaults to true. */
  keepalive?: boolean;
  logger?: Logger;
  mapper?: CodexAppServerToChatStreamOptions;
  /** Maximum bytes allowed for a single downloaded/inlined attachment. */
  maxAttachmentBytes?: number;
  /** Per-chat cap on concurrently executing runs. Defaults to 3. */
  maxConcurrentExecutionsPerChat?: number;
  maxDurationMs?: number;
  /** Callback invoked when the SDK keepalive watchdog reports an unrecoverable disconnect. */
  onGatewayUnrecoverable?: (error: unknown) => void;
  postgresUrl?: string;
  recoverRenderObligationsOnStart?: boolean;
  /** Drop persisted render obligations older than this age in ms (defaults to 2h). */
  renderRecoveryMaxObligationAgeMs?: number;
  /** Max consecutive recovery failures per thread before dropping a poison-pill obligation (defaults to 3). */
  renderRecoveryMaxThreadFailures?: number;
  /** Reply inside Lark topic threads when available. Defaults to false. */
  replyInThread?: boolean;
  /** Resolve Lark sender display names via cached chat roster lookups. Defaults to true. */
  resolveSenderNames?: boolean;
  /** Optional built-in recurring schedules evaluated in-process with Postgres daily dedup. */
  schedules?: readonly LarkbotScheduleEntry[];
  /** Timeout in ms for Centaur session API HTTP calls (and opening SSE headers). Defaults to 30000. */
  sessionApiTimeoutMs?: number;
  state?: StateAdapter;
  stateKeyPrefix?: string;
  /** Stream answers via Lark CardKit 2.0 streaming before falling back to markdown posts. Defaults to true. */
  streamAnswers?: boolean;
  /** Bot author IDs explicitly allowed to trigger or append despite being bot-authored. */
  triggerBotAllowlist?: readonly string[];
  /** Optional sender `open_id` allowlist enforced inside allowlisted group chats. */
  userAllowlist?: readonly string[];
  userName?: string;
  /** Send an onboarding message when added to a group chat. Defaults to false. */
  welcomeOnJoin?: boolean;
};

export type Larkbot = {
  app: Hono;
  chat: Chat;
  adapter: LarkAdapter;
  /** Connect the state adapter with backoff before `chat.initialize()`. */
  connectState(): Promise<void>;
  /** Attach channel-level hooks (cardAction, botAdded) after `chat.initialize()`. */
  attachChannelHooks(): void;
  /** Kick off background recovery of persisted render obligations. */
  startRenderObligationRecovery(): void;
  /** Start the built-in in-process schedule loop when `options.schedules` is configured. */
  startScheduler(): void;
  /** Wait up to `timeoutMs` for in-flight executions/renders to settle during shutdown. */
  drain(timeoutMs?: number): Promise<void>;
  /** Release background timers (allowlist poller) and database pools cleanly. */
  close(): Promise<void>;
};

export type LarkbotThreadState = {
  activeExecution?: boolean;
  /** Epoch ms when `activeExecution` was last confirmed; cleared with the flag. */
  activeExecutionStartedAt?: number | null;
  /** Message ID that owns the currently active execution turn, preventing stale finally cleanup. */
  activeTurnMessageId?: string | null;
  executedMessageIds?: string[];
  forwardedMessageIds?: string[];
  harnessType?: string;
  historyForwarded?: boolean;
  lastEventId?: number;
  model?: string;
  /** Non-mention messages appended since the last executed turn, replayed on the next execute turn. */
  pendingContextMessages?: LarkbotApiMessage[];
  personaId?: string;
  provider?: string;
  renderObligation?: LarkbotRenderObligation | null;
  /** Incremented by `/new` or `/reset` in DM chat mode to rotate to a fresh Centaur session key. */
  sessionEpoch?: number;
};

export type LarkbotRenderObligation = {
  afterEventId: number;
  createdAt?: number;
  executionId: string;
  message: LarkbotApiMessage;
  sessionThreadKey?: string;
};

export type LarkbotMessageMode = "append" | "execute";

export type LarkbotRendererSource = RustSessionStreamEvent | JsonObject;

export type LarkbotTrace = {
  includeContext: boolean;
  messageId: string;
  mode: LarkbotMessageMode;
  openStream: boolean;
  startedAtMs: number;
  threadId: string;
};

export type ForwardSessionInput = {
  afterEventId: number;
  /** Acting user open_id carried in create/execute session metadata. */
  actorUserId?: string;
  /** Lark chat type (`p2p` or `group`). */
  chatType?: "p2p" | "group";
  /** Human-readable chat name carried as `lark_conversation_name` for principal display naming. */
  conversationName?: string;
  /** Prior thread messages included in the execute turn's codex input lines. */
  executeContextMessages?: LarkbotApiMessage[];
  executionId?: string;
  executeMessage?: LarkbotApiMessage;
  /** Explicit harness override (`--claude`, `--codex`, etc.); undefined uses default_harness_type. */
  harnessType?: string;
  messages: LarkbotApiMessage[];
  model?: string;
  onEventId(eventId: number): void;
  personaId?: string;
  provider?: string;
  reasoning?: string;
  threadId: string;
  trace?: LarkbotTrace;
};
