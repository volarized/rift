//! Sans-I/O aggregation for the `rift://map` resource.
//!
//! [`build_workspace_map`] turns one already-loaded [`WorkspaceIndex`] into a
//! [`WorkspaceMap`], with no filesystem or network access of its own: every fact it reports
//! is already resident in the index and its normalized graph.

use std::collections::BTreeMap;

use rift_core::ProjectPath as CoreProjectPath;
use rift_core::SourceUnitId as CoreSourceUnitId;
use rift_core::{Contribution, ContributionReference, ProviderId};
use rift_dependency::{DependencyContext, LanguageVersionKind};
use rift_index::WorkspaceIndex;
use rift_protocol::dependencies::{PackageContextEntry, REQUIREMENT_ANY};
use rift_protocol::map::{
    MapHub, MapLanguage, MapModule, MapModuleEdge, MapPackage, MapVersionKind, WorkspaceMap,
};
use rift_protocol::read::{
    ExactKind, Language, ProjectPath, SymbolAddress, SymbolKind, TreeRevision,
};
use rift_protocol::symbol_read::SymbolBinding;
use rift_provider::{NormalizedGraph, NormalizedReference, NormalizedTarget};
use rift_syntax::ShippedLanguage;

use crate::read::project_path;

/// Files and symbols credited to one directory or language while the index is walked.
#[derive(Clone, Copy, Default)]
struct FileSymbolCounts {
    files: u64,
    symbols: u64,
}

fn credit_text_files(
    index: &WorkspaceIndex,
    symbols: &BTreeMap<&CoreProjectPath, u64>,
    language_counts: &mut BTreeMap<String, (Language, FileSymbolCounts)>,
    directory_counts: &mut BTreeMap<ProjectPath, FileSymbolCounts>,
    cancelled: &dyn Fn() -> bool,
) -> Option<()> {
    let text_only = index
        .language_policy()
        .languages()
        .iter()
        .any(|entry| entry.enabled() && !entry.has_syntax());

    // `text_files` is the complete baseline content catalog: every syntax-parsed source
    // (`WorkspaceIndex::files`) is inserted into it too, alongside the plain-text files no
    // syntax provider claims. Crediting directories from `files` as well would double-count
    // every parsed source, so this is the one walk that owns directory file counts.
    for file in index.text_files() {
        if cancelled() {
            return None;
        }
        if text_only
            && let Ok(Some(entry)) = index
                .language_policy()
                .language_for_path(std::path::Path::new(file.path().as_str()))
            && entry.enabled()
            && !entry.has_syntax()
            && let Ok(language) = Language::from_identity_segment(entry.identity())
        {
            language_counts
                .entry(entry.identity().to_owned())
                .or_insert_with(|| (language, FileSymbolCounts::default()))
                .1
                .files += 1;
        }
        let declarations = symbols.get(file.path()).copied().unwrap_or_default();
        credit_directories(directory_counts, file.path(), |counts| {
            counts.files += 1;
            counts.symbols += declarations;
        });
    }
    Some(())
}

/// Builds the workspace orientation snapshot from one already-loaded index and the
/// static dependency context.
///
/// Runs once over `index.files()`, once over `index.text_files()`, once over the records
/// and once over the references of each graph the index answers from, once over the used
/// declarations, whose counts the index holds, and once over the context's entries - each
/// already bounded by the workspace's configured index limits and the resolvers' package
/// bound, so this stays proportional to what this revision already built.
pub(crate) fn build_workspace_map(
    index: &WorkspaceIndex,
    context: &DependencyContext,
    revision: TreeRevision,
    cancelled: &dyn Fn() -> bool,
) -> Option<WorkspaceMap> {
    let layers = index
        .graph_layers()
        .map(|layer| {
            (layer.graph(), move |unit: &CoreSourceUnitId| {
                layer.answers(unit)
            })
        })
        .collect::<Vec<_>>();
    let unit_paths = source_unit_paths(index, cancelled);
    let records = tree_records(&layers, cancelled)?;
    let references = tree_references(&layers, cancelled);
    if cancelled() {
        return None;
    }
    let records_by_identity = records_by_identity(&records);
    let mut language_counts: BTreeMap<String, (Language, FileSymbolCounts)> = BTreeMap::new();
    let mut directory_counts: BTreeMap<ProjectPath, FileSymbolCounts> = BTreeMap::new();
    // Each located record has one home in the syntax files. Count it there
    // before walking the full text catalog, which includes those files.
    let mut symbols = BTreeMap::<_, u64>::new();
    for record in &records {
        if cancelled() {
            return None;
        }
        if let Some(path) = record.home_path(&unit_paths) {
            *symbols.entry(path).or_default() += 1;
        }
    }
    for file in index.files() {
        if cancelled() {
            return None;
        }
        let language = file.syntax().language();
        let counts = &mut language_counts
            .entry(language.identity_segment())
            .or_insert_with(|| (language.clone(), FileSymbolCounts::default()))
            .1;
        counts.files += 1;
        counts.symbols += symbols.get(file.path()).copied().unwrap_or_default();
    }
    credit_text_files(
        index,
        &symbols,
        &mut language_counts,
        &mut directory_counts,
        cancelled,
    )?;
    drop(symbols);

    let languages = language_counts
        .into_values()
        .map(|(language, counts)| MapLanguage::indexed(language, counts.files, counts.symbols))
        .collect();
    let (hubs, referenced_symbols) = hubs(&records_by_identity, &index.usage_counts(), cancelled)?;
    let map = WorkspaceMap {
        revision,
        worktrees: Vec::new(),
        worktree_limit: None,
        languages,
        modules: module_tree(&directory_counts),
        pagination: None,
        hubs,
        referenced_symbols,
        entry_points: entry_points(&records),
        docs: docs(index),
        module_edges: module_edges(&references, &unit_paths, &records_by_identity, cancelled)?,
        packages: context
            .entries()
            .iter()
            .map(|entry| map_package(context, entry))
            .collect(),
        recommendations: Vec::new(),
        warnings: context
            .degradations()
            .iter()
            .filter(|item| matches!(item.resolver, rift_dependency::Degraded::Version(_)))
            .map(
                |item| rift_protocol::read::ReadWarning::PackageContextDegraded {
                    resolver: item.resolver.as_str().to_owned(),
                    reason: item.reason.clone(),
                },
            )
            .collect(),
    };
    (!cancelled()).then_some(map)
}

/// One context entry as the map lists it: the language version the context read for it,
/// with its kind and file, or else the version or requirement the entry states with the
/// manifest or lockfile that states it. The requirement every release admits is no stated
/// version, so it lists as `not_declared`, with no file.
pub(crate) fn map_package(context: &DependencyContext, entry: &PackageContextEntry) -> MapPackage {
    let (kind, version, file) = match context.declared_version(entry) {
        Some(declared) => (
            match declared.kind {
                LanguageVersionKind::Version => MapVersionKind::Version,
                LanguageVersionKind::Requirement => MapVersionKind::Requirement,
                LanguageVersionKind::Minimum => MapVersionKind::Minimum,
                LanguageVersionKind::Channel => MapVersionKind::Channel,
            },
            Some(declared.value.clone()),
            declared.file.clone(),
        ),
        None => match (&entry.version, &entry.requirement) {
            (Some(version), _) => (
                MapVersionKind::Version,
                Some(version.clone()),
                context.file(entry).cloned(),
            ),
            (None, Some(requirement)) => (
                MapVersionKind::Requirement,
                Some(requirement.clone()),
                context.file(entry).cloned(),
            ),
            (None, None) => (MapVersionKind::NotDeclared, None, None),
        },
    };
    let (kind, version, file) = match version {
        Some(value) if value.trim() == REQUIREMENT_ANY => (MapVersionKind::NotDeclared, None, None),
        version => (kind, version, file),
    };
    MapPackage {
        manager: entry.manager.clone(),
        name: entry.name.clone(),
        registry: entry.registry.clone(),
        kind,
        version,
        file,
        availability: entry.availability,
    }
}

