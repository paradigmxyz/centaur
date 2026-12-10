import { describe, expect, it } from "bun:test";

import {
  agentSessionsEnabled,
  parseAgentSessionWebhook,
  parseSessionThreadKey,
  SessionNarrator,
} from "../src/agent-sessions";
import type { LinearAgentActivityContent } from "../src/types";
import { noopLogger } from "../src/utils";

describe("agentSessionsEnabled", () => {
  it("turns agent sessions on for true, 1, yes and on, in any case", () => {
    for (const value of ["true", "1", "yes", "on", "TRUE", " On "]) {
      expect(agentSessionsEnabled(value)).toEqual({
        enabled: true,
        unrecognized: false,
      });
    }
  });

  it("turns agent sessions on when unset", () => {
    for (const value of [undefined, "", "  "]) {
      expect(agentSessionsEnabled(value)).toEqual({
        enabled: true,
        unrecognized: false,
      });
    }
  });

  it("turns agent sessions off only when explicitly off", () => {
    for (const value of ["false", "0", "no", "off", "OFF", " No "]) {
      expect(agentSessionsEnabled(value)).toEqual({
        enabled: false,
        unrecognized: false,
      });
    }
  });

  it("keeps agent sessions on for a typo and reports it", () => {
    for (const value of ["ture", "enabled", "2", "flase"]) {
      expect(agentSessionsEnabled(value)).toEqual({
        enabled: true,
        unrecognized: true,
      });
    }
  });
});

describe("parseSessionThreadKey", () => {
  it("reads the issue and session from a session thread key", () => {
    expect(parseSessionThreadKey("linear:issue-1:s:sess-1")).toEqual({
      agentSessionId: "sess-1",
      issueId: "issue-1",
    });
  });

  it("rejects comment-thread and issue-level keys", () => {
    expect(parseSessionThreadKey("linear:issue-1:c:comment-1")).toBeNull();
    expect(parseSessionThreadKey("linear:issue-1")).toBeNull();
    expect(parseSessionThreadKey("slack:C1:123")).toBeNull();
  });
});

describe("parseAgentSessionWebhook", () => {
  const event = (overrides: Record<string, unknown>) =>
    JSON.stringify({
      type: "AgentSessionEvent",
      action: "created",
      agentSession: { id: "sess-1", issueId: "issue-1" },
      ...overrides,
    });

  it("reads a created event", () => {
    expect(parseAgentSessionWebhook(event({}))).toEqual({
      action: "created",
      issueId: "issue-1",
      stop: false,
      threadKey: "linear:issue-1:s:sess-1",
    });
  });

  it("reads the root comment of the session's comment thread", () => {
    expect(
      parseAgentSessionWebhook(
        event({
          agentSession: {
            id: "sess-1",
            issueId: "issue-1",
            comment: { id: "comment-1" },
          },
        }),
      )?.commentId,
    ).toBe("comment-1");
  });

  it("reads the issue id from the nested issue", () => {
    expect(
      parseAgentSessionWebhook(
        event({ agentSession: { id: "sess-1", issue: { id: "issue-9" } } }),
      )?.threadKey,
    ).toBe("linear:issue-9:s:sess-1");
  });

  it("flags a prompted event carrying the stop signal", () => {
    expect(
      parseAgentSessionWebhook(
        event({ action: "prompted", agentActivity: { signal: "stop" } }),
      )?.stop,
    ).toBe(true);
    expect(
      parseAgentSessionWebhook(
        event({ action: "prompted", agentActivity: { signal: null } }),
      )?.stop,
    ).toBe(false);
  });

  it("ignores other webhooks and malformed bodies", () => {
    expect(parseAgentSessionWebhook(event({ type: "Comment" }))).toBeNull();
    expect(parseAgentSessionWebhook(event({ action: "updated" }))).toBeNull();
    expect(parseAgentSessionWebhook(event({ agentSession: {} }))).toBeNull();
    expect(parseAgentSessionWebhook("not json")).toBeNull();
  });
});

describe("SessionNarrator", () => {
  function narrator(fail = false) {
    const posted: Array<{
      agentSessionId: string;
      content: LinearAgentActivityContent;
      ephemeral?: boolean;
    }> = [];
    const client = {
      async createAgentActivity(input: (typeof posted)[number]) {
        if (fail) throw new Error("rate limited");
        posted.push(input);
      },
    };
    return {
      narrator: new SessionNarrator(client, "sess-1", noopLogger),
      posted,
    };
  }

  it("posts a reasoning step as a thought, once it has text", async () => {
    const { narrator: n, posted } = narrator();
    await n.update({
      type: "task_update",
      id: "r1",
      title: "Thinking",
      status: "in_progress",
    });
    expect(posted).toHaveLength(0);
    await n.update({
      type: "task_update",
      id: "r1",
      title: "Thinking",
      status: "in_progress",
      details: "Reading the deploy config",
    });
    await n.update({
      type: "task_update",
      id: "r1",
      title: "Thinking",
      status: "complete",
    });
    expect(posted.map((p) => p.content)).toEqual([
      { type: "thought", body: "Reading the deploy config" },
    ]);
  });

  it("posts a tool call as one action when it starts, with the command on one line", async () => {
    const { narrator: n, posted } = narrator();
    const step = { type: "task_update" as const, id: "c1", title: "Command" };
    await n.update({
      ...step,
      status: "in_progress",
      details: "```sh\npnpm test\n```",
    });
    await n.update({ ...step, status: "in_progress" });
    await n.update({ ...step, status: "complete", output: "ok" });
    expect(posted).toEqual([
      {
        agentSessionId: "sess-1",
        content: { type: "action", action: "Command", parameter: "pnpm test" },
      },
    ]);
  });

  it("keeps the result of a step first seen already complete", async () => {
    const { narrator: n, posted } = narrator();
    await n.update({
      type: "task_update",
      id: "c2",
      title: "Search",
      status: "complete",
      details: "deploy",
      output: "3 matches\n",
    });
    expect(posted[0]?.content).toEqual({
      type: "action",
      action: "Search",
      parameter: "deploy",
      result: "3 matches",
    });
  });

  it("posts a plan update as a thought and leaves failures and answers to the turn", async () => {
    const { narrator: n, posted } = narrator();
    await n.update({ type: "plan_update", title: "Implementation plan" });
    await n.update({ type: "markdown_text", text: "The answer." });
    await n.update({
      type: "task_update",
      id: "c3",
      title: "Command",
      status: "error",
      output: "boom",
    });
    expect(posted.map((p) => p.content)).toEqual([
      { type: "thought", body: "Implementation plan" },
    ]);
  });

  it("never throws when Linear rejects an activity", async () => {
    const { narrator: n, posted } = narrator(true);
    await n.update({ type: "plan_update", title: "Plan" });
    expect(posted).toHaveLength(0);
  });

  it("stops narrating after its activity cap", async () => {
    const { narrator: n, posted } = narrator();
    for (let i = 0; i < 200; i += 1) {
      await n.update({ type: "plan_update", title: `step ${i}` });
    }
    expect(posted).toHaveLength(150);
  });
});
