//! Model of the server lock file `.rift/server.json`.
//!
//! `rift server` writes the lock after it binds its port and before it serves
//! requests, and holds an exclusive file lock on it for its lifetime. A
//! `rift mcp` proxy reads the file to reach the workspace's server; a file
//! that fails [`ServerLock::validate`] is stale, and the next starter
//! replaces it.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

use crate::configuration::ServerConfiguration;
use crate::identity::SymbolNamespace;

mod context;

/// The lowest port of the default serving range, used when `rift.toml`
/// selects no port.
pub const SERVER_PORT_MIN: u16 = 12_000;
/// The highest port of the default serving range.
pub const SERVER_PORT_MAX: u16 = 13_000;
/// The lowest port any workspace may select: below it, binding needs
/// privileges the server never holds.
pub const SERVER_PORT_FLOOR: u16 = 1_024;
/// The lock file's name under the `.rift` state directory.
pub const SERVER_LOCK_FILE_NAME: &str = "server.json";
/// The folder below the operator's `~/.rift` holding one registration per running server.
pub const SERVER_REGISTRY_DIRECTORY: &str = "servers";

/// One running server's entry in `~/.rift/servers/`, written once the server listens and
/// removed when it stops, so `rift server list` finds every server on the machine.
///
/// A registration is current while the lock document at `lock` names the same `pid` and
/// `port`; any other registration is stale.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ServerRegistration {
    /// Process id of the serving `rift server`.
    pub pid: u32,
    /// Loopback TCP port the server listens on.
    pub port: u16,
    /// Exact identity of the serving process.
    pub identity: ProductIdentity,
    /// Canonical root the server serves: a workspace, or a repository's authority root.
    pub root: PathBuf,
    /// Whether one process serves the repository's workspaces.
    pub repository: bool,
    /// The lock document the server published.
    pub lock: PathBuf,
    /// The folders holding the server's state, whose summed size is its disk use.
    pub state_paths: Vec<PathBuf>,
}

/// What a server's status request answers.
#[derive(Clone, Copy, Debug, Deserialize, JsonSchema, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ServerStatus {
    /// Current index publication and explicit sync progress for the served workspace.
    pub index: Option<ServerIndexStatus>,
    /// The server's work at the time of the request.
    pub tasks: ServerTasks,
    /// Sampled server footprint and resident memory of language server process trees.
    pub memory_bytes: Option<u64>,
    /// Memory budget in bytes from `server.limits.memory`.
    pub memory_limit_bytes: u64,
    /// Workspaces a repository server holds now, one per worktree it keeps open; absent
    /// for a server that serves one workspace.
    pub held_workspaces: Option<u64>,
}

/// Current index preparation or sync progress, read without starting work.
#[derive(Clone, Copy, Debug, Default, Deserialize, JsonSchema, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ServerIndexStatus {
    /// Whether source preparation, a rebuild, or an explicit sync remains in progress.
    pub indexing: bool,
    /// Files prepared so far, when the publication carries preparation progress.
    pub prepared: Option<u64>,
    /// Selected files, once discovery has finished.
    pub total: Option<u64>,
    /// Latest progress event of an explicit sync, while it runs.
    pub step: Option<IndexSyncStep>,
    /// What the index work does now, while it runs.
    pub phase: Option<IndexPhase>,
    /// Files prepared per second over the server's recent progress window, once the window
    /// holds progress.
    pub files_per_second: Option<u64>,
    /// Seconds until every selected file is prepared at the recent rate, once the total is
    /// known and the rate is positive.
    pub remaining_seconds: Option<u64>,
    /// Symbols counted so far while the index work runs, once any were counted.
    pub symbols: Option<u64>,
    /// Edges of the last assembled part of the index while the work runs, once one was
    /// assembled.
    pub edges: Option<u64>,
}

