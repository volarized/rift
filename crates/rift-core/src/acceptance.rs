//! Accepts one configuration: its TOML document, then the environment
//! variables that override the document's keys.
//!
//! Every key a configuration model declares by a fixed name has one variable:
//! `RIFT_` followed by the key's path, members joined by `_` and uppercased.
//! `[providers.syntax] max_syntax_elements` is `RIFT_PROVIDERS_SYNTAX_MAX_SYNTAX_ELEMENTS`. A
//! variable's value replaces the document's, and the merged configuration
//! passes the same shape checks the document alone does; the caller then
//! checks its bounds.

use std::fmt::Write as _;

use rift_protocol::schema::{
    DeclaredKey, DocumentStep, TomlValueKind, declared_keys, declared_named_keys, declared_tables,
    document_steps, expected_shape, named_member,
};
use schemars::JsonSchema;
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::constants::WORKSPACE_CONFIGURATION_FILE;
use crate::line::lines_inclusive;
use rift_error::{RiftError, errors};

pub use rift_protocol::configuration::CONFIGURATION_FILE_BYTES_MAX;

/// The prefix of every variable naming a configuration key.
pub const ENVIRONMENT_PREFIX: &str = "RIFT";

/// Bytes one variable naming a configuration key may hold, at most.
const VARIABLE_VALUE_BYTES_MAX: usize = 64 << 10;

/// The variables a configuration may be overridden from: every variable whose
/// name starts with `RIFT_`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ConfigurationEnvironment {
    variables: Vec<(String, Option<String>)>,
}

impl ConfigurationEnvironment {
    /// The current process's variables. A value that is not UTF-8 is kept as
    /// such, so a variable naming a key refuses rather than vanishing.
    #[must_use]
    pub fn from_process() -> Self {
        let mut variables: Vec<(String, Option<String>)> = std::env::vars_os()
            .filter_map(|(name, value)| {
                let name = name.into_string().ok()?;
                is_prefixed(&name).then(|| (name, value.into_string().ok()))
            })
            .collect();
        variables.sort();
        Self { variables }
    }

    /// The given variables; those outside the prefix are left out.
    #[must_use]
    pub fn from_variables<Name, Text>(variables: impl IntoIterator<Item = (Name, Text)>) -> Self
    where
        Name: Into<String>,
        Text: Into<String>,
    {
        let mut variables: Vec<(String, Option<String>)> = variables
            .into_iter()
            .map(|(name, value)| (name.into(), Some(value.into())))
            .filter(|(name, _)| is_prefixed(name))
            .collect();
        variables.sort();
        Self { variables }
    }
}

/// Whether a variable name carries the configuration prefix.
fn is_prefixed(name: &str) -> bool {
    name.strip_prefix(ENVIRONMENT_PREFIX)
        .is_some_and(|rest| rest.starts_with('_'))
}

/// One configuration accepted from its document and environment.
#[derive(Clone, Debug, PartialEq)]
pub struct AcceptedConfiguration<Model> {
    configuration: Model,
    variables: Vec<String>,
}

impl<Model> AcceptedConfiguration<Model> {
    /// The accepted configuration.
    #[must_use]
    pub const fn configuration(&self) -> &Model {
        &self.configuration
    }

    /// Variables that overrode a document key, sorted.
    #[must_use]
    pub fn variables(&self) -> &[String] {
        &self.variables
    }

    /// Takes the configuration and the overriding variables apart.
    #[must_use]
    pub fn into_parts(self) -> (Model, Vec<String>) {
        (self.configuration, self.variables)
    }
}

/// The variable naming one declared key: the prefix, then the key's members
/// joined by `_` and uppercased. A member's `:`, as in the language name
/// `typescript:tsx`, becomes `_`, since a shell variable name holds none.
#[must_use]
pub fn variable_name(key: &DeclaredKey) -> String {
    format!(
        "{ENVIRONMENT_PREFIX}_{}",
        key.path().join("_").replace(':', "_").to_ascii_uppercase()
    )
}

/// Which members of a named table accept environment variables.
#[derive(Clone, Copy, Debug)]
pub enum NamedMembers<'a> {
    /// Members supplied by the caller, such as the shipped language names.
    Listed {
        /// The table, such as `languages`.
        table: &'a str,
        /// The member names, such as `python`.
        names: &'a [&'a str],
    },
    /// One section of each member in the document, such as `lsp.<name>.timeouts`.
    Document {
        /// The table whose members the document names.
        table: &'a str,
        /// The section of each member that accepts variables.
        section: &'a str,
    },
}

/// Accepts one configuration: `document`, when present, then every variable
/// in `environment` naming one of the model's keys.
///
/// A variable's value replaces the document's value for its key; a key no
/// variable names keeps the document's value, or the model's default. A
/// variable holding text the key takes, such as `4mb`, is that text; any
/// other value is read as one TOML value, so `RIFT_SOURCE_EXCLUDE` takes
/// `["docs/**"]`. A variable naming a configuration table and none of its
/// keys refuses, so a misspelled key cannot be silently ignored. The model's
/// value bounds are the caller's to check.
///
/// # Errors
///
/// Returns [`RiftError`] when the document is larger than
/// configuration can be or is not the documented shape, or when a variable
/// naming the model's keys is not UTF-8, is not the key's shape, or names no
/// key its table declares.
pub fn accept_configuration<Model>(
    document: Option<&str>,
    environment: &ConfigurationEnvironment,
) -> Result<AcceptedConfiguration<Model>, RiftError>
where
    Model: DeserializeOwned + JsonSchema + Default,
{
    accept_configuration_naming(WORKSPACE_CONFIGURATION_FILE, document, environment, &[])
}

