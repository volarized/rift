//! Canonical local calls from captured resolver rows and admitted candidate members.

use std::collections::{BTreeMap, BTreeSet};

use rift_analysis::EnclosingDefinitions;
use rift_core::{DeclarationBinding, ProviderId, SourceUnitId};
use rift_protocol::{
    context::LocalContext,
    identity::{SourceAddress, SourceNamespace, SourceTarget},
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

    /// Publishes the captured local static calls of the candidates `request` selects, in
    /// `directions`: calls their contributions own and calls that reach them, with their exact
    /// admitted candidate membership. The publication covers the `calls` kind alone. A read
    /// derives it from the analysis rows of its snapshot, so an edit costs no publication work
    /// until a read.
    ///
    /// # Errors
    /// Refuses missing candidate metadata, invalid context or selection, and publication bounds.
    pub fn static_call_publication(
        &self,
        context: &LocalContext,
        request: &SymbolCandidatesParams,
        directions: &[TraversalDirection],
    ) -> Result<OccurrencePublication, SymbolUnavailableReason> {
        accept_language(&request.fqdn)?;
        let catalog = self
            .occurrence_candidates(&request.fqdn.language().name)
            .map_err(|_| SymbolUnavailableReason::ReadFailed)?
            .in_local_context(context)
            .map_err(|_| SymbolUnavailableReason::Selection)?;
        let syntax = ProviderId::new(rift_syntax::SYNTAX_PROVIDER_ID)
            .map_err(|_| SymbolUnavailableReason::CorruptPublication)?;
        let members = member_coordinates(
            catalog
                .contributions()
                .filter(|member| member.member().provider() == &syntax),
        )?;
        let owners = owner_scopes(&members);
        let selected = self.selected_coordinates(context, request, &syntax)?;
        let units = selected
            .iter()
            .map(|(unit, _, _)| unit)
            .collect::<BTreeSet<_>>();
        let provider = self
            .normalized_graph()
            .publications()
            .provider(&syntax)
            .ok_or(SymbolUnavailableReason::NoResultsFound)?;
        accept_owner(self.namespace(), context)?;
        let outgoing = directions.contains(&TraversalDirection::Out);
        let incoming = directions.contains(&TraversalDirection::In);
        let mut complete = calls_complete(self)?;
        let mut records = Vec::new();
        let limit = self
            .limits()
            .edges_max()
            .min(PublicationLimits::default().contributions_per_provider_max());
        let mut seen = BTreeSet::new();
        let adjacent = self.static_calls().filter(|call| {
            (outgoing && units.contains(call.source.unit()))
                || (incoming
                    && call
                        .target_source
                        .is_some_and(|target| selected.contains(&coordinate(target))))
        });
        for call in adjacent {
            let scope = owners
                .get(call.source.unit())
                .and_then(|scopes| {
                    scopes.resolve(call.source.range().start(), call.source.range().end())
                })
                .map(|&(start, end)| (call.source.unit().clone(), start, end));
            // Selection precedes bounds: only calls a selected contribution owns or reaches count.
            let leaves = outgoing && scope.as_ref().is_some_and(|scope| selected.contains(scope));
            let reaches = incoming
                && call
                    .target_source
                    .is_some_and(|target| selected.contains(&coordinate(target)));
            if !leaves && !reaches {
                continue;
            }
            // These rows lack expansion-instance keys. Retain every claim, but do not
            // establish an exact count when several rows share the original coordinates.
            complete &= seen.insert((coordinate(call.source), call.callee.start, call.callee.end));
            let Some(target_source) = call.target_source else {
                complete = false;
                continue;
            };
            let targets = call_targets(&members, &call, target_source);
            if targets.is_empty() {
                complete = false;
                continue;
            }
            // Equal source spans can have independent candidates. Keep every admitted owner.
            let owning = scope
                .as_ref()
                .and_then(|scope| members.get(scope))
                .map_or_else(
                    || vec![None],
                    |rows| rows.iter().copied().map(Some).collect(),
                );
            for target in targets {
                for owner in &owning {
                    let record =
                        call_record(&call, *owner, target, provider.revision().get(), context)?;
                    retain_ranges(&mut records, record, call.callee, limit)?;
                }
            }
        }
        OccurrencePublication::new_for_kinds(
            records,
            BTreeMap::from([(EdgeProvider::Static, complete)]),
            context.clone(),
            self.occurrence_evidence()?,
            PublicationLimits::default(),
            BTreeSet::from([EdgeKind::Calls]),
        )
    }
}

/// Admitted members at the exact target contribution of `call` that its target establishes.
fn call_targets<'a>(
    members: &Members<'a>,
    call: &rift_analysis::StaticCall<'_>,
    target_source: &DeclarationBinding,
) -> Vec<&'a CandidateContribution> {
    members
        .get(&coordinate(target_source))
        .into_iter()
        .flatten()
        .filter(|member| match &call.target {
            NormalizedTarget::Symbol(owner) => member.identity().owner() == owner,
            NormalizedTarget::Contribution(reference) => member.member() == reference,
        })
        .copied()
        .collect()
}

/// The original static claim that `owner` calls `target` at `call`.
fn call_record(
    call: &rift_analysis::StaticCall<'_>,
    owner: Option<&CandidateContribution>,
    target: &CandidateContribution,
    revision: u64,
    context: &LocalContext,
) -> Result<StoredOccurrence, SymbolUnavailableReason> {
    Ok(StoredOccurrence {
        source: local_source(call.source, context)?,
        key: format!("static:{}", call.ordinal),
        owner: owner.map(OccurrenceOwner::from),
        target: OccurrenceTarget {
            candidate: OccurrenceCandidate::from(target.identity()),
            symbol: target.address().clone(),
            source: Some(target.source().uri.clone()),
            scope: None,
        },
        kind: ExactKind("calls".to_owned()),
        kinds: vec![EdgeKind::Calls],
        provider: EdgeProvider::Static,
        provider_revision: revision,
        producer: None,
        derivation: EdgeDerivation::Resolution,
        confidence: None,
    })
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
    binding: &DeclarationBinding,
    context: &LocalContext,
) -> Result<SourceAddress, SymbolUnavailableReason> {
    let project = rift_core::ProjectPath::new(binding.unit().key().as_str())
        .and_then(|path| SourceUnitId::for_project(&path));
    if project.ok().as_ref() != Some(binding.unit()) {
        return Err(SymbolUnavailableReason::NoResultsFound);
    }
    let source = SourceAddress::builder(
        SourceNamespace::Local,
        SourceTarget::Path(binding.unit().key().as_str().to_owned()),
    )
    .range(TextRange {
        start: binding.range().start(),
        end: binding.range().end(),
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
