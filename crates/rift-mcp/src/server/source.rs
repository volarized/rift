//! MCP source resources use the selected source reader.

use rift_protocol::identity::{SOURCE_ADDRESS_PREFIX, SourceAddress, SourceNamespace};
use rift_protocol::read::ReadWarning;
use rift_protocol::source_bytes::{ReadSourceParams, ReadSourceResult, SourceContent};
use rmcp::ErrorData;
use rmcp::model::{ReadResourceResult, ResourceContents};

use super::{ReadAnswer, RiftMcp, wire};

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
            let git = address
                .selector("revision")
                .map(|revision| {
                    rift_protocol::revision::Revision::parse(&format!(
                        "rift://revision/git/{revision}"
                    ))
                })
                .transpose()
                .map_err(|error| refused(error.to_string()))?
                .and_then(|revision| revision.git_revision());
            let answer = self
                .read_at(git, move |reads| {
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

pub(super) fn is_source(uri: &str) -> bool {
    uri.starts_with(SOURCE_ADDRESS_PREFIX)
}
