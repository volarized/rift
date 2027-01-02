mod ecmascript;
#[cfg(test)]
mod rust_root_tests;

use std::collections::BTreeSet;
use std::num::NonZeroU16;

use rift_error::{RiftError, errors};
use rift_protocol::read::Language;
use tree_sitter::{Node, Parser};

use crate::python::unread::{UnreadText, unread_text};
use crate::rust::RustGrammarSyntaxKind;
use crate::{ByteRange, ShippedLanguage, SyntaxLimits, SyntaxNames, SyntaxSource, extract};

pub(crate) fn invalid_declarations(
    language: &Language,
    source: SyntaxSource<'_>,
    limits: SyntaxLimits,
    declarations: &[ByteRange],
) -> Result<BTreeSet<ByteRange>, RiftError> {
    checked_declarations(language, source, limits, declarations, false)
}

/// Answers what [`invalid_declarations`] answers, from the tree an analysis of the whole
/// `source` under the same limits holds at `root`.
pub(crate) fn invalid_declarations_in(
    root: Node<'_>,
    language: &Language,
    source: SyntaxSource<'_>,
    limits: SyntaxLimits,
    declarations: &[ByteRange],
) -> Result<BTreeSet<ByteRange>, RiftError> {
    admit_declarations(source, limits, declarations)?;
    declarations_with_errors(root, language, source, limits, declarations, false)
}

pub(crate) fn incomplete_declarations(
    language: &Language,
    source: SyntaxSource<'_>,
    limits: SyntaxLimits,
    declarations: &[ByteRange],
) -> Result<BTreeSet<ByteRange>, RiftError> {
    checked_declarations(language, source, limits, declarations, true)
}

fn checked_declarations(
    language: &Language,
    source: SyntaxSource<'_>,
    limits: SyntaxLimits,
    declarations: &[ByteRange],
    whole_item: bool,
) -> Result<BTreeSet<ByteRange>, RiftError> {
    limits.admit_source(source)?;
    admit_declarations(source, limits, declarations)?;
    let names =
        SyntaxNames::new(language).ok_or_else(|| errors::syntax::facts_kind_invalid().error())?;
    let grammar = names.grammar();
    let mut parser = Parser::new();
    parser.set_language(grammar).map_err(|_| {
        errors::syntax::incompatible_grammar()
            .grammar_abi_version(grammar.abi_version())
            .runtime_abi_min(tree_sitter::MIN_COMPATIBLE_LANGUAGE_VERSION)
            .runtime_abi_max(tree_sitter::LANGUAGE_VERSION)
            .error()
    })?;
    // Validation reads the tree extraction read: a recovered ECMAScript document.
    let tree = if is_ecmascript(language) {
        crate::ecmascript::recovery::parse(&mut parser, source.text, limits, None).map(
            |(tree, _)| {
                if tree.root_node().has_error()
                    && crate::ecmascript::syntax_cache_path_mode(language, source.path) != 0
                {
                    crate::ecmascript::recovery::anonymous_defaults(
                        &mut parser,
                        tree.root_node(),
                        source.text,
                        limits,
                    )
                    .unwrap_or(tree)
                } else {
                    tree
                }
            },
        )
    } else if ShippedLanguage::Rust.language() == *language {
        crate::rust::parse_tree(&mut parser, source.text, limits, None)
    } else {
        crate::held_tree::parse(&mut parser, source.text, limits, None)
    }
    .ok_or_else(|| errors::syntax::parse_cancelled().path(source.path).error())?;
    declarations_with_errors(
        tree.root_node(),
        language,
        source,
        limits,
        declarations,
        whole_item,
    )
}

fn admit_declarations(
    source: SyntaxSource<'_>,
    limits: SyntaxLimits,
    declarations: &[ByteRange],
) -> Result<(), RiftError> {
    if !limits.accepts_rows(declarations.len()) {
        return errors::syntax::too_many_syntax_elements()
            .path(source.path)
            .syntax_elements_max(limits.syntax_elements_max())
            .fail();
    }
    Ok(())
}

fn is_ecmascript(language: &Language) -> bool {
    [
        ShippedLanguage::JavaScript,
        ShippedLanguage::TypeScript,
        ShippedLanguage::TypeScriptTsx,
    ]
    .iter()
    .any(|shipped| shipped.language() == *language)
}

