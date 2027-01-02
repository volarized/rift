//! Text vocabulary shared by Python syntax extraction and resolution.

use crate::text::sorted_text_table;

macro_rules! text_enum {
    ($(#[$meta:meta])* $name:ident, $parse:ident, $test:ident { $($variant:ident => $text:literal,)* }) => {
        $(#[$meta])*
        #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub enum $name {
            $(
                #[doc = concat!("`", $text, "`.")]
                $variant,
            )*
        }

        impl $name {
            /// The spelling used in Python source or the pinned grammar.
            pub const fn as_str(self) -> &'static str {
                match self {
                    $(Self::$variant => $text,)*
                }
            }

            /// Recognizes only spellings represented by this vocabulary.
            pub fn $parse(text: &str) -> Option<Self> {
                const TABLE: &[(&str, $name)] = &sorted_text_table([
                    $(($text, $name::$variant),)*
                ]);
                TABLE.binary_search_by_key(&text, |&(spelling, _)| spelling)
                    .ok()
                    .map(|index| TABLE[index].1)
            }

            /// Whether `text` is exactly this spelling; one string compare.
            #[inline]
            pub fn matches(self, text: &str) -> bool {
                text == self.as_str()
            }
        }

        #[cfg(test)]
        #[test]
        fn $test() {
            $(
                assert_eq!($name::$parse($name::$variant.as_str()), Some($name::$variant));
                assert!($name::$variant.matches($text));
                assert!(!$name::$variant.matches(concat!($text, "_")));
            )*
            assert_eq!($name::$parse(""), None);
            assert_eq!($name::$parse("unknown_python_text"), None);
        }
    };
}

text_enum! {
    /// Python keywords and recognized language terms.
    PythonKeyword, parse, python_keywords_round_trip {
        Star => "*",
        Divide => "/",
        Power => "**",
        MatrixMultiply => "@",
        Literal => "Literal",
        And => "and",
        Or => "or",
        IsNot => "is not",
        True => "True",
        False => "False",
        KwOnly => "kw_only",
        Init => "init",
        Append => "append",
        Clear => "clear",
        Copy => "copy",
        Count => "count",
        Index => "index",
        Pop => "pop",
        Remove => "remove",
        Reverse => "reverse",
        Sort => "sort",
        Extend => "extend",
        AddAssign => "+=",
        SelfValue => "self",
        Cls => "cls",
        Import => "import",
        From => "from",
        As => "as",
        Global => "global",
        Nonlocal => "nonlocal",
        Lambda => "lambda",
        Async => "async",
        Class => "class",
        Def => "def",
        For => "for",
        With => "with",
        Ellipsis => "...",
        BuiltinsObject => "builtins.object",
        Defaultdict => "defaultdict",
        Deque => "deque",
        Get => "get",
        Items => "items",
        Keys => "keys",
        TypesModuleType => "types.ModuleType",
        Strict => "strict",
        Values => "values",
        AbstractSet => "AbstractSet",
        TypingAny => "Any",
        Callable => "Callable",
        Collection => "Collection",
        DefaultDict => "DefaultDict",
        TypingDeque => "Deque",
        TypingDict => "Dict",
        FrozenSet => "FrozenSet",
        Generator => "Generator",
        Generic => "Generic",
        Iterable => "Iterable",
        Iterator => "Iterator",
        TypingList => "List",
        Mapping => "Mapping",
        MutableMapping => "MutableMapping",
        MutableSequence => "MutableSequence",
        MutableSet => "MutableSet",
        None => "None",
        Optional => "Optional",
        OrderedDict => "OrderedDict",
        Sequence => "Sequence",
        TypingSet => "Set",
        TypingTuple => "Tuple",
        TypingType => "Type",
        Union => "Union",
    }
}

text_enum! {
    /// Python module file suffixes: a runtime source module and its stub.
    PythonExtension, parse, python_extensions_round_trip {
        Py => ".py",
        Pyi => ".pyi",
    }
}

