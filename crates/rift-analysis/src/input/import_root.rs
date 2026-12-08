use std::collections::BTreeSet;

use rift_core::ProjectPath;
use rift_error::{RiftError, errors};
use rift_protocol::{identity::SymbolNamespace, index::python_identifier_is_valid, read::Language};

use super::PackageSource;

/// Maximum retained import roots and module entries for one selected artifact.
///
/// [`PACKAGE_IMPORT_BYTES_MAX`] leaves 16 bytes for each entry, so it bounds a package of
/// longer names first. Module placement compares each source path with every entry.
pub const PACKAGE_IMPORT_ENTRIES_MAX: usize = 4_096;
/// Maximum aggregate UTF-8 bytes in retained import roots and module names.
pub const PACKAGE_IMPORT_BYTES_MAX: usize = 65_536;

/// Runtime names accepted for a selected Python standard library.
const PYTHON_RUNTIME_NAMES: [&str; 2] = ["python", "cpython"];

/// Captured metadata that establishes an installed Python import root.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PackageImportRootOrigin {
    /// A wheel's validated installed layout.
    Wheel,
    /// A statically captured `py_modules` list.
    PyModules,
    /// A statically captured literal Setuptools `packages` list: each listed package
    /// directory and its direct member modules, without unlisted subpackages.
    Packages,
    /// A captured Setuptools selection with both top-level modules and literal packages.
    Setuptools,
    /// A statically captured Flit module selection.
    Flit,
    /// A statically captured PDM package layout and build-path observations.
    Pdm,
    /// A selected Python standard library with an exact runtime owner.
    Runtime,
}

/// Original source prefix and established Python modules under that prefix.
///
/// Source paths remain unchanged. `None` names the captured artifact root.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PackageImportRoot {
    prefix: Option<ProjectPath>,
    modules: Vec<String>,
    // A mixed Setuptools root stores top-level modules before its literal packages.
    py_module_count: usize,
    origin: PackageImportRootOrigin,
    runtime: Option<SymbolNamespace>,
}

impl PackageImportRoot {
    /// Validates a bounded, unique module set and its original source prefix.
    ///
    /// # Errors
    ///
    /// Returns an identity error for empty or invalid modules, duplicate modules, or an empty
    /// explicit prefix, and a limit error that names an exceeded count or byte bound.
    pub fn new(
        prefix: Option<ProjectPath>,
        modules: Vec<String>,
        origin: PackageImportRootOrigin,
    ) -> Result<Self, RiftError> {
        if matches!(
            origin,
            PackageImportRootOrigin::Runtime | PackageImportRootOrigin::Setuptools
        ) || modules.is_empty()
            || prefix.as_ref().is_some_and(|path| path.as_str().is_empty())
        {
            return invalid();
        }
        within_entries(modules.len())?;
        let mut bytes = prefix.as_ref().map_or(0, |path| path.as_str().len());
        for module in &modules {
            bytes = bytes
                .checked_add(module.len())
                .ok_or_else(|| errors::analysis::package_input_identity_invalid().error())?;
            within_bytes(bytes)?;
            if !module.split('.').all(python_identifier_is_valid) {
                return invalid();
            }
        }
        let unique = modules.iter().collect::<BTreeSet<_>>();
        if unique.len() != modules.len() {
            return invalid();
        }
        Ok(Self {
            prefix,
            modules,
            py_module_count: 0,
            origin,
            runtime: None,
        })
    }

    /// Captures the two independent lists installed under a Setuptools root.
    #[cfg(feature = "collector")]
    pub(crate) fn setuptools(
        prefix: Option<ProjectPath>,
        py_modules: Vec<String>,
        packages: Vec<String>,
    ) -> Result<Self, RiftError> {
        if packages.is_empty() {
            return Self::new(prefix, py_modules, PackageImportRootOrigin::PyModules);
        }
        if py_modules.is_empty() {
            return Self::new(prefix, packages, PackageImportRootOrigin::Packages);
        }
        let mut root = Self::new(prefix, py_modules, PackageImportRootOrigin::PyModules)?;
        let packages = Self::new(None, packages, PackageImportRootOrigin::Packages)?;
        if packages.modules.iter().any(|package| {
            let first = package.split('.').next().expect("validated package name");
            root.modules.iter().any(|module| module == first)
        }) {
            return invalid();
        }
        root.py_module_count = root.modules.len();
        root.modules.extend(packages.modules);
        root.origin = PackageImportRootOrigin::Setuptools;
        within_entries(root.modules.len())?;
        within_bytes(root.bytes())?;
        Ok(root)
    }

    #[cfg(feature = "collector")]
    pub(crate) fn setuptools_py_modules(&self) -> &[String] {
        match self.origin {
            PackageImportRootOrigin::PyModules => &self.modules,
            PackageImportRootOrigin::Setuptools => &self.modules[..self.py_module_count],
            PackageImportRootOrigin::Wheel
            | PackageImportRootOrigin::Packages
            | PackageImportRootOrigin::Flit
            | PackageImportRootOrigin::Pdm
            | PackageImportRootOrigin::Runtime => &[],
        }
    }

