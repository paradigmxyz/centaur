import { useQueryClient } from "@tanstack/react-query";
import { useEffect, useState, type FormEvent } from "react";
import { Controller, useForm } from "react-hook-form";
import { toast } from "sonner";

import { ErrorAlert } from "@/components/alerts";
import { AppLink } from "@/components/app-link";
import { StatusBadge } from "@/components/badges";
import { ControlTabs } from "@/components/control-tabs";
import { CheckboxField, FieldShell, FormSection, SelectField } from "@/components/form/fields";
import { applyApiErrors, FormErrorSummary } from "@/components/form/form-errors";
import { PageHeader } from "@/components/page-header";
import { RequireAccess } from "@/components/require-access";
import { Button } from "@/components/ui/button";
import { Checkbox } from "@/components/ui/checkbox";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { Textarea } from "@/components/ui/textarea";
import { BOT_MODELS, BOT_THINKING_LEVELS } from "@/features/bots/api";
import { errorMessage } from "@/lib/api";
import { useSubmit } from "@/lib/use-submit";

import {
  replaceSlackExternalTeams,
  SYSTEM_PROMPT_MAX_BYTES,
  triggerEncryptionMigration,
  updateModelRouting,
  updateSystemPrompt,
  updateSystemSettings,
  useEncryptionMigration,
  useSlackExternalTeams,
  useSystemSettings,
  type ModelRoute,
  type ModelRoutingConfig,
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
      <ModelRoutingSection />
      <SlackConnectSection />
      <EncryptionMigrationSection />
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
            New principals with no preassigned roles receive the selected roles. Existing principals are unchanged.
          </p>
          {settings.roles.length > 0 ? (
            <Controller
              control={form.control}
              name="default_role_ids"
              render={({ field }) => (
                <fieldset className="grid max-w-md gap-3 rounded-lg border bg-muted/30 p-4">
                  <legend className="sr-only">Default roles</legend>
                  {settings.roles.map((role) => {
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
            <p className="text-sm text-muted-foreground">Create a role before configuring default role assignments.</p>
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

const DEFAULT_THINKING_OPTION = "__default__";

function emptyRoute(): ModelRoute {
  return {
    name: "",
    description: "",
    model: BOT_MODELS[0].value,
    thinking_level: null,
  };
}

function initialModelRouting(stored: ModelRoutingConfig | null): ModelRoutingConfig {
  if (!stored) {
    return { enabled: false, routes: [] };
  }
  return {
    enabled: stored.enabled,
    classifier_model: stored.classifier_model ?? null,
    routes: stored.routes.map((route) => ({
      name: route.name,
      description: route.description,
      model: route.model,
      thinking_level: route.thinking_level ?? null,
    })),
  };
}

function ModelRoutingSection() {
  const { data: settings } = useSystemSettings();
  const queryClient = useQueryClient();
  const save = useSubmit((config: ModelRoutingConfig) => updateModelRouting(queryClient, config));
  const [draft, setDraft] = useState<ModelRoutingConfig | null>(null);
  const config = draft ?? initialModelRouting(settings.model_routing);

  const updateConfig = (updater: (current: ModelRoutingConfig) => ModelRoutingConfig) => {
    setDraft((prev) => updater(prev ?? initialModelRouting(settings.model_routing)));
  };

  const updateRoute = (index: number, patch: Partial<ModelRoute>) => {
    updateConfig((current) => ({
      ...current,
      routes: current.routes.map((route, i) => (i === index ? { ...route, ...patch } : route)),
    }));
  };

  const addRoute = () => {
    updateConfig((current) => ({
      ...current,
      routes: [...current.routes, emptyRoute()],
    }));
  };

  const removeRoute = (index: number) => {
    updateConfig((current) => ({
      ...current,
      routes: current.routes.filter((_, i) => i !== index),
    }));
  };

  const onSubmit = async (event: FormEvent) => {
    event.preventDefault();
    try {
      const body = await save.run(config);
      setDraft(initialModelRouting(body.data.model_routing));
      toast.success("Model routing updated.");
    } catch {
      // Shown inline below.
    }
  };

  return (
    <section
      id="model-routing"
      aria-labelledby="model-routing-heading"
      className="mt-6 max-w-4xl rounded-xl border bg-card p-5 shadow-xs"
    >
      <h2 id="model-routing-heading" className="mb-1 text-sm font-medium">
        Model Routing
      </h2>
      <p className="mb-4 text-sm text-muted-foreground">
        Automatically pick a nanocode model and thinking level for new threads based on the first message. Skipped when
        a bot pins a model or the user specifies one explicitly.
      </p>
      {save.error ? <ErrorAlert className="mb-4">{errorMessage(save.error)}</ErrorAlert> : null}
      <form onSubmit={onSubmit} className="space-y-4">
        <div className="flex items-start gap-3">
          <Checkbox
            id="model_routing_enabled"
            className="mt-0.5"
            checked={config.enabled}
            onCheckedChange={(checked) =>
              updateConfig((current) => ({
                ...current,
                enabled: checked === true,
                routes: checked === true && current.routes.length === 0 ? [emptyRoute()] : current.routes,
              }))
            }
          />
          <label htmlFor="model_routing_enabled" className="cursor-pointer text-sm font-medium text-foreground">
            Enable model routing
          </label>
        </div>

        <div className="space-y-3">
          <div className="flex items-center justify-between">
            <span className="text-sm font-medium text-foreground">Routes</span>
            <Button type="button" variant="secondary" size="sm" onClick={addRoute}>
              Add route
            </Button>
          </div>

          {config.routes.length === 0 ? (
            <p className="text-sm text-muted-foreground">
              No routes configured. Add a route to classify new nanocode threads.
            </p>
          ) : (
            <div className="space-y-3">
              {config.routes.map((route, index) => {
                const hasCustomModel =
                  route.model.trim() !== "" && !BOT_MODELS.some((option) => option.value === route.model);
                return (
                  <div key={index} className="space-y-3 rounded-lg border bg-muted/30 p-4">
                    <div className="grid gap-3 sm:grid-cols-[1fr_1fr_1fr_auto] sm:items-start">
                      <div className="space-y-1.5">
                        <Label htmlFor={`route-${index}-name`}>Name</Label>
                        <Input
                          id={`route-${index}-name`}
                          placeholder="fast"
                          value={route.name}
                          onChange={(event) => updateRoute(index, { name: event.target.value })}
                        />
                      </div>
                      <div className="space-y-1.5">
                        <Label htmlFor={`route-${index}-model`}>Model</Label>
                        <Select
                          value={route.model}
                          onValueChange={(value) => updateRoute(index, { model: value })}
                        >
                          <SelectTrigger id={`route-${index}-model`} className="w-full">
                            <SelectValue placeholder="Select model" />
                          </SelectTrigger>
                          <SelectContent>
                            {hasCustomModel && (
                              <SelectItem value={route.model}>
                                <span className="font-mono">{route.model}</span>
                              </SelectItem>
                            )}
                            {BOT_MODELS.map((option) => (
                              <SelectItem key={option.value} value={option.value}>
                                <span>{option.label}</span>
                                <span className="font-mono text-xs text-muted-foreground">{option.value}</span>
                              </SelectItem>
                            ))}
                          </SelectContent>
                        </Select>
                      </div>
                      <div className="space-y-1.5">
                        <Label htmlFor={`route-${index}-thinking`}>Thinking</Label>
                        <Select
                          value={route.thinking_level ?? DEFAULT_THINKING_OPTION}
                          onValueChange={(value) =>
                            updateRoute(index, {
                              thinking_level: value === DEFAULT_THINKING_OPTION ? null : value,
                            })
                          }
                        >
                          <SelectTrigger id={`route-${index}-thinking`} className="w-full">
                            <SelectValue placeholder="Default (brain default)" />
                          </SelectTrigger>
                          <SelectContent>
                            <SelectItem value={DEFAULT_THINKING_OPTION}>Default (brain default)</SelectItem>
                            {BOT_THINKING_LEVELS.map((level) => (
                              <SelectItem key={level.value} value={level.value}>
                                {level.label}
                              </SelectItem>
                            ))}
                          </SelectContent>
                        </Select>
                      </div>
                      <Button
                        type="button"
                        variant="ghost"
                        size="sm"
                        className="sm:mt-6"
                        onClick={() => removeRoute(index)}
                        disabled={config.enabled && config.routes.length <= 1}
                      >
                        Remove
                      </Button>
                    </div>
                    <div className="space-y-1.5">
                      <Label htmlFor={`route-${index}-description`}>When to use</Label>
                      <Textarea
                        id={`route-${index}-description`}
                        rows={2}
                        placeholder="Simple lookups, greetings, quick factual questions, or short summaries."
                        value={route.description}
                        onChange={(event) => updateRoute(index, { description: event.target.value })}
                      />
                    </div>
                  </div>
                );
              })}
            </div>
          )}
        </div>

        <Button type="submit" disabled={save.pending}>
          Save model routing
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

function EncryptionMigrationSection() {
  const migration = useEncryptionMigration();
  const queryClient = useQueryClient();
  const trigger = useSubmit(() => triggerEncryptionMigration(queryClient));

  const onRun = async () => {
    try {
      await trigger.run();
      toast.success("Secret encryption migration started.");
    } catch {
      // Shown inline below.
    }
  };

  const data = migration.data;
  if (!data?.write_v2_enabled) {
    return null;
  }

  const canRun = data.has_legacy_key && !data.running && data.legacy_count > 0 && !trigger.pending;

  return (
    <section
      id="encryption-migration"
      aria-labelledby="encryption-migration-heading"
      className="mt-6 max-w-4xl rounded-xl border bg-card p-5 shadow-xs"
    >
      <div className="mb-1 flex flex-wrap items-center justify-between gap-2">
        <h2 id="encryption-migration-heading" className="text-sm font-medium">
          Secret Encryption
        </h2>
        <StatusBadge tone="success">Writing KMS v2</StatusBadge>
      </div>
      <p className="mb-4 text-sm text-muted-foreground">
        Rewrite legacy Active Record encrypted secret fields to KMS v2 in the background. Safe to re-run.
      </p>

      {trigger.error ? <ErrorAlert className="mb-4">{errorMessage(trigger.error)}</ErrorAlert> : null}

      <div className="space-y-4">
        <div className="flex flex-wrap gap-6 font-mono text-sm">
          <div>
            <span className="text-muted-foreground">Legacy AR: </span>
            <span className="font-medium">{data.legacy_count}</span>
          </div>
          <div>
            <span className="text-muted-foreground">KMS v2: </span>
            <span className="font-medium">{data.v2_count}</span>
          </div>
        </div>

        <div className="flex flex-wrap items-center gap-3">
          <Button type="button" onClick={onRun} disabled={!canRun}>
            {data.running || trigger.pending ? "Migrating…" : "Rewrite legacy secrets to KMS v2"}
          </Button>
          {!data.has_legacy_key ? (
            <span className="text-xs text-muted-foreground">
              Legacy Active Record keys are not configured on this server.
            </span>
          ) : data.legacy_count === 0 && !data.running ? (
            <span className="text-xs text-muted-foreground">No legacy fields remain.</span>
          ) : null}
        </div>
      </div>
    </section>
  );
}
