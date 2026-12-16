use std::fmt;

use rift_error::RiftError;
use serde::{Deserialize, Serialize};

use super::{SymbolAddressViolation, valid_registry};

pub(super) const REGISTRY_BYTES_MAX: usize = 4_096;

/// A shipped package registry accepted by MCP symbol and edge selectors.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
pub enum KnownRegistry {
    /// The public registry for Cargo packages.
    #[serde(rename = "crates.io")]
    CratesIo,
    /// The public registry for npm packages.
    #[serde(rename = "npmjs.org")]
    NpmjsOrg,
    /// The Python Package Index.
    #[serde(rename = "pypi.org")]
    PypiOrg,
}

impl KnownRegistry {
    /// The shipped registry for an ecosystem with an official collector.
    #[must_use]
    pub fn default_for(manager: &str) -> Option<Self> {
        match manager {
            "cargo" => Some(Self::CratesIo),
            "npm" => Some(Self::NpmjsOrg),
            "pypi" => Some(Self::PypiOrg),
            _ => None,
        }
    }

    /// Returns the canonical registry endpoint.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::CratesIo => "crates.io",
            Self::NpmjsOrg => "npmjs.org",
            Self::PypiOrg => "pypi.org",
        }
    }
}

impl From<KnownRegistry> for Registry {
    fn from(value: KnownRegistry) -> Self {
        Self(value.as_str().to_owned())
    }
}

impl schemars::JsonSchema for KnownRegistry {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "KnownRegistry".into()
    }

    fn json_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
        schemars::json_schema!({
            "type": "string",
            "enum": [Self::CratesIo, Self::NpmjsOrg, Self::PypiOrg]
        })
    }
}

/// The canonical authority and optional path of a package registry.
#[derive(Clone, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(try_from = "String")]
pub struct Registry(String);

impl Registry {
    /// The shipped registry for an ecosystem with an official collector.
    #[must_use]
    pub fn default_for(manager: &str) -> Option<Self> {
        KnownRegistry::default_for(manager).map(Self::from)
    }

    /// Accepts the canonical registry endpoint, such as `npmjs.org`.
    ///
    /// # Errors
    /// Returns an owner or length violation for an invalid endpoint.
    pub fn parse(value: &str) -> Result<Self, RiftError> {
        Self::validate(value)?;
        Ok(Self(value.to_owned()))
    }

    /// Returns the canonical endpoint.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub(super) fn validate(value: &str) -> Result<(), RiftError> {
        if value.is_empty() || value.len() > REGISTRY_BYTES_MAX {
            return Err(SymbolAddressViolation::Length.into());
        }
        if !valid_registry(value) {
            return Err(SymbolAddressViolation::Namespace.into());
        }
        Ok(())
    }
}

impl TryFrom<String> for Registry {
    type Error = RiftError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::validate(&value)?;
        Ok(Self(value))
    }
}

impl fmt::Display for Registry {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl schemars::JsonSchema for Registry {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "Registry".into()
    }

    fn json_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
        schemars::json_schema!({
            "type": "string",
            "minLength": 1,
            "maxLength": REGISTRY_BYTES_MAX,
            "description": "Canonical registry authority and optional endpoint path. The server accepts an endpoint such as npmjs.org or registry.example/npm.",
            "examples": ["npmjs.org", "registry.example/npm"]
        })
    }
}

/// Maximum registry endpoints selected by one search.
pub const SEARCH_REGISTRIES_MAX: usize = 64;

