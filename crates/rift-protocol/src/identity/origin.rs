//! Origins that distinguish bytes under one release coordinate.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::Registry;

/// The selected source of a package release's bytes.
#[derive(
    Clone, Debug, Deserialize, Eq, Hash, JsonSchema, Ord, PartialEq, PartialOrd, Serialize,
)]
#[serde(tag = "kind", deny_unknown_fields, rename_all = "snake_case")]
pub enum ReleaseOrigin {
    /// A package registry and its canonical endpoint.
    Registry {
        /// The canonical endpoint the release came from.
        endpoint: Registry,
    },
    /// An exact commit of a Git repository.
    Git {
        /// Canonical repository URL.
        #[schemars(length(min = 1, max = 4096))]
        url: String,
        /// Complete lowercase Git commit id.
        #[schemars(regex(pattern = r"^(?:[0-9a-f]{40}|[0-9a-f]{64})$"))]
        commit: String,
    },
    /// A local source directory.
    Path {
        /// Local directory where the release was read.
        #[schemars(length(min = 1, max = 4096))]
        path: String,
    },
}

impl ReleaseOrigin {
    /// Registry endpoint when the selected origin is a registry.
    #[must_use]
    pub const fn registry(&self) -> Option<&Registry> {
        match self {
            Self::Registry { endpoint } => Some(endpoint),
            _ => None,
        }
    }

    pub(crate) fn valid_selection(
        package: bool,
        origin: Option<&Self>,
        registry: Option<&Registry>,
    ) -> bool {
        match (package, origin) {
            (true, Some(origin)) => {
                origin.is_valid()
                    && registry.is_none_or(|selected| origin.registry() == Some(selected))
            }
            (false, None) => registry.is_none(),
            _ => false,
        }
    }

    /// Whether this value identifies one accepted origin.
    #[must_use]
    pub fn is_valid(&self) -> bool {
        match self {
            Self::Registry { .. } => true,
            Self::Git { url, commit } => {
                url.len() <= 4096
                    && url::Url::parse(url).is_ok_and(|parsed| {
                        parsed.as_str() == url
                            && parsed.has_host()
                            && matches!(parsed.scheme(), "https" | "http" | "ssh" | "git")
                            && parsed.password().is_none()
                            && parsed.query().is_none()
                            && parsed.fragment().is_none()
                    })
                    && crate::revision::Revision::commit(commit).is_ok()
            }
            Self::Path { path } => {
                !path.is_empty() && path.len() <= 4096 && !path.chars().any(char::is_control)
            }
        }
    }
}

impl From<Registry> for ReleaseOrigin {
    fn from(endpoint: Registry) -> Self {
        Self::Registry { endpoint }
    }
}
