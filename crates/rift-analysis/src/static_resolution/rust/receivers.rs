//! Method lookup on receivers whose type is a reference, a slice or an array.
//!
//! The compiler probes the type of the receiver, then each type it dereferences to, and an
//! array last as a slice. At each type it takes a method whose `self` has that type, then one
//! whose `self` is `&` and then `&mut` of it. The first probe with a method decides, and there
//! an inherent method comes before a trait method.

mod standard;

use std::collections::{BTreeMap, BTreeSet};

use rift_syntax::{ByteRange, RustKeyword, RustStdName, RustSymbolKind, StaticBindingKind};

use super::references::split_top_level;
use super::{
    Around, Method, Namespace, Namespaces, SelfKind, TableName, inner_value, is_type_binding,
    is_value_binding, path_segments, receiver_form, reference_operand, same_declaration, self_kind,
    structural_owner,
};
use crate::static_resolution::external::{RUST_RUNTIME_CRATES, rust_prelude};
use crate::static_resolution::{Binding, File, Target, Work};

/// The pointer's inherent methods have priority before dereferencing.
pub(super) fn standard_pointer_method(pointer: RustStdName, member: &str) -> bool {
    standard::receivers(pointer.as_str(), member)
        .next()
        .is_some()
}

/// Internal names used to probe standard methods for structural receiver types.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReceiverTag {
    Array,
    Slice,
    Pointer,
}

impl ReceiverTag {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Array => "array",
            Self::Slice => "slice",
            Self::Pointer => "pointer",
        }
    }
}

/// Standard types that dereference to their first type argument.
const POINTERS: [&str; 12] = [
    "borrow::Cow",
    "boxed::Box",
    "cell::LazyCell",
    "cell::Ref",
    "cell::RefMut",
    "mem::ManuallyDrop",
    "rc::Rc",
    "sync::Arc",
    "sync::LazyLock",
    "sync::MutexGuard",
    "sync::RwLockReadGuard",
    "sync::RwLockWriteGuard",
];

/// One reference in front of a type.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Reference {
    Shared,
    Unique,
}

/// The references in front of a base of the receiver, the outermost first.
#[derive(Clone, PartialEq, Eq)]
struct Probed {
    references: Vec<Reference>,
    base: usize,
}

/// A type without references in front of it.
struct Base {
    /// References between the type before it and this one.
    references: Vec<Reference>,
    /// Names under which the standard library declares its methods.
    names: Vec<String>,
}

/// How many type arguments and aliases inside one another one comparison follows. An alias
/// can name itself, so the comparison would recurse forever without it.
const ARGUMENT_DEPTH_MAX: usize = 64;

/// How many pairs of types one comparison of generic arguments looks at. Each pair stands
/// for one written type, and implementation headers of published crates write fewer than a
/// hundred.
const COMPARED_MAX: usize = 1 << 12;

/// What a word of a written type names, where no selected source declares it.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum UndeclaredType {
    /// A type, by the path its import spells.
    Path(Vec<String>),
    /// A type one of several glob imports gives, by the path it has in each.
    Globs(BTreeSet<Vec<String>>),
    /// A primitive type, a keyword, or a mark.
    Word(String),
}

impl UndeclaredType {
    /// Whether it is a type of the language or of the standard library.
    pub(super) fn is_standard(&self) -> bool {
        match self {
            Self::Path(path) => path
                .first()
                .is_some_and(|root| RustStdName::Std.matches(root)),
            Self::Globs(_) => false,
            Self::Word(word) => standard::is_primitive(word),
        }
    }
}

/// How the generic arguments an implementation header writes fit the ones of a site.
///
/// The paths only choose between implementations. Two packages can export one type, so
/// unequal paths alone do not show that two types differ.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Fit {
    /// Every type is written alike, or is the same declaration.
    by_text: bool,
    /// Every type is known by its path, and the paths are equal.
    by_path: bool,
    /// Two types are written differently, and what one of them names is not read. They can
    /// still be one type.
    is_unread: bool,
}

impl Fit {
    const FULL: Self = Self::both(true);
    const NONE: Self = Self::both(false);

    /// The fit of types whose text and path answer alike.
    const fn both(fits: bool) -> Self {
        Self {
            by_text: fits,
            by_path: fits,
            is_unread: false,
        }
    }

    const fn and(self, other: Self) -> Self {
        Self {
            by_text: self.by_text && other.by_text,
            by_path: self.by_path && other.by_path,
            is_unread: self.is_unread || other.is_unread,
        }
    }

    pub(super) const fn or(self, other: Self) -> Self {
        Self {
            by_text: self.by_text || other.by_text,
            by_path: self.by_path || other.by_path,
            is_unread: self.is_unread || other.is_unread,
        }
    }

    /// This fit, which chooses by its paths only where `is_known` holds.
    pub(super) const fn by_path_where(self, is_known: bool) -> Self {
        Self {
            by_path: self.by_path && is_known,
            ..self
        }
    }

    pub(super) const fn is_none(self) -> bool {
        !self.by_text && !self.by_path
    }

    /// This fit joined with that of one more pair of types. An `other` that is not known
    /// leaves the whole comparison open only while the text fits.
    fn joined(self, other: Option<Self>) -> Option<Self> {
        match other {
            Some(other) => Some(self.and(other)),
            None => (!self.by_text).then_some(Self::NONE),
        }
    }
}

/// The one method of `fits` the written arguments select: the one whose types have equal
/// paths, and where no method has them, the one whose types are written alike.
pub(super) fn fitting_method<'source>(fits: &[(Fit, Method<'source>)]) -> Option<Method<'source>> {
    let holding = |holds: fn(Fit) -> bool| {
        let held = fits.iter().filter(move |(fit, _)| holds(*fit));
        held.map(|(_, method)| *method).collect::<Vec<_>>()
    };
    let by_path = holding(|fit| fit.by_path);
    let selected = match by_path.len() {
        0 => holding(|fit| fit.by_text),
        1 => by_path,
        _ => holding(|fit| fit.by_path && fit.by_text),
    };
    match super::trait_scope::distinct_defaults(selected)[..] {
        [method] => Some(method),
        _ => None,
    }
}

/// A written type.
type Place<'index, 'source> = (&'index File<'source>, ByteRange);

