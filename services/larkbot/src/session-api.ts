import type { RustSessionStreamEvent } from "@centaur/harness-events";
import { isRetryableCodexErrorNotification } from "@centaur/rendering";
import type { Adapter, Attachment, Logger, Message } from "chat";
import { extractLarkMessageMeta, parseLarkThreadKey } from "./lark-allowlist";
import type {
  ForwardSessionInput,
  JsonObject,
  JsonValue,
  LarkbotApiAttachment,
  LarkbotApiMessage,
  LarkbotAppendMessagesRequest,
  LarkbotAppendSteering,
  LarkbotCreateSessionRequest,
  LarkbotExecuteSessionRequest,
  LarkbotExecuteSessionResponse,
  LarkbotFetch,
  LarkbotInterruptSessionResponse,
  LarkbotOptions,
  LarkbotRendererSource,
  LarkbotSessionMessage,
  LarkChannelLike,
  LarkRawMessageItem,
  LarkRawMessageMention,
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

/** Default timeout for Centaur session API HTTP calls and opening SSE headers (30s). */
export const DEFAULT_SESSION_API_TIMEOUT_MS = 30_000;

/** Maximum sub-messages expanded from a Lark `merge_forward` bundle. */
const MAX_MERGE_FORWARD_ITEMS = 50;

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
  onMessagesAppended?(result: { steering?: LarkbotAppendSteering }): Promise<void>;
};

const APPEND_STEERING_STATUSES = new Set([
  "delivered",
  "delivery_unknown",
  "no_active_execution",
  "not_delivered",
]);

type ContextFetchThread = {
  id: string;
  adapter: Pick<Adapter, "fetchMessages"> & {
    fetchMessage?: Adapter["fetchMessage"];
  };
};

const PLACEHOLDER_INTERACTIVE_TEXT = "[interactive card]";

/**
 * Extract readable text from a Lark `interactive` card JSON string.
 *
 * Handles both the downgraded history-API card shape (`{ title, elements: [[{ tag: "text"|"a", text, href }]] }`)
 * returned by `im.v1.message.get`/`list` and native Card 1.0/2.0 payloads (`header.title`, `lark_md`, `markdown`, `fields`).
 */
export function extractLarkInteractiveCardText(rawContent: string): string {
  const trimmed = rawContent.trim();
  if (!trimmed) return "";
  let parsed: unknown;
  try {
    parsed = JSON.parse(trimmed);
  } catch {
    return "";
  }
  const lines: string[] = [];
  collectLarkCardLines(parsed, lines);
  const out: string[] = [];
  for (const line of lines) {
    const cleaned = line.trim();
    if (!cleaned) continue;
    if (out.length > 0 && out[out.length - 1] === cleaned) continue;
    out.push(cleaned);
  }
  return out.join("\n");
}

function collectLarkCardLines(node: unknown, lines: string[]): void {
  if (node == null || typeof node !== "object") return;
  if (Array.isArray(node)) {
    if (isInlineLarkElementRow(node)) {
      const rendered = node.map(renderInlineLarkElement).filter(Boolean).join("");
      if (rendered.trim()) lines.push(rendered.trim());
      return;
    }
    for (const child of node) {
      collectLarkCardLines(child, lines);
    }
    return;
  }

  const obj = node as Record<string, unknown>;
  const tag = typeof obj.tag === "string" ? obj.tag : undefined;
  if (
    tag === "plain_text" ||
    tag === "lark_md" ||
    tag === "markdown" ||
    tag === "md" ||
    tag === "text" ||
    tag === "a" ||
    tag === "at" ||
    tag === "img"
  ) {
    const inline = renderInlineLarkElement(obj);
    if (inline.trim()) lines.push(inline.trim());
    return;
  }

  if (typeof obj.title === "string" && obj.title.trim()) {
    lines.push(obj.title.trim());
  } else if (obj.title && typeof obj.title === "object") {
    collectLarkCardLines(obj.title, lines);
  }

  if (obj.header && typeof obj.header === "object") {
    const header = obj.header as Record<string, unknown>;
    if (header.title) collectLarkCardLines(header.title, lines);
    if (header.subtitle) collectLarkCardLines(header.subtitle, lines);
  }

  if (typeof obj.text === "string" && obj.text.trim()) {
    lines.push(obj.text.trim());
  } else if (obj.text && typeof obj.text === "object") {
    collectLarkCardLines(obj.text, lines);
  }

  if (obj.label) collectLarkCardLines(obj.label, lines);
  if (obj.body) collectLarkCardLines(obj.body, lines);
  if (Array.isArray(obj.elements)) collectLarkCardLines(obj.elements, lines);
  if (Array.isArray(obj.fields)) collectLarkCardLines(obj.fields, lines);
  if (Array.isArray(obj.columns)) collectLarkCardLines(obj.columns, lines);
  if (Array.isArray(obj.actions)) collectLarkCardLines(obj.actions, lines);
  if (Array.isArray(obj.content)) collectLarkCardLines(obj.content, lines);
}