impl ServerIndexStatus {
    /// The index work as an operator reads it, with `number` spelling the counts: the phase
    /// with its file progress, the recent rate, the time left at that rate, and the last
    /// completed sync step, as in `preparing 512/2,944 files, 38 files/s, ~1m 04s`.
    #[must_use]
    pub fn progress_text(&self, number: fn(u64) -> String) -> String {
        let phase = self.phase.map_or("indexing", |phase| match phase {
            IndexPhase::Discovering => "discovering",
            IndexPhase::Preparing => "preparing",
            IndexPhase::Assembling => "assembling",
            IndexPhase::Publishing => "publishing",
        });
        let mut parts = vec![match (self.prepared, self.total) {
            (Some(prepared), Some(total)) => {
                format!("{phase} {}/{} files", number(prepared), number(total))
            }
            (Some(prepared), None) => format!("{phase} {} files", number(prepared)),
            (None, _) => phase.to_owned(),
        }];
        match self.files_per_second {
            Some(0) => parts.push("<1 files/s".to_owned()),
            Some(rate) => parts.push(format!("{} files/s", number(rate))),
            None => {}
        }
        if let Some(seconds) = self.remaining_seconds {
            parts.push(format!("~{}", time_left(seconds)));
        }
        if let Some(step) = self.step {
            parts.push(
                match step {
                    IndexSyncStep::SourcePrepared => "source prepared",
                    IndexSyncStep::DocumentationWritten => "documentation written",
                    IndexSyncStep::SourceIndexed => "source indexed",
                    IndexSyncStep::WaitingForIndexWriter => INDEX_WRITER_WAIT_MESSAGE,
                    IndexSyncStep::IndexWriterWaitEnded => INDEX_WRITER_WAIT_ENDED,
                }
                .to_owned(),
            );
        }
        parts.join(", ")
    }
}

/// `seconds` as `42s`, `1m 04s`, or `2h 05m`.
fn time_left(seconds: u64) -> String {
    const MINUTE: u64 = 60;
    const HOUR: u64 = 60 * MINUTE;
    if seconds >= HOUR {
        format!("{}h {:02}m", seconds / HOUR, seconds % HOUR / MINUTE)
    } else if seconds >= MINUTE {
        format!("{}m {:02}s", seconds / MINUTE, seconds % MINUTE)
    } else {
        format!("{seconds}s")
    }
}

/// What a server's index work does now.
#[derive(Clone, Copy, Debug, Deserialize, JsonSchema, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum IndexPhase {
    /// Selecting the files to index; the total is not known yet.
    Discovering,
    /// Reading and analyzing the selected files.
    Preparing,
    /// Assembling the files read so far into the index.
    Assembling,
    /// Publishing prepared rows: a rebuild or a search index commit.
    Publishing,
}

/// A server's work: what runs, and what could run.
///
/// `running` counts the requests in flight other than the status request itself, plus the
/// blocking pool's workers in use, which run index builds and other background work.
/// `idle` counts the blocking pool's free workers.
#[derive(Clone, Copy, Debug, Deserialize, JsonSchema, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ServerTasks {
    /// Requests in flight and pool workers in use.
    pub running: u64,
    /// Free pool workers.
    pub idle: u64,
}

/// Which rows an index sync refreshes.
#[derive(Clone, Copy, Debug, Deserialize, JsonSchema, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum IndexSyncMode {
    /// Build the baseline while reusing unchanged rows.
    Initial,
    /// Rewrite every row of the current baseline.
    Full,
}

/// The index sync an authorized `POST /api/index/sync` hands to the serving server.
#[derive(Clone, Copy, Debug, Deserialize, JsonSchema, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct IndexSyncRequest {
    /// Which rows the sync refreshes.
    pub mode: IndexSyncMode,
    /// Most Git revisions the sync selects in total, 1 to 100000. Absent, the sync selects
    /// what `providers.history` configures.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 1, max = 100_000))]
    pub max_revisions: Option<u64>,
}

/// Where a server's index job, a sync or a compaction, stands.
#[derive(Clone, Copy, Debug, Deserialize, JsonSchema, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum IndexJobState {
    /// The job waits for its turn: another worktree's build holds the collection lane.
    Queued,
    /// The job runs.
    Running,
    /// The job ended as asked.
    Succeeded,
    /// The job stopped with its `failure`.
    Failed,
}

