//! Source bytes and syntax from the selected immutable index state.

use rift_error::{RiftError, errors};
use rift_protocol::identity::{SourceAddress, SourceNamespace, SourceTarget};
use rift_protocol::source_bytes::{
    ReadSourceParams, ReadSourceResult, SourceContent, SourceInclude, SourceRead,
    SourceSyntaxElement,
};

use super::ReadService;

impl ReadService {
    /// Reads a visible file range from this publication, with syntax from the same bytes.
    ///
    /// # Errors
    /// Refuses another owner or state, an unavailable file, invalid byte ranges and results
    /// exceeding the source byte bound. File state resolution belongs to the caller.
    pub fn read_source(&self, request: &ReadSourceParams) -> Result<ReadSourceResult, RiftError> {
        self.read_source_with(request, &mut FileSyntaxes::default())
    }

    /// Reads several file ranges from this publication, parsing each file's syntax once.
    ///
    /// Answers follow request order. Ranges of one file share its parse and placement, so a
    /// request touching `n` files parses `n` files whatever its range count.
    ///
    /// # Errors
    /// Refuses each request as [`Self::read_source`] does.
    pub fn read_sources(
        &self,
        requests: &[ReadSourceParams],
    ) -> Result<Vec<ReadSourceResult>, RiftError> {
        let mut syntaxes = FileSyntaxes::default();
        requests
            .iter()
            .map(|request| self.read_source_with(request, &mut syntaxes))
            .collect()
    }

    fn read_source_with(
        &self,
        request: &ReadSourceParams,
        syntaxes: &mut FileSyntaxes,
    ) -> Result<ReadSourceResult, RiftError> {
        let uri = &request.uri;
        local_selection(uri)?;
        let revision = self.served_revision()?;
        let requested_revision = uri
            .selector("revision")
            .map(|revision| {
                rift_protocol::revision::Revision::parse(&format!("rift://revision/git/{revision}"))
            })
            .transpose()?;
        self.accept_revision(requested_revision.as_ref())?;
        let path = source_path(uri)?;
        let text = self
            .index
            .file(&path)
            .map(rift_index::IndexedFile::source)
            .or_else(|| {
                self.index
                    .text_file(&path)
                    .map(rift_index::TextSourceFile::content)
            })
            .ok_or_else(|| unavailable("the publication holds no bytes for this source"))?;
        let commit = match revision.point() {
            rift_protocol::revision::RevisionPoint::Commit(commit) => Some(commit),
            _ => None,
        };
        let (file, range, content) = selected_content(uri, &path, commit, text.as_bytes())?;
        let syntax = if request.include.contains(&SourceInclude::Syntax) {
            if !syntaxes.0.contains_key(&path) {
                let placed = self.file_syntax(&path)?;
                syntaxes.0.insert(path.clone(), placed);
            }
            syntaxes.0[&path]
                .as_ref()
                .map(|placed| placed.within(&file, &range))
                .transpose()?
        } else {
            None
        };
        Ok(ReadSourceResult::Read(SourceRead {
            contents: vec![content],
            syntax,
        }))
    }

    fn file_syntax(&self, path: &rift_core::ProjectPath) -> Result<Option<FileSyntax>, RiftError> {
        let Some(document) = self.index.syntax(path)? else {
            return Ok(None);
        };
        let established = match self.index.file_declarations_established(path) {
            Some(established) if established.len() == document.symbols().len() => established,
            _ => (0..document.symbols().len())
                .map(|position| Ok(self.index.symbol_fqdn_at(path, position)?.is_some()))
                .collect::<Result<Vec<_>, RiftError>>()?,
        };
        let places = document.syntax_element_places(|position, _| established[position]);
        Ok(Some(FileSyntax { document, places }))
    }
}

/// Parsed syntax of the files one read has touched, keyed by path.
#[derive(Default)]
struct FileSyntaxes(std::collections::BTreeMap<rift_core::ProjectPath, Option<FileSyntax>>);

