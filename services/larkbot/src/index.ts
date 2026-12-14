import { randomUUID, timingSafeEqual } from "node:crypto";
import {
  harnessToChatSdkStream,
  type ChatSDKStreamChunk,
  type CodexAppServerToChatStreamOptions,
  type RendererEvent,
} from "@centaur/rendering";
import { createPostgresState } from "@chat-adapter/state-pg";
import { createLarkChannel } from "@larksuite/channel";
import {
  createLarkAdapter,
  type LarkAdapter,
} from "@larksuite/vercel-chat-adapter";
import {
  Chat,
  type Adapter,
  type Logger,
  type Message as ChatMessage,
  type StateAdapter,
  type Thread,
} from "chat";
import { Hono } from "hono";
import pg from "pg";
import {
  areLarkAllowlistsEmpty,
  extractLarkMessageMeta,
  isAllowedLarkCardOperator,
  isAllowedLarkMessage,
  isLarkDmMessage,
  isLarkStopCommand,
  parseLarkThreadKey,
  resolveChatAllowlist,
} from "./lark-allowlist";
import {
  containsLarkCardFence,
  extractLarkCards,
  startsWithLarkCardFence,
} from "./lark-card";
import {
  LARK_REACTION_CONTENTLESS,
  LARK_REACTION_DONE,
  LARK_REACTION_FAILED,
  LARK_REACTION_RATE_LIMITED,
  LARK_REACTION_STEERED,
  LARK_REACTION_STOPPED,
  LarkNarrator,
  observeLarkProgressSource,
  reactToLarkMessage,
} from "./lark-narrator";
import { LarkbotMetrics } from "./metrics";
import {
  extractLarkMessageOverrides,
  parseLarkSlashCommand,
  resolveEffectiveOverrides,
} from "./overrides";
import {
  createLarkbotScheduler,
  type LarkbotSchedulerHandle,
} from "./scheduler";
import {
  collectInitialContext,
  executeSessionTurn,
  forwardToSessionApi,
  interruptSessionExecution,
  isContentlessApiMessage,
  isRetryableSessionApiError,
  openSessionEventStream,
  rehydrateContextAttachments,
  serializeMessage,
  sessionStreamError,
  startingStreamNotification,
} from "./session-api";
import type {
  ForwardSessionInput,
  LarkBotAddedEvent,
  Larkbot,
  LarkbotApiMessage,
  LarkbotAppendSteering,
  LarkbotExecuteSessionResponse,
  LarkbotMessageMode,
  LarkbotOptions,
  LarkbotRendererSource,
  LarkbotRenderObligation,
  LarkbotThreadState,
  LarkbotTrace,
  LarkCardActionEvent,
  LarkChannelLike,
} from "./types";
import {
  AsyncTextQueue,
  ChatExecutionLimiter,
  elapsedMs,
  errorMessage,
  isJsonObject,
  noopLogger,
  nowMs,
  sliceSurrogateSafe,
  stringValue,
  traceLog,
} from "./utils";

export type {
  Larkbot,
  LarkbotApiAttachment,
  LarkbotApiAuthor,
  LarkbotApiMessage,
  LarkbotAppendMessagesRequest,
  LarkbotAppendSteering,
  LarkbotCreateSessionRequest,
  LarkbotExecuteSessionRequest,
  LarkbotExecuteSessionResponse,
  LarkbotFetch,
  LarkbotInterruptSessionResponse,
  LarkbotOptions,
  LarkbotSessionMessage,
  LarkbotSessionMessageRole,
} from "./types";
export { isLarkStopCommand } from "./lark-allowlist";

const RENDER_OBLIGATION_INDEX_KEY = "larkbot:render:index";
const RENDER_OBLIGATION_INDEX_MAX_LENGTH = 2000;
const RENDER_INDEX_TTL_MS = 30 * 24 * 60 * 60 * 1000;
const RENDER_INDEX_APPEND_MAX_ATTEMPTS = 4;
const RENDER_INDEX_APPEND_BACKOFF_MS = 100;
const RENDER_RECOVERY_LEASE_TTL_MS = 2 * 60 * 1000;
const RENDER_LEASE_REFRESH_INTERVAL_MS = 60 * 1000;
const RENDER_RETRY_INITIAL_DELAY_MS = 250;
const RENDER_RETRY_MAX_DELAY_MS = 5_000;
const RENDER_RETRY_MAX_ATTEMPTS = 10;
const RENDER_RECOVERY_MAX_OBLIGATION_AGE_MS = 2 * 60 * 60 * 1000;
const RENDER_RECOVERY_MAX_THREAD_FAILURES = 3;
const RENDER_RECOVERY_THREAD_TIMEOUT_MS = 5 * 60 * 1000;
const DEFAULT_LARK_HTTP_TIMEOUT_MS = 30_000;
const DEFAULT_LARK_HANDSHAKE_TIMEOUT_MS = 15_000;
const DEFAULT_DRAIN_TIMEOUT_MS = 20_000;
const LARK_CARD_FENCE_PROBE_CHARS = 24;
const POSTGRES_CONNECT_INITIAL_DELAY_MS = 250;
const POSTGRES_CONNECT_MAX_DELAY_MS = 10_000;
const ACTIVE_EXECUTION_TTL_MS = 30 * 60 * 1000;
const FORWARD_RETRY_DELAYS_MS = [1_000, 3_000];
const DEFAULT_MAX_CONCURRENT_EXECUTIONS_PER_CHAT = 3;
const LARK_PLAIN_TEXT_MAX_CHARS = 30_000;
const MAX_PENDING_CONTEXT_MESSAGES = 20;

const CONVERSATION_NAME_CACHE_SUCCESS_TTL_MS = 6 * 60 * 60 * 1000;
const CONVERSATION_NAME_CACHE_MISS_TTL_MS = 10 * 60 * 1000;
type ConversationNameCacheEntry = {
  expiresAtMs: number;
  name: string | undefined;
};
const conversationNameCache = new Map<string, ConversationNameCacheEntry>();

export function clearConversationNameCacheForTests(): void {
  conversationNameCache.clear();
}

/**
 * Resolve the Lark chat display name for a thread key, used to name the session
 * principal in iron-control. Cached per chat and never throws.
 */
export async function resolveLarkConversationName(
  adapter: Pick<LarkAdapter, "fetchChannelInfo">,
  threadKey: string,
  logger: Logger,
): Promise<string | undefined> {
  const { chatId } = parseLarkThreadKey(threadKey);
  if (!chatId || chatId.startsWith("ou_")) return undefined;
  const cached = conversationNameCache.get(chatId);
  if (cached && cached.expiresAtMs > Date.now()) return cached.name;

  let name: string | undefined;
  try {
    const info = await adapter.fetchChannelInfo(chatId);
    name = info.name?.trim() || undefined;
  } catch (error) {
    logger.debug("larkbot_conversation_name_fetch_failed", {
      chat_id: chatId,
      error: errorMessage(error),
    });
  }
  conversationNameCache.set(chatId, {
    expiresAtMs:
      Date.now() +
      (name
        ? CONVERSATION_NAME_CACHE_SUCCESS_TTL_MS
        : CONVERSATION_NAME_CACHE_MISS_TTL_MS),
    name,
  });
  return name;
}