/// The `declarations` that the errors below `root` invalidate.
fn declarations_with_errors(
    root: Node<'_>,
    language: &Language,
    source: SyntaxSource<'_>,
    limits: SyntaxLimits,
    declarations: &[ByteRange],
    whole_item: bool,
) -> Result<BTreeSet<ByteRange>, RiftError> {
    let grammar = root.language();
    let declarations = declarations.iter().copied().collect::<BTreeSet<_>>();
    let header_terminator = [ShippedLanguage::Python, ShippedLanguage::Cython]
        .iter()
        .any(|shipped| shipped.language() == *language)
        .then(|| {
            let id = grammar.id_for_node_kind(":", false);
            assert_ne!(
                id, 0,
                "shipped grammar must define header terminator: kind=:"
            );
            id
        });
    // TypeScript variance annotations (`in`, `out`) are not in the grammar. The parser
    // confines that error to the type parameter list, which names no declaration.
    let recovered_header = [ShippedLanguage::TypeScript, ShippedLanguage::TypeScriptTsx]
        .iter()
        .any(|shipped| shipped.language() == *language)
        .then(|| {
            let id = grammar.field_id_for_name("type_parameters");
            assert!(
                id.is_some(),
                "shipped grammar must define header field: field=type_parameters"
            );
            id
        })
        .flatten();
    invalid_ranges(
        root,
        source,
        limits,
        &declarations,
        HeaderRules {
            whole_item,
            language: ShippedLanguage::of(language),
            terminator: header_terminator,
            recovered: recovered_header,
            parameters: is_ecmascript(language)
                .then(|| grammar.field_id_for_name("parameters"))
                .flatten(),
            value: is_ecmascript(language)
                .then(|| grammar.field_id_for_name("value"))
                .flatten(),
            // Zero in JavaScript, which has no object type.
            members: grammar.id_for_node_kind("object_type", true),
            // A Rust declaration is named apart from the generic arguments of the types it
            // writes and from its where clause. Both kinds are zero in other grammars.
            unnamed: if *language == ShippedLanguage::Rust.language() {
                [
                    RustGrammarSyntaxKind::TypeArguments,
                    RustGrammarSyntaxKind::WhereClause,
                ]
                .map(RustGrammarSyntaxKind::id)
            } else {
                [0; 2]
            },
        },
    )
}

/// Grammar facts that decide which header errors keep a declaration's name.
#[derive(Clone, Copy)]
struct HeaderRules {
    /// Whether errors anywhere in the declaration's subtree invalidate the item.
    whole_item: bool,
    /// The grammar determines which recovered roots and headers still name an item.
    language: Option<ShippedLanguage>,
    /// Token that ends a header before an optional body.
    terminator: Option<u16>,
    /// Header field whose own errors leave the name and the other header parts intact.
    recovered: Option<NonZeroU16>,
    /// ECMAScript parameter field whose closed header can keep its declared name.
    parameters: Option<NonZeroU16>,
    /// Field holding the value a declaration is initialized with or aliases.
    value: Option<NonZeroU16>,
    /// Kind of a braced member list that can be a declaration's whole value.
    members: u16,
    /// Kinds of elements that name no part of the declaration whose header holds them.
    unnamed: [u16; 2],
}

fn invalid_ranges(
    root: Node<'_>,
    source: SyntaxSource<'_>,
    limits: SyntaxLimits,
    declarations: &BTreeSet<ByteRange>,
    rules: HeaderRules,
) -> Result<BTreeSet<ByteRange>, RiftError> {
    // Python can hold a declaration below another one than the source has it in.
    let root_items = rules.language == Some(ShippedLanguage::Python);
    let rust_root = rules.language == Some(ShippedLanguage::Rust);
    let unread = if root_items {
        unread_text(root, source.text)
    } else {
        UnreadText::default()
    };
    let mut invalid = BTreeSet::new();
    let body_field = root.language().field_id_for_name("body");
    let mut pending = vec![(root, 0_usize, false)];
    let mut visited = 0_usize;
    let mut cursor = root.walk();
    while let Some((syntax_element, depth, in_error)) = pending.pop() {
        visited += 1;
        if !limits.accepts_depth(depth) {
            return errors::syntax::too_deep()
                .path(source.path)
                .syntax_depth_max(limits.syntax_depth_max())
                .fail();
        }
        if !limits.accepts_rows(visited + pending.len() + syntax_element.named_child_count()) {
            return errors::syntax::too_many_syntax_elements()
                .path(source.path)
                .syntax_elements_max(limits.syntax_elements_max())
                .fail();
        }
        let range = extract::byte_range(syntax_element)?;
        let recovered_root = rust_root && syntax_element == root && root.is_error();
        let anonymous = rust_root
            && ((syntax_element.kind_id() == RustGrammarSyntaxKind::ModItem.id()
                && syntax_element
                    .child_by_field_name("name")
                    .is_none_or(|name| name.is_missing() || name.has_error()))
                || (syntax_element.child(0).is_some_and(|open| {
                    open.kind() == "{" || open.kind_id() == RustGrammarSyntaxKind::Block.id()
                }) && std::iter::successors(syntax_element.prev_named_sibling(), |node| {
                    node.prev_named_sibling()
                })
                .find(|node| !node.is_extra() || node.is_error())
                .is_some_and(|previous| {
                    let mut cursor = previous.walk();
                    previous.is_error()
                        && previous
                            .children(&mut cursor)
                            .filter(|child| !child.is_extra())
                            .last()
                            .is_some_and(|token| crate::RustKeyword::Mod.matches(token.kind()))
                })));
        let in_error = in_error
            || anonymous
            || (syntax_element.is_error()
                && !recovered_root
                && (syntax_element != root || !root_items))
            || syntax_element.is_missing();
        if declarations.contains(&range)
            && (in_error
                || (syntax_element != root
                    && if rules.whole_item {
                        syntax_element.has_error()
                    } else {
                        header_has_error(syntax_element, body_field, rules)
                            && !opaque_macro_body(syntax_element)
                            && !(rules.language == Some(ShippedLanguage::Cpp)
                                && crate::native::recovered_attribute(syntax_element, source.text)
                                    .is_some())
                    }))
        {
            invalid.insert(range);
        }
        if recovered_root {
            push_rust_root(&mut pending, root);
        } else {
            extract::push_named_children(&mut pending, &mut cursor, syntax_element, |child| {
                let in_error = in_error || unread.holds(child.start_byte());
                (child, depth + 1, in_error)
            });
        }
    }
    Ok(invalid)
}

