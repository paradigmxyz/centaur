import { describe, expect, it } from "bun:test";
import type { Message } from "chat";
import {
  collectInitialContext,
  executeSessionTurn,
  forwardToSessionApi,
  isContentlessApiMessage,
  SessionApiError,
  serializeAttachment,
  serializeMessage,
  toCodexInputLines,
} from "../src/session-api";
import type { LarkbotFetch, LarkbotOptions, LarkChannelLike } from "../src/types";
import { noopLogger } from "../src/utils";

function makeMessage(input: {
  id: string;
  text: string;
  threadId?: string;
  rootId?: string;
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
      rootId: input.rootId,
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
});
