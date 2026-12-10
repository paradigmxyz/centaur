import { Link } from "react-router";

import { Badge } from "@/components/ui/badge";

import type { TeamSummary } from "../api";

export function TeamBadge({ team }: { team: TeamSummary }) {
  return (
    <Badge asChild variant="outline">
      <Link to={`/console/teams/${team.id}`}>{team.name}</Link>
    </Badge>
  );
}
