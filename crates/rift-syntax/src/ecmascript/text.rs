//! Text vocabulary shared by ECMAScript (JavaScript, TypeScript, TSX) syntax
//! extraction and resolution. Each enum is the only place its spellings are
//! written.

use crate::text::sorted_text_table;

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
                assert_eq!($name::parse($name::$variant.as_str()), Some($name::$variant));
                assert!($name::$variant.matches($text));
            )*
            assert_eq!($name::parse(""), None);
            assert_eq!($name::parse("unknown_ecmascript_text"), None);
        }
    };
}

text_enum! {
    /// File extensions used by ECMAScript package resolution.
    EcmaScriptExtension, ecmascript_extensions_round_trip {
        Ts => ".ts",
        Tsx => ".tsx",
        Dts => ".d.ts",
        Mts => ".mts",
        Dmts => ".d.mts",
        Cts => ".cts",
        Dcts => ".d.cts",
        Js => ".js",
        Jsx => ".jsx",
        Mjs => ".mjs",
        Cjs => ".cjs",
        Json => ".json",
        Node => ".node",
        Wasm => ".wasm",
    }
}

text_enum! {
    /// Standard package export conditions used by ECMAScript resolution.
    EcmaScriptPackageCondition, ecmascript_package_conditions_round_trip {
        Types => "types",
        Default => "default",
        Node => "node",
        Import => "import",
        Require => "require",
        ModuleSync => "module-sync",
    }
}

text_enum! {
    /// TypeScript triple-slash directive names and attributes.
    EcmaScriptDirective, ecmascript_directives_round_trip {
        Reference => "reference",
        Path => "path",
        Types => "types",
    }
}

text_enum! {
    /// ECMAScript keywords and recognized language terms.
    EcmaScriptKeyword, ecmascript_keywords_round_trip {
        Delete => "delete",
        For => "for",
        Function => "function",
        Export => "export",
        Namespace => "namespace",
        Never => "never",
        In => "in",
        Of => "of",
        Out => "out",
        Extends => "extends",
        Import => "import",
        This => "this",
        Super => "super",
        Static => "static",
        Async => "async",
        Default => "default",
        Get => "get",
        Set => "set",
        True => "true",
        False => "false",
        Const => "const",
        Var => "var",
        Null => "null",
        Private => "private",
        Protected => "protected",
        As => "as",
        Catch => "catch",
        Instanceof => "instanceof",
    }
}

text_enum! {
    /// TypeScript types that stand for themselves and name no declaration.
    EcmaScriptPredefinedType, ecmascript_predefined_types_round_trip {
        Any => "any",
        Unknown => "unknown",
        Never => "never",
        Object => "object",
        String => "string",
        Number => "number",
        Bigint => "bigint",
        Boolean => "boolean",
        Symbol => "symbol",
        Void => "void",
        Undefined => "undefined",
        Null => "null",
        True => "true",
        False => "false",
    }
}

text_enum! {
    /// Values of the compiler options `module` and `moduleResolution`, in lower case.
    EcmaScriptModuleOption, ecmascript_module_options_round_trip {
        Node16 => "node16",
        Node18 => "node18",
        Node20 => "node20",
        NodeNext => "nodenext",
        Node => "node",
        Node10 => "node10",
        Classic => "classic",
        Bundler => "bundler",
        Preserve => "preserve",
        Es6 => "es6",
        Es2015 => "es2015",
        Es2020 => "es2020",
        Es2022 => "es2022",
        EsNext => "esnext",
    }
}

text_enum! {
    /// The members that every value has from `Object`.
    EcmaScriptObjectMember, ecmascript_object_members_round_trip {
        ToString => "toString",
        ToLocaleString => "toLocaleString",
        ValueOf => "valueOf",
        HasOwnProperty => "hasOwnProperty",
        IsPrototypeOf => "isPrototypeOf",
        PropertyIsEnumerable => "propertyIsEnumerable",
        Constructor => "constructor",
    }
}

