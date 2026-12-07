//! Schema rules the derive attributes cannot express, attached to models
//! with `#[schemars(transform = schema::...)]`.
//!
//! Every rule is built from the vocabulary in this module: JSON Schema
//! keywords are spelled once in the private `keyword` module, model property
//! names are proven against the model structs by the `property!` macro, and
//! wire values come from serializing the model enums themselves.

/// Renders the JSON Schema for workspace configuration.
#[must_use]
pub fn configuration_schema_document() -> String {
    render_schema::<crate::configuration::WorkspaceConfiguration>()
}

/// Renders the JSON Schema for one stored package publication, a
/// [`PackageRecordFile`](crate::index::PackageRecordFile).
///
/// A publication is a wire document, so its optional fields advertise no `null` arm
/// ([`strip_optional_null_arms`]).
#[must_use]
pub fn package_index_schema_document() -> String {
    let mut document = schemars::schema_for!(crate::index::PackageRecordFile).to_value();
    if let Some(schema) = document.as_object_mut() {
        strip_optional_null_arms(schema);
    }
    render_json_document(document)
}

fn render_schema<Model: schemars::JsonSchema>() -> String {
    let schema = schemars::schema_for!(Model);
    let document = serde_json::to_value(&schema)
        .unwrap_or_else(|error| unreachable!("schemas serialize to JSON values: {error}"));
    render_json_document(document)
}

/// Renders one JSON document with object members sorted at every depth.
#[must_use]
pub fn render_json_document(mut document: Value) -> String {
    sort_object_members(&mut document);
    let mut rendered = format!("{document:#}");
    rendered.push('\n');
    rendered
}

fn sort_object_members(value: &mut Value) {
    match value {
        Value::Array(values) => values.iter_mut().for_each(sort_object_members),
        Value::Object(object) => {
            let mut entries = std::mem::take(object).into_iter().collect::<Vec<_>>();
            entries.sort_by(|(left, _), (right, _)| left.cmp(right));
            for (name, mut value) in entries {
                sort_object_members(&mut value);
                object.insert(name, value);
            }
        }
        _ => {}
    }
}

use crate::read::SearchHit;
use schemars::Schema;
use serde::Serialize;
use serde_json::{Map, Value, json};

/// JSON Schema keywords, spelled once. No crate in the stack exports these:
/// `schemars` ships only meta-schema URIs, `jsonschema` is a validator.
mod keyword {
    pub(super) const ALL_OF: &str = "allOf";
    pub(super) const ANY_OF: &str = "anyOf";
    pub(super) const ONE_OF: &str = "oneOf";
    pub(super) const NOT: &str = "not";
    pub(super) const IF: &str = "if";
    pub(super) const THEN: &str = "then";
    pub(super) const ELSE: &str = "else";
    pub(super) const PROPERTIES: &str = "properties";
    pub(super) const REQUIRED: &str = "required";
    pub(super) const CONST: &str = "const";
    pub(super) const ENUM: &str = "enum";
    pub(super) const DESCRIPTION: &str = "description";

    pub(super) const MAX_PROPERTIES: &str = "maxProperties";
    pub(super) const MIN_ITEMS: &str = "minItems";
    pub(super) const MAX_ITEMS: &str = "maxItems";
    pub(super) const MAX_LENGTH: &str = "maxLength";

    pub(super) const PATTERN: &str = "pattern";
    pub(super) const PROPERTY_NAMES: &str = "propertyNames";
    pub(super) const TYPE: &str = "type";
    pub(super) const DEFAULT: &str = "default";

    pub(super) const DEFS: &str = "$defs";
    pub(super) const REF: &str = "$ref";
    pub(super) const ITEMS: &str = "items";
    pub(super) const PREFIX_ITEMS: &str = "prefixItems";
    pub(super) const CONTAINS: &str = "contains";
    pub(super) const PATTERN_PROPERTIES: &str = "patternProperties";
    pub(super) const EXAMPLES: &str = "examples";
    pub(super) const NULL: &str = "null";
    pub(super) const STRING: &str = "string";
    pub(super) const ADDITIONAL_PROPERTIES: &str = "additionalProperties";
}

/// A tool returns an object for each result form.
pub fn require_result_object(schema: &mut Schema) {
    schema.insert(keyword::TYPE.to_owned(), Value::String("object".to_owned()));
}

/// References and unions one schema walk follows before it answers with what
/// it has reached. A model may refer to itself, and a caller reaches the walk
/// by sending one value the schema refuses, so the walk is bounded.
const SCHEMA_REFERENCES_MAX: usize = 32;

/// Members one key enumeration follows from the document root; configuration
/// tables nest three deep.
const DECLARED_KEY_DEPTH_MAX: usize = 8;
/// Keys one enumeration returns, at most.
const DECLARED_KEYS_MAX: usize = 1_024;

/// One key a configuration schema declares by a fixed name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeclaredKey {
    path: Vec<String>,
    textual: bool,
}

impl DeclaredKey {
    /// Member names from the document root to the key, such as
    /// `["providers", "syntax", "max_syntax_elements"]`.
    #[must_use]
    pub fn path(&self) -> &[String] {
        &self.path
    }

    /// Whether the key takes text alone, such as `"4mb"` or a URL: a value
    /// written outside the document is then the text itself, not a TOML value.
    #[must_use]
    pub const fn is_textual(&self) -> bool {
        self.textual
    }
}

/// Every key a configuration schema declares by a fixed name, in member order.
///
/// A member holding a table contributes the table's own keys. A table whose
/// members the caller names, such as `[languages]`, declares no fixed member
/// and contributes no key. The walk follows at most `DECLARED_KEY_DEPTH_MAX`
/// members from the root and returns at most `DECLARED_KEYS_MAX` keys.
#[must_use]
pub fn declared_keys(schema: &Value) -> Vec<DeclaredKey> {
    walked_keys(schema, vec![(resolved(schema, schema), Vec::new())])
}

/// The keys each of `names` declares as a member of `table`, a table whose members
/// the caller names, such as `["languages", "python", "enabled"]` for `[languages]`
/// and `python`. A table with fixed members, or none named `table`, declares none.
/// The walk and its bounds are [`declared_keys`]'s.
#[must_use]
pub fn declared_named_keys(schema: &Value, table: &str, names: &[&str]) -> Vec<DeclaredKey> {
    let Some(member) = resolved(schema, schema)
        .get(keyword::PROPERTIES)
        .and_then(|members| members.get(table))
    else {
        return Vec::new();
    };
    let Some(value) = resolved(schema, member)
        .get(keyword::ADDITIONAL_PROPERTIES)
        .filter(|value| value.is_object())
    else {
        return Vec::new();
    };
    let value = resolved(schema, value);
    walked_keys(
        schema,
        names
            .iter()
            .map(|name| (value, vec![table.to_owned(), (*name).to_owned()]))
            .collect(),
    )
}

/// Every key below the `pending` starting facets, each paired with its path.
fn walked_keys<'schema>(
    schema: &'schema Value,
    mut pending: Vec<(&'schema Value, Vec<String>)>,
) -> Vec<DeclaredKey> {
    let mut keys = Vec::new();
    while let Some((syntax_element, path)) = pending.pop() {
        if keys.len() == DECLARED_KEYS_MAX {
            break;
        }
        match syntax_element
            .get(keyword::PROPERTIES)
            .and_then(Value::as_object)
        {
            Some(members) if path.len() < DECLARED_KEY_DEPTH_MAX => {
                push_members(&mut pending, schema, members, &path);
            }
            Some(_) => {}
            None if path.is_empty() || is_named_table(syntax_element) => {}
            None => keys.push(DeclaredKey {
                textual: is_textual(syntax_element),
                path,
            }),
        }
    }
    keys
}

/// The members a configuration schema's root declares, such as `server` and
/// `languages`, in member order.
#[must_use]
pub fn declared_tables(schema: &Value) -> Vec<String> {
    resolved(schema, schema)
        .get(keyword::PROPERTIES)
        .and_then(Value::as_object)
        .map(|members| members.keys().cloned().collect())
        .unwrap_or_default()
}

/// Queues one table's members so the walk pops them in member order.
fn push_members<'schema>(
    pending: &mut Vec<(&'schema Value, Vec<String>)>,
    root: &'schema Value,
    members: &'schema serde_json::Map<String, Value>,
    path: &[String],
) {
    for (name, member) in members.iter().rev() {
        let mut member_path = path.to_vec();
        member_path.push(name.clone());
        pending.push((resolved(root, member), member_path));
    }
}

/// Whether a schema is a table whose members the caller names: an object
/// with no fixed member and a schema for every other one.
fn is_named_table(syntax_element: &Value) -> bool {
    syntax_element
        .get(keyword::ADDITIONAL_PROPERTIES)
        .is_some_and(Value::is_object)
}

/// Whether every value a schema accepts is text: its type is `string`, or it
/// is a closed set of strings, or each of its union's branches is textual.
fn is_textual(syntax_element: &Value) -> bool {
    let branches = value_branches(syntax_element);
    if !branches.is_empty() {
        return branches.into_iter().all(is_textual);
    }
    if let Some(values) = syntax_element.get(keyword::ENUM).and_then(Value::as_array) {
        return values.iter().all(Value::is_string);
    }
    if let Some(constant) = syntax_element.get(keyword::CONST) {
        return constant.is_string();
    }
    match syntax_element.get(keyword::TYPE) {
        Some(Value::String(kind)) => kind == keyword::STRING,
        Some(Value::Array(kinds)) => kinds
            .iter()
            .filter(|kind| kind.as_str() != Some(keyword::NULL))
            .all(|kind| kind.as_str() == Some(keyword::STRING)),
        _ => false,
    }
}

/// One step of the path into a document the server refused.
///
/// A refusal names the member it stopped at, so the caller reads the shape of
/// that member rather than of the whole request.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DocumentStep<'step> {
    /// A member of an object, by the name the wire spells.
    Member(&'step str),
    /// An element of an array.
    Element,
}

/// The schema the workspace configuration declares.
///
/// One spelling for every reader: the document `rift.schema.json` publishes,
/// and the document a refused `rift.toml` is described against.
#[must_use]
pub fn configuration_schema() -> Value {
    schemars::schema_for!(crate::configuration::WorkspaceConfiguration).to_value()
}

/// The path into a refused document the deserializer stopped at.
///
/// The walk ends at the first segment that addresses neither a member nor an
/// element: a segment the schema cannot follow would misalign every segment
/// after it, and a refusal naming a member the schema never had helps nobody.
#[must_use]
pub fn document_steps(path: &serde_path_to_error::Path) -> Vec<DocumentStep<'_>> {
    let mut steps = Vec::new();
    for segment in path {
        match segment {
            serde_path_to_error::Segment::Map { key } => steps.push(DocumentStep::Member(key)),
            serde_path_to_error::Segment::Seq { .. } => steps.push(DocumentStep::Element),
            _ => break,
        }
    }
    steps
}

/// The wire spelling of the value a refusal stops at: members joined by `.`,
/// each element written `[]`. Absent for the whole document.
#[must_use]
pub fn named_member(steps: &[DocumentStep<'_>]) -> Option<String> {
    if steps.is_empty() {
        return None;
    }
    let mut name = String::new();
    for step in steps {
        match step {
            DocumentStep::Member(member) => {
                if !name.is_empty() {
                    name.push('.');
                }
                name.push_str(member);
            }
            DocumentStep::Element => name.push_str("[]"),
        }
    }
    Some(name)
}

/// A TOML value kind used to describe a configuration schema.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum TomlValueKind {
    /// A sequence of values.
    Array,
    /// A true or false value.
    Boolean,
    /// A TOML date or time.
    Datetime,
    /// A floating-point value.
    Float,
    /// A whole number.
    Integer,
    /// Either an integer or a floating-point value.
    Number,
    /// Text.
    String,
    /// A set of named values.
    Table,
}

impl TomlValueKind {
    fn from_schema(kind: &str) -> Option<Self> {
        match kind {
            "array" => Some(Self::Array),
            "boolean" => Some(Self::Boolean),
            "integer" => Some(Self::Integer),
            "number" => Some(Self::Number),
            "string" => Some(Self::String),
            "object" => Some(Self::Table),
            _ => None,
        }
    }
}

impl std::fmt::Display for TomlValueKind {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::Array => "array",
            Self::Boolean => "boolean",
            Self::Datetime => "datetime",
            Self::Float => "float",
            Self::Integer => "integer",
            Self::Number => "number",
            Self::String => "string",
            Self::Table => "table",
        })
    }
}

/// What a schema declares at one path: the members it accepts there, and an
/// example of the value it takes.
///
/// Both are read from the schema the server serves, so a refusal states names
/// and values the caller can look up in the same document it was written
/// against.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ExpectedShape {
    accepted: Vec<String>,
    example: Option<Value>,
    followed: usize,
    expected_type: Vec<TomlValueKind>,
}

impl ExpectedShape {
    /// What the addressed schema accepts, in wire spelling, sorted: an object's
    /// member names, or a closed set's values. Empty where the schema states
    /// neither.
    #[must_use]
    pub fn accepted(&self) -> &[String] {
        &self.accepted
    }

    /// An example of the value the addressed schema takes. Absent when neither
    /// the addressed schema nor any schema above it carries one.
    #[must_use]
    pub const fn example(&self) -> Option<&Value> {
        self.example.as_ref()
    }

    /// The expected TOML value type at the addressed path.
    #[must_use]
    pub fn expected_type(&self) -> &[TomlValueKind] {
        &self.expected_type
    }

    /// How many steps of the requested path the schema declares. Fewer steps
    /// than requested indicate an unknown member.
    #[must_use]
    pub const fn followed(&self) -> usize {
        self.followed
    }
}

/// The shape `schema` declares at `path`.
///
/// The walk resolves `$ref` against the root's `$defs` and unwraps the union
/// an optional member is spelled as. It carries the deepest value it has
/// passed, so a member that states none of its own still answers with the
/// value of what holds it. A path that leaves the schema answers with what the
/// last schema it reached declares.
#[must_use]
pub fn expected_shape(schema: &Value, path: &[DocumentStep<'_>]) -> ExpectedShape {
    let root = schema;
    let mut syntax_element = resolved(root, schema);
    let mut example = declared_value(syntax_element);
    let mut followed = 0;
    for step in path {
        let Some(reached) = declared_member(syntax_element, *step) else {
            break;
        };
        syntax_element = resolved(root, reached);
        followed += 1;
        if let Some(found) = declared_value(syntax_element).or_else(|| declared_value(reached)) {
            example = Some(found);
        }
    }
    let mut types: Vec<_> = std::iter::once(syntax_element)
        .chain(
            value_branches(syntax_element)
                .into_iter()
                .map(|branch| resolved(root, branch)),
        )
        .filter_map(|schema| schema.get(keyword::TYPE))
        .flat_map(|kind| match kind {
            Value::String(kind) => vec![kind.as_str()],
            Value::Array(kinds) => kinds.iter().filter_map(Value::as_str).collect(),
            _ => Vec::new(),
        })
        .filter_map(TomlValueKind::from_schema)
        .collect();
    types.sort_unstable();
    types.dedup();
    ExpectedShape {
        accepted: accepted_members(syntax_element),
        example: example.cloned(),
        followed,
        expected_type: types,
    }
}

/// The schema one step reaches, before its reference is resolved, or `None`
/// where the schema declares no such step.
fn declared_member<'schema>(
    syntax_element: &'schema Value,
    step: DocumentStep<'_>,
) -> Option<&'schema Value> {
    match step {
        DocumentStep::Member(name) => syntax_element
            .get(keyword::PROPERTIES)
            .and_then(|properties| properties.get(name))
            .or_else(|| {
                syntax_element
                    .get(keyword::ADDITIONAL_PROPERTIES)
                    .filter(|schema| schema.is_object())
            }),
        DocumentStep::Element => syntax_element.get(keyword::ITEMS),
    }
}

