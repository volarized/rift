//! Canonical local uses of every kind from captured resolver rows, contribution edges and
//! admitted candidate members.

use std::collections::{BTreeMap, BTreeSet};

use rift_analysis::EnclosingDefinitions;
use rift_core::{ContributionReference, DeclarationBinding, ProviderId, SourceUnitId};
use rift_protocol::{
    context::LocalContext,
    identity::{SourceAddress, SourceNamespace, SourceTarget, SymbolAddress},
    index::StoredEdge,
    occurrence::{OccurrenceCandidate, OccurrenceOwner, OccurrenceTarget, StoredOccurrence},
    read::{EdgeDerivation, EdgeKind, EdgeProvider, ExactKind, TextRange, TraversalDirection},
    symbol_read::{SymbolCandidatesParams, SymbolUnavailableReason},
};
use rift_provider::{
    CandidateContribution, NormalizedTarget, OccurrencePublication, SymbolCandidateIdentity,
};

mod flows;
pub use flows::{AddressChoices, OccurrenceFlowEvidence};

type Coordinate = (SourceUnitId, u64, u64);
type Membership = (SymbolCandidateIdentity, ContributionReference);
type Owners = BTreeMap<SourceUnitId, EnclosingDefinitions<(u64, u64)>>;

impl crate::WorkspaceIndex {
    /// Located contribution edges from the resolved overlay and its visible base files.
    fn occurrence_edges(&self) -> Box<dyn Iterator<Item = &rift_provider::NormalizedEdge> + '_> {
        let own = self
            .resolved_edges()
            .map_or_else(|| self.normalized_graph(), |semantics| semantics.graph());
        let resolved = self.resolved_edges().is_some();
        let own = own.edges().iter().filter(move |edge| {
            !resolved
                || edge.occurrence().is_some_and(|source| {
                    self.invalidated()
                        .is_some_and(|paths| paths.contains(source.unit().key().as_str()))
                })
        });
        let base = self.base().into_iter().flat_map(move |base| {
            base.index().occurrence_edges().filter(move |edge| {
                !edge.occurrence().is_some_and(|source| {
                    self.invalidated()
                        .is_some_and(|paths| paths.contains(source.unit().key().as_str()))
                })
            })
        });
        Box::new(own.chain(base))
    }

    /// The candidate memberships selected by this request.
    fn selected_members(
        &self,
        context: &LocalContext,
        request: &SymbolCandidatesParams,
    ) -> Result<BTreeSet<Membership>, SymbolUnavailableReason> {
        Ok(self
            .symbol_candidates(request)
            .map_err(|_| SymbolUnavailableReason::ReadFailed)?
            .in_local_context(context)
            .map_err(|_| SymbolUnavailableReason::Selection)?
            .selected_contributions(request)?
            .into_iter()
            .map(membership)
            .collect())
    }

    /// Every captured static use and contribution edge of this snapshot as candidate-bound
    /// records, in one pass per captured language whose static analysis resolves uses. Each
    /// use is recorded by the language whose members it binds; a use that establishes no
    /// target has no record.
    ///
    /// # Errors
    /// Refuses missing candidate metadata, a context of another owner, and a context that
    /// admits no member of a captured language, which the log names.
    pub fn occurrence_records(
        &self,
        context: &LocalContext,
    ) -> Result<Vec<StoredOccurrence>, SymbolUnavailableReason> {
        accept_owner(self.namespace(), context)?;
        let syntax = ProviderId::new(rift_syntax::SYNTAX_PROVIDER_ID)
            .map_err(|_| SymbolUnavailableReason::CorruptPublication)?;
        let Some(provider) = self.normalized_graph().publications().provider(&syntax) else {
            return Ok(Vec::new());
        };
        let revision = provider.revision().get();
        let mut languages = BTreeMap::new();
        for file in self.files() {
            let language = Self::occurrence_language(file.syntax().language());
            if produces_calls(&language) {
                languages.insert(language.identity_segment(), language);
            }
        }
        let mut records = Vec::new();
        for language in languages.into_values() {
            let members = self.record_members(&language, context)?;
            let mut repeats = BTreeMap::new();
            for row in self.static_uses() {
                let mut found = members.static_use(&row, context)?;
                number_use(&mut found, row.kind, &mut repeats);
                if found.binds_member() {
                    records.extend(members.records(&found, revision));
                }
            }
            for edge in self.occurrence_edges() {
                if let Some(found) = members.edge_use(edge, &syntax, context)?
                    && found.binds_member()
                {
                    records.extend(members.records(&found, revision));
                }
            }
        }
        Ok(records)
    }

    /// Records of the language engine and server `claims`, one list per claim in order. A
    /// static claim, a claim outside the local workspace and a claim that names no admitted
    /// member keep an empty list.
    ///
    /// # Errors
    /// Refuses a context of another workspace, unreadable candidate metadata, and a context
    /// that admits no member of a claimed language, which the log names.
    pub fn claim_records(
        &self,
        context: &LocalContext,
        claims: &[StoredEdge],
    ) -> Result<Vec<Vec<StoredOccurrence>>, SymbolUnavailableReason> {
        accept_owner(self.namespace(), context)?;
        let syntax = ProviderId::new(rift_syntax::SYNTAX_PROVIDER_ID)
            .map_err(|_| SymbolUnavailableReason::CorruptPublication)?;
        let Some(provider) = self.normalized_graph().publications().provider(&syntax) else {
            return Ok(vec![Vec::new(); claims.len()]);
        };
        let revision = provider.revision().get();
        let mut languages = BTreeMap::new();
        let mut records = Vec::with_capacity(claims.len());
        for row in claims {
            let local = row
                .occurrence
                .as_ref()
                .and_then(|span| span_coordinate(span, context))
                .is_some_and(|(unit, ..)| project_unit(&unit));
            if row.provider == EdgeProvider::Static || !local {
                records.push(Vec::new());
                continue;
            }
            let language = Self::occurrence_language(&row.from.language());
            let language = &language.name;
            if !languages.contains_key(language) {
                languages.insert(
                    language.clone(),
                    self.record_members(&Self::occurrence_language(&row.from.language()), context)?,
                );
            }
            let found = languages[language].claim_use(row, context)?;
            records.push(
                found
                    .filter(Use::binds_member)
                    .map(|found| languages[language].records(&found, revision))
                    .unwrap_or_default(),
            );
        }
        Ok(records)
    }

    /// The members of `language` a whole-workspace record read binds uses through.
    fn record_members(
        &self,
        language: &rift_protocol::read::Language,
        context: &LocalContext,
    ) -> Result<OccurrenceMembers, SymbolUnavailableReason> {
        let mut members =
            OccurrenceMembers::new(self, language, context).inspect_err(|reason| {
                let reason = format!("{reason:?}");
                rift_tracing::warn!(
                    component = "index",
                    operation = "read.occurrences",
                    language = %language.identity_segment(),
                    reason = %reason,
                    "the candidates of this language are unavailable, so the read is refused"
                );
            })?;
        // A local declaration is the target of its own uses here, where a candidate read
        // reaches it through its callable.
        members.locals.clear();
        Ok(members)
    }

    /// Publishes the captured static uses, contribution edges and `claims` of language engines
    /// and servers, of every kind, adjacent to the candidates `request` selects, in `directions`: uses their contributions own and uses
    /// that reach them, with their exact admitted candidate membership. Each record is keyed by
    /// its authored range, so claims of other providers for the same use compare with it. A
    /// read derives the publication from the analysis rows of its snapshot, so an edit costs no
    /// publication work until a read.
    ///
    /// # Errors
    /// Refuses missing candidate metadata, invalid context or selection.
    pub fn occurrence_publication(
        &self,
        context: &LocalContext,
        request: &SymbolCandidatesParams,
        directions: &[TraversalDirection],
        claims: &super::ProviderClaims,
    ) -> Result<OccurrencePublication, SymbolUnavailableReason> {
        accept_language(&request.fqdn)?;
        let members = OccurrenceMembers::new(self, &request.fqdn.language(), context)?;
        let syntax = ProviderId::new(rift_syntax::SYNTAX_PROVIDER_ID)
            .map_err(|_| SymbolUnavailableReason::CorruptPublication)?;
        let selected = self.selected_members(context, request)?;
        let provider = self
            .normalized_graph()
            .publications()
            .provider(&syntax)
            .ok_or(SymbolUnavailableReason::NoResultsFound)?;
        accept_owner(self.namespace(), context)?;
        let revision = provider.revision().get();
        let mut uses = Vec::new();
        let mut repeats = BTreeMap::new();
        for row in self.static_uses() {
            let mut found = members.static_use(&row, context)?;
            number_use(&mut found, row.kind, &mut repeats);
            uses.push(found);
        }
        for edge in self.occurrence_edges() {
            uses.extend(members.edge_use(edge, &syntax, context)?);
        }
        for row in claims
            .rows
            .iter()
            .filter(|row| row.provider != EdgeProvider::Static)
        {
            uses.extend(members.claim_use(row, context)?);
        }
        let mut publication = Publication {
            members: &members,
            selected,
            outgoing: directions.contains(&TraversalDirection::Out),
            incoming: directions.contains(&TraversalDirection::In),
            revision,
            records: Vec::new(),
            reached: BTreeMap::new(),
            contested: None,
            complete: calls_complete(self)?,
        };
        for pass in 0..2 {
            if pass == 1 {
                if publication.reached.is_empty() {
                    break;
                }
                publication.contested = Some(std::mem::take(&mut publication.reached));
            }
            for found in &uses {
                publication.add(found)?;
            }
        }
        let mut coverage = claims.coverage.clone();
        coverage.insert(EdgeProvider::Static, publication.complete);
        OccurrencePublication::new(
            publication.records,
            coverage,
            context.clone(),
            self.occurrence_evidence()?,
        )
    }
}

