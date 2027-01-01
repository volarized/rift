//! Logical symbol addresses, independent of the owner and state selected by a lookup.

use std::fmt;

use rift_error::RiftError;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use super::{SYMBOL_URI_PREFIX, SymbolAddressViolation, SymbolPath};
use crate::read::Language;

/// Canonical escape of one symbol path byte or character: an ASCII byte the codec escapes, or
/// one complete UTF-8 character.
macro_rules! symbol_escape_pattern {
    () => {
        concat!(
            r"(?:%(?:[01][0-9A-F]|2[0235F]|3[CEF]|5[B-E]|60|7[B-DF])|",
            super::utf8_multibyte_escape_pattern!(),
            r")"
        )
    };
}

/// Structural public symbol spelling. The codec also checks dot segments and the decoded path.
pub const SYMBOL_ADDRESS_PATTERN: &str = concat!(
    r"^rift://symbol/[a-z][a-z0-9._-]*",
    r"(?:/",
    crate::read::identity_path_character!(),
    r"+)?(?:#(?:[A-Za-z0-9._!$&'()*+,;=:@~/-]|",
    symbol_escape_pattern!(),
    r")*)?$"
);

/// A language-qualified logical symbol address with no owner or release in its URI.
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct SymbolAddress(std::sync::Arc<str>);

impl SymbolAddress {
    /// Builds an address from producer-normalized language, module and member names.
    /// The language has no dialect. An empty module and an empty export are valid.
    ///
    /// # Errors
    /// Refuses a dialect, invalid language, invalid path.
    pub fn new(language: &Language, path: &SymbolPath) -> Result<Self, RiftError> {
        if language.dialect.is_some() || reserved_language(&language.name) {
            return Err(SymbolAddressViolation::Language.into());
        }
        let parsed_language = Language::from_identity_segment(&language.name)
            .map_err(|_| RiftError::from(SymbolAddressViolation::Language))?;
        if parsed_language != *language {
            return Err(SymbolAddressViolation::Language.into());
        }
        let path = path.wire()?;
        let delimiter = if path.is_empty() || path.starts_with('#') {
            ""
        } else {
            "/"
        };
        let value = format!("{SYMBOL_URI_PREFIX}{}{delimiter}{path}", language.name);
        Ok(Self(value.into()))
    }

    /// Splits the language, module and members before decoding each segment once.
    ///
    /// # Errors
    /// Refuses noncanonical languages, paths and escapes.
    pub fn parse(value: &str) -> Result<Self, RiftError> {
        let (language, path) = Self::decode(value)?;
        let address = Self::new(&language, &path)?;
        if address.as_str() != value {
            return Err(SymbolAddressViolation::Noncanonical.into());
        }
        Ok(address)
    }

    /// [`Self::parse`] for any escapes in the path. The address has its canonical spelling,
    /// which a refusal can show.
    pub(crate) fn parse_lenient(value: &str) -> Result<Self, RiftError> {
        let (language, path) = split_language(value)?;
        Self::new(&language, &SymbolPath::decode(path)?)
    }

    fn decode(value: &str) -> Result<(Language, SymbolPath), RiftError> {
        let (language, path) = split_language(value)?;
        Ok((language, SymbolPath::parse(path)?))
    }

    /// The canonical public address.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The semantic language. Dialects belong to sources.
    ///
    /// # Panics
    /// Panics if a constructor admits a malformed address.
    #[must_use]
    pub fn language(&self) -> Language {
        let (language, _) = self.split();
        Language::from_identity_segment(language).expect("validated logical symbol address")
    }

    /// The decoded module and member paths, preserving an absent or empty fragment.
    ///
    /// # Panics
    /// Panics if a constructor admits a malformed address.
    #[must_use]
    pub fn path(&self) -> SymbolPath {
        let (_, path) = self.split();
        SymbolPath::decode(path).expect("validated logical symbol address")
    }

    /// Replaces the module and member paths within the same semantic language.
    ///
    /// # Errors
    /// Refuses invalid path components.
    pub fn with_path(&self, path: &SymbolPath) -> Result<Self, RiftError> {
        Self::new(&self.language(), path)
    }

    /// Decoded module and member components in path order.
    #[must_use]
    pub fn qualified_path(&self) -> Vec<String> {
        self.path().as_components().to_vec()
    }

    /// Takes the canonical public address spelling.
    #[must_use]
    pub fn into_string(self) -> String {
        self.0.to_string()
    }

    /// The language and the encoded path. Every constructor checked both, so reading one
    /// part neither decodes the other nor checks its spelling again.
    fn split(&self) -> (&str, &str) {
        split_address(self.as_str()).expect("validated logical symbol address")
    }
}

/// The language and the encoded path of `value`.
fn split_language(value: &str) -> Result<(Language, &str), RiftError> {
    let (language, path) = split_address(value).ok_or(SymbolAddressViolation::Structure)?;
    let language = Language::from_identity_segment(language)
        .map_err(|_| RiftError::from(SymbolAddressViolation::Language))?;
    Ok((language, path))
}

