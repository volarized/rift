//! What a context read takes from one of its input files.
//!
//! An [`InputReading`] holds the values the readers of a manifest, a lockfile, a registry
//! setting or a build file take from it, and nothing else. Two texts that differ in a
//! comment, in the order of their keys, or in a key no reader takes have equal readings, so a
//! context read from the one answers for the other. The values are the ones each reader parses,
//! by the reader's own types: a key a reader starts to take is part of the reading at once.

use std::collections::BTreeMap;
use std::sync::Arc;

use rift_protocol::dependencies::DependenciesCollectionConfiguration;
use rift_protocol::read::ProjectPath;

use crate::bun::{BUN_LOCK_FILE_NAME, BunLock};
use crate::cargo::{CARGO_LOCK_FILE_NAME, CARGO_MANIFEST_FILE_NAME};
use crate::jvm::{JvmDeclarations, VERSION_FILES, version_file_bytes_max};
use crate::manifest::{StaticFileFailure, file_name, manifest_directory};
use crate::node::{BUNFIG, NPMRC, PACKAGE_MANIFEST_FILE_NAME, PackageManifest, RegistryConfig};
use crate::npm::PACKAGE_LOCK_FILE_NAME;
use crate::stdlib::{NodeSettings, Pin, requires_python};
use crate::uv::{UV_LOCK_FILE_NAME, UV_MANIFEST_FILE_NAME};

/// The readings of the files a context was read from, by path.
pub(crate) type InputReadings = BTreeMap<ProjectPath, Arc<InputReading>>;

/// The values a context read takes from one input file.
///
/// A version pin such as `rust-toolchain.toml` or `.tool-versions` has no reading: the
/// toolchain managers a version probe runs under read the whole file, so any edit to one can
/// move a probe's answer.
#[derive(Debug, PartialEq)]
pub struct InputReading(Values);

/// The document a reader parsed, or the failure the context reports in its place.
type Parsed<Document> = Result<Document, String>;

/// The values by the format they were read from. The version a root manifest states for the
/// standard library stands beside its document; elsewhere no reader takes it.
#[derive(Debug, PartialEq)]
enum Values {
    /// No file stands at the path.
    Absent,
    CargoManifest(Parsed<crate::cargo::Manifest>, Option<String>),
    CargoLock(Parsed<crate::cargo::Lockfile>),
    PythonProject(Parsed<crate::uv::Manifest>, Option<Pin>),
    UvLock(Parsed<crate::uv::Lockfile>),
    Package(Parsed<PackageManifest>, Option<NodeSettings>),
    PackageLock(Parsed<crate::npm::Lockfile>),
    BunLock(Parsed<BunLock>),
    Registries(RegistryConfig),
    VersionFile(JvmDeclarations),
}

/// The version the nearest Cargo package selects when its lockfile pins several releases.
pub(crate) fn cargo_pin<'a>(
    readings: &'a InputReadings,
    caller: &str,
    name: &str,
) -> Option<&'a str> {
    let mut package = None;
    let mut path = ProjectPath(caller.to_owned());
    loop {
        let beside = |file| {
            readings
                .get(&crate::manifest::file_beside(&path, file))
                .map(|read| &read.0)
        };
        if package.is_none()
            && let Some(Values::CargoManifest(manifest, _)) = beside(CARGO_MANIFEST_FILE_NAME)
        {
            package = Some(manifest.as_ref().ok()?.package_name()?);
        }
        if let Some(Values::CargoLock(lock)) = beside(CARGO_LOCK_FILE_NAME) {
            let versions = lock.as_ref().ok()?.pins.get(package?)?.get(name)?;
            return versions
                .first()
                .filter(|_| versions.len() == 1)
                .map(String::as_str);
        }
        let parent = path.0.rfind('/')?;
        path.0.truncate(parent);
    }
}

impl InputReading {
    /// The reading of a path no file stands at. A JVM version file reads as an empty one, as
    /// its reader takes it.
    pub(crate) fn absent(path: &ProjectPath) -> Self {
        if is_version_file(path) {
            Self::version_file(file_name(path), "")
        } else {
            Self(Values::Absent)
        }
    }

