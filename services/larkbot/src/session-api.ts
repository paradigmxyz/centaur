import type { RustSessionStreamEvent } from "@centaur/harness-events";
import { isRetryableCodexErrorNotification } from "@centaur/rendering";
import type { Adapter, Attachment, Message } from "chat";
import { extractLarkMessageMeta, parseLarkThreadKey } from "./lark-allowlist";
import type {
  ForwardSessionInput,
  JsonObject,
  JsonValue,
  LarkbotApiAttachment,
  LarkbotApiMessage,
  LarkbotAppendMessagesRequest,
  LarkbotCreateSessionRequest,
  LarkbotExecuteSessionRequest,
  LarkbotExecuteSessionResponse,
  LarkbotOptions,
  LarkbotRendererSource,
  LarkbotSessionMessage,
  LarkChannelLike,
  LarkResourceDescriptor,
} from "./types";
import {
  elapsedMs,
  errorMessage,
  isJsonObject,
  noopLogger,
  nowMs,
  stringValue,
  toAsyncIterable,
  traceLog,
} from "./utils";

/** Default maximum size for a single downloaded/inlined Lark attachment (25 MB). */
export const DEFAULT_MAX_ATTACHMENT_BYTES = 25 * 1024 * 1024;

/** Maximum page size fetched when backfilling a Lark reply thread's initial context. */
const INITIAL_CONTEXT_PAGE_LIMIT = 50;

/**
 * Largest JSON codex input line emitted inline. Larger attachments are streamed
 * ahead of the user message as `attachment.chunk` lines (mirrors slackbotv2/discordbot).
 */
const MAX_CODEX_INPUT_LINE_CHARS = 900 * 1024;
const STAGED_ATTACHMENT_CHUNK_CHARS = 700 * 1024;

export class SessionApiError extends Error {
  readonly action: string;
  readonly body: string;
  readonly retryable: boolean;
  readonly status: number;
  readonly statusText: string;

  constructor(input: {
    action: string;
    body: string;
    retryable: boolean;
    status: number;
    statusText: string;
  }) {
    // Keep internal api-rs error bodies out of user-facing messages.
    super(
      `Centaur session ${input.action} failed: ${input.status} ${input.statusText}`,
    );
    this.name = "SessionApiError";
    this.action = input.action;
    this.body = input.body;
    this.retryable = input.retryable;
    this.status = input.status;
    this.statusText = input.statusText;
  }
}

export function isRetryableSessionApiError(error: unknown): boolean {
  if (error instanceof SessionApiError) return error.retryable;
  if (!(error instanceof Error)) return false;
  return error.name === "AbortError" || error.name === "TypeError";
}

type ForwardSessionApiCallbacks = {
  onMessagesAppended?(): Promise<void>;
};

type ContextFetchThread = {
  id: string;
  adapter: Pick<Adapter, "fetchMessages"> & {
    fetchMessage?: Adapter["fetchMessage"];
  };
};

/**
 * Collect initial thread context for a Lark session.
 *
 * Unlike Discord (where a thread is its own channel), `LarkAdapter.fetchMessages`
 * lists messages for the entire chat (`oc_*`). We therefore:
 * - skip history fetching altogether when `currentMessage` is itself the thread root;
 * - otherwise fetch a single bounded recent page, filter strictly to messages
 *   belonging to `rootId`, backfill the root message if it predates the page,
 *   and gracefully fall back to `[currentMessage]` if history scopes are absent.
 */