/// The language segment and the encoded path of `value`, or `None` without the prefix of a
/// symbol address.
fn split_address(value: &str) -> Option<(&str, &str)> {
    let body = value.strip_prefix(SYMBOL_URI_PREFIX)?;
    let (language, path) = body.split_at(body.find(['/', '#']).unwrap_or(body.len()));
    Some((language, path.strip_prefix('/').unwrap_or(path)))
}

// Source authorities are never semantic languages.
fn reserved_language(language: &str) -> bool {
    matches!(
        language,
        "local" | "git" | "cargo" | "pypi" | "npm" | "maven" | "stdlib" | "url"
    )
}

impl get_size2::GetSize for SymbolAddress {
    fn get_size(&self) -> usize {
        std::mem::size_of::<Self>() + self.as_str().len()
    }
    fn get_size_with_tracker<T: get_size2::GetSizeTracker>(&self, tracker: T) -> (usize, T) {
        let (heap, tracker) = self.get_heap_size_with_tracker(tracker);
        (std::mem::size_of::<Self>() + heap, tracker)
    }
    fn get_heap_size_with_tracker<T: get_size2::GetSizeTracker>(&self, tracker: T) -> (usize, T) {
        let (heap, tracker) = get_size2::GetSize::get_heap_size_with_tracker(&self.0, tracker);
        (heap + 2 * std::mem::size_of::<usize>(), tracker)
    }
}

