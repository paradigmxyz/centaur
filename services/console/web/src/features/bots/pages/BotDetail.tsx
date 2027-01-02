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
import { Textarea } from "@/components/ui/textarea";
import { useSession } from "@/app/session";
import { useUsers } from "@/features/admin/api";
import { useRoleList } from "@/features/roles/api";
import { errorMessage } from "@/lib/api";

import { deleteBot, updateBot, useBot, type BotThinkingLevel } from "../api";
import { BotModelFields } from "../bot-model-fields";
import {
  AccessModeFields,
  BotEditorsField,
  SlackAppFields,
  type SlackConnectionMode,
} from "../bot-slack-fields";

export default function BotDetailPage() {
  const { id = "" } = useParams();
  return (
    <RequireAccess allowed={(me) => me.user.status === "active"}>
      <Suspense fallback={<div className="text-sm text-muted-foreground">Loading bot...</div>}>
        <BotDetail key={id} />
      </Suspense>
    </RequireAccess>
  );
}

function BotDetail() {
  const { id = "" } = useParams();
  const me = useSession();
  const isAdmin = me.acting_admin;
  const qc = useQueryClient();
  const navigate = useNavigate();
  const { data: bot } = useBot(id);
  const rolesQuery = useRoleList(1, isAdmin);
  const roles = rolesQuery.data?.data ?? [];
  const usersQuery = useUsers(isAdmin);
  const users = usersQuery.data ?? [];

  const [name, setName] = useState(bot.name);
  const [description, setDescription] = useState(bot.description ?? "");
  const [systemPrompt, setSystemPrompt] = useState(bot.system_prompt ?? "");
  const [model, setModel] = useState<string | null>(bot.model);
  const [thinkingLevel, setThinkingLevel] = useState<BotThinkingLevel | null>(bot.thinking_level);
  const [accessMode, setAccessMode] = useState<"everyone" | "roles">(bot.access_mode);
  const [selectedRoleIds, setSelectedRoleIds] = useState<string[]>(
    bot.allowed_roles.map((r) => r.id),
  );
  const [selectedEditorIds, setSelectedEditorIds] = useState<string[]>(
    bot.editors.map((e) => e.id),
  );
  const [enabled, setEnabled] = useState(bot.enabled);
  const hasSlackApp = Boolean(bot.slack_app_id);
  const savedSlackMode: SlackConnectionMode | null = bot.slack_mode ?? (hasSlackApp ? "webhook" : null);
  const [slackMode, setSlackMode] = useState<SlackConnectionMode>(savedSlackMode ?? "webhook");
  const [slackAppId, setSlackAppId] = useState(bot.slack_app_id ?? "");
  const [slackBotUserId, setSlackBotUserId] = useState(bot.slack_bot_user_id ?? "");
  const [slackBotToken, setSlackBotToken] = useState("");
  const [slackSigningSecret, setSlackSigningSecret] = useState("");
  const [slackAppToken, setSlackAppToken] = useState("");
  const [saving, setSaving] = useState(false);
  const [savingSlack, setSavingSlack] = useState(false);
  const [error, setError] = useState<string | null>(null);

  function toggleRole(roleId: string) {
    setSelectedRoleIds((prev) =>
      prev.includes(roleId) ? prev.filter((item) => item !== roleId) : [...prev, roleId],
    );
  }

  function toggleEditor(userId: string) {
    setSelectedEditorIds((prev) =>
      prev.includes(userId) ? prev.filter((item) => item !== userId) : [...prev, userId],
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
        model,
        thinking_level: thinkingLevel,
        ...(isAdmin
          ? {
              access_mode: accessMode,
              allowed_role_ids: accessMode === "roles" ? selectedRoleIds : [],
              editor_ids: selectedEditorIds,
              enabled,
            }
          : {}),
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
    const appToken = slackAppToken.trim();
    try {
      await updateBot(qc, bot.id, {
        slack_app_id: slackAppId.trim(),
        slack_bot_user_id: slackBotUserId.trim(),
        ...(token ? { slack_bot_token: token } : {}),
        ...(slackMode === "socket"
          ? {
              ...(appToken ? { slack_app_token: appToken } : {}),
              slack_signing_secret: null,
            }
          : {
              ...(secret ? { slack_signing_secret: secret } : {}),
              slack_app_token: null,
            }),
      });
      toast.success("Slack settings updated. slackbotv2 will pick up changes automatically.");
    } catch (err) {
      setError(errorMessage(err));
    } finally {
      setSlackBotToken("");
      setSlackSigningSecret("");
      setSlackAppToken("");
      setSavingSlack(false);
    }
  }

  async function onDisconnectSlack() {
    setSavingSlack(true);
    setError(null);
    try {
      await updateBot(qc, bot.id, {
        slack_app_id: null,
        slack_bot_user_id: null,
        slack_bot_token: null,
        slack_signing_secret: null,
        slack_app_token: null,
      });
      setSlackMode("webhook");
      setSlackAppId("");
      setSlackBotUserId("");
      setSlackBotToken("");
      setSlackSigningSecret("");
      setSlackAppToken("");
      toast.success("Slack app disconnected.");
    } catch (err) {
      setError(errorMessage(err));
    } finally {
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
        subtitle={
          bot.principal_foreign_id
            ? `@${bot.slug} · Principal ${bot.principal_foreign_id}`
            : `@${bot.slug} · Inherits caller principal`
        }
        actions={
          <div className="flex items-center gap-2">
            <Badge variant={bot.enabled ? "outline" : "secondary"}>
              {bot.enabled ? "Enabled" : "Disabled"}
            </Badge>
            {isAdmin && bot.principal_id && (
              <Button variant="outline" asChild>
                <Link to={`/console/principals/${bot.principal_id}`}>Manage permissions →</Link>
              </Button>
            )}
            {isAdmin && (
              <ConfirmDialog
                trigger={<Button variant="destructive">Delete</Button>}
                title={`Delete ${bot.name}?`}
                description={
                  bot.principal_foreign_id
                    ? `This removes the bot and its dedicated principal (${bot.principal_foreign_id}).`
                    : "This removes the bot and clears it from any principals using it as their default."
                }
                confirmLabel="Delete bot"
                destructive
                onConfirm={onDelete}
              />
            )}
          </div>
        }
      />

      {error && <ErrorAlert>{error}</ErrorAlert>}

      {isAdmin && (
      <Card className="p-6 space-y-4">
        <div className="flex items-start justify-between gap-4">
          <div>
            <h2 className="text-base font-semibold">Slack App (optional)</h2>
            <p className="text-sm text-muted-foreground">
              {hasSlackApp ? (
                slackMode === "socket" ? (
                  <>
                    Socket Mode enabled — connects outbound via WebSocket using the app-level token (no public webhook URL required).
                  </>
                ) : (
                  <>
                    Webhook path: <code className="font-mono">/api/webhooks/slack/bots/{bot.slug}</code>
                  </>
                )
              ) : (
                <>
                  No dedicated Slack app connected. Assign this bot as a default on any principal, or
                  fill in Slack app credentials below to give it its own Slack identity.
                </>
              )}
            </p>
          </div>
          {hasSlackApp && (
            <ConfirmDialog
              trigger={
                <Button type="button" variant="outline" size="sm" disabled={savingSlack}>
                  Disconnect
                </Button>
              }
              title="Disconnect Slack app?"
              description="Removes the Slack app credentials and its dedicated principal from this bot. It can still be used as a default bot on principals."
              confirmLabel="Disconnect"
              onConfirm={onDisconnectSlack}
            />
          )}
        </div>
        <form onSubmit={onSaveSlack} className="space-y-4">
          <SlackAppFields
            idPrefix="slack"
            hasSaved={hasSlackApp}
            savedMode={savedSlackMode}
            values={{ slackMode, slackAppId, slackBotUserId, slackBotToken, slackSigningSecret, slackAppToken }}
            onChange={(patch) => {
              if (patch.slackMode !== undefined) setSlackMode(patch.slackMode);
              if (patch.slackAppId !== undefined) setSlackAppId(patch.slackAppId);
              if (patch.slackBotUserId !== undefined) setSlackBotUserId(patch.slackBotUserId);
              if (patch.slackBotToken !== undefined) setSlackBotToken(patch.slackBotToken);
              if (patch.slackSigningSecret !== undefined) setSlackSigningSecret(patch.slackSigningSecret);
              if (patch.slackAppToken !== undefined) setSlackAppToken(patch.slackAppToken);
            }}
          />
          <div className="flex items-center justify-between gap-2">
            {hasSlackApp && bot.slack_app_id ? (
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
              {savingSlack ? "Saving..." : hasSlackApp ? "Save Slack settings" : "Connect Slack app"}
            </Button>
          </div>
        </form>
      </Card>
      )}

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

            <BotModelFields
              idPrefix="edit-bot"
              model={model}
              thinkingLevel={thinkingLevel}
              onModelChange={setModel}
              onThinkingLevelChange={setThinkingLevel}
            />

            {isAdmin && (
              <div className="space-y-2">
                <Label>Editors</Label>
                <p className="text-xs text-muted-foreground">
                  Non-admin users allowed to edit this bot&apos;s prompt, model, and thinking level in Console or via Code Mode.
                </p>
                <BotEditorsField
                  users={users}
                  selectedEditorIds={selectedEditorIds}
                  onToggleEditor={toggleEditor}
                />
              </div>
            )}

            {isAdmin && hasSlackApp && (
              <div className="space-y-2">
                <Label>Invokable by</Label>
                <AccessModeFields
                  radioName="edit-access-mode"
                  accessMode={accessMode}
                  onAccessModeChange={setAccessMode}
                  roles={roles}
                  selectedRoleIds={selectedRoleIds}
                  onToggleRole={toggleRole}
                />
              </div>
            )}

            {isAdmin && (
              <label className="flex items-center gap-2 text-sm">
                <input
                  type="checkbox"
                  checked={enabled}
                  onChange={(e) => setEnabled(e.target.checked)}
                />
                Bot enabled
              </label>
            )}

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
