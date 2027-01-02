//! The methods that operators call on values of the project's types.
//!
//! `left + right` calls `add` of the implementation of `Add` for the type of `left`. Unlike a
//! method call it neither borrows nor dereferences an operand, so the type is the one the
//! value has, with the references in front of it. Where that type has several
//! implementations, the type of `right` chooses. An operator between values of built-in types
//! calls nothing.

use rift_core::ReferenceRole;
use rift_syntax::{
    ByteRange, RustAttribute, RustKeyword, RustOperator, RustPrimitive, RustStdName,
    RustSymbolKind, StaticRustOperand, StaticRustOperator,
};

use super::receivers::{ArgumentSite, Fit, Reference, UndeclaredType, split_references};
use super::references::{ReceiverOwner, dereferenced, source_text};
use super::value_types::{Written, is_standard_path};
use super::{Method, Namespaces, record_declarations, same_declaration, trait_name};
use crate::static_resolution::{File, Index, StaticResolution, Target, Work, each_site};

/// A value of a type of the project.
struct Operand<'source> {
    owner: Target<'source>,
    /// The references in front of the type, the outermost first.
    references: Vec<Reference>,
}

/// The right operand, as far as it is read.
enum Right<'source> {
    Absent,
    Literal(&'source str),
    Primitive(RustPrimitive),
    Unread,
    Value(Operand<'source>, ByteRange),
}

impl Right<'_> {
    /// Whether the operand has the type `owner` behind `references`; `None` where that is
    /// not known.
    fn has_type(&self, owner: Target<'_>, references: &[Reference]) -> Option<bool> {
        match self {
            Self::Absent => Some(true),
            Self::Literal(_) | Self::Primitive(_) => Some(false),
            Self::Unread => None,
            Self::Value(value, _) => {
                Some(same_declaration(value.owner, owner) && value.references == references)
            }
        }
    }
}

/// An implementation of the trait of an operator.
struct Implementation<'index, 'source> {
    /// Its method that every implementation of the trait writes.
    method: Method<'source>,
    /// The trait in its header.
    implemented: Written<'index, 'source>,
}

impl<'source> Index<'source> {
    /// The calls of the operators of `file`. One without a target counts as no gap: most
    /// operators stand between values of built-in types.
    pub(super) fn rust_operators(
        &self,
        file: &File<'source>,
        work: &mut Work,
        result: &mut StaticResolution,
    ) {
        let operators = file.facts.rust_operators();
        let found = each_site(file, operators.len(), work, |at, work| {
            let site = &operators[at];
            work.charge();
            if file.skip_site(site.token) || file.blocked(site.token.start) {
                return None;
            }
            let mut selected = *site;
            if !selected.mutable
                && RustOperator::between(file.text(site.token)?) == Some(RustOperator::Index)
                && let Some(call) = file.facts.call_lookup().on_receiver(site.range)
                && let Some((method, _)) = self.rust().call_in_crate(file, call, work)
            {
                selected.mutable =
                    matches!(super::self_kind(method), Some(super::SelfKind::Unique));
            }
            let target = self.rust().operator_target(file, &selected, work)?;
            self.occurrence(file, site.token, site.token, ReferenceRole::Call, target)
        });
        for occurrence in found.into_iter().flatten() {
            result.record(Some(occurrence));
        }
    }
}

