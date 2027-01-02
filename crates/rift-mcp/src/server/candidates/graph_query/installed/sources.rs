//! Bounded original sources used to place an engine target.

use rift_protocol::language::ShippedLanguage;
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rift_analysis::{
    ExactPackageInput, ExactPackageLimits, IndexedFile, PackageAnalysis, PackageAnalyzer,
    PackageImportRoot, PackageSource, PackageSyntax, PackageSyntaxIdentity, RequestedSources,
    RustTarget,
};
use rift_core::{ContributionOrigin, ProjectPath, SourceLocation};
use rift_error::{ErrorContext, ErrorValue, RiftError, errors};
use rift_protocol::identity::SymbolNamespace;
use rift_protocol::read::{Language, SourceKind};
use rift_server::{CalleePackage, CalleeRoots, PackageCallee};
use rift_syntax::{SyntaxProvider as _, SyntaxSource};

use super::{InstalledRecords, coverage_failure, python_import_root};

/// Most places without a file that one analysis is kept with, and the bytes of their paths.
/// Each is looked at again before the analysis answers another question.
const ABSENT_PATHS_MAX: usize = 4_096;
const ABSENT_BYTES_MAX: usize = 1 << 20;

/// Paths a module of the captured files could have had, where no file stands.
#[derive(Debug, Default)]
struct Absent {
    paths: BTreeSet<String>,
    /// The bytes of `paths`.
    bytes: usize,
    /// Whether there were more than the bounds admit. None is held then.
    is_over: bool,
}

impl Absent {
    fn note(&mut self, path: &str) {
        if self.is_over || self.paths.contains(path) {
            return;
        }
        self.bytes = self.bytes.saturating_add(path.len());
        self.is_over = self.paths.len() >= ABSENT_PATHS_MAX || self.bytes > ABSENT_BYTES_MAX;
        if self.is_over {
            self.paths.clear();
            self.bytes = 0;
        } else {
            self.paths.insert(path.to_owned());
        }
    }
}

#[derive(Debug)]
pub(super) struct Sources {
    pub(super) files: BTreeMap<ProjectPath, Arc<String>>,
    context: BTreeMap<ProjectPath, String>,
    absent: Absent,
    owner: SymbolNamespace,
    origin: ContributionOrigin,
    language: Language,
    import_roots: Vec<PackageImportRoot>,
    root: Option<PathBuf>,
    limits: ExactPackageLimits,
    /// The target the installed sources are built for, which is the host's.
    target: Option<RustTarget>,
}

impl Sources {
    pub(super) fn capture(
        callee: &PackageCallee,
        roots: &CalleeRoots,
        tree: &Path,
        accepted: &rift_protocol::configuration::WorkspaceConfiguration,
    ) -> Result<Self, RiftError> {
        let limits = ExactPackageLimits::from_configuration(accepted)?;
        let bytes_max = accepted.providers.syntax.max_file.bytes();
        let (owner, origin) = target_owner(callee)?;
        let (source, import_root, root, metadata) = if let Some(source) = callee.captured_source() {
            if u64::try_from(source.len()).map_or(true, |bytes| bytes > bytes_max) {
                return Err(coverage_failure()
                    .with(ErrorContext::new("path", callee.path().as_str()))
                    .with(ErrorContext::new(
                        "source_bytes",
                        ErrorValue::unsigned(source.len()),
                    ))
                    .with(ErrorContext::new(
                        "source_bytes_max",
                        ErrorValue::unsigned(bytes_max),
                    )));
            }
            (source.to_owned(), None, None, None)
        } else {
            let (file, source, metadata) =
                roots.capture_package_call(callee, &[tree], bytes_max)?;
            (
                source,
                file.import_root().cloned(),
                Some(file.root().filesystem_path().to_path_buf()),
                metadata,
            )
        };
        let extension = Path::new(callee.path().as_str())
            .extension()
            .and_then(std::ffi::OsStr::to_str)
            .ok_or_else(coverage_failure)?;
        let provider = target_language(&owner, extension)?;
        let mut import_roots = Vec::new();
        if provider == ShippedLanguage::Python {
            import_roots.push(match &owner {
                SymbolNamespace::Runtime { .. } => PackageImportRoot::runtime(owner.clone(), None)?,
                _ => python_import_root(import_root.as_ref().ok_or_else(coverage_failure)?)?,
            });
        }
        let mut captured = Self {
            files: BTreeMap::from([(callee.path().clone(), Arc::new(source))]),
            context: BTreeMap::new(),
            absent: Absent::default(),
            owner,
            origin,
            language: provider.language(),
            import_roots,
            root,
            limits,
            target: RustTarget::host(),
        };
        if let Some(metadata) = metadata {
            captured
                .context
                .insert(ProjectPath::new("package.json")?, metadata);
        }
        if provider == ShippedLanguage::Rust {
            let manifest = match &captured.owner {
                SymbolNamespace::Runtime { .. } => {
                    let directory = callee
                        .path()
                        .as_str()
                        .split('/')
                        .next()
                        .ok_or_else(coverage_failure)?;
                    ProjectPath::new(format!("{directory}/Cargo.toml"))?
                }
                _ => ProjectPath::new("Cargo.toml")?,
            };
            let text = roots.capture_package_source(callee, &[tree], &manifest, bytes_max)?;
            captured.context.insert(manifest, text);
        }
        Ok(captured)
    }