function isInlineLarkElementRow(items: unknown[]): boolean {
  if (items.length === 0) return false;
  return items.every((item) => {
    if (!item || typeof item !== "object" || Array.isArray(item)) return false;
    const tag = (item as Record<string, unknown>).tag;
    return (
      tag === "text" ||
      tag === "a" ||
      tag === "at" ||
      tag === "img" ||
      tag === "media" ||
      tag === "emotion"
    );
  });
}

function renderInlineLarkElement(node: unknown): string {
  if (!node || typeof node !== "object") return "";
  const obj = node as Record<string, unknown>;
  const tag = typeof obj.tag === "string" ? obj.tag : undefined;
  if (tag === "a") {
    const text = stringValue(obj.text) ?? stringValue(obj.content);
    const href = stringValue(obj.href);
    if (text && href) return `[${text}](${href})`;
    return text ?? href ?? "";
  }
  if (tag === "at") {
    const name = stringValue(obj.user_name) ?? stringValue(obj.user_id);
    return name ? `@${name}` : "";
  }
  if (tag === "img") {
    const altObj =
      obj.alt && typeof obj.alt === "object"
        ? (obj.alt as Record<string, unknown>)
        : undefined;
    const alt = stringValue(altObj?.content) ?? stringValue(obj.image_key);
    return alt ? `[image: ${alt}]` : "[image]";
  }
  if (tag === "text") {
    return typeof obj.text === "string"
      ? obj.text
      : typeof obj.content === "string"
        ? obj.content
        : "";
  }
  if (tag === "plain_text" || tag === "lark_md" || tag === "markdown" || tag === "md") {
    return typeof obj.content === "string"
      ? obj.content
      : typeof obj.text === "string"
        ? obj.text
        : "";
  }
  return "";
}

/** Extract readable text from a raw Lark `im.v1.message` body (`text`, `interactive`, `post`, etc.). */
export function extractLarkRawMessageText(
  msgType: string | undefined,
  rawContent: string | undefined,
  mentions?: readonly LarkRawMessageMention[],
): string {
  const raw = rawContent?.trim();
  if (!raw) return "";
  if (msgType === "interactive") {
    return extractLarkInteractiveCardText(raw);
  }
  let parsed: unknown;
  try {
    parsed = JSON.parse(raw);
  } catch {
    return raw;
  }
  if (!parsed || typeof parsed !== "object") return raw;
  const obj = parsed as Record<string, unknown>;

  if (msgType === "text" && typeof obj.text === "string") {
    let text = obj.text;
    for (const mention of mentions ?? []) {
      if (mention.key && mention.name) {
        text = text.replaceAll(mention.key, `@${mention.name}`);
      }
    }
    return text.trim();
  }

  if (msgType === "post") {
    const localized =
      Array.isArray(obj.content) || typeof obj.title === "string"
        ? obj
        : Object.values(obj).find(
            (value) =>
              value &&
              typeof value === "object" &&
              (Array.isArray((value as Record<string, unknown>).content) ||
                typeof (value as Record<string, unknown>).title === "string"),
          );
    if (localized) {
      const lines: string[] = [];
      collectLarkCardLines(localized, lines);
      return lines.join("\n").trim();
    }
  }

  return extractLarkInteractiveCardText(raw);
}

