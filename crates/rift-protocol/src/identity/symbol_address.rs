//! Logical symbol addresses, independent of the owner and state selected by a lookup.

use std::fmt;

use rift_error::RiftError;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use super::{SYMBOL_FQDN_BYTES_MAX, SYMBOL_URI_PREFIX, SymbolFqdnViolation, SymbolPath};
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
    r"(?:/(?:[A-Za-z0-9._!$&'()*+,;=:@~-]|",
    symbol_escape_pattern!(),
    r")+(?:/(?:[A-Za-z0-9._!$&'()*+,;=:@~-]|",
    symbol_escape_pattern!(),
    r")+)*)?(?:#(?:[A-Za-z0-9._!$&'()*+,;=:@~/-]|",
    symbol_escape_pattern!(),
    r")*)?$"
);

/// A language-qualified logical symbol address with no owner or release in its URI.
/// Namespace-scoped [`super::SymbolFqdn`] values remain distinct internal lookup identities.
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct SymbolAddress(std::sync::Arc<str>);

impl SymbolAddress {
    /// Builds an address from producer-normalized language, module and member names.
    /// The language has no dialect. An empty module and an empty export are valid.
    ///
    /// # Errors
    /// Refuses a dialect, invalid language, file-module marker, invalid path or encoded length.
    pub fn new(language: &Language, path: &SymbolPath) -> Result<Self, RiftError> {
        if language.dialect.is_some() || reserved_language(&language.name) {
            return Err(SymbolFqdnViolation::Language.into());
        }
        let parsed_language = Language::from_identity_segment(&language.name)
            .map_err(|_| RiftError::from(SymbolFqdnViolation::Language))?;
        if parsed_language != *language {
            return Err(SymbolFqdnViolation::Language.into());
        }
        let path = path.logical_wire()?;
        let delimiter = if path.is_empty() || path.starts_with('#') {
            ""
        } else {
            "/"
        };
        let value = format!("{SYMBOL_URI_PREFIX}{}{delimiter}{path}", language.name);
        if value.len() > SYMBOL_FQDN_BYTES_MAX {
            return Err(SymbolFqdnViolation::Length.into());
        }
        Ok(Self(value.into()))
    }

    /// Splits the language, module and members before decoding each segment once.
    ///
    /// # Errors
    /// Refuses retired owner-qualified forms and noncanonical languages, paths and escapes.
    pub fn parse(value: &str) -> Result<Self, RiftError> {
        if value.len() > SYMBOL_FQDN_BYTES_MAX {
            return Err(SymbolFqdnViolation::Length.into());
        }
        let (language, path) = Self::decode(value)?;
        let address = Self::new(&language, &path)?;
        if address.as_str() != value {
            return Err(SymbolFqdnViolation::Noncanonical.into());
        }
        Ok(address)
    }

    fn decode(value: &str) -> Result<(Language, SymbolPath), RiftError> {
        let body = value
            .strip_prefix(SYMBOL_URI_PREFIX)
            .ok_or(SymbolFqdnViolation::Structure)?;
        let boundary = body.find(['/', '#']).unwrap_or(body.len());
        let language = Language::from_identity_segment(&body[..boundary])
            .map_err(|_| RiftError::from(SymbolFqdnViolation::Language))?;
        let path = body[boundary..]
            .strip_prefix('/')
            .unwrap_or(&body[boundary..]);
        Ok((language, SymbolPath::parse_logical(path)?))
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
        self.parts().0
    }

    /// The decoded module and member paths, preserving an absent or empty fragment.
    ///
    /// # Panics
    /// Panics if a constructor admits a malformed address.
    #[must_use]
    pub fn path(&self) -> SymbolPath {
        self.parts().1
    }

    fn parts(&self) -> (Language, SymbolPath) {
        Self::decode(self.as_str()).expect("validated logical symbol address")
    }
}

// These are source authorities and retired owner prefixes, never semantic languages.
fn reserved_language(language: &str) -> bool {
    matches!(
        language,
        "local" | "git" | "cargo" | "pypi" | "npm" | "maven" | "stdlib" | "url"
    )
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
            "maxLength": SYMBOL_FQDN_BYTES_MAX,
            "pattern": SYMBOL_ADDRESS_PATTERN,
            "not": {"anyOf": [
                {"pattern": "^rift://symbol/(?:local|git|cargo|pypi|npm|maven|stdlib|url)(?:[/#]|$)"},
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
            "rift://symbol/javascript/@file#name",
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
            "rift://symbol/local/~/rust/demo#x",
            "rift://symbol/local@service/~/rust/demo#x",
            "rift://symbol/npm/@acme/ui/~/typescript/demo#x",
            "rift://symbol/cargo/demo/~/rust/demo#x",
            "rift://symbol/pypi/demo/~/python/demo#x",
            "rift://symbol/stdlib/cpython/~/python/demo#x",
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
        assert!(SymbolAddress::new(&language, &SymbolPath::file("src/lib.rs", vec![])).is_err());
        assert!(
            SymbolAddress::new(&language, &SymbolPath::from_module(vec![String::new()])).is_err()
        );
    }

    #[test]
    fn checks_input_and_encoded_length_limits() {
        let prefix = "rift://symbol/rust/demo#";
        let exact = format!(
            "{prefix}{}",
            "x".repeat(SYMBOL_FQDN_BYTES_MAX - prefix.len())
        );
        assert!(SymbolAddress::parse(&exact).is_ok());
        assert!(SymbolAddress::parse(&(exact + "x")).is_err());
        let language = Language::from_identity_segment("rust").expect("language");
        let path = SymbolPath::declaration(
            vec!["demo".into()],
            vec!["é".repeat(SYMBOL_FQDN_BYTES_MAX / 3)],
        );
        assert!(SymbolAddress::new(&language, &path).is_err());
        let path = SymbolPath::from_module(vec!["x".repeat(SYMBOL_FQDN_BYTES_MAX)]);
        assert!(SymbolAddress::new(&language, &path).is_err());
        let path = SymbolPath::from_module(vec!["x".repeat(SYMBOL_FQDN_BYTES_MAX + 1)]);
        assert!(SymbolAddress::new(&language, &path).is_err());
    }

    #[test]
    fn schema_preserves_empty_modules_and_exports() {
        let schema =
            serde_json::to_value(schemars::schema_for!(SymbolAddress)).expect("symbol schema");
        let validator = jsonschema::validator_for(&schema).expect("symbol pattern");
        assert_eq!(schema["maxLength"], SYMBOL_FQDN_BYTES_MAX);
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
            ("rift://symbol/local/~/rust/demo#x", false),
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
