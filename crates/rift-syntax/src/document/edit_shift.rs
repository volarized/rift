//! The shift of one contiguous edit: how positions of an old source map into the new one.
//!
//! A body edit changes bytes inside one function body and leaves every row the Rust namespace
//! pass reads equal apart from its position. Those rows are, read from the accessors the pass
//! calls in `rift-analysis/src/analyzer/module/rust.rs` and `rust/**`: `symbols()`, `scope()`,
//! `macro_invocations()`, `rust_macro_invocation_ranges()`, and on `static_facts()`:
//! `rust_uses()`, `rust_macro_barriers()`, `rust_macro_definitions()`, `bindings()`,
//! `conditional_items()`, `inherent_impls()`, `rust_mutable_locals()`,
//! `rust_crate_prelude()` and `rust_file_prelude()`; with `has_errors()`,
//! `left_out_declaration_count()` and `syntax_limits()`.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use super::module_edit::words;
use super::{
    ByteRange, MacroInvocation, RustModulePath, Scope, ScopeRange, SyntaxExportBinding,
    SyntaxFacts, SyntaxSymbol,
};
use crate::rust::{RustSymbolKind, is_same_outside_body};
use crate::static_analysis::{BodyShift, text_at};
use crate::{EcmaScriptNodeKind, EcmaScriptSymbolKind, EcmaScriptWellKnownName, StaticBindingKind};
use rift_protocol::language::ShippedLanguage;

/// One contiguous byte change between an old and a new source of one path.
///
/// `prefix` and `suffix` are the lengths of the common prefix and suffix of the two sources,
/// which never overlap. An old position at or before the prefix keeps its place; one at or
/// after the suffix moves by the length difference; any other lies inside the edit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EditShift {
    prefix: u64,
    suffix: u64,
    old_len: u64,
    new_len: u64,
    inserted: Inserted,
}

/// How text that is only inserted belongs to a range that starts or ends right there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Inserted {
    /// It begins the range that starts there: `println!()` becomes `eprintln!()`. A range
    /// that ends there ends before it.
    JoinsStart,
    /// It stands before the range that starts there: `format!()` becomes `&format!()`.
    BeforeStart,
    /// It ends the range that ends there: a statement gets its `;`.
    JoinsEnd,
}

/// An edit inside one function body of an ECMAScript file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EcmaScriptBodyEdit {
    /// How positions of the old source map into the new one.
    pub shift: EditShift,
    /// The qualified names of the functions that give another result: instances of other
    /// classes, or a value where there was none. It concerns the files that read a member of
    /// such a result.
    pub results: BTreeSet<Box<str>>,
}

/// Where an old range lands in the new source.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mapped {
    /// Both ends lie outside the edit: the range in the new source.
    Moved(ByteRange),
    /// An end lies inside the edit.
    Touched,
}

impl Mapped {
    /// The moved range, or `None` for a touched one.
    #[must_use]
    pub const fn range(self) -> Option<ByteRange> {
        match self {
            Self::Moved(range) => Some(range),
            Self::Touched => None,
        }
    }
}

/// Compare long equal runs as slices. Only the block containing the first
/// difference needs a byte-by-byte search.
fn common(old: &[u8], new: &[u8], backwards: bool) -> usize {
    const BLOCK: usize = 4096;
    let length = old.len().min(new.len());
    let mut matched = 0;
    while matched < length {
        let end = (matched + BLOCK).min(length);
        let range = |len| {
            if backwards {
                len - end..len - matched
            } else {
                matched..end
            }
        };
        let left = &old[range(old.len())];
        let right = &new[range(new.len())];
        if left != right {
            let mut pairs = left.iter().zip(right);
            let mismatch = if backwards {
                pairs.rev().position(|(a, b)| a != b)
            } else {
                pairs.position(|(a, b)| a != b)
            };
            return matched + mismatch.unwrap_or_default();
        }
        matched = end;
    }
    length
}

impl EditShift {
    /// Compares the two held sources byte by byte. `None` when they are equal or a length
    /// does not fit a position.
    #[must_use]
    pub fn between(old: &str, new: &str) -> Option<Self> {
        if old == new {
            return None;
        }
        let (old_bytes, new_bytes) = (old.as_bytes(), new.as_bytes());
        let prefix = common(old_bytes, new_bytes, false);
        let suffix = common(&old_bytes[prefix..], &new_bytes[prefix..], true);
        Some(Self {
            prefix: u64::try_from(prefix).ok()?,
            suffix: u64::try_from(suffix).ok()?,
            old_len: u64::try_from(old.len()).ok()?,
            new_len: u64::try_from(new.len()).ok()?,
            inserted: Inserted::JoinsStart,
        })
    }

    /// Every place at which the change is worth a compare. Text that is only inserted or only
    /// removed can stand at several: `log();` before `let x` shares the `l` with it. The
    /// first is the end of a line where there is one, then come the last and the first place.
    pub(super) fn alignments(old: &str, new: &str) -> Vec<Self> {
        let Some(last) = Self::between(old, new) else {
            return Vec::new();
        };
        let shorter = if old.len() < new.len() { old } else { new };
        let (Ok(length), Ok(prefix)) = (u64::try_from(shorter.len()), usize::try_from(last.prefix))
        else {
            return Vec::new();
        };
        if last.prefix + last.suffix < length {
            return vec![last];
        }
        let common = common(old.as_bytes(), new.as_bytes(), true);
        let first = shorter.len() - common;
        let mut line = shorter.as_bytes()[first..prefix].iter();
        let line = line.position(|byte| *byte == b'\n').map(|at| first + at);
        let mut places = line.into_iter().collect::<Vec<_>>();
        for place in [prefix, first] {
            if !places.contains(&place) {
                places.push(place);
            }
        }
        places
            .into_iter()
            .filter_map(|place| {
                let prefix = u64::try_from(place).ok()?;
                Some(Self {
                    prefix,
                    suffix: length - prefix,
                    ..last
                })
            })
            .collect()
    }

    /// The same change, described as an edit of the whole lines or statements it lies in.
    fn of_statements(self, old: &str) -> Option<Self> {
        let is_between = |byte: &&u8| !matches!(byte, b'\n' | b';' | b'{' | b'}');
        let edited = self.old_inside();
        let old = old.as_bytes();
        let before = old.get(..usize::try_from(edited.start).ok()?)?;
        let behind = old.get(usize::try_from(edited.end).ok()?..)?;
        let start = before.iter().rev().take_while(is_between).count();
        let end = behind.iter().take_while(is_between).count();
        let end = end + usize::from(behind.get(end) == Some(&b';'));
        Some(Self {
            prefix: self.prefix - u64::try_from(start).ok()?,
            suffix: self.suffix - u64::try_from(end).ok()?,
            ..self
        })
    }

    /// Whether `agrees` holds for this shift under one reading of the text inserted right at
    /// an end of a row. The rows on both sides are known, so the one that agrees is right.
    pub(crate) fn reads(self, agrees: impl Fn(Self) -> bool) -> bool {
        [
            Inserted::JoinsStart,
            Inserted::BeforeStart,
            Inserted::JoinsEnd,
        ]
        .into_iter()
        .any(|inserted| agrees(Self { inserted, ..self }))
    }

    /// Length of the common prefix.
    #[must_use]
    pub const fn prefix(self) -> u64 {
        self.prefix
    }

    /// Length of the common suffix.
    #[must_use]
    pub const fn suffix(self) -> u64 {
        self.suffix
    }

    /// New length minus old length.
    #[must_use]
    pub fn delta(self) -> i128 {
        i128::from(self.new_len) - i128::from(self.old_len)
    }

    /// The changed region of the old source.
    #[must_use]
    pub const fn old_inside(self) -> ByteRange {
        ByteRange {
            start: self.prefix,
            end: self.old_len - self.suffix,
        }
    }

    /// The changed region of the new source.
    #[must_use]
    pub const fn new_inside(self) -> ByteRange {
        ByteRange {
            start: self.prefix,
            end: self.new_len - self.suffix,
        }
    }

    /// The new place of an old position, or `None` when it lies inside the edit.
    #[must_use]
    pub fn position(self, position: u64) -> Option<u64> {
        let old_end = self.old_len - self.suffix;
        if position <= self.prefix {
            Some(position)
        } else if position >= old_end {
            (position - old_end).checked_add(self.new_len - self.suffix)
        } else {
            None
        }
    }

    /// Maps both ends of an old range.
    #[must_use]
    pub fn map(self, range: ByteRange) -> Mapped {
        self.range(range).map_or(Mapped::Touched, Mapped::Moved)
    }

    /// Whether `old` lies at `new` after the edit, under one reading of text inserted right
    /// at an end of it.
    #[must_use]
    pub fn moves(self, old: ByteRange, new: ByteRange) -> bool {
        self.reads(|shift| shift.range(old) == Some(new))
    }

    /// Maps a scope row. The file scope carries no range and maps to itself.
    #[must_use]
    pub fn scope(self, scope: ScopeRange) -> Option<ScopeRange> {
        match scope {
            ScopeRange::File => Some(ScopeRange::File),
            ScopeRange::Inner(range) => self.range(range).map(ScopeRange::Inner),
        }
    }

    pub(crate) fn range(self, range: ByteRange) -> Option<ByteRange> {
        let old_end = self.old_len - self.suffix;
        let inserted_at = |position: u64| {
            self.prefix == old_end && position == old_end && range.start < range.end
        };
        let behind = self.new_len - self.suffix;
        let start = if self.inserted == Inserted::BeforeStart && inserted_at(range.start) {
            behind
        } else {
            self.position(range.start)?
        };
        let end = if self.inserted == Inserted::JoinsEnd && inserted_at(range.end) {
            behind
        } else {
            self.position(range.end)?
        };
        Some(ByteRange { start, end })
    }