function extractRawResources(
  msgType: string | undefined,
  rawContent: string | undefined,
): LarkResourceDescriptor[] {
  if (!rawContent) return [];
  let parsed: unknown;
  try {
    parsed = JSON.parse(rawContent);
  } catch {
    return [];
  }
  if (!parsed || typeof parsed !== "object") return [];
  const obj = parsed as Record<string, unknown>;
  if (msgType === "image") {
    const fileKey = stringValue(obj.image_key);
    return fileKey ? [{ type: "image", fileKey }] : [];
  }
  if (msgType === "file" || msgType === "audio" || msgType === "video") {
    const fileKey = stringValue(obj.file_key);
    return fileKey
      ? [{ type: msgType, fileKey, fileName: stringValue(obj.file_name) }]
      : [];
  }
  return [];
}

/**
 * Expand a Lark `merge_forward` message bundle returned by `im.v1.message.get`
 * into chronologically ordered readable lines (handling nested forwards).
 */
export function extractLarkMergeForwardText(
  items: readonly LarkRawMessageItem[],
  rootMessageId: string,
): string {
  const capped = items.slice(0, MAX_MERGE_FORWARD_ITEMS + 1);
  const childrenByParent = new Map<string, LarkRawMessageItem[]>();
  for (const item of capped) {
    if (!item.message_id) continue;
    if (item.message_id === rootMessageId && !item.upper_message_id) continue;
    const parentId = item.upper_message_id ?? rootMessageId;
    const list = childrenByParent.get(parentId) ?? [];
    list.push(item);
    childrenByParent.set(parentId, list);
  }
  for (const list of childrenByParent.values()) {
    list.sort(
      (a, b) =>
        Number.parseInt(String(a.create_time ?? "0"), 10) -
        Number.parseInt(String(b.create_time ?? "0"), 10),
    );
  }

  const renderTree = (
    parentId: string,
    visited: Set<string>,
  ): string => {
    const children = childrenByParent.get(parentId);
    if (!children || children.length === 0) return "";
    const parts: string[] = [];
    for (const child of children) {
      const childId = child.message_id ?? "";
      if (!childId || visited.has(childId)) continue;
      visited.add(childId);
      const author =
        stringValue(child.sender?.sender_name) ??
        stringValue(child.sender?.id) ??
        "unknown";
      const body =
        child.msg_type === "merge_forward"
          ? renderTree(childId, visited)
          : extractLarkRawMessageText(
              child.msg_type,
              child.body?.content,
              child.mentions,
            );
      if (!body.trim()) continue;
      parts.push(`${author}:\n${indentContextText(body.trim())}`);
    }
    return parts.join("\n");
  };

  const rendered = renderTree(rootMessageId, new Set([rootMessageId]));
  if (!rendered) return "";
  const suffix =
    items.length > MAX_MERGE_FORWARD_ITEMS + 1 ? "\n... (truncated)" : "";
  return `<forwarded_messages>\n${rendered}${suffix}\n</forwarded_messages>`;
}

