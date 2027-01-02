//! Types selected by patterns, using paths retained during the file's syntax step.

use std::collections::{BTreeMap, BTreeSet};

use rift_syntax::{
    ByteRange, RustStdName, RustSymbolKind, StaticBinding, StaticBindingKind, StaticRustFieldSite,
    StaticRustPatternSource as Source, StaticRustPatternStep as Step,
};

use super::receivers::{Reference, UndeclaredType, subrange};
use super::references::{ReceiverOwner, split_top_level};
use super::value_types::is_standard_path;
use super::value_types::{BehindAliases, Written};
use super::{Around, Namespaces, inner_value, is_value_binding, path_segments};
use crate::static_resolution::{Binding, File, Target, Work};

/// A selected value or type with all references in front of it, outermost first.
pub(super) struct PatternType<'index, 'source> {
    pub(super) written: Written<'index, 'source>,
    pub(super) references: Vec<Reference>,
    pub(super) expression: bool,
}

impl<'index, 'source> PatternType<'index, 'source> {
    pub(super) fn new(file: &'index File<'source>, source: Source) -> Self {
        let (range, expression) = match source {
            Source::Value(range) => (range, true),
            Source::Type(range) => (range, false),
        };
        Self {
            written: (file, range),
            references: Vec::new(),
            expression,
        }
    }
}

