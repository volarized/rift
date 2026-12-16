//! Validates explicit source sets without source acquisition or filesystem access.

use std::collections::BTreeSet;
use std::sync::Arc;
#[cfg(feature = "collector")]
use std::sync::Weak;

use rift_core::{ProjectPath, SourceUnitId};
use rift_protocol::documentation::NOTEBOOK_CELL_ID_BYTES_MAX;
use rift_protocol::documentation::{
    DocumentationContentIdentity, DocumentationSelectionReason, DocumentationSource,
    DocumentationSourceFormat, DocumentationSourceIdentity, NotebookCellIdentity,
};
use rift_protocol::read::{Language, SourceKind, SourceLocationKind};

use rift_error::{RiftError, errors};

pub(super) fn slice<'a>(
    text: &'a str,
    range: &rift_protocol::read::TextRange,
) -> Result<&'a str, RiftError> {
    let start = usize::try_from(range.start).map_err(|_| {
        errors::analysis::documentation_range_invalid()
            .field("range")
            .error()
    })?;
    let end = usize::try_from(range.end).map_err(|_| {
        errors::analysis::documentation_range_invalid()
            .field("range")
            .error()
    })?;
    text.get(start..end).ok_or_else(|| {
        errors::analysis::documentation_range_invalid()
            .field("range")
            .error()
    })
}

/// One selected source record paired with the bytes it describes.
#[derive(Clone, Debug)]
pub struct DocumentationInput<'source> {
    source: DocumentationSource,
    text: &'source str,
    captured_identity: rift_core::FileKey,
    #[cfg(feature = "collector")]
    syntax: Option<Arc<rift_syntax::SyntaxFacts>>,
    chunks: Arc<[rift_protocol::documentation::DocumentationChunk]>,
    #[cfg(feature = "collector")]
    receipt: Option<SourceReceipt>,
}

impl<'source> DocumentationInput<'source> {
    /// Validates source facts against the caller's exact bytes and captured file key.
    ///
    /// This function performs no I/O. Notebook cell ranges address decoded cell bytes;
    /// their physical ranges address original JSON tokens and are checked for ordering.
    ///
    /// # Errors
    ///
    /// Returns a typed refusal for invalid identities, origins, formats, or bounds.
    pub fn new(
        source: DocumentationSource,
        text: &'source str,
        captured_identity: rift_core::FileKey,
    ) -> Result<Self, RiftError> {
        validate_source(&source, text)?;
        Ok(Self {
            source,
            text,
            captured_identity,
            #[cfg(feature = "collector")]
            syntax: None,
            chunks: Arc::from([]),
            #[cfg(feature = "collector")]
            receipt: None,
        })
    }

    /// Returns the accepted source facts.
    #[must_use]
    pub const fn source(&self) -> &DocumentationSource {
        &self.source
    }

    /// Returns the captured file key supplied by the source adapter.
    #[must_use]
    pub fn captured_identity(&self) -> rift_core::FileKey {
        self.captured_identity.clone()
    }