async function serializeRawMessageItem(
  item: LarkRawMessageItem,
  threadId: string,
  options: LarkbotOptions,
  channel?: LarkChannelLike | null,
  subItems?: readonly LarkRawMessageItem[],
): Promise<LarkbotApiMessage> {
  const messageId = item.message_id ?? "";
  const resources = extractRawResources(item.msg_type, item.body?.content);
  const maxBytes = options.maxAttachmentBytes ?? DEFAULT_MAX_ATTACHMENT_BYTES;
  const attachments: LarkbotApiAttachment[] = [];
  for (const resource of resources) {
    attachments.push(
      await serializeLarkResource(messageId, resource, {
        channel,
        download: options.downloadAttachments !== false,
        maxBytes,
      }),
    );
  }
  const senderId = item.sender?.id ?? "";
  const isMe =
    Boolean(channel?.botIdentity?.openId && senderId === channel.botIdentity.openId) ||
    (item.sender?.id_type === "app_id" && senderId === options.appId);
  const senderType = item.sender?.sender_type;
  const isBot =
    isMe || senderType === "app" || senderType === "bot"
      ? true
      : senderType === "user"
        ? false
        : "unknown";
  const senderName =
    stringValue(item.sender?.sender_name) ??
    senderId ??
    (isBot === true ? "bot" : "user");
  const createMs = item.create_time
    ? Number.parseInt(String(item.create_time), 10)
    : 0;
  const timestamp = Number.isFinite(createMs) && createMs > 0
    ? new Date(createMs).toISOString()
    : new Date(0).toISOString();
  let text: string;
  if (item.msg_type === "merge_forward") {
    text =
      (subItems && subItems.length > 1
        ? extractLarkMergeForwardText(subItems, messageId)
        : undefined) ??
      (messageId
        ? await fetchRawMessageText(
            channel,
            messageId,
            options.logger ?? noopLogger,
          )
        : undefined) ??
      "";
  } else {
    text = extractLarkRawMessageText(
      item.msg_type,
      item.body?.content,
      item.mentions,
    );
  }
  return {
    attachments,
    author: {
      fullName: senderName,
      isBot,
      isMe,
      userId: senderId,
      userName: senderName,
    },
    id: messageId,
    isMention: false,
    raw: item,
    text,
    threadId,
    timestamp,
  };
}

async function fetchRawMessageText(
  channel: LarkChannelLike | null | undefined,
  messageId: string,
  logger: Logger,
): Promise<string | undefined> {
  const getMessage = channel?.rawClient?.im?.v1?.message?.get;
  if (typeof getMessage !== "function") return undefined;
  try {
    const res = await getMessage({ path: { message_id: messageId } });
    const items = res.data?.items ?? [];
    const item = items[0];
    if (!item) return undefined;
    if (item.msg_type === "merge_forward" && items.length > 1) {
      const merged = extractLarkMergeForwardText(items, messageId);
      if (merged) return merged;
    }
    const text = extractLarkRawMessageText(
      item.msg_type,
      item.body?.content,
      item.mentions,
    );
    return text || undefined;
  } catch (error) {
    logger.debug("larkbot_context_raw_message_fetch_failed", {
      error: errorMessage(error),
      message_id: messageId,
    });
    return undefined;
  }
}

