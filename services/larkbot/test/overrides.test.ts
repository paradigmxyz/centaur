import { describe, expect, it } from "bun:test";
import {
  extractLarkMessageOverrides,
  parseLarkChatDefaults,
  parseLarkSlashCommand,
  resolveEffectiveOverrides,
} from "../src/overrides";

describe("larkbot overrides and slash commands", () => {
  // Verifies inline harness, model shortcut, reasoning, persona, and provider flags are parsed and stripped cleanly from prompt text.
  it("extracts and strips inline harness/model/reasoning/persona overrides", () => {
    const parsed = extractLarkMessageOverrides(
      "--opus -rsn high --persona sre Check prod latency",
    );
    expect(parsed).toEqual({
      cleanedText: "Check prod latency",
      harnessType: "claudecode",
      model: "claude-opus-5-5",
      personaId: "sre",
      reasoning: "high",
    });

    const explicit = extractLarkMessageOverrides(
      "--codex --model gpt-5.4 --bedrock inspect logs",
    );
    expect(explicit).toEqual({
      cleanedText: "inspect logs",
      harnessType: "codex",
      model: "gpt-5.4",
      provider: "amazon-bedrock",
    });
  });

  // Validates LARKBOT_CHAT_DEFAULTS JSON parsing and merge precedence (inline > sticky > chatDefaults).
  it("parses per-chat defaults and enforces inline > sticky > default precedence", () => {
    const defaults = parseLarkChatDefaults(
      JSON.stringify({
        oc_alert: { harness: "claude", model: "opus", persona: "sre", reasoning: "hi" },
      }),
    );
    expect(defaults?.oc_alert).toEqual({
      harnessType: "claudecode",
      model: "claude-opus-5-5",
      personaId: "sre",
      reasoning: "high",
    });

    const effective = resolveEffectiveOverrides({
      chatDefaults: defaults?.oc_alert,
      sticky: { model: "claude-sonnet-5-5" },
      inline: { reasoning: "low" },
    });
    expect(effective).toEqual({
      harnessType: "claudecode",
      model: "claude-sonnet-5-5",
      personaId: "sre",
      provider: undefined,
      reasoning: "low",
    });
  });

  // Verifies /new, /reset, /status, and /help recognition with or without leading @mention tokens.
  it("parses slash commands and ignores normal prompts", () => {
    expect(parseLarkSlashCommand("/new")).toEqual({ kind: "new" });
    expect(parseLarkSlashCommand("@Centaur /reset")).toEqual({ kind: "new" });
    expect(parseLarkSlashCommand("@Centaur /status")).toEqual({ kind: "status" });
    expect(parseLarkSlashCommand("帮助")).toEqual({ kind: "help" });
    expect(parseLarkSlashCommand("@Centaur /new feature request")).toBeNull();
  });
});
