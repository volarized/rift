//! Points on the history axis that a read selects and an answer reports.

use std::fmt;

use rift_error::{RiftError, errors};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::identity::{
    SymbolAddressNamespace, SymbolNamespace, package_namespace_elements_pattern,
    parse_release_namespace,
};
use crate::read::RevisionId;

/// How a request spells the staged files: Git accepts no reference with a colon.
const STAGED_SPELLING: &str = ":staged";

/// Scheme that starts the Package URL of a release.
pub const RELEASE_SCHEME: &str = "pkg:";

/// Longest revision the wire accepts, in bytes.
pub const REVISION_BYTES_MAX: usize = 8_192;

/// Structural wire pattern. The codec also validates release coordinates and canonical
/// spelling.
pub const REVISION_PATTERN: &str = concat!(
    r"^(?:[A-Za-z0-9._/-]+(?:~[0-9]*)*",
    r"|pkg:stdlib/[a-z][a-z0-9_-]*@[^/?#]+",
    r"|pkg:[a-z][a-z0-9_-]*",
    package_namespace_elements_pattern!(),
    r"@[^@/?#]+)$"
);

/// Hex width of a SHA-1 commit id.
const SHA1_HEX_BYTES: usize = 40;

/// Hex width of a SHA-256 commit id.
const SHA256_HEX_BYTES: usize = 64;

/// Hex width of a tree revision's origin.
const TREE_ORIGIN_HEX_BYTES: usize = 16;

/// Most decimal digits of a tree revision's serial: a `u64` in decimal.
const TREE_SERIAL_DIGITS_MAX: usize = 20;

/// The field name a request carries a revision under, named by every refusal of one.
pub const REVISION_FIELD: &str = "revision";

/// One point on the history axis.
///
/// A commit is spelled as its id, a git reference as Git takes it, a release as a Package
/// URL such as `pkg:cargo/demo@1.0.0`, and a served working tree as `<origin>.<serial>`.
///
/// A commit, a release, and a working tree name a point exactly. A git reference names
/// a point through the repository it is resolved in, so only a request carries one: the
/// server resolves it to a commit and answers with that commit. The staged files are no
/// point of the history either: a request whose context names them carries them here, and
/// the answer names the tree it read.
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct Revision(Point);

#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
enum Point {
    Commit(String),
    Reference(String),
    Release(SymbolAddressNamespace, String),
    Staged,
    Tree(String),
}

impl get_size2::GetSize for Revision {
    fn get_heap_size_with_tracker<T: get_size2::GetSizeTracker>(&self, tracker: T) -> (usize, T) {
        match &self.0 {
            Point::Commit(value) | Point::Reference(value) | Point::Tree(value) => {
                value.get_heap_size_with_tracker(tracker)
            }
            Point::Staged => (0, tracker),
            Point::Release(namespace, version) => {
                let (namespace, tracker) = namespace.get_heap_size_with_tracker(tracker);
                let (version, tracker) = version.get_heap_size_with_tracker(tracker);
                (namespace.saturating_add(version), tracker)
            }
        }
    }
}

/// The point a [`Revision`] names, borrowed from it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RevisionPoint<'a> {
    /// A complete lowercase git commit id, SHA-1 or SHA-256.
    Commit(&'a str),
    /// A git branch, tag, or `HEAD`, optionally followed by `~N` ancestry suffixes.
    Reference(&'a str),
    /// One package or runtime release: the versionless owner and the release's version.
    Release(&'a SymbolAddressNamespace, &'a str),
    /// The staged files of a worktree: its Git index.
    Staged,
    /// The `<origin>.<serial>` revision of one served working tree.
    Tree(&'a str),
}

/// Reason a revision IRI breaks the form its schema advertises.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RevisionViolation {
    /// The revision is longer than [`REVISION_BYTES_MAX`] bytes.
    Length,
    /// The revision is empty.
    Structure,
    /// A git revision names neither a complete commit id nor a reference spelling.
    Reference,
    /// A tree revision is not a 16-character lowercase hex origin and a decimal serial
    /// joined by a dot, or its serial is not the one decimal spelling of a `u64`.
    Tree,
    /// A release revision carries invalid or noncanonical release coordinates.
    Release,
}

impl RevisionViolation {
    /// This violation's wire spelling, equal to its `Serialize` output.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Length => "length",
            Self::Structure => "structure",
            Self::Reference => "reference",
            Self::Tree => "tree",
            Self::Release => "release",
        }
    }

    fn error(self) -> RiftError {
        errors::server::read_invalid()
            .field(REVISION_FIELD)
            .violation(self.as_str())
            .error()
    }
}

