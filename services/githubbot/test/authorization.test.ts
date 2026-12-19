import { describe, expect, test } from "bun:test";
import {
  authorAssociationFromRaw,
  commentLookupFromRaw,
  DEFAULT_ALLOWED_AUTHOR_ASSOCIATIONS,
  isCommentAuthorAllowed,
  resolveAllowedAuthorAssociations,
  resolveCommentAuthorAllowed,
} from "../src/authorization";

function raw(association: unknown): unknown {
  return {
    type: "issue_comment",
    comment: { author_association: association },
  };
}

describe("authorAssociationFromRaw", () => {
  test("reads author_association from the raw comment", () => {
    expect(authorAssociationFromRaw(raw("MEMBER"))).toBe("MEMBER");
  });

  test("undefined for a non-comment / malformed shape", () => {
    expect(authorAssociationFromRaw({ type: "x" })).toBeUndefined();
    expect(authorAssociationFromRaw({ comment: {} })).toBeUndefined();
    expect(authorAssociationFromRaw(null)).toBeUndefined();
    expect(authorAssociationFromRaw("nope")).toBeUndefined();
  });
});

describe("resolveAllowedAuthorAssociations", () => {
  test("defaults when unset, empty, or blank", () => {
    const want = [...DEFAULT_ALLOWED_AUTHOR_ASSOCIATIONS];
    expect(resolveAllowedAuthorAssociations(undefined)).toEqual(want);
    expect(resolveAllowedAuthorAssociations([])).toEqual(want);
    expect(resolveAllowedAuthorAssociations(["  "])).toEqual(want);
  });

  test("uppercases and trims configured values", () => {
    expect(resolveAllowedAuthorAssociations([" owner ", "Member"])).toEqual([
      "OWNER",
      "MEMBER",
    ]);
  });
});

describe("isCommentAuthorAllowed", () => {
  test("allows the default collaborator-and-up set", () => {
    for (const assoc of ["OWNER", "MEMBER", "COLLABORATOR"]) {
      expect(isCommentAuthorAllowed(raw(assoc), {})).toBe(true);
    }
  });

  test("denies contributors and outsiders by default", () => {
    for (const assoc of ["CONTRIBUTOR", "FIRST_TIME_CONTRIBUTOR", "NONE"]) {
      expect(isCommentAuthorAllowed(raw(assoc), {})).toBe(false);
    }
  });

  test("matches case-insensitively", () => {
    expect(isCommentAuthorAllowed(raw("member"), {})).toBe(true);
  });

  test("fails closed when the association can't be read", () => {
    expect(isCommentAuthorAllowed({ comment: {} }, {})).toBe(false);
    expect(isCommentAuthorAllowed(null, {})).toBe(false);
  });

  test("the '*' sentinel allows everyone (incl. unreadable)", () => {
    const opts = { allowedAuthorAssociations: ["*"] };
    expect(isCommentAuthorAllowed(raw("NONE"), opts)).toBe(true);
    expect(isCommentAuthorAllowed(null, opts)).toBe(true);
  });

  test("honors a custom allowlist", () => {
    const opts = { allowedAuthorAssociations: ["contributor"] };
    expect(isCommentAuthorAllowed(raw("CONTRIBUTOR"), opts)).toBe(true);
    expect(isCommentAuthorAllowed(raw("MEMBER"), opts)).toBe(false);
  });
});

function verifiableRaw(type: "issue_comment" | "review_comment" = "issue_comment") {
  return {
    type,
    repository: { full_name: "example/repo" },
    comment: {
      id: 1234,
      author_association: "CONTRIBUTOR",
      user: { login: "Commenter" },
      ...(type === "review_comment" ? { diff_hunk: "@@ -1 +1 @@" } : {}),
    },
  };
}

function apiComment(association = "MEMBER") {
  return {
    id: 1234,
    author_association: association,
    user: { login: "commenter" },
  };
}

describe("commentLookupFromRaw", () => {
  test("identifies issue and review comments", () => {
    expect(commentLookupFromRaw(verifiableRaw())).toEqual({
      owner: "example",
      repo: "repo",
      commentId: 1234,
      authorLogin: "Commenter",
      kind: "issue",
    });
    expect(commentLookupFromRaw(verifiableRaw("review_comment"))?.kind).toBe(
      "review",
    );
  });

  test("fails closed when the repository, comment ID, or author is missing", () => {
    expect(commentLookupFromRaw({ comment: { id: 1 } })).toBeUndefined();
    expect(
      commentLookupFromRaw({
        repository: { full_name: "example/repo" },
        comment: { user: { login: "commenter" } },
      }),
    ).toBeUndefined();
  });
});

describe("resolveCommentAuthorAllowed", () => {
  test("does not re-check an association that is already allowed", async () => {
    let calls = 0;
    const result = await resolveCommentAuthorAllowed(
      raw("MEMBER"),
      {},
      async () => {
        calls += 1;
        return apiComment();
      },
    );
    expect(result).toBe(true);
    expect(calls).toBe(0);
  });

  test("accepts a verified member for an issue comment", async () => {
    let requestedKind: string | undefined;
    const result = await resolveCommentAuthorAllowed(
      verifiableRaw(),
      {},
      async (lookup) => {
        requestedKind = lookup.kind;
        return apiComment();
      },
    );
    expect(result).toBe(true);
    expect(requestedKind).toBe("issue");
  });

  test("uses review lookup data for an inline review comment", async () => {
    let requestedKind: string | undefined;
    const result = await resolveCommentAuthorAllowed(
      verifiableRaw("review_comment"),
      {},
      async (lookup) => {
        requestedKind = lookup.kind;
        return apiComment();
      },
    );
    expect(result).toBe(true);
    expect(requestedKind).toBe("review");
  });

  test("keeps an external contributor denied by the API", async () => {
    const result = await resolveCommentAuthorAllowed(
      verifiableRaw(),
      {},
      async () => apiComment("CONTRIBUTOR"),
    );
    expect(result).toBe(false);
  });

  test("rejects a mismatched comment ID or author", async () => {
    for (const data of [
      { ...apiComment(), id: 9999 },
      { ...apiComment(), user: { login: "someone-else" } },
    ]) {
      expect(
        await resolveCommentAuthorAllowed(verifiableRaw(), {}, async () => data),
      ).toBe(false);
    }
  });

  test("fails closed when the API lookup is unavailable", async () => {
    const result = await resolveCommentAuthorAllowed(
      verifiableRaw(),
      {},
      async () => {
        throw new Error("network unavailable");
      },
    );
    expect(result).toBe(false);
  });
});