impl IndexJobState {
    /// Whether the job ended, as asked or with its `failure`.
    #[must_use]
    pub const fn ended(self) -> bool {
        matches!(self, Self::Succeeded | Self::Failed)
    }
}

/// One progress event from a server's index sync.
#[derive(Clone, Copy, Debug, Deserialize, JsonSchema, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum IndexSyncStep {
    /// Source analysis and the map are ready.
    SourcePrepared,
    /// The source and documentation rows are committed.
    DocumentationWritten,
    /// The source text index caught up to the published file rows.
    SourceIndexed,
    /// The history fill waits for another process that writes the index.
    WaitingForIndexWriter,
    /// The history fill finished waiting for the index writer.
    IndexWriterWaitEnded,
}

/// The progress line for a sync waiting on another writer.
pub const INDEX_WRITER_WAIT_MESSAGE: &str = "waiting for another process that writes the index";
/// The progress line when a sync stops waiting for another writer.
pub const INDEX_WRITER_WAIT_ENDED: &str = "index writer wait ended";

/// Why a server's index job failed, as the error registry names it.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct IndexJobFailure {
    /// The registry slug.
    pub slug: String,
    /// The registry message with its evidence.
    pub message: String,
    /// The configuration the server refused when the job got its turn.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub configuration: Option<Box<ConfigurationFailure>>,
}

/// A configuration refusal as the job saw it. The file may change again
/// before the client reads the result.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ConfigurationFailure {
    /// File the server read.
    pub path: String,
    /// Commit holding that exact file, when known.
    pub revision: Option<String>,
    /// Full path of the refused key.
    pub key: Option<String>,
    /// Documented keys beside it.
    pub accepted: Option<String>,
    /// Example of an accepted value.
    pub example: Option<String>,
    /// How to correct the file.
    pub remedy: String,
    /// What the parser found.
    pub diagnostic: ConfigurationDiagnostic,
}

/// The parser's refusal and the lines as read.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ConfigurationDiagnostic {
    /// What went wrong.
    pub problem: String,
    /// One-based line of the refused key or value.
    pub line: usize,
    /// One-based character column.
    pub column: usize,
    /// The line and its immediate neighbors, each with its line number.
    pub lines: Vec<(usize, String)>,
}

impl std::fmt::Display for ConfigurationDiagnostic {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.problem)
    }
}

impl std::error::Error for ConfigurationDiagnostic {}

impl ConfigurationFailure {
    /// Keeps the parser's report through a job result or a command failure.
    #[must_use]
    pub fn read(error: &rift_error::RiftError) -> Option<Self> {
        use std::error::Error as _;
        let source = error.source()?;
        if error.slug() != rift_error::errors::core::configuration_malformed::SLUG {
            if error.slug() == rift_error::errors::cli::index_operation_incomplete::SLUG {
                return None;
            }
            return Self::read(source.downcast_ref()?);
        }
        let field = |key| {
            error.fields().iter().find_map(|field| match field.value() {
                rift_error::ErrorValue::Display(value) if field.key() == key => Some(value.clone()),
                _ => None,
            })
        };
        Some(Self {
            path: field("path").or_else(|| field("file"))?,
            revision: field("revision"),
            key: field("key"),
            accepted: field("accepted"),
            example: field("example"),
            remedy: error.visible_action(),
            diagnostic: source.downcast_ref::<ConfigurationDiagnostic>()?.clone(),
        })
    }

    /// The same error a direct read of this configuration reported.
    #[must_use]
    pub fn into_error(self) -> rift_error::RiftError {
        let location = format!(
            "{}:{}:{}",
            self.path, self.diagnostic.line, self.diagnostic.column
        );
        let mut error = rift_error::errors::core::configuration_malformed()
            .diagnostic(self.diagnostic)
            .file(self.path)
            .location(location)
            .maybe_key(self.key)
            .maybe_accepted(self.accepted)
            .maybe_example(self.example)
            .remedy(self.remedy)
            .error();
        if let Some(revision) = self.revision {
            error = error.with(rift_error::ErrorContext::with_flags(
                "revision", revision, false, false,
            ));
        }
        error
    }
}