impl Revision {
    /// The revision of one git commit.
    ///
    /// # Errors
    /// Returns `read_invalid` naming `revision` when `id` is not a complete lowercase
    /// SHA-1 or SHA-256 commit id.
    pub fn commit(id: &str) -> Result<Self, RiftError> {
        if !is_commit_id(id) {
            return Err(RevisionViolation::Reference.error());
        }
        Ok(Self(Point::Commit(id.to_owned())))
    }

    /// The staged files of the worktree a request reads.
    #[must_use]
    pub const fn staged() -> Self {
        Self(Point::Staged)
    }

    /// The revision of one served working tree, `<origin>.<serial>`.
    ///
    /// # Errors
    /// Returns `read_invalid` naming `revision` when `revision` is not a 16-character
    /// lowercase hex origin and a decimal serial joined by a dot.
    pub fn tree(revision: &str) -> Result<Self, RiftError> {
        if !is_tree_revision(revision) {
            return Err(RevisionViolation::Tree.error());
        }
        Ok(Self(Point::Tree(revision.to_owned())))
    }

    /// The revision of one release of a package or runtime owner, as
    /// `pkg:cargo/demo@1.0.0`.
    ///
    /// # Errors
    /// Returns `read_invalid` for invalid release coordinates or an oversized revision.
    pub fn release(owner: &SymbolNamespace, version: &str) -> Result<Self, RiftError> {
        if !owner.accepts_release(version) {
            return Err(RevisionViolation::Release.error());
        }
        let namespace = owner.address_namespace();
        if RELEASE_SCHEME.len() + namespace.release_spelling(version).len() > REVISION_BYTES_MAX {
            return Err(RevisionViolation::Length.error());
        }
        Ok(Self(Point::Release(namespace, version.to_owned())))
    }

    /// Parses one revision without resolving it.
    ///
    /// # Errors
    /// Returns `read_invalid` naming `revision` and the [`RevisionViolation`] it breaks.
    pub fn parse(value: &str) -> Result<Self, RiftError> {
        Self::classify(value).map_err(RevisionViolation::error)
    }

    fn classify(value: &str) -> Result<Self, RevisionViolation> {
        if value.len() > REVISION_BYTES_MAX {
            return Err(RevisionViolation::Length);
        }
        if value.is_empty() {
            return Err(RevisionViolation::Structure);
        }
        match value.strip_prefix(RELEASE_SCHEME) {
            Some(release) => parse_release_namespace(release)
                .map(|(namespace, version)| Point::Release(namespace, version))
                .map_err(|_| RevisionViolation::Release),
            None if value == STAGED_SPELLING => Ok(Point::Staged),
            None if is_tree_revision(value) => Ok(Point::Tree(value.to_owned())),
            None => git_point(value),
        }
        .map(Self)
    }

    /// The point this revision names.
    #[must_use]
    pub fn point(&self) -> RevisionPoint<'_> {
        match &self.0 {
            Point::Commit(id) => RevisionPoint::Commit(id),
            Point::Reference(name) => RevisionPoint::Reference(name),
            Point::Release(namespace, version) => RevisionPoint::Release(namespace, version),
            Point::Staged => RevisionPoint::Staged,
            Point::Tree(digest) => RevisionPoint::Tree(digest),
        }
    }

    /// Whether an answer about a symbol of `namespace` may report this revision: a release of
    /// that package or runtime, a commit or a working tree for a project.
    #[must_use]
    pub fn answers_for<R>(&self, owner: &SymbolNamespace<R>) -> bool {
        match &self.0 {
            Point::Release(release, _) => release == &owner.address_namespace(),
            Point::Commit(_) | Point::Tree(_) => owner.is_local(),
            Point::Reference(_) | Point::Staged => false,
        }
    }

    /// Structured source owner selected by this revision. Project revisions select the served
    /// project; unresolved references have no selected owner.
    #[must_use]
    pub fn owner(&self) -> Option<SymbolAddressNamespace> {
        match &self.0 {
            Point::Release(owner, _) => Some(owner.clone()),
            Point::Commit(_) | Point::Staged | Point::Tree(_) => Some(SymbolNamespace::Local),
            Point::Reference(_) => None,
        }
    }

    /// The spelling git resolves for a commit or reference revision; absent for a release,
    /// the staged files or a working tree.
    #[must_use]
    pub fn git_revision(&self) -> Option<RevisionId> {
        match &self.0 {
            Point::Commit(spelling) | Point::Reference(spelling) => {
                Some(RevisionId(spelling.clone()))
            }
            Point::Release(..) | Point::Staged | Point::Tree(_) => None,
        }
    }

    /// The version a release revision names; absent for a commit, reference, or tree.
    #[must_use]
    pub fn release_version(&self) -> Option<&str> {
        match &self.0 {
            Point::Release(_, version) => Some(version),
            Point::Commit(_) | Point::Reference(_) | Point::Staged | Point::Tree(_) => None,
        }
    }

    /// The name of a package or runtime release as answers write it, such as
    /// `stdlib/rust@1.98.1` or `cargo/serde@1.0.228`; absent for any other revision.
    #[must_use]
    pub fn release_name(&self) -> Option<String> {
        match &self.0 {
            Point::Release(owner, version) => Some(owner.release_spelling(version)),
            Point::Commit(_) | Point::Reference(_) | Point::Staged | Point::Tree(_) => None,
        }
    }
}