/// Registry filter on package search.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, schemars::JsonSchema)]
#[serde(untagged)]
pub enum RegistryFilter {
    /// Selects one registry.
    One(Registry),
    /// Selects any listed registry.
    Any(#[schemars(length(min = 1, max = SEARCH_REGISTRIES_MAX))] Vec<Registry>),
}

impl RegistryFilter {
    /// Whether the selected registries include a package's defining registry.
    #[must_use]
    pub fn contains(&self, registry: &Registry) -> bool {
        match self {
            Self::One(selected) => selected == registry,
            Self::Any(selected) => selected.contains(registry),
        }
    }
}

impl<'de> Deserialize<'de> for RegistryFilter {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Input {
            One(Registry),
            Any(Vec<Registry>),
        }
        match Input::deserialize(deserializer)? {
            Input::One(registry) => Ok(Self::One(registry)),
            Input::Any(registries) if (1..=SEARCH_REGISTRIES_MAX).contains(&registries.len()) => {
                Ok(Self::Any(registries))
            }
            Input::Any(_) => Err(serde::de::Error::custom(
                "registry list must hold 1 to 64 endpoints",
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_registries_serialize_as_the_shipped_defaults() {
        for (manager, known) in [
            ("cargo", KnownRegistry::CratesIo),
            ("npm", KnownRegistry::NpmjsOrg),
            ("pypi", KnownRegistry::PypiOrg),
        ] {
            let registry = Registry::from(known);
            assert_eq!(Registry::default_for(manager), Some(registry.clone()));
            let value = serde_json::to_value(known).expect("known registry value");
            assert_eq!(value, registry.as_str());
            assert_eq!(
                serde_json::from_value::<KnownRegistry>(value).expect("known registry"),
                known
            );
        }
        assert_eq!(Registry::default_for("unknown"), None);
    }

    #[test]
    fn known_registry_schema_enumerates_every_endpoint() {
        const ALL: [KnownRegistry; 3] = [
            KnownRegistry::CratesIo,
            KnownRegistry::NpmjsOrg,
            KnownRegistry::PypiOrg,
        ];
        // A new variant fails to compile here until `ALL` lists it.
        let position = |known: KnownRegistry| match known {
            KnownRegistry::CratesIo => 0,
            KnownRegistry::NpmjsOrg => 1,
            KnownRegistry::PypiOrg => 2,
        };
        assert!(
            ALL.iter()
                .enumerate()
                .all(|(index, known)| position(*known) == index)
        );
        let schema = serde_json::to_value(schemars::schema_for!(KnownRegistry)).expect("schema");
        let listed: Vec<&str> = schema["enum"]
            .as_array()
            .expect("an enum of endpoints")
            .iter()
            .map(|value| value.as_str().expect("an endpoint string"))
            .collect();
        assert_eq!(listed, ALL.map(KnownRegistry::as_str));
        for known in ALL {
            assert_eq!(
                serde_json::from_value::<KnownRegistry>(known.as_str().into()).expect("accepted"),
                known
            );
        }
    }

    #[test]
    fn registry_serde_accepts_only_canonical_endpoints() {
        let value = "registry.example:8443/npm";
        let registry = Registry::parse(value).expect("canonical registry");
        assert_eq!(registry.as_str(), value);
        assert_eq!(registry.to_string(), value);
        assert_eq!(
            serde_json::to_value(&registry).expect("registry value"),
            value
        );
        assert_eq!(
            serde_json::from_value::<Registry>(serde_json::json!(value)).expect("registry value"),
            registry
        );
        for invalid in [
            "",
            "https://registry.example/npm",
            "REGISTRY.example",
            "user:password@registry.example",
            "registry.example/",
            "registry.example/npm?query",
            "registry.example/npm#fragment",
        ] {
            assert!(Registry::parse(invalid).is_err(), "{invalid}");
            assert!(
                serde_json::from_value::<Registry>(serde_json::json!(invalid)).is_err(),
                "{invalid}"
            );
        }
    }

    #[test]
    fn registry_accepts_the_byte_limit() {
        let prefix = "registry.example/";
        let at_limit = format!("{prefix}{}", "a".repeat(REGISTRY_BYTES_MAX - prefix.len()));
        assert!(Registry::parse(&at_limit).is_ok());
        assert!(Registry::parse(&format!("{at_limit}a")).is_err());
    }
}
