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
    CandidateContribution, NormalizedTarget, OccurrencePublication, SymbolCandidateIdentity,
};

type Coordinate = (SourceUnitId, u64, u64);
/// One admitted member of one candidate.
type Membership = (SymbolCandidateIdentity, ContributionReference);
type Members<'a> = BTreeMap<Coordinate, Vec<&'a CandidateContribution>>;
type Owners = BTreeMap<SourceUnitId, EnclosingDefinitions<(u64, u64)>>;

impl crate::WorkspaceIndex {
    /// The candidate memberships `request` selects under `context`.
    fn selected_members(
        &self,
        context: &LocalContext,
        request: &SymbolCandidatesParams,
    ) -> Result<BTreeSet<Membership>, SymbolUnavailableReason> {
        let selection = self
            .symbol_candidates(&request.fqdn)
            .map_err(|_| SymbolUnavailableReason::ReadFailed)?
            .in_local_context(context)
            .map_err(|_| SymbolUnavailableReason::Selection)?;
        Ok(selection
            .selected_contributions(request)?
            .into_iter()
            .map(membership)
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
        let selected = self.selected_members(context, request)?;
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
            records: Vec::new(),
            units: Vec::new(),
            ranks: BTreeMap::new(),
            repeats: BTreeMap::new(),
            reached: BTreeMap::new(),
            contested: None,
            complete: calls_complete(self)?,
        };
        // The second pass adds the competing claims at each use the first found reaching a
        // selected candidate; it resolves only the uses at those keys.
        for pass in 0..2 {
            if pass == 1 {
                if publication.reached.is_empty() {
                    break;
                }
                publication.contested = Some(std::mem::take(&mut publication.reached));
                publication.repeats.clear();
            }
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
        }
        let mut coverage = claims.coverage.clone();
        coverage.insert(EdgeProvider::Static, publication.complete);
        OccurrencePublication::new(
            publication.most_specific(),
            coverage,
            context.clone(),
            self.occurrence_evidence()?,
        )
    }
}

/// Admitted members by coordinate, enclosing scope, logical owner and provider member.
struct Resolver<'a> {
    members: &'a Members<'a>,
    scopes: Owners,
    by_owner: BTreeMap<&'a SymbolFqdn, Vec<Member<'a>>>,
    by_reference: BTreeMap<&'a ContributionReference, Vec<Member<'a>>>,
    /// The owner coordinate of each parameter or local definition.
    locals: BTreeMap<&'a Coordinate, &'a Coordinate>,
}

type Member<'a> = (&'a Coordinate, &'a CandidateContribution);
/// A target member and the local declaration or callable scope it owns the use through.
type ScopedMember<'a> = (Member<'a>, Option<Coordinate>);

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
            locals: local_owners(members),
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

    /// Members `target` establishes, at its exact contribution when one is known. A parameter
    /// or local definition binds to the contribution of the symbol that owns it, with its own
    /// range as the scope; so does an unaddressed definition at `source`.
    fn targets(
        &self,
        target: &NormalizedTarget,
        source: Option<&Coordinate>,
    ) -> Vec<ScopedMember<'a>> {
        let matches = |member: &CandidateContribution| match target {
            NormalizedTarget::Symbol(owner) => member.identity().owner() == owner,
            NormalizedTarget::Contribution(reference) => member.member() == reference,
        };
        let found = match source {
            Some(source) => self
                .members
                .get_key_value(source)
                .map(|(coordinate, rows)| {
                    rows.iter()
                        .filter(|row| matches(row))
                        .map(|row| (coordinate, *row))
                        .collect()
                })
                .unwrap_or_default(),
            None => match target {
                NormalizedTarget::Symbol(owner) => self.by_owner.get(owner).cloned(),
                NormalizedTarget::Contribution(reference) => {
                    self.by_reference.get(reference).cloned()
                }
            }
            .unwrap_or_default(),
        };
        if found.is_empty()
            && let Some(source) = source
        {
            return self
                .enclosing(source)
                .into_iter()
                .flat_map(|(coordinate, _)| self.owned(coordinate, source))
                .collect();
        }
        let mut targets = Vec::<ScopedMember<'a>>::new();
        for (coordinate, member) in found {
            if self.locals.contains_key(coordinate) {
                for owned in self.owned(coordinate, coordinate) {
                    let ((owner, row), scope) = &owned;
                    let known = targets.iter().any(|((kept, member), kept_scope)| {
                        kept == owner && std::ptr::eq(*member, *row) && kept_scope == scope
                    });
                    if !known {
                        targets.push(owned);
                    }
                }
            } else {
                targets.push(((coordinate, member), None));
            }
        }
        targets
    }

    /// The members owning a definition at `coordinate` with `scope`: the owner's members
    /// when `coordinate` is local, otherwise its own.
    fn owned(&self, coordinate: &'a Coordinate, scope: &Coordinate) -> Vec<ScopedMember<'a>> {
        let owner = self.locals.get(coordinate).copied().unwrap_or(coordinate);
        self.members
            .get_key_value(owner)
            .into_iter()
            .flat_map(|(owner, rows)| {
                rows.iter()
                    .map(move |row| ((owner, *row), Some(scope.clone())))
            })
            .collect()
    }
}

