//! Parsed TOML value replacements preserving unrelated source bytes.

use std::ops::Range;
use std::path::Path;

use rift_core::line::{LineEnding, lines_inclusive};
use rift_error::RiftError;
use toml_edit::{Document, InlineTable, Item, Key, TableLike, Value};

pub(super) fn set(
    path: &Path,
    raw: &str,
    keys: &[&str],
    value: Value,
) -> Result<String, RiftError> {
    let document = Document::parse(raw)
        .map_err(|error| super::invalid(path, &keys.join("."), &error.to_string()))?;
    let (range, replacement) = replacement(path, &document, keys, value)?;
    let mut rendered = raw.to_owned();
    rendered.replace_range(range, &replacement);
    Ok(rendered)
}

pub(super) fn lookup<'a>(document: &'a Document<&str>, keys: &[&str]) -> Option<&'a Item> {
    let mut table = document.as_table() as &dyn TableLike;
    for (index, key) in keys.iter().enumerate() {
        let item = table.get(key)?;
        if index + 1 == keys.len() {
            return Some(item);
        }
        table = item.as_table_like()?;
    }
    None
}

/// Whether `raw` already holds `value` at `keys`, whatever its TOML spelling, so that setting it
/// would change nothing. A document that does not parse holds nothing.
pub(super) fn holds(raw: &str, keys: &[&str], value: &Value) -> bool {
    Document::parse(raw)
        .ok()
        .and_then(|document| lookup(&document, keys).map(|item| same_item(item, value)))
        .unwrap_or(false)
}

fn same_item(item: &Item, value: &Value) -> bool {
    match (item, value) {
        (Item::Value(held), _) => same(held, value),
        (Item::Table(table), Value::InlineTable(given)) => same_table(table, given),
        (Item::ArrayOfTables(tables), Value::Array(given)) => {
            tables.len() == given.len()
                && tables.iter().zip(given.iter()).all(|(table, value)| {
                    value
                        .as_inline_table()
                        .is_some_and(|given| same_table(table, given))
                })
        }
        _ => false,
    }
}

fn same(held: &Value, given: &Value) -> bool {
    match (held, given) {
        (Value::String(held), Value::String(given)) => held.value() == given.value(),
        (Value::Integer(held), Value::Integer(given)) => held.value() == given.value(),
        (Value::Float(held), Value::Float(given)) => {
            held.value().to_bits() == given.value().to_bits()
        }
        (Value::Boolean(held), Value::Boolean(given)) => held.value() == given.value(),
        (Value::Datetime(held), Value::Datetime(given)) => held.value() == given.value(),
        (Value::Array(held), Value::Array(given)) => {
            held.len() == given.len()
                && held
                    .iter()
                    .zip(given.iter())
                    .all(|(held, given)| same(held, given))
        }
        (Value::InlineTable(held), Value::InlineTable(given)) => same_table(held, given),
        _ => false,
    }
}

/// Equal keys with equal values, in any order.
fn same_table(held: &dyn TableLike, given: &InlineTable) -> bool {
    held.len() == given.len()
        && held
            .iter()
            .filter(|(_, item)| !item.is_none())
            .all(|(key, item)| given.get(key).is_some_and(|value| same_item(item, value)))
}

fn replacement(
    path: &Path,
    document: &Document<&str>,
    keys: &[&str],
    mut value: Value,
) -> Result<(Range<usize>, String), RiftError> {
    value.decor_mut().clear();
    let replacement = value.to_string();
    let mut table = document.as_table() as &dyn TableLike;
    let mut parent = None;
    for (index, key) in keys.iter().enumerate() {
        let Some(item) = table.get(key) else {
            return insert(path, document.raw(), parent, keys, index, &replacement);
        };
        if index + 1 == keys.len() {
            let range = item.as_value().and_then(Value::span).ok_or_else(|| {
                super::invalid(
                    path,
                    &keys.join("."),
                    "configuration target must be a value",
                )
            })?;
            return Ok((range, replacement));
        }
        table = item.as_table_like().ok_or_else(|| {
            super::invalid(
                path,
                &keys.join("."),
                "configuration key must contain a table",
            )
        })?;
        parent = Some(item);
    }
    unreachable!("configuration edits always carry at least one key")
}

