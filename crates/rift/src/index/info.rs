//! The project tree and the stored state of its worktrees.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use rift_error::RiftError;
use rift_mcp::index_management::{self, SharedIndex, WorkspaceIndexInfo, WorktreeState};
use rift_protocol::identity::SymbolNamespace;

use crate::style::{StatusLine, table_size};

#[derive(Debug, serde::Serialize, schemars::JsonSchema)]
pub(crate) struct InfoReport {
    bytes: u64,
    shared_repository_bytes: u64,
    sync: String,
    projects: Vec<Project>,
    #[serde(skip)]
    expanded: bool,
    #[serde(skip)]
    list_worktrees: bool,
}

#[derive(Debug, serde::Serialize, schemars::JsonSchema)]
struct Project {
    name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    kind: Option<String>,
    path: PathBuf,
    bytes: u64,
    symbols: Option<u64>,
    edges: Option<u64>,
    profiles: Vec<Profile>,
    #[serde(skip_serializing_if = "Option::is_none")]
    worktrees: Option<Worktrees>,
    projects: Vec<Project>,
    #[serde(skip)]
    limit: u64,
}

#[derive(Debug, serde::Serialize, schemars::JsonSchema)]
struct Profile {
    name: String,
    bytes: u64,
    symbols: Option<u64>,
    edges: Option<u64>,
    #[serde(skip)]
    path: PathBuf,
}

#[derive(Debug, serde::Serialize, schemars::JsonSchema)]
struct Worktrees {
    indexed: usize,
    total: usize,
    items: Vec<Worktree>,
}

#[derive(Debug, serde::Serialize, schemars::JsonSchema)]
struct Worktree {
    context: String,
    path: PathBuf,
    branch: Option<String>,
    head: Option<String>,
    state: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    progress: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    indexed_head: Option<String>,
}

#[derive(Default)]
struct ReadState {
    folders: BTreeMap<PathBuf, u64>,
    shared: Vec<SharedIndex>,
    visited: BTreeSet<PathBuf>,
    syncing: bool,
}

impl ReadState {
    fn count(&mut self, row: &WorkspaceIndexInfo) {
        self.folders.insert(row.root.clone(), row.bytes);
        self.shared.extend(row.shared_index.clone());
        self.syncing |= row.syncing;
    }

