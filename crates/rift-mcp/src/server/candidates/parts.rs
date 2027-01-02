//! Encoded parts of one internal retrieval page.

use std::sync::Arc;

use rift_error::{RiftError, errors};
use rift_protocol::context::PublicationAgreement;
use rift_protocol::error as wire;
use rift_protocol::read::SearchParams;
use rift_protocol::revision::Revision;
use rift_protocol::search_read::SearchReadResult;
use rmcp::handler::server::tool::IntoCallToolResult as _;
use rmcp::model::{CallToolResponse, CallToolResult, MetaObject};

use super::{RiftMcp, read_failure, set_retrieval_publication, transport_failure, unavailable};
use crate::output::{Json, ToolFailure};

pub(crate) const RETRIEVAL_CONTEXT_KEY: &str = "rift/retrieval-context";

pub(crate) const RETRIEVAL_HISTORY_KEY: &str = "rift/retrieval-history";

pub(crate) const RETRIEVAL_AFTER_KEY: &str = "rift/retrieval-after";

/// The largest prefix of the remaining rows that fits one encoded message. The offset
/// names a row within the original page; its pagination and total stay unchanged.
pub(in crate::server) fn retrieval_part(
    answer: &SearchReadResult,
    publication: &PublicationAgreement,
    after: u64,
    limit: usize,
) -> Result<CallToolResult, RiftError> {
    let (rows, text_revisions, answer): (&[_], &[_], _) = match answer {
        SearchReadResult::Results(page) => (
            page.results.as_slice(),
            page.text_revisions.as_slice(),
            SearchReadResult::Results(Box::new(rift_protocol::read::SearchResult {
                text_revisions: Vec::new(),
                view: page.view.clone(),
                revision: page.revision.clone(),
                results: Vec::new(),
                pagination: page.pagination.clone(),
                warnings: page.warnings.clone(),
            })),
        ),
        SearchReadResult::Unavailable(reason) => {
            (&[], &[], SearchReadResult::Unavailable(reason.clone()))
        }
    };
    let after = if matches!(answer, SearchReadResult::Unavailable(_)) {
        0
    } else {
        usize::try_from(after).unwrap_or(usize::MAX)
    };
    if after > rows.len() {
        return Err(errors::server::read_invalid()
            .field("after")
            .violation("the row is outside the selected page")
            .error());
    }
    let encode = |count: usize| -> Result<CallToolResult, RiftError> {
        let mut selected = answer.clone();
        if let SearchReadResult::Results(page) = &mut selected {
            page.results = rows[after..after + count].to_vec();
        }
        let CallToolResponse::Complete(mut result) = Json(selected)
            .into_call_tool_result()
            .map_err(|error| errors::mcp::answer_structure_failed().source(error).error())?
        else {
            unreachable!("a retrieval part completes")
        };
        set_retrieval_publication(&mut result, publication, text_revisions);
        if after + count < rows.len() {
            result.meta.get_or_insert_with(MetaObject::new).insert(
                RETRIEVAL_AFTER_KEY.to_owned(),
                serde_json::json!(after + count),
            );
        }
        Ok(result)
    };
    let remaining = rows.len() - after;
    let mut low = 0;
    let mut high;
    let mut count = remaining.min(1);
    // Grow a prefix before the binary search, so each probe projects only bounded rows.
    loop {
        let result = encode(count)?;
        match crate::proxy::encode_bounded(&result, limit) {
            Ok(_) => {
                if count == remaining {
                    return Ok(result);
                }
                low = count;
                count = count.saturating_mul(2).min(remaining);
            }
            Err(error) if error.is_io() => {
                high = count.saturating_sub(1);
                break;
            }
            Err(error) => return Err(errors::mcp::answer_structure_failed().source(error).error()),
        }
    }
    while low < high {
        let count = low + (high - low).div_ceil(2);
        let result = encode(count)?;
        match crate::proxy::encode_bounded(&result, limit) {
            Ok(_) => low = count,
            Err(error) if error.is_io() => high = count - 1,
            Err(error) => return Err(errors::mcp::answer_structure_failed().source(error).error()),
        }
    }
    let result = encode(low)?;
    let searched = rows
        .get(after)
        .and_then(|hit| match &hit.hit {
            rift_protocol::read::SearchHitTarget::Symbol { symbol } => {
                symbol.fqdn.as_ref().map(ToString::to_string)
            }
            _ => hit
                .path
                .as_ref()
                .map(|path| path.0.clone())
                .or_else(|| hit.unit.as_ref().map(ToString::to_string)),
        })
        .unwrap_or_else(|| "the selected search page".to_owned());
    if low == 0 && after < rows.len() {
        return Err(errors::mcp::search_hits_too_large()
            .limit(limit)
            .searched(searched)
            .error());
    }
    crate::global::candidates::bounded_hits(&result, limit, &searched)?;
    Ok(result)
}

/// One retained part: its rows, their publication, the offset after it, and the text
/// revisions of the page, which the encoded answer leaves out.
type RetrievalChunk = (
    SearchReadResult,
    PublicationAgreement,
    Option<u64>,
    Vec<Option<rift_protocol::revision::Revision>>,
);

/// Releases a transport capture when its read fails or is cancelled.
struct RetrievalLease {
    views: Arc<rift_server::LocalSymbolViews>,
    id: Option<rift_protocol::symbol_read::CapturedViewId>,
}

impl RetrievalLease {
    fn finish(
        mut self,
        result: Result<CallToolResult, RiftError>,
        next: Option<u64>,
    ) -> Result<CallToolResult, RiftError> {
        if result.is_ok() {
            if next.is_none()
                && let Some(id) = &self.id
            {
                self.views.finish_query_parts(id);
            }
            self.id = None;
        }
        result
    }
}

impl Drop for RetrievalLease {
    fn drop(&mut self) {
        if let Some(id) = &self.id {
            self.views.release(id);
        }
    }
}

/// Complete the page key on the worker that looks up a retained comparison.
fn comparison_key(
    root: &std::path::Path,
    change: &rift_protocol::change::ChangeSelection,
    mut key: Vec<u8>,
) -> Result<Vec<u8>, RiftError> {
    for (folder, settings) in rift_server::comparison_settings(root, change)? {
        serde_json::to_writer(&mut key, &(folder.as_os_str().as_encoded_bytes(), settings))
            .map_err(|error| errors::mcp::answer_structure_failed().source(error).error())?;
    }
    Ok(key)
}

