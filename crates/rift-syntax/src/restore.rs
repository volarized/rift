//! Checked construction of captured syntax facts.

use rift_error::{RiftError, errors};

use std::collections::BTreeMap;
use std::sync::OnceLock;

use rift_core::FileDigest;
use rift_protocol::read::Language;

use crate::rust::{RustGrammarSyntaxKind, RustSymbolKind};

use crate::{
    ByteRange, MarkdownBlockFact, MarkdownHeadingFact, MarkdownLinkFact,
    MarkdownReferenceCandidate, ShippedLanguage, SyntaxExportKind, SyntaxFacts, SyntaxLimits,
    SyntaxSymbol,
};

/// Every field needed to reconstruct normalized per-file facts.
///
/// Declarations carry the provider's declaration ordinals. Checked construction preserves
/// them, attached documentation, parser errors, and omission counts unchanged.
#[derive(Debug, Clone)]
pub struct SyntaxFactsParts {
    /// Recorded provider or framework origin, retained through checked construction.
    pub origin: crate::SyntaxOrigin,
    /// Actual provider language and dialect.
    pub language: Language,
    /// Normalized declarations in source order.
    pub symbols: Vec<SyntaxSymbol>,
    /// Full declarations omitted by the portable name bounds, in source order.
    pub left_out_symbols: Vec<SyntaxSymbol>,
    /// Recorded export bindings. Missing facts remain unknown.
    pub export_bindings: Option<Vec<crate::SyntaxExportBinding>>,
    /// Captured top-level Rust macro invocations and their direct module item ranges.
    /// Missing facts remain unknown.
    pub macro_invocations: Option<Vec<crate::MacroInvocation>>,
    /// Captured root and module scopes; missing direct ranges remain unknown.
    pub scope: Option<Vec<crate::Scope>>,
    /// Captured name-resolution syntax, when produced by the source provider.
    pub static_facts: Option<crate::StaticFacts>,
    /// Whether the provider reported parser errors.
    pub has_errors: bool,
    /// Whether the provider explained every parser error by a checked TypeScript variance
    /// annotation.
    pub variance_errors_only: bool,
    /// Number of extracted declarations the provider omitted.
    pub left_out_declarations: usize,
    /// Complete Markdown structure, when present.
    pub markdown_facts: Option<crate::MarkdownFacts>,
    /// Digest recorded for the original source bytes.
    pub source_digest: FileDigest,
}

/// All Markdown fields needed for checked construction.
#[derive(Debug, Clone, serde::Deserialize)]
pub struct MarkdownFactsParts {
    /// Blocks in source order.
    pub blocks: Vec<MarkdownBlockFact>,
    /// Headings in source order.
    pub headings: Vec<MarkdownHeadingFact>,
    /// Links in source order.
    pub links: Vec<MarkdownLinkFact>,
    /// Inline code candidates in source order.
    pub reference_candidates: Vec<MarkdownReferenceCandidate>,
    /// Sorted parser error ranges.
    pub error_ranges: Vec<ByteRange>,
    /// Sorted ranges omitted by metadata policy.
    pub omitted_ranges: Vec<ByteRange>,
}

#[derive(Clone, Copy)]
pub(crate) struct MarkdownFactsView<'facts> {
    blocks: &'facts [MarkdownBlockFact],
    headings: &'facts [MarkdownHeadingFact],
    links: &'facts [MarkdownLinkFact],
    reference_candidates: &'facts [MarkdownReferenceCandidate],
    error_ranges: &'facts [ByteRange],
    omitted_ranges: &'facts [ByteRange],
}

impl MarkdownFactsParts {
    pub(crate) fn view(&self) -> MarkdownFactsView<'_> {
        MarkdownFactsView {
            blocks: &self.blocks,
            headings: &self.headings,
            links: &self.links,
            reference_candidates: &self.reference_candidates,
            error_ranges: &self.error_ranges,
            omitted_ranges: &self.omitted_ranges,
        }
    }
}

impl crate::MarkdownFacts {
    pub(crate) fn view(&self) -> MarkdownFactsView<'_> {
        MarkdownFactsView {
            blocks: self.blocks(),
            headings: self.headings(),
            links: self.links(),
            reference_candidates: self.reference_candidates(),
            error_ranges: self.error_ranges(),
            omitted_ranges: self.omitted_ranges(),
        }
    }
}

/// Resolves captured names through the shipped provider's own vocabulary.
///
/// Returned names retain the provider's static storage. Decoded strings are neither
/// leaked nor interned in a process-wide collection.
#[derive(Debug)]
pub struct SyntaxNames {
    shipped: ShippedLanguage,
    grammar: &'static tree_sitter::Language,
}