/// What one comparison of generic arguments has found so far.
#[derive(Default)]
struct Comparison<'index, 'source> {
    /// The site type each impl parameter is bound to.
    bindings: BTreeMap<String, Place<'index, 'source>>,
    /// How often a type was compared with an impl parameter. What such a pair answers
    /// depends on `bindings`.
    parameters: usize,
    /// The pairs without impl parameters found to fit, each by its two places and the depth
    /// left there.
    fitting: BTreeMap<(&'index str, ByteRange, &'index str, ByteRange, usize), Fit>,
    compared: usize,
}

/// A method the probes can take, with the type of its `self`.
struct Candidate<'source> {
    is_known: bool,
    scope_only: bool,
    receiver: Probed,
    inherent: bool,
    /// Absent for a method of the standard library.
    method: Option<Method<'source>>,
}

impl<'source> Namespaces<'source> {
    pub(super) fn same_written_type(
        &self,
        left: Place<'_, 'source>,
        right: Place<'_, 'source>,
        work: &mut Work,
    ) -> bool {
        self.same_argument(
            left,
            right,
            &mut Comparison::default(),
            work,
            ARGUMENT_DEPTH_MAX,
        )
        .is_some_and(|fit| fit.by_path && !fit.is_unread)
    }

    /// The operator has already matched the declaration and references. All
    /// its type arguments must agree under one set of parameter bindings.
    pub(super) fn operand_arguments_fit(
        &self,
        actual: Place<'_, 'source>,
        expected: Place<'_, 'source>,
        work: &mut Work,
    ) -> Option<bool> {
        let arguments = self.arguments_behind(actual, work)?;
        let parameters = self.arguments_behind(expected, work)?;
        if arguments.len() != parameters.len() {
            return None;
        }
        let mut comparison = Comparison::default();
        for (argument, parameter) in arguments.into_iter().zip(parameters) {
            let fit = self.same_argument(argument, parameter, &mut comparison, work)?;
            if fit.is_unread {
                return None;
            }
            if !fit.by_path {
                return Some(false);
            }
        }
        Some(true)
    }

