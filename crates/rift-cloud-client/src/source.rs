use rift_error::RiftError;

use std::collections::HashSet;

use rift_protocol::{
    identity::{SymbolAddressNamespace, SymbolFqdn, SymbolNamespace, parse_source_unit_identity},
    source_read::{DeclarationPositionResult, FindDeclarationsParams, FindDeclarationsResult},
};

use crate::{
    GlobalClient, PACKAGES_MAX, active_response_body_bytes_max, contract, failure, response,
    serialize_body, smaller_bound, validate_body_for_capabilities,
};

impl GlobalClient {
    /// Names declarations holding source positions in one immutable selection.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] when the request or answer breaks the contract, declaration lookup
    /// is unavailable, or the endpoint is unavailable.
    pub async fn find_declarations(
        &self,
        request: &FindDeclarationsParams,
    ) -> Result<FindDeclarationsResult, RiftError> {
        self.find_declarations_with_evidence(request)
            .await
            .map(|read| read.value)
    }

    /// Names declarations with the publication evidence returned beside every outcome.
    ///
    /// # Errors
    /// Returns the request, response and transport failures of [`Self::find_declarations`].
    ///
    /// # Cancel safety
    /// Cancellation drops the request without changing the selected publication.
    pub async fn find_declarations_with_evidence(
        &self,
        request: &FindDeclarationsParams,
    ) -> Result<rift_protocol::context::PublicationRead<FindDeclarationsResult>, RiftError> {
        rift_tracing::traced!(
            component = "global",
            operation = "find_declarations",
            async {
                if !self.inner.enabled {
                    return Err(failure::configuration_invalid(
                        "enabled",
                        "global client disabled",
                    ));
                }
                if !request.is_valid() {
                    return Err(failure::request_invalid(
                        "find_declarations",
                        "positions",
                        "field failed validation",
                    ));
                }
                let mut selections = HashSet::new();
                for position in &request.positions {
                    selections.insert((
                        global_source_owner(position.unit.as_str())?,
                        position.revision.as_ref(),
                        position.origin.as_ref(),
                    ));
                }
                let capabilities = self.capabilities().await?;
                crate::require_feature(&capabilities, crate::Feature::Declarations)?;
                if selections.len() > smaller_bound(capabilities.bounds.packages_max, PACKAGES_MAX)
                {
                    return Err(failure::request_invalid(
                        "find_declarations",
                        "positions",
                        "field failed validation",
                    ));
                }
                let body = serialize_body(request, self.inner.config.max_request)?;
                validate_body_for_capabilities(
                    &body,
                    &capabilities,
                    self.inner.config.max_request,
                )?;
                let raw = self
                    .request(
                        contract::Endpoint::Sources,
                        Some(body),
                        active_response_body_bytes_max(
                            &capabilities,
                            self.inner.config.max_response,
                        ),
                    )
                    .await;
                let raw = self.observed(raw).await?;
                let parsed = self.observed(response::source_declarations(raw)).await?;
                if !parsed.value.is_valid_for(request)
                    || !parsed.value.results.iter().all(|result| match result {
                        DeclarationPositionResult::Found { fqdn: id, .. } => {
                            SymbolFqdn::parse(id.as_str()).is_ok_and(|identity| {
                                matches!(
                                    identity.namespace(),
                                    SymbolNamespace::Package { .. }
                                        | SymbolNamespace::Runtime { .. }
                                )
                            })
                        }
                        _ => true,
                    })
                {
                    return self
                        .observed(Err(failure::response_invalid(
                            "find_declarations",
                            "body",
                            "field failed validation",
                            Some(parsed.meta.status),
                        )))
                        .await;
                }
                Ok(rift_protocol::context::PublicationRead {
                    value: parsed.value,
                    evidence: parsed.evidence,
                })
            }
        )
        .await
    }
}

fn global_source_owner(unit: &str) -> Result<SymbolAddressNamespace, RiftError> {
    let (owner, _) = parse_source_unit_identity(unit)?;
    match owner {
        Some(owner @ (SymbolNamespace::Package { .. } | SymbolNamespace::Runtime { .. })) => {
            Ok(owner)
        }
        _ => Err(failure::request_invalid(
            "global_source_owner",
            "unit",
            "field failed validation",
        )),
    }
}

