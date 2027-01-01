//! Source addresses select a namespace, a state and either bytes or a fileless origin.

use std::fmt;

use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use rift_error::RiftError;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use super::{
    Registry, SourceAddressViolation, SymbolAddressNamespace, SymbolNamespace, decode_source_value,
    source_unit_address_error, source_unit_path_is_valid, source_unit_spelling_error,
};
use crate::read::TextRange;

/// Prefix of every source address. Selectors precede the optional byte-range fragment.
pub const SOURCE_ADDRESS_PREFIX: &str = "rift://source?namespace=";

const VALUE_ESCAPE_SET: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~')
    .remove(b'/')
    .remove(b':')
    .remove(b'@')
    .remove(b'!')
    .remove(b'$')
    .remove(b'\'')
    .remove(b'(')
    .remove(b')')
    .remove(b'*')
    .remove(b',')
    .remove(b';')
    .remove(b'=');

/// The authority that supplies a source's bytes or fileless origin.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub enum SourceNamespace {
    /// A served project tree, Git index or commit.
    Local,
    /// A collected Git repository.
    Git,
    /// A Cargo package artifact.
    Cargo,
    /// A Python distribution artifact.
    Pypi,
    /// An npm package artifact.
    Npm,
    /// A Maven artifact.
    Maven,
    /// A runtime or compiler distribution.
    Stdlib,
    /// A collected response URL.
    Url,
}

impl SourceNamespace {
    /// The canonical namespace selector value.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Local => "local",
            Self::Git => "git",
            Self::Cargo => "cargo",
            Self::Pypi => "pypi",
            Self::Npm => "npm",
            Self::Maven => "maven",
            Self::Stdlib => "stdlib",
            Self::Url => "url",
        }
    }

    fn parse(value: &str) -> Result<Self, SourceAddressViolation> {
        match value {
            "local" => Ok(Self::Local),
            "git" => Ok(Self::Git),
            "cargo" => Ok(Self::Cargo),
            "pypi" => Ok(Self::Pypi),
            "npm" => Ok(Self::Npm),
            "maven" => Ok(Self::Maven),
            "stdlib" => Ok(Self::Stdlib),
            "url" => Ok(Self::Url),
            _ => Err(SourceAddressViolation::Namespace),
        }
    }

    pub(super) const fn selectors(self) -> &'static [&'static str] {
        match self {
            Self::Local => &[
                "project",
                "module",
                "worktree",
                "submodule",
                "revision",
                "cached",
                "profile",
            ],
            Self::Git => &["host", "repository", "submodule", "revision"],
            Self::Cargo | Self::Pypi | Self::Npm | Self::Maven => {
                &["registry", "package", "revision", "artifact"]
            }
            Self::Stdlib => &["runtime", "revision"],
            Self::Url => &[],
        }
    }
}

/// A source's file path, fileless origin key or collected response URL.
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub enum SourceTarget {
    /// Recorded, root-relative file path.
    Path(String),
    /// Provider-established origin without a file.
    Key(String),
    /// Collected response URL, including its own query and fragment when present.
    Url(String),
}

impl SourceTarget {
    /// The decoded path, fileless key or URL.
    #[must_use]
    pub fn value(&self) -> &str {
        self.parts().1
    }

    fn parts(&self) -> (&'static str, &str) {
        match self {
            Self::Path(value) => ("path", value),
            Self::Key(value) => ("key", value),
            Self::Url(value) => ("url", value),
        }
    }
}

/// A validated canonical source address. Parsing performs no file or state lookup.
///
/// It holds its canonical spelling, which equality, order and hashing compare.
#[derive(Clone, Debug)]
pub struct SourceAddress {
    namespace: SourceNamespace,
    selectors: Vec<(String, String)>,
    target: SourceTarget,
    range: Option<TextRange>,
    text: std::sync::Arc<str>,
}

impl PartialEq for SourceAddress {
    fn eq(&self, other: &Self) -> bool {
        self.text == other.text
    }
}

impl Eq for SourceAddress {}

impl PartialOrd for SourceAddress {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for SourceAddress {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.text.cmp(&other.text)
    }
}

impl std::hash::Hash for SourceAddress {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.text.hash(state);
    }
}

#[cfg(test)]
thread_local! {
    static SPELLINGS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Formats the canonical spelling of an address from its parts.
struct Spelling<'address>(&'address SourceAddress);

/// Collects source selectors before validating their combination and canonical spelling.
#[derive(Clone, Debug)]
pub struct SourceAddressBuilder(SourceAddress);

impl SourceAddress {
    /// Starts an address for a recorded path, fileless origin or response URL.
    #[must_use]
    pub fn builder(namespace: SourceNamespace, target: SourceTarget) -> SourceAddressBuilder {
        SourceAddressBuilder(Self {
            namespace,
            selectors: Vec::new(),
            target,
            range: None,
            text: std::sync::Arc::from(""),
        })
    }

