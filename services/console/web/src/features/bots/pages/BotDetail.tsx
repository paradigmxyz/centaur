import { Suspense, useState } from "react";
import { useQueryClient } from "@tanstack/react-query";
import { Link, useNavigate, useParams } from "react-router";
import { toast } from "sonner";

import { ErrorAlert } from "@/components/alerts";
import { BackLink } from "@/components/back-link";
import { ConfirmDialog } from "@/components/confirm-dialog";
import { PageHeader } from "@/components/page-header";
import { RequireAccess } from "@/components/require-access";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Card } from "@/components/ui/card";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from "@/components/ui/select";
import { Textarea } from "@/components/ui/textarea";
import { useRoleList } from "@/features/roles/api";
import { errorMessage } from "@/lib/api";

import {
  BOT_MODELS,
  BOT_THINKING_LEVELS,
  deleteBot,
  updateBot,
  useBot,
  type BotThinkingLevel,
} from "../api";

const DEFAULT_OPTION = "__default__";

export default function BotDetailPage() {
  const { id = "" } = useParams();
  return (
    <RequireAccess allowed={(me) => me.acting_admin}>
      <Suspense fallback={<div className="text-sm text-muted-foreground">Loading bot...</div>}>
        <BotDetail key={id} />
      </Suspense>
    </RequireAccess>
  );
}

