import { Readable } from "node:stream";
import { describe, expect, it } from "bun:test";
import type { Message } from "chat";
import {
  collectInitialContext,
  executeSessionTurn,
  extractLarkInteractiveCardText,
  extractLarkMergeForwardText,
  extractLarkRawMessageText,
  fetchWithTimeout,
  forwardToSessionApi,
  interruptSessionExecution,
  isContentlessApiMessage,
  isRetryableSessionApiError,
  rehydrateContextAttachments,
  SessionApiError,
  serializeAttachment,
  serializeMessage,
  toCodexInputLines,
} from "../src/session-api";
import type {
  LarkbotFetch,
  LarkbotOptions,
  LarkChannelLike,
  LarkRawMessageItem,
} from "../src/types";
import { noopLogger } from "../src/utils";

function makeMessage(input: {
  id: string;
  text: string;
  threadId?: string;
  rootId?: string;
  parentId?: string;
  larkThreadId?: string;
  rawContentType?: string;
  dateSent?: string;
  resources?: Array<{ type: string; fileKey: string; fileName?: string }>;
}): Message {
  return {
    attachments: [],
    author: {
      fullName: "Alice",
      isBot: false,
      isMe: false,
      userId: "ou_alice",
      userName: "Alice",
    },
    formatted: { children: [], type: "root" },
    id: input.id,
    isMention: false,
    links: [],
    metadata: {
      dateSent: new Date(input.dateSent ?? "2026-12-01T00:00:00.000Z"),
      edited: false,
    },
    raw: {
      chatId: "oc_group_1",
      chatType: "group",
      messageId: input.id,
      rawContentType: input.rawContentType,
      replyToMessageId: input.parentId,
      rootId: input.rootId,
      threadId: input.larkThreadId,
      resources: input.resources ?? [],
      senderId: "ou_alice",
      senderType: "user",
    },
    text: input.text,
    threadId: input.threadId ?? "lark:oc_group_1:om_root",
  } as unknown as Message;
}

const baseOptions: LarkbotOptions = {
  apiUrl: "http://centaur.test",
  apiKey: "lark-secret-key",
  appId: "cli_test",
  appSecret: "secret",
  logger: noopLogger,
};