impl<'source> Namespaces<'source> {
    /// The method the operator at `site` calls. `None` where the type of an operand decides
    /// and is not known, and for a derived implementation, which has no source.
    fn operator_target(
        &self,
        file: &File<'source>,
        site: &StaticRustOperator,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        let token = file.text(site.token)?;
        let operator = match site.right {
            StaticRustOperand::Absent => RustOperator::in_front(token)?,
            _ => RustOperator::between(token)?,
        };
        let operator = match (operator, site.mutable) {
            (RustOperator::Index, true) => RustOperator::IndexMut,
            (RustOperator::Deref, true) => RustOperator::DerefMut,
            _ => operator,
        };
        if let Some(types) = literal_text(file, site.left).and_then(RustPrimitive::unsuffixed) {
            return self.numeric_operator(file, site, operator, types, work);
        }
        let mut left = self.operand(file, site.left, work)?;
        if matches!(operator, RustOperator::Deref | RustOperator::DerefMut)
            && !left.references.is_empty()
        {
            return None;
        }
        if matches!(operator, RustOperator::Index | RustOperator::IndexMut)
            && !left.references.is_empty()
            && self
                .operator_implementations(&left, operator, work)?
                .is_empty()
        {
            left.references.clear();
        }
        let implementations = self.operator_implementations(&left, operator, work)?;
        if implementations.is_empty() {
            return None;
        }
        let right = self.right_operand(file, site.right, site.argument, work);
        let mut fitting = Vec::new();
        let mut open = Vec::new();
        let mut unread = Vec::new();
        for implementation in &implementations {
            work.charge();
            let method = implementation.method;
            let receiver = ArgumentSite::Receiver(site.left);
            let fit = self.method_arguments_fit((file, site.left.start, receiver), method, work);
            if fit.is_some_and(Fit::is_none) {
                continue;
            }
            match self.takes_right(file, implementation, &left, &right, work) {
                Some(true) if fit.is_some() => fitting.push(method),
                Some(true) => unread.push(method),
                Some(false) => {}
                None => open.push(method),
            }
        }
        // One that takes the right operand, for a type whose arguments are not read, is the
        // implementation only where no other can be.
        if !unread.is_empty() {
            if unread.len() > 1 || !fitting.is_empty() || !open.is_empty() {
                return None;
            }
            fitting = unread;
        }
        // A derived implementation takes the type itself on the right.
        if fitting.is_empty()
            && left.references.is_empty()
            && right.has_type(left.owner, &[]) != Some(false)
            && is_derived(left.owner, operator)
        {
            return None;
        }
        if !open.is_empty() && (!fitting.is_empty() || matches!(right, Right::Value(..))) {
            return None;
        }
        let chosen = if fitting.is_empty() { open } else { fitting };
        let method = match chosen.as_slice() {
            [method] => *method,
            methods => {
                let receiver = ArgumentSite::Receiver(site.left);
                self.method_for_arguments((file, site.left.start, receiver), methods, work)?
            }
        };
        self.operator_method(&left, operator, method, work)
    }

