//! Validation and default-theme preparation for declarative Vega-Lite specs.

use serde::Deserialize;
use serde_json::{Map, Value, json};

pub const MAX_SPEC_BYTES: usize = 2 * 1024 * 1024;
pub const MAX_INLINE_VALUES: usize = 50_000;
pub const MAX_DIMENSION: f64 = 1_600.0;
pub const MIN_SCALE: f32 = 0.1;
pub const MAX_SCALE: f32 = 3.0;

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum OutputFormat {
    #[default]
    Png,
    Svg,
}

impl OutputFormat {
    pub fn content_type(self) -> &'static str {
        match self {
            Self::Png => "image/png",
            Self::Svg => "image/svg+xml; charset=utf-8",
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Png => "png",
            Self::Svg => "svg",
        }
    }
}

#[derive(Debug, Eq, PartialEq)]
pub struct SpecError(pub String);

impl std::fmt::Display for SpecError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for SpecError {}

pub fn validate_scale(scale: f32) -> Result<f32, SpecError> {
    if !scale.is_finite() || !(MIN_SCALE..=MAX_SCALE).contains(&scale) {
        return Err(SpecError(format!(
            "scale must be between {MIN_SCALE} and {MAX_SCALE}"
        )));
    }
    Ok(scale)
}

fn default_config() -> Map<String, Value> {
    match json!({
        "font": "Inter, 'IBM Plex Sans', 'Source Sans 3', 'DejaVu Sans', 'Liberation Sans', Arial, sans-serif",
        "background": "#F8F9FA",
        "view": {
            "continuousWidth": 800,
            "continuousHeight": 450,
            "stroke": null
        },
        "mark": {"color": "#0072B2"},
        "line": {"strokeWidth": 2},
        "point": {"filled": true, "size": 50},
        "axis": {
            "domainColor": "#9CA3AF",
            "domainWidth": 0.8,
            "gridColor": "#E5E7EB",
            "gridWidth": 0.6,
            "labelColor": "#4B5563",
            "labelFontSize": 9.5,
            "labelPadding": 6,
            "tickColor": "#9CA3AF",
            "tickWidth": 0.8,
            "titleColor": "#374151",
            "titleFontSize": 10.5,
            "titleFontWeight": "normal",
            "titlePadding": 10
        },
        "axisX": {"grid": false, "tickSize": 4, "ticks": true},
        "axisY": {"domain": true, "grid": true, "ticks": false},
        "legend": {
            "labelColor": "#4B5563",
            "labelFontSize": 9.5,
            "titleColor": "#374151",
            "titleFontSize": 10.5,
            "titleFontWeight": "normal"
        },
        "title": {
            "anchor": "start",
            "color": "#111827",
            "fontSize": 13,
            "fontWeight": 600,
            "offset": 12,
            "subtitleColor": "#4B5563",
            "subtitleFontSize": 10,
            "subtitleFontWeight": "normal",
            "subtitlePadding": 6
        },
        "range": {
            "category": [
                "#0072B2",
                "#D55E00",
                "#009E73",
                "#CC79A7",
                "#F0E442",
                "#56B4E9",
                "#E69F00",
                "#000000"
            ]
        }
    }) {
        Value::Object(map) => map,
        _ => unreachable!("default config is an object"),
    }
}

fn deep_merge(
    mut defaults: Map<String, Value>,
    overrides: &Map<String, Value>,
) -> Map<String, Value> {
    for (key, value) in overrides {
        match (defaults.get_mut(key), value) {
            (Some(Value::Object(default_obj)), Value::Object(override_obj)) => {
                let taken = std::mem::take(default_obj);
                *default_obj = deep_merge(taken, override_obj);
            }
            _ => {
                defaults.insert(key.clone(), value.clone());
            }
        }
    }
    defaults
}

fn is_spec_container(key: Option<&str>) -> bool {
    matches!(
        key,
        None | Some("concat" | "hconcat" | "layer" | "spec" | "vconcat")
    )
}

fn inspect_spec(value: &Value, key: Option<&str>) -> Result<usize, SpecError> {
    match value {
        Value::Object(map) => {
            if key == Some("data") && map.contains_key("url") {
                return Err(SpecError(
                    "External data URLs are not allowed; use inline data.values".to_owned(),
                ));
            }

            let is_spec = is_spec_container(key);
            let mut count = 0usize;

            if key == Some("datasets") {
                for dataset in map.values() {
                    if let Value::Array(rows) = dataset {
                        count = count.saturating_add(rows.len());
                    }
                }
            }

            for (child_key, child) in map {
                if is_spec
                    && matches!(child_key.as_str(), "width" | "height")
                    && let Some(dim) = child.as_f64()
                    && (!dim.is_finite() || dim <= 0.0 || dim > MAX_DIMENSION)
                {
                    return Err(SpecError(format!(
                        "{child_key} must be between 1 and {} pixels",
                        MAX_DIMENSION as u64
                    )));
                }
                if child_key == "values"
                    && let Value::Array(rows) = child
                {
                    count = count.saturating_add(rows.len());
                }
                count = count.saturating_add(inspect_spec(child, Some(child_key.as_str()))?);
            }
            Ok(count)
        }
        Value::Array(items) => {
            let mut count = 0usize;
            for item in items {
                count = count.saturating_add(inspect_spec(item, key)?);
            }
            Ok(count)
        }
        _ => Ok(0),
    }
}

