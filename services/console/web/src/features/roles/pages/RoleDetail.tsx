import { useState } from "react";
import { useQueryClient } from "@tanstack/react-query";
import { Link, useNavigate, useParams } from "react-router";
import { toast } from "sonner";

import { useSession } from "@/app/session";
import { ErrorAlert } from "@/components/alerts";
import { BackLink } from "@/components/back-link";
import { LabelChips } from "@/components/badges";
import { ConfirmDialog } from "@/components/confirm-dialog";
import { useDocumentTitle } from "@/components/page-header";
import { RequireAccess } from "@/components/require-access";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { TeamBadge } from "@/features/teams/sections/TeamBadge";
import { errorMessage } from "@/lib/api";
import { displayLabel } from "@/lib/format";

import { deleteRole, useRole } from "../api";
import { RoleGrantsSection } from "../sections/RoleGrantsSection";
import {
  RoleBindingsSection,
  RoleHistorySection,
  RoleSettingsSection,
  RoleSkillsSection,
} from "../sections/RoleProfileSections";
import { RoleSlackPermissionsSection } from "../sections/RoleSlackPermissionsSection";

export default function RoleDetailPage() {
  return (
    <RequireAccess allowed={(me) => me.nav.roles || me.nav.teams}>
      <RoleDetail />
    </RequireAccess>
  );
}

function RoleDetail() {
  const { id = "" } = useParams();
  const { data: role } = useRole(id);
  const { acting_admin: admin } = useSession();
  const qc = useQueryClient();
  const navigate = useNavigate();
  const [error, setError] = useState<string | null>(null);
  const title = displayLabel(role);
  useDocumentTitle(title);

  async function run(action: () => Promise<unknown>, done?: string) {
    setError(null);
    try {
      await action();
      if (done) toast.success(done);
      return true;
    } catch (err) {
      const msg = errorMessage(err);
      setError(msg);
      toast.error(msg);
      return false;
    }
  }

  return (
    <div className="space-y-6">
      <div>
        <BackLink to="/console/roles">back to roles</BackLink>
        <div className="mt-2 flex flex-wrap items-center gap-3">
          <h1 className="text-2xl font-semibold tracking-tight">{title}</h1>
          {role.assign_by_default && <Badge variant="secondary">Default role</Badge>}
          {admin && (
            <div className="ml-auto flex items-center gap-2">
              <Button asChild variant="secondary" size="sm">
                <Link to={`/console/roles/${role.id}/edit`}>Edit</Link>
              </Button>
              <ConfirmDialog
                trigger={
                  <Button variant="destructive" size="sm">
                    Delete role
                  </Button>
                }
                title={`Delete ${title}?`}
                description="This removes the role's bindings and grants. Skills owned by the role return to their authors."
                confirmLabel="Delete role"
                onConfirm={async () => {
                  if (await run(() => deleteRole(qc, id), "Role deleted.")) navigate("/console/roles");
                }}
              />
            </div>
          )}
        </div>
        <div className="mt-2 flex flex-wrap items-center gap-2 text-sm">
          <span className="rounded-md border bg-muted/50 px-1.5 py-0.5 font-mono text-xs text-foreground">
            {role.id}
          </span>
          {role.team && <TeamBadge team={role.team} />}
          {role.foreign_id && (
            <>
              <span className="text-muted-foreground">·</span>
              <span className="text-muted-foreground">
                foreign_id: <span className="break-all font-mono text-xs text-foreground">{role.foreign_id}</span>
              </span>
            </>
          )}
        </div>
        {Object.keys(role.labels).length > 0 && (
          <div className="mt-3">
            <LabelChips labels={role.labels} />
          </div>
        )}
      </div>

      {error && <ErrorAlert>{error}</ErrorAlert>}

      <RoleSettingsSection role={role} run={run} admin={admin} />
      <RoleSkillsSection role={role} run={run} admin={admin} />
      <RoleBindingsSection role={role} run={run} admin={admin} />
      {admin && <RoleSlackPermissionsSection role={role} />}
      <RoleGrantsSection role={role} readOnly={!admin} />
      <RoleHistorySection id={role.id} />
    </div>
  );
}