/// Retains each shipped grammar once so its names outlive parsed trees.
fn grammar(shipped: ShippedLanguage) -> &'static tree_sitter::Language {
    static RUST: OnceLock<tree_sitter::Language> = OnceLock::new();
    static JAVASCRIPT: OnceLock<tree_sitter::Language> = OnceLock::new();
    static TYPESCRIPT: OnceLock<tree_sitter::Language> = OnceLock::new();
    static TSX: OnceLock<tree_sitter::Language> = OnceLock::new();
    static MARKDOWN: OnceLock<tree_sitter::Language> = OnceLock::new();
    static JSON: OnceLock<tree_sitter::Language> = OnceLock::new();
    static YAML: OnceLock<tree_sitter::Language> = OnceLock::new();
    static TOML: OnceLock<tree_sitter::Language> = OnceLock::new();
    static HTML: OnceLock<tree_sitter::Language> = OnceLock::new();
    static ANGULAR: OnceLock<tree_sitter::Language> = OnceLock::new();
    static CSS: OnceLock<tree_sitter::Language> = OnceLock::new();
    static VUE: OnceLock<tree_sitter::Language> = OnceLock::new();
    static SVELTE: OnceLock<tree_sitter::Language> = OnceLock::new();
    static C: OnceLock<tree_sitter::Language> = OnceLock::new();
    static CPP: OnceLock<tree_sitter::Language> = OnceLock::new();
    static CYTHON: OnceLock<tree_sitter::Language> = OnceLock::new();
    static PYTHON: OnceLock<tree_sitter::Language> = OnceLock::new();

    match shipped {
        ShippedLanguage::Rust => RUST.get_or_init(crate::rust::rust_grammar),
        ShippedLanguage::Java => crate::jvm::JvmLanguage::Java.grammar(),
        ShippedLanguage::Kotlin => crate::jvm::JvmLanguage::Kotlin.grammar(),
        ShippedLanguage::JavaScript => {
            JAVASCRIPT.get_or_init(crate::javascript::javascript_grammar)
        }
        ShippedLanguage::TypeScript => {
            TYPESCRIPT.get_or_init(|| crate::TypeScriptDialect::TypeScript.grammar())
        }
        ShippedLanguage::TypeScriptTsx => {
            TSX.get_or_init(|| crate::TypeScriptDialect::Tsx.grammar())
        }
        ShippedLanguage::Markdown => MARKDOWN.get_or_init(crate::markdown::markdown_grammar),
        ShippedLanguage::Json | ShippedLanguage::Jsonc => {
            JSON.get_or_init(crate::json::json_grammar)
        }
        ShippedLanguage::Html => HTML.get_or_init(crate::html::html_grammar),
        ShippedLanguage::HtmlAngular => ANGULAR.get_or_init(crate::web_component::angular_grammar),
        ShippedLanguage::Css => CSS.get_or_init(crate::css::css_grammar),
        ShippedLanguage::Vue => VUE.get_or_init(crate::web_component::vue_grammar),
        ShippedLanguage::Svelte => SVELTE.get_or_init(crate::web_component::svelte_grammar),
        ShippedLanguage::C => C.get_or_init(|| crate::native::grammar(shipped)),
        ShippedLanguage::Cpp => CPP.get_or_init(|| crate::native::grammar(shipped)),
        ShippedLanguage::Cython => CYTHON.get_or_init(|| crate::native::grammar(shipped)),
        ShippedLanguage::Yaml => YAML.get_or_init(crate::yaml::yaml_grammar),
        ShippedLanguage::Toml => TOML.get_or_init(crate::toml::toml_grammar),
        ShippedLanguage::Python => PYTHON.get_or_init(|| tree_sitter_python::LANGUAGE.into()),
    }
}

impl SyntaxNames {
    /// Selects the shipped grammar for an exact language and dialect.
    #[must_use]
    pub fn new(language: &Language) -> Option<Self> {
        let shipped = ShippedLanguage::from_language(language)?;
        let grammar = grammar(shipped);
        Some(Self { shipped, grammar })
    }

    /// Returns the provider's kind word when the provider defines it.
    #[must_use]
    pub fn symbol_kind(&self, name: &str) -> Option<&'static str> {
        let base = match self.shipped {
            ShippedLanguage::Rust => crate::rust::restored_symbol_kind(name),
            ShippedLanguage::Java | ShippedLanguage::Kotlin => {
                crate::jvm::restored_symbol_kind(name)
            }
            ShippedLanguage::JavaScript => {
                crate::ecmascript::restored_symbol_kind(crate::javascript::javascript_kinds(), name)
            }
            ShippedLanguage::TypeScript => crate::ecmascript::restored_symbol_kind(
                crate::TypeScriptDialect::TypeScript.kinds(),
                name,
            ),
            ShippedLanguage::TypeScriptTsx => {
                crate::ecmascript::restored_symbol_kind(crate::TypeScriptDialect::Tsx.kinds(), name)
            }
            ShippedLanguage::Markdown => crate::markdown::restored_symbol_kind(name),
            ShippedLanguage::Json | ShippedLanguage::Jsonc => {
                crate::json::restored_symbol_kind(name)
            }
            ShippedLanguage::Html => {
                crate::html::restored_symbol_kind(name).or_else(|| embedded_symbol_kind(name))
            }
            ShippedLanguage::Css => crate::css::restored_symbol_kind(name),
            ShippedLanguage::HtmlAngular | ShippedLanguage::Vue | ShippedLanguage::Svelte => {
                crate::web_component::restored_symbol_kind(name)
                    .or_else(|| embedded_symbol_kind(name))
            }
            ShippedLanguage::C | ShippedLanguage::Cpp | ShippedLanguage::Cython => {
                crate::native::restored_symbol_kind(name)
            }
            ShippedLanguage::Yaml => crate::yaml::restored_symbol_kind(name),
            ShippedLanguage::Toml => crate::toml::restored_symbol_kind(name),
            ShippedLanguage::Python => crate::python::restored_symbol_kind(name),
        };
        let base = base.or_else(|| match self.shipped {
            ShippedLanguage::TypeScript | ShippedLanguage::TypeScriptTsx => {
                embedded_symbol_kind(name)
            }
            _ => None,
        });
        base.or_else(|| match self.shipped {
            ShippedLanguage::Html
            | ShippedLanguage::HtmlAngular
            | ShippedLanguage::Css
            | ShippedLanguage::Vue
            | ShippedLanguage::Svelte
            | ShippedLanguage::JavaScript
            | ShippedLanguage::TypeScript
            | ShippedLanguage::TypeScriptTsx => crate::tailwind::restored_symbol_kind(name),
            _ => None,
        })
    }

    /// Returns a named grammar syntax element kind, or `None` for an unknown spelling.
    #[must_use]
    pub fn syntax_element_kind(&self, name: &str) -> Option<&'static str> {
        let native = grammar_syntax_element_kind(self.grammar, name);
        if native.is_some() {
            return native;
        }
        self.embedded_languages()
            .iter()
            .find_map(|shipped| grammar_syntax_element_kind(grammar(*shipped), name))
    }

    fn embedded_languages(&self) -> &'static [ShippedLanguage] {
        match self.shipped {
            ShippedLanguage::Html
            | ShippedLanguage::HtmlAngular
            | ShippedLanguage::Vue
            | ShippedLanguage::Svelte => &[
                ShippedLanguage::JavaScript,
                ShippedLanguage::TypeScript,
                ShippedLanguage::Css,
            ],
            ShippedLanguage::TypeScript | ShippedLanguage::TypeScriptTsx => &[
                ShippedLanguage::HtmlAngular,
                ShippedLanguage::JavaScript,
                ShippedLanguage::TypeScript,
                ShippedLanguage::Css,
            ],
            _ => &[],
        }
    }

    fn accepts_embedded_language(&self, language: &Language) -> bool {
        let Some(other) = Self::new(language) else {
            return false;
        };
        self.embedded_languages().contains(&other.shipped)
    }

    pub(crate) fn grammar(&self) -> &'static tree_sitter::Language {
        self.grammar
    }
}

