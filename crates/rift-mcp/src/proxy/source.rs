//! Routing local source resources through accepted project registrations.

use rift_protocol::identity::{SourceAddress, SourceNamespace};
use rmcp::ErrorData;
use rmcp::model::{
    ClientRequest, GetExtensions as _, ReadResourceRequest, ReadResourceRequestParams,
    ReadResourceResponse, ResourceContents, ServerResult,
};

use super::RiftProxy;
use crate::resource::source_error;

impl RiftProxy {
    pub(super) async fn forward_resource(
        &self,
        request: ReadResourceRequestParams,
    ) -> Result<ReadResourceResponse, ErrorData> {
        if request
            .uri
            .starts_with(rift_protocol::identity::SOURCE_ADDRESS_PREFIX)
        {
            let address = SourceAddress::parse(&request.uri).map_err(source_error)?;
            if address.namespace() == SourceNamespace::Local {
                return self.read_local_resource(request, address).await;
            }
        }
        self.forward(self.resource_request(request), |result| match result {
            ServerResult::ReadResourceResult(result) => {
                Some(ReadResourceResponse::Complete(result))
            }
            ServerResult::InputRequiredResult(result) => {
                Some(ReadResourceResponse::InputRequired(result))
            }
            _ => None,
        })
        .await
    }

    /// The `resources/read` this proxy forwards, carrying the policy that selects from its
    /// answer, so the server need not send what the policy drops.
    fn resource_request(&self, request: ReadResourceRequestParams) -> ClientRequest {
        let mut request = ClientRequest::ReadResourceRequest(ReadResourceRequest::new(request));
        request.extensions_mut().insert(self.output);
        request
    }

    pub(in crate::proxy) fn source_backend(
        &self,
        address: &SourceAddress,
    ) -> Result<&Self, ErrorData> {
        let key = source_key(address);
        let selected = match key {
            Some(ref key) => self
                .backends
                .get(key)
                .ok_or_else(|| source_error("source project or profile is not served"))?,
            None => self,
        };
        let Some(worktree) = address
            .selector("worktree")
            .filter(|value| *value != "local")
        else {
            return Ok(selected);
        };
        let matches = |backend: &&Self| {
            let Some(root) = backend.source_root() else {
                return false;
            };
            root == worktree
                || (!std::path::Path::new(worktree).is_absolute()
                    && crate::context::worktree_folder(std::path::Path::new(root), worktree)
                        .is_some())
                || rift_server::local_source_root(
                    std::path::Path::new(root),
                    &rift_protocol::change::LocalState {
                        worktree: Some(worktree.to_owned()),
                        ..Default::default()
                    },
                )
                .is_ok()
        };
        if key.is_some() || address.selector("project") == Some("local") {
            return matches(&selected)
                .then_some(selected)
                .ok_or_else(|| source_error("source selectors name different served roots"));
        }
        std::iter::once(self)
            .chain(self.backends.values())
            .find(matches)
            .ok_or_else(|| source_error("source worktree is not served"))
    }

    fn source_root(&self) -> Option<&str> {
        self.accepted_root.as_deref().unwrap_or(&self.root).to_str()
    }

    pub(super) async fn read_local_resource(
        &self,
        mut request: ReadResourceRequestParams,
        address: SourceAddress,
    ) -> Result<ReadResourceResponse, ErrorData> {
        let backend = self.source_backend(&address)?;
        request.uri = source_address(&address, None)?.to_string();
        let response = backend
            .forward(
                ClientRequest::ReadResourceRequest(ReadResourceRequest::new(request)),
                |result| match result {
                    ServerResult::ReadResourceResult(result) => {
                        Some(ReadResourceResponse::Complete(result))
                    }
                    ServerResult::InputRequiredResult(result) => {
                        Some(ReadResourceResponse::InputRequired(result))
                    }
                    _ => None,
                },
            )
            .await?;
        let ReadResourceResponse::Complete(mut result) = response else {
            return Ok(response);
        };
        for content in &mut result.contents {
            let (ResourceContents::TextResourceContents { uri, .. }
            | ResourceContents::BlobResourceContents { uri, .. }) = content
            else {
                return Err(source_error("source answer contains unsupported content"));
            };
            let resolved = SourceAddress::parse(uri).map_err(source_error)?;
            if resolved.namespace() != SourceNamespace::Local
                || resolved.target() != address.target()
                || resolved.range() != address.range()
                || resolved.selector("worktree") != address.selector("worktree")
                || resolved.selector("submodule") != address.selector("submodule")
                || resolved.selector("cached") != address.selector("cached")
                || resolved.selector("revision").is_some() != address.selector("revision").is_some()
            {
                return Err(source_error(
                    "source answer does not match the selected address",
                ));
            }
            *uri = source_address(&resolved, Some(&address))?.to_string();
        }
        Ok(ReadResourceResponse::Complete(result))
    }
}

/// The registration key the project and profile selectors of `address` name, absent for
/// the primary project.
pub(in crate::proxy) fn source_key(address: &SourceAddress) -> Option<String> {
    let project = address
        .selector("project")
        .filter(|value| *value != "local");
    match (project, address.selector("profile")) {
        (Some(project), Some(profile)) => {
            Some(super::identity::project_profile_key(project, profile))
        }
        (Some(project), None) => Some(project.to_owned()),
        (None, Some(profile)) => Some(super::identity::profile_key(profile)),
        (None, None) => None,
    }
}

pub(in crate::proxy) fn source_address(
    address: &SourceAddress,
    selection: Option<&SourceAddress>,
) -> Result<SourceAddress, ErrorData> {
    let mut builder = SourceAddress::builder(SourceNamespace::Local, address.target().clone());
    for key in ["worktree", "submodule", "revision", "cached"] {
        if let Some(value) = address.selector(key) {
            builder = builder.selector(key, value);
        }
    }
    if let Some(selection) = selection {
        for key in ["project", "profile"] {
            if let Some(value) = selection.selector(key) {
                builder = builder.selector(key, value);
            }
        }
    }
    if let Some(range) = address.range() {
        builder = builder.range(range.clone());
    }
    builder.build().map_err(source_error)
}

#[cfg(test)]
mod tests;