describe("collectInitialContext", () => {
  // Skips history fetches completely when the current message is itself the root of a brand-new thread.
  it("skips chat history fetch when triggering message is the thread root", async () => {
    let fetchCalled = false;
    const rootMsg = makeMessage({
      id: "om_root",
      text: "hello",
      threadId: "lark:oc_group_1:om_root",
    });

    const context = await collectInitialContext(
      {
        id: "lark:oc_group_1:om_root",
        adapter: {
          async fetchMessages() {
            fetchCalled = true;
            return { messages: [] };
          },
        },
      },
      rootMsg,
      baseOptions,
    );

    expect(fetchCalled).toBe(false);
    expect(context.map((m) => m.id)).toEqual(["om_root"]);
  });

  // Ensures collectInitialContext reuses an already-serialized current message so attachments are not downloaded twice.
  it("reuses pre-serialized currentMessage without downloading its resources twice", async () => {
    let downloadCalls = 0;
    const channel: LarkChannelLike = {
      async downloadResourceWithMeta() {
        downloadCalls += 1;
        return { buffer: Buffer.from("img-data"), contentType: "image/png" };
      },
    };
    const rootMsg = makeMessage({
      id: "om_root_att",
      text: "see image",
      threadId: "lark:oc_group_1:om_root_att",
      resources: [{ type: "image", fileKey: "img_once" }],
    });

    const preSerialized = await serializeMessage(rootMsg, baseOptions, channel);
    expect(downloadCalls).toBe(1);

    const context = await collectInitialContext(
      {
        id: "lark:oc_group_1:om_root_att",
        adapter: {
          async fetchMessages() {
            return { messages: [] };
          },
        },
      },
      rootMsg,
      baseOptions,
      channel,
      preSerialized,
    );
    expect(downloadCalls).toBe(1);
    expect(context).toEqual([preSerialized]);
  });

  // Verifies single-page history fetch filters out unrelated group threads, backfills an older root message, and orders messages chronologically.
  it("filters chat history to matching rootId and backfills missing root message", async () => {
    const unrelatedMsg = makeMessage({
      id: "om_unrelated",
      rootId: "om_other_root",
      text: "different thread",
      dateSent: "2026-12-01T00:01:00.000Z",
    });
    const priorReply = makeMessage({
      id: "om_reply_1",
      rootId: "om_root",
      text: "first reply",
      dateSent: "2026-12-01T00:02:00.000Z",
    });
    const currentReply = makeMessage({
      id: "om_reply_2",
      rootId: "om_root",
      text: "second reply",
      dateSent: "2026-12-01T00:03:00.000Z",
    });
    const rootMsg = makeMessage({
      id: "om_root",
      text: "original question",
      dateSent: "2026-12-01T00:00:00.000Z",
    });

    const context = await collectInitialContext(
      {
        id: "lark:oc_group_1:om_root",
        adapter: {
          async fetchMessages() {
            return { messages: [currentReply, priorReply, unrelatedMsg] };
          },
          async fetchMessage(_threadId, messageId) {
            return messageId === "om_root" ? rootMsg : null;
          },
        },
      },
      currentReply,
      baseOptions,
    );

    expect(context.map((m) => m.id)).toEqual([
      "om_root",
      "om_reply_1",
      "om_reply_2",
    ]);
  });

  // Ensures history permission errors degrade gracefully to the current message instead of dropping the turn.
  it("falls back to current message when chat history fetch fails", async () => {
    const currentReply = makeMessage({
      id: "om_reply_2",
      rootId: "om_root",
      text: "please check",
    });

    const context = await collectInitialContext(
      {
        id: "lark:oc_group_1:om_root",
        adapter: {
          async fetchMessages() {
            throw new Error("99991672 permission denied");
          },
        },
      },
      currentReply,
      baseOptions,
    );

    expect(context.map((m) => m.id)).toEqual(["om_reply_2"]);
  });

  // Verifies topic-group threads fetch messages via im.v1.message.list(container_id_type="thread"), extract downgraded interactive card text, and backfill a missing root message via message.get.
  it("fetches topic-group thread history via rawClient and backfills missing root card", async () => {
    const listCalls: Array<Record<string, unknown>> = [];
    const getCalls: string[] = [];
    const cardJson = JSON.stringify({
      title: "NodeDown-P1",
      elements: [
        [{ tag: "text", text: "Cluster: prometheus-main" }],
        [{ tag: "text", text: "Target: 10.0.0.1:9100" }],
        [
          { tag: "a", text: "Details", href: "https://alerts.example.com/1" },
          { tag: "text", text: " | " },
          { tag: "a", text: "Silence", href: "https://alerts.example.com/1/silence" },
        ],
      ],
    });
    const rawReply: LarkRawMessageItem = {
      message_id: "om_reply_1",
      msg_type: "text",
      create_time: String(Date.parse("2026-12-01T00:02:00.000Z")),
      body: { content: JSON.stringify({ text: "@_user_1 checking metrics" }) },
      mentions: [{ key: "@_user_1", name: "Bob" }],
      sender: { id: "ou_bob", sender_type: "user", sender_name: "Bob" },
    };
    const rawRootCard: LarkRawMessageItem = {
      message_id: "om_root",
      msg_type: "interactive",
      create_time: String(Date.parse("2026-12-01T00:00:00.000Z")),
      body: { content: cardJson },
      sender: { id: "cli_alertbot", id_type: "app_id", sender_type: "app", sender_name: "Alert Bot" },
    };

    const channel: LarkChannelLike = {
      rawClient: {
        im: {
          v1: {
            message: {
              async list(req) {
                if (req?.params) listCalls.push(req.params);
                return { data: { items: [rawReply], has_more: false } };
              },
              async get(req) {
                const id = req?.path?.message_id ?? "";
                getCalls.push(id);
                return {
                  data: {
                    items: id === "om_root" ? [rawRootCard] : [],
                  },
                };
              },
            },
          },
        },
      },
    };

    const currentReply = makeMessage({
      id: "om_reply_2",
      rootId: "om_root",
      parentId: "om_root",
      larkThreadId: "omt_topic_1",
      text: "please investigate",
      dateSent: "2026-12-01T00:03:00.000Z",
    });

    let adapterFetchCalled = false;
    const context = await collectInitialContext(
      {
        id: "lark:oc_group_1:om_root",
        adapter: {
          async fetchMessages() {
            adapterFetchCalled = true;
            return { messages: [] };
          },
        },
      },
      currentReply,
      baseOptions,
      channel,
    );

    expect(adapterFetchCalled).toBe(false);
    expect(listCalls).toEqual([
      {
        container_id: "omt_topic_1",
        container_id_type: "thread",
        page_size: 50,
        sort_type: "ByCreateTimeDesc",
      },
    ]);
    expect(getCalls).toEqual(["om_root"]);
    expect(context.map((m) => m.id)).toEqual([
      "om_root",
      "om_reply_1",
      "om_reply_2",
    ]);
    expect(context[0]?.text).toBe(
      "NodeDown-P1\nCluster: prometheus-main\nTarget: 10.0.0.1:9100\n[Details](https://alerts.example.com/1) | [Silence](https://alerts.example.com/1/silence)",
    );
    expect(context[1]?.text).toBe("@Bob checking metrics");
  });

  // Verifies normal-group history fallback hydrates collapsed interactive cards via message.get and still backfills root/parent when fetchMessages fails.
  it("hydrates collapsed interactive cards and backfills root/parent when fetchMessages fails", async () => {
    const collapsedRoot = makeMessage({
      id: "om_root",
      text: "[interactive card]",
      rawContentType: "interactive",
      dateSent: "2026-12-01T00:00:00.000Z",
    });
    const currentReply = makeMessage({
      id: "om_reply_1",
      rootId: "om_root",
      parentId: "om_root",
      text: "investigate this alert",
      dateSent: "2026-12-01T00:01:00.000Z",
    });
    const rawCardItem: LarkRawMessageItem = {
      message_id: "om_root",
      msg_type: "interactive",
      create_time: String(Date.parse("2026-12-01T00:00:00.000Z")),
      body: {
        content: JSON.stringify({
          title: "KubePodCrashLooping-S1",
          elements: [[{ tag: "text", text: "Pod api-0 is restarting" }]],
        }),
      },
      sender: { id: "cli_alert", sender_type: "app", sender_name: "Alert Bot" },
    };
    const channel: LarkChannelLike = {
      rawClient: {
        im: {
          v1: {
            message: {
              async get(req) {
                return {
                  data: {
                    items: req?.path?.message_id === "om_root" ? [rawCardItem] : [],
                  },
                };
              },
            },
          },
        },
      },
    };

    // Case 1: adapter returns collapsed placeholder text; rawClient.message.get hydrates it.
    const hydrated = await collectInitialContext(
      {
        id: "lark:oc_group_1:om_root",
        adapter: {
          async fetchMessages() {
            return { messages: [collapsedRoot, currentReply] };
          },
        },
      },
      currentReply,
      baseOptions,
      channel,
    );
    expect(hydrated[0]?.text).toBe(
      "KubePodCrashLooping-S1\nPod api-0 is restarting",
    );

    // Case 2: chat history fetch fails, but rawClient.message.get still backfills the quoted root card.
    const backfilled = await collectInitialContext(
      {
        id: "lark:oc_group_1:om_root",
        adapter: {
          async fetchMessages() {
            throw new Error("chat history unavailable");
          },
        },
      },
      currentReply,
      baseOptions,
      channel,
    );
    expect(backfilled.map((m) => m.id)).toEqual(["om_root", "om_reply_1"]);
    expect(backfilled[0]?.text).toBe(
      "KubePodCrashLooping-S1\nPod api-0 is restarting",
    );
  });
});