    fn input<'a>(
        &'a self,
        files: &'a [PackageSource<'a>],
        context: &'a [PackageSource<'a>],
    ) -> Result<ExactPackageInput<'a>, RiftError> {
        ExactPackageInput::new(
            &self.owner,
            &self.language,
            &self.origin,
            files,
            self.limits,
        )?
        .with_import_roots(&self.import_roots)?
        .with_framework_context(context, &[])
        .map(|input| input.with_rust_target(self.target))
    }

    pub(super) fn analyze(
        &mut self,
        callee: &PackageCallee,
        roots: &CalleeRoots,
        tree: &Path,
    ) -> Result<PackageAnalysis, RiftError> {
        #[cfg(test)]
        super::runs::record(tree, callee);
        let mut parsed = BTreeMap::<ProjectPath, IndexedFile>::new();
        if ShippedLanguage::of(&self.language) == Some(ShippedLanguage::Rust) {
            self.capture_modules(callee, roots, tree, &mut parsed)?;
        }
        let files = sources(&self.files);
        let context = context_sources(&self.context);
        let input = self.input(&files, &context)?;
        PackageAnalyzer::analyze_with_syntax(input, 1, |source| {
            let file = parsed.get(source.path())?;
            Some(PackageSyntax::new(
                PackageSyntaxIdentity {
                    source_identity: file.file_key().clone(),
                    language: file.syntax().language().clone(),
                    limits: self.limits.syntax(),
                    analyzer_revision: rift_analysis::analyzer_revision().0,
                },
                Arc::clone(file.syntax_facts()),
            ))
        })
    }

    fn capture_modules(
        &mut self,
        callee: &PackageCallee,
        roots: &CalleeRoots,
        tree: &Path,
        parsed: &mut BTreeMap<ProjectPath, IndexedFile>,
    ) -> Result<(), RiftError> {
        let selected = BTreeSet::from([callee.path().clone()]);
        let root = self.root.as_ref().ok_or_else(coverage_failure)?.clone();
        let absent = RefCell::new(Absent::default());
        let stands = |path: &str| {
            let stands = root.join(path).is_file();
            if !stands {
                absent.borrow_mut().note(path);
            }
            stands
        };
        loop {
            let files = sources(&self.files);
            let context = context_sources(&self.context);
            let input = self.input(&files, &context)?;
            for (file, (path, source)) in files.iter().zip(&self.files) {
                if parsed.contains_key(path) {
                    continue;
                }
                let document = rift_syntax::RustSyntaxProvider::default().analyze(
                    SyntaxSource {
                        path,
                        text: source.as_str(),
                        identity: Some(&input.source_identity(*file)),
                    },
                    self.limits.syntax(),
                )?;
                let file_key = document
                    .source_identity()
                    .ok_or_else(coverage_failure)?
                    .clone();
                parsed.insert(
                    path.clone(),
                    IndexedFile::new_with_shared_syntax(
                        path.clone(),
                        Arc::clone(source),
                        file_key,
                        false,
                        document.into_package_facts(),
                    ),
                );
            }
            let documents = parsed.values().collect::<Vec<_>>();
            let requested = input.module_placement_input().module_source_paths(
                &documents,
                // An installed package has no crate root beside its library.
                (&stands, &|_| Ok(Vec::new())),
                &selected,
                RequestedSources::Modules,
            )?;
            let missing = requested
                .into_iter()
                .filter(|path| !self.files.contains_key(path))
                .collect::<Vec<_>>();
            if missing.is_empty() {
                self.absent = absent.take();
                return Ok(());
            }
            for path in missing {
                let held = self.files.len().saturating_add(self.context.len());
                if held >= self.limits.files_max() as usize {
                    return Err(errors::analysis::package_input_too_many_files()
                        .field("package_files_max")
                        .bound(self.limits.files_max())
                        .observed(held.saturating_add(1))
                        .error()
                        .with(ErrorContext::new("path", path.as_str())));
                }
                let remaining = self
                    .limits
                    .bytes_max()
                    .checked_sub(u64::try_from(self.text_bytes()).map_err(|_| coverage_failure())?)
                    .ok_or_else(coverage_failure)?;
                let file_max = u64::try_from(self.limits.syntax().source_bytes_max())
                    .map_err(|_| coverage_failure())?;
                let text = roots
                    .capture_package_source(callee, &[tree], &path, remaining.min(file_max))
                    .map_err(|error| {
                        if remaining >= file_max {
                            return error;
                        }
                        // The file was admitted under what the package's other files left.
                        error.with(ErrorContext::new(
                            "package_bytes_max",
                            ErrorValue::unsigned(self.limits.bytes_max()),
                        ))
                    })?;
                self.files.insert(path, Arc::new(text));
            }
        }
    }

    /// The stat records of these files, in path order, of a time before each held its text. An
    /// unchanged record then names the text held here. `None` when one has changed since, and
    /// for sources over a bound, see [`Self::is_over`].
    pub(super) fn settled_stats(
        &self,
        callee: &PackageCallee,
        roots: &CalleeRoots,
        tree: &Path,
    ) -> Option<Arc<InstalledRecords>> {
        if self.is_over() {
            return None;
        }
        let paths = self.files.keys().chain(self.context.keys());
        if callee.captured_source().is_some() {
            self.verify(callee, roots, tree).ok()?;
            return InstalledRecords::of_file(callee, roots, tree).map(Arc::new);
        }
        let files = roots.package_file_stats(callee, &[tree], paths).ok()?;
        self.verify(callee, roots, tree).ok()?;
        Some(Arc::new(InstalledRecords {
            embedded: None,
            files,
            absent: self
                .absent
                .paths
                .iter()
                .filter_map(|path| self.root.as_ref().map(|root| root.join(path)))
                .collect(),
            roots: roots.target_roots(callee, &[tree]).ok()?,
        }))
    }

    /// Whether a capture for `callee` under `accepted` would hold these files with this text.
    pub(super) fn still_current(
        &self,
        stats: &InstalledRecords,
        (callee, roots, tree): (&PackageCallee, &CalleeRoots, &Path),
        accepted: &rift_protocol::configuration::WorkspaceConfiguration,
    ) -> bool {
        let root = self.root.as_deref();
        ExactPackageLimits::from_configuration(accepted).is_ok_and(|limits| limits == self.limits)
            && match callee.captured_source() {
                Some(_) => self.verify(callee, roots, tree).is_ok(),
                None => stats.current(),
            }
            && !self
                .absent
                .paths
                .iter()
                .any(|path| root.is_some_and(|root| root.join(path).is_file()))
    }

    /// Whether modules of these files were looked for at more places than are held, so a new
    /// file at one of them would go unnoticed.
    pub(super) const fn is_over(&self) -> bool {
        self.absent.is_over
    }

    /// The bytes of the texts of these files.
    fn text_bytes(&self) -> usize {
        self.files
            .values()
            .map(|text| text.len())
            .chain(self.context.values().map(String::len))
            .fold(0, usize::saturating_add)
    }

    /// How many bytes these sources hold.
    pub(super) fn retained_bytes(&self) -> usize {
        use rift_protocol::{btree_material_bytes, retained_bytes};

        let paths = self.files.keys().chain(self.context.keys());
        let modules = self
            .import_roots
            .iter()
            .flat_map(PackageImportRoot::modules);
        let root = self.root.as_ref();
        [
            std::mem::size_of::<Self>(),
            self.text_bytes(),
            retained_bytes(paths),
            btree_material_bytes::<ProjectPath, Arc<String>>(self.files.len()),
            std::mem::size_of::<String>().saturating_mul(self.files.len()),
            btree_material_bytes::<ProjectPath, String>(self.context.len()),
            btree_material_bytes::<String, ()>(self.absent.paths.len()),
            self.absent.bytes,
            // The origin names the release that the owner names.
            retained_bytes([&self.owner, &self.owner]),
            retained_bytes([&self.language]),
            std::mem::size_of_val(self.import_roots.as_slice()),
            retained_bytes(modules),
            root.map_or(0, |root| root.as_os_str().len()),
        ]
        .into_iter()
        .fold(0, usize::saturating_add)
    }

    pub(super) fn same_origin(&self, other: &Self) -> bool {
        self.owner == other.owner && self.origin == other.origin && self.root == other.root
    }

    pub(super) fn same_capture(&self, other: &Self) -> bool {
        self.files == other.files
            && self.context == other.context
            && self.owner == other.owner
            && self.origin == other.origin
    }

    /// Whether a file both captures hold has another text in `other`.
    pub(super) fn differs_in_a_file(&self, other: &Self) -> bool {
        let differs = |(path, text): (&ProjectPath, &Arc<String>)| {
            other.files.get(path).is_some_and(|theirs| theirs != text)
        };
        let context_differs = |(path, text): (&ProjectPath, &String)| {
            other.context.get(path).is_some_and(|theirs| theirs != text)
        };
        self.files.iter().any(differs) || self.context.iter().any(context_differs)
    }

    pub(super) fn verify(
        &self,
        callee: &PackageCallee,
        roots: &CalleeRoots,
        tree: &Path,
    ) -> Result<(), RiftError> {
        if let Some(source) = callee.captured_source() {
            return if self.files.get(callee.path()).map(|text| text.as_str()) == Some(source) {
                Ok(())
            } else {
                Err(coverage_failure())
            };
        }
        let (file, current, metadata) = roots.capture_package_call(
            callee,
            &[tree],
            u64::try_from(
                self.files
                    .get(callee.path())
                    .ok_or_else(coverage_failure)?
                    .len(),
            )
            .map_err(|_| coverage_failure())?,
        )?;
        if self.files.get(callee.path()).map(|text| text.as_str()) != Some(current.as_str())
            || self.context.get(&ProjectPath::new("package.json")?) != metadata.as_ref()
            || file.origin() != self.origin.location().ok_or_else(coverage_failure)?
        {
            return Err(coverage_failure());
        }
        for (path, source) in self
            .files
            .iter()
            .map(|(path, source)| (path, source.as_str()))
            .chain(
                self.context
                    .iter()
                    .map(|(path, source)| (path, source.as_str())),
            )
        {
            if path == callee.path() || path.as_str() == "package.json" {
                continue;
            }
            let current = roots.capture_package_source(
                callee,
                &[tree],
                path,
                u64::try_from(source.len()).map_err(|_| coverage_failure())?,
            )?;
            if current != source {
                return Err(coverage_failure());
            }
        }
        Ok(())
    }
}

