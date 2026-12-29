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
    Rc => "Rc",
    Arc => "Arc",
    Pin => "Pin",
    Deref => "Deref",
    DerefMut => "DerefMut",
    Target => "Target",
    Clone => "clone",
    Ops => "ops",
    Std(STD) => "std",
    Core(CORE) => "core",
    Alloc(ALLOC) => "alloc",
    Vec(VEC) => "vec::Vec",
    Result => "result::Result",
    IoResult => "io::Result",
    Option => "option::Option",
    String(STRING) => "string::String",
    PathBuf(PATH_BUF) => "path::PathBuf",
    OsString(OS_STRING) => "ffi::OsString",
    CString(C_STRING) => "ffi::CString",
    StdPath => "std::path::Path",
    StdOsStr => "std::ffi::OsStr",
    StdCStr => "std::ffi::CStr",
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

#[cfg(test)]
mod tests {
    use super::{
        RustAttribute, RustKeyword, RustMacroName, RustStandardDerive, RustStdName,
        RustToolNamespace,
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