/// The schema `syntax element` stands for: its `$ref` target, or the one branch of its
/// `anyOf` or `oneOf` that is not the null one, or `syntax element` itself.
///
/// An optional member is spelled as a union of its own schema and the null
/// one, so unwrapping that union reaches the member's real shape. A union with
/// more than one branch left is a closed set or a real choice, and stays whole:
/// what it accepts is every branch, not the first.
///
/// The walk is bounded by [`SCHEMA_REFERENCES_MAX`]: a model that refers to
/// itself is a legal schema, and a caller reaches this walk by sending one bad
/// value, so an unbounded one would hand every caller a way to stall a read.
/// A schema deeper than the bound answers with the last syntax element reached, which
/// states less than the target would and never less than nothing.
fn resolved<'schema>(root: &'schema Value, syntax_element: &'schema Value) -> &'schema Value {
    let mut syntax_element = syntax_element;
    for _ in 0..SCHEMA_REFERENCES_MAX {
        if let Some(target) = referenced(root, syntax_element) {
            syntax_element = target;
            continue;
        }
        match value_branches(syntax_element).as_slice() {
            [branch] => syntax_element = branch,
            _ => return syntax_element,
        }
    }
    syntax_element
}

/// The definition one schema's `$ref` names, where it names one this document
/// carries.
fn referenced<'schema>(
    root: &'schema Value,
    syntax_element: &'schema Value,
) -> Option<&'schema Value> {
    let name = syntax_element
        .get(keyword::REF)
        .and_then(Value::as_str)?
        .strip_prefix("#/$defs/")?;
    root.get(keyword::DEFS)?.get(name)
}

/// The branches of a union that declare a value, the null branch left out.
/// Empty for a schema that is no union.
fn value_branches(syntax_element: &Value) -> Vec<&Value> {
    [keyword::ANY_OF, keyword::ONE_OF]
        .into_iter()
        .filter_map(|keyword| syntax_element.get(keyword))
        .filter_map(Value::as_array)
        .flatten()
        .filter(|branch| !is_null_schema(branch))
        .collect()
}

/// Whether a branch declares the absent value alone.
fn is_null_schema(branch: &Value) -> bool {
    branch.get(keyword::TYPE).and_then(Value::as_str) == Some(keyword::NULL)
}

/// A value one schema states it takes: its first authored example, or the
/// default it holds when the key is absent. A default is a value the schema
/// accepts by construction, so it stands where no example is authored; a
/// `null` default states absence and states no value at all.
fn declared_value(syntax_element: &Value) -> Option<&Value> {
    if let Some(example) = syntax_element
        .get(keyword::EXAMPLES)
        .and_then(Value::as_array)
        .and_then(|examples| examples.first())
    {
        return Some(example);
    }
    syntax_element
        .get(keyword::DEFAULT)
        .filter(|value| !value.is_null())
}

/// What one schema accepts, sorted: an object's member names, or the values of
/// a closed set, however that set is spelled. Empty where the schema states
/// neither.
fn accepted_members(syntax_element: &Value) -> Vec<String> {
    let mut accepted: Vec<String> = if let Some(properties) = syntax_element
        .get(keyword::PROPERTIES)
        .and_then(Value::as_object)
    {
        properties.keys().cloned().collect()
    } else if let Some(values) = syntax_element.get(keyword::ENUM).and_then(Value::as_array) {
        string_values(values.iter())
    } else {
        string_values(
            value_branches(syntax_element)
                .into_iter()
                .filter_map(|branch| branch.get(keyword::CONST)),
        )
    };
    accepted.sort();
    accepted
}

/// The string values of a set of schema values, anything else left out.
fn string_values<'value>(values: impl Iterator<Item = &'value Value>) -> Vec<String> {
    values
        .filter_map(|value| value.as_str().map(str::to_owned))
        .collect()
}

/// Keywords whose value is one subschema.
const SINGLE_SUBSCHEMA_KEYWORDS: [&str; 8] = [
    keyword::ITEMS,
    keyword::CONTAINS,
    keyword::ADDITIONAL_PROPERTIES,
    keyword::PROPERTY_NAMES,
    keyword::NOT,
    keyword::IF,
    keyword::THEN,
    keyword::ELSE,
];
/// Keywords whose value is a list of subschemas.
const LISTED_SUBSCHEMA_KEYWORDS: [&str; 4] = [
    keyword::ALL_OF,
    keyword::ANY_OF,
    keyword::ONE_OF,
    keyword::PREFIX_ITEMS,
];
/// Keywords whose value maps names to subschemas.
const NAMED_SUBSCHEMA_KEYWORDS: [&str; 3] = [
    keyword::PROPERTIES,
    keyword::PATTERN_PROPERTIES,
    keyword::DEFS,
];

/// Strips the `null` arm from every property its object schema does not require, at every
/// depth of `schema`.
///
/// schemars gives every `Option<T>` field a `null` arm, while a wire model omits an absent
/// optional field (`skip_serializing_if = "Option::is_none"`), so the arm advertises a value
/// no answer carries. A required property keeps its arm: required-but-nullable is the form
/// reserved for a field whose `null` is a signal distinct from absence.
///
/// The walk descends through subschema keywords alone. `examples`, `default`, `const`, and
/// `enum` hold values rather than schemas and stay as they are. Each subschema is visited
/// once, so the work is bounded by the size of `schema`.
pub fn strip_optional_null_arms(schema: &mut Map<String, Value>) {
    let mut pending = vec![schema];
    while let Some(syntax_element) = pending.pop() {
        strip_unrequired_null_arms(syntax_element);
        pending.extend(subschemas(syntax_element));
    }
}

/// Removes response diagnostics and their unused definitions from MCP result schemas.
pub fn strip_response_warnings(schema: &mut Map<String, Value>) {
    let mut pending = vec![&mut *schema];
    while let Some(syntax_element) = pending.pop() {
        if let Some(properties) = syntax_element
            .get_mut(keyword::PROPERTIES)
            .and_then(Value::as_object_mut)
        {
            properties.remove("warnings");
        }
        if let Some(required) = syntax_element
            .get_mut(keyword::REQUIRED)
            .and_then(Value::as_array_mut)
        {
            required.retain(|name| name.as_str() != Some("warnings"));
            if required.is_empty() {
                syntax_element.remove(keyword::REQUIRED);
            }
        }
        pending.extend(subschemas(syntax_element));
    }
    retain_referenced_definitions(schema);
}

/// Retains the definitions reachable from a generated schema's root. Each definition is
/// visited once, including when it refers to itself.
fn retain_referenced_definitions(schema: &mut Map<String, Value>) {
    let Some(Value::Object(mut definitions)) = schema.remove(keyword::DEFS) else {
        return;
    };
    let mut pending = Vec::new();
    let mut referenced = std::collections::BTreeSet::new();
    collect_definition_names(schema, &mut pending);
    while let Some(name) = pending.pop() {
        if referenced.insert(name.clone())
            && let Some(definition) = definitions.get_mut(&name).and_then(Value::as_object_mut)
        {
            collect_definition_names(definition, &mut pending);
        }
    }
    definitions.retain(|name, _| referenced.contains(name));
    if !definitions.is_empty() {
        schema.insert(keyword::DEFS.to_owned(), Value::Object(definitions));
    }
}

fn collect_definition_names(schema: &mut Map<String, Value>, names: &mut Vec<String>) {
    let mut pending = vec![schema];
    while let Some(syntax_element) = pending.pop() {
        if let Some(reference) = syntax_element.get(keyword::REF).and_then(Value::as_str)
            && let Some(pointer) = reference.strip_prefix("#/$defs/")
            && let Some(name) = pointer.split('/').next()
        {
            names.push(name.replace("~1", "/").replace("~0", "~"));
        }
        pending.extend(subschemas(syntax_element));
    }
}

/// The subschemas one schema object holds directly.
fn subschemas(syntax_element: &mut Map<String, Value>) -> Vec<&mut Map<String, Value>> {
    let mut found = Vec::new();
    for (name, value) in syntax_element {
        let name = name.as_str();
        if SINGLE_SUBSCHEMA_KEYWORDS.contains(&name) {
            found.extend(value.as_object_mut());
        } else if LISTED_SUBSCHEMA_KEYWORDS.contains(&name) {
            let children = value.as_array_mut().into_iter().flatten();
            found.extend(children.filter_map(Value::as_object_mut));
        } else if NAMED_SUBSCHEMA_KEYWORDS.contains(&name) {
            let children = value.as_object_mut().into_iter().flat_map(Map::values_mut);
            found.extend(children.filter_map(Value::as_object_mut));
        }
    }
    found
}

/// Strips the `null` arm from each property `object` declares and does not require.
fn strip_unrequired_null_arms(object: &mut Map<String, Value>) {
    let required = string_values(
        object
            .get(keyword::REQUIRED)
            .and_then(Value::as_array)
            .into_iter()
            .flatten(),
    );
    let Some(properties) = object
        .get_mut(keyword::PROPERTIES)
        .and_then(Value::as_object_mut)
    else {
        return;
    };
    properties
        .iter_mut()
        .filter(|(name, _)| !required.contains(name))
        .filter_map(|(_, property)| property.as_object_mut())
        .for_each(strip_null_arm);
}

/// Removes the `null` arm from one property schema, in each form schemars writes it: a
/// `null` entry in a `type` list, a `null` value in an `enum`, and a `{"type": "null"}`
/// branch of an `anyOf`. A schema that accepts `null` alone keeps it.
fn strip_null_arm(property: &mut Map<String, Value>) {
    strip_null_type(property);
    strip_null_value(property);
    strip_null_branch(property);
}

/// Drops `null` from a `type` list naming another type, and writes a single remaining type
/// as the plain string schemars writes for a required field.
fn strip_null_type(property: &mut Map<String, Value>) {
    let Some(Value::Array(kinds)) = property.get_mut(keyword::TYPE) else {
        return;
    };
    let is_null = |kind: &Value| kind.as_str() == Some(keyword::NULL);
    if kinds.iter().all(is_null) {
        return;
    }
    kinds.retain(|kind| !is_null(kind));
    if kinds.len() == 1 {
        let kind = kinds.remove(0);
        property.insert(keyword::TYPE.to_owned(), kind);
    }
}

/// Drops `null` from an `enum` holding another value.
fn strip_null_value(property: &mut Map<String, Value>) {
    let Some(Value::Array(values)) = property.get_mut(keyword::ENUM) else {
        return;
    };
    if values.iter().all(Value::is_null) {
        return;
    }
    values.retain(|value| !value.is_null());
}

/// Drops the `null` branch from an `anyOf` holding another branch. A single remaining
/// branch merges into the property the way schemars writes a required reference, as
/// `$ref` beside the property's `description`, unless the two share a keyword.
fn strip_null_branch(property: &mut Map<String, Value>) {
    let Some(Value::Array(branches)) = property.get(keyword::ANY_OF) else {
        return;
    };
    let kept: Vec<Value> = branches
        .iter()
        .filter(|branch| !is_null_schema(branch))
        .cloned()
        .collect();
    if kept.is_empty() || kept.len() == branches.len() {
        return;
    }
    match <[Value; 1]>::try_from(kept) {
        Ok([Value::Object(branch)]) if branch.keys().all(|key| !property.contains_key(key)) => {
            property.remove(keyword::ANY_OF);
            property.extend(branch);
        }
        Ok(kept) => {
            property.insert(keyword::ANY_OF.to_owned(), Value::Array(kept.into()));
        }
        Err(kept) => {
            property.insert(keyword::ANY_OF.to_owned(), Value::Array(kept));
        }
    }
}

/// The serde property name of one model field, proven against the model:
/// this fails to compile when the field is renamed or removed. Serde-level
/// renames are caught by [`tests::rule_properties_exist_in_model_schemas`].
macro_rules! property {
    ($owner:ty, $field:ident) => {{
        const _: fn(&$owner) = |owner: &$owner| {
            let _ = &owner.$field;
        };
        stringify!($field)
    }};
}

// The form a `[languages.<identity>]` table key takes: a language name, or a name and a
// dialect joined by `:`. Owned by `Language` (`crate::read::LANGUAGE_IDENTITY_PATTERN`),
// since it is the same grammar `Language`'s own wire form advertises; acceptance decodes
// the key through `Language::from_identity_segment` and refuses anything else, so the
// schema states the same form for editors reading `rift.toml` before the server does.
use crate::read::LANGUAGE_IDENTITY_PATTERN;

/// The form an `[lsp.<name>]` table key takes: one language word, with no
/// dialect. Acceptance refuses a name carrying `:`, because a process name
/// is not a language identity.
const LSP_NAME_PATTERN: &str = r"^[a-z][a-z0-9._-]*$";

/// The Rift extension keyword stating an accepted range schema validation
/// cannot compare itself: the bounds of a string-spelled `ByteSize` or
/// `Duration` key.
const RIFT_RANGE: &str = "rift:range";

/// The serde tag property of [`SearchHitTarget`](crate::read::SearchHitTarget),
/// pinned by [`tests::tagged_union_tags_exist_in_generated_schemas`].
const SEARCH_HIT_TARGET_TAG: &str = "target";
/// Its file tag value, pinned by the same test.
const SEARCH_HIT_FILE: &str = "file";

/// Appends `clause` to the `composition` array of `schema`, creating the
/// array on first use so several rules can target the same keyword.
fn append(schema: &mut Schema, clause: Value) {
    let clauses = schema
        .ensure_object()
        .entry(keyword::ALL_OF)
        .or_insert_with(|| Value::Array(Vec::new()));
    if let Value::Array(values) = clauses {
        values.push(clause);
    }
}

/// A single-keyword clause, consuming its already-built subclause.
fn keyed(key: &str, value: Value) -> Value {
    let mut clause = Map::new();
    clause.insert(key.to_owned(), value);
    Value::Object(clause)
}

