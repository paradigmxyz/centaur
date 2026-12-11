import { readFileSync } from "node:fs";
import type { Logger, Message } from "chat";
import type { LarkbotOptions, LarkResourceDescriptor } from "./types";

type AllowlistFileSnapshot = {
  chatAllowlist: string[];
  dmAllowlist: string[];
  triggerBotAllowlist: string[];
  userAllowlist: string[];
};

const EMPTY_FILE_SNAPSHOT: AllowlistFileSnapshot = {
  chatAllowlist: [],
  dmAllowlist: [],
  triggerBotAllowlist: [],
  userAllowlist: [],
};

const allowlistCacheByPath = new Map<
  string,
  { loadedAtMs: number; snapshot: AllowlistFileSnapshot }
>();

const ALLOWLIST_FILE_CACHE_TTL_MS = 10_000;

/** Clear cached allowlist file snapshots (for tests). */
export function clearAllowlistFileCacheForTests(): void {
  allowlistCacheByPath.clear();
}

function loadAllowlistFile(
  filePath: string | undefined,
  logger?: Logger,
): AllowlistFileSnapshot {
  const path = filePath?.trim();
  if (!path) return EMPTY_FILE_SNAPSHOT;
  const now = Date.now();
  const cached = allowlistCacheByPath.get(path);
  if (cached && now - cached.loadedAtMs < ALLOWLIST_FILE_CACHE_TTL_MS) {
    return cached.snapshot;
  }
  try {
    const parsed = JSON.parse(readFileSync(path, "utf8")) as Record<
      string,
      unknown
    >;
    const snapshot: AllowlistFileSnapshot = {
      chatAllowlist: parseStringArray(parsed.chatAllowlist ?? parsed.chats),
      dmAllowlist: parseStringArray(parsed.dmAllowlist ?? parsed.dms),
      triggerBotAllowlist: parseStringArray(
        parsed.triggerBotAllowlist ?? parsed.triggerBots,
      ),
      userAllowlist: parseStringArray(parsed.userAllowlist ?? parsed.users),
    };
    allowlistCacheByPath.set(path, { loadedAtMs: now, snapshot });
    return snapshot;
  } catch (error) {
    logger?.warn("larkbot_allowlist_file_read_failed", {
      error: error instanceof Error ? error.message : String(error),
      path,
    });
    return cached?.snapshot ?? EMPTY_FILE_SNAPSHOT;
  }
}

function parseStringArray(value: unknown): string[] {
  if (typeof value === "string") return splitEnvList(value);
  if (!Array.isArray(value)) return [];
  return value
    .filter((item): item is string => typeof item === "string")
    .map((item) => item.trim())
    .filter(Boolean);
}

function uniqueMerge(base: readonly string[], extra: readonly string[]): string[] {
  if (extra.length === 0) return [...base];
  return Array.from(new Set([...base, ...extra]));
}

export type LarkMessageMeta = {
  chatId?: string;
  chatType?: "p2p" | "group";
  larkThreadId?: string;
  parentId?: string;
  rawContentType?: string;
  resources: LarkResourceDescriptor[];
  rootId?: string;
  senderIsBot?: boolean;
  senderType?: string;
};

/**
 * Decode a Lark thread key `lark:{chatId}[:{rootId}]` into its parts.
 * Returns an empty object for keys outside the `lark:` namespace or with
 * malformed segment counts.
 */
export function parseLarkThreadKey(threadKey: string): {
  chatId?: string;
  rootId?: string;
} {
  const parts = threadKey.split(":");
  if (parts[0] !== "lark" || parts.length < 2 || parts.length > 3) return {};
  const chatId = parts[1]?.trim();
  if (!chatId) return {};
  const rootId = parts[2]?.trim() || undefined;
  return { chatId, rootId };
}