    /// Maps a range whose text is read, such as a name or a path, to where the same text
    /// lies now: `None` also when the edit lies between its ends. A range that starts where
    /// text was inserted moves behind it, while [`Self::position`] leaves its start.
    pub(crate) fn text(self, range: ByteRange) -> Option<ByteRange> {
        if range.end <= self.prefix {
            return Some(range);
        }
        let old_end = self.old_len - self.suffix;
        let behind = |position: u64| {
            let distance = position.checked_sub(old_end)?;
            distance.checked_add(self.new_len - self.suffix)
        };
        Some(ByteRange {
            start: behind(range.start)?,
            end: behind(range.end)?,
        })
    }

    /// Maps an optional range: `Some(None)` for an absent one, `None` when touched.
    ///
    /// The three states are the point: the outer `None` propagates a touched range with `?`,
    /// the inner one keeps an absent field absent.
    #[allow(clippy::option_option)]
    pub(crate) fn optional(self, range: Option<ByteRange>) -> Option<Option<ByteRange>> {
        range.map_or(Some(None), |range| self.range(range).map(Some))
    }

    fn ranges(self, old: &[ByteRange], new: &[ByteRange]) -> bool {
        old.len() == new.len()
            && old
                .iter()
                .zip(new)
                .all(|(old, new)| self.reads(|shift| shift.range(*old) == Some(*new)))
    }

    fn symbol(self, old: &SyntaxSymbol, new: &SyntaxSymbol) -> bool {
        let SyntaxSymbol {
            name,
            qualified_name,
            declaration_ordinal,
            container,
            range,
            item_range,
            name_range,
            body_range,
            attributes,
        } = old;
        let crate::SyntaxAttributes {
            kind,
            syntax_element_kind,
            kinds,
            visibility,
            signatures,
            documentation,
            documentation_ranges,
            module_path,
            python_overload,
            rust_structural_impl,
            ecmascript_implicit_export,
        } = attributes.as_ref();
        *name == new.name
            && *qualified_name == new.qualified_name
            && *declaration_ordinal == new.declaration_ordinal
            && *container == new.container
            && *kind == new.kind
            && *syntax_element_kind == new.syntax_element_kind
            && *kinds == new.kinds
            && *visibility == new.visibility
            && self.range(*range) == Some(new.range)
            && self.range(*item_range) == Some(new.item_range)
            && self.optional(*name_range) == Some(new.name_range)
            && self.optional(*body_range) == Some(new.body_range)
            && *signatures == new.signatures
            && *documentation == new.documentation
            && self.ranges(documentation_ranges, &new.documentation_ranges)
            && self.module_path(module_path.as_ref(), new.module_path.as_ref())
            && *python_overload == new.python_overload
            && *rust_structural_impl == new.rust_structural_impl
            && *ecmascript_implicit_export == new.ecmascript_implicit_export
    }

    /// Whether the path attributes of a module have the same text at the place it moved to.
    fn module_path(self, old: Option<&RustModulePath>, new: Option<&RustModulePath>) -> bool {
        match (old, new) {
            (
                Some(RustModulePath::Literal { path, range }),
                Some(RustModulePath::Literal {
                    path: new_path,
                    range: new_range,
                }),
            ) => path == new_path && self.text(*range) == Some(*new_range),
            (
                Some(RustModulePath::Conditional { attributes }),
                Some(RustModulePath::Conditional {
                    attributes: new_attributes,
                }),
            ) => rows(
                Some(attributes.as_slice()),
                Some(new_attributes.as_slice()),
                |old, new| self.text(*old) == Some(*new),
            ),
            _ => old == new,
        }
    }

    fn invocation(self, old: &MacroInvocation, new: &MacroInvocation) -> bool {
        let (range, modules, direct) = old;
        self.range(*range) == Some(new.0)
            && self.ranges(modules, &new.1)
            && rows(direct.as_deref(), new.2.as_deref(), |old, new| {
                self.range(*old) == Some(*new)
            })
    }

    fn scope_row(self, old: &Scope, new: &Scope) -> bool {
        let (scope, children) = old;
        self.scope(*scope) == Some(new.0)
            && rows(children.as_deref(), new.1.as_deref(), |old, new| {
                self.range(*old) == Some(*new)
            })
    }

    /// The function, old and new, whose body strictly encloses the changed region in both
    /// sources and moves its end by the length difference. Functions pair by index among the
    /// symbols that are not local bindings, as an added local shifts the rest.
    fn edited_body(
        self,
        old: &[SyntaxSymbol],
        new: &[SyntaxSymbol],
    ) -> Option<(EditedFunction, EditedFunction)> {
        let (old_inside, new_inside) = (self.old_inside(), self.new_inside());
        let encloses =
            |body: ByteRange, inside: ByteRange| body.start < inside.start && inside.end < body.end;
        declared(old).zip(declared(new)).find_map(|(old, new)| {
            if !RustSymbolKind::Function.matches(old.kind)
                || !RustSymbolKind::Function.matches(new.kind)
            {
                return None;
            }
            let (old, new) = (EditedFunction::of(old)?, EditedFunction::of(new)?);
            (encloses(old.body, old_inside)
                && encloses(new.body, new_inside)
                && old.body.start == new.body.start
                && self.range(old.body) == Some(new.body))
            .then_some((old, new))
        })
    }
}

/// What an edit leaves of the declarations of a file, for a reader that knows which of them
/// it read. Of a Python file it lists names, each as a declaration with ordinal 0
/// (`SyntaxFacts::python_name_edit`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeclarationEdit {
    shift: EditShift,
    /// The earlier declarations that are gone or have another text now, by qualified name
    /// and ordinal, in order.
    touched: Vec<(String, usize)>,
    /// See [`Self::keeps_bindings`].
    bindings: bool,
}

impl DeclarationEdit {
    /// The edit of a file whose readers list every name they look up there, so that nothing
    /// is said of its bindings. `touched` is in ascending order.
    pub(super) const fn new(shift: EditShift, touched: Vec<(String, usize)>) -> Self {
        Self {
            shift,
            touched,
            bindings: false,
        }
    }

    pub(super) const fn touched_count(&self) -> usize {
        self.touched.len()
    }

    /// The shift of every declaration that is not touched.
    #[must_use]
    pub const fn shift(&self) -> EditShift {
        self.shift
    }

    /// Whether the earlier declaration with this qualified name and ordinal is touched.
    #[must_use]
    pub fn touches(&self, qualified_name: &str, ordinal: usize) -> bool {
        self.touched
            .binary_search_by(|(name, at)| (name.as_str(), *at).cmp(&(qualified_name, ordinal)))
            .is_ok()
    }

    /// Whether a type path written outside the edit of a Rust file finds the `use` items and
    /// the other bindings of the file it found before. What its names stand for elsewhere can
    /// differ.
    #[must_use]
    pub const fn keeps_bindings(&self) -> bool {
        self.bindings
    }
}

/// The items that hold other items and lie on both sides of an end of the edit, each with
/// its text up to the first of them: the header, and what stands before that item.
///
/// A declaration that is not touched lies outside the edit, and so does part of every item
/// around it. The items inside the edit can be all of a file; those over one of its ends
/// are no more than twice as many as items lie in each other.
struct Containers<'source>(Vec<(ByteRange, &'source str)>);

impl<'source> Containers<'source> {
    fn around(facts: &SyntaxFacts, source: &'source str, inside: ByteRange) -> Option<Self> {
        let items = || {
            // Such a symbol is the type a header names.
            let of_header = |symbol: &&SyntaxSymbol| RustSymbolKind::Impl.matches(symbol.kind);
            // The synthetic crate root spans the file. Text before its first item
            // can be a file comment and is not a header of every declaration.
            declared(&facts.symbols)
                .filter(move |symbol| !of_header(symbol) && !symbol.is_rust_library_root())
        };
        let bodies = items().filter(|symbol| symbol.body_range.is_some());
        let bodies = bodies.map(|symbol| symbol.item_range);
        let implementations = facts.static_facts.iter();
        let implementations = implementations.flat_map(crate::StaticFacts::inherent_impls);
        let ranges = bodies
            .chain(implementations.map(|implementation| implementation.range))
            .filter(|range| range.start <= inside.end && inside.start <= range.end)
            .filter(|range| range.start < inside.start || inside.end < range.end)
            .map(|range| (range.start, range.end))
            .collect::<BTreeSet<_>>();
        let headers = ranges.into_iter().map(|(start, end)| {
            let range = ByteRange { start, end };
            let held = items().map(|symbol| symbol.item_range);
            let held = held.filter(|item| *item != range && range.encloses(*item));
            let first = held.map(|item| item.start).min().unwrap_or(end);
            let (from, to) = (usize::try_from(start).ok()?, usize::try_from(first).ok()?);
            Some((range, source.get(from..to)?))
        });
        headers.collect::<Option<Vec<_>>>().map(Self)
    }

    /// The headers over the item at `item`, from the outermost.
    fn over(&self, item: ByteRange) -> impl Iterator<Item = &'source str> + '_ {
        let around = self.0.iter();
        around
            .filter(move |(range, _)| *range != item && range.encloses(item))
            .map(|(_, header)| *header)
    }
}

/// Equal presence, equal lengths, and each old row matching the new row at its index.
fn rows<T>(old: Option<&[T]>, new: Option<&[T]>, row: impl Fn(&T, &T) -> bool) -> bool {
    match (old, new) {
        (Some(old), Some(new)) => {
            old.len() == new.len() && old.iter().zip(new).all(|(old, new)| row(old, new))
        }
        (None, None) => true,
        _ => false,
    }
}

/// The symbols that are not local bindings.
fn declared(symbols: &[SyntaxSymbol]) -> impl Iterator<Item = &SyntaxSymbol> {
    symbols
        .iter()
        .filter(|symbol| !symbol.is_rust_local_binding())
}

/// The item and the body of the function that holds an edit.
#[derive(Clone, Copy)]
struct EditedFunction {
    item: ByteRange,
    body: ByteRange,
}

impl EditedFunction {
    fn of(symbol: &SyntaxSymbol) -> Option<Self> {
        Some(Self {
            item: symbol.item_range,
            body: symbol.body_range?,
        })
    }

