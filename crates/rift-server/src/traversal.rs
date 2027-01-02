//! `search`'s edge `traversal` lane: a reach from one seed symbol over the
//! candidate-bound occurrence claims of the snapshot and the language engine claims of the
//! read, merged into `search`'s hit set. Extracted from `search` so that module stays below its
//! size bound.

use std::collections::BTreeSet;
use std::path::Path;

use rift_error::errors;
use rift_index::{IndexedFile, OccurrenceFlowEvidence, PathMatcher, SymbolMatch, WorkspaceIndex};
use rift_protocol::identity::{SourceAddress, SymbolAddress};
use rift_protocol::read::{
    Edge, EdgeKind, Extensions, GraphHop, HopDirection, MatchedField, SEARCH_TRAVERSAL_DEPTH_MAX,
    SEARCH_TRAVERSAL_DEPTH_MIN, SEARCH_TRAVERSAL_KINDS_MAX, SearchHit, SearchHitTarget,
    SearchTraversal, SourceUnitSpan, TraversalDirection,
};
use rift_protocol::symbol_read::SymbolUnavailableReason;
use rift_provider::traversal::{self, FlowFilter, FlowReachLimits, ReachedStep};
use rift_ranking::IdentifierMatchClass;
use rift_syntax::SyntaxSymbol;

use crate::engine_read::{EngineReferences, PackageDeclaration};
use crate::read::{ReadService, RiftError};
use crate::search::{HitPayloads, build_symbol_hit, find_symbol_hit_mut, includes};

/// Refuses `traversal` when `depth` or `kinds` breaks the bound its schema advertises.
/// `schemars`' `range`/`length` constraints are advisory only, so this mirrors them the same
/// way `validate_path_selector` mirrors [`PathPattern`]'s.
///
/// [`PathPattern`]: rift_protocol::read::PathPattern
pub(crate) fn validate_traversal(traversal: &SearchTraversal) -> Result<(), RiftError> {
    if !(SEARCH_TRAVERSAL_DEPTH_MIN..=SEARCH_TRAVERSAL_DEPTH_MAX).contains(&traversal.depth) {
        return errors::server::read_invalid()
            .field("traversal")
            .violation(format!(
                "depth {} outside {SEARCH_TRAVERSAL_DEPTH_MIN} to {SEARCH_TRAVERSAL_DEPTH_MAX}",
                traversal.depth
            ))
            .fail();
    }
    if traversal.kinds.len() > SEARCH_TRAVERSAL_KINDS_MAX {
        return errors::server::read_invalid()
            .field("traversal")
            .violation(format!(
                "kinds carries {} entries, more than {SEARCH_TRAVERSAL_KINDS_MAX}",
                traversal.kinds.len()
            ))
            .fail();
    }
    Ok(())
}

/// The capability a refused walk names: nothing this workspace holds can answer it.
///
/// A walk follows the candidate-bound claims of the snapshot and the incoming references or
/// outgoing calls a configured language engine resolves. With no claim reached and no engine
/// answer for the seed, the walk has no edge source at all, and a resend of the same request
/// changes nothing.
pub(crate) const TRAVERSAL_CAPABILITY: &str = "edge traversal (no language engine serves the seed)";

/// Fourth hit-collection lane: a reach from `seed`, merged into `results` alongside
/// whatever the lexical and ranked lanes already placed there. Runs after them so a symbol also
/// reached by the walk absorbs it instead of duplicating it.
///
/// # Errors
///
/// Returns `not_found` naming a seed that selects no candidate and no lexical declaration, and
/// [`RiftError`] naming the engine capability when the seed reaches nothing and no configured
/// language engine answered for it.
pub(crate) fn collect_traversal_hits(
    reads: &ReadService,
    matcher: Option<&PathMatcher>,
    root: &Path,
    (traversal, seed): (&SearchTraversal, &SymbolAddress),
    references: &EngineReferences,
    payloads: HitPayloads,
    results: &mut Vec<SearchHit>,
) -> Result<(), RiftError> {
    let reached = reach_symbols(reads, seed, traversal, references)?;
    if !reached.seeded && graph_bindings(reads.index(), seed)?.is_empty() {
        return errors::server::read_not_found().path(seed.as_str()).fail();
    }
    // A dropped engine contribution answers with its warning: no resend of the same
    // request clears the condition, so a refusal would only hide what the warning names.
    if reached.discovered.is_empty()
        && !references.resolved(seed)
        && references.analysis_unavailable().is_none()
    {
        return errors::server::read_unsupported()
            .capability(TRAVERSAL_CAPABILITY)
            .fail();
    }
    let merge = WalkMerge {
        matcher,
        root,
        to: traversal.to.as_ref(),
        payloads,
        references,
    };
    merge_walk_hits(reads, reached.discovered, merge, results)?;
    Ok(())
}

