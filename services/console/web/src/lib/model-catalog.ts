import { useQuery } from "@tanstack/react-query";

import { api, type DataEnvelope } from "@/lib/api";

export interface CatalogReasoningLevel {
  id: string;
  displayName: string;
  aliases: string[];
  classifierDescription?: string;
}

export interface CatalogHarness {
  id: string;
  displayName: string;
  flagAliases: string[];
  runtime: string;
  warmPoolSupported: boolean;
  multiProvider: boolean;
  strategyChoice: boolean;
  strategyReasoning: boolean;
  reasoningLevels: string[];
}

export interface CatalogProvider {
  id: string;
  flagAliases: string[];
  impliedHarness: string;
  strategyChoice: boolean;
}

export interface CatalogModel {
  id: string;
  provider: string;
  displayName: string;
  primaryHarness: string;
  aliases: string[];
  flagShortcut: boolean;
  botRecommended: boolean;
  piSupported: boolean;
  strategyChoice: boolean;
  classifierDescription?: string;
  reasoningEfforts: string[];
}

export interface RuntimeModelCatalog {
  reasoningLevels: CatalogReasoningLevel[];
  harnesses: CatalogHarness[];
  providers: CatalogProvider[];
  models: CatalogModel[];
  enabledHarnesses?: string[];
}

export const modelCatalogKey = ["model_catalog"] as const;

export function useModelCatalog() {
  return useQuery({
    queryKey: modelCatalogKey,
    queryFn: ({ signal }) =>
      api.get<DataEnvelope<RuntimeModelCatalog>>("/api/v1/console/model_catalog", undefined, signal),
    select: (body) => body.data,
    staleTime: Infinity,
  });
}
