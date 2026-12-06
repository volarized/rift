//! Text vocabulary shared by Python syntax extraction and resolution.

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
                match text {
                    $($text => Some(Self::$variant),)*
                    _ => None,
                }
            }
        }

        #[cfg(test)]
        #[test]
        fn $test() {
            $(assert_eq!($name::$parse($name::$variant.as_str()), Some($name::$variant));)*
            assert_eq!($name::$parse(""), None);
            assert_eq!($name::$parse("unknown_python_text"), None);
        }
    };
}

text_enum! {
    /// Python keywords and recognized language terms.
    PythonKeyword, parse, python_keywords_round_trip {
        Star => "*",
        Literal => "Literal",
        Len => "len",
        And => "and",
        Or => "or",
        IsNot => "is not",
        Isinstance => "isinstance",
        True => "True",
        False => "False",
        KwOnly => "kw_only",
        Init => "init",
        DunderInit => "__init__",
        DunderNew => "__new__",
        AttrsInitSubclass => "__attrs_init_subclass__",
        InitSubclass => "__init_subclass__",
        Append => "append",
        Clear => "clear",
        Copy => "copy",
        Count => "count",
        Index => "index",
        Pop => "pop",
        Remove => "remove",
        Reverse => "reverse",
        Sort => "sort",
        All => "__all__",
        Any => "any",
        Dict => "dict",
        Frozenset => "frozenset",
        List => "list",
        Print => "print",
        Repr => "repr",
        Set => "set",
        Sorted => "sorted",
        Tuple => "tuple",
        Extend => "extend",
        AddAssign => "+=",
        DunderDoc => "__doc__",
        CachedProperty => "cached_property",
        Abstractproperty => "abstractproperty",
        Getter => "getter",
        SelfValue => "self",
        Cls => "cls",
        Super => "super",
        Import => "import",
        From => "from",
        As => "as",
        Global => "global",
        Nonlocal => "nonlocal",
        Lambda => "lambda",
        Classmethod => "classmethod",
        Staticmethod => "staticmethod",
        Property => "property",
        Setter => "setter",
        Deleter => "deleter",
        Typing => "typing",
        TypingExtensions => "typing_extensions",
        Overload => "overload",
        TypeChecking => "TYPE_CHECKING",
    }
}

text_enum! {
    /// Tree-sitter Python node kinds used by resolution.
    PythonNodeKind, from_kind, python_node_kinds_round_trip {
        Star => "*",
        AliasedImport => "aliased_import",
        And => "and",
        ArgumentList => "argument_list",
        AsPattern => "as_pattern",
        AsPatternTarget => "as_pattern_target",
        Assignment => "assignment",
        Attribute => "attribute",
        AugmentedAssignment => "augmented_assignment",
        Block => "block",
        BooleanOperator => "boolean_operator",
        Call => "call",
        CasePattern => "case_pattern",
        ClassDefinition => "class_definition",
        ClassPattern => "class_pattern",
        Comment => "comment",
        ComparisonOperator => "comparison_operator",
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
        UnionPattern => "union_pattern",
        WhileStatement => "while_statement",
        WildcardImport => "wildcard_import",
        WithClause => "with_clause",
        WithItem => "with_item",
        WithStatement => "with_statement",
        BinaryOperator => "binary_operator",
        GenericType => "generic_type",
        StringStart => "string_start",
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