impl PythonExtension {
    /// The module path before the suffix `path` ends with, and that suffix.
    #[must_use]
    pub fn split(path: &str) -> Option<(&str, Self)> {
        [Self::Pyi, Self::Py]
            .into_iter()
            .find_map(|extension| Some((path.strip_suffix(extension.as_str())?, extension)))
    }

    /// Whether the module declares types alone: a stub supplies no runtime binding.
    #[must_use]
    pub const fn is_stub(self) -> bool {
        matches!(self, Self::Pyi)
    }
}

text_enum! {
    /// Python module names recognized by resolution.
    PythonModule, parse, python_modules_round_trip {
        Future => "__future__",
        Thread => "_thread",
        Abc => "abc",
        Aifc => "aifc",
        Argparse => "argparse",
        Array => "array",
        Ast => "ast",
        Asyncio => "asyncio",
        Atexit => "atexit",
        Attr => "attr",
        Attrs => "attrs",
        Audioop => "audioop",
        Base64 => "base64",
        Bdb => "bdb",
        Binascii => "binascii",
        Bisect => "bisect",
        Builtins => "builtins",
        Bz2 => "bz2",
        Calendar => "calendar",
        Cgi => "cgi",
        Cgitb => "cgitb",
        Chunk => "chunk",
        Cmath => "cmath",
        Cmd => "cmd",
        Code => "code",
        Codecs => "codecs",
        Codeop => "codeop",
        Collections => "collections",
        CollectionsAbc => "collections.abc",
        Colorsys => "colorsys",
        Compileall => "compileall",
        Concurrent => "concurrent",
        Configparser => "configparser",
        Contextlib => "contextlib",
        Contextvars => "contextvars",
        Copy => "copy",
        Copyreg => "copyreg",
        Crypt => "crypt",
        Csv => "csv",
        Ctypes => "ctypes",
        Curses => "curses",
        Dataclasses => "dataclasses",
        Datetime => "datetime",
        Dbm => "dbm",
        Decimal => "decimal",
        Difflib => "difflib",
        Dis => "dis",
        Doctest => "doctest",
        Email => "email",
        Encodings => "encodings",
        Ensurepip => "ensurepip",
        Enum => "enum",
        Errno => "errno",
        Faulthandler => "faulthandler",
        Fcntl => "fcntl",
        Filecmp => "filecmp",
        Fileinput => "fileinput",
        Fnmatch => "fnmatch",
        Fractions => "fractions",
        Ftplib => "ftplib",
        Functools => "functools",
        Gc => "gc",
        Getopt => "getopt",
        Getpass => "getpass",
        Gettext => "gettext",
        Glob => "glob",
        Graphlib => "graphlib",
        Grp => "grp",
        Gzip => "gzip",
        Hashlib => "hashlib",
        Heapq => "heapq",
        Hmac => "hmac",
        Html => "html",
        Http => "http",
        Idlelib => "idlelib",
        Imaplib => "imaplib",
        Imghdr => "imghdr",
        Importlib => "importlib",
        Inspect => "inspect",
        Io => "io",
        Ipaddress => "ipaddress",
        Itertools => "itertools",
        Json => "json",
        Keyword => "keyword",
        Linecache => "linecache",
        Locale => "locale",
        Logging => "logging",
        Lzma => "lzma",
        Mailbox => "mailbox",
        Mailcap => "mailcap",
        Marshal => "marshal",
        Math => "math",
        Mimetypes => "mimetypes",
        Mmap => "mmap",
        Modulefinder => "modulefinder",
        Msilib => "msilib",
        Msvcrt => "msvcrt",
        Multiprocessing => "multiprocessing",
        Netrc => "netrc",
        Nis => "nis",
        Nntplib => "nntplib",
        Ntpath => "ntpath",
        Numbers => "numbers",
        Opcode => "opcode",
        Operator => "operator",
        Optparse => "optparse",
        Os => "os",
        Ossaudiodev => "ossaudiodev",
        Path => "path",
        Pathlib => "pathlib",
        Pdb => "pdb",
        Pickle => "pickle",
        Pickletools => "pickletools",
        Pipes => "pipes",
        Pkgutil => "pkgutil",
        Platform => "platform",
        Plistlib => "plistlib",
        Poplib => "poplib",
        Posix => "posix",
        Posixpath => "posixpath",
        Pprint => "pprint",
        Profile => "profile",
        Pstats => "pstats",
        Pty => "pty",
        Pwd => "pwd",
        PyCompile => "py_compile",
        Pyclbr => "pyclbr",
        Pydoc => "pydoc",
        Queue => "queue",
        Quopri => "quopri",
        Random => "random",
        Re => "re",
        Readline => "readline",
        Reprlib => "reprlib",
        Resource => "resource",
        Rlcompleter => "rlcompleter",
        Runpy => "runpy",
        Sched => "sched",
        Secrets => "secrets",
        Select => "select",
        Selectors => "selectors",
        Shelve => "shelve",
        Shlex => "shlex",
        Shutil => "shutil",
        Signal => "signal",
        Site => "site",
        Smtplib => "smtplib",
        Sndhdr => "sndhdr",
        Socket => "socket",
        Socketserver => "socketserver",
        Spwd => "spwd",
        Sqlite3 => "sqlite3",
        SreCompile => "sre_compile",
        SreConstants => "sre_constants",
        SreParse => "sre_parse",
        Ssl => "ssl",
        Stat => "stat",
        Statistics => "statistics",
        String => "string",
        Stringprep => "stringprep",
        Struct => "struct",
        Subprocess => "subprocess",
        Sunau => "sunau",
        Symtable => "symtable",
        Sys => "sys",
        Sysconfig => "sysconfig",
        Syslog => "syslog",
        Tabnanny => "tabnanny",
        Tarfile => "tarfile",
        Telnetlib => "telnetlib",
        Tempfile => "tempfile",
        Termios => "termios",
        Textwrap => "textwrap",
        Threading => "threading",
        Time => "time",
        Timeit => "timeit",
        Tkinter => "tkinter",
        Token => "token",
        Tokenize => "tokenize",
        Tomllib => "tomllib",
        Trace => "trace",
        Traceback => "traceback",
        Tracemalloc => "tracemalloc",
        Tty => "tty",
        Turtle => "turtle",
        Turtledemo => "turtledemo",
        Types => "types",
        Typing => "typing",
        TypingExtensions => "typing_extensions",
        Unicodedata => "unicodedata",
        Unittest => "unittest",
        Urllib => "urllib",
        Uu => "uu",
        Uuid => "uuid",
        Venv => "venv",
        Warnings => "warnings",
        Wave => "wave",
        Weakref => "weakref",
        Webbrowser => "webbrowser",
        Winreg => "winreg",
        Winsound => "winsound",
        Wsgiref => "wsgiref",
        Xdrlib => "xdrlib",
        Xml => "xml",
        Xmlrpc => "xmlrpc",
        Zipapp => "zipapp",
        Zipfile => "zipfile",
        Zipimport => "zipimport",
        Zlib => "zlib",
        Zoneinfo => "zoneinfo",
    }
}

