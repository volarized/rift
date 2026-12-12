//! Canonical namespaces and logical paths for symbol FQDNs.

use rift_error::{RiftError, errors};

use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, percent_decode_str, utf8_percent_encode};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::read::Language;

mod origin;
mod path;
mod registry;
mod source_address;
mod symbol_address;

pub use symbol_address::{SYMBOL_ADDRESS_PATTERN, SymbolAddress};

pub use source_address::{
    SOURCE_ADDRESS_PREFIX, SourceAddress, SourceAddressBuilder, SourceNamespace, SourceTarget,
};

pub use origin::ReleaseOrigin;
pub use path::SymbolPath;
pub use registry::{KnownRegistry, Registry, RegistryFilter, SEARCH_REGISTRIES_MAX};

/// Maximum encoded size of a symbol FQDN in bytes.
pub const SYMBOL_FQDN_BYTES_MAX: usize = 8_192;

/// Structural local scope pattern. The codec also refuses reserved registration names.
pub const LOCAL_SCOPE_PATTERN: &str = r"^local(?:@[a-z][a-z0-9_-]*)?(?::[a-z][a-z0-9_-]*)?$";

/// Local scope names reserved for the corpora a scope selects by keyword.
pub const LOCAL_SCOPE_RESERVED_PATTERN: &str = r"[@:](?:local|global|all)(?::|$)";

/// Separator between a project and one of its profiles in a local scope and a symbol namespace.
pub const PROFILE_SEPARATOR: char = ':';

/// Leading word of every local scope and local symbol namespace.
const LOCAL_SCOPE_PREFIX: &str = "local";

/// Separator between `local` and a project's registration name.
const REGISTRATION_SEPARATOR: char = '@';

/// Prefix shared by canonical symbol addresses.
pub const SYMBOL_URI_PREFIX: &str = "rift://symbol/";

/// Prefix shared by canonical namespace addresses.
pub const NAMESPACE_URI_PREFIX: &str = "rift://namespace/";

macro_rules! package_namespace_elements_pattern {
    () => {
        r"(?:/(?:~{2,}|~*[A-Za-z0-9._!$&'()*+,;=:@-][A-Za-z0-9._!$&'()*+,;=:@~-]*))+"
    };
}
pub(crate) use package_namespace_elements_pattern;

/// Structural wire pattern. The codec also validates namespace coordinates and canonical spelling.
pub const SYMBOL_FQDN_PATTERN: &str = concat!(
    r"^rift://symbol/(?:local(?:@[a-z][a-z0-9_-]*)?(?::[a-z][a-z0-9_-]*)?",
    r"|stdlib/[a-z][a-z0-9_-]*",
    r"|[a-z][a-z0-9_-]*",
    package_namespace_elements_pattern!(),
    r")/~/",
    r"[a-z][a-z0-9._-]*(?::[a-z][a-z0-9._-]*)?/",
    r"(?:[A-Za-z0-9._!$&'()*+,;=:@~-]|%[0-9A-F]{2})+",
    r"(?:/(?:[A-Za-z0-9._!$&'()*+,;=:@~-]|%[0-9A-F]{2})+)*",
    r"(?:#(?:[A-Za-z0-9._!$&'()*+,;=:@~-]|%[0-9A-F]{2})+",
    r"(?:/(?:[A-Za-z0-9._!$&'()*+,;=:@~-]|%[0-9A-F]{2})+)*)?$"
);

const NAMESPACE_BOUNDARY: &str = "/~/";

/// Structural physical source pattern. The codec also validates decoded paths and spelling.
pub const SOURCE_UNIT_ID_PATTERN: &str = concat!(
    r"^rift://source/[a-z][a-z0-9_.-]{0,127}/",
    r"(?:[A-Za-z0-9._!$&'()*+,;=:@~-]|%[0-9A-F]{2})+",
    r"(?:/(?:[A-Za-z0-9._!$&'()*+,;=:@~-]|%[0-9A-F]{2})+)*$"
);

/// Structural generic source pattern used beside released namespace validation.
pub const GENERIC_SOURCE_UNIT_ID_PATTERN: &str = concat!(
    r"^rift://source/[a-z][a-z0-9_.-]{0,127}/",
    r"(?:[A-Za-z0-9._!$&'()*+,;=:@~-]|%(?:2[0-9A-E]|[34689A-F][0-9A-F]|5[0-9ABDEF]|7[0-9A-E]))+",
    r"(?:/(?:[A-Za-z0-9._!$&'()*+,;=:@~-]|%(?:2[0-9A-E]|[34689A-F][0-9A-F]|5[0-9ABDEF]|7[0-9A-E]))+)*$"
);

/// Structural released source pattern used beside generic source resolver validation.
pub const RELEASED_SOURCE_UNIT_ID_PATTERN: &str = concat!(
    r"^rift://source/(?:(?:cargo|npm|pypi)",
    package_namespace_elements_pattern!(),
    r"|stdlib/[a-z][a-z0-9_-]*)/~/",
    r"(?:[A-Za-z0-9._!$&'()*+,;=:@~-]|%(?:2[0-9A-E]|[34689A-F][0-9A-F]|5[0-9ABDEF]|7[0-9A-D]))+",
    r"(?:/(?:[A-Za-z0-9._!$&'()*+,;=:@~-]|%(?:2[0-9A-E]|[34689A-F][0-9A-F]|5[0-9ABDEF]|7[0-9A-D]))+)*$"
);

