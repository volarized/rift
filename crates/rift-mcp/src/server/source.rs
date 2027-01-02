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

use super::{ConfigurationState, ResolvedWorkspace, RiftMcp, wire};
use crate::failure::{McpErrorExt as _, WireFailure as _};
use crate::output::ToolFailure;

#[cfg(test)]
tokio::task_local! {
    pub(super) static BYTE_READ: std::sync::Arc<dyn Fn(&tokio_util::sync::CancellationToken) + Send + Sync>;
}

/// What the read of one requested address gave.
enum SourceOutcome {
    /// The requested page of its lines.
    Page(Box<SourceLines>),
    /// The address that was read, and why it could not be.
    Failed(Box<SourceAddress>, RiftError),
}

impl SourceOutcome {
    /// Page `page` of the `text` read at `address`, at `max_results` lines per page.
    fn of(
        address: SourceAddress,
        text: Result<SourceText, RiftError>,
        (page, max_results): (u64, u64),
    ) -> Self {
        match text {
            Ok(SourceText {
                address,
                text,
                first_line,
            }) => {
                let path = address.target().value().to_owned();
                let lines =
                    SourceLines::page_of(address, path, &text, first_line, page, max_results);
                Self::Page(Box::new(lines))
            }
            Err(error) => Self::Failed(Box::new(address), error),
        }
    }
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
    /// without a `revision` or `cached` selector reads the files the context names: those of
    /// `commit`, or the staged ones for `staged`. One without a `worktree` selector reads the
    /// worktree `worktree` the context names.
    ///
    /// A request for local files alone waits for no index. A list with global addresses
    /// needs the published configuration. All addresses then share the time of `sources`.
    /// An address that cannot be read answers with its own error beside the others.
    ///
    /// # Errors
    /// Returns the failure of a single address, and the one that refuses every address, such as
    /// that of an invalid `rift.toml`.
    pub(super) async fn read_sources(
        &self,
        params: &SourcesParams,
        (commit, staged): (Option<&rift_protocol::revision::Revision>, bool),
        worktree: &std::path::Path,
    ) -> Result<SourcesToolResult, ToolFailure> {
        let commit = commit.and_then(|revision| match revision.point() {
            rift_protocol::revision::RevisionPoint::Commit(id) => Some(id.to_owned()),
            _ => None,
        });
        let files = match commit.as_deref() {
            Some(id) => Some(("revision", id)),
            None => staged.then_some(("cached", "true")),
        };
        // The folder of the context worktree, when it is not the one this server serves.
        let worktree = worktree.to_path_buf();
        let other_worktree = self
            .lanes
            .read
            .run("source worktree", move || {
                Ok(std::fs::canonicalize(worktree).ok())
            })
            .await
            .map_err(|error| error.mcp().tool_failure(wire::ErrorPhase::Read))?
            .filter(|folder| *folder != self.source_root)
            .and_then(|folder| folder.to_str().map(str::to_owned));
        let deadline = self.request_deadline().await;
        // As any read does, the call starts an index not built yet and moves a build under way
        // before those nobody asked for. No local address waits for it.
        let asked = self.lanes.gate.request_waiting(&self.root);
        self.supervise().await;
        let requested = params.source.as_slice();
        let lines = (params.page, params.max_results);
        let mut outcomes = Vec::with_capacity(requested.len());
        let (mut local, mut global) = (Vec::new(), Vec::new());
        for (position, address) in requested.iter().enumerate() {
            match selected_address(address, other_worktree.as_deref(), files) {
                Ok(address) if address.namespace() == SourceNamespace::Local => {
                    local.push((position, address));
                }
                Ok(address) => global.push((position, address)),
                Err(error) => {
                    let failed = SourceOutcome::Failed(Box::new(address.clone()), error);
                    outcomes.push((position, failed));
                }
            }
        }
        let publication = if global.is_empty() {
            let _ = super::REQUEST_TIME.try_with(super::RequestTime::start_tool);
            None
        } else {
            Some(
                self.published_for_revisions(
                    wire::ErrorPhase::Read,
                    deadline,
                    super::StoreRead::Code,
                )
                .await,
            )
        };
        let read = self.local_outcomes(local, lines).await;
        outcomes.extend(read.map_err(super::candidates::read_failure)?);
        drop(asked);
        if let Some(resolved) = publication {
            let resolved = match resolved {
                // The addresses read already keep their answers.
                Err(ToolFailure::Registered(refused, _)) if !outcomes.is_empty() => {
                    Err(refused.registered().clone())
                }
                resolved => Ok(resolved?),
            };
            for (position, address) in global {
                let outcome = match &resolved {
                    Ok(resolved) => {
                        let text = Box::pin(self.global_source_text(resolved, &address)).await;
                        SourceOutcome::of(address, text, lines)
                    }
                    Err(error) => SourceOutcome::Failed(Box::new(address), error.clone()),
                };
                outcomes.push((position, outcome));
            }
        }
        outcomes.sort_by_key(|(position, _)| *position);
        let mut sources = Vec::with_capacity(outcomes.len());
        for (_, outcome) in outcomes {
            match outcome {
                SourceOutcome::Page(lines) => sources.push(SourceEntry::Lines(*lines)),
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
        Ok(SourcesToolResult {
            context: None,
            sources,
        })
    }

    /// Reads the page `lines` of each local address, with its position in the call. All of them
    /// read under one acceptance of the configuration, and one file is held at a time.
    ///
    /// # Errors
    /// Returns the refusal of the configuration, or why the read could not run or go on.
    async fn local_outcomes(
        &self,
        addresses: Vec<(usize, SourceAddress)>,
        lines: (u64, u64),
    ) -> Result<Vec<(usize, SourceOutcome)>, RiftError> {
        if addresses.is_empty() {
            return Ok(Vec::new());
        }
        let selection = self.source_selection();
        let names = crate::context::QueryRevisions::current();
        let check = self.workspace_check();
        let cache = self.lanes.content_cache();
        self.lanes
            .read
            .run_while_awaited("local source text", move |ended| {
                check()?;
                let mut files = selection.files(names.0)?;
                let mut outcomes = Vec::with_capacity(addresses.len());
                for (position, address) in addresses {
                    if ended.is_cancelled() {
                        return errors::server::read_cancelled().fail();
                    }
                    let text = local_source_text(files.as_mut(), &address, &cache, &|| {
                        ended.is_cancelled()
                    });
                    outcomes.push((position, SourceOutcome::of(address, text, lines)));
                }
                check()?;
                Ok(outcomes)
            })
            .await
    }

    /// The text of an address the global index holds. Its bytes never change, so a range over the
    /// bound of one read, and the lines before a range, are read in pieces.
    async fn global_source_text(
        &self,
        resolved: &ResolvedWorkspace,
        address: &SourceAddress,
    ) -> Result<SourceText, RiftError> {
        let indexed = self.indexed_source_text(resolved, address).await;
        if indexed.is_ok() {
            return indexed;
        }
        if let Ok(Some(held)) = self.retained_source(resolved, address).await
            && let Ok((text, first_line)) = text_of_range(address, held.as_bytes())
        {
            return Ok(SourceText {
                address: address.clone(),
                text,
                first_line,
            });
        }
        indexed
    }

    async fn indexed_source_text(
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
            memory: self.lanes.memory.limit(),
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
        let read = crate::server::StoreRead::Code;
        let resolved = if address.namespace() == SourceNamespace::Local
            && address.selector("revision").is_some()
        {
            self.revision_workspace(deadline, read).await
        } else {
            self.published_for_revisions(wire::ErrorPhase::Read, deadline, read)
                .await
        }
        .map_err(ErrorData::from)?;
        let result = if address.namespace() == SourceNamespace::Local {
            let selection = self.source_selection();
            let check = self.workspace_check();
            let cache = self.lanes.content_cache();
            let reads = std::sync::Arc::clone(&resolved.published.reads);
            #[cfg(test)]
            let observe = BYTE_READ.try_with(std::sync::Arc::clone).ok();
            self.lanes
                .read
                .run_while_awaited("local source bytes", move |ended| {
                    check()?;
                    let policy = selection.policy_of(&request.uri)?;
                    let answer = reads.read_source_until(&request, &policy, &cache, &|| {
                        #[cfg(test)]
                        if let Some(observe) = &observe {
                            observe(ended);
                        }
                        ended.is_cancelled()
                    })?;
                    check()?;
                    Ok(answer)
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
                "source bytes are unavailable at {}",
                shown(address)
            )));
        };
        let mut contents = read.contents.into_iter();
        let (Some(content), None) = (contents.next(), contents.next()) else {
            return Err(refused(format!(
                "source answer of {} is not one content",
                shown(address)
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
    memory: u64,
}

impl SourceSelection {
    fn configuration(&self) -> ConfigurationState {
        ConfigurationState {
            startup_memory: Some(self.memory),
            ..ConfigurationState::accept(&self.root)
        }
    }

    /// The policy of the current configuration, which reads the files selected in it.
    fn policy<'a>(
        &self,
        configuration: &'a ConfigurationState,
    ) -> Result<
        (
            rift_index::WorkspaceSourcePolicy,
            &'a rift_protocol::configuration::WorkspaceConfiguration,
        ),
        RiftError,
    > {
        let settings = configuration
            .accepted
            .as_ref()
            .map_err(|error| error.as_ref().clone())?;
        let limits = configuration.index_limits(self.limits)?;
        let policy = rift_index::WorkspaceSourcePolicy::for_sources(
            &self.root,
            limits,
            &configuration.source_visibility(),
            &configuration.text_inclusion(),
        )?;
        Ok((policy, settings))
    }

    /// A reader of local files under the current configuration; `None` when the served root is
    /// no longer the accepted one.
    fn files(
        &self,
        names: rift_history::RevisionNames,
    ) -> Result<Option<rift_server::SourceFiles>, RiftError> {
        let configuration = self.configuration();
        let (policy, settings) = self.policy(&configuration)?;
        let accepted = policy.source_root() == self.source_root;
        Ok(accepted.then(|| rift_server::SourceFiles::new(policy).with_context(names, settings)))
    }

    /// The policy of the current configuration that reads the file of `address` alone.
    fn policy_of(
        &self,
        address: &SourceAddress,
    ) -> Result<rift_index::WorkspaceSourcePolicy, RiftError> {
        let (mut policy, _) = self.policy(&self.configuration())?;
        let SourceTarget::Path(path) = address.target() else {
            return Err(unavailable(address));
        };
        let relative = address
            .selector("submodule")
            .map_or_else(|| path.clone(), |child| format!("{child}/{path}"));
        policy
            .select_source(&relative)
            .map_err(|error| rift_server::source_refusal(address, error))?;
        if policy.source_root() != self.source_root {
            return Err(unavailable(address));
        }
        Ok(policy)
    }
}

/// The text of a local address, read through `files`. The text and its line come from one read
/// of the file, which may be as large as a file the index accepts.
fn local_source_text(
    files: Option<&mut rift_server::SourceFiles>,
    address: &SourceAddress,
    cache: &rift_index::WorkspaceContentCache,
    cancelled: &dyn Fn() -> bool,
) -> Result<SourceText, RiftError> {
    let selected = connection_source(address)?;
    let files = files.ok_or_else(|| unavailable(&selected))?;
    let (file, bytes) = files.read(&selected, cache, cancelled)?;
    let (text, first_line) = text_of_range(&selected, &bytes)?;
    let file = match selected.range() {
        Some(range) => file.with_range(range.clone())?,
        None => file,
    };
    Ok(SourceText {
        address: qualified_address(&file, address)?,
        text,
        first_line,
    })
}

/// The bounded part of `address` that a refusal shows.
fn shown(address: &SourceAddress) -> String {
    rift_core::excerpt(&address.to_string())
}

fn unavailable(address: &SourceAddress) -> RiftError {
    errors::server::read_source_unavailable()
        .path(shown(address))
        .error()
}

/// `requested` with the worktree and the selector of the files the context reads, where a live
/// address names none.
fn selected_address(
    requested: &SourceAddress,
    worktree: Option<&str>,
    files: Option<(&str, &str)>,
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
    if let Some((key, value)) = files
        && address.selector("revision").is_none()
        && address.selector("cached").is_none()
    {
        address = address.with_selector(key, value)?;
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
        .path(shown(address))
        .error()
}

/// The refusal of `address` that the global index does not read, for its `reason`.
fn not_read(address: &SourceAddress, reason: SymbolUnavailableReason) -> RiftError {
    match reason {
        SymbolUnavailableReason::NoResultsFound => errors::server::read_not_found()
            .path(shown(address))
            .error(),
        SymbolUnavailableReason::ResultBound => errors::server::read_invalid()
            .field("source")
            .violation("the source is larger than one read; name a byte range")
            .error(),
        reason => reason.read_error("sources", &SymbolReadErrorContext::new(&shown(address))),
    }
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
    let content = match result {
        ReadSourceResult::Read(read) => read.contents.into_iter().next(),
        ReadSourceResult::Unavailable(SourceUnavailable::Unavailable { reason }) => {
            return Err(not_read(address, reason));
        }
    };
    match content {
        Some(SourceContent::Text { text, .. }) => Ok(text.into_bytes()),
        // A piece that ends inside a character is no text on its own.
        Some(SourceContent::Blob { blob, .. }) => data_encoding::BASE64
            .decode(blob.as_bytes())
            .map_err(|_| not_text(address)),
        None => Err(unavailable(address)),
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

#[cfg(test)]
mod tests {
    use super::{not_read, not_text, unavailable};
    use rift_protocol::identity::{SourceAddress, SourceNamespace, SourceTarget};
    use rift_protocol::symbol_read::SymbolUnavailableReason;

    #[test]
    fn a_refusal_shows_a_bounded_part_of_a_long_address() {
        let path = SourceTarget::Path("a".repeat(100_000));
        let address = SourceAddress::builder(SourceNamespace::Cargo, path)
            .selector("package", "demo")
            .selector("revision", "1.0.0")
            .build()
            .expect("source address");
        let refused = |reason| not_read(&address, reason);
        for error in [
            unavailable(&address),
            not_text(&address),
            refused(SymbolUnavailableReason::NoResultsFound),
            refused(SymbolUnavailableReason::Selection),
            refused(SymbolUnavailableReason::CorruptPublication),
        ] {
            let message = error.message();
            assert!(
                message.contains("&package=demo&revision=1.0.0&path=aaa"),
                "{message}"
            );
            assert!(message.contains("a..."), "{message}");
            assert!(message.len() < 400, "{}", message.len());
        }
    }
}