impl RiftMcp {
    async fn retrieval_workspace(
        &self,
        params: &SearchParams,
    ) -> Result<super::super::ResolvedWorkspace, ToolFailure> {
        let deadline = self.request_deadline().await;
        // A search of the current files raises their refusal itself, in `graph_search`; one of
        // a commit or of the staged files answers beside it.
        let phase = wire::ErrorPhase::Read;
        let read = super::super::StoreRead::Unread;
        if params.target == rift_protocol::read::SearchParamsTarget::Commit {
            rift_server::ReadService::check_commit_selectors(params).map_err(read_failure)?;
            self.commit_workspace().await
        } else if super::super::searches_commits(params, None) {
            if params.view.is_some() || params.change.is_some() {
                self.revision_workspace(deadline, read).await
            } else {
                self.revision_for_snapshot(deadline, read).await
            }
        } else if let Some(change) = params.change.clone() {
            let root = self.root.clone();
            self.lanes
                .read
                .run("comparison settings", move || {
                    rift_server::comparison_settings(&root, &change).map(|_| ())
                })
                .await
                .map_err(read_failure)?;
            if params.view.is_some() {
                return self.published_for_answer(phase, deadline, read).await;
            }
            // The comparison starts the tool clock once both checkouts are ready.
            self.wait_for_publication(phase, deadline, read).await
        } else {
            self.published_for_answer(phase, deadline, read).await
        }
    }

    async fn initial_retrieval_key(
        &self,
        params: &SearchParams,
        key: Vec<u8>,
    ) -> Result<Vec<u8>, ToolFailure> {
        let Some(change) = params.change.clone() else {
            return Ok(key);
        };
        let root = self.root.clone();
        self.lanes
            .read
            .run("comparison page settings", move || {
                comparison_key(&root, &change, key)
            })
            .await
            .map_err(read_failure)
    }

    /// Reads one encoded part of a page, keeping transport captures separate from user views.
    pub(in crate::server) async fn retrieval_response(
        &self,
        mut params: SearchParams,
        capture: Option<rift_protocol::symbol_read::CapturedViewId>,
        after: u64,
        limit: usize,
    ) -> Result<CallToolResult, ToolFailure> {
        let mut retained = RetrievalLease {
            views: Arc::clone(&self.retrieval_views),
            id: params.view.clone().or_else(|| capture.clone()),
        };
        let resolved = self.retrieval_workspace(&params).await?;

        let owner = resolved
            .published
            .reads
            .workspace_index()
            .namespace()
            .clone();
        let views = Arc::clone(&self.retrieval_views);
        let staged = params.revision.as_ref() == Some(&Revision::staged());
        let source_state = if staged {
            Some(self.retrieval_source_state(&resolved).await?)
        } else {
            None
        };
        if let Some(capture) = capture.as_ref().or(params.view.as_ref()).filter(|_| staged)
            && let Some(source_state) = source_state
            && let Err(reason) = views.source_state(capture, &self.root, &owner, source_state)
        {
            let (answer, publication) = retrieval_unavailable(reason);
            return retrieval_part(&answer, &publication, 0, limit).map_err(read_failure);
        }
        let selected = params.view.take();
        let settings = resolved.published.configuration.accepted.as_ref().ok();
        let key = serde_json::to_vec(&(&params, settings)).map_err(transport_failure)?;
        if let Some(selected) = selected {
            let (result, next) = self
                .retained_retrieval_part(selected, owner, key, params.change, after, limit)
                .await?;
            return retained.finish(Ok(result), next).map_err(read_failure);
        }
        if after != 0 {
            let (answer, publication) = retrieval_unavailable(
                rift_protocol::symbol_read::SymbolUnavailableReason::ViewContext,
            );
            return retrieval_part(&answer, &publication, 0, limit).map_err(read_failure);
        }
        let key = self.initial_retrieval_key(&params, key).await?;
        let history = (resolved.read == super::super::StoreRead::Commits)
            .then(|| Arc::new(rift_history_store::StoreSnapshots::default()));
        let (answer, publication) = if let Some(history) = &history {
            super::super::GRAPH_HISTORY
                .scope(Arc::clone(history), self.graph_search(params))
                .await?
        } else if staged {
            self.staged_retrieval(
                params,
                &resolved,
                (source_state.and_then(|state| state.index), capture.as_ref()),
            )
            .await?
        } else {
            self.graph_search(params).await?
        };
        // Record diagnostics once in the request's tracing context, before the
        // worker encodes several candidate prefixes of the same page.
        let mut answer = answer;
        crate::output::Render::log_warnings(&mut answer);
        let available = matches!(&answer, SearchReadResult::Results(_));
        let configuration = resolved.published.configuration.search_configuration();
        let limits = views.limits_for(&configuration.query);
        let root = self.root.clone();
        let (result, created, next) = self
            .lanes
            .read
            .run_while_awaited("retrieval parts", move |ended| {
                let (limit, evidence) = history_evidence(history.as_deref(), limit)?;
                let (mut result, created, next) = retain_retrieval_parts(
                    (answer, publication),
                    (limit, ended),
                    views,
                    (root, owner),
                    key,
                    (source_state, staged, capture, resolved.published.revision),
                    limits,
                )?;
                if let Some(evidence) = evidence {
                    result
                        .meta
                        .get_or_insert_default()
                        .insert(RETRIEVAL_HISTORY_KEY.to_owned(), evidence);
                }
                Ok((result, created, next))
            })
            .await
            .map_err(read_failure)?;
        let result = match created {
            Some(created) => created.finish(Ok(result), next).map_err(read_failure),
            None => Ok(result),
        }?;
        if available {
            retained.id = None;
        }
        Ok(result)
    }

