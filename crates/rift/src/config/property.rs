//! Property paths and values checked against the configuration schema.

use std::collections::BTreeSet;
use std::path::Path;

use rift_error::RiftError;
use rift_protocol::configuration::WorkspaceConfiguration;
use serde_json::Value as Schema;
use toml_edit::Value;

/// Top-level table the user configuration file holds.
const USER_TABLE: &str = "telemetry";

/// When a running server applies a property that `rift config set` writes.
///
/// Ordered from the least to the most demanding, so a key that names a whole table takes the
/// most demanding class of the properties inside it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Application {
    /// Read before every request: nothing to apply.
    EveryRequest,
    /// The running server takes it over from the `rift.toml` it follows; the index stays.
    ServerLive,
    /// The running server applies it and rebuilds the index.
    Live,
    /// `rift mcp` reads it when it starts: each agent reconnects its MCP client. A server
    /// restart does not apply it.
    ClientReconnect,
    /// The server reads it once, when it starts: a restart applies it.
    ServerStart,
}

/// How each property of `rift.toml` applies, by its leading keys; the longest matching row
/// decides. Every table of the file has a row.
///
/// The server-start rows are the server's own
/// [`SERVER_START_PROPERTIES`](rift_mcp::repository::SERVER_START_PROPERTIES), the properties
/// whose change in the main worktree restarts it.
const APPLICATIONS: &[(&[&str], Application)] = &[
    (&["server"], Application::ServerLive),
    (&["search"], Application::Live),
    (&["source"], Application::Live),
    (&["languages"], Application::Live),
    (&["lsp"], Application::Live),
    (&["documentation"], Application::Live),
    (&["dependencies"], Application::Live),
    (&["global"], Application::Live),
    (&["providers"], Application::Live),
    (&["execution"], Application::Live),
    (&["package"], Application::Live),
    (&["projects"], Application::ClientReconnect),
    (&["profiles"], Application::ClientReconnect),
    (&[USER_TABLE], Application::EveryRequest),
];

/// How the property at `keys` applies once written; every property of the user file is read
/// before each request.
///
/// A key outside every row takes the most demanding class, as a restart applies anything.
pub(super) fn application(keys: &[String], user: bool) -> Application {
    if user {
        return Application::EveryRequest;
    }
    let named = rows()
        .filter(|(row, _)| row.len() <= keys.len() && leads(row, keys))
        .max_by_key(|(row, _)| row.len())
        .map_or(Application::ServerStart, |(_, application)| application);
    let inside = rows()
        .filter(|(row, _)| row.len() > keys.len() && leads(row, keys))
        .map(|(_, application)| application)
        .max();
    inside.map_or(named, |inside| inside.max(named))
}

/// Every row of the property table: the server-start rows, then [`APPLICATIONS`].
fn rows() -> impl Iterator<Item = (&'static [&'static str], Application)> {
    rift_mcp::repository::SERVER_START_PROPERTIES
        .iter()
        .map(|row| (*row, Application::ServerStart))
        .chain(APPLICATIONS.iter().copied())
}

/// Whether the shorter of `row` and `keys` starts the longer one.
fn leads(row: &[&str], keys: &[String]) -> bool {
    row.iter().zip(keys).all(|(row, key)| row == key)
}

/// The keys of `property` and its value typed by the schema, or the refusal naming both.
pub(super) fn resolve(
    path: &Path,
    property: &str,
    argument: &str,
    user: bool,
) -> Result<(Vec<String>, Value), RiftError> {
    let schema = serde_json::to_value(schemars::schema_for!(WorkspaceConfiguration))
        .map_err(|error| super::invalid(path, property, &error.to_string()))?;
    let keys: Vec<String> = property.split('.').map(str::to_owned).collect();
    if keys.iter().any(String::is_empty) {
        return Err(super::invalid(
            path,
            property,
            "property path must be dot-separated keys, such as telemetry.disabled",
        ));
    }
    if user && keys[0] != USER_TABLE {
        return Err(super::invalid(
            path,
            property,
            "the user configuration holds only telemetry properties",
        ));
    }
    let mut node = &schema;
    for (index, key) in keys.iter().enumerate() {
        node = child(&schema, node, key).ok_or_else(|| {
            let known = known_keys(&schema, node);
            let parent = keys[..index].join(".");
            let detail = match nearest(key, &known) {
                Some(nearest) if parent.is_empty() => {
                    format!("unknown property; did you mean {nearest}?")
                }
                Some(nearest) => format!("unknown property; did you mean {parent}.{nearest}?"),
                None => "unknown property".to_owned(),
            };
            super::invalid(path, property, &detail)
        })?;
    }
    let expected = types(&schema, node);
    // Text stays text where the property takes it, unless it starts a list or a table of a
    // property that takes one as well.
    let text = expected.contains("string")
        && (expected.len() == 1 || !argument.trim_start().starts_with(['[', '{']));
    let value = if text {
        Value::from(argument)
    } else {
        argument.parse::<Value>().map_err(|_| {
            super::invalid(
                path,
                property,
                &format!(
                    "expected {}; given {argument:?} is not a TOML value",
                    describe(&expected)
                ),
            )
        })?
    };
    let given = kind(&value);
    let accepted = expected.is_empty()
        || expected.contains(given)
        || (given == "integer" && expected.contains("number"));
    if !accepted {
        return Err(super::invalid(
            path,
            property,
            &format!("expected {}; given {given} {argument}", describe(&expected)),
        ));
    }
    if let Some(text) = value.as_str() {
        let allowed = choices(&schema, node);
        if !allowed.is_empty() && !allowed.contains(text) {
            return Err(super::invalid(
                path,
                property,
                &format!(
                    "expected one of {}; given {text:?}",
                    allowed.into_iter().collect::<Vec<_>>().join(", ")
                ),
            ));
        }
    }
    Ok((keys, value))
}

