//! Git index identities retained by captured staged searches.

use std::path::Path;
use std::time::SystemTime;

use rift_protocol::identity::SymbolNamespace;
use rift_protocol::symbol_read::{CapturedView, CapturedViewId, SymbolUnavailableReason};

use super::{LocalSymbolViews, StagedSourceState};

impl LocalSymbolViews {
    /// Validates a recaptured Git index against this view's root, owner and selection.
    ///
    /// # Errors
    /// Returns the view refusal, or `view_context` when the staged selection moved.
    pub fn source_state(
        &self,
        id: &CapturedViewId,
        root: &Path,
        owner: &SymbolNamespace,
        selected: StagedSourceState,
    ) -> Result<CapturedView, SymbolUnavailableReason> {
        let view = self.captured_view_at(id, root, owner, SystemTime::now())?;
        let state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let held = state
            .views
            .get(id.as_str())
            .ok_or(SymbolUnavailableReason::ViewExpired)?;
        if held.source_state != Some(selected) {
            return Err(SymbolUnavailableReason::ViewContext);
        }
        Ok(view)
    }
    /// Keeps the revision of the first staged read across later services.
    ///
    /// # Errors
    /// Returns `view_expired` when the shared capture was released.
    pub fn staged_revision(
        &self,
        id: &CapturedViewId,
        first: Option<rift_index::WorkspaceRevision>,
    ) -> Result<Option<rift_index::WorkspaceRevision>, SymbolUnavailableReason> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let held = state
            .views
            .get_mut(id.as_str())
            .ok_or(SymbolUnavailableReason::ViewExpired)?;
        if held.source_revision.is_none() {
            held.source_revision = first;
        }
        Ok(held.source_revision)
    }
}
