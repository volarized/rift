use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::identity::{SourceAddress, SourceDigest, SourceNamespace};

use super::{CONTEXT_SELECTIONS_MAX, SelectionUnavailable};

/// One resolver observation, including a lookup that found no readable input.
#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ResolverInput {
    /// Address of the input under the selected context.
    pub source: SourceAddress,
    /// Complete content digest, absent for a missing input.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub digest: Option<SourceDigest>,
}

/// Bounded resolver observations used to invalidate resolved and failed occurrences.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "Vec<ResolverInput>", into = "Vec<ResolverInput>")]
pub struct ResolverInputs(BTreeMap<String, ResolverInput>);

impl ResolverInputs {
    /// Retains each input once and refuses inconsistent observations of the same address.
    ///
    /// # Errors
    /// Refuses excessive input counts, bytes or conflicting observations.
    pub fn new(inputs: Vec<ResolverInput>) -> Result<Self, SelectionUnavailable> {
        if inputs.len() > CONTEXT_SELECTIONS_MAX {
            return Err(SelectionUnavailable::Bound);
        }
        let mut result = BTreeMap::new();
        let mut bytes = 0_usize;
        for input in inputs {
            let key = input.source.to_string();
            bytes = bytes.saturating_add(key.len());
            if bytes > super::publication::CONTEXT_BYTES_MAX {
                return Err(SelectionUnavailable::Bound);
            }
            if let Some(held) = result.get(&key) {
                if held != &input {
                    return Err(SelectionUnavailable::Stale);
                }
            } else {
                result.insert(key, input);
            }
        }
        Ok(Self(result))
    }

    /// Observations in canonical address order.
    pub fn inputs(&self) -> impl Iterator<Item = &ResolverInput> {
        self.0.values()
    }

    /// Input addresses whose observations changed, appeared or disappeared.
    #[must_use]
    pub fn changes<'input>(&'input self, next: &'input Self) -> BTreeSet<&'input str> {
        self.0
            .keys()
            .chain(next.0.keys())
            .filter(|key| self.0.get(*key) != next.0.get(*key))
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
            Some(occurrence) => occurrence
                .0
                .keys()
                .any(|key| !self.0.contains_key(key) || self.0.get(key) != next.0.get(key)),
        }
    }
}

impl TryFrom<Vec<ResolverInput>> for ResolverInputs {
    type Error = &'static str;
    fn try_from(inputs: Vec<ResolverInput>) -> Result<Self, Self::Error> {
        Self::new(inputs).map_err(|_| "resolver inputs require bounded, consistent observations")
    }
}

impl From<ResolverInputs> for Vec<ResolverInput> {
    fn from(inputs: ResolverInputs) -> Self {
        inputs.0.into_values().collect()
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

    /// Applies captured local replay selectors without changing ranges or nonlocal addresses.
    ///
    /// # Errors
    /// Refuses explicit owner, profile or state selectors that conflict with this context.
    pub fn qualify_source(
        &self,
        source: &SourceAddress,
    ) -> Result<SourceAddress, SelectionUnavailable> {
        if source.namespace() != SourceNamespace::Local {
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