describe("extractLarkInteractiveCardText and extractLarkRawMessageText", () => {
  // Validates extracting readable lines from both downgraded Lark History card JSON and native Card 1.0/2.0 payloads without collapsing separate markdown blocks onto one line.
  it("extracts readable text from downgraded history cards and native Card 1.0/2.0 JSON", () => {
    const card2 = JSON.stringify({
      schema: "2.0",
      header: {
        title: { tag: "plain_text", content: "Deployment Alert" },
        subtitle: { tag: "plain_text", content: "us-east-1" },
      },
      body: {
        elements: [
          { tag: "markdown", content: "**Service**: payments-api" },
          { tag: "markdown", content: "**Error rate**: 12.4%" },
          {
            tag: "div",
            fields: [
              { text: { tag: "lark_md", content: "**Env**\nprod" } },
              { text: { tag: "lark_md", content: "**Severity**\nP1" } },
            ],
          },
        ],
      },
    });

    expect(extractLarkInteractiveCardText(card2)).toBe(
      [
        "Deployment Alert",
        "us-east-1",
        "**Service**: payments-api",
        "**Error rate**: 12.4%",
        "**Env**\nprod",
        "**Severity**\nP1",
      ].join("\n"),
    );

    const postJson = JSON.stringify({
      zh_cn: {
        title: "Incident Notes",
        content: [
          [
            { tag: "text", text: "See " },
            { tag: "a", text: "runbook", href: "https://docs.example.com/rb" },
          ],
        ],
      },
    });
    expect(extractLarkRawMessageText("post", postJson)).toBe(
      "Incident Notes\nSee [runbook](https://docs.example.com/rb)",
    );
  });

  // Verifies merge_forward message bundles expand child text and interactive cards chronologically via extractLarkMergeForwardText and collectInitialContext.
  it("expands merge_forward bundles including forwarded interactive cards", async () => {
    const mergeItems: LarkRawMessageItem[] = [
      {
        message_id: "om_mf_root",
        msg_type: "merge_forward",
        create_time: String(Date.parse("2026-12-01T00:00:00.000Z")),
        body: { content: "Merged and Forwarded Message" },
        sender: { id: "ou_alice", sender_type: "user", sender_name: "Alice" },
      },
      {
        message_id: "om_mf_child_2",
        upper_message_id: "om_mf_root",
        msg_type: "text",
        create_time: String(Date.parse("2026-12-01T00:00:10.000Z")),
        body: { content: JSON.stringify({ text: "restart happened twice" }) },
        sender: { id: "ou_bob", sender_type: "user", sender_name: "Bob" },
      },
      {
        message_id: "om_mf_child_1",
        upper_message_id: "om_mf_root",
        msg_type: "interactive",
        create_time: String(Date.parse("2026-12-01T00:00:05.000Z")),
        body: {
          content: JSON.stringify({
            title: "HighLatency-P1",
            elements: [[{ tag: "text", text: "p99 > 2s on checkout" }]],
          }),
        },
        sender: { id: "cli_alert", sender_type: "app", sender_name: "Alert Bot" },
      },
    ];

    const expanded = extractLarkMergeForwardText(mergeItems, "om_mf_root");
    expect(expanded).toContain("<forwarded_messages>");
    expect(expanded.indexOf("HighLatency-P1")).toBeLessThan(
      expanded.indexOf("restart happened twice"),
    );

    const channel: LarkChannelLike = {
      rawClient: {
        im: {
          v1: {
            message: {
              async get(req) {
                return {
                  data: {
                    items:
                      req?.path?.message_id === "om_mf_root" ? mergeItems : [],
                  },
                };
              },
            },
          },
        },
      },
    };
    const currentReply = makeMessage({
      id: "om_reply_mf",
      rootId: "om_mf_root",
      parentId: "om_mf_root",
      text: "check these forwarded logs",
      dateSent: "2026-12-01T00:01:00.000Z",
    });

    const context = await collectInitialContext(
      {
        id: "lark:oc_group_1:om_mf_root",
        adapter: {
          async fetchMessages() {
            return { messages: [] };
          },
        },
      },
      currentReply,
      baseOptions,
      channel,
    );
    expect(context[0]?.id).toBe("om_mf_root");
    expect(context[0]?.text).toContain("HighLatency-P1");
    expect(context[0]?.text).toContain("p99 > 2s on checkout");
    expect(context[0]?.text).toContain("restart happened twice");
  });
});

