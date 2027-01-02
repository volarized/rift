//! Source values shared by workspace and package analysis.

use std::sync::Arc;

pub use rift_core::FileKey;
use rift_core::{FileState, ProjectPath};
use rift_syntax::{EditShift, SyntaxDocument, SyntaxFacts, SyntaxSymbol};

use crate::EnclosingDefinitions;

/// Shared resolver inputs under which a stored file pass was derived.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StaticReplayContext {
    /// Resolver language after dialect normalization.
    pub language: rift_syntax::ShippedLanguage,
    /// Ordered structural resolver inputs, shared by every file in this context.
    pub bytes: Arc<[u8]>,
}

/// One stored file pass and its shared resolver inputs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StaticReplayArtifact {
    /// Resolver inputs stored once for all files using them.
    pub context: Arc<StaticReplayContext>,
    /// Checked per-file input witnesses and derived rows.
    pub bytes: Arc<[u8]>,
}

impl StaticReplayArtifact {
    /// Maximum bytes of the encoded file pass before compression.
    pub const BYTES_MAX: usize = 16 << 20;
}

/// Loads a file pass only from storage with exactly these structural resolver inputs.
pub type StaticReplaySource<'a> =
    dyn Fn(&ProjectPath, &Arc<StaticReplayContext>) -> Option<Arc<[u8]>> + Sync + 'a;

/// The shift from an earlier version of a Rust file to its present one when they differ by an
/// edit inside one function body (`SyntaxFacts::body_edit`). Each version is its facts and the
/// text they were parsed from.
///
/// The preparation of the modules, the namespace tables and the replay each ask this of an
/// edited file. The present facts keep the answer, so the two versions are compared once.
pub(crate) fn body_edit(
    (before, old): (&Arc<SyntaxFacts>, &str),
    (now, new): (&SyntaxFacts, &str),
) -> Option<EditShift> {
    now.body_edit_from(before, || {
        #[cfg(test)]
        tests::count_compared_body(now);
        before.body_edit(old, now, new)
    })
}