    /// Returns unmodified bytes as UTF-8 text.
    #[must_use]
    pub const fn text(&self) -> &'source str {
        self.text
    }

    /// Reuses facts from the syntax pass that owns this source's declarations.
    #[cfg(feature = "collector")]
    ///
    /// # Errors
    ///
    /// Returns a refusal if source path, language, or bytes do not match syntax facts.
    pub fn with_syntax(self, syntax: &rift_syntax::SyntaxDocument) -> Result<Self, RiftError> {
        self.with_syntax_facts(syntax.path(), syntax.shared_facts())
    }

    /// Reuses indexed facts after validating their path and exact source bytes.
    #[cfg(feature = "collector")]
    ///
    /// # Errors
    ///
    /// Returns a refusal if source path, language, or bytes do not match syntax facts.
    pub fn with_indexed_syntax(
        self,
        path: &ProjectPath,
        syntax: &Arc<rift_syntax::SyntaxFacts>,
    ) -> Result<Self, RiftError> {
        self.with_syntax_facts(path, Arc::clone(syntax))
    }

    #[cfg(feature = "collector")]
    fn with_syntax_facts(
        mut self,
        path: &ProjectPath,
        syntax: Arc<rift_syntax::SyntaxFacts>,
    ) -> Result<Self, RiftError> {
        if !syntax_matches_source(
            &self.source,
            self.text,
            &self.captured_identity,
            path,
            &syntax,
        ) {
            return errors::analysis::documentation_format_invalid()
                .field("syntax_source")
                .fail();
        }
        self.syntax = Some(syntax);
        Ok(self)
    }

    /// Records the existing baseline content partition for this owner.
    ///
    /// # Errors
    ///
    /// Refuses gaps, overlapping ranges, duplicate identities, or incomplete partitions.
    pub fn with_chunks(
        mut self,
        chunks: Vec<rift_protocol::documentation::DocumentationChunk>,
    ) -> Result<Self, RiftError> {
        let mut end = 0;
        let mut identities = BTreeSet::new();
        for chunk in &chunks {
            let accepted_identity = rift_ranking::DocumentIdentity::new(&chunk.identity).is_ok()
                && identities.insert(&chunk.identity);
            let start = usize::try_from(chunk.range.start).ok();
            let stop = usize::try_from(chunk.range.end).ok();
            let valid_range = chunk.range.start == end
                && chunk.range.end > end
                && chunk.range.end <= self.source.byte_length;
            let valid_boundary = start.is_some_and(|offset| self.text.is_char_boundary(offset))
                && stop.is_some_and(|offset| self.text.is_char_boundary(offset));
            if !accepted_identity || !valid_range || !valid_boundary {
                return errors::analysis::documentation_range_invalid()
                    .field("chunks")
                    .fail();
            }
            end = chunk.range.end;
        }
        if end != self.source.byte_length {
            return errors::analysis::documentation_range_invalid()
                .field("chunks")
                .fail();
        }
        self.chunks = chunks.into();
        Ok(self)
    }

    #[cfg(feature = "collector")]
    pub(super) fn syntax(&self) -> Option<&rift_syntax::SyntaxFacts> {
        self.syntax.as_deref()
    }

    #[cfg(feature = "collector")]
    pub(super) fn shared_syntax(&self) -> Option<&Arc<rift_syntax::SyntaxFacts>> {
        self.syntax.as_ref()
    }

    #[cfg(feature = "collector")]
    pub(super) fn chunks(&self) -> &[rift_protocol::documentation::DocumentationChunk] {
        &self.chunks
    }

    /// Captures the shared bytes and partition policy that established the input metadata.
    /// The collection can reuse this input while the caller still owns these exact bytes.
    #[cfg(feature = "collector")]
    #[must_use]
    pub fn with_shared_text(mut self, text: &Arc<String>, chunk_bytes: usize) -> Self {
        if std::ptr::eq(self.text, text.as_str()) {
            self.receipt = Some(SourceReceipt {
                text: Arc::downgrade(text),
                chunk_bytes,
            });
        }
        self
    }

    #[cfg(feature = "collector")]
    pub(super) fn prepared(&self, remaining: usize) -> Option<(PreparedInput, usize)> {
        let receipt = self.receipt.clone()?;
        let mut bytes = std::mem::size_of_val(self.chunks.as_ref())
            .saturating_add(2 * std::mem::size_of::<usize>());
        for chunk in self.chunks.iter() {
            bytes = bytes.saturating_add(chunk.identity.capacity());
            if bytes > remaining {
                return None;
            }
        }
        if bytes > remaining {
            return None;
        }
        Some((
            PreparedInput {
                captured_identity: self.captured_identity.clone(),
                chunks: Arc::clone(&self.chunks),
                syntax: self.syntax.as_ref().map(Arc::downgrade),
                receipt,
            },
            bytes,
        ))
    }
}

#[cfg(feature = "collector")]
#[derive(Clone, Debug)]
struct SourceReceipt {
    text: Weak<String>,
    chunk_bytes: usize,
}

#[cfg(feature = "collector")]
#[derive(Debug)]
pub(super) struct PreparedInput {
    captured_identity: rift_core::FileKey,
    chunks: Arc<[rift_protocol::documentation::DocumentationChunk]>,
    syntax: Option<Weak<rift_syntax::SyntaxFacts>>,
    receipt: SourceReceipt,
}

#[cfg(feature = "collector")]
impl PreparedInput {
    pub(super) fn reuse<'source>(
        &self,
        source: &DocumentationSource,
        text: &'source Arc<String>,
        syntax: Option<&Arc<rift_syntax::SyntaxFacts>>,
        format: DocumentationSourceFormat,
        chunk_bytes: usize,
    ) -> Option<DocumentationInput<'source>> {
        if source.format != format
            || self.receipt.chunk_bytes != chunk_bytes
            || !std::ptr::eq(self.receipt.text.as_ptr(), Arc::as_ptr(text))
        {
            return None;
        }
        match (&self.syntax, syntax) {
            (None, None) => {}
            (Some(old), Some(new)) if std::ptr::eq(old.as_ptr(), Arc::as_ptr(new)) => {}
            _ => return None,
        }
        Some(DocumentationInput {
            source: source.clone(),
            captured_identity: self.captured_identity.clone(),
            chunks: Arc::clone(&self.chunks),
            text: text.as_str(),
            syntax: syntax.cloned(),
            receipt: Some(self.receipt.clone()),
        })
    }

    pub(super) fn retained_material<T: get_size2::GetSizeTracker>(&self, tracker: T) -> (usize, T) {
        use get_size2::GetSize;
        rift_protocol::retained_arc_material(&self.chunks, tracker, |chunks, tracker| {
            chunks
                .iter()
                .fold((0_usize, tracker), |(size, tracker), chunk| {
                    let (heap, tracker) = chunk.get_heap_size_with_tracker(tracker);
                    (size.saturating_add(heap), tracker)
                })
        })
    }
}