    fn pattern_argument_site<'index>(
        &'index self,
        (file, position, site): CallPlace<'index, 'source>,
        work: &mut Work,
    ) -> Option<Place<'index, 'source>> {
        if let Some(path) = site.owner_path(file, position, work) {
            return Some((file, path));
        }
        let ArgumentSite::Receiver(receiver) = site else {
            return None;
        };
        let Binding::Found(binding) =
            file.binding(file.text(receiver)?, receiver.start, is_value_binding, work)
        else {
            return None;
        };
        Some(self.pattern_type(file, binding, work)?.written)
    }

    /// The one method whose implementation the written generic arguments select.
    pub(super) fn method_for_arguments(
        &self,
        (file, position, site): (&File<'source>, u64, ArgumentSite),
        methods: &[Method<'source>],
        work: &mut Work,
    ) -> Option<Method<'source>> {
        let (file, path) = self.pattern_argument_site((file, position, site), work)?;
        // A path call names the last segment of its owner alone, which is no alias.
        let plain = match site {
            ArgumentSite::Owner(_) => Some((file, path)),
            _ => self.argument_type((file, path), work),
        };
        let arguments = match plain {
            Some((file, path)) => {
                let written = arguments_after(file, path, work)?;
                let arguments = argument_ranges(file, written)?.into_iter();
                arguments.map(|argument| (file, argument)).collect()
            }
            None => self.arguments_behind((file, path), work)?,
        };
        let mut fits = Vec::new();
        for method in methods {
            work.charge();
            let declared = self.method_file(*method)?;
            let header = arguments_after(declared, method.implementation.type_path, work)?;
            let fit = self.header_fit(&arguments, (declared, header), work)?;
            fits.push((fit, *method));
        }
        fitting_method(&fits)
    }

    /// How the arguments of the type a call at `site` is written with fit the ones of the
    /// implementation `method` is in. `None` where that is not known.
    pub(super) fn method_arguments_fit(
        &self,
        (file, position, site): CallPlace<'_, 'source>,
        method: Method<'source>,
        work: &mut Work,
    ) -> Option<Fit> {
        let declared = self.method_file(method)?;
        let implementation = method.implementation;
        let Some(header) = arguments_after(declared, implementation.type_path, work) else {
            return Some(Fit::FULL);
        };
        let Some((file, path)) = self.pattern_argument_site((file, position, site), work) else {
            return Some(Fit::FULL);
        };
        let plain = self.argument_type((file, path), work);
        let arguments = match plain {
            Some((file, path)) => {
                let Some(written) = arguments_after(file, path, work) else {
                    return Some(Fit::FULL);
                };
                let arguments = argument_ranges(file, written)?.into_iter();
                arguments.map(|argument| (file, argument)).collect()
            }
            None => self.arguments_behind((file, path), work)?,
        };
        // What a type takes for an argument left out is not read.
        if arguments.len() < argument_ranges(declared, header)?.len() {
            return None;
        }
        let fit = self.header_fit(&arguments, (declared, header), work)?;
        // Nor is a value compared with the constant parameter that takes it.
        let generics = declared.text(ByteRange {
            start: implementation.range.start,
            end: implementation.type_path.start,
        })?;
        let mut words = generics.split(|c: char| !c.is_alphanumeric() && c != '_');
        let has_constant = words.any(|word| RustKeyword::Const.matches(word));
        let is_unknown = fit.is_none() && (fit.is_unread || has_constant);
        (!is_unknown).then_some(fit)
    }

    /// How the generic arguments a call writes after the trait path at `site` fit the ones
    /// an implementation header writes after its trait path at `declared`, each impl
    /// parameter bound to one written type. No written arguments fit any; an unknown
    /// written argument refuses, as `same_argument` does.
    pub(super) fn trait_arguments_fit(
        &self,
        site: (&File<'source>, ByteRange),
        declared: (&File<'source>, ByteRange),
        work: &mut Work,
    ) -> Option<Fit> {
        let Some(written) = arguments_after(site.0, site.1, work) else {
            return Some(Fit::FULL);
        };
        let Some(header) = arguments_after(declared.0, declared.1, work) else {
            return Some(Fit::NONE);
        };
        let arguments = argument_ranges(site.0, written)?.into_iter();
        let arguments = arguments.map(|argument| (site.0, argument));
        self.header_fit(&arguments.collect::<Vec<_>>(), (declared.0, header), work)
    }

    /// Whether the self type written at `site` is known to have the generic arguments of the
    /// type an implementation header writes at `declared`, each read through `Self` and
    /// through aliases.
    pub(super) fn has_self_arguments(
        &self,
        site: (&File<'source>, ByteRange),
        declared: (&File<'source>, ByteRange),
        work: &mut Work,
    ) -> bool {
        let site = self.argument_type(site, work);
        let Some((site, declared)) = site.zip(self.argument_type(declared, work)) else {
            return false;
        };
        let written = arguments_after(site.0, site.1, work).is_some();
        if written != arguments_after(declared.0, declared.1, work).is_some() {
            return false;
        }
        !written
            || self
                .trait_arguments_fit(site, declared, work)
                .is_some_and(|fit| fit.by_path)
    }

    /// How the written generic `arguments` of a site fit the ones an implementation writes
    /// in `header` at `declared`, each impl parameter bound to one written type. A
    /// different number of arguments does not fit.
    fn header_fit(
        &self,
        arguments: &[Place<'_, 'source>],
        (declared, header): (&File<'source>, ByteRange),
        work: &mut Work,
    ) -> Option<Fit> {
        let parameters = argument_ranges(declared, header)?;
        if arguments.len() != parameters.len() {
            return Some(Fit::NONE);
        }
        let mut comparison = Comparison::default();
        let mut fit = Fit::FULL;
        for (&argument, &parameter) in arguments.iter().zip(&parameters) {
            fit = fit.joined(self.same_argument(
                argument,
                (declared, parameter),
                &mut comparison,
                work,
                ARGUMENT_DEPTH_MAX,
            ))?;
            if fit.is_none() {
                break;
            }
        }
        Some(fit)
    }

    /// How two written types fit, as [`Self::compare_argument`] finds it the first time.
    /// Aliases can write one pair of types again and again.
    fn same_argument<'index>(
        &'index self,
        site: Place<'index, 'source>,
        declared: Place<'index, 'source>,
        comparison: &mut Comparison<'index, 'source>,
        work: &mut Work,
        depth: usize,
    ) -> Option<Fit> {
        let path = |place: Place<'index, 'source>| place.0.document.path.as_str();
        let pair = (path(site), site.1, path(declared), declared.1, depth);
        if let Some(fit) = comparison.fitting.get(&pair) {
            return Some(*fit);
        }
        if depth == 0 || comparison.compared >= COMPARED_MAX {
            return None;
        }
        comparison.compared += 1;
        let parameters = comparison.parameters;
        let fit = self.compare_argument(site, declared, comparison, work, depth)?;
        // Two types that do not fit end the whole comparison, so only others come again.
        if !fit.is_none() && comparison.parameters == parameters {
            comparison.fitting.insert(pair, fit);
        }
        Some(fit)
    }

    /// Matches type structure, binding each impl parameter to one concrete site type.
    fn compare_argument<'index>(
        &'index self,
        site: Place<'index, 'source>,
        declared: Place<'index, 'source>,
        comparison: &mut Comparison<'index, 'source>,
        work: &mut Work,
        depth: usize,
    ) -> Option<Fit> {
        let normalized = self.argument_type(site, work)?;
        // Unknown arguments cannot select even a blanket implementation, including when
        // an alias would erase an unknown argument from the written type.
        for (file, range) in [site, normalized] {
            for argument in argument_tokens(file, range, work)? {
                let text = file.text(argument)?;
                if RustKeyword::Placeholder.matches(text) || type_parameter(file, argument, work) {
                    return None;
                }
            }
        }
        let site = normalized;
        let declared = self.argument_type(declared, work)?;
        if type_parameter(declared.0, declared.1, work) {
            let name = declared.0.text(declared.1)?.to_owned();
            comparison.parameters += 1;
            if let Some(previous) = comparison.bindings.get(&name).copied() {
                return self.same_argument(site, previous, comparison, work, depth - 1);
            }
            comparison.bindings.insert(name, site);
            return Some(Fit::FULL);
        }
        let (left_refs, left) = split_references(site.0.text(site.1)?);
        let (right_refs, right) = split_references(declared.0.text(declared.1)?);
        if left_refs != right_refs {
            return Some(Fit::NONE);
        }
        if !left_refs.is_empty() {
            return self.same_argument(
                (site.0, subrange(site.0, site.1, left)?),
                (declared.0, subrange(declared.0, declared.1, right)?),
                comparison,
                work,
                depth - 1,
            );
        }
        let arguments = argument_structure(site.0, site.1, work)?;
        let parameters = argument_structure(declared.0, declared.1, work)?;
        if arguments.len() != parameters.len() {
            return Some(Fit::NONE);
        }
        let mut fit = Fit::FULL;
        for (argument, parameter) in arguments.iter().zip(&parameters) {
            match (argument, parameter) {
                (ArgumentPart::Group(left, arguments), ArgumentPart::Group(right, parameters)) => {
                    if left != right || arguments.len() != parameters.len() {
                        return Some(Fit::NONE);
                    }
                    for (&argument, &parameter) in arguments.iter().zip(parameters) {
                        fit = fit.joined(self.same_argument(
                            (site.0, argument),
                            (declared.0, parameter),
                            comparison,
                            work,
                            depth - 1,
                        ))?;
                        if fit.is_none() {
                            return Some(fit);
                        }
                    }
                }
                (ArgumentPart::Token(argument), ArgumentPart::Token(parameter)) => {
                    // Parameters in token runs have no structural binding position.
                    if type_parameter(declared.0, *parameter, work) {
                        return fit.joined(None);
                    }
                    let left = self.edge_type_target(site.0, *argument, work);
                    let right = self.edge_type_target(declared.0, *parameter, work);
                    fit = fit.joined(match (left, right) {
                        (Some(left), Some(right)) => Some(Fit::both(
                            left.file.path == right.file.path
                                && left.symbol.item_range == right.symbol.item_range,
                        )),
                        (None, None) => {
                            self.undeclared_fit((site.0, *argument), (declared.0, *parameter), work)
                        }
                        (Some(_), None) => Some(self.differing((declared.0, *parameter), work)),
                        (None, Some(_)) => Some(self.differing((site.0, *argument), work)),
                    })?;
                }
                _ => return Some(Fit::NONE),
            }
            if fit.is_none() {
                return Some(fit);
            }
        }
        Some(fit)
    }

    /// How two words of written types fit that no selected source declares.
    fn undeclared_fit(
        &self,
        site: (&File<'source>, ByteRange),
        declared: (&File<'source>, ByteRange),
        work: &mut Work,
    ) -> Option<Fit> {
        let left_text = site.0.text(site.1)?;
        let right_text = declared.0.text(declared.1)?;
        // A prelude name and its path through a runtime crate name one standard type; a
        // package type of that name resolves first.
        let left = self.standard_name(site.0, site.1.start, left_text, work);
        let right = self.standard_name(declared.0, declared.1.start, right_text, work);
        let by_text = match (left, right) {
            (Some(left), Some(right)) => left == right,
            _ => left_text == right_text,
        };
        let left = self.undeclared_type(site.0, site.1, work);
        let right = self.undeclared_type(declared.0, declared.1, work);
        let by_path = left.is_some() && left == right;
        let is_read = is_one_type(left.as_ref()) && is_one_type(right.as_ref());
        Some(Fit {
            by_text,
            by_path,
            is_unread: !by_text && !by_path && !is_read,
        })
    }

    /// The fit of a type of the selected sources with the word at `other`, which none of
    /// them declares.
    fn differing(&self, other: Place<'_, 'source>, work: &mut Work) -> Fit {
        let named = self.undeclared_type(other.0, other.1, work);
        Fit {
            is_unread: !is_one_type(named.as_ref()),
            ..Fit::NONE
        }
    }

    /// What the word written at `range` in a type names, where no selected source declares
    /// it; `None` when that is not known.
    pub(super) fn undeclared_type(
        &self,
        file: &File<'source>,
        range: ByteRange,
        work: &mut Work,
    ) -> Option<UndeclaredType> {
        #[cfg(test)]
        {
            use super::call_admission_tests::TYPE_READS;
            TYPE_READS.set(TYPE_READS.get() + 1);
        }
        let text = file.text(range)?;
        let as_written = || Some(UndeclaredType::Word(text.to_owned()));
        let end = usize::try_from(range.end).ok()?;
        // `Item = u8` binds an associated type, whose name no import gives.
        let is_bound = file.document.source.get(end..)?.trim_start();
        let is_bound = is_bound.starts_with('=');
        if is_bound || !text.starts_with(|first: char| first.is_alphabetic() || first == '_') {
            return as_written();
        }
        let position = range.start;
        let parts = path_segments(text, work)?;
        let (head, tail) = parts.split_first()?;
        let path = match file.binding(head, position, is_type_binding, work) {
            Binding::Found(binding) => {
                let StaticBindingKind::RustUse { path } = binding.kind else {
                    return as_written();
                };
                let mut imported = file.use_parts(path, work)?;
                imported.extend(tail.iter().map(|part| (*part).to_owned()));
                imported
            }
            Binding::Missing if tail.is_empty() => {
                let mut local = self.module(file, position, work)?.to_vec();
                local.push((*head).to_owned());
                if self.has_item(TableName::Types, &local) {
                    return Some(UndeclaredType::Path(local));
                }
                if let Some(path) = rust_prelude(head) {
                    path.split("::").map(str::to_owned).collect()
                } else if RustKeyword::parse(head).is_some() || standard::is_primitive(head) {
                    return as_written();
                } else {
                    return self.glob_type(file, position, head, work);
                }
            }
            Binding::Missing => parts.iter().map(|part| (*part).to_owned()).collect(),
            Binding::Blocked => return None,
        };
        let path = self.forwarded_path(file, position, path, work)?;
        Some(UndeclaredType::Path(path))
    }

    /// What `name` is where only a glob import can give it.
    pub(super) fn glob_type(
        &self,
        file: &File<'source>,
        position: u64,
        name: &str,
        work: &mut Work,
    ) -> Option<UndeclaredType> {
        let module = self.module(file, position, work)?;
        let mut given = BTreeSet::new();
        for imported in file.facts.rust_uses() {
            work.charge();
            if !imported.glob
                || !imported.scope.contains(position)
                || !file.visible_from(imported.range, position)
                || !super::test_build::same_module(
                    self.module(file, imported.range.start, work)?,
                    module,
                )
            {
                continue;
            }
            let mut path = file.use_parts(imported.range, work)?;
            path.push(name.to_owned());
            given.insert(self.forwarded_path(file, position, path, work)?);
        }
        // A module of the package can have the name from a glob import of its own.
        let is_of_package = |path: &Vec<String>| path.first() != module.first();
        if given.is_empty() {
            return None;
        }
        if given.len() == 1 && given.iter().all(is_of_package) {
            return given.pop_first().map(UndeclaredType::Path);
        }
        Some(UndeclaredType::Globs(given))
    }

    /// The path a written `path` ends at behind the imports of the modules it goes through:
    /// from the root of the crate, of another package, or of the standard library.
    fn forwarded_path(
        &self,
        file: &File<'source>,
        position: u64,
        mut path: Vec<String>,
        work: &mut Work,
    ) -> Option<Vec<String>> {
        let root = self.module(file, position, work)?.first()?;
        // Each step follows one binding of a module; a path met twice is a cycle, which
        // names nothing.
        let mut visited = BTreeSet::new();
        while visited.insert(path.clone()) {
            work.charge();
            let head = path.first_mut()?;
            if RUST_RUNTIME_CRATES.contains(&head.as_str()) {
                RustStdName::STD.clone_into(head);
                return Some(path);
            }
            let is_local = head == root;
            let local = if is_local {
                path.clone()
            } else {
                let parts = path.iter().map(String::as_str).collect::<Vec<_>>();
                self.absolute_path(file, position, &parts, work)?
            };
            if let Some(exports) = self.imports.at(&local) {
                path.clone_from(&exports.one()?.target);
            } else if is_local {
                return Some(local);
            } else {
                let external = self.undeclared_root(file, position, path, work);
                return Some(external.unwrap_or(local));
            }
        }
        None
    }

    /// Follow aliases in their declaration scope before comparing the written type.
    fn argument_type<'index>(
        &'index self,
        mut site: (&'index File<'source>, ByteRange),
        work: &mut Work,
    ) -> Option<(&'index File<'source>, ByteRange)> {
        // A site met twice is an alias cycle, which names no type.
        let mut visited = BTreeSet::new();
        while visited.insert((site.0.document.path.as_str(), site.1)) {
            work.charge();
            if RustKeyword::SelfType.matches(site.0.text(site.1)?) {
                site.1 = super::enclosing_inherent_impl(site.0, site.1.start)?.type_path;
                // The impl's path range can omit its generic arguments.
                if let Some(arguments) = arguments_after(site.0, site.1, work) {
                    site.1.end = arguments.end.checked_add(1)?;
                }
                continue;
            }
            let Some(alias) = self.type_alias(site.0, site.1.start, site.0.text(site.1)?, work)
            else {
                return Some(site);
            };
            let file = self.source_files.naming(alias)?;
            let name = alias.symbol.name_range?;
            // Generic aliases require substitution, including unused or defaulted parameters.
            if site.0.text(site.1)?.contains('<') || arguments_after(file, name, work).is_some() {
                return None;
            }
            site = (file, file.declared_types.get(&name).copied().flatten()?);
        }
        None
    }

    /// The package method `member` names on a receiver of `owner`.
    ///
    /// `receiver` is the written receiver when it is a value of `owner`, or a reference to
    /// one. A method the standard library declares has no package target, so a site where it
    /// decides the probe resolves to nothing, as does one it could decide for a receiver
    /// whose references are not written.
    pub(super) fn receiver_method_of(
        &self,
        file: &File<'source>,
        (receiver, site): (Option<ByteRange>, ArgumentSite),
        position: u64,
        (owner, member): (Target<'source>, &str),
        work: &mut Work,
    ) -> Option<Target<'source>> {
        if !structural_owner(owner) {
            return self.nominal_method(file, (receiver, site), position, (owner, member), work);
        }
        let bases = self.written_bases(file, owner, work)?;
        let mut candidates = Vec::new();
        for (base, names) in bases.iter().enumerate() {
            for name in &names.names {
                for references in standard::receivers(name, member) {
                    candidates.push(Candidate {
                        is_known: true,
                        scope_only: false,
                        receiver: Probed {
                            references: references.to_vec(),
                            base,
                        },
                        inherent: true,
                        method: None,
                    });
                }
            }
        }
        if receiver.is_none() && self.referent(owner).is_none() && candidates.is_empty() {
            return self.inherent_method(file, position, (owner, member), site, work);
        }
        let mut references = Vec::new();
        let declared = receiver
            .and_then(|receiver| declared_references(file, receiver, &mut references, work));
        match declared {
            Some(declared) => references.extend(declared),
            // The value has the type of the owner itself.
            None if candidates.is_empty() && references.is_empty() => {}
            None => return None,
        }
        let written = &bases.first()?.references;
        references.extend(written.iter().copied());
        let at = (file, position, site);
        self.package_candidates(at, (owner, member), written, &mut candidates, work)?;
        super::trait_scope::leave_out_open_defaults(&mut candidates, |candidate| {
            candidate.method.map(|method| (candidate.is_known, method))
        });
        let mut probed = Vec::new();
        for (base, declared) in bases.iter().enumerate() {
            let mut references = if base == 0 {
                references.clone()
            } else {
                declared.references.clone()
            };
            loop {
                let last = references.is_empty();
                probed.push(Probed {
                    references: references.clone(),
                    base,
                });
                if last {
                    break;
                }
                references.remove(0);
            }
        }
        let method = probe(file, position, &probed, &candidates)?;
        self.reached(file, position, method, work)
    }

    /// Whether `Self::member` in an implementation for `owner` is an inherent method of the
    /// standard library. A path probes the written type alone.
    pub(super) fn standard_associated(
        &self,
        file: &File<'source>,
        owner: Target<'source>,
        member: &str,
        work: &mut Work,
    ) -> Option<bool> {
        let bases = self.written_bases(file, owner, work)?;
        Some(bases.first().is_some_and(|base| {
            base.references.is_empty()
                && base
                    .names
                    .iter()
                    .any(|name| standard::receivers(name, member).next().is_some())
        }))
    }

    /// The package methods `member` of a structural owner, and of its nominal referent.
    fn package_candidates(
        &self,
        at: CallPlace<'_, 'source>,
        (owner, member): (Target<'source>, &str),
        written: &[Reference],
        candidates: &mut Vec<Candidate<'source>>,
        work: &mut Work,
    ) -> Option<()> {
        let unique = owner.symbol.name.starts_with("&mut");
        let mut owners = Vec::new();
        if let Some(referent) = self.referent(owner) {
            // Implementations for the same reference kind of `T` may sit in other modules,
            // each with its own owner identity; all of them are the receiver type's methods.
            owners.extend(
                self.referents
                    .values()
                    .filter(|(other, other_referent)| {
                        other_referent.file.path == referent.file.path
                            && other_referent.symbol.item_range == referent.symbol.item_range
                            && other.symbol.name.starts_with("&mut") == unique
                    })
                    .map(|(other, _)| (*other, true)),
            );
            owners.push((referent, false));
        } else {
            owners.push((owner, true));
        }
        let mut visited = std::collections::BTreeSet::new();
        for (owner, is_written) in owners {
            let Some(mut path) = self.reader_path(at.0, at.1, owner) else {
                continue;
            };
            if !visited.insert(path.clone()) {
                continue;
            }
            path.push(member.to_owned());
            for visible in self.visible_methods(at, self.candidate_methods(at, &path)?, work)? {
                let method = visible.method;
                let mut references = match self_kind(method.target)? {
                    SelfKind::Value => Vec::new(),
                    SelfKind::Shared => vec![Reference::Shared],
                    SelfKind::Unique => vec![Reference::Unique],
                    SelfKind::Other if method.is_default() => continue,
                    SelfKind::Other => return None,
                    SelfKind::Absent => continue,
                };
                if is_written {
                    references.extend(written.iter().copied());
                }
                candidates.push(Candidate {
                    is_known: visible.is_known,
                    scope_only: visible.scope_only,
                    receiver: Probed {
                        references,
                        base: 0,
                    },
                    inherent: visible.is_inherent,
                    method: Some(method),
                });
            }
        }
        Some(())
    }

    /// The written type of a structural owner, then the types it dereferences to.
    fn written_bases<'index>(
        &'index self,
        mut file: &'index File<'source>,
        owner: Target<'source>,
        work: &mut Work,
    ) -> Option<Vec<Base>> {
        // Only a tuple is an owner outside its own file, and it has no inherent method.
        if owner.file.path != file.document.path {
            return Some(Vec::new());
        }
        let mut range = owner.symbol.name_range?;
        let mut written = file.text(range)?.to_owned();
        let mut bases = Vec::new();
        // References an alias is written behind.
        let mut before = Vec::new();
        // An alias met twice is a cycle, which dereferences to nothing.
        let mut aliases = BTreeSet::new();
        loop {
            let (mut references, inner) = split_references(&written);
            references.splice(0..0, before.drain(..));
            if let Some(alias) = self.type_alias(file, range.start, inner, work) {
                if !aliases.insert((alias.file.path.as_str(), alias.symbol.name_range)) {
                    return None;
                }
                file = self.source_files.naming(alias)?;
                range = file
                    .declared_types
                    .get(&alias.symbol.name_range?)
                    .copied()
                    .flatten()?;
                before = references;
                written = file.text(range)?.to_owned();
                continue;
            }
            let names = self.standard_names(file, range.start, inner, work);
            let next = dereferenced(&names, inner);
            bases.push(Base { references, names });
            let Some(next) = next else {
                break;
            };
            written = next;
        }
        Some(bases)
    }

    /// The type alias named by a written path.
    fn type_alias(
        &self,
        file: &File<'source>,
        position: u64,
        written: &str,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        let parts = path_segments(written, work)?;
        let path = self.resolved_path(file, position, &parts, work)?;
        self.lookup(file, position, &path, Namespace::Type, work)
            .filter(|alias| RustSymbolKind::TypeAlias.matches(alias.symbol.kind))
    }

    /// The names under which the standard library declares the methods of a written type;
    /// none for a type it does not declare. `None` when the work ended.
    fn standard_names(
        &self,
        file: &File<'source>,
        position: u64,
        written: &str,
        work: &mut Work,
    ) -> Vec<String> {
        if let Some(inner) = bracketed(written) {
            let (element, array) = match inner.1 {
                Some(element) => (element, true),
                None => (inner.0, false),
            };
            let kind = if array {
                ReceiverTag::Array
            } else {
                ReceiverTag::Slice
            }
            .as_str();
            let element = if bracketed(element).is_some_and(|inner| inner.1.is_some()) {
                ReceiverTag::Array.as_str()
            } else {
                let path = element.split('<').next().unwrap_or_default().trim();
                path.rsplit("::").next().unwrap_or_default()
            };
            return vec![kind.to_owned(), format!("{kind}:{element}")];
        }
        if written.starts_with("*const ") || written.starts_with("*mut ") {
            return vec![ReceiverTag::Pointer.as_str().to_owned()];
        }
        let name = self.standard_name(file, position, written, work);
        name.into_iter().collect()
    }

    /// The path below the root of the standard library that a written type path names.
    fn standard_name(
        &self,
        file: &File<'source>,
        position: u64,
        written: &str,
        work: &mut Work,
    ) -> Option<String> {
        let written = written.strip_prefix("::").unwrap_or(written);
        let parts = path_segments(written, work)?;
        let (head, tail) = parts.split_first()?;
        let mut path = match file.binding(head, position, is_type_binding, work) {
            Binding::Found(binding) => {
                let StaticBindingKind::RustUse { path } = binding.kind else {
                    return None;
                };
                let mut imported = file.use_parts(path, work)?;
                imported.extend(tail.iter().map(|part| (*part).to_owned()));
                imported
            }
            Binding::Missing | Binding::Blocked if tail.is_empty() => {
                let mut local = self.module(file, position, work)?.to_vec();
                local.push((*head).to_owned());
                if self.has_item(TableName::Types, &local) {
                    return None;
                }
                let name = match rust_prelude(head) {
                    Some(path) => path.split_once("::")?.1,
                    None => head,
                };
                return Some(name.to_owned());
            }
            Binding::Missing => parts.iter().map(|part| (*part).to_owned()).collect(),
            Binding::Blocked => return None,
        };
        // A module of the package can forward the names of the standard library. Each step
        // follows one binding of a module; a path met twice is a cycle, which names nothing.
        let mut visited = BTreeSet::new();
        while visited.insert(path.clone()) {
            work.charge();
            let head = path.first()?;
            if RUST_RUNTIME_CRATES.contains(&head.as_str()) {
                return Some(path.get(1..)?.join("::"));
            }
            let parts = path.iter().map(String::as_str).collect::<Vec<_>>();
            let module = self.module(file, position, work)?.first()?;
            let local = if head == module {
                path.clone()
            } else {
                self.absolute_path(file, position, &parts, work)?
            };
            path.clone_from(&self.imports.at(&local)?.one()?.target);
        }
        None
    }
}

/// Whether it is known which type `named` is. One of several glob imports gives any of them.
const fn is_one_type(named: Option<&UndeclaredType>) -> bool {
    matches!(
        named,
        Some(UndeclaredType::Path(_) | UndeclaredType::Word(_))
    )
}

/// The references in front of the owner in the type of a written receiver: the form of its
/// `self` parameter, or what its declaration writes before the type's name. Adds to `borrowed`
/// those written with the receiver and with each value it comes from, the outermost first.
fn declared_references(
    file: &File<'_>,
    mut receiver: ByteRange,
    borrowed: &mut Vec<Reference>,
    work: &mut Work,
) -> Option<Vec<Reference>> {
    // Each initializer precedes the binding it initializes, so the walk moves backwards.
    let mut visited = BTreeSet::new();
    while visited.insert(receiver) {
        work.charge();
        if let Some((around, inner)) = inner_value(file, receiver) {
            match around {
                Around::Reference(reference) => borrowed.push(reference),
                Around::Parentheses => {}
                Around::Try => return None,
            }
            receiver = inner;
            continue;
        }
        let name = file.text(receiver)?.trim();
        let Binding::Found(binding) = file.binding(name, receiver.start, is_value_binding, work)
        else {
            return None;
        };
        match binding.kind {
            StaticBindingKind::RustValue { initializer, .. } => receiver = initializer,
            StaticBindingKind::RustReceiver { .. } if RustKeyword::SelfValue.matches(name) => {
                return match receiver_form(file.document.source, binding)? {
                    SelfKind::Value => Some(Vec::new()),
                    SelfKind::Shared => Some(vec![Reference::Shared]),
                    SelfKind::Unique => Some(vec![Reference::Unique]),
                    SelfKind::Other | SelfKind::Absent => None,
                };
            }
            StaticBindingKind::RustReceiver { type_path } => {
                let before = file.text(ByteRange {
                    start: binding.name.end,
                    end: type_path.start,
                })?;
                let (references, rest) = split_references(before.trim_start().strip_prefix(':')?);
                return rest.is_empty().then_some(references);
            }
            _ => return None,
        }
    }
    None
}

/// The method the first probe with a candidate takes.
///
/// A method that an implementation writes is taken also where the scope of its trait is not
/// read, before another package method or one of the standard library at a later step. A
/// default is taken only where the candidates that are certain give it too.
fn probe<'source>(
    file: &File<'source>,
    position: u64,
    probed: &[Probed],
    candidates: &[Candidate<'source>],
) -> Option<Method<'source>> {
    let all = candidates.iter().collect::<Vec<_>>();
    let chosen = probe_choices(file, position, probed, &all)?;
    if !chosen.is_default() {
        return Some(chosen);
    }
    let known = candidates
        .iter()
        .filter(|candidate| candidate.is_known)
        .collect::<Vec<_>>();
    if known.is_empty() || known.len() == all.len() {
        return Some(chosen);
    }
    probe_choices(file, position, probed, &known)
        .filter(|method| same_declaration(method.target, chosen.target))
}

fn probe_choices<'source>(
    file: &File<'source>,
    position: u64,
    probed: &[Probed],
    candidates: &[&Candidate<'source>],
) -> Option<Method<'source>> {
    for probed in probed {
        for borrowed in [None, Some(Reference::Shared), Some(Reference::Unique)] {
            let taken = candidates
                .iter()
                .filter(|candidate| {
                    candidate.receiver.base == probed.base
                        && candidate
                            .receiver
                            .references
                            .iter()
                            .eq(borrowed.iter().chain(&probed.references))
                })
                .collect::<Vec<_>>();
            if taken.is_empty() {
                continue;
            }
            let of = |inherent: bool| {
                super::trait_scope::distinct_defaults(
                    taken
                        .iter()
                        .filter(|candidate| candidate.is_known)
                        .chain(taken.iter().filter(|candidate| !candidate.is_known))
                        .filter(move |candidate| candidate.inherent == inherent)
                        .filter_map(|candidate| candidate.method),
                )
            };
            let standard = taken.iter().any(|candidate| candidate.method.is_none());
            return match (of(true).as_slice(), of(false).as_slice()) {
                ([], _) if standard => None,
                ([method], _) | ([], [method]) => Some(*method),
                ([], methods) => enclosing_method(file, position, methods).or_else(|| {
                    let visible = taken.iter().filter_map(|candidate| {
                        Some(super::trait_scope::Visible {
                            method: candidate.method?,
                            is_known: candidate.is_known,
                            scope_only: candidate.scope_only,
                            is_inherent: candidate.inherent,
                        })
                    });
                    super::trait_scope::known_trait_method(&visible.collect::<Vec<_>>())
                }),
                _ => None,
            };
        }
    }
    None
}

/// The method of the implementation around `position`. The trait of that implementation is in
/// scope there, and compiled code has no second candidate of the name.
pub(super) fn enclosing_method<'source>(
    file: &File<'source>,
    position: u64,
    methods: &[Method<'source>],
) -> Option<Method<'source>> {
    let mut enclosing = methods.iter().filter(|method| {
        method.implementation_file == file.document.path.as_str()
            && method.implementation.range.contains(position)
    });
    let first = enclosing.next()?;
    enclosing.next().is_none().then_some(*first)
}

/// The inside of a written slice or array type, and the element type of an array.
fn bracketed(written: &str) -> Option<(&str, Option<&str>)> {
    let inner = written.strip_prefix('[')?.strip_suffix(']')?.trim();
    let mut depth = 0_usize;
    for (index, byte) in inner.bytes().enumerate() {
        match byte {
            b'(' | b'[' | b'{' | b'<' => depth = depth.checked_add(1)?,
            b'>' if index > 0 && inner.as_bytes()[index - 1] == b'-' => {}
            b')' | b']' | b'}' | b'>' => depth = depth.checked_sub(1)?,
            b';' if depth == 0 => return Some((inner, Some(inner[..index].trim()))),
            _ => {}
        }
    }
    Some((inner, None))
}

/// The type a written standard type dereferences to; an array unsizes to its slice.
fn dereferenced(names: &[String], written: &str) -> Option<String> {
    match names.first()?.as_str() {
        name if name == ReceiverTag::Array.as_str() => {
            Some(format!("[{}]", bracketed(written)?.1?))
        }
        RustStdName::VEC => Some(format!("[{}]", first_type_argument(written)?)),
        RustStdName::STRING => Some(RustKeyword::Str.as_str().to_owned()),
        RustStdName::PATH_BUF => Some(RustStdName::StdPath.as_str().to_owned()),
        RustStdName::OS_STRING => Some(RustStdName::StdOsStr.as_str().to_owned()),
        RustStdName::C_STRING => Some(RustStdName::StdCStr.as_str().to_owned()),
        name if POINTERS.contains(&name) => first_type_argument(written).map(str::to_owned),
        _ => None,
    }
}

/// The first generic argument of a written path that is no lifetime.
fn first_type_argument(written: &str) -> Option<&str> {
    let arguments = written.strip_suffix('>')?.split_once('<')?.1;
    split_top_level(arguments)?
        .into_iter()
        .map(str::trim)
        .find(|argument| !argument.starts_with('\''))
}

/// The references in front of a written type, and the type without them.
pub(super) fn split_references(mut written: &str) -> (Vec<Reference>, &str) {
    let mut references = Vec::new();
    // Each step removes at least one byte of the bounded type text.
    loop {
        let trimmed = written.trim();
        let Some(rest) = trimmed.strip_prefix('&') else {
            return (references, trimmed);
        };
        let mut rest = rest.trim_start();
        if let Some(lifetime) = rest.strip_prefix('\'') {
            rest = lifetime.trim_start_matches(|character: char| {
                character.is_alphanumeric() || character == '_'
            });
        }
        let rest = rest.trim_start();
        let unique = rest
            .strip_prefix(RustKeyword::Mut.as_str())
            .filter(|after| after.is_empty() || after.starts_with(char::is_whitespace));
        references.push(if unique.is_some() {
            Reference::Unique
        } else {
            Reference::Shared
        });
        written = unique.unwrap_or(rest);
    }
}

/// Where a call writes the generic arguments of its owner type.
///
/// Reading the arguments costs a binding lookup or an implementation walk, so a call carries
/// only the place and reads it when several implementations offer the method.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ArgumentSite {
    /// A receiver value: `self`, or a binding whose written type names the owner.
    Receiver(ByteRange),
    /// The owner is `Self` of the innermost enclosing inherent implementation.
    Enclosing,
    /// A written owner path, followed by its arguments or a turbofish.
    Owner(ByteRange),
    /// No written arguments are known.
    Unknown,
}