pub(crate) const RELEASED_SOURCE_DRIVE_PATTERN: &str = concat!(
    r"^rift://source/(?:(?:cargo|npm|pypi)",
    package_namespace_elements_pattern!(),
    r"|stdlib/[a-z][a-z0-9_-]*)/~/[A-Za-z]:"
);

/// Encoded width of a complete SHA-256 revision.
const REVISION_HEX_BYTES: usize = 64;

/// RFC 3986 path characters, excluding the hierarchy delimiter and `~`.
const COMPONENT_ESCAPE_SET: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'.')
    .remove(b'_')
    .remove(b'-')
    .remove(b'!')
    .remove(b'$')
    .remove(b'&')
    .remove(b'\'')
    .remove(b'(')
    .remove(b')')
    .remove(b'*')
    .remove(b'+')
    .remove(b',')
    .remove(b';')
    .remove(b'=')
    .remove(b':')
    .remove(b'@');

/// Symbol module and fragment segments retain literal tildes.
const SYMBOL_COMPONENT_ESCAPE_SET: &AsciiSet = &COMPONENT_ESCAPE_SET.remove(b'~');

/// Generic source-unit keys retain hierarchy and literal tildes.
const SOURCE_UNIT_ESCAPE_SET: &AsciiSet = &COMPONENT_ESCAPE_SET.remove(b'/').remove(b'~');

/// Defining namespace of a logical symbol.
#[derive(
    Clone, Debug, Deserialize, Eq, PartialEq, Ord, PartialOrd, Hash, schemars::JsonSchema, Serialize,
)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum SymbolNamespace<RegistryField = String> {
    /// The project served by the current workspace.
    Local,
    /// An explicitly registered project in the current connection.
    NamedLocal {
        /// Accepted registration name.
        name: String,
    },
    /// One profile defined in the root workspace configuration.
    ProfileLocal {
        /// Accepted profile name.
        name: String,
    },
    /// One profile defined in the root configuration of a registered project.
    NamedProfileLocal {
        /// Accepted registration name of the project.
        project: String,
        /// Profile name defined in that project's root configuration.
        name: String,
    },
    /// One package from its defining registry, across its releases. A release revision
    /// names the version a read selects.
    Package {
        /// Naming authority for this package, as `cargo`, `npm` or `pypi`.
        manager: String,
        /// Canonical registry authority and optional endpoint path.
        registry: RegistryField,
        /// Canonical package name, including an npm scope when present.
        name: String,
    },
    /// Standard-library object owned by a runtime or compiler, across its releases. A
    /// release revision names the version a read selects.
    Runtime {
        /// Canonical runtime or compiler name.
        runtime: String,
    },
}

/// Namespace selected by a symbol address. Package registry selection travels separately.
pub type SymbolAddressNamespace = SymbolNamespace<()>;

/// Complete lowercase SHA-256 digest of immutable source bytes.
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize)]
#[serde(transparent)]
pub struct SourceDigest(String);

impl SourceDigest {
    /// Accepts the complete immutable source digest.
    ///
    /// # Errors
    /// Returns `digest_invalid` for an incomplete or noncanonical digest.
    pub fn parse(value: &str) -> Result<Self, RiftError> {
        if !source_digest_is_valid(value) {
            return errors::core::digest_invalid().fail();
        }
        Ok(Self(value.to_owned()))
    }

    /// Returns the complete lowercase digest.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl<'de> Deserialize<'de> for SourceDigest {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = String::deserialize(deserializer)?;
        if !source_digest_is_valid(&value) {
            return Err(serde::de::Error::custom("invalid complete source digest"));
        }
        Ok(Self(value))
    }
}

impl schemars::JsonSchema for SourceDigest {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "SourceDigest".into()
    }

    fn json_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
        schemars::json_schema!({
            "type": "string",
            "minLength": REVISION_HEX_BYTES,
            "maxLength": REVISION_HEX_BYTES,
            "pattern": "^[0-9a-f]{64}$",
            "description": "Complete lowercase SHA-256 digest of immutable source bytes."
        })
    }
}

fn source_digest_is_valid(value: &str) -> bool {
    value.len() == REVISION_HEX_BYTES
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// A namespace-scoped lookup identity for captures and routing.
/// [`SymbolAddress`] names the logical public symbol independently of its owner.
/// This identity retains the owner until a read has selected its sources and context.
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct SymbolFqdn(std::sync::Arc<str>);

impl std::fmt::Display for SymbolFqdn {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl get_size2::GetSize for SymbolFqdn {
    fn get_size(&self) -> usize {
        std::mem::size_of::<Self>().saturating_add(get_size2::GetSize::get_heap_size(self))
    }

    fn get_size_with_tracker<T: get_size2::GetSizeTracker>(&self, tracker: T) -> (usize, T) {
        let (heap, tracker) = get_size2::GetSize::get_heap_size_with_tracker(self, tracker);
        (std::mem::size_of::<Self>().saturating_add(heap), tracker)
    }

    fn get_heap_size_with_tracker<T: get_size2::GetSizeTracker>(&self, tracker: T) -> (usize, T) {
        let (bytes, tracker) = get_size2::GetSize::get_heap_size_with_tracker(&self.0, tracker);
        (
            bytes.saturating_add(2 * std::mem::size_of::<usize>()),
            tracker,
        )
    }
}

impl schemars::JsonSchema for SymbolFqdn {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "SymbolFqdn".into()
    }

    fn json_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
        schemars::json_schema!({
            "type": "string",
            "minLength": 1,
            "maxLength": SYMBOL_FQDN_BYTES_MAX,
            "pattern": SYMBOL_FQDN_PATTERN,
            "not": {"pattern": "[/#]\\.{1,2}(?:[/#]|$)"},
            "description": "Canonical fully qualified name (FQDN) of a symbol. The `/~/` boundary separates the namespace from the language and module. A declaration in the module follows `#`. Registry and release selectors travel beside the FQDN.",
            "examples": [
                "rift://symbol/local/~/rust/app/parser#parse",
                "rift://symbol/local@sdk/~/rust/app#load",
                "rift://symbol/local:docs/~/typescript/@file/src/page.ts#beacon",
                "rift://symbol/local@sdk:docs/~/typescript/@file/src/page.ts#beacon",
                "rift://symbol/npm/@types/node/~/typescript/node:buffer#Buffer",
                "rift://symbol/stdlib/cpython/~/python/builtins#len"
            ]
        })
    }
}

