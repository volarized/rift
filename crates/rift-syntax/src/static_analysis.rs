//! Compact syntax evidence for source-based name resolution.

mod body_shift;
mod call_positions;
mod heritage_edges;
mod javascript;
mod python_edges;
mod rust;
pub use rust::{StaticRustPatternBinding, StaticRustPatternSource, StaticRustPatternStep};

pub(crate) use body_shift::{BodyShift, text as text_at};
pub use call_positions::{StaticCallLookup, StaticCallMatch};
pub use heritage_edges::HeritageEdge;
pub(crate) use javascript::keeps_documentation;
pub(crate) use rust::holds_binding_macro;

use rift_core::ReferenceRole;
use rift_error::{RiftError, errors};
use std::collections::BTreeSet;
use tree_sitter::{Language, Node};

use crate::extract::{Visited, byte_range};
use crate::{ByteRange, SyntaxLimits};

/// One authored call expression and its supported callee shape.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct StaticCall {
    /// Complete invocation range.
    pub range: ByteRange,
    /// Range of the complete authored callee.
    pub callee_range: ByteRange,
    /// Form of the callee.
    pub callee: StaticCallee,
}

/// Source evidence for an initializer generated from a decorated Python class.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct StaticPythonInitializer {
    /// The complete authored class declaration.
    pub class: ByteRange,
    /// The decorator expression naming the initializer generator.
    pub decorator: ByteRange,
    /// The single authored base class, when present.
    pub base: Option<ByteRange>,
    /// The annotated fields the class writes.
    pub fields: Vec<StaticPythonInitializerField>,
}

/// The authored name and annotation of one initializer field.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct StaticPythonInitializerField {
    /// The field's identifier.
    pub name: ByteRange,
    /// The field's type annotation.
    pub annotation: ByteRange,
}

/// One authored value access or type reference.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct StaticReference {
    /// Name or member expression naming the target.
    pub target: ByteRange,
    /// The source operation on that target.
    pub role: rift_core::ReferenceRole,
}

/// One written Rust path in a value expression or a pattern.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct StaticRustValueRead {
    /// Complete written path, including its qualifiers.
    pub range: ByteRange,
    /// Whether the path appears in a pattern.
    pub pattern: bool,
    /// Whether this is the single identifier of an ordinary let pattern.
    pub plain_let: bool,
}

/// One written Rust macro invocation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct StaticRustMacroCall {
    /// Complete authored invocation.
    pub range: ByteRange,
    /// Written macro name.
    pub name: ByteRange,
    /// Nonempty token tree, including its delimiters.
    pub arguments: Option<ByteRange>,
    /// Standard macro required for the expression facts, empty for an opaque call.
    pub expressions: RustPreludeMacros,
}

/// A Rust macro declaration's name, item and textual scope.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct StaticRustMacroDefinition {
    /// Written name of the declaration.
    pub name: ByteRange,
    /// Complete declaration. It becomes visible after this range.
    pub item: ByteRange,
    /// Source region that inherits the declaration.
    pub scope: crate::document::ScopeRange,
}

/// A Rust item or scope where expansion or module loading may introduce macros.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct StaticRustMacroBarrier {
    /// Item or statement with unknown macro effects.
    pub item: ByteRange,
    /// Source region whose textual macro scope the item can change.
    pub scope: crate::document::ScopeRange,
    /// Name of a module with an explicit outer `#[macro_use]`.
    pub macro_use: Option<ByteRange>,
    /// Whether the scope is a block rather than a module or the file. An item added to a
    /// block can take a name that code in the block reads from outside it.
    pub block: bool,
    /// Whether expansion at the item can also write items or bindings into the scope.
    /// A module declaration and its `macro_use` or `path` attributes change only which
    /// macros are in textual scope.
    pub expands: bool,
    /// Standard prelude macros that keep the item from expanding. An import or local
    /// macro of the same name replaces them, and the item then expands.
    pub prelude: RustPreludeMacros,
}

/// A set of standard prelude macros that Rust resolves by name, so an import or a local
/// macro definition can replace them: `test`, `bench`, `global_allocator`, `derive` and
/// the standard derives, and function-like macros with expression arguments.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(transparent)]
pub struct RustPreludeMacros(u64);

const _: () = assert!(
    RustPreludeMacros::DERIVES as usize
        + <crate::RustStandardDerive as strum::VariantArray>::VARIANTS.len()
        <= RustPreludeMacros::FUNCTIONS as usize
        && RustPreludeMacros::FUNCTIONS as usize
            + <crate::RustStandardMacro as strum::VariantArray>::VARIANTS.len()
            < u64::BITS as usize
);

impl RustPreludeMacros {
    /// The empty set.
    pub const NONE: Self = Self(0);
    /// Every prelude macro name, including all standard derives.
    pub const ALL: Self = Self(u64::MAX);
    const FUNCTIONS: u16 = 16;
    pub(crate) const EXPRESSIONS: Self = Self(u64::MAX << Self::FUNCTIONS);
    pub(crate) const STANDARD_ROOT: Self = Self(1 << 63);
    const DERIVES: u16 = 4;

    /// The prelude macro behind one attribute, if any.
    #[must_use]
    pub fn attribute(attribute: crate::RustAttribute) -> Self {
        use crate::RustAttribute as A;
        Self(match attribute {
            A::Test => 1,
            A::Bench => 1 << 1,
            A::GlobalAllocator => 1 << 2,
            A::Derive => 1 << 3,
            _ => 0,
        })
    }

    /// The prelude macro behind one standard derive.
    #[must_use]
    pub fn derive(derive: crate::RustStandardDerive) -> Self {
        Self(1 << (Self::DERIVES + derive as u16))
    }

    /// The prelude macro an authored name replaces, if any.
    #[must_use]
    pub fn named(name: &str) -> Self {
        let name = name.strip_prefix("r#").unwrap_or(name);
        if name == "std" {
            return Self::STANDARD_ROOT;
        }
        if let Some(function) = crate::RustStandardMacro::parse(name) {
            return Self(1 << (Self::FUNCTIONS + function as u16));
        }
        crate::RustAttribute::parse(name)
            .map(Self::attribute)
            .or_else(|| crate::RustStandardDerive::parse(name).map(Self::derive))
            .unwrap_or(Self::NONE)
    }

    /// Only attribute and derive names. Function-like macros defined in
    /// this file replace the prelude from their declaration onwards.
    #[must_use]
    pub const fn attributes_only(self) -> Self {
        Self(self.0 & !Self::EXPRESSIONS.0)
    }

    /// Adds every macro of `other`.
    pub fn insert(&mut self, other: Self) {
        self.0 |= other.0;
    }

    /// Every macro of either set.
    #[must_use]
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    /// Whether the two sets share a macro.
    #[must_use]
    pub const fn intersects(self, other: Self) -> bool {
        self.0 & other.0 != 0
    }
}

/// One named field in a Rust struct literal or pattern.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct StaticRustFieldSite {
    /// Written path of the struct or variant owning the field.
    pub owner: ByteRange,
    /// Written field label, including a shorthand name.
    pub field: ByteRange,
    /// Complete struct expression for a write. Patterns read the field.
    pub literal: Option<ByteRange>,
}

/// One Rust operator between two operands, or in front of one, that a type can implement.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct StaticRustOperator {
    /// The complete expression, including a closing index bracket.
    pub range: ByteRange,
    /// The original right operand, including any literal suffix.
    pub argument: Option<ByteRange>,
    /// Whether this expression forms part of a mutable place.
    pub mutable: bool,
    /// The written operator.
    pub token: ByteRange,
    /// The expression the left or only operand has its value from.
    pub left: ByteRange,
    /// The right operand.
    pub right: StaticRustOperand,
}

/// What stands to the right of a Rust operator.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum StaticRustOperand {
    /// Nothing: the operator stands in front of its only operand.
    Absent,
    /// A literal, whose type is a built-in one.
    Literal,
    /// An expression without a readable type.
    Unread,
    /// The operand has its value from this expression.
    Value {
        /// Range of the expression.
        value: ByteRange,
    },
}

/// One member expression with its original receiver and property spans.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct StaticMember {
    /// Complete member expression.
    pub range: ByteRange,
    /// Receiver expression.
    pub receiver: ByteRange,
    /// Literal property name; computed properties remain unknown.
    pub member: Option<ByteRange>,
}

/// What a list that ECMAScript source writes holds, and what its owner is.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
pub enum StaticListKind {
    /// The type arguments behind the name of a type. Behind the name of a type parameter
    /// stands its written default, or nothing without one.
    TypeArguments,
    /// The type arguments that a call, `new` or an element of JSX writes behind its callee.
    CalledTypeArguments,
    /// The names of the type parameters behind the name of a declaration.
    TypeParameters,
    /// The value arguments of a call or `new`, by the whole call.
    CallArguments,
    /// Types a documentation comment writes for a parameter, by its name.
    DocumentedType,
    /// The type that the written construct signature of a parameter gives, by its name.
    ConstructedType,
}

impl StaticListKind {
    /// Whether only the file that writes the list reads it.
    pub(crate) const fn is_read_locally(self) -> bool {
        match self {
            Self::CalledTypeArguments | Self::CallArguments | Self::DocumentedType => true,
            Self::TypeArguments | Self::TypeParameters | Self::ConstructedType => false,
        }
    }
}

/// A value expression whose class follows another written range.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct StaticValue {
    /// Complete expression.
    pub range: ByteRange,
    /// Value inside the expression.
    pub value: ByteRange,
    /// Other branch of a selection or a related range specific to the form.
    /// For an assertion or `satisfies`, the full written type if it describes
    /// only the expression, including any type arguments.
    pub alternative: Option<ByteRange>,
    /// Syntactic form of the expression.
    pub kind: StaticValueKind,
}

/// Forms that preserve or select a value's class.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum StaticValueKind {
    /// Parentheses preserve the inner value.
    Parenthesized,
    /// A non-null assertion preserves the inner value.
    NonNull,
    /// Awaiting selects the fulfilled value.
    Await,
    /// A namespace fulfilled by a fixed import call, optionally selecting one export.
    DynamicImport,
    /// A written Promise type argument.
    Promise,
    /// An async function's declaration name.
    Async,
    /// A written type assertion selects the stated type.
    Assertion,
    /// A satisfies expression preserves its value.
    Satisfies,
    /// A conditional requires equal branch classes.
    Conditional,
    /// Nullish coalescing requires equal non-null classes.
    Coalesce,
    /// Logical or requires equal non-null classes.
    Or,
    /// A property selected from an initializer.
    DestructuredValue,
    /// A property selected from a named parameter type.
    DestructuredType,
    /// A property type written in an inline parameter type.
    DestructuredInline,
    /// A loop binding takes an iterable's element.
    ForOf,
    /// A numeric subscript takes an array element.
    Index,
    /// A written array type and its element.
    ArrayElement,
    /// A written Map type's value argument.
    MapValue,
}

/// Authored names of two callable members assigned the same function.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct StaticMemberAlias {
    /// Name of the member on the outer assignment.
    pub name: ByteRange,
    /// Name of the member whose assignment holds the function.
    pub target: ByteRange,
}

/// A plain assignment that copies an authored `this` member to the same named member.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct StaticMemberCopy {
    /// Complete assignment expression.
    pub assignment: ByteRange,
    /// Member on the left of the assignment.
    pub target: ByteRange,
    /// Complete member expression on the right.
    pub value: ByteRange,
}

/// Syntactic form of the callee in a captured call.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum StaticCallee {
    /// Unqualified name.
    Direct,
    /// Language-qualified path.
    Qualified,
    /// Explicit constructor invocation.
    Constructor,
    /// Named member on a simple receiver.
    Member {
        /// Receiver expression.
        receiver: ByteRange,
        /// Member name.
        member: ByteRange,
    },
    /// Member of an object inside an unknown implicit receiver scope.
    JvmObject {
        /// Innermost object whose members precede the outer receiver.
        owner: ByteRange,
        /// Authored member name.
        member: ByteRange,
    },
    /// Computed or otherwise unsupported callee.
    Unsupported,
}

/// One name binding and the source interval in which it takes precedence.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct StaticBinding {
    /// Authored local name.
    pub name: ByteRange,
    /// Scope containing possible uses of the name.
    pub scope: ByteRange,
    /// First position where the binding can supply a target.
    pub available_from: u64,
    /// Evidence that may establish a target.
    pub kind: StaticBindingKind,
}

/// One direct call result assigned in an ECMAScript statement block.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct StaticAssignedCall {
    /// The written lexical target.
    pub target: ByteRange,
    /// The complete invocation assigned to the target.
    pub call: ByteRange,
    /// The authored statement block that contains the assignment directly.
    pub block: ByteRange,
}

/// One direct object literal assigned to a local name in an ECMAScript statement block.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct StaticAssignedObject {
    /// The written lexical target.
    pub target: ByteRange,
    /// The complete object literal assigned to the target.
    pub object: ByteRange,
    /// The authored statement block that contains the assignment directly.
    pub block: ByteRange,
}

/// One member of an ECMAScript object literal, type literal or class.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct StaticBodyMember {
    /// Complete member.
    pub member: ByteRange,
    /// Literal or class holding the member.
    pub body: ByteRange,
    /// Syntax element holding the whole literal or class after reading through parentheses,
    /// assertions and annotations. For a property with consecutive array elements, the
    /// containing array is the property's whole value. For direct object elements of an
    /// array written as a call argument, the call's argument list holds their array.
    pub holder: ByteRange,
}

/// A written object type that is one branch of a union owned by an alias or return type.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct StaticTypeUnionBranch {
    /// The written type alias or callable declaration.
    pub owner: ByteRange,
    /// The complete union within the alias value or callable return type.
    pub union: ByteRange,
    /// The individual object type in that union.
    pub branch: ByteRange,
}

/// Syntactic evidence held by one name binding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum StaticBindingKind {
    /// A Java or Kotlin import, retaining its authored target and import category.
    JvmImport {
        /// Qualified name written in the import.
        target: ByteRange,
        /// Whether the import ends in a wildcard.
        star: bool,
        /// Whether Java imports static members.
        member: bool,
    },
    /// A receiver with an explicitly written type.
    JvmReceiver {
        /// The authored base type of this binding.
        target: ByteRange,
        /// Java array dimensions on the type and declarator together.
        rank: usize,
    },
    /// The name range belongs to a local declaration.
    Local,
    /// The binding prevents lookup in an outer scope.
    Shadow,
    /// An inference name visible in the true branch of its conditional type.
    TypeScriptInference,
    /// A template, typedef or callback name declared in JavaScript documentation.
    JavaScriptTypeDeclaration,
    /// Statically named ESM import.
    JavaScriptImport {
        /// Unquoted module specifier.
        module: ByteRange,
        /// Imported name, or absent for the default export.
        export: Option<ByteRange>,
    },
    /// Statically named ECMAScript namespace import.
    JavaScriptEdgeNamespace {
        /// Unquoted module specifier.
        module: ByteRange,
    },
    /// Literal `CommonJS` import whose mode and `require` binding need verification.
    JavaScriptRequire {
        /// Authored identifier whose binding must be checked.
        require: ByteRange,
        /// Unquoted module specifier.
        module: ByteRange,
        /// Named property, or absent for the module value.
        export: Option<ByteRange>,
    },
    /// A type a JavaScript documentation comment imports from another module; it names
    /// that module's export where a type is written and is no value.
    JavaScriptTypeImport {
        /// Unquoted module specifier.
        module: ByteRange,
        /// Imported name.
        export: ByteRange,
    },
    /// An unchanged local variable initialized directly with a class expression.
    JavaScriptClassValue {
        /// Exact physical class body, excluding the initializer's heritage header.
        body: ByteRange,
    },
    /// A local variable initialized directly by a constructor.
    JavaScriptInstance {
        /// Constructor name.
        constructor: ByteRange,
    },
    /// A lexical `const` initialized directly by a constructor.
    JavaScriptConstInstance {
        /// Constructor name.
        constructor: ByteRange,
    },
    /// Statically named Python import.
    PythonImport {
        /// Authored module path.
        module: ByteRange,
        /// Imported name, absent for a module binding.
        export: Option<ByteRange>,
    },
    /// First receiver parameter of a Python method.
    PythonReceiver {
        /// Name of the enclosing class.
        class_name: ByteRange,
    },
    /// A Python binding with an authored type annotation.
    PythonAnnotation {
        /// Authored annotation expression.
        annotation: ByteRange,
    },
    /// A Python binding initialized by a named constructor call.
    PythonInstance {
        /// Authored constructor path, requiring static resolution.
        constructor: ByteRange,
    },
    /// A Python binding initialized by a named value.
    PythonAlias {
        /// Authored value path.
        value: ByteRange,
    },
    /// A Python name assigned the `None` literal.
    PythonNone {
        /// The branch that holds the assignment, when another one can run in its place.
        branch: Option<PythonBranch>,
    },
    /// A Python `for` target, in a loop or a comprehension, bound to each element of the
    /// iterated value or to one part of it.
    PythonElement {
        /// Authored iterated expression.
        iterable: ByteRange,
        /// Place of the name in the target, absent for a target of one name.
        position: Option<PythonPosition>,
    },
    /// A Python assignment target bound to one part of the assigned value.
    PythonUnpacked {
        /// Authored value: a name, a member or a call.
        value: ByteRange,
        /// Place of the target among the targets.
        position: PythonPosition,
    },
    /// A Python name assigned an empty list literal.
    PythonEmptyList,
    /// A write to a Python member slot, separate from lexical bindings.
    PythonMemberWrite {
        /// Authored receiver of the assignment target.
        receiver: ByteRange,
    },
    /// A Python function with an authored return annotation.
    PythonFunction {
        /// Authored return annotation.
        annotation: ByteRange,
        /// Single identifier decorator, absent for other decorator forms.
        decorator: Option<ByteRange>,
        /// What a call gives of the annotated type.
        result: PythonResult,
    },
    /// Dotted Python module import without a local alias.
    PythonModule {
        /// Complete imported module path.
        module: ByteRange,
    },
    /// A Python name declared in the module scope.
    PythonGlobal,
    /// A Python name declared in an enclosing function scope.
    PythonNonlocal,
    /// Explicit Rust use path.
    RustUse {
        /// Imported path before a local alias.
        path: ByteRange,
    },
    /// Authored Rust crate binding.
    RustExternCrate {
        /// Authored crate name, or `self` for the current crate.
        crate_name: ByteRange,
    },
    /// Local Rust binding with an authored receiver type.
    RustReceiver {
        /// Authored type or constructor path.
        type_path: ByteRange,
    },
    /// The name of a type item bound inside a Rust block.
    RustBlockType,
    /// Rust type parameter whose declared bounds remain in its lexical scope.
    RustTypeParameter,
    /// Local Rust value whose initializer can establish its declared return owner.
    RustValue {
        /// Authored initializer expression.
        initializer: ByteRange,
        /// Whether the local can be changed through a mutable borrow.
        mutable: bool,
    },
}

/// What the call of a Python function gives of the type it is annotated with.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum PythonResult {
    /// A value of the type.
    Value,
    /// A coroutine: only `await` gives a value of the type.
    Coroutine,
    /// Either one: a decorator can put a plain function in place of an `async` one.
    Unknown,
}

/// One branch of a Python `if`, or one `except` of a `try`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PythonBranch {
    /// The statement with all its branches.
    pub statement: ByteRange,
    /// The branch.
    pub clause: ByteRange,
}

impl PythonBranch {
    /// Whether `range` stands in a branch that runs in place of this one, or in the `try`
    /// that this one follows.
    #[must_use]
    pub fn is_beside(self, range: ByteRange) -> bool {
        self.statement.encloses(range) && !self.clause.encloses(range)
    }
}

/// Place of one name in a Python target that unpacks a value without a starred name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PythonPosition {
    /// Zero-based place of the name.
    pub index: u32,
    /// Number of parts the target unpacks.
    pub count: u32,
}

/// One named export forwarded directly from another module.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct StaticReexport {
    /// Name visible to consumers of this module.
    pub name: ByteRange,
    /// Unquoted module specifier.
    pub module: ByteRange,
    /// Name visible in the source module.
    pub export: ByteRange,
}

/// One Rust use path, including its enclosing groups.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct StaticRustUse {
    /// Leaf path or wildcard range.
    pub range: ByteRange,
    /// Each group prefix followed by the leaf path.
    pub path: Vec<ByteRange>,
    /// Scope where the import applies.
    pub scope: crate::document::ScopeRange,
    /// Whether the path imports every visible member.
    pub glob: bool,
    /// A named import can replace a standard expression macro throughout its scope.
    pub shadow: RustPreludeMacros,
    /// Authored visibility on the use declaration; absent for a private import.
    pub visibility: Option<ByteRange>,
}

/// One Rust implementation and the type its methods belong to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct StaticInherentImpl {
    /// Authored implementation range.
    pub range: ByteRange,
    /// Type path on the implementation header.
    pub type_path: ByteRange,
}

/// One Rust configuration attribute and the item whose presence it controls.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct StaticConditionalItem {
    /// Item or enclosing body controlled by the attribute.
    pub range: ByteRange,
    /// Authored configuration attribute, including its delimiters.
    pub attribute: ByteRange,
}

