//! JSON syntax facts from the pinned tree-sitter-json grammar.
//!
//! Each object member - the grammar's `pair` syntax element - declares one `member`
//! symbol. Values declare nothing on their own: a document holding a bare
//! scalar or array emits no symbols, and its syntax elements still serve.
//!
//! Decisions this module fixes:
//! - A symbol's `name` is the key's bytes between its quotes, escapes kept
//!   as authored (`a\"b` stays `a\"b`). An empty key keeps its two quotes.
//!   A key missing a quote emits no symbol.
//! - Qualified names join nested member keys with ` > ` (`server > port`),
//!   as in Markdown. When the separator occurs in a key, the key keeps
//!   its surrounding quotes in the qualified name. Dots and slashes stay
//!   inside the key.
//! - Array elements have no keys and mint no symbols - no index is
//!   invented as a name. Pairs inside an object element still emit,
//!   qualified through the holding member's key path: both `host` members
//!   of `{"servers": [{"host": "a"}, {"host": "b"}]}` file as
//!   `servers > host`, sharing one qualified name with distinct spans, the
//!   same policy duplicate keys get.
//! - Nothing attaches in front of a pair, so `range` equals `item_range`.
//!   `body_range` is the value syntax element's span, absent when the tree is
//!   missing the value.
//! - Members carry no visibility and no portable symbol kind:
//!   `visibility` stays `None` and `kinds` stays empty.
//! - `signatures` and `documentation` stay empty for every member: JSON has
//!   no callable form and, with nothing attached in front of a pair, no
//!   comment for a member to carry either.

use std::num::NonZeroU16;
use std::sync::OnceLock;

use rift_error::errors;
use rift_protocol::read::{Language, SyntaxKind};
use tree_sitter::{Node, Parser};

use crate::document::SyntaxDocument;
use crate::extract::{self, Declaration, GrammarRules, Visited};
use crate::failure::RiftError;
use crate::provider::{SyntaxLimits, SyntaxProvider, SyntaxSource};

/// Grammar spelling of a `pair`, one object member.
const PAIR_KIND: &str = "pair";
/// Grammar spelling of a `string`, the only key shape the grammar accepts.
const STRING_KIND: &str = "string";
/// The quote delimiting a key string; the name is the bytes between one
/// pair of them.
const KEY_QUOTE: char = '"';
/// Grammar field holding a pair's key.
const KEY_FIELD: &str = "key";
/// Grammar field holding a pair's value.
const VALUE_FIELD: &str = "value";

/// The kind word a JSON member carries on the wire.
const MEMBER_KIND_WORD: &str = "member";

/// The separator JSON qualified names join nested member keys with.
const MEMBER_QUALIFICATION_SEPARATOR: &str = " > ";

/// Numeric grammar ids for every kind and field this module reads, resolved
/// once so each walk decision compares integers.
#[derive(Debug)]
struct JsonKinds {
    pair: u16,
    string: u16,
    key: NonZeroU16,
    value: NonZeroU16,
}

impl JsonKinds {
    /// Resolves the pinned grammar's member vocabulary.
    ///
    /// # Panics
    ///
    /// Panics when the pinned grammar no longer defines a kind or field this
    /// module depends on - a grammar-version error, not a reachable
    /// operating state.
    fn resolve(language: &tree_sitter::Language) -> Self {
        Self {
            pair: kind_id(language, PAIR_KIND),
            string: kind_id(language, STRING_KIND),
            key: field_id(language, KEY_FIELD),
            value: field_id(language, VALUE_FIELD),
        }
    }
}

/// Resolves one syntax element kind id, proving the pinned grammar defines it.
fn kind_id(language: &tree_sitter::Language, kind: &str) -> u16 {
    let id = language.id_for_node_kind(kind, true);
    assert!(
        id != 0,
        "pinned JSON grammar must define syntax_element kind used by symbol \
         extraction: kind={kind}"
    );
    id
}

/// Resolves one grammar field id, proving the pinned grammar defines it.
fn field_id(language: &tree_sitter::Language, field: &str) -> NonZeroU16 {
    language.field_id_for_name(field).unwrap_or_else(|| {
        panic!(
            "pinned JSON grammar must define field used by symbol \
             extraction: field={field}"
        )
    })
}