/// Admitted candidate members of one language in one read context: by coordinate, enclosing
/// scope, logical owner and provider member. Publication and flow evidence bind every use
/// through the same members.
pub(crate) struct OccurrenceMembers {
    contributions: Vec<CandidateContribution>,
    coordinates: Vec<Coordinate>,
    members: BTreeMap<Coordinate, Vec<usize>>,
    scopes: Owners,
    by_owner: BTreeMap<SymbolAddress, Vec<usize>>,
    by_reference: BTreeMap<ContributionReference, Vec<usize>>,
    locals: BTreeMap<Coordinate, Coordinate>,
}

/// One use before its endpoints are bound to records: where it is, what it relates, and the
/// member positions that own it and that it reaches.
pub(crate) struct Use {
    source: SourceAddress,
    unit: Coordinate,
    key: String,
    callee: Option<rift_syntax::ByteRange>,
    kind: ExactKind,
    kinds: Vec<EdgeKind>,
    derivation: EdgeDerivation,
    confidence: Option<f64>,
    producer: Option<rift_protocol::producer::FactProducer>,
    provider: EdgeProvider,
    owners: Vec<usize>,
    targets: Vec<(usize, Option<SourceAddress>)>,
    /// The package, runtime or file module symbol reached when the snapshot holds no member
    /// of it.
    unresolved: Option<(
        SymbolAddress,
        Option<rift_protocol::identity::SymbolAddressNamespace>,
    )>,
    revision: Option<rift_protocol::revision::Revision>,
}

