use std::borrow::Borrow;
use std::ffi::OsStr;
use std::fmt;
use std::path::{Component, Path, Prefix};
use std::sync::Arc;

use unicode_normalization::UnicodeNormalization;

use crate::constants::{
    PROJECT_PATH_BYTES_MAX, RIFT_STATE_DIRECTORY, RIFT_STATE_DIRECTORY_PREFIX,
    SOURCE_PATH_BYTES_MAX,
};
use rift_error::{RiftError, errors};
use serde::Serialize;

/// `path` without the `\\?\` prefix Windows writes before a canonical drive path, the form
/// every output prints: `\\?\C:\work` and `C:\work` name one folder. Any other path is
/// unchanged, a verbatim network path and a path that is not Unicode included.
#[must_use]
pub fn without_verbatim_prefix(path: &Path) -> &Path {
    path.to_str()
        .and_then(|text| text.strip_prefix(r"\\?\"))
        .filter(|rest| {
            matches!(rest.as_bytes(), [drive, b':', b'\\', ..] if drive.is_ascii_alphabetic())
        })
        .map_or(path, Path::new)
}

/// Whether `path`, which a request names, may be resolved on disk, decided from its text alone.
///
/// On Windows a path can name a folder of another computer, and resolving it contacts that
/// computer. A path on a drive is resolved, and so is one on the network share of one of
/// `roots`, the folders already served; a relative path stays on the volume of the current
/// folder. Every other form is not resolved. Elsewhere a path names no computer, and every
/// path is resolved.
#[must_use]
pub fn may_resolve<'a>(path: &Path, roots: impl IntoIterator<Item = &'a Path>) -> bool {
    if !cfg!(windows) {
        return true;
    }
    match path_prefix(path) {
        Some(prefix) => may_resolve_prefix(prefix, roots.into_iter().filter_map(path_prefix)),
        None => !path.has_root(),
    }
}

/// [`may_resolve`] for a path that starts with `prefix`, beside roots that start with `roots`.
fn may_resolve_prefix<'a>(prefix: Prefix<'_>, roots: impl Iterator<Item = Prefix<'a>>) -> bool {
    if matches!(prefix, Prefix::Disk(_) | Prefix::VerbatimDisk(_)) {
        return true;
    }
    let Some((host, share)) = network_share(prefix) else {
        return false;
    };
    roots
        .filter_map(network_share)
        .any(|root| root.0.eq_ignore_ascii_case(host) && root.1.eq_ignore_ascii_case(share))
}

/// The host and the share `prefix` names; `None` for a prefix that names no network share.
fn network_share(prefix: Prefix<'_>) -> Option<(&OsStr, &OsStr)> {
    match prefix {
        Prefix::UNC(host, share) | Prefix::VerbatimUNC(host, share) => Some((host, share)),
        _ => None,
    }
}

/// The Windows prefix `path` starts with; `None` on every other platform.
fn path_prefix(path: &Path) -> Option<Prefix<'_>> {
    match path.components().next()? {
        Component::Prefix(prefix) => Some(prefix.kind()),
        _ => None,
    }
}

/// Whether one path component is a name no workspace read enters: `.git`, `.rift`, or `target`.
///
/// `.git` and `.rift` match in every ASCII case. A file system that ignores case keeps the
/// case a folder was created with, so a folder stored as `.Rift` holds the state written to
/// `.rift`. Git itself refuses to track `.git` in any case on every platform. `target` holds
/// build output, no credentials and no Rift state, and `Target` is an ordinary source folder,
/// so only its exact spelling matches.
#[must_use]
pub fn is_ignored_workspace_name(name: &OsStr) -> bool {
    name == "target"
        || name.eq_ignore_ascii_case(".git")
        || name.eq_ignore_ascii_case(RIFT_STATE_DIRECTORY)
}

/// Path vocabulary being validated.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PathKind {
    /// Workspace-relative filesystem path.
    Project,
    /// Location-relative source-catalog path.
    Source,
}