export async function collectInitialContext(
  thread: ContextFetchThread,
  currentMessage: Message,
  options: LarkbotOptions,
  channel?: LarkChannelLike | null,
  serializedCurrentMessage?: LarkbotApiMessage,
): Promise<LarkbotApiMessage[]> {
  const serializeCurrent = async (): Promise<LarkbotApiMessage> =>
    serializedCurrentMessage ??
    serializeMessage(currentMessage, options, channel);
  const { rootId } = parseLarkThreadKey(thread.id);
  if (!rootId || rootId === currentMessage.id) {
    return [await serializeCurrent()];
  }

  const logger = options.logger ?? noopLogger;
  let threadMessages: Message[] = [];
  try {
    const page = await thread.adapter.fetchMessages(thread.id, {
      direction: "backward",
      limit: INITIAL_CONTEXT_PAGE_LIMIT,
    });
    threadMessages = page.messages.filter(
      (item) => deriveMessageRootId(item) === rootId,
    );
  } catch (error) {
    logger.warn("larkbot_context_history_fetch_failed", {
      error: errorMessage(error),
      thread_id: thread.id,
    });
    return [await serializeCurrent()];
  }

  if (
    !threadMessages.some((item) => item.id === rootId) &&
    typeof thread.adapter.fetchMessage === "function"
  ) {
    try {
      const rootMessage = await thread.adapter.fetchMessage(thread.id, rootId);
      if (rootMessage) {
        threadMessages.push(rootMessage);
      }
    } catch (error) {
      logger.debug("larkbot_context_root_fetch_failed", {
        error: errorMessage(error),
        root_id: rootId,
        thread_id: thread.id,
      });
    }
  }

  const byId = new Map<string, Message>();
  for (const item of threadMessages) {
    byId.set(item.id, item);
  }
  byId.set(currentMessage.id, currentMessage);

  const ordered = Array.from(byId.values()).sort(
    (a, b) => a.metadata.dateSent.getTime() - b.metadata.dateSent.getTime(),
  );

  const serialized: LarkbotApiMessage[] = [];
  for (const item of ordered) {
    if (item.id === currentMessage.id && serializedCurrentMessage) {
      serialized.push(serializedCurrentMessage);
      continue;
    }
    serialized.push(await serializeMessage(item, options, channel));
  }
  return serialized;
}

function deriveMessageRootId(message: Message): string {
  const meta = extractLarkMessageMeta(message);
  return meta.rootId ?? message.id;
}

export function isContentlessApiMessage(message: LarkbotApiMessage): boolean {
  return message.text.trim() === "" && message.attachments.length === 0;
}

export async function serializeMessage(
  message: Message,
  options: Pick<LarkbotOptions, "downloadAttachments" | "maxAttachmentBytes"> = {},
  channel?: LarkChannelLike | null,
): Promise<LarkbotApiMessage> {
  const maxBytes = options.maxAttachmentBytes ?? DEFAULT_MAX_ATTACHMENT_BYTES;
  const attachments: LarkbotApiAttachment[] = [];

  for (const attachment of message.attachments) {
    attachments.push(await serializeAttachment(attachment, maxBytes));
  }

  // `@larksuite/vercel-chat-adapter` leaves `message.attachments` empty and keeps
  // received file/image descriptors in `message.raw.resources`.
  if (attachments.length === 0) {
    const meta = extractLarkMessageMeta(message);
    for (const resource of meta.resources) {
      if (resource.type === "sticker") continue;
      attachments.push(
        await serializeLarkResource(message.id, resource, {
          channel,
          download: options.downloadAttachments !== false,
          maxBytes,
        }),
      );
    }
  }

  return {
    attachments,
    author: {
      fullName: message.author.fullName,
      isBot: message.author.isBot,
      isMe: message.author.isMe,
      userId: message.author.userId,
      userName: message.author.userName,
    },
    id: message.id,
    isMention: message.isMention === true,
    raw: message.raw,
    text: message.text,
    threadId: message.threadId,
    timestamp: message.metadata.dateSent.toISOString(),
  };
}

async function serializeLarkResource(
  messageId: string,
  resource: LarkResourceDescriptor,
  input: {
    channel?: LarkChannelLike | null;
    download: boolean;
    maxBytes: number;
  },
): Promise<LarkbotApiAttachment> {
  const attachmentType: Attachment["type"] =
    resource.type === "image"
      ? "image"
      : resource.type === "audio"
        ? "audio"
        : resource.type === "video"
          ? "video"
          : "file";
  const serialized: LarkbotApiAttachment = {
    fetchMetadata: { fileKey: resource.fileKey, messageId },
    name: resource.fileName ?? resource.fileKey,
    type: attachmentType,
  };

  if (!input.download || !input.channel?.downloadResourceWithMeta) {
    return serialized;
  }

  try {
    const resourceKind = resource.type === "image" ? "image" : "file";
    const { buffer, contentType } = await input.channel.downloadResourceWithMeta(
      messageId,
      resource.fileKey,
      resourceKind,
    );
    serialized.size = buffer.length;
    serialized.mimeType =
      contentType ?? defaultMimeForResource(resource.type);
    if (buffer.length > input.maxBytes) {
      serialized.fetchError = attachmentTooLargeError(
        buffer.length,
        input.maxBytes,
      );
      return serialized;
    }
    serialized.dataBase64 = buffer.toString("base64");
  } catch (error) {
    serialized.fetchError = errorMessage(error);
  }

  return serialized;
}

