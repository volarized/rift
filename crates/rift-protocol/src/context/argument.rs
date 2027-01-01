//! The context argument: what a tool reads, as `key=value` pairs joined by `&`.

use std::fmt;
use std::str::FromStr;

use percent_encoding::{AsciiSet, CONTROLS, percent_decode_str, utf8_percent_encode};
use rift_error::{RiftError, errors, shown::excerpt};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::identity::valid_registration_name;

/// Longest context argument the wire accepts, in bytes.
pub const CONTEXT_BYTES_MAX: usize = 8_192;

/// Keys of the context argument, in the order a context is written.
pub const CONTEXT_KEYS: [&str; 6] = [
    WORKTREE_KEY,
    REVISION_KEY,
    STAGED_KEY,
    PACKAGE_KEY,
    PROJECT_KEY,
    PROFILE_KEY,
];

/// Note that ends a context line naming the main worktree.
pub const MAIN_WORKTREE_NOTE: &str = "(main worktree)";

/// Description of the context argument in every tool schema.
pub const CONTEXT_DESCRIPTION: &str = "What to read, as `key=value` pairs joined by `&`. Required when the repository has more than one checkout: start with `worktree=` and the worktree name or the folder you work in. With one checkout, the default is its live files. Examples: `worktree=agent-a`, `revision=main`, `worktree=agent-a&revision=HEAD~1`, `package=pkg:cargo/serde@1.0.228`, `project=docs-site`. `revision` reads commits only; live files come from `worktree`. Each answer repeats the context it read.";

const WORKTREE_KEY: &str = "worktree";
const REVISION_KEY: &str = "revision";
const STAGED_KEY: &str = "staged";
const PACKAGE_KEY: &str = "package";
const PROJECT_KEY: &str = "project";
const PROFILE_KEY: &str = "profile";

/// Spelling of the served project, as a source address writes it.
const SERVED_PROJECT: &str = "local";

/// Spelling of the main worktree.
const MAIN_WORKTREE: &str = ".";

/// Prefixes of the references Git keeps for each worktree, below `refs/`.
const WORKTREE_REFERENCES: [&str; 3] = ["bisect/", "worktree/", "rewritten/"];

/// Label in front of a context line in an answer.
const LINE_LABEL: &str = "context:";

/// Scheme of a Package URL.
const PACKAGE_URL_SCHEME: &str = "pkg:";

/// Bytes a written value percent-encodes, as in a URL. A space is encoded so a value never
/// ends in the whitespace or the note that parsing strips from a copied line.
const VALUE_ESCAPE_SET: &AsciiSet = &CONTROLS.add(b' ').add(b'&').add(b'=').add(b'#').add(b'%');

/// The worktree a context names.
#[derive(Clone, Debug, Default, Eq, Hash, PartialEq)]
pub enum Worktree {
    /// The main worktree, written `.`: the default.
    #[default]
    Main,
    /// A Git worktree by its name, such as `agent-a`.
    Name(String),
    /// A file or folder path. Resolution requires an absolute path inside a worktree.
    Path(String),
}

impl Worktree {
    /// Classify a literal selector after any transport-specific decoding.
    #[must_use]
    pub fn parse(value: &str) -> Self {
        if value == MAIN_WORKTREE {
            return Self::Main;
        }
        if std::path::Path::new(value).is_absolute() || value.contains(['/', '\\']) || value == ".."
        {
            return Self::Path(value.to_owned());
        }
        Self::Name(value.to_owned())
    }

    /// The worktree as a context writes it: `.`, a Git worktree name, or a path.
    #[must_use]
    pub fn as_str(&self) -> &str {
        match self {
            Self::Main => MAIN_WORKTREE,
            Self::Name(value) | Self::Path(value) => value,
        }
    }
}

/// A release of a dependency, as a Package URL: `pkg:cargo/serde@1.0.228`.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct PackageUrl {
    manager: String,
    name: String,
    version: String,
}

