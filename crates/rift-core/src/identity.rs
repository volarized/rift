use std::fmt;
use std::fmt::Write as _;
use std::num::NonZeroU64;
use std::str::FromStr;
use std::sync::{Arc, LazyLock};

use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use rift_error::{RiftError, errors};

use crate::constants::{
    DECLARATION_ADDRESS_PREFIX, SOURCE_RESOLVER_ID_BYTES_MAX, SOURCE_UNIT_ID_BYTES_MAX,
    SYMBOL_URI_PREFIX,
};
use crate::{PackageIdentity, ProjectPath, SourcePath};

/// ASCII bytes percent-encoded inside the path of a `rift://` identity.
///
/// The kept characters are the RFC 3986 path set; every other byte, including each byte of a
/// multi-byte UTF-8 sequence, is `%XX`-escaped. Slashes remain path separators.
const RIFT_PATH_ESCAPE_SET: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'.')
    .remove(b'_')
    .remove(b'~')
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
    .remove(b'@')
    .remove(b'/')
    .remove(b'-');

/// ASCII bytes percent-encoded inside a symbol's final qualified-name segment.
/// Slashes in declaration names must not become project path separators.
const RIFT_SYMBOL_ESCAPE_SET: &AsciiSet = &RIFT_PATH_ESCAPE_SET.add(b'/');

/// Percent-encodes the path of a `rift://` identity, keeping the RFC 3986 path set
/// literal and escaping everything else.
///
/// The read service and the lexical index share this one function so a project path
/// is escaped identically wherever a wire identity is minted from it.
#[must_use]
pub fn encode_path(value: &str) -> String {
    utf8_percent_encode(value, RIFT_PATH_ESCAPE_SET).to_string()
}

/// Marks the ordinal of a declaration after the first spelling of a name in a file.
const DECLARATION_ORDINAL_MARKER: char = '#';

/// Forms the provider key of a physical declaration from its language, source path, name,
/// and zero-based ordinal. The ordinal is omitted for the first declaration of the name.
#[must_use]
pub fn declaration_address(
    language_segment: &str,
    path: &str,
    qualified_name: &str,
    ordinal: usize,
) -> String {
    let mut address = format!(
        "{DECLARATION_ADDRESS_PREFIX}{language_segment}/{}/{}",
        encode_path(path),
        utf8_percent_encode(qualified_name, RIFT_SYMBOL_ESCAPE_SET)
    );
    if ordinal != 0 {
        write!(&mut address, "{DECLARATION_ORDINAL_MARKER}{ordinal}")
            .expect("String accepts formatted bytes");
    }
    address
}

/// Invalid stable identity.
macro_rules! define_id {
    ($name:ident, $docs:literal) => {
        #[doc = $docs]
        #[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub struct $name(Arc<str>);

        impl get_size2::GetSize for $name {
            fn get_size(&self) -> usize {
                std::mem::size_of::<Self>().saturating_add(get_size2::GetSize::get_heap_size(self))
            }

            fn get_size_with_tracker<T: get_size2::GetSizeTracker>(
                &self,
                tracker: T,
            ) -> (usize, T) {
                let (heap, tracker) = get_size2::GetSize::get_heap_size_with_tracker(self, tracker);
                (std::mem::size_of::<Self>().saturating_add(heap), tracker)
            }

            fn get_heap_size_with_tracker<T: get_size2::GetSizeTracker>(
                &self,
                tracker: T,
            ) -> (usize, T) {
                let (bytes, tracker) =
                    get_size2::GetSize::get_heap_size_with_tracker(&self.0, tracker);
                // ArcInner holds strong and weak counts in addition to its string.
                (
                    bytes.saturating_add(2 * std::mem::size_of::<usize>()),
                    tracker,
                )
            }
        }

        impl $name {
            /// Validates and constructs identity.
            ///
            /// # Errors
            ///
            /// Returns [`RiftError`] when value is empty or contains a control character.
            pub fn new(value: impl Into<String>) -> Result<Self, RiftError> {
                let value = value.into();
                if value.is_empty() || value.chars().any(char::is_control) {
                    return errors::core::identity_invalid().fail();
                }
                Ok(Self(Arc::from(value)))
            }

            /// Returns canonical identity text.
            #[must_use]
            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str(self.as_str())
            }
        }
    };
}

define_id!(WorkspaceId, "Canonical workspace identity.");
define_id!(ProviderId, "Provider component identity.");
define_id!(ProviderSymbolId, "Provider-local symbol identity.");

