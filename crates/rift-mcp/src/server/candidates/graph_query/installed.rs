//! Engine targets named by admitted installed dependency sources.

use std::collections::{BTreeMap, BTreeSet, btree_map::Entry};
use std::fmt;
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};

use rift_analysis::{AnalyzedFile, PackageAnalysis, PackageImportRoot, PackageImportRootOrigin};
use rift_error::RiftError;
use rift_protocol::read::{
    Language, SourceAddress, SourceUnitSpan, Symbol, SymbolAddress, SymbolKind,
};
use rift_protocol::revision::Revision;
use rift_search::sparql::{
    GraphDatasetBuilder, GraphFact, RevisionIri, SymbolNode, SyntaxAddress, SyntaxFact,
    SyntaxLocation,
};
use rift_server::{CalleePackage, CalleeRoots, PackageCallee};

use super::edges::coverage_failure;

mod kept;
mod records;
mod sources;
use kept::Kept;
pub(in crate::server) use records::InstalledRecords;
use sources::Sources;

/// Most bytes of package analyses a served workspace keeps between questions. Past it the
/// analyses nobody asked for the longest are released.
const KEPT_BYTES_MAX: usize = 64 << 20;

#[derive(Debug)]
pub(in crate::server) struct InstalledTarget {
    pub(super) callee: PackageCallee,
    pub(super) symbol: InstalledSymbol,
    pub(super) revision: Revision,
    pub(super) unit: SourceAddress,
    pub(super) target_source: SourceUnitSpan,
    source_map: Option<Arc<rift_protocol::index::SourceByteMap>>,
    pub(in crate::server) source: Arc<String>,
    sources: Arc<Sources>,
    pub(super) aliases: Arc<BTreeSet<SymbolAddress>>,
    declarations: Vec<InstalledDeclaration>,
    pub(in crate::server) records: Option<Arc<InstalledRecords>>,
}

/// The package analyses one inventory walk captured, one per source set.
///
/// Every engine target that lands in an already captured source set is served from that
/// set's single analysis. The map holds at most one entry per distinct source set the
/// walk's targets landed in, and lives only as long as the walk. [`KeptAnalyses`] serves the
/// next walk.
#[derive(Debug, Default)]
pub(in crate::server) struct InstalledAnalyses {
    analyses: BTreeMap<SourceSet, Option<Arc<CapturedAnalysis>>>,
}

/// The package analyses kept from earlier questions, within [`KEPT_BYTES_MAX`].
///
/// One is used again while the stat record of each file it read is the same and the
/// configuration sets the same bounds.
#[derive(Debug)]
pub(crate) struct KeptAnalyses(Mutex<Kept<SourceSet, Arc<CapturedAnalysis>>>);

impl Default for KeptAnalyses {
    fn default() -> Self {
        Self(Mutex::new(Kept::within(KEPT_BYTES_MAX)))
    }
}

impl KeptAnalyses {
    fn lock(&self) -> std::sync::MutexGuard<'_, Kept<SourceSet, Arc<CapturedAnalysis>>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Keeps `captured` for the next question about `set`, unless a file changed while it was
    /// analyzed. One over a bound is logged and not kept, so the next question analyzes the
    /// files again.
    fn keep(&self, set: &SourceSet, captured: &Arc<CapturedAnalysis>) {
        if captured.limited {
            return;
        }
        let is_over = captured.sources.is_over();
        if captured.stats.is_none() && !is_over {
            return;
        }
        let bytes = captured
            .retained_bytes()
            .saturating_add(set.retained_bytes());
        if is_over || !self.lock().insert(set.clone(), Arc::clone(captured), bytes) {
            rift_tracing::warn!(
                component = "edges",
                package = %set.package,
                file = %set.path,
                bytes,
                bytes_max = KEPT_BYTES_MAX,
                "the analysis of an installed file is too large to keep, so each question about \
                 it analyzes the file again"
            );
        }
    }

