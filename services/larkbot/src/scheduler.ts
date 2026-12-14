import type { Logger, StateAdapter } from "chat";
import { resolveChatAllowlist } from "./lark-allowlist";
import type { LarkbotOptions, LarkbotScheduleEntry } from "./types";
import { errorMessage, isJsonObject, noopLogger, stringValue } from "./utils";

const SCHEDULE_TIME_RE = /^([01]\d|2[0-3]):([0-5]\d)$/;
const DEFAULT_POLL_INTERVAL_MS = 30_000;
const SCHEDULE_DEDUP_TTL_MS = 48 * 60 * 60 * 1000;

const WEEKDAY_INDEX: Record<string, number> = {
  Sun: 0,
  Mon: 1,
  Tue: 2,
  Wed: 3,
  Thu: 4,
  Fri: 5,
  Sat: 6,
};

/**
 * Parse `LARKBOT_SCHEDULES` JSON array into validated schedule entries.
 * Each entry requires `name`, `chatId`, `time` ("HH:MM"), and `prompt`, with
 * optional `timezone` (IANA, defaults to "UTC"), `days` (0=Sun..6=Sat), and
 * turn overrides (`harnessType`, `model`, `personaId`, `reasoning`).
 */
export function parseLarkbotSchedules(
  raw: string | undefined,
): LarkbotScheduleEntry[] | undefined {
  const trimmed = raw?.trim();
  if (!trimmed) return undefined;
  let parsed: unknown;
  try {
    parsed = JSON.parse(trimmed);
  } catch {
    return undefined;
  }
  if (!Array.isArray(parsed)) return undefined;

  const entries: LarkbotScheduleEntry[] = [];
  for (const item of parsed) {
    if (!isJsonObject(item)) continue;
    const name = stringValue(item.name);
    const chatId = stringValue(item.chatId);
    const time = stringValue(item.time);
    const prompt = stringValue(item.prompt);
    if (!name || !chatId || !time || !prompt) continue;
    if (!SCHEDULE_TIME_RE.test(time)) continue;

    const timezone = stringValue(item.timezone) ?? "UTC";
    if (!isValidTimeZone(timezone)) continue;

    let days: number[] | undefined;
    if (Array.isArray(item.days)) {
      const validDays = item.days.filter(
        (d): d is number =>
          typeof d === "number" && Number.isInteger(d) && d >= 0 && d <= 6,
      );
      if (validDays.length > 0) days = Array.from(new Set(validDays));
    }

    const harnessType =
      stringValue(item.harnessType) ?? stringValue(item.harness);
    const model = stringValue(item.model);
    const personaId =
      stringValue(item.personaId) ?? stringValue(item.persona);
    const reasoning =
      stringValue(item.reasoning) ?? stringValue(item.reasoningEffort);

    entries.push({
      chatId,
      name,
      prompt,
      time,
      timezone,
      ...(days ? { days } : {}),
      ...(harnessType ? { harnessType } : {}),
      ...(model ? { model } : {}),
      ...(personaId ? { personaId } : {}),
      ...(reasoning ? { reasoning } : {}),
    });
  }
  return entries.length > 0 ? entries : undefined;
}

export type ZonedWallClock = {
  dateKey: string;
  timeHHMM: string;
  weekday: number;
};

/** Resolve `now` into local `YYYY-MM-DD`, `HH:MM`, and `0..6` weekday in `timeZone`. */
export function formatZonedWallClock(
  now: Date,
  timeZone: string,
): ZonedWallClock {
  const parts = new Intl.DateTimeFormat("en-US", {
    day: "2-digit",
    hour: "2-digit",
    hourCycle: "h23",
    minute: "2-digit",
    month: "2-digit",
    timeZone,
    weekday: "short",
    year: "numeric",
  }).formatToParts(now);

  const get = (type: string): string =>
    parts.find((p) => p.type === type)?.value ?? "";
  const hour = get("hour") === "24" ? "00" : get("hour");
  return {
    dateKey: `${get("year")}-${get("month")}-${get("day")}`,
    timeHHMM: `${hour}:${get("minute")}`,
    weekday: WEEKDAY_INDEX[get("weekday")] ?? 0,
  };
}