/// A symbol FQDN outside its canonical wire form.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum SymbolFqdnViolation {
    /// The encoded identity exceeds its byte limit.
    Length,
    /// The address has missing or misplaced components.
    Structure,
    /// The namespace has an invalid or noncanonical spelling.
    Namespace,
    /// The language does not use its accepted identity spelling.
    Language,
    /// A logical name is empty, a dot segment, or contains controls.
    QualifiedPath,
    /// Percent-decoded bytes are not UTF-8.
    Encoding,
    /// Rendering the parsed identity changes its spelling.
    Noncanonical,
}

impl From<SymbolFqdnViolation> for RiftError {
    fn from(violation: SymbolFqdnViolation) -> Self {
        let detail = match violation {
            SymbolFqdnViolation::Length => "Length",
            SymbolFqdnViolation::Structure => "Structure",
            SymbolFqdnViolation::Namespace => "Namespace",
            SymbolFqdnViolation::Language => "Language",
            SymbolFqdnViolation::QualifiedPath => "QualifiedPath",
            SymbolFqdnViolation::Encoding => "Encoding",
            SymbolFqdnViolation::Noncanonical => "Noncanonical",
        };
        errors::core::symbol_fqdn_invalid()
            .violation(detail)
            .error()
    }
}

impl SymbolFqdn {
    /// Constructs a canonical address from a defining namespace and a logical path.
    ///
    /// # Errors
    /// Returns a violation for invalid components or an encoded address above the byte limit.
    pub fn new(
        namespace: SymbolNamespace,
        language: &Language,
        path: &SymbolPath,
    ) -> Result<Self, RiftError> {
        namespace.validate()?;
        Self::from_address(&namespace.into_address_namespace(), language, path)
    }

    fn from_address(
        namespace: &SymbolAddressNamespace,
        language: &Language,
        path: &SymbolPath,
    ) -> Result<Self, RiftError> {
        namespace.validate_coordinates()?;
        let language = language.identity_segment();
        Language::from_identity_segment(&language)
            .map_err(|_| RiftError::from(SymbolFqdnViolation::Language))?;
        let prefix = namespace.symbol_prefix();
        let path = path.wire()?;
        let spelling = format!("{prefix}{language}/{path}");
        if spelling.len() > SYMBOL_FQDN_BYTES_MAX {
            return Err(SymbolFqdnViolation::Length.into());
        }
        Ok(Self(std::sync::Arc::from(spelling)))
    }

    /// Parses a canonical symbol address without selecting a registry or performing lookup.
    ///
    /// # Errors
    /// Returns a violation for an invalid namespace, hierarchy, fragment, or encoding.
    pub fn parse(value: &str) -> Result<Self, RiftError> {
        if value.len() > SYMBOL_FQDN_BYTES_MAX {
            return Err(SymbolFqdnViolation::Length.into());
        }
        let (namespace, language, path) = Self::decode(value)?;
        let fqdn = Self::from_address(&namespace, &language, &path)?;
        if fqdn.as_str() != value {
            return Err(SymbolFqdnViolation::Noncanonical.into());
        }
        Ok(fqdn)
    }

    fn decode(value: &str) -> Result<(SymbolAddressNamespace, Language, SymbolPath), RiftError> {
        let remainder = value
            .strip_prefix(SYMBOL_URI_PREFIX)
            .ok_or(SymbolFqdnViolation::Structure)?;
        let (namespace, body) = remainder
            .split_once(NAMESPACE_BOUNDARY)
            .ok_or(SymbolFqdnViolation::Structure)?;
        let (language, path) = body.split_once('/').ok_or(SymbolFqdnViolation::Structure)?;
        let namespace = parse_symbol_namespace(namespace)?;
        let language = Language::from_identity_segment(language)
            .map_err(|_| RiftError::from(SymbolFqdnViolation::Language))?;
        Ok((namespace, language, SymbolPath::parse(path)?))
    }

    /// Decodes the namespace, language and logical path together.
    ///
    /// # Panics
    /// Panics if the spelling violates the constructor invariant.
    #[must_use]
    #[track_caller]
    pub fn parts(&self) -> (SymbolAddressNamespace, Language, SymbolPath) {
        Self::decode(self.as_str()).expect("validated symbol FQDN")
    }