pub(crate) fn range(source: &str, range: ByteRange) -> Result<(), RiftError> {
    let start =
        usize::try_from(range.start).map_err(|_| errors::syntax::facts_range_invalid().error())?;
    let end =
        usize::try_from(range.end).map_err(|_| errors::syntax::facts_range_invalid().error())?;
    if start > end
        || end > source.len()
        || !source.is_char_boundary(start)
        || !source.is_char_boundary(end)
    {
        return Err(errors::syntax::facts_range_invalid().error());
    }
    Ok(())
}

fn contains(outer: ByteRange, inner: ByteRange) -> bool {
    outer.start <= inner.start && inner.end <= outer.end
}

fn ordered(ranges: impl IntoIterator<Item = ByteRange>) -> Result<(), RiftError> {
    let mut previous = None;
    for range in ranges {
        if previous.is_some_and(|start| start > range.start) {
            return Err(errors::syntax::facts_order_invalid().error());
        }
        previous = Some(range.start);
    }
    Ok(())
}

fn count(count: usize, limits: SyntaxLimits) -> Result<(), RiftError> {
    if count > limits.syntax_elements_max() {
        return Err(errors::syntax::facts_count_exceeded().error());
    }
    Ok(())
}

pub(crate) fn validate_symbols(
    source: &str,
    limits: SyntaxLimits,
    parts: &SyntaxFactsParts,
) -> Result<(), RiftError> {
    if source.len() > limits.source_bytes_max() {
        return Err(errors::syntax::facts_source_too_large().error());
    }
    if parts.source_digest != FileDigest::of(source.as_bytes()) {
        return Err(errors::syntax::facts_source_mismatch().error());
    }
    count(
        parts
            .symbols
            .len()
            .checked_add(parts.left_out_declarations)
            .ok_or_else(|| errors::syntax::facts_count_exceeded().error())?,
        limits,
    )?;
    let names = SyntaxNames::new(&parts.language)
        .ok_or_else(|| errors::syntax::facts_kind_invalid().error())?;
    if parts.left_out_symbols.len() > parts.left_out_declarations {
        return errors::syntax::facts_count_exceeded().fail();
    }
    ordered(parts.symbols.iter().map(|symbol| symbol.range))?;
    ordered(parts.left_out_symbols.iter().map(|symbol| symbol.range))?;
    for symbol in &parts.symbols {
        if !rift_core::is_portable_name(&symbol.name)
            || !rift_core::is_portable_name(&symbol.qualified_name)
        {
            return Err(errors::syntax::facts_name_invalid().error());
        }
        validate_symbol(source, limits, &names, &parts.language, symbol)?;
    }
    let mut symbols = parts
        .symbols
        .iter()
        .chain(&parts.left_out_symbols)
        .collect::<Vec<_>>();
    symbols.sort_by_key(|symbol| symbol.range.start);
    let positions = declaration_positions(&symbols)?;
    validate_left_out_symbols(source, limits, &names, parts)?;
    validate_symbol_parents(&symbols, limits, &positions)
}

/// Every qualified name's declarations as positions in `symbols`, in source order.
///
/// A name's declarations must carry ordinals 0, 1, 2 and on in source order: the key
/// `(qualified_name, declaration_ordinal)` names exactly one declaration of the file.
fn declaration_positions<'facts>(
    symbols: &[&'facts SyntaxSymbol],
) -> Result<BTreeMap<&'facts str, Vec<usize>>, RiftError> {
    let mut positions: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
    for (position, symbol) in symbols.iter().enumerate() {
        let declared = positions.entry(symbol.qualified_name.as_str()).or_default();
        if symbol.declaration_ordinal != declared.len() {
            return errors::syntax::facts_name_invalid().fail();
        }
        declared.push(position);
    }
    Ok(positions)
}

fn retained_name(value: &str, limits: SyntaxLimits) -> Result<(), RiftError> {
    text(value, limits)?;
    if !rift_protocol::read::symbol_name_is_retained(value, limits.source_bytes_max()) {
        return errors::syntax::facts_name_invalid().fail();
    }
    Ok(())
}

fn validate_left_out_symbols(
    source: &str,
    limits: SyntaxLimits,
    names: &SyntaxNames,
    parts: &SyntaxFactsParts,
) -> Result<(), RiftError> {
    for symbol in &parts.left_out_symbols {
        if rift_core::is_portable_name(&symbol.name)
            && rift_core::is_portable_name(&symbol.qualified_name)
        {
            return errors::syntax::facts_name_invalid().fail();
        }
        retained_name(&symbol.name, limits)?;
        retained_name(&symbol.qualified_name, limits)?;
        validate_symbol(source, limits, names, &parts.language, symbol)?;
    }
    Ok(())
}