/// The file and the position of a call, and the type it is written with.
pub(super) type CallPlace<'index, 'source> = (&'index File<'source>, u64, ArgumentSite);

impl ArgumentSite {
    /// The written type path at this site, in front of its generic arguments.
    fn owner_path(self, file: &File<'_>, position: u64, work: &mut Work) -> Option<ByteRange> {
        match self {
            Self::Receiver(receiver) => {
                let receiver = reference_operand(file, receiver);
                let name = file.text(receiver)?.trim();
                if RustKeyword::SelfValue.matches(name) {
                    return Self::Enclosing.owner_path(file, receiver.start, work);
                }
                let Binding::Found(binding) =
                    file.binding(name, receiver.start, is_value_binding, work)
                else {
                    return None;
                };
                let StaticBindingKind::RustReceiver { type_path } = binding.kind else {
                    return None;
                };
                if RustKeyword::SelfType.matches(file.text(type_path)?) {
                    return Self::Enclosing.owner_path(file, type_path.start, work);
                }
                Some(type_path)
            }
            Self::Enclosing => Some(super::enclosing_inherent_impl(file, position)?.type_path),
            Self::Owner(path) => Some(path),
            Self::Unknown => None,
        }
    }
}

/// The argument list immediately after a written type path, including a turbofish.
pub(super) fn arguments_after(
    file: &File<'_>,
    path: ByteRange,
    work: &mut Work,
) -> Option<ByteRange> {
    let written = file.text(path)?;
    let start = if let Some(open) = written.find('<') {
        path.start.checked_add(u64::try_from(open).ok()?)?
    } else {
        let after = file
            .document
            .source
            .get(usize::try_from(path.end).ok()?..)?;
        let trimmed = after.trim_start();
        let trimmed = trimmed.strip_prefix("::").unwrap_or(trimmed).trim_start();
        path.end
            .checked_add(u64::try_from(after.len() - trimmed.len()).ok()?)?
    };
    let text = file.document.source.get(usize::try_from(start).ok()?..)?;
    if !text.starts_with('<') {
        return None;
    }
    let end = super::generic_end(text, work)?;
    Some(ByteRange {
        start: start.checked_add(1)?,
        end: start.checked_add(u64::try_from(end).ok()?)?,
    })
}

