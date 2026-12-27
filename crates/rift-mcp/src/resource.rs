//! The workspace map resource published by the server.

use rift_protocol::map::WorkspaceMap;
use rmcp::ErrorData;
use rmcp::model::{ReadResourceResult, Resource, ResourceContents};

use crate::output::{MapText, OutputPolicy, log_warnings, resource_text};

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

/// The cached workspace map in the representations `output` names: text and JSON, or the text
/// alone.
pub(crate) fn map_answer(
    uri: &str,
    map: &WorkspaceMap,
    output: OutputPolicy,
) -> Result<ReadResourceResult, ErrorData> {
    log_warnings(&map.warnings);
    if output == OutputPolicy::Text {
        let text = resource_text(&MapText(map))?;
        return Ok(ReadResourceResult::new(vec![text_content(uri, text)]));
    }
    let body = serde_json::to_string(map)
        .unwrap_or_else(|error| unreachable!("the workspace map serializes: {error}"));
    Ok(answer(uri, resource_text(map)?, body))
}

/// One read answer: the compact text first, then the JSON body, both for `uri`.
fn answer(uri: &str, text: String, json: String) -> ReadResourceResult {
    ReadResourceResult::new(vec![
        text_content(uri, text),
        ResourceContents::text(json, uri).with_mime_type(RESOURCE_MEDIA_TYPE),
    ])
}

/// The compact text content of a resource read.
fn text_content(uri: &str, text: String) -> ResourceContents {
    ResourceContents::text(text, uri).with_mime_type(TEXT_MEDIA_TYPE)
}

#[cfg(test)]
mod tests {
    use super::{MAP_URI, map_answer};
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
    fn map_answer_carries_text_and_typed_json() {
        let map = empty_map();
        let answer = map_answer(MAP_URI, &map, OutputPolicy::All).expect("the map renders");
        let (compact, body) = contents(&answer, MAP_URI);
        assert_eq!(compact, "workspace map\nNo indexed files.\n");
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
        let answer = map_answer(MAP_URI, &map, OutputPolicy::All).expect("map renders");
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
        let answer = map_answer(MAP_URI, &map, OutputPolicy::All).expect("the map renders");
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
        let answer = map_answer(MAP_URI, &map, OutputPolicy::All).expect("the map renders");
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
        let answer = map_answer(MAP_URI, &map, OutputPolicy::All).expect("the map renders");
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