#[cfg(feature = "collector")]
fn syntax_matches_source(
    source: &DocumentationSource,
    text: &str,
    identity: &rift_core::FileKey,
    path: &ProjectPath,
    syntax: &rift_syntax::SyntaxFacts,
) -> bool {
    let Ok(source_path) = source_file_path(source) else {
        return false;
    };
    path == &source_path
        && source
            .language
            .as_ref()
            .is_none_or(|language| language == syntax.language())
        && syntax.parsed_from(rift_syntax::SyntaxSource {
            path,
            text,
            identity: Some(identity),
        })
}

/// A validated source set sorted by canonical content identity.
#[derive(Debug)]
pub struct DocumentationSourceSet<'source> {
    sources: Vec<DocumentationInput<'source>>,
}

impl<'source> DocumentationSourceSet<'source> {
    /// Sorts sources by identity and refuses duplicate source identities.
    ///
    /// Work is O(n log n) in the number of selected sources.
    /// Empty source sets are accepted.
    ///
    /// # Errors
    ///
    /// Returns a typed refusal for duplicate source identities.
    pub fn new(mut sources: Vec<DocumentationInput<'source>>) -> Result<Self, RiftError> {
        sources.sort_by(|left, right| left.source.identity.cmp(&right.source.identity));
        let mut previous = None;
        for source in &sources {
            if previous == Some(&source.source.identity) {
                return errors::analysis::documentation_duplicate_source()
                    .field("identity")
                    .fail();
            }
            previous = Some(&source.source.identity);
        }
        Ok(Self { sources })
    }

    /// Returns selected sources in canonical identity order.
    #[must_use]
    pub fn sources(&self) -> &[DocumentationInput<'source>] {
        &self.sources
    }
}

fn validate_source(source: &DocumentationSource, text: &str) -> Result<(), RiftError> {
    validate_source_metadata(source)?;
    let length_matches = source.byte_length == text.len() as u64;
    match () {
        () if !length_matches => errors::analysis::documentation_range_invalid()
            .field("byte_length")
            .fail(),
        () => Ok(()),
    }
}

pub(super) fn validate_source_metadata(source: &DocumentationSource) -> Result<(), RiftError> {
    validate_identity(&source.identity)?;
    validate_origin(source)?;
    validate_format(source)?;
    validate_selection(source)?;
    validate_license(source)?;
    let language_valid = source.language.as_ref().is_none_or(|language| {
        Language::from_identity_segment(&language.identity_segment()).is_ok()
    });
    if !language_valid {
        return errors::analysis::documentation_format_invalid()
            .field("source.language")
            .fail();
    }
    validate_physical_ranges(source)
}

pub(super) fn validate_identity(identity: &DocumentationContentIdentity) -> Result<(), RiftError> {
    let accepted = match &identity.source {
        DocumentationSourceIdentity::Project { path } => {
            !path.0.is_empty() && ProjectPath::new(&path.0).is_ok()
        }
        DocumentationSourceIdentity::Package { unit } => SourceUnitId::parse(unit.as_str()).is_ok(),
    };
    if !accepted {
        return errors::analysis::documentation_identity_invalid()
            .field("source")
            .fail();
    }
    let Some(cell) = &identity.cell else {
        return Ok(());
    };
    if let NotebookCellIdentity::Authored { id } = &cell.identity {
        let valid_length = !id.is_empty() && id.len() <= NOTEBOOK_CELL_ID_BYTES_MAX as usize;
        let valid_characters = id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-_".contains(&byte));
        if !valid_length || !valid_characters {
            return errors::analysis::documentation_notebook_invalid()
                .field("cell.identity")
                .fail();
        }
    }
    Ok(())
}

