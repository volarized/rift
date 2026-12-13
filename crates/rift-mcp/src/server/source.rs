//! MCP source resources use the selected source reader.

use rift_protocol::identity::{SOURCE_ADDRESS_PREFIX, SourceAddress, SourceNamespace};
use rift_protocol::source_bytes::{ReadSourceParams, ReadSourceResult, SourceContent};
use rmcp::ErrorData;
use rmcp::model::{ReadResourceResult, ResourceContents};

use super::{ConfigurationState, RiftMcp, read_published, wire};

impl RiftMcp {
    pub(super) async fn read_source_resource(
        &self,
        uri: &str,
    ) -> Result<ReadResourceResult, ErrorData> {
        let refused = |detail: String| ErrorData::resource_not_found(detail, None);
        let address = SourceAddress::parse(uri).map_err(|error| refused(error.to_string()))?;
        let request = ReadSourceParams::bytes(address.clone());
        let result = if address.namespace() == SourceNamespace::Local {
            let root = self.root.clone();
            let source_root = self.source_root.clone();
            let base_limits = self.limits;
            let cache = self.blocking.content_cache();
            let reads = std::sync::Arc::clone(&read_published(&self.published).await.current.reads);
            self.blocking
                .run("local source bytes", move || {
                    let configuration = ConfigurationState::accept(&root);
                    let _ = configuration
                        .accepted
                        .as_ref()
                        .map_err(|error| error.as_ref().clone())?;
                    let limits = configuration.index_limits(base_limits)?;
                    let rift_protocol::identity::SourceTarget::Path(path) = request.uri.target()
                    else {
                        return rift_error::errors::server::read_source_unavailable()
                            .path(request.uri.to_string())
                            .fail();
                    };
                    let relative = request
                        .uri
                        .selector("submodule")
                        .map_or_else(|| path.clone(), |child| format!("{child}/{path}"));
                    let policy = rift_index::WorkspaceSourcePolicy::for_source(
                        &root,
                        limits,
                        &configuration.source_visibility(),
                        &configuration.text_inclusion(),
                        &relative,
                    )?;
                    if policy.source_root() != source_root {
                        return rift_error::errors::server::read_source_unavailable()
                            .path(request.uri.to_string())
                            .fail();
                    }
                    reads.read_source(&request, &policy, &cache)
                })
                .await
                .map_err(|error| refused(error.to_string()))?
        } else {
            let deadline = self.request_deadline().await;
            let resolved = self
                .published_workspace(wire::ErrorPhase::Read, deadline)
                .await
                .map_err(|error| refused(error.to_string()))?;
            let client = self
                .global
                .client(&resolved.published.configuration.global_configuration())
                .await
                .map_err(|error| refused(error.to_string()))?;
            client
                .read_source_with_evidence(&request)
                .await
                .map_err(|error| refused(error.to_string()))?
                .value
        };
        let ReadSourceResult::Read(read) = result else {
            return Err(refused(format!(
                "source bytes are unavailable at {address}"
            )));
        };
        let contents = read
            .contents
            .into_iter()
            .map(|content| match content {
                SourceContent::Text {
                    uri,
                    mime_type,
                    text,
                } => ResourceContents::text(text, uri.to_string()).with_mime_type(mime_type),
                SourceContent::Blob {
                    uri,
                    mime_type,
                    blob,
                } => ResourceContents::blob(blob, uri.to_string()).with_mime_type(mime_type),
            })
            .collect();
        Ok(ReadResourceResult::new(contents))
    }
}

pub(super) fn is_source(uri: &str) -> bool {
    uri.starts_with(SOURCE_ADDRESS_PREFIX)
}