impl Use {
    /// Whether a member of the language this use was read under owns it or is its target.
    fn binds_member(&self) -> bool {
        !self.owners.is_empty() || !self.targets.is_empty()
    }
}

impl OccurrenceMembers {
    /// Reads the contributions of `language` admitted in `context` that have a local file
    /// coordinate, and its file modules.
    ///
    /// # Errors
    /// Refuses unreadable candidate metadata and a context that selects no admitted members.
    pub(crate) fn new(
        index: &crate::WorkspaceIndex,
        language: &rift_protocol::read::Language,
        context: &LocalContext,
    ) -> Result<Self, SymbolUnavailableReason> {
        let catalog = index
            .occurrence_candidates(
                rift_syntax::ShippedLanguage::of(language)
                    .ok_or(SymbolUnavailableReason::NoResultsFound)?,
            )
            .map_err(|_| SymbolUnavailableReason::ReadFailed)?
            .in_local_context(context)
            .map_err(|_| SymbolUnavailableReason::Selection)?;
        let mut contributions = Vec::new();
        let mut coordinates = Vec::new();
        for contribution in catalog.contributions() {
            if let Some(coordinate) = local_coordinate(&contribution.source().uri)? {
                contributions.push(contribution.clone());
                coordinates.push(coordinate);
            }
        }
        let mut members = BTreeMap::<Coordinate, Vec<usize>>::new();
        let mut by_owner = BTreeMap::<SymbolAddress, Vec<usize>>::new();
        let mut by_reference = BTreeMap::<ContributionReference, Vec<usize>>::new();
        for (position, contribution) in contributions.iter().enumerate() {
            members
                .entry(coordinates[position].clone())
                .or_default()
                .push(position);
            by_owner
                .entry(contribution.identity().owner().clone())
                .or_default()
                .push(position);
            by_reference
                .entry(contribution.member().clone())
                .or_default()
                .push(position);
        }
        let scopes = owner_scopes(members.keys());
        let mut spans = members.keys().collect::<Vec<_>>();
        spans.sort_by_key(|(unit, start, end)| (unit, start, std::cmp::Reverse(end)));
        let mut locals = BTreeMap::new();
        let mut open = Vec::<&Coordinate>::new();
        for span in spans {
            let (unit, start, end) = span;
            while open
                .last()
                .is_some_and(|(other, _, to)| other != unit || to < end)
            {
                open.pop();
            }
            if let Some(&parent) = open.last()
                && parent != span
                && *start >= parent.1
                && (locals.contains_key(parent)
                    || members[parent].iter().any(|i| {
                        contributions[*i]
                            .source_kinds()
                            .contains(&rift_protocol::read::SymbolKind::Callable)
                    }))
            {
                locals.insert(
                    span.clone(),
                    locals
                        .get(parent)
                        .cloned()
                        .unwrap_or_else(|| parent.clone()),
                );
            }
            open.push(span);
        }
        Self {
            contributions,
            coordinates,
            members,
            scopes,
            by_owner,
            by_reference,
            locals,
        }
        .with_modules(index, language, context)
    }

    /// Adds the file modules of `language` as members a use names as owner or target. A
    /// module encloses nothing, so no coordinate reaches it.
    fn with_modules(
        mut self,
        index: &crate::WorkspaceIndex,
        language: &rift_protocol::read::Language,
        context: &LocalContext,
    ) -> Result<Self, SymbolUnavailableReason> {
        let modules = index
            .module_candidates(&language.name)
            .map_err(|_| SymbolUnavailableReason::ReadFailed)?
            .in_local_context(context)
            .map_err(|_| SymbolUnavailableReason::Selection)?;
        for contribution in modules.contributions() {
            let Some(coordinate) = local_coordinate(&contribution.source().uri)? else {
                continue;
            };
            let position = self.contributions.len();
            self.by_owner
                .entry(contribution.identity().owner().clone())
                .or_default()
                .push(position);
            self.by_reference
                .entry(contribution.member().clone())
                .or_default()
                .push(position);
            self.contributions.push(contribution.clone());
            self.coordinates.push(coordinate);
        }
        Ok(self)
    }

    pub(crate) fn contributions(&self) -> &[CandidateContribution] {
        &self.contributions
    }

