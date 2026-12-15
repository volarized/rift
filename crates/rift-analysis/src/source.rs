//! Source values shared by workspace and package analysis.

use std::sync::Arc;

pub use rift_core::FileKey;
use rift_core::{FileState, ProjectPath};
use rift_syntax::{SyntaxDocument, SyntaxFacts, SyntaxSymbol};

use crate::EnclosingDefinitions;

/// One immutable file enriched with syntax facts.
///
/// `Eq` is not derived: `syntax` carries [`SyntaxFacts`], which is not `Eq`.
#[derive(Debug, Clone, PartialEq)]
pub struct IndexedFile {
    path: ProjectPath,
    source: Arc<String>,
    file_key: FileKey,
    executable: bool,
    syntax: Arc<SyntaxFacts>,
    /// Each declaration's complete span, keyed by its position in `syntax`'s symbols.
    declarations: EnclosingDefinitions<usize>,
}

impl IndexedFile {
    /// Constructs an indexed file from its captured source and syntax facts.
    #[must_use]
    pub fn new(
        path: ProjectPath,
        source: Arc<String>,
        file_key: FileKey,
        executable: bool,
        syntax: SyntaxDocument,
    ) -> Self {
        Self::new_with_shared_syntax(path, source, file_key, executable, syntax.into_facts())
    }

    /// Constructs an indexed file from captured source and shared syntax facts.
    #[must_use]
    pub fn new_with_shared_syntax(
        path: ProjectPath,
        source: Arc<String>,
        file_key: FileKey,
        executable: bool,
        syntax: Arc<SyntaxFacts>,
    ) -> Self {
        let declarations = EnclosingDefinitions::new(
            syntax
                .symbols()
                .iter()
                .enumerate()
                .filter(|(_, symbol)| !symbol.is_package_binding())
                .map(|(position, symbol)| (symbol.range.start, symbol.range.end, position)),
        );
        Self {
            path,
            source,
            file_key,
            executable,
            syntax,
            declarations,
        }
    }

    /// Returns project-relative path.
    #[must_use]
    pub const fn path(&self) -> &ProjectPath {
        &self.path
    }

    /// Returns complete UTF-8 source.
    #[must_use]
    pub fn source(&self) -> &str {
        &self.source
    }

    /// Returns shared source content for an owner that retains it.
    #[must_use]
    pub fn source_content(&self) -> &Arc<String> {
        &self.source
    }

    /// Returns the identity key of the bytes this file was indexed from.
    #[must_use]
    pub const fn file_key(&self) -> &FileKey {
        &self.file_key
    }

    /// Returns the file's source under its identity key, as its syntax facts were parsed.
    #[must_use]
    pub fn syntax_source(&self) -> rift_syntax::SyntaxSource<'_> {
        rift_syntax::SyntaxSource {
            path: &self.path,
            text: &self.source,
            identity: Some(&self.file_key),
        }
    }

    /// Returns the captured file key and executable state.
    #[must_use]
    pub fn file_state(&self) -> FileState {
        self.file_key.file_state(self.executable)
    }

    /// Whether this file was executable when the index captured it.
    #[must_use]
    pub const fn executable(&self) -> bool {
        self.executable
    }

    /// Returns syntax facts without the complete syntax element table.
    #[must_use]
    pub fn syntax(&self) -> &SyntaxFacts {
        &self.syntax
    }

    /// Returns shared syntax facts for an owner that retains them.
    #[must_use]
    pub fn syntax_facts(&self) -> &Arc<SyntaxFacts> {
        &self.syntax
    }

    /// The smallest declaration whose complete span, attached documentation and
    /// attributes included, contains `start..end`, or `None` outside every declaration.
    ///
    /// The spans are sorted once when the file is indexed, so one lookup costs the
    /// nesting depth at `start` rather than the file's declaration count.
    #[must_use]
    pub fn enclosing_symbol(&self, start: u64, end: u64) -> Option<&SyntaxSymbol> {
        self.declarations
            .resolve(start, end)
            .and_then(|position| self.syntax.symbols().get(*position))
    }
}

impl get_size2::GetSize for IndexedFile {
    fn get_size(&self) -> usize {
        std::mem::size_of::<Self>().saturating_add(get_size2::GetSize::get_heap_size(self))
    }