impl StaticConditionalItem {
    /// The row moved through `shift`, or `None` when an end lies inside the edit.
    fn shifted(&self, shift: crate::EditShift) -> Option<Self> {
        Some(Self {
            range: shift.range(self.range)?,
            attribute: shift.text(self.attribute)?,
        })
    }
}

impl StaticInherentImpl {
    /// The row moved through `shift`, or `None` when an end lies inside the edit.
    fn shifted(&self, shift: crate::EditShift) -> Option<Self> {
        Some(Self {
            range: shift.range(self.range)?,
            type_path: shift.text(self.type_path)?,
        })
    }
}

impl StaticRustUse {
    /// The row moved through `shift`, or `None` when an end lies inside the edit.
    fn shifted(&self, shift: crate::EditShift) -> Option<Self> {
        Some(Self {
            range: shift.range(self.range)?,
            path: self
                .path
                .iter()
                .map(|range| shift.text(*range))
                .collect::<Option<Vec<_>>>()?,
            scope: shift.scope(self.scope)?,
            glob: self.glob,
            shadow: self.shadow,
            visibility: match self.visibility {
                Some(range) => Some(shift.text(range)?),
                None => None,
            },
        })
    }
}

impl StaticRustMacroBarrier {
    /// Whether this is an item or a statement of a block that lies in `body`, whose expansion
    /// can write anything into that block, such as a macro call.
    fn is_block_expansion(&self, body: ByteRange) -> bool {
        self.block
            && self.expands
            && self.prelude == RustPreludeMacros::NONE
            && body.encloses(self.item)
            && matches!(self.scope, crate::document::ScopeRange::Inner(scope) if body.encloses(scope))
    }

    /// The row moved through `shift`, or `None` when an end lies inside the edit.
    fn shifted(&self, shift: crate::EditShift) -> Option<Self> {
        Some(Self {
            item: shift.range(self.item)?,
            scope: shift.scope(self.scope)?,
            macro_use: shift.optional(self.macro_use)?,
            ..*self
        })
    }
}

impl StaticRustMacroDefinition {
    /// The row moved through `shift`, or `None` when an end lies inside the edit.
    fn shifted(&self, shift: crate::EditShift) -> Option<Self> {
        Some(Self {
            name: shift.text(self.name)?,
            item: shift.range(self.item)?,
            scope: shift.scope(self.scope)?,
        })
    }
}

impl StaticBinding {
    /// Whether this is a `let` binding row (`Shadow`, `RustValue`) lying with its scope and
    /// evidence inside `body` of `source`, and not named `std`.
    fn is_body_local(&self, source: &str, body: ByteRange) -> bool {
        let within = |range: ByteRange| body.start <= range.start && range.end <= body.end;
        let evidence = match self.kind {
            StaticBindingKind::Shadow => true,
            StaticBindingKind::RustValue { initializer, .. } => within(initializer),
            _ => false,
        };
        let name = usize::try_from(self.name.start)
            .ok()
            .zip(usize::try_from(self.name.end).ok())
            .and_then(|(start, end)| source.get(start..end));
        evidence
            && within(self.name)
            && within(self.scope)
            && body.start <= self.available_from
            && self.available_from <= body.end
            && name.is_some_and(|name| name.strip_prefix("r#").unwrap_or(name) != "std")
    }

    /// The row moved through `shift`, or `None` when a position lies inside the edit.
    fn shifted(&self, shift: crate::EditShift) -> Option<Self> {
        Some(Self {
            name: shift.text(self.name)?,
            scope: shift.range(self.scope)?,
            available_from: shift.position(self.available_from)?,
            kind: self.kind.shifted(shift)?,
        })
    }
}

impl StaticBindingKind {
    /// The evidence moved through `shift`, or `None` when a range end lies inside the edit.
    fn shifted(self, shift: crate::EditShift) -> Option<Self> {
        let range = |range: ByteRange| shift.range(range);
        Some(match self {
            Self::JavaScriptImport { module, export } => Self::JavaScriptImport {
                module: range(module)?,
                export: shift.optional(export)?,
            },
            Self::JavaScriptEdgeNamespace { module } => Self::JavaScriptEdgeNamespace {
                module: range(module)?,
            },
            Self::JavaScriptRequire {
                require,
                module,
                export,
            } => Self::JavaScriptRequire {
                require: range(require)?,
                module: range(module)?,
                export: shift.optional(export)?,
            },
            Self::JavaScriptTypeImport { module, export } => Self::JavaScriptTypeImport {
                module: range(module)?,
                export: range(export)?,
            },
            Self::JavaScriptClassValue { body } => {
                Self::JavaScriptClassValue { body: range(body)? }
            }
            Self::JavaScriptInstance { constructor } => Self::JavaScriptInstance {
                constructor: range(constructor)?,
            },
            Self::JavaScriptConstInstance { constructor } => Self::JavaScriptConstInstance {
                constructor: range(constructor)?,
            },
            Self::PythonImport { .. }
            | Self::PythonReceiver { .. }
            | Self::PythonAnnotation { .. }
            | Self::PythonInstance { .. }
            | Self::PythonAlias { .. }
            | Self::PythonElement { .. }
            | Self::PythonUnpacked { .. }
            | Self::PythonNone { .. }
            | Self::PythonMemberWrite { .. }
            | Self::PythonFunction { .. }
            | Self::PythonModule { .. } => {
                return self.shifted_python(shift);
            }
            Self::JvmImport {
                target,
                star,
                member,
            } => Self::JvmImport {
                target: range(target)?,
                star,
                member,
            },
            Self::JvmReceiver { target, rank } => Self::JvmReceiver {
                target: range(target)?,
                rank,
            },
            Self::RustUse { .. }
            | Self::RustExternCrate { .. }
            | Self::RustReceiver { .. }
            | Self::RustValue { .. } => self.rust_shifted(shift)?,
            Self::Local
            | Self::Shadow
            | Self::TypeScriptInference
            | Self::JavaScriptTypeDeclaration
            | Self::PythonEmptyList
            | Self::PythonGlobal
            | Self::PythonNonlocal
            | Self::RustBlockType
            | Self::RustTypeParameter => self,
        })
    }

    /// The ranges of a Rust binding moved through `shift`, as [`Self::shifted`] does.
    fn rust_shifted(self, shift: crate::EditShift) -> Option<Self> {
        let range = |range: ByteRange| shift.range(range);
        Some(match self {
            Self::RustUse { path } => Self::RustUse { path: range(path)? },
            Self::RustExternCrate { crate_name } => Self::RustExternCrate {
                crate_name: shift.text(crate_name)?,
            },
            Self::RustReceiver { type_path } => Self::RustReceiver {
                type_path: range(type_path)?,
            },
            Self::RustValue {
                initializer,
                mutable,
            } => Self::RustValue {
                initializer: range(initializer)?,
                mutable,
            },
            _ => return None,
        })
    }

    /// The evidence of a Python binding that names positions, moved as [`Self::shifted`] says.
    fn shifted_python(self, shift: crate::EditShift) -> Option<Self> {
        let range = |range: ByteRange| shift.range(range);
        Some(match self {
            Self::PythonImport { module, export } => Self::PythonImport {
                module: range(module)?,
                export: shift.optional(export)?,
            },
            Self::PythonReceiver { class_name } => Self::PythonReceiver {
                class_name: range(class_name)?,
            },
            Self::PythonAnnotation { annotation } => Self::PythonAnnotation {
                annotation: range(annotation)?,
            },
            Self::PythonInstance { constructor } => Self::PythonInstance {
                constructor: range(constructor)?,
            },
            Self::PythonAlias { value } => Self::PythonAlias {
                value: range(value)?,
            },
            Self::PythonElement { iterable, position } => Self::PythonElement {
                iterable: range(iterable)?,
                position,
            },
            Self::PythonUnpacked { value, position } => Self::PythonUnpacked {
                value: range(value)?,
                position,
            },
            Self::PythonNone { branch } => Self::PythonNone {
                branch: match branch {
                    Some(branch) => Some(PythonBranch {
                        statement: range(branch.statement)?,
                        clause: range(branch.clause)?,
                    }),
                    None => None,
                },
            },
            Self::PythonMemberWrite { receiver } => Self::PythonMemberWrite {
                receiver: range(receiver)?,
            },
            Self::PythonFunction {
                annotation,
                decorator,
                result,
            } => Self::PythonFunction {
                annotation: range(annotation)?,
                decorator: shift.optional(decorator)?,
                result,
            },
            Self::PythonModule { module } => Self::PythonModule {
                module: range(module)?,
            },
            _ => return None,
        })
    }
}

/// One simple parameter of function-like syntax, by position.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct StaticParameter {
    /// The function, method, signature or function type that declares the parameter.
    pub function: ByteRange,
    /// Name of the declaration that function belongs to, when it has one.
    pub owner: Option<ByteRange>,
    /// Zero-based position in the parameter list.
    pub index: u32,
    /// The parameter's name.
    pub name: ByteRange,
}

/// One named type a function's declared return type writes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct StaticDeclaredReturn {
    /// Name of the declaration the function belongs to.
    pub owner: ByteRange,
    /// The function or signature that writes the return type.
    pub function: ByteRange,
    /// The member of an inline object type this entry types; absent for the whole type.
    pub member: Option<ByteRange>,
    /// The named type written for the return value or for that member.
    pub annotation: ByteRange,
}

/// The written place that types a function value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum StaticFunctionContext {
    /// The function initializes the declaration with this name.
    Initializer(ByteRange),
    /// The function is an argument of a call.
    Argument {
        /// Complete invocation range.
        call: ByteRange,
        /// Zero-based argument position.
        index: u32,
    },
    /// The function is returned by this enclosing function.
    Returned(ByteRange),
}

/// What one `return` of an ECMAScript function gives.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum StaticReturn {
    /// No value that has members: `return;`, `return null` or `return undefined`.
    Nothing,
    /// This object literal.
    Object(ByteRange),
    /// An instance of the class written here, from a function that states no result type.
    Instance(ByteRange),
    /// Any other value.
    Other,
}

impl StaticReturn {
    /// The object literal that is returned.
    #[must_use]
    pub const fn object(self) -> Option<ByteRange> {
        match self {
            Self::Object(object) => Some(object),
            Self::Nothing | Self::Instance(_) | Self::Other => None,
        }
    }

    /// The class of the instance that is returned, as written.
    pub(crate) const fn instance(self) -> Option<ByteRange> {
        match self {
            Self::Instance(class) => Some(class),
            Self::Nothing | Self::Object(_) | Self::Other => None,
        }
    }

    /// The part of the source that the value names.
    pub(crate) const fn range(self) -> Option<ByteRange> {
        match self {
            Self::Object(range) | Self::Instance(range) => Some(range),
            Self::Nothing | Self::Other => None,
        }
    }
}

/// An unannotated function parameter in an object literal assigned to a typed member.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct StaticMemberCallback {
    /// The parameter that takes its type from the assignment.
    pub parameter: ByteRange,
    /// The assigned property of the asserted receiver.
    pub property: ByteRange,
    /// The function-valued member of the assigned object literal.
    pub callback: ByteRange,
    /// The named type asserted on the receiver.
    pub asserted: ByteRange,
    /// The second named type when the receiver is asserted to an intersection.
    pub intersection: Option<ByteRange>,
}

/// A direct `CommonJS` default write whose wrapper uses were checked in the same file.
/// A literal default has no authored local initializer in this witness.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct StaticCommonJsExport {
    /// The complete default assignment.
    pub assignment: ByteRange,
    /// The surrounding assignment also updates the original `exports` binding.
    pub synchronized: bool,
    /// Binding names that the exports use and direct module declarations initialize.
    pub initialized: Vec<ByteRange>,
    /// The physical right-hand side of a checked direct object literal assignment.
    pub literal: Option<ByteRange>,
    /// The physical function expression of a checked direct anonymous callable assignment.
    pub anonymous_callable: Option<ByteRange>,
}

impl StaticCommonJsExport {
    fn ranges_valid(&self, valid: impl Fn(ByteRange) -> bool) -> bool {
        valid(self.assignment)
            && self.anonymous_callable.is_none_or(|callable| {
                valid(callable)
                    && contains(self.assignment, callable)
                    && !self.synchronized
                    && self.literal.is_none()
                    && self.initialized.is_empty()
            })
            && self.literal.is_none_or(|literal| {
                valid(literal)
                    && contains(self.assignment, literal)
                    && !self.synchronized
                    && self.initialized.is_empty()
            })
            && self.initialized.iter().copied().all(valid)
            && self.initialized.windows(2).all(|pair| pair[0] < pair[1])
    }
}

/// A direct type annotation use with its written generic binding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct StaticRustGenericReference {
    /// Original use token.
    pub range: ByteRange,
    /// Original generic declaration token.
    pub binding: ByteRange,
    /// The role the token has in the type annotation.
    pub role: ReferenceRole,
}

/// A JVM parameter's element type and total array rank.
pub type JvmParameter = (ByteRange, usize);

/// Collections retained by static syntax capture.
#[derive(Debug, Clone, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub struct StaticFactsParts {
    /// Parser errors and positions of missing tokens in Rust source.
    pub unread_places: Vec<ByteRange>,
    /// Authored JVM calls and their argument expressions, ordered by start and end.
    pub jvm_arguments: Vec<(ByteRange, Vec<ByteRange>)>,
    /// JVM methods and each parameter's base type and array rank, in source order.
    pub jvm_methods: Vec<(ByteRange, Vec<JvmParameter>)>,
    /// Whether ECMAScript syntax requires module interpretation without an explicit mode.
    pub javascript_module_syntax: bool,
    /// Assignments to `module.exports` or a computed key of `module` that run while the file
    /// does, in no function called later, and whether no condition encloses them.
    pub commonjs_writes: Vec<(ByteRange, bool)>,
    /// Unbound module sites, their literal interiors if fixed, and whether they call require.
    pub unbound_imports: Vec<(ByteRange, Option<ByteRange>, bool)>,
    /// Object mutation calls, their receivers and the keys they can replace.
    pub object_writes: Vec<(ByteRange, ByteRange, Option<ByteRange>)>,
    /// Source a `return` can skip: from the first one of the file, or of an immediately
    /// called function, to that function's end.
    pub skippable: Vec<ByteRange>,
    /// Whether an ECMAScript import or export statement stands directly in the source file.
    pub javascript_module_statement: bool,
    /// Quoted relative specifiers of TypeScript imports in the source file.
    pub typescript_module_imports: Vec<ByteRange>,
    /// Literal specifier interiors of ECMAScript dynamic import expressions.
    pub javascript_dynamic_imports: Vec<ByteRange>,
    /// Local names of ECMAScript imports that take the type of the name alone:
    /// `import type { Shape }` and `import { type Shape }`.
    pub type_imports: Vec<ByteRange>,
    /// The single direct default write in a file with closed `CommonJS` wrapper uses.
    pub commonjs_export: Option<StaticCommonJsExport>,
    /// Whether an unshadowed wrapper assigns an expression directly at the file root.
    pub commonjs_expression_export: bool,
    /// Value accesses and type references.
    pub references: Vec<StaticReference>,
    /// Type expressions written inside JavaScript documentation comments.
    pub javascript_documented_types: Vec<ByteRange>,
    /// Receiver and property spans for member expressions.
    pub members: Vec<StaticMember>,
    /// Value expressions collected during the syntax walk.
    pub values: Vec<StaticValue>,
    /// Callable member aliases established from assignment chains.
    pub member_aliases: Vec<StaticMemberAlias>,
    /// Declaration names and their explicit named type annotations.
    pub declared_types: Vec<(ByteRange, ByteRange)>,
    /// The lists ECMAScript source writes, by their owner, each with its parts in order.
    pub written_lists: Vec<(ByteRange, StaticListKind, Vec<ByteRange>)>,
    /// Type declaration names whose own shape is a signature: a call signature or
    /// function type (`false`), or a construct signature or constructor type (`true`).
    pub type_signatures: Vec<(ByteRange, bool)>,
    /// Simple parameters of functions, signatures and function types.
    pub parameters: Vec<StaticParameter>,
    /// Bindings of written object and array parameters in JavaScript function values.
    pub callback_pattern_parameters: Vec<StaticParameter>,
    /// Declaration names whose written type is a function type, with that type.
    pub function_types: Vec<(ByteRange, ByteRange)>,
    /// Function-like syntax and the named type its return annotation writes.
    pub return_types: Vec<(ByteRange, ByteRange)>,
    /// Function values and the written place that types them.
    pub function_contexts: Vec<(ByteRange, StaticFunctionContext)>,
    /// Parameters typed by an object literal's assignment to a member.
    pub member_callbacks: Vec<StaticMemberCallback>,
    /// Names of type and property declarations with their explicit object type bodies.
    pub member_type_shapes: Vec<(ByteRange, ByteRange)>,
    /// Declared return types by the name of the declaration the function belongs to.
    pub declared_returns: Vec<StaticDeclaredReturn>,
    /// Names bound from a call: the bound name, the key it is destructured by (absent when
    /// the name takes the whole result) and the call.
    pub destructured: Vec<(ByteRange, Option<ByteRange>, ByteRange)>,
    /// Written property keys in JavaScript object patterns bound directly from a call.
    pub call_object_selectors: Vec<(ByteRange, ByteRange)>,
    /// Runtime function expressions and their enclosing value ranges.
    pub function_values: Vec<(ByteRange, ByteRange)>,
    /// Direct JavaScript arrow initializers with written defaulted or rest parameters.
    pub javascript_wrapped_arrow_bodies: Vec<(ByteRange, ByteRange)>,
    /// Explicit object properties written in parameter defaults.
    pub javascript_default_properties: Vec<ByteRange>,
    /// Function expressions that establish their own receiver.
    pub function_scopes: Vec<ByteRange>,
    /// Static class initialization blocks.
    pub static_blocks: Vec<ByteRange>,
    /// Class and implementation headers.
    pub heritage_edges: Vec<HeritageEdge>,
    /// Authored calls.
    pub calls: Vec<StaticCall>,
    /// Lexical bindings.
    pub bindings: Vec<StaticBinding>,
    /// Explicit re-exports.
    pub reexports: Vec<StaticReexport>,
    /// Assignment targets.
    pub assignments: Vec<ByteRange>,
    /// Direct call-result assignments and the blocks that contain them.
    pub assigned_calls: Vec<StaticAssignedCall>,
    /// Direct object assignments and the blocks that contain them.
    pub assigned_objects: Vec<StaticAssignedObject>,
    /// Name and member targets of assignments whose value is a function written in place.
    pub function_writes: Vec<ByteRange>,
    /// Plain assignments copying a member from `this`.
    pub member_copies: Vec<StaticMemberCopy>,
    /// Declaration names whose written type is an array, with the named element type.
    pub element_types: Vec<(ByteRange, ByteRange)>,
    /// Declarations whose function writes an array return type, with the named element
    /// type: the owning declaration's name and the element type.
    pub element_returns: Vec<(ByteRange, ByteRange)>,
    /// Functions written as members of an object literal, with that literal: `this` inside
    /// them is the literal.
    pub object_members: Vec<(ByteRange, ByteRange)>,
    /// Members written in an ECMAScript object literal, type literal or class.
    pub body_members: Vec<StaticBodyMember>,
    /// Object branches of unions in wrapped aliases and callable return types.
    pub typescript_union_branches: Vec<StaticTypeUnionBranch>,
    /// What each `return` of a function gives, by the name of the declaration the function
    /// belongs to.
    pub returned_values: Vec<(ByteRange, StaticReturn)>,
    /// Returned JavaScript objects with only written bare named properties.
    pub plain_return_objects: Vec<ByteRange>,
    /// Named function and literal body for each written object branch of a conditional return.
    pub returned_branch_objects: Vec<(ByteRange, ByteRange)>,
    /// Declared names whose initializer is an object literal that ends in a spread of a
    /// name, with that spread name: `const o = { a: 1, ...base }` gives `(o, base)`.
    pub spread_values: Vec<(ByteRange, ByteRange)>,
    /// Class fields and members written through `this` whose value is a `new` expression
    /// written in place, with that expression: `this.bus = new Bus()` gives `(bus, new Bus())`.
    pub constructed_members: Vec<(ByteRange, ByteRange)>,
    /// Names of class fields declared without a value.
    pub valueless_fields: Vec<ByteRange>,
    /// Scopes with unsupported binding shapes.
    pub unsupported_bindings: Vec<ByteRange>,
    /// Rust use paths.
    pub rust_uses: Vec<StaticRustUse>,
    /// Rust value paths and named pattern terminals.
    pub rust_value_reads: Vec<StaticRustValueRead>,
    /// Rust value paths written directly as call arguments.
    pub rust_argument_value_reads: Vec<ByteRange>,
    /// Direct uses of generic parameters in type annotations.
    pub rust_generic_references: Vec<StaticRustGenericReference>,
    /// Written crate-root tokens in paths.
    pub rust_crate_paths: Vec<ByteRange>,
    /// Written crate-root tokens in restricted visibility.
    pub rust_crate_visibility: Vec<ByteRange>,
    /// Written relative paths and visibility qualifiers naming the immediate parent.
    pub rust_parent_module_references: Vec<ByteRange>,
    /// Hoisted block-local value names with their scopes.
    pub rust_local_values: Vec<(ByteRange, ByteRange)>,
    /// Block-local type and module items with their lexical blocks.
    pub rust_local_types: Vec<(ByteRange, ByteRange)>,
    /// Rust field labels in struct literals and patterns.
    pub rust_field_sites: Vec<StaticRustFieldSite>,
    /// Rust macro calls with a written crate-root qualifier.
    pub rust_root_macro_calls: Vec<StaticRustMacroCall>,
    /// Rust macro calls with a single unqualified name.
    pub rust_textual_macro_calls: Vec<StaticRustMacroCall>,
    /// Rust macro declarations with their textual scopes.
    pub rust_macro_definitions: Vec<StaticRustMacroDefinition>,
    /// Items and scopes where expansion or module loading may introduce macros.
    pub rust_macro_barriers: Vec<StaticRustMacroBarrier>,
    /// Sorted `let mut` declarations named as plain locals in a file whose prelude
    /// attributes another file of the crate can replace.
    pub rust_mutable_locals: Vec<ByteRange>,
    /// Prelude macros that crate-root `extern crate` items replace in every file of a
    /// crate whose root this file is: through the `macro_use` prelude, or by giving
    /// another crate the extern prelude name `std`, `core` or `alloc`.
    pub rust_crate_prelude: RustPreludeMacros,
    /// Prelude macros that an import or a macro definition of this file replaces,
    /// wherever it appears in the file.
    pub rust_file_prelude: RustPreludeMacros,
    /// Authored Rust implementations.
    pub inherent_impls: Vec<StaticInherentImpl>,
    /// Items whose admission depends on Rust configuration.
    pub conditional_items: Vec<StaticConditionalItem>,
    /// Rust path calls and the range of their first argument, which selects the
    /// implementation of a `Trait::method(value, ..)` call.
    pub receiver_arguments: Vec<(ByteRange, ByteRange)>,
    /// Python, JavaScript and TypeScript loop statements, whose bodies run again after their
    /// later statements.
    pub loops: Vec<ByteRange>,
    /// Python lambda, comprehension and generator expression scopes, whose bodies can run
    /// after later statements of the enclosing scope.
    pub expression_scopes: Vec<ByteRange>,
    /// Python scopes and the parts of each that the enclosing scope evaluates. Includes
    /// function defaults evaluated outside the type parameter scope, and for a loop its
    /// iterable and its `else`, which run once.
    pub evaluated_outside: Vec<(ByteRange, ByteRange)>,
    /// Python names deleted in a function, with the function and the block that deletes them.
    pub python_deletions: Vec<PythonDeletion>,
    /// Plain Python reads paired with their earlier binding name in the same function.
    pub python_local_reads: Vec<(ByteRange, ByteRange)>,
    /// Plain reads in a nested Python function paired with an earlier outer local name.
    pub python_captured_local_reads: Vec<(ByteRange, ByteRange)>,
    /// Reads of a Python method receiver paired with its parameter name.
    pub python_receiver_reads: Vec<(ByteRange, ByteRange)>,
    /// Reads of Python variadic parameters paired with their declared names.
    pub python_variadic_reads: Vec<(ByteRange, ByteRange)>,
    /// Plain reads that an enclosing Python comprehension may bind.
    pub python_comprehension_reads: Vec<ByteRange>,
    /// Authored class fields for a possible generated Python initializer.
    pub python_initializers: Vec<StaticPythonInitializer>,
    /// The call and keyword name ranges of Python keyword arguments.
    pub python_keyword_arguments: Vec<(ByteRange, ByteRange)>,
    /// Python names checked for a non-`None` value and the bodies the checks admit.
    pub non_none_guards: Vec<(ByteRange, ByteRange)>,
    /// Python `isinstance` checks of a plain name, and `instanceof` checks of a name or member.
    pub class_checks: Vec<PythonClassCheck>,
    /// The values Python functions without a return annotation return, by the function name.
    pub python_returns: Vec<PythonReturn>,
    /// The Python expressions inside values and receivers that are no name, attribute or call.
    pub python_operations: Vec<PythonOperation>,
    /// Rust calls with a closure argument and the range of every argument in order, which
    /// relate the closure's parameters to the callee's declared parameters.
    pub closure_calls: Vec<(ByteRange, Vec<ByteRange>)>,
    /// Rust `if` and `match` expressions a receiver or a local has its value from, in source
    /// order, with the expression each branch that gives a value takes it from.
    pub rust_branch_values: Vec<(ByteRange, Vec<ByteRange>)>,
    /// Parsed argument expressions, parameter types and generic lists.
    pub rust_lists: Vec<(ByteRange, Vec<ByteRange>)>,
    /// Rust operators with a readable left operand that is no literal.
    pub rust_operators: Vec<StaticRustOperator>,
    /// Rust pattern paths and complete annotations, retained before releasing the tree.
    pub rust_pattern_bindings: Vec<StaticRustPatternBinding>,
}

