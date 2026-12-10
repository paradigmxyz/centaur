import { useMemo, useState } from "react";
import { useQueryClient } from "@tanstack/react-query";
import { Link } from "react-router";

import { useSession } from "@/app/session";
import { ErrorAlert } from "@/components/alerts";
import { ConfirmDialog } from "@/components/confirm-dialog";
import { LocalTime } from "@/components/local-time";
import { adminSlackChannelLoader, SlackChannelPicker } from "@/components/slack-channel-picker";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Card } from "@/components/ui/card";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { Sheet, SheetContent, SheetDescription, SheetHeader, SheetTitle } from "@/components/ui/sheet";
import { Textarea } from "@/components/ui/textarea";
import { useSkillList, type SkillSummary } from "@/features/skills/api";
import { useTeams } from "@/features/teams/api";
import { errorMessage } from "@/lib/api";

import {
  ROLE_HARNESSES,
  ROLE_REASONING_LEVELS,
  addRoleBinding,
  linkRoleSkill,
  removeRoleBinding,
  removeRoleSkill,
  updateRole,
  useRoleHistory,
  type RoleBinding,
  type RoleDetail,
  type RoleRevision,
} from "../api";

const DEFAULT_OPTION = "__default__";

export type RunAction = (action: () => Promise<unknown>, done?: string) => Promise<boolean>;

export function RoleSettingsSection({ role, run, admin }: { role: RoleDetail; run: RunAction; admin: boolean }) {
  if (!admin) {
    const items = [
      ["Description", role.description || "—"],
      ["Harness", role.harness || "Default"],
      ["Model", role.model || "Default"],
      ["Reasoning effort", role.reasoning_effort || "Default"],
      ["Repositories", role.repos.join("\n") || "—"],
    ];
    return (
      <Card className="space-y-4 p-6">
        <h2 className="text-base font-semibold">Settings</h2>
        <dl className="grid gap-4 sm:grid-cols-2">
          {items.map(([label, value]) => (
            <div key={label} className="space-y-1">
              <dt className="text-sm font-medium">{label}</dt>
              <dd className="break-words whitespace-pre-wrap text-sm text-muted-foreground">{value}</dd>
            </div>
          ))}
        </dl>
      </Card>
    );
  }
  return (
    <EditableSettings
      key={JSON.stringify([
        role.id,
        role.team?.id ?? null,
        role.description,
        role.harness,
        role.model,
        role.reasoning_effort,
        role.repos,
      ])}
      role={role}
      run={run}
    />
  );
}

