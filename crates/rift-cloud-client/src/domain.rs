//! Domain values produced from validated global package responses.

use rift_error::RiftError;

use crate::{PackageIdentity, PackagePatternHit, TextRange, failure};

/// One package pattern match in the local read model: the file hit for the match, and the
/// symbol hit for the smallest declaration holding it, when one does.
#[derive(Clone, Debug, PartialEq)]
pub struct PackagePatternMatch {
    /// Package that owns the file.
    pub package: rift_protocol::read::PackageIdentity,
    /// File hit addressed by `unit`, whose `range` is the match's bytes.
    pub file: rift_protocol::read::SearchHit,
    /// Symbol hit at the range of the declaration holding the match.
    pub declaration: Option<rift_protocol::read::SearchHit>,
}

impl TryFrom<&PackagePatternHit> for PackagePatternMatch {
    type Error = RiftError;

    fn try_from(value: &PackagePatternHit) -> Result<Self, Self::Error> {
        crate::package_source_path(&value.package, &value.unit)?;
        let line =
            u64::try_from(value.line).map_err(|source| invalid_source("location", source))?;
        let size =
            u64::try_from(value.size).map_err(|source| invalid_source("location", source))?;
        if line == 0 || value.range.end < value.range.start || size < value.range.end {
            return Err(invalid("location"));
        }
        let file = rift_protocol::read::SearchHit {
            hit: rift_protocol::read::SearchHitTarget::File {
                size,
                languages: Vec::new(),
            },
            score: None,
            matched_by: vec![rift_protocol::read::MatchedField::Content],
            source: value.source.clone(),
            range: Some(text_range(&value.range)),
            line: Some(line),
            path: None,
            unit: Some(protocol_unit(&value.unit)?),
            traversal_path: None,
            distance: None,
            change: None,
            last_revision: None,
        };
        let declaration = value
            .declaration
            .as_ref()
            .map(|declaration| declaration_hit(&value.package, &value.unit, declaration))
            .transpose()?;
        Ok(Self {
            package: package_identity(&value.package),
            file,
            declaration,
        })
    }
}

/// Validates and retains the shared hit for the declaration holding one pattern match.
pub(crate) fn declaration_hit(
    package: &PackageIdentity,
    unit: &str,
    declaration: &rift_protocol::read::SearchHit,
) -> Result<rift_protocol::read::SearchHit, RiftError> {
    use rift_protocol::read::{SearchHitTarget, SourceLocationKind};
    let SearchHitTarget::Symbol { symbol } = &declaration.hit else {
        return Err(invalid("target"));
    };
    let owner = package_identity(package)
        .namespace()
        .map_err(|source| invalid_source("package", source))?;
    let identity = symbol.fqdn.as_ref().ok_or_else(|| invalid("symbol.fqdn"))?;
    if identity.language() != symbol.language {
        return Err(invalid("symbol.fqdn"));
    }
    if symbol.registry.as_ref() != owner.registry().as_ref() {
        return Err(invalid("registry"));
    }
    if symbol.origin.location != Some(SourceLocationKind::Dependency)
        || symbol.origin.package.as_ref() != Some(&package_identity(package))
        || symbol.origin.runtime.is_some()
    {
        return Err(invalid("origin"));
    }
    if declaration.path.is_some()
        || declaration
            .unit
            .as_ref()
            .map(rift_protocol::identity::SourceAddress::as_str)
            != Some(unit)
    {
        return Err(invalid("source_identity"));
    }
    if declaration
        .range
        .as_ref()
        .is_none_or(|range| range.end < range.start)
        || declaration.line.is_none_or(|line| line == 0)
    {
        return Err(invalid("location"));
    }
    if declaration.source.as_ref().is_some_and(|source| {
        source.len() as u64 > rift_protocol::configuration::GLOBAL_SOURCE_BYTES_MAX
    }) {
        return Err(invalid("source"));
    }
    Ok(declaration.clone())
}

/// Validates one shared package/runtime search hit and returns its ranking identity.
///
/// # Errors
///
/// Returns a registered response error if the hit names an invalid owner, kind or source.
pub fn search_hit_identity(
    hit: &rift_protocol::read::SearchHit,
) -> Result<rift_ranking::DocumentIdentity, RiftError> {
    if matches!(
        hit.hit,
        rift_protocol::read::SearchHitTarget::Documentation { .. }
    ) {
        documentation_identity(hit)
    } else {
        canonical_identity(hit)
    }
}