    /// What `bytes`, the content of the input at `path`, state to a context read under
    /// `collection`. `None` for a file whose readers take the whole of it.
    pub(crate) fn of(
        path: &ProjectPath,
        bytes: &[u8],
        collection: DependenciesCollectionConfiguration,
    ) -> Option<Self> {
        let within = u64::try_from(bytes.len())
            .is_ok_and(|length| length <= collection.project_size.bytes());
        // The standard library versions are read from the root manifests alone, and within a
        // bound of their own.
        let version_text = (manifest_directory(path).is_empty() && within)
            .then(|| std::str::from_utf8(bytes).ok())
            .flatten();
        let values = match file_name(path) {
            CARGO_MANIFEST_FILE_NAME => Values::CargoManifest(
                parsed(crate::cargo::parse_manifest(bytes)),
                version_text.and_then(crate::cargo::rust_version_minimum),
            ),
            CARGO_LOCK_FILE_NAME => Values::CargoLock(parsed(crate::cargo::parse_lockfile(bytes))),
            UV_MANIFEST_FILE_NAME => Values::PythonProject(
                parsed(crate::uv::parse_manifest(bytes)),
                version_text.and_then(requires_python),
            ),
            UV_LOCK_FILE_NAME => Values::UvLock(parsed(crate::uv::parse_lockfile(bytes))),
            PACKAGE_MANIFEST_FILE_NAME => Values::Package(
                parsed(crate::node::parse_package_manifest(bytes)),
                version_text.map(NodeSettings::of),
            ),
            PACKAGE_LOCK_FILE_NAME => {
                Values::PackageLock(parsed(crate::npm::parse_lockfile(bytes)))
            }
            BUN_LOCK_FILE_NAME => Values::BunLock(parsed(crate::bun::parse_lockfile(bytes))),
            name @ (NPMRC | BUNFIG) => Values::Registries(RegistryConfig::stated(name, bytes)),
            name if is_version_file(path) => {
                let text = std::str::from_utf8(bytes).unwrap_or_default();
                return Some(Self::version_file(name, text));
            }
            _ => return None,
        };
        Some(Self(values))
    }

    /// The Java and Kotlin versions `text`, the content of the root file `file`, declares.
    pub(crate) fn version_file(file: &str, text: &str) -> Self {
        Self(Values::VersionFile(JvmDeclarations::of(file, text)))
    }
}

/// Most bytes the input at `path` is read within, the bound its reader takes.
pub(crate) fn bytes_max(
    path: &ProjectPath,
    collection: DependenciesCollectionConfiguration,
) -> u64 {
    if is_version_file(path) {
        version_file_bytes_max(file_name(path), collection)
    } else {
        collection.lockfile_size.bytes()
    }
}

/// Whether `path` is a file the Java and Kotlin version read takes, at the workspace root.
fn is_version_file(path: &ProjectPath) -> bool {
    VERSION_FILES.contains(&path.0.as_str())
}

