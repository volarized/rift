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

use super::{ByteRange, MacroInvocation, Scope, ScopeRange, SyntaxFacts, SyntaxSymbol};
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
        })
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

    /// Maps a scope row. The file scope carries no range and maps to itself.
    #[must_use]
    pub fn scope(self, scope: ScopeRange) -> Option<ScopeRange> {
        match scope {
            ScopeRange::File => Some(ScopeRange::File),
            ScopeRange::Inner(range) => self.range(range).map(ScopeRange::Inner),
        }
    }

    pub(crate) fn range(self, range: ByteRange) -> Option<ByteRange> {
        Some(ByteRange {
            start: self.position(range.start)?,
            end: self.position(range.end)?,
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
                .all(|(old, new)| self.range(*old) == Some(*new))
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
            && *module_path == new.module_path
            && *python_overload == new.python_overload
            && *rust_structural_impl == new.rust_structural_impl
            && *ecmascript_implicit_export == new.ecmascript_implicit_export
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

    /// The body ranges, old and new, of the function whose body strictly encloses the changed
    /// region in both sources and moves its end by the length difference. Functions pair by
    /// index among the symbols that are not local bindings, as an added local shifts the rest.
    fn edited_body(
        self,
        old: &[SyntaxSymbol],
        new: &[SyntaxSymbol],
    ) -> Option<(ByteRange, ByteRange)> {
        let (old_inside, new_inside) = (self.old_inside(), self.new_inside());
        let encloses =
            |body: ByteRange, inside: ByteRange| body.start < inside.start && inside.end < body.end;
        declared(old).zip(declared(new)).find_map(|(old, new)| {
            if !RustSymbolKind::Function.matches(old.kind)
                || !RustSymbolKind::Function.matches(new.kind)
            {
                return None;
            }
            old.body_range.zip(new.body_range).filter(|(old, new)| {
                encloses(*old, old_inside)
                    && encloses(*new, new_inside)
                    && old.start == new.start
                    && self.range(*old) == Some(*new)
            })
        })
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

/// The symbols but the local bindings declared inside `body`.
fn outside_body(symbols: &[SyntaxSymbol], body: ByteRange) -> impl Iterator<Item = &SyntaxSymbol> {
    let within = move |range: ByteRange| body.start <= range.start && range.end <= body.end;
    symbols.iter().filter(move |symbol| {
        !(symbol.is_rust_local_binding() && within(symbol.range) && within(symbol.item_range))
    })
}

impl SyntaxFacts {
    /// The shift from `old_source` to `new_source` when the change is a body edit: both Rust
    /// parses are free of errors, one function body encloses the whole change in both, and
    /// every row the Rust namespace pass reads moves through the shift onto the row at the same
    /// index of `new`. `None` is a miss: the caller treats the file as changed.
    ///
    /// Local binding declarations and their `let` binding rows (`Shadow`, `RustValue`) that
    /// lie inside the edited body are left out of that compare on both sides, so a `let` may
    /// be added or removed: the namespace pass anchors a local only for a package release
    /// (`file_anchors`), reads crate-level symbols only for its macro and module events, and
    /// reads a binding row only by kind (`RustUse`, `RustExternCrate`, `RustTypeParameter`)
    /// or when it is named `std` (`Scope::new` in `rust/macros.rs`), which still refuses.
    /// A macro invocation added in a body still refuses: `module_traversal_is_closed` reads
    /// every invocation range and admits crate-level ones only, so the first one in a body
    /// opens the library walk of the file.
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
        let shift = EditShift::between(old_source, new_source)?;
        let (old_body, new_body) = shift.edited_body(&self.symbols, &new.symbols)?;
        let symbols = || {
            let old = outside_body(&self.symbols, old_body).collect::<Vec<_>>();
            let new = outside_body(&new.symbols, new_body).collect::<Vec<_>>();
            old.len() == new.len()
                && old
                    .iter()
                    .zip(&new)
                    .all(|(old, new)| shift.symbol(old, new))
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
            self.rust_macro_invocation_ranges(old_source, ranges_max)
                .zip(new.rust_macro_invocation_ranges(new_source, ranges_max))
                .is_some_and(|(old, new)| shift.ranges(&old, &new))
        };
        (symbols()
            && rows(self.scope(), new.scope(), |old, new| {
                shift.scope_row(old, new)
            })
            && rows(
                self.macro_invocations(),
                new.macro_invocations(),
                |old, new| shift.invocation(old, new),
            )
            && static_rows()
            && invocation_ranges())
        .then_some(shift)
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

    #[test]
    fn a_local_named_std_is_not() {
        assert_eq!(body_edit(&edited("    let std = 1;\n")), None);
    }

    #[test]
    fn a_first_macro_call_in_a_body_is_not() {
        assert_eq!(body_edit(&edited("    println!(\"x\");\n")), None);
    }

    #[test]
    fn an_edit_outside_a_body_is_not() {
        let after = BEFORE.replacen("pub fn second()", "pub fn second(value: u8)", 1);
        assert_eq!(body_edit(&after), None);
    }

    #[test]
    fn a_parse_error_is_not() {
        assert_eq!(body_edit(&edited("    let = ;\n")), None);
    }
}