/// How far one of the server's index syncs has got: what `POST /api/index/sync` and `GET
/// /api/index/sync/{id}` answer.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct IndexSyncStatus {
    /// The sync's id, counted from 1 within one server process; `GET
    /// /api/index/sync/{id}` reads this sync.
    pub id: u64,
    /// Which rows the sync refreshes.
    pub mode: IndexSyncMode,
    /// Where the sync stands.
    pub state: IndexJobState,
    /// The sync's place among the builds that wait for the collection lane, `1` for the
    /// next one, present exactly when `state` is `queued`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub position: Option<u64>,
    /// The progress events reported by the sync, in order.
    pub reached: Vec<IndexSyncStep>,
    /// Files the running source step finished: files prepared before `source_prepared`,
    /// then files whose rows are written. The server **MAY** answer a value up to one
    /// reading interval old.
    pub files: u64,
    /// Files the running source step covers: files the preparation selected, then files
    /// the write covers; `0` while the step has not counted them.
    pub files_total: u64,
    /// Symbols in the published index, once the sync succeeded.
    pub symbols: u64,
    /// Edges in the published index, once the sync succeeded.
    pub edges: u64,
    /// Documentation pages in the published index, once the documentation is written.
    pub pages: u64,
    /// Git revisions the server's history holds, once the sync succeeded.
    pub revisions: u64,
    /// Why the sync failed, present exactly when `state` is `failed`.
    pub failure: Option<IndexJobFailure>,
    /// The files the published index left out, held unparsed, or split into chunks, one
    /// entry per kind that names a file; empty until the sync succeeded.
    pub warnings: Vec<SyncWarning>,
}

/// What an index sync warns about a file it read.
#[derive(
    Clone, Copy, Debug, Deserialize, JsonSchema, PartialEq, Eq, PartialOrd, Ord, Serialize,
)]
#[serde(rename_all = "snake_case")]
pub enum SyncWarningKind {
    /// The file answers no read: it breached a bound, is not UTF-8, or holds a NUL byte.
    LeftOut,
    /// The file is held as text its syntax provider did not parse.
    HeldUnparsed,
    /// The file is a version a retained revision holds, and its history rows were not
    /// written. The next sync tries it again. No paths means the whole fill stopped
    /// before it ended, so the versions it had not reached are not named.
    HistoryUnfilled,
    /// The file exceeds `search.text.max_chunk` and was indexed in chunks.
    Chunked,
}

/// What an operator does about a visible file indexed in chunks.
pub const CHUNKED_FILE_HINT: &str =
    "exclude it in [source], or increase search.text.max_chunk, to avoid this";

impl SyncWarningKind {
    /// What an operator does about a file of this kind; the log record of a chunked file
    /// carries the same advice.
    #[must_use]
    pub const fn hint(self) -> &'static str {
        match self {
            Self::LeftOut => {
                "exclude the files in [source], or raise the bound that left them out, to index \
                 them"
            }
            Self::HeldUnparsed => {
                "the files answer text search alone; raise the [providers.syntax] bound that \
                 `rift server logs` names for them to parse them"
            }
            Self::HistoryUnfilled => "history search answers them after the next sync",
            Self::Chunked => CHUNKED_FILE_HINT,
        }
    }
}

/// The files one index sync warns about under one kind.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SyncWarning {
    /// What the sync warns about these files.
    pub kind: SyncWarningKind,
    /// Project-relative paths of the files, in path order.
    pub paths: Vec<String>,
}

/// One step of an index compaction, in the order the compaction passes them.
#[derive(Clone, Copy, Debug, Deserialize, JsonSchema, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum IndexCompactStep {
    /// The tables whose optimization finished and the total in this compaction loop.
    Tables {
        /// The tables whose optimization finished.
        done: usize,
        /// The tables in this compaction loop.
        total: usize,
    },
    /// The shared repository index of a Git repository.
    Repository,
    /// The documentation and symbol text search table.
    Documents,
    /// The source text trigram table.
    SourceText,
    /// The write-ahead log, folded into the index file.
    Checkpoint,
}