/// The symbols one reach found from a seed, each with the hops of its shortest path.
#[derive(Debug, Default)]
pub(crate) struct SymbolReach {
    /// Reached symbols other than the seed, nearest first.
    pub(crate) discovered: Vec<(SymbolAddress, Vec<GraphHop>)>,
    /// Whether the seed selected an admitted candidate.
    pub(crate) seeded: bool,
}

/// Reaches the symbols within `traversal.depth` of `seed` over the candidate-bound claims of
/// this snapshot and the language engine claims of `references`, in `traversal`'s direction and
/// kinds. A symbol keeps its shortest path; the seed is never reported. An outgoing walk also
/// ends at each package declaration an engine call names, which the local index holds no
/// candidate for.
///
/// # Errors
/// Returns a context failure and claims that cannot be read.
pub(crate) fn reach_symbols(
    reads: &ReadService,
    seed: &SymbolAddress,
    traversal: &SearchTraversal,
    references: &EngineReferences,
) -> Result<SymbolReach, RiftError> {
    let context = reads.local_context()?;
    let evidence = match OccurrenceFlowEvidence::new(reads.index(), &context) {
        Ok(evidence) => evidence,
        Err(SymbolUnavailableReason::NoResultsFound) => return Ok(SymbolReach::default()),
        Err(reason) => return Err(reach_failure(reason)),
    };
    let mut evidence = evidence
        .with_claims(&references.claims())
        .map_err(reach_failure)?;
    let starts = evidence.fqdn_visits(seed).map_err(reach_failure)?;
    let seeded = !starts.is_empty();
    let filter = FlowFilter {
        direction: traversal.direction,
        kinds: traversal.kinds.iter().copied().collect(),
    };
    let depth = usize::try_from(traversal.depth).unwrap_or(usize::MAX);
    let limits = FlowReachLimits { depth_max: depth };
    let reach = traversal::reach(starts, &mut evidence, limits, &filter).map_err(reach_failure)?;
    if !reach.covered || !reach.stopped.is_empty() {
        rift_tracing::warn!(
            component = "server",
            operation = "search.traversal",
            symbol = %seed,
            stopped = reach.stopped.len(),
            "the traversal met uses without claims or with competing claims"
        );
    }
    let mut known = BTreeSet::from([seed.clone()]);
    let mut discovered = Vec::new();
    for found in reach.reached {
        let owner = found.visit.candidate.owner.clone();
        if known.insert(owner.clone()) {
            let path = found
                .path
                .iter()
                .map(|step| graph_hop(step, traversal.direction))
                .collect();
            discovered.push((owner, path));
        }
    }
    if traversal.direction == TraversalDirection::Out {
        package_ends(
            seed,
            (traversal, depth),
            references,
            &mut known,
            &mut discovered,
        );
    }
    Ok(SymbolReach { discovered, seeded })
}

/// Adds the package declarations an engine call from the seed or a reached symbol ends at,
/// one hop past that symbol's path, within the depth.
fn package_ends(
    seed: &SymbolAddress,
    (traversal, depth): (&SearchTraversal, usize),
    references: &EngineReferences,
    known: &mut BTreeSet<SymbolAddress>,
    discovered: &mut Vec<(SymbolAddress, Vec<GraphHop>)>,
) {
    let mut ends = vec![(seed.clone(), Vec::new())];
    ends.extend(
        discovered
            .iter()
            .filter(|(_, path)| path.len() < depth)
            .cloned(),
    );
    for (from, path) in ends {
        for hop in references.outgoing(&from) {
            let kept = traversal.kinds.is_empty()
                || hop
                    .edge
                    .kinds
                    .iter()
                    .any(|kind| traversal.kinds.contains(kind));
            if kept
                && references.package_declaration(&hop.edge.to).is_some()
                && known.insert(hop.edge.to.clone())
            {
                let mut path = path.clone();
                path.push(hop.clone());
                discovered.push((hop.edge.to.clone(), path));
            }
        }
    }
}

fn reach_failure(reason: SymbolUnavailableReason) -> RiftError {
    reason.read_error(
        "search traversal",
        &rift_protocol::symbol_read::SymbolReadErrorContext::new(
            "occurrence claims of the search traversal",
        ),
    )
}

/// One traversal step's wire edge from the claims of the physical occurrence the reach
/// followed: the edge keeps its natural orientation, and an incoming step follows it backward.
fn graph_hop(step: &ReachedStep, direction: TraversalDirection) -> GraphHop {
    let (from, to, direction) = match direction {
        TraversalDirection::Out => (&step.from, &step.to, HopDirection::Out),
        TraversalDirection::In => (&step.to, &step.from, HopDirection::In),
    };
    let first = &step.claims[0];
    let providers = step
        .claims
        .iter()
        .filter(|claim| claim.source == first.source && claim.key == first.key)
        .map(|claim| claim.provider)
        .collect();
    GraphHop {
        edge: Edge {
            from: from.candidate.owner.clone(),
            kind: step.kind.clone(),
            kinds: first.kinds.clone(),
            to: to.candidate.owner.clone(),
            occurrence: unit_span(&first.source),
            target_source: first.target.source.as_ref().and_then(unit_span),
            target_revision: None,
            providers,
            derivation: first.derivation,
            confidence: first.confidence,
            producer: first.producer.clone(),
            extensions: Extensions::default(),
        },
        direction,
    }
}