function defaultMimeForResource(type: LarkResourceDescriptor["type"]): string {
  switch (type) {
    case "image":
      return "image/png";
    case "audio":
      return "audio/ogg";
    case "video":
      return "video/mp4";
    default:
      return "application/octet-stream";
  }
}

export async function serializeAttachment(
  attachment: Attachment,
  maxBytes = DEFAULT_MAX_ATTACHMENT_BYTES,
): Promise<LarkbotApiAttachment> {
  const serialized: LarkbotApiAttachment = {
    fetchMetadata: attachment.fetchMetadata,
    height: attachment.height,
    mimeType: attachment.mimeType,
    name: attachment.name,
    size: attachment.size,
    type: attachment.type,
    url: attachment.url,
    width: attachment.width,
  };

  if (typeof attachment.size === "number" && attachment.size > maxBytes) {
    serialized.fetchError = attachmentTooLargeError(attachment.size, maxBytes);
    return serialized;
  }

  try {
    const data = attachment.data ?? (await attachment.fetchData?.());
    if (data) {
      const byteLength = Buffer.isBuffer(data) ? data.length : data.size;
      if (byteLength > maxBytes) {
        serialized.fetchError = attachmentTooLargeError(byteLength, maxBytes);
        return serialized;
      }
      serialized.dataBase64 = await bytesToBase64(data);
    }
  } catch (error) {
    serialized.fetchError = errorMessage(error);
  }

  return serialized;
}

function attachmentTooLargeError(bytes: number, maxBytes: number): string {
  return `attachment too large to inline (${bytes} bytes > ${maxBytes} byte limit)`;
}

async function bytesToBase64(data: Buffer | Blob): Promise<string> {
  if (Buffer.isBuffer(data)) return data.toString("base64");
  const bytes = await data.arrayBuffer();
  return Buffer.from(bytes).toString("base64");
}

export async function forwardToSessionApi(
  options: LarkbotOptions,
  input: ForwardSessionInput,
  callbacks: ForwardSessionApiCallbacks = {},
): Promise<void> {
  const createStartedAtMs = nowMs();
  await createSession(options, input);
  traceLog(options, "larkbot_session_create_complete", input.trace, {
    phase_ms: elapsedMs(createStartedAtMs),
  });
  if (input.messages.length > 0) {
    const appendStartedAtMs = nowMs();
    await appendSessionMessages(options, input.threadId, input.messages);
    traceLog(options, "larkbot_session_append_complete", input.trace, {
      message_count: input.messages.length,
      phase_ms: elapsedMs(appendStartedAtMs),
    });
    await callbacks.onMessagesAppended?.();
  } else {
    traceLog(options, "larkbot_session_append_skipped", input.trace, {
      message_count: 0,
    });
  }
}

/** Execute the session turn on its own (idempotent via `idempotency_key`). */
export async function executeSessionTurn(
  options: LarkbotOptions,
  input: ForwardSessionInput,
): Promise<LarkbotExecuteSessionResponse | null> {
  if (!input.executeMessage) return null;
  const executeStartedAtMs = nowMs();
  const execution = await executeSession(
    options,
    input.threadId,
    input.executeMessage,
  );
  traceLog(options, "larkbot_session_execute_complete", input.trace, {
    execution_id: execution.execution_id,
    phase_ms: elapsedMs(executeStartedAtMs),
  });
  return execution;
}

export async function openSessionEventStream(
  options: LarkbotOptions,
  input: Pick<
    ForwardSessionInput,
    "afterEventId" | "executionId" | "onEventId" | "threadId" | "trace"
  >,
): Promise<AsyncIterable<LarkbotRendererSource>> {
  const streamStartedAtMs = nowMs();
  const stream = await streamSessionNotifications(
    options,
    input.threadId,
    input.afterEventId,
    input.executionId,
    input.onEventId,
  );
  traceLog(options, "larkbot_session_events_opened", input.trace, {
    after_event_id: input.afterEventId,
    execution_id: input.executionId,
    phase_ms: elapsedMs(streamStartedAtMs),
  });
  return stream;
}