function EditableSettings({ role, run }: { role: RoleDetail; run: RunAction }) {
  const qc = useQueryClient();
  const teams = useTeams();
  const [team, setTeam] = useState(role.team?.id ?? DEFAULT_OPTION);
  const [description, setDescription] = useState(role.description ?? "");
  const [harness, setHarness] = useState<string | null>(role.harness);
  const [model, setModel] = useState(role.model ?? "");
  const [reasoning, setReasoning] = useState<string | null>(role.reasoning_effort);
  const [repos, setRepos] = useState(role.repos.join("\n"));
  const [saving, setSaving] = useState(false);

  async function onSave(event: React.FormEvent) {
    event.preventDefault();
    setSaving(true);
    const initialTeam = role.team?.id ?? DEFAULT_OPTION;
    const teamChanged = team !== initialTeam;
    await run(
      () =>
        updateRole(qc, role.id, {
          ...(teamChanged ? { team_id: team === DEFAULT_OPTION ? null : team } : {}),
          description: description.trim() || null,
          harness,
          model: model.trim() || null,
          reasoning_effort: reasoning,
          repos: repos
            .split(/[\s,]+/)
            .map((repo) => repo.trim())
            .filter(Boolean),
        }),
      "Role saved.",
    );
    setSaving(false);
  }

  return (
    <Card className="p-6">
      <form onSubmit={onSave} className="space-y-4">
        <h2 className="text-base font-semibold">Settings</h2>
        {teams.isError && <ErrorAlert>{errorMessage(teams.error)}</ErrorAlert>}
        <div className="grid gap-4 sm:grid-cols-2">
          <div className="space-y-1.5">
            <Label htmlFor="role-description">Description</Label>
            <Input id="role-description" value={description} onChange={(e) => setDescription(e.target.value)} />
          </div>
          <div className="space-y-1.5">
            <Label htmlFor="role-team">Team</Label>
            <Select
              value={team}
              onValueChange={setTeam}
              disabled={role.assign_by_default || teams.isPending || teams.isError}
            >
              <SelectTrigger id="role-team" className="w-full">
                <SelectValue />
              </SelectTrigger>
              <SelectContent>
                <SelectItem value={DEFAULT_OPTION}>None (Admin-only)</SelectItem>
                {(teams.data ?? []).map((option) => (
                  <SelectItem key={option.id} value={option.id}>
                    {option.name}
                  </SelectItem>
                ))}
              </SelectContent>
            </Select>
            {role.assign_by_default && (
              <p className="text-xs text-muted-foreground">Default roles cannot belong to a team.</p>
            )}
          </div>
          <div className="space-y-1.5">
            <Label htmlFor="role-harness">Harness</Label>
            <Select value={harness ?? DEFAULT_OPTION} onValueChange={(v) => setHarness(v === DEFAULT_OPTION ? null : v)}>
              <SelectTrigger id="role-harness" className="w-full">
                <SelectValue />
              </SelectTrigger>
              <SelectContent>
                <SelectItem value={DEFAULT_OPTION}>Default</SelectItem>
                {ROLE_HARNESSES.map((option) => (
                  <SelectItem key={option.value} value={option.value}>
                    {option.label}
                  </SelectItem>
                ))}
              </SelectContent>
            </Select>
            <p className="text-xs text-muted-foreground">Applies to new threads.</p>
          </div>
          <div className="space-y-1.5">
            <Label htmlFor="role-reasoning">Reasoning effort</Label>
            <Select
              value={reasoning ?? DEFAULT_OPTION}
              onValueChange={(v) => setReasoning(v === DEFAULT_OPTION ? null : v)}
            >
              <SelectTrigger id="role-reasoning" className="w-full">
                <SelectValue />
              </SelectTrigger>
              <SelectContent>
                <SelectItem value={DEFAULT_OPTION}>Default</SelectItem>
                {ROLE_REASONING_LEVELS.map((level) => (
                  <SelectItem key={level} value={level}>
                    {level}
                  </SelectItem>
                ))}
              </SelectContent>
            </Select>
          </div>
          <div className="space-y-1.5">
            <Label htmlFor="role-model">Model</Label>
            <Input
              id="role-model"
              value={model}
              onChange={(e) => setModel(e.target.value)}
              placeholder="Default"
              className="font-mono"
            />
            <p className="text-xs text-muted-foreground">Default model when a message doesn&apos;t specify one.</p>
          </div>
          <div className="space-y-1.5">
            <Label htmlFor="role-repos">Repositories</Label>
            <Textarea
              id="role-repos"
              value={repos}
              onChange={(e) => setRepos(e.target.value)}
              placeholder="owner/name, one per line"
              rows={3}
              className="font-mono"
            />
          </div>
        </div>
        <Button type="submit" disabled={saving}>
          Save settings
        </Button>
      </form>
    </Card>
  );
}