/// One immutable file enriched with syntax facts.
///
/// `Eq` is not derived: `syntax` carries [`SyntaxFacts`], which is not `Eq`.
#[derive(Debug, Clone, PartialEq)]
pub struct IndexedFile {
    source_map: Option<Arc<rift_protocol::index::SourceByteMap>>,
    path: ProjectPath,
    source: Arc<String>,
    file_key: FileKey,
    capture_identity: Option<rift_protocol::file_identity::FileIdentity>,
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
        let syntax = syntax.at_component_path(&path, &source);
        let declarations = EnclosingDefinitions::new(
            syntax
                .symbols()
                .iter()
                .enumerate()
                .filter(|(_, symbol)| !symbol.is_package_binding())
                .map(|(position, symbol)| (symbol.range.start, symbol.range.end, position)),
        );
        let source_map =
            rift_core::source_text::byte_map(std::path::Path::new(path.as_str()), &source)
                .ok()
                .flatten()
                .map(Arc::new);
        Self {
            source_map,
            path,
            source,
            capture_identity: file_key.capture_identity(),
            file_key,
            executable,
            syntax,
            declarations,
        }
    }

    /// The Git or stat identity retained with the parsed source, when capture supplied one.
    #[must_use]
    pub fn capture_identity(&self) -> Option<rift_protocol::file_identity::FileIdentity> {
        self.capture_identity
    }

    /// Retains a new raw capture while sharing the source and its parser identity.
    #[must_use]
    pub const fn with_capture_identity(
        mut self,
        identity: Option<rift_protocol::file_identity::FileIdentity>,
    ) -> Self {
        self.capture_identity = identity;
        self
    }

    /// Returns project-relative path.
    #[must_use]
    pub const fn path(&self) -> &ProjectPath {
        &self.path
    }

    /// The translation shared by answers that keep this file's decoded text.
    #[must_use]
    pub fn source_byte_map(&self) -> Option<Arc<rift_protocol::index::SourceByteMap>> {
        self.source_map.clone()
    }

    /// Maps a syntax span to the original file. Syntax spans always start and end
    /// on character boundaries of the captured text.
    ///
    /// # Panics
    /// Panics if a mapped range is outside the text or splits a character.
    #[must_use]
    pub fn original_range(
        &self,
        range: rift_protocol::read::TextRange,
    ) -> rift_protocol::read::TextRange {
        match &self.source_map {
            Some(map) => map
                .original_range(&range)
                .expect("syntax range in captured text"),
            None => range,
        }
    }

    /// Converts the range on an address back for slicing the analysis text.
    #[must_use]
    pub fn decoded_range(
        &self,
        range: &rift_protocol::read::TextRange,
    ) -> Option<rift_protocol::read::TextRange> {
        match &self.source_map {
            Some(map) => map.decoded_range(range),
            None => Some(range.clone()),
        }
    }

    /// The length returned by a whole-file byte read.
    #[must_use]
    pub fn original_len(&self) -> u64 {
        self.source_map
            .as_ref()
            .map_or(self.source.len() as u64, |map| map.original_bytes)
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
        if let Some(map) = &self.source_map {
            bytes =
                bytes.saturating_add(usize::try_from(map.charged_bytes()).unwrap_or(usize::MAX));
        }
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
pub(crate) mod tests {
    use std::collections::BTreeMap;
    use std::sync::Mutex;

    use rift_core::ProjectPath;
    use rift_syntax::{SyntaxLimits, SyntaxSource, registry};

    use super::*;

    /// How often a version was compared with an earlier one, by the address of its facts.
    static COMPARED_BODIES: Mutex<BTreeMap<usize, usize>> = Mutex::new(BTreeMap::new());

    fn address(now: &SyntaxFacts) -> usize {
        std::ptr::from_ref(now) as usize
    }

    pub(super) fn count_compared_body(now: &SyntaxFacts) {
        let mut compared = COMPARED_BODIES.lock().expect("compared bodies");
        *compared.entry(address(now)).or_default() += 1;
    }

    /// The count for the facts at the address of `now`, which other facts may have had before.
    pub(crate) fn compared_bodies(now: &SyntaxFacts) -> usize {
        let compared = COMPARED_BODIES.lock().expect("compared bodies");
        compared.get(&address(now)).copied().unwrap_or_default()
    }

    pub(crate) fn capture_identity(
        text: &str,
        observed: &str,
    ) -> Option<rift_protocol::file_identity::FileIdentity> {
        use rift_protocol::file_identity::{FileIdentity, GitBlobId};
        use std::sync::OnceLock;
        static BLOBS: OnceLock<Mutex<BTreeMap<String, GitBlobId>>> = OnceLock::new();
        if text != observed {
            return None;
        }
        let mut blobs = BLOBS
            .get_or_init(Mutex::default)
            .lock()
            .expect("fixture captures");
        let ordinal = u64::try_from(blobs.len() + 1).expect("fixture ordinal");
        let id = *blobs.entry(text.to_owned()).or_insert_with(|| {
            let mut bytes = [0; 20];
            bytes[..8].copy_from_slice(&ordinal.to_le_bytes());
            GitBlobId::from_bytes(bytes)
        });
        Some(FileIdentity::Blob {
            id,
            length: u64::try_from(text.len()).expect("fixture length"),
        })
    }

    pub(crate) fn captured_source<'a>(
        path: &'a ProjectPath,
        text: &'a str,
    ) -> crate::PackageSource<'a> {
        crate::PackageSource::new(path, text).with_identity(Box::leak(Box::new(
            rift_core::FileKey::captured(
                std::path::Path::new(path.as_str()),
                capture_identity(text, text).expect("fixture identity"),
            ),
        )))
    }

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
        assert_eq!(file.file_key(), &fixture_file_key_1);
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