    /// Infer the left literal from the implementations that take this right operand.
    /// Asking about absent types also reopens the call when a new implementation appears.
    fn numeric_operator(
        &self,
        file: &File<'source>,
        site: &StaticRustOperator,
        operator: RustOperator,
        types: &[RustPrimitive],
        work: &mut Work,
    ) -> Option<Target<'source>> {
        let right = self.right_operand(file, site.right, site.argument, work);
        let Right::Value(value, _) = &right else {
            return None;
        };
        if !is_nominal(value.owner) {
            return None;
        }
        let module = self.module(file, site.left.start, work)?;
        let mut selected = None;
        for ty in types {
            work.charge();
            let Some(owner) = self.structural_type(module.first()?, ty.as_str()) else {
                continue;
            };
            let left = Operand {
                owner,
                references: Vec::new(),
            };
            for implementation in self.operator_implementations(&left, operator, work)? {
                if self.takes_right(file, &implementation, &left, &right, work)? {
                    if selected.is_some() {
                        return None;
                    }
                    selected = Some((left.owner, implementation.method));
                }
            }
        }
        let (owner, method) = selected?;
        let left = Operand {
            owner,
            references: Vec::new(),
        };
        self.operator_method(&left, operator, method, work)
    }

    /// The method of `operator` in the implementation that `required` belongs to. One that
    /// the implementation leaves to the trait has no target.
    fn operator_method(
        &self,
        left: &Operand<'source>,
        operator: RustOperator,
        required: Method<'source>,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        if operator.matches(operator.required_method()) {
            return Some(required.target);
        }
        let member = (left.owner, operator.as_str());
        let methods = self.methods_of_type(member, &left.references, work)?;
        let mut methods = methods.into_iter().map(|method| {
            let is_beside = method.target.file.path == required.target.file.path
                && method.implementation.range == required.implementation.range;
            (is_beside, method.target)
        });
        let (_, target) = methods.find(|(is_beside, _)| *is_beside)?;
        self.available(target).then_some(target)
    }

    /// The value written at `written`, where its type is one of the project.
    fn operand(
        &self,
        file: &File<'source>,
        written: ByteRange,
        work: &mut Work,
    ) -> Option<Operand<'source>> {
        if let Some(primitive) = literal_text(file, written).and_then(RustPrimitive::literal) {
            let module = self.module(file, written.start, work)?;
            let owner = self.structural_type(module.first()?, primitive.as_str())?;
            return Some(Operand {
                owner,
                references: Vec::new(),
            });
        }
        let mut value = dereferenced(file, written)?;
        if value != written && self.value_references(file, value, work).known()?.is_empty() {
            value = written;
        }
        let ReceiverOwner::Target(owner, _) = self.receiver_owner(file, value, work)? else {
            return None;
        };
        (is_nominal(owner)
            || (super::structural_owner(owner)
                && RustPrimitive::parse(&owner.symbol.name).is_some()))
        .then_some(())?;
        if let Some(branches) = file.facts.rust_branch_values(value) {
            let mut forms = branches
                .iter()
                .map(|branch| self.value_references(file, *branch, work));
            let first = forms.next()?;
            let references = first.before_type()?;
            forms
                .all(|form| form.before_type() == Some(references))
                .then_some(())?;
            return Some(Operand {
                owner,
                references: references.to_vec(),
            });
        }
        let read = self.value_references(file, value, work);
        let references = read.before_type()?;
        let references = if value == written {
            references
        } else {
            // `*` takes one reference away; what it does to another type is not read.
            references.split_first()?.1
        };
        Some(Operand {
            owner,
            references: references.to_vec(),
        })
    }

    /// Built-in arithmetic keeps the type of its operands. Only propagate
    /// a result when both inputs prove the same primitive type.
    pub(super) fn primitive_value(
        &self,
        file: &File<'source>,
        value: ByteRange,
        work: &mut Work,
    ) -> Option<RustPrimitive> {
        let mut pending = Vec::new();
        let mut known = None;
        let mut value = value;
        loop {
            work.charge();
            if let Some(op) = operation_at(file, value) {
                let operator = RustOperator::between(file.text(op.token)?)?;
                if !matches!(
                    operator,
                    RustOperator::Add
                        | RustOperator::Sub
                        | RustOperator::Mul
                        | RustOperator::Div
                        | RustOperator::Rem
                        | RustOperator::BitAnd
                        | RustOperator::BitOr
                        | RustOperator::BitXor
                ) {
                    return None;
                }
                let right = op.argument?;
                // Both children are strictly inside this operation, even in recovered syntax.
                if !value.encloses(op.left)
                    || !value.encloses(right)
                    || op.left.end > right.start
                    || op.left == value
                    || right == value
                {
                    return None;
                }
                pending.push(right);
                value = op.left;
                continue;
            }
            let current = if let Some(literal) = RustPrimitive::literal(file.text(value)?) {
                literal
            } else {
                let written = self.written_container(file, value, work)?;
                let ty = self.type_behind(written, work)?;
                (ty.named.is_none() && ty.references.is_empty()).then_some(())?;
                RustPrimitive::parse(ty.written.0.text(ty.written.1)?)?
            };
            if known
                .replace(current)
                .is_some_and(|previous| previous != current)
            {
                return None;
            }
            let Some(next) = pending.pop() else {
                return known;
            };
            value = next;
        }
    }

    fn right_operand(
        &self,
        file: &File<'source>,
        written: StaticRustOperand,
        argument: Option<ByteRange>,
        work: &mut Work,
    ) -> Right<'source> {
        match written {
            StaticRustOperand::Absent => Right::Absent,
            StaticRustOperand::Literal => Right::Literal(
                argument
                    .and_then(|range| file.text(range))
                    .unwrap_or_default(),
            ),
            StaticRustOperand::Unread => Right::Unread,
            StaticRustOperand::Value { value } => self
                .primitive_value(file, value, work)
                .map(Right::Primitive)
                .or_else(|| {
                    self.operand(file, value, work)
                        .map(|operand| Right::Value(operand, value))
                })
                .unwrap_or(Right::Unread),
        }
    }

    /// The implementations of the trait of `operator` for the type of `left`. `None` where
    /// one of them is not read.
    fn operator_implementations<'index>(
        &'index self,
        left: &Operand<'source>,
        operator: RustOperator,
        work: &mut Work,
    ) -> Option<Vec<Implementation<'index, 'source>>> {
        let member = (left.owner, operator.required_method());
        let mut implementations = Vec::new();
        for method in self.methods_of_type(member, &left.references, work)? {
            work.charge();
            if !self.available(method.target) {
                return None;
            }
            let declaring = self.method_file(method)?;
            for implemented in declaring.heritage_from(method.implementation.type_path) {
                let implemented = (declaring, implemented.target);
                if self.is_trait_of(implemented, operator, work)? {
                    implementations.push(Implementation {
                        method,
                        implemented,
                    });
                }
            }
        }
        Some(implementations)
    }

    /// Whether the trait written at `implemented` is the one of `operator`, and not one of
    /// the same name.
    fn is_trait_of(
        &self,
        implemented: Written<'_, 'source>,
        operator: RustOperator,
        work: &mut Work,
    ) -> Option<bool> {
        let is_trait = |path: &[String]| is_standard_path(path, operator.trait_path());
        match self.undeclared_type(implemented.0, implemented.1, work)? {
            UndeclaredType::Path(path) if is_trait(&path) => self
                .keeps_prelude_name(implemented, is_trait, work)
                .then_some(true),
            UndeclaredType::Path(_) | UndeclaredType::Word(_) => Some(false),
            UndeclaredType::Globs(_) => None,
        }
    }

    /// Whether `implementation` takes the operand `right`: the first argument of the trait
    /// in its header, or the type it is for where none is written. `None` where that is not
    /// known.
    fn takes_right(
        &self,
        file: &File<'source>,
        implementation: &Implementation<'_, 'source>,
        left: &Operand<'source>,
        right: &Right<'source>,
        work: &mut Work,
    ) -> Option<bool> {
        let (declaring, implemented) = implementation.implemented;
        let Some(arguments) = declaring.facts.rust_generics(implemented) else {
            return right.has_type(left.owner, &left.references);
        };
        let taken = *arguments.first()?;
        let (mut references, name) = split_references(declaring.text(taken)?);
        if RustKeyword::SelfType.matches(name) {
            references.extend(left.references.iter().copied());
            return right.has_type(left.owner, &references);
        }
        let parameter = declaring.text(taken)?;
        if let super::Binding::Found(binding) =
            declaring.binding(parameter, taken.start, super::is_type_binding, work)
            && binding.kind == rift_syntax::StaticBindingKind::RustTypeParameter
        {
            // A parameter shared by the self type and Rhs needs one joint substitution.
            let owner = implementation.method.implementation.type_path;
            let uses = declaring.facts.rust_generic_references();
            for argument in declaring.facts.rust_generics(owner).unwrap_or_default() {
                let start = uses.partition_point(|site| site.range.start < argument.start);
                if declaring.text(*argument)? == parameter
                    || uses[start..]
                        .iter()
                        .take_while(|site| site.range.start < argument.end)
                        .any(|site| site.binding == binding.name)
                {
                    return None;
                }
            }
            return match right {
                Right::Unread => None,
                _ => Some(true),
            };
        }
        let expected = (declaring, taken);
        let taken = self.type_behind(expected, work)?;
        match taken.named {
            Some(named) if is_nominal(named) => {
                let matches = right.has_type(named, &taken.references)?;
                let Right::Value(_, value) = right else {
                    return Some(matches);
                };
                if !matches
                    || super::receivers::arguments_after(taken.written.0, taken.written.1, work)
                        .is_none()
                {
                    return Some(matches);
                }
                let actual = self.operand_type(file, *value, work)?;
                self.operand_arguments_fit(actual, expected, work)
            }
            Some(_) => None,
            None => {
                let (file, range) = taken.written;
                let undeclared = self.undeclared_type(file, range, work)?;
                if let Right::Primitive(actual) = right
                    && let Some(expected) = RustPrimitive::parse(file.text(range)?)
                {
                    return Some(taken.references.is_empty() && *actual == expected);
                }
                if let Right::Literal(text) = right
                    && let Some(expected) = RustPrimitive::parse(file.text(range)?)
                {
                    return literal_fits(text, expected);
                }
                let differs = matches!(right, Right::Value(..)) && undeclared.is_standard();
                differs.then_some(false)
            }
        }
    }
}

