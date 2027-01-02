//! New places of rows whose text an edit left unchanged.

use std::ops::Range;
use std::sync::Arc;

use rift_protocol::read::{Documentation, EdgeKind, Signature, SymbolKind};

use crate::{ByteRange, RustPreludeMacros, ScopeRange, StaticFunctionContext};

/// Elements from a statement down to the body that holds its members, both counted, at most.
pub(super) const SPINE_MAX: usize = 4;

/// Where a position of the old text lies in the new one, for rows of statements outside an edit
/// and of members outside it in the statement that holds it.
///
/// Such a row names positions of its own statement, of the statement around it, of the whole
/// file, or of another statement it was checked with. Only the last can lie inside the edit, and
/// has no new place then.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Place {
    /// Start of the scope of the file, in the old and in the new text. It moves with the spaces
    /// before the first statement.
    pub(super) start: (u64, u64),
    /// End of the last statement or member before the edit, or the start of the body around it,
    /// or zero.
    pub(super) front_end: u64,
    /// Start of the first statement or member after the edit, in the old and in the new text.
    pub(super) back: Option<(u64, u64)>,
    /// Ends of the tree, of the text and of the elements around the edit, in the old and in the
    /// new text.
    pub(super) ends: [(u64, u64); 2 + SPINE_MAX],
}

impl Place {
    /// The parts of the new `text` before and after the edit.
    pub(crate) fn kept(self, text: &str) -> Option<[&str; 2]> {
        let front = text.get(..usize::try_from(self.front_end).ok()?)?;
        let back = match self.back {
            Some((_, new)) => text.get(usize::try_from(new).ok()?..)?,
            None => "",
        };
        Some([front, back])
    }

    /// Whether the `old` rows of the statements an edit left unchanged are the `new` ones at
    /// their new places. `range` lies in the statement a row belongs to.
    pub(crate) fn agrees<Row: Moved + Clone + PartialEq>(
        self,
        old: &[Row],
        new: &[Row],
        range: fn(&Row) -> ByteRange,
    ) -> bool {
        let kept = |row: &Row, back: Option<u64>| {
            let range = range(row);
            range.end <= self.front_end || back.is_some_and(|back| range.start >= back)
        };
        let (old_back, new_back) = self.back.unzip();
        let old = old.iter().filter(|row| kept(row, old_back));
        let new = new.iter().filter(|row| kept(row, new_back));
        old.map(|row| row.clone().moved(self))
            .eq(new.map(|row| Some(row.clone())))
    }

    /// The new place of `position`, or `None` when the edit holds it.
    pub(super) fn position(self, position: u64) -> Option<u64> {
        if position == self.start.0 {
            return Some(self.start.1);
        }
        if position <= self.front_end {
            return Some(position);
        }
        if let Some((old, new)) = self.back.filter(|(old, _)| *old <= position) {
            return (position - old).checked_add(new);
        }
        let mut ends = self.ends.iter();
        ends.find(|(old, _)| *old == position).map(|(_, new)| *new)
    }
}

/// A row that names positions of its source.
pub(crate) trait Moved: Sized {
    /// The row at its new place, or `None` when the edit holds one of its positions.
    fn moved(self, place: Place) -> Option<Self>;
}

/// Every plain number a row holds with this width is a position.
impl Moved for u64 {
    fn moved(self, place: Place) -> Option<Self> {
        place.position(self)
    }
}

impl<Row: Moved> Moved for Box<Row> {
    fn moved(self, place: Place) -> Option<Self> {
        (*self).moved(place).map(Box::new)
    }
}

impl<Row: Moved> Moved for Option<Row> {
    fn moved(self, place: Place) -> Option<Self> {
        match self {
            Some(row) => row.moved(place).map(Some),
            None => Some(None),
        }
    }
}

impl<Row: Moved> Moved for Vec<Row> {
    fn moved(self, place: Place) -> Option<Self> {
        self.into_iter().map(|row| row.moved(place)).collect()
    }
}

impl<First: Moved, Second: Moved> Moved for (First, Second) {
    fn moved(self, place: Place) -> Option<Self> {
        Some((self.0.moved(place)?, self.1.moved(place)?))
    }
}

impl<First: Moved, Second: Moved, Third: Moved> Moved for (First, Second, Third) {
    fn moved(self, place: Place) -> Option<Self> {
        Some((
            self.0.moved(place)?,
            self.1.moved(place)?,
            self.2.moved(place)?,
        ))
    }
}

/// Values that name no position.
macro_rules! unmoved {
    ($($value:ty),+ $(,)?) => { $(
        impl $crate::extract::Moved for $value {
            fn moved(self, _place: $crate::extract::Place) -> Option<Self> {
                Some(self)
            }
        }
    )+ };
}
pub(crate) use unmoved;