/** Prime the renderer's task state so answer deltas stream without pre-stream grace delay. */
export function startingStreamNotification(threadId: string): JsonObject {
  return {
    method: "item/started",
    params: {
      threadId,
      turnId: "larkbot-starting-turn",
      startedAtMs: Date.now(),
      item: {
        id: "larkbot-starting",
        memoryCitation: null,
        phase: "commentary",
        text: "",
        type: "agentMessage",
      },
    },
  };
}

export function sessionStreamError(error: unknown): RustSessionStreamEvent {
  return {
    data: { error: error instanceof Error ? error.message : String(error) },
    event: "session.stream_error",
    eventKind: "session.stream_error",
  };
}

async function createSession(
  options: LarkbotOptions,
  input: Pick<
    ForwardSessionInput,
    "actorUserId" | "chatType" | "conversationName" | "threadId"
  >,
): Promise<void> {
  const fetchFn = options.fetch ?? fetch;
  const name = input.conversationName?.trim();
  const { chatId } = parseLarkThreadKey(input.threadId);
  const body: LarkbotCreateSessionRequest = {
    harness_type: "codex",
    metadata: {
      source: "larkbot",
      platform: "lark",
      thread_id: input.threadId,
      ...(chatId ? { lark_chat_id: chatId } : {}),
      ...(input.chatType ? { lark_chat_type: input.chatType } : {}),
      ...(input.actorUserId ? { user_id: input.actorUserId } : {}),
      ...(name ? { lark_conversation_name: name } : {}),
    },
  };
  const response = await fetchFn(apiSessionUrl(options.apiUrl, input.threadId), {
    method: "POST",
    headers: apiHeaders(options),
    body: JSON.stringify(body),
  });
  await ensureApiOk(response, "create session", options);
}

async function appendSessionMessages(
  options: LarkbotOptions,
  threadId: string,
  messages: LarkbotApiMessage[],
): Promise<void> {
  const fetchFn = options.fetch ?? fetch;
  const body: LarkbotAppendMessagesRequest = {
    messages: messages.map(toSessionMessage),
  };
  const response = await fetchFn(
    apiSessionUrl(options.apiUrl, threadId, "messages"),
    {
      method: "POST",
      headers: apiHeaders(options),
      body: JSON.stringify(body),
    },
  );
  await ensureApiOk(response, "append session messages", options);
}

async function executeSession(
  options: LarkbotOptions,
  threadId: string,
  message: LarkbotApiMessage,
): Promise<LarkbotExecuteSessionResponse> {
  const fetchFn = options.fetch ?? fetch;
  const body: LarkbotExecuteSessionRequest = {
    idempotency_key: message.id,
    metadata: sessionMetadata(message, { action: "execute" }),
    input_lines: toCodexInputLines(message, threadId),
    ...(options.idleTimeoutMs === undefined
      ? {}
      : { idle_timeout_ms: options.idleTimeoutMs }),
    ...(options.maxDurationMs === undefined
      ? {}
      : { max_duration_ms: options.maxDurationMs }),
  };
  const response = await fetchFn(
    apiSessionUrl(options.apiUrl, threadId, "execute"),
    {
      method: "POST",
      headers: apiHeaders(options),
      body: JSON.stringify(body),
    },
  );
  await ensureApiOk(response, "execute session", options);
  return (await response.json()) as LarkbotExecuteSessionResponse;
}

async function ensureApiOk(
  response: Response,
  action: string,
  options: LarkbotOptions,
): Promise<void> {
  if (response.ok) return;
  let body = "";
  try {
    body = await response.text();
  } catch {
    body = "";
  }
  if (body) {
    (options.logger ?? noopLogger).warn("larkbot_session_api_error", {
      action,
      status: response.status,
      status_text: response.statusText,
      body,
    });
  }
  throw new SessionApiError({
    action,
    body,
    retryable: isRetryableApiStatus(response.status),
    status: response.status,
    statusText: response.statusText,
  });
}

function isRetryableApiStatus(status: number): boolean {
  return status === 408 || status === 425 || status === 429 || status >= 500;
}