/// Follows `$ref` links into the schema's definitions.
fn target<'a>(root: &'a Schema, mut node: &'a Schema) -> &'a Schema {
    while let Some(reference) = node.get("$ref").and_then(Schema::as_str) {
        let Some(next) = reference
            .strip_prefix("#/$defs/")
            .and_then(|name| root.get("$defs")?.get(name))
        else {
            break;
        };
        node = next;
    }
    node
}

/// The branches a value may match: the node itself, or each `anyOf`, `oneOf`, `allOf` member.
fn branches<'a>(root: &'a Schema, node: &'a Schema) -> Vec<&'a Schema> {
    let node = target(root, node);
    let mut found = vec![node];
    for combinator in ["anyOf", "oneOf", "allOf"] {
        if let Some(members) = node.get(combinator).and_then(Schema::as_array) {
            for member in members {
                found.extend(branches(root, member));
            }
        }
    }
    found
}

fn child<'a>(root: &'a Schema, node: &'a Schema, key: &str) -> Option<&'a Schema> {
    branches(root, node).into_iter().find_map(|branch| {
        branch
            .get("properties")
            .and_then(|properties| properties.get(key))
            .or_else(|| {
                branch
                    .get("additionalProperties")
                    .filter(|nested| nested.is_object())
            })
    })
}

fn known_keys(root: &Schema, node: &Schema) -> Vec<String> {
    branches(root, node)
        .into_iter()
        .filter_map(|branch| branch.get("properties")?.as_object())
        .flat_map(|properties| properties.keys().cloned())
        .collect()
}

/// JSON types the node accepts; empty when the schema leaves the type open.
fn types(root: &Schema, node: &Schema) -> BTreeSet<&'static str> {
    let mut found = BTreeSet::new();
    for branch in branches(root, node) {
        match branch.get("type") {
            Some(Schema::String(name)) => found.extend(json_type(name)),
            Some(Schema::Array(names)) => {
                found.extend(
                    names
                        .iter()
                        .filter_map(Schema::as_str)
                        .filter_map(json_type),
                );
            }
            _ => {}
        }
        for allowed in branch
            .get("enum")
            .and_then(Schema::as_array)
            .into_iter()
            .flatten()
            .chain(branch.get("const"))
        {
            found.extend(match allowed {
                Schema::String(_) => Some("string"),
                Schema::Bool(_) => Some("boolean"),
                Schema::Number(_) => Some("number"),
                _ => None,
            });
        }
    }
    found.remove("null");
    found
}

/// Allowed strings when every string the node accepts is enumerated.
fn choices(root: &Schema, node: &Schema) -> BTreeSet<String> {
    let mut allowed = BTreeSet::new();
    for branch in branches(root, node) {
        if branch.get("type").and_then(Schema::as_str) == Some("string")
            && branch.get("enum").is_none()
            && branch.get("const").is_none()
        {
            return BTreeSet::new();
        }
        for value in branch
            .get("enum")
            .and_then(Schema::as_array)
            .into_iter()
            .flatten()
            .chain(branch.get("const"))
        {
            if let Some(text) = value.as_str() {
                allowed.insert(text.to_owned());
            }
        }
    }
    allowed
}

fn json_type(name: &str) -> Option<&'static str> {
    [
        "string", "integer", "number", "boolean", "array", "object", "null",
    ]
    .into_iter()
    .find(|known| *known == name)
}

fn kind(value: &Value) -> &'static str {
    match value {
        Value::String(_) | Value::Datetime(_) => "string",
        Value::Integer(_) => "integer",
        Value::Float(_) => "number",
        Value::Boolean(_) => "boolean",
        Value::Array(_) => "array",
        Value::InlineTable(_) => "object",
    }
}

