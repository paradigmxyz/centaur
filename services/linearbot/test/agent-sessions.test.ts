import { describe, expect, it } from "bun:test";

import { agentSessionsEnabled } from "../src/agent-sessions";

describe("agentSessionsEnabled", () => {
  it("turns agent sessions on for true, 1, yes and on, in any case", () => {
    for (const value of ["true", "1", "yes", "on", "TRUE", " On "]) {
      expect(agentSessionsEnabled(value)).toEqual({
        enabled: true,
        unrecognized: false,
      });
    }
  });

  it("keeps agent sessions off when unset or explicitly off", () => {
    for (const value of [undefined, "", "false", "0", "no", "off", "OFF"]) {
      expect(agentSessionsEnabled(value)).toEqual({
        enabled: false,
        unrecognized: false,
      });
    }
  });

  it("keeps agent sessions off for a typo and reports it", () => {
    for (const value of ["ture", "enabled", "2"]) {
      expect(agentSessionsEnabled(value)).toEqual({
        enabled: false,
        unrecognized: true,
      });
    }
  });
});
