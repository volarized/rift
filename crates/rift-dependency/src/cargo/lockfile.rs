//! The `Cargo.lock` document: the packages it pins and where each came from.

use std::collections::{BTreeMap, BTreeSet};

use serde::Deserialize;

use super::CARGO_LOCK_FILE_NAME;
use crate::manifest::StaticFileFailure;

/// The lockfile `source` prefix of a package fetched from a git repository.
pub(super) const GIT_SOURCE_PREFIX: &str = "git+";

/// The `Cargo.lock` document, the fields the static context reads.
#[derive(Debug, Deserialize, PartialEq)]
pub(crate) struct Lockfile {
    #[serde(default)]
    pub(super) package: Vec<LockedPackage>,
    /// Direct dependencies for which Cargo had to spell the version, by local package.
    #[serde(skip)]
    pub(crate) pins: BTreeMap<String, BTreeMap<String, BTreeSet<String>>>,
}

/// One `[[package]]` table of the lockfile.
///
/// A package without `source` is a workspace member or a path dependency; the lockfile
/// does not tell the two apart, so the manifests' dependency tables decide.
#[derive(Debug, Deserialize, PartialEq)]
pub(super) struct LockedPackage {
    pub(super) name: String,
    pub(super) version: String,
    pub(super) source: Option<String>,
    #[serde(default)]
    dependencies: Vec<String>,
}

/// Parses `Cargo.lock` bytes, naming the parser's message when they are not its document.
pub(crate) fn parse_lockfile(bytes: &[u8]) -> Result<Lockfile, StaticFileFailure> {
    let mut lock: Lockfile = toml::from_slice(bytes).map_err(|error| {
        StaticFileFailure::unparsable(CARGO_LOCK_FILE_NAME, error.message().to_owned())
    })?;
    for package in &mut lock.package {
        let dependencies = std::mem::take(&mut package.dependencies);
        if package.source.is_some() {
            continue;
        }
        for dependency in dependencies {
            let mut fields = dependency.split_whitespace();
            if let (Some(name), Some(version), None) = (fields.next(), fields.next(), fields.next())
            {
                lock.pins
                    .entry(package.name.clone())
                    .or_default()
                    .entry(name.to_owned())
                    .or_default()
                    .insert(version.to_owned());
            }
        }
    }
    Ok(lock)
}
