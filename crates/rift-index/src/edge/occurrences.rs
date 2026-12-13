//! Canonical local uses of every kind from captured resolver rows, contribution edges and
//! admitted candidate members.

use std::collections::{BTreeMap, BTreeSet};

use rift_analysis::EnclosingDefinitions;
use rift_core::{ContributionReference, DeclarationBinding, ProviderId, SourceUnitId};
use rift_protocol::{
    context::LocalContext,
    identity::{SourceAddress, SourceNamespace, SourceTarget, SymbolFqdn},
    index::StoredEdge,
    occurrence::{OccurrenceCandidate, OccurrenceOwner, OccurrenceTarget, StoredOccurrence},
    read::{EdgeDerivation, EdgeKind, EdgeProvider, ExactKind, TextRange, TraversalDirection},
    symbol_read::{SymbolCandidatesParams, SymbolUnavailableReason},
};
use rift_provider::{
    CandidateContribution, NormalizedTarget, OccurrencePublication, PublicationLimits,
};

mod flows;
pub use flows::{AddressChoices, OccurrenceFlowEvidence};

type Coordinate = (SourceUnitId, u64, u64);
type Owners = BTreeMap<SourceUnitId, EnclosingDefinitions<(u64, u64)>>;

impl crate::WorkspaceIndex {
    /// Coordinates of the static contributions `request` selects under `context`.
    fn selected_coordinates(
        &self,
        context: &LocalContext,
        request: &SymbolCandidatesParams,
        syntax: &ProviderId,
    ) -> Result<BTreeSet<Coordinate>, SymbolUnavailableReason> {
        let selection = self
            .symbol_candidates(&request.fqdn)
            .map_err(|_| SymbolUnavailableReason::ReadFailed)?
            .in_local_context(context)
            .map_err(|_| SymbolUnavailableReason::Selection)?;
        let mut selected = BTreeSet::new();
        for member in selection.selected_contributions(request)? {
            if member.member().provider() != syntax {
                continue;
            }
            if let Some(coordinate) = local_coordinate(&member.source().uri)? {
                selected.insert(coordinate);
            }
        }
        Ok(selected)
    }

