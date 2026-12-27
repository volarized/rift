//! Engine targets named by admitted installed dependency sources.

use std::collections::{BTreeMap, BTreeSet, btree_map::Entry};
use std::fmt;
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};

use rift_analysis::{PackageImportRoot, PackageImportRootOrigin};
use rift_error::RiftError;
use rift_protocol::read::{SourceAddress, SourceUnitSpan, Symbol, SymbolAddress};
use rift_protocol::revision::Revision;
use rift_search::sparql::{
    GraphDatasetBuilder, GraphFact, RevisionIri, SymbolNode, SyntaxAddress, SyntaxFact,
    SyntaxLocation,
};
use rift_server::{CalleePackage, CalleeRoots, PackageCallee};

use super::edges::coverage_failure;

mod sources;
use sources::Sources;

#[derive(Debug)]
pub(super) struct InstalledTarget {
    pub(super) callee: PackageCallee,
    pub(super) symbol: Symbol,
    pub(super) revision: Revision,
    pub(super) unit: SourceAddress,
    pub(super) target_source: SourceUnitSpan,
    pub(super) source: Arc<String>,
    sources: Arc<Sources>,
    declarations: Vec<InstalledDeclaration>,
}

/// The package analyses one inventory walk captured, one per source set.
///
/// Every engine target that lands in an already captured source set is served from that
/// set's single analysis. The map holds at most one entry per distinct source set the
/// walk's targets landed in, and lives only as long as the walk.
#[derive(Debug, Default)]
pub(super) struct InstalledAnalyses {
    analyses: BTreeMap<SourceSet, Option<Arc<CapturedAnalysis>>>,
}

/// Which captured sources an engine target needs: its exact package or runtime release,
/// the document the engine answered and that document's path below the package root.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
struct SourceSet {
    package: SourcePackage,
    document: Option<String>,
    path: rift_core::ProjectPath,
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
enum SourcePackage {
    Installed(rift_core::PackageIdentity),
    Runtime(rift_protocol::read::RuntimeIdentity),
}

impl fmt::Display for SourcePackage {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Installed(package) => write!(
                formatter,
                "{}/{}@{}",
                package.manager, package.name, package.version
            ),
            Self::Runtime(runtime) => write!(formatter, "{}@{}", runtime.runtime, runtime.version),
        }
    }
}

/// The packages whose installed sources one publication could not analyze.
///
/// Every request of a publication captures installed sources again and meets the same
/// refusal, so the first one of a package is logged and the later ones are not. The set
/// holds at most one entry per installed package or runtime release.
#[derive(Debug, Default)]
pub(super) struct InstalledRefusals {
    logged: Mutex<BTreeSet<SourcePackage>>,
}

impl InstalledRefusals {
    /// Logs why no target in `file` is named, for the first refusal of `package`.
    fn log(&self, package: &SourcePackage, file: &rift_core::ProjectPath, error: &RiftError) {
        let first = self
            .logged
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(package.clone());
        if first {
            rift_tracing::warn!(
                component = "edges",
                package = %package,
                file = %file,
                error.slug = error.slug().as_str(),
                error = %error,
                "installed package sources were refused, so engine targets in them stay unnamed"
            );
        }
    }

    /// The packages logged so far, as the log spells them.
    #[cfg(test)]
    pub(super) fn packages(&self) -> Vec<String> {
        self.logged
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .map(ToString::to_string)
            .collect()
    }
}

impl SourceSet {
    /// `None` for a target outside every exact release, which no capture places.
    fn of(callee: &PackageCallee) -> Option<Self> {
        let package = match callee.package() {
            CalleePackage::Installed(package) => SourcePackage::Installed(package.clone()),
            CalleePackage::Runtime(runtime) => SourcePackage::Runtime(runtime.clone()),
            CalleePackage::StandardLibrary(_) => return None,
        };
        Some(Self {
            package,
            document: callee
                .document()
                .map(|document| document.as_str().to_owned()),
            path: callee.path().clone(),
        })
    }
}

/// One source set's bounded sources and the single package analysis built from them.
#[derive(Debug)]
struct CapturedAnalysis {
    sources: Arc<Sources>,
    analysis: rift_analysis::PackageAnalysis,
}

impl CapturedAnalysis {
    fn capture(
        callee: &PackageCallee,
        roots: &CalleeRoots,
        tree: &Path,
        accepted: &rift_protocol::configuration::WorkspaceConfiguration,
    ) -> Result<Self, RiftError> {
        let mut sources = Sources::capture(callee, roots, tree, accepted)?;
        let analysis = sources.analyze(callee, roots, tree)?;
        Ok(Self {
            sources: Arc::new(sources),
            analysis,
        })
    }
}