crate::extract::row_lists! {
    fit StaticFactsParts {
        jvm_arguments,
        jvm_methods,
        commonjs_writes,
        unbound_imports,
        object_writes,
        skippable,
        typescript_module_imports,
        javascript_dynamic_imports,
        type_imports,
        references,
        javascript_documented_types,
        members,
        values,
        member_aliases,
        declared_types,
        written_lists,
        type_signatures,
        parameters,
        callback_pattern_parameters,
        function_types,
        return_types,
        function_contexts,
        member_callbacks,
        member_type_shapes,
        declared_returns,
        destructured,
        call_object_selectors,
        function_values,
        javascript_wrapped_arrow_bodies,
        javascript_default_properties,
        function_scopes,
        static_blocks,
        heritage_edges,
        calls,
        bindings,
        reexports,
        assignments,
        assigned_calls,
        assigned_objects,
        function_writes,
        member_copies,
        element_types,
        element_returns,
        object_members,
        body_members,
        typescript_union_branches,
        returned_values,
        plain_return_objects,
        returned_branch_objects,
        spread_values,
        constructed_members,
        valueless_fields,
        unread_places,
        unsupported_bindings,
        rust_uses,
        rust_value_reads,
        rust_argument_value_reads,
        rust_generic_references,
        rust_crate_paths,
        rust_crate_visibility,
        rust_parent_module_references,
        rust_local_values,
        rust_local_types,
        rust_field_sites,
        rust_root_macro_calls,
        rust_textual_macro_calls,
        rust_macro_definitions,
        rust_macro_barriers,
        rust_mutable_locals,
        inherent_impls,
        conditional_items,
        receiver_arguments,
        loops,
        expression_scopes,
        evaluated_outside,
        python_deletions,
        python_local_reads,
        python_captured_local_reads,
        python_receiver_reads,
        python_variadic_reads,
        python_comprehension_reads,
        python_initializers,
        python_keyword_arguments,
        non_none_guards,
        class_checks,
        python_returns,
        python_operations,
        closure_calls,
        rust_branch_values,
        rust_lists,
        rust_operators,
        rust_pattern_bindings,
    } values {
        javascript_module_syntax,
        javascript_module_statement,
        commonjs_export,
        commonjs_expression_export,
        rust_crate_prelude,
        rust_file_prelude,
    }
}

/// One condition in order of item start. When its item ends too early for a
/// lookup, skip to the last earlier item extending past its end.
#[derive(Debug)]
struct ConditionPosition {
    item: usize,
    /// Length of the prefix to keep, zero when no earlier item extends past this one.
    earlier: usize,
}

impl ConditionPosition {
    fn index(items: &[StaticConditionalItem]) -> Box<[Self]> {
        let mut positions = (0..items.len())
            .map(|item| Self { item, earlier: 0 })
            .collect::<Vec<_>>();
        positions.sort_unstable_by_key(|row| {
            let range = items[row.item].range;
            (range.start, std::cmp::Reverse(range.end))
        });
        for index in 0..positions.len() {
            let end = items[positions[index].item].range.end;
            let mut earlier = index;
            while earlier > 0 {
                let previous = &positions[earlier - 1];
                if items[previous.item].range.end > end {
                    break;
                }
                earlier = previous.earlier;
            }
            positions[index].earlier = earlier;
        }
        positions.into_boxed_slice()
    }
}

/// Calls and binding evidence retained after the syntax tree is released.
#[derive(Debug, Default, serde::Serialize)]
#[serde(transparent)]
pub struct StaticFacts(
    StaticFactsParts,
    #[serde(skip)] std::sync::OnceLock<Box<call_positions::Positions>>,
    #[serde(skip)] std::sync::OnceLock<Box<[ConditionPosition]>>,
);

impl Clone for StaticFacts {
    fn clone(&self) -> Self {
        Self(
            self.0.clone(),
            std::sync::OnceLock::new(),
            std::sync::OnceLock::new(),
        )
    }
}

impl PartialEq for StaticFacts {
    fn eq(&self, other: &Self) -> bool {
        self.0 == other.0
    }
}

impl Eq for StaticFacts {}

/// A Python `del` target and the block that executes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PythonDeletion {
    /// The deleted name.
    pub name: ByteRange,
    /// The function or class that contains the statement.
    pub function: ByteRange,
    /// The block that contains the statement.
    pub block: ByteRange,
}

/// A Python `isinstance` or ECMAScript `instanceof` check and a part of the source that runs
/// only when it found the class.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PythonClassCheck {
    /// The checked name, or the checked member in an ECMAScript file.
    pub name: ByteRange,
    /// The class it is checked for.
    pub annotation: ByteRange,
    /// The condition that states the check, evaluated as a whole before the part runs.
    pub condition: ByteRange,
    /// The part that runs only when the name held the class.
    pub holds: ByteRange,
}

/// One value a Python function without a return annotation returns.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PythonReturn {
    /// The name of the function.
    pub function: ByteRange,
    /// The returned expression, or no class when the function has no such value.
    pub value: Option<ByteRange>,
}

/// An expression whose value follows from those of its operands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PythonOperation {
    /// The whole expression.
    pub range: ByteRange,
    /// How the operands give the value.
    pub kind: PythonOperationKind,
}

/// How a Python expression gets its value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum PythonOperationKind {
    /// A literal integer, or arithmetic whose operands may establish an integer.
    Number {
        /// The unary operand or left operand; absent for a literal.
        first: Option<ByteRange>,
        /// The right operand of binary arithmetic.
        second: Option<ByteRange>,
        /// Whether the operator preserves integer operands.
        integer: bool,
    },
    /// It has the value of one part: the expression inside its parentheses or behind its
    /// `:=`, or the side of a conditional expression that is not `None`.
    Same {
        /// That part.
        operand: ByteRange,
    },
    /// It has the value of one of two expressions.
    Either {
        /// The value when the condition holds.
        first: ByteRange,
        /// The value when it does not.
        second: ByteRange,
    },
    /// `container[index]` gives one element of the container.
    Indexed {
        /// The container.
        container: ByteRange,
        /// The index, which is no slice.
        index: ByteRange,
        /// Whether the index is written as a number or as arithmetic.
        is_number: bool,
    },
    /// `with context as name` gives the name what entering the context gives.
    Entered {
        /// The context.
        context: ByteRange,
        /// Whether the statement is an `async with`.
        is_async: bool,
    },
    /// `await` gives what the coroutine of a call returns.
    Await {
        /// The call.
        call: ByteRange,
    },
}

impl PythonOperation {
    /// Whether every operand is a shorter part of the expression.
    fn valid(&self, valid: impl Fn(ByteRange) -> bool) -> bool {
        let part =
            |operand| valid(operand) && contains(self.range, operand) && operand != self.range;
        valid(self.range)
            && match self.kind {
                PythonOperationKind::Number { first, second, .. } => {
                    first.is_none_or(part) && second.is_none_or(part)
                }
                PythonOperationKind::Same { operand } => part(operand),
                PythonOperationKind::Either { first, second } => part(first) && part(second),
                PythonOperationKind::Indexed {
                    container, index, ..
                } => part(container) && part(index),
                PythonOperationKind::Entered { context, .. } => part(context),
                PythonOperationKind::Await { call } => part(call),
            }
    }
}

impl PythonReturn {
    /// What stands for the result of a function among the names another file asks for. No
    /// declaration has such a name, so an edit of a body reaches the readers of the result
    /// and leaves those of the function.
    #[must_use]
    pub fn result_name(function: &str) -> String {
        format!("{function}()")
    }
}

impl StaticFacts {
    /// Keep only occupied rows when the syntax tree is released.
    pub(crate) fn fit_rows(&mut self) {
        self.0.fit_rows();
    }

    /// Whether captured ECMAScript syntax requires module interpretation without an explicit mode.
    #[must_use]
    pub fn has_javascript_module_syntax(&self) -> bool {
        self.0.javascript_module_syntax
    }

    /// Whether an import or export statement stands directly in the ECMAScript source file,
    /// outside every ambient module and namespace.
    #[must_use]
    pub fn has_javascript_module_statement(&self) -> bool {
        self.0.javascript_module_statement
    }

    /// Quoted relative specifiers of TypeScript imports outside every ambient module and namespace.
    #[must_use]
    pub fn typescript_module_imports(&self) -> &[ByteRange] {
        &self.0.typescript_module_imports
    }

    /// Literal specifier interiors of ECMAScript dynamic import expressions.
    #[must_use]
    pub fn javascript_dynamic_imports(&self) -> &[ByteRange] {
        &self.0.javascript_dynamic_imports
    }

    /// Local names of ECMAScript imports that take the type of the name alone.
    #[must_use]
    pub fn type_imports(&self) -> &[ByteRange] {
        &self.0.type_imports
    }

    /// Assignments to `module.exports` or a computed key of `module` that run while the file
    /// does, in no function called later, and whether no condition encloses them.
    #[must_use]
    pub fn commonjs_writes(&self) -> &[(ByteRange, bool)] {
        &self.0.commonjs_writes
    }

    /// Source a `return` of the file or of an immediately called function can skip.
    #[must_use]
    pub fn skippable(&self) -> &[ByteRange] {
        &self.0.skippable
    }

    /// The direct default write, if the `CommonJS` wrapper remains closed.
    #[must_use]
    pub const fn commonjs_export(&self) -> Option<&StaticCommonJsExport> {
        self.0.commonjs_export.as_ref()
    }

    /// Whether a closed `module.exports` write assigns a checked callable.
    #[must_use]
    pub const fn has_commonjs_expression_export(&self) -> bool {
        self.0.commonjs_expression_export
    }

    /// Captured value accesses and type references.
    #[must_use]
    pub fn references(&self) -> &[StaticReference] {
        &self.0.references
    }

    /// Type expressions written inside JavaScript documentation comments.
    #[must_use]
    pub fn javascript_documented_types(&self) -> &[ByteRange] {
        &self.0.javascript_documented_types
    }

    /// Whether a reference was written in a JavaScript documentation type expression.
    #[must_use]
    pub fn is_javascript_documented_type(&self, range: ByteRange) -> bool {
        let at = self
            .0
            .javascript_documented_types
            .partition_point(|written| written.end <= range.start);
        self.0
            .javascript_documented_types
            .get(at)
            .is_some_and(|written| written.start <= range.start && range.end <= written.end)
    }

    /// The boundary between established Rust reference rows and bare local reads.
    ///
    /// The Rust producer appends its plain reads. Earlier Rust reads name field paths
    /// and preserve the dotted expression's range. The supplied source must be the
    /// exact bytes these facts were captured from.
    #[must_use]
    pub fn rust_local_reference_start(&self, source: &str) -> usize {
        self.references().partition_point(|reference| {
            reference.role != rift_core::ReferenceRole::Read
                || !usize::try_from(reference.target.start)
                    .ok()
                    .zip(usize::try_from(reference.target.end).ok())
                    .and_then(|(start, end)| source.get(start..end))
                    .is_some_and(crate::rust::local_bindings::plain_name)
        })
    }

    /// Rust value paths written directly as call arguments.
    #[must_use]
    pub fn rust_argument_value_reads(&self) -> &[ByteRange] {
        &self.0.rust_argument_value_reads
    }

    /// Direct uses of generic parameters in type annotations.
    #[must_use]
    pub fn rust_generic_references(&self) -> &[StaticRustGenericReference] {
        &self.0.rust_generic_references
    }

    /// Written crate-root tokens in paths.
    #[must_use]
    pub fn rust_crate_paths(&self) -> &[ByteRange] {
        &self.0.rust_crate_paths
    }

    /// Written crate-root tokens in restricted visibility.
    #[must_use]
    pub fn rust_crate_visibility(&self) -> &[ByteRange] {
        &self.0.rust_crate_visibility
    }

    /// Written relative paths and visibility qualifiers naming the immediate parent.
    #[must_use]
    pub fn rust_parent_module_references(&self) -> &[ByteRange] {
        &self.0.rust_parent_module_references
    }

    pub(crate) fn set_rust_generic_references(
        &mut self,
        mut references: Vec<StaticRustGenericReference>,
    ) {
        references.sort_by_key(|reference| reference.range);
        self.0.rust_generic_references = references;
    }

    pub(crate) fn add_rust_local_references(&mut self, references: Vec<StaticReference>) {
        self.0.references.extend(references);
    }

    /// Value expressions with their original inner ranges.
    #[must_use]
    pub fn values(&self) -> &[StaticValue] {
        &self.0.values
    }

    /// Captured member expressions with their original receiver and property spans.
    #[must_use]
    pub fn members(&self) -> &[StaticMember] {
        &self.0.members
    }

    /// Callable member aliases established from assignment chains.
    #[must_use]
    pub fn member_aliases(&self) -> &[StaticMemberAlias] {
        &self.0.member_aliases
    }

    pub(crate) fn set_member_aliases(&mut self, aliases: Vec<StaticMemberAlias>) {
        self.0.member_aliases = aliases;
    }
    /// Declaration names and their explicit named type annotations.
    #[must_use]
    pub fn declared_types(&self) -> &[(ByteRange, ByteRange)] {
        &self.0.declared_types
    }

    /// The parts of the list of `kind` that ECMAScript source writes for `owner`; `None`
    /// without such a list.
    #[must_use]
    pub fn written_list(&self, owner: ByteRange, kind: StaticListKind) -> Option<&[ByteRange]> {
        let lists = &self.0.written_lists;
        let index = lists.binary_search_by_key(&(owner, kind), |row| (row.0, row.1));
        Some(lists[index.ok()?].2.as_slice())
    }

    /// Type declarations whose own shape is a call (`false`) or construct (`true`) signature.
    #[must_use]
    pub fn type_signatures(&self) -> &[(ByteRange, bool)] {
        &self.0.type_signatures
    }

    /// Simple parameters of functions, signatures and function types, by position.
    #[must_use]
    pub fn parameters(&self) -> &[StaticParameter] {
        &self.0.parameters
    }

    /// Bindings that belong to a whole function value's parameter pattern.
    #[must_use]
    pub fn callback_pattern_parameters(&self) -> &[StaticParameter] {
        &self.0.callback_pattern_parameters
    }

    /// Declaration names whose written type is a function type, with that type.
    #[must_use]
    pub fn function_types(&self) -> &[(ByteRange, ByteRange)] {
        &self.0.function_types
    }

    /// Function-like syntax and the named type its return annotation writes.
    #[must_use]
    pub fn return_types(&self) -> &[(ByteRange, ByteRange)] {
        &self.0.return_types
    }

    /// Function values and the written place that types them.
    #[must_use]
    pub fn function_contexts(&self) -> &[(ByteRange, StaticFunctionContext)] {
        &self.0.function_contexts
    }

    /// Parameters typed by an object literal's assignment to a member.
    #[must_use]
    pub fn member_callbacks(&self) -> &[StaticMemberCallback] {
        &self.0.member_callbacks
    }

    /// Names of type and property declarations with their explicit object type bodies.
    #[must_use]
    pub fn member_type_shapes(&self) -> &[(ByteRange, ByteRange)] {
        &self.0.member_type_shapes
    }

    /// Declared return types by the name of the declaration the function belongs to.
    #[must_use]
    pub fn declared_returns(&self) -> &[StaticDeclaredReturn] {
        &self.0.declared_returns
    }

    /// Names bound from a call: the bound name, the key it is destructured by (absent when
    /// the name takes the whole result) and the call.
    #[must_use]
    pub fn destructured(&self) -> &[(ByteRange, Option<ByteRange>, ByteRange)] {
        &self.0.destructured
    }

    /// Object mutation calls, their receivers and the keys they can replace.
    #[must_use]
    pub fn object_writes(&self) -> &[(ByteRange, ByteRange, Option<ByteRange>)] {
        &self.0.object_writes
    }

    /// Unbound module sites, their literal interiors if fixed, and whether they call require.
    #[must_use]
    pub fn unbound_imports(&self) -> &[(ByteRange, Option<ByteRange>, bool)] {
        &self.0.unbound_imports
    }

    /// Object binding keys and their receiver or direct call initializer ranges.
    #[must_use]
    pub fn call_object_selectors(&self) -> &[(ByteRange, ByteRange)] {
        &self.0.call_object_selectors
    }

    /// Runtime function expressions and their enclosing value ranges.
    #[must_use]
    pub fn function_values(&self) -> &[(ByteRange, ByteRange)] {
        &self.0.function_values
    }

    /// The direct arrow's span and the expression or block in its body.
    #[must_use]
    pub fn javascript_wrapped_arrow_bodies(&self) -> &[(ByteRange, ByteRange)] {
        &self.0.javascript_wrapped_arrow_bodies
    }