    /// The file at `path` in the served project's saved worktree, with no state selector.
    ///
    /// # Errors
    /// Refuses an invalid root-relative file path.
    pub fn local_file(path: impl Into<String>) -> Result<Self, RiftError> {
        Self::builder(SourceNamespace::Local, SourceTarget::Path(path.into())).build()
    }

    /// The canonical spelling.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.text
    }

    /// The shared canonical spelling, for retained-size accounting.
    pub(crate) const fn spelling(&self) -> &std::sync::Arc<str> {
        &self.text
    }

    fn spelled(mut self) -> Self {
        self.text = std::sync::Arc::from(Spelling(&self).to_string());
        self
    }

    /// The file at root-relative `path` under the package or runtime that defines it, across
    /// its releases: no registry, revision or artifact selector.
    ///
    /// # Errors
    /// Refuses a local owner, an invalid owner or path, and an encoded address above the limit.
    pub fn released_file<R>(owner: &SymbolNamespace<R>, path: &str) -> Result<Self, RiftError> {
        owner
            .validate_coordinates()
            .map_err(|_| source_unit_address_error())?;
        let (namespace, selector, value) = match owner {
            SymbolNamespace::Package { manager, name, .. } => (
                match manager.as_str() {
                    "cargo" => SourceNamespace::Cargo,
                    "pypi" => SourceNamespace::Pypi,
                    "npm" => SourceNamespace::Npm,
                    "maven" => SourceNamespace::Maven,
                    _ => return Err(source_unit_address_error()),
                },
                "package",
                name,
            ),
            SymbolNamespace::Runtime { runtime } => (SourceNamespace::Stdlib, "runtime", runtime),
            _ => return Err(source_unit_address_error()),
        };
        Self::builder(namespace, SourceTarget::Path(path.to_owned()))
            .selector(selector, value.clone())
            .build()
    }

    /// The root-relative path of a saved-worktree project file without a state selector.
    #[must_use]
    pub fn local_path(&self) -> Option<&str> {
        match (&self.namespace, self.selectors.as_slice(), &self.target) {
            (SourceNamespace::Local, [], SourceTarget::Path(path)) => Some(path),
            _ => None,
        }
    }

    /// The defining package or runtime and root-relative path of a released file across its
    /// releases, as [`Self::released_file`] spells it.
    #[must_use]
    pub fn released_path(&self) -> Option<(SymbolAddressNamespace, &str)> {
        let SourceTarget::Path(path) = &self.target else {
            return None;
        };
        let [(key, value)] = self.selectors.as_slice() else {
            return None;
        };
        let owner = match (self.namespace, key.as_str()) {
            (
                SourceNamespace::Cargo
                | SourceNamespace::Pypi
                | SourceNamespace::Npm
                | SourceNamespace::Maven,
                "package",
            ) => SymbolNamespace::Package {
                manager: self.namespace.as_str().to_owned(),
                registry: (),
                name: value.clone(),
            },
            (SourceNamespace::Stdlib, "runtime") => SymbolNamespace::Runtime {
                runtime: value.clone(),
            },
            _ => return None,
        };
        owner.validate_coordinates().ok()?;
        Some((owner, path))
    }

    /// Splits selectors and the range before decoding each value exactly once.
    ///
    /// # Errors
    /// Refuses unknown namespaces, repeated or unknown selectors, invalid ranges, paths and
    /// escapes.
    pub fn parse(value: &str) -> Result<Self, RiftError> {
        let address = Self::parse_lenient(value)?;
        if address.as_str() != value {
            return Err(source_unit_spelling_error());
        }
        Ok(address)
    }

    /// [`Self::parse`] for any order of the selectors and any escapes. The address has its
    /// canonical spelling, which a refusal can show.
    ///
    /// # Errors
    /// Returns the first [`SourceAddressViolation`] of `value`.
    pub(crate) fn parse_lenient(value: &str) -> Result<Self, SourceAddressViolation> {
        use SourceAddressViolation as Violation;
        let address = value
            .strip_prefix(SOURCE_ADDRESS_PREFIX)
            .ok_or(Violation::Structure)?;
        let (query, range) = match address.split_once('#') {
            Some((query, fragment)) => (query, Some(parse_range(fragment)?)),
            None => (address, None),
        };
        let (namespace, fields) = query.split_once('&').ok_or(Violation::Structure)?;
        let namespace = SourceNamespace::parse(namespace)?;
        let mut selectors = Vec::new();
        let mut target = None;
        for field in fields.split('&') {
            let (key, encoded) = field.split_once('=').ok_or(Violation::Pair)?;
            let decoded = decode_source_value(encoded)?;
            match key {
                "path" | "key" | "url" => {
                    if target.is_some() {
                        return Err(Violation::Target(namespace));
                    }
                    target = Some(match key {
                        "path" => SourceTarget::Path(decoded),
                        "key" => SourceTarget::Key(decoded),
                        _ => SourceTarget::Url(decoded),
                    });
                }
                _ => {
                    if !namespace.selectors().contains(&key)
                        || selectors.iter().any(|(held, _)| held == key)
                    {
                        return Err(Violation::Selector(namespace));
                    }
                    selectors.push((key.to_owned(), decoded));
                }
            }
        }
        let mut address = Self {
            namespace,
            selectors,
            target: target.ok_or(Violation::Target(namespace))?,
            range,
            text: std::sync::Arc::from(""),
        };
        address.validate()?;
        let order = namespace.selectors();
        address
            .selectors
            .sort_by_key(|(key, _)| order.iter().position(|held| *held == key));
        Ok(address.spelled())
    }

    /// The source authority, independent of file-state resolution.
    #[must_use]
    pub const fn namespace(&self) -> SourceNamespace {
        self.namespace
    }

    /// Decoded origin or state selector, absent when the caller supplied none.
    #[must_use]
    pub fn selector(&self, key: &str) -> Option<&str> {
        self.selectors
            .iter()
            .find(|(held, _)| held == key)
            .map(|(_, value)| value.as_str())
    }

    /// Every decoded origin and state selector, in canonical order.
    pub fn selectors(&self) -> impl Iterator<Item = (&String, &String)> {
        self.selectors.iter().map(|(key, value)| (key, value))
    }

    /// The decoded recorded path, fileless key or response URL.
    #[must_use]
    pub const fn target(&self) -> &SourceTarget {
        &self.target
    }

    /// The optional half-open byte range; file length is checked by the reader.
    #[must_use]
    pub const fn range(&self) -> Option<&TextRange> {
        self.range.as_ref()
    }

    /// The canonical address without its byte range. A literal '#' in a value is escaped.
    #[must_use]
    pub fn unit_str(&self) -> &str {
        self.text
            .split_once('#')
            .map_or(&self.text, |(unit, _)| unit)
    }

    /// Selects the same file and state without a range.
    #[must_use]
    pub fn without_range(&self) -> Self {
        let mut address = self.clone();
        if address.range.take().is_some() {
            address.text = std::sync::Arc::from(self.unit_str());
        }
        address
    }

    /// Selects another half-open byte range in the same source state.
    ///
    /// # Errors
    /// Refuses reversed ranges and fileless keys.
    pub fn with_range(&self, range: TextRange) -> Result<Self, RiftError> {
        if range.start > range.end || matches!(self.target, SourceTarget::Key(_)) {
            return Err(source_unit_address_error());
        }
        let mut address = self.clone();
        if self.range() != Some(&range) {
            address.text = format!("{}#{}-{}", self.unit_str(), range.start, range.end).into();
            address.range = Some(range);
        }
        Ok(address)
    }

    /// Selects the same source with selector `key` set to `value`, in canonical order.
    ///
    /// # Errors
    /// Refuses a selector the namespace does not take, and an encoded address above the limit.
    pub fn with_selector(&self, key: &str, value: &str) -> Result<Self, RiftError> {
        let mut builder = SourceAddress::builder(self.namespace, self.target.clone());
        for (held, selected) in &self.selectors {
            if held != key {
                builder = builder.selector(held.clone(), selected.clone());
            }
        }
        builder = builder.selector(key, value);
        if let Some(range) = &self.range {
            builder = builder.range(range.clone());
        }
        builder.build()
    }

    /// Selects the same source with selector `key` left out, in canonical order.
    ///
    /// # Errors
    /// Refuses an encoded address above the limit.
    pub fn without_selector(&self, key: &str) -> Result<Self, RiftError> {
        let mut builder = SourceAddress::builder(self.namespace, self.target.clone());
        for (held, selected) in &self.selectors {
            if held != key {
                builder = builder.selector(held.clone(), selected.clone());
            }
        }
        if let Some(range) = &self.range {
            builder = builder.range(range.clone());
        }
        builder.build()
    }

    fn validate(&self) -> Result<(), SourceAddressViolation> {
        use SourceAddressViolation as Violation;
        let known = self.namespace.selectors();
        if self.selectors.len() > known.len() {
            return Err(Violation::Selector(self.namespace));
        }
        for (index, (key, value)) in self.selectors.iter().enumerate() {
            if !known.contains(&key.as_str())
                || self.selectors[..index].iter().any(|(held, _)| held == key)
            {
                return Err(Violation::Selector(self.namespace));
            }
            if !valid_value(value) {
                return Err(Violation::Value);
            }
            match key.as_str() {
                "cached" if value != "true" => return Err(Violation::Cached),
                "registry" if Registry::parse(value).is_err() => return Err(Violation::Registry),
                "submodule" if !source_unit_path_is_valid(value) => {
                    return Err(Violation::Submodule);
                }
                _ => {}
            }
        }
        if self.selector("revision").is_some() && self.selector("cached").is_some() {
            return Err(Violation::States);
        }
        self.validate_target()
    }

    fn validate_target(&self) -> Result<(), SourceAddressViolation> {
        use SourceAddressViolation as Violation;
        let (_, value) = self.target.parts();
        if !valid_value(value) {
            return Err(Violation::Value);
        }
        let of_url = self.namespace == SourceNamespace::Url;
        match &self.target {
            SourceTarget::Path(path) if !of_url => {
                if !source_unit_path_is_valid(path) {
                    return Err(Violation::Path);
                }
            }
            SourceTarget::Key(_) if !of_url => {
                if self.range.is_some() {
                    return Err(Violation::KeyRange);
                }
            }
            SourceTarget::Url(value) if of_url => {
                if !url::Url::parse(value).is_ok_and(|url| url.as_str() == value) {
                    return Err(Violation::Url);
                }
            }
            _ => return Err(Violation::Target(self.namespace)),
        }
        if self
            .range
            .as_ref()
            .is_some_and(|range| range.start > range.end)
        {
            return Err(Violation::Range);
        }
        Ok(())
    }
}

