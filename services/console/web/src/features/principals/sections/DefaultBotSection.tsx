import { useQueryClient } from "@tanstack/react-query";
import { useEffect, useState } from "react";
import { Link } from "react-router";
import { toast } from "sonner";

import { SectionHeading } from "@/components/page-header";
import { Button } from "@/components/ui/button";
import { Label } from "@/components/ui/label";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { useBotList } from "@/features/bots/api";
import { errorMessage } from "@/lib/api";

import { updatePrincipalDefaultBot } from "../api";
import type { SectionProps } from "./types";

const NONE_VALUE = "__none__";

export function DefaultBotSection({ principal }: SectionProps) {
  const queryClient = useQueryClient();
  const botsQuery = useBotList();
  const bots = botsQuery.data ?? [];

  const [selected, setSelected] = useState<string>(principal.default_bot_id ?? NONE_VALUE);
  const [saving, setSaving] = useState(false);

  useEffect(() => {
    setSelected(principal.default_bot_id ?? NONE_VALUE);
  }, [principal.default_bot_id]);

  if (principal.kind === "bot") {
    return null;
  }

  const options = bots.filter((bot) => bot.enabled || bot.id === principal.default_bot_id);
  const dirty = (selected === NONE_VALUE ? null : selected) !== principal.default_bot_id;

  async function onSubmit(event: React.FormEvent) {
    event.preventDefault();
    setSaving(true);
    try {
      const nextBotId = selected === NONE_VALUE ? null : selected;
      await updatePrincipalDefaultBot(queryClient, principal.id, nextBotId);
      toast.success(nextBotId ? "Updated default bot." : "Cleared default bot.");
    } catch (error) {
      toast.error(errorMessage(error));
    } finally {
      setSaving(false);
    }
  }

  return (
    <section className="mb-8" aria-labelledby="default-bot-heading">
      <div className="mb-4">
        <SectionHeading>
          <span id="default-bot-heading">Default Bot (nanocode)</span>
        </SectionHeading>
      </div>
      <div className="rounded-xl border bg-card p-5 shadow-xs">
        <form onSubmit={onSubmit} className="space-y-4">
          <div className="space-y-1.5">
            <Label htmlFor="principal-default-bot">Bot</Label>
            <Select value={selected} onValueChange={setSelected} disabled={botsQuery.isLoading}>
              <SelectTrigger id="principal-default-bot" className="max-w-md">
                <SelectValue placeholder="None (deployment default)" />
              </SelectTrigger>
              <SelectContent>
                <SelectItem value={NONE_VALUE}>None (deployment default)</SelectItem>
                {options.map((bot) => (
                  <SelectItem key={bot.id} value={bot.id}>
                    {bot.name} (@{bot.slug})
                    {!bot.enabled ? " — disabled" : ""}
                  </SelectItem>
                ))}
              </SelectContent>
            </Select>
            <p className="text-xs text-muted-foreground">
              Applies this bot&apos;s system prompt, model, and thinking level to{" "}
              <code className="font-mono">nanocode</code> sessions for this principal. Sessions keep
              this principal&apos;s permissions and secrets.
            </p>
            {principal.default_bot && (
              <p className="text-xs">
                <Link
                  to={`/console/bots/${principal.default_bot.id}`}
                  className="text-primary hover:underline"
                >
                  Open {principal.default_bot.name} →
                </Link>
              </p>
            )}
          </div>
          <Button type="submit" disabled={saving || !dirty}>
            {saving ? "Saving..." : "Save default bot"}
          </Button>
        </form>
      </div>
    </section>
  );
}