/// The pinned grammar's decisions for the shared bounded walk.
#[derive(Debug)]
struct JsonRules {
    kinds: &'static JsonKinds,
}

impl JsonRules {
    /// The pair's key spelling: the bytes between the key string's quotes,
    /// escapes kept as authored. `None` for a pair whose key is missing,
    /// not a string, or missing a quote.
    fn member_name(&self, pair: Node<'_>, text: &str) -> Option<String> {
        let key = pair.child_by_field_id(self.kinds.key.get())?;
        if key.kind_id() != self.kinds.string {
            return None;
        }
        let spelling = text.get(key.byte_range())?;
        let name = spelling.strip_prefix(KEY_QUOTE)?.strip_suffix(KEY_QUOTE)?;
        Some(if name.is_empty() { spelling } else { name }.to_owned())
    }
}

impl GrammarRules for JsonRules {
    fn declaration(
        &self,
        visited: Visited<'_, '_>,
        text: &str,
    ) -> Result<Option<Declaration>, RiftError> {
        let syntax_element = visited.syntax_element();
        if syntax_element.kind_id() != self.kinds.pair {
            return Ok(None);
        }
        let Some(name) = self.member_name(syntax_element, text) else {
            return Ok(None);
        };
        let body_range = match syntax_element.child_by_field_id(self.kinds.value.get()) {
            Some(value) => Some(extract::byte_range(value)?),
            None => None,
        };
        Ok(Some(Declaration {
            name,
            kind: MEMBER_KIND_WORD,
            kinds: Vec::new(),
            visibility: None,
            body_range,
            documentation: Vec::new(),
            documentation_ranges: Vec::new(),
        }))
    }

    fn container_name(&self, syntax_element: Node<'_>, text: &str) -> Option<String> {
        if syntax_element.kind_id() != self.kinds.pair {
            return None;
        }
        self.member_name(syntax_element, text)
    }

    /// A declaration starts at its own syntax element: nothing attaches in front.
    fn declaration_start(&self, visited: Visited<'_, '_>, _text: &str) -> usize {
        visited.syntax_element().start_byte()
    }

    // A literal separator inside a key must never spell the path of a nested key.
    // Unescaped quotes cannot occur inside a JSON key, so keep its own outer quotes.
    fn qualified_name(&self, parent: &str, name: &str) -> String {
        if name.contains(MEMBER_QUALIFICATION_SEPARATOR) {
            extract::qualify(
                MEMBER_QUALIFICATION_SEPARATOR,
                parent,
                &format!("\"{name}\""),
            )
        } else {
            extract::qualify(MEMBER_QUALIFICATION_SEPARATOR, parent, name)
        }
    }

    fn qualification_separator(&self) -> &'static str {
        MEMBER_QUALIFICATION_SEPARATOR
    }
}

/// Bounded Tree-sitter JSON fact provider.
#[derive(Debug, Clone)]
pub struct JsonSyntaxProvider {
    language: Language,
}

impl Default for JsonSyntaxProvider {
    fn default() -> Self {
        Self {
            language: Language {
                name: "json".to_owned(),
                dialect: None,
            },
        }
    }
}

impl JsonSyntaxProvider {
    pub(crate) fn with_language(language: Language) -> Self {
        Self { language }
    }
}

impl SyntaxProvider for JsonSyntaxProvider {
    fn language(&self) -> &Language {
        &self.language
    }

    fn analyze(
        &self,
        source: SyntaxSource<'_>,
        limits: SyntaxLimits,
    ) -> Result<SyntaxDocument, RiftError> {
        limits.admit_source(source)?;
        let grammar = json_grammar();
        let mut parser = Parser::new();
        parser.set_language(&grammar).map_err(|_| {
            errors::syntax::incompatible_grammar()
                .grammar_abi_version(grammar.abi_version())
                .runtime_abi_min(tree_sitter::MIN_COMPATIBLE_LANGUAGE_VERSION)
                .runtime_abi_max(tree_sitter::LANGUAGE_VERSION)
                .error()
        })?;
        let tree = crate::held_tree::parse(&mut parser, source.text, limits, None)
            .ok_or_else(|| errors::syntax::parse_cancelled().path(source.path).error())?;
        let rules = JsonRules {
            kinds: json_kinds(),
        };
        let (syntax_elements, symbols) =
            extract::extract(tree.root_node(), source, limits, &self.language, &rules)?;
        Ok(SyntaxDocument::new(
            self.language.clone(),
            source.path.clone(),
            syntax_elements,
            symbols,
            tree.root_node().has_error(),
        )
        .with_source_witness(source)
        .with_syntax_limits(limits)
        .with_invalid_declarations(tree.root_node(), source, limits))
    }