impl ProviderSymbolId {
    /// Uses a declaration key or FQDN as a bounded provider-local identity.
    ///
    /// Addresses within the provider bound keep their spelling. A longer address uses
    /// its complete SHA-256 digest. This key identifies the provider Contribution,
    /// independently of its logical symbol FQDN and physical source binding.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] when the address is not a symbol address or contains control text.
    pub fn for_symbol(address: &str) -> Result<Self, RiftError> {
        let has_prefix = address.starts_with(DECLARATION_ADDRESS_PREFIX)
            || address.starts_with(SYMBOL_URI_PREFIX);
        if !has_prefix || address.chars().any(char::is_control) {
            return errors::core::identity_invalid().fail();
        }
        if address.len() <= crate::PROVIDER_SYMBOL_ID_BYTES_MAX {
            return Self::new(address);
        }
        let digest = crate::FileDigest::of(address.as_bytes());
        let mut bounded = String::with_capacity(71);
        bounded.push_str("sha256:");
        for byte in digest.as_bytes() {
            write!(&mut bounded, "{byte:02x}").expect("String accepts formatted bytes");
        }
        Self::new(bounded)
    }
}
define_id!(CompositionId, "Provider composition identity.");

/// Stable identity of one source resolver.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SourceResolverId(Arc<str>);

impl get_size2::GetSize for SourceResolverId {
    fn get_size(&self) -> usize {
        std::mem::size_of::<Self>().saturating_add(get_size2::GetSize::get_heap_size(self))
    }

    fn get_size_with_tracker<T: get_size2::GetSizeTracker>(&self, tracker: T) -> (usize, T) {
        let (heap, tracker) = get_size2::GetSize::get_heap_size_with_tracker(self, tracker);
        (std::mem::size_of::<Self>().saturating_add(heap), tracker)
    }

    fn get_heap_size_with_tracker<T: get_size2::GetSizeTracker>(&self, tracker: T) -> (usize, T) {
        rift_protocol::retained_arc_material(&self.0, tracker, |_, tracker| (0, tracker))
    }
}

impl SourceResolverId {
    /// Validates canonical lowercase resolver identity.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] for empty, oversized, or invalid input.
    pub fn new(value: impl Into<String>) -> Result<Self, RiftError> {
        let value = value.into();
        if value.is_empty() {
            return errors::core::resolver_id_empty()
                .identity("source_resolver")
                .fail();
        }
        if value.len() > SOURCE_RESOLVER_ID_BYTES_MAX {
            return errors::core::resolver_id_too_long()
                .identity("source_resolver")
                .fail();
        }
        let mut bytes = value.bytes();
        if !bytes.next().is_some_and(|byte| byte.is_ascii_lowercase())
            || !bytes.all(|byte| {
                byte.is_ascii_lowercase()
                    || byte.is_ascii_digit()
                    || crate::constants::SOURCE_RESOLVER_PUNCTUATION.contains(&byte)
            })
        {
            return errors::core::resolver_id_invalid_character()
                .identity("source_resolver")
                .fail();
        }
        Ok(Self(Arc::from(value)))
    }

    /// Returns canonical resolver text.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for SourceResolverId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Internal identity of one physical source file: a project file, a file of the package or
/// runtime that defines it across its releases, or a pinned typeshed standard-library stub.
/// Its text form is the canonical [`rift_protocol::identity::SourceAddress`] with no state
/// selector.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SourceUnitId {
    resolver: SourceResolverId,
    key: SourcePath,
    // Local units make up most declaration and occurrence bindings. Keep the optional
    // released owner out of the common value and share it when a released unit is cloned.
    owner: Option<Arc<rift_protocol::identity::SymbolAddressNamespace>>,
}

static PROJECT: LazyLock<SourceResolverId> =
    LazyLock::new(|| SourceResolverId(Arc::from("project")));
static EXTERNAL: LazyLock<SourceResolverId> =
    LazyLock::new(|| SourceResolverId(Arc::from("external")));
static TYPESHED_RUNTIME: LazyLock<rift_protocol::identity::SymbolAddressNamespace> =
    LazyLock::new(|| rift_protocol::identity::SymbolNamespace::Runtime {
        runtime: "cpython".to_owned(),
    });

impl SourceUnitId {
    /// Constructs a project file, or with the `external` resolver a pinned typeshed
    /// standard-library stub.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] for another resolver, an invalid key or an oversized address.
    pub fn new(resolver: SourceResolverId, key: SourcePath) -> Result<Self, RiftError> {
        let accepted = match resolver.as_str() {
            "project" => rift_protocol::identity::source_unit_path_is_valid(key.as_str()),
            "external" => rift_protocol::source_bytes::is_typeshed_stub_path(key.as_str()),
            _ => {
                return errors::core::source_unit_id_invalid_address()
                    .identity("source_unit")
                    .fail();
            }
        };
        if !accepted {
            return errors::core::source_unit_id_invalid_key()
                .identity("source_unit")
                .cause(
                    errors::core::path_empty_segment()
                        .path_kind("source")
                        .error(),
                )
                .fail();
        }
        let identity = Self {
            resolver,
            key,
            owner: None,
        };
        if identity.encoded_len() > SOURCE_UNIT_ID_BYTES_MAX {
            return errors::core::source_unit_id_too_long()
                .identity("source_unit")
                .fail();
        }
        Ok(identity)
    }

    /// The unit of a file at a validated project path.
    ///
    /// # Errors
    ///
    /// Returns an identity error for the root path or an oversized source key.
    pub fn for_project(path: &ProjectPath) -> Result<Self, RiftError> {
        let key = SourcePath::from_project(path).map_err(|cause| {
            errors::core::source_unit_id_invalid_key()
                .identity("source_unit")
                .cause(cause)
                .error()
        })?;
        Self::new(PROJECT.clone(), key)
    }