    fn project(
        &mut self,
        root: &Path,
        name: String,
        kind: Option<String>,
    ) -> Result<Project, RiftError> {
        let home = std::env::home_dir();
        let info = index_management::current_info(root, home.as_deref())?;
        let own = &info.workspaces[0];
        self.visited.insert(own.root.clone());
        self.count(own);
        let mut project = Project {
            name,
            kind,
            path: own.root.clone(),
            bytes: own.bytes,
            symbols: own.counts.as_ref().map(|counts| counts.symbols),
            edges: own.counts.as_ref().map(|counts| counts.edges),
            profiles: Vec::new(),
            worktrees: None,
            projects: Vec::new(),
            limit: 0,
        };
        for row in &info.workspaces[1..] {
            if let SymbolNamespace::ProfileLocal { name } = &row.namespace {
                self.count(row);
                project.profiles.push(Profile {
                    name: name.clone(),
                    bytes: row.bytes,
                    path: row.root.clone(),
                    symbols: row.counts.as_ref().map(|counts| counts.symbols),
                    edges: row.counts.as_ref().map(|counts| counts.edges),
                });
            }
        }
        if project.kind.as_deref() != Some("submodule") {
            self.worktrees(&mut project, root)?;
        }
        let submodules = index_management::submodule_paths(root)?;
        let mut children: BTreeMap<PathBuf, (String, String)> = submodules
            .into_iter()
            .map(|path| {
                let name = path
                    .strip_prefix(root)
                    .unwrap_or(&path)
                    .to_string_lossy()
                    .into_owned();
                (path, (name, "submodule".to_owned()))
            })
            .collect();
        for row in &info.workspaces[1..] {
            if let SymbolNamespace::NamedLocal { name } = &row.namespace {
                children
                    .entry(row.root.clone())
                    .or_insert_with(|| (name.clone(), "project".to_owned()));
            }
        }
        let mut children: Vec<_> = children.into_iter().collect();
        children.sort_by(|left, right| left.1.0.cmp(&right.1.0));
        for (path, (name, kind)) in children {
            if !self.visited.contains(&path) {
                project
                    .projects
                    .push(self.project(&path, name, Some(kind))?);
            }
        }
        Ok(project)
    }
    fn worktrees(&mut self, project: &mut Project, root: &Path) -> Result<(), RiftError> {
        let entries = index_management::worktree_states(root)?;
        project.limit = super::worktree_limit(root, &entries)?;
        if let Some(entry) = entries.iter().find(|entry| entry.root == project.path)
            && let WorktreeState::Indexed { symbols, edges, .. } = entry.state
        {
            project.symbols = project.symbols.or(Some(symbols));
            project.edges = project.edges.or(Some(edges));
        }
        let mut items = Vec::new();
        let size = index_management::info(root)?;
        for entry in &entries {
            let row = size.workspaces.iter().find(|row| row.root == entry.root);
            if let Some(row) = row {
                self.count(row);
            }
            let (state, progress, indexed_head) = match &entry.state {
                WorktreeState::Indexed { head, .. } => (
                    "indexed",
                    None,
                    (entry.head.as_ref() != Some(head)).then(|| head.clone()),
                ),
                WorktreeState::Indexing { percent } => {
                    ("indexing", Some(f64::from(*percent) / 100.0), None)
                }
                WorktreeState::Queued => ("queued", None, None),
                WorktreeState::NotIndexed => ("not_indexed", None, None),
            };
            items.push(Worktree {
                context: format!("worktree={}", entry.name.as_deref().unwrap_or(".")),
                path: entry.root.clone(),
                branch: entry.branch.clone(),
                head: entry.head.clone(),
                state: state.to_owned(),
                progress,
                bytes: (state == "indexed").then(|| row.map_or(0, |row| row.bytes)),
                indexed_head,
            });
        }
        project.worktrees = Some(Worktrees {
            indexed: items.iter().filter(|row| row.state == "indexed").count(),
            total: items.len(),
            items,
        });
        Ok(())
    }
}

pub(super) async fn read(expanded: bool, list_worktrees: bool) -> Result<InfoReport, RiftError> {
    let mut report = crate::update::run_blocking(move || {
        let root = super::project_root(Path::new("."));
        let name = root
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        let mut state = ReadState::default();
        let project = state.project(&root, name, None)?;
        let shared_repository_bytes = SharedIndex::total_bytes(&state.shared);
        Ok(InfoReport {
            bytes: state
                .folders
                .values()
                .fold(shared_repository_bytes, |total, bytes| {
                    total.saturating_add(*bytes)
                }),
            shared_repository_bytes,
            sync: if state.syncing { "indexing" } else { "idle" }.to_owned(),
            projects: vec![project],
            expanded,
            list_worktrees,
        })
    })
    .await?;
    let mut paths = Vec::new();
    for project in &report.projects {
        project.paths(&mut paths);
    }
    let mut reads = tokio::task::JoinSet::new();
    for path in paths {
        if let Some(lock) = rift_mcp::read_serving(&path) {
            reads
                .spawn(async move { (path.clone(), rift_mcp::request_status(&lock, &path).await) });
        }
    }
    while let Some(joined) = reads.join_next().await {
        if let Ok((path, Some(status))) = joined
            && let Some(index) = status.index
            && index.indexing
        {
            "indexing".clone_into(&mut report.sync);
            for project in &mut report.projects {
                project.update(&path, index.symbols, index.edges);
            }
        }
    }
    Ok(report)
}

impl Project {
    fn paths(&self, paths: &mut Vec<PathBuf>) {
        paths.push(self.path.clone());
        paths.extend(self.profiles.iter().map(|profile| profile.path.clone()));
        for project in &self.projects {
            project.paths(paths);
        }
    }

    fn update(&mut self, path: &Path, symbols: Option<u64>, edges: Option<u64>) {
        if self.path == path && (symbols.is_some() || edges.is_some()) {
            self.symbols = symbols;
            self.edges = edges;
        }
        for profile in &mut self.profiles {
            if profile.path == path && (symbols.is_some() || edges.is_some()) {
                profile.symbols = symbols;
                profile.edges = edges;
            }
        }
        for project in &mut self.projects {
            project.update(path, symbols, edges);
        }
    }

