//! Enclosing declarations and inferred modules retained by source unit.

use crate::EnclosingDefinitions;
use rift_core::{DeclarationBinding, SourceUnitId};
use rift_protocol::identity::{SymbolFqdn, SymbolPath};
use rift_provider::NormalizedGraph;
use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;
use std::sync::Arc;

/// Each unit's definition ranges, resolving which definition encloses one reference
/// occurrence.
///
/// Built once from every contribution [`NormalizedGraph::records`] holds that carries a
/// `Contribution::source` binding - only a definition's own declaring contribution sets
/// that binding, so this is exactly the set of definitions with a placeable range.
/// Complexity is proportional to the graph's own record and contribution count, both
/// already bounded by [`PublicationLimits`](rift_provider::PublicationLimits).
#[derive(Debug)]
pub(crate) struct UnitDefinitions {
    publication: std::sync::Weak<rift_provider::PublicationSet>,
    pub(crate) spans: DefinitionSpans,
    pub(crate) edge_modules: BTreeMap<SourceUnitId, SymbolFqdn>,
}

#[derive(Debug)]
pub(crate) struct DefinitionSpans(BTreeMap<SourceUnitId, Arc<EnclosingDefinitions<SymbolFqdn>>>);

/// Admitted syntax rows for each physical unit and the previous checked definition spans.
#[derive(Debug, Default)]
pub(crate) struct DefinitionReuse {
    pub(crate) previous: Option<Arc<UnitDefinitions>>,
    pub(crate) current: BTreeMap<SourceUnitId, (Range<usize>, bool)>,
}

