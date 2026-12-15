//! Owner and publication selections carried by one HTTP read.

use rift_error::RiftError;
use rift_protocol::identity::Registry;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Owners and optional states selected before a read groups or pages its results.
#[derive(Clone, Debug, Default, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ReadContext {
    /// Registry package owners and importer-selected releases.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(length(max = crate::DEPENDENCY_ENTRIES_MAX))]
    pub packages: Vec<PackageSelection>,
    /// Collected repository owners and selected revisions.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(length(max = crate::DEPENDENCY_ENTRIES_MAX))]
    pub repositories: Vec<RepositorySelection>,
    /// Runtime owners and selected distribution versions.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(length(max = crate::DEPENDENCY_ENTRIES_MAX))]
    pub runtimes: Vec<RuntimeSelection>,
}

/// One package at its defining registry, optionally pinned to a recorded version.
#[derive(Clone, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PackageSelection {
    /// Package manager.
    #[schemars(length(min = 1, max = crate::PACKAGE_MANAGER_CHARS_MAX))]
    pub manager: String,
    /// Canonical defining registry endpoint.
    pub registry: Registry,
    /// Package name.
    #[schemars(length(min = 1, max = crate::PACKAGE_NAME_CHARS_MAX))]
    pub name: String,
    /// Importer-selected version. Omitted selects the catalog default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(length(min = 1, max = crate::PACKAGE_VERSION_CHARS_MAX))]
    pub version: Option<String>,
}

/// One collected repository, optionally pinned to a revision.
#[derive(Clone, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RepositorySelection {
    /// Repository host.
    #[schemars(length(min = 1, max = crate::PACKAGE_REGISTRY_CHARS_MAX))]
    pub host: String,
    /// Repository path on that host.
    #[schemars(length(min = 1, max = crate::PACKAGE_NAME_CHARS_MAX))]
    pub repository: String,
    /// Selected Git revision. Omitted selects the catalog default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(length(min = 1, max = crate::PACKAGE_VERSION_CHARS_MAX))]
    pub revision: Option<String>,
}

/// One runtime or compiler distribution, optionally pinned to a version.
#[derive(Clone, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RuntimeSelection {
    /// Runtime or compiler name.
    #[schemars(length(min = 1, max = crate::PACKAGE_MANAGER_CHARS_MAX))]
    pub runtime: String,
    /// Importer-selected distribution version. Omitted selects the catalog default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(length(min = 1, max = crate::PACKAGE_VERSION_CHARS_MAX))]
    pub version: Option<String>,
}

impl ReadContext {
    pub(crate) fn select_namespace(
        &self,
        owner: &rift_protocol::identity::SymbolNamespace,
        revision: Option<&rift_protocol::revision::Revision>,
    ) -> Result<Self, RiftError> {
        use rift_protocol::identity::SymbolNamespace;
        owner.validate()?;
        if owner.is_local() {
            return Ok(self.clone());
        }
        if revision.is_some_and(|revision| !revision.answers_for(owner)) {
            return Err(crate::failure::request_invalid(
                "read context",
                "revision",
                "revision selects another owner",
            ));
        }
        let requested = revision
            .and_then(|revision| revision.release_version())
            .map(str::to_owned);
        let mut selected = Self::default();
        match owner {
            SymbolNamespace::Package {
                manager,
                registry,
                name,
            } => {
                let registry = Registry::parse(registry)?;
                let pinned = self.packages.iter().find(|package| {
                    &package.manager == manager
                        && package.registry == registry
                        && &package.name == name
                });
                selected.packages.push(PackageSelection {
                    manager: manager.clone(),
                    registry,
                    name: name.clone(),
                    version: requested
                        .or_else(|| pinned.and_then(|package| package.version.clone())),
                });
            }
            SymbolNamespace::Runtime { runtime } => {
                let pinned = self
                    .runtimes
                    .iter()
                    .find(|selected| &selected.runtime == runtime);
                selected.runtimes.push(RuntimeSelection {
                    runtime: runtime.clone(),
                    version: requested
                        .or_else(|| pinned.and_then(|runtime| runtime.version.clone())),
                });
            }
            SymbolNamespace::Local
            | SymbolNamespace::NamedLocal { .. }
            | SymbolNamespace::ProfileLocal { .. }
            | SymbolNamespace::NamedProfileLocal { .. } => return Ok(self.clone()),
        }
        Ok(selected)
    }

    pub(crate) fn validate_limit(&self, maximum: usize) -> Result<(), RiftError> {
        if self
            .packages
            .len()
            .saturating_add(self.repositories.len())
            .saturating_add(self.runtimes.len())
            > maximum
        {
            return Err(crate::failure::request_invalid(
                "read context",
                "context",
                "owner selection bound exceeded",
            ));
        }
        Ok(())
    }

