//! A slice of the Rust standard library, analyzed from rust-src as the global index would
//! publish it. Real environments read the standard library from the global index; only the
//! docs capture computes this slice, to fill its fake global index.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    process::Command,
};

use rift_analysis::{ExactPackageInput, ExactPackageLimits, PackageAnalyzer, PackageSource};
use rift_core::{ContributionOrigin, ProjectPath, SourceKind, SourceLocation};
use rift_protocol::{
    identity::{SourceAddress, SourceNamespace, SymbolAddress, SymbolNamespace},
    index::{PackagePublication, PackageSymbol, StoredEdge},
    read::{Pagination, RuntimeIdentity, SourceUnitSpan, TextRange},
};
use serde_json::{Value, json};

/// The Rust release whose rust-src lines the docs answers name.
pub(crate) const VERSION: &str = "1.98.1";

/// The files of the slice, relative to rust-src's `library/` folder.
pub(crate) const FILES: [&str; 5] = [
    "std/src/lib.rs",
    "std/src/fs.rs",
    "std/src/path.rs",
    "core/src/lib.rs",
    "core/src/result.rs",
];

/// The crate manifests that name `std` and `core`, read as context only.
const MANIFESTS: [&str; 2] = ["std/Cargo.toml", "core/Cargo.toml"];

/// The grammar kind of an `impl` block, which declares a facet of a type, not the type.
const IMPL_ITEM: &str = "impl_item";

/// The runtime namespace every address of the slice belongs to.
pub(crate) fn namespace() -> SymbolNamespace {
    SymbolNamespace::Runtime {
        runtime: "rust".into(),
    }
}

/// Analyzes the slice under `library`, rust-src's `library/` folder, as the standard library
/// of the Rust `release`.
pub(crate) fn publication(library: &Path, release: &str) -> PackagePublication {
    let namespace = namespace();
    let origin = ContributionOrigin::new(
        Some(SourceLocation::Stdlib {
            runtime: Some(RuntimeIdentity {
                runtime: "rust".into(),
                version: release.into(),
            }),
        }),
        SourceKind::Authored,
    )
    .expect("Rust standard library origin");
    let language = rift_core::ShippedLanguage::Rust.language();
    let read = |names: &[&str]| {
        names
            .iter()
            .map(|name| {
                let text = std::fs::read_to_string(library.join(name))
                    .unwrap_or_else(|error| panic!("rust-src file {name}: {error}"));
                (ProjectPath::new(*name).expect("rust-src path"), text)
            })
            .collect::<Vec<_>>()
    };
    let (files, manifests) = (read(&FILES), read(&MANIFESTS));
    let (files, manifests) = (sources(&files), sources(&manifests));
    let input = ExactPackageInput::new(
        &namespace,
        &language,
        &origin,
        &files,
        ExactPackageLimits::new(64, 64 << 20),
    )
    .expect("Rust standard library input")
    .with_framework_context(&manifests, &[])
    .expect("Rust standard library manifests");
    PackageAnalyzer::analyze(input, 1)
        .expect("Rust standard library analysis")
        .publication()
        .clone()
}

fn sources(read: &[(ProjectPath, String)]) -> Vec<PackageSource<'_>> {
    read.iter()
        .map(|(path, text)| PackageSource::new(path, text))
        .collect()
}

/// Each address's primary declaration: the first that is not an `impl` block, so the struct,
/// enum, function or module item. An address declared only by `impl` blocks keeps its first.
pub(crate) fn primary_declarations(
    publication: &PackagePublication,
) -> BTreeMap<&SymbolAddress, &PackageSymbol> {
    let mut primary = BTreeMap::<&SymbolAddress, &PackageSymbol>::new();
    for declaration in &publication.declarations {
        let item = declaration.syntax_element_kind.as_deref() != Some(IMPL_ITEM);
        primary
            .entry(&declaration.symbol)
            .and_modify(|chosen| {
                if item && chosen.syntax_element_kind.as_deref() == Some(IMPL_ITEM) {
                    *chosen = declaration;
                }
            })
            .or_insert(declaration);
    }
    primary
}

