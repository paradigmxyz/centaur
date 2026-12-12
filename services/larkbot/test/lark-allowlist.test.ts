import { mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterEach, describe, expect, it } from "bun:test";
import type { Message } from "chat";
import {
  areLarkAllowlistsEmpty,
  clearAllowlistFileCacheForTests,
  extractLarkMessageMeta,
  isAllowedLarkCardOperator,
  isAllowedLarkMessage,
  isLarkDmMessage,
  isLarkStopCommand,
  parseLarkThreadKey,
  resolveChatAllowlist,
} from "../src/lark-allowlist";
import type { LarkbotOptions } from "../src/types";
import { noopLogger } from "../src/utils";

function baseOptions(overrides: Partial<LarkbotOptions> = {}): LarkbotOptions {
  return {
    apiUrl: "http://127.0.0.1:8080",
    appId: "cli_test_app",
    appSecret: "test-secret",
    ...overrides,
  };
}

function makeMessage(overrides: {
  id?: string;
  threadId?: string;
  userId?: string;
  isBot?: boolean | "unknown";
  isMe?: boolean;
  raw?: unknown;
} = {}): Message {
  return {
    attachments: [],
    author: {
      fullName: "Alice",
      isBot: overrides.isBot ?? "unknown",
      isMe: overrides.isMe ?? false,
      userId: overrides.userId ?? "ou_alice",
      userName: "Alice",
    },
    formatted: { children: [], type: "root" },
    id: overrides.id ?? "om_msg_1",
    isMention: true,
    links: [],
    metadata: { dateSent: new Date("2026-12-01T00:00:00.000Z"), edited: false },
    raw: overrides.raw ?? {
      chatId: "oc_group_1",
      chatType: "group",
      messageId: overrides.id ?? "om_msg_1",
      senderId: overrides.userId ?? "ou_alice",
      senderType: "user",
      senderIsBot: false,
      resources: [],
    },
    text: "hello",
    threadId: overrides.threadId ?? "lark:oc_group_1:om_msg_1",
  } as unknown as Message;
}

const originalEnv = {
  chat: process.env.LARKBOT_CHAT_ALLOWLIST,
  dm: process.env.LARKBOT_DM_ALLOWLIST,
  user: process.env.LARKBOT_USER_ALLOWLIST,
  bot: process.env.LARKBOT_TRIGGER_BOT_ALLOWLIST,
};

afterEach(() => {
  for (const [envName, prev] of [
    ["LARKBOT_CHAT_ALLOWLIST", originalEnv.chat],
    ["LARKBOT_DM_ALLOWLIST", originalEnv.dm],
    ["LARKBOT_USER_ALLOWLIST", originalEnv.user],
    ["LARKBOT_TRIGGER_BOT_ALLOWLIST", originalEnv.bot],
  ] as const) {
    if (prev === undefined) delete process.env[envName];
    else process.env[envName] = prev;
  }
});

describe("parseLarkThreadKey", () => {
  // Validates canonical 3-part, 2-part, openDM placeholder, and rejected malformed/non-Lark thread keys.
  it("parses valid Lark thread keys and rejects malformed or foreign keys", () => {
    expect(parseLarkThreadKey("lark:oc_group_1:om_root_1")).toEqual({
      chatId: "oc_group_1",
      rootId: "om_root_1",
    });
    expect(parseLarkThreadKey("lark:ou_user_1:")).toEqual({
      chatId: "ou_user_1",
      rootId: undefined,
    });
    expect(parseLarkThreadKey("lark:oc_group_1")).toEqual({
      chatId: "oc_group_1",
      rootId: undefined,
    });
    expect(parseLarkThreadKey("lark::om_root_1")).toEqual({});
    expect(parseLarkThreadKey("lark:oc_1:om_1:extra")).toEqual({});
    expect(parseLarkThreadKey("slack:C123:123.456")).toEqual({});
  });
});