impl fmt::Display for SymbolAddress {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl Serialize for SymbolAddress {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for SymbolAddress {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Self::parse(&String::deserialize(deserializer)?).map_err(serde::de::Error::custom)
    }
}

impl schemars::JsonSchema for SymbolAddress {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "SymbolAddress".into()
    }
    fn json_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
        schemars::json_schema!({
            "type": "string",

            "pattern": SYMBOL_ADDRESS_PATTERN,
            "not": {"anyOf": [
                {"pattern": "^rift://symbol/(?:local|git|cargo|pypi|npm|maven|stdlib|url)(?:[/#]|$)"},
                {"pattern": "^rift://symbol/[^/#]+/(?:#|$|/|[^#]*(?://|/(?:#|$)))"},
                {"pattern": "^rift://symbol/[^/#]+/(?:[^#]*/)?\\.{1,2}(?:/|#|$)"}
            ]},
            "description": "Logical symbol address qualified by language, module and optional member path. Sources carry the selected owner, state and dialect.",
            "examples": ["rift://symbol/rust/demo#Sender/send", "rift://symbol/java#Main/main", "rift://symbol/javascript/demo#"]
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_languages_module_and_member_boundaries() {
        for value in [
            "rift://symbol/rust/demo#Sender/send",
            "rift://symbol/python/builtins#len",
            "rift://symbol/javascript/@acme/ui/button#Button",
            "rift://symbol/typescript/src/Button#Button",
            "rift://symbol/java#Main/main",
            "rift://symbol/java",
            "rift://symbol/javascript/demo#.",
            "rift://symbol/javascript/demo#../",
            "rift://symbol/javascript/demo#",
            "rift://symbol/javascript#",
            "rift://symbol/javascript/demo#a//b/",
            "rift://symbol/javascript/demo#a%2Fb%23c",
            "rift://symbol/css/src/theme#input%5Bdisabled%5D",
            "rift://symbol/kotlin/com/acme/cfg#load",
            "rift://symbol/vue/src/Panel#default",
            "rift://symbol/svelte/src/Panel#default",
            "rift://symbol/tailwind/src/theme#beacon",
            "rift://symbol/rust/%E6%A8%A1%E5%9D%97#caf%C3%A9",
            "rift://symbol/python/demo#%EF%AC%80",
            "rift://symbol/javascript/@module#name",
            "rift://symbol/javascript/demo#%252F%2523%2525",
            "rift://symbol/rust/demo!$&'()*+,;=:@~#member!$&'()*+,;=:@~",
        ] {
            let address =
                SymbolAddress::parse(value).unwrap_or_else(|error| panic!("{value}: {error}"));
            assert_eq!(address.to_string(), value);
            let json = serde_json::to_string(&address).expect("symbol JSON");
            assert_eq!(
                serde_json::from_str::<SymbolAddress>(&json).expect("symbol JSON"),
                address
            );
            assert_eq!(
                SymbolAddress::new(&address.language(), &address.path()).expect("parts"),
                address
            );
        }
        let empty_module =
            SymbolAddress::parse("rift://symbol/java#Main/main").expect("empty module");
        assert!(empty_module.path().module().is_empty());
        assert_eq!(empty_module.path().declarations(), &["Main", "main"]);
        let module = SymbolAddress::parse("rift://symbol/javascript/demo").expect("module");
        let empty_export =
            SymbolAddress::parse("rift://symbol/javascript/demo#").expect("empty export");
        assert_ne!(module, empty_export);
        assert!(module.path().declarations().is_empty());
        assert_eq!(empty_export.path().declarations(), &[""]);
        let literal = SymbolAddress::parse("rift://symbol/javascript/demo#%252F%2523%2525")
            .expect("decode once");
        assert_eq!(literal.path().declarations(), &["%2F%23%25"]);
        assert_eq!(
            SymbolAddress::parse("rift://symbol/javascript/demo#a%2Fb%23c")
                .expect("escaped member")
                .path()
                .declarations(),
            &["a/b#c"]
        );
    }

    #[test]
    fn refuses_retired_owner_dialect_and_noncanonical_forms() {
        for value in [
            "rift://symbol/typescript:tsx/src/Button#Button",
            "rift://symbol/Rust/demo#x",
            "rift://symbol/",
            "rift://symbol/rust/",
            "rift://symbol/rust//#x",
            "rift://symbol/rust/demo//foo#x",
            "rift://symbol/rust/demo#x#y",
            "rift://symbol/rust/demo#%FF",
            "rift://symbol/rust/demo#%",
            "rift://symbol/rust/demo#%1",
            "rift://symbol/rust/demo#%GG",
            "rift://symbol/rust/demo#%61",
            "rift://symbol/rust/demo#caf%c3%a9",
            "rift://symbol/rust/demo#é",
            "rift://symbol/rust/../demo#x",
            "rift://symbol/rust/demo#%2E",
            "rift://symbol/rust/demo#%00",
            "rift://symbol/rust/demo#%0A",
            "rift://symbol/rust/demo#x?revision=main",
        ] {
            assert!(SymbolAddress::parse(value).is_err(), "{value}");
            assert!(
                serde_json::from_value::<SymbolAddress>(serde_json::json!(value)).is_err(),
                "{value}"
            );
        }
        let language = Language::from_identity_segment("typescript:tsx").expect("source language");
        assert!(
            SymbolAddress::new(&language, &SymbolPath::from_module(vec!["demo".into()])).is_err()
        );
        let invalid = Language {
            name: "Rust".into(),
            dialect: None,
        };
        assert!(SymbolAddress::new(&invalid, &SymbolPath::from_module(vec![])).is_err());
        let language = Language {
            name: "rust:extra".into(),
            dialect: None,
        };
        assert!(SymbolAddress::new(&language, &SymbolPath::from_module(vec![])).is_err());
        let language = Language::from_identity_segment("rust").expect("language");
        assert_eq!(
            SymbolAddress::new(&language, &SymbolPath::file("src/lib.rs", vec![]))
                .expect("logical file path")
                .as_str(),
            "rift://symbol/rust/src/lib.rs"
        );
        assert!(
            SymbolAddress::new(&language, &SymbolPath::from_module(vec![String::new()])).is_err()
        );
    }

    #[test]
    fn long_valid_addresses_round_trip_through_codec_and_schema() {
        let language = Language::from_identity_segment("rust").expect("language");
        let path = SymbolPath::declaration(vec!["模块".repeat(4_000)], vec!["é".repeat(4_000)]);
        let address = SymbolAddress::new(&language, &path).expect("long logical address");
        assert_eq!(
            SymbolAddress::parse(address.as_str()).expect("replay"),
            address
        );
        let schema = serde_json::to_value(schemars::schema_for!(SymbolAddress)).expect("schema");
        assert!(
            jsonschema::validator_for(&schema)
                .expect("validator")
                .is_valid(&serde_json::json!(address.as_str()))
        );
    }

    #[test]
    fn schema_preserves_empty_modules_and_exports() {
        let schema =
            serde_json::to_value(schemars::schema_for!(SymbolAddress)).expect("symbol schema");
        let validator = jsonschema::validator_for(&schema).expect("symbol pattern");
        for (value, accepted) in [
            ("rift://symbol/java#Main/main", true),
            ("rift://symbol/java", true),
            ("rift://symbol/javascript/demo#", true),
            ("rift://symbol/javascript/demo#a//b", true),
            ("rift://symbol/javascript/demo#a%2Fb", true),
            ("rift://symbol/javascript/demo#..", true),
            ("rift://symbol/python/demo#%EF%AC%80", true),
            ("rift://symbol/rust/%E6%A8%A1%E5%9D%97#x", true),
            ("rift://symbol/rust/demo#%61", false),
            ("rift://symbol/rust/demo#%FF", false),
            ("rift://symbol/rust/demo#%C0%AF", false),
            ("rift://symbol/rust/demo#%ED%A0%80", false),
            ("rift://symbol/rust/demo#%2b", false),
            ("rift://symbol/rust/demo#x", true),
            ("rift://symbol/typescript:tsx/demo#x", false),
            ("rift://symbol/rust/../demo#x", false),
        ] {
            assert_eq!(
                validator.is_valid(&serde_json::json!(value)),
                accepted,
                "{value}"
            );
        }
    }
}