fn text(value: &str, limits: SyntaxLimits) -> Result<(), RiftError> {
    if value.len() > limits.source_bytes_max() {
        return Err(errors::syntax::facts_text_exceeded().error());
    }
    Ok(())
}

fn validate_signature(
    signature: &rift_protocol::read::Signature,
    names: &SyntaxNames,
    language: &Language,
    limits: SyntaxLimits,
) -> Result<(), RiftError> {
    text(&signature.display, limits)?;
    // The shared syntax walk emits source headers; semantic fields are derived later.
    let language_valid =
        signature.language == *language || names.accepts_embedded_language(&signature.language);
    if !language_valid
        || !signature.links.is_empty()
        || signature.receiver.is_some()
        || !signature.parameters.is_empty()
        || !signature.returns.is_empty()
        || !signature.type_parameters.is_empty()
        || !signature.throws.is_empty()
        || !signature.effects.is_empty()
        || !signature.extensions.is_empty()
    {
        return Err(errors::syntax::facts_structure_invalid().error());
    }
    Ok(())
}

fn validate_symbol(
    source: &str,
    limits: SyntaxLimits,
    names: &SyntaxNames,
    language: &Language,
    symbol: &SyntaxSymbol,
) -> Result<(), RiftError> {
    if names.symbol_kind(symbol.kind).is_none()
        || symbol
            .syntax_element_kind
            .is_some_and(|kind| names.syntax_element_kind(kind).is_none())
    {
        return Err(errors::syntax::facts_kind_invalid().error());
    }
    range(source, symbol.range)?;
    range(source, symbol.item_range)?;
    validate_module_path(source, language, symbol)?;
    validate_python_overload(source, language, symbol)?;
    if !contains(symbol.range, symbol.item_range) {
        return Err(errors::syntax::facts_range_invalid().error());
    }
    for inner in symbol
        .name_range
        .into_iter()
        .chain(symbol.body_range)
        .chain(symbol.documentation_ranges.iter().copied())
    {
        range(source, inner)?;
        if !contains(symbol.range, inner) {
            return Err(errors::syntax::facts_range_invalid().error());
        }
    }
    count(symbol.kinds.len(), limits)?;
    count(symbol.documentation_ranges.len(), limits)?;
    count(symbol.signatures.len(), limits)?;
    count(symbol.documentation.len(), limits)?;
    if let Some(visibility) = &symbol.visibility {
        text(visibility, limits)?;
    }
    for documentation in symbol.documentation.iter() {
        text(&documentation.text, limits)?;
    }
    for signature in symbol.signatures.iter() {
        validate_signature(signature, names, language, limits)?;
    }
    ordered(symbol.documentation_ranges.iter().copied())?;
    Ok(())
}

fn validate_python_overload(
    source: &str,
    language: &Language,
    symbol: &SyntaxSymbol,
) -> Result<(), RiftError> {
    let Some(state) = &symbol.python_overload else {
        return Ok(());
    };
    if language != &ShippedLanguage::Python.language()
        || !matches!(symbol.kind, "function" | "method")
    {
        return Err(errors::syntax::facts_structure_invalid().error());
    }
    let crate::PythonOverload::Overload {
        import_statement,
        module,
        imported,
        binding,
        decorator,
    } = state
    else {
        return Ok(());
    };
    let slice = |value: ByteRange| -> Result<&str, RiftError> {
        range(source, value)?;
        let start = usize::try_from(value.start)
            .map_err(|_| errors::syntax::facts_range_invalid().error())?;
        let end = usize::try_from(value.end)
            .map_err(|_| errors::syntax::facts_range_invalid().error())?;
        source
            .get(start..end)
            .filter(|text| !text.is_empty())
            .ok_or_else(|| errors::syntax::facts_range_invalid().error())
    };
    let statement = slice(*import_statement)?;
    let module_text = slice(*module)?;
    let binding_text = slice(*binding)?;
    let decorator_text = slice(*decorator)?;
    if !matches!(module_text, "typing" | "typing_extensions")
        || !contains(*import_statement, *module)
        || !contains(*import_statement, *binding)
        || import_statement.end > symbol.range.start
        || !contains(symbol.range, *decorator)
        || decorator.end > symbol.item_range.start
    {
        return Err(errors::syntax::facts_structure_invalid().error());
    }
    let valid = match imported {
        Some(imported) => {
            contains(*import_statement, *imported)
                && slice(*imported)? == "overload"
                && statement.starts_with("from ")
                && decorator_text == binding_text
        }
        None => {
            statement.starts_with("import ")
                && decorator_text.strip_suffix(".overload") == Some(binding_text)
        }
    };
    if !valid {
        return Err(errors::syntax::facts_structure_invalid().error());
    }
    Ok(())
}

fn validate_module_path(
    source: &str,
    language: &Language,
    symbol: &SyntaxSymbol,
) -> Result<(), RiftError> {
    let Some(state) = &symbol.module_path else {
        return Ok(());
    };
    if language != &ShippedLanguage::Rust.language()
        || !RustSymbolKind::Module.matches(symbol.kind)
        || symbol
            .syntax_element_kind
            .is_some_and(|kind| !RustGrammarSyntaxKind::ModItem.matches(kind))
    {
        return Err(errors::syntax::facts_structure_invalid().error());
    }
    if let crate::RustModulePath::Literal {
        path,
        range: literal,
    } = state
    {
        range(source, *literal)?;
        let start = usize::try_from(literal.start)
            .map_err(|_| errors::syntax::facts_range_invalid().error())?;
        let end = usize::try_from(literal.end)
            .map_err(|_| errors::syntax::facts_range_invalid().error())?;
        if path.as_str().is_empty()
            || literal.start == literal.end
            || literal.end > symbol.item_range.start
            || source.get(start..end) != Some(path.as_str())
        {
            return Err(errors::syntax::facts_structure_invalid().error());
        }
    }
    if let crate::RustModulePath::Conditional { attributes } = state {
        if attributes.is_empty() {
            return Err(errors::syntax::facts_structure_invalid().error());
        }
        for (index, &attribute) in attributes.iter().enumerate() {
            range(source, attribute)?;
            if attribute.start == attribute.end
                || attribute.end > symbol.item_range.start
                || attributes
                    .get(index + 1)
                    .is_some_and(|next| next.start < attribute.end)
                || !usize::try_from(attribute.start)
                    .ok()
                    .zip(usize::try_from(attribute.end).ok())
                    .and_then(|(start, end)| source.get(start..end))
                    .is_some_and(|text| {
                        text.strip_prefix('#').is_some_and(|text| {
                            text.trim_start().starts_with('[') && text.ends_with(']')
                        })
                    })
            {
                return Err(errors::syntax::facts_structure_invalid().error());
            }
        }
    }
    Ok(())
}