export function createLarkbot(options: LarkbotOptions): Larkbot {
  const userName = options.userName ?? "centaur";
  const logger = options.logger ?? noopLogger;
  const metrics = new LarkbotMetrics();
  const inFlightTasks = new Set<Promise<unknown>>();
  let closing = false;
  let ownedPool: pg.Pool | null = null;
  let schedulerHandle: LarkbotSchedulerHandle | null = null;
  const channelHookUnsubs: Array<() => void> = [];

  const trackTask = <T>(promise: Promise<T>): Promise<T> => {
    inFlightTasks.add(promise);
    void promise.finally(() => {
      inFlightTasks.delete(promise);
    });
    return promise;
  };

  if (areLarkAllowlistsEmpty(options)) {
    logger.warn("larkbot_allowlists_empty_inert", {
      hint: "Set LARKBOT_CHAT_ALLOWLIST and/or LARKBOT_DM_ALLOWLIST; the bot ignores all messages until configured.",
    });
  }

  const lark = createLarkAdapter({
    appId: options.appId,
    appSecret: options.appSecret,
    domain: options.domain,
    userName,
    logger,
    channelFactory:
      options.channelFactory ??
      ((channelOptions) =>
        createLarkChannel({
          ...channelOptions,
          httpTimeoutMs: options.httpTimeoutMs ?? DEFAULT_LARK_HTTP_TIMEOUT_MS,
          handshakeTimeoutMs: DEFAULT_LARK_HANDSHAKE_TIMEOUT_MS,
          respectProxyEnv: true,
          resolveSenderNames: options.resolveSenderNames ?? true,
          ...(options.keepalive === false
            ? {}
            : {
                keepalive: {
                  enabled: true,
                  onUnrecoverable: (err: unknown) => {
                    metrics.setGatewayConnected(false);
                    options.onGatewayUnrecoverable?.(err);
                  },
                },
              }),
          // `@larksuite/vercel-chat-adapter` leaves `@larksuite/channel`'s
          // `PolicyGate` at `requireMention: true`, which drops non-mention
          // replies in subscribed threads before Chat SDK sees them. Disable
          // SDK-level mention gating so Chat SDK + `isAllowedLarkMessage` own routing.
          policy: {
            ...channelOptions.policy,
            requireMention: false,
          },
        })),
  });

  if (options.dmSessionMode === "chat") {
    const adapterWithThreadIdOf = lark as unknown as {
      threadIdOf: (nm: {
        chatId: string;
        chatType?: string;
        messageId: string;
        rootId?: string;
        threadId?: string;
      }) => string;
    };
    const originalThreadIdOf = adapterWithThreadIdOf.threadIdOf.bind(lark);
    adapterWithThreadIdOf.threadIdOf = (nm) => {
      if (nm.chatType === "p2p" && !nm.rootId && !nm.threadId) {
        return `lark:${nm.chatId}:`;
      }
      return originalThreadIdOf(nm);
    };
  }

  let state: StateAdapter;
  if (options.state) {
    state = options.state;
  } else {
    const created = createDefaultState(options, logger);
    state = created.state;
    ownedPool = created.pool;
  }

  const chat = new Chat<{ lark: typeof lark }, LarkbotThreadState>({
    userName,
    adapters: { lark },
    state,
    fallbackStreamingPlaceholderText: null,
    concurrency: { strategy: "queue", maxQueueSize: 10 },
    logger,
  });

  const executionLimiter = new ChatExecutionLimiter(
    options.maxConcurrentExecutionsPerChat ??
      DEFAULT_MAX_CONCURRENT_EXECUTIONS_PER_CHAT,
  );

  const runtimeCtx: LarkbotRuntimeContext = {
    adapter: lark,
    executionLimiter,
    metrics,
    options,
    state,
    trackTask,
  };

  chat.onDirectMessage(async (thread, message) => {
    if (closing || !isAllowedLarkMessage(message, options, logger)) return;
    await thread.subscribe();
    await syncThreadMessageToSession(thread, message, {
      ...runtimeCtx,
      mode: "execute",
    });
  });

  chat.onNewMention(async (thread, message) => {
    if (closing || !isAllowedLarkMessage(message, options, logger)) return;
    await thread.subscribe();
    await syncThreadMessageToSession(thread, message, {
      ...runtimeCtx,
      mode: "execute",
    });
  });

  chat.onSubscribedMessage(async (thread, message) => {
    if (closing || !isAllowedLarkMessage(message, options, logger)) return;
    const mode: LarkbotMessageMode =
      isLarkDmMessage(message) || message.isMention === true
        ? "execute"
        : "append";
    await syncThreadMessageToSession(thread, message, {
      ...runtimeCtx,
      mode,
    });
  });

  const attachChannelHooks = (): void => {
    const channel = getAdapterChannel(lark);
    if (!channel?.on) return;

    // Clear prior listeners if re-invoked.
    for (const unsub of channelHookUnsubs.splice(0)) {
      try {
        unsub();
      } catch {
        // Ignore cleanup failures.
      }
    }

    const unsubCardAction = channel.on(
      "cardAction",
      async (evt: LarkCardActionEvent) =>
        handleLarkCardAction(evt, chat, runtimeCtx),
    );
    if (typeof unsubCardAction === "function") {
      channelHookUnsubs.push(unsubCardAction);
    }

    const unsubBotAdded = channel.on(
      "botAdded",
      async (evt: LarkBotAddedEvent) => {
        logger.info("larkbot_added_to_chat", {
          chat_id: evt.chatId,
          chat_name: evt.chatName,
          operator_open_id: evt.operator?.openId,
        });
        if (options.welcomeOnJoin === true && channel.send && evt.chatId) {
          const allowlisted = resolveChatAllowlist(options).includes(evt.chatId);
          const text = allowlisted
            ? `Hi! Mention **@${userName}** to ask a question, use \`/help\` for commands and flags (\`--claude\`, \`--opus\`, \`-rsn high\`), or reply \`stop\` to interrupt a running task.`
            : `Hi! This group (\`${evt.chatId}\`) is not in \`LARKBOT_CHAT_ALLOWLIST\` yet. Ask your admin to add \`${evt.chatId}\` to enable Centaur here.`;
          await channel
            .send(evt.chatId, { markdown: text })
            .catch((error) =>
              logger.warn("larkbot_welcome_send_failed", {
                chat_id: evt.chatId,
                error: errorMessage(error),
              }),
            );
        }
      },
    );
    if (typeof unsubBotAdded === "function") {
      channelHookUnsubs.push(unsubBotAdded);
    }

    const unsubReconnecting = channel.on("reconnecting", () => {
      metrics.setGatewayConnected(false);
      metrics.incGatewayReconnects();
    });
    if (typeof unsubReconnecting === "function") {
      channelHookUnsubs.push(unsubReconnecting);
    }
    const unsubReconnected = channel.on("reconnected", () => {
      metrics.setGatewayConnected(true);
    });
    if (typeof unsubReconnected === "function") {
      channelHookUnsubs.push(unsubReconnected);
    }
    metrics.setGatewayConnected(true);
  };

  const app = new Hono();
  app.get("/health", (c) => {
    const gatewayActive = options.isGatewayActive
      ? options.isGatewayActive()
      : true;
    return c.json(
      { ok: gatewayActive, service: "larkbot", gateway: gatewayActive },
      gatewayActive ? 200 : 503,
    );
  });

  app.get("/metrics", (c) => {
    const gatewayActive = options.isGatewayActive
      ? options.isGatewayActive()
      : undefined;
    return c.text(metrics.render(gatewayActive), 200, {
      "content-type": "text/plain; version=0.0.4; charset=utf-8",
    });
  });

  app.post("/internal/deliver", async (c) => {
    const expectedToken = options.internalTriggerToken?.trim();
    if (!expectedToken) {
      return c.json({ error: "internal deliver endpoint is disabled" }, 404);
    }
    if (!isValidBearerToken(c.req.header("authorization"), expectedToken)) {
      return c.json({ error: "unauthorized" }, 401);
    }
    let body: unknown;
    try {
      body = await c.req.json();
    } catch {
      return c.json({ error: "invalid JSON body" }, 400);
    }
    if (!isJsonObject(body)) {
      return c.json({ error: "request body must be a JSON object" }, 400);
    }
    const chatId = stringValue(body.chatId);
    const content = stringValue(body.content);
    if (!chatId || !content) {
      return c.json({ error: "chatId and content are required" }, 400);
    }
    if (!resolveChatAllowlist(options).includes(chatId)) {
      return c.json({ error: "chatId is not in LARKBOT_CHAT_ALLOWLIST" }, 403);
    }
    try {
      const rootThread = chat.thread(`lark:${chatId}:`);
      const channel = getAdapterChannel(lark);
      if (containsLarkCardFence(content)) {
        const delivered = await deliverBufferedLarkCardAnswer(
          rootThread,
          content,
          channel,
          options,
          metrics,
        );
        return c.json(
          {
            ok: true,
            cardsSent: delivered.cardsSent,
            chatId,
            messageId: delivered.lastMessageId,
            usedFallback: delivered.usedFallback,
          },
          200,
        );
      }
      const posted = await rootThread.adapter.postMessage(rootThread.id, {
        raw: content,
      });
      return c.json(
        {
          ok: true,
          cardsSent: 0,
          chatId,
          messageId: posted.id,
          usedFallback: false,
        },
        200,
      );
    } catch (error) {
      logger.error("larkbot_internal_deliver_failed", {
        chat_id: chatId,
        error: errorMessage(error),
      });
      return c.json({ ok: false, error: errorMessage(error) }, 500);
    }
  });

  app.post("/internal/trigger", async (c) => {
    const expectedToken = options.internalTriggerToken?.trim();
    if (!expectedToken) {
      return c.json({ error: "internal trigger endpoint is disabled" }, 404);
    }
    if (!isValidBearerToken(c.req.header("authorization"), expectedToken)) {
      return c.json({ error: "unauthorized" }, 401);
    }
    let body: unknown;
    try {
      body = await c.req.json();
    } catch {
      return c.json({ error: "invalid JSON body" }, 400);
    }
    if (!isJsonObject(body)) {
      return c.json({ error: "request body must be a JSON object" }, 400);
    }
    const chatId = stringValue(body.chatId);
    const prompt = stringValue(body.prompt);
    if (!chatId || !prompt) {
      return c.json({ error: "chatId and prompt are required" }, 400);
    }
    if (!resolveChatAllowlist(options).includes(chatId)) {
      return c.json({ error: "chatId is not in LARKBOT_CHAT_ALLOWLIST" }, 403);
    }
    try {
      const result = await trackTask(
        runInternalTrigger({
          chat,
          chatId,
          harnessType: stringValue(body.harnessType),
          model: stringValue(body.model),
          personaId: stringValue(body.personaId),
          prompt,
          reasoning: stringValue(body.reasoning),
          runtime: runtimeCtx,
          sessionKey: stringValue(body.sessionKey),
        }),
      );
      return c.json({ ok: true, ...result }, 200);
    } catch (error) {
      logger.error("larkbot_internal_trigger_failed", {
        chat_id: chatId,
        error: errorMessage(error),
      });
      return c.json({ ok: false, error: errorMessage(error) }, 500);
    }
  });

  let stateConnectPromise: Promise<void> | null = null;
  const connectState = (): Promise<void> => {
    stateConnectPromise ??= ensureStateConnected(state, options).catch(
      (error) => {
        stateConnectPromise = null;
        throw error;
      },
    );
    return stateConnectPromise;
  };
  const startRenderObligationRecovery = (): void => {
    scheduleRenderObligationRecovery(
      chat,
      state,
      options,
      connectState,
      metrics,
      trackTask,
    );
  };

  const startScheduler = (): void => {
    if (schedulerHandle || !options.schedules?.length) return;
    schedulerHandle = createLarkbotScheduler({
      entries: options.schedules,
      logger,
      options,
      runEntry: async (entry, dateKey) => {
        await runInternalTrigger({
          chat,
          chatId: entry.chatId,
          harnessType: entry.harnessType,
          model: entry.model,
          personaId: entry.personaId,
          prompt: entry.prompt,
          reasoning: entry.reasoning,
          runtime: runtimeCtx,
          sessionKey: `lark:${entry.chatId}:schedule-${entry.name}-${dateKey}`,
        });
      },
      state,
      trackTask,
    });
  };

  const drain = async (timeoutMs = DEFAULT_DRAIN_TIMEOUT_MS): Promise<void> => {
    closing = true;
    schedulerHandle?.stop();
    if (inFlightTasks.size === 0) return;
    logger.info("larkbot_drain_started", { in_flight: inFlightTasks.size });
    await Promise.race([
      Promise.allSettled(Array.from(inFlightTasks)),
      sleep(timeoutMs),
    ]);
    logger.info("larkbot_drain_complete", { remaining: inFlightTasks.size });
  };

  const close = async (): Promise<void> => {
    closing = true;
    schedulerHandle?.stop();
    schedulerHandle = null;
    for (const unsub of channelHookUnsubs.splice(0)) {
      try {
        unsub();
      } catch {
        // Ignore cleanup failures.
      }
    }
    if (ownedPool) {
      const poolToClose = ownedPool;
      ownedPool = null;
      await poolToClose.end().catch(() => undefined);
    }
  };

  if (options.recoverRenderObligationsOnStart !== false) {
    startRenderObligationRecovery();
  }

  return {
    app,
    chat,
    adapter: lark,
    connectState,
    attachChannelHooks,
    startRenderObligationRecovery,
    startScheduler,
    drain,
    close,
  };
}

function createDefaultState(
  options: LarkbotOptions,
  logger: Logger,
): { pool: pg.Pool; state: StateAdapter } {
  const stateLogger = logger.child("postgres-state");
  const pool = new pg.Pool({ connectionString: options.postgresUrl });
  pool.on("error", (error) => {
    stateLogger.warn("postgres pool error", { error: errorMessage(error) });
  });
  return {
    pool,
    state: createPostgresState({
      client: pool,
      keyPrefix: options.stateKeyPrefix ?? "centaur-larkbot",
      logger: stateLogger,
    }),
  };
}

