use super::{
    BTreeMap, BTreeSet, ByteRange, Entry, LogicalDeclaration, ModulePlacementInput, PackageFiles,
    PackageMetadata, PreparedModule, ProjectPath, SelectedFile, SymbolNamespace, SyntaxExportKind,
    binding_name, commonjs, map_files, prepare_file, selected_source_is_valid,
};
use crate::ModuleObservation;
use rift_protocol::language::ShippedLanguage;
use rift_syntax::EcmaScriptSymbolKind;
use rift_syntax::{EcmaScriptKeyword, EcmaScriptWellKnownName};

pub(super) fn prepare(
    input: &ModulePlacementInput<'_>,
    files: &PackageFiles<'_>,
    metadata: Option<&PackageMetadata>,
    selected: &[SelectedFile<'_>],
    observed: &BTreeMap<(ShippedLanguage, &str), BTreeSet<&ProjectPath>>,
    prepared: &mut PreparedModule,
) {
    let mut conflicts = BTreeSet::new();
    for observation in input.modules() {
        if observed
            .get(&(ShippedLanguage::JavaScript, observation.module()))
            .is_some_and(|holders| !holders.contains(observation.implementation().path()))
        {
            continue;
        }
        let Some(implementation) = selected_file(files, selected, observation.implementation())
        else {
            prepared.unresolved_exports = true;
            continue;
        };
        if ShippedLanguage::of(implementation.syntax.language())
            != Some(ShippedLanguage::JavaScript)
        {
            prepared.unresolved_exports = true;
            continue;
        }
        if observation.declarations().is_empty() {
            if observation
                .export_conditions()
                .contains(&EcmaScriptKeyword::Import.as_str())
                && observed
                    .get(&(ShippedLanguage::JavaScript, observation.module()))
                    .is_some_and(|paths| paths.contains(implementation.path))
            {
                continue;
            }
            commonjs::prepare(
                input,
                files,
                metadata,
                selected,
                observation,
                implementation,
                prepared,
            );
            continue;
        }
        for source in observation.declarations() {
            let Some(declarations) = selected_file(files, selected, *source) else {
                prepared.unresolved_exports = true;
                continue;
            };
            if !ShippedLanguage::of(declarations.syntax.language())
                .is_some_and(ShippedLanguage::is_typescript)
            {
                prepared.unresolved_exports = true;
                continue;
            }
            let containers = if let Some(metadata) = metadata {
                if !package_observation(files, metadata, observation, declarations) {
                    prepared.unresolved_exports = true;
                    continue;
                }
                vec![None]
            } else if matches!(input.namespace(), SymbolNamespace::Runtime { runtime, .. } if runtime == "node")
                && observation.export_conditions().is_empty()
            {
                ambient_containers(declarations, observation.module())
                    .into_iter()
                    .map(Some)
                    .collect()
            } else {
                Vec::new()
            };
            if containers.is_empty() {
                prepared.unresolved_exports = true;
                continue;
            }
            if !prepare_file(input, implementation, observation.module(), prepared)
                || !prepare_file(input, declarations, observation.module(), prepared)
            {
                continue;
            }
            for container in containers {
                let Some(types) = prepared.anchors.get(declarations.path.as_str()) else {
                    continue;
                };
                let Some(targets) = prepared.anchors.get(implementation.path.as_str()) else {
                    continue;
                };
                let mapped = map_files(declarations, implementation, types, targets, container);
                merge_mappings(prepared, declarations.path.as_str(), mapped, &mut conflicts);
            }
        }
    }
    for (path, name) in conflicts {
        if let Some(mappings) = prepared.mappings.get_mut(&path) {
            mappings.remove(&name);
        }
    }
}

/// An independently observed implementation can have its own, different
/// signature. Keep that checked declaration join at the implementation's path
/// when another observation won the package name. Never move a shared stub.
pub(super) fn join_path_builds(
    input: &ModulePlacementInput<'_>,
    files: &PackageFiles<'_>,
    metadata: &PackageMetadata,
    selected: &[SelectedFile<'_>],
    observed: &BTreeMap<(ShippedLanguage, &str), BTreeSet<&ProjectPath>>,
    prepared: &mut PreparedModule,
) {
    let mut conflicts = BTreeSet::new();
    for observation in input.modules() {
        let module = observation.module();
        let Some(winner) = observed.get(&(ShippedLanguage::JavaScript, module)) else {
            continue;
        };
        if winner.contains(observation.implementation().path())
            || observation.declarations().is_empty()
        {
            continue;
        }
        let Some(implementation) = javascript_file(files, selected, observation) else {
            continue;
        };
        for path in joined_files(files, metadata, selected, observation) {
            if observed
                .get(&(ShippedLanguage::TypeScript, module))
                .is_some_and(|held| held.contains(path))
            {
                continue;
            }
            let Some(declaration) = selected.iter().find(|file| file.path == path) else {
                continue;
            };
            let (Some(types), Some(targets)) = (
                prepared.anchors.get(path.as_str()),
                prepared.anchors.get(implementation.path.as_str()),
            ) else {
                continue;
            };
            let mapped = map_files(declaration, implementation, types, targets, None);
            merge_mappings(prepared, path.as_str(), mapped, &mut conflicts);
        }
    }
    for (path, name) in conflicts {
        if let Some(mappings) = prepared.mappings.get_mut(&path) {
            mappings.remove(&name);
        }
    }
}

/// The files admitted resolver observations give each module, by language.
pub(super) fn observed_files<'input>(
    input: &ModulePlacementInput<'input>,
    files: &PackageFiles<'_>,
    metadata: &PackageMetadata,
    selected: &[SelectedFile<'_>],
    imported: &BTreeSet<&str>,
) -> BTreeMap<(ShippedLanguage, &'input str), BTreeSet<&'input ProjectPath>> {
    let mut winners = BTreeMap::new();
    for observation in input.modules() {
        let Some(implementation) = javascript_file(files, selected, observation) else {
            continue;
        };
        let module = observation.module();
        let joined = joined_files(files, metadata, selected, observation);
        let admitted = if observation.declarations().is_empty() {
            let import = observation
                .export_conditions()
                .contains(&EcmaScriptKeyword::Import.as_str());
            if imported.contains(module) {
                import && describes_build(metadata, observation)
            } else {
                commonjs::admits(files, metadata, observation, implementation)
            }
        } else {
            !joined.is_empty()
        };
        if admitted {
            let conditions = observation.export_conditions();
            // The manifest decides which paths are admissible. Rank only those
            // observations, breaking ties by path, never by arrival order.
            let priority = if conditions.contains(&EcmaScriptKeyword::Import.as_str()) {
                0
            } else if conditions.contains(&EcmaScriptWellKnownName::Require.as_str()) {
                2
            } else {
                1
            };
            let candidate = (priority, observation.implementation().path());
            let (best, declarations) = winners
                .entry(module)
                .or_insert_with(|| (candidate, BTreeSet::new()));
            if candidate < *best {
                *best = candidate;
                declarations.clear();
            }
            if candidate == *best {
                declarations.extend(joined);
            }
        }
    }
    let mut observed = BTreeMap::new();
    for (module, ((_, path), declarations)) in winners {
        observed.insert(
            (ShippedLanguage::JavaScript, module),
            BTreeSet::from([path]),
        );
        observed.insert((ShippedLanguage::TypeScript, module), declarations);
    }
    observed.retain(|_, files| !files.is_empty());
    observed
}

/// Modules a build observed under `import` holds: the manifest's conditions describe that
/// build, its file is selected and is the one the static entries give the module. A declaration join does not change this selection.
pub(super) fn import_builds<'input>(
    input: &ModulePlacementInput<'input>,
    files: &PackageFiles<'_>,
    metadata: &PackageMetadata,
    selected: &[SelectedFile<'_>],
    entries: &BTreeMap<ProjectPath, Option<String>>,
) -> BTreeSet<&'input str> {
    input
        .modules()
        .iter()
        .filter(|observation| {
            let module = observation.module();
            observation.declarations().is_empty()
                && observation
                    .export_conditions()
                    .contains(&EcmaScriptKeyword::Import.as_str())
                && javascript_file(files, selected, observation).is_some()
                && entries
                    .get(observation.implementation().path())
                    .map(Option::as_deref)
                    == Some(Some(module))
                && describes_build(metadata, observation)
        })
        .map(|observation| observation.module())
        .collect()
}

fn javascript_file<'selected, 'source>(
    files: &PackageFiles<'_>,
    selected: &'selected [SelectedFile<'source>],
    observation: &ModuleObservation<'_>,
) -> Option<&'selected SelectedFile<'source>> {
    selected_file(files, selected, observation.implementation()).filter(|file| {
        ShippedLanguage::of(file.syntax.language()) == Some(ShippedLanguage::JavaScript)
    })
}

/// The selected declaration files the observation joins to its module.
fn joined_files<'input>(
    files: &PackageFiles<'_>,
    metadata: &PackageMetadata,
    selected: &[SelectedFile<'_>],
    observation: &ModuleObservation<'input>,
) -> BTreeSet<&'input ProjectPath> {
    observation
        .declarations()
        .iter()
        .filter(|source| {
            selected_file(files, selected, **source).is_some_and(|file| {
                ShippedLanguage::of(file.syntax.language())
                    .is_some_and(ShippedLanguage::is_typescript)
                    && package_observation(files, metadata, observation, file)
            })
        })
        .map(|source| source.path())
        .collect()
}