    /// Portable structural kinds for one JSON grammar syntax element kind. The
    /// structural kinds - `document`, `object`, `array` - carry none.
    fn syntax_element_kinds(&self, kind: &str) -> Vec<SyntaxKind> {
        match kind {
            // The pair declares its key's name.
            PAIR_KIND => vec![SyntaxKind::Declaration],
            // A value written out directly.
            STRING_KIND | "number" | "true" | "false" | "null" => vec![SyntaxKind::Literal],
            // The grammar accepts comments so an agent-read JSONC file still
            // parses; strict JSON never carries one.
            "comment" => vec![SyntaxKind::Comment],
            _ => Vec::new(),
        }
    }
}

pub(crate) fn json_grammar() -> tree_sitter::Language {
    tree_sitter_json::LANGUAGE.into()
}

/// Returns the process-wide resolved JSON kind table, computing it once.
fn json_kinds() -> &'static JsonKinds {
    static KINDS: OnceLock<JsonKinds> = OnceLock::new();
    KINDS.get_or_init(|| JsonKinds::resolve(&json_grammar()))
}

pub(crate) fn restored_symbol_kind(name: &str) -> Option<&'static str> {
    [MEMBER_KIND_WORD].into_iter().find(|word| *word == name)
}

#[cfg(test)]
mod tests {
    use rift_core::ProjectPath;

    use super::*;

    fn path() -> ProjectPath {
        ProjectPath::new("config/settings.json").expect("valid fixture path")
    }

    fn analyze(text: &str) -> SyntaxDocument {
        let fixture_file_key_1 = rift_core::FileKey::released(
            concat!(module_path!(), "::analyze").to_owned(),
            "1".to_owned(),
            "source".to_owned(),
        );

        JsonSyntaxProvider::default()
            .analyze(
                SyntaxSource {
                    path: &path(),
                    text,
                    identity: Some(&fixture_file_key_1),
                },
                SyntaxLimits::default(),
            )
            .expect("JSON fixture must parse")
    }

    /// Resolution asserts every kind and field id is non-zero, so resolving
    /// the pinned grammar's table is the proof the vocabulary exists.
    #[test]
    fn test_kind_table_resolves_on_the_pinned_grammar() {
        let kinds = JsonKinds::resolve(&json_grammar());
        assert_ne!(kinds.pair, 0);
        assert_ne!(kinds.string, 0);
    }

