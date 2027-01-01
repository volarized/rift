//! Dependency discovery: the resolvers that read what a workspace's manifests and lockfiles
//! state about the packages it depends on.
//!
//! A [`DependencyResolver`] reads the workspace's manifests and lockfiles through the
//! [`StaticInputs`] the caller supplies, which offer a file read and a directory listing
//! and nothing else, so the answer is a function of what the inputs answered.
//! [`resolvers`] lists the resolvers Rift ships; [`resolve_context`] runs them over one
//! workspace into a [`DependencyContext`]. [`standard_library_answer`] names the standard
//! library entries the workspace's languages rely on, and is the one pass that runs a
//! program: a version probe, through [`ContextInputs`].

mod bun;
mod cargo;
mod context;
mod jvm;
mod manifest;
mod node;
mod npm;
mod reading;
mod resolver;
mod resolvers;
mod stdlib;
mod uv;

#[cfg(test)]
mod fixture;

pub use bun::BunResolver;
pub use cargo::CargoResolver;
pub use context::{
    ContextAnswer, Degradation, Degraded, DependencyContext, EntryKey, EnvironmentObservation,
    InstallFolder, InstallLocation, resolve_context,
};
pub use jvm::{JvmBuildFile, JvmBuildSystem};
pub use node::{
    NpmRegistries, PNPM_WORKSPACE_FILE_NAME, PnpmWorkspace, node_workspace_globs, pnpm_workspace,
    workspace_globs,
};
pub use npm::NpmResolver;
pub use reading::InputReading;
pub use resolver::{
    CommandFailure, CommandOutput, ContextInputs, ContextRequest, DependencyResolver,
    FileObservation, LOCKFILE_BYTES_MAX, PACKAGES_MAX, ResolverName, StaticInputs,
    TOOLCHAIN_OUTPUT_BYTES_MAX, ToolchainCommand,
};
pub use resolvers::{is_claimed_manifest, is_context_input, resolvers};
pub use stdlib::{
    LanguageVersion, LanguageVersionKind, STANDARD_LIBRARY_MANAGER, StandardLibrary,
    StandardLibraryAnswer, StandardLibraryRequest, python_environment_runtime,
    refuse_project_toolchain, rust_toolchain_channel, standard_library_answer,
};
pub use uv::{
    PROJECT_ENVIRONMENT_DIRECTORY, PROJECT_ENVIRONMENT_MARKER, SitePackages, UvIndexes, UvResolver,
    dist_info_name as wheel_dist_info_name, normalized_name as normalized_python_distribution_name,
    wheel_record_paths,
};
