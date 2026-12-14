//! External callers restore facts without carrying parser or assembly code.

use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rift_protocol::read::{Documentation, Language, Signature, SymbolKind};
use rift_syntax::{
    ByteRange, RustModulePath, ScopeRange, SyntaxFacts, SyntaxFactsParts, SyntaxNames, SyntaxSymbol,
};
use serde::{Deserialize, Serialize};

use super::{PackageSyntax, ShippedLanguage, SyntaxLimits, analyze_with_library, canonical};

const SOURCE: &str = "/// Opens a file.\npub mod client { pub fn open() {} pub fn open() {} }\n";

#[derive(Serialize, Deserialize)]
enum CapturedModulePath {
    Absent,
    Literal { path: String, range: [u64; 2] },
    Conditional { attributes: Vec<[u64; 2]> },
    Unknown,
}

impl CapturedModulePath {
    fn capture(value: &RustModulePath) -> Self {
        match value {
            RustModulePath::Absent => Self::Absent,
            RustModulePath::Literal { path, range } => Self::Literal {
                path: path.as_str().to_owned(),
                range: captured_range(*range),
            },
            RustModulePath::Conditional { attributes } => Self::Conditional {
                attributes: attributes.iter().copied().map(captured_range).collect(),
            },
            RustModulePath::Unknown => Self::Unknown,
        }
    }

    fn restore(self) -> RustModulePath {
        match self {
            Self::Absent => RustModulePath::Absent,
            Self::Literal { path, range } => RustModulePath::Literal {
                path: rift_core::ProjectPath::new(path).expect("recorded module path"),
                range: restored_range(range),
            },
            Self::Conditional { attributes } => RustModulePath::Conditional {
                attributes: attributes.into_iter().map(restored_range).collect(),
            },
            Self::Unknown => RustModulePath::Unknown,
        }
    }
}

#[derive(Serialize, Deserialize)]
struct CapturedSymbol {
    name: String,
    qualified_name: String,
    declaration_ordinal: usize,
    container: Option<String>,
    kind: String,
    syntax_element_kind: Option<String>,
    kinds: Vec<SymbolKind>,
    visibility: Option<String>,
    range: [u64; 2],
    item_range: [u64; 2],
    name_range: Option<[u64; 2]>,
    body_range: Option<[u64; 2]>,
    signatures: Vec<Signature>,
    documentation: Vec<Documentation>,
    documentation_ranges: Vec<[u64; 2]>,
    module_path: Option<CapturedModulePath>,
    rust_structural_impl: bool,
    ecmascript_implicit_export: bool,
}

fn captured_range(range: ByteRange) -> [u64; 2] {
    [range.start, range.end]
}
fn restored_range(range: [u64; 2]) -> ByteRange {
    ByteRange {
        start: range[0],
        end: range[1],
    }
}

impl CapturedSymbol {
    fn capture(symbol: &SyntaxSymbol) -> Self {
        Self {
            name: symbol.name.clone(),
            qualified_name: symbol.qualified_name.clone(),
            declaration_ordinal: symbol.declaration_ordinal,
            container: symbol.container.clone(),
            kind: symbol.kind.to_owned(),
            syntax_element_kind: symbol.syntax_element_kind.map(str::to_owned),
            kinds: symbol.kinds.clone(),
            visibility: symbol.visibility.clone(),
            range: captured_range(symbol.range),
            item_range: captured_range(symbol.item_range),
            name_range: symbol.name_range.map(captured_range),
            body_range: symbol.body_range.map(captured_range),
            signatures: symbol.signatures.to_vec(),
            documentation: symbol.documentation.to_vec(),
            documentation_ranges: symbol
                .documentation_ranges
                .iter()
                .copied()
                .map(captured_range)
                .collect(),
            module_path: symbol.module_path.as_ref().map(CapturedModulePath::capture),
            rust_structural_impl: symbol.rust_structural_impl,
            ecmascript_implicit_export: symbol.ecmascript_implicit_export,
        }
    }

    fn restore(self, names: &SyntaxNames) -> SyntaxSymbol {
        SyntaxSymbol {
            name: self.name,
            qualified_name: self.qualified_name,
            declaration_ordinal: self.declaration_ordinal,
            container: self.container,
            kind: names
                .symbol_kind(&self.kind)
                .expect("recorded provider kind"),
            syntax_element_kind: self.syntax_element_kind.map(|kind| {
                names
                    .syntax_element_kind(&kind)
                    .expect("recorded syntax element kind")
            }),
            kinds: self.kinds,
            visibility: self.visibility,
            range: restored_range(self.range),
            item_range: restored_range(self.item_range),
            name_range: self.name_range.map(restored_range),
            body_range: self.body_range.map(restored_range),
            signatures: self.signatures.into(),
            documentation: self.documentation.into(),
            documentation_ranges: self
                .documentation_ranges
                .into_iter()
                .map(restored_range)
                .collect(),
            module_path: self.module_path.map(CapturedModulePath::restore),
            python_overload: None,
            rust_structural_impl: self.rust_structural_impl,
            ecmascript_implicit_export: self.ecmascript_implicit_export,
        }
    }
}