describe("extractLarkMessageMeta and isLarkDmMessage", () => {
  // Verifies metadata extraction from NormalizedMessage raw payloads including resource filtering and DM detection.
  it("extracts chatType, senderType, rootId, resources, and DM status", () => {
    const msg = makeMessage({
      threadId: "lark:oc_dm_1:om_1",
      raw: {
        chatId: "oc_dm_1",
        chatType: "p2p",
        rootId: "om_root",
        senderType: "user",
        senderIsBot: false,
        resources: [
          { type: "image", fileKey: "img_1" },
          { type: "file", fileKey: "file_1", fileName: "report.pdf" },
          { type: "unknown", fileKey: "ignored" },
        ],
      },
    });

    expect(extractLarkMessageMeta(msg)).toEqual({
      chatId: "oc_dm_1",
      chatType: "p2p",
      resources: [
        { type: "image", fileKey: "img_1", fileName: undefined },
        { type: "file", fileKey: "file_1", fileName: "report.pdf" },
      ],
      rootId: "om_root",
      senderIsBot: false,
      senderType: "user",
    });
    expect(isLarkDmMessage(msg)).toBe(true);
    expect(
      isLarkDmMessage(makeMessage({ threadId: "lark:ou_alice:", raw: {} })),
    ).toBe(true);
    expect(isLarkDmMessage(makeMessage())).toBe(false);
  });
});

describe("isAllowedLarkMessage", () => {
  // Ensures fail-closed behavior when both chat and DM allowlists are empty.
  it("denies group and DM messages when allowlists are empty", () => {
    const opts = baseOptions({ chatAllowlist: [], dmAllowlist: [] });
    expect(areLarkAllowlistsEmpty(opts)).toBe(true);
    expect(isAllowedLarkMessage(makeMessage(), opts, noopLogger)).toBe(false);
    expect(
      isAllowedLarkMessage(
        makeMessage({
          threadId: "lark:oc_dm_1:om_1",
          raw: { chatId: "oc_dm_1", chatType: "p2p", senderType: "user" },
        }),
        opts,
        noopLogger,
      ),
    ).toBe(false);
  });

  // Validates group allowlist matching and optional per-user allowlist enforcement inside allowlisted groups.
  it("allows group messages only for allowlisted chats and optional user allowlist", () => {
    const chatOnly = baseOptions({ chatAllowlist: ["oc_group_1"] });
    expect(isAllowedLarkMessage(makeMessage(), chatOnly, noopLogger)).toBe(
      true,
    );
    expect(
      isAllowedLarkMessage(
        makeMessage({ threadId: "lark:oc_other:om_1" }),
        chatOnly,
        noopLogger,
      ),
    ).toBe(false);

    const withUsers = baseOptions({
      chatAllowlist: ["oc_group_1"],
      userAllowlist: ["ou_bob"],
    });
    expect(isAllowedLarkMessage(makeMessage(), withUsers, noopLogger)).toBe(
      false,
    );
    expect(
      isAllowedLarkMessage(
        makeMessage({ userId: "ou_bob" }),
        withUsers,
        noopLogger,
      ),
    ).toBe(true);
  });

  // Validates DM access requires the sender open_id in dmAllowlist rather than chatAllowlist.
  it("gates p2p direct messages strictly on dmAllowlist", () => {
    const dmMsg = makeMessage({
      threadId: "lark:oc_dm_1:om_1",
      userId: "ou_alice",
      raw: { chatId: "oc_dm_1", chatType: "p2p", senderType: "user" },
    });

    expect(
      isAllowedLarkMessage(
        dmMsg,
        baseOptions({ chatAllowlist: ["oc_dm_1"], dmAllowlist: [] }),
        noopLogger,
      ),
    ).toBe(false);
    expect(
      isAllowedLarkMessage(
        dmMsg,
        baseOptions({ dmAllowlist: ["ou_bob"] }),
        noopLogger,
      ),
    ).toBe(false);
    expect(
      isAllowedLarkMessage(
        dmMsg,
        baseOptions({ dmAllowlist: ["ou_alice"] }),
        noopLogger,
      ),
    ).toBe(true);
  });

  // Verifies self messages, system/anonymous senders, and unknown chat types are always denied, while trigger bots require explicit allowlisting.
  it("blocks self, system, anonymous, unknown chat types, and unallowlisted bots", () => {
    const opts = baseOptions({ chatAllowlist: ["oc_group_1"] });

    expect(
      isAllowedLarkMessage(makeMessage({ isMe: true }), opts, noopLogger),
    ).toBe(false);
    expect(
      isAllowedLarkMessage(
        makeMessage({ raw: { chatType: "group", senderType: "system" } }),
        opts,
        noopLogger,
      ),
    ).toBe(false);
    expect(
      isAllowedLarkMessage(
        makeMessage({ raw: { chatType: "group", senderType: "anonymous" } }),
        opts,
        noopLogger,
      ),
    ).toBe(false);
    expect(
      isAllowedLarkMessage(makeMessage({ raw: {} }), opts, noopLogger),
    ).toBe(false);

    const botMsg = makeMessage({
      userId: "ou_alert_bot",
      raw: { chatType: "group", senderType: "bot", senderIsBot: true },
    });
    expect(isAllowedLarkMessage(botMsg, opts, noopLogger)).toBe(false);
    expect(
      isAllowedLarkMessage(
        botMsg,
        baseOptions({
          chatAllowlist: ["oc_group_1"],
          triggerBotAllowlist: ["ou_alert_bot"],
        }),
        noopLogger,
      ),
    ).toBe(true);
  });

  // Verifies sender userId is trimmed and validated before triggerBotAllowlist evaluation so padded IDs match and blank IDs are rejected.
  it("trims userId before checking triggerBotAllowlist and rejects blank sender IDs", () => {
    const opts = baseOptions({
      chatAllowlist: ["oc_group_1"],
      triggerBotAllowlist: ["ou_alert_bot"],
    });

    expect(
      isAllowedLarkMessage(
        makeMessage({
          userId: "  ou_alert_bot  ",
          raw: { chatType: "group", senderType: "bot", senderIsBot: true },
        }),
        opts,
        noopLogger,
      ),
    ).toBe(true);
    expect(
      isAllowedLarkMessage(
        makeMessage({
          userId: "   ",
          raw: { chatType: "group", senderType: "bot", senderIsBot: true },
        }),
        opts,
        noopLogger,
      ),
    ).toBe(false);
  });
});