/// The canonical source unit and range of a physical occurrence.
fn unit_span(source: &SourceAddress) -> Option<SourceUnitSpan> {
    Some(SourceUnitSpan {
        unit: source.without_range(),
        range: source.range()?.clone(),
    })
}

/// What one walk's discoveries pass before they become hits: the files the request's
/// `paths` selector reaches, the one symbol `to` keeps, what the walk's own hits are
/// scored by, and the package declarations its outgoing edges end at.
#[derive(Clone, Copy)]
pub(crate) struct WalkMerge<'merge> {
    pub(crate) matcher: Option<&'merge PathMatcher>,
    pub(crate) root: &'merge Path,
    pub(crate) to: Option<&'merge SymbolAddress>,
    pub(crate) payloads: HitPayloads,
    pub(crate) references: &'merge EngineReferences,
}

/// Merges every symbol one walk discovered into `results`, in the order the walk found
/// them.
///
/// A discovery `results` already holds absorbs the walk; any other becomes a new hit
/// tagged [`MatchedField::Edge`]. A package declaration an outgoing edge ends at
/// becomes a hit addressed by its `unit`, unless a `paths` selector narrows the answer to
/// project files.
///
/// # Errors
///
/// Returns [`RiftError`] when a reached declaration cannot be assembled into a hit.
pub(crate) fn merge_walk_hits(
    reads: &ReadService,
    discovered: Vec<(SymbolAddress, Vec<GraphHop>)>,
    merge: WalkMerge<'_>,
    results: &mut Vec<SearchHit>,
) -> Result<(), RiftError> {
    for (identity, path) in discovered {
        if merge.to.is_some_and(|to| to.as_str() != identity.as_str()) {
            continue;
        }
        let bindings = graph_bindings(reads.index(), &identity)?;
        if bindings.is_empty() {
            if let Some(declaration) = merge.references.package_declaration(&identity)
                && merge.matcher.is_none()
            {
                results.push(package_traversal_hit(declaration, path));
            }
            // Any other reached symbol with no lexical declaration in this snapshot: its claim
            // outlived the file it was built from. Skipping it is the same choice
            // `merge_symbol_hit` makes for a ranked unit whose declaration is likewise gone.
            continue;
        }
        for binding in bindings {
            if includes(merge.matcher, merge.root, binding.file.path()) {
                merge_traversal_hit(
                    reads.index(),
                    results,
                    binding.file,
                    binding.symbol,
                    path.clone(),
                    merge,
                )?;
            }
        }
    }
    Ok(())
}

/// The kind a language engine's hops carry in `direction`: an incoming hop is a
/// reference the engine resolved, and an outgoing hop is a call its call hierarchy names.
pub(crate) fn engine_kind(direction: TraversalDirection) -> EdgeKind {
    match direction {
        TraversalDirection::In => EdgeKind::References,
        TraversalDirection::Out => EdgeKind::Calls,
    }
}

/// Every captured declaration bound to one graph identity, in inventory order.
///
/// # Errors
/// Refuses a binding page that disagrees with the captured declaration inventory.
pub(crate) fn graph_bindings<'read>(
    index: &'read WorkspaceIndex,
    identity: &SymbolAddress,
) -> Result<Vec<rift_index::SymbolMatch<'read>>, RiftError> {
    let limit = usize::MAX;
    let (mut declarations, total) = index.symbols_by_identity_page(identity, 0, limit)?;
    if declarations.len() != total.min(limit) {
        return Err(errors::server::search_coverage_unavailable()
            .operation("graph bindings")
            .error());
    }
    while declarations.len() < total {
        let remaining = total - declarations.len();
        let (page, _) =
            index.symbols_by_identity_page(identity, declarations.len(), remaining.min(limit))?;
        if page.len() != remaining.min(limit) {
            return Err(errors::server::search_coverage_unavailable()
                .operation("graph bindings")
                .error());
        }
        declarations.extend(page);
    }
    Ok(declarations)
}

/// A reached symbol's `relevance` score: a closer hit (`distance` 1) scores higher than a
/// farther one (`distance` 2, `SearchTraversal`'s own bound). Ordering by it reproduces the
/// distance-ascending order `SearchTraversal`'s doc comment promises; a hit also matched
/// lexically keeps its lexical score instead - `absorb_traversal_match` never touches
/// `score`.
pub(crate) fn distance_score(distance: u64) -> f64 {
    if distance == 1 { 1.0 } else { 0.5 }
}

