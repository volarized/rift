//! The workspace map resource published by the server.

use rift_protocol::map::{MAP_HUBS_MAX, MapHub, MapPagination, WorkspaceMap};
use rift_protocol::read::Pagination;
use rmcp::ErrorData;
use rmcp::model::{ReadResourceResult, Resource, ResourceContents};

use crate::output::{OutputPolicy, log_warnings, resource_text};

/// The workspace orientation snapshot.
pub(crate) const MAP_URI: &str = "rift://map";

/// The media type of the JSON content of a resource read, and of every listed resource.
const RESOURCE_MEDIA_TYPE: &str = "application/json";
/// The media type of the compact text content of a resource read.
const TEXT_MEDIA_TYPE: &str = "text/plain";

/// The MCP resource failure for invalid selections or unavailable bytes.
pub(crate) fn source_error(error: impl std::fmt::Display) -> ErrorData {
    ErrorData::invalid_params(error.to_string(), None)
}

/// The resource the server lists.
pub(crate) fn declared_resources() -> Vec<Resource> {
    vec![
        Resource::new(MAP_URI, "map")
            .with_title("Workspace map")
            .with_description(
                "Effective language settings and indexed totals, directories, entry points, \
                 most-referenced symbols, documentation paths, and dependencies.",
            )
            .with_mime_type(RESOURCE_MEDIA_TYPE),
    ]
}

/// Recognize page selections before the server validates their parameters.
pub(crate) fn is_map_uri(uri: &str) -> bool {
    uri.split_once('?').map_or(uri, |(base, _)| base) == MAP_URI
}

/// Select the first page or the one named by a continuation address.
pub(crate) fn map_page(uri: &str) -> Result<u64, ErrorData> {
    if uri == MAP_URI {
        return Ok(1);
    }
    uri.strip_prefix(MAP_URI)
        .and_then(|query| query.strip_prefix("?page="))
        .filter(|value| !value.starts_with('0') && value.bytes().all(|byte| byte.is_ascii_digit()))
        .and_then(|value| value.parse().ok())
        .ok_or_else(|| source_error(format!("Invalid map address {uri}. Read rift://map or follow pagination.next for a valid page.")))
}

/// All pages of one publication share their size and ranking.
#[derive(Clone, Debug)]
pub(crate) struct CachedMap {
    pub(crate) map: WorkspaceMap,
    ranked: std::sync::Arc<[MapHub]>,
    max_results: u64,
}

impl From<WorkspaceMap> for CachedMap {
    fn from(mut map: WorkspaceMap) -> Self {
        // Keep the tool page budget even when symbol addresses are long.
        // Check every chunk once per publication, never once per request.
        let limit = usize::try_from(
            rift_protocol::query::QueryConfiguration::default()
                .page_limit
                .bytes(),
        )
        .unwrap_or(usize::MAX);
        let mut max_results = MAP_HUBS_MAX;
        while max_results > 1
            && map
                .hubs
                .chunks(usize::try_from(max_results).unwrap_or(usize::MAX))
                .any(|rows| crate::proxy::encode_bounded(&rows, limit).is_err())
        {
            max_results /= 2;
        }
        // Clone only the overview on each read. Later pages borrow the ranking.
        let ranked = std::mem::take(&mut map.hubs);
        map.pagination = Some(pagination(ranked.len(), 1, max_results));
        map.hubs = ranked
            .iter()
            .take(usize::try_from(max_results).unwrap_or(usize::MAX))
            .cloned()
            .collect();
        Self {
            map,
            ranked: ranked.into(),
            max_results,
        }
    }
}

fn pagination(total: usize, page: u64, max_results: u64) -> MapPagination {
    let counts = Pagination::new(page, max_results, u64::try_from(total).unwrap_or(u64::MAX));
    let next = (page < counts.pages).then(|| format!("{MAP_URI}?page={}", page + 1));
    MapPagination { counts, next }
}

/// Wire fields shared with the first page of the ranking.
#[derive(serde::Serialize)]
struct MapContinuation<'a> {
    revision: &'a rift_protocol::read::TreeRevision,
    pagination: MapPagination,
    hubs: &'a [rift_protocol::map::MapHub],
}