async function streamSessionNotifications(
  options: LarkbotOptions,
  threadId: string,
  afterEventId: number,
  executionId: string | undefined,
  onEventId: (eventId: number) => void,
): Promise<AsyncIterable<LarkbotRendererSource>> {
  const fetchFn = options.fetch ?? fetch;
  const url = new URL(apiSessionUrl(options.apiUrl, threadId, "events"));
  url.searchParams.set("after_event_id", String(afterEventId));
  if (executionId) url.searchParams.set("execution_id", executionId);
  const response = await fetchFn(url.toString(), {
    method: "GET",
    headers: apiHeaders(options, false),
  });
  await ensureApiOk(response, "stream events", options);
  if (!response.body) return toAsyncIterable([]);
  return parseSessionEventStream(response.body, onEventId);
}

function apiSessionUrl(
  apiUrl: string,
  threadId: string,
  suffix?: "messages" | "execute" | "events",
): string {
  const path = `/api/session/${encodeURIComponent(threadId)}${suffix ? `/${suffix}` : ""}`;
  return new URL(path, ensureTrailingSlash(apiUrl)).toString();
}

function ensureTrailingSlash(value: string): string {
  return value.endsWith("/") ? value : `${value}/`;
}

function apiHeaders(options: LarkbotOptions, jsonBody = true): HeadersInit {
  const apiKey = options.apiKey ?? process.env.LARKBOT_API_KEY;
  return {
    ...(jsonBody ? { "content-type": "application/json" } : {}),
    ...(apiKey ? { authorization: `Bearer ${apiKey}` } : {}),
  };
}

function toSessionMessage(message: LarkbotApiMessage): LarkbotSessionMessage {
  return {
    client_message_id: message.id,
    role: message.author.isMe ? "assistant" : "user",
    parts: sessionMessageParts(message),
    metadata: sessionMetadata(message),
  };
}

function sessionMessageParts(message: LarkbotApiMessage): JsonValue[] {
  const parts: JsonValue[] = [];
  if (message.text.trim()) {
    parts.push({ type: "text", text: message.text });
  }
  for (const attachment of message.attachments) {
    parts.push(sessionAttachmentPart(attachment));
  }
  return parts.length > 0 ? parts : [{ type: "text", text: "" }];
}

function sessionAttachmentPart(attachment: LarkbotApiAttachment): JsonObject {
  const part: JsonObject = {
    ...attachment,
    attachment_type: attachment.type,
    type: "attachment",
  };
  if (
    typeof attachment.dataBase64 === "string" &&
    attachment.dataBase64.length > MAX_CODEX_INPUT_LINE_CHARS
  ) {
    delete part.dataBase64;
    part.dataBase64Omitted = `${attachment.dataBase64.length} base64 chars omitted from stored session message`;
  }
  return part;
}

function sessionMetadata(
  message: LarkbotApiMessage,
  extra: JsonObject = {},
): JsonObject {
  return {
    source: "larkbot",
    platform: "lark",
    message_id: message.id,
    thread_id: message.threadId,
    is_mention: message.isMention,
    timestamp: message.timestamp,
    user_id: message.author.userId,
    user_name: message.author.userName,
    ...extra,
  };
}

/**
 * Build codex input lines for an execute turn, staging large attachments as
 * `attachment.chunk` lines so no single JSON line exceeds `MAX_CODEX_INPUT_LINE_CHARS`.
 */
export function toCodexInputLines(
  message: LarkbotApiMessage,
  threadId: string,
): string[] {
  const staged = new Map<LarkbotApiAttachment, string>();
  const lines: string[] = [];
  for (const attachment of message.attachments) {
    if (!attachment.dataBase64) continue;
    const inlineLine = toCodexInputLineWithStaged(message, threadId, staged);
    if (
      inlineLine.length <= MAX_CODEX_INPUT_LINE_CHARS &&
      attachment.dataBase64.length <= MAX_CODEX_INPUT_LINE_CHARS
    ) {
      continue;
    }
    const stagedAttachmentId = `att-${message.id}-${staged.size + 1}`;
    staged.set(attachment, stagedAttachmentId);
    lines.push(...stagedAttachmentInputLines(attachment, stagedAttachmentId));
  }
  lines.push(toCodexInputLineWithStaged(message, threadId, staged));
  return lines;
}