    #[test]
    #[should_panic(
        expected = "must define syntax_element kind used by symbol extraction: \
                               kind=no_such_kind"
    )]
    fn test_kind_resolution_refuses_a_kind_the_grammar_lacks() {
        let _ = kind_id(&json_grammar(), "no_such_kind");
    }

    #[test]
    #[should_panic(expected = "must define field used by symbol extraction: \
                               field=no_such_field")]
    fn test_field_resolution_refuses_a_field_the_grammar_lacks() {
        let _ = field_id(&json_grammar(), "no_such_field");
    }

    #[test]
    fn test_provider_declares_language() {
        let provider = JsonSyntaxProvider::default();
        assert_eq!(provider.language().name, "json");
        assert_eq!(provider.language().dialect, None);
    }

    /// Nested members qualify through their key path with byte-exact spans:
    /// the whole pair for `range` and `item_range`, the value syntax element for
    /// `body_range`.
    #[test]
    fn test_nested_members_qualify_through_the_key_path_with_exact_spans() {
        let text =
            "{\"server\": {\"port\": 8080, \"tls\": {\"cert\": \"a.pem\"}}, \"name\": \"rift\"}";
        let document = analyze(text);
        let spans = document
            .symbols()
            .iter()
            .map(|symbol| {
                (
                    symbol.qualified_name.as_str(),
                    symbol.container.as_deref(),
                    (symbol.range.start, symbol.range.end),
                    symbol.body_range.map(|body| (body.start, body.end)),
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(
            spans,
            [
                ("server", None, (1, 51), Some((11, 51))),
                ("server > port", Some("server"), (12, 24), Some((20, 24))),
                ("server > tls", Some("server"), (26, 50), Some((33, 50))),
                (
                    "server > tls > cert",
                    Some("server > tls"),
                    (34, 49),
                    Some((42, 49)),
                ),
                ("name", None, (53, 67), Some((61, 67))),
            ]
        );
        assert_eq!(
            &text[1..51],
            "\"server\": {\"port\": 8080, \"tls\": {\"cert\": \"a.pem\"}}"
        );
        assert_eq!(&text[20..24], "8080");
        assert!(
            document
                .symbols()
                .iter()
                .all(|symbol| symbol.kind == "member"
                    && symbol.range == symbol.item_range
                    && symbol.kinds.is_empty()
                    && symbol.visibility.is_none()),
            "every member files under the one JSON kind, spans its own pair, \
             and carries no kinds and no visibility"
        );
        assert!(!document.has_errors());
    }

    /// Array elements mint no symbols - no index is invented as a name -
    /// while pairs inside an object element still emit, qualified through
    /// the holding member's key path.
    #[test]
    fn test_object_elements_in_an_array_emit_their_pairs_without_indices() {
        let text = "{\"servers\": [{\"host\": \"a\"}, {\"host\": \"b\"}, 3]}";
        let document = analyze(text);
        let names = document
            .symbols()
            .iter()
            .map(|symbol| (symbol.qualified_name.as_str(), symbol.container.as_deref()))
            .collect::<Vec<_>>();
        assert_eq!(
            names,
            [
                ("servers", None),
                ("servers > host", Some("servers")),
                ("servers > host", Some("servers")),
            ]
        );
        assert_ne!(
            document.symbols()[1].range,
            document.symbols()[2].range,
            "the two elements' members keep their own spans"
        );
    }

    /// A document holding a bare array or scalar emits no symbols; its
    /// syntax elements still serve.
    #[test]
    fn test_bare_array_and_scalar_documents_emit_no_symbols() {
        for text in ["[1, 2, 3]", "42", "\"prose\"", "true", "null"] {
            let document = analyze(text);
            assert!(
                document.symbols().is_empty(),
                "a keyless document must emit no symbols: {text}"
            );
            assert!(!document.has_errors());
            assert!(!document.syntax_elements().is_empty());
        }
    }

    /// Repeated keys share one qualified name and keep distinct spans, numbered apart
    /// in source order, the same policy every provider applies.
    #[test]
    fn test_repeated_keys_share_one_qualified_name_numbered_apart() {
        let document = analyze("{\"port\": 1, \"port\": 2}");
        let names = document
            .symbols()
            .iter()
            .map(|symbol| symbol.qualified_name.as_str())
            .collect::<Vec<_>>();
        assert_eq!(names, ["port", "port"]);
        let ordinals = document
            .symbols()
            .iter()
            .map(|symbol| symbol.declaration_ordinal)
            .collect::<Vec<_>>();
        assert_eq!(ordinals, [0, 1]);
        assert_ne!(
            document.symbols()[0].range,
            document.symbols()[1].range,
            "the two members keep their own spans"
        );
    }

    /// The name is the key's source spelling between the quotes: escapes
    /// stay as authored, ` > `, `.`, and `/` stay literal, and an empty key
    /// keeps its quotes.
    #[test]
    fn test_member_names_keep_the_authored_key_spelling() {
        let text = "{\"a\\\"b\": 1, \"x > y\": 2, \"@types/node\": 3, \"a.b\": 4, \"\": 5}";
        let document = analyze(text);
        let names = document
            .symbols()
            .iter()
            .map(|symbol| symbol.name.as_str())
            .collect::<Vec<_>>();
        assert_eq!(names, ["a\\\"b", "x > y", "@types/node", "a.b", r#""""#]);
        assert!(!document.has_errors());
    }

    /// The grammar marks a pair missing its value; the pair still emits
    /// from its key, with no body.
    #[test]
    fn test_provider_reports_malformed_tree_without_dropping_facts() {
        let document = analyze("{\"broken\": }");
        assert!(document.has_errors());
        assert!(!document.syntax_elements().is_empty());
        assert_eq!(document.symbols()[0].name, "broken");
    }

    #[test]
    fn test_provider_enforces_source_syntax_element_and_depth_limits() {
        let fixture_file_key_1 = rift_core::FileKey::released(
            concat!(
                module_path!(),
                "::test_provider_enforces_source_syntax_element_and_depth_limits"
            )
            .to_owned(),
            "1".to_owned(),
            "source".to_owned(),
        );

        let bounded = |limits: SyntaxLimits, text: &str| {
            JsonSyntaxProvider::default().analyze(
                SyntaxSource {
                    path: &path(),
                    text,
                    identity: Some(&fixture_file_key_1),
                },
                limits,
            )
        };
        let source_error = bounded(
            SyntaxLimits::new(3, 10, 10).expect("positive limits"),
            "{\"a\": 1}",
        )
        .expect_err("source bound");
        assert_eq!(
            source_error.slug(),
            rift_error::errors::syntax::source_too_large::SLUG
        );

        let syntax_element_error = bounded(
            SyntaxLimits::new(100, 1, 10).expect("positive limits"),
            "{\"a\": 1}",
        )
        .expect_err("syntax element bound");
        assert_eq!(
            syntax_element_error.slug(),
            rift_error::errors::syntax::too_many_syntax_elements::SLUG
        );

        let depth_error = bounded(
            SyntaxLimits::new(100, 50, 1).expect("positive limits"),
            "{\"a\": {\"b\": 1}}",
        )
        .expect_err("depth bound");
        assert_eq!(
            depth_error.slug(),
            rift_error::errors::syntax::too_deep::SLUG
        );
    }

    /// Each member under a long key spells the key again; the elements of an array do not.
    #[test]
    fn test_a_name_repeated_past_the_text_bound_refuses_the_file() {
        let under_a_long_key = |value: &str| {
            let key = "k".repeat(1 << 20);
            let text = format!("{{\"{key}\": {value}}}");
            JsonSyntaxProvider::default()
                .analyze(
                    SyntaxSource {
                        path: &path(),
                        text: &text,
                        identity: None,
                    },
                    SyntaxLimits::default(),
                )
                .map(|document| document.symbols().len())
                .map_err(|error| error.slug())
        };
        let members = |count: usize| format!("{{\"m\": 0{}}}", ", \"m\": 0".repeat(count - 1));
        assert_eq!(under_a_long_key(&members(20)), Ok(21));
        assert_eq!(
            under_a_long_key(&format!("[0{}]", ", 0".repeat(1000))),
            Ok(1)
        );
        assert_eq!(
            under_a_long_key(&members(60)),
            Err(rift_error::errors::syntax::facts_text_exceeded::SLUG)
        );
    }

    /// Deep nesting stays well inside the default depth budget.
    #[test]
    fn test_deep_nesting_fits_the_default_depth_budget() {
        let mut text = String::new();
        for _ in 0..64 {
            text.push_str("{\"level\": ");
        }
        text.push('1');
        for _ in 0..64 {
            text.push('}');
        }
        let document = analyze(&text);
        assert_eq!(document.symbols().len(), 64);
        assert!(!document.has_errors());
    }

    #[test]
    fn test_empty_source_parses_with_no_symbols() {
        let document = analyze("");
        assert!(document.symbols().is_empty());
        assert!(!document.has_errors());
    }

    /// The pair carries the `Declaration` kind, scalar values read as
    /// `Literal`, a comment as `Comment`, and structure carries none.
    #[test]
    fn test_syntax_element_kinds_classify_the_interpreted_kinds() {
        let provider = JsonSyntaxProvider::default();
        assert_eq!(
            provider.syntax_element_kinds(PAIR_KIND),
            [SyntaxKind::Declaration]
        );
        for kind in [STRING_KIND, "number", "true", "false", "null"] {
            assert_eq!(
                provider.syntax_element_kinds(kind),
                [SyntaxKind::Literal],
                "kind {kind} must classify as a literal value"
            );
        }
        assert_eq!(
            provider.syntax_element_kinds("comment"),
            [SyntaxKind::Comment]
        );
        for kind in ["document", "object", "array", "string_content"] {
            assert_eq!(
                provider.syntax_element_kinds(kind),
                [],
                "structural kind {kind} carries no portable kind"
            );
        }
    }
}