fn validate_origin(source: &DocumentationSource) -> Result<(), RiftError> {
    let origin = &source.origin;
    let authored_location =
        origin.source_kind != SourceKind::Synthetic && origin.location.is_some();
    let synthetic_location =
        origin.source_kind == SourceKind::Synthetic && origin.location.is_none();
    let package_location = matches!(
        origin.location,
        Some(SourceLocationKind::Project | SourceLocationKind::Dependency)
    );
    let package_required = origin.location == Some(SourceLocationKind::Dependency);
    let runtime_location = origin.location == Some(SourceLocationKind::Stdlib);
    if !(authored_location || synthetic_location)
        || (origin.package.is_some() && !package_location)
        || (package_required && origin.package.is_none())
        || (origin.runtime.is_some() && !runtime_location)
        || (runtime_location && origin.runtime.is_none())
        || (origin.package.is_some() && origin.runtime.is_some())
    {
        return errors::analysis::documentation_origin_invalid()
            .field("origin")
            .fail();
    }
    match &source.identity.source {
        DocumentationSourceIdentity::Project { .. }
            if origin.location != Some(SourceLocationKind::Project) =>
        {
            errors::analysis::documentation_origin_invalid()
                .field("origin.location")
                .fail()
        }
        DocumentationSourceIdentity::Package { .. }
            if !matches!(
                origin.location,
                Some(SourceLocationKind::Dependency | SourceLocationKind::Stdlib)
            ) =>
        {
            errors::analysis::documentation_origin_invalid()
                .field("origin.location")
                .fail()
        }
        DocumentationSourceIdentity::Package { unit } => validate_package_origin(unit, source),
        DocumentationSourceIdentity::Project { .. } => Ok(()),
    }
}

fn validate_selection(source: &DocumentationSource) -> Result<(), RiftError> {
    use DocumentationSelectionReason as Selection;
    let valid = match source.selection {
        Selection::Workspace => {
            matches!(
                &source.identity.source,
                DocumentationSourceIdentity::Project { .. }
            ) && source.format != DocumentationSourceFormat::AttachedComment
        }
        Selection::PackageArchive | Selection::CloudResolver => {
            matches!(
                &source.identity.source,
                DocumentationSourceIdentity::Package { .. }
            ) && source.format != DocumentationSourceFormat::AttachedComment
        }
        Selection::AttachedComment => source.format == DocumentationSourceFormat::AttachedComment,
    };
    if valid {
        Ok(())
    } else {
        errors::analysis::documentation_origin_invalid()
            .field("selection")
            .fail()
    }
}

fn validate_package_origin(
    unit: &rift_protocol::read::SourceAddress,
    source: &DocumentationSource,
) -> Result<(), RiftError> {
    let parsed = SourceUnitId::parse(unit.as_str()).map_err(|_| {
        errors::analysis::documentation_identity_invalid()
            .field("source.unit")
            .error()
    })?;
    let owner = match (&source.origin.package, &source.origin.runtime) {
        (Some(package), None) => package.namespace(),
        (None, Some(runtime)) => runtime.namespace(),
        _ => {
            return errors::analysis::documentation_origin_invalid()
                .field("origin")
                .fail();
        }
    };
    let owner = owner.map_err(|_| {
        errors::analysis::documentation_origin_invalid()
            .field("origin")
            .error()
    })?;
    if parsed.source_owner() != Some(&owner.address_namespace()) {
        return errors::analysis::documentation_origin_invalid()
            .field("origin")
            .fail();
    }
    let path = parsed.key().as_str();
    ProjectPath::new(path).map_err(|_| {
        errors::analysis::documentation_identity_invalid()
            .field("source.unit")
            .error()
    })?;
    if path.is_empty() {
        return errors::analysis::documentation_identity_invalid()
            .field("source.unit")
            .fail();
    }
    Ok(())
}

fn validate_format(source: &DocumentationSource) -> Result<(), RiftError> {
    let path = source_path(&source.identity)?;
    let extension = path.rsplit_once('.').map_or("", |(_, extension)| extension);
    let accepted = match source.format {
        DocumentationSourceFormat::Markdown => {
            ["md", "markdown"].contains(&extension) && source.media_type == "text/markdown"
        }
        DocumentationSourceFormat::Mdx => extension == "mdx" && source.media_type == "text/mdx",
        DocumentationSourceFormat::RestructuredText => {
            extension == "rst" && source.media_type == "text/x-rst"
        }
        DocumentationSourceFormat::Text => extension == "txt" && source.media_type == "text/plain",
        DocumentationSourceFormat::Notebook => {
            extension == "ipynb" && source.media_type == "application/x-ipynb+json"
        }
        DocumentationSourceFormat::AttachedComment => {
            source.media_type == "text/markdown" || source.media_type == "text/plain"
        }
    };
    if !accepted {
        return errors::analysis::documentation_format_invalid()
            .field("format")
            .fail();
    }
    let cell_accepted =
        source.identity.cell.is_some() == (source.format == DocumentationSourceFormat::Notebook);
    if !cell_accepted {
        return errors::analysis::documentation_notebook_invalid()
            .field("cell")
            .fail();
    }
    Ok(())
}