/// Root recovery can leave an opening delimiter beside retained items. Such an item has
/// no known module path until that delimiter closes. Read parser tokens, never source text.
fn push_rust_root<'tree>(pending: &mut Vec<(Node<'tree>, usize, bool)>, root: Node<'tree>) {
    use RustGrammarSyntaxKind as K;
    let mut open = Vec::new();
    let mut mismatched = false;
    let mut cursor = root.walk();
    let first = pending.len();
    for child in root.children(&mut cursor) {
        let kind = K::from_id(child.kind_id());
        match kind {
            Some(K::OpenBrace) => open.push(K::CloseBrace),
            Some(K::OpenParen) => open.push(K::CloseParen),
            Some(K::OpenBracket) => open.push(K::CloseBracket),
            Some(K::CloseBrace | K::CloseParen | K::CloseBracket) => {
                mismatched |= open.pop() != kind;
            }
            _ => {}
        }
        if child.is_named() {
            let item = matches!(
                kind,
                Some(
                    K::FunctionItem
                        | K::FunctionSignatureItem
                        | K::ModItem
                        | K::StructItem
                        | K::EnumItem
                        | K::UnionItem
                        | K::TraitItem
                        | K::ImplItem
                        | K::TypeItem
                        | K::StaticItem
                        | K::ConstItem
                        | K::MacroDefinition
                        | K::ForeignModItem
                        | K::ExternCrateDeclaration
                        | K::UseDeclaration
                )
            );
            pending.push((child, 1, mismatched || !open.is_empty() || !item));
        }
    }
    pending[first..].reverse();
}

/// A declaration's body does not decide whether its header can name a symbol.
///
/// Neither does an error confined to the recovered header field: the name, the
/// heritage clause and every other header part are then outside the error.
///
/// A declaration without a body of its own can take one from its value: the member
/// list a type alias names, or the body of the function a variable or field is
/// initialized with. That function's parameters stay part of the header.
fn header_has_error(
    syntax_element: Node<'_>,
    body_field: Option<NonZeroU16>,
    rules: HeaderRules,
) -> bool {
    let own_body = body_field.and_then(|field| syntax_element.child_by_field_id(field.get()));
    let value = rules
        .value
        .filter(|_| own_body.is_none())
        .and_then(|field| syntax_element.child_by_field_id(field.get()));
    let value_body = value.and_then(|value| {
        if value.kind_id() == rules.members && rules.members != 0 {
            Some(value)
        } else {
            body_field.and_then(|field| value.child_by_field_id(field.get()))
        }
    });
    // The function between the declaration and its body, when the value is one.
    let function = value.filter(|value| value_body.is_some_and(|body| body != *value));
    let body = own_body.or(value_body);
    let recovered = rules
        .recovered
        .and_then(|field| syntax_element.child_by_field_id(field.get()));
    let named_parameters = rules
        .parameters
        .and_then(|field| syntax_element.child_by_field_id(field.get()))
        .is_some();
    if body.is_none() && recovered.is_none() && !named_parameters {
        return has_named_error(syntax_element, rules);
    }
    if let Some(function) = function
        && header_children_have_error(function, body, None, rules)
    {
        return true;
    }
    // The declaration's own header ends where its value function or its body starts.
    header_children_have_error(syntax_element, function.or(body), recovered, rules)
}

/// Whether a child before `end` holds an error, other than the `recovered` child.
fn header_children_have_error(
    syntax_element: Node<'_>,
    end: Option<Node<'_>>,
    recovered: Option<Node<'_>>,
    rules: HeaderRules,
) -> bool {
    let mut cursor = syntax_element.walk();
    syntax_element
        .children(&mut cursor)
        .take_while(|child| {
            // Python can place a body error before an empty block. A missing
            // colon still belongs to the header and must be validated.
            let header_ended = rules.terminator == Some(child.kind_id()) && !child.is_missing();
            Some(*child) != end && !header_ended
        })
        .any(|child| {
            Some(child) != recovered
                && has_named_error(child, rules)
                && !rules
                    .parameters
                    .is_some_and(|field| ecmascript::recovered(child, syntax_element, field))
        })
}

