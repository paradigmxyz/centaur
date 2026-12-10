import type { Logger, StateAdapter } from "chat";

import type { LinearbotApiMessage } from "./types";
import { errorMessage } from "./utils";

/**
 * Agent-session model: who is running a turn in each session thread, and the
 * messages waiting for their own turn.
 *
 * api-rs runs one turn per thread at a time and steers whichever turn is
 * running, and a turn belongs to the person whose message started it: nobody
 * else may redirect it. So linearbot decides,
 * per session thread, which message runs now, which one is handed to the
 * running turn, and which ones wait. Every decision and the action it protects
 * (starting a turn, steering one, appending context) happen under one lock per
 * thread, and the record lives under its own state key, so no other thread
 * state write can overwrite it.
 */

/** A session message that runs, or waits to run, as a turn of its own. */
export type SessionTurnEntry = {
  /** A session with no comment of its own: a delegation or a description mention. */
  bareSession: boolean;
  message: LinearbotApiMessage;
  messageId: string;
  overrides: { harnessType?: string; model?: string; provider?: string };
  /** The Linear user the turn runs as. */
  userId: string;
};

type SessionTurnRecord = {
  pending: SessionTurnEntry[];
  running?: {
    heartbeatAtMs: number;
    messageId: string;
    /** The person pressed stop while this turn held the session. */
    stopRequested?: boolean;
    userId: string;
  };
};

export type AdmitOutcome =
  /** The message runs now, as a turn of its own. */
  | "run"
  /** The message was handed to the running turn. */
  | "steered"
  /** The message waits for the turns ahead of it. */
  | "queued"
  /** Too many messages are already waiting; this one was not accepted. */
  | "rejected";

const RECORD_TTL_MS = 30 * 24 * 60 * 60 * 1000;
const LOCK_TTL_MS = 60_000;
const LOCK_WAIT_MS = 20_000;
const LOCK_RETRY_MS = 25;
/** How often a running turn refreshes its claim. */
export const SESSION_TURN_HEARTBEAT_MS = 30_000;
/**
 * A running turn that has not refreshed its claim for this long is treated as
 * gone (its linearbot process died), so the session does not stay blocked.
 */
const RUNNING_STALE_MS = 3 * 60_000;
const MAX_PENDING_TURNS = 20;

export class SessionTurns {
  constructor(
    private readonly state: StateAdapter,
    private readonly logger: Logger,
    private readonly now: () => number = Date.now,
  ) {}

  /**
   * Decides what happens to a session message. With nothing running or
   * waiting it runs now. If `steer` is given, the running turn runs as the
   * message's sender, and nothing is waiting, `steer` is called to hand the
   * message to that turn; it returns whether the turn has it. Otherwise the
   * message waits. `start` is the entry the caller must start now, if any: it
   * is `entry` itself for `run`, and can be an older waiting entry when the
   * turn that was running has gone stale.
   */
  async admit(
    threadKey: string,
    entry: SessionTurnEntry,
    steer?: () => Promise<boolean>,
  ): Promise<{ outcome: AdmitOutcome; start?: SessionTurnEntry }> {
    return this.withLock(threadKey, async () => {
      const record = await this.load(threadKey);
      if (!record.running && record.pending.length === 0) {
        record.running = this.claim(entry);
        await this.save(threadKey, record);
        return { outcome: "run", start: entry };
      }
      if (
        steer &&
        entry.userId !== "" &&
        record.running?.userId === entry.userId &&
        record.pending.length === 0 &&
        (await steer())
      ) {
        return { outcome: "steered" };
      }
      // The running turn went stale with messages waiting: start the oldest
      // one first, so a full queue is never stuck refusing new messages.
      const start = record.running ? undefined : record.pending.shift();
      if (start) record.running = this.claim(start);
      const rejected = record.pending.length >= MAX_PENDING_TURNS;
      if (!rejected) record.pending.push(entry);
      if (start || !rejected) await this.save(threadKey, record);
      return { outcome: rejected ? "rejected" : "queued", start };
    });
  }

