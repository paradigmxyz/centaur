//! Convert Postgres `PgRow` values into JSON for HTTP responses.

use base64::Engine as _;
use chrono::{DateTime, NaiveDate, NaiveDateTime, NaiveTime, Utc};
use serde_json::{Map, Number, Value};
use sqlx::{
    Column, Row, TypeInfo, ValueRef,
    postgres::{PgRow, PgValueFormat},
};
use uuid::Uuid;

/// Column metadata returned alongside query rows.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct ColumnMeta {
    pub name: String,
    #[serde(rename = "type")]
    pub type_name: String,
}

/// Extract column metadata and deduplicated JSON keys for a result row.
///
/// Duplicate column names (for example `SELECT 1, 2`, where both columns are
/// named `?column?`) receive `_2`, `_3`, ... suffixes so every column survives
/// in the row JSON object.
pub fn extract_columns(row: &PgRow) -> (Vec<ColumnMeta>, Vec<String>) {
    let mut metas = Vec::with_capacity(row.len());
    let mut keys = Vec::with_capacity(row.len());
    let mut seen: std::collections::HashMap<String, usize> = std::collections::HashMap::new();

    for col in row.columns() {
        let raw_name = col.name().to_owned();
        let type_name = col.type_info().name().to_owned();
        let count = seen.entry(raw_name.clone()).or_insert(0);
        *count += 1;
        let key = if *count == 1 {
            raw_name.clone()
        } else {
            format!("{raw_name}_{count}")
        };
        metas.push(ColumnMeta {
            name: key.clone(),
            type_name,
        });
        keys.push(key);
    }

    (metas, keys)
}

/// Error returned when a single cell exceeds the gateway's byte budget.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CellTooLarge;

/// Convert a single Postgres row into a JSON object keyed by `keys`, rejecting
/// any cell whose raw payload exceeds `max_cell_bytes`.
pub fn row_to_json(
    row: &PgRow,
    keys: &[String],
    max_cell_bytes: usize,
) -> Result<Value, CellTooLarge> {
    let mut obj = Map::with_capacity(keys.len());
    for (i, key) in keys.iter().enumerate() {
        obj.insert(key.clone(), cell_to_json(row, i, max_cell_bytes)?);
    }
    Ok(Value::Object(obj))
}