impl IndexCompactStep {
    /// What the step does, as a progress line reads it.
    #[must_use]
    pub const fn action(self) -> &'static str {
        match self {
            Self::Tables { .. } => "tables",
            Self::Repository => "compacting the repository index",
            Self::Documents => "optimizing the documentation search table",
            Self::SourceText => "optimizing the source text table",
            Self::Checkpoint => "folding the write-ahead log into the index",
        }
    }
}

/// How far one of the server's index compactions has got: what `POST /api/index/compact`
/// and `GET /api/index/compact/{id}` answer.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct IndexCompactStatus {
    /// The compaction's id, counted from 1 within one server process.
    pub id: u64,
    /// Where the compaction stands.
    pub state: IndexJobState,
    /// The step that runs, or the last one passed once the compaction ended.
    pub step: Option<IndexCompactStep>,
    /// The search tables whose optimization finished.
    pub tables_done: usize,
    /// The search tables in the current compaction loop.
    pub tables_total: usize,
    /// Whether the compaction compacted the shared repository index, once it succeeded.
    pub repository: bool,
    /// Why the compaction failed, present exactly when `state` is `failed`.
    pub failure: Option<IndexJobFailure>,
}

/// Characters a minted bearer token spells: 32 random bytes as unpadded
/// base64url.
pub const SERVER_TOKEN_LENGTH: usize = 43;

/// The spelling a minted bearer token must match.
pub const SERVER_TOKEN_PATTERN: &str = "^[A-Za-z0-9_-]{43}$";
/// The spelling a lock's `version` must match: `MAJOR.MINOR.PATCH` in
/// decimal without leading zeros, optionally followed by `+` and dot-separated
/// build metadata identifiers of ASCII letters, digits, and hyphens.
pub const SERVER_VERSION_PATTERN: &str = "^(?:0|[1-9][0-9]*)\\.(?:0|[1-9][0-9]*)\\.(?:0|[1-9][0-9]*)(?:\\+[0-9A-Za-z-]+(?:\\.[0-9A-Za-z-]+)*)?$";

/// Exact Rift process and MCP tool identity.
#[derive(Clone, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ProductIdentity {
    /// Package version as `MAJOR.MINOR.PATCH`, followed by the build the executable
    /// came from as semantic-versioning build metadata: `+` and the git commit, then
    /// `.dirty.` with the executable's size in bytes and modification time in
    /// nanoseconds since the Unix epoch when the working tree held uncommitted
    /// changes. A build with no git carries the package version alone.
    #[schemars(regex(
        pattern = "^(?:0|[1-9][0-9]*)\\.(?:0|[1-9][0-9]*)\\.(?:0|[1-9][0-9]*)(?:\\+[0-9A-Za-z-]+(?:\\.[0-9A-Za-z-]+)*)?$"
    ))]
    pub version: String,
}

/// One workspace's serving `rift server`, as `.rift/server.json` records it.
///
/// A reader that validates the file holds everything needed to issue a
/// request: port, bearer token, process id, and exact product identity.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields, try_from = "context::LockInput")]
#[schemars(!try_from, transform = context::pair_workspace_context)]
pub struct ServerLock {
    /// Loopback TCP port the server listens on, 1024 or above.
    #[schemars(range(min = 1_024))]
    pub port: u16,
    /// Bearer token every request to the server carries: 32 random bytes,
    /// spelled as unpadded base64url.
    #[schemars(regex(pattern = "^[A-Za-z0-9_-]{43}$"))]
    pub token: String,
    /// Process id of the serving `rift server`.
    #[schemars(range(min = 1))]
    pub pid: u32,
    /// Exact identity of the serving process and MCP tools.
    pub identity: ProductIdentity,
    /// Accepted `[server]` values held by the serving process.
    pub server: ServerConfiguration,
    /// Canonical workspace root held by the serving process.
    /// Servers **MUST** record `root` and `namespace` together.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root: Option<PathBuf>,
    /// Fixed local namespace held by the serving process.
    /// A named local server **MUST** record its accepted registration namespace.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub namespace: Option<SymbolNamespace>,
}

