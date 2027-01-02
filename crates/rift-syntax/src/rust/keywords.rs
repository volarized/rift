//! Keywords and terms interpreted by Rust resolution.

use crate::text::sorted_text_table;

macro_rules! terms {
    ($(#[$meta:meta])* $name:ident; $($variant:ident $(($constant:ident))? => $text:literal),+ $(,)?) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, strum::VariantArray)]
        pub enum $name {
            $(#[doc = concat!("The `", $text, "` term.")] $variant),+
        }

        impl $name {
            $($(
                /// Authored spelling for use in token slice patterns.
                pub const $constant: &'static str = Self::$variant.as_str();
            )?)+

            /// Returns the authored spelling.
            #[must_use]
            #[inline]
            pub const fn as_str(self) -> &'static str {
                match self { $(Self::$variant => $text),+ }
            }

            /// Parses a recognized keyword or term.
            #[must_use]
            pub fn parse(text: &str) -> Option<Self> {
                const TABLE: &[(&str, $name)] = &sorted_text_table([$(($text, $name::$variant),)+]);
                TABLE.binary_search_by_key(&text, |&(spelling, _)| spelling)
                    .ok().map(|index| TABLE[index].1)
            }

            /// Compares one term without classifying unrelated text.
            #[must_use]
            #[inline]
            pub fn matches(self, text: &str) -> bool {
                self.as_str() == text
            }
        }
    };
}

terms! {
    /// Rust keywords and language terms interpreted during resolution.
    RustKeyword;
    Crate(CRATE) => "crate",
    SelfValue(SELF_VALUE) => "self",
    Super(SUPER) => "super",
    SelfType(SELF_TYPE) => "Self",
    Pub(PUB) => "pub",
    Placeholder(PLACEHOLDER) => "_",
    Ident(IDENT) => "ident",
    Const(CONST) => "const",
    Impl(IMPL) => "impl",
    Trait(TRAIT) => "trait",
    Move => "move",
    Unsafe(UNSAFE) => "unsafe",
    Safe(SAFE) => "safe",
    Where(WHERE) => "where",
    Type(TYPE) => "type",
    PubCrate => "pub(crate)",
    PubSuper => "pub(super)",
    PubSelf => "pub(self)",
    Private(PRIVATE) => "private",
    Dyn => "dyn",
    Mut(MUT) => "mut",
    As(AS) => "as",
    PubIn => "pub(in ",
    Let(LET) => "let",
    Str => "str",
    Use(USE) => "use",
    Extern(EXTERN) => "extern",
    Mod(MOD) => "mod",
    Fn(FN) => "fn",
    PubFn => "pub fn",
    Await(AWAIT) => "await",
    Break(BREAK) => "break",
    Continue(CONTINUE) => "continue",
    Default(DEFAULT) => "default",
    For(FOR) => "for",
    Gen(GEN) => "gen",
    Loop(LOOP) => "loop",
    Match(MATCH) => "match",
    Return(RETURN) => "return",
    While(WHILE) => "while",
    Struct(STRUCT) => "struct",
    Enum(ENUM) => "enum",
    Union(UNION) => "union",
    Static(STATIC) => "static",
    Async(ASYNC) => "async",
    MacroRules(MACRO_RULES) => "macro_rules",
    If(IF) => "if",
    Else(ELSE) => "else",
    In(IN) => "in",
    True(TRUE) => "true",
    False(FALSE) => "false",
    Meta(META) => "meta",
    Item(ITEM) => "item",
    Literal(LITERAL) => "literal",
    Ty(TY) => "ty",
}

terms! {
    /// Standard library names interpreted during resolution.
    RustStdName;
    Main => "main",
    Box => "Box",
    BoxPath => "boxed::Box",
    RcPath => "rc::Rc",
    ArcPath => "sync::Arc",
    Rc => "Rc",
    Arc => "Arc",
    Pin => "Pin",
    Deref => "Deref",
    DerefMut => "DerefMut",
    Target => "Target",
    Output => "Output",
    Unwrap => "unwrap",
    Clone => "clone",
    Ops => "ops",
    Std(STD) => "std",
    Core(CORE) => "core",
    Alloc(ALLOC) => "alloc",
    Vec(VEC) => "vec::Vec",
    Result => "result::Result",
    IoResult => "io::Result",
    Option => "option::Option",
    Send => "marker::Send",
    Sync => "marker::Sync",
    Unpin => "marker::Unpin",
    Some => "option::Option::Some",
    Ok => "result::Result::Ok",
    Err => "result::Result::Err",
    HashSet => "collections::HashSet",
    BTreeSet => "collections::BTreeSet",
    String(STRING) => "string::String",
    PathBuf(PATH_BUF) => "path::PathBuf",
    OsString(OS_STRING) => "ffi::OsString",
    CString(C_STRING) => "ffi::CString",
    StdPath => "std::path::Path",
    StdOsStr => "std::ffi::OsStr",
    StdCStr => "std::ffi::CStr",
}

terms! {
    /// Methods whose standard pointer implementation precedes a dereferenced target.
    RustPointerMethod;
    AsRef => "as_ref",
    AsMut => "as_mut",
    Into => "into",
    TryInto => "try_into",
    Clone => "clone",
    CloneFrom => "clone_from",
    CloneInto => "clone_into",
    Len => "len",
    IntoIter => "into_iter",
    ToOwned => "to_owned",
    Eq => "eq",
    Ne => "ne",
    Cmp => "cmp",
    PartialCmp => "partial_cmp",
    Lt => "lt",
    Le => "le",
    Gt => "gt",
    Ge => "ge",
    ToString => "to_string",
    Borrow => "borrow",
    BorrowMut => "borrow_mut",
    Deref => "deref",
    Hash => "hash",
    Fmt => "fmt",
    TypeId => "type_id",
    Next => "next",
    NextBack => "next_back",
    NthBack => "nth_back",
    Rfold => "rfold",
    TryRfold => "try_rfold",
    AdvanceBackBy => "advance_back_by",
    Nth => "nth",
    Last => "last",
    Count => "count",
    SizeHint => "size_hint",
    AdvanceBy => "advance_by",
    NextChunk => "next_chunk",
    Collect => "collect",
    Fold => "fold",
    Reduce => "reduce",
    Sum => "sum",
    Product => "product",
    Enumerate => "enumerate",
    Peekable => "peekable",
    Fuse => "fuse",
    Chain => "chain",
    Zip => "zip",
    Filter => "filter",
    FilterMap => "filter_map",
    Map => "map",
    MapWhile => "map_while",
    FlatMap => "flat_map",
    Flatten => "flatten",
    Take => "take",
    Skip => "skip",
    TakeWhile => "take_while",
    SkipWhile => "skip_while",
    Scan => "scan",
    Cycle => "cycle",
    ByRef => "by_ref",
    ForEach => "for_each",
    TryForEach => "try_for_each",
    Find => "find",
    FindMap => "find_map",
    Position => "position",
    Rposition => "rposition",
    All => "all",
    Any => "any",
    Max => "max",
    Min => "min",
    MaxBy => "max_by",
    MinBy => "min_by",
    MaxByKey => "max_by_key",
    MinByKey => "min_by_key",
    Partition => "partition",
    Unzip => "unzip",
    Cloned => "cloned",
    Copied => "copied",
    Inspect => "inspect",
    StepBy => "step_by",
    Rev => "rev",
    CmpBy => "cmp_by",
    EqBy => "eq_by",
    IsSorted => "is_sorted",
    IsSortedBy => "is_sorted_by",
    IsSortedByKey => "is_sorted_by_key",
    TryFold => "try_fold",
}

terms! {
    /// Built-in and standard macro names interpreted during resolution.
    RustMacroName;
    Cfg(CFG) => "cfg",
    CfgIf(CFG_IF) => "cfg_if",
    IncludeStr(INCLUDE_STR) => "include_str",
    ThreadLocal(THREAD_LOCAL) => "thread_local",
    CompileError(COMPILE_ERROR) => "compile_error",
    Panic(PANIC) => "panic",
}

terms! {
    /// Macros of the standard library that write no item.
    RustStandardMacro;
    Assert => "assert",
    AssertEq => "assert_eq",
    AssertNe => "assert_ne",
    Cfg => "cfg",
    Column => "column",
    CompileError => "compile_error",
    Concat => "concat",
    Dbg => "dbg",
    DebugAssert => "debug_assert",
    DebugAssertEq => "debug_assert_eq",
    DebugAssertNe => "debug_assert_ne",
    Env => "env",
    Eprint => "eprint",
    Eprintln => "eprintln",
    File => "file",
    Format => "format",
    FormatArgs => "format_args",
    IncludeBytes => "include_bytes",
    IncludeStr => "include_str",
    Line => "line",
    Matches => "matches",
    ModulePath => "module_path",
    OptionEnv => "option_env",
    Panic => "panic",
    Print => "print",
    Println => "println",
    Stringify => "stringify",
    ThreadLocal => "thread_local",
    Todo => "todo",
    Unimplemented => "unimplemented",
    Unreachable => "unreachable",
    Vec => "vec",
    Write => "write",
    Writeln => "writeln",
}

terms! {
    /// Attribute names and attribute arguments interpreted during resolution.
    RustAttribute;
    LocalInnerMacros(LOCAL_INNER_MACROS) => "local_inner_macros",
    RawLocalInnerMacros => "r#local_inner_macros",
    Not(NOT) => "not",
    Docsrs(DOCSRS) => "docsrs",
    All(ALL) => "all",
    Any(ANY) => "any",
    Cfg(CFG) => "cfg",
    CfgAttr(CFG_ATTR) => "cfg_attr",
    Allow(ALLOW) => "allow",
    Deny(DENY) => "deny",
    Doc(DOC) => "doc",
    Forbid(FORBID) => "forbid",
    MacroExport(MACRO_EXPORT) => "macro_export",
    Warn(WARN) => "warn",
    RawMacroExport(RAW_MACRO_EXPORT) => "r#macro_export",
    Expect(EXPECT) => "expect",
    Deprecated(DEPRECATED) => "deprecated",
    Note => "note",
    NoImplicitPrelude(NO_IMPLICIT_PRELUDE) => "no_implicit_prelude",
    Path(PATH) => "path",
    MacroUse(MACRO_USE) => "macro_use",
    Skip(SKIP) => "skip",
    LinkName(LINK_NAME) => "link_name",
    Derive(DERIVE) => "derive",
    Inline(INLINE) => "inline",
    MustUse(MUST_USE) => "must_use",
    Repr(REPR) => "repr",
    Cold(COLD) => "cold",
    TrackCaller(TRACK_CALLER) => "track_caller",
    NonExhaustive(NON_EXHAUSTIVE) => "non_exhaustive",
    NoStd(NO_STD) => "no_std",
    ProcMacro(PROC_MACRO) => "proc_macro",
    ProcMacroDerive(PROC_MACRO_DERIVE) => "proc_macro_derive",
    ProcMacroAttribute(PROC_MACRO_ATTRIBUTE) => "proc_macro_attribute",
    Test(TEST) => "test",
    Feature(FEATURE) => "feature",
    NoMangle => "no_mangle",
    ExportName => "export_name",
    LinkSection => "link_section",
    Used => "used",
    Ignore => "ignore",
    ShouldPanic => "should_panic",
    AutomaticallyDerived => "automatically_derived",
    Unsafe => "unsafe",
    Link => "link",
    LinkOrdinal => "link_ordinal",
    NoLink => "no_link",
    NoMain => "no_main",
    CrateName => "crate_name",
    CrateType => "crate_type",
    RecursionLimit => "recursion_limit",
    TypeLengthLimit => "type_length_limit",
    InstructionSet => "instruction_set",
    TargetFeature => "target_feature",
    GlobalAllocator => "global_allocator",
    PanicHandler => "panic_handler",
    WindowsSubsystem => "windows_subsystem",
    RegisterTool => "register_tool",
    CollapseDebuginfo => "collapse_debuginfo",
    DebuggerVisualizer => "debugger_visualizer",
    Naked => "naked",
    NoBuiltins => "no_builtins",
    Bench => "bench",
}

terms! {
    /// Registered tool namespaces whose attributes cannot expand authored items.
    RustToolNamespace;
    Rustfmt => "rustfmt",
    Clippy => "clippy",
    Rustdoc => "rustdoc",
    Diagnostic => "diagnostic",
    Miri => "miri",
    RustAnalyzer => "rust_analyzer",
}

terms! {
    /// Compiler-provided derives that cannot introduce local-binding hazards.
    RustStandardDerive;
    Debug => "Debug",
    Clone => "Clone",
    Copy => "Copy",
    PartialEq => "PartialEq",
    Eq => "Eq",
    PartialOrd => "PartialOrd",
    Ord => "Ord",
    Hash => "Hash",
    Default => "Default",
}

terms! {
    /// Methods of the standard library that lead from a container to the closures its items
    /// are passed to.
    RustIteratorMethod;
    Iter => "iter",
    IterMut => "iter_mut",
    IntoIter => "into_iter",
    Filter => "filter",
    Rev => "rev",
    Take => "take",
    Skip => "skip",
    ForEach => "for_each",
    Any => "any",
    All => "all",
    Find => "find",
    Map => "map",
}

impl RustIteratorMethod {
    /// Whether the method makes an iterator over the items of a container.
    #[must_use]
    pub const fn iterates(self) -> bool {
        matches!(self, Self::Iter | Self::IterMut | Self::IntoIter)
    }

    /// Whether what the method returns has the items it was called on.
    #[must_use]
    pub const fn keeps_items(self) -> bool {
        matches!(self, Self::Filter | Self::Rev | Self::Take | Self::Skip)
    }

    /// Whether the method passes each item, or a reference to it, to a closure.
    #[must_use]
    pub const fn gives_items(self) -> bool {
        matches!(
            self,
            Self::Filter | Self::ForEach | Self::Any | Self::All | Self::Find | Self::Map
        )
    }
}

terms! {
    /// The operators a type can implement, by the method each one calls.
    RustOperator;
    Add => "add",
    Sub => "sub",
    Mul => "mul",
    Div => "div",
    Rem => "rem",
    BitAnd => "bitand",
    BitOr => "bitor",
    BitXor => "bitxor",
    Shl => "shl",
    Shr => "shr",
    AddAssign => "add_assign",
    SubAssign => "sub_assign",
    MulAssign => "mul_assign",
    DivAssign => "div_assign",
    RemAssign => "rem_assign",
    BitAndAssign => "bitand_assign",
    BitOrAssign => "bitor_assign",
    BitXorAssign => "bitxor_assign",
    ShlAssign => "shl_assign",
    ShrAssign => "shr_assign",
    Eq => "eq",
    Ne => "ne",
    Lt => "lt",
    Le => "le",
    Gt => "gt",
    Ge => "ge",
    Neg => "neg",
    Not => "not",
    Deref => "deref",
    DerefMut => "deref_mut",
    Index => "index",
    IndexMut => "index_mut",
}

impl RustOperator {
    /// The operator written as `token` between two operands. `&&`, `||` and `=` call no
    /// method.
    #[must_use]
    pub fn between(token: &str) -> Option<Self> {
        Some(match token {
            "[" => Self::Index,
            "+" => Self::Add,
            "-" => Self::Sub,
            "*" => Self::Mul,
            "/" => Self::Div,
            "%" => Self::Rem,
            "&" => Self::BitAnd,
            "|" => Self::BitOr,
            "^" => Self::BitXor,
            "<<" => Self::Shl,
            ">>" => Self::Shr,
            "+=" => Self::AddAssign,
            "-=" => Self::SubAssign,
            "*=" => Self::MulAssign,
            "/=" => Self::DivAssign,
            "%=" => Self::RemAssign,
            "&=" => Self::BitAndAssign,
            "|=" => Self::BitOrAssign,
            "^=" => Self::BitXorAssign,
            "<<=" => Self::ShlAssign,
            ">>=" => Self::ShrAssign,
            "==" => Self::Eq,
            "!=" => Self::Ne,
            "<" => Self::Lt,
            "<=" => Self::Le,
            ">" => Self::Gt,
            ">=" => Self::Ge,
            _ => return None,
        })
    }

    /// The operator written as `token` in front of its one operand.
    #[must_use]
    pub fn in_front(token: &str) -> Option<Self> {
        Some(match token {
            "-" => Self::Neg,
            "!" => Self::Not,
            "*" => Self::Deref,
            _ => return None,
        })
    }

    /// The trait of the standard library that declares the method, below `std`.
    #[must_use]
    pub const fn trait_path(self) -> &'static str {
        match self {
            Self::Add => "ops::Add",
            Self::Sub => "ops::Sub",
            Self::Mul => "ops::Mul",
            Self::Div => "ops::Div",
            Self::Rem => "ops::Rem",
            Self::BitAnd => "ops::BitAnd",
            Self::BitOr => "ops::BitOr",
            Self::BitXor => "ops::BitXor",
            Self::Shl => "ops::Shl",
            Self::Shr => "ops::Shr",
            Self::AddAssign => "ops::AddAssign",
            Self::SubAssign => "ops::SubAssign",
            Self::MulAssign => "ops::MulAssign",
            Self::DivAssign => "ops::DivAssign",
            Self::RemAssign => "ops::RemAssign",
            Self::BitAndAssign => "ops::BitAndAssign",
            Self::BitOrAssign => "ops::BitOrAssign",
            Self::BitXorAssign => "ops::BitXorAssign",
            Self::ShlAssign => "ops::ShlAssign",
            Self::ShrAssign => "ops::ShrAssign",
            Self::Eq | Self::Ne => "cmp::PartialEq",
            Self::Lt | Self::Le | Self::Gt | Self::Ge => "cmp::PartialOrd",
            Self::Neg => "ops::Neg",
            Self::Not => "ops::Not",
            Self::Deref => "ops::Deref",
            Self::DerefMut => "ops::DerefMut",
            Self::Index => "ops::Index",
            Self::IndexMut => "ops::IndexMut",
        }
    }

    /// The method that every implementation of the trait writes.
    #[must_use]
    pub const fn required_method(self) -> &'static str {
        match self {
            Self::Ne => Self::Eq.as_str(),
            Self::Lt | Self::Le | Self::Gt | Self::Ge => "partial_cmp",
            _ => self.as_str(),
        }
    }
}