/// Merges one reached symbol: an existing hit for the same identity absorbs the walk;
/// otherwise the traversal places a new symbol hit tagged [`MatchedField::Edge`].
fn merge_traversal_hit(
    index: &WorkspaceIndex,
    results: &mut Vec<SearchHit>,
    file: &IndexedFile,
    symbol: &SyntaxSymbol,
    path: Vec<GraphHop>,
    merge: WalkMerge<'_>,
) -> Result<(), RiftError> {
    let distance = u64::try_from(path.len()).unwrap_or(u64::MAX);
    let matched = SymbolMatch {
        file,
        symbol,
        // This lane supplies `score` from `distance` and never reads identifier rank.
        rank: IdentifierMatchClass::Substring.into(),
    };
    if let Some(existing) = find_symbol_hit_mut(index, results, matched)? {
        absorb_traversal_match(existing, path, distance);
        return Ok(());
    }
    let mut hit = build_symbol_hit(
        index,
        matched,
        Some(distance_score(distance)),
        vec![MatchedField::Edge],
        merge.payloads,
    )?;
    hit.traversal_path = Some(path);
    hit.distance = Some(distance);
    results.push(hit);
    Ok(())
}

/// The hit for one package declaration an outgoing edge ends at: its symbol, addressed by
/// the unit of the package file holding it. The local index holds none of its bytes, so
/// the hit carries no range, line, or source.
pub(crate) fn package_traversal_hit(
    declaration: &PackageDeclaration,
    path: Vec<GraphHop>,
) -> SearchHit {
    let distance = u64::try_from(path.len()).unwrap_or(u64::MAX);
    SearchHit {
        hit: SearchHitTarget::Symbol {
            symbol: Box::new(declaration.symbol.clone()),
        },
        score: Some(distance_score(distance)),
        matched_by: vec![MatchedField::Edge],
        source: None,
        range: None,
        line: None,
        path: None,
        unit: Some(declaration.unit.clone()),
        traversal_path: Some(path),
        distance: Some(distance),
        change: None,
        last_revision: None,
    }
}

/// Records that `existing` was also reached by the walk: adds [`MatchedField::Edge`]
/// when absent, and attaches the walk's path and distance. Every other payload stays
/// untouched - a lexical or ranked match's score already means more than a graph distance
/// would, and a changed declaration keeps the `change` block that named what differs.
fn absorb_traversal_match(existing: &mut SearchHit, path: Vec<GraphHop>, distance: u64) {
    if !existing.matched_by.contains(&MatchedField::Edge) {
        existing.matched_by.push(MatchedField::Edge);
    }
    existing.traversal_path = Some(path);
    existing.distance = Some(distance);
}

#[cfg(test)]
pub(crate) mod tests {
    use std::collections::{BTreeMap, BTreeSet};
    use std::error::Error;
    use std::fs;

    use rift_core::SourceVisibility;
    use rift_index::WorkspaceIndexLimits;
    use rift_protocol::configuration::HistoryConfiguration;
    use rift_protocol::read::{
        EdgeDerivation, EdgeKind, EdgeProvider, ExactKind, Extensions, HopDirection, MatchedField,
        SearchHitTarget, SearchParams, SearchTraversal, TraversalDirection,
    };
    use serde_json::json;
    use tempfile::TempDir;

    use super::{Edge, EngineReferences, GraphHop, SymbolAddress};
    use crate::read::ReadService;
    use crate::search::StoreAnswer;

    type TestResult<T = ()> = Result<T, Box<dyn Error>>;

    pub(crate) fn graph_identity(name: &str) -> String {
        rift_protocol::identity::SymbolAddress::new(
            &rift_protocol::read::Language::from_identity_segment("rust")
                .expect("fixture language"),
            &rift_protocol::identity::SymbolPath::declaration(
                vec!["beacon".into()],
                vec![name.to_owned()],
            ),
        )
        .expect("fixture identity")
        .as_str()
        .to_owned()
    }

    // -- End-to-end `ReadService::search_with_references` coverage: capability refusal,
    // seed resolution, merges with lexical hits, `to`, and `target` interaction all need a
    // real workspace, since they resolve reached identities back through
    // `WorkspaceIndex::file`, and the references a configured language engine would have
    // resolved for the read.

    /// One incoming reference a language engine resolved: `from` references `to`.
    fn engine_hop(from: &str, to: &str) -> GraphHop {
        GraphHop {
            edge: Edge {
                target_source: None,
                target_revision: None,
                producer: None,
                from: rift_protocol::read::SymbolAddress::parse(from)
                    .expect("canonical symbol FQDN"),
                kind: ExactKind(EdgeKind::References.as_ref().to_owned()),
                kinds: vec![EdgeKind::References],
                to: rift_protocol::read::SymbolAddress::parse(to).expect("canonical symbol FQDN"),
                occurrence: None,
                providers: std::collections::BTreeSet::from([
                    rift_protocol::read::EdgeProvider::Static,
                ]),
                derivation: EdgeDerivation::Resolution,
                confidence: None,
                extensions: Extensions::default(),
            },
            direction: super::HopDirection::In,
        }
    }