text_enum! {
    /// Well-known ECMAScript names and exact standard constructs recognized by resolution.
    EcmaScriptWellKnownName, ecmascript_well_known_names_round_trip {
        Commonjs => "commonjs",
        Undefined => "undefined",
        Module => "module",
        Exports => "exports",
        Require => "require",
        Constructor => "constructor",
        FunctionType => "Function",
        ArrayType => "Array",
        Promise => "Promise",
        Then => "then",
        MapType => "Map",
        Error => "Error",
        ReadonlyArray => "ReadonlyArray",
        Partial => "Partial",
        Readonly => "Readonly",
        Required => "Required",
        ModuleExports => "module.exports",
        Object => "Object",
        Symbol => "Symbol",
        ObjectDefineProperty => "Object.defineProperty",
        ObjectAssign => "Object.assign",
        Prototype => "prototype",
        Proto => "__proto__",
        EsModule => "__esModule",
        Eval => "eval",
        Arguments => "arguments",
        ExportStar => "__exportStar",
        Export => "__export",
        Value => "value",
        Name => "name",
        Length => "length",
        Caller => "caller",
        Dirname => "__dirname",
        Filename => "__filename",
        Global => "global",
        ModuleExportsDefault => "module.exports.default",
        ExportsDefault => "exports.default",
        QuotedEsModule => "\"__esModule\"",
        SingleQuotedEsModule => "'__esModule'",
    }
}

text_enum! {
    /// Tree-sitter node kinds of the pinned JavaScript and TypeScript grammars
    /// that resolution compares by name.
    EcmaScriptNodeKind, ecmascript_node_kinds_round_trip {
        Await => "await",
        AwaitExpression => "await_expression",
        BreakStatement => "break_statement",
        CallSignature => "call_signature",
        ConstructSignature => "construct_signature",
        ConstructorType => "constructor_type",
        ExtendsClause => "extends_clause",
        ContinueStatement => "continue_statement",
        DoStatement => "do_statement",
        ForStatement => "for_statement",
        Get => "get",
        ImportAlias => "import_alias",
        ImportRequireClause => "import_require_clause",
        ImportSpecifier => "import_specifier",
        NamedImports => "named_imports",
        IndexTypeQuery => "index_type_query",
        LiteralType => "literal_type",
        LookupType => "lookup_type",
        MetaProperty => "meta_property",
        NamespaceImport => "namespace_import",
        NestedTypeIdentifier => "nested_type_identifier",
        PredefinedType => "predefined_type",
        PrivatePropertyIdentifier => "private_property_identifier",
        ReadonlyType => "readonly_type",
        SwitchBody => "switch_body",
        TypeQuery => "type_query",
        Unknown => "unknown",
        Any => "any",
        Dot => ".",
        Semicolon => ";",
        LogicalAnd => "&&",
        Error => "ERROR",
        Comma => ",",
        OpenParen => "(",
        CloseParen => ")",
        OpenBracket => "[",
        CloseBracket => "]",
        CloseAngle => ">",
        Colon => ":",
        OpenBrace => "{",
        CloseBrace => "}",
        TemplateSubstitution => "${",
        LessThan => "<",
        Typeof => "typeof",
        GlobalNamespace => "global_namespace",
        Function => "function",
        WithStatement => "with_statement",
        This => "this",
        Super => "super",
        NewExpression => "new_expression",
        InternalModule => "internal_module",
        Default => "default",
        ClassDeclaration => "class_declaration",
        Module => "module",
        PublicFieldDefinition => "public_field_definition",
        AmbientDeclaration => "ambient_declaration",
        LexicalDeclaration => "lexical_declaration",
        VariableDeclaration => "variable_declaration",
        OptionalParameter => "optional_parameter",
        ShorthandPropertyIdentifierPattern => "shorthand_property_identifier_pattern",
        SubscriptExpression => "subscript_expression",
        AugmentedAssignmentExpression => "augmented_assignment_expression",
        UpdateExpression => "update_expression",
        GeneratorFunction => "generator_function",
        GeneratorFunctionDeclaration => "generator_function_declaration",
        ImportClause => "import_clause",
        CatchClause => "catch_clause",
        ForInStatement => "for_in_statement",
        ParenthesizedType => "parenthesized_type",
        Import => "import",
        TypeAnnotation => "type_annotation",
        IntersectionType => "intersection_type",
        UnionType => "union_type",
        AbstractClassDeclaration => "abstract_class_declaration",
        InterfaceDeclaration => "interface_declaration",
        ArrayPattern => "array_pattern",
        AssignmentPattern => "assignment_pattern",
        AccessibilityModifier => "accessibility_modifier",
        OverrideModifier => "override_modifier",
        Readonly => "readonly",
        MethodSignature => "method_signature",
        AbstractMethodSignature => "abstract_method_signature",
        FieldDefinition => "field_definition",
        TypeArguments => "type_arguments",
        Type => "type",
        ExtendsTypeClause => "extends_type_clause",
        ElseClause => "else_clause",
        ArrayType => "array_type",
        ObjectAssignmentPattern => "object_assignment_pattern",
        EnumAssignment => "enum_assignment",
        EnumBody => "enum_body",
        Class => "class",
        EnumDeclaration => "enum_declaration",
        FunctionType => "function_type",
        InterfaceBody => "interface_body",
        ExportSpecifier => "export_specifier",
        NamespaceExport => "namespace_export",
        Decorator => "decorator",
        HtmlComment => "html_comment",
        JsxOpeningElement => "jsx_opening_element",
        JsxElement => "jsx_element",
        JsxSelfClosingElement => "jsx_self_closing_element",
        Arguments => "arguments",
        Array => "array",
        ArrowFunction => "arrow_function",
        AsExpression => "as_expression",
        TypeAssertion => "type_assertion",
        SatisfiesExpression => "satisfies_expression",
        NonNullExpression => "non_null_expression",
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
        TemplateString => "template_string",
        TemplateInterpolation => "template_substitution",
        TernaryExpression => "ternary_expression",
        ThrowStatement => "throw_statement",
        TypeAliasDeclaration => "type_alias_declaration",
        TypeIdentifier => "type_identifier",
        TypeParameter => "type_parameter",
        TypeParameters => "type_parameters",
        UnaryExpression => "unary_expression",
        VariableDeclarator => "variable_declarator",
        WhileStatement => "while_statement",
    }
}