fn documentation_identity(
    hit: &rift_protocol::read::SearchHit,
) -> Result<rift_ranking::DocumentIdentity, RiftError> {
    use rift_protocol::{documentation::DocumentationSourceIdentity, read::SearchHitTarget};
    let SearchHitTarget::Documentation { documentation } = &hit.hit else {
        return Err(invalid("target"));
    };
    rift_analysis::documentation::validate_documentation_hit(documentation)
        .map_err(|source| invalid_source("documentation", source))?;
    let package = documentation
        .source
        .origin
        .package
        .clone()
        .ok_or_else(|| invalid("documentation"))?;
    let DocumentationSourceIdentity::Package { unit } = &documentation.block.source.source else {
        return Err(invalid("source_identity"));
    };
    package_source_unit_prefix(&package, unit)?;
    if hit.path.is_some()
        || hit.unit.as_ref() != Some(unit)
        || hit.range.as_ref() != Some(&documentation.block.range)
        || hit.line != Some(documentation.block.line)
        || hit.matched_by.is_empty()
        || hit.source.as_ref().is_some_and(|source| {
            source.len() as u64 > documentation.block.range.end - documentation.block.range.start
        })
    {
        return Err(invalid("documentation"));
    }
    let identity =
        rift_ranking::DocumentIdentity::for_documentation_block(&documentation.block.identity.0)
            .map_err(|source| invalid_source("documentation.identity", source))?;
    Ok(identity)
}

fn canonical_identity(
    hit: &rift_protocol::read::SearchHit,
) -> Result<rift_ranking::DocumentIdentity, RiftError> {
    use rift_protocol::identity::{SymbolAddress, SymbolNamespace};
    let rift_protocol::read::SearchHitTarget::Symbol { symbol } = &hit.hit else {
        return Err(invalid("target"));
    };
    let id = symbol.fqdn.as_ref().ok_or_else(|| invalid("symbol.fqdn"))?;
    let parsed = SymbolAddress::parse(id.as_str())
        .map_err(|source| invalid_source("symbol.fqdn", source))?;
    if !symbol.kind.is_valid() {
        return Err(invalid("symbol.kind"));
    }
    if !symbol.name_is_public() || parsed.language() != symbol.language {
        return Err(invalid("symbol"));
    }
    let source_owner = symbol
        .origin
        .package
        .as_ref()
        .map(rift_protocol::read::PackageIdentity::namespace)
        .or_else(|| {
            symbol
                .origin
                .runtime
                .as_ref()
                .map(rift_protocol::read::RuntimeIdentity::namespace)
        })
        .transpose()?
        .ok_or_else(|| invalid("symbol.origin"))?;
    if hit.unit.as_ref().is_some_and(|unit| {
        unit.released_path()
            .is_none_or(|(owner, _)| owner != source_owner.address_namespace())
    }) {
        return Err(invalid("symbol.origin"));
    }
    let package = match source_owner {
        SymbolNamespace::Package { .. } => {
            let package = symbol.origin.package.as_ref().filter(|package| {
                package
                    .namespace()
                    .is_ok_and(|owner| owner.registry().as_ref() == symbol.registry.as_ref())
            });
            if package.is_none() || symbol.origin.runtime.is_some() {
                return Err(invalid("symbol.origin"));
            }
            package.cloned()
        }
        SymbolNamespace::Runtime { .. } => {
            if symbol.registry.is_some()
                || symbol.origin.package.is_some()
                || symbol
                    .origin
                    .runtime
                    .as_ref()
                    .is_none_or(|runtime| runtime.namespace().is_err())
            {
                return Err(invalid("symbol.origin"));
            }
            None
        }
        SymbolNamespace::Local
        | SymbolNamespace::NamedLocal { .. }
        | SymbolNamespace::ProfileLocal { .. }
        | SymbolNamespace::NamedProfileLocal { .. } => {
            return Err(invalid("symbol.fqdn"));
        }
    };
    if let Some(package) = &package
        && let Some(unit) = &hit.unit
    {
        package_source_unit_prefix(package, unit)?;
        let owner = PackageIdentity {
            manager: package.manager.clone(),
            registry: package.registry.clone(),
            name: package.name.clone(),
            version: package.version.clone(),
        };
        declaration_hit(&owner, unit.as_str(), hit)?;
    }
    let identity = rift_ranking::DocumentIdentity::new(id.as_str().to_owned())
        .map_err(|source| invalid_source("symbol.fqdn", source))?;
    let identity = match &symbol.registry {
        Some(registry) => identity.scoped(&[registry.as_str()]),
        None => identity,
    };
    Ok(identity)
}