pub(super) fn source_path(identity: &DocumentationContentIdentity) -> Result<String, RiftError> {
    match &identity.source {
        DocumentationSourceIdentity::Project { path } => Ok(path.0.clone()),
        DocumentationSourceIdentity::Package { unit } => SourceUnitId::parse(unit.as_str())
            .map(|unit| unit.key().as_str().to_owned())
            .map_err(|_| {
                errors::analysis::documentation_identity_invalid()
                    .field("source.unit")
                    .error()
            }),
    }
}

pub(super) fn source_file_path(source: &DocumentationSource) -> Result<ProjectPath, RiftError> {
    let full_path = source_path(&source.identity)?;
    if let DocumentationSourceIdentity::Package { unit } = &source.identity.source {
        validate_package_origin(unit, source)?;
    }
    ProjectPath::new(&full_path).map_err(|_| {
        errors::analysis::documentation_identity_invalid()
            .field("source")
            .error()
    })
}

fn validate_physical_ranges(source: &DocumentationSource) -> Result<(), RiftError> {
    if source.identity.cell.is_none() && !source.physical_ranges.is_empty() {
        return errors::analysis::documentation_notebook_invalid()
            .field("physical_ranges")
            .fail();
    }
    let mut previous_end = 0;
    for range in &source.physical_ranges {
        let ordered = range.start >= previous_end;
        let nonempty = range.end > range.start;
        if !ordered || !nonempty {
            return errors::analysis::documentation_range_invalid()
                .field("physical_ranges")
                .fail();
        }
        previous_end = range.end;
    }
    Ok(())
}