/// A clause satisfied when every named property is present.
fn requires(properties: &[&str]) -> Value {
    json!({ keyword::REQUIRED: properties })
}

/// A clause satisfied when `clause` is not.
fn not(clause: Value) -> Value {
    keyed(keyword::NOT, clause)
}

/// A clause satisfied when at least one of `clauses` is.
fn any_of(clauses: Vec<Value>) -> Value {
    keyed(keyword::ANY_OF, Value::Array(clauses))
}

/// A clause satisfied when exactly one of `clauses` is.
fn one_of(clauses: Vec<Value>) -> Value {
    keyed(keyword::ONE_OF, Value::Array(clauses))
}

/// A clause constraining named properties, each by its own subclause.
fn properties(entries: Vec<(&str, Value)>) -> Value {
    let mut map = Map::new();
    for (name, clause) in entries {
        map.insert(name.to_owned(), clause);
    }
    keyed(keyword::PROPERTIES, Value::Object(map))
}

/// A conditional clause: where `condition` holds, `outcome` must hold.
fn when(condition: Value, outcome: Value) -> Value {
    let mut clause = Map::new();
    clause.insert(keyword::IF.to_owned(), condition);
    clause.insert(keyword::THEN.to_owned(), outcome);
    Value::Object(clause)
}

/// A negative conditional clause: anywhere `condition` fails, `alternative`
/// must hold. It carries no `then` arm, so where the condition holds the
/// clause imposes nothing.
fn otherwise(condition: Value, alternative: Value) -> Value {
    let mut clause = Map::new();
    clause.insert(keyword::IF.to_owned(), condition);
    clause.insert(keyword::ELSE.to_owned(), alternative);
    Value::Object(clause)
}

/// One clause carrying several keyword facets at once, shallow-merging
/// single-keyword clauses such as [`properties`] with [`requires`].
fn merged(clauses: Vec<Value>) -> Value {
    let mut map = Map::new();
    for clause in clauses {
        if let Value::Object(facets) = clause {
            map.extend(facets);
        }
    }
    Value::Object(map)
}

/// A subclause pinning a property to the wire form of one model value.
fn constant<T: Serialize>(value: &T) -> Value {
    json!({ keyword::CONST: wire(value) })
}

/// The same clause, carrying a reader-facing description.
fn described(description: &str, mut clause: Value) -> Value {
    if let Some(object) = clause.as_object_mut() {
        object.insert(
            keyword::DESCRIPTION.to_owned(),
            Value::String(description.to_owned()),
        );
    }
    clause
}

/// The wire form of one model value, serialized by the model itself.
fn wire<T: Serialize>(value: &T) -> Value {
    serde_json::to_value(value)
        .unwrap_or_else(|error| unreachable!("wire models serialize to JSON values: {error}"))
}

/// A `rift:range` value: the smallest and largest accepted spelling, both
/// serialized by the value type itself.
fn range<T: Serialize>(min: &T, max: &T) -> Value {
    json!({ "min": wire(min), "max": wire(max) })
}

/// Adds `annotation` under `key` on one named property of the object schema
/// `owner` carries under [`keyword::PROPERTIES`].
fn annotate_property_in(owner: &mut Map<String, Value>, name: &str, key: &str, annotation: Value) {
    let property = owner
        .get_mut(keyword::PROPERTIES)
        .and_then(|properties| properties.get_mut(name))
        .and_then(Value::as_object_mut);
    if let Some(property) = property {
        property.insert(key.to_owned(), annotation);
    }
}

/// Adds `annotation` under `key` on one named property of `schema`, for
/// extension keywords that ride a property's own clause.
fn annotate_property(schema: &mut Schema, name: &str, key: &str, annotation: Value) {
    annotate_property_in(schema.ensure_object(), name, key, annotation);
}

/// Retains full symbol facts within the artifact's aggregate and complete-record byte bounds.
/// Artifact consumers check those bounds before parsing and restoration. Public reads
/// retain their independent character bound.
pub(crate) fn artifact_objects_schema(generator: &mut schemars::SchemaGenerator) -> Schema {
    let mut object = <crate::read::Symbol as schemars::JsonSchema>::json_schema(generator);
    if let Some(name) = object
        .ensure_object()
        .get_mut(keyword::PROPERTIES)
        .and_then(|properties| properties.get_mut(property!(crate::read::Symbol, name)))
        .and_then(Value::as_object_mut)
    {
        name.remove(keyword::MAX_LENGTH);
    }
    schemars::json_schema!({"type": "array", "items": object.to_value()})
}

/// The closed set `[search] default_scope` takes, each scope in its wire form. The set is
/// [`SEARCH_DEFAULT_SCOPES`](crate::configuration::SEARCH_DEFAULT_SCOPES), which acceptance
/// enforces: [`SearchScope`](crate::read::SearchScope)'s own schema also admits the project
/// and profile scopes a default cannot select.
pub(crate) fn default_scope_schema(_: &mut schemars::SchemaGenerator) -> Schema {
    let accepted: Vec<Value> = crate::configuration::SEARCH_DEFAULT_SCOPES
        .iter()
        .map(wire)
        .collect();
    schemars::json_schema!({ keyword::TYPE: keyword::STRING, keyword::ENUM: accepted })
}

/// States `default: []` on each named array property: schemars omits `default` when a
/// field's `skip_serializing_if` predicate matches its own `#[serde(default)]` value, the
/// case for every empty-collection field this rule targets (proven by
/// [`tests::schemars_omits_default_when_it_matches_skip_serializing_if`]).
fn declare_empty_array_defaults(schema: &mut Schema, names: &[&str]) {
    for name in names {
        annotate_property(schema, name, keyword::DEFAULT, json!([]));
    }
}

/// States `default: {}` on each named map property, the [`Extensions`](crate::read::Extensions)
/// form of [`declare_empty_array_defaults`].
fn declare_empty_object_defaults(schema: &mut Schema, names: &[&str]) {
    for name in names {
        annotate_property(schema, name, keyword::DEFAULT, json!({}));
    }
}

/// The object schema for one arm of a tagged union, selected by its constant `tag` value.
/// [`SearchHit`](crate::search::SearchHit)'s struct variants generate as inline
/// `oneOf` object schemas rather than `$defs` entries, so a variant-scoped default has
/// nowhere else to attach.
fn tagged_union_arm<'schema>(
    schema: &'schema mut Schema,
    tag: &str,
    value: &str,
) -> Option<&'schema mut Map<String, Value>> {
    schema
        .ensure_object()
        .get_mut(keyword::ONE_OF)
        .and_then(Value::as_array_mut)
        .and_then(|arms| {
            arms.iter_mut()
                .find(|arm| arm[keyword::PROPERTIES][tag][keyword::CONST] == json!(value))
        })
        .and_then(Value::as_object_mut)
}

/// A workspace configuration states entry caps on its language and LSP maps.
pub fn declare_workspace_contract(schema: &mut Schema) {
    use crate::configuration::{
        LANGUAGES_MAX, LSP_CONFIGURATIONS_MAX, PROFILE_COUNT_MAX, WorkspaceConfiguration,
    };
    for (name, accepted) in [
        (
            property!(WorkspaceConfiguration, languages),
            LANGUAGES_MAX as u64,
        ),
        (
            property!(WorkspaceConfiguration, lsp),
            LSP_CONFIGURATIONS_MAX as u64,
        ),
        (
            property!(WorkspaceConfiguration, profiles),
            PROFILE_COUNT_MAX as u64,
        ),
    ] {
        annotate_property(schema, name, keyword::MAX_PROPERTIES, json!(accepted));
    }
    for (name, pattern) in [
        (
            property!(WorkspaceConfiguration, languages),
            LANGUAGE_IDENTITY_PATTERN,
        ),
        (property!(WorkspaceConfiguration, lsp), LSP_NAME_PATTERN),
    ] {
        annotate_property(
            schema,
            name,
            keyword::PROPERTY_NAMES,
            json!({ keyword::PATTERN: pattern }),
        );
    }
    annotate_property(
        schema,
        property!(WorkspaceConfiguration, profiles),
        keyword::PROPERTY_NAMES,
        json!({"pattern": "^[a-z][a-z0-9_-]*$", "maxLength": crate::identity::SYMBOL_FQDN_BYTES_MAX - "local:".len(), "not": {"enum": ["local", "global", "all"]}}),
    );
}

/// An [`ExecutionConfiguration`](crate::configuration::ExecutionConfiguration)
/// states each `ByteSize` and `Duration` ceiling as `rift:range` on its key:
/// schema validation alone cannot compare `"16kb"` against a ceiling, so
/// the server enforces the bound at load and the schema carries it for
/// readers.
pub fn declare_execution_ranges(schema: &mut Schema) {
    use crate::configuration::{
        ByteSize, Duration, EXECUTION_CODE_BYTES_MAX, EXECUTION_OUTPUT_BYTES_MAX,
        EXECUTION_TIMEOUT_MS_MAX, ExecutionConfiguration,
    };
    let ranges = [
        (
            property!(ExecutionConfiguration, max_code),
            range(
                &ByteSize::from_bytes(1),
                &ByteSize::from_bytes(EXECUTION_CODE_BYTES_MAX),
            ),
        ),
        (
            property!(ExecutionConfiguration, max_timeout),
            range(
                &Duration::from_millis(1),
                &Duration::from_millis(EXECUTION_TIMEOUT_MS_MAX),
            ),
        ),
        (
            property!(ExecutionConfiguration, max_output),
            range(
                &ByteSize::from_bytes(0),
                &ByteSize::from_bytes(EXECUTION_OUTPUT_BYTES_MAX),
            ),
        ),
    ];
    for (name, accepted) in ranges {
        annotate_property(schema, name, RIFT_RANGE, accepted);
    }
}

/// A [`SyntaxConfiguration`](crate::configuration::SyntaxConfiguration)
/// states its `ByteSize` ceiling as `rift:range` on the key: schema
/// validation alone cannot compare `"64mb"` against a ceiling, so the server
/// enforces the bound at load and the schema carries it for readers.
pub fn declare_syntax_ranges(schema: &mut Schema) {
    use crate::configuration::{ByteSize, SYNTAX_FILE_BYTES_MAX, SyntaxConfiguration};
    annotate_property(
        schema,
        property!(SyntaxConfiguration, max_file),
        RIFT_RANGE,
        range(
            &ByteSize::from_bytes(1),
            &ByteSize::from_bytes(SYNTAX_FILE_BYTES_MAX),
        ),
    );
}

/// A [`HistoryConfiguration`](crate::configuration::HistoryConfiguration) states its
/// `ByteSize` bounds as `rift:range` on the key, and the release rule the server
/// enforces at load: `selective` names at least one release, and no other strategy names
/// any.
pub fn declare_history_ranges(schema: &mut Schema) {
    use crate::configuration::{
        ByteSize, HISTORY_BATCH_BYTES_MAX, HISTORY_BATCH_BYTES_MIN, HistoryConfiguration,
        HistoryStrategy,
    };
    annotate_property(
        schema,
        property!(HistoryConfiguration, batch_size),
        RIFT_RANGE,
        range(
            &ByteSize::from_bytes(HISTORY_BATCH_BYTES_MIN),
            &ByteSize::from_bytes(HISTORY_BATCH_BYTES_MAX),
        ),
    );
    let strategy = property!(HistoryConfiguration, strategy);
    let releases = property!(HistoryConfiguration, releases);
    let selective = merged(vec![
        requires(&[strategy]),
        properties(vec![(strategy, constant(&HistoryStrategy::Selective))]),
    ]);
    append(
        schema,
        described(
            "providers.history.strategy selective names at least one release",
            when(
                selective.clone(),
                merged(vec![
                    requires(&[releases]),
                    properties(vec![(releases, json!({ keyword::MIN_ITEMS: 1 }))]),
                ]),
            ),
        ),
    );
    append(
        schema,
        described(
            "providers.history.releases belongs to strategy selective alone",
            otherwise(
                selective,
                properties(vec![(releases, json!({ keyword::MAX_ITEMS: 0 }))]),
            ),
        ),
    );
}

/// A [`ServerConfiguration`](crate::configuration::ServerConfiguration)
/// states its `Duration` ceiling as `rift:range` on the key: schema
/// validation alone cannot compare `"30s"` against a ceiling, so the server
/// enforces the bound at load and the schema carries it for readers.
pub fn declare_server_ranges(schema: &mut Schema) {
    use crate::configuration::{
        Duration, SERVER_IDLE_TIMEOUT_MS_MAX, SERVER_IDLE_TIMEOUT_MS_MIN,
        SERVER_QUEUE_TIMEOUT_MS_MAX, SERVER_READINESS_TIMEOUT_MS_MAX,
        SERVER_READINESS_TIMEOUT_MS_MIN, SERVER_VALIDATION_INTERVAL_MS_MAX,
        SERVER_VALIDATION_INTERVAL_MS_MIN, SERVER_VERSION_CONTROL_TIMEOUT_MS_MAX,
        ServerConfiguration,
    };
    annotate_property(
        schema,
        property!(ServerConfiguration, worker_queue_timeout),
        RIFT_RANGE,
        range(
            &Duration::from_millis(1),
            &Duration::from_millis(SERVER_QUEUE_TIMEOUT_MS_MAX),
        ),
    );
    annotate_property(
        schema,
        property!(ServerConfiguration, idle_timeout),
        RIFT_RANGE,
        range(
            &Duration::from_millis(SERVER_IDLE_TIMEOUT_MS_MIN),
            &Duration::from_millis(SERVER_IDLE_TIMEOUT_MS_MAX),
        ),
    );
    annotate_property(
        schema,
        property!(ServerConfiguration, readiness_timeout),
        RIFT_RANGE,
        range(
            &Duration::from_millis(SERVER_READINESS_TIMEOUT_MS_MIN),
            &Duration::from_millis(SERVER_READINESS_TIMEOUT_MS_MAX),
        ),
    );
    annotate_property(
        schema,
        property!(ServerConfiguration, validation_interval),
        RIFT_RANGE,
        range(
            &Duration::from_millis(SERVER_VALIDATION_INTERVAL_MS_MIN),
            &Duration::from_millis(SERVER_VALIDATION_INTERVAL_MS_MAX),
        ),
    );
    annotate_property(
        schema,
        property!(ServerConfiguration, version_control_timeout),
        RIFT_RANGE,
        range(
            &Duration::from_millis(1),
            &Duration::from_millis(SERVER_VERSION_CONTROL_TIMEOUT_MS_MAX),
        ),
    );
    append(
        schema,
        described(
            "server.port and server.port_range are mutually exclusive",
            not(requires(&[
                property!(ServerConfiguration, port),
                property!(ServerConfiguration, port_range),
            ])),
        ),
    );
}