function toCodexInputLineWithStaged(
  message: LarkbotApiMessage,
  threadId: string,
  staged: Map<LarkbotApiAttachment, string>,
): string {
  return JSON.stringify({
    type: "user",
    thread_key: threadId,
    trace_metadata: sessionMetadata(message, { action: "execute" }),
    message: {
      role: "user",
      content: codexInputContent(message, staged),
    },
  });
}

function stagedAttachmentInputLines(
  attachment: LarkbotApiAttachment,
  stagedAttachmentId: string,
): string[] {
  const dataBase64 = attachment.dataBase64;
  if (!dataBase64) return [];
  const lines: string[] = [];
  const chunkSize =
    STAGED_ATTACHMENT_CHUNK_CHARS - (STAGED_ATTACHMENT_CHUNK_CHARS % 4);
  for (
    let offset = 0, index = 0;
    offset < dataBase64.length;
    offset += chunkSize, index += 1
  ) {
    const chunk = dataBase64.slice(offset, offset + chunkSize);
    lines.push(
      JSON.stringify({
        type: "attachment.chunk",
        attachmentId: stagedAttachmentId,
        name: attachment.name,
        mimeType: attachment.mimeType,
        attachmentType: attachment.type,
        chunkIndex: index,
        final: offset + chunkSize >= dataBase64.length,
        dataBase64: chunk,
      }),
    );
  }
  return lines;
}

function codexInputContent(
  message: LarkbotApiMessage,
  staged: Map<LarkbotApiAttachment, string> = new Map(),
): JsonValue[] {
  const content: JsonValue[] = [];
  if (message.text.trim()) {
    content.push({ type: "text", text: message.text });
  }
  for (const attachment of message.attachments) {
    content.push(codexAttachmentInput(attachment, staged.get(attachment)));
  }
  return content.length > 0 ? content : [{ type: "text", text: "continue" }];
}

export function codexAttachmentInput(
  attachment: LarkbotApiAttachment,
  stagedAttachmentId?: string,
): JsonValue {
  if (stagedAttachmentId) {
    return {
      type: "attachment",
      attachment_type: attachment.type,
      stagedAttachmentId,
      name: attachment.name,
      mimeType: attachment.mimeType,
      size: attachment.size,
    };
  }
  const dataUrl =
    attachment.dataBase64 && attachment.mimeType
      ? `data:${attachment.mimeType};base64,${attachment.dataBase64}`
      : undefined;
  if (attachment.type === "image" && (dataUrl || attachment.url)) {
    return {
      type: "image",
      url: dataUrl ?? attachment.url,
      detail: "auto",
      name: attachment.name,
    };
  }
  if (attachment.dataBase64) {
    return {
      type: "attachment",
      attachment_type: attachment.type,
      dataBase64: attachment.dataBase64,
      mimeType: attachment.mimeType,
      name: attachment.name,
      size: attachment.size,
    };
  }
  return {
    type: "text",
    text: attachmentDescription(attachment),
  };
}

function attachmentDescription(attachment: LarkbotApiAttachment): string {
  const fields = [
    `name=${attachment.name ?? "attachment"}`,
    `type=${attachment.type}`,
    attachment.mimeType ? `mime=${attachment.mimeType}` : undefined,
    attachment.url ? `url=${attachment.url}` : undefined,
    attachment.dataBase64Omitted
      ? `content=${attachment.dataBase64Omitted}`
      : undefined,
    attachment.fetchError ? `fetch_error=${attachment.fetchError}` : undefined,
  ].filter(Boolean);
  return `[Lark attachment: ${fields.join(" ")}]`;
}

type ParsedSessionEvent = {
  data: string;
  event?: string;
  id?: number;
};

async function* parseSessionEventStream(
  stream: ReadableStream<Uint8Array>,
  onEventId: (eventId: number) => void,
): AsyncIterable<LarkbotRendererSource> {
  for await (const event of parseSseEvents(stream)) {
    if (typeof event.id === "number") onEventId(event.id);
    if (event.event === "session.output.line") {
      yield {
        data: event.data,
        event: event.event,
        eventId: event.id,
        eventKind: event.event,
      } satisfies RustSessionStreamEvent;
      if (isTerminalCodexOutputLine(event.data)) return;
      continue;
    }
    if (event.event === "session.activity_summary") {
      yield {
        data: sessionEventData(event),
        event: event.event,
        eventId: event.id,
        eventKind: event.event,
      } satisfies RustSessionStreamEvent;
      continue;
    }
    if (
      event.event === "session.execution_failed" ||
      event.event === "session.stream_error"
    ) {
      yield {
        data: { error: sessionErrorMessage(event) },
        event: event.event,
        eventId: event.id,
        eventKind: event.event,
      } satisfies RustSessionStreamEvent;
      return;
    }
    if (event.event === "session.execution_cancelled") {
      yield {
        data: { error: sessionErrorMessage(event, "Execution cancelled") },
        event: event.event,
        eventId: event.id,
        eventKind: event.event,
      } satisfies RustSessionStreamEvent;
      return;
    }
    if (event.event === "session.execution_completed") {
      yield {
        data: sessionEventData(event),
        event: event.event,
        eventId: event.id,
        eventKind: event.event,
      } satisfies RustSessionStreamEvent;
      return;
    }
  }
}

