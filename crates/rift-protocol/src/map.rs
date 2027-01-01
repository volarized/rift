//! Wire model for the `rift://map` resource: a workspace orientation snapshot computed once
//! per index publication, with current worktree state attached when the server answers.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::configuration::CONFIGURATION_PATTERNS_MAX;
use crate::dependencies::PackageAvailability;
use crate::read::{ExactKind, Language, ProjectPath, ReadWarning, SymbolAddress, TreeRevision};
use crate::schema;
use crate::search::PathPattern;

/// Bytes one LSP process key may hold.
pub const MAP_LSP_PROCESS_KEY_BYTES_MAX: usize = 129;

/// Apply commands in one recommendation, at most: a new profile's root, then the language's
/// `lsp` property.
pub const MAP_RECOMMENDATION_COMMANDS_MAX: usize = 2;

/// Maximum number of symbols on a map page.
pub const MAP_HUBS_MAX: u64 = 20;

/// Position in the map's ranked list of symbols.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct MapPagination {
    /// Page number, page count, page size and total number of symbols.
    #[serde(flatten)]
    pub counts: crate::read::Pagination,
    /// Resource address of the next page. Absent on the last page.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next: Option<String>,
}

/// Workspace orientation snapshot served by `rift://map`. Carries per-language totals, the
/// directory tree indexed files sit under, the most-referenced symbols, entry points,
/// documentation paths, and the packages the workspace depends on. Computed once when the
/// index publishes and served from cache until the next publication. Worktree state is
/// read for each answer.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
#[schemars(transform = schema::declare_workspace_map_empty_defaults)]
pub struct WorkspaceMap {
    /// Tree revision of the publication this map was computed from.
    pub revision: TreeRevision,
    /// Repository worktrees, with the main worktree first. The server reads their current
    /// Git state and index state when it answers. Absent outside a Git repository.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub worktrees: Vec<MapWorktree>,
    /// The number of newest worktrees the server keeps indexed, the `server.workspaces`
    /// value of `rift.toml`. Absent when the server states no worktrees.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_limit: Option<u32>,
    /// Per-language totals and effective settings. Indexed languages come first; each
    /// group is sorted by language identity. Absent when empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub languages: Vec<MapLanguage>,
    /// Workspace directories holding indexed files, in path order, each carrying counts
    /// inclusive of its descendants. Absent when empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub modules: Vec<MapModule>,
    /// Page of ranked symbols served by this resource. The first page also holds
    /// the other sections. Absent on the complete, unpublished list.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pagination: Option<MapPagination>,
    /// Number of symbols with at least one reference across all pages.
    #[serde(default)]
    pub referenced_symbols: usize,
    /// Symbols on this page, ranked by reference count descending with identity
    /// breaking ties. Absent when empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hubs: Vec<MapHub>,
    /// Symbols carrying the `entrypoint` contribution, in identity order. Absent when empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub entry_points: Vec<SymbolAddress>,
    /// Markdown-language files, in path order. Absent when empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub docs: Vec<ProjectPath>,
    /// Modules the workspace resolved a reference between, ranked by that count descending
    /// with `from` then `to` breaking ties. A reference whose source or target is not
    /// project-located contributes none, and a reference between two files of one module is
    /// not an edge. Absent when empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub module_edges: Vec<MapModuleEdge>,
    /// Packages the workspace depends on, as its manifests, lockfiles, and language
    /// version files state them, in `manager`, `name`, then version order. Each entry
    /// carries what kind of version is stated and, when known, the file that states it.
    /// Absent when empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub packages: Vec<MapPackage>,
    /// Language servers not selected by this project's configuration, with exact commands that
    /// select them, and an install step for the user to confirm when the server is missing.
    /// Sorted by project folder and language. Absent when empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub recommendations: Vec<MapRecommendation>,
    /// Conditions that qualify this map. Absent when empty.
    #[serde(default, skip_serializing)]
    pub warnings: Vec<ReadWarning>,
}

/// One repository worktree and the index the server holds for it.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct MapWorktree {
    /// Context value that reads this worktree's live files.
    pub context: String,
    /// Canonical folder of the worktree.
    pub folder: String,
    /// Checked-out branch. Absent when detached.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    /// Full commit id that `HEAD` names. Absent on an unborn branch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head: Option<String>,
    /// Where this worktree stands in the index.
    pub state: MapWorktreeState,
}