fn describe(expected: &BTreeSet<&'static str>) -> String {
    if expected.is_empty() {
        "a TOML value".to_owned()
    } else {
        expected.iter().copied().collect::<Vec<_>>().join(" or ")
    }
}

/// The known key closest to `key` by edit distance, when it is close enough to be a typo.
fn nearest(key: &str, known: &[String]) -> Option<String> {
    known
        .iter()
        .map(|candidate| (distance(key, candidate), candidate))
        .filter(|(distance, candidate)| *distance <= candidate.len().max(key.len()) / 2)
        .min()
        .map(|(_, candidate)| candidate.clone())
}

fn distance(left: &str, right: &str) -> usize {
    let right: Vec<char> = right.chars().collect();
    let mut row: Vec<usize> = (0..=right.len()).collect();
    for (index, left) in left.chars().enumerate() {
        let mut diagonal = row[0];
        row[0] = index + 1;
        for (column, right) in right.iter().enumerate() {
            let above = row[column + 1];
            row[column + 1] = (above + 1)
                .min(row[column] + 1)
                .min(diagonal + usize::from(left != *right));
            diagonal = above;
        }
    }
    row[right.len()]
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The class of `property`, a path the configuration schema holds.
    fn class(property: &str) -> Application {
        let keys: Vec<String> = property.split('.').map(str::to_owned).collect();
        let schema = serde_json::to_value(schemars::schema_for!(WorkspaceConfiguration))
            .unwrap_or_else(|error| panic!("schema serializes: {error}"));
        let mut node = &schema;
        for key in &keys {
            node = child(&schema, node, key)
                .unwrap_or_else(|| panic!("{property} is not a property of rift.toml"));
        }
        application(&keys, false)
    }

    #[test]
    fn test_pools_ports_and_logs_apply_at_server_start() {
        for property in [
            "server.limits.cpu",
            "server.limits.memory",
            "server.port",
            "server.port_range",
            "server.port_range.min",
            "server",
            "logs.retention_records",
            "search.pool_slots",
            "search.timeouts.database",
            "search.lexical.mmap_size",
            "search.ranking",
            "search.ranking.lexical_weight",
            "search.pattern_compiled_size",
            "search",
            "providers.history.max_revisions",
            "providers.history",
            "providers",
        ] {
            assert_eq!(class(property), Application::ServerStart, "{property}");
        }
    }

    #[test]
    fn test_the_running_server_takes_over_its_limits_and_timeouts() {
        for property in [
            "server.workspaces",
            "server.timeouts.symbols",
            "server.timeouts.sources",
            "server.timeouts.change",
            "server.timeouts.edges",
            "server.timeouts.flows",
            "server.timeouts.map",
            "server.timeouts.search",
            "server.timeouts.idle",
            "server.timeouts.index",
            "server.validation_interval",
            "server.timeouts.git",
        ] {
            assert_eq!(class(property), Application::ServerLive, "{property}");
        }
    }

    #[test]
    fn test_indexing_tables_apply_live() {
        for property in [
            "source.exclude",
            "languages.rust.stdlib",
            "search.text.max_chunk",
            "search.default_scope",
            "documentation.enabled",
            "dependencies.timeouts.command",
            "lsp.rust-analyzer.command",
            "lsp.rust-analyzer.timeouts.start",
            "languages.python.lsp.timeouts.request",
            "global.timeouts.connect",
            "execution.timeouts.run",
            "providers.syntax.max_syntax_elements",
        ] {
            assert_eq!(class(property), Application::Live, "{property}");
        }
    }

    #[test]
    fn test_projects_and_profiles_need_a_client_reconnect() {
        for property in ["projects.web", "profiles.docs.root", "profiles"] {
            assert_eq!(class(property), Application::ClientReconnect, "{property}");
        }
    }

    #[test]
    fn test_telemetry_and_the_user_file_apply_before_every_request() {
        assert_eq!(class("telemetry.disabled"), Application::EveryRequest);
        assert_eq!(
            application(&["telemetry".to_owned(), "disabled".to_owned()], true),
            Application::EveryRequest
        );
    }

    #[test]
    fn test_every_table_of_the_configuration_has_a_class() -> Result<(), serde_json::Error> {
        let schema = serde_json::to_value(schemars::schema_for!(WorkspaceConfiguration))?;
        let tables = known_keys(&schema, &schema);
        assert!(tables.len() > 10, "{tables:?}");
        for table in tables {
            assert!(
                rows().any(|(row, _)| *row == [table.as_str()]),
                "{table} has no class"
            );
        }
        Ok(())
    }
}