    async fn retained_retrieval_part(
        &self,
        selected: rift_protocol::symbol_read::CapturedViewId,
        owner: rift_protocol::identity::SymbolNamespace,
        key: Vec<u8>,
        change: Option<rift_protocol::change::ChangeSelection>,
        after: u64,
        limit: usize,
    ) -> Result<(CallToolResult, Option<u64>), ToolFailure> {
        let views = Arc::clone(&self.retrieval_views);
        let root = self.root.clone();
        self.lanes
            .read
            .run("retained retrieval part", move || {
                let key = match change {
                    Some(change) => comparison_key(&root, &change, key)?,
                    None => key,
                };
                let (view, bytes, range) =
                    match views.query_part_in_view(&selected, &root, &owner, &key, after) {
                        Ok(part) => part,
                        Err(reason) => {
                            let (answer, publication) = retrieval_unavailable(reason);
                            return retrieval_part(&answer, &publication, 0, limit)
                                .map(|result| (result, None));
                        }
                    };
                let (mut answer, publication, next, text_revisions): RetrievalChunk =
                    serde_json::from_slice(&bytes[range]).map_err(|error| {
                        errors::mcp::answer_structure_failed().source(error).error()
                    })?;
                if let SearchReadResult::Results(page) = &mut answer {
                    page.text_revisions = text_revisions;
                    page.view = Some(view);
                }
                Ok((retrieval_chunk(&answer, &publication, next, limit)?, next))
            })
            .await
            .map_err(read_failure)
    }

    async fn staged_retrieval(
        &self,
        params: SearchParams,
        resolved: &super::super::ResolvedWorkspace,
        (stat, capture): (
            Option<rift_protocol::file_identity::FileStat>,
            Option<&rift_protocol::symbol_read::CapturedViewId>,
        ),
    ) -> Result<(SearchReadResult, PublicationAgreement), ToolFailure> {
        resolved
            .published
            .configuration
            .accepted_for_tool(wire::ErrorPhase::Read)?;
        let files = super::super::git_files(params.revision.as_ref())
            .ok_or_else(|| unavailable("staged retrieval requires a staged revision"))?;
        let reads = self
            .source_state_snapshot(
                resolved,
                files,
                rift_index::SnapshotDocumentation::Collected,
            )
            .await?;
        let mut page = self
            .lanes
            .read
            .run_while_awaited("staged search", move |ended| {
                reads.search_until(
                    &params,
                    rift_server::SearchRows::Every,
                    &rift_server::StoreAnswer::identifier_only(),
                    &rift_server::EngineReferences::default(),
                    &|| ended.is_cancelled(),
                )
            })
            .await
            .map_err(read_failure)?;
        let revision = resolved.published.revision;
        let revision = match capture {
            Some(id) => match self.retrieval_views.staged_revision(id, Some(revision)) {
                Ok(revision) => revision,
                Err(reason) => return Ok(retrieval_unavailable(reason)),
            },
            None => Some(revision),
        };
        page.revision = revision
            .map(|revision| Revision::tree(&revision.to_string()))
            .transpose()
            .map_err(read_failure)?;
        Ok(if self.staged_index_stat().await? == stat {
            (
                SearchReadResult::Results(Box::new(page)),
                PublicationAgreement::Unread,
            )
        } else {
            retrieval_unavailable(rift_protocol::symbol_read::SymbolUnavailableReason::ViewContext)
        })
    }

    async fn retrieval_source_state(
        &self,
        resolved: &super::super::ResolvedWorkspace,
    ) -> Result<rift_server::StagedSourceState, ToolFailure> {
        Ok(rift_server::StagedSourceState {
            index: self.staged_index_stat().await?,
            configuration: resolved.published.configuration.file_state.stat(),
        })
    }

    async fn staged_index_stat(
        &self,
    ) -> Result<Option<rift_protocol::file_identity::FileStat>, ToolFailure> {
        let root = self.root.clone();
        self.lanes
            .read
            .run("staged index identity", move || {
                let repository = rift_history::Repository::open(&root)?;
                let path = repository.administrative_directory().join("index");
                match std::fs::metadata(&path) {
                    Ok(metadata) => Ok(Some(rift_protocol::file_identity::FileStat::of(&metadata))),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
                    Err(error) => errors::server::read_unavailable()
                        .operation("staged index identity")
                        .detail(error.to_string())
                        .fail(),
                }
            })
            .await
            .map_err(read_failure)
    }
}

/// The first part identifies the transaction for the entire page. Further
/// parts replay its encoded rows without reopening history.
fn history_evidence(
    snapshots: Option<&rift_history_store::StoreSnapshots>,
    limit: usize,
) -> Result<(usize, Option<serde_json::Value>), RiftError> {
    let Some(snapshots) = snapshots else {
        return Ok((limit, None));
    };
    let evidence = serde_json::json!(snapshots.publication()?);
    let extra = RETRIEVAL_HISTORY_KEY.len() + evidence.to_string().len() + 32;
    Ok((limit.saturating_sub(extra), Some(evidence)))
}

type RetainedRetrieval = (CallToolResult, Option<RetrievalLease>, Option<u64>);
type EncodedRetrieval = (Vec<(u64, Vec<u8>)>, Option<(SearchReadResult, Option<u64>)>);

fn retain_retrieval_parts(
    (answer, publication): (SearchReadResult, PublicationAgreement),
    (limit, ended): (usize, &tokio_util::sync::CancellationToken),
    views: Arc<rift_server::LocalSymbolViews>,
    (root, owner): (std::path::PathBuf, rift_protocol::identity::SymbolNamespace),
    key: Vec<u8>,
    (source_state, staged, capture, revision): (
        Option<rift_server::StagedSourceState>,
        bool,
        Option<rift_protocol::symbol_read::CapturedViewId>,
        rift_index::WorkspaceRevision,
    ),
    limits: rift_server::RetainedViewLimits,
) -> Result<RetainedRetrieval, RiftError> {
    let whole = retrieval_part(&answer, &publication, 0, limit)?;
    let multipart = whole
        .meta
        .as_ref()
        .is_some_and(|meta| meta.0.contains_key(RETRIEVAL_AFTER_KEY));
    if !multipart && (!staged || capture.is_some()) {
        return Ok((whole, None, None));
    }
    let SearchReadResult::Results(mut page) = answer else {
        return Ok((whole, None, None));
    };
    let expires = page
        .view
        .as_ref()
        .map(crate::proxy::captured_expiry)
        .transpose()?;
    // Reserve the largest key this service issues before selecting byte parts.
    page.view = Some(rift_protocol::symbol_read::CapturedView {
        id: rift_protocol::symbol_read::CapturedViewId::parse(&format!(
            "{}.{}",
            "f".repeat(64),
            u64::MAX
        ))?,
        expires_at: "+262142-12-31T23:59:59+00:00".to_owned(),
    });
    let answer = SearchReadResult::Results(page);
    let (parts, first) = encode_retrieval_parts(&answer, &publication, limit, ended)?;
    let view = match capture {
        Some(id) if staged => {
            match views.replace_query_parts(&id, (&root, &owner), key, parts, limits)? {
                Ok(view) => view,
                Err(reason) => {
                    let (answer, publication) = retrieval_unavailable(reason);
                    return Ok((retrieval_part(&answer, &publication, 0, limit)?, None, None));
                }
            }
        }
        _ => {
            views.capture_query_parts((root, owner), key, parts, (source_state, expires), limits)?
        }
    };
    if staged && let Err(reason) = views.staged_revision(&view.id, Some(revision)) {
        let (answer, publication) = retrieval_unavailable(reason);
        return Ok((retrieval_part(&answer, &publication, 0, limit)?, None, None));
    }
    let retained = RetrievalLease {
        views,
        id: Some(view.id.clone()),
    };
    let (mut answer, next) = first.ok_or_else(|| {
        errors::server::read_unavailable()
            .operation("retrieval parts")
            .detail("the retrieval page has no first part")
            .error()
    })?;
    if let SearchReadResult::Results(page) = &mut answer {
        page.view = Some(view);
    }
    Ok((
        retrieval_chunk(&answer, &publication, next, limit)?,
        Some(retained),
        next,
    ))
}

