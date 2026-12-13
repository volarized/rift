//! MCP source resources use the selected source reader.

use rift_protocol::identity::{SOURCE_ADDRESS_PREFIX, SourceAddress, SourceNamespace};
use rift_protocol::read::ReadWarning;
use rift_protocol::source_bytes::{ReadSourceParams, ReadSourceResult, SourceContent};
use rmcp::ErrorData;
use rmcp::model::{ReadResourceResult, ResourceContents};

use super::{ReadAnswer, RiftMcp, wire};
use crate::failure::McpErrorExt as _;
use crate::output::ToolFailure;

struct SourceAnswer {
    result: ReadSourceResult,
    warnings: Vec<ReadWarning>,
}

impl ReadAnswer for SourceAnswer {
    fn warnings_mut(&mut self) -> &mut Vec<ReadWarning> {
        &mut self.warnings
    }
}

impl RiftMcp {
    pub(super) async fn read_source_resource(
        &self,
        uri: &str,
    ) -> Result<ReadResourceResult, ErrorData> {
        let refused = |detail: String| ErrorData::resource_not_found(detail, None);
        let address = SourceAddress::parse(uri).map_err(|error| refused(error.to_string()))?;
        let request = ReadSourceParams::bytes(address.clone());
        let result = if address.namespace() == SourceNamespace::Local {
            if address.selector("revision").is_some() {
                self.read_committed_source(address.clone())
                    .await
                    .map_err(|error| refused(error.to_string()))?
            } else {
                let answer = self
                    .read_at(None, move |reads| {
                        Ok(SourceAnswer {
                            result: reads.read_source(&request)?,
                            warnings: Vec::new(),
                        })
                    })
                    .await
                    .map_err(|error| refused(error.to_string()))?
                    .0;
                crate::output::log_warnings(&answer.warnings);
                answer.result
            }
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
                .read_source(&request)
                .await
                .map_err(|error| refused(error.to_string()))?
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

impl RiftMcp {
    /// Reads one committed file range from its Git blob on the worker pool.
    async fn read_committed_source(
        &self,
        address: SourceAddress,
    ) -> Result<ReadSourceResult, ToolFailure> {
        let deadline = self.request_deadline().await;
        let resolved = self
            .published_workspace(wire::ErrorPhase::Read, deadline)
            .await?;
        let read = self.revision_read(&resolved.published)?;
        self.blocking
            .run("committed source read", move || {
                rift_server::ReadService::read_committed_source(
                    &read.root,
                    &read.visibility,
                    read.limits.file_bytes_max(),
                    &address,
                )
            })
            .await
            .map_err(|error| error.mcp().tool_failure(wire::ErrorPhase::Read))
    }
}

pub(super) fn is_source(uri: &str) -> bool {
    uri.starts_with(SOURCE_ADDRESS_PREFIX)
}