/// One parsed file and the declaration placement of each of its syntax elements.
struct FileSyntax {
    document: rift_syntax::SyntaxDocument,
    places: Vec<rift_syntax::SyntaxPlace>,
}

impl FileSyntax {
    /// The syntax elements entirely inside `range`, addressed in `file`.
    fn within(
        &self,
        file: &SourceAddress,
        range: &rift_protocol::read::TextRange,
    ) -> Result<Vec<SourceSyntaxElement>, RiftError> {
        let document = &self.document;
        let mut selected = Vec::new();
        let mut indexes = std::collections::BTreeSet::new();
        for (index, element) in document.syntax_elements().iter().enumerate() {
            if element.range.start < range.start || element.range.end > range.end {
                continue;
            }
            let parent = element
                .parent
                .filter(|parent| indexes.contains(&(*parent as u64)));
            indexes.insert(index as u64);
            selected.push(SourceSyntaxElement {
                unit: file.clone(),
                contribution: match self.places[index].holder {
                    rift_syntax::SyntaxHolder::Declaration(position) => {
                        Some(file.with_range(super::text_range(
                            document.symbols()[position].item_range,
                        ))?)
                    }
                    rift_syntax::SyntaxHolder::Unit => None,
                },
                range: super::text_range(element.range),
                language: document.language().clone(),
                kind: super::wire_kind(element.kind),
                kinds: super::language_provider(document.language())
                    .syntax_element_kinds(element.kind),
                index: index as u64,
                parent: parent.map(|parent| parent as u64),
            });
        }
        Ok(selected)
    }
}

impl ReadService {
    /// Reads a visible committed file range from its Git blob alone.
    ///
    /// The `revision` selector resolves to one commit and the path to one tree entry, so the
    /// read loads that blob and no other committed file.
    ///
    /// # Errors
    /// Refuses another owner, a missing revision or file, a path the `[source]` policy hides,
    /// a blob past the file byte bound, and invalid byte ranges.
    pub fn read_committed_source(
        root: &std::path::Path,
        visibility: &rift_core::SourceVisibility,
        file_bytes_max: usize,
        uri: &SourceAddress,
    ) -> Result<ReadSourceResult, RiftError> {
        local_selection(uri)?;
        let revision = uri
            .selector("revision")
            .ok_or_else(|| unavailable("committed source names no revision"))?;
        let path = source_path(uri)?;
        if !rift_index::RevisionPaths::build(root, visibility)?.includes(path.as_str()) {
            return Err(unavailable("the source policy hides this path"));
        }
        let repository = rift_history::Repository::open(root)?;
        let resolved = repository.resolve(revision)?;
        let file = repository
            .tree_file(&resolved, path.as_str())?
            .ok_or_else(|| unavailable("the revision holds no file at this source"))?;
        let bytes = repository.blob_bytes(&file, file_bytes_max)?;
        let commit = resolved.commit_id();
        let (_, _, content) = selected_content(uri, &path, Some(&commit), &bytes)?;
        Ok(ReadSourceResult::Read(SourceRead {
            contents: vec![content],
            syntax: None,
        }))
    }
}

fn unavailable(detail: &'static str) -> RiftError {
    errors::server::read_unavailable()
        .operation("sources")
        .detail(detail)
        .error()
}

/// Refuses a source address that selects another owner or a checkout this server does not
/// serve.
fn local_selection(uri: &SourceAddress) -> Result<(), RiftError> {
    if uri.namespace() != SourceNamespace::Local
        || ["project", "worktree", "submodule", "cached", "profile"]
            .iter()
            .any(|key| uri.selector(key).is_some())
    {
        return Err(unavailable(
            "source selectors do not select this publication",
        ));
    }
    Ok(())
}

fn source_path(uri: &SourceAddress) -> Result<rift_core::ProjectPath, RiftError> {
    let SourceTarget::Path(path) = uri.target() else {
        return Err(unavailable("source has no file bytes"));
    };
    rift_core::ProjectPath::new(path)
}

