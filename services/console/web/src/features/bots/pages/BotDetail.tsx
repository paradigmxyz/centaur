import { Suspense, useState } from "react";
import { useQueryClient } from "@tanstack/react-query";
import { Link, useNavigate, useParams } from "react-router";
import { toast } from "sonner";

import { ErrorAlert } from "@/components/alerts";
import { BackLink } from "@/components/back-link";
import { ConfirmDialog } from "@/components/confirm-dialog";
import { CopyButton } from "@/components/copy-button";
import { PageHeader } from "@/components/page-header";
import { RequireAccess } from "@/components/require-access";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Card } from "@/components/ui/card";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { Textarea } from "@/components/ui/textarea";
import { useRoleList } from "@/features/roles/api";
import { errorMessage } from "@/lib/api";

import { deleteBot, updateBot, useBot } from "../api";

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
  const { data: detail } = useBot(id);
  const { data: bot, meta: setup } = detail;
  const rolesQuery = useRoleList(1);
  const roles = rolesQuery.data?.data ?? [];

  const [name, setName] = useState(bot.name);
  const [description, setDescription] = useState(bot.description ?? "");
  const [systemPrompt, setSystemPrompt] = useState(bot.system_prompt ?? "");
  const [accessMode, setAccessMode] = useState<"everyone" | "roles">(bot.access_mode);
  const [selectedRoleIds, setSelectedRoleIds] = useState<string[]>(
    bot.allowed_roles.map((r) => r.id),
  );
  const [enabled, setEnabled] = useState(bot.enabled);
  const [slackAppId, setSlackAppId] = useState(bot.slack_app_id ?? "");
  const [slackBotUserId, setSlackBotUserId] = useState(bot.slack_bot_user_id ?? "");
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
        slack_app_id: slackAppId.trim() || null,
        slack_bot_user_id: slackBotUserId.trim() || null,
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
            <Badge variant={bot.slack_configured ? "default" : "secondary"}>
              {bot.slack_configured ? "Slack connected" : "Slack not configured"}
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
          <h2 className="text-base font-semibold">Slack App Setup</h2>
          <p className="text-sm text-muted-foreground">
            Create a Slack app from the pre-filled manifest, install it to your workspace, then paste its Bot Token and Signing Secret below.
          </p>
        </div>
        <div className="space-y-4">
          <div className="flex flex-wrap items-center gap-3">
            <Button asChild>
              <a href={setup.manifest_url} target="_blank" rel="noreferrer">
                Create Slack App from Manifest ↗
              </a>
            </Button>
            <div className="flex items-center gap-2 text-xs text-muted-foreground">
              <span>Webhook:</span>
              <code className="rounded bg-muted px-2 py-1 font-mono text-foreground">
                {setup.webhook_url}
              </code>
              <CopyButton value={setup.webhook_url} label="webhook URL" />
            </div>
          </div>

          <details className="rounded-md border p-3">
            <summary className="cursor-pointer text-sm font-medium">View Slack App Manifest YAML</summary>
            <div className="mt-2 flex justify-end">
              <CopyButton value={setup.manifest_yaml} label="manifest YAML" />
            </div>
            <pre className="mt-1 max-h-64 overflow-auto rounded bg-muted p-3 font-mono text-xs">
              {setup.manifest_yaml}
            </pre>
          </details>

          <form onSubmit={onSaveSlack} className="space-y-3 border-t pt-4">
            <div className="grid gap-4 sm:grid-cols-2">
              <div className="space-y-1.5">
                <Label htmlFor="slack-app-id">Slack App ID</Label>
                <Input
                  id="slack-app-id"
                  required
                  className="font-mono"
                  placeholder="A0123456789"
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
                  placeholder="U0123456789"
                  value={slackBotUserId}
                  onChange={(e) => setSlackBotUserId(e.target.value)}
                />
              </div>
              <div className="space-y-1.5">
                <Label htmlFor="slack-bot-token">Bot User OAuth Token</Label>
                <Input
                  id="slack-bot-token"
                  type="password"
                  placeholder={bot.slack_configured ? "•••••••• (saved, paste to rotate)" : "xoxb-..."}
                  value={slackBotToken}
                  onChange={(e) => setSlackBotToken(e.target.value)}
                />
              </div>
              <div className="space-y-1.5">
                <Label htmlFor="slack-signing-secret">Signing Secret</Label>
                <Input
                  id="slack-signing-secret"
                  type="password"
                  placeholder={bot.slack_configured ? "•••••••• (saved, paste to rotate)" : "Signing secret"}
                  value={slackSigningSecret}
                  onChange={(e) => setSlackSigningSecret(e.target.value)}
                />
              </div>
            </div>
            <div className="flex items-center justify-between gap-2">
              {bot.slack_app_id ? (
                <a
                  href={`https://api.slack.com/apps/${encodeURIComponent(bot.slack_app_id)}`}
                  target="_blank"
                  rel="noreferrer"
                  className="text-xs text-primary hover:underline"
                >
                  Open in Slack App Dashboard ↗
                </a>
              ) : (
                <span />
              )}
              <Button type="submit" disabled={savingSlack}>
                {savingSlack ? "Saving..." : "Save Slack settings"}
              </Button>
            </div>
          </form>
        </div>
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