async function ensureStateConnected(
  state: StateAdapter,
  options: LarkbotOptions,
): Promise<void> {
  for (let attempt = 0; ; attempt++) {
    try {
      await state.connect();
      if (attempt > 0) {
        traceLog(options, "larkbot_postgres_connected", undefined, {
          attempts: attempt + 1,
        });
      }
      return;
    } catch (error) {
      const delayMs = Math.min(
        POSTGRES_CONNECT_INITIAL_DELAY_MS * 2 ** attempt,
        POSTGRES_CONNECT_MAX_DELAY_MS,
      );
      traceLog(options, "larkbot_postgres_connect_retry", undefined, {
        attempt: attempt + 1,
        delay_ms: delayMs,
        error: errorMessage(error),
      });
      await sleep(delayMs);
    }
  }
}

type LarkbotRuntimeContext = {
  adapter: LarkAdapter;
  executionLimiter: ChatExecutionLimiter;
  metrics: LarkbotMetrics;
  options: LarkbotOptions;
  state: StateAdapter;
  trackTask: <T>(promise: Promise<T>) => Promise<T>;
};

export function resolveSessionThreadKey(
  threadId: string,
  sessionEpoch?: number,
): string {
  if (!sessionEpoch || sessionEpoch <= 0) return threadId;
  const { chatId, rootId } = parseLarkThreadKey(threadId);
  if (chatId && !rootId) {
    return `lark:${chatId}:dm-${sessionEpoch}`;
  }
  return `${threadId}-e${sessionEpoch}`;
}

async function syncThreadMessageToSession(
  thread: Thread<LarkbotThreadState>,
  message: ChatMessage,
  input: LarkbotRuntimeContext & { mode: LarkbotMessageMode },
): Promise<void> {
  const traceStartedAtMs = nowMs();
  const logger = input.options.logger ?? noopLogger;
  const state = (await thread.state) ?? {};
  const sessionThreadKey = resolveSessionThreadKey(
    thread.id,
    state.sessionEpoch,
  );
  const messageIds = new Set(state.forwardedMessageIds ?? []);
  const executedMessageIds = new Set(state.executedMessageIds ?? []);
  const { chatId } = parseLarkThreadKey(thread.id);

  if (input.mode === "execute") {
    const slash = parseLarkSlashCommand(message.text);
    if (slash) {
      await handleLarkSlashCommand(slash, thread, message, state, input);
      return;
    }
  }

  const activeExecutionLive = hasLiveActiveExecution(
    state,
    input.options.activeExecutionTtlMs ?? ACTIVE_EXECUTION_TTL_MS,
  );
  if (
    input.mode === "execute" &&
    activeExecutionLive &&
    isLarkStopCommand(message.text)
  ) {
    const trace: LarkbotTrace = {
      includeContext: false,
      messageId: message.id,
      mode: input.mode,
      openStream: false,
      startedAtMs: traceStartedAtMs,
      threadId: sessionThreadKey,
    };
    try {
      const result = await interruptSessionExecution(
        input.options,
        sessionThreadKey,
        `Interrupted by Lark user ${message.author.userId}`,
      );
      await thread.setState({
        activeExecution: false,
        activeExecutionStartedAt: null,
        activeTurnMessageId: null,
        renderObligation: null,
      });
      await reactToLarkMessage(
        thread,
        { emoji: LARK_REACTION_DONE, messageId: message.id },
        logger,
      );
      input.metrics.incMessages(input.mode, "interrupted");
      traceLog(input.options, "larkbot_execution_interrupted", trace, {
        execution_id: result.execution_id ?? undefined,
        interrupted: result.interrupted,
      });
    } catch (error) {
      logger.warn("larkbot_execution_interrupt_failed", {
        error: errorMessage(error),
        message_id: message.id,
        thread_id: sessionThreadKey,
      });
      await reactToLarkMessage(
        thread,
        { emoji: LARK_REACTION_FAILED, messageId: message.id },
        logger,
      );
      input.metrics.incMessages(input.mode, "interrupt_failed");
    }
    return;
  }

  let shouldStartExecution =
    input.mode === "execute" &&
    !activeExecutionLive &&
    !executedMessageIds.has(message.id);

  let rateLimited = false;
  let releaseExecutionSlot: (() => void) | null = null;
  let slotHandedOff = false;
  if (shouldStartExecution && chatId) {
    releaseExecutionSlot = input.executionLimiter.acquire(chatId);
    if (!releaseExecutionSlot) {
      shouldStartExecution = false;
      rateLimited = true;
      input.metrics.incMessages(input.mode, "rate_limited");
      traceLog(input.options, "larkbot_forward_chat_execution_capped", {
        includeContext: false,
        messageId: message.id,
        mode: input.mode,
        openStream: false,
        startedAtMs: traceStartedAtMs,
        threadId: sessionThreadKey,
      });
      await reactToLarkMessage(
        thread,
        { emoji: LARK_REACTION_RATE_LIMITED, messageId: message.id },
        logger,
      );
      await thread
        .post(
          "This chat has reached the concurrent execution limit; please retry in a moment.",
        )
        .catch(() => undefined);
    }
  }

  try {
    const shouldIncludeContext =
      shouldStartExecution && state.historyForwarded !== true;
    const isDuplicateIncrementalMessage =
      messageIds.has(message.id) &&
      !shouldStartExecution &&
      !shouldIncludeContext;
    const trace: LarkbotTrace = {
      includeContext: shouldIncludeContext,
      messageId: message.id,
      mode: input.mode,
      openStream: shouldStartExecution,
      startedAtMs: traceStartedAtMs,
      threadId: sessionThreadKey,
    };
    if (isDuplicateIncrementalMessage) {
      traceLog(input.options, "larkbot_forward_duplicate_skipped", trace);
      return;
    }
    traceLog(input.options, "larkbot_forward_started", trace, {
      active_execution: state.activeExecution === true,
      history_forwarded: state.historyForwarded === true,
    });

    const channel = input.adapter._getChannel();
    const serializeStartedAtMs = nowMs();
    const rawSerializedMessage = await serializeMessage(
      message,
      input.options,
      channel,
    );
    const parsedOverrides = extractLarkMessageOverrides(
      rawSerializedMessage.text,
    );
    const serializedMessage: LarkbotApiMessage =
      parsedOverrides.cleanedText !== rawSerializedMessage.text
        ? { ...rawSerializedMessage, text: parsedOverrides.cleanedText }
        : rawSerializedMessage;

    traceLog(input.options, "larkbot_forward_message_serialized", trace, {
      attachment_count: serializedMessage.attachments.length,
      phase_ms: elapsedMs(serializeStartedAtMs),
    });

    let context: LarkbotApiMessage[] | undefined;
    if (shouldIncludeContext && !state.historyForwarded) {
      const contextStartedAtMs = nowMs();
      context = await collectInitialContext(
        thread,
        message,
        input.options,
        channel,
        serializedMessage,
      );
      traceLog(input.options, "larkbot_forward_context_collected", trace, {
        message_count: context.length,
        phase_ms: elapsedMs(contextStartedAtMs),
      });
    } else {
      traceLog(input.options, "larkbot_forward_context_skipped", trace, {
        message_count: 1,
      });
    }

    const candidateMessages = context ?? [serializedMessage];
    const rawExecuteContextMessages =
      shouldStartExecution || (input.mode === "execute" && !rateLimited)
        ? mergeContextMessages(serializedMessage.id, [
            shouldIncludeContext ? candidateMessages : [],
            state.pendingContextMessages ?? [],
          ])
        : [];

    // Check contentless AFTER collecting thread & pending context so an empty
    // `@Bot` reply to an alert card or image screenshot executes normally.
    if (
      shouldStartExecution &&
      isContentlessApiMessage(serializedMessage) &&
      rawExecuteContextMessages.length === 0
    ) {
      input.metrics.incMessages(input.mode, "contentless");
      traceLog(input.options, "larkbot_forward_contentless_skipped", trace);
      await reactToLarkMessage(
        thread,
        { emoji: LARK_REACTION_CONTENTLESS, messageId: message.id },
        logger,
      );
      await thread
        .post(
          "Please include a question, attachment, or reply to a message for me to inspect.",
        )
        .catch(() => undefined);
      return;
    }

    const executeContextMessages =
      shouldStartExecution && rawExecuteContextMessages.length > 0
        ? await rehydrateContextAttachments(
            rawExecuteContextMessages,
            input.options,
            channel,
          )
        : rawExecuteContextMessages;

    const chatDefaults =
      (chatId ? input.options.chatDefaults?.[chatId] : undefined) ??
      input.options.chatDefaults?.["*"];
    const effectiveOverrides = resolveEffectiveOverrides({
      chatDefaults,
      inline: parsedOverrides,
      sticky: {
        harnessType: state.harnessType,
        model: state.model,
        personaId: state.personaId,
        provider: state.provider,
      },
    });
    const footerNote = buildProgressFooterNote({
      defaultHarness: input.options.defaultHarnessType ?? "codex",
      overrides: effectiveOverrides,
    });

    let lastEventId = state.lastEventId ?? 0;
    const renderLease: { release: (() => Promise<void>) | null } = {
      release: null,
    };
    const messagesToAppend = candidateMessages.filter(
      (item) => !messageIds.has(item.id),
    );
    const meta = extractLarkMessageMeta(message);
    const conversationName = isLarkDmMessage(message)
      ? message.author.fullName?.trim() ||
        message.author.userName?.trim() ||
        undefined
      : await resolveLarkConversationName(input.adapter, thread.id, logger);

    const forwardInput: ForwardSessionInput = {
      actorUserId: message.author.userId,
      afterEventId: lastEventId,
      chatType: meta.chatType,
      conversationName,
      executeContextMessages:
        executeContextMessages.length > 0 ? executeContextMessages : undefined,
      executeMessage: shouldStartExecution ? serializedMessage : undefined,
      harnessType: effectiveOverrides.harnessType,
      messages: messagesToAppend,
      model: effectiveOverrides.model,
      onEventId: (eventId) => {
        lastEventId = Math.max(lastEventId, eventId);
        forwardInput.afterEventId = lastEventId;
      },
      personaId: effectiveOverrides.personaId,
      provider: effectiveOverrides.provider,
      reasoning: effectiveOverrides.reasoning,
      threadId: sessionThreadKey,
      trace,
    };

    const commitMessagesAppended = async (
      result: { steering?: LarkbotAppendSteering } = {},
    ): Promise<void> => {
      const latest = (await thread.state) ?? {};
      const latestMessageIds = new Set(latest.forwardedMessageIds ?? []);
      for (const item of messagesToAppend) latestMessageIds.add(item.id);
      const steeredLive = result.steering?.status === "delivered";
      const pendingContextUpdate =
        !shouldStartExecution && messagesToAppend.length > 0 && !steeredLive
          ? {
              pendingContextMessages: mergeContextMessages("", [
                latest.pendingContextMessages ?? [],
                messagesToAppend.map(stripContextMessagePayloads),
              ]).slice(-MAX_PENDING_CONTEXT_MESSAGES),
            }
          : {};
      await thread.setState({
        forwardedMessageIds: Array.from(latestMessageIds).slice(-1000),
        historyForwarded: latest.historyForwarded || shouldIncludeContext,
        lastEventId: Math.max(latest.lastEventId ?? 0, lastEventId),
        ...pendingContextUpdate,
      });
      if (steeredLive) {
        input.metrics.incMessages(input.mode, "steered");
        await reactToLarkMessage(
          thread,
          { emoji: LARK_REACTION_STEERED, messageId: serializedMessage.id },
          logger,
        );
      }
      traceLog(input.options, "larkbot_forward_messages_committed", trace, {
        appended_message_count: messagesToAppend.length,
        forwarded_message_count: Math.min(latestMessageIds.size, 1000),
        steered_live: steeredLive,
      });
    };

    const commitExecutionStarted = async (
      execution: LarkbotExecuteSessionResponse,
    ): Promise<void> => {
      const latest = (await thread.state) ?? {};
      const latestExecutedMessageIds = new Set(latest.executedMessageIds ?? []);
      latestExecutedMessageIds.add(serializedMessage.id);
      if (!renderLease.release) {
        try {
          renderLease.release = await acquireRenderLease(input.state, thread.id);
        } catch (error) {
          traceLog(input.options, "larkbot_render_lease_acquire_failed", trace, {
            error: errorMessage(error),
          });
        }
      }
      await thread.setState({
        activeExecution: true,
        activeExecutionStartedAt: Date.now(),
        activeTurnMessageId: serializedMessage.id,
        executedMessageIds: Array.from(latestExecutedMessageIds).slice(-1000),
        ...(effectiveOverrides.harnessType
          ? { harnessType: effectiveOverrides.harnessType }
          : {}),
        lastEventId: Math.max(latest.lastEventId ?? 0, lastEventId),
        ...(effectiveOverrides.model ? { model: effectiveOverrides.model } : {}),
        pendingContextMessages: [],
        ...(effectiveOverrides.personaId
          ? { personaId: effectiveOverrides.personaId }
          : {}),
        ...(effectiveOverrides.provider
          ? { provider: effectiveOverrides.provider }
          : {}),
        renderObligation: {
          afterEventId: lastEventId,
          createdAt: Date.now(),
          executionId: execution.execution_id,
          // Recovery only needs message id/text for reactions and plain-text detection;
          // drop inlined attachment payloads so large base64 blobs are not persisted to Postgres.
          message: { ...serializedMessage, attachments: [] },
          sessionThreadKey,
        },
      });
      await indexRenderObligation(input.state, {
        options: input.options,
        threadId: thread.id,
        trace,
      });
      traceLog(input.options, "larkbot_forward_execution_committed", trace, {
        execution_id: execution.execution_id,
        executed_message_count: Math.min(latestExecutedMessageIds.size, 1000),
      });
    };

    if (!shouldStartExecution) {
      let appendResult: { steering?: LarkbotAppendSteering } = {};
      if (messagesToAppend.length > 0) {
        appendResult = await forwardToSessionApi(input.options, forwardInput, {
          onMessagesAppended: commitMessagesAppended,
        });
      }
      const steerNeedsOwnTurn =
        input.mode === "execute" &&
        !rateLimited &&
        !executedMessageIds.has(message.id) &&
        (appendResult.steering?.status === "no_active_execution" ||
          appendResult.steering?.status === "not_delivered");

      if (!steerNeedsOwnTurn) {
        input.metrics.incMessages(
          input.mode,
          appendResult.steering?.status === "delivered" ? "steered" : "appended",
        );
        traceLog(input.options, "larkbot_forward_complete", trace);
        return;
      }

      // The previous run already ended (or activeExecution state was stale), so
      // promote this explicit `@Bot`/DM turn into its own execution immediately.
      traceLog(input.options, "larkbot_steer_promoted_to_execute", trace, {
        steering_status: appendResult.steering?.status,
      });
      if (chatId) {
        releaseExecutionSlot = input.executionLimiter.acquire(chatId);
        if (!releaseExecutionSlot) {
          input.metrics.incMessages(input.mode, "rate_limited");
          await reactToLarkMessage(
            thread,
            { emoji: LARK_REACTION_RATE_LIMITED, messageId: message.id },
            logger,
          );
          return;
        }
      }
      shouldStartExecution = true;
      forwardInput.executeMessage = serializedMessage;
      forwardInput.messages = [];
      if (rawExecuteContextMessages.length > 0) {
        forwardInput.executeContextMessages = await rehydrateContextAttachments(
          rawExecuteContextMessages,
          input.options,
          channel,
        );
      }
    }

    try {
      await thread.setState({
        activeExecution: true,
        activeExecutionStartedAt: Date.now(),
        activeTurnMessageId: serializedMessage.id,
      });
      traceLog(
        input.options,
        "larkbot_forward_active_execution_marked",
        trace,
      );
      if (forwardInput.messages.length > 0) {
        await withTransientSessionApiRetry(
          () =>
            forwardToSessionApi(input.options, forwardInput, {
              onMessagesAppended: commitMessagesAppended,
            }),
          input.options,
          trace,
        );
      }
      input.metrics.incMessages(input.mode, "executed");
      slotHandedOff = true;
      scheduleExecutionRender(
        thread,
        serializedMessage,
        input,
        forwardInput,
        () => lastEventId,
        renderLease,
        trace,
        commitExecutionStarted,
        releaseExecutionSlot ?? undefined,
        footerNote,
      );
      traceLog(input.options, "larkbot_forward_complete", trace, {
        last_event_id: lastEventId,
      });
    } catch (error) {
      await renderLease.release?.();
      const latest = (await thread.state) ?? {};
      const ownsTurn =
        !latest.activeTurnMessageId ||
        latest.activeTurnMessageId === serializedMessage.id;
      await thread.setState({
        ...(ownsTurn
          ? {
              activeExecution: false,
              activeExecutionStartedAt: null,
              activeTurnMessageId: null,
            }
          : {}),
        lastEventId: Math.max(latest.lastEventId ?? 0, lastEventId),
      });
      await renderExecutionStream(
        thread,
        streamError(error),
        serializedMessage,
        input.options,
        trace,
        { footerNote, metrics: input.metrics, sessionThreadKey },
      );
      traceLog(input.options, "larkbot_forward_complete", trace, {
        latest_active_execution: latest.activeExecution === true,
        last_event_id: lastEventId,
      });
    }
  } finally {
    if (!slotHandedOff) {
      releaseExecutionSlot?.();
    }
  }
}