/// The selected range of one file's bytes, addressed at the state that holds them: the
/// file address, the byte range, and the content.
fn selected_content(
    uri: &SourceAddress,
    path: &rift_core::ProjectPath,
    commit: Option<&str>,
    bytes: &[u8],
) -> Result<(SourceAddress, rift_protocol::read::TextRange, SourceContent), RiftError> {
    let length = u64::try_from(bytes.len())
        .map_err(|_| unavailable("source length exceeds the address bound"))?;
    let range = uri
        .range()
        .cloned()
        .unwrap_or(rift_protocol::read::TextRange {
            start: 0,
            end: length,
        });
    if range.start > range.end
        || range.end > length
        || range.end - range.start > rift_protocol::read::SOURCE_READ_BYTES_MAX
    {
        return Err(unavailable(
            "source range exceeds the file or source byte bound",
        ));
    }
    let start = usize::try_from(range.start)
        .map_err(|_| unavailable("source range exceeds the platform bound"))?;
    let end = usize::try_from(range.end)
        .map_err(|_| unavailable("source range exceeds the platform bound"))?;
    let mut selected = SourceAddress::builder(
        SourceNamespace::Local,
        SourceTarget::Path(path.as_str().to_owned()),
    );
    if let Some(commit) = commit {
        selected = selected.selector("revision", commit);
    }
    let file = selected.build()?;
    let resolved = if uri.range().is_some() {
        file.with_range(range.clone())?
    } else {
        file.clone()
    };
    let content = source_content(resolved, &bytes[start..end]);
    Ok((file, range, content))
}

