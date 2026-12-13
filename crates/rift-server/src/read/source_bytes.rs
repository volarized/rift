//! Source bytes and syntax from the selected local state.

mod local;

use rift_error::{RiftError, errors};
use rift_protocol::identity::{SourceAddress, SourceTarget};
use rift_protocol::source_bytes::{
    ReadSourceParams, ReadSourceResult, SourceContent, SourceInclude, SourceRead,
    SourceSyntaxElement,
};

use super::ReadService;

impl ReadService {
    /// Reads a visible file range from saved files, stage 0 or a resolved commit.
    ///
    /// Syntax uses this publication only when it holds the same original file bytes.
    /// Returned offsets refer to original bytes, before decoding. Project and profile
    /// selection belongs to the serving router.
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
        let SourceTarget::Path(path) = file.target() else {
            unreachable!("local bytes require a file path")
        };
        let relative = file
            .selector("submodule")
            .map_or_else(|| path.clone(), |child| format!("{child}/{path}"));
        let path = rift_core::ProjectPath::new(relative)?;
        let range = source
            .address()
            .range()
            .cloned()
            .unwrap_or(rift_protocol::read::TextRange {
                start: 0,
                end: source.whole_bytes().len() as u64,
            });
        let syntax = if request.include.contains(&SourceInclude::Syntax)
            && self.index.root() == policy.source_root()
            && self
                .index
                .file(&path)
                .is_some_and(|held| held.source().as_bytes() == source.whole_bytes())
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

    /// Reads selected candidate syntax once per file and source state.
    ///
    /// # Errors
    /// Refuses fileless sources, conflicting contexts, unavailable syntax, and source byte bounds.
    pub fn selected_source_syntax(
        &self,
        sources: &[SourceAddress],
        remaining: &mut u64,
    ) -> Result<Vec<rift_protocol::contributions_read::ContributionDeclaration>, RiftError> {
        let policy = self.source_policy().ok_or_else(source_syntax_unavailable)?;
        let context = self.local_context()?;
        let mut files = std::collections::BTreeMap::<
            String,
            (SourceAddress, Vec<rift_protocol::read::SourceUnitSpan>),
        >::new();
        for uri in sources {
            context
                .accept_source(uri)
                .map_err(|_| source_syntax_unavailable())?;
            let SourceTarget::Path(path) = uri.target() else {
                return Err(source_syntax_unavailable());
            };
            let range = uri.range().ok_or_else(source_syntax_unavailable)?;
            let mut selected = SourceAddress::builder(uri.namespace(), uri.target().clone());
            for key in ["submodule", "revision", "cached"] {
                if let Some(value) = uri.selector(key) {
                    selected = selected.selector(key, value);
                }
            }
            let selected = selected.build()?;
            let relative = uri
                .selector("submodule")
                .map_or_else(|| path.clone(), |child| format!("{child}/{path}"));
            let span = rift_protocol::read::SourceUnitSpan {
                unit: rift_protocol::read::SourceUnitId::project(&relative),
                range: range.clone(),
            };
            files
                .entry(selected.to_string())
                .or_insert_with(|| (selected, Vec::new()))
                .1
                .push(span);
        }
        let cache = rift_index::WorkspaceContentCache::default();
        let mut declarations = Vec::new();
        for (file, spans) in files.values() {
            let Some(first) = spans.first() else { continue };
            let range = spans.iter().fold(first.range.clone(), |mut range, span| {
                range.start = range.start.min(span.range.start);
                range.end = range.end.max(span.range.end);
                range
            });
            let mut request = ReadSourceParams::bytes(file.with_range(range.clone())?);
            request.include.insert(SourceInclude::Syntax);
            let ReadSourceResult::Read(read) = self.read_source(&request, policy, &cache)? else {
                return Err(source_syntax_unavailable());
            };
            let [SourceContent::Text { text, .. }] = read.contents.as_slice() else {
                return Err(source_syntax_unavailable());
            };
            let elements = read.syntax.as_ref().ok_or_else(source_syntax_unavailable)?;
            for span in spans {
                declarations.push(selected_source_syntax(
                    span, elements, &range, text, remaining,
                )?);
            }
        }
        Ok(declarations)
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

fn source_syntax_unavailable() -> RiftError {
    errors::server::read_unavailable()
        .operation("source syntax")
        .detail("the selected source has no readable syntax")
        .error()
}

/// Projects one selected declaration from source bytes and their syntax metadata.
///
/// # Errors
/// Refuses missing declaration roots, uncovered byte ranges and exhausted source bytes.
pub fn selected_source_syntax(
    span: &rift_protocol::read::SourceUnitSpan,
    elements: &[rift_protocol::source_bytes::SourceSyntaxElement],
    range: &rift_protocol::read::TextRange,
    text: &str,
    remaining: &mut u64,
) -> Result<rift_protocol::contributions_read::ContributionDeclaration, RiftError> {
    let held = elements
        .iter()
        .filter(|element| {
            element
                .contribution
                .as_ref()
                .is_some_and(|source| source.range() == Some(&span.range))
        })
        .collect::<Vec<_>>();
    let root = held
        .first()
        .filter(|root| root.range == span.range)
        .ok_or_else(source_syntax_unavailable)?;
    let mut syntax = Vec::new();
    let mut indexes = std::collections::BTreeMap::new();
    for (index, element) in held.iter().enumerate() {
        let start = element
            .range
            .start
            .checked_sub(range.start)
            .and_then(|offset| usize::try_from(offset).ok());
        let end = element
            .range
            .end
            .checked_sub(range.start)
            .and_then(|offset| usize::try_from(offset).ok());
        let Some(source) = start.zip(end).and_then(|(start, end)| text.get(start..end)) else {
            return Err(source_syntax_unavailable());
        };
        let Some(left) = remaining.checked_sub(source.len() as u64) else {
            return errors::server::read_unavailable()
                .operation("sources")
                .detail("syntax exceeds the source byte bound")
                .fail();
        };
        *remaining = left;
        let parent = element
            .parent
            .and_then(|parent| indexes.get(&parent).copied());
        indexes.insert(element.index, index as u64);
        syntax.push(rift_protocol::read::SyntaxElement {
            contribution: Some(span.clone()),
            index: index as u64,
            unit: span.unit.clone(),
            language: element.language.clone(),
            kind: element.kind.clone(),
            kinds: element.kinds.clone(),
            range: element.range.clone(),
            source: source.to_owned(),
            regions: Vec::new(),
            parent,
            extensions: rift_protocol::read::Extensions::default(),
        });
    }
    let start = usize::try_from(span.range.start - range.start).map_err(|_| {
        errors::server::read_unavailable()
            .operation("sources")
            .detail("source range exceeds platform bounds")
            .error()
    })?;
    let end = usize::try_from(span.range.end - range.start).map_err(|_| {
        errors::server::read_unavailable()
            .operation("sources")
            .detail("source range exceeds platform bounds")
            .error()
    })?;
    let source = text.get(start..end).ok_or_else(|| {
        errors::server::read_unavailable()
            .operation("sources")
            .detail("source bytes do not cover the selected binding")
            .error()
    })?;
    Ok(rift_protocol::contributions_read::ContributionDeclaration {
        span: span.clone(),
        kind: root.kind.clone(),
        source: rift_protocol::read::SourceExcerpt {
            span: span.clone(),
            text: source.to_owned(),
        },
        regions: Vec::new(),
        syntax,
    })
}
