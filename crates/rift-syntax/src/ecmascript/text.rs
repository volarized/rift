//! Text vocabulary shared by ECMAScript (JavaScript, TypeScript, TSX) syntax
//! extraction and resolution. Each enum is the only place its spellings are
//! written.

macro_rules! text_enum {
    ($(#[$meta:meta])* $name:ident, $test:ident { $($variant:ident => $text:literal,)* }) => {
        $(#[$meta])*
        #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub enum $name {
            $(
                #[doc = concat!("`", $text, "`.")]
                $variant,
            )*
        }

        impl $name {
            /// The spelling used in ECMAScript source or the pinned grammars.
            pub const fn as_str(self) -> &'static str {
                match self {
                    $(Self::$variant => $text,)*
                }
            }

            /// Recognizes only spellings represented by this vocabulary.
            pub fn parse(text: &str) -> Option<Self> {
                match text {
                    $($text => Some(Self::$variant),)*
                    _ => None,
                }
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
                assert_eq!($name::parse($name::$variant.as_str()), Some($name::$variant));
                assert!($name::$variant.matches($text));
            )*
            assert_eq!($name::parse(""), None);
            assert_eq!($name::parse("unknown_ecmascript_text"), None);
        }
    };
}

text_enum! {
    /// ECMAScript keywords and recognized language terms, including the
    /// declaration kind words resolution reads from symbol facts.
    EcmaScriptKeyword, ecmascript_keywords_round_trip {
        This => "this",
        Super => "super",
        Static => "static",
        Async => "async",
        Module => "module",
        Exports => "exports",
        Require => "require",
        Commonjs => "commonjs",
        Default => "default",
        Constructor => "constructor",
        Get => "get",
        True => "true",
        False => "false",
        Const => "const",
        FunctionType => "Function",
        Function => "function",
        Class => "class",
        Variable => "variable",
        Method => "method",
        Interface => "interface",
        TypeAlias => "type_alias",
        Object => "object",
    }
}

text_enum! {
    /// Tree-sitter node kinds of the pinned JavaScript and TypeScript grammars
    /// that resolution compares by name.
    EcmaScriptNodeKind, ecmascript_node_kinds_round_trip {
        Arguments => "arguments",
        Array => "array",
        ArrowFunction => "arrow_function",
        AsExpression => "as_expression",
        AssignmentExpression => "assignment_expression",
        BinaryExpression => "binary_expression",
        CallExpression => "call_expression",
        ClassBody => "class_body",
        ClassStaticBlock => "class_static_block",
        Comment => "comment",
        ComputedPropertyName => "computed_property_name",
        ConditionalType => "conditional_type",
        ExportClause => "export_clause",
        ExportStatement => "export_statement",
        ExpressionStatement => "expression_statement",
        FormalParameters => "formal_parameters",
        FunctionDeclaration => "function_declaration",
        FunctionExpression => "function_expression",
        FunctionSignature => "function_signature",
        GenericType => "generic_type",
        Identifier => "identifier",
        IfStatement => "if_statement",
        ImportStatement => "import_statement",
        IndexSignature => "index_signature",
        InferType => "infer_type",
        MappedTypeClause => "mapped_type_clause",
        MemberExpression => "member_expression",
        MethodDefinition => "method_definition",
        Number => "number",
        Object => "object",
        ObjectPattern => "object_pattern",
        ObjectType => "object_type",
        Pair => "pair",
        PairPattern => "pair_pattern",
        ParenthesizedExpression => "parenthesized_expression",
        Program => "program",
        PropertyIdentifier => "property_identifier",
        PropertySignature => "property_signature",
        RequiredParameter => "required_parameter",
        RestPattern => "rest_pattern",
        ReturnStatement => "return_statement",
        ShorthandPropertyIdentifier => "shorthand_property_identifier",
        SpreadElement => "spread_element",
        StatementBlock => "statement_block",
        String => "string",
        StringFragment => "string_fragment",
        TernaryExpression => "ternary_expression",
        TypeAliasDeclaration => "type_alias_declaration",
        TypeIdentifier => "type_identifier",
        TypeParameter => "type_parameter",
        TypeParameters => "type_parameters",
        UnaryExpression => "unary_expression",
        VariableDeclarator => "variable_declarator",
    }
}

text_enum! {
    /// Language names of the ECMAScript family as syntax facts carry them.
    EcmaScriptLanguage, ecmascript_languages_round_trip {
        JavaScript => "javascript",
        TypeScript => "typescript",
        Tsx => "tsx",
    }
}
