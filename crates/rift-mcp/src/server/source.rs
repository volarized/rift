//! MCP source resources use the selected source reader.

use rift_protocol::identity::{SOURCE_ADDRESS_PREFIX, SourceAddress, SourceNamespace};
use rift_protocol::source_bytes::{ReadSourceParams, ReadSourceResult, SourceContent};
use rmcp::ErrorData;
use rmcp::model::{ReadResourceResult, ResourceContents};

use super::{ConfigurationState, RiftMcp, wire};

impl RiftMcp {
    pub(super) async fn read_source_resource(
        &self,
        uri: &str,
    ) -> Result<ReadResourceResult, ErrorData> {
        let refused = |detail: String| ErrorData::resource_not_found(detail, None);
        let address = SourceAddress::parse(uri).map_err(|error| refused(error.to_string()))?;
        let selected = connection_source(&address)?;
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
            let cache = self.blocking.content_cache();
            let reads = std::sync::Arc::clone(&resolved.published.reads);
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
            .map(|content| resource_content(content, &address))
            .collect::<Result<Vec<_>, ErrorData>>()?;
        Ok(ReadResourceResult::new(contents))
    }
}

fn connection_source(address: &SourceAddress) -> Result<SourceAddress, ErrorData> {
    let refused = |detail: String| ErrorData::resource_not_found(detail, None);
    let mut selected = address.clone();
    if address.namespace() == SourceNamespace::Local {
        if address
            .selector("project")
            .is_some_and(|value| value != "local")
        {
            return Err(refused(
                "source project does not name this connection".into(),
            ));
        }
        let mut uri = SourceAddress::builder(SourceNamespace::Local, address.target().clone());
        for key in ["submodule", "revision", "cached", "profile"] {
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
    mut content: SourceContent,
    address: &SourceAddress,
) -> Result<ResourceContents, ErrorData> {
    let refused = |detail: String| ErrorData::resource_not_found(detail, None);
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
    Ok(match content {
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

pub(super) fn is_source(uri: &str) -> bool {
    uri.starts_with(SOURCE_ADDRESS_PREFIX)
}
