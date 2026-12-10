// Role changes also refresh cached principal and team pages, which show role
// names, inherited Slack permissions, effective grants, and team role lists.
import { keepPreviousData, useQuery, useSuspenseQuery, type QueryClient } from "@tanstack/react-query";

import type { SlackChannelPermissionRow } from "@/components/slack-channel-permissions-editor";
import type { TeamSummary } from "@/features/teams/api";
import { api, type DataEnvelope, type ListEnvelope } from "@/lib/api";
import { createQueryKeys, sharedKeys } from "@/lib/query-keys";
import { grantKey, type GrantableSummary } from "@/lib/secret-kinds";

export const roleKeys = createQueryKeys("roles");

/** Root of the shared secrets-list keys (grant picker, assignable count). */
const SECRETS_ROOT = sharedKeys.secrets().slice(0, 1);

/** Root keys of sibling features that embed or list role records. */
const PRINCIPALS_ROOT = ["principals"] as const;
const TEAMS_ROOT = ["teams"] as const;

export const ROLE_HARNESSES = [
  { value: "nanocode", label: "Nanocode" },
  { value: "claudecode", label: "Claude Code" },
  { value: "codex", label: "Codex" },
  { value: "amp", label: "Amp" },
  { value: "hermes", label: "Hermes" },
  { value: "pi", label: "Pi" },
  { value: "omp", label: "OMP" },
] as const;

export const ROLE_REASONING_LEVELS = ["none", "minimal", "low", "medium", "high", "xhigh", "max", "ultra"] as const;

export interface RoleSkill {
  id: string;
  name: string;
  description: string;
  visibility: string;
  archived: boolean;
  owned: boolean;
}

export interface RoleOwnedSkill {
  id: string;
  name: string;
  description: string;
  instructions: string;
  lock_version: number;
  updated_at: string;
}

export interface RoleSkillInput {
  name: string;
  description: string;
  instructions: string;
  lock_version?: number;
}

export interface RoleBinding {
  principal_id: string;
  foreign_id: string | null;
  name: string | null;
  kind: string;
  slack_channel_id: string | null;
  slack_channel_name: string | null;
}

export interface RoleRevision {
  id: number;
  action: string;
  detail: Record<string, unknown>;
  actor_email: string | null;
  created_at: string;
}

export interface Role {
  id: string;
  team: TeamSummary | null;
  foreign_id: string | null;
  name: string | null;
  labels: Record<string, string>;
  slack_channel_permissions: SlackChannelPermissionRow[];
  assign_by_default: boolean;
  description: string | null;
  harness: string | null;
  model: string | null;
  reasoning_effort: string | null;
  repos: string[];
  created_at: string;
  updated_at: string;
}

export interface RoleDetail extends Role {
  skills: RoleSkill[];
  bindings: RoleBinding[];
}

export interface RoleGrant {
  id: string;
  role_id: string;
  grantable: GrantableSummary;
  created_at: string;
}

export interface RoleFormData {
  foreign_id?: string | null;
  name?: string | null;
  labels?: Record<string, string>;
  team_id?: string | null;
  description?: string | null;
  harness?: string | null;
  model?: string | null;
  reasoning_effort?: string | null;
  repos?: string[];
}

const base = "/api/v1/console/roles";

/** Roles are few: one page of the API maximum. */
export const ROLE_PAGE_LIMIT = 200;

export function useRoleList(page: number, enabled = true) {
  return useQuery({
    queryKey: roleKeys.list(page === 1 ? { limit: ROLE_PAGE_LIMIT } : { limit: ROLE_PAGE_LIMIT, page }),
    queryFn: ({ signal }) => api.get<ListEnvelope<Role>>(base, { limit: ROLE_PAGE_LIMIT, page }, signal),
    placeholderData: keepPreviousData,
    enabled,
  });
}

export function useRole(id: string) {
  return useSuspenseQuery({
    queryKey: roleKeys.detail(id),
    queryFn: ({ signal }) => api.get<DataEnvelope<RoleDetail>>(`${base}/${id}`, undefined, signal),
    select: (body) => body.data,
  });
}

export function useRoleGrants(id: string, page: number) {
  return useQuery({
    queryKey: roleKeys.sub(id, "grants", { page }),
    queryFn: ({ signal }) =>
      api.get<ListEnvelope<RoleGrant>>(`${base}/${id}/grants`, { limit: ROLE_PAGE_LIMIT, page }, signal),
    placeholderData: keepPreviousData,
  });
}

export function useRoleSkill(roleId: string, skillId: string) {
  return useSuspenseQuery({
    queryKey: roleKeys.sub(roleId, "skills", { skillId }),
    queryFn: ({ signal }) =>
      api.get<DataEnvelope<RoleOwnedSkill>>(`${base}/${roleId}/skills/${skillId}`, undefined, signal),
    select: (body) => body.data,
  });
}

export function useRoleHistory(id: string) {
  return useQuery({
    queryKey: roleKeys.sub(id, "history"),
    queryFn: ({ signal }) => api.get<DataEnvelope<RoleRevision[]>>(`${base}/${id}/history`, undefined, signal),
    select: (body) => body.data,
  });
}

