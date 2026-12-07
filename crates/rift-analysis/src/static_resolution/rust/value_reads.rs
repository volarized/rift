//! Authored value-path terminals in expressions and patterns.

use std::collections::BTreeMap;

use rift_core::ReferenceRole;
use rift_protocol::read::{EdgeKind, SymbolKind};
use rift_syntax::{ByteRange, RustKeyword, RustSymbolKind, StaticBindingKind, StaticRustValueRead};

use super::{Namespace, Namespaces, is_value_binding, path_segments};
use crate::static_resolution::{Binding, File, Index, StaticResolution, Target, Work};

impl<'source> Index<'source> {
    pub(in crate::static_resolution) fn rust_value_reads(
        &self,
        file: &File<'source>,
        work: &mut Work,
        result: &mut StaticResolution,
    ) {
        self.rust_value_candidates(
            file,
            file.facts.rust_value_reads().iter().copied(),
            work,
            result,
        );
    }

    /// Resolves authored argument value paths after the established edge passes.
    pub(in crate::static_resolution) fn resolve_rust_argument_values(
        &self,
        work: &mut Work,
        result: &mut StaticResolution,
    ) {
        let start = result.occurrences.len();
        for file in self
            .files
            .values()
            .filter(|file| !file.facts.rust_argument_value_reads().is_empty())
        {
            if !work.charge() {
                break;
            }
            let candidates =
                file.facts
                    .rust_argument_value_reads()
                    .iter()
                    .map(|&range| StaticRustValueRead {
                        range,
                        pattern: false,
                    });
            self.rust_value_candidates(file, candidates, work, result);
            if work.exhausted {
                break;
            }
        }
        result.rust_argument_value_start = (result.occurrences.len() != start).then_some(start);
    }

    fn rust_value_candidates(
        &self,
        file: &File<'source>,
        reads: impl Iterator<Item = StaticRustValueRead>,
        work: &mut Work,
        result: &mut StaticResolution,
    ) {
        let mut reads = reads.peekable();
        if reads.peek().is_none() {
            return;
        }
        let Some(local_values) = file.rust_value_scopes(work) else {
            return;
        };
        for read in reads {
            if !work.charge() {
                return;
            }
            let position = read.range.start;
            if file.conditional(read.range, work) || file.blocked(position, work) {
                continue;
            }
            let Some((text, parts)) = file
                .text(read.range)
                .and_then(|text| Some((text, path_segments(text, work)?)))
            else {
                result.record_unit_kind(file.document.placement.unit(), None, EdgeKind::Reads);
                continue;
            };
            let mut pattern_lookup = read.pattern;
            let bare = match parts.as_slice() {
                [name] => {
                    let (binding, pattern) =
                        file.rust_pattern_value_binding(name, position, read.pattern, work);
                    pattern_lookup = pattern;
                    let narrowed = match &binding {
                        Binding::Found(binding) => Some(binding.scope),
                        _ => None,
                    };
                    // A hoisted block item shadows a module value or import. An established
                    // binding in a strictly inner block still supplies its own value.
                    if !pattern_lookup
                        && local_values.get(*name).is_some_and(|scopes| {
                            scopes.iter().any(|scope| {
                                !work.charge()
                                    || (scope.contains(position)
                                        && narrowed.is_none_or(|inner| {
                                            *scope == inner || !scope.encloses(inner)
                                        }))
                            })
                        })
                    {
                        continue;
                    }
                    Some(binding)
                }
                _ => None,
            };
            let read = StaticRustValueRead {
                pattern: pattern_lookup,
                ..read
            };
            let target = match bare.as_ref() {
                Some(Binding::Found(binding)) if binding.kind == StaticBindingKind::Local => {
                    // Declarations inside initializers sometimes have the same stored name
                    // as module items, but their lexical bounds still stop at the block.
                    if !pattern_lookup
                        && self.rust().module_scope(file, position, work) != Some(binding.scope)
                    {
                        continue;
                    }
                    let Some(value) = file.target_at(binding.name).filter(|target| {
                        (pattern_lookup || file.is_module_item(target.symbol))
                            && self.rust().available(*target)
                            && !file.conditional(target.symbol.item_range, work)
                    }) else {
                        continue;
                    };
                    Self::rust_bound_value_target(file, value, binding.name, pattern_lookup, work)
                }
                Some(Binding::Found(binding))
                    if !matches!(binding.kind, StaticBindingKind::RustUse { .. }) =>
                {
                    continue;
                }
                _ => {
                    let missing = matches!(bare, Some(Binding::Missing));
                    let target = self
                        .rust()
                        .value_read_target(file, read, &parts, bare, work);
                    // A bare pattern name that names no visible constant introduces a
                    // binding, so it and the uses of that binding are not reads.
                    if target.is_none() && pattern_lookup && missing {
                        continue;
                    }
                    target
                }
            };
            let occurrence = target.and_then(|target| {
                let terminal = text.as_bytes().subslice_range(parts.last()?.as_bytes())?;
                let range = ByteRange {
                    start: position.checked_add(u64::try_from(terminal.start).ok()?)?,
                    end: position.checked_add(u64::try_from(terminal.end).ok()?)?,
                };
                self.occurrence(file, range, range, ReferenceRole::Read, target)
            });
            result.record_unit_kind(file.document.placement.unit(), occurrence, EdgeKind::Reads);
        }
    }

    fn rust_bound_value_target(
        file: &File<'source>,
        value: Target<'source>,
        name: ByteRange,
        pattern_lookup: bool,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        match value.symbol.kind {
            text if RustSymbolKind::Constant.matches(text) => Some(value),
            text if RustSymbolKind::Static.matches(text) => Some(value),
            text if RustSymbolKind::Struct.matches(text)
                && !pattern_lookup
                && value_constructor(value) =>
            {
                Some(value)
            }
            text if RustSymbolKind::Function.matches(text) && !pattern_lookup => {
                Namespaces::local_callable(file, name, work)
            }
            _ => None,
        }
    }
}

