import {
  createServer,
  type IncomingMessage,
  type Server as HttpServer,
  type ServerResponse,
} from "node:http";
import {
  afterAll,
  beforeAll,
  beforeEach,
  describe,
  expect,
  it,
} from "bun:test";
import { createMemoryState } from "@chat-adapter/state-memory";
import type { LarkAdapter } from "@larksuite/vercel-chat-adapter";
import {
  clearConversationNameCacheForTests,
  createLarkbot,
  hasLiveActiveExecution,
  type Larkbot,
  type LarkbotAppendMessagesRequest,
  type LarkbotCreateSessionRequest,
  type LarkbotExecuteSessionRequest,
  type LarkbotOptions,
} from "../src/index";
import {
  LARK_REACTION_DONE,
  LARK_REACTION_RATE_LIMITED,
  LARK_REACTION_STEERED,
  LARK_REACTION_WORKING,
} from "../src/lark-narrator";
import { noopLogger } from "../src/utils";

type LarkChannel = ReturnType<NonNullable<LarkbotOptions["channelFactory"]>>;
type NormalizedMessage = Parameters<LarkAdapter["parseMessage"]>[0];

type RecordedRequest<T> = {
  threadKey: string;
  body: T;
};

class FakeLarkChannel {
  readonly botIdentity = { openId: "ou_bot", name: "centaur" };
  readonly sentMessages: Array<{
    to: string;
    input: unknown;
    opts?: unknown;
  }> = [];
  readonly streamedMessages: Array<{
    to: string;
    content: string;
    opts?: unknown;
  }> = [];
  readonly createdCards: Array<Record<string, unknown>> = [];
  readonly updatedCards: Array<{
    cardId: string;
    cardJson: Record<string, unknown>;
    sequence: number;
  }> = [];
  readonly reactions: Array<{
    action: "add" | "remove";
    messageId: string;
    emoji: string;
  }> = [];
  failStreamStart = false;
  enableCardKit = false;
  chatNames = new Map<string, string>([["oc_group_1", "Eng Ops"]]);
  readonly getChatInfoCalls: string[] = [];
  private readonly handlers = new Map<string, (...args: unknown[]) => unknown>();
  private messageCounter = 0;

  on(event: string, handler: (...args: unknown[]) => unknown): () => void {
    this.handlers.set(event, handler);
    return () => {
      if (this.handlers.get(event) === handler) {
        this.handlers.delete(event);
      }
    };
  }

  async connect(): Promise<void> {}
  async disconnect(): Promise<void> {}

  async emitMessage(nm: NormalizedMessage): Promise<void> {
    const handler = this.handlers.get("message");
    if (!handler) throw new Error("no message handler registered");
    await handler(nm);
  }

  async emitCardAction(evt: unknown): Promise<unknown> {
    const handler = this.handlers.get("cardAction");
    if (!handler) throw new Error("no cardAction handler registered");
    return await handler(evt);
  }

  async send(
    to: string,
    input: unknown,
    opts?: unknown,
  ): Promise<{ messageId: string }> {
    this.messageCounter += 1;
    this.sentMessages.push({ to, input, opts });
    return { messageId: `om_bot_${this.messageCounter}` };
  }

  async createCard(
    cardJson: Record<string, unknown>,
  ): Promise<{ cardId: string }> {
    if (!this.enableCardKit) {
      throw new Error("cardkit disabled in fake channel");
    }
    this.createdCards.push(cardJson);
    return { cardId: `card_${this.createdCards.length}` };
  }

  async updateCardById(
    cardId: string,
    cardJson: Record<string, unknown>,
    sequence: number,
  ): Promise<void> {
    this.updatedCards.push({ cardId, cardJson, sequence });
  }

  async stream(
    to: string,
    input: {
      markdown?: (controller: {
        append(chunk: string): Promise<void>;
        setContent(full: string): Promise<void>;
        readonly messageId: string;
      }) => Promise<void>;
    },
    opts?: unknown,
  ): Promise<{ messageId: string }> {
    if (this.failStreamStart) {
      throw new Error("cardkit permission denied");
    }
    this.messageCounter += 1;
    const messageId = `om_stream_${this.messageCounter}`;
    let content = "";
    await input.markdown?.({
      messageId,
      async append(chunk: string) {
        content += chunk;
      },
      async setContent(full: string) {
        content = full;
      },
    });
    this.streamedMessages.push({ to, content, opts });
    return { messageId };
  }

  async addReaction(messageId: string, emoji: string): Promise<string> {
    this.reactions.push({ action: "add", messageId, emoji });
    return `rx_${this.reactions.length}`;
  }

  async removeReactionByEmoji(
    messageId: string,
    emoji: string,
  ): Promise<boolean> {
    this.reactions.push({ action: "remove", messageId, emoji });
    return true;
  }

  async getChatInfo(chatId: string): Promise<{
    chatId: string;
    name?: string;
    chatType: "p2p" | "group";
  }> {
    this.getChatInfoCalls.push(chatId);
    return {
      chatId,
      name: this.chatNames.get(chatId),
      chatType: chatId === "oc_dm_1" ? "p2p" : "group",
    };
  }

  rawListItems: Array<Record<string, unknown>> = [];
  rawMessagesById = new Map<string, Record<string, unknown>>();
  readonly rawClient = {
    im: {
      v1: {
        message: {
          list: async () => ({
            data: { items: this.rawListItems, has_more: false },
          }),
          get: async (req: { path: { message_id: string } }) => {
            const item = this.rawMessagesById.get(req.path.message_id);
            return { data: { items: item ? [item] : [] } };
          },
        },
      },
    },
  };
}

class MockSessionApi {
  readonly creates: Array<RecordedRequest<LarkbotCreateSessionRequest>> = [];
  readonly appends: Array<RecordedRequest<LarkbotAppendMessagesRequest>> = [];
  readonly executes: Array<RecordedRequest<LarkbotExecuteSessionRequest>> = [];
  readonly interrupts: Array<RecordedRequest<{ reason?: string }>> = [];
  appendSteeringResponse: { status: string; execution_id?: string } | null =
    null;
  eventsCalls = 0;
  failEventsCount = 0;
  customSseFrames: string[] | null = null;
  private executionCounter = 0;
  private server!: HttpServer;
  url = "";