impl InstalledAnalyses {
    /// Places `callee` in its source set's analysis, capturing and analyzing that set only
    /// the first time a target of this walk lands in it. A set whose capture or analysis
    /// failed names none of its targets, and `refusals` logs why once per package.
    pub(super) fn target(
        &mut self,
        callee: PackageCallee,
        roots: &CalleeRoots,
        tree: &Path,
        accepted: &rift_protocol::configuration::WorkspaceConfiguration,
        refusals: &InstalledRefusals,
    ) -> Result<InstalledTarget, RiftError> {
        let Some(set) = SourceSet::of(&callee) else {
            return InstalledTarget::capture(callee, roots, tree, accepted);
        };
        let captured = match self.analyses.entry(set) {
            Entry::Occupied(held) => held.get().clone(),
            Entry::Vacant(vacant) => {
                let captured = CapturedAnalysis::capture(&callee, roots, tree, accepted)
                    .inspect_err(|error| {
                        refusals.log(&vacant.key().package, callee.path(), error);
                    })
                    .ok()
                    .map(Arc::new);
                vacant.insert(captured).clone()
            }
        }
        .ok_or_else(coverage_failure)?;
        InstalledTarget::select(callee, &captured)
    }
}

#[derive(Debug)]
struct InstalledDeclaration {
    range: rift_protocol::read::TextRange,
    kind: Option<String>,
}

impl InstalledTarget {
    pub(super) fn capture(
        callee: PackageCallee,
        roots: &CalleeRoots,
        tree: &Path,
        accepted: &rift_protocol::configuration::WorkspaceConfiguration,
    ) -> Result<Self, RiftError> {
        let captured = CapturedAnalysis::capture(&callee, roots, tree, accepted)?;
        Self::select(callee, &captured)
    }

    /// The declaration at `callee`'s position in an analysis of its own source set.
    fn select(callee: PackageCallee, captured: &CapturedAnalysis) -> Result<Self, RiftError> {
        let analysis = &captured.analysis;
        let source = Arc::clone(
            captured
                .sources
                .files
                .get(callee.path())
                .ok_or_else(coverage_failure)?,
        );
        let offset = u64::try_from(callee.byte_offset(&source)?).map_err(|_| coverage_failure())?;
        let selected = declaration_at(analysis, callee.path(), offset)?;
        let publication = analysis.publication();
        let symbol = publication
            .objects
            .iter()
            .find(|symbol| symbol.fqdn.as_ref() == Some(&selected.symbol))
            .ok_or_else(coverage_failure)?
            .clone();
        let declarations = publication
            .declarations
            .iter()
            .filter(|item| item.symbol == selected.symbol && item.unit == selected.unit)
            .map(|item| InstalledDeclaration {
                range: item.range.clone(),
                kind: item.syntax_element_kind.clone(),
            })
            .collect();
        Ok(Self {
            callee,
            symbol,
            revision: publication.revision.clone(),
            unit: selected.unit.clone(),
            target_source: SourceUnitSpan {
                unit: selected.unit.clone(),
                range: selected.range.clone(),
            },
            source,
            sources: Arc::clone(&captured.sources),
            declarations,
        })
    }

    pub(super) fn id(&self) -> Result<&SymbolAddress, RiftError> {
        self.symbol.fqdn.as_ref().ok_or_else(coverage_failure)
    }

    pub(super) fn same_origin(&self, other: &Self) -> bool {
        self.sources.same_origin(&other.sources)
    }

    pub(super) fn same_capture(&self, other: &Self) -> bool {
        self.unit == other.unit
            && self.revision == other.revision
            && self.sources.same_capture(&other.sources)
    }

    /// Whether a file this capture and the `later` one of the same installed package both hold
    /// changed between them.
    pub(super) fn changed_before(&self, later: &Self) -> bool {
        self.same_origin(later) && self.sources.differs_in_a_file(&later.sources)
    }

    /// Logs that the installed files of this target, the first of `targets`, changed while a
    /// query read them, for `reason`.
    pub(super) fn log_changed(&self, targets: usize, reason: &dyn fmt::Display) {
        let package = SourceSet::of(&self.callee).map(|set| set.package.to_string());
        rift_tracing::warn!(
            component = "edges",
            package = package.as_deref().unwrap_or_default(),
            file = %self.callee.path(),
            targets,
            reason = %reason,
            "installed dependency files changed while a query read them, so it answers from \
             what it read first"
        );
    }