/// `rustc` from the search path. The docs capture runs with a search path that holds no host
/// tool, so the rustup proxy is then found through the Cargo home.
fn rustc_program() -> PathBuf {
    let on_path = std::env::var_os("PATH").is_some_and(|paths| {
        std::env::split_paths(&paths).any(|directory| directory.join("rustc").is_file())
    });
    if on_path {
        return PathBuf::from("rustc");
    }
    let homes = [
        std::env::var_os("CARGO_HOME").map(PathBuf::from),
        std::env::var_os("HOME").map(|home| Path::new(&home).join(".cargo")),
    ];
    homes
        .into_iter()
        .flatten()
        .map(|home| home.join("bin/rustc"))
        .find(|proxy| proxy.is_file())
        .unwrap_or_else(|| PathBuf::from("rustc"))
}

/// rust-src's `library/` folder and the exact release pinned by the docs project.
pub(crate) fn toolchain() -> (PathBuf, String) {
    let project = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/docs-example");
    let install =
        format!("rustup toolchain install {VERSION} --profile minimal --component rust-src");
    let rustc = |arguments: &[&str]| {
        let output = Command::new(rustc_program())
            .args(arguments)
            .current_dir(&project)
            // Cargo sets this for its own toolchain; the docs project owns this pin.
            .env_remove("RUSTUP_TOOLCHAIN")
            .env("RUSTUP_AUTO_INSTALL", "0")
            .output()
            .unwrap_or_else(|error| panic!("rustc {arguments:?}: {error}; run {install}"));
        assert!(
            output.status.success(),
            "rustc {arguments:?} failed in {}: {}; run {install}",
            project.display(),
            String::from_utf8_lossy(&output.stderr).trim(),
        );
        String::from_utf8(output.stdout)
            .expect("rustc prints UTF-8")
            .trim()
            .to_owned()
    };
    let version = rustc(&["--version"]);
    let release = version
        .split_whitespace()
        .nth(1)
        .unwrap_or_else(|| panic!("rustc --version printed {version:?}"))
        .to_owned();
    assert_eq!(
        release, VERSION,
        "rustc --version printed {version:?}; the docs project requires {VERSION}; run {install}"
    );
    let library =
        PathBuf::from(rustc(&["--print", "sysroot"])).join("lib/rustlib/src/rust/library");
    for file in FILES.into_iter().chain(MANIFESTS) {
        assert!(
            library.join(file).is_file(),
            "rust-src file {file} is missing from {}; run {install}",
            library.display()
        );
    }
    (library, release)
}

/// The first lines of a declaration the symbols answer previews.
const PREVIEW_LINES: usize = 3;

/// The computed slice of the standard library and the answers of the global API read from it.
pub(crate) struct Slice {
    publication: PackagePublication,
}

/// The slice of the pinned release, analyzed on first use and shared by every fake of the
/// test executable. Without rust-src this panics with the install command.
pub(crate) fn computed() -> &'static Slice {
    static SLICE: std::sync::OnceLock<Slice> = std::sync::OnceLock::new();
    SLICE.get_or_init(|| {
        let (library, release) = toolchain();
        Slice {
            publication: publication(&library, &release),
        }
    })
}

impl Slice {
    /// Whether `address` names a symbol of `std` or `core`, the crates the slice holds.
    pub(crate) fn names(address: &Value) -> bool {
        address.as_str().is_some_and(|address| {
            ["std", "core"].iter().any(|library| {
                address
                    .strip_prefix("rift://symbol/rust/")
                    .and_then(|path| path.strip_prefix(library))
                    .is_some_and(|rest| rest.is_empty() || rest.starts_with(['/', '#']))
            })
        })
    }

    fn revision(&self) -> Value {
        json!(self.publication.revision)
    }

    fn unit_text(&self, unit: &SourceAddress) -> Option<&str> {
        self.publication
            .units
            .iter()
            .find(|candidate| &candidate.unit == unit)
            .map(|unit| unit.source.as_str())
    }

    /// The address of the bytes a declaration spans, at the slice's release.
    fn declaration_address(&self, declaration: &PackageSymbol) -> SourceAddress {
        self.span_address(&declaration.unit, &declaration.range)
    }

    fn span_address(&self, unit: &SourceAddress, range: &TextRange) -> SourceAddress {
        let span = SourceUnitSpan {
            unit: unit.clone(),
            range: range.clone(),
        };
        rift_protocol::source_bytes::selected_source_address(
            &span,
            &self.publication.revision,
            None,
        )
        .expect("standard library source address")
    }

    /// The one-based line `offset` falls on in `unit`.
    fn line_at(&self, unit: &SourceAddress, offset: u64) -> Option<u64> {
        let text = self.unit_text(unit)?;
        let before = text.get(..usize::try_from(offset).ok()?)?;
        Some(before.bytes().filter(|byte| *byte == b'\n').count() as u64 + 1)
    }