/// Reason a path is outside its domain.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PathViolation {
    /// Source paths cannot be empty.
    Empty,
    /// Path exceeds its UTF-8 byte limit.
    TooLong,
    /// Absolute paths cannot cross either boundary.
    Absolute,
    /// Dot segments make ownership ambiguous.
    DotSegment,
    /// Project paths cannot contain empty segments.
    EmptySegment,
    /// Backslashes are never canonical separators.
    Backslash,
    /// Control characters cannot name source.
    ControlCharacter,
    /// Project paths must use Unicode NFC.
    NonCanonicalUnicode,
    /// Project paths cannot address Rift state.
    RiftState,
}

/// Validated path below a workspace root.
#[derive(Debug, Clone)]
pub struct ProjectPath(Arc<str>, Option<Arc<str>>);

// The directory entry is evidence for disk reads. Only the served address is a key.
impl PartialEq for ProjectPath {
    fn eq(&self, other: &Self) -> bool {
        self.0 == other.0
    }
}
impl Eq for ProjectPath {}
impl Ord for ProjectPath {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.0.cmp(&other.0)
    }
}
impl PartialOrd for ProjectPath {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}
impl std::hash::Hash for ProjectPath {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        std::hash::Hash::hash(&self.0, state);
    }
}

impl get_size2::GetSize for ProjectPath {
    fn get_size(&self) -> usize {
        std::mem::size_of::<Self>().saturating_add(get_size2::GetSize::get_heap_size(self))
    }

    fn get_size_with_tracker<T: get_size2::GetSizeTracker>(&self, tracker: T) -> (usize, T) {
        let (heap, tracker) = get_size2::GetSize::get_heap_size_with_tracker(self, tracker);
        (std::mem::size_of::<Self>().saturating_add(heap), tracker)
    }

    fn get_heap_size_with_tracker<T: get_size2::GetSizeTracker>(&self, tracker: T) -> (usize, T) {
        let (bytes, tracker) = get_size2::GetSize::get_heap_size_with_tracker(&self.0, tracker);
        let bytes = bytes.saturating_add(2 * std::mem::size_of::<usize>());
        if let Some(stored) = &self.1 {
            let (extra, tracker) = get_size2::GetSize::get_heap_size_with_tracker(stored, tracker);
            return (
                bytes
                    .saturating_add(extra)
                    .saturating_add(2 * std::mem::size_of::<usize>()),
                tracker,
            );
        }
        (bytes, tracker)
    }
}

impl ProjectPath {
    /// Validates one project-relative path.
    ///
    /// Empty input names workspace root.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] for non-canonical or unsafe filesystem paths.
    pub fn new(value: impl Into<String>) -> Result<Self, RiftError> {
        let value = value.into();
        validate_project(&value)?;
        Ok(Self(Arc::from(value), None))
    }

    /// The project address of a listed file, retaining the spelling to use on disk.
    ///
    /// # Errors
    /// Refuses unsafe names and characters that normalize to an ASCII alias.
    pub fn from_stored(value: impl Into<String>) -> Result<Self, RiftError> {
        let value = value.into();
        let Some(served) = composed(&value) else {
            return Self::new(value);
        };
        if served
            .split('/')
            .zip(value.split('/'))
            .any(|(a, b)| a != b && a.is_ascii())
        {
            return Self::new(value);
        }
        let mut path = Self::new(served)?;
        path.1 = Some(Arc::from(value));
        Ok(path)
    }

    /// The directory entry, with slash separators, selected for this address.
    #[must_use]
    pub fn stored_name(&self) -> &str {
        self.1.as_deref().unwrap_or(self.as_str())
    }

