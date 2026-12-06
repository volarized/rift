//! Decodes typed projection sets with the uniqueness required by their schemas, and describes
//! them as an optional list of enum values.

use std::collections::BTreeSet;
use std::fmt::Write as _;

use schemars::{JsonSchema, Schema, SchemaGenerator, json_schema};
use serde::{Deserialize, Deserializer, de};
use serde_json::Value;

/// Reads a list of distinct entries; `null` and an omitted list select none.
pub(crate) fn deserialize_set<'de, D, T>(deserializer: D) -> Result<BTreeSet<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de> + Ord,
{
    let entries = Option::<Vec<T>>::deserialize(deserializer)?.unwrap_or_default();
    let count = entries.len();
    let selected: BTreeSet<_> = entries.into_iter().collect();
    if selected.len() != count {
        return Err(de::Error::custom("projection entries must be distinct"));
    }
    Ok(selected)
}

/// Describes an optional set of `T` as `anyOf` a list of distinct `enum` values, or `null`.
/// Each value's own description follows the set's description, one line per value.
pub(crate) fn optional_set_schema<T: JsonSchema>(generator: &mut SchemaGenerator) -> Schema {
    let entry = T::json_schema(generator);
    let variants = entry
        .get("oneOf")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let values: Vec<Value> = variants
        .iter()
        .filter_map(|variant| variant.get("const").cloned())
        .collect();
    let mut description = entry
        .get("description")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    for variant in &variants {
        if let (Some(Value::String(value)), Some(Value::String(meaning))) =
            (variant.get("const"), variant.get("description"))
        {
            let _ = write!(description, "\n- `{value}`: {}", meaning.replace('\n', " "));
        }
    }
    json_schema!({
        "anyOf": [
            {
                "type": "array",
                "uniqueItems": true,
                "items": {"type": "string", "enum": values, "description": description}
            },
            {"type": "null"}
        ]
    })
}
