import { useState, type FormEvent } from "react";

import { FormErrorSummary } from "@/components/form/form-errors";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { Textarea } from "@/components/ui/textarea";
import { useSubmit } from "@/lib/use-submit";

import type { Team, TeamInput } from "../api";

function slugFor(name: string) {
  return name.replace(/[^A-Za-z0-9]+/g, "-").toLowerCase().replace(/^-/, "").slice(0, 63).replace(/-$/, "");
}

export function TeamForm({
  team,
  onSubmit,
  onCancel,
}: {
  team?: Team;
  onSubmit: (input: TeamInput) => Promise<void>;
  onCancel: () => void;
}) {
  const [name, setName] = useState(team?.name ?? "");
  const [slug, setSlug] = useState(team?.slug);
  const [description, setDescription] = useState(team?.description ?? "");
  const submit = useSubmit(onSubmit);
  const effectiveSlug = slug ?? slugFor(name);

  async function save(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    await submit.run({
      name: name.trim(),
      slug: effectiveSlug,
      description: description.trim() || null,
    }).catch(() => undefined);
  }

  return (
    <form className="max-w-xl space-y-4" onSubmit={save}>
      <FormErrorSummary error={submit.error} subject="Team" />
      <div className="space-y-1.5">
        <Label htmlFor="team-name">Name</Label>
        <Input id="team-name" value={name} onChange={(event) => setName(event.target.value)} maxLength={120} required />
      </div>
      <div className="space-y-1.5">
        <Label htmlFor="team-slug">Slug</Label>
        <Input
          id="team-slug"
          value={effectiveSlug}
          onChange={(event) => setSlug(event.target.value)}
          pattern={"[a-z0-9][a-z0-9\\-]{0,62}"}
          maxLength={63}
          className="font-mono"
          required
        />
        <p className="text-xs text-muted-foreground">Start with a lowercase letter or digit. Use lowercase letters, digits, or hyphens.</p>
      </div>
      <div className="space-y-1.5">
        <Label htmlFor="team-description">Description</Label>
        <Textarea id="team-description" value={description} onChange={(event) => setDescription(event.target.value)} maxLength={2000} />
      </div>
      <div className="flex gap-2">
        <Button type="submit" disabled={submit.pending}>{team ? "Save team" : "Create team"}</Button>
        <Button type="button" variant="secondary" onClick={onCancel}>Cancel</Button>
      </div>
    </form>
  );
}