    /// The symbols answer of the slice: each asked address with its primary declaration, its
    /// line, and the documentation or signatures `include` names.
    pub(crate) fn symbols_answer(&self, body: &Value) -> Value {
        let included = |name: &str| {
            body["include"]
                .as_array()
                .is_some_and(|include| include.contains(&json!(name)))
        };
        let asked_release = body["revision"] == self.revision();
        let primary = primary_declarations(&self.publication);
        let symbols = requested(&body["fqdn"])
            .into_iter()
            .map(|asked| {
                let address = asked
                    .as_str()
                    .and_then(|text| SymbolAddress::parse(text).ok());
                let declaration = address
                    .as_ref()
                    .filter(|_| asked_release)
                    .and_then(|address| primary.get(address).copied());
                let candidates: Vec<Value> = declaration
                    .map(|declaration| {
                        vec![self.candidate(
                            declaration,
                            included("documentation"),
                            included("signatures"),
                        )]
                    })
                    .unwrap_or_default();
                let page = body["page"].as_u64().unwrap_or(1);
                let max = body["max_results"].as_u64().unwrap_or(10);
                json!({
                    "fqdn": asked,
                    "candidates": candidates,
                    "pagination": Pagination::new(page, max, candidates.len() as u64),
                })
            })
            .collect::<Vec<_>>();
        json!({"revision": if asked_release { self.revision() } else { body["revision"].clone() }, "symbols": symbols})
    }

    fn candidate(
        &self,
        declaration: &PackageSymbol,
        documentation: bool,
        signatures: bool,
    ) -> Value {
        let object = self
            .publication
            .objects
            .iter()
            .find(|object| object.fqdn.as_ref() == Some(&declaration.symbol))
            .expect("declared symbol object");
        let pick = |indices: &[u64]| -> Vec<usize> {
            indices
                .iter()
                .filter_map(|index| usize::try_from(*index).ok())
                .collect()
        };
        let mut source = json!({
            "uri": self.declaration_address(declaration),
            "language": "rust",
            "origin": declaration.origin,
            "line": declaration.line,
        });
        let text = self
            .unit_text(&declaration.unit)
            .and_then(|unit| {
                unit.get(
                    usize::try_from(declaration.range.start).ok()?
                        ..usize::try_from(declaration.range.end).ok()?,
                )
            })
            .unwrap_or_default();
        source["preview"] = json!(
            text.lines()
                .take(PREVIEW_LINES)
                .collect::<Vec<_>>()
                .join("\n")
        );
        source["lines"] = json!(text.lines().count());
        if documentation {
            let texts: Vec<_> = pick(&declaration.documentation_indices)
                .into_iter()
                .filter_map(|index| object.documentation.get(index))
                .collect();
            if !texts.is_empty() {
                source["documentation"] = json!(texts);
            }
        }
        if signatures {
            let forms: Vec<_> = pick(&declaration.signature_indices)
                .into_iter()
                .filter_map(|index| object.signatures.get(index))
                .collect();
            if !forms.is_empty() {
                source["signatures"] = json!(forms);
            }
        }
        json!({
            "symbol": {
                "fqdn": declaration.symbol,
                "name": object.name,
                "kind": object.kind,
                "kinds": object.kinds,
            },
            "sources": [source],
        })
    }

    /// The edges answer of the slice: for each asked address its primary declaration and the
    /// analyzer's edge records of the asked directions. An edge carries the declaration of its
    /// other end as the target source (outgoing) or its own source (incoming), and the
    /// occurrence.
    pub(crate) fn edges_answer(&self, body: &Value) -> Value {
        let direction = body["direction"].as_str();
        let providers = body.pointer("/include/providers").and_then(Value::as_bool) == Some(true);
        let primary = primary_declarations(&self.publication);
        let symbols = requested(&body["fqdn"])
            .into_iter()
            .map(|asked| {
                let address = asked
                    .as_str()
                    .and_then(|text| SymbolAddress::parse(text).ok());
                let declaration = address
                    .as_ref()
                    .and_then(|address| primary.get(address).copied());
                let candidates: Vec<Value> = declaration
                    .map(|declaration| {
                        let own = self.declaration_address(declaration);
                        let mut edges = Vec::new();
                        if direction != Some("in") {
                            edges.extend(self.edges_of(
                                &primary,
                                declaration,
                                &own,
                                false,
                                providers,
                            ));
                        }
                        if direction != Some("out") {
                            edges.extend(self.edges_of(
                                &primary,
                                declaration,
                                &own,
                                true,
                                providers,
                            ));
                        }
                        vec![json!({"sources": [own], "edges": edges})]
                    })
                    .unwrap_or_default();
                let page = body["page"].as_u64().unwrap_or(1);
                let max = body["max_results"].as_u64().unwrap_or(10);
                json!({
                    "fqdn": asked,
                    "candidates": candidates,
                    "pagination": Pagination::new(page, max, candidates.len() as u64),
                })
            })
            .collect::<Vec<_>>();
        json!({"revision": self.revision(), "symbols": symbols})
    }

