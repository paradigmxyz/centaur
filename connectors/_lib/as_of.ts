// Helpers for connectors that enforce `ctx.asOf` point-in-time cutoffs.

import type { Ctx } from "../centaur";

const ISO_DATE_RE = /^\d{4}-\d{2}-\d{2}$/;

/** The `YYYY-MM-DD` UTC calendar date of `ctx.asOf`, or `null` when no cutoff is active. */
export function asOfDate(ctx: Ctx): string | null {
  if (!ctx.asOf) return null;
  const ms = Date.parse(ctx.asOf);
  if (!Number.isFinite(ms)) {
    throw new Error(`Invalid ctx.asOf timestamp: ${JSON.stringify(ctx.asOf)}`);
  }
  return new Date(ms).toISOString().slice(0, 10);
}

/** Epoch milliseconds of `ctx.asOf`, or `null` when no cutoff is active. */
export function asOfMs(ctx: Ctx): number | null {
  if (!ctx.asOf) return null;
  const ms = Date.parse(ctx.asOf);
  if (!Number.isFinite(ms)) {
    throw new Error(`Invalid ctx.asOf timestamp: ${JSON.stringify(ctx.asOf)}`);
  }
  return ms;
}

/** The UTC `YYYY-MM-DD` calendar date immediately preceding `date`. */
export function dayBefore(date: string): string {
  const ms = Date.parse(`${date}T00:00:00Z`);
  if (!Number.isFinite(ms)) {
    throw new Error(`Invalid YYYY-MM-DD date: ${JSON.stringify(date)}`);
  }
  return new Date(ms - 86_400_000).toISOString().slice(0, 10);
}

/**
 * Clamp an inclusive `YYYY-MM-DD` upper bound to `maxDate`.
 * When `requested` is omitted or later than `maxDate`, returns `maxDate`.
 */
export function clampDate(requested: string | undefined, maxDate: string): string {
  if (!requested) return maxDate;
  const trimmed = requested.trim().slice(0, 10);
  if (!ISO_DATE_RE.test(trimmed)) return maxDate;
  return trimmed < maxDate ? trimmed : maxDate;
}

/**
 * True when `timestamp` parses to a finite instant strictly before `cutoffMs`.
 * Unparseable or missing timestamps return `false` (fail closed).
 */
export function isBeforeCutoff(
  timestamp: string | number | null | undefined,
  cutoffMs: number,
): boolean {
  if (timestamp === null || timestamp === undefined || timestamp === "") return false;
  const ms = typeof timestamp === "number" ? timestamp : Date.parse(timestamp);
  return Number.isFinite(ms) && ms < cutoffMs;
}

/** Fail closed for live-only endpoints that cannot be bounded by `ctx.asOf`. */
export function rejectLiveEndpoint(ctx: Ctx, name: string): void {
  if (ctx.asOf) {
    throw new Error(`${name} is not available when as_of is set (${ctx.asOf})`);
  }
}