pub(super) fn argument_ranges(file: &File<'_>, range: ByteRange) -> Option<Vec<ByteRange>> {
    let text = file.text(range)?;
    split_top_level(text)?
        .into_iter()
        .map(str::trim)
        .filter(|argument| !argument.starts_with('\''))
        .map(|argument| {
            let offset = text.as_bytes().subslice_range(argument.as_bytes())?;
            Some(ByteRange {
                start: range.start.checked_add(u64::try_from(offset.start).ok()?)?,
                end: range.start.checked_add(u64::try_from(offset.end).ok()?)?,
            })
        })
        .collect()
}

/// Delimited type arguments retain their recursive structure.
enum ArgumentPart {
    Token(ByteRange),
    Group(char, Vec<ByteRange>),
}

pub(super) fn subrange(file: &File<'_>, range: ByteRange, text: &str) -> Option<ByteRange> {
    let offset = file
        .text(range)?
        .as_bytes()
        .subslice_range(text.as_bytes())?;
    Some(ByteRange {
        start: range.start.checked_add(u64::try_from(offset.start).ok()?)?,
        end: range.start.checked_add(u64::try_from(offset.end).ok()?)?,
    })
}

fn argument_structure(
    file: &File<'_>,
    range: ByteRange,
    work: &mut Work,
) -> Option<Vec<ArgumentPart>> {
    let tokens = argument_tokens(file, range, work)?;
    let mut parts = Vec::new();
    let mut index = 0;
    while let Some(&token) = tokens.get(index) {
        let text = file.text(token)?;
        let close = match text {
            "<" => Some('>'),
            "(" => Some(')'),
            "[" => Some(']'),
            _ => None,
        };
        if let Some(close) = close {
            let open = text.chars().next()?;
            let mut nesting = 1usize;
            let mut end = index + 1;
            while let Some(&next) = tokens.get(end) {
                work.charge();
                let written = file.text(next)?;
                if written.starts_with(open) {
                    nesting += 1;
                }
                let arrow = close == '>' && end > 0 && file.text(tokens[end - 1]) == Some("-");
                if written.starts_with(close) && !arrow {
                    nesting -= 1;
                }
                if nesting == 0 {
                    break;
                }
                end += 1;
            }
            let last = *tokens.get(end)?;
            parts.push(ArgumentPart::Group(
                open,
                argument_ranges(
                    file,
                    ByteRange {
                        start: token.end,
                        end: last.start,
                    },
                )?,
            ));
            index = end + 1;
        } else {
            parts.push(ArgumentPart::Token(token));
            index += 1;
        }
    }
    Some(parts)
}