/// Syntax element kind of a member declared by assigning to a property of its owner.
const ASSIGNED_MEMBER_KIND: &str = "assignment_expression";

/// Checks every resolved container names a declaration of the file, within the depth bound.
///
/// A container names a qualified name. A nested declaration's container is the latest
/// earlier declaration spelling that name that encloses the child. It need not be the
/// latest earlier one: a member assigned through `this` inside a method of the same name is
/// another contribution of that member, and it sits inside the method without enclosing the
/// method's later declarations. A member declared by an assignment (`Owner.name = value`,
/// `Owner.prototype.name = value`) names its owner by binding, not by nesting: when no
/// earlier declaration of its container encloses it, its container is the one declaration
/// of that name not itself declared by an assignment, before or after it in the file.
fn validate_symbol_parents(
    symbols: &[&SyntaxSymbol],
    limits: SyntaxLimits,
    positions: &BTreeMap<&str, Vec<usize>>,
) -> Result<(), RiftError> {
    let parents = (0..symbols.len())
        .map(|position| symbol_parent(symbols, limits, positions, position))
        .collect::<Result<Vec<_>, _>>()?;
    // Zero marks a depth not computed yet; every computed depth is at least one.
    let mut depths = vec![0_usize; symbols.len()];
    let mut chain = Vec::new();
    for position in 0..symbols.len() {
        chain.clear();
        let mut current = Some(position);
        let mut base = 0_usize;
        while let Some(symbol) = current {
            if depths[symbol] != 0 {
                base = depths[symbol];
                break;
            }
            // A chain longer than the bound exceeds it whatever its base, so a cycle of
            // owners ends here too.
            if chain.len() >= limits.syntax_depth_max() {
                return Err(errors::syntax::facts_depth_exceeded().error());
            }
            chain.push(symbol);
            current = parents[symbol];
        }
        for &symbol in chain.iter().rev() {
            base = base
                .checked_add(1)
                .ok_or_else(|| errors::syntax::facts_depth_exceeded().error())?;
            if base > limits.syntax_depth_max() {
                return Err(errors::syntax::facts_depth_exceeded().error());
            }
            depths[symbol] = base;
        }
    }
    Ok(())
}

/// The declaration `symbols[position]` names as its container; `None` for a top-level
/// symbol or a container the file does not declare.
fn symbol_parent(
    symbols: &[&SyntaxSymbol],
    limits: SyntaxLimits,
    positions: &BTreeMap<&str, Vec<usize>>,
    position: usize,
) -> Result<Option<usize>, RiftError> {
    let symbol = symbols[position];
    let Some(container) = symbol.container.as_deref() else {
        return Ok(None);
    };
    retained_name(container, limits)?;
    let Some(declared) = positions.get(container) else {
        if container.chars().any(char::is_control) {
            return errors::syntax::facts_name_invalid().fail();
        }
        return Ok(None);
    };
    let earlier = &declared[..declared.partition_point(|parent| *parent < position)];
    let enclosing = earlier
        .iter()
        .rev()
        .copied()
        .find(|parent| contains(symbols[*parent].range, symbol.range));
    if let Some(parent) = enclosing {
        return Ok(Some(parent));
    }
    if symbol.syntax_element_kind != Some(ASSIGNED_MEMBER_KIND) {
        return errors::syntax::facts_reference_invalid().fail();
    }
    let mut owners = declared.iter().copied().filter(|&parent| {
        parent != position && symbols[parent].syntax_element_kind != Some(ASSIGNED_MEMBER_KIND)
    });
    match (owners.next(), owners.next()) {
        (Some(owner), None) => Ok(Some(owner)),
        _ => errors::syntax::facts_reference_invalid().fail(),
    }
}

pub(crate) fn validate_markdown(
    source: &str,
    symbols: &[SyntaxSymbol],
    limits: SyntaxLimits,
    parts: MarkdownFactsView<'_>,
) -> Result<(), RiftError> {
    if source.len() > limits.source_bytes_max() {
        return Err(errors::syntax::facts_source_too_large().error());
    }
    for length in [
        parts.blocks.len(),
        parts.headings.len(),
        parts.links.len(),
        parts.reference_candidates.len(),
        parts.error_ranges.len(),
        parts.omitted_ranges.len(),
    ] {
        count(length, limits)?;
    }
    ordered(parts.blocks.iter().map(|block| block.range))?;
    ordered(parts.headings.iter().map(|heading| heading.range))?;
    ordered(parts.links.iter().map(|link| link.range))?;
    ordered(
        parts
            .reference_candidates
            .iter()
            .map(|candidate| candidate.range),
    )?;
    ordered(parts.error_ranges.iter().copied())?;
    ordered(parts.omitted_ranges.iter().copied())?;
    let lines = rift_core::line::line_starts(source);
    let blocks: std::collections::BTreeSet<_> =
        parts.blocks.iter().map(|block| block.range).collect();
    validate_headings(source, symbols, limits, parts.headings)?;
    validate_blocks(source, parts.blocks, parts.headings, &lines, limits)?;
    validate_links(source, parts.links, &blocks)?;
    for candidate in parts.reference_candidates {
        range(source, candidate.range)?;
        if !blocks.contains(&candidate.block_range)
            || !contains(candidate.block_range, candidate.range)
        {
            return Err(errors::syntax::facts_reference_invalid().error());
        }
    }
    for error in parts.error_ranges.iter().chain(parts.omitted_ranges) {
        range(source, *error)?;
    }
    Ok(())
}

