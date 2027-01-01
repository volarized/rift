use std::collections::BTreeSet;

use rift_protocol::context::SelectionUnavailable;
use rift_protocol::dependencies::{PackageAvailability, PackageSelector};
use rift_protocol::identity::{Registry, SymbolAddressNamespace, SymbolNamespace};
use rift_protocol::revision::Revision;

use super::DependencyContext;
use crate::StandardLibrary;

impl DependencyContext {
    /// The selector recorded for one use. A caller can select one of several locked releases.
    #[must_use]
    pub fn selector_for_use(
        &self,
        owner: &SymbolNamespace,
        caller: &str,
    ) -> Option<PackageSelector> {
        let SymbolNamespace::Package {
            manager,
            registry,
            name,
        } = owner
        else {
            return None;
        };
        let key = (manager, name);
        let entries = self.entries();
        let start = entries.partition_point(|entry| (&entry.manager, &entry.name) < key);
        let mut matching = entries[start..]
            .iter()
            .take_while(|entry| (&entry.manager, &entry.name) == key)
            .filter(|entry| {
                entry.registry.as_ref() == Some(registry)
                    && entry.availability == PackageAvailability::Canonical
            });
        let mut choices = matching.clone();
        let first = choices.next()?;
        let entry = if choices.next().is_some() {
            if manager != "cargo" {
                return None;
            }
            let version = crate::reading::cargo_pin(&self.readings, caller, name)?;
            matching.find(|entry| entry.version.as_deref() == Some(version))?
        } else {
            first
        };
        entry
            .version
            .clone()
            .map(PackageSelector::Version)
            .or_else(|| entry.requirement.clone().map(PackageSelector::Requirement))
    }

    /// Selects the single recorded release for a package or runtime owner.
    ///
    /// A names-only read can use its catalog default when no exact version was observed.
    /// Multiple registries or versions require an explicit source or importer selection.
    ///
    /// # Errors
    /// Refuses ambiguous versions, conflicting registries or invalid recorded release facts.
    pub fn select_release(
        &self,
        owner: &SymbolAddressNamespace,
        registry: Option<&Registry>,
    ) -> Result<Option<Revision>, SelectionUnavailable> {
        self.select_release_origin(owner, registry, None)
            .map(|selected| selected.map(|(revision, _)| revision))
    }

    /// Checks an explicit release against the versions recorded for this owner.
    ///
    /// Several importer-selected versions can coexist. An exact endpoint selects one of
    /// them; an owner with no recorded version leaves selection to the catalog.
    ///
    /// # Errors
    /// Refuses a foreign owner, ambiguous origin or conflicting recorded release.
    pub fn accept_release(
        &self,
        owner: &SymbolAddressNamespace,
        registry: Option<&Registry>,
        revision: &Revision,
    ) -> Result<(), SelectionUnavailable> {
        self.select_release_origin(owner, registry, Some(revision))
            .map(|_| ())
    }

    /// Selects the recorded release and its defining registry together.
    ///
    /// An exact importer version can select one of several recorded releases. With no
    /// recorded version, the requested release and origin remain for the catalog to check.
    ///
    /// # Errors
    /// Refuses conflicting selectors, ambiguous versions or ambiguous registry mirrors.
    pub fn select_release_origin(
        &self,
        owner: &SymbolAddressNamespace,
        registry: Option<&Registry>,
        revision: Option<&Revision>,
    ) -> Result<Option<(Revision, Option<Registry>)>, SelectionUnavailable> {
        if revision.is_some_and(|revision| {
            !matches!(revision.point(),
            rift_protocol::revision::RevisionPoint::Release(selected, _) if selected == owner)
        }) {
            return Err(SelectionUnavailable::Conflicting);
        }
        let recorded = self.releases(owner, registry)?;
        let mut selected = recorded
            .iter()
            .filter(|(held, _)| revision.is_none_or(|revision| held == revision));
        let first = selected.next().cloned();
        if selected.next().is_some() {
            return Err(SelectionUnavailable::NoResultsFound);
        }
        if first.is_none() && !recorded.is_empty() {
            return Err(SelectionUnavailable::Conflicting);
        }
        Ok(first.or_else(|| revision.map(|revision| (revision.clone(), registry.cloned()))))
    }