text_enum! {
    /// Python builtin functions and classes recognized by resolution.
    PythonBuiltin, parse, python_builtins_round_trip {
        ArithmeticError => "ArithmeticError",
        AssertionError => "AssertionError",
        AttributeError => "AttributeError",
        BaseException => "BaseException",
        BaseExceptionGroup => "BaseExceptionGroup",
        BlockingIOError => "BlockingIOError",
        BrokenPipeError => "BrokenPipeError",
        BufferError => "BufferError",
        BytesWarning => "BytesWarning",
        ChildProcessError => "ChildProcessError",
        ConnectionAbortedError => "ConnectionAbortedError",
        ConnectionError => "ConnectionError",
        ConnectionRefusedError => "ConnectionRefusedError",
        ConnectionResetError => "ConnectionResetError",
        DeprecationWarning => "DeprecationWarning",
        EOFError => "EOFError",
        EncodingWarning => "EncodingWarning",
        EnvironmentError => "EnvironmentError",
        Exception => "Exception",
        ExceptionGroup => "ExceptionGroup",
        FileExistsError => "FileExistsError",
        FileNotFoundError => "FileNotFoundError",
        FloatingPointError => "FloatingPointError",
        FutureWarning => "FutureWarning",
        GeneratorExit => "GeneratorExit",
        IOError => "IOError",
        ImportError => "ImportError",
        ImportWarning => "ImportWarning",
        IndentationError => "IndentationError",
        IndexError => "IndexError",
        InterruptedError => "InterruptedError",
        IsADirectoryError => "IsADirectoryError",
        KeyError => "KeyError",
        KeyboardInterrupt => "KeyboardInterrupt",
        LookupError => "LookupError",
        MemoryError => "MemoryError",
        ModuleNotFoundError => "ModuleNotFoundError",
        NameError => "NameError",
        NotADirectoryError => "NotADirectoryError",
        NotImplementedError => "NotImplementedError",
        OSError => "OSError",
        OverflowError => "OverflowError",
        PendingDeprecationWarning => "PendingDeprecationWarning",
        PermissionError => "PermissionError",
        ProcessLookupError => "ProcessLookupError",
        PythonFinalizationError => "PythonFinalizationError",
        RecursionError => "RecursionError",
        ReferenceError => "ReferenceError",
        ResourceWarning => "ResourceWarning",
        RuntimeError => "RuntimeError",
        RuntimeWarning => "RuntimeWarning",
        StopAsyncIteration => "StopAsyncIteration",
        StopIteration => "StopIteration",
        SyntaxError => "SyntaxError",
        SyntaxWarning => "SyntaxWarning",
        SystemError => "SystemError",
        SystemExit => "SystemExit",
        TabError => "TabError",
        TimeoutError => "TimeoutError",
        TypeError => "TypeError",
        UnboundLocalError => "UnboundLocalError",
        UnicodeDecodeError => "UnicodeDecodeError",
        UnicodeEncodeError => "UnicodeEncodeError",
        UnicodeError => "UnicodeError",
        UnicodeTranslateError => "UnicodeTranslateError",
        UnicodeWarning => "UnicodeWarning",
        UserWarning => "UserWarning",
        ValueError => "ValueError",
        Warning => "Warning",
        ZeroDivisionError => "ZeroDivisionError",
        Abs => "abs",
        Aiter => "aiter",
        BuiltinAll => "all",
        Anext => "anext",
        Any => "any",
        Ascii => "ascii",
        Bin => "bin",
        Bool => "bool",
        Breakpoint => "breakpoint",
        Bytearray => "bytearray",
        Bytes => "bytes",
        BuiltinCallable => "callable",
        Chr => "chr",
        Compile => "compile",
        Complex => "complex",
        Delattr => "delattr",
        Dict => "dict",
        Dir => "dir",
        Divmod => "divmod",
        Enumerate => "enumerate",
        Eval => "eval",
        Exec => "exec",
        Filter => "filter",
        Float => "float",
        Format => "format",
        Frozenset => "frozenset",
        Getattr => "getattr",
        Globals => "globals",
        Hasattr => "hasattr",
        Hash => "hash",
        Help => "help",
        Hex => "hex",
        Id => "id",
        Input => "input",
        Int => "int",
        Isinstance => "isinstance",
        Issubclass => "issubclass",
        Iter => "iter",
        Len => "len",
        List => "list",
        Locals => "locals",
        Map => "map",
        Max => "max",
        Memoryview => "memoryview",
        Min => "min",
        Next => "next",
        Object => "object",
        Oct => "oct",
        Open => "open",
        Ord => "ord",
        Pow => "pow",
        Print => "print",
        Range => "range",
        Repr => "repr",
        Reversed => "reversed",
        Round => "round",
        Set => "set",
        Setattr => "setattr",
        Slice => "slice",
        Sorted => "sorted",
        Str => "str",
        Sum => "sum",
        Super => "super",
        Tuple => "tuple",
        Type => "type",
        Vars => "vars",
        Zip => "zip",
    }
}