    /// Returns the namespace coordinates the address names.
    ///
    /// # Panics
    /// Panics if the spelling violates the constructor invariant.
    #[must_use]
    #[track_caller]
    pub fn namespace(&self) -> SymbolAddressNamespace {
        self.parts().0
    }

    /// Tests whether a defining namespace has the coordinates named by this address.
    #[must_use]
    pub fn matches_namespace(&self, namespace: &SymbolNamespace) -> bool {
        self.namespace() == namespace.address_namespace()
    }

    /// Returns the semantic language and optional dialect.
    ///
    /// # Panics
    /// Panics if the spelling violates the constructor invariant.
    #[must_use]
    #[track_caller]
    pub fn language(&self) -> Language {
        self.parts().1
    }

    /// Returns the module and declaration hierarchy.
    ///
    /// # Panics
    /// Panics if the spelling violates the constructor invariant.
    #[must_use]
    #[track_caller]
    pub fn path(&self) -> SymbolPath {
        self.parts().2
    }

    /// Returns decoded components in module and declaration order.
    #[must_use]
    pub fn qualified_path(&self) -> Vec<String> {
        self.path().as_components().to_vec()
    }

    /// Replaces the logical path within the same namespace and language.
    ///
    /// # Errors
    /// Returns a violation for an invalid path or encoded address above the byte limit.
    pub fn with_path(&self, path: &SymbolPath) -> Result<Self, RiftError> {
        let (namespace, language, _) = Self::decode(self.as_str())?;
        Self::from_address(&namespace, &language, path)
    }

    /// Returns the canonical spelling of this FQDN.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Takes the canonical spelling of this FQDN.
    #[must_use]
    pub fn into_string(self) -> String {
        self.0.to_string()
    }
}

impl SymbolAddressNamespace {
    /// Binds the address namespace to the defining registry selected by the read.
    ///
    /// # Errors
    /// Returns a namespace violation when a package has no registry or another namespace has one.
    pub fn with_registry(&self, registry: Option<&Registry>) -> Result<SymbolNamespace, RiftError> {
        match (self, registry) {
            (Self::Package { .. }, Some(registry)) => {
                Ok(self.map_registry(|()| registry.as_str().to_owned()))
            }
            (Self::Package { .. }, None) | (_, Some(_)) => {
                Err(SymbolFqdnViolation::Namespace.into())
            }
            (_, None) => Ok(self.map_registry(|()| unreachable!("non-package namespace"))),
        }
    }
}

impl SymbolNamespace {
    /// Returns the registry selected when a manifest names no registry for this manager.
    #[must_use]
    pub fn default_registry(manager: &str) -> Option<&'static str> {
        KnownRegistry::default_for(manager).map(KnownRegistry::as_str)
    }

    /// Builds the defining namespace of one package in a registry.
    ///
    /// # Errors
    /// Returns the violated namespace or length bound.
    pub fn registry_package(manager: &str, registry: &str, name: &str) -> Result<Self, RiftError> {
        let namespace = Self::Package {
            manager: manager.to_owned(),
            registry: registry.to_owned(),
            name: name.to_owned(),
        };
        namespace.validate()?;
        Ok(namespace)
    }

    fn input_bytes(&self) -> usize {
        match self {
            Self::Local => 0,
            Self::NamedLocal { name } | Self::ProfileLocal { name } => name.len(),
            Self::NamedProfileLocal { project, name } => project.len().saturating_add(name.len()),
            Self::Package {
                manager,
                registry,
                name,
            } => [manager, registry, name]
                .iter()
                .fold(0usize, |total, value| total.saturating_add(value.len())),
            Self::Runtime { runtime } => runtime.len(),
        }
    }

    /// Returns the defining package registry.
    #[must_use]
    pub fn registry(&self) -> Option<Registry> {
        let Self::Package { registry, .. } = self else {
            return None;
        };
        Registry::parse(registry).ok()
    }

    /// Validates a defining namespace before it enters a source or symbol FQDN.
    ///
    /// # Errors
    /// Returns the violated namespace or length bound.
    pub fn validate(&self) -> Result<(), RiftError> {
        if self.input_bytes() > SYMBOL_FQDN_BYTES_MAX {
            return Err(SymbolFqdnViolation::Length.into());
        }
        self.validate_coordinates()?;
        if let Self::Package { registry, .. } = self {
            Registry::validate(registry)?;
        }
        Ok(())
    }

    /// Renders the canonical local scope of a path-based operation.
    ///
    /// Physical source paths remain relative to the selected project.
    ///
    /// # Errors
    /// Returns the existing namespace or length refusal for an invalid local scope.
    pub fn local_scope(&self) -> Result<String, RiftError> {
        if !self.is_local() {
            return Err(SymbolFqdnViolation::Namespace.into());
        }
        self.validate()?;
        let scope = self.wire_namespace();
        if scope.len() > SYMBOL_FQDN_BYTES_MAX {
            return Err(SymbolFqdnViolation::Length.into());
        }
        Ok(scope)
    }

    /// Whether `version` names one exact release of this package or runtime namespace.
    #[must_use]
    pub fn accepts_release(&self, version: &str) -> bool {
        self.validate().is_ok() && self.accepts_version(version)
    }
}