    /// Positions of the contributions at exactly `coordinate`.
    pub(crate) fn at(&self, coordinate: &Coordinate) -> &[usize] {
        self.members.get(coordinate).map_or(&[], Vec::as_slice)
    }

    /// Positions of the contributions whose candidate owner is `fqdn`.
    pub(crate) fn owned_by(&self, fqdn: &SymbolAddress) -> &[usize] {
        self.by_owner.get(fqdn).map_or(&[], Vec::as_slice)
    }

    /// Positions of the innermost contributions that hold `coordinate`.
    pub(crate) fn owning(&self, (unit, start, end): &Coordinate) -> &[usize] {
        self.scopes
            .get(unit)
            .and_then(|scopes| scopes.resolve(*start, *end))
            .and_then(|&(start, end)| self.members.get(&(unit.clone(), start, end)))
            .map_or(&[], Vec::as_slice)
    }

    /// Positions of the owner a relation names: the ones enclosing `at` when any do, else its
    /// contributions in the unit of `at`, else all of them. A Rust module file names its module,
    /// whose contribution is the `mod` declaration in the parent file.
    fn named(&self, owner: &SymbolAddress, (unit, start, end): &Coordinate) -> Vec<usize> {
        let named = self.owned_by(owner);
        let local = named
            .iter()
            .filter(|position| &self.coordinates[**position].0 == unit)
            .copied()
            .collect::<Vec<_>>();
        if local.is_empty() {
            return named.to_vec();
        }
        let enclosing = local
            .iter()
            .filter(|position| {
                let (_, from, to) = &self.coordinates[**position];
                from <= start && end <= to
            })
            .copied()
            .collect::<Vec<_>>();
        if enclosing.is_empty() {
            local
        } else {
            enclosing
        }
    }

    /// The `owners` declared in `module` or an inline module of it, every one of them for a
    /// use that states no module. A source several crates or module paths reach has one
    /// member per placement at each declaration, and the nearest module below `module`
    /// holds the one of the placement the use was resolved in.
    fn placed(&self, owners: &[usize], module: Option<&SymbolAddress>) -> Vec<usize> {
        let Some(module) = module else {
            return owners.to_vec();
        };
        let base = module.path();
        let depth = |position: &usize| {
            let owner = self.contributions[*position].identity().owner();
            let path = owner.path();
            (owner.language() == module.language() && path.module().starts_with(base.module()))
                .then(|| path.module().len())
        };
        let nearest = owners.iter().filter_map(depth).min();
        owners
            .iter()
            .filter(|position| nearest.is_some() && depth(position) == nearest)
            .copied()
            .collect()
    }

    /// The use of one captured static row.
    fn static_use(
        &self,
        row: &rift_analysis::StaticUse<'_>,
        context: &LocalContext,
    ) -> Result<Use, SymbolUnavailableReason> {
        let unit = coordinate(row.source);
        let owners = match row.owner {
            Some(owner) => self.named(owner, &unit),
            None => self.placed(self.owning(&unit), row.owner_module),
        };
        let range = row.callee.unwrap_or_else(|| rift_syntax::ByteRange {
            start: row.source.range().start(),
            end: row.source.range().end(),
        });
        let target = row.target_source.map(coordinate);
        let targets = self.normalized_targets(&row.target, target.as_ref(), context)?;
        Ok(Use {
            source: local_source(&unit, context)?,
            unit,
            key: format!("{}-{}", range.start, range.end),
            callee: row.callee,
            kind: ExactKind(row.kind.as_ref().to_owned()),
            kinds: vec![row.kind],
            derivation: row.derivation,
            confidence: None,
            producer: None,
            provider: EdgeProvider::Static,
            owners,
            revision: row.target_revision.cloned(),
            unresolved: unresolved(
                &row.target,
                &targets,
                row.target_owner
                    .map(rift_protocol::identity::SymbolNamespace::address_namespace)
                    .as_ref(),
            ),
            targets,
        })
    }

    /// The use of one published contribution edge, or `None` for an edge without a located use.
    fn edge_use(
        &self,
        edge: &rift_provider::NormalizedEdge,
        syntax: &ProviderId,
        context: &LocalContext,
    ) -> Result<Option<Use>, SymbolUnavailableReason> {
        let (Some(occurrence), Some(derivation)) = (edge.occurrence(), edge.derivation()) else {
            return Ok(None);
        };
        let reference = edge.source().reference();
        let unit = coordinate(occurrence);
        let target = edge.target_source().map(coordinate);
        let targets = self.normalized_targets(edge.target(), target.as_ref(), context)?;
        let kind = rift_analysis::edge_kind(edge.kind());
        Ok(Some(Use {
            source: local_source(&unit, context)?,
            key: format!("{}-{}", unit.1, unit.2),
            unit,
            callee: None,
            kind: ExactKind(kind.as_ref().to_owned()),
            kinds: vec![kind],
            derivation,
            confidence: None,
            producer: None,
            provider: if reference.provider() == syntax {
                EdgeProvider::Static
            } else {
                EdgeProvider::Engine
            },
            owners: self
                .by_reference
                .get(reference)
                .cloned()
                .unwrap_or_default(),
            revision: None,
            unresolved: unresolved(edge.target(), &targets, None),
            targets,
        }))
    }