    pub(crate) fn set_javascript_default_properties(&mut self, mut properties: Vec<ByteRange>) {
        properties.sort_unstable();
        self.0.javascript_default_properties = properties;
    }

    /// Whether a property reads its value while the function binds its parameters.
    #[must_use]
    pub fn is_javascript_default_property(&self, property: ByteRange) -> bool {
        self.0
            .javascript_default_properties
            .binary_search(&property)
            .is_ok()
    }

    /// Function expressions that establish their own receiver.
    #[must_use]
    pub fn function_scopes(&self) -> &[ByteRange] {
        &self.0.function_scopes
    }

    /// Static class initialization blocks.
    #[must_use]
    pub fn static_blocks(&self) -> &[ByteRange] {
        &self.0.static_blocks
    }

    /// Captured class and implementation edges.
    #[must_use]
    pub fn heritage_edges(&self) -> &[HeritageEdge] {
        &self.0.heritage_edges
    }

    /// Restores checked facts from an original source selection.
    ///
    /// # Errors
    ///
    /// Returns an error when a collection exceeds the syntax element bound or carries invalid ranges.
    pub fn from_parts(
        source: &str,
        limits: SyntaxLimits,
        parts: StaticFactsParts,
    ) -> Result<Self, RiftError> {
        let mut facts = Self(
            parts,
            std::sync::OnceLock::new(),
            std::sync::OnceLock::new(),
        );
        facts.validate(source, limits)?;
        facts.fit_rows();
        Ok(facts)
    }

    /// Merge only the sites in methods whose input was copied verbatim. Keep the
    /// original invocation, all other macro evidence and the original source ranges.
    pub(crate) fn include_rust_methods(
        &mut self,
        source: &str,
        limits: SyntaxLimits,
        expanded: Self,
        methods: &std::collections::BTreeMap<u64, ByteRange>,
        conditions: Vec<StaticConditionalItem>,
    ) -> Option<()> {
        let inside = |range: ByteRange| {
            methods
                .range(..=range.start)
                .next_back()
                .is_some_and(|(_, method)| method.encloses(range))
        };
        let mut merged = self.clone();
        let parts = &mut merged.0;
        parts.calls.extend(
            expanded
                .0
                .calls
                .into_iter()
                .filter(|call| inside(call.range)),
        );
        parts.calls.sort_by_key(|call| call.range.start);
        parts.bindings.extend(
            expanded
                .0
                .bindings
                .into_iter()
                .filter(|binding| inside(binding.name)),
        );
        parts.bindings.sort_by_key(|binding| binding.name.start);
        parts.receiver_arguments.extend(
            expanded
                .0
                .receiver_arguments
                .into_iter()
                .filter(|(range, _)| inside(*range)),
        );
        parts
            .receiver_arguments
            .sort_by_key(|(range, _)| range.start);
        parts.conditional_items.extend(conditions);
        parts.conditional_items.extend(
            expanded
                .0
                .conditional_items
                .into_iter()
                .filter(|item| inside(item.range)),
        );
        parts.conditional_items.sort_by_key(|item| item.range.start);
        merged.validate(source, limits).ok()?;
        *self = merged;
        Some(())
    }

    /// Captured calls, in source order.
    #[must_use]
    pub fn calls(&self) -> &[StaticCall] {
        &self.0.calls
    }