impl<R> SymbolNamespace<R> {
    /// Whether this namespace selects a project tree rather than a released package or runtime.
    #[must_use]
    pub const fn is_local(&self) -> bool {
        matches!(
            self,
            Self::Local
                | Self::NamedLocal { .. }
                | Self::ProfileLocal { .. }
                | Self::NamedProfileLocal { .. }
        )
    }

    /// Whether this namespace names a package release.
    #[must_use]
    pub const fn is_package(&self) -> bool {
        matches!(self, Self::Package { .. })
    }

    /// The prefix of every FQDN for this namespace, including the `/~/` boundary.
    /// Registry selection travels separately.
    #[must_use]
    pub fn symbol_prefix(&self) -> String {
        format!(
            "{SYMBOL_URI_PREFIX}{}{NAMESPACE_BOUNDARY}",
            self.wire_namespace()
        )
    }

    /// The canonical namespace IRI, such as `rift://namespace/npm/@types/node`.
    ///
    /// # Errors
    /// Returns a violation for invalid coordinates or an IRI above the encoded byte limit.
    pub fn namespace_iri(&self) -> Result<String, RiftError> {
        self.validate_coordinates()?;
        let iri = format!("{NAMESPACE_URI_PREFIX}{}", self.wire_namespace());
        if iri.len() > SYMBOL_FQDN_BYTES_MAX {
            return Err(SymbolFqdnViolation::Length.into());
        }
        Ok(iri)
    }

    /// Returns namespace coordinates independent of the selected origin.
    #[must_use]
    pub fn address_namespace(&self) -> SymbolAddressNamespace {
        self.map_registry(|_| ())
    }

    /// Moves this namespace into its address coordinates, discarding the selected registry.
    #[must_use]
    pub fn into_address_namespace(self) -> SymbolAddressNamespace {
        match self {
            Self::Local => SymbolNamespace::Local,
            Self::NamedLocal { name } => SymbolNamespace::NamedLocal { name },
            Self::ProfileLocal { name } => SymbolNamespace::ProfileLocal { name },
            Self::NamedProfileLocal { project, name } => {
                SymbolNamespace::NamedProfileLocal { project, name }
            }
            Self::Package { manager, name, .. } => SymbolNamespace::Package {
                manager,
                registry: (),
                name,
            },
            Self::Runtime { runtime } => SymbolNamespace::Runtime { runtime },
        }
    }

    fn map_registry<T>(&self, map: impl FnOnce(&R) -> T) -> SymbolNamespace<T> {
        match self {
            Self::Local => SymbolNamespace::Local,
            Self::NamedLocal { name } => SymbolNamespace::NamedLocal { name: name.clone() },
            Self::ProfileLocal { name } => SymbolNamespace::ProfileLocal { name: name.clone() },
            Self::NamedProfileLocal { project, name } => SymbolNamespace::NamedProfileLocal {
                project: project.clone(),
                name: name.clone(),
            },
            Self::Package {
                manager,
                registry,
                name,
            } => SymbolNamespace::Package {
                manager: manager.clone(),
                registry: map(registry),
                name: name.clone(),
            },
            Self::Runtime { runtime } => SymbolNamespace::Runtime {
                runtime: runtime.clone(),
            },
        }
    }

    fn validate_coordinates(&self) -> Result<(), RiftError> {
        let accepted = match self {
            Self::Local => true,
            Self::NamedLocal { name } | Self::ProfileLocal { name } => {
                valid_registration_name(name) && name.len() <= SYMBOL_FQDN_BYTES_MAX
            }
            Self::NamedProfileLocal { project, name } => {
                valid_registration_name(project)
                    && valid_registration_name(name)
                    && project.len().saturating_add(name.len()) <= SYMBOL_FQDN_BYTES_MAX
            }
            Self::Package { manager, name, .. } => {
                manager.len() <= 128
                    && name.len() <= 4096
                    && valid_manager(manager)
                    && valid_package_name(manager, name)
            }
            Self::Runtime { runtime } => runtime.len() <= 128 && valid_word(runtime),
        };
        if accepted {
            Ok(())
        } else {
            Err(SymbolFqdnViolation::Namespace.into())
        }
    }

    fn wire_namespace(&self) -> String {
        match self {
            Self::Local => LOCAL_SCOPE_PREFIX.to_owned(),
            Self::NamedLocal { name } => {
                format!("{LOCAL_SCOPE_PREFIX}{REGISTRATION_SEPARATOR}{name}")
            }
            Self::ProfileLocal { name } => {
                format!("{LOCAL_SCOPE_PREFIX}{PROFILE_SEPARATOR}{name}")
            }
            Self::NamedProfileLocal { project, name } => format!(
                "{LOCAL_SCOPE_PREFIX}{REGISTRATION_SEPARATOR}{project}{PROFILE_SEPARATOR}{name}"
            ),
            Self::Package { manager, name, .. } => {
                format!("{manager}/{}", encode_package_name(name))
            }
            Self::Runtime { runtime } => format!("stdlib/{runtime}"),
        }
    }

    pub(crate) fn accepts_version(&self, version: &str) -> bool {
        if version.is_empty() || version.len() > 4096 || self.validate_coordinates().is_err() {
            return false;
        }
        match self {
            Self::Package { manager, .. } => valid_version(manager, version),
            Self::Runtime { .. } => canonical_semver(version),
            Self::Local
            | Self::NamedLocal { .. }
            | Self::ProfileLocal { .. }
            | Self::NamedProfileLocal { .. } => false,
        }
    }

