//! The methods that operators call on values of the project's types.
//!
//! `left + right` calls `add` of the implementation of `Add` for the type of `left`. Unlike a
//! method call it neither borrows nor dereferences an operand, so the type is the one the
//! value has, with the references in front of it. Where that type has several
//! implementations, the type of `right` chooses. An operator between values of built-in types
//! calls nothing.

use rift_core::ReferenceRole;
use rift_syntax::{
    ByteRange, RustAttribute, RustKeyword, RustOperator, RustSymbolKind, StaticRustOperand,
    StaticRustOperator,
};

use super::receivers::{
    ArgumentSite, Fit, Reference, UndeclaredType, argument_ranges, arguments_after,
    split_references,
};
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
    Literal,
    Unread,
    Value(Operand<'source>),
}

impl Right<'_> {
    /// Whether the operand has the type `owner` behind `references`; `None` where that is
    /// not known.
    fn has_type(&self, owner: Target<'_>, references: &[Reference]) -> Option<bool> {
        match self {
            Self::Absent => Some(true),
            Self::Literal => Some(false),
            Self::Unread => None,
            Self::Value(value) => {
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
            if file.conditional(site.token) || file.blocked(site.token.start) {
                return None;
            }
            let target = self.rust().operator_target(file, site, work)?;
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
        let left = self.operand(file, site.left, work)?;
        let implementations = self.operator_implementations(&left, operator, work)?;
        if implementations.is_empty() {
            return None;
        }
        let right = self.right_operand(file, site.right, work);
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
            match self.takes_right(implementation, &left, &right, work) {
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
        if !open.is_empty() && (!fitting.is_empty() || matches!(right, Right::Value(_))) {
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
        let value = dereferenced(file, written)?;
        let ReceiverOwner::Target(owner, _) = self.receiver_owner(file, value, work)? else {
            return None;
        };
        is_nominal(owner).then_some(())?;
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

    fn right_operand(
        &self,
        file: &File<'source>,
        written: StaticRustOperand,
        work: &mut Work,
    ) -> Right<'source> {
        match written {
            StaticRustOperand::Absent => Right::Absent,
            StaticRustOperand::Literal => Right::Literal,
            StaticRustOperand::Unread => Right::Unread,
            StaticRustOperand::Value { value } => self
                .operand(file, value, work)
                .map_or(Right::Unread, Right::Value),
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
            let declaring = self.source_files.naming(method.target)?;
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
        implementation: &Implementation<'_, 'source>,
        left: &Operand<'source>,
        right: &Right<'source>,
        work: &mut Work,
    ) -> Option<bool> {
        let (declaring, implemented) = implementation.implemented;
        let Some(arguments) = arguments_after(declaring, implemented, work) else {
            return right.has_type(left.owner, &left.references);
        };
        let taken = *argument_ranges(declaring, arguments)?.first()?;
        let (mut references, name) = split_references(declaring.text(taken)?);
        if RustKeyword::SelfType.matches(name) {
            references.extend(left.references.iter().copied());
            return right.has_type(left.owner, &references);
        }
        let parameter = declaring.text(taken)?;
        if matches!(declaring.binding(parameter, taken.start, super::is_type_binding, work),
            super::Binding::Found(binding) if binding.kind == rift_syntax::StaticBindingKind::RustTypeParameter)
        {
            let owner = implementation.method.implementation.type_path;
            let end = arguments_after(declaring, owner, work)
                .map_or(owner.end, |arguments| arguments.end + 1);
            let header = declaring.text(ByteRange {
                start: owner.start,
                end,
            })?;
            // A parameter shared by the self type and Rhs needs one joint substitution.
            if header
                .split(|c: char| !c.is_alphanumeric() && c != '_')
                .any(|word| word == parameter)
            {
                return None;
            }
            return match right {
                Right::Unread => None,
                _ => Some(true),
            };
        }
        let taken = self.type_behind((declaring, taken), work)?;
        match taken.named {
            Some(named) if is_nominal(named) => right.has_type(named, &taken.references),
            Some(_) => None,
            None => {
                let (file, range) = taken.written;
                let undeclared = self.undeclared_type(file, range, work)?;
                let differs = matches!(right, Right::Value(_)) && undeclared.is_standard();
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