    /// Prepares range lookups for the calls in these facts. Documents sharing the
    /// same facts share the ordinals, including calls with duplicate ranges.
    #[must_use]
    pub fn call_lookup(&self) -> StaticCallLookup<'_> {
        let calls = self.calls();
        StaticCallLookup {
            calls,
            positions: self
                .1
                .get_or_init(|| Box::new(call_positions::Positions::new(calls))),
        }
    }

    /// Captured lexical bindings.
    #[must_use]
    pub fn bindings(&self) -> &[StaticBinding] {
        &self.0.bindings
    }

    /// Explicit re-exports from another module.
    #[must_use]
    pub fn reexports(&self) -> &[StaticReexport] {
        &self.0.reexports
    }

    /// Authored assignment targets that can invalidate simple bindings.
    #[must_use]
    pub fn assignments(&self) -> &[ByteRange] {
        &self.0.assignments
    }

    /// Call-result assignments whose written target and direct block are known.
    #[must_use]
    pub fn assigned_calls(&self) -> &[StaticAssignedCall] {
        &self.0.assigned_calls
    }

    /// Object assignments whose written local target and direct block are known.
    #[must_use]
    pub fn assigned_objects(&self) -> &[StaticAssignedObject] {
        &self.0.assigned_objects
    }

    /// Name and member targets of assignments whose value is a function written in place.
    #[must_use]
    pub fn function_writes(&self) -> &[ByteRange] {
        &self.0.function_writes
    }

    /// Authored same-member copies in order of the assignment target.
    #[must_use]
    pub fn member_copies(&self) -> &[StaticMemberCopy] {
        &self.0.member_copies
    }

    /// Declaration names written with an array type, and the named element type.
    #[must_use]
    pub fn element_types(&self) -> &[(ByteRange, ByteRange)] {
        &self.0.element_types
    }

    /// Declarations whose function returns a written array type, and its element type.
    #[must_use]
    pub fn element_returns(&self) -> &[(ByteRange, ByteRange)] {
        &self.0.element_returns
    }

    /// Functions written as members of an object literal, and the literal.
    #[must_use]
    pub fn object_members(&self) -> &[(ByteRange, ByteRange)] {
        &self.0.object_members
    }

    /// Members written in an ECMAScript object literal, type literal or class.
    #[must_use]
    pub fn body_members(&self) -> &[StaticBodyMember] {
        &self.0.body_members
    }

    /// Returns the authored object branches of wrapped alias and callable return unions.
    #[must_use]
    pub fn typescript_union_branches(&self) -> &[StaticTypeUnionBranch] {
        &self.0.typescript_union_branches
    }

    /// What each `return` of a function gives, by the name of the function's declaration.
    #[must_use]
    pub fn returned_values(&self) -> &[(ByteRange, StaticReturn)] {
        &self.0.returned_values
    }

    /// Returned JavaScript literals whose properties are all directly named.
    #[must_use]
    pub fn plain_return_objects(&self) -> &[ByteRange] {
        &self.0.plain_return_objects
    }

    /// Authored conditional branches for declaration placement.
    #[must_use]
    pub fn returned_branch_objects(&self) -> &[(ByteRange, ByteRange)] {
        &self.0.returned_branch_objects
    }

    /// Names initialized by an object literal ending in a spread of a name, with that name.
    #[must_use]
    pub fn spread_values(&self) -> &[(ByteRange, ByteRange)] {
        &self.0.spread_values
    }

    /// Class fields and `this` members written with a `new` expression, with that expression.
    #[must_use]
    pub fn constructed_members(&self) -> &[(ByteRange, ByteRange)] {
        &self.0.constructed_members
    }

    /// The `new` expression written as the value of the class field or `this` member `name`.
    #[must_use]
    pub fn constructed_member(&self, name: ByteRange) -> Option<ByteRange> {
        let members = self.constructed_members();
        let position = members
            .binary_search_by_key(&name.start, |(member, _)| member.start)
            .ok()?;
        members
            .get(position)
            .filter(|(member, _)| *member == name)
            .map(|&(_, value)| value)
    }

    /// Names of class fields declared without a value, in source order.
    #[must_use]
    pub fn valueless_fields(&self) -> &[ByteRange] {
        &self.0.valueless_fields
    }

    /// Whether `name` names a class field declared without a value.
    #[must_use]
    pub fn valueless_field(&self, name: ByteRange) -> bool {
        self.0.valueless_fields.binary_search(&name).is_ok()
    }

    /// Parser errors and positions of missing tokens in Rust source.
    #[must_use]
    pub fn unread_places(&self) -> &[ByteRange] {
        &self.0.unread_places
    }

    /// Scopes where an unsupported binding can affect lookup.
    #[must_use]
    pub fn unsupported_bindings(&self) -> &[ByteRange] {
        &self.0.unsupported_bindings
    }

    /// Rust path calls with the range of their first argument.
    #[must_use]
    pub fn receiver_arguments(&self) -> &[(ByteRange, ByteRange)] {
        &self.0.receiver_arguments
    }

    /// Rust calls with a closure argument, with every argument range in order.
    #[must_use]
    pub fn closure_calls(&self) -> &[(ByteRange, Vec<ByteRange>)] {
        &self.0.closure_calls
    }

    /// The expressions the branches of the Rust `if` or `match` at `range` take their value
    /// from, where a receiver or a local has that value.
    #[must_use]
    pub fn rust_branch_values(&self, range: ByteRange) -> Option<&[ByteRange]> {
        let rows = &self.0.rust_branch_values;
        let at = rows
            .binary_search_by_key(&range, |(value, _)| *value)
            .ok()?;
        Some(&rows[at].1)
    }

    /// The parsed generic arguments or parameters following this path.
    #[must_use]
    pub fn rust_generics(&self, path: ByteRange) -> Option<&[ByteRange]> {
        let rows = &self.0.rust_lists;
        let index = rows.partition_point(|(range, _)| range.start < path.end);
        let (range, items) = rows.get(index)?;
        (range.start == path.end).then_some(items)
    }

    /// The parsed parameter types of a function or arguments of a call.
    #[must_use]
    pub fn rust_list(&self, range: ByteRange) -> Option<&[ByteRange]> {
        let rows = &self.0.rust_lists;
        let index = rows.binary_search_by_key(&range, |row| row.0).ok()?;
        Some(&rows[index].1)
    }

    /// The operators in source order.
    #[must_use]
    pub fn rust_operators(&self) -> &[StaticRustOperator] {
        &self.0.rust_operators
    }

    /// All paths to the canonical pattern binding named at `name`.
    #[must_use]
    pub fn rust_pattern_bindings(&self, name: ByteRange) -> &[StaticRustPatternBinding] {
        let rows = &self.0.rust_pattern_bindings;
        let begin = rows.partition_point(|row| row.name < name);
        let end = rows.partition_point(|row| row.name <= name);
        &rows[begin..end]
    }

    /// Rust use paths with their captured group components.
    #[must_use]
    pub fn rust_uses(&self) -> &[StaticRustUse] {
        &self.0.rust_uses
    }

    /// Rust paths written as values or named patterns.
    #[must_use]
    pub fn rust_value_reads(&self) -> &[StaticRustValueRead] {
        &self.0.rust_value_reads
    }

    /// Named Rust fields in literals and patterns.
    #[must_use]
    pub fn rust_field_sites(&self) -> &[StaticRustFieldSite] {
        &self.0.rust_field_sites
    }

    /// Authored Rust macro calls with a crate-root qualifier.
    #[must_use]
    pub fn rust_root_macro_calls(&self) -> &[StaticRustMacroCall] {
        &self.0.rust_root_macro_calls
    }

    /// Bare Rust macro calls and paths without an established root.
    #[must_use]
    pub fn rust_textual_macro_calls(&self) -> &[StaticRustMacroCall] {
        &self.0.rust_textual_macro_calls
    }

    /// Macro declarations with their textual scopes.
    #[must_use]
    pub fn rust_macro_definitions(&self) -> &[StaticRustMacroDefinition] {
        &self.0.rust_macro_definitions
    }

    /// Items and scopes with potentially new macro bindings.
    #[must_use]
    pub fn rust_macro_barriers(&self) -> &[StaticRustMacroBarrier] {
        &self.0.rust_macro_barriers
    }

    /// Whether every row the Rust namespace pass reads moves through `shift` onto the row at
    /// the same index of `new`: uses, macro barriers, macro definitions, bindings, conditional
    /// items, inherent impls and mutable locals, under equal prelude macros.
    ///
    /// The `let` binding rows (`Shadow`, `RustValue`) inside the edited body, given with its
    /// source for each side, are left out on both sides unless named `std`: the pass reads
    /// a binding row by its `RustUse`, `RustExternCrate` or `RustTypeParameter` kind, and
    /// otherwise only to ask whether it binds `std` (`Scope::new` in `rust/macros.rs`).
    /// So are the mutable locals inside it: the pass numbers them for a package release
    /// (`LocalComponents` in `rust.rs`), and beside it only the references of the file itself
    /// read them. And so are the macro barriers whose expansion can write only into a block of
    /// it: the pass reads a barrier of a block by the prelude macros that name it alone
    /// (`shadowed_scopes` in `rust.rs`), and these have none.
    pub(crate) fn rust_namespace_rows_shift(
        &self,
        new: &Self,
        shift: crate::EditShift,
        (old_source, old_body): (&str, ByteRange),
        (new_source, new_body): (&str, ByteRange),
    ) -> bool {
        fn rows<T: PartialEq>(
            old: &[T],
            new: &[T],
            shift: crate::EditShift,
            map: impl Fn(&T, crate::EditShift) -> Option<T>,
        ) -> bool {
            old.len() == new.len()
                && old
                    .iter()
                    .zip(new)
                    .all(|(old, new)| shift.reads(|shift| map(old, shift).as_ref() == Some(new)))
        }
        let outside = |locals: &[ByteRange], body: ByteRange| {
            let locals = locals.iter().filter(|local| !body.encloses(**local));
            locals.copied().collect::<Vec<_>>()
        };
        let bindings = || {
            fn kept<'a>(
                facts: &'a StaticFacts,
                source: &str,
                body: ByteRange,
            ) -> Vec<&'a StaticBinding> {
                facts
                    .bindings()
                    .iter()
                    .filter(|row| !row.is_body_local(source, body))
                    .collect()
            }
            let (old, new) = (
                kept(self, old_source, old_body),
                kept(new, new_source, new_body),
            );
            old.len() == new.len()
                && old.iter().zip(&new).all(|(old, new)| {
                    shift.reads(|shift| old.shifted(shift).as_ref() == Some(*new))
                })
        };
        let barriers = |facts: &Self, body: ByteRange| {
            let barriers = facts.rust_macro_barriers().iter().copied();
            let kept = barriers.filter(|barrier| !barrier.is_block_expansion(body));
            kept.collect::<Vec<_>>()
        };
        self.rust_crate_prelude() == new.rust_crate_prelude()
            && self.rust_file_prelude() == new.rust_file_prelude()
            && rows(
                self.rust_uses(),
                new.rust_uses(),
                shift,
                StaticRustUse::shifted,
            )
            && rows(
                &barriers(self, old_body),
                &barriers(new, new_body),
                shift,
                StaticRustMacroBarrier::shifted,
            )
            && rows(
                self.rust_macro_definitions(),
                new.rust_macro_definitions(),
                shift,
                StaticRustMacroDefinition::shifted,
            )
            && bindings()
            && rows(
                self.conditional_items(),
                new.conditional_items(),
                shift,
                StaticConditionalItem::shifted,
            )
            && rows(
                self.inherent_impls(),
                new.inherent_impls(),
                shift,
                StaticInherentImpl::shifted,
            )
            && rows(
                &outside(self.rust_mutable_locals(), old_body),
                &outside(new.rust_mutable_locals(), new_body),
                shift,
                |row, shift| shift.range(*row),
            )
    }

    /// Whether a type path written outside the edit finds in `new` the names it finds here:
    /// every `use` item, every binding of a type or a crate, and every scope with a binding of
    /// another shape lies where `shift` puts it. Those whose scope lies inside the edit are
    /// left out on both sides, as no path outside it reads them. No type path reads the macro
    /// barriers, so a derived or another attribute on a new item changes nothing here.
    pub(crate) fn rust_type_names_shift(&self, new: &Self, shift: crate::EditShift) -> bool {
        fn moved<'rows, T: PartialEq + 'rows>(
            old: impl Iterator<Item = &'rows T>,
            mut new: impl Iterator<Item = &'rows T>,
            shift: crate::EditShift,
            map: impl Fn(&T, crate::EditShift) -> Option<T>,
        ) -> bool {
            for old in old {
                let is_kept = new
                    .next()
                    .is_some_and(|new| shift.reads(|shift| map(old, shift).as_ref() == Some(new)));
                if !is_kept {
                    return false;
                }
            }
            new.next().is_none()
        }
        fn uses(facts: &StaticFacts, inside: ByteRange) -> impl Iterator<Item = &StaticRustUse> {
            let uses = facts.rust_uses().iter();
            uses.filter(move |item| {
                !matches!(item.scope, crate::document::ScopeRange::Inner(scope)
                    if inside.encloses(scope))
            })
        }
        fn bindings(
            facts: &StaticFacts,
            inside: ByteRange,
        ) -> impl Iterator<Item = &StaticBinding> {
            let bindings = facts.bindings().iter();
            bindings.filter(move |binding| {
                let is_read = matches!(
                    binding.kind,
                    StaticBindingKind::RustUse { .. }
                        | StaticBindingKind::RustExternCrate { .. }
                        | StaticBindingKind::RustTypeParameter
                        | StaticBindingKind::RustBlockType
                );
                is_read && !inside.encloses(binding.scope)
            })
        }
        fn unsupported(facts: &StaticFacts, inside: ByteRange) -> impl Iterator<Item = &ByteRange> {
            let scopes = facts.unsupported_bindings().iter();
            scopes.filter(move |scope| !inside.encloses(**scope))
        }
        let (gone, came) = (shift.old_inside(), shift.new_inside());
        moved(
            uses(self, gone),
            uses(new, came),
            shift,
            StaticRustUse::shifted,
        ) && moved(
            bindings(self, gone),
            bindings(new, came),
            shift,
            StaticBinding::shifted,
        ) && moved(
            unsupported(self, gone),
            unsupported(new, came),
            shift,
            |scope, shift| shift.range(*scope),
        )
    }

    /// Sorted `let mut` declarations that this file names as plain locals. They keep
    /// their explicit identity where the crate replaces the attribute above them.
    #[must_use]
    pub fn rust_mutable_locals(&self) -> &[ByteRange] {
        &self.0.rust_mutable_locals
    }

    pub(crate) fn set_rust_mutable_locals(&mut self, mut locals: Vec<ByteRange>) {
        locals.sort_unstable();
        self.0.rust_mutable_locals = locals;
    }

    /// Prelude macros that this file's crate-root `extern crate` items replace in
    /// every file of the crate.
    #[must_use]
    pub fn rust_crate_prelude(&self) -> RustPreludeMacros {
        self.0.rust_crate_prelude
    }

    /// Prelude macros that an import or a macro definition of this file replaces. An
    /// attribute that names one expands in its own scope, as when another file of the
    /// crate replaces it.
    #[must_use]
    pub fn rust_file_prelude(&self) -> RustPreludeMacros {
        self.0.rust_file_prelude
    }

    /// Hoisted block-local value names and their scopes.
    #[must_use]
    pub fn rust_local_values(&self) -> &[(ByteRange, ByteRange)] {
        &self.0.rust_local_values
    }

    /// Block-local type and module item ranges with their scopes.
    #[must_use]
    pub fn rust_local_types(&self) -> &[(ByteRange, ByteRange)] {
        &self.0.rust_local_types
    }

    /// Rust implementation headers.
    #[must_use]
    pub fn inherent_impls(&self) -> &[StaticInherentImpl] {
        &self.0.inherent_impls
    }

    /// Authored Rust items requiring configuration evidence.
    #[must_use]
    pub fn conditional_items(&self) -> &[StaticConditionalItem] {
        &self.0.conditional_items
    }

    /// Conditions on items intersecting `range`, latest start first. All builds of
    /// the file share the positions, each evaluating the attributes in its own crate.
    pub fn conditions_overlapping(
        &self,
        range: ByteRange,
    ) -> impl Iterator<Item = &StaticConditionalItem> {
        let items = self.conditional_items();
        let positions = self.2.get_or_init(|| ConditionPosition::index(items));
        let mut before = positions.partition_point(|row| items[row.item].range.start < range.end);
        std::iter::from_fn(move || {
            while before > 0 {
                let row = &positions[before - 1];
                let item = &items[row.item];
                if range.start < item.range.end {
                    before -= 1;
                    return Some(item);
                }
                before = row.earlier;
            }
            None
        })
    }

    /// Python, JavaScript and TypeScript loop statements.
    #[must_use]
    pub fn loops(&self) -> &[ByteRange] {
        &self.0.loops
    }

    /// Python lambda, comprehension and generator expression scopes.
    #[must_use]
    pub fn expression_scopes(&self) -> &[ByteRange] {
        &self.0.expression_scopes
    }

    /// Python scopes and loops with the ranges evaluated once outside them.
    #[must_use]
    pub fn evaluated_outside(&self) -> &[(ByteRange, ByteRange)] {
        &self.0.evaluated_outside
    }

    /// Python `del` targets and their function and block.
    #[must_use]
    pub fn python_deletions(&self) -> &[PythonDeletion] {
        &self.0.python_deletions
    }

    /// Plain Python reads and the direct local names their bindings could select.
    #[must_use]
    pub fn python_local_reads(&self) -> &[(ByteRange, ByteRange)] {
        &self.0.python_local_reads
    }

    /// Plain Python reads and their candidate binding in the enclosing function.
    #[must_use]
    pub fn python_captured_local_reads(&self) -> &[(ByteRange, ByteRange)] {
        &self.0.python_captured_local_reads
    }

    /// Reads of a Python method receiver and the available parameter name.
    #[must_use]
    pub fn python_receiver_reads(&self) -> &[(ByteRange, ByteRange)] {
        &self.0.python_receiver_reads
    }

    /// Python variadic parameter reads and the names their bindings select.
    #[must_use]
    pub fn python_variadic_reads(&self) -> &[(ByteRange, ByteRange)] {
        &self.0.python_variadic_reads
    }

    /// Plain reads that a Python comprehension may bind in one of its scopes.
    #[must_use]
    pub fn python_comprehension_reads(&self) -> &[ByteRange] {
        &self.0.python_comprehension_reads
    }

    /// The authored fields an initializer may expose as keyword arguments.
    #[must_use]
    pub fn python_initializers(&self) -> &[StaticPythonInitializer] {
        &self.0.python_initializers
    }

    /// The call and name ranges for Python keyword arguments.
    #[must_use]
    pub fn python_keyword_arguments(&self) -> &[(ByteRange, ByteRange)] {
        &self.0.python_keyword_arguments
    }

    pub(crate) fn retain_python_local_reads(&mut self, keep: impl Fn(ByteRange) -> bool) {
        self.0.python_local_reads.retain(|&(_, name)| keep(name));
        self.0.python_receiver_reads.retain(|&(_, name)| keep(name));
        self.0.python_variadic_reads.retain(|&(_, name)| keep(name));
    }

    /// Python names checked for a non-`None` value and the bodies the checks admit.
    #[must_use]
    pub fn non_none_guards(&self) -> &[(ByteRange, ByteRange)] {
        &self.0.non_none_guards
    }

    /// Python `isinstance` checks of a plain name, and `instanceof` checks of a name or member,
    /// one row for each part that relies on it.
    #[must_use]
    pub fn class_checks(&self) -> &[PythonClassCheck] {
        &self.0.class_checks
    }

    /// The values that Python functions without a return annotation return, in the order the
    /// functions are written and then in the order of the values. A function that has another
    /// result than one of its values, or a value no lookup can read, has none here.
    #[must_use]
    pub fn python_returns(&self) -> &[PythonReturn] {
        &self.0.python_returns
    }

    /// The Python expressions inside values and receivers that are no name, attribute or call.
    /// A row states nothing beyond the text of the value or receiver it stands in, so the
    /// same text has the same rows. Only [`PythonOperationKind::Entered`] also states whether
    /// the `with` before the item is `async`.
    #[must_use]
    pub fn python_operations(&self) -> &[PythonOperation] {
        &self.0.python_operations
    }

    /// The rows of [`Self::python_returns`] for the function named at `function`.
    #[must_use]
    pub fn python_returns_of(&self, function: ByteRange) -> &[PythonReturn] {
        let rows = &self.0.python_returns;
        let first = rows.partition_point(|row| row.function.start < function.start);
        let end = rows.partition_point(|row| row.function.start <= function.start);
        &rows[first..end]
    }

    fn retained_call_bytes(&self) -> usize {
        vector_capacity(&self.0.calls).saturating_add(
            self.1
                .get()
                .map_or(0, |positions| positions.retained_bytes()),
        )
    }

    fn retained_condition_bytes(&self) -> usize {
        vector_capacity(&self.0.conditional_items).saturating_add(
            self.2
                .get()
                .map_or(0, |rows| std::mem::size_of_val(rows.as_ref())),
        )
    }

    fn retained_reference_bytes(&self) -> usize {
        vector_capacity(&self.0.references)
            .saturating_add(vector_capacity(&self.0.javascript_documented_types))
    }

    fn documented_types_valid(&self, valid: impl Fn(ByteRange) -> bool) -> bool {
        self.0
            .javascript_documented_types
            .iter()
            .copied()
            .all(valid)
            && self
                .0
                .javascript_documented_types
                .windows(2)
                .all(|pair| pair[0].end <= pair[1].start)
    }

    /// The memory behind the lists that single rows hold.
    fn retained_nested_bytes(&self) -> usize {
        let fields = self.python_initializers().iter();
        let paths = self.rust_uses().iter();
        let arguments = self.0.closure_calls.iter();
        let arguments = arguments
            .chain(&self.0.rust_branch_values)
            .chain(&self.0.rust_lists);
        fields
            .map(|row| vector_capacity(&row.fields))
            .chain(paths.map(|row| vector_capacity(&row.path)))
            .chain(arguments.map(|(_, arguments)| vector_capacity(arguments)))
            .chain(
                self.0
                    .written_lists
                    .iter()
                    .map(|(_, _, parts)| vector_capacity(parts)),
            )
            .chain(
                self.0
                    .rust_pattern_bindings
                    .iter()
                    .map(|row| vector_capacity(&row.steps)),
            )
            .chain(
                self.0
                    .jvm_arguments
                    .iter()
                    .map(|(_, arguments)| vector_capacity(arguments)),
            )
            .chain(
                self.0
                    .jvm_methods
                    .iter()
                    .map(|(_, parameters)| vector_capacity(parameters)),
            )
            .fold(0, usize::saturating_add)
    }

    pub(crate) fn retained_bytes(&self) -> usize {
        [
            self.commonjs_export()
                .map_or(0, |export| vector_capacity(&export.initialized)),
            vector_capacity(&self.0.typescript_module_imports),
            vector_capacity(&self.0.javascript_dynamic_imports),
            vector_capacity(&self.0.type_imports),
            self.retained_reference_bytes(),
            vector_capacity(&self.0.members),
            vector_capacity(&self.0.values),
            vector_capacity(&self.0.member_aliases),
            vector_capacity(&self.0.declared_types),
            vector_capacity(&self.0.written_lists),
            vector_capacity(&self.0.type_signatures),
            vector_capacity(&self.0.parameters),
            vector_capacity(&self.0.jvm_arguments),
            vector_capacity(&self.0.jvm_methods),
            vector_capacity(&self.0.callback_pattern_parameters),
            vector_capacity(&self.0.function_types),
            vector_capacity(&self.0.return_types),
            vector_capacity(&self.0.function_contexts),
            vector_capacity(&self.0.member_callbacks),
            vector_capacity(&self.0.member_type_shapes),
            vector_capacity(&self.0.declared_returns),
            vector_capacity(&self.0.destructured),
            vector_capacity(&self.0.call_object_selectors),
            vector_capacity(&self.0.function_values),
            vector_capacity(&self.0.javascript_wrapped_arrow_bodies),
            vector_capacity(&self.0.javascript_default_properties),
            vector_capacity(&self.0.function_scopes),
            vector_capacity(&self.0.static_blocks),
            vector_capacity(&self.0.heritage_edges),
            self.retained_call_bytes(),
            vector_capacity(&self.0.bindings),
            vector_capacity(&self.0.reexports),
            vector_capacity(&self.0.assignments),
            vector_capacity(&self.0.assigned_calls),
            vector_capacity(&self.0.assigned_objects),
            vector_capacity(&self.0.function_writes),
            vector_capacity(&self.0.member_copies),
            vector_capacity(&self.0.element_types),
            vector_capacity(&self.0.element_returns),
            vector_capacity(&self.0.object_members),
            vector_capacity(&self.0.body_members),
            vector_capacity(&self.0.typescript_union_branches),
            vector_capacity(&self.0.returned_values),
            vector_capacity(&self.0.plain_return_objects),
            vector_capacity(&self.0.returned_branch_objects),
            vector_capacity(&self.0.spread_values),
            vector_capacity(&self.0.constructed_members),
            vector_capacity(&self.0.valueless_fields),
            vector_capacity(&self.0.unread_places),
            vector_capacity(&self.0.unsupported_bindings),
            vector_capacity(&self.0.inherent_impls),
            vector_capacity(&self.0.rust_uses),
            vector_capacity(&self.0.rust_value_reads),
            vector_capacity(&self.0.rust_argument_value_reads),
            vector_capacity(&self.0.rust_generic_references),
            vector_capacity(&self.0.rust_crate_paths),
            vector_capacity(&self.0.rust_crate_visibility),
            vector_capacity(&self.0.rust_parent_module_references),
            vector_capacity(&self.0.rust_local_values),
            vector_capacity(&self.0.rust_local_types),
            vector_capacity(&self.0.rust_field_sites),
            vector_capacity(&self.0.rust_root_macro_calls),
            vector_capacity(&self.0.rust_textual_macro_calls),
            vector_capacity(&self.0.rust_macro_definitions),
            vector_capacity(&self.0.rust_macro_barriers),
            vector_capacity(&self.0.rust_mutable_locals),
            self.retained_condition_bytes(),
            vector_capacity(&self.0.receiver_arguments),
            vector_capacity(&self.0.loops),
            vector_capacity(&self.0.expression_scopes),
            vector_capacity(&self.0.evaluated_outside),
            vector_capacity(&self.0.python_deletions),
            vector_capacity(&self.0.python_local_reads),
            vector_capacity(&self.0.python_captured_local_reads),
            vector_capacity(&self.0.python_receiver_reads),
            vector_capacity(&self.0.python_variadic_reads),
            vector_capacity(&self.0.python_comprehension_reads),
            vector_capacity(&self.0.python_initializers),
            vector_capacity(&self.0.python_keyword_arguments),
            vector_capacity(&self.0.non_none_guards),
            vector_capacity(&self.0.class_checks),
            vector_capacity(&self.0.python_returns),
            vector_capacity(&self.0.python_operations),
            vector_capacity(&self.0.commonjs_writes),
            vector_capacity(&self.0.unbound_imports),
            vector_capacity(&self.0.object_writes),
            vector_capacity(&self.0.skippable),
            vector_capacity(&self.0.closure_calls),
            vector_capacity(&self.0.rust_branch_values),
            vector_capacity(&self.0.rust_lists),
            vector_capacity(&self.0.rust_operators),
            vector_capacity(&self.0.rust_pattern_bindings),
        ]
        .into_iter()
        .fold(0, usize::saturating_add)
        .saturating_add(self.retained_nested_bytes())
    }

    fn valid_heritage(&self, valid: impl Fn(ByteRange) -> bool) -> bool {
        self.heritage_edges().iter().all(|edge| {
            valid(edge.from)
                && valid(edge.target)
                && matches!(
                    edge.kind,
                    rift_protocol::read::EdgeKind::Extends
                        | rift_protocol::read::EdgeKind::Implements
                )
        })
    }

    fn fact_counts(&self) -> impl Iterator<Item = usize> {
        [
            self.commonjs_export()
                .map_or(0, |export| export.initialized.len()),
            self.typescript_module_imports().len(),
            self.javascript_dynamic_imports().len(),
            self.type_imports().len(),
            self.references().len(),
            self.0.javascript_documented_types.len(),
            self.members().len(),
            self.values().len(),
            self.member_aliases().len(),
            self.declared_types().len(),
            self.0.written_lists.len(),
            self.type_signatures().len(),
            self.parameters().len(),
            self.0.jvm_arguments.len(),
            self.0.jvm_methods.len(),
            self.callback_pattern_parameters().len(),
            self.function_types().len(),
            self.return_types().len(),
            self.function_contexts().len(),
            self.member_callbacks().len(),
            self.member_type_shapes().len(),
            self.declared_returns().len(),
            self.destructured().len(),
            self.call_object_selectors().len(),
            self.function_values().len(),
            self.javascript_wrapped_arrow_bodies().len(),
            self.0.javascript_default_properties.len(),
            self.function_scopes().len(),
            self.static_blocks().len(),
            self.heritage_edges().len(),
            self.calls().len(),
            self.bindings().len(),
            self.reexports().len(),
            self.assignments().len(),
            self.assigned_calls().len(),
            self.assigned_objects().len(),
            self.function_writes().len(),
            self.member_copies().len(),
            self.element_types().len(),
            self.element_returns().len(),
            self.object_members().len(),
            self.body_members().len(),
            self.typescript_union_branches().len(),
            self.returned_values().len(),
            self.plain_return_objects().len(),
            self.returned_branch_objects().len(),
            self.spread_values().len(),
            self.constructed_members().len(),
            self.0.valueless_fields.len(),
            self.unread_places().len(),
            self.unsupported_bindings().len(),
            self.inherent_impls().len(),
            self.rust_uses().len(),
            self.rust_value_reads().len(),
            self.rust_argument_value_reads().len(),
            self.rust_generic_references().len(),
            self.rust_crate_paths().len(),
            self.rust_crate_visibility().len(),
            self.rust_parent_module_references().len(),
            self.rust_local_values().len(),
            self.rust_local_types().len(),
            self.rust_field_sites().len(),
            self.rust_root_macro_calls().len(),
            self.rust_textual_macro_calls().len(),
            self.rust_macro_definitions().len(),
            self.rust_macro_barriers().len(),
            self.rust_mutable_locals().len(),
            self.conditional_items().len(),
            self.receiver_arguments().len(),
            self.loops().len(),
            self.expression_scopes().len(),
            self.evaluated_outside().len(),
            self.python_deletions().len(),
            self.python_local_reads().len(),
            self.python_captured_local_reads().len(),
            self.python_receiver_reads().len(),
            self.python_variadic_reads().len(),
            self.python_comprehension_reads().len(),
            self.python_initializers().len(),
            self.python_keyword_arguments().len(),
            self.non_none_guards().len(),
            self.class_checks().len(),
            self.python_returns().len(),
            self.python_operations().len(),
            self.commonjs_writes().len(),
            self.unbound_imports().len(),
            self.object_writes().len(),
            self.skippable().len(),
            self.closure_calls().len(),
            self.0.rust_branch_values.len(),
            self.0.rust_lists.len(),
            self.rust_operators().len(),
            self.0.rust_pattern_bindings.len(),
        ]
        .into_iter()
    }

    fn validate_counts(&self, limits: &SyntaxLimits) -> Result<(), RiftError> {
        if self
            .fact_counts()
            .any(|length| !limits.accepts_rows(length))
        {
            return errors::syntax::facts_count_exceeded().fail();
        }
        self.validate_rust_use_components(limits)
    }

    /// Checks the components of all Rust `use` paths together.
    fn validate_rust_use_components(&self, limits: &SyntaxLimits) -> Result<(), RiftError> {
        let components = self
            .rust_uses()
            .iter()
            .try_fold(0_usize, |count, row| count.checked_add(row.path.len()));
        if components.is_none_or(|count| !limits.accepts_rows(count)) {
            return errors::syntax::facts_count_exceeded().fail();
        }
        Ok(())
    }

    /// Rust `use` rows, configuration items, path-call receiver arguments and closure calls.
    fn rust_rows_valid(&self, valid: &impl Fn(ByteRange) -> bool, limits: SyntaxLimits) -> bool {
        let imports = self.rust_uses().iter().all(|row| {
            valid(row.range)
                && row.visibility.is_none_or(valid)
                && Self::scope_valid(row.scope, valid)
                && row.scope.encloses(row.range)
                && !row.path.is_empty()
                && limits.accepts_depth(row.path.len())
                && row
                    .path
                    .iter()
                    .copied()
                    .all(|range| valid(range) && row.scope.encloses(range))
        });
        let conditional = self
            .conditional_items()
            .iter()
            .all(|item| valid(item.range) && valid(item.attribute))
            && self.receiver_arguments().iter().all(|(call, argument)| {
                valid(*call) && valid(*argument) && contains(*call, *argument)
            })
            && self.0.rust_branch_values.is_sorted()
            && self.0.rust_lists.is_sorted()
            && self
                .closure_calls()
                .iter()
                .chain(&self.0.rust_branch_values)
                .chain(&self.0.rust_lists)
                .all(|(call, arguments)| {
                    valid(*call)
                        && limits.accepts_rows(arguments.len())
                        && arguments
                            .iter()
                            .all(|argument| valid(*argument) && contains(*call, *argument))
                });
        imports
            && conditional
            && self.rust_value_reads().iter().all(|read| valid(read.range))
            && self
                .rust_value_reads()
                .windows(2)
                .all(|pair| pair[0].range.start < pair[1].range.start)
            && self.rust_argument_value_reads().iter().copied().all(valid)
            && self
                .rust_generic_references()
                .windows(2)
                .all(|pair| pair[0].range < pair[1].range)
            && self.rust_generic_references().iter().all(|reference| {
                valid(reference.range)
                    && valid(reference.binding)
                    && matches!(reference.role, ReferenceRole::Read | ReferenceRole::Type)
            })
            && self
                .rust_local_values()
                .iter()
                .all(|(name, scope)| valid(*name) && valid(*scope) && scope.encloses(*name))
            && self
                .rust_local_types()
                .iter()
                .all(|(item, scope)| valid(*item) && valid(*scope) && scope.encloses(*item))
            && self.rust_mutable_locals().iter().copied().all(valid)
            && self.rust_mutable_locals().is_sorted()
            && self.rust_crate_paths().iter().copied().all(valid)
            && self.rust_crate_visibility().iter().copied().all(valid)
            && self
                .rust_parent_module_references()
                .iter()
                .copied()
                .all(valid)
            && self.rust_macro_ranges_valid(valid)
            && self.rust_operators_valid(valid)
            && self.0.rust_pattern_bindings.is_sorted()
            && self
                .0
                .rust_pattern_bindings
                .iter()
                .all(|row| row.valid(valid, limits.syntax_elements_max()))
            && self.rust_field_sites().iter().all(|site| {
                valid(site.owner)
                    && valid(site.field)
                    && site.owner.end <= site.field.start
                    && site.literal.is_none_or(|literal| {
                        valid(literal)
                            && literal.encloses(site.owner)
                            && literal.encloses(site.field)
                    })
            })
    }

    fn rust_operators_valid(&self, valid: &impl Fn(ByteRange) -> bool) -> bool {
        self.rust_operators().iter().all(|operator| {
            let is_ordered = match operator.right {
                StaticRustOperand::Absent => operator.token.end <= operator.left.start,
                StaticRustOperand::Literal | StaticRustOperand::Unread => {
                    operator.left.end <= operator.token.start
                }
                StaticRustOperand::Value { value } => {
                    valid(value)
                        && operator.left.end <= operator.token.start
                        && operator.token.end <= value.start
                }
            };
            valid(operator.range)
                && operator.range.encloses(operator.token)
                && operator.range.encloses(operator.left)
                && operator
                    .argument
                    .is_none_or(|value| valid(value) && operator.range.encloses(value))
                && valid(operator.token)
                && valid(operator.left)
                && is_ordered
        })
    }

    fn rust_macro_ranges_valid(&self, valid: &impl Fn(ByteRange) -> bool) -> bool {
        self.rust_root_macro_calls()
            .iter()
            .chain(self.rust_textual_macro_calls())
            .all(|call| {
                valid(call.range)
                    && valid(call.name)
                    && call.range.encloses(call.name)
                    && call
                        .arguments
                        .is_none_or(|args| valid(args) && call.range.encloses(args))
            })
            && self.rust_macro_definitions().iter().all(|definition| {
                valid(definition.name)
                    && valid(definition.item)
                    && Self::scope_valid(definition.scope, valid)
                    && definition.item.encloses(definition.name)
                    && definition.scope.encloses(definition.item)
            })
            && self.rust_macro_barriers().iter().all(|barrier| {
                valid(barrier.item)
                    && barrier
                        .macro_use
                        .is_none_or(|name| valid(name) && barrier.item.encloses(name))
                    && Self::scope_valid(barrier.scope, valid)
                    && barrier.scope.encloses(barrier.item)
            })
    }

    /// The file scope carries no range; an inner scope must be a valid source range.
    fn scope_valid(scope: crate::document::ScopeRange, valid: &impl Fn(ByteRange) -> bool) -> bool {
        match scope {
            crate::document::ScopeRange::File => true,
            crate::document::ScopeRange::Inner(range) => valid(range),
        }
    }

    /// Whether the written lists stand by their owners, each with ordered source ranges.
    fn written_lists_valid(&self, valid: impl Fn(ByteRange) -> bool + Copy) -> bool {
        let lists = &self.0.written_lists;
        lists.is_sorted_by_key(|row| (row.0, row.1))
            && lists.iter().all(|(owner, kind, parts)| {
                let is_beside = |part: ByteRange| match kind {
                    StaticListKind::CallArguments => owner.encloses(part),
                    StaticListKind::DocumentedType => part.end <= owner.start,
                    _ => owner.end <= part.start,
                };
                valid(*owner)
                    && parts.iter().all(|&part| valid(part) && is_beside(part))
                    && parts.windows(2).all(|pair| pair[0].end <= pair[1].start)
            })
    }

    /// Whether the facts that connect function values and bound names to written types
    /// hold source ranges.
    fn typed_values_valid(&self, valid: impl Fn(ByteRange) -> bool + Copy) -> bool {
        self.unbound_imports().iter().all(|(site, module, _)| {
            valid(*site) && module.is_none_or(|module| valid(module) && site.encloses(module))
        }) && self.object_writes().iter().all(|(call, receiver, key)| {
            valid(*call)
                && valid(*receiver)
                && call.encloses(*receiver)
                && key.is_none_or(|key| valid(key) && call.encloses(key))
        }) && self.parameters().iter().all(|parameter| {
            valid(parameter.function) && valid(parameter.name) && parameter.owner.is_none_or(valid)
        }) && self.callback_pattern_parameters().iter().all(|parameter| {
            valid(parameter.function)
                && valid(parameter.name)
                && parameter.function.encloses(parameter.name)
                && parameter.owner.is_none_or(valid)
        }) && self
            .function_types()
            .iter()
            .chain(self.return_types())
            .chain(self.member_type_shapes())
            .all(|(name, written)| valid(*name) && valid(*written))
            && self.member_callbacks().iter().all(|context| {
                valid(context.parameter)
                    && valid(context.property)
                    && valid(context.callback)
                    && valid(context.asserted)
                    && context.intersection.is_none_or(valid)
            })
            && self.declared_returns().iter().all(|declared| {
                valid(declared.owner)
                    && valid(declared.function)
                    && valid(declared.annotation)
                    && declared.member.is_none_or(valid)
            })
            && self
                .destructured()
                .iter()
                .all(|(name, key, call)| valid(*name) && key.is_none_or(valid) && valid(*call))
            && self
                .call_object_selectors()
                .iter()
                .all(|(key, call)| valid(*key) && valid(*call) && key.end <= call.start)
            && self.function_contexts().iter().all(|(function, context)| {
                valid(*function)
                    && match context {
                        StaticFunctionContext::Initializer(range)
                        | StaticFunctionContext::Returned(range)
                        | StaticFunctionContext::Argument { call: range, .. } => valid(*range),
                    }
            })
            && self.written_lists_valid(valid)
    }

    /// Whether the value expressions hold source ranges.
    fn value_rows_valid(&self, valid: impl Fn(ByteRange) -> bool + Copy) -> bool {
        self.values()
            .iter()
            .all(|row| valid(row.range) && valid(row.value) && row.alternative.is_none_or(valid))
    }

    /// Whether assignment targets, array element types and object literal members hold
    /// source ranges.
    fn written_values_valid(&self, valid: impl Fn(ByteRange) -> bool + Copy) -> bool {
        self.assignments()
            .iter()
            .chain(self.function_writes())
            .chain(self.commonjs_writes().iter().map(|(write, _)| write))
            .chain(self.skippable())
            .copied()
            .all(valid)
            && self.assigned_calls().iter().all(|row| {
                valid(row.target)
                    && valid(row.call)
                    && valid(row.block)
                    && row.target.end < row.call.start
                    && row.block.encloses(row.target)
                    && row.block.encloses(row.call)
            })
            && self
                .assigned_calls()
                .windows(2)
                .all(|pair| pair[0].target.start < pair[1].target.start)
            && self.assigned_objects().iter().all(|row| {
                valid(row.target)
                    && valid(row.object)
                    && valid(row.block)
                    && row.target.end < row.object.start
                    && row.block.encloses(row.target)
                    && row.block.encloses(row.object)
            })
            && self
                .assigned_objects()
                .windows(2)
                .all(|pair| pair[0].target.start < pair[1].target.start)
            && self.member_copies().iter().all(|copy| {
                valid(copy.assignment)
                    && valid(copy.target)
                    && valid(copy.value)
                    && copy.assignment.start == copy.target.start
                    && copy.assignment.end == copy.value.end
                    && copy.target.end < copy.value.start
            })
            && self
                .member_copies()
                .windows(2)
                .all(|pair| pair[0].target.start < pair[1].target.start)
            && self
                .element_types()
                .iter()
                .chain(self.element_returns())
                .all(|(name, element)| valid(*name) && valid(*element))
            && self
                .object_members()
                .iter()
                .all(|(function, object)| valid(*function) && contains(*object, *function))
            && self.body_members().iter().all(|row| {
                valid(row.member)
                    && contains(row.body, row.member)
                    && contains(row.holder, row.body)
            })
            && self.typescript_union_branches().iter().all(|row| {
                valid(row.branch)
                    && row.owner != row.union
                    && row.union != row.branch
                    && contains(row.owner, row.union)
                    && contains(row.union, row.branch)
            })
            && self
                .returned_values()
                .iter()
                .all(|(owner, value)| valid(*owner) && value.range().is_none_or(valid))
            && self.plain_return_objects().iter().copied().all(valid)
            && self
                .returned_branch_objects()
                .iter()
                .all(|(owner, object)| valid(*owner) && valid(*object))
            && self
                .spread_values()
                .iter()
                .all(|(name, spread)| valid(*name) && valid(*spread))
            && self
                .constructed_members()
                .iter()
                .all(|(name, value)| valid(*name) && valid(*value) && name.end <= value.start)
            && self
                .constructed_members()
                .windows(2)
                .all(|pair| pair[0].0.start < pair[1].0.start)
            && self.0.valueless_fields.iter().copied().all(valid)
            && self
                .0
                .valueless_fields
                .windows(2)
                .all(|pair| pair[0].start < pair[1].start)
    }

    /// The argument count captured for this JVM invocation.
    #[must_use]
    pub fn jvm_argument_count(&self, range: ByteRange) -> Option<u32> {
        u32::try_from(self.jvm_argument_ranges(range)?.len()).ok()
    }

    /// Argument expressions captured for one JVM invocation.
    #[must_use]
    pub fn jvm_argument_ranges(&self, range: ByteRange) -> Option<&[ByteRange]> {
        let index = self
            .0
            .jvm_arguments
            .binary_search_by_key(&range, |row| row.0)
            .ok()?;
        Some(self.0.jvm_arguments[index].1.as_slice())
    }

    /// Written parameter types captured for a JVM method with a supported parameter list.
    #[must_use]
    pub fn jvm_parameter_types(&self, range: ByteRange) -> Option<&[JvmParameter]> {
        let index = self
            .0
            .jvm_methods
            .binary_search_by_key(&range.start, |row| row.0.start)
            .ok()?;
        let (held, parameters) = &self.0.jvm_methods[index];
        (*held == range).then_some(parameters.as_slice())
    }

    fn function_ranges_valid(&self, valid: impl Fn(ByteRange) -> bool + Copy) -> bool {
        self.function_values()
            .iter()
            .all(|(range, value)| valid(*range) && valid(*value) && contains(*value, *range))
            && self
                .javascript_wrapped_arrow_bodies()
                .iter()
                .all(|(scope, body)| valid(*scope) && valid(*body) && contains(*scope, *body))
            && self.0.javascript_default_properties.is_sorted()
            && self
                .0
                .javascript_default_properties
                .iter()
                .copied()
                .all(valid)
            && self.function_scopes().iter().copied().all(valid)
            && self.static_blocks().iter().copied().all(valid)
    }

    pub(crate) fn validate(&self, source: &str, limits: SyntaxLimits) -> Result<(), RiftError> {
        self.validate_counts(&limits)?;
        let valid = |range: ByteRange| {
            let start = usize::try_from(range.start).ok();
            let end = usize::try_from(range.end).ok();
            start
                .zip(end)
                .is_some_and(|(start, end)| start < end && source.get(start..end).is_some())
        };
        if !self.typescript_module_imports().iter().copied().all(valid)
            || !self.javascript_dynamic_imports().iter().copied().all(valid)
            || !self.type_imports().iter().copied().all(valid)
            || self
                .commonjs_export()
                .is_some_and(|export| !export.ranges_valid(valid))
        {
            return errors::syntax::facts_range_invalid().fail();
        }
        let edges = self.valid_heritage(valid);
        let calls =
            self.jvm_rows_valid(valid, limits) && self.calls().iter().all(|call| call.valid(valid));
        let mut argument_requires = BTreeSet::new();
        let references = self.references().iter().all(|reference| {
            valid(reference.target)
                && match reference.role {
                    ReferenceRole::Read | ReferenceRole::Write | ReferenceRole::Type => true,
                    ReferenceRole::Import => argument_requires.insert(reference.target),
                    _ => false,
                }
        }) && (argument_requires.is_empty()
            || self.checked_argument_requires(source, limits, argument_requires));
        let functions = self.function_ranges_valid(valid);
        let bindings = self.bindings().iter().all(|binding| binding.valid(valid));
        let reexports = self
            .reexports()
            .iter()
            .all(|row| valid(row.name) && valid(row.module) && valid(row.export));
        let declared_types = self
            .declared_types()
            .iter()
            .all(|(name, annotation)| valid(*name) && valid(*annotation))
            && self.type_signatures().iter().all(|(name, _)| valid(*name))
            && self.typed_values_valid(valid);
        let assignments = self.written_values_valid(valid);
        let members = self.value_rows_valid(valid)
            && self.members().iter().all(|member| {
                valid(member.range)
                    && valid(member.receiver)
                    && member.range.encloses(member.receiver)
                    && member.member.is_none_or(|name| {
                        valid(name)
                            && member.range.encloses(name)
                            && member.receiver.end <= name.start
                    })
            });
        let unsupported = self.unsupported_bindings().iter().copied().all(valid)
            && self.unread_places().iter().all(|range| {
                valid(*range)
                    || range.start == range.end
                        && usize::try_from(range.start).is_ok_and(|at| source.is_char_boundary(at))
            });
        let implementations = self.inherent_impls().iter().all(|row| {
            valid(row.range) && valid(row.type_path) && contains(row.range, row.type_path)
        });
        let rust = self.rust_rows_valid(&valid, limits);
        let flow = self.python_flow_valid(valid)
            && self.python_local_reads_valid(source, valid)
            && self.python_comprehension_reads().iter().copied().all(valid)
            && self
                .python_comprehension_reads()
                .windows(2)
                .all(|pair| pair[0].end <= pair[1].start)
            && self.python_initializers_valid(valid, limits);
        if !(edges
            && references
            && self.documented_types_valid(valid)
            && declared_types
            && functions
            && calls
            && bindings
            && reexports
            && assignments
            && members
            && self.member_aliases().iter().all(|alias| {
                valid(alias.name) && valid(alias.target) && alias.name.end <= alias.target.start
            })
            && self
                .member_aliases()
                .windows(2)
                .all(|pair| pair[0].name < pair[1].name)
            && unsupported
            && implementations
            && rust
            && flow)
        {
            return errors::syntax::facts_range_invalid().fail();
        }
        Ok(())
    }

    /// Whether the arguments and parameter types of JVM calls and methods are in order, within the
    /// limits and inside their call or method.
    fn jvm_rows_valid(&self, valid: impl Fn(ByteRange) -> bool, limits: SyntaxLimits) -> bool {
        self.0
            .jvm_arguments
            .windows(2)
            .all(|pair| pair[0].0 < pair[1].0)
            && self
                .0
                .jvm_methods
                .windows(2)
                .all(|pair| pair[0].0.start < pair[1].0.start)
            && self
                .0
                .jvm_methods
                .iter()
                .all(|(_, parameters)| parameters.len() <= limits.syntax_elements_max())
            && self.0.jvm_arguments.iter().all(|(range, arguments)| {
                valid(*range)
                    && arguments.len() <= limits.syntax_elements_max()
                    && arguments
                        .iter()
                        .all(|argument| valid(*argument) && range.encloses(*argument))
            })
            && self.0.jvm_methods.iter().all(|(range, parameters)| {
                valid(*range)
                    && parameters.iter().all(|&(parameter, rank)| {
                        valid(parameter)
                            && range.encloses(parameter)
                            && rank <= limits.syntax_elements_max()
                    })
            })
    }

    fn checked_argument_requires(
        &self,
        source: &str,
        limits: SyntaxLimits,
        ranges: BTreeSet<ByteRange>,
    ) -> bool {
        let captured = self
            .calls()
            .iter()
            .filter(|call| call.callee == StaticCallee::Direct && ranges.contains(&call.range))
            .map(|call| call.range)
            .collect::<BTreeSet<_>>();
        captured == ranges && javascript::checked_argument_require_ranges(source, limits, ranges)
    }

    fn python_initializers_valid(
        &self,
        valid: impl Fn(ByteRange) -> bool,
        limits: SyntaxLimits,
    ) -> bool {
        self.python_initializers().iter().all(|initializer| {
            valid(initializer.class)
                && valid(initializer.decorator)
                && initializer.decorator.end <= initializer.class.start
                && initializer
                    .base
                    .is_none_or(|base| valid(base) && initializer.class.encloses(base))
                && limits.accepts_rows(initializer.fields.len())
                && initializer.fields.iter().all(|field| {
                    valid(field.name)
                        && valid(field.annotation)
                        && initializer.class.encloses(field.name)
                        && initializer.class.encloses(field.annotation)
                        && field.name.end <= field.annotation.start
                })
        }) && self
            .python_keyword_arguments()
            .iter()
            .all(|&(call, name)| valid(call) && valid(name) && call.encloses(name))
    }

    fn python_local_reads_valid(&self, source: &str, valid: impl Fn(ByteRange) -> bool) -> bool {
        let spelling = |range: ByteRange| {
            source.get(usize::try_from(range.start).ok()?..usize::try_from(range.end).ok()?)
        };
        [
            self.python_local_reads(),
            self.python_captured_local_reads(),
            self.python_receiver_reads(),
            self.python_variadic_reads(),
        ]
        .into_iter()
        .all(|reads| {
            reads
                .windows(2)
                .all(|pair| pair[0].0.end <= pair[1].0.start)
                && reads.iter().all(|&(read, name)| {
                    valid(read)
                        && valid(name)
                        && name.end <= read.start
                        && spelling(read) == spelling(name)
                })
        })
    }

    fn python_flow_valid(&self, valid: impl Fn(ByteRange) -> bool) -> bool {
        self.loops()
            .iter()
            .chain(self.expression_scopes())
            .copied()
            .all(&valid)
            && self
                .evaluated_outside()
                .iter()
                .all(|(scope, iterable)| valid(*iterable) && contains(*scope, *iterable))
            && self.python_deletions().iter().all(|deletion| {
                valid(deletion.function)
                    && valid(deletion.block)
                    && valid(deletion.name)
                    && contains(deletion.function, deletion.block)
                    && contains(deletion.block, deletion.name)
            })
            && self
                .non_none_guards()
                .iter()
                .all(|(name, body)| valid(*name) && valid(*body) && name.end <= body.start)
            && self.class_checks().iter().all(|check| {
                valid(check.name)
                    && valid(check.annotation)
                    && valid(check.holds)
                    && valid(check.condition)
                    && (check.name.end <= check.annotation.start
                        || check.annotation.end <= check.name.start)
                    && contains(check.condition, check.name)
                    && contains(check.condition, check.annotation)
            })
            && self.python_returns().iter().all(|returned| {
                valid(returned.function)
                    && returned
                        .value
                        .is_none_or(|value| valid(value) && returned.function.end <= value.start)
            })
            && self.python_returns().is_sorted_by_key(|returned| {
                (
                    returned.function.start,
                    returned.value.map(|value| value.start),
                )
            })
            && self
                .python_operations()
                .iter()
                .all(|operation| operation.valid(&valid))
    }
}

