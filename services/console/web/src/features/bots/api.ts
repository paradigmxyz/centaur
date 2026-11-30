import { useQuery, useSuspenseQuery, type QueryClient } from "@tanstack/react-query";

import { api, type DataEnvelope } from "@/lib/api";
import { createQueryKeys } from "@/lib/query-keys";

export const botKeys = createQueryKeys("bots");

export interface BotRoleRef {
  id: string;
  foreign_id: string | null;
  name: string | null;
}

export interface Bot {
  id: string;
  slug: string;
  name: string;
  description: string | null;
  principal_id: string;
  principal_foreign_id: string;
  principal_name: string | null;
  system_prompt: string | null;
  access_mode: "everyone" | "roles";
  allowed_roles: BotRoleRef[];
  slack_app_id: string | null;
  slack_bot_user_id: string | null;
  slack_configured: boolean;
  enabled: boolean;
  created_at: string;
  updated_at: string;
}

export interface BotSlackSetup {
  webhook_url: string;
  manifest_yaml: string;
  manifest_url: string;
}

export interface BotDetailResponse {
  data: Bot;
  meta: BotSlackSetup;
}

export interface CreateBotPayload {
  slug: string;
  name: string;
  description?: string | null;
  system_prompt?: string | null;
  access_mode: "everyone" | "roles";
  allowed_role_ids: string[];
  slack_bot_token?: string | null;
  slack_signing_secret?: string | null;
  enabled?: boolean;
}

export interface UpdateBotPayload {
  name?: string;
  description?: string | null;
  system_prompt?: string | null;
  access_mode?: "everyone" | "roles";
  allowed_role_ids?: string[];
  slack_app_id?: string | null;
  slack_bot_user_id?: string | null;
  slack_bot_token?: string | null;
  slack_signing_secret?: string | null;
  enabled?: boolean;
}

const base = "/api/v1/console/bots";

export function useBotList() {
  return useQuery({
    queryKey: botKeys.list(),
    queryFn: ({ signal }) => api.get<DataEnvelope<Bot[]>>(base, undefined, signal),
    select: (body) => body.data,
  });
}

export function useBot(id: string) {
  return useSuspenseQuery({
    queryKey: botKeys.detail(id),
    queryFn: ({ signal }) => api.get<BotDetailResponse>(`${base}/${id}`, undefined, signal),
  });
}

export async function createBot(qc: QueryClient, data: CreateBotPayload): Promise<BotDetailResponse> {
  const res = await api.post<BotDetailResponse>(base, { data });
  await qc.invalidateQueries({ queryKey: botKeys.all });
  await qc.invalidateQueries({ queryKey: ["principals"] });
  return res;
}

export async function updateBot(
  qc: QueryClient,
  id: string,
  data: UpdateBotPayload,
): Promise<BotDetailResponse> {
  const res = await api.patch<BotDetailResponse>(`${base}/${id}`, { data });
  qc.setQueryData(botKeys.detail(id), res);
  await qc.invalidateQueries({ queryKey: botKeys.lists() });
  return res;
}

export async function deleteBot(qc: QueryClient, id: string): Promise<void> {
  await api.delete(`${base}/${id}`);
  qc.removeQueries({ queryKey: botKeys.detail(id) });
  await qc.invalidateQueries({ queryKey: botKeys.lists() });
  await qc.invalidateQueries({ queryKey: ["principals"] });
}
