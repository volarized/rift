//! MCP source resources use the selected source reader.

use rift_protocol::identity::{
    SOURCE_ADDRESS_PREFIX, SourceAddress, SourceNamespace, SourceTarget,
};
use rift_protocol::source_bytes::{
    ReadSourceParams, ReadSourceResult, SourceContent, SourceUnavailable,
};
use rift_protocol::symbol_read::{SymbolReadErrorContext, SymbolUnavailableReason};
use rmcp::ErrorData;
use rmcp::model::{ReadResourceResult, ResourceContents};

use rift_error::{RiftError, errors};
use rift_protocol::mcp_sources::{
    SourceEntry, SourceFailure, SourceLines, SourcesParams, SourcesToolResult,
};
use rift_protocol::read::{SOURCE_READ_BYTES_MAX, TextRange};

use super::{ConfigurationState, RequestDeadline, ResolvedWorkspace, RiftMcp, wire};
use crate::failure::{McpErrorExt as _, WireFailure as _};
use crate::output::ToolFailure;

/// What the read of one requested address gave.
enum SourceOutcome {
    /// The requested page of its lines.
    Page(Box<SourceLines>),
    /// The source ends before the requested page.
    Ended,
    /// The address that was read, and why it could not be.
    Failed(Box<SourceAddress>, RiftError),
}

/// One source as text: its address as the reader resolved it, the selected text, and the
/// one-based line of its file the text starts on.
struct SourceText {
    address: SourceAddress,
    text: String,
    first_line: u64,
}

impl RiftMcp {
    /// Reads each address of `params` as one page of lines, in request order. A live address
    /// without a `revision` selector reads the commit `commit` names, when the context names one,
    /// and one without a `worktree` selector reads the worktree `worktree` the context names.
    ///
    /// The waits for the index and for the global endpoint share one deadline. In a list, an
    /// address that cannot be read answers with its own error beside the others, and a source that
    /// ends before the page is left out.
    ///
    /// # Errors
    /// Returns the failure of a single address, and `parameter_invalid` naming `page` when no
    /// address has the page.
    pub(super) async fn read_sources(
        &self,
        params: &SourcesParams,
        commit: Option<&rift_protocol::revision::Revision>,
        worktree: &std::path::Path,
    ) -> Result<SourcesToolResult, ToolFailure> {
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
        let deadline = self.request_deadline().await;
        let resolved = self
            .published_for_revisions(
                wire::ErrorPhase::Read,
                deadline,
                crate::server::HistoryRead::Skipped,
            )
            .await?;
        let requested = params.source.as_slice();
        // Local files first: a global index that does not answer takes the time of no file.
        let mut positions = (0..requested.len()).collect::<Vec<_>>();
        positions
            .sort_by_key(|position| requested[*position].namespace() != SourceNamespace::Local);
        let mut outcomes = Vec::with_capacity(requested.len());
        for position in positions {
            let outcome = self
                .source_outcome(
                    &resolved,
                    &requested[position],
                    (other_worktree.as_deref(), commit.as_deref()),
                    (params.page, params.max_results),
                    deadline,
                )
                .await;
            outcomes.push((position, outcome));
        }
        outcomes.sort_by_key(|(position, _)| *position);
        let mut sources = Vec::with_capacity(outcomes.len());
        let mut ended = false;
        for (_, outcome) in outcomes {
            match outcome {
                SourceOutcome::Page(lines) => sources.push(SourceEntry::Lines(*lines)),
                SourceOutcome::Ended => ended = true,
                SourceOutcome::Failed(_, error) if requested.len() == 1 => {
                    return Err(super::candidates::read_failure(error));
                }
                SourceOutcome::Failed(source, error) => {
                    let failure = error.mcp().wire_error(wire::ErrorPhase::Read);
                    sources.push(SourceEntry::Failed(SourceFailure {
                        source: *source,
                        context: None,
                        code: failure.code,
                        message: failure.message,
                    }));
                }
            }
        }
        let read = sources
            .iter()
            .any(|entry| matches!(entry, SourceEntry::Lines(_)));
        if ended && !read {
            return Err(errors::mcp::parameter_invalid()
                .tool("sources")
                .field("page")
                .accepted("a page of the source, from 1")
                .mcp()
                .tool_failure(wire::ErrorPhase::Read));
        }
        Ok(SourcesToolResult {
            context: None,
            sources,
        })
    }

