use rift_error::RiftError;

use std::collections::HashSet;

use rift_protocol::{
    identity::SymbolNamespace,
    source_read::{FindDeclarationsParams, FindDeclarationsResult},
};

use crate::{
    GlobalClient, PACKAGES_MAX, active_response_body_bytes_max, contract, failure, response,
    serialize_body, smaller_bound, validate_body_for_capabilities,
};

impl GlobalClient {
    /// Names declarations holding source positions in one immutable selection, with the
    /// publication evidence returned beside every outcome.
    ///
    /// # Errors
    /// Returns [`RiftError`] when the request or answer breaks the contract, declaration lookup
    /// is unavailable, or the endpoint is unavailable.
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
                        if request.positions.iter().any(|position| {
                            !rift_protocol::source_bytes::is_collected_source(&position.unit)
                        }) {
                            "unit"
                        } else {
                            "positions"
                        },
                        "field failed validation",
                    ));
                }
                let mut selections = HashSet::new();
                for position in &request.positions {
                    selections.insert((
                        position.unit.namespace(),
                        [
                            "registry",
                            "package",
                            "runtime",
                            "host",
                            "repository",
                            "revision",
                            "artifact",
                            "url",
                        ]
                        .map(|key| position.unit.selector(key)),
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
                if !parsed.value.is_valid_for(request) {
                    return self
                        .observed(Err(failure::response_invalid(
                            "find_declarations",
                            "body",
                            "field failed validation",
                            Some(parsed.meta.status),
                        )))
                        .await;
                }
                if parsed.value.results.iter().any(|result| {
                    matches!(
                        result,
                        rift_protocol::source_read::DeclarationPositionResult::Unavailable {
                            reason:
                                rift_protocol::symbol_read::SymbolUnavailableReason::NoResultsFound,
                            ..
                        }
                    )
                }) {
                    warn_source_no_results();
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

impl GlobalClient {
    /// Reads exact bytes and requested syntax from a collected source address, with the
    /// publication evidence returned beside every outcome.
    ///
    /// # Errors
    /// Returns a request, transport or response violation when the selected address cannot
    /// be read within the advertised bounds.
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
        if let rift_protocol::source_bytes::ReadSourceResult::Unavailable(
            rift_protocol::source_bytes::SourceUnavailable::Unavailable {
                reason: rift_protocol::symbol_read::SymbolUnavailableReason::NoResultsFound,
            },
        ) = &parsed.value
        {
            warn_source_no_results();
        }
        Ok(rift_protocol::context::PublicationRead {
            value: parsed.value,
            evidence: parsed.evidence,
        })
    }
}

fn warn_source_no_results() {
    rift_tracing::warn!(
        component = "global",
        operation = "sources",
        "source read has no answer for the selected publication"
    );
}

fn validate_source_request(
    request: &rift_protocol::source_bytes::ReadSourceParams,
) -> Result<(), RiftError> {
    let release = rift_protocol::source_bytes::is_collected_source(&request.uri);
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
            && element.contribution.as_ref().is_none_or(|source| {
                source.without_range() == file && source.range().is_some_and(|range| {
                    range.start <= element.range.start && range.end >= element.range.end
                })
            })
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
                {"unit":file,"contribution":uri,"range":{"start":4,"end":8},"language":"rust","kind":"function_item","index":2},
                {"unit":file,"contribution":uri,"range":{"start":5,"end":7},"language":"rust","kind":"identifier","index":4,"parent":2}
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
            (
                "/syntax/1/contribution",
                json!(
                    "rift://source?namespace=cargo&registry=crates.io&package=other&revision=1.0.0&path=lib.rs#4-8"
                ),
            ),
            (
                "/syntax/1/contribution",
                json!(
                    "rift://source?namespace=cargo&registry=crates.io&package=demo&revision=1.0.0&path=lib.rs#6-8"
                ),
            ),
            (
                "/syntax/1/contribution",
                json!(
                    "rift://source?namespace=cargo&registry=crates.io&package=demo&revision=1.0.0&path=lib.rs"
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