fn describes_build(metadata: &PackageMetadata, observation: &ModuleObservation<'_>) -> bool {
    metadata
        .exports
        .as_ref()
        .and_then(|exports| {
            exports.observed_targets(
                &metadata.name,
                observation.module(),
                observation.export_conditions(),
            )
        })
        .and_then(|(_, implementation)| target_path(implementation))
        .as_ref()
        == Some(observation.implementation().path())
}

fn selected_file<'selected, 'source>(
    files: &PackageFiles<'_>,
    selected: &'selected [SelectedFile<'source>],
    source: crate::PackageSource<'_>,
) -> Option<&'selected SelectedFile<'source>> {
    let mut matches = selected.iter().filter(|file| file.path == source.path());
    let file = matches.next()?;
    (matches.next().is_none()
        && file.source == source.text()
        && selected_source_is_valid(files, file))
    .then_some(file)
}

fn package_observation(
    files: &PackageFiles<'_>,
    metadata: &PackageMetadata,
    observation: &ModuleObservation<'_>,
    declarations: &SelectedFile<'_>,
) -> bool {
    let conditions = observation.export_conditions();
    if conditions.contains(&EcmaScriptKeyword::Import.as_str())
        && conditions.contains(&EcmaScriptWellKnownName::Require.as_str())
    {
        return false;
    }
    if conditions.iter().any(|condition| {
        !(EcmaScriptKeyword::Import.matches(condition)
            || EcmaScriptWellKnownName::Require.matches(condition)
            || EcmaScriptKeyword::Default.matches(condition)
            || matches!(*condition, "node" | "browser"))
    }) || metadata.types_versions.is_some()
    {
        return false;
    }
    let targets = if let Some(exports) = &metadata.exports {
        if conditions.is_empty() {
            return false;
        }
        exports
            .observed_targets(&metadata.name, observation.module(), conditions)
            .and_then(|(types, implementation)| target_path(types).zip(target_path(implementation)))
    } else if observation.module() == metadata.name {
        let implementation = match (metadata.main(), metadata.module.as_deref()) {
            (Some(main), Some(module)) if main != module => {
                if conditions == [EcmaScriptKeyword::Import.as_str()] {
                    target_path(module)
                } else if conditions == [EcmaScriptWellKnownName::Require.as_str()] {
                    established(files.runtime(Some(main), None))
                } else {
                    None
                }
            }
            (main, module) => established(files.runtime(main, module)),
        };
        established(files.types(metadata)).zip(implementation)
    } else {
        None
    };
    targets.is_some_and(|(types, implementation)| {
        &types == declarations.path && &implementation == observation.implementation().path()
    })
}

