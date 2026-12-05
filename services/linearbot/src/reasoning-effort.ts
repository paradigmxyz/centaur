/**
 * Per-turn-type reasoning effort.
 *
 * The harness already accepts a per-turn effort: the blocks-protocol
 * `reasoning` field is mapped onto codex `turn/start.effort`, and slackbotv2
 * drives it from a `-rsn` flag. This bot's turns are mostly autonomous, though
 * — assignment kickoffs and comment replies on delegated issues — so there is
 * no human-authored message to put a flag into, and every turn ran at the
 * harness's global default.
 *
 * That default is a poor fit in both directions. An assignment turn
 * implementing a whole ticket wants deep thinking; a comment reply does not.
 * With one global setting a deployment chooses between saturating its inference
 * backend on assignment bursts and having implementation turns underthink.
 */

import { normalizeReasoningEffort } from "@centaur/model-catalog";

export { normalizeReasoningEffort };

/** Turn kinds that can carry a distinct effort. */
export type TurnType = "assignment" | "comment";

export type ReasoningEffortPolicy = {
  assignment?: string;
  comment?: string;
};

/** Resolves the configured effort for a turn type, if any is set and valid. */
export function reasoningEffortFor(
  policy: ReasoningEffortPolicy | undefined,
  turnType: TurnType,
): string | undefined {
  return normalizeReasoningEffort(policy?.[turnType]);
}