impl PackageUrl {
    fn parse(value: &str) -> Result<Self, RiftError> {
        let refused = || invalid(PACKAGE_KEY, "package_url");
        let rest = value.strip_prefix(PACKAGE_URL_SCHEME).ok_or_else(refused)?;
        if rest.contains(['?', '#']) {
            return Err(refused());
        }
        let (manager, rest) = rest.split_once('/').ok_or_else(refused)?;
        let (name, version) = rest.rsplit_once('@').ok_or_else(refused)?;
        let manager_valid = manager
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_lowercase)
            && manager.bytes().all(|byte| {
                byte.is_ascii_lowercase() || byte.is_ascii_digit() || b".+-".contains(&byte)
            });
        let name_valid = !name.is_empty() && name.split('/').all(|segment| !segment.is_empty());
        if !manager_valid || !name_valid || version.is_empty() || version.contains('/') {
            return Err(refused());
        }
        Ok(Self {
            manager: manager.to_owned(),
            name: name.to_owned(),
            version: version.to_owned(),
        })
    }

    /// Package URL type, such as `cargo`, `npm` or `pypi`.
    #[must_use]
    pub fn manager(&self) -> &str {
        &self.manager
    }

    /// Package name, with its namespace when the type has one, such as `@scope/name`.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Release version.
    #[must_use]
    pub fn version(&self) -> &str {
        &self.version
    }
}

impl fmt::Display for PackageUrl {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "{PACKAGE_URL_SCHEME}{}/{}@{}",
            self.manager, self.name, self.version
        )
    }
}

/// What one tool call reads: the parsed context argument.
///
/// A key left out takes its default: the main worktree, its live files, the locked version
/// of each dependency, the served project and no profile. `project=local` is the served
/// project and is not written. Written, the context spells the default worktree as
/// `worktree=.`, and a context naming the main worktree ends with [`MAIN_WORKTREE_NOTE`].
/// Every accepted context writes a line that parses back to the same context.
#[derive(Clone, Debug, Default, Eq, Hash, PartialEq)]
pub struct ReadContext {
    worktree: Worktree,
    revision: Option<String>,
    staged: bool,
    package: Option<PackageUrl>,
    project: Option<String>,
    profile: Option<String>,
}

impl ReadContext {
    /// Parses a context argument, or a context line copied from an answer.
    ///
    /// A leading `context:` and a trailing ` (main worktree)` are accepted, so a copied
    /// line reads the same worktree or branch. Spaces beside `&` and `=` are left out: a
    /// written value holds each of its own spaces as `%20`.
    ///
    /// # Errors
    /// Returns `context_key_unknown` with the list of keys for a key that does not exist,
    /// `context_staged_with_revision` for `staged=true` with `revision`,
    /// `context_revision_range` for a revision that is not one commit, and
    /// `context_invalid` naming the key for any other malformed pair or value, or naming
    /// `context` when the context or its written line is longer than [`CONTEXT_BYTES_MAX`].
    pub fn parse(value: &str) -> Result<Self, RiftError> {
        if value.len() > CONTEXT_BYTES_MAX {
            return Err(invalid("context", "length"));
        }
        let value = value.trim();
        let value = value
            .strip_prefix(LINE_LABEL)
            .map_or(value, str::trim_start);
        let noted = value.strip_suffix(MAIN_WORKTREE_NOTE).map(str::trim_end);
        let value = noted.unwrap_or(value);
        let mut context = Self::default();
        if value.is_empty() {
            return Ok(context);
        }
        let mut seen = [false; CONTEXT_KEYS.len()];
        for pair in written_pairs(value) {
            let (key, encoded) = pair.map_err(|pair| invalid(pair, "pair"))?;
            let index = CONTEXT_KEYS
                .iter()
                .position(|known| *known == key)
                .ok_or_else(|| unknown_key(key))?;
            if std::mem::replace(&mut seen[index], true) {
                return Err(invalid(key, "duplicate"));
            }
            let decoded = percent_decode_str(encoded)
                .decode_utf8()
                .map_err(|_| invalid(key, "encoding"))?;
            context.accept(key, &decoded)?;
        }
        if noted.is_some() && !context.reads_main_worktree() {
            return Err(invalid(WORKTREE_KEY, "main_worktree_note"));
        }
        if context.staged && context.revision.is_some() {
            return Err(errors::server::context_staged_with_revision().error());
        }
        if context.to_string().len() > CONTEXT_BYTES_MAX {
            return Err(invalid("context", "length"));
        }
        Ok(context)
    }