fn insert(
    path: &Path,
    raw: &str,
    parent: Option<&Item>,
    keys: &[&str],
    missing: usize,
    value: &str,
) -> Result<(Range<usize>, String), RiftError> {
    match parent {
        Some(Item::Value(Value::InlineTable(table))) => {
            let range = table.span().ok_or_else(|| {
                super::invalid(
                    path,
                    &keys.join("."),
                    "configuration inline table has no parsed span",
                )
            })?;
            let position = range.start + 1;
            let separator = if table.is_empty() { "" } else { "," };
            let spacing = if raw
                .as_bytes()
                .get(position)
                .is_some_and(u8::is_ascii_whitespace)
            {
                ""
            } else {
                " "
            };
            Ok((
                position..position,
                format!(
                    " {} = {value}{separator}{spacing}",
                    key_path(&keys[missing..])
                ),
            ))
        }
        Some(Item::Table(table)) if table.is_dotted() => Ok((
            0..0,
            format!("{} = {value}{}", key_path(keys), super::line_ending(raw)),
        )),
        Some(Item::Table(table)) if !table.is_implicit() && missing + 1 == keys.len() => {
            let header = table.span().ok_or_else(|| {
                super::invalid(
                    path,
                    &keys.join("."),
                    "configuration table has no parsed span",
                )
            })?;
            let line = lines_inclusive(&raw[header.start..])
                .next()
                .unwrap_or_default();
            let position = header.start + line.len();
            let ending = super::line_ending(raw);
            let prefix = if LineEnding::of(line).is_some() {
                ""
            } else {
                ending
            };
            Ok((
                position..position,
                format!("{prefix}{} = {value}{ending}", key_path(&keys[missing..])),
            ))
        }
        _ => Ok(append(raw, keys, value)),
    }
}

fn append(raw: &str, keys: &[&str], value: &str) -> (Range<usize>, String) {
    let ending = super::line_ending(raw);
    let prefix = if raw.is_empty() || LineEnding::of(raw).is_some() {
        ""
    } else {
        ending
    };
    let (key, table) = keys
        .split_last()
        .unwrap_or_else(|| unreachable!("edits carry keys"));
    let header = if table.is_empty() {
        String::new()
    } else {
        format!("[{}]{ending}", key_path(table))
    };
    (
        raw.len()..raw.len(),
        format!("{prefix}{header}{} = {value}{ending}", Key::new(*key)),
    )
}

fn key_path(keys: &[&str]) -> String {
    keys.iter()
        .map(|key| Key::new(*key).to_string())
        .collect::<Vec<_>>()
        .join(".")
}

#[cfg(test)]
mod tests {
    use std::fs;

    use toml_edit::Value;

    use super::holds;
    use crate::config::{Target, Write, set};

    fn value(text: &str) -> Value {
        text.parse().expect("test values are TOML")
    }

    #[test]
    fn test_equal_values_are_held_whatever_their_spelling() {
        let raw = "[server] # bounds\nworkspaces = 0x13\nname = 'agent-a'\n[source]\nexclude = [ \"target/**\" ]\n[telemetry]\ndisabled = true\n[projects.web]\npath = \"web\"\n";
        for (keys, given) in [
            (&["server", "workspaces"][..], "19"),
            (&["server", "name"], "\"agent-a\""),
            (&["source", "exclude"], "[\"target/**\"]"),
            (&["telemetry"], "{ disabled = true }"),
            (&["projects"], "{ web = { path = 'web' } }"),
        ] {
            assert!(holds(raw, keys, &value(given)), "{keys:?} = {given}");
        }
        for (keys, given) in [
            (&["server", "workspaces"][..], "20"),
            (&["server", "workspaces"], "19.0"),
            (&["server", "port"], "19"),
            (&["source", "exclude"], "[\"target/**\", \"dist/**\"]"),
            (&["telemetry"], "{ disabled = true, extra = 1 }"),
        ] {
            assert!(!holds(raw, keys, &value(given)), "{keys:?} = {given}");
        }
        assert!(!holds("[broken", &["server", "workspaces"], &value("19")));
    }

    #[test]
    fn test_an_equal_value_leaves_the_file_bytes_unchanged()
    -> Result<(), Box<dyn std::error::Error>> {
        let folder = tempfile::tempdir()?;
        let path = folder.path().join("config.toml");
        let original = "# kept as written\r\ntelemetry = {disabled=true}   # spacing\r\n";
        fs::write(&path, original)?;
        let keys = ["telemetry".to_owned(), "disabled".to_owned()];
        let mut writes = 0;
        let outcome = set(
            &path,
            &keys,
            Value::from(true),
            Target::User,
            &mut || writes += 1,
            &mut |_| Ok(()),
        )?;
        assert_eq!(outcome, Write::Unchanged);
        assert_eq!(writes, 0);
        assert_eq!(fs::read(&path)?, original.as_bytes());
        assert_eq!(
            set(
                &path,
                &keys,
                Value::from(false),
                Target::User,
                &mut || writes += 1,
                &mut |_| Ok(()),
            )?,
            Write::Written
        );
        assert_eq!(writes, 1);
        assert_ne!(fs::read(&path)?, original.as_bytes());
        Ok(())
    }
}
