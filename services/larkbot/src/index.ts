import { randomUUID } from "node:crypto";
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
  isAllowedLarkMessage,
  isLarkDmMessage,
  isLarkStopCommand,
  parseLarkThreadKey,
} from "./lark-allowlist";
import {
  LARK_REACTION_CONTENTLESS,
  LARK_REACTION_DONE,
  LARK_REACTION_FAILED,
  LARK_REACTION_RATE_LIMITED,
  LARK_REACTION_STEERED,
  LarkNarrator,
  observeLarkProgressSource,
  reactToLarkMessage,
} from "./lark-narrator";
import {
  collectInitialContext,
  executeSessionTurn,
  forwardToSessionApi,
  interruptSessionExecution,
  isContentlessApiMessage,
  isRetryableSessionApiError,
  openSessionEventStream,
  serializeMessage,
  sessionStreamError,
  startingStreamNotification,
} from "./session-api";
import type {
  ForwardSessionInput,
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
  LarkChannelLike,
} from "./types";
import {
  AsyncTextQueue,
  ChatExecutionLimiter,
  elapsedMs,
  errorMessage,
  noopLogger,
  nowMs,
  sliceSurrogateSafe,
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
  const state = options.state ?? createDefaultState(options, logger);
  const chat = new Chat<{ lark: typeof lark }, LarkbotThreadState>({
    userName,
    adapters: { lark },
    state,
    fallbackStreamingPlaceholderText: null,
    concurrency: "drop",
    logger,
  });

  const executionLimiter = new ChatExecutionLimiter(
    options.maxConcurrentExecutionsPerChat ??
      DEFAULT_MAX_CONCURRENT_EXECUTIONS_PER_CHAT,
  );

  chat.onDirectMessage(async (thread, message) => {
    if (!isAllowedLarkMessage(message, options, logger)) return;
    await thread.subscribe();
    await syncThreadMessageToSession(thread, message, {
      adapter: lark,
      executionLimiter,
      mode: "execute",
      options,
      state,
    });
  });

  chat.onNewMention(async (thread, message) => {
    if (!isAllowedLarkMessage(message, options, logger)) return;
    await thread.subscribe();
    await syncThreadMessageToSession(thread, message, {
      adapter: lark,
      executionLimiter,
      mode: "execute",
      options,
      state,
    });
  });

  chat.onSubscribedMessage(async (thread, message) => {
    if (!isAllowedLarkMessage(message, options, logger)) return;
    const mode: LarkbotMessageMode =
      isLarkDmMessage(message) || message.isMention === true
        ? "execute"
        : "append";
    await syncThreadMessageToSession(thread, message, {
      adapter: lark,
      executionLimiter,
      mode,
      options,
      state,
    });
  });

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
    scheduleRenderObligationRecovery(chat, state, options, connectState);
  };

  if (options.recoverRenderObligationsOnStart !== false) {
    startRenderObligationRecovery();
  }

  return {
    app,
    chat,
    adapter: lark,
    connectState,
    startRenderObligationRecovery,
  };
}

