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

type Coordinate = (SourceUnitId, u64, u64);
type Members<'a> = BTreeMap<Coordinate, Vec<&'a CandidateContribution>>;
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
        Ok(member_coordinates(
            selection
                .selected_contributions(request)?
                .into_iter()
                .filter(|member| member.member().provider() == syntax),
        )?
        .into_keys()
        .collect())
    }

    /// Publishes the captured static uses, contribution edges and `claims` of language engines
    /// and servers, of every kind, adjacent to
    /// the candidates `request` selects, in `directions`: uses their contributions own and uses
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
        let catalog = self
            .occurrence_candidates(&request.fqdn.language().name)
            .map_err(|_| SymbolUnavailableReason::ReadFailed)?
            .in_local_context(context)
            .map_err(|_| SymbolUnavailableReason::Selection)?;
        let syntax = ProviderId::new(rift_syntax::SYNTAX_PROVIDER_ID)
            .map_err(|_| SymbolUnavailableReason::CorruptPublication)?;
        let members = member_coordinates(catalog.contributions())?;
        let selected = self.selected_coordinates(context, request, &syntax)?;
        let provider = self
            .normalized_graph()
            .publications()
            .provider(&syntax)
            .ok_or(SymbolUnavailableReason::NoResultsFound)?;
        accept_owner(self.namespace(), context)?;
        let mut publication = Publication {
            members: Resolver::new(&members),
            selected,
            outgoing: directions.contains(&TraversalDirection::Out),
            incoming: directions.contains(&TraversalDirection::In),
            context,
            revision: provider.revision().get(),
            limit: self
                .limits()
                .edges_max()
                .min(PublicationLimits::default().contributions_per_provider_max()),
            records: Vec::new(),
            seen: BTreeSet::new(),
            complete: calls_complete(self)?,
        };
        for row in self.static_uses() {
            publication.add_use(&row)?;
        }
        for edge in self.normalized_graph().edges() {
            publication.add_edge(edge, &syntax)?;
        }
        for row in claims
            .rows
            .iter()
            .filter(|row| row.provider != EdgeProvider::Static)
        {
            publication.add_claim(row)?;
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

/// Admitted members by coordinate, enclosing scope, logical owner and provider member.
struct Resolver<'a> {
    members: &'a Members<'a>,
    scopes: Owners,
    by_owner: BTreeMap<&'a SymbolFqdn, Vec<Member<'a>>>,
    by_reference: BTreeMap<&'a ContributionReference, Vec<Member<'a>>>,
}

type Member<'a> = (&'a Coordinate, &'a CandidateContribution);

impl<'a> Resolver<'a> {
    fn new(members: &'a Members<'a>) -> Self {
        let mut by_owner = BTreeMap::<_, Vec<_>>::new();
        let mut by_reference = BTreeMap::<_, Vec<_>>::new();
        for (coordinate, rows) in members {
            for row in rows {
                by_owner
                    .entry(row.identity().owner())
                    .or_default()
                    .push((coordinate, *row));
                by_reference
                    .entry(row.member())
                    .or_default()
                    .push((coordinate, *row));
            }
        }
        Self {
            members,
            scopes: owner_scopes(members),
            by_owner,
            by_reference,
        }
    }

    /// Members at the innermost admitted contribution enclosing `source`.
    fn enclosing(&self, (unit, start, end): &Coordinate) -> Vec<Member<'a>> {
        self.scopes
            .get(unit)
            .and_then(|scopes| scopes.resolve(*start, *end))
            .and_then(|&(start, end)| self.members.get_key_value(&(unit.clone(), start, end)))
            .map(|(coordinate, rows)| rows.iter().map(|row| (coordinate, *row)).collect())
            .unwrap_or_default()
    }

    /// Members of the owner a structural relation names, in the unit of `source`; the ones
    /// enclosing `source` when any do.
    fn named(&self, owner: &SymbolFqdn, (unit, start, end): &Coordinate) -> Vec<Member<'a>> {
        let local = self
            .by_owner
            .get(owner)
            .into_iter()
            .flatten()
            .filter(|((owner_unit, _, _), _)| owner_unit == unit)
            .copied()
            .collect::<Vec<_>>();
        let enclosing = local
            .iter()
            .filter(|((_, owner_start, owner_end), _)| owner_start <= start && end <= owner_end)
            .copied()
            .collect::<Vec<_>>();
        if enclosing.is_empty() {
            local
        } else {
            enclosing
        }
    }

    /// Members `target` establishes, at its exact contribution when one is known.
    fn targets(&self, target: &NormalizedTarget, source: Option<&Coordinate>) -> Vec<Member<'a>> {
        let matches = |member: &CandidateContribution| match target {
            NormalizedTarget::Symbol(owner) => member.identity().owner() == owner,
            NormalizedTarget::Contribution(reference) => member.member() == reference,
        };
        if let Some(source) = source {
            return self
                .members
                .get_key_value(source)
                .map(|(coordinate, rows)| {
                    rows.iter()
                        .filter(|row| matches(row))
                        .map(|row| (coordinate, *row))
                        .collect()
                })
                .unwrap_or_default();
        }
        match target {
            NormalizedTarget::Symbol(owner) => self.by_owner.get(owner).cloned(),
            NormalizedTarget::Contribution(reference) => self.by_reference.get(reference).cloned(),
        }
        .unwrap_or_default()
    }
}

