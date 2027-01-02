import type { GitHubAdapter } from "@chat-adapter/github";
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

export type CommentAuthorizationResult = {
  allowed: boolean;
  association?: string;
  verifiedViaApi: boolean;
};

type CommentLookupTarget = {
  kind: "issue_comment" | "review_comment";
  owner: string;
  repo: string;
  commentId: number;
  authorId?: number;
  authorLogin?: string;
};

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
  const allowed = resolveAllowedAuthorAssociations(
    options.allowedAuthorAssociations,
  );
  if (allowed.includes(ALLOW_ALL)) return true;
  const association = authorAssociationFromRaw(raw);
  if (!association) return false;
  return allowed.includes(association.toUpperCase());
}

function commentLookupTargetFromRaw(raw: unknown): CommentLookupTarget | null {
  if (!raw || typeof raw !== "object") return null;
  const record = raw as {
    type?: unknown;
    comment?: unknown;
    repository?: unknown;
  };
  if (record.type !== "issue_comment" && record.type !== "review_comment") {
    return null;
  }
  if (!record.comment || typeof record.comment !== "object") return null;
  if (!record.repository || typeof record.repository !== "object") return null;

  const comment = record.comment as { id?: unknown; user?: unknown };
  const commentId =
    typeof comment.id === "number" &&
    Number.isSafeInteger(comment.id) &&
    comment.id > 0
      ? comment.id
      : undefined;
  if (commentId === undefined) return null;

  const repository = record.repository as {
    name?: unknown;
    owner?: unknown;
  };
  const ownerObj =
    repository.owner && typeof repository.owner === "object"
      ? (repository.owner as { login?: unknown })
      : undefined;
  const owner =
    typeof ownerObj?.login === "string" && ownerObj.login.trim()
      ? ownerObj.login.trim()
      : undefined;
  const repo =
    typeof repository.name === "string" && repository.name.trim()
      ? repository.name.trim()
      : undefined;
  if (!owner || !repo) return null;

  const user =
    comment.user && typeof comment.user === "object"
      ? (comment.user as { id?: unknown; login?: unknown })
      : undefined;
  const authorId =
    typeof user?.id === "number" && Number.isSafeInteger(user.id)
      ? user.id
      : undefined;
  const authorLogin =
    typeof user?.login === "string" && user.login.trim()
      ? user.login.trim()
      : undefined;
  if (authorId === undefined && authorLogin === undefined) return null;

  return {
    kind: record.type,
    owner,
    repo,
    commentId,
    ...(authorId !== undefined ? { authorId } : {}),
    ...(authorLogin !== undefined ? { authorLogin } : {}),
  };
}

/**
 * Authorizes a comment author using the webhook's `author_association`, and
 * when that value is outside the allowlist, verifies the exact comment and
 * author through GitHub's REST API before denying.
 *
 * GitHub webhooks can occasionally report `CONTRIBUTOR` for an organization
 * member even when the REST API reports `MEMBER` for the same comment. Fails
 * closed on missing metadata, mismatched comment/author, or lookup errors.
 */
export async function verifyCommentAuthorAllowed(
  octokit: GitHubAdapter["octokit"],
  raw: unknown,
  options: Pick<GithubbotOptions, "allowedAuthorAssociations">,
): Promise<CommentAuthorizationResult> {
  const allowed = resolveAllowedAuthorAssociations(
    options.allowedAuthorAssociations,
  );
  const webhookAssociation = authorAssociationFromRaw(raw);
  if (allowed.includes(ALLOW_ALL)) {
    return {
      allowed: true,
      association: webhookAssociation,
      verifiedViaApi: false,
    };
  }
  if (
    webhookAssociation &&
    allowed.includes(webhookAssociation.toUpperCase())
  ) {
    return {
      allowed: true,
      association: webhookAssociation,
      verifiedViaApi: false,
    };
  }

  const target = commentLookupTargetFromRaw(raw);
  if (!target) {
    return {
      allowed: false,
      association: webhookAssociation,
      verifiedViaApi: false,
    };
  }

  try {
    const response =
      target.kind === "review_comment"
        ? await octokit.rest.pulls.getReviewComment({
            owner: target.owner,
            repo: target.repo,
            comment_id: target.commentId,
          })
        : await octokit.rest.issues.getComment({
            owner: target.owner,
            repo: target.repo,
            comment_id: target.commentId,
          });
    const data = response?.data as
      | {
          id?: unknown;
          author_association?: unknown;
          user?: { id?: unknown; login?: unknown } | null;
        }
      | undefined;
    if (!data || data.id !== target.commentId) {
      return {
        allowed: false,
        association: webhookAssociation,
        verifiedViaApi: true,
      };
    }
    if (target.authorId !== undefined && data.user?.id !== target.authorId) {
      return {
        allowed: false,
        association: webhookAssociation,
        verifiedViaApi: true,
      };
    }
    if (
      target.authorLogin !== undefined &&
      (typeof data.user?.login !== "string" ||
        data.user.login.toLowerCase() !== target.authorLogin.toLowerCase())
    ) {
      return {
        allowed: false,
        association: webhookAssociation,
        verifiedViaApi: true,
      };
    }
    const verifiedAssociation =
      typeof data.author_association === "string"
        ? data.author_association
        : undefined;
    if (!verifiedAssociation) {
      return {
        allowed: false,
        association: webhookAssociation,
        verifiedViaApi: true,
      };
    }
    return {
      allowed: allowed.includes(verifiedAssociation.toUpperCase()),
      association: verifiedAssociation,
      verifiedViaApi: true,
    };
  } catch {
    return {
      allowed: false,
      association: webhookAssociation,
      verifiedViaApi: false,
    };
  }
}

/**
 * Whether a repository is private. The chain of thought carries tool commands
 * and their output, so it is posted only where every reader already has access.
 * Fails closed: an unreadable repository counts as public.
 */
export async function isPrivateRepository(
  octokit: GitHubAdapter["octokit"],
  owner: string,
  repo: string,
): Promise<boolean> {
  try {
    const { data } = await octokit.rest.repos.get({ owner, repo });
    return data.private === true;
  } catch {
    return false;
  }
}