    /// Releases the analyses `targets` were placed in, whose files have changed.
    pub(super) fn release<'target>(
        &self,
        targets: impl IntoIterator<Item = &'target InstalledTarget>,
    ) {
        let changed: Vec<_> = targets.into_iter().map(|target| &target.sources).collect();
        self.lock()
            .retain(|held| !changed.iter().any(|one| Arc::ptr_eq(one, &held.sources)));
    }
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
pub(in crate::server) struct InstalledRefusals {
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

    /// The bytes a kept analysis holds for this key.
    fn retained_bytes(&self) -> usize {
        let package = match &self.package {
            SourcePackage::Installed(package) => rift_protocol::retained_bytes([package]),
            SourcePackage::Runtime(runtime) => rift_protocol::retained_bytes([runtime]),
        };
        rift_protocol::btree_material_bytes::<Self, Arc<CapturedAnalysis>>(1)
            .saturating_add(package)
            .saturating_add(self.document.as_ref().map_or(0, String::capacity))
            .saturating_add(rift_protocol::retained_bytes([&self.path]))
    }
}

/// One source set's bounded sources, and what the single package analysis built from them
/// says about the document the engine answered.
#[derive(Debug)]
struct CapturedAnalysis {
    /// This walk can use the completed answers, but another walk must retry the rest.
    limited: bool,
    sources: Arc<Sources>,
    /// The stat records of `sources`, absent when a file changed while it was analyzed.
    stats: Option<Arc<InstalledRecords>>,
    file: AnalyzedFile,
    revision: Revision,
    declarations: Vec<InstalledDeclaration>,
    /// Unambiguous public re-exports, indexed by the declaration they name.
    aliases: BTreeMap<SymbolAddress, Arc<BTreeSet<SymbolAddress>>>,
    /// The symbols `declarations` declare.
    symbols: Vec<InstalledSymbol>,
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
        let stats = sources.settled_stats(callee, roots, tree);
        Self::of(sources, stats, analysis, callee.path())
    }

    /// What `analysis`, the one of `sources`, says about the document at `path`.
    fn of(
        sources: Sources,
        stats: Option<Arc<InstalledRecords>>,
        analysis: PackageAnalysis,
        path: &rift_core::ProjectPath,
    ) -> Result<Self, RiftError> {
        let (publication, files, semantics, _) = analysis.into_parts();
        let limited = semantics.has_limited_lookups();
        drop(semantics);
        let file = files
            .into_iter()
            .find(|file| file.file().path() == path)
            .ok_or_else(coverage_failure)?;
        let unit = file.placement().unit().to_string();
        let named: BTreeSet<_> = publication
            .declarations
            .iter()
            .filter(|item| item.unit.as_str() == unit)
            .map(|item| &item.symbol)
            .collect();
        // Keep publication order across the units of every symbol of this file.
        let declarations = publication
            .declarations
            .iter()
            .filter(|item| named.contains(&item.symbol))
            .map(InstalledDeclaration::of)
            .collect();
        let mut bindings = BTreeMap::<SymbolAddress, Option<SymbolAddress>>::new();
        for edge in &publication.edges {
            if edge.kinds.contains(&rift_protocol::read::EdgeKind::Aliases)
                && edge.provider == rift_protocol::read::EdgeProvider::Static
                && edge.producer.is_none()
                && edge
                    .target_revision
                    .as_ref()
                    .is_none_or(|revision| revision == &publication.revision)
            {
                bindings
                    .entry(edge.from.clone())
                    .and_modify(|held| {
                        if held.as_ref() != Some(&edge.to) {
                            *held = None;
                        }
                    })
                    .or_insert_with(|| Some(edge.to.clone()));
            }
        }
        let mut aliases = BTreeMap::<SymbolAddress, BTreeSet<SymbolAddress>>::new();
        for (alias, target) in bindings {
            if let Some(target) = target
                && named.contains(&target)
            {
                aliases.entry(target).or_default().insert(alias);
            }
        }
        let aliases = aliases
            .into_iter()
            .map(|(target, names)| (target, Arc::new(names)))
            .collect();
        let symbols = publication.objects.into_iter();
        let symbols = symbols
            .filter_map(InstalledSymbol::of)
            .filter(|symbol| named.contains(&symbol.id))
            .collect();
        Ok(Self {
            limited,
            stats,
            sources: Arc::new(sources),
            file,
            revision: publication.revision,
            aliases,
            declarations,
            symbols,
        })
    }

    /// The bytes this analysis holds.
    fn retained_bytes(&self) -> usize {
        let parts = [
            std::mem::size_of::<Self>(),
            self.stats
                .as_ref()
                .map_or(0, |records| records.retained_bytes()),
            self.file.retained_bytes(),
            rift_protocol::btree_material_bytes::<SymbolAddress, Arc<BTreeSet<SymbolAddress>>>(
                self.aliases.len(),
            ),
            self.aliases.values().fold(0usize, |bytes, names| {
                bytes
                    .saturating_add(rift_protocol::btree_material_bytes::<SymbolAddress, ()>(
                        names.len(),
                    ))
                    .saturating_add(rift_protocol::retained_bytes(names.iter()))
            }),
            self.sources.retained_bytes(),
        ];
        let declarations = self.declarations.iter();
        let declarations = declarations.map(InstalledDeclaration::retained_bytes);
        let symbols = self.symbols.iter().map(InstalledSymbol::retained_bytes);
        let all = parts.into_iter().chain(declarations).chain(symbols);
        all.fold(0, usize::saturating_add)
    }

    fn still_current(
        &self,
        at: (&PackageCallee, &CalleeRoots, &Path),
        accepted: &rift_protocol::configuration::WorkspaceConfiguration,
    ) -> bool {
        self.stats
            .as_ref()
            .is_some_and(|stats| self.sources.still_current(stats, at, accepted))
    }
}