describe("serializeMessage and attachments", () => {
  // Validates downloading Lark raw resources via channel, skipping stickers, enforcing maxAttachmentBytes, and generating codex input lines.
  it("downloads non-sticker Lark resources and enforces size cap", async () => {
    const channel: LarkChannelLike = {
      async downloadResourceWithMeta(_messageId, fileKey) {
        if (fileKey === "img_small") {
          return {
            buffer: Buffer.from("png-bytes"),
            contentType: "image/png",
          };
        }
        return {
          buffer: Buffer.alloc(64),
          contentType: "application/pdf",
        };
      },
    };

    const msg = makeMessage({
      id: "om_media_1",
      text: "check these",
      resources: [
        { type: "sticker", fileKey: "stk_1" },
        { type: "image", fileKey: "img_small", fileName: "shot.png" },
        { type: "file", fileKey: "file_big", fileName: "big.pdf" },
      ],
    });

    const serialized = await serializeMessage(
      msg,
      { downloadAttachments: true, maxAttachmentBytes: 32 },
      channel,
    );

    expect(serialized.attachments).toHaveLength(2);
    expect(serialized.attachments[0]).toEqual(
      expect.objectContaining({
        dataBase64: Buffer.from("png-bytes").toString("base64"),
        mimeType: "image/png",
        name: "shot.png",
        type: "image",
      }),
    );
    expect(serialized.attachments[1]?.fetchError).toContain("too large");
    expect(isContentlessApiMessage(serialized)).toBe(false);

    const lines = toCodexInputLines(serialized, serialized.threadId);
    expect(lines).toHaveLength(1);
    expect(lines[0]).toContain("data:image/png;base64");
  });

  // Ensures serializeAttachment never issues outbound HTTP fetches for arbitrary attachment.url values (preventing SSRF), while still inlining data/fetchData.
  it("does not fetch arbitrary attachment URLs and inlines only data or fetchData", async () => {
    const urlOnly = await serializeAttachment({
      mimeType: "image/png",
      name: "metadata.png",
      type: "image",
      url: "http://169.254.169.254/latest/meta-data/",
    });
    expect(urlOnly.dataBase64).toBeUndefined();
    expect(urlOnly.fetchError).toBeUndefined();
    expect(urlOnly.url).toBe("http://169.254.169.254/latest/meta-data/");

    const withFetchData = await serializeAttachment({
      fetchData: async () => Buffer.from("safe-bytes"),
      mimeType: "text/plain",
      name: "note.txt",
      type: "file",
    });
    expect(withFetchData.dataBase64).toBe(
      Buffer.from("safe-bytes").toString("base64"),
    );
  });
});

