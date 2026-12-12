import { useQuery, useSuspenseQuery, type QueryClient } from "@tanstack/react-query";

import { api, type DataEnvelope } from "@/lib/api";
import { createQueryKeys } from "@/lib/query-keys";

export const botKeys = createQueryKeys("bots");

export type BotThinkingLevel = string;

export interface BotRoleRef {
  id: string;
  foreign_id: string | null;
  name: string | null;
}

export interface BotEditorRef {
  id: string;
  email: string;
  name: string | null;
}

export interface Bot {
  id: string;
  slug: string;
  name: string;
  description: string | null;
  principal_id: string | null;
  principal_foreign_id: string | null;
  principal_name: string | null;
  system_prompt: string | null;
  model: string | null;
  thinking_level: BotThinkingLevel | null;
  access_mode: "everyone" | "roles";
  allowed_roles: BotRoleRef[];
  editors: BotEditorRef[];
  slack_app_id: string | null;
  slack_bot_user_id: string | null;
  enabled: boolean;
  created_at: string;
  updated_at: string;
}

export interface CreateBotPayload {
  slug: string;
  name: string;
  description?: string | null;
  system_prompt?: string | null;
  model?: string | null;
  thinking_level?: BotThinkingLevel | null;
  access_mode?: "everyone" | "roles";
  allowed_role_ids?: string[];
  editor_ids?: string[];
  slack_app_id?: string | null;
  slack_bot_user_id?: string | null;
  slack_bot_token?: string | null;
  slack_signing_secret?: string | null;
  enabled?: boolean;
}

export interface UpdateBotPayload {
  name?: string;
  description?: string | null;
  system_prompt?: string | null;
  model?: string | null;
  thinking_level?: BotThinkingLevel | null;
  access_mode?: "everyone" | "roles";
  allowed_role_ids?: string[];
  editor_ids?: string[];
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
    queryFn: ({ signal }) => api.get<DataEnvelope<Bot>>(`${base}/${id}`, undefined, signal),
    select: (body) => body.data,
  });
}

export async function createBot(qc: QueryClient, data: CreateBotPayload): Promise<Bot> {
  const res = await api.post<DataEnvelope<Bot>>(base, { data });
  await qc.invalidateQueries({ queryKey: botKeys.lists() });
  await qc.invalidateQueries({ queryKey: ["principals"] });
  return res.data;
}

export async function updateBot(qc: QueryClient, id: string, data: UpdateBotPayload): Promise<Bot> {
  const res = await api.patch<DataEnvelope<Bot>>(`${base}/${id}`, { data });
  qc.setQueryData(botKeys.detail(id), res);
  await qc.invalidateQueries({ queryKey: botKeys.lists() });
  await qc.invalidateQueries({ queryKey: ["principals"] });
  return res.data;
}

export async function deleteBot(qc: QueryClient, id: string): Promise<void> {
  await api.delete(`${base}/${id}`);
  qc.removeQueries({ queryKey: botKeys.detail(id) });
  await qc.invalidateQueries({ queryKey: botKeys.lists() });
  await qc.invalidateQueries({ queryKey: ["principals"] });
}