    /// The unit of one file inside its defining registry package.
    ///
    /// The address carries the package namespace and its root-relative source path.
    /// The package records its selected origin and version separately.
    ///
    /// # Errors
    /// Returns an identity error for an invalid owner, path or encoded length.
    pub fn for_package(package: &PackageIdentity, path: &ProjectPath) -> Result<Self, RiftError> {
        let owner = package
            .namespace()
            .map_err(|_| errors::core::identity_invalid().error())?;
        Self::for_owner(owner, path.as_str())
    }

    /// The unit of one file installed with an exact runtime or compiler release.
    ///
    /// # Errors
    /// Returns an identity error for an invalid owner, path or encoded length.
    pub fn for_runtime(
        runtime: &rift_protocol::read::RuntimeIdentity,
        path: &ProjectPath,
    ) -> Result<Self, RiftError> {
        let owner = runtime
            .namespace()
            .map_err(|_| errors::core::identity_invalid().error())?;
        Self::for_owner(owner, path.as_str())
    }

    /// The released source unit its accepted origin and root-relative path establish.
    ///
    /// # Errors
    /// Returns an identity error when the origin does not establish a released owner.
    pub fn for_origin(
        origin: &rift_protocol::read::SourceLocation,
        path: &ProjectPath,
    ) -> Result<Self, RiftError> {
        match origin {
            rift_protocol::read::SourceLocation::Dependency { package } => {
                Self::for_package(package, path)
            }
            rift_protocol::read::SourceLocation::Stdlib {
                runtime: Some(runtime),
            } => Self::for_runtime(runtime, path),
            _ => errors::core::identity_invalid().fail(),
        }
    }

    /// Defining released owner, absent for a project file or typeshed stub.
    #[must_use]
    pub fn source_owner(&self) -> Option<&rift_protocol::identity::SymbolAddressNamespace> {
        self.owner.as_deref()
    }

    /// The source unit established by an exact released owner and relative path.
    ///
    /// # Errors
    ///
    /// Returns an identity error for a local owner or an invalid released owner or path.
    pub fn for_owner(
        owner: rift_protocol::identity::SymbolNamespace,
        path: &str,
    ) -> Result<Self, RiftError> {
        owner
            .validate()
            .map_err(|_| errors::core::identity_invalid().error())?;
        Self::for_address_owner(owner.into_address_namespace(), path)
    }

    fn for_address_owner(
        owner: rift_protocol::identity::SymbolAddressNamespace,
        path: &str,
    ) -> Result<Self, RiftError> {
        rift_protocol::identity::SourceAddress::released_file(&owner, path)
            .map_err(|_| errors::core::identity_invalid().error())?;
        let resolver = match &owner {
            rift_protocol::identity::SymbolNamespace::Package { manager, .. } => {
                SourceResolverId::new(manager.clone())?
            }
            rift_protocol::identity::SymbolNamespace::Runtime { .. } => {
                SourceResolverId::new("stdlib")?
            }
            _ => return errors::core::identity_invalid().fail(),
        };
        let key = SourcePath::new(path)?;
        Ok(Self {
            resolver,
            key,
            owner: Some(Arc::new(owner)),
        })
    }

    /// Parses the canonical source address of a project file, released file or typeshed stub.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] for another address, a state selector or invalid encoding.
    pub fn parse(value: &str) -> Result<Self, RiftError> {
        if value.len() > SOURCE_UNIT_ID_BYTES_MAX {
            return errors::core::source_unit_id_too_long()
                .identity("source_unit")
                .fail();
        }
        let address = rift_protocol::identity::SourceAddress::parse(value)?;
        Self::from_address(&address)
    }

    /// The unit a canonical source address with no state selector names.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] for a state selector, fileless key, range or invalid path.
    pub fn from_address(
        address: &rift_protocol::identity::SourceAddress,
    ) -> Result<Self, RiftError> {
        let invalid = || {
            errors::core::source_unit_id_invalid_address()
                .identity("source_unit")
                .error()
        };
        if address.range().is_some() {
            return Err(invalid());
        }
        if let Some(path) = address.local_path() {
            return Self::new(PROJECT.clone(), SourcePath::new(path)?);
        }
        let (owner, path) = address.released_path().ok_or_else(invalid)?;
        if owner == *TYPESHED_RUNTIME && rift_protocol::source_bytes::is_typeshed_stub_path(path) {
            return Self::new(EXTERNAL.clone(), SourcePath::new(path)?);
        }
        Self::for_address_owner(owner, path)
    }

    /// The canonical source address of this file, with no state selector.
    ///
    /// # Panics
    /// Panics if the unit violates the owner, path or encoded-length invariants checked by
    /// its constructors.
    #[must_use]
    pub fn address(&self) -> rift_protocol::identity::SourceAddress {
        match (&self.owner, self.resolver.as_str()) {
            (Some(owner), _) => {
                rift_protocol::identity::SourceAddress::released_file(owner, self.key.as_str())
            }
            (None, "external") => rift_protocol::identity::SourceAddress::released_file(
                &TYPESHED_RUNTIME,
                self.key.as_str(),
            ),
            _ => rift_protocol::identity::SourceAddress::local_file(self.key.as_str()),
        }
        .unwrap_or_else(|error| {
            panic!("a validated source unit must form a source address: {error}")
        })
    }