/// Whether `element` holds an error outside the elements that name no declaration.
///
/// Reads each element below `element` at most once, and only those that hold an error.
fn has_named_error(element: Node<'_>, rules: HeaderRules) -> bool {
    if !element.has_error() || rules.unnamed == [0; 2] {
        return element.has_error();
    }
    let mut pending = vec![element];
    let mut cursor = element.walk();
    while let Some(element) = pending.pop() {
        if element.is_error() || element.is_missing() {
            return true;
        }
        if !rules.unnamed.contains(&element.kind_id()) {
            pending.extend(element.children(&mut cursor).filter(Node::has_error));
        }
    }
    false
}

// The Rust grammar parses macro matchers as token trees. Their contents do not
// determine whether the macro's name and delimiters form a valid declaration.
fn opaque_macro_body(element: Node<'_>) -> bool {
    if !RustGrammarSyntaxKind::MacroDefinition.matches(element.kind()) {
        return false;
    }
    let Some(name) = element
        .child_by_field_name("name")
        .filter(|name| !name.has_error())
    else {
        return false;
    };
    let mut cursor = element.walk();
    let mut children = element
        .children(&mut cursor)
        .filter(|child| !child.is_extra());
    let Some(keyword) = children.next() else {
        return false;
    };
    if !RustGrammarSyntaxKind::MacroRules.matches(keyword.kind()) || children.next() != Some(name) {
        return false;
    }
    let Some(open) = children.next() else {
        return false;
    };
    let close = match open.kind() {
        "(" => ")",
        "[" => "]",
        "{" => "}",
        _ => return false,
    };
    children
        .filter(|child| !RustGrammarSyntaxKind::Semicolon.matches(child.kind()))
        .last()
        .is_some_and(|last| last.kind() == close && !last.is_missing())
}

/// Only complete file items before the first loose token have a known parent.
pub(crate) fn rust_prefix(root: Node<'_>) -> usize {
    use RustGrammarSyntaxKind as K;
    let mut cursor = root.walk();
    root.children(&mut cursor)
        .take_while(|child| {
            !child.has_error()
                && (child.is_extra()
                    || matches!(
                        K::from_id(child.kind_id()),
                        Some(
                            K::FunctionItem
                                | K::ModItem
                                | K::StructItem
                                | K::EnumItem
                                | K::UnionItem
                                | K::TraitItem
                                | K::ImplItem
                                | K::TypeItem
                                | K::StaticItem
                                | K::ConstItem
                                | K::MacroDefinition
                                | K::ForeignModItem
                                | K::ExternCrateDeclaration
                                | K::UseDeclaration
                                | K::AttributeItem
                                | K::InnerAttributeItem
                        )
                    ))
        })
        .last()
        .map_or(root.start_byte(), |child| child.end_byte())
}

#[cfg(test)]
mod tests {
    use rift_core::ProjectPath;
    use rift_error::errors;

    use crate::{PythonSyntaxProvider, SyntaxLimits, SyntaxProvider, SyntaxSource};

    #[test]
    fn missing_tokens_refuse_only_declarations_with_errors() {
        let fixture_file_key_1 = rift_core::FileKey::released(
            concat!(
                module_path!(),
                "::missing_tokens_refuse_only_declarations_with_errors"
            )
            .to_owned(),
            "1".to_owned(),
            "source".to_owned(),
        );

        for (extension, text, expected) in [
            (
                "py",
                "def ok():\n    pass\ndef broken(: pass\nclass Fine:\n    pass\n",
                &["broken"][..],
            ),
            (
                "py",
                "class Container:\n    def ok(self):\n        pass\n    def broken(self,: pass\n    def fine(self):\n        pass\n",
                &["broken"][..],
            ),
            (
                "py",
                "else:\n    def broken():\n        pass\n",
                &["broken"][..],
            ),
            ("py", "class Broken[???]:\n    pass\n", &["Broken"][..]),
            // Both methods and their parameters have lost their class scope.
            // The following top-level function still has its own declaration.
            (
                "py",
                "class C(\n    def run(self):\n        pass\n\n    def next(self):\n        pass\n\ndef fine():\n    pass\n",
                &["run", "self", "next", "self"][..],
            ),
            ("py", "def container():\n    return ???\n", &[][..]),
            ("py", "class Container:\n    ???\n", &[][..]),
            ("pyx", "def container():\n    return ???\n", &[][..]),
            ("pyx", "class Broken[???]:\n    pass\n", &["Broken"][..]),
            (
                "rs",
                "mod container { pub fn ok() {} pub fn broken(x: ) {} }",
                &["broken"][..],
            ),
            ("ts", "class Container { method() {}", &[][..]),
        ] {
            let path = ProjectPath::new(format!("main.{extension}")).expect("source path");
            let source = SyntaxSource {
                path: &path,
                text,
                identity: Some(&fixture_file_key_1),
            };
            let provider = crate::registry::provider_for_extension(extension).expect("provider");
            let document = provider
                .analyze(source, SyntaxLimits::DEFAULT)
                .expect("source facts");
            let ranges = document
                .symbols()
                .iter()
                .map(|symbol| symbol.item_range)
                .collect::<Vec<_>>();
            let invalid = provider
                .invalid_declarations(source, SyntaxLimits::DEFAULT, &ranges)
                .expect("declaration validation");
            let names = document
                .symbols()
                .iter()
                .filter(|symbol| invalid.contains(&symbol.item_range))
                .map(|symbol| symbol.name.as_str())
                .collect::<Vec<_>>();
            assert_eq!(names, expected, "{extension}: {text:?}");
        }
    }

