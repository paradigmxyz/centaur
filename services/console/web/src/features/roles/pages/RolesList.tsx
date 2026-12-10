import { Link } from "react-router";

import { useSession } from "@/app/session";
import { ErrorAlert } from "@/components/alerts";
import { LabelChips } from "@/components/badges";
import { ControlTabs } from "@/components/control-tabs";
import { DataTable, type Column } from "@/components/data-table";
import { PageHeader } from "@/components/page-header";
import { usePageParam } from "@/components/pagination";
import { RequireAccess } from "@/components/require-access";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { TeamBadge } from "@/features/teams/sections/TeamBadge";
import { errorMessage } from "@/lib/api";
import { pluralize, truncateMiddle } from "@/lib/format";

import { useRoleList, type Role } from "../api";

const linkClass = "text-primary hover:underline";

const columns: Column<Role>[] = [
  {
    id: "name",
    header: "Role",
    cell: (role) => (
      <div>
        <div className="flex flex-wrap items-center gap-2">
          <Link to={`/console/roles/${role.id}`} className={`font-medium ${linkClass}`}>
            {role.name || role.foreign_id || role.id}
          </Link>
          {role.assign_by_default && <Badge variant="secondary">Default</Badge>}
        </div>
        {role.description ? (
          <div className="mt-0.5 line-clamp-1 text-xs text-muted-foreground">{role.description}</div>
        ) : (
          <div className="mt-0.5 font-mono text-xs text-muted-foreground">
            {role.foreign_id ? `${truncateMiddle(role.foreign_id)} · ${role.id}` : role.id}
          </div>
        )}
      </div>
    ),
  },
  {
    id: "team",
    header: "Team",
    cell: (role) => (role.team ? <TeamBadge team={role.team} /> : <span className="text-muted-foreground">—</span>),
  },
  {
    id: "defaults",
    header: "Defaults",
    className: "font-mono text-xs text-muted-foreground whitespace-nowrap",
    cell: (role) => {
      const parts = [role.harness, role.model, role.reasoning_effort].filter(Boolean);
      return parts.length > 0 ? parts.join(" · ") : "—";
    },
  },
  {
    id: "labels",
    header: "Labels",
    cell: (role) =>
      Object.keys(role.labels).length > 0 ? (
        <LabelChips labels={role.labels} />
      ) : (
        <span className="text-muted-foreground">—</span>
      ),
  },
  {
    id: "open",
    header: <span className="sr-only">Open</span>,
    className: "w-12 text-right",
    cell: (role) => (
      <Link
        to={`/console/roles/${role.id}`}
        aria-label={`Open ${role.name || role.foreign_id || role.id}`}
        className="text-muted-foreground hover:text-primary"
      >
        →
      </Link>
    ),
  },
];

export default function RolesListPage() {
  return (
    <RequireAccess allowed={(me) => me.nav.roles || me.nav.teams}>
      <RolesList />
    </RequireAccess>
  );
}

function RolesList() {
  const me = useSession();
  const [page, setPage] = usePageParam();
  const list = useRoleList(page);
  const total = list.data?.meta.total;

  return (
    <>
      {me.acting_admin && <ControlTabs />}
      <PageHeader
        title="Roles"
        subtitle={total === undefined ? " " : `${pluralize(total, "role")}.`}
        actions={
          me.acting_admin && (
            <Button asChild>
              <Link to="/console/roles/new">Add Role</Link>
            </Button>
          )
        }
      />
      {list.isError ? (
        <ErrorAlert>Could not load roles: {errorMessage(list.error)}</ErrorAlert>
      ) : (
        <DataTable
          caption="Roles"
          columns={columns}
          rows={list.data?.data}
          loading={list.isLoading}
          rowKey={(role) => role.id}
          empty="No roles yet."
          pagination={
            list.data
              ? { meta: list.data.meta, unit: "role", onPageChange: setPage, hideSinglePage: true }
              : undefined
          }
        />
      )}
    </>
  );
}