    /// The path this file's declarations embed in their symbol addresses after the language.
    #[must_use]
    pub fn identity_path(&self) -> String {
        rift_protocol::identity::file_identity_path(
            self.owner.as_deref(),
            self.resolver.as_str(),
            self.key.as_str(),
        )
    }

    /// Returns resolver identity.
    #[must_use]
    pub const fn resolver(&self) -> &SourceResolverId {
        &self.resolver
    }

    /// Returns decoded canonical unit key.
    #[must_use]
    pub const fn key(&self) -> &SourcePath {
        &self.key
    }

    fn encoded_len(&self) -> usize {
        rift_protocol::identity::SOURCE_ADDRESS_PREFIX.len()
            + match self.owner.as_deref() {
                Some(rift_protocol::identity::SymbolNamespace::Package {
                    manager, name, ..
                }) => {
                    manager.len()
                        + "&package=".len()
                        + rift_protocol::identity::encoded_value_len(name)
                }
                Some(rift_protocol::identity::SymbolNamespace::Runtime { runtime }) => {
                    "stdlib&runtime=".len() + rift_protocol::identity::encoded_value_len(runtime)
                }
                _ if self.resolver.as_str() == "external" => "stdlib&runtime=cpython".len(),
                _ => "local".len(),
            }
            + "&path=".len()
            + rift_protocol::identity::encoded_value_len(self.key.as_str())
    }
}

impl FromStr for SourceUnitId {
    type Err = RiftError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::parse(value)
    }
}

impl fmt::Display for SourceUnitId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.address(), formatter)
    }
}

/// Invalid zero revision.
macro_rules! define_revision {
    ($name:ident, $docs:literal) => {
        #[doc = $docs]
        #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub struct $name(NonZeroU64);

        impl $name {
            /// Constructs a non-zero revision.
            ///
            /// # Errors
            ///
            /// Returns [`RiftError`] for zero.
            pub fn new(value: u64) -> Result<Self, RiftError> {
                NonZeroU64::new(value)
                    .map(Self)
                    .ok_or_else(|| errors::core::revision_zero().error())
            }

            /// Returns revision number.
            #[must_use]
            pub const fn get(self) -> u64 {
                self.0.get()
            }
        }
    };
}

define_revision!(TreeRevision, "Resolved project tree revision.");
define_revision!(SourceRevision, "Source catalog revision.");
define_revision!(ProviderRevision, "Provider fact revision.");
define_revision!(CompositionRevision, "Provider composition revision.");
define_revision!(IndexRevision, "Published index revision.");

impl get_size2::GetSize for SourceUnitId {
    fn get_size(&self) -> usize {
        std::mem::size_of::<Self>().saturating_add(get_size2::GetSize::get_heap_size(self))
    }

    fn get_size_with_tracker<T: get_size2::GetSizeTracker>(&self, tracker: T) -> (usize, T) {
        let (heap, tracker) = get_size2::GetSize::get_heap_size_with_tracker(self, tracker);
        (std::mem::size_of::<Self>().saturating_add(heap), tracker)
    }

    fn get_heap_size_with_tracker<T: get_size2::GetSizeTracker>(&self, tracker: T) -> (usize, T) {
        let (resolver, tracker) =
            get_size2::GetSize::get_heap_size_with_tracker(&self.resolver, tracker);
        let (key, tracker) = get_size2::GetSize::get_heap_size_with_tracker(&self.key, tracker);
        let (owner, tracker) = match &self.owner {
            Some(owner) => rift_protocol::retained_arc_material(
                owner,
                tracker,
                get_size2::GetSize::get_heap_size_with_tracker,
            ),
            None => (0, tracker),
        };
        (resolver.saturating_add(key).saturating_add(owner), tracker)
    }
}

#[cfg(test)]
mod tests {
    use rift_error::RiftError;
    use rift_protocol::identity::SymbolFqdn;
    use std::fmt::Write as _;
    use std::hash::{Hash as _, Hasher as _};
    use std::str::FromStr as _;

    use super::{
        CompositionId, CompositionRevision, IndexRevision, ProviderId, ProviderRevision,
        ProviderSymbolId, SourceResolverId, SourceRevision, SourceUnitId, TreeRevision,
        WorkspaceId, declaration_address, encode_path,
    };
    use crate::constants::{SOURCE_RESOLVER_ID_BYTES_MAX, SOURCE_UNIT_ID_BYTES_MAX};
    use crate::{PackageIdentity, ProjectPath, SourcePath};