    #[test]
    fn type_parameter_errors_keep_declarations_named_outside_them() {
        let fixture_file_key_1 = rift_core::FileKey::released(
            concat!(
                module_path!(),
                "::type_parameter_errors_keep_declarations_named_outside_them"
            )
            .to_owned(),
            "1".to_owned(),
            "source".to_owned(),
        );

        for (extension, text, expected) in [
            (
                "ts",
                "interface Base<T> { base: T }\ninterface Task<out T, in U = string> extends Base<T> { value: T }\n",
                &[][..],
            ),
            ("ts", "type Alias<out T> = Array<T>;\n", &[][..]),
            (
                "ts",
                "class Other<T> {}\nclass Box<in out T> extends Other<T> { item!: T }\n",
                &[][..],
            ),
            (
                "tsx",
                "interface Task<out T> { value: T }\nconst view = <div />;\n",
                &[][..],
            ),
            // An error on the heritage clause still refuses the declaration.
            (
                "ts",
                "interface Broken<out T> extends { value: T }\n",
                &["Broken"][..],
            ),
            // So does an error in a header part of a declaration without a body.
            ("ts", "type Broken<out T> = ;\n", &["Broken"][..]),
            // Other grammars keep refusing a broken type parameter list.
            ("py", "class Broken[???]:\n    pass\n", &["Broken"][..]),
        ] {
            let path = ProjectPath::new(format!("main.{extension}")).expect("source path");
            let source = SyntaxSource {
                path: &path,
                text,
                identity: Some(&fixture_file_key_1),
            };
            let provider = crate::registry::provider_for_extension(extension).expect("provider");
            let document = provider
                .analyze(source, SyntaxLimits::DEFAULT)
                .expect("source facts");
            assert!(document.has_errors(), "{extension}: {text:?}");
            let ranges = document
                .symbols()
                .iter()
                .map(|symbol| symbol.item_range)
                .collect::<Vec<_>>();
            let invalid = provider
                .invalid_declarations(source, SyntaxLimits::DEFAULT, &ranges)
                .expect("declaration validation");
            let names = document
                .symbols()
                .iter()
                .filter(|symbol| invalid.contains(&symbol.item_range))
                .map(|symbol| symbol.name.as_str())
                .collect::<Vec<_>>();
            assert_eq!(names, expected, "{extension}: {text:?}");
        }
    }

    #[test]
    fn closed_ecmascript_parameters_and_return_types_keep_the_declared_name() {
        let key = rift_core::FileKey::released(
            concat!(module_path!(), "::closed_ecmascript_parameters").to_owned(),
            "1".to_owned(),
            "source".to_owned(),
        );
        for (extension, text, has_errors) in [
            (
                "js",
                "export function broken(value: number): void {}\nexport function after() {}",
                true,
            ),
            (
                "ts",
                "export function broken(value: number |): void {}\nexport function after() {}",
                true,
            ),
            (
                "tsx",
                "export function broken(value: number): (number | ) {}\nexport function after() {}",
                true,
            ),
            // An empty object type can finish a union in a bodyless signature.
            (
                "tsx",
                "export function broken(value: number): number | {}\nexport function after() {}",
                false,
            ),
        ] {
            let path = ProjectPath::new(format!("main.{extension}")).expect("path");
            let source = SyntaxSource {
                path: &path,
                text,
                identity: Some(&key),
            };
            let provider = crate::registry::provider_for_extension(extension).expect("provider");
            let document = provider
                .analyze(source, SyntaxLimits::DEFAULT)
                .expect("syntax");
            assert_eq!(document.has_errors(), has_errors, "{extension}: {text}");
            let declarations = document
                .symbols()
                .iter()
                .map(|symbol| symbol.item_range)
                .collect::<Vec<_>>();
            let invalid = provider
                .invalid_declarations(source, SyntaxLimits::DEFAULT, &declarations)
                .expect("validation");
            for name in ["broken", "after"] {
                let symbol = document
                    .symbols()
                    .iter()
                    .find(|symbol| symbol.name == name)
                    .expect("named function");
                assert!(!invalid.contains(&symbol.item_range), "{extension}: {name}");
            }
        }
    }