describe("forwardToSessionApi and executeSessionTurn", () => {
  // Verifies createSession metadata, bearer header, append payload, and redaction of internal api-rs error bodies during executeSessionTurn.
  it("sends lark_conversation_name metadata and redacts error bodies in SessionApiError", async () => {
    const requests: Array<{ url: string; body: unknown; auth: string | null }> =
      [];
    const fakeFetch: LarkbotFetch = async (input, init) => {
      const url = String(input);
      const headers = new Headers(init?.headers);
      requests.push({
        url,
        auth: headers.get("authorization"),
        body: init?.body ? JSON.parse(String(init.body)) : null,
      });
      if (url.endsWith("/execute")) {
        return new Response("internal stack trace: db host 10.0.0.5", {
          status: 500,
          statusText: "Internal Server Error",
        });
      }
      return new Response(JSON.stringify({ ok: true }), { status: 200 });
    };

    const apiMsg = await serializeMessage(
      makeMessage({ id: "om_1", text: "ping" }),
    );
    const forwardInput = {
      actorUserId: "ou_alice",
      afterEventId: 0,
      chatType: "group" as const,
      conversationName: "Engineering Alerts",
      executeMessage: apiMsg,
      messages: [apiMsg],
      onEventId: () => {},
      threadId: "lark:oc_group_1:om_1",
    };

    await forwardToSessionApi({ ...baseOptions, fetch: fakeFetch }, forwardInput);
    expect(requests.map((r) => new URL(r.url).pathname)).toEqual([
      "/api/session/lark%3Aoc_group_1%3Aom_1",
      "/api/session/lark%3Aoc_group_1%3Aom_1/messages",
    ]);

    let caught: unknown;
    try {
      await executeSessionTurn({ ...baseOptions, fetch: fakeFetch }, forwardInput);
    } catch (error) {
      caught = error;
    }

    expect(requests[0]?.auth).toBe("Bearer lark-secret-key");
    expect(
      (requests[0]?.body as { metadata: Record<string, unknown> }).metadata,
    ).toEqual(
      expect.objectContaining({
        lark_chat_id: "oc_group_1",
        lark_chat_type: "group",
        lark_conversation_name: "Engineering Alerts",
        platform: "lark",
        source: "larkbot",
        user_id: "ou_alice",
      }),
    );

    expect(caught).toBeInstanceOf(SessionApiError);
    const apiErr = caught as SessionApiError;
    expect(apiErr.retryable).toBe(true);
    expect(apiErr.message).not.toContain("10.0.0.5");
  });

  // Verifies toCodexInputLines and executeSessionTurn prepend chronological Lark thread context and earlier attachments ahead of the current user request.
  it("injects prior thread context and attachments into execute input_lines", async () => {
    let executeBody: { input_lines: string[] } | undefined;
    const fakeFetch: LarkbotFetch = async (input, init) => {
      if (String(input).endsWith("/execute")) {
        executeBody = JSON.parse(String(init?.body)) as { input_lines: string[] };
        return new Response(
          JSON.stringify({
            ok: true,
            execution_id: "exec-ctx-1",
            status: "running",
            thread_key: "lark:oc_group_1:om_root",
          }),
          { status: 200 },
        );
      }
      return new Response(JSON.stringify({ ok: true }), { status: 200 });
    };

    const priorCard = await serializeMessage(
      makeMessage({
        id: "om_root",
        text: "NodeDown-P1\nTarget: 10.0.0.1:9100",
        dateSent: "2026-12-01T00:00:00.000Z",
      }),
    );
    priorCard.author.fullName = "Alert Bot";
    priorCard.attachments = [
      {
        dataBase64: Buffer.from("png-bytes").toString("base64"),
        mimeType: "image/png",
        name: "graph.png",
        size: 9,
        type: "image",
      },
    ];
    const currentMsg = await serializeMessage(
      makeMessage({
        id: "om_reply_1",
        rootId: "om_root",
        text: "please triage this alert",
        dateSent: "2026-12-01T00:01:00.000Z",
      }),
    );

    const lines = toCodexInputLines(currentMsg, "lark:oc_group_1:om_root", [
      priorCard,
      currentMsg,
    ]);
    expect(lines).toHaveLength(1);
    const parsed = JSON.parse(lines[0]!) as {
      message: { content: Array<{ type: string; text?: string; url?: string }> };
    };
    expect(parsed.message.content[0]?.text).toContain("# Lark Thread Context");
    expect(parsed.message.content[0]?.text).toContain("1. Alert Bot:");
    expect(parsed.message.content[0]?.text).toContain("NodeDown-P1");
    expect(parsed.message.content[0]?.text).toContain("Target: 10.0.0.1:9100");
    expect(parsed.message.content[0]?.text).toContain("# Current Request");
    expect(parsed.message.content[1]?.text).toContain(
      "Earlier Lark thread attachment from Alert Bot",
    );
    expect(parsed.message.content[2]?.url).toContain(
      "data:image/png;base64,",
    );
    expect(parsed.message.content[3]?.text).toBe("please triage this alert");

    await executeSessionTurn(
      { ...baseOptions, fetch: fakeFetch },
      {
        actorUserId: "ou_alice",
        afterEventId: 0,
        executeContextMessages: [priorCard],
        executeMessage: currentMsg,
        messages: [priorCard, currentMsg],
        onEventId: () => {},
        threadId: "lark:oc_group_1:om_root",
      },
    );
    expect(executeBody?.input_lines).toEqual(lines);
  });

  // Verifies requester identity is injected on standalone turns, fetchWithTimeout aborts stalled HTTP requests into retryable AbortErrors, and interruptSessionExecution calls POST /interrupt.
  it("injects requester identity, enforces fetchWithTimeout, and posts /interrupt", async () => {
    const soloMsg = await serializeMessage(
      makeMessage({ id: "om_solo", text: "status check" }),
    );
    const soloLines = toCodexInputLines(soloMsg, "lark:oc_group_1:om_solo");
    const parsedSolo = JSON.parse(soloLines[0]!) as {
      message: { content: Array<{ text?: string }> };
    };
    expect(parsedSolo.message.content[0]?.text).toContain(
      "From: Alice (ou_alice)",
    );
    expect(parsedSolo.message.content[1]?.text).toBe("status check");

    const hungFetch: LarkbotFetch = (_input, init) =>
      new Promise<Response>((_resolve, reject) => {
        init?.signal?.addEventListener("abort", () => {
          const err = new Error("aborted");
          err.name = "AbortError";
          reject(err);
        });
      });

    let timeoutErr: unknown;
    try {
      await fetchWithTimeout(
        hungFetch,
        "http://centaur.test/api/session/x",
        { method: "POST" },
        20,
        "create session",
      );
    } catch (error) {
      timeoutErr = error;
    }
    expect(timeoutErr).toBeInstanceOf(Error);
    expect((timeoutErr as Error).name).toBe("AbortError");
    expect((timeoutErr as Error).message).toContain("timed out after 20ms");
    expect(isRetryableSessionApiError(timeoutErr)).toBe(true);

    let interruptUrl = "";
    let interruptBody: unknown;
    const okFetch: LarkbotFetch = async (input, init) => {
      interruptUrl = String(input);
      interruptBody = init?.body ? JSON.parse(String(init.body)) : null;
      return new Response(
        JSON.stringify({
          ok: true,
          interrupted: true,
          execution_id: "exec-9",
          thread_key: "lark:oc_group_1:om_solo",
        }),
        { status: 200 },
      );
    };
    const interrupted = await interruptSessionExecution(
      { ...baseOptions, fetch: okFetch },
      "lark:oc_group_1:om_solo",
      "user stop",
    );
    expect(new URL(interruptUrl).pathname).toBe(
      "/api/session/lark%3Aoc_group_1%3Aom_solo/interrupt",
    );
    expect(interruptBody).toEqual({ reason: "user stop" });
    expect(interrupted.interrupted).toBe(true);
  });

  // Validates default_harness_type forwarding, 409 HarnessConflict retry fallback, and model/reasoning/persona pass-through.
  it("sends default_harness_type, retries 409 HarnessConflict with existing harness, and forwards turn overrides", async () => {
    const createBodies: Array<Record<string, unknown>> = [];
    let attempt = 0;
    const conflictFetch: LarkbotFetch = async (_input, init) => {
      const body = JSON.parse(String(init?.body ?? "{}")) as Record<
        string,
        unknown
      >;
      createBodies.push(body);
      attempt += 1;
      if (attempt === 1) {
        return new Response(
          JSON.stringify({ existing_harness: "claudecode" }),
          { status: 409, statusText: "Conflict" },
        );
      }
      return new Response(JSON.stringify({ ok: true }), { status: 200 });
    };

    await forwardToSessionApi(
      {
        ...baseOptions,
        defaultHarnessType: "codex",
        fetch: conflictFetch,
      },
      {
        afterEventId: 0,
        messages: [],
        onEventId: () => undefined,
        personaId: "sre",
        threadId: "lark:oc_group_1:om_conflict",
      },
    );

    expect(createBodies).toEqual([
      expect.objectContaining({
        default_harness_type: "codex",
        persona_id: "sre",
      }),
      expect.objectContaining({
        harness_type: "claudecode",
        persona_id: "sre",
      }),
    ]);
    expect(createBodies[0]?.harness_type).toBeUndefined();

    const lines = toCodexInputLines(
      {
        attachments: [],
        author: {
          fullName: "Alice",
          isBot: false,
          isMe: false,
          userId: "ou_1",
          userName: "alice",
        },
        id: "om_1",
        isMention: true,
        raw: {},
        text: "check latency",
        threadId: "lark:oc_group_1:om_1",
        timestamp: "2026-12-11T00:00:00.000Z",
      },
      "lark:oc_group_1:om_1",
      undefined,
      { model: "claude-opus-5-5", reasoning: "high" },
    );
    const parsedLine = JSON.parse(lines[0]!) as Record<string, unknown>;
    expect(parsedLine.model).toBe("claude-opus-5-5");
    expect(parsedLine.reasoning).toBe("high");
  });

  // Verifies stream-bounded attachment downloads abort early on oversize payloads, pendingContextMessages attachments rehydrate from fetchMetadata, and Card 2.0 table/chart elements extract cleanly.
  it("aborts oversized resource streams early, rehydrates stripped context attachments, and extracts Card 2.0 tables/charts", async () => {
    let destroyed = false;
    const channel: LarkChannelLike = {
      rawClient: {
        im: {
          v1: {
            messageResource: {
              async get() {
                const stream = new Readable({
                  read() {
                    this.push(Buffer.alloc(60, 0x41));
                  },
                });
                const origDestroy = stream.destroy.bind(stream);
                stream.destroy = ((err?: Error) => {
                  destroyed = true;
                  return origDestroy(err);
                }) as typeof stream.destroy;
                return {
                  headers: { "content-type": "image/png" },
                  getReadableStream: () => stream,
                };
              },
            },
          },
        },
      },
    };

    const msg = makeMessage({
      id: "om_big_img",
      text: "",
      resources: [{ type: "image", fileKey: "img_big" }],
    });
    const serialized = await serializeMessage(
      msg,
      { downloadAttachments: true, maxAttachmentBytes: 100 },
      channel,
    );
    expect(destroyed).toBe(true);
    expect(serialized.attachments[0]?.dataBase64).toBeUndefined();
    expect(serialized.attachments[0]?.fetchError).toContain("too large");

    const smallChannel: LarkChannelLike = {
      async downloadResourceWithMeta() {
        return { buffer: Buffer.from("pngbytes"), contentType: "image/png" };
      },
    };
    const rehydrated = await rehydrateContextAttachments(
      [
        {
          attachments: [
            {
              fetchMetadata: { fileKey: "img_small", messageId: "om_prev" },
              mimeType: "image/png",
              name: "shot.png",
              type: "image",
            },
          ],
          author: {
            fullName: "Bob",
            isBot: false,
            isMe: false,
            userId: "ou_2",
            userName: "bob",
          },
          id: "om_prev",
          isMention: false,
          raw: undefined,
          text: "",
          threadId: "lark:oc_group_1:om_root",
          timestamp: "2026-12-11T00:00:00.000Z",
        },
      ],
      { downloadAttachments: true, maxAttachmentBytes: 1024 },
      smallChannel,
    );
    expect(rehydrated[0]?.attachments[0]?.dataBase64).toBe(
      Buffer.from("pngbytes").toString("base64"),
    );

    const cardText = extractLarkInteractiveCardText(
      JSON.stringify({
        schema: "2.0",
        header: { title: { tag: "plain_text", content: "Daily Patrol" } },
        body: {
          elements: [
            {
              tag: "chart",
              chart_spec: { title: { text: "Gateway Perps Lag" } },
            },
            {
              tag: "table",
              columns: [
                { name: "svc", display_name: "Service" },
                { name: "lag", display_name: "Lag" },
              ],
              rows: [{ svc: "ws-mm", lag: "85ms" }],
            },
          ],
        },
      }),
    );
    expect(cardText).toContain("Daily Patrol");
    expect(cardText).toContain("[chart: Gateway Perps Lag]");
    expect(cardText).toContain("| Service | Lag |");
    expect(cardText).toContain("| ws-mm | 85ms |");
  });
});