fn sources(files: &BTreeMap<ProjectPath, Arc<String>>) -> Vec<PackageSource<'_>> {
    files
        .iter()
        .map(|(path, source)| PackageSource::new(path, source))
        .collect()
}

fn context_sources(files: &BTreeMap<ProjectPath, String>) -> Vec<PackageSource<'_>> {
    files
        .iter()
        .map(|(path, source)| PackageSource::new(path, source))
        .collect()
}

fn target_owner(
    callee: &PackageCallee,
) -> Result<(SymbolNamespace, ContributionOrigin), RiftError> {
    let origin = match callee.package() {
        CalleePackage::Installed(package) => SourceLocation::Dependency {
            package: package.clone(),
        },
        CalleePackage::Runtime(runtime) => SourceLocation::Stdlib {
            runtime: Some(runtime.clone()),
        },
        CalleePackage::StandardLibrary(_) => return Err(coverage_failure()),
    };
    let owner = match callee.package() {
        CalleePackage::Installed(package) => package.namespace()?,
        CalleePackage::Runtime(runtime) => runtime.namespace()?,
        CalleePackage::StandardLibrary(_) => return Err(coverage_failure()),
    };
    Ok((
        owner,
        ContributionOrigin::new(Some(origin), SourceKind::Authored)?,
    ))
}

