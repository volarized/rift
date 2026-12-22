//! MCP source resources use the selected source reader.

use rift_protocol::identity::{SOURCE_ADDRESS_PREFIX, SourceAddress, SourceNamespace};
use rift_protocol::source_bytes::{ReadSourceParams, ReadSourceResult, SourceContent};
use rmcp::ErrorData;
use rmcp::model::{ReadResourceResult, ResourceContents};

use rift_error::errors;
use rift_protocol::mcp_sources::{SourceLines, SourcesParams, SourcesToolResult};

use super::{ConfigurationState, RiftMcp, wire};
use crate::failure::McpErrorExt as _;
use crate::output::ToolFailure;

impl RiftMcp {
    /// Reads each address of `params` as one page of lines, in request order. A live address
    /// without a `revision` selector reads the commit `commit` names, when the context names one,
    /// and one without a `worktree` selector reads the worktree `worktree` the context names.
    pub(super) async fn read_sources(
        &self,
        params: &SourcesParams,
        commit: Option<&rift_protocol::revision::Revision>,
        worktree: &std::path::Path,
    ) -> Result<SourcesToolResult, ToolFailure> {
        let unavailable = |detail: String| {
            errors::server::read_unavailable()
                .operation("sources")
                .detail(detail)
                .error()
                .mcp()
                .tool_failure(wire::ErrorPhase::Read)
        };
        let commit = commit.and_then(|revision| match revision.point() {
            rift_protocol::revision::RevisionPoint::Commit(id) => Some(id.to_owned()),
            _ => None,
        });
        // The folder of the context worktree, when it is not the one this server serves.
        let other_worktree = tokio::fs::canonicalize(worktree)
            .await
            .ok()
            .filter(|folder| *folder != self.source_root)
            .and_then(|folder| folder.to_str().map(str::to_owned));
        let mut sources = Vec::new();
        for requested in params.source.as_slice() {
            let mut address = requested.clone();
            if let Some(folder) = &other_worktree
                && address.namespace() == SourceNamespace::Local
                && address.selector("worktree").is_none()
            {
                address = address
                    .with_selector("worktree", folder)
                    .map_err(|error| unavailable(error.to_string()))?;
            }
            if let Some(commit) = &commit
                && address.namespace() == SourceNamespace::Local
                && address.selector("revision").is_none()
                && address.selector("cached").is_none()
            {
                address = address
                    .with_selector("revision", commit)
                    .map_err(|error| unavailable(error.to_string()))?;
            }
            let content = self
                .read_source_content(&address)
                .await
                .map_err(|error| unavailable(error.message.to_string()))?;
            let content = qualified(content, &address)
                .map_err(|error| unavailable(error.message.to_string()))?;
            let SourceContent::Text { uri, text, .. } = content else {
                return Err(unavailable(format!("{address} holds no text")));
            };
            // A byte range starts at the line its first byte is on.
            let first_line = match uri.range() {
                Some(range) if range.start > 0 => {
                    1 + self
                        .newlines_before(&address, range.start)
                        .await
                        .map_err(|error| unavailable(error.message.to_string()))?
                }
                _ => 1,
            };
            let path = uri.target().value().to_owned();
            let page = SourceLines::page_of(
                uri,
                path,
                &text,
                first_line,
                params.page,
                params.max_results,
            )
            .ok_or_else(|| {
                errors::mcp::parameter_invalid()
                    .tool("sources")
                    .field("page")
                    .accepted("a page of the source, from 1")
                    .mcp()
                    .tool_failure(wire::ErrorPhase::Read)
            })?;
            sources.push(page);
        }
        Ok(SourcesToolResult {
            context: None,
            sources,
        })
    }

    /// The line breaks in the first `end` bytes of the file of `address`, read in pieces the
    /// source reader accepts.
    async fn newlines_before(&self, address: &SourceAddress, end: u64) -> Result<u64, ErrorData> {
        let file = address.without_range();
        let mut count = 0_u64;
        let mut start = 0_u64;
        while start < end {
            let piece_end = end.min(start + rift_protocol::read::SOURCE_READ_BYTES_MAX);
            let piece = file
                .with_range(rift_protocol::read::TextRange {
                    start,
                    end: piece_end,
                })
                .map_err(|error| ErrorData::invalid_params(error.to_string(), None))?;
            let content = self.read_source_content(&piece).await?;
            let bytes =
                whole_bytes(&content).map_err(|detail| ErrorData::invalid_params(detail, None))?;
            count += bytes.split(|byte| *byte == b'\n').count() as u64 - 1;
            start = piece_end;
        }
        Ok(count)
    }