    #[test]
    fn cloned_identity_values_share_text_and_keep_value_semantics() {
        let identity = ProviderSymbolId::new("provider.symbol").expect("valid identity");
        let clone = identity.clone();
        let later = ProviderSymbolId::new("provider.zymbol").expect("valid identity");

        assert!(std::sync::Arc::ptr_eq(&identity.0, &clone.0));
        assert_eq!(identity, clone);
        assert!(identity < later);
        assert_eq!(identity.to_string(), "provider.symbol");
        assert!(ProviderSymbolId::new("").is_err());

        let mut identity_hash = std::collections::hash_map::DefaultHasher::new();
        identity.hash(&mut identity_hash);
        let mut clone_hash = std::collections::hash_map::DefaultHasher::new();
        clone.hash(&mut clone_hash);
        assert_eq!(identity_hash.finish(), clone_hash.finish());

        let resolver = SourceResolverId::new("rift.sources.project").expect("valid resolver");
        let resolver_clone = resolver.clone();
        assert!(std::sync::Arc::ptr_eq(&resolver.0, &resolver_clone.0));
        assert_eq!(resolver, resolver_clone);
        assert_eq!(resolver.to_string(), "rift.sources.project");
        assert!(SourceResolverId::new("Rift").is_err());
    }

    #[test]
    fn encode_path_keeps_the_rfc3986_path_set_literal_and_escapes_the_rest() {
        assert_eq!(encode_path("src/lib.rs"), "src/lib.rs");
        assert_eq!(encode_path("Rift::update"), "Rift::update");
        assert_eq!(encode_path("a b"), "a%20b");
        assert_eq!(encode_path("café"), "caf%C3%A9");
    }

    /// The escape set and the served identity patterns describe one alphabet. A byte this set
    /// keeps literal is a byte every `rift://` pattern accepts; a byte it escapes reaches the
    /// wire as `%XX`, which those patterns accept separately. Drift between the two returns an
    /// identity the server minted and its own schema refuses.
    #[test]
    fn the_escape_set_keeps_exactly_the_bytes_the_served_patterns_accept() {
        for byte in 0x20_u8..0x7f {
            let character = char::from(byte).to_string();
            let kept = encode_path(&character) == character;
            let advertised = byte.is_ascii_alphanumeric()
                || rift_protocol::read::IDENTITY_PATH_PUNCTUATION.contains(&character);
            assert_eq!(
                kept, advertised,
                "byte {byte:#04x} ({character}) is kept literal by the encoder and accepted by \
                 the served patterns, or by neither"
            );
        }
    }

    #[test]
    fn declaration_address_pins_spelling_with_escaped_characters() {
        let identity = declaration_address("rust", "src/café mod.rs", "Rift::separated name", 0);
        assert_eq!(
            identity,
            "rift://declaration/rust/src/caf%C3%A9%20mod.rs/Rift::separated%20name"
        );
    }

    #[test]
    fn declaration_address_keeps_slashes_inside_the_qualified_name() {
        for (name, encoded) in [
            (
                "js/bun/test/expect.test.ts",
                "js%2Fbun%2Ftest%2Fexpect.test.ts",
            ),
            ("js%2Fbun", "js%252Fbun"),
            ("café/test", "caf%C3%A9%2Ftest"),
            ("/leading//trailing/", "%2Fleading%2F%2Ftrailing%2F"),
        ] {
            assert_eq!(
                declaration_address("json", "test/expected-durations.json", name, 0),
                format!("rift://declaration/json/test/expected-durations.json/{encoded}"),
                "qualified-name slashes must stay separate from path separators: {name}"
            );
        }
    }

    #[test]
    fn declaration_address_keeps_the_first_declaration_on_its_name_address() {
        let first = declaration_address("json", "names space.json", "a#1", 0);
        assert_eq!(first, "rift://declaration/json/names%20space.json/a%231");
        let second = declaration_address("json", "names space.json", "a", 1);
        assert_eq!(second, "rift://declaration/json/names%20space.json/a#1");
        assert_ne!(
            first, second,
            "an escaped name never meets the ordinal marker"
        );
        assert!(ProviderSymbolId::for_symbol(&second).is_ok());
    }

    #[test]
    fn provider_symbol_identity_rejects_empty_and_control_characters() {
        assert!(ProviderSymbolId::new("").is_err());
        assert!(ProviderSymbolId::new("rust\nitem").is_err());
        assert_eq!(
            ProviderSymbolId::new("rust:item")
                .expect("identity is valid")
                .to_string(),
            "rust:item"
        );
    }

    #[test]
    fn syntax_provider_identity_keeps_the_bound_and_complete_overflow_digest() {
        let prefix = "rift://symbol/";
        let address = format!(
            "{prefix}{}",
            "a".repeat(crate::PROVIDER_SYMBOL_ID_BYTES_MAX - prefix.len())
        );
        assert_eq!(
            ProviderSymbolId::for_symbol(&address)
                .expect("exact provider bound")
                .as_str(),
            address
        );
        let longer = format!("{address}a");
        let key = ProviderSymbolId::for_symbol(&longer).expect("bounded complete digest");
        assert_eq!(
            key.as_str(),
            "sha256:afca4347c349131eb81815478c51fe2fbb86a598f99fff2ae3aa45c041645319"
        );
        assert_eq!(key.as_str().len(), 71);
        assert!(key.as_str().starts_with("sha256:"));
        assert_eq!(
            key,
            ProviderSymbolId::for_symbol(&longer).expect("same address same key")
        );
        assert_ne!(
            key,
            ProviderSymbolId::for_symbol(&format!("{address}b"))
                .expect("different owner or path keeps distinct key")
        );
        assert!(ProviderSymbolId::for_symbol("sha256:unbound").is_err());
        assert!(ProviderSymbolId::for_symbol(&format!("{longer}\n")).is_err());
    }

