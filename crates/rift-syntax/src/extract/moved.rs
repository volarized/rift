//! New places of rows whose text an edit left unchanged.

use std::sync::Arc;

use rift_protocol::read::{Documentation, EdgeKind, Signature, SymbolKind};

use crate::{ByteRange, RustPreludeMacros, ScopeRange, StaticFunctionContext};

/// Where a position of the old text lies in the new one, for rows of statements outside an edit.
///
/// Such a row names positions of its own statement, of the whole file, or of another statement
/// it was checked with. Only the last can lie inside the edit, and has no new place then.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Place {
    /// End of the last statement before the edit.
    pub(super) front_end: u64,
    /// Start of the first statement after the edit, in the old and in the new text.
    pub(super) back: Option<(u64, u64)>,
    /// Ends of the tree and of the text, in the old and in the new text.
    pub(super) ends: [(u64, u64); 2],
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
        if position <= self.front_end {
            return Some(position);
        }
        if let Some((old, new)) = self.back {
            return position.checked_sub(old)?.checked_add(new);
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
    crate::PythonPosition,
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
    }
    SyntaxExportBinding { kind, range, local, exported, source, container, type_only }
    HeritageEdge { from, target, kind }
    PythonClassCheck { name, annotation, holds }
    PythonDeletion { name, function, block }
    StaticAssignedCall { target, call, block }
    StaticAssignedObject { target, object, block }
    StaticBinding { name, scope, available_from, kind }
    StaticBodyMember { member, body, holder }
    StaticCall { range, callee_range, callee }
    StaticConditionalItem { range, attribute }
    StaticDeclaredReturn { owner, function, member, annotation }
    StaticInherentImpl { range, type_path }
    StaticMember { range, receiver, member }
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
    StaticRustMacroBarrier { item, scope, block, expands, prelude }
    StaticRustMacroCall { range, name }
    StaticRustMacroDefinition { name, item, scope }
    StaticRustUse { range, path, scope, glob, visibility }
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
    StaticCallee {
        Direct,
        Qualified,
        Constructor,
        Member { receiver, member },
        Unsupported,
    }
    StaticBindingKind {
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
        PythonNone,
        PythonElement { iterable, position },
        PythonUnpacked { value, position },
        PythonEmptyList,
        PythonMemberWrite { receiver },
        PythonGuard { annotation },
        PythonFunction { annotation, decorator },
        PythonModule { module },
        PythonGlobal,
        PythonNonlocal,
        RustUse { path },
        RustExternCrate { crate_name },
        RustReceiver { type_path },
        RustBlockType,
        RustTypeParameter,
        RustValue { initializer },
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

/// Bounds of one row list: how many rows each part of a walk had collected.
#[derive(Debug, Clone, Copy)]
pub(super) struct Bounds {
    /// Rows of the root alone, in the kept and in the new list.
    pub(super) root: (usize, usize),
    /// Kept rows up to the edited statements.
    pub(super) front: usize,
    /// Kept rows up to the statements after the edit.
    pub(super) back: usize,
    /// Rows of the new list, which holds the root and the edited statements.
    pub(super) edited: usize,
}

impl Bounds {
    /// The new place of an index of the kept list before the edit.
    pub(super) fn before(self, index: usize) -> Option<usize> {
        index.checked_sub(self.root.0)?.checked_add(self.root.1)
    }

    /// The place of an index of the new list between the kept rows.
    pub(super) fn within(self, index: usize) -> Option<usize> {
        index.checked_add(self.front.checked_sub(self.root.0)?)
    }

    /// The new place of an index of the kept list after the edit.
    pub(super) fn after(self, index: usize) -> Option<usize> {
        self.within(index.checked_sub(self.back)?.checked_add(self.edited)?)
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
        let before = bounds.front.checked_sub(bounds.root.0)?;
        let between = bounds.back.checked_sub(bounds.front)?;
        rows.reserve(kept.len().saturating_sub(between));
        let edited = rows.split_off(bounds.root.1);
        let mut kept = kept.into_iter().skip(bounds.root.0);
        for row in kept.by_ref().take(before) {
            rows.push(row.moved(self.place)?);
        }
        rows.extend(edited);
        for row in kept.skip(between) {
            rows.push(row.moved(self.place)?);
        }
        Some(())
    }
}

/// Counts and joins the row lists of one struct. `values` are the fields that hold no list.
macro_rules! row_lists {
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