impl GlobalClient {
    /// Reads exact bytes and requested syntax from a collected source address.
    ///
    /// # Errors
    /// Returns a request, transport or response violation when the selected address cannot
    /// be read within the advertised bounds.
    pub async fn read_source(
        &self,
        request: &rift_protocol::source_bytes::ReadSourceParams,
    ) -> Result<rift_protocol::source_bytes::ReadSourceResult, RiftError> {
        self.read_source_with_evidence(request)
            .await
            .map(|read| read.value)
    }

    /// Reads selected bytes with the publication evidence returned beside every outcome.
    ///
    /// # Errors
    /// Returns the request, response and transport failures of [`Self::read_source`].
    ///
    /// # Cancel safety
    /// Cancellation drops the request without changing the selected publication.
    pub async fn read_source_with_evidence(
        &self,
        request: &rift_protocol::source_bytes::ReadSourceParams,
    ) -> Result<
        rift_protocol::context::PublicationRead<rift_protocol::source_bytes::ReadSourceResult>,
        RiftError,
    > {
        if !self.inner.enabled {
            return Err(failure::configuration_invalid(
                "enabled",
                "global client disabled",
            ));
        }
        validate_source_request(request)?;
        let capabilities = self.capabilities().await?;
        crate::require_feature(&capabilities, crate::Feature::Sources)?;
        let body = serialize_body(request, self.inner.config.max_request)?;
        validate_body_for_capabilities(&body, &capabilities, self.inner.config.max_request)?;
        let raw = self
            .request(
                contract::Endpoint::Sources,
                Some(body),
                active_response_body_bytes_max(&capabilities, self.inner.config.max_response),
            )
            .await;
        let raw = self.observed(raw).await?;
        let parsed = self.observed(response::source_bytes(raw)).await?;
        let source_max = smaller_bound(
            capabilities.bounds.source_bytes_max,
            self.inner.config.max_source,
        );
        if !valid_source_result(request, &parsed.value, source_max) {
            return self
                .observed(Err(failure::response_invalid(
                    "sources",
                    "body",
                    "field failed validation",
                    Some(parsed.meta.status),
                )))
                .await;
        }
        Ok(rift_protocol::context::PublicationRead {
            value: parsed.value,
            evidence: parsed.evidence,
        })
    }
}

fn validate_source_request(
    request: &rift_protocol::source_bytes::ReadSourceParams,
) -> Result<(), RiftError> {
    use rift_protocol::identity::SourceNamespace;
    let uri = &request.uri;
    let release = match uri.namespace() {
        SourceNamespace::Cargo
        | SourceNamespace::Pypi
        | SourceNamespace::Npm
        | SourceNamespace::Maven => {
            uri.selector("registry").is_some()
                && uri.selector("package").is_some()
                && uri.selector("revision").is_some()
        }
        SourceNamespace::Stdlib => {
            uri.selector("runtime").is_some() && uri.selector("revision").is_some()
        }
        SourceNamespace::Git => {
            uri.selector("host").is_some()
                && uri.selector("repository").is_some()
                && uri
                    .selector("revision")
                    .is_some_and(rift_protocol::revision::is_commit_id)
        }
        SourceNamespace::Url => true,
        SourceNamespace::Local => false,
    };
    if release {
        Ok(())
    } else {
        Err(failure::request_invalid(
            "sources",
            "uri",
            "a collected source requires its owner and exact state",
        ))
    }
}