    #[test]
    fn declaration_address_files_a_dialect_segment_between_scheme_and_path() {
        assert_eq!(
            declaration_address("typescript:tsx", "src/App.tsx", "render", 0),
            "rift://declaration/typescript:tsx/src/App.tsx/render"
        );
    }

    #[test]
    fn identities_reject_ambiguous_values() {
        let resolver = SourceResolverId::new("project").expect("valid source resolver fixture");
        let key = SourcePath::new("src/café file.rs").expect("valid source key fixture");
        let identity = SourceUnitId::new(resolver, key).expect("identity fits protocol bound");
        assert_eq!(
            identity.to_string(),
            "rift://source?namespace=local&path=src/caf%C3%A9%20file.rs"
        );
        let parsed = SourceUnitId::parse("rift://source?namespace=local&path=src/lib.rs")
            .expect("canonical source-unit identity parses");
        let expected = SourceUnitId::new(
            SourceResolverId::new("project").expect("valid resolver"),
            SourcePath::new("src/lib.rs").expect("valid key"),
        )
        .expect("source-unit fixture is valid");
        assert_eq!(parsed, expected);
        let non_canonical = SourceUnitId::parse("rift://source?namespace=local&path=src%2Flib.rs")
            .expect_err("non-canonical escape is invalid");
        assert_eq!(
            non_canonical.slug().as_str(),
            "rift.core.source_unit_id_non_canonical"
        );
    }

    #[test]
    fn source_unit_identity_enforces_encoded_address_bound() {
        let overhead = "rift://source?namespace=local&path=".len();
        let encoded_budget = SOURCE_UNIT_ID_BYTES_MAX - overhead;
        let exact_key = format!(
            "{}{}",
            "%".repeat(encoded_budget / 3),
            "a".repeat(encoded_budget % 3)
        );
        let project = SourceResolverId::new("project").expect("valid resolver");
        let exact = SourceUnitId::new(
            project.clone(),
            SourcePath::new(exact_key).expect("valid exact-bound key"),
        )
        .expect("encoded identity at bound is valid");
        assert_eq!(exact.to_string().len(), SOURCE_UNIT_ID_BYTES_MAX);

        let over_key = format!("{}%", exact.key());
        let over_bound = SourceUnitId::new(
            project,
            SourcePath::new(over_key).expect("decoded key remains bounded"),
        )
        .expect_err("identity above the encoded bound is invalid");
        assert_eq!(
            over_bound.slug().as_str(),
            "rift.core.source_unit_id_too_long"
        );
    }

    #[test]
    fn resolver_identity_reports_registered_identity() {
        let resolver_error = SourceResolverId::new("Rift").expect_err("uppercase is invalid");
        assert_eq!(
            resolver_error.slug().as_str(),
            "rift.core.resolver_id_invalid_character"
        );
        assert_eq!(
            resolver_error.to_string(),
            "source resolver identity is not canonical lowercase syntax: identity source_resolver; \
             correct the reported field and resend the request"
        );
    }

    #[test]
    fn resolver_identity_rejects_empty_and_oversized_values() {
        let empty_error = SourceResolverId::new("").expect_err("empty resolver is invalid");
        assert_eq!(empty_error.slug().as_str(), "rift.core.resolver_id_empty");

        let oversized = "a".repeat(SOURCE_RESOLVER_ID_BYTES_MAX + 1);
        let oversized_error =
            SourceResolverId::new(oversized.as_str()).expect_err("oversized resolver");
        assert_eq!(
            oversized_error.slug().as_str(),
            "rift.core.resolver_id_too_long"
        );
    }