fn target_language(owner: &SymbolNamespace, extension: &str) -> Result<ShippedLanguage, RiftError> {
    match (owner, extension) {
        (SymbolNamespace::Package { manager, .. }, "py" | "pyi") if manager == "pypi" => {
            Ok(ShippedLanguage::Python)
        }
        (SymbolNamespace::Package { manager, .. }, "rs") if manager == "cargo" => {
            Ok(ShippedLanguage::Rust)
        }
        (SymbolNamespace::Runtime { runtime }, "py" | "pyi")
            if matches!(runtime.as_str(), "cpython" | "python") =>
        {
            Ok(ShippedLanguage::Python)
        }
        (SymbolNamespace::Runtime { runtime }, "rs")
            if ShippedLanguage::from_identity_segment(runtime) == Some(ShippedLanguage::Rust) =>
        {
            Ok(ShippedLanguage::Rust)
        }
        (SymbolNamespace::Package { manager, .. }, "ts" | "mts" | "cts" | "tsx")
            if manager == "npm" =>
        {
            Ok(ShippedLanguage::TypeScript)
        }
        (SymbolNamespace::Package { manager, .. }, "js" | "mjs" | "cjs" | "jsx")
            if manager == "npm" =>
        {
            Ok(ShippedLanguage::JavaScript)
        }
        (SymbolNamespace::Runtime { runtime }, "ts" | "mts" | "cts" | "js" | "mjs" | "cjs")
            if runtime == "node" =>
        {
            Ok(ShippedLanguage::JavaScript)
        }
        _ => Err(coverage_failure()),
    }
}

