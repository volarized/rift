//! Source bytes and syntax from the selected local state.

mod local;

use rift_error::{RiftError, errors};
use rift_protocol::identity::{SourceAddress, SourceNamespace, SourceTarget};
use rift_protocol::source_bytes::{
    ReadSourceParams, ReadSourceResult, SourceContent, SourceInclude, SourceRead,
    SourceSyntaxElement,
};

use super::ReadService;

impl ReadService {
    /// Reads a visible file range from saved files, stage 0 or a resolved commit.
    ///
    /// Syntax uses this publication only when it holds the same original file bytes.
    /// Returned offsets refer to original bytes, before decoding. Local project,
    /// profile and worktree selection uses the same resolver as comparisons.
    ///
    /// # Errors
    /// Refuses unserved roots, fileless origins, hidden paths, symlinks, unavailable
    /// bytes, invalid byte ranges and results exceeding the source byte bound.
    pub fn read_source(
        &self,
        request: &ReadSourceParams,
        policy: &rift_index::WorkspaceSourcePolicy,
        cache: &rift_index::WorkspaceContentCache,
    ) -> Result<ReadSourceResult, RiftError> {
        let source = local::local_source_bytes(&request.uri, policy, cache)?;
        let file = source.address().without_range();
        let path = publication_path(&file)?;
        let range = source
            .address()
            .range()
            .cloned()
            .unwrap_or(rift_protocol::read::TextRange {
                start: 0,
                end: source.whole_bytes().len() as u64,
            });
        let syntax = if request.include.contains(&SourceInclude::Syntax)
            && self.index.root() == source.root()
            && self.index.holds_source(&path, source.identity())
        {
            self.source_syntax(&path, &file, &range)?
        } else {
            None
        };
        Ok(ReadSourceResult::Read(SourceRead {
            contents: vec![source_content(source.address().clone(), source.bytes())],
            syntax,
        }))
    }