    /// The records of `declaration`'s edges in one direction, merged by other end and kind,
    /// each with its occurrences in source order.
    fn edges_of(
        &self,
        primary: &BTreeMap<&SymbolAddress, &PackageSymbol>,
        declaration: &PackageSymbol,
        own: &SourceAddress,
        incoming: bool,
        providers: bool,
    ) -> Vec<Value> {
        let mut merged: Vec<(&StoredEdge, Vec<Value>)> = Vec::new();
        for edge in &self.publication.edges {
            let subject = if incoming { &edge.to } else { &edge.from };
            if subject != &declaration.symbol {
                continue;
            }
            let other = if incoming { &edge.from } else { &edge.to };
            let owner = primary.get(other).copied();
            let entry = self.entry(declaration, edge, owner, incoming.then_some(own));
            match merged.iter_mut().find(|(held, _)| {
                held.kind == edge.kind && held.from == edge.from && held.to == edge.to
            }) {
                Some((_, entries)) => entries.push(entry),
                None => merged.push((edge, vec![entry])),
            }
        }
        merged
            .into_iter()
            .map(|(edge, entries)| {
                let mut record = json!({
                    "from": own,
                    "to": edge.to,
                    "kind": edge.kind,
                    "kinds": edge.kinds,
                    "entries": entries,
                });
                if incoming {
                    let owner = primary.get(&edge.from).copied();
                    record["from"] = json!(
                        owner.map_or_else(|| own.clone(), |owner| self.declaration_address(owner))
                    );
                    record["from_symbol"] = json!(edge.from);
                }
                if providers {
                    record["providers"] = json!([edge.provider]);
                }
                record
            })
            .collect()
    }

    fn entry(
        &self,
        declaration: &PackageSymbol,
        edge: &StoredEdge,
        other: Option<&PackageSymbol>,
        target: Option<&SourceAddress>,
    ) -> Value {
        let mut entry = json!({"derivation": edge.derivation});
        if let Some(occurrence) = &edge.occurrence {
            let home = target.map_or(&declaration.unit, |_| {
                other.map_or(&occurrence.unit, |other| &other.unit)
            });
            if &occurrence.unit == home {
                entry["range"] = json!(occurrence.range);
            } else {
                entry["source"] = json!(self.span_address(&occurrence.unit, &occurrence.range));
            }
            if let Some(line) = self.line_at(&occurrence.unit, occurrence.range.start) {
                entry["line"] = json!(line);
            }
        }
        match target {
            Some(own) => entry["target_source"] = json!(own),
            None => {
                if let Some(other) = other {
                    entry["target_source"] = json!(self.declaration_address(other));
                }
            }
        }
        entry
    }

    /// The bytes of the file or range `body["uri"]` names, when the slice holds its unit.
    pub(crate) fn sources_answer(&self, body: &Value) -> Option<Value> {
        let uri = SourceAddress::parse(body["uri"].as_str()?).ok()?;
        if uri.namespace() != SourceNamespace::Stdlib
            || uri.selector("runtime") != Some("rust")
            || uri.selector("revision") != Some(VERSION)
        {
            return None;
        }
        let unit = self.publication.units.iter().find(|unit| {
            unit.unit.target() == uri.target() && unit.unit.namespace() == uri.namespace()
        })?;
        let (start, end) = match uri.range() {
            Some(range) => (
                usize::try_from(range.start).ok()?,
                usize::try_from(range.end).ok()?,
            ),
            None => (0, unit.source.len()),
        };
        let text = unit.source.get(start..end)?;
        Some(json!({"contents": [{"uri": uri, "mimeType": "text/plain", "text": text}]}))
    }
}

fn requested(selection: &Value) -> Vec<Value> {
    selection
        .as_array()
        .cloned()
        .unwrap_or_else(|| vec![selection.clone()])
}
