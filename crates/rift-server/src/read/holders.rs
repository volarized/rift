//! Which dependencies can hold a symbol the project does not declare.

use std::collections::BTreeSet;

use rift_dependency::{InstallFolder, InstallLocation, StandardLibrary};
use rift_error::RiftError;
use rift_protocol::dependencies::PackageContextEntry;
use rift_protocol::identity::{
    SourceNamespace, SymbolAddress, SymbolAddressNamespace, SymbolNamespace,
};
use rift_protocol::language::ShippedLanguage;
use rift_protocol::read::SourceLocation;
use rift_protocol::symbol_read::SymbolCandidatesParams;

use super::ReadService;

/// The scope that publishes the type declarations of other npm packages.
const TYPES_SCOPE: &str = "@types/";

/// The dependencies that can hold one address.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct DependencyHolders {
    /// The packages and the runtime to ask for the address.
    pub owners: BTreeSet<SymbolAddressNamespace>,
    /// Whether a rule placed the address in a dependency, or the project declares its first
    /// module. An address no rule places belongs to a package the project does not say.
    pub placed: bool,
    /// The runtime to ask when no owner holds the address. Its modules have no list, so no
    /// rule says whether one of them is meant.
    pub fallback: Option<SymbolAddressNamespace>,
}

impl ReadService {
    /// The dependencies of the served context that can hold `address`, or `None` when the
    /// project declares it.
    ///
    /// Four rules name them, and every owner any rule names is returned:
    ///
    /// 1. the owner the analysis recorded where a project file uses the address;
    /// 2. the runtime, when its standard library holds the first module;
    /// 3. a distribution whose installed files hold the module;
    /// 4. a package whose name opens the module path.
    ///
    /// A runtime whose modules have no list, such as Node.js, is the fallback of every
    /// address outside the modules the project declares: a package or a project folder can
    /// have the first name of one of its modules.
    ///
    /// # Errors
    /// Returns the index read failure.
    pub fn dependency_holders(
        &self,
        address: &SymbolAddress,
    ) -> Result<Option<DependencyHolders>, RiftError> {
        if self.declares(address)? {
            return Ok(None);
        }
        let context = self.dependency_context();
        let module = address.path().module().join("/");
        let manager =
            ShippedLanguage::of(&address.language()).and_then(ShippedLanguage::package_manager);
        let of_language = |owner: &SymbolAddressNamespace| matches!(owner, SymbolNamespace::Package { manager: held, .. } if Some(held.as_str()) == manager);
        let library = rift_analysis::standard_library_of(address);
        let owners = self
            .external_target_owner(address)
            .into_iter()
            .chain(library.map(runtime))
            .chain(
                context
                    .install_folders()
                    .filter_map(|folder| installed_holder(folder, &module))
                    .chain(
                        context
                            .entries()
                            .iter()
                            .filter(|entry| name_opens(entry, &module))
                            .map(|entry| package(&entry.manager, &entry.name)),
                    )
                    .filter(of_language),
            )
            .collect::<BTreeSet<_>>();
        let placed = !owners.is_empty() || self.declares_first_module(address)?;
        let listed = matches!(
            ShippedLanguage::of(&address.language()),
            Some(ShippedLanguage::Rust | ShippedLanguage::Python)
        );
        let fallback = if listed || self.declares_module(address)? {
            None
        } else {
            StandardLibrary::for_language(&address.language().identity_segment()).map(runtime)
        };
        Ok(Some(DependencyHolders {
            owners,
            placed,
            fallback,
        }))
    }

    /// Whether the project declares the whole module of `address`, not only a folder above
    /// or below it.
    fn declares_module(&self, address: &SymbolAddress) -> Result<bool, RiftError> {
        let address = address.as_str();
        let module = address
            .split_once('#')
            .map_or(address, |(module, _)| module);
        Ok(self
            .index
            .symbol_view()?
            .established_identities()
            .any(|candidate| {
                candidate
                    .as_str()
                    .strip_prefix(module)
                    .is_some_and(|rest| rest.is_empty() || rest.starts_with('#'))
            }))
    }

    /// Whether a project file declares `address`.
    ///
    /// # Errors
    /// Returns the index read failure.
    pub fn declares(&self, address: &SymbolAddress) -> Result<bool, RiftError> {
        let request = SymbolCandidatesParams {
            fqdn: address.clone(),
            revision: None,
            source: None,
            binding: None,
            include: BTreeSet::new(),
            page: 1,
            max_results: rift_protocol::symbol_read::SYMBOL_MAX_RESULTS,
        };
        Ok(self
            .index
            .symbol_candidates(&request)?
            .contributions()
            .any(|row| row.source().uri.namespace() == SourceNamespace::Local))
    }
}