fn source_unit_paths(
    index: &WorkspaceIndex,
    cancelled: &dyn Fn() -> bool,
) -> BTreeMap<CoreSourceUnitId, CoreProjectPath> {
    index
        .files()
        .take_while(|_| !cancelled())
        .filter_map(|file| {
            rift_syntax::source_unit_for_path(file.path())
                .ok()
                .map(|unit| (unit, file.path().clone()))
        })
        .collect()
}

/// One symbol record of the tree the map describes: the members its files declare, each with
/// its [`NormalizedGraph::definition_ranks`] rank.
struct TreeRecord<'graph> {
    identity: Option<&'graph SymbolAddress>,
    members: Vec<(u8, &'graph Contribution)>,
}

impl<'graph> TreeRecord<'graph> {
    /// The member that comes first by definition rank, Rust source order and provider key among those
    /// `selected` accepts.
    fn first_member(
        &self,
        selected: impl Fn(&Contribution) -> bool,
    ) -> Option<&'graph Contribution> {
        self.members
            .iter()
            .copied()
            .filter(|(_, member)| selected(member))
            .min_by_key(|&(rank, member)| {
                (
                    rank,
                    rift_provider::RustDeclarationOrder::of(member),
                    reference(member),
                )
            })
            .map(|(_, member)| member)
    }

    /// The project path this record's declaration belongs to: the file of its first member
    /// with a source binding. `None` for a record with no project-located
    /// member: a dependency or standard-library declaration, or one this revision's syntax
    /// pass never bound to a unit this workspace indexed.
    fn home_path<'paths>(
        &self,
        unit_paths: &'paths BTreeMap<CoreSourceUnitId, CoreProjectPath>,
    ) -> Option<&'paths CoreProjectPath> {
        self.first_member(|member| member.source().is_some())
            .and_then(Contribution::source)
            .and_then(|binding| unit_paths.get(binding.unit()))
    }

    /// The kind this record presents: the syntax provider's, then any other provider's.
    /// `None` when no member carries portable facts.
    fn kind(&self, syntax: &ProviderId) -> Option<&'graph ExactKind> {
        self.first_member(|member| {
            member.facts().is_some() && reference(member).provider() == syntax
        })
        .or_else(|| self.first_member(|member| member.facts().is_some()))
        .and_then(Contribution::facts)
        .map(rift_core::PortableSymbolFacts::kind)
    }

    /// Adds the members another layer declares for this symbol. That layer ranks an
    /// implementation without the type's definition, so once the definition is here the
    /// implementation ranks behind it, as in one graph over the whole tree.
    fn join(&mut self, members: Vec<(u8, &'graph Contribution)>) {
        self.members.extend(members);
        let defined = self.members.iter().any(|(_, member)| {
            !is_implementation(member)
                && member
                    .facts()
                    .is_some_and(|facts| facts.symbol_kinds().contains(&SymbolKind::Type))
        });
        for (rank, member) in &mut self.members {
            if defined && *rank == 0 && is_implementation(member) {
                *rank = 2;
            }
        }
    }
}

fn reference(member: &Contribution) -> &ContributionReference {
    member.key().reference()
}

fn is_implementation(member: &Contribution) -> bool {
    member
        .facts()
        .is_some_and(|facts| facts.kind().0 == "impl_item")
}

/// The identity a record's members anchor, with the binding it holds under. Normalization
/// makes one record of the members that share it.
fn anchor<'graph>(
    members: &[(u8, &'graph Contribution)],
) -> Option<(&'graph SymbolAddress, Option<&'graph SymbolBinding>)> {
    members
        .iter()
        .copied()
        .find_map(|(_, member)| Some((member.identity_anchor()?, member.candidate_binding())))
}

/// The symbol records of the tree `layers` hold together: each graph with the files it
/// answers for, the overlay's first.
///
/// A member declared in a file its graph does not answer for is left out, and so is a
/// record that has such members alone. Records of two layers that share one anchor are one
/// record.
fn tree_records<'graph, Answers: Fn(&CoreSourceUnitId) -> bool>(
    layers: &[(&'graph NormalizedGraph, Answers)],
    cancelled: &dyn Fn() -> bool,
) -> Option<Vec<TreeRecord<'graph>>> {
    let mut records = Vec::<TreeRecord<'graph>>::new();
    let mut above = BTreeMap::<_, usize>::new();
    for (position, (graph, answers)) in layers.iter().enumerate() {
        let below = position + 1 < layers.len();
        for row in 0..graph.record_count() {
            if cancelled() {
                return None;
            }
            let Some((_, identity)) = graph.record_state(row) else {
                continue;
            };
            let all = graph.record_contributions(row).collect::<Vec<_>>();
            let hidden = |member: &&Contribution| {
                member
                    .source()
                    .is_some_and(|source| !answers(source.unit()))
            };
            let lost = all.iter().any(hidden);
            let held = all
                .into_iter()
                .filter(|member| !hidden(member))
                .collect::<Vec<_>>();
            if lost && held.iter().all(|member| member.source().is_none()) {
                continue;
            }
            let members = graph
                .definition_ranks(&held)
                .into_iter()
                .zip(held)
                .collect::<Vec<_>>();
            if position > 0
                && let Some(&joined) = anchor(&members).and_then(|anchor| above.get(&anchor))
            {
                records[joined].join(members);
                continue;
            }
            if below && let Some(anchor) = anchor(&members) {
                above.insert(anchor, records.len());
            }
            records.push(TreeRecord { identity, members });
        }
    }
    Some(records)
}

/// The resolved references stated in the files each of `layers` answers for.
fn tree_references<'graph, Answers: Fn(&CoreSourceUnitId) -> bool>(
    layers: &[(&'graph NormalizedGraph, Answers)],
    cancelled: &dyn Fn() -> bool,
) -> Vec<&'graph NormalizedReference> {
    layers
        .iter()
        .flat_map(|(graph, answers)| {
            graph
                .references()
                .iter()
                .take_while(|_| !cancelled())
                .filter(move |reference| answers(reference.binding().unit()))
        })
        .collect()
}

/// Every record that established an identity, keyed by it. Both rankings need this
/// index, so it is built once and lent to each.
fn records_by_identity<'records, 'graph>(
    records: &'records [TreeRecord<'graph>],
) -> BTreeMap<&'graph SymbolAddress, &'records TreeRecord<'graph>> {
    records
        .iter()
        .filter_map(|record| record.identity.map(|identity| (identity, record)))
        .collect()
}

/// The module one project path belongs to: its directory, which is the last one
/// [`credit_directories`] credits. `None` for a file directly at the workspace root, which
/// credits no directory and so belongs to no listed module.
fn owning_module(path: &CoreProjectPath) -> Option<ProjectPath> {
    path.as_str()
        .rsplit_once('/')
        .map(|(directory, _)| ProjectPath(directory.to_owned()))
}