/** Extract Lark-specific fields preserved on `message.raw` by `@larksuite/vercel-chat-adapter`. */
export function extractLarkMessageMeta(
  message: Pick<Message, "raw">,
): LarkMessageMeta {
  if (!message.raw || typeof message.raw !== "object") {
    return { resources: [] };
  }
  const raw = message.raw as Record<string, unknown>;
  const chatType =
    raw.chatType === "p2p" || raw.chatType === "group"
      ? raw.chatType
      : undefined;
  const senderType =
    typeof raw.senderType === "string" ? raw.senderType.trim() : undefined;
  const senderIsBot =
    typeof raw.senderIsBot === "boolean" ? raw.senderIsBot : undefined;
  const chatId =
    typeof raw.chatId === "string" && raw.chatId.trim()
      ? raw.chatId.trim()
      : undefined;
  const rootId =
    typeof raw.rootId === "string" && raw.rootId.trim()
      ? raw.rootId.trim()
      : undefined;
  const larkThreadId =
    typeof raw.threadId === "string" && raw.threadId.trim()
      ? raw.threadId.trim()
      : undefined;
  const parentId =
    typeof raw.replyToMessageId === "string" && raw.replyToMessageId.trim()
      ? raw.replyToMessageId.trim()
      : typeof raw.parentId === "string" && raw.parentId.trim()
        ? raw.parentId.trim()
        : undefined;
  const rawContentType =
    typeof raw.rawContentType === "string" && raw.rawContentType.trim()
      ? raw.rawContentType.trim()
      : undefined;
  const resources: LarkResourceDescriptor[] = [];
  if (Array.isArray(raw.resources)) {
    for (const entry of raw.resources) {
      if (!entry || typeof entry !== "object") continue;
      const item = entry as Record<string, unknown>;
      const type = item.type;
      const fileKey =
        typeof item.fileKey === "string" ? item.fileKey.trim() : "";
      if (
        !fileKey ||
        (type !== "image" &&
          type !== "file" &&
          type !== "audio" &&
          type !== "video" &&
          type !== "sticker")
      ) {
        continue;
      }
      resources.push({
        type,
        fileKey,
        fileName:
          typeof item.fileName === "string" && item.fileName.trim()
            ? item.fileName.trim()
            : undefined,
      });
    }
  }
  return {
    chatId,
    chatType,
    larkThreadId,
    parentId,
    rawContentType,
    resources,
    rootId,
    senderIsBot,
    senderType,
  };
}

/** True when a message belongs to a 1:1 Lark DM (`p2p` chat or `ou_*` DM placeholder). */
export function isLarkDmMessage(
  message: Pick<Message, "raw" | "threadId">,
): boolean {
  const meta = extractLarkMessageMeta(message);
  if (meta.chatType === "p2p") return true;
  if (meta.chatType === "group") return false;
  const { chatId } = parseLarkThreadKey(message.threadId);
  return Boolean(chatId?.startsWith("ou_"));
}

/**
 * Fail-closed authorization gate for inbound Lark messages.
 *
 * - Messages authored by this bot are always ignored.
 * - System/anonymous senders are always denied; other bot senders are denied
 *   unless explicitly listed in `triggerBotAllowlist`.
 * - DMs require a non-empty `dmAllowlist` matching `message.author.userId`.
 * - Group chats require a non-empty `chatAllowlist` matching `chatId`, plus
 *   `userAllowlist` matching `message.author.userId` when configured.
 * - Messages with unknown chat type or empty allowlists are denied.
 */
export function isAllowedLarkMessage(
  message: Message,
  options: LarkbotOptions,
  logger: Logger,
): boolean {
  if (message.author.isMe === true) {
    return false;
  }

  const meta = extractLarkMessageMeta(message);
  const senderType = meta.senderType?.toLowerCase();
  if (senderType === "system" || senderType === "anonymous") {
    logger.warn("larkbot_message_ignored_non_user_sender", {
      message_id: message.id,
      sender_type: senderType,
      thread_id: message.threadId,
    });
    return false;
  }

  const { chatId } = parseLarkThreadKey(message.threadId);
  if (!chatId) {
    logger.warn("larkbot_message_ignored_invalid_thread_key", {
      message_id: message.id,
      thread_id: message.threadId,
    });
    return false;
  }

  const senderId = message.author.userId.trim();
  if (!senderId) {
    logger.warn("larkbot_message_ignored_missing_sender", {
      chat_id: chatId,
      message_id: message.id,
    });
    return false;
  }

  const isBotAuthor =
    message.author.isBot === true ||
    meta.senderIsBot === true ||
    senderType === "bot" ||
    senderType === "app";
  if (isBotAuthor) {
    const triggerBots = resolveTriggerBotAllowlist(options);
    if (!triggerBots.includes(senderId)) {
      logger.warn("larkbot_message_ignored_bot_not_allowlisted", {
        message_id: message.id,
        thread_id: message.threadId,
        user_id: senderId,
      });
      return false;
    }
  }

  if (meta.chatType === "p2p" || chatId.startsWith("ou_")) {
    const dmAllowlist = resolveDmAllowlist(options);
    if (dmAllowlist.length === 0) {
      logger.warn("larkbot_message_ignored_dm_allowlist_empty", {
        chat_id: chatId,
        message_id: message.id,
        user_id: senderId,
      });
      return false;
    }
    if (!dmAllowlist.includes(senderId)) {
      logger.warn("larkbot_message_ignored_dm_not_allowlisted", {
        chat_id: chatId,
        message_id: message.id,
        user_id: senderId,
      });
      return false;
    }
    return true;
  }

  if (meta.chatType !== "group") {
    logger.warn("larkbot_message_ignored_unknown_chat_type", {
      chat_id: chatId,
      message_id: message.id,
      thread_id: message.threadId,
    });
    return false;
  }

  const chatAllowlist = resolveChatAllowlist(options);
  if (chatAllowlist.length === 0) {
    logger.warn("larkbot_message_ignored_chat_allowlist_empty", {
      chat_id: chatId,
      message_id: message.id,
    });
    return false;
  }
  if (!chatAllowlist.includes(chatId)) {
    logger.warn("larkbot_message_ignored_chat_not_allowlisted", {
      chat_id: chatId,
      message_id: message.id,
    });
    return false;
  }

  const userAllowlist = resolveUserAllowlist(options);
  if (userAllowlist.length > 0 && !userAllowlist.includes(senderId)) {
    logger.warn("larkbot_message_ignored_user_not_allowlisted", {
      chat_id: chatId,
      message_id: message.id,
      user_id: senderId,
    });
    return false;
  }

  return true;
}