text_enum! {
    /// `JSDoc` tags interpreted by static resolution.
    EcmaScriptDocTag, ecmascript_doc_tags_round_trip {
        Typedef => "typedef",
        Template => "template",
        Callback => "callback",
        Type => "type",
        Param => "param",
        Arg => "arg",
        Argument => "argument",
        Returns => "returns",
        Return => "return",
    }
}

text_enum! {
    /// Provider kinds of synthesized ECMAScript parameters.
    EcmaScriptSyntheticKind, ecmascript_synthetic_kinds_round_trip {
        Parameter => "value_parameter",
        CallbackParameter => "callback_parameter",
        TypedArgumentCallbackParameter => "typescript_argument_callback_parameter",
        CallbackPatternParameter => "javascript_callback_pattern_parameter",
        OverloadParameter => "overload_parameter",
        MethodParameter => "method_parameter",
        SignatureParameter => "typescript_signature_parameter",
        ScopedFunctionParameter => "javascript_scoped_function_parameter",
        TypeParameter => "typescript_type_parameter",
        MappedTypeParameter => "typescript_mapped_type_parameter",
        FunctionTypeParameter => "typescript_function_type_parameter",
        SignatureTypeParameter => "typescript_signature_type_parameter",
        InferenceParameter => "typescript_inference_type_parameter",
        DeclaredSignatureTypeParameter => "typescript_declared_signature_type_parameter",
        MethodTypeParameter => "typescript_method_type_parameter",
        CallableTypeParameter => "typescript_callable_type_parameter",
        CallableTypeRestParameter => "typescript_callable_type_rest_parameter",
        CallableTypePatternParameter => "typescript_callable_type_pattern_parameter",
        IndexSignatureParameter => "typescript_index_signature_parameter",
        WrappedParameter => "javascript_wrapped_parameter",
        ArrowWrappedParameter => "javascript_arrow_wrapped_parameter",
        DestructuredParameter => "javascript_destructured_parameter",
        TypedDestructuredParameter => "typescript_destructured_parameter",
        ShorthandParameter => "javascript_shorthand_parameter",
    }
}

text_enum! {
    /// Exact ECMAScript tokens and token sequences recognized in source text.
    EcmaScriptToken, ecmascript_tokens_round_trip {
        VoidZero => "void 0",
        Zero => "0",
        Star => "*",
        Dot => ".",
        Spread => "...",
        Arrow => "=>",
        ArraySuffix => "[]",
        JsDocOpen => "/**",
        BlockCommentClose => "*/",
        Equals => "=",
        QuestionMark => "?",
        Coalesce => "??",
        Or => "||",
        Not => "!",
    }
}