    pub(crate) fn release_spelling(&self, version: &str) -> String {
        format!("{}@{}", self.wire_namespace(), encode_component(version))
    }
}

impl Serialize for SymbolFqdn {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for SymbolFqdn {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = String::deserialize(deserializer)?;
        Self::parse(&value).map_err(serde::de::Error::custom)
    }
}

fn parse_symbol_namespace(namespace: &str) -> Result<SymbolAddressNamespace, RiftError> {
    if let Some(namespace) = local_namespace(namespace) {
        return Ok(namespace);
    }
    let (authority, spelling) = namespace
        .split_once('/')
        .ok_or(SymbolFqdnViolation::Namespace)?;
    if authority == "stdlib" {
        return Ok(SymbolNamespace::Runtime {
            runtime: spelling.to_owned(),
        });
    }
    let mut name = String::with_capacity(spelling.len());
    for (index, part) in spelling.split('/').enumerate() {
        if index != 0 {
            name.push('/');
        }
        let part = if part.starts_with("~~") && part.bytes().all(|byte| byte == b'~') {
            &part[1..]
        } else {
            part
        };
        name.push_str(part);
    }
    Ok(SymbolNamespace::Package {
        manager: authority.to_owned(),
        registry: (),
        name,
    })
}

/// Writes the package's canonical name, doubling a tilde-only element for the boundary.
fn encode_package_name(name: &str) -> String {
    let mut encoded = String::with_capacity(name.len());
    for (index, part) in name.split('/').enumerate() {
        if index != 0 {
            encoded.push('/');
        }
        if part.bytes().all(|byte| byte == b'~') {
            encoded.push('~');
        }
        encoded.push_str(part);
    }
    encoded
}

/// Splits `local`, `local:profile`, `local@name`, or `local@name:profile` into its namespace.
///
/// Absent when the value does not start with a local scope; names stay unvalidated.
fn local_namespace<R>(value: &str) -> Option<SymbolNamespace<R>> {
    let selection = value.strip_prefix(LOCAL_SCOPE_PREFIX)?;
    let (registration, profile) = match selection.split_once(PROFILE_SEPARATOR) {
        Some((registration, profile)) => (registration, Some(profile)),
        None => (selection, None),
    };
    let project = match registration {
        "" => None,
        registration => Some(registration.strip_prefix(REGISTRATION_SEPARATOR)?),
    };
    Some(match (project, profile) {
        (None, None) => SymbolNamespace::Local,
        (Some(name), None) => SymbolNamespace::NamedLocal {
            name: name.to_owned(),
        },
        (None, Some(name)) => SymbolNamespace::ProfileLocal {
            name: name.to_owned(),
        },
        (Some(project), Some(name)) => SymbolNamespace::NamedProfileLocal {
            project: project.to_owned(),
            name: name.to_owned(),
        },
    })
}

/// Parses a release namespace and its canonical version without choosing an origin.
pub(crate) fn parse_release_namespace(
    value: &str,
) -> Result<(SymbolAddressNamespace, String), RiftError> {
    let (namespace, version) = value
        .rsplit_once('@')
        .ok_or(SymbolFqdnViolation::Structure)?;
    let namespace = parse_symbol_namespace(namespace)?;
    let version = decode_component(version)?;
    if !namespace.accepts_version(&version) {
        return Err(SymbolFqdnViolation::Namespace.into());
    }
    if namespace.release_spelling(&version) != value {
        return Err(SymbolFqdnViolation::Noncanonical.into());
    }
    Ok((namespace, version))
}

fn decode_component(value: &str) -> Result<String, RiftError> {
    percent_decode_str(value)
        .decode_utf8()
        .map(std::borrow::Cow::into_owned)
        .map_err(|_| RiftError::from(SymbolFqdnViolation::Encoding))
}

fn encode_component(value: &str) -> std::borrow::Cow<'_, str> {
    utf8_percent_encode(value, COMPONENT_ESCAPE_SET).into()
}

fn valid_component(value: &str) -> bool {
    let present = !value.is_empty();
    let ordinary = ![".", ".."].contains(&value);
    let controls_absent = !value.chars().any(char::is_control);
    present && ordinary && controls_absent
}

fn valid_word(value: &str) -> bool {
    let initial_letter = value.as_bytes().first().is_some_and(u8::is_ascii_lowercase);
    let accepted_bytes = value
        .bytes()
        .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || b"_-".contains(&byte));
    initial_letter && accepted_bytes
}

/// Validates the connection's canonical named-project spelling.
#[must_use]
pub fn valid_registration_name(value: &str) -> bool {
    let reserved = ["local", "global", "all"].contains(&value);
    valid_word(value) && !reserved
}

/// Parses the canonical local scope of a path-based operation.
///
/// Physical source paths remain relative to the selected project. A named scope
/// selects its accepted registration; it does not change the source identity.
///
/// # Errors
/// Returns the existing namespace or length refusal for an invalid local scope.
pub fn parse_local_scope(value: &str) -> Result<SymbolNamespace, RiftError> {
    if value.len() > SYMBOL_FQDN_BYTES_MAX {
        return Err(SymbolFqdnViolation::Length.into());
    }
    let namespace = local_namespace(value).ok_or(SymbolFqdnViolation::Namespace)?;
    namespace.validate()?;
    if namespace.local_scope()? != value {
        return Err(SymbolFqdnViolation::Noncanonical.into());
    }
    Ok(namespace)
}