fn runtime(library: StandardLibrary) -> SymbolAddressNamespace {
    library.symbol_namespace().address_namespace()
}

fn package(manager: &str, name: &str) -> SymbolAddressNamespace {
    SymbolNamespace::Package {
        manager: manager.to_owned(),
        registry: (),
        name: name.to_owned(),
    }
}

/// The distribution whose import root in `folder` holds `module`.
fn installed_holder(folder: &InstallFolder, module: &str) -> Option<SymbolAddressNamespace> {
    let (SourceLocation::Dependency { package: held }, InstallLocation::ImportRoot { root, .. }) =
        (&folder.origin, &folder.location)
    else {
        return None;
    };
    let root = root
        .strip_suffix(".pyi")
        .or_else(|| root.strip_suffix(".py"))
        .unwrap_or(root);
    opens(module, root).then(|| package(&held.manager, &held.name))
}

/// Whether the name of `entry`, as its manager spells a module of it, opens `module`.
fn name_opens(entry: &PackageContextEntry, module: &str) -> bool {
    let name = entry.name.as_str();
    match entry.manager.as_str() {
        "cargo" => opens(module, &name.replace('-', "_")),
        "pypi" => {
            let (module, name) = (module.to_lowercase(), name.to_lowercase());
            opens(&module, &name.replace(['-', '.'], "_"))
                || opens(&module, &name.replace(['-', '_', '.'], "/"))
        }
        "npm" => {
            opens(module, name)
                || name.strip_prefix(TYPES_SCOPE).is_some_and(|typed| {
                    match typed.split_once("__") {
                        Some((scope, name)) => opens(module, &format!("@{scope}/{name}")),
                        None => opens(module, typed),
                    }
                })
        }
        _ => false,
    }
}