impl StaticCall {
    /// Whether an opening tag of an ECMAScript source makes this call. Behind `new` and in a
    /// tag alone something stands before the callee.
    #[must_use]
    pub fn is_tag(&self) -> bool {
        self.callee != StaticCallee::Constructor && self.range.start < self.callee_range.start
    }

    fn valid(&self, valid: impl Fn(ByteRange) -> bool) -> bool {
        let inside = |range| valid(range) && contains(self.callee_range, range);
        let member = match self.callee {
            StaticCallee::Member { receiver, member } => inside(receiver) && inside(member),
            StaticCallee::JvmObject { owner, member } => {
                valid(owner) && contains(owner, self.range) && inside(member)
            }
            StaticCallee::Direct
            | StaticCallee::Qualified
            | StaticCallee::Constructor
            | StaticCallee::Unsupported => true,
        };
        valid(self.range)
            && inside(self.callee_range)
            && contains(self.range, self.callee_range)
            && member
    }
}

impl StaticBinding {
    fn valid(&self, valid: impl Fn(ByteRange) -> bool) -> bool {
        let evidence = match self.kind {
            StaticBindingKind::JavaScriptImport { module, export }
            | StaticBindingKind::PythonImport { module, export } => {
                valid(module) && export.is_none_or(&valid)
            }
            StaticBindingKind::JavaScriptRequire {
                module,
                export,
                require,
            } => valid(module) && export.is_none_or(&valid) && valid(require),
            StaticBindingKind::JavaScriptEdgeNamespace { module }
            | StaticBindingKind::PythonModule { module } => valid(module),
            StaticBindingKind::JavaScriptTypeImport { module, export } => {
                valid(module) && valid(export)
            }
            StaticBindingKind::JavaScriptClassValue { body } => {
                valid(body) && self.scope.encloses(body) && self.name.end <= body.start
            }
            StaticBindingKind::JavaScriptInstance { constructor }
            | StaticBindingKind::JavaScriptConstInstance { constructor }
            | StaticBindingKind::PythonInstance { constructor } => valid(constructor),
            StaticBindingKind::PythonReceiver { class_name } => valid(class_name),
            StaticBindingKind::PythonAnnotation { annotation } => valid(annotation),
            StaticBindingKind::PythonFunction {
                annotation,
                decorator,
                result: _,
            } => valid(annotation) && decorator.is_none_or(&valid),
            StaticBindingKind::PythonAlias { value } => valid(value),
            StaticBindingKind::PythonElement { iterable, position } => {
                valid(iterable) && position.is_none_or(|position| position.index < position.count)
            }
            StaticBindingKind::PythonUnpacked { value, position } => {
                valid(value) && position.index < position.count
            }
            StaticBindingKind::PythonNone { branch } => branch.is_none_or(|branch| {
                valid(branch.statement)
                    && contains(branch.statement, branch.clause)
                    && contains(branch.clause, self.name)
            }),
            StaticBindingKind::PythonMemberWrite { receiver } => valid(receiver),
            StaticBindingKind::RustUse { path } => valid(path),
            StaticBindingKind::RustExternCrate { crate_name } => {
                valid(crate_name)
                    && self.scope.encloses(crate_name)
                    && (crate_name == self.name || crate_name.end <= self.name.start)
            }
            StaticBindingKind::RustReceiver { type_path } => valid(type_path),
            StaticBindingKind::RustValue { initializer, .. } => valid(initializer),
            StaticBindingKind::JvmImport { target, .. }
            | StaticBindingKind::JvmReceiver { target, .. } => valid(target),
            StaticBindingKind::Local
            | StaticBindingKind::Shadow
            | StaticBindingKind::TypeScriptInference
            | StaticBindingKind::JavaScriptTypeDeclaration
            | StaticBindingKind::PythonEmptyList
            | StaticBindingKind::PythonGlobal
            | StaticBindingKind::PythonNonlocal
            | StaticBindingKind::RustBlockType
            | StaticBindingKind::RustTypeParameter => true,
        };
        valid(self.name)
            && valid(self.scope)
            && contains(self.scope, self.name)
            && self.scope.start <= self.available_from
            && self.available_from <= self.scope.end
            && evidence
    }
}

fn contains(outer: ByteRange, inner: ByteRange) -> bool {
    outer.start <= inner.start && inner.end <= outer.end
}

fn vector_capacity<T>(items: &Vec<T>) -> usize {
    items.capacity().saturating_mul(std::mem::size_of::<T>())
}

enum Grammar<'source> {
    Jvm(crate::jvm::static_facts::CallScopes),
    Python(
        &'static python_edges::EdgePythonKinds,
        python_edges::Names<'source>,
    ),
    JavaScript(
        &'static javascript::Kinds,
        javascript::Documentation,
        javascript::ModuleRows,
    ),
    /// With the places the parser could not read.
    Rust(
        &'static rust::Kinds,
        crate::provider::RowBudget,
        Vec<ByteRange>,
        rust::Macros<'source>,
    ),
}

/// Rows one walk captured, before the checks over the whole file.
#[derive(Debug, Clone)]
pub(crate) struct CapturedRows {
    facts: StaticFacts,
    grammar: GrammarRows,
}

impl CapturedRows {
    pub(crate) fn retained_bytes(&self) -> usize {
        let grammar = match &self.grammar {
            GrammarRows::Python(names) => names.retained_bytes(),
            GrammarRows::Rust { macros, .. } => macros.retained_bytes(),
            // The rows of JavaScript are counted, not stored.
            GrammarRows::Jvm | GrammarRows::JavaScript(_) => 0,
        };
        self.facts.retained_bytes() + grammar
    }
}

/// Captured rows only one grammar has.
#[derive(Debug, Clone)]
enum GrammarRows {
    Jvm,
    Python(python_edges::NameRows),
    Rust {
        macros: rust::MacroRows,
        /// What the imports took of their budget at most.
        charged: usize,
    },
    JavaScript(javascript::ModuleRows),
}

#[cfg(test)]
std::thread_local! {
    static ANCESTOR_VISITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

pub(crate) struct Capture<'source> {
    grammar: Grammar<'source>,
    /// Outermost opaque Rust node or JavaScript ancestor that excludes value references.
    opaque: Option<usize>,
    unions: Vec<(usize, ByteRange, Option<ByteRange>)>,
    functions: Vec<(usize, usize)>,
    source: &'source str,
    facts: StaticFacts,
    edge_heritage: Option<&'static heritage_edges::EdgeHeritageKinds>,
}

impl<'source> Capture<'source> {
    pub(crate) fn for_jvm(source: &'source str, language: crate::JvmLanguage) -> Self {
        Self {
            opaque: None,
            unions: Vec::new(),
            functions: Vec::new(),
            grammar: Grammar::Jvm(crate::jvm::static_facts::CallScopes::new(language)),
            source,
            facts: StaticFacts::default(),
            edge_heritage: None,
        }
    }