export type LarkbotSchedulerHandle = {
  stop(): void;
  /** Exposed for deterministic unit testing of a single clock tick. */
  tick(now?: Date): Promise<void>;
};

/**
 * Lightweight in-process scheduler for single-replica larkbot deployments.
 * Uses Postgres `setIfNotExists` per `(scheduleName, localDate)` so Pod
 * restarts during the trigger minute never double-post.
 */
export function createLarkbotScheduler(input: {
  entries: readonly LarkbotScheduleEntry[];
  logger?: Logger;
  options: LarkbotOptions;
  pollIntervalMs?: number;
  runEntry: (entry: LarkbotScheduleEntry, dateKey: string) => Promise<void>;
  state: StateAdapter;
  trackTask?: <T>(promise: Promise<T>) => Promise<T>;
}): LarkbotSchedulerHandle {
  const logger = input.logger ?? noopLogger;
  let timer: ReturnType<typeof setInterval> | null = null;
  let stopped = false;

  const tick = async (now = new Date()): Promise<void> => {
    if (stopped) return;
    const allowedChats = resolveChatAllowlist(input.options);
    for (const entry of input.entries) {
      const tz = entry.timezone ?? "UTC";
      const wall = formatZonedWallClock(now, tz);
      if (wall.timeHHMM !== entry.time) continue;
      if (entry.days && !entry.days.includes(wall.weekday)) continue;
      if (!allowedChats.includes(entry.chatId)) {
        logger.warn("larkbot_schedule_chat_not_allowlisted", {
          chat_id: entry.chatId,
          schedule: entry.name,
        });
        continue;
      }

      const dedupKey = `larkbot:schedule:${entry.name}:${wall.dateKey}`;
      let claimed = false;
      try {
        claimed = await input.state.setIfNotExists(
          dedupKey,
          "1",
          SCHEDULE_DEDUP_TTL_MS,
        );
      } catch (error) {
        logger.warn("larkbot_schedule_dedup_failed", {
          error: errorMessage(error),
          schedule: entry.name,
        });
        continue;
      }
      if (!claimed) continue;

      logger.info("larkbot_schedule_triggered", {
        chat_id: entry.chatId,
        date_key: wall.dateKey,
        schedule: entry.name,
        timezone: tz,
      });

      const task = input
        .runEntry(entry, wall.dateKey)
        .then(() => {
          logger.info("larkbot_schedule_completed", {
            chat_id: entry.chatId,
            date_key: wall.dateKey,
            schedule: entry.name,
          });
        })
        .catch((error) => {
          logger.error("larkbot_schedule_failed", {
            chat_id: entry.chatId,
            date_key: wall.dateKey,
            error: errorMessage(error),
            schedule: entry.name,
          });
        });
      void (input.trackTask ? input.trackTask(task) : task);
    }
  };

  if (input.entries.length > 0 && (input.pollIntervalMs ?? DEFAULT_POLL_INTERVAL_MS) > 0) {
    timer = setInterval(() => {
      void tick();
    }, input.pollIntervalMs ?? DEFAULT_POLL_INTERVAL_MS);
    timer.unref?.();
    logger.info("larkbot_scheduler_started", {
      count: input.entries.length,
      schedules: input.entries.map((e) => `${e.name}@${e.time}(${e.timezone ?? "UTC"})`),
    });
  }

  return {
    stop() {
      stopped = true;
      if (timer) {
        clearInterval(timer);
        timer = null;
      }
    },
    tick,
  };
}

function isValidTimeZone(tz: string): boolean {
  try {
    new Intl.DateTimeFormat("en-US", { timeZone: tz });
    return true;
  } catch {
    return false;
  }
}
