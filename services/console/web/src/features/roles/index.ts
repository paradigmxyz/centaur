import { UsersRound } from "lucide-react";

import type { FeatureModule } from "@/app/types";

const roles: FeatureModule = {
  id: "roles",
  routes: [
    { path: "/console/roles", lazy: () => import("./pages/RolesList").then((m) => ({ Component: m.default })) },
    { path: "/console/roles/new", lazy: () => import("./pages/RoleNew").then((m) => ({ Component: m.default })) },
    { path: "/console/roles/:id/skills/new", lazy: () => import("./pages/RoleSkillEditor").then((m) => ({ Component: m.default })) },
    { path: "/console/roles/:id/skills/:skillId/edit", lazy: () => import("./pages/RoleSkillEditor").then((m) => ({ Component: m.default })) },
    { path: "/console/roles/:id/skills/:skillId", lazy: () => import("./pages/RoleSkillView").then((m) => ({ Component: m.default })) },
    { path: "/console/roles/:id/edit", lazy: () => import("./pages/RoleEdit").then((m) => ({ Component: m.default })) },
    { path: "/console/roles/:id", lazy: () => import("./pages/RoleDetail").then((m) => ({ Component: m.default })) },
  ],
  controlTabs: [
    { id: "roles", label: "Roles", to: "/console/roles", order: 20, visible: (me) => me.acting_admin && me.nav.roles },
  ],
  nav: [
    {
      id: "roles",
      label: "Roles",
      to: "/console/roles",
      icon: UsersRound,
      placement: "group",
      order: 36,
      visible: (me) => !me.acting_admin && me.nav.teams,
    },
  ],
};

export default roles;