    /// The use of one language engine or server claim at its physical occurrence, keyed by its
    /// authored range like the static claims of the same site. A claim outside the local
    /// workspace or without an occurrence establishes no local use.
    pub(crate) fn claim_use(
        &self,
        row: &StoredEdge,
        context: &LocalContext,
    ) -> Result<Option<Use>, SymbolUnavailableReason> {
        let Some(unit) = row
            .occurrence
            .as_ref()
            .and_then(|span| span_coordinate(span, context))
        else {
            return Ok(None);
        };
        let mut owners = self.named(&row.from, &unit);
        if owners.is_empty() {
            owners = self.owning(&unit).to_vec();
        }
        let target = match row.target_source.as_ref() {
            Some(source) if source.unit.namespace() == SourceNamespace::Local => Some(
                span_coordinate(source, context)
                    .ok_or(SymbolUnavailableReason::CorruptPublication)?,
            ),
            _ => None,
        };
        let target_owner = row
            .target_revision
            .as_ref()
            .and_then(rift_protocol::revision::Revision::owner)
            .or_else(|| {
                row.target_source.as_ref().and_then(|span| {
                    SourceUnitId::parse(span.unit.as_str())
                        .ok()?
                        .source_owner()
                        .cloned()
                })
            });
        let targets = self.normalized_targets(
            &NormalizedTarget::Symbol(row.to.clone()),
            target.as_ref(),
            context,
        )?;
        Ok(Some(Use {
            source: local_source(&unit, context)?,
            key: format!("{}-{}", unit.1, unit.2),
            unit,
            callee: None,
            kind: row.kind.clone(),
            kinds: row.kinds.clone(),
            derivation: row.derivation,
            confidence: row.confidence,
            producer: row.producer.clone(),
            provider: row.provider,
            owners,
            revision: row.target_revision.clone(),
            unresolved: unresolved(
                &NormalizedTarget::Symbol(row.to.clone()),
                &targets,
                target_owner.as_ref(),
            ),
            targets,
        }))
    }

    /// Units of the contributions `target` names.
    pub(crate) fn target_units(&self, target: &NormalizedTarget) -> BTreeSet<&SourceUnitId> {
        match target {
            NormalizedTarget::Symbol(owner) => self.by_owner.get(owner),
            NormalizedTarget::Contribution(reference) => self.by_reference.get(reference),
        }
        .into_iter()
        .flatten()
        .map(|position| &self.coordinates[*position].0)
        .collect()
    }

    /// Candidate owners of the target and the local scope through which it is reached.
    fn normalized_targets(
        &self,
        target: &NormalizedTarget,
        source: Option<&Coordinate>,
        context: &LocalContext,
    ) -> Result<Vec<(usize, Option<SourceAddress>)>, SymbolUnavailableReason> {
        let matches = |position: &&usize| match target {
            NormalizedTarget::Symbol(owner) => {
                self.contributions[**position].identity().owner() == owner
            }
            NormalizedTarget::Contribution(reference) => {
                self.contributions[**position].member() == reference
            }
        };
        let found = match source {
            Some(source) => self
                .at(source)
                .iter()
                .filter(matches)
                .copied()
                .collect::<Vec<_>>(),
            None => match target {
                NormalizedTarget::Symbol(owner) => self.by_owner.get(owner),
                NormalizedTarget::Contribution(reference) => self.by_reference.get(reference),
            }
            .cloned()
            .unwrap_or_default(),
        };
        let mut targets = Vec::new();
        let own = |coordinate: &Coordinate,
                   scope: &Coordinate|
         -> Result<Vec<_>, SymbolUnavailableReason> {
            let owner = self.locals.get(coordinate).unwrap_or(coordinate);
            let scope = Some(local_source(scope, context)?);
            Ok(self
                .at(owner)
                .iter()
                .map(|position| (*position, scope.clone()))
                .collect())
        };
        if found.is_empty() {
            if let Some(source) = source {
                for position in self.owning(source) {
                    targets.extend(own(&self.coordinates[*position], source)?);
                }
            }
        } else {
            for position in found {
                let coordinate = &self.coordinates[position];
                if self.locals.contains_key(coordinate) {
                    targets.extend(own(coordinate, coordinate)?);
                } else {
                    targets.push((position, None));
                }
            }
        }
        Ok(targets.into_iter().fold(Vec::new(), |mut kept, target| {
            if !kept.contains(&target) {
                kept.push(target);
            }
            kept
        }))
    }