    fn releases(
        &self,
        owner: &SymbolAddressNamespace,
        registry: Option<&Registry>,
    ) -> Result<BTreeSet<(Revision, Option<Registry>)>, SelectionUnavailable> {
        let mut selected = BTreeSet::new();
        let mut excluded_registry = false;
        for entry in self.entries() {
            if !matches_owner(entry, owner) {
                continue;
            }
            let Some(version) = &entry.version else {
                continue;
            };
            if entry.availability != rift_protocol::dependencies::PackageAvailability::Canonical {
                continue;
            }
            let origin = if owner.is_package() {
                let origin = entry
                    .registry
                    .as_deref()
                    .and_then(|value| Registry::parse(value).ok())
                    .ok_or(SelectionUnavailable::Unavailable)?;
                if registry.is_some_and(|registry| registry != &origin) {
                    excluded_registry = true;
                    continue;
                }
                Some(origin)
            } else {
                if registry.is_some() {
                    return Err(SelectionUnavailable::Conflicting);
                }
                None
            };
            let defining = owner
                .with_registry(origin.as_ref())
                .map_err(|_| SelectionUnavailable::Unavailable)?;
            let revision = Revision::release(&defining, version)
                .map_err(|_| SelectionUnavailable::Unavailable)?;
            selected.insert((revision, origin));
        }
        if selected.is_empty() && excluded_registry {
            return Err(SelectionUnavailable::Conflicting);
        }
        Ok(selected)
    }
}

fn matches_owner(
    entry: &rift_protocol::dependencies::PackageContextEntry,
    owner: &SymbolAddressNamespace,
) -> bool {
    match owner {
        SymbolNamespace::Package { manager, name, .. } => {
            entry.manager == *manager && entry.name == *name
        }
        SymbolNamespace::Runtime { runtime } => {
            entry.manager == crate::STANDARD_LIBRARY_MANAGER
                && StandardLibrary::from_name(&entry.name)
                    .is_some_and(|library| library.runtime() == runtime)
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rift_protocol::dependencies::RequestedPackage;

    #[test]
    fn ambiguous_versions_require_importer_or_exact_endpoint_selection() {
        let requested = |registry: &str, version: &str| RequestedPackage {
            manager: "cargo".into(),
            registry: Some(registry.into()),
            name: "beacon".into(),
            version: Some(version.into()),
        };
        let context = DependencyContext::default().with_requested(
            &[
                requested("crates.io", "1.0.0"),
                requested("crates.io", "2.0.0"),
            ],
            crate::PACKAGES_MAX,
        );
        let namespace = SymbolNamespace::Package {
            manager: "cargo".into(),
            registry: (),
            name: "beacon".into(),
        };
        assert_eq!(
            context.select_release(&namespace, None),
            Err(SelectionUnavailable::NoResultsFound)
        );
        let defining = namespace
            .with_registry(Some(&Registry::parse("crates.io").expect("registry")))
            .expect("owner");
        for version in ["1.0.0", "2.0.0"] {
            let release = Revision::release(&defining, version).expect("importer version");
            assert_eq!(context.accept_release(&namespace, None, &release), Ok(()));
        }
        assert_eq!(
            context.accept_release(
                &namespace,
                None,
                &Revision::release(&defining, "3.0.0").expect("foreign release")
            ),
            Err(SelectionUnavailable::Conflicting)
        );
        let selected = context
            .select_release_origin(
                &namespace,
                None,
                Some(&Revision::release(&defining, "2.0.0").expect("second version")),
            )
            .expect("second importer")
            .expect("recorded release");
        assert_eq!(selected.1.as_ref().map(Registry::as_str), Some("crates.io"));
        let mirror = Registry::parse("mirror.example/releases").expect("mirror");
        let context = DependencyContext::default().with_requested(
            &[
                requested("crates.io", "1.0.0"),
                requested(mirror.as_str(), "2.0.0"),
            ],
            crate::PACKAGES_MAX,
        );
        assert_eq!(
            context.select_release(&namespace, None),
            Err(SelectionUnavailable::NoResultsFound)
        );
        assert_eq!(
            context
                .select_release(&namespace, Some(&mirror))
                .expect("selected mirror")
                .expect("mirror version")
                .release_version(),
            Some("2.0.0")
        );
    }
    #[test]
    fn an_exact_version_cannot_choose_between_registry_mirrors() {
        let owner = SymbolNamespace::Package {
            manager: "cargo".into(),
            registry: (),
            name: "beacon".into(),
        };
        let context = DependencyContext::default().with_requested(
            &["crates.io", "mirror.example/releases"].map(|registry| RequestedPackage {
                manager: "cargo".into(),
                registry: Some(registry.into()),
                name: "beacon".into(),
                version: Some("1.0.0".into()),
            }),
            crate::PACKAGES_MAX,
        );
        let primary = Registry::parse("crates.io").expect("registry");
        let revision = Revision::release(
            &owner.with_registry(Some(&primary)).expect("owner"),
            "1.0.0",
        )
        .expect("version");
        assert_eq!(
            context.accept_release(&owner, None, &revision),
            Err(SelectionUnavailable::NoResultsFound)
        );
        let mirror = Registry::parse("mirror.example/releases").expect("mirror");
        let selected = context
            .select_release_origin(&owner, Some(&mirror), Some(&revision))
            .expect("exact mirror")
            .expect("release");
        assert_eq!(selected.1, Some(mirror));
    }
}
