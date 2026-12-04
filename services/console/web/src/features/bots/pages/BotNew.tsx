import { useState } from "react";
import { useQueryClient } from "@tanstack/react-query";
import { useNavigate } from "react-router";
import { toast } from "sonner";

import { ErrorAlert } from "@/components/alerts";
import { BackLink } from "@/components/back-link";
import { PageHeader } from "@/components/page-header";
import { RequireAccess } from "@/components/require-access";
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

import { BOT_MODELS, BOT_THINKING_LEVELS, createBot, type BotThinkingLevel } from "../api";

const DEFAULT_OPTION = "__default__";

function slugify(value: string): string {
  return value
    .toLowerCase()
    .trim()
    .replace(/[^a-z0-9]+/g, "-")
    .replace(/^-+|-+$/g, "")
    .slice(0, 63);
}

export default function BotNewPage() {
  return (
    <RequireAccess allowed={(me) => me.acting_admin}>
      <BotNew />
    </RequireAccess>
  );
}

function BotNew() {
  const qc = useQueryClient();
  const navigate = useNavigate();
  const rolesQuery = useRoleList(1);
  const roles = rolesQuery.data?.data ?? [];

  const [name, setName] = useState("");
  const [slug, setSlug] = useState("");
  const [slugTouched, setSlugTouched] = useState(false);
  const [description, setDescription] = useState("");
  const [systemPrompt, setSystemPrompt] = useState("");
  const [model, setModel] = useState<string>(DEFAULT_OPTION);
  const [thinkingLevel, setThinkingLevel] = useState<string>(DEFAULT_OPTION);
  const [accessMode, setAccessMode] = useState<"everyone" | "roles">("roles");
  const [selectedRoleIds, setSelectedRoleIds] = useState<string[]>([]);
  const [slackAppId, setSlackAppId] = useState("");
  const [slackBotUserId, setSlackBotUserId] = useState("");
  const [slackBotToken, setSlackBotToken] = useState("");
  const [slackSigningSecret, setSlackSigningSecret] = useState("");
  const [submitting, setSubmitting] = useState(false);
  const [error, setError] = useState<string | null>(null);

  function toggleRole(roleId: string) {
    setSelectedRoleIds((prev) =>
      prev.includes(roleId) ? prev.filter((id) => id !== roleId) : [...prev, roleId],
    );
  }

  async function onSubmit(event: React.FormEvent) {
    event.preventDefault();
    setSubmitting(true);
    setError(null);
    const token = slackBotToken.trim();
    const secret = slackSigningSecret.trim();
    try {
      const bot = await createBot(qc, {
        name,
        slug: slug || slugify(name),
        description: description.trim() || null,
        system_prompt: systemPrompt.trim() || null,
        model: model === DEFAULT_OPTION ? null : model,
        thinking_level:
          thinkingLevel === DEFAULT_OPTION ? null : (thinkingLevel as BotThinkingLevel),
        access_mode: accessMode,
        allowed_role_ids: accessMode === "roles" ? selectedRoleIds : [],
        slack_app_id: slackAppId.trim(),
        slack_bot_user_id: slackBotUserId.trim(),
        slack_bot_token: token,
        slack_signing_secret: secret,
        enabled: true,
      });
      toast.success(`Bot "${bot.name}" created.`);
      navigate(`/console/bots/${bot.id}`);
    } catch (err) {
      setError(errorMessage(err));
    } finally {
      setSlackBotToken("");
      setSlackSigningSecret("");
      setSubmitting(false);
    }
  }

  return (
    <div className="mx-auto max-w-2xl space-y-6">
      <BackLink to="/console/bots">Bots</BackLink>
      <PageHeader
        title="New bot"
        subtitle="Connects a Slack app to a dedicated principal and prompt."
      />

      {error && <ErrorAlert>{error}</ErrorAlert>}

      <form onSubmit={onSubmit} className="space-y-6">
        <Card className="p-6 space-y-4">
          <div>
            <h2 className="text-base font-semibold">Identity &amp; Prompt</h2>
            <p className="text-sm text-muted-foreground">
              The prompt is appended after the deployment system prompt for threads handled by this bot.
            </p>
          </div>
          <div className="space-y-4">
            <div className="space-y-1.5">
              <Label htmlFor="bot-name">Name</Label>
              <Input
                id="bot-name"
                required
                placeholder="Executive Assistant"
                value={name}
                onChange={(e) => {
                  const next = e.target.value;
                  setName(next);
                  if (!slugTouched) setSlug(slugify(next));
                }}
              />
            </div>

            <div className="space-y-1.5">
              <Label htmlFor="bot-slug">Slug</Label>
              <Input
                id="bot-slug"
                required
                className="font-mono"
                placeholder="ea"
                value={slug}
                onChange={(e) => {
                  setSlugTouched(true);
                  setSlug(e.target.value);
                }}
              />
              <p className="text-xs text-muted-foreground">
                Used in the webhook path (<code className="font-mono">/api/webhooks/slack/bots/{slug || "slug"}</code>) and principal ID (<code className="font-mono">bot-{slug || "slug"}</code>).
              </p>
            </div>

            <div className="space-y-1.5">
              <Label htmlFor="bot-description">Description</Label>
              <Input
                id="bot-description"
                placeholder="Helps with scheduling, calendar triage, and EA workflows"
                value={description}
                onChange={(e) => setDescription(e.target.value)}
              />
            </div>

            <div className="space-y-1.5">
              <Label htmlFor="bot-prompt">System prompt</Label>
              <Textarea
                id="bot-prompt"
                rows={8}
                placeholder="You are the Executive Assistant bot..."
                value={systemPrompt}
                onChange={(e) => setSystemPrompt(e.target.value)}
              />
            </div>

            <div className="grid gap-4 sm:grid-cols-2">
              <div className="space-y-1.5">
                <Label htmlFor="bot-model">Pinned model</Label>
                <Select value={model} onValueChange={setModel}>
                  <SelectTrigger id="bot-model" className="w-full">
                    <SelectValue placeholder="Default (brain default)" />
                  </SelectTrigger>
                  <SelectContent>
                    <SelectItem value={DEFAULT_OPTION}>Default (brain default)</SelectItem>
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
                <Label htmlFor="bot-thinking">Pinned thinking level</Label>
                <Select value={thinkingLevel} onValueChange={setThinkingLevel}>
                  <SelectTrigger id="bot-thinking" className="w-full">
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
          </div>
        </Card>

        <Card className="p-6 space-y-4">
          <div>
            <h2 className="text-base font-semibold">Who can invoke this bot</h2>
            <p className="text-sm text-muted-foreground">
              Choose whether anyone in Slack can invoke this bot, or only principals holding one of the selected roles.
            </p>
          </div>
          <div className="space-y-4">
            <div className="flex gap-4">
              <label className="flex items-center gap-2 text-sm">
                <input
                  type="radio"
                  name="access-mode"
                  checked={accessMode === "everyone"}
                  onChange={() => setAccessMode("everyone")}
                />
                Everyone in Slack
              </label>
              <label className="flex items-center gap-2 text-sm">
                <input
                  type="radio"
                  name="access-mode"
                  checked={accessMode === "roles"}
                  onChange={() => setAccessMode("roles")}
                />
                Principals with specific roles
              </label>
            </div>

            {accessMode === "roles" && (
              <div className="space-y-2 rounded-md border p-3">
                {roles.length === 0 ? (
                  <p className="text-xs text-muted-foreground">No roles found. Create a role first or allow everyone.</p>
                ) : (
                  roles.map((role) => (
                    <label key={role.id} className="flex items-center gap-2 text-sm">
                      <input
                        type="checkbox"
                        checked={selectedRoleIds.includes(role.id)}
                        onChange={() => toggleRole(role.id)}
                      />
                      <span>{role.name || role.foreign_id || role.id}</span>
                      {role.foreign_id && (
                        <span className="font-mono text-xs text-muted-foreground">({role.foreign_id})</span>
                      )}
                    </label>
                  ))
                )}
              </div>
            )}
          </div>
        </Card>

        <Card className="p-6 space-y-4">
          <div>
            <h2 className="text-base font-semibold">Slack App</h2>
            <p className="text-sm text-muted-foreground">
              Point your Slack app&apos;s Event Subscriptions and Interactivity URL to{" "}
              <code className="font-mono">/api/webhooks/slack/bots/{slug || "slug"}</code>.
            </p>
          </div>
          <div className="grid gap-4 sm:grid-cols-2">
            <div className="space-y-1.5">
              <Label htmlFor="bot-slack-app-id">Slack App ID</Label>
              <Input
                id="bot-slack-app-id"
                required
                className="font-mono"
                placeholder="A0123456789"
                value={slackAppId}
                onChange={(e) => setSlackAppId(e.target.value)}
              />
            </div>
            <div className="space-y-1.5">
              <Label htmlFor="bot-slack-user-id">Slack Bot User ID</Label>
              <Input
                id="bot-slack-user-id"
                required
                className="font-mono"
                placeholder="U0123456789"
                value={slackBotUserId}
                onChange={(e) => setSlackBotUserId(e.target.value)}
              />
            </div>
            <div className="space-y-1.5">
              <Label htmlFor="bot-slack-token">Bot User OAuth Token</Label>
              <Input
                id="bot-slack-token"
                type="password"
                required
                placeholder="xoxb-..."
                value={slackBotToken}
                onChange={(e) => setSlackBotToken(e.target.value)}
              />
            </div>
            <div className="space-y-1.5">
              <Label htmlFor="bot-slack-secret">Signing Secret</Label>
              <Input
                id="bot-slack-secret"
                type="password"
                required
                placeholder="Signing secret"
                value={slackSigningSecret}
                onChange={(e) => setSlackSigningSecret(e.target.value)}
              />
            </div>
          </div>
        </Card>

        <div className="flex justify-end gap-2">
          <Button type="button" variant="outline" onClick={() => navigate("/console/bots")}>
            Cancel
          </Button>
          <Button type="submit" disabled={submitting}>
            {submitting ? "Creating..." : "Create bot"}
          </Button>
        </div>
      </form>
    </div>
  );
}
