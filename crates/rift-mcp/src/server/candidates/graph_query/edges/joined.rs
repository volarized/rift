//! Library symbols that the project's own analysis and a language engine both found.
//!
//! Analysis names a symbol as the project writes it, and an engine names its declaration:
//! `std/vec#Vec` and `alloc/vec#Vec` at one use. Both mean one symbol, so an answer shows one
//! target. What joins them comes from the project and the engine alone, so an
//! answer has the same targets whatever the global index does.

use std::collections::BTreeMap;

use rift_dependency::DependencyContext;
use rift_protocol::identity::{
    SourceAddress, SourceTarget, SymbolAddress, SymbolAddressNamespace, SymbolNamespace,
};
use rift_protocol::index::StoredEdge;
use rift_protocol::occurrence::{OccurrenceTarget, StoredOccurrence};
use rift_protocol::read::{EdgeDerivation, EdgeProvider, ExactKind};
use rift_protocol::revision::Revision;

use super::targets::{TargetOwners, is_name_only};

/// One use of a symbol: its file and occurrence, with the relation for edge answers.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
struct UsePlace {
    path: String,
    occurrence: String,
    kind: Option<ExactKind>,
}

impl UsePlace {
    fn of_record(record: &StoredOccurrence) -> Option<Self> {
        Some(Self {
            path: file_path(&record.source)?.to_owned(),
            occurrence: record.key.clone(),
            kind: Some(record.kind.clone()),
        })
    }

    /// The place of `edge`, with the occurrence spelled as the captured uses spell theirs.
    fn of_edge(edge: &StoredEdge) -> Option<Self> {
        let span = edge.occurrence.as_ref()?;
        Some(Self {
            path: file_path(&span.unit)?.to_owned(),
            occurrence: format!("{}-{}", span.range.start, span.range.end),
            kind: Some(edge.kind.clone()),
        })
    }
}

fn file_path(source: &SourceAddress) -> Option<&str> {
    match source.target() {
        SourceTarget::Path(path) => Some(path),
        SourceTarget::Key(_) | SourceTarget::Url(_) => None,
    }
}

/// A declaration of a library release that a language engine found.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct EngineTarget {
    pub(super) symbol: SymbolAddress,
    pub(super) revision: Revision,
    pub(super) source: Option<SourceAddress>,
}

impl EngineTarget {
    /// The library declaration an engine claim names; none for a claim of the project's own
    /// analysis, or one that ends in the project.
    fn of(
        provider: EdgeProvider,
        symbol: &SymbolAddress,
        revision: Option<&Revision>,
    ) -> Option<Self> {
        match provider {
            EdgeProvider::Engine | EdgeProvider::Lsp => {}
            EdgeProvider::Static => return None,
        }
        let revision = revision?;
        matches!(
            revision.owner()?,
            SymbolNamespace::Runtime { .. } | SymbolNamespace::Package { .. }
        )
        .then(|| Self {
            symbol: symbol.clone(),
            revision: revision.clone(),
            source: None,
        })
    }

    /// Whether this declaration is what `written` names: the same item, with the types that
    /// hold it, of the library `owner` at the same release.
    ///
    /// The module can differ, because a library can export an item from several modules. A
    /// renamed export differs in the item, so it stays a target of its own.
    fn is_same_item(
        &self,
        written: &SymbolAddress,
        owner: &SymbolAddressNamespace,
        release: Option<&Revision>,
    ) -> bool {
        let (written_path, found_path) = (written.path(), self.symbol.path());
        let is_same_name = !written_path.declarations().is_empty()
            && written_path.declarations() == found_path.declarations()
            && written.language() == self.symbol.language();
        let is_same_release = match (release, owner) {
            (Some(release), _) => release == &self.revision,
            (None, SymbolNamespace::Runtime { .. }) => true,
            (None, _) => written == &self.symbol,
        };
        is_same_name && is_same_release && self.revision.owner().as_ref() == Some(owner)
    }
}

/// The library declarations language engines found, by the use they stand at.
#[derive(Clone, Debug, Default)]
pub(in crate::server::candidates) struct EngineTargets {
    places: BTreeMap<UsePlace, Vec<EngineTarget>>,
    claims: BTreeMap<UsePlace, Vec<(SymbolAddress, Option<Revision>)>>,
    /// A flow groups every relation at one occurrence, as the walk does.
    flow: bool,
}