    #[test]
    fn unit_identity_rejects_malformed_and_stateful_addresses() {
        for (value, slug) in [
            (
                "not-a-rift-source-uri",
                "rift.core.source_unit_id_invalid_address",
            ),
            (
                "rift://source?namespace=local&revision=main&path=src/lib.rs",
                "rift.core.source_unit_id_invalid_address",
            ),
            (
                "rift://source?namespace=local&path=src/lib.rs#0-1",
                "rift.core.source_unit_id_invalid_address",
            ),
            (
                "rift://source?namespace=cargo&registry=crates.io&package=demo&path=src/lib.rs",
                "rift.core.source_unit_id_invalid_address",
            ),
            (
                "rift://source?namespace=local&key=expansion:1",
                "rift.core.source_unit_id_invalid_address",
            ),
            (
                "rift://source?namespace=local&path=..",
                "rift.core.source_unit_id_invalid_address",
            ),
            (
                "rift://source?namespace=local&path=%G0",
                "rift.core.source_unit_id_invalid_encoding",
            ),
            (
                "rift://source?namespace=local&path=%FF",
                "rift.core.source_unit_id_invalid_encoding",
            ),
            (
                "rift://source?namespace=local&path=src%2Flib.rs",
                "rift.core.source_unit_id_non_canonical",
            ),
        ] {
            let error = SourceUnitId::parse(value).expect_err("refused source address");
            assert_eq!(error.slug().as_str(), slug, "{value}");
        }
        let oversized = format!(
            "rift://source?namespace=local&path={}",
            "a".repeat(SOURCE_UNIT_ID_BYTES_MAX)
        );
        let over_bound = SourceUnitId::parse(&oversized).expect_err("oversized address");
        assert_eq!(
            over_bound.slug().as_str(),
            "rift.core.source_unit_id_too_long"
        );
        assert_eq!(
            context_pairs(&over_bound),
            vec![("identity", "source_unit".to_owned())]
        );
        assert!(
            SourceUnitId::new(
                SourceResolverId::new("custom").expect("valid resolver"),
                SourcePath::new("src/lib.rs").expect("valid key"),
            )
            .is_err()
        );
    }

    #[test]
    fn source_unit_parser_keeps_project_files_separate_from_released_owners() {
        for value in [
            "rift://source?namespace=local&path=registry.example/demo/file.rs",
            "rift://source?namespace=local&path=src/file~2.rs",
        ] {
            let id = SourceUnitId::parse(value).expect("project source");
            assert_eq!(id.to_string(), value);
            assert_eq!(
                Some(id.key().as_str()),
                value.strip_prefix("rift://source?namespace=local&path=")
            );
            assert!(id.owner.is_none());
        }
        let runtime = "rift://source?namespace=stdlib&runtime=cpython&path=Lib/sys.py";
        let id = SourceUnitId::parse(runtime).expect("runtime source owner");
        assert!(matches!(
            id.source_owner(),
            Some(rift_protocol::identity::SymbolNamespace::Runtime { .. })
        ));
        assert_eq!(id.to_string(), runtime);
        assert_eq!(id.identity_path(), "stdlib/cpython/~/Lib/sys.py");
        let stub = format!(
            "rift://source?namespace=stdlib&runtime=cpython&path=typeshed-{}/stdlib/sys.pyi",
            "a".repeat(40)
        );
        let id = SourceUnitId::parse(&stub).expect("typeshed stub");
        assert!(id.source_owner().is_none());
        assert_eq!(id.resolver().as_str(), "external");
        assert_eq!(id.to_string(), stub);
        for value in [
            "rift://source?namespace=local&path=a//b",
            "rift://source?namespace=stdlib&runtime=cpython@3.12.9&path=Lib/sys.py",
        ] {
            assert!(SourceUnitId::parse(value).is_err(), "{value}");
        }
    }

    #[test]
    fn project_source_units_keep_the_canonical_codec_and_share_the_validated_path() {
        for (name, spelled) in [
            ("src/a.rs", "src/a.rs"),
            ("docs/café #~%.md", "docs/caf%C3%A9%20%23~%25.md"),
            ("src/call+name@main.rs", "src/call%2Bname@main.rs"),
        ] {
            let path = ProjectPath::new(name).expect("valid project path");
            let expected = format!("rift://source?namespace=local&path={spelled}");
            let current = SourceUnitId::for_project(&path).expect("project source identity");
            assert_eq!(current.to_string(), expected);
            assert_eq!(current, SourceUnitId::parse(&expected).expect("source URI"));
            assert!(std::ptr::eq(current.key().as_str(), path.as_str()));
        }
        let root = ProjectPath::new("").expect("workspace root");
        let current = SourceUnitId::for_project(&root).expect_err("missing source path");
        assert_eq!(
            current.slug().as_str(),
            "rift.core.source_unit_id_invalid_key"
        );
    }

    #[test]
    fn source_unit_clones_share_the_released_owner() {
        let unit =
            SourceUnitId::parse("rift://source?namespace=stdlib&runtime=cpython&path=Lib/sys.py")
                .expect("runtime source owner");
        let clone = unit.clone();
        assert_eq!(unit, clone);
        assert!(std::ptr::eq(
            unit.source_owner().expect("original owner"),
            clone.source_owner().expect("cloned owner"),
        ));
        assert_eq!(unit.cmp(&clone), std::cmp::Ordering::Equal);
    }

    #[test]
    fn unit_identity_exposes_resolver_and_implements_from_str() {
        let identity = SourceUnitId::parse("rift://source?namespace=local&path=src/lib.rs")
            .expect("canonical identity parses");
        assert_eq!(identity.resolver().as_str(), "project");
        assert_eq!(identity.identity_path(), "project/src/lib.rs");

        let parsed = SourceUnitId::from_str("rift://source?namespace=local&path=src/lib.rs")
            .expect("FromStr delegates to parse");
        assert_eq!(parsed, identity);
    }