fn established(entry: Entry) -> Option<ProjectPath> {
    match entry {
        Entry::File(path) => Some(path),
        Entry::Unknown | Entry::Absent => None,
    }
}

pub(super) fn target_path(target: &str) -> Option<ProjectPath> {
    ProjectPath::new(target.strip_prefix("./").unwrap_or(target)).ok()
}

fn ambient_containers<'source>(file: &'source SelectedFile<'_>, module: &str) -> Vec<&'source str> {
    let declarations = file
        .syntax
        .symbols()
        .iter()
        .filter(|symbol| {
            symbol.kind == EcmaScriptSymbolKind::Namespace.as_str()
                && symbol.container.is_none()
                && symbol
                    .name_range
                    .and_then(|range| literal_module_name(file.source, range))
                    .is_some()
        })
        .collect::<Vec<_>>();
    let mut pending = vec![module.to_owned()];
    let mut visited = BTreeSet::new();
    let mut containers = BTreeSet::new();
    while let Some(module) = pending.pop() {
        if !visited.insert(module.clone()) {
            continue;
        }
        for declaration in &declarations {
            if declaration
                .name_range
                .and_then(|range| literal_module_name(file.source, range))
                .as_deref()
                != Some(module.as_str())
            {
                continue;
            }
            containers.insert(declaration.qualified_name.as_str());
            for binding in file.syntax.export_bindings().unwrap_or_default() {
                if binding.kind == SyntaxExportKind::All
                    && binding.container.as_deref() == Some(declaration.qualified_name.as_str())
                    && let Some(target) = binding
                        .source
                        .and_then(|range| binding_name(file.source, range))
                {
                    pending.push(target);
                }
            }
        }
    }
    containers.into_iter().collect()
}