/// A [`SearchConfiguration`](crate::configuration::SearchConfiguration) states its
/// `Duration` and `ByteSize` bounds as `rift:range` on each key: schema validation alone
/// cannot compare `"1s"` or `"1mb"` against a ceiling, so the server enforces the bounds at
/// load and the schema carries them for readers.
pub fn declare_search_ranges(schema: &mut Schema) {
    use crate::configuration::{
        ByteSize, Duration, SEARCH_BUSY_TIMEOUT_MS_MAX, SEARCH_BUSY_TIMEOUT_MS_MIN,
        SEARCH_JOURNAL_SIZE_LIMIT_BYTES_MAX, SEARCH_JOURNAL_SIZE_LIMIT_BYTES_MIN,
        SEARCH_PATTERN_COMPILED_BYTES_MAX, SEARCH_PATTERN_COMPILED_BYTES_MIN,
        SEARCH_PATTERN_VERIFIED_BYTES_MAX, SEARCH_PATTERN_VERIFIED_BYTES_MIN, SearchConfiguration,
    };
    annotate_property(
        schema,
        property!(SearchConfiguration, busy_timeout),
        RIFT_RANGE,
        range(
            &Duration::from_millis(SEARCH_BUSY_TIMEOUT_MS_MIN),
            &Duration::from_millis(SEARCH_BUSY_TIMEOUT_MS_MAX),
        ),
    );
    annotate_property(
        schema,
        property!(SearchConfiguration, journal_size_limit),
        RIFT_RANGE,
        range(
            &ByteSize::from_bytes(SEARCH_JOURNAL_SIZE_LIMIT_BYTES_MIN),
            &ByteSize::from_bytes(SEARCH_JOURNAL_SIZE_LIMIT_BYTES_MAX),
        ),
    );
    annotate_property(
        schema,
        property!(SearchConfiguration, pattern_compiled_size),
        RIFT_RANGE,
        range(
            &ByteSize::from_bytes(SEARCH_PATTERN_COMPILED_BYTES_MIN),
            &ByteSize::from_bytes(SEARCH_PATTERN_COMPILED_BYTES_MAX),
        ),
    );
    annotate_property(
        schema,
        property!(SearchConfiguration, pattern_verified_size),
        RIFT_RANGE,
        range(
            &ByteSize::from_bytes(SEARCH_PATTERN_VERIFIED_BYTES_MIN),
            &ByteSize::from_bytes(SEARCH_PATTERN_VERIFIED_BYTES_MAX),
        ),
    );
}

/// A [`QueryConfiguration`](crate::query::QueryConfiguration) states its `ByteSize` bounds
/// as `rift:range` on each key: schema validation alone cannot compare `"1mb"` against a
/// ceiling, so the server enforces the bounds at load and the schema carries them for readers.
pub fn declare_query_ranges(schema: &mut Schema) {
    use crate::configuration::ByteSize;
    use crate::query::{QUERY_RETAINED_BYTES_MAX, QUERY_RETAINED_BYTES_MIN, QueryConfiguration};
    annotate_property(
        schema,
        property!(QueryConfiguration, retained_size),
        RIFT_RANGE,
        range(
            &ByteSize::from_bytes(QUERY_RETAINED_BYTES_MIN),
            &ByteSize::from_bytes(QUERY_RETAINED_BYTES_MAX),
        ),
    );
}

/// A [`TextSearchConfiguration`](crate::configuration::TextSearchConfiguration) states its
/// `ByteSize` ceiling as `rift:range` on the key: schema validation alone cannot compare
/// `"1mb"` against a ceiling, so the server enforces the bound at load and the schema carries
/// it for readers.
pub fn declare_text_ranges(schema: &mut Schema) {
    use crate::configuration::{
        ByteSize, TEXT_CHUNK_BYTES_MAX, TEXT_CHUNK_BYTES_MIN, TextSearchConfiguration,
    };
    annotate_property(
        schema,
        property!(TextSearchConfiguration, max_chunk),
        RIFT_RANGE,
        range(
            &ByteSize::from_bytes(TEXT_CHUNK_BYTES_MIN),
            &ByteSize::from_bytes(TEXT_CHUNK_BYTES_MAX),
        ),
    );
}

/// A [`LexicalSearchConfiguration`](crate::configuration::LexicalSearchConfiguration)
/// states each `ByteSize` bound as `rift:range` on its key: schema validation alone cannot
/// compare `"1gb"` against a ceiling, so the server enforces the bounds at load and the
/// schema carries them for readers.
pub fn declare_lexical_ranges(schema: &mut Schema) {
    use crate::configuration::{
        ByteSize, LEXICAL_CONTENT_BYTES_MAX, LEXICAL_CONTENT_BYTES_MIN,
        LEXICAL_DOCUMENTATION_BYTES_MAX, LEXICAL_DOCUMENTATION_BYTES_MIN, LEXICAL_MMAP_BYTES_MAX,
        LEXICAL_TRANSACTION_BYTES_MAX, LEXICAL_TRANSACTION_BYTES_MIN, LexicalSearchConfiguration,
    };
    for (property, minimum, maximum) in [
        (
            property!(LexicalSearchConfiguration, max_content),
            LEXICAL_CONTENT_BYTES_MIN,
            LEXICAL_CONTENT_BYTES_MAX,
        ),
        (
            property!(LexicalSearchConfiguration, max_documentation),
            LEXICAL_DOCUMENTATION_BYTES_MIN,
            LEXICAL_DOCUMENTATION_BYTES_MAX,
        ),
    ] {
        annotate_property(
            schema,
            property,
            RIFT_RANGE,
            range(
                &ByteSize::from_bytes(minimum),
                &ByteSize::from_bytes(maximum),
            ),
        );
    }
    annotate_property(
        schema,
        property!(LexicalSearchConfiguration, transaction_size),
        RIFT_RANGE,
        range(
            &ByteSize::from_bytes(LEXICAL_TRANSACTION_BYTES_MIN),
            &ByteSize::from_bytes(LEXICAL_TRANSACTION_BYTES_MAX),
        ),
    );
    annotate_property(
        schema,
        property!(LexicalSearchConfiguration, mmap_size),
        RIFT_RANGE,
        range(
            &ByteSize::from_bytes(0),
            &ByteSize::from_bytes(LEXICAL_MMAP_BYTES_MAX),
        ),
    );
}

/// Advertises the accepted archive byte bounds on each quantity key.
pub fn declare_archive_ranges(schema: &mut Schema) {
    use crate::configuration::{
        ARCHIVE_BYTES_MAX, ARCHIVE_EXTENSION_BYTES_MAX, ArchiveConfiguration, ByteSize,
    };
    for (property, maximum) in [
        (
            property!(ArchiveConfiguration, compressed_size),
            ARCHIVE_BYTES_MAX,
        ),
        (
            property!(ArchiveConfiguration, expanded_size),
            ARCHIVE_BYTES_MAX,
        ),
        (
            property!(ArchiveConfiguration, member_size),
            ARCHIVE_BYTES_MAX,
        ),
        (
            property!(ArchiveConfiguration, extension_size),
            ARCHIVE_EXTENSION_BYTES_MAX,
        ),
    ] {
        annotate_property(
            schema,
            property,
            RIFT_RANGE,
            range(&ByteSize::from_bytes(1), &ByteSize::from_bytes(maximum)),
        );
    }
}

/// Advertises the accepted documentation byte bounds on each quantity key.
pub fn declare_documentation_ranges(schema: &mut Schema) {
    use crate::configuration::ByteSize;
    use crate::documentation::{
        DOCUMENTATION_SOURCE_BYTES_CEILING, DOCUMENTATION_TEXT_BYTES_CEILING,
        DOCUMENTATION_TOTAL_BYTES_CEILING, DocumentationConfiguration,
    };
    for (property, maximum) in [
        (
            property!(DocumentationConfiguration, max_file),
            u64::from(DOCUMENTATION_SOURCE_BYTES_CEILING),
        ),
        (
            property!(DocumentationConfiguration, max_total),
            DOCUMENTATION_TOTAL_BYTES_CEILING,
        ),
        (
            property!(DocumentationConfiguration, max_text),
            u64::from(DOCUMENTATION_TEXT_BYTES_CEILING),
        ),
    ] {
        annotate_property(
            schema,
            property,
            RIFT_RANGE,
            range(&ByteSize::from_bytes(1), &ByteSize::from_bytes(maximum)),
        );
    }
}

/// A [`SourceConfiguration`](crate::source::SourceConfiguration) states its `ByteSize`
/// bound as `rift:range` on the key: schema validation alone cannot compare `"512mb"`
/// against a ceiling, so the server enforces the bound at load and the schema carries it
/// for readers.
pub fn declare_source_ranges(schema: &mut Schema) {
    use crate::configuration::ByteSize;
    use crate::source::{
        SOURCE_WORKSPACE_BYTES_MAX, SOURCE_WORKSPACE_BYTES_MIN, SourceConfiguration,
    };
    annotate_property(
        schema,
        property!(SourceConfiguration, workspace_size),
        RIFT_RANGE,
        range(
            &ByteSize::from_bytes(SOURCE_WORKSPACE_BYTES_MIN),
            &ByteSize::from_bytes(SOURCE_WORKSPACE_BYTES_MAX),
        ),
    );
}

/// Advertises retained-source quantities accepted by exact-package publication.
pub fn declare_package_ranges(schema: &mut Schema) {
    use crate::configuration::{ByteSize, PackageConfiguration};
    use crate::index::PACKAGE_SOURCE_BYTES_CEILING;
    annotate_property(
        schema,
        property!(PackageConfiguration, retained_source),
        RIFT_RANGE,
        range(
            &ByteSize::from_bytes(1),
            &ByteSize::from_bytes(u64::from(PACKAGE_SOURCE_BYTES_CEILING)),
        ),
    );
    annotate_property(
        schema,
        property!(PackageConfiguration, retained_total),
        RIFT_RANGE,
        range(&ByteSize::from_bytes(1), &ByteSize::from_bytes(u64::MAX)),
    );
}

/// Advertises dependency file and toolchain-output admission ranges.
pub fn declare_dependencies_collection_ranges(schema: &mut Schema) {
    use crate::configuration::ByteSize;
    use crate::dependencies::{
        DEPENDENCIES_COLLECTION_BYTES_MAX, DEPENDENCIES_COLLECTION_OUTPUT_MAX,
        DependenciesCollectionConfiguration,
    };
    for field in [
        property!(DependenciesCollectionConfiguration, lockfile_size),
        property!(DependenciesCollectionConfiguration, pin_size),
        property!(DependenciesCollectionConfiguration, project_size),
        property!(DependenciesCollectionConfiguration, record_size),
    ] {
        annotate_property(
            schema,
            field,
            RIFT_RANGE,
            range(
                &ByteSize::from_bytes(1),
                &ByteSize::from_bytes(DEPENDENCIES_COLLECTION_BYTES_MAX),
            ),
        );
    }
    annotate_property(
        schema,
        property!(DependenciesCollectionConfiguration, toolchain_output),
        RIFT_RANGE,
        range(
            &ByteSize::from_bytes(1),
            &ByteSize::from_bytes(DEPENDENCIES_COLLECTION_OUTPUT_MAX),
        ),
    );
}

/// A [`DependenciesConfiguration`](crate::dependencies::DependenciesConfiguration) states
/// its `command_timeout` bounds as `rift:range` on the key: schema validation alone cannot
/// compare `"2m"` against a ceiling, so the server enforces the bounds at load and the
/// schema carries them for readers.
pub fn declare_dependencies_ranges(schema: &mut Schema) {
    use crate::configuration::Duration;
    use crate::dependencies::{
        DEPENDENCIES_COMMAND_TIMEOUT_MS_MAX, DEPENDENCIES_COMMAND_TIMEOUT_MS_MIN,
        DependenciesConfiguration,
    };
    annotate_property(
        schema,
        property!(DependenciesConfiguration, command_timeout),
        RIFT_RANGE,
        range(
            &Duration::from_millis(DEPENDENCIES_COMMAND_TIMEOUT_MS_MIN),
            &Duration::from_millis(DEPENDENCIES_COMMAND_TIMEOUT_MS_MAX),
        ),
    );
}

/// A [`LogsConfiguration`](crate::configuration::LogsConfiguration) states its
/// `Duration` and `ByteSize` floors and ceilings as `rift:range` on quantity fields:
/// schema validation alone cannot compare `"1s"` or
/// `"1mb"` against a bound, so the server enforces them at load and the schema carries
/// them for readers.
pub fn declare_logs_ranges(schema: &mut Schema) {
    use crate::configuration::{
        ByteSize, Duration, LOGS_DELIVERY_MS_MAX, LOGS_DELIVERY_MS_MIN, LOGS_STALL_DELAY_MS_MAX,
        LOGS_STALL_DELAY_MS_MIN, LOGS_STDERR_BYTES_MAX, LOGS_STDERR_BYTES_MIN, LogsConfiguration,
    };
    for property in [
        property!(LogsConfiguration, flush_interval),
        property!(LogsConfiguration, retry_interval),
    ] {
        annotate_property(
            schema,
            property,
            RIFT_RANGE,
            range(
                &Duration::from_millis(LOGS_DELIVERY_MS_MIN),
                &Duration::from_millis(LOGS_DELIVERY_MS_MAX),
            ),
        );
    }
    annotate_property(
        schema,
        property!(LogsConfiguration, stall_delay),
        RIFT_RANGE,
        range(
            &Duration::from_millis(LOGS_STALL_DELAY_MS_MIN),
            &Duration::from_millis(LOGS_STALL_DELAY_MS_MAX),
        ),
    );
    annotate_property(
        schema,
        property!(LogsConfiguration, stderr_limit),
        RIFT_RANGE,
        range(
            &ByteSize::from_bytes(LOGS_STDERR_BYTES_MIN),
            &ByteSize::from_bytes(LOGS_STDERR_BYTES_MAX),
        ),
    );
}