fn validate_license(source: &DocumentationSource) -> Result<(), RiftError> {
    let Some(license) = &source.license else {
        return Ok(());
    };
    let expression = license.expression.as_deref();
    if expression.is_some_and(|text| text.trim().is_empty()) {
        return errors::analysis::documentation_format_invalid()
            .field("license.expression")
            .fail();
    }
    let mut paths = BTreeSet::new();
    for file in &license.files {
        let valid_path = !file.path.0.is_empty() && ProjectPath::new(&file.path.0).is_ok();
        if !valid_path || !paths.insert(&file.path) {
            return errors::analysis::documentation_identity_invalid()
                .field("license.files")
                .fail();
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use rift_protocol::documentation::{
        DocumentationContentIdentity, DocumentationLicense, DocumentationLicenseFile,
        DocumentationSelectionReason, DocumentationSource, DocumentationSourceFormat,
        DocumentationSourceIdentity, NotebookCell, NotebookCellIdentity, NotebookCellKind,
    };
    use rift_protocol::read::{
        PackageIdentity, ProjectPath, SourceAddress, SourceKind, SourceLocationKind, SymbolOrigin,
        TextRange,
    };

    use super::{DocumentationInput, DocumentationSourceSet};
    use crate::documentation::DocumentationViolation;

    fn source(path: &str, text: &str) -> DocumentationSource {
        DocumentationSource {
            identity: DocumentationContentIdentity {
                source: DocumentationSourceIdentity::Project {
                    path: ProjectPath(path.to_owned()),
                },
                cell: None,
            },
            origin: SymbolOrigin {
                location: Some(SourceLocationKind::Project),
                package: None,
                runtime: None,
                source_kind: SourceKind::Authored,
            },
            format: DocumentationSourceFormat::Markdown,
            media_type: "text/markdown".to_owned(),
            selection: DocumentationSelectionReason::Workspace,
            byte_length: text.len() as u64,
            language: None,
            physical_ranges: Vec::new(),
            license: None,
        }
    }

    fn violation(source: DocumentationSource, text: &str) -> DocumentationViolation {
        let error = DocumentationInput::new(
            source,
            text,
            rift_core::FileKey::released("fixture-record".into(), "7".into(), "source".into()),
        )
        .expect_err("input refused");
        crate::documentation::failure::violation(&error)
    }

    #[test]
    fn test_source_keeps_exact_bytes_and_line_endings() {
        for text in [
            "# Source\n\nText.\n",
            "# Source\r\n\r\nText.\r\n",
            "# Source\n\nText.",
            "",
        ] {
            let input = DocumentationInput::new(
                source("README.md", text),
                text,
                rift_core::FileKey::released("fixture-record".into(), "7".into(), "source".into()),
            )
            .expect("valid source");
            assert_eq!(input.text().as_bytes(), text.as_bytes());
        }
    }

    #[test]
    fn test_selection_is_independent_of_input_order() {
        let first = DocumentationInput::new(
            source("a.md", "a"),
            "a",
            rift_core::FileKey::released("fixture-record".into(), "7".into(), "source".into()),
        )
        .expect("first");
        let second = DocumentationInput::new(
            source("b.md", "b"),
            "b",
            rift_core::FileKey::released("fixture-record".into(), "7".into(), "source".into()),
        )
        .expect("second");
        let forward =
            DocumentationSourceSet::new(vec![first.clone(), second.clone()]).expect("forward");
        let reverse = DocumentationSourceSet::new(vec![second, first]).expect("reverse");
        assert_eq!(forward.sources()[0].source(), reverse.sources()[0].source());
        assert_eq!(forward.sources()[1].source(), reverse.sources()[1].source());
    }

    #[test]
    fn test_empty_set_is_valid_and_duplicate_source_is_refused() {
        let empty = DocumentationSourceSet::new(Vec::new()).expect("empty");
        assert!(empty.sources().is_empty());
        let input = DocumentationInput::new(
            source("a.md", "a"),
            "a",
            rift_core::FileKey::released("fixture-record".into(), "7".into(), "source".into()),
        )
        .expect("input");
        let error = DocumentationSourceSet::new(vec![input.clone(), input]).expect_err("duplicate");
        assert_eq!(
            crate::documentation::failure::violation(&error),
            DocumentationViolation::DuplicateSource
        );
    }

    #[test]
    fn test_source_refuses_noncanonical_and_empty_paths() {
        for path in [
            "",
            "../README.md",
            "/README.md",
            "docs\\README.md",
            "docs//README.md",
            ".rift/README.md",
            "docs/./README.md",
        ] {
            assert_eq!(
                violation(source(path, "a"), "a"),
                DocumentationViolation::Identity,
                "{path}"
            );
        }
    }

    #[test]
    fn test_source_refuses_length_and_format_mismatch() {
        let mut record = source("README.md", "a");
        record.byte_length = 2;
        assert_eq!(violation(record, "a"), DocumentationViolation::Range);
        let mut record = source("README.md", "a");
        record.media_type.clear();
        assert_eq!(violation(record, "a"), DocumentationViolation::Format);
    }

    #[test]
    fn test_source_origin_must_match_identity() {
        let mut project = source("README.md", "text");
        project.origin.location = Some(SourceLocationKind::Dependency);
        project.origin.package = Some(PackageIdentity {
            manager: "cargo".to_owned(),
            registry: "crates.io".to_owned(),
            name: "beacon".to_owned(),
            version: "1.0.0".to_owned(),
        });
        assert_eq!(violation(project, "text"), DocumentationViolation::Origin);

        let mut package = package_source("text");
        package.origin.location = Some(SourceLocationKind::Project);
        assert_eq!(violation(package, "text"), DocumentationViolation::Origin);
    }

    #[test]
    fn test_format_requires_matching_extension_and_media_type() {
        let cases = [
            (
                "guide.md",
                DocumentationSourceFormat::Markdown,
                "text/markdown",
            ),
            (
                "guide.markdown",
                DocumentationSourceFormat::Markdown,
                "text/markdown",
            ),
            ("guide.mdx", DocumentationSourceFormat::Mdx, "text/mdx"),
            (
                "guide.rst",
                DocumentationSourceFormat::RestructuredText,
                "text/x-rst",
            ),
            ("guide.txt", DocumentationSourceFormat::Text, "text/plain"),
            (
                "guide.ipynb",
                DocumentationSourceFormat::Notebook,
                "application/x-ipynb+json",
            ),
            (
                "lib.rs",
                DocumentationSourceFormat::AttachedComment,
                "text/markdown",
            ),
        ];
        for (path, format, media_type) in cases {
            let mut record = source(path, "a");
            record.format = format;
            record.media_type = media_type.to_owned();
            if format == DocumentationSourceFormat::Notebook {
                record.identity.cell = Some(NotebookCell {
                    identity: NotebookCellIdentity::Indexed { index: 0 },
                    kind: NotebookCellKind::Markdown,
                });
            }
            if format == DocumentationSourceFormat::AttachedComment {
                record.selection = DocumentationSelectionReason::AttachedComment;
            }
            assert!(
                DocumentationInput::new(
                    record.clone(),
                    "a",
                    rift_core::FileKey::released(
                        "fixture-record".into(),
                        "7".into(),
                        "source".into()
                    )
                )
                .is_ok(),
                "{path}"
            );
            record.media_type = "text/html".to_owned();
            assert_eq!(violation(record, "a"), DocumentationViolation::Format);
        }
        assert_eq!(
            violation(source("README.txt", "a"), "a"),
            DocumentationViolation::Format
        );
    }

    fn package_source(text: &str) -> DocumentationSource {
        let mut record = source("README.md", text);
        record.identity.source = DocumentationSourceIdentity::Package {
            unit: SourceAddress::parse(
                "rift://source?namespace=cargo&package=beacon&path=README.md",
            )
            .expect("source address"),
        };
        record.origin = SymbolOrigin {
            location: Some(SourceLocationKind::Dependency),
            package: Some(PackageIdentity {
                manager: "cargo".to_owned(),
                registry: "crates.io".to_owned(),
                name: "beacon".to_owned(),
                version: "1.0.0".to_owned(),
            }),
            runtime: None,
            source_kind: SourceKind::Authored,
        };
        record.selection = DocumentationSelectionReason::PackageArchive;
        record
    }

    #[test]
    fn test_package_address_and_origin_must_describe_same_exact_package() {
        let record = package_source("a");
        assert!(
            DocumentationInput::new(
                record.clone(),
                "a",
                rift_core::FileKey::released("fixture-record".into(), "7".into(), "source".into())
            )
            .is_ok()
        );
        let mut changed = record.clone();
        changed.origin.package.as_mut().expect("package").name = "other".to_owned();
        assert_eq!(violation(changed, "a"), DocumentationViolation::Origin);
        let mut release = record.clone();
        release.origin.package.as_mut().expect("package").version = "2.0.0".to_owned();
        assert!(
            DocumentationInput::new(
                release,
                "a",
                rift_core::FileKey::released("fixture-record".into(), "7".into(), "source".into())
            )
            .is_ok(),
            "a package source unit names no release, so any version of the package reads it"
        );
        let mut changed = record.clone();
        changed.origin.package = None;
        assert_eq!(violation(changed, "a"), DocumentationViolation::Origin);
        let mut changed = record;
        changed.origin.source_kind = SourceKind::Synthetic;
        assert_eq!(violation(changed, "a"), DocumentationViolation::Origin);
    }

    #[test]
    fn test_released_documentation_checks_explicit_origin_and_notebook_source_path() {
        let mut record = package_source("cell");
        let package = record.origin.package.as_mut().expect("package");
        package.registry = "registry.example:8443/team/api".to_owned();
        record.identity.source = DocumentationSourceIdentity::Package {
            unit: SourceAddress::parse(
                "rift://source?namespace=cargo&package=beacon&path=guide.ipynb",
            )
            .expect("source address"),
        };
        record.format = DocumentationSourceFormat::Notebook;
        record.media_type = "application/x-ipynb+json".to_owned();
        record.identity.cell = Some(NotebookCell {
            identity: NotebookCellIdentity::Authored {
                id: "cell-1".to_owned(),
            },
            kind: NotebookCellKind::Markdown,
        });
        record.physical_ranges = vec![TextRange { start: 20, end: 26 }];
        assert!(
            DocumentationInput::new(
                record.clone(),
                "cell",
                rift_core::FileKey::released("fixture-record".into(), "7".into(), "source".into())
            )
            .is_ok()
        );
        let mut other_registry = record.clone();
        other_registry
            .origin
            .package
            .as_mut()
            .expect("package")
            .registry = "crates.io".to_owned();
        let selected = DocumentationInput::new(
            other_registry.clone(),
            "cell",
            rift_core::FileKey::released("fixture-record".into(), "7".into(), "source".into()),
        )
        .expect("another registry has the same source address");
        assert_eq!(selected.source().identity, record.identity);
        assert_eq!(selected.source().origin, other_registry.origin);
        other_registry
            .origin
            .package
            .as_mut()
            .expect("package")
            .registry = "https://crates.io".to_owned();
        assert_eq!(
            violation(other_registry, "cell"),
            DocumentationViolation::Origin
        );
        let mut runtime = record.clone();
        runtime.identity.source = DocumentationSourceIdentity::Package {
            unit: SourceAddress::parse(
                "rift://source?namespace=stdlib&runtime=cpython&path=guide.ipynb",
            )
            .expect("source address"),
        };
        runtime.origin.location = Some(SourceLocationKind::Stdlib);
        runtime.origin.package = None;
        runtime.origin.runtime = Some(rift_protocol::read::RuntimeIdentity {
            runtime: "cpython".to_owned(),
            version: "3.12.9".to_owned(),
        });
        assert!(
            DocumentationInput::new(
                runtime.clone(),
                "cell",
                rift_core::FileKey::released("fixture-record".into(), "7".into(), "source".into())
            )
            .is_ok()
        );
        let mut package_as_runtime = runtime.clone();
        package_as_runtime.origin.package = record.origin.package.clone();
        assert_eq!(
            violation(package_as_runtime, "cell"),
            DocumentationViolation::Origin
        );
        let mut wrong_runtime = runtime;
        wrong_runtime
            .origin
            .runtime
            .as_mut()
            .expect("runtime")
            .runtime = "pypy".to_owned();
        assert_eq!(
            violation(wrong_runtime, "cell"),
            DocumentationViolation::Origin
        );
    }

    #[test]
    fn test_notebook_cell_identity_and_physical_ranges_are_checked() {
        let mut record = source("guide.ipynb", "cell");
        record.format = DocumentationSourceFormat::Notebook;
        record.media_type = "application/x-ipynb+json".to_owned();
        record.identity.cell = Some(NotebookCell {
            identity: NotebookCellIdentity::Authored {
                id: "cell-1".to_owned(),
            },
            kind: NotebookCellKind::Markdown,
        });
        record.physical_ranges = vec![
            TextRange { start: 20, end: 26 },
            TextRange { start: 28, end: 36 },
        ];
        assert!(
            DocumentationInput::new(
                record.clone(),
                "cell",
                rift_core::FileKey::released("fixture-record".into(), "7".into(), "source".into())
            )
            .is_ok()
        );
        let mut changed = record.clone();
        changed.physical_ranges.reverse();
        assert_eq!(violation(changed, "cell"), DocumentationViolation::Range);
        let mut changed = record.clone();
        changed.identity.cell.as_mut().expect("cell").identity = NotebookCellIdentity::Authored {
            id: "bad cell".to_owned(),
        };
        assert_eq!(violation(changed, "cell"), DocumentationViolation::Notebook);
        let mut changed = record;
        changed.identity.cell = None;
        assert_eq!(violation(changed, "cell"), DocumentationViolation::Notebook);
    }

    #[test]
    fn test_license_paths_are_validated() {
        let mut record = source("README.md", "a");
        let file = DocumentationLicenseFile {
            path: ProjectPath("LICENSE".to_owned()),
        };
        record.license = Some(DocumentationLicense {
            expression: Some("MIT".to_owned()),
            files: vec![file.clone()],
        });
        assert!(
            DocumentationInput::new(
                record.clone(),
                "a",
                rift_core::FileKey::released("fixture-record".into(), "7".into(), "source".into())
            )
            .is_ok()
        );
        record.license.as_mut().expect("license").files.push(file);
        assert_eq!(violation(record, "a"), DocumentationViolation::Identity);
    }

    #[test]
    fn test_a_blank_license_expression_has_an_invalid_format() {
        for expression in ["", " ", "\n"] {
            let mut record = source("README.md", "a");
            record.license = Some(DocumentationLicense {
                expression: Some(expression.to_owned()),
                files: Vec::new(),
            });
            let error = DocumentationInput::new(
                record.clone(),
                "a",
                rift_core::FileKey::released("fixture-record".into(), "7".into(), "source".into()),
            )
            .expect_err("blank expression");
            assert!(
                error
                    .context()
                    .any(|(key, value)| key == "field" && value == "license.expression"),
                "{error}"
            );
            assert_eq!(
                violation(record, "a"),
                DocumentationViolation::Format,
                "{expression:?}"
            );
        }
        let mut record = source("README.md", "a");
        record.license = Some(DocumentationLicense {
            expression: None,
            files: Vec::new(),
        });
        assert!(
            DocumentationInput::new(
                record,
                "a",
                rift_core::FileKey::released("fixture-record".into(), "7".into(), "source".into())
            )
            .is_ok()
        );
    }

    #[test]
    fn source_selection_and_metadata_are_validated() {
        let mut record = source("README.md", "a");
        record.language = Some(rift_protocol::read::Language {
            name: "not a language".to_owned(),
            dialect: None,
        });
        assert_eq!(violation(record, "a"), DocumentationViolation::Format);
        let mut record = source("README.md", "a");
        record.selection = DocumentationSelectionReason::PackageArchive;
        assert_eq!(violation(record, "a"), DocumentationViolation::Origin);
        let mut record = source("README.md", "a");
        record.physical_ranges.push(TextRange { start: 1, end: 2 });
        assert_eq!(violation(record, "a"), DocumentationViolation::Notebook);
    }

    #[test]
    fn large_source_keeps_exact_bytes() {
        let text = "a".repeat((4 << 20) + 1);
        let input = DocumentationInput::new(
            source("guide.md", &text),
            &text,
            rift_core::FileKey::released("fixture-record".into(), "7".into(), "source".into()),
        )
        .expect("source");
        let set = DocumentationSourceSet::new(vec![input]).expect("source set");
        assert_eq!(set.sources()[0].text(), text);
    }
}
