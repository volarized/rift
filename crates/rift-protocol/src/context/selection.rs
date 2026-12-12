use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::identity::{Registry, SourceAddress, SourceNamespace, SymbolNamespace};
use crate::index::{PackageArtifact, WheelTag};
use crate::symbol_read::SymbolUnavailableReason;

use super::CONTEXT_SELECTIONS_MAX;

/// Why a context cannot establish an exact selection.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SelectionUnavailable {
    /// Several owners or states remain applicable to an exact selection.
    Ambiguous,
    /// Explicit selectors disagree.
    Conflicting,
    /// The catalog holds no applicable collected state.
    Unavailable,
    /// Reads disagree about their selected publication.
    Stale,
    /// Required input or publication evidence is absent.
    InsufficientCoverage,
    /// The selection exceeds its count or byte bound.
    Bound,
}

impl SelectionUnavailable {
    /// The existing read outcome corresponding to this failed selection.
    #[must_use]
    pub const fn reason(self) -> SymbolUnavailableReason {
        match self {
            Self::Conflicting | Self::Stale => SymbolUnavailableReason::ViewContext,
            Self::Unavailable => SymbolUnavailableReason::ExactRelease,
            Self::Ambiguous | Self::InsufficientCoverage | Self::Bound => {
                SymbolUnavailableReason::InsufficientCoverage
            }
        }
    }
}

/// One collected owner, independent of its release and artifact.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ContextOwner {
    /// One package at one defining registry endpoint.
    Package {
        /// Package manager.
        manager: String,
        /// Canonical defining registry, including a mirror's endpoint path.
        registry: Registry,
        /// Package name.
        name: String,
    },
    /// One collected Git repository.
    Repository {
        /// Repository host.
        host: String,
        /// Repository path on that host.
        repository: String,
    },
    /// One runtime or compiler distribution.
    Runtime {
        /// Runtime or compiler name.
        runtime: String,
    },
}

impl ContextOwner {
    /// Takes the defining owner of an existing package or runtime namespace.
    #[must_use]
    pub fn from_namespace(namespace: &SymbolNamespace) -> Option<Self> {
        match namespace {
            SymbolNamespace::Package {
                manager,
                registry,
                name,
            } => Some(Self::Package {
                manager: manager.clone(),
                registry: Registry::parse(registry).ok()?,
                name: name.clone(),
            }),
            SymbolNamespace::Runtime { runtime } => Some(Self::Runtime {
                runtime: runtime.clone(),
            }),
            _ => None,
        }
    }

    fn valid(&self) -> bool {
        match self {
            Self::Package {
                manager,
                registry,
                name,
            } => SymbolNamespace::Package {
                manager: manager.clone(),
                registry: registry.to_string(),
                name: name.clone(),
            }
            .namespace_iri()
            .is_ok(),
            Self::Runtime { runtime } => SymbolNamespace::<String>::Runtime {
                runtime: runtime.clone(),
            }
            .namespace_iri()
            .is_ok(),
            Self::Repository { host, repository } => {
                let valid_path = crate::identity::source_unit_path_is_valid(repository);
                let valid_host =
                    Registry::parse(host).is_ok_and(|host| !host.as_str().contains('/'));
                valid_path && valid_host
            }
        }
    }

    fn same_namespace(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Package { manager, .. }, Self::Package { manager: other, .. }) => {
                manager == other
            }
            _ => std::mem::discriminant(self) == std::mem::discriminant(other),
        }
    }

    /// Checks the explicit collected owner fields of a source address.
    ///
    /// # Errors
    /// Refuses a different owner or missing owner selectors.
    pub fn accept_source(&self, source: &SourceAddress) -> Result<(), SelectionUnavailable> {
        let matches = match self {
            Self::Package {
                manager,
                registry,
                name,
            } => {
                source.namespace().as_str() == manager
                    && source.selector("registry") == Some(registry.as_str())
                    && source.selector("package") == Some(name.as_str())
            }
            Self::Repository { host, repository } => {
                source.namespace() == SourceNamespace::Git
                    && source.selector("host") == Some(host.as_str())
                    && source.selector("repository") == Some(repository.as_str())
            }
            Self::Runtime { runtime } => {
                source.namespace() == SourceNamespace::Stdlib
                    && source.selector("runtime") == Some(runtime.as_str())
            }
        };
        matches
            .then_some(())
            .ok_or(SelectionUnavailable::Conflicting)
    }
}

