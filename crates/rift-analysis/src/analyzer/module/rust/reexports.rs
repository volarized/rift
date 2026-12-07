//! Ordinary reexports retain the scope where their use declaration was authored.

use std::collections::{BTreeMap, BTreeSet};

use rift_core::ProjectPath;
use rift_protocol::identity::SymbolFqdn;
use rift_syntax::{ByteRange, RustKeyword, RustSymbolKind, StaticBindingKind, StaticRustUse};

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

/// Public glob imports, and the names private imports bind in the modules those globs
/// write: an explicit import shadows a glob member of the same name.
#[derive(Default)]
pub(super) struct Globs {
    members: Vec<Glob>,
    shadows: BTreeSet<(Vec<String>, String)>,
}

impl Globs {
    pub(super) const fn is_empty(&self) -> bool {
        self.members.is_empty()
    }
}

/// Ordinary imports use the same authored module scopes as declarations.
pub(super) fn collect(
    file: &SelectedFile<'_>,
    namespace: &[String],
    anchors: &BTreeMap<String, SymbolFqdn>,
    requested: &mut Vec<Request>,
    globs: &mut Globs,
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
    let file_scope = super::file_scope(file.source);
    let module_of = |scope: ByteRange| {
        if file_scope == Some(scope) {
            Some(namespace)
        } else {
            modules.get(&scope).map(Vec::as_slice)
        }
    };
    // Items with unknown macro effects in a module scope; blocks never hold a module's use.
    let barriers = facts
        .rust_macro_barriers()
        .iter()
        .filter(|barrier| module_of(barrier.scope).is_some())
        .map(|barrier| barrier.item)
        .collect::<Vec<_>>();
    let items = scopes
        .iter()
        .enumerate()
        .filter_map(|(index, (scope, children))| {
            // Captured file scopes start at byte zero; use facts start at the first token.
            let scope = if index == 0 { file_scope? } else { *scope };
            Some((scope, children.as_deref()?))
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
    let name = |imported: &StaticRustUse| {
        bindings
            .get(&imported.range)
            .and_then(|range| macros::text_range(file.source, *range))
            .and_then(source_identifier)
    };
    let mut glob_modules = BTreeSet::new();
    for imported in facts.rust_uses() {
        let Some(visibility) = imported.visibility else {
            continue;
        };
        let Some(module) = module_of(imported.scope) else {
            continue;
        };
        let Some(range) = written_item(&barriers, items.get(&imported.scope), imported) else {
            continue;
        };
        let Some(target) = import_segments(file, &imported.path) else {
            continue;
        };
        let restriction = macros::text_range(file.source, visibility)
            .filter(|text| !RustKeyword::Pub.matches(text))
            .map(|_| visibility);
        if imported.glob {
            glob_modules.insert(imported.scope);
            globs.members.push(Glob {
                namespace: module.to_vec(),
                file: file.path.clone(),
                range: *range,
                target,
                visibility: restriction,
            });
        } else if let Some(name) = name(imported) {
            if RustKeyword::Placeholder.matches(&name) {
                continue;
            }
            requested.push((
                module.to_vec(),
                (file.path.clone(), *range, name, target, restriction),
            ));
        }
    }
    // A module's private imports live in the file that writes its globs.
    for imported in facts.rust_uses() {
        if imported.visibility.is_some() || imported.glob || !glob_modules.contains(&imported.scope)
        {
            continue;
        }
        if let (Some(module), Some(name)) = (module_of(imported.scope), name(imported)) {
            globs.shadows.insert((module.to_vec(), name));
        }
    }
}

/// The module item that writes `imported`, unless macro expansion may change it.
fn written_item<'a>(
    barriers: &[ByteRange],
    children: Option<&&'a [ByteRange]>,
    imported: &StaticRustUse,
) -> Option<&'a ByteRange> {
    let (start, end) = (imported.visibility?.start, imported.range.end);
    if barriers
        .iter()
        .any(|barrier| barrier.start <= imported.range.start && end <= barrier.end)
    {
        return None;
    }
    // Items are source-ordered siblings: the first ending at or after the leaf holds it.
    let children = *children?;
    children
        .get(children.partition_point(|range| range.end < end))
        .filter(|range| range.start <= start)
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
    globs: &Globs,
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
    let mut explicit = requested
        .iter()
        .map(|(module, (_, _, name, _, _))| (module.clone(), name.clone()))
        .collect::<BTreeSet<_>>();
    explicit.extend(globs.shadows.iter().cloned());
    for (module, (_, _, name, _, _)) in requested.iter() {
        let mut path = module.clone();
        path.push(name.clone());
        candidates.insert(path);
    }
    let mut seen = BTreeSet::new();
    for _ in 0..=globs.members.len() {
        let mut added = Vec::new();
        for (index, glob) in globs.members.iter().enumerate() {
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