describe("isLarkStopCommand", () => {
  // Validates English and Chinese stop/cancel phrasings (with optional @mentions) match while normal troubleshooting prompts do not.
  it("matches English and Chinese interrupt directives and ignores ordinary prompts", () => {
    expect(isLarkStopCommand("stop")).toBe(true);
    expect(isLarkStopCommand("@Centaur please cancel the run!")).toBe(true);
    expect(isLarkStopCommand("kill it now")).toBe(true);
    expect(isLarkStopCommand("停止")).toBe(true);
    expect(isLarkStopCommand("@Centaur机器人 帮我取消执行吧")).toBe(true);
    expect(isLarkStopCommand("别跑了！")).toBe(true);

    expect(isLarkStopCommand("")).toBe(false);
    expect(isLarkStopCommand("stop pod crash loop in prod")).toBe(false);
    expect(isLarkStopCommand("怎么停止这个服务")).toBe(false);
  });

  // Validates hot-reloading allowlists from LARKBOT_ALLOWLIST_FILE unioned with static options and fail-closed card operator checks.
  it("merges hot-reloaded allowlistFile entries and authorizes card action operators", () => {
    clearAllowlistFileCacheForTests();
    const dir = mkdtempSync(join(tmpdir(), "lark-allowlist-"));
    const file = join(dir, "allowlist.json");
    try {
      writeFileSync(
        file,
        JSON.stringify({
          chatAllowlist: ["oc_hot_group"],
          dmAllowlist: ["ou_hot_dm"],
        }),
      );
      const opts = baseOptions({
        allowlistFile: file,
        chatAllowlist: ["oc_static"],
      });
      expect(resolveChatAllowlist(opts)).toEqual(["oc_static", "oc_hot_group"]);
      expect(
        isAllowedLarkCardOperator(
          { chatId: "oc_hot_group", operatorOpenId: "ou_any" },
          opts,
        ),
      ).toBe(true);
      expect(
        isAllowedLarkCardOperator(
          { chatId: "oc_unknown", operatorOpenId: "ou_hot_dm" },
          opts,
        ),
      ).toBe(true);
      expect(
        isAllowedLarkCardOperator(
          { chatId: "oc_unknown", operatorOpenId: "ou_stranger" },
          opts,
        ),
      ).toBe(false);
    } finally {
      clearAllowlistFileCacheForTests();
      rmSync(dir, { force: true, recursive: true });
    }
  });
});
