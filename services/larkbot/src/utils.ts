import type { Logger } from "chat";
import type { JsonObject, LarkbotOptions, LarkbotTrace } from "./types";

export const noopLogger: Logger = {
  debug: () => undefined,
  info: () => undefined,
  warn: () => undefined,
  error: () => undefined,
  child: () => noopLogger,
};

export function nowMs(): number {
  return globalThis.performance?.now?.() ?? Date.now();
}

export function elapsedMs(startedAtMs: number): number {
  return Math.max(0, Math.round(nowMs() - startedAtMs));
}

export function traceLog(
  options: LarkbotOptions,
  event: string,
  trace?: LarkbotTrace,
  fields: JsonObject = {},
): void {
  const logger = options.logger ?? noopLogger;
  logger.info(event, {
    ...(trace
      ? {
          elapsed_ms: elapsedMs(trace.startedAtMs),
          include_context: trace.includeContext,
          message_id: trace.messageId,
          mode: trace.mode,
          open_stream: trace.openStream,
          thread_id: trace.threadId,
        }
      : {}),
    ...fields,
  });
}

export function errorMessage(error: unknown): string {
  if (error instanceof Error) return error.message;
  return String(error);
}

export function stringValue(value: unknown): string | undefined {
  return typeof value === "string" && value.trim() ? value.trim() : undefined;
}

export function isJsonObject(value: unknown): value is JsonObject {
  return Boolean(value && typeof value === "object" && !Array.isArray(value));
}

export async function* toAsyncIterable<T>(
  source: Iterable<T>,
): AsyncIterable<T> {
  for await (const item of source) {
    yield item;
  }
}

/** Surrogate-safe prefix: never cuts between a UTF-16 surrogate pair. */
export function sliceSurrogateSafe(value: string, maxUnits: number): string {
  if (maxUnits <= 0) return "";
  if (value.length <= maxUnits) return value;
  const tail = value.charCodeAt(maxUnits - 1);
  const end = tail >= 0xd800 && tail <= 0xdbff ? maxUnits - 1 : maxUnits;
  return value.slice(0, end);
}

/**
 * In-memory per-chat cap on concurrently executing runs. The pod runs as a
 * single WebSocket replica by design, so a process-local counter is authoritative.
 */
export class ChatExecutionLimiter {
  private readonly counts = new Map<string, number>();
  private readonly maxPerChat: number;

  constructor(maxPerChat: number) {
    this.maxPerChat = maxPerChat;
  }

  /** Returns an idempotent release fn, or null when the chat is at its cap. */
  acquire(chatId: string): (() => void) | null {
    const count = this.counts.get(chatId) ?? 0;
    if (count >= this.maxPerChat) return null;
    this.counts.set(chatId, count + 1);
    let released = false;
    return () => {
      if (released) return;
      released = true;
      const current = this.counts.get(chatId) ?? 0;
      if (current <= 1) this.counts.delete(chatId);
      else this.counts.set(chatId, current - 1);
    };
  }

  inFlight(chatId: string): number {
    return this.counts.get(chatId) ?? 0;
  }
}

/**
 * Single-consumer async queue bridging a producer loop to an AsyncIterable
 * consumer (e.g. the Lark CardKit streaming producer).
 */
export class AsyncTextQueue implements AsyncIterable<string> {
  private readonly values: string[] = [];
  private done = false;
  private wake: (() => void) | null = null;

  push(value: string): void {
    this.values.push(value);
    this.wake?.();
  }

  end(): void {
    this.done = true;
    this.wake?.();
  }

  async *[Symbol.asyncIterator](): AsyncIterator<string> {
    while (true) {
      const value = this.values.shift();
      if (value !== undefined) {
        yield value;
        continue;
      }
      if (this.done) return;
      await new Promise<void>((resolve) => {
        this.wake = () => {
          this.wake = null;
          resolve();
        };
      });
    }
  }
}