/// Whether `module` is `root` or a module below it.
fn opens(module: &str, root: &str) -> bool {
    module
        .strip_prefix(root)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

#[cfg(test)]
mod tests {
    use super::*;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    const PYTHON_PROJECT: &str =
        "[project]\nname = 'app'\nversion = '0.1.0'\ndependencies = ['greeting>=1']\n";
    const PYTHON_LOCK: &str = "version = 1\n\
        [[package]]\nname = 'app'\nversion = '0.1.0'\nsource = {editable = '.'}\n\
        [[package]]\nname = 'greeting'\nversion = '1.0.0'\nsource = {registry = 'https://pypi.org/simple'}\n\
        [[package]]\nname = 'google-cloud-storage'\nversion = '3.1.0'\nsource = {registry = 'https://pypi.org/simple'}\n\
        [[package]]\nname = 'pyyaml'\nversion = '6.0.3'\nsource = {registry = 'https://pypi.org/simple'}\n";
    const PYTHON_FILE: &str = "import json\nfrom greeting.core import greet\n\n\ndef hello():\n    greet()\n    return json.dumps(1)\n";
    const RUST_PROJECT: &str = "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\nserde-json = \"1\"\n";
    const RUST_LOCK: &str = "version = 4\n\n\
        [[package]]\nname = \"app\"\nversion = \"0.1.0\"\n\n\
        [[package]]\nname = \"serde-json\"\nversion = \"1.0.0\"\nsource = \"registry+https://github.com/rust-lang/crates.io-index\"\n\n\
        [[package]]\nname = \"serde\"\nversion = \"1.0.0\"\nsource = \"registry+https://github.com/rust-lang/crates.io-index\"\n";
    const NPM_PROJECT: &str = r#"{"name":"app","version":"1.0.0","dependencies":{"zod":"4.6.7"}}"#;
    const NPM_LOCK: &str = r#"{"name":"app","version":"1.0.0","lockfileVersion":3,"packages":{
        "":{"name":"app","version":"1.0.0","dependencies":{"zod":"4.6.7"}},
        "node_modules/zod":{"version":"4.6.7","resolved":"https://registry.npmjs.org/zod/-/zod-4.6.7.tgz"},
        "node_modules/util":{"version":"0.12.5","resolved":"https://registry.npmjs.org/util/-/util-0.12.5.tgz"},
        "node_modules/@scope/parser":{"version":"1.0.0","resolved":"https://registry.npmjs.org/@scope/parser/-/parser-1.0.0.tgz"},
        "node_modules/@types/react":{"version":"19.2.18","resolved":"https://registry.npmjs.org/@types/react/-/react-19.2.18.tgz"},
        "node_modules/@types/scope__parser":{"version":"1.0.0","resolved":"https://registry.npmjs.org/@types/scope__parser/-/scope__parser-1.0.0.tgz"}}}"#;

    /// The record that says which modules the `PyYAML` distribution installed.
    fn installed_yaml() -> (&'static str, &'static str) {
        let record = if cfg!(windows) {
            ".venv/Lib/site-packages/PyYAML-6.0.3.dist-info/RECORD"
        } else {
            ".venv/lib/python3.12/site-packages/PyYAML-6.0.3.dist-info/RECORD"
        };
        (record, "yaml/__init__.py,,\n")
    }

    /// What one row expects: nothing to ask for a project symbol, else the owners with the
    /// fallback, and whether the address was placed.
    type Expected = Option<(&'static [&'static str], bool)>;

    fn check(files: &[(&str, &str)], rows: &[(&str, Expected)]) -> TestResult {
        let directory = tempfile::tempdir()?;
        for (path, text) in files {
            let path = directory.path().join(path);
            std::fs::create_dir_all(path.parent().ok_or("fixture folder")?)?;
            std::fs::write(path, text)?;
        }
        let service = ReadService::build(
            directory.path(),
            rift_index::WorkspaceIndexLimits::default(),
            &rift_core::SourceVisibility::default(),
            &rift_core::TextFileInclusion::default(),
            rift_protocol::configuration::HistoryConfiguration::default(),
        )?;
        for (address, expected) in rows {
            let address = format!("rift://symbol/{address}");
            let held = service.dependency_holders(&SymbolAddress::parse(&address)?)?;
            let held = held
                .map(|holders| {
                    let owners = holders
                        .owners
                        .iter()
                        .chain(&holders.fallback)
                        .map(SymbolNamespace::namespace_iri)
                        .collect::<Result<BTreeSet<_>, _>>()?;
                    Ok::<_, RiftError>((owners, holders.placed))
                })
                .transpose()?;
            let expected = expected.map(|(owners, placed)| {
                let owners = owners
                    .iter()
                    .map(|owner| format!("rift://namespace/{owner}"))
                    .collect::<BTreeSet<_>>();
                (owners, placed)
            });
            assert_eq!(held, expected, "{address}");
        }
        Ok(())
    }

    #[test]
    fn an_address_names_the_dependencies_that_can_hold_it() -> TestResult {
        let python = [
            ("pyproject.toml", PYTHON_PROJECT),
            ("uv.lock", PYTHON_LOCK),
            ("app.py", PYTHON_FILE),
        ];
        check(
            &python,
            &[
                ("python/app#hello", None),
                ("python/app#helo", Some((&[], true))),
                (
                    "python/greeting/core#greet",
                    Some((&["pypi/greeting"], true)),
                ),
                (
                    "python/greeting/core#other",
                    Some((&["pypi/greeting"], true)),
                ),
                (
                    "python/google/cloud/storage/blob#Blob",
                    Some((&["pypi/google-cloud-storage"], true)),
                ),
                ("python/json#dumps", Some((&["stdlib/cpython"], true))),
                ("python/yaml#load", Some((&[], false))),
            ],
        )?;
        let mut installed = python.to_vec();
        installed.push(installed_yaml());
        check(
            &installed,
            &[("python/yaml#load", Some((&["pypi/pyyaml"], true)))],
        )?;
        check(
            &[
                ("Cargo.toml", RUST_PROJECT),
                ("Cargo.lock", RUST_LOCK),
                ("src/lib.rs", "pub fn hello() {}\n"),
            ],
            &[
                ("rust/app#hello", None),
                (
                    "rust/serde_json/value#Value",
                    Some((&["cargo/serde-json"], true)),
                ),
                ("rust/serde#Serialize", Some((&["cargo/serde"], true))),
                ("rust/std/fs#read", Some((&["stdlib/rust"], true))),
                ("rust/tokio#spawn", Some((&[], false))),
            ],
        )?;
        check(
            &[
                ("package.json", NPM_PROJECT),
                ("package-lock.json", NPM_LOCK),
                ("src/app.ts", "export function hello() {}\n"),
                ("events/log.js", "export function write() {}\n"),
            ],
            &[
                ("typescript/src/app#hello", None),
                ("typescript/src/app#helo", Some((&[], true))),
                (
                    "typescript/zod#ZodType",
                    Some((&["npm/zod", "stdlib/node"], true)),
                ),
                (
                    "typescript/react#useState",
                    Some((&["npm/@types/react", "stdlib/node"], true)),
                ),
                (
                    "typescript/@scope/parser/sub#parse",
                    Some((
                        &[
                            "npm/@scope/parser",
                            "npm/@types/scope__parser",
                            "stdlib/node",
                        ],
                        true,
                    )),
                ),
                (
                    "javascript/util#promisify",
                    Some((&["npm/util", "stdlib/node"], true)),
                ),
                ("javascript/events#once", Some((&["stdlib/node"], true))),
                (
                    "javascript/fs#readFileSync",
                    Some((&["stdlib/node"], false)),
                ),
            ],
        )
    }
}
