import type { GithubbotOptions } from "./types";

/**
 * Authorization gate for the conversational (comment) path. A comment that
 * @-mentions the bot drives an agent turn in a write-capable sandbox and posts a
 * transcript back, so only sufficiently-trusted authors may trigger it —
 * otherwise any commenter (anyone on a public repo) could steer the agent and
 * read back its tool output. The lifecycle paths (assignment, review-request)
 * are already gated by GitHub permissions, so this applies only to comment
 * mentions and their follow-ups.
 *
 * GitHub stamps every comment with an `author_association` (OWNER / MEMBER /
 * COLLABORATOR / CONTRIBUTOR / FIRST_TIME_CONTRIBUTOR / NONE / …). We trust the
 * collaborator-and-up set by default; a deployment can widen or narrow it, and
 * the sentinel "*" allows everyone (e.g. a fully-private repo where every
 * commenter is already trusted).
 */
export const DEFAULT_ALLOWED_AUTHOR_ASSOCIATIONS = [
  "OWNER",
  "MEMBER",
  "COLLABORATOR",
] as const;

const ALLOW_ALL = "*";

/** Pull `author_association` out of the adapter's raw comment message. */
export function authorAssociationFromRaw(raw: unknown): string | undefined {
  if (!raw || typeof raw !== "object") return undefined;
  const comment = (raw as { comment?: unknown }).comment;
  if (!comment || typeof comment !== "object") return undefined;
  const value = (comment as { author_association?: unknown }).author_association;
  return typeof value === "string" ? value : undefined;
}

/** Normalize the configured allowlist, defaulting when unset or empty. */
export function resolveAllowedAuthorAssociations(
  configured: readonly string[] | undefined,
): string[] {
  const list = (configured ?? DEFAULT_ALLOWED_AUTHOR_ASSOCIATIONS)
    .map((entry) => entry.trim())
    .filter(Boolean)
    .map((entry) => entry.toUpperCase());
  return list.length ? list : [...DEFAULT_ALLOWED_AUTHOR_ASSOCIATIONS];
}

/**
 * Whether a comment's author is allowed to drive a turn. Fails closed: an
 * association we can't read (an unexpected payload shape) is treated as
 * untrusted rather than waved through.
 */
export function isCommentAuthorAllowed(
  raw: unknown,
  options: Pick<GithubbotOptions, "allowedAuthorAssociations">,
): boolean {
  return isAuthorAssociationAllowed(authorAssociationFromRaw(raw), options);
}

export function isAuthorAssociationAllowed(
  association: string | undefined,
  options: Pick<GithubbotOptions, "allowedAuthorAssociations">,
): boolean {
  const allowed = resolveAllowedAuthorAssociations(
    options.allowedAuthorAssociations,
  );
  if (allowed.includes(ALLOW_ALL)) return true;
  if (!association) return false;
  return allowed.includes(association.toUpperCase());
}

export type CommentLookup = {
  owner: string;
  repo: string;
  commentId: number;
  authorLogin: string;
  kind: "issue" | "review";
};

function asRecord(value: unknown): Record<string, unknown> | undefined {
  return value && typeof value === "object" && !Array.isArray(value)
    ? (value as Record<string, unknown>)
    : undefined;
}

/** Identify the exact GitHub comment to re-read when its webhook association is stale. */
export function commentLookupFromRaw(raw: unknown): CommentLookup | undefined {
  const event = asRecord(raw);
  const comment = asRecord(event?.comment);
  const repository = asRecord(event?.repository);
  const fullName = repository?.full_name;
  const commentId = comment?.id;
  const authorLogin = asRecord(comment?.user)?.login;
  if (
    typeof fullName !== "string" ||
    typeof commentId !== "number" ||
    !Number.isSafeInteger(commentId) ||
    commentId <= 0 ||
    typeof authorLogin !== "string" ||
    !authorLogin
  ) {
    return undefined;
  }
  const [owner, repo, ...rest] = fullName.split("/");
  if (!owner || !repo || rest.length > 0) return undefined;
  const kind =
    event?.type === "review_comment" ||
    comment.pull_request_review_id !== undefined ||
    comment.diff_hunk !== undefined
      ? "review"
      : "issue";
  return { owner, repo, commentId, authorLogin, kind };
}

/**
 * Re-check a rejected webhook association against the authenticated API.
 * The returned comment must have the same ID and author; lookup errors fail closed.
 */
export async function resolveCommentAuthorAllowed(
  raw: unknown,
  options: Pick<GithubbotOptions, "allowedAuthorAssociations">,
  verify: (lookup: CommentLookup) => Promise<unknown>,
): Promise<boolean> {
  if (isCommentAuthorAllowed(raw, options)) return true;
  const lookup = commentLookupFromRaw(raw);
  if (!lookup) return false;
  try {
    const comment = asRecord(await verify(lookup));
    const authorLogin = asRecord(comment?.user)?.login;
    if (
      !comment ||
      comment.id !== lookup.commentId ||
      typeof authorLogin !== "string" ||
      authorLogin.toLowerCase() !== lookup.authorLogin.toLowerCase()
    ) {
      return false;
    }
    const association =
      typeof comment.author_association === "string"
        ? comment.author_association
        : undefined;
    return isAuthorAssociationAllowed(association, options);
  } catch {
    return false;
  }
}
