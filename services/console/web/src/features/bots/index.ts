import { Bot } from "lucide-react";

import type { FeatureModule } from "@/app/types";

const bots: FeatureModule = {
  id: "bots",
  routes: [
    { path: "/console/bots", lazy: () => import("./pages/BotsList").then((m) => ({ Component: m.default })) },
    { path: "/console/bots/new", lazy: () => import("./pages/BotNew").then((m) => ({ Component: m.default })) },
    { path: "/console/bots/:id", lazy: () => import("./pages/BotDetail").then((m) => ({ Component: m.default })) },
  ],
  controlTabs: [
    { id: "bots", label: "Bots", to: "/console/bots", order: 15, visible: (me) => me.acting_admin && me.nav.bots },
  ],
  nav: [
    {
      id: "bots",
      label: "Bots",
      to: "/console/bots",
      icon: Bot,
      placement: "group",
      order: 35,
      visible: (me) => !me.acting_admin && me.nav.bots,
    },
  ],
};

export default bots;
