import { Link2 } from "lucide-react";
import { describe, expect, it } from "vitest";

import { isActivePath, visibleControlTabs, visibleNav } from "@/app/shell/nav";
import type { FeatureModule } from "@/app/types";
import botsFeature from "@/features/bots";
import rolesFeature from "@/features/roles";
import teamsFeature from "@/features/teams";
import { adminMe, operatorMe } from "@/test/utils";

const features: FeatureModule[] = [
  {
    id: "a",
    controlTabs: [
      { id: "roles", label: "Roles", to: "/console/roles", order: 20, visible: (me) => me.nav.roles },
      { id: "principals", label: "Principals", to: "/console/principals", order: 10, visible: (me) => me.nav.principals },
    ],
    nav: [
      {
        id: "integrations",
        label: "Integrations",
        to: "/console/integrations",
        icon: Link2,
        placement: "primary",
        order: 10,
        visible: (me) => me.nav.integrations,
      },
    ],
  },
];

describe("shell navigation", () => {
  it("adds a Control entry for admins pointing at the first tab", () => {
    const nav = visibleNav(features, adminMe());
    expect(nav.map((entry) => entry.label)).toEqual(["Control", "Integrations"]);
    expect(nav[0]?.to).toBe("/console/principals");
    expect(nav[0]?.match).toEqual(["/console/principals", "/console/roles"]);
  });

  it("hides Control and admin tabs from operators", () => {
    const me = operatorMe({ nav: { ...operatorMe().nav, integrations: true } });
    expect(visibleNav(features, me).map((entry) => entry.label)).toEqual(["Integrations"]);
    expect(visibleControlTabs(features, me)).toEqual([]);
  });

  it("matches nested paths but not sibling prefixes", () => {
    expect(isActivePath("/console/roles/role_1", ["/console/roles"])).toBe(true);
    expect(isActivePath("/console/rolesx", ["/console/roles"])).toBe(false);
  });

  it("shows Bots in Control tabs for admins and in sidebar only for non-admin bot editors", () => {
    const withBots = [...features, botsFeature];

    const admin = adminMe();
    expect(visibleControlTabs(withBots, admin).map((tab) => tab.id)).toContain("bots");
    expect(visibleNav(withBots, admin).map((entry) => entry.id)).not.toContain("bots");

    const botEditor = operatorMe({ nav: { ...operatorMe().nav, integrations: true, bots: true } });
    expect(visibleControlTabs(withBots, botEditor)).toEqual([]);
    expect(visibleNav(withBots, botEditor).map((entry) => entry.id)).toEqual(["integrations", "bots"]);

    const regularUser = operatorMe({ nav: { ...operatorMe().nav, integrations: true } });
    expect(visibleNav(withBots, regularUser).map((entry) => entry.id)).toEqual(["integrations"]);
  });

  it("shows Teams in sidebar and Roles in Control tabs for admins, and both in sidebar for non-admin team members", () => {
    const withTeams = [...features, botsFeature, teamsFeature, rolesFeature];

    const admin = adminMe();
    expect(visibleControlTabs(withTeams, admin).map((tab) => tab.id)).toContain("roles");
    expect(visibleNav(withTeams, admin).map((entry) => entry.id)).toEqual([
      "control",
      "integrations",
      "teams",
    ]);

    const teamMemberAndBotEditor = operatorMe({
      nav: { ...operatorMe().nav, integrations: true, teams: true, bots: true },
    });
    expect(visibleNav(withTeams, teamMemberAndBotEditor).map((entry) => entry.id)).toEqual([
      "integrations",
      "teams",
      "bots",
      "roles",
    ]);

    const nonMember = operatorMe({ nav: { ...operatorMe().nav, integrations: true, teams: false } });
    expect(visibleNav(withTeams, nonMember).map((entry) => entry.id)).toEqual(["integrations"]);
  });
});
