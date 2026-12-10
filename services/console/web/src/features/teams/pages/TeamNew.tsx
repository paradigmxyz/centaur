import { useQueryClient } from "@tanstack/react-query";
import { useNavigate } from "react-router";

import { BackLink } from "@/components/back-link";
import { PageHeader } from "@/components/page-header";
import { RequireAccess } from "@/components/require-access";

import { createTeam } from "../api";
import { TeamForm } from "../sections/TeamForm";

export default function TeamNew() {
  const qc = useQueryClient();
  const navigate = useNavigate();

  return (
    <RequireAccess allowed={(me) => me.acting_admin}>
      <BackLink to="/console/teams">Teams</BackLink>
      <PageHeader title="New Team" className="mt-2" />
      <TeamForm
        onCancel={() => navigate("/console/teams")}
        onSubmit={async (data) => {
          const team = await createTeam(qc, data);
          navigate(`/console/teams/${team.id}`);
        }}
      />
    </RequireAccess>
  );
}