#[cfg(test)]
mod tests {
    use rift_protocol::identity::SymbolAddress;

    use super::super::CapturedAnalysis;
    use super::*;

    const SOURCE: &str = "pub mod sys { #[cfg(unix)] pub fn native() {} #[cfg(windows)] pub fn other() {} }\n#[cfg(unix)] pub fn run() { sys::native() }\n#[cfg(windows)] pub fn call() { sys::other() }\npub fn outside() { sys::native(); sys::other(); }\n";

    /// Installed sources of a package or runtime with [`SOURCE`].
    fn installed(
        owner: SymbolNamespace,
        location: SourceLocation,
        target: Option<RustTarget>,
    ) -> Sources {
        let manifest = if matches!(owner, SymbolNamespace::Runtime { .. }) {
            "core/Cargo.toml"
        } else {
            "Cargo.toml"
        };
        let path = manifest.replace("Cargo.toml", "src/lib.rs");
        Sources {
            files: BTreeMap::from([(
                ProjectPath::new(path).expect("source path"),
                Arc::new(SOURCE.to_owned()),
            )]),
            context: BTreeMap::from([(
                ProjectPath::new(manifest).expect("manifest path"),
                "[package]\nname='core'\nversion='1.0.0'\n".to_owned(),
            )]),
            absent: Absent::default(),
            owner,
            origin: ContributionOrigin::new(Some(location), SourceKind::Authored).expect("origin"),
            language: Language {
                name: "rust".to_owned(),
                dialect: None,
            },
            import_roots: Vec::new(),
            root: None,
            limits: ExactPackageLimits::new(16, 65_536),
            target,
        }
    }

