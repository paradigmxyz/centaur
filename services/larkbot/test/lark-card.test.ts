import { describe, expect, it } from "bun:test";
import {
  extractLarkCards,
  formatCardTableAsMarkdown,
  larkCardToFallbackMarkdown,
  startsWithLarkCardFence,
} from "../src/lark-card";

describe("lark-card extraction and fallback", () => {
  // Validates extracting a valid CardKit 2.0 VChart + table + collapsible_panel block, unwrapping interactive envelopes, and preserving surrounding prose.
  it("extracts valid Card 2.0 VChart cards and preserves prose", () => {
    const card = {
      schema: "2.0",
      header: {
        title: { tag: "plain_text", content: "Daily Health Patrol" },
        template: "green",
      },
      body: {
        elements: [
          { tag: "markdown", content: "All core services healthy." },
          {
            tag: "chart",
            chart_spec: {
              type: "line",
              title: { text: "Gateway State Lag (s)" },
              data: { values: [{ t: "08:00", v: 0.1, service: "gateway" }] },
              xField: "t",
              yField: "v",
              seriesField: "service",
            },
          },
          {
            tag: "collapsible_panel",
            expanded: false,
            header: { title: { tag: "plain_text", content: "Details" } },
            elements: [
              {
                tag: "table",
                columns: [
                  { name: "svc", display_name: "Service" },
                  { name: "p99", display_name: "P99" },
                ],
                rows: [{ svc: "gateway", p99: "120ms" }],
              },
            ],
          },
        ],
      },
    };
    const reply = `Summary before card.\n\n\`\`\`lark-card\n${JSON.stringify({ msg_type: "interactive", card })}\n\`\`\`\n\nFollow-up note.`;
    const extracted = extractLarkCards(reply);

    expect(extracted.prose).toBe("Summary before card.\n\nFollow-up note.");
    expect(extracted.cards).toHaveLength(1);
    expect(extracted.cards[0]!.error).toBeUndefined();
    expect(extracted.cards[0]!.card).toEqual(card);
    expect(extracted.cards[0]!.fallbackMarkdown).toContain("### Daily Health Patrol");
    expect(extracted.cards[0]!.fallbackMarkdown).toContain("[Chart: Gateway State Lag (s)]");
    expect(extracted.cards[0]!.fallbackMarkdown).toContain("| Service | P99 |");
    expect(extracted.cards[0]!.fallbackMarkdown).toContain("| gateway | 120ms |");
  });

  // Verifies disallowed component tags, wrong schema versions, invalid JSON, and oversized cards are rejected with readable Markdown fallback instead of raw JSON.
  it("rejects invalid, disallowed, and oversized cards with Markdown fallback", () => {
    const badTag = {
      schema: "2.0",
      header: { title: { tag: "plain_text", content: "Bad Tag" } },
      body: {
        elements: [
          { tag: "markdown", content: "Readable text" },
          { tag: "script", content: "alert(1)" },
        ],
      },
    };
    const deprecatedNote = {
      schema: "2.0",
      body: {
        elements: [
          { tag: "note", elements: [{ tag: "plain_text", content: "Legacy note" }] },
        ],
      },
    };
    const oversized = {
      schema: "2.0",
      body: { elements: [{ tag: "markdown", content: "x".repeat(500) }] },
    };
    const input = [
      "```lark-card\n{not valid json}\n```",
      `\`\`\`lark-card\n${JSON.stringify(badTag)}\n\`\`\``,
      `\`\`\`lark-card\n${JSON.stringify(deprecatedNote)}\n\`\`\``,
      `\`\`\`lark-card\n${JSON.stringify(oversized)}\n\`\`\``,
    ].join("\n");

    const extracted = extractLarkCards(input, 200);
    expect(extracted.cards).toHaveLength(4);
    expect(extracted.cards[0]!.card).toBeNull();
    expect(extracted.cards[0]!.error).toContain("invalid JSON");
    expect(extracted.cards[1]!.card).toBeNull();
    expect(extracted.cards[1]!.error).toContain('disallowed card element tag "script"');
    expect(extracted.cards[1]!.fallbackMarkdown).toContain("Readable text");
    expect(extracted.cards[2]!.card).toBeNull();
    expect(extracted.cards[2]!.error).toContain('disallowed card element tag "note"');
    expect(extracted.cards[2]!.fallbackMarkdown).toBe("Legacy note");
    expect(extracted.cards[3]!.card).toBeNull();
    expect(extracted.cards[3]!.error).toContain("card payload too large");
    expect(extracted.cards[3]!.fallbackMarkdown).toContain("xxx");
  });

  // Checks streaming fence probe helpers and standalone Markdown table/fallback formatting.
  it("detects incremental lark-card fence prefixes and formats tables cleanly", () => {
    expect(startsWithLarkCardFence("  ```la")).toBe(true);
    expect(startsWithLarkCardFence("```lark-card\n{")).toBe(true);
    expect(startsWithLarkCardFence("Hello world")).toBe(false);
    expect(
      formatCardTableAsMarkdown({
        columns: [{ name: "k", display_name: "Key" }, { name: "v", display_name: "Val" }],
        rows: [{ k: "a|b", v: 42 }],
      }),
    ).toBe("| Key | Val |\n| --- | --- |\n| a\\|b | 42 |");
    expect(
      larkCardToFallbackMarkdown({
        schema: "2.0",
        body: {
          elements: [
            { tag: "note", elements: [{ tag: "plain_text", content: "claudecode · 12s" }] },
          ],
        },
      }),
    ).toBe("claudecode · 12s");
  });
});