    fn accept(&mut self, key: &str, value: &str) -> Result<(), RiftError> {
        if value.is_empty() {
            return Err(invalid(key, "empty"));
        }
        if value.chars().any(char::is_control) {
            return Err(invalid(key, "control"));
        }
        match key {
            WORKTREE_KEY => self.worktree = Worktree::parse(value),
            REVISION_KEY => {
                accept_revision(value)?;
                self.revision = Some(value.to_owned());
            }
            STAGED_KEY => {
                self.staged = match value {
                    "true" => true,
                    "false" => false,
                    _ => return Err(invalid(key, "boolean")),
                };
            }
            PACKAGE_KEY => self.package = Some(PackageUrl::parse(value)?),
            PROJECT_KEY if value == SERVED_PROJECT => self.project = None,
            PROJECT_KEY if valid_registration_name(value) => {
                self.project = Some(value.to_owned());
            }
            PROJECT_KEY => return Err(invalid(key, "project_name")),
            PROFILE_KEY if valid_registration_name(value) => {
                self.profile = Some(value.to_owned());
            }
            PROFILE_KEY => return Err(invalid(key, "profile_name")),
            _ => return Err(unknown_key(key)),
        }
        Ok(())
    }

    /// Whether the written context `value` reads what each worktree has for itself and names
    /// no worktree: the live or the staged files, or a revision such as `HEAD`. A branch, a
    /// tag, a commit id and a package mean the same in every worktree.
    ///
    /// A parsed context that names no worktree reads the main one, so only the written context
    /// tells the two apart. `false` for a context [`Self::parse`] refuses.
    #[must_use]
    pub fn lacks_worktree(value: &str) -> bool {
        Self::search_lacks_worktree(value)
            && Self::parse(value).is_ok_and(|context| context.package.is_none())
    }

    /// [`Self::lacks_worktree`] for a search, which reads the live files of the project also
    /// under a package: a context that names only a package names no worktree for them.
    #[must_use]
    pub fn search_lacks_worktree(value: &str) -> bool {
        let Ok(context) = Self::parse(value) else {
            return false;
        };
        context.revision.as_deref().is_none_or(is_worktree_revision) && !Self::names_worktree(value)
    }

    /// Whether the written context `value` names a worktree, by its key or by the
    /// [`MAIN_WORKTREE_NOTE`] of a copied line.
    #[must_use]
    pub fn names_worktree(value: &str) -> bool {
        let value = value.trim();
        let pairs = value
            .strip_prefix(LINE_LABEL)
            .map_or(value, str::trim_start);
        value.ends_with(MAIN_WORKTREE_NOTE)
            || written_pairs(pairs)
                .flatten()
                .any(|(key, _)| key == WORKTREE_KEY)
    }

    /// The worktree the context names. Absent, the main worktree.
    #[must_use]
    pub const fn worktree(&self) -> &Worktree {
        &self.worktree
    }

    /// The branch, tag or commit the context names, as Git takes it. Absent, the live files.
    #[must_use]
    pub fn revision(&self) -> Option<&str> {
        self.revision.as_deref()
    }

    /// Whether the context reads the staged files.
    #[must_use]
    pub const fn staged(&self) -> bool {
        self.staged
    }

    /// The release of a dependency the context names. Absent, the locked version.
    #[must_use]
    pub const fn package(&self) -> Option<&PackageUrl> {
        self.package.as_ref()
    }

    /// The registered project the context names. Absent, the served project.
    #[must_use]
    pub fn project(&self) -> Option<&str> {
        self.project.as_deref()
    }

    /// The profile the context names, a profile of the project it names.
    #[must_use]
    pub fn profile(&self) -> Option<&str> {
        self.profile.as_deref()
    }

    /// The same context with the worktree a resolver established.
    #[must_use]
    pub fn with_worktree(mut self, worktree: Worktree) -> Self {
        self.worktree = worktree;
        self
    }

    /// The same context without its project and profile, as the backend serving that
    /// project or profile reads it.
    #[must_use]
    pub fn without_owner(mut self) -> Self {
        self.project = None;
        self.profile = None;
        self
    }

    /// The same context without its project, as a read inside that project's repository
    /// takes it.
    #[must_use]
    pub fn without_project(mut self) -> Self {
        self.project = None;
        self
    }

    /// The same context with the registered project `project`, as the proxy names a
    /// project it routed to the backend that serves it. `None` is the served project.
    #[must_use]
    pub fn with_project(mut self, project: Option<&str>) -> Self {
        self.project = project.map(str::to_owned);
        self
    }

    /// The same context with `profile`, as the proxy names a profile it routed to the
    /// backend that serves it.
    #[must_use]
    pub fn with_profile(mut self, profile: Option<&str>) -> Self {
        self.profile = profile.map(str::to_owned);
        self
    }