/// The modules this revision resolved a reference between, ranked by that count descending
/// with the two paths breaking ties.
///
/// Every entry is a resolved reference: no heuristic and no historical correlation
/// contributes one. A reference whose source or target is not project-located contributes
/// nothing, since a dependency or standard-library declaration is already reported by
/// `packages`. A pair whose two sides fold to one module is dropped, because a module
/// referencing itself says nothing about structure.
fn module_edges(
    references: &[&NormalizedReference],
    unit_paths: &BTreeMap<CoreSourceUnitId, CoreProjectPath>,
    records_by_identity: &BTreeMap<&SymbolAddress, &TreeRecord<'_>>,
    cancelled: &dyn Fn() -> bool,
) -> Option<Vec<MapModuleEdge>> {
    let mut counts: BTreeMap<(ProjectPath, ProjectPath), u64> = BTreeMap::new();
    for reference in references {
        if cancelled() {
            return None;
        }
        let Some(from) = unit_paths
            .get(reference.binding().unit())
            .and_then(owning_module)
        else {
            continue;
        };
        for target in reference.targets() {
            let NormalizedTarget::Symbol(identity) = target else {
                continue;
            };
            let Some(to) = records_by_identity
                .get(identity)
                .and_then(|record| record.home_path(unit_paths))
                .and_then(owning_module)
            else {
                continue;
            };
            if from == to {
                continue;
            }
            *counts.entry((from.clone(), to)).or_insert(0) += 1;
        }
    }
    let mut ranked: Vec<((ProjectPath, ProjectPath), u64)> = counts.into_iter().collect();
    ranked.sort_by(|left, right| right.1.cmp(&left.1).then_with(|| left.0.cmp(&right.0)));
    Some(
        ranked
            .into_iter()
            .map(|((from, to), references)| MapModuleEdge {
                from,
                to,
                references,
            })
            .collect(),
    )
}

