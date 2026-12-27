//! The Cargo resolver: Rust packages as `Cargo.lock` pins them and `Cargo.toml` declares them.

mod context;
mod lockfile;

pub(crate) use context::{Manifest, parse_manifest, vendored_folders};
pub(crate) use lockfile::{Lockfile, parse_lockfile};

use crate::context::ContextAnswer;
use crate::resolver::{ContextRequest, DependencyResolver, ResolverName, StaticInputs};

/// The package namespace every Cargo dependency entry belongs to.
const CARGO_MANAGER: &str = "cargo";
/// The manifest file name this resolver claims.
pub(crate) const CARGO_MANIFEST_FILE_NAME: &str = "Cargo.toml";
/// The lockfile Cargo keeps beside a workspace root manifest.
pub(crate) const CARGO_LOCK_FILE_NAME: &str = "Cargo.lock";

/// The minimum Rust version declared by a package, or by a workspace for its members,
/// read only from the root `Cargo.toml`.
pub(crate) fn rust_version_minimum(text: &str) -> Option<String> {
    let table = text.parse::<toml::Table>().ok()?;
    let workspace_version = || table.get("workspace")?.get("package")?.get("rust-version");
    let value = match table.get("package") {
        Some(package) => match package.get("rust-version")? {
            toml::Value::String(value) => Some(value.as_str()),
            inherited if inherited.get("workspace")?.as_bool()? => workspace_version()?.as_str(),
            _ => None,
        },
        None => workspace_version()?.as_str(),
    }?;
    let parts: Vec<_> = value.split('.').collect();
    (parts.len() <= 3
        && parts.iter().all(|part| {
            !part.is_empty()
                && part.bytes().all(|byte| byte.is_ascii_digit())
                && (part.len() == 1 || !part.starts_with('0'))
        }))
    .then(|| value.to_owned())
}

/// The resolver for Rust packages, answering from `Cargo.lock` and `Cargo.toml`.
#[derive(Debug, Default)]
pub struct CargoResolver;

impl CargoResolver {
    /// The Cargo resolver. It holds no state, so one instance serves every workspace.
    #[must_use]
    pub const fn new() -> Self {
        Self
    }
}

impl DependencyResolver for CargoResolver {
    fn name(&self) -> ResolverName {
        ResolverName::Cargo
    }

    fn manifest_file_name(&self) -> &'static str {
        CARGO_MANIFEST_FILE_NAME
    }

    fn lockfile_file_name(&self) -> &'static str {
        CARGO_LOCK_FILE_NAME
    }

    fn context(
        &self,
        request: &ContextRequest<'_>,
        inputs: &mut dyn StaticInputs,
    ) -> ContextAnswer {
        context::cargo_context(request, inputs)
    }
}

#[cfg(test)]
mod tests {
    use super::rust_version_minimum;

    #[test]
    fn test_rust_version_minimum_accepts_bare_numeric_versions() {
        for version in ["1", "1.90", "1.90.0"] {
            let text = format!("[package]\nrust-version = '{version}'\n");
            assert_eq!(rust_version_minimum(&text).as_deref(), Some(version));
        }
        for version in ["", ">=1.90", "1.90-nightly", "1.90.0.1", "1..90", "01.90"] {
            let text = format!("[package]\nrust-version = '{version}'\n");
            assert_eq!(rust_version_minimum(&text), None, "{version}");
        }
    }

    #[test]
    fn test_rust_version_minimum_uses_workspace_only_when_inherited() {
        let text = "[package]\nrust-version = '1.85'\n[workspace.package]\nrust-version = '1.90'\n";
        assert_eq!(rust_version_minimum(text).as_deref(), Some("1.85"));
        let text =
            "[package]\nname = 'example-project'\n[workspace.package]\nrust-version = '1.90'\n";
        assert_eq!(rust_version_minimum(text), None);
    }
}