    #[test]
    fn unit_identity_display_propagates_writer_failure() {
        struct FailingWriter;

        impl std::fmt::Write for FailingWriter {
            fn write_str(&mut self, _value: &str) -> std::fmt::Result {
                Err(std::fmt::Error)
            }
        }

        let resolver = SourceResolverId::new("project").expect("valid resolver");
        let key = SourcePath::new("lib.rs").expect("valid key");
        let identity = SourceUnitId::new(resolver, key).expect("identity fits protocol bound");

        let mut sink = FailingWriter;
        assert!(write!(sink, "{identity}").is_err());
    }

    #[test]
    fn id_error_displays_and_implements_std_error() {
        let error = WorkspaceId::new("").expect_err("empty value must be rejected");
        assert!(error.to_string().contains("identity is empty"));
        assert_eq!(error.slug().as_str(), "rift.core.identity_invalid");
        let _: &dyn std::error::Error = &error;
    }

    #[test]
    fn revisions_are_non_zero() {
        assert!(TreeRevision::new(0).is_err());
        assert_eq!(TreeRevision::new(7).expect("revision is non-zero").get(), 7);
    }

    #[test]
    fn revision_error_displays_and_implements_std_error() {
        let error = TreeRevision::new(0).expect_err("zero revision must be rejected");
        assert!(error.to_string().contains("revision is zero"));
        assert_eq!(error.slug().as_str(), "rift.core.revision_zero");
        let _: &dyn std::error::Error = &error;
    }

    fn context_pairs(error: &RiftError) -> Vec<(&'static str, String)> {
        error.context().collect()
    }

    #[test]
    fn every_identity_family_validates_and_displays() {
        assert_eq!(
            WorkspaceId::new("workspace").expect("valid id").to_string(),
            "workspace"
        );
        assert_eq!(
            SymbolFqdn::parse("rift://symbol/local/~/python/rift#main")
                .expect("canonical FQDN")
                .to_string(),
            "rift://symbol/local/~/python/rift#main"
        );
        assert!(SymbolFqdn::parse("beacon").is_err());
        assert_eq!(
            ProviderId::new("syntax").expect("valid id").to_string(),
            "syntax"
        );
        assert_eq!(
            CompositionId::new("default").expect("valid id").to_string(),
            "default"
        );
    }

    #[test]
    fn every_revision_family_preserves_value() {
        assert_eq!(SourceRevision::new(1).expect("valid revision").get(), 1);
        assert_eq!(ProviderRevision::new(2).expect("valid revision").get(), 2);
        assert_eq!(
            CompositionRevision::new(3).expect("valid revision").get(),
            3
        );
        assert_eq!(IndexRevision::new(4).expect("valid revision").get(), 4);
    }

    fn package(manager: &str, name: &str, version: &str) -> PackageIdentity {
        PackageIdentity {
            manager: manager.to_owned(),
            registry: match manager {
                "cargo" => "crates.io",
                "npm" => "npmjs.org",
                "pypi" => "pypi.org",
                _ => "registry.example",
            }
            .to_owned(),
            name: name.to_owned(),
            version: version.to_owned(),
        }
    }

    #[test]
    fn package_unit_spells_the_manager_resolver_and_the_name_at_version_key() {
        let path = ProjectPath::new("src/lib.rs").expect("valid path");
        let unit = SourceUnitId::for_package(&package("cargo", "helper", "0.1.0"), &path)
            .expect("unit fits protocol bound");
        assert_eq!(
            unit.to_string(),
            "rift://source?namespace=cargo&package=helper&path=src/lib.rs"
        );
        assert_eq!(unit.resolver().as_str(), "cargo");
        assert_eq!(unit.key().as_str(), "src/lib.rs");
    }

    #[test]
    fn package_unit_refuses_a_manager_that_is_no_resolver_identity() {
        let path = ProjectPath::new("src/lib.rs").expect("valid path");
        let error = SourceUnitId::for_package(&package("Cargo", "helper", "0.1.0"), &path)
            .expect_err("uppercase manager");
        assert_eq!(error.slug().as_str(), "rift.core.identity_invalid");
    }

    #[test]
    fn package_unit_refuses_a_version_that_breaks_the_source_path_rules() {
        let path = ProjectPath::new("src/lib.rs").expect("valid path");
        assert!(
            SourceUnitId::for_package(&package("cargo", "helper", "0.1.0\\beta"), &path).is_err()
        );
    }
}

#[cfg(test)]
mod retained_resolver_material_tests {
    use super::SourceResolverId;
    use get_size2::{GetSize, StandardTracker};

    #[test]
    fn retained_source_resolvers_charge_shared_allocation_once() {
        let value = SourceResolverId::new("project").expect("validated source value");
        let cloned = value.clone();
        let (first, tracker) = value.get_heap_size_with_tracker(StandardTracker::new());
        assert_eq!(first, value.0.len() + 2 * std::mem::size_of::<usize>());
        let (second, tracker) = cloned.get_heap_size_with_tracker(tracker);
        assert_eq!(second, 0, "one shared allocation is counted once");
        let (total, _) = cloned.get_size_with_tracker(tracker);
        assert_eq!(total, std::mem::size_of::<SourceResolverId>());
    }
}