/// The records one selected read publishes, under its bounds.
struct Publication<'a> {
    members: Resolver<'a>,
    selected: BTreeSet<Coordinate>,
    outgoing: bool,
    incoming: bool,
    context: &'a LocalContext,
    revision: u64,
    limit: usize,
    records: Vec<StoredOccurrence>,
    seen: BTreeSet<(EdgeProvider, Coordinate, String)>,
    complete: bool,
}

/// One use before its endpoints are bound to candidates.
struct Use<'a> {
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
    owners: Vec<Member<'a>>,
    targets: Vec<Target<'a>>,
}

enum Target<'a> {
    Member(Member<'a>),
    Binding(Box<OccurrenceTarget>),
}

impl Target<'_> {
    fn selected(&self, selected: &BTreeSet<Coordinate>) -> bool {
        matches!(self, Self::Member((coordinate, _)) if selected.contains(*coordinate))
    }

    fn occurrence(&self) -> OccurrenceTarget {
        match self {
            Self::Member((_, target)) => OccurrenceTarget {
                candidate: OccurrenceCandidate::from(target.identity()),
                symbol: target.address().clone(),
                source: Some(target.source().uri.clone()),
                scope: None,
            },
            Self::Binding(target) => target.as_ref().clone(),
        }
    }
}

impl<'a> Publication<'a> {
    fn add_use(
        &mut self,
        row: &rift_analysis::StaticUse<'_>,
    ) -> Result<(), SymbolUnavailableReason> {
        let unit = coordinate(row.source);
        let owners = match row.owner {
            Some(owner) => self.members.named(owner, &unit),
            None => self.members.enclosing(&unit),
        };
        let range = row.callee.unwrap_or_else(|| rift_syntax::ByteRange {
            start: row.source.range().start(),
            end: row.source.range().end(),
        });
        let found = Use {
            source: local_source(&unit, self.context)?,
            key: format!("{}-{}", range.start, range.end),
            callee: row.callee,
            kind: ExactKind(row.kind.as_ref().to_owned()),
            kinds: vec![row.kind],
            derivation: row.derivation,
            confidence: None,
            producer: None,
            provider: EdgeProvider::Static,
            owners,
            targets: self
                .members
                .targets(&row.target, row.target_source.map(coordinate).as_ref())
                .into_iter()
                .map(Target::Member)
                .collect(),
            unit,
        };
        self.add(&found)
    }

    fn add_edge(
        &mut self,
        edge: &rift_provider::NormalizedEdge,
        syntax: &ProviderId,
    ) -> Result<(), SymbolUnavailableReason> {
        let (Some(occurrence), Some(derivation)) = (edge.occurrence(), edge.derivation()) else {
            return Ok(());
        };
        let reference = edge.source().reference();
        let owners = self
            .members
            .by_reference
            .get(reference)
            .cloned()
            .unwrap_or_default();
        let unit = coordinate(occurrence);
        let kind = rift_analysis::edge_kind(edge.kind());
        let found = Use {
            source: local_source(&unit, self.context)?,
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
            owners,
            targets: self
                .members
                .targets(edge.target(), edge.target_source().map(coordinate).as_ref())
                .into_iter()
                .map(Target::Member)
                .collect(),
        };
        self.add(&found)
    }