fn package_source_unit_prefix(
    package: &rift_protocol::read::PackageIdentity,
    unit: &rift_protocol::read::SourceAddress,
) -> Result<String, RiftError> {
    let parsed = rift_core::SourceUnitId::from_address(unit)
        .map_err(|source| invalid_source("source_identity", source))?;
    let owner = package
        .namespace()
        .map_err(|source| invalid_source("source_identity", source))?;
    if parsed.source_owner() != Some(&owner.address_namespace()) {
        return Err(invalid("source_identity"));
    }
    Ok(unit.to_string())
}

pub(crate) fn package_identity(value: &PackageIdentity) -> rift_protocol::read::PackageIdentity {
    rift_protocol::read::PackageIdentity {
        manager: value.manager.clone(),
        registry: value.registry.clone(),
        name: value.name.clone(),
        version: value.version.clone(),
    }
}

fn protocol_unit(value: &str) -> Result<rift_protocol::read::SourceAddress, RiftError> {
    rift_protocol::read::SourceAddress::parse(value)
        .map_err(|source| invalid_source("unit", source))
}

fn text_range(value: &TextRange) -> rift_protocol::read::TextRange {
    rift_protocol::read::TextRange {
        start: value.start,
        end: value.end,
    }
}

fn invalid(field: &'static str) -> RiftError {
    failure::response_invalid("invalid", field, "field failed validation", None)
}

fn invalid_source(
    field: &'static str,
    source: impl Into<Box<dyn std::error::Error + Send + Sync + 'static>>,
) -> RiftError {
    failure::response_source("invalid", field, "field failed validation", None, source)
}

#[cfg(test)]
mod tests {
    fn assert_response_field(error: &rift_error::RiftError, expected: &str) {
        assert_eq!(error.slug().as_str(), "rift.client.response_invalid");
        assert!(error.fields().iter().any(|field| {
            field.key() == "field"
                && matches!(field.value(), rift_error::ErrorValue::Display(value) if value == expected)
        }));
    }

    use super::*;

    fn package() -> PackageIdentity {
        PackageIdentity {
            manager: "cargo".to_owned(),
            registry: "crates.io".to_owned(),
            name: "helper".to_owned(),
            version: "1.0.0".to_owned(),
        }
    }

    fn symbol(package: &PackageIdentity) -> rift_protocol::read::Symbol {
        serde_json::from_value(serde_json::json!({
            "fqdn":"rift://symbol/rust/helper#helper_beacon",
            "registry":package.registry,"language":"rust","name":"helper_beacon","kind":"function",
            "origin":{"location":"dependency","source_kind":"authored","package":package},
            "documentation":[{"format":"markdown","text":"Beacon docs"}],"kinds":["callable"]
        }))
        .expect("shared symbol")
    }

    fn unit() -> String {
        "rift://source?namespace=cargo&package=helper&path=src/lib.rs".to_owned()
    }

    fn documentation() -> rift_protocol::documentation::DocumentationHit {
        serde_json::from_value(serde_json::json!({
            "documentation_revision":"0123abcd",
            "block": {
                "identity":"1".repeat(64), "content_digest":"2".repeat(64),
                "source":{"source":{"kind":"package","unit":"rift://source?namespace=cargo&package=helper&path=README.md"}},
                "range":{"start":0,"end":40}, "line":1, "kind":"prose"
            },
            "source": {
                "identity":{"source":{"kind":"package","unit":"rift://source?namespace=cargo&package=helper&path=README.md"}},
                "revision":"3".repeat(64), "content_digest":"4".repeat(64),
                "origin":{"location":"dependency","source_kind":"authored","package":{"manager":"cargo","registry":"crates.io","name":"helper","version":"1.0.0"}},
                "format":"markdown", "media_type":"text/markdown", "selection":"package_archive", "byte_length":40
            }
        })).expect("documentation fixture")
    }

    fn documentation_item(
        hit: &rift_protocol::documentation::DocumentationHit,
    ) -> rift_protocol::read::SearchHit {
        let unit = match &hit.block.source.source {
            rift_protocol::documentation::DocumentationSourceIdentity::Package { unit } => {
                Some(unit.clone())
            }
            rift_protocol::documentation::DocumentationSourceIdentity::Project { .. } => None,
        };
        serde_json::from_value(serde_json::json!({"hit":{"target":"documentation","documentation":hit},
            "unit":unit,"range":hit.block.range,"line":hit.block.line,"matched_by":["content"],"source":"guide"})).expect("shared documentation fixture")
    }

    #[test]
    fn signature_link_refuses_an_invalid_symbol_fqdn() {
        let link = serde_json::json!({"range":{"start":0,"end":6},"symbol":"beacon"});
        assert!(serde_json::from_value::<rift_protocol::read::SignatureLink>(link).is_err());
    }

