import { useQueryClient } from "@tanstack/react-query";
import { useState } from "react";
import { toast } from "sonner";

import { Button } from "@/components/ui/button";
import { Checkbox } from "@/components/ui/checkbox";
import { Popover, PopoverContent, PopoverTrigger } from "@/components/ui/popover";
import { errorMessage } from "@/lib/api";

import { addTeamMember, removeTeamMember, useTeams, type TeamSummary } from "../api";

interface UserTeamsPickerProps {
  user: { id: string; email: string; teams: TeamSummary[] };
}

/** Admin control on the Users page: tick the teams a user belongs to. */
export function UserTeamsPicker({ user }: UserTeamsPickerProps) {
  const qc = useQueryClient();
  const [open, setOpen] = useState(false);
  const teams = useTeams();
  const [pending, setPending] = useState<string | null>(null);
  const member = new Set(user.teams.map((team) => team.id));

  const toggle = async (team: TeamSummary, join: boolean) => {
    setPending(team.id);
    try {
      if (join) await addTeamMember(qc, team.id, user.email);
      else await removeTeamMember(qc, team.id, user.id);
      toast.success(join ? `Added ${user.email} to ${team.name}.` : `Removed ${user.email} from ${team.name}.`);
    } catch (error) {
      toast.error(errorMessage(error));
    } finally {
      setPending(null);
    }
  };

  return (
    <Popover open={open} onOpenChange={setOpen}>
      <PopoverTrigger asChild>
        <Button variant="secondary" size="sm" className="hover:border-primary/40 hover:text-primary">
          Teams
        </Button>
      </PopoverTrigger>
      <PopoverContent align="end" className="w-64 p-2">
        <p className="px-2 pb-2 text-xs text-muted-foreground">Teams for {user.email}</p>
        {teams.isLoading ? (
          <p className="px-2 py-1.5 text-sm text-muted-foreground">Loading teams…</p>
        ) : teams.isError ? (
          <p className="px-2 py-1.5 text-sm text-destructive">{errorMessage(teams.error)}</p>
        ) : (teams.data ?? []).length === 0 ? (
          <p className="px-2 py-1.5 text-sm text-muted-foreground">No teams yet. Create one on the Teams page.</p>
        ) : (
          <ul className="max-h-64 overflow-y-auto">
            {(teams.data ?? []).map((team) => {
              const checked = member.has(team.id);
              return (
                <li key={team.id}>
                  <label className="flex cursor-pointer items-center gap-2 rounded-sm px-2 py-1.5 text-sm hover:bg-accent">
                    <Checkbox
                      checked={checked}
                      disabled={pending !== null}
                      onCheckedChange={(next) => void toggle(team, next === true)}
                      aria-label={`${checked ? "Remove from" : "Add to"} ${team.name}`}
                    />
                    <span className="min-w-0 truncate">{team.name}</span>
                  </label>
                </li>
              );
            })}
          </ul>
        )}
      </PopoverContent>
    </Popover>
  );
}