    /// Publishes the captured static uses, contribution edges and `claims` of language engines
    /// and servers, of every kind, adjacent to the candidates `request` selects, in `directions`: uses their contributions own and uses
    /// that reach them, with their exact admitted candidate membership. Each record is keyed by
    /// its authored range, so claims of other providers for the same use compare with it. A
    /// read derives the publication from the analysis rows of its snapshot, so an edit costs no
    /// publication work until a read.
    ///
    /// # Errors
    /// Refuses missing candidate metadata, invalid context or selection, and publication bounds.
    pub fn occurrence_publication(
        &self,
        context: &LocalContext,
        request: &SymbolCandidatesParams,
        directions: &[TraversalDirection],
        claims: &super::ProviderClaims,
    ) -> Result<OccurrencePublication, SymbolUnavailableReason> {
        accept_language(&request.fqdn)?;
        let members = OccurrenceMembers::new(self, &request.fqdn.language().name, context)?;
        let syntax = ProviderId::new(rift_syntax::SYNTAX_PROVIDER_ID)
            .map_err(|_| SymbolUnavailableReason::CorruptPublication)?;
        let selected = self.selected_coordinates(context, request, &syntax)?;
        let provider = self
            .normalized_graph()
            .publications()
            .provider(&syntax)
            .ok_or(SymbolUnavailableReason::NoResultsFound)?;
        accept_owner(self.namespace(), context)?;
        let revision = provider.revision().get();
        let mut publication = Publication {
            members: &members,
            selected,
            outgoing: directions.contains(&TraversalDirection::Out),
            incoming: directions.contains(&TraversalDirection::In),
            revision,
            limit: self
                .limits()
                .edges_max()
                .min(PublicationLimits::default().contributions_per_provider_max()),
            records: Vec::new(),
            seen: BTreeSet::new(),
            complete: calls_complete(self)?,
        };
        for row in self.static_uses() {
            publication.add(&members.static_use(&row, context)?)?;
        }
        for edge in self.normalized_graph().edges() {
            if let Some(found) = members.edge_use(edge, &syntax, context)? {
                publication.add(&found)?;
            }
        }
        for row in claims
            .rows
            .iter()
            .filter(|row| row.provider != EdgeProvider::Static)
        {
            if let Some(found) = members.claim_use(row, context)? {
                publication.add(&found)?;
            }
        }
        let mut coverage = claims.coverage.clone();
        coverage.insert(EdgeProvider::Static, publication.complete);
        OccurrencePublication::new(
            publication.records,
            coverage,
            context.clone(),
            self.occurrence_evidence()?,
            PublicationLimits::default(),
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
    by_owner: BTreeMap<SymbolFqdn, Vec<usize>>,
    by_reference: BTreeMap<ContributionReference, Vec<usize>>,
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
    targets: Vec<usize>,
    /// Callable scope inside the target contributions, for a target bound inside them.
    scope: Option<SourceAddress>,
}

impl OccurrenceMembers {
    /// Reads the contributions of `language` admitted in `context` that have a local file
    /// coordinate.
    ///
    /// # Errors
    /// Refuses unreadable candidate metadata and a context that selects no admitted members.
    pub(crate) fn new(
        index: &crate::WorkspaceIndex,
        language: &str,
        context: &LocalContext,
    ) -> Result<Self, SymbolUnavailableReason> {
        let catalog = index
            .occurrence_candidates(language)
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
        let mut by_owner = BTreeMap::<SymbolFqdn, Vec<usize>>::new();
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
        Ok(Self {
            contributions,
            coordinates,
            members,
            scopes,
            by_owner,
            by_reference,
        })
    }

    pub(crate) fn contributions(&self) -> &[CandidateContribution] {
        &self.contributions
    }

    /// Positions of the contributions at exactly `coordinate`.
    pub(crate) fn at(&self, coordinate: &Coordinate) -> &[usize] {
        self.members.get(coordinate).map_or(&[], Vec::as_slice)
    }

    /// Positions of the contributions whose candidate owner is `fqdn`.
    pub(crate) fn owned_by(&self, fqdn: &SymbolFqdn) -> &[usize] {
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
    fn named(&self, owner: &SymbolFqdn, (unit, start, end): &Coordinate) -> Vec<usize> {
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

    /// The use of one captured static row.
    fn static_use(
        &self,
        row: &rift_analysis::StaticUse<'_>,
        context: &LocalContext,
    ) -> Result<Use, SymbolUnavailableReason> {
        let unit = coordinate(row.source);
        let owners = match row.owner {
            Some(owner) => self.named(owner, &unit),
            None => self.owning(&unit).to_vec(),
        };
        let range = row.callee.unwrap_or_else(|| rift_syntax::ByteRange {
            start: row.source.range().start(),
            end: row.source.range().end(),
        });
        let target = row.target_source.map(coordinate);
        let (targets, scope) = self.normalized_targets(&row.target, target.as_ref(), context)?;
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
            targets,
            scope,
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
        let (targets, scope) = self.normalized_targets(edge.target(), target.as_ref(), context)?;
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
            targets,
            scope,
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
        let Some(unit) = row.occurrence.as_ref().and_then(span_coordinate) else {
            return Ok(None);
        };
        let mut owners = self.named(&row.from, &unit);
        if owners.is_empty() {
            owners = self.owning(&unit).to_vec();
        }
        let target = row.target_source.as_ref().and_then(span_coordinate);
        let (targets, scope) = self.normalized_targets(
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
            targets,
            scope,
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

    /// Positions `target` establishes, at its exact contribution when `source` names one. A
    /// target bound inside a contribution, such as a local closure, reaches the innermost
    /// contribution holding it and keeps its exact range as the callable scope.
    fn normalized_targets(
        &self,
        target: &NormalizedTarget,
        source: Option<&Coordinate>,
        context: &LocalContext,
    ) -> Result<(Vec<usize>, Option<SourceAddress>), SymbolUnavailableReason> {
        let matches = |position: &&usize| match target {
            NormalizedTarget::Symbol(owner) => {
                self.contributions[**position].identity().owner() == owner
            }
            NormalizedTarget::Contribution(reference) => {
                self.contributions[**position].member() == reference
            }
        };
        let keep = |positions: &[usize]| positions.iter().filter(matches).copied().collect();
        let Some(at) = source else {
            let indexed = match target {
                NormalizedTarget::Symbol(owner) => self.by_owner.get(owner),
                NormalizedTarget::Contribution(reference) => self.by_reference.get(reference),
            };
            return Ok((indexed.cloned().unwrap_or_default(), None));
        };
        let exact: Vec<usize> = keep(self.at(at));
        if !exact.is_empty() {
            return Ok((exact, None));
        }
        let enclosing: Vec<usize> = keep(self.owning(at));
        if enclosing.is_empty() {
            return Ok((enclosing, None));
        }
        Ok((enclosing, Some(local_source(at, context)?)))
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
        let mut records = Vec::new();
        for target in &found.targets {
            let target = &self.contributions[*target];
            for owner in &owners {
                records.push(StoredOccurrence {
                    source: found.source.clone(),
                    key: found.key.clone(),
                    owner: owner.clone(),
                    target: OccurrenceTarget {
                        candidate: OccurrenceCandidate::from(target.identity()),
                        symbol: target.address().clone(),
                        source: Some(target.source().uri.clone()),
                        scope: found.scope.clone(),
                    },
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

/// The records one selected read publishes, under its bounds.
struct Publication<'a> {
    members: &'a OccurrenceMembers,
    selected: BTreeSet<Coordinate>,
    outgoing: bool,
    incoming: bool,
    revision: u64,
    limit: usize,
    records: Vec<StoredOccurrence>,
    seen: BTreeSet<(EdgeProvider, Coordinate, String)>,
    complete: bool,
}

impl Publication<'_> {
    /// Retains `found` when a selected contribution owns it or it reaches one. Selection
    /// precedes bounds.
    fn add(&mut self, found: &Use) -> Result<(), SymbolUnavailableReason> {
        let selected = |positions: &[usize]| {
            positions
                .iter()
                .any(|position| self.selected.contains(&self.members.coordinates[*position]))
        };
        let leaves = self.outgoing && selected(&found.owners);
        let reaches = self.incoming && selected(&found.targets);
        if !leaves && !reaches {
            return Ok(());
        }
        // Static rows lack expansion-instance keys. Retain every claim, but do not establish
        // an exact count when several rows share one authored use.
        let fresh = self
            .seen
            .insert((found.provider, found.unit.clone(), found.key.clone()));
        if found.provider == EdgeProvider::Static {
            self.complete &= fresh && !found.targets.is_empty();
        }
        for record in self.members.records(found, self.revision) {
            match found.callee {
                Some(callee) => retain_ranges(&mut self.records, record, callee, self.limit)?,
                None => retain(&mut self.records, record, self.limit)?,
            }
        }
        Ok(())
    }
}

/// The coordinate of a span in a workspace unit, absent for another source.
fn span_coordinate(span: &rift_protocol::read::SourceUnitSpan) -> Option<Coordinate> {
    let unit = span.unit.0.parse::<SourceUnitId>().ok()?;
    Some((unit, span.range.start, span.range.end))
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

fn local_source(
    (unit, start, end): &Coordinate,
    context: &LocalContext,
) -> Result<SourceAddress, SymbolUnavailableReason> {
    let project = rift_core::ProjectPath::new(unit.key().as_str())
        .and_then(|path| SourceUnitId::for_project(&path));
    if project.ok().as_ref() != Some(unit) {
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

fn retain(
    rows: &mut Vec<StoredOccurrence>,
    row: StoredOccurrence,
    limit: usize,
) -> Result<(), SymbolUnavailableReason> {
    if rows.len() >= limit {
        return Err(SymbolUnavailableReason::ResultBound);
    }
    rows.push(row);
    Ok(())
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
    rift_syntax::definitions()
        .iter()
        .map(|definition| definition.shipped())
        .find(|shipped| &shipped.language() == language)
        .is_some_and(|shipped| {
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

fn retain_ranges(
    rows: &mut Vec<StoredOccurrence>,
    row: StoredOccurrence,
    callee: rift_syntax::ByteRange,
    limit: usize,
) -> Result<(), SymbolUnavailableReason> {
    let range = TextRange {
        start: callee.start,
        end: callee.end,
    };
    if row.source.range() == Some(&range) {
        return retain(rows, row, limit);
    }
    let token = StoredOccurrence {
        source: row
            .source
            .with_range(range)
            .map_err(|_| SymbolUnavailableReason::CorruptPublication)?,
        ..row.clone()
    };
    retain(rows, row, limit)?;
    retain(rows, token, limit)
}