    /// Adds one language engine or server claim at its physical occurrence. A claim outside
    /// the local workspace or without an occurrence establishes no local use.
    fn add_claim(&mut self, row: &StoredEdge) -> Result<(), SymbolUnavailableReason> {
        let Some(unit) = row.occurrence.as_ref().and_then(span_coordinate) else {
            return Ok(());
        };
        let mut owners = self.members.named(&row.from, &unit);
        if owners.is_empty() {
            owners = self.members.enclosing(&unit);
        }
        let target = row
            .target_source
            .as_ref()
            .map(|source| {
                span_coordinate(source).ok_or(SymbolUnavailableReason::CorruptPublication)
            })
            .transpose()?;
        let mut targets = self
            .members
            .targets(&NormalizedTarget::Symbol(row.to.clone()), target.as_ref())
            .into_iter()
            .map(Target::Member)
            .collect::<Vec<_>>();
        if targets.is_empty()
            && self.outgoing
            && owners
                .iter()
                .any(|(coordinate, _)| self.selected.contains(*coordinate))
            && let Some(target) = target.as_ref()
        {
            let namespace = row
                .to
                .namespace()
                .with_registry(None)
                .map_err(|_| SymbolUnavailableReason::CorruptPublication)?;
            accept_owner(&namespace, self.context)?;
            let source = local_source(target, self.context)?;
            targets.push(Target::Binding(Box::new(OccurrenceTarget {
                candidate: OccurrenceCandidate {
                    owner: row.to.clone(),
                    binding: rift_protocol::symbol_read::SymbolBinding::default(),
                    provider: row.provider.as_ref().to_owned(),
                    member: source.to_string(),
                },
                symbol: rift_analysis::PackageAnalyzer::symbol_address(
                    &namespace,
                    &row.to.language(),
                    &row.to.path(),
                )
                .map_err(|_| SymbolUnavailableReason::CorruptPublication)?,
                source: Some(source),
                scope: None,
            })));
        }
        let found = Use {
            source: local_source(&unit, self.context)?,
            key: format!("{}-{}", unit.1, unit.2),
            callee: None,
            kind: row.kind.clone(),
            kinds: row.kinds.clone(),
            derivation: row.derivation,
            confidence: row.confidence,
            producer: row.producer.clone(),
            provider: row.provider,
            owners,
            targets,
            unit,
        };
        self.add(&found)
    }

    /// Retains `found` when a selected contribution owns it or it reaches one. Selection
    /// precedes bounds.
    fn add(&mut self, found: &Use<'a>) -> Result<(), SymbolUnavailableReason> {
        let leaves = self.outgoing
            && found
                .owners
                .iter()
                .any(|(coordinate, _)| self.selected.contains(*coordinate));
        let reaches = self.incoming
            && found
                .targets
                .iter()
                .any(|target| target.selected(&self.selected));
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
        if found.targets.is_empty() {
            return Ok(());
        }
        // Equal source spans can have independent candidates. Keep every admitted owner.
        let owners = if found.owners.is_empty() {
            vec![None]
        } else {
            found.owners.iter().map(|(_, owner)| Some(*owner)).collect()
        };
        for target in &found.targets {
            for owner in &owners {
                let record = StoredOccurrence {
                    source: found.source.clone(),
                    key: found.key.clone(),
                    owner: owner.map(OccurrenceOwner::from),
                    target: target.occurrence(),
                    kind: found.kind.clone(),
                    kinds: found.kinds.clone(),
                    provider: found.provider,
                    provider_revision: self.revision,
                    producer: found.producer.clone(),
                    derivation: found.derivation,
                    confidence: found.confidence,
                };
                match found.callee {
                    Some(callee) => retain_ranges(&mut self.records, record, callee, self.limit)?,
                    None => retain(&mut self.records, record, self.limit)?,
                }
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

fn member_coordinates<'a>(
    rows: impl Iterator<Item = &'a CandidateContribution>,
) -> Result<Members<'a>, SymbolUnavailableReason> {
    let mut members = Members::new();
    for row in rows {
        let source = &row.source().uri;
        let (SourceNamespace::Local, SourceTarget::Path(path), Some(range)) =
            (source.namespace(), source.target(), source.range())
        else {
            continue;
        };
        let path = rift_core::ProjectPath::new(path)
            .map_err(|_| SymbolUnavailableReason::CorruptPublication)?;
        let unit = SourceUnitId::for_project(&path)
            .map_err(|_| SymbolUnavailableReason::CorruptPublication)?;
        members
            .entry((unit, range.start, range.end))
            .or_default()
            .push(row);
    }
    Ok(members)
}

fn owner_scopes(members: &Members<'_>) -> Owners {
    let mut units = BTreeMap::<_, Vec<_>>::new();
    for (unit, start, end) in members.keys() {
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