async function handleLarkSlashCommand(
  command: NonNullable<ReturnType<typeof parseLarkSlashCommand>>,
  thread: Thread<LarkbotThreadState>,
  message: ChatMessage,
  state: LarkbotThreadState,
  input: LarkbotRuntimeContext,
): Promise<void> {
  const logger = input.options.logger ?? noopLogger;
  const sessionKey = resolveSessionThreadKey(thread.id, state.sessionEpoch);
  if (command.kind === "new") {
    const nextEpoch = (state.sessionEpoch ?? 0) + 1;
    await thread.setState({
      activeExecution: false,
      activeExecutionStartedAt: null,
      activeTurnMessageId: null,
      executedMessageIds: [],
      forwardedMessageIds: [],
      historyForwarded: false,
      lastEventId: 0,
      pendingContextMessages: [],
      renderObligation: null,
      sessionEpoch: nextEpoch,
    });
    await reactToLarkMessage(
      thread,
      { emoji: LARK_REACTION_DONE, messageId: message.id },
      logger,
    );
    await thread.post(
      "Started a new session. Your next message will open a fresh context.",
    );
    return;
  }
  if (command.kind === "status") {
    const active = hasLiveActiveExecution(
      state,
      input.options.activeExecutionTtlMs ?? ACTIVE_EXECUTION_TTL_MS,
    );
    const harness =
      state.harnessType ?? input.options.defaultHarnessType ?? "codex";
    const lines = [
      "**Centaur Session Status**",
      `- Session: \`${sessionKey}\``,
      `- Harness: \`${harness}\`${state.model ? ` · Model: \`${state.model}\`` : ""}${state.personaId ? ` · Persona: \`${state.personaId}\`` : ""}`,
      `- Running: ${active ? "yes" : "idle"}`,
    ];
    await thread.post(lines.join("\n"));
    return;
  }
  const helpLines = [
    "**Centaur Lark Commands & Flags**",
    "- **Stop active run**: reply `stop` / `停止` or click **⏹ Stop** on the progress card",
    "- **Session commands**: `/new` (or `/reset`) start fresh session · `/status` show current session · `/help` show this message",
    "- **Inline flags**: `--claude` / `--codex` · `--opus` / `--sonnet` / `--model <id>` · `-rsn <low|medium|high|xhigh>` · `--persona <id>`",
    "- **Plain text**: include `plain text only` or `纯文本` to skip cards",
  ];
  await thread.post(helpLines.join("\n"));
}

function buildProgressFooterNote(input: {
  defaultHarness: string;
  overrides: {
    harnessType?: string;
    model?: string;
    personaId?: string;
    reasoning?: string;
  };
}): string | undefined {
  const parts: string[] = [];
  const harness = input.overrides.harnessType ?? input.defaultHarness;
  if (harness) parts.push(harness);
  if (input.overrides.model) parts.push(input.overrides.model);
  if (input.overrides.reasoning) parts.push(`rsn:${input.overrides.reasoning}`);
  if (input.overrides.personaId) parts.push(`persona:${input.overrides.personaId}`);
  return parts.length > 0 ? parts.join(" · ") : undefined;
}

function scheduleExecutionRender(
  thread: Thread<LarkbotThreadState>,
  message: LarkbotApiMessage,
  runtime: LarkbotRuntimeContext,
  input: ForwardSessionInput,
  getLastEventId: () => number,
  renderLease: { release: (() => Promise<void>) | null },
  trace?: LarkbotTrace,
  onExecutionStarted?: (
    execution: LarkbotExecuteSessionResponse,
  ) => Promise<void>,
  onSettled?: () => void,
  footerNote?: string,
): void {
  const { metrics, options } = runtime;
  const promise = (async () => {
    metrics.incLiveRenders();
    try {
      let attempt = 0;
      while (true) {
        const result = await renderExecutionAttempt(
          thread,
          message,
          runtime,
          input,
          getLastEventId,
          trace,
          onExecutionStarted,
          footerNote,
        );
        if (result === "complete") return;
        if (attempt >= RENDER_RETRY_MAX_ATTEMPTS) {
          traceLog(options, "larkbot_render_retries_exhausted", trace, {
            retry_attempts: attempt,
          });
          const latest = (await thread.state) ?? {};
          const ownsTurn =
            !latest.activeTurnMessageId ||
            latest.activeTurnMessageId === message.id;
          await thread.setState({
            ...(ownsTurn
              ? {
                  activeExecution: false,
                  activeExecutionStartedAt: null,
                  activeTurnMessageId: null,
                  renderObligation: null,
                }
              : {}),
            lastEventId: Math.max(latest.lastEventId ?? 0, getLastEventId()),
          });
          await renderExecutionStream(
            thread,
            streamError(
              new Error(
                "Streaming retries exhausted; giving up on rendering this run.",
              ),
            ),
            message,
            options,
            trace,
            { footerNote, metrics, sessionThreadKey: input.threadId },
          ).catch(() => undefined);
          return;
        }
        const delayMs = renderRetryDelayMs(attempt);
        attempt += 1;
        traceLog(options, "larkbot_render_retry_scheduled", trace, {
          retry_delay_ms: delayMs,
          retry_attempt: attempt,
        });
        await sleep(delayMs);
      }
    } catch (error) {
      (options.logger ?? noopLogger).error("larkbot_render_unrecoverable_failure", {
        error: errorMessage(error),
        message_id: message.id,
        thread_id: thread.id,
      });
      await thread
        .post(
          `Failed to render response (${errorMessage(error)}). Please try again.`,
        )
        .catch(() => undefined);
    } finally {
      metrics.decLiveRenders();
      await renderLease.release?.();
      onSettled?.();
    }
  })();
  backgroundWaitUntil(runtime.trackTask(promise));
}

/**
 * Treat a persisted `activeExecution` flag as live only while its timestamp is
 * within the TTL so a crash mid-handoff cannot wedge the thread forever.
 */
export function hasLiveActiveExecution(
  state: Pick<
    LarkbotThreadState,
    "activeExecution" | "activeExecutionStartedAt"
  >,
  ttlMs: number,
  nowEpochMs = Date.now(),
): boolean {
  if (state.activeExecution !== true) return false;
  if (typeof state.activeExecutionStartedAt !== "number") return false;
  return nowEpochMs - state.activeExecutionStartedAt <= ttlMs;
}

async function withTransientSessionApiRetry<T>(
  operation: () => Promise<T>,
  options: LarkbotOptions,
  trace?: LarkbotTrace,
): Promise<T> {
  for (let attempt = 0; ; attempt++) {
    try {
      return await operation();
    } catch (error) {
      const delayMs = FORWARD_RETRY_DELAYS_MS[attempt];
      if (delayMs === undefined || !isRetryableSessionApiError(error)) {
        throw error;
      }
      traceLog(options, "larkbot_forward_transient_retry", trace, {
        attempt: attempt + 1,
        delay_ms: delayMs,
        error: errorMessage(error),
      });
      await sleep(delayMs);
    }
  }
}

async function renderExecutionAttempt(
  thread: Thread<LarkbotThreadState>,
  message: LarkbotApiMessage,
  runtime: LarkbotRuntimeContext,
  input: ForwardSessionInput,
  getLastEventId: () => number,
  trace?: LarkbotTrace,
  onExecutionStarted?: (
    execution: LarkbotExecuteSessionResponse,
  ) => Promise<void>,
  footerNote?: string,
): Promise<"complete" | "retry"> {
  const { metrics, options } = runtime;
  let rendered = false;
  let retry = false;
  try {
    await renderExecutionStream(
      thread,
      streamSessionAfterHandoff(options, input, onExecutionStarted, metrics),
      message,
      options,
      trace,
      { footerNote, metrics, sessionThreadKey: input.threadId },
    );
    rendered = true;
    traceLog(options, "larkbot_render_complete", trace);
    return "complete";
  } catch (error) {
    if (isRetryableSessionApiError(error)) {
      retry = true;
      traceLog(options, "larkbot_render_deferred", trace, {
        error: errorMessage(error),
        last_event_id: getLastEventId(),
      });
      return "retry";
    }
    traceLog(options, "larkbot_render_failed", trace, {
      error: errorMessage(error),
    });
    throw error;
  } finally {
    const latest = (await thread.state) ?? {};
    const ownsTurn =
      !latest.activeTurnMessageId || latest.activeTurnMessageId === message.id;
    const clearObligation = rendered || !retry;
    await thread.setState({
      ...(ownsTurn
        ? {
            activeExecution: retry,
            activeExecutionStartedAt: retry ? Date.now() : null,
            activeTurnMessageId: retry ? message.id : null,
            ...(clearObligation ? { renderObligation: null } : {}),
          }
        : {}),
      lastEventId: Math.max(latest.lastEventId ?? 0, getLastEventId()),
    });
    traceLog(options, "larkbot_render_finalized", trace, {
      obligation_cleared: ownsTurn && clearObligation,
      owns_turn: ownsTurn,
      retry_scheduled: retry,
      last_event_id: getLastEventId(),
    });
  }
}

function scheduleRenderObligationRecovery(
  chat: Chat<Record<string, Adapter>, LarkbotThreadState>,
  state: StateAdapter,
  options: LarkbotOptions,
  connectState: () => Promise<void>,
  metrics: LarkbotMetrics,
  trackTask: <T>(promise: Promise<T>) => Promise<T>,
): void {
  backgroundWaitUntil(
    trackTask(
      recoverRenderObligationsWithRetry(
        chat,
        state,
        options,
        connectState,
        metrics,
      ),
    ),
  );
}

async function recoverRenderObligationsWithRetry(
  chat: Chat<Record<string, Adapter>, LarkbotThreadState>,
  state: StateAdapter,
  options: LarkbotOptions,
  connectState: () => Promise<void>,
  metrics: LarkbotMetrics,
): Promise<void> {
  await connectState();
  const threadFailures = new Map<string, number>();
  let attempt = 0;
  while (true) {
    try {
      const deferredCount = await recoverRenderObligations(
        chat,
        state,
        options,
        metrics,
        threadFailures,
      );
      if (deferredCount === 0) return;
      const delayMs = renderRetryDelayMs(attempt);
      attempt += 1;
      traceLog(
        options,
        "larkbot_render_recovery_retry_scheduled",
        undefined,
        {
          deferred_count: deferredCount,
          retry_delay_ms: delayMs,
          retry_attempt: attempt,
        },
      );
      await sleep(delayMs);
    } catch (error) {
      traceLog(options, "larkbot_render_recovery_failed", undefined, {
        error: errorMessage(error),
      });
      return;
    }
  }
}

async function recoverRenderObligations(
  chat: Chat<Record<string, Adapter>, LarkbotThreadState>,
  state: StateAdapter,
  options: LarkbotOptions,
  metrics: LarkbotMetrics,
  threadFailures: Map<string, number>,
): Promise<number> {
  const startedAtMs = nowMs();
  await chat.initialize();
  const indexedThreadIds = await state.getList<string>(
    RENDER_OBLIGATION_INDEX_KEY,
  );
  const threadIds = Array.from(new Set(indexedThreadIds));
  const maxAgeMs =
    options.renderRecoveryMaxObligationAgeMs ??
    RENDER_RECOVERY_MAX_OBLIGATION_AGE_MS;
  const maxFailures =
    options.renderRecoveryMaxThreadFailures ??
    RENDER_RECOVERY_MAX_THREAD_FAILURES;
  let deferredCount = 0;
  traceLog(options, "larkbot_render_recovery_scan", undefined, {
    obligation_count: threadIds.length,
    phase_ms: elapsedMs(startedAtMs),
  });

  for (const threadId of threadIds) {
    try {
      const thread = chat.thread(threadId);
      const threadState = await thread.state;
      const obligation = threadState?.renderObligation;
      if (!obligation) {
        threadFailures.delete(threadId);
        continue;
      }

      if (
        typeof obligation.createdAt === "number" &&
        Date.now() - obligation.createdAt > maxAgeMs
      ) {
        traceLog(options, "larkbot_render_recovery_expired", undefined, {
          age_ms: Date.now() - obligation.createdAt,
          thread_id: threadId,
        });
        await thread.setState({
          activeExecution: false,
          activeExecutionStartedAt: null,
          activeTurnMessageId: null,
          renderObligation: null,
        });
        threadFailures.delete(threadId);
        continue;
      }

      const releaseLease = await tryAcquireRenderLease(state, threadId);
      if (!releaseLease) {
        traceLog(
          options,
          "larkbot_render_recovery_lease_skipped",
          undefined,
          { thread_id: threadId },
        );
        continue;
      }

      try {
        const leasedObligation = (await thread.state)?.renderObligation;
        if (!leasedObligation) {
          traceLog(
            options,
            "larkbot_render_recovery_obligation_gone",
            undefined,
            { thread_id: threadId },
          );
          threadFailures.delete(threadId);
          continue;
        }
        const deferred = await withTimeout(
          recoverRenderObligation(
            chat,
            options,
            metrics,
            threadId,
            leasedObligation,
          ),
          RENDER_RECOVERY_THREAD_TIMEOUT_MS,
          `recover render obligation ${threadId}`,
        );
        if (deferred) {
          deferredCount += 1;
        } else {
          threadFailures.delete(threadId);
        }
      } finally {
        await releaseLease();
      }
    } catch (error) {
      const failures = (threadFailures.get(threadId) ?? 0) + 1;
      threadFailures.set(threadId, failures);
      traceLog(options, "larkbot_render_recovery_thread_failed", undefined, {
        error: errorMessage(error),
        failures,
        max_failures: maxFailures,
        thread_id: threadId,
      });
      if (failures >= maxFailures || !isRetryableSessionApiError(error)) {
        // Drop poison-pill obligations (e.g. bot kicked from chat) to prevent
        // an infinite 5-second retry loop.
        await chat
          .thread(threadId)
          .setState({
            activeExecution: false,
            activeExecutionStartedAt: null,
            activeTurnMessageId: null,
            renderObligation: null,
          })
          .catch(() => undefined);
        threadFailures.delete(threadId);
      } else {
        deferredCount += 1;
      }
    }
  }
  return deferredCount;
}

async function recoverRenderObligation(
  chat: Chat<Record<string, Adapter>, LarkbotThreadState>,
  options: LarkbotOptions,
  metrics: LarkbotMetrics,
  threadId: string,
  obligation: LarkbotRenderObligation,
): Promise<boolean> {
  const sessionThreadKey = obligation.sessionThreadKey ?? threadId;
  const trace: LarkbotTrace = {
    includeContext: false,
    messageId: obligation.message.id,
    mode: "execute",
    openStream: true,
    startedAtMs: nowMs(),
    threadId: sessionThreadKey,
  };
  const thread = chat.thread(threadId);
  const threadState = (await thread.state) ?? {};
  let lastEventId = Math.max(
    threadState.lastEventId ?? 0,
    obligation.afterEventId,
  );
  const input: ForwardSessionInput = {
    afterEventId: lastEventId,
    executionId: obligation.executionId,
    messages: [],
    onEventId: (eventId) => {
      lastEventId = Math.max(lastEventId, eventId);
    },
    threadId: sessionThreadKey,
    trace,
  };

  let openedStream: AsyncIterable<LarkbotRendererSource>;
  try {
    openedStream = await openSessionEventStream(options, input);
  } catch (error) {
    const retryable = isRetryableSessionApiError(error);
    traceLog(options, "larkbot_render_recovery_deferred", trace, {
      error: errorMessage(error),
      last_event_id: lastEventId,
      retryable,
    });
    if (retryable) return true;
    await renderExecutionStream(
      thread,
      streamError(error),
      obligation.message,
      options,
      trace,
      { metrics, sessionThreadKey },
    ).catch(() => undefined);
    await thread.setState({
      activeExecution: false,
      activeExecutionStartedAt: null,
      activeTurnMessageId: null,
      lastEventId,
      renderObligation: null,
    });
    return false;
  }

  let rendered = false;
  metrics.incLiveRenders();
  metrics.incEventStreams();
  try {
    await thread.setState({
      activeExecution: true,
      activeExecutionStartedAt: Date.now(),
      activeTurnMessageId: obligation.message.id,
      lastEventId,
    });
    await renderExecutionStream(
      thread,
      streamOpenedSession(input, openedStream),
      obligation.message,
      options,
      trace,
      { metrics, sessionThreadKey },
    );
    rendered = true;
    traceLog(options, "larkbot_render_recovery_complete", trace);
  } catch (error) {
    traceLog(options, "larkbot_render_recovery_render_failed", trace, {
      error: errorMessage(error),
    });
    throw error;
  } finally {
    metrics.decEventStreams();
    metrics.decLiveRenders();
    const latest = (await thread.state) ?? {};
    const ownsTurn =
      !latest.activeTurnMessageId ||
      latest.activeTurnMessageId === obligation.message.id;
    await thread.setState({
      ...(ownsTurn
        ? {
            activeExecution: false,
            activeExecutionStartedAt: null,
            activeTurnMessageId: null,
            ...(rendered ? { renderObligation: null } : {}),
          }
        : {}),
      lastEventId: Math.max(latest.lastEventId ?? 0, lastEventId),
    });
    traceLog(options, "larkbot_render_recovery_finalized", trace, {
      obligation_cleared: ownsTurn && rendered,
      last_event_id: lastEventId,
    });
  }
  return false;
}

async function indexRenderObligation(
  state: StateAdapter,
  input: {
    options: LarkbotOptions;
    threadId: string;
    trace?: LarkbotTrace;
  },
): Promise<void> {
  for (let attempt = 1; ; attempt++) {
    try {
      await state.appendToList(RENDER_OBLIGATION_INDEX_KEY, input.threadId, {
        maxLength: RENDER_OBLIGATION_INDEX_MAX_LENGTH,
        ttlMs: RENDER_INDEX_TTL_MS,
      });
      break;
    } catch (error) {
      if (
        isRetryablePostgresConflict(error) &&
        attempt < RENDER_INDEX_APPEND_MAX_ATTEMPTS
      ) {
        await sleep(
          RENDER_INDEX_APPEND_BACKOFF_MS * attempt * (0.5 + Math.random()),
        );
        continue;
      }
      (input.options.logger ?? noopLogger).warn(
        "larkbot_render_obligation_index_failed",
        {
          attempts: attempt,
          error: errorMessage(error),
          thread_id: input.threadId,
        },
      );
      return;
    }
  }
  traceLog(input.options, "larkbot_render_obligation_indexed", input.trace);
}

function isRetryablePostgresConflict(error: unknown): boolean {
  const code = (error as { code?: unknown } | null)?.code;
  return code === "40P01" || code === "40001";
}

async function* streamOpenedSession(
  input: Pick<ForwardSessionInput, "threadId" | "trace">,
  stream: AsyncIterable<LarkbotRendererSource>,
): AsyncIterable<LarkbotRendererSource> {
  yield startingStreamNotification(input.threadId);
  for await (const event of stream) yield event;
}

function renderRecoveryLeaseKey(threadId: string): string {
  return `larkbot:render:lease:${threadId}`;
}

async function acquireRenderLease(
  state: StateAdapter,
  threadId: string,
): Promise<() => Promise<void>> {
  const key = renderRecoveryLeaseKey(threadId);
  const token = randomUUID();
  await state.set(key, token, RENDER_RECOVERY_LEASE_TTL_MS);
  return createRenderLeaseHandle(state, key, token);
}

async function tryAcquireRenderLease(
  state: StateAdapter,
  threadId: string,
): Promise<(() => Promise<void>) | null> {
  const key = renderRecoveryLeaseKey(threadId);
  const token = randomUUID();
  const acquired = await state.setIfNotExists(
    key,
    token,
    RENDER_RECOVERY_LEASE_TTL_MS,
  );
  if (!acquired) return null;
  return createRenderLeaseHandle(state, key, token);
}

function createRenderLeaseHandle(
  state: StateAdapter,
  key: string,
  token: string,
): () => Promise<void> {
  const refresh = setInterval(() => {
    void state
      .get<string>(key)
      .then((current) =>
        current === token
          ? state.set(key, token, RENDER_RECOVERY_LEASE_TTL_MS)
          : undefined,
      )
      .catch(() => undefined);
  }, RENDER_LEASE_REFRESH_INTERVAL_MS);
  refresh.unref?.();
  return async () => {
    clearInterval(refresh);
    try {
      const current = await state.get<string>(key);
      if (current === token) await state.delete(key);
    } catch {
      // TTL expiry is the backstop.
    }
  };
}

type RenderExecutionExtras = {
  footerNote?: string;
  metrics?: LarkbotMetrics;
  sessionThreadKey?: string;
};

type ExecutionTerminalFlags = {
  failed: boolean;
  interrupted: boolean;
};

async function renderExecutionStream(
  thread: Thread,
  stream: AsyncIterable<LarkbotRendererSource>,
  message: LarkbotApiMessage,
  options: LarkbotOptions,
  trace?: LarkbotTrace,
  extras: RenderExecutionExtras = {},
): Promise<void> {
  const logger = options.logger ?? noopLogger;
  const channel = getAdapterChannel(thread.adapter);
  const terminalFlags: ExecutionTerminalFlags = {
    failed: false,
    interrupted: false,
  };
  const trackedStream = observeTerminalEvents(stream, terminalFlags);

  if (isPlainTextOnlyRequest(message.text)) {
    const narrator = LarkNarrator.start(thread, message, {
      channel,
      footerNote: extras.footerNote,
      logger,
      onCardkitFallback: () => extras.metrics?.incCardkitFallbacks(),
      replyInThread: options.replyInThread,
      sessionThreadKey: extras.sessionThreadKey ?? thread.id,
      useProgressCard: false,
    });
    try {
      await renderPlainTextExecutionStream(
        thread,
        observeLarkProgressSource(trackedStream, narrator),
        options,
        terminalFlags,
        trace,
      );
      await narrator.finish(
        terminalFlags.interrupted
          ? "stopped"
          : terminalFlags.failed
            ? "failed"
            : "done",
      );
    } catch (error) {
      await narrator.finish(
        isRetryableSessionApiError(error) ? "retrying" : "failed",
      );
      throw error;
    }
    return;
  }

  const narrator = LarkNarrator.start(thread, message, {
    channel,
    footerNote: extras.footerNote,
    logger,
    onCardkitFallback: () => extras.metrics?.incCardkitFallbacks(),
    replyInThread: options.replyInThread,
    sessionThreadKey: extras.sessionThreadKey ?? thread.id,
    useProgressCard: options.streamAnswers !== false,
  });
  try {
    await renderSplitExecutionStreams(
      thread,
      observeLarkProgressSource(trackedStream, narrator),
      options,
      narrator,
      terminalFlags,
      channel,
      extras.metrics,
    );
    await narrator.finish(
      terminalFlags.interrupted
        ? "stopped"
        : terminalFlags.failed
          ? "failed"
          : "done",
    );
  } catch (error) {
    await narrator.finish(
      isRetryableSessionApiError(error) ? "retrying" : "failed",
    );
    throw error;
  }
}

async function* observeTerminalEvents(
  source: AsyncIterable<LarkbotRendererSource>,
  flags: ExecutionTerminalFlags,
): AsyncIterable<LarkbotRendererSource> {
  for await (const event of source) {
    if (event && typeof event === "object") {
      const eventKind =
        "eventKind" in event && typeof event.eventKind === "string"
          ? event.eventKind
          : "event" in event && typeof event.event === "string"
            ? event.event
            : "";
      if (
        eventKind === "session.execution_failed" ||
        eventKind === "session.stream_error"
      ) {
        flags.failed = true;
      } else if (eventKind === "session.execution_cancelled") {
        flags.interrupted = true;
      }
    }
    yield event;
  }
}

async function renderSplitExecutionStreams(
  thread: Thread,
  stream: AsyncIterable<LarkbotRendererSource>,
  options: LarkbotOptions,
  narrator: LarkNarrator,
  terminalFlags: ExecutionTerminalFlags,
  channel: LarkChannelLike | null,
  metrics?: LarkbotMetrics,
): Promise<void> {
  const answerText = new AsyncTextQueue();
  const answerPostRef: { current: Promise<unknown> | null } = { current: null };
  let sourceFailed = false;
  let probeBuffer = "";
  let streamingStarted = false;
  let cardBufferMode = false;
  let bufferedCardAnswer = "";

  const startStreamingText = (initialText: string): void => {
    streamingStarted = true;
    narrator.markAnswerStarted();
    answerPostRef.current = streamAnswerToThread(
      thread,
      answerText,
      options,
      metrics,
    );
    answerPostRef.current.catch(() => undefined);
    if (initialText) answerText.push(initialText);
  };

  try {
    for await (const chunk of harnessToChatSdkStream(
      stream,
      rendererOptions(options, narrator, terminalFlags),
    )) {
      if (chunk.type === "markdown_text") {
        if (cardBufferMode) {
          bufferedCardAnswer += chunk.text;
          continue;
        }
        if (streamingStarted) {
          if (containsLarkCardFence(chunk.text)) {
            // A ```lark-card block started after streamed prose: finish the
            // prose stream and buffer the remainder for native card delivery.
            const fenceIdx = chunk.text.indexOf("```lark-card");
            const before = chunk.text.slice(0, fenceIdx);
            if (before) answerText.push(before);
            answerText.end();
            cardBufferMode = true;
            bufferedCardAnswer = chunk.text.slice(fenceIdx);
            continue;
          }
          answerText.push(chunk.text);
          continue;
        }
        probeBuffer += chunk.text;
        if (containsLarkCardFence(probeBuffer)) {
          cardBufferMode = true;
          bufferedCardAnswer = probeBuffer;
          probeBuffer = "";
          narrator.markAnswerStarted();
          continue;
        }
        if (
          startsWithLarkCardFence(probeBuffer) &&
          probeBuffer.trimStart().length < LARK_CARD_FENCE_PROBE_CHARS
        ) {
          continue;
        }
        startStreamingText(probeBuffer);
        probeBuffer = "";
        continue;
      }
      narrator.update(chunk);
    }

    if (probeBuffer) {
      if (containsLarkCardFence(probeBuffer)) {
        cardBufferMode = true;
        bufferedCardAnswer = probeBuffer;
      } else {
        startStreamingText(probeBuffer);
      }
      probeBuffer = "";
    }
  } catch (error) {
    sourceFailed = true;
    throw error;
  } finally {
    answerText.end();
    if (answerPostRef.current) {
      if (sourceFailed) await answerPostRef.current.catch(() => undefined);
      else await answerPostRef.current;
    }
  }

  if (cardBufferMode && bufferedCardAnswer.trim()) {
    await deliverBufferedLarkCardAnswer(
      thread,
      bufferedCardAnswer,
      channel,
      options,
      metrics,
    );
  }
}