    pub(crate) fn validate(&self) -> Result<(), RiftError> {
        let count = self
            .packages
            .len()
            .saturating_add(self.repositories.len())
            .saturating_add(self.runtimes.len());
        let valid = count <= crate::DEPENDENCY_ENTRIES_MAX
            && self.packages.iter().all(|package| {
                rift_protocol::identity::SymbolNamespace::Package {
                    manager: package.manager.clone(),
                    registry: package.registry.to_string(),
                    name: package.name.clone(),
                }
                .namespace_iri()
                .is_ok()
            })
            && self.runtimes.iter().all(|runtime| {
                rift_protocol::identity::SymbolNamespace::<String>::Runtime {
                    runtime: runtime.runtime.clone(),
                }
                .namespace_iri()
                .is_ok()
            })
            && self.repositories.iter().all(|repository| {
                Registry::parse(&repository.host).is_ok_and(|host| !host.as_str().contains('/'))
                    && rift_protocol::identity::source_unit_path_is_valid(&repository.repository)
            });
        let valid = valid
            && self
                .packages
                .iter()
                .filter_map(|entry| entry.version.as_deref())
                .chain(
                    self.repositories
                        .iter()
                        .filter_map(|entry| entry.revision.as_deref()),
                )
                .chain(
                    self.runtimes
                        .iter()
                        .filter_map(|entry| entry.version.as_deref()),
                )
                .all(|state| {
                    !state.is_empty()
                        && state.len() <= crate::PACKAGE_VERSION_CHARS_MAX
                        && !state.chars().any(char::is_control)
                });
        if valid {
            Ok(())
        } else {
            Err(crate::failure::request_invalid(
                "read context",
                "context",
                "invalid owner selection or selection bound",
            ))
        }
    }
}

impl validator::Validate for ReadContext {
    fn validate(&self) -> Result<(), validator::ValidationErrors> {
        ReadContext::validate(self).map_err(|_| {
            let mut errors = validator::ValidationErrors::new();
            errors.add(
                "context",
                validator::ValidationError::new("invalid_owner_selection"),
            );
            errors
        })
    }
}

#[cfg(test)]
mod tests {
    use super::ReadContext;
    use serde_json::json;

    #[test]
    fn owner_selections_validate_states_and_the_combined_bound() {
        let value = json!({
            "packages":[{"manager":"cargo","registry":"crates.io","name":"demo","version":"1.0.0"}],
            "repositories":[{"host":"github.com","repository":"acme/demo","revision":"main"}],
            "runtimes":[{"runtime":"cpython","version":"3.12.9"}]
        });
        let context: ReadContext = serde_json::from_value(value.clone()).expect("context");
        context.validate().expect("valid owners and raw states");
        context.validate_limit(3).expect("exact combined bound");
        assert!(context.validate_limit(2).is_err());
        for (path, replacement) in [
            ("/packages/0/manager", ""),
            ("/packages/0/version", ""),
            ("/repositories/0/host", "github.com/path"),
            ("/repositories/0/repository", "../demo"),
            ("/repositories/0/revision", "bad\nrevision"),
            ("/runtimes/0/runtime", ""),
            ("/runtimes/0/version", ""),
        ] {
            let mut invalid = value.clone();
            *invalid.pointer_mut(path).expect("selection field") = json!(replacement);
            let context: ReadContext = serde_json::from_value(invalid).expect("selection shape");
            assert!(context.validate().is_err(), "{path}");
        }
        ReadContext::default().validate().expect("catalog defaults");
    }
    #[test]
    fn namespace_selection_uses_the_importer_pin_and_requested_release()
    -> Result<(), Box<dyn std::error::Error>> {
        let context: ReadContext = serde_json::from_value(json!({"packages":[
            {"manager":"cargo","registry":"crates.io","name":"demo","version":"1.0.0"},
            {"manager":"cargo","registry":"crates.io","name":"other","version":"2.0.0"}
        ]}))?;
        let owner = rift_protocol::identity::SymbolNamespace::registry_package(
            "cargo",
            "crates.io",
            "demo",
        )?;
        let selected = context.select_namespace(&owner, None)?;
        assert_eq!(selected.packages.len(), 1);
        assert_eq!(selected.packages[0].name, "demo");
        assert_eq!(selected.packages[0].version.as_deref(), Some("1.0.0"));
        let revision = rift_protocol::revision::Revision::release(&owner, "1.1.0")?;
        assert_eq!(
            context.select_namespace(&owner, Some(&revision))?.packages[0]
                .version
                .as_deref(),
            Some("1.1.0")
        );
        assert_eq!(
            context.select_namespace(&rift_protocol::identity::SymbolNamespace::Local, None)?,
            context
        );
        let other = rift_protocol::revision::Revision::parse("rift://revision/cargo/other@1.0.0")?;
        assert!(context.select_namespace(&owner, Some(&other)).is_err());
        Ok(())
    }
}
