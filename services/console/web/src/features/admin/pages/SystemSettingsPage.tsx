import { useQueryClient } from "@tanstack/react-query";
import { useEffect, useState, type FormEvent } from "react";
import { Controller, useForm } from "react-hook-form";
import { toast } from "sonner";

import { ErrorAlert } from "@/components/alerts";
import { AppLink } from "@/components/app-link";
import { ControlTabs } from "@/components/control-tabs";
import { CheckboxField, FieldShell, FormSection, SelectField } from "@/components/form/fields";
import { applyApiErrors, FormErrorSummary } from "@/components/form/form-errors";
import { PageHeader } from "@/components/page-header";
import { RequireAccess } from "@/components/require-access";
import { Button } from "@/components/ui/button";
import { Checkbox } from "@/components/ui/checkbox";
import { Textarea } from "@/components/ui/textarea";
import { errorMessage } from "@/lib/api";
import { useSubmit } from "@/lib/use-submit";

import {
  replaceSlackExternalTeams,
  SYSTEM_PROMPT_MAX_BYTES,
  updateSystemPrompt,
  updateSystemSettings,
  useSlackExternalTeams,
  useSystemSettings,
  type SystemSettings,
  type SystemSettingsInput,
} from "../api";

const REPO_CACHE_OPTIONS = [
  { value: "none", label: "None" },
  { value: "public", label: "Public" },
  { value: "all", label: "All" },
];

type Flag = Exclude<keyof SystemSettingsInput, "default_sandbox_repo_cache" | "default_role_ids">;

const FLAGS: { name: Flag; label: string; hint: string }[] = [
  {
    name: "default_sandbox_observability_enabled",
    label: "Observability",
    hint: "Allow new sandboxes to reach logs and metrics surfaces.",
  },
  {
    name: "default_sandbox_sessions_read_enabled",
    label: "Read sessions",
    hint: "Allow new sandbox API tokens to read sessions and session events.",
  },
  {
    name: "default_sandbox_workflows_read_enabled",
    label: "Read workflows",
    hint: "Allow new sandbox API tokens to list workflow schedules and inspect runs.",
  },
  {
    name: "default_sandbox_workflows_write_enabled",
    label: "Write workflows",
    hint: "Allow new sandbox API tokens to create and cancel workflow runs.",
  },
];

const FIELDS = ["default_sandbox_repo_cache", ...FLAGS.map((flag) => flag.name), "default_role_ids"] as const;

function inputOf(settings: SystemSettings): SystemSettingsInput {
  return {
    default_sandbox_repo_cache: settings.default_sandbox_repo_cache,
    default_sandbox_observability_enabled: settings.default_sandbox_observability_enabled,
    default_sandbox_sessions_read_enabled: settings.default_sandbox_sessions_read_enabled,
    default_sandbox_workflows_read_enabled: settings.default_sandbox_workflows_read_enabled,
    default_sandbox_workflows_write_enabled: settings.default_sandbox_workflows_write_enabled,
    default_role_ids: settings.default_role_ids,
  };
}

export default function SystemSettingsPageRoute() {
  return (
    <RequireAccess allowed={(me) => me.nav.settings}>
      <SystemSettingsPage />
    </RequireAccess>
  );
}

function SystemSettingsPage() {
  return (
    <>
      <ControlTabs />
      <PageHeader title="Settings" subtitle="Deployment-wide defaults and agent configuration." />
      <DefaultsForm />
      <SystemPromptSection />
      <SlackConnectSection />
    </>
  );
}

function DefaultsForm() {
  const { data: settings } = useSystemSettings();
  const queryClient = useQueryClient();
  const update = useSubmit((values: SystemSettingsInput) => updateSystemSettings(queryClient, values));
  const form = useForm<SystemSettingsInput>({ defaultValues: inputOf(settings) });
  const { reset } = form;
  // Reset only when the stored defaults change: saving the system prompt
  // refreshes the same settings and must not discard unsaved edits here.
  const stored = JSON.stringify(inputOf(settings));
  useEffect(() => reset(JSON.parse(stored) as SystemSettingsInput), [stored, reset]);

  const onSubmit = form.handleSubmit(async (values) => {
    try {
      await update.run(values);
      toast.success("System settings updated.");
    } catch (error) {
      applyApiErrors(form.setError, error, FIELDS);
    }
  });

  return (
    <>
      <FormErrorSummary error={update.error} subject="Settings" />
      <form onSubmit={onSubmit} className="max-w-4xl space-y-6" noValidate>
        <FormSection title="Default Sandbox Capabilities">
          <div className="grid gap-5 md:grid-cols-3">
            <SelectField
              control={form.control}
              name="default_sandbox_repo_cache"
              label="Repo cache"
              hint="Initial repo-cache access for new principals."
              options={REPO_CACHE_OPTIONS}
            />
            {FLAGS.map((flag) => (
              <CheckboxField
                key={flag.name}
                className="rounded-lg border bg-muted/30 p-4"
                control={form.control}
                name={flag.name}
                label={flag.label}
                hint={flag.hint}
              />
            ))}
          </div>
        </FormSection>

        <FormSection title="Default Roles">
          <p className="mb-4 text-sm text-muted-foreground">
            Every principal inherits the selected roles dynamically while they remain checked. Unselecting a role
            stops it from applying to principals that do not hold it explicitly.
          </p>
          {settings.roles.some((role) => !role.team_id) ? (
            <Controller
              control={form.control}
              name="default_role_ids"
              render={({ field }) => (
                <fieldset className="grid max-w-md gap-3 rounded-lg border bg-muted/30 p-4">
                  <legend className="sr-only">Default roles</legend>
                  {settings.roles.filter((role) => !role.team_id).map((role) => {
                    const id = `default-role-${role.id}`;
                    const checked = field.value.includes(role.id);
                    return (
                      <div key={role.id} className="flex items-start gap-3">
                        <Checkbox
                          id={id}
                          className="mt-1"
                          checked={checked}
                          onCheckedChange={(next) =>
                            field.onChange(
                              next === true
                                ? settings.roles.filter((r) => r.id === role.id || field.value.includes(r.id)).map((r) => r.id)
                                : field.value.filter((value) => value !== role.id),
                            )
                          }
                        />
                        <label htmlFor={id} className="cursor-pointer">
                          <span className="block text-sm font-medium text-foreground">
                            {role.name || role.foreign_id || role.id}
                          </span>
                          <span className="block font-mono text-xs text-muted-foreground">{role.foreign_id || role.id}</span>
                        </label>
                      </div>
                    );
                  })}
                </fieldset>
              )}
            />
          ) : (
            <p className="text-sm text-muted-foreground">
              {settings.roles.length === 0
                ? "Create a role before configuring default role assignments."
                : "No unassigned roles available. Default roles cannot belong to a team."}
            </p>
          )}
          {form.formState.errors.default_role_ids?.message && (
            <p className="mt-1 text-xs text-destructive">{form.formState.errors.default_role_ids.message}</p>
          )}
        </FormSection>

        <div className="flex items-center gap-3">
          <Button type="submit" disabled={form.formState.isSubmitting}>
            Save settings
          </Button>
          <Button asChild variant="secondary">
            <AppLink to="/console/principals">Cancel</AppLink>
          </Button>
        </div>
      </form>
    </>
  );
}

