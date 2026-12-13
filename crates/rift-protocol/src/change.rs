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

/// Independent local states compared by both change surfaces.
#[derive(Clone, Debug, Default, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
#[schemars(extend("examples" = [{"from":{"revision":"HEAD"},"to":{}}]))]
pub struct ChangeParams {
    /// State before the change; omitted selectors use Source defaults.
    #[serde(default)]
    pub from: LocalState,
    /// State after the change; omitted selectors use Source defaults.
    #[serde(default)]
    pub to: LocalState,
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
#[schemars(extend("examples" = [{"changes":[]}]))]
pub struct ChangeResult {
    /// Shared comparison records in stable order.
    pub changes: Vec<ContributionChange>,
}