    /// Whether `symbol` is a local binding of the body, or a value parameter other than the
    /// receiver. A macro call in the body can take the parameters from the symbols
    /// (`local_bindings::prepare`), and its removal gives them back.
    fn binds(self, symbol: &SyntaxSymbol) -> bool {
        let within =
            |outer: ByteRange| outer.encloses(symbol.range) && outer.encloses(symbol.item_range);
        let parameter = symbol.is_rust_parameter_binding() && !symbol.is_rust_receiver_binding();
        symbol.is_rust_local_binding() && (within(self.body) || (parameter && within(self.item)))
    }
}

/// The symbols but the local bindings of the edited function.
fn outside(
    symbols: &[SyntaxSymbol],
    edited: EditedFunction,
) -> impl Iterator<Item = &SyntaxSymbol> {
    symbols.iter().filter(move |symbol| !edited.binds(symbol))
}

/// The macro calls of `facts` at `ranges` outside `body`, and whether one of all of them
/// stands elsewhere than at crate level. Such a call can hide a module from the library walk
/// (`module_traversal_is_closed`).
fn calls_outside(
    facts: &SyntaxFacts,
    ranges: &[ByteRange],
    body: ByteRange,
) -> (Vec<ByteRange>, bool) {
    let items = facts.macro_invocations().unwrap_or_default();
    let items = items.iter().map(|(range, _, _)| *range);
    let items = items.collect::<BTreeSet<_>>();
    let nested = ranges.iter().any(|range| !items.contains(range));
    let outside = ranges.iter().filter(|range| !body.encloses(**range));
    (outside.copied().collect(), nested)
}

impl SyntaxFacts {
    /// The shift from `old_source` to `new_source` when the change is a body edit: one function
    /// body encloses the whole change in both Rust sources, and every row the Rust namespace
    /// pass reads moves through the shift onto the row at the same index of `new`. `None` is a
    /// miss: the caller treats the file as changed.
    ///
    /// Either both parses are free of errors, or both have one and hold the same elements
    /// outside the edited body, each in the same relation to the errors: a declaration that
    /// was broken still is, and no other one became so. The edited body holds no error, since
    /// an implementation in it can state a method for other files. For this a file with one is
    /// parsed again in both versions, after all rows were found to agree.
    ///
    /// The paths and the visibility of the `use` items, the crate names of the `extern crate`
    /// items, the paths of the implementation headers, the configuration attributes and the
    /// names of the bindings keep their text as well, so an item in the edited body that
    /// names something else now is a miss.
    ///
    /// Local binding declarations, their `let` binding rows (`Shadow`, `RustValue`) and the
    /// mutable locals that lie inside the edited body are left out of that compare on both
    /// sides, so a `let` or a `let mut` may be added or removed: the namespace pass anchors a
    /// local only for a package release (`file_anchors`), reads crate-level symbols only for
    /// its macro and module events, and reads a binding row only by kind (`RustUse`,
    /// `RustExternCrate`, `RustTypeParameter`) or when it is named `std` (`Scope::new` in
    /// `rust/macros.rs`), which still refuses.
    /// Text that is only inserted or only removed can stand at several places, and right at an
    /// end of a row it can belong to the row or stand beside it. The compare tries each of
    /// these places and both readings, so a line may be added next to a macro call or an item
    /// in the body.
    ///
    /// So are the macro calls inside the edited body, with the value parameters of the
    /// function, which a call can take from the symbols: the pass reads no function body, and
    /// what a call can add to a block is in no scope outside it. Only the first call of a file
    /// inside an item and the removal of the last one refuse, as `module_traversal_is_closed`
    /// asks whether the file has any: such a call opens the library walk.
    ///
    /// The body of a function inside a crate-level macro call refuses: the macro receives it
    /// as tokens, and the namespace pass reads them (`Tokens::item_tokens` in
    /// `rust/macros/scope.rs`).
    ///
    /// These facts must come from `old_source` and `new` from `new_source`; the sources are
    /// compared byte by byte, with no digest.
    ///
    /// The macro invocation ranges are compared last, so a miss on the held rows costs no
    /// parse. Facts not built by a Rust parse (restored from storage) parse their source once
    /// on that compare and keep the answer. A source pair with no `!` skips it: the namespace
    /// pass reads the ranges only of a source holding one (`module_traversal_is_closed`,
    /// `if !file.source.contains('!') { return true; }`).
    #[must_use]
    pub fn body_edit(&self, old_source: &str, new: &Self, new_source: &str) -> Option<EditShift> {
        let limits = self.syntax_limits?;
        if ShippedLanguage::of(&self.language) != Some(ShippedLanguage::Rust)
            || new.language != self.language
            || self.has_errors != new.has_errors
            || new.syntax_limits != Some(limits)
            || self.left_out_declarations != new.left_out_declarations
        {
            return None;
        }
        EditShift::alignments(old_source, new_source)
            .into_iter()
            .find(|&shift| {
                self.keeps_rust_rows(old_source, new, new_source, shift, limits) == Some(true)
            })
    }

    /// The answer of `compare`, which asks [`Self::body_edit`] of `before` with these facts as
    /// the new ones. It is kept for the next caller that comes with the same `before`, so the
    /// steps that each ask it of one edit share one compare.
    #[must_use]
    pub fn body_edit_from(
        &self,
        before: &Arc<Self>,
        compare: impl FnOnce() -> Option<EditShift>,
    ) -> Option<EditShift> {
        self.kept_body_edit.answer(before, compare)
    }

    /// The declarations an edit from `old_source` to `new_source` touches, for a Rust file
    /// both parses read without an error. Every other declaration has the text it had, the
    /// same names, signature and visibility, and lies in items whose headers are as they
    /// were. `None` when that is not known of any declaration, and for equal sources.
    ///
    /// A declaration around the edit is touched, one beside it is not. Where the inserted
    /// text can stand at several places, the reading that touches the fewest declarations is
    /// taken: each of them is right.
    #[must_use]
    pub fn declaration_edit(
        &self,
        old_source: &str,
        new: &Self,
        new_source: &str,
    ) -> Option<DeclarationEdit> {
        let limits = self.syntax_limits?;
        let (old_facts, new_facts) = (self.static_facts.as_ref()?, new.static_facts.as_ref()?);
        if ShippedLanguage::of(&self.language) != Some(ShippedLanguage::Rust)
            || new.language != self.language
            || self.has_errors
            || new.has_errors
            || new.syntax_limits != Some(limits)
            || self.left_out_declarations != new.left_out_declarations
            // Which macros and attributes the names of the file stand for.
            || old_facts.rust_crate_prelude() != new_facts.rust_crate_prelude()
            // A file-local macro import changes the meaning of an existing
            // declaration only where a prelude macro can expand. Readers of
            // another module in the same file can keep their declarations.
            || (old_facts.rust_file_prelude() != new_facts.rust_file_prelude()
                && [old_facts, new_facts].iter().any(|facts| {
                    !facts.rust_textual_macro_calls().is_empty()
                        || !facts.rust_root_macro_calls().is_empty()
                        || facts.rust_macro_barriers().iter().any(|barrier| {
                            barrier.prelude != crate::RustPreludeMacros::NONE
                        })
                }))
        {
            return None;
        }
        EditShift::alignments(old_source, new_source)
            .into_iter()
            .filter_map(|shift| {
                let touched = self.touched_declarations(old_source, new, new_source, shift)?;
                let bindings = old_facts.rust_type_names_shift(new_facts, shift);
                Some(DeclarationEdit {
                    shift,
                    touched,
                    bindings,
                })
            })
            .min_by_key(|edit| (edit.touched.len(), !edit.bindings))
    }

    fn touched_declarations(
        &self,
        old_source: &str,
        new: &Self,
        new_source: &str,
        shift: EditShift,
    ) -> Option<Vec<(String, usize)>> {
        type Named<'a> = BTreeMap<(&'a str, usize), Vec<&'a SyntaxSymbol>>;
        fn named(symbols: &[SyntaxSymbol]) -> Named<'_> {
            let mut named = Named::new();
            for symbol in declared(symbols) {
                let key = (symbol.qualified_name.as_str(), symbol.declaration_ordinal);
                named.entry(key).or_default().push(symbol);
            }
            named
        }
        let before = Containers::around(self, old_source, shift.old_inside())?;
        let now = Containers::around(new, new_source, shift.new_inside())?;
        let present = named(&new.symbols);
        let is_kept = |old: &SyntaxSymbol, new: &SyntaxSymbol| {
            shift.text(old.item_range) == Some(new.item_range)
                && shift.reads(|shift| shift.symbol(old, new))
                && before.over(old.item_range).eq(now.over(new.item_range))
        };
        let touched = named(&self.symbols).into_iter().filter(|(key, old)| {
            !present.get(key).is_some_and(|new| {
                let mut pairs = old.iter().copied().zip(new.iter().copied());
                old.len() == new.len() && pairs.all(|(old, new)| is_kept(old, new))
            })
        });
        Some(
            touched
                .map(|((name, ordinal), _)| (name.to_owned(), ordinal))
                .collect(),
        )
    }

    /// Whether every row the Rust namespace pass reads moves through `shift` onto the row at
    /// the same index of `new`; `None` when no function body outside a crate-level macro call
    /// holds the change.
    fn keeps_rust_rows(
        &self,
        old_source: &str,
        new: &Self,
        new_source: &str,
        shift: EditShift,
        limits: crate::SyntaxLimits,
    ) -> Option<bool> {
        let (old_function, new_function) = shift.edited_body(&self.symbols, &new.symbols)?;
        let (old_body, new_body) = (old_function.body, new_function.body);
        let mut calls = self.macro_invocations().into_iter().flatten();
        if calls.any(|(call, _, _)| call.encloses(old_body)) {
            return None;
        }
        let symbols = || {
            let old = outside(&self.symbols, old_function).collect::<Vec<_>>();
            let new = outside(&new.symbols, new_function).collect::<Vec<_>>();
            old.len() == new.len()
                && old
                    .iter()
                    .zip(&new)
                    .all(|(old, new)| shift.reads(|shift| shift.symbol(old, new)))
        };
        let static_rows = || match (&self.static_facts, &new.static_facts) {
            (Some(old), Some(new)) => old.rust_namespace_rows_shift(
                new,
                shift,
                (old_source, old_body),
                (new_source, new_body),
            ),
            (None, None) => true,
            _ => false,
        };
        let invocation_ranges = || {
            if !old_source.contains('!') && !new_source.contains('!') {
                return true;
            }
            let ranges_max = limits.syntax_elements_max();
            let old_ranges = self.rust_macro_invocation_ranges(old_source, ranges_max);
            let new_ranges = new.rust_macro_invocation_ranges(new_source, ranges_max);
            old_ranges.zip(new_ranges).is_some_and(|(old, now)| {
                let (old, old_nested) = calls_outside(self, &old, old_body);
                let (now, now_nested) = calls_outside(new, &now, new_body);
                old_nested == now_nested && shift.ranges(&old, &now)
            })
        };
        Some(
            symbols()
                && rows(self.scope(), new.scope(), |old, new| {
                    shift.reads(|shift| shift.scope_row(old, new))
                })
                && rows(
                    self.macro_invocations(),
                    new.macro_invocations(),
                    |old, new| shift.invocation(old, new),
                )
                && static_rows()
                && invocation_ranges()
                && (!self.has_errors
                    || is_same_outside_body(
                        (old_source, old_body),
                        (new_source, new_body),
                        shift,
                        limits,
                    )),
        )
    }
}