fn validate_headings(
    source: &str,
    symbols: &[SyntaxSymbol],
    limits: SyntaxLimits,
    headings: &[MarkdownHeadingFact],
) -> Result<(), RiftError> {
    let mut depths = vec![0_usize; headings.len()];
    for (position, heading) in headings.iter().enumerate() {
        range(source, heading.range)?;
        let symbol = symbols
            .get(heading.symbol_index)
            .ok_or_else(|| errors::syntax::facts_reference_invalid().error())?;
        if symbol.kind != crate::markdown::HEADING_KIND_WORD
            || !contains(symbol.range, heading.range)
            || !(1..=6).contains(&heading.level)
        {
            return Err(errors::syntax::facts_structure_invalid().error());
        }
        let depth = match heading.parent {
            None => 1,
            Some(parent) => {
                if parent >= position || headings[parent].level >= heading.level {
                    return Err(errors::syntax::facts_reference_invalid().error());
                }
                depths[parent]
                    .checked_add(1)
                    .ok_or_else(|| errors::syntax::facts_depth_exceeded().error())?
            }
        };
        if depth > limits.syntax_depth_max() {
            return Err(errors::syntax::facts_depth_exceeded().error());
        }
        depths[position] = depth;
    }
    Ok(())
}

fn validate_blocks(
    source: &str,
    blocks: &[MarkdownBlockFact],
    headings: &[MarkdownHeadingFact],
    lines: &[usize],
    limits: SyntaxLimits,
) -> Result<(), RiftError> {
    for block in blocks {
        if let Some(language) = &block.code_language {
            text(language, limits)?;
        }
        range(source, block.range)?;
        if block.line != rift_core::line::line_of(lines, block.range.start) {
            return Err(errors::syntax::facts_structure_invalid().error());
        }
        if let Some(index) = block.heading {
            let heading = headings
                .get(index)
                .ok_or_else(|| errors::syntax::facts_reference_invalid().error())?;
            if heading.range.start > block.range.start {
                return Err(errors::syntax::facts_reference_invalid().error());
            }
        }
    }
    Ok(())
}

fn validate_links(
    source: &str,
    links: &[MarkdownLinkFact],
    blocks: &std::collections::BTreeSet<ByteRange>,
) -> Result<(), RiftError> {
    for link in links {
        range(source, link.block_range)?;
        range(source, link.range)?;
        if !blocks.contains(&link.block_range) || !contains(link.block_range, link.range) {
            return Err(errors::syntax::facts_reference_invalid().error());
        }
        for inner in link
            .destination_range
            .into_iter()
            .chain(link.fragment_range)
            .chain(link.label_range)
        {
            range(source, inner)?;
            if !contains(link.range, inner) {
                return Err(errors::syntax::facts_range_invalid().error());
            }
        }
    }
    Ok(())
}

impl SyntaxFacts {
    /// Validates and restores normalized facts for exact source bytes and syntax bounds.
    ///
    /// Each collection is bounded by `limits.syntax_elements_max()`. Validation checks UTF-8
    /// ranges, source order, provider names, declaration ordinals, and parent references.
    /// Decoded text fits the source byte bound. Signatures retain the source header and
    /// language emitted by the syntax walk; semantic fields must remain empty.
    /// Resolved parents must precede their children, which rejects cycles in one bounded pass.
    /// Authored containers no declaration spells remain accepted.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] for incompatible source, invalid facts, or exceeded bounds.
    pub fn from_parts(
        source: &str,
        limits: SyntaxLimits,
        parts: SyntaxFactsParts,
    ) -> Result<Self, RiftError> {
        let language = ShippedLanguage::from_language(&parts.language);
        if parts.variance_errors_only
            && (!parts.has_errors
                || !matches!(
                    language,
                    Some(ShippedLanguage::TypeScript | ShippedLanguage::TypeScriptTsx)
                ))
        {
            return errors::syntax::facts_structure_invalid().fail();
        }
        validate_symbols(source, limits, &parts)?;
        validate_export_bindings(source, limits, &parts)?;
        validate_macro_invocations(source, limits, &parts)?;
        validate_scope(source, limits, &parts)?;
        if let Some(facts) = &parts.static_facts {
            if !matches!(
                language,
                Some(
                    ShippedLanguage::Rust
                        | ShippedLanguage::JavaScript
                        | ShippedLanguage::TypeScript
                        | ShippedLanguage::TypeScriptTsx
                        | ShippedLanguage::Python
                )
            ) {
                return errors::syntax::facts_structure_invalid().fail();
            }
            if language != Some(ShippedLanguage::JavaScript)
                && facts
                    .references()
                    .iter()
                    .any(|reference| reference.role == rift_core::ReferenceRole::Import)
            {
                return errors::syntax::facts_range_invalid().fail();
            }
            facts.validate(source, limits)?;
            validate_member_aliases(&parts, facts.member_aliases())?;
            if let Some(export) = facts.commonjs_export() {
                let witnessed = match export.literal {
                    Some(literal) => {
                        language == Some(ShippedLanguage::JavaScript)
                            && crate::ecmascript::EcmaScriptKinds::checked_commonjs_literal(
                                source,
                                limits,
                                export.assignment,
                                literal,
                            )
                    }
                    None => parts.export_bindings.iter().flatten().any(|binding| {
                        binding.kind == SyntaxExportKind::Default
                            && binding.range == export.assignment
                            && binding.container.is_none()
                            && binding.source.is_none()
                            && binding.local.is_some()
                    }),
                };
                if parts.has_errors
                    || !matches!(
                        language,
                        Some(
                            ShippedLanguage::JavaScript
                                | ShippedLanguage::TypeScript
                                | ShippedLanguage::TypeScriptTsx
                        )
                    )
                    || !witnessed
                {
                    return errors::syntax::facts_structure_invalid().fail();
                }
            }
        }
        if let Some(markdown) = &parts.markdown_facts {
            if language != Some(ShippedLanguage::Markdown) {
                return Err(errors::syntax::facts_structure_invalid().error());
            }
            validate_markdown(source, &parts.symbols, limits, markdown.view())?;
        } else if language == Some(ShippedLanguage::Markdown) {
            return Err(errors::syntax::facts_structure_invalid().error());
        }
        Ok(Self::restored(parts, limits))
    }
}