    #[test]
    fn documentation_candidate_validates_package_ranges_and_excerpt() {
        use rift_protocol::documentation::DocumentationSourceIdentity;
        let original = documentation();
        let item = documentation_item(&original);
        let identity = search_hit_identity(&item).expect("valid documentation");
        assert_eq!(item.source.as_deref(), Some("guide"));
        assert!(item.path.is_none());
        assert_eq!(
            identity,
            rift_ranking::DocumentIdentity::for_documentation_block(&original.block.identity.0)
                .expect("block identity")
        );
        for invalid_hit in [
            {
                let mut hit = original.clone();
                hit.block.range.end = 41;
                hit
            },
            {
                let mut hit = original.clone();
                hit.block.line = 0;
                hit
            },
            {
                let mut hit = original.clone();
                hit.block.source.source = DocumentationSourceIdentity::Package {
                    unit: rift_protocol::read::SourceAddress::parse(
                        "rift://source?namespace=cargo&package=other&path=README.md",
                    )
                    .expect("source address"),
                };
                hit
            },
            {
                let mut hit = original.clone();
                hit.source.identity.source = DocumentationSourceIdentity::Project {
                    path: rift_protocol::read::ProjectPath("README.md".to_owned()),
                };
                hit.block.source = hit.source.identity.clone();
                hit.source.origin.location = Some(rift_protocol::read::SourceLocationKind::Project);
                hit.source.selection =
                    rift_protocol::documentation::DocumentationSelectionReason::Workspace;
                hit
            },
        ] {
            assert!(search_hit_identity(&documentation_item(&invalid_hit)).is_err());
        }
        let mut item = documentation_item(&original);
        item.source = Some("x".repeat(41));
        assert!(search_hit_identity(&item).is_err());
    }

    #[test]
    fn documentation_candidate_refuses_wrong_target() {
        let mut item = documentation_item(&documentation());
        item.hit = rift_protocol::read::SearchHitTarget::File {
            size: 40,
            languages: Vec::new(),
        };

        assert_response_field(
            &(search_hit_identity(&item)).expect_err("registered refusal"),
            "target",
        );
    }

    #[test]
    fn search_candidate_maps_protocol_fields_and_identity() {
        let package = package();
        let hit = rift_protocol::read::SearchHit {
            hit: rift_protocol::read::SearchHitTarget::Symbol {
                symbol: Box::new(symbol(&package)),
            },
            unit: Some(protocol_unit(&unit()).expect("source fixture")),
            range: Some(text_range(&TextRange { start: 8, end: 24 })),
            line: Some(3),
            matched_by: vec![
                rift_protocol::read::MatchedField::Name,
                rift_protocol::read::MatchedField::Signature,
            ],
            source: Some("pub fn helper_beacon() {}".to_owned()),
            score: None,
            path: None,
            distance: None,
            traversal_path: None,
            change: None,
            last_revision: None,
        };
        let identity = search_hit_identity(&hit).expect("valid package hit");
        assert_eq!(
            identity,
            rift_ranking::DocumentIdentity::new("rift://symbol/rust/helper#helper_beacon")
                .expect("document identity")
                .scoped(&["crates.io"])
        );
        assert_eq!(hit.line, Some(3));
        assert_eq!(hit.matched_by.len(), 2);
        assert!(matches!(
            hit.hit,
            rift_protocol::read::SearchHitTarget::Symbol { .. }
        ));
    }

    /// A declaration matched inside its body retains content evidence.
    #[test]
    fn search_candidate_maps_a_body_match_to_content() {
        let package = package();
        let hit = rift_protocol::read::SearchHit {
            hit: rift_protocol::read::SearchHitTarget::Symbol {
                symbol: Box::new(symbol(&package)),
            },
            unit: Some(protocol_unit(&unit()).expect("source fixture")),
            range: Some(text_range(&TextRange { start: 8, end: 24 })),
            line: Some(3),
            matched_by: vec![rift_protocol::read::MatchedField::Content],
            source: None,
            score: None,
            path: None,
            distance: None,
            traversal_path: None,
            change: None,
            last_revision: None,
        };
        search_hit_identity(&hit).expect("valid body match");
        assert_eq!(hit.matched_by, [rift_protocol::read::MatchedField::Content]);
    }