    /// The candidate-bound records of `found`: one per target and owner. Empty when the use
    /// establishes no target.
    pub(crate) fn records(&self, found: &Use, provider_revision: u64) -> Vec<StoredOccurrence> {
        // Equal source spans can have independent candidates. Keep every admitted owner.
        let owners = if found.owners.is_empty() {
            vec![None]
        } else {
            found
                .owners
                .iter()
                .map(|position| Some(OccurrenceOwner::from(&self.contributions[*position])))
                .collect()
        };
        let members = found.targets.iter().map(|(target, scope)| {
            let target = &self.contributions[*target];
            Some(OccurrenceTarget {
                revision: None,
                candidate: OccurrenceCandidate::from(target.identity()),
                symbol: target.address().clone(),
                source: Some(target.source().uri.clone()),
                scope: scope.clone(),
            })
        });
        // The snapshot selects no release publication and holds no file of the module, so
        // the target names no source.
        let unresolved = found.unresolved.as_ref().map(|(symbol, owner)| {
            let candidate = if owner
                .as_ref()
                .is_none_or(rift_protocol::identity::SymbolNamespace::is_local)
            {
                OccurrenceCandidate::from(&crate::workspace::module_identity(symbol).ok()?)
            } else {
                rift_provider::release_candidate(symbol).ok()?
            };
            Some(OccurrenceTarget {
                revision: found.revision.clone(),
                candidate,
                symbol: symbol.clone(),
                source: None,
                scope: None,
            })
        });
        let mut records = Vec::new();
        for target in members.chain(unresolved).flatten() {
            for owner in &owners {
                records.push(StoredOccurrence {
                    source: found.source.clone(),
                    key: found.key.clone(),
                    owner: owner.clone(),
                    target: target.clone(),
                    kind: found.kind.clone(),
                    kinds: found.kinds.clone(),
                    provider: found.provider,
                    provider_revision,
                    producer: found.producer.clone(),
                    derivation: found.derivation,
                    confidence: found.confidence,
                });
            }
        }
        records
    }
}

/// Claims of the selected memberships and every competing claim at an incoming use.
struct Publication<'a> {
    members: &'a OccurrenceMembers,
    selected: BTreeSet<Membership>,
    outgoing: bool,
    incoming: bool,
    revision: u64,
    records: Vec<StoredOccurrence>,
    reached: BTreeMap<SourceUnitId, BTreeSet<String>>,
    contested: Option<BTreeMap<SourceUnitId, BTreeSet<String>>>,
    complete: bool,
}

impl Publication<'_> {
    fn add(&mut self, found: &Use) -> Result<(), SymbolUnavailableReason> {
        if self.contested.as_ref().is_some_and(|keys| {
            !keys
                .get(&found.unit.0)
                .is_some_and(|keys| keys.contains(&found.key))
        }) {
            return Ok(());
        }
        let selected = |position: &usize| {
            self.selected
                .contains(&membership(&self.members.contributions[*position]))
        };
        let leaves = self.outgoing && found.owners.iter().any(selected);
        let reaches = self.incoming && found.targets.iter().any(|(position, _)| selected(position));
        let competing = self.contested.is_some();
        if competing == (leaves || reaches) {
            return Ok(());
        }
        if reaches {
            self.reached
                .entry(found.unit.0.clone())
                .or_default()
                .insert(found.key.clone());
        }
        if found.provider == EdgeProvider::Static && !competing {
            self.complete &= !found.targets.is_empty() || found.unresolved.is_some();
        }
        for record in self.members.records(found, self.revision) {
            if !reaches
                && !competing
                && record.owner.as_ref().is_some_and(|owner| {
                    !found.owners.iter().any(|position| {
                        selected(position)
                            && OccurrenceOwner::from(&self.members.contributions[*position])
                                == *owner
                    })
                })
            {
                continue;
            }
            self.records.extend(ranges(record, found.callee)?);
        }
        Ok(())
    }
}

/// The package, runtime or file module symbol `target` names when no member in `targets`
/// holds it.
fn unresolved(
    target: &NormalizedTarget,
    targets: &[(usize, Option<SourceAddress>)],
    owner: Option<&rift_protocol::identity::SymbolAddressNamespace>,
) -> Option<(
    SymbolAddress,
    Option<rift_protocol::identity::SymbolAddressNamespace>,
)> {
    let NormalizedTarget::Symbol(symbol) = target else {
        return None;
    };
    let release = owner.is_some_and(|owner| {
        matches!(
            owner,
            rift_protocol::identity::SymbolNamespace::Package { .. }
                | rift_protocol::identity::SymbolNamespace::Runtime { .. }
        )
    });
    let module = !release && symbol.path().declarations().is_empty();
    (targets.is_empty() && (release || module)).then(|| (symbol.clone(), owner.cloned()))
}

fn membership(member: &CandidateContribution) -> Membership {
    (member.identity().clone(), member.member().clone())
}

/// Distinguishes repeated expansions of the same expression and kind.
fn number_use(
    found: &mut Use,
    kind: EdgeKind,
    repeats: &mut BTreeMap<(Coordinate, String, EdgeKind), usize>,
) {
    let repeat = repeats
        .entry((found.unit.clone(), found.key.clone(), kind))
        .or_default();
    if *repeat > 0 {
        found.key = format!("{}#{repeat}", found.key);
    }
    *repeat += 1;
}

/// The coordinate of a span in a workspace unit, absent for another source.
fn span_coordinate(
    span: &rift_protocol::read::SourceUnitSpan,
    context: &LocalContext,
) -> Option<Coordinate> {
    context.accept_source(&span.unit).ok()?;
    let source = span.unit.with_range(span.range.clone()).ok()?;
    local_coordinate(&source).ok().flatten()
}

fn coordinate(binding: &DeclarationBinding) -> Coordinate {
    (
        binding.unit().clone(),
        binding.range().start(),
        binding.range().end(),
    )
}

