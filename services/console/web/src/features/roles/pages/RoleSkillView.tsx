import { Link, useParams } from "react-router";

import { useSession } from "@/app/session";
import { BackLink } from "@/components/back-link";
import { PageHeader } from "@/components/page-header";
import { RequireAccess } from "@/components/require-access";
import { Button } from "@/components/ui/button";
import { Card } from "@/components/ui/card";
import { SkillMarkdown } from "@/features/skills/sections/SkillParts";

import { useRole, useRoleSkill } from "../api";

export default function RoleSkillViewPage() {
  return (
    <RequireAccess allowed={(me) => me.nav.roles || me.nav.teams}>
      <RoleSkillView />
    </RequireAccess>
  );
}

function RoleSkillView() {
  const { id = "", skillId = "" } = useParams();
  const me = useSession();
  const { data: role } = useRole(id);
  const { data: skill } = useRoleSkill(id, skillId);
  const rolePath = `/console/roles/${id}`;

  return (
    <>
      <BackLink to={rolePath}>{role.name || role.foreign_id || role.id}</BackLink>
      <PageHeader
        className="mt-2"
        title={skill.name}
        subtitle={skill.description}
        actions={
          me.acting_admin && (
            <Button asChild variant="secondary">
              <Link to={`${rolePath}/skills/${skillId}/edit`}>Edit skill</Link>
            </Button>
          )
        }
      />
      <Card className="p-6">
        <SkillMarkdown markdown={skill.instructions} />
      </Card>
    </>
  );
}
