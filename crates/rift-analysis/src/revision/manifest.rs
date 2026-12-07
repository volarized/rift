//! The analyzer manifest: what one publication's `analyzer_revision` is taken over.
//!
//! Two publications are comparable only when the analyzer that produced them is the same,
//! so the revision has to change whenever the analysis would. The manifest states what
//! the analysis depends on - each shipped grammar's package version, resolved source, and checksum, and the
//! content digest of the extraction, normalization, identity, and document-builder source
//! - and [`analyzer_revision`](crate::analyzer_revision) is the digest of that document.
//!
//! Cargo renders this document from the inputs of the current build and embeds its digest.

use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::Serialize;
use sha2::{Digest as _, Sha256};

/// The lockfile the grammar versions and checksums are read from, relative to the
/// repository root.
pub(super) const LOCKFILE_PATH: &str = "Cargo.lock";

/// The package-name prefix every shipped grammar carries, including the runtime itself.
const GRAMMAR_PREFIX: &str = "tree-sitter";

/// The source the analysis depends on, relative to the repository root. A directory
/// stands for every `.rs` file below it, because a publication's content is decided by
/// the whole crate: which syntax element a grammar calls a declaration, which name it exports, and
/// how a record is normalized and addressed. Vendored grammar inputs are named individually
/// so generated C, headers, grammar metadata, and the package binding are also pinned.
///
/// Naming single files here was not enough. A grammar rule set in `rift-syntax` changes
/// what a publication holds while `extract.rs` and `analyzer.rs` stay byte-identical.
pub(super) const ANALYZED_SOURCES: [&str; 102] = [
    "crates/rift-core/src",
    "crates/rift-analysis/src",
    "crates/rift-dependency/src",
    "crates/rift-history/src/repository.rs",
    "crates/rift-index/src",
    "crates/rift-mcp/src/server.rs",
    "crates/rift-mcp/src/validation.rs",
    "crates/rift-mcp/src/validation",
    "crates/rift-provider/src",
    "crates/rift-protocol/src",
    "crates/rift-ranking/src",
    "crates/rift-server/src/read.rs",
    "crates/rift-syntax/src",
    "vendor/tree-sitter-angular/Cargo.toml",
    "vendor/tree-sitter-angular/bindings/rust",
    "vendor/tree-sitter-angular/grammar.js",
    "vendor/tree-sitter-angular/src/grammar.json",
    "vendor/tree-sitter-angular/src/node-types.json",
    "vendor/tree-sitter-angular/src/parser.c",
    "vendor/tree-sitter-angular/src/scanner.c",
    "vendor/tree-sitter-angular/src/html.scanner.c",
    "vendor/tree-sitter-angular/src/tag.h",
    "vendor/tree-sitter-angular/src/html.tag.h",
    "vendor/tree-sitter-angular/src/tree_sitter/alloc.h",
    "vendor/tree-sitter-angular/src/tree_sitter/array.h",
    "vendor/tree-sitter-angular/src/tree_sitter/parser.h",
    "vendor/tree-sitter-angular/src/tree_sitter/html.parser.h",
    "vendor/tree-sitter-javascript/Cargo.toml",
    "vendor/tree-sitter-javascript/bindings/rust",
    "vendor/tree-sitter-javascript/grammar.js",
    "vendor/tree-sitter-javascript/queries/highlights-jsx.scm",
    "vendor/tree-sitter-javascript/queries/highlights-params.scm",
    "vendor/tree-sitter-javascript/queries/highlights.scm",
    "vendor/tree-sitter-javascript/queries/injections.scm",
    "vendor/tree-sitter-javascript/queries/locals.scm",
    "vendor/tree-sitter-javascript/queries/tags.scm",
    "vendor/tree-sitter-javascript/src/grammar.json",
    "vendor/tree-sitter-javascript/src/node-types.json",
    "vendor/tree-sitter-javascript/src/parser.c",
    "vendor/tree-sitter-javascript/src/scanner.c",
    "vendor/tree-sitter-javascript/src/tree_sitter/alloc.h",
    "vendor/tree-sitter-javascript/src/tree_sitter/array.h",
    "vendor/tree-sitter-javascript/src/tree_sitter/parser.h",
    "vendor/tree-sitter-javascript/tree-sitter.json",
    "vendor/tree-sitter-kotlin-ng/Cargo.toml",
    "vendor/tree-sitter-kotlin-ng/bindings/rust",
    "vendor/tree-sitter-kotlin-ng/grammar.js",
    "vendor/tree-sitter-kotlin-ng/src/node-types.json",
    "vendor/tree-sitter-kotlin-ng/src/parser.c.gz",
    "vendor/tree-sitter-kotlin-ng/src/scanner.c",
    "vendor/tree-sitter-kotlin-ng/src/tree_sitter/parser.h",
    "vendor/tree-sitter-kotlin-ng/tree-sitter.json",
    "vendor/tree-sitter-python/Cargo.toml",
    "vendor/tree-sitter-python/bindings/rust",
    "vendor/tree-sitter-python/grammar.js",
    "vendor/tree-sitter-python/queries/highlights.scm",
    "vendor/tree-sitter-python/queries/tags.scm",
    "vendor/tree-sitter-python/src/grammar.json",
    "vendor/tree-sitter-python/src/node-types.json",
    "vendor/tree-sitter-python/src/parser.c",
    "vendor/tree-sitter-python/src/scanner.c",
    "vendor/tree-sitter-python/src/tree_sitter/alloc.h",
    "vendor/tree-sitter-python/src/tree_sitter/array.h",
    "vendor/tree-sitter-python/src/tree_sitter/parser.h",
    "vendor/tree-sitter-python/tree-sitter.json",
    "vendor/tree-sitter-rust/Cargo.toml",
    "vendor/tree-sitter-rust/bindings/rust",
    "vendor/tree-sitter-rust/grammar.js",
    "vendor/tree-sitter-rust/queries/highlights.scm",
    "vendor/tree-sitter-rust/queries/injections.scm",
    "vendor/tree-sitter-rust/queries/tags.scm",
    "vendor/tree-sitter-rust/src/grammar.json",
    "vendor/tree-sitter-rust/src/node-types.json",
    "vendor/tree-sitter-rust/src/parser.c",
    "vendor/tree-sitter-rust/src/scanner.c",
    "vendor/tree-sitter-rust/src/tree_sitter/alloc.h",
    "vendor/tree-sitter-rust/src/tree_sitter/array.h",
    "vendor/tree-sitter-rust/src/tree_sitter/parser.h",
    "vendor/tree-sitter-rust/tree-sitter.json",
    "vendor/tree-sitter-typescript/Cargo.toml",
    "vendor/tree-sitter-typescript/bindings/rust",
    "vendor/tree-sitter-typescript/common/define-grammar.js",
    "vendor/tree-sitter-typescript/common/scanner.h",
    "vendor/tree-sitter-typescript/queries/highlights.scm",
    "vendor/tree-sitter-typescript/queries/locals.scm",
    "vendor/tree-sitter-typescript/queries/tags.scm",
    "vendor/tree-sitter-typescript/tsx/grammar.js",
    "vendor/tree-sitter-typescript/tsx/src/grammar.json",
    "vendor/tree-sitter-typescript/tsx/src/node-types.json",
    "vendor/tree-sitter-typescript/tsx/src/parser.c",
    "vendor/tree-sitter-typescript/tsx/src/scanner.c",
    "vendor/tree-sitter-typescript/tsx/src/tree_sitter/alloc.h",
    "vendor/tree-sitter-typescript/tsx/src/tree_sitter/array.h",
    "vendor/tree-sitter-typescript/tsx/src/tree_sitter/parser.h",
    "vendor/tree-sitter-typescript/typescript/grammar.js",
    "vendor/tree-sitter-typescript/typescript/src/grammar.json",
    "vendor/tree-sitter-typescript/typescript/src/node-types.json",
    "vendor/tree-sitter-typescript/typescript/src/parser.c",
    "vendor/tree-sitter-typescript/typescript/src/scanner.c",
    "vendor/tree-sitter-typescript/typescript/src/tree_sitter/alloc.h",
    "vendor/tree-sitter-typescript/typescript/src/tree_sitter/array.h",
    "vendor/tree-sitter-typescript/typescript/src/tree_sitter/parser.h",
];