function createDefaultState(
  options: LarkbotOptions,
  logger: Logger,
): StateAdapter {
  const stateLogger = logger.child("postgres-state");
  const pool = new pg.Pool({ connectionString: options.postgresUrl });
  pool.on("error", (error) => {
    stateLogger.warn("postgres pool error", { error: errorMessage(error) });
  });
  return createPostgresState({
    client: pool,
    keyPrefix: options.stateKeyPrefix ?? "centaur-larkbot",
    logger: stateLogger,
  });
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

async function syncThreadMessageToSession(
  thread: Thread<LarkbotThreadState>,
  message: ChatMessage,
  input: {
    adapter: LarkAdapter;
    executionLimiter: ChatExecutionLimiter;
    mode: LarkbotMessageMode;
    options: LarkbotOptions;
    state: StateAdapter;
  },
): Promise<void> {
  const traceStartedAtMs = nowMs();
  const logger = input.options.logger ?? noopLogger;
  const state = (await thread.state) ?? {};
  const messageIds = new Set(state.forwardedMessageIds ?? []);
  const executedMessageIds = new Set(state.executedMessageIds ?? []);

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
      threadId: thread.id,
    };
    try {
      const result = await interruptSessionExecution(
        input.options,
        thread.id,
        `Interrupted by Lark user ${message.author.userId}`,
      );
      await thread.setState({
        activeExecution: false,
        activeExecutionStartedAt: null,
      });
      await reactToLarkMessage(
        thread,
        { emoji: LARK_REACTION_DONE, messageId: message.id },
        logger,
      );
      traceLog(input.options, "larkbot_execution_interrupted", trace, {
        execution_id: result.execution_id ?? undefined,
        interrupted: result.interrupted,
      });
    } catch (error) {
      logger.warn("larkbot_execution_interrupt_failed", {
        error: errorMessage(error),
        message_id: message.id,
        thread_id: thread.id,
      });
      await reactToLarkMessage(
        thread,
        { emoji: LARK_REACTION_FAILED, messageId: message.id },
        logger,
      );
    }
    return;
  }

  let shouldStartExecution =
    input.mode === "execute" &&
    !activeExecutionLive &&
    !executedMessageIds.has(message.id);

  let releaseExecutionSlot: (() => void) | null = null;
  let slotHandedOff = false;
  const { chatId } = parseLarkThreadKey(thread.id);
  if (shouldStartExecution && chatId) {
    releaseExecutionSlot = input.executionLimiter.acquire(chatId);
    if (!releaseExecutionSlot) {
      shouldStartExecution = false;
      traceLog(input.options, "larkbot_forward_chat_execution_capped", {
        includeContext: false,
        messageId: message.id,
        mode: input.mode,
        openStream: false,
        startedAtMs: traceStartedAtMs,
        threadId: thread.id,
      });
      await reactToLarkMessage(
        thread,
        { emoji: LARK_REACTION_RATE_LIMITED, messageId: message.id },
        logger,
      );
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
      threadId: thread.id,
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
    const serializedMessage = await serializeMessage(
      message,
      input.options,
      channel,
    );
    traceLog(input.options, "larkbot_forward_message_serialized", trace, {
      attachment_count: serializedMessage.attachments.length,
      phase_ms: elapsedMs(serializeStartedAtMs),
    });

    if (shouldStartExecution && isContentlessApiMessage(serializedMessage)) {
      traceLog(input.options, "larkbot_forward_contentless_skipped", trace);
      await reactToLarkMessage(
        thread,
        { emoji: LARK_REACTION_CONTENTLESS, messageId: message.id },
        logger,
      );
      return;
    }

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

    let lastEventId = state.lastEventId ?? 0;
    const renderLease: { release: (() => Promise<void>) | null } = {
      release: null,
    };
    const candidateMessages = context ?? [serializedMessage];
    const messagesToAppend = candidateMessages.filter(
      (item) => !messageIds.has(item.id),
    );
    const meta = extractLarkMessageMeta(message);
    const conversationName = isLarkDmMessage(message)
      ? message.author.fullName?.trim() ||
        message.author.userName?.trim() ||
        undefined
      : await resolveLarkConversationName(input.adapter, thread.id, logger);

    const executeContextMessages = shouldStartExecution
      ? mergeContextMessages(serializedMessage.id, [
          shouldIncludeContext ? candidateMessages : [],
          state.pendingContextMessages ?? [],
        ])
      : [];

    const forwardInput: ForwardSessionInput = {
      actorUserId: message.author.userId,
      afterEventId: lastEventId,
      chatType: meta.chatType,
      conversationName,
      executeContextMessages:
        executeContextMessages.length > 0 ? executeContextMessages : undefined,
      executeMessage: shouldStartExecution ? serializedMessage : undefined,
      messages: messagesToAppend,
      onEventId: (eventId) => {
        lastEventId = Math.max(lastEventId, eventId);
        forwardInput.afterEventId = lastEventId;
      },
      threadId: thread.id,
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
        executedMessageIds: Array.from(latestExecutedMessageIds).slice(-1000),
        lastEventId: Math.max(latest.lastEventId ?? 0, lastEventId),
        pendingContextMessages: [],
        renderObligation: {
          afterEventId: lastEventId,
          executionId: execution.execution_id,
          // Recovery only needs message id/text for reactions and plain-text detection;
          // drop inlined attachment payloads so large base64 blobs are not persisted to Postgres.
          message: { ...serializedMessage, attachments: [] },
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
      if (messagesToAppend.length > 0) {
        await forwardToSessionApi(input.options, forwardInput, {
          onMessagesAppended: commitMessagesAppended,
        });
      }
      traceLog(input.options, "larkbot_forward_complete", trace);
      return;
    }

    try {
      await thread.setState({
        activeExecution: true,
        activeExecutionStartedAt: Date.now(),
      });
      traceLog(
        input.options,
        "larkbot_forward_active_execution_marked",
        trace,
      );
      await withTransientSessionApiRetry(
        () =>
          forwardToSessionApi(input.options, forwardInput, {
            onMessagesAppended: commitMessagesAppended,
          }),
        input.options,
        trace,
      );
      slotHandedOff = true;
      scheduleExecutionRender(
        thread,
        serializedMessage,
        input.options,
        forwardInput,
        () => lastEventId,
        renderLease,
        trace,
        commitExecutionStarted,
        releaseExecutionSlot ?? undefined,
      );
      traceLog(input.options, "larkbot_forward_complete", trace, {
        last_event_id: lastEventId,
      });
    } catch (error) {
      await renderLease.release?.();
      const latest = (await thread.state) ?? {};
      await thread.setState({
        activeExecution: false,
        activeExecutionStartedAt: null,
        lastEventId: Math.max(latest.lastEventId ?? 0, lastEventId),
      });
      await renderExecutionStream(
        thread,
        streamError(error),
        serializedMessage,
        input.options,
        trace,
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

function scheduleExecutionRender(
  thread: Thread<LarkbotThreadState>,
  message: LarkbotApiMessage,
  options: LarkbotOptions,
  input: ForwardSessionInput,
  getLastEventId: () => number,
  renderLease: { release: (() => Promise<void>) | null },
  trace?: LarkbotTrace,
  onExecutionStarted?: (
    execution: LarkbotExecuteSessionResponse,
  ) => Promise<void>,
  onSettled?: () => void,
): void {
  const promise = (async () => {
    try {
      let attempt = 0;
      while (true) {
        const result = await renderExecutionAttempt(
          thread,
          message,
          options,
          input,
          getLastEventId,
          trace,
          onExecutionStarted,
        );
        if (result === "complete") return;
        if (attempt >= RENDER_RETRY_MAX_ATTEMPTS) {
          traceLog(options, "larkbot_render_retries_exhausted", trace, {
            retry_attempts: attempt,
          });
          const latest = (await thread.state) ?? {};
          await thread.setState({
            activeExecution: false,
            activeExecutionStartedAt: null,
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
    } finally {
      await renderLease.release?.();
      onSettled?.();
    }
  })();
  backgroundWaitUntil(promise);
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
  options: LarkbotOptions,
  input: ForwardSessionInput,
  getLastEventId: () => number,
  trace?: LarkbotTrace,
  onExecutionStarted?: (
    execution: LarkbotExecuteSessionResponse,
  ) => Promise<void>,
): Promise<"complete" | "retry"> {
  let rendered = false;
  let retry = false;
  try {
    await renderExecutionStream(
      thread,
      streamSessionAfterHandoff(options, input, onExecutionStarted),
      message,
      options,
      trace,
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
    await thread.setState({
      activeExecution: retry,
      activeExecutionStartedAt: retry ? Date.now() : null,
      lastEventId: Math.max(latest.lastEventId ?? 0, getLastEventId()),
      ...(rendered ? { renderObligation: null } : {}),
    });
    traceLog(options, "larkbot_render_finalized", trace, {
      obligation_cleared: rendered,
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
): void {
  backgroundWaitUntil(
    recoverRenderObligationsWithRetry(chat, state, options, connectState),
  );
}

async function recoverRenderObligationsWithRetry(
  chat: Chat<Record<string, Adapter>, LarkbotThreadState>,
  state: StateAdapter,
  options: LarkbotOptions,
  connectState: () => Promise<void>,
): Promise<void> {
  await connectState();
  let attempt = 0;
  while (true) {
    try {
      const deferredCount = await recoverRenderObligations(
        chat,
        state,
        options,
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
): Promise<number> {
  const startedAtMs = nowMs();
  await chat.initialize();
  const indexedThreadIds = await state.getList<string>(
    RENDER_OBLIGATION_INDEX_KEY,
  );
  const threadIds = Array.from(new Set(indexedThreadIds));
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
      if (!obligation) continue;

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
          continue;
        }
        if (
          await recoverRenderObligation(
            chat,
            options,
            threadId,
            leasedObligation,
          )
        ) {
          deferredCount += 1;
        }
      } finally {
        await releaseLease();
      }
    } catch (error) {
      deferredCount += 1;
      traceLog(options, "larkbot_render_recovery_thread_failed", undefined, {
        error: errorMessage(error),
        thread_id: threadId,
      });
    }
  }
  return deferredCount;
}

async function recoverRenderObligation(
  chat: Chat<Record<string, Adapter>, LarkbotThreadState>,
  options: LarkbotOptions,
  threadId: string,
  obligation: LarkbotRenderObligation,
): Promise<boolean> {
  const trace: LarkbotTrace = {
    includeContext: false,
    messageId: obligation.message.id,
    mode: "execute",
    openStream: true,
    startedAtMs: nowMs(),
    threadId,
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
    threadId,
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
    );
    await thread.setState({
      activeExecution: false,
      activeExecutionStartedAt: null,
      lastEventId,
      renderObligation: null,
    });
    return false;
  }

  let rendered = false;
  try {
    await thread.setState({
      activeExecution: true,
      activeExecutionStartedAt: Date.now(),
      lastEventId,
    });
    await renderExecutionStream(
      thread,
      streamOpenedSession(input, openedStream),
      obligation.message,
      options,
      trace,
    );
    rendered = true;
    traceLog(options, "larkbot_render_recovery_complete", trace);
  } catch (error) {
    traceLog(options, "larkbot_render_recovery_render_failed", trace, {
      error: errorMessage(error),
    });
    throw error;
  } finally {
    const latest = (await thread.state) ?? {};
    await thread.setState({
      activeExecution: false,
      activeExecutionStartedAt: null,
      lastEventId: Math.max(latest.lastEventId ?? 0, lastEventId),
      ...(rendered ? { renderObligation: null } : {}),
    });
    traceLog(options, "larkbot_render_recovery_finalized", trace, {
      obligation_cleared: rendered,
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

async function renderExecutionStream(
  thread: Thread,
  stream: AsyncIterable<LarkbotRendererSource>,
  message: LarkbotApiMessage,
  options: LarkbotOptions,
  trace?: LarkbotTrace,
): Promise<void> {
  const logger = options.logger ?? noopLogger;
  const channel = getAdapterChannel(thread.adapter);

  if (isPlainTextOnlyRequest(message.text)) {
    const narrator = LarkNarrator.start(thread, message, {
      channel,
      logger,
      useProgressCard: false,
    });
    try {
      const sawError = await renderPlainTextExecutionStream(
        thread,
        observeLarkProgressSource(stream, narrator),
        options,
        trace,
      );
      await narrator.finish(sawError ? "failed" : "done");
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
    logger,
    useProgressCard: options.streamAnswers !== false,
  });
  try {
    await renderSplitExecutionStreams(
      thread,
      observeLarkProgressSource(stream, narrator),
      options,
      narrator,
    );
    await narrator.finish("done");
  } catch (error) {
    await narrator.finish(
      isRetryableSessionApiError(error) ? "retrying" : "failed",
    );
    throw error;
  }
}

async function renderSplitExecutionStreams(
  thread: Thread,
  stream: AsyncIterable<LarkbotRendererSource>,
  options: LarkbotOptions,
  narrator: LarkNarrator,
): Promise<void> {
  const answerText = new AsyncTextQueue();
  let answerPost: Promise<unknown> | null = null;
  let sourceFailed = false;
  try {
    for await (const chunk of harnessToChatSdkStream(
      stream,
      rendererOptions(options, narrator),
    )) {
      if (chunk.type === "markdown_text") {
        if (!answerPost) {
          narrator.markAnswerStarted();
          answerPost = streamAnswerToThread(thread, answerText, options);
          answerPost.catch(() => undefined);
        }
        answerText.push(chunk.text);
        continue;
      }
      narrator.update(chunk);
    }
  } catch (error) {
    sourceFailed = true;
    throw error;
  } finally {
    answerText.end();
    if (answerPost) {
      if (sourceFailed) await answerPost.catch(() => undefined);
      else await answerPost;
    }
  }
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
  trace?: LarkbotTrace,
): Promise<boolean> {
  const fallback = new LarkRenderFallback();
  let sawError = false;
  const chatStream = fallback.collectChatSdk(
    harnessToChatSdkStream(
      fallback.collectSource(stream),
      rendererOptions(options),
    ),
  );
  for await (const chunk of chatStream) {
    if (chunk.type === "task_update" && chunk.status === "error") {
      sawError = true;
    }
  }
  const text = truncateText(
    fallback.text() || "Execution completed, but no final text was captured.",
    LARK_PLAIN_TEXT_MAX_CHARS,
    "Lark final answer",
  );
  traceLog(options, "larkbot_render_plain_text_final", trace, {
    chars: text.length,
  });
  await thread.post(text);
  return sawError;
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
    /\bno\s+dashboards?\b/.test(normalized)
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

  for await (const event of stream) yield event;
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
): CodexAppServerToChatStreamOptions {
  const mapper = options.mapper;
  return {
    ...mapper,
    preStreamGraceMs: 0,
    async onRendererEvent(event: RendererEvent) {
      await mapper?.onRendererEvent?.(event);
      if (event.type === "renderer.status") {
        narrator?.status(event.status);
      }
    },
  };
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