/// The local file coordinate of a contribution address; `None` for a fileless origin.
pub(crate) fn local_coordinate(
    source: &SourceAddress,
) -> Result<Option<Coordinate>, SymbolUnavailableReason> {
    let (SourceNamespace::Local, SourceTarget::Path(path), Some(range)) =
        (source.namespace(), source.target(), source.range())
    else {
        return Ok(None);
    };
    let path = rift_core::ProjectPath::new(path)
        .map_err(|_| SymbolUnavailableReason::CorruptPublication)?;
    let unit = SourceUnitId::for_project(&path)
        .map_err(|_| SymbolUnavailableReason::CorruptPublication)?;
    Ok(Some((unit, range.start, range.end)))
}

fn owner_scopes<'a>(coordinates: impl Iterator<Item = &'a Coordinate>) -> Owners {
    let mut units = BTreeMap::<_, Vec<_>>::new();
    for (unit, start, end) in coordinates {
        units
            .entry(unit.clone())
            .or_default()
            .push((*start, *end, (*start, *end)));
    }
    units
        .into_iter()
        .map(|(unit, spans)| (unit, EnclosingDefinitions::new(spans)))
        .collect()
}

/// Whether `unit` is a file of the local project.
fn project_unit(unit: &SourceUnitId) -> bool {
    rift_core::ProjectPath::new(unit.key().as_str())
        .and_then(|path| SourceUnitId::for_project(&path))
        .ok()
        .as_ref()
        == Some(unit)
}

fn local_source(
    (unit, start, end): &Coordinate,
    context: &LocalContext,
) -> Result<SourceAddress, SymbolUnavailableReason> {
    if !project_unit(unit) {
        return Err(SymbolUnavailableReason::NoResultsFound);
    }
    let source = SourceAddress::builder(
        SourceNamespace::Local,
        SourceTarget::Path(unit.key().as_str().to_owned()),
    )
    .range(TextRange {
        start: *start,
        end: *end,
    })
    .build()
    .map_err(|_| SymbolUnavailableReason::CorruptPublication)?;
    context
        .qualify_source(&source)
        .map_err(|_| SymbolUnavailableReason::Selection)
}

/// Refuses an address whose language emits no static calls, logging the gap for operators.
fn accept_language(
    address: &rift_protocol::identity::SymbolAddress,
) -> Result<(), SymbolUnavailableReason> {
    if produces_calls(&address.language()) {
        return Ok(());
    }
    rift_tracing::warn!(
        component = "index",
        operation = "read.edges",
        symbol = %address,
        "static analysis of this language emits no call occurrences"
    );
    Err(SymbolUnavailableReason::NoResultsFound)
}

/// Whether static analysis of `language` emits call evidence and forms public addresses for
/// its symbols.
fn produces_calls(language: &rift_protocol::read::Language) -> bool {
    use rift_syntax::ShippedLanguage;
    ShippedLanguage::of(language).is_some_and(|shipped| {
        matches!(
            shipped,
            ShippedLanguage::Rust
                | ShippedLanguage::JavaScript
                | ShippedLanguage::TypeScript
                | ShippedLanguage::TypeScriptTsx
                | ShippedLanguage::Python
                | ShippedLanguage::Java
                | ShippedLanguage::Kotlin
        )
    })
}

/// Whether static call evidence covers every language that produces calls. Data and markup
/// files hold no calls, so they neither prove nor deny coverage.
fn calls_complete(index: &crate::WorkspaceIndex) -> Result<bool, SymbolUnavailableReason> {
    let mut complete = index.file_count() > 0;
    let mut languages = BTreeSet::new();
    for file in index.files() {
        let language = file.syntax().language();
        if !produces_calls(language) || !languages.insert(language.identity_segment()) {
            continue;
        }
        complete &= index.static_call_evidence_complete(file.path())
            && index
                .identity_coverage_complete(file.syntax().language())
                .map_err(|_| SymbolUnavailableReason::ReadFailed)?;
    }
    Ok(complete)
}

fn accept_owner(
    owner: &rift_protocol::identity::SymbolNamespace,
    context: &LocalContext,
) -> Result<(), SymbolUnavailableReason> {
    use rift_protocol::identity::SymbolNamespace;
    let (project, profile) = match owner {
        SymbolNamespace::Local => (None, None),
        SymbolNamespace::NamedLocal { name } => (Some(name.as_str()), None),
        SymbolNamespace::ProfileLocal { name } => (None, Some(name.as_str())),
        SymbolNamespace::NamedProfileLocal { project, name } => {
            (Some(project.as_str()), Some(name.as_str()))
        }
        _ => return Err(SymbolUnavailableReason::Selection),
    };
    if project.is_some_and(|project| context.source().selector("project") != Some(project))
        || context.source().selector("profile") != profile
    {
        return Err(SymbolUnavailableReason::Selection);
    }
    Ok(())
}