fn is_nominal(owner: Target<'_>) -> bool {
    [
        RustSymbolKind::Struct,
        RustSymbolKind::Enum,
        RustSymbolKind::Union,
    ]
    .into_iter()
    .any(|kind| kind.matches(owner.symbol.kind))
}

/// Whether an attribute of the type `owner` derives the trait of `operator`.
fn is_derived(owner: Target<'_>, operator: RustOperator) -> bool {
    record_declarations(owner.file.path.as_str());
    let attributes = ByteRange {
        start: owner.symbol.range.start,
        end: owner.symbol.item_range.start,
    };
    let derived = trait_name(operator.trait_path());
    let attributes = source_text(owner.file.source, attributes).unwrap_or_default();
    attributes
        .split(RustAttribute::DERIVE)
        .skip(1)
        .filter_map(|written| written.trim_start().strip_prefix('(')?.split_once(')'))
        .any(|(names, _)| names.split(',').any(|name| trait_name(name) == derived))
}

/// Check the syntax before scanning for a suffix. In a long sum each
/// successive left operand otherwise scans the entire preceding sum.
fn literal_text<'source>(file: &File<'source>, range: ByteRange) -> Option<&'source str> {
    if operation_at(file, range).is_some() {
        return None;
    }
    let text = file.text(range)?;
    #[cfg(test)]
    LITERAL_BYTES.set(LITERAL_BYTES.get() + text.len());
    Some(text)
}