impl EngineTargets {
    /// Those among `records`.
    pub(in crate::server::candidates) fn of_records<'record>(
        records: impl IntoIterator<Item = &'record StoredOccurrence>,
    ) -> Self {
        let mut found = Self::default();
        for record in records {
            let target = &record.target;
            found.add(
                UsePlace::of_record(record),
                record.provider,
                &target.symbol,
                target.revision.as_ref(),
                target.source.as_ref(),
            );
        }
        found
    }

    /// Those among `edges`.
    pub(super) fn of_edges<'edge>(edges: impl IntoIterator<Item = &'edge StoredEdge>) -> Self {
        let mut found = Self::default();
        for edge in edges {
            found.add(
                UsePlace::of_edge(edge),
                edge.provider,
                &edge.to,
                edge.target_revision.as_ref(),
                None,
            );
        }
        found
    }

    /// The normalized engine records of a flow, joined across relation kinds.
    pub(super) fn of_flow_records<'record>(
        records: impl IntoIterator<Item = &'record StoredOccurrence>,
    ) -> Self {
        let mut found = Self {
            flow: true,
            ..Self::default()
        };
        for record in records {
            found.add(
                UsePlace::of_record(record),
                record.provider,
                &record.target.symbol,
                record.target.revision.as_ref(),
                record.target.source.as_ref(),
            );
        }
        found
    }

    fn place(&self, mut place: UsePlace) -> UsePlace {
        if self.flow {
            place.kind = None;
        }
        place
    }

    fn add(
        &mut self,
        place: Option<UsePlace>,
        provider: EdgeProvider,
        symbol: &SymbolAddress,
        revision: Option<&Revision>,
        source: Option<&SourceAddress>,
    ) {
        let Some(place) = place else {
            return;
        };
        if provider == EdgeProvider::Static {
            return;
        }
        let place = self.place(place);
        let claim = (symbol.clone(), revision.cloned());
        let claims = self.claims.entry(place.clone()).or_default();
        if !claims.contains(&claim) {
            claims.push(claim);
        }
        if let Some(mut target) = EngineTarget::of(provider, symbol, revision) {
            if self.flow {
                target.source = source.cloned();
            }
            let held = self.places.entry(place).or_default();
            if !held.contains(&target) {
                held.push(target);
            }
        }
    }

    /// The one declaration at `place` that `written` names.
    fn same_item(
        &self,
        place: &UsePlace,
        written: &SymbolAddress,
        owner: &SymbolAddressNamespace,
        release: Option<&Revision>,
    ) -> Option<&EngineTarget> {
        let mut same = self
            .places
            .get(&self.place(place.clone()))?
            .iter()
            .filter(|target| target.is_same_item(written, owner, release));
        let first = same.next()?;
        same.next().is_none().then_some(first)
    }
}

/// A library name the project writes, with the declaration a language engine found for it.
#[derive(Clone, Debug)]
struct JoinedName {
    declaration: EngineTarget,
    /// The name as the records of the project hold it.
    written: OccurrenceTarget,
}

/// The library names the project writes at uses where a language engine found the same
/// symbol.
#[derive(Clone, Debug, Default)]
pub(super) struct JoinedUses {
    /// A name that engines gave different declarations joins none of them.
    names: BTreeMap<SymbolAddress, JoinedName>,
    /// The name the project writes at each use where an engine found its declaration.
    uses: BTreeMap<UsePlace, SymbolAddress>,
    /// Retained to keep a name unchanged where an engine found another target.
    engine: EngineTargets,
}