text_enum! {
    /// Well-known Python decorator and dunder names recognized by resolution.
    PythonName, parse, python_names_round_trip {
        TypeChecking => "TYPE_CHECKING",
        All => "__all__",
        AsyncEnter => "__aenter__",
        AttrsInitSubclass => "__attrs_init_subclass__",
        DunderDoc => "__doc__",
        Enter => "__enter__",
        DunderInit => "__init__",
        InitSubclass => "__init_subclass__",
        DunderNew => "__new__",
        Abstractmethod => "abstractmethod",
        Abstractproperty => "abstractproperty",
        CachedProperty => "cached_property",
        Classmethod => "classmethod",
        ContextManager => "contextmanager",
        Dataclass => "dataclass",
        Define => "define",
        Deleter => "deleter",
        Frozen => "frozen",
        Getter => "getter",
        Mutable => "mutable",
        Overload => "overload",
        Override => "override",
        Property => "property",
        Setter => "setter",
        Staticmethod => "staticmethod",
    }
}

text_enum! {
    /// Tree-sitter Python node kinds used by resolution.
    PythonNodeKind, from_kind, python_node_kinds_round_trip {
        Star => "*",
        Divide => "/",
        Power => "**",
        MatrixMultiply => "@",
        AliasedImport => "aliased_import",
        And => "and",
        ArgumentList => "argument_list",
        AsPattern => "as_pattern",
        AsPatternTarget => "as_pattern_target",
        Assignment => "assignment",
        Async => "async",
        Attribute => "attribute",
        AugmentedAssignment => "augmented_assignment",
        Await => "await",
        Block => "block",
        BooleanOperator => "boolean_operator",
        Call => "call",
        CaseClause => "case_clause",
        CasePattern => "case_pattern",
        ClassDefinition => "class_definition",
        ClassPattern => "class_pattern",
        Comma => ",",
        Comment => "comment",
        ComparisonOperator => "comparison_operator",
        ConditionalExpression => "conditional_expression",
        DecoratedDefinition => "decorated_definition",
        Decorator => "decorator",
        DefaultParameter => "default_parameter",
        DeleteStatement => "delete_statement",
        DictPattern => "dict_pattern",
        DictionaryComprehension => "dictionary_comprehension",
        DictionarySplat => "dictionary_splat",
        DictionarySplatPattern => "dictionary_splat_pattern",
        DottedName => "dotted_name",
        ElifClause => "elif_clause",
        Ellipsis => "ellipsis",
        ElseClause => "else_clause",
        ExceptClause => "except_clause",
        ExpressionList => "expression_list",
        ExpressionStatement => "expression_statement",
        False => "false",
        FinallyClause => "finally_clause",
        Float => "float",
        ForInClause => "for_in_clause",
        ForStatement => "for_statement",
        FunctionDefinition => "function_definition",
        GeneratorExpression => "generator_expression",
        GlobalStatement => "global_statement",
        Identifier => "identifier",
        IfStatement => "if_statement",
        ImportFromStatement => "import_from_statement",
        ImportStatement => "import_statement",
        Integer => "integer",
        IsNot => "is not",
        KeywordArgument => "keyword_argument",
        KeywordPattern => "keyword_pattern",
        Lambda => "lambda",
        LambdaParameters => "lambda_parameters",
        List => "list",
        ListComprehension => "list_comprehension",
        ListPattern => "list_pattern",
        ListSplat => "list_splat",
        ListSplatPattern => "list_splat_pattern",
        MemberType => "member_type",
        Module => "module",
        NamedExpression => "named_expression",
        None => "none",
        NonlocalStatement => "nonlocal_statement",
        NotOperator => "not_operator",
        Parameters => "parameters",
        ParenthesizedExpression => "parenthesized_expression",
        PassStatement => "pass_statement",
        PatternList => "pattern_list",
        RaiseStatement => "raise_statement",
        ReturnStatement => "return_statement",
        SetComprehension => "set_comprehension",
        SplatPattern => "splat_pattern",
        String => "string",
        StringContent => "string_content",
        True => "true",
        TryStatement => "try_statement",
        Tuple => "tuple",
        TuplePattern => "tuple_pattern",
        Type => "type",
        TypeAliasStatement => "type_alias_statement",
        TypeParameterDefault => "type_parameter_default",
        TypedDefaultParameter => "typed_default_parameter",
        TypedParameter => "typed_parameter",
        UnaryOperator => "unary_operator",
        UnionPattern => "union_pattern",
        WhileStatement => "while_statement",
        WildcardImport => "wildcard_import",
        WithClause => "with_clause",
        WithItem => "with_item",
        WithStatement => "with_statement",
        Yield => "yield",
        BinaryOperator => "binary_operator",
        GenericType => "generic_type",
        Slice => "slice",
        StringStart => "string_start",
        Subscript => "subscript",
        TypeParameter => "type_parameter",
        HiddenStatement => "_statement",
        AssertStatement => "assert_statement",
        BreakStatement => "break_statement",
        ContinueStatement => "continue_statement",
        ExecStatement => "exec_statement",
        FutureImportStatement => "future_import_statement",
        MatchStatement => "match_statement",
        PrintStatement => "print_statement",
    }
}