    fn analyzed(sources: &Sources) -> PackageAnalysis {
        let files = super::sources(&sources.files);
        let context = context_sources(&sources.context);
        let input = sources.input(&files, &context).expect("installed input");
        PackageAnalyzer::analyze(input, 1).expect("installed analysis")
    }

    /// Guarded calls bind to their own target. An unguarded caller sees the host's target.
    fn calls(
        owner: SymbolNamespace,
        location: SourceLocation,
        target: Option<RustTarget>,
    ) -> [bool; 2] {
        let analysis = analyzed(&installed(owner, location, target));
        let calls = |caller: &str, callee: &str| {
            analysis.publication().edges.iter().any(|edge| {
                edge.from.as_str().ends_with(caller)
                    && edge.kinds.contains(&rift_protocol::read::EdgeKind::Calls)
                    && SymbolAddress::parse(edge.to.as_str()).is_ok_and(|identity| {
                        identity.path().declarations().last().map(String::as_str) == Some(callee)
                    })
            })
        };
        assert!(calls("#run", "native") && !calls("#run", "other"));
        assert!(calls("#call", "other") && !calls("#call", "native"));
        ["native", "other"].map(|callee| calls("#outside", callee))
    }

    fn package() -> rift_protocol::read::PackageIdentity {
        rift_protocol::read::PackageIdentity {
            manager: "cargo".to_owned(),
            registry: "crates.io".to_owned(),
            name: "core".to_owned(),
            version: "1.0.0".to_owned(),
        }
    }

    #[test]
    fn places_without_a_file_are_held_up_to_a_bound() {
        let mut absent = Absent::default();
        for place in 0..ABSENT_PATHS_MAX {
            absent.note(&format!("src/{place}.rs"));
        }
        absent.note("src/0.rs");
        assert!(!absent.is_over);
        assert_eq!(absent.paths.len(), ABSENT_PATHS_MAX);
        for place in ["src/other.rs", "src/0.rs"] {
            absent.note(place);
            assert!(absent.is_over && absent.paths.is_empty(), "{place}");
        }

        let mut absent = Absent::default();
        absent.note(&"a".repeat(ABSENT_BYTES_MAX));
        assert!(!absent.is_over);
        absent.note("b");
        assert!(absent.is_over && absent.paths.is_empty());
    }

    #[test]
    fn one_installed_symbol_keeps_declarations_across_units() {
        let location = SourceLocation::Dependency { package: package() };
        let mut sources = installed(
            package().namespace().expect("owner"),
            location,
            RustTarget::host(),
        );
        let root = ProjectPath::new("src/lib.rs").expect("root");
        sources.files.insert(
            root.clone(),
            Arc::new("pub struct Version; mod extra;".to_owned()),
        );
        sources.files.insert(
            ProjectPath::new("src/extra.rs").expect("module"),
            Arc::new("use crate::Version; impl Version { pub fn major(&self) {} }".to_owned()),
        );
        let analysis = analyzed(&sources);
        let held = CapturedAnalysis::of(sources, None, analysis, &root).expect("capture");
        let units = held
            .declarations
            .iter()
            .filter(|item| item.symbol.as_str().ends_with("#Version"))
            .map(|item| &item.unit)
            .collect::<BTreeSet<_>>();
        assert_eq!(units.len(), 2);
    }