impl ServerLock {
    /// Checks that the optional workspace root and local namespace form a valid pair.
    #[must_use]
    pub fn workspace_context_is_valid(&self) -> bool {
        match (&self.root, &self.namespace) {
            (None, None) => true,
            (Some(root), Some(namespace)) => {
                root.is_absolute() && namespace.is_local() && namespace.validate().is_ok()
            }
            _ => false,
        }
    }

    /// Checks every bound the schema advertises.
    ///
    /// # Errors
    ///
    /// Returns the first [`ServerLockViolation`] in field order, so a
    /// diagnosing reader sees one defect at a time.
    pub fn validate(&self) -> Result<(), ServerLockViolation> {
        match self.violation() {
            Some(violation) => Err(violation),
            None => Ok(()),
        }
    }

    /// First violated field contract, in declaration order.
    fn violation(&self) -> Option<ServerLockViolation> {
        match self {
            lock if lock.port < SERVER_PORT_FLOOR => Some(ServerLockViolation::PortOutOfRange {
                port: lock.port,
                min: SERVER_PORT_FLOOR,
                max: u16::MAX,
            }),
            lock if !token_well_formed(&lock.token) => Some(ServerLockViolation::TokenMalformed),
            lock if lock.pid == 0 => Some(ServerLockViolation::ProcessIdZero),
            lock if !version_well_formed(&lock.identity.version) => {
                Some(ServerLockViolation::VersionMalformed {
                    version: lock.identity.version.clone(),
                })
            }
            _ => None,
        }
    }
}

/// Whether a token spells 32 random bytes as unpadded base64url.
fn token_well_formed(token: &str) -> bool {
    let expected_length = token.len() == SERVER_TOKEN_LENGTH;
    let charset_accepted = token
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_');
    expected_length && charset_accepted
}

/// Whether a version spells `MAJOR.MINOR.PATCH` in decimal without leading
/// zeros, with optional build metadata and no pre-release.
///
/// `semver` parses the version; a trailing `+` with no identifier after it
/// names no build and is refused with the rest.
fn version_well_formed(version: &str) -> bool {
    let parsed = semver::Version::parse(version);
    let without_prerelease = parsed.as_ref().is_ok_and(|parsed| parsed.pre.is_empty());
    let names_its_build = parsed
        .as_ref()
        .is_ok_and(|parsed| !parsed.build.is_empty() || !version.contains('+'));
    without_prerelease && names_its_build
}

/// First contract a lock file breaks. A reader treats any violation as
/// a stale lock, because writer is gone or speaks another shape.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ServerLockViolation {
    /// Recorded port sits outside loopback range server binds.
    PortOutOfRange {
        /// Recorded port.
        port: u16,
        /// Lowest accepted port.
        min: u16,
        /// Highest accepted port.
        max: u16,
    },
    /// Token does not spell 32 random bytes as unpadded base64url.
    TokenMalformed,
    /// Recorded process id is zero, which no process holds.
    ProcessIdZero,
    /// Version does not spell `MAJOR.MINOR.PATCH` with optional build metadata.
    VersionMalformed {
        /// Rejected version.
        version: String,
    },
}

impl ServerLockViolation {
    /// Violation evidence as stable key-value pairs.
    #[must_use]
    pub fn evidence(&self) -> Vec<(&'static str, String)> {
        match self {
            Self::PortOutOfRange { port, min, max } => vec![
                ("port", port.to_string()),
                ("range", format!("{min}..={max}")),
            ],
            Self::TokenMalformed => vec![(
                "token",
                format!("expected {SERVER_TOKEN_LENGTH} base64url characters"),
            )],
            Self::ProcessIdZero => vec![("pid", "0".to_owned())],
            Self::VersionMalformed { version } => vec![("version", version.clone())],
        }
    }
}

#[cfg(test)]
mod tests {
    use schemars::schema_for;
    use serde_json::json;

    use super::{
        ProductIdentity, SERVER_PORT_FLOOR, SERVER_PORT_MAX, SERVER_PORT_MIN, SERVER_TOKEN_LENGTH,
        SERVER_TOKEN_PATTERN, SERVER_VERSION_PATTERN, ServerLock, ServerLockViolation,
    };

    fn valid_identity() -> ProductIdentity {
        ProductIdentity {
            version: "0.0.11".to_owned(),
        }
    }

