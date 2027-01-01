//! CSS selectors, properties, and at-rules from the shipped grammar.

use crate::extract::{self, Declaration, GrammarRules, Visited};
use crate::{ShippedLanguage, SyntaxDocument, SyntaxLimits, SyntaxProvider, SyntaxSource};
use rift_error::RiftError;
use rift_protocol::read::{Language, SyntaxKind};
use std::sync::OnceLock;
use tree_sitter::{Language as Grammar, Node, Range};

const SELECTOR: &str = "selector";
const PROPERTY: &str = "property";
const AT_RULE: &str = "at_rule";

/// Bounded syntax provider for CSS stylesheets.
#[derive(Debug, Clone)]
pub struct CssSyntaxProvider {
    language: Language,
}
impl Default for CssSyntaxProvider {
    fn default() -> Self {
        Self {
            language: ShippedLanguage::Css.language(),
        }
    }
}
impl SyntaxProvider for CssSyntaxProvider {
    fn language(&self) -> &Language {
        &self.language
    }
    fn analyze(
        &self,
        source: SyntaxSource<'_>,
        limits: SyntaxLimits,
    ) -> Result<SyntaxDocument, RiftError> {
        analyze(source, limits, &[])
    }
    fn syntax_element_kinds(&self, kind: &str) -> Vec<SyntaxKind> {
        match kind {
            "rule_set" | "declaration" | "at_rule" => vec![SyntaxKind::Declaration],
            "block" => vec![SyntaxKind::Block],
            "comment" => vec![SyntaxKind::Comment],
            "string_value" | "integer_value" | "float_value" | "color_value" => {
                vec![SyntaxKind::Literal]
            }
            _ => Vec::new(),
        }
    }
}

pub(crate) fn css_grammar() -> Grammar {
    tree_sitter_css::LANGUAGE.into()
}

pub(crate) fn analyze_included(
    source: SyntaxSource<'_>,
    limits: SyntaxLimits,
    range: Range,
) -> Result<SyntaxDocument, RiftError> {
    analyze(source, limits, &[range])
}

fn analyze(
    source: SyntaxSource<'_>,
    limits: SyntaxLimits,
    included: &[Range],
) -> Result<SyntaxDocument, RiftError> {
    let rules = CssRules { kinds: kinds() };
    crate::parse::document(
        source,
        limits,
        &ShippedLanguage::Css.language(),
        &css_grammar(),
        &rules,
        included,
    )
}

#[derive(Debug)]
struct CssKinds {
    rule: u16,
    declaration: u16,
    at_rule: u16,
    selectors: u16,
    property: u16,
    keyword: u16,
}
fn kinds() -> &'static CssKinds {
    static KINDS: OnceLock<CssKinds> = OnceLock::new();
    KINDS.get_or_init(|| {
        let grammar = css_grammar();
        CssKinds {
            rule: crate::parse::kind(&grammar, "rule_set"),
            declaration: crate::parse::kind(&grammar, "declaration"),
            at_rule: crate::parse::kind(&grammar, "at_rule"),
            selectors: crate::parse::kind(&grammar, "selectors"),
            property: crate::parse::kind(&grammar, "property_name"),
            keyword: crate::parse::kind(&grammar, "at_keyword"),
        }
    })
}
struct CssRules {
    kinds: &'static CssKinds,
}
impl CssRules {
    fn named_child<'tree>(
        &self,
        syntax_element: Node<'tree>,
    ) -> Option<(Node<'tree>, &'static str)> {
        let (wanted, kind) = match syntax_element.kind_id() {
            id if id == self.kinds.rule => (self.kinds.selectors, SELECTOR),
            id if id == self.kinds.declaration => (self.kinds.property, PROPERTY),
            id if id == self.kinds.at_rule => (self.kinds.keyword, AT_RULE),
            _ => return None,
        };
        let mut cursor = syntax_element.walk();
        syntax_element
            .named_children(&mut cursor)
            .find(|child| child.kind_id() == wanted)
            .map(|child| (child, kind))
    }
}