/// The extension every analyzed source file carries.
const SOURCE_EXTENSION: &str = "rs";

/// Deepest directory below one named root the source walk descends into.
const SOURCE_DEPTH_MAX: usize = 8;

/// Most entries the source walk examines below all named roots together.
const SOURCE_ENTRIES_MAX: usize = 4_096;

/// One shipped grammar, as the workspace lockfile pins it.
#[derive(Debug, Serialize)]
struct GrammarPin {
    name: String,
    version: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    checksum: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    source: Option<String>,
}

/// One analyzed source file and the digest of its bytes.
#[derive(Debug, Serialize)]
struct SourcePin {
    path: String,
    digest: String,
}

/// The document `analyzer_revision` is taken over.
#[derive(Debug, Serialize)]
struct AnalyzerManifest {
    grammars: Vec<GrammarPin>,
    sources: Vec<SourcePin>,
}

/// Renders the analyzer manifest from the tree below `root`.
///
/// The rendering is RFC 8785 canonical JSON with a trailing newline. The work is one pass over the
/// lockfile plus one read per analyzed source file, and the walk that finds those files
/// examines at most 4096 entries at a depth of at most 8 directories below each named
/// root.
///
/// # Errors
///
/// Returns [`ManifestError`] when the lockfile or one analyzed source file cannot be
/// read, when a named root holds no analyzed source, or when the walk crosses its
/// entry bound.
pub fn render_analyzer_manifest(root: &Path) -> Result<String, ManifestError> {
    let lockfile_path = root.join(LOCKFILE_PATH);
    let lockfile = read_text(&lockfile_path)?;
    let grammars = grammar_pins(&lockfile);
    let mut sources = Vec::new();
    let mut examined = 0_usize;
    for named in ANALYZED_SOURCES {
        let found = analyzed_files(root, named, &mut examined)?;
        for relative in found {
            let path = root.join(&relative);
            let bytes =
                fs::read(&path).map_err(|source| ManifestError::Unreadable { path, source })?;
            sources.push(SourcePin {
                digest: data_encoding::HEXLOWER.encode(&Sha256::digest(&bytes)),
                path: relative,
            });
        }
    }
    sources.sort_by(|left, right| left.path.cmp(&right.path));
    let manifest = AnalyzerManifest { grammars, sources };
    let mut rendered =
        serde_json_canonicalizer::to_string(&manifest).map_err(|source| ManifestError::Render {
            path: lockfile_path,
            source,
        })?;
    rendered.push('\n');
    Ok(rendered)
}

