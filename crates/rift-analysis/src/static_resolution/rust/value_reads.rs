//! Authored value-path terminals in expressions and patterns.

use std::collections::BTreeMap;
use std::ops::ControlFlow;

use rift_core::ReferenceRole;
use rift_protocol::read::{EdgeKind, SymbolKind};
use rift_syntax::{ByteRange, RustKeyword, RustSymbolKind, StaticBindingKind, StaticRustValueRead};

use super::{
    Namespace, Namespaces, TableName, is_value_binding, path_segments, record_declaration,
    replaced_item_use,
};
use crate::static_resolution::{Binding, File, Index, StaticResolution, Target, Work};

/// Most glob imports of a file that a name read as a value is looked up in. Every such name
/// of the file is looked up in each of them.
const GLOBS_READ_MAX: usize = 64;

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
    pub(super) fn rust_argument_values(
        &self,
        file: &File<'source>,
        work: &mut Work,
        result: &mut StaticResolution,
    ) {
        let reads = file.facts.rust_argument_value_reads().iter();
        let candidates = reads.map(|&range| StaticRustValueRead {
            range,
            pattern: false,
            plain_let: false,
        });
        self.rust_value_candidates(file, candidates, work, result);
    }

    fn rust_value_candidates(
        &self,
        file: &File<'source>,
        reads: impl Iterator<Item = StaticRustValueRead>,
        work: &mut Work,
        result: &mut StaticResolution,
    ) {
        let mut reads = reads.peekable();
        let local_values = reads.peek().map(|_| file.rust_value_scopes(work));
        let Some(local_values) = local_values else {
            return;
        };
        for read in reads {
            work.charge();
            let position = read.range.start;
            if file.conditional(read.range)
                || file.blocked(position)
                || replaced_item_use(file, read.range)
            {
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
                        _ => file.rust_pattern_value_binding(
                            self.rust(),
                            name,
                            position,
                            read.pattern,
                            work,
                        ),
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
                                scope.contains(position)
                                    && narrowed.is_none_or(|inner| {
                                        *scope == inner || !scope.encloses(inner)
                                    })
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
            self.record_rust_value(file, read, (&parts, text), (bare, plain_let), work, result);
        }
    }

    fn record_rust_value(
        &self,
        file: &File<'source>,
        read: StaticRustValueRead,
        (parts, text): (&[&str], &str),
        (bare, plain_let): (Option<Binding<'source>>, bool),
        work: &mut Work,
        result: &mut StaticResolution,
    ) {
        let position = read.range.start;
        let prelude_variant = read.pattern
            && matches!(bare, Some(Binding::Missing))
            && text == "None"
            && !file.rust_imports().glob_applies(position);
        let pattern_use = match &bare {
            Some(Binding::Found(binding)) if read.pattern => match binding.kind {
                StaticBindingKind::RustUse { path } => Some(path),
                _ => None,
            },
            _ => None,
        };
        let ControlFlow::Continue(target) =
            self.rust_value_target(file, read, parts, bare, plain_let, work)
        else {
            return;
        };
        let Some(range) = parts
            .last()
            .and_then(|name| value_terminal_range(position, text, name))
        else {
            result.record_unit_kind(file.document.placement.unit(), None, EdgeKind::Reads);
            return;
        };
        let pattern_owner = || {
            let parent = file.enclosing_callable(range)?;
            file.document
                .placement
                .logical_identity(&parent.symbol.qualified_name)
                .cloned()
        };
        let occurrence = target.and_then(|target| {
            let mut occurrence =
                self.occurrence(file, range, read.range, ReferenceRole::Read, target)?;
            if read.pattern {
                occurrence.edge_from = pattern_owner();
            }
            Some(occurrence)
        });
        if target.is_none() {
            // In a pattern the candidate binding itself obscures its import.
            let foreign = if let Some(path) = pattern_use {
                self.rust().spelled_use(file, path, work).and_then(|parts| {
                    self.rust_external_path(file, &parts, ReferenceRole::Read, work)
                })
            } else if prelude_variant {
                self.rust()
                    .undeclared_root(file, position, vec![text.to_owned()], work)
                    .and_then(|path| {
                        self.rust_external_path(file, &path, ReferenceRole::Read, work)
                    })
            } else {
                self.external_rust(file, read.range, position, ReferenceRole::Read, work)
            };
            if let Some(mut external) = foreign.and_then(|target| {
                self.external_occurrence(file, range, read.range, ReferenceRole::Read, target, work)
            }) {
                if read.pattern {
                    external.edge_from = pattern_owner();
                }
                result.external.push(external);
                return;
            }
        }
        result.record_unit_kind(file.document.placement.unit(), occurrence, EdgeKind::Reads);
    }

    fn rust_value_target(
        &self,
        file: &File<'source>,
        read: StaticRustValueRead,
        parts: &[&str],
        bare: Option<Binding<'source>>,
        plain_let: bool,
        work: &mut Work,
    ) -> ControlFlow<(), Option<Target<'source>>> {
        let bare = bare.map(|binding| {
            let outside = self
                .rust()
                .declared_outside(file, &binding, read.range.start, work);
            if outside { Binding::Missing } else { binding }
        });
        match bare.as_ref() {
            Some(Binding::Found(binding)) if binding.kind == StaticBindingKind::Local => {
                // Declarations inside initializers sometimes have the same stored name
                // as module items, but their lexical bounds still stop at the block.
                if !read.pattern
                    && self.rust().module_scope(file, read.range.start, work) != Some(binding.scope)
                {
                    return ControlFlow::Break(());
                }
                let Some(value) = file.target_at(binding.name).filter(|target| {
                    (read.pattern || file.is_module_item(target.symbol))
                        && self.rust().available(*target)
                        && !file.conditional(target.symbol.item_range)
                }) else {
                    return ControlFlow::Break(());
                };
                ControlFlow::Continue(Self::rust_bound_value_target(
                    file,
                    value,
                    binding.name,
                    read.pattern,
                ))
            }
            Some(Binding::Found(binding))
                if !matches!(binding.kind, StaticBindingKind::RustUse { .. }) =>
            {
                ControlFlow::Break(())
            }
            _ => {
                let missing = matches!(bare, Some(Binding::Missing));
                let mut target = self.rust().value_read_target(file, read, parts, bare, work);
                if missing && target.is_none() {
                    target = self.rust().glob_value_read(file, read, parts, work);
                }
                // A bare pattern or plain let name that names no visible constant binds,
                // so it and the uses of that binding are not reads.
                if target.is_none() && read.pattern && (plain_let || (missing && parts != ["None"]))
                {
                    return ControlFlow::Break(());
                }
                ControlFlow::Continue(target)
            }
        }
    }

    fn rust_bound_value_target(
        file: &File<'source>,
        value: Target<'source>,
        name: ByteRange,
        pattern_lookup: bool,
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
                Namespaces::local_callable(file, name)
            }
            _ => None,
        }
    }
}