  reset(): void {
    this.creates.length = 0;
    this.appends.length = 0;
    this.executes.length = 0;
    this.interrupts.length = 0;
    this.appendSteeringResponse = null;
    this.eventsCalls = 0;
    this.failEventsCount = 0;
    this.customSseFrames = null;
    this.executionCounter = 0;
  }

  async start(): Promise<void> {
    this.server = createServer((req, res) => {
      void this.handle(req, res);
    });
    await new Promise<void>((resolve) => {
      this.server.listen(0, "127.0.0.1", resolve);
    });
    const addr = this.server.address();
    if (!addr || typeof addr === "string") throw new Error("invalid address");
    this.url = `http://127.0.0.1:${addr.port}`;
  }

  async close(): Promise<void> {
    await new Promise<void>((resolve, reject) => {
      this.server.close((err) => (err ? reject(err) : resolve()));
    });
  }

  private async handle(
    req: IncomingMessage,
    res: ServerResponse,
  ): Promise<void> {
    const parsedUrl = new URL(req.url ?? "/", this.url);
    const match =
      /^\/api\/session\/([^/]+)(?:\/(messages|execute|events|interrupt))?$/.exec(
        parsedUrl.pathname,
      );
    if (!match) {
      res.writeHead(404).end("not found");
      return;
    }
    const threadKey = decodeURIComponent(match[1]!);
    const suffix = match[2];

    if (req.method === "GET" && suffix === "events") {
      this.eventsCalls += 1;
      if (this.failEventsCount > 0) {
        this.failEventsCount -= 1;
        res.writeHead(503, { "content-type": "text/plain" });
        res.end("temporary stream outage");
        return;
      }
      const execId = parsedUrl.searchParams.get("execution_id") ?? "exec-1";
      res.writeHead(200, { "content-type": "text/event-stream" });
      if (this.customSseFrames) {
        for (const frame of this.customSseFrames) {
          res.write(frame);
        }
        res.end();
        return;
      }
      const deltaLine = JSON.stringify({
        method: "item/agentMessage/delta",
        params: {
          threadId: threadKey,
          turnId: execId,
          itemId: `msg-${execId}`,
          delta: `Executed ${execId}.`,
        },
      });
      const completedLine = JSON.stringify({
        method: "turn/completed",
        params: { threadId: threadKey, turnId: execId },
      });
      res.write(`id: 1\nevent: session.output.line\ndata: ${deltaLine}\n\n`);
      res.write(
        `id: 2\nevent: session.output.line\ndata: ${completedLine}\n\n`,
      );
      res.end();
      return;
    }

    const rawBody = await readBody(req);
    const body = rawBody ? JSON.parse(rawBody) : {};

    if (!suffix) {
      this.creates.push({ threadKey, body });
      res.writeHead(200, { "content-type": "application/json" });
      res.end(JSON.stringify({ ok: true, thread_key: threadKey }));
      return;
    }
    if (suffix === "messages") {
      this.appends.push({ threadKey, body });
      res.writeHead(200, { "content-type": "application/json" });
      res.end(
        JSON.stringify({
          ok: true,
          message_ids: [],
          ...(this.appendSteeringResponse
            ? { steering: this.appendSteeringResponse }
            : {}),
        }),
      );
      return;
    }
    if (suffix === "interrupt") {
      this.interrupts.push({ threadKey, body });
      res.writeHead(200, { "content-type": "application/json" });
      res.end(
        JSON.stringify({
          ok: true,
          interrupted: true,
          execution_id: "exec-1",
          thread_key: threadKey,
        }),
      );
      return;
    }
    if (suffix === "execute") {
      this.executionCounter += 1;
      const executionId = `exec-${this.executionCounter}`;
      this.executes.push({ threadKey, body });
      res.writeHead(200, { "content-type": "application/json" });
      res.end(
        JSON.stringify({
          ok: true,
          execution_id: executionId,
          status: "running",
          thread_key: threadKey,
        }),
      );
      return;
    }
    res.writeHead(404).end();
  }
}

function readBody(req: IncomingMessage): Promise<string> {
  return new Promise((resolve, reject) => {
    const chunks: Buffer[] = [];
    req.on("data", (chunk: Buffer) => chunks.push(chunk));
    req.on("end", () => resolve(Buffer.concat(chunks).toString("utf8")));
    req.on("error", reject);
  });
}

async function waitFor(
  predicate: () => boolean | Promise<boolean>,
  timeoutMs = 3_000,
): Promise<void> {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    if (await predicate()) return;
    await new Promise((resolve) => setTimeout(resolve, 15));
  }
  throw new Error(`Timed out after ${timeoutMs}ms`);
}

function makeNormalizedMessage(
  overrides: Partial<NormalizedMessage> = {},
): NormalizedMessage {
  return {
    chatId: "oc_group_1",
    chatType: "group",
    content: "hello centaur",
    createTime: Date.now(),
    mentionAll: false,
    mentionedBot: true,
    mentions: [],
    messageId: "om_1",
    rawContentType: "text",
    resources: [],
    senderId: "ou_alice",
    senderIsBot: false,
    senderName: "Alice",
    senderType: "user",
    ...overrides,
  };
}

let sessionApi: MockSessionApi;
let channel: FakeLarkChannel;

beforeAll(async () => {
  sessionApi = new MockSessionApi();
  await sessionApi.start();
});

beforeEach(() => {
  sessionApi.reset();
  clearConversationNameCacheForTests();
  channel = new FakeLarkChannel();
});

afterAll(async () => {
  await sessionApi.close();
});