impl SyntaxFacts {
    /// The edit from `old_source` to `new_source` when an ECMAScript file differs inside one
    /// function body, and other files read nothing of it but the results it lists: every declaration, export, written
    /// type, returned literal and member write is there again at the place the edit moves it
    /// to. Such an edit moves the declarations behind it and changes nothing else for the
    /// files that import this one. `None` is a miss: the caller treats the file as changed.
    /// A reader of the syntax tree of this file is no such file: it reads every change.
    ///
    /// A local name that comes or goes is no change: a local of `f` has the qualified name
    /// `f.x` and is no property of `f`, so a file that asks for `f.x` gets a member and not the
    /// local. An assignment counts as a change, for it can write a member.
    ///
    /// These facts must come from `old_source` and `new` from `new_source`; the sources are
    /// compared byte by byte, with no digest.
    #[must_use]
    pub fn ecmascript_body_edit(
        &self,
        old_source: &str,
        new: &Self,
        new_source: &str,
    ) -> Option<EcmaScriptBodyEdit> {
        let language = ShippedLanguage::of(&self.language);
        if !language.is_some_and(ShippedLanguage::is_ecmascript)
            || new.language != self.language
            || self.has_errors
            || new.has_errors
            || self.syntax_limits.is_none()
            || new.syntax_limits != self.syntax_limits
            || self.left_out_declarations != 0
            || new.left_out_declarations != 0
        {
            return None;
        }
        let mut shifts = EditShift::alignments(old_source, new_source);
        let whole = shifts
            .last()
            .and_then(|shift| shift.of_statements(old_source));
        shifts.extend(whole.filter(|whole| !shifts.contains(whole)));
        shifts.into_iter().find_map(|shift| {
            let results = self.results_beside_body(new, shift, (old_source, new_source))?;
            Some(EcmaScriptBodyEdit { shift, results })
        })
    }

    /// The functions whose results differ, when `new` states all else that other files read
    /// of these facts at the places `shift` moves it to; `None` when it does not, or when no
    /// function body holds the change.
    fn results_beside_body(
        &self,
        new: &Self,
        shift: EditShift,
        (old_source, new_source): (&str, &str),
    ) -> Option<BTreeSet<Box<str>>> {
        let (facts, now) = self.static_facts.as_ref().zip(new.static_facts.as_ref())?;
        let bodies = self
            .symbols
            .iter()
            .filter(|symbol| {
                matches!(
                    EcmaScriptSymbolKind::parse(symbol.kind),
                    Some(EcmaScriptSymbolKind::Function | EcmaScriptSymbolKind::Method)
                )
            })
            .filter_map(|symbol| symbol.body_range);
        let functions = bodies.chain(facts.function_value_ranges());
        let gone = self.locals_in(shift.old_inside(), old_source)?;
        let came = new.locals_in(shift.new_inside(), new_source)?;
        let sources = (old_source, new_source);
        let edit = BodyShift::within(shift, functions, sources, (&gone, &came))?;
        let exports = match (&self.export_bindings, &new.export_bindings) {
            (Some(old), Some(new)) => edit.rows(old, new, exported),
            (None, None) => true,
            _ => false,
        };
        let classes = self
            .symbols
            .iter()
            .filter(|symbol| EcmaScriptSymbolKind::Class.matches(symbol.kind))
            .filter_map(|symbol| symbol.body_range)
            .collect::<BTreeSet<_>>();
        let receivers = facts.written_receivers(old_source);
        let agrees = exports
            && edit.rows_beside(
                (&self.symbols, &new.symbols),
                |locals, symbol| locals.holds(symbol.item_range),
                |edit, old, new| declares_alike(edit, old, new, (old_source, &receivers)),
            )
            && facts.agrees_outside_body(now, edit, &classes);
        if !agrees {
            return None;
        }
        let changed = facts.changed_results(now, edit);
        if changed.is_empty() {
            return Some(BTreeSet::new());
        }
        let functions = self.symbols.iter().filter(|symbol| {
            let name = symbol.name_range;
            name.is_some_and(|name| changed.contains(&name))
        });
        Some(
            functions
                .map(|symbol| symbol.qualified_name.as_str().into())
                .collect(),
        )
    }

    /// The declarations of the local names an edit of a function body writes: the variables
    /// and functions that lie whole in `edited`. `None` when another file could see one.
    ///
    /// A file that asks for `f.x` gets a member assigned to `f` (`f.x = value`) or declared in
    /// a namespace. A variable or function under that name answers it nowhere, as long as
    /// what holds it is a function and the name is not taken twice. Names in the body lead
    /// to a local by its scope, so none of the text that stays may write it.
    fn locals_in(&self, edited: ByteRange, source: &str) -> Option<Vec<ByteRange>> {
        let facts = self.static_facts.as_ref()?;
        let locals = self.symbols.iter().filter(|symbol| {
            matches!(
                EcmaScriptSymbolKind::parse(symbol.kind),
                Some(EcmaScriptSymbolKind::Variable | EcmaScriptSymbolKind::Function)
            ) && symbol.syntax_element_kind
                != Some(EcmaScriptNodeKind::AssignmentExpression.as_str())
                && edited.encloses(symbol.item_range)
                && edited.encloses(symbol.range)
        });
        let locals = locals.map(|symbol| symbol.item_range).collect::<Vec<_>>();
        if locals.is_empty() {
            return Some(locals);
        }
        let is_written = |range: ByteRange| locals.iter().any(|local| local.encloses(range));
        let (written, others): (Vec<_>, Vec<_>) = self
            .symbols
            .iter()
            .partition(|symbol| is_written(symbol.item_range));
        let names = written.iter().map(|symbol| symbol.qualified_name.as_str());
        let names = names.collect::<BTreeSet<_>>();
        let mut holders = BTreeMap::<&str, bool>::new();
        for symbol in others {
            let hides = hides_locals(symbol, source);
            holders
                .entry(symbol.qualified_name.as_str())
                .and_modify(|all| *all &= hides)
                .or_insert(hides);
        }
        let is_hidden = |symbol: &&SyntaxSymbol| {
            let container = symbol.container.as_deref();
            !holders.contains_key(symbol.qualified_name.as_str())
                && container.is_some_and(|container| {
                    let hides = holders.get(container).copied();
                    hides.unwrap_or_else(|| names.contains(container))
                })
        };
        if !written.iter().all(is_hidden) {
            return None;
        }
        // The locals with a use outside the edit in reach, and the source they reach.
        let mut bound = BTreeSet::new();
        let mut reach = edited;
        for binding in facts.bindings() {
            let is_import = !matches!(
                binding.kind,
                StaticBindingKind::Local
                    | StaticBindingKind::Shadow
                    | StaticBindingKind::JavaScriptClassValue { .. }
                    | StaticBindingKind::JavaScriptInstance { .. }
                    | StaticBindingKind::JavaScriptConstInstance { .. }
            );
            if !is_written(binding.name) {
                continue;
            }
            let name = text_at(source, binding.name)?;
            // Whether `Symbol` is the global one is asked of all names in the file.
            if is_import || EcmaScriptWellKnownName::Symbol.matches(name) {
                return None;
            }
            if !edited.encloses(binding.scope) {
                bound.insert(name);
                reach.start = reach.start.min(binding.scope.start);
                reach.end = reach.end.max(binding.scope.end);
            }
        }
        let before = text_at(
            source,
            ByteRange {
                start: reach.start,
                end: edited.start,
            },
        )?;
        let behind = text_at(
            source,
            ByteRange {
                start: edited.end,
                end: reach.end,
            },
        )?;
        let is_used = [before, behind].into_iter().any(|text| {
            // An escape can write any name.
            text.contains("\\u") || words(text).any(|word| bound.contains(word))
        });
        (!is_used).then_some(locals)
    }
}

/// Whether no question for a member of `holder` is answered by a local name in it.
fn hides_locals(holder: &SyntaxSymbol, source: &str) -> bool {
    match EcmaScriptSymbolKind::parse(holder.kind) {
        Some(EcmaScriptSymbolKind::Function | EcmaScriptSymbolKind::Method) => true,
        // The value is a function or a call that takes one. An object literal lists what is
        // written in it as members.
        Some(
            EcmaScriptSymbolKind::Variable
            | EcmaScriptSymbolKind::Property
            | EcmaScriptSymbolKind::ClassProperty,
        ) => holder
            .body_range
            .and_then(|value| text_at(source, value))
            .is_some_and(|value| !value.starts_with('{')),
        _ => false,
    }
}

fn exported(edit: BodyShift<'_>, old: &SyntaxExportBinding, new: &SyntaxExportBinding) -> bool {
    let SyntaxExportBinding {
        kind,
        range,
        local,
        exported,
        source,
        container,
        type_only,
    } = old;
    *kind == new.kind
        && edit.same(*range, new.range)
        && edit.same_optional(*local, new.local)
        && edit.same_optional(*exported, new.exported)
        && edit.same_optional(*source, new.source)
        && *container == new.container
        && *type_only == new.type_only
}