/// Walk all tokens, including anonymous combinators. Whitespace between simple
/// selectors is a descendant operator. Inside a string it is part of the value.
fn selector_name(selectors: Node<'_>, text: &str) -> Option<String> {
    let mut cursor = selectors.walk();
    let mut result = String::new();
    let mut previous = "";
    let mut end = selectors.start_byte();
    let mut spaced = false;
    loop {
        let node = cursor.node();
        if !node.is_extra() && node.kind() != "string_value" && cursor.goto_first_child() {
            continue;
        }
        let token = text.get(node.byte_range())?;
        spaced |= text
            .get(end..node.start_byte())?
            .bytes()
            .any(|b| b.is_ascii_whitespace());
        end = node.end_byte();
        if !node.is_extra() && !token.is_empty() {
            let tight = |token: &str| {
                matches!(
                    token,
                    ">" | "+" | "~" | "|" | "=" | "~=" | "|=" | "^=" | "$=" | "*="
                )
            };
            if previous == ","
                || (spaced
                    && !result.is_empty()
                    && !matches!(previous, "(" | "[")
                    && !matches!(token, "," | ")" | "]")
                    && !tight(previous)
                    && !tight(token))
            {
                result.push(' ');
            }
            result.push_str(token);
            previous = token;
            spaced = false;
        }
        while !cursor.goto_next_sibling() {
            if !cursor.goto_parent() {
                return (!result.is_empty()).then_some(result);
            }
        }
    }
}

impl GrammarRules for CssRules {
    fn declaration(
        &self,
        visited: Visited<'_, '_>,
        text: &str,
    ) -> Result<Option<Declaration>, RiftError> {
        let Some((child, kind)) = self.named_child(visited.syntax_element()) else {
            return Ok(None);
        };
        let name = if kind == SELECTOR {
            selector_name(child, text)
        } else {
            text.get(child.byte_range())
                .filter(|name| !name.is_empty())
                .map(str::to_owned)
        };
        let Some(name) = name else {
            return Ok(None);
        };
        Ok(Some(Declaration {
            name,
            kind,
            kinds: Vec::new(),
            visibility: None,
            body_range: None,
            documentation: Vec::new(),
            documentation_ranges: Vec::new(),
        }))
    }
    fn container_name(&self, syntax_element: Node<'_>, text: &str) -> Option<String> {
        if syntax_element.kind_id() != self.kinds.rule {
            return None;
        }
        self.named_child(syntax_element)
            .and_then(|(child, _)| selector_name(child, text))
    }
    fn declaration_start(&self, visited: Visited<'_, '_>, _: &str) -> usize {
        visited.syntax_element().start_byte()
    }
    fn name_range(&self, syntax_element: Node<'_>) -> Result<Option<crate::ByteRange>, RiftError> {
        self.named_child(syntax_element)
            .map(|(child, _)| extract::byte_range(child))
            .transpose()
    }
    fn qualification_separator(&self) -> &'static str {
        " > "
    }
}
pub(crate) fn restored_symbol_kind(name: &str) -> Option<&'static str> {
    [SELECTOR, PROPERTY, AT_RULE]
        .into_iter()
        .find(|kind| *kind == name)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An icon font names each of its icons in one rule. The declarations of that rule spell
    /// its selectors again; the selectors themselves do not.
    #[test]
    fn test_a_rule_with_a_long_selector_list_keeps_its_declarations() {
        let selectors = (0..1500)
            .map(|icon| format!(".icon-long-name-{icon:04}:before"))
            .collect::<Vec<_>>()
            .join(", ");
        let text = format!("{selectors} {{ speak: none; line-height: 1; }}\n");
        let path = rift_core::ProjectPath::new("icons.css").expect("fixture path");
        let source = SyntaxSource {
            path: &path,
            text: &text,
            identity: None,
        };
        let document = analyze(source, SyntaxLimits::default(), &[]).expect("fixture source");
        let names = document
            .symbols()
            .iter()
            .map(|symbol| symbol.name.as_str())
            .collect::<Vec<_>>();
        assert_eq!(names, [selectors.as_str(), "speak", "line-height"]);
    }
}
