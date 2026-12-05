use std::collections::{BTreeMap, HashMap};
use std::sync::OnceLock;

use serde::{Deserialize, Serialize};
use serde_json::Value;

const CATALOG_JSON: &str = include_str!("../../../harness/catalog.json");

static CATALOG: OnceLock<ModelCatalog> = OnceLock::new();

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReasoningLevelSpec {
    pub id: String,
    pub display_name: String,
    #[serde(default)]
    pub aliases: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub classifier_description: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HarnessSpec {
    pub id: String,
    pub display_name: String,
    #[serde(default)]
    pub flag_aliases: Vec<String>,
    pub runtime: String,
    #[serde(default)]
    pub warm_pool_supported: bool,
    #[serde(default)]
    pub multi_provider: bool,
    #[serde(default)]
    pub strategy_choice: bool,
    #[serde(default)]
    pub strategy_reasoning: bool,
    #[serde(default)]
    pub reasoning_levels: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub reasoning_wire_map: BTreeMap<String, String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderSpec {
    pub id: String,
    #[serde(default)]
    pub flag_aliases: Vec<String>,
    pub implied_harness: String,
    #[serde(default)]
    pub strategy_choice: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PiExternalSpec {
    pub api: String,
    pub base_url: String,
    #[serde(default)]
    pub input: Vec<String>,
    pub context_window: u64,
    pub max_tokens: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelSpec {
    pub id: String,
    pub provider: String,
    pub display_name: String,
    pub primary_harness: String,
    #[serde(default)]
    pub aliases: Vec<String>,
    #[serde(default)]
    pub flag_shortcut: bool,
    #[serde(default)]
    pub bot_recommended: bool,
    #[serde(default)]
    pub pi_supported: bool,
    #[serde(default)]
    pub strategy_choice: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub classifier_description: Option<String>,
    #[serde(default)]
    pub reasoning_efforts: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pi_external: Option<PiExternalSpec>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelCatalog {
    pub reasoning_levels: Vec<ReasoningLevelSpec>,
    pub harnesses: Vec<HarnessSpec>,
    pub providers: Vec<ProviderSpec>,
    pub models: Vec<ModelSpec>,
}

/// Runtime catalog returned by `GET /api/v1/console/model-catalog`.
/// Combines the built-in `harness/catalog.json` with any deployment-level
/// `CODEX_CUSTOM_PROVIDERS` and `enabled_harnesses` filter.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RuntimeModelCatalog {
    pub reasoning_levels: Vec<ReasoningLevelSpec>,
    pub harnesses: Vec<HarnessSpec>,
    pub providers: Vec<ProviderSpec>,
    pub models: Vec<ModelSpec>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enabled_harnesses: Option<Vec<String>>,
}

/// Returns the embedded, parsed built-in model catalog.
pub fn catalog() -> &'static ModelCatalog {
    CATALOG.get_or_init(|| {
        serde_json::from_str(CATALOG_JSON)
            .expect("embedded harness/catalog.json must be valid JSON")
    })
}

impl ModelCatalog {
    pub fn harness(&self, id: &str) -> Option<&HarnessSpec> {
        let key = id.trim();
        self.harnesses
            .iter()
            .find(|h| h.id.eq_ignore_ascii_case(key))
    }

    pub fn is_valid_harness(&self, id: &str) -> bool {
        self.harness(id).is_some()
    }

    pub fn is_valid_reasoning_level(&self, level: &str) -> bool {
        let key = level.trim();
        self.reasoning_levels
            .iter()
            .any(|r| r.id.eq_ignore_ascii_case(key))
    }

    /// Resolves a canonical reasoning level (or alias) to the wire value
    /// accepted by `harness_id`, or `None` if unsupported.
    pub fn wire_reasoning_for_harness(&self, harness_id: &str, requested: &str) -> Option<&str> {
        let harness = self.harness(harness_id)?;
        let normalized = requested.trim().to_ascii_lowercase();
        if normalized.is_empty() {
            return None;
        }
        // Check if requested matches a canonical id, an alias, or an already-mapped wire value.
        let canonical = self
            .reasoning_levels
            .iter()
            .find(|r| r.id == normalized || r.aliases.iter().any(|alias| alias == &normalized))
            .map(|r| r.id.as_str())
            .or_else(|| {
                harness
                    .reasoning_wire_map
                    .iter()
                    .find_map(|(canon, wire)| (wire == &normalized).then_some(canon.as_str()))
            })?;

        if !harness.reasoning_levels.iter().any(|l| l == canonical) {
            return None;
        }
        if let Some(wire) = harness.reasoning_wire_map.get(canonical) {
            return Some(wire.as_str());
        }
        harness
            .reasoning_levels
            .iter()
            .find(|l| l.as_str() == canonical)
            .map(String::as_str)
    }

    /// Models supported on Pi (and OMP), as `(provider, model_id)` pairs.
    pub fn pi_models(&self) -> impl Iterator<Item = (&str, &str)> {
        self.models
            .iter()
            .filter(|m| m.pi_supported)
            .map(|m| (m.provider.as_str(), m.id.as_str()))
    }

    /// Build a runtime catalog merged with optional `CODEX_CUSTOM_PROVIDERS` JSON
    /// and an optional list of enabled harness IDs.
    pub fn with_runtime_overlay(
        &self,
        custom_providers_json: Option<&str>,
        enabled_harnesses: Option<Vec<String>>,
    ) -> RuntimeModelCatalog {
        let mut providers = self.providers.clone();
        let mut models = self.models.clone();

        if let Some(raw) = custom_providers_json
            .map(str::trim)
            .filter(|s| !s.is_empty())
            && let Ok(Value::Object(map)) = serde_json::from_str::<Value>(raw)
        {
            let mut existing_providers: HashMap<String, usize> = providers
                .iter()
                .enumerate()
                .map(|(i, p)| (p.id.clone(), i))
                .collect();
            let mut existing_models: HashMap<(String, String), usize> = models
                .iter()
                .enumerate()
                .map(|(i, m)| ((m.provider.clone(), m.id.clone()), i))
                .collect();

            for (provider_id, provider_cfg) in map {
                let Some(cfg) = provider_cfg.as_object() else {
                    continue;
                };
                if !existing_providers.contains_key(&provider_id) {
                    existing_providers.insert(provider_id.clone(), providers.len());
                    providers.push(ProviderSpec {
                        id: provider_id.clone(),
                        flag_aliases: Vec::new(),
                        implied_harness: "codex".to_owned(),
                        strategy_choice: true,
                    });
                }
                let Some(model_map) = cfg.get("models").and_then(Value::as_object) else {
                    continue;
                };
                for (model_id, model_val) in model_map {
                    let Some(m) = model_val.as_object() else {
                        continue;
                    };
                    let display_name = m
                        .get("displayName")
                        .and_then(Value::as_str)
                        .unwrap_or(model_id)
                        .to_owned();
                    let aliases = string_list(m.get("aliases"));
                    let reasoning_efforts = string_list(m.get("reasoningEfforts"));
                    let classifier_description = m
                        .get("description")
                        .and_then(Value::as_str)
                        .map(str::to_owned);
                    let spec = ModelSpec {
                        id: model_id.clone(),
                        provider: provider_id.clone(),
                        display_name,
                        primary_harness: "codex".to_owned(),
                        aliases,
                        flag_shortcut: false,
                        bot_recommended: true,
                        pi_supported: false,
                        strategy_choice: true,
                        classifier_description,
                        reasoning_efforts,
                        pi_external: None,
                    };
                    let key = (provider_id.clone(), model_id.clone());
                    if let Some(&idx) = existing_models.get(&key) {
                        models[idx] = spec;
                    } else {
                        existing_models.insert(key, models.len());
                        models.push(spec);
                    }
                }
            }
        }

        let harnesses = match &enabled_harnesses {
            Some(enabled) => self
                .harnesses
                .iter()
                .filter(|h| enabled.iter().any(|e| e.eq_ignore_ascii_case(&h.id)))
                .cloned()
                .collect(),
            None => self.harnesses.clone(),
        };

        RuntimeModelCatalog {
            reasoning_levels: self.reasoning_levels.clone(),
            harnesses,
            providers,
            models,
            enabled_harnesses,
        }
    }
}

fn string_list(value: Option<&Value>) -> Vec<String> {
    value
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::path::Path;
    use std::str::FromStr;

    use crate::HarnessType;

    use super::catalog;

    #[test]
    fn catalog_harnesses_match_harness_type_enum() {
        let cat = catalog();
        assert!(!cat.harnesses.is_empty());
        for harness in &cat.harnesses {
            let parsed = HarnessType::from_str(&harness.id).unwrap_or_else(|e| {
                panic!("catalog harness {:?} not in HarnessType: {e}", harness.id)
            });
            assert_eq!(parsed.as_ref(), harness.id);
        }
        // Every known HarnessType variant must be present in catalog.
        for variant in [
            HarnessType::Codex,
            HarnessType::Amp,
            HarnessType::ClaudeCode,
            HarnessType::Nanocode,
            HarnessType::Hermes,
            HarnessType::Pi,
            HarnessType::Omp,
        ] {
            assert!(
                cat.is_valid_harness(variant.as_ref()),
                "HarnessType::{variant:?} missing from harness/catalog.json"
            );
        }
    }

    #[test]
    fn catalog_reasoning_and_warm_pool_harnesses_match_helm_values_schema() {
        let schema_path =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../contrib/chart/values.schema.json");
        let schema: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(&schema_path).expect("read values.schema.json"),
        )
        .expect("parse values.schema.json");

        let cat = catalog();
        let catalog_levels: BTreeSet<&str> =
            cat.reasoning_levels.iter().map(|r| r.id.as_str()).collect();

        let schema_levels_path = &schema["properties"]["codex"]["properties"]["customProviders"]["additionalProperties"]
            ["properties"]["models"]["additionalProperties"]["properties"];
        for field in ["reasoningEfforts", "defaultReasoning", "reasoningAliases"] {
            let enum_val = match field {
                "reasoningEfforts" => &schema_levels_path[field]["items"]["enum"],
                "defaultReasoning" => &schema_levels_path[field]["enum"],
                "reasoningAliases" => &schema_levels_path[field]["additionalProperties"]["enum"],
                _ => unreachable!(),
            };
            let schema_set: BTreeSet<&str> = enum_val
                .as_array()
                .unwrap_or_else(|| panic!("missing enum for {field}"))
                .iter()
                .map(|v| v.as_str().unwrap())
                .collect();
            assert_eq!(
                schema_set, catalog_levels,
                "values.schema.json {field} drifted from harness/catalog.json"
            );
        }

        let warm_pool_enum: BTreeSet<&str> =
            schema["properties"]["apiRs"]["properties"]["sandboxWarmPools"]["items"]["properties"]
                ["harness"]["enum"]
                .as_array()
                .expect("sandboxWarmPools harness enum")
                .iter()
                .map(|v| v.as_str().unwrap())
                .collect();
        let catalog_warm_pool: BTreeSet<&str> = cat
            .harnesses
            .iter()
            .filter(|h| h.warm_pool_supported)
            .map(|h| h.id.as_str())
            .collect();
        assert_eq!(
            warm_pool_enum, catalog_warm_pool,
            "values.schema.json sandboxWarmPools.harness drifted from harness/catalog.json"
        );
    }

    #[test]
    fn wire_reasoning_for_harness_respects_levels_and_wire_map() {
        let cat = catalog();
        assert_eq!(
            cat.wire_reasoning_for_harness("claudecode", " High "),
            Some("high")
        );
        assert_eq!(
            cat.wire_reasoning_for_harness("claudecode", "max"),
            Some("max")
        );
        assert_eq!(
            cat.wire_reasoning_for_harness("claudecode", "minimal"),
            None
        );
        assert_eq!(cat.wire_reasoning_for_harness("claudecode", "ultra"), None);

        assert_eq!(cat.wire_reasoning_for_harness("pi", "none"), Some("off"));
        assert_eq!(cat.wire_reasoning_for_harness("pi", "off"), Some("off"));
        assert_eq!(cat.wire_reasoning_for_harness("pi", "xhigh"), Some("xhigh"));
        assert_eq!(cat.wire_reasoning_for_harness("pi", "ultra"), None);

        assert_eq!(
            cat.wire_reasoning_for_harness("codex", "ultra"),
            Some("ultra")
        );
        assert_eq!(cat.wire_reasoning_for_harness("amp", "high"), None);
    }

    #[test]
    fn runtime_overlay_merges_custom_providers_and_enabled_harnesses() {
        let cat = catalog();
        let custom = r#"{
            "acme": {
                "name": "Acme",
                "models": {
                    "acme-1": {
                        "displayName": "Acme 1",
                        "aliases": ["acme"],
                        "reasoningEfforts": ["low", "high"]
                    }
                }
            }
        }"#;
        let runtime = cat.with_runtime_overlay(
            Some(custom),
            Some(vec!["codex".to_owned(), "claudecode".to_owned()]),
        );
        assert_eq!(runtime.harnesses.len(), 2);
        assert!(runtime.providers.iter().any(|p| p.id == "acme"));
        assert!(
            runtime
                .models
                .iter()
                .any(|m| m.id == "acme-1" && m.provider == "acme")
        );
    }
}