fn validate_member_aliases(
    parts: &SyntaxFactsParts,
    aliases: &[crate::StaticMemberAlias],
) -> Result<(), RiftError> {
    if aliases.is_empty() {
        return Ok(());
    }
    if !matches!(
        ShippedLanguage::from_language(&parts.language),
        Some(
            ShippedLanguage::JavaScript
                | ShippedLanguage::TypeScript
                | ShippedLanguage::TypeScriptTsx
        )
    ) {
        return errors::syntax::facts_structure_invalid().fail();
    }
    let mut names = BTreeMap::new();
    for symbol in parts.symbols.iter().chain(&parts.left_out_symbols) {
        if let Some(name) = symbol.name_range {
            names
                .entry(name)
                .and_modify(|symbol| *symbol = None)
                .or_insert(Some(symbol));
        }
    }
    for alias in aliases {
        let source = names.get(&alias.name).copied().flatten();
        let target = names.get(&alias.target).copied().flatten();
        if !source.zip(target).is_some_and(|(source, target)| {
            [source, target].into_iter().all(|symbol| {
                symbol.kind == "method" && symbol.syntax_element_kind == Some(ASSIGNED_MEMBER_KIND)
            }) && source.container.is_some()
                && source.container == target.container
                && source.name != target.name
                && source.body_range.is_none()
                && target.body_range.is_some()
                && source.item_range.encloses(target.item_range)
        }) {
            return errors::syntax::facts_reference_invalid().fail();
        }
    }
    Ok(())
}

fn embedded_symbol_kind(name: &str) -> Option<&'static str> {
    crate::ecmascript::restored_symbol_kind(crate::javascript::javascript_kinds(), name)
        .or_else(|| {
            crate::ecmascript::restored_symbol_kind(
                crate::TypeScriptDialect::TypeScript.kinds(),
                name,
            )
        })
        .or_else(|| crate::css::restored_symbol_kind(name))
}

fn validate_export_bindings(
    source: &str,
    limits: SyntaxLimits,
    parts: &SyntaxFactsParts,
) -> Result<(), RiftError> {
    let Some(bindings) = &parts.export_bindings else {
        return Ok(());
    };
    if ![
        ShippedLanguage::JavaScript.language(),
        ShippedLanguage::TypeScript.language(),
        ShippedLanguage::TypeScriptTsx.language(),
        ShippedLanguage::Python.language(),
    ]
    .contains(&parts.language)
    {
        return Err(errors::syntax::facts_structure_invalid().error());
    }
    count(bindings.len(), limits)?;
    ordered(bindings.iter().map(|binding| binding.range))?;
    let mut containers: BTreeMap<&str, Vec<ByteRange>> = BTreeMap::new();
    for symbol in parts.symbols.iter().chain(&parts.left_out_symbols) {
        containers
            .entry(symbol.qualified_name.as_str())
            .or_default()
            .push(symbol.range);
    }
    let mut global_exports = None;
    let mut previous = None;
    for binding in bindings {
        range(source, binding.range)?;
        if binding.range.start == binding.range.end || previous == Some(binding) {
            return Err(errors::syntax::facts_structure_invalid().error());
        }
        previous = Some(binding);
        for token in binding
            .local
            .into_iter()
            .chain(binding.exported)
            .chain(binding.source)
        {
            range(source, token)?;
            if token.start == token.end || !contains(binding.range, token) {
                return Err(errors::syntax::facts_range_invalid().error());
            }
        }
        if let Some(container) = &binding.container {
            retained_name(container, limits)?;
            if !containers
                .get(container.as_str())
                .is_some_and(|ranges| ranges.iter().any(|range| contains(*range, binding.range)))
            {
                if container != crate::ecmascript::GLOBAL_AUGMENTATION_NAME
                    || !matches!(
                        ShippedLanguage::from_language(&parts.language),
                        Some(ShippedLanguage::TypeScript | ShippedLanguage::TypeScriptTsx)
                    )
                {
                    return errors::syntax::facts_reference_invalid().fail();
                }
                let ranges = match &mut global_exports {
                    Some(ranges) => ranges,
                    empty @ None => {
                        let dialect = match ShippedLanguage::from_language(&parts.language) {
                            Some(ShippedLanguage::TypeScriptTsx) => crate::TypeScriptDialect::Tsx,
                            _ => crate::TypeScriptDialect::TypeScript,
                        };
                        empty.insert(crate::ecmascript::global_export_ranges(
                            dialect, source, limits,
                        )?)
                    }
                };
                if !ranges.contains(&binding.range) {
                    return errors::syntax::facts_reference_invalid().fail();
                }
            }
        }
        let form_valid = match binding.kind {
            crate::SyntaxExportKind::Named => binding.local.is_some() && binding.exported.is_some(),
            crate::SyntaxExportKind::All => {
                binding.source.is_some() && binding.local.is_none() && binding.exported.is_none()
            }
            crate::SyntaxExportKind::Namespace => {
                binding.source.is_some() && binding.exported.is_some() && binding.local.is_none()
            }
            crate::SyntaxExportKind::Default => {
                binding.source.is_none() || (binding.local.is_some() && binding.exported.is_none())
            }
        };
        if !form_valid {
            return Err(errors::syntax::facts_structure_invalid().error());
        }
    }
    Ok(())
}