async function deliverBufferedLarkCardAnswer(
  thread: Thread,
  markdown: string,
  channel: LarkChannelLike | null,
  options: LarkbotOptions,
  metrics?: LarkbotMetrics,
): Promise<{ cardsSent: number; lastMessageId?: string; usedFallback: boolean }> {
  const logger = options.logger ?? noopLogger;
  const { prose, cards } = extractLarkCards(markdown);
  const { chatId, rootId } = parseLarkThreadKey(thread.id);
  const sendOpts = rootId
    ? {
        replyTo: rootId,
        ...(options.replyInThread ? { replyInThread: true } : {}),
      }
    : undefined;

  let cardsSent = 0;
  let usedFallback = false;
  let lastMessageId: string | undefined;

  if (prose) {
    const posted = await thread.adapter.postMessage(thread.id, { raw: prose });
    lastMessageId = posted.id;
  }

  for (const extracted of cards) {
    if (extracted.card && chatId && typeof channel?.send === "function") {
      try {
        const res = await channel.send(
          chatId,
          { card: extracted.card },
          sendOpts,
        );
        lastMessageId = res.messageId;
        cardsSent += 1;
        metrics?.incNativeCards("sent");
        continue;
      } catch (error) {
        logger.warn("larkbot_native_card_send_fallback", {
          error: errorMessage(error),
          thread_id: thread.id,
        });
        metrics?.incNativeCards("fallback");
        usedFallback = true;
      }
    } else if (extracted.error) {
      logger.warn("larkbot_native_card_invalid", {
        error: extracted.error,
        thread_id: thread.id,
      });
      metrics?.incNativeCards("invalid");
      usedFallback = true;
    }

    const fallback = extracted.fallbackMarkdown.trim();
    if (fallback) {
      const posted = await thread.adapter.postMessage(thread.id, {
        raw: fallback,
      });
      lastMessageId = posted.id;
    }
  }

  return { cardsSent, lastMessageId, usedFallback };
}