type MacroInvocation = ([u64; 2], Vec<[u64; 2]>, Option<Vec<[u64; 2]>>);

/// A scope row: `None` for the file scope, the braces of an inline module otherwise.
type Scope = (Option<[u64; 2]>, Option<Vec<[u64; 2]>>);

#[derive(Serialize, Deserialize)]
struct CapturedFacts {
    language: Language,
    source_digest: [u8; 32],
    file_digest: [u8; 32],
    analyzer_digest: String,
    limits: [u64; 3],
    symbols: Vec<CapturedSymbol>,
    macro_invocations: Option<Vec<MacroInvocation>>,
    scope: Option<Vec<Scope>>,
    has_errors: bool,
    left_out_declarations: u64,
}

impl CapturedFacts {
    fn capture(syntax: &PackageSyntax) -> Self {
        let identity = syntax.identity();
        Self {
            language: identity.language.clone(),
            source_digest: *syntax
                .facts()
                .source_digest()
                .expect("source witness")
                .as_bytes(),
            file_digest: *identity
                .source_digest
                .expect("captured identity")
                .as_bytes(),
            analyzer_digest: identity.analyzer_digest.clone(),
            limits: [
                identity.limits.source_bytes_max(),
                identity.limits.syntax_elements_max(),
                identity.limits.syntax_depth_max(),
            ]
            .map(|limit| u64::try_from(limit).expect("limit width")),
            symbols: syntax
                .facts()
                .symbols()
                .iter()
                .map(CapturedSymbol::capture)
                .collect(),
            macro_invocations: syntax.facts().macro_invocations().map(|ranges| {
                ranges
                    .iter()
                    .map(|(range, modules, direct)| {
                        (
                            [range.start, range.end],
                            modules
                                .iter()
                                .map(|range| [range.start, range.end])
                                .collect(),
                            direct.as_ref().map(|ranges| {
                                ranges
                                    .iter()
                                    .map(|range| [range.start, range.end])
                                    .collect()
                            }),
                        )
                    })
                    .collect()
            }),
            scope: syntax.facts().scope().map(|rows| {
                rows.iter()
                    .map(|(range, children)| {
                        (
                            match range {
                                ScopeRange::File => None,
                                ScopeRange::Inner(range) => Some([range.start, range.end]),
                            },
                            children.as_ref().map(|children| {
                                children
                                    .iter()
                                    .map(|range| [range.start, range.end])
                                    .collect()
                            }),
                        )
                    })
                    .collect()
            }),
            has_errors: syntax.facts().has_errors(),
            left_out_declarations: u64::try_from(syntax.facts().left_out_declaration_count())
                .expect("omission width"),
        }
    }

    fn restore(self) -> PackageSyntax {
        let limits = self
            .limits
            .map(|limit| usize::try_from(limit).expect("bounded limit"));
        let limits = SyntaxLimits::new(limits[0], limits[1], limits[2]).expect("recorded limits");
        let names = SyntaxNames::new(&self.language).expect("recorded provider");
        let digest = rift_core::FileDigest::from_bytes(self.source_digest);
        let mut facts = SyntaxFacts::from_parts(
            SOURCE,
            limits,
            SyntaxFactsParts {
                origin: rift_syntax::SyntaxOrigin::Provider,
                language: self.language.clone(),
                symbols: self
                    .symbols
                    .into_iter()
                    .map(|symbol| symbol.restore(&names))
                    .collect(),
                left_out_symbols: Vec::new(),
                has_errors: self.has_errors,
                variance_errors_only: false,
                left_out_declarations: usize::try_from(self.left_out_declarations)
                    .expect("bounded omissions"),
                markdown_facts: None,
                export_bindings: None,
                macro_invocations: self.macro_invocations.map(|ranges| {
                    ranges
                        .into_iter()
                        .map(|([start, end], modules, direct)| {
                            (
                                ByteRange { start, end },
                                modules
                                    .into_iter()
                                    .map(|[start, end]| ByteRange { start, end })
                                    .collect(),
                                direct.map(|ranges| {
                                    ranges
                                        .into_iter()
                                        .map(|[start, end]| ByteRange { start, end })
                                        .collect()
                                }),
                            )
                        })
                        .collect()
                }),
                scope: self.scope.map(|rows| {
                    rows.into_iter()
                        .map(|(range, children)| {
                            (
                                range.map_or(ScopeRange::File, |[start, end]| {
                                    ScopeRange::Inner(ByteRange { start, end })
                                }),
                                children.map(|children| {
                                    children
                                        .into_iter()
                                        .map(|[start, end]| ByteRange { start, end })
                                        .collect()
                                }),
                            )
                        })
                        .collect()
                }),
                source_digest: digest,
                static_facts: None,
            },
        )
        .expect("checked facts");
        let file_digest = rift_core::FileDigest::from_bytes(self.file_digest);
        facts.set_file_digest(file_digest);
        PackageSyntax::new(
            rift_analysis::PackageSyntaxIdentity {
                source_digest: Some(file_digest),
                language: self.language,
                limits,
                analyzer_digest: self.analyzer_digest,
            },
            Arc::new(facts),
        )
    }
}