  /**
   * A turn ended. Returns the waiting entry the caller must start next, if
   * any. When the session is left with nothing running or waiting, `onIdle`
   * runs before the lock is released, so nothing can start in between.
   */
  async finish(
    threadKey: string,
    messageId: string,
    onIdle?: () => Promise<void>,
  ): Promise<SessionTurnEntry | undefined> {
    return this.withLock(threadKey, async () => {
      const record = await this.load(threadKey);
      if (record.running?.messageId === messageId) record.running = undefined;
      const next = record.running ? undefined : record.pending.shift();
      if (next) record.running = this.claim(next);
      await this.save(threadKey, record);
      if (!record.running && onIdle) await onIdle();
      return next;
    });
  }

  /**
   * The person pressed stop. Marks the turn that holds the session, whether
   * it is already executing or still preparing, and returns whether there is
   * one. The mark goes away with the turn, so it never reaches a later one.
   */
  async requestStop(threadKey: string): Promise<boolean> {
    return this.withLock(threadKey, async () => {
      const record = await this.load(threadKey);
      if (!record.running) return false;
      record.running.stopRequested = true;
      await this.save(threadKey, record);
      return true;
    });
  }

  /** Whether stop was pressed while this turn held the session. */
  async stopRequested(threadKey: string, messageId: string): Promise<boolean> {
    const record = await this.load(threadKey);
    return (
      record.running?.messageId === messageId &&
      record.running.stopRequested === true
    );
  }

  /** Refreshes a running turn's claim (best-effort). */
  async heartbeat(threadKey: string, messageId: string): Promise<void> {
    try {
      await this.withLock(threadKey, async () => {
        const record = await this.load(threadKey);
        if (record.running?.messageId !== messageId) return;
        record.running.heartbeatAtMs = this.now();
        await this.save(threadKey, record);
      });
    } catch (error) {
      this.logger.debug("linearbot_session_turn_heartbeat_failed", {
        error: errorMessage(error),
      });
    }
  }

  /**
   * Runs `append` when adding context from `userId` cannot steer someone
   * else's turn: nothing is running or waiting, or the running turn runs as
   * `userId` and nothing is waiting. Otherwise runs `hold`. Either runs before
   * the lock is released. Returns whether `append` ran.
   */
  async appendIfSafe(
    threadKey: string,
    userId: string,
    append: () => Promise<void>,
    hold: () => Promise<void>,
  ): Promise<boolean> {
    return this.withLock(threadKey, async () => {
      const record = await this.load(threadKey);
      const safe =
        record.pending.length === 0 &&
        (!record.running ||
          (userId !== "" && record.running.userId === userId));
      await (safe ? append() : hold());
      return safe;
    });
  }

  private claim(entry: SessionTurnEntry): SessionTurnRecord["running"] {
    return {
      heartbeatAtMs: this.now(),
      messageId: entry.messageId,
      userId: entry.userId,
    };
  }

  private async load(threadKey: string): Promise<SessionTurnRecord> {
    const stored = await this.state.get<SessionTurnRecord>(recordKey(threadKey));
    const record: SessionTurnRecord = {
      pending: stored?.pending ?? [],
      running: stored?.running,
    };
    if (
      record.running &&
      this.now() - record.running.heartbeatAtMs > RUNNING_STALE_MS
    ) {
      this.logger.warn("linearbot_session_turn_stale_dropped", {
        message_id: record.running.messageId,
        thread_id: threadKey,
      });
      record.running = undefined;
    }
    return record;
  }

  private async save(
    threadKey: string,
    record: SessionTurnRecord,
  ): Promise<void> {
    await this.state.set(recordKey(threadKey), record, RECORD_TTL_MS);
  }

  private async withLock<T>(
    threadKey: string,
    fn: () => Promise<T>,
  ): Promise<T> {
    const lockId = `linearbot-session-turns:${threadKey}`;
    const deadline = this.now() + LOCK_WAIT_MS;
    let lock = await this.state.acquireLock(lockId, LOCK_TTL_MS);
    while (!lock) {
      if (this.now() > deadline) {
        throw new Error(`timed out waiting for the session turn lock`);
      }
      await new Promise((resolve) => setTimeout(resolve, LOCK_RETRY_MS));
      lock = await this.state.acquireLock(lockId, LOCK_TTL_MS);
    }
    try {
      return await fn();
    } finally {
      await this.state.releaseLock(lock).catch(() => undefined);
    }
  }
}

function recordKey(threadKey: string): string {
  return `linearbot:session-turns:${threadKey}`;
}