fn grammar_syntax_element_kind(
    grammar: &'static tree_sitter::Language,
    name: &str,
) -> Option<&'static str> {
    let id = grammar.id_for_node_kind(name, true);
    grammar.node_kind_for_id(id).filter(|kind| *kind == name)
}

fn validate_macro_invocations(
    source: &str,
    limits: SyntaxLimits,
    parts: &SyntaxFactsParts,
) -> Result<(), RiftError> {
    let Some(invocations) = &parts.macro_invocations else {
        return Ok(());
    };
    if parts.language != ShippedLanguage::Rust.language() {
        return errors::syntax::facts_structure_invalid().fail();
    }
    let retained_count = invocations
        .iter()
        .try_fold(invocations.len(), |total, (_, modules, direct)| {
            total
                .checked_add(modules.len())?
                .checked_add(direct.as_ref().map_or(0, Vec::len))
        })
        .ok_or_else(|| errors::syntax::facts_count_exceeded().error())?;
    count(retained_count, limits)?;
    ordered(invocations.iter().map(|(range, _, _)| *range))?;
    let mut previous_end = 0;
    for (invocation, modules, direct) in invocations {
        count(modules.len(), limits)?;
        ordered(modules.iter().copied())?;
        range(source, *invocation)?;
        if invocation.start == invocation.end || invocation.start < previous_end {
            return errors::syntax::facts_range_invalid().fail();
        }
        let mut context = crate::document::rust_macros::Context::new(source, *invocation)
            .ok_or_else(|| errors::syntax::facts_range_invalid().error())?;
        let mut module_end = invocation.start;
        for module in modules {
            range(source, *module)?;
            if module.start < module_end
                || module.end > invocation.end
                || module.start == module.end
                || !context.direct(*module)
            {
                return errors::syntax::facts_range_invalid().fail();
            }
            module_end = module.end;
        }
        if let Some(direct) = direct {
            count(direct.len(), limits)?;
            ordered(direct.iter().copied())?;
            if !crate::document::rust_macros::direct_children_valid(
                source,
                *invocation,
                direct,
                limits.syntax_depth_max(),
            ) {
                return errors::syntax::facts_range_invalid().fail();
            }
        }
        previous_end = invocation.end;
    }
    Ok(())
}

fn validate_scope(
    source: &str,
    limits: SyntaxLimits,
    parts: &SyntaxFactsParts,
) -> Result<(), RiftError> {
    let Some(scopes) = &parts.scope else {
        return Ok(());
    };
    if parts.language != ShippedLanguage::Rust.language() {
        return errors::syntax::facts_structure_invalid().fail();
    }
    // The first row is the file, every other row an inline module body.
    if scopes.is_empty()
        || scopes.iter().enumerate().any(|(index, (place, _))| {
            (index == 0) != (*place == crate::document::ScopeRange::File)
        })
    {
        return errors::syntax::facts_range_invalid().fail();
    }
    let scope_count = scopes
        .iter()
        .try_fold(scopes.len(), |total, (_, children)| {
            total.checked_add(children.as_ref().map_or(0, Vec::len))
        })
        .ok_or_else(|| errors::syntax::facts_count_exceeded().error())?;
    let retained_count = parts
        .macro_invocations
        .as_ref()
        .map_or(Some(scope_count), |rows| {
            rows.iter().try_fold(
                scope_count.checked_add(rows.len())?,
                |total, (_, modules, children)| {
                    total
                        .checked_add(modules.len())?
                        .checked_add(children.as_ref().map_or(0, Vec::len))
                },
            )
        })
        .ok_or_else(|| errors::syntax::facts_count_exceeded().error())?;
    count(retained_count, limits)?;
    let resolve = |place: crate::document::ScopeRange| {
        place
            .resolve(source)
            .ok_or_else(|| errors::syntax::facts_range_invalid().error())
    };
    let resolved = scopes
        .iter()
        .map(|(place, _)| resolve(*place))
        .collect::<Result<Vec<_>, _>>()?;
    ordered(resolved.iter().copied())?;
    let mut enclosing = Vec::<ByteRange>::new();
    for (index, ((place, children), scope)) in scopes.iter().zip(resolved).enumerate() {
        range(source, scope)?;
        while enclosing
            .last()
            .is_some_and(|parent| parent.end <= scope.start)
        {
            enclosing.pop();
        }
        if index > 0
            && (enclosing
                .last()
                .is_none_or(|parent| scope.start <= parent.start || scope.end > parent.end)
                || !parts
                    .symbols
                    .iter()
                    .chain(&parts.left_out_symbols)
                    .any(|symbol| {
                        RustSymbolKind::Module.matches(symbol.kind)
                            && symbol.syntax_element_kind
                                == Some(RustGrammarSyntaxKind::ModItem.as_str())
                            && symbol.body_range == Some(scope)
                    }))
        {
            return errors::syntax::facts_range_invalid().fail();
        }
        if let Some(children) = children {
            if parts.has_errors {
                return errors::syntax::facts_structure_invalid().fail();
            }
            ordered(children.iter().copied())?;
            if !crate::document::rust_macros::scope_children_valid(
                source,
                *place,
                children,
                limits.syntax_depth_max(),
            ) {
                return errors::syntax::facts_range_invalid().fail();
            }
        }
        enclosing.push(scope);
        if enclosing.len() > limits.syntax_depth_max() {
            return errors::syntax::facts_count_exceeded().fail();
        }
    }
    Ok(())
}
