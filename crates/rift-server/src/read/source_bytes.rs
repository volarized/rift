//! Source bytes and syntax from the selected local state.

mod local;

pub use local::{SourceFiles, source_refusal};

use rift_error::{RiftError, errors};
use rift_protocol::identity::{SourceAddress, SourceNamespace, SourceTarget};
use rift_protocol::source_bytes::{
    ReadSourceParams, ReadSourceResult, SourceContent, SourceInclude, SourceRead,
    SourceSyntaxElement,
};

use super::ReadService;
use rift_protocol::{index::SourceByteMap, read::TextRange};

fn original_range(map: Option<&SourceByteMap>, range: TextRange) -> Result<TextRange, RiftError> {
    let Some(map) = map else {
        return Ok(range);
    };
    map.original_range(&range).ok_or_else(|| {
        errors::server::search_coverage_unavailable()
            .operation("source syntax")
            .error()
    })
}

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
        self.read_source_until(request, policy, cache, &|| false)
    }

    /// Reads as [`Self::read_source`] while the caller waits for the bytes.
    ///
    /// # Errors
    /// Also refuses a cancelled read.
    pub fn read_source_until(
        &self,
        request: &ReadSourceParams,
        policy: &rift_index::WorkspaceSourcePolicy,
        cache: &rift_index::WorkspaceContentCache,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<ReadSourceResult, RiftError> {
        let source = local::local_source_bytes(&request.uri, policy, cache, cancelled)?;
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
            && self
                .index
                .holds_source(&path, source.identity(), source.whole_bytes())
        {
            let absolute = std::path::Path::new(path.as_str());
            let text = rift_core::source_text::decode(absolute, source.whole_bytes())?;
            let map = rift_core::source_text::byte_map(absolute, &text)?;
            self.file_syntax(&path)?
                .map(|syntax| syntax.within(&file, &range, map.as_ref()))
                .transpose()?
        } else {
            None
        };
        Ok(ReadSourceResult::Read(SourceRead {
            contents: vec![source_content(source.address().clone(), source.bytes())],
            syntax,
        }))
    }

    /// Reads publication ranges, parsing and placing each file once.
    ///
    /// # Errors
    /// Refuses unavailable bytes, invalid ranges or a range above the source read bound.
    pub(crate) fn publication_sources(
        &self,
        path: &rift_core::ProjectPath,
        ranges: impl Iterator<Item = rift_protocol::read::TextRange>,
    ) -> Result<Vec<SourceRead>, RiftError> {
        let unavailable = || {
            errors::server::search_coverage_unavailable()
                .operation("source syntax")
                .error()
        };
        let indexed = self.index.file(path).ok_or_else(unavailable)?;
        let shared = self.worktree_source(path)?;
        let text = shared
            .as_deref()
            .map_or_else(|| indexed.source(), String::as_str);
        let file = SourceAddress::builder(
            SourceNamespace::Local,
            SourceTarget::Path(path.as_str().to_owned()),
        )
        .build()?;
        let syntax = self.file_syntax(path)?;
        let source_path = std::path::Path::new(path.as_str());
        let map = rift_core::source_text::byte_map(source_path, text)?;
        let original = rift_core::source_text::original_bytes(source_path, text)?;
        ranges
            .map(|range| {
                if range.end.saturating_sub(range.start)
                    > rift_protocol::read::SOURCE_READ_BYTES_MAX
                {
                    return Err(unavailable());
                }

                let bytes = usize::try_from(range.start)
                    .ok()
                    .zip(usize::try_from(range.end).ok())
                    .and_then(|(start, end)| original.get(start..end))
                    .ok_or_else(unavailable)?;
                Ok(SourceRead {
                    contents: vec![source_content(file.with_range(range.clone())?, bytes)],
                    syntax: syntax
                        .as_ref()
                        .map(|syntax| syntax.within(&file, &range, map.as_ref()))
                        .transpose()?,
                })
            })
            .collect()
    }

    /// The source of the file at `path` as this tree holds it, when the index reads the file
    /// from a base: an overlay answers a shared file after its own root's read of it proves
    /// the text, through the process-wide content cache so equal blobs share one allocation.
    /// `None` when the index holds the file itself or serves no tree.
    ///
    /// # Errors
    /// Refuses a file that is unreadable or no longer the one this publication holds.
    fn worktree_source(
        &self,
        path: &rift_core::ProjectPath,
    ) -> Result<Option<std::sync::Arc<String>>, RiftError> {
        let Some(policy) = self.source_policy.as_deref() else {
            return Ok(None);
        };
        if !self.index.takes_from_base(path) {
            return Ok(None);
        }
        let (bytes, stat) = policy.source_bytes(path.as_str())?;
        self.index
            .shared_source(path, &rift_core::FileIdentity::Stat(stat), &bytes)
            .map(Some)
            .ok_or_else(|| {
                errors::server::search_coverage_unavailable()
                    .operation("source syntax")
                    .error()
            })
    }

    fn file_syntax(&self, path: &rift_core::ProjectPath) -> Result<Option<FileSyntax>, RiftError> {
        let Some(document) = self.index.syntax(path)? else {
            return Ok(None);
        };
        let established = (0..document.symbols().len())
            .map(|position| Ok(self.index.symbol_fqdn_at(path, position)?.is_some()))
            .collect::<Result<Vec<_>, RiftError>>()?;
        let places = document.syntax_element_places(|position, _| established[position]);
        Ok(Some(FileSyntax { document, places }))
    }
}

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
        map: Option<&SourceByteMap>,
    ) -> Result<Vec<SourceSyntaxElement>, RiftError> {
        let document = &self.document;
        let mut selected = Vec::new();
        let mut indexes = std::collections::BTreeSet::new();
        for (index, element) in document.syntax_elements().iter().enumerate() {
            let original = original_range(map, super::text_range(element.range))?;
            if original.start < range.start || original.end > range.end {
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
                        Some(file.with_range(original_range(
                            map,
                            super::text_range(document.symbols()[position].item_range),
                        )?)?)
                    }
                    rift_syntax::SyntaxHolder::Unit => None,
                },
                range: original,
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
    fn python_syntax_points_into_the_original_bytes() -> TestResult {
        let root = tempfile::tempdir()?;
        rift_history::fixture::init(root.path());
        let bytes = b"# coding: latin-1\n# caf\xe9\ndef read_value():\n    return 1\n\ndef caller():\n    return read_value()\n";
        std::fs::write(root.path().join("sample.py"), bytes)?;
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
            SourceNamespace::Local,
            SourceTarget::Path("sample.py".into()),
        )
        .build()?;
        let mut request = ReadSourceParams::bytes(uri);
        request.include.insert(SourceInclude::Syntax);
        let ReadSourceResult::Read(answer) = reads.read_source(
            &request,
            reads.source_policy().expect("policy"),
            &rift_index::WorkspaceContentCache::default(),
        )?
        else {
            panic!("source bytes")
        };
        assert!(
            matches!(&answer.contents[0], SourceContent::Blob {blob, ..} if blob == &data_encoding::BASE64.encode(bytes))
        );
        let syntax = answer.syntax.expect("syntax");
        let declaration = syntax
            .iter()
            .find(|element| {
                bytes[usize::try_from(element.range.start).expect("fixture offset")..]
                    .starts_with(b"def read_value")
                    && element.contribution.is_some()
            })
            .expect("function");
        let id = rift_protocol::identity::SymbolAddress::parse(
            "rift://symbol/python/sample#read_value",
        )?;
        let catalog = super::super::canonical::symbol_contributions(&reads, &id)?;
        let uri = &catalog
            .contributions()
            .next()
            .expect("contribution")
            .source()
            .uri;
        assert_eq!(
            uri.range(),
            declaration
                .contribution
                .as_ref()
                .and_then(SourceAddress::range)
        );
        let range = uri.range().expect("range");
        let source = reads.publication_sources(
            &rift_core::ProjectPath::new("sample.py")?,
            std::iter::once(range.clone()),
        )?;
        assert!(
            matches!(&source[0].contents[0],SourceContent::Text{text,..} if text.starts_with("def read_value"))
        );
        let ReadSourceResult::Read(fragment) = reads.read_source(
            &ReadSourceParams::bytes(uri.clone()),
            reads.source_policy().expect("policy"),
            &rift_index::WorkspaceContentCache::default(),
        )?
        else {
            panic!("fragment")
        };
        assert_eq!(fragment.contents, source[0].contents);

        let caller =
            rift_protocol::identity::SymbolAddress::parse("rift://symbol/python/sample#caller")?;
        let direction = rift_protocol::read::TraversalDirection::Out;
        let calls = crate::engine_read::captured_graph_calls(&reads, &caller, direction)?;
        let (_, sites) = calls
            .local
            .iter()
            .find(|(target, _)| target == &id)
            .expect("call");
        let at = bytes
            .windows(b"read_value".len())
            .rposition(|name| name == b"read_value")
            .expect("callee") as u64;
        assert_eq!(sites[0].range.start, at);
        let edges = reads.edges_at(&caller, direction)?;
        let token = edges
            .list()
            .into_iter()
            .find_map(super::super::captured::CapturedEdge::static_callee)
            .expect("analysis token");
        assert_eq!(token.start, at + 1);
        Ok(())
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
        let visibility = SourceVisibility::new(Vec::new(), vec!["hidden/**".to_owned()], false);
        let reads = ReadService::build(
            root.path(),
            WorkspaceIndexLimits::default(),
            &visibility,
            &TextFileInclusion::default(),
            HistoryConfiguration::default(),
        )?;
        let policy = reads.source_policy().expect("source policy");
        let cache = rift_index::WorkspaceContentCache::default();
        let address = |spelling: &str| SourceAddress::parse(&spelling.replace("COMMIT", &commit));
        let slice = address("rift://source?namespace=local&revision=COMMIT&path=lib.rs#7-13")?;
        let ReadSourceResult::Read(read) =
            reads.read_source(&ReadSourceParams::bytes(slice.clone()), policy, &cache)?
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
            "rift://source?namespace=local&project=demo&revision=COMMIT&path=lib.rs",
        ] {
            let uri = address(spelling)?;
            assert!(
                reads
                    .read_source(&ReadSourceParams::bytes(uri), policy, &cache)
                    .is_err(),
                "{spelling}"
            );
        }
        let whole = address("rift://source?namespace=local&revision=COMMIT&path=lib.rs")?;
        let defaults = WorkspaceIndexLimits::default();
        let limits = WorkspaceIndexLimits::new(
            defaults.files_max(),
            4,
            rift_core::constants::WORKSPACE_BYTES_MAX_DEFAULT,
            usize::try_from(rift_protocol::source::SOURCE_DIRECTORY_DEPTH_DEFAULT)?,
        )?;
        let bounded = rift_index::WorkspaceSourcePolicy::for_source(
            root.path(),
            limits,
            &visibility,
            &TextFileInclusion::default(),
            "lib.rs",
        )?;
        assert!(
            reads
                .read_source(&ReadSourceParams::bytes(whole), &bounded, &cache)
                .is_err(),
            "a blob past the file byte bound is refused"
        );
        Ok(())
    }

    /// A main checkout of two committed sources and a linked worktree of it whose `other.rs`
    /// differs, with the worktree's publication laid over main's.
    fn overlay_fixture() -> Result<
        (
            tempfile::TempDir,
            tempfile::TempDir,
            std::path::PathBuf,
            ReadService,
        ),
        Box<dyn std::error::Error>,
    > {
        use rift_history::fixture::{commit_settled, git, init, settle_worktree};

        const FILES: [&str; 3] = ["Cargo.toml", "lib.rs", "other.rs"];

        let main = tempfile::tempdir()?;
        let parent = tempfile::tempdir()?;
        let linked = parent.path().join("linked");
        init(main.path());
        std::fs::write(
            main.path().join("Cargo.toml"),
            "[package]\nname='probe'\nversion='1.0.0'\n",
        )?;
        std::fs::write(main.path().join("lib.rs"), TEXT)?;
        std::fs::write(main.path().join("other.rs"), "pub fn other() {}\n")?;
        commit_settled(main.path(), "overlay source bytes", FILES);
        git(
            main.path(),
            &[
                "worktree",
                "add",
                "-q",
                "--detach",
                linked.to_str().ok_or("linked path")?,
                "HEAD",
            ],
        );
        settle_worktree(&linked, FILES);
        std::fs::write(
            linked.join("other.rs"),
            "pub fn other() {}\npub fn more() {}\n",
        )?;
        let limits = WorkspaceIndexLimits::default();
        let visibility = SourceVisibility::default();
        let inclusion = TextFileInclusion::default();
        let languages = LanguageFileSelections::default();
        let base = std::sync::Arc::new(rift_index::WorkspaceIndex::build_with_languages(
            main.path(),
            limits,
            &visibility,
            &inclusion,
            &languages,
        )?);
        let mut preparation =
            rift_index::WorkspaceIndexPreparation::new(&linked, limits, &inclusion, &languages)?;
        assert!(preparation.overlay_on(rift_index::WorkspaceBase::new(None, base)));
        let total = preparation.discover(&visibility, &|| false)?;
        let index = preparation.advance_to(total, &|| false)?;
        let policy = rift_index::WorkspaceSourcePolicy::build_with_languages_cancellable(
            &linked,
            limits,
            &visibility,
            &inclusion,
            &languages,
            &|| false,
        )?;
        let reads = ReadService::from_prepared_index(
            index,
            Some(std::sync::Arc::new(policy)),
            std::sync::Arc::default(),
            HistoryConfiguration::default(),
            DependenciesConfiguration::default(),
        );
        Ok((main, parent, linked, reads))
    }

    #[test]
    fn a_shared_file_read_in_an_overlay_returns_the_worktrees_bytes() -> TestResult {
        let (_main, _parent, linked, reads) = overlay_fixture()?;
        let shared = rift_core::ProjectPath::new("lib.rs")?;
        assert!(reads.index.base().is_some(), "the service lies over main");
        assert!(reads.index.takes_from_base(&shared));
        assert!(
            !reads
                .index
                .takes_from_base(&rift_core::ProjectPath::new("other.rs")?)
        );
        let range = rift_protocol::read::TextRange {
            start: 0,
            end: TEXT.len() as u64,
        };
        let read = reads
            .publication_sources(&shared, std::iter::once(range.clone()))?
            .remove(0);
        let [SourceContent::Text { text, .. }] = read.contents.as_slice() else {
            return Err("source text".into());
        };
        assert_eq!(text, TEXT);
        assert!(read.syntax.is_some_and(|syntax| !syntax.is_empty()));

        let policy = reads.source_policy().expect("source policy");
        let (bytes, stat) = policy.source_bytes("lib.rs")?;
        let identity = rift_core::FileIdentity::Stat(stat);
        let first = reads
            .index
            .shared_source(&shared, &identity, &bytes)
            .ok_or("the worktree's read proves the shared file")?;
        let second = reads
            .index
            .shared_source(&shared, &identity, &bytes)
            .ok_or("the worktree's read proves the shared file")?;
        assert!(
            std::sync::Arc::ptr_eq(&first, &second),
            "equal blobs share one allocation through the content cache"
        );
        assert!(
            reads
                .index
                .file(&shared)
                .is_some_and(|file| std::sync::Arc::ptr_eq(file.source_content(), &first)),
            "no copy of the file is held beside the base's source"
        );
        let cache = rift_index::WorkspaceContentCache::default();
        let root = std::fs::canonicalize(&linked)?;
        let named = SourceAddress::builder(
            rift_protocol::identity::SourceNamespace::Local,
            SourceTarget::Path("lib.rs".into()),
        )
        .selector("worktree", root.to_str().ok_or("linked path")?)
        .build()?;
        let mut request = ReadSourceParams::bytes(named);
        request.include.insert(SourceInclude::Syntax);
        let ReadSourceResult::Read(answer) = reads.read_source(&request, policy, &cache)? else {
            panic!("source bytes")
        };
        let [SourceContent::Text { uri, text, .. }] = answer.contents.as_slice() else {
            return Err("source text".into());
        };
        assert_eq!(text, TEXT);
        assert_eq!(
            uri.selector("worktree"),
            root.to_str(),
            "the answer names the worktree root: {uri}"
        );
        assert!(
            answer.syntax.is_some_and(|syntax| !syntax.is_empty()),
            "the worktree's own read of the shared file proves its syntax"
        );

        // The worktree's file moved after the publication read it: the base's text no
        // longer answers for it.
        std::fs::write(linked.join("lib.rs"), "pub fn moved() {}\n")?;
        assert!(
            reads
                .publication_sources(&shared, std::iter::once(range))
                .is_err()
        );
        Ok(())
    }
}
