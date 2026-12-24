import { useQueryClient } from "@tanstack/react-query";
import { useNavigate } from "react-router";
import { toast } from "sonner";

import { PageHeader } from "@/components/page-header";
import { RequireAccess } from "@/components/require-access";

import { createSkill } from "../api";
import { SkillForm } from "../sections/SkillForm";

export default function SkillNewPage() {
  return (
    <RequireAccess allowed={(me) => me.nav.skills}>
      <SkillNew />
    </RequireAccess>
  );
}

function SkillNew() {
  const navigate = useNavigate();
  const queryClient = useQueryClient();

  return (
    <>
      <PageHeader title="New Skill" subtitle="New skills are public. You can make one private from its page after you create it." />
      <SkillForm
        canManageEditors
        cancelTo="/console/skills"
        onSubmit={async (input) => {
          const body = await createSkill(queryClient, input);
          toast.success("Skill created.");
          navigate(`/console/skills/${body.data.id}`);
        }}
      />
    </>
  );
}
