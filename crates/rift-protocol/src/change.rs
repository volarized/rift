//! Contribution changes between independently selected local states.

use crate::{
    identity::{SourceAddress, SourceNamespace, SourceTarget, SymbolAddress},
    symbol_read::SymbolBinding,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Selects one local repository state using Source selectors.
#[derive(Clone, Debug, Default, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
#[schemars(extend("examples" = [{"revision":"HEAD"}]))]
pub struct LocalState {
    /// The selected project.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    /// The selected worktree.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree: Option<String>,
    /// The selected submodule.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub submodule: Option<String>,
    /// The selected profile.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    /// The selected revision.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<String>,
    /// Selects the Git index when true; excludes `revision`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cached: bool,
}

impl LocalState {
    /// Constructs an exact Source address under these selectors.
    ///
    /// # Errors
    /// Refuses conflicting states or invalid Source selectors.
    pub fn source(&self, path: &str) -> Result<SourceAddress, rift_error::RiftError> {
        let mut builder =
            SourceAddress::builder(SourceNamespace::Local, SourceTarget::Path(path.to_owned()));
        for (key, value) in [
            ("project", &self.project),
            ("worktree", &self.worktree),
            ("submodule", &self.submodule),
            ("profile", &self.profile),
            ("revision", &self.revision),
        ] {
            if let Some(value) = value {
                builder = builder.selector(key, value);
            }
        }
        if self.cached {
            builder = builder.selector("cached", "true");
        }
        builder.build()
    }
}

/// Two states of the repository the change tool compares, each written as a context.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
#[schemars(extend("rift:since" = "v0.0.126"))]
#[schemars(extend("examples" = [{"from":"revision=HEAD"}]))]
pub struct ChangeParams {
    /// First state, as a context: `revision=main`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<crate::context::ReadContext>,
    /// Second state, as a context.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to: Option<crate::context::ReadContext>,
    /// Page of the answer. Starts at 1.
    #[serde(default = "default_page")]
    #[schemars(range(min = 1_u64))]
    pub page: u64,
    /// Entries per page.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 1_u64, max = crate::read::PAGE_LIMIT_MAX))]
    pub max_results: Option<u64>,
}

/// Two resolved local states, each as Source selectors, that one comparison reads.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
#[schemars(extend("examples" = [{"from":{"revision":"HEAD"},"to":{}}]))]
pub struct ChangeSelection {
    /// State before the change; omitted selectors use Source defaults.
    #[serde(default)]
    pub from: LocalState,
    /// State after the change; omitted selectors use Source defaults.
    #[serde(default)]
    pub to: LocalState,
    /// Results per page, at most 10,000.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 1_u64, max = crate::read::PAGE_LIMIT_MAX))]
    pub max_results: Option<u64>,
    /// The 1-based page to show from the full comparison.
    #[serde(default = "default_page")]
    #[schemars(range(min = 1_u64))]
    pub page: u64,
}

const fn default_page() -> u64 {
    1
}

impl Default for ChangeParams {
    fn default() -> Self {
        Self {
            from: None,
            to: None,
            page: default_page(),
            max_results: None,
        }
    }
}

impl Default for ChangeSelection {
    fn default() -> Self {
        Self {
            from: LocalState::default(),
            to: LocalState::default(),
            max_results: None,
            page: default_page(),
        }
    }
}

/// One contribution's Source address, binding and optional public symbol address.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
#[schemars(extend("examples" = [{"fqdn":"rift://symbol/rust/app#load","source":"rift://source?namespace=local&path=src/lib.rs#0-16"}]))]
pub struct ChangeIdentity {
    /// Public symbol address when the selected module establishes one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fqdn: Option<SymbolAddress>,
    /// Exact selected source contribution.
    pub source: SourceAddress,
    /// One-based line where the contribution begins in the state it was read from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<u64>,
    /// Stored resolver facts distinguishing this contribution.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binding: Option<SymbolBinding>,
}

/// The established effect of the comparison on one contribution.
#[derive(Clone, Copy, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ChangeKind {
    /// Bytes, binding or source path changed.
    Modified,
    /// This contribution was absent before.
    Added,
    /// This contribution is absent after.
    Removed,
    /// The file or folder cannot be read: whether it differs, or whether both states have it, is
    /// not known.
    Unreadable,
}

/// A Git submodule whose commit differs between the two states, or that holds edited files.
#[derive(Clone, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SubmoduleChange {
    /// Path of the submodule's folder in the project.
    pub path: String,
    /// Commit of the submodule in the first state; absent for an added submodule.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before: Option<String>,
    /// Commit of the submodule in the second state; absent for a removed submodule.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<String>,
    /// Whether live files of the submodule differ from the commit checked out there.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub edited_files: bool,
}