#[cfg(test)]
thread_local! {
    static DIRECTORY_VISITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Credits every ancestor directory of `path`, applying `credit` to each ancestor's
/// accumulated counts. A file directly at the workspace root - no
/// `/` in its path - credits no directory, matching [`WorkspaceMap::modules`]'s scope.
fn credit_directories(
    directory_counts: &mut BTreeMap<ProjectPath, FileSymbolCounts>,
    path: &CoreProjectPath,
    credit: impl Fn(&mut FileSymbolCounts),
) {
    for (end, _) in path.as_str().match_indices('/') {
        let key = ProjectPath(path.as_str()[..end].to_owned());
        #[cfg(test)]
        DIRECTORY_VISITS.set(DIRECTORY_VISITS.get() + 1);
        credit(directory_counts.entry(key).or_default());
    }
}

/// Assembles the flat per-directory counts into the nested [`MapModule`] tree, in path order.
fn module_tree(directory_counts: &BTreeMap<ProjectPath, FileSymbolCounts>) -> Vec<MapModule> {
    let mut children_of: BTreeMap<ProjectPath, Vec<ProjectPath>> = BTreeMap::new();
    let mut roots: Vec<ProjectPath> = Vec::new();
    for path in directory_counts.keys() {
        let segments: Vec<&str> = path.0.split('/').collect();
        if segments.len() == 1 {
            roots.push(path.clone());
        } else {
            let parent = ProjectPath(segments[..segments.len() - 1].join("/"));
            children_of.entry(parent).or_default().push(path.clone());
        }
    }
    roots
        .into_iter()
        .map(|root| module_syntax_element(root, directory_counts, &children_of))
        .collect()
}

/// Builds one [`MapModule`] and its children, recursing once per directory level of `path`.
fn module_syntax_element(
    path: ProjectPath,
    counts: &BTreeMap<ProjectPath, FileSymbolCounts>,
    children_of: &BTreeMap<ProjectPath, Vec<ProjectPath>>,
) -> MapModule {
    let syntax_element_counts = counts.get(&path).copied().unwrap_or_default();
    let children = children_of
        .get(&path)
        .into_iter()
        .flatten()
        .cloned()
        .map(|child| module_syntax_element(child, counts, children_of))
        .collect();
    MapModule {
        path,
        files: syntax_element_counts.files,
        symbols: syntax_element_counts.symbols,
        children,
    }
}

/// Symbols carrying the [`SymbolKind::Entrypoint`] contribution, in identity order. The identity string files a symbol under its language then its
/// declaring path, so sorting it orders entries by path within each language.
fn entry_points(records: &[TreeRecord<'_>]) -> Vec<SymbolAddress> {
    let mut ids: Vec<SymbolAddress> = records
        .iter()
        .filter_map(|record| {
            let is_entrypoint = record
                .members
                .iter()
                .filter_map(|(_, member)| member.facts())
                .any(|facts| facts.symbol_kinds().contains(&SymbolKind::Entrypoint));
            record.identity.filter(|_| is_entrypoint).cloned()
        })
        .collect();
    ids.sort();
    ids
}

/// Rank every portable declaration, keeping identity order for ties.
fn hubs(
    records_by_identity: &BTreeMap<&SymbolAddress, &TreeRecord<'_>>,
    reference_counts: &BTreeMap<&SymbolAddress, u64>,
    cancelled: &dyn Fn() -> bool,
) -> Option<(Vec<MapHub>, usize)> {
    let syntax = syntax_provider_id();
    let mut ranked = Vec::with_capacity(records_by_identity.len());
    for (&identity, record) in records_by_identity {
        if cancelled() {
            return None;
        }
        if let Some(kind) = record.kind(&syntax) {
            ranked.push(MapHub {
                symbol: identity.clone(),
                kind: kind.clone(),
                references: reference_counts.get(identity).copied().unwrap_or(0),
            });
        }
    }
    ranked.sort_by_key(|hub| std::cmp::Reverse(hub.references));
    let referenced = ranked.partition_point(|hub| hub.references > 0);
    Some((ranked, referenced))
}

/// The syntax provider's identity, the same precedence [`WorkspaceIndex::assembled_symbol`]
/// selects presentation facts with. `SYNTAX_PROVIDER_ID` is a fixed, valid provider identity,
/// so construction cannot fail.
fn syntax_provider_id() -> ProviderId {
    ProviderId::new(rift_syntax::SYNTAX_PROVIDER_ID).unwrap_or_else(|error| {
        unreachable!("SYNTAX_PROVIDER_ID is a compile-time-valid provider identity: {error}")
    })
}

/// Markdown-language files, in path order.
fn docs(index: &WorkspaceIndex) -> Vec<ProjectPath> {
    let markdown = ShippedLanguage::Markdown.language();
    let mut paths: Vec<ProjectPath> = index
        .files()
        .filter(|file| file.syntax().language() == &markdown)
        .map(|file| project_path(file.path()))
        .collect();
    paths.sort();
    paths
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::error::Error;
    use std::fs;
    use std::sync::Arc;

    use rift_core::{
        Contribution, ContributionKey, ContributionOrigin, ContributionReference,
        DeclarationBinding, ExactKind, IndexRevision, Language, PortableSymbolFacts, ProviderId,
        ProviderRevision, ProviderSymbolId, ReferenceRole, SemanticReference, SourceApplicability,
        SourceKind, SourceLocation, SourcePath, SourceRange, SourceResolverId, SourceRevision,
        SourceUnitId, SourceVisibility, TreeRevision,
    };
    use rift_index::WorkspaceIndexLimits;
    use rift_protocol::configuration::HistoryConfiguration;
    use rift_protocol::identity::SymbolAddress;
    use rift_protocol::map::{MapHub, MapModuleEdge, WorkspaceMap};
    use rift_protocol::read::ProjectPath;
    use rift_provider::{
        NormalizedGraph, NormalizedReference, NormalizedTarget, Normalizer, ProviderPublication,
        PublicationSet,
    };
    use tempfile::TempDir;

    use crate::overlay_fixture::{Edit, LinkedWorktree, TREES};
    use crate::read::ReadService;
    use crate::traversal::tests::graph_identity;

    type TestResult<T = ()> = Result<T, Box<dyn Error>>;

    /// One hand-built declaration: its provider symbol, the wire identity it anchors, the unit
    /// path it declares in, and its declaration range.
    type Definition<'a> = (&'a str, &'a str, &'a str, (u64, u64));

    /// One hand-built reference: its provider symbol, the unit path the occurrence sits in, the
    /// occurrence range, and the provider symbol it names.
    type Occurrence<'a> = (&'a str, &'a str, (u64, u64), &'a str);

    /// The exact kind every hand-built declaration publishes, which a hub carries through.
    const DECLARED_KIND: &str = "function";

    /// The identity a fact-less declaration anchors, so a reference resolves to a record the
    /// hub ranking cannot assemble.
    const GHOST_IDENTITY: &str = "rift://declaration/rust/src/lib.rs/ghost";

    /// The two units a crossing reference joins: `src/lib.rs` declares `beacon`, and
    /// `src/inner/mod.rs` declares the `helper` it names, so the two fold to different modules.
    const CROSSING_UNITS: &[&str] = &["src/lib.rs", "src/inner/mod.rs"];

    /// One occurrence in `src/lib.rs` naming the declaration `src/inner/mod.rs` makes.
    const ONE_CROSSING_CALL: &[Occurrence<'_>] =
        &[("beacon_calls_helper", "src/lib.rs", (10, 20), "helper")];

    /// One function calling another, twice over. A file-scope `main` proves the entry-point
    /// listing; a symbol nested four directories deep proves the tree keeps every level; `README.md` at the
    /// root and `docs/guide.md` prove the docs filter and that a root-level file earns no module
    /// entry.
    fn fixture() -> TestResult<(TempDir, ReadService)> {
        let directory = tempfile::tempdir()?;
        fs::write(
            directory.path().join("Cargo.toml"),
            "[package]\nname='beacon'\nversion='1.0.0'\n",
        )?;
        fs::create_dir_all(directory.path().join("src"))?;
        fs::write(
            directory.path().join("src/lib.rs"),
            "pub fn alpha() {}\npub fn beta() {}\n\
             pub fn use_alpha() { alpha(); }\npub fn use_beta() { beta(); }\n\
             fn main() { use_alpha(); }\n",
        )?;
        fs::create_dir_all(directory.path().join("src/nested/deep/more"))?;
        fs::write(
            directory.path().join("src/nested/deep/more/leaf.rs"),
            "pub fn leaf_fn() {}\n",
        )?;
        fs::write(directory.path().join("README.md"), "# Title\n")?;
        fs::create_dir_all(directory.path().join("docs"))?;
        fs::write(directory.path().join("docs/guide.md"), "# Guide\n")?;
        let service = ReadService::build(
            directory.path(),
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &rift_core::TextFileInclusion::default(),
            HistoryConfiguration::default(),
        )?;
        Ok((directory, service))
    }

    /// The provider every hand-built contribution publishes under. The hub ranking selects
    /// presentation facts by this identity, so facts published under another one assemble
    /// nothing and rank nothing.
    fn syntax_provider() -> TestResult<ProviderId> {
        Ok(ProviderId::new(rift_syntax::SYNTAX_PROVIDER_ID)?)
    }

    /// One contribution key for `symbol` under the syntax provider's first revision.
    fn contribution_key(symbol: &str) -> TestResult<ContributionKey> {
        Ok(ContributionKey::new(
            syntax_provider()?,
            ProviderRevision::new(1)?,
            ProviderSymbolId::new(symbol)?,
        ))
    }

    /// The single revision pair every hand-built contribution applies to.
    fn applicability() -> TestResult<SourceApplicability> {
        Ok(SourceApplicability::Exact {
            source_revision: SourceRevision::new(1)?,
            tree_revision: TreeRevision::new(1)?,
        })
    }

    /// Authored project origin, which is what a workspace provider publishes.
    fn origin() -> TestResult<ContributionOrigin> {
        Ok(ContributionOrigin::new(
            Some(SourceLocation::Project { package: None }),
            SourceKind::Authored,
        )?)
    }

    /// The unit a project-resolved `path` mints, the same key `unit_paths` files it under.
    fn source_unit(path: &str) -> TestResult<SourceUnitId> {
        Ok(SourceUnitId::new(
            SourceResolverId::new("project")?,
            SourcePath::new(path)?,
        )?)
    }

    /// One binding over `range` of `path`. Normalization joins two contributions that share one
    /// source binding into a single record, so every declaration takes a range of its own.
    fn binding(path: &str, range: (u64, u64)) -> TestResult<DeclarationBinding> {
        Ok(DeclarationBinding::new(
            source_unit(path)?,
            SourceRange::new(range.0, range.1)?,
        ))
    }

    /// Declarations carrying portable facts, one contribution each.
    fn declared_contributions(definitions: &[Definition<'_>]) -> TestResult<Vec<Contribution>> {
        definitions
            .iter()
            .map(|(symbol, identity, path, range)| {
                let language = Language {
                    name: "rust".to_owned(),
                    dialect: None,
                };
                let kind = ExactKind(DECLARED_KIND.to_owned());
                let facts = PortableSymbolFacts::new(language, *identity, *identity, kind);
                let key = contribution_key(symbol)?;
                Ok(
                    Contribution::builder(key, applicability()?, facts, origin()?)
                        .source(binding(path, *range)?)
                        .identity_anchor(SymbolAddress::parse(&graph_identity(symbol))?)
                        .build()?,
                )
            })
            .collect()
    }

    /// Declarations that anchor an identity and publish no portable facts: a reference resolving
    /// to one names a record the hub ranking cannot assemble and must skip.
    fn fact_less_contributions(definitions: &[Definition<'_>]) -> TestResult<Vec<Contribution>> {
        definitions
            .iter()
            .map(|(symbol, _identity, path, range)| {
                let key = contribution_key(symbol)?;
                Ok(Contribution::fact_builder(key, applicability()?, origin()?)
                    .source(binding(path, *range)?)
                    .identity_anchor(SymbolAddress::parse(&graph_identity(symbol))?)
                    .build()?)
            })
            .collect()
    }

    /// Reference contributions, one occurrence each. A reference declares nothing, so it takes
    /// no source binding of its own and joins no declaration's record.
    fn reference_contributions(references: &[Occurrence<'_>]) -> TestResult<Vec<Contribution>> {
        references
            .iter()
            .map(|(symbol, path, range, target)| {
                let provider_symbol = ProviderSymbolId::new(*target)?;
                let targets = vec![ContributionReference::new(
                    syntax_provider()?,
                    provider_symbol,
                )];
                let source = binding(path, *range)?;
                let occurrence = SemanticReference::new(source, ReferenceRole::Call, targets)?;
                let key = contribution_key(symbol)?;
                Ok(Contribution::fact_builder(key, applicability()?, origin()?)
                    .references(vec![occurrence])
                    .build()?)
            })
            .collect()
    }

    /// Normalizes one hand-built publication into the graph `build_workspace_map` reads. No
    /// shipped provider publishes a resolved reference, so a served workspace cannot supply the
    /// graph the module-edge fold acts on.
    fn published_graph(
        definitions: &[Definition<'_>],
        fact_less: &[Definition<'_>],
        references: &[Occurrence<'_>],
    ) -> TestResult<NormalizedGraph> {
        let mut contributions = declared_contributions(definitions)?;
        contributions.extend(fact_less_contributions(fact_less)?);
        contributions.extend(reference_contributions(references)?);
        let publication =
            ProviderPublication::new(syntax_provider()?, ProviderRevision::new(1)?, contributions)?;
        let publications = Arc::new(PublicationSet::empty().replaced(publication));
        Ok(Normalizer::normalize(
            IndexRevision::new(1)?,
            SourceRevision::new(1)?,
            TreeRevision::new(1)?,
            &publications,
            None,
        )?)
    }

    /// One graph whose every declaration carries portable facts.
    fn resolved_graph(
        definitions: &[Definition<'_>],
        references: &[Occurrence<'_>],
    ) -> TestResult<NormalizedGraph> {
        published_graph(definitions, &[], references)
    }

    /// `src/lib.rs` declares `beacon`, `src/inner/mod.rs` declares `helper`, and `calls` names
    /// `helper` from `src/lib.rs`, so every occurrence crosses the two modules.
    fn crossing_graph(calls: &[Occurrence<'_>]) -> TestResult<NormalizedGraph> {
        resolved_graph(
            &[
                (
                    "beacon",
                    "rift://declaration/rust/src/lib.rs/beacon",
                    "src/lib.rs",
                    (0, 30),
                ),
                (
                    "helper",
                    "rift://declaration/rust/src/inner/mod.rs/helper",
                    "src/inner/mod.rs",
                    (0, 20),
                ),
            ],
            calls,
        )
    }

    /// `holder` declares portable facts and references `ghost`, whose contribution anchors an
    /// identity and carries none. The graph resolves `ghost` as a reference target.
    fn fact_less_target_graph() -> TestResult<NormalizedGraph> {
        published_graph(
            &[(
                "holder",
                "rift://declaration/rust/src/lib.rs/holder",
                "src/lib.rs",
                (0, 40),
            )],
            &[("ghost", GHOST_IDENTITY, "src/lib.rs", (50, 60))],
            &[("holder_ref_ghost", "src/lib.rs", (10, 15), "ghost")],
        )
    }

    /// The unit-to-path map `module_edges` folds a reference through, for the units a
    /// hand-built graph declares in.
    fn unit_paths(paths: &[&str]) -> TestResult<BTreeMap<SourceUnitId, rift_core::ProjectPath>> {
        paths
            .iter()
            .map(|path| Ok((source_unit(path)?, rift_core::ProjectPath::new(*path)?)))
            .collect()
    }

    /// The hub ranking over one graph that answers for every file, with `counts` uses of
    /// each symbol named there.
    fn hubs(graph: &NormalizedGraph, counts: &[(&str, u64)]) -> TestResult<(Vec<MapHub>, usize)> {
        let layers = [(graph, |_: &SourceUnitId| true)];
        let records = super::tree_records(&layers, &|| false).expect("the read continues");
        let counts = counts
            .iter()
            .map(|(symbol, count)| Ok((SymbolAddress::parse(&graph_identity(symbol))?, *count)))
            .collect::<TestResult<BTreeMap<_, _>>>()?;
        let counts = counts
            .iter()
            .map(|(symbol, count)| (symbol, *count))
            .collect::<BTreeMap<_, _>>();
        let records = super::records_by_identity(&records);
        if !counts.is_empty() {
            assert!(super::hubs(&records, &counts, &|| true).is_none());
        }
        Ok(super::hubs(&records, &counts, &|| false).expect("continued"))
    }

    /// The module edges of one graph that answers for every file.
    fn module_edges(
        graph: &NormalizedGraph,
        unit_paths: &BTreeMap<SourceUnitId, rift_core::ProjectPath>,
    ) -> Vec<MapModuleEdge> {
        let layers = [(graph, |_: &SourceUnitId| true)];
        let records = super::tree_records(&layers, &|| false).expect("the read continues");
        super::module_edges(
            &super::tree_references(&layers, &|| false),
            unit_paths,
            &super::records_by_identity(&records),
            &|| false,
        )
        .expect("the read continues")
    }

    /// Every identity a graph's references resolve to. A test expecting no edge checks
    /// this first: an empty answer over a graph that resolves nothing proves nothing.
    fn resolved_targets(graph: &NormalizedGraph) -> Vec<SymbolAddress> {
        graph
            .references()
            .iter()
            .flat_map(NormalizedReference::targets)
            .filter_map(|target| match target {
                NormalizedTarget::Symbol(identity) => Some(identity.clone()),
                NormalizedTarget::Contribution(_) => None,
            })
            .collect()
    }

    /// The module paths a workspace of `paths` lists, flattened, built by the same fold
    /// `build_workspace_map` credits its directories with.
    fn listed_modules(paths: &[&str]) -> TestResult<Vec<String>> {
        let mut counts = BTreeMap::new();
        for path in paths {
            let path = rift_core::ProjectPath::new(*path)?;
            super::credit_directories(&mut counts, &path, |credited| credited.files += 1);
        }
        let mut listed = Vec::new();
        let mut pending = super::module_tree(&counts);
        while let Some(module) = pending.pop() {
            listed.push(module.path.0);
            pending.extend(module.children);
        }
        Ok(listed)
    }

    /// The module pairs one edge list names, with each pair's reference count.
    fn pairs(edges: &[MapModuleEdge]) -> Vec<(&str, &str, u64)> {
        edges
            .iter()
            .map(|edge| (edge.from.0.as_str(), edge.to.0.as_str(), edge.references))
            .collect()
    }

    /// One workspace of `files`, served, with its orientation snapshot.
    fn served_map(files: &[(&str, &str)]) -> TestResult<(tempfile::TempDir, WorkspaceMap)> {
        let directory = tempfile::tempdir()?;
        for (path, contents) in files {
            let path = directory.path().join(path);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(path, contents)?;
        }
        let service = ReadService::build(
            directory.path(),
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &rift_core::TextFileInclusion::default(),
            HistoryConfiguration::default(),
        )?;
        let map = service.workspace_map();
        Ok((directory, map))
    }

    /// `src/lib.rs` calls a declaration `src/inner/mod.rs` defines, one module apart.
    const CROSSING_FILES: &[(&str, &str)] = &[
        ("Cargo.toml", "[package]\nname='fixture'\nversion='0.1.0'\n"),
        (
            "src/lib.rs",
            "mod inner;\npub fn beacon() {\n    inner::helper();\n}\n",
        ),
        ("src/inner/mod.rs", "pub fn helper() {}\n"),
    ];

    #[test]
    fn a_map_stops_when_its_reader_leaves() -> TestResult {
        let (_directory, service) = fixture()?;
        let calls = std::cell::Cell::new(0);
        let cancelled = || {
            calls.set(calls.get() + 1);
            calls.get() >= 4
        };
        let refusal = service
            .workspace_map_until(&cancelled)
            .expect_err("the reader left");
        assert_eq!(
            refusal.slug(),
            rift_error::errors::server::read_cancelled::SLUG
        );
        assert!(!service.workspace_map().languages.is_empty());
        Ok(())
    }

    #[test]
    fn nested_packages_credit_each_parent_once_per_file_with_the_same_totals() -> TestResult {
        let directory = tempfile::tempdir()?;
        for (path, contents) in [
            (
                "Cargo.toml",
                "[workspace]\nmembers = ['pkg', 'pkg/inner']\n",
            ),
            (
                "pkg/Cargo.toml",
                "[package]\nname='outer'\nversion='1.0.0'\n",
            ),
            ("pkg/src/lib.rs", "pub fn a() {}\npub fn b() {}\n"),
            (
                "pkg/inner/Cargo.toml",
                "[package]\nname='inner'\nversion='1.0.0'\n",
            ),
            (
                "pkg/inner/src/lib.rs",
                "pub fn c() {}\npub fn d() {}\npub fn e() {}\n",
            ),
            ("pkg/inner/src/empty.rs", "// no declarations\n"),
            ("pkg/inner/docs/guide.md", "Project guide\n"),
            ("root.py", "def at_root(): pass\n"),
        ] {
            let file = directory.path().join(path);
            fs::create_dir_all(file.parent().ok_or("parent")?)?;
            fs::write(file, contents)?;
        }
        let service = ReadService::build(
            directory.path(),
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &rift_core::TextFileInclusion::default(),
            HistoryConfiguration::default(),
        )?;
        let index = service.workspace_index();
        let layers = index
            .graph_layers()
            .map(|layer| {
                (layer.graph(), move |unit: &SourceUnitId| {
                    layer.answers(unit)
                })
            })
            .collect::<Vec<_>>();
        let records = super::tree_records(&layers, &|| false).ok_or("records")?;
        let paths = super::source_unit_paths(index, &|| false);
        // Walk each path's parents again for every declaration at its chosen home.
        let mut counts = BTreeMap::<_, super::FileSymbolCounts>::new();
        let mut credit = |path: &rift_core::ProjectPath, files, symbols| {
            let mut rest = path.as_str();
            while let Some((parent, _)) = rest.rsplit_once('/') {
                let total = counts.entry(ProjectPath(parent.to_owned())).or_default();
                total.files += files;
                total.symbols += symbols;
                rest = parent;
            }
        };
        let mut languages = BTreeMap::<_, u64>::new();
        let mut visits = 0;
        for file in index.text_files() {
            credit(file.path(), 1u64, 0u64);
            visits += file.path().as_str().matches('/').count();
        }
        for record in &records {
            if let Some(path) = record.home_path(&paths) {
                credit(path, 0, 1);
                let file = index.file(path).ok_or("declaration file")?;
                *languages
                    .entry(file.syntax().language().identity_segment())
                    .or_default() += 1;
            }
        }
        assert!(counts[&ProjectPath("pkg/inner/src".to_owned())].symbols >= 3);
        super::DIRECTORY_VISITS.set(0);
        let map = service.workspace_map();
        assert_eq!(super::DIRECTORY_VISITS.get(), visits);
        assert_eq!(map.modules, super::module_tree(&counts));
        for row in map.languages {
            let symbols = languages
                .remove(&row.language.identity_segment())
                .unwrap_or_default();
            assert_eq!(row.symbols, symbols);
        }
        assert!(languages.is_empty());
        Ok(())
    }

    #[test]
    fn module_tree_keeps_every_directory_level_and_counts_inclusive() -> TestResult {
        let (_directory, service) = fixture()?;
        let map = service.workspace_map();

        let src = map
            .modules
            .iter()
            .find(|module| module.path.0 == "src")
            .expect("src is a top-level module");
        assert_eq!(src.files, 2, "lib.rs and the nested leaf.rs");
        assert_eq!(
            src.symbols, 7,
            "the crate, 5 functions in lib.rs and leaf_fn"
        );

        let nested = src
            .children
            .iter()
            .find(|module| module.path.0 == "src/nested")
            .expect("src/nested is src's child");
        let deep = nested
            .children
            .iter()
            .find(|module| module.path.0 == "src/nested/deep")
            .expect("src/nested/deep is nested's child");
        assert_eq!(deep.files, 1);
        assert_eq!(deep.symbols, 1);
        let more = deep
            .children
            .iter()
            .find(|module| module.path.0 == "src/nested/deep/more")
            .expect("src/nested/deep/more is listed as a fourth level");
        assert_eq!((more.files, more.symbols), (1, 1));
        assert!(more.children.is_empty());
        assert!(
            map.modules
                .iter()
                .all(|module| module.path.0 != "README.md"),
            "a root-level file earns no module entry"
        );
        Ok(())
    }

    #[test]
    fn hubs_rank_by_reference_count_then_break_ties_by_symbol_fqdn() -> TestResult {
        let graph = resolved_graph(
            &[
                (
                    "alpha",
                    "rift://declaration/rust/src/lib.rs/alpha",
                    "src/lib.rs",
                    (0, 10),
                ),
                (
                    "beta",
                    "rift://declaration/rust/src/lib.rs/beta",
                    "src/lib.rs",
                    (10, 20),
                ),
                (
                    "use_alpha",
                    "rift://declaration/rust/src/lib.rs/use_alpha",
                    "src/lib.rs",
                    (20, 40),
                ),
            ],
            &[],
        )?;
        let (hubs, _) = hubs(&graph, &[("alpha", 1), ("beta", 1), ("use_alpha", 2)])?;

        let ranked: Vec<(&str, u64)> = hubs
            .iter()
            .map(|hub| (hub.symbol.as_str(), hub.references))
            .collect();
        assert_eq!(
            ranked,
            [
                (graph_identity("use_alpha").as_str(), 2),
                (graph_identity("alpha").as_str(), 1),
                (graph_identity("beta").as_str(), 1),
            ],
            "twice-referenced use_alpha ranks first; alpha and beta tie at one reference each \
             and sort by identity"
        );
        assert!(hubs.iter().all(|hub| hub.kind.0 == DECLARED_KIND));
        Ok(())
    }

    #[test]
    fn hubs_rank_every_callee_and_skip_candidates_with_no_portable_facts() -> TestResult {
        let callee_count = 64;
        let callees: Vec<(String, String, (u64, u64))> = (0..callee_count)
            .map(|index| {
                (
                    format!("callee_{index:02}"),
                    format!("rift://declaration/rust/src/lib.rs/callee_{index:02}"),
                    (index * 10, index * 10 + 10),
                )
            })
            .collect();
        let definitions: Vec<Definition<'_>> = callees
            .iter()
            .map(|(symbol, identity, range)| {
                (symbol.as_str(), identity.as_str(), "src/lib.rs", *range)
            })
            .collect();
        let counts: Vec<(&str, u64)> = callees
            .iter()
            .map(|(symbol, _, _)| (symbol.as_str(), 1))
            .chain([("ghost", 2)])
            .collect();
        let ghost: &[Definition<'_>] = &[("ghost", GHOST_IDENTITY, "src/lib.rs", (20_000, 20_010))];
        let graph = published_graph(&definitions, ghost, &[])?;
        let (hubs, total) = hubs(&graph, &counts)?;
        assert_eq!(hubs.len(), usize::try_from(callee_count)?);
        assert_eq!(hubs[19].symbol.as_str(), graph_identity("callee_19"));

        assert_eq!(
            total,
            usize::try_from(callee_count)?,
            "every referenced callee ranks; the ghost has no portable facts"
        );
        assert!(
            hubs.iter()
                .all(|hub| !hub.symbol.as_str().to_owned().ends_with("/ghost")),
            "a record with no portable facts never ranks as a hub: hubs={hubs:?}"
        );
        assert_eq!(
            hubs[0].symbol.as_str().to_owned(),
            graph_identity("callee_00"),
            "the twice-referenced ghost would rank first were it assemblable; the ranked \
             callees follow in identity order"
        );
        Ok(())
    }

    #[test]
    fn entry_points_lists_the_file_scope_main() -> TestResult {
        let (_directory, service) = fixture()?;
        let map = service.workspace_map();
        assert_eq!(
            map.entry_points
                .iter()
                .map(rift_protocol::identity::SymbolAddress::as_str)
                .collect::<Vec<_>>(),
            [graph_identity("main").as_str()]
        );
        Ok(())
    }

    #[test]
    fn docs_lists_markdown_files_in_path_order() -> TestResult {
        let (_directory, service) = fixture()?;
        let map = service.workspace_map();
        assert_eq!(
            map.docs
                .iter()
                .map(|path| path.0.as_str())
                .collect::<Vec<_>>(),
            ["README.md", "docs/guide.md"]
        );
        Ok(())
    }

    #[test]
    fn empty_workspace_produces_an_all_empty_map_that_omits_every_collection() -> TestResult {
        let directory = tempfile::tempdir()?;
        let service = ReadService::build(
            directory.path(),
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &rift_core::TextFileInclusion::default(),
            HistoryConfiguration::default(),
        )?;
        let map = service.workspace_map();
        assert!(map.languages.is_empty());
        assert!(map.modules.is_empty());
        assert!(map.hubs.is_empty());
        assert!(map.entry_points.is_empty());
        assert!(map.docs.is_empty());
        assert!(map.module_edges.is_empty());

        let value = serde_json::to_value(&map)?;
        for field in [
            "languages",
            "modules",
            "hubs",
            "entry_points",
            "docs",
            "module_edges",
        ] {
            assert!(value.get(field).is_none(), "field={field}");
        }
        Ok(())
    }

    #[test]
    fn workspace_map_keeps_declarations_with_no_references() -> TestResult {
        let directory = tempfile::tempdir()?;
        fs::create_dir_all(directory.path().join("src"))?;
        fs::write(
            directory.path().join("Cargo.toml"),
            "[package]\nname='beacon'\nversion='1.0.0'\n",
        )?;
        fs::write(
            directory.path().join("src/lib.rs"),
            "pub fn alpha() {}\npub fn beta() {}\n",
        )?;
        let service = ReadService::build(
            directory.path(),
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &rift_core::TextFileInclusion::default(),
            HistoryConfiguration::default(),
        )?;
        let map = service.workspace_map();
        assert!(map.entry_points.is_empty());
        assert_eq!(map.referenced_symbols, 0);
        assert_eq!(map.hubs.len(), 6);
        assert!(map.hubs.iter().all(|hub| hub.references == 0));
        assert!(
            map.hubs
                .windows(2)
                .all(|pair| pair[0].symbol.as_str() < pair[1].symbol.as_str())
        );
        assert_eq!(
            serde_json::to_value(&map)?["hubs"]
                .as_array()
                .expect("hubs")
                .len(),
            6
        );
        let view = service.workspace_index().symbol_view()?;
        let names = view
            .established_identities()
            .map(|identity| identity.qualified_path().last().cloned())
            .collect::<Vec<_>>();
        assert_eq!(
            map.hubs
                .iter()
                .map(|hub| hub.symbol.qualified_path().last().cloned())
                .collect::<Vec<_>>(),
            names
        );
        assert_eq!(
            names,
            [
                "beacon",
                "alpha",
                "beta",
                "package",
                "package > name",
                "package > version"
            ]
            .map(|name| Some(name.to_owned()))
        );
        Ok(())
    }

    #[test]
    fn workspace_map_is_deterministic_across_two_builds_of_the_same_tree() -> TestResult {
        let directory = tempfile::tempdir()?;
        fs::create_dir_all(directory.path().join("src"))?;
        fs::write(
            directory.path().join("src/lib.rs"),
            "pub fn alpha() {}\npub fn beta() { alpha(); }\nfn main() {}\n",
        )?;
        let limits = WorkspaceIndexLimits::default();
        let visibility = SourceVisibility::default();
        let inclusion = rift_core::TextFileInclusion::default();
        let first = ReadService::build(
            directory.path(),
            limits,
            &visibility,
            &inclusion,
            HistoryConfiguration::default(),
        )?
        .workspace_map();
        let second = ReadService::build(
            directory.path(),
            limits,
            &visibility,
            &inclusion,
            HistoryConfiguration::default(),
        )?
        .workspace_map();

        let mut second = second;
        assert_ne!(
            first.revision, second.revision,
            "each build names its own revision"
        );
        second.revision = first.revision.clone();
        assert_eq!(
            serde_json::to_string(&first)?,
            serde_json::to_string(&second)?
        );
        Ok(())
    }

    #[test]
    fn hubs_skip_a_resolved_target_whose_record_carries_no_portable_facts() -> TestResult {
        let graph = fact_less_target_graph()?;
        let ghost = SymbolAddress::parse(&graph_identity("ghost"))?;
        assert!(
            resolved_targets(&graph).contains(&ghost),
            "the ghost target must resolve to an established identity so the skip arm runs"
        );
        let (hubs, _) = hubs(&graph, &[("ghost", 1)])?;
        assert!(
            hubs.iter()
                .all(|hub| !hub.symbol.as_str().to_owned().ends_with("/ghost")),
            "a record with no portable facts never ranks as a hub: hubs={hubs:?}"
        );
        Ok(())
    }

    #[test]
    fn owning_module_is_the_directory_of_a_path() {
        let path = |value: &str| rift_core::ProjectPath::new(value).expect("fixture path");
        assert_eq!(super::owning_module(&path("README.md")), None);
        assert_eq!(
            super::owning_module(&path("src/lib.rs")),
            Some(ProjectPath("src".to_owned()))
        );
        assert_eq!(
            super::owning_module(&path("a/b/c/d/e/deep.rs")),
            Some(ProjectPath("a/b/c/d/e".to_owned()))
        );
    }

    #[test]
    fn a_resolved_reference_crossing_two_modules_becomes_one_edge() -> TestResult {
        let graph = crossing_graph(ONE_CROSSING_CALL)?;
        let edges = module_edges(&graph, &unit_paths(CROSSING_UNITS)?);
        assert_eq!(pairs(&edges), [("src", "src/inner", 1)]);
        Ok(())
    }

    #[test]
    fn every_edge_endpoint_names_a_listed_module() -> TestResult {
        let graph = crossing_graph(ONE_CROSSING_CALL)?;
        let edges = module_edges(&graph, &unit_paths(CROSSING_UNITS)?);
        let listed = listed_modules(CROSSING_UNITS)?;
        assert!(
            !edges.is_empty(),
            "the crossing graph answers one edge to check"
        );
        for edge in &edges {
            assert!(
                listed.contains(&edge.from.0),
                "from={} listed={listed:?}",
                edge.from.0
            );
            assert!(
                listed.contains(&edge.to.0),
                "to={} listed={listed:?}",
                edge.to.0
            );
        }
        Ok(())
    }

    #[test]
    fn several_references_over_one_pair_answer_as_one_edge() -> TestResult {
        let graph = crossing_graph(&[
            ("first_call_helper", "src/lib.rs", (10, 20), "helper"),
            ("second_call_helper", "src/lib.rs", (20, 30), "helper"),
        ])?;
        let edges = module_edges(&graph, &unit_paths(CROSSING_UNITS)?);
        assert_eq!(pairs(&edges), [("src", "src/inner", 2)]);
        Ok(())
    }

    #[test]
    fn a_reference_inside_one_module_is_no_edge() -> TestResult {
        let graph = resolved_graph(
            &[
                (
                    "helper",
                    "rift://declaration/rust/src/lib.rs/helper",
                    "src/lib.rs",
                    (0, 20),
                ),
                (
                    "beacon",
                    "rift://declaration/rust/src/lib.rs/beacon",
                    "src/lib.rs",
                    (20, 50),
                ),
            ],
            &[("beacon_calls_helper", "src/lib.rs", (30, 40), "helper")],
        )?;
        let edges = module_edges(&graph, &unit_paths(&["src/lib.rs"])?);
        assert!(
            !resolved_targets(&graph).is_empty(),
            "the reference must resolve, or an empty answer proves nothing"
        );
        assert!(
            edges.is_empty(),
            "a module referencing itself says nothing about structure: {edges:?}"
        );
        Ok(())
    }

    #[test]
    fn a_reference_from_a_root_file_contributes_no_endpoint() -> TestResult {
        let graph = resolved_graph(
            &[
                (
                    "beacon",
                    "rift://declaration/rust/lib.rs/beacon",
                    "lib.rs",
                    (0, 30),
                ),
                (
                    "helper",
                    "rift://declaration/rust/inner/mod.rs/helper",
                    "inner/mod.rs",
                    (0, 20),
                ),
            ],
            &[("beacon_calls_helper", "lib.rs", (10, 20), "helper")],
        )?;
        let paths = unit_paths(&["lib.rs", "inner/mod.rs"])?;
        let edges = module_edges(&graph, &paths);
        assert!(
            !resolved_targets(&graph).is_empty(),
            "the reference must resolve, or an empty answer proves nothing"
        );
        assert!(
            edges.is_empty(),
            "a file directly at the workspace root belongs to no listed module: {edges:?}"
        );
        Ok(())
    }

    #[test]
    fn module_edges_are_stable_across_two_builds_of_one_tree() -> TestResult {
        let first_graph = crossing_graph(ONE_CROSSING_CALL)?;
        let second_graph = crossing_graph(ONE_CROSSING_CALL)?;
        let first = module_edges(&first_graph, &unit_paths(CROSSING_UNITS)?);
        let second = module_edges(&second_graph, &unit_paths(CROSSING_UNITS)?);
        assert!(
            !first.is_empty(),
            "the crossing graph answers one edge to compare"
        );
        assert_eq!(first, second);
        Ok(())
    }

    #[test]
    fn a_graph_with_no_resolved_reference_answers_with_no_edge() -> TestResult {
        let graph = fact_less_target_graph()?;
        let unit_paths = BTreeMap::new();
        assert!(
            module_edges(&graph, &unit_paths).is_empty(),
            "a reference whose source unit maps to no project path contributes nothing"
        );
        Ok(())
    }

    #[test]
    fn equal_rank_rust_definitions_count_in_source_order() -> TestResult {
        let rows = declared_contributions(&[
            ("first", "Task", "src/z/mod.rs", (1, 10)),
            ("second", "Task", "src/a/mod.rs", (1, 10)),
        ])?;
        let record = super::TreeRecord {
            identity: None,
            members: rows.iter().map(|member| (0, member)).collect(),
        };
        let chosen = record.first_member(|_| true).expect("definition");
        assert_eq!(
            chosen.source().expect("source").unit(),
            &source_unit("src/a/mod.rs")?
        );
        Ok(())
    }

    /// A module counts the types it defines, not the ones it implements, whichever path
    /// sorts first (#1025).
    #[test]
    fn a_type_counts_in_the_module_that_defines_it() -> TestResult {
        for implementing in ["first", "second"] {
            let root = format!("pub mod holder;\npub mod {implementing};\n");
            let path = format!("src/{implementing}/mod.rs");
            let (_directory, map) = served_map(&[
                ("Cargo.toml", "[package]\nname='fixture'\nversion='0.1.0'\n"),
                ("src/lib.rs", &root),
                ("src/holder/mod.rs", "pub struct Task;\n"),
                (&path, "use crate::holder::Task;\nimpl Task {}\n"),
            ])?;
            let symbols = |module: &str| {
                map.modules
                    .iter()
                    .flat_map(|listed| &listed.children)
                    .find(|listed| listed.path.0 == module)
                    .map_or(0, |listed| listed.symbols)
            };
            assert_eq!(symbols("src/holder"), 1, "{implementing}");
            assert_eq!(symbols(&format!("src/{implementing}")), 0, "{implementing}");
        }
        Ok(())
    }

    /// The functions of one file with 2, 1 and 0 uses rank in that order in every language,
    /// against the order of their names.
    #[test]
    fn a_served_workspace_ranks_its_symbols_by_use() -> TestResult {
        let languages: [(&str, &str); 3] = [
            (
                "src/lib.rs",
                "pub fn never() { twice(); once(); }\npub fn once() { twice(); }\npub fn twice() {}\n",
            ),
            (
                "used.py",
                "def never():\n    twice()\n    once()\n\n\ndef once():\n    twice()\n\n\n\
                 def twice():\n    pass\n",
            ),
            (
                "used.ts",
                "export function never() { twice(); once(); }\n\
                 export function once() { twice(); }\nexport function twice() {}\n",
            ),
        ];
        for (path, text) in languages {
            let manifest = "[package]\nname='fixture'\nversion='0.1.0'\n";
            let (_directory, map) = served_map(&[("Cargo.toml", manifest), (path, text)])?;
            let ranked = map
                .hubs
                .iter()
                .filter(|hub| hub.kind.0.starts_with("function"))
                .map(|hub| {
                    let name = hub.symbol.qualified_path().last().cloned();
                    (name.unwrap_or_default(), hub.references)
                })
                .collect::<Vec<_>>();
            assert_eq!(
                ranked,
                [("twice", 2), ("once", 1), ("never", 0)]
                    .map(|(name, references)| (name.to_owned(), references)),
                "{path}"
            );
        }
        Ok(())
    }

    /// A named reexport uses the defining declaration as a named import does.
    #[test]
    fn a_named_reexport_counts_for_the_declaration_it_names() -> TestResult {
        for (extension, imported) in [("mjs", "mjs"), ("ts", "js")] {
            let defining = format!("one.{extension}");
            let exporting = format!("index.{extension}");
            let reexport = format!("export {{ one as exported }} from './one.{imported}';\n");
            let (_directory, map) = served_map(&[
                (&defining, "export function one() {}\n"),
                (&exporting, &reexport),
            ])?;
            let one = map
                .hubs
                .iter()
                .find(|hub| hub.symbol.as_str().ends_with("/one#one"))
                .ok_or("the defining declaration is listed")?;
            assert_eq!(one.references, 1, "{extension}");
        }
        Ok(())
    }

    /// A use in another file counts for the declaration it names.
    #[test]
    fn a_use_in_another_file_counts_for_its_declaration() -> TestResult {
        let (_directory, map) = served_map(CROSSING_FILES)?;
        let helper = map
            .hubs
            .iter()
            .find(|hub| hub.symbol.as_str().ends_with("#helper"))
            .expect("helper is listed");
        assert_eq!(helper.references, 1);
        assert!(
            map.hubs
                .windows(2)
                .all(|pair| pair[0].references >= pair[1].references)
        );
        Ok(())
    }

    /// A worktree served over its main checkout's index maps as a whole build of the same
    /// tree does. The last tree implements, in its own file, a type main's file defines:
    /// both layers hold a record of it, and the tree has one.
    #[test]
    fn a_layered_worktree_maps_as_a_whole_build_does() -> TestResult {
        let implementing: &[Edit] = &[(
            "src/edited.rs",
            Some("impl crate::Task {\n    pub fn run() {}\n}\n"),
        )];
        let using: &[Edit] = &[(
            "src/edited.rs",
            Some("pub fn edited() { crate::alpha(); crate::kept::kept(); }\n"),
        )];
        let unusing: &[Edit] = &[(
            "src/lib.rs",
            Some(
                "pub mod edited;\npub mod kept;\npub struct Task;\npub fn alpha() {}\nfn main() {}\n",
            ),
        )];
        let trees = TREES.iter().copied().chain([
            ("an implementation of a shared type", implementing),
            ("new uses of shared functions", using),
            ("a use taken away", unusing),
        ]);
        for (tree, edits) in trees {
            let worktree = LinkedWorktree::new(edits)?;
            let overlay = worktree.overlay_on(worktree.main_index()?)?;
            for path in ["src/kept.rs", "src/lib.rs"] {
                let is_edited = edits.iter().any(|(edited, _)| *edited == path);
                let is_shared = overlay
                    .index()
                    .takes_from_base(&rift_core::ProjectPath::new(path)?);
                assert_eq!(is_shared, !is_edited, "{tree}: {path}");
            }
            let layered = overlay.workspace_map();
            let mut whole = worktree.whole()?.workspace_map();
            assert!(!whole.hubs.is_empty(), "{tree}");
            assert_eq!(
                layered.referenced_symbols, whole.referenced_symbols,
                "{tree}"
            );
            assert!(!whole.entry_points.is_empty(), "{tree}");
            whole.revision = layered.revision.clone();
            assert_eq!(
                serde_json::to_value(&layered)?,
                serde_json::to_value(&whole)?,
                "{tree}"
            );
        }
        Ok(())
    }
}
