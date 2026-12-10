import { Suspense } from "react";
import { zodResolver } from "@hookform/resolvers/zod";
import { useQueryClient } from "@tanstack/react-query";
import { useForm } from "react-hook-form";
import { Link, useNavigate, useParams } from "react-router";
import { toast } from "sonner";
import { z } from "zod";

import { ErrorAlert } from "@/components/alerts";
import { BackLink } from "@/components/back-link";
import { TextareaField, TextField } from "@/components/form/fields";
import { applyApiErrors } from "@/components/form/form-errors";
import { PageHeader } from "@/components/page-header";
import { RequireAccess } from "@/components/require-access";
import { Button } from "@/components/ui/button";
import { errorMessage } from "@/lib/api";

import {
  createRoleSkill,
  updateRoleSkill,
  useRole,
  useRoleSkill,
  type RoleOwnedSkill,
  type RoleSkillInput,
} from "../api";

const schema = z.object({
  name: z.string().trim().min(1, "can't be blank").max(64, "is too long (maximum is 64 characters)"),
  description: z.string().trim().min(1, "can't be blank").max(1024, "is too long (maximum is 1024 characters)"),
  instructions: z.string().trim().min(1, "can't be blank"),
});

type Values = z.infer<typeof schema>;
const FIELDS = ["name", "description", "instructions"] as const;

export default function RoleSkillEditorPage() {
  const { id = "", skillId } = useParams();
  return (
    <RequireAccess allowed={(me) => me.acting_admin}>
      <Suspense fallback={null}>
        {skillId ? <EditRoleSkill id={id} skillId={skillId} /> : <NewRoleSkill id={id} />}
      </Suspense>
    </RequireAccess>
  );
}

function NewRoleSkill({ id }: { id: string }) {
  const navigate = useNavigate();
  const queryClient = useQueryClient();
  const { data: role } = useRole(id);
  const roleName = role.name || role.foreign_id || role.id;
  const rolePath = `/console/roles/${role.id}`;

  return (
    <>
      <div className="mb-2">
        <BackLink to={rolePath}>{`back to ${roleName}`}</BackLink>
      </div>
      <PageHeader
        title="New Skill"
        subtitle={`This skill belongs to ${roleName}. Team members can read it from the role.`}
      />
      <RoleSkillForm
        cancelTo={rolePath}
        onSubmit={async (input) => {
          await createRoleSkill(queryClient, role.id, input);
          toast.success("Skill created.");
          navigate(rolePath);
        }}
      />
    </>
  );
}

function EditRoleSkill({ id, skillId }: { id: string; skillId: string }) {
  const navigate = useNavigate();
  const queryClient = useQueryClient();
  const { data: role } = useRole(id);
  const { data: skill } = useRoleSkill(id, skillId);
  const roleName = role.name || role.foreign_id || role.id;
  const rolePath = `/console/roles/${role.id}`;

  return (
    <>
      <div className="mb-2">
        <BackLink to={rolePath}>{`back to ${roleName}`}</BackLink>
      </div>
      <PageHeader
        title="Edit Skill"
        documentTitle={`Edit ${skill.name}`}
        subtitle={`This skill belongs to ${roleName}.`}
      />
      <RoleSkillForm
        key={skill.lock_version}
        skill={skill}
        cancelTo={rolePath}
        onSubmit={async (input) => {
          await updateRoleSkill(queryClient, role.id, skill.id, input);
          toast.success("Skill saved.");
          navigate(rolePath);
        }}
      />
    </>
  );
}

function RoleSkillForm({
  skill,
  onSubmit,
  cancelTo,
}: {
  skill?: RoleOwnedSkill;
  onSubmit: (input: RoleSkillInput) => Promise<void>;
  cancelTo: string;
}) {
  const form = useForm<Values>({
    resolver: zodResolver(schema),
    defaultValues: {
      name: skill?.name ?? "",
      description: skill?.description ?? "",
      instructions: skill?.instructions ?? "# Instructions",
    },
  });
  const serverError = form.formState.errors.root?.server?.message;

  const submit = form.handleSubmit(async (values) => {
    try {
      await onSubmit(skill ? { ...values, lock_version: skill.lock_version } : values);
    } catch (error) {
      applyApiErrors(form.setError, error, FIELDS);
      form.setError("root.server", { type: "server", message: errorMessage(error) });
    }
  });

  return (
    <form onSubmit={submit} className="max-w-5xl space-y-6 rounded-xl border bg-card p-6 shadow-xs" noValidate>
      {serverError && <ErrorAlert>{serverError}</ErrorAlert>}
      <div className="grid gap-5 lg:grid-cols-2">
        <TextField
          control={form.control}
          name="name"
          label="Name"
          placeholder="incident-triage"
          autoComplete="off"
          hint="Unique across all skills. Use lowercase letters, numbers, and hyphens."
        />
        <TextField
          control={form.control}
          name="description"
          label="Description"
          placeholder="What this skill does and when the agent should use it"
          hint="The agent uses this description to decide when the skill applies."
        />
      </div>
      <TextareaField control={form.control} name="instructions" label="Instructions" rows={18} className="font-mono" />
      <div className="flex items-center gap-3">
        <Button type="submit" disabled={form.formState.isSubmitting}>
          {skill ? "Save skill" : "Create skill"}
        </Button>
        <Button asChild variant="secondary">
          <Link to={cancelTo}>Cancel</Link>
        </Button>
      </div>
    </form>
  );
}