    pub(crate) fn for_javascript(source: &'source str) -> Self {
        Self {
            opaque: None,
            unions: Vec::new(),
            functions: Vec::new(),
            grammar: Grammar::JavaScript(
                javascript::kinds(),
                javascript::Documentation::default(),
                javascript::ModuleRows::default(),
            ),
            edge_heritage: Some(heritage_edges::edge_javascript_kinds()),
            source,
            facts: StaticFacts::default(),
        }
    }

    pub(crate) fn for_edge_typescript(
        source: &'source str,
        dialect: crate::typescript::TypeScriptDialect,
    ) -> Self {
        Self {
            opaque: None,
            unions: Vec::new(),
            functions: Vec::new(),
            grammar: Grammar::JavaScript(
                javascript::edge_typescript_kinds(dialect),
                javascript::Documentation::default(),
                javascript::ModuleRows::default(),
            ),
            edge_heritage: Some(heritage_edges::edge_typescript_kinds(dialect)),
            source,
            facts: StaticFacts::default(),
        }
    }

    pub(crate) fn for_edge_python(source: &'source str) -> Self {
        Self {
            opaque: None,
            unions: Vec::new(),
            functions: Vec::new(),
            grammar: Grammar::Python(
                python_edges::edge_python_kinds(),
                python_edges::Names::default(),
            ),
            source,
            facts: StaticFacts::default(),
            edge_heritage: Some(heritage_edges::edge_python_kinds()),
        }
    }

    pub(crate) fn for_rust(source: &'source str, limits: SyntaxLimits) -> Self {
        Self {
            opaque: None,
            unions: Vec::new(),
            functions: Vec::new(),
            grammar: Grammar::Rust(
                rust::kinds(),
                crate::provider::RowBudget::new(limits),
                Vec::new(),
                rust::Macros::default(),
            ),
            edge_heritage: Some(heritage_edges::edge_rust_kinds()),
            source,
            facts: StaticFacts::default(),
        }
    }

    pub(crate) fn record(
        &mut self,
        visited: crate::extract::Visited<'_, '_>,
        depth: usize,
    ) -> Result<(), RiftError> {
        let syntax_element = visited.syntax_element();
        // A recovery node can be extra and still have named children. End
        // the preceding sibling's exclusion before any early return.
        self.opaque = self.opaque.filter(|start| *start < depth);
        let mut blocked = self.opaque.is_some();
        match &mut self.grammar {
            Grammar::Jvm(scopes) => scopes.enter(visited, depth),
            Grammar::Python(kinds, names) => kinds.enter(visited, depth, self.source, names),
            Grammar::Rust(kinds, ..) => {
                #[cfg(test)]
                ANCESTOR_VISITS.set(ANCESTOR_VISITS.get() + 1);
                // An error at the root may still have complete items before the
                // unfinished function. record_error marks the unread tail first.
                let root_error = visited.enclosing(0).syntax_element().is_error();
                blocked |= syntax_element.is_missing()
                    || (syntax_element.is_error() && visited.position() != 0)
                    || (root_error
                        && self
                            .facts
                            .0
                            .unsupported_bindings
                            .first()
                            .is_some_and(|tail| {
                                u64::try_from(syntax_element.end_byte())
                                    .is_ok_and(|end| end > tail.start)
                            }));
                if blocked || kinds.opaque(syntax_element) {
                    self.opaque.get_or_insert(depth);
                }
            }
            Grammar::JavaScript(kinds, ..) => {
                if kinds.excludes_values(syntax_element) {
                    self.opaque.get_or_insert(depth);
                }
                while self
                    .functions
                    .last()
                    .is_some_and(|(level, _)| *level >= depth)
                {
                    self.functions.pop();
                }
                if kinds.function_scopes.contains(&syntax_element.kind_id()) {
                    self.functions.push((depth, visited.position()));
                }
            }
        }
        if (syntax_element.is_error() || syntax_element.is_missing())
            && let Grammar::Rust(kinds, _, unread, _) = &mut self.grammar
        {
            kinds.record_error(visited, self.source, unread, &mut self.facts.0)?;
        }
        if syntax_element.is_missing() {
            return Ok(());
        }
        if syntax_element.is_extra() {
            if let Grammar::JavaScript(kinds, documentation, _) = &mut self.grammar {
                kinds.record_comment(visited, self.source, documentation, &mut self.facts.0)?;
            }
            return Ok(());
        }
        if let Some(heritage) = self.edge_heritage {
            heritage.record_edge(visited, &mut self.facts.0)?;
        }
        match &mut self.grammar {
            Grammar::Jvm(scopes) => {
                crate::jvm::static_facts::record(scopes, visited, &mut self.facts.0)
            }
            Grammar::Python(kinds, names) => {
                kinds.record_edge(visited, self.source, &mut self.facts.0, names)
            }
            Grammar::JavaScript(kinds, documentation, modules) => {
                kinds.record_type_union_branch(
                    visited,
                    depth,
                    &mut self.unions,
                    &mut self.facts.0,
                )?;
                kinds.record(
                    visited,
                    self.source,
                    documentation,
                    &mut self.facts.0,
                    blocked,
                    self.functions.last().map(|&(_, at)| visited.enclosing(at)),
                )?;
                modules.take(&mut self.facts.0);
                Ok(())
            }
            Grammar::Rust(kinds, budget, _, macros) => {
                if blocked {
                    return Ok(());
                }
                kinds.record(visited, self.source, &mut self.facts.0, budget, macros)
            }
        }
    }

    /// The facts captured so far.
    pub(crate) const fn facts(&self) -> &StaticFacts {
        &self.facts
    }

    /// Adds the length of every row list, in the order [`Self::join`] takes them.
    pub(crate) fn lengths(&self, lengths: &mut Vec<usize>) {
        self.facts.0.lengths(lengths);
        match &self.grammar {
            Grammar::Jvm(_) => {}
            Grammar::Python(_, names) => names.rows.lengths(lengths),
            Grammar::Rust(_, _, _, macros) => macros.rows.lengths(lengths),
            Grammar::JavaScript(_, _, modules) => modules.lengths(lengths),
        }
    }

    /// The rows captured so far.
    pub(crate) fn rows(&self) -> CapturedRows {
        let grammar = match &self.grammar {
            Grammar::Jvm(_) => GrammarRows::Jvm,
            Grammar::Python(_, names) => GrammarRows::Python(names.rows.clone()),
            Grammar::Rust(_, budget, _, macros) => GrammarRows::Rust {
                macros: macros.rows.clone(),
                charged: budget.consumed(),
            },
            Grammar::JavaScript(_, _, modules) => GrammarRows::JavaScript(modules.clone()),
        };
        CapturedRows {
            facts: self.facts.clone(),
            grammar,
        }
    }

    /// Puts the rows of `kept` that an edit left unchanged around the captured ones. `None`
    /// when one has no clear new place, and when the imports can exceed their budget.
    pub(crate) fn join(
        &mut self,
        kept: CapturedRows,
        join: &mut crate::extract::Join,
    ) -> Option<()> {
        self.facts.0.join(kept.facts.0, join)?;
        match (&mut self.grammar, kept.grammar) {
            (Grammar::Jvm(_), GrammarRows::Jvm) => Some(()),
            (Grammar::Python(_, names), GrammarRows::Python(rows)) => names.rows.join(rows, join),
            (
                Grammar::Rust(_, budget, _, macros),
                GrammarRows::Rust {
                    macros: rows,
                    charged,
                },
            ) => {
                for _ in 0..charged {
                    budget.consume().ok()?;
                }
                macros.rows.join(rows, join)
            }
            (Grammar::JavaScript(_, _, modules), GrammarRows::JavaScript(rows)) => {
                modules.join(rows, join)
            }
            _ => None,
        }
    }

    pub(crate) fn finish(mut self) -> StaticFacts {
        match self.grammar {
            Grammar::Rust(_, _, unread, macros) => {
                rust::Kinds::close_unread(unread, &mut self.facts.0);
                self.facts.0.rust_pattern_bindings.sort_unstable();
                self.facts.0.rust_file_prelude = macros.shadowed();
                self.facts.0.rust_crate_prelude = macros.crate_shadowed();
            }
            Grammar::JavaScript(_, _, modules) => {
                modules.settle(&mut self.facts.0);
                let skippable = &mut self.facts.0.skippable;
                skippable.dedup_by(|skipped, last| last.encloses(*skipped));
                self.facts.0.written_lists.sort_unstable();
                javascript::settle_class_values(self.source, &mut self.facts.0);
            }
            Grammar::Jvm(_) => self.facts.0.jvm_arguments.sort_unstable_by_key(|row| row.0),
            Grammar::Python(_, _) => {}
        }
        self.facts
    }

    /// Finishes a Python capture with the facts that need the whole tree.
    pub(crate) fn finish_python(
        mut self,
        root: tree_sitter::Node<'_>,
        limits: SyntaxLimits,
    ) -> Result<(StaticFacts, bool), RiftError> {
        let Grammar::Python(kinds, names) = self.grammar else {
            return Ok((self.facts, false));
        };
        kinds.close_lists(root, self.source, &mut self.facts.0)?;
        kinds.record_unread(root, self.source, limits, &mut self.facts.0)?;
        let invalid_default = !names.rows.invalid_type_parameter_defaults.is_empty();
        names.close(self.source, &mut self.facts.0);
        Ok((self.facts, invalid_default))
    }

    pub(crate) fn record_commonjs_exports(
        &mut self,
        closed: Option<StaticCommonJsExport>,
        expression: bool,
    ) {
        self.facts.0.commonjs_export = closed;
        self.facts.0.commonjs_expression_export = expression;
    }
}

fn kind(grammar: &Language, name: &str) -> u16 {
    let id = grammar.id_for_node_kind(name, true);
    assert!(
        id != 0,
        "the pinned static-analysis grammar must define kind {name}"
    );
    id
}

fn field(grammar: &Language, name: &str) -> u16 {
    grammar
        .field_id_for_name(name)
        .unwrap_or_else(|| panic!("the pinned static-analysis grammar must define field {name}"))
        .get()
}