/// An explicit owner pin. An absent revision selects the catalog default for that owner.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ContextPin {
    owner: ContextOwner,
    revision: Option<String>,
}

impl ContextPin {
    /// Accepts one owner and its optional resolved revision selector.
    ///
    /// # Errors
    /// Refuses invalid owner fields, unresolved Git references or an invalid revision.
    pub fn new(
        owner: ContextOwner,
        revision: Option<String>,
    ) -> Result<Self, SelectionUnavailable> {
        if !owner.valid()
            || revision.as_deref().is_some_and(|value| {
                !valid_revision(value)
                    || matches!(owner, ContextOwner::Repository { .. }) && !is_commit(value)
            })
        {
            return Err(SelectionUnavailable::Unavailable);
        }
        Ok(Self { owner, revision })
    }

    /// The exact defining owner this pin limits.
    #[must_use]
    pub const fn owner(&self) -> &ContextOwner {
        &self.owner
    }

    /// The revision selector resolved by the catalog adapter before capture.
    #[must_use]
    pub fn revision(&self) -> Option<&str> {
        self.revision.as_deref()
    }
}

/// Explicit package, repository and runtime pins for one global read.
#[derive(Clone, Debug, Default)]
pub struct GlobalContext {
    pins: BTreeMap<ContextOwner, Option<String>>,
}

impl GlobalContext {
    /// Accepts pins, retaining identical duplicates and refusing conflicting duplicates.
    ///
    /// # Errors
    /// Refuses conflicting revisions or more than [`CONTEXT_SELECTIONS_MAX`] pins.
    pub fn new(pins: Vec<ContextPin>) -> Result<Self, SelectionUnavailable> {
        if pins.len() > CONTEXT_SELECTIONS_MAX {
            return Err(SelectionUnavailable::Bound);
        }
        let mut result = Self::default();
        let mut bytes = 0_usize;
        for pin in pins {
            if let Some(held) = result.pins.get(&pin.owner) {
                if held != &pin.revision {
                    return Err(SelectionUnavailable::Conflicting);
                }
            } else {
                let size = serde_json::to_vec(&(pin.owner(), pin.revision()))
                    .map_err(|_| SelectionUnavailable::Bound)?
                    .len();
                bytes = bytes.saturating_add(size);
                if bytes > super::publication::CONTEXT_BYTES_MAX {
                    return Err(SelectionUnavailable::Bound);
                }
                result.pins.insert(pin.owner, pin.revision);
            }
        }
        Ok(result)
    }

    /// Whether a names-only read can start at this owner in the selected namespace.
    #[must_use]
    pub fn includes(&self, owner: &ContextOwner) -> bool {
        !self.pins.keys().any(|pin| pin.same_namespace(owner)) || self.pins.contains_key(owner)
    }

    /// Selects one starting owner's collected state and all applicable artifacts.
    ///
    /// `default` is the catalog adapter's configured default, collected branch tip or latest
    /// collected release. Git pins and `revision` must already be resolved to full commit IDs.
    /// Importer targets call this operation with their recorded version as `revision`.
    ///
    /// # Errors
    /// Refuses conflicting pins, missing defaults, unavailable releases or excessive catalogs.
    pub fn select<'catalog>(
        &self,
        owner: &ContextOwner,
        revision: Option<&str>,
        default: Option<&str>,
        catalog: &'catalog [SelectedRelease],
        compatibility: &[WheelTag],
    ) -> Result<Vec<&'catalog SelectedRelease>, SelectionUnavailable> {
        if catalog.len() > CONTEXT_SELECTIONS_MAX
            || compatibility.len() > crate::index::PACKAGE_ARTIFACT_TAGS_MAX
        {
            return Err(SelectionUnavailable::Bound);
        }
        let pin = self.pins.get(owner).and_then(Option::as_deref);
        if revision
            .zip(pin)
            .is_some_and(|(revision, pin)| revision != pin)
        {
            return Err(SelectionUnavailable::Conflicting);
        }
        let revision = revision
            .or(pin)
            .or(default)
            .ok_or(SelectionUnavailable::Unavailable)?;
        let selected = catalog
            .iter()
            .filter(|entry| {
                &entry.owner == owner
                    && entry.revision == revision
                    && entry.applicable(compatibility)
            })
            .collect::<Vec<_>>();
        if selected.is_empty() {
            return Err(SelectionUnavailable::Unavailable);
        }
        Ok(selected)
    }

    /// Checks that a top-level revision has exactly one starting owner.
    ///
    /// # Errors
    /// Refuses an ambiguous revision or excessive starting-owner count.
    pub fn accept_starting(
        &self,
        owners: &[ContextOwner],
        revision: Option<&str>,
    ) -> Result<(), SelectionUnavailable> {
        if owners.len() > CONTEXT_SELECTIONS_MAX {
            return Err(SelectionUnavailable::Bound);
        }
        let owners = owners.iter().collect::<BTreeSet<_>>();
        if revision.is_some() && owners.len() != 1 {
            return Err(SelectionUnavailable::Ambiguous);
        }
        Ok(())
    }
}