    /// Reads `range` of the file this publication holds at `path`, with its syntax, for
    /// projections of the publication itself.
    ///
    /// # Errors
    /// Refuses a file this publication does not hold, a range outside it or above the source
    /// byte bound.
    pub(crate) fn publication_source(
        &self,
        path: &rift_core::ProjectPath,
        range: rift_protocol::read::TextRange,
    ) -> Result<SourceRead, RiftError> {
        let unavailable = || {
            errors::server::search_coverage_unavailable()
                .operation("source syntax")
                .error()
        };
        let text = self
            .index
            .file(path)
            .map(rift_index::IndexedFile::source)
            .ok_or_else(unavailable)?;
        if range.end.saturating_sub(range.start) > rift_protocol::read::SOURCE_READ_BYTES_MAX {
            return Err(unavailable());
        }
        let bytes = usize::try_from(range.start)
            .ok()
            .zip(usize::try_from(range.end).ok())
            .and_then(|(start, end)| text.as_bytes().get(start..end))
            .ok_or_else(unavailable)?;
        let file = SourceAddress::builder(
            SourceNamespace::Local,
            SourceTarget::Path(path.as_str().to_owned()),
        )
        .build()?;
        let syntax = self.source_syntax(path, &file, &range)?;
        Ok(SourceRead {
            contents: vec![source_content(file.with_range(range)?, bytes)],
            syntax,
        })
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
        let addresses = (0..document.symbols().len())
            .map(|position| self.index.symbol_fqdn_at(path, position))
            .collect::<Result<Vec<_>, _>>()?;
        let places = document.syntax_element_places(|position, _| addresses[position].is_some());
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

/// The project path of a local file source: its path under its `submodule` selector.
///
/// # Errors
/// Refuses a source outside the local namespace or without a file path.
pub(crate) fn publication_path(
    source: &SourceAddress,
) -> Result<rift_core::ProjectPath, RiftError> {
    let (SourceNamespace::Local, SourceTarget::Path(path)) = (source.namespace(), source.target())
    else {
        return errors::server::search_coverage_unavailable()
            .operation("source syntax")
            .fail();
    };
    rift_core::ProjectPath::new(
        source
            .selector("submodule")
            .map_or_else(|| path.clone(), |child| format!("{child}/{path}")),
    )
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

    const TEXT: &str = "pub fn beacon() { let label = \"灯\"; }\n";

    fn fixture()
    -> Result<(tempfile::TempDir, ReadService, SourceAddress), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        rift_history::fixture::init(root.path());
        let text = TEXT;
        std::fs::write(
            root.path().join("Cargo.toml"),
            "[package]\nname='probe'\nversion='1.0.0'\n",
        )?;
        std::fs::write(root.path().join("lib.rs"), text)?;
        // Git stages each file under a modification time older than its index, so the
        // publication names the staged blob rather than a racy stat.
        let settled = std::time::SystemTime::now() - std::time::Duration::from_secs(60);
        for file in ["Cargo.toml", "lib.rs"] {
            std::fs::File::options()
                .write(true)
                .open(root.path().join(file))?
                .set_modified(settled)?;
        }
        rift_history::fixture::commit_all(root.path(), "source bytes");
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
        let uri = SourceAddress::builder(
            rift_protocol::identity::SourceNamespace::Local,
            SourceTarget::Path("lib.rs".into()),
        )
        .selector(
            "revision",
            rift_history::Repository::open(root.path())?
                .resolve("HEAD")?
                .commit_id(),
        )
        .build()?;
        Ok((root, reads, uri))
    }

    #[test]
    fn selected_bytes_and_syntax_use_the_same_publication() -> TestResult {
        let (root, reads, uri) = fixture()?;
        let text = TEXT;
        let policy = reads.source_policy().expect("source policy");
        let cache = rift_index::WorkspaceContentCache::default();
        let mut request = ReadSourceParams::bytes(uri.clone());
        request.include.insert(SourceInclude::Syntax);
        let ReadSourceResult::Read(answer) = reads.read_source(&request, policy, &cache)? else {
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
            reads.read_source(&ReadSourceParams::bytes(uri.clone()), policy, &cache)?
        else {
            panic!("held bytes")
        };
        assert_eq!(
            held.contents, answer.contents,
            "a resolved commit retains its selected bytes"
        );
        assert!(held.syntax.is_none());
        let offset = text.find('灯').expect("multibyte source");
        let start = offset as u64;
        let slice = uri.with_range(rift_protocol::read::TextRange {
            start,
            end: start + 1,
        })?;
        let ReadSourceResult::Read(blob) =
            reads.read_source(&ReadSourceParams::bytes(slice.clone()), policy, &cache)?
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
            "rift://source?namespace=local&profile=missing&path=lib.rs",
            "rift://source?namespace=stdlib&runtime=rust&revision=1.98&path=lib.rs",
        ] {
            assert!(
                reads
                    .read_source(
                        &ReadSourceParams::bytes(SourceAddress::parse(uri)?),
                        policy,
                        &cache
                    )
                    .is_err(),
                "{uri}"
            );
        }
        Ok(())
    }

    #[test]
    fn saved_bytes_reuse_syntax_only_under_the_stat_the_publication_read() -> TestResult {
        let (root, reads, _) = fixture()?;
        let policy = reads.source_policy().expect("source policy");
        let cache = rift_index::WorkspaceContentCache::default();
        let mut saved = ReadSourceParams::bytes(SourceAddress::parse(
            "rift://source?namespace=local&path=lib.rs",
        )?);
        saved.include.insert(SourceInclude::Syntax);
        let ReadSourceResult::Read(held) = reads.read_source(&saved, policy, &cache)? else {
            panic!("saved bytes")
        };
        assert!(
            held.syntax.is_some(),
            "the publication read these saved bytes"
        );
        // The same bytes under a new stat record are not proven to be the bytes it read.
        std::fs::write(root.path().join("lib.rs"), TEXT)?;
        let ReadSourceResult::Read(rewritten) = reads.read_source(&saved, policy, &cache)? else {
            panic!("rewritten bytes")
        };
        assert_eq!(rewritten.contents, held.contents);
        assert!(rewritten.syntax.is_none());
        Ok(())
    }

    #[test]
    fn saved_bytes_do_not_use_stale_publication_syntax() -> TestResult {
        let (root, reads, _) = fixture()?;
        let text = TEXT;
        let policy = reads.source_policy().expect("source policy");
        let cache = rift_index::WorkspaceContentCache::default();
        std::fs::write(root.path().join("lib.rs"), "pub fn changed() {}")?;
        let cached = SourceAddress::parse("rift://source?namespace=local&cached=true&path=lib.rs")?;
        let ReadSourceResult::Read(staged) =
            reads.read_source(&ReadSourceParams::bytes(cached.clone()), policy, &cache)?
        else {
            panic!("stage-0 bytes")
        };
        assert_eq!(
            staged.contents,
            vec![SourceContent::Text {
                uri: cached,
                mime_type: "text/plain".into(),
                text: text.into(),
            }]
        );
        let mut saved = ReadSourceParams::bytes(SourceAddress::parse(
            "rift://source?namespace=local&path=lib.rs",
        )?);
        saved.include.insert(SourceInclude::Syntax);
        let ReadSourceResult::Read(changed) = reads.read_source(&saved, policy, &cache)? else {
            panic!("saved bytes")
        };
        assert_eq!(
            changed.contents,
            vec![SourceContent::Text {
                uri: saved.uri,
                mime_type: "text/plain".into(),
                text: "pub fn changed() {}".into(),
            }]
        );
        assert!(
            changed.syntax.is_none(),
            "old publication syntax cannot describe changed saved bytes"
        );
        Ok(())
    }
}