/// Where one worktree stands in the index.
#[derive(Clone, Copy, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields, rename_all = "snake_case", tag = "state")]
pub enum MapWorktreeState {
    /// The index matches the live files.
    Indexed,
    /// A build runs.
    Indexing {
        /// Share of the build that is done, from 0 to 100.
        percent: u8,
    },
    /// The worktree waits for its build.
    Queued,
    /// The worktree has no index.
    NotIndexed,
}

/// One package the workspace depends on, with the kind of version stated for it and the
/// file that states it.
#[derive(Clone, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct MapPackage {
    /// Package manager or ecosystem name, such as `cargo`, or `stdlib` for a standard
    /// library.
    #[schemars(length(max = 128))]
    pub manager: String,
    /// Package name in that ecosystem.
    #[schemars(length(max = 4096))]
    pub name: String,
    /// Accepted registry endpoint. Absent for a path, Git repository, direct URL source, or
    /// standard library.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(length(min = 1, max = 4096))]
    pub registry: Option<String>,
    /// What `version` states: one release, a range of releases, the oldest supported
    /// release, a toolchain channel, or `not_declared` when no file states a version.
    pub kind: MapVersionKind,
    /// The stated value: a release such as `1.98.1`, a range with its operators such as
    /// `^1.53.1`, the oldest release such as `1.90`, or a channel such as `stable`. Absent
    /// when `kind` is `not_declared`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(length(min = 1, max = 4096))]
    pub version: Option<String>,
    /// The project file that states the version: a manifest such as `Cargo.toml` for a
    /// range, a lockfile such as `Cargo.lock` for a pinned release, or a language version
    /// file such as `rust-toolchain.toml`. Absent when a toolchain command reports the
    /// version, when no file states one, and for a package the configuration names.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<ProjectPath>,
    /// Whether a global package index can answer for this entry.
    pub availability: PackageAvailability,
}

/// The kind of version a map package states.
#[derive(
    Clone, Copy, Debug, Deserialize, Eq, JsonSchema, Ord, PartialEq, PartialOrd, Serialize,
)]
#[serde(rename_all = "snake_case")]
pub enum MapVersionKind {
    /// One exact release, as a lockfile, a toolchain file, or a toolchain command states it.
    Version,
    /// A range of releases, as a manifest states it.
    Requirement,
    /// The oldest supported release, such as `rust-version` in `Cargo.toml`.
    Minimum,
    /// A named toolchain channel, such as `stable`.
    Channel,
    /// No file states a version and no toolchain command ran, or the stated range admits
    /// every release.
    NotDeclared,
}

/// Indexed totals and effective settings for one exact language.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
#[schemars(transform = schema::declare_map_language_empty_defaults)]
pub struct MapLanguage {
    /// The exact language this count covers.
    pub language: Language,
    /// Indexed files selecting this language.
    #[schemars(range(min = 0_u64, max = 9_007_199_254_740_991_u64))]
    pub files: u64,
    /// Declarations this language's provider extracted from those files.
    #[schemars(range(min = 0_u64, max = 9_007_199_254_740_991_u64))]
    pub symbols: u64,
    /// Whether syntax, LSP service, and execution are enabled for matched paths.
    pub enabled: bool,
    /// Whether caller-provided code may run as this exact language.
    pub execution: bool,
    /// Whether a shipped syntax provider serves this exact language.
    pub syntax: bool,
    /// Effective path patterns selecting files for this language. Absent when empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(length(max = CONFIGURATION_PATTERNS_MAX))]
    pub include: Vec<PathPattern>,
    /// Effective path patterns removed from this language's selection. Absent when empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(length(max = CONFIGURATION_PATTERNS_MAX))]
    pub exclude: Vec<PathPattern>,
    /// Selected LSP process and its current state. Absent when none is configured.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lsp: Option<MapLsp>,
}

impl MapLanguage {
    /// Whether this language has indexed files or symbols.
    #[must_use]
    pub const fn has_indexed_content(&self) -> bool {
        self.files > 0 || self.symbols > 0
    }