async function* parseSseEvents(
  stream: ReadableStream<Uint8Array>,
): AsyncIterable<ParsedSessionEvent> {
  const reader = stream.getReader();
  const decoder = new TextDecoder();
  let buffer = "";
  let eventName: string | undefined;
  let eventId: number | undefined;
  let data: string[] = [];

  try {
    while (true) {
      const { done, value } = await reader.read();
      if (done) break;
      buffer += decoder.decode(value, { stream: true });
      const lines = buffer.split(/\r?\n/);
      buffer = lines.pop() ?? "";

      for (const line of lines) {
        const emitted = parseSseLine(line, { data, eventId, eventName });
        data = emitted.state.data;
        eventId = emitted.state.eventId;
        eventName = emitted.state.eventName;
        if (emitted.event) yield emitted.event;
      }
    }

    buffer += decoder.decode();
    if (buffer) {
      const emitted = parseSseLine(buffer, { data, eventId, eventName });
      data = emitted.state.data;
      eventId = emitted.state.eventId;
      eventName = emitted.state.eventName;
      if (emitted.event) yield emitted.event;
    }
    if (data.length > 0) {
      yield { data: data.join("\n"), event: eventName, id: eventId };
    }
  } finally {
    await reader.cancel().catch(() => undefined);
    reader.releaseLock();
  }
}

function parseSseLine(
  line: string,
  state: {
    data: string[];
    eventId?: number;
    eventName?: string;
  },
): {
  event?: ParsedSessionEvent;
  state: { data: string[]; eventId?: number; eventName?: string };
} {
  if (!line.trim()) {
    const event =
      state.data.length > 0
        ? {
            data: state.data.join("\n"),
            event: state.eventName,
            id: state.eventId,
          }
        : undefined;
    return { event, state: { data: [] } };
  }
  if (line.startsWith(":")) return { state };

  const separator = line.indexOf(":");
  const field = separator >= 0 ? line.slice(0, separator) : line;
  const value =
    separator >= 0 ? line.slice(separator + 1).replace(/^ /, "") : "";
  if (field === "event") return { state: { ...state, eventName: value } };
  if (field === "id") {
    const id = Number.parseInt(value, 10);
    return {
      state: { ...state, eventId: Number.isFinite(id) ? id : undefined },
    };
  }
  if (field === "data" && value !== "[DONE]") {
    return { state: { ...state, data: [...state.data, value] } };
  }

  return { state };
}

function isTerminalCodexOutputLine(line: string): boolean {
  let payload: unknown;
  try {
    payload = JSON.parse(line);
  } catch {
    return false;
  }
  if (!isJsonObject(payload)) return false;
  if (isRetryableCodexErrorNotification(payload)) return false;

  return (
    payload.type === "turn.completed" ||
    payload.type === "turn.failed" ||
    payload.type === "turn.done" ||
    payload.method === "error" ||
    payload.method === "turn/completed"
  );
}

function sessionEventData(event: ParsedSessionEvent): unknown {
  try {
    return JSON.parse(event.data);
  } catch {
    return event.data;
  }
}

function sessionErrorMessage(
  event: ParsedSessionEvent,
  fallback?: string,
): string {
  let message = fallback ?? `${event.event ?? "session error"}`;
  try {
    const payload = JSON.parse(event.data);
    if (isJsonObject(payload)) {
      message =
        stringValue(payload.error) ?? stringValue(payload.message) ?? message;
    }
  } catch {
    if (event.data.trim()) message = event.data.trim();
  }
  return message;
}