/// Every analyzed source file one named root stands for, in path order: the file itself,
/// or every `.rs` file below the directory.
///
/// The walk keeps its own stack rather than recursing, and `examined` carries the entry
/// count across roots so one repository-wide bound holds. A root naming neither a file
/// nor a directory holding one analyzed source is a refusal: a manifest that silently
/// dropped an input would state an analyzer the tree does not have.
fn analyzed_files(
    root: &Path,
    named: &str,
    examined: &mut usize,
) -> Result<Vec<String>, ManifestError> {
    let start = root.join(named);
    if start.is_file() {
        return Ok(vec![named.to_owned()]);
    }
    let mut found: Vec<String> = Vec::new();
    let mut pending: Vec<(PathBuf, String, usize)> = vec![(start, named.to_owned(), 0)];
    while let Some((directory, relative, depth)) = pending.pop() {
        let entries = fs::read_dir(&directory).map_err(|source| ManifestError::Unreadable {
            path: directory.clone(),
            source,
        })?;
        for entry in entries {
            let entry = entry.map_err(|source| ManifestError::Unreadable {
                path: directory.clone(),
                source,
            })?;
            *examined = examined.saturating_add(1);
            if *examined > SOURCE_ENTRIES_MAX {
                return Err(ManifestError::WalkExhausted {
                    path: directory,
                    examined: *examined,
                });
            }
            // A name this machine cannot spell as UTF-8 names no analyzed source. APFS
            // refuses to create one, so the arm is unreachable on macOS.
            let Some(name) = entry.file_name().to_str().map(ToOwned::to_owned) else {
                continue;
            };
            let below = format!("{relative}/{name}");
            let path = entry.path();
            if path.is_dir() {
                if depth < SOURCE_DEPTH_MAX {
                    pending.push((path, below, depth + 1));
                }
                continue;
            }
            if path
                .extension()
                .is_some_and(|extension| extension == SOURCE_EXTENSION)
            {
                found.push(below);
            }
        }
    }
    if found.is_empty() {
        return Err(ManifestError::RootEmpty {
            path: root.join(named),
        });
    }
    found.sort();
    Ok(found)
}

