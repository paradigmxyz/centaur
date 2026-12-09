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
  harness_type: string;
  metadata: JsonObject;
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
  id?: string;
  key?: string;
  name?: string;
};

export type LarkRawMessageItem = {
  body?: { content?: string };
  chat_id?: string;
  create_time?: string;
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
    };
  };
};

/** Minimal channel surface used for resource downloads, history inspection, CardKit progress updates, and WebSocket liveness hooks. */
export type LarkChannelLike = {
  botIdentity?: { openId?: string };
  rawClient?: LarkRawClientLike;
  on?(event: "reconnecting", handler: () => void): (() => void) | void;
  on?(event: "reconnected", handler: () => void): (() => void) | void;
  on?(event: "error", handler: (error: unknown) => void): (() => void) | void;
  createCard?(cardJson: Record<string, unknown>): Promise<{ cardId: string }>;
  send?(
    to: string,
    input: { cardId: string },
    opts?: { replyTo?: string; replyInThread?: boolean },
  ): Promise<{ messageId: string }>;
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

export type LarkbotOptions = {
  /** TTL after which a persisted `activeExecution` flag is treated as stale. */
  activeExecutionTtlMs?: number;
  apiKey?: string;
  apiUrl: string;
  appId: string;
  appSecret: string;
  /** Test hook forwarded to `createLarkAdapter` to inject a fake channel. */
  channelFactory?: LarkAdapterConfig["channelFactory"];
  /** Comma/space-separated Lark group `chat_id`s (`oc_*`). Empty denies all group chats. */
  chatAllowlist?: readonly string[];
  /** Comma/space-separated Lark user `open_id`s (`ou_*`) permitted to DM the bot. Empty denies DMs. */
  dmAllowlist?: readonly string[];
  /** Open-platform domain: `"lark"`, `"feishu"`, or an `http(s)://` origin. */
  domain?: string;
  /** Download received message resources into base64 attachments. Defaults to true. */
  downloadAttachments?: boolean;
  fetch?: LarkbotFetch;
  idleTimeoutMs?: number;
  /** Liveness probe for `/health`; reflects the WebSocket connection state. */
  isGatewayActive?: () => boolean;
  logger?: Logger;
  mapper?: CodexAppServerToChatStreamOptions;
  /** Maximum bytes allowed for a single downloaded/inlined attachment. */
  maxAttachmentBytes?: number;
  /** Per-chat cap on concurrently executing runs. Defaults to 3. */
  maxConcurrentExecutionsPerChat?: number;
  maxDurationMs?: number;
  postgresUrl?: string;
  recoverRenderObligationsOnStart?: boolean;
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
};

export type Larkbot = {
  app: Hono;
  chat: Chat;
  adapter: LarkAdapter;
  /** Connect the state adapter with backoff before `chat.initialize()`. */
  connectState(): Promise<void>;
  /** Kick off background recovery of persisted render obligations. */
  startRenderObligationRecovery(): void;
};

export type LarkbotThreadState = {
  activeExecution?: boolean;
  /** Epoch ms when `activeExecution` was last confirmed; cleared with the flag. */
  activeExecutionStartedAt?: number | null;
  executedMessageIds?: string[];
  forwardedMessageIds?: string[];
  historyForwarded?: boolean;
  lastEventId?: number;
  /** Non-mention messages appended since the last executed turn, replayed on the next execute turn. */
  pendingContextMessages?: LarkbotApiMessage[];
  renderObligation?: LarkbotRenderObligation | null;
};

export type LarkbotRenderObligation = {
  afterEventId: number;
  executionId: string;
  message: LarkbotApiMessage;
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
  messages: LarkbotApiMessage[];
  onEventId(eventId: number): void;
  threadId: string;
  trace?: LarkbotTrace;
};
