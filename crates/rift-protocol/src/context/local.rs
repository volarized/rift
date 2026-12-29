use std::collections::{BTreeMap, BTreeSet};

use crate::file_identity::FileIdentity;
use crate::identity::{SourceAddress, SourceNamespace};

use super::SelectionUnavailable;

/// One resolver observation, including a lookup that found no readable input.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ResolverInput {
    /// Address of the input under the selected context.
    pub source: SourceAddress,
    /// The Git blob or stat record the reader observed, absent for a missing input.
    pub identity: Option<FileIdentity>,
}

/// Resolver observations used to invalidate resolved and failed occurrences.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ResolverInputs {
    inputs: BTreeMap<String, ResolverInput>,
}

impl ResolverInputs {
    /// Retains each input once and refuses inconsistent observations of the same address.
    ///
    /// # Errors
    /// Refuses conflicting observations.
    pub fn new(inputs: Vec<ResolverInput>) -> Result<Self, SelectionUnavailable> {
        let mut result = BTreeMap::new();
        for input in inputs {
            let key = input.source.to_string();
            if let Some(held) = result.get(&key) {
                if held != &input {
                    return Err(SelectionUnavailable::Stale);
                }
            } else {
                result.insert(key, input);
            }
        }
        Ok(Self { inputs: result })
    }

    /// These observations with `inputs` in place of the ones held at the same addresses. An
    /// input held at no address is left out.
    #[must_use]
    pub fn observed_again<'input>(
        mut self,
        inputs: impl Iterator<Item = &'input ResolverInput>,
    ) -> Self {
        for input in inputs {
            if let Some(held) = self.inputs.get_mut(&input.source.to_string()) {
                held.clone_from(input);
            }
        }
        self
    }

    /// Observations in canonical address order.
    pub fn inputs(&self) -> impl Iterator<Item = &ResolverInput> {
        self.inputs.values()
    }

    /// Input addresses whose observations changed, appeared or disappeared.
    #[must_use]
    pub fn changes<'input>(&'input self, next: &'input Self) -> BTreeSet<&'input str> {
        self.inputs
            .keys()
            .chain(next.inputs.keys())
            .filter(|key| self.inputs.get(*key) != next.inputs.get(*key))
            .map(String::as_str)
            .collect()
    }

    /// Whether an occurrence must be resolved again under `next`.
    ///
    /// An occurrence read set includes failed lookups and other imports that can supply its
    /// name. Without that set, any context input change invalidates the provider's result.
    #[must_use]
    pub fn invalidates(&self, next: &Self, occurrence: Option<&Self>) -> bool {
        match occurrence {
            None => self != next,
            Some(occurrence) => occurrence.inputs.keys().any(|key| {
                !self.inputs.contains_key(key) || self.inputs.get(key) != next.inputs.get(key)
            }),
        }
    }
}

impl From<ResolverInputs> for Vec<ResolverInput> {
    fn from(inputs: ResolverInputs) -> Self {
        inputs.inputs.into_values().collect()
    }
}

/// Local project, worktree, profile and state captured by the source-state reader.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LocalContext {
    source: SourceAddress,
    inputs: ResolverInputs,
}

impl LocalContext {
    /// Captures the resolved address and resolver observations returned by the local reader.
    ///
    /// The reader supplies replayable project and worktree selectors and resolves references
    /// to complete commit IDs before capture. This operation performs no filesystem lookup.
    ///
    /// # Errors
    /// Refuses an unresolved local context or a nonlocal address.
    pub fn capture(
        source: SourceAddress,
        inputs: ResolverInputs,
    ) -> Result<Self, SelectionUnavailable> {
        let owner_selected =
            source.selector("project").is_some() && source.selector("worktree").is_some();
        let revision_selected = source
            .selector("revision")
            .is_none_or(super::selection::is_commit);
        if source.namespace() != SourceNamespace::Local || !owner_selected || !revision_selected {
            return Err(SelectionUnavailable::Unavailable);
        }
        Ok(Self { source, inputs })
    }

    /// The source-state reader's resolved address, including replay selectors.
    #[must_use]
    pub const fn source(&self) -> &SourceAddress {
        &self.source
    }
    /// Resolver observations captured with the selected state.
    #[must_use]
    pub const fn inputs(&self) -> &ResolverInputs {
        &self.inputs
    }

    /// Whether applying this context leaves the address unchanged. A module is
    /// selected separately and is never part of the local replay selectors.
    #[must_use]
    pub fn is_qualified(&self, source: &SourceAddress) -> bool {
        source.namespace() != SourceNamespace::Local
            || source
                .selectors()
                .eq(self.source.selectors().filter(|(key, _)| *key != "module"))
    }

    /// Applies captured local replay selectors without changing ranges or nonlocal addresses.
    ///
    /// # Errors
    /// Refuses explicit owner, profile or state selectors that conflict with this context.
    pub fn qualify_source(
        &self,
        source: &SourceAddress,
    ) -> Result<SourceAddress, SelectionUnavailable> {
        if self.is_qualified(source) {
            return Ok(source.clone());
        }
        self.accept_source(source)?;
        let mut selected = SourceAddress::builder(SourceNamespace::Local, source.target().clone());
        for key in [
            "project",
            "worktree",
            "submodule",
            "profile",
            "revision",
            "cached",
        ] {
            if let Some(value) = self.source.selector(key) {
                selected = selected.selector(key, value);
            }
        }
        if let Some(range) = source.range() {
            selected = selected.range(range.clone());
        }
        selected
            .build()
            .map_err(|_| SelectionUnavailable::Unavailable)
    }

    /// Checks agreement of every explicit selector after reference resolution.
    ///
    /// # Errors
    /// Refuses conflicting project, worktree, submodule, profile or state selectors.
    pub fn accept_source(&self, source: &SourceAddress) -> Result<(), SelectionUnavailable> {
        if source.namespace() != SourceNamespace::Local {
            return Err(SelectionUnavailable::Conflicting);
        }
        for key in [
            "project",
            "worktree",
            "submodule",
            "profile",
            "revision",
            "cached",
        ] {
            if source
                .selector(key)
                .is_some_and(|value| self.source.selector(key) != Some(value))
            {
                return Err(SelectionUnavailable::Conflicting);
            }
        }
        let different_state = source.selector("cached").is_some()
            && self.source.selector("revision").is_some()
            || source.selector("revision").is_some() && self.source.selector("cached").is_some();
        if different_state {
            return Err(SelectionUnavailable::Conflicting);
        }
        Ok(())
    }
}