    pub(super) fn verify(&self, roots: &CalleeRoots, tree: &Path) -> Result<(), RiftError> {
        self.sources.verify(&self.callee, roots, tree)
    }

    pub(super) fn project(
        &self,
        dataset: &mut GraphDatasetBuilder,
        include_syntax_element: Option<bool>,
    ) -> Result<(), RiftError> {
        let id = self.id()?;
        let revision = RevisionIri::of(&self.revision)?;
        dataset.insert(GraphFact::SymbolDetails {
            address: SymbolNode::Established(id),
            name: &self.symbol.name,
            kind: &self.symbol.kind.0,
            language: &self.symbol.language,
            revision: &revision,
        })?;
        if let Some(include_source) = include_syntax_element {
            for declaration in &self.declarations {
                let range = &declaration.range;
                let start = usize::try_from(range.start).map_err(|_| coverage_failure())?;
                let end = usize::try_from(range.end).map_err(|_| coverage_failure())?;
                let source = if include_source {
                    Some(self.source.get(start..end).ok_or_else(coverage_failure)?)
                } else {
                    None
                };
                let location = SyntaxLocation {
                    unit: &self.unit,
                    range,
                };
                let Some(kind) = declaration.kind.as_deref() else {
                    dataset.insert_contribution_excerpt(id, &revision, location, source)?;
                    continue;
                };
                dataset.insert(GraphFact::SyntaxElement(SyntaxFact {
                    address: SyntaxAddress::Contribution {
                        symbol: id,
                        span: location,
                        revision: &revision,
                        index: 0,
                    },
                    kind,
                    language: &self.symbol.language,
                    parent: None,
                    location: Some(location),
                    source,
                }))?;
            }
        }
        Ok(())
    }
}

fn python_import_root(
    import_root: &rift_core::ProjectPath,
) -> Result<PackageImportRoot, RiftError> {
    let import = import_root.as_str();
    let module = import
        .strip_suffix(".pyi")
        .or_else(|| import.strip_suffix(".py"))
        .unwrap_or(import);
    PackageImportRoot::new(
        None,
        vec![module.replace('/', ".")],
        PackageImportRootOrigin::Wheel,
    )
}

fn declaration_at<'a>(
    analysis: &'a rift_analysis::PackageAnalysis,
    path: &rift_core::ProjectPath,
    offset: u64,
) -> Result<&'a rift_protocol::index::PackageSymbol, RiftError> {
    let file = analysis
        .files()
        .iter()
        .find(|file| file.file().path() == path)
        .ok_or_else(coverage_failure)?;
    let declaration = file
        .file()
        .enclosing_symbol(offset, offset.checked_add(1).ok_or_else(coverage_failure)?)
        .ok_or_else(coverage_failure)?;
    if !declaration
        .name_range
        .is_some_and(|range| range.contains(offset))
        && offset != declaration.item_range.start
    {
        return Err(coverage_failure());
    }
    let identity = file
        .placement()
        .logical_identity_for_symbol(declaration)
        .ok_or_else(coverage_failure)?;
    let unit = file.placement().unit().to_string();
    analysis
        .publication()
        .declarations
        .iter()
        .find(|item| {
            item.symbol.as_str() == identity.as_str()
                && item.unit.as_str() == unit.as_str()
                && item.range.start <= offset
                && offset < item.range.end
        })
        .ok_or_else(coverage_failure)
}

/// Package analyses each test workspace ran, by workspace and engine document.
#[cfg(test)]
pub(super) mod runs {
    use std::collections::BTreeMap;
    use std::path::{Path, PathBuf};
    use std::sync::Mutex;

    static RUNS: Mutex<BTreeMap<(PathBuf, String), usize>> = Mutex::new(BTreeMap::new());

    pub(super) fn record(tree: &Path, callee: &rift_server::PackageCallee) {
        let document = callee.document().map_or_else(
            || callee.path().to_string(),
            |document| document.as_str().to_owned(),
        );
        if let Ok(mut runs) = RUNS.lock() {
            *runs.entry((tree.to_path_buf(), document)).or_default() += 1;
        }
    }

    /// How many package analyses `tree`'s reads ran for the engine document `document`.
    pub(in crate::server::candidates::graph_query) fn count(tree: &Path, document: &str) -> usize {
        RUNS.lock().map_or(0, |runs| {
            runs.get(&(tree.to_path_buf(), document.to_owned()))
                .copied()
                .unwrap_or(0)
        })
    }
}

#[cfg(test)]
mod tests;