fn type_parameter(file: &File<'_>, range: ByteRange, work: &mut Work) -> bool {
    matches!(file.binding(file.text(range).unwrap_or_default(), range.start, is_type_binding, work),
        Binding::Found(binding) if binding.kind == StaticBindingKind::RustTypeParameter)
}

/// Paths and punctuation in an argument retain their authored byte ranges.
fn argument_tokens(file: &File<'_>, range: ByteRange, work: &mut Work) -> Option<Vec<ByteRange>> {
    let text = file.text(range)?;
    let mut tokens = Vec::new();
    let mut chars = text.char_indices().peekable();
    while let Some((start, character)) = chars.next() {
        work.charge();
        if character.is_whitespace() {
            continue;
        }
        let mut end = start + character.len_utf8();
        if character.is_alphanumeric() || character == '_' || character == '\'' {
            while let Some(&(offset, next)) = chars.peek() {
                if !(next.is_alphanumeric() || next == '_' || next == ':') {
                    break;
                }
                chars.next();
                end = offset + next.len_utf8();
            }
        }
        // Lifetime arguments have no bearing on the implementing type.
        if character == '\'' {
            continue;
        }
        tokens.push(ByteRange {
            start: range.start.checked_add(u64::try_from(start).ok()?)?,
            end: range.start.checked_add(u64::try_from(end).ok()?)?,
        });
    }
    Some(tokens)
}

#[cfg(test)]
mod written_type_tests {
    use super::bracketed;

    #[test]
    fn bracketed_types_split_an_array_length_only_at_depth_zero() {
        assert_eq!(bracketed("[u8]"), Some(("u8", None)));
        assert_eq!(
            bracketed("[[u8; 4]; 2]"),
            Some(("[u8; 4]; 2", Some("[u8; 4]")))
        );
        assert_eq!(
            bracketed("[fn(u8) -> [u8; 2]; 3]"),
            Some(("fn(u8) -> [u8; 2]; 3", Some("fn(u8) -> [u8; 2]")))
        );
        assert_eq!(
            bracketed("[(A, B); N]"),
            Some(("(A, B); N", Some("(A, B)")))
        );
        assert_eq!(bracketed("u8"), None);
        assert_eq!(bracketed("[u8)]"), None);
    }
}