    fn valid_lock() -> ServerLock {
        ServerLock {
            port: 12_345,
            token: "a".repeat(SERVER_TOKEN_LENGTH),
            pid: 4_242,
            identity: valid_identity(),
            server: crate::configuration::ServerConfiguration::default(),
            root: None,
            namespace: None,
        }
    }

    #[test]
    fn valid_lock_passes_validation() {
        assert_eq!(valid_lock().validate(), Ok(()));
    }

    #[test]
    fn port_below_the_floor_is_refused() {
        for port in [0, SERVER_PORT_FLOOR - 1] {
            let mut lock = valid_lock();
            lock.port = port;
            assert_eq!(
                lock.validate(),
                Err(ServerLockViolation::PortOutOfRange {
                    port,
                    min: SERVER_PORT_FLOOR,
                    max: u16::MAX,
                }),
                "port {port} must be refused"
            );
        }
    }

    #[test]
    fn selectable_ports_are_accepted() {
        for port in [
            SERVER_PORT_FLOOR,
            SERVER_PORT_MIN,
            SERVER_PORT_MAX,
            u16::MAX,
        ] {
            let mut lock = valid_lock();
            lock.port = port;
            assert_eq!(lock.validate(), Ok(()), "port {port} must be accepted");
        }
    }

    #[test]
    fn malformed_tokens_are_refused_without_echo() {
        let wrong_length = "a".repeat(SERVER_TOKEN_LENGTH - 1);
        let wrong_charset = format!("{}+", "a".repeat(SERVER_TOKEN_LENGTH - 1));
        for token in [String::new(), wrong_length, wrong_charset] {
            let mut lock = valid_lock();
            lock.token = token.clone();
            let violation = lock.validate().expect_err("token must be refused");
            assert_eq!(violation, ServerLockViolation::TokenMalformed);
            let evidence = violation.evidence();
            assert!(
                evidence
                    .iter()
                    .all(|(_, value)| !value.contains(&token) || token.is_empty()),
                "evidence must not echo the credential"
            );
        }
    }

    #[test]
    fn zero_pid_is_refused() {
        let mut lock = valid_lock();
        lock.pid = 0;
        assert_eq!(lock.validate(), Err(ServerLockViolation::ProcessIdZero));
    }

    #[test]
    fn malformed_versions_are_refused() {
        for version in [
            "",
            "0.0",
            "v0.0.11",
            "00.1.2",
            "0.0.11-rc1",
            "0.0.11.4",
            "0.0.11+",
            "0.0.11+abc..dirty",
            "0.0.11+abc_def",
            "0.0.11 ",
        ] {
            let mut lock = valid_lock();
            lock.identity.version = version.to_owned();
            assert_eq!(
                lock.validate(),
                Err(ServerLockViolation::VersionMalformed {
                    version: version.to_owned(),
                }),
                "version {version:?} must be refused"
            );
        }
    }

    /// The advertised pattern and the classifier `validate` runs agree on every
    /// version the two tests above name.
    #[test]
    fn the_version_pattern_matches_what_validation_accepts() {
        let pattern = jsonschema::validator_for(&json!({
            "type": "string",
            "pattern": SERVER_VERSION_PATTERN,
        }))
        .expect("the version pattern compiles");
        for version in [
            "",
            "v0.0.11",
            "00.1.2",
            "0.0.11-rc1",
            "0.0.11+",
            "0.0.11+abc..dirty",
            "0.0.11+abc_def",
            "0.0.11",
            "0.0.45+b006b8433ba06679f06a3c7f0743d65634d32c34.dirty.78008464.1790239195123456789",
        ] {
            let mut lock = valid_lock();
            lock.identity.version = version.to_owned();
            assert_eq!(
                pattern.is_valid(&json!(version)),
                lock.validate().is_ok(),
                "pattern and validation disagree on {version:?}"
            );
        }
    }