    #[test]
    fn symbol_candidate_maps_nested_symbol_without_json_roundtrip() {
        let package = package();
        let mut symbol = symbol(&package);
        symbol.extensions = serde_json::from_value(
            serde_json::json!({"org.example.fact":{"data":{"stable":true}}}),
        )
        .expect("extensions");
        symbol.signatures = serde_json::from_value(serde_json::json!([{"display":"helper_beacon(value: Value)","language":"rust","parameters":[{"name":"value","optional":false,"variadic":false}]}])).expect("signature");
        let hit = rift_protocol::read::SearchHit {
            hit: rift_protocol::read::SearchHitTarget::Symbol {
                symbol: Box::new(symbol),
            },
            unit: Some(protocol_unit(&unit()).expect("source fixture")),
            range: Some(text_range(&TextRange { start: 8, end: 24 })),
            line: Some(3),
            matched_by: vec![rift_protocol::read::MatchedField::Name],
            source: None,
            score: None,
            path: None,
            distance: None,
            traversal_path: None,
            change: None,
            last_revision: None,
        };
        search_hit_identity(&hit).expect("valid package symbol");
        let rift_protocol::read::SearchHitTarget::Symbol { symbol } = &hit.hit else {
            panic!("symbol candidate");
        };
        assert_eq!(
            symbol.fqdn.as_ref().expect("fqdn").as_str().to_owned(),
            "rift://symbol/rust/helper#helper_beacon"
        );
        assert_eq!(symbol.documentation[0].text, "Beacon docs");
        assert_eq!(
            symbol.signatures[0].parameters[0].name.as_deref(),
            Some("value")
        );
        assert_eq!(symbol.extensions.0.len(), 1);
    }

    /// A canonical hit's origin names the owner selected by its source unit.
    #[test]
    fn canonical_candidate_refuses_an_origin_of_another_owner() {
        let hit = |id: &str, language: &str, origin: serde_json::Value| {
            serde_json::from_value::<rift_protocol::read::SearchHit>(serde_json::json!({
                "hit": {"target": "symbol", "symbol": {
                    "fqdn": id, "language": language, "name": "beacon", "kind": "function",
                    "registry": origin.pointer("/package/registry"),
                    "origin": origin
                }},
                "matched_by": ["name"], "range": {"start": 0, "end": 4}, "line": 1,
                "unit": if language == "python" {
                    "rift://source?namespace=stdlib&runtime=cpython&path=builtins.pyi"
                } else {
                    "rift://source?namespace=cargo&package=demo&path=src/lib.rs"
                }
            }))
            .expect("canonical hit fixture")
        };
        let package = |name: &str| {
            serde_json::json!({"location": "dependency", "source_kind": "authored", "package": {
                "manager": "cargo", "registry": "crates.io", "name": name, "version": "1.0.0"
            }})
        };
        let runtime = |name: &str| {
            serde_json::json!({"location": "stdlib", "source_kind": "authored", "runtime": {
                "runtime": name, "version": "3.12.9"
            }})
        };
        let package_id = "rift://symbol/rust/demo#beacon";
        let runtime_id = "rift://symbol/python/builtins#beacon";
        assert!(canonical_identity(&hit(package_id, "rust", package("demo"))).is_ok());
        assert!(canonical_identity(&hit(runtime_id, "python", runtime("cpython"))).is_ok());
        for (id, language, origin) in [
            (package_id, "rust", package("other")),
            (runtime_id, "python", runtime("pypy")),
            (runtime_id, "python", package("demo")),
        ] {
            assert_response_field(
                &canonical_identity(&hit(id, language, origin)).expect_err("another owner"),
                "symbol.origin",
            );
        }
    }

    #[test]
    fn candidate_rejects_a_malformed_kind() {
        let mut value = serde_json::to_value(symbol(&package())).expect("symbol");
        value["kind"] = serde_json::json!("9struct");
        let hit =
            serde_json::from_value(serde_json::json!({"hit":{"target":"symbol","symbol":value}}))
                .expect("shared hit");
        assert!(super::search_hit_identity(&hit).is_err());
    }

    #[test]
    fn candidate_rejects_invalid_source_identity() {
        let package = package();
        let mut hit = rift_protocol::read::SearchHit {
            hit: rift_protocol::read::SearchHitTarget::Symbol {
                symbol: Box::new(symbol(&package)),
            },
            unit: Some(protocol_unit(&unit()).expect("source fixture")),
            range: Some(text_range(&TextRange { start: 8, end: 24 })),
            line: Some(3),
            matched_by: vec![rift_protocol::read::MatchedField::Name],
            source: None,
            score: None,
            path: None,
            distance: None,
            traversal_path: None,
            change: None,
            last_revision: None,
        };
        hit.unit = Some(
            protocol_unit("rift://source?namespace=cargo&package=other&path=src/lib.rs")
                .expect("source fixture"),
        );
        assert_response_field(
            &(search_hit_identity(&hit)).expect_err("registered refusal"),
            "symbol.origin",
        );
    }
}
