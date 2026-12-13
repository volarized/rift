//! Compiler-selected declarations published with their complete candidate bindings.

use std::collections::{BTreeMap, BTreeSet};

use rift_protocol::{
    identity::{SourceAddress, SourceTarget},
    occurrence::{OccurrenceOwner, OccurrenceTarget, StoredOccurrence},
    producer::FactProducer,
    read::{EdgeDerivation, EdgeKind, EdgeProvider, ExactKind, TextRange},
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::{
    Batch, ByteRange, Category, CollectionError, CollectionInput, Coverage, Evidence,
    OBSERVATIONS_MAX, Observation,
};

/// One compiler-selected declaration or source-map anchor and its candidate target.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DeclarationBinding {
    /// Admitted source unit read by the compiler.
    pub unit: String,
    /// Exact declaration range reported by the compiler in that unit.
    pub range: ByteRange,
    /// Candidate selected by the compiler or build, including its resolver context.
    pub target: OccurrenceTarget,
}

/// One compiler-established generated or alias claim collected with its triggering category.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CompilerClaim {
    /// Collection category that establishes this claim.
    pub category: Category,
    /// Original provider evidence with exact candidate membership and callable scopes.
    pub occurrence: StoredOccurrence,
}

/// Established candidate membership for one selected compiler or stylesheet build.
///
/// The exporter supplies only declarations selected by that invocation. Candidate bindings
/// retain module graph, class loader, Maven artifact and classifier facts where applicable.
/// Runtime targets name the selected implementation; generated targets retain their fileless source.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CompilationBindings {
    /// Admitted source unit selected for this invocation.
    pub unit: String,
    /// Selected source file with its captured state selectors.
    pub source: SourceAddress,
    /// Analysis supplying the resolved compiler observations.
    pub provider: EdgeProvider,
    /// Nonzero revision of that analysis publication.
    pub provider_revision: u64,
    /// Compiler collector identity and implementation revision.
    pub producer: FactProducer,
    /// Established owning contributions indexed by their exact compiler ranges.
    pub owners: Vec<OccurrenceOwner>,
    /// Source declarations selected by the compiler invocation.
    pub declarations: Vec<DeclarationBinding>,
    /// Compiler-generated calls, exports and aliases established by this invocation.
    pub claims: Vec<CompilerClaim>,
}

type DeclarationKey = (String, u64, u64);

/// Indexed compiler selection reused for every batch of one selected source.
#[derive(Debug)]
pub struct CompilerPublication {
    compilation: CompilationBindings,
    declarations: BTreeMap<DeclarationKey, usize>,
    owners: BTreeMap<(u64, u64), usize>,
}

/// Candidate-bound occurrences and unresolved physical observations from one compiler batch.
#[derive(Debug, Serialize)]
pub struct CompilerOccurrenceBatch {
    /// Collection status reported by this compiler invocation.
    pub coverage: Coverage,
    /// Original compiler claims carrying complete candidate and callable identities.
    pub occurrences: Vec<StoredOccurrence>,
    /// Physical observations whose candidate or owner selection remains unestablished.
    pub unresolved: Vec<Observation>,
}

impl CompilerPublication {
    /// Indexes one compiler invocation without inferring membership from symbol addresses.
    ///
    /// # Errors
    /// Refuses excessive declarations, duplicate physical selections, or invalid source ownership.
    pub fn new(compilation: CompilationBindings) -> Result<Self, CollectionError> {
        let unit = rift_core::SourceUnitId::parse(&compilation.unit)
            .map_err(|error| invalid(error.to_string()))?;
        let source_matches = matches!(compilation.source.target(), SourceTarget::Path(path) if path == unit.key().as_str());
        if compilation.provider_revision == 0
            || !source_matches
            || compilation.source.range().is_some()
            || compilation.declarations.len() > OBSERVATIONS_MAX
            || compilation.owners.len() > OBSERVATIONS_MAX
            || compilation.claims.len() > OBSERVATIONS_MAX
        {
            return Err(invalid("invalid compilation bounds or source selection"));
        }
        let mut declarations = BTreeMap::new();
        for (index, declaration) in compilation.declarations.iter().enumerate() {
            rift_core::SourceUnitId::parse(&declaration.unit)
                .map_err(|error| invalid(error.to_string()))?;
            let range = declaration.range;
            if range.start >= range.end
                || declaration.target.candidate.binding.is_empty()
                || declarations
                    .insert((declaration.unit.clone(), range.start, range.end), index)
                    .is_some()
            {
                return Err(invalid(
                    "compiler declaration requires one exact candidate binding",
                ));
            }
        }
        let mut owners = BTreeMap::new();
        let mut contributions = BTreeMap::new();
        let mut targets = BTreeSet::new();
        for declaration in &compilation.declarations {
            targets.insert(target_key(&declaration.target));
        }
        for (index, owner) in compilation.owners.iter().enumerate() {
            if owner.candidate.binding.is_empty()
                || contributions
                    .insert(owner.source.to_string(), owner)
                    .is_some()
            {
                return Err(invalid(
                    "compiler contribution requires unique candidate ownership",
                ));
            }
            targets.insert(target_key(&OccurrenceTarget {
                candidate: owner.candidate.clone(),
                symbol: owner.symbol.clone(),
                source: Some(owner.source.clone()),
                scope: Some(owner.source.clone()),
            }));
            if matches!(owner.source.target(), SourceTarget::Key(_)) {
                continue;
            }
            let range = owner
                .source
                .range()
                .ok_or_else(|| invalid("compiler owner requires an exact source range"))?;
            if owner.source.without_range() != compilation.source
                || owners.insert((range.start, range.end), index).is_some()
            {
                return Err(invalid(
                    "compiler owner conflicts with its selected source or candidate",
                ));
            }
        }
        let mut keys = BTreeSet::new();
        for claim in &compilation.claims {
            let row = &claim.occurrence;
            if !row.has_valid_evidence()
                || row.derivation != EdgeDerivation::Resolution
                || row.provider != compilation.provider
                || row.provider_revision != compilation.provider_revision
                || row.producer.as_ref() != Some(&compilation.producer)
                || !targets.contains(&target_key(&row.target))
                || !keys.insert((row.source.to_string(), row.key.clone()))
                || row.owner.as_ref().is_none_or(|owner| {
                    contributions.get(&owner.source.to_string()).copied() != Some(owner)
                })
                || (matches!(row.source.target(), SourceTarget::Path(_))
                    && row.source.without_range() != compilation.source)
            {
                return Err(invalid(
                    "compiler claim conflicts with its selected contribution or target",
                ));
            }
        }
        Ok(Self {
            compilation,
            declarations,
            owners,
        })
    }

