import { describe, expect, it } from "bun:test";
import { createMemoryState } from "@chat-adapter/state-memory";
import {
  createLarkbotScheduler,
  formatZonedWallClock,
  parseLarkbotSchedules,
} from "../src/scheduler";
import { noopLogger } from "../src/utils";

describe("larkbot built-in scheduler", () => {
  // Validates LARKBOT_SCHEDULES JSON parsing, rejecting malformed times or invalid IANA timezones while accepting valid entries.
  it("parses valid schedule entries and ignores invalid times or timezones", () => {
    const parsed = parseLarkbotSchedules(
      JSON.stringify([
        {
          name: "daily-patrol",
          chatId: "oc_ops",
          time: "08:15",
          timezone: "Asia/Hong_Kong",
          prompt: "Run daily patrol",
          harness: "claudecode",
        },
        {
          name: "bad-time",
          chatId: "oc_ops",
          time: "25:99",
          prompt: "nope",
        },
        {
          name: "bad-tz",
          chatId: "oc_ops",
          time: "09:00",
          timezone: "Mars/Olympus",
          prompt: "nope",
        },
      ]),
    );
    expect(parsed).toEqual([
      {
        chatId: "oc_ops",
        harnessType: "claudecode",
        name: "daily-patrol",
        prompt: "Run daily patrol",
        time: "08:15",
        timezone: "Asia/Hong_Kong",
      },
    ]);
  });

  // Verifies Asia/Hong_Kong wall-clock conversion, Postgres setIfNotExists per-day idempotency, weekday filtering, and chat allowlist gating.
  it("fires once per local day in target timezone and enforces chatAllowlist and weekday filter", async () => {
    // 2026-12-11T00:15:00Z == 2026-12-11 08:15 HKT (Friday, weekday=5)
    const hktMorning = new Date("2026-12-11T00:15:00.000Z");
    expect(formatZonedWallClock(hktMorning, "Asia/Hong_Kong")).toEqual({
      dateKey: "2026-12-11",
      timeHHMM: "08:15",
      weekday: 5,
    });

    const state = createMemoryState();
    await state.connect();
    const runs: Array<{ name: string; dateKey: string }> = [];

    const scheduler = createLarkbotScheduler({
      entries: [
        {
          chatId: "oc_allowed",
          name: "daily-patrol",
          prompt: "patrol",
          time: "08:15",
          timezone: "Asia/Hong_Kong",
        },
        {
          chatId: "oc_allowed",
          days: [1], // Monday only -> skipped on Friday
          name: "monday-only",
          prompt: "weekly",
          time: "08:15",
          timezone: "Asia/Hong_Kong",
        },
        {
          chatId: "oc_blocked",
          name: "blocked-chat",
          prompt: "nope",
          time: "08:15",
          timezone: "Asia/Hong_Kong",
        },
      ],
      logger: noopLogger,
      options: {
        apiUrl: "http://127.0.0.1:8080",
        appId: "cli_test",
        appSecret: "secret",
        chatAllowlist: ["oc_allowed"],
      },
      pollIntervalMs: 0,
      runEntry: async (entry, dateKey) => {
        runs.push({ name: entry.name, dateKey });
      },
      state,
    });

    // Non-matching minute does not fire.
    await scheduler.tick(new Date("2026-12-11T00:14:00.000Z"));
    expect(runs).toEqual([]);

    // Matching minute fires once; second poll in the same minute is deduplicated.
    await scheduler.tick(hktMorning);
    await scheduler.tick(new Date("2026-12-11T00:15:30.000Z"));
    await new Promise((r) => setTimeout(r, 10));
    expect(runs).toEqual([{ name: "daily-patrol", dateKey: "2026-12-11" }]);

    // Next day fires again cleanly.
    await scheduler.tick(new Date("2026-12-12T00:15:00.000Z"));
    await new Promise((r) => setTimeout(r, 10));
    expect(runs).toEqual([
      { name: "daily-patrol", dateKey: "2026-12-11" },
      { name: "daily-patrol", dateKey: "2026-12-12" },
    ]);

    scheduler.stop();
  });
});