const encoder = new TextEncoder();

function SystemPromptSection() {
  const { data: settings } = useSystemSettings();
  const queryClient = useQueryClient();
  const save = useSubmit((prompt: string) => updateSystemPrompt(queryClient, prompt));
  const [text, setText] = useState<string | null>(null);
  const value = text ?? settings.system_prompt ?? "";
  const bytes = encoder.encode(value.trim()).length;
  const tooLong = bytes > SYSTEM_PROMPT_MAX_BYTES;

  const onSubmit = async (event: FormEvent) => {
    event.preventDefault();
    try {
      const body = await save.run(value);
      setText(body.data.system_prompt ?? "");
      toast.success(body.data.system_prompt ? "System prompt updated." : "System prompt cleared.");
    } catch {
      // Shown inline below.
    }
  };

  return (
    <section id="system-prompt" aria-labelledby="system-prompt-heading" className="mt-6 max-w-4xl rounded-xl border bg-card p-5 shadow-xs">
      <h2 id="system-prompt-heading" className="mb-3 text-sm font-medium">
        System Prompt
      </h2>
      {save.error ? <ErrorAlert className="mb-4">{errorMessage(save.error)}</ErrorAlert> : null}
      <form onSubmit={onSubmit} className="space-y-4">
        <FieldShell
          id="system_prompt"
          label="Custom instructions"
          hint={
            <>
              Added to nanocode threads after Centaur&apos;s built-in prompt. A thread keeps the prompt it started with, so
              an edit applies to new threads. Leave it empty to add nothing. {bytes.toLocaleString()} /{" "}
              {SYSTEM_PROMPT_MAX_BYTES.toLocaleString()} bytes.
            </>
          }
          error={tooLong ? "The system prompt is too long." : undefined}
        >
          <Textarea
            id="system_prompt"
            rows={12}
            placeholder="Instructions every agent turn should follow."
            className="font-mono"
            value={value}
            aria-invalid={tooLong || undefined}
            onChange={(event) => setText(event.target.value)}
          />
        </FieldShell>
        <Button type="submit" disabled={save.pending || tooLong}>
          Save system prompt
        </Button>
      </form>
    </section>
  );
}

function SlackConnectSection() {
  const teams = useSlackExternalTeams();
  const queryClient = useQueryClient();
  const replace = useSubmit((text: string) => replaceSlackExternalTeams(queryClient, text));
  const [text, setText] = useState<string | null>(null);
  const value = text ?? teams.data?.join("\n") ?? "";

  const onSubmit = async (event: FormEvent) => {
    event.preventDefault();
    try {
      const body = await replace.run(value);
      setText(body.data.slack_external_team_ids.join("\n"));
      toast.success("Slack Connect workspaces updated.");
    } catch {
      // Shown inline below (validation message from the API, or unavailable).
    }
  };

  return (
    <section id="slack-connect" aria-labelledby="slack-connect-heading" className="mt-6 rounded-xl border bg-card p-5 shadow-xs">
      <h2 id="slack-connect-heading" className="mb-3 text-sm font-medium">
        Slack Connect
      </h2>
      {replace.error ? <ErrorAlert className="mb-4">{errorMessage(replace.error)}</ErrorAlert> : null}
      {teams.isLoading ? (
        <p className="text-sm text-muted-foreground">Loading…</p>
      ) : teams.isError ? (
        <ErrorAlert className="mb-0">
          The allowed external workspaces could not be loaded from the Centaur API. Reload the page to try again.
        </ErrorAlert>
      ) : (
        <form onSubmit={onSubmit} className="space-y-4">
          <FieldShell
            id="slack_external_team_ids"
            label="Allowed external workspaces"
            hint="Slack team ids, one per line or comma-separated. Centaur ignores messages and actions from any other external workspace."
            className="max-w-xl"
          >
            <Textarea
              id="slack_external_team_ids"
              rows={4}
              placeholder="T01234567"
              spellCheck={false}
              className="font-mono"
              value={value}
              onChange={(event) => setText(event.target.value)}
            />
          </FieldShell>
          <Button type="submit" disabled={replace.pending}>
            Save Slack Connect workspaces
          </Button>
        </form>
      )}
    </section>
  );
}
