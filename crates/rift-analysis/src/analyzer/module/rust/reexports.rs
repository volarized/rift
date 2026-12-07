//! Ordinary reexports retain the scope where their use declaration was authored.

use std::collections::{BTreeMap, BTreeSet};

use rift_core::ProjectPath;
use rift_protocol::identity::SymbolFqdn;
use rift_syntax::{ByteRange, RustKeyword, RustSymbolKind, StaticBindingKind};

use super::{LocalDeclarations, implementations, macros, requested_path, source_identifier};
use crate::analyzer::module::SelectedFile;

type Request = (Vec<String>, macros::Export);

pub(super) struct Glob {
    namespace: Vec<String>,
    file: ProjectPath,
    range: ByteRange,
    target: Vec<String>,
    visibility: Option<ByteRange>,
}

/// Ordinary imports use the same authored module scopes as declarations.
pub(super) fn collect(
    file: &SelectedFile<'_>,
    namespace: &[String],
    anchors: &BTreeMap<String, SymbolFqdn>,
    requested: &mut Vec<Request>,
    globs: &mut Vec<Glob>,
) {
    let Some(facts) = file.syntax.static_facts() else {
        return;
    };
    let Some(scopes) = file.syntax.scope() else {
        return;
    };
    let modules = implementations::module_items(file)
        .filter(|symbol| RustSymbolKind::Module.matches(symbol.kind))
        .filter_map(|symbol| {
            Some((
                symbol.body_range?,
                anchors.get(&symbol.qualified_name)?.qualified_path(),
            ))
        })
        .collect::<BTreeMap<_, _>>();
    let bindings = facts
        .bindings()
        .iter()
        .filter_map(|binding| match binding.kind {
            StaticBindingKind::RustUse { path } => Some((path, binding.name)),
            _ => None,
        })
        .collect::<BTreeMap<_, _>>();
    for imported in facts.rust_uses() {
        let Some(visibility) = imported.visibility else {
            continue;
        };
        let module = if super::file_scope(file.source) == Some(imported.scope) {
            namespace
        } else if let Some(module) = modules.get(&imported.scope) {
            module
        } else {
            continue;
        };
        if facts.rust_macro_barriers().iter().any(|(barrier, _)| {
            barrier.start <= imported.range.start && imported.range.end <= barrier.end
        }) {
            continue;
        }
        let Some((_, Some(children))) = scopes.iter().find(|(scope, _)| *scope == imported.scope)
        else {
            continue;
        };
        let Some(range) = children
            .iter()
            .find(|range| range.start <= visibility.start && imported.range.end <= range.end)
        else {
            continue;
        };
        let Some(target) = import_segments(file, &imported.path) else {
            continue;
        };
        let restriction = macros::text_range(file.source, visibility)
            .filter(|text| !RustKeyword::Pub.matches(text))
            .map(|_| visibility);
        if imported.glob {
            globs.push(Glob {
                namespace: module.to_vec(),
                file: file.path.clone(),
                range: *range,
                target,
                visibility: restriction,
            });
        } else if let Some(name) = bindings
            .get(&imported.range)
            .and_then(|range| macros::text_range(file.source, *range))
            .and_then(source_identifier)
        {
            if RustKeyword::Placeholder.matches(&name) {
                continue;
            }
            requested.push((
                module.to_vec(),
                (file.path.clone(), *range, name, target, restriction),
            ));
        }
    }
}

fn import_segments(file: &SelectedFile<'_>, ranges: &[ByteRange]) -> Option<Vec<String>> {
    let mut segments = Vec::new();
    for range in ranges {
        let mut text = String::new();
        if !rift_syntax::tokens(file.source, *range, file.syntax.syntax_limits()?, |token| {
            if let Some(token) = macros::text_range(file.source, token) {
                text.push_str(token);
                true
            } else {
                false
            }
        }) {
            return None;
        }
        for segment in text.trim_start_matches("::").split("::") {
            segments.push(source_identifier(segment)?);
        }
    }
    if segments.len() > 1
        && segments
            .last()
            .is_some_and(|last| RustKeyword::SelfValue.matches(last))
    {
        segments.pop();
    }
    Some(segments)
}

/// Expand local globs into ordinary requests so visibility, admission and ambiguity
/// checks remain identical for explicit and glob reexports.
pub(super) fn expand(
    globs: &[Glob],
    declarations: &LocalDeclarations<'_>,
    requested: &mut Vec<Request>,
    work: &mut usize,
    work_max: usize,
) -> Option<()> {
    let mut candidates = declarations
        .by_path
        .keys()
        .cloned()
        .collect::<BTreeSet<_>>();
    let explicit = requested
        .iter()
        .map(|(module, (_, _, name, _, _))| (module.clone(), name.clone()))
        .collect::<BTreeSet<_>>();
    for (module, (_, _, name, _, _)) in requested.iter() {
        let mut path = module.clone();
        path.push(name.clone());
        candidates.insert(path);
    }
    let mut seen = BTreeSet::new();
    for _ in 0..=globs.len() {
        let mut added = Vec::new();
        for (index, glob) in globs.iter().enumerate() {
            let Some(target) = requested_path(&glob.namespace, &glob.target) else {
                continue;
            };
            for path in candidates.range(target.clone()..) {
                *work = work.checked_add(1)?;
                if *work > work_max {
                    return None;
                }
                if !path.starts_with(&target) {
                    break;
                }
                if path.len() != target.len() + 1 {
                    continue;
                }
                let name = path.last()?.clone();
                if explicit.contains(&(glob.namespace.clone(), name.clone()))
                    || !seen.insert((index, name.clone()))
                {
                    continue;
                }
                let mut target = glob.target.clone();
                target.push(name.clone());
                requested.push((
                    glob.namespace.clone(),
                    (
                        glob.file.clone(),
                        glob.range,
                        name.clone(),
                        target,
                        glob.visibility,
                    ),
                ));
                let mut path = glob.namespace.clone();
                path.push(name);
                added.push(path);
            }
        }
        if added.is_empty() {
            break;
        }
        candidates.extend(added);
    }
    Some(())
}

/// Bounds declaration lookup and glob expansion by the captured syntax limits.
pub(super) fn work_max(limits: rift_syntax::SyntaxLimits) -> Option<usize> {
    limits
        .syntax_elements_max()
        .checked_mul(limits.syntax_depth_max())
}

/// Qualifies literal macro exports at the file module where they were requested.
pub(super) fn qualify(namespace: &[String], exports: Vec<macros::Export>) -> Vec<Request> {
    exports
        .into_iter()
        .map(|export| (namespace.to_vec(), export))
        .collect()
}
