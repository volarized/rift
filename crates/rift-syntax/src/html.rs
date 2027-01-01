//! HTML elements and attributes from the shipped grammar.

use crate::extract::{self, Declaration, GrammarRules, Visited};
use crate::{ShippedLanguage, SyntaxDocument, SyntaxLimits, SyntaxProvider, SyntaxSource};
use rift_error::RiftError;
use rift_protocol::read::{Language, SyntaxKind};
use std::sync::OnceLock;
use tree_sitter::{Language as Grammar, Node};

const ELEMENT: &str = "element";
const ATTRIBUTE: &str = "attribute";

/// Bounded syntax provider for HTML and embedded scripts and styles.
#[derive(Debug, Clone)]
pub struct HtmlSyntaxProvider {
    language: Language,
}
impl Default for HtmlSyntaxProvider {
    fn default() -> Self {
        Self {
            language: ShippedLanguage::Html.language(),
        }
    }
}
impl SyntaxProvider for HtmlSyntaxProvider {
    fn language(&self) -> &Language {
        &self.language
    }
    fn analyze(
        &self,
        source: SyntaxSource<'_>,
        limits: SyntaxLimits,
    ) -> Result<SyntaxDocument, RiftError> {
        let document = analyze_base(source, limits, &self.language)?;
        crate::embedded::append(source, limits, &document)
    }
    fn syntax_element_kinds(&self, kind: &str) -> Vec<SyntaxKind> {
        match kind {
            "element" | "script_element" | "style_element" | "attribute" => {
                vec![SyntaxKind::Declaration]
            }
            "comment" => vec![SyntaxKind::Comment],
            "attribute_value" | "text" => vec![SyntaxKind::Literal],
            "tag_name" | "attribute_name" => vec![SyntaxKind::Identifier],
            _ => Vec::new(),
        }
    }
}
pub(crate) fn html_grammar() -> Grammar {
    tree_sitter_html::LANGUAGE.into()
}
pub(crate) fn analyze_base(
    source: SyntaxSource<'_>,
    limits: SyntaxLimits,
    language: &Language,
) -> Result<SyntaxDocument, RiftError> {
    crate::parse::document(
        source,
        limits,
        language,
        &html_grammar(),
        &HtmlRules { kinds: kinds() },
        &[],
    )
}
#[derive(Debug)]
struct HtmlKinds {
    elements: [u16; 3],
    attribute: u16,
    tag: u16,
    name: u16,
}
fn kinds() -> &'static HtmlKinds {
    static KINDS: OnceLock<HtmlKinds> = OnceLock::new();
    KINDS.get_or_init(|| {
        let grammar = html_grammar();
        HtmlKinds {
            elements: ["element", "script_element", "style_element"]
                .map(|name| crate::parse::kind(&grammar, name)),
            attribute: crate::parse::kind(&grammar, "attribute"),
            tag: crate::parse::kind(&grammar, "tag_name"),
            name: crate::parse::kind(&grammar, "attribute_name"),
        }
    })
}
struct HtmlRules {
    kinds: &'static HtmlKinds,
}
impl HtmlRules {
    fn selector(&self, element: Node<'_>, text: &str, tag: &str) -> Option<String> {
        let start = element.named_child(0)?;
        let mut cursor = start.walk();
        let id = start.named_children(&mut cursor).find(|attribute| {
            attribute.kind_id() == self.kinds.attribute
                && attribute
                    .named_child(0)
                    .and_then(|name| text.get(name.byte_range()))
                    .is_some_and(|name| name.eq_ignore_ascii_case("id"))
        })?;
        let mut value = id.named_child(1)?;
        if value.kind() == "quoted_attribute_value" {
            value = value.named_child(0)?;
        }
        let value = text.get(value.byte_range())?;
        (!value.is_empty() && !value.bytes().any(|byte| byte.is_ascii_whitespace()))
            .then(|| format!("{tag}#{value}"))
    }

    fn name<'tree>(&self, syntax_element: Node<'tree>) -> Option<(Node<'tree>, &'static str)> {
        let (parent, wanted, kind) = if self.kinds.elements.contains(&syntax_element.kind_id()) {
            (syntax_element.named_child(0)?, self.kinds.tag, ELEMENT)
        } else if syntax_element.kind_id() == self.kinds.attribute {
            (syntax_element, self.kinds.name, ATTRIBUTE)
        } else {
            return None;
        };
        let mut cursor = parent.walk();
        parent
            .named_children(&mut cursor)
            .find(|child| child.kind_id() == wanted)
            .map(|child| (child, kind))
    }
}
impl GrammarRules for HtmlRules {
    fn declaration(
        &self,
        visited: Visited<'_, '_>,
        text: &str,
    ) -> Result<Option<Declaration>, RiftError> {
        let Some((child, kind)) = self.name(visited.syntax_element()) else {
            return Ok(None);
        };
        let Some(name) = text.get(child.byte_range()).filter(|name| !name.is_empty()) else {
            return Ok(None);
        };
        Ok(Some(Declaration {
            name: name.to_owned(),
            kind,
            kinds: Vec::new(),
            visibility: None,
            body_range: None,
            documentation: Vec::new(),
            documentation_ranges: Vec::new(),
        }))
    }
    fn declaration_qualified_name(
        &self,
        node: Node<'_>,
        text: &str,
        parent: &str,
        name: &str,
    ) -> String {
        if self.kinds.elements.contains(&node.kind_id())
            && let Some(selector) = self.selector(node, text, name)
        {
            return selector;
        }
        self.qualified_name(parent, name)
    }

    fn container_name(&self, syntax_element: Node<'_>, text: &str) -> Option<String> {
        if !self.kinds.elements.contains(&syntax_element.kind_id()) {
            return None;
        }
        self.name(syntax_element)
            .and_then(|(child, _)| text.get(child.byte_range()))
            .map(str::to_owned)
    }
    fn declaration_start(&self, visited: Visited<'_, '_>, _: &str) -> usize {
        visited.syntax_element().start_byte()
    }
    fn name_range(&self, syntax_element: Node<'_>) -> Result<Option<crate::ByteRange>, RiftError> {
        self.name(syntax_element)
            .map(|(child, _)| extract::byte_range(child))
            .transpose()
    }
    fn qualification_separator(&self) -> &'static str {
        " > "
    }
}
pub(crate) fn restored_symbol_kind(name: &str) -> Option<&'static str> {
    [ELEMENT, ATTRIBUTE].into_iter().find(|kind| *kind == name)
}

impl crate::SyntaxSymbol {
    /// Whether this HTML declaration is an attribute or a tag without an authored ID.
    /// Embedded script and style declarations keep their own names.
    #[must_use]
    pub fn is_unaddressed_html_markup(&self) -> bool {
        self.kind == ATTRIBUTE
            || (self.kind == ELEMENT
                && (self.qualified_name.contains(" > ") || self.qualified_name == self.name))
    }
}