    #[test]
    fn rust_generic_argument_and_where_clause_errors_keep_the_declaration() {
        let fixture_file_key_1 = rift_core::FileKey::released(
            concat!(
                module_path!(),
                "::rust_generic_argument_and_where_clause_errors_keep_the_declaration"
            )
            .to_owned(),
            "1".to_owned(),
            "source".to_owned(),
        );

        // #1099: neither part names the declaration whose header holds it.
        for (text, expected) in [
            ("pub type Hours = Ranged<-25, 25>;", &[][..]),
            ("pub struct Item { hours: Ranged<-25, 25> }", &[][..]),
            (
                "fn hours(value: Ranged<-25, 25>) -> Ranged<-1, 1> {}",
                &[][..],
            ),
            ("impl Read for Ranged<-25, 25> {}", &[][..]),
            ("fn empty() where (): Copy {}", &[][..]),
            // An error in another part of the header still refuses the declaration.
            ("fn broken(x: ) {}", &["broken"][..]),
            ("struct Broken where Item: Sized;", &["Broken"][..]),
            ("pub type Broken<-1> = Item;", &["Broken"][..]),
        ] {
            let path = ProjectPath::new("main.rs").expect("source path");
            let source = SyntaxSource {
                path: &path,
                text,
                identity: Some(&fixture_file_key_1),
            };
            let provider = crate::registry::provider_for_extension("rs").expect("provider");
            let document = provider
                .analyze(source, SyntaxLimits::DEFAULT)
                .expect("source facts");
            assert!(document.has_errors(), "{text:?}");
            let ranges = document
                .symbols()
                .iter()
                .map(|symbol| symbol.item_range)
                .collect::<Vec<_>>();
            let invalid = provider
                .invalid_declarations(source, SyntaxLimits::DEFAULT, &ranges)
                .expect("declaration validation");
            let names = document
                .symbols()
                .iter()
                .filter(|symbol| invalid.contains(&symbol.item_range))
                .map(|symbol| symbol.name.as_str())
                .collect::<Vec<_>>();
            assert_eq!(names, expected, "{text:?}");
        }
    }

    #[test]
    fn value_body_errors_keep_the_declaration_they_initialize() {
        let fixture_file_key_1 = rift_core::FileKey::released(
            concat!(
                module_path!(),
                "::value_body_errors_keep_the_declaration_they_initialize"
            )
            .to_owned(),
            "1".to_owned(),
            "source".to_owned(),
        );

        for (extension, text, expected) in [
            // The missing member of the optional chain is inside the function body.
            (
                "ts",
                "export const inspect = () => {\n  const global = globalThis as any\n  return global?.\n}\nexport function run() { return inspect() }\n",
                &[][..],
            ),
            (
                "mjs",
                "export const inspect = () => { return ) }\n",
                &[][..],
            ),
            ("ts", "class Item { run = () => { return ) } }\n", &[][..]),
            // A type alias takes its member list as its body, even if a return tuple is unclosed.
            (
                "ts",
                "type Shape = {\n  <T>(value: T): [T, Box<T>]\n  <T = undefined>(): [T | undefined, Box<T>\n}\nexport const after = 1\n",
                &[][..],
            ),
            // A closed parameter list leaves the variable name intact.
            (
                "ts",
                "export const bad = (value: ) => { return 1 }\n",
                &[][..],
            ),
            (
                "ts",
                "export const broken = { value: ) }\n",
                &["broken"][..],
            ),
            (
                "ts",
                "type Broken = { value: string } & ;\n",
                &["Broken"][..],
            ),
        ] {
            let path = ProjectPath::new(format!("main.{extension}")).expect("source path");
            let source = SyntaxSource {
                path: &path,
                text,
                identity: Some(&fixture_file_key_1),
            };
            let provider = crate::registry::provider_for_extension(extension).expect("provider");
            let document = provider
                .analyze(source, SyntaxLimits::DEFAULT)
                .expect("source facts");
            assert!(document.has_errors(), "{extension}: {text:?}");
            let ranges = document
                .symbols()
                .iter()
                .map(|symbol| symbol.item_range)
                .collect::<Vec<_>>();
            let invalid = provider
                .invalid_declarations(source, SyntaxLimits::DEFAULT, &ranges)
                .expect("declaration validation");
            let names = document
                .symbols()
                .iter()
                .filter(|symbol| invalid.contains(&symbol.item_range))
                .filter(|symbol| symbol.container.is_none())
                .map(|symbol| symbol.name.as_str())
                .collect::<Vec<_>>();
            assert_eq!(names, expected, "{extension}: {text:?}");
        }
    }