/** True when neither group chats nor DMs have an allowlist configured. */
export function areLarkAllowlistsEmpty(options: LarkbotOptions): boolean {
  return (
    resolveChatAllowlist(options).length === 0 &&
    resolveDmAllowlist(options).length === 0
  );
}

export function resolveChatAllowlist(options: LarkbotOptions): string[] {
  const file = loadAllowlistFile(
    options.allowlistFile ?? process.env.LARKBOT_ALLOWLIST_FILE,
    options.logger,
  );
  return uniqueMerge(
    options.chatAllowlist ?? splitEnvList(process.env.LARKBOT_CHAT_ALLOWLIST),
    file.chatAllowlist,
  );
}

export function resolveDmAllowlist(options: LarkbotOptions): string[] {
  const file = loadAllowlistFile(
    options.allowlistFile ?? process.env.LARKBOT_ALLOWLIST_FILE,
    options.logger,
  );
  return uniqueMerge(
    options.dmAllowlist ?? splitEnvList(process.env.LARKBOT_DM_ALLOWLIST),
    file.dmAllowlist,
  );
}

export function resolveUserAllowlist(options: LarkbotOptions): string[] {
  const file = loadAllowlistFile(
    options.allowlistFile ?? process.env.LARKBOT_ALLOWLIST_FILE,
    options.logger,
  );
  return uniqueMerge(
    options.userAllowlist ?? splitEnvList(process.env.LARKBOT_USER_ALLOWLIST),
    file.userAllowlist,
  );
}

export function resolveTriggerBotAllowlist(options: LarkbotOptions): string[] {
  const file = loadAllowlistFile(
    options.allowlistFile ?? process.env.LARKBOT_ALLOWLIST_FILE,
    options.logger,
  );
  return uniqueMerge(
    options.triggerBotAllowlist ??
      splitEnvList(process.env.LARKBOT_TRIGGER_BOT_ALLOWLIST),
    file.triggerBotAllowlist,
  );
}

/** Fail-closed authorization check for interactive card button clicks (`card.action.trigger`). */
export function isAllowedLarkCardOperator(
  input: { chatId: string; operatorOpenId: string },
  options: LarkbotOptions,
): boolean {
  const operatorId = input.operatorOpenId.trim();
  const chatId = input.chatId.trim();
  if (!operatorId || !chatId) return false;
  if (resolveDmAllowlist(options).includes(operatorId)) return true;
  if (!resolveChatAllowlist(options).includes(chatId)) return false;
  const userAllowlist = resolveUserAllowlist(options);
  return userAllowlist.length === 0 || userAllowlist.includes(operatorId);
}

const STOP_COMMAND_EN_PATTERN = new RegExp(
  [
    String.raw`^`,
    String.raw`(?:(?:please|pls)\s+)?`,
    String.raw`(?:(?:can|could|would|will)\s+you\s+)?`,
    String.raw`(?:stop+|kill(?:ed|ing|s)?|end(?:ed|ing|s)?|cancell?(?:ed|ing|s)?|abort(?:ed|ing|s)?)`,
    String.raw`(?:\s+(?:it|this|that|now|please|pls|the\s+(?:run|execution|request|job|thread|turn)))*`,
    String.raw`[.!?。！？]*$`,
  ].join(""),
  "i",
);

const STOP_COMMAND_ZH_PATTERN =
  /^(?:(?:请|麻烦|帮我|先)\s*)?(?:停止(?:运行|执行|排查|分析)?|取消(?:运行|执行|排查|分析)?|中断(?:运行|执行)?|停一下|停掉|别跑了|不用查了)(?:\s*(?:一下|吧|了|哈))?[.!?。！？]*$/;

/** True when a Lark message asks the bot to interrupt an active execution. */
export function isLarkStopCommand(text: string): boolean {
  const trimmed = text.trim();
  if (!trimmed) return false;
  const withoutMentions = trimmed
    .replace(/(^|\s)@[^\s]+/g, "$1")
    .replace(/\s+/g, " ")
    .trim();
  if (!withoutMentions) return false;
  return (
    STOP_COMMAND_EN_PATTERN.test(withoutMentions) ||
    STOP_COMMAND_ZH_PATTERN.test(withoutMentions)
  );
}

function splitEnvList(value: string | undefined): string[] {
  return (value ?? "")
    .split(/[\s,]+/)
    .map((part) => part.trim())
    .filter(Boolean);
}