impl CachedMap {
    /// Later pages borrow just the requested slice of the published ranking.
    pub(crate) fn continuation(
        &self,
        uri: &str,
        page: u64,
        output: OutputPolicy,
    ) -> Result<ReadResourceResult, ErrorData> {
        let pagination = pagination(self.ranked.len(), page, self.max_results);
        if page > pagination.counts.pages {
            return Err(source_error(
                "Page outside this map. Read rift://map to start again.",
            ));
        }
        if output == OutputPolicy::Text {
            return Ok(ReadResourceResult::new(vec![text_content(
                uri,
                resource_text(&self.map)?,
            )]));
        }
        let start = pagination.counts.offset();
        let end = start
            .saturating_add(usize::try_from(self.max_results).unwrap_or(usize::MAX))
            .min(self.ranked.len());
        let text = format!(
            "workspace map\nsymbols (page {page} of {})\n",
            pagination.counts.pages
        );
        let body = MapContinuation {
            revision: &self.map.revision,
            pagination,
            hubs: &self.ranked[start..end],
        };
        answer(uri, text, &body)
    }
}

/// Render the overview and its first page in the requested formats.
pub(crate) fn map_answer(
    uri: &str,
    map: &WorkspaceMap,
    output: OutputPolicy,
) -> Result<ReadResourceResult, ErrorData> {
    log_warnings(&map.warnings);
    let text = resource_text(map)?;
    if output == OutputPolicy::Text {
        return Ok(ReadResourceResult::new(vec![text_content(uri, text)]));
    }
    answer(uri, text, map)
}

/// Charge both contents, including escaping, against the same frame budget as tool answers.
fn answer(
    uri: &str,
    text: String,
    body: &impl serde::Serialize,
) -> Result<ReadResourceResult, ErrorData> {
    let json = serde_json::to_string(body).map_err(source_error)?;
    let result = ReadResourceResult::new(vec![
        text_content(uri, text),
        ResourceContents::text(json, uri).with_mime_type(RESOURCE_MEDIA_TYPE),
    ]);
    crate::proxy::encode_bounded(&result, crate::transport::ANSWER_BYTES_MAX)
        .map_err(|_| source_error("Map page exceeds the response limit. Open a smaller project and read rift://map again."))?;
    Ok(result)
}

/// The compact text content of a resource read.
fn text_content(uri: &str, text: String) -> ResourceContents {
    ResourceContents::text(text, uri).with_mime_type(TEXT_MEDIA_TYPE)
}

#[cfg(test)]
mod tests {
    use super::{CachedMap, MAP_URI, map_answer};
    use crate::output::OutputPolicy;
    use rift_protocol::map::WorkspaceMap;
    use rmcp::model::{ReadResourceResult, ResourceContents};

    /// The two contents one rendered answer carries, as compact text and as JSON.
    ///
    /// Asserts the order, the media types, and that both are for `uri`.
    fn contents(result: &ReadResourceResult, uri: &str) -> (String, String) {
        let [
            ResourceContents::TextResourceContents {
                uri: text_uri,
                mime_type: text_mime,
                text: compact,
                ..
            },
            ResourceContents::TextResourceContents {
                uri: json_uri,
                mime_type: json_mime,
                text: json,
                ..
            },
        ] = &result.contents[..]
        else {
            unreachable!("a resource read answers two text contents: {result:?}");
        };
        assert_eq!((text_uri.as_str(), json_uri.as_str()), (uri, uri));
        assert_eq!(text_mime.as_deref(), Some("text/plain"));
        assert_eq!(json_mime.as_deref(), Some("application/json"));
        (compact.clone(), json.clone())
    }

    /// Empty map under one revision, computed by nothing this test builds.
    fn empty_map() -> WorkspaceMap {
        WorkspaceMap {
            revision: rift_protocol::read::TreeRevision("3f9a1c2e00000000.1".to_owned()),
            worktrees: Vec::new(),
            worktree_limit: None,
            languages: Vec::new(),
            modules: Vec::new(),
            pagination: None,
            referenced_symbols: 0,
            hubs: Vec::new(),
            entry_points: Vec::new(),
            docs: Vec::new(),
            module_edges: Vec::new(),
            packages: Vec::new(),
            recommendations: Vec::new(),
            warnings: Vec::new(),
        }
    }