    /// Counts collected from the syntax provider before effective settings are attached.
    #[must_use]
    pub fn indexed(language: Language, files: u64, symbols: u64) -> Self {
        Self {
            language,
            files,
            symbols,
            enabled: true,
            execution: false,
            syntax: true,
            include: Vec::new(),
            exclude: Vec::new(),
            lsp: None,
        }
    }
}

/// Selected LSP process for one exact language.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct MapLsp {
    /// Accepted process key. Inline processes use the exact language identity segment.
    #[schemars(length(min = 1, max = MAP_LSP_PROCESS_KEY_BYTES_MAX))]
    #[schemars(regex(pattern = r"^[a-z][a-z0-9._-]*(?::[a-z][a-z0-9._-]*)?$"))]
    pub process: String,
    /// Current process state.
    pub state: LspState,
}

/// Current state of one configured LSP process.
#[derive(
    Clone, Copy, Debug, Deserialize, Eq, JsonSchema, Ord, PartialEq, PartialOrd, Serialize,
)]
#[serde(rename_all = "snake_case")]
pub enum LspState {
    /// No child process is running.
    Stopped,
    /// Rift is starting the child process and initializing LSP.
    Starting,
    /// The process is analyzing workspace source.
    Analyzing,
    /// The process is ready to answer requests.
    Ready,
    /// The process ended or could not answer within its configured bounds.
    Failed,
}

/// One language server the project can select explicitly, installed or with its install
/// command.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct MapRecommendation {
    /// Exact language identity served by the recommended process.
    pub language: Language,
    /// Folder relative to this map's project. `.` selects the project itself.
    #[schemars(length(min = 1))]
    pub root: String,
    /// Exact command that installs a missing server, quoted for this server's operating system.
    /// A step for the user to confirm before it runs, never run unasked; it skips package
    /// scripts but still fetches packages into the project. Precedes `commands`. Absent when
    /// the server is installed or embedded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(length(min = 1))]
    pub install: Option<String>,
    /// Exact `rift config set` commands, one per property, run in order and quoted for this
    /// server's operating system. A new profile's `root` comes first.
    /// Absent when a name or path has a character outside letters, digits, `.`, `_`, `/` and
    /// `-`, which `settings` carries instead.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(length(max = MAP_RECOMMENDATION_COMMANDS_MAX), inner(length(min = 1)))]
    pub commands: Vec<String>,
    /// The `property = value` lines to write into `rift.toml` by hand, values as JSON strings,
    /// when a name or path is not plain enough for a printed command. No command is printed
    /// for it. Absent when `commands` applies the recommendation.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(length(max = MAP_RECOMMENDATION_COMMANDS_MAX), inner(length(min = 1)))]
    pub settings: Vec<String>,
}

/// Resolved references reaching from one listed module into another.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct MapModuleEdge {
    /// Project-relative directory the references were written in.
    pub from: ProjectPath,
    /// Project-relative directory the referenced declarations belong to.
    pub to: ProjectPath,
    /// Resolved references behind this pair.
    #[schemars(range(min = 0_u64, max = 9_007_199_254_740_991_u64))]
    pub references: u64,
}

/// One workspace directory holding indexed files, with counts inclusive of every descendant.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
#[schemars(transform = schema::declare_map_module_empty_defaults)]
pub struct MapModule {
    /// Project-relative directory path.
    pub path: ProjectPath,
    /// Indexed files under this directory, descendants included.
    #[schemars(range(min = 0_u64, max = 9_007_199_254_740_991_u64))]
    pub files: u64,
    /// Declarations under this directory, descendants included.
    #[schemars(range(min = 0_u64, max = 9_007_199_254_740_991_u64))]
    pub symbols: u64,
    /// Direct child directories, in path order. Absent when empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub children: Vec<MapModule>,
}

/// One of the workspace's most-referenced symbols.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct MapHub {
    /// The referenced symbol.
    pub symbol: SymbolAddress,
    /// What the symbol is in its provider's vocabulary, such as `trait` or `function`.
    pub kind: ExactKind,
    /// References this symbol's declaration received across the workspace.
    #[schemars(range(min = 0_u64, max = 9_007_199_254_740_991_u64))]
    pub references: u64,
}