    /// The text of `name`, the path of a stored file with `/` between its parts, when a
    /// project path can spell it. A stored name is one a file system or a commit holds.
    ///
    /// # Errors
    ///
    /// Returns the first folder of `name`, or the file, whose name keeps the path from being
    /// a project path.
    pub fn stored_text(name: &[u8]) -> Result<&str, UnservedName> {
        match std::str::from_utf8(name) {
            Ok(text) if validate_project(text).is_ok() => Ok(text),
            _ => Err(UnservedName::first_in(name)),
        }
    }

    /// Returns canonical project-relative text.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ProjectPath {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl AsRef<std::path::Path> for ProjectPath {
    fn as_ref(&self) -> &std::path::Path {
        std::path::Path::new(self.as_str())
    }
}

/// Lets an ordered map keyed by project path be probed by its text: the files below one
/// directory are the keys at or after its spelling with a trailing separator. Ordering,
/// equality, and hashing all derive from that same text, as the borrow requires.
impl Borrow<str> for ProjectPath {
    fn borrow(&self) -> &str {
        self.as_str()
    }
}

/// The first part of a stored path that no [`ProjectPath`] can spell. Every file at or below
/// it has no project path either.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnservedName {
    path: String,
    reason: String,
}

impl UnservedName {
    /// The first part of `name` that ends at a separator, or `name` itself, and is no
    /// project path.
    fn first_in(name: &[u8]) -> Self {
        let separators = name.iter().enumerate().filter(|(_, byte)| **byte == b'/');
        let parts = separators.map(|(end, _)| &name[..end]);
        for part in parts.filter(|part| !part.is_empty()) {
            if let Some(reason) = Self::reason_against(part) {
                return Self::of(part, reason);
            }
        }
        let reason = Self::reason_against(name).unwrap_or_default();
        Self::of(name, reason)
    }

    fn of(path: &[u8], reason: String) -> Self {
        let mut printed = String::with_capacity(path.len());
        for character in String::from_utf8_lossy(path).chars() {
            if character.is_control() {
                printed.extend(character.escape_default());
            } else {
                printed.push(character);
            }
        }
        Self {
            path: printed,
            reason,
        }
    }

    /// Why `name` is no project path; `None` for one that is.
    fn reason_against(name: &[u8]) -> Option<String> {
        match std::str::from_utf8(name) {
            Ok(text) => validate_project(text).err().map(|error| error.to_string()),
            Err(error) => Some(format!("path is not UTF-8: {error}")),
        }
    }

    /// The folder or file as a log prints it: control characters are escaped, and a
    /// replacement character stands for bytes that are not UTF-8.
    #[must_use]
    pub fn path(&self) -> &str {
        &self.path
    }

    /// The rule for project paths that the name breaks.
    #[must_use]
    pub fn reason(&self) -> &str {
        &self.reason
    }
}

/// The Unicode NFC form of `text`, or `None` when `text` is in that form.
#[must_use]
pub fn composed(text: &str) -> Option<String> {
    (!is_composed(text)).then(|| text.nfc().collect())
}

/// The Unicode NFD form of `text`, or `None` when `text` is in that form.
#[must_use]
pub fn decomposed(text: &str) -> Option<String> {
    let is_decomposed = text.is_ascii() || text.nfd().eq(text.chars());
    (!is_decomposed).then(|| text.nfd().collect())
}

fn is_composed(text: &str) -> bool {
    text.is_ascii() || text.chars().nfc().eq(text.chars())
}

/// Validated path relative to one source location.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SourcePath(Arc<str>);

impl get_size2::GetSize for SourcePath {
    fn get_size(&self) -> usize {
        std::mem::size_of::<Self>().saturating_add(get_size2::GetSize::get_heap_size(self))
    }

    fn get_size_with_tracker<T: get_size2::GetSizeTracker>(&self, tracker: T) -> (usize, T) {
        let (heap, tracker) = get_size2::GetSize::get_heap_size_with_tracker(self, tracker);
        (std::mem::size_of::<Self>().saturating_add(heap), tracker)
    }