fn encode_retrieval_parts(
    answer: &SearchReadResult,
    publication: &PublicationAgreement,
    limit: usize,
    ended: &tokio_util::sync::CancellationToken,
) -> Result<EncodedRetrieval, RiftError> {
    let text_revisions: &[_] = match answer {
        SearchReadResult::Results(page) => &page.text_revisions,
        SearchReadResult::Unavailable(_) => &[],
    };
    let mut parts = Vec::new();
    let mut after = 0;
    let mut first = None;
    loop {
        if ended.is_cancelled() {
            return errors::server::read_cancelled().fail();
        }
        let result = retrieval_part(answer, publication, after, limit)?;
        let next = result
            .meta
            .as_ref()
            .and_then(|meta| meta.0.get(RETRIEVAL_AFTER_KEY))
            .and_then(serde_json::Value::as_u64);
        let mut part: SearchReadResult =
            serde_json::from_value(result.structured_content.ok_or_else(|| {
                errors::server::read_unavailable()
                    .operation("retrieval parts")
                    .detail("the search part has no rows")
                    .error()
            })?)
            .map_err(|error| errors::mcp::answer_structure_failed().source(error).error())?;
        if let SearchReadResult::Results(page) = &mut part {
            page.text_revisions = text_revisions.to_vec();
        }
        if first.is_none() {
            first = Some((part.clone(), next));
        }
        let bytes = serde_json::to_vec(&(part, publication, next, text_revisions))
            .map_err(|error| errors::mcp::answer_structure_failed().source(error).error())?;
        parts.push((after, bytes));
        match next {
            Some(next) => after = next,
            None => break,
        }
    }
    Ok((parts, first))
}

fn retrieval_chunk(
    answer: &SearchReadResult,
    publication: &PublicationAgreement,
    next: Option<u64>,
    limit: usize,
) -> Result<CallToolResult, RiftError> {
    let mut result = retrieval_part(answer, publication, 0, limit)?;
    if let Some(next) = next {
        result
            .meta
            .get_or_insert_with(MetaObject::new)
            .insert(RETRIEVAL_AFTER_KEY.to_owned(), next.into());
    }
    crate::global::candidates::bounded_hits(&result, limit, "the selected search page")?;
    Ok(result)
}

fn retrieval_unavailable(
    reason: rift_protocol::symbol_read::SymbolUnavailableReason,
) -> (SearchReadResult, PublicationAgreement) {
    (
        SearchReadResult::Unavailable(rift_protocol::search_read::SearchUnavailable::Unavailable {
            reason,
            view: None,
            warnings: Vec::new(),
        }),
        PublicationAgreement::Unread,
    )
}

#[cfg(test)]
mod tests {
    use super::super::{ANSWER_BYTES_MAX, retrieval_text_revisions};
    use super::*;

    fn beacon_functions(count: usize) -> String {
        use std::fmt::Write as _;
        let mut source = String::new();
        for row in 0..count {
            writeln!(source, "pub fn beacon_{row}() {{}}").expect("write to a string");
        }
        source
    }

    fn answer(sizes: &[usize]) -> SearchReadResult {
        let rows: Vec<_> = sizes
            .iter()
            .enumerate()
            .map(|(row, size)| {
                serde_json::json!({
                    "hit": {"target": "symbol", "symbol": {
                        "fqdn": format!("rift://symbol/rust/app#row_{row}"),
                        "language": "rust", "name": format!("row_{row}"), "kind": "function"
                    }}, "source": "\t".repeat(*size), "path": "lib.rs"
                })
            })
            .collect();
        serde_json::from_value(serde_json::json!({
            "results": rows, "revision": "0123456789abcdef.1",
            "pagination": {"page": 1, "pages": 1, "max_results": 100, "total": sizes.len()}
        }))
        .expect("search result")
    }

    #[test]
    fn byte_parts_keep_every_row_in_order_and_the_original_total() {
        let original = answer(&[200, 200, 180, 100]);
        let publication = PublicationAgreement::Unread;
        let single = retrieval_part(&answer(&[200]), &publication, 0, usize::MAX).expect("one row");
        let limit = serde_json::to_vec(&single).expect("encoded row").len() + 250;
        let mut after = 0;
        let mut rows = Vec::new();
        loop {
            let part = retrieval_part(&original, &publication, after, limit).expect("part");
            assert!(serde_json::to_vec(&part).expect("encoded part").len() <= limit);
            let SearchReadResult::Results(page) =
                serde_json::from_value(part.structured_content.clone().expect("rows"))
                    .expect("page")
            else {
                panic!("a part answers rows");
            };
            assert_eq!(page.pagination.total, 4);
            assert!(!page.results.is_empty());
            rows.extend(page.results);
            match part
                .meta
                .as_ref()
                .and_then(|meta| meta.0.get(RETRIEVAL_AFTER_KEY))
                .and_then(serde_json::Value::as_u64)
            {
                Some(next) => {
                    assert_eq!(next, rows.len() as u64);
                    after = next;
                }
                None => break,
            }
        }
        let SearchReadResult::Results(original) = original else {
            panic!("rows");
        };
        assert_eq!(rows, original.results);
    }