fn valid_source_result(
    request: &rift_protocol::source_bytes::ReadSourceParams,
    result: &rift_protocol::source_bytes::ReadSourceResult,
    bytes_max: usize,
) -> bool {
    use rift_protocol::source_bytes::{ReadSourceResult, SourceContent, SourceInclude};
    let ReadSourceResult::Read(read) = result else {
        return true;
    };
    let [content] = read.contents.as_slice() else {
        return false;
    };
    if content.uri() != &request.uri {
        return false;
    }
    let bytes_length = match content {
        SourceContent::Text { text, .. } => text.len(),
        SourceContent::Blob { blob, .. } => {
            if blob.len() > bytes_max.saturating_add(2) / 3 * 4 {
                return false;
            }
            let Ok(bytes) = data_encoding::BASE64.decode(blob.as_bytes()) else {
                return false;
            };
            bytes.len()
        }
    };
    if bytes_length > bytes_max {
        return false;
    }
    let start = request.uri.range().map_or(0, |range| range.start);
    let Some(end) = start.checked_add(u64::try_from(bytes_length).unwrap_or(u64::MAX)) else {
        return false;
    };
    if request.uri.range().is_some_and(|range| range.end != end) {
        return false;
    }
    let Some(syntax) = &read.syntax else {
        return true;
    };
    if !request.include.contains(&SourceInclude::Syntax) {
        return false;
    }
    let file = request.uri.without_range();
    let mut previous = std::collections::BTreeMap::new();
    syntax.iter().all(|element| {
        let valid = element.unit == file
            && !matches!(request.uri.target(), rift_protocol::identity::SourceTarget::Path(path)
                if request.uri.namespace() == rift_protocol::identity::SourceNamespace::Stdlib
                    && request.uri.selector("runtime") == Some("cpython") && path.starts_with("typeshed-")
                    && !rift_protocol::source_bytes::is_runtime_stub_source(
                        &format!("rift://source/external/{path}"),
                        &SymbolNamespace::Runtime { runtime: "cpython".to_owned() }, &element.language))
            && element.range.start >= start && element.range.end <= end
            && element.range.start <= element.range.end
            && element.kind.is_valid()
            && !previous.contains_key(&element.index)
            && element.parent.is_none_or(|parent| previous.get(&parent).is_some_and(|range: &&rift_protocol::read::TextRange| {
                range.start <= element.range.start && range.end >= element.range.end
            }));
        previous.insert(element.index, &element.range);
        valid
    })
}

#[cfg(test)]
mod source_tests {
    use super::*;
    use rift_protocol::identity::SourceAddress;
    use rift_protocol::source_bytes::{ReadSourceParams, ReadSourceResult, SourceInclude};
    use serde_json::json;

    #[test]
    fn byte_ranges_and_syntax_require_matching_bytes_and_enclosing_parents() {
        let uri = SourceAddress::parse("rift://source?namespace=cargo&registry=crates.io&package=demo&revision=1.0.0&path=lib.rs#4-8").expect("source address");
        let mut request = ReadSourceParams::bytes(uri.clone());
        request.include.insert(SourceInclude::Syntax);
        let file = uri.without_range();
        let value = json!({
            "contents":[{"uri":uri,"mimeType":"text/plain","text":"lamp"}],
            "syntax":[
                {"unit":file,"range":{"start":4,"end":8},"language":"rust","kind":"function_item","index":2},
                {"unit":file,"range":{"start":5,"end":7},"language":"rust","kind":"identifier","index":4,"parent":2}
            ]
        });
        let read: ReadSourceResult = serde_json::from_value(value.clone()).expect("source result");
        assert!(valid_source_result(&request, &read, 4));
        assert!(!valid_source_result(&request, &read, 3));
        let without_syntax = ReadSourceParams::bytes(uri);
        assert!(!valid_source_result(&without_syntax, &read, 4));
        for (field, invalid) in [
            ("/syntax/1/parent", json!(3)),
            ("/syntax/1/index", json!(2)),
            ("/syntax/1/range/start", json!(3)),
            ("/syntax/1/range/end", json!(9)),
            (
                "/syntax/1/unit",
                json!(
                    "rift://source?namespace=cargo&registry=crates.io&package=other&revision=1.0.0&path=lib.rs"
                ),
            ),
            ("/contents/0/text", json!("short")),
        ] {
            let mut changed = value.clone();
            *changed.pointer_mut(field).expect("fixture field") = invalid;
            let read = serde_json::from_value(changed).expect("typed result");
            assert!(!valid_source_result(&request, &read, 4), "{field}");
        }
        for (blob, valid) in [("bGFtcA==", true), ("bGFtcGU=", false), ("!!!!", false)] {
            let result = serde_json::from_value(json!({"contents":[{"uri":request.uri,"mimeType":"application/octet-stream","blob":blob}]})).expect("blob result");
            assert_eq!(valid_source_result(&request, &result, 4), valid, "{blob}");
        }
    }
}