    #[cfg(feature = "collector")]
    pub(crate) fn setuptools_packages(&self) -> &[String] {
        match self.origin {
            PackageImportRootOrigin::Packages => &self.modules,
            PackageImportRootOrigin::Setuptools => &self.modules[self.py_module_count..],
            PackageImportRootOrigin::Wheel
            | PackageImportRootOrigin::PyModules
            | PackageImportRootOrigin::Flit
            | PackageImportRootOrigin::Pdm
            | PackageImportRootOrigin::Runtime => &[],
        }
    }

    /// Selects the original Python library layout under one exact runtime owner.
    ///
    /// The caller supplies the prefix admitted from the verified runtime archive.
    /// `None` names the selected library root after acquisition removed its archive prefix.
    /// Input validation requires the same owner and an admitted Python source under this root.
    /// `python` and `cpython` retain their supplied runtime names.
    ///
    /// # Errors
    /// Returns the existing identity refusal for a different runtime, invalid version, or empty
    /// explicit prefix, and a limit error that names an exceeded byte bound.
    pub fn runtime(owner: SymbolNamespace, prefix: Option<ProjectPath>) -> Result<Self, RiftError> {
        owner.validate().map_err(|source| {
            errors::analysis::package_input_identity_invalid()
                .cause(source)
                .error()
        })?;
        if !matches!(&owner, SymbolNamespace::Runtime { runtime, .. } if PYTHON_RUNTIME_NAMES.contains(&runtime.as_str()))
            || prefix.as_ref().is_some_and(|path| path.as_str().is_empty())
        {
            return invalid();
        }
        let root = Self {
            prefix,
            modules: Vec::new(),
            py_module_count: 0,
            origin: PackageImportRootOrigin::Runtime,
            runtime: Some(owner),
        };
        within_bytes(root.bytes())?;
        Ok(root)
    }

    /// Original artifact-relative prefix, or the artifact root.
    #[must_use]
    pub const fn prefix(&self) -> Option<&ProjectPath> {
        self.prefix.as_ref()
    }

    /// Established Python module names.
    #[must_use]
    pub fn modules(&self) -> &[String] {
        &self.modules
    }

    /// Captured metadata that established this root.
    #[must_use]
    pub const fn origin(&self) -> PackageImportRootOrigin {
        self.origin
    }

    pub(super) fn bytes(&self) -> usize {
        self.prefix.as_ref().map_or(0, |path| path.as_str().len())
            + self.modules.iter().map(String::len).sum::<usize>()
            + self.runtime.as_ref().map_or(0, |owner| match owner {
                SymbolNamespace::Runtime { runtime } => runtime.len(),
                _ => 0,
            })
    }
}

pub(crate) fn validate_roots(roots: &[PackageImportRoot]) -> Result<(), RiftError> {
    within_entries(roots.len())?;
    let mut modules = 0_usize;
    let mut bytes = 0_usize;
    for root in roots {
        modules = modules
            .checked_add(root.modules.len())
            .ok_or_else(|| errors::analysis::package_input_identity_invalid().error())?;
        bytes = bytes
            .checked_add(root.bytes())
            .ok_or_else(|| errors::analysis::package_input_identity_invalid().error())?;
        within_entries(modules)?;
        within_bytes(bytes)?;
    }
    let mut prefixes = BTreeSet::new();
    for root in roots {
        if !prefixes.insert(root.prefix.as_ref()) {
            return invalid();
        }
    }
    Ok(())
}

fn within_entries(observed: usize) -> Result<(), RiftError> {
    within(
        "package_import_entries_max",
        observed,
        PACKAGE_IMPORT_ENTRIES_MAX,
    )
}

fn within_bytes(observed: usize) -> Result<(), RiftError> {
    within(
        "package_import_bytes_max",
        observed,
        PACKAGE_IMPORT_BYTES_MAX,
    )
}

fn within(field: &str, observed: usize, bound: usize) -> Result<(), RiftError> {
    if observed <= bound {
        return Ok(());
    }
    errors::analysis::package_input_import_limit_exceeded()
        .field(field)
        .bound(bound as u64)
        .observed(observed as u64)
        .fail()
}

fn invalid<T>() -> Result<T, RiftError> {
    errors::analysis::package_input_identity_invalid().fail()
}

#[cfg(test)]
mod tests;

/// Checks runtime layout authority against the exact selected input.
pub(crate) fn validate_runtime_roots(
    owner: &SymbolNamespace,
    language: &Language,
    files: &[PackageSource<'_>],
    roots: &[PackageImportRoot],
) -> Result<(), RiftError> {
    for root in roots {
        if root.origin != PackageImportRootOrigin::Runtime {
            continue;
        }
        if root.runtime.as_ref() != Some(owner)
            || language.name != "python"
            || language.dialect.is_some()
            || !files.iter().any(|source| {
                let path = source.path().as_str();
                let relative = match root.prefix.as_ref() {
                    Some(prefix) => path
                        .strip_prefix(prefix.as_str())
                        .and_then(|tail| tail.strip_prefix('/')),
                    None => Some(path),
                };
                relative.is_some_and(|path| {
                    path.rsplit_once('.')
                        .is_some_and(|(_, extension)| matches!(extension, "py" | "pyi"))
                })
            })
        {
            return invalid();
        }
    }
    Ok(())
}