impl<'source> Namespaces<'source> {
    pub(super) fn pattern_is_value(
        &self,
        file: &File<'source>,
        name: ByteRange,
        work: &mut Work,
    ) -> bool {
        let Some(read) = file.rust_pattern_read(name) else {
            return false;
        };
        if self.imported_pattern(file, name, work) {
            return true;
        }
        let Some(text) = file.text(name) else {
            return true;
        };
        let (outer, _, _) = file.rust_pattern_value_binding(self, text, name.start, true, work);
        match outer {
            Binding::Blocked => true,
            Binding::Found(binding) if binding.kind == StaticBindingKind::Local => {
                file.target_at(binding.name).is_some_and(|target| {
                    RustSymbolKind::Constant.matches(target.symbol.kind)
                        || ((RustSymbolKind::Variant.matches(target.symbol.kind)
                            || RustSymbolKind::Struct.matches(target.symbol.kind))
                            && target.symbol.body_range.is_none())
                })
            }
            Binding::Missing => {
                if self.glob_value_read(file, read, &[text], work).is_some() {
                    return true;
                }
                let mut gives =
                    |source: &File<'source>, import: &rift_syntax::StaticRustUse, _: &mut Work| {
                        import.glob
                            || source
                                .rust_imports()
                                .binding(import.range)
                                .and_then(|binding| source.text(binding.name))
                                .is_none_or(|bound| bound == text)
                    };
                let module = self.module(file, name.start, work);
                file.facts.rust_uses().iter().any(|import| {
                    import.glob
                        && import.scope.contains(name.start)
                        && file.visible_from(import.range, name.start)
                        && self
                            .module(file, import.range.start, work)
                            .zip(module)
                            .is_some_and(|(path, module)| {
                                super::test_build::same_module(path, module)
                            })
                        && self.glob_can_give(file, name.start, import, text, &mut gives, work)
                })
            }
            Binding::Found(_) => false,
        }
    }

    /// A retained identifier pattern is a local unless its visible import names a
    /// constant or unit constructor. Unknown imports stay opaque in refutable patterns.
    pub(super) fn imported_pattern(
        &self,
        file: &File<'source>,
        range: ByteRange,
        work: &mut Work,
    ) -> bool {
        let Some(read) = file.rust_pattern_read(range) else {
            return false;
        };
        let Some(name) = file.text(range) else {
            return false;
        };
        let binding = file.binding_where(
            name,
            range.start,
            |binding| shadows_value(binding.kind) && file.rust_pattern_read(binding.name).is_none(),
            work,
        );
        let Binding::Found(binding) = binding else {
            return false;
        };
        let StaticBindingKind::RustUse { path } = binding.kind else {
            return false;
        };
        let target = file.use_parts(path, work).and_then(|parts| {
            let parts = parts.iter().map(String::as_str).collect::<Vec<_>>();
            let path = self.absolute_path(file, path.start, &parts, work)?;
            [
                Namespace::ConstantOrStatic,
                Namespace::Value,
                Namespace::Type,
            ]
            .into_iter()
            .find_map(|namespace| self.lookup(file, range.start, &path, namespace, work))
        });
        target.map_or(!read.plain_let, |target| {
            RustSymbolKind::Constant.matches(target.symbol.kind)
                || ((RustSymbolKind::Struct.matches(target.symbol.kind)
                    || RustSymbolKind::Variant.matches(target.symbol.kind))
                    && target.symbol.body_range.is_none())
        })
    }

    /// Whether `binding` is an item of a module around the one `position` is in, which an
    /// inner module does not see without an import.
    fn declared_outside(
        &self,
        file: &File<'source>,
        binding: &Binding<'source>,
        position: u64,
        work: &mut Work,
    ) -> bool {
        let Binding::Found(binding) = binding else {
            return false;
        };
        binding.kind == StaticBindingKind::Local
            && self
                .module_scope(file, position, work)
                .is_some_and(|scope| binding.scope != scope && binding.scope.encloses(scope))
    }

    /// The value a glob import gives the bare name of `read`, which no item of its module
    /// declares.
    fn glob_value_read(
        &self,
        file: &File<'source>,
        read: StaticRustValueRead,
        parts: &[&str],
        work: &mut Work,
    ) -> Option<Target<'source>> {
        let [name] = parts else {
            return None;
        };
        let position = read.range.start;
        let scope = self.module(file, position, work)?;
        let relevant = self
            .imports
            .globs(file.document.path.as_str())?
            .iter()
            .filter(|&&at| {
                let import = &file.facts.rust_uses()[at];
                import.scope.contains(position)
                    && !file.conditional(import.range)
                    && file.visible_from(import.range, position)
                    && self
                        .module(file, import.range.start, &mut Work::new())
                        .is_some_and(|path| super::test_build::same_module(path, scope))
            })
            .count();
        if relevant > GLOBS_READ_MAX {
            work.rust_owners.end_walk(file, "glob imports");
            return None;
        }
        let position = read.range.start;
        let module = self.module(file, position, work)?;
        let mut item = module.to_vec();
        item.push((*name).to_owned());
        if [Namespace::ConstantOrStatic, Namespace::Value]
            .into_iter()
            .any(|namespace| self.claimed(namespace, &item))
        {
            return None;
        }
        let namespaces = [
            Namespace::ConstantOrStatic,
            Namespace::Value,
            Namespace::Type,
        ];
        let target = namespaces
            .into_iter()
            .find_map(|namespace| self.glob_target(file, position, name, namespace, None, work))?
            .target()?;
        let unit = target.symbol.body_range.is_none();
        let accepted = match target.symbol.kind {
            kind if RustSymbolKind::Constant.matches(kind) => true,
            kind if RustSymbolKind::Static.matches(kind) => !read.plain_let,
            kind if RustSymbolKind::Function.matches(kind) => !read.pattern,
            kind if RustSymbolKind::Variant.matches(kind) => {
                (read.pattern || value_constructor(target)) && (unit || !read.plain_let)
            }
            // The fields of a tuple struct have their own visibility: see
            // [`Self::value_read_target`].
            kind if RustSymbolKind::Struct.matches(kind) => {
                unit || (!read.plain_let
                    && value_constructor(target)
                    && module.starts_with(self.module_of(target, work)?))
            }
            _ => false,
        };
        accepted.then_some(target)
    }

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
                    if file.conditional(path) {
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
            let mut member = self.key_path(owner)?;
            member.push(name.clone());
            let variant = self.item(TableName::Values, &member).target()?;
            return (RustSymbolKind::Variant.matches(variant.symbol.kind)
                && self.available(variant)
                && (read.pattern || value_constructor(variant))
                && (!read.plain_let || variant.symbol.body_range.is_none()))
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
    record_declaration(target);
    target.symbol.body_range.is_none_or(|body| {
        usize::try_from(body.start)
            .ok()
            .and_then(|start| target.file.source.as_bytes().get(start))
            == Some(&b'(')
    })
}

impl<'source> File<'source> {
    fn rust_value_scopes(&self, work: &mut Work) -> BTreeMap<&'source str, Vec<ByteRange>> {
        let mut local_values: BTreeMap<&str, Vec<ByteRange>> = BTreeMap::new();
        for &(name, scope) in self.facts.rust_local_values() {
            work.charge();
            if !self.inactive(name)
                && let Some(name) = self.text(name)
            {
                local_values.entry(name).or_default().push(scope);
            }
        }
        local_values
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
                        || self
                            .target_at(candidate.name)
                            .is_some_and(|target| !target.symbol.is_rust_local_binding()))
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
        namespaces: &Namespaces<'source>,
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
                && !namespaces.imported_pattern(self, candidate.name, work)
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
            |binding| shadows_value(binding.kind) && self.rust_pattern_read(binding.name).is_none(),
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