unmoved!(
    bool,
    u32,
    usize,
    String,
    &'static str,
    Arc<[Documentation]>,
    Arc<[Signature]>,
    EdgeKind,
    SymbolKind,
    rift_core::ProjectPath,
    rift_core::ReferenceRole,
    RustPreludeMacros,
    crate::StaticListKind,
    crate::StaticValueKind,
    crate::PythonPosition,
    crate::PythonResult,
    crate::SyntaxExportKind,
);

/// Rows whose fields move one by one.
macro_rules! moved_rows {
    ($($row:ident { $($field:ident),+ $(,)? })+) => { $(
        impl Moved for crate::$row {
            fn moved(self, place: Place) -> Option<Self> {
                let Self { $($field),+ } = self;
                Some(Self { $($field: $field.moved(place)?),+ })
            }
        }
    )+ };
}

/// Rows of several kinds with named fields.
macro_rules! moved_kinds {
    ($($row:ident { $($kind:ident $({ $($field:ident),+ })?),+ $(,)? })+) => { $(
        impl Moved for crate::$row {
            fn moved(self, place: Place) -> Option<Self> {
                Some(match self {
                    $(Self::$kind $({ $($field),+ })? => {
                        Self::$kind $({ $($field: $field.moved(place)?),+ })?
                    })+
                })
            }
        }
    )+ };
}

moved_rows! {
    ByteRange { start, end }
    SyntaxSymbol {
        name,
        qualified_name,
        declaration_ordinal,
        container,
        range,
        item_range,
        name_range,
        body_range,
        attributes,
    }
    SyntaxAttributes {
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
    }
    SyntaxExportBinding { kind, range, local, exported, source, container, type_only }
    HeritageEdge { from, target, kind }
    PythonBranch { statement, clause }
    PythonClassCheck { name, annotation, condition, holds }
    PythonDeletion { name, function, block }
    PythonOperation { range, kind }
    PythonReturn { function, value }
    StaticAssignedCall { target, call, block }
    StaticAssignedObject { target, object, block }
    StaticBinding { name, scope, available_from, kind }
    StaticBodyMember { member, body, holder }
    StaticCall { range, callee_range, callee }
    StaticConditionalItem { range, attribute }
    StaticDeclaredReturn { owner, function, member, annotation }
    StaticInherentImpl { range, type_path }
    StaticMember { range, receiver, member }
    StaticValue { range, value, alternative, kind }
    StaticMemberAlias { name, target }
    StaticMemberCallback { parameter, property, callback, asserted, intersection }
    StaticMemberCopy { assignment, target, value }
    StaticParameter { function, owner, index, name }
    StaticPythonInitializer { class, decorator, base, fields }
    StaticPythonInitializerField { name, annotation }
    StaticReexport { name, module, export }
    StaticReference { target, role }
    StaticRustFieldSite { owner, field, literal }
    StaticRustGenericReference { range, binding, role }
    StaticRustMacroBarrier { item, scope, macro_use, block, expands, prelude }
    StaticRustMacroCall { range, name, arguments, expressions }
    StaticRustMacroDefinition { name, item, scope }
    StaticRustOperator { range, argument, mutable, token, left, right }
    StaticRustPatternBinding { name, is_pattern, source, steps }
    StaticRustUse { range, path, scope, glob, shadow, visibility }
    StaticRustValueRead { range, pattern, plain_let }
    StaticTypeUnionBranch { owner, union, branch }
}

moved_kinds! {
    PythonOverload {
        Ordinary,
        GuardedImplementation,
        Unknown,
        Overload { import_statement, module, imported, binding, decorator },
    }
    RustModulePath {
        Absent,
        Literal { path, range },
        Conditional { attributes },
        Unknown,
    }
    PythonOperationKind {
        Number { first, second, integer },
        Same { operand },
        Either { first, second },
        Indexed { container, index, is_number },
        Entered { context, is_async },
        Await { call },
    }
    StaticRustOperand {
        Absent,
        Literal,
        Unread,
        Value { value },
    }
    StaticCallee {
        Direct,
        Qualified,
        Constructor,
        Member { receiver, member },
        JvmObject { owner, member },
        Unsupported,
    }
    StaticBindingKind {
        JvmImport { target, star, member },
        JvmReceiver { target, rank },
        Local,
        Shadow,
        TypeScriptInference,
        JavaScriptTypeDeclaration,
        JavaScriptImport { module, export },
        JavaScriptEdgeNamespace { module },
        JavaScriptRequire { require, module, export },
        JavaScriptTypeImport { module, export },
        JavaScriptClassValue { body },
        JavaScriptInstance { constructor },
        JavaScriptConstInstance { constructor },
        PythonImport { module, export },
        PythonReceiver { class_name },
        PythonAnnotation { annotation },
        PythonInstance { constructor },
        PythonAlias { value },
        PythonNone { branch },
        PythonElement { iterable, position },
        PythonUnpacked { value, position },
        PythonEmptyList,
        PythonMemberWrite { receiver },
        PythonFunction { annotation, decorator, result },
        PythonModule { module },
        PythonGlobal,
        PythonNonlocal,
        RustUse { path },
        RustExternCrate { crate_name },
        RustReceiver { type_path },
        RustBlockType,
        RustTypeParameter,
        RustValue { initializer, mutable },
    }
}