/// One selected collected release, artifact and resolver input set.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SelectedRelease {
    owner: ContextOwner,
    revision: String,
    artifact: Option<PackageArtifact>,
    inputs: super::ResolverInputs,
}

impl SelectedRelease {
    /// Captures an established state without performing catalog or source I/O.
    ///
    /// # Errors
    /// Refuses invalid owners, unresolved Git references or artifacts on nonpackage owners.
    pub fn new(
        owner: ContextOwner,
        revision: String,
        artifact: Option<PackageArtifact>,
        inputs: super::ResolverInputs,
    ) -> Result<Self, SelectionUnavailable> {
        let valid_state = valid_revision(&revision)
            && (!matches!(owner, ContextOwner::Repository { .. }) || is_commit(&revision));
        let valid_artifact = artifact.is_none() || matches!(owner, ContextOwner::Package { .. });
        if !owner.valid() || !valid_state || !valid_artifact {
            return Err(SelectionUnavailable::Unavailable);
        }
        Ok(Self {
            owner,
            revision,
            artifact,
            inputs,
        })
    }

    /// The selected defining owner.
    #[must_use]
    pub const fn owner(&self) -> &ContextOwner {
        &self.owner
    }
    /// Full commit ID or recorded release version.
    #[must_use]
    pub fn revision(&self) -> &str {
        &self.revision
    }
    /// Selected immutable artifact, when established.
    #[must_use]
    pub const fn artifact(&self) -> Option<&PackageArtifact> {
        self.artifact.as_ref()
    }
    /// Resolver observations under which the release was analyzed.
    #[must_use]
    pub const fn inputs(&self) -> &super::ResolverInputs {
        &self.inputs
    }

    fn applicable(&self, compatibility: &[WheelTag]) -> bool {
        compatibility.is_empty()
            || self
                .artifact
                .as_ref()
                .is_none_or(|artifact| artifact.applicable(compatibility))
    }

    /// Validates the exact owner, state and artifact selected by an address.
    ///
    /// # Errors
    /// Refuses conflicting selectors or an unestablished artifact.
    pub fn accept_source(&self, source: &SourceAddress) -> Result<(), SelectionUnavailable> {
        self.owner.accept_source(source)?;
        if source.selector("submodule").is_some() {
            return Err(SelectionUnavailable::InsufficientCoverage);
        }
        if matches!(self.owner, ContextOwner::Package { .. }) && self.artifact.is_none() {
            return Err(SelectionUnavailable::InsufficientCoverage);
        }
        if source.selector("revision") != Some(self.revision.as_str()) {
            return Err(SelectionUnavailable::Conflicting);
        }
        let artifact = self
            .artifact
            .as_ref()
            .map(|artifact| artifact.filename().0.as_str());
        if source.selector("artifact") != artifact {
            return Err(SelectionUnavailable::Conflicting);
        }
        Ok(())
    }
}

fn valid_revision(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= crate::revision::REVISION_BYTES_MAX
        && !value.chars().any(char::is_control)
}

pub(super) fn is_commit(value: &str) -> bool {
    matches!(value.len(), 40 | 64)
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}