export function RoleSkillsSection({ role, run, admin }: { role: RoleDetail; run: RunAction; admin: boolean }) {
  const qc = useQueryClient();
  const session = useSession();
  const [importing, setImporting] = useState(false);
  const skillPath = (skill: RoleDetail["skills"][number]) =>
    skill.owned ? `/console/roles/${role.id}/skills/${skill.id}` : `/console/skills/${skill.id}`;

  return (
    <Card className="space-y-4 p-6">
      <div className="flex flex-col gap-3 sm:flex-row sm:items-start sm:justify-between">
        <div>
          <h2 className="text-base font-semibold">Skills</h2>
          <p className="text-sm text-muted-foreground">Skills available to the agent when it uses this role.</p>
        </div>
        {admin && (
          <div className="flex shrink-0 items-center gap-2">
            <Button type="button" variant="outline" onClick={() => setImporting(true)}>
              Import skill
            </Button>
            <Button asChild>
              <Link to={`/console/roles/${role.id}/skills/new`}>New skill</Link>
            </Button>
          </div>
        )}
      </div>
      {role.skills.length === 0 ? (
        <p className="text-sm text-muted-foreground">No skills yet.</p>
      ) : (
        <ul className="divide-y rounded-md border">
          {role.skills.map((skill) => (
            <li key={skill.id} className="flex flex-wrap items-center gap-3 px-3 py-2">
              <div className="min-w-0 flex-1">
                <div className="flex items-center gap-2 text-sm font-medium">
                  {skill.owned || session.nav.skills ? (
                    <Link to={skillPath(skill)} className="text-primary hover:underline">
                      {skill.name}
                    </Link>
                  ) : (
                    skill.name
                  )}
                  {!skill.owned && <Badge variant="outline">Imported</Badge>}
                  {skill.archived && <Badge variant="secondary">Archived</Badge>}
                </div>
                <div className="truncate text-xs text-muted-foreground">{skill.description}</div>
              </div>
              {admin &&
                (skill.owned ? (
                  <>
                    <Button asChild variant="ghost" size="sm">
                      <Link to={`${skillPath(skill)}/edit`}>Edit</Link>
                    </Button>
                    <ConfirmDialog
                      trigger={
                        <Button type="button" variant="ghost" size="sm">
                          Delete
                        </Button>
                      }
                      title={`Delete ${skill.name}?`}
                      description="This archives the skill and removes it from the role."
                      confirmLabel="Delete skill"
                      onConfirm={async () => {
                        await run(() => removeRoleSkill(qc, role.id, skill.id));
                      }}
                    />
                  </>
                ) : (
                  <Button
                    type="button"
                    variant="ghost"
                    size="sm"
                    onClick={() => run(() => removeRoleSkill(qc, role.id, skill.id))}
                  >
                    Remove
                  </Button>
                ))}
            </li>
          ))}
        </ul>
      )}
      {admin && (
        <ImportSkillSheet
          open={importing}
          onOpenChange={setImporting}
          linked={role.skills.map((skill) => skill.id)}
          onImport={(skill) => run(() => linkRoleSkill(qc, role.id, skill.id))}
        />
      )}
    </Card>
  );
}

function ImportSkillSheet({
  open,
  onOpenChange,
  linked,
  onImport,
}: {
  open: boolean;
  onOpenChange: (open: boolean) => void;
  linked: string[];
  onImport: (skill: SkillSummary) => Promise<boolean>;
}) {
  const [query, setQuery] = useState("");
  const shared = useSkillList({ tab: "directory", q: query });
  const linkedSet = new Set(linked);
  const results = (shared.data ?? []).filter((skill) => !linkedSet.has(skill.id));

  return (
    <Sheet open={open} onOpenChange={onOpenChange}>
      <SheetContent className="flex w-full flex-col gap-0 sm:max-w-md">
        <SheetHeader>
          <SheetTitle>Import skill</SheetTitle>
          <SheetDescription>
            Link a shared catalog skill to this role. It will be listed for agents running on this role&apos;s bound
            surfaces.
          </SheetDescription>
        </SheetHeader>
        <div className="flex min-h-0 flex-1 flex-col gap-3 px-4 pb-4">
          <Input
            value={query}
            onChange={(event) => setQuery(event.target.value)}
            placeholder="Search shared skills"
            aria-label="Search shared skills"
            autoFocus
          />
          {shared.isError && <ErrorAlert>{errorMessage(shared.error)}</ErrorAlert>}
          {!shared.isError && (
            <ul className="min-h-0 flex-1 divide-y overflow-y-auto rounded-md border">
              {results.map((skill) => (
                <li key={skill.id} className="flex items-center gap-3 px-3 py-2">
                  <div className="min-w-0 flex-1">
                    <div className="flex items-center gap-2 text-sm">{skill.name}</div>
                    <div className="truncate text-xs text-muted-foreground">{skill.description}</div>
                  </div>
                  <Button type="button" variant="outline" size="sm" onClick={() => onImport(skill)}>
                    Import
                  </Button>
                </li>
              ))}
              {!shared.isLoading && results.length === 0 && (
                <li className="px-3 py-2 text-sm text-muted-foreground">
                  {query.trim() ? "No matching shared skills." : "No more shared skills to import."}
                </li>
              )}
            </ul>
          )}
        </div>
      </SheetContent>
    </Sheet>
  );
}

const SLACK_CHANNEL_PATTERN = /^[CG][A-Z0-9]{8,}$/;

const BINDING_KINDS: Record<string, string> = {
  slack_channel: "Slack channel",
  discord_channel: "Discord channel",
  teams_conversation: "Teams conversation",
  linear_issue: "Linear issue",
};

function bindingLabel(binding: RoleBinding): string {
  if (binding.slack_channel_id) {
    return binding.slack_channel_name
      ? `#${binding.slack_channel_name} (${binding.slack_channel_id})`
      : binding.slack_channel_id;
  }
  return binding.name || binding.foreign_id || binding.principal_id;
}