fn git_point(body: &str) -> Result<Point, RevisionViolation> {
    if is_commit_id(body) {
        return Ok(Point::Commit(body.to_owned()));
    }
    let spelling = RevisionId(body.to_owned());
    let accepted =
        spelling.violation().is_none() && !body.contains('^') && !body.starts_with(['/', '.']);
    if !accepted {
        return Err(RevisionViolation::Reference);
    }
    Ok(Point::Reference(spelling.0))
}

/// Whether the spelling is a complete lowercase SHA-1 or SHA-256 Git commit id.
#[must_use]
pub fn is_commit_id(value: &str) -> bool {
    is_hex(value, SHA1_HEX_BYTES) || is_hex(value, SHA256_HEX_BYTES)
}

/// Whether `value` spells one working tree revision: a 16-character lowercase hex origin
/// and a serial joined by a dot. A serial has one spelling: the decimal digits of a `u64`
/// with no leading zero.
#[must_use]
pub fn is_tree_revision(value: &str) -> bool {
    value.split_once('.').is_some_and(|(origin, serial)| {
        is_hex(origin, TREE_ORIGIN_HEX_BYTES)
            && serial.len() <= TREE_SERIAL_DIGITS_MAX
            && serial
                .parse::<u64>()
                .is_ok_and(|parsed| parsed.to_string() == serial)
    })
}

fn is_hex(value: &str, width: usize) -> bool {
    value.len() == width
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

impl fmt::Display for Revision {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.0 {
            Point::Commit(spelling) | Point::Reference(spelling) | Point::Tree(spelling) => {
                formatter.write_str(spelling)
            }
            Point::Release(owner, version) => {
                formatter.write_str(RELEASE_SCHEME)?;
                formatter.write_str(&owner.release_spelling(version))
            }
            Point::Staged => formatter.write_str(STAGED_SPELLING),
        }
    }
}

impl Serialize for Revision {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for Revision {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = String::deserialize(deserializer)?;
        Self::parse(&value).map_err(serde::de::Error::custom)
    }
}

impl schemars::JsonSchema for Revision {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "Revision".into()
    }

    fn json_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
        schemars::json_schema!({
            "type": "string",
            "minLength": 1,
            "maxLength": REVISION_BYTES_MAX,
            "pattern": REVISION_PATTERN,
            "description": "One point on the history axis. A complete git commit id names that commit. A branch, a tag, or `HEAD`, with optional `~N` suffixes, is a reference that the server resolves to a commit. A Package URL such as `pkg:cargo/serde@1.0.228` names a package release, and `pkg:stdlib/cpython@3.12.9` a runtime release. `<origin>.<serial>` names one served working tree: `origin` names the index store in 16 lowercase hex characters, and `serial` moves on each publication that changes a file. An answer names a commit, a release, or a tree, never a reference.",
            "examples": [
                "1f2080e49da12fee4431e6872630509355cd62d1",
                "main",
                "pkg:cargo/serde@1.0.228",
                "pkg:npm/@types/node@26.6.4",
                "pkg:stdlib/cpython@3.12.9",
                "4e1b6c1ab5d6ddbd.1764460800000123"
            ]
        })
    }
}

#[cfg(test)]
mod tests;