async function bootBot(
  overrides: Partial<LarkbotOptions> = {},
): Promise<{ bot: Larkbot; state: ReturnType<typeof createMemoryState> }> {
  const state = createMemoryState();
  await state.connect();
  const bot = createLarkbot({
    apiKey: "lark-key",
    apiUrl: sessionApi.url,
    appId: "cli_test",
    appSecret: "secret",
    channelFactory: () => channel as unknown as LarkChannel,
    chatAllowlist: ["oc_group_1"],
    dmAllowlist: ["ou_alice"],
    logger: noopLogger,
    recoverRenderObligationsOnStart: false,
    state,
    ...overrides,
  });
  await bot.chat.initialize();
  return { bot, state };
}

describe("larkbot end-to-end", () => {
  // Validates full group lifecycle: mention executes and streams via CardKit, non-mention thread reply appends only, and a second mention executes again.
  it("handles group mentions, subscribed follow-ups, streaming, and reaction lifecycle", async () => {
    const { state } = await bootBot();

    await channel.emitMessage(
      makeNormalizedMessage({
        content: "check failing tests",
        mentionedBot: true,
        messageId: "om_root_1",
      }),
    );
    await waitFor(
      () =>
        channel.reactions.filter((r) => r.emoji === LARK_REACTION_DONE)
          .length === 1,
    );

    // Follow-up in same reply chain without @mention should append only.
    await channel.emitMessage(
      makeNormalizedMessage({
        content: "here is extra context",
        mentionedBot: false,
        messageId: "om_reply_1",
        rootId: "om_root_1",
      }),
    );
    await waitFor(() => sessionApi.appends.length === 2);

    // Second @mention in same thread triggers another execution.
    await channel.emitMessage(
      makeNormalizedMessage({
        content: "now fix it",
        mentionedBot: true,
        messageId: "om_reply_2",
        rootId: "om_root_1",
      }),
    );
    await waitFor(
      () =>
        channel.reactions.filter((r) => r.emoji === LARK_REACTION_DONE)
          .length === 2,
    );

    const key = "lark:oc_group_1:om_root_1";
    expect(sessionApi.creates.map((c) => c.threadKey)).toEqual([key, key, key]);
    expect(sessionApi.executes).toHaveLength(2);
    expect(channel.streamedMessages.map((m) => m.content)).toEqual([
      "Executed exec-1.",
      "Executed exec-2.",
    ]);
    expect(channel.reactions.slice(0, 3)).toEqual([
      { action: "add", messageId: "om_root_1", emoji: LARK_REACTION_WORKING },
      { action: "add", messageId: "om_root_1", emoji: LARK_REACTION_DONE },
      {
        action: "remove",
        messageId: "om_root_1",
        emoji: LARK_REACTION_WORKING,
      },
    ]);

    const threadState = await state.get<Record<string, unknown>>(
      `thread-state:${key}`,
    );
    expect(threadState).toEqual(
      expect.objectContaining({
        activeExecution: false,
        renderObligation: null,
      }),
    );
  });

  // Validates DM messages execute without @mention for allowlisted users and ignore non-allowlisted chats/users.
  it("executes allowlisted DMs without mention and drops unallowlisted traffic", async () => {
    await bootBot();

    // Unallowlisted group chat is dropped.
    await channel.emitMessage(
      makeNormalizedMessage({
        chatId: "oc_unlisted",
        mentionedBot: true,
        messageId: "om_bad_group",
      }),
    );
    // Unallowlisted DM sender is dropped.
    await channel.emitMessage(
      makeNormalizedMessage({
        chatId: "oc_dm_2",
        chatType: "p2p",
        mentionedBot: false,
        messageId: "om_bad_dm",
        senderId: "ou_stranger",
      }),
    );
    // Allowlisted DM sender executes without @mention.
    await channel.emitMessage(
      makeNormalizedMessage({
        chatId: "oc_dm_1",
        chatType: "p2p",
        content: "summarize today",
        mentionedBot: false,
        messageId: "om_dm_1",
        senderId: "ou_alice",
      }),
    );
    await waitFor(() => channel.streamedMessages.length === 1);

    expect(sessionApi.creates.map((c) => c.threadKey)).toEqual([
      "lark:oc_dm_1:om_dm_1",
    ]);
    expect(sessionApi.creates[0]?.body.metadata.lark_conversation_name).toBe(
      "Alice",
    );
    expect(channel.getChatInfoCalls).toEqual([]);
    expect(channel.streamedMessages[0]?.content).toBe("Executed exec-1.");
  });

  // Verifies CardKit startup errors before consuming any output degrade seamlessly to postMessage markdown delivery.
  it("falls back to postMessage when CardKit streaming fails before startup", async () => {
    channel.failStreamStart = true;
    await bootBot();

    await channel.emitMessage(
      makeNormalizedMessage({
        content: "hello fallback",
        mentionedBot: true,
        messageId: "om_fallback_1",
      }),
    );
    await waitFor(() => channel.sentMessages.length === 1);

    expect(channel.streamedMessages).toHaveLength(0);
    expect(channel.sentMessages[0]?.input).toEqual({
      markdown: "Executed exec-1.",
    });
  });

  // Verifies startup recovery resumes a persisted render obligation and clears it once delivered.
  it("recovers persisted render obligations on startup", async () => {
    const state = createMemoryState();
    await state.connect();
    const key = "lark:oc_group_1:om_recover_1";
    await state.set(`thread-state:${key}`, {
      activeExecution: true,
      activeExecutionStartedAt: Date.now(),
      lastEventId: 0,
      renderObligation: {
        afterEventId: 0,
        executionId: "exec-recovered",
        message: {
          attachments: [],
          author: {
            fullName: "Alice",
            isBot: false,
            isMe: false,
            userId: "ou_alice",
            userName: "Alice",
          },
          id: "om_recover_1",
          isMention: true,
          raw: {},
          text: "resume me",
          threadId: key,
          timestamp: new Date().toISOString(),
        },
      },
    });
    await state.appendToList("larkbot:render:index", key);

    createLarkbot({
      apiKey: "lark-key",
      apiUrl: sessionApi.url,
      appId: "cli_test",
      appSecret: "secret",
      channelFactory: () => channel as unknown as LarkChannel,
      chatAllowlist: ["oc_group_1"],
      logger: noopLogger,
      recoverRenderObligationsOnStart: true,
      state,
    });

    await waitFor(() => channel.streamedMessages.length === 1);
    expect(channel.streamedMessages[0]?.content).toBe(
      "Executed exec-recovered.",
    );
    await waitFor(async () => {
      const updated = await state.get<Record<string, unknown>>(
        `thread-state:${key}`,
      );
      return updated?.renderObligation === null;
    });
    await waitFor(
      async () => (await state.get(`larkbot:render:lease:${key}`)) === null,
    );
  });

  // Verifies a retryable 503 on GET /events after POST /execute retries only the stream without re-executing the turn or leaking the render lease.
  it("retries transient event stream failures without re-posting /execute or leaking leases", async () => {
    sessionApi.failEventsCount = 1;
    const { state } = await bootBot();

    await channel.emitMessage(
      makeNormalizedMessage({
        content: "run with transient stream error",
        mentionedBot: true,
        messageId: "om_retry_1",
      }),
    );
    await waitFor(
      () =>
        channel.reactions.filter((r) => r.emoji === LARK_REACTION_DONE)
          .length === 1,
    );

    expect(sessionApi.executes).toHaveLength(1);
    expect(sessionApi.eventsCalls).toBe(2);
    expect(channel.streamedMessages.map((m) => m.content)).toEqual([
      "Executed exec-1.",
    ]);
    await waitFor(
      async () =>
        (await state.get("larkbot:render:lease:lark:oc_group_1:om_retry_1")) ===
        null,
    );
  });

  // Ensures ChatExecutionLimiter slots are released via finally when an unexpected error throws before execution handoff.
  it("releases per-chat execution limiter slots when a pre-handoff step throws", async () => {
    const { bot } = await bootBot({ maxConcurrentExecutionsPerChat: 1 });
    const origGetChannel = bot.adapter._getChannel.bind(bot.adapter);
    let injectedFailure = false;
    bot.adapter._getChannel = () => {
      if (!injectedFailure) {
        injectedFailure = true;
        throw new Error("transient pre-handoff failure");
      }
      return origGetChannel();
    };

    await channel
      .emitMessage(
        makeNormalizedMessage({
          content: "first attempt fails pre-handoff",
          mentionedBot: true,
          messageId: "om_throw_1",
        }),
      )
      .catch(() => undefined);
    await waitFor(() => injectedFailure);

    // A subsequent turn in the same chat must still acquire the single slot.
    await channel.emitMessage(
      makeNormalizedMessage({
        content: "second attempt succeeds",
        mentionedBot: true,
        messageId: "om_after_throw_2",
      }),
    );
    await waitFor(
      () =>
        channel.reactions.filter((r) => r.emoji === LARK_REACTION_DONE)
          .length === 1,
    );

    expect(
      channel.reactions.some((r) => r.emoji === LARK_REACTION_RATE_LIMITED),
    ).toBe(false);
    expect(channel.streamedMessages.map((m) => m.content)).toEqual([
      "Executed exec-1.",
    ]);
  });

  // Validates connectState() retries transient Postgres connection errors with backoff so chat.initialize() does not latch onto a failed initPromise.
  it("retries transient state connect errors in connectState before chat.initialize", async () => {
    const memory = createMemoryState();
    let connectAttempts = 0;
    const flakyState = Object.assign(
      Object.create(Object.getPrototypeOf(memory)),
      memory,
      {
        async connect() {
          connectAttempts += 1;
          if (connectAttempts === 1) {
            throw new Error("ECONNREFUSED 127.0.0.1:5432");
          }
          await memory.connect();
        },
      },
    );

    const bot = createLarkbot({
      apiKey: "lark-key",
      apiUrl: sessionApi.url,
      appId: "cli_test",
      appSecret: "secret",
      channelFactory: () => channel as unknown as LarkChannel,
      chatAllowlist: ["oc_group_1"],
      logger: noopLogger,
      recoverRenderObligationsOnStart: false,
      state: flakyState,
    });

    await bot.connectState();
    expect(connectAttempts).toBe(2);
    await bot.chat.initialize();
  });

  // Verifies indexRenderObligation retries Postgres 40P01 deadlocks and still finishes the execution if indexing keeps deadlocking.
  it("retries Postgres deadlocks when indexing render obligations and degrades gracefully when exhausted", async () => {
    const deadlock = Object.assign(new Error("deadlock detected"), {
      code: "40P01",
    });

    // Case 1: two transient 40P01 deadlocks succeed on attempt 3 and index the thread.
    const state1 = createMemoryState();
    await state1.connect();
    const origAppend1 = state1.appendToList.bind(state1);
    let appendAttempts1 = 0;
    state1.appendToList = async (key, value, opts) => {
      if (key === "larkbot:render:index") {
        appendAttempts1 += 1;
        if (appendAttempts1 <= 2) throw deadlock;
      }
      return origAppend1(key, value, opts);
    };
    const bot1 = createLarkbot({
      apiKey: "lark-key",
      apiUrl: sessionApi.url,
      appId: "cli_test",
      appSecret: "secret",
      channelFactory: () => channel as unknown as LarkChannel,
      chatAllowlist: ["oc_group_1"],
      logger: noopLogger,
      recoverRenderObligationsOnStart: false,
      state: state1,
    });
    await bot1.chat.initialize();

    await channel.emitMessage(
      makeNormalizedMessage({
        content: "retry index deadlock",
        mentionedBot: true,
        messageId: "om_deadlock_1",
      }),
    );
    await waitFor(
      () =>
        channel.reactions.filter((r) => r.emoji === LARK_REACTION_DONE)
          .length === 1,
    );
    expect(appendAttempts1).toBe(3);
    expect(await state1.getList<string>("larkbot:render:index")).toContain(
      "lark:oc_group_1:om_deadlock_1",
    );

    // Case 2: persistent 40P01 deadlocks exhaust retries without aborting reply delivery.
    channel = new FakeLarkChannel();
    const state2 = createMemoryState();
    await state2.connect();
    let appendAttempts2 = 0;
    state2.appendToList = async (key) => {
      if (key === "larkbot:render:index") {
        appendAttempts2 += 1;
        throw deadlock;
      }
    };
    const bot2 = createLarkbot({
      apiKey: "lark-key",
      apiUrl: sessionApi.url,
      appId: "cli_test",
      appSecret: "secret",
      channelFactory: () => channel as unknown as LarkChannel,
      chatAllowlist: ["oc_group_1"],
      logger: noopLogger,
      recoverRenderObligationsOnStart: false,
      state: state2,
    });
    await bot2.chat.initialize();

    await channel.emitMessage(
      makeNormalizedMessage({
        content: "persistent index deadlock",
        mentionedBot: true,
        messageId: "om_deadlock_2",
      }),
    );
    await waitFor(
      () =>
        channel.reactions.filter((r) => r.emoji === LARK_REACTION_DONE)
          .length === 1,
    );
    expect(appendAttempts2).toBe(4);
    expect(channel.streamedMessages[0]?.content).toBe("Executed exec-2.");
  });

  // Verifies persisted renderObligation strips inlined attachment payloads so large base64 blobs are not stored in Postgres state.
  it("omits attachment payloads from persisted renderObligation state", async () => {
    let capturedObligationAttachments: unknown[] | undefined;
    const state = createMemoryState();
    await state.connect();
    const origSet = state.set.bind(state);
    state.set = async (key, value, ttlMs) => {
      if (
        key === "thread-state:lark:oc_group_1:om_att_state" &&
        value &&
        typeof value === "object" &&
        "renderObligation" in value &&
        (value as { renderObligation?: { message?: { attachments?: unknown[] } } })
          .renderObligation
      ) {
        capturedObligationAttachments = (
          value as { renderObligation: { message: { attachments: unknown[] } } }
        ).renderObligation.message.attachments;
      }
      return origSet(key, value, ttlMs);
    };

    const channelWithMedia = Object.assign(channel, {
      async downloadResourceWithMeta() {
        return { buffer: Buffer.from("large-image"), contentType: "image/jpeg" };
      },
    });
    const bot = createLarkbot({
      apiKey: "lark-key",
      apiUrl: sessionApi.url,
      appId: "cli_test",
      appSecret: "secret",
      channelFactory: () => channelWithMedia as unknown as LarkChannel,
      chatAllowlist: ["oc_group_1"],
      logger: noopLogger,
      recoverRenderObligationsOnStart: false,
      state,
    });
    await bot.chat.initialize();

    await channelWithMedia.emitMessage(
      makeNormalizedMessage({
        content: "inspect attachment",
        mentionedBot: true,
        messageId: "om_att_state",
        resources: [{ type: "image", fileKey: "img_big" }],
      }),
    );
    await waitFor(
      () =>
        channelWithMedia.reactions.filter((r) => r.emoji === LARK_REACTION_DONE)
          .length === 1,
    );

    expect(capturedObligationAttachments).toEqual([]);
  });

  // Verifies /health reflects gateway liveness and hasLiveActiveExecution enforces the staleness TTL.
  it("reports /health status from isGatewayActive and expires stale activeExecution flags", async () => {
    let active = false;
    const { bot } = await bootBot({ isGatewayActive: () => active });

    const downRes = await bot.app.request("/health");
    expect(downRes.status).toBe(503);

    active = true;
    const upRes = await bot.app.request("/health");
    expect(upRes.status).toBe(200);
    expect(await upRes.json()).toEqual({
      ok: true,
      service: "larkbot",
      gateway: true,
    });

    expect(
      hasLiveActiveExecution(
        { activeExecution: true, activeExecutionStartedAt: 1000 },
        500,
        1400,
      ),
    ).toBe(true);
    expect(
      hasLiveActiveExecution(
        { activeExecution: true, activeExecutionStartedAt: 1000 },
        500,
        1600,
      ),
    ).toBe(false);
    expect(hasLiveActiveExecution({ activeExecution: true }, 500, 1600)).toBe(
      false,
    );
  });

  // Verifies replying with @bot to a topic interactive alert card forwards the hydrated card text in POST /execute input_lines on the first turn, buffers subsequent non-mention appends into the next @bot execution, and clears pending context once executed.
  it("forwards hydrated alert card context on first mention and buffered non-mention appends on next mention", async () => {
    const alertCardJson = JSON.stringify({
      title: "NodeDown-P1",
      elements: [
        [{ tag: "text", text: "Target: 10.0.0.1:9100" }],
        [{ tag: "text", text: "Summary: Node is unreachable for 30s" }],
      ],
    });
    channel.rawListItems = [
      {
        message_id: "om_alert_root",
        msg_type: "interactive",
        create_time: String(Date.parse("2026-12-01T00:00:00.000Z")),
        body: { content: alertCardJson },
        sender: { id: "cli_alert", sender_type: "app", sender_name: "Alert Bot" },
      },
    ];
    const { state } = await bootBot();

    // Turn 1: mention replying inside the topic thread includes the root alert card in execute input_lines.
    await channel.emitMessage(
      makeNormalizedMessage({
        content: "please check this alert",
        createTime: Date.parse("2026-12-01T00:01:00.000Z"),
        mentionedBot: true,
        messageId: "om_mention_1",
        replyToMessageId: "om_alert_root",
        rootId: "om_alert_root",
        threadId: "omt_alert_topic",
      }),
    );
    await waitFor(
      () =>
        channel.reactions.filter((r) => r.emoji === LARK_REACTION_DONE)
          .length === 1,
    );

    expect(sessionApi.executes).toHaveLength(1);
    const firstExecPayload = JSON.parse(
      sessionApi.executes[0]!.body.input_lines[0]!,
    ) as { message: { content: Array<{ text?: string }> } };
    expect(firstExecPayload.message.content[0]?.text).toContain(
      "# Lark Thread Context",
    );
    expect(firstExecPayload.message.content[0]?.text).toContain("NodeDown-P1");
    expect(firstExecPayload.message.content[0]?.text).toContain(
      "Target: 10.0.0.1:9100",
    );
    expect(firstExecPayload.message.content[1]?.text).toBe(
      "please check this alert",
    );

    // Non-mention follow-up in the subscribed thread is appended and buffered as pending context.
    await channel.emitMessage(
      makeNormalizedMessage({
        content: "extra note: host rebooted at 10:40",
        createTime: Date.parse("2026-12-01T00:02:00.000Z"),
        mentionedBot: false,
        messageId: "om_append_1",
        replyToMessageId: "om_alert_root",
        rootId: "om_alert_root",
        threadId: "omt_alert_topic",
      }),
    );
    await waitFor(() => sessionApi.appends.length === 2);
    expect(sessionApi.executes).toHaveLength(1);

    // Turn 2: next @bot mention receives the buffered non-mention note (not the initial card again), then clears pendingContextMessages.
    await channel.emitMessage(
      makeNormalizedMessage({
        content: "re-check with the reboot note",
        createTime: Date.parse("2026-12-01T00:03:00.000Z"),
        mentionedBot: true,
        messageId: "om_mention_2",
        replyToMessageId: "om_alert_root",
        rootId: "om_alert_root",
        threadId: "omt_alert_topic",
      }),
    );
    await waitFor(
      () =>
        channel.reactions.filter((r) => r.emoji === LARK_REACTION_DONE)
          .length === 2,
    );

    expect(sessionApi.executes).toHaveLength(2);
    const secondExecPayload = JSON.parse(
      sessionApi.executes[1]!.body.input_lines[0]!,
    ) as { message: { content: Array<{ text?: string }> } };
    expect(secondExecPayload.message.content[0]?.text).toContain(
      "extra note: host rebooted at 10:40",
    );
    expect(secondExecPayload.message.content[0]?.text).not.toContain(
      "NodeDown-P1",
    );
    expect(secondExecPayload.message.content[1]?.text).toBe(
      "re-check with the reboot note",
    );

    const storedState = await state.get<{ pendingContextMessages?: unknown[] }>(
      "thread-state:lark:oc_group_1:om_alert_root",
    );
    expect(storedState?.pendingContextMessages).toEqual([]);
  });

  // Verifies SSE reasoning deltas, progress updates, and command tool steps stream into an in-place CardKit 2.0 progress card alongside the final streamed answer.
  it("streams SSE thinking and tool steps into an in-place CardKit progress card alongside the answer", async () => {
    channel.enableCardKit = true;
    const threadKey = "lark:oc_group_1:om_sse_progress";
    sessionApi.customSseFrames = [
      `id: 1\nevent: session.progress_update\ndata: ${JSON.stringify({
        elapsed_secs: 5,
        text: "Inspecting crash loop events in prod namespace",
      })}\n\n`,
      `id: 2\nevent: session.output.line\ndata: ${JSON.stringify({
        method: "item/reasoning/summaryTextDelta",
        params: {
          threadId: threadKey,
          turnId: "exec-1",
          itemId: "reason-1",
          delta: "Checking container exit code and recent OOM events.",
        },
      })}\n\n`,
      `id: 3\nevent: session.output.line\ndata: ${JSON.stringify({
        method: "item/started",
        params: {
          threadId: threadKey,
          turnId: "exec-1",
          item: {
            id: "cmd-1",
            type: "commandExecution",
            command: "kubectl describe pod api-0 -n prod",
            status: "inProgress",
          },
        },
      })}\n\n`,
      `id: 4\nevent: session.output.line\ndata: ${JSON.stringify({
        method: "item/completed",
        params: {
          threadId: threadKey,
          turnId: "exec-1",
          item: {
            id: "cmd-1",
            type: "commandExecution",
            command: "kubectl describe pod api-0 -n prod",
            status: "completed",
            exitCode: 0,
          },
        },
      })}\n\n`,
      `id: 5\nevent: session.output.line\ndata: ${JSON.stringify({
        method: "item/agentMessage/delta",
        params: {
          threadId: threadKey,
          turnId: "exec-1",
          itemId: "ans-1",
          delta: "Root cause: OOMKilled (exit 137).",
        },
      })}\n\n`,
      `id: 6\nevent: session.output.line\ndata: ${JSON.stringify({
        method: "turn/completed",
        params: { threadId: threadKey, turnId: "exec-1" },
      })}\n\n`,
    ];

    await bootBot();
    await channel.emitMessage(
      makeNormalizedMessage({
        content: "investigate api-0 crash",
        mentionedBot: true,
        messageId: "om_sse_progress",
      }),
    );
    await waitFor(
      () =>
        channel.reactions.filter((r) => r.emoji === LARK_REACTION_DONE)
          .length === 1,
    );

    expect(channel.createdCards).toHaveLength(1);
    const lastCard = (
      channel.updatedCards[channel.updatedCards.length - 1]?.cardJson ??
      channel.createdCards[0]
    ) as {
      header: { title: { content: string }; template: string };
      body: {
        elements: Array<{
          tag: string;
          expanded?: boolean;
          elements?: Array<{ content: string }>;
        }>;
      };
    };
    expect(lastCard.header.template).toBe("green");
    expect(lastCard.header.title.content).toContain("Done · 1 step");
    const panel = lastCard.body.elements[0]!;
    expect(panel.tag).toBe("collapsible_panel");
    expect(panel.expanded).toBe(false);
    const body = panel.elements?.[0]?.content ?? "";
    expect(body).toContain("Inspecting crash loop events in prod namespace");
    expect(body).toContain("Checking container exit code and recent OOM events.");
    expect(body).toContain("kubectl describe pod api-0 -n prod");
    expect(channel.streamedMessages).toHaveLength(1);
    expect(channel.streamedMessages[0]?.content).toBe(
      "Root cause: OOMKilled (exit 137).",
    );
  });

  // Verifies stop commands interrupt an active execution via POST /interrupt and live-steered appends add an OK reaction without duplicating into pendingContextMessages.
  it("interrupts active executions on stop commands and acknowledges steered follow-ups without duplicate replay", async () => {
    const { state } = await bootBot();
    const threadKey = "lark:oc_group_1:om_live_run";
    await state.subscribe(threadKey);
    await state.set(`thread-state:${threadKey}`, {
      activeExecution: true,
      activeExecutionStartedAt: Date.now(),
      forwardedMessageIds: ["om_live_run"],
      historyForwarded: true,
    });

    // Case 1: non-mention follow-up while running is steered live -> OK reaction, NOT buffered in pendingContextMessages.
    sessionApi.appendSteeringResponse = {
      status: "delivered",
      execution_id: "exec-live-1",
    };
    await channel.emitMessage(
      makeNormalizedMessage({
        content: "also check redis memory usage",
        mentionedBot: false,
        messageId: "om_steer_1",
        rootId: "om_live_run",
      }),
    );
    await waitFor(() =>
      channel.reactions.some(
        (r) =>
          r.messageId === "om_steer_1" && r.emoji === LARK_REACTION_STEERED,
      ),
    );
    expect(sessionApi.executes).toHaveLength(0);
    const stateAfterSteer = await state.get<{
      pendingContextMessages?: unknown[];
    }>(`thread-state:${threadKey}`);
    expect(stateAfterSteer?.pendingContextMessages ?? []).toEqual([]);

    // Case 2: @bot stop command interrupts the live execution, clears activeExecution, and reacts DONE.
    await channel.emitMessage(
      makeNormalizedMessage({
        content: "停止",
        mentionedBot: true,
        messageId: "om_stop_1",
        rootId: "om_live_run",
      }),
    );
    await waitFor(() => sessionApi.interrupts.length === 1);
    expect(sessionApi.interrupts[0]?.threadKey).toBe(threadKey);
    expect(sessionApi.executes).toHaveLength(0);
    await waitFor(() =>
      channel.reactions.some(
        (r) => r.messageId === "om_stop_1" && r.emoji === LARK_REACTION_DONE,
      ),
    );
    const stateAfterStop = await state.get<{ activeExecution?: boolean }>(
      `thread-state:${threadKey}`,
    );
    expect(stateAfterStop?.activeExecution).toBe(false);
  });

  // Verifies empty-text @Bot replies to an interactive card execute using the hydrated card context instead of being skipped as contentless.
  it("executes empty-text @Bot reply to a parent alert card instead of skipping as contentless", async () => {
    await bootBot();
    channel.rawMessagesById.set("om_alert_parent", {
      message_id: "om_alert_parent",
      msg_type: "interactive",
      create_time: String(Date.now() - 5000),
      body: {
        content: JSON.stringify({
          title: "P1 High Latency Alert",
          elements: [[{ tag: "text", text: "gateway-perps lag 8.2s" }]],
        }),
      },
      sender: { id: "cli_alert", sender_type: "app" },
    });

    await channel.emitMessage(
      makeNormalizedMessage({
        content: "",
        mentionedBot: true,
        messageId: "om_empty_mention",
        replyToMessageId: "om_alert_parent",
        rootId: "om_alert_parent",
      }),
    );

    await waitFor(() => sessionApi.executes.length === 1);
    const inputLine = JSON.parse(sessionApi.executes[0]!.body.input_lines[0]!) as {
      message: { content: Array<{ text?: string }> };
    };
    const combined = inputLine.message.content.map((c) => c.text ?? "").join("\n");
    expect(combined).toContain("P1 High Latency Alert");
    expect(combined).toContain("gateway-perps lag 8.2s");
  });

  // Verifies that when steering returns no_active_execution on an explicit @Bot turn, larkbot clears stale activeExecution and starts a new execution instead of dropping the request.
  it("promotes explicit @Bot turns to execute when steering reports no_active_execution", async () => {
    const { state } = await bootBot();
    const threadKey = "lark:oc_group_1:om_stale_run";
    await state.subscribe(threadKey);
    await state.set(`thread-state:${threadKey}`, {
      activeExecution: true,
      activeExecutionStartedAt: Date.now(),
      forwardedMessageIds: ["om_stale_run"],
      historyForwarded: true,
    });
    sessionApi.appendSteeringResponse = { status: "no_active_execution" };

    await channel.emitMessage(
      makeNormalizedMessage({
        content: "please check again",
        mentionedBot: true,
        messageId: "om_retry_mention",
        rootId: "om_stale_run",
      }),
    );

    await waitFor(() => sessionApi.executes.length === 1);
    expect(sessionApi.executes[0]?.threadKey).toBe(threadKey);
  });

  // Validates native CardKit 2.0 VChart delivery for ```lark-card replies without opening an empty streaming card, plus interactive Stop button cardAction handling with Toast.
  it("renders ```lark-card blocks as a single native CardKit 2.0 card and handles interactive Stop button clicks", async () => {
    const { bot } = await bootBot();
    bot.attachChannelHooks();

    const patrolCard = {
      schema: "2.0",
      header: {
        title: { tag: "plain_text", content: "Daily Health Patrol · 2026-12-10" },
        template: "green",
      },
      body: {
        elements: [
          { tag: "markdown", content: "All core services healthy." },
          {
            tag: "chart",
            chart_spec: {
              type: "line",
              title: { text: "Gateway State Lag" },
              data: { values: [{ t: "08:00", v: 0.11, service: "gateway" }] },
              xField: "t",
              yField: "v",
              seriesField: "service",
            },
          },
        ],
      },
    };
    sessionApi.customSseFrames = [
      `id: 1\nevent: session.output.line\ndata: ${JSON.stringify({
        method: "item/agentMessage/delta",
        params: {
          threadId: "lark:oc_group_1:om_patrol_req",
          turnId: "exec-card-1",
          itemId: "msg-card-1",
          delta: `\`\`\`lark-card\n${JSON.stringify(patrolCard)}\n\`\`\``,
        },
      })}\n\n`,
      `id: 2\nevent: session.execution_completed\ndata: ${JSON.stringify({
        result_text: `\`\`\`lark-card\n${JSON.stringify(patrolCard)}\n\`\`\``,
      })}\n\n`,
    ];

    await channel.emitMessage(
      makeNormalizedMessage({
        content: "跑昨日巡检",
        mentionedBot: true,
        messageId: "om_patrol_req",
      }),
    );

    await waitFor(() =>
      channel.sentMessages.some(
        (m) => typeof m.input === "object" && m.input !== null && "card" in m.input,
      ),
    );
    expect(channel.streamedMessages).toHaveLength(0);
    const sentCard = channel.sentMessages.find(
      (m) => typeof m.input === "object" && m.input !== null && "card" in m.input,
    );
    expect((sentCard?.input as { card: unknown }).card).toEqual(patrolCard);

    // Clicking Stop button authorizes operator, posts /interrupt, and returns native Toast.
    const toast = await channel.emitCardAction({
      chatId: "oc_group_1",
      messageId: "om_card_1",
      operator: { openId: "ou_user_1" },
      action: {
        tag: "button",
        value: {
          action: "stop_execution",
          sessionThreadKey: "lark:oc_group_1:om_patrol_req",
          threadId: "lark:oc_group_1:om_patrol_req",
        },
      },
    });
    expect(toast).toEqual({
      toast: { type: "info", content: "Stopping execution..." },
    });
    expect(sessionApi.interrupts).toHaveLength(1);

    // Unauthorized operator receives error toast without calling /interrupt.
    const denied = await channel.emitCardAction({
      chatId: "oc_other_group",
      messageId: "om_card_2",
      operator: { openId: "ou_stranger" },
      action: {
        tag: "button",
        value: { action: "stop_execution", threadId: "lark:oc_other_group:om_2" },
      },
    });
    expect(denied).toEqual({
      toast: { type: "error", content: "You are not authorized for this action." },
    });
    expect(sessionApi.interrupts).toHaveLength(1);
  });

  // Validates DM chat session mode (shared multi-turn context + /new rotation), POST /internal/trigger auth/allowlist/delivery, and GET /metrics output.
  it("supports continuous DM chat sessions with /new, /internal/trigger, and /metrics", async () => {
    const { bot } = await bootBot({
      dmSessionMode: "chat",
      internalTriggerToken: "secret-trigger-token",
    });

    await channel.emitMessage(
      makeNormalizedMessage({
        chatId: "oc_dm_1",
        chatType: "p2p",
        content: "first DM turn",
        mentionedBot: false,
        messageId: "om_dm_a",
        senderId: "ou_alice",
      }),
    );
    await waitFor(() => sessionApi.executes.length === 1);
    expect(sessionApi.executes[0]?.threadKey).toBe("lark:oc_dm_1:");

    await channel.emitMessage(
      makeNormalizedMessage({
        chatId: "oc_dm_1",
        chatType: "p2p",
        content: "/new",
        mentionedBot: false,
        messageId: "om_dm_new",
        senderId: "ou_alice",
      }),
    );
    await waitFor(() =>
      channel.sentMessages.some((m) =>
        JSON.stringify(m.input).includes("Started a new session"),
      ),
    );

    await channel.emitMessage(
      makeNormalizedMessage({
        chatId: "oc_dm_1",
        chatType: "p2p",
        content: "second DM turn after reset",
        mentionedBot: false,
        messageId: "om_dm_b",
        senderId: "ou_alice",
      }),
    );
    await waitFor(() => sessionApi.executes.length === 2);
    expect(sessionApi.executes[1]?.threadKey).toBe("lark:oc_dm_1:dm-1");

    // Unauthorized internal trigger is rejected with 401; unallowlisted chat with 403; allowlisted chat runs and delivers.
    const unauth = await bot.app.request("/internal/trigger", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ chatId: "oc_group_1", prompt: "daily patrol" }),
    });
    expect(unauth.status).toBe(401);

    const forbidden = await bot.app.request("/internal/trigger", {
      method: "POST",
      headers: {
        authorization: "Bearer secret-trigger-token",
        "content-type": "application/json",
      },
      body: JSON.stringify({ chatId: "oc_not_allowed", prompt: "daily patrol" }),
    });
    expect(forbidden.status).toBe(403);

    const ok = await bot.app.request("/internal/trigger", {
      method: "POST",
      headers: {
        authorization: "Bearer secret-trigger-token",
        "content-type": "application/json",
      },
      body: JSON.stringify({ chatId: "oc_group_1", prompt: "daily patrol" }),
    });
    expect(ok.status).toBe(200);
    const triggerJson = (await ok.json()) as { ok: boolean; chatId: string };
    expect(triggerJson.ok).toBe(true);
    expect(triggerJson.chatId).toBe("oc_group_1");

    const deliverCard = {
      schema: "2.0",
      header: { title: { tag: "plain_text", content: "Workflow Patrol" }, template: "green" },
      body: { elements: [{ tag: "markdown", content: "All green" }] },
    };
    const deliverRes = await bot.app.request("/internal/deliver", {
      method: "POST",
      headers: {
        authorization: "Bearer secret-trigger-token",
        "content-type": "application/json",
      },
      body: JSON.stringify({
        chatId: "oc_group_1",
        content: `\`\`\`lark-card\n${JSON.stringify(deliverCard)}\n\`\`\``,
      }),
    });
    expect(deliverRes.status).toBe(200);
    const deliverJson = (await deliverRes.json()) as {
      ok: boolean;
      cardsSent: number;
    };
    expect(deliverJson.ok).toBe(true);
    expect(deliverJson.cardsSent).toBe(1);

    const metricsRes = await bot.app.request("/metrics");
    expect(metricsRes.status).toBe(200);
    const metricsBody = await metricsRes.text();
    expect(metricsBody).toContain("larkbot_active_live_renders");
    expect(metricsBody).toContain("larkbot_messages_total");
  });
});