impl PythonNodeKind {
    /// Whether this node declares a module, function, or class.
    #[must_use]
    pub const fn is_definition(self) -> bool {
        matches!(
            self,
            Self::Module
                | Self::FunctionDefinition
                | Self::ClassDefinition
                | Self::DecoratedDefinition
        )
    }

    /// Whether this node represents a statement in the pinned grammar.
    #[must_use]
    pub const fn is_statement(self) -> bool {
        matches!(
            self,
            Self::HiddenStatement
                | Self::AssertStatement
                | Self::BreakStatement
                | Self::ContinueStatement
                | Self::DeleteStatement
                | Self::ExecStatement
                | Self::ExpressionStatement
                | Self::ForStatement
                | Self::FutureImportStatement
                | Self::GlobalStatement
                | Self::IfStatement
                | Self::ImportFromStatement
                | Self::ImportStatement
                | Self::MatchStatement
                | Self::NonlocalStatement
                | Self::PassStatement
                | Self::PrintStatement
                | Self::RaiseStatement
                | Self::ReturnStatement
                | Self::TryStatement
                | Self::TypeAliasStatement
                | Self::WhileStatement
                | Self::WithStatement
        )
    }
}

#[cfg(test)]
#[test]
fn python_single_variant_is_exact() {
    assert!(PythonKeyword::Star.matches("*"));
    assert!(!PythonKeyword::Star.matches("**"));
    assert!(PythonNodeKind::Identifier.matches("identifier"));
    assert!(!PythonNodeKind::Identifier.matches("Identifier"));
    assert_eq!(PythonKeyword::parse("json"), None);
    assert_eq!(PythonKeyword::parse("len"), None);
    assert_eq!(PythonKeyword::parse("property"), None);
    assert_eq!(PythonModule::parse("json"), Some(PythonModule::Json));
    assert_eq!(PythonBuiltin::parse("len"), Some(PythonBuiltin::Len));
    assert_eq!(PythonName::parse("property"), Some(PythonName::Property));
    assert_eq!(PythonModule::parse("attrs"), Some(PythonModule::Attrs));
    assert_eq!(PythonKeyword::parse("attrs"), None);
}

#[cfg(test)]
#[test]
fn python_extension_splits_the_module_path_and_marks_stubs() {
    assert_eq!(
        PythonExtension::split("pkg/mod.pyi"),
        Some(("pkg/mod", PythonExtension::Pyi))
    );
    assert_eq!(
        PythonExtension::split("pkg/mod.py"),
        Some(("pkg/mod", PythonExtension::Py))
    );
    assert_eq!(PythonExtension::split("pkg/mod.pyx"), None);
    assert!(PythonExtension::Pyi.is_stub());
    assert!(!PythonExtension::Py.is_stub());
}