terms! {
    /// Built-in types used by literal operands and integer indexing.
    RustPrimitive;
    U8 => "u8",
    U16 => "u16",
    U32 => "u32",
    U64 => "u64",
    U128 => "u128",
    Usize => "usize",
    I8 => "i8",
    I16 => "i16",
    I32 => "i32",
    I64 => "i64",
    I128 => "i128",
    Isize => "isize",
    F32 => "f32",
    F64 => "f64",
    Bool => "bool",
    Char => "char",
    Str => "str",
}

impl RustPrimitive {
    /// The possible types of a numeric literal without a suffix.
    #[must_use]
    pub fn unsuffixed(text: &str) -> Option<&'static [Self]> {
        if !text.as_bytes().first()?.is_ascii_digit() || Self::literal(text).is_some() {
            return None;
        }
        let digits = |part: &str, radix| {
            part.bytes().any(|byte| byte != b'_')
                && part.chars().all(|c| c == '_' || c.is_digit(radix))
        };
        if let Some(hex) = text.strip_prefix("0x") {
            digits(hex, 16).then_some(())?;
        } else if let Some(binary) = text.strip_prefix("0b") {
            digits(binary, 2).then_some(())?;
        } else if let Some(octal) = text.strip_prefix("0o") {
            digits(octal, 8).then_some(())?;
        } else if text.contains(['.', 'e', 'E']) {
            // A cast or a method call can also start with a digit.
            text.replace('_', "").parse::<f64>().ok()?;
            return Some(&[Self::F32, Self::F64]);
        } else {
            digits(text, 10).then_some(())?;
        }
        Some(&[
            Self::U8,
            Self::U16,
            Self::U32,
            Self::U64,
            Self::U128,
            Self::Usize,
            Self::I8,
            Self::I16,
            Self::I32,
            Self::I64,
            Self::I128,
            Self::Isize,
        ])
    }

    /// An explicitly typed literal. Unsuffixed numbers still need type inference.
    #[must_use]
    pub fn literal(text: &str) -> Option<Self> {
        if matches!(
            RustKeyword::parse(text),
            Some(RustKeyword::True | RustKeyword::False)
        ) {
            return Some(Self::Bool);
        }
        if text.starts_with('\'') {
            return Some(Self::Char);
        }
        if text.starts_with('"') {
            return Some(Self::Str);
        }
        text.as_bytes().first()?.is_ascii_digit().then_some(())?;
        let start = text.rfind(['u', 'i', 'f'])?;
        let primitive = Self::parse(text.get(start..)?)?;
        let digits = text.get(..start)?;
        if matches!(primitive, Self::F32 | Self::F64) {
            // A sign can occur inside the exponent. Hex digits such as 0xff32
            // belong to an integer, even when they end in a float suffix.
            digits.replace('_', "").parse::<f64>().ok()?;
        } else if !digits
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_')
        {
            return None;
        }
        Some(primitive)
    }
}