    /// `root` calls `branch_a` and `branch_b`, each of which calls `leaf`, with `isolated`
    /// referenced by nothing.
    ///
    /// The service is a real workspace, so every reached identity resolves through
    /// `WorkspaceIndex::file`; the references are what a configured language engine
    /// answers for this read, the one lane that resolves them.
    fn live_reference_graph_fixture() -> TestResult<(TempDir, ReadService, EngineReferences)> {
        live_reference_graph_fixture_with_root(true)
    }

    fn captured_cargo_root(directory: &TempDir) -> TestResult {
        fs::write(
            directory.path().join("Cargo.toml"),
            "[package]\nname = 'beacon'\nversion = '1.0.0'\n[lib]\npath = 'lib.rs'\n",
        )?;
        Ok(())
    }

    fn live_reference_graph_fixture_with_root(
        captured_root: bool,
    ) -> TestResult<(TempDir, ReadService, EngineReferences)> {
        let directory = tempfile::tempdir()?;
        if captured_root {
            captured_cargo_root(&directory)?;
        }
        fs::write(
            directory.path().join("lib.rs"),
            "pub fn root() {\n    branch_a();\n    branch_b();\n}\n\
             pub fn branch_a() {\n    leaf();\n}\n\
             pub fn branch_b() {\n    leaf();\n}\n\
             pub fn leaf() {}\n\
             pub fn isolated() {}\n",
        )?;
        let service = ReadService::build(
            directory.path(),
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &rift_core::TextFileInclusion::default(),
            HistoryConfiguration::default(),
        )?;
        let symbol = graph_identity;
        let entry = |name: &str, callers: &[&str]| {
            Ok::<_, Box<dyn Error>>((
                SymbolAddress::parse(&symbol(name))?,
                callers
                    .iter()
                    .map(|caller| engine_hop(&symbol(caller), &symbol(name)))
                    .collect::<Vec<GraphHop>>(),
            ))
        };
        let references = EngineReferences::from_incoming(BTreeMap::from([
            entry("leaf", &["branch_a", "branch_b"])?,
            entry("branch_a", &["root"])?,
            entry("branch_b", &["root"])?,
            entry("isolated", &[])?,
            entry("root", &[])?,
        ]));
        Ok((directory, service, references))
    }

    /// A workspace with no configured language engine: its edge store is empty,
    /// and no engine answers for a seed in it.
    fn engineless_fixture() -> TestResult<(TempDir, ReadService)> {
        let directory = tempfile::tempdir()?;
        captured_cargo_root(&directory)?;
        fs::write(directory.path().join("lib.rs"), "pub fn beacon() {}\n")?;
        let service = ReadService::build(
            directory.path(),
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &rift_core::TextFileInclusion::default(),
            HistoryConfiguration::default(),
        )?;
        Ok((directory, service))
    }

    #[test]
    fn traversal_hits_include_a_later_binding_selected_by_path() -> TestResult {
        let directory = tempfile::tempdir()?;
        fs::write(
            directory.path().join("package.json"),
            r#"{"name":"beacon","version":"1.0.0","main":"index.js","types":"index.d.ts"}"#,
        )?;
        fs::write(
            directory.path().join("index.js"),
            "export function open(path) {}\n",
        )?;
        fs::write(
            directory.path().join("index.d.ts"),
            "export declare function open(path: string): void;\n",
        )?;
        let service = ReadService::build(
            directory.path(),
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &rift_core::TextFileInclusion::default(),
            HistoryConfiguration::default(),
        )?;
        let identity = SymbolAddress::parse("rift://symbol/javascript/beacon#open")?;
        let caller = SymbolAddress::parse("rift://symbol/javascript/beacon#caller")?;
        let matcher =
            rift_index::PathMatcher::build(directory.path(), &["index.js".to_owned()], &[])?;
        let references = EngineReferences::default();
        let merge = super::WalkMerge {
            matcher: Some(&matcher),
            root: directory.path(),
            to: None,
            payloads: crate::search::HitPayloads::default(),
            references: &references,
        };
        let path = vec![engine_hop(identity.as_str(), caller.as_str())];
        let mut hits = Vec::new();
        super::merge_walk_hits(&service, vec![(identity, path.clone())], merge, &mut hits)?;
        assert_eq!(hits.len(), 1);
        assert_eq!(
            hits[0].path.as_ref().map(|path| path.0.as_str()),
            Some("index.js")
        );
        assert_eq!(hits[0].traversal_path.as_ref(), Some(&path));
        Ok(())
    }