pub(super) fn literal_module_name(source: &str, range: ByteRange) -> Option<String> {
    let start = usize::try_from(range.start).ok()?;
    let end = usize::try_from(range.end).ok()?;
    let token = source.get(start..end)?;
    matches!(token.as_bytes().first(), Some(b'\'' | b'"'))
        .then(|| binding_name(source, range))
        .flatten()
}

fn merge_mappings(
    prepared: &mut PreparedModule,
    path: &str,
    mapped: BTreeMap<String, LogicalDeclaration>,
    conflicts: &mut BTreeSet<(String, String)>,
) {
    let accepted = prepared.mappings.entry(path.to_owned()).or_default();
    for (name, declaration) in mapped {
        if accepted.get(&name).is_some_and(|previous| {
            previous.identity != declaration.identity || previous.language != declaration.language
        }) {
            prepared.unresolved_exports = true;
            conflicts.insert((path.to_owned(), name));
        } else {
            accepted.insert(name, declaration);
        }
    }
}

#[cfg(test)]
mod tests {
    use rift_syntax::{SyntaxProvider, SyntaxSource, TypeScriptDialect, TypeScriptSyntaxProvider};

    use super::{SelectedFile, ambient_containers};

    #[test]
    fn ambient_observation_requires_literal_module_and_recorded_reexport() {
        let fixture_file_key_1 = rift_core::FileKey::released(
            concat!(
                module_path!(),
                "::ambient_observation_requires_literal_module_and_recorded_reexport"
            )
            .to_owned(),
            "1".to_owned(),
            "source".to_owned(),
        );

        for (source, expected) in [
            (
                "declare module \"fs\" { export function readFile(): void; }",
                1,
            ),
            (
                "declare module \"fs\" { export * from \"node:fs\"; } declare module \"node:fs\" { export function readFile(): void; }",
                2,
            ),
            (
                "declare namespace fs { export function readFile(): void; }",
                0,
            ),
            (
                "namespace outer { export namespace fs { export function readFile() {} } }",
                0,
            ),
            (
                "declare module \"node:fs\" { export function readFile(): void; }",
                0,
            ),
        ] {
            let path = rift_core::ProjectPath::new("fs.d.ts").expect("declaration path");
            let facts = TypeScriptSyntaxProvider::new(TypeScriptDialect::TypeScript)
                .analyze(
                    SyntaxSource {
                        path: &path,
                        text: source,
                        identity: Some(&fixture_file_key_1),
                    },
                    rift_syntax::SyntaxLimits::default(),
                )
                .expect("ambient source parses")
                .into_facts();
            let selected = SelectedFile {
                path: &path,
                source,
                syntax: &facts,
                identity: fixture_file_key_1.clone(),
            };
            assert_eq!(
                ambient_containers(&selected, "fs").len(),
                expected,
                "{source}"
            );
        }
    }
}