#[cfg(test)]
mod local_scope_tests;

fn valid_manager(value: &str) -> bool {
    let reserved = ["local", "global", "all", "stdlib", "name"].contains(&value);
    valid_word(value) && !reserved
}

/// Whether an endpoint is canonical and within the defining registry byte bound.
#[must_use]
pub fn registry_endpoint_is_valid(value: &str) -> bool {
    Registry::validate(value).is_ok()
}

fn valid_registry(value: &str) -> bool {
    let Ok(url) = url::Url::parse(&format!("https://{value}")) else {
        return false;
    };
    let credentials_absent = url.username().is_empty() && url.password().is_none();
    let selectors_absent = url.query().is_none() && url.fragment().is_none();
    let authority_present = url.host_str().is_some();
    let canonical = url.as_str().strip_prefix("https://").unwrap_or_default();
    let canonical = if url.path() == "/" {
        canonical.strip_suffix('/').unwrap_or(canonical)
    } else {
        canonical
    };
    credentials_absent && selectors_absent && authority_present && canonical == value
}

/// Canonical registry authority and endpoint path from an accepted HTTPS URL.
///
/// The codec refuses credentials and selectors. Each resolver handles its accepted aliases.
///
/// # Errors
/// Returns a namespace violation for an invalid endpoint, or a length violation at the bound.
pub fn canonical_registry_endpoint(value: &str) -> Result<String, RiftError> {
    if value.is_empty() || value.len() > 4096 {
        return Err(SymbolFqdnViolation::Length.into());
    }
    let url =
        url::Url::parse(value).map_err(|_| RiftError::from(SymbolFqdnViolation::Namespace))?;
    if url.scheme() != "https"
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || url.host_str().is_none()
        || value.chars().any(char::is_control)
    {
        return Err(SymbolFqdnViolation::Namespace.into());
    }
    let endpoint = url
        .as_str()
        .strip_prefix("https://")
        .ok_or(SymbolFqdnViolation::Namespace)?;
    let endpoint = if url.path() == "/" {
        endpoint.strip_suffix('/').unwrap_or(endpoint)
    } else {
        endpoint
    };
    if endpoint.len() > 4096 || !valid_registry(endpoint) {
        return Err(SymbolFqdnViolation::Namespace.into());
    }
    Ok(endpoint.to_owned())
}

fn valid_package_name(manager: &str, value: &str) -> bool {
    match manager {
        "cargo" => {
            valid_component(value)
                && value
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
        }
        "npm" => {
            if let Some(scoped) = value.strip_prefix('@') {
                scoped.split_once('/').is_some_and(|(scope, name)| {
                    valid_package_part(scope) && valid_package_part(name) && !scoped.contains('@')
                })
            } else {
                valid_package_part(value) && !value.contains('@')
            }
        }
        "pypi" => {
            valid_component(value)
                && value
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
                && !value.contains("--")
        }
        _ => value.split('/').all(valid_package_part),
    }
}

fn valid_package_part(value: &str) -> bool {
    valid_component(value)
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._!$&'()*+,;=:@~-".contains(&byte))
}

fn valid_version(manager: &str, value: &str) -> bool {
    match manager {
        "cargo" | "npm" => canonical_semver(value),
        "pypi" => value
            .parse::<pep440_rs::Version>()
            .is_ok_and(|version| version.to_string() == value),
        _ => {
            value.as_bytes().first().is_some_and(u8::is_ascii_digit)
                && value
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b".-+!".contains(&byte))
        }
    }
}

fn canonical_semver(value: &str) -> bool {
    semver::Version::parse(value).is_ok_and(|version| version.to_string() == value)
}

/// Canonical address of a released source file under its defining package or runtime.
///
/// # Errors
/// Returns a violation for an unresolved namespace, invalid relative path or encoded length.
pub fn released_source_identity<R>(
    namespace: &SymbolNamespace<R>,
    path: &str,
) -> Result<String, RiftError> {
    if !source_unit_path_is_valid(path) || namespace.validate_coordinates().is_err() {
        return Err(source_unit_address_error());
    }
    match namespace {
        SymbolNamespace::Package { manager, .. } if released_source_resolver_is_valid(manager) => {}
        SymbolNamespace::Runtime { .. } => {}
        _ => return Err(source_unit_address_error()),
    }
    let value = format!(
        "rift://source/{}{NAMESPACE_BOUNDARY}{}",
        namespace.wire_namespace(),
        encode_source_unit_key(path)
    );
    if value.len() > SYMBOL_FQDN_BYTES_MAX {
        return Err(source_unit_too_long());
    }
    Ok(value)
}

/// The namespace and root-relative path of a canonical released source address.
///
/// # Errors
/// Returns a violation for malformed namespace, source path, encoding or spelling.
pub fn parse_released_source_identity(
    value: &str,
) -> Result<(SymbolAddressNamespace, String), RiftError> {
    if value.len() > SYMBOL_FQDN_BYTES_MAX {
        return Err(source_unit_too_long());
    }
    let (namespace, path) = value
        .strip_prefix("rift://source/")
        .and_then(|address| address.split_once(NAMESPACE_BOUNDARY))
        .ok_or_else(source_unit_address_error)?;
    let namespace = parse_symbol_namespace(namespace).map_err(|_| source_unit_address_error())?;
    let path = decode_source_unit_key(path)?;
    if released_source_identity(&namespace, &path)? != value {
        return Err(source_unit_spelling_error());
    }
    Ok((namespace, path))
}

