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
    /// First state, as a context: `revision=main`. Omitted, the live files.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<crate::context::ReadContext>,
    /// Second state, as a context. Omitted, the live files.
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
    /// Shared comparison records in stable order.
    pub changes: Vec<ContributionChange>,
    /// The requested page and full comparison size.
    pub pagination: crate::read::Pagination,
}