impl SourceAddressBuilder {
    /// Adds one state or origin selector. Repetition and namespace mismatches fail at build.
    #[must_use]
    pub fn selector(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.0.selectors.push((key.into(), value.into()));
        self
    }

    /// Selects zero-based bytes `[start, end)` of a file or response.
    #[must_use]
    pub fn range(mut self, range: TextRange) -> Self {
        self.0.range = Some(range);
        self
    }

    /// Validates selectors, target and range before an address can be emitted.
    ///
    /// # Errors
    /// Refuses invalid selectors, target, range or encoded length.
    pub fn build(mut self) -> Result<SourceAddress, RiftError> {
        self.0.validate()?;
        let order = self.0.namespace.selectors();
        self.0
            .selectors
            .sort_by_key(|(key, _)| order.iter().position(|held| *held == key));
        Ok(self.0.spelled())
    }
}

impl fmt::Display for SourceAddress {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.text)
    }
}

impl fmt::Display for Spelling<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        #[cfg(test)]
        SPELLINGS.set(SPELLINGS.get() + 1);
        let address = self.0;
        write!(
            formatter,
            "{SOURCE_ADDRESS_PREFIX}{}",
            address.namespace.as_str()
        )?;
        for (key, value) in &address.selectors {
            write!(
                formatter,
                "&{key}={}",
                utf8_percent_encode(value, VALUE_ESCAPE_SET)
            )?;
        }
        let (key, value) = address.target.parts();
        write!(
            formatter,
            "&{key}={}",
            utf8_percent_encode(value, VALUE_ESCAPE_SET)
        )?;
        if let Some(range) = &address.range {
            write!(formatter, "#{}-{}", range.start, range.end)?;
        }
        Ok(())
    }
}