/// An [`LspConfiguration`](crate::configuration::LspConfiguration)
/// states its `Duration` and `ByteSize` ceilings as `rift:range` on their
/// keys: schema validation alone cannot compare `"30s"` or `"4kb"` against
/// a ceiling, so the server enforces the bound at load and the schema
/// carries it for readers.
pub fn declare_lsp_ranges(schema: &mut Schema) {
    use crate::configuration::{
        ByteSize, Duration, LSP_ENVIRONMENT_ENTRIES_MAX, LSP_OUTPUT_BYTES_MAX,
        LSP_OUTPUT_BYTES_MIN, LSP_REQUEST_TIMEOUT_MS_MAX, LSP_REQUEST_TIMEOUT_MS_MIN,
        LSP_SETTLE_DELAY_MS_MAX, LSP_SETTLE_DELAY_MS_MIN, LSP_STARTUP_TIMEOUT_MS_MAX,
        LSP_STARTUP_TIMEOUT_MS_MIN, LspConfiguration,
    };
    let ranges = [
        (
            property!(LspConfiguration, startup_timeout),
            range(
                &Duration::from_millis(LSP_STARTUP_TIMEOUT_MS_MIN),
                &Duration::from_millis(LSP_STARTUP_TIMEOUT_MS_MAX),
            ),
        ),
        (
            property!(LspConfiguration, request_timeout),
            range(
                &Duration::from_millis(LSP_REQUEST_TIMEOUT_MS_MIN),
                &Duration::from_millis(LSP_REQUEST_TIMEOUT_MS_MAX),
            ),
        ),
        (
            property!(LspConfiguration, settle_delay),
            range(
                &Duration::from_millis(LSP_SETTLE_DELAY_MS_MIN),
                &Duration::from_millis(LSP_SETTLE_DELAY_MS_MAX),
            ),
        ),
        (
            property!(LspConfiguration, output_limit),
            range(
                &ByteSize::from_bytes(LSP_OUTPUT_BYTES_MIN),
                &ByteSize::from_bytes(LSP_OUTPUT_BYTES_MAX),
            ),
        ),
    ];
    for (name, accepted) in ranges {
        annotate_property(schema, name, RIFT_RANGE, accepted);
    }
    annotate_property(
        schema,
        property!(LspConfiguration, environment),
        keyword::MAX_PROPERTIES,
        json!(LSP_ENVIRONMENT_ENTRIES_MAX),
    );
    annotate_property(
        schema,
        property!(LspConfiguration, initialization_options),
        keyword::TYPE,
        json!("object"),
    );
}

/// A [`PackageContextEntry`](crate::dependencies::PackageContextEntry) states exactly
/// one version selector: the `version` a lockfile pins, or the `requirement` a manifest
/// declares. The context builder enforces the same rule, so a manifest-only package
/// never carries an invented resolved version.
pub fn require_one_package_context_selector(schema: &mut Schema) {
    use crate::dependencies::PackageContextEntry;
    require_one_selector(
        schema,
        property!(PackageContextEntry, version),
        property!(PackageContextEntry, requirement),
    );
}

/// A [`ConfiguredPackage`](crate::dependencies::ConfiguredPackage) states exactly one
/// version selector, the same rule [`PackageContextEntry`](crate::dependencies::PackageContextEntry)
/// carries. Acceptance enforces it before the entry reaches the context.
pub fn require_one_configured_package_selector(schema: &mut Schema) {
    use crate::dependencies::ConfiguredPackage;
    require_one_selector(
        schema,
        property!(ConfiguredPackage, version),
        property!(ConfiguredPackage, requirement),
    );
}

/// The exactly-one-selector clause both package entry models carry.
fn require_one_selector(schema: &mut Schema, version: &str, requirement: &str) {
    append(
        schema,
        one_of(vec![requires(&[version]), requires(&[requirement])]),
    );
}

/// An [`LspConfiguration`](crate::configuration::LspConfiguration) selects
/// exactly one engine: a spawned `command`, an installed `package_manager` server, or an `embedded` engine served
/// in process. Acceptance enforces the same rule, together with the
/// embedded exclusions the field docs state.
pub fn lsp_selects_one_engine(schema: &mut Schema) {
    use crate::configuration::LspConfiguration;
    let command = property!(LspConfiguration, command);
    let embedded = property!(LspConfiguration, embedded);
    let package_manager = property!(LspConfiguration, package_manager);
    append(
        schema,
        one_of(vec![
            requires(&[command]),
            requires(&[package_manager]),
            requires(&[embedded]),
        ]),
    );
}

/// A [`RetryPolicy`](crate::retry::RetryPolicy) states its `Duration`
/// bounds as `rift:range` on their keys: schema validation alone cannot
/// compare `"250ms"` against a ceiling, so the server enforces the bounds
/// at load and the schema carries them for readers.
pub fn declare_retry_ranges(schema: &mut Schema) {
    use crate::configuration::Duration;
    use crate::retry::{
        RETRY_DELAY_LIMIT_MS_MAX, RETRY_DELAY_LIMIT_MS_MIN, RETRY_DELAY_MS_MAX, RETRY_DELAY_MS_MIN,
        RetryPolicy,
    };
    let ranges = [
        (
            property!(RetryPolicy, delay),
            range(
                &Duration::from_millis(RETRY_DELAY_MS_MIN),
                &Duration::from_millis(RETRY_DELAY_MS_MAX),
            ),
        ),
        (
            property!(RetryPolicy, delay_limit),
            range(
                &Duration::from_millis(RETRY_DELAY_LIMIT_MS_MIN),
                &Duration::from_millis(RETRY_DELAY_LIMIT_MS_MAX),
            ),
        ),
    ];
    for (name, accepted) in ranges {
        annotate_property(schema, name, RIFT_RANGE, accepted);
    }
}

/// A [`RestartPolicy`](crate::retry::RestartPolicy) states its `Duration`
/// bounds as `rift:range` on the key: schema validation alone cannot
/// compare `"5m"` against a ceiling, so the server enforces the bounds at
/// load and the schema carries them for readers.
pub fn declare_restart_ranges(schema: &mut Schema) {
    use crate::configuration::Duration;
    use crate::retry::{RESTART_WINDOW_MS_MAX, RESTART_WINDOW_MS_MIN, RestartPolicy};
    annotate_property(
        schema,
        property!(RestartPolicy, window),
        RIFT_RANGE,
        range(
            &Duration::from_millis(RESTART_WINDOW_MS_MIN),
            &Duration::from_millis(RESTART_WINDOW_MS_MAX),
        ),
    );
}

/// An [`ErrorData`](crate::error::ErrorData) carries `limit` only when
/// `code` is `limit_exceeded`; any other code forbids it.
pub fn error_limit_rides_limit_exceeded(schema: &mut Schema) {
    use crate::error::{ErrorCode, ErrorData};
    let code = property!(ErrorData, code);
    let limit = property!(ErrorData, limit);
    append(
        schema,
        otherwise(
            merged(vec![
                properties(vec![(code, constant(&ErrorCode::LimitExceeded))]),
                requires(&[code]),
            ]),
            not(requires(&[limit])),
        ),
    );
}

/// A [`SearchParams`](crate::search::SearchParams) selects its result set with `query`,
/// `pattern`, `traversal`, or `change`. The server refuses a request naming none of the
/// four, so the schema states the same rule for a validating caller.
pub fn require_search_selector(schema: &mut Schema) {
    use crate::search::SearchParams;
    append(
        schema,
        described(
            "a search selects its result set with query, pattern, traversal, or change",
            any_of(vec![
                requires(&[property!(SearchParams, query)]),
                requires(&[property!(SearchParams, pattern)]),
                requires(&[property!(SearchParams, traversal)]),
                requires(&[property!(SearchParams, change)]),
            ]),
        ),
    );
}

/// A [`SearchTraversal`](crate::search::SearchTraversal) names the declaration its walk
/// starts at through `seed`, and no walk rides beside `change`: the language engine lane
/// that resolves references serves the current tree alone, and the walk from a
/// comparison's changed declarations is not served. The server enforces both halves, so
/// the schema states them for a validating caller.
pub fn require_traversal_seed(schema: &mut Schema) {
    use crate::search::{SearchParams, SearchTraversal};
    let change = property!(SearchParams, change);
    let traversal = property!(SearchParams, traversal);
    let seed = property!(SearchTraversal, seed);
    append(
        schema,
        described(
            "a traversal starts at seed",
            properties(vec![(traversal, requires(&[seed]))]),
        ),
    );
    append(
        schema,
        described(
            "a traversal never rides beside change",
            when(requires(&[change]), not(requires(&[traversal]))),
        ),
    );
}

/// A [`SearchHit`] carries `range` and `line` together or not at all, and file hits
/// always carry both.
pub fn pair_range_with_line(schema: &mut Schema) {
    let range_and_line = [property!(SearchHit, range), property!(SearchHit, line)];
    append(
        schema,
        one_of(vec![
            requires(&range_and_line),
            not(any_of(vec![
                requires(&range_and_line[..1]),
                requires(&range_and_line[1..]),
            ])),
        ]),
    );
    append(
        schema,
        when(
            properties(vec![(
                property!(SearchHit, hit),
                properties(vec![(
                    SEARCH_HIT_TARGET_TAG,
                    json!({ keyword::ENUM: [SEARCH_HIT_FILE] }),
                )]),
            )]),
            requires(&range_and_line),
        ),
    );
}

/// Analysis warnings carry a physical source unit and range together or neither.
pub fn pair_identity_unresolved_source(schema: &mut Schema) {
    let pair = ["unit", "range"];
    append(
        schema,
        when(
            properties(vec![(
                "code",
                json!({ keyword::ENUM: ["identity_unresolved", "object_unavailable"] }),
            )]),
            one_of(vec![
                requires(&pair),
                not(any_of(vec![requires(&pair[..1]), requires(&pair[1..])])),
            ]),
        ),
    );
    for (first, second) in [("unit", "range"), ("range", "unit")] {
        append(
            schema,
            when(
                properties(vec![
                    (
                        "code",
                        json!({ keyword::ENUM: ["identity_unresolved", "object_unavailable"] }),
                    ),
                    (first, json!({"type": "null"})),
                ]),
                properties(vec![(second, json!({"type": "null"}))]),
            ),
        );
    }
}

/// A [`SymbolLookupHit`](crate::read::SymbolLookupHit) addresses its declaration through
/// exactly one of `path` (a project declaration) or `unit` (a dependency or standard
/// library declaration).
pub fn symbol_lookup_hit_addresses_one_location(schema: &mut Schema) {
    use crate::read::SymbolLookupHit;
    let path = property!(SymbolLookupHit, path);
    let unit = property!(SymbolLookupHit, unit);
    append(schema, one_of(vec![requires(&[path]), requires(&[unit])]));
}

/// A [`SyntaxElement`](crate::read::SyntaxElement) states `default: []` on `kinds` and `regions`, and
/// `default: {}` on `extensions`.
pub fn declare_syntax_element_empty_defaults(schema: &mut Schema) {
    use crate::read::SyntaxElement;
    declare_empty_array_defaults(
        schema,
        &[
            property!(SyntaxElement, kinds),
            property!(SyntaxElement, regions),
        ],
    );
    declare_empty_object_defaults(schema, &[property!(SyntaxElement, extensions)]);
}

/// A [`Symbol`](crate::read::Symbol) states `default: []` on its collection fields,
/// `default: {}` on `extensions`, and `default: false` on `document_local`.
pub fn declare_symbol_empty_defaults(schema: &mut Schema) {
    use crate::read::Symbol;
    declare_empty_array_defaults(
        schema,
        &[
            property!(Symbol, kinds),
            property!(Symbol, modifiers),
            property!(Symbol, types),
            property!(Symbol, signatures),
            property!(Symbol, documentation),
        ],
    );
    declare_empty_object_defaults(schema, &[property!(Symbol, extensions)]);
    annotate_property(
        schema,
        property!(Symbol, document_local),
        keyword::DEFAULT,
        json!(false),
    );
    // `origin`'s own `#[serde(default = "default_symbol_origin", skip_serializing_if =
    // "SymbolOrigin::is_common_default")]` hits the same schemars quirk
    // `declare_empty_array_defaults` works around: the auto-embedded default is
    // suppressed because it equals what the skip predicate matches, so the common-case
    // value is stated here explicitly instead.
    annotate_property(
        schema,
        property!(Symbol, origin),
        keyword::DEFAULT,
        json!({ "location": "project", "source_kind": "authored" }),
    );
}

/// A [`Signature`](crate::read::Signature) states `default: []` on its collection fields
/// and `default: {}` on `extensions`.
pub fn declare_signature_empty_defaults(schema: &mut Schema) {
    use crate::read::Signature;
    declare_empty_array_defaults(
        schema,
        &[
            property!(Signature, links),
            property!(Signature, parameters),
            property!(Signature, returns),
            property!(Signature, type_parameters),
            property!(Signature, throws),
            property!(Signature, effects),
        ],
    );
    declare_empty_object_defaults(schema, &[property!(Signature, extensions)]);
}

/// A [`Parameter`](crate::read::Parameter) states `default: []` on `types` and
/// `default: {}` on `extensions`.
pub fn declare_parameter_empty_defaults(schema: &mut Schema) {
    use crate::read::Parameter;
    declare_empty_array_defaults(schema, &[property!(Parameter, types)]);
    declare_empty_object_defaults(schema, &[property!(Parameter, extensions)]);
}

/// An [`Edge`](crate::read::Edge) states `default: {}` on `extensions`.
/// `kinds` carries its own `minItems: 1` and is never optional, so it states no default.
pub fn declare_edge_empty_defaults(schema: &mut Schema) {
    use crate::read::Edge;
    declare_empty_object_defaults(schema, &[property!(Edge, extensions)]);
}

/// A [`TypeExpression`](crate::read::TypeExpression) states `default: {}` on `extensions`.
pub fn declare_type_expression_empty_defaults(schema: &mut Schema) {
    use crate::read::TypeExpression;
    declare_empty_object_defaults(schema, &[property!(TypeExpression, extensions)]);
}

/// A [`SymbolLookupResult`](crate::read::SymbolLookupResult) states `default: []` on `warnings`.
pub fn declare_symbol_lookup_result_empty_defaults(schema: &mut Schema) {
    use crate::read::SymbolLookupResult;
    declare_empty_array_defaults(schema, &[property!(SymbolLookupResult, warnings)]);
}

/// A [`SymbolFacets`](crate::read::SymbolFacets) states `default: []` on `warnings`. `facets`
/// and `source` are the tool's own answer and stay required.
pub fn declare_facets_result_empty_defaults(schema: &mut Schema) {
    use crate::read::SymbolFacets;
    declare_empty_array_defaults(schema, &[property!(SymbolFacets, warnings)]);
}

/// A [`SearchHit`] states `default: []` on `matched_by`.
pub fn declare_search_hit_empty_defaults(schema: &mut Schema) {
    use crate::read::SearchHit;
    declare_empty_array_defaults(schema, &[property!(SearchHit, matched_by)]);
}

/// A [`SearchResult`](crate::search::SearchResult) states `default: []` on `warnings`.
pub fn declare_search_result_empty_defaults(schema: &mut Schema) {
    use crate::search::SearchResult;
    declare_empty_array_defaults(schema, &[property!(SearchResult, warnings)]);
}

/// [`SearchHitTarget`](crate::read::SearchHitTarget)'s `file` arm states `default: []` on
/// `languages`.
pub fn declare_search_hit_target_file_empty_defaults(schema: &mut Schema) {
    const SEARCH_HIT_TARGET_LANGUAGES: &str = "languages";
    if let Some(arm) = tagged_union_arm(schema, SEARCH_HIT_TARGET_TAG, SEARCH_HIT_FILE) {
        annotate_property_in(
            arm,
            SEARCH_HIT_TARGET_LANGUAGES,
            keyword::DEFAULT,
            json!([]),
        );
    }
}