#[cfg(test)]
mod tests {
    use super::{
        RustAttribute, RustIteratorMethod, RustKeyword, RustMacroName, RustOperator,
        RustStandardDerive, RustStdName, RustToolNamespace,
    };
    use strum::VariantArray;

    #[test]
    fn rust_standard_names_round_trip_and_reject_unknown() {
        for name in RustStdName::VARIANTS {
            assert_eq!(RustStdName::parse(name.as_str()), Some(*name));
            assert!(name.matches(name.as_str()));
            assert_eq!(RustKeyword::parse(name.as_str()), None);
        }
        assert_eq!(RustStdName::parse("unknown Rust standard name"), None);
    }

    #[test]
    fn rust_iterator_methods_have_one_use_beside_their_closure() {
        for method in RustIteratorMethod::VARIANTS {
            assert_eq!(RustIteratorMethod::parse(method.as_str()), Some(*method));
            assert!(method.matches(method.as_str()));
            assert!(!(method.iterates() && (method.keeps_items() || method.gives_items())));
        }
        assert_eq!(RustIteratorMethod::parse("collect"), None);
        assert!(RustIteratorMethod::Filter.keeps_items());
        assert!(!RustIteratorMethod::Map.keeps_items());
    }

    #[test]
    fn rust_operators_name_the_methods_of_their_traits() {
        for operator in RustOperator::VARIANTS {
            assert_eq!(RustOperator::parse(operator.as_str()), Some(*operator));
            assert!(operator.matches(operator.as_str()));
        }
        assert_eq!(RustOperator::between("-"), Some(RustOperator::Sub));
        assert_eq!(RustOperator::in_front("-"), Some(RustOperator::Neg));
        assert_eq!(RustOperator::between(">>="), Some(RustOperator::ShrAssign));
        assert_eq!(RustOperator::between("&&"), None);
        assert_eq!(RustOperator::in_front("&"), None);
        assert_eq!(RustOperator::Ne.required_method(), "eq");
        assert_eq!(RustOperator::Ge.required_method(), "partial_cmp");
        assert_eq!(RustOperator::Ge.trait_path(), "cmp::PartialOrd");
        assert_eq!(RustOperator::Neg.required_method(), "neg");
    }

