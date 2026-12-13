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
        let invalid = |detail| {
            errors::server::read_unavailable()
                .operation("sources")
                .detail(detail)
                .error()
        };
        let uri = &request.uri;
        if uri.namespace() != SourceNamespace::Local
            || ["project", "worktree", "submodule", "cached", "profile"]
                .iter()
                .any(|key| uri.selector(key).is_some())
        {
            return Err(invalid("source selectors do not select this publication"));
        }
        let revision = self.served_revision()?;
        let requested_revision = uri
            .selector("revision")
            .map(|revision| {
                rift_protocol::revision::Revision::parse(&format!("rift://revision/git/{revision}"))
            })
            .transpose()?;
        self.accept_revision(requested_revision.as_ref())?;
        let SourceTarget::Path(path) = uri.target() else {
            return Err(invalid("source has no file bytes"));
        };
        let path = rift_core::ProjectPath::new(path)?;
        let text = self
            .index
            .file(&path)
            .map(rift_index::IndexedFile::source)
            .or_else(|| {
                self.index
                    .text_file(&path)
                    .map(rift_index::TextSourceFile::content)
            })
            .ok_or_else(|| invalid("the publication holds no bytes for this source"))?;
        let length = u64::try_from(text.len())
            .map_err(|_| invalid("source length exceeds the address bound"))?;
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
            return Err(invalid(
                "source range exceeds the file or source byte bound",
            ));
        }
        let start = usize::try_from(range.start)
            .map_err(|_| invalid("source range exceeds the platform bound"))?;
        let end = usize::try_from(range.end)
            .map_err(|_| invalid("source range exceeds the platform bound"))?;
        let bytes = &text.as_bytes()[start..end];
        let mut selected = SourceAddress::builder(
            SourceNamespace::Local,
            SourceTarget::Path(path.as_str().to_owned()),
        );
        if let rift_protocol::revision::RevisionPoint::Commit(commit) = revision.point() {
            selected = selected.selector("revision", commit);
        }
        let file = selected.build()?;
        let resolved = if uri.range().is_some() {
            file.with_range(range.clone())?
        } else {
            file.clone()
        };
        let content = source_content(resolved, bytes);
        let syntax = if request.include.contains(&SourceInclude::Syntax) {
            self.source_syntax(&path, &file, &range)?
        } else {
            None
        };
        Ok(ReadSourceResult::Read(SourceRead {
            contents: vec![content],
            syntax,
        }))
    }

    fn source_syntax(
        &self,
        path: &rift_core::ProjectPath,
        file: &SourceAddress,
        range: &rift_protocol::read::TextRange,
    ) -> Result<Option<Vec<SourceSyntaxElement>>, RiftError> {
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
                contribution: match places[index].holder {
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
        Ok(Some(selected))
    }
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
}
