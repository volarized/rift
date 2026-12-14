//! Per-file syntax facts kept between workspace captures.

use std::io::{self, Write};
use std::sync::Arc;

use rift_core::FileDigest;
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
    python_overload: Option<PythonOverload>,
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
            kind: names.symbol_kind(&self.kind).ok_or_else(invalid)?,
            syntax_element_kind: self
                .syntax_element_kind
                .map(|name| names.syntax_element_kind(&name).ok_or_else(invalid))
                .transpose()?,
            kinds: self.kinds,
            visibility: self.visibility,
            range: self.range,
            item_range: self.item_range,
            name_range: self.name_range,
            body_range: self.body_range,
            signatures: self.signatures,
            documentation: self.documentation,
            documentation_ranges: self.documentation_ranges,
            module_path: self.module_path,
            python_overload: self.python_overload,
            rust_structural_impl: self.rust_structural_impl,
            ecmascript_implicit_export: self.ecmascript_implicit_export,
        })
    }
}

fn bounds(limits: SyntaxLimits) -> [usize; 3] {
    [
        limits.source_bytes_max(),
        limits.syntax_elements_max(),
        limits.syntax_depth_max(),
    ]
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
    /// Encodes normalized syntax facts, their source identity and the bounds used to parse them.
    ///
    /// # Errors
    ///
    /// Returns an error when no parse recorded the source identity and bounds, or the encoded
    /// facts exceed [`SYNTAX_FACTS_BYTES_MAX`].
    pub fn encode(&self) -> Result<Vec<u8>, RiftError> {
        let invalid = || errors::syntax::facts_structure_invalid().error();
        let identity = self.source_identity().ok_or_else(invalid)?;
        let limits = self.syntax_limits().ok_or_else(invalid)?;
        let mut output = FactBytes(Vec::new());
        serde_json::to_writer(&mut output, &(identity.as_bytes(), bounds(limits), self))
            .map_err(|_| errors::syntax::facts_count_exceeded().error())?;
        Ok(output.0)
    }

    /// Restores facts for the given source and syntax bounds. A later syntax-element read
    /// reconstructs the complete syntax tree from the original source.
    ///
    /// # Errors
    ///
    /// Returns an error for facts captured from another source identity, incompatible bounds,
    /// malformed facts, an oversized entry, or any fact refused by [`Self::from_parts`].
    pub fn decode(
        source: &str,
        identity: FileDigest,
        limits: SyntaxLimits,
        bytes: &[u8],
    ) -> Result<Self, RiftError> {
        if bytes.len() > SYNTAX_FACTS_BYTES_MAX {
            return errors::syntax::facts_count_exceeded().fail();
        }
        if source.len() > limits.source_bytes_max() {
            return errors::syntax::facts_source_too_large().fail();
        }
        let (captured_identity, captured_bounds, facts): ([u8; 32], [usize; 3], CapturedFacts) =
            serde_json::from_slice(bytes)
                .map_err(|_| errors::syntax::facts_structure_invalid().error())?;
        if FileDigest::from_bytes(captured_identity) != identity {
            return errors::syntax::facts_source_mismatch().fail();
        }
        if captured_bounds != bounds(limits) {
            return errors::syntax::facts_structure_invalid().fail();
        }
        let names = SyntaxNames::new(&facts.language)
            .ok_or_else(|| errors::syntax::facts_kind_invalid().error())?;
        let restore = |symbols: Vec<CapturedSymbol>| {
            if symbols.len() > limits.syntax_elements_max() {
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

pub(crate) mod project_path {
    use rift_core::ProjectPath;
    use serde::{Deserialize, Deserializer, Serializer, de::Error as _};

    pub(crate) fn serialize<S: Serializer>(
        path: &ProjectPath,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(path.as_str())
    }

    pub(crate) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<ProjectPath, D::Error> {
        ProjectPath::new(String::deserialize(deserializer)?).map_err(D::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{RustSyntaxProvider, SyntaxProvider, SyntaxSource};

    #[test]
    fn stored_facts_refuse_another_source_bound_or_declaration() {
        let path = rift_core::ProjectPath::new("src/lib.rs").expect("path");
        let empty =
            crate::SyntaxDocument::empty(crate::ShippedLanguage::Rust.language(), path.clone());
        assert!(empty.facts().encode().is_err());
        let text = "pub fn caller() { callee() }\nfn callee() {}\n";
        let limits = SyntaxLimits::default();
        let document = RustSyntaxProvider::default()
            .analyze(
                SyntaxSource {
                    path: &path,
                    text,
                    identity: Some(rift_core::FileDigest::of(text.as_bytes())),
                },
                limits,
            )
            .expect("document");
        let bytes = document.facts().encode().expect("encoded");
        let identity = FileDigest::of(text.as_bytes());
        let decode = |bytes: &[u8]| SyntaxFacts::decode(text, identity, limits, bytes);
        let changed = text.replace("caller", "viewer");
        assert!(
            SyntaxFacts::decode(&changed, FileDigest::of(changed.as_bytes()), limits, &bytes)
                .is_err()
        );
        let changed = SyntaxLimits::new(limits.source_bytes_max(), limits.syntax_elements_max(), 1)
            .expect("bounded");
        assert!(SyntaxFacts::decode(text, identity, changed, &bytes).is_err());
        assert!(decode(&bytes[..bytes.len() - 1]).is_err());
        let mut value: serde_json::Value = serde_json::from_slice(&bytes).expect("record");
        value[2]["symbols"][0]["kind"] = serde_json::json!("unknown");
        assert!(decode(&serde_json::to_vec(&value).expect("record")).is_err());
        value[2]["symbols"][0]["kind"] = serde_json::json!("function");
        value[2]["symbols"][0]["range"]["end"] = serde_json::json!(100_000);
        assert!(decode(&serde_json::to_vec(&value).expect("record")).is_err());
    }

    #[test]
    fn stored_facts_carry_the_source_bounds_and_declarations() {
        let path = rift_core::ProjectPath::new("src/lib.rs").expect("path");
        let text = "pub fn beacon() {}\n";
        let limits = SyntaxLimits::default();
        let document = RustSyntaxProvider::default()
            .analyze(
                SyntaxSource {
                    path: &path,
                    text,
                    identity: Some(rift_core::FileDigest::of(text.as_bytes())),
                },
                limits,
            )
            .expect("document");
        let bytes = document.facts().encode().expect("encoded");
        let (identity, captured_bounds, facts): ([u8; 32], [usize; 3], serde_json::Value) =
            serde_json::from_slice(&bytes).expect("source, bounds and facts");
        assert_eq!(identity, *FileDigest::of(text.as_bytes()).as_bytes());
        assert_eq!(captured_bounds, bounds(limits));
        assert_eq!(facts["symbols"][0]["name"], "beacon");
        assert!(SyntaxFacts::decode(text, FileDigest::of(text.as_bytes()), limits, &bytes).is_ok());
    }

    #[test]
    fn syntax_facts_storage_bounds_both_encoding_and_decoding() {
        let mut bytes = FactBytes(vec![0; SYNTAX_FACTS_BYTES_MAX]);
        assert!(bytes.write_all(b"x").is_err());
        bytes.0.push(0);
        assert!(
            SyntaxFacts::decode("", FileDigest::of(b""), SyntaxLimits::default(), &bytes.0)
                .is_err()
        );
    }
}