#[test]
fn restored_facts_in_child() {
    let Ok(path) = std::env::var("RIFT_SYNTAX_RESTORE_FIXTURE") else {
        return;
    };
    let metadata = std::fs::metadata(&path).expect("fixture metadata");
    assert!(metadata.len() <= 65_536, "fixture byte bound");
    let captured: CapturedFacts =
        serde_json::from_slice(&std::fs::read(path).expect("fixture bytes")).expect("fixture JSON");
    assert!(captured.symbols.len() <= 16, "fixture declaration bound");
    let syntax = captured.restore();
    crate::test_capture::retain_static(
        SOURCE,
        syntax.identity().source_digest.expect("captured identity"),
    );
    let files = [("src/moved.rs", SOURCE)];
    let restored = analyze_with_library(
        "2.0.0",
        ShippedLanguage::Rust,
        &files,
        SyntaxLimits::default(),
        |_| Some(syntax.clone()),
        Some("src/moved.rs"),
    )
    .expect("restored package");
    let fresh = analyze_with_library(
        "2.0.0",
        ShippedLanguage::Rust,
        &files,
        SyntaxLimits::default(),
        |_| None,
        Some("src/moved.rs"),
    )
    .expect("fresh package");
    assert_eq!(canonical(&restored), canonical(&fresh));
    assert_eq!(restored.syntax_work().provider_calls, 0);
    assert_eq!(restored.syntax_work().reused_files, 1);
    assert!(!restored.publication().declarations.is_empty());
    for declaration in &restored.publication().declarations {
        let identity = rift_protocol::identity::SymbolFqdn::parse(declaration.symbol.as_str())
            .expect("current canonical identity");
        assert!(identity.matches_namespace(&restored.publication().namespace));
        assert_eq!(
            restored.publication().revision.to_string(),
            "rift://revision/cargo/beacon@2.0.0"
        );
        assert!(declaration.unit.0.ends_with("/src/moved.rs"));
    }
}

#[test]
fn facts_restore_in_another_process_with_current_placement() {
    let mut retained = None;
    analyze_with_library(
        "1.0.0",
        ShippedLanguage::Rust,
        &[("src/first.rs", SOURCE)],
        SyntaxLimits::default(),
        |source| {
            let parsed = source.parse().expect("fixture parse");
            retained = Some(parsed.clone());
            Some(parsed)
        },
        Some("src/first.rs"),
    )
    .expect("original package");
    let captured = CapturedFacts::capture(&retained.expect("captured facts"));
    let directory = tempfile::tempdir().expect("fixture directory");
    let path = directory.path().join("syntax.json");
    std::fs::write(&path, serde_json::to_vec(&captured).expect("fixture JSON"))
        .expect("fixture write");
    let mut child = Command::new(std::env::current_exe().expect("test executable"))
        .args([
            "--exact",
            "package_syntax::process_restore::restored_facts_in_child",
            "--nocapture",
        ])
        .env("RIFT_SYNTAX_RESTORE_FIXTURE", path)
        .stdin(Stdio::null())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("restoration child");
    let deadline = Instant::now() + Duration::from_secs(30);
    // At most 3,001 polls: the child receives a 30-second deadline and each pending poll waits 10 ms.
    for _ in 0..=3_000 {
        match child.try_wait() {
            Ok(Some(status)) => {
                assert!(status.success(), "restoration child: {status}");
                return;
            }
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(10)),
            result => {
                let _ = child.kill();
                let _ = child.wait();
                panic!("restoration child did not complete: {result:?}");
            }
        }
    }
    let _ = child.kill();
    let _ = child.wait();
    panic!("restoration child exceeded its poll bound");
}