fn ranges(
    row: StoredOccurrence,
    callee: Option<rift_syntax::ByteRange>,
) -> Result<Vec<StoredOccurrence>, SymbolUnavailableReason> {
    let Some(callee) = callee else {
        return Ok(vec![row]);
    };
    let range = TextRange {
        start: callee.start,
        end: callee.end,
    };
    if row.source.range() == Some(&range) {
        return Ok(vec![row]);
    }
    let token = StoredOccurrence {
        source: row
            .source
            .with_range(range)
            .map_err(|_| SymbolUnavailableReason::CorruptPublication)?,
        ..row.clone()
    };
    Ok(vec![row, token])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shared_flow_overlay() -> (crate::WorkspaceIndex, [tempfile::TempDir; 2]) {
        let main = tempfile::tempdir().expect("main");
        let agent = tempfile::tempdir().expect("agent-a");
        std::fs::write(
            main.path().join("flow.mjs"),
            "export function entry() { middle(); }\nfunction middle() { finish(); }\nfunction finish() {}\n",
        )
        .expect("shared source");
        std::fs::write(main.path().join("changed.mjs"), "export const value = 1;\n")
            .expect("main source");
        std::fs::write(
            agent.path().join("changed.mjs"),
            "export const value = 2;\n",
        )
        .expect("worktree source");
        let build = |root: &std::path::Path| {
            crate::WorkspaceIndex::build(
                root,
                crate::WorkspaceIndexLimits::default(),
                &rift_core::SourceVisibility::default(),
                &rift_core::TextFileInclusion::default(),
            )
            .expect("index")
        };
        let index = build(agent.path())
            .over(
                crate::WorkspaceBase::new(Some(7), std::sync::Arc::new(build(main.path()))),
                BTreeSet::new(),
            )
            .resolve_edges()
            .expect("overlay edges");
        (index, [main, agent])
    }

    #[test]
    fn shared_edges_and_source_flow_endpoints_read_the_base() {
        use rift_provider::traversal::{self, FlowEnd, FlowFilter, FlowWalkLimits};

        let (index, _roots) = shared_flow_overlay();
        assert!(index.takes_from_base(&rift_core::ProjectPath::new("flow.mjs").expect("path")));
        let context = LocalContext::capture(
            SourceAddress::parse(
                "rift://source?namespace=local&project=local&worktree=local&path=flow.mjs",
            )
            .expect("source"),
            rift_protocol::context::ResolverInputs::new(Vec::new()).expect("inputs"),
        )
        .expect("context");
        let selected = |name| {
            let request: SymbolCandidatesParams = serde_json::from_value(serde_json::json!({
                "fqdn": format!("rift://symbol/javascript/flow#{name}")
            }))
            .expect("request");
            let catalog = index
                .symbol_candidates(&request)
                .expect("catalog")
                .in_local_context(&context)
                .expect("contextual catalog");
            let source = catalog
                .contributions()
                .next()
                .expect("source")
                .source()
                .uri
                .clone();
            (request, source)
        };
        let (entry, from) = selected("entry");
        let (_, to) = selected("finish");
        let publication = index
            .occurrence_publication(
                &context,
                &entry,
                &[TraversalDirection::Out],
                &crate::ProviderClaims::default(),
            )
            .expect("publication");
        let edges = index
            .occurrence_read(
                &publication,
                &context,
                &rift_provider::OccurrenceSelection {
                    symbol: entry,
                    direction: TraversalDirection::Out,
                    providers: BTreeSet::new(),
                    kinds: BTreeSet::new(),
                },
            )
            .expect("read")
            .expect("edges");
        assert!(edges.candidates[0].records.iter().any(|record| {
            record.target.symbol.as_str() == "rift://symbol/javascript/flow#middle"
        }));

        let mut evidence = OccurrenceFlowEvidence::new(&index, &context).expect("flow evidence");
        let starts = evidence.source_visits(&from).expect("source start");
        let ends = evidence.source_visits(&to).expect("source end");
        let walked = traversal::walk(
            starts,
            &FlowEnd {
                candidates: ends.into_iter().map(|visit| visit.candidate).collect(),
                source: Some(to),
                external: std::collections::BTreeSet::new(),
            },
            &mut evidence,
            FlowWalkLimits {
                flows_max: 10,
                skip: 0,
            },
            &FlowFilter::outgoing(),
        )
        .expect("flow");
        assert!(!walked.flows.is_empty());
        for flow in &walked.flows {
            assert_eq!(
                flow.iter()
                    .map(|step| step.visit.symbol.as_str())
                    .collect::<Vec<_>>(),
                [
                    "rift://symbol/javascript/flow#entry",
                    "rift://symbol/javascript/flow#middle",
                    "rift://symbol/javascript/flow#finish",
                ]
            );
        }
    }

    #[test]
    fn engine_claim_spans_keep_their_project_file_coordinate() {
        let unit = SourceAddress::parse(
            "rift://source?namespace=local&project=local&worktree=local&path=caller.py",
        )
        .expect("contextual source");
        let span = rift_protocol::read::SourceUnitSpan {
            unit,
            range: rift_protocol::read::TextRange { start: 8, end: 14 },
        };
        let path = rift_core::ProjectPath::new("caller.py").expect("project path");
        assert_eq!(
            span_coordinate(
                &span,
                &LocalContext::capture(
                    span.unit.clone(),
                    rift_protocol::context::ResolverInputs::new(Vec::new()).expect("inputs")
                )
                .expect("local context")
            ),
            Some((
                SourceUnitId::for_project(&path).expect("source unit"),
                8,
                14
            ))
        );
    }
}