impl JoinedUses {
    /// Joins the names `records` have by syntax alone with what `engine` found at their uses.
    pub(super) fn of<'record>(
        records: impl IntoIterator<Item = &'record StoredOccurrence>,
        engine: &EngineTargets,
        owners: &TargetOwners,
        context: &DependencyContext,
    ) -> Self {
        let mut names = BTreeMap::<SymbolAddress, Option<JoinedName>>::new();
        let mut uses = BTreeMap::<UsePlace, SymbolAddress>::new();
        let mut selected = BTreeMap::<&SymbolAddressNamespace, Option<Revision>>::new();
        if engine.places.is_empty() {
            return Self::default();
        }
        for record in records.into_iter().filter(|record| is_name_only(record)) {
            let name = &record.target.candidate.owner;
            let (Some(owner), Some(place)) = (owners.get(name), UsePlace::of_record(record)) else {
                continue;
            };
            let release = selected
                .entry(owner)
                .or_insert_with(|| selected_release(owner, context));
            let Some(found) = engine.same_item(&place, name, owner, release.as_ref()) else {
                continue;
            };
            names
                .entry(name.clone())
                .and_modify(|held| {
                    if held.as_ref().map(|held| &held.declaration) != Some(found) {
                        *held = None;
                    }
                })
                .or_insert_with(|| {
                    Some(JoinedName {
                        declaration: found.clone(),
                        written: record.target.clone(),
                    })
                });
            uses.entry(engine.place(place))
                .or_insert_with(|| name.clone());
        }
        let names = names
            .into_iter()
            .filter_map(|(name, joined)| Some((name, joined?)))
            .collect::<BTreeMap<_, _>>();
        uses.retain(|_, name| names.contains_key(name));
        Self {
            names,
            uses,
            engine: engine.clone(),
        }
    }

    /// Whether engine targets exist at this use and none names the joined declaration.
    pub(super) fn conflicts_with(&self, record: &StoredOccurrence) -> bool {
        let Some(joined) = self.names.get(&record.target.candidate.owner) else {
            return false;
        };
        let Some(place) = UsePlace::of_record(record) else {
            return false;
        };
        self.engine
            .claims
            .get(&self.engine.place(place))
            .is_some_and(|targets| {
                let agrees = |(symbol, revision): &(SymbolAddress, Option<Revision>)| {
                    symbol == &joined.declaration.symbol
                        && revision.as_ref() == Some(&joined.declaration.revision)
                };
                if self.engine.flow {
                    !targets.iter().all(agrees)
                } else {
                    !targets.iter().any(agrees)
                }
            })
    }

    pub(super) fn is_empty(&self) -> bool {
        self.names.is_empty()
    }

    /// The declaration a language engine found for the library name `written`.
    pub(super) fn declaration_of(&self, written: &SymbolAddress) -> Option<&EngineTarget> {
        self.names.get(written).map(|joined| &joined.declaration)
    }

    /// Gives `record`, what a language engine found at a use, the name the project writes
    /// there when both mean one symbol; leaves any other record unchanged. Both records then
    /// stand under one address. A use the project's analysis does not name gets the name too
    /// when that is the address of the declaration itself.
    pub(super) fn write_as_project(&self, record: &mut StoredOccurrence) {
        let target = &record.target;
        let Some(found) =
            EngineTarget::of(record.provider, &target.symbol, target.revision.as_ref())
        else {
            return;
        };
        let written =
            UsePlace::of_record(record).and_then(|place| self.uses.get(&self.engine.place(place)));
        let joined = self
            .names
            .get(written.unwrap_or(&found.symbol))
            .filter(|joined| joined.declaration == found);
        if let Some(joined) = joined {
            // A declaration already printed under its own name keeps its exact source.
            if target.symbol == joined.written.symbol && target.source.is_some() {
                return;
            }
            record.target = joined.written.clone();
            record.derivation = EdgeDerivation::Syntax;
            record.confidence = None;
        }
    }
}

/// The exact release of `owner` the project selects.
fn selected_release(
    owner: &SymbolAddressNamespace,
    context: &DependencyContext,
) -> Option<Revision> {
    let selected = context.select_release(owner, None).ok().flatten()?;
    selected.release_version().is_some().then_some(selected)
}

#[cfg(test)]
mod tests {
    use rift_dependency::{STANDARD_LIBRARY_MANAGER, StandardLibraryAnswer};
    use rift_protocol::dependencies::{PackageAvailability, PackageContextEntry, PackageSelector};
    use serde_json::json;

    use super::*;

    const RELEASE: &str = "pkg:stdlib/rust@1.98.1";
    const STD_READ: &str = "std/fs#read_to_string";
    const CORE_READ: &str = "core/fs#read_to_string";

    fn address(path: &str) -> SymbolAddress {
        SymbolAddress::parse(&format!("rift://symbol/rust/{path}")).expect("address")
    }

    /// The occurrence at the byte range `at` that reaches `path` with `kind`: what the
    /// project writes, or with a `release` what an engine found.
    fn occurrence(at: &str, kind: &str, path: &str, release: Option<&str>) -> StoredOccurrence {
        let candidate = |owner: &SymbolAddress| json!({"owner": owner, "binding": {}, "provider": "global", "member": owner});
        let caller = address("app/config#load");
        let source = "rift://source?namespace=local&project=app&worktree=main&path=src/config.rs";
        let mut target = json!({"candidate": candidate(&address(path)), "symbol": address(path)});
        if let Some(release) = release {
            target["revision"] = json!(release);
        }
        let (provider, derivation) = match release {
            Some(_) => ("engine", "resolution"),
            None => ("static", "syntax"),
        };
        serde_json::from_value(json!({
            "source": format!("{source}#{at}"),
            "key": at,
            "owner": {
                "candidate": candidate(&caller),
                "symbol": caller,
                "provider": "syntax",
                "member": "load",
                "source": format!("{source}#0-400"),
            },
            "target": target,
            "kind": kind,
            "kinds": [kind],
            "provider": provider,
            "provider_revision": 1,
            "derivation": derivation,
        }))
        .expect("occurrence")
    }

