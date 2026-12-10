import { useQuery, useSuspenseQuery, type QueryClient } from "@tanstack/react-query";

import { api, type DataEnvelope } from "@/lib/api";
import { createQueryKeys, sharedKeys } from "@/lib/query-keys";

export const teamKeys = createQueryKeys("teams");

export interface TeamSummary {
  id: string;
  slug: string;
  name: string;
}

export interface Team extends TeamSummary {
  description: string | null;
  member_count: number;
  role_count: number;
  created_at: string;
  updated_at: string;
}

export interface TeamMember {
  user_id: string;
  email: string;
  name: string | null;
  added_at: string;
}

interface TeamRole {
  id: string;
  name: string | null;
  description: string | null;
  harness: string | null;
  model: string | null;
  reasoning_effort: string | null;
  skill_count: number;
  binding_count: number;
}

export interface TeamDetail extends Team {
  members: TeamMember[];
  roles: TeamRole[];
}

export interface TeamInput {
  name: string;
  slug: string;
  description: string | null;
}

const base = "/api/v1/console/teams";

export function useTeams() {
  return useQuery({
    queryKey: teamKeys.list(),
    queryFn: ({ signal }) => api.get<DataEnvelope<Team[]>>(base, undefined, signal),
    select: (body) => body.data,
  });
}

export function useTeam(id: string) {
  return useSuspenseQuery({
    queryKey: teamKeys.detail(id),
    queryFn: ({ signal }) => api.get<DataEnvelope<TeamDetail>>(`${base}/${id}`, undefined, signal),
    select: (body) => body.data,
  });
}

export async function createTeam(qc: QueryClient, data: TeamInput) {
  const body = await api.post<DataEnvelope<Team>>(base, { data });
  await qc.invalidateQueries({ queryKey: teamKeys.lists() });
  return body.data;
}

export async function updateTeam(qc: QueryClient, id: string, data: TeamInput) {
  await api.patch(`${base}/${id}`, { data });
  await Promise.all([
    qc.invalidateQueries({ queryKey: teamKeys.all }),
    qc.invalidateQueries({ queryKey: ["roles"] }),
  ]);
}

export async function deleteTeam(qc: QueryClient, id: string) {
  await api.delete(`${base}/${id}`);
  qc.removeQueries({ queryKey: teamKeys.detail(id) });
  await qc.invalidateQueries({ queryKey: teamKeys.lists() });
}

function refreshMembers(qc: QueryClient, id: string) {
  return Promise.all([
    qc.invalidateQueries({ queryKey: teamKeys.detail(id) }),
    qc.invalidateQueries({ queryKey: teamKeys.lists() }),
    qc.invalidateQueries({ queryKey: sharedKeys.me }),
    qc.invalidateQueries({ queryKey: ["admin", "list", { resource: "users" }] }),
  ]);
}

export async function addTeamMember(qc: QueryClient, id: string, email: string) {
  await api.post(`${base}/${id}/members`, { data: { email } });
  await refreshMembers(qc, id);
}

export async function removeTeamMember(qc: QueryClient, id: string, userId: string) {
  await api.delete(`${base}/${id}/members/${userId}`);
  await refreshMembers(qc, id);
}
