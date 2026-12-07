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
                        plain_let: false,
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
        let local_values = reads.peek().and_then(|_| file.rust_value_scopes(work));
        let Some(local_values) = local_values else {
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
            let Some(text) = file.text(read.range) else {
                result.record_unit_kind(file.document.placement.unit(), None, EdgeKind::Reads);
                continue;
            };
            let plain_binding = read
                .plain_let
                .then(|| file.rust_plain_let_binding(text, position, work));
            if matches!(plain_binding, Some(None)) {
                continue;
            }
            let Some(parts) = path_segments(text, work) else {
                result.record_unit_kind(file.document.placement.unit(), None, EdgeKind::Reads);
                continue;
            };
            let (mut pattern_lookup, mut plain_let) = (read.pattern, false);
            let bare = match parts.as_slice() {
                [name] => {
                    let binding;
                    (binding, pattern_lookup, plain_let) = match plain_binding {
                        Some(Some(binding)) => (binding, true, true),
                        _ => file.rust_pattern_value_binding(name, position, read.pattern, work),
                    };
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
                    // A bare pattern or plain let name that names no visible constant binds,
                    // so it and the uses of that binding are not reads.
                    if target.is_none() && pattern_lookup && (missing || plain_let) {
                        continue;
                    }
                    target
                }
            };
            let occurrence = target.and_then(|target| {
                let range = value_terminal_range(position, text, parts.last()?)?;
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
                && ((!pattern_lookup && value_constructor(value))
                    || (pattern_lookup && value.symbol.body_range.is_none())) =>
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
            return (!read.plain_let || RustSymbolKind::Constant.matches(target.symbol.kind))
                .then_some(target);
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
                RustSymbolKind::Struct.matches(target.symbol.kind)
                    && value_constructor(*target)
                    && (!read.plain_let || target.symbol.body_range.is_none())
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

fn value_terminal_range(position: u64, text: &str, terminal: &str) -> Option<ByteRange> {
    let terminal = text.as_bytes().subslice_range(terminal.as_bytes())?;
    Some(ByteRange {
        start: position.checked_add(u64::try_from(terminal.start).ok()?)?,
        end: position.checked_add(u64::try_from(terminal.end).ok()?)?,
    })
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

    /// One scope lookup rejects ordinary bindings before allocating a value path.
    fn rust_plain_let_binding(
        &self,
        name: &str,
        position: u64,
        work: &mut Work,
    ) -> Option<Binding<'source>> {
        let binding = self.binding_where(
            name,
            position,
            |candidate| {
                shadows_value(candidate.kind)
                    && (!self
                        .rust_pattern_read(candidate.name)
                        .is_some_and(|read| read.plain_let)
                        || self.target_at(candidate.name).is_some())
            },
            work,
        );
        let Binding::Found(candidate) = &binding else {
            return None;
        };
        (matches!(candidate.kind, StaticBindingKind::RustUse { .. })
            || self.target_at(candidate.name).is_some_and(|target| {
                RustSymbolKind::Constant.matches(target.symbol.kind)
                    || (RustSymbolKind::Struct.matches(target.symbol.kind)
                        && target.symbol.body_range.is_none())
            }))
        .then_some(binding)
    }

    /// Whether `name` is a bare pattern identifier, which may name a constant instead of
    /// introducing a binding. Value reads are recorded in source order.
    fn rust_pattern_read(&self, name: ByteRange) -> Option<StaticRustValueRead> {
        let reads = self.facts.rust_value_reads();
        let index = reads
            .binary_search_by_key(&name.start, |read| read.range.start)
            .ok()?;
        let read = reads[index];
        (read.pattern && read.range == name).then_some(read)
    }

    /// The binding a bare value name reads, whether it was looked up as a pattern, and
    /// whether a plain let name led to it.
    fn rust_pattern_value_binding(
        &self,
        name: &str,
        position: u64,
        mut pattern: bool,
        work: &mut Work,
    ) -> (Binding<'source>, bool, bool) {
        let binding = self.binding(name, position, shadows_value, work);
        if let Binding::Found(candidate) = &binding {
            if self
                .target_at(candidate.name)
                .is_some_and(|target| target.symbol.is_rust_local_binding())
            {
                return (binding, false, false);
            }
            let read = self.rust_pattern_read(candidate.name);
            if read.is_some_and(|read| read.plain_let) {
                return match self.rust_plain_let_binding(name, candidate.name.start, work) {
                    Some(value) => (value, true, true),
                    None => (binding, false, false),
                };
            }
            pattern |= read.is_some();
        }
        if !pattern {
            return (binding, false, false);
        }
        // A syntactic identifier pattern can name an enclosing constant instead of
        // introducing a binding. Resolve past those candidate declarations first.
        let binding = self.binding_where(
            name,
            position,
            |binding| {
                shadows_value(binding.kind)
                    && self
                        .rust_pattern_read(binding.name)
                        .is_none_or(|read| read.plain_let)
            },
            work,
        );
        (binding, true, false)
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