/** How many secrets can still be granted to the role (all kinds, excluding existing grants). */
export function useAssignableSecretCount(id: string, enabled = true) {
  const params = { exclude_grantee: `role:${id}`, limit: 1 };
  return useQuery({
    queryKey: sharedKeys.secrets(params),
    queryFn: ({ signal }) => api.get<ListEnvelope<GrantableSummary>>("/api/v1/console/secrets", params, signal),
    select: (body) => body.meta.total,
    enabled,
  });
}

/** Refreshes one role, its history, and sibling views that embed role data. */
function refreshRole(queryClient: QueryClient, id: string) {
  return Promise.all([
    queryClient.invalidateQueries({ queryKey: roleKeys.detail(id) }),
    queryClient.invalidateQueries({ queryKey: roleKeys.lists() }),
    queryClient.invalidateQueries({ queryKey: PRINCIPALS_ROOT }),
    queryClient.invalidateQueries({ queryKey: TEAMS_ROOT }),
  ]);
}

function refreshRoleGrants(queryClient: QueryClient, id: string) {
  return Promise.all([refreshRole(queryClient, id), queryClient.invalidateQueries({ queryKey: SECRETS_ROOT })]);
}

export async function createRole(queryClient: QueryClient, data: RoleFormData) {
  const body = await api.post<DataEnvelope<RoleDetail>>(base, { data });
  await Promise.all([
    queryClient.invalidateQueries({ queryKey: roleKeys.lists() }),
    queryClient.invalidateQueries({ queryKey: TEAMS_ROOT }),
  ]);
  return body;
}

export async function updateRole(queryClient: QueryClient, id: string, data: RoleFormData) {
  const body = await api.patch<DataEnvelope<RoleDetail>>(`${base}/${id}`, { data });
  await refreshRole(queryClient, id);
  return body;
}

export async function deleteRole(queryClient: QueryClient, id: string) {
  await api.delete(`${base}/${id}`);
  queryClient.removeQueries({ queryKey: roleKeys.detail(id) });
  await Promise.all([
    queryClient.invalidateQueries({ queryKey: roleKeys.lists() }),
    queryClient.invalidateQueries({ queryKey: PRINCIPALS_ROOT }),
    queryClient.invalidateQueries({ queryKey: TEAMS_ROOT }),
  ]);
}

export async function replaceRoleSlackPermissions(queryClient: QueryClient, id: string, rows: SlackChannelPermissionRow[]) {
  await api.put(`${base}/${id}/slack_channel_permissions`, { data: { slack_channel_permissions: rows } });
  await refreshRole(queryClient, id);
}

export async function deleteRoleSlackPermission(queryClient: QueryClient, id: string, channelId: string) {
  await api.delete(`${base}/${id}/slack_channel_permissions/${encodeURIComponent(channelId)}`);
  await refreshRole(queryClient, id);
}

export async function grantRoleSecret(queryClient: QueryClient, id: string, secret: Pick<GrantableSummary, "kind" | "id">) {
  await api.post("/api/v1/console/grants", { data: { role_id: id, [grantKey(secret.kind)]: secret.id } });
  await refreshRoleGrants(queryClient, id);
}

export async function revokeRoleGrant(queryClient: QueryClient, id: string, grantId: string) {
  await api.delete(`/api/v1/console/grants/${grantId}`);
  await refreshRoleGrants(queryClient, id);
}

export async function createRoleSkill(queryClient: QueryClient, roleId: string, input: RoleSkillInput) {
  const body = await api.post<DataEnvelope<RoleOwnedSkill>>(`${base}/${roleId}/skills`, { data: input });
  await refreshRole(queryClient, roleId);
  return body.data;
}

export async function updateRoleSkill(queryClient: QueryClient, roleId: string, skillId: string, input: RoleSkillInput) {
  const body = await api.patch<DataEnvelope<RoleOwnedSkill>>(`${base}/${roleId}/skills/${skillId}`, { data: input });
  await refreshRole(queryClient, roleId);
  return body.data;
}

export async function linkRoleSkill(queryClient: QueryClient, roleId: string, skillId: string) {
  const body = await api.post<DataEnvelope<RoleDetail>>(`${base}/${roleId}/skills/link`, {
    data: { skill_id: skillId },
  });
  await refreshRole(queryClient, roleId);
  return body.data;
}

export async function removeRoleSkill(queryClient: QueryClient, roleId: string, skillId: string) {
  await api.delete(`${base}/${roleId}/skills/${skillId}`);
  await refreshRole(queryClient, roleId);
}

export async function addRoleBinding(
  queryClient: QueryClient,
  roleId: string,
  target: { principal_id?: string; slack_channel_id?: string },
) {
  await api.post(`${base}/${roleId}/bindings`, { data: target });
  await refreshRole(queryClient, roleId);
}

export async function removeRoleBinding(queryClient: QueryClient, roleId: string, principalId: string) {
  await api.delete(`${base}/${roleId}/bindings/${principalId}`);
  await refreshRole(queryClient, roleId);
}