/// A [`Diagnostic`](crate::diagnostic::Diagnostic) states `default: []` on `related` and
/// `tags`, and `default: {}` on `extensions`.
pub fn declare_diagnostic_empty_defaults(schema: &mut Schema) {
    use crate::diagnostic::Diagnostic;
    declare_empty_array_defaults(
        schema,
        &[property!(Diagnostic, related), property!(Diagnostic, tags)],
    );
    declare_empty_object_defaults(schema, &[property!(Diagnostic, extensions)]);
}

/// An [`ErrorData`](crate::error::ErrorData) states `default: []` on `diagnostics` and
/// `causes`.
pub fn declare_error_data_empty_defaults(schema: &mut Schema) {
    use crate::error::ErrorData;
    declare_empty_array_defaults(
        schema,
        &[
            property!(ErrorData, diagnostics),
            property!(ErrorData, causes),
        ],
    );
}

/// A [`MapLanguage`](crate::map::MapLanguage) states
/// `default: []` on `include` and `exclude`.
pub fn declare_map_language_empty_defaults(schema: &mut Schema) {
    use crate::map::MapLanguage;
    declare_empty_array_defaults(
        schema,
        &[
            property!(MapLanguage, include),
            property!(MapLanguage, exclude),
        ],
    );
}

/// A [`WorkspaceMap`](crate::map::WorkspaceMap) states `default: []` on its collection
/// fields.
pub fn declare_workspace_map_empty_defaults(schema: &mut Schema) {
    use crate::map::WorkspaceMap;
    declare_empty_array_defaults(
        schema,
        &[
            property!(WorkspaceMap, languages),
            property!(WorkspaceMap, modules),
            property!(WorkspaceMap, hubs),
            property!(WorkspaceMap, entry_points),
            property!(WorkspaceMap, docs),
            property!(WorkspaceMap, module_edges),
            property!(WorkspaceMap, packages),
            property!(WorkspaceMap, recommendations),
        ],
    );
}

/// A [`MapModule`](crate::map::MapModule) states `default: []` on `children`.
pub fn declare_map_module_empty_defaults(schema: &mut Schema) {
    use crate::map::MapModule;
    declare_empty_array_defaults(schema, &[property!(MapModule, children)]);
}