    fn get_size_with_tracker<T: get_size2::GetSizeTracker>(&self, tracker: T) -> (usize, T) {
        let (heap, tracker) = get_size2::GetSize::get_heap_size_with_tracker(self, tracker);
        (std::mem::size_of::<Self>().saturating_add(heap), tracker)
    }

    fn get_heap_size_with_tracker<T: get_size2::GetSizeTracker>(
        &self,
        mut tracker: T,
    ) -> (usize, T) {
        let mut bytes: usize = 4 * std::mem::size_of::<usize>();
        let (field, next) = get_size2::GetSize::get_heap_size_with_tracker(&self.path, tracker);
        bytes = bytes.saturating_add(field);
        tracker = next;
        let (field, next) = get_size2::GetSize::get_heap_size_with_tracker(&self.source, tracker);
        bytes = bytes.saturating_add(field);
        tracker = next;
        let (field, next) = get_size2::GetSize::get_heap_size_with_tracker(&self.file_key, tracker);
        bytes = bytes.saturating_add(field);
        tracker = next;
        let (field, next) = get_size2::GetSize::get_heap_size_with_tracker(&self.syntax, tracker);
        bytes = bytes.saturating_add(field);
        tracker = next;
        let (field, next) =
            get_size2::GetSize::get_heap_size_with_tracker(&self.declarations, tracker);
        bytes = bytes.saturating_add(field);
        tracker = next;
        (bytes, tracker)
    }
}

#[cfg(test)]
mod tests {
    use rift_core::ProjectPath;
    use rift_syntax::{SyntaxLimits, SyntaxSource, registry};

    use super::*;

    #[test]
    fn indexed_file_keeps_the_existing_rust_enclosing_owner() {
        let fixture_file_key_1 = rift_core::FileKey::released(
            concat!(
                module_path!(),
                "::indexed_file_keeps_the_existing_rust_enclosing_owner"
            )
            .to_owned(),
            "1".to_owned(),
            "source".to_owned(),
        );

        let path = ProjectPath::new("src/lib.rs").expect("valid source path");
        let source = "pub fn choose() -> u8 { let local = 3; local }";
        let document = registry::provider_for_extension("rs")
            .expect("Rust provider")
            .analyze(
                SyntaxSource {
                    path: &path,
                    text: source,
                    identity: Some(&fixture_file_key_1),
                },
                SyntaxLimits::default(),
            )
            .expect("Rust source parses");
        let local = document
            .symbols()
            .iter()
            .find(|symbol| symbol.is_rust_local_binding())
            .expect("retained package candidate")
            .item_range;
        let file = IndexedFile::new(
            path,
            Arc::new(source.to_owned()),
            fixture_file_key_1.clone(),
            false,
            document,
        );
        assert_eq!(
            file.enclosing_symbol(local.start, local.end)
                .expect("existing owner")
                .name,
            "choose"
        );
    }

    #[test]
    fn indexed_file_keeps_declaration_syntax_element_fact_without_full_syntax_element_rows() {
        let fixture_file_key_1 = rift_core::FileKey::released(
            concat!(module_path!(), "::indexed_file_keeps_declaration_syntax_element_fact_without_full_syntax_element_rows").to_owned(),
            "1".to_owned(), "source".to_owned(),
        );

        let path = ProjectPath::new("src/lib.rs").expect("valid source path");
        let source = "pub fn beacon() {}\n";
        let document = registry::provider_for_extension("rs")
            .expect("Rust provider")
            .analyze(
                SyntaxSource {
                    path: &path,
                    text: source,
                    identity: Some(&fixture_file_key_1),
                },
                SyntaxLimits::default(),
            )
            .expect("Rust source parses");
        let symbol_range = document.symbols()[0].range;
        let expected_kind = document
            .syntax_elements()
            .iter()
            .find(|syntax_element| syntax_element.range == symbol_range)
            .map(|syntax_element| syntax_element.kind);
        assert!(
            expected_kind.is_some(),
            "fixture declaration has syntax element"
        );

        let file = IndexedFile::new(
            path,
            Arc::new(source.to_owned()),
            fixture_file_key_1.clone(),
            false,
            document,
        );

        assert_eq!(
            file.syntax().symbols()[0].syntax_element_kind,
            expected_kind
        );
    }
}