    /// Reads page `page` of `requested`, at `max_results` lines per page, a global source until
    /// `deadline`. `worktree` and `commit` are what the context selects for a live address that
    /// names none.
    async fn source_outcome(
        &self,
        resolved: &ResolvedWorkspace,
        requested: &SourceAddress,
        (worktree, commit): (Option<&str>, Option<&str>),
        (page, max_results): (u64, u64),
        deadline: RequestDeadline,
    ) -> SourceOutcome {
        let address = match selected_address(requested, worktree, commit) {
            Ok(address) => address,
            Err(error) => return SourceOutcome::Failed(Box::new(requested.clone()), error),
        };
        let read = if address.namespace() == SourceNamespace::Local {
            self.local_source_text(&address).await
        } else {
            let read = Box::pin(self.global_source_text(resolved, &address));
            tokio::time::timeout_at(deadline.at(), read)
                .await
                .unwrap_or_else(|_elapsed| {
                    errors::client::request_failed()
                        .operation("sources")
                        .reason("the request deadline elapsed")
                        .fail()
                })
        };
        match read {
            Ok(SourceText {
                address,
                text,
                first_line,
            }) => {
                let path = address.target().value().to_owned();
                SourceLines::page_of(address, path, &text, first_line, page, max_results)
                    .map_or(SourceOutcome::Ended, |lines| {
                        SourceOutcome::Page(Box::new(lines))
                    })
            }
            Err(error) => SourceOutcome::Failed(Box::new(address), error),
        }
    }

    /// The text of a local address. The text and its line come from one read of the file, which
    /// may be as large as a file the index accepts.
    async fn local_source_text(&self, address: &SourceAddress) -> Result<SourceText, RiftError> {
        let selected = connection_source(address)?;
        let selection = self.source_selection();
        let cache = self.lanes.content_cache();
        let (file, text, first_line) = self
            .lanes
            .read
            .run("local source text", move || {
                let policy = selection.policy(&selected)?;
                let (file, bytes) =
                    rift_server::ReadService::read_source_file(&selected, &policy, &cache)?;
                let (text, first_line) = text_of_range(&selected, &bytes)?;
                let file = match selected.range() {
                    Some(range) => file.with_range(range.clone())?,
                    None => file,
                };
                Ok((file, text, first_line))
            })
            .await?;
        Ok(SourceText {
            address: qualified_address(&file, address)?,
            text,
            first_line,
        })
    }

    /// The text of an address the global index holds. Its bytes never change, so a range over the
    /// bound of one read, and the lines before a range, are read in pieces.
    async fn global_source_text(
        &self,
        resolved: &ResolvedWorkspace,
        address: &SourceAddress,
    ) -> Result<SourceText, RiftError> {
        let client = self
            .global
            .client(&resolved.published.configuration.global_configuration())
            .await?;
        let (bytes, first_line) = match address.range() {
            Some(range) => {
                let before = global_bytes(&client, address, 0..range.start).await?;
                (
                    global_bytes(&client, address, range.start..range.end).await?,
                    line_after(&before),
                )
            }
            None => (global_read(&client, address).await?, 1),
        };
        let text = String::from_utf8(bytes).map_err(|_| not_text(address))?;
        Ok(SourceText {
            address: address.clone(),
            text,
            first_line,
        })
    }