/// Carries the examples of one symbol's facets as the examples of a facets answer holding that
/// one entry.
pub fn wrap_symbol_facets_examples(schema: &mut Schema) {
    let single = schemars::schema_for!(crate::read::SymbolFacets);
    if let Some(examples) = single.get("examples").and_then(serde_json::Value::as_array) {
        let wrapped = examples
            .iter()
            .map(|example| serde_json::json!({"symbols": [example]}))
            .collect::<Vec<_>>();
        schema.insert("examples".to_owned(), serde_json::Value::Array(wrapped));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::read::SearchHitTarget;
    use schemars::schema_for;

    fn schema_from(value: Value) -> Schema {
        Schema::try_from(value).expect("test schema literal must be a valid schema object")
    }

    #[test]
    fn strips_response_warning_properties_and_requirements_through_conditionals() {
        let mut schema = json!({
            "properties": {"warnings": {"type": "array"}, "value": {"type": "string"}},
            "required": ["warnings", "value"],
            "then": {
                "properties": {"warnings": {"type": "array"}},
                "required": ["warnings"]
            },
            "$defs": {"Child": {"properties": {"warnings": {"type": "array"}}}}
        });
        super::strip_response_warnings(schema.as_object_mut().expect("schema object"));
        assert_eq!(schema["required"], json!(["value"]));
        assert!(schema["properties"].get("warnings").is_none());
        assert!(schema["then"].get("required").is_none());
        assert!(schema["then"]["properties"].get("warnings").is_none());
        assert!(
            schema["$defs"]["Child"]["properties"]
                .get("warnings")
                .is_none()
        );
    }

    #[test]
    fn rendered_document_sorts_object_members_at_every_depth() {
        let rendered = render_json_document(json!({"z": {"b": 1, "a": 2}, "a": 0}));
        assert_eq!(
            rendered,
            "{\n  \"a\": 0,\n  \"z\": {\n    \"a\": 2,\n    \"b\": 1\n  }\n}\n"
        );
    }

    /// Applies [`strip_optional_null_arms`] to one schema literal.
    fn stripped(mut schema: Value) -> Value {
        let object = schema
            .as_object_mut()
            .expect("test schema literal must be an object");
        strip_optional_null_arms(object);
        schema
    }

    #[test]
    fn an_optional_scalar_loses_its_null_type_and_keeps_its_bounds() {
        let schema = stripped(json!({
            "type": "object",
            "properties": {
                "limit": {"type": ["integer", "null"], "minimum": 1, "maximum": 10_000},
                "kinds": {"type": ["string", "number", "null"]}
            }
        }));
        assert_eq!(
            schema["properties"]["limit"],
            json!({"type": "integer", "minimum": 1, "maximum": 10_000})
        );
        assert_eq!(
            schema["properties"]["kinds"],
            json!({"type": ["string", "number"]})
        );
    }

    #[test]
    fn an_optional_reference_merges_into_its_property_beside_the_description() {
        let schema = stripped(json!({
            "properties": {
                "rev": {
                    "anyOf": [{"$ref": "#/$defs/RevisionId"}, {"type": "null"}],
                    "description": "The revision to read."
                }
            }
        }));
        assert_eq!(
            schema["properties"]["rev"],
            json!({"$ref": "#/$defs/RevisionId", "description": "The revision to read."})
        );
    }

    #[test]
    fn a_branch_sharing_a_keyword_with_its_property_stays_a_union() {
        let schema = stripped(json!({
            "properties": {
                "one": {
                    "anyOf": [{"description": "inner", "type": "string"}, {"type": "null"}],
                    "description": "outer"
                },
                "two": {
                    "anyOf": [{"type": "string"}, {"type": "integer"}, {"type": "null"}]
                }
            }
        }));
        assert_eq!(
            schema["properties"]["one"],
            json!({"anyOf": [{"description": "inner", "type": "string"}], "description": "outer"})
        );
        assert_eq!(
            schema["properties"]["two"],
            json!({"anyOf": [{"type": "string"}, {"type": "integer"}]})
        );
    }

    #[test]
    fn an_optional_closed_set_loses_its_null_value() {
        let schema = stripped(json!({
            "properties": {
                "order": {"type": ["string", "null"], "enum": ["relevance", "path", null]}
            }
        }));
        assert_eq!(
            schema["properties"]["order"],
            json!({"type": "string", "enum": ["relevance", "path"]})
        );
    }

    /// Required-but-nullable is the form reserved for a `null` the server treats apart
    /// from absence, so a required property keeps its arm; a schema accepting `null`
    /// alone has no other arm to keep.
    #[test]
    fn a_required_property_and_a_null_only_schema_keep_their_null() {
        let original = json!({
            "required": ["value"],
            "properties": {
                "value": {"type": ["string", "null"]},
                "unit": {"type": "null"},
                "listed": {"type": ["null"]},
                "marker": {"enum": [null]},
                "absent": {"anyOf": [{"type": "null"}]}
            }
        });
        assert_eq!(stripped(original.clone()), original);
    }

    #[test]
    fn nested_definitions_items_and_union_arms_are_stripped() {
        let schema = stripped(json!({
            "properties": {
                "hits": {"type": "array", "items": {"$ref": "#/$defs/Hit"}}
            },
            "$defs": {
                "Hit": {
                    "properties": {"score": {"type": ["number", "null"]}},
                    "required": []
                },
                "Warning": {
                    "oneOf": [{
                        "properties": {
                            "kind": {"const": "stale"},
                            "detail": {"type": ["string", "null"]}
                        },
                        "required": ["kind"]
                    }]
                },
                "Page": {
                    "type": "array",
                    "items": {"properties": {"value": {"type": ["string", "null"]}}}
                }
            }
        }));
        assert_eq!(
            schema["$defs"]["Hit"]["properties"]["score"],
            json!({"type": "number"})
        );
        assert_eq!(
            schema["$defs"]["Warning"]["oneOf"][0]["properties"]["detail"],
            json!({"type": "string"})
        );
        assert_eq!(
            schema["$defs"]["Page"]["items"]["properties"]["value"],
            json!({"type": "string"})
        );
    }

    /// `examples`, `default`, and `const` hold values, so a value shaped like a schema is
    /// left as the author wrote it.
    #[test]
    fn values_shaped_like_schemas_are_left_untouched() {
        let original = json!({
            "examples": [{"properties": {"query": {"type": ["string", "null"]}}}],
            "default": {"properties": {"query": {"type": ["string", "null"]}}},
            "const": {"properties": {"query": {"type": ["string", "null"]}}}
        });
        assert_eq!(stripped(original.clone()), original);
    }

    #[test]
    fn stripping_twice_changes_nothing_more() {
        let once = stripped(json!({
            "properties": {
                "rev": {"anyOf": [{"$ref": "#/$defs/RevisionId"}, {"type": "null"}]},
                "limit": {"type": ["integer", "null"]}
            }
        }));
        assert_eq!(stripped(once.clone()), once);
    }

    /// Whether one property schema accepts `null` beside another value.
    fn has_null_arm(property: &Value) -> bool {
        let null_type = property["type"]
            .as_array()
            .is_some_and(|kinds| kinds.len() > 1 && kinds.contains(&json!("null")));
        let null_branch = property["anyOf"].as_array().is_some_and(|branches| {
            branches.len() > 1 && branches.contains(&json!({"type": "null"}))
        });
        null_type || null_branch
    }

    /// Every property below `syntax element` that its object does not require and whose schema
    /// accepts `null` beside another value, named by the path to it.
    fn optional_null_properties(syntax_element: &Value, path: &str, found: &mut Vec<String>) {
        match syntax_element {
            Value::Object(object) => {
                let required = object.get("required").and_then(Value::as_array);
                let properties = object.get("properties").and_then(Value::as_object);
                found.extend(
                    properties
                        .into_iter()
                        .flatten()
                        .filter(|(name, property)| {
                            has_null_arm(property)
                                && !required.is_some_and(|names| names.contains(&json!(name)))
                        })
                        .map(|(name, _)| format!("{path}/{name}")),
                );
                for (key, child) in object {
                    optional_null_properties(child, &format!("{path}/{key}"), found);
                }
            }
            Value::Array(items) => {
                for (index, item) in items.iter().enumerate() {
                    optional_null_properties(item, &format!("{path}/{index}"), found);
                }
            }
            _ => {}
        }
    }

    /// The walk the wire document gate runs finds an optional property that accepts
    /// `null`, in either spelling, and passes a required one.
    #[test]
    fn the_optional_null_walk_finds_both_null_spellings_and_skips_required_ones() {
        let document = json!({
            "properties": {
                "rev": {"anyOf": [{"$ref": "#/$defs/RevisionId"}, {"type": "null"}]},
                "limit": {"type": ["integer", "null"]},
                "value": {"type": ["string", "null"]},
                "name": {"type": "string"}
            },
            "required": ["value"]
        });
        let mut found = Vec::new();
        optional_null_properties(&document, "", &mut found);
        found.sort();
        assert_eq!(found, ["/limit", "/rev"]);
    }

    /// The package index document is a wire document: every optional field is omitted
    /// when absent, so no property it does not require advertises `null`.
    #[test]
    fn the_package_index_document_advertises_no_optional_null() {
        let document: Value = serde_json::from_str(&package_index_schema_document())
            .expect("the package index document must be JSON");
        let mut found = Vec::new();
        optional_null_properties(&document, "", &mut found);
        assert!(
            found.is_empty(),
            "optional properties must not advertise null: {found:#?}"
        );
    }

    /// A schema shaped like a served tool's: an optional member spelled as a
    /// union with the null branch, a closed set spelled as consts, an array of
    /// a referenced type, and an example on the root alone.
    fn addressed_schema() -> Value {
        json!({
            "type": "object",
            "examples": [{"query": "beacon"}],
            "properties": {
                "query": {"type": "string"},
                "paths": {
                    "anyOf": [{"$ref": "#/$defs/PathSelector"}, {"type": "null"}]
                },
                "target": {"$ref": "#/$defs/Target"},
                "order": {"enum": ["relevance", "path"]}
            },
            "$defs": {
                "PathSelector": {
                    "type": "object",
                    "examples": [{"include": ["src/**"]}],
                    "properties": {
                        "include": {"type": "array", "items": {"$ref": "#/$defs/Pattern"}},
                        "exclude": {"type": "array", "items": {"$ref": "#/$defs/Pattern"}}
                    }
                },
                "Pattern": {"type": "string", "examples": ["src/**"]},
                "Target": {
                    "oneOf": [
                        {"const": "symbol", "type": "string"},
                        {"const": "file", "type": "string"}
                    ]
                }
            }
        })
    }

    #[test]
    fn expected_configuration_types_follow_named_tables() {
        let schema = configuration_schema();
        let shape = expected_shape(
            &schema,
            &[
                DocumentStep::Member("languages"),
                DocumentStep::Member("rust"),
                DocumentStep::Member("enabled"),
            ],
        );
        assert_eq!(shape.followed(), 3);
        assert_eq!(shape.expected_type(), &[TomlValueKind::Boolean]);
        let shape = expected_shape(&schema, &[DocumentStep::Member("search")]);
        assert_eq!(shape.expected_type(), &[TomlValueKind::Table]);
        let shape = expected_shape(
            &schema,
            &[
                DocumentStep::Member("languages"),
                DocumentStep::Member("rust"),
                DocumentStep::Member("lsp"),
            ],
        );
        assert_eq!(
            shape.expected_type(),
            &[TomlValueKind::String, TomlValueKind::Table]
        );
    }

    #[test]
    fn an_empty_path_answers_the_whole_document_shape() {
        let shape = expected_shape(&addressed_schema(), &[]);
        assert_eq!(shape.followed(), 0);
        assert_eq!(shape.accepted(), ["order", "paths", "query", "target"]);
        assert_eq!(shape.example(), Some(&json!({"query": "beacon"})));
    }

    #[test]
    fn an_optional_member_resolves_through_its_union_and_reference() {
        let shape = expected_shape(&addressed_schema(), &[DocumentStep::Member("paths")]);
        assert_eq!(shape.followed(), 1);
        assert_eq!(shape.accepted(), ["exclude", "include"]);
        assert_eq!(shape.example(), Some(&json!({"include": ["src/**"]})));
    }

    #[test]
    fn an_element_step_reaches_the_item_schema_and_its_example() {
        let shape = expected_shape(
            &addressed_schema(),
            &[
                DocumentStep::Member("paths"),
                DocumentStep::Member("include"),
                DocumentStep::Element,
            ],
        );
        assert_eq!(shape.followed(), 3);
        assert!(shape.accepted().is_empty(), "a pattern accepts no member");
        assert_eq!(shape.example(), Some(&json!("src/**")));
    }

    /// A member with no example of its own answers with the example of the
    /// value that holds it, so a refusal always shows a value to send.
    #[test]
    fn a_member_without_an_example_answers_the_one_above_it() {
        let shape = expected_shape(&addressed_schema(), &[DocumentStep::Member("query")]);
        assert_eq!(shape.followed(), 1);
        assert_eq!(shape.example(), Some(&json!({"query": "beacon"})));
    }

    /// A refusal names the value it stopped at the way the wire spells it.
    #[test]
    fn a_named_member_joins_members_by_dot_and_writes_each_element() {
        assert_eq!(named_member(&[]), None, "the whole document has no name");
        assert_eq!(
            named_member(&[DocumentStep::Member("paths")]),
            Some("paths".to_owned())
        );
        assert_eq!(
            named_member(&[
                DocumentStep::Member("paths"),
                DocumentStep::Member("include"),
                DocumentStep::Element,
            ]),
            Some("paths.include[]".to_owned())
        );
    }

    /// A path segment addressing neither a member nor an element ends the walk,
    /// because a step the schema cannot follow would misalign every step after
    /// it. serde reports an enum's variant as such a segment.
    #[test]
    fn a_segment_the_schema_cannot_follow_ends_the_path() {
        #[derive(Debug, serde::Deserialize)]
        enum Choice {
            First {
                #[expect(
                    dead_code,
                    reason = "the field exists so serde reports the variant it failed inside"
                )]
                count: u32,
            },
        }

        let refused = serde_path_to_error::deserialize::<_, Choice>(json!({
            "First": {"count": "seven"}
        }))
        .expect_err("a count that is not a number must refuse");
        let segments: Vec<String> = refused
            .path()
            .iter()
            .map(|segment| format!("{segment:?}"))
            .collect();
        assert!(
            segments.iter().any(|segment| segment.starts_with("Enum")),
            "serde reports the variant as an enum segment: {segments:?}"
        );
        assert!(
            document_steps(refused.path()).is_empty(),
            "the walk stops at the variant rather than following it"
        );
    }

    /// A model may refer to itself, and a caller reaches this walk by sending
    /// one value the schema refuses. The walk answers with what it reached
    /// rather than following the cycle.
    #[test]
    fn a_schema_that_refers_to_itself_stops_at_the_reference_bound() {
        let cyclic = json!({
            "type": "object",
            "properties": {"syntax_element": {"$ref": "#/$defs/SyntaxElement"}},
            "$defs": {
                "SyntaxElement": {"$ref": "#/$defs/SyntaxElement"}
            }
        });
        let shape = expected_shape(&cyclic, &[DocumentStep::Member("syntax_element")]);
        assert_eq!(shape.followed(), 1);
        assert!(shape.accepted().is_empty());
        assert_eq!(shape.example(), None);
    }

    #[test]
    fn a_closed_set_answers_its_values_however_it_is_spelled() {
        let by_const = expected_shape(&addressed_schema(), &[DocumentStep::Member("target")]);
        assert_eq!(by_const.accepted(), ["file", "symbol"]);
        let by_enum = expected_shape(&addressed_schema(), &[DocumentStep::Member("order")]);
        assert_eq!(by_enum.accepted(), ["path", "relevance"]);
    }

    /// A step the schema does not declare stops the walk, and `followed`
    /// reports the prefix it did declare so callers can identify unknown members.
    #[test]
    fn a_step_outside_the_schema_stops_the_walk_at_the_declared_prefix() {
        let shape = expected_shape(
            &addressed_schema(),
            &[DocumentStep::Member("paths"), DocumentStep::Element],
        );
        assert_eq!(shape.followed(), 1);
        assert_eq!(shape.accepted(), ["exclude", "include"]);
        let absent = expected_shape(&addressed_schema(), &[DocumentStep::Member("path")]);
        assert_eq!(absent.followed(), 0);
        assert_eq!(absent.accepted(), ["order", "paths", "query", "target"]);
    }

    /// The advertised table-key forms and the acceptance rules they mirror
    /// must agree on every sample: a key the schema admits is a key the
    /// server accepts, and a key the schema refuses is one it refuses.
    #[test]
    fn test_table_key_patterns_match_the_forms_acceptance_enforces() {
        use crate::configuration::WorkspaceConfiguration;
        use crate::read::Language;

        let document =
            serde_json::to_value(schema_for!(WorkspaceConfiguration)).expect("schema document");
        assert_eq!(
            document["properties"]["languages"][keyword::PROPERTY_NAMES][keyword::PATTERN],
            json!(LANGUAGE_IDENTITY_PATTERN)
        );
        assert_eq!(
            document["properties"]["lsp"][keyword::PROPERTY_NAMES][keyword::PATTERN],
            json!(LSP_NAME_PATTERN)
        );
        let validator = jsonschema::validator_for(&document).expect("schema compiles");

        for key in [
            "rust",
            "typescript:tsx",
            "Rust",
            "rust:",
            ":tsx",
            "9rust",
            "rust:tsx:jsx",
        ] {
            let identity_accepted = Language::from_identity_segment(key).is_ok();
            assert_eq!(
                validator.is_valid(&json!({ "languages": { key: {} } })),
                identity_accepted,
                "the languages key pattern must admit exactly what acceptance decodes: {key}"
            );
            let command = json!({ "lsp": { key: { "command": "tool" } } });
            assert_eq!(
                validator.is_valid(&command),
                identity_accepted && !key.contains(':'),
                "the lsp key pattern must admit one language word and no dialect: {key}"
            );
        }
    }

    /// Acceptance takes exactly one engine selector per LSP table.
    #[test]
    fn test_lsp_schema_selects_exactly_one_engine() {
        use crate::configuration::LspConfiguration;

        let schema = serde_json::to_value(schema_for!(LspConfiguration)).expect("lsp schema");
        let validator = jsonschema::validator_for(&schema).expect("lsp validator");
        assert!(validator.is_valid(&json!({ "command": "tool" })));
        assert!(validator.is_valid(&json!({ "embedded": "ty" })));
        for manager in ["cargo", "bun", "npm", "uv"] {
            assert!(validator.is_valid(&json!({ "package_manager": manager })));
            assert!(!validator.is_valid(&json!({ "package_manager": manager, "command": "tool" })));
            assert!(!validator.is_valid(&json!({ "package_manager": manager, "embedded": "ty" })));
        }
        assert!(!validator.is_valid(&json!({ "package_manager": "pnpm" })));
        assert!(!validator.is_valid(&json!({ "command": "tool", "embedded": "ty" })));
        assert!(!validator.is_valid(&json!({})));
        assert!(
            !validator.is_valid(&json!({ "embedded": "rust-analyzer" })),
            "the embedded enumeration admits only engines this build links in"
        );
    }

    #[test]
    fn test_append_creates_then_extends_one_keyword() {
        let mut schema = schema_from(json!({}));
        append(&mut schema, json!({ "required": ["a"] }));
        append(&mut schema, json!({ "required": ["b"] }));
        assert_eq!(
            schema.as_value(),
            &json!({
                "allOf": [{ "required": ["a"] }, { "required": ["b"] }]
            }),
            "every rule extends one keyword, and each clause must hold"
        );
    }

    #[test]
    fn test_clause_builders_spell_their_keywords() {
        assert_eq!(requires(&["query"]), json!({ "required": ["query"] }));
        assert_eq!(
            not(requires(&["limit"])),
            json!({ "not": { "required": ["limit"] } })
        );
        assert_eq!(
            when(requires(&["paths"]), json!({"maxItems": 0})),
            json!({ "if": { "required": ["paths"] }, "then": { "maxItems": 0 } })
        );
        assert_eq!(
            properties(vec![("semantic", constant(&false))]),
            json!({ "properties": { "semantic": { "const": false } } })
        );
        assert_eq!(
            described("Why.", one_of(vec![requires(&["a"])])),
            json!({ "description": "Why.", "oneOf": [{ "required": ["a"] }] })
        );
        assert_eq!(
            any_of(vec![requires(&["a"]), requires(&["b"])]),
            json!({ "anyOf": [{ "required": ["a"] }, { "required": ["b"] }] })
        );
        assert_eq!(
            otherwise(requires(&["code"]), not(requires(&["limit"]))),
            json!({
                "if": { "required": ["code"] },
                "else": { "not": { "required": ["limit"] } }
            })
        );
        assert_eq!(
            merged(vec![
                properties(vec![("code", constant(&"x"))]),
                requires(&["code"])
            ]),
            json!({ "properties": { "code": { "const": "x" } }, "required": ["code"] })
        );
    }

    #[test]
    fn execution_configuration_schema_states_ranges_on_each_bounded_key() {
        let schema =
            serde_json::to_value(schema_for!(crate::configuration::ExecutionConfiguration))
                .expect("schema");
        let cases = [
            ("max_code", json!({ "min": "1b", "max": "32kb" })),
            ("max_timeout", json!({ "min": "1ms", "max": "1d" })),
            ("max_output", json!({ "min": "0b", "max": "16kb" })),
        ];
        for (name, accepted) in cases {
            assert_eq!(
                schema["properties"][name][RIFT_RANGE], accepted,
                "{name} must state its accepted range"
            );
        }
    }

    #[test]
    fn server_configuration_schema_states_range_on_the_queue_timeout() {
        let schema = serde_json::to_value(schema_for!(crate::configuration::ServerConfiguration))
            .expect("schema");
        assert_eq!(
            schema["properties"]["worker_queue_timeout"][RIFT_RANGE],
            json!({ "min": "1ms", "max": "1h" }),
            "worker_queue_timeout must state its accepted range"
        );
    }

    #[test]
    fn server_configuration_schema_states_range_on_the_readiness_timeout() {
        let schema = serde_json::to_value(schema_for!(crate::configuration::ServerConfiguration))
            .expect("schema");
        assert_eq!(
            schema["properties"]["readiness_timeout"][RIFT_RANGE],
            json!({ "min": "1s", "max": "1h" }),
            "readiness_timeout must state its accepted range"
        );
    }

    #[test]
    fn server_configuration_schema_states_background_validation_ranges() {
        let schema = serde_json::to_value(schema_for!(crate::configuration::ServerConfiguration))
            .expect("schema");
        assert_eq!(
            schema["properties"]["validation_interval"][RIFT_RANGE],
            json!({ "min": "1s", "max": "1h" })
        );
        assert_eq!(
            schema["properties"]["version_control_timeout"][RIFT_RANGE],
            json!({ "min": "1ms", "max": "30s" })
        );
    }

    #[test]
    fn search_configuration_schema_states_range_on_busy_timeout() {
        let schema = serde_json::to_value(schema_for!(crate::configuration::SearchConfiguration))
            .expect("schema");
        assert_eq!(
            schema["properties"]["busy_timeout"][RIFT_RANGE],
            json!({ "min": "100ms", "max": "30s" }),
            "busy_timeout must state its accepted range"
        );
    }

    #[test]
    fn text_search_configuration_schema_states_range_on_max_chunk() {
        let schema =
            serde_json::to_value(schema_for!(crate::configuration::TextSearchConfiguration))
                .expect("schema");
        assert_eq!(
            schema["properties"]["max_chunk"][RIFT_RANGE],
            json!({ "min": "1kb", "max": "16mb" }),
            "max_chunk must state its accepted range"
        );
    }

    #[test]
    fn logs_configuration_schema_states_range_and_default_on_stall_delay() {
        use crate::configuration::{
            Duration, LOGS_STALL_DELAY_MS_DEFAULT, LOGS_STALL_DELAY_MS_MAX, LOGS_STALL_DELAY_MS_MIN,
        };
        let schema = serde_json::to_value(schema_for!(crate::configuration::LogsConfiguration))
            .expect("schema");
        let delay = &schema["properties"]["stall_delay"];
        assert_eq!(
            delay[RIFT_RANGE],
            json!({
                "min": Duration::from_millis(LOGS_STALL_DELAY_MS_MIN),
                "max": Duration::from_millis(LOGS_STALL_DELAY_MS_MAX),
            }),
            "stall_delay must state the range acceptance enforces"
        );
        assert_eq!(delay[RIFT_RANGE], json!({ "min": "1s", "max": "1h" }));
        assert_eq!(
            delay[keyword::DEFAULT],
            json!(Duration::from_millis(LOGS_STALL_DELAY_MS_DEFAULT)),
            "stall_delay must advertise the model's default"
        );
    }

    #[test]
    fn logs_configuration_schema_states_delivery_ranges_and_defaults() {
        use crate::configuration::{
            Duration, LOGS_CARDINALITY_LIMIT_MAX, LOGS_DELIVERY_MS_MAX, LOGS_DELIVERY_MS_MIN,
            LOGS_QUEUE_RECORDS_MAX, LogsConfiguration,
        };
        let schema = serde_json::to_value(schema_for!(LogsConfiguration)).expect("schema");
        let defaults = serde_json::to_value(LogsConfiguration::default()).expect("defaults");
        for (field, maximum) in [
            ("queue_records", LOGS_QUEUE_RECORDS_MAX),
            ("cardinality_limit", LOGS_CARDINALITY_LIMIT_MAX),
        ] {
            let property = &schema["properties"][field];
            assert_eq!(property["minimum"], json!(1), "{field}");
            assert_eq!(property["maximum"], json!(maximum), "{field}");
            assert_eq!(property[keyword::DEFAULT], defaults[field], "{field}");
        }
        for field in ["flush_interval", "retry_interval"] {
            let property = &schema["properties"][field];
            assert_eq!(
                property[RIFT_RANGE],
                json!({
                    "min": Duration::from_millis(LOGS_DELIVERY_MS_MIN),
                    "max": Duration::from_millis(LOGS_DELIVERY_MS_MAX),
                }),
                "{field}"
            );
            assert_eq!(property[keyword::DEFAULT], defaults[field], "{field}");
        }
    }

    #[test]
    fn logs_configuration_schema_states_range_and_default_on_stderr_limit() {
        use crate::configuration::{
            ByteSize, LOGS_STDERR_BYTES_DEFAULT, LOGS_STDERR_BYTES_MAX, LOGS_STDERR_BYTES_MIN,
        };
        let schema = serde_json::to_value(schema_for!(crate::configuration::LogsConfiguration))
            .expect("schema");
        let limit = &schema["properties"]["stderr_limit"];
        assert_eq!(
            limit[RIFT_RANGE],
            json!({
                "min": ByteSize::from_bytes(LOGS_STDERR_BYTES_MIN),
                "max": ByteSize::from_bytes(LOGS_STDERR_BYTES_MAX),
            }),
            "stderr_limit must state the range acceptance enforces"
        );
        assert_eq!(limit[RIFT_RANGE], json!({ "min": "1kb", "max": "1gb" }));
        assert_eq!(
            limit[keyword::DEFAULT],
            json!(ByteSize::from_bytes(LOGS_STDERR_BYTES_DEFAULT)),
            "stderr_limit must advertise the model's default"
        );
        assert_eq!(limit[keyword::DEFAULT], json!("1mb"));
    }

    #[test]
    fn lsp_configuration_schema_states_ranges_on_each_bounded_key() {
        let schema = serde_json::to_value(schema_for!(crate::configuration::LspConfiguration))
            .expect("schema");
        let cases = [
            ("startup_timeout", json!({ "min": "1s", "max": "10m" })),
            ("request_timeout", json!({ "min": "1s", "max": "10m" })),
            ("output_limit", json!({ "min": "1kb", "max": "8mb" })),
        ];
        for (name, accepted) in cases {
            assert_eq!(
                schema["properties"][name][RIFT_RANGE], accepted,
                "{name} must state its accepted range"
            );
        }
    }

    #[test]
    fn symbol_lookup_hit_addresses_one_location_states_exclusive_composition() {
        let mut schema = schema_from(json!({}));
        symbol_lookup_hit_addresses_one_location(&mut schema);
        assert_eq!(
            schema.as_value(),
            &json!({
                "allOf": [
                    {
                        "oneOf": [
                            { "required": ["path"] },
                            { "required": ["unit"] }
                        ]
                    }
                ]
            })
        );
    }

    /// Collects each variant's tag value from a tagged union's generated
    /// schema, wherever the generator placed it.
    fn tag_values(schema: &Value, tag: &str) -> Vec<String> {
        let mut values = Vec::new();
        let arms = [schema.get("oneOf"), schema.get("anyOf")];
        for arm in arms.into_iter().flatten().filter_map(Value::as_array) {
            for variant in arm {
                let tagged = &variant["properties"][tag];
                if let Some(value) = tagged["const"].as_str() {
                    values.push(value.to_owned());
                }
                if let Some(accepted) = tagged["enum"].as_array() {
                    values.extend(accepted.iter().filter_map(Value::as_str).map(str::to_owned));
                }
            }
        }
        values
    }

    /// The generator has emitted tags both as a `const` and as a one-value
    /// `enum` across schemars versions; the collector must read both forms.
    #[test]
    fn tag_values_read_const_and_enum_representations() {
        let schema = json!({
            "oneOf": [
                { "properties": { "kind": { "const": "text" } } },
                { "properties": { "kind": { "enum": ["symlink"] } } },
            ]
        });
        assert_eq!(tag_values(&schema, "kind"), vec!["text", "symlink"]);
    }

    /// The tag constants cannot be proven by `property!`; this pins them to
    /// the generated union schemas instead.
    #[test]
    fn tagged_union_tags_exist_in_generated_schemas() {
        let hit_target =
            serde_json::to_value(schema_for!(SearchHitTarget)).expect("SearchHitTarget schema");
        let target_tags = tag_values(&hit_target, SEARCH_HIT_TARGET_TAG);
        assert!(
            target_tags.iter().any(|tag| tag == SEARCH_HIT_FILE),
            "SearchHitTarget must serve a {SEARCH_HIT_FILE} variant under tag \
             {SEARCH_HIT_TARGET_TAG}, got {target_tags:?}"
        );
    }

    /// The premise every `declare_*_empty_defaults` function is built on: schemars 1.2.2
    /// states no `default` keyword for a field whose own `#[serde(default)]` value matches
    /// its `skip_serializing_if` predicate - the case for every empty collection and every
    /// `false` boolean this rule targets. Quoted probe output (schemars 1.2.2, this test):
    /// `{"properties":{"document_local":{"type":"boolean"},"modifiers":{"items":{"type":"string"},"type":"array"}},"type":"object"}`
    /// - no `required`, no `default`, on either field.
    #[test]
    fn schemars_omits_default_when_it_matches_skip_serializing_if() {
        #[derive(Serialize, schemars::JsonSchema)]
        struct Probe {
            #[serde(default, skip_serializing_if = "Vec::is_empty")]
            modifiers: Vec<String>,
            #[serde(default, skip_serializing_if = "std::ops::Not::not")]
            document_local: bool,
        }
        let schema = serde_json::to_value(schema_for!(Probe)).expect("probe schema");
        assert_eq!(schema.get(keyword::REQUIRED), None, "{schema:#}");
        assert_eq!(
            schema[keyword::PROPERTIES]["modifiers"].get(keyword::DEFAULT),
            None,
            "{schema:#}"
        );
        assert_eq!(
            schema[keyword::PROPERTIES]["document_local"].get(keyword::DEFAULT),
            None,
            "{schema:#}"
        );
    }

    /// One model's schema, and the fields on it expected to carry a stated default.
    type DefaultCase = (&'static str, Value, Vec<(&'static str, Value)>);

    /// Every field a `declare_*_empty_defaults` transform targets states the `default`
    /// [`schemars_omits_default_when_it_matches_skip_serializing_if`] proved schemars
    /// leaves out on its own, and leaves the model's `required` list.
    fn assert_default_cases(cases: Vec<DefaultCase>) {
        for (model, schema, fields) in cases {
            let required: Vec<String> = schema[keyword::REQUIRED]
                .as_array()
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .filter_map(|value| value.as_str().map(str::to_owned))
                .collect();
            for (name, expected_default) in fields {
                assert_eq!(
                    schema[keyword::PROPERTIES][name][keyword::DEFAULT],
                    expected_default,
                    "{model}.{name} must advertise default: {expected_default}: {schema:#}"
                );
                assert!(
                    !required.contains(&name.to_owned()),
                    "{model}.{name} must leave required: {schema:#}"
                );
            }
        }
    }

    #[test]
    fn read_model_empty_defaults_are_declared() {
        let array = json!([]);
        let object = json!({});
        assert_default_cases(vec![
            (
                "SyntaxElement",
                serde_json::to_value(schema_for!(crate::read::SyntaxElement)).expect("schema"),
                vec![
                    ("kinds", array.clone()),
                    ("regions", array.clone()),
                    ("extensions", object.clone()),
                ],
            ),
            (
                "Symbol",
                serde_json::to_value(schema_for!(crate::read::Symbol)).expect("schema"),
                vec![
                    ("kinds", array.clone()),
                    ("modifiers", array.clone()),
                    ("types", array.clone()),
                    ("signatures", array.clone()),
                    ("documentation", array.clone()),
                    ("extensions", object.clone()),
                    ("document_local", json!(false)),
                    (
                        "origin",
                        json!({ "location": "project", "source_kind": "authored" }),
                    ),
                ],
            ),
            (
                "Signature",
                serde_json::to_value(schema_for!(crate::read::Signature)).expect("schema"),
                vec![
                    ("links", array.clone()),
                    ("parameters", array.clone()),
                    ("returns", array.clone()),
                    ("type_parameters", array.clone()),
                    ("throws", array.clone()),
                    ("effects", array.clone()),
                    ("extensions", object.clone()),
                ],
            ),
            (
                "Parameter",
                serde_json::to_value(schema_for!(crate::read::Parameter)).expect("schema"),
                vec![("types", array.clone()), ("extensions", object.clone())],
            ),
            (
                "Edge",
                serde_json::to_value(schema_for!(crate::read::Edge)).expect("schema"),
                vec![("extensions", object.clone())],
            ),
            (
                "TypeExpression",
                serde_json::to_value(schema_for!(crate::read::TypeExpression)).expect("schema"),
                vec![("extensions", object)],
            ),
            (
                "SymbolLookupResult",
                serde_json::to_value(schema_for!(crate::read::SymbolLookupResult)).expect("schema"),
                vec![("warnings", array.clone())],
            ),
            (
                "SymbolFacets",
                serde_json::to_value(schema_for!(crate::read::SymbolFacets)).expect("schema"),
                vec![("warnings", array)],
            ),
        ]);
    }

    #[test]
    fn search_model_empty_defaults_are_declared() {
        let array = json!([]);
        assert_default_cases(vec![
            (
                "SearchHit",
                serde_json::to_value(schema_for!(SearchHit)).expect("schema"),
                vec![("matched_by", array.clone())],
            ),
            (
                "SearchResult",
                serde_json::to_value(schema_for!(crate::search::SearchResult)).expect("schema"),
                vec![("warnings", array)],
            ),
        ]);
    }

    /// `SearchHitTarget`'s `file` arm states `default: []` on `languages` and leaves it out
    /// of that arm's `required` list.
    #[test]
    fn search_hit_target_file_arm_states_languages_default() {
        let schema = serde_json::to_value(schema_for!(SearchHitTarget)).expect("schema");
        let arms = schema[keyword::ONE_OF].as_array().expect("oneOf arms");
        let file = arms
            .iter()
            .find(|arm| {
                arm[keyword::PROPERTIES][SEARCH_HIT_TARGET_TAG][keyword::CONST]
                    == json!(SEARCH_HIT_FILE)
            })
            .expect("a file arm");
        assert_eq!(
            file[keyword::PROPERTIES]["languages"][keyword::DEFAULT],
            json!([]),
            "{file:#}"
        );
        let required: Vec<String> = file[keyword::REQUIRED]
            .as_array()
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .filter_map(|value| value.as_str().map(str::to_owned))
            .collect();
        assert!(!required.contains(&"languages".to_owned()), "{file:#}");
        assert!(required.contains(&"size".to_owned()), "{file:#}");
    }

    #[test]
    fn rule_properties_exist_in_model_schemas() {
        let cases: [(&str, Value, &[&str]); 7] = [
            (
                "PackageContextEntry",
                serde_json::to_value(schema_for!(crate::dependencies::PackageContextEntry))
                    .expect("schema"),
                &["version", "requirement"],
            ),
            (
                "ConfiguredPackage",
                serde_json::to_value(schema_for!(crate::dependencies::ConfiguredPackage))
                    .expect("schema"),
                &["version", "requirement"],
            ),
            (
                "LspConfiguration",
                serde_json::to_value(schema_for!(crate::configuration::LspConfiguration))
                    .expect("schema"),
                &["startup_timeout", "request_timeout", "output_limit"],
            ),
            (
                "SymbolLookupParams",
                serde_json::to_value(schema_for!(crate::read::SymbolLookupParams)).expect("schema"),
                &["revision"],
            ),
            (
                "FacetsParams",
                serde_json::to_value(schema_for!(crate::read::FacetsParams)).expect("schema"),
                &["revision"],
            ),
            (
                "ExecutionConfiguration",
                serde_json::to_value(schema_for!(crate::configuration::ExecutionConfiguration))
                    .expect("schema"),
                &["max_code", "max_timeout", "max_output"],
            ),
            (
                "SearchHit",
                serde_json::to_value(schema_for!(SearchHit)).expect("schema"),
                &["hit", "range", "line"],
            ),
        ];
        for (model, schema, names) in cases {
            let properties = schema["properties"]
                .as_object()
                .unwrap_or_else(|| panic!("{model} schema must carry properties"));
            for name in names {
                assert!(
                    properties.contains_key(*name),
                    "{model} schema must serve property {name}: a serde rename \
                     would silently detach the rule from the model"
                );
            }
        }
    }

    #[test]
    fn change_and_diagnostic_model_empty_defaults_are_declared() {
        let array = json!([]);
        let object = json!({});
        assert_default_cases(vec![
            (
                "Diagnostic",
                serde_json::to_value(schema_for!(crate::diagnostic::Diagnostic)).expect("schema"),
                vec![
                    ("related", array.clone()),
                    ("tags", array.clone()),
                    ("extensions", object),
                ],
            ),
            (
                "ErrorData",
                serde_json::to_value(schema_for!(crate::error::ErrorData)).expect("schema"),
                vec![("diagnostics", array.clone()), ("causes", array)],
            ),
        ]);
    }

    #[test]
    fn map_language_empty_defaults_are_declared() {
        let array = json!([]);
        assert_default_cases(vec![(
            "MapLanguage",
            serde_json::to_value(schema_for!(crate::map::MapLanguage)).expect("schema"),
            vec![("include", array.clone()), ("exclude", array.clone())],
        )]);
    }

    #[test]
    fn min_length_one_collections_state_no_default_and_stay_required() {
        let cases = [(
            "Edge",
            serde_json::to_value(schema_for!(crate::read::Edge)).expect("schema"),
            "kinds",
        )];
        for (model, schema, name) in cases {
            assert_eq!(
                schema[keyword::PROPERTIES][name].get(keyword::DEFAULT),
                None,
                "{model}.{name} must never advertise a default: it is never empty: {schema:#}"
            );
            let required = schema[keyword::REQUIRED]
                .as_array()
                .cloned()
                .unwrap_or_default();
            assert!(
                required.contains(&json!(name)),
                "{model}.{name} must stay required: {schema:#}"
            );
        }
    }

    #[test]
    fn test_declared_keys_follow_tables_and_skip_named_tables() {
        let keys = super::declared_keys(&super::configuration_schema());
        let find = |dotted: &str| {
            keys.iter()
                .find(|key| key.path().join(".") == dotted)
                .map(super::DeclaredKey::is_textual)
        };
        assert_eq!(find("providers.syntax.max_file"), Some(true));
        assert_eq!(find("providers.syntax.max_syntax_elements"), Some(false));
        assert_eq!(find("dependencies.resolution"), Some(true));
        assert_eq!(find("server.port_range.min"), Some(false));
        assert_eq!(
            find("server.port_range"),
            None,
            "a table contributes its own keys"
        );
        assert!(
            keys.iter()
                .all(|key| !["languages", "lsp"].contains(&key.path()[0].as_str())),
            "a table whose members the caller names declares no fixed key"
        );
        let mut dotted: Vec<String> = keys.iter().map(|key| key.path().join(".")).collect();
        let listed = dotted.len();
        dotted.sort();
        dotted.dedup();
        assert_eq!(dotted.len(), listed, "every key appears once");
    }

    /// A table whose members the caller names declares each named member's keys; a table
    /// with fixed members, or a table the schema lacks, declares none.
    #[test]
    fn test_declared_named_keys_answer_only_a_table_whose_members_the_caller_names() {
        let schema = super::configuration_schema();
        let dotted = |table: &str| -> Vec<String> {
            super::declared_named_keys(&schema, table, &["python"])
                .iter()
                .map(|key| key.path().join("."))
                .collect()
        };
        let languages = dotted("languages");
        assert!(
            languages.contains(&"languages.python.enabled".to_owned()),
            "{languages:?}"
        );
        assert!(
            languages
                .iter()
                .all(|key| key.starts_with("languages.python.")),
            "{languages:?}"
        );
        assert_eq!(dotted("server"), Vec::<String>::new());
        assert_eq!(dotted("absent"), Vec::<String>::new());
    }
}
