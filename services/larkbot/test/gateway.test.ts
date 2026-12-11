import { describe, expect, it } from "bun:test";
import type { Chat } from "chat";
import { createGatewayController, type GatewayAdapterLike } from "../src/gateway";
import type { LarkChannelLike } from "../src/types";
import { noopLogger } from "../src/utils";

describe("createGatewayController", () => {
  // Validates WebSocket startup, liveness degradation after the 60s stale disconnect window, recovery on reconnected, and single idempotent chat.shutdown().
  it("tracks active health across reconnecting/reconnected transitions and shutdown", async () => {
    let clock = 1_000;
    const handlers: Record<string, Array<(...args: unknown[]) => void>> = {};
    let shutdownCalls = 0;
    let initialized = false;

    const channel: LarkChannelLike = {
      on(event: string, handler: (...args: never[]) => unknown) {
        const fn = handler as (...args: unknown[]) => void;
        (handlers[event] ??= []).push(fn);
        return () => {
          handlers[event] = (handlers[event] ?? []).filter((h) => h !== fn);
        };
      },
    };
    const adapter: GatewayAdapterLike = {
      _getChannel: () => channel,
    };
    const chat = {
      async initialize() {
        initialized = true;
      },
      async shutdown() {
        shutdownCalls += 1;
      },
    } as unknown as Chat;

    const controller = createGatewayController({
      logger: noopLogger,
      now: () => clock,
      onFatalEnd: () => {
        throw new Error("unexpected fatal exit");
      },
    });

    expect(controller.isActive()).toBe(false);
    await controller.start(chat, adapter);
    expect(initialized).toBe(true);
    expect(controller.isActive()).toBe(true);

    // Transient reconnect stays healthy within the 60s window.
    for (const h of handlers.reconnecting ?? []) h();
    clock += 30_000;
    expect(controller.isActive()).toBe(true);

    // Past 60s without reconnecting flips /health to unhealthy.
    clock += 35_000;
    expect(controller.isActive()).toBe(false);

    // Reconnecting restores liveness.
    for (const h of handlers.reconnected ?? []) h();
    expect(controller.isActive()).toBe(true);

    await controller.shutdown();
    await controller.shutdown();
    expect(shutdownCalls).toBe(1);
    expect(controller.isActive()).toBe(false);
  });

  // Verifies beforeInitialize runs to completion before chat.initialize(), and shutdown during pre-init skips initialization without triggering fatal exit.
  it("awaits beforeInitialize before chat.initialize and respects shutdown during pre-init", async () => {
    const events: string[] = [];
    const controller = createGatewayController({
      logger: noopLogger,
      onFatalEnd: () => {
        throw new Error("unexpected fatal exit");
      },
    });
    const chat = {
      async initialize() {
        events.push("chat.initialize");
      },
      async shutdown() {
        events.push("chat.shutdown");
      },
    } as unknown as Chat;
    const adapter: GatewayAdapterLike = { _getChannel: () => null };

    await controller.start(chat, adapter, {
      beforeInitialize: async () => {
        events.push("state.connect");
      },
    });
    expect(events).toEqual(["state.connect", "chat.initialize"]);
    expect(controller.isActive()).toBe(true);

    // Shutdown occurring while beforeInitialize is pending aborts start cleanly.
    const abortEvents: string[] = [];
    let releasePreInit!: () => void;
    const pendingPreInit = new Promise<void>((resolve) => {
      releasePreInit = resolve;
    });
    const abortController = createGatewayController({
      logger: noopLogger,
      onFatalEnd: () => {
        throw new Error("unexpected fatal exit");
      },
    });
    const abortChat = {
      async initialize() {
        abortEvents.push("chat.initialize");
      },
      async shutdown() {
        abortEvents.push("chat.shutdown");
      },
    } as unknown as Chat;

    const startPromise = abortController.start(abortChat, adapter, {
      beforeInitialize: () => pendingPreInit,
    });
    await abortController.shutdown();
    releasePreInit();
    await startPromise;
    expect(abortEvents).toEqual(["chat.shutdown"]);
    expect(abortController.isActive()).toBe(false);
  });

  // Verifies that an initialization failure triggers the fatal-exit hook so Kubernetes restarts with backoff.
  it("invokes onFatalEnd when initial WebSocket connection fails", async () => {
    let fatalCalled = false;
    const controller = createGatewayController({
      logger: noopLogger,
      onFatalEnd: () => {
        fatalCalled = true;
      },
    });
    const failingChat = {
      async initialize() {
        throw new Error("1000040351 Incorrect domain name");
      },
      async shutdown() {},
    } as unknown as Chat;
    const adapter: GatewayAdapterLike = {
      _getChannel: () => null,
    };

    await controller.start(failingChat, adapter);
    expect(fatalCalled).toBe(true);
    expect(controller.isActive()).toBe(false);
  });
});