    fn counts(&self) -> (usize, usize, usize, usize) {
        let (indexed, total) = self
            .worktrees
            .as_ref()
            .map_or((0, 0), |trees| (trees.indexed, trees.total));
        let mut counts = (1, self.profiles.len(), indexed, total);
        for project in &self.projects {
            let child = project.counts();
            counts.0 += child.0;
            counts.1 += child.1;
            counts.2 += child.2;
            counts.3 += child.3;
        }
        counts
    }
}

#[derive(Clone, Copy)]
struct TreeOptions {
    projects: bool,
    worktrees: bool,
}

struct Row {
    cells: Vec<String>,
    worktree: bool,
}

fn index_row(
    label: String,
    path: String,
    bytes: u64,
    symbols: Option<u64>,
    edges: Option<u64>,
) -> Row {
    let number = |count: Option<u64>, unit: &str| {
        count.map_or_else(|| "-".to_owned(), |count| format!("{count} {unit}"))
    };
    Row {
        cells: vec![
            label,
            path,
            size(bytes),
            number(symbols, "symbols"),
            number(edges, "edges"),
        ],
        worktree: false,
    }
}

fn size(bytes: u64) -> String {
    table_size(bytes).replace(".0 ", " ")
}

fn short(head: &str) -> &str {
    head.get(..8).unwrap_or(head)
}

impl Project {
    fn rows(
        &self,
        label: String,
        prefix: &str,
        options: TreeOptions,
        parent: Option<&str>,
        rows: &mut Vec<Row>,
        notes: &mut BTreeSet<String>,
    ) {
        rows.push(index_row(
            label,
            self.path.display().to_string(),
            self.bytes,
            self.symbols,
            self.edges,
        ));
        let children = self.profiles.len() + self.projects.len() + 1;
        let branch = |position: usize| {
            if position + 1 == children {
                "└─ "
            } else {
                "├─ "
            }
        };
        for (position, profile) in self.profiles.iter().enumerate() {
            rows.push(index_row(
                format!(
                    "{prefix}{}{name}:{profile}",
                    branch(position),
                    name = self.name,
                    profile = profile.name
                ),
                String::new(),
                profile.bytes,
                profile.symbols,
                profile.edges,
            ));
        }
        let position = self.profiles.len();
        if let Some(trees) = &self.worktrees {
            let label = format!("{prefix}{}", branch(position));
            let nested = format!(
                "{prefix}{}",
                if position + 1 == children {
                    "   "
                } else {
                    "│  "
                }
            );
            trees.rows(self, &label, &nested, options.worktrees, rows, notes);
        } else {
            rows.push(Row { cells: vec![format!("{prefix}{}a submodule: checked out in each worktree of {}, so it has no worktree list of its own", branch(position), parent.unwrap_or(&self.name))], worktree: false });
        }
        for (index, project) in self.projects.iter().enumerate() {
            let position = self.profiles.len() + 1 + index;
            let label = format!("{prefix}{}{}", branch(position), project.name);
            if options.projects {
                let next = format!(
                    "{prefix}{}",
                    if position + 1 == children {
                        "   "
                    } else {
                        "│  "
                    }
                );
                project.rows(label, &next, options, Some(&self.name), rows, notes);
            } else {
                rows.push(index_row(
                    label,
                    project.path.display().to_string(),
                    project.bytes,
                    project.symbols,
                    project.edges,
                ));
            }
        }
    }
}