    #[test]
    fn map_pages_require_a_single_positive_page_number() {
        assert_eq!(super::map_page(MAP_URI).expect("first page"), 1);
        assert_eq!(
            super::map_page("rift://map?page=2").expect("second page"),
            2
        );
        for query in [
            "",
            "page=0",
            "page=-1",
            "page=2&page=1",
            "page=2&extra=3",
            "page=18446744073709551616",
        ] {
            assert!(super::map_page(&format!("{MAP_URI}?{query}")).is_err());
        }
        let cached = super::CachedMap::from(empty_map());
        assert!(
            cached
                .continuation("rift://map?page=2", 2, OutputPolicy::All)
                .is_err()
        );
    }

    #[test]
    fn map_answer_carries_text_and_typed_json() {
        let mut map = empty_map();
        let answer = map_answer(
            MAP_URI,
            &CachedMap::from(map.clone()).map,
            OutputPolicy::All,
        )
        .expect("the map renders");
        let (compact, body) = contents(&answer, MAP_URI);
        assert_eq!(compact, "workspace map\nNo indexed files.\n");
        map.pagination = Some(super::pagination(map.hubs.len(), 1, super::MAP_HUBS_MAX));
        assert_eq!(body, serde_json::to_string(&map).expect("map serializes"));
    }

    #[test]
    fn map_answer_lists_worktree_contexts_heads_and_index_states() {
        let mut map = empty_map();
        map.worktrees = serde_json::from_value(serde_json::json!([
            {
                "context": "worktree=.", "folder": "/work/example-project",
                "branch": "main", "head": "038ba410ffc77064f73241cbb1101cada0c8dd6f",
                "state": {"state": "indexed"}
            },
            {
                "context": "worktree=agent-a",
                "folder": "/work/example-project/.claude/worktrees/agent-a",
                "branch": "feat/toml-errors", "head": "4e1d2a9000000000000000000000000000000000",
                "state": {"state": "indexed"}
            },
            {
                "context": "worktree=codex-1",
                "folder": "/work/example-project/.codex/worktrees/codex-1",
                "head": "7c19d0e500000000000000000000000000000000",
                "state": {"state": "not_indexed"}
            }
        ]))
        .expect("worktree rows deserialize");
        let answer = map_answer(
            MAP_URI,
            &CachedMap::from(map.clone()).map,
            OutputPolicy::All,
        )
        .expect("map renders");
        let (text, json) = contents(&answer, MAP_URI);
        assert_eq!(
            text,
            concat!(
                "workspace map\n",
                "worktrees (2/3 indexed):\n",
                "  context: worktree=.       | /work/example-project                           | main             | HEAD 038ba410 | indexed\n",
                "  context: worktree=agent-a | /work/example-project/.claude/worktrees/agent-a | feat/toml-errors | HEAD 4e1d2a90 | indexed\n",
                "  context: worktree=codex-1 | /work/example-project/.codex/worktrees/codex-1  | detached         | HEAD 7c19d0e5 | not indexed\n",
                "No indexed files.\n",
            )
        );
        map.pagination = Some(super::pagination(map.hubs.len(), 1, super::MAP_HUBS_MAX));
        assert_eq!(
            serde_json::from_str::<WorkspaceMap>(&json).expect("map deserializes"),
            map
        );
    }