#[cfg(test)]
mod tests {
    use schemars::schema_for;
    use serde_json::{Value, json};

    use super::*;

    fn map() -> WorkspaceMap {
        WorkspaceMap {
            revision: TreeRevision("4e1b6c1ab5d6ddbd.1764460800000123".to_owned()),
            worktrees: Vec::new(),
            worktree_limit: None,
            languages: vec![MapLanguage::indexed(
                Language::from_identity_segment("rust").expect("rust language"),
                214,
                3_402,
            )],
            modules: vec![MapModule {
                path: ProjectPath("crates".to_owned()),
                files: 214,
                symbols: 3_402,
                children: vec![MapModule {
                    path: ProjectPath("crates/rift-server".to_owned()),
                    files: 18,
                    symbols: 512,
                    children: Vec::new(),
                }],
            }],
            pagination: None,
            referenced_symbols: 1,
            hubs: vec![MapHub {
                symbol: SymbolAddress::parse("rift://symbol/rust/rift_server/read#ReadService")
                    .expect("canonical symbol FQDN"),
                kind: ExactKind("struct".to_owned()),
                references: 87,
            }],
            entry_points: vec![
                SymbolAddress::parse("rift://symbol/rust/rift#main")
                    .expect("canonical symbol FQDN"),
            ],
            docs: vec![ProjectPath("README.md".to_owned())],
            module_edges: vec![MapModuleEdge {
                from: ProjectPath("crates/rift-server".to_owned()),
                to: ProjectPath("crates/rift-protocol".to_owned()),
                references: 87,
            }],
            packages: vec![
                MapPackage {
                    manager: "cargo".to_owned(),
                    name: "tokio".to_owned(),
                    registry: None,
                    kind: MapVersionKind::Version,
                    version: Some("1.53.1".to_owned()),
                    file: None,
                    availability: PackageAvailability::Canonical,
                },
                MapPackage {
                    manager: "stdlib".to_owned(),
                    name: "rust".to_owned(),
                    registry: None,
                    kind: MapVersionKind::Minimum,
                    version: Some("1.90".to_owned()),
                    file: Some(ProjectPath("Cargo.toml".to_owned())),
                    availability: PackageAvailability::Canonical,
                },
                MapPackage {
                    manager: "stdlib".to_owned(),
                    name: "node".to_owned(),
                    registry: None,
                    kind: MapVersionKind::NotDeclared,
                    version: None,
                    file: None,
                    availability: PackageAvailability::Canonical,
                },
            ],
            recommendations: Vec::new(),
            warnings: Vec::new(),
        }
    }

    #[test]
    fn warnings_are_omitted_when_empty() {
        let value = serde_json::to_value(map()).expect("map serializes");
        assert!(value.get("warnings").is_none());
    }

    #[test]
    fn map_recommendations_round_trip_exact_apply_commands() {
        let mut snapshot = map();
        let commands = vec![
            "rift config set profiles.docs.root docs".to_owned(),
            "rift config set profiles.docs.languages.typescript.lsp.package_manager npm".to_owned(),
        ];
        snapshot.recommendations.push(MapRecommendation {
            language: Language::from_identity_segment("typescript").expect("language identity"),
            root: "docs".to_owned(),
            install: None,
            commands: commands.clone(),
            settings: Vec::new(),
        });
        let mut value = serde_json::to_value(&snapshot).expect("map serializes");
        assert_eq!(
            value["recommendations"][0],
            json!({
                "language":"typescript", "root":"docs", "commands":commands,
            })
        );
        assert_eq!(
            serde_json::from_value::<WorkspaceMap>(value.clone()).expect("map deserializes"),
            snapshot
        );
        value["recommendations"][0]["unknown"] = json!(true);
        assert!(serde_json::from_value::<WorkspaceMap>(value).is_err());
    }