/// The records one selected read publishes, under its bounds.
struct Publication<'a> {
    members: Resolver<'a>,
    selected: BTreeSet<Membership>,
    outgoing: bool,
    incoming: bool,
    context: &'a LocalContext,
    revision: u64,
    records: Vec<StoredOccurrence>,
    /// The unit holding each record, by record position.
    units: Vec<SourceUnitId>,
    /// The most specific kind rank at each claim group.
    ranks: BTreeMap<ClaimGroup, u8>,
    /// Static uses already published per authored expression, callee range and kind.
    repeats: BTreeMap<(Coordinate, String, EdgeKind), usize>,
    /// Keys of the uses reaching a selected candidate, by unit.
    reached: BTreeMap<SourceUnitId, BTreeSet<String>>,
    /// In the second pass, the reached uses whose competing claims it adds.
    contested: Option<BTreeMap<SourceUnitId, BTreeSet<String>>>,
    complete: bool,
}

/// A provider's claims at one physical occurrence and target candidate.
type ClaimGroup = (SourceUnitId, String, EdgeProvider, OccurrenceCandidate);

/// One use before its endpoints are bound to candidates.
struct Use<'a> {
    source: SourceAddress,
    /// The unit holding the use.
    unit: SourceUnitId,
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
    Member(ScopedMember<'a>),
    Binding(Box<OccurrenceTarget>),
}

impl Target<'_> {
    fn selected(&self, selected: &BTreeSet<Membership>) -> bool {
        matches!(self, Self::Member(((_, member), _)) if selected.contains(&membership(member)))
    }

    fn occurrence(
        &self,
        context: &LocalContext,
    ) -> Result<OccurrenceTarget, SymbolUnavailableReason> {
        Ok(match self {
            Self::Member(((_, target), scope)) => OccurrenceTarget {
                candidate: OccurrenceCandidate::from(target.identity()),
                symbol: target.address().clone(),
                source: Some(target.source().uri.clone()),
                scope: scope
                    .as_ref()
                    .map(|scope| local_source(scope, context))
                    .transpose()?,
            },
            Self::Binding(target) => target.as_ref().clone(),
        })
    }
}