fn source_content(uri: SourceAddress, bytes: &[u8]) -> SourceContent {
    match std::str::from_utf8(bytes) {
        Ok(text) => SourceContent::Text {
            uri,
            mime_type: "text/plain".to_owned(),
            text: text.to_owned(),
        },
        Err(_) => SourceContent::Blob {
            uri,
            mime_type: "application/octet-stream".to_owned(),
            blob: data_encoding::BASE64.encode(bytes),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rift_core::{LanguageFileSelections, SourceVisibility, TextFileInclusion};
    use rift_index::WorkspaceIndexLimits;
    use rift_protocol::configuration::HistoryConfiguration;
    use rift_protocol::dependencies::{DependenciesConfiguration, DependencyResolution};

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    #[test]
    fn selected_bytes_and_syntax_use_the_same_publication() -> TestResult {
        let root = tempfile::tempdir()?;
        let text = "pub fn beacon() { let label = \"灯\"; }\n";
        std::fs::write(
            root.path().join("Cargo.toml"),
            "[package]\nname='probe'\nversion='1.0.0'\n",
        )?;
        std::fs::write(root.path().join("lib.rs"), text)?;
        let reads = ReadService::build_with_languages(
            root.path(),
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &TextFileInclusion::default(),
            &LanguageFileSelections::default(),
            HistoryConfiguration::default(),
            DependenciesConfiguration {
                resolution: DependencyResolution::Static,
                ..DependenciesConfiguration::default()
            },
        )?;
        let uri = SourceAddress::parse("rift://source?namespace=local&path=lib.rs")?;
        let mut request = ReadSourceParams::bytes(uri.clone());
        request.include.insert(SourceInclude::Syntax);
        let ReadSourceResult::Read(answer) = reads.read_source(&request)? else {
            panic!("source bytes")
        };
        assert_eq!(
            answer.contents,
            vec![SourceContent::Text {
                uri: uri.clone(),
                mime_type: "text/plain".to_owned(),
                text: text.to_owned()
            }]
        );
        let syntax = answer.syntax.expect("syntax from the selected file");
        assert!(!syntax.is_empty());
        for element in syntax {
            assert_eq!(element.unit, uri);
            assert!(element.range.start <= element.range.end);
            assert!(element.range.end <= text.len() as u64);
        }
        std::fs::write(root.path().join("lib.rs"), "pub fn changed() {}")?;
        let ReadSourceResult::Read(held) =
            reads.read_source(&ReadSourceParams::bytes(uri.clone()))?
        else {
            panic!("held bytes")
        };
        assert_eq!(
            held.contents, answer.contents,
            "a publication retains its selected bytes"
        );
        assert!(held.syntax.is_none());
        let offset = text.find('灯').expect("multibyte source");
        let start = offset as u64;
        let slice = uri.with_range(rift_protocol::read::TextRange {
            start,
            end: start + 1,
        })?;
        let ReadSourceResult::Read(blob) =
            reads.read_source(&ReadSourceParams::bytes(slice.clone()))?
        else {
            panic!("byte slice")
        };
        assert_eq!(
            blob.contents,
            vec![SourceContent::Blob {
                uri: slice,
                mime_type: "application/octet-stream".to_owned(),
                blob: data_encoding::BASE64.encode(&text.as_bytes()[offset..=offset]),
            }]
        );
        for uri in [
            "rift://source?namespace=local&path=lib.rs#0-999",
            "rift://source?namespace=local&path=missing.rs",
            "rift://source?namespace=local&key=generated",
            "rift://source?namespace=local&cached=true&path=lib.rs",
            "rift://source?namespace=stdlib&runtime=rust&revision=1.98&path=lib.rs",
        ] {
            assert!(
                reads
                    .read_source(&ReadSourceParams::bytes(SourceAddress::parse(uri)?))
                    .is_err(),
                "{uri}"
            );
        }
        Ok(())
    }

    #[test]
    fn committed_source_reads_the_selected_blob() -> TestResult {
        let root = tempfile::tempdir()?;
        rift_history::fixture::init(root.path());
        std::fs::write(root.path().join("lib.rs"), "pub fn beacon() {}\n")?;
        std::fs::create_dir(root.path().join("hidden"))?;
        std::fs::write(root.path().join("hidden/inner.rs"), "pub fn inner() {}\n")?;
        rift_history::fixture::commit_all(root.path(), "introduce beacon");
        let commit = rift_history::Repository::open(root.path())?
            .resolve("HEAD")?
            .commit_id();
        std::fs::write(root.path().join("lib.rs"), "pub fn beacon(flag: bool) {}\n")?;
        rift_history::fixture::commit_all(root.path(), "grow beacon");
        let visibility = SourceVisibility::new(Vec::new(), vec!["hidden/**".to_owned()], true);
        let address = |spelling: &str| SourceAddress::parse(&spelling.replace("COMMIT", &commit));
        let slice = address("rift://source?namespace=local&revision=COMMIT&path=lib.rs#7-13")?;
        let ReadSourceResult::Read(read) =
            ReadService::read_committed_source(root.path(), &visibility, 1024, &slice)?
        else {
            panic!("committed slice")
        };
        assert_eq!(
            read.contents,
            vec![SourceContent::Text {
                uri: slice,
                mime_type: "text/plain".to_owned(),
                text: "beacon".to_owned(),
            }]
        );
        for spelling in [
            "rift://source?namespace=local&revision=COMMIT&path=missing.rs",
            "rift://source?namespace=local&revision=COMMIT&path=hidden/inner.rs",
            "rift://source?namespace=local&revision=COMMIT&path=lib.rs#0-99",
            "rift://source?namespace=local&path=lib.rs",
            "rift://source?namespace=local&project=demo&revision=COMMIT&path=lib.rs",
        ] {
            let uri = address(spelling)?;
            assert!(
                ReadService::read_committed_source(root.path(), &visibility, 1024, &uri).is_err(),
                "{spelling}"
            );
        }
        let whole = address("rift://source?namespace=local&revision=COMMIT&path=lib.rs")?;
        assert!(
            ReadService::read_committed_source(root.path(), &visibility, 4, &whole).is_err(),
            "a blob past the file byte bound is refused"
        );
        Ok(())
    }
}
