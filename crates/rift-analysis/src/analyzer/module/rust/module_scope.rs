//! The authored module scope and bound names of a file's `use` declarations.

use std::collections::BTreeMap;

use rift_protocol::identity::SymbolFqdn;
use rift_syntax::{
    ByteRange, RustKeyword, RustSymbolKind, StaticBindingKind, StaticRustUse, SyntaxSymbol,
};

use super::{macros, source_identifier};
use crate::analyzer::module::SelectedFile;

/// Shared scope lookup for reexports and implementation imports; block scopes stay out.
pub(super) struct ModuleScope<'a> {
    namespace: &'a [String],
    file: Option<ByteRange>,
    modules: BTreeMap<ByteRange, Vec<String>>,
    bindings: BTreeMap<ByteRange, ByteRange>,
}

impl<'a> ModuleScope<'a> {
    pub(super) fn new(
        file: &SelectedFile<'_>,
        namespace: &'a [String],
        anchors: &BTreeMap<String, SymbolFqdn>,
    ) -> Self {
        let modules = module_items(file)
            .filter(|symbol| RustSymbolKind::Module.matches(symbol.kind))
            .filter_map(|symbol| {
                Some((
                    symbol.body_range?,
                    anchors.get(&symbol.qualified_name)?.qualified_path(),
                ))
            })
            .collect();
        let bindings = file
            .syntax
            .static_facts()
            .into_iter()
            .flat_map(rift_syntax::StaticFacts::bindings)
            .filter_map(|binding| match binding.kind {
                StaticBindingKind::RustUse { path } => Some((path, binding.name)),
                _ => None,
            })
            .collect();
        Self {
            namespace,
            file: file_scope(file.source),
            modules,
            bindings,
        }
    }

    pub(super) const fn file_scope(&self) -> Option<ByteRange> {
        self.file
    }

    pub(super) fn module_of(&self, scope: ByteRange) -> Option<&[String]> {
        if self.file == Some(scope) {
            Some(self.namespace)
        } else {
            self.modules.get(&scope).map(Vec::as_slice)
        }
    }

    pub(super) fn name(&self, source: &str, imported: &StaticRustUse) -> Option<String> {
        self.bindings
            .get(&imported.range)
            .and_then(|range| macros::text_range(source, *range))
            .and_then(source_identifier)
    }
}

/// The declarations whose innermost scope is the file or an inline module's body. A block
/// of a function, constant, static, or any other declaration holds the rest.
pub(super) fn module_items<'source>(
    file: &SelectedFile<'source>,
) -> impl Iterator<Item = &'source SyntaxSymbol> {
    let mut enclosing = Vec::<&SyntaxSymbol>::new();
    file.syntax.symbols().iter().filter(move |symbol| {
        while enclosing
            .last()
            .is_some_and(|parent| parent.item_range.end <= symbol.item_range.start)
        {
            enclosing.pop();
        }
        let item = enclosing
            .iter()
            .all(|parent| RustSymbolKind::Module.matches(parent.kind));
        enclosing.push(symbol);
        item
    })
}

/// The range `use` declarations outside every inline module apply to: the file from its
/// first token on.
pub(crate) fn file_scope(source: &str) -> Option<ByteRange> {
    let written =
        source.trim_start_matches(|first: char| first.is_whitespace() || first == '\u{feff}');
    Some(ByteRange {
        start: u64::try_from(source.len() - written.len()).ok()?,
        end: u64::try_from(source.len()).ok()?,
    })
}

/// Normalized use-path segments, retaining the leading global qualifier separately.
pub(super) struct ImportSegments {
    pub(super) segments: Vec<String>,
    pub(super) global: bool,
}

pub(super) fn import_segments(
    file: &SelectedFile<'_>,
    ranges: &[ByteRange],
) -> Option<ImportSegments> {
    let mut segments = Vec::new();
    let mut global = false;
    for range in ranges {
        let mut text = String::new();
        if !rift_syntax::tokens(file.source, *range, file.syntax.syntax_limits()?, |token| {
            if let Some(token) = macros::text_range(file.source, token) {
                text.push_str(token);
                true
            } else {
                false
            }
        }) {
            return None;
        }
        global |= text.starts_with("::");
        for segment in text.trim_start_matches("::").split("::") {
            segments.push(source_identifier(segment)?);
        }
    }
    if segments.len() > 1
        && segments
            .last()
            .is_some_and(|last| RustKeyword::SelfValue.matches(last))
    {
        segments.pop();
    }
    Some(ImportSegments { segments, global })
}