fn identifier(syntax_element: Node<'_>, id: u16) -> Option<Node<'_>> {
    (syntax_element.kind_id() == id && !syntax_element.is_missing()).then_some(syntax_element)
}

/// The nearest ancestor of one of `kinds`, read from the parents the walk recorded.
///
/// `Node::parent` searches again from the root on every call, so a capture rule that
/// asks it for every syntax element costs the tree's width and depth each time.
fn enclosing<'walk, 'tree>(
    visited: Visited<'walk, 'tree>,
    kinds: &[u16],
) -> Option<Visited<'walk, 'tree>> {
    let mut parent = visited.parent();
    // Capture runs after the shared syntax walk has admitted each syntax element's depth.
    while let Some(candidate) = parent {
        if kinds.contains(&candidate.syntax_element().kind_id()) {
            return Some(candidate);
        }
        parent = candidate.parent();
    }
    None
}

fn binding(
    name: Node<'_>,
    scope: Node<'_>,
    available_from: u64,
    kind: StaticBindingKind,
) -> Result<StaticBinding, RiftError> {
    Ok(StaticBinding {
        name: byte_range(name)?,
        scope: byte_range(scope)?,
        available_from,
        kind,
    })
}

fn call(
    syntax_element: Node<'_>,
    callee: Node<'_>,
    shape: StaticCallee,
) -> Result<StaticCall, RiftError> {
    Ok(StaticCall {
        range: byte_range(syntax_element)?,
        callee_range: byte_range(callee)?,
        callee: shape,
    })
}

#[cfg(test)]
mod commonjs_argument_require_tests {
    use super::{ReferenceRole, StaticFacts, StaticReference};
    use crate::javascript::JavaScriptSyntaxProvider;
    use crate::{SyntaxFacts, SyntaxFactsParts, SyntaxLimits, SyntaxProvider, SyntaxSource};

    #[test]
    fn direct_argument_require_evidence_restores_only_its_original_checked_shape() {
        const SOURCE: &str = "const first = require('./leaf');\nwrap(require('./leaf'));\n";
        const LEGACY: &str = "import './leaf';";
        let fixture_file_key_1 = rift_core::FileKey::released(
            concat!(
                module_path!(),
                "::direct_argument_require_evidence_restores_only_its_original_checked_shape"
            )
            .to_owned(),
            "1".to_owned(),
            "source".to_owned(),
        );
        let fixture_file_key_2 = rift_core::FileKey::released(
            concat!(
                module_path!(),
                "::direct_argument_require_evidence_restores_only_its_original_checked_shape"
            )
            .to_owned(),
            "2".to_owned(),
            "source".to_owned(),
        );

        let path = rift_core::ProjectPath::new("index.js").expect("path");
        let limits = SyntaxLimits::default();
        let capture = |source| {
            JavaScriptSyntaxProvider::default()
                .analyze(
                    SyntaxSource {
                        path: &path,
                        text: source,
                        identity: Some(&fixture_file_key_1),
                    },
                    limits,
                )
                .expect("original JavaScript")
        };
        let document = capture(SOURCE);
        let captured = document.facts();
        let facts = captured.static_facts().expect("captured facts");
        let restored = StaticFacts::from_parts(SOURCE, limits, facts.0.clone())
            .expect("checked source range restores");
        assert_eq!(&restored, facts);
        let parts = SyntaxFactsParts {
            origin: captured.origin(),
            places: captured.places().clone(),
            language: captured.language().clone(),
            symbols: captured.symbols().to_vec(),
            left_out_symbols: captured.left_out_symbols().to_vec(),
            export_bindings: captured.export_bindings().map(<[_]>::to_vec),
            macro_invocations: None,
            scope: None,
            static_facts: Some(restored.clone()),
            has_errors: captured.has_errors(),
            variance_errors_only: false,
            left_out_declarations: captured.left_out_declaration_count(),
            markdown_facts: None,
            source_identity: fixture_file_key_2.clone(),
        };
        let whole =
            SyntaxFacts::from_parts(SOURCE, limits, parts).expect("checked JavaScript facts");
        assert_eq!(whole.static_facts(), Some(facts));
        let requires = restored
            .references()
            .iter()
            .filter(|reference| reference.role == ReferenceRole::Import)
            .collect::<Vec<_>>();
        assert_eq!(requires.len(), 1);
        let first = facts.calls().first().expect("standalone initialization");
        let mut wrong = facts.0.clone();
        wrong.references.push(StaticReference {
            target: first.range,
            role: ReferenceRole::Import,
        });
        assert!(StaticFacts::from_parts(SOURCE, limits, wrong).is_err());
        let mut no_call = facts.0.clone();
        no_call
            .calls
            .retain(|call| call.range != requires[0].target);
        assert!(StaticFacts::from_parts(SOURCE, limits, no_call).is_err());
        let mut duplicate = facts.0.clone();
        duplicate.references.push(*requires[0]);
        assert!(StaticFacts::from_parts(SOURCE, limits, duplicate).is_err());

        let document = capture(LEGACY);
        let legacy = document.facts().static_facts().expect("legacy facts");
        let restored = StaticFacts::from_parts(LEGACY, limits, legacy.0.clone())
            .expect("ordinary side-effect import facts restore");
        assert_eq!(&restored, legacy);
        let mut wrong_role = legacy.0.clone();
        wrong_role.references.push(StaticReference {
            target: crate::ByteRange { start: 8, end: 14 },
            role: ReferenceRole::Import,
        });
        assert!(StaticFacts::from_parts(LEGACY, limits, wrong_role).is_err());
    }
}

#[cfg(test)]
mod rust_local_read_tests {
    use super::StaticFacts;
    use crate::rust::RustSyntaxProvider;
    use crate::{SyntaxLimits, SyntaxProvider, SyntaxSource};

    #[test]
    fn condition_lookup_keeps_all_overlaps_and_stops_at_adjacent_items() {
        use super::{ByteRange, StaticConditionalItem};

        let mut facts = StaticFacts::default();
        for (start, end) in [(3, 5), (1, 10), (6, 8), (3, 5), (8, 12)] {
            let range = ByteRange { start, end };
            facts.0.conditional_items.push(StaticConditionalItem {
                range,
                attribute: range,
            });
        }
        for start in 0..13 {
            for end in start + 1..=13 {
                let mut expected = facts
                    .conditional_items()
                    .iter()
                    .map(|item| item.range)
                    .filter(|item| item.start < end && start < item.end)
                    .collect::<Vec<_>>();
                let mut actual = facts
                    .conditions_overlapping(ByteRange { start, end })
                    .map(|item| item.range)
                    .collect::<Vec<_>>();
                expected.sort_unstable();
                actual.sort_unstable();
                assert_eq!(actual, expected, "{start}..{end}");
            }
        }
    }

    #[test]
    fn test_rust_local_reads_restore_after_existing_field_references() {
        let fixture_file_key_1 = rift_core::FileKey::released(
            concat!(
                module_path!(),
                "::test_rust_local_reads_restore_after_existing_field_references"
            )
            .to_owned(),
            "1".to_owned(),
            "source".to_owned(),
        );

        let source = "struct Item { value: u8 }\nfn choose(item: Item) -> u8 { let local = item.value; local + item.value }\n";
        let path = rift_core::ProjectPath::new("src/lib.rs").expect("path");
        let limits = SyntaxLimits::default();
        let parsed = RustSyntaxProvider::default()
            .analyze(
                SyntaxSource {
                    path: &path,
                    text: source,
                    identity: Some(&fixture_file_key_1),
                },
                limits,
            )
            .expect("original Rust source");
        let facts = parsed.facts().static_facts().expect("captured facts");
        let restored = StaticFacts::from_parts(source, limits, facts.0.clone())
            .expect("checked original references");
        let split = restored.rust_local_reference_start(source);
        let written = |reference: &super::StaticReference| {
            &source[usize::try_from(reference.target.start).expect("start")
                ..usize::try_from(reference.target.end).expect("end")]
        };
        assert_eq!(
            restored.references()[..split]
                .iter()
                .map(written)
                .collect::<Vec<_>>(),
            ["Item", "item.value", "item.value"]
        );
        assert_eq!(
            restored.references()[split..]
                .iter()
                .map(written)
                .collect::<Vec<_>>(),
            ["item", "local", "item"]
        );
        let mut earlier = facts.0.clone();
        earlier.references.truncate(split);
        let earlier = StaticFacts::from_parts(source, limits, earlier).expect("earlier Rust rows");
        assert_eq!(
            earlier.rust_local_reference_start(source),
            earlier.references().len()
        );
    }
}

#[cfg(test)]
mod typescript_union_branch_tests {
    use super::{StaticFacts, StaticFactsParts};
    use crate::{ByteRange, SyntaxLimits, SyntaxProvider, SyntaxSource, TypeScriptDialect};

    #[test]
    fn nested_expressions_keep_parent_visits_linear_across_languages() {
        let n = 600;
        let mut counts = Vec::new();
        for (extension, opening, item, closing, suffix) in [
            ("js", "const value = ", "{a:", "}", ";"),
            ("js", "", "eval(", ")", ";"),
            ("ts", "", "await ", "", ";"),
            ("js", "var ", "[x,", "]", " = items;"),
            ("ts", "var ", "[x,", "]", " = items;"),
            ("py", "", "[x,", "]", " = items\n"),
            ("py", "", "x = ", "", "\n"),
            ("rs", "fn read() {", "f(x,", ")", ";}"),
            ("java", "class Read {int run(){return ", "f(x,", ")", ";}}"),
            ("kt", "fun run() = ", "f(x,", ")", "\n"),
            ("c", "int run(){return ", "f(x,", ")", ";}"),
        ] {
            let text = format!("{opening}{}x{}{suffix}", item.repeat(n), closing.repeat(n));
            let path = rift_core::ProjectPath::new(format!("sample.{extension}")).expect("path");
            let provider = crate::registry::provider_for_extension(extension).expect("provider");
            crate::extract::PARENT_STEPS.set(0);
            let doc = provider
                .analyze(
                    SyntaxSource {
                        path: &path,
                        text: &text,
                        identity: None,
                    },
                    SyntaxLimits::DEFAULT.for_index(),
                )
                .expect("nested expression");
            let steps = crate::extract::PARENT_STEPS.get();
            let elements = doc.syntax_elements().len();
            if matches!(extension, "java" | "kt") {
                let facts = doc.facts().static_facts().expect("JVM facts");
                assert_eq!(facts.calls().len(), n, "{extension}");
            }
            counts.push((extension, item, steps, elements, doc.has_errors()));
        }
        assert!(
            counts
                .iter()
                .all(|(_, _, steps, elements, errors)| !errors && *steps <= 32 * elements),
            "{counts:?}"
        );
    }

    #[test]
    fn python_lists_and_calls_keep_parent_visits_linear() {
        let path = rift_core::ProjectPath::new("sample.py").expect("path");
        let provider = crate::registry::provider_for_extension("py").expect("Python");
        for (start, end) in [("[x,", "]"), ("f(x,", ")")] {
            let text = format!(
                "def read(x):\n    return {}0{}\n",
                start.repeat(1200),
                end.repeat(1200)
            );
            crate::extract::PARENT_STEPS.set(0);
            let doc = provider
                .analyze(
                    SyntaxSource {
                        path: &path,
                        text: &text,
                        identity: None,
                    },
                    SyntaxLimits::DEFAULT.for_index(),
                )
                .expect("nested expression");
            assert!(!doc.has_errors());
            let steps = crate::extract::PARENT_STEPS.get();
            let elements = doc.syntax_elements().len();
            assert!(
                steps <= 32 * elements,
                "{steps} parent visits for {elements} elements"
            );
            let facts = doc.facts().static_facts().expect("facts");
            assert_eq!(facts.python_local_reads().len(), 1200);
            assert_eq!(facts.calls().len(), if end == ")" { 1200 } else { 0 });
        }
    }

    #[test]
    fn deep_expressions_and_union_chains_visit_ancestors_once() {
        let nested = format!("fn f() {{ {}1{}; }}", "(".repeat(1500), ")".repeat(1500));
        let union = format!("type U = Promise<{}{{a:0}}>;", "{a:1} | ".repeat(1500));
        for (extension, text) in [("ts", union), ("rs", nested)] {
            let path = rift_core::ProjectPath::new(format!("sample.{extension}")).expect("path");
            let provider = crate::registry::provider_for_extension(extension).expect("provider");
            super::ANCESTOR_VISITS.set(0);
            crate::extract::PARENT_STEPS.set(0);
            let doc = provider
                .analyze(
                    SyntaxSource {
                        path: &path,
                        text: &text,
                        identity: None,
                    },
                    SyntaxLimits::DEFAULT.for_index(),
                )
                .expect("deep expression");
            assert!(!doc.has_errors());
            let visits = super::ANCESTOR_VISITS.get();
            assert!(crate::extract::PARENT_STEPS.get() <= 32 * doc.syntax_elements().len());
            assert!((1500..=doc.syntax_elements().len()).contains(&visits));
            if extension == "ts" {
                assert_eq!(
                    doc.facts()
                        .static_facts()
                        .expect("facts")
                        .typescript_union_branches()
                        .len(),
                    1501
                );
            }
        }
    }

    #[test]
    fn nested_loops_check_each_identifier_without_rewalking_the_tree() {
        let text = format!(
            "function read({{item}}) {{ {} use(item); }}",
            "for (let i = 0; i < 1; i++) ".repeat(1500)
        );
        let path = rift_core::ProjectPath::new("sample.js").expect("path");
        let provider = crate::registry::provider_for_extension("js").expect("JavaScript");
        crate::extract::PARENT_STEPS.set(0);
        let document = provider
            .analyze(
                SyntaxSource {
                    path: &path,
                    text: &text,
                    identity: None,
                },
                SyntaxLimits::DEFAULT.for_index(),
            )
            .expect("loop declarations");
        let steps = crate::extract::PARENT_STEPS.get();
        let elements = document.syntax_elements().len();
        assert!(
            steps <= 32 * elements,
            "{steps} parent visits for {elements} elements"
        );
        assert!(
            document
                .symbols()
                .iter()
                .any(|symbol| symbol.name == "item")
        );
        assert_eq!(
            document
                .symbols()
                .iter()
                .filter(|symbol| symbol.name == "i")
                .count(),
            1500
        );
        assert!(
            document
                .facts()
                .static_facts()
                .expect("facts")
                .references()
                .iter()
                .any(|reference| reference.target.start == text.rfind("item").expect("use") as u64)
        );
    }

    #[test]
    fn a_deep_rust_import_materializes_one_path() {
        super::rust::IMPORT_STEPS.set(0);
        let text = format!(
            "pub fn kept() {{}} use {}b{};",
            "a::{".repeat(4200),
            "}".repeat(4200)
        );
        let path = rift_core::ProjectPath::new("sample.rs").expect("path");
        let doc = crate::RustSyntaxProvider::default()
            .analyze(
                SyntaxSource {
                    path: &path,
                    text: &text,
                    identity: None,
                },
                SyntaxLimits::DEFAULT.for_index(),
            )
            .expect("one leaf");
        assert!(doc.symbols().iter().any(|symbol| symbol.name == "kept"));
        let uses = doc.facts().static_facts().expect("facts").rust_uses();
        assert_eq!(uses.len(), 1);
        assert_eq!(uses[0].path.len(), 4201);
        assert_eq!(super::rust::IMPORT_STEPS.get(), 4200 * 3 + 1);
    }

    #[test]
    fn test_typescript_union_branch_facts_restore_written_owner_union_and_branch() {
        const SOURCE: &str = concat!(
            "type Direct = { prior: number } | { prior: string };\n",
            "type Wrapped = Promise<{ value: number } | { value: string }>;\n",
            "declare function read(): { result: number } | { result: string };\n",
            "declare function accept(input: { other: number } | { other: string }): void;\n",
        );
        let fixture_file_key_1 = rift_core::FileKey::released(
            concat!(
                module_path!(),
                "::test_typescript_union_branch_facts_restore_written_owner_union_and_branch"
            )
            .to_owned(),
            "1".to_owned(),
            "source".to_owned(),
        );

        let path = rift_core::ProjectPath::new("reader.d.ts").expect("source path");
        let limits = SyntaxLimits::default();
        let doc = TypeScriptDialect::TypeScript
            .provider()
            .analyze(
                SyntaxSource {
                    path: &path,
                    text: SOURCE,
                    identity: Some(&fixture_file_key_1),
                },
                limits,
            )
            .expect("authored union types");
        let captured = doc.facts().static_facts().expect("captured branches");
        let rows = captured.typescript_union_branches();
        let written = |range: ByteRange| {
            let start = usize::try_from(range.start).expect("source start");
            let end = usize::try_from(range.end).expect("source end");
            SOURCE.get(start..end).expect("written type range")
        };
        assert_eq!(rows.len(), 4);
        for (same_union, prefix, names) in [
            (
                &rows[..2],
                "type Wrapped",
                ["{ value: number }", "{ value: string }"],
            ),
            (
                &rows[2..],
                "function read()",
                ["{ result: number }", "{ result: string }"],
            ),
        ] {
            assert!(written(same_union[0].owner).starts_with(prefix));
            assert_eq!(same_union[0].owner, same_union[1].owner);
            assert_eq!(same_union[0].union, same_union[1].union);
            assert_eq!(
                written(same_union[0].union),
                format!("{} | {}", names[0], names[1])
            );
            assert_eq!(
                [written(same_union[0].branch), written(same_union[1].branch)],
                names
            );
        }
        let restored = StaticFacts::from_parts(SOURCE, limits, captured.0.clone())
            .expect("restore checked union spans");
        assert_eq!(&restored, captured);
        let mut earlier = captured.0.clone();
        earlier.typescript_union_branches = StaticFactsParts::default().typescript_union_branches;
        let prior =
            StaticFacts::from_parts(SOURCE, limits, earlier).expect("earlier facts restore");
        assert!(prior.typescript_union_branches().is_empty());
        assert_eq!(prior.body_members(), captured.body_members());
        let mut invalid = captured.0.clone();
        invalid.typescript_union_branches[0].owner = invalid.typescript_union_branches[0].branch;
        assert!(StaticFacts::from_parts(SOURCE, limits, invalid).is_err());
    }
}

#[cfg(test)]
mod python_local_read_tests {
    use super::{StaticFacts, StaticFactsParts};
    use crate::python::PythonSyntaxProvider;
    use crate::{ByteRange, SyntaxLimits, SyntaxProvider, SyntaxSource};

    #[test]
    fn test_python_parameter_capture_restores_body_reads_only() {
        let fixture_file_key_1 = rift_core::FileKey::released(
            concat!(
                module_path!(),
                "::test_python_parameter_capture_restores_body_reads_only"
            )
            .to_owned(),
            "1".to_owned(),
            "source".to_owned(),
        );

        let source = "name = 1\ndef pick(name: int = name):\n    return name\n";
        let occurrences = source.match_indices("name").collect::<Vec<_>>();
        assert_eq!(occurrences.len(), 4);
        let range = |index: usize| {
            let start = u64::try_from(occurrences[index].0).expect("source offset");
            ByteRange {
                start,
                end: start + 4,
            }
        };
        let captured = PythonSyntaxProvider::default()
            .analyze(
                SyntaxSource {
                    path: &rift_core::ProjectPath::new("pick.py").expect("path"),
                    text: source,
                    identity: Some(&fixture_file_key_1),
                },
                SyntaxLimits::default(),
            )
            .expect("authored Python source");
        let parameter = captured
            .symbols()
            .iter()
            .find(|symbol| symbol.is_python_parameter())
            .expect("parameter syntax token");
        assert_eq!(parameter.qualified_name, "pick.name");
        assert_eq!(parameter.name_range, Some(range(1)));
        assert_eq!(parameter.item_range, range(1));
        let original = captured.facts().static_facts().expect("captured facts");
        assert_eq!(original.python_local_reads(), [(range(3), range(1))]);
        let restored = StaticFacts::from_parts(source, SyntaxLimits::default(), original.0.clone())
            .expect("restored read/name pair");
        assert_eq!(&restored, original);
    }

    #[test]
    fn test_python_captured_local_read_restores_separately_from_direct_reads() {
        let fixture_file_key_1 = rift_core::FileKey::released(
            concat!(
                module_path!(),
                "::test_python_captured_local_read_restores_separately_from_direct_reads"
            )
            .to_owned(),
            "1".to_owned(),
            "source".to_owned(),
        );

        let source = "def outer(parameter):\n    local = 1\n    def nested():\n        return local + parameter\n    return local\n";
        let local: Vec<_> = source
            .match_indices("local")
            .map(|(start, _)| {
                let start = u64::try_from(start).expect("source offset");
                ByteRange {
                    start,
                    end: start + 5,
                }
            })
            .collect();
        let captured = PythonSyntaxProvider::default()
            .analyze(
                SyntaxSource {
                    path: &rift_core::ProjectPath::new("pick.py").expect("path"),
                    text: source,
                    identity: Some(&fixture_file_key_1),
                },
                SyntaxLimits::default(),
            )
            .expect("authored Python source");
        let original = captured.facts().static_facts().expect("captured facts");
        assert_eq!(original.python_local_reads(), [(local[2], local[0])]);
        assert_eq!(
            original.python_captured_local_reads(),
            [(local[1], local[0])]
        );
        let restored = StaticFacts::from_parts(source, SyntaxLimits::default(), original.0.clone())
            .expect("restored captured and direct read/name pairs");
        assert_eq!(&restored, original);
        let mut inverted = original.0.clone();
        inverted.python_captured_local_reads[0] = (local[0], local[1]);
        assert!(StaticFacts::from_parts(source, SyntaxLimits::default(), inverted).is_err());
    }

    #[test]
    fn test_python_comprehension_reads_restore_in_source_order() {
        let fixture_file_key_1 = rift_core::FileKey::released(
            concat!(
                module_path!(),
                "::test_python_comprehension_reads_restore_in_source_order"
            )
            .to_owned(),
            "1".to_owned(),
            "source".to_owned(),
        );

        let source = "def collect(rows):\n    return [value for value in rows if value]\n";
        let values = source
            .match_indices("value")
            .map(|(start, name)| ByteRange {
                start: u64::try_from(start).expect("start"),
                end: u64::try_from(start + name.len()).expect("end"),
            })
            .collect::<Vec<_>>();
        let captured = PythonSyntaxProvider::default()
            .analyze(
                SyntaxSource {
                    path: &rift_core::ProjectPath::new("collect.py").expect("path"),
                    text: source,
                    identity: Some(&fixture_file_key_1),
                },
                SyntaxLimits::default(),
            )
            .expect("authored Python source");
        let facts = captured.facts().static_facts().expect("captured facts");
        assert_eq!(facts.python_comprehension_reads(), [values[0], values[2]]);
        let restored = StaticFacts::from_parts(source, SyntaxLimits::default(), facts.0.clone())
            .expect("restored comprehension reads");
        assert_eq!(&restored, facts);
        let mut reversed = facts.0.clone();
        reversed.python_comprehension_reads.reverse();
        assert!(StaticFacts::from_parts(source, SyntaxLimits::default(), reversed).is_err());
    }

    #[test]
    fn test_python_local_read_restore_checks_anchor_and_order() {
        let fixture_file_key_1 = rift_core::FileKey::released(
            concat!(
                module_path!(),
                "::test_python_local_read_restore_checks_anchor_and_order"
            )
            .to_owned(),
            "1".to_owned(),
            "source".to_owned(),
        );

        let source = "def run():\n    pièce = 1\n    return pièce + pièce\n";
        let ranges = source
            .match_indices("pièce")
            .map(|(start, name)| ByteRange {
                start: u64::try_from(start).expect("start"),
                end: u64::try_from(start + name.len()).expect("end"),
            })
            .collect::<Vec<_>>();
        let [first, read, later] = ranges[..] else {
            panic!("three sites");
        };
        let restore = |rows| {
            StaticFacts::from_parts(
                source,
                SyntaxLimits::default(),
                StaticFactsParts {
                    python_local_reads: rows,
                    ..StaticFactsParts::default()
                },
            )
        };
        let pairs = vec![(read, first), (later, first)];
        let captured = PythonSyntaxProvider::default()
            .analyze(
                SyntaxSource {
                    path: &rift_core::ProjectPath::new("run.py").expect("path"),
                    text: source,
                    identity: Some(&fixture_file_key_1),
                },
                SyntaxLimits::default(),
            )
            .expect("authored Python source");
        let original = captured.facts().static_facts().expect("captured facts");
        assert_eq!(original.python_local_reads(), pairs);
        assert_eq!(
            &StaticFacts::from_parts(source, SyntaxLimits::default(), original.0.clone())
                .expect("restore exact captured facts"),
            original
        );
        let restored = restore(pairs.clone()).expect("retained local reads");
        assert_eq!(restored.python_local_reads(), pairs);
        assert!(restored.references().is_empty());
        assert!(
            restore(Vec::new())
                .expect("older facts")
                .python_local_reads()
                .is_empty()
        );
        let split = ByteRange {
            start: first.start + 3,
            end: first.end,
        };
        for rows in [
            vec![(read, later)],
            vec![(read, split)],
            vec![(read, ByteRange { start: 0, end: 3 })],
            vec![(later, first), (read, first)],
            vec![(read, first), (read, first)],
        ] {
            assert!(restore(rows).is_err());
        }
        let limits = SyntaxLimits::new(100, 1, 10).expect("limits");
        assert!(
            StaticFacts::from_parts(
                source,
                limits,
                StaticFactsParts {
                    python_local_reads: pairs,
                    ..StaticFactsParts::default()
                },
            )
            .is_err()
        );
    }
}

#[cfg(test)]
mod javascript_member_tests {
    use super::{StaticFacts, StaticFactsParts, StaticMember};
    use crate::{ByteRange, SyntaxLimits};

    #[test]
    fn test_javascript_member_restore_checks_original_spans() {
        let source = "value /* note */ . field";
        let range = ByteRange { start: 0, end: 24 };
        let receiver = ByteRange { start: 0, end: 5 };
        let member = ByteRange { start: 19, end: 24 };
        let parts = |receiver, member| StaticFactsParts {
            members: vec![StaticMember {
                range,
                receiver,
                member,
            }],
            ..StaticFactsParts::default()
        };
        let checked = StaticFacts::from_parts(
            source,
            SyntaxLimits::default(),
            parts(receiver, Some(member)),
        )
        .expect("original spans");
        assert_eq!(checked.members()[0].receiver, receiver);
        for invalid in [range, ByteRange { start: 24, end: 25 }] {
            assert!(
                StaticFacts::from_parts(
                    source,
                    SyntaxLimits::default(),
                    parts(invalid, Some(member))
                )
                .is_err()
            );
        }
        let limits = SyntaxLimits::new(100, 1, 10).expect("limits");
        let mut oversized = parts(receiver, None);
        oversized.members.push(oversized.members[0]);
        assert!(StaticFacts::from_parts(source, limits, oversized).is_err());
    }

    #[test]
    fn restored_tables_keep_only_occupied_rows() {
        let mut parts = StaticFactsParts::default();
        parts.valueless_fields.reserve(256);
        let name = ByteRange { start: 12, end: 17 };
        parts.valueless_fields.push(name);
        let restored =
            StaticFacts::from_parts("class Box { store; }", SyntaxLimits::default(), parts)
                .expect("field");
        assert_eq!(restored.valueless_fields(), &[name]);
        assert_eq!(restored.0.valueless_fields.capacity(), 1);
    }

    #[test]
    fn test_valueless_fields_read_back_after_restore() {
        let source = "class Box { store; label; }";
        let name = |text: &str| {
            let start = source.find(text).expect("field name");
            ByteRange {
                start: u64::try_from(start).expect("start"),
                end: u64::try_from(start + text.len()).expect("end"),
            }
        };
        let fields = vec![name("store"), name("label")];
        let restored = StaticFacts::from_parts(
            source,
            SyntaxLimits::default(),
            StaticFactsParts {
                valueless_fields: fields.clone(),
                ..StaticFactsParts::default()
            },
        )
        .expect("valueless fields");
        assert_eq!(restored.valueless_fields(), fields);
        assert!(restored.valueless_field(fields[1]));
    }
}

#[cfg(test)]
mod javascript_dynamic_import_tests {
    use crate::{SyntaxLimits, SyntaxSource, registry};

    /// `type` before the names of an import holds for each of them, and before one name in the
    /// braces for that one.
    #[test]
    fn an_import_that_takes_a_type_alone_is_told_by_its_local_name() {
        let source = concat!(
            "import type First from './first';\n",
            "import type * as everything from './second';\n",
            "import type { One, Two as Renamed } from './third';\n",
            "import { type Three, type Four as Other, value } from './fourth';\n",
            "import plain, { also } from './fifth';\n",
            "import * as all from './sixth';\n",
        );
        let path = rift_core::ProjectPath::new("main.ts").expect("path");
        let document = registry::provider_for_extension("ts")
            .expect("provider")
            .analyze(
                SyntaxSource {
                    path: &path,
                    text: source,
                    identity: None,
                },
                SyntaxLimits::default(),
            )
            .expect("syntax");
        let facts = document.facts().static_facts().expect("static facts");
        let names = facts.type_imports().iter().map(|range| {
            &source[usize::try_from(range.start).expect("start")
                ..usize::try_from(range.end).expect("end")]
        });
        assert_eq!(
            names.collect::<Vec<_>>(),
            ["First", "everything", "One", "Renamed", "Three", "Other"]
        );
    }

    #[test]
    fn javascript_dynamic_imports_capture_literals_across_ecmascript_grammars() {
        let fixture_file_key_1 = rift_core::FileKey::released(
            concat!(
                module_path!(),
                "::javascript_dynamic_imports_capture_literals_across_ecmascript_grammars"
            )
            .to_owned(),
            "1".to_owned(),
            "source".to_owned(),
        );

        let source = concat!(
            "import('./quoted.js'); import(\"./double.js\"); import(`./template.js`);\n",
            "function load() { return import(/* specifier */ './nested.js', {}); }\n",
            "import(name); import('./' + name); import(`./${name}.js`);\n",
            "object.import('./method.js'); require('./required.js');\n",
        );
        for extension in ["js", "jsx", "ts", "tsx"] {
            let source = if matches!(extension, "ts" | "tsx") {
                format!("{source}type Inline = import('./types.js').Value;\n")
            } else {
                source.to_owned()
            };
            let path = rift_core::ProjectPath::new(format!("main.{extension}")).expect("path");
            let document = registry::provider_for_extension(extension)
                .expect("provider")
                .analyze(
                    SyntaxSource {
                        path: &path,
                        text: &source,
                        identity: Some(&fixture_file_key_1),
                    },
                    SyntaxLimits::default(),
                )
                .expect("syntax");
            let facts = document.facts().static_facts().expect("static facts");
            let specifiers = facts
                .javascript_dynamic_imports()
                .iter()
                .map(|range| {
                    &source[usize::try_from(range.start).expect("start")
                        ..usize::try_from(range.end).expect("end")]
                })
                .collect::<Vec<_>>();
            assert_eq!(
                specifiers,
                ["./quoted.js", "./double.js", "./template.js", "./nested.js"],
                "{extension}"
            );
        }
    }
}

#[cfg(test)]
mod jsx_reference_tests {
    use super::{ByteRange, ReferenceRole, StaticFacts};
    use crate::{JavaScriptSyntaxProvider, SyntaxLimits, SyntaxProvider, SyntaxSource};

    #[test]
    fn jsx_component_names_are_read_once_and_restore_with_their_facts() {
        let source = "function Item() { return null; } const ns = { Item };\n\
            function render() { return <Item><ns.Item/><div/></Item>; }";
        let path = rift_core::ProjectPath::new("main.jsx").expect("path");
        let limits = SyntaxLimits::default();
        let captured = JavaScriptSyntaxProvider::default()
            .analyze(
                SyntaxSource {
                    path: &path,
                    text: source,
                    identity: None,
                },
                limits,
            )
            .expect("JSX source");
        let facts = captured.facts().static_facts().expect("static facts");
        let reads = |text: &str| {
            let start = source.find(&format!("<{text}")).expect("opening tag") + 1;
            let offset = |place: usize| u64::try_from(place).expect("offset");
            let target = ByteRange {
                start: offset(start),
                end: offset(start + text.len()),
            };
            let named = facts.references().iter().filter(|reference| {
                reference.role == ReferenceRole::Read && reference.target == target
            });
            named.count()
        };
        assert_eq!(["Item", "ns.Item", "div"].map(reads), [1, 1, 0]);
        let restored = StaticFacts::from_parts(source, limits, facts.0.clone())
            .expect("restored JSX references");
        assert_eq!(&restored, facts);
    }
}