impl InstalledAnalyses {
    /// Rehydrates a checked small record through the bounded analyses. A retained analysis
    /// with this exact record needs no second file check; a miss captures the sources anew.
    /// A record of the global index holds one file, so an analysis answers for it when it
    /// finds the same address and release at the position in that unchanged file.
    pub(in crate::server) fn reread(
        &mut self,
        record: &super::edges::retained::Record,
        kept: &KeptAnalyses,
        tree: &Path,
        accepted: &rift_protocol::configuration::WorkspaceConfiguration,
        refusals: &InstalledRefusals,
    ) -> Option<InstalledTarget> {
        let set = SourceSet::of(&record.callee)?;
        let captured = self
            .analyses
            .entry(set.clone())
            .or_insert_with(|| {
                let held = kept.lock().get(&set).cloned();
                let held = held.filter(|held| {
                    if record.is_published {
                        let at = (&record.callee, &record.files.roots, tree);
                        return held.still_current(at, accepted);
                    }
                    held.stats
                        .as_ref()
                        .is_some_and(|files| Arc::ptr_eq(files, &record.files))
                });
                held.or_else(|| {
                    let captured = CapturedAnalysis::capture(
                        &record.callee,
                        &record.files.roots,
                        tree,
                        accepted,
                    )
                    .inspect_err(|error| refusals.log(&set.package, record.callee.path(), error))
                    .ok()
                    .map(Arc::new)?;
                    kept.keep(&set, &captured);
                    Some(captured)
                })
            })
            .as_ref()?;
        let target = InstalledTarget::select(record.callee.clone(), captured).ok()?;
        if target.id() != &record.address || target.revision != record.revision {
            return None;
        }
        let files = target.records.as_ref()?;
        let is_same = if record.is_published {
            files.hold(&record.files)
        } else {
            let source = target.unit.with_range(target.target_source.range.clone());
            source.is_ok_and(|source| source == record.source) && files.same(&record.files)
        };
        is_same.then_some(target)
    }