    #[test]
    fn workspace_map_serializes_its_effective_state() {
        let value = serde_json::to_value(map()).expect("workspace map serializes");

        assert_eq!(
            value["revision"],
            json!("4e1b6c1ab5d6ddbd.1764460800000123")
        );
        assert_eq!(value["languages"][0]["language"], json!("rust"));
        assert_eq!(value["languages"][0]["files"], json!(214));
        assert_eq!(value["modules"][0]["path"], json!("crates"));
        assert_eq!(
            value["modules"][0]["children"][0]["path"],
            json!("crates/rift-server")
        );
        assert_eq!(
            value["hubs"][0]["symbol"],
            json!("rift://symbol/rust/rift_server/read#ReadService")
        );
        assert_eq!(value["hubs"][0]["kind"], json!("struct"));
        assert_eq!(
            value["entry_points"][0],
            json!("rift://symbol/rust/rift#main")
        );
        assert_eq!(value["docs"][0], json!("README.md"));
        assert_eq!(
            value["module_edges"][0],
            json!({
                "from": "crates/rift-server",
                "to": "crates/rift-protocol",
                "references": 87
            })
        );
        assert_eq!(
            value["packages"][0],
            json!({
                "manager": "cargo",
                "name": "tokio",
                "kind": "version",
                "version": "1.53.1",
                "availability": "canonical"
            }),
            "a pinned entry with no stating file omits the file"
        );
        assert_eq!(
            value["packages"][1],
            json!({
                "manager": "stdlib",
                "name": "rust",
                "kind": "minimum",
                "version": "1.90",
                "file": "Cargo.toml",
                "availability": "canonical"
            })
        );
        assert_eq!(
            value["packages"][2],
            json!({
                "manager": "stdlib",
                "name": "node",
                "kind": "not_declared",
                "availability": "canonical"
            })
        );
        assert_eq!(
            serde_json::from_value::<WorkspaceMap>(value.clone()).expect("map deserializes"),
            map()
        );
        assert!(value.get("pagination").is_none());
    }

    #[test]
    fn absent_collections_are_omitted_from_the_wire() {
        let mut empty = map();
        empty.languages.clear();
        empty.modules.clear();
        empty.hubs.clear();
        empty.referenced_symbols = 0;
        empty.entry_points.clear();
        empty.docs.clear();
        empty.module_edges.clear();
        let value = serde_json::to_value(&empty).expect("workspace map serializes");

        assert!(value.get("languages").is_none());
        assert!(value.get("modules").is_none());
        assert!(value.get("hubs").is_none());
        assert!(value.get("entry_points").is_none());
        assert!(value.get("docs").is_none());
        assert!(value.get("module_edges").is_none());
        assert!(value.get("recommendations").is_none());

        let deserialized: WorkspaceMap =
            serde_json::from_value(value).expect("omitted collections deserialize as empty");
        assert!(deserialized.languages.is_empty());
        assert!(deserialized.modules.is_empty());
    }

    #[test]
    fn a_module_with_no_children_omits_the_field() {
        let module = MapModule {
            path: ProjectPath("docs".to_owned()),
            files: 4,
            symbols: 0,
            children: Vec::new(),
        };
        let value = serde_json::to_value(module).expect("module serializes");
        assert!(value.get("children").is_none());
    }

    #[test]
    fn schema_bounds_only_the_recommendation_commands() {
        let schema = serde_json::to_value(schema_for!(WorkspaceMap)).expect("map schema");
        let recommendation = &schema["$defs"]["MapRecommendation"]["properties"];
        assert_eq!(
            recommendation["commands"]["maxItems"],
            json!(MAP_RECOMMENDATION_COMMANDS_MAX)
        );
    }

    #[test]
    fn schema_declares_empty_array_defaults() {
        let schema = serde_json::to_value(schema_for!(WorkspaceMap)).expect("map schema");
        let properties = &schema["properties"];
        for name in [
            "worktrees",
            "languages",
            "modules",
            "hubs",
            "entry_points",
            "docs",
            "module_edges",
            "packages",
            "recommendations",
        ] {
            assert_eq!(properties[name]["default"], json!([]), "field={name}");
        }
        let module = &schema["$defs"]["MapModule"]["properties"];
        assert_eq!(module["children"]["default"], json!([]));
    }

    #[test]
    fn unknown_members_are_refused() {
        let mut value = serde_json::to_value(map()).expect("workspace map serializes");
        value
            .as_object_mut()
            .expect("workspace map is an object")
            .insert("unknown".to_owned(), Value::Bool(true));

        assert!(serde_json::from_value::<WorkspaceMap>(value).is_err());
    }
}