    #[test]
    fn map_text_lists_each_version_kind_with_its_file() {
        use rift_protocol::dependencies::PackageAvailability;
        use rift_protocol::map::{MapPackage, MapVersionKind};
        use rift_protocol::read::ProjectPath;
        let package = |manager: &str,
                       name: &str,
                       kind: MapVersionKind,
                       version: Option<&str>,
                       file: Option<&str>,
                       availability: PackageAvailability| MapPackage {
            manager: manager.to_owned(),
            name: name.to_owned(),
            registry: None,
            kind,
            version: version.map(str::to_owned),
            file: file.map(|file| ProjectPath(file.to_owned())),
            availability,
        };
        let mut map = empty_map();
        map.packages = vec![
            package(
                "cargo",
                "tokio",
                MapVersionKind::Requirement,
                Some("^1.53.1"),
                None,
                PackageAvailability::Canonical,
            ),
            package(
                "cargo",
                "local",
                MapVersionKind::Requirement,
                Some("0.4"),
                None,
                PackageAvailability::Path,
            ),
            package(
                "npm",
                "typescript",
                MapVersionKind::Requirement,
                Some("~5.9"),
                Some("package.json"),
                PackageAvailability::Canonical,
            ),
            package(
                "stdlib",
                "java",
                MapVersionKind::Channel,
                Some("stable"),
                Some(".sdkmanrc"),
                PackageAvailability::Canonical,
            ),
            package(
                "stdlib",
                "node",
                MapVersionKind::NotDeclared,
                None,
                None,
                PackageAvailability::Canonical,
            ),
            package(
                "stdlib",
                "python",
                MapVersionKind::Minimum,
                Some("3.11"),
                Some("pyproject.toml"),
                PackageAvailability::Canonical,
            ),
            package(
                "stdlib",
                "rust",
                MapVersionKind::Version,
                Some("1.98.1"),
                Some("rust-toolchain.toml"),
                PackageAvailability::Canonical,
            ),
        ];
        let answer = map_answer(MAP_URI, &CachedMap::from(map).map, OutputPolicy::All)
            .expect("the map renders");
        let (compact, _) = contents(&answer, MAP_URI);
        assert_eq!(
            compact,
            "workspace map\npackages:\n\
             \ttokio (cargo) | Version requirement: ^1.53.1\n\
             \tlocal (cargo | path) | Version requirement: 0.4\n\
             \ttypescript (npm) | Version requirement: ~5.9 | package.json\n\
             \tjava (stdlib) | Channel: stable | .sdkmanrc\n\
             \tnode (stdlib) | Version: not declared\n\
             \tpython (stdlib) | Minimum version: 3.11 | pyproject.toml\n\
             \trust (stdlib) | Version: 1.98.1 | rust-toolchain.toml\n\
             No indexed files.\n"
        );
    }

    #[test]
    fn map_text_prints_settings_without_a_command_for_hostile_names() {
        use rift_protocol::map::MapRecommendation;
        let mut map = empty_map();
        map.recommendations = vec![MapRecommendation {
            language: rift_protocol::read::Language::from_identity_segment("typescript")
                .expect("language identity"),
            root: ".".to_owned(),
            install: None,
            commands: Vec::new(),
            settings: vec![r#""profiles.project-1.root" = "a&b\nc""#.to_owned()],
        }];
        let answer = map_answer(MAP_URI, &CachedMap::from(map).map, OutputPolicy::All)
            .expect("the map renders");
        let text = format!("{answer:?}");
        assert!(text.contains("set in rift.toml: "), "{text}");
        assert!(!text.contains("rift config set"), "{text}");
    }

    #[test]
    fn map_text_lists_the_install_step_before_the_commands() {
        use rift_protocol::map::MapRecommendation;
        let mut map = empty_map();
        map.recommendations = vec![MapRecommendation {
            language: rift_protocol::read::Language::from_identity_segment("typescript")
                .expect("language identity"),
            root: ".".to_owned(),
            install: Some(
                "npm install --ignore-scripts --save-dev typescript-language-server typescript"
                    .to_owned(),
            ),
            commands: vec![
                "rift config set profiles.web.root web".to_owned(),
                "rift config set profiles.web.languages.typescript.lsp.package_manager npm"
                    .to_owned(),
            ],
            settings: Vec::new(),
        }];
        let answer = map_answer(MAP_URI, &CachedMap::from(map).map, OutputPolicy::All)
            .expect("the map renders");
        let (compact, _) = contents(&answer, MAP_URI);
        assert_eq!(
            compact,
            "workspace map\nlanguage server recommendations:\n\ttypescript | .\n\t\tinstall once \
             the user confirms: npm install --ignore-scripts --save-dev \
             typescript-language-server typescript\n\t\trift config set profiles.web.root \
             web\n\t\trift config set profiles.web.languages.typescript.lsp.package_manager \
             npm\nNo indexed files.\n"
        );
    }
}