pub fn prepare_spec(spec: Value) -> Result<Value, SpecError> {
    let mut map = match spec {
        Value::Object(map) => map,
        _ => return Err(SpecError("spec must be a JSON object".to_owned())),
    };

    let encoded_len = serde_json::to_vec(&map)
        .map_err(|err| {
            SpecError(format!(
                "spec must contain only JSON-compatible values: {err}"
            ))
        })?
        .len();
    if encoded_len > MAX_SPEC_BYTES {
        return Err(SpecError(format!(
            "spec exceeds the {MAX_SPEC_BYTES}-byte limit"
        )));
    }

    let as_value = Value::Object(map);
    let inline_values = inspect_spec(&as_value, None)?;
    if inline_values > MAX_INLINE_VALUES {
        return Err(SpecError(format!(
            "spec contains {inline_values} inline values; limit is {MAX_INLINE_VALUES}"
        )));
    }
    map = match as_value {
        Value::Object(map) => map,
        _ => unreachable!(),
    };

    map.entry("$schema".to_owned()).or_insert_with(|| {
        Value::String("https://vega.github.io/schema/vega-lite/v6.json".to_owned())
    });

    if map.contains_key("mark") || map.contains_key("layer") {
        map.entry("width".to_owned()).or_insert_with(|| json!(800));
        map.entry("height".to_owned()).or_insert_with(|| json!(450));
        map.entry("autosize".to_owned())
            .or_insert_with(|| json!({"type": "fit", "contains": "padding"}));
    }

    let merged_config = match map.get("config") {
        None => default_config(),
        Some(Value::Object(overrides)) => deep_merge(default_config(), overrides),
        Some(_) => return Err(SpecError("spec.config must be an object".to_owned())),
    };
    map.insert("config".to_owned(), Value::Object(merged_config));

    Ok(Value::Object(map))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_external_data_url() {
        let spec = json!({
            "data": {"url": "https://example.com/data.csv"},
            "mark": "bar"
        });
        let err = prepare_spec(spec).unwrap_err();
        assert!(err.0.contains("External data URLs are not allowed"));
    }

    #[test]
    fn rejects_oversized_dimensions() {
        let spec = json!({
            "data": {"values": [{"x": 1}]},
            "mark": "bar",
            "width": 2000
        });
        let err = prepare_spec(spec).unwrap_err();
        assert!(err.0.contains("width must be between"));
    }

    #[test]
    fn ignores_width_field_inside_data_rows() {
        let spec = json!({
            "data": {"values": [{"width": 2000, "count": 1}]},
            "mark": "bar"
        });
        assert!(prepare_spec(spec).is_ok());
    }

    #[test]
    fn rejects_too_many_named_dataset_rows() {
        let rows: Vec<Value> = (0..50_001).map(|_| json!({})).collect();
        let spec = json!({
            "datasets": {"points": rows},
            "data": {"name": "points"},
            "mark": "point"
        });
        let err = prepare_spec(spec).unwrap_err();
        assert!(err.0.contains("50001 inline values"));
    }

    #[test]
    fn merges_default_config_preserving_overrides() {
        let spec = json!({
            "data": {"values": [{"a": 1}]},
            "mark": "bar",
            "config": {
                "background": "#FFFFFF",
                "title": {"fontSize": 18}
            }
        });
        let prepared = prepare_spec(spec).unwrap();
        assert_eq!(prepared["width"], 800);
        assert_eq!(prepared["height"], 450);
        assert_eq!(prepared["config"]["background"], "#FFFFFF");
        assert_eq!(prepared["config"]["title"]["fontSize"], 18);
        assert_eq!(prepared["config"]["title"]["anchor"], "start");
        assert_eq!(prepared["config"]["mark"]["color"], "#0072B2");
    }

    #[test]
    fn validates_scale_bounds() {
        assert!(validate_scale(2.0).is_ok());
        assert!(validate_scale(0.05).is_err());
        assert!(validate_scale(3.5).is_err());
        assert!(validate_scale(f32::NAN).is_err());
    }
}
