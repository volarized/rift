//! Canonical source contexts and logical symbol paths.

use rift_error::{RiftError, errors};

use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, percent_decode_str, utf8_percent_encode};
use serde::{Deserialize, Deserializer, Serialize};

mod origin;
mod path;
mod registry;
mod source_address;
mod source_violation;
mod symbol_address;

pub use symbol_address::{SYMBOL_ADDRESS_PATTERN, SymbolAddress};

pub use source_address::{
    SOURCE_ADDRESS_PREFIX, SourceAddress, SourceAddressBuilder, SourceNamespace, SourceTarget,
};

pub(crate) use source_violation::SourceAddressViolation;

pub use origin::ReleaseOrigin;
pub use path::SymbolPath;
pub use registry::{KnownRegistry, Registry, RegistryFilter, SEARCH_REGISTRIES_MAX};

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

/// Percent-escapes of one complete multibyte UTF-8 character, in uppercase hex. Overlong
/// forms, surrogates and code points above U+10FFFF stay outside the pattern.
macro_rules! utf8_multibyte_escape_pattern {
    () => {
        concat!(
            r"%(?:C[2-9A-F]|D[0-9A-F])%[89AB][0-9A-F]",
            r"|%E0%[AB][0-9A-F]%[89AB][0-9A-F]",
            r"|%E[1-9A-CEF](?:%[89AB][0-9A-F]){2}",
            r"|%ED%[89][0-9A-F]%[89AB][0-9A-F]",
            r"|%F0%[9AB][0-9A-F](?:%[89AB][0-9A-F]){2}",
            r"|%F[1-3](?:%[89AB][0-9A-F]){3}",
            r"|%F4%8[0-9A-F](?:%[89AB][0-9A-F]){2}"
        )
    };
}
pub(crate) use utf8_multibyte_escape_pattern;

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

