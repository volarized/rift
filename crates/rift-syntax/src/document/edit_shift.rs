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

use super::{
    ByteRange, MacroInvocation, RustModulePath, Scope, ScopeRange, SyntaxFacts, SyntaxSymbol,
};
use crate::rust::RustSymbolKind;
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

impl EditShift {
    /// Compares the two held sources byte by byte. `None` when they are equal or a length
    /// does not fit a position.
    #[must_use]
    pub fn between(old: &str, new: &str) -> Option<Self> {
        if old == new {
            return None;
        }
        let (old_bytes, new_bytes) = (old.as_bytes(), new.as_bytes());
        let prefix = old_bytes
            .iter()
            .zip(new_bytes)
            .take_while(|(old, new)| old == new)
            .count();
        let suffix = old_bytes[prefix..]
            .iter()
            .rev()
            .zip(new_bytes[prefix..].iter().rev())
            .take_while(|(old, new)| old == new)
            .count();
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
        let common = old.bytes().rev().zip(new.bytes().rev());
        let common = common.take_while(|(old, new)| old == new).count();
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
            kind,
            syntax_element_kind,
            kinds,
            visibility,
            range,
            item_range,
            name_range,
            body_range,
            signatures,
            documentation,
            documentation_ranges,
            module_path,
            python_overload,
            rust_structural_impl,
            ecmascript_implicit_export,
        } = old;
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
}

impl DeclarationEdit {
    /// `touched` is in ascending order.
    pub(super) const fn new(shift: EditShift, touched: Vec<(String, usize)>) -> Self {
        Self { shift, touched }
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
            declared(&facts.symbols).filter(move |symbol| !of_header(symbol))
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
    /// The shift from `old_source` to `new_source` when the change is a body edit: both Rust
    /// parses are free of errors, one function body encloses the whole change in both, and
    /// every row the Rust namespace pass reads moves through the shift onto the row at the same
    /// index of `new`. `None` is a miss: the caller treats the file as changed.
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
    /// end of a row it can belong to the row or stand beside it. The compare tries each
    /// (`EditShift::alignments`, `EditShift::reads`), so a line may be added next to a
    /// macro call or an item in the body.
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
            || self.has_errors
            || new.has_errors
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
            || old_facts.rust_file_prelude() != new_facts.rust_file_prelude()
        {
            return None;
        }
        EditShift::alignments(old_source, new_source)
            .into_iter()
            .filter_map(|shift| {
                let touched = self.touched_declarations(old_source, new, new_source, shift)?;
                Some(DeclarationEdit { shift, touched })
            })
            .min_by_key(|edit| edit.touched.len())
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
                && invocation_ranges(),
        )
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use rift_core::ProjectPath;

    use super::*;
    use crate::provider::{SyntaxLimits, SyntaxSource};

    const BEFORE: &str =
        "pub fn first() -> u8 {\n    1\n}\n\npub fn second() {}\n\npub struct Third;\n";

    fn facts(source: &str) -> Arc<SyntaxFacts> {
        let fixture_file_key_1 = rift_core::FileKey::released(
            concat!(module_path!(), "::facts").to_owned(),
            "1".to_owned(),
            "source".to_owned(),
        );

        let path = ProjectPath::new("src/lib.rs").expect("valid path");
        crate::registry::provider_for_extension("rs")
            .expect("the Rust provider claims rs")
            .analyze(
                SyntaxSource {
                    path: &path,
                    text: source,
                    identity: Some(&fixture_file_key_1),
                },
                SyntaxLimits::default(),
            )
            .expect("the Rust fixture parses")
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

    #[test]
    fn a_parse_error_is_not() {
        assert_eq!(body_edit(&edited("    let = ;\n")), None);
    }
}