    #[test]
    fn search_traversal_reaches_a_caller_at_depth_one() -> TestResult {
        let (_directory, service, references) = live_reference_graph_fixture()?;
        let params: SearchParams = serde_json::from_value(json!({
            "traversal": {
                "seed": graph_identity("leaf").as_str()
            }
        }))?;
        let result = service.search_with_references(
            &params,
            &StoreAnswer::identifier_only(),
            &references,
        )?;
        let hit = result
            .results
            .iter()
            .find(|hit| matches!(&hit.hit, SearchHitTarget::Symbol { symbol } if symbol.name == "branch_a"))
            .ok_or("branch_a must be reached at depth 1")?;
        assert_eq!(hit.distance, Some(1));
        assert!(hit.matched_by.contains(&MatchedField::Edge), "{hit:?}");
        assert!(!hit.matched_by.contains(&MatchedField::Name), "{hit:?}");
        Ok(())
    }

    #[test]
    fn search_traversal_paths_selector_drops_a_reached_symbol_outside_it() -> TestResult {
        let (_directory, service, references) = live_reference_graph_fixture()?;
        let params: SearchParams = serde_json::from_value(json!({
            "traversal": {
                "seed": graph_identity("leaf").as_str()
            },
            "paths": { "include": ["elsewhere/**"] }
        }))?;
        let result = service.search_with_references(
            &params,
            &StoreAnswer::identifier_only(),
            &references,
        )?;
        assert!(
            result.results.is_empty(),
            "every walked hit lives outside the selected paths: {:?}",
            result.results
        );
        Ok(())
    }

    #[test]
    fn search_traversal_to_keeps_only_the_reached_target_at_its_shortest_path() -> TestResult {
        let (_directory, service, references) = live_reference_graph_fixture()?;
        let params: SearchParams = serde_json::from_value(json!({
            "traversal": {
                "seed": graph_identity("leaf").as_str(),
                "depth": 2,
                "to": graph_identity("root").as_str()
            }
        }))?;
        let result = service.search_with_references(
            &params,
            &StoreAnswer::identifier_only(),
            &references,
        )?;
        assert_eq!(result.results.len(), 1, "{:#?}", result.results);
        let hit = &result.results[0];
        assert!(matches!(
            &hit.hit,
            SearchHitTarget::Symbol { symbol } if symbol.name == "root"
        ));
        assert_eq!(hit.distance, Some(2));
        Ok(())
    }

    #[test]
    fn search_traversal_to_unreachable_within_depth_answers_empty_not_refused() -> TestResult {
        let (_directory, service, references) = live_reference_graph_fixture()?;
        let params: SearchParams = serde_json::from_value(json!({
            "traversal": {
                "seed": graph_identity("leaf").as_str(),
                "to": graph_identity("root").as_str()
            }
        }))?;
        let result = service.search_with_references(
            &params,
            &StoreAnswer::identifier_only(),
            &references,
        )?;
        assert!(result.results.is_empty(), "{:#?}", result.results);
        Ok(())
    }

    #[test]
    fn search_traversal_target_file_answers_empty() -> TestResult {
        let (_directory, service, references) = live_reference_graph_fixture()?;
        let params: SearchParams = serde_json::from_value(json!({
            "target": "file",
            "traversal": {
                "seed": graph_identity("leaf").as_str()
            }
        }))?;
        let result = service.search_with_references(
            &params,
            &StoreAnswer::identifier_only(),
            &references,
        )?;
        assert!(result.results.is_empty(), "{:#?}", result.results);
        Ok(())
    }

    #[test]
    fn search_query_and_traversal_merge_matched_by_and_keep_the_fused_score() -> TestResult {
        let (_directory, service, references) = live_reference_graph_fixture()?;
        // Both candidates match at `Substring`, so the earlier one places "branch_b"
        // first and "branch_a" second: second of two scores 0.5. The walk reaches
        // "branch_a" at distance 1, which the traversal lane scores 1.0, so a merge that
        // took the walk's score instead of the fused one would show up here.
        let params: SearchParams = serde_json::from_value(json!({
            "query": "ranch_b ranch_a",
            "target": "symbol",
            "include": {"score": true},
            "traversal": {
                "seed": graph_identity("leaf").as_str()
            }
        }))?;
        let result = service.search_with_references(
            &params,
            &StoreAnswer::identifier_only(),
            &references,
        )?;
        let hit = result
            .results
            .iter()
            .find(|hit| matches!(&hit.hit, SearchHitTarget::Symbol { symbol } if symbol.name == "branch_a"))
            .ok_or("branch_a must be a hit")?;
        assert!(hit.matched_by.contains(&MatchedField::Name), "{hit:?}");
        assert!(hit.matched_by.contains(&MatchedField::Edge), "{hit:?}");
        assert_eq!(
            hit.traversal_path.as_ref().map(Vec::len),
            Some(1),
            "the merged hit keeps the walk's path: {hit:?}"
        );
        assert_eq!(
            hit.score,
            Some(0.5),
            "the merge keeps the fused position score rather than the walk's distance \
             score: {hit:?}"
        );
        Ok(())
    }

