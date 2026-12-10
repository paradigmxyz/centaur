import { Link } from "react-router";

import { useSession } from "@/app/session";
import { ErrorAlert } from "@/components/alerts";
import { DataTable, type Column } from "@/components/data-table";
import { PageHeader } from "@/components/page-header";
import { Button } from "@/components/ui/button";
import { errorMessage } from "@/lib/api";

import { useTeams, type Team } from "../api";

const columns: Column<Team>[] = [
  {
    id: "name",
    header: "Name",
    cell: (team) => (
      <Link to={`/console/teams/${team.id}`} className="font-medium text-primary hover:underline">{team.name}</Link>
    ),
  },
  { id: "slug", header: "Slug", className: "font-mono text-xs", cell: (team) => team.slug },
  { id: "members", header: "Members", className: "text-right tabular-nums", cell: (team) => team.member_count },
  { id: "roles", header: "Roles", className: "text-right tabular-nums", cell: (team) => team.role_count },
];

export default function TeamsList() {
  const me = useSession();
  const teams = useTeams();

  return (
    <>
      <PageHeader
        title="Teams"
        actions={me.acting_admin && <Button asChild><Link to="/console/teams/new">New Team</Link></Button>}
      />
      {teams.isError ? (
        <ErrorAlert>{errorMessage(teams.error)}</ErrorAlert>
      ) : (
        <DataTable columns={columns} rows={teams.data ?? []} rowKey={(team) => team.id} loading={teams.isLoading} empty="No teams." />
      )}
    </>
  );
}