/**
 * Deliver answer text to a Lark thread.
 *
 * By default (`streamAnswers !== false`) uses `adapter.stream` for native Lark
 * CardKit 2.0 typewriter streaming with automatic 30k-char card rollover. If
 * streaming fails before consuming any chunk (e.g. the app lacks `cardkit`
 * permissions), falls back cleanly to a single `postMessage` markdown send
 * (which `LarkChannel` splits with code-fence awareness).
 */
export async function streamAnswerToThread(
  thread: Thread,
  source: AsyncIterable<string>,
  options: LarkbotOptions,
  metrics?: LarkbotMetrics,
): Promise<void> {
  const logger = options.logger ?? noopLogger;
  const useStreaming =
    options.streamAnswers !== false &&
    typeof thread.adapter.stream === "function";

  if (!useStreaming) {
    const text = await collectText(source);
    if (text.trim()) {
      await thread.adapter.postMessage(thread.id, { raw: text });
    }
    return;
  }

  let consumedAnyChunk = false;
  const iterator = source[Symbol.asyncIterator]();
  const trackedSource: AsyncIterable<string> = {
    [Symbol.asyncIterator]() {
      return {
        async next() {
          const result = await iterator.next();
          if (!result.done) consumedAnyChunk = true;
          return result;
        },
      };
    },
  };

  try {
    await thread.adapter.stream!(thread.id, trackedSource);
  } catch (error) {
    // CardKit streaming starts the card before pulling the first chunk. When
    // startup fails before any chunk is consumed, degrade cleanly to postMessage.
    if (!consumedAnyChunk) {
      metrics?.incCardkitFallbacks();
      logger.warn("larkbot_answer_stream_fallback", {
        error: errorMessage(error),
        thread_id: thread.id,
      });
      const text = await collectRemainingText(iterator);
      if (text.trim()) {
        await thread.adapter.postMessage(thread.id, { raw: text });
      }
      return;
    }
    throw error;
  }
}