fn cell_to_json(row: &PgRow, index: usize, max_cell_bytes: usize) -> Result<Value, CellTooLarge> {
    let Ok(raw) = row.try_get_raw(index) else {
        return Ok(Value::Null);
    };
    if raw.is_null() {
        return Ok(Value::Null);
    }
    if let Ok(bytes) = raw.as_bytes()
        && bytes.len() > max_cell_bytes
    {
        return Err(CellTooLarge);
    }

    let type_name = row.column(index).type_info().name();

    if raw.format() == PgValueFormat::Text {
        return Ok(match raw.as_str() {
            Ok(text) => parse_text_value(type_name, text),
            Err(_) => Value::Null,
        });
    }

    Ok(match type_name {
        "BOOL" => row
            .try_get::<bool, _>(index)
            .map(Value::Bool)
            .unwrap_or(Value::Null),
        "INT2" => row
            .try_get::<i16, _>(index)
            .map(|v| Value::Number(v.into()))
            .unwrap_or(Value::Null),
        "INT4" => row
            .try_get::<i32, _>(index)
            .map(|v| Value::Number(v.into()))
            .unwrap_or(Value::Null),
        "INT8" => row
            .try_get::<i64, _>(index)
            .map(|v| Value::Number(v.into()))
            .unwrap_or(Value::Null),
        "OID" => row
            .try_get::<sqlx::postgres::types::Oid, _>(index)
            .map(|v| Value::Number(v.0.into()))
            .unwrap_or(Value::Null),
        "FLOAT4" => row
            .try_get::<f32, _>(index)
            .map(|v| float_to_json(f64::from(v)))
            .unwrap_or(Value::Null),
        "FLOAT8" => row
            .try_get::<f64, _>(index)
            .map(float_to_json)
            .unwrap_or(Value::Null),
        "TEXT" | "VARCHAR" | "BPCHAR" | "NAME" | "CITEXT" | "CHAR" | "UNKNOWN" => row
            .try_get::<String, _>(index)
            .map(Value::String)
            .unwrap_or(Value::Null),
        "JSON" | "JSONB" => row.try_get::<Value, _>(index).unwrap_or(Value::Null),
        "UUID" => raw
            .as_bytes()
            .ok()
            .and_then(|bytes| Uuid::from_slice(bytes).ok())
            .map(|id| Value::String(id.to_string()))
            .unwrap_or(Value::Null),
        "NUMERIC" => raw
            .as_bytes()
            .ok()
            .and_then(decode_pg_numeric)
            .map(Value::String)
            .unwrap_or(Value::Null),
        "TIMESTAMPTZ" => row
            .try_get::<DateTime<Utc>, _>(index)
            .map(|dt| Value::String(dt.to_rfc3339()))
            .unwrap_or(Value::Null),
        "TIMESTAMP" => row
            .try_get::<NaiveDateTime, _>(index)
            .map(|dt| Value::String(dt.format("%Y-%m-%dT%H:%M:%S%.f").to_string()))
            .unwrap_or(Value::Null),
        "DATE" => row
            .try_get::<NaiveDate, _>(index)
            .map(|d| Value::String(d.to_string()))
            .unwrap_or(Value::Null),
        "TIME" => row
            .try_get::<NaiveTime, _>(index)
            .map(|t| Value::String(t.to_string()))
            .unwrap_or(Value::Null),
        "BYTEA" => row
            .try_get::<Vec<u8>, _>(index)
            .map(|bytes| Value::String(base64::engine::general_purpose::STANDARD.encode(bytes)))
            .unwrap_or(Value::Null),
        "BOOL[]" => row
            .try_get::<Vec<Option<bool>>, _>(index)
            .map(|arr| {
                Value::Array(
                    arr.into_iter()
                        .map(|v| v.map(Value::Bool).unwrap_or(Value::Null))
                        .collect(),
                )
            })
            .unwrap_or(Value::Null),
        "INT2[]" => row
            .try_get::<Vec<Option<i16>>, _>(index)
            .map(|arr| {
                Value::Array(
                    arr.into_iter()
                        .map(|v| v.map(|n| Value::Number(n.into())).unwrap_or(Value::Null))
                        .collect(),
                )
            })
            .unwrap_or(Value::Null),
        "INT4[]" => row
            .try_get::<Vec<Option<i32>>, _>(index)
            .map(|arr| {
                Value::Array(
                    arr.into_iter()
                        .map(|v| v.map(|n| Value::Number(n.into())).unwrap_or(Value::Null))
                        .collect(),
                )
            })
            .unwrap_or(Value::Null),
        "INT8[]" => row
            .try_get::<Vec<Option<i64>>, _>(index)
            .map(|arr| {
                Value::Array(
                    arr.into_iter()
                        .map(|v| v.map(|n| Value::Number(n.into())).unwrap_or(Value::Null))
                        .collect(),
                )
            })
            .unwrap_or(Value::Null),
        "FLOAT4[]" => row
            .try_get::<Vec<Option<f32>>, _>(index)
            .map(|arr| {
                Value::Array(
                    arr.into_iter()
                        .map(|v| {
                            v.map(|n| float_to_json(f64::from(n)))
                                .unwrap_or(Value::Null)
                        })
                        .collect(),
                )
            })
            .unwrap_or(Value::Null),
        "FLOAT8[]" => row
            .try_get::<Vec<Option<f64>>, _>(index)
            .map(|arr| {
                Value::Array(
                    arr.into_iter()
                        .map(|v| v.map(float_to_json).unwrap_or(Value::Null))
                        .collect(),
                )
            })
            .unwrap_or(Value::Null),
        "TEXT[]" | "VARCHAR[]" | "BPCHAR[]" | "NAME[]" => row
            .try_get::<Vec<Option<String>>, _>(index)
            .map(|arr| {
                Value::Array(
                    arr.into_iter()
                        .map(|v| v.map(Value::String).unwrap_or(Value::Null))
                        .collect(),
                )
            })
            .unwrap_or(Value::Null),
        "JSON[]" | "JSONB[]" => row
            .try_get::<Vec<Option<Value>>, _>(index)
            .map(|arr| Value::Array(arr.into_iter().map(|v| v.unwrap_or(Value::Null)).collect()))
            .unwrap_or(Value::Null),
        _ => match raw.as_bytes() {
            Ok(bytes) => match std::str::from_utf8(bytes) {
                Ok(text) => Value::String(text.to_owned()),
                Err(_) => Value::String(base64::engine::general_purpose::STANDARD.encode(bytes)),
            },
            Err(_) => Value::Null,
        },
    })
}

fn float_to_json(v: f64) -> Value {
    Number::from_f64(v)
        .map(Value::Number)
        .unwrap_or_else(|| Value::String(v.to_string()))
}

fn parse_text_value(type_name: &str, text: &str) -> Value {
    match type_name {
        "BOOL" => match text {
            "t" | "true" => Value::Bool(true),
            "f" | "false" => Value::Bool(false),
            _ => Value::String(text.to_owned()),
        },
        "INT2" | "INT4" | "INT8" | "OID" => text
            .parse::<i64>()
            .map(|n| Value::Number(n.into()))
            .unwrap_or_else(|_| Value::String(text.to_owned())),
        "FLOAT4" | "FLOAT8" => text
            .parse::<f64>()
            .map(float_to_json)
            .unwrap_or_else(|_| Value::String(text.to_owned())),
        "JSON" | "JSONB" => {
            serde_json::from_str(text).unwrap_or_else(|_| Value::String(text.to_owned()))
        }
        _ => Value::String(text.to_owned()),
    }
}