    /// Whether the context names the main worktree, absent or `.`.
    #[must_use]
    pub fn reads_main_worktree(&self) -> bool {
        self.worktree == Worktree::Main
    }

    /// The written value, without the note: `worktree=.&revision=main`.
    #[must_use]
    pub fn value(&self) -> String {
        let mut written = format!("{WORKTREE_KEY}={}", encode(self.worktree.as_str()));
        let mut push = |key: &str, value: &str| {
            written.push('&');
            written.push_str(key);
            written.push('=');
            written.push_str(&encode(value));
        };
        if let Some(revision) = &self.revision {
            push(REVISION_KEY, revision);
        }
        if self.staged {
            push(STAGED_KEY, "true");
        }
        if let Some(package) = &self.package {
            push(PACKAGE_KEY, &package.to_string());
        }
        if let Some(project) = &self.project {
            push(PROJECT_KEY, project);
        }
        if let Some(profile) = &self.profile {
            push(PROFILE_KEY, profile);
        }
        written
    }
}

/// Writes the context as an answer names it: `worktree=.&revision=main (main worktree)`.
impl fmt::Display for ReadContext {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.value())?;
        if self.reads_main_worktree() {
            write!(formatter, " {MAIN_WORKTREE_NOTE}")?;
        }
        Ok(())
    }
}

impl FromStr for ReadContext {
    type Err = RiftError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::parse(value)
    }
}

impl Serialize for ReadContext {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.value())
    }
}

impl<'de> Deserialize<'de> for ReadContext {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = String::deserialize(deserializer)?;
        Self::parse(&value).map_err(serde::de::Error::custom)
    }
}

impl schemars::JsonSchema for ReadContext {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "Context".into()
    }

    fn json_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
        schemars::json_schema!({
            "type": "string",
            "maxLength": CONTEXT_BYTES_MAX,
            "description": CONTEXT_DESCRIPTION,
        })
    }
}

/// The key and the encoded value of each pair in `value`, without the spaces around them. A
/// part without `=` is an error that holds the part.
fn written_pairs(value: &str) -> impl Iterator<Item = Result<(&str, &str), &str>> {
    value.split('&').map(|pair| {
        let pair = pair.trim();
        pair.split_once('=')
            .map(|(key, encoded)| (key.trim_end(), encoded.trim_start()))
            .ok_or(pair)
    })
}

/// Whether `revision` names what each worktree has for itself, by its text alone: `HEAD` and
/// Git's other names in capitals such as `ORIG_HEAD`, `@` and every name that starts with it,
/// and a reference Git keeps for one worktree, with `refs/` or without. A branch named like
/// one of them, such as `RELEASE` or `worktree/kept`, counts as such a name, since Git looks
/// for that name first; `refs/heads/worktree/kept` names the branch.
fn is_worktree_revision(revision: &str) -> bool {
    let name = revision.split(['~', '^']).next().unwrap_or_default();
    let name = name.split("@{").next().unwrap_or_default();
    let reference = name.strip_prefix("refs/").unwrap_or(name);
    let capitals = !name.is_empty()
        && name
            .bytes()
            .all(|byte| byte.is_ascii_uppercase() || byte == b'_');
    capitals
        || revision.starts_with('@')
        || WORKTREE_REFERENCES
            .iter()
            .any(|prefix| reference.starts_with(prefix))
}

/// Refuses the revision forms Git expands into more than one commit: `a..b`, `a...b`,
/// `^a`, `a^@`, `a^!` and `a^-` or `a^-<n>`.
fn accept_revision(value: &str) -> Result<(), RiftError> {
    let parent_exclusion = value
        .rsplit_once("^-")
        .is_some_and(|(_, parent)| parent.bytes().all(|byte| byte.is_ascii_digit()));
    let range = value.contains("..")
        || value.starts_with('^')
        || value.ends_with("^@")
        || value.ends_with("^!")
        || parent_exclusion;
    if range {
        return Err(errors::server::context_revision_range()
            .revision(excerpt(value))
            .error());
    }
    Ok(())
}

fn encode(value: &str) -> String {
    utf8_percent_encode(value, VALUE_ESCAPE_SET).to_string()
}

fn unknown_key(key: &str) -> RiftError {
    errors::server::context_key_unknown()
        .key(excerpt(key))
        .keys(CONTEXT_KEYS.join(", "))
        .error()
}

fn invalid(key: &str, violation: &str) -> RiftError {
    errors::server::context_invalid()
        .key(excerpt(key))
        .violation(violation)
        .error()
}