impl Worktrees {
    fn rows(
        &self,
        project: &Project,
        label: &str,
        nested: &str,
        show: bool,
        rows: &mut Vec<Row>,
        notes: &mut BTreeSet<String>,
    ) {
        let marked = self
            .items
            .iter()
            .any(|row| row.state == "not_indexed" || row.indexed_head.is_some());
        rows.push(Row {
            cells: vec![format!(
                "{label}worktrees: {}/{} indexed{}",
                self.indexed,
                self.total,
                if marked { " *" } else { "" }
            )],
            worktree: false,
        });
        for tree in &self.items {
            if tree.indexed_head.is_some() {
                notes.insert(format!("* The server is stopped, and HEAD moved after the last index. The next read or sync updates it:\n  rift index sync --worktree {}", tree.context.trim_start_matches("worktree=")));
            }
        }
        if let Some(tree) = self.items.iter().find(|tree| tree.state == "not_indexed") {
            if u64::try_from(self.total).unwrap_or(u64::MAX) > project.limit {
                notes.insert(format!("* These worktrees weren't changed or read as recently as the {} newest,\n  the number server.workspaces sets in rift.toml.\n  Read them directly to trigger indexing, or run this command:\n  rift index sync --worktree {}\n  Keep more worktrees indexed: rift config set server.workspaces {}", project.limit, tree.context.trim_start_matches("worktree="), self.total));
            } else {
                notes.insert(format!("* These worktrees are not indexed. Read them directly to trigger indexing, or run this command:\n  rift index sync --worktree {}", tree.context.trim_start_matches("worktree=")));
            }
        }
        if show {
            for (index, tree) in self.items.iter().enumerate() {
                let state = match tree.state.as_str() {
                    "indexed" => tree.indexed_head.as_ref().map_or_else(
                        || "indexed".to_owned(),
                        |head| format!("indexed at {} *", short(head)),
                    ),
                    "indexing" => {
                        format!("indexing {:.0}%", tree.progress.unwrap_or(0.0) * 100.0)
                    }
                    "queued" => "queued".to_owned(),
                    _ => "not indexed *".to_owned(),
                };
                rows.push(Row {
                    cells: vec![
                        format!(
                            "{nested}{}{}",
                            if index + 1 == self.items.len() {
                                "└─ "
                            } else {
                                "├─ "
                            },
                            tree.context
                        ),
                        tree.branch.clone().unwrap_or_else(|| "detached".to_owned()),
                        tree.bytes.map_or_else(|| "-".to_owned(), size),
                        format!("HEAD {}", tree.head.as_deref().map_or("-", short)),
                        state,
                    ],
                    worktree: true,
                });
            }
        }
    }
}

impl InfoReport {
    pub(super) fn lines(&self) -> Vec<StatusLine> {
        let mut lines = Vec::new();
        if self.expanded {
            let counts =
                self.projects
                    .iter()
                    .map(Project::counts)
                    .fold((0, 0, 0, 0), |sum, next| {
                        (
                            sum.0 + next.0,
                            sum.1 + next.1,
                            sum.2 + next.2,
                            sum.3 + next.3,
                        )
                    });
            lines.push(format!(
                "Index: {}, of which the shared repository index {}. Sync: {}.",
                size(self.bytes),
                size(self.shared_repository_bytes),
                self.sync
            ));
            lines.push(format!(
                "Projects: {}. Profiles: {}. Worktrees: {}/{} indexed",
                counts.0, counts.1, counts.2, counts.3
            ));
            lines.push(String::new());
        }
        let mut rows = Vec::new();
        let mut notes = BTreeSet::new();
        for project in &self.projects {
            project.rows(
                project.name.clone(),
                "",
                TreeOptions {
                    projects: self.expanded,
                    worktrees: self.list_worktrees || self.expanded,
                },
                None,
                &mut rows,
                &mut notes,
            );
        }
        let mut widths = [0; 5];
        for row in &rows {
            if row.cells.len() == 5 {
                for (width, cell) in widths.iter_mut().zip(&row.cells) {
                    *width = (*width).max(console::measure_text_width(cell));
                }
            }
        }
        for row in rows {
            if row.cells.len() == 1 {
                lines.push(row.cells[0].clone());
                continue;
            }
            let cells: Vec<_> = row
                .cells
                .iter()
                .enumerate()
                .map(|(index, cell)| {
                    let padding =
                        " ".repeat(widths[index].saturating_sub(console::measure_text_width(cell)));
                    if index == 2 || index == 3 || (index == 4 && !row.worktree) {
                        format!("{padding}{cell}")
                    } else {
                        format!("{cell}{padding}")
                    }
                })
                .collect();
            lines.push(cells.join(" | ").trim_end().to_owned());
        }
        if !notes.is_empty() {
            lines.push(String::new());
            lines.extend(notes);
        }
        if !self.list_worktrees && !self.expanded {
            lines.push(String::new());
            lines.push("List the worktrees: rift index info --worktrees".to_owned());
        }
        lines
            .into_iter()
            .map(|line| StatusLine::bare().plain(line))
            .collect()
    }
}