/// Defining namespace of a logical symbol.
#[derive(
    Clone,
    Debug,
    Default,
    Deserialize,
    Eq,
    PartialEq,
    Ord,
    PartialOrd,
    Hash,
    schemars::JsonSchema,
    Serialize,
)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum SymbolNamespace<RegistryField = String> {
    /// The project served by the current workspace.
    #[default]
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

/// Decodes an MCP context with the shipped registry enum before retaining its selected namespace.
///
/// A context string selects the namespace its profile names, or the served project: the
/// worktree it names is the workspace the request reaches, which the proxy routes per call.
pub(crate) fn deserialize_mcp_context<'de, D>(deserializer: D) -> Result<SymbolNamespace, D::Error>
where
    D: Deserializer<'de>,
{
    let value = serde_json::Value::deserialize(deserializer)?;
    mcp_context_namespace(value).map_err(serde::de::Error::custom)
}

/// The namespace the MCP `context` argument `value` selects: a namespace object, or a
/// context string whose project and profile name a registered project or a profile.
///
/// # Errors
/// Returns the refusal of [`crate::context::ReadContext::parse`] for a malformed string,
/// `context_invalid` naming `revision`, `staged` or `package` for a string that names one,
/// which this read does not take, and the namespace grammar violation of an object.
pub fn mcp_context_namespace(value: serde_json::Value) -> Result<SymbolNamespace, RiftError> {
    let serde_json::Value::String(text) = value else {
        return SymbolNamespace::<KnownRegistry>::deserialize(value)
            .map(|namespace| namespace.map_registry(|registry| registry.as_str().to_owned()))
            .map_err(|source| {
                errors::server::context_invalid()
                    .key("context")
                    .violation(source.to_string())
                    .error()
            });
    };
    let context = crate::context::ReadContext::parse(&text)?;
    let unread = [
        ("revision", context.revision().is_some()),
        ("staged", context.staged()),
        ("package", context.package().is_some()),
    ];
    if let Some((key, _)) = unread.into_iter().find(|(_, named)| *named) {
        return Err(errors::server::context_invalid()
            .key(key)
            .violation("this read takes the worktree, the project and the profile of its context")
            .error());
    }
    Ok(context_owner(&context))
}

/// The project or profile whose files `context` reads: the registered project its `project`
/// names, the profile its `profile` names in that project, or the served project.
#[must_use]
pub fn context_owner(context: &crate::context::ReadContext) -> SymbolNamespace {
    match (context.project(), context.profile()) {
        (None, None) => SymbolNamespace::Local,
        (None, Some(name)) => SymbolNamespace::ProfileLocal {
            name: name.to_owned(),
        },
        (Some(project), None) => SymbolNamespace::NamedLocal {
            name: project.to_owned(),
        },
        (Some(project), Some(name)) => SymbolNamespace::NamedProfileLocal {
            project: project.to_owned(),
            name: name.to_owned(),
        },
    }
}

/// The namespace and the release a context selects for a `symbols` or `edges` read: the
/// dependency release its `package` names, the registered project or the profile it names,
/// or the served project.
/// The commit of its `revision`, and its `staged` files, are read inside its worktree by the
/// server that resolves them.
///
/// # Errors
/// Returns `context_invalid` naming `package` for a package manager without a known registry,
/// or for a package beside a `revision` or `staged`, which name other files of the project.
pub fn candidate_context(
    context: Option<&crate::context::ReadContext>,
) -> Result<(SymbolNamespace, Option<crate::revision::Revision>), RiftError> {
    let Some(context) = context else {
        return Ok((SymbolNamespace::Local, None));
    };
    let refused = |key: &str, violation: &str| {
        errors::server::context_invalid()
            .key(key)
            .violation(violation.to_owned())
            .error()
    };
    if let Some(package) = context.package() {
        if context.revision().is_some() || context.staged() {
            return Err(refused(
                "package",
                "a package names its own release; not with revision or staged",
            ));
        }
        let registry = KnownRegistry::default_for(package.manager())
            .ok_or_else(|| refused("package", "this package manager has no known registry"))?;
        let owner = SymbolNamespace::Package {
            manager: package.manager().to_owned(),
            registry: registry.as_str().to_owned(),
            name: package.name().to_owned(),
        };
        let release = crate::revision::Revision::release(&owner, package.version())
            .map_err(|source| refused("package", source.message()))?;
        return Ok((owner, Some(release)));
    }
    Ok((context_owner(context), None))
}

/// Namespace selected by a symbol address. Package registry selection travels separately.
pub type SymbolAddressNamespace = SymbolNamespace<()>;

/// A symbol FQDN outside its canonical wire form.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum SymbolAddressViolation {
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

impl From<SymbolAddressViolation> for RiftError {
    fn from(violation: SymbolAddressViolation) -> Self {
        let detail = match violation {
            SymbolAddressViolation::Length => "Length",
            SymbolAddressViolation::Structure => "Structure",
            SymbolAddressViolation::Namespace => "Namespace",
            SymbolAddressViolation::Language => "Language",
            SymbolAddressViolation::QualifiedPath => "QualifiedPath",
            SymbolAddressViolation::Encoding => "Encoding",
            SymbolAddressViolation::Noncanonical => "Noncanonical",
        };
        errors::core::symbol_fqdn_invalid()
            .violation(detail)
            .error()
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
                Err(SymbolAddressViolation::Namespace.into())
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
    /// Returns the violated namespace grammar.
    pub fn registry_package(manager: &str, registry: &str, name: &str) -> Result<Self, RiftError> {
        let namespace = Self::Package {
            manager: manager.to_owned(),
            registry: registry.to_owned(),
            name: name.to_owned(),
        };
        namespace.validate()?;
        Ok(namespace)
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
    /// Returns the violated namespace grammar.
    pub fn validate(&self) -> Result<(), RiftError> {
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
    /// Returns the existing namespace refusal for an invalid local scope.
    pub fn local_scope(&self) -> Result<String, RiftError> {
        if !self.is_local() {
            return Err(SymbolAddressViolation::Namespace.into());
        }
        self.validate()?;
        let scope = self.wire_namespace();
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

    /// The canonical namespace IRI, such as `rift://namespace/npm/@types/node`.
    ///
    /// # Errors
    /// Returns a violation for invalid coordinates.
    pub fn namespace_iri(&self) -> Result<String, RiftError> {
        self.validate_coordinates()?;
        let iri = format!("{NAMESPACE_URI_PREFIX}{}", self.wire_namespace());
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
                valid_registration_name(name)
            }
            Self::NamedProfileLocal { project, name } => {
                valid_registration_name(project) && valid_registration_name(name)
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
            Err(SymbolAddressViolation::Namespace.into())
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

fn parse_symbol_namespace(namespace: &str) -> Result<SymbolAddressNamespace, RiftError> {
    if let Some(namespace) = local_namespace(namespace) {
        return Ok(namespace);
    }
    let (authority, spelling) = namespace
        .split_once('/')
        .ok_or(SymbolAddressViolation::Namespace)?;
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
        .ok_or(SymbolAddressViolation::Structure)?;
    let namespace = parse_symbol_namespace(namespace)?;
    let version = decode_component(version)?;
    if !namespace.accepts_version(&version) {
        return Err(SymbolAddressViolation::Namespace.into());
    }
    if namespace.release_spelling(&version) != value {
        return Err(SymbolAddressViolation::Noncanonical.into());
    }
    Ok((namespace, version))
}

fn decode_component(value: &str) -> Result<String, RiftError> {
    percent_decode_str(value)
        .decode_utf8()
        .map(std::borrow::Cow::into_owned)
        .map_err(|_| RiftError::from(SymbolAddressViolation::Encoding))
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
/// Returns the existing namespace refusal for an invalid local scope.
pub fn parse_local_scope(value: &str) -> Result<SymbolNamespace, RiftError> {
    let namespace = local_namespace(value).ok_or(SymbolAddressViolation::Namespace)?;
    namespace.validate()?;
    if namespace.local_scope()? != value {
        return Err(SymbolAddressViolation::Noncanonical.into());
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
        return Err(SymbolAddressViolation::Length.into());
    }
    let url =
        url::Url::parse(value).map_err(|_| RiftError::from(SymbolAddressViolation::Namespace))?;
    if url.scheme() != "https"
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || url.host_str().is_none()
        || value.chars().any(char::is_control)
    {
        return Err(SymbolAddressViolation::Namespace.into());
    }
    let endpoint = url
        .as_str()
        .strip_prefix("https://")
        .ok_or(SymbolAddressViolation::Namespace)?;
    let endpoint = if url.path() == "/" {
        endpoint.strip_suffix('/').unwrap_or(endpoint)
    } else {
        endpoint
    };
    if endpoint.len() > 4096 || !valid_registry(endpoint) {
        return Err(SymbolAddressViolation::Namespace.into());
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

/// Whether a UTF-8 byte may stay literal in a source address value.
#[must_use]
pub fn source_unit_key_byte_is_safe(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || b"/!$&'()*+,;=:@-._~".contains(&byte)
}

/// Decodes one percent-encoded source address value.
///
/// # Errors
/// Returns a violation for malformed escapes or invalid UTF-8.
pub fn decode_source_unit_key(value: &str) -> Result<String, RiftError> {
    decode_source_value(value).map_err(RiftError::from)
}

/// As [`decode_source_unit_key`], with the rule the value breaks.
fn decode_source_value(value: &str) -> Result<String, SourceAddressViolation> {
    let bytes = value.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let high = bytes
                .get(index + 1)
                .and_then(|byte| source_hex_value(*byte))
                .ok_or(SourceAddressViolation::Encoding)?;
            let low = bytes
                .get(index + 2)
                .and_then(|byte| source_hex_value(*byte))
                .ok_or(SourceAddressViolation::Encoding)?;
            decoded.push((high << 4) | low);
            index += 3;
        } else {
            if !source_unit_key_byte_is_safe(bytes[index]) {
                return Err(SourceAddressViolation::Encoding);
            }
            decoded.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(decoded).map_err(|_| SourceAddressViolation::Utf8)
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
        && !value.starts_with('/')
        && !matches!(bytes, [drive, b':', ..] if drive.is_ascii_alphabetic())
        && !value.contains('\\')
        && !value.chars().any(char::is_control)
        && !value
            .split('/')
            .any(|segment| matches!(segment, "" | "." | ".."))
}

/// RFC 3986 path characters of a file identity path, keeping its hierarchy and `~`.
const IDENTITY_PATH_ESCAPE_SET: &AsciiSet = &COMPONENT_ESCAPE_SET.remove(b'/').remove(b'~');

/// The path a file's declarations embed in their symbol addresses after the language: the
/// released owner's namespace and `/`, or else the resolver and `/`, then the encoded
/// root-relative path.
#[must_use]
pub fn file_identity_path<R>(
    owner: Option<&SymbolNamespace<R>>,
    resolver: &str,
    path: &str,
) -> String {
    let path = utf8_percent_encode(path, IDENTITY_PATH_ESCAPE_SET);
    match owner {
        Some(owner) => format!("{}/{path}", owner.wire_namespace()),
        None => format!("{resolver}/{path}"),
    }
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

#[cfg(test)]
mod tests;