fn parsed<Document>(document: Result<Document, StaticFileFailure>) -> Parsed<Document> {
    document.map_err(|failure| failure.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reading(path: &str, text: &str) -> InputReading {
        InputReading::of(
            &ProjectPath(path.to_owned()),
            text.as_bytes(),
            DependenciesCollectionConfiguration::default(),
        )
        .expect("the file has a reading")
    }

    /// One input file: its text, the same values spelled another way beside keys no reader
    /// takes, and edits to the values a reader takes.
    struct Case {
        path: &'static str,
        text: &'static str,
        alike: &'static str,
        apart: &'static [&'static str],
    }

    const CASES: [Case; 10] = [
        Case {
            path: "Cargo.toml",
            text: "[package]\nname = \"probe\"\nversion = \"0.1.0\"\nrust-version = \"1.80\"\n\
                   [dependencies]\nserde = \"1\"\nlog = { version = \"0.4\" }\n",
            alike: "# A comment.\n[package]\nrust-version = \"1.80\"\nname = \"probe\"\n\
                    version = \"0.2.0\"\ndescription = \"text\"\n[features]\ndefault = []\n\
                    [dependencies]\nlog = { version = \"0.4\", features = [\"std\"] }\n\
                    serde = \"1\"\n[lints.rust]\nunused = \"warn\"\n",
            apart: &[
                "[package]\nname = \"other\"\nversion = \"0.1.0\"\nrust-version = \"1.80\"\n\
                 [dependencies]\nserde = \"1\"\nlog = { version = \"0.4\" }\n",
                "[package]\nname = \"probe\"\nversion = \"0.1.0\"\nrust-version = \"1.81\"\n\
                 [dependencies]\nserde = \"1\"\nlog = { version = \"0.4\" }\n",
                "[package]\nname = \"probe\"\nversion = \"0.1.0\"\nrust-version = \"1.80\"\n\
                 [dependencies]\nserde = \"2\"\nlog = { version = \"0.4\" }\n",
                "[package]\nname = \"probe\"\nversion = \"0.1.0\"\nrust-version = \"1.80\"\n\
                 [dependencies]\nserde = \"1\"\nlog = { version = \"0.4\" }\n\
                 [workspace.dependencies]\ntokio = \"1\"\n",
                "[package\n",
            ],
        },
        Case {
            path: "Cargo.lock",
            text: "version = 4\n[[package]]\nname = \"serde\"\nversion = \"1.0.228\"\n\
                   source = \"registry+https://github.com/rust-lang/crates.io-index\"\n",
            alike: "version = 4\n[[package]]\nname = \"serde\"\nversion = \"1.0.228\"\n\
                    source = \"registry+https://github.com/rust-lang/crates.io-index\"\n\
                    dependencies = [\"serde_core\"]\n",
            apart: &[
                "version = 4\n[[package]]\nname = \"serde\"\nversion = \"1.0.229\"\n\
                 source = \"registry+https://github.com/rust-lang/crates.io-index\"\n",
            ],
        },
        Case {
            path: "pyproject.toml",
            text: "[project]\nname = \"probe\"\nrequires-python = \">=3.12\"\n\
                   dependencies = [\"httpx>=0.27\"]\n",
            alike: "[tool.ruff]\nline-length = 100\n[project]\n# A comment.\nname = \"probe\"\n\
                    description = \"text\"\ndependencies = [\"httpx>=0.27\"]\n\
                    requires-python = \">=3.12\"\n",
            apart: &[
                "[project]\nname = \"probe\"\nrequires-python = \">=3.13\"\n\
                 dependencies = [\"httpx>=0.27\"]\n",
                "[project]\nname = \"probe\"\nrequires-python = \">=3.12\"\n\
                 dependencies = [\"httpx>=0.28\"]\n",
                "[project]\nname = \"probe\"\nrequires-python = \">=3.12\"\n\
                 dependencies = [\"httpx>=0.27\"]\n[dependency-groups]\ndev = [\"pytest>=8\"]\n",
                "[project]\nname = \"probe\"\nrequires-python = \">=3.12\"\n\
                 dependencies = [\"httpx>=0.27\"]\n[tool.uv.sources]\nhttpx = { path = \"../h\" }\n",
            ],
        },
        Case {
            path: "uv.lock",
            text: "version = 1\n[[package]]\nname = \"httpx\"\nversion = \"0.27.0\"\n\
                   source = { registry = \"https://pypi.org/simple\" }\n",
            alike: "version = 1\nrevision = 2\n[[package]]\nname = \"httpx\"\n\
                    version = \"0.27.0\"\nsource = { registry = \"https://pypi.org/simple\" }\n\
                    dependencies = [{ name = \"anyio\" }]\n",
            apart: &[
                "version = 1\n[[package]]\nname = \"httpx\"\nversion = \"0.27.1\"\n\
                 source = { registry = \"https://pypi.org/simple\" }\n",
            ],
        },
        Case {
            path: "package.json",
            text: r#"{"name": "probe", "workspaces": ["apps/*"], "engines": {"node": ">=20"},
                "dependencies": {"zod": "^4.0.0"}}"#,
            alike: r#"{"scripts": {"test": "bun test"}, "dependencies": {"zod": "^4.0.0"},
                "engines": {"npm": ">=10", "node": ">=20"}, "workspaces": ["apps/*"],
                "version": "2.0.0", "name": "probe"}"#,
            apart: &[
                r#"{"name": "probe", "workspaces": ["apps/*", "libs/*"],
                "engines": {"node": ">=20"}, "dependencies": {"zod": "^4.0.0"}}"#,
                r#"{"name": "probe", "workspaces": ["apps/*"], "engines": {"node": ">=22"},
                "dependencies": {"zod": "^4.0.0"}}"#,
                r#"{"name": "probe", "workspaces": ["apps/*"], "engines": {"node": ">=20"},
                "dependencies": {"zod": "^4.1.0"}}"#,
                r#"{"name": "probe", "workspaces": ["apps/*"], "engines": {"node": ">=20"},
                "dependencies": {"zod": "^4.0.0"}, "volta": {"node": "22.1.0"}}"#,
            ],
        },
        Case {
            path: "package-lock.json",
            text: r#"{"packages": {"node_modules/zod": {"version": "4.0.0"}}}"#,
            alike: r#"{"lockfileVersion": 3, "packages": {"node_modules/zod":
                {"version": "4.0.0", "integrity": "sha512-x", "license": "MIT"}}}"#,
            apart: &[r#"{"packages": {"node_modules/zod": {"version": "4.0.1"}}}"#],
        },
        Case {
            path: "bun.lock",
            text: r#"{"packages": {"zod": ["zod@4.0.0", "", {}, "sha512-x"]}}"#,
            alike: r#"{"lockfileVersion": 1, "packages": {
                "zod": ["zod@4.0.0", "", {"bin": "z"}, "sha512-y"],}}"#,
            apart: &[
                r#"{"packages": {"zod": ["zod@4.0.1", "", {}, "sha512-x"]}}"#,
                r#"{"packages": {"zod": ["zod@4.0.0", "https://npm.example/", {}, "sha512-x"]}}"#,
            ],
        },
        Case {
            path: "web/.npmrc",
            text: "registry=https://registry.npmjs.org/\n",
            alike: "; A comment.\nregistry=https://registry.npmjs.org/\nsave-exact=true\n",
            apart: &[
                "registry=https://npm.example/\n",
                "registry=$REGISTRY\n",
                "save-exact=true\n",
                "registry=https://registry.npmjs.org/\n@acme:registry=https://npm.example/\n",
            ],
        },
        Case {
            path: "bunfig.toml",
            text: "[install]\nexact = true\n",
            alike: "[test]\ncoverage = true\n",
            apart: &[
                "[install]\nregistry = \"https://npm.example/\"\n",
                "[install]\nregistry = \"$REGISTRY\"\n",
                "[install\n",
            ],
        },
        Case {
            path: "build.gradle",
            text: "java { toolchain { languageVersion = JavaLanguageVersion.of(21) } }\n",
            alike: "// A comment.\nplugins { id 'application' }\n\
                    java { toolchain { languageVersion = JavaLanguageVersion.of(21) } }\n",
            apart: &["java { toolchain { languageVersion = JavaLanguageVersion.of(25) } }\n"],
        },
    ];

    #[test]
    fn a_reading_moves_with_the_values_a_reader_takes_and_with_nothing_else() {
        for case in &CASES {
            let held = reading(case.path, case.text);
            assert_eq!(held, reading(case.path, case.alike), "{}", case.path);
            for apart in case.apart {
                assert_ne!(held, reading(case.path, apart), "{}: {apart}", case.path);
            }
            let absent = InputReading::absent(&ProjectPath(case.path.to_owned()));
            assert_ne!(held, absent, "{}", case.path);
        }
    }

    /// The versions the standard library read takes stand in the root manifests alone.
    #[test]
    fn a_member_manifest_states_no_standard_library_version() {
        let manifest =
            |version: &str| format!("[package]\nname = \"probe\"\nrust-version = \"{version}\"\n");
        let (before, after) = (manifest("1.80"), manifest("1.81"));
        assert_ne!(
            reading("Cargo.toml", &before),
            reading("Cargo.toml", &after)
        );
        assert_eq!(
            reading("member/Cargo.toml", &before),
            reading("member/Cargo.toml", &after)
        );
    }

    #[test]
    fn a_version_pin_has_no_reading() {
        for path in [
            "rust-toolchain.toml",
            ".tool-versions",
            "mise.toml",
            ".nvmrc",
        ] {
            let path = ProjectPath(path.to_owned());
            let collection = DependenciesCollectionConfiguration::default();
            assert!(
                InputReading::of(&path, b"21\n", collection).is_none(),
                "{path:?}"
            );
        }
    }
}
