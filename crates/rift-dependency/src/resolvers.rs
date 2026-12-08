//! The resolvers Rift ships, in the order they run over a workspace.

use rift_protocol::read::ProjectPath;

use crate::bun::BunResolver;
use crate::cargo::CargoResolver;
use crate::manifest::file_name;
use crate::npm::NpmResolver;
use crate::resolver::DependencyResolver;
use crate::uv::UvResolver;

static CARGO: CargoResolver = CargoResolver::new();
static UV: UvResolver = UvResolver::new();
static NPM: NpmResolver = NpmResolver::new();
static BUN: BunResolver = BunResolver::new();

/// The shipped list, in run order.
static RESOLVERS: [&dyn DependencyResolver; 4] = [&CARGO, &UV, &NPM, &BUN];

/// Every shipped dependency resolver, in the order [`resolve_context`] runs them.
///
/// npm and Bun both claim `package.json`: npm reads its declarations and
/// `package-lock.json`, and Bun reads `bun.lock` alone, so a declaration reaches the
/// context once. The list order decides the order their answers merge in.
///
/// [`resolve_context`]: crate::resolve_context
#[must_use]
pub fn resolvers() -> &'static [&'static dyn DependencyResolver] {
    &RESOLVERS
}

/// Whether a shipped resolver claims `path` as a manifest, by its file name.
///
/// A claimed manifest appearing or changing is a context input even before the context
/// names it, so a rebuild that touches one reads the context again.
#[must_use]
pub fn is_claimed_manifest(path: &ProjectPath) -> bool {
    let file_name = file_name(path);
    resolvers()
        .iter()
        .any(|resolver| resolver.manifest_file_name() == file_name)
}

/// Whether any dependency context read takes `path` as an input, by its name alone: a
/// manifest or lockfile a shipped resolver claims, or a project registry setting a node
/// read takes beside a manifest, at any depth, or a standard library pin at the workspace
/// root.
#[must_use]
pub fn is_context_input(path: &ProjectPath) -> bool {
    let file_name = file_name(path);
    resolvers().iter().any(|resolver| {
        resolver.manifest_file_name() == file_name || resolver.lockfile_file_name() == file_name
    }) || crate::node::REGISTRY_SETTING_FILES.contains(&file_name)
        || crate::stdlib::is_pin_file(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::resolver::ResolverName;

    #[test]
    fn test_is_claimed_manifest_matches_by_file_name_at_any_depth() {
        assert!(is_claimed_manifest(&ProjectPath("Cargo.toml".to_owned())));
        assert!(is_claimed_manifest(&ProjectPath(
            "crates/rift-core/Cargo.toml".to_owned()
        )));
        assert!(!is_claimed_manifest(&ProjectPath("Cargo.lock".to_owned())));
        assert!(!is_claimed_manifest(&ProjectPath("src/lib.rs".to_owned())));
    }

    #[test]
    fn test_is_context_input_matches_manifests_lockfiles_registry_settings_and_root_pins() {
        for input in [
            "Cargo.toml",
            "crates/rift-core/Cargo.lock",
            "uv.lock",
            "web/package-lock.json",
            "bun.lock",
            "rust-toolchain.toml",
            ".python-version",
            ".nvmrc",
            ".npmrc",
            "web/.npmrc",
            "bunfig.toml",
        ] {
            assert!(is_context_input(&ProjectPath(input.to_owned())), "{input}");
        }
        assert!(!is_context_input(&ProjectPath("src/lib.rs".to_owned())));
        assert!(!is_context_input(&ProjectPath(
            "tools/.python-version".to_owned()
        )));
    }

    #[test]
    fn test_resolvers_lists_every_shipped_resolver_in_run_order() {
        let claimed: Vec<(ResolverName, &str)> = resolvers()
            .iter()
            .map(|resolver| (resolver.name(), resolver.manifest_file_name()))
            .collect();
        assert_eq!(
            claimed,
            [
                (ResolverName::Cargo, "Cargo.toml"),
                (ResolverName::Uv, "pyproject.toml"),
                (ResolverName::Npm, "package.json"),
                (ResolverName::Bun, "package.json"),
            ]
        );
    }
}