    #[test]
    fn facts_keep_the_validation_answer_and_copies_validate_again() {
        let fixture_file_key_1 = rift_core::FileKey::released(
            concat!(
                module_path!(),
                "::facts_keep_the_validation_answer_and_copies_validate_again"
            )
            .to_owned(),
            "1".to_owned(),
            "source".to_owned(),
        );
        let fixture_file_key_2 = rift_core::FileKey::released(
            concat!(
                module_path!(),
                "::facts_keep_the_validation_answer_and_copies_validate_again"
            )
            .to_owned(),
            "2".to_owned(),
            "source".to_owned(),
        );

        let path = ProjectPath::new("main.py").expect("source path");
        let text = "def ok():\n    pass\ndef broken(: pass\n";
        let source = SyntaxSource {
            path: &path,
            text,
            identity: Some(&fixture_file_key_1),
        };
        let provider = PythonSyntaxProvider::default();
        let facts = provider
            .analyze(source, SyntaxLimits::DEFAULT)
            .expect("source facts")
            .into_facts();
        let ranges = facts
            .symbols()
            .iter()
            .map(|symbol| symbol.item_range)
            .collect::<Vec<_>>();
        let expected = provider
            .invalid_declarations(source, SyntaxLimits::DEFAULT, &ranges)
            .expect("declaration validation");
        assert!(!expected.is_empty());
        assert_eq!(
            facts.invalid_declarations(source, SyntaxLimits::DEFAULT),
            Some(expected.clone())
        );
        // The kept answer serves the next call without the source it was computed from.
        let other = SyntaxSource {
            path: &path,
            text: "",
            identity: Some(&fixture_file_key_2),
        };
        assert_eq!(
            facts.invalid_declarations(other, SyntaxLimits::DEFAULT),
            Some(expected)
        );
        // Other bounds are validated again rather than answered from the kept result.
        let limits = SyntaxLimits::new(1, 100, 100).expect("positive bounds");
        assert_eq!(facts.invalid_declarations(source, limits), None);
        let copy = facts.as_ref().clone();
        assert_eq!(
            copy.invalid_declarations(other, SyntaxLimits::DEFAULT),
            Some(std::collections::BTreeSet::new())
        );
    }

    #[test]
    fn facts_keep_the_macro_invocation_ranges_of_their_source() {
        let fixture_file_key_1 = rift_core::FileKey::released(
            concat!(
                module_path!(),
                "::facts_keep_the_macro_invocation_ranges_of_their_source"
            )
            .to_owned(),
            "1".to_owned(),
            "source".to_owned(),
        );

        let path = ProjectPath::new("src/lib.rs").expect("source path");
        let text = "outer! { inner!(); }\nfn body() { let value = vec![format!(\"{}\", 1)]; }\n\
                    mod nested { item!(); }\n";
        let source = SyntaxSource {
            path: &path,
            text,
            identity: Some(&fixture_file_key_1),
        };
        let facts = crate::RustSyntaxProvider::default()
            .analyze(source, SyntaxLimits::DEFAULT)
            .expect("source facts")
            .into_facts();
        let max = SyntaxLimits::DEFAULT.syntax_elements_max();
        let expected = crate::RustQuery::new("(macro_invocation) @invocation")
            .and_then(|query| query.captures(text, max))
            .expect("query captures")
            .into_iter()
            .map(|capture| capture.range)
            .collect::<Vec<_>>();
        let texts = expected
            .iter()
            .map(|range| {
                let start = usize::try_from(range.start).expect("range start");
                let end = usize::try_from(range.end).expect("range end");
                &text[start..end]
            })
            .collect::<Vec<_>>();
        // The token tree of `outer!` is opaque, so `inner!` is no invocation of its own.
        assert_eq!(
            texts,
            [
                "outer! { inner!(); }",
                "vec![format!(\"{}\", 1)]",
                "item!()"
            ]
        );
        let kept = facts
            .rust_macro_invocation_ranges(text, max)
            .expect("invocation ranges");
        assert_eq!(kept.as_ref(), expected.as_slice());
        // The kept answer serves the next call without the source it was computed from.
        let again = facts
            .rust_macro_invocation_ranges("", max)
            .expect("kept ranges");
        assert!(std::sync::Arc::ptr_eq(&kept, &again));
        // Another bound applies to the kept answer: three invocations refuse a bound of two.
        assert_eq!(facts.rust_macro_invocation_ranges(text, 2), None);
        assert_eq!(
            facts
                .rust_macro_invocation_ranges(text, 3)
                .expect("ranges at the bound")
                .as_ref(),
            expected.as_slice()
        );
        let copy = facts.as_ref().clone();
        assert_eq!(
            copy.rust_macro_invocation_ranges("", max)
                .expect("an empty source")
                .len(),
            0
        );
    }

    #[test]
    fn declaration_validation_preserves_syntax_bounds() {
        let fixture_file_key_1 = rift_core::FileKey::released(
            concat!(
                module_path!(),
                "::declaration_validation_preserves_syntax_bounds"
            )
            .to_owned(),
            "1".to_owned(),
            "source".to_owned(),
        );

        let path = ProjectPath::new("main.py").expect("source path");
        let source = SyntaxSource {
            path: &path,
            text: "def beacon():\n    pass\n",
            identity: Some(&fixture_file_key_1),
        };
        let provider = PythonSyntaxProvider::default();
        for (limits, slug) in [
            (
                SyntaxLimits::new(1, 100, 100),
                errors::syntax::source_too_large::SLUG,
            ),
            (
                SyntaxLimits::new(100, 1, 100),
                errors::syntax::too_many_syntax_elements::SLUG,
            ),
            (
                SyntaxLimits::new(100, 100, 1),
                errors::syntax::too_deep::SLUG,
            ),
        ] {
            let error = provider
                .invalid_declarations(source, limits.expect("positive bounds"), &[])
                .expect_err("source refused");
            assert_eq!(error.slug(), slug);
        }
        assert!(
            provider
                .invalid_declarations(source, SyntaxLimits::DEFAULT, &[])
                .expect("valid source")
                .is_empty()
        );
    }