/// Whether `new` is the declaration `old` at the place `edit` moves it to. The edit may lie
/// inside a function, or in the value of a variable that is no object literal and none of the
/// `receivers` a member is written through: such a variable may hold a class. Of any other
/// declaration the text is read.
fn declares_alike(
    edit: BodyShift<'_>,
    old: &SyntaxSymbol,
    new: &SyntaxSymbol,
    (old_source, receivers): (&str, &BTreeSet<&str>),
) -> bool {
    let SyntaxSymbol {
        name,
        qualified_name,
        declaration_ordinal,
        container,
        range,
        item_range,
        name_range,
        body_range,
        attributes,
    } = old;
    let crate::SyntaxAttributes {
        kind,
        syntax_element_kind,
        kinds,
        visibility,
        signatures,
        documentation,
        documentation_ranges,
        // Only the Rust and Python providers fill these three.
        module_path: _,
        python_overload: _,
        rust_structural_impl: _,
        ecmascript_implicit_export,
    } = attributes.as_ref();
    let edited_inside = match EcmaScriptSymbolKind::parse(kind) {
        Some(EcmaScriptSymbolKind::Function | EcmaScriptSymbolKind::Method) => true,
        Some(EcmaScriptSymbolKind::Variable) => {
            !receivers.contains(name.as_str())
                && body_range.is_none_or(|value| {
                    text_at(old_source, value).is_some_and(|text| !text.starts_with('{'))
                })
        }
        _ => false,
    };
    let same = |old: ByteRange, new: ByteRange| {
        if edited_inside {
            edit.placed(old, new)
        } else {
            edit.same(old, new)
        }
    };
    let body = match (*body_range, new.body_range) {
        (Some(old), Some(new)) => same(old, new),
        (None, None) => true,
        _ => false,
    };
    *name == new.name
        && *qualified_name == new.qualified_name
        && *declaration_ordinal == new.declaration_ordinal
        && *container == new.container
        && *kind == new.kind
        && *syntax_element_kind == new.syntax_element_kind
        && *kinds == new.kinds
        && *visibility == new.visibility
        && same(*range, new.range)
        && same(*item_range, new.item_range)
        && edit.same_optional(*name_range, new.name_range)
        && body
        && *signatures == new.signatures
        // The enclosing function hides a nested function's parameter documentation.
        // The type references and declared types are checked separately.
        && ((EcmaScriptSymbolKind::Function.matches(kind)
            && edit.inside_body(*item_range)
            && edit.rows(documentation_ranges, &new.documentation_ranges, |edit, old, new| {
                edit.inside_body(*old) && edit.placed(*old, *new)
            }))
            || (*documentation == new.documentation
                && edit.rows(documentation_ranges, &new.documentation_ranges, |edit, old, new| {
                    edit.same(*old, *new)
                })))
        && *ecmascript_implicit_export == new.ecmascript_implicit_export
        && (!receivers.contains(name.as_str())
            || edit.is_constant_alike(*item_range, new.item_range))
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use rift_core::ProjectPath;

    use super::*;
    use crate::provider::{SyntaxLimits, SyntaxSource};

    const BEFORE: &str =
        "pub fn first() -> u8 {\n    1\n}\n\npub fn second() {}\n\npub struct Third;\n";

    fn facts(source: &str) -> Arc<SyntaxFacts> {
        facts_at("src/lib.rs", source)
    }

    fn facts_at(path: &str, source: &str) -> Arc<SyntaxFacts> {
        let fixture_file_key_1 = rift_core::FileKey::released(
            concat!(module_path!(), "::facts").to_owned(),
            "1".to_owned(),
            "source".to_owned(),
        );

        let extension = path.rsplit_once('.').expect("an extension").1;
        let path = ProjectPath::new(path).expect("valid path");
        crate::registry::provider_for_extension(extension)
            .expect("a provider claims the extension")
            .analyze(
                SyntaxSource {
                    path: &path,
                    text: source,
                    identity: Some(&fixture_file_key_1),
                },
                SyntaxLimits::default(),
            )
            .expect("the fixture parses")
            .shared_facts()
    }

    fn edited(inserted: &str) -> String {
        BEFORE.replacen("    1\n", &format!("{inserted}    1\n"), 1)
    }

    fn body_edit(after: &str) -> Option<EditShift> {
        facts(BEFORE).body_edit(BEFORE, &facts(after), after)
    }

    fn declaration<'a>(facts: &'a SyntaxFacts, name: &str) -> &'a SyntaxSymbol {
        facts
            .symbols()
            .iter()
            .find(|symbol| symbol.name == name)
            .expect("declared")
    }

    #[test]
    fn the_shift_keeps_the_prefix_and_moves_the_suffix() {
        let shift = EditShift::between("abcXYdef", "abcZdef").expect("an edit");
        assert_eq!((shift.prefix(), shift.suffix(), shift.delta()), (3, 3, -1));
        assert_eq!(shift.position(2), Some(2));
        assert_eq!(shift.position(3), Some(3));
        assert_eq!(shift.position(4), None);
        assert_eq!(shift.position(5), Some(4));
        assert_eq!(
            shift.map(ByteRange { start: 1, end: 8 }),
            Mapped::Moved(ByteRange { start: 1, end: 7 })
        );
        assert_eq!(shift.map(ByteRange { start: 4, end: 8 }), Mapped::Touched);
        assert_eq!(shift.scope(ScopeRange::File), Some(ScopeRange::File));
        assert_eq!(EditShift::between("same", "same"), None);
    }

    /// `let a;` before `let b;` shares `let ` with it, and the line break before both.
    #[test]
    fn an_insertion_is_tried_at_each_place_it_can_stand_at() {
        let places = |old: &str, new: &str| {
            let alignments = EditShift::alignments(old, new).into_iter();
            alignments.map(EditShift::prefix).collect::<Vec<_>>()
        };
        let (short, long) = ("{\n  let b;\n}", "{\n  let a;\n  let b;\n}");
        assert_eq!(places(short, long), [1, 8]);
        assert_eq!(places(long, short), [1, 8]);
        assert_eq!(places("f(b)", "f(a, b)"), [2]);
        assert_eq!(places("one", "two"), [0]);
        assert!(places("same", "same").is_empty());
        for shift in EditShift::alignments(short, long) {
            assert_eq!(shift.delta(), 9);
            assert_eq!(shift.prefix() + shift.suffix(), 12);
        }
    }

    #[test]
    fn a_statement_added_in_a_body_is_a_body_edit() {
        let after = edited("    second();\n");
        let shift = body_edit(&after).expect("a body edit");
        assert_eq!(shift.delta(), 14);
        let (old, new) = (facts(BEFORE), facts(&after));
        for name in ["second", "Third"] {
            let (old, new) = (declaration(&old, name), declaration(&new, name));
            assert_ne!(old.range, new.range);
            assert_eq!(shift.map(old.range), Mapped::Moved(new.range));
            assert_eq!(shift.map(old.item_range), Mapped::Moved(new.item_range));
        }
        let first = declaration(&old, "first");
        assert_eq!(
            shift.map(first.range),
            Mapped::Moved(declaration(&new, "first").range)
        );
    }

    #[test]
    fn an_item_added_in_a_body_is_not() {
        assert_eq!(body_edit(&edited("    fn inner() {}\n")), None);
    }

    #[test]
    fn a_use_added_in_a_body_is_not() {
        assert_eq!(body_edit(&edited("    use std::fmt;\n")), None);
    }

    /// The ends of the path lie outside the edit or at its ends, and its text differs.
    #[test]
    fn an_item_in_a_body_that_names_something_else_is_not() {
        for (before, after) in [
            ("    use std::fmt;\n", "    use std::mem;\n"),
            ("    use std::fmt::Write;\n", "    use std::io::Write;\n"),
            ("    use std::fmt;\n", "    use std::xfmt;\n"),
            ("    use std::fmt;\n", "    use std::fmtx;\n"),
            (
                "    #[cfg(unix)]\n    fn inner() {}\n",
                "    #[cfg(test)]\n    fn inner() {}\n",
            ),
            (
                "    mod inner { pub(in crate::a) use std::fmt; }\n",
                "    mod inner { pub(in crate::b) use std::fmt; }\n",
            ),
            (
                "    extern crate core as own;\n",
                "    extern crate alloc as own;\n",
            ),
        ] {
            let (before, after) = (edited(before), edited(after));
            let old = facts(&before);
            assert_eq!(old.body_edit(&before, &facts(&after), &after), None);
            let statement = before.replacen("    1\n", "    first();\n    1\n", 1);
            let kept = old.body_edit(&before, &facts(&statement), &statement);
            assert!(kept.is_some(), "a statement beside the item");
        }
    }

    #[test]
    fn a_macro_rules_added_in_a_body_is_not() {
        assert_eq!(
            body_edit(&edited("    macro_rules! inner { () => {}; }\n")),
            None
        );
    }

    #[test]
    fn a_let_added_in_a_body_is_a_body_edit() {
        let after = edited("    let x = 1;\n");
        let shift = body_edit(&after).expect("a body edit");
        let (old, new) = (facts(BEFORE), facts(&after));
        for name in ["second", "Third"] {
            let (old, new) = (declaration(&old, name), declaration(&new, name));
            assert_eq!(shift.map(old.range), Mapped::Moved(new.range));
        }
    }

    /// Mutable locals are listed in a file with an attribute whose macro the crate can replace.
    #[test]
    fn a_mutable_local_added_in_a_body_is_a_body_edit() {
        let before = format!("#[derive(Clone)]\npub struct Row;\n\n{BEFORE}");
        let after = before.replacen("    1\n", "    let mut x = 1;\n    x += 1;\n    x\n", 1);
        let (old, new) = (facts(&before), facts(&after));
        let listed = |facts: &SyntaxFacts| {
            let facts = facts.static_facts().expect("static facts");
            facts.rust_mutable_locals().len()
        };
        assert_eq!((listed(&old), listed(&new)), (0, 1));
        for (old, before, new, after) in
            [(&old, &before, &new, &after), (&new, &after, &old, &before)]
        {
            let shift = old.body_edit(before, new, after).expect("a body edit");
            let (old, new) = (declaration(old, "Third"), declaration(new, "Third"));
            assert_eq!(shift.map(old.range), Mapped::Moved(new.range));
        }
    }

    /// Every `safe fn` was a parse error, and an edit of a file with one is known only by what
    /// both parses make of it.
    #[test]
    fn an_edit_in_a_file_with_safe_foreign_functions_is_known() {
        let before = format!("unsafe extern \"C\" {{\n    safe fn outside();\n}}\n\n{BEFORE}");
        let after = before.replacen("    1\n", "    let x = 1;\n    x\n", 1);
        let shift = facts(&before).body_edit(&before, &facts(&after), &after);
        let shift = shift.expect("a body edit");
        let (old, new) = (facts(&before), facts(&after));
        let (old, new) = (declaration(&old, "Third"), declaration(&new, "Third"));
        assert_eq!(shift.map(old.range), Mapped::Moved(new.range));
        let after = before.replacen("pub fn second()", "pub fn second(value: u8)", 1);
        assert_eq!(touched(&before, &after, &["first", "second"]), ["second"]);
    }

    #[test]
    fn a_local_named_std_is_not() {
        assert_eq!(body_edit(&edited("    let std = 1;\n")), None);
    }

    /// The macro receives the body as tokens and can use them in any way.
    #[test]
    fn an_edit_of_a_function_in_a_macro_call_is_not() {
        let before = format!("{BEFORE}\nitems! {{ pub fn inside() -> u8 {{ 5 }} }}\n");
        let old = facts(&before);
        assert!(declaration(&old, "inside").body_range.is_some());
        let inside = before.replacen("{ 5 }", "{ 5 + 5 }", 1);
        assert_eq!(old.body_edit(&before, &facts(&inside), &inside), None);
        let beside = before.replacen("    1\n", "    second();\n    1\n", 1);
        assert!(old.body_edit(&before, &facts(&beside), &beside).is_some());
    }

    /// The library walk asks whether the file has a macro call inside an item.
    #[test]
    fn a_first_macro_call_in_a_body_is_not() {
        let after = edited("    println!(\"x\");\n");
        assert_eq!(body_edit(&after), None);
        assert_eq!(
            facts(&after).body_edit(&after, &facts(BEFORE), BEFORE),
            None
        );
        // A call at crate level is no call inside an item.
        let before = format!("{BEFORE}items! {{}}\n");
        let after = format!("{after}items! {{}}\n");
        assert_eq!(
            facts(&before).body_edit(&before, &facts(&after), &after),
            None
        );
    }

    /// Each pair is an edit in both directions, in a file with a macro call in another body.
    #[test]
    fn a_macro_call_edited_in_a_body_is_a_body_edit() {
        let function = |statement: &str| {
            format!(
                "pub fn before(z: u8) -> u8 {{ z }}\n\
                 pub fn first<T>(x: u8, y: T) -> u8 {{\n    {statement}\n    x\n}}\n\
                 pub fn other(w: u8) -> u8 {{ println!(\"other\"); w }}\npub struct Third;\n"
            )
        };
        for (one, another) in [
            ("", "println!(\"x\");"),
            ("drop(x);", "assert!(x > 1);"),
            ("let a = y;", "let a = vec![y];"),
            ("drop(y);", "drop(vec![y]);"),
            ("let mut a = 1;", "let mut a = 1;\n    println!(\"{a}\");"),
            (
                "if x > 1 { drop(y); }",
                "if x > 1 { println!(\"x\"); drop(y); }",
            ),
            ("println!(\"a\");", "println!(\"a\");\n    println!(\"b\");"),
            ("panic!(\"x\");", "println!(\"x\");"),
        ] {
            let (one, another) = (function(one), function(another));
            for (before, after) in [(&one, &another), (&another, &one)] {
                let (old, new) = (facts(before), facts(after));
                let shift = old.body_edit(before, &new, after);
                let shift = shift.unwrap_or_else(|| panic!("{before} to {after}"));
                let (old, new) = (declaration(&old, "Third"), declaration(&new, "Third"));
                assert_eq!(shift.map(old.range), Mapped::Moved(new.range));
            }
        }
    }

    #[test]
    fn an_item_added_beside_a_macro_call_in_a_body_is_not() {
        let before = edited("    println!(\"x\");\n");
        for item in [
            "use std::fmt;",
            "macro_rules! own { () => {}; }",
            "fn inner() {}",
        ] {
            let after = edited(&format!("    println!(\"x\");\n    vec![1];\n    {item}\n"));
            assert_eq!(
                facts(&before).body_edit(&before, &facts(&after), &after),
                None
            );
        }
    }

    /// Each pair is an edit in both directions, right beside a macro call, an item or an end
    /// of the body. The added text may begin like the text behind it.
    #[test]
    fn an_edit_beside_a_row_of_the_body_is_a_body_edit() {
        const CALL: &str = "    println!(\"x\");\n";
        const GATED: &str = "    #[cfg(unix)]\n    fn inner() {}\n";
        let line = |line: &str, behind: &str| format!("    {line}\n{behind}");
        let edits = [
            // A line above and below a macro call, and a line that is there twice.
            (CALL.to_owned(), line("second();", CALL)),
            (CALL.to_owned(), line("print(1);", CALL)),
            (CALL.to_owned(), line("let printed = 1;", CALL)),
            (CALL.to_owned(), format!("{CALL}    second();\n")),
            (
                line("second();", CALL),
                line("second();", &line("second();", CALL)),
            ),
            // Text in the line of the call.
            (
                line("let a = format!(\"x\");", ""),
                line("let a = &format!(\"x\");", ""),
            ),
            (
                line("drop(format!(\"x\"));", ""),
                line("drop(1, format!(\"x\"));", ""),
            ),
            (
                line("let a = format!(\"x\");", ""),
                line("let a = format!(\"x\").len();", ""),
            ),
            (CALL.to_owned(), line("eprintln!(\"x\");", "")),
            (
                line("{ println!(\"x\") }", ""),
                line("{ println!(\"x\"); }", ""),
            ),
            // A line above and below an item, with and without an attribute.
            (
                line("fn inner() {}", ""),
                line("first();", &line("fn inner() {}", "")),
            ),
            (
                line("use std::fmt;", ""),
                line("used();", &line("use std::fmt;", "")),
            ),
            (GATED.to_owned(), line("second();", GATED)),
            (GATED.to_owned(), format!("{GATED}    first();\n")),
            // The start of the body, with a block that ends like it.
            (String::new(), line("if true {\n    }", "")),
        ];
        let bodies = edits.map(|(old, new)| (edited(&old), edited(&new)));
        let ends = [
            ("    1\n}", "    1\n        + 1\n}"),
            ("second() {}", "second() { first(); }"),
        ];
        let ends = ends.map(|(old, new)| (BEFORE.to_owned(), BEFORE.replacen(old, new, 1)));
        for (one, other) in bodies.into_iter().chain(ends) {
            for (before, after) in [(&one, &other), (&other, &one)] {
                let (old, new) = (facts(before), facts(after));
                let shift = old.body_edit(before, &new, after);
                let shift = shift.unwrap_or_else(|| panic!("{before} to {after}"));
                let (old, new) = (declaration(&old, "Third"), declaration(&new, "Third"));
                assert_eq!(shift.map(old.range), Mapped::Moved(new.range), "{after}");
            }
        }
    }

    #[test]
    fn a_body_edit_moves_a_module_with_a_path_attribute() {
        for attribute in [
            "#[path = \"other.rs\"]",
            "#[cfg_attr(unix, path = \"other.rs\")]",
        ] {
            let before = format!("{BEFORE}\n{attribute}\nmod below;\n");
            let after = before.replacen("    1\n", "    second();\n    1\n", 1);
            let kept = facts(&before).body_edit(&before, &facts(&after), &after);
            assert!(kept.is_some(), "{attribute}");
        }
    }

    #[test]
    fn an_edit_outside_a_body_is_not() {
        let after = BEFORE.replacen("pub fn second()", "pub fn second(value: u8)", 1);
        assert_eq!(body_edit(&after), None);
    }

    /// Which of the named declarations of `before` the edit to `after` touches.
    fn touched<'a>(before: &str, after: &str, names: &[&'a str]) -> Vec<&'a str> {
        let old = facts(before);
        let edit = old.declaration_edit(before, &facts(after), after);
        let edit = edit.unwrap_or_else(|| panic!("a known edit to {after}"));
        let is_touched = |name: &&str| {
            let symbol = declaration(&old, name);
            edit.touches(&symbol.qualified_name, symbol.declaration_ordinal)
        };
        names.iter().copied().filter(is_touched).collect()
    }

    #[test]
    fn an_edit_touches_the_declarations_it_lies_in() {
        const NAMES: [&str; 3] = ["first", "second", "Third"];
        let edits: [(&str, &str, &[&str]); 7] = [
            ("pub fn second()", "pub fn second(value: u8)", &["second"]),
            ("pub fn second()", "fn second()", &["second"]),
            ("pub fn second() {}\n\n", "", &["second"]),
            ("    1\n", "    2\n", &["first"]),
            // Beside a declaration, though the text in common reaches into it.
            ("pub fn second", "pub fn fresh() {}\n\npub fn second", &[]),
            ("pub struct", "use std::fmt;\npub struct", &[]),
            ("pub fn first", "mod below;\npub fn first", &[]),
        ];
        for (old, new, expected) in edits {
            let after = BEFORE.replacen(old, new, 1);
            assert_ne!(BEFORE, after, "{new}");
            assert_eq!(touched(BEFORE, &after, &NAMES), expected, "{after}");
        }
    }

    /// A type path outside the edit reads the `use` items and the bindings around it.
    #[test]
    fn only_a_changed_name_around_a_path_changes_what_it_finds() {
        const HELD: &str = "use std::fmt;\n\npub struct Held<T>(T);\n\n\
                            impl<T> Held<T> {\n    pub fn one(&self) {}\n}\n";
        let edits = [
            (
                "pub struct",
                "pub fn fresh<U>(value: U) {}\npub struct",
                true,
            ),
            (
                "use std::fmt;\n",
                "pub fn fresh<U>(value: U) {}\nuse std::fmt;\n",
                true,
            ),
            (
                "one(&self) {}\n}\n",
                "one(&self) {}\n}\npub fn fresh() {}\n",
                true,
            ),
            ("one(&self) {}", "one(&self) { let two = 2; }", true),
            // No type path reads which attributes and macros can expand.
            (
                "pub struct",
                "#[derive(Debug)]\npub struct Fresh;\n\npub struct",
                true,
            ),
            ("use std::fmt;\n", "use std::fmt;\nuse std::io;\n", false),
            ("use std::fmt;\n", "use std::fmt::*;\n", false),
            ("use std::fmt;\n", "", false),
            ("impl<T> Held<T>", "impl<U> Held<U>", false),
        ];
        let old = facts(HELD);
        for (written, edited, expected) in edits {
            let after = HELD.replacen(written, edited, 1);
            let edit = old.declaration_edit(HELD, &facts(&after), &after);
            let edit = edit.unwrap_or_else(|| panic!("a known edit to {after}"));
            assert_eq!(edit.keeps_bindings(), expected, "{after}");
        }
    }

    /// A type declared in a block hides the one a path in that block found outside it.
    #[test]
    fn a_type_declared_in_a_block_changes_what_a_path_there_finds() {
        const HELD: &str = "pub struct Held<T>(T);\n\npub struct One;\n\npub fn hold() {\n    \
                            impl Held<One> {\n        pub fn one(&self) {}\n    }\n}\n";
        let edits = [
            ("    struct One;\n}\n", false),
            ("    let one = 1;\n}\n", true),
            ("}\n\npub fn other() {\n    struct One;\n}\n", true),
        ];
        let old = facts(HELD);
        let method = &declaration(&old, "one").qualified_name;
        let kept = HELD.strip_suffix("}\n").expect("the end of the function");
        for (end, expected) in edits {
            let after = format!("{kept}{end}");
            let edit = old.declaration_edit(HELD, &facts(&after), &after);
            let edit = edit.unwrap_or_else(|| panic!("a known edit to {after}"));
            assert!(!edit.touches(method, 0), "{after}");
            assert_eq!(edit.keeps_bindings(), expected, "{after}");
        }
    }

    /// A member is read with the header it stands under.
    #[test]
    fn an_edit_of_a_header_touches_the_members_below_it() {
        const HELD: &str = "pub struct Held<T>(T);\n\nimpl<T: Copy> Held<T> {\n    \
                            pub fn one(&self) {}\n\n    pub fn two(&self) {}\n}\n\n\
                            pub fn apart() {}\n";
        const NAMES: [&str; 3] = ["one", "two", "apart"];
        let edits: [(&str, &str, &[&str]); 4] = [
            ("T: Copy", "T: Clone", &["one", "two"]),
            (
                "impl<T: Copy> Held",
                "impl<T: Copy> Named for Held",
                &["one", "two"],
            ),
            (
                "two(&self) {}\n",
                "two(&self) {}\n\n    fn three() {}\n",
                &[],
            ),
            ("fn one(&self)", "fn one(self)", &["one"]),
        ];
        for (old, new, expected) in edits {
            let after = HELD.replacen(old, new, 1);
            assert_ne!(HELD, after, "{new}");
            assert_eq!(touched(HELD, &after, &NAMES), expected, "{after}");
        }
    }

    /// An edit at the top and one at the end of a file make one that spans the file.
    #[test]
    fn an_edit_over_many_items_compares_the_headers_at_its_ends() {
        use std::fmt::Write as _;

        const NAMES: [&str; 9] = [
            "above", "start", "kept", "top", "Item7", "run", "end", "last", "held",
        ];
        let mut before = String::from(
            "pub fn above() {}\n\npub mod start {\n    pub fn kept() {}\n\n    pub fn top() {}\n}\n",
        );
        for number in 0..500 {
            writeln!(
                before,
                "\npub struct Item{number};\n\nimpl Item{number} {{\n    pub fn run(&self) {{}}\n}}"
            )
            .expect("a string takes text");
        }
        before.push_str("\npub mod end {\n    pub fn last() {}\n\n    pub fn held() {}\n}\n");
        let after = before
            .replacen("pub fn top()", "pub fn top(value: u8)", 1)
            .replacen("pub fn last()", "pub fn last(value: u8)", 1);
        let shift = EditShift::between(&before, &after).expect("an edit");
        let old = facts(&before);
        let around = Containers::around(&old, &before, shift.old_inside()).expect("the headers");
        assert!(around.0.len() <= 4, "{}", around.0.len());

        assert_eq!(
            touched(&before, &after, &NAMES),
            ["start", "top", "Item7", "run", "end", "last"]
        );
    }

    /// A second declaration of a name takes the ordinal of the one behind it.
    #[test]
    fn an_edit_touches_a_declaration_whose_ordinal_moves() {
        let twice = BEFORE.replacen("pub fn second", "fn second() { }\n\npub fn second", 1);
        assert_eq!(touched(BEFORE, &twice, &["first", "second"]), ["second"]);
    }

    #[test]
    fn an_edit_with_a_parse_error_is_of_unknown_reach() {
        let after = BEFORE.replacen("second() {}", "second( {}", 1);
        let edit = facts(BEFORE).declaration_edit(BEFORE, &facts(&after), &after);
        assert_eq!(edit, None);
    }

    /// The answer belongs to one earlier version, known by its allocation, and holds none.
    #[test]
    fn a_body_edit_is_compared_once_for_the_same_earlier_facts() {
        let after = edited("    second();\n");
        let (old, new) = (facts(BEFORE), facts(&after));
        let compared = Cell::new(0);
        let ask = |old: &Arc<SyntaxFacts>| {
            new.body_edit_from(old, || {
                compared.set(compared.get() + 1);
                old.body_edit(BEFORE, &new, &after)
            })
        };
        let shift = ask(&old);
        assert!(shift.is_some());
        assert_eq!((ask(&old), compared.get()), (shift, 1));

        let again = facts(BEFORE);
        assert_eq!((ask(&again), compared.get()), (shift, 2));
        let other = facts(&edited("    let = ;\n"));
        assert_eq!((ask(&other), compared.get()), (None, 3));
        assert_eq!((ask(&other), compared.get()), (None, 3));

        let earlier = Arc::downgrade(&other);
        drop(other);
        assert!(earlier.upgrade().is_none());
    }

    #[test]
    fn a_parse_error_is_not() {
        assert_eq!(body_edit(&edited("    let = ;\n")), None);
    }

    /// Items the grammar does not know. The second has the error in its body.
    const UNKNOWN: [&str; 2] = [
        "pub macro Unknown($item:item) { /* built in */ }\n",
        "pub fn last() {\n    let = ;\n}\n",
    ];

    #[test]
    fn an_edit_in_a_body_beside_a_parse_error_is_a_body_edit() {
        for unknown in UNKNOWN {
            for before in [format!("{unknown}{BEFORE}"), format!("{BEFORE}{unknown}")] {
                let after = before.replacen("    1\n", "    let x = 1;\n    x\n", 1);
                let (old, new) = (facts(&before), facts(&after));
                assert!(old.has_errors() && new.has_errors(), "{before}");
                for (old, before, new, after) in
                    [(&old, &before, &new, &after), (&new, &after, &old, &before)]
                {
                    let shift = old.body_edit(before, new, after);
                    let shift = shift.unwrap_or_else(|| panic!("a body edit to {after}"));
                    let (old, new) = (declaration(old, "Third"), declaration(new, "Third"));
                    assert_eq!(shift.map(old.range), Mapped::Moved(new.range));
                }
            }
        }
    }

    /// An implementation in a body gives its type a method in every file, unless an error
    /// around the method takes it out.
    #[test]
    fn an_edit_in_a_body_with_a_parse_error_is_not() {
        let before = "pub struct Held;\npub fn run() {\n    impl Held {\n        \
                      pub fn act(&self) {}\n        ?\n    }\n    let one = 1;\n}\n";
        let after = before.replacen("let one = 1;", "let one = 2;", 1);
        let (old, new) = (facts(before), facts(&after));
        assert!(old.has_errors() && new.has_errors());
        assert_eq!(old.body_edit(before, &new, &after), None);
    }

    /// A body that breaks or is repaired beside a parse error, and an item that breaks.
    #[test]
    fn an_edit_that_moves_a_parse_error_is_not() {
        let before = format!("{BEFORE}{}", UNKNOWN[1]);
        for (written, broken) in [
            ("    1\n", "    let = ;\n    1\n"),
            ("pub fn second() {}", "pub fn second( {}"),
        ] {
            let after = before.replacen(written, broken, 1);
            let (old, new) = (facts(&before), facts(&after));
            assert!(old.has_errors() && new.has_errors(), "{broken}");
            assert_eq!(old.body_edit(&before, &new, &after), None, "{broken}");
            assert_eq!(new.body_edit(&after, &old, &before), None, "{broken}");
        }
    }

    const SHARED: &str = "export function first(value: Kind) {\n  const kept = run(value);\n  \
        const more = kept;\n  return kept.size;\n}\nexport const arrow = (name: string) => {\n  name;\n};\n\
        export class Store {\n  size = 0;\n  read() {\n    return this.size;\n  }\n}\n\
        export const api = {\n  get() { return first; },\n  set: arrow,\n};\n\
        export function made() {\n  return { one: 1 };\n}\n\
        export function build() {\n  return new Store();\n}\ninterface Kind { size: number }\n";

    /// The results that change when an edit inside a body replaces the first `old` in
    /// `source`; `None` when other files read more of the edit.
    fn changed_results(path: &str, source: &str, (old, new): (&str, &str)) -> Option<Vec<String>> {
        let after = source.replacen(old, new, 1);
        assert_ne!(after, source, "{old}");
        let found =
            facts_at(path, source).ecmascript_body_edit(source, &facts_at(path, &after), &after)?;
        Some(found.results.iter().map(ToString::to_string).collect())
    }

    /// Whether replacing the first `old` in `source` is an edit inside a body that no other
    /// file reads.
    fn edits_a_body(path: &str, source: &str, edit: (&str, &str)) -> bool {
        changed_results(path, source, edit).is_some_and(|results| results.is_empty())
    }

    /// An edited `return` changes the result of its function where it gives another class, or
    /// a value where there was none.
    #[test]
    fn an_edited_return_changes_the_result_of_its_function() {
        for (body, edit, is_changed) in [
            ("return new One();", ("One", "Two"), true),
            ("return new One();", ("new One()", "other"), true),
            ("return new One();", ("new One()", "null"), true),
            ("return null;", ("null", "other"), true),
            ("return new One();", ("One()", "One(1)"), false),
            ("return one;", ("one", "two"), false),
            ("if (a) return null; return one;", ("null", "two"), false),
            (
                "if (a) return null; return new One();",
                ("null", "two"),
                true,
            ),
            // The edit gives the class name another meaning.
            (
                "return new One(1);",
                ("return new One(1)", "const One = Two; return new One(2)"),
                true,
            ),
        ] {
            let source = format!(
                "export function make() {{ {body} }}\nexport function stay() {{ return new One(); }}\n"
            );
            let changed = is_changed.then(|| "make".to_owned());
            let changed = changed.into_iter().collect::<Vec<_>>();
            let found = changed_results("src/shared.js", &source, edit);
            assert_eq!(found, Some(changed), "{body}: {edit:?}");
        }
    }

    #[test]
    fn an_edit_inside_an_ecmascript_body_moves_the_declarations_behind_it() {
        for edit in [
            ("return kept.size", "run(kept);\n  return kept.size"),
            ("return kept.size", "return kept.length"),
            ("run(value)", "run(value, value)"),
            ("  const kept", "  console.log(value);\n  const kept"),
            ("  const more", "  console.log(kept);\n  const more"),
            ("  name;", "  run(name);"),
            ("return this.size;", "return this.size + 1;"),
            ("return first;", "return made;"),
            ("return new Store();", "run();\n  return new Store();"),
            // A local name that comes, goes or gets another one.
            ("return kept.size", "const other = 1;\n  return kept.size"),
            (
                "return kept.size",
                "const { one, two: three } = run(value);\n  return kept.size",
            ),
            (
                "return kept.size",
                "const other: Kind = value;\n  return kept.size",
            ),
            (
                "return kept.size",
                "const other = (a: Kind) => { return { a }; };\n  return kept.size",
            ),
            (
                "return kept.size",
                "function other(a: Kind) {}\n  return kept.size",
            ),
            ("  const more = kept;\n", ""),
            ("const more", "const others"),
            ("  name;", "  const other = name;"),
            ("return first;", "const other = 1; return first;"),
        ] {
            assert!(edits_a_body("src/shared.ts", SHARED, edit), "{edit:?}");
        }
    }

    #[test]
    fn calls_through_import_namespaces_are_local_to_their_file() {
        let source = "export async function use() { const m = await import('./k'); m.free(); import('./k').then(({ free }) => free()); }";
        for edit in [("m.free();", "m.other();"), ("=> free()", "=> free(1)")] {
            assert!(edits_a_body("main.ts", source, edit));
        }
    }

    #[test]
    fn documented_parameter_markers_are_local_to_their_file() {
        let source = "export function use() {\n /** @param {{ other: number }} x */ function inner(x) {}\n }";
        assert!(edits_a_body("main.js", source, (" x */", " y */")));
    }

    /// The type arguments of a local name and of a call, and those that name no declaration,
    /// are read in the file alone.
    #[test]
    fn type_arguments_in_a_body_are_no_change_for_other_files() {
        const SOURCE: &str = "export class Bag<T> {}\n\
            export function use(bag: Bag<string>) {\n  \
            const held: Bag<string> = bag;\n  make<string>(held);\n  \
            const cast = bag as Bag<string>;\n  return 1;\n}\n";
        for edit in [
            (
                "return 1;",
                "const x: Map<string, One> = new Map();\n  return 1;",
            ),
            (
                "return 1;",
                "const x = new Map<string, One>();\n  return 1;",
            ),
            (
                "return 1;",
                "const x = one as Map<string, One>;\n  return 1;",
            ),
            ("return 1;", "make<string>();\n  return 1;"),
            ("make<string>(held);", "make<string, number>(held);"),
            ("make<string>(held);", "make(held);"),
            ("held: Bag<string>", "held: Bag<number>"),
            ("as Bag<string>", "as Bag<number>"),
        ] {
            assert!(edits_a_body("src/shared.ts", SOURCE, edit), "{edit:?}");
        }
        for edit in [
            ("(bag: Bag<string>)", "(bag: Bag<number>)"),
            ("held: Bag<string>", "held: Bag<string, number>"),
            ("held: Bag<string>", "held: Bag<One>"),
            ("Bag<T>", "Bag<T, U>"),
        ] {
            assert!(!edits_a_body("src/shared.ts", SOURCE, edit), "{edit:?}");
        }
        // An argument behind a function belongs to the call around it.
        let edit = ("() => 1", "() => 1, one");
        for (source, is_body_edit) in [
            ("export const box = pair(() => 1);\n", false),
            ("export function use() {\n  pair(() => 1);\n}\n", true),
        ] {
            assert_eq!(edits_a_body("src/shared.ts", source, edit), is_body_edit);
        }
    }

    #[test]
    fn an_edit_of_what_other_files_read_is_no_ecmascript_body_edit() {
        for edit in [
            // Outside every body.
            ("size = 0", "size = 1"),
            ("export const api", "export const apis"),
            ("first(value: Kind)", "first(value: Kinds)"),
            ("(name: string)", "(names: string)"),
            // A local name that the rest of the body writes, a returned literal and a member
            // write inside one.
            ("const kept", "const kepts"),
            ("return kept.size", "const value = 1;\n  return kept.size"),
            (
                "return kept.size",
                "const Symbol = run;\n  return kept.size",
            ),
            (
                "return new Store();",
                "if (run()) return 1;\n  return new Store();",
            ),
            ("{ one: 1 }", "{ one: 2 }"),
            ("{ one: 1 }", "{ one: 1, two: 2 }"),
            ("return this.size;", "this.size = 1;\n    return 1;"),
            // A spread behind a property could replace it.
            ("return first;", "return [...first];"),
            ("return kept.size", "return kept as Kind"),
        ] {
            assert!(!edits_a_body("src/shared.ts", SHARED, edit), "{edit:?}");
        }
    }

    /// A local name stands under a name that other files can ask for.
    #[test]
    fn a_local_name_that_others_can_ask_for_is_no_ecmascript_body_edit() {
        const SOURCE: &str = "export function made() {\n  return 1;\n}\n\
            made.run = function () {};\n\
            export const api = {\n  run: () => {\n    return 2;\n  },\n  \
            ...wrap(() => {\n    return 5;\n  }),\n};\n\
            export function space() {\n  return 3;\n}\n\
            export namespace space { export const size = 1; }\n\
            wrap(() => {\n  return 4;\n});\n";
        for edit in [
            // `made.run` is declared twice then.
            ("return 1;", "const run = 1;\n  return 1;"),
            // The function has no name in the literal, so the local has that of a member.
            ("return 5;", "const one = 1;\n    return 5;"),
            ("return 3;", "const one = 1;\n  return 3;"),
            // The function has no name, so the local has the name of one at the top.
            ("return 4;", "const one = 1;\n  return 4;"),
        ] {
            assert!(!edits_a_body("src/shared.ts", SOURCE, edit), "{edit:?}");
        }
        for edit in [
            ("return 1;", "const one = 1;\n  return 1;"),
            ("return 2;", "const one = 1;\n    return 2;"),
        ] {
            assert!(edits_a_body("src/shared.ts", SOURCE, edit), "{edit:?}");
        }
    }

    /// A function that is called at once runs before the names behind it are bound. Others
    /// ask for the members that such a function returns.
    #[test]
    fn a_function_that_is_called_at_once_is_read_by_others() {
        const SOURCE: &str = "export function Board() {\n  \
            later({ go() { return { run }; } });\n  later(() => size);\n  \
            const run = () => 1;\n}\n";
        for path in ["src/shared.ts", "src/shared.js"] {
            let edit = ("{ run }; } });", "{ run }; } }).now();");
            assert!(!edits_a_body(path, SOURCE, edit), "{path}");
            let edit = ("=> size);", "=> size).now();");
            assert!(edits_a_body(path, SOURCE, edit), "{path}");
            // No other file comes to what the value of a new local name holds.
            let edit = (
                "later(() => size);",
                "const held = later({ a: 1 }).now();\n  later(() => size);",
            );
            assert!(edits_a_body(path, SOURCE, edit), "{path}");
        }
    }

    /// `Alias.run = value` replaces `run` of the class that `Alias` holds, for every file
    /// that calls it.
    #[test]
    fn the_receiver_of_a_member_write_is_read_by_others() {
        const SOURCE: &str = "export class Store { run() {} }\nclass Other { run() {} }\n\
            export function install(value) {\n  const kept = Other;\n  \
            later(() => { Alias.run = value; });\n  const Alias = Other;\n  \
            later(() => { value; });\n}\n";
        for path in ["src/shared.ts", "src/shared.js"] {
            for edit in [
                ("Alias = Other", "Alias = Store"),
                ("const Alias", "let Alias"),
                // The function runs before `Alias` holds the class.
                ("= value; });", "= value; }).now();"),
            ] {
                assert!(!edits_a_body(path, SOURCE, edit), "{path}, {edit:?}");
            }
            for edit in [
                ("kept = Other", "kept = Store"),
                ("const kept", "let kept"),
                ("{ value; });", "{ value; }).now();"),
            ] {
                assert!(edits_a_body(path, SOURCE, edit), "{path}, {edit:?}");
            }
            // A comment behind the comma of a further declarator.
            let source = SOURCE.replacen("const Alias", "const first = 1, Alias", 1);
            let edit = (", Alias", ", /* The other. */ Alias");
            assert!(!edits_a_body(path, &source, edit), "{path}");
        }
    }
}