impl<'source> Namespaces<'source> {
    pub(super) fn pattern_owner(
        &self,
        file: &File<'source>,
        binding: &StaticBinding,
        work: &mut Work,
    ) -> Option<ReceiverOwner<'source>> {
        let selected = self.pattern_type(file, binding, work)?;
        let behind = self.type_behind(selected.written, work)?;
        let (owner, declared) =
            self.edge_type_target_in_crate(behind.written.0, behind.written.1, work)?;
        Some(ReceiverOwner::Target(owner, declared))
    }

    /// Every alternative must give the same owner, written type and reference mode.
    pub(super) fn pattern_type<'index>(
        &'index self,
        file: &'index File<'source>,
        binding: &StaticBinding,
        work: &mut Work,
    ) -> Option<PatternType<'index, 'source>> {
        use super::receiver_owners::{Answer, Probe};

        if !file
            .facts
            .rust_pattern_bindings(binding.name)
            .iter()
            .any(|row| row.is_pattern)
        {
            return None;
        }
        if file.skip_site(binding.name)
            || file.blocked(binding.name.start)
            || self.pattern_is_value(file, binding.name, work)
        {
            return None;
        }
        let Answer::Pattern(path, range, references, expression) =
            self.probe(file, Probe::Pattern(*binding), work)?
        else {
            return None;
        };
        let file = match path {
            None => file,
            Some(path) => self.sources().files.get(path.as_str())?,
        };
        Some(PatternType {
            written: (file, range),
            references,
            expression,
        })
    }

    pub(super) fn agreed_pattern_type<'index>(
        &'index self,
        file: &'index File<'source>,
        binding: &StaticBinding,
        work: &mut Work,
    ) -> Option<PatternType<'index, 'source>> {
        let rows = file.facts.rust_pattern_bindings(binding.name);
        let mut choices: BTreeMap<ByteRange, (u32, BTreeSet<ByteRange>)> = BTreeMap::new();
        for step in rows.iter().flat_map(|row| &row.steps) {
            if let Step::Alternative {
                pattern,
                branch,
                count,
            } = *step
            {
                choices
                    .entry(pattern)
                    .or_insert_with(|| (count, BTreeSet::new()))
                    .1
                    .insert(branch);
            }
        }
        if choices
            .values()
            .any(|(count, branches)| usize::try_from(*count).ok() != Some(branches.len()))
        {
            return None;
        }
        let mut agreed: Option<PatternType<'_, '_>> = None;
        for row in rows {
            let selected = self.select_pattern(file, row.source, &row.steps, work)?;
            if let Some(first) = &agreed
                && (first.references != selected.references
                    || !self.same_pattern_type(first, &selected, work))
            {
                return None;
            }
            agreed = Some(selected);
        }
        agreed
    }

    fn same_pattern_type(
        &self,
        first: &PatternType<'_, 'source>,
        second: &PatternType<'_, 'source>,
        work: &mut Work,
    ) -> bool {
        self.same_written_type(first.written, second.written, work)
    }

    fn select_pattern<'index>(
        &'index self,
        file: &'index File<'source>,
        source: Source,
        steps: &[Step],
        work: &mut Work,
    ) -> Option<PatternType<'index, 'source>> {
        let mut selected = PatternType::new(file, source);
        let mut behind = BehindAliases::new(selected.written);
        let mut mode = None;
        let mut constructor = None;
        for step in steps {
            if *step == Step::Iterate {
                let (container, iterated) = self.iterated_value(file, selected.written.1, work)?;
                let written = self.written_container(file, container, work)?;
                let mut references = if let Some(method) = iterated {
                    match method {
                        rift_syntax::RustIteratorMethod::Iter => vec![Reference::Shared],
                        rift_syntax::RustIteratorMethod::IterMut => vec![Reference::Unique],
                        rift_syntax::RustIteratorMethod::IntoIter => self
                            .value_references(file, container, work)
                            .known()?
                            .to_vec(),
                        _ => return None,
                    }
                } else {
                    self.value_references(file, selected.written.1, work)
                        .known()
                        .unwrap_or_default()
                        .to_vec()
                };
                let (element, inner, _) =
                    self.element_type_at(written, &super::iterated::CONTAINERS, work)?;
                references.extend(inner);
                selected = PatternType {
                    written: element,
                    references,
                    expression: false,
                };
                continue;
            }
            self.normalize_pattern(&mut selected, &mut behind, work)?;
            match *step {
                Step::Ref | Step::RefMut => {
                    mode = None;
                    selected.references.insert(
                        0,
                        if *step == Step::Ref {
                            Reference::Shared
                        } else {
                            Reference::Unique
                        },
                    );
                }
                Step::Mut => mode = None,
                Step::Reference => {
                    if selected.references.is_empty() {
                        return None;
                    }
                    selected.references.remove(0);
                    mode = None;
                }
                Step::Constructor(path) => {
                    take_binding_mode(&mut selected, &mut mode);
                    let owner = self.pattern_constructor(file, path, work);
                    if let Some(owner) = owner {
                        self.matching_pattern_owner(selected.written, owner, work)?;
                        self.enter_constructor(&mut behind, owner, work)?;
                    }
                    constructor = Some((owner, path));
                }
                Step::Field(field) => {
                    let (owner, path) = constructor.take()?;
                    owner?;
                    let site = StaticRustFieldSite {
                        owner: path,
                        field,
                        literal: None,
                    };
                    let field = self.field_site_target(file, site, work)?;
                    let (declared, range) = self.field_type_text(field)?;
                    selected = PatternType::new(declared, Source::Type(range));
                }
                Step::Tuple { position, from_end } => {
                    take_binding_mode(&mut selected, &mut mode);
                    selected = if let Some((owner, path)) = constructor.take() {
                        if let Some(owner) = owner {
                            self.pattern_payload(owner, (position, from_end))?
                        } else {
                            (position == 0).then_some(())?;
                            self.standard_pattern_payload(file, path, selected.written, work)?
                        }
                    } else {
                        tuple_selection(&selected, position, from_end)?
                    };
                }
                Step::Alternative { .. } => {}
                Step::Iterate | Step::Payload { .. } => return None,
            }
        }
        self.normalize_pattern(&mut selected, &mut behind, work)?;
        if let Some(reference) = mode {
            selected.references.insert(0, reference);
        }
        (!selected.expression).then_some(selected)
    }

    fn normalize_pattern<'index>(
        &'index self,
        selected: &mut PatternType<'index, 'source>,
        behind: &mut BehindAliases<'index, 'source>,
        work: &mut Work,
    ) -> Option<()> {
        if selected.expression {
            *selected = self.pattern_value(
                selected.written,
                std::mem::take(&mut selected.references),
                work,
            )?;
        }
        if !selected.expression {
            behind.written = selected.written;
            selected
                .references
                .extend(self.pattern_references(behind, work)?);
            selected.written = behind.written;
        }
        Some(())
    }

    fn pattern_value<'index>(
        &'index self,
        mut written: Written<'index, 'source>,
        mut references: Vec<Reference>,
        work: &mut Work,
    ) -> Option<PatternType<'index, 'source>> {
        let mut seen = std::collections::BTreeSet::new();
        while seen.insert(written.1) {
            work.charge();
            let (file, range) = written;
            let text = file.text(range)?;
            if tuple_parts(text).is_some() {
                return Some(PatternType {
                    written,
                    references,
                    expression: true,
                });
            }
            if let Some((around, inner)) = inner_value(file, range) {
                match around {
                    Around::Reference(reference) => references.push(reference),
                    Around::Parentheses => {}
                    Around::Try => return None,
                }
                written.1 = inner;
                continue;
            }
            if text.contains('.') && self.initializer(file, range).unique().is_none() {
                let field = self.field_read(file, range, work)?;
                return Some(PatternType {
                    written: self.field_type_text(field)?,
                    references,
                    expression: false,
                });
            }
            let call = self.initializer(file, range);
            if !matches!(call, rift_syntax::StaticCallMatch::Missing) {
                return self.pattern_call_type(file, call.unique()?, references, work);
            }
            let Binding::Found(binding) = file.binding(text, range.start, is_value_binding, work)
            else {
                let owner = self.unit_value_owner(file, range, work)?;
                return Some(PatternType {
                    written: (self.source_files.naming(owner)?, owner.symbol.name_range?),
                    references,
                    expression: false,
                });
            };
            if let Some(row) = file.facts.rust_pattern_bindings(binding.name).first()
                && row.steps.is_empty()
                && matches!(
                    binding.kind,
                    StaticBindingKind::RustReceiver { .. } | StaticBindingKind::RustValue { .. }
                )
            {
                match row.source {
                    Source::Type(range) => {
                        return Some(PatternType {
                            written: (file, range),
                            references,
                            expression: false,
                        });
                    }
                    Source::Value(range) => {
                        written.1 = range;
                        continue;
                    }
                }
            }
            match binding.kind {
                StaticBindingKind::RustValue { initializer, .. } => written.1 = initializer,
                StaticBindingKind::RustReceiver { type_path } => {
                    references.extend(super::reference_owners::form_references(
                        super::receiver_form(file.document.source, binding)?,
                    )?);
                    return Some(PatternType {
                        written: (file, type_path),
                        references,
                        expression: false,
                    });
                }
                StaticBindingKind::Shadow => {
                    let mut selected = self.pattern_type(file, binding, work)?;
                    references.append(&mut selected.references);
                    selected.references = references;
                    return Some(selected);
                }
                StaticBindingKind::Local | StaticBindingKind::RustUse { .. } => {
                    let owner = self.unit_value_owner(file, range, work)?;
                    return Some(PatternType {
                        written: (self.source_files.naming(owner)?, owner.symbol.name_range?),
                        references,
                        expression: false,
                    });
                }
                _ => return None,
            }
        }
        None
    }

    fn pattern_call_type<'index>(
        &'index self,
        file: &'index File<'source>,
        call: &rift_syntax::StaticCall,
        mut references: Vec<Reference>,
        work: &mut Work,
    ) -> Option<PatternType<'index, 'source>> {
        let (callee, declared) = self.call_in_crate(file, call, work)?;
        if RustSymbolKind::Variant.matches(callee.symbol.kind) {
            if !self.is_read_in_own_crate(declared, callee) {
                return None;
            }
            let declaring = self.source_files.naming(callee)?;
            let owner = declaring.qualified_target(callee.symbol.container.as_deref()?)?;
            self.source_files.naming(owner)?;
            return Some(PatternType {
                written: (declaring, owner.symbol.name_range?),
                references,
                expression: false,
            });
        }
        if RustSymbolKind::Struct.matches(callee.symbol.kind) {
            return Some(PatternType {
                written: (file, call.callee_range),
                references,
                expression: false,
            });
        }
        let mut selected = self.pattern_return_type(callee, declared)?;
        references.append(&mut selected.references);
        selected.references = references;
        Some(selected)
    }

    fn pattern_return_type<'index>(
        &'index self,
        callee: Target<'source>,
        declared: super::ReadCrate<'source>,
    ) -> Option<PatternType<'index, 'source>> {
        let declaring = self.source_files.naming(callee)?;
        if !self.is_read_in_own_crate(declared, callee) {
            return None;
        }
        let row = declaring
            .facts
            .rust_pattern_bindings(callee.symbol.name_range?)
            .first()?;
        let Source::Type(range) = row.source else {
            return None;
        };
        Some(PatternType::new(declaring, Source::Type(range)))
    }

    fn matching_pattern_owner(
        &self,
        written: Written<'_, 'source>,
        mut owner: Target<'source>,
        work: &mut Work,
    ) -> Option<()> {
        let declared = self.source_files.naming(owner)?;
        if RustSymbolKind::Variant.matches(owner.symbol.kind) {
            owner = declared.qualified_target(owner.symbol.container.as_deref()?)?;
            self.source_files.naming(owner)?;
        }
        let (found, context) = self.edge_type_target_in_crate(written.0, written.1, work)?;
        (super::same_declaration(found, owner) && self.is_read_in_own_crate(context, owner))
            .then_some(())
    }

    fn pattern_constructor(
        &self,
        file: &File<'source>,
        path: ByteRange,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        let parts = path_segments(file.text(path)?, work)?;
        let site = StaticRustFieldSite {
            owner: path,
            field: path,
            literal: None,
        };
        self.pattern_field_owner(file, site, &parts, work)
    }

    fn standard_pattern_payload<'index>(
        &'index self,
        file: &'index File<'source>,
        path: ByteRange,
        written: Written<'index, 'source>,
        work: &mut Work,
    ) -> Option<PatternType<'index, 'source>> {
        let variants = [
            (RustStdName::Some, RustStdName::Option, 0),
            (RustStdName::Ok, RustStdName::Result, 0),
            (RustStdName::Err, RustStdName::Result, 1),
        ];
        let UndeclaredType::Path(found) = self.undeclared_type(file, path, work)? else {
            return None;
        };
        let (variant, container, argument) = variants
            .into_iter()
            .find(|(variant, _, _)| is_standard_path(&found, variant.as_str()))?;
        if !self.keeps_prelude_name(
            (file, path),
            |path| is_standard_path(path, variant.as_str()),
            work,
        ) || !self.is_among(written.0, written.1, &[container], work)
        {
            return None;
        }
        let arguments = self.arguments_behind(written, work)?;
        let (file, range) = *arguments.get(argument)?;
        Some(PatternType::new(file, Source::Type(range)))
    }

    /// The annotation selected by a tuple index. A tuple struct already has
    /// ordered payloads for destructuring. A tuple has no named owner at all.
    pub(super) fn numbered_field_type<'index>(
        &'index self,
        file: &'index File<'source>,
        value: ByteRange,
        work: &mut Work,
    ) -> Option<Written<'index, 'source>> {
        let (receiver, member) = file.text(value)?.rsplit_once('.')?;
        let member = member.trim();
        let position = member.parse::<u32>().ok()?;
        if member.starts_with('+') || (member.len() > 1 && member.starts_with('0')) {
            return None;
        }
        let receiver = subrange(file, value, receiver.trim_end())?;
        if let Some(ReceiverOwner::Target(owner, declared)) =
            self.receiver_owner(file, receiver, work)
            && RustSymbolKind::Struct.matches(owner.symbol.kind)
        {
            if !self.is_read_in_own_crate(declared, owner) {
                return None;
            }
            let field = self.pattern_payload(owner, (position, false))?.written;
            let fields = field
                .0
                .facts
                .rust_pattern_bindings(owner.symbol.name_range?);
            let row = fields.get(usize::try_from(position).ok()?)?;
            let [Step::Payload { visibility, .. }] = row.steps.as_slice() else {
                return None;
            };
            let visibility = visibility.and_then(|range| field.0.text(range));
            let source = self.module(file, value.start, work)?;
            let namespace = self.module_of(owner, work)?;
            if !super::namespace_visible(source, namespace, visibility) {
                return None;
            }
            // Use the same parameter environment as a tuple-struct pattern.
            // Keep the written references of concrete fields for method probing.
            if let Some(written) = self.written_container(file, receiver, work) {
                let mut behind = BehindAliases::new(written);
                self.pattern_references(&mut behind, work)?;
                self.enter_constructor(&mut behind, owner, work)?;
                behind.written = field;
                while behind.take_argument(work)? {}
                return Some(behind.written);
            }
            return Some(field);
        }
        let written = if file.text(receiver)?.contains('.')
            && self.initializer(file, receiver).unique().is_none()
        {
            let field = self.access(file, receiver, work)?;
            self.field_type_text(field)?
        } else {
            self.written_container(file, receiver, work)?
        };
        let behind = self.type_behind(written, work)?;
        let (declaration, range) = behind.written;
        let tuple = PatternType::new(declaration, Source::Type(range));
        Some(tuple_selection(&tuple, position, false)?.written)
    }

    fn pattern_payload<'index>(
        &'index self,
        owner: Target<'source>,
        (position, from_end): (u32, bool),
    ) -> Option<PatternType<'index, 'source>> {
        let declared = self.source_files.naming(owner)?;
        let fields = declared
            .facts
            .rust_pattern_bindings(owner.symbol.name_range?);
        let position = usize::try_from(position).ok()?;
        let at = if from_end {
            fields.len().checked_sub(position + 1)?
        } else {
            position
        };
        let field = fields.get(at)?;
        matches!(field.steps.as_slice(), [Step::Payload { .. }]).then_some(())?;
        let Source::Type(range) = field.source else {
            return None;
        };
        Some(PatternType::new(declared, Source::Type(range)))
    }
}

fn take_binding_mode(selected: &mut PatternType<'_, '_>, mode: &mut Option<Reference>) {
    for reference in selected.references.drain(..) {
        if *mode != Some(Reference::Shared) {
            *mode = Some(reference);
        }
    }
}

fn tuple_parts(text: &str) -> Option<Vec<&str>> {
    let inner = text.trim().strip_prefix('(')?.strip_suffix(')')?;
    let parts = split_top_level(inner)?;
    (parts.len() > 1 || inner.trim_end().ends_with(',')).then_some(parts)
}

fn tuple_selection<'index, 'source>(
    selected: &PatternType<'index, 'source>,
    position: u32,
    from_end: bool,
) -> Option<PatternType<'index, 'source>> {
    let (file, range) = selected.written;
    let parts = tuple_parts(file.text(range)?)?;
    let position = usize::try_from(position).ok()?;
    let at = if from_end {
        parts.len().checked_sub(position + 1)?
    } else {
        position
    };
    let written = subrange(file, range, parts.get(at)?.trim())?;
    Some(PatternType {
        written: (file, written),
        references: Vec::new(),
        expression: selected.expression,
    })
}