    pub(super) async fn read_source_resource(
        &self,
        uri: &str,
    ) -> Result<ReadResourceResult, ErrorData> {
        let address = SourceAddress::parse(uri)
            .map_err(|error| ErrorData::invalid_params(error.to_string(), None))?;
        let content = self.read_source_content(&address).await?;
        Ok(ReadResourceResult::new(vec![resource_content(
            content, &address,
        )?]))
    }

    /// Reads the one content of `address` from the local root or the global endpoint, with
    /// its address as the reader resolved it.
    pub(super) async fn read_source_content(
        &self,
        address: &SourceAddress,
    ) -> Result<SourceContent, ErrorData> {
        let refused = |detail: String| ErrorData::invalid_params(detail, None);
        let selected = connection_source(address)?;
        let request = ReadSourceParams::bytes(selected);
        let deadline = self.request_deadline().await;
        let resolved = self
            .published_for_revisions(
                wire::ErrorPhase::Read,
                deadline,
                crate::server::HistoryRead::Skipped,
            )
            .await
            .map_err(ErrorData::from)?;
        let result = if address.namespace() == SourceNamespace::Local {
            let root = self.root.clone();
            let source_root = self.source_root.clone();
            let base_limits = self.limits;
            let cache = self.lanes.content_cache();
            let reads = std::sync::Arc::clone(&resolved.published.reads);
            self.lanes
                .read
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
        let mut contents = read.contents.into_iter();
        let (Some(content), None) = (contents.next(), contents.next()) else {
            return Err(refused(format!(
                "source answer of {address} is not one content"
            )));
        };
        Ok(content)
    }
}

fn connection_source(address: &SourceAddress) -> Result<SourceAddress, ErrorData> {
    let refused = |detail: String| ErrorData::invalid_params(detail, None);
    let mut selected = address.clone();
    if address.namespace() == SourceNamespace::Local {
        let mut uri = SourceAddress::builder(SourceNamespace::Local, address.target().clone());
        for key in ["project", "submodule", "revision", "cached", "profile"] {
            if let Some(value) = address.selector(key) {
                uri = uri.selector(key, value);
            }
        }
        if let Some(worktree) = address
            .selector("worktree")
            .filter(|value| *value != "local")
        {
            uri = uri.selector("worktree", worktree);
        }
        if let Some(range) = address.range() {
            uri = uri.range(range.clone());
        }
        selected = uri.build().map_err(|error| refused(error.to_string()))?;
    }
    Ok(selected)
}

fn resource_content(
    content: SourceContent,
    address: &SourceAddress,
) -> Result<ResourceContents, ErrorData> {
    Ok(match qualified(content, address)? {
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
}

/// `content` with the project and worktree `address` selects, as the reader leaves them out.
pub(super) fn qualified(
    mut content: SourceContent,
    address: &SourceAddress,
) -> Result<SourceContent, ErrorData> {
    let refused = |detail: String| ErrorData::invalid_params(detail, None);
    if address.namespace() == SourceNamespace::Local {
        let uri = match &mut content {
            SourceContent::Text { uri, .. } | SourceContent::Blob { uri, .. } => uri,
        };
        let mut selected = SourceAddress::builder(SourceNamespace::Local, uri.target().clone());
        for key in ["project", "worktree"] {
            if let Some(value) = address.selector(key) {
                selected = selected.selector(key, value);
            }
        }
        for key in ["submodule", "revision", "cached", "profile"] {
            if let Some(value) = uri.selector(key) {
                selected = selected.selector(key, value);
            }
        }
        if let Some(range) = uri.range() {
            selected = selected.range(range.clone());
        }
        *uri = selected
            .build()
            .map_err(|error| refused(error.to_string()))?;
    }
    Ok(content)
}

pub(super) fn is_source(uri: &str) -> bool {
    uri.starts_with(SOURCE_ADDRESS_PREFIX)
}

fn whole_bytes(content: &SourceContent) -> Result<Vec<u8>, String> {
    match content {
        SourceContent::Text { text, .. } => Ok(text.as_bytes().to_vec()),
        SourceContent::Blob { blob, .. } => data_encoding::BASE64
            .decode(blob.as_bytes())
            .map_err(|error| error.to_string()),
    }
}