/// Whether a source resolver uses its canonical lowercase spelling.
#[must_use]
pub fn source_resolver_is_valid(value: &str) -> bool {
    let mut bytes = value.bytes();
    value.len() <= 128
        && bytes.next().is_some_and(|byte| byte.is_ascii_lowercase())
        && bytes.all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || b"_.-".contains(&byte)
        })
}

/// Whether a UTF-8 byte remains literal in a generic source-unit key.
#[must_use]
pub fn source_unit_key_byte_is_safe(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || b"/!$&'()*+,;=:@-._~".contains(&byte)
}

/// Encodes the existing generic source-unit key alphabet canonically.
#[must_use]
pub fn encode_source_unit_key(value: &str) -> String {
    utf8_percent_encode(value, SOURCE_UNIT_ESCAPE_SET).to_string()
}

/// Decodes the existing generic source-unit key alphabet.
///
/// # Errors
/// Returns a violation for oversized input, malformed escapes or invalid UTF-8.
pub fn decode_source_unit_key(value: &str) -> Result<String, RiftError> {
    if value.len() > SYMBOL_FQDN_BYTES_MAX {
        return Err(source_unit_too_long());
    }
    let bytes = value.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let high = bytes
                .get(index + 1)
                .and_then(|byte| source_hex_value(*byte))
                .ok_or_else(source_unit_encoding_error)?;
            let low = bytes
                .get(index + 2)
                .and_then(|byte| source_hex_value(*byte))
                .ok_or_else(source_unit_encoding_error)?;
            decoded.push((high << 4) | low);
            index += 3;
        } else {
            if !source_unit_key_byte_is_safe(bytes[index]) {
                return Err(source_unit_encoding_error());
            }
            decoded.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(decoded).map_err(|_| source_unit_encoding_error())
}

fn source_hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        _ => None,
    }
}

/// Whether a source path stays below its selected root.
#[must_use]
pub fn source_unit_path_is_valid(value: &str) -> bool {
    let bytes = value.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 4096
        && !value.starts_with('/')
        && !matches!(bytes, [drive, b':', ..] if drive.is_ascii_alphabetic())
        && !value.contains('\\')
        && !value.chars().any(char::is_control)
        && !value
            .split('/')
            .any(|segment| matches!(segment, "" | "." | ".."))
}

/// Parses one canonical physical source address without reading its content.
///
/// Released source units use the symbol namespace codec. Project and custom resolver
/// keys retain their existing source-unit alphabet and root-relative paths.
///
/// # Errors
/// Returns a violation for invalid ownership, paths, UTF-8 or canonical spelling.
pub fn parse_source_unit_identity(
    value: &str,
) -> Result<(Option<SymbolAddressNamespace>, String), RiftError> {
    let (_, namespace, path) = parse_source_unit_components(value)?;
    Ok((namespace, path))
}

/// Whether a canonical physical source identity uses the project resolver.
///
/// # Errors
/// Returns the same refusal as [`parse_source_unit_identity`] for an invalid identity.
pub fn source_unit_is_project(value: &str) -> Result<bool, RiftError> {
    let (resolver, _, _) = parse_source_unit_components(value)?;
    Ok(resolver == "project")
}

fn parse_source_unit_components(
    value: &str,
) -> Result<(&str, Option<SymbolAddressNamespace>, String), RiftError> {
    if value.len() > SYMBOL_FQDN_BYTES_MAX {
        return Err(source_unit_too_long());
    }
    let address = value
        .strip_prefix("rift://source/")
        .ok_or_else(source_unit_address_error)?;
    let (resolver, encoded) = address
        .split_once('/')
        .ok_or_else(source_unit_address_error)?;
    if released_source_resolver_is_valid(resolver) {
        let (namespace, path) = parse_released_source_identity(value)?;
        if !source_unit_path_is_valid(&path) {
            return Err(source_unit_address_error());
        }
        return Ok((resolver, Some(namespace), path));
    }
    if !source_resolver_is_valid(resolver) {
        return Err(source_unit_address_error());
    }
    let path = decode_source_unit_key(encoded)?;
    if !source_unit_path_is_valid(&path) {
        return Err(source_unit_address_error());
    }
    let canonical = encode_source_unit_key(&path);
    if canonical != encoded {
        return Err(source_unit_spelling_error());
    }
    Ok((resolver, None, path))
}

fn source_unit_address_error() -> RiftError {
    errors::core::source_unit_id_invalid_address()
        .identity("source_unit")
        .error()
}

fn source_unit_encoding_error() -> RiftError {
    errors::core::source_unit_id_invalid_encoding()
        .identity("source_unit")
        .error()
}

fn source_unit_spelling_error() -> RiftError {
    errors::core::source_unit_id_non_canonical()
        .identity("source_unit")
        .error()
}

fn source_unit_too_long() -> RiftError {
    errors::core::source_unit_id_too_long()
        .identity("source_unit")
        .error()
}

/// Resolvers with an established released source namespace grammar.
#[must_use]
pub fn released_source_resolver_is_valid(value: &str) -> bool {
    matches!(value, "cargo" | "npm" | "pypi" | "stdlib")
}

#[cfg(test)]
mod tests;