    #[test]
    fn the_size_of_an_analysis_counts_the_texts_it_holds() {
        const TEXT_BYTES: usize = 10_000;

        let location = SourceLocation::Dependency { package: package() };
        let owner = package().namespace().expect("package owner");
        let sources = installed(owner, location, RustTarget::host());
        let analysis = analyzed(&sources);
        let path = ProjectPath::new("src/lib.rs").expect("source path");
        let stat = rift_core::FileStat::of(&std::fs::metadata(".").expect("fixture metadata"));
        let mut held = CapturedAnalysis::of(sources, None, analysis, &path).expect("analysis");
        let text = "a".repeat(TEXT_BYTES);
        let mut before = held.retained_bytes();
        let mut assert_grown = |held: &CapturedAnalysis, part: &str| {
            let bytes = held.retained_bytes();
            assert!(bytes >= before + TEXT_BYTES, "{part}: {before} to {bytes}");
            before = bytes;
        };

        let mut symbol = held.symbols[0].clone();
        symbol.name.clone_from(&text);
        held.symbols.push(symbol);
        assert_grown(&held, "symbol");
        let mut declaration = held.declarations[0].clone();
        declaration.kind = Some(text.clone());
        held.declarations.push(declaration);
        assert_grown(&held, "declaration");
        let sources = Arc::get_mut(&mut held.sources).expect("unshared sources");
        sources.absent.note(&text);
        assert_grown(&held, "place without a file");
        held.stats = Some(Arc::new(InstalledRecords {
            embedded: None,
            files: vec![(PathBuf::from("src/lib.rs"), stat); TEXT_BYTES],
            absent: Vec::new(),
            roots: CalleeRoots::default(),
        }));
        assert_grown(&held, "stat records");
    }

    #[test]
    fn installed_sources_follow_the_target_of_their_host() {
        let package = package();
        let runtime = rift_protocol::read::RuntimeIdentity {
            runtime: "rust".to_owned(),
            version: "1.98.1".to_owned(),
        };
        let owners = [
            (
                package.namespace().expect("package owner"),
                SourceLocation::Dependency { package },
            ),
            (
                runtime.namespace().expect("runtime owner"),
                SourceLocation::Stdlib {
                    runtime: Some(runtime),
                },
            ),
        ];
        for (owner, location) in owners {
            for (triple, expected) in [
                ("aarch64-apple-darwin", [true, false]),
                ("x86_64-unknown-linux-gnu", [true, false]),
                ("x86_64-pc-windows-msvc", [false, true]),
            ] {
                let target = RustTarget::from_triple(triple);
                assert!(target.is_some(), "{triple}");
                assert_eq!(
                    calls(owner.clone(), location.clone(), target),
                    expected,
                    "{triple}"
                );
            }
            assert_eq!(
                calls(owner, location, RustTarget::host()),
                [cfg!(unix), cfg!(windows)]
            );
        }
    }

    #[test]
    fn installed_rust_exports_are_kept_only_after_they_fit() {
        use super::super::{KeptAnalyses, SourcePackage, SourceSet};
        let set = SourceSet {
            package: SourcePackage::Installed(package()),
            path: ProjectPath::new("src/lib.rs").expect("root"),
            document: None,
        };
        let capture = |bytes| {
            let location = SourceLocation::Dependency { package: package() };
            let mut sources = installed(
                package().namespace().expect("owner"),
                location,
                RustTarget::host(),
            );
            sources.files.insert(
                set.path.clone(),
                Arc::new(
                    "pub mod inner { pub struct Thing; } pub use crate::inner::Thing as Public;"
                        .to_owned(),
                ),
            );
            let analysis =
                rift_analysis::ResolutionBudget::new(bytes, || false).enter(|| analyzed(&sources));
            let stats = Arc::new(InstalledRecords {
                embedded: None,
                files: Vec::new(),
                absent: Vec::new(),
                roots: CalleeRoots::default(),
            });
            Arc::new(
                CapturedAnalysis::of(sources, Some(stats), analysis, &set.path).expect("capture"),
            )
        };
        let kept = KeptAnalyses::default();
        let short = capture(1);
        assert!(short.aliases.is_empty());
        kept.keep(&set, &short);
        assert!(kept.lock().get(&set).is_none());
        let complete = capture(1 << 20);
        assert!(
            complete
                .aliases
                .values()
                .flat_map(|names| names.iter())
                .any(|name| name.as_str().ends_with("#Public"))
        );
        kept.keep(&set, &complete);
        assert!(Arc::ptr_eq(
            kept.lock().get(&set).expect("complete"),
            &complete
        ));
    }
}