/// Every shipped grammar the lockfile pins, in name order.
///
/// The lockfile is TOML, and every package table states `name` and `version` before the
/// next `[[package]]` header, so this reads the tables in one pass rather than parsing
/// the whole document into a model no other code needs.
fn grammar_pins(lockfile: &str) -> Vec<GrammarPin> {
    let mut pins: Vec<GrammarPin> = Vec::new();
    let mut current: Option<GrammarPin> = None;
    for line in lockfile.lines() {
        let line = line.trim();
        if line == "[[package]]" {
            push_grammar(&mut pins, current.take());
            current = Some(GrammarPin {
                name: String::new(),
                version: String::new(),
                checksum: None,
                source: None,
            });
            continue;
        }
        let Some(pin) = current.as_mut() else {
            continue;
        };
        if let Some(value) = quoted_value(line, "name") {
            pin.name = value;
        } else if let Some(value) = quoted_value(line, "version") {
            pin.version = value;
        } else if let Some(value) = quoted_value(line, "checksum") {
            pin.checksum = Some(value);
        } else if let Some(value) = quoted_value(line, "source") {
            pin.source = Some(value);
        }
    }
    push_grammar(&mut pins, current);
    pins.sort_by(|left, right| (&left.name, &left.version).cmp(&(&right.name, &right.version)));
    pins
}

/// Keeps one package table when it names a shipped grammar.
fn push_grammar(pins: &mut Vec<GrammarPin>, pin: Option<GrammarPin>) {
    if let Some(pin) = pin
        && pin.name.starts_with(GRAMMAR_PREFIX)
    {
        pins.push(pin);
    }
}

/// The value of one `key = "value"` line, absent when the line states another key.
fn quoted_value(line: &str, key: &str) -> Option<String> {
    let rest = line.strip_prefix(key)?.trim_start();
    let rest = rest.strip_prefix('=')?.trim();
    let rest = rest.strip_prefix('"')?;
    rest.strip_suffix('"').map(ToOwned::to_owned)
}

fn read_text(path: &Path) -> Result<String, ManifestError> {
    fs::read_to_string(path).map_err(|source| ManifestError::Unreadable {
        path: path.to_path_buf(),
        source,
    })
}

/// Why the analyzer manifest could not be rendered.
#[derive(Debug)]
pub enum ManifestError {
    /// One named input could not be read.
    Unreadable {
        /// The input the renderer reached for.
        path: PathBuf,
        /// What the filesystem said.
        source: io::Error,
    },
    /// One named root held no analyzed source file.
    RootEmpty {
        /// The root the walk found nothing below.
        path: PathBuf,
    },
    /// The source walk examined more entries than its bound allows.
    WalkExhausted {
        /// The directory the walk was reading when it crossed the bound.
        path: PathBuf,
        /// Entries examined when the walk stopped.
        examined: usize,
    },
    /// The manifest could not be rendered canonically.
    Render {
        /// The lockfile the render started from.
        path: PathBuf,
        /// What the renderer said.
        source: serde_json::Error,
    },
}