    #[test]
    fn declaration_validation_refuses_unknown_grammars_and_excess_declarations() {
        let fixture_file_key_1 = rift_core::FileKey::released(
            concat!(
                module_path!(),
                "::declaration_validation_refuses_unknown_grammars_and_excess_declarations"
            )
            .to_owned(),
            "1".to_owned(),
            "source".to_owned(),
        );

        let path = ProjectPath::new("main.py").expect("source path");
        let source = SyntaxSource {
            path: &path,
            text: "",
            identity: Some(&fixture_file_key_1),
        };
        let language =
            rift_protocol::read::Language::from_identity_segment("unknown").expect("language");
        let error = super::invalid_declarations(&language, source, SyntaxLimits::DEFAULT, &[])
            .expect_err("unknown grammar");
        assert_eq!(error.slug(), errors::syntax::facts_kind_invalid::SLUG);
        let limits = SyntaxLimits::new(1, 1, 1).expect("positive bounds");
        let declarations = [crate::ByteRange { start: 0, end: 0 }; 2];
        let error = PythonSyntaxProvider::default()
            .invalid_declarations(source, limits, &declarations)
            .expect_err("declaration bound");
        assert_eq!(error.slug(), errors::syntax::too_many_syntax_elements::SLUG);
    }

    #[test]
    fn a_root_error_keeps_declarations_outside_the_body_that_holds_it() {
        let fixture_file_key_1 = rift_core::FileKey::released(
            concat!(
                module_path!(),
                "::a_root_error_keeps_declarations_outside_the_body_that_holds_it"
            )
            .to_owned(),
            "1".to_owned(),
            "source".to_owned(),
        );

        // A generic return type missing its closing angle bracket makes the document
        // root an error. Leaving out the interface body's interior parses the rest whole.
        let signatures = "  <T extends Before, U extends number>(\n    data: T,\n    status?: U\n  ): Wrapped<T, U, 'body'\n  <T extends Before, U extends number>(\n    data: T,\n    init?: Init<U>\n  ): Wrapped<T, U, 'body'>\n  <T extends null, U extends number>(\n    data: T,\n    status?: U\n  ): Wrapped<null, U, 'body'>\n";
        let tail = "export class Item {\n  value = 1\n  read() { return this.value }\n}\nexport function later(item: Item) { return item.read() }\n";
        let recovered = format!(
            "export type Before = string\nexport interface Respond {{\n{signatures}}}\n{tail}"
        );
        // The body never closes, so no interior can be left out.
        let unclosed = format!("export interface Respond {{\n{signatures}{tail}");
        // An error outside every braced body gives recovery nothing to leave out.
        let outside = format!(") ) )\n{recovered}");
        // A second body with its own error is left out as well.
        let second = format!("{recovered}export function tail() {{ return ) ) ) }}\n");
        let all = &["Before", "Respond", "Item", "value", "read", "later"][..];
        for (extension, text, kept, refused) in [
            ("ts", recovered.as_str(), all, &[][..]),
            ("tsx", recovered.as_str(), all, &[][..]),
            (
                "ts",
                second.as_str(),
                &["Before", "Item", "later", "tail"][..],
                &[][..],
            ),
            ("ts", unclosed.as_str(), &[][..], &["Item", "later"][..]),
            (
                "ts",
                outside.as_str(),
                &[][..],
                &["Before", "Item", "later"][..],
            ),
        ] {
            let path = ProjectPath::new(format!("main.{extension}")).expect("source path");
            let source = SyntaxSource {
                path: &path,
                text,
                identity: Some(&fixture_file_key_1),
            };
            let provider = crate::registry::provider_for_extension(extension).expect("provider");
            let document = provider
                .analyze(source, SyntaxLimits::DEFAULT)
                .expect("source facts");
            assert!(document.has_errors(), "{extension}: {text:?}");
            let ranges = document
                .symbols()
                .iter()
                .map(|symbol| symbol.item_range)
                .collect::<Vec<_>>();
            let invalid = provider
                .invalid_declarations(source, SyntaxLimits::DEFAULT, &ranges)
                .expect("declaration validation");
            let valid = document
                .symbols()
                .iter()
                .filter(|symbol| !invalid.contains(&symbol.item_range))
                .map(|symbol| symbol.name.as_str())
                .collect::<Vec<_>>();
            for name in kept {
                assert!(
                    valid.contains(name),
                    "{extension}: {name} kept in {valid:?}"
                );
            }
            for name in refused {
                assert!(
                    !valid.contains(name),
                    "{extension}: {name} refused in {valid:?}"
                );
            }
            // Offsets are the source's own: every kept name is read at its written place.
            for symbol in document.symbols() {
                let range = symbol.name_range.expect("declaration name");
                let start = usize::try_from(range.start).expect("offset");
                let end = usize::try_from(range.end).expect("offset");
                assert_eq!(&text[start..end], symbol.name, "{extension}");
            }
        }
    }
}