/// Decode Postgres binary `NUMERIC` wire format into an exact decimal string.
///
/// Format: `ndigits: u16`, `weight: i16`, `sign: u16`, `dscale: u16`, followed
/// by `ndigits` base-10000 `u16` digits.
pub(crate) fn decode_pg_numeric(bytes: &[u8]) -> Option<String> {
    if bytes.len() < 8 {
        return None;
    }
    let ndigits = u16::from_be_bytes([bytes[0], bytes[1]]) as usize;
    let weight = i16::from_be_bytes([bytes[2], bytes[3]]) as i32;
    let sign = u16::from_be_bytes([bytes[4], bytes[5]]);
    let dscale = u16::from_be_bytes([bytes[6], bytes[7]]) as usize;

    match sign {
        0xC000 => return Some("NaN".to_owned()),
        0xD000 => return Some("Infinity".to_owned()),
        0xF000 => return Some("-Infinity".to_owned()),
        0x0000 | 0x4000 => {}
        _ => return None,
    }

    if bytes.len() != 8 + ndigits * 2 {
        return None;
    }

    let mut digits = Vec::with_capacity(ndigits);
    let (chunks, _) = bytes[8..].as_chunks::<2>();
    for &chunk in chunks {
        digits.push(u16::from_be_bytes(chunk));
    }

    let negative = sign == 0x4000;
    let mut out = String::new();
    if negative && ndigits > 0 {
        out.push('-');
    }

    if ndigits == 0 {
        out.push('0');
        if dscale > 0 {
            out.push('.');
            for _ in 0..dscale {
                out.push('0');
            }
        }
        return Some(out);
    }

    // Integer part: base-10000 groups from index 0..=weight.
    if weight < 0 {
        out.push('0');
    } else {
        let int_groups = (weight + 1) as usize;
        for i in 0..int_groups {
            let group = digits.get(i).copied().unwrap_or(0);
            if i == 0 {
                out.push_str(&group.to_string());
            } else {
                out.push_str(&format!("{group:04}"));
            }
        }
    }

    // Fractional part: `dscale` decimal digits after the decimal point.
    if dscale > 0 {
        out.push('.');
        let mut frac = String::new();
        if weight < -1 {
            let leading_zero_groups = (-weight - 1) as usize;
            for _ in 0..leading_zero_groups {
                if frac.len() >= dscale {
                    break;
                }
                frac.push_str("0000");
            }
        }
        let frac_start = if weight < 0 { 0 } else { (weight + 1) as usize };
        for &group in digits.get(frac_start..).unwrap_or(&[]) {
            if frac.len() >= dscale {
                break;
            }
            frac.push_str(&format!("{group:04}"));
        }
        while frac.len() < dscale {
            frac.push('0');
        }
        frac.truncate(dscale);
        out.push_str(&frac);
    }

    Some(out)
}

#[cfg(test)]
mod tests {
    use super::decode_pg_numeric;

    fn encode_numeric(weight: i16, sign: u16, dscale: u16, digits: &[u16]) -> Vec<u8> {
        let mut buf = Vec::new();
        buf.extend_from_slice(&(digits.len() as u16).to_be_bytes());
        buf.extend_from_slice(&weight.to_be_bytes());
        buf.extend_from_slice(&sign.to_be_bytes());
        buf.extend_from_slice(&dscale.to_be_bytes());
        for d in digits {
            buf.extend_from_slice(&d.to_be_bytes());
        }
        buf
    }

    #[test]
    fn numeric_decodes_integers_decimals_negatives_and_specials() {
        // 0
        assert_eq!(
            decode_pg_numeric(&encode_numeric(0, 0x0000, 0, &[])),
            Some("0".into())
        );
        // 0.00
        assert_eq!(
            decode_pg_numeric(&encode_numeric(0, 0x0000, 2, &[])),
            Some("0.00".into())
        );
        // 12345.67 => groups [1, 2345, 6700], weight 1, dscale 2
        assert_eq!(
            decode_pg_numeric(&encode_numeric(1, 0x0000, 2, &[1, 2345, 6700])),
            Some("12345.67".into())
        );
        // -0.0000042 => weight -2 (1 leading 0000 group), group [420] -> "0420", dscale 7
        assert_eq!(
            decode_pg_numeric(&encode_numeric(-2, 0x4000, 7, &[420])),
            Some("-0.0000042".into())
        );
        // -0.042 => weight -1, group [420] -> "0420", dscale 3
        assert_eq!(
            decode_pg_numeric(&encode_numeric(-1, 0x4000, 3, &[420])),
            Some("-0.042".into())
        );
        // 100000000 => weight 2, group [1], dscale 0
        assert_eq!(
            decode_pg_numeric(&encode_numeric(2, 0x0000, 0, &[1])),
            Some("100000000".into())
        );
        // NaN / Infinity
        assert_eq!(
            decode_pg_numeric(&encode_numeric(0, 0xC000, 0, &[])),
            Some("NaN".into())
        );
        assert_eq!(
            decode_pg_numeric(&encode_numeric(0, 0xD000, 0, &[])),
            Some("Infinity".into())
        );
        assert_eq!(
            decode_pg_numeric(&encode_numeric(0, 0xF000, 0, &[])),
            Some("-Infinity".into())
        );
    }
}