impl<'source> Namespaces<'source> {
    fn value_read_target(
        &self,
        file: &File<'source>,
        read: StaticRustValueRead,
        parts: &[&str],
        bare: Option<Binding<'source>>,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        let position = read.range.start;
        let head = *parts.first()?;
        let path = if let Some(binding) = bare {
            match binding {
                Binding::Found(binding) => {
                    let StaticBindingKind::RustUse { path } = binding.kind else {
                        return None;
                    };
                    if file.conditional(path, work) {
                        return None;
                    }
                    let imported = file.use_parts(path, work)?;
                    let imported = imported.iter().map(String::as_str).collect::<Vec<_>>();
                    self.absolute_path(file, path.start, &imported, work)?
                }
                Binding::Missing => {
                    let mut path = self.module(file, position, work)?.to_vec();
                    path.push(head.to_owned());
                    path
                }
                Binding::Blocked => return None,
            }
        } else {
            if RustKeyword::SelfType.matches(head)
                || (!(RustKeyword::Crate.matches(head)
                    || RustKeyword::SelfValue.matches(head)
                    || RustKeyword::Super.matches(head))
                    && Self::local_named(file, position, head, work, |target| {
                        target.symbol.kinds.contains(&SymbolKind::Type)
                            || target.symbol.kinds.contains(&SymbolKind::Module)
                    })
                    .is_some())
            {
                return None;
            }
            self.resolved_path(file, position, parts, work)?
        };
        if let Some(target) = self.lookup(file, position, &path, Namespace::ConstantOrStatic, work)
        {
            return Some(target);
        }
        if !read.pattern
            && let Some(target) = self
                .lookup(file, position, &path, Namespace::Value, work)
                .filter(|target| RustSymbolKind::Function.matches(target.symbol.kind))
        {
            return Some(target);
        }
        let (name, prefix) = path.split_last()?;
        if let Some(owner) = self
            .lookup(file, position, prefix, Namespace::Type, work)
            .filter(|owner| RustSymbolKind::Enum.matches(owner.symbol.kind))
        {
            let mut member = owner.admitted_path()?;
            member.push(name.clone());
            let variant = self.values.get(&member).copied().flatten()?;
            return (RustSymbolKind::Variant.matches(variant.symbol.kind)
                && self.available(variant)
                && (read.pattern || value_constructor(variant)))
            .then_some(variant);
        }
        let target = self
            .lookup(file, position, &path, Namespace::Type, work)
            .filter(|target| {
                RustSymbolKind::Struct.matches(target.symbol.kind) && value_constructor(*target)
            })?;
        // Tuple fields have their own visibility. Only the containing module and its
        // descendants can name the constructor without proving those fields' visibility.
        if target.symbol.body_range.is_some()
            && !self.module(file, position, work)?.starts_with(prefix)
        {
            return None;
        }
        Some(target)
    }
}

fn shadows_value(kind: StaticBindingKind) -> bool {
    is_value_binding(kind) || kind == StaticBindingKind::RustTypeParameter
}

fn value_constructor(target: Target<'_>) -> bool {
    target.symbol.body_range.is_none_or(|body| {
        usize::try_from(body.start)
            .ok()
            .and_then(|start| target.file.source.as_bytes().get(start))
            == Some(&b'(')
    })
}

impl<'source> File<'source> {
    fn rust_value_scopes(&self, work: &mut Work) -> Option<BTreeMap<&'source str, Vec<ByteRange>>> {
        let mut local_values: BTreeMap<&str, Vec<ByteRange>> = BTreeMap::new();
        for &(name, scope) in self.facts.rust_local_values() {
            if !work.charge() {
                return None;
            }
            if !self.inactive(name, work)
                && let Some(name) = self.text(name)
            {
                local_values.entry(name).or_default().push(scope);
            }
        }
        Some(local_values)
    }

    /// Whether `name` is a bare pattern identifier, which may name a constant instead of
    /// introducing a binding. Value reads are recorded in source order.
    fn rust_pattern_name(&self, name: ByteRange) -> bool {
        let reads = self.facts.rust_value_reads();
        reads
            .binary_search_by_key(&name.start, |read| read.range.start)
            .is_ok_and(|index| reads[index].pattern && reads[index].range == name)
    }

    fn rust_pattern_value_binding(
        &self,
        name: &str,
        position: u64,
        mut pattern: bool,
        work: &mut Work,
    ) -> (Binding<'source>, bool) {
        let binding = self.binding(name, position, shadows_value, work);
        if let Binding::Found(candidate) = &binding {
            if self
                .target_at(candidate.name)
                .is_some_and(|target| target.symbol.is_rust_local_binding())
            {
                return (binding, false);
            }
            pattern |= self.rust_pattern_name(candidate.name);
        }
        if !pattern {
            return (binding, false);
        }
        // A syntactic identifier pattern can name an enclosing constant instead of
        // introducing a binding. Resolve past those candidate declarations first.
        let binding = self.binding_where(
            name,
            position,
            |binding| shadows_value(binding.kind) && !self.rust_pattern_name(binding.name),
            work,
        );
        (binding, true)
    }

    pub(in crate::static_resolution) fn rust_macro_statics(
        &self,
    ) -> impl Iterator<Item = &'source rift_syntax::SyntaxSymbol> {
        self.document.facts.symbols().iter().filter(|symbol| {
            RustSymbolKind::Static.matches(symbol.kind)
                && symbol.name_range == Some(symbol.item_range)
        })
    }
}
