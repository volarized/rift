//! Released candidate edge reads through the shared occurrence contract.

use super::{
    EdgesParams, EdgesResult, Json, RiftMcp, read_failure, release, remote_edges,
    select_package_release, unavailable_release,
};

impl RiftMcp {
    pub(super) async fn release_edges(
        &self,
        owner: &rift_protocol::identity::SymbolAddressNamespace,
        mut params: EdgesParams,
    ) -> Result<Json<EdgesResult>, crate::server::ToolFailure> {
        let source = params.source.as_ref().ok_or_else(unavailable_release)?;
        let (mut registry, mut revision) =
            release::source_release(owner, source, params.revision.as_ref())
                .map_err(read_failure)?;
        registry =
            release::select_registry(registry, params.context.registry()).map_err(read_failure)?;
        let deadline = self.request_deadline().await;
        let resolved = self
            .published_workspace(crate::server::wire::ErrorPhase::Read, deadline)
            .await?;
        let resolved = self.with_known_dependency_context(resolved, deadline).await;
        resolved
            .published
            .configuration
            .accepted_for_tool(crate::server::wire::ErrorPhase::Read)?;
        let configuration = resolved.published.configuration.global_configuration();
        select_package_release(
            &configuration.registries,
            resolved.published.reads.dependency_context(),
            owner,
            &mut registry,
            &mut revision,
        )
        .map_err(read_failure)?;
        params.revision = Some(revision.ok_or_else(unavailable_release)?);
        params.context = owner
            .with_registry(registry.as_ref())
            .map_err(read_failure)?;
        remote_edges::read(self, &resolved, params, deadline)
            .await
            .map(Json)
    }
}