async function collectText(source: AsyncIterable<string>): Promise<string> {
  let out = "";
  for await (const chunk of source) {
    out += chunk;
  }
  return out;
}

async function collectRemainingText(
  iterator: AsyncIterator<string>,
): Promise<string> {
  let out = "";
  while (true) {
    const result = await iterator.next();
    if (result.done) break;
    out += result.value;
  }
  return out;
}

async function renderPlainTextExecutionStream(
  thread: Thread,
  stream: AsyncIterable<LarkbotRendererSource>,
  options: LarkbotOptions,
  terminalFlags: ExecutionTerminalFlags,
  trace?: LarkbotTrace,
): Promise<void> {
  const fallback = new LarkRenderFallback();
  const chatStream = fallback.collectChatSdk(
    harnessToChatSdkStream(
      fallback.collectSource(stream),
      rendererOptions(options, undefined, terminalFlags),
    ),
  );
  for await (const _chunk of chatStream) {
    // Exhaust stream while fallback collects markdown/terminal output.
  }
  const rawFinal = fallback.text();
  if (!rawFinal && terminalFlags.interrupted) {
    return;
  }
  const text = truncateText(
    rawFinal || "Execution completed, but no final text was captured.",
    LARK_PLAIN_TEXT_MAX_CHARS,
    "Lark final answer",
  );
  traceLog(options, "larkbot_render_plain_text_final", trace, {
    chars: text.length,
  });
  await thread.post(text);
}

class LarkRenderFallback {
  private markdownText = "";
  private terminalText = "";

  async *collectSource(
    stream: AsyncIterable<LarkbotRendererSource>,
  ): AsyncIterable<LarkbotRendererSource> {
    for await (const event of stream) {
      this.captureTerminalText(event);
      yield event;
    }
  }

  async *collectChatSdk(
    stream: AsyncIterable<ChatSDKStreamChunk>,
  ): AsyncIterable<ChatSDKStreamChunk> {
    for await (const chunk of stream) {
      if (chunk.type === "markdown_text") this.markdownText += chunk.text;
      yield chunk;
    }
  }

  text(): string {
    return (this.terminalText || this.markdownText).trim();
  }

  private captureTerminalText(event: LarkbotRendererSource): void {
    if (!event || typeof event !== "object") return;
    const eventKind = String(
      "eventKind" in event
        ? event.eventKind
        : "event" in event
          ? event.event
          : "",
    );
    if (
      eventKind !== "session.execution_completed" &&
      eventKind !== "session.execution_cancelled" &&
      !isTerminalCodexAppServerEvent(event)
    ) {
      return;
    }
    const data =
      "data" in event && event.data && typeof event.data === "object"
        ? event.data
        : event;
    const text = terminalResultText(data);
    if (text) this.terminalText = text;
  }
}

function isTerminalCodexAppServerEvent(event: unknown): boolean {
  if (!event || typeof event !== "object") return false;
  const type = (event as { type?: unknown }).type;
  return type === "result" || type === "turn.done" || type === "turn.completed";
}

function terminalResultText(event: unknown): string {
  if (!event || typeof event !== "object") return "";
  for (const key of ["result", "result_text", "text", "final_text"]) {
    const value = (event as Record<string, unknown>)[key];
    if (typeof value !== "string") continue;
    const resultText = value.trim();
    if (resultText) return resultText;
  }
  return "";
}

function isPlainTextOnlyRequest(text: string): boolean {
  const normalized = text.toLowerCase();
  return (
    /\bplain\s+text\s+only\b/.test(normalized) ||
    /\bno\s+interactive\s+blocks?\b/.test(normalized) ||
    /\bno\s+dashboards?\b/.test(normalized) ||
    /纯文本|不要卡片|不用卡片/.test(text)
  );
}

function truncateText(value: string, maxChars: number, label: string): string {
  if (value.length <= maxChars) return value;
  let omitted = value.length - maxChars;
  while (true) {
    const suffix = `\n[truncated ${omitted} chars from ${label}]`;
    const keep = Math.max(0, maxChars - suffix.length);
    const actualOmitted = value.length - keep;
    if (actualOmitted === omitted) {
      return `${sliceSurrogateSafe(value, keep).trimEnd()}${suffix}`;
    }
    omitted = actualOmitted;
  }
}