    /// What a read of a local source selects its file with.
    fn source_selection(&self) -> SourceSelection {
        SourceSelection {
            root: self.root.clone(),
            source_root: self.source_root.clone(),
            limits: self.limits,
        }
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
        let selected = connection_source(address).map_err(|error| refused(error.to_string()))?;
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
            let selection = self.source_selection();
            let cache = self.lanes.content_cache();
            let reads = std::sync::Arc::clone(&resolved.published.reads);
            self.lanes
                .read
                .run("local source bytes", move || {
                    let policy = selection.policy(&request.uri)?;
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

/// The served root and bounds a local source is read under.
struct SourceSelection {
    root: std::path::PathBuf,
    source_root: std::path::PathBuf,
    limits: rift_index::WorkspaceIndexLimits,
}

impl SourceSelection {
    /// The policy of the current configuration that reads the file of `address` alone.
    fn policy(
        &self,
        address: &SourceAddress,
    ) -> Result<rift_index::WorkspaceSourcePolicy, RiftError> {
        let unavailable = || {
            errors::server::read_source_unavailable()
                .path(address.to_string())
                .error()
        };
        let configuration = ConfigurationState::accept(&self.root);
        let _ = configuration
            .accepted
            .as_ref()
            .map_err(|error| error.as_ref().clone())?;
        let limits = configuration.index_limits(self.limits)?;
        let SourceTarget::Path(path) = address.target() else {
            return Err(unavailable());
        };
        let relative = address
            .selector("submodule")
            .map_or_else(|| path.clone(), |child| format!("{child}/{path}"));
        let policy = rift_index::WorkspaceSourcePolicy::for_source(
            &self.root,
            limits,
            &configuration.source_visibility(),
            &configuration.text_inclusion(),
            &relative,
        )?;
        if policy.source_root() != self.source_root {
            return Err(unavailable());
        }
        Ok(policy)
    }
}

/// `requested` with the worktree and commit the context selects, where a live address names
/// none.
fn selected_address(
    requested: &SourceAddress,
    worktree: Option<&str>,
    commit: Option<&str>,
) -> Result<SourceAddress, RiftError> {
    let mut address = requested.clone();
    if address.namespace() != SourceNamespace::Local {
        return Ok(address);
    }
    if let Some(folder) = worktree
        && address.selector("worktree").is_none()
    {
        address = address.with_selector("worktree", folder)?;
    }
    if let Some(commit) = commit
        && address.selector("revision").is_none()
        && address.selector("cached").is_none()
    {
        address = address.with_selector("revision", commit)?;
    }
    Ok(address)
}

/// The text `address` selects in `bytes`, its whole file, and the one-based line it starts on.
fn text_of_range(address: &SourceAddress, bytes: &[u8]) -> Result<(String, u64), RiftError> {
    let (before, selected) = match address.range() {
        None => (&bytes[..0], bytes),
        Some(range) => usize::try_from(range.start)
            .ok()
            .zip(usize::try_from(range.end).ok())
            .and_then(|(start, end)| Some((bytes.get(..start)?, bytes.get(start..end)?)))
            .ok_or_else(|| {
                errors::server::read_invalid()
                    .field("source")
                    .violation(format!(
                        "the range {}-{} ends after the {} bytes of the file",
                        range.start,
                        range.end,
                        bytes.len()
                    ))
                    .error()
            })?,
    };
    let text = std::str::from_utf8(selected).map_err(|_| not_text(address))?;
    Ok((text.to_owned(), line_after(before)))
}

/// The one-based line that starts, or goes on, after `before`, the first bytes of a file.
fn line_after(before: &[u8]) -> u64 {
    before.split(|byte| *byte == b'\n').count() as u64
}

fn not_text(address: &SourceAddress) -> RiftError {
    errors::server::read_source_not_text()
        .path(address.to_string())
        .error()
}

/// The bytes `range` holds in the global file of `address`, read in pieces of the bound of one
/// read.
async fn global_bytes(
    client: &rift_cloud_client::GlobalClient,
    address: &SourceAddress,
    range: std::ops::Range<u64>,
) -> Result<Vec<u8>, RiftError> {
    let mut bytes = Vec::new();
    let mut start = range.start;
    while start < range.end {
        let end = range.end.min(start.saturating_add(SOURCE_READ_BYTES_MAX));
        let piece = address.with_range(TextRange { start, end })?;
        bytes.extend(global_read(client, &piece).await?);
        start = end;
    }
    Ok(bytes)
}

/// The bytes of one global read.
async fn global_read(
    client: &rift_cloud_client::GlobalClient,
    address: &SourceAddress,
) -> Result<Vec<u8>, RiftError> {
    let result = client
        .read_source_with_evidence(&ReadSourceParams::bytes(address.clone()))
        .await?
        .value;
    let detail = address.to_string();
    let content = match result {
        ReadSourceResult::Read(read) => read.contents.into_iter().next(),
        ReadSourceResult::Unavailable(SourceUnavailable::Unavailable { reason }) => {
            return Err(match reason {
                SymbolUnavailableReason::NoResultsFound => {
                    errors::server::read_not_found().path(detail).error()
                }
                SymbolUnavailableReason::ResultBound => errors::server::read_invalid()
                    .field("source")
                    .violation("the source is larger than one read; name a byte range")
                    .error(),
                reason => reason.read_error("sources", &SymbolReadErrorContext::new(&detail)),
            });
        }
    };
    match content {
        Some(SourceContent::Text { text, .. }) => Ok(text.into_bytes()),
        // A piece that ends inside a character is no text on its own.
        Some(SourceContent::Blob { blob, .. }) => data_encoding::BASE64
            .decode(blob.as_bytes())
            .map_err(|_| not_text(address)),
        None => errors::server::read_source_unavailable()
            .path(detail)
            .fail(),
    }
}

fn connection_source(address: &SourceAddress) -> Result<SourceAddress, RiftError> {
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
        selected = uri.build()?;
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
fn qualified(
    mut content: SourceContent,
    address: &SourceAddress,
) -> Result<SourceContent, ErrorData> {
    let refused = |detail: String| ErrorData::invalid_params(detail, None);
    if address.namespace() == SourceNamespace::Local {
        let uri = match &mut content {
            SourceContent::Text { uri, .. } | SourceContent::Blob { uri, .. } => uri,
        };
        *uri = qualified_address(uri, address).map_err(|error| refused(error.to_string()))?;
    }
    Ok(content)
}

/// `read`, a local address as the reader resolved it, with the project and worktree `address`
/// selects.
fn qualified_address(
    read: &SourceAddress,
    address: &SourceAddress,
) -> Result<SourceAddress, RiftError> {
    let mut selected = SourceAddress::builder(SourceNamespace::Local, read.target().clone());
    for key in ["project", "worktree"] {
        if let Some(value) = address.selector(key) {
            selected = selected.selector(key, value);
        }
    }
    for key in ["submodule", "revision", "cached", "profile"] {
        if let Some(value) = read.selector(key) {
            selected = selected.selector(key, value);
        }
    }
    if let Some(range) = read.range() {
        selected = selected.range(range.clone());
    }
    selected.build()
}

pub(super) fn is_source(uri: &str) -> bool {
    uri.starts_with(SOURCE_ADDRESS_PREFIX)
}