#[cfg(test)]
thread_local! {
    pub(crate) static DEFINITION_BUILDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

impl UnitDefinitions {
    pub(crate) fn build(graph: &NormalizedGraph) -> Self {
        #[cfg(test)]
        DEFINITION_BUILDS.set(DEFINITION_BUILDS.get() + 1);
        Self::collect(graph, 0..graph.record_count(), None)
    }

    fn collect(
        graph: &NormalizedGraph,
        positions: impl IntoIterator<Item = usize>,
        units: Option<&BTreeSet<SourceUnitId>>,
    ) -> Self {
        let mut by_unit: BTreeMap<SourceUnitId, Vec<(u64, u64, SymbolFqdn)>> = BTreeMap::new();
        let mut namespaces = BTreeMap::<SourceUnitId, (SymbolFqdn, usize)>::new();
        let mut declared_edge_modules = BTreeMap::<SourceUnitId, SymbolFqdn>::new();
        let rust = rift_syntax::ShippedLanguage::Rust.language();
        let python = rift_syntax::ShippedLanguage::Python.language();
        // A Rust source module shares its record with the `mod` item of its parent file,
        // so only its own whole-file contribution is classified as the module.
        let rust_source_module = |facts: &rift_core::PortableSymbolFacts| {
            facts.language() == &rust
                && rift_syntax::RustSymbolKind::Module.matches(&facts.kind().0)
                && rift_syntax::RustSourceModule::parse(facts.qualified_name()).is_some()
        };
        for position in positions {
            let Some((_, Some(identity))) = graph.record_state(position) else {
                continue;
            };
            // The module classification and parent identity belong to the entire record.
            let contributions = graph.record_member_facts(position);
            let mut declared = None;
            for (binding, facts) in contributions
                .clone()
                .filter_map(|(binding, facts)| Some((binding?, facts)))
                .filter(|(binding, _)| units.is_none_or(|units| units.contains(binding.unit())))
            {
                let range = binding.range();
                let python_module = *declared.get_or_insert_with(|| {
                    contributions
                        .clone()
                        .filter_map(|(_, facts)| facts)
                        .any(|facts| facts.language() == &python && facts.kind().0 == "module")
                });
                if python_module || facts.is_some_and(rust_source_module) {
                    // The module owns occurrences outside its declarations. An exact
                    // declaration keeps its owner when its range covers the whole unit,
                    // such as a Rust function written as the whole source file.
                    declared_edge_modules.insert(binding.unit().clone(), identity.clone());
                    continue;
                }
                namespaces
                    .entry(binding.unit().clone())
                    .and_modify(|(first, shared)| {
                        *shared = shared_namespace_len(first, identity, *shared);
                    })
                    .or_insert_with(|| (identity.clone(), identity.path().module().len()));
                by_unit.entry(binding.unit().clone()).or_default().push((
                    range.start(),
                    range.end(),
                    identity.clone(),
                ));
            }
        }
        let by_unit = by_unit
            .into_iter()
            .map(|(unit, spans)| (unit, Arc::new(EnclosingDefinitions::new(spans))))
            .collect();
        let mut edge_modules = namespaces
            .into_iter()
            .filter_map(|(unit, (address, shared))| {
                if shared == 0 {
                    return None;
                }
                let path = address.path();
                let namespace = if shared == path.module().len() {
                    path.with_declarations(Vec::new())
                } else {
                    SymbolPath::from_module(path.module()[..shared].to_vec())
                };
                let module = address.with_path(&namespace).ok()?;
                Some((unit, module))
            })
            .collect::<BTreeMap<_, _>>();
        edge_modules.extend(declared_edge_modules);
        Self {
            publication: Arc::downgrade(graph.publications()),
            spans: DefinitionSpans(by_unit),
            edge_modules,
        }
    }

    pub(crate) fn reuse(graph: &NormalizedGraph, input: &DefinitionReuse) -> Option<Self> {
        let previous = input.previous.as_ref()?;
        let mut dirty = graph.carried_units_from(&previous.publication)?.clone();
        for (unit, (rows, carried)) in &input.current {
            if *carried {
                continue;
            }
            dirty.insert(unit.clone());
            for ordinal in rows.clone() {
                let record = graph.syntax_record_position(ordinal)?;
                // A changed contribution can alter the module classification of the
                // whole record, including its other physical declarations.
                for (source, _) in graph.record_member_facts(record) {
                    dirty.insert(source?.unit().clone());
                }
            }
        }
        if dirty.len() > 128 && dirty.len() > input.current.len() / 4 {
            return None;
        }
        let mut positions = BTreeSet::new();
        for unit in &dirty {
            // A removed unit has no spans in this publication.
            let Some((rows, _)) = input.current.get(unit) else {
                continue;
            };
            for ordinal in rows.clone() {
                positions.insert(graph.syntax_record_position(ordinal)?);
            }
        }
        let mut current = Self::collect(graph, positions, Some(&dirty));
        let carries =
            |unit: &SourceUnitId| input.current.contains_key(unit) && !dirty.contains(unit);
        current.spans.0.extend(
            previous
                .spans
                .0
                .iter()
                .filter(|(unit, _)| carries(unit))
                .map(|(unit, spans)| (unit.clone(), Arc::clone(spans))),
        );
        current.edge_modules.extend(
            previous
                .edge_modules
                .iter()
                .filter(|(unit, _)| carries(unit))
                .map(|(unit, module)| (unit.clone(), module.clone())),
        );
        rift_tracing::info!(
            component = "analysis",
            operation = "analysis.edge_definitions",
            dirty_units = dirty.len(),
            units = input.current.len(),
            "Reused captured definition ranges"
        );
        Some(current)
    }

    pub(crate) fn retained_heap<T: get_size2::GetSizeTracker>(&self, tracker: T) -> (usize, T) {
        use get_size2::GetSize as _;
        let mut tracker = tracker;
        let publication = if self.publication.strong_count() == 0
            && tracker.track(self.publication.as_ptr().cast::<()>())
        {
            std::mem::size_of::<rift_provider::PublicationSet>() + 2 * std::mem::size_of::<usize>()
        } else {
            0
        };
        let (spans, tracker) = self.spans.0.get_heap_size_with_tracker(tracker);
        let (modules, tracker) = self.edge_modules.get_heap_size_with_tracker(tracker);
        (
            publication.saturating_add(spans).saturating_add(modules),
            tracker,
        )
    }

    pub(crate) fn enclosing_owner(&self, occurrence: &DeclarationBinding) -> Option<&SymbolFqdn> {
        let range = occurrence.range();
        self.spans
            .0
            .get(occurrence.unit())?
            .resolve(range.start(), range.end())
    }

    #[cfg(test)]
    pub(crate) fn shares_spans(&self, other: &Self, unit: &SourceUnitId) -> bool {
        self.spans
            .0
            .get(unit)
            .zip(other.spans.0.get(unit))
            .is_some_and(|(left, right)| Arc::ptr_eq(left, right))
    }
}

/// Number of leading namespace components the unit's declarations share.
pub(crate) fn shared_namespace_len(first: &SymbolFqdn, next: &SymbolFqdn, limit: usize) -> usize {
    if first.namespace() != next.namespace() || first.language() != next.language() {
        return 0;
    }
    let first = first.path();
    let next = next.path();
    if first.is_file() || next.is_file() {
        // A shared directory cannot identify a source file.
        return if first.is_file() == next.is_file() && first.module() == next.module() {
            limit
        } else {
            0
        };
    }
    first.module()[..limit]
        .iter()
        .zip(next.module())
        .take_while(|(left, right)| left == right)
        .count()
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Arc;

    use rift_core::{
        Contribution, ContributionKey, ContributionOrigin, DeclarationBinding, ExactKind,
        IndexRevision, Language, PortableSymbolFacts, ProviderId, ProviderRevision,
        ProviderSymbolId, SourceApplicability, SourceKind, SourceLocation, SourcePath, SourceRange,
        SourceResolverId, SourceRevision, SourceUnitId, TreeRevision,
    };
    use rift_protocol::identity::SymbolFqdn;
    use rift_provider::{
        NormalizedGraph, Normalizer, ProviderPublication, PublicationLimits, PublicationSet,
    };

    use super::UnitDefinitions;
    fn provider(value: &str) -> ProviderId {
        ProviderId::new(value).expect("fixture provider identity")
    }

    fn source_unit(path: &str) -> SourceUnitId {
        SourceUnitId::new(
            SourceResolverId::new("project").expect("fixture resolver identity"),
            SourcePath::new(path).expect("fixture source path"),
        )
        .expect("fixture source unit")
    }

    fn binding(path: &str, start: u64, end: u64) -> DeclarationBinding {
        DeclarationBinding::new(
            source_unit(path),
            SourceRange::new(start, end).expect("fixture range"),
        )
    }

    fn exact() -> SourceApplicability {
        SourceApplicability::Exact {
            source_revision: SourceRevision::new(1).expect("fixture source revision"),
            tree_revision: TreeRevision::new(1).expect("fixture tree revision"),
        }
    }

    fn authored_origin() -> ContributionOrigin {
        ContributionOrigin::new(
            Some(SourceLocation::Project { package: None }),
            SourceKind::Authored,
        )
        .expect("fixture origin")
    }

    fn fixture_symbol(name: &str) -> SymbolFqdn {
        let identity = rift_protocol::identity::SymbolFqdn::new(
            rift_protocol::identity::SymbolNamespace::Local,
            &Language {
                name: "rust".to_owned(),
                dialect: None,
            },
            &rift_protocol::identity::SymbolPath::declaration(
                vec!["fixture".to_owned()],
                vec![name.to_owned()],
            ),
        )
        .expect("canonical fixture identity");
        SymbolFqdn::parse(identity.as_str()).expect("fixture symbol")
    }

    /// One definition contribution: an established identity, anchored at `range` in `path`.
    fn definition(symbol: &str, identity: &str, path: &str, range: (u64, u64)) -> Contribution {
        definition_with_anchor(symbol, Some(identity), path, range)
    }

    fn definition_with_anchor(
        symbol: &str,
        anchor: Option<&str>,
        path: &str,
        range: (u64, u64),
    ) -> Contribution {
        let name = anchor.unwrap_or(symbol);
        let facts = PortableSymbolFacts::new(
            Language {
                name: "rust".to_owned(),
                dialect: None,
            },
            name,
            name,
            ExactKind("function".to_owned()),
        );
        let mut builder = Contribution::builder(
            ContributionKey::new(
                provider("syntax"),
                ProviderRevision::new(1).expect("fixture provider revision"),
                ProviderSymbolId::new(symbol).expect("fixture provider symbol"),
            ),
            exact(),
            facts,
            authored_origin(),
        )
        .source(binding(path, range.0, range.1));
        if let Some(anchor) = anchor {
            builder = builder.identity_anchor(SymbolFqdn::parse(anchor).expect("fixture FQDN"));
        }
        builder.build().expect("fixture definition contribution")
    }

    fn graph(contributions: Vec<Contribution>) -> NormalizedGraph {
        let publication = ProviderPublication::new(
            provider("syntax"),
            ProviderRevision::new(1).expect("fixture provider revision"),
            contributions,
            PublicationLimits::default(),
        )
        .expect("fixture publication");
        let publications = Arc::new(
            PublicationSet::empty(PublicationLimits::default())
                .replaced(publication)
                .expect("fixture publication set"),
        );
        Normalizer::normalize(
            IndexRevision::new(1).expect("fixture index revision"),
            SourceRevision::new(1).expect("fixture source revision"),
            TreeRevision::new(1).expect("fixture tree revision"),
            &publications,
            None,
        )
        .expect("fixture normalized graph")
    }

    #[test]
    fn regrouped_definitions_rebuild_other_units_that_share_an_anchor() {
        use super::{DefinitionReuse, UnitDefinitions};
        let scope = |revision| {
            (
                ProviderRevision::new(revision).expect("provider revision"),
                SourceRevision::new(revision).expect("source revision"),
                TreeRevision::new(revision).expect("tree revision"),
            )
        };
        let publication = |revision, joined| {
            let current = scope(revision);
            let capture = |path, rows: Vec<Contribution>| {
                rift_provider::SourceBlock::new(
                    &provider("syntax"),
                    &source_unit(path),
                    current,
                    rows.into_iter()
                        .map(|row| {
                            row.at_exact_revision((scope(1).1, scope(1).2), current)
                                .expect("exact scope")
                        })
                        .collect(),
                )
                .expect("source block")
            };
            let (left, right, other) = (
                fixture_symbol("Left"),
                fixture_symbol("Right"),
                fixture_symbol("Other"),
            );
            let blocks = vec![
                capture(
                    "changed.rs",
                    vec![
                        definition("a", left.as_str(), "changed.rs", (1, 2)),
                        definition(
                            "b",
                            right.as_str(),
                            "changed.rs",
                            if joined { (1, 2) } else { (3, 4) },
                        ),
                    ],
                ),
                capture(
                    "shared.rs",
                    vec![definition("c", left.as_str(), "shared.rs", (1, 2))],
                ),
                capture(
                    "stable.rs",
                    vec![definition("d", other.as_str(), "stable.rs", (1, 2))],
                ),
            ];
            let limits = PublicationLimits::default();
            let provider = ProviderPublication::from_source_blocks(
                provider("syntax"),
                current,
                blocks,
                limits,
                None,
            )
            .expect("provider");
            Arc::new(
                PublicationSet::empty(limits)
                    .replaced(provider)
                    .expect("publication"),
            )
        };
        let graph = |revision, set: &Arc<PublicationSet>, previous: Option<&NormalizedGraph>| {
            Normalizer::normalize(
                IndexRevision::new(revision).expect("revision"),
                scope(revision).1,
                scope(revision).2,
                set,
                previous,
            )
            .expect("graph")
        };
        let previous = graph(1, &publication(1, false), None);
        let held = Arc::new(UnitDefinitions::build(&previous));
        let now = graph(2, &publication(2, true), Some(&previous));
        assert_eq!(now.group_work(), ("regrouped_binding_merge", 1));
        let result = UnitDefinitions::reuse(
            &now,
            &DefinitionReuse {
                previous: Some(Arc::clone(&held)),
                current: BTreeMap::from([
                    (source_unit("changed.rs"), (0..2, false)),
                    (source_unit("shared.rs"), (2..3, true)),
                    (source_unit("stable.rs"), (3..4, true)),
                ]),
            },
        )
        .expect("unaffected ranges carry");
        assert!(held.shares_spans(&result, &source_unit("stable.rs")));
        assert!(!held.shares_spans(&result, &source_unit("shared.rs")));
        assert_eq!(
            result.edge_modules,
            UnitDefinitions::build(&now).edge_modules
        );
    }

    #[test]
    fn edge_module_keeps_only_shared_qualified_segments() {
        let path = "src/lib.rs";
        let unit = source_unit(path);
        let cases = [
            (
                "rift://symbol/local/~/rust/crate/a%2Fb#one",
                "rift://symbol/local/~/rust/crate/a%2Fb#two/child",
                Some("rift://symbol/local/~/rust/crate/a%2Fb"),
            ),
            (
                "rift://symbol/local/~/rust/crate/mod#one",
                "rift://symbol/local/~/rust/crate/modx#two",
                Some("rift://symbol/local/~/rust/crate"),
            ),
            (
                "rift://symbol/local/~/rust/crate#one",
                "rift://symbol/local/~/rust/crate/child#two",
                Some("rift://symbol/local/~/rust/crate"),
            ),
            (
                "rift://symbol/local/~/rust/one#item",
                "rift://symbol/local/~/rust/two#item",
                None,
            ),
            (
                "rift://symbol/local/~/rust/crate#one",
                "rift://symbol/local@other/~/rust/crate#two",
                None,
            ),
            (
                "rift://symbol/local/~/rust/crate#one",
                "rift://symbol/local/~/python/crate#two",
                None,
            ),
            (
                "rift://symbol/npm/@types/node/~/typescript/node#one",
                "rift://symbol/npm/@types/node/~/typescript/node#two",
                Some("rift://symbol/npm/@types/node/~/typescript/node"),
            ),
            (
                "rift://symbol/stdlib/cpython/~/python/builtins#one",
                "rift://symbol/stdlib/cpython/~/python/builtins#two",
                Some("rift://symbol/stdlib/cpython/~/python/builtins"),
            ),
            (
                "rift://symbol/local/~/typescript/@file/src/lib.ts#one",
                "rift://symbol/local/~/typescript/@file/src/lib.ts#two/child",
                Some("rift://symbol/local/~/typescript/@file/src/lib.ts"),
            ),
            (
                "rift://symbol/local/~/typescript/@file/src/lib.ts#one",
                "rift://symbol/local/~/typescript/@file/src/main.ts#two",
                None,
            ),
            (
                "rift://symbol/local/~/typescript/@file/src/lib.ts#one",
                "rift://symbol/local/~/typescript/src/lib.ts#two",
                None,
            ),
        ];
        for (left, right, expected) in cases {
            let graph = graph(vec![
                definition("left", left, path, (0, 4)),
                definition("right", right, path, (5, 9)),
            ]);
            assert_eq!(
                UnitDefinitions::build(&graph)
                    .edge_modules
                    .get(&unit)
                    .map(SymbolFqdn::as_str),
                expected
            );
        }
        let graph = graph(vec![
            definition("left", "rift://symbol/local/~/rust/crate#one", path, (0, 4)),
            definition_with_anchor("right", None, path, (5, 9)),
        ]);
        assert_eq!(
            UnitDefinitions::build(&graph)
                .edge_modules
                .get(&unit)
                .map(SymbolFqdn::as_str),
            Some("rift://symbol/local/~/rust/crate")
        );
    }

    #[test]
    fn definition_spans_count_the_publication_only_once_it_is_released() {
        let normalized = graph(vec![definition(
            "alpha",
            fixture_symbol("alpha").as_str(),
            "src/lib.rs",
            (0, 40),
        )]);
        let definitions = super::UnitDefinitions::build(&normalized);
        let (held, _) = definitions.retained_heap(get_size2::StandardTracker::new());
        assert!(held > 0, "one unit keeps its definition spans");
        drop(normalized);
        let (released, _) = definitions.retained_heap(get_size2::StandardTracker::new());
        assert_eq!(
            released - held,
            std::mem::size_of::<PublicationSet>() + 2 * std::mem::size_of::<usize>(),
        );
    }

    #[test]
    fn enclosing_definition_resolution_picks_the_innermost_definition() {
        let graph = graph(vec![
            definition(
                "outer",
                fixture_symbol("outer").as_str(),
                "src/lib.rs",
                (0, 60),
            ),
            definition(
                "inner",
                fixture_symbol("inner").as_str(),
                "src/lib.rs",
                (10, 40),
            ),
            definition(
                "helper",
                fixture_symbol("helper").as_str(),
                "src/lib.rs",
                (60, 80),
            ),
        ]);
        let definitions = UnitDefinitions::build(&graph);
        assert_eq!(
            definitions.enclosing_owner(&binding("src/lib.rs", 20, 25)),
            Some(&fixture_symbol("inner"))
        );
        assert_eq!(
            definitions.edge_modules.get(&source_unit("src/lib.rs")),
            Some(&SymbolFqdn::parse("rift://symbol/local/~/rust/fixture").expect("module"))
        );
    }
}