    /// Search references use the same installed bytes and positional lookup as graph walks.
    pub(in crate::server) fn installed_declaration(
        &mut self,
        kept: &KeptAnalyses,
        callee: &PackageCallee,
        roots: &CalleeRoots,
        tree: &Path,
        accepted: &rift_protocol::configuration::WorkspaceConfiguration,
        refusals: &InstalledRefusals,
    ) -> Option<rift_server::CalleeDeclaration> {
        let CalleePackage::Runtime(runtime) = callee.package() else {
            return None;
        };
        let target = self
            .target(kept, callee.clone(), roots, tree, accepted, refusals)
            .ok()?;
        Some(rift_server::CalleeDeclaration {
            id: target.symbol.id,
            kind: rift_protocol::read::ExactKind(target.symbol.kind),
            origin: rift_core::SourceLocation::Stdlib {
                runtime: Some(runtime.clone()),
            },
            revision: target.revision,
            target_source: Some(target.target_source),
            target_origin: None,
        })
    }

    /// Places `callee` in its source set's analysis, which is taken from `kept` or captured
    /// the first time a target of this walk lands in it. A set whose capture or analysis
    /// failed names none of its targets, and `refusals` logs why once per package.
    pub(super) fn target(
        &mut self,
        kept: &KeptAnalyses,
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
                let set = vacant.key();
                let held = kept.lock().get(set).cloned();
                let current =
                    held.filter(|held| held.still_current((&callee, roots, tree), accepted));
                let captured = current.or_else(|| {
                    let captured = CapturedAnalysis::capture(&callee, roots, tree, accepted)
                        .inspect_err(|error| refusals.log(&set.package, callee.path(), error))
                        .ok()
                        .map(Arc::new)?;
                    kept.keep(set, &captured);
                    Some(captured)
                });
                vacant.insert(captured).clone()
            }
        }
        .ok_or_else(coverage_failure)?;
        InstalledTarget::select(callee, &captured)
    }
}

/// What names one symbol of an installed document.
#[derive(Clone, Debug)]
pub(super) struct InstalledSymbol {
    id: SymbolAddress,
    name: String,
    /// Its kind in the words of its language.
    kind: String,
    pub(super) kinds: Vec<SymbolKind>,
    pub(super) language: Language,
}

impl InstalledSymbol {
    /// `None` for a symbol without an established address.
    fn of(symbol: Symbol) -> Option<Self> {
        Some(Self {
            id: symbol.fqdn?,
            name: symbol.name,
            kind: symbol.kind.0,
            kinds: symbol.kinds,
            language: symbol.language,
        })
    }

    fn retained_bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            .saturating_add(rift_protocol::retained_bytes([&self.id]))
            .saturating_add(rift_protocol::retained_bytes([&self.name, &self.kind]))
            .saturating_add(rift_protocol::retained_bytes(&self.kinds))
            .saturating_add(rift_protocol::retained_bytes([&self.language]))
    }
}

/// One declaration of an installed document.
#[derive(Clone, Debug)]
struct InstalledDeclaration {
    symbol: SymbolAddress,
    unit: SourceAddress,
    range: rift_protocol::read::TextRange,
    kind: Option<String>,
}

impl InstalledDeclaration {
    fn of(item: &rift_protocol::index::PackageSymbol) -> Self {
        Self {
            symbol: item.symbol.clone(),
            unit: item.unit.clone(),
            range: item.range.clone(),
            kind: item.syntax_element_kind.clone(),
        }
    }