export function RoleBindingsSection({ role, run, admin }: { role: RoleDetail; run: RunAction; admin: boolean }) {
  const qc = useQueryClient();
  const [channel, setChannel] = useState("");
  const [channelPickerKey, setChannelPickerKey] = useState(0);
  const loadOptions = useMemo(() => adminSlackChannelLoader(), []);

  return (
    <Card className="space-y-4 p-6">
      <div>
        <h2 className="text-base font-semibold">Bindings</h2>
        <p className="text-sm text-muted-foreground">Places where the agent uses this role.</p>
      </div>
      {role.bindings.length === 0 ? (
        <p className="text-sm text-muted-foreground">No bindings.</p>
      ) : (
        <ul className="divide-y rounded-md border">
          {role.bindings.map((binding) => (
            <li key={binding.principal_id} className="flex flex-wrap items-center gap-3 px-3 py-2 text-sm">
              <span className="min-w-0 flex-1 break-words">{bindingLabel(binding)}</span>
              <Badge variant="outline">{BINDING_KINDS[binding.kind] ?? binding.kind}</Badge>
              {admin && (
                <Button
                  type="button"
                  variant="ghost"
                  size="sm"
                  onClick={() => run(() => removeRoleBinding(qc, role.id, binding.principal_id))}
                >
                  Remove
                </Button>
              )}
            </li>
          ))}
        </ul>
      )}
      {admin && (
        <form
          className="flex max-w-md items-start gap-2"
          onSubmit={async (event) => {
            event.preventDefault();
            if (await run(() => addRoleBinding(qc, role.id, { slack_channel_id: channel.trim() }))) {
              setChannel("");
              setChannelPickerKey((key) => key + 1);
            }
          }}
        >
          <div className="min-w-0 flex-1">
            <SlackChannelPicker
              key={channelPickerKey}
              loadOptions={loadOptions}
              value=""
              onChange={setChannel}
              pattern={SLACK_CHANNEL_PATTERN}
              placeholder="Search Slack channels or enter an ID"
              aria-label="Slack channel"
            />
          </div>
          <Button type="submit" variant="outline" disabled={!channel.trim()}>
            Bind channel
          </Button>
        </form>
      )}
    </Card>
  );
}

const ACTION_LABELS: Record<string, string> = {
  created: "Created the role",
  updated: "Changed",
  deleted: "Deleted the role",
  skill_created: "Created skill",
  skill_updated: "Edited skill",
  skill_linked: "Imported skill",
  skill_unlinked: "Removed skill",
  skill_deleted: "Deleted skill",
  binding_added: "Added binding",
  binding_removed: "Removed binding",
  grant_added: "Granted secret",
  grant_removed: "Revoked secret",
};

function revisionSummary(entry: RoleRevision): string {
  const detail = entry.detail;
  const label = ACTION_LABELS[entry.action] ?? entry.action;
  if (entry.action === "updated" && Array.isArray(detail.changed)) {
    return `${label} ${detail.changed.join(", ").replace(/_/g, " ")}`;
  }
  const named = (detail.secret ?? detail) as { name?: string | null; foreign_id?: string | null };
  const subject = named.name || named.foreign_id;
  return subject ? `${label} ${subject}` : label;
}

export function RoleHistorySection({ id }: { id: string }) {
  const history = useRoleHistory(id);
  const entries = history.data ?? [];
  return (
    <Card className="space-y-4 p-6">
      <h2 className="text-base font-semibold">History</h2>
      {history.isError && <ErrorAlert>{errorMessage(history.error)}</ErrorAlert>}
      {!history.isError &&
        (history.isLoading ? (
          <p className="text-sm text-muted-foreground">Loading history...</p>
        ) : entries.length === 0 ? (
          <p className="text-sm text-muted-foreground">No history yet.</p>
        ) : (
          <ul className="divide-y rounded-md border">
            {entries.map((entry) => (
              <li key={entry.id} className="flex items-center gap-3 px-3 py-2 text-sm">
                <span className="min-w-0 flex-1 truncate">{revisionSummary(entry)}</span>
                <span className="text-xs text-muted-foreground">{entry.actor_email ?? "system"}</span>
                <LocalTime value={entry.created_at} className="text-xs text-muted-foreground" />
              </li>
            ))}
          </ul>
        ))}
    </Card>
  );
}