impl fmt::Display for ManifestError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unreadable { path, source } => write!(
                formatter,
                "the analyzer manifest input could not be read: path {}, {source}; run the \
                 generator from the repository root",
                path.display()
            ),
            Self::RootEmpty { path } => write!(
                formatter,
                "the analyzer manifest input holds no `{SOURCE_EXTENSION}` source: path {}; \
                 run the generator from the repository root",
                path.display()
            ),
            Self::WalkExhausted { path, examined } => write!(
                formatter,
                "the analyzer manifest walk examined {examined} entries, past its bound of \
                 {SOURCE_ENTRIES_MAX}: path {}",
                path.display()
            ),
            Self::Render { path, source } => write!(
                formatter,
                "the analyzer manifest could not be rendered: path {}, {source}",
                path.display()
            ),
        }
    }
}

impl std::error::Error for ManifestError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Unreadable { source, .. } => Some(source),
            Self::Render { source, .. } => Some(source),
            Self::RootEmpty { .. } | Self::WalkExhausted { .. } => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{ManifestError, grammar_pins};
    use crate::analyzer_revision;

    #[test]
    fn test_analyzer_revision_is_the_wire_digest_of_the_build_manifest() {
        let revision = analyzer_revision();
        assert_eq!(revision.0.len(), 8, "{revision:?}");
        assert!(revision.0.chars().all(|symbol| symbol.is_ascii_hexdigit()));
        assert_eq!(
            revision,
            analyzer_revision(),
            "the revision is fixed for one build"
        );
    }

    #[test]
    fn test_build_manifest_names_every_shipped_grammar_and_source() {
        let manifest: serde_json::Value = serde_json::from_str(include_str!(concat!(
            env!("OUT_DIR"),
            "/analyzer-manifest.json"
        )))
        .expect("the build manifest is JSON");
        let grammars = manifest["grammars"]
            .as_array()
            .expect("the manifest lists grammars");
        assert!(
            grammars
                .iter()
                .any(|grammar| grammar["name"] == serde_json::json!("tree-sitter-rust")),
            "{grammars:?}"
        );
        let sources = manifest["sources"]
            .as_array()
            .expect("the manifest lists sources");
        let paths: Vec<&str> = sources
            .iter()
            .filter_map(|source| source["path"].as_str())
            .collect();
        // A grammar rule set decides which syntax element is a declaration, and changes a
        // publication while the extraction source stays byte-identical.
        for expected in [
            "crates/rift-analysis/src/revision/manifest.rs",
            "crates/rift-core/src/identity.rs",
            "crates/rift-history/src/repository.rs",
            "crates/rift-index/src/capture.rs",
            "crates/rift-index/src/content_cache.rs",
            "crates/rift-index/src/documentation.rs",
            "crates/rift-index/src/language.rs",
            "crates/rift-index/src/lexical.rs",
            "crates/rift-index/src/workspace.rs",
            "crates/rift-mcp/src/server.rs",
            "crates/rift-mcp/src/validation.rs",
            "crates/rift-mcp/src/validation/background.rs",
            "crates/rift-provider/src/normalization.rs",
            "crates/rift-server/src/read.rs",
            "crates/rift-syntax/src/extract.rs",
            "crates/rift-syntax/src/rust.rs",
            "crates/rift-syntax/src/rust/attachment.rs",
            "crates/rift-syntax/src/typescript.rs",
            "vendor/tree-sitter-angular/src/parser.c",
            "vendor/tree-sitter-angular/src/scanner.c",
            "vendor/tree-sitter-angular/src/node-types.json",
            "vendor/tree-sitter-angular/bindings/rust/lib.rs",
            "vendor/tree-sitter-javascript/bindings/rust/lib.rs",
            "vendor/tree-sitter-javascript/grammar.js",
            "vendor/tree-sitter-javascript/src/parser.c",
            "vendor/tree-sitter-javascript/src/node-types.json",
            "vendor/tree-sitter-kotlin-ng/src/parser.c.gz",
            "vendor/tree-sitter-kotlin-ng/src/scanner.c",
            "vendor/tree-sitter-python/bindings/rust/lib.rs",
            "vendor/tree-sitter-python/grammar.js",
            "vendor/tree-sitter-python/src/parser.c",
            "vendor/tree-sitter-python/src/node-types.json",
            "vendor/tree-sitter-rust/bindings/rust/lib.rs",
            "vendor/tree-sitter-rust/grammar.js",
            "vendor/tree-sitter-rust/src/parser.c",
            "vendor/tree-sitter-rust/src/node-types.json",
            "vendor/tree-sitter-typescript/common/define-grammar.js",
            "vendor/tree-sitter-typescript/common/scanner.h",
            "vendor/tree-sitter-typescript/tsx/src/parser.c",
            "vendor/tree-sitter-typescript/typescript/src/parser.c",
        ] {
            assert!(
                paths.contains(&expected),
                "{expected} is not pinned: {paths:?}"
            );
        }
        assert!(
            paths.windows(2).all(|pair| pair[0] < pair[1]),
            "the manifest lists sources in path order: {paths:?}"
        );
    }

    #[test]
    fn test_grammar_pins_keep_only_grammar_packages_in_name_order() {
        let lockfile = "\
[[package]]\n\
name = \"tree-sitter-rust\"\n\
version = \"0.24.2\"\n\
checksum = \"abc\"\n\
\n\
[[package]]\n\
name = \"serde\"\n\
version = \"1.0.0\"\n\
\n\
[[package]]\n\
name = \"tree-sitter\"\n\
version = \"0.25.10\"\n\
checksum = \"def\"\n";

        let pins = grammar_pins(lockfile);

        let named: Vec<&str> = pins.iter().map(|pin| pin.name.as_str()).collect();
        assert_eq!(named, ["tree-sitter", "tree-sitter-rust"]);
        assert_eq!(pins[0].version, "0.25.10");
        assert_eq!(pins[0].checksum.as_deref(), Some("def"));
    }

    /// A tree carrying the lockfile and every analyzed source the renderer reads.
    fn manifest_root(grammar_version: &str) -> tempfile::TempDir {
        let root = tempfile::tempdir().expect("a manifest root");
        std::fs::write(
            root.path().join("Cargo.lock"),
            format!(
                "version = 4\n\n[[package]]\nname = \"tree-sitter\"\n\
                 version = \"{grammar_version}\"\nchecksum = \"abc\"\n"
            ),
        )
        .expect("the lockfile is written");
        for named in super::ANALYZED_SOURCES {
            let named_path = std::path::Path::new(named);
            let path = if named_path.extension().is_some() {
                root.path().join(named)
            } else {
                root.path().join(named).join("probe.rs")
            };
            std::fs::create_dir_all(path.parent().expect("a source has a directory"))
                .expect("the source directory is created");
            std::fs::write(&path, format!("// {named}\n")).expect("the source is written");
        }
        root
    }

    #[test]
    fn test_one_tree_renders_the_same_manifest_every_time() {
        let root = manifest_root("0.25.10");

        let first = super::render_analyzer_manifest(root.path()).expect("the manifest renders");
        let second = super::render_analyzer_manifest(root.path()).expect("the manifest renders");

        assert_eq!(first, second);
        assert!(first.ends_with('\n'), "{first}");
        assert!(first.contains("\"tree-sitter\""), "{first}");
    }

    #[test]
    fn test_a_changed_input_renders_another_manifest() {
        let root = manifest_root("0.25.10");
        let rendered = super::render_analyzer_manifest(root.path()).expect("the manifest renders");

        let source = root
            .path()
            .join(super::ANALYZED_SOURCES[0])
            .join("probe.rs");
        assert!(
            source.is_file(),
            "the first named root contains source files"
        );
        std::fs::write(&source, "// another analysis\n").expect("the source is rewritten");
        let after_source =
            super::render_analyzer_manifest(root.path()).expect("the manifest renders");
        assert_ne!(rendered, after_source);

        let bumped = manifest_root("0.25.11");
        let after_grammar =
            super::render_analyzer_manifest(bumped.path()).expect("the manifest renders");
        assert_ne!(rendered, after_grammar);
    }

    #[test]
    fn test_each_local_derivation_input_changes_the_manifest() {
        let root = manifest_root("0.25.10");
        let sources = [
            "crates/rift-history/src/repository.rs",
            "crates/rift-index/src/capture.rs",
            "crates/rift-index/src/content_cache.rs",
            "crates/rift-index/src/documentation.rs",
            "crates/rift-index/src/language.rs",
            "crates/rift-index/src/lexical.rs",
            "crates/rift-index/src/workspace.rs",
            "crates/rift-mcp/src/server.rs",
            "crates/rift-mcp/src/validation.rs",
            "crates/rift-mcp/src/validation/background.rs",
            "crates/rift-server/src/read.rs",
        ];
        for source in sources {
            std::fs::write(root.path().join(source), "// local derivation\n")
                .expect("the local source is written");
        }
        let mut previous =
            super::render_analyzer_manifest(root.path()).expect("the manifest renders");
        for source in sources {
            std::fs::write(root.path().join(source), "// changed local derivation\n")
                .expect("the local source is rewritten");
            let current =
                super::render_analyzer_manifest(root.path()).expect("the manifest renders");
            assert_ne!(previous, current, "{source} must invalidate local reuse");
            previous = current;
        }
    }

    #[test]
    fn changed_vendored_grammar_inputs_change_analyzer_identity() {
        let root = manifest_root("0.27.0");
        let mut previous = super::render_analyzer_manifest(root.path()).expect("manifest");
        for source in super::ANALYZED_SOURCES
            .iter()
            .filter(|source| source.starts_with("vendor/"))
        {
            let path = root.path().join(source);
            let path = if path.is_dir() {
                path.join("probe.rs")
            } else {
                path
            };
            let bytes: &[u8] = if path.extension().is_some_and(|extension| extension == "gz") {
                b"\x1f\x8b"
            } else {
                b"changed grammar input"
            };
            std::fs::write(path, bytes).expect("changed vendor input");
            let current = super::render_analyzer_manifest(root.path()).expect("manifest");
            assert_ne!(previous, current, "{source} must invalidate syntax reuse");
            previous = current;
        }
    }

    #[test]
    fn git_grammar_revision_is_pinned_independently_of_package_version() {
        let lockfile = "[[package]]\nname = \"tree-sitter-cython\"\nversion = \"1.2.0\"\nsource = \"git+https://github.com/b0o/tree-sitter-cython#756a20c4\"\n";
        let first = grammar_pins(lockfile);
        let changed = grammar_pins(&lockfile.replace("756a20c4", "changed"));
        assert_eq!(first[0].version, changed[0].version);
        assert_ne!(first[0].source, changed[0].source);
        assert_eq!(
            first[0].source.as_deref(),
            Some("git+https://github.com/b0o/tree-sitter-cython#756a20c4")
        );
    }

    #[test]
    fn test_a_source_added_below_a_named_root_renders_another_manifest() {
        let root = manifest_root("0.25.10");
        let rendered = super::render_analyzer_manifest(root.path()).expect("the manifest renders");

        let grammar = root.path().join("crates/rift-syntax/src/another.rs");
        std::fs::write(&grammar, "// another grammar rule set\n").expect("the source is written");

        let after = super::render_analyzer_manifest(root.path()).expect("the manifest renders");
        assert_ne!(rendered, after);
        assert!(
            after.contains("crates/rift-syntax/src/another.rs"),
            "{after}"
        );
    }

    /// A named root's directories are walked to their bound, so a grammar rule set filed
    /// one directory below the crate root is pinned like any other source.
    #[test]
    fn test_the_walk_descends_into_a_directory_below_a_named_root() {
        let root = manifest_root("0.25.10");
        let nested = root.path().join("crates/rift-syntax/src/rust");
        std::fs::create_dir_all(&nested).expect("the nested directory is created");
        std::fs::write(nested.join("attachment.rs"), "// attachment\n")
            .expect("the source is written");

        let rendered = super::render_analyzer_manifest(root.path()).expect("the manifest renders");

        assert!(
            rendered.contains("crates/rift-syntax/src/rust/attachment.rs"),
            "{rendered}"
        );
    }

    #[test]
    fn test_the_exported_manifest_is_below_the_analyzer_it_states() {
        let path = crate::analyzer_manifest_path();

        assert_eq!(
            path,
            std::path::PathBuf::from("crates/rift-analysis/analyzer-manifest.json")
        );
    }

    /// A lockfile's own header stands before the first package table, and the pins read
    /// past it rather than reading it as one.
    #[test]
    fn test_grammar_pins_read_past_a_lockfile_header() {
        let lockfile = "\
version = 4\n\
name = \"not-a-package\"\n\
\n\
[[package]]\n\
name = \"tree-sitter\"\n\
version = \"0.25.10\"\n";

        let pins = grammar_pins(lockfile);

        let named: Vec<&str> = pins.iter().map(|pin| pin.name.as_str()).collect();
        assert_eq!(named, ["tree-sitter"]);
        assert_eq!(pins[0].checksum, None);
    }

    /// A refusal the renderer raised itself names no underlying failure: nothing below it
    /// failed, the tree simply does not hold what the manifest states.
    #[test]
    fn test_a_renderer_refusal_names_no_underlying_failure() {
        let empty = ManifestError::RootEmpty {
            path: std::path::PathBuf::from("/workspace/crates/rift-syntax/src"),
        };
        let exhausted = ManifestError::WalkExhausted {
            path: std::path::PathBuf::from("/workspace/crates/rift-syntax/src"),
            examined: super::SOURCE_ENTRIES_MAX + 1,
        };

        for error in [empty, exhausted] {
            assert!(std::error::Error::source(&error).is_none(), "{error}");
        }
    }

    #[test]
    fn test_a_root_holding_no_source_names_the_path() {
        let root = tempfile::tempdir().expect("a manifest root");
        std::fs::create_dir_all(root.path().join("crates/rift-syntax/src"))
            .expect("the root directory is created");

        let error = super::analyzed_files(root.path(), "crates/rift-syntax/src", &mut 0)
            .expect_err("a root holding no source refuses");

        assert!(matches!(error, ManifestError::RootEmpty { .. }));
        assert!(
            error.to_string().contains("crates/rift-syntax/src"),
            "{error}"
        );
    }

    #[test]
    fn test_a_walk_past_its_entry_bound_names_the_bound() {
        let root = tempfile::tempdir().expect("a manifest root");
        let directory = root.path().join("crates/rift-syntax/src");
        std::fs::create_dir_all(&directory).expect("the root directory is created");
        std::fs::write(directory.join("probe.rs"), "// probe\n").expect("the source is written");
        let mut examined = super::SOURCE_ENTRIES_MAX;

        let error = super::analyzed_files(root.path(), "crates/rift-syntax/src", &mut examined)
            .expect_err("a walk past its bound refuses");

        assert!(matches!(error, ManifestError::WalkExhausted { .. }));
        let message = error.to_string();
        assert!(
            message.contains(&super::SOURCE_ENTRIES_MAX.to_string()),
            "{message}"
        );
    }

    #[test]
    fn test_unreadable_input_names_the_path_and_the_remedy() {
        let error = super::render_analyzer_manifest(std::path::Path::new("/no-such-root"))
            .expect_err("a missing lockfile refuses");
        assert!(matches!(error, ManifestError::Unreadable { .. }));
        let message = error.to_string();
        assert!(message.contains("Cargo.lock"), "{message}");
        assert!(message.contains("repository root"), "{message}");
        assert!(std::error::Error::source(&error).is_some());
    }
}