pub(super) fn literal_fits(text: &str, expected: RustPrimitive) -> Option<bool> {
    if let Some(known) = RustPrimitive::literal(text) {
        return Some(known == expected);
    }
    Some(RustPrimitive::unsuffixed(text)?.contains(&expected))
}

pub(super) fn operation_at<'source>(
    file: &File<'source>,
    range: ByteRange,
) -> Option<&'source StaticRustOperator> {
    let ops = file.facts.rust_operators();
    let key = |range: ByteRange| (range.start, std::cmp::Reverse(range.end));
    let index = ops
        .binary_search_by_key(&key(range), |op| key(op.range))
        .ok()?;
    ops.get(index)
}

impl<'source> Namespaces<'source> {
    pub(super) fn operation_result<'index>(
        &'index self,
        file: &'index File<'source>,
        site: &StaticRustOperator,
        work: &mut Work,
    ) -> Option<(Written<'index, 'source>, Vec<Reference>)> {
        let token = file.text(site.token)?;
        let indexed = RustOperator::between(token) == Some(RustOperator::Index);
        if indexed
            && let Some(argument) = site.argument
            && self.integer_index(file, argument, work)
            && let Some((container, None)) = self.iterated_value(file, site.left, work)
            && let Some(written) = self.written_container(file, container, work)
            && let Some((element, references, _)) =
                self.element_type_at(written, &[RustStdName::Vec], work)
        {
            return Some((element, references));
        }
        let target = self.operator_target(file, site, work)?;
        let declaring = self.source_files.naming(target)?;
        let associated = if matches!(site.right, StaticRustOperand::Absent)
            && RustOperator::in_front(token) == Some(RustOperator::Deref)
        {
            RustStdName::Target
        } else {
            RustStdName::Output
        };
        let ty = Self::associated_type(
            declaring,
            target.symbol.item_range.start,
            associated.as_str(),
        )?;
        self.available(ty).then_some(())?;
        let mut written = self.declared_type(ty)?;
        if RustKeyword::SelfType.matches(written.0.text(written.1)?) {
            written = (
                declaring,
                super::inherent_member(declaring, target.symbol)?.type_path,
            );
        }
        let behind = self.type_behind(written, work)?;
        Some((behind.written, behind.references))
    }

    fn integer_index(&self, file: &File<'source>, argument: ByteRange, work: &mut Work) -> bool {
        let Some(text) = file.text(argument) else {
            return false;
        };
        if let Some(fits) = literal_fits(text, RustPrimitive::Usize) {
            return fits && !text.contains("..");
        }
        self.written_container(file, argument, work)
            .and_then(|written| self.type_behind(written, work))
            .is_some_and(|ty| {
                ty.named.is_none()
                    && ty.references.is_empty()
                    && ty.written.0.text(ty.written.1) == Some(RustPrimitive::Usize.as_str())
            })
    }
}

#[cfg(test)]
std::thread_local! {
    static LITERAL_BYTES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[test]
fn a_sum_checks_only_its_leaves_for_literal_suffixes() {
    for number in ["1", "1u32"] {
        let sum = format!("{number} + ").repeat(64) + number;
        super::call_admission_tests::with_crate(
            &format!("const SUM: u32 = {sum};"),
            |names, file| {
                assert_eq!(file.facts.rust_operators().len(), 64);
                let mut work = Work::new();
                LITERAL_BYTES.set(0);
                for site in file.facts.rust_operators() {
                    let _ = names.operator_target(file, site, &mut work);
                }
                let bytes = LITERAL_BYTES.get();
                assert!(
                    bytes > 0 && bytes <= sum.len(),
                    "checked {bytes} bytes in {sum}"
                );
            },
        );
    }
}