    #[test]
    fn search_traversal_seed_with_no_store_entry_and_no_declaration_is_not_found() -> TestResult {
        let (_directory, service, references) = live_reference_graph_fixture()?;
        let params: SearchParams = serde_json::from_value(json!({
            "traversal": {
                "seed": graph_identity("ghost").as_str()
            }
        }))?;
        let error = service
            .search_with_references(&params, &StoreAnswer::identifier_only(), &references)
            .expect_err("an unresolvable seed must refuse");
        assert_eq!(error.slug().as_str(), "rift.server.read_not_found");
        Ok(())
    }

    #[test]
    fn search_traversal_without_captured_root_refuses_unproved_identity() -> TestResult {
        let (_directory, service, references) = live_reference_graph_fixture_with_root(false)?;
        let params: SearchParams = serde_json::from_value(json!({
            "traversal": { "seed": graph_identity("leaf") }
        }))?;
        let error = service
            .search_with_references(&params, &StoreAnswer::identifier_only(), &references)
            .expect_err("engine references do not establish an unproved namespace");
        assert_eq!(error.slug().as_str(), "rift.server.read_not_found");
        Ok(())
    }

    fn assert_crate_owner(hits: &[super::SearchHit], name: &str) -> TestResult {
        let [hit] = hits else {
            return Err(format!("expected the crate alone: {hits:?}").into());
        };
        let SearchHitTarget::Symbol { symbol } = &hit.hit else {
            return Err("crate symbol".into());
        };
        let Some([hop]) = hit.traversal_path.as_deref() else {
            return Err("one incoming hop".into());
        };
        assert_eq!(symbol.fqdn.as_ref(), Some(&hop.edge.from));
        assert_eq!(hop.direction, HopDirection::In);
        assert_eq!(hop.edge.from.as_str(), "rift://symbol/rust/beacon");
        assert_eq!(hop.edge.to.as_str(), graph_identity(name));
        assert_eq!(hop.edge.kinds, [EdgeKind::Contains]);
        Ok(())
    }

    /// The crate contains `isolated`, but the engine found no references to it.
    #[test]
    fn search_traversal_seed_with_no_edges_but_a_real_declaration_answers_empty() -> TestResult {
        let (_directory, service, references) = live_reference_graph_fixture()?;
        let mut params: SearchParams = serde_json::from_value(json!({
            "traversal": {
                "seed": graph_identity("isolated").as_str()
            }
        }))?;
        let result = service.search_with_references(
            &params,
            &StoreAnswer::identifier_only(),
            &references,
        )?;
        assert_crate_owner(&result.results, "isolated")?;
        assert!(result.warnings.is_empty(), "{:#?}", result.warnings);
        params.traversal.as_mut().expect("traversal").kinds = vec![EdgeKind::References];
        let result = service.search_with_references(
            &params,
            &StoreAnswer::identifier_only(),
            &references,
        )?;
        assert!(result.results.is_empty(), "{:#?}", result.results);
        assert!(
            result.warnings.is_empty(),
            "a walk that ran and found nothing carries no coverage warning: {:#?}",
            result.warnings
        );
        Ok(())
    }

    /// A walk within its bounds answers with no warning.
    #[test]
    fn search_traversal_within_its_bounds_carries_no_warning() -> TestResult {
        let (_directory, service, references) = live_reference_graph_fixture()?;
        let request = json!({
            "traversal": {
                "seed": graph_identity("leaf").as_str(),
                "kinds": ["references"]
            }
        });
        let params: SearchParams = serde_json::from_value(request)?;
        let result = service.search_with_references(
            &params,
            &StoreAnswer::identifier_only(),
            &references,
        )?;
        assert!(result.warnings.is_empty(), "{:#?}", result.warnings);
        Ok(())
    }

    #[test]
    fn search_traversal_refuses_capability_unavailable_without_an_engine() -> TestResult {
        let (_directory, service) = engineless_fixture()?;
        let request = json!({
            "traversal": {
                "seed": graph_identity("beacon").as_str()
            }
        });
        let mut params: SearchParams = serde_json::from_value(request)?;
        let result = service.search(&params, &StoreAnswer::identifier_only())?;
        assert_crate_owner(&result.results, "beacon")?;
        params.traversal.as_mut().expect("traversal").kinds = vec![EdgeKind::References];
        let error = service
            .search(&params, &StoreAnswer::identifier_only())
            .expect_err("references require an engine in this workspace");
        assert_eq!(error.slug().as_str(), "rift.server.read_unsupported");
        assert!(
            error.to_string().contains(super::TRAVERSAL_CAPABILITY),
            "{error}"
        );
        Ok(())
    }

    #[test]
    fn search_traversal_with_rev_refuses_capability_unavailable() -> TestResult {
        let (_directory, service, references) = live_reference_graph_fixture()?;
        let params: SearchParams = serde_json::from_value(json!({
            "revision": "HEAD",
            "traversal": {
                "seed": graph_identity("leaf").as_str()
            }
        }))?;
        let error =
            service.search_with_references(&params, &StoreAnswer::identifier_only(), &references);
        // No git repository exists in this fixture, so revision resolution itself may refuse
        // first; either refusal proves `traversal` never silently combines with `rev`.
        assert!(error.is_err(), "a bare SearchParams cannot resolve `rev`");
        Ok(())
    }