/// [`accept_configuration`] of the document read from `file`, where the
/// variables also reach the keys of each `named` table's listed members, such
/// as `RIFT_LANGUAGES_PYTHON_ENABLED`. A refusal of the document names `file`
/// beside the line and column it stopped at.
///
/// # Errors
///
/// As [`accept_configuration`].
pub fn accept_configuration_naming<Model>(
    file: &str,
    document: Option<&str>,
    environment: &ConfigurationEnvironment,
    named: &[NamedMembers<'_>],
) -> Result<AcceptedConfiguration<Model>, RiftError>
where
    Model: DeserializeOwned + JsonSchema + Default,
{
    let schema = schemars::schema_for!(Model).to_value();
    let accepted = match document {
        Some(raw) => accept_document::<Model>(file, raw, &schema)?,
        None => Model::default(),
    };
    let tables = table_prefixes(&schema);
    if !environment
        .variables
        .iter()
        .any(|(name, _)| tables.iter().any(|prefix| name.starts_with(prefix)))
    {
        return Ok(AcceptedConfiguration {
            configuration: accepted,
            variables: Vec::new(),
        });
    }
    let mut table = match document {
        Some(raw) => raw
            .parse::<toml::Table>()
            .map_err(|error| malformed_toml(file, raw, &error))?,
        None => toml::Table::new(),
    };
    let overrides = matched_overrides(&schema, environment, named, &table, &tables)?;
    for applied in &overrides {
        insert_value(&mut table, applied.key.path(), applied.value.clone())
            .ok_or_else(|| variable_malformed(&applied.variable, &applied.key, &schema))?;
    }
    let configuration = match overrides.first() {
        Some(first) => accept_merged::<Model>(table, first, &overrides, &schema)?,
        None => accepted,
    };
    Ok(AcceptedConfiguration {
        configuration,
        variables: overrides
            .into_iter()
            .map(|applied| applied.variable)
            .collect(),
    })
}

/// One variable naming a declared key, with its value in document form.
struct Override {
    variable: String,
    key: DeclaredKey,
    value: toml::Value,
}

/// The variables naming the model's keys, in name order.
fn matched_overrides(
    schema: &Value,
    environment: &ConfigurationEnvironment,
    named: &[NamedMembers<'_>],
    document: &toml::Table,
    tables: &[String],
) -> Result<Vec<Override>, RiftError> {
    let mut keys = declared_keys(schema);
    for &members in named {
        match members {
            NamedMembers::Listed { table, names } => {
                keys.extend(declared_named_keys(schema, table, names));
            }
            NamedMembers::Document { table, section } => {
                let Some(entries) = document.get(table).and_then(toml::Value::as_table) else {
                    continue;
                };
                let member_names: Vec<_> = entries.keys().map(String::as_str).collect();
                keys.extend(
                    declared_named_keys(schema, table, &member_names)
                        .into_iter()
                        .filter(|key| key.path().get(2).is_some_and(|part| part == section)),
                );
            }
        }
    }
    let mut overrides = Vec::new();
    for (variable, value) in &environment.variables {
        let Some(key) = keys.iter().find(|key| variable_name(key) == *variable) else {
            if !named
                .iter()
                .any(|entry| entry.belongs_elsewhere(variable, document))
            {
                refuse_unknown(variable, tables, &keys)?;
            }
            continue;
        };
        let Some(text) = value else {
            return errors::core::configuration_variable_not_unicode()
                .variable(variable)
                .detail("the value is not UTF-8")
                .fail();
        };
        if let [section, language, process, times, operation] = key.path()
            && section == "languages"
            && process == "lsp"
            && times == "timeouts"
            && let Some(shared) = document
                .get(section.as_str())
                .and_then(|v| v.get(language.as_str()))
                .and_then(|v| v.get(process.as_str()))
                .and_then(toml::Value::as_str)
        {
            let name = shared.replace(':', "_").to_ascii_uppercase();
            let setting = format!(
                "RIFT_LSP_{name}_TIMEOUTS_{}",
                operation.to_ascii_uppercase()
            );
            return errors::core::configuration_shared_process()
                .language(language)
                .process(shared)
                .variable(variable)
                .setting(setting)
                .fail();
        }
        let value = variable_value(variable, key, text, schema)?;
        overrides.push(Override {
            variable: variable.clone(),
            key: key.clone(),
            value,
        });
    }
    Ok(overrides)
}

impl NamedMembers<'_> {
    /// An override follows the named process across the projects of this client.
    /// Split at the section so that a process name can itself contain underscores.
    fn belongs_elsewhere(&self, variable: &str, document: &toml::Table) -> bool {
        let Self::Document { table, section } = *self else {
            return false;
        };
        let prefix = format!("{ENVIRONMENT_PREFIX}_{}_", table.to_ascii_uppercase());
        let Some(rest) = variable.strip_prefix(&prefix) else {
            return false;
        };
        let marker = format!("_{}_", section.to_ascii_uppercase());
        !document
            .get(table)
            .and_then(toml::Value::as_table)
            .is_some_and(|members| {
                members.keys().any(|name| {
                    let name = name.replace(':', "_").to_ascii_uppercase();
                    rest.strip_prefix(&name).is_some_and(|tail| {
                        tail.starts_with(&marker)
                            || (!rest.contains(&marker) && tail.starts_with('_'))
                    })
                })
            })
    }
}

/// The variable prefix of each of the model's tables, such as
/// `RIFT_PROVIDERS_`.
fn table_prefixes(schema: &Value) -> Vec<String> {
    declared_tables(schema)
        .into_iter()
        .map(|table| format!("{ENVIRONMENT_PREFIX}_{}_", table.to_ascii_uppercase()))
        .collect()
}

/// Refuses a variable that names one of the model's tables and none of its
/// keys; a variable outside every table belongs to something else.
fn refuse_unknown(
    variable: &str,
    tables: &[String],
    keys: &[DeclaredKey],
) -> Result<(), RiftError> {
    let Some(table) = tables
        .iter()
        .find(|table| variable.starts_with(table.as_str()))
    else {
        return Ok(());
    };
    let mut accepted: Vec<String> = keys
        .iter()
        .map(variable_name)
        .filter(|name| name.starts_with(table.as_str()))
        .collect();
    accepted.sort();
    errors::core::configuration_variable_unknown()
        .variable(variable)
        .accepted(accepted.join(", "))
        .fail()
}

/// One variable's value in document form: the text itself for a textual key,
/// or the one TOML value the text spells.
fn variable_value(
    variable: &str,
    key: &DeclaredKey,
    text: &str,
    schema: &Value,
) -> Result<toml::Value, RiftError> {
    if text.len() > VARIABLE_VALUE_BYTES_MAX {
        return variable_malformed(variable, key, schema).fail();
    }
    if key.is_textual() {
        return Ok(toml::Value::String(text.to_owned()));
    }
    parsed_value(text).ok_or_else(|| variable_malformed(variable, key, schema))
}

/// The one TOML value `text` spells, such as `250000`, `true`, or `["a"]`;
/// `None` when it spells none, or more than one.
fn parsed_value(text: &str) -> Option<toml::Value> {
    let mut table = format!("value = {text}").parse::<toml::Table>().ok()?;
    if table.len() != 1 {
        return None;
    }
    table.remove("value")
}

/// Places one value at a key's path, creating the tables above it.
fn insert_value(table: &mut toml::Table, path: &[String], value: toml::Value) -> Option<()> {
    let (leaf, tables) = path.split_last()?;
    let mut current = table;
    for member in tables {
        // An inline setting cannot replace the name of a shared process.
        current = current
            .entry(member.clone())
            .or_insert_with(|| toml::Value::Table(toml::Table::new()))
            .as_table_mut()?;
    }
    current.insert(leaf.clone(), value);
    Some(())
}

/// Reads the documented shape out of one document, refusing an oversized one.
///
/// A refusal names the complete path, its source location, and the expected
/// TOML type or a short list of accepted keys, and an example value.
/// Shape refusals describe TOML types rather than Rust types or serde grammar.
/// Syntax refusals carry the parser's message and source location.
fn accept_document<Model: DeserializeOwned>(
    file: &str,
    raw: &str,
    schema: &Value,
) -> Result<Model, RiftError> {
    let bytes = raw.len() as u64;
    if bytes > CONFIGURATION_FILE_BYTES_MAX {
        return errors::core::configuration_oversized()
            .file(file)
            .bytes(bytes)
            .bytes_max(CONFIGURATION_FILE_BYTES_MAX)
            .fail();
    }
    let deserializer = match toml::Deserializer::parse(raw) {
        Ok(deserializer) => deserializer,
        Err(error) => return malformed_toml(file, raw, &error).fail(),
    };
    serde_path_to_error::deserialize(deserializer).map_err(|refused| {
        let steps = document_steps(refused.path());
        malformed_document(file, raw, refused.inner().span(), &steps, schema)
    })
}

/// Reads the merged document. The document alone already passed, and each
/// variable replaced one value, so a refusal names the variable whose key
/// shares the most members with where it stopped, or `first` when it shares
/// none: a key's table can refuse a variable that leaves a sibling unset.
fn accept_merged<Model: DeserializeOwned>(
    table: toml::Table,
    first: &Override,
    overrides: &[Override],
    schema: &Value,
) -> Result<Model, RiftError> {
    serde_path_to_error::deserialize(toml::Value::Table(table)).map_err(|refused| {
        let stopped = document_steps(refused.path());
        let culprit = overrides
            .iter()
            .map(|applied| (shared_members(applied.key.path(), &stopped), applied))
            .filter(|(shared, _)| *shared > 0)
            .max_by_key(|(shared, _)| *shared)
            .map_or(first, |(_, applied)| applied);
        variable_malformed(&culprit.variable, &culprit.key, schema)
    })
}

/// Members a key's path and a refusal's path share from the root.
fn shared_members(key: &[String], stopped: &[DocumentStep<'_>]) -> usize {
    key.iter()
        .zip(stopped)
        .take_while(|(member, step)| matches!(step, DocumentStep::Member(name) if name == member))
        .count()
}

/// One refusal of the document's shape, described against the schema.
fn malformed_document(
    file: &str,
    raw: &str,
    span: Option<std::ops::Range<usize>>,
    steps: &[DocumentStep<'_>],
    schema: &Value,
) -> RiftError {
    let shape = expected_shape(schema, steps);
    let key = named_member(steps);
    let found = span
        .as_ref()
        .and_then(|span| raw.get(span.clone()))
        .and_then(parsed_value)
        .map(|value| match value {
            toml::Value::String(_) => TomlValueKind::String,
            toml::Value::Integer(_) => TomlValueKind::Integer,
            toml::Value::Float(_) => TomlValueKind::Float,
            toml::Value::Boolean(_) => TomlValueKind::Boolean,
            toml::Value::Datetime(_) => TomlValueKind::Datetime,
            toml::Value::Array(_) => TomlValueKind::Array,
            toml::Value::Table(_) => TomlValueKind::Table,
        });
    let wrong_type = found.filter(|found| {
        !shape.expected_type().is_empty()
            && !shape.expected_type().iter().any(|expected| {
                found == expected
                    || (*expected == TomlValueKind::Number
                        && matches!(found, TomlValueKind::Integer | TomlValueKind::Float))
            })
    });
    let position = position_of(raw, span.map_or(0, |span| span.start));
    let accepted = (!shape.accepted().is_empty()).then(|| shape.accepted().join(", "));
    let (problem, remedy) = match key.as_deref() {
        Some(_) if shape.followed() < steps.len() => (
            "not a documented key".to_owned(),
            unknown_key_hint(key.as_deref(), shape.accepted()),
        ),
        Some(_) => {
            let mut problem = if wrong_type.is_some() {
                "wrong type".to_owned()
            } else {
                "invalid value".to_owned()
            };
            if !shape.expected_type().is_empty() {
                let expected = shape
                    .expected_type()
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(" or ");
                let _ = write!(problem, ": expected {expected}");
            }
            if let Some(found) = wrong_type {
                let _ = write!(problem, ", found {found}");
            }
            (
                problem,
                "set the key to an accepted value, then retry".to_owned(),
            )
        }
        None => (
            "invalid configuration document".to_owned(),
            "correct the TOML syntax, then retry".to_owned(),
        ),
    };
    let example = shape.example().map(|example| {
        if shape.followed() < steps.len()
            && let Value::Object(table) = example
        {
            // One documented member is enough to demonstrate the table's shape.
            Value::Object(
                table
                    .iter()
                    .take(1)
                    .map(|(key, value)| (key.clone(), value.clone()))
                    .collect(),
            )
            .to_string()
        } else {
            example.to_string()
        }
    });
    errors::core::configuration_malformed()
        .diagnostic(configuration_diagnostic(problem, raw, position))
        .remedy(remedy)
        .file(file)
        .location(format!("{file}:{position}"))
        .maybe_key(key)
        .maybe_accepted(accepted)
        .maybe_example(example)
        .error()
}

/// A syntax refusal has no addressed key or accepted values.
fn malformed_toml(file: &str, raw: &str, error: &toml::de::Error) -> RiftError {
    let position = position_of(raw, error.span().map_or(0, |span| span.start));
    errors::core::configuration_malformed()
        .diagnostic(configuration_diagnostic(
            error.message().to_owned(),
            raw,
            position,
        ))
        .remedy("correct the TOML syntax, then retry")
        .file(file)
        .location(format!("{file}:{position}"))
        .error()
}

/// Suggest a nearby spelling only when it takes at most two edits.
fn unknown_key_hint(key: Option<&str>, accepted: &[String]) -> String {
    if let Some(name) = key.and_then(|key| key.rsplit('.').next())
        && let Some((_, closest)) = accepted
            .iter()
            .filter(|candidate| name.len().abs_diff(candidate.len()) <= 2)
            .map(|candidate| (strsim::levenshtein(name, candidate), candidate))
            .filter(|(distance, _)| *distance <= 2)
            .min()
    {
        return format!("use {closest} or remove the key");
    }
    "remove the unknown key".to_owned()
}

fn configuration_diagnostic(
    problem: String,
    raw: &str,
    position: Position,
) -> rift_protocol::lock::ConfigurationDiagnostic {
    let Position { line, column } = position;
    let lines = raw
        .split('\n')
        .enumerate()
        .skip(line.saturating_sub(2))
        .take(if line == 1 { 2 } else { 3 })
        .filter(|(index, text)| *index < line || !text.is_empty())
        .map(|(index, text)| (index + 1, text.trim_end_matches('\r').to_owned()))
        .collect();
    rift_protocol::lock::ConfigurationDiagnostic {
        problem,
        line,
        column,
        lines,
    }
}

/// One refusal of a variable's value, described against its key's schema.
fn variable_malformed(variable: &str, key: &DeclaredKey, schema: &Value) -> RiftError {
    let steps: Vec<DocumentStep<'_>> = key
        .path()
        .iter()
        .map(|member| DocumentStep::Member(member))
        .collect();
    let shape = expected_shape(schema, &steps);
    let accepted = (!shape.accepted().is_empty()).then(|| shape.accepted().join(", "));
    errors::core::configuration_variable_malformed()
        .variable(variable)
        .key(key.path().join("."))
        .maybe_accepted(accepted)
        .error()
}

#[derive(Clone, Copy)]
struct Position {
    line: usize,
    column: usize,
}

impl std::fmt::Display for Position {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}:{}", self.line, self.column)
    }
}

/// Where one byte offset stands in the document as `line:column`, counting
/// lines and columns from one, the way an editor does.
fn position_of(raw: &str, offset: usize) -> Position {
    let mut line = 1;
    let mut consumed = 0;
    for text in lines_inclusive(raw) {
        if consumed + text.len() > offset {
            break;
        }
        consumed += text.len();
        line += 1;
    }
    let column = raw[consumed..offset.min(raw.len())].chars().count() + 1;
    Position { line, column }
}

#[cfg(test)]
mod tests {
    use rift_protocol::configuration::{ByteSize, WorkspaceConfiguration};
    use rift_protocol::schema::{configuration_schema, declared_keys};

    use super::{
        ConfigurationEnvironment, NamedMembers, RiftError, accept_configuration,
        accept_configuration_naming, variable_name,
    };
    use rift_error::ErrorContext;

    fn accept(
        document: Option<&str>,
        variables: &[(&str, &str)],
    ) -> Result<(WorkspaceConfiguration, Vec<String>), RiftError> {
        let environment = ConfigurationEnvironment::from_variables(variables.iter().copied());
        accept_configuration::<WorkspaceConfiguration>(document, &environment)
            .map(super::AcceptedConfiguration::into_parts)
    }

    fn context_value(error: &RiftError, name: &str) -> Option<String> {
        error
            .fields()
            .iter()
            .find(|field| field.key() == name)
            .and_then(|field| match field.value() {
                rift_error::ErrorValue::Display(value) => Some(value.clone()),
                _ => None,
            })
    }

    /// A name or value of `rift.toml` stands on one line in the text of its error, and the
    /// field keeps it as the file has it.
    #[test]
    fn test_a_text_of_the_document_stays_on_one_line_in_its_error() {
        for (document, field, kept, shown) in [
            (
                "[telemetry]\n\"agent\\na\" = true\n",
                "key",
                "telemetry.agent\na",
                "key telemetry.agent\\na",
            ),
            (
                "[source]\ninclude = [\"docs\\na/**\"]\n",
                "pattern",
                "docs\na/**",
                "pattern docs\\na/**",
            ),
            (
                "[projects]\n\"docs\\na\" = \"../docs\"\n",
                "name",
                "docs\na",
                "name docs\\na",
            ),
            (
                "[profiles.\"docs\\na\"]\nroot = \"docs\"\n",
                "name",
                "docs\na",
                "name docs\\na",
            ),
        ] {
            let error = accept(Some(document), &[]).map_or_else(
                |error| error,
                |(configuration, _)| {
                    let violation = configuration.validate().expect_err(document);
                    crate::configuration_violation_error(&violation)
                },
            );
            assert_eq!(context_value(&error, field).as_deref(), Some(kept));
            let text = error.to_string();
            assert!(text.contains(shown), "{text}");
            assert!(!text.contains('\n'), "{text}");
            for cause in rift_error::causes(&error) {
                assert!(!cause.contains('\n'), "{cause}");
            }
        }
    }

    #[test]
    fn test_a_variable_prevails_over_the_document_and_the_default() {
        let document = "[providers.syntax]\nmax_syntax_elements = 1000\nmax_depth = 64\n";
        let (configuration, variables) = accept(
            Some(document),
            &[
                ("RIFT_PROVIDERS_SYNTAX_MAX_SYNTAX_ELEMENTS", "5000000"),
                ("RIFT_PROVIDERS_SYNTAX_MAX_FILE", "16mb"),
            ],
        )
        .expect("both variables name keys");

        let syntax = configuration.providers.syntax;
        assert_eq!(syntax.max_syntax_elements, 5_000_000);
        assert_eq!(syntax.max_file, ByteSize::from_bytes(16 << 20));
        assert_eq!(
            syntax.max_depth, 64,
            "a key no variable names keeps the document's value"
        );
        assert_eq!(
            variables,
            [
                "RIFT_PROVIDERS_SYNTAX_MAX_FILE",
                "RIFT_PROVIDERS_SYNTAX_MAX_SYNTAX_ELEMENTS"
            ]
        );
    }

    #[test]
    fn test_variables_apply_without_a_document_and_read_toml_values() {
        let (configuration, _) = accept(
            None,
            &[
                ("RIFT_SOURCE_EXCLUDE", r#"["docs/**", "vendor/**"]"#),
                ("RIFT_SEARCH_POOL_SLOTS", "4"),
                ("RIFT_SERVER_LIMITS_CPU", "6"),
                ("RIFT_SERVER_LIMITS_MEMORY", "8gb"),
                ("RIFT_SERVER_PORT_RANGE_MIN", "41000"),
                ("RIFT_SERVER_PORT_RANGE_MAX", "41999"),
            ],
        )
        .expect("each value is its key's shape");

        let excluded: Vec<&str> = configuration
            .source
            .exclude
            .iter()
            .map(|pattern| pattern.0.as_str())
            .collect();
        assert_eq!(excluded, ["docs/**", "vendor/**"]);
        assert_eq!(configuration.search.pool_slots, 4);
        assert_eq!(configuration.server.limits.cpu, 6);
        assert_eq!(configuration.server.limits.memory.bytes(), 8 << 30);
        assert_eq!(
            configuration.server.port_range.map(|range| range.min),
            Some(41_000)
        );
    }

    /// The `[documentation]` table reads its variables through the same overlay every
    /// table does, and a variable prevails over the document's key.
    #[test]
    fn test_documentation_variables_override_the_document_and_the_default() {
        let document = "[documentation]\nexclude = [\"docs/old/**\"]\n";
        let (configuration, variables) = accept(
            Some(document),
            &[
                ("RIFT_DOCUMENTATION_ENABLED", "false"),
                ("RIFT_DOCUMENTATION_FORCE_INCLUDE", r#"["CHANGELOG.md"]"#),
            ],
        )
        .expect("each value is its key's shape");

        assert!(!configuration.documentation.enabled);
        let force_included: Vec<&str> = configuration
            .documentation
            .force_include
            .iter()
            .map(|pattern| pattern.0.as_str())
            .collect();
        assert_eq!(force_included, ["CHANGELOG.md"]);
        let excluded: Vec<&str> = configuration
            .documentation
            .exclude
            .iter()
            .map(|pattern| pattern.0.as_str())
            .collect();
        assert_eq!(
            excluded,
            ["docs/old/**"],
            "a key no variable names keeps the document's"
        );
        assert_eq!(
            variables,
            [
                "RIFT_DOCUMENTATION_ENABLED",
                "RIFT_DOCUMENTATION_FORCE_INCLUDE"
            ]
        );

        let error = accept(None, &[("RIFT_DOCUMENTATION_INCLUDE", r#"["docs/**"]"#)])
            .expect_err("the table declares no include key");
        assert!(
            error.slug().as_str() == "rift.core.configuration_variable_unknown",
            "{error:?}"
        );
    }

    /// `[search] default_scope` is a closed set of words, so its variable holds the word
    /// itself, and a word outside the set refuses naming the set.
    #[test]
    fn test_search_default_scope_reads_the_document_and_a_bare_word_variable() {
        use rift_protocol::read::SearchScope;

        let document = "[search]\ndefault_scope = \"global\"\n";
        let (configuration, _) = accept(Some(document), &[]).expect("the scope is accepted");
        assert_eq!(configuration.search.default_scope, SearchScope::Global);

        let (configuration, variables) =
            accept(Some(document), &[("RIFT_SEARCH_DEFAULT_SCOPE", "all")])
                .expect("the variable holds the scope's own word");
        assert_eq!(configuration.search.default_scope, SearchScope::All);
        assert_eq!(variables, ["RIFT_SEARCH_DEFAULT_SCOPE"]);

        let error = accept(Some("[search]\ndefault_scope = \"everything\"\n"), &[])
            .expect_err("a word that is no scope is refused");
        assert_eq!(
            error.slug().as_str(),
            "rift.core.configuration_malformed",
            "{error:?}"
        );
        assert_eq!(
            context_value(&error, "key").as_deref(),
            Some("search.default_scope")
        );
        assert_eq!(
            context_value(&error, "accepted").as_deref(),
            Some("all, global, local")
        );
        assert_eq!(
            context_value(&error, "example").as_deref(),
            Some("\"local\"")
        );
    }

    #[test]
    fn test_a_value_outside_the_key_shape_refuses_naming_the_variable() {
        for (variable, value) in [
            ("RIFT_PROVIDERS_SYNTAX_MAX_SYNTAX_ELEMENTS", "many"),
            ("RIFT_PROVIDERS_SYNTAX_MAX_SYNTAX_ELEMENTS", "1\nlogs = 2"),
            ("RIFT_PROVIDERS_SYNTAX_MAX_FILE", "16MB"),
        ] {
            let error = accept(None, &[(variable, value)]).expect_err(value);
            assert!(
                error.slug().as_str() == "rift.core.configuration_variable_malformed",
                "{error:?}"
            );
            assert_eq!(context_value(&error, "variable").as_deref(), Some(variable));
            assert!(context_value(&error, "example").is_none(), "{error}");
        }
    }

    #[test]
    fn test_a_refusal_at_a_key_table_names_the_variable_that_set_it() {
        let error = accept(
            None,
            &[
                ("RIFT_PROVIDERS_SYNTAX_MAX_SYNTAX_ELEMENTS", "5000000"),
                ("RIFT_SERVER_PORT_RANGE_MIN", "41000"),
            ],
        )
        .expect_err("a range needs both ends");
        assert_eq!(
            context_value(&error, "variable").as_deref(),
            Some("RIFT_SERVER_PORT_RANGE_MIN")
        );
    }

    #[test]
    fn test_a_variable_naming_a_table_and_no_key_refuses() {
        for variable in [
            "RIFT_PROVIDERS_SYNTAX_MAX_SYNTAX_ELEMENT",
            // Without the shipped names, no language member is known.
            "RIFT_LANGUAGES_PYTHON_ENABLED",
        ] {
            let error = accept(None, &[(variable, "1")]).expect_err(variable);
            assert!(
                error.slug().as_str() == "rift.core.configuration_variable_unknown",
                "{error:?}"
            );
        }
        let error = accept(None, &[("RIFT_PROVIDERS_SYNTAX_MAX_SYNTAX_ELEMENT", "1")])
            .expect_err("misspelled");
        assert!(context_value(&error, "accepted").is_some_and(|accepted| {
            accepted.contains("RIFT_PROVIDERS_SYNTAX_MAX_SYNTAX_ELEMENTS")
        }));
    }

    #[test]
    fn test_variables_outside_every_table_are_left_alone() {
        let (configuration, variables) = accept(
            None,
            &[
                ("RIFT_API_TOKEN", "secret"),
                ("RIFT_CUSTOM_TOKEN", "1"),
                ("RIFTX_PROVIDERS_SYNTAX_MAX_SYNTAX_ELEMENTS", "1"),
                ("PATH", "/usr/bin"),
            ],
        )
        .expect("no variable names a table");
        assert_eq!(configuration, WorkspaceConfiguration::default());
        assert!(variables.is_empty());
    }

    #[test]
    fn test_a_variable_that_is_not_unicode_refuses() {
        let environment = ConfigurationEnvironment {
            variables: vec![("RIFT_PROVIDERS_SYNTAX_MAX_SYNTAX_ELEMENTS".to_owned(), None)],
        };
        let error = accept_configuration::<WorkspaceConfiguration>(None, &environment)
            .expect_err("a key's variable must be UTF-8");
        assert_eq!(
            error.slug().as_str(),
            "rift.core.configuration_variable_not_unicode"
        );
    }

    #[test]
    fn test_a_document_refusal_keeps_its_location_beside_variables() {
        let error = accept(
            Some("[execution]\nmax_codes = \"16kb\"\n"),
            &[("RIFT_PROVIDERS_SYNTAX_MAX_SYNTAX_ELEMENTS", "5000000")],
        )
        .expect_err("the document names an unknown key");
        assert_eq!(error.slug().as_str(), "rift.core.configuration_malformed");
        assert_eq!(
            context_value(&error, "location").as_deref(),
            Some("rift.toml:2:1")
        );
    }

    #[test]
    fn test_a_document_refusal_names_the_file_it_was_read_from() {
        let error = super::accept_configuration_naming::<WorkspaceConfiguration>(
            "tools/rift.toml",
            Some("[search.vector]\ndisabled = false\n"),
            &ConfigurationEnvironment::default(),
            &[],
        )
        .expect_err("unknown key");
        assert_eq!(
            context_value(&error, "location").as_deref(),
            Some("tools/rift.toml:1:9")
        );
        assert_eq!(
            context_value(&error, "file").as_deref(),
            Some("tools/rift.toml")
        );
    }

    #[test]
    fn configuration_shape_preserves_the_complete_path() {
        for (raw, key) in [
            ("[search.vector]\ndisabled = false\n", "search.vector"),
            ("[telemetry]\nmisspelled = false\n", "telemetry.misspelled"),
            ("[search]\npool_slots = false\n", "search.pool_slots"),
        ] {
            let error = accept(Some(raw), &[]).expect_err("invalid shape");
            assert_eq!(context_value(&error, "key").as_deref(), Some(key));
        }
    }

    #[test]
    fn configuration_refusal_reports_each_detail_once() {
        for (raw, cause) in [
            ("[telemetry]\nmisspelled = false\n", "not a documented key"),
            (
                "[search]\npool_slots = false\n",
                "wrong type: expected integer, found boolean",
            ),
            (
                "[search]\ndefault_scope = \"everything\"\n",
                "invalid value: expected string",
            ),
        ] {
            let error = accept(Some(raw), &[]).expect_err("invalid shape");
            let diagnostic = std::error::Error::source(&error).expect("precise diagnostic");
            assert_eq!(diagnostic.to_string(), cause);
            assert!(diagnostic.source().is_none());
        }
    }

    #[test]
    fn configuration_unknown_key_shows_a_short_table_sample() {
        let error =
            accept(Some("[search.vector]\ndisabled = false\n"), &[]).expect_err("unknown key");
        let example = context_value(&error, "example").expect("table sample");
        let sample: serde_json::Value = serde_json::from_str(&example).expect("JSON sample");
        assert_eq!(sample.as_object().expect("table").len(), 1);
        assert!(example.len() < 160, "{example}");
    }

    #[test]
    fn configuration_syntax_refusal_has_only_location_and_parser_message() {
        let raw = "[search\n";
        let parser = toml::Deserializer::parse(raw).err().expect("invalid TOML");
        let error = accept(Some(raw), &[]).expect_err("invalid TOML");
        assert_eq!(
            context_value(&error, "location").as_deref(),
            Some("rift.toml:1:8")
        );
        for field in ["key", "accepted", "example"] {
            assert!(context_value(&error, field).is_none(), "{field}: {error}");
        }
        assert_eq!(
            std::error::Error::source(&error)
                .expect("parser message")
                .to_string(),
            parser.message(),
        );
    }

    #[test]
    fn test_an_oversized_document_refuses_before_parsing() {
        let oversized =
            "#".repeat(usize::try_from(super::CONFIGURATION_FILE_BYTES_MAX + 1).expect("fits"));
        let error = accept(Some(&oversized), &[]).expect_err("oversized");
        assert_eq!(error.slug().as_str(), "rift.core.configuration_oversized");
    }

    #[test]
    fn test_every_key_has_one_distinct_variable() {
        let keys = declared_keys(&configuration_schema());
        let mut names: Vec<String> = keys.iter().map(variable_name).collect();
        let declared = names.len();
        names.sort();
        names.dedup();
        assert_eq!(
            names.len(),
            declared,
            "two keys must never share a variable"
        );
        assert!(names.contains(&"RIFT_PROVIDERS_SYNTAX_MAX_SYNTAX_ELEMENTS".to_owned()));
    }

    #[test]
    fn test_invalid_names_the_variables_that_overrode_keys_or_else_the_file() {
        let violation = rift_protocol::configuration::ConfigurationViolation::LimitOutOfRange {
            field: "providers.syntax.max_syntax_elements",
            value: 0,
            min: 1,
            max: 100_000_000,
        };
        let overridden = crate::configuration::configuration_violation_error(&violation).with(
            ErrorContext::new("variables", "RIFT_PROVIDERS_SYNTAX_MAX_SYNTAX_ELEMENTS"),
        );
        assert!(overridden.context().any(|(key, value)| {
            key == "variables" && value == "RIFT_PROVIDERS_SYNTAX_MAX_SYNTAX_ELEMENTS"
        }));
        assert!(!overridden.context().any(|(key, _)| key == "file"));

        let file_error = crate::configuration::configuration_violation_error(&violation).with(
            ErrorContext::new("file", crate::constants::WORKSPACE_CONFIGURATION_FILE),
        );
        assert!(file_error.context().any(|(key, value)| {
            key == "file" && value == crate::constants::WORKSPACE_CONFIGURATION_FILE
        }));
    }

    /// A position is counted the way an editor counts, from one, and a byte
    /// offset inside a line lands on that line.
    #[test]
    fn test_a_position_counts_lines_and_columns_from_one() {
        let raw = "alpha\nbeta\ngamma\n";
        assert_eq!(super::position_of(raw, 0).to_string(), "1:1");
        assert_eq!(super::position_of(raw, 6).to_string(), "2:1");
        assert_eq!(super::position_of(raw, 9).to_string(), "2:4");
        assert_eq!(super::position_of(raw, raw.len()).to_string(), "4:1");
    }

    /// Shipped language names as the server passes them.
    const LANGUAGE_NAMES: [&str; 3] = ["python", "rust", "typescript:tsx"];

    fn accept_naming(
        variables: &[(&str, &str)],
    ) -> Result<(WorkspaceConfiguration, Vec<String>), RiftError> {
        let environment = ConfigurationEnvironment::from_variables(variables.iter().copied());
        let named = [NamedMembers::Listed {
            table: "languages",
            names: &LANGUAGE_NAMES,
        }];
        accept_configuration_naming::<WorkspaceConfiguration>(
            super::WORKSPACE_CONFIGURATION_FILE,
            None,
            &environment,
            &named,
        )
        .map(super::AcceptedConfiguration::into_parts)
    }

    #[test]
    fn inline_timeout_requires_an_inline_process() {
        let environment = ConfigurationEnvironment::from_variables([(
            "RIFT_LANGUAGES_PYTHON_LSP_TIMEOUTS_START",
            "2m",
        )]);
        let named = [NamedMembers::Listed {
            table: "languages",
            names: &LANGUAGE_NAMES,
        }];
        let error = accept_configuration_naming::<WorkspaceConfiguration>(
            super::WORKSPACE_CONFIGURATION_FILE,
            Some("[languages.python]\nlsp = 'shared'\n[lsp.shared]\nembedded = 'ty'\n"),
            &environment,
            &named,
        )
        .expect_err("an inline timeout cannot change a shared process");
        assert_eq!(
            error.slug().as_str(),
            "rift.core.configuration_shared_process"
        );
        assert!(error.message().contains("python") && error.message().contains("shared"));
        assert!(error.action().contains("RIFT_LSP_SHARED_TIMEOUTS_START"));
    }

    #[test]
    fn test_a_variable_naming_a_shipped_language_sets_its_key() {
        let (configuration, variables) = accept_naming(&[
            ("RIFT_LANGUAGES_PYTHON_ENABLED", "false"),
            ("RIFT_LANGUAGES_PYTHON_STDLIB", "false"),
            ("RIFT_LANGUAGES_TYPESCRIPT_TSX_EXECUTION", "true"),
            ("RIFT_LANGUAGES_TYPESCRIPT_TSX_STDLIB", "false"),
        ])
        .expect("shipped names accept");
        assert!(!configuration.languages["python"].enabled);
        assert!(!configuration.languages["python"].stdlib);
        assert!(configuration.languages["typescript:tsx"].execution);
        assert!(!configuration.languages["typescript:tsx"].stdlib);
        assert!(
            !configuration.languages.contains_key("rust"),
            "a language no variable names keeps no entry"
        );
        assert_eq!(
            variables,
            [
                "RIFT_LANGUAGES_PYTHON_ENABLED",
                "RIFT_LANGUAGES_PYTHON_STDLIB",
                "RIFT_LANGUAGES_TYPESCRIPT_TSX_EXECUTION",
                "RIFT_LANGUAGES_TYPESCRIPT_TSX_STDLIB"
            ]
        );
    }

    #[test]
    fn test_a_variable_naming_an_unshipped_language_or_key_stays_unknown() {
        for variable in [
            "RIFT_LANGUAGES_COBOL_ENABLED",
            "RIFT_LANGUAGES_COBOL_STDLIB",
            "RIFT_LANGUAGES_PYTHON_ENABLE",
        ] {
            let error = accept_naming(&[(variable, "false")]).expect_err(variable);
            assert!(
                error.slug().as_str() == "rift.core.configuration_variable_unknown",
                "{error:?}"
            );
            assert!(
                context_value(&error, "accepted")
                    .is_some_and(|accepted| accepted.contains("RIFT_LANGUAGES_PYTHON_ENABLED"))
            );
        }
        let error = accept_naming(&[("RIFT_LANGUAGES_RUST_ENABLED", "maybe")])
            .expect_err("a bool key refuses text");
        assert_eq!(
            error.slug().as_str(),
            "rift.core.configuration_variable_malformed"
        );
    }
}