function BotDetail() {
  const { id = "" } = useParams();
  const qc = useQueryClient();
  const navigate = useNavigate();
  const { data: bot } = useBot(id);
  const rolesQuery = useRoleList(1);
  const roles = rolesQuery.data?.data ?? [];

  const [name, setName] = useState(bot.name);
  const [description, setDescription] = useState(bot.description ?? "");
  const [systemPrompt, setSystemPrompt] = useState(bot.system_prompt ?? "");
  const [model, setModel] = useState<string>(bot.model ?? DEFAULT_OPTION);
  const [thinkingLevel, setThinkingLevel] = useState<string>(
    bot.thinking_level ?? DEFAULT_OPTION,
  );
  const hasCustomModel =
    bot.model !== null && !BOT_MODELS.some((option) => option.value === bot.model);
  const [accessMode, setAccessMode] = useState<"everyone" | "roles">(bot.access_mode);
  const [selectedRoleIds, setSelectedRoleIds] = useState<string[]>(
    bot.allowed_roles.map((r) => r.id),
  );
  const [enabled, setEnabled] = useState(bot.enabled);
  const [slackAppId, setSlackAppId] = useState(bot.slack_app_id);
  const [slackBotUserId, setSlackBotUserId] = useState(bot.slack_bot_user_id);
  const [slackBotToken, setSlackBotToken] = useState("");
  const [slackSigningSecret, setSlackSigningSecret] = useState("");
  const [saving, setSaving] = useState(false);
  const [savingSlack, setSavingSlack] = useState(false);
  const [error, setError] = useState<string | null>(null);

  function toggleRole(roleId: string) {
    setSelectedRoleIds((prev) =>
      prev.includes(roleId) ? prev.filter((item) => item !== roleId) : [...prev, roleId],
    );
  }

  async function onSaveSettings(event: React.FormEvent) {
    event.preventDefault();
    setSaving(true);
    setError(null);
    try {
      await updateBot(qc, bot.id, {
        name,
        description: description.trim() || null,
        system_prompt: systemPrompt.trim() || null,
        model: model === DEFAULT_OPTION ? null : model,
        thinking_level:
          thinkingLevel === DEFAULT_OPTION ? null : (thinkingLevel as BotThinkingLevel),
        access_mode: accessMode,
        allowed_role_ids: accessMode === "roles" ? selectedRoleIds : [],
        enabled,
      });
      toast.success("Bot settings saved.");
    } catch (err) {
      setError(errorMessage(err));
    } finally {
      setSaving(false);
    }
  }

  async function onSaveSlack(event: React.FormEvent) {
    event.preventDefault();
    setSavingSlack(true);
    setError(null);
    const token = slackBotToken.trim();
    const secret = slackSigningSecret.trim();
    try {
      await updateBot(qc, bot.id, {
        slack_app_id: slackAppId.trim(),
        slack_bot_user_id: slackBotUserId.trim(),
        ...(token ? { slack_bot_token: token } : {}),
        ...(secret ? { slack_signing_secret: secret } : {}),
      });
      toast.success("Slack settings updated. slackbotv2 will pick up changes automatically.");
    } catch (err) {
      setError(errorMessage(err));
    } finally {
      setSlackBotToken("");
      setSlackSigningSecret("");
      setSavingSlack(false);
    }
  }

  async function onDelete() {
    try {
      await deleteBot(qc, bot.id);
      toast.success(`Bot "${bot.name}" deleted.`);
      navigate("/console/bots");
    } catch (err) {
      setError(errorMessage(err));
    }
  }

  return (
    <div className="mx-auto max-w-3xl space-y-6">
      <BackLink to="/console/bots">Bots</BackLink>
      <PageHeader
        title={bot.name}
        subtitle={`@${bot.slug} · Principal ${bot.principal_foreign_id}`}
        actions={
          <div className="flex items-center gap-2">
            <Badge variant={bot.enabled ? "outline" : "secondary"}>
              {bot.enabled ? "Enabled" : "Disabled"}
            </Badge>
            <Button variant="outline" asChild>
              <Link to={`/console/principals/${bot.principal_id}`}>Manage permissions →</Link>
            </Button>
            <ConfirmDialog
              trigger={<Button variant="destructive">Delete</Button>}
              title={`Delete ${bot.name}?`}
              description={`This removes the bot and its dedicated principal (${bot.principal_foreign_id}).`}
              confirmLabel="Delete bot"
              destructive
              onConfirm={onDelete}
            />
          </div>
        }
      />

      {error && <ErrorAlert>{error}</ErrorAlert>}

      <Card className="p-6 space-y-4">
        <div>
          <h2 className="text-base font-semibold">Slack App</h2>
          <p className="text-sm text-muted-foreground">
            Webhook path: <code className="font-mono">/api/webhooks/slack/bots/{bot.slug}</code>
          </p>
        </div>
        <form onSubmit={onSaveSlack} className="space-y-4">
          <div className="grid gap-4 sm:grid-cols-2">
            <div className="space-y-1.5">
              <Label htmlFor="slack-app-id">Slack App ID</Label>
              <Input
                id="slack-app-id"
                required
                className="font-mono"
                value={slackAppId}
                onChange={(e) => setSlackAppId(e.target.value)}
              />
            </div>
            <div className="space-y-1.5">
              <Label htmlFor="slack-bot-user-id">Slack Bot User ID</Label>
              <Input
                id="slack-bot-user-id"
                required
                className="font-mono"
                value={slackBotUserId}
                onChange={(e) => setSlackBotUserId(e.target.value)}
              />
            </div>
            <div className="space-y-1.5">
              <Label htmlFor="slack-bot-token">Bot User OAuth Token</Label>
              <Input
                id="slack-bot-token"
                type="password"
                placeholder="•••••••• (saved, paste to rotate)"
                value={slackBotToken}
                onChange={(e) => setSlackBotToken(e.target.value)}
              />
            </div>
            <div className="space-y-1.5">
              <Label htmlFor="slack-signing-secret">Signing Secret</Label>
              <Input
                id="slack-signing-secret"
                type="password"
                placeholder="•••••••• (saved, paste to rotate)"
                value={slackSigningSecret}
                onChange={(e) => setSlackSigningSecret(e.target.value)}
              />
            </div>
          </div>
          <div className="flex items-center justify-between gap-2">
            <a
              href={`https://api.slack.com/apps/${encodeURIComponent(bot.slack_app_id)}`}
              target="_blank"
              rel="noreferrer"
              className="text-xs text-primary hover:underline"
            >
              Open in Slack App Dashboard ↗
            </a>
            <Button type="submit" disabled={savingSlack}>
              {savingSlack ? "Saving..." : "Save Slack settings"}
            </Button>
          </div>
        </form>
      </Card>

      <form onSubmit={onSaveSettings} className="space-y-6">
        <Card className="p-6 space-y-4">
          <div>
            <h2 className="text-base font-semibold">Prompt &amp; Access</h2>
            <p className="text-sm text-muted-foreground">
              Edit the bot&apos;s prompt, invocation policy, and active status. Changes apply to new threads immediately.
            </p>
          </div>
          <div className="space-y-4">
            <div className="grid gap-4 sm:grid-cols-2">
              <div className="space-y-1.5">
                <Label htmlFor="edit-bot-name">Name</Label>
                <Input
                  id="edit-bot-name"
                  required
                  value={name}
                  onChange={(e) => setName(e.target.value)}
                />
              </div>
              <div className="space-y-1.5">
                <Label htmlFor="edit-bot-description">Description</Label>
                <Input
                  id="edit-bot-description"
                  value={description}
                  onChange={(e) => setDescription(e.target.value)}
                />
              </div>
            </div>

            <div className="space-y-1.5">
              <Label htmlFor="edit-bot-prompt">System prompt</Label>
              <Textarea
                id="edit-bot-prompt"
                rows={8}
                value={systemPrompt}
                onChange={(e) => setSystemPrompt(e.target.value)}
              />
            </div>

            <div className="grid gap-4 sm:grid-cols-2">
              <div className="space-y-1.5">
                <Label htmlFor="edit-bot-model">Pinned model</Label>
                <Select value={model} onValueChange={setModel}>
                  <SelectTrigger id="edit-bot-model" className="w-full">
                    <SelectValue placeholder="Default (brain default)" />
                  </SelectTrigger>
                  <SelectContent>
                    <SelectItem value={DEFAULT_OPTION}>Default (brain default)</SelectItem>
                    {hasCustomModel && bot.model && (
                      <SelectItem value={bot.model}>
                        <span className="font-mono">{bot.model}</span>
                      </SelectItem>
                    )}
                    {BOT_MODELS.map((option) => (
                      <SelectItem key={option.value} value={option.value}>
                        <span>{option.label}</span>
                        <span className="font-mono text-xs text-muted-foreground">
                          {option.value}
                        </span>
                      </SelectItem>
                    ))}
                  </SelectContent>
                </Select>
                <p className="text-xs text-muted-foreground">
                  Overrides caller model flags for new threads.
                </p>
              </div>
              <div className="space-y-1.5">
                <Label htmlFor="edit-bot-thinking">Pinned thinking level</Label>
                <Select value={thinkingLevel} onValueChange={setThinkingLevel}>
                  <SelectTrigger id="edit-bot-thinking" className="w-full">
                    <SelectValue placeholder="Default (brain default)" />
                  </SelectTrigger>
                  <SelectContent>
                    <SelectItem value={DEFAULT_OPTION}>Default (brain default)</SelectItem>
                    {BOT_THINKING_LEVELS.map((level) => (
                      <SelectItem key={level.value} value={level.value}>
                        {level.label}
                      </SelectItem>
                    ))}
                  </SelectContent>
                </Select>
                <p className="text-xs text-muted-foreground">
                  Overrides caller thinking level for new threads.
                </p>
              </div>
            </div>

            <div className="space-y-2">
              <Label>Invokable by</Label>
              <div className="flex gap-4">
                <label className="flex items-center gap-2 text-sm">
                  <input
                    type="radio"
                    name="edit-access-mode"
                    checked={accessMode === "everyone"}
                    onChange={() => setAccessMode("everyone")}
                  />
                  Everyone in Slack
                </label>
                <label className="flex items-center gap-2 text-sm">
                  <input
                    type="radio"
                    name="edit-access-mode"
                    checked={accessMode === "roles"}
                    onChange={() => setAccessMode("roles")}
                  />
                  Principals with specific roles
                </label>
              </div>
              {accessMode === "roles" && (
                <div className="space-y-2 rounded-md border p-3">
                  {roles.length === 0 ? (
                    <p className="text-xs text-muted-foreground">No roles configured.</p>
                  ) : (
                    roles.map((role) => (
                      <label key={role.id} className="flex items-center gap-2 text-sm">
                        <input
                          type="checkbox"
                          checked={selectedRoleIds.includes(role.id)}
                          onChange={() => toggleRole(role.id)}
                        />
                        <span>{role.name || role.foreign_id || role.id}</span>
                      </label>
                    ))
                  )}
                </div>
              )}
            </div>

            <label className="flex items-center gap-2 text-sm">
              <input
                type="checkbox"
                checked={enabled}
                onChange={(e) => setEnabled(e.target.checked)}
              />
              Bot enabled
            </label>

            <div className="flex justify-end">
              <Button type="submit" disabled={saving}>
                {saving ? "Saving..." : "Save changes"}
              </Button>
            </div>
          </div>
        </Card>
      </form>
    </div>
  );
}