impl Serialize for SourceAddress {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.text)
    }
}

impl<'de> Deserialize<'de> for SourceAddress {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Self::parse(&String::deserialize(deserializer)?).map_err(serde::de::Error::custom)
    }
}

fn valid_value(value: &str) -> bool {
    !value.is_empty() && !value.chars().any(char::is_control)
}

fn parse_range(fragment: &str) -> Result<TextRange, SourceAddressViolation> {
    let offset = |value: &str| {
        if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
            return Err(SourceAddressViolation::Range);
        }
        if value.len() > 1 && value.starts_with('0') {
            return Err(SourceAddressViolation::LeadingZero);
        }
        value
            .parse::<u64>()
            .map_err(|_| SourceAddressViolation::Offset)
    };
    let (start, end) = fragment
        .split_once('-')
        .ok_or(SourceAddressViolation::Range)?;
    let range = TextRange {
        start: offset(start)?,
        end: offset(end)?,
    };
    if range.start > range.end {
        return Err(SourceAddressViolation::Range);
    }
    Ok(range)
}

impl schemars::JsonSchema for SourceAddress {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "SourceAddress".into()
    }

    fn json_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
        let patterns = [
            SourceNamespace::Local,
            SourceNamespace::Git,
            SourceNamespace::Cargo,
            SourceNamespace::Pypi,
            SourceNamespace::Npm,
            SourceNamespace::Maven,
            SourceNamespace::Stdlib,
            SourceNamespace::Url,
        ]
        .map(|namespace| schemars::json_schema!({"pattern": address_pattern(namespace)}));
        schemars::json_schema!({
            "type": "string",

            "oneOf": patterns,
            "not": {"anyOf": [
                {"pattern": "&(?:path|submodule)=(?:/|[A-Za-z]:)"},
                {"pattern": "&(?:path|submodule)=[^&#]*(?:%5C|%0[0-9A-F]|%1[0-9A-F]|%7F)"}
            ]},
            "description": "Source address with namespace-specific origin and state selectors, a recorded path or fileless key, and an optional half-open byte range. Values use canonical percent-encoding and decode once. File length, symlinks, location and access are checked by the reader.",
            "examples": [
                "rift://source?namespace=local&path=src/lib.rs#0-12",
                "rift://source?namespace=stdlib&runtime=cpython&revision=3.14.0&key=builtins.len",
                "rift://source?namespace=url&url=https://example.com/main.js"
            ]
        })
    }
}