impl<'a> Publication<'a> {
    fn add_use(
        &mut self,
        row: &rift_analysis::StaticUse<'_>,
    ) -> Result<(), SymbolUnavailableReason> {
        let unit = coordinate(row.source);
        let range = row.callee.unwrap_or_else(|| rift_syntax::ByteRange {
            start: row.source.range().start(),
            end: row.source.range().end(),
        });
        // The key links the callee range to its authored expression. Each further use the
        // resolver records at the same expression, callee and kind is another use, such as a
        // second expansion, and carries its ordinal.
        let base = format!("{}-{}", range.start, range.end);
        let repeat = self
            .repeats
            .entry((unit.clone(), base.clone(), row.kind))
            .or_default();
        let key = match *repeat {
            0 => base,
            ordinal => format!("{base}#{ordinal}"),
        };
        *repeat += 1;
        if !self.contests(&unit, &key) {
            return Ok(());
        }
        let owners = match row.owner {
            Some(owner) => self.members.named(owner, &unit),
            None => self.members.enclosing(&unit),
        };
        let found = Use {
            source: local_source(&unit, self.context)?,
            unit: unit.0.clone(),
            key,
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
        let unit = coordinate(occurrence);
        let key = format!("{}-{}", unit.1, unit.2);
        if !self.contests(&unit, &key) {
            return Ok(());
        }
        let reference = edge.source().reference();
        let owners = self
            .members
            .by_reference
            .get(reference)
            .cloned()
            .unwrap_or_default();
        let kind = rift_analysis::edge_kind(edge.kind());
        let found = Use {
            source: local_source(&unit, self.context)?,
            unit: unit.0.clone(),
            key,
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
        let key = format!("{}-{}", unit.1, unit.2);
        if !self.contests(&unit, &key) {
            return Ok(());
        }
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
                .any(|(_, owner)| self.selected.contains(&membership(owner)))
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
            unit: unit.0.clone(),
            key,
            callee: None,
            kind: row.kind.clone(),
            kinds: row.kinds.clone(),
            derivation: row.derivation,
            confidence: row.confidence,
            producer: row.producer.clone(),
            provider: row.provider,
            owners,
            targets,
        };
        self.add(&found)
    }

    /// Whether the current pass considers the use at `key` in the unit of `unit`: every use
    /// in the first pass, the reached uses in the second.
    fn contests(&self, (unit, _, _): &Coordinate, key: &str) -> bool {
        self.contested
            .as_ref()
            .is_none_or(|contested| contested.get(unit).is_some_and(|keys| keys.contains(key)))
    }

    /// Retains the claims of `found` a selected candidate membership owns, and every target
    /// claim of a use that reaches one, so competing claims at that use stay comparable; the
    /// second pass adds the other claims at a reached use. Selection precedes bounds.
    fn add(&mut self, found: &Use<'a>) -> Result<(), SymbolUnavailableReason> {
        let selected = |member: &CandidateContribution| self.selected.contains(&membership(member));
        let reaches = self.incoming
            && found
                .targets
                .iter()
                .any(|target| target.selected(&self.selected));
        let leaves = self.outgoing && found.owners.iter().any(|(_, owner)| selected(owner));
        let competing = self.contested.is_some();
        if competing == (leaves || reaches) {
            return Ok(());
        }
        if reaches {
            self.reached
                .entry(found.unit.clone())
                .or_default()
                .insert(found.key.clone());
        }
        if found.provider == EdgeProvider::Static && !competing {
            self.complete &= !found.targets.is_empty();
        }
        if found.targets.is_empty() {
            return Ok(());
        }
        // Equal source spans can have independent candidates. A use that reaches a selected
        // membership keeps every admitted owner; otherwise only the selected owners leave.
        let owners = if found.owners.is_empty() {
            vec![None]
        } else {
            found
                .owners
                .iter()
                .filter(|(_, owner)| reaches || competing || selected(owner))
                .map(|(_, owner)| Some(*owner))
                .collect()
        };
        let rank = specificity(&found.kinds);
        for target in &found.targets {
            let target = target.occurrence(self.context)?;
            for owner in &owners {
                let record = StoredOccurrence {
                    source: found.source.clone(),
                    key: found.key.clone(),
                    owner: owner.map(OccurrenceOwner::from),
                    target: target.clone(),
                    kind: found.kind.clone(),
                    kinds: found.kinds.clone(),
                    provider: found.provider,
                    provider_revision: self.revision,
                    producer: found.producer.clone(),
                    derivation: found.derivation,
                    confidence: found.confidence,
                };
                let rows = ranges(record, found.callee)?;
                let group = (
                    found.unit.clone(),
                    found.key.clone(),
                    found.provider,
                    rows[0].target.candidate.clone(),
                );
                let best = self.ranks.entry(group).or_insert(rank);
                if rank >= *best {
                    *best = rank;
                    self.units
                        .extend(std::iter::repeat_n(found.unit.clone(), rows.len()));
                    self.records.extend(rows);
                }
            }
        }
        Ok(())
    }

    /// The published records: at each claim group, those of its most specific kind. A call is
    /// published as `calls`, not also as the read or reference of its callee, and an import as
    /// `imports`, not also as a reference.
    fn most_specific(self) -> Vec<StoredOccurrence> {
        let ranks = self.ranks;
        self.records
            .into_iter()
            .zip(self.units)
            .filter(|(row, unit)| {
                let group = (
                    unit.clone(),
                    row.key.clone(),
                    row.provider,
                    row.target.candidate.clone(),
                );
                ranks
                    .get(&group)
                    .is_some_and(|best| *best == specificity(&row.kinds))
            })
            .map(|(row, _)| row)
            .collect()
    }
}

/// How specific a kind is: a reference names a use, a read or write names its access, and
/// every other kind names the relation itself.
fn specificity(kinds: &[EdgeKind]) -> u8 {
    kinds
        .iter()
        .map(|kind| match kind {
            EdgeKind::References => 0,
            EdgeKind::Reads | EdgeKind::Writes => 1,
            _ => 2,
        })
        .max()
        .unwrap_or(0)
}

/// The coordinate of a span in a workspace unit, absent for another source.
fn span_coordinate(span: &rift_protocol::read::SourceUnitSpan) -> Option<Coordinate> {
    let unit = span.unit.0.parse::<SourceUnitId>().ok()?;
    Some((unit, span.range.start, span.range.end))
}

fn membership(member: &CandidateContribution) -> Membership {
    (member.identity().clone(), member.member().clone())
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

/// The owner of each member nested in a callable: the outermost enclosing contribution that
/// is not itself nested in one.
fn local_owners<'a>(members: &'a Members<'a>) -> BTreeMap<&'a Coordinate, &'a Coordinate> {
    let callable = |coordinate: &Coordinate| {
        members.get(coordinate).is_some_and(|rows| {
            rows.iter().any(|row| {
                row.source_kinds()
                    .contains(&rift_protocol::read::SymbolKind::Callable)
            })
        })
    };
    let mut spans = members.keys().collect::<Vec<_>>();
    spans.sort_by(|(unit, start, end), (other, other_start, other_end)| {
        (unit, start, std::cmp::Reverse(end)).cmp(&(
            other,
            other_start,
            std::cmp::Reverse(other_end),
        ))
    });
    let mut owners = BTreeMap::new();
    let mut open = Vec::<&Coordinate>::new();
    for span in spans {
        let (unit, start, end) = span;
        while open
            .last()
            .is_some_and(|(open_unit, _, open_end)| open_unit != unit || open_end < end)
        {
            open.pop();
        }
        if let Some(&parent) = open.last()
            && parent != span
            && *start >= parent.1
        {
            let owner = owners.get(parent).copied().unwrap_or(parent);
            if owners.contains_key(parent) || callable(parent) {
                owners.insert(span, owner);
            }
        }
        open.push(span);
    }
    owners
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

/// The records of one use: at its authored expression and, when the callee range differs,
/// at the callee token too.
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