/// One shared contribution comparison record.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
#[schemars(extend("examples" = [{"kind":"modified","before":{"fqdn":"rift://symbol/rust/app#load","source":"rift://source?namespace=local&revision=HEAD&path=src/lib.rs#0-16"},"after":{"fqdn":"rift://symbol/rust/app#load","source":"rift://source?namespace=local&path=src/lib.rs#0-16"}}]))]
pub struct ContributionChange {
    /// Established contribution change.
    pub kind: ChangeKind,
    /// Contribution present before the change.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before: Option<ChangeIdentity>,
    /// Contribution present after the change.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<ChangeIdentity>,
    /// The submodule this record is about, in place of a contribution.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub submodule: Option<SubmoduleChange>,
    /// Path of the live file this record is about, in place of a contribution. The file cannot
    /// be read, so its symbols are not compared.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unreadable_file: Option<String>,
    /// Path of the live folder this record is about, in place of a contribution. The folder
    /// cannot be read, so none of its files is compared.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unreadable_folder: Option<String>,
}

/// Established contribution changes.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
#[schemars(extend("examples" = [{"changes":[],"pagination":{"page":1,"pages":0,"max_results":10,"total":0}}]))]
pub struct ChangeResult {
    /// The first state, as its `from:` line names it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<crate::context::AnswerContext>,
    /// The second state, as its `to:` line names it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to: Option<crate::context::AnswerContext>,
    /// Files that kept changing and syntax errors in the compared Cargo manifests.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<crate::read::ReadWarning>,
    /// Shared comparison records in stable order.
    pub changes: Vec<ContributionChange>,
    /// The requested page and full comparison size.
    pub pagination: crate::read::Pagination,
}

/// One side of a change as the `change` tool answers it: where the contribution is.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
#[schemars(extend("examples" = [{"source":"rift://source?namespace=local&path=src/config.rs#218-361","path":"src/config.rs","line":11}]))]
pub struct ChangeSide {
    /// Exact source of the contribution.
    pub source: SourceAddress,
    /// Path of the file below the repository root.
    pub path: String,
    /// One-based line where the contribution begins.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<u64>,
}

impl From<&ChangeIdentity> for ChangeSide {
    fn from(identity: &ChangeIdentity) -> Self {
        let path = match identity.source.target() {
            SourceTarget::Path(path) => path.clone(),
            _ => String::new(),
        };
        Self {
            source: identity.source.clone(),
            path,
            line: identity.line,
        }
    }
}

/// One changed symbol as the `change` tool answers it.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ChangeEntry {
    /// How the comparison affected the symbol.
    pub kind: ChangeKind,
    /// Public address of the symbol, when the selected module establishes one. An entry whose
    /// sources name no range is about the whole file and has none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub symbol: Option<SymbolAddress>,
    /// The symbol before the change.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before: Option<ChangeSide>,
    /// The symbol after the change.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<ChangeSide>,
    /// The submodule that changed; such an entry names no symbol.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub submodule: Option<SubmoduleChange>,
    /// Path of a live file that cannot be read, so its symbols are not compared; such an entry
    /// names no symbol.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unreadable_file: Option<String>,
    /// Path of a live folder that cannot be read, so none of its files is compared; such an
    /// entry names no symbol.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unreadable_folder: Option<String>,
}

impl From<&ContributionChange> for ChangeEntry {
    fn from(change: &ContributionChange) -> Self {
        let named = change.after.as_ref().or(change.before.as_ref());
        Self {
            kind: change.kind,
            symbol: named.and_then(|side| side.fqdn.clone()),
            before: change.before.as_ref().map(ChangeSide::from),
            after: change.after.as_ref().map(ChangeSide::from),
            submodule: change.submodule.clone(),
            unreadable_file: change.unreadable_file.clone(),
            unreadable_folder: change.unreadable_folder.clone(),
        }
    }
}

/// The answer of the `change` tool: the two states, the changes and the page counts.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
#[schemars(extend("examples" = [{"changes":[],"total":0,"page":1,"pages":0}]))]
pub struct ChangeToolResult {
    /// The first state, as its `from:` line names it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<crate::context::AnswerContext>,
    /// The second state, as its `to:` line names it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to: Option<crate::context::AnswerContext>,
    /// Files that kept changing and syntax errors in the compared Cargo manifests.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<crate::read::ReadWarning>,
    /// The changed symbols, files and submodules of this page, in stable order.
    pub changes: Vec<ChangeEntry>,
    /// Changes in all pages.
    pub total: u64,
    /// The page this answer serves, from 1.
    pub page: u64,
    /// Pages in all, zero without a change.
    pub pages: u64,
    /// Entries per page, which numbers the rows of a later page in the text.
    #[serde(skip)]
    pub max_results: u64,
}

impl From<ChangeResult> for ChangeToolResult {
    fn from(result: ChangeResult) -> Self {
        Self {
            warnings: result.warnings,
            from: result.from,
            to: result.to,
            changes: result.changes.iter().map(ChangeEntry::from).collect(),
            total: result.pagination.total,
            page: result.pagination.page,
            pages: result.pagination.pages,
            max_results: result.pagination.max_results,
        }
    }
}

impl ChangeToolResult {
    /// The page counts of this answer as the paging of the other tools states them.
    #[must_use]
    pub const fn pagination(&self) -> crate::read::Pagination {
        crate::read::Pagination {
            page: self.page,
            pages: self.pages,
            max_results: self.max_results,
            total: self.total,
        }
    }
}
