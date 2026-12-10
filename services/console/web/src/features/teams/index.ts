import { Users } from "lucide-react";

import type { FeatureModule } from "@/app/types";

const teams: FeatureModule = {
  id: "teams",
  routes: [
    {
      path: "/console/teams",
      lazy: () => import("./pages/TeamsList").then((m) => ({ Component: m.default })),
    },
    {
      path: "/console/teams/new",
      lazy: () => import("./pages/TeamNew").then((m) => ({ Component: m.default })),
    },
    {
      path: "/console/teams/:id",
      lazy: () => import("./pages/TeamDetail").then((m) => ({ Component: m.default })),
    },
  ],
  nav: [
    {
      id: "teams",
      label: "Teams",
      to: "/console/teams",
      icon: Users,
      placement: "group",
      order: 34,
      visible: (me) => me.nav.teams,
    },
  ],
};

export default teams;