impl Moved for ScopeRange {
    fn moved(self, place: Place) -> Option<Self> {
        match self {
            Self::File => Some(Self::File),
            Self::Inner(range) => range.moved(place).map(Self::Inner),
        }
    }
}

impl Moved for crate::StaticReturn {
    fn moved(self, place: Place) -> Option<Self> {
        Some(match self {
            Self::Object(object) => Self::Object(object.moved(place)?),
            Self::Instance(class) => Self::Instance(class.moved(place)?),
            Self::Nothing | Self::Other => self,
        })
    }
}

impl Moved for StaticFunctionContext {
    fn moved(self, place: Place) -> Option<Self> {
        Some(match self {
            Self::Initializer(name) => Self::Initializer(name.moved(place)?),
            Self::Argument { call, index } => Self::Argument {
                call: call.moved(place)?,
                index,
            },
            Self::Returned(function) => Self::Returned(function.moved(place)?),
        })
    }
}

/// Parts of one kind in a joined walk. Walked and kept parts take turns, a walked one first:
/// the root and the statements before the edit; the edited statements down to the body that
/// holds the edit and its members before it; the edited members and those after them; what
/// follows that body among the edited statements and the statements after the edit.
const PARTS: usize = 4;

/// One part of a joined walk.
#[derive(Debug, Clone, Copy)]
pub(super) enum Part {
    Walked(usize),
    Kept(usize),
}

impl Part {
    /// Every part, in the order of the joined walk.
    pub(super) fn all() -> impl Iterator<Item = Self> {
        (0..PARTS).flat_map(|part| [Self::Walked(part), Self::Kept(part)])
    }
}

/// Bounds of one row list: which rows of the new and of the kept list each part has.
#[derive(Debug, Clone, Copy)]
pub(super) struct Bounds {
    /// Ends of the walked parts, which follow each other in the new list.
    walked: [usize; PARTS],
    /// Starts and ends of the kept parts in the kept list.
    kept: [(usize, usize); PARTS],
}

impl Bounds {
    /// `None` when the parts do not follow each other.
    pub(super) fn new(walked: [usize; PARTS], kept: [(usize, usize); PARTS]) -> Option<Self> {
        let ordered =
            walked.is_sorted() && kept.iter().flat_map(|part| [part.0, part.1]).is_sorted();
        ordered.then_some(Self { walked, kept })
    }

    /// The rows of `part` in its own list.
    pub(super) fn rows(self, part: Part) -> Range<usize> {
        match part {
            Part::Walked(0) => 0..self.walked[0],
            Part::Walked(part) => self.walked[part - 1]..self.walked[part],
            Part::Kept(part) => self.kept[part].0..self.kept[part].1,
        }
    }

    /// Rows of the joined list before `part`.
    fn start(self, part: Part) -> usize {
        let (walked, kept) = match part {
            Part::Walked(part) => (part.checked_sub(1), part),
            Part::Kept(part) => (Some(part), part),
        };
        let kept = self.kept[..kept].iter().map(|(start, end)| end - start);
        walked.map_or(0, |last| self.walked[last]) + kept.sum::<usize>()
    }

    /// The new place of a length its list had inside `part` or at one of its ends.
    pub(super) fn length(self, part: Part, length: usize) -> Option<usize> {
        let rows = self.rows(part);
        (rows.start <= length && length <= rows.end).then(|| self.start(part) + length - rows.start)
    }

    /// The new place of the row at `index` of the new list.
    pub(super) fn walked_row(self, index: usize) -> Option<usize> {
        self.row(index, Part::Walked)
    }

    /// The new place of the element at `index` of the kept list. The body that holds the edit
    /// is the last element before its members, and is walked again.
    pub(super) fn kept_element(self, index: usize) -> Option<usize> {
        if index.checked_add(1)? == self.kept[1].0 {
            return self.start(Part::Kept(1)).checked_sub(1);
        }
        self.row(index, Part::Kept)
    }