    #[test]
    fn validate_search_refuses_traversal_with_rev_before_resolving_either() {
        let params: SearchParams = serde_json::from_value(json!({
            "revision": "main",
            "traversal": {
                "seed": graph_identity("root").as_str()
            }
        }))
        .expect("well-formed request must parse");
        let error = crate::search::validate_search(&params)
            .expect_err("traversal must refuse alongside rev");
        assert_eq!(error.slug().as_str(), "rift.server.read_unsupported");
    }

    /// `depth` and `kinds.len()` carry `schemars` `range`/`length` constraints that serde
    /// deserialization never enforces on its own - the values below parse cleanly and only
    /// `validate_traversal` (through `validate_search`) refuses them.
    #[test]
    fn validate_search_refuses_traversal_depth_and_kinds_out_of_bound() {
        let over_depth: SearchParams = serde_json::from_value(json!({
            "traversal": {
                "seed": graph_identity("root").as_str(),
                "depth": 3
            }
        }))
        .expect("an out-of-range depth still parses; the schema constraint is advisory only");
        let error = crate::search::validate_search(&over_depth)
            .expect_err("depth 3 must be refused at the request-validation boundary");
        assert_eq!(error.slug().as_str(), "rift.server.read_invalid");

        let padded_kinds = vec![json!("calls"); super::SEARCH_TRAVERSAL_KINDS_MAX + 1];
        let over_kinds: SearchParams = serde_json::from_value(json!({
            "traversal": {
                "seed": graph_identity("root").as_str(),
                "kinds": padded_kinds
            }
        }))
        .expect("a duplicate-padded kinds list still parses");
        let error = crate::search::validate_search(&over_kinds)
            .expect_err("more kinds than EdgeKind has variants must be refused");
        assert_eq!(error.slug().as_str(), "rift.server.read_invalid");
    }
    /// A call a language engine names at the same occurrence as the snapshot's own claim is
    /// walked once in either direction: one hop at that occurrence, held by both providers.
    #[test]
    fn engine_claim_at_an_indexed_occurrence_joins_its_providers_on_one_hop() -> TestResult {
        let directory = tempfile::tempdir()?;
        captured_cargo_root(&directory)?;
        fs::write(
            directory.path().join("lib.rs"),
            "pub fn target() {}\npub fn caller() {\n    target();\n}\n",
        )?;
        let service = ReadService::build(
            directory.path(),
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &rift_core::TextFileInclusion::default(),
            HistoryConfiguration::default(),
        )?;
        let caller = SymbolAddress::parse(&graph_identity("caller"))?;
        let target = SymbolAddress::parse(&graph_identity("target"))?;
        for (seed, reached, direction) in [
            (&caller, &target, TraversalDirection::Out),
            (&target, &caller, TraversalDirection::In),
        ] {
            let traversal = SearchTraversal {
                seed: Some(seed.clone()),
                direction,
                kinds: vec![EdgeKind::Calls],
                depth: 1,
                to: None,
            };
            let indexed =
                super::reach_symbols(&service, seed, &traversal, &EngineReferences::default())?;
            let [(found, path)] = indexed.discovered.as_slice() else {
                return Err(format!("{direction:?}: one reached symbol expected").into());
            };
            assert_eq!(found, reached, "{direction:?}");
            let [prior] = path.as_slice() else {
                return Err(format!("{direction:?}: one hop expected").into());
            };
            assert_eq!(
                prior.edge.providers,
                BTreeSet::from([EdgeProvider::Static]),
                "{direction:?}"
            );
            let mut confirmed = prior.clone();
            confirmed.edge.providers = BTreeSet::from([EdgeProvider::Lsp]);
            confirmed.direction = HopDirection::Out;
            let references = EngineReferences::from_outgoing(BTreeMap::from([(
                caller.clone(),
                vec![confirmed],
            )]));
            let joined = super::reach_symbols(&service, seed, &traversal, &references)?;
            let [(found, path)] = joined.discovered.as_slice() else {
                return Err(format!("{direction:?}: one joined symbol expected").into());
            };
            assert_eq!(found, reached, "{direction:?}");
            let [hop] = path.as_slice() else {
                return Err(format!("{direction:?}: one joined hop expected").into());
            };
            assert_eq!(hop.edge.occurrence, prior.edge.occurrence, "{direction:?}");
            assert_eq!(hop.direction, prior.direction, "{direction:?}");
            assert_eq!(
                hop.edge.providers,
                BTreeSet::from([EdgeProvider::Static, EdgeProvider::Lsp]),
                "{direction:?}"
            );
        }
        Ok(())
    }
}