    #[test]
    fn one_oversized_row_is_refused_by_its_identity() {
        let error = retrieval_part(&answer(&[10000]), &PublicationAgreement::Unread, 0, 1000)
            .expect_err("oversized row");
        assert_eq!(error.slug(), errors::mcp::search_hits_too_large::SLUG);
        assert!(error.to_string().contains("row_0"));
    }

    async fn read_part(
        server: &RiftMcp,
        params: SearchParams,
        capture: Option<rift_protocol::symbol_read::CapturedViewId>,
        after: u64,
        limit: usize,
    ) -> Result<(SearchReadResult, Option<u64>), Box<dyn std::error::Error + Send + Sync>> {
        let result = server
            .retrieval_response(params, capture, after, limit)
            .await?;
        let next = result
            .meta
            .as_ref()
            .and_then(|meta| meta.0.get(RETRIEVAL_AFTER_KEY))
            .and_then(serde_json::Value::as_u64);
        let text_revisions = retrieval_text_revisions(&result)?;
        let mut answer: SearchReadResult =
            serde_json::from_value(result.structured_content.ok_or("retrieval rows")?)?;
        if let SearchReadResult::Results(page) = &mut answer {
            page.text_revisions = text_revisions;
        }
        Ok((answer, next))
    }

    async fn comparison_checkouts() -> Result<
        (tempfile::TempDir, RiftMcp, std::path::PathBuf),
        Box<dyn std::error::Error + Send + Sync>,
    > {
        let directory = tempfile::tempdir()?;
        let root = directory.path().canonicalize()?;
        let main = root.join("main");
        let linked = root.join("agent-a");
        std::fs::create_dir(&main)?;
        crate::server::hermetic_workspace(&main, "[global]\nenabled = false\n")?;
        rift_history::fixture::init(&main);
        std::fs::write(main.join("lib.rs"), beacon_functions(1))?;
        rift_history::fixture::commit_all(&main, "first function");
        std::fs::write(main.join("lib.rs"), beacon_functions(32))?;
        rift_history::fixture::commit_all(&main, "more functions");
        rift_history::fixture::git(
            &main,
            &[
                "worktree",
                "add",
                "--detach",
                linked.to_str().ok_or("linked folder")?,
                "HEAD",
            ],
        );
        let server =
            RiftMcp::build_settled_unwatched(&main, rift_index::WorkspaceIndexLimits::default())
                .await?;
        Ok((directory, server, linked))
    }