/**
 * Collect initial thread context for a Lark session.
 *
 * - Skips history fetching when `currentMessage` is itself a standalone thread root.
 * - For Lark topic groups (`thread_id: omt_*`), prefers `im.v1.message.list` with
 *   `container_id_type: "thread"` so the root card and all replies are retrieved directly
 *   with raw `body.content` intact.
 * - Otherwise fetches a bounded chat page filtered to `rootId`, backfills missing root
 *   and direct-reply parent messages, and hydrates downgraded `interactive` card text via
 *   `im.v1.message.get` when the adapter collapsed a card into `"[interactive card]"`.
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
  const currentMeta = extractLarkMessageMeta(currentMessage);
  const effectiveRootId = rootId || currentMeta.rootId;
  const effectiveParentId = currentMeta.parentId;
  const larkThreadId = currentMeta.larkThreadId;
  const isStandaloneRoot =
    (!effectiveRootId || effectiveRootId === currentMessage.id) &&
    !effectiveParentId &&
    !larkThreadId;
  if (isStandaloneRoot) {
    return [await serializeCurrent()];
  }

  const logger = options.logger ?? noopLogger;
  const listMessages = channel?.rawClient?.im?.v1?.message?.list;
  if (larkThreadId && typeof listMessages === "function") {
    try {
      const res = await listMessages({
        params: {
          container_id: larkThreadId,
          container_id_type: "thread",
          page_size: INITIAL_CONTEXT_PAGE_LIMIT,
          sort_type: "ByCreateTimeDesc",
        },
      });
      const rawItems = (res.data?.items ?? []).filter(
        (item) => item.message_id && item.deleted !== true,
      );
      if (rawItems.length > 0) {
        const byId = new Map<string, LarkbotApiMessage>();
        const currentSerialized = await serializeCurrent();
        for (const item of rawItems) {
          const id = item.message_id!;
          if (id === currentMessage.id) {
            byId.set(id, currentSerialized);
          } else {
            byId.set(
              id,
              await serializeRawMessageItem(item, thread.id, options, channel),
            );
          }
        }
        byId.set(currentMessage.id, currentSerialized);
        // If a long topic exceeded page_size or Lark omitted the root card from
        // the thread container listing, backfill root/parent via message.get.
        const getMessage = channel?.rawClient?.im?.v1?.message?.get;
        if (typeof getMessage === "function") {
          for (const targetId of new Set(
            [effectiveRootId, effectiveParentId].filter(
              (id): id is string => typeof id === "string" && id.length > 0 && !byId.has(id),
            ),
          )) {
            try {
              const single = await getMessage({ path: { message_id: targetId } });
              const rawItemsList = single.data?.items ?? [];
              const rawItem = rawItemsList[0];
              if (rawItem?.message_id) {
                byId.set(
                  rawItem.message_id,
                  await serializeRawMessageItem(
                    rawItem,
                    thread.id,
                    options,
                    channel,
                    rawItemsList,
                  ),
                );
              }
            } catch (error) {
              logger.debug("larkbot_context_raw_root_fetch_failed", {
                error: errorMessage(error),
                root_id: targetId,
                thread_id: thread.id,
              });
            }
          }
        }
        return Array.from(byId.values()).sort(
          (a, b) => Date.parse(a.timestamp) - Date.parse(b.timestamp),
        );
      }
    } catch (error) {
      logger.warn("larkbot_context_topic_fetch_failed", {
        error: errorMessage(error),
        lark_thread_id: larkThreadId,
        thread_id: thread.id,
      });
    }
  }

  let threadMessages: Message[] = [];
  try {
    const page = await thread.adapter.fetchMessages(thread.id, {
      direction: "backward",
      limit: INITIAL_CONTEXT_PAGE_LIMIT,
    });
    threadMessages = page.messages.filter((item) => {
      const itemRootId = deriveMessageRootId(item);
      return (
        (effectiveRootId && itemRootId === effectiveRootId) ||
        (effectiveParentId && item.id === effectiveParentId)
      );
    });
  } catch (error) {
    logger.warn("larkbot_context_history_fetch_failed", {
      error: errorMessage(error),
      thread_id: thread.id,
    });
  }

  const backfillIds = Array.from(
    new Set(
      [effectiveRootId, effectiveParentId].filter(
        (id): id is string =>
          Boolean(id) &&
          id !== currentMessage.id &&
          !threadMessages.some((item) => item.id === id),
      ),
    ),
  );
  const rawBackfilledById = new Map<string, LarkbotApiMessage>();
  for (const targetId of backfillIds) {
    let fetched = false;
    if (typeof thread.adapter.fetchMessage === "function") {
      try {
        const backfilled = await thread.adapter.fetchMessage(thread.id, targetId);
        if (backfilled) {
          threadMessages.push(backfilled);
          fetched = true;
        }
      } catch (error) {
        logger.debug("larkbot_context_root_fetch_failed", {
          error: errorMessage(error),
          root_id: targetId,
          thread_id: thread.id,
        });
      }
    }
    if (!fetched && typeof channel?.rawClient?.im?.v1?.message?.get === "function") {
      try {
        const res = await channel.rawClient.im.v1.message.get({
          path: { message_id: targetId },
        });
        const rawItemsList = res.data?.items ?? [];
        const rawItem = rawItemsList[0];
        if (rawItem?.message_id) {
          rawBackfilledById.set(
            rawItem.message_id,
            await serializeRawMessageItem(
              rawItem,
              thread.id,
              options,
              channel,
              rawItemsList,
            ),
          );
        }
      } catch (error) {
        logger.debug("larkbot_context_raw_root_fetch_failed", {
          error: errorMessage(error),
          root_id: targetId,
          thread_id: thread.id,
        });
      }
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

  const serializedById = new Map<string, LarkbotApiMessage>(rawBackfilledById);
  for (const item of ordered) {
    if (item.id === currentMessage.id && serializedCurrentMessage) {
      serializedById.set(item.id, serializedCurrentMessage);
      continue;
    }
    const serializedItem = await serializeMessage(item, options, channel);
    const itemMeta = extractLarkMessageMeta(item);
    const needsRawHydration =
      item.id !== currentMessage.id &&
      (itemMeta.rawContentType === "interactive" ||
        itemMeta.rawContentType === "merge_forward" ||
        serializedItem.text.trim() === "" ||
        serializedItem.text.trim() === PLACEHOLDER_INTERACTIVE_TEXT);
    if (needsRawHydration) {
      const hydrated = await fetchRawMessageText(channel, item.id, logger);
      if (hydrated) {
        serializedItem.text = hydrated;
      }
    }
    serializedById.set(item.id, serializedItem);
  }

  return Array.from(serializedById.values()).sort(
    (a, b) => Date.parse(a.timestamp) - Date.parse(b.timestamp),
  );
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
    const steering = await appendSessionMessages(
      options,
      input.threadId,
      input.messages,
    );
    traceLog(options, "larkbot_session_append_complete", input.trace, {
      message_count: input.messages.length,
      phase_ms: elapsedMs(appendStartedAtMs),
      steering_execution_id: steering?.execution_id,
      steering_status: steering?.status,
    });
    await callbacks.onMessagesAppended?.({ steering });
  } else {
    traceLog(options, "larkbot_session_append_skipped", input.trace, {
      message_count: 0,
    });
  }
}

/** Interrupt the active execution on a Lark session thread. */
export async function interruptSessionExecution(
  options: LarkbotOptions,
  threadId: string,
  reason: string,
): Promise<LarkbotInterruptSessionResponse> {
  const fetchFn = options.fetch ?? fetch;
  const response = await fetchWithTimeout(
    fetchFn,
    apiSessionUrl(options.apiUrl, threadId, "interrupt"),
    {
      method: "POST",
      headers: apiHeaders(options),
      body: JSON.stringify({ reason }),
    },
    sessionApiTimeoutMs(options),
    "interrupt session",
  );
  await ensureApiOk(response, "interrupt session", options);
  return (await response.json()) as LarkbotInterruptSessionResponse;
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
    input.executeContextMessages,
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
  const response = await fetchWithTimeout(
    fetchFn,
    apiSessionUrl(options.apiUrl, input.threadId),
    {
      method: "POST",
      headers: apiHeaders(options),
      body: JSON.stringify(body),
    },
    sessionApiTimeoutMs(options),
    "create session",
  );
  await ensureApiOk(response, "create session", options);
}