    fn row(self, index: usize, part: fn(usize) -> Part) -> Option<usize> {
        let mut parts = (0..PARTS).map(part);
        let part = parts.find(|part| self.rows(*part).contains(&index))?;
        self.length(part, index)
    }
}

/// Joins the rows an edit left unchanged with the rows of the statements it changed, one list
/// after the other.
#[derive(Debug)]
pub(crate) struct Join {
    pub(super) place: Place,
    pub(super) bounds: std::vec::IntoIter<Bounds>,
}

impl Join {
    pub(super) fn new(place: Place, bounds: std::vec::IntoIter<Bounds>) -> Self {
        Self { place, bounds }
    }

    /// Puts the `kept` rows around the edited ones of the next list.
    pub(crate) fn rows<Row: Moved>(&mut self, rows: &mut Vec<Row>, kept: Vec<Row>) -> Option<()> {
        let bounds = self.bounds.next()?;
        let mut walked = std::mem::take(rows).into_iter();
        let mut kept = kept.into_iter();
        let mut taken = 0;
        rows.reserve(bounds.start(Part::Walked(PARTS)));
        for part in Part::all() {
            let range = bounds.rows(part);
            match part {
                Part::Walked(_) => {
                    for row in walked.by_ref().take(range.len()) {
                        crate::work::joining(rows.len())?;
                        rows.push(row);
                    }
                }
                Part::Kept(_) => {
                    kept.by_ref().take(range.start - taken).for_each(drop);
                    taken = range.end;
                    for row in kept.by_ref().take(range.len()) {
                        crate::work::joining(rows.len())?;
                        rows.push(row.moved(self.place)?);
                    }
                }
            }
        }
        Some(())
    }
}

/// Counts and joins the row lists of one struct. `values` are the fields that hold no list.
macro_rules! row_lists {
    (fit $rows:ident { $($list:ident),+ $(,)? } values $values:tt) => {
        $crate::extract::row_lists! { $rows { $($list),+ } values $values }
        impl $rows {
            fn fit_rows(&mut self) {
                $($crate::document::fit_rows(&mut self.$list);)+
            }
        }
    };
    ($rows:ident { $($list:ident),+ $(,)? } values { $($value:ident),* $(,)? }) => {
        impl $rows {
            /// Adds the length of every list, in the order [`Self::join`] takes them.
            pub(crate) fn lengths(&self, lengths: &mut Vec<usize>) {
                $(lengths.push(self.$list.len());)+
            }

            /// Puts the rows of `kept` that an edit left unchanged around the edited ones.
            pub(crate) fn join(
                &mut self,
                kept: Self,
                join: &mut $crate::extract::Join,
            ) -> Option<()> {
                let Self { $($list,)+ $($value: _,)* } = kept;
                $(join.rows(&mut self.$list, $list)?;)+
                Some(())
            }
        }
    };
}
pub(crate) use row_lists;

impl Moved for Arc<crate::SyntaxAttributes> {
    fn moved(self, place: Place) -> Option<Self> {
        if self.documentation_ranges.is_empty()
            && self.module_path.is_none()
            && self.python_overload.is_none()
        {
            return Some(self);
        }
        Arc::unwrap_or_clone(self).moved(place).map(Arc::new)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Inserting text before arithmetic moves the operation and both operands.
    #[test]
    fn python_number_rows_move_after_an_edit() {
        let before = "def use():\n    index = 1 + 2\n";
        let after = before.replacen("    index", "    pass\n    index", 1);
        let path = rift_core::ProjectPath::new("main.py").expect("path");
        let documents = [before, &after].map(|text| {
            crate::registry::provider_for_extension("py")
                .expect("provider")
                .analyze(
                    crate::SyntaxSource {
                        path: &path,
                        text,
                        identity: None,
                    },
                    crate::SyntaxLimits::default(),
                )
                .expect("Python source")
        });
        let rows = documents.each_ref().map(|document| {
            document
                .facts()
                .static_facts()
                .expect("facts")
                .python_operations()
                .iter()
                .filter(|operation| {
                    matches!(operation.kind, crate::PythonOperationKind::Number { .. })
                })
                .copied()
                .collect::<Vec<_>>()
        });
        assert_eq!(rows[0].len(), 3);
        let start = u64::try_from(before.find("    index").expect("index")).expect("offset");
        let place = Place {
            start: (0, 0),
            front_end: start,
            back: Some((start, start + 9)),
            ends: [(0, 0); 2 + SPINE_MAX],
        };
        let moved = rows[0]
            .iter()
            .copied()
            .map(|row| row.moved(place).expect("kept row"))
            .collect::<Vec<_>>();
        assert_eq!(moved, rows[1]);
    }
}
