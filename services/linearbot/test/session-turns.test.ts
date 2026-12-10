import { describe, expect, it } from "bun:test";
import { createMemoryState } from "@chat-adapter/state-memory";

import { type SessionTurnEntry, SessionTurns } from "../src/session-turns";
import { noopLogger } from "../src/utils";

const THREAD = "linear:issue-1:s:sess-1";

function entry(messageId: string, userId: string): SessionTurnEntry {
  return {
    bareSession: false,
    message: {
      attachments: [],
      author: {
        fullName: userId,
        isBot: false,
        isMe: false,
        userId,
        userName: userId,
      },
      id: messageId,
      isMention: true,
      text: messageId,
      threadId: THREAD,
    } as unknown as SessionTurnEntry["message"],
    messageId,
    overrides: {},
    userId,
  };
}

async function turns(now: () => number = Date.now) {
  const state = createMemoryState();
  await state.connect();
  return new SessionTurns(state, noopLogger, now);
}

describe("SessionTurns", () => {
  it("runs the first message and makes later ones wait, in order", async () => {
    const t = await turns();
    const a = entry("a", "ada");
    const b = entry("b", "grace");
    const c = entry("c", "ada");
    expect(await t.admit(THREAD, a)).toEqual({ outcome: "run", start: a });
    expect((await t.admit(THREAD, b)).outcome).toBe("queued");
    expect((await t.admit(THREAD, c)).outcome).toBe("queued");
    expect(await t.finish(THREAD, "a")).toEqual(b);
    expect(await t.finish(THREAD, "b")).toEqual(c);
    expect(await t.finish(THREAD, "c")).toBeUndefined();
  });

  it("steers only for the running turn's own requester with nothing waiting", async () => {
    const t = await turns();
    await t.admit(THREAD, entry("a", "ada"));
    let steers = 0;
    const steer = async () => {
      steers += 1;
      return true;
    };
    // Someone else: never offered to the running turn.
    expect((await t.admit(THREAD, entry("b", "grace"), steer)).outcome).toBe(
      "queued",
    );
    expect(steers).toBe(0);
    // The requester, but another person's turn is waiting: not steered.
    expect((await t.admit(THREAD, entry("c", "ada"), steer)).outcome).toBe(
      "queued",
    );
    expect(steers).toBe(0);
  });

  it("steers the requester's message, and queues it when the turn did not take it", async () => {
    const t = await turns();
    await t.admit(THREAD, entry("a", "ada"));
    expect(
      (await t.admit(THREAD, entry("b", "ada"), async () => true)).outcome,
    ).toBe("steered");
    expect(
      (await t.admit(THREAD, entry("c", "ada"), async () => false)).outcome,
    ).toBe("queued");
    expect((await t.finish(THREAD, "a"))?.messageId).toBe("c");
  });

  it("never steers a message without a sender", async () => {
    const t = await turns();
    await t.admit(THREAD, entry("a", ""));
    let steers = 0;
    const outcome = await t.admit(THREAD, entry("b", ""), async () => {
      steers += 1;
      return true;
    });
    expect(outcome.outcome).toBe("queued");
    expect(steers).toBe(0);
  });

  it("does not let concurrent messages both run", async () => {
    const t = await turns();
    const outcomes = await Promise.all(
      Array.from({ length: 8 }, (_, i) =>
        t.admit(THREAD, entry(`m${i}`, `user-${i}`)),
      ),
    );
    expect(outcomes.filter((o) => o.outcome === "run")).toHaveLength(1);
    expect(outcomes.filter((o) => o.outcome === "queued")).toHaveLength(7);
  });

  it("rejects a message when too many are waiting, without dropping any", async () => {
    const t = await turns();
    await t.admit(THREAD, entry("running", "ada"));
    for (let i = 0; i < 20; i++) {
      expect((await t.admit(THREAD, entry(`w${i}`, "grace"))).outcome).toBe(
        "queued",
      );
    }
    expect((await t.admit(THREAD, entry("extra", "grace"))).outcome).toBe(
      "rejected",
    );
    expect((await t.finish(THREAD, "running"))?.messageId).toBe("w0");
  });

  it("treats a turn that stopped refreshing its claim as gone", async () => {
    let now = 1_000_000;
    const t = await turns(() => now);
    await t.admit(THREAD, entry("a", "ada"));
    now += 60_000;
    await t.heartbeat(THREAD, "a");
    now += 2 * 60_000;
    // Still fresh: the heartbeat was two minutes ago.
    expect((await t.admit(THREAD, entry("b", "grace"))).outcome).toBe("queued");
    now += 4 * 60_000;
    // Stale: the waiting message is started, and the new one waits behind it.
    const c = await t.admit(THREAD, entry("c", "ada"));
    expect(c.outcome).toBe("queued");
    expect(c.start?.messageId).toBe("b");
  });

  it("starts the oldest waiting message when a full queue loses its running turn", async () => {
    let now = 1_000_000;
    const t = await turns(() => now);
    await t.admit(THREAD, entry("running", "ada"));
    for (let i = 0; i < 20; i++) await t.admit(THREAD, entry(`w${i}`, "grace"));
    now += 10 * 60_000;
    // The running turn's claim is stale: the queue head starts, and the new
    // message takes the freed place instead of being refused.
    const next = await t.admit(THREAD, entry("new", "ada"));
    expect(next.start?.messageId).toBe("w0");
    expect(next.outcome).toBe("queued");
    expect((await t.finish(THREAD, "w0"))?.messageId).toBe("w1");
  });

  it("admits a redelivered message only once", async () => {
    const t = await turns();
    expect((await t.admit(THREAD, entry("a", "ada"))).outcome).toBe("run");
    expect((await t.admit(THREAD, entry("a", "ada"))).outcome).toBe(
      "duplicate",
    );
    expect((await t.admit(THREAD, entry("b", "grace"))).outcome).toBe("queued");
    expect((await t.admit(THREAD, entry("b", "grace"))).outcome).toBe(
      "duplicate",
    );
    // A steered message is remembered too.
    await t.finish(THREAD, "a");
    expect(
      (await t.admit(THREAD, entry("c", "grace"), async () => true)).outcome,
    ).toBe("steered");
    expect(
      (await t.admit(THREAD, entry("c", "grace"), async () => true)).outcome,
    ).toBe("duplicate");
    // A refused message is not: resending it later is admitted.
  });

  it("does not remember a message it refused", async () => {
    const t = await turns();
    await t.admit(THREAD, entry("running", "ada"));
    for (let i = 0; i < 20; i++) await t.admit(THREAD, entry(`w${i}`, "grace"));
    expect((await t.admit(THREAD, entry("x", "ada"))).outcome).toBe("rejected");
    await t.finish(THREAD, "running");
    expect((await t.admit(THREAD, entry("x", "ada"))).outcome).toBe("queued");
  });

  it("interrupts under the lock, and only when a turn holds the session", async () => {
    const t = await turns();
    let interrupts = 0;
    const interrupt = async () => {
      interrupts += 1;
      return true;
    };
    expect(await t.requestStop(THREAD, interrupt)).toEqual({
      interrupted: false,
      running: false,
    });
    expect(interrupts).toBe(0);

    await t.admit(THREAD, entry("a", "ada"));
    await t.admit(THREAD, entry("b", "grace"));
    let finished = false;
    let finishing: Promise<void> | undefined;
    const stop = await t.requestStop(THREAD, async () => {
      // The marked turn cannot hand over while the interrupt is in flight.
      finishing = t.finish(THREAD, "a").then(() => {
        finished = true;
      });
      await new Promise((resolve) => setTimeout(resolve, 100));
      expect(finished).toBe(false);
      expect(await t.stopRequested(THREAD, "a")).toBe(true);
      return true;
    });
    expect(stop).toEqual({ interrupted: true, running: true });
    await finishing;
    expect(finished).toBe(true);
    // The mark never reaches the next turn.
    expect(await t.stopRequested(THREAD, "b")).toBe(false);
  });

  it("holds other people's context while a crashed bot's turn may still run", async () => {
    let now = 1_000_000;
    const t = await turns(() => now);
    const calls: string[] = [];
    const run = (userId: string) =>
      t.appendIfSafe(
        THREAD,
        userId,
        async () => void calls.push(`append:${userId}`),
        async () => void calls.push(`hold:${userId}`),
      );
    await t.admit(THREAD, entry("a", "ada"));
    now += 10 * 60_000; // the bot died: a's claim is stale
    expect(await run("grace")).toBe(false);
    expect(await run("ada")).toBe(true);
    // A later turn's execution is accepted, so a's has ended.
    await t.admit(THREAD, entry("b", "grace"));
    await t.executionStarted(THREAD, "b");
    let idle = 0;
    await t.finish(THREAD, "b", async () => void (idle += 1));
    expect(idle).toBe(1);
    expect(await run("ada")).toBe(true);
    expect(calls).toEqual(["hold:grace", "append:ada", "append:ada"]);
  });

  it("appends context only when it cannot reach someone else's turn", async () => {
    const t = await turns();
    const calls: string[] = [];
    const run = (userId: string) =>
      t.appendIfSafe(
        THREAD,
        userId,
        async () => void calls.push(`append:${userId}`),
        async () => void calls.push(`hold:${userId}`),
      );
    expect(await run("grace")).toBe(true); // nothing running
    await t.admit(THREAD, entry("a", "ada"));
    expect(await run("ada")).toBe(true); // the running turn's requester
    expect(await run("grace")).toBe(false); // someone else's turn
    await t.admit(THREAD, entry("b", "grace"));
    expect(await run("ada")).toBe(false); // another person's turn is waiting
    expect(calls).toEqual([
      "append:grace",
      "append:ada",
      "hold:grace",
      "hold:ada",
    ]);
  });

  it("runs onIdle only when nothing is running or waiting", async () => {
    const t = await turns();
    await t.admit(THREAD, entry("a", "ada"));
    await t.admit(THREAD, entry("b", "grace"));
    let idle = 0;
    const onIdle = async () => void (idle += 1);
    await t.finish(THREAD, "a", onIdle);
    expect(idle).toBe(0);
    await t.finish(THREAD, "b", onIdle);
    expect(idle).toBe(1);
  });
});