    fn retained_bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            .saturating_add(rift_protocol::retained_bytes([&self.symbol]))
            .saturating_add(rift_protocol::retained_bytes([&self.unit]))
            .saturating_add(self.kind.as_ref().map_or(0, String::capacity))
    }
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
        let source = Arc::clone(
            captured
                .sources
                .files
                .get(callee.path())
                .ok_or_else(coverage_failure)?,
        );
        let offset = u64::try_from(callee.byte_offset(&source)?).map_err(|_| coverage_failure())?;
        let selected = declaration_at(&captured.file, &captured.declarations, offset)?;
        let symbol = captured
            .symbols
            .iter()
            .find(|symbol| symbol.id == selected.symbol)
            .ok_or_else(coverage_failure)?
            .clone();
        let mut declarations: Vec<_> = captured
            .declarations
            .iter()
            .filter(|item| item.symbol == selected.symbol)
            .cloned()
            .collect();
        // The publication's unit is shared by every release. A source
        // offered for a later selection must name this particular release.
        let origin = match callee.package() {
            CalleePackage::Installed(package) => {
                Some(rift_protocol::identity::ReleaseOrigin::from(
                    rift_protocol::identity::Registry::parse(&package.registry)?,
                ))
            }
            CalleePackage::Runtime(_) => None,
            CalleePackage::StandardLibrary(_) => return Err(coverage_failure()),
        };
        let mut target_source = SourceUnitSpan {
            unit: selected.unit.clone(),
            range: captured.file.file().original_range(selected.range.clone()),
        };
        let unit = rift_protocol::source_bytes::selected_source_address(
            &target_source,
            &captured.revision,
            origin.as_ref(),
        )?
        .without_range();
        target_source.unit.clone_from(&unit);
        for declaration in &mut declarations {
            declaration.unit = rift_protocol::source_bytes::selected_source_address(
                &SourceUnitSpan {
                    unit: declaration.unit.clone(),
                    range: declaration.range.clone(),
                },
                &captured.revision,
                origin.as_ref(),
            )?
            .without_range();
        }
        Ok(Self {
            callee,
            symbol,
            revision: captured.revision.clone(),
            aliases: captured
                .aliases
                .get(&selected.symbol)
                .cloned()
                .unwrap_or_default(),
            unit,
            target_source,
            source_map: captured.file.file().source_byte_map(),
            source,
            sources: Arc::clone(&captured.sources),
            records: captured.stats.clone(),
            declarations,
        })
    }

    // Only Rust follows installed modules into other files. The Python byte
    // map belongs to the selected document alone.
    fn unit_map(&self, unit: &SourceAddress) -> Option<&rift_protocol::index::SourceByteMap> {
        self.source_map.as_deref().filter(|_| *unit == self.unit)
    }

    /// Select text with the engine's UTF-8 positions even when a graph
    /// location refers to bytes of a single-byte source.
    pub(super) fn decoded_range(
        &self,
        unit: &SourceAddress,
        range: &rift_protocol::read::TextRange,
    ) -> Result<rift_protocol::read::TextRange, RiftError> {
        match self.unit_map(unit) {
            Some(map) => map.decoded_range(range).ok_or_else(coverage_failure),
            None => Ok(range.clone()),
        }
    }

    /// The kept declaration, without asking a language engine.
    pub(in crate::server) fn candidate(
        &self,
    ) -> Result<rift_protocol::symbol_read::SymbolCandidate, RiftError> {
        use rift_protocol::read::{ExactKind, SourceKind, SourceLocationKind, SymbolOrigin};
        use rift_protocol::symbol_read::{CandidateSymbol, SymbolCandidate, SymbolSource};
        let (package, runtime, location) = match self.callee.package() {
            CalleePackage::Installed(package) => {
                (Some(package.clone()), None, SourceLocationKind::Dependency)
            }
            CalleePackage::Runtime(runtime) => {
                (None, Some(runtime.clone()), SourceLocationKind::Stdlib)
            }
            CalleePackage::StandardLibrary(_) => return Err(coverage_failure()),
        };
        let range = &self.target_source.range;
        let decoded = self.decoded_range(&self.unit, range)?;
        let start = usize::try_from(decoded.start).map_err(|_| coverage_failure())?;
        let end = usize::try_from(decoded.end).map_err(|_| coverage_failure())?;
        let before = self.source.get(..start).ok_or_else(coverage_failure)?;
        let text = self.source.get(start..end).ok_or_else(coverage_failure)?;
        Ok(SymbolCandidate {
            symbol: CandidateSymbol {
                fqdn: self.id().clone(),
                name: self.symbol.name.clone(),
                kind: ExactKind(self.symbol.kind.clone()),
                kinds: self.symbol.kinds.clone(),
            },
            binding: None,
            sources: vec![SymbolSource {
                uri: self.unit.with_range(range.clone())?,
                language: self.symbol.language.clone(),
                origin: SymbolOrigin {
                    location: Some(location),
                    package,
                    runtime,
                    source_kind: SourceKind::Authored,
                },
                line: Some(
                    u64::try_from(before.bytes().filter(|byte| *byte == b'\n').count())
                        .unwrap_or(u64::MAX)
                        .saturating_add(1),
                ),
                visibility: None,
                signatures: Vec::new(),
                documentation: Vec::new(),
                preview: Some(text.lines().take(5).collect::<Vec<_>>().join("\n")),
                lines: Some(u64::try_from(text.lines().count()).unwrap_or(u64::MAX)),
            }],
        })
    }

    pub(super) const fn id(&self) -> &SymbolAddress {
        &self.symbol.id
    }

    pub(in crate::server) fn same_origin(&self, other: &Self) -> bool {
        self.sources.same_origin(&other.sources)
    }

    pub(super) fn same_capture(&self, other: &Self) -> bool {
        self.revision == other.revision && self.sources.same_capture(&other.sources)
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

    pub(super) fn unit_text(&self, unit: &SourceAddress) -> Result<&str, RiftError> {
        if *unit == self.unit {
            return Ok(&self.source);
        }
        let rift_protocol::identity::SourceTarget::Path(path) = unit.target() else {
            return Err(coverage_failure());
        };
        if !self.declarations.iter().any(|item| item.unit == *unit) {
            return Err(coverage_failure());
        }
        self.sources
            .files
            .get(&rift_core::ProjectPath::new(path.as_str())?)
            .map(|text| text.as_str())
            .ok_or_else(coverage_failure)
    }

    pub(super) fn project(
        &self,
        dataset: &mut GraphDatasetBuilder,
        include_syntax_element: Option<bool>,
    ) -> Result<(), RiftError> {
        let id = self.id();
        let revision = RevisionIri::of(&self.revision)?;
        dataset.insert(GraphFact::SymbolDetails {
            address: SymbolNode::Established(id),
            name: &self.symbol.name,
            kind: &self.symbol.kind,
            language: &self.symbol.language,
            revision: &revision,
        })?;
        if let Some(include_source) = include_syntax_element {
            for (index, declaration) in (0_u64..).zip(&self.declarations) {
                let range = &declaration.range;
                let start = usize::try_from(range.start).map_err(|_| coverage_failure())?;
                let end = usize::try_from(range.end).map_err(|_| coverage_failure())?;
                let source = if include_source {
                    Some(
                        self.unit_text(&declaration.unit)?
                            .get(start..end)
                            .ok_or_else(coverage_failure)?,
                    )
                } else {
                    None
                };
                let original = match self.unit_map(&declaration.unit) {
                    Some(map) => map.original_range(range).ok_or_else(coverage_failure)?,
                    None => range.clone(),
                };
                let location = SyntaxLocation {
                    unit: &declaration.unit,
                    range: &original,
                };
                let Some(kind) = declaration.kind.as_deref() else {
                    dataset.insert_contribution_excerpt(id, &revision, location, index, source)?;
                    continue;
                };
                dataset.insert(GraphFact::SyntaxElement(SyntaxFact {
                    address: SyntaxAddress::Contribution {
                        symbol: id,
                        span: location,
                        revision: &revision,
                        index,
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

/// The one of `declarations` whose name in `file` stands at `offset`.
fn declaration_at<'a>(
    file: &AnalyzedFile,
    declarations: &'a [InstalledDeclaration],
    offset: u64,
) -> Result<&'a InstalledDeclaration, RiftError> {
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
    declarations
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

    /// How many package analyses `tree`'s reads ran for any document.
    pub(in crate::server::candidates::graph_query) fn total(tree: &Path) -> usize {
        RUNS.lock().map_or(0, |runs| {
            let own = runs.iter().filter(|((root, _), _)| root == tree);
            own.map(|(_, count)| count).sum()
        })
    }
}

#[cfg(test)]
mod tests;