    #[test]
    fn rust_macro_names_round_trip_and_reject_unknown() {
        for name in RustMacroName::VARIANTS {
            assert_eq!(RustMacroName::parse(name.as_str()), Some(*name));
            assert!(name.matches(name.as_str()));
        }
        assert_eq!(RustMacroName::parse("unknown Rust macro"), None);
    }

    #[test]
    fn rust_attributes_round_trip_and_reject_unknown() {
        for attribute in RustAttribute::VARIANTS {
            assert_eq!(RustAttribute::parse(attribute.as_str()), Some(*attribute));
            assert!(attribute.matches(attribute.as_str()));
            assert!(!attribute.matches("unknown Rust attribute"));
        }
        assert_eq!(RustAttribute::parse("unknown Rust attribute"), None);
    }

    #[test]
    fn rust_tool_namespaces_round_trip_and_reject_unknown() {
        for namespace in RustToolNamespace::VARIANTS {
            assert_eq!(
                RustToolNamespace::parse(namespace.as_str()),
                Some(*namespace)
            );
            assert!(namespace.matches(namespace.as_str()));
        }
        assert_eq!(RustToolNamespace::parse("tokio"), None);
        assert_eq!(RustToolNamespace::parse("serde"), None);
    }

    #[test]
    fn rust_standard_derives_round_trip_and_reject_unknown() {
        for derive in RustStandardDerive::VARIANTS {
            assert_eq!(RustStandardDerive::parse(derive.as_str()), Some(*derive));
            assert!(derive.matches(derive.as_str()));
        }
        assert_eq!(RustStandardDerive::parse("Serialize"), None);
        assert_eq!(RustStandardDerive::parse("custom::Debug"), None);
    }

    #[test]
    fn rust_keywords_round_trip_and_reject_unknown() {
        for keyword in RustKeyword::VARIANTS {
            assert_eq!(RustKeyword::parse(keyword.as_str()), Some(*keyword));
            assert!(keyword.matches(keyword.as_str()));
            assert!(!keyword.matches("unknown Rust term"));
        }
        assert_eq!(RustKeyword::parse("unknown Rust term"), None);
    }
}