    #[test]
    fn workspace_versions_are_accepted() {
        for version in [
            "0.0.11",
            "1.0.0",
            "10.20.30",
            "0.0.45+b006b8433ba06679f06a3c7f0743d65634d32c34",
            "0.0.45+b006b8433ba06679f06a3c7f0743d65634d32c34.dirty.78008464.1790239195123456789",
        ] {
            let mut lock = valid_lock();
            lock.identity.version = version.to_owned();
            assert_eq!(
                lock.validate(),
                Ok(()),
                "version {version} must be accepted"
            );
        }
    }

    #[test]
    fn every_violation_carries_its_evidence() {
        let port = ServerLockViolation::PortOutOfRange {
            port: 80,
            min: SERVER_PORT_FLOOR,
            max: u16::MAX,
        };
        assert_eq!(
            port.evidence(),
            vec![
                ("port", "80".to_owned()),
                ("range", format!("{SERVER_PORT_FLOOR}..={}", u16::MAX)),
            ]
        );
        assert_eq!(
            ServerLockViolation::ProcessIdZero.evidence(),
            vec![("pid", "0".to_owned())]
        );
        let version = ServerLockViolation::VersionMalformed {
            version: "v1".to_owned(),
        };
        assert_eq!(version.evidence(), vec![("version", "v1".to_owned())]);
    }

    #[test]
    fn lock_round_trips_through_json() {
        let lock = valid_lock();
        let text = serde_json::to_string(&lock).expect("lock must serialize");
        let restored: ServerLock = serde_json::from_str(&text).expect("lock must deserialize");
        assert_eq!(restored, lock);
    }

    #[test]
    fn lock_without_server_settings_is_refused() {
        let mut recorded = serde_json::to_value(valid_lock()).expect("lock serializes");
        recorded
            .as_object_mut()
            .expect("lock is an object")
            .remove("server");

        let schema = serde_json::to_value(schema_for!(ServerLock)).expect("lock schema");
        assert!(
            schema["required"]
                .as_array()
                .expect("required fields")
                .contains(&json!("server"))
        );
        let error = serde_json::from_value::<ServerLock>(recorded)
            .expect_err("lock without server settings must be refused");
        assert!(error.to_string().contains("missing field `server`"));
    }

    #[test]
    fn lock_round_trip_preserves_accepted_server_settings() {
        let mut lock = valid_lock();
        lock.server.limits.cpu = 2;
        let text = serde_json::to_string(&lock).expect("lock serializes");

        let restored: ServerLock = serde_json::from_str(&text).expect("lock parses");

        assert_eq!(restored, lock);
    }

    #[test]
    fn unknown_and_missing_fields_are_refused() {
        let unknown = json!({
            "port": 12_345,
            "token": "a".repeat(SERVER_TOKEN_LENGTH),
            "pid": 4_242,
            "identity": valid_identity(),
            "server": crate::configuration::ServerConfiguration::default(),
            "unknown": true,
        });
        assert!(serde_json::from_value::<ServerLock>(unknown).is_err());
        let mut identity = serde_json::to_value(valid_identity()).expect("identity serializes");
        identity["unknown"] = json!(true);
        assert!(serde_json::from_value::<ProductIdentity>(identity).is_err());
        let missing = json!({ "port": 12_345 });
        assert!(serde_json::from_value::<ServerLock>(missing).is_err());
    }

    #[test]
    fn schema_advertises_the_enforced_bounds() {
        let schema = serde_json::to_value(schema_for!(ServerLock)).expect("schema serializes");
        let properties = &schema["properties"];
        assert_eq!(properties["port"]["minimum"], json!(SERVER_PORT_FLOOR));
        assert_eq!(
            properties["port"]["maximum"],
            json!(u16::MAX),
            "the port ceiling is the u16 domain itself"
        );
        assert_eq!(properties["token"]["pattern"], json!(SERVER_TOKEN_PATTERN));
        assert_eq!(properties["pid"]["minimum"], json!(1));
        assert!(properties.get("identity").is_some());

        let identity_schema =
            serde_json::to_value(schema_for!(ProductIdentity)).expect("schema serializes");
        let identity_properties = &identity_schema["properties"];
        assert_eq!(
            identity_properties["version"]["pattern"],
            json!(SERVER_VERSION_PATTERN)
        );
    }
}
