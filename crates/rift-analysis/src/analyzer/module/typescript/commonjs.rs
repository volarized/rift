use super::entry::RUNTIME_EXTENSIONS;
use super::{
    BTreeMap, BTreeSet, Entry, ModulePlacementInput, PackageFiles, PackageMetadata, PreparedModule,
    ProjectPath, SelectedFile, SyntaxExportKind, declaration_anchors_with_public, export_container,
    export_subpath_is_valid, observations, selected_source_is_valid,
};
use crate::ModuleObservation;
use rift_syntax::{
    EcmaScriptExtension, EcmaScriptLanguage, EcmaScriptNodeKind, EcmaScriptWellKnownName,
};
use std::collections::VecDeque;
use std::path::Path;

pub(super) fn prepare(
    input: &ModulePlacementInput<'_>,
    files: &PackageFiles<'_>,
    metadata: Option<&PackageMetadata>,
    selected: &[SelectedFile<'_>],
    observation: &ModuleObservation<'_>,
    implementation: &SelectedFile<'_>,
    prepared: &mut PreparedModule,
) {
    let Some(metadata) =
        metadata.filter(|metadata| admits(files, metadata, observation, implementation))
    else {
        prepared.unresolved_exports = true;
        return;
    };
    let mut pending =
        VecDeque::from([(implementation.path.clone(), observation.module().to_owned())]);
    let inventory = selected
        .iter()
        .map(|file| (file.path, file))
        .collect::<BTreeMap<_, _>>();
    let mut queued = BTreeSet::from([implementation.path.clone()]);
    while let Some((path, module)) = pending.pop_front() {
        let Some(file) = inventory.get(&path).copied().filter(|file| {
            file.syntax.language().name == EcmaScriptLanguage::JavaScript.as_str()
                && !is_mjs(file.path)
                && selected_source_is_valid(files, file)
        }) else {
            prepared.unresolved_exports = true;
            continue;
        };
        if !admit_file(input, file, &module, None, prepared) {
            prepared.unresolved_exports = true;
            continue;
        }
        if file
            .syntax
            .static_facts()
            .and_then(rift_syntax::StaticFacts::commonjs_export)
            .is_some_and(|export| export.synchronized)
        {
            prepared.commonjs_modules.insert(path.as_str().to_owned());
        }
        let Some(bindings) = file.syntax.export_bindings() else {
            prepared.unresolved_exports = true;
            continue;
        };
        for binding in bindings
            .iter()
            .filter(|binding| binding.kind == SyntaxExportKind::All)
        {
            let Some(relative) = binding
                .source
                .and_then(|range| observations::literal_module_name(file.source, range))
            else {
                prepared.unresolved_exports = true;
                continue;
            };
            let Some(target) =
                relative_target(file.path, &relative, |path| inventory.contains_key(path))
            else {
                prepared.unresolved_exports = true;
                continue;
            };
            // Resolved CommonJS filenames identify distinct defining modules.
            let target_module = format!("{}/{}", metadata.name, target.as_str());
            prepared.unresolved_exports = true;
            if queued.insert(target.clone()) {
                pending.push_back((target, target_module));
            }
        }
    }
}

/// Whether the observation is the package's own `require` entry of a `CommonJS` file.
pub(super) fn admits(
    files: &PackageFiles<'_>,
    metadata: &PackageMetadata,
    observation: &ModuleObservation<'_>,
    implementation: &SelectedFile<'_>,
) -> bool {
    metadata
        .module_type
        .as_deref()
        .is_none_or(|value| EcmaScriptWellKnownName::Commonjs.matches(value))
        && observation.export_conditions() == ["node", EcmaScriptWellKnownName::Require.as_str()]
        && !is_mjs(implementation.path)
        && entry_matches(files, metadata, observation)
}

pub(crate) fn admit_file(
    input: &ModulePlacementInput<'_>,
    file: &SelectedFile<'_>,
    module: &str,
    required: Option<&str>,
    prepared: &mut PreparedModule,
) -> bool {
    let path = file.path.as_str();
    let public = checked_names(file);
    let anchors = declaration_anchors_with_public(input, file, Some(module), &public);
    if required.is_some_and(|name| !anchors.contains_key(name))
        || prepared.anchors.get(path).is_some_and(|previous| {
            previous
                .iter()
                .any(|(name, identity)| anchors.get(name) != Some(identity))
        })
    {
        return false;
    }
    prepared.anchors.insert(path.to_owned(), anchors.into());
    prepared
        .public_names
        .entry(path.to_owned())
        .or_default()
        .extend(public);
    true
}

fn entry_matches(
    files: &PackageFiles<'_>,
    metadata: &PackageMetadata,
    observation: &ModuleObservation<'_>,
) -> bool {
    let target = if let Some(exports) = &metadata.exports {
        exports
            .observed_targets(
                &metadata.name,
                observation.module(),
                observation.export_conditions(),
            )
            .and_then(|(_, implementation)| observations::target_path(implementation))
    } else if observation.module() == metadata.name {
        match files.runtime(metadata.main(), None) {
            Entry::File(path) => Some(path),
            Entry::Unknown | Entry::Absent => None,
        }
    } else {
        None
    };
    target.as_ref() == Some(observation.implementation().path())
}

fn checked_names(file: &SelectedFile<'_>) -> BTreeSet<String> {
    let bindings = file
        .syntax
        .export_bindings()
        .unwrap_or_default()
        .iter()
        .filter(|binding| {
            binding.kind == SyntaxExportKind::Named
                && binding.source.is_none()
                && binding.local == binding.exported
        })
        .map(|binding| (binding.range, binding.local, binding.container.as_deref()))
        .collect::<BTreeSet<_>>();
    file.syntax
        .symbols()
        .iter()
        .filter(|symbol| {
            symbol.syntax_element_kind == Some(EcmaScriptNodeKind::AssignmentExpression.as_str())
                && bindings.contains(&(
                    symbol.item_range,
                    symbol.name_range,
                    export_container(symbol),
                ))
        })
        .map(|symbol| symbol.qualified_name.clone())
        .collect()
}

pub(crate) fn relative_target(
    path: &ProjectPath,
    relative: &str,
    exists: impl Fn(&ProjectPath) -> bool,
) -> Option<ProjectPath> {
    let relative = relative.strip_prefix("./")?;
    if !export_subpath_is_valid(relative) {
        return None;
    }
    let target = path.as_str().rsplit_once('/').map_or_else(
        || relative.to_owned(),
        |(directory, _)| format!("{directory}/{relative}"),
    );
    let exact = ProjectPath::new(&target).ok()?;
    if exists(&exact) {
        return Some(exact);
    }
    // Node `Module._findPath` / `tryExtensions` appends even to a written extension.
    RUNTIME_EXTENSIONS.into_iter().find_map(|extension| {
        let candidate = ProjectPath::new(format!("{target}{}", extension.as_str())).ok()?;
        exists(&candidate).then_some(candidate)
    })
}

fn is_mjs(path: &ProjectPath) -> bool {
    let path = Path::new(path.as_str());
    path.extension()
        .is_some_and(|extension| extension == &EcmaScriptExtension::Mjs.as_str()[1..])
        || path
            .file_name()
            .is_some_and(|name| name == EcmaScriptExtension::Mjs.as_str())
}

#[cfg(test)]
mod tests {
    use super::relative_target;
    use rift_core::ProjectPath;

    #[test]
    fn relative_require_uses_node_extensions_in_registration_order() {
        let from = ProjectPath::new("lib/main.cjs").expect("source path");
        for (relative, existing, expected) in [
            ("./child", vec!["lib/child", "lib/child.js"], "lib/child"),
            (
                "./child",
                vec!["lib/child.js", "lib/child.json", "lib/child.node"],
                "lib/child.js",
            ),
            (
                "./child",
                vec!["lib/child.json", "lib/child.node"],
                "lib/child.json",
            ),
            ("./child", vec!["lib/child.node"], "lib/child.node"),
            ("./child.ext", vec!["lib/child.ext.js"], "lib/child.ext.js"),
        ] {
            let found = relative_target(&from, relative, |path| existing.contains(&path.as_str()));
            assert_eq!(found.as_ref().map(ProjectPath::as_str), Some(expected));
        }
        assert!(
            relative_target(&from, "./child", |path| path.as_str() == "lib/child.mjs").is_none()
        );
    }
}