async function* streamSessionAfterHandoff(
  options: LarkbotOptions,
  input: ForwardSessionInput,
  onExecutionStarted?: (
    execution: LarkbotExecuteSessionResponse,
  ) => Promise<void>,
  metrics?: LarkbotMetrics,
): AsyncIterable<LarkbotRendererSource> {
  yield startingStreamNotification(input.threadId);
  traceLog(options, "larkbot_stream_heartbeat_emitted", input.trace);

  if (input.executeMessage) {
    try {
      const execution = await executeSessionTurn(options, input);
      if (execution) {
        input.executionId = execution.execution_id;
        await onExecutionStarted?.(execution);
        input.executeMessage = undefined;
        input.executeContextMessages = undefined;
      }
    } catch (error) {
      traceLog(options, "larkbot_forward_failed", input.trace, {
        error: errorMessage(error),
      });
      if (isRetryableSessionApiError(error)) throw error;
      yield sessionStreamError(error);
      return;
    }
  }

  let stream: AsyncIterable<LarkbotRendererSource>;
  try {
    stream = await openSessionEventStream(options, input);
  } catch (error) {
    traceLog(options, "larkbot_forward_failed", input.trace, {
      error: errorMessage(error),
    });
    if (isRetryableSessionApiError(error)) throw error;
    yield sessionStreamError(error);
    return;
  }

  metrics?.incEventStreams();
  try {
    for await (const event of stream) yield event;
  } finally {
    metrics?.decEventStreams();
  }
}

async function* streamError(
  error: unknown,
): AsyncIterable<LarkbotRendererSource> {
  yield sessionStreamError(error);
}

function backgroundWaitUntil(promise: Promise<unknown>): void {
  void promise.catch(() => undefined);
}

function rendererOptions(
  options: LarkbotOptions,
  narrator?: LarkNarrator,
  terminalFlags?: ExecutionTerminalFlags,
): CodexAppServerToChatStreamOptions {
  const mapper = options.mapper;
  return {
    ...mapper,
    preStreamGraceMs: 0,
    silentInterrupt: true,
    async onRendererEvent(event: RendererEvent) {
      await mapper?.onRendererEvent?.(event);
      if (event.type === "renderer.status") {
        narrator?.status(event.status);
      } else if (event.type === "renderer.done") {
        if (terminalFlags && "interrupted" in event && event.interrupted === true) {
          terminalFlags.interrupted = true;
        }
      }
    },
  };
}

async function handleLarkCardAction(
  evt: LarkCardActionEvent,
  chat: Chat<Record<string, Adapter>, LarkbotThreadState>,
  runtime: LarkbotRuntimeContext,
): Promise<Record<string, unknown> | void> {
  const { metrics, options } = runtime;
  const logger = options.logger ?? noopLogger;
  const rawValue = evt.action?.value;
  let value: Record<string, unknown> | null = null;
  if (isJsonObject(rawValue)) {
    value = rawValue;
  } else if (typeof rawValue === "string") {
    try {
      const parsed = JSON.parse(rawValue);
      if (isJsonObject(parsed)) value = parsed;
    } catch {
      value = null;
    }
  }
  const action = stringValue(value?.action);
  if (!action) return;

  const chatId = evt.chatId || parseLarkThreadKey(stringValue(value?.threadId) ?? "").chatId || "";
  if (
    !isAllowedLarkCardOperator(
      { chatId, operatorOpenId: evt.operator?.openId ?? "" },
      options,
    )
  ) {
    metrics.incCardActions(action, "denied");
    return {
      toast: { type: "error", content: "You are not authorized for this action." },
    };
  }

  if (action === "stop_execution") {
    const threadId = stringValue(value?.threadId);
    const sessionThreadKey = stringValue(value?.sessionThreadKey) ?? threadId;
    if (!sessionThreadKey) {
      metrics.incCardActions(action, "invalid");
      return { toast: { type: "warning", content: "Missing session reference." } };
    }
    try {
      await interruptSessionExecution(
        options,
        sessionThreadKey,
        `Interrupted via Stop button by Lark user ${evt.operator.openId}`,
      );
      if (threadId) {
        await chat
          .thread(threadId)
          .setState({
            activeExecution: false,
            activeExecutionStartedAt: null,
            activeTurnMessageId: null,
            renderObligation: null,
          })
          .catch(() => undefined);
      }
      metrics.incCardActions(action, "ok");
      return {
        toast: { type: "info", content: "Stopping execution..." },
      };
    } catch (error) {
      logger.warn("larkbot_card_action_stop_failed", {
        error: errorMessage(error),
        operator_open_id: evt.operator.openId,
        thread_id: sessionThreadKey,
      });
      metrics.incCardActions(action, "error");
      return {
        toast: { type: "error", content: "Failed to stop execution." },
      };
    }
  }
}

async function runInternalTrigger(input: {
  chat: Chat<Record<string, Adapter>, LarkbotThreadState>;
  chatId: string;
  harnessType?: string;
  model?: string;
  personaId?: string;
  prompt: string;
  reasoning?: string;
  runtime: LarkbotRuntimeContext;
  sessionKey?: string;
}): Promise<{
  cardsSent: number;
  chatId: string;
  messageId?: string;
  sessionKey: string;
  usedFallback: boolean;
}> {
  const { chatId, prompt, runtime } = input;
  const { adapter, metrics, options } = runtime;
  const sessionKey =
    input.sessionKey ?? `lark:${chatId}:trigger-${randomUUID().slice(0, 8)}`;
  const triggerMessageId = `trigger-${randomUUID()}`;
  const syntheticMessage: LarkbotApiMessage = {
    attachments: [],
    author: {
      fullName: "scheduled-trigger",
      isBot: true,
      isMe: false,
      userId: "scheduled-trigger",
      userName: "scheduled-trigger",
    },
    id: triggerMessageId,
    isMention: true,
    raw: { chatId, chatType: "group" },
    text: prompt,
    threadId: sessionKey,
    timestamp: new Date().toISOString(),
  };

  let lastEventId = 0;
  const chatDefaults =
    options.chatDefaults?.[chatId] ?? options.chatDefaults?.["*"];
  const forwardInput: ForwardSessionInput = {
    afterEventId: 0,
    chatType: "group",
    conversationName: await resolveLarkConversationName(
      adapter,
      `lark:${chatId}:`,
      options.logger ?? noopLogger,
    ),
    executeMessage: syntheticMessage,
    harnessType: input.harnessType ?? chatDefaults?.harnessType,
    messages: [syntheticMessage],
    model: input.model ?? chatDefaults?.model,
    onEventId: (eventId) => {
      lastEventId = Math.max(lastEventId, eventId);
      forwardInput.afterEventId = lastEventId;
    },
    personaId: input.personaId ?? chatDefaults?.personaId,
    provider: chatDefaults?.provider,
    reasoning: input.reasoning ?? chatDefaults?.reasoning,
    threadId: sessionKey,
  };

  await forwardToSessionApi(options, forwardInput);
  const execution = await executeSessionTurn(options, forwardInput);
  if (execution) {
    forwardInput.executionId = execution.execution_id;
  }

  const fallback = new LarkRenderFallback();
  const opened = await openSessionEventStream(options, forwardInput);
  metrics.incEventStreams();
  try {
    const chatStream = fallback.collectChatSdk(
      harnessToChatSdkStream(
        fallback.collectSource(streamOpenedSession(forwardInput, opened)),
        rendererOptions(options),
      ),
    );
    for await (const _chunk of chatStream) {
      // Drain stream until final output is collected.
    }
  } finally {
    metrics.decEventStreams();
  }

  const finalText = fallback.text();
  if (!finalText) {
    throw new Error("Scheduled execution completed without producing output");
  }

  const channel = getAdapterChannel(adapter);
  const rootThread = input.chat.thread(`lark:${chatId}:`);
  if (containsLarkCardFence(finalText)) {
    const delivered = await deliverBufferedLarkCardAnswer(
      rootThread,
      finalText,
      channel,
      options,
      metrics,
    );
    return {
      cardsSent: delivered.cardsSent,
      chatId,
      messageId: delivered.lastMessageId,
      sessionKey,
      usedFallback: delivered.usedFallback,
    };
  }

  const posted = await rootThread.adapter.postMessage(rootThread.id, {
    raw: finalText,
  });
  return {
    cardsSent: 0,
    chatId,
    messageId: posted.id,
    sessionKey,
    usedFallback: false,
  };
}

function isValidBearerToken(
  authHeader: string | undefined,
  expectedToken: string,
): boolean {
  if (!authHeader || !authHeader.startsWith("Bearer ")) return false;
  const provided = Buffer.from(authHeader.slice("Bearer ".length).trim(), "utf8");
  const expected = Buffer.from(expectedToken, "utf8");
  if (provided.length !== expected.length) return false;
  return timingSafeEqual(provided, expected);
}

async function withTimeout<T>(
  promise: Promise<T>,
  timeoutMs: number,
  label: string,
): Promise<T> {
  let timer: ReturnType<typeof setTimeout> | null = null;
  try {
    return await Promise.race([
      promise,
      new Promise<never>((_, reject) => {
        timer = setTimeout(
          () => reject(new Error(`${label} timed out after ${timeoutMs}ms`)),
          timeoutMs,
        );
        timer.unref?.();
      }),
    ]);
  } finally {
    if (timer) clearTimeout(timer);
  }
}

function renderRetryDelayMs(attempt: number): number {
  return Math.min(
    RENDER_RETRY_INITIAL_DELAY_MS * 2 ** attempt,
    RENDER_RETRY_MAX_DELAY_MS,
  );
}

function getAdapterChannel(adapter: unknown): LarkChannelLike | null {
  if (
    adapter &&
    typeof adapter === "object" &&
    "_getChannel" in adapter &&
    typeof (adapter as { _getChannel?: unknown })._getChannel === "function"
  ) {
    return (
      (adapter as { _getChannel: () => LarkChannelLike | null })._getChannel() ??
      null
    );
  }
  return null;
}

function mergeContextMessages(
  excludeMessageId: string,
  groups: ReadonlyArray<readonly LarkbotApiMessage[]>,
): LarkbotApiMessage[] {
  const byId = new Map<string, LarkbotApiMessage>();
  for (const group of groups) {
    for (const item of group) {
      if (!item.id || item.id === excludeMessageId) continue;
      if (!byId.has(item.id)) byId.set(item.id, item);
    }
  }
  return Array.from(byId.values()).sort(
    (a, b) => Date.parse(a.timestamp) - Date.parse(b.timestamp),
  );
}

function stripContextMessagePayloads(
  message: LarkbotApiMessage,
): LarkbotApiMessage {
  return {
    ...message,
    attachments: message.attachments.map(({ dataBase64: _, ...rest }) => rest),
    raw: undefined,
  };
}

async function sleep(ms: number): Promise<void> {
  await new Promise((resolve) => setTimeout(resolve, ms));
}