    fn written(at: &str, path: &str) -> StoredOccurrence {
        occurrence(at, "references", path, None)
    }

    fn found(at: &str, path: &str) -> StoredOccurrence {
        occurrence(at, "references", path, Some(RELEASE))
    }

    fn joined(records: &[StoredOccurrence]) -> JoinedUses {
        let mut context = DependencyContext::default();
        context.add_standard_libraries(StandardLibraryAnswer {
            entries: vec![PackageContextEntry::new(
                STANDARD_LIBRARY_MANAGER,
                "rust",
                PackageSelector::Version("1.98.1".to_owned()),
                PackageAvailability::Canonical,
            )],
            ..StandardLibraryAnswer::default()
        });
        let runtime = SymbolNamespace::Runtime {
            runtime: "rust".to_owned(),
        };
        let owners = records
            .iter()
            .map(|record| (record.target.candidate.owner.clone(), runtime.clone()))
            .collect();
        JoinedUses::of(
            records,
            &EngineTargets::of_records(records),
            &owners,
            &context,
        )
    }

    /// The addresses `records` end in, once those of one symbol stand under one name.
    fn shown(records: &[StoredOccurrence]) -> Vec<String> {
        let joined = joined(records);
        records
            .iter()
            .cloned()
            .map(|mut record| {
                joined.write_as_project(&mut record);
                let symbol = record.target.symbol.as_str();
                symbol.trim_start_matches("rift://symbol/rust/").to_owned()
            })
            .collect()
    }

    #[test]
    fn one_item_found_at_a_use_joins_the_name_written_there() {
        for (name, declaration) in [
            (STD_READ, CORE_READ),
            (CORE_READ, CORE_READ),
            // Another module of the library exports the item.
            (
                "std/collections#HashMap",
                "std/collections/hash/map#HashMap",
            ),
            ("std/vec#Vec/push", "alloc/vec#Vec/push"),
            ("std#println", "std/macros#println"),
        ] {
            let records = [written("10-20", name), found("10-20", declaration)];
            let joined = joined(&records);
            let target = joined.declaration_of(&address(name)).expect(name);
            assert_eq!(target.symbol, address(declaration));
            assert_eq!(shown(&records), [name, name]);
            let mut record = records[1].clone();
            joined.write_as_project(&mut record);
            assert!(is_name_only(&record));
            assert_eq!(record.target, records[0].target);
        }
    }

    #[test]
    fn another_item_at_a_use_stays_a_target_of_its_own() {
        for (name, declaration) in [
            // An export under another name, and one method name of two types.
            ("std/io#stdout", "std/io/stdio#stdout_locked"),
            ("std/vec#Vec/push", "alloc/string#String/push"),
        ] {
            let records = [written("10-20", name), found("10-20", declaration)];
            assert!(joined(&records).is_empty(), "{name}");
            assert_eq!(shown(&records), [name, declaration]);
        }
    }

    #[test]
    fn another_place_kind_or_release_joins_nothing() {
        let release = Some("pkg:stdlib/rust@1.98.0");
        for other in [
            found("30-40", CORE_READ),
            occurrence("10-20", "has_type", CORE_READ, Some(RELEASE)),
            occurrence("10-20", "references", CORE_READ, release),
        ] {
            let records = [written("10-20", STD_READ), other];
            assert!(joined(&records).is_empty(), "{records:?}");
        }
    }

    #[test]
    fn two_uses_on_one_line_join_each_its_own_name() {
        let records = [
            written("10-20", "std/fs#read"),
            written("30-40", "std/fs#write"),
            found("10-20", "core/fs#read"),
            found("30-40", "core/fs#write"),
        ];
        assert_eq!(
            shown(&records),
            ["std/fs#read", "std/fs#write", "std/fs#read", "std/fs#write"]
        );
    }

    #[test]
    fn a_use_only_the_engine_found_joins_the_same_address_alone() {
        let records = [
            written("10-20", CORE_READ),
            found("10-20", CORE_READ),
            found("30-40", CORE_READ),
            found("50-60", "core/fs#read"),
        ];
        let joined = joined(&records);
        let is_written = records
            .iter()
            .cloned()
            .map(|mut record| {
                joined.write_as_project(&mut record);
                is_name_only(&record)
            })
            .collect::<Vec<_>>();
        assert_eq!(is_written, [true, true, true, false]);
    }

    #[test]
    fn a_name_with_two_found_declarations_joins_neither() {
        let records = [
            written("10-20", STD_READ),
            written("30-40", STD_READ),
            found("10-20", CORE_READ),
            found("30-40", "std/sys/fs#read_to_string"),
        ];
        assert!(joined(&records).is_empty());
    }
}