    /// Binds compiler ranges to selected candidates before publishing any resolved occurrence.
    ///
    /// A declaration without exact membership stays unresolved. Equal symbol names, overlapping
    /// declarations and the first candidate at an address cannot establish membership.
    ///
    /// # Errors
    /// Refuses invalid observations or candidate evidence before returning a publication batch.
    pub fn publish(
        &self,
        input: &mut CollectionInput<'_>,
        category: Category,
        batch: &Batch,
    ) -> Result<CompilerOccurrenceBatch, CollectionError> {
        if input.selected().unit().to_string() != self.compilation.unit {
            return Err(invalid("compilation belongs to another selected source"));
        }
        input.validate(batch)?;
        let mut result = CompilerOccurrenceBatch {
            coverage: batch.coverage,
            occurrences: Vec::new(),
            unresolved: Vec::new(),
        };
        for observation in &batch.observations {
            let Some(target) = self.target(observation) else {
                result.unresolved.push(observation.clone());
                continue;
            };
            let row = self.occurrence(category, observation, target)?;
            if !row.has_valid_evidence() {
                return Err(invalid("invalid compiler occurrence evidence"));
            }
            if result.occurrences.len() == OBSERVATIONS_MAX {
                return Err(invalid("compiler occurrence bound exceeded"));
            }
            result.occurrences.push(row);
        }
        for claim in &self.compilation.claims {
            if claim.category == category {
                if result.occurrences.len() == OBSERVATIONS_MAX {
                    return Err(invalid("compiler occurrence bound exceeded"));
                }
                result.occurrences.push(claim.occurrence.clone());
            }
        }
        Ok(result)
    }

    fn occurrence(
        &self,
        category: Category,
        observation: &Observation,
        target: &OccurrenceTarget,
    ) -> Result<StoredOccurrence, CollectionError> {
        let kind = match category {
            Category::Calls => EdgeKind::Calls,
            Category::References => EdgeKind::References,
            Category::Imports => EdgeKind::Imports,
        };
        let range = observation.occurrence;
        let source = self
            .compilation
            .source
            .with_range(TextRange {
                start: range.start,
                end: range.end,
            })
            .map_err(|error| invalid(error.to_string()))?;
        let owner = observation
            .enclosing
            .and_then(|range| self.owners.get(&(range.start, range.end)))
            .map(|index| self.compilation.owners[*index].clone());
        Ok(StoredOccurrence {
            source,
            key: observation.id.clone(),
            owner,
            target: target.clone(),
            kind: ExactKind(category.as_str().to_owned()),
            kinds: vec![kind],
            provider: self.compilation.provider,
            provider_revision: self.compilation.provider_revision,
            producer: Some(self.compilation.producer.clone()),
            derivation: EdgeDerivation::Resolution,
            confidence: None,
        })
    }

    fn target(&self, observation: &Observation) -> Option<&OccurrenceTarget> {
        if observation.evidence != Evidence::Resolution {
            return None;
        }
        let anchor = observation.target.as_ref()?;
        let index =
            self.declarations
                .get(&(anchor.unit.clone(), anchor.range.start, anchor.range.end))?;
        Some(&self.compilation.declarations[*index].target)
    }
}

type TargetKey = (
    rift_protocol::occurrence::OccurrenceCandidate,
    rift_protocol::identity::SymbolAddress,
    Option<String>,
    Option<String>,
);

fn target_key(target: &OccurrenceTarget) -> TargetKey {
    (
        target.candidate.clone(),
        target.symbol.clone(),
        target.source.as_ref().map(ToString::to_string),
        target.scope.as_ref().map(ToString::to_string),
    )
}

fn invalid(detail: impl Into<String>) -> CollectionError {
    CollectionError::Observation(detail.into())
}
