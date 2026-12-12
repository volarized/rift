//! Exact collected source selection under one context.

use crate::identity::{Registry, SourceAddress, SourceNamespace};
use crate::index::WheelTag;

use super::{ContextOwner, GlobalContext, SelectedRelease, SelectionUnavailable};

impl GlobalContext {
    /// Selects the single release and artifact established by an exact source address.
    ///
    /// # Errors
    /// Refuses missing state, conflicting pins, ambiguous artifacts or uncovered source selectors.
    /// A tagged wheel requires established compatibility tags even when its filename is explicit.
    pub fn select_exact<'catalog>(
        &self,
        source: &SourceAddress,
        catalog: &'catalog [SelectedRelease],
        compatibility: &[WheelTag],
    ) -> Result<&'catalog SelectedRelease, SelectionUnavailable> {
        let owner = match source.namespace() {
            SourceNamespace::Local => return Err(SelectionUnavailable::Conflicting),
            SourceNamespace::Url => return Err(SelectionUnavailable::InsufficientCoverage),
            SourceNamespace::Git => ContextOwner::Repository {
                host: source
                    .selector("host")
                    .ok_or(SelectionUnavailable::Unavailable)?
                    .to_owned(),
                repository: source
                    .selector("repository")
                    .ok_or(SelectionUnavailable::Unavailable)?
                    .to_owned(),
            },
            SourceNamespace::Stdlib => ContextOwner::Runtime {
                runtime: source
                    .selector("runtime")
                    .ok_or(SelectionUnavailable::Unavailable)?
                    .to_owned(),
            },
            namespace => ContextOwner::Package {
                manager: namespace.as_str().to_owned(),
                registry: Registry::parse(
                    source
                        .selector("registry")
                        .ok_or(SelectionUnavailable::Unavailable)?,
                )
                .map_err(|_| SelectionUnavailable::Unavailable)?,
                name: source
                    .selector("package")
                    .ok_or(SelectionUnavailable::Unavailable)?
                    .to_owned(),
            },
        };
        let revision = source
            .selector("revision")
            .ok_or(SelectionUnavailable::InsufficientCoverage)?;
        let selected = self.select(&owner, Some(revision), None, catalog, compatibility)?;
        let mut exact = None;
        let mut failure = SelectionUnavailable::Unavailable;
        for entry in selected {
            match entry.accept_source(source) {
                Ok(())
                    if entry
                        .artifact()
                        .is_some_and(|artifact| !artifact.applicable(compatibility)) =>
                {
                    failure = SelectionUnavailable::InsufficientCoverage;
                }
                Ok(()) if exact.is_some_and(|held| held != entry) => {
                    return Err(SelectionUnavailable::Ambiguous);
                }
                Ok(()) => exact = Some(entry),
                Err(SelectionUnavailable::InsufficientCoverage) => {
                    failure = SelectionUnavailable::InsufficientCoverage;
                }
                Err(_) => {}
            }
        }
        exact.ok_or(failure)
    }
}
