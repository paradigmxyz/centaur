import { describe, expect, test } from "bun:test";
import {
  authorAssociationFromRaw,
  DEFAULT_ALLOWED_AUTHOR_ASSOCIATIONS,
  isCommentAuthorAllowed,
  isPrivateRepository,
  resolveAllowedAuthorAssociations,
  verifyCommentAuthorAllowed,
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

describe("isPrivateRepository", () => {
  type Octokit = Parameters<typeof isPrivateRepository>[0];
  const octokit = (get: () => Promise<unknown>) =>
    ({ rest: { repos: { get } } }) as unknown as Octokit;

  test("true only for a repository GitHub reports as private", async () => {
    expect(
      await isPrivateRepository(octokit(async () => ({ data: { private: true } })), "o", "r"),
    ).toBe(true);
    expect(
      await isPrivateRepository(octokit(async () => ({ data: { private: false } })), "o", "r"),
    ).toBe(false);
    expect(await isPrivateRepository(octokit(async () => ({ data: {} })), "o", "r")).toBe(false);
  });

  test("fails closed when the repository can't be read", async () => {
    const failing = octokit(async () => {
      throw new Error("Not Found");
    });
    expect(await isPrivateRepository(failing, "o", "r")).toBe(false);
  });
});

describe("verifyCommentAuthorAllowed", () => {
  type Octokit = Parameters<typeof verifyCommentAuthorAllowed>[0];

  function rawComment(
    type: "issue_comment" | "review_comment",
    association: unknown,
    overrides?: {
      commentId?: number;
      authorId?: number;
      authorLogin?: string;
    },
  ): unknown {
    return {
      type,
      repository: { owner: { login: "acme" }, name: "widgets" },
      comment: {
        id: overrides?.commentId ?? 42,
        author_association: association,
        user: {
          id: overrides?.authorId ?? 7,
          login: overrides?.authorLogin ?? "alice",
        },
      },
    };
  }

  test("does not call GitHub API when webhook association is already allowed", async () => {
    let called = false;
    const octokit = {
      rest: {
        pulls: {
          getReviewComment: async () => {
            called = true;
            return { data: {} };
          },
        },
        issues: {
          getComment: async () => {
            called = true;
            return { data: {} };
          },
        },
      },
    } as unknown as Octokit;

    const result = await verifyCommentAuthorAllowed(
      octokit,
      rawComment("review_comment", "MEMBER"),
      {},
    );
    expect(result).toEqual({
      allowed: true,
      association: "MEMBER",
      verifiedViaApi: false,
    });
    expect(called).toBe(false);
  });

  test("allows review comment when REST API verifies MEMBER for CONTRIBUTOR webhook", async () => {
    let seenArgs: unknown;
    const octokit = {
      rest: {
        pulls: {
          getReviewComment: async (args: unknown) => {
            seenArgs = args;
            return {
              data: {
                id: 42,
                author_association: "MEMBER",
                user: { id: 7, login: "alice" },
              },
            };
          },
        },
        issues: {
          getComment: async () => {
            throw new Error("should not call issues.getComment");
          },
        },
      },
    } as unknown as Octokit;

    const result = await verifyCommentAuthorAllowed(
      octokit,
      rawComment("review_comment", "CONTRIBUTOR"),
      {},
    );
    expect(seenArgs).toEqual({ owner: "acme", repo: "widgets", comment_id: 42 });
    expect(result).toEqual({
      allowed: true,
      association: "MEMBER",
      verifiedViaApi: true,
    });
  });

  test("allows issue/PR conversation comment when REST API verifies MEMBER", async () => {
    let seenArgs: unknown;
    const octokit = {
      rest: {
        pulls: {
          getReviewComment: async () => {
            throw new Error("should not call pulls.getReviewComment");
          },
        },
        issues: {
          getComment: async (args: unknown) => {
            seenArgs = args;
            return {
              data: {
                id: 99,
                author_association: "MEMBER",
                user: { id: 7, login: "Alice" },
              },
            };
          },
        },
      },
    } as unknown as Octokit;

    const result = await verifyCommentAuthorAllowed(
      octokit,
      rawComment("issue_comment", "CONTRIBUTOR", { commentId: 99 }),
      {},
    );
    expect(seenArgs).toEqual({ owner: "acme", repo: "widgets", comment_id: 99 });
    expect(result).toEqual({
      allowed: true,
      association: "MEMBER",
      verifiedViaApi: true,
    });
  });

  test("keeps denying external CONTRIBUTOR when REST API also reports CONTRIBUTOR", async () => {
    const octokit = {
      rest: {
        pulls: {
          getReviewComment: async () => ({
            data: {
              id: 42,
              author_association: "CONTRIBUTOR",
              user: { id: 7, login: "alice" },
            },
          }),
        },
      },
    } as unknown as Octokit;

    const result = await verifyCommentAuthorAllowed(
      octokit,
      rawComment("review_comment", "CONTRIBUTOR"),
      {},
    );
    expect(result).toEqual({
      allowed: false,
      association: "CONTRIBUTOR",
      verifiedViaApi: true,
    });
  });

  test("fails closed when API response author or comment id does not match", async () => {
    const wrongAuthor = {
      rest: {
        pulls: {
          getReviewComment: async () => ({
            data: {
              id: 42,
              author_association: "MEMBER",
              user: { id: 999, login: "bob" },
            },
          }),
        },
      },
    } as unknown as Octokit;
    expect(
      (
        await verifyCommentAuthorAllowed(
          wrongAuthor,
          rawComment("review_comment", "CONTRIBUTOR"),
          {},
        )
      ).allowed,
    ).toBe(false);

    const wrongComment = {
      rest: {
        pulls: {
          getReviewComment: async () => ({
            data: {
              id: 43,
              author_association: "MEMBER",
              user: { id: 7, login: "alice" },
            },
          }),
        },
      },
    } as unknown as Octokit;
    expect(
      (
        await verifyCommentAuthorAllowed(
          wrongComment,
          rawComment("review_comment", "CONTRIBUTOR"),
          {},
        )
      ).allowed,
    ).toBe(false);
  });

  test("fails closed when REST API lookup fails or comment metadata is incomplete", async () => {
    const failing = {
      rest: {
        pulls: {
          getReviewComment: async () => {
            throw new Error("502 Bad Gateway");
          },
        },
      },
    } as unknown as Octokit;

    expect(
      await verifyCommentAuthorAllowed(
        failing,
        rawComment("review_comment", "CONTRIBUTOR"),
        {},
      ),
    ).toEqual({
      allowed: false,
      association: "CONTRIBUTOR",
      verifiedViaApi: false,
    });

    expect(
      await verifyCommentAuthorAllowed(
        failing,
        { type: "review_comment", comment: { author_association: "CONTRIBUTOR" } },
        {},
      ),
    ).toEqual({
      allowed: false,
      association: "CONTRIBUTOR",
      verifiedViaApi: false,
    });
  });
});