    fn get_heap_size_with_tracker<T: get_size2::GetSizeTracker>(&self, tracker: T) -> (usize, T) {
        rift_protocol::retained_arc_material(&self.0, tracker, |_, tracker| (0, tracker))
    }
}

impl SourcePath {
    /// Validates one catalog-relative source path.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] for empty, absolute, ambiguous, or oversized paths.
    pub fn new(value: impl Into<String>) -> Result<Self, RiftError> {
        let value = value.into();
        validate_common(&value, PathKind::Source, SOURCE_PATH_BYTES_MAX)?;
        if value.is_empty() {
            return errors::core::path_empty().path_kind("source").fail();
        }
        Ok(Self(Arc::from(value)))
    }

    pub(crate) fn from_project(path: &ProjectPath) -> Result<Self, RiftError> {
        let value = path.as_str();
        if value.is_empty() {
            return errors::core::path_empty().path_kind("source").fail();
        }
        if value.len() > SOURCE_PATH_BYTES_MAX {
            return errors::core::path_too_long().path_kind("source").fail();
        }
        Ok(Self(Arc::clone(&path.0)))
    }

    /// Returns location-relative path text.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for SourcePath {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

fn validate_project(value: &str) -> Result<(), RiftError> {
    validate_common(value, PathKind::Project, PROJECT_PATH_BYTES_MAX)?;
    if !is_composed(value) {
        return errors::core::path_non_canonical_unicode()
            .path_kind("project")
            .fail();
    }
    if value == RIFT_STATE_DIRECTORY || value.starts_with(RIFT_STATE_DIRECTORY_PREFIX) {
        return errors::core::path_rift_state().path_kind("project").fail();
    }
    if value.split('/').any(str::is_empty) && !value.is_empty() {
        return errors::core::path_empty_segment()
            .path_kind("project")
            .fail();
    }
    Ok(())
}

fn validate_common(value: &str, kind: PathKind, bytes_max: usize) -> Result<(), RiftError> {
    match path_violation(value, bytes_max) {
        Some(violation) => {
            let path_kind = match kind {
                PathKind::Project => "project",
                PathKind::Source => "source",
            };
            match violation {
                PathViolation::Empty => errors::core::path_empty().path_kind(path_kind).fail(),
                PathViolation::TooLong => errors::core::path_too_long().path_kind(path_kind).fail(),
                PathViolation::Absolute => {
                    errors::core::path_absolute().path_kind(path_kind).fail()
                }
                PathViolation::DotSegment => {
                    errors::core::path_dot_segment().path_kind(path_kind).fail()
                }
                PathViolation::EmptySegment => errors::core::path_empty_segment()
                    .path_kind(path_kind)
                    .fail(),
                PathViolation::Backslash => {
                    errors::core::path_backslash().path_kind(path_kind).fail()
                }
                PathViolation::ControlCharacter => errors::core::path_control_character()
                    .path_kind(path_kind)
                    .fail(),
                PathViolation::NonCanonicalUnicode => errors::core::path_non_canonical_unicode()
                    .path_kind(path_kind)
                    .fail(),
                PathViolation::RiftState => {
                    errors::core::path_rift_state().path_kind(path_kind).fail()
                }
            }
        }
        None => Ok(()),
    }
}

/// Classifies one path value against the rules every path kind shares. Arms
/// are ordered by precedence: the first matching rule names the violation.
fn path_violation(value: &str, bytes_max: usize) -> Option<PathViolation> {
    match value.as_bytes() {
        bytes if bytes.len() > bytes_max => Some(PathViolation::TooLong),
        [b'/', ..] => Some(PathViolation::Absolute),
        [drive, b':', ..] if drive.is_ascii_alphabetic() => Some(PathViolation::Absolute),
        bytes if bytes.contains(&b'\\') => Some(PathViolation::Backslash),
        _ if value.chars().any(char::is_control) => Some(PathViolation::ControlCharacter),
        _ if value.split('/').any(is_dot_segment) => Some(PathViolation::DotSegment),
        _ => None,
    }
}

// Explicit match: the equivalent `matches!` trips `clippy::match_like_matches_macro` needlessly.
#[allow(clippy::match_like_matches_macro)]
fn is_dot_segment(segment: &str) -> bool {
    match segment {
        "." | ".." => true,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;
    use std::hash::{Hash as _, Hasher as _};
    use std::path::{Path, Prefix};

    use super::{
        ProjectPath, SourcePath, composed, decomposed, is_ignored_workspace_name, may_resolve,
        may_resolve_prefix, without_verbatim_prefix,
    };

    #[test]
    fn a_path_is_resolved_on_a_drive_and_on_the_share_of_a_root() {
        let host = OsStr::new("server");
        let share = OsStr::new("projects");
        let other = OsStr::new("other");
        let drive = [Prefix::VerbatimDisk(b'C')];
        let served = Prefix::VerbatimUNC(host, share);
        let network = [Prefix::VerbatimDisk(b'C'), served];
        let typed = [Prefix::UNC(OsStr::new("SERVER"), OsStr::new("Projects"))];
        let cases: [(Prefix<'_>, &[Prefix<'_>], bool); 10] = [
            (Prefix::Disk(b'D'), &drive, true),
            (Prefix::VerbatimDisk(b'D'), &network, true),
            (Prefix::UNC(host, share), &network, true),
            (Prefix::VerbatimUNC(host, share), &typed, true),
            (Prefix::UNC(host, share), &drive, false),
            (Prefix::UNC(host, share), &[], false),
            (Prefix::UNC(other, share), &network, false),
            (Prefix::UNC(host, other), &network, false),
            (Prefix::DeviceNS(OsStr::new("UNC")), &network, false),
            (Prefix::Verbatim(OsStr::new("Volume")), &network, false),
        ];
        for (prefix, roots, resolved) in cases {
            assert_eq!(
                may_resolve_prefix(prefix, roots.iter().copied()),
                resolved,
                "{prefix:?} beside {roots:?}"
            );
        }
    }

    #[test]
    fn a_path_without_a_prefix_is_resolved_when_relative_or_outside_windows() {
        assert!(may_resolve(Path::new("agent-a"), []));
        assert_eq!(
            may_resolve(Path::new("/work/example-project"), []),
            !cfg!(windows)
        );
    }

    #[test]
    fn a_verbatim_drive_path_has_its_ordinary_form_and_other_paths_stay() {
        for (path, printed) in [
            (r"\\?\C:\work\example-project", r"C:\work\example-project"),
            (r"\\?\d:\", r"d:\"),
            (r"C:\work", r"C:\work"),
            (r"\\?\UNC\server\share", r"\\?\UNC\server\share"),
            (r"\\?\C:", r"\\?\C:"),
            ("/work/example-project", "/work/example-project"),
        ] {
            assert_eq!(
                without_verbatim_prefix(std::path::Path::new(path)),
                std::path::Path::new(printed)
            );
        }
    }

    #[test]
    fn git_and_rift_folders_are_ignored_in_every_case_and_target_as_written() {
        for (name, ignored) in [
            (".git", true),
            (".GIT", true),
            (".Git", true),
            (".rift", true),
            (".Rift", true),
            ("target", true),
            ("Target", false),
            (".gitignore", false),
            ("git", false),
            ("rift.toml", false),
        ] {
            assert_eq!(
                is_ignored_workspace_name(std::ffi::OsStr::new(name)),
                ignored,
                "{name}"
            );
        }
    }

    #[test]
    fn cloned_paths_share_text_and_keep_value_semantics() {
        let project = ProjectPath::new("src/lib.rs").expect("valid project path");
        let project_clone = project.clone();
        assert!(std::sync::Arc::ptr_eq(&project.0, &project_clone.0));
        assert_eq!(project, project_clone);
        assert!(project < ProjectPath::new("src/main.rs").expect("valid project path"));
        assert_eq!(project.to_string(), "src/lib.rs");
        assert_eq!(
            AsRef::<std::path::Path>::as_ref(&project),
            std::path::Path::new("src/lib.rs")
        );
        assert!(ProjectPath::new("src/../lib.rs").is_err());

        let mut project_hash = std::collections::hash_map::DefaultHasher::new();
        project.hash(&mut project_hash);
        let mut clone_hash = std::collections::hash_map::DefaultHasher::new();
        project_clone.hash(&mut clone_hash);
        assert_eq!(project_hash.finish(), clone_hash.finish());

        let source = SourcePath::new("serde/src/lib.rs").expect("valid source path");
        let source_clone = source.clone();
        assert!(std::sync::Arc::ptr_eq(&source.0, &source_clone.0));
        assert_eq!(source, source_clone);
        assert_eq!(source.to_string(), "serde/src/lib.rs");
        assert!(SourcePath::new("").is_err());
    }

    #[test]
    fn project_path_accepts_root_and_canonical_unicode() {
        assert_eq!(
            ProjectPath::new("")
                .expect("workspace root is valid")
                .to_string(),
            String::new()
        );
        assert_eq!(
            ProjectPath::new("src/caf\u{e9}.rs")
                .expect("canonical unicode path is valid")
                .to_string(),
            String::from("src/caf\u{e9}.rs")
        );
    }

    #[test]
    fn project_path_rejects_every_filesystem_boundary() {
        let cases = [
            ("/src/lib.rs", "rift.core.path_absolute"),
            ("C:/src/lib.rs", "rift.core.path_absolute"),
            ("C:src/lib.rs", "rift.core.path_absolute"),
            ("src/../lib.rs", "rift.core.path_dot_segment"),
            ("src//lib.rs", "rift.core.path_empty_segment"),
            ("src\\lib.rs", "rift.core.path_backslash"),
            ("src/line\n.rs", "rift.core.path_control_character"),
            ("src/cafe\u{301}.rs", "rift.core.path_non_canonical_unicode"),
            (".rift/index.db", "rift.core.path_rift_state"),
        ];

        for (value, expected_slug) in cases {
            let error = ProjectPath::new(value).expect_err("fixture must be rejected");
            assert_eq!(error.slug().as_str(), expected_slug);
        }
    }

    #[test]
    fn a_stored_name_is_its_text_or_names_the_first_part_no_project_path_spells() {
        for name in ["", "lib.rs", "src/caf\u{e9}.rs", "src/a b/c:d.rs"] {
            assert_eq!(ProjectPath::stored_text(name.as_bytes()), Ok(name));
        }
        let long = format!("src/{}/lib.rs", "a".repeat(1_000));
        let cases: [(&[u8], &str, &str); 8] = [
            (b"src/bad\\dir/a/b.rs", "src/bad\\dir", "backslash"),
            (b"src/a\tb/c.rs", "src/a\\tb", "control character"),
            (b"src/line\n.rs", "src/line\\n.rs", "control character"),
            (b"c:notes.py", "c:notes.py", "absolute"),
            (b"ok/\xff/a\\b.rs", "ok/\u{fffd}", "not UTF-8"),
            (b"src//lib.rs", "src/", "empty"),
            ("cafe\u{301}/a.rs".as_bytes(), "cafe\u{301}", "NFC"),
            (long.as_bytes(), &long[..1_004], "byte limit"),
        ];
        for (name, part, reason) in cases {
            let unserved = ProjectPath::stored_text(name).expect_err("no project path spells it");
            assert_eq!(unserved.path(), part);
            assert!(unserved.reason().contains(reason), "{}", unserved.reason());
        }
    }

    #[test]
    fn composed_answers_only_for_text_in_another_form() {
        assert_eq!(composed("src/lib.rs"), None);
        assert_eq!(composed("caf\u{e9}.rs"), None);
        assert_eq!(composed("cafe\u{301}.rs").as_deref(), Some("caf\u{e9}.rs"));
    }

    #[test]
    fn decomposed_answers_only_for_text_in_another_form() {
        assert_eq!(decomposed("src/lib.rs"), None);
        assert_eq!(decomposed("cafe\u{301}.rs"), None);
        assert_eq!(
            decomposed("caf\u{e9}.rs").as_deref(),
            Some("cafe\u{301}.rs")
        );
    }

    #[test]
    fn project_path_counts_utf8_bytes() {
        assert!(ProjectPath::new("a".repeat(1_000)).is_ok());
        let value = "\u{e9}".repeat(501);
        assert_eq!(
            ProjectPath::new(value).map_err(|error| error.slug().as_str()),
            Err("rift.core.path_too_long")
        );
    }

    #[test]
    fn source_path_preserves_non_project_catalog_names() {
        assert_eq!(
            SourcePath::new("serde/1.0.197/src//lib.rs")
                .expect("source catalog path allows repeated separators")
                .to_string(),
            String::from("serde/1.0.197/src//lib.rs")
        );
        assert_eq!(
            SourcePath::new("").map_err(|error| error.slug().as_str()),
            Err("rift.core.path_empty")
        );
        assert_eq!(
            SourcePath::new("../outside.rs").map_err(|error| error.slug().as_str()),
            Err("rift.core.path_dot_segment")
        );
        assert!(SourcePath::new("a".repeat(4_096)).is_ok());
        assert!(SourcePath::new("é".repeat(2_048)).is_ok());
        assert_eq!(
            SourcePath::new("a".repeat(4_097)).map_err(|error| error.slug().as_str()),
            Err("rift.core.path_too_long")
        );
        assert_eq!(
            SourcePath::new("é".repeat(2_049)).map_err(|error| error.slug().as_str()),
            Err("rift.core.path_too_long")
        );
        for value in [
            "/absolute.rs",
            "C:/absolute.rs",
            "C:relative.rs",
            "dir\\file.rs",
            "dir/line\n.rs",
        ] {
            assert!(SourcePath::new(value).is_err(), "value={value:?}");
        }
    }

    #[test]
    fn path_error_uses_registry_explanation() {
        let error = ProjectPath::new("../outside").expect_err("dot segment is invalid");
        assert_eq!(
            error.to_string(),
            "project path contains a dot segment; \
             use a workspace-relative path with `/` separators and no `.` or `..` components"
        );
    }

    #[test]
    fn path_error_display_covers_project_and_source_kinds() {
        let project_error = ProjectPath::new("../outside").expect_err("dot segment is invalid");
        assert_eq!(
            project_error.to_string(),
            "project path contains a dot segment; \
             use a workspace-relative path with `/` separators and no `.` or `..` components"
        );

        let source_error = SourcePath::new("").expect_err("empty source path is invalid");
        assert_eq!(
            source_error.to_string(),
            "source path is empty; \
             use a workspace-relative path with `/` separators and no `.` or `..` components"
        );
    }
}

#[cfg(test)]
mod retained_path_material_tests {
    use super::SourcePath;
    use get_size2::{GetSize, StandardTracker};

    #[test]
    fn retained_source_paths_charge_shared_allocation_once() {
        let value = SourcePath::new("src/lib.rs").expect("validated source value");
        let cloned = value.clone();
        let (first, tracker) = value.get_heap_size_with_tracker(StandardTracker::new());
        assert_eq!(first, value.0.len() + 2 * std::mem::size_of::<usize>());
        let (second, tracker) = cloned.get_heap_size_with_tracker(tracker);
        assert_eq!(second, 0, "one shared allocation is counted once");
        let (total, _) = cloned.get_size_with_tracker(tracker);
        assert_eq!(total, std::mem::size_of::<SourcePath>());
    }
}