async function appendSessionMessages(
  options: LarkbotOptions,
  threadId: string,
  messages: LarkbotApiMessage[],
): Promise<LarkbotAppendSteering | undefined> {
  const fetchFn = options.fetch ?? fetch;
  const body: LarkbotAppendMessagesRequest = {
    messages: messages.map(toSessionMessage),
  };
  const response = await fetchWithTimeout(
    fetchFn,
    apiSessionUrl(options.apiUrl, threadId, "messages"),
    {
      method: "POST",
      headers: apiHeaders(options),
      body: JSON.stringify(body),
    },
    sessionApiTimeoutMs(options),
    "append session messages",
  );
  await ensureApiOk(response, "append session messages", options);
  return parseAppendSteering(await response.json().catch(() => undefined));
}

function parseAppendSteering(body: unknown): LarkbotAppendSteering | undefined {
  if (!isJsonObject(body) || !isJsonObject(body.steering)) return undefined;
  const status = stringValue(body.steering.status);
  if (!status || !APPEND_STEERING_STATUSES.has(status)) return undefined;
  const executionId = stringValue(body.steering.execution_id);
  return {
    status: status as LarkbotAppendSteering["status"],
    ...(executionId ? { execution_id: executionId } : {}),
  };
}

async function executeSession(
  options: LarkbotOptions,
  threadId: string,
  message: LarkbotApiMessage,
  contextMessages?: LarkbotApiMessage[],
): Promise<LarkbotExecuteSessionResponse> {
  const fetchFn = options.fetch ?? fetch;
  const body: LarkbotExecuteSessionRequest = {
    idempotency_key: message.id,
    metadata: sessionMetadata(message, { action: "execute" }),
    input_lines: toCodexInputLines(message, threadId, contextMessages),
    ...(options.idleTimeoutMs === undefined
      ? {}
      : { idle_timeout_ms: options.idleTimeoutMs }),
    ...(options.maxDurationMs === undefined
      ? {}
      : { max_duration_ms: options.maxDurationMs }),
  };
  const response = await fetchWithTimeout(
    fetchFn,
    apiSessionUrl(options.apiUrl, threadId, "execute"),
    {
      method: "POST",
      headers: apiHeaders(options),
      body: JSON.stringify(body),
    },
    sessionApiTimeoutMs(options),
    "execute session",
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
  const response = await fetchWithTimeout(
    fetchFn,
    url.toString(),
    {
      method: "GET",
      headers: apiHeaders(options, false),
    },
    sessionApiTimeoutMs(options),
    "stream events",
  );
  await ensureApiOk(response, "stream events", options);
  if (!response.body) return toAsyncIterable([]);
  return parseSessionEventStream(response.body, onEventId);
}

function sessionApiTimeoutMs(options: LarkbotOptions): number {
  return options.sessionApiTimeoutMs ?? DEFAULT_SESSION_API_TIMEOUT_MS;
}

/**
 * Bound a fetch call with an AbortController timeout (applied to response
 * headers so long-lived SSE bodies remain open once connected).
 */
export async function fetchWithTimeout(
  fetchFn: LarkbotFetch,
  input: RequestInfo | URL,
  init: RequestInit,
  timeoutMs: number,
  action: string,
): Promise<Response> {
  if (!Number.isFinite(timeoutMs) || timeoutMs <= 0) {
    return fetchFn(input, init);
  }
  const controller = new AbortController();
  let timedOut = false;
  const timer = setTimeout(() => {
    timedOut = true;
    controller.abort();
  }, timeoutMs);
  timer.unref?.();
  try {
    return await fetchFn(input, { ...init, signal: controller.signal });
  } catch (error) {
    if (timedOut) {
      const abortErr = new Error(
        `Centaur session ${action} timed out after ${timeoutMs}ms`,
      );
      abortErr.name = "AbortError";
      throw abortErr;
    }
    throw error;
  } finally {
    clearTimeout(timer);
  }
}

function apiSessionUrl(
  apiUrl: string,
  threadId: string,
  suffix?: "messages" | "execute" | "events" | "interrupt",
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
  contextMessages?: LarkbotApiMessage[],
): string[] {
  const staged = new Map<LarkbotApiAttachment, string>();
  const lines: string[] = [];
  for (const attachment of executableAttachments(message, contextMessages)) {
    if (!attachment.dataBase64) continue;
    const inlineLine = toCodexInputLineWithStaged(
      message,
      threadId,
      staged,
      contextMessages,
    );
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
  lines.push(
    toCodexInputLineWithStaged(message, threadId, staged, contextMessages),
  );
  return lines;
}

function executableAttachments(
  message: LarkbotApiMessage,
  contextMessages?: LarkbotApiMessage[],
): LarkbotApiAttachment[] {
  const attachments: LarkbotApiAttachment[] = [];
  for (const item of contextMessages ?? []) {
    if (item.id === message.id) continue;
    attachments.push(...item.attachments);
  }
  attachments.push(...message.attachments);
  return attachments;
}

function toCodexInputLineWithStaged(
  message: LarkbotApiMessage,
  threadId: string,
  staged: Map<LarkbotApiAttachment, string>,
  contextMessages?: LarkbotApiMessage[],
): string {
  return JSON.stringify({
    type: "user",
    thread_key: threadId,
    trace_metadata: sessionMetadata(message, { action: "execute" }),
    message: {
      role: "user",
      content: codexInputContent(message, staged, contextMessages),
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
  contextMessages?: LarkbotApiMessage[],
): JsonValue[] {
  const content: JsonValue[] = [];
  const threadContext = larkThreadContext(message, contextMessages);
  if (threadContext) {
    content.push({ type: "text", text: threadContext });
  }
  for (const contextAttachment of larkThreadContextAttachments(
    message,
    contextMessages,
  )) {
    content.push({
      type: "text",
      text:
        `Earlier Lark thread attachment from ${larkContextAuthor(contextAttachment.message)}: ` +
        attachmentDescription(contextAttachment.attachment),
    });
    content.push(
      codexAttachmentInput(
        contextAttachment.attachment,
        staged.get(contextAttachment.attachment),
      ),
    );
  }
  if (message.text.trim()) {
    content.push({ type: "text", text: message.text });
  }
  for (const attachment of message.attachments) {
    content.push(codexAttachmentInput(attachment, staged.get(attachment)));
  }
  return content.length > 0 ? content : [{ type: "text", text: "continue" }];
}

function larkThreadContext(
  currentMessage: LarkbotApiMessage,
  contextMessages: LarkbotApiMessage[] | undefined,
): string | undefined {
  const priorMessages = (contextMessages ?? []).filter(
    (item) => item.id !== currentMessage.id,
  );
  const requester = formatLarkRequester(currentMessage);
  if (priorMessages.length === 0) {
    return requester
      ? `# Current Request\nFrom: ${requester}\n---`
      : undefined;
  }

  const lines = [
    "# Lark Thread Context",
    "",
    "Earlier messages in this Lark thread, in chronological order:",
  ];
  for (const [index, item] of priorMessages.entries()) {
    const author = larkContextAuthor(item);
    const text = item.text.trim();
    const body =
      text ||
      (item.attachments.length > 0
        ? item.attachments.map(attachmentDescription).join("\n")
        : "[no text]");
    lines.push("", `${index + 1}. ${author}:`, indentContextText(body));
  }
  lines.push("", "# Current Request");
  if (requester) lines.push(`From: ${requester}`);
  lines.push(
    "",
    "The user message follows in the next content block.",
    "---",
  );
  return lines.join("\n");
}

function formatLarkRequester(message: LarkbotApiMessage): string | undefined {
  const name =
    stringValue(message.author.fullName) ??
    stringValue(message.author.userName);
  const userId = stringValue(message.author.userId);
  if (name && userId && name !== userId) return `${name} (${userId})`;
  return name ?? userId;
}

function larkThreadContextAttachments(
  currentMessage: LarkbotApiMessage,
  contextMessages: LarkbotApiMessage[] | undefined,
): Array<{ attachment: LarkbotApiAttachment; message: LarkbotApiMessage }> {
  const results: Array<{
    attachment: LarkbotApiAttachment;
    message: LarkbotApiMessage;
  }> = [];
  for (const item of contextMessages ?? []) {
    if (item.id === currentMessage.id) continue;
    for (const attachment of item.attachments) {
      results.push({ attachment, message: item });
    }
  }
  return results;
}

function larkContextAuthor(message: LarkbotApiMessage): string {
  return (
    stringValue(message.author.fullName) ??
    stringValue(message.author.userName) ??
    stringValue(message.author.userId) ??
    (message.author.isBot === true ? "bot" : "user")
  );
}

function indentContextText(text: string): string {
  return text
    .split("\n")
    .map((line) => `  ${line}`)
    .join("\n");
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
    if (
      event.event === "session.activity_summary" ||
      event.event === "session.progress_update" ||
      event.event === "session.steering_delivered" ||
      event.event === "session.steering_failed"
    ) {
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