    #[tokio::test]
    async fn a_retained_change_page_tracks_the_linked_checkout_settings()
    -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let (_directory, server, linked) = comparison_checkouts().await?;
        let mut request: SearchParams = serde_json::from_value(serde_json::json!({
            "change": {
                "from": {"revision": "HEAD~1"},
                "to": {"worktree": linked, "revision": "HEAD"}
            },
            "max_results": 100
        }))?;
        let (first, next) = read_part(&server, request.clone(), None, 0, 4096).await?;
        let SearchReadResult::Results(first) = first else {
            return Err("expected the first part of the comparison".into());
        };
        request.view = Some(first.view.as_ref().ok_or("retained page")?.id.clone());
        crate::server::hermetic_workspace(&linked, "[source]\nexclude = ['lib.rs']\n")?;
        let (answer, _) = read_part(&server, request, None, next.ok_or("next part")?, 4096).await?;
        assert!(matches!(answer, SearchReadResult::Unavailable(_)));
        Ok(())
    }

    #[tokio::test]
    async fn change_checks_history_in_each_selected_checkout()
    -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        use crate::server::Parameters;
        use serde_json::json;

        let (_directory, server, linked) = comparison_checkouts().await?;
        let main = "worktree=.&revision=HEAD~1";
        let other = "worktree=agent-a&revision=HEAD";
        let request =
            |from: &str, to: &str| serde_json::from_value(json!({"from": from, "to": to}));
        let first = server.change(Parameters(request(main, other)?)).await?.0;
        assert!(!first.changes.is_empty());
        crate::server::hermetic_workspace(&linked, "[providers.history]\nenabled = false\n")?;
        for (from, to) in [
            ("worktree=.&revision=missing", other),
            (main, other),
            (other, main),
            (main, "worktree=agent-a&revision=missing"),
            ("worktree=agent-a", main),
            (main, "worktree=agent-a&staged=true"),
        ] {
            let result = server.change(Parameters(request(from, to)?)).await;
            let Err(ToolFailure::Registered(failure, _)) = result else {
                return Err(format!("expected the history setting for {from} and {to}").into());
            };
            assert_eq!(
                failure.registered().slug(),
                errors::server::read_unsupported::SLUG
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn committed_sources_check_history_in_the_selected_worktree()
    -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        use crate::server::Parameters;
        use serde_json::json;

        let (_directory, server, linked) = comparison_checkouts().await?;
        let source = "rift://source?namespace=local&revision=HEAD&path=lib.rs";
        let request = |context: &str, source: &str| {
            serde_json::from_value(json!({"context": context, "source": source}))
        };
        let other = "worktree=agent-a";
        server.sources(Parameters(request(other, source)?)).await?;
        crate::server::hermetic_workspace(&linked, "[providers.history]\nenabled = false\n")?;
        let explicit = rift_protocol::identity::SourceAddress::parse(source)?
            .with_selector("worktree", linked.to_str().ok_or("linked folder")?)?;
        for (context, address) in [
            (other, source),
            ("worktree=.", explicit.as_str()),
            ("worktree=agent-a&revision=missing", source),
        ] {
            let result = server.sources(Parameters(request(context, address)?)).await;
            let Err(ToolFailure::Registered(failure, _)) = result else {
                return Err(format!("expected the history setting for {context}").into());
            };
            assert_eq!(
                failure.registered().slug(),
                errors::server::read_unsupported::SLUG
            );
        }
        server
            .sources(Parameters(request("worktree=.", source)?))
            .await?;
        server
            .sources(Parameters(request(
                other,
                "rift://source?namespace=local&path=lib.rs",
            )?))
            .await?;
        Ok(())
    }

    #[tokio::test]
    async fn a_retained_change_page_checks_both_history_settings()
    -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let (_directory, server, linked) = comparison_checkouts().await?;
        let mut request: SearchParams = serde_json::from_value(serde_json::json!({
            "change": {
                "from": {"revision": "HEAD~1"},
                "to": {"worktree": linked, "revision": "HEAD"}
            },
            "max_results": 100
        }))?;
        let (first, next) = read_part(&server, request.clone(), None, 0, 4096).await?;
        let SearchReadResult::Results(first) = first else {
            return Err("expected the first part of the comparison".into());
        };
        request.view = Some(first.view.as_ref().ok_or("retained page")?.id.clone());
        crate::server::hermetic_workspace(&linked, "[providers.history]\nenabled = false\n")?;
        let answer = server
            .retrieval_response(request, None, next.ok_or("next part")?, 4096)
            .await;
        let Err(ToolFailure::Registered(failure, _)) = answer else {
            return Err("expected the linked checkout's history setting".into());
        };
        assert_eq!(
            failure.registered().slug(),
            errors::server::read_unsupported::SLUG
        );
        Ok(())
    }

    #[tokio::test]
    async fn retrieval_parts_read_the_retained_page_after_the_project_changes()
    -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let directory = tempfile::tempdir()?;
        let root = directory.path().canonicalize()?;
        crate::server::hermetic_workspace(&root, "")?;
        let source = beacon_functions(20);
        std::fs::write(root.join("lib.rs"), source)?;
        let server =
            RiftMcp::build_settled(&root, rift_index::WorkspaceIndexLimits::default()).await?;
        let mut request: SearchParams = serde_json::from_value(
            serde_json::json!({"pattern": "beacon", "target": "symbol", "scope": "local"}),
        )?;
        let reads = Arc::clone(&server.published.read().await.current.reads);
        let owner = reads.workspace_index().namespace().clone();
        let input = server
            .lanes
            .read
            .run("user view", move || reads.local_search_view_input())
            .await?;
        let user_views = server.local_views.get().ok_or("user view authority")?;
        let user = user_views
            .capture(input, rift_server::RetainedViewLimits::new(1, usize::MAX))?
            .ok_or("user view")?;
        server
            .retrieval_views
            .accept_limits(Some(rift_server::RetainedViewLimits::new(1, usize::MAX)));
        let (expected, _) = server.graph_search(request.clone()).await?;
        let SearchReadResult::Results(expected) = expected else {
            return Err("search rows".into());
        };
        let (first, next) = read_part(&server, request.clone(), None, 0, 4000).await?;
        let SearchReadResult::Results(first) = first else {
            return Err("retrieval page".into());
        };
        assert!(!expected.text_revisions.is_empty());
        assert_eq!(first.text_revisions, expected.text_revisions);
        request.view = Some(first.view.as_ref().ok_or("transport capture")?.id.clone());
        assert!(
            user_views
                .captured_view(user.id.as_str(), &root, &owner)?
                .is_ok()
        );
        let mut rows = first.results;
        let mut next = Some(next.ok_or("more than one part")?);
        std::fs::write(root.join("lib.rs"), "pub fn changed() {}\n")?;
        while let Some(after) = next {
            let (part, following) = read_part(&server, request.clone(), None, after, 4000).await?;
            let SearchReadResult::Results(part) = part else {
                return Err("retained retrieval part".into());
            };
            assert_eq!(part.text_revisions, expected.text_revisions);
            rows.extend(part.results);
            next = following;
        }
        assert_eq!(rows, expected.results);
        assert_eq!(
            server.retrieval_views.captured_view(
                request.view.as_ref().ok_or("transport capture")?.as_str(),
                &root,
                &owner
            )?,
            Err(rift_protocol::symbol_read::SymbolUnavailableReason::ViewExpired)
        );
        request.view = None;
        let _ = read_part(&server, request, None, 0, 4000).await?;
        assert!(
            user_views
                .captured_view(user.id.as_str(), &root, &owner)?
                .is_ok()
        );
        Ok(())
    }

    #[tokio::test]
    async fn retrieval_views_receive_the_accepted_retention_limits()
    -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let directory = tempfile::tempdir()?;
        let root = directory.path().canonicalize()?;
        crate::server::hermetic_workspace(&root, "[search.query]\nretained_views = 1\n")?;
        std::fs::write(root.join("lib.rs"), "pub fn beacon() {}\n")?;
        let server =
            RiftMcp::build_settled(&root, rift_index::WorkspaceIndexLimits::default()).await?;
        let owner = server
            .published
            .read()
            .await
            .current
            .reads
            .workspace_index()
            .namespace()
            .clone();
        let limits = rift_server::RetainedViewLimits::new(4, usize::MAX);
        let first = server.retrieval_views.capture_query_parts(
            (root.clone(), owner.clone()),
            vec![1],
            vec![(0, vec![1])],
            (None, None),
            limits,
        )?;
        let second = server.retrieval_views.capture_query_parts(
            (root.clone(), owner.clone()),
            vec![2],
            vec![(0, vec![2])],
            (None, None),
            limits,
        )?;
        assert_eq!(
            server
                .retrieval_views
                .captured_view(first.id.as_str(), &root, &owner)?,
            Err(rift_protocol::symbol_read::SymbolUnavailableReason::ViewExpired)
        );
        assert_eq!(
            server
                .retrieval_views
                .captured_view(second.id.as_str(), &root, &owner)?,
            Ok(second)
        );
        Ok(())
    }

    #[test]
    fn an_unfinished_retrieval_releases_its_capture_on_error_or_cancel() {
        let views = Arc::new(rift_server::LocalSymbolViews::new([9; 32]));
        let root = std::path::PathBuf::from(".");
        let owner = rift_protocol::identity::SymbolNamespace::Local;
        for cancel in [false, true] {
            let view = views
                .capture_query_parts(
                    (root.clone(), owner.clone()),
                    vec![1],
                    vec![(0, vec![1])],
                    (None, None),
                    rift_server::RetainedViewLimits::new(1, usize::MAX),
                )
                .expect("capture");
            let retained = RetrievalLease {
                views: Arc::clone(&views),
                id: Some(view.id.clone()),
            };
            if cancel {
                drop(retained);
            } else {
                let failure = errors::server::read_invalid()
                    .field("after")
                    .violation("invalid row")
                    .error();
                assert!(retained.finish(Err(failure), Some(1)).is_err());
            }
            assert_eq!(
                views
                    .captured_view(view.id.as_str(), &root, &owner)
                    .expect("view key"),
                Err(rift_protocol::symbol_read::SymbolUnavailableReason::ViewExpired)
            );
        }
    }

    #[tokio::test]
    async fn a_single_message_search_needs_no_retained_view()
    -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let directory = tempfile::tempdir()?;
        let root = directory.path().canonicalize()?;
        crate::server::hermetic_workspace(&root, "")?;
        std::fs::write(root.join("lib.rs"), "pub fn beacon() {}\n")?;
        let server =
            RiftMcp::build_settled(&root, rift_index::WorkspaceIndexLimits::default()).await?;
        server
            .retrieval_views
            .accept_limits(Some(rift_server::RetainedViewLimits::new(1, 1)));
        let request = serde_json::from_value(
            serde_json::json!({"pattern": "beacon", "target": "file", "scope": "local"}),
        )?;
        let (answer, next) = read_part(&server, request, None, 0, ANSWER_BYTES_MAX).await?;
        let SearchReadResult::Results(page) = answer else {
            return Err("search rows without retention".into());
        };
        assert!(!page.results.is_empty());
        assert!(page.view.is_none());
        assert_eq!(next, None);
        Ok(())
    }

    #[tokio::test]
    async fn staged_services_refuse_a_changed_index_and_a_new_answer_reads_it()
    -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let directory = tempfile::tempdir()?;
        let root = directory.path().canonicalize()?;
        crate::server::hermetic_workspace(&root, "")?;
        std::fs::write(root.join("lib.rs"), "pub fn beacon_first() {}\n")?;
        rift_history::fixture::init(&root);
        rift_history::fixture::commit_all(&root, "first declaration");
        let server =
            RiftMcp::build_settled(&root, rift_index::WorkspaceIndexLimits::default()).await?;
        let request = || {
            serde_json::from_value(serde_json::json!({
                "query": "beacon", "target": "symbol", "scope": "local",
                "revision": rift_protocol::revision::Revision::staged()
            }))
        };
        let (first, _) = read_part(&server, request()?, None, 0, ANSWER_BYTES_MAX).await?;
        let SearchReadResult::Results(first) = first else {
            return Err("first capture".into());
        };
        let capture = first.view.as_ref().ok_or("capture view")?.id.clone();
        // A working-tree edit leaves the selected Git index unchanged.
        std::fs::write(root.join("other.rs"), "pub fn other() {}\n")?;
        server
            .validation
            .observe_paths([rift_core::ProjectPath::new("other.rs")?])?;
        let (unchanged, _) = read_part(
            &server,
            request()?,
            Some(capture.clone()),
            0,
            ANSWER_BYTES_MAX,
        )
        .await?;
        let SearchReadResult::Results(unchanged) = unchanged else {
            return Err("unchanged staged selection".into());
        };
        assert_eq!(first.results, unchanged.results);
        std::fs::write(root.join("lib.rs"), "pub fn beacon_second() {}\n")?;
        rift_history::fixture::git(&root, &["add", "lib.rs"]);
        let (second, _) =
            read_part(&server, request()?, Some(capture), 0, ANSWER_BYTES_MAX).await?;
        assert!(matches!(
            second,
            SearchReadResult::Unavailable(
                rift_protocol::search_read::SearchUnavailable::Unavailable {
                    reason: rift_protocol::symbol_read::SymbolUnavailableReason::ViewContext,
                    ..
                }
            )
        ));
        let (next, _) = read_part(&server, request()?, None, 0, ANSWER_BYTES_MAX).await?;
        let SearchReadResult::Results(next) = next else {
            return Err("next answer".into());
        };
        assert_ne!(first.results, next.results);
        Ok(())
    }

    #[tokio::test]
    async fn staged_search_accepts_a_repository_without_an_index_file()
    -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let directory = tempfile::tempdir()?;
        let root = directory.path().canonicalize()?;
        rift_history::fixture::init(&root);
        crate::server::hermetic_workspace(&root, "")?;
        let server =
            RiftMcp::build_settled(&root, rift_index::WorkspaceIndexLimits::default()).await?;
        let request = serde_json::from_value(serde_json::json!({
            "query": "beacon", "target": "symbol", "scope": "local",
            "revision": rift_protocol::revision::Revision::staged()
        }))?;
        let (answer, _) = read_part(&server, request, None, 0, ANSWER_BYTES_MAX).await?;
        assert!(matches!(answer, SearchReadResult::Results(page) if page.results.is_empty()));
        Ok(())
    }

    #[tokio::test]
    async fn three_staged_services_share_one_retained_view()
    -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let directory = tempfile::tempdir()?;
        let root = directory.path().canonicalize()?;
        crate::server::hermetic_workspace(&root, "[search.query]\nretained_views = 1\n")?;
        std::fs::write(root.join("lib.rs"), "pub fn beacon() {}\n")?;
        rift_history::fixture::init(&root);
        rift_history::fixture::commit_all(&root, "declaration");
        let server =
            RiftMcp::build_settled(&root, rift_index::WorkspaceIndexLimits::default()).await?;
        let request: SearchParams = serde_json::from_value(serde_json::json!({
            "query": "beacon", "target": "symbol", "scope": "local",
            "revision": rift_protocol::revision::Revision::staged()
        }))?;
        let (first, _) = read_part(&server, request.clone(), None, 0, ANSWER_BYTES_MAX).await?;
        let SearchReadResult::Results(first) = first else {
            return Err("first service".into());
        };
        let capture = first.view.as_ref().ok_or("shared capture")?.id.clone();
        for _ in 0..2 {
            let (answer, next) = read_part(
                &server,
                request.clone(),
                Some(capture.clone()),
                0,
                ANSWER_BYTES_MAX,
            )
            .await?;
            let SearchReadResult::Results(answer) = answer else {
                return Err("later service".into());
            };
            assert_eq!(answer.results, first.results);
            assert!(answer.view.is_none());
            assert_eq!(next, None);
        }
        Ok(())
    }
    #[tokio::test]
    async fn multipart_staged_services_share_one_view_slot()
    -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let directory = tempfile::tempdir()?;
        let root = directory.path().canonicalize()?;
        crate::server::hermetic_workspace(&root, "[search.query]\nretained_views = 1\n")?;
        std::fs::write(root.join("lib.rs"), beacon_functions(20))?;
        rift_history::fixture::init(&root);
        rift_history::fixture::commit_all(&root, "declarations");
        let server =
            RiftMcp::build_settled(&root, rift_index::WorkspaceIndexLimits::default()).await?;
        let request: SearchParams = serde_json::from_value(serde_json::json!({
            "query": "beacon", "target": "symbol", "scope": "local",
            "revision": rift_protocol::revision::Revision::staged()
        }))?;
        let mut capture = None;
        let mut expected = None;
        for _ in 0..3 {
            let mut request = request.clone();
            let (answer, mut next) =
                read_part(&server, request.clone(), capture.clone(), 0, 4000).await?;
            let SearchReadResult::Results(page) = answer else {
                return Err("first part".into());
            };
            let id = page.view.as_ref().ok_or("multipart capture")?.id.clone();
            if let Some(capture) = &capture {
                assert_eq!(capture, &id);
            }
            capture = Some(id.clone());
            request.view = Some(id);
            let mut rows = page.results;
            assert!(next.is_some());
            while let Some(after) = next {
                let (answer, following) =
                    read_part(&server, request.clone(), capture.clone(), after, 4000).await?;
                let SearchReadResult::Results(page) = answer else {
                    return Err("next part".into());
                };
                rows.extend(page.results);
                next = following;
            }
            assert_eq!(rows.len(), 20);
            if let Some(expected) = &expected {
                assert_eq!(expected, &rows);
            } else {
                expected = Some(rows);
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn staged_parts_read_all_rows_once_and_keep_working_edits()
    -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let directory = tempfile::tempdir()?;
        let root = directory.path().canonicalize()?;
        crate::server::hermetic_workspace(&root, "")?;
        std::fs::write(root.join("lib.rs"), beacon_functions(10001))?;
        rift_history::fixture::init(&root);
        rift_history::fixture::commit_all(&root, "declarations");
        let server =
            RiftMcp::build_settled(&root, rift_index::WorkspaceIndexLimits::default()).await?;
        let mut request: SearchParams = serde_json::from_value(serde_json::json!({
            "query": "beacon", "target": "symbol", "scope": "local", "max_results": 10000,
            "revision": Revision::staged()
        }))?;
        super::super::super::SOURCE_STATE_BUILDS.set(0);
        let (first, mut next) = read_part(&server, request.clone(), None, 0, 2_000_000).await?;
        let SearchReadResult::Results(first) = first else {
            return Err("first part".into());
        };
        assert_eq!(first.pagination.total, 10001);
        assert_eq!(first.pagination.pages, 1);
        assert!(next.is_some());
        let capture = first.view.as_ref().ok_or("capture")?.id.clone();
        request.view = Some(capture.clone());
        let (same, repeated) = read_part(
            &server,
            request.clone(),
            Some(capture.clone()),
            0,
            2_000_000,
        )
        .await?;
        let SearchReadResult::Results(same) = same else {
            return Err("same state".into());
        };
        assert_eq!(first.results, same.results);
        assert_eq!(next, repeated);
        std::fs::write(root.join("other.rs"), "pub fn other() {}\n")?;
        server
            .validation
            .observe_paths([rift_core::ProjectPath::new("other.rs")?])?;
        let mut rows = first.results;
        while let Some(after) = next {
            let (part, following) = read_part(
                &server,
                request.clone(),
                Some(capture.clone()),
                after,
                2_000_000,
            )
            .await?;
            let SearchReadResult::Results(part) = part else {
                return Err("retained part".into());
            };
            assert_eq!(part.revision, first.revision);
            rows.extend(part.results);
            next = following;
        }
        assert_eq!(rows.len(), 10001);
        assert_eq!(super::super::super::SOURCE_STATE_BUILDS.get(), 1);
        request.view = None;
        let (same, _) = read_part(
            &server,
            request.clone(),
            Some(capture.clone()),
            0,
            2_000_000,
        )
        .await?;
        let SearchReadResult::Results(same) = same else {
            return Err("later service".into());
        };
        assert_eq!(same.revision, first.revision);
        assert_eq!(same.results, rows[..same.results.len()]);
        std::fs::write(root.join("lib.rs"), "pub fn changed() {}\n")?;
        rift_history::fixture::git(&root, &["add", "lib.rs"]);
        request.view = Some(capture.clone());
        let (changed, _) = read_part(&server, request, Some(capture), 0, 2_000_000).await?;
        assert!(matches!(
            changed,
            SearchReadResult::Unavailable(
                rift_protocol::search_read::SearchUnavailable::Unavailable {
                    reason: rift_protocol::symbol_read::SymbolUnavailableReason::ViewContext,
                    ..
                }
            )
        ));
        Ok(())
    }

    #[tokio::test]
    async fn a_configuration_change_refuses_the_staged_capture()
    -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let directory = tempfile::tempdir()?;
        let root = directory.path().canonicalize()?;
        crate::server::hermetic_workspace(&root, "")?;
        std::fs::write(root.join("lib.rs"), "pub fn beacon() {}\n")?;
        rift_history::fixture::init(&root);
        rift_history::fixture::commit_all(&root, "declaration");
        let server =
            RiftMcp::build_settled(&root, rift_index::WorkspaceIndexLimits::default()).await?;
        let request: SearchParams = serde_json::from_value(serde_json::json!({
            "query":"beacon", "target":"symbol", "scope":"local", "revision":Revision::staged()
        }))?;
        let (first, _) = read_part(&server, request.clone(), None, 0, ANSWER_BYTES_MAX).await?;
        let SearchReadResult::Results(first) = first else {
            return Err("first service".into());
        };
        let capture = first.view.as_ref().ok_or("capture")?.id.clone();
        std::fs::write(
            root.join("rift.toml"),
            "[search]\ndefault_scope = 'local'\n",
        )?;
        server
            .validation
            .observe_paths([rift_core::ProjectPath::new("rift.toml")?])?;
        let (changed, _) = read_part(&server, request, Some(capture), 0, ANSWER_BYTES_MAX).await?;
        assert!(matches!(
            changed,
            SearchReadResult::Unavailable(
                rift_protocol::search_read::SearchUnavailable::Unavailable {
                    reason: rift_protocol::symbol_read::SymbolUnavailableReason::ViewContext,
                    ..
                }
            )
        ));
        Ok(())
    }
}
