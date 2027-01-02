//! Per-file syntax facts kept between workspace captures.

use std::io::{self, Write};
use std::sync::Arc;

use rift_core::FileKey;
use rift_error::{RiftError, errors};
use rift_protocol::read::{Documentation, Language, Signature, SymbolKind};
use serde::Deserialize;

use crate::{
    ByteRange, MacroInvocation, MarkdownFacts, MarkdownFactsParts, PythonOverload, RustModulePath,
    Scope, StaticFacts, StaticFactsParts, SyntaxExportBinding, SyntaxFacts, SyntaxFactsParts,
    SyntaxLimits, SyntaxNames, SyntaxOrigin, SyntaxSymbol,
};

/// Maximum encoded bytes for one cached file. Larger entries can be parsed from source.
pub const SYNTAX_FACTS_BYTES_MAX: usize = 16 << 20;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CapturedFacts {
    #[serde(default)]
    places: crate::SyntaxPlaces,
    origin: SyntaxOrigin,
    language: Language,
    symbols: Vec<CapturedSymbol>,
    left_out_symbols: Vec<CapturedSymbol>,
    export_bindings: Option<Vec<SyntaxExportBinding>>,
    macro_invocations: Option<Vec<MacroInvocation>>,
    scope: Option<Vec<Scope>>,
    static_facts: Option<StaticFactsParts>,
    has_errors: bool,
    variance_errors_only: bool,
    left_out_declarations: usize,
    markdown_facts: Option<MarkdownFactsParts>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CapturedSymbol {
    name: String,
    qualified_name: String,
    declaration_ordinal: usize,
    container: Option<String>,
    kind: String,
    syntax_element_kind: Option<String>,
    kinds: Vec<SymbolKind>,
    visibility: Option<String>,
    range: ByteRange,
    item_range: ByteRange,
    name_range: Option<ByteRange>,
    body_range: Option<ByteRange>,
    signatures: Arc<[Signature]>,
    documentation: Arc<[Documentation]>,
    documentation_ranges: Vec<ByteRange>,
    module_path: Option<RustModulePath>,
    python_overload: Option<Box<PythonOverload>>,
    rust_structural_impl: bool,
    ecmascript_implicit_export: bool,
}

impl CapturedSymbol {
    fn restore(self, names: &SyntaxNames) -> Result<SyntaxSymbol, RiftError> {
        let invalid = || errors::syntax::facts_kind_invalid().error();
        Ok(SyntaxSymbol {
            name: self.name,
            qualified_name: self.qualified_name,
            declaration_ordinal: self.declaration_ordinal,
            container: self.container,
            range: self.range,
            item_range: self.item_range,
            name_range: self.name_range,
            body_range: self.body_range,
            attributes: std::sync::Arc::new(crate::SyntaxAttributes {
                kind: names.symbol_kind(&self.kind).ok_or_else(invalid)?,
                syntax_element_kind: self
                    .syntax_element_kind
                    .map(|name| names.syntax_element_kind(&name).ok_or_else(invalid))
                    .transpose()?,
                kinds: self.kinds,
                visibility: self.visibility,
                signatures: self.signatures,
                documentation: self.documentation,
                documentation_ranges: self.documentation_ranges,
                module_path: self.module_path,
                python_overload: self.python_overload,
                rust_structural_impl: self.rust_structural_impl,
                ecmascript_implicit_export: self.ecmascript_implicit_export,
            }),
        })
    }
}

fn bounds(limits: SyntaxLimits) -> ([usize; 3], bool) {
    (
        [
            limits.source_bytes_max(),
            limits.syntax_elements_max(),
            limits.syntax_depth_max(),
        ],
        limits.by_part(),
    )
}

struct FactBytes(Vec<u8>);

impl Write for FactBytes {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > SYNTAX_FACTS_BYTES_MAX - self.0.len() {
            return Err(io::Error::other(
                "encoded syntax facts exceed the file limit",
            ));
        }
        self.0.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl SyntaxFacts {
    /// Encodes normalized syntax facts and the bounds used to parse them.
    ///
    /// # Errors
    ///
    /// Returns an error when no parse recorded the syntax bounds, or the encoded
    /// facts exceed [`SYNTAX_FACTS_BYTES_MAX`].
    pub fn encode(&self) -> Result<Vec<u8>, RiftError> {
        let invalid = || errors::syntax::facts_structure_invalid().error();
        let limits = self.syntax_limits().ok_or_else(invalid)?;
        let mut output = FactBytes(Vec::new());
        serde_json::to_writer(&mut output, &(bounds(limits), self))
            .map_err(|_| errors::syntax::facts_count_exceeded().error())?;
        Ok(output.0)
    }

    /// Restores facts for the given source and syntax bounds. A later syntax-element read
    /// reconstructs the complete syntax tree from the original source. The caller selects
    /// the stored row by its captured file identity.
    ///
    /// # Errors
    ///
    /// Returns an error for incompatible bounds, malformed facts, an oversized entry,
    /// or any fact refused by [`Self::from_parts`].
    pub fn decode(
        source: &str,
        identity: FileKey,
        limits: SyntaxLimits,
        bytes: &[u8],
    ) -> Result<Self, RiftError> {
        if bytes.len() > SYNTAX_FACTS_BYTES_MAX {
            return errors::syntax::facts_count_exceeded().fail();
        }
        if !limits.accepts_bytes(source.len()) {
            return errors::syntax::facts_source_too_large().fail();
        }
        let (captured_bounds, facts): (([usize; 3], bool), CapturedFacts) =
            serde_json::from_slice(bytes)
                .map_err(|_| errors::syntax::facts_structure_invalid().error())?;
        if captured_bounds != bounds(limits) {
            return errors::syntax::facts_structure_invalid().fail();
        }
        let names = SyntaxNames::new(&facts.language)
            .ok_or_else(|| errors::syntax::facts_kind_invalid().error())?;
        let restore = |symbols: Vec<CapturedSymbol>| {
            if !limits.accepts_rows(symbols.len()) {
                return errors::syntax::facts_count_exceeded().fail();
            }
            symbols
                .into_iter()
                .map(|symbol| symbol.restore(&names))
                .collect::<Result<Vec<_>, _>>()
        };
        let symbols = restore(facts.symbols)?;
        let left_out_symbols = restore(facts.left_out_symbols)?;
        let markdown_facts = facts
            .markdown_facts
            .map(|parts| MarkdownFacts::from_parts(source, &symbols, limits, parts))
            .transpose()?;
        let static_facts = facts
            .static_facts
            .map(|parts| StaticFacts::from_parts(source, limits, parts))
            .transpose()?;
        Self::from_parts(
            source,
            limits,
            SyntaxFactsParts {
                places: facts.places,
                origin: facts.origin,
                language: facts.language,
                symbols,
                left_out_symbols,
                export_bindings: facts.export_bindings,
                macro_invocations: facts.macro_invocations,
                scope: facts.scope,
                static_facts,
                has_errors: facts.has_errors,
                variance_errors_only: facts.variance_errors_only,
                left_out_declarations: facts.left_out_declarations,
                markdown_facts,
                source_identity: identity,
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{RustSyntaxProvider, SyntaxProvider, SyntaxSource};

    #[test]
    fn stored_facts_refuse_another_bound_or_declaration() {
        let path = rift_core::ProjectPath::new("src/lib.rs").expect("path");
        let empty =
            crate::SyntaxDocument::empty(crate::ShippedLanguage::Rust.language(), path.clone());
        assert!(empty.facts().encode().is_err());
        let text = "pub fn caller() { callee() }\nfn callee() {}\n";
        let identity = FileKey::released("fixture".into(), "1".into(), path.as_str().into());
        let limits = SyntaxLimits::default();
        let document = RustSyntaxProvider::default()
            .analyze(
                SyntaxSource {
                    path: &path,
                    text,
                    identity: Some(&identity),
                },
                limits,
            )
            .expect("document");
        let bytes = document.into_package_facts().encode().expect("encoded");
        let decode = |bytes: &[u8]| SyntaxFacts::decode(text, identity.clone(), limits, bytes);
        let changed = SyntaxLimits::new(limits.source_bytes_max(), limits.syntax_elements_max(), 1)
            .expect("bounded");
        assert!(SyntaxFacts::decode(text, identity.clone(), changed, &bytes).is_err());
        assert!(decode(&bytes[..bytes.len() - 1]).is_err());
        let mut value: serde_json::Value = serde_json::from_slice(&bytes).expect("record");
        let unscoped = serde_json::json!([value[0][0], value[1]]);
        assert!(decode(&serde_json::to_vec(&unscoped).expect("record")).is_err());
        assert!(SyntaxFacts::decode(text, identity.clone(), limits.for_index(), &bytes).is_err());
        let mut bad_parent = value.clone();
        bad_parent[1]["places"][1] = serde_json::json!(1);
        assert!(decode(&serde_json::to_vec(&bad_parent).expect("record")).is_err());
        let mut bad_item = value.clone();
        let first_root =
            1 + usize::try_from(bad_item[1]["places"][0].as_u64().expect("place count"))
                .expect("count fits");
        bad_item[1]["places"][first_root] = serde_json::json!(100_000);
        assert!(decode(&serde_json::to_vec(&bad_item).expect("record")).is_err());
        value[1]["symbols"][0]["kind"] = serde_json::json!("unknown");
        assert!(decode(&serde_json::to_vec(&value).expect("record")).is_err());
        value[1]["symbols"][0]["kind"] = serde_json::json!("function");
        value[1]["symbols"][0]["range"]["end"] = serde_json::json!(100_000);
        assert!(decode(&serde_json::to_vec(&value).expect("record")).is_err());
    }

    #[test]
    fn stored_facts_carry_the_bounds_and_declarations() {
        let path = rift_core::ProjectPath::new("src/lib.rs").expect("path");
        let text = "pub fn beacon() {}\n";
        let identity = FileKey::released("fixture".into(), "1".into(), path.as_str().into());
        let limits = SyntaxLimits::default();
        let document = RustSyntaxProvider::default()
            .analyze(
                SyntaxSource {
                    path: &path,
                    text,
                    identity: Some(&identity),
                },
                limits,
            )
            .expect("document");
        let bytes = document.facts().encode().expect("encoded");
        let (captured_bounds, facts): (([usize; 3], bool), serde_json::Value) =
            serde_json::from_slice(&bytes).expect("bounds and facts");
        assert_eq!(captured_bounds, bounds(limits));
        assert_eq!(facts["symbols"][0]["name"], "beacon");
        let identity = FileKey::released("fixture".into(), "2".into(), path.as_str().into());
        let restored =
            SyntaxFacts::decode(text, identity.clone(), limits, &bytes).expect("restored");
        assert_eq!(restored.source_identity(), Some(&identity));
    }

    #[test]
    fn syntax_facts_storage_bounds_both_encoding_and_decoding() {
        let mut bytes = FactBytes(vec![0; SYNTAX_FACTS_BYTES_MAX]);
        assert!(bytes.write_all(b"x").is_err());
        bytes.0.push(0);
        assert!(
            SyntaxFacts::decode(
                "",
                FileKey::released("fixture".into(), "1".into(), "empty.rs".into()),
                SyntaxLimits::default(),
                &bytes.0
            )
            .is_err()
        );
    }
}