fn address_pattern(namespace: SourceNamespace) -> String {
    // An ASCII byte the codec escapes, or one complete UTF-8 character.
    const ESCAPE: &str = concat!(
        r"(?:%(?:[01][0-9A-F]|2[02356B]|3[CEF]|5[B-E]|60|7[B-DF])|",
        super::utf8_multibyte_escape_pattern!(),
        r")"
    );
    const LITERAL: &str = r"[A-Za-z0-9._~:@!$'()*,;=-]";
    const NON_DOT: &str = r"[A-Za-z0-9_~:@!$'()*,;=-]";
    const RANGE: &str = r"(?:#(?:0|[1-9][0-9]*)-(?:0|[1-9][0-9]*))?";
    let value = format!("(?:{LITERAL}|/|{ESCAPE})+");
    let segment = format!(r"(?:\.*(?:{NON_DOT}|{ESCAPE})(?:{LITERAL}|{ESCAPE})*|\.{{3,}})");
    let selectors = namespace
        .selectors()
        .iter()
        .filter_map(|key| match *key {
            "revision" if namespace == SourceNamespace::Local => {
                Some(format!("(?:&revision={value}|&cached=true)?"))
            }
            "cached" => None,
            "submodule" => Some(format!("(?:&submodule={segment}(?:/{segment})*)?")),
            _ => Some(format!("(?:&{key}={value})?")),
        })
        .collect::<String>();
    let target = if namespace == SourceNamespace::Url {
        format!("&url={value}{RANGE}")
    } else {
        format!("(?:&path={segment}(?:/{segment})*{RANGE}|&key={value})")
    };
    format!(
        "^rift://source\\?namespace={}{selectors}{target}$",
        namespace.as_str()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_selector_set_on_an_address_lands_in_canonical_order() {
        let address = SourceAddress::parse(
            "rift://source?namespace=local&project=local&worktree=local&profile=docs&path=a.md#0-4",
        )
        .expect("address");
        assert_eq!(
            address
                .with_selector("worktree", "agent-a")
                .expect("named")
                .as_str(),
            "rift://source?namespace=local&project=local&worktree=agent-a&profile=docs&path=a.md#0-4"
        );
        let plain = SourceAddress::parse("rift://source?namespace=local&path=a.rs").expect("plain");
        assert_eq!(
            plain.with_selector("worktree", ".").expect("main").as_str(),
            "rift://source?namespace=local&worktree=.&path=a.rs"
        );
    }

    #[test]
    fn local_file_validates_paths_and_preserves_long_addresses() {
        let path = "é".repeat(4_000);
        let exact = SourceAddress::local_file(path.clone()).expect("long Unicode source path");
        assert_eq!(SourceAddress::parse(exact.as_str()).expect("replay"), exact);
        for path in [
            "../outside.rs".to_owned(),
            String::new(),
            "a\\b.rs".to_owned(),
        ] {
            assert!(SourceAddress::local_file(path).is_err());
        }
    }

    #[test]
    fn round_trips_every_namespace_and_fileless_origins() {
        for value in [
            "rift://source?namespace=local&path=src/main.rs",
            "rift://source?namespace=local&project=demo&worktree=feature&submodule=vendor/lib&revision=refs/heads/main&profile=docs&path=src/main.rs#0-12",
            "rift://source?namespace=local&cached=true&path=src/main.rs#0-0",
            "rift://source?namespace=git&host=github.com&repository=volarized/rift&submodule=vendor/lib&revision=main&path=src/main.rs",
            "rift://source?namespace=cargo&registry=crates.io&package=regex-syntax&revision=0.8.8&artifact=regex-syntax-0.8.8.crate&path=src/lib.rs",
            "rift://source?namespace=pypi&registry=pypi.org&package=beacon-tools&revision=1.2.0&artifact=beacon_tools-1.2.0-py3-none-any.whl&path=beacon/__init__.py#30-54",
            "rift://source?namespace=npm&registry=registry.npmjs.org&package=@acme/ui&revision=1.2.0&artifact=ui-1.2.0.tgz&path=src/Button.tsx",
            "rift://source?namespace=maven&registry=repo.maven.apache.org/maven2&package=com.acme:demo&revision=1.2.0&artifact=demo-1.2.0-sources.jar&path=com/acme/Main.java",
            "rift://source?namespace=stdlib&runtime=cpython&revision=3.14.0&path=Lib/os.py",
            "rift://source?namespace=stdlib&runtime=cpython&revision=3.14.0&key=builtins.len",
            "rift://source?namespace=local&key=expansion:123",
            "rift://source?namespace=url&url=https://example.com/a.js%3Fv=1%26x=a%2Bb%23part#1-8",
        ] {
            let parsed =
                SourceAddress::parse(value).unwrap_or_else(|error| panic!("{value}: {error}"));
            assert_eq!(parsed.to_string(), value);
            let json = serde_json::to_string(&parsed).expect("source JSON");
            assert_eq!(
                serde_json::from_str::<SourceAddress>(&json).expect("source JSON"),
                parsed
            );
            assert_eq!(
                parsed.namespace().as_str(),
                value
                    .split('&')
                    .next()
                    .expect("namespace")
                    .strip_prefix(SOURCE_ADDRESS_PREFIX)
                    .expect("prefix")
            );
        }
    }

    #[test]
    fn splits_before_one_decoding_pass_and_preserves_unicode() {
        let address = SourceAddress::builder(
            SourceNamespace::Local,
            SourceTarget::Path("src/é +&#%2F.rs".into()),
        )
        .selector("profile", "docs+examples&preview#1%25")
        .range(TextRange { start: 4, end: 9 })
        .build()
        .expect("escaped source");
        assert_eq!(
            address.to_string(),
            "rift://source?namespace=local&profile=docs%2Bexamples%26preview%231%2525&path=src/%C3%A9%20%2B%26%23%252F.rs#4-9"
        );
        let parsed = SourceAddress::parse(&address.to_string()).expect("decode once");
        assert_eq!(parsed.target(), address.target());
        assert_eq!(
            parsed.selector("profile"),
            Some("docs+examples&preview#1%25")
        );
        assert_eq!(parsed.range(), Some(&TextRange { start: 4, end: 9 }));
        assert_eq!(
            SourceAddress::parse("rift://source?namespace=local&path=%252E%252E/file.rs")
                .expect("literal percent names")
                .target(),
            &SourceTarget::Path("%2E%2E/file.rs".into())
        );
    }

    #[test]
    fn fileless_keys_round_trip_without_state_defaults() {
        for namespace in [
            SourceNamespace::Local,
            SourceNamespace::Git,
            SourceNamespace::Cargo,
            SourceNamespace::Pypi,
            SourceNamespace::Npm,
            SourceNamespace::Maven,
            SourceNamespace::Stdlib,
        ] {
            let address =
                SourceAddress::builder(namespace, SourceTarget::Key("origin:é/part+&#%2F".into()))
                    .build()
                    .expect("fileless origin");
            assert_eq!(
                SourceAddress::parse(&address.to_string()).expect("fileless round trip"),
                address
            );
            assert!(address.selectors.is_empty());
            assert!(address.with_range(TextRange { start: 0, end: 0 }).is_err());
        }
        let prefix = "rift://source?namespace=local&path=";
        let budget = 8_192 - prefix.len();
        let path = format!("{}{}", "%".repeat(budget / 3), "x".repeat(budget % 3));
        let exact =
            SourceAddress::builder(SourceNamespace::Local, SourceTarget::Path(path.clone()))
                .build()
                .expect("encoded source path");
        assert_eq!(exact.to_string().len(), 8_192);
        assert_eq!(
            SourceAddress::parse(&exact.to_string()).expect("encoded source path"),
            exact
        );
        assert!(exact.with_range(TextRange { start: 0, end: 0 }).is_ok());
        assert!(
            SourceAddress::builder(SourceNamespace::Local, SourceTarget::Path(path + "x"))
                .build()
                .is_ok()
        );
        for name in ["café.rs", "cafe\u{301}.rs"] {
            let address =
                SourceAddress::builder(SourceNamespace::Local, SourceTarget::Path(name.into()))
                    .build()
                    .expect("Unicode source path");
            assert_eq!(
                SourceAddress::parse(&address.to_string())
                    .expect("Unicode round trip")
                    .target(),
                &SourceTarget::Path(name.into())
            );
        }
        let oversized =
            SourceAddress::builder(SourceNamespace::Local, SourceTarget::Path("a".into()));
        assert!(
            oversized
                .clone()
                .selector("unknown", "value")
                .build()
                .is_err()
        );
        assert!(
            [
                "project",
                "worktree",
                "submodule",
                "revision",
                "cached",
                "profile",
                "project"
            ]
            .into_iter()
            .fold(oversized, |builder, key| builder.selector(key, "value"))
            .build()
            .is_err()
        );
        assert!(
            SourceAddress::builder(SourceNamespace::Cargo, SourceTarget::Path("a".into()))
                .selector("registry", "INVALID/")
                .build()
                .is_err()
        );
    }

    #[test]
    fn refuses_unknown_namespaces_repeated_selectors_and_invalid_combinations() {
        for value in [
            "rift://source?namespace=project&path=a",
            "rift://source?path=a&namespace=local",
            "rift://source?namespace=local",
            "rift://source?namespace=local&path=a&path=b",
            "rift://source?namespace=local&path=a&key=b",
            "rift://source?namespace=local&namespace=local&path=a",
            "rift://source?namespace=local&revision=main&revision=main&path=a",
            "rift://source?namespace=local&revision=main&cached=true&path=a",
            "rift://source?namespace=local&cached=false&path=a",
            "rift://source?namespace=local&cached=1&path=a",
            "rift://source?namespace=git&cached=true&path=a",
            "rift://source?namespace=local&repository=demo&path=a",
            "rift://source?namespace=url&path=a",
            "rift://source?namespace=local&url=https://example.com/",
            "rift://source?namespace=url&url=relative",
            "rift://source?namespace=url&url=https://EXAMPLE.com/",
            "rift://source?namespace=local&key=expansion#0-1",
            "rift://source?namespace=local&path=",
            "rift://source?namespace=local&key=",
            "rift://source?namespace=local&profile=&path=a",
            "rift://source?namespace=local&path=a&",
            "rift://source?namespace=local&path=a#",
        ] {
            assert!(SourceAddress::parse(value).is_err(), "{value}");
        }
        assert!(
            SourceAddress::builder(SourceNamespace::Local, SourceTarget::Path("a".into()))
                .selector("profile", "x")
                .selector("profile", "y")
                .build()
                .is_err()
        );
    }

    #[test]
    fn changing_an_occurrence_range_reuses_the_spelling_of_the_file() {
        let file = SourceAddress::parse(
            "rift://source?namespace=local&project=app&worktree=main&path=src/%23.rs",
        )
        .expect("file");
        super::SPELLINGS.set(0);
        let first = file
            .with_range(TextRange { start: 3, end: 11 })
            .expect("expression");
        let second = first
            .with_range(TextRange { start: 4, end: 7 })
            .expect("callee");
        assert_eq!(second.as_str(), format!("{}#4-7", file.as_str()));
        assert_eq!(second.without_range(), file);
        assert_eq!(super::SPELLINGS.get(), 0);
    }

    #[test]
    fn refuses_noncanonical_paths_ranges_and_escapes() {
        for path in [
            "/a", "a//b", "a/./b", "a/../b", "a/", "C:/a", "a%5Cb", "a%00b", "%2E%2E/a", "%2Fa",
            "a%2Fb", "%61", "%FF", "%", "%G0", "%1", "a+b", "a%2bb", "a%7Eb",
        ] {
            let value = format!("rift://source?namespace=local&path={path}");
            assert!(SourceAddress::parse(&value).is_err(), "{value}");
        }
        for range in [
            "-1-2",
            "1",
            "1-",
            "-2",
            "2-1",
            "01-2",
            "0-01",
            "0-1-2",
            "0-1#2",
            "0-%31",
            "0-18446744073709551616",
            "0-+1",
            " 0-1",
        ] {
            let value = format!("rift://source?namespace=local&path=a#{range}");
            assert!(SourceAddress::parse(&value).is_err(), "{value}");
        }
        assert!(
            SourceAddress::builder(SourceNamespace::Local, SourceTarget::Path("a".into()))
                .range(TextRange { start: 2, end: 1 })
                .build()
                .is_err()
        );
        assert!(
            SourceAddress::builder(SourceNamespace::Local, SourceTarget::Path("a".into()))
                .selector("submodule", "../b")
                .build()
                .is_err()
        );
    }

    #[test]
    fn builder_formats_selectors_in_namespace_order() {
        let address =
            SourceAddress::builder(SourceNamespace::Local, SourceTarget::Path("a".into()))
                .selector("profile", "docs")
                .selector("cached", "true")
                .selector("project", "demo")
                .build()
                .expect("ordered selectors");
        assert_eq!(
            address.to_string(),
            "rift://source?namespace=local&project=demo&cached=true&profile=docs&path=a"
        );
        assert!(
            SourceAddress::parse("rift://source?namespace=local&profile=docs&project=demo&path=a")
                .is_err()
        );
    }
}

#[cfg(test)]
mod schema_tests {
    use super::*;

    #[test]
    fn schema_and_codec_agree_on_namespaces_selectors_and_targets() {
        let schema =
            serde_json::to_value(schemars::schema_for!(SourceAddress)).expect("source schema");
        let validator = jsonschema::validator_for(&schema).expect("source pattern");
        for (value, accepted) in [
            ("rift://source?namespace=local&path=src/lib.rs#0-12", true),
            (
                "rift://source?namespace=local&project=demo&cached=true&profile=docs&path=src/caf%C3%A9%20file.rs",
                true,
            ),
            (
                "rift://source?namespace=local&submodule=vendor/lib&revision=refs/heads/main&path=src/lib.rs",
                true,
            ),
            (
                "rift://source?namespace=git&host=github.com&repository=volarized/rift&revision=main&path=src/lib.rs",
                true,
            ),
            (
                "rift://source?namespace=cargo&registry=crates.io&package=demo&revision=1.0.0&artifact=demo.crate&path=src/lib.rs",
                true,
            ),
            (
                "rift://source?namespace=pypi&registry=pypi.org&package=demo&revision=1.0.0&artifact=demo.whl&path=demo/__init__.py",
                true,
            ),
            (
                "rift://source?namespace=npm&registry=registry.npmjs.org&package=@acme/ui&revision=1.0.0&artifact=ui.tgz&path=dist/main.js",
                true,
            ),
            (
                "rift://source?namespace=maven&registry=repo.maven.apache.org/maven2&package=com.acme:demo&revision=1.0.0&artifact=demo.jar&path=com/acme/Main.java",
                true,
            ),
            (
                "rift://source?namespace=stdlib&runtime=cpython&revision=3.14.0&key=builtins.len",
                true,
            ),
            (
                "rift://source?namespace=url&url=https://example.com/a.js%3Fv=1%26x=a%2Bb%23part#1-8",
                true,
            ),
            ("rift://source?namespace=local&path=.../file.rs", true),
            ("rift://source?namespace=local&path=.gitignore", true),
            ("rift://source?namespace=local&path=caf%C3%A9.rs", true),
            ("rift://source?namespace=local&path=%61", false),
            ("rift://source?namespace=local&path=%FF", false),
            ("rift://source?namespace=local&path=a%2Fb", false),
            ("rift://source?namespace=local&key=a%2Fb", false),
            ("rift://source?namespace=local&path=%C0%AF", false),
            ("rift://source?namespace=project&path=a", false),
            ("rift://source?namespace=local&path=a&path=b", false),
            (
                "rift://source?namespace=local&revision=main&cached=true&path=a",
                false,
            ),
            ("rift://source?namespace=git&cached=true&path=a", false),
            ("rift://source?namespace=local&key=builtin#0-1", false),
            ("rift://source?namespace=local&path=a#01-2", false),
            ("rift://source?namespace=local&path=../a", false),
            ("rift://source?namespace=local&path=a/./b", false),
            ("rift://source?namespace=local&path=a//b", false),
            ("rift://source?namespace=local&path=/a", false),
            ("rift://source?namespace=local&path=C:/a", false),
            ("rift://source?namespace=local&path=a%5Cb", false),
            ("rift://source?namespace=local&path=a%00b", false),
        ] {
            assert_eq!(
                SourceAddress::parse(value).is_ok(),
                accepted,
                "codec: {value}"
            );
            assert_eq!(
                validator.is_valid(&serde_json::json!(value)),
                accepted,
                "schema: {value}"
            );
        }
    }

    #[test]
    fn slices_keep_origin_and_state_and_enforce_file_targets() {
        let source =
            SourceAddress::parse("rift://source?namespace=local&cached=true&path=src/lib.rs")
                .expect("cached source");
        let slice = source
            .with_range(TextRange { start: 1, end: 5 })
            .expect("slice");
        assert_eq!(
            slice.to_string(),
            "rift://source?namespace=local&cached=true&path=src/lib.rs#1-5"
        );
        assert_eq!(source.range(), None);
        assert_eq!(slice.without_range(), source);
        assert!(source.with_range(TextRange { start: 5, end: 1 }).is_err());
        let key =
            SourceAddress::parse("rift://source?namespace=stdlib&runtime=cpython&key=builtins.len")
                .expect("fileless source");
        assert!(key.with_range(TextRange { start: 0, end: 1 }).is_err());
        let span = crate::read::SourceUnitSpan {
            unit: crate::read::SourceAddress::local_file("src/é +&#%2F.rs").expect("local file"),
            range: TextRange { start: 1, end: 5 },
        };
        assert_eq!(
            span.saved_worktree_address()
                .expect("saved address")
                .to_string(),
            "rift://source?namespace=local&path=src/%C3%A9%20%2B%26%23%252F.rs#1-5"
        );
        let released = crate::read::SourceUnitSpan {
            unit: crate::read::SourceAddress::parse(
                "rift://source?namespace=cargo&package=demo&path=src/lib.rs",
            )
            .expect("internal released unit"),
            range: TextRange { start: 1, end: 5 },
        };
        assert!(released.saved_worktree_address().is_err());
    }
}
