//! Model of the workspace configuration file `rift.toml`.
//!
//! Every type here is a contract: serde attributes define exactly what the
//! file may say, and the exported `rift.schema.json` derives from these
//! definitions. The numeric bounds the types advertise are enforced by
//! [`WorkspaceConfiguration::validate`]; a file that breaks one is refused
//! whole as `configuration_invalid`.

use std::collections::BTreeMap;

use crate::dependencies::DependenciesConfiguration;
use crate::documentation::DocumentationConfiguration;
use crate::lock::{SERVER_PORT_FLOOR, SERVER_PORT_MAX, SERVER_PORT_MIN};
use crate::read::{Language, PathPattern, SearchScope};
use crate::retry::{
    RESTART_ATTEMPTS_MAX, RESTART_ATTEMPTS_MIN, RESTART_WINDOW_MS_MAX, RESTART_WINDOW_MS_MIN,
    RETRY_ATTEMPTS_MAX, RETRY_ATTEMPTS_MIN, RETRY_DELAY_LIMIT_MS_MAX, RETRY_DELAY_LIMIT_MS_MIN,
    RETRY_DELAY_MS_MAX, RETRY_DELAY_MS_MIN, RestartPolicy, RetryPolicy,
};
use crate::search::path_pattern_violation;
use crate::source::SourceConfiguration;

mod archive;
mod mcp;
mod package;
mod profiles;

#[cfg(test)]
mod collection_tests;

pub use archive::*;
pub use mcp::McpConfiguration;
pub use package::PackageConfiguration;
pub use profiles::{
    PROFILE_COUNT_MAX, PROFILE_ROOT_DEPTH_MAX, ProfileConfiguration, subtree_pattern,
};
use schemars::{JsonSchema, Schema, SchemaGenerator, json_schema};
use serde::{Deserialize, Serialize};

/// Bytes a configuration document may hold, at most. The document states
/// bounded tables and entries; one this large is not configuration.
pub const CONFIGURATION_FILE_BYTES_MAX: u64 = 256 << 10;

/// Workers the server's blocking pool may hold, at most.
pub const SERVER_NUM_WORKERS_MAX: u64 = 64;
/// Maximum workspaces one repository process may retain.
pub const SERVER_WORKSPACES_MAX: u64 = 64;
/// Default retained workspace limit for one repository process.
pub const SERVER_WORKSPACES_DEFAULT: u64 = 16;
/// Milliseconds one request may wait for a free worker, at most: one hour.
pub const SERVER_QUEUE_TIMEOUT_MS_MAX: u64 = 3_600_000;
/// Milliseconds the server serves after the last request completes before
/// it stops, at least: one second.
pub const SERVER_IDLE_TIMEOUT_MS_MIN: u64 = 1_000;
/// Milliseconds the server serves after the last request completes before
/// it stops, at most: one day.
pub const SERVER_IDLE_TIMEOUT_MS_MAX: u64 = 86_400_000;
/// Milliseconds a request waits for the workspace and its language services to
/// prove they are ready to answer, at least: one second.
pub const SERVER_READINESS_TIMEOUT_MS_MIN: u64 = 1_000;
/// Milliseconds a request waits for the workspace and its language services to
/// prove they are ready to answer, at most: one hour.
pub const SERVER_READINESS_TIMEOUT_MS_MAX: u64 = 3_600_000;
/// Milliseconds [`ServerConfiguration::readiness_timeout`] defaults to.
const SERVER_READINESS_TIMEOUT_MS_DEFAULT: u64 = 30_000;
/// Milliseconds between background filesystem validations, at least.
pub const SERVER_VALIDATION_INTERVAL_MS_MIN: u64 = 1_000;
/// Milliseconds between background filesystem validations, at most.
pub const SERVER_VALIDATION_INTERVAL_MS_MAX: u64 = 3_600_000;
/// Milliseconds publication may wait for a Git index lock, at most.
pub const SERVER_VERSION_CONTROL_TIMEOUT_MS_MAX: u64 = 30_000;
/// Records the log store keeps, at least.
pub const LOGS_RETENTION_RECORDS_MIN: u64 = 100;
/// Records the log store keeps, at most.
pub const LOGS_RETENTION_RECORDS_MAX: u64 = 1_000_000;
/// Records the log store keeps by default.
const LOGS_RETENTION_RECORDS_DEFAULT: u64 = 50_000;
/// Bytes `logs.capture` may hold, at most.
pub const LOGS_CAPTURE_BYTES_MAX: usize = 512;
/// The filter the log store captures under by default: the same targets the
/// stderr diagnostics carry, and the index's own warnings, which name each
/// file a build left out.
const LOGS_CAPTURE_DEFAULT: &str = "rift=info,rift_mcp=info,rift_server=info,rift_index=warn";
/// Milliseconds an operation stays open before the server reports it, at least: one
/// second.
pub const LOGS_STALL_DELAY_MS_MIN: u64 = 1_000;
/// Milliseconds an operation stays open before the server reports it, at most: one hour.
pub const LOGS_STALL_DELAY_MS_MAX: u64 = 3_600_000;
/// Milliseconds `logs.stall_delay` holds when the key is absent.
pub const LOGS_STALL_DELAY_MS_DEFAULT: u64 = 10_000;
/// Bytes a server's standard error passes before it discards, at least: room for the
/// start's own lines.
pub const LOGS_STDERR_BYTES_MIN: u64 = 1 << 10;
/// Bytes a server's standard error passes before it discards, at most.
pub const LOGS_STDERR_BYTES_MAX: u64 = 1 << 30;
/// Bytes `logs.stderr_limit` holds when the key is absent.
pub const LOGS_STDERR_BYTES_DEFAULT: u64 = 1 << 20;
/// Records one log subscription keeps, at most.
pub const LOGS_QUEUE_RECORDS_MAX: u64 = 65_536;
/// Records one log subscription keeps by default.
pub const LOGS_QUEUE_RECORDS_DEFAULT: u64 = 4_096;
/// Milliseconds a log delivery interval holds, at least.
pub const LOGS_DELIVERY_MS_MIN: u64 = 1;
/// Milliseconds a log delivery interval holds, at most.
pub const LOGS_DELIVERY_MS_MAX: u64 = 3_600_000;
/// Milliseconds the drain waits before writing a partial batch by default.
pub const LOGS_FLUSH_INTERVAL_MS_DEFAULT: u64 = 250;
/// Milliseconds the drain waits before retrying a refused batch by default.
pub const LOGS_RETRY_INTERVAL_MS_DEFAULT: u64 = 500;
/// Milliseconds a persisted-log read waits for settlement by default.
pub const LOGS_SETTLE_TIMEOUT_MS_DEFAULT: u64 = 2_000;
/// Attribute sets one metric instrument keeps, at most.
pub const LOGS_CARDINALITY_LIMIT_MAX: u64 = 65_536;
/// Attribute sets one metric instrument keeps by default.
pub const LOGS_CARDINALITY_LIMIT_DEFAULT: u64 = 2_000;

/// Bytes one submitted execution block may hold, at most.
pub const EXECUTION_CODE_BYTES_MAX: u64 = 32 << 10;
/// Milliseconds one evaluation may run, at most: one day.
pub const EXECUTION_TIMEOUT_MS_MAX: u64 = 86_400_000;
/// Bytes one captured execution stream may keep, at most.
pub const EXECUTION_OUTPUT_BYTES_MAX: u64 = 16 << 10;
/// Evaluations running concurrently across the workspace, at most.
pub const EXECUTION_CONCURRENT_MAX: u64 = 64;
/// Revisions the history store holds per worktree or per selected release set, at most.
pub const HISTORY_REVISIONS_MAX: u64 = 100_000;
/// Revisions [`HistoryConfiguration::max_revisions`] defaults to.
pub const HISTORY_REVISIONS_DEFAULT: u64 = 100;
/// Tree entries and changed paths one history read collects when the key is absent.
pub const HISTORY_TREE_ENTRIES_DEFAULT: u64 = 65_536;
/// Tree entries and changed paths one history read accepts, at most.
pub const HISTORY_TREE_ENTRIES_MAX: u64 = 5_000_000;
/// Tags a release selection reads when the key is absent.
pub const HISTORY_RELEASE_TAGS_DEFAULT: u64 = 65_536;
/// Tags a release selection accepts, at most.
pub const HISTORY_RELEASE_TAGS_MAX: u64 = 5_000_000;
/// Deleted files a history commit pairs for moves when the key is absent.
pub const HISTORY_MOVE_DELETIONS_DEFAULT: u64 = 1_000;
/// Deleted files a history commit pairs for moves, at most.
pub const HISTORY_MOVE_DELETIONS_MAX: u64 = 65_536;
/// Commits one history store batch writes when `providers.history.batch_commits` is absent.
pub const HISTORY_BATCH_COMMITS_DEFAULT: u64 = 25;
/// Commits `providers.history.batch_commits` may allow, at most.
pub const HISTORY_BATCH_COMMITS_MAX: u64 = 10_000;
/// Parsed bytes one history store batch holds past its first commit when
/// `providers.history.batch_size` is absent.
pub const HISTORY_BATCH_BYTES_DEFAULT: u64 = 1_000_000;
/// Parsed bytes `providers.history.batch_size` may allow, at least: one kilobyte.
pub const HISTORY_BATCH_BYTES_MIN: u64 = 1 << 10;
/// Parsed bytes `providers.history.batch_size` may allow, at most: one gigabyte.
pub const HISTORY_BATCH_BYTES_MAX: u64 = 1 << 30;
/// The share of one core the history task parses at when `providers.history.cpu_share`
/// is absent.
pub const HISTORY_CPU_SHARE_DEFAULT: f64 = 0.25;
/// Bytes one `providers.history.releases` pattern may hold, at most.
pub const HISTORY_RELEASE_PATTERN_BYTES_MAX: usize = 256;
/// Bytes of one source a syntax provider parses when `providers.syntax.max_file` is absent.
pub const SYNTAX_FILE_BYTES_DEFAULT: u64 = 4 << 20;
/// Bytes `providers.syntax.max_file` may hold, at most.
pub const SYNTAX_FILE_BYTES_MAX: u64 = 64 << 20;
/// Syntax syntax elements one source may produce when `providers.syntax.max_syntax_elements` is absent.
pub const SYNTAX_ELEMENTS_DEFAULT: u64 = 250_000;
/// Syntax syntax elements `providers.syntax.max_syntax_elements` may allow, at most.
pub const SYNTAX_ELEMENTS_MAX: u64 = 100_000_000;
/// Nesting one source may reach when `providers.syntax.max_depth` is absent.
pub const SYNTAX_DEPTH_DEFAULT: u64 = 512;
/// Nesting `providers.syntax.max_depth` may allow, at most.
pub const SYNTAX_DEPTH_MAX: u64 = 65_536;
/// Explicit framework selections one syntax configuration may carry.
pub const SYNTAX_FRAMEWORKS_MAX: usize = 256;
/// Path patterns one explicit framework selection may carry.
pub const SYNTAX_FRAMEWORK_PATTERNS_MAX: usize = 256;
/// Bytes an `[search.vector.embedding]` model value may hold, at most.
pub const EMBEDDING_MODEL_BYTES_MAX: usize = 128;

/// Literal arguments one configured command may hold, at most.
pub const COMMAND_ARGUMENTS_MAX: usize = 64;
/// Bytes one configured command argument may hold, at most.
pub const COMMAND_ARGUMENT_BYTES_MAX: usize = 4_096;
/// Path patterns one language or text-search table may hold, at most.
pub const CONFIGURATION_PATTERNS_MAX: usize = 64;

/// The production global REST API base URL.
pub const GLOBAL_ENDPOINT_DEFAULT: &str = "https://api.volar.sh/rift/rest";
/// The environment variable read for the global REST API token.
pub const GLOBAL_TOKEN_ENV_DEFAULT: &str = "RIFT_API_TOKEN";
/// Global API connection timeout, at least: 100 milliseconds.
pub const GLOBAL_CONNECT_TIMEOUT_MS_MIN: u64 = 100;
/// Global API connection timeout, at most: 30 seconds.
pub const GLOBAL_CONNECT_TIMEOUT_MS_MAX: u64 = 30_000;
/// Global API request timeout, at least: one second.
pub const GLOBAL_REQUEST_TIMEOUT_MS_MIN: u64 = 1_000;
/// Global API request timeout, at most: five minutes.
pub const GLOBAL_REQUEST_TIMEOUT_MS_MAX: u64 = 300_000;
/// Global API attempts, at least.
pub const GLOBAL_ATTEMPTS_MIN: u64 = 1;
/// Global API attempts, at most.
pub const GLOBAL_ATTEMPTS_MAX: u64 = 5;
/// Global API requests in flight, at least.
pub const GLOBAL_MAX_IN_FLIGHT_MIN: u64 = 1;
/// Global API requests in flight, at most.
pub const GLOBAL_MAX_IN_FLIGHT_MAX: u64 = 32;
/// Global API capabilities and resolution cache lifetime, at least: one minute.
pub const GLOBAL_CACHE_TTL_MS_MIN: u64 = 60_000;
/// Global API capabilities and resolution cache lifetime, at most: one day.
pub const GLOBAL_CACHE_TTL_MS_MAX: u64 = 86_400_000;
/// Global API capabilities cache lifetime, at least: one minute.
pub const GLOBAL_CAPABILITIES_TTL_MS_MIN: u64 = GLOBAL_CACHE_TTL_MS_MIN;
/// Global API capabilities cache lifetime, at most: one day.
pub const GLOBAL_CAPABILITIES_TTL_MS_MAX: u64 = GLOBAL_CACHE_TTL_MS_MAX;
/// Global API package-resolution cache lifetime, at least: one minute.
pub const GLOBAL_RESOLUTION_TTL_MS_MIN: u64 = GLOBAL_CACHE_TTL_MS_MIN;
/// Global API package-resolution cache lifetime, at most: one day.
pub const GLOBAL_RESOLUTION_TTL_MS_MAX: u64 = GLOBAL_CACHE_TTL_MS_MAX;
/// Global API unavailable-state lifetime, at least: one second.
pub const GLOBAL_FAILURE_TTL_MS_MIN: u64 = 1_000;
/// Global API unavailable-state lifetime, at most: one hour.
pub const GLOBAL_FAILURE_TTL_MS_MAX: u64 = 3_600_000;
/// Milliseconds global API connection timeout holds when the key is absent.
const GLOBAL_CONNECT_TIMEOUT_MS_DEFAULT: u64 = 3_000;
/// Milliseconds global API request timeout holds when the key is absent.
const GLOBAL_REQUEST_TIMEOUT_MS_DEFAULT: u64 = 15_000;
/// Milliseconds global API capabilities and resolution cache lifetime hold when keys are absent.
const GLOBAL_CACHE_TTL_MS_DEFAULT: u64 = 900_000;
/// Milliseconds global API unavailable-state lifetime holds when the key is absent.
const GLOBAL_FAILURE_TTL_MS_DEFAULT: u64 = 30_000;

/// The pattern `[search.text].include` carries when the key is absent: every
/// visible path no language entry claimed joins the text index.
pub const TEXT_INCLUDE_PATTERN_DEFAULT: &str = "**";
/// Configured exact languages one workspace may declare, at most.
pub const LANGUAGES_MAX: usize = 64;
/// Named LSP processes one workspace may declare, at most.
pub const LSP_CONFIGURATIONS_MAX: usize = 16;
/// Entries one LSP process's `environment` may hold, at most.
pub const LSP_ENVIRONMENT_ENTRIES_MAX: usize = 64;
/// Milliseconds one LSP process may take to initialize, at least: one second.
pub const LSP_STARTUP_TIMEOUT_MS_MIN: u64 = 1_000;
/// Milliseconds one LSP process may take to initialize, at most: ten minutes.
pub const LSP_STARTUP_TIMEOUT_MS_MAX: u64 = 600_000;
/// Milliseconds `lsp.startup_timeout` holds when the key is absent.
const LSP_STARTUP_TIMEOUT_MS_DEFAULT: u64 = 30_000;
/// Milliseconds one LSP request may run, at least: one second.
pub const LSP_REQUEST_TIMEOUT_MS_MIN: u64 = 1_000;
/// Milliseconds one LSP request may run, at most: ten minutes.
pub const LSP_REQUEST_TIMEOUT_MS_MAX: u64 = 600_000;
/// Milliseconds `lsp.request_timeout` holds when the key is absent.
const LSP_REQUEST_TIMEOUT_MS_DEFAULT: u64 = 60_000;
/// Milliseconds an engine's work record stays empty before it reads ready,
/// at least: ten milliseconds.
pub const LSP_SETTLE_DELAY_MS_MIN: u64 = 10;
/// Milliseconds an engine's work record stays empty before it reads ready,
/// at most: one minute.
pub const LSP_SETTLE_DELAY_MS_MAX: u64 = 60_000;
/// Milliseconds `lsp.settle_delay` holds when the key is absent.
const LSP_SETTLE_DELAY_MS_DEFAULT: u64 = 500;
/// Bytes of each LSP process's standard error Rift keeps, at least.
pub const LSP_OUTPUT_BYTES_MIN: u64 = 1_024;
/// Bytes of each LSP process's standard error Rift keeps, at most.
pub const LSP_OUTPUT_BYTES_MAX: u64 = 8 << 20;
/// Bytes `lsp.output_limit` holds when the key is absent.
const LSP_OUTPUT_BYTES_DEFAULT: u64 = 4_096;

/// The spelling a [`ByteSize`] value must match.
const BYTE_SIZE_PATTERN: &str = "^(?:0|[1-9][0-9]*)(?:b|kb|mb|gb|tb)$";
/// The spelling a [`Duration`] value must match.
const DURATION_PATTERN: &str = "^(?:0|[1-9][0-9]*)(?:ms|s|m|h|d)$";

/// A byte size: an integer magnitude with a required unit suffix `b`, `kb`,
/// `mb`, `gb`, or `tb`. Units are binary: `1kb` is 1024 bytes, and every
/// larger unit scales by 1024 again.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(try_from = "String", into = "String")]
pub struct ByteSize(u64);

impl ByteSize {
    /// A size stated directly in bytes.
    #[must_use]
    pub const fn from_bytes(bytes: u64) -> Self {
        Self(bytes)
    }

    /// The size in bytes.
    #[must_use]
    pub const fn bytes(self) -> u64 {
        self.0
    }

    /// Parses the file spelling: digits, then one of `b`, `kb`, `mb`, `gb`,
    /// or `tb`.
    ///
    /// # Errors
    ///
    /// Returns [`UnitParseError`] when the magnitude or suffix breaks the
    /// documented form, or the product overflows.
    pub fn parse(text: &str) -> Result<Self, UnitParseError> {
        let (magnitude, unit) = split_magnitude(text, ByteSize::EXPECTED)?;
        let scale: u64 = match unit {
            "b" => 1,
            "kb" => 1 << 10,
            "mb" => 1 << 20,
            "gb" => 1 << 30,
            "tb" => 1 << 40,
            _ => return Err(UnitParseError::new(text, ByteSize::EXPECTED)),
        };
        let bytes = magnitude
            .checked_mul(scale)
            .ok_or_else(|| UnitParseError::new(text, ByteSize::EXPECTED))?;
        Ok(Self(bytes))
    }

    /// The documented form, named in every parse failure.
    const EXPECTED: &'static str =
        "an integer magnitude followed by b, kb, mb, gb, or tb (binary units), such as `16kb`";
}

impl TryFrom<String> for ByteSize {
    type Error = UnitParseError;

    fn try_from(text: String) -> Result<Self, Self::Error> {
        Self::parse(&text)
    }
}

impl From<ByteSize> for String {
    fn from(size: ByteSize) -> Self {
        let units = [
            (1_u64 << 40, "tb"),
            (1 << 30, "gb"),
            (1 << 20, "mb"),
            (1 << 10, "kb"),
        ];
        for (scale, suffix) in units {
            if size.0 != 0 && size.0.is_multiple_of(scale) {
                return format!("{}{suffix}", size.0 / scale);
            }
        }
        format!("{}b", size.0)
    }
}

impl JsonSchema for ByteSize {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "ByteSize".into()
    }

    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        json_schema!({
            "type": "string",
            "pattern": BYTE_SIZE_PATTERN,
            "description": "A byte size: an integer magnitude with a required unit \
                            suffix `b`, `kb`, `mb`, `gb`, or `tb`; units are binary, \
                            so `1kb` is 1024 bytes."
        })
    }
}

/// A duration: an integer magnitude with a required unit suffix `ms`, `s`,
/// `m`, `h`, or `d`.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(try_from = "String", into = "String")]
pub struct Duration(u64);

impl Duration {
    /// A duration stated directly in milliseconds.
    #[must_use]
    pub const fn from_millis(milliseconds: u64) -> Self {
        Self(milliseconds)
    }

    /// The duration in milliseconds.
    #[must_use]
    pub const fn milliseconds(self) -> u64 {
        self.0
    }

    /// Parses the file spelling: digits, then one of `ms`, `s`, `m`, `h`,
    /// or `d`.
    ///
    /// # Errors
    ///
    /// Returns [`UnitParseError`] when the magnitude or suffix breaks the
    /// documented form, or the product overflows.
    pub fn parse(text: &str) -> Result<Self, UnitParseError> {
        let (magnitude, unit) = split_magnitude(text, Duration::EXPECTED)?;
        let scale: u64 = match unit {
            "ms" => 1,
            "s" => 1_000,
            "m" => 60_000,
            "h" => 3_600_000,
            "d" => 86_400_000,
            _ => return Err(UnitParseError::new(text, Duration::EXPECTED)),
        };
        let milliseconds = magnitude
            .checked_mul(scale)
            .ok_or_else(|| UnitParseError::new(text, Duration::EXPECTED))?;
        Ok(Self(milliseconds))
    }

    /// The documented form, named in every parse failure.
    const EXPECTED: &'static str =
        "an integer magnitude followed by ms, s, m, h, or d, such as `30s`";
}

impl TryFrom<String> for Duration {
    type Error = UnitParseError;

    fn try_from(text: String) -> Result<Self, Self::Error> {
        Self::parse(&text)
    }
}

impl From<Duration> for String {
    fn from(duration: Duration) -> Self {
        let units = [
            (86_400_000_u64, "d"),
            (3_600_000, "h"),
            (60_000, "m"),
            (1_000, "s"),
        ];
        for (scale, suffix) in units {
            if duration.0 != 0 && duration.0.is_multiple_of(scale) {
                return format!("{}{suffix}", duration.0 / scale);
            }
        }
        format!("{}ms", duration.0)
    }
}

impl JsonSchema for Duration {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "Duration".into()
    }

    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        json_schema!({
            "type": "string",
            "pattern": DURATION_PATTERN,
            "description": "A duration: an integer magnitude with a required \
                            unit suffix `ms`, `s`, `m`, `h`, or `d`."
        })
    }
}

/// A magnitude-with-unit value that breaks its documented form.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UnitParseError {
    text: String,
    expected: &'static str,
}

impl UnitParseError {
    fn new(text: &str, expected: &'static str) -> Self {
        Self {
            text: text.to_owned(),
            expected,
        }
    }

    /// The value that failed to parse, as the file spelled it.
    #[must_use]
    pub fn value(&self) -> &str {
        &self.text
    }

    /// The documented form the value must match.
    #[must_use]
    pub const fn expected(&self) -> &'static str {
        self.expected
    }
}

impl std::fmt::Display for UnitParseError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "value {:?} does not match the documented form: expected {}",
            self.text, self.expected
        )
    }
}

impl std::error::Error for UnitParseError {}

/// Splits `<digits><unit>`. Digits are `0` or start with a nonzero digit, so
/// `007ms` is refused rather than silently normalized.
fn split_magnitude<'text>(
    text: &'text str,
    expected: &'static str,
) -> Result<(u64, &'text str), UnitParseError> {
    let end = text
        .find(|character: char| !character.is_ascii_digit())
        .unwrap_or(text.len());
    let (digits, unit) = text.split_at(end);
    let leading_zero = digits.len() > 1 && digits.starts_with('0');
    if digits.is_empty() || leading_zero {
        return Err(UnitParseError::new(text, expected));
    }
    let magnitude = digits
        .parse::<u64>()
        .map_err(|_| UnitParseError::new(text, expected))?;
    Ok((magnitude, unit))
}

/// The whole `rift.toml`. Every table is optional and defaults to the
/// behavior documented on it; any key outside these definitions refuses the
/// file as `configuration_invalid`.
#[derive(Clone, Debug, Default, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(default, deny_unknown_fields)]
#[schemars(transform = crate::schema::declare_workspace_contract)]
pub struct WorkspaceConfiguration {
    /// Opt-out settings for counters derived from existing cloud and download requests.
    pub telemetry: TelemetryConfiguration,
    /// The server's own blocking-work bounds: worker count and queue wait.
    pub server: ServerConfiguration,
    /// Whether package reads use the configured global REST API and its request bounds.
    pub global: GlobalConfiguration,
    /// Named local projects registered by the primary project's MCP connection.
    pub mcp: McpConfiguration,
    /// Named profiles below this root. Each profile uses this file and its own project folder.
    pub profiles: BTreeMap<String, ProfileConfiguration>,
    /// Bounds and switches for the built-in providers.
    pub providers: ProvidersConfiguration,
    /// Enablement and limits for caller-provided code.
    pub execution: ExecutionConfiguration,
    /// Search ranking, visible text chunking, and storage bounds.
    pub search: SearchConfiguration,
    /// Which files below the workspace root the index and reads consider visible, and how
    /// many files and bytes the index holds together.
    pub source: SourceConfiguration,
    /// Exact-package publication and archive admission bounds.
    pub package: PackageConfiguration,
    /// Which documentation files the index collects beside the source.
    pub documentation: DocumentationConfiguration,
    /// Whether the dependency context runs the standard library version probes, how long
    /// one probe may take, and which packages the context carries beside the ones the
    /// workspace's manifests and lockfiles state.
    pub dependencies: DependenciesConfiguration,
    /// The server's own log records: how many the metrics database keeps,
    /// how many one read returns, and which targets are captured.
    pub logs: LogsConfiguration,

    /// Exact language entries keyed by their `name` or `name:dialect` identity segment.
    pub languages: BTreeMap<String, LanguageConfiguration>,
    /// Shared LSP processes keyed by name. Language entries select them explicitly.
    pub lsp: BTreeMap<String, LspConfiguration>,
}

/// Request statistics. A user-level disable applies to every project.
#[derive(Clone, Debug, Default, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct TelemetryConfiguration {
    /// Disables request statistics. Defaults to `false`; a user-level disable takes
    /// precedence over this project's value.
    pub disabled: bool,
}

impl WorkspaceConfiguration {
    /// Checks every bound the schema advertises.
    ///
    /// # Errors
    ///
    /// Returns the first [`ConfigurationViolation`] in declaration order, so
    /// a caller fixing the file converges one refusal at a time.
    pub fn validate(&self) -> Result<(), ConfigurationViolation> {
        match self.violation() {
            Some(violation) => Err(violation),
            None => Ok(()),
        }
    }

    /// Resolves one language entry's named or inline LSP process.
    #[must_use]
    pub fn resolve_language_lsp(&self, identity: &str) -> Option<ResolvedLspConfiguration<'_>> {
        match self.languages.get(identity)?.lsp.as_ref()? {
            LanguageLspConfiguration::Named(name) => {
                self.lsp
                    .get(name)
                    .map(|configuration| ResolvedLspConfiguration {
                        name: Some(name),
                        configuration,
                    })
            }
            LanguageLspConfiguration::Inline(configuration) => Some(ResolvedLspConfiguration {
                name: None,
                configuration,
            }),
        }
    }

    /// The first violated bound, in the order the file declares its tables.
    fn violation(&self) -> Option<ConfigurationViolation> {
        self.server
            .violation()
            .or_else(|| self.global.violation())
            .or_else(|| self.mcp.violation())
            .or_else(|| profiles::violation(self))
            .or_else(|| self.execution.violation())
            .or_else(|| self.providers.history.violation())
            .or_else(|| self.providers.syntax.violation())
            .or_else(|| self.search.violation())
            .or_else(|| self.source.violation())
            .or_else(|| self.package.violation())
            .or_else(|| self.documentation.violation())
            .or_else(|| self.dependencies.violation())
            .or_else(|| self.logs.violation())
            .or_else(|| languages_violation(&self.languages, &self.lsp))
            .or_else(|| lsp_configurations_violation(&self.lsp))
    }
}

/// Bytes in a global request body when the key is absent.
pub const GLOBAL_REQUEST_BYTES_DEFAULT: u64 = 4 << 20;
/// Global request body bytes, at least.
pub const GLOBAL_REQUEST_BYTES_MIN: u64 = 1;
/// Global request body bytes, at most.
pub const GLOBAL_REQUEST_BYTES_MAX: u64 = 64 << 20;
/// Bytes in a global response body when the key is absent.
pub const GLOBAL_RESPONSE_BYTES_DEFAULT: u64 = 32 << 20;
/// Global response body bytes, at least.
pub const GLOBAL_RESPONSE_BYTES_MIN: u64 = 1;
/// Global response body bytes, at most.
pub const GLOBAL_RESPONSE_BYTES_MAX: u64 = 1 << 30;
/// Bytes in a global source payload when the key is absent.
pub const GLOBAL_SOURCE_BYTES_DEFAULT: u64 = 1 << 20;
/// Global source payload bytes, at least.
pub const GLOBAL_SOURCE_BYTES_MIN: u64 = 1;
/// Global source payload bytes, at most.
pub const GLOBAL_SOURCE_BYTES_MAX: u64 = 64 << 20;

/// Default original symbols in one global edge page.
pub const GLOBAL_SYMBOLS_DEFAULT: u16 = 10_000;
/// Default original source units in one global edge page.
pub const GLOBAL_SOURCES_DEFAULT: u16 = 10_000;
/// Default subjects in one global edge request.
pub const GLOBAL_SEEDS_DEFAULT: u16 = 64;
/// Default selected kinds in one global edge request.
pub const GLOBAL_KINDS_DEFAULT: u16 = 16;
/// Default edge projections in one global edge group.
pub const GLOBAL_EDGES_DEFAULT: u16 = 1_000;
/// Default occurrence projections in one global edge group.
pub const GLOBAL_OCCURRENCES_DEFAULT: u16 = 1_000;

/// Default defining registries for package reads.
#[derive(Clone, Debug, Default, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct RegistryConfiguration {
    /// Cargo registry. Defaults to `crates.io`.
    pub cargo: Option<crate::identity::Registry>,
    /// npm registry. Defaults to `npmjs.org`.
    pub npm: Option<crate::identity::Registry>,
    /// `PyPI` registry. Defaults to `pypi.org`.
    pub pypi: Option<crate::identity::Registry>,
}

impl RegistryConfiguration {
    /// Returns the configured or shipped defining registry for this ecosystem.
    #[must_use]
    pub fn for_manager(&self, manager: &str) -> Option<crate::identity::Registry> {
        let configured = match manager {
            "cargo" => &self.cargo,
            "npm" => &self.npm,
            "pypi" => &self.pypi,
            _ => return None,
        };
        configured
            .clone()
            .or_else(|| crate::identity::Registry::default_for(manager))
    }

    fn with_overrides(&self, profile: &Self) -> Self {
        Self {
            cargo: profile.cargo.clone().or_else(|| self.cargo.clone()),
            npm: profile.npm.clone().or_else(|| self.npm.clone()),
            pypi: profile.pypi.clone().or_else(|| self.pypi.clone()),
        }
    }
}

/// The `[global]` table: global REST API access, request bounds, and cache lifetimes.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(default, deny_unknown_fields)]
#[schemars(transform = crate::configuration::declare_global_ranges)]
pub struct GlobalConfiguration {
    /// Defining registry defaults for package reads.
    pub registries: RegistryConfiguration,
    /// Whether package reads use the global REST API.
    pub enabled: bool,
    /// Base URL for global REST API requests. The client validates its URL form.
    pub endpoint: String,
    /// Environment variable containing the optional bearer token. The client validates its name.
    pub token_env: String,
    /// Connection timeout, 100ms to 30s.
    pub connect_timeout: Duration,
    /// Total request timeout across connection, response, delays, and attempts, 1s to 5m.
    pub request_timeout: Duration,
    /// Attempts one global API request makes, 1 to 5.
    #[schemars(range(min = 1, max = 5))]
    pub attempts: u64,
    /// Global API requests running at once, 1 to 32.
    #[schemars(range(min = 1, max = 32))]
    pub max_in_flight: u64,
    /// Most bytes in one global API request body. A larger body is refused before sending.
    pub max_request: ByteSize,
    /// Most bytes in one global API response body. A larger body is refused while reading.
    pub max_response: ByteSize,
    /// Most UTF-8 bytes in one source payload from the global API. The client also applies the
    /// advertised source bound, using the smaller value.
    pub max_source: ByteSize,
    /// Most original symbol records in one global edge page.
    #[schemars(range(min = 1))]
    pub max_symbols: u64,
    /// Most original source units in one global edge page.
    #[schemars(range(min = 1))]
    pub max_sources: u64,
    /// Most subjects in one global edge request.
    #[schemars(range(min = 1))]
    pub max_seeds: u64,
    /// Most selected kinds in one global edge request.
    #[schemars(range(min = 1))]
    pub max_kinds: u64,
    /// Most edge projections in one global edge group.
    #[schemars(range(min = 1))]
    pub max_edges: u64,
    /// Most occurrence projections in one global edge group.
    #[schemars(range(min = 1))]
    pub max_occurrences: u64,
    /// Capabilities cache lifetime, 1m to 24h.
    pub capabilities_ttl: Duration,
    /// Package-resolution cache lifetime, 1m to 24h.
    pub resolution_ttl: Duration,
    /// Unavailable-state cache lifetime, 1s to 1h.
    pub failure_ttl: Duration,
}

impl Default for GlobalConfiguration {
    fn default() -> Self {
        Self {
            enabled: true,
            registries: RegistryConfiguration::default(),
            endpoint: GLOBAL_ENDPOINT_DEFAULT.to_owned(),
            token_env: GLOBAL_TOKEN_ENV_DEFAULT.to_owned(),
            connect_timeout: Duration::from_millis(GLOBAL_CONNECT_TIMEOUT_MS_DEFAULT),
            request_timeout: Duration::from_millis(GLOBAL_REQUEST_TIMEOUT_MS_DEFAULT),
            attempts: 3,
            max_in_flight: 4,
            max_request: ByteSize::from_bytes(GLOBAL_REQUEST_BYTES_DEFAULT),
            max_response: ByteSize::from_bytes(GLOBAL_RESPONSE_BYTES_DEFAULT),
            max_source: ByteSize::from_bytes(GLOBAL_SOURCE_BYTES_DEFAULT),
            max_symbols: u64::from(GLOBAL_SYMBOLS_DEFAULT),
            max_sources: u64::from(GLOBAL_SOURCES_DEFAULT),
            max_seeds: u64::from(GLOBAL_SEEDS_DEFAULT),
            max_kinds: u64::from(GLOBAL_KINDS_DEFAULT),
            max_edges: u64::from(GLOBAL_EDGES_DEFAULT),
            max_occurrences: u64::from(GLOBAL_OCCURRENCES_DEFAULT),
            capabilities_ttl: Duration::from_millis(GLOBAL_CACHE_TTL_MS_DEFAULT),
            resolution_ttl: Duration::from_millis(GLOBAL_CACHE_TTL_MS_DEFAULT),
            failure_ttl: Duration::from_millis(GLOBAL_FAILURE_TTL_MS_DEFAULT),
        }
    }
}

impl GlobalConfiguration {
    /// The table's bounds in key order.
    fn violation(&self) -> Option<ConfigurationViolation> {
        first_out_of_range([
            (
                "global.connect_timeout",
                self.connect_timeout.milliseconds(),
                GLOBAL_CONNECT_TIMEOUT_MS_MIN,
                GLOBAL_CONNECT_TIMEOUT_MS_MAX,
            ),
            (
                "global.request_timeout",
                self.request_timeout.milliseconds(),
                GLOBAL_REQUEST_TIMEOUT_MS_MIN,
                GLOBAL_REQUEST_TIMEOUT_MS_MAX,
            ),
            (
                "global.attempts",
                self.attempts,
                GLOBAL_ATTEMPTS_MIN,
                GLOBAL_ATTEMPTS_MAX,
            ),
            (
                "global.max_in_flight",
                self.max_in_flight,
                GLOBAL_MAX_IN_FLIGHT_MIN,
                GLOBAL_MAX_IN_FLIGHT_MAX,
            ),
            (
                "global.max_request",
                self.max_request.bytes(),
                GLOBAL_REQUEST_BYTES_MIN,
                GLOBAL_REQUEST_BYTES_MAX,
            ),
            (
                "global.max_response",
                self.max_response.bytes(),
                GLOBAL_RESPONSE_BYTES_MIN,
                GLOBAL_RESPONSE_BYTES_MAX,
            ),
            (
                "global.max_source",
                self.max_source.bytes(),
                GLOBAL_SOURCE_BYTES_MIN,
                GLOBAL_SOURCE_BYTES_MAX,
            ),
            ("global.max_symbols", self.max_symbols, 1, u64::MAX),
            ("global.max_sources", self.max_sources, 1, u64::MAX),
            ("global.max_seeds", self.max_seeds, 1, u64::MAX),
            ("global.max_kinds", self.max_kinds, 1, u64::MAX),
            ("global.max_edges", self.max_edges, 1, u64::MAX),
            ("global.max_occurrences", self.max_occurrences, 1, u64::MAX),
            (
                "global.capabilities_ttl",
                self.capabilities_ttl.milliseconds(),
                GLOBAL_CAPABILITIES_TTL_MS_MIN,
                GLOBAL_CAPABILITIES_TTL_MS_MAX,
            ),
            (
                "global.resolution_ttl",
                self.resolution_ttl.milliseconds(),
                GLOBAL_RESOLUTION_TTL_MS_MIN,
                GLOBAL_RESOLUTION_TTL_MS_MAX,
            ),
            (
                "global.failure_ttl",
                self.failure_ttl.milliseconds(),
                GLOBAL_FAILURE_TTL_MS_MIN,
                GLOBAL_FAILURE_TTL_MS_MAX,
            ),
        ])
    }
}

/// Adds `rift:range` annotations for `GlobalConfiguration` quantity fields.
pub fn declare_global_ranges(schema: &mut Schema) {
    let ranges = [
        (
            "connect_timeout",
            GLOBAL_CONNECT_TIMEOUT_MS_MIN,
            GLOBAL_CONNECT_TIMEOUT_MS_MAX,
        ),
        (
            "request_timeout",
            GLOBAL_REQUEST_TIMEOUT_MS_MIN,
            GLOBAL_REQUEST_TIMEOUT_MS_MAX,
        ),
        (
            "capabilities_ttl",
            GLOBAL_CAPABILITIES_TTL_MS_MIN,
            GLOBAL_CAPABILITIES_TTL_MS_MAX,
        ),
        (
            "resolution_ttl",
            GLOBAL_RESOLUTION_TTL_MS_MIN,
            GLOBAL_RESOLUTION_TTL_MS_MAX,
        ),
        (
            "failure_ttl",
            GLOBAL_FAILURE_TTL_MS_MIN,
            GLOBAL_FAILURE_TTL_MS_MAX,
        ),
    ];
    let Some(properties) = schema
        .ensure_object()
        .get_mut("properties")
        .and_then(serde_json::Value::as_object_mut)
    else {
        return;
    };
    for (field, min, max) in ranges {
        if let Some(property) = properties
            .get_mut(field)
            .and_then(serde_json::Value::as_object_mut)
        {
            property.insert(
                "rift:range".to_owned(),
                serde_json::json!({
                    "min": String::from(Duration::from_millis(min)),
                    "max": String::from(Duration::from_millis(max)),
                }),
            );
        }
    }
    for (field, min, max) in [
        (
            "max_request",
            GLOBAL_REQUEST_BYTES_MIN,
            GLOBAL_REQUEST_BYTES_MAX,
        ),
        (
            "max_response",
            GLOBAL_RESPONSE_BYTES_MIN,
            GLOBAL_RESPONSE_BYTES_MAX,
        ),
        (
            "max_source",
            GLOBAL_SOURCE_BYTES_MIN,
            GLOBAL_SOURCE_BYTES_MAX,
        ),
    ] {
        if let Some(property) = properties
            .get_mut(field)
            .and_then(serde_json::Value::as_object_mut)
        {
            property.insert(
                "rift:range".to_owned(),
                serde_json::json!({
                    "min": String::from(ByteSize::from_bytes(min)),
                    "max": String::from(ByteSize::from_bytes(max)),
                }),
            );
        }
    }
}

/// One language entry's resolved LSP process.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ResolvedLspConfiguration<'configuration> {
    /// Shared process name, or absent for an inline process.
    pub name: Option<&'configuration str>,
    /// Process configuration selected by the language entry.
    pub configuration: &'configuration LspConfiguration,
}

/// The `[server]` table. Filesystem scans and parses run on a bounded
/// worker pool; this table sets the worker count, bounds the queue wait,
/// sets how long the server serves with no request before it stops, and
/// selects the loopback port. The server reads the table at startup, so a
/// change applies on the next start.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(default, deny_unknown_fields)]
#[schemars(transform = crate::schema::declare_server_ranges)]
pub struct ServerConfiguration {
    /// Workers running blocking filesystem and parser operations at once, 1 to 64.
    #[schemars(range(min = 1, max = 64))]
    pub num_workers: u64,
    /// Workspaces one repository process may retain, 1 to 64.
    #[schemars(range(min = 1, max = 64))]
    pub workspaces: u64,
    /// Wall-clock bound one request waits for a free worker, 1ms to 1h.
    pub worker_queue_timeout: Duration,
    /// Wall-clock span after the last served request completes that stops
    /// the server while no request remains active, 1s to 1d.
    pub idle_timeout: Duration,
    /// Wall-clock bound one request waits for the workspace's index and
    /// its language services to prove they are ready to answer, 1s to 1h.
    /// One deadline: index validation starts it, and once a request
    /// resolves the languages it needs, waiting on those services spends
    /// what remains of it.
    pub readiness_timeout: Duration,
    /// Maximum span between background filesystem validations, 1s to 1h.
    /// Requests and filesystem events do not reset this interval.
    pub validation_interval: Duration,
    /// Maximum span publication waits for the worktree's Git index lock,
    /// 1ms to 30s. A lock retained past this bound is logged and passed.
    pub version_control_timeout: Duration,
    /// The exact loopback port the server binds, 1024 or above. Excludes
    /// `port_range`; omitted, the server picks from `port_range` or the
    /// default serving range.
    #[schemars(range(min = 1_024))]
    pub port: Option<u16>,
    /// The loopback range the server picks its port from. Excludes `port`;
    /// omitted, the default serving range applies.
    pub port_range: Option<PortRange>,
}

impl Default for ServerConfiguration {
    fn default() -> Self {
        Self {
            num_workers: 4,
            workspaces: SERVER_WORKSPACES_DEFAULT,
            worker_queue_timeout: Duration::from_millis(30_000),
            idle_timeout: Duration::from_millis(1_800_000),
            readiness_timeout: Duration::from_millis(SERVER_READINESS_TIMEOUT_MS_DEFAULT),
            validation_interval: Duration::from_millis(30_000),
            version_control_timeout: Duration::from_millis(3_000),
            port: None,
            port_range: None,
        }
    }
}

/// The `server.port_range` table: the inclusive loopback range the server
/// picks the first free port from.
#[derive(Clone, Copy, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PortRange {
    /// The lowest port the server may bind, 1024 or above.
    #[schemars(range(min = 1_024))]
    pub min: u16,
    /// The highest port the server may bind, at or above `min`.
    #[schemars(range(min = 1_024))]
    pub max: u16,
}

impl ServerConfiguration {
    /// The table's bounds in key order.
    fn violation(&self) -> Option<ConfigurationViolation> {
        first_out_of_range([
            (
                "server.num_workers",
                self.num_workers,
                1,
                SERVER_NUM_WORKERS_MAX,
            ),
            (
                "server.workspaces",
                self.workspaces,
                1,
                SERVER_WORKSPACES_MAX,
            ),
            (
                "server.worker_queue_timeout",
                self.worker_queue_timeout.milliseconds(),
                1,
                SERVER_QUEUE_TIMEOUT_MS_MAX,
            ),
            (
                "server.idle_timeout",
                self.idle_timeout.milliseconds(),
                SERVER_IDLE_TIMEOUT_MS_MIN,
                SERVER_IDLE_TIMEOUT_MS_MAX,
            ),
            (
                "server.readiness_timeout",
                self.readiness_timeout.milliseconds(),
                SERVER_READINESS_TIMEOUT_MS_MIN,
                SERVER_READINESS_TIMEOUT_MS_MAX,
            ),
            (
                "server.validation_interval",
                self.validation_interval.milliseconds(),
                SERVER_VALIDATION_INTERVAL_MS_MIN,
                SERVER_VALIDATION_INTERVAL_MS_MAX,
            ),
            (
                "server.version_control_timeout",
                self.version_control_timeout.milliseconds(),
                1,
                SERVER_VERSION_CONTROL_TIMEOUT_MS_MAX,
            ),
        ])
        .or_else(|| self.port_violation())
    }

    /// The port-selection contracts, checked after the numeric rows.
    fn port_violation(&self) -> Option<ConfigurationViolation> {
        match (self.port, self.port_range) {
            (Some(_), Some(_)) => Some(ConfigurationViolation::PortSelectionConflict),
            (Some(port), None) => first_out_of_range([(
                "server.port",
                u64::from(port),
                u64::from(SERVER_PORT_FLOOR),
                u64::from(u16::MAX),
            )]),
            (None, Some(range)) => range.violation(),
            (None, None) => None,
        }
    }

    /// The inclusive port range binding selects from: the pinned `port`,
    /// the configured `port_range`, or the default serving range.
    #[must_use]
    pub fn serving_ports(&self) -> std::ops::RangeInclusive<u16> {
        match (self.port, self.port_range) {
            (Some(port), _) => port..=port,
            (None, Some(range)) => range.min..=range.max,
            (None, None) => SERVER_PORT_MIN..=SERVER_PORT_MAX,
        }
    }
}

impl PortRange {
    /// The range's bounds: both ends selectable, and the range running
    /// forward.
    fn violation(self) -> Option<ConfigurationViolation> {
        first_out_of_range([
            (
                "server.port_range.min",
                u64::from(self.min),
                u64::from(SERVER_PORT_FLOOR),
                u64::from(u16::MAX),
            ),
            (
                "server.port_range.max",
                u64::from(self.max),
                u64::from(SERVER_PORT_FLOOR),
                u64::from(u16::MAX),
            ),
        ])
        .or_else(|| {
            (self.max < self.min).then_some(ConfigurationViolation::PortRangeInverted {
                min: self.min,
                max: self.max,
            })
        })
    }
}

/// The `[logs]` table bounds log delivery, retention, capture, and metric attribute sets.
///
/// The server records diagnostics in `.rift/metrics`, where `rift server logs` reads them.
/// The table also bounds stall reports and standard error that is not a terminal.
/// The server reads the table at startup, so a change applies on the next start.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(default, deny_unknown_fields)]
#[schemars(transform = crate::schema::declare_logs_ranges)]
pub struct LogsConfiguration {
    /// Records the store keeps before the oldest are dropped, 100 to 1000000.
    #[schemars(range(min = 100, max = 1_000_000))]
    pub retention_records: u64,
    /// Records one log subscription holds before it drops and counts, 1 to 65536.
    #[schemars(range(min = 1, max = 65_536))]
    pub queue_records: u64,
    /// Wait before the drain writes a partial batch, 1ms to 1h.
    pub flush_interval: Duration,
    /// Wait before the drain retries a batch the store refused, 1ms to 1h.
    pub retry_interval: Duration,
    /// Attribute sets one metric instrument holds before overflow, 1 to 65536.
    #[schemars(range(min = 1, max = 65_536))]
    pub cardinality_limit: u64,
    /// Which targets are recorded, in the `RUST_LOG` spelling `tracing` takes:
    /// comma-separated `target=level` pairs. A target this filter excludes
    /// never reaches the store, whatever the stderr diagnostics carry.
    #[schemars(length(max = 512))]
    pub capture: String,
    /// Age past which an operation, lock wait, or held lock still open is reported
    /// once, as a record of the operations in flight, 1s to 1h.
    pub stall_delay: Duration,
    /// Bytes the server's standard error passes, when it is not a terminal, before it
    /// prints one notice and discards the rest, 1kb to 1gb. The log drain's stop records
    /// the bytes discarded.
    pub stderr_limit: ByteSize,
}

impl Default for LogsConfiguration {
    fn default() -> Self {
        Self {
            retention_records: LOGS_RETENTION_RECORDS_DEFAULT,
            queue_records: LOGS_QUEUE_RECORDS_DEFAULT,
            flush_interval: Duration::from_millis(LOGS_FLUSH_INTERVAL_MS_DEFAULT),
            retry_interval: Duration::from_millis(LOGS_RETRY_INTERVAL_MS_DEFAULT),
            cardinality_limit: LOGS_CARDINALITY_LIMIT_DEFAULT,
            capture: LOGS_CAPTURE_DEFAULT.to_owned(),
            stall_delay: Duration::from_millis(LOGS_STALL_DELAY_MS_DEFAULT),
            stderr_limit: ByteSize::from_bytes(LOGS_STDERR_BYTES_DEFAULT),
        }
    }
}

impl LogsConfiguration {
    /// The table's bounds in key order.
    fn violation(&self) -> Option<ConfigurationViolation> {
        first_out_of_range([
            (
                "logs.retention_records",
                self.retention_records,
                LOGS_RETENTION_RECORDS_MIN,
                LOGS_RETENTION_RECORDS_MAX,
            ),
            (
                "logs.queue_records",
                self.queue_records,
                1,
                LOGS_QUEUE_RECORDS_MAX,
            ),
            (
                "logs.cardinality_limit",
                self.cardinality_limit,
                1,
                LOGS_CARDINALITY_LIMIT_MAX,
            ),
        ])
        .or_else(|| self.capture_violation())
        .or_else(|| {
            first_out_of_range([
                (
                    "logs.flush_interval",
                    self.flush_interval.milliseconds(),
                    LOGS_DELIVERY_MS_MIN,
                    LOGS_DELIVERY_MS_MAX,
                ),
                (
                    "logs.retry_interval",
                    self.retry_interval.milliseconds(),
                    LOGS_DELIVERY_MS_MIN,
                    LOGS_DELIVERY_MS_MAX,
                ),
                (
                    "logs.stall_delay",
                    self.stall_delay.milliseconds(),
                    LOGS_STALL_DELAY_MS_MIN,
                    LOGS_STALL_DELAY_MS_MAX,
                ),
                (
                    "logs.stderr_limit",
                    self.stderr_limit.bytes(),
                    LOGS_STDERR_BYTES_MIN,
                    LOGS_STDERR_BYTES_MAX,
                ),
            ])
        })
    }

    /// The capture filter's own bound, checked after the numeric rows.
    fn capture_violation(&self) -> Option<ConfigurationViolation> {
        first_out_of_range([(
            "logs.capture",
            self.capture.len() as u64,
            0,
            LOGS_CAPTURE_BYTES_MAX as u64,
        )])
    }
}

/// The `[providers]` table: the built-in providers run without
/// configuration, and this table bounds or disables them.
#[derive(Clone, Debug, Default, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct ProvidersConfiguration {
    /// The history provider's budget.
    pub history: HistoryConfiguration,
    /// The bounds every syntax provider parses one source under.
    pub syntax: SyntaxConfiguration,
}

/// The `[providers.syntax]` table. A syntax provider's cost scales with the
/// source it parses, so each source is bounded by size, syntax element count, and
/// nesting depth; a source past any bound is left out of the index.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(default, deny_unknown_fields)]
#[schemars(transform = crate::schema::declare_syntax_ranges)]
pub struct SyntaxConfiguration {
    /// Bytes of one source a provider parses, 1b to 64mb.
    pub max_file: ByteSize,
    /// Syntax syntax elements one source may produce.
    #[schemars(range(min = 1, max = 100_000_000))]
    pub max_syntax_elements: u64,
    /// Nesting one source's syntax tree may reach.
    #[schemars(range(min = 1, max = 65_536))]
    pub max_depth: u64,
    /// Explicit framework context for matching source paths. Automatic context reads
    /// the source's own package and component for frameworks a selection does not supply.
    #[schemars(length(max = 256))]
    pub frameworks: Vec<SyntaxFrameworkConfiguration>,
}

/// One explicit framework context, selected by workspace-relative path patterns.
#[derive(Clone, Debug, Default, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct SyntaxFrameworkConfiguration {
    /// Source paths this context applies to. An empty list selects no source.
    #[schemars(length(max = 256))]
    pub include: Vec<crate::read::PathPattern>,
    /// Treat matching HTML sources and owned TypeScript templates as Angular.
    pub angular: bool,
    /// Tailwind major version whose directives and static classes are interpreted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tailwind: Option<TailwindVersion>,
}

/// Tailwind versions with distinct stylesheet and configuration syntax.
#[derive(Clone, Copy, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TailwindVersion {
    /// Tailwind 3 uses configuration files and `@tailwind` directives.
    V3,
    /// Tailwind 4 uses stylesheet imports, theme declarations, and custom utilities.
    V4,
}

impl Default for SyntaxConfiguration {
    fn default() -> Self {
        Self {
            max_file: ByteSize::from_bytes(SYNTAX_FILE_BYTES_DEFAULT),
            max_syntax_elements: SYNTAX_ELEMENTS_DEFAULT,
            max_depth: SYNTAX_DEPTH_DEFAULT,
            frameworks: Vec::new(),
        }
    }
}

impl SyntaxConfiguration {
    /// The table's bounds in key order.
    #[must_use]
    pub fn violation(&self) -> Option<ConfigurationViolation> {
        first_out_of_range([
            (
                "providers.syntax.max_file",
                self.max_file.bytes(),
                1,
                SYNTAX_FILE_BYTES_MAX,
            ),
            (
                "providers.syntax.max_syntax_elements",
                self.max_syntax_elements,
                1,
                SYNTAX_ELEMENTS_MAX,
            ),
            (
                "providers.syntax.max_depth",
                self.max_depth,
                1,
                SYNTAX_DEPTH_MAX,
            ),
            (
                "providers.syntax.frameworks",
                self.frameworks.len() as u64,
                0,
                SYNTAX_FRAMEWORKS_MAX as u64,
            ),
        ])
        .or_else(|| {
            self.frameworks.iter().find_map(|framework| {
                first_out_of_range([(
                    "providers.syntax.frameworks.include",
                    framework.include.len() as u64,
                    0,
                    SYNTAX_FRAMEWORK_PATTERNS_MAX as u64,
                )])
                .or_else(|| {
                    path_patterns_violation(
                        "providers.syntax.frameworks.include",
                        &framework.include,
                    )
                })
            })
        })
    }
}

/// The `[providers.history]` table. The history provider analyzes the revisions its
/// strategy selects into the history store, one repository-wide store every worktree
/// reads, and fills it in the background: `max_revisions` bounds what the store holds,
/// and the batch and CPU-share keys bound what one fill costs the machine. The server
/// reads the table at startup, so a change applies on the next start.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(default, deny_unknown_fields)]
#[schemars(transform = crate::schema::declare_history_ranges)]
pub struct HistoryConfiguration {
    /// Whether the history provider runs at all.
    pub enabled: bool,
    /// Revisions to keep, newest first, from 1 to 100000. Under `everything` the bound
    /// applies to the default branch and to the commits each live worktree adds. Under
    /// `selective` it applies to releases.
    #[schemars(range(min = 1, max = 100_000))]
    pub max_revisions: u64,
    /// Tree entries one revision read visits and changed paths one history commit collects,
    /// 1 to 5000000. A larger revision tree is refused; a larger changed-path set makes the
    /// history commit a boundary whose changes are unknown.
    #[schemars(range(min = 1, max = 5_000_000))]
    pub tree_entries: u64,
    /// Tags one release selection reads, 1 to 5000000, including tags that name no commit
    /// or match no release pattern. A larger tag set is refused.
    #[schemars(range(min = 1, max = 5_000_000))]
    pub release_tags: u64,
    /// Deleted files one history commit pairs for declaration moves, after pure renames,
    /// 1 to 65536. A commit past this bound keeps introduced declarations without pairing
    /// moves. Raising the bound increases the work to find each moved declaration.
    #[schemars(range(min = 1, max = 65_536))]
    pub move_deletions: u64,
    /// Which revisions the history store analyzes.
    pub strategy: HistoryStrategy,
    /// Tag names or tag patterns naming the releases `selective` analyzes, such as `v1.*`,
    /// at most 64. The releases order by the version each tag name spells once the
    /// pattern's literal text up to its first digit or wildcard is removed; a tag whose
    /// rest is no version is left out. Only `selective` reads them.
    #[schemars(length(max = 64))]
    pub releases: Vec<String>,
    /// Commits one history store batch writes, 1 to 10000.
    #[schemars(range(min = 1, max = 10_000))]
    pub batch_commits: u64,
    /// Parsed bytes one history store batch holds past its first commit, 1kb to 1gb. A
    /// commit that parses more is a batch of its own.
    pub batch_size: ByteSize,
    /// The share of one core the history task parses at, above 0.0 up to 1.0: after each
    /// commit it pauses long enough to hold the share.
    #[schemars(range(min = 0.0, max = 1.0))]
    pub cpu_share: f64,
}

impl Default for HistoryConfiguration {
    fn default() -> Self {
        Self {
            enabled: true,
            max_revisions: HISTORY_REVISIONS_DEFAULT,
            tree_entries: HISTORY_TREE_ENTRIES_DEFAULT,
            release_tags: HISTORY_RELEASE_TAGS_DEFAULT,
            move_deletions: HISTORY_MOVE_DELETIONS_DEFAULT,
            strategy: HistoryStrategy::Everything,
            releases: Vec::new(),
            batch_commits: HISTORY_BATCH_COMMITS_DEFAULT,
            batch_size: ByteSize::from_bytes(HISTORY_BATCH_BYTES_DEFAULT),
            cpu_share: HISTORY_CPU_SHARE_DEFAULT,
        }
    }
}

/// Which revisions the history store analyzes.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HistoryStrategy {
    /// The newest first-parent commits on the default branch and the newest first-parent
    /// commits each live worktree adds outside its history, up to `max_revisions` apiece.
    #[default]
    Everything,
    /// The newest `max_revisions` of the releases `releases` names, in version order, each
    /// compared with the release before it.
    Selective,
}

impl HistoryConfiguration {
    /// The table's bounds in key order, then the release rules.
    fn violation(&self) -> Option<ConfigurationViolation> {
        first_out_of_range([
            (
                "providers.history.max_revisions",
                self.max_revisions,
                1,
                HISTORY_REVISIONS_MAX,
            ),
            (
                "providers.history.tree_entries",
                self.tree_entries,
                1,
                HISTORY_TREE_ENTRIES_MAX,
            ),
            (
                "providers.history.release_tags",
                self.release_tags,
                1,
                HISTORY_RELEASE_TAGS_MAX,
            ),
            (
                "providers.history.move_deletions",
                self.move_deletions,
                1,
                HISTORY_MOVE_DELETIONS_MAX,
            ),
            (
                "providers.history.releases",
                self.releases.len() as u64,
                0,
                CONFIGURATION_PATTERNS_MAX as u64,
            ),
            (
                "providers.history.batch_commits",
                self.batch_commits,
                1,
                HISTORY_BATCH_COMMITS_MAX,
            ),
            (
                "providers.history.batch_size",
                self.batch_size.bytes(),
                HISTORY_BATCH_BYTES_MIN,
                HISTORY_BATCH_BYTES_MAX,
            ),
        ])
        .or_else(|| self.cpu_share_violation())
        .or_else(|| self.releases_violation())
    }

    /// The CPU share's rule: finite, above 0, and at most 1.
    fn cpu_share_violation(&self) -> Option<ConfigurationViolation> {
        let share = self.cpu_share;
        let accepted = share.is_finite() && share > 0.0 && share <= 1.0;
        (!accepted).then_some(ConfigurationViolation::HistoryCpuShareInvalid { share })
    }

    /// The release rules: `selective` names at least one release, only `selective` names
    /// any, and every pattern keeps its form.
    fn releases_violation(&self) -> Option<ConfigurationViolation> {
        match (self.strategy, self.releases.is_empty()) {
            (HistoryStrategy::Selective, true) => {
                return Some(ConfigurationViolation::HistoryReleasesMissing);
            }
            (HistoryStrategy::Everything, false) => {
                return Some(ConfigurationViolation::HistoryReleasesOutsideSelective);
            }
            _ => {}
        }
        self.releases.iter().find_map(|pattern| {
            release_pattern_form_violation(pattern).map(|detail| {
                ConfigurationViolation::HistoryReleasePatternInvalid {
                    pattern: pattern.clone(),
                    detail,
                }
            })
        })
    }
}

/// The form rule one release pattern breaks, as the refusal's account of it: empty,
/// longer than [`HISTORY_RELEASE_PATTERN_BYTES_MAX`], or carrying whitespace or a control
/// character, which no tag name git accepts carries. Whether the pattern compiles as a glob
/// is decided where the glob parser runs, beside the history fill.
fn release_pattern_form_violation(pattern: &str) -> Option<String> {
    let unspellable = |character: char| character.is_whitespace() || character.is_control();
    match pattern {
        "" => Some("the pattern is empty".to_owned()),
        _ if pattern.len() > HISTORY_RELEASE_PATTERN_BYTES_MAX => Some(format!(
            "the pattern is longer than {HISTORY_RELEASE_PATTERN_BYTES_MAX} bytes"
        )),
        _ if pattern.chars().any(unspellable) => Some(
            "the pattern carries whitespace or a control character, which no tag name git \
             accepts carries"
                .to_owned(),
        ),
        _ => None,
    }
}

/// The `[execution]` table. Exact language entries enable execution; this
/// table owns the workspace-wide bounds.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(default, deny_unknown_fields)]
#[schemars(transform = crate::schema::declare_execution_ranges)]
pub struct ExecutionConfiguration {
    /// Bytes one submitted block may hold, 1b to 32kb.
    pub max_code: ByteSize,
    /// Wall-clock bound per evaluation, 1ms to 1d.
    pub max_timeout: Duration,
    /// Bytes each captured stream keeps, up to 16kb.
    pub max_output: ByteSize,
    /// Evaluations running at once across the whole workspace.
    #[schemars(range(min = 1, max = 64))]
    pub max_concurrent: u64,
}

impl Default for ExecutionConfiguration {
    fn default() -> Self {
        Self {
            max_code: ByteSize::from_bytes(16 << 10),
            max_timeout: Duration::from_millis(30_000),
            max_output: ByteSize::from_bytes(8 << 10),
            max_concurrent: 2,
        }
    }
}

impl ExecutionConfiguration {
    /// The table's bounds in key order.
    fn violation(&self) -> Option<ConfigurationViolation> {
        let limits = [
            (
                "execution.max_code",
                self.max_code.bytes(),
                1,
                EXECUTION_CODE_BYTES_MAX,
            ),
            (
                "execution.max_timeout",
                self.max_timeout.milliseconds(),
                1,
                EXECUTION_TIMEOUT_MS_MAX,
            ),
            (
                "execution.max_output",
                self.max_output.bytes(),
                0,
                EXECUTION_OUTPUT_BYTES_MAX,
            ),
            (
                "execution.max_concurrent",
                self.max_concurrent,
                1,
                EXECUTION_CONCURRENT_MAX,
            ),
        ];
        first_out_of_range(limits)
    }
}

/// The `[search]` table. `ranking` weighs the ranking inputs against each
/// other, `lexical` and `vector` bound the two indexed rankings, `text`
/// bounds the lexical chunks derived from visible text files,
/// `pool_slots`, `busy_timeout`, and `journal_size_limit` bound the `SQLite`
/// connections of the index database and of the vectors database, and the
/// `pattern_` keys bound one regex `pattern` search.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(default, deny_unknown_fields)]
#[schemars(transform = crate::schema::declare_search_ranges)]
pub struct SearchConfiguration {
    /// Transport bounds for retained graph query answers.
    pub query: crate::query::QueryConfiguration,
    /// Scope a `SERVICE :search` reads when it selects no `:scope`: `local`, `global`, or
    /// `all`. The server refuses a scope that selects one project or profile.
    #[schemars(schema_with = "crate::schema::default_scope_schema")]
    pub default_scope: SearchScope,
    /// Most results one local search or symbol lookup collects, 1 to 10000.
    /// An answer that reaches this bound warns `results_truncated`.
    #[schemars(range(min = 1, max = 10_000))]
    pub results: u64,
    /// Work units one complete closest-declaration ranking may reserve, 1 to 1073741824.
    /// Exhaustion discards all alternatives and reports the configured bound.
    #[schemars(range(min = 1, max = 1_073_741_824))]
    pub symbol_alternatives_work: u64,
    /// Work units reserved per input byte before lowercase allocation, 12 to 1024.
    /// Twelve covers three lowercase characters of at most four UTF-8 bytes each.
    /// Larger values reserve more work without changing lowercase mappings.
    #[schemars(range(min = 12, max = 1024))]
    pub symbol_alternatives_lowercase_work: u64,
    /// Chunking policy for visible text files in lexical search.
    pub text: TextSearchConfiguration,
    /// How many units the lexical index holds.
    pub lexical: LexicalSearchConfiguration,
    /// What each ranking input contributes to a fused score.
    pub ranking: RankingConfiguration,
    /// The embedding model that adds vector ranking, and the bounds its
    /// preparation runs under.
    pub vector: VectorSearchConfiguration,
    /// Pooled `SQLite` connections the index database may open at once, and
    /// separately the vectors database, 1 to 16.
    #[schemars(range(min = 1, max = 16))]
    #[serde(default = "default_search_pool_slots")]
    pub pool_slots: u64,
    /// Wall-clock budget one caller waits for a free pooled connection, and
    /// one connection waits for a database lock held by another process
    /// before `SQLITE_BUSY`, 100ms to 30s.
    #[serde(default = "default_search_busy_timeout")]
    pub busy_timeout: Duration,
    /// Size the write-ahead log of `.rift/index`, and separately of
    /// `.rift/vectors`, is cut back to at the commit that restarts it after a
    /// checkpoint, 0b to 64gb. A transaction larger than this still grows the
    /// log past it until that commit.
    pub journal_size_limit: ByteSize,
    /// Most bytes the matcher one search `pattern` compiles to may take, 64kb to
    /// 64mb. A pattern whose matcher compiles past it is refused naming this key.
    pub pattern_compiled_size: ByteSize,
    /// Most rows of the trigram index one `pattern` search reads to select the
    /// files it verifies, 100 to 1000000, counted once per chunk of a large file.
    /// A search whose selection passes it is refused naming this key. Rows the
    /// trigram index does not hold yet are verified within what the selection
    /// leaves of it; past that, the search answers from the rows the index holds
    /// and warns `pattern_index_preparing`.
    #[schemars(range(min = 100, max = 1_000_000))]
    pub pattern_candidate_rows: u64,
    /// Most file text one `pattern` search verifies, 1mb to 64gb. A search that
    /// would verify more is refused naming this key. Rows the trigram index does
    /// not hold yet are left out rather than verified past it, and the answer
    /// warns `pattern_index_preparing`.
    pub pattern_verified_size: ByteSize,
    /// Most matches one file contributes to a `pattern` search, 1 to 100000. A
    /// file past it is cut there, and the answer warns
    /// `pattern_matches_truncated`.
    #[schemars(range(min = 1, max = 100_000))]
    pub pattern_matches_per_file: u64,
}

impl Default for SearchConfiguration {
    fn default() -> Self {
        Self {
            query: crate::query::QueryConfiguration::default(),
            default_scope: SearchScope::Local,
            results: SEARCH_RESULTS_DEFAULT,
            symbol_alternatives_work: SEARCH_SYMBOL_ALTERNATIVES_WORK_DEFAULT,
            symbol_alternatives_lowercase_work: SEARCH_SYMBOL_ALTERNATIVES_LOWERCASE_WORK_DEFAULT,
            text: TextSearchConfiguration::default(),
            lexical: LexicalSearchConfiguration::default(),
            ranking: RankingConfiguration::default(),
            vector: VectorSearchConfiguration::default(),
            pool_slots: SEARCH_POOL_SLOTS_DEFAULT,
            busy_timeout: default_search_busy_timeout(),
            journal_size_limit: ByteSize::from_bytes(SEARCH_JOURNAL_SIZE_LIMIT_BYTES_DEFAULT),
            pattern_compiled_size: ByteSize::from_bytes(SEARCH_PATTERN_COMPILED_BYTES_DEFAULT),
            pattern_candidate_rows: SEARCH_PATTERN_CANDIDATE_ROWS_DEFAULT,
            pattern_verified_size: ByteSize::from_bytes(SEARCH_PATTERN_VERIFIED_BYTES_DEFAULT),
            pattern_matches_per_file: SEARCH_PATTERN_MATCHES_PER_FILE_DEFAULT,
        }
    }
}

impl SearchConfiguration {
    /// The `[search.lexical]`, `[search.ranking]`, `[search.vector]`, and
    /// `[search.text]` tables' own rules, then `default_scope`, then this table's
    /// numeric bounds, in key order.
    fn violation(&self) -> Option<ConfigurationViolation> {
        self.lexical
            .violation()
            .or_else(|| self.ranking.violation())
            .or_else(|| self.vector.violation())
            .or_else(|| self.query.violation())
            .or_else(|| self.text.violation())
            .or_else(|| self.default_scope_violation())
            .or_else(|| {
                first_out_of_range([
                    (
                        "search.results",
                        self.results,
                        SEARCH_RESULTS_MIN,
                        SEARCH_RESULTS_MAX,
                    ),
                    (
                        "search.symbol_alternatives_work",
                        self.symbol_alternatives_work,
                        SEARCH_SYMBOL_ALTERNATIVES_WORK_MIN,
                        SEARCH_SYMBOL_ALTERNATIVES_WORK_MAX,
                    ),
                    (
                        "search.symbol_alternatives_lowercase_work",
                        self.symbol_alternatives_lowercase_work,
                        SEARCH_SYMBOL_ALTERNATIVES_LOWERCASE_WORK_MIN,
                        SEARCH_SYMBOL_ALTERNATIVES_LOWERCASE_WORK_MAX,
                    ),
                    (
                        "search.pool_slots",
                        self.pool_slots,
                        SEARCH_POOL_SLOTS_MIN,
                        SEARCH_POOL_SLOTS_MAX,
                    ),
                    (
                        "search.busy_timeout",
                        self.busy_timeout.milliseconds(),
                        SEARCH_BUSY_TIMEOUT_MS_MIN,
                        SEARCH_BUSY_TIMEOUT_MS_MAX,
                    ),
                    (
                        "search.journal_size_limit",
                        self.journal_size_limit.bytes(),
                        SEARCH_JOURNAL_SIZE_LIMIT_BYTES_MIN,
                        SEARCH_JOURNAL_SIZE_LIMIT_BYTES_MAX,
                    ),
                    (
                        "search.pattern_compiled_size",
                        self.pattern_compiled_size.bytes(),
                        SEARCH_PATTERN_COMPILED_BYTES_MIN,
                        SEARCH_PATTERN_COMPILED_BYTES_MAX,
                    ),
                    (
                        "search.pattern_candidate_rows",
                        self.pattern_candidate_rows,
                        SEARCH_PATTERN_CANDIDATE_ROWS_MIN,
                        SEARCH_PATTERN_CANDIDATE_ROWS_MAX,
                    ),
                    (
                        "search.pattern_verified_size",
                        self.pattern_verified_size.bytes(),
                        SEARCH_PATTERN_VERIFIED_BYTES_MIN,
                        SEARCH_PATTERN_VERIFIED_BYTES_MAX,
                    ),
                    (
                        "search.pattern_matches_per_file",
                        self.pattern_matches_per_file,
                        SEARCH_PATTERN_MATCHES_PER_FILE_MIN,
                        SEARCH_PATTERN_MATCHES_PER_FILE_MAX,
                    ),
                ])
            })
    }

    /// Refuses a `default_scope` outside [`SEARCH_DEFAULT_SCOPES`].
    fn default_scope_violation(&self) -> Option<ConfigurationViolation> {
        let accepted = SEARCH_DEFAULT_SCOPES.contains(&self.default_scope);
        (!accepted).then(|| ConfigurationViolation::SearchDefaultScopeInvalid {
            scope: self.default_scope.clone(),
        })
    }
}

/// Scopes `search.default_scope` accepts: the ones that select no single project or
/// profile.
pub const SEARCH_DEFAULT_SCOPES: [SearchScope; 3] =
    [SearchScope::Local, SearchScope::Global, SearchScope::All];
/// `search.pool_slots` connections accepted, at least.
pub const SEARCH_POOL_SLOTS_MIN: u64 = 1;
/// `search.pool_slots` connections accepted, at most.
pub const SEARCH_POOL_SLOTS_MAX: u64 = 16;
/// `search.pool_slots` value used when the key is absent.
const SEARCH_POOL_SLOTS_DEFAULT: u64 = 4;
/// Milliseconds `search.busy_timeout` may hold, at least.
pub const SEARCH_BUSY_TIMEOUT_MS_MIN: u64 = 100;
/// Milliseconds `search.busy_timeout` may hold, at most: thirty seconds.
pub const SEARCH_BUSY_TIMEOUT_MS_MAX: u64 = 30_000;
/// Milliseconds `search.busy_timeout` holds when the key is absent.
const SEARCH_BUSY_TIMEOUT_MS_DEFAULT: u64 = 5_000;
/// Bytes `search.journal_size_limit` may hold, at least: `0b` cuts the log to its
/// smallest size at each restart.
pub const SEARCH_JOURNAL_SIZE_LIMIT_BYTES_MIN: u64 = 0;
/// Bytes `search.journal_size_limit` may hold, at most: the most text `[source]
/// workspace_size` lets a workspace hold.
pub const SEARCH_JOURNAL_SIZE_LIMIT_BYTES_MAX: u64 = crate::source::SOURCE_WORKSPACE_BYTES_MAX;
/// Bytes `search.journal_size_limit` holds when the key is absent.
const SEARCH_JOURNAL_SIZE_LIMIT_BYTES_DEFAULT: u64 = 64 << 20;
/// Bytes `search.pattern_compiled_size` may hold, at least: room for a pattern of a few
/// Unicode word classes, the largest the text-search evaluation compiled at 51,116 bytes.
pub const SEARCH_PATTERN_COMPILED_BYTES_MIN: u64 = 64 << 10;
/// Bytes `search.pattern_compiled_size` may hold, at most.
pub const SEARCH_PATTERN_COMPILED_BYTES_MAX: u64 = 64 << 20;
/// Bytes `search.pattern_compiled_size` holds when the key is absent: a tenth of the
/// `regex` crate's own 10 MiB default.
const SEARCH_PATTERN_COMPILED_BYTES_DEFAULT: u64 = 1 << 20;
/// Rows `search.pattern_candidate_rows` may hold, at least.
pub const SEARCH_PATTERN_CANDIDATE_ROWS_MIN: u64 = 100;
/// Rows `search.pattern_candidate_rows` may hold, at most.
pub const SEARCH_PATTERN_CANDIDATE_ROWS_MAX: u64 = 1_000_000;
/// Rows `search.pattern_candidate_rows` holds when the key is absent.
const SEARCH_PATTERN_CANDIDATE_ROWS_DEFAULT: u64 = 10_000;
/// Bytes `search.pattern_verified_size` may hold, at least.
pub const SEARCH_PATTERN_VERIFIED_BYTES_MIN: u64 = 1 << 20;
/// Bytes `search.pattern_verified_size` may hold, at most: the most text `[source]
/// workspace_size` lets a workspace hold.
pub const SEARCH_PATTERN_VERIFIED_BYTES_MAX: u64 = crate::source::SOURCE_WORKSPACE_BYTES_MAX;
/// Bytes `search.pattern_verified_size` holds when the key is absent.
const SEARCH_PATTERN_VERIFIED_BYTES_DEFAULT: u64 = 128 << 20;
/// Matches `search.pattern_matches_per_file` may hold, at least.
pub const SEARCH_PATTERN_MATCHES_PER_FILE_MIN: u64 = 1;
/// Matches `search.pattern_matches_per_file` may hold, at most.
pub const SEARCH_PATTERN_MATCHES_PER_FILE_MAX: u64 = 100_000;
/// Matches `search.pattern_matches_per_file` holds when the key is absent.
const SEARCH_PATTERN_MATCHES_PER_FILE_DEFAULT: u64 = 1_000;

/// `search.ranking.fusion_k` accepted, at least.
pub const SEARCH_FUSION_K_MIN: u64 = 1;
/// `search.ranking.fusion_k` accepted, at most.
pub const SEARCH_FUSION_K_MAX: u64 = 1_000;
/// `search.ranking.fusion_k` when the key is absent: the value the
/// reciprocal-rank fusion paper uses, and the one the fusion library
/// defaults to.
const SEARCH_FUSION_K_DEFAULT: u64 = 60;

fn default_search_fusion_k() -> u64 {
    SEARCH_FUSION_K_DEFAULT
}

fn default_search_pool_slots() -> u64 {
    SEARCH_POOL_SLOTS_DEFAULT
}

fn default_search_busy_timeout() -> Duration {
    Duration::from_millis(SEARCH_BUSY_TIMEOUT_MS_DEFAULT)
}

/// Whether the three ranking weights form a usable set: each finite and
/// between 0 and 1, and at least one strictly positive. They need not sum to
/// 1, because the executor normalizes the weights of the inputs that
/// answered; a set of zeros leaves nothing to normalize and is refused.
fn search_weights_violation(
    identifier: f64,
    lexical: f64,
    vector: f64,
) -> Option<ConfigurationViolation> {
    let within_unit = |weight: f64| weight.is_finite() && (0.0..=1.0).contains(&weight);
    let bounded = within_unit(identifier) && within_unit(lexical) && within_unit(vector);
    let positive = identifier > 0.0 || lexical > 0.0 || vector > 0.0;
    let valid = bounded && positive;
    (!valid).then_some(ConfigurationViolation::SearchWeightsInvalid {
        identifier,
        lexical,
        vector,
    })
}

/// Classifies one model value against the form its embedding kind sets.
/// Arms are ordered by precedence: the byte bound every kind shares, then
/// `refused_form`, the kind's own rule.
fn model_violation(
    field: &'static str,
    value: &str,
    refused_form: fn(&str) -> bool,
) -> Option<ConfigurationViolation> {
    let refused = match value.as_bytes() {
        [] => true,
        bytes if bytes.len() > EMBEDDING_MODEL_BYTES_MAX => true,
        _ => refused_form(value),
    };
    refused.then(|| ConfigurationViolation::EmbeddingModelInvalid {
        field,
        value: value.to_owned(),
    })
}

/// Whether `value` breaks the workspace-relative directory form a
/// `directory` embedding names: the same path rule every configured pattern
/// keeps.
fn directory_refused(value: &str) -> bool {
    path_pattern_violation(value).is_some()
}

/// Whether `value` breaks the Hugging Face repository form: an owner and a
/// name around one `/`, carrying at most one revision after `@`.
fn repository_refused(value: &str) -> bool {
    let (repository, revision) = match value.split_once('@') {
        Some((repository, revision)) => (repository, Some(revision)),
        None => (value, None),
    };
    let mut segments = repository.split('/');
    let named = match (segments.next(), segments.next(), segments.next()) {
        (Some(owner), Some(name), None) => is_repository_word(owner) && is_repository_word(name),
        _ => false,
    };
    !(named && revision.is_none_or(is_repository_word))
}

/// Whether `word` is one repository segment or one revision: nonempty,
/// neither `.` nor `..`, and built from `A-Z a-z 0-9 . _ -`. The charset
/// leaves out `/` and `@`, so a revision carrying either is refused.
fn is_repository_word(word: &str) -> bool {
    !word.is_empty()
        && !matches!(word, "." | "..")
        && word.chars().all(|character| {
            character.is_ascii_alphanumeric() || matches!(character, '.' | '_' | '-')
        })
}

/// Results one local read collects, by default.
pub const SEARCH_RESULTS_DEFAULT: u64 = 1_000;
/// Results one local read collects, at least.
pub const SEARCH_RESULTS_MIN: u64 = 1;
/// Results one local read collects, at most.
pub const SEARCH_RESULTS_MAX: u64 = 10_000;
/// Optional closest-declaration ranking work units, by default.
pub const SEARCH_SYMBOL_ALTERNATIVES_WORK_DEFAULT: u64 = 16_777_216;
/// Optional closest-declaration ranking work units, at least.
pub const SEARCH_SYMBOL_ALTERNATIVES_WORK_MIN: u64 = 1;
/// Optional closest-declaration ranking work units, at most.
pub const SEARCH_SYMBOL_ALTERNATIVES_WORK_MAX: u64 = 1 << 30;
/// Lowercase reservation work units per input byte, by default.
pub const SEARCH_SYMBOL_ALTERNATIVES_LOWERCASE_WORK_DEFAULT: u64 = 12;
/// Three lowercase characters of at most four UTF-8 bytes require this reservation.
pub const SEARCH_SYMBOL_ALTERNATIVES_LOWERCASE_WORK_MIN: u64 = 12;
/// Lowercase reservation work units per input byte, at most.
pub const SEARCH_SYMBOL_ALTERNATIVES_LOWERCASE_WORK_MAX: u64 = 1024;
/// Bytes one lexical document content field holds, by default.
pub const LEXICAL_CONTENT_BYTES_DEFAULT: u64 = 16 << 20;
/// Bytes one lexical document content field holds, at least.
pub const LEXICAL_CONTENT_BYTES_MIN: u64 = 1 << 10;
/// Bytes one lexical document content field holds, at most.
pub const LEXICAL_CONTENT_BYTES_MAX: u64 = 1 << 30;
/// Matches one lexical ranking collects, by default.
pub const LEXICAL_MATCHES_DEFAULT: u64 = 1_000;
/// Matches one lexical ranking collects, at least.
pub const LEXICAL_MATCHES_MIN: u64 = 1;
/// Matches one lexical ranking collects, at most.
pub const LEXICAL_MATCHES_MAX: u64 = 1_000_000;
/// Encoded documentation metadata bytes one lexical commit stores, by default.
pub const LEXICAL_DOCUMENTATION_BYTES_DEFAULT: u64 = 256 << 20;
/// Encoded documentation metadata bytes one lexical commit stores, at least.
pub const LEXICAL_DOCUMENTATION_BYTES_MIN: u64 = 1 << 10;
/// Encoded documentation metadata bytes one lexical commit stores, at most.
pub const LEXICAL_DOCUMENTATION_BYTES_MAX: u64 = 4 << 30;

/// The `[search.lexical]` table: how many units the lexical index holds, how many one
/// transaction writes, and how much of the store file a connection memory-maps.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(default, deny_unknown_fields)]
#[schemars(transform = crate::schema::declare_lexical_ranges)]
pub struct LexicalSearchConfiguration {
    /// Most bytes one lexical document content field holds, 1kb to 1gb.
    /// A document past this bound refuses the lexical write.
    pub max_content: ByteSize,
    /// Most matches one lexical ranking collects, 1 to 1000000.
    /// An answer past this bound carries `lexical_ranking_truncated`.
    #[schemars(range(min = 1, max = 1_000_000))]
    pub max_matches: u64,
    /// Most encoded documentation metadata one commit stores, 1kb to 4gb.
    /// A larger collection commits lexical documents without the metadata.
    pub max_documentation: ByteSize,
    /// Most units the lexical index holds: one per indexed file, text chunk,
    /// and declaration, 1000 to 50000000. A workspace past it refuses its
    /// rebuild naming this key.
    #[schemars(range(min = 1_000, max = 50_000_000))]
    #[serde(default = "default_lexical_units_max")]
    pub units_max: u64,
    /// Most units one lexical transaction writes, 100 to 1000000. A write
    /// larger than this commits in several transactions, and the tree it
    /// answers for is stamped by the last. One file's units always share a
    /// transaction, so a file holding more units takes one of its own. The
    /// trigram index `pattern` search reads is filled after each write in
    /// transactions of at most this many rows.
    #[schemars(range(min = 100, max = 1_000_000))]
    pub transaction_units: u64,
    /// Most content one lexical transaction writes, 1mb to 1gb, counted and
    /// applied the way `transaction_units` is.
    pub transaction_size: ByteSize,
    /// How much of the index database each connection reads through a
    /// memory map, 0b to 2147418112b; `0b` reads through `SQLite`'s page
    /// cache alone. Every connection maps the file on its own, so resident
    /// memory counts the mapped pages once per open connection.
    pub mmap_size: ByteSize,
}

impl Default for LexicalSearchConfiguration {
    fn default() -> Self {
        Self {
            max_content: ByteSize::from_bytes(LEXICAL_CONTENT_BYTES_DEFAULT),
            max_matches: LEXICAL_MATCHES_DEFAULT,
            max_documentation: ByteSize::from_bytes(LEXICAL_DOCUMENTATION_BYTES_DEFAULT),
            units_max: LEXICAL_UNITS_MAX_DEFAULT,
            transaction_units: LEXICAL_TRANSACTION_UNITS_DEFAULT,
            transaction_size: ByteSize::from_bytes(LEXICAL_TRANSACTION_BYTES_DEFAULT),
            mmap_size: ByteSize::from_bytes(LEXICAL_MMAP_BYTES_DEFAULT),
        }
    }
}

impl LexicalSearchConfiguration {
    /// This table's numeric bounds, in key order.
    fn violation(&self) -> Option<ConfigurationViolation> {
        first_out_of_range([
            (
                "search.lexical.max_content",
                self.max_content.bytes(),
                LEXICAL_CONTENT_BYTES_MIN,
                LEXICAL_CONTENT_BYTES_MAX,
            ),
            (
                "search.lexical.max_matches",
                self.max_matches,
                LEXICAL_MATCHES_MIN,
                LEXICAL_MATCHES_MAX,
            ),
            (
                "search.lexical.max_documentation",
                self.max_documentation.bytes(),
                LEXICAL_DOCUMENTATION_BYTES_MIN,
                LEXICAL_DOCUMENTATION_BYTES_MAX,
            ),
            (
                "search.lexical.units_max",
                self.units_max,
                LEXICAL_UNITS_MAX_MIN,
                LEXICAL_UNITS_MAX_MAX,
            ),
            (
                "search.lexical.transaction_units",
                self.transaction_units,
                LEXICAL_TRANSACTION_UNITS_MIN,
                LEXICAL_TRANSACTION_UNITS_MAX,
            ),
            (
                "search.lexical.transaction_size",
                self.transaction_size.bytes(),
                LEXICAL_TRANSACTION_BYTES_MIN,
                LEXICAL_TRANSACTION_BYTES_MAX,
            ),
            (
                "search.lexical.mmap_size",
                self.mmap_size.bytes(),
                0,
                LEXICAL_MMAP_BYTES_MAX,
            ),
        ])
    }
}

/// The `[search.ranking]` table: what each ranking input contributes to a
/// fused score, and how sharply a top rank counts.
///
/// The three weights need not sum to 1. The executor normalizes the weights
/// of the inputs that answered, so an unavailable vector ranking does not
/// rescale what identifier matching and the lexical ranking returned.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct RankingConfiguration {
    /// The identifier ranking's share of a fused score, 0.0 to 1.0.
    /// Identifier matching ranks a query against indexed declaration and
    /// qualified names.
    #[schemars(range(min = 0.0, max = 1.0))]
    #[serde(default = "default_identifier_weight")]
    pub identifier_weight: f64,
    /// The lexical ranking's share of a fused score, 0.0 to 1.0. The lexical
    /// ranking is the `SQLite` full-text index over declaration names,
    /// signatures, and attached documentation, and over the text of every
    /// indexed file, stored once.
    #[schemars(range(min = 0.0, max = 1.0))]
    #[serde(default = "default_lexical_weight")]
    pub lexical_weight: f64,
    /// The vector ranking's share of a fused score, 0.0 to 1.0. The vector
    /// ranking answers a query that shares no word with the code it should
    /// reach.
    #[schemars(range(min = 0.0, max = 1.0))]
    #[serde(default = "default_vector_weight")]
    pub vector_weight: f64,
    /// The reciprocal-rank fusion constant, 1 to 1000. A result scores as the
    /// weighted sum of `1 / (k + rank)` over the rankings that returned it, so
    /// a larger value flattens the contribution curve and lets agreement
    /// between the rankings outweigh one ranking's top position.
    #[schemars(range(min = 1, max = 1000))]
    #[serde(default = "default_search_fusion_k")]
    pub fusion_k: u64,
}

impl Default for RankingConfiguration {
    fn default() -> Self {
        Self {
            identifier_weight: IDENTIFIER_WEIGHT_DEFAULT,
            lexical_weight: LEXICAL_WEIGHT_DEFAULT,
            vector_weight: VECTOR_WEIGHT_DEFAULT,
            fusion_k: SEARCH_FUSION_K_DEFAULT,
        }
    }
}

impl RankingConfiguration {
    /// The weight rule, then this table's numeric bounds, in key order.
    fn violation(&self) -> Option<ConfigurationViolation> {
        search_weights_violation(
            self.identifier_weight,
            self.lexical_weight,
            self.vector_weight,
        )
        .or_else(|| {
            first_out_of_range([(
                "search.ranking.fusion_k",
                self.fusion_k,
                SEARCH_FUSION_K_MIN,
                SEARCH_FUSION_K_MAX,
            )])
        })
    }
}

/// The `[search.vector.embedding]` table: which embedding model runs, and
/// the bounds its execution keeps. `kind` selects the arm, and each arm
/// carries only the keys its execution reads.
///
/// A `directory` model downloads nothing, so it carries no download keys. An
/// `openai_compatible` model sends declaration text while vectors are built
/// and query text while a search runs; `api_key_env` names the environment
/// variable holding the credential and never carries the credential itself.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
#[schemars(transform = crate::schema::declare_embedding_ranges)]
pub enum EmbeddingConfiguration {
    /// Weights come from a Hugging Face repository, cached where every other
    /// Hugging Face client on the machine caches them.
    Hf {
        /// A repository identifier such as `minishlab/potion-retrieval-32M`,
        /// optionally carrying a revision after `@`. Vectors are stored per
        /// model, so changing the value embeds the workspace again.
        ///
        /// The model's own `config.json` decides how it is read. A
        /// `model_type` of `model2vec` is a static model, which embeds a
        /// declaration by averaging one row per token; anything else is read
        /// as a BERT checkpoint, which runs a forward pass per batch and
        /// costs minutes rather than seconds over a whole workspace.
        #[schemars(length(min = 1, max = 128))]
        #[serde(default = "default_embedding_model")]
        model: String,
        /// Wall-clock budget one model download has, 10s to 1h.
        #[serde(default = "default_embedding_download_timeout")]
        download_timeout: Duration,
        /// Attempts one model download makes before vector ranking degrades
        /// to lexical for the life of the server, 1 to 10.
        #[schemars(range(min = 1, max = 10))]
        #[serde(default = "default_embedding_download_attempts")]
        download_attempts: u64,
        /// Inputs one embedding pass hands the encoder at once, 1 to 256.
        /// Attention memory grows with the square of `max_tokens`, so a
        /// raised token window wants a lowered batch.
        #[schemars(range(min = 1, max = 256))]
        #[serde(default = "default_embedding_batch_inputs")]
        batch_inputs: u64,
        /// Tokens the encoder reads from one input, 32 to 512. What follows
        /// them is truncated.
        #[schemars(range(min = 32, max = 512))]
        #[serde(default = "default_embedding_max_tokens")]
        max_tokens: u64,
    },
    /// Weights are a directory the workspace already holds. Nothing is
    /// downloaded.
    Directory {
        /// A workspace-relative directory holding the model files.
        #[schemars(length(min = 1, max = 128))]
        #[serde(default = "default_directory_embedding_model")]
        model: String,
        /// Inputs one embedding pass hands the encoder at once, 1 to 256.
        #[schemars(range(min = 1, max = 256))]
        #[serde(default = "default_embedding_batch_inputs")]
        batch_inputs: u64,
        /// Tokens the encoder reads from one input, 32 to 512. What follows
        /// them is truncated.
        #[schemars(range(min = 32, max = 512))]
        #[serde(default = "default_embedding_max_tokens")]
        max_tokens: u64,
    },
    /// Vectors come from a service implementing the `OpenAI` embedding
    /// request and response shape at `/embeddings`.
    OpenaiCompatible {
        /// The base URL the request path is appended to. It uses `https`;
        /// `http` is accepted only when the host is a loopback address.
        #[schemars(length(min = 1, max = 512))]
        #[serde(default = "default_embedding_endpoint")]
        endpoint: String,
        /// The model the service exposes, such as `text-embedding-3-small`.
        #[schemars(length(min = 1, max = 128))]
        #[serde(default = "default_remote_embedding_model")]
        model: String,
        /// A deployment identifier the operator states, such as a dated
        /// release. It participates in vector invalidation, so an endpoint
        /// serving new weights under one model name gets a new value here.
        #[schemars(length(min = 1, max = 128))]
        #[serde(default = "default_embedding_revision")]
        revision: String,
        /// Coordinates one vector carries, 1 to 16384.
        #[schemars(range(min = 1, max = 16_384))]
        #[serde(default = "default_embedding_dimensions")]
        dimensions: u64,
        /// The environment variable holding the credential. The value names
        /// the variable; it never carries the credential.
        #[schemars(length(min = 1, max = 128))]
        #[serde(default = "default_embedding_api_key_env")]
        api_key_env: String,
        /// Wall-clock budget one embedding request has, 1s to 5m.
        #[serde(default = "default_embedding_request_timeout")]
        request_timeout: Duration,
        /// Attempts one embedding request makes, 1 to 10. Retries spend the
        /// same request timeout.
        #[schemars(range(min = 1, max = 10))]
        #[serde(default = "default_embedding_attempts")]
        attempts: u64,
        /// Inputs one embedding request carries, 1 to 2048.
        #[schemars(range(min = 1, max = 2_048))]
        #[serde(default = "default_remote_embedding_batch_inputs")]
        batch_inputs: u64,
        /// Embedding requests running at once, 1 to 32.
        #[schemars(range(min = 1, max = 32))]
        #[serde(default = "default_embedding_max_in_flight")]
        max_in_flight: u64,
    },
}

impl Default for EmbeddingConfiguration {
    fn default() -> Self {
        Self::Hf {
            model: default_embedding_model(),
            download_timeout: default_embedding_download_timeout(),
            download_attempts: EMBEDDING_DOWNLOAD_ATTEMPTS_DEFAULT,
            batch_inputs: EMBEDDING_BATCH_INPUTS_DEFAULT,
            max_tokens: EMBEDDING_MAX_TOKENS_DEFAULT,
        }
    }
}

impl EmbeddingConfiguration {
    /// The selected arm's own rules, in key order: the model identifier form,
    /// then the text keys, then the numeric bounds.
    fn violation(&self) -> Option<ConfigurationViolation> {
        match self {
            Self::Hf {
                model,
                download_timeout,
                download_attempts,
                batch_inputs,
                max_tokens,
            } => hf_violation(
                model,
                download_timeout.milliseconds(),
                *download_attempts,
                *batch_inputs,
                *max_tokens,
            ),
            Self::Directory {
                model,
                batch_inputs,
                max_tokens,
            } => directory_violation(model, *batch_inputs, *max_tokens),
            Self::OpenaiCompatible {
                endpoint,
                model,
                revision,
                dimensions,
                api_key_env,
                request_timeout,
                attempts,
                batch_inputs,
                max_in_flight,
            } => endpoint_violation(endpoint)
                .or_else(|| model_violation(EMBEDDING_MODEL_FIELD, model, remote_model_refused))
                .or_else(|| identifier_violation("search.vector.embedding.revision", revision))
                .or_else(|| {
                    identifier_violation("search.vector.embedding.api_key_env", api_key_env)
                })
                .or_else(|| {
                    first_out_of_range([
                        (
                            "search.vector.embedding.dimensions",
                            *dimensions,
                            EMBEDDING_DIMENSIONS_MIN,
                            EMBEDDING_DIMENSIONS_MAX,
                        ),
                        (
                            "search.vector.embedding.request_timeout",
                            request_timeout.milliseconds(),
                            EMBEDDING_REQUEST_TIMEOUT_MS_MIN,
                            EMBEDDING_REQUEST_TIMEOUT_MS_MAX,
                        ),
                        (
                            "search.vector.embedding.attempts",
                            *attempts,
                            EMBEDDING_ATTEMPTS_MIN,
                            EMBEDDING_ATTEMPTS_MAX,
                        ),
                        (
                            EMBEDDING_BATCH_INPUTS_FIELD,
                            *batch_inputs,
                            REMOTE_EMBEDDING_BATCH_INPUTS_MIN,
                            REMOTE_EMBEDDING_BATCH_INPUTS_MAX,
                        ),
                        (
                            "search.vector.embedding.max_in_flight",
                            *max_in_flight,
                            EMBEDDING_MAX_IN_FLIGHT_MIN,
                            EMBEDDING_MAX_IN_FLIGHT_MAX,
                        ),
                    ])
                }),
        }
    }
}

/// The `hf` arm's rules, in key order.
fn hf_violation(
    model: &str,
    download_timeout_ms: u64,
    download_attempts: u64,
    batch_inputs: u64,
    max_tokens: u64,
) -> Option<ConfigurationViolation> {
    model_violation(EMBEDDING_MODEL_FIELD, model, repository_refused).or_else(|| {
        first_out_of_range([
            (
                "search.vector.embedding.download_timeout",
                download_timeout_ms,
                EMBEDDING_DOWNLOAD_TIMEOUT_MS_MIN,
                EMBEDDING_DOWNLOAD_TIMEOUT_MS_MAX,
            ),
            (
                "search.vector.embedding.download_attempts",
                download_attempts,
                EMBEDDING_DOWNLOAD_ATTEMPTS_MIN,
                EMBEDDING_DOWNLOAD_ATTEMPTS_MAX,
            ),
            (
                EMBEDDING_BATCH_INPUTS_FIELD,
                batch_inputs,
                EMBEDDING_BATCH_INPUTS_MIN,
                EMBEDDING_BATCH_INPUTS_MAX,
            ),
            (
                EMBEDDING_MAX_TOKENS_FIELD,
                max_tokens,
                EMBEDDING_MAX_TOKENS_MIN,
                EMBEDDING_MAX_TOKENS_MAX,
            ),
        ])
    })
}

/// The `directory` arm's rules, in key order.
fn directory_violation(
    model: &str,
    batch_inputs: u64,
    max_tokens: u64,
) -> Option<ConfigurationViolation> {
    model_violation(EMBEDDING_MODEL_FIELD, model, directory_refused).or_else(|| {
        first_out_of_range([
            (
                EMBEDDING_BATCH_INPUTS_FIELD,
                batch_inputs,
                EMBEDDING_BATCH_INPUTS_MIN,
                EMBEDDING_BATCH_INPUTS_MAX,
            ),
            (
                EMBEDDING_MAX_TOKENS_FIELD,
                max_tokens,
                EMBEDDING_MAX_TOKENS_MIN,
                EMBEDDING_MAX_TOKENS_MAX,
            ),
        ])
    })
}

/// The `[search.vector]` table: the vector ranking that reaches code sharing
/// no word with a query, and the bounds its preparation runs under.
///
/// Preparation runs behind the answers. A search issued before the vectors
/// are in is answered lexically and carries a warning naming what is still
/// missing.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct VectorSearchConfiguration {
    /// Whether vector ranking is off. Set it when the workspace must not
    /// fetch model weights: search then answers lexically alone and raises no
    /// preparation warning.
    pub disabled: bool,
    /// Declarations the vector ranking returns before the rankings are
    /// fused, 1 to 1000.
    #[schemars(range(min = 1, max = 1000))]
    #[serde(default = "default_vector_candidates")]
    pub candidates: u64,
    /// Declarations one file may contribute to the vector ranking before
    /// the rest of its declarations are dropped, 1 to 64. Without the bound
    /// one file whose declarations all rank well fills `candidates` on its
    /// own, and no other file reaches the candidate list however well it
    /// would have ranked.
    #[schemars(range(min = 1, max = 64))]
    #[serde(default = "default_vector_candidates_per_file")]
    pub candidates_per_file: u64,
    /// Vectors the workspace may hold, 1000 to 1000000. Embedding stops at the
    /// bound and the search warning says so; each vector costs the model's
    /// dimension in single-precision floats.
    #[schemars(range(min = 1_000, max = 1_000_000))]
    #[serde(default = "default_vector_max_vectors")]
    pub max_vectors: u64,
    /// Which embedding model builds the vectors, and the bounds its
    /// execution keeps.
    pub embedding: EmbeddingConfiguration,
}

impl Default for VectorSearchConfiguration {
    fn default() -> Self {
        Self {
            disabled: false,
            candidates: VECTOR_CANDIDATES_DEFAULT,
            candidates_per_file: VECTOR_CANDIDATES_PER_FILE_DEFAULT,
            max_vectors: VECTOR_MAX_VECTORS_DEFAULT,
            embedding: EmbeddingConfiguration::default(),
        }
    }
}

impl VectorSearchConfiguration {
    /// This table's numeric bounds in key order, then the
    /// `[search.vector.embedding]` table's own rules.
    fn violation(&self) -> Option<ConfigurationViolation> {
        first_out_of_range([
            (
                "search.vector.candidates",
                self.candidates,
                VECTOR_CANDIDATES_MIN,
                VECTOR_CANDIDATES_MAX,
            ),
            (
                "search.vector.candidates_per_file",
                self.candidates_per_file,
                VECTOR_CANDIDATES_PER_FILE_MIN,
                VECTOR_CANDIDATES_PER_FILE_MAX,
            ),
            (
                "search.vector.max_vectors",
                self.max_vectors,
                VECTOR_MAX_VECTORS_MIN,
                VECTOR_MAX_VECTORS_MAX,
            ),
        ])
        .or_else(|| self.embedding.violation())
    }
}

/// The key path every `[search.vector.embedding]` arm spells its model
/// under.
const EMBEDDING_MODEL_FIELD: &str = "search.vector.embedding.model";
/// The key path every `[search.vector.embedding]` arm spells its batch bound
/// under.
const EMBEDDING_BATCH_INPUTS_FIELD: &str = "search.vector.embedding.batch_inputs";
/// The key path the local `[search.vector.embedding]` arms spell their token
/// window under.
const EMBEDDING_MAX_TOKENS_FIELD: &str = "search.vector.embedding.max_tokens";

/// `search.ranking.identifier_weight` when the key is absent. Identifier
/// matching and the lexical ranking carry equal shares: a caller quoting a
/// real name is the common case, and both inputs answer it.
pub const IDENTIFIER_WEIGHT_DEFAULT: f64 = 0.35;
/// `search.ranking.lexical_weight` when the key is absent.
pub const LEXICAL_WEIGHT_DEFAULT: f64 = 0.35;
/// `search.ranking.vector_weight` when the key is absent: the smaller share,
/// because the vector ranking answers the queries the other two miss rather
/// than the queries they already answer.
pub const VECTOR_WEIGHT_DEFAULT: f64 = 0.30;
/// The `[search.vector.embedding]` model value when the key is absent: 32M
/// parameters, 512 dimensions, and a static model, so a workspace embeds in
/// seconds rather than minutes.
pub const EMBEDDING_MODEL_DEFAULT: &str = "minishlab/potion-retrieval-32M";
/// The `[search.vector.embedding]` model value a `directory` table holds when
/// the key is absent: the path `rift model download` writes the default model
/// to, so the two arms name one set of files.
pub const DIRECTORY_EMBEDDING_MODEL_DEFAULT: &str = ".rift/models/potion-retrieval-32M";
/// Milliseconds `search.vector.embedding.download_timeout` may hold, at
/// least.
pub const EMBEDDING_DOWNLOAD_TIMEOUT_MS_MIN: u64 = 10_000;
/// Milliseconds `search.vector.embedding.download_timeout` may hold, at
/// most: one hour.
pub const EMBEDDING_DOWNLOAD_TIMEOUT_MS_MAX: u64 = 3_600_000;
/// Milliseconds `search.vector.embedding.download_timeout` holds when the
/// key is absent.
const EMBEDDING_DOWNLOAD_TIMEOUT_MS_DEFAULT: u64 = 300_000;
/// `search.vector.embedding.download_attempts` accepted, at least.
pub const EMBEDDING_DOWNLOAD_ATTEMPTS_MIN: u64 = 1;
/// `search.vector.embedding.download_attempts` accepted, at most.
pub const EMBEDDING_DOWNLOAD_ATTEMPTS_MAX: u64 = 10;
/// `search.vector.embedding.download_attempts` when the key is absent.
const EMBEDDING_DOWNLOAD_ATTEMPTS_DEFAULT: u64 = 3;
/// `search.vector.embedding.batch_inputs` accepted under a local model, at
/// least.
pub const EMBEDDING_BATCH_INPUTS_MIN: u64 = 1;
/// `search.vector.embedding.batch_inputs` accepted under a local model, at
/// most.
pub const EMBEDDING_BATCH_INPUTS_MAX: u64 = 256;
/// `search.vector.embedding.batch_inputs` under a local model when the key
/// is absent.
const EMBEDDING_BATCH_INPUTS_DEFAULT: u64 = 32;
/// `search.vector.embedding.max_tokens` accepted, at least.
pub const EMBEDDING_MAX_TOKENS_MIN: u64 = 32;
/// `search.vector.embedding.max_tokens` accepted, at most.
pub const EMBEDDING_MAX_TOKENS_MAX: u64 = 512;
/// `search.vector.embedding.max_tokens` when the key is absent: enough for a
/// declaration's signature and the documentation attached to it.
const EMBEDDING_MAX_TOKENS_DEFAULT: u64 = 256;
/// `search.vector.embedding.endpoint` when the key is absent: the `OpenAI`
/// base URL.
pub const EMBEDDING_ENDPOINT_DEFAULT: &str = "https://api.openai.com/v1";
/// The `search.vector.embedding.model` value under `openai_compatible` when
/// the key is absent.
pub const REMOTE_EMBEDDING_MODEL_DEFAULT: &str = "text-embedding-3-small";
/// `search.vector.embedding.revision` when the key is absent: the release
/// date the default model was published under.
pub const EMBEDDING_REVISION_DEFAULT: &str = "2024-01-25";
/// `search.vector.embedding.dimensions` accepted, at least.
pub const EMBEDDING_DIMENSIONS_MIN: u64 = 1;
/// `search.vector.embedding.dimensions` accepted, at most.
pub const EMBEDDING_DIMENSIONS_MAX: u64 = 16_384;
/// `search.vector.embedding.dimensions` when the key is absent: the default
/// model's own width.
const EMBEDDING_DIMENSIONS_DEFAULT: u64 = 1_536;
/// `search.vector.embedding.api_key_env` when the key is absent.
pub const EMBEDDING_API_KEY_ENV_DEFAULT: &str = "OPENAI_API_KEY";
/// Milliseconds `search.vector.embedding.request_timeout` may hold, at
/// least: one second.
pub const EMBEDDING_REQUEST_TIMEOUT_MS_MIN: u64 = 1_000;
/// Milliseconds `search.vector.embedding.request_timeout` may hold, at most:
/// five minutes.
pub const EMBEDDING_REQUEST_TIMEOUT_MS_MAX: u64 = 300_000;
/// Milliseconds `search.vector.embedding.request_timeout` holds when the key
/// is absent.
const EMBEDDING_REQUEST_TIMEOUT_MS_DEFAULT: u64 = 30_000;
/// `search.vector.embedding.attempts` accepted, at least.
pub const EMBEDDING_ATTEMPTS_MIN: u64 = 1;
/// `search.vector.embedding.attempts` accepted, at most.
pub const EMBEDDING_ATTEMPTS_MAX: u64 = 10;
/// `search.vector.embedding.attempts` when the key is absent.
const EMBEDDING_ATTEMPTS_DEFAULT: u64 = 3;
/// `search.vector.embedding.batch_inputs` accepted under
/// `openai_compatible`, at least.
pub const REMOTE_EMBEDDING_BATCH_INPUTS_MIN: u64 = 1;
/// `search.vector.embedding.batch_inputs` accepted under
/// `openai_compatible`, at most.
pub const REMOTE_EMBEDDING_BATCH_INPUTS_MAX: u64 = 2_048;
/// `search.vector.embedding.batch_inputs` under `openai_compatible` when the
/// key is absent.
const REMOTE_EMBEDDING_BATCH_INPUTS_DEFAULT: u64 = 64;
/// `search.vector.embedding.max_in_flight` accepted, at least.
pub const EMBEDDING_MAX_IN_FLIGHT_MIN: u64 = 1;
/// `search.vector.embedding.max_in_flight` accepted, at most.
pub const EMBEDDING_MAX_IN_FLIGHT_MAX: u64 = 32;
/// `search.vector.embedding.max_in_flight` when the key is absent.
const EMBEDDING_MAX_IN_FLIGHT_DEFAULT: u64 = 4;
/// Bytes `search.vector.embedding.endpoint` may hold, at most.
pub const EMBEDDING_ENDPOINT_BYTES_MAX: usize = 512;
/// Bytes one `[search.vector.embedding]` identifier value - `revision`,
/// `api_key_env` - may hold, at most.
pub const EMBEDDING_IDENTIFIER_BYTES_MAX: usize = 128;
/// The hosts a plain `http` embedding endpoint may name. A credential sent
/// in clear never leaves the machine under these, and does under any other
/// host.
const EMBEDDING_LOOPBACK_HOSTS: [&str; 3] = ["localhost", "127.0.0.1", "::1"];
/// `search.vector.candidates` accepted, at least.
pub const VECTOR_CANDIDATES_MIN: u64 = 1;
/// `search.vector.candidates` accepted, at most.
pub const VECTOR_CANDIDATES_MAX: u64 = 1_000;
/// `search.vector.candidates` when the key is absent.
const VECTOR_CANDIDATES_DEFAULT: u64 = 200;
/// `search.vector.candidates_per_file` accepted, at least.
pub const VECTOR_CANDIDATES_PER_FILE_MIN: u64 = 1;
/// `search.vector.candidates_per_file` accepted, at most.
pub const VECTOR_CANDIDATES_PER_FILE_MAX: u64 = 64;
/// `search.vector.candidates_per_file` when the key is absent.
const VECTOR_CANDIDATES_PER_FILE_DEFAULT: u64 = 3;
/// `search.vector.max_vectors` accepted, at least.
pub const VECTOR_MAX_VECTORS_MIN: u64 = 1_000;
/// `search.vector.max_vectors` accepted, at most.
pub const VECTOR_MAX_VECTORS_MAX: u64 = 1_000_000;
/// `search.vector.max_vectors` when the key is absent.
const VECTOR_MAX_VECTORS_DEFAULT: u64 = 200_000;

/// `search.lexical.units_max` accepted, at least.
pub const LEXICAL_UNITS_MAX_MIN: u64 = 1_000;
/// `search.lexical.units_max` accepted, at most.
pub const LEXICAL_UNITS_MAX_MAX: u64 = 50_000_000;
/// `search.lexical.units_max` when the key is absent: one unit per indexed
/// file, text chunk, and declaration, so a workspace of some hundred
/// thousand files fits.
pub const LEXICAL_UNITS_MAX_DEFAULT: u64 = 1_000_000;
/// `search.lexical.transaction_units` accepted, at least.
pub const LEXICAL_TRANSACTION_UNITS_MIN: u64 = 100;
/// `search.lexical.transaction_units` accepted, at most.
pub const LEXICAL_TRANSACTION_UNITS_MAX: u64 = 1_000_000;
/// `search.lexical.transaction_units` when the key is absent. Five thousand units of the bun
/// corpus write and commit in under half a second, so a server asked to stop meets a
/// transaction that ends well inside its stop bound.
pub const LEXICAL_TRANSACTION_UNITS_DEFAULT: u64 = 5_000;
/// `search.lexical.transaction_size` accepted, at least.
pub const LEXICAL_TRANSACTION_BYTES_MIN: u64 = 1 << 20;
/// `search.lexical.transaction_size` accepted, at most.
pub const LEXICAL_TRANSACTION_BYTES_MAX: u64 = 1 << 30;
/// `search.lexical.transaction_size` when the key is absent: sixteen of the largest text
/// chunks `[search.text] max_chunk` accepts by default.
pub const LEXICAL_TRANSACTION_BYTES_DEFAULT: u64 = 16 << 20;
/// `search.lexical.mmap_size` accepted, at most: the bundled `SQLite`'s
/// `SQLITE_MAX_MMAP_SIZE`, which caps the map whatever a connection asks for.
pub const LEXICAL_MMAP_BYTES_MAX: u64 = 2_147_418_112;
/// `search.lexical.mmap_size` when the key is absent: one gigabyte, which maps the whole
/// store of a workspace the size of the bun or next.js repositories.
pub const LEXICAL_MMAP_BYTES_DEFAULT: u64 = 1 << 30;

/// What stands in for a credential an endpoint value carried.
const CREDENTIAL_REDACTED: &str = "[redacted]";

/// Whether `value` breaks the model form an `openai_compatible` endpoint
/// serves: one nonempty token carrying no path separator and no whitespace.
fn remote_model_refused(value: &str) -> bool {
    value.contains('/') || value.chars().any(char::is_whitespace)
}

/// Classifies one endpoint value: nonempty, within
/// [`EMBEDDING_ENDPOINT_BYTES_MAX`], and an absolute URL under `https`, or
/// under `http` when its host is a loopback address.
fn endpoint_violation(value: &str) -> Option<ConfigurationViolation> {
    let refused =
        value.is_empty() || value.len() > EMBEDDING_ENDPOINT_BYTES_MAX || endpoint_refused(value);
    refused.then(|| ConfigurationViolation::EmbeddingEndpointInvalid {
        field: "search.vector.embedding.endpoint",
        value: without_userinfo(value),
    })
}

/// `value` with whatever its authority carried before the `@` replaced.
///
/// The refusal names the endpoint so an operator can find the key it came
/// from, and the endpoint is exactly where a credential must not be. The
/// refusal rides a `configuration_invalid` wire error and the server records
/// it, so carrying the userinfo through would publish the secret the check
/// exists to refuse.
fn without_userinfo(value: &str) -> String {
    let Some((scheme, rest)) = value.split_once("://") else {
        return value.to_owned();
    };
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (authority, tail) = rest.split_at(authority_end);
    let Some(separator) = authority.rfind('@') else {
        return value.to_owned();
    };
    format!(
        "{scheme}://{CREDENTIAL_REDACTED}@{}{tail}",
        &authority[separator + 1..]
    )
}

/// Whether `value` breaks the endpoint form. The check reads the scheme, then
/// the authority up to the first `/`, `?`, or `#`, and matches the host that
/// authority names.
fn endpoint_refused(value: &str) -> bool {
    let Some((scheme, rest)) = value.split_once("://") else {
        return true;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    // A credential written into the authority would travel wherever the endpoint
    // travels, and the server records the endpoint in its own log. `api_key_env`
    // exists so the credential stays in an environment variable; a URL carrying
    // one is refused rather than read.
    if authority.contains('@') {
        return true;
    }
    let host = authority_host(authority);
    if host.is_empty() {
        return true;
    }
    let loopback = EMBEDDING_LOOPBACK_HOSTS
        .iter()
        .any(|known| host.eq_ignore_ascii_case(known));
    let accepted =
        scheme.eq_ignore_ascii_case("https") || (scheme.eq_ignore_ascii_case("http") && loopback);
    !accepted
}

/// The host `authority` names, with a bracketed IPv6 literal unwrapped and any
/// `:port` suffix removed.
///
/// An authority carrying a credential is refused before this runs, so there is
/// no `user@` prefix left to step over.
fn authority_host(authority: &str) -> &str {
    match authority.split_once(']') {
        Some((bracketed, _)) => bracketed.strip_prefix('[').unwrap_or(bracketed),
        None => authority.split(':').next().unwrap_or_default(),
    }
}

/// Classifies one `[search.vector.embedding]` identifier value: nonempty and
/// within [`EMBEDDING_IDENTIFIER_BYTES_MAX`].
fn identifier_violation(field: &'static str, value: &str) -> Option<ConfigurationViolation> {
    let refused = value.is_empty() || value.len() > EMBEDDING_IDENTIFIER_BYTES_MAX;
    refused.then(|| ConfigurationViolation::EmbeddingIdentifierInvalid {
        field,
        value: value.to_owned(),
    })
}

fn default_identifier_weight() -> f64 {
    IDENTIFIER_WEIGHT_DEFAULT
}

fn default_lexical_weight() -> f64 {
    LEXICAL_WEIGHT_DEFAULT
}

fn default_vector_weight() -> f64 {
    VECTOR_WEIGHT_DEFAULT
}

fn default_lexical_units_max() -> u64 {
    LEXICAL_UNITS_MAX_DEFAULT
}

fn default_embedding_model() -> String {
    EMBEDDING_MODEL_DEFAULT.to_owned()
}

fn default_directory_embedding_model() -> String {
    DIRECTORY_EMBEDDING_MODEL_DEFAULT.to_owned()
}

fn default_embedding_download_timeout() -> Duration {
    Duration::from_millis(EMBEDDING_DOWNLOAD_TIMEOUT_MS_DEFAULT)
}

fn default_embedding_download_attempts() -> u64 {
    EMBEDDING_DOWNLOAD_ATTEMPTS_DEFAULT
}

fn default_embedding_batch_inputs() -> u64 {
    EMBEDDING_BATCH_INPUTS_DEFAULT
}

fn default_embedding_max_tokens() -> u64 {
    EMBEDDING_MAX_TOKENS_DEFAULT
}

fn default_embedding_endpoint() -> String {
    EMBEDDING_ENDPOINT_DEFAULT.to_owned()
}

fn default_remote_embedding_model() -> String {
    REMOTE_EMBEDDING_MODEL_DEFAULT.to_owned()
}

fn default_embedding_revision() -> String {
    EMBEDDING_REVISION_DEFAULT.to_owned()
}

fn default_embedding_dimensions() -> u64 {
    EMBEDDING_DIMENSIONS_DEFAULT
}

fn default_embedding_api_key_env() -> String {
    EMBEDDING_API_KEY_ENV_DEFAULT.to_owned()
}

fn default_embedding_request_timeout() -> Duration {
    Duration::from_millis(EMBEDDING_REQUEST_TIMEOUT_MS_DEFAULT)
}

fn default_embedding_attempts() -> u64 {
    EMBEDDING_ATTEMPTS_DEFAULT
}

fn default_remote_embedding_batch_inputs() -> u64 {
    REMOTE_EMBEDDING_BATCH_INPUTS_DEFAULT
}

fn default_embedding_max_in_flight() -> u64 {
    EMBEDDING_MAX_IN_FLIGHT_DEFAULT
}

fn default_vector_candidates() -> u64 {
    VECTOR_CANDIDATES_DEFAULT
}

fn default_vector_candidates_per_file() -> u64 {
    VECTOR_CANDIDATES_PER_FILE_DEFAULT
}

fn default_vector_max_vectors() -> u64 {
    VECTOR_MAX_VECTORS_DEFAULT
}

/// Bytes one lexical chunk from a `search.text` file may hold, at least.
pub const TEXT_CHUNK_BYTES_MIN: u64 = 1 << 10;
/// Bytes one lexical chunk from a `search.text` file may hold, at most.
pub const TEXT_CHUNK_BYTES_MAX: u64 = 16 << 20;
/// Bytes one lexical chunk from a `search.text` file may hold, by default.
pub const TEXT_CHUNK_BYTES_DEFAULT: u64 = 1 << 20;

/// The lockfile names `[search.text].excluded_lockfiles` carries when the key is absent:
/// the lockfiles the dependency context reads beside their manifests, and the other
/// common package managers' lockfiles.
pub const EXCLUDED_LOCKFILES_DEFAULT: [&str; 12] = [
    "Cargo.lock",
    "uv.lock",
    "package-lock.json",
    "bun.lock",
    "pnpm-lock.yaml",
    "yarn.lock",
    "poetry.lock",
    "Pipfile.lock",
    "composer.lock",
    "Gemfile.lock",
    "go.sum",
    "deno.lock",
];
/// Bytes one `[search.text].excluded_lockfiles` name may hold, at most: the longest file
/// name the common filesystems accept.
pub const LOCKFILE_NAME_BYTES_MAX: usize = 255;

/// What the text index does with a file whose text runs past `[search.text] max_chunk`.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LargeFileStrategy {
    /// The file's text is indexed as whole-line chunks of at most `max_chunk` bytes, and a
    /// file past `[providers.syntax] max_file` is held as text the syntax provider does
    /// not parse, up to `[source] workspace_size`.
    #[default]
    Split,
    /// The file leaves the text index: no search reads its text, and a file past
    /// `[providers.syntax] max_file` leaves the index entirely.
    Skip,
}

/// The `[search.text]` table. `include` selects which visible paths join the
/// text index once every language entry has had its claim, `max_chunk`
/// bounds the lexical units derived from them, `large_files` decides what
/// happens to a file past `max_chunk`, and `excluded_lockfiles` names the
/// lockfiles the index leaves out of search.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(default, deny_unknown_fields)]
#[schemars(transform = crate::schema::declare_text_ranges)]
pub struct TextSearchConfiguration {
    /// Project-relative path patterns included as plain text when no language claims them.
    /// The default `["**"]` selects every unclaimed visible path; an empty list selects none.
    #[schemars(length(max = 64))]
    pub include: Vec<PathPattern>,
    /// Bytes one lexical chunk may hold, 1kb to 16mb. A larger file is indexed as
    /// several chunks of at most this size, or left out of the text index, as
    /// `large_files` decides.
    pub max_chunk: ByteSize,
    /// What the text index does with a file past `max_chunk`: `split` indexes it in
    /// chunks and holds a file past `[providers.syntax] max_file` as unparsed text;
    /// `skip` leaves it out of the text index, and every search answer whose `paths`
    /// reach one counts it in a `large_file_skipped` warning. Omitted, `split`.
    pub large_files: LargeFileStrategy,
    /// File names of the lockfiles the index leaves out of search, matched against
    /// each visible file's final path segment. Such a file answers no search and no
    /// symbol lookup, while `rift://map` still reads its pinned versions and
    /// `paths.force_include` still reaches it for one request. An empty list
    /// indexes every lockfile.
    #[schemars(length(max = 64))]
    pub excluded_lockfiles: Vec<String>,
}

impl Default for TextSearchConfiguration {
    fn default() -> Self {
        Self {
            include: vec![PathPattern(TEXT_INCLUDE_PATTERN_DEFAULT.to_owned())],
            max_chunk: ByteSize::from_bytes(TEXT_CHUNK_BYTES_DEFAULT),
            large_files: LargeFileStrategy::default(),
            excluded_lockfiles: EXCLUDED_LOCKFILES_DEFAULT
                .iter()
                .map(|name| (*name).to_owned())
                .collect(),
        }
    }
}

impl TextSearchConfiguration {
    /// Table numeric bounds.
    fn violation(&self) -> Option<ConfigurationViolation> {
        first_out_of_range([
            (
                "search.text.include",
                self.include.len() as u64,
                0,
                CONFIGURATION_PATTERNS_MAX as u64,
            ),
            (
                "search.text.max_chunk",
                self.max_chunk.bytes(),
                TEXT_CHUNK_BYTES_MIN,
                TEXT_CHUNK_BYTES_MAX,
            ),
            (
                "search.text.excluded_lockfiles",
                self.excluded_lockfiles.len() as u64,
                0,
                CONFIGURATION_PATTERNS_MAX as u64,
            ),
        ])
        .or_else(|| path_patterns_violation("search.text.include", &self.include))
        .or_else(|| {
            self.excluded_lockfiles
                .iter()
                .find(|name| !is_file_name(name))
                .map(|name| ConfigurationViolation::FileNameInvalid {
                    field: "search.text.excluded_lockfiles",
                    name: name.clone(),
                })
        })
    }
}

/// Whether `name` is one file name: nonempty, within [`LOCKFILE_NAME_BYTES_MAX`], neither
/// `.` nor `..`, and free of path separators and control characters.
fn is_file_name(name: &str) -> bool {
    let within_length = !name.is_empty() && name.len() <= LOCKFILE_NAME_BYTES_MAX;
    let one_segment = !name.contains(['/', '\\']) && !is_dot_path_segment(name);
    let printable = !name.chars().any(char::is_control);
    within_length && one_segment && printable
}

/// One executable command as a program string or a program followed by arguments.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(untagged)]
pub enum CommandInput {
    /// One executable name with no arguments. Whitespace is refused.
    Program(String),
    /// Executable first, followed by its literal arguments.
    ProgramAndArguments(Vec<String>),
}

impl JsonSchema for CommandInput {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "CommandInput".into()
    }

    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        json_schema!({
            "oneOf": [
                {
                    "type": "string",
                    "minLength": 1,
                    "pattern": "^\\S+$"
                },
                {
                    "type": "array",
                    "minItems": 1,
                    "maxItems": 65,
                    "prefixItems": [{"type": "string", "minLength": 1, "maxLength": 4096}],
                    "items": {"type": "string", "maxLength": 4096}
                }
            ]
        })
    }
}

impl CommandInput {
    /// The configured executable.
    #[must_use]
    pub fn program(&self) -> &str {
        match self {
            Self::Program(program) => program,
            Self::ProgramAndArguments(command) => command.first().map_or("", String::as_str),
        }
    }

    /// The configured literal arguments.
    #[must_use]
    pub fn arguments(&self) -> &[String] {
        match self {
            Self::Program(_) => &[],
            Self::ProgramAndArguments(command) => command.get(1..).unwrap_or_default(),
        }
    }

    fn violation(&self, field: &'static str) -> Option<ConfigurationViolation> {
        self.program_violation(field)
            .or_else(|| self.arguments_violation(field))
    }

    /// The first bound the executable element breaks.
    ///
    /// Whitespace refuses the string form alone: there a program carrying a
    /// space cannot be told from a whole command line. The list form states
    /// the split itself, so a program name holding a space is accepted.
    fn program_violation(&self, field: &'static str) -> Option<ConfigurationViolation> {
        let program = self.program();
        let string_form = matches!(self, Self::Program(_));
        match program {
            "" => Some(ConfigurationViolation::CommandProgramEmpty { field }),
            _ if program.len() > COMMAND_ARGUMENT_BYTES_MAX => {
                Some(ConfigurationViolation::CommandProgramOversized {
                    field,
                    bytes: program.len() as u64,
                })
            }
            _ if string_form && program.chars().any(char::is_whitespace) => {
                Some(ConfigurationViolation::CommandProgramWhitespace {
                    field,
                    program: program.to_owned(),
                })
            }
            _ if is_absolute_program(program) => {
                Some(ConfigurationViolation::CommandProgramAbsolute {
                    field,
                    program: program.to_owned(),
                })
            }
            _ if program.split('/').any(is_dot_path_segment) => {
                Some(ConfigurationViolation::CommandProgramDotSegment {
                    field,
                    program: program.to_owned(),
                })
            }
            _ => None,
        }
    }

    /// The first bound the argument list breaks.
    fn arguments_violation(&self, field: &'static str) -> Option<ConfigurationViolation> {
        if self.arguments().len() > COMMAND_ARGUMENTS_MAX {
            return out_of_range(
                field,
                self.arguments().len() as u64,
                0,
                COMMAND_ARGUMENTS_MAX as u64,
            );
        }
        self.arguments()
            .iter()
            .find(|argument| argument.len() > COMMAND_ARGUMENT_BYTES_MAX)
            .map(
                |argument| ConfigurationViolation::CommandArgumentOversized {
                    field,
                    bytes: argument.len() as u64,
                },
            )
    }
}

mod package_manager;
pub use package_manager::LspPackageManager;

/// One external LSP process Rift may start.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
#[schemars(transform = crate::schema::declare_lsp_ranges)]
#[schemars(transform = crate::schema::lsp_selects_one_engine)]
pub struct LspConfiguration {
    /// Executable and literal arguments. Rift starts it directly without a
    /// shell. Exactly one of `command`, `package_manager`, and `embedded` is present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<CommandInput>,
    /// Installation layout that selects an installed language server: Cargo uses
    /// rust-analyzer, Bun and npm use native TypeScript or typescript-language-server, and uv uses ty
    /// or pyright. Rift starts the installed executable directly and installs nothing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub package_manager: Option<LspPackageManager>,
    /// Engine linked into the server, run in process in place of a spawned
    /// command. Exactly one of `command`, `package_manager`, and `embedded` is present, and an
    /// embedded engine takes no `environment` and no
    /// `initialization_options`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub embedded: Option<EmbeddedEngine>,
    /// Environment values added on top of the environment the server
    /// inherited.
    #[serde(default)]
    pub environment: BTreeMap<String, String>,
    /// Options handed to the process at initialize. Must be a JSON object
    /// when present; the LSP server defines its meaning.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub initialization_options: Option<serde_json::Value>,
    /// Wall-clock bound on the process's initialize handshake, 1s to 10m.
    #[serde(default = "default_lsp_startup_timeout")]
    pub startup_timeout: Duration,
    /// Wall-clock bound on each later LSP request, 1s to 10m.
    #[serde(default = "default_lsp_request_timeout")]
    pub request_timeout: Duration,
    /// Quiet the process's work record holds before a read calls it ready,
    /// 10ms to 1m. A language server empties its outstanding work several
    /// times inside one project load, so Rift reports the process ready only
    /// once that record has been empty this long at the last engine output
    /// Rift read. Raise it for a process whose load falls silent for longer
    /// than the default between phases.
    #[serde(default = "default_lsp_settle_delay")]
    pub settle_delay: Duration,
    /// Bytes of the process's standard error Rift keeps, 1kb to 8mb. The
    /// full size is still reported.
    #[serde(default = "default_lsp_output_limit")]
    pub output_limit: ByteSize,
    /// How often Rift sends this process the same request again while its
    /// answer stays unsettled - a refusal the process invites again, or an
    /// answer it gave while still analyzing - and how the waits between
    /// those attempts grow.
    #[serde(default)]
    pub retry: RetryPolicy,
    /// How often Rift replaces this process on its own, and over what
    /// window; the budget spent, the process's own failure surfaces.
    #[serde(default)]
    pub restart: RestartPolicy,
}

fn default_lsp_startup_timeout() -> Duration {
    Duration::from_millis(LSP_STARTUP_TIMEOUT_MS_DEFAULT)
}

fn default_lsp_request_timeout() -> Duration {
    Duration::from_millis(LSP_REQUEST_TIMEOUT_MS_DEFAULT)
}

fn default_lsp_settle_delay() -> Duration {
    Duration::from_millis(LSP_SETTLE_DELAY_MS_DEFAULT)
}

fn default_lsp_output_limit() -> ByteSize {
    ByteSize::from_bytes(LSP_OUTPUT_BYTES_DEFAULT)
}

/// How one exact language selects an LSP process.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(untagged)]
pub enum LanguageLspConfiguration {
    /// Name of one shared top-level `[lsp.<name>]` process.
    Named(String),
    /// Process used only by this exact language entry.
    Inline(LspConfiguration),
}

/// One engine this build links in, served in process without a command.
#[derive(Clone, Copy, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EmbeddedEngine {
    /// The ty type checker, serving Python semantics in process.
    Ty,
}

/// One exact `[languages.<identity>]` entry.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct LanguageConfiguration {
    /// Whether syntax, LSP service, and execution are enabled for matched paths.
    pub enabled: bool,
    /// Replacement path patterns. Absence keeps shipped patterns; an empty list matches none.
    #[schemars(length(max = 64))]
    pub include: Option<Vec<PathPattern>>,
    /// Path patterns removed from this language's effective matches.
    #[schemars(length(max = 64))]
    pub exclude: Vec<PathPattern>,
    /// Whether caller-provided code may execute under this exact language.
    pub execution: bool,
    /// Whether the package context names this language's standard library: `stdlib/rust`
    /// for `rust`, `stdlib/node` and npm `typescript` for `javascript`, `typescript`, and
    /// `typescript:tsx`, and `stdlib/python` for `python`. A library stays in the context
    /// while any language the workspace uses that names it keeps this key on.
    pub stdlib: bool,
    /// Inline LSP process or name of one shared process.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lsp: Option<LanguageLspConfiguration>,
}

impl Default for LanguageConfiguration {
    fn default() -> Self {
        Self {
            enabled: true,
            include: None,
            exclude: Vec::new(),
            execution: false,
            stdlib: true,
            lsp: None,
        }
    }
}

/// The rejected `search.default_scope` as the file spells it. A scope that has no wire
/// spelling, which no accepted file can carry, is reported in its debug form.
fn default_scope_evidence(scope: &SearchScope) -> Vec<(&'static str, String)> {
    let spelled = match serde_json::to_value(scope) {
        Ok(serde_json::Value::String(spelled)) => spelled,
        _ => format!("{scope:?}"),
    };
    vec![
        ("field", "search.default_scope".to_owned()),
        ("scope", spelled),
    ]
}

fn limit_evidence(
    field: &'static str,
    value: u64,
    min: u64,
    max: u64,
) -> Vec<(&'static str, String)> {
    vec![
        ("field", field.to_owned()),
        ("value", value.to_string()),
        ("range", format!("{min}..={max}")),
    ]
}

mod failure;
pub use failure::configuration_violation_error;

/// The first bound a configuration file breaks. Field paths name keys as
/// the file spells them, so the refusal points at the line to fix.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ConfigurationViolation {
    /// An `mcp.extra` entry has an invalid registration name or path.
    McpRegistrationInvalid {
        /// Configuration table carrying the entry.
        field: &'static str,
        /// Registration name carrying the entry.
        name: String,
        /// The registration rule the entry breaks.
        detail: &'static str,
    },
    /// A numeric key sits outside its documented range.
    LimitOutOfRange {
        /// The key's path in the file, such as `execution.max_code`.
        field: &'static str,
        /// The configured value, in the key's base unit.
        value: u64,
        /// The smallest accepted value.
        min: u64,
        /// The largest accepted value.
        max: u64,
    },
    /// A language table key is not `name` or `name:dialect`.
    LanguageIdentityInvalid {
        /// The rejected key.
        language: String,
    },
    /// A language names an LSP process absent from the top-level table.
    LanguageLspUnknown {
        /// Language entry selecting the process.
        language: String,
        /// Missing LSP process name.
        lsp: String,
    },
    /// Two language entries carry the same exact include pattern.
    LanguageIncludeDuplicate {
        /// Repeated pattern.
        pattern: String,
        /// First language entry carrying it.
        first: String,
        /// Later language entry carrying it.
        second: String,
    },
    /// A `[search.vector.embedding]` model value is empty, too long, or breaks
    /// the form its `kind` sets: `owner/name` with at most one revision after
    /// `@` under `hf`, a workspace-relative directory under `directory`, one
    /// token carrying no separator under `openai_compatible`.
    EmbeddingModelInvalid {
        /// The key's path in the file: `search.vector.embedding.model`.
        field: &'static str,
        /// The rejected value.
        value: String,
    },
    /// `search.vector.embedding.endpoint` is empty, too long, or not an
    /// absolute URL under `https`, or under `http` with a loopback host.
    EmbeddingEndpointInvalid {
        /// The key's path in the file: `search.vector.embedding.endpoint`.
        field: &'static str,
        /// The rejected value.
        value: String,
    },
    /// A `[search.vector.embedding]` identifier value is empty or too long.
    EmbeddingIdentifierInvalid {
        /// The key's path in the file, such as
        /// `search.vector.embedding.revision`.
        field: &'static str,
        /// The rejected value.
        value: String,
    },
    /// The `[search.ranking]` weights are not a usable set: each must lie
    /// between 0.0 and 1.0, and at least one must be above 0.
    SearchWeightsInvalid {
        /// The configured identifier weight.
        identifier: f64,
        /// The configured lexical weight.
        lexical: f64,
        /// The configured vector weight.
        vector: f64,
    },
    /// `search.default_scope` selects one project or profile: it must be `local`,
    /// `global`, or `all`.
    SearchDefaultScopeInvalid {
        /// The rejected scope.
        scope: SearchScope,
    },

    /// A command carries no executable.
    CommandProgramEmpty {
        /// Configuration key carrying the command.
        field: &'static str,
    },
    /// A string command carries whitespace.
    CommandProgramWhitespace {
        /// Configuration key carrying the command.
        field: &'static str,
        /// Rejected executable.
        program: String,
    },
    /// A command names its executable by absolute path.
    CommandProgramAbsolute {
        /// Configuration key carrying the command.
        field: &'static str,
        /// Rejected executable.
        program: String,
    },
    /// A command program path carries a `.` or `..` segment.
    CommandProgramDotSegment {
        /// Configuration key carrying the command.
        field: &'static str,
        /// Rejected executable.
        program: String,
    },
    /// One command argument exceeds 4096 bytes.
    CommandArgumentOversized {
        /// Configuration key carrying the command.
        field: &'static str,
        /// Rejected argument size.
        bytes: u64,
    },
    /// A command executable exceeds 4096 bytes.
    CommandProgramOversized {
        /// Configuration key carrying the command.
        field: &'static str,
        /// Rejected executable size.
        bytes: u64,
    },

    /// An `[lsp.<name>]` key is not a lowercase word.
    LspNameInvalid {
        /// The rejected LSP process name.
        name: String,
    },
    /// An LSP environment key is empty, or carries `=` or a NUL byte.
    LspEnvironmentKeyInvalid {
        /// The LSP process declaring the entry.
        lsp: String,
        /// The rejected key.
        key: String,
    },
    /// An LSP process's `initialization_options` value is not a JSON object.
    LspInitializationOptionsNotObject {
        /// The LSP process declaring the options.
        lsp: String,
    },
    /// An LSP table names more than one engine selector.
    LspEngineSelectionConflict {
        /// The LSP table selecting twice.
        lsp: String,
    },
    /// An LSP table names no engine selector.
    LspEngineMissing {
        /// The LSP table selecting nothing.
        lsp: String,
    },
    /// A language selects a package manager that serves a different language.
    LspPackageManagerLanguageInvalid {
        /// Exact language selecting the process.
        language: String,
        /// Package manager selected by that process.
        package_manager: LspPackageManager,
    },
    /// An embedded engine runs in process, so a spawned-process key beside
    /// it cannot take effect.
    LspEmbeddedExtras {
        /// The LSP table carrying the key.
        lsp: String,
        /// The key that cannot take effect.
        field: &'static str,
    },
    /// A `source.include` or `source.exclude` entry breaks the forward-slash-only path-pattern
    /// contract: it is empty, absolute, carries a backslash or control character, or a `.` or
    /// `..` segment.
    PathPatternInvalid {
        /// The key's path in the file: `source.include` or `source.exclude`.
        field: &'static str,
        /// The rejected pattern.
        pattern: String,
    },
    /// A `search.text.excluded_lockfiles` entry is not one file name: it is empty,
    /// longer than `LOCKFILE_NAME_BYTES_MAX` bytes, `.` or `..`, or carries a path
    /// separator or a control character.
    FileNameInvalid {
        /// The key's path in the file: `search.text.excluded_lockfiles`.
        field: &'static str,
        /// The rejected name.
        name: String,
    },
    /// A `dependencies.packages` entry names `version` and `requirement` together, or
    /// neither, so it states no single version selector.
    PackageSelectorInvalid {
        /// The key's path in the file: `dependencies.packages`.
        field: &'static str,
        /// The rejected entry, spelled `<manager>/<name>`.
        package: String,
    },
    /// A `dependencies.packages.registry` value is not a canonical registry endpoint.
    PackageRegistryInvalid {
        /// Configuration key carrying the registry.
        field: &'static str,
        /// The rejected entry, spelled `<manager>/<name>`.
        package: String,
    },
    /// A `logs.capture` value is not a tracing filter directive.
    LogCaptureInvalid {
        /// The rejected filter.
        capture: String,
        /// The filter parser's account of the failure.
        detail: String,
    },
    /// `server.port` and `server.port_range` are both set, so the file
    /// selects the port twice.
    PortSelectionConflict,
    /// `server.port_range` runs backwards: `max` sits below `min`.
    PortRangeInverted {
        /// The configured lower end.
        min: u16,
        /// The configured upper end, below `min`.
        max: u16,
    },
    /// `providers.history.cpu_share` is not a share of one core: it must lie above 0.0
    /// and at most 1.0.
    HistoryCpuShareInvalid {
        /// The configured share.
        share: f64,
    },
    /// `providers.history.strategy` is `selective` and `releases` names no release, so
    /// the strategy selects nothing.
    HistoryReleasesMissing,
    /// `providers.history.releases` names releases while `strategy` is not `selective`,
    /// which alone reads them.
    HistoryReleasesOutsideSelective,
    /// A `providers.history.releases` pattern is empty, longer than 256 bytes, carries
    /// whitespace or a control character, or does not compile as a glob, such as the unclosed
    /// class `v[1`.
    HistoryReleasePatternInvalid {
        /// The rejected pattern.
        pattern: String,
        /// The glob parser's account of the failure, or the form rule the pattern breaks
        /// before it reaches the parser.
        detail: String,
    },
}

impl ConfigurationViolation {
    /// The violation's evidence as stable key-value pairs, for error
    /// context.
    #[must_use]
    pub fn evidence(&self) -> Vec<(&'static str, String)> {
        match self {
            Self::McpRegistrationInvalid {
                field,
                name,
                detail,
            } => mcp::registration_evidence(field, name, detail),
            Self::LimitOutOfRange {
                field,
                value,
                min,
                max,
            } => limit_evidence(field, *value, *min, *max),
            Self::LanguageIdentityInvalid { language } => vec![("language", language.clone())],
            Self::LanguageLspUnknown { language, lsp } => {
                vec![("language", language.clone()), ("lsp", lsp.clone())]
            }
            Self::LanguageIncludeDuplicate {
                pattern,
                first,
                second,
            } => vec![
                ("pattern", pattern.clone()),
                ("first", first.clone()),
                ("second", second.clone()),
            ],
            Self::EmbeddingModelInvalid { field, value }
            | Self::EmbeddingEndpointInvalid { field, value }
            | Self::EmbeddingIdentifierInvalid { field, value } => {
                vec![("field", (*field).to_owned()), ("value", value.clone())]
            }
            Self::SearchWeightsInvalid {
                identifier,
                lexical,
                vector,
            } => vec![
                ("identifier_weight", identifier.to_string()),
                ("lexical_weight", lexical.to_string()),
                ("vector_weight", vector.to_string()),
            ],
            Self::SearchDefaultScopeInvalid { scope } => default_scope_evidence(scope),

            Self::CommandProgramEmpty { field } => vec![("field", (*field).to_owned())],
            Self::CommandProgramWhitespace { field, program }
            | Self::CommandProgramAbsolute { field, program }
            | Self::CommandProgramDotSegment { field, program } => {
                vec![("field", (*field).to_owned()), ("program", program.clone())]
            }
            Self::CommandArgumentOversized { field, bytes }
            | Self::CommandProgramOversized { field, bytes } => {
                command_size_evidence(field, *bytes)
            }

            Self::LspNameInvalid { name } => vec![("name", name.clone())],
            Self::LspEnvironmentKeyInvalid { lsp, key } => {
                vec![("lsp", lsp.clone()), ("key", key.clone())]
            }
            Self::LspInitializationOptionsNotObject { lsp } => vec![("lsp", lsp.clone())],
            Self::LspEngineSelectionConflict { lsp } | Self::LspEngineMissing { lsp } => {
                lsp_engine_evidence(lsp)
            }
            Self::LspPackageManagerLanguageInvalid {
                language,
                package_manager,
            } => package_manager.language_evidence(language),
            Self::LspEmbeddedExtras { lsp, field } => {
                vec![("lsp", lsp.clone()), ("field", (*field).to_owned())]
            }
            Self::PathPatternInvalid { field, pattern } => {
                vec![("field", (*field).to_owned()), ("pattern", pattern.clone())]
            }
            Self::FileNameInvalid { field, name } => {
                vec![("field", (*field).to_owned()), ("name", name.clone())]
            }
            Self::PackageSelectorInvalid { field, package }
            | Self::PackageRegistryInvalid { field, package } => {
                vec![("field", (*field).to_owned()), ("package", package.clone())]
            }
            Self::LogCaptureInvalid { capture, detail } => vec![
                ("field", "logs.capture".to_owned()),
                ("capture", capture.clone()),
                ("detail", detail.clone()),
            ],
            Self::PortSelectionConflict => {
                vec![("fields", "server.port, server.port_range".to_owned())]
            }
            Self::PortRangeInverted { min, max } => {
                vec![("min", min.to_string()), ("max", max.to_string())]
            }
            Self::HistoryCpuShareInvalid { share } => vec![
                ("field", "providers.history.cpu_share".to_owned()),
                ("share", share.to_string()),
            ],
            Self::HistoryReleasesMissing | Self::HistoryReleasesOutsideSelective => vec![(
                "fields",
                "providers.history.strategy, providers.history.releases".to_owned(),
            )],
            Self::HistoryReleasePatternInvalid { pattern, detail } => vec![
                ("field", "providers.history.releases".to_owned()),
                ("pattern", pattern.clone()),
                ("detail", detail.clone()),
            ],
        }
    }
}

fn command_size_evidence(field: &str, bytes: u64) -> Vec<(&'static str, String)> {
    vec![
        ("field", field.to_owned()),
        ("bytes", bytes.to_string()),
        ("bytes_max", COMMAND_ARGUMENT_BYTES_MAX.to_string()),
    ]
}

fn lsp_engine_evidence(lsp: &str) -> Vec<(&'static str, String)> {
    vec![
        ("lsp", lsp.to_owned()),
        ("fields", "command, package_manager, embedded".to_owned()),
    ]
}

/// The bound check every numeric configuration key runs through.
fn out_of_range(
    field: &'static str,
    value: u64,
    min: u64,
    max: u64,
) -> Option<ConfigurationViolation> {
    (value < min || value > max).then_some(ConfigurationViolation::LimitOutOfRange {
        field,
        value,
        min,
        max,
    })
}

/// The first table row whose value sits outside its range, rows in key
/// order.
pub(crate) fn first_out_of_range<const ROWS: usize>(
    limits: [(&'static str, u64, u64, u64); ROWS],
) -> Option<ConfigurationViolation> {
    limits
        .into_iter()
        .find_map(|(field, value, min, max)| out_of_range(field, value, min, max))
}

/// Whether `segment` is `.` or `..`: a path segment that resolves outside
/// the location it names.
fn is_dot_path_segment(segment: &str) -> bool {
    matches!(segment, "." | "..")
}

/// Whether `key` can name an environment entry: nonempty, without `=` or a
/// NUL byte.
fn is_environment_key(key: &str) -> bool {
    !key.is_empty() && !key.contains('=') && !key.contains('\0')
}

/// Whether `program` is an absolute path on any platform the workspace can
/// run on: a `/` root, a backslash, or a drive prefix.
///
/// Acceptance refuses such a program in `rift.toml`, and an engine launch
/// refuses it again through this same classifier, so both answer alike on
/// every platform: `Path::is_absolute` calls `/usr/bin/engine` relative on
/// Windows and `C:\engine.exe` relative on Unix.
#[must_use]
pub fn is_absolute_program(program: &str) -> bool {
    match program.as_bytes() {
        [b'/' | b'\\', ..] => true,
        [drive, b':', ..] if drive.is_ascii_alphabetic() => true,
        _ => program.contains('\\'),
    }
}

fn path_patterns_violation(
    field: &'static str,
    patterns: &[PathPattern],
) -> Option<ConfigurationViolation> {
    patterns.iter().find_map(|pattern| {
        path_pattern_violation(&pattern.0).map(|_| ConfigurationViolation::PathPatternInvalid {
            field,
            pattern: pattern.0.clone(),
        })
    })
}

fn languages_violation(
    languages: &BTreeMap<String, LanguageConfiguration>,
    lsp: &BTreeMap<String, LspConfiguration>,
) -> Option<ConfigurationViolation> {
    if languages.len() > LANGUAGES_MAX {
        return out_of_range("languages", languages.len() as u64, 0, LANGUAGES_MAX as u64);
    }
    let mut includes = BTreeMap::<&str, &str>::new();
    for (identity, language) in languages {
        if Language::from_identity_segment(identity).is_err() {
            return Some(ConfigurationViolation::LanguageIdentityInvalid {
                language: identity.clone(),
            });
        }
        if let Some(violation) = language_violation(identity, language, lsp) {
            return Some(violation);
        }
        if let Some(patterns) = &language.include {
            for pattern in patterns {
                if let Some(first) = includes.insert(&pattern.0, identity) {
                    return Some(ConfigurationViolation::LanguageIncludeDuplicate {
                        pattern: pattern.0.clone(),
                        first: first.to_owned(),
                        second: identity.clone(),
                    });
                }
            }
        }
    }
    None
}

fn language_violation(
    identity: &str,
    language: &LanguageConfiguration,
    lsp: &BTreeMap<String, LspConfiguration>,
) -> Option<ConfigurationViolation> {
    let include_len = language.include.as_ref().map_or(0, Vec::len);
    first_out_of_range([
        (
            "languages.include",
            include_len as u64,
            0,
            CONFIGURATION_PATTERNS_MAX as u64,
        ),
        (
            "languages.exclude",
            language.exclude.len() as u64,
            0,
            CONFIGURATION_PATTERNS_MAX as u64,
        ),
    ])
    .or_else(|| {
        language
            .include
            .as_deref()
            .and_then(|patterns| path_patterns_violation("languages.include", patterns))
    })
    .or_else(|| path_patterns_violation("languages.exclude", &language.exclude))
    .or_else(|| match &language.lsp {
        Some(LanguageLspConfiguration::Named(name)) if !lsp.contains_key(name) => {
            Some(ConfigurationViolation::LanguageLspUnknown {
                language: identity.to_owned(),
                lsp: name.clone(),
            })
        }
        Some(LanguageLspConfiguration::Inline(configuration)) => {
            lsp_violation("languages.lsp", identity, configuration)
                .or_else(|| package_manager_language_violation(identity, configuration))
        }
        Some(LanguageLspConfiguration::Named(name)) => lsp
            .get(name)
            .and_then(|configuration| package_manager_language_violation(identity, configuration)),
        _ => None,
    })
}

fn package_manager_language_violation(
    identity: &str,
    configuration: &LspConfiguration,
) -> Option<ConfigurationViolation> {
    let package_manager = configuration.package_manager?;
    (!package_manager.supports(identity)).then(|| {
        ConfigurationViolation::LspPackageManagerLanguageInvalid {
            language: identity.to_owned(),
            package_manager,
        }
    })
}

fn lsp_configurations_violation(
    configurations: &BTreeMap<String, LspConfiguration>,
) -> Option<ConfigurationViolation> {
    if configurations.len() > LSP_CONFIGURATIONS_MAX {
        return out_of_range(
            "lsp",
            configurations.len() as u64,
            0,
            LSP_CONFIGURATIONS_MAX as u64,
        );
    }
    configurations.iter().find_map(|(name, configuration)| {
        let parsed = Language::from_identity_segment(name);
        if parsed.as_ref().is_err() || parsed.is_ok_and(|language| language.dialect.is_some()) {
            return Some(ConfigurationViolation::LspNameInvalid { name: name.clone() });
        }
        lsp_violation("lsp", name, configuration)
    })
}

fn lsp_violation(
    field: &'static str,
    name: &str,
    lsp: &LspConfiguration,
) -> Option<ConfigurationViolation> {
    let command_field = if field == "languages.lsp" {
        "languages.lsp.command"
    } else {
        "lsp.command"
    };
    let environment_field = if field == "languages.lsp" {
        "languages.lsp.environment"
    } else {
        "lsp.environment"
    };
    engine_selection_violation(name, lsp)
        .or_else(|| {
            lsp.command
                .as_ref()
                .and_then(|command| command.violation(command_field))
        })
        .or_else(|| {
            first_out_of_range([(
                environment_field,
                lsp.environment.len() as u64,
                0,
                LSP_ENVIRONMENT_ENTRIES_MAX as u64,
            )])
        })
        .or_else(|| {
            let key = lsp
                .environment
                .keys()
                .find(|key| !is_environment_key(key))?;
            Some(ConfigurationViolation::LspEnvironmentKeyInvalid {
                lsp: name.to_owned(),
                key: key.clone(),
            })
        })
        .or_else(|| {
            lsp.initialization_options
                .as_ref()
                .is_some_and(|options| !options.is_object())
                .then(
                    || ConfigurationViolation::LspInitializationOptionsNotObject {
                        lsp: name.to_owned(),
                    },
                )
        })
        .or_else(|| lsp_bounds_violation(lsp))
        .or_else(|| lsp_retry_violation(&lsp.retry))
        .or_else(|| lsp_restart_violation(&lsp.restart))
}

/// One engine selector per table. Package managers select an installed executable.
fn engine_selection_violation(
    name: &str,
    lsp: &LspConfiguration,
) -> Option<ConfigurationViolation> {
    let selected = usize::from(lsp.command.is_some())
        + usize::from(lsp.package_manager.is_some())
        + usize::from(lsp.embedded.is_some());
    match selected {
        0 => Some(ConfigurationViolation::LspEngineMissing {
            lsp: name.to_owned(),
        }),
        1 if lsp.embedded.is_some() => embedded_extras_violation(name, lsp),
        1 => None,
        _ => Some(ConfigurationViolation::LspEngineSelectionConflict {
            lsp: name.to_owned(),
        }),
    }
}

/// An embedded engine runs in process: `environment` and
/// `initialization_options` beside it are spawned-process keys that cannot
/// take effect, so the table is refused instead of silently ignored.
fn embedded_extras_violation(name: &str, lsp: &LspConfiguration) -> Option<ConfigurationViolation> {
    if !lsp.environment.is_empty() {
        return Some(ConfigurationViolation::LspEmbeddedExtras {
            lsp: name.to_owned(),
            field: "environment",
        });
    }
    lsp.initialization_options
        .as_ref()
        .map(|_| ConfigurationViolation::LspEmbeddedExtras {
            lsp: name.to_owned(),
            field: "initialization_options",
        })
}

fn lsp_retry_violation(retry: &RetryPolicy) -> Option<ConfigurationViolation> {
    first_out_of_range([
        (
            "lsp.retry.attempts",
            retry.attempts,
            RETRY_ATTEMPTS_MIN,
            RETRY_ATTEMPTS_MAX,
        ),
        (
            "lsp.retry.delay",
            retry.delay.milliseconds(),
            RETRY_DELAY_MS_MIN,
            RETRY_DELAY_MS_MAX,
        ),
        (
            "lsp.retry.delay_limit",
            retry.delay_limit.milliseconds(),
            RETRY_DELAY_LIMIT_MS_MIN,
            RETRY_DELAY_LIMIT_MS_MAX,
        ),
    ])
}

fn lsp_restart_violation(restart: &RestartPolicy) -> Option<ConfigurationViolation> {
    first_out_of_range([
        (
            "lsp.restart.attempts",
            restart.attempts,
            RESTART_ATTEMPTS_MIN,
            RESTART_ATTEMPTS_MAX,
        ),
        (
            "lsp.restart.window",
            restart.window.milliseconds(),
            RESTART_WINDOW_MS_MIN,
            RESTART_WINDOW_MS_MAX,
        ),
    ])
}

fn lsp_bounds_violation(lsp: &LspConfiguration) -> Option<ConfigurationViolation> {
    first_out_of_range([
        (
            "lsp.startup_timeout",
            lsp.startup_timeout.milliseconds(),
            LSP_STARTUP_TIMEOUT_MS_MIN,
            LSP_STARTUP_TIMEOUT_MS_MAX,
        ),
        (
            "lsp.request_timeout",
            lsp.request_timeout.milliseconds(),
            LSP_REQUEST_TIMEOUT_MS_MIN,
            LSP_REQUEST_TIMEOUT_MS_MAX,
        ),
        (
            "lsp.settle_delay",
            lsp.settle_delay.milliseconds(),
            LSP_SETTLE_DELAY_MS_MIN,
            LSP_SETTLE_DELAY_MS_MAX,
        ),
        (
            "lsp.output_limit",
            lsp.output_limit.bytes(),
            LSP_OUTPUT_BYTES_MIN,
            LSP_OUTPUT_BYTES_MAX,
        ),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::source::SOURCE_PATTERNS_MAX;
    use serde_json::json;

    fn lsp() -> LspConfiguration {
        LspConfiguration {
            command: Some(CommandInput::ProgramAndArguments(vec![
                "uvx".to_owned(),
                "ty".to_owned(),
                "server".to_owned(),
            ])),
            embedded: None,
            package_manager: None,
            environment: BTreeMap::new(),
            initialization_options: None,
            startup_timeout: Duration::from_millis(LSP_STARTUP_TIMEOUT_MS_DEFAULT),
            request_timeout: Duration::from_millis(LSP_REQUEST_TIMEOUT_MS_DEFAULT),
            settle_delay: Duration::from_millis(LSP_SETTLE_DELAY_MS_DEFAULT),
            output_limit: ByteSize::from_bytes(LSP_OUTPUT_BYTES_DEFAULT),
            retry: RetryPolicy::default(),
            restart: RestartPolicy::default(),
        }
    }

    #[test]
    fn test_byte_size_parses_every_documented_unit() {
        let cases = [
            ("0b", 0),
            ("1b", 1),
            ("16kb", 16 << 10),
            ("3mb", 3 << 20),
            ("2gb", 2 << 30),
            ("1tb", 1 << 40),
        ];
        for (text, bytes) in cases {
            assert_eq!(
                ByteSize::parse(text),
                Ok(ByteSize::from_bytes(bytes)),
                "{text}"
            );
        }
    }

    #[test]
    fn test_byte_size_refuses_malformed_spellings() {
        for text in [
            "", "16", "kb", "016kb", "16KB", "16KiB", "16kib", "16 kb", "-1b", "1.5kb",
        ] {
            assert!(ByteSize::parse(text).is_err(), "{text:?} must be refused");
        }
    }

    #[test]
    fn test_byte_size_refuses_overflow() {
        assert!(ByteSize::parse("99999999999tb").is_err());
        assert!(ByteSize::parse("999999999999999999999b").is_err());
    }

    #[test]
    fn test_base_unit_accessors_return_the_scaled_magnitude() {
        assert_eq!(ByteSize::parse("2kb").expect("spelling").bytes(), 2 << 10);
        assert_eq!(
            Duration::parse("2m").expect("spelling").milliseconds(),
            120_000
        );
    }

    #[test]
    fn test_byte_size_renders_largest_exact_unit() {
        let cases = [
            (0, "0b"),
            (1, "1b"),
            (16 << 10, "16kb"),
            ((16 << 10) + 1, "16385b"),
        ];
        for (bytes, text) in cases {
            assert_eq!(String::from(ByteSize::from_bytes(bytes)), text);
        }
    }

    #[test]
    fn test_duration_parses_every_documented_unit() {
        let cases = [
            ("0ms", 0),
            ("250ms", 250),
            ("30s", 30_000),
            ("5m", 300_000),
            ("2h", 7_200_000),
            ("1d", 86_400_000),
        ];
        for (text, milliseconds) in cases {
            assert_eq!(
                Duration::parse(text),
                Ok(Duration::from_millis(milliseconds)),
                "{text}"
            );
        }
    }

    #[test]
    fn test_duration_refuses_malformed_spellings_and_overflow() {
        for text in [
            "",
            "30",
            "s",
            "030s",
            "30S",
            "30 s",
            "1w",
            "99999999999999999d",
        ] {
            assert!(Duration::parse(text).is_err(), "{text:?} must be refused");
        }
    }

    #[test]
    fn test_duration_renders_largest_exact_unit() {
        let cases = [(0, "0ms"), (250, "250ms"), (30_000, "30s"), (90_000, "90s")];
        for (milliseconds, text) in cases {
            assert_eq!(String::from(Duration::from_millis(milliseconds)), text);
        }
    }

    #[test]
    fn test_unit_parse_error_names_the_expected_form() {
        let error = ByteSize::parse("16KiB").expect_err("an uppercase unit must be refused");
        let message = error.to_string();
        assert!(
            message.contains("16KiB") && message.contains("16kb"),
            "the failure must show the value and the documented form: {message}"
        );
        assert_eq!(error.value(), "16KiB");
        assert_eq!(error.expected(), ByteSize::EXPECTED);
    }

    #[test]
    fn test_values_round_trip_through_serde_in_canonical_spelling() {
        let size: ByteSize =
            serde_json::from_value(json!("16kb")).expect("spelling must be accepted");
        assert_eq!(serde_json::to_value(size).expect("render"), json!("16kb"));
        let duration: Duration =
            serde_json::from_value(json!("90s")).expect("spelling must be accepted");
        assert_eq!(
            serde_json::to_value(duration).expect("render"),
            json!("90s")
        );
        let refused = serde_json::from_value::<ByteSize>(json!("16KiB"))
            .expect_err("the serde boundary must refuse what parse refuses");
        assert!(
            refused.to_string().contains("16kb"),
            "the serde failure must carry the documented form: {refused}"
        );
    }

    #[test]
    fn test_empty_configuration_carries_the_documented_defaults() {
        let configuration: WorkspaceConfiguration =
            serde_json::from_value(json!({})).expect("empty configuration must deserialize");
        assert_eq!(configuration, WorkspaceConfiguration::default());
        let execution = &configuration.execution;
        assert_eq!(execution.max_code, ByteSize::from_bytes(16 << 10));
        assert_eq!(execution.max_timeout, Duration::from_millis(30_000));
        assert_eq!(execution.max_output, ByteSize::from_bytes(8 << 10));
        assert_eq!(execution.max_concurrent, 2);
        assert!(configuration.providers.history.enabled);
        assert_eq!(
            configuration.providers.history,
            HistoryConfiguration {
                enabled: true,
                max_revisions: HISTORY_REVISIONS_DEFAULT,
                tree_entries: HISTORY_TREE_ENTRIES_DEFAULT,
                release_tags: HISTORY_RELEASE_TAGS_DEFAULT,
                move_deletions: HISTORY_MOVE_DELETIONS_DEFAULT,
                strategy: HistoryStrategy::Everything,
                releases: Vec::new(),
                batch_commits: HISTORY_BATCH_COMMITS_DEFAULT,
                batch_size: ByteSize::from_bytes(HISTORY_BATCH_BYTES_DEFAULT),
                cpu_share: HISTORY_CPU_SHARE_DEFAULT,
            }
        );
        let vector = &configuration.search.vector;
        let ranking = &configuration.search.ranking;
        assert!(is_weight(
            ranking.identifier_weight,
            IDENTIFIER_WEIGHT_DEFAULT
        ));
        assert!(is_weight(ranking.lexical_weight, LEXICAL_WEIGHT_DEFAULT));
        assert!(is_weight(ranking.vector_weight, VECTOR_WEIGHT_DEFAULT));
        assert!(!vector.disabled);
        assert_eq!(
            vector.embedding,
            EmbeddingConfiguration::Hf {
                model: EMBEDDING_MODEL_DEFAULT.to_owned(),
                download_timeout: Duration::from_millis(300_000),
                download_attempts: 3,
                batch_inputs: 32,
                max_tokens: 256,
            }
        );
        assert_eq!(vector.candidates, 200);
        assert_eq!(vector.candidates_per_file, 3);
        assert_eq!(vector.max_vectors, 200_000);
        assert_eq!(configuration.search.pool_slots, 4);
        assert_eq!(configuration.search.lexical.units_max, 1_000_000);
        assert_eq!(configuration.search.lexical.transaction_units, 5_000);
        assert_eq!(
            configuration.search.lexical.transaction_size,
            ByteSize::from_bytes(16 << 20)
        );
        assert_eq!(
            configuration.search.lexical.mmap_size,
            ByteSize::from_bytes(1_073_741_824)
        );
        assert_eq!(ranking.fusion_k, 60);
        assert_eq!(
            configuration.search.busy_timeout,
            Duration::from_millis(SEARCH_BUSY_TIMEOUT_MS_DEFAULT)
        );
        assert!(configuration.source.include.is_empty());
        assert!(configuration.source.exclude.is_empty());
        assert!(configuration.source.respect_gitignore);
        assert!(configuration.dependencies.packages.is_empty());

        assert!(configuration.languages.is_empty());
        assert!(configuration.lsp.is_empty());
        assert_eq!(
            configuration.search.text.include,
            vec![PathPattern(TEXT_INCLUDE_PATTERN_DEFAULT.to_owned())]
        );
        assert_eq!(
            configuration.search.text.excluded_lockfiles,
            EXCLUDED_LOCKFILES_DEFAULT.map(str::to_owned)
        );
        assert!(
            configuration
                .search
                .text
                .excluded_lockfiles
                .contains(&"deno.lock".to_owned())
        );
        assert_eq!(configuration.validate(), Ok(()));
    }

    #[test]
    fn test_excluded_lockfiles_accept_file_names_and_refuse_anything_else() {
        let written = json!({ "search": { "text": { "excluded_lockfiles": ["yarn.lock"] } } });
        let configuration: WorkspaceConfiguration =
            serde_json::from_value(written).expect("a lockfile list deserializes");
        assert_eq!(configuration.search.text.excluded_lockfiles, ["yarn.lock"]);
        assert_eq!(configuration.validate(), Ok(()));
        let empty = json!({ "search": { "text": { "excluded_lockfiles": [] } } });
        let configuration: WorkspaceConfiguration =
            serde_json::from_value(empty).expect("an empty list indexes every lockfile");
        assert_eq!(configuration.validate(), Ok(()));

        let long = "l".repeat(LOCKFILE_NAME_BYTES_MAX + 1);
        for name in [
            "",
            "crates/Cargo.lock",
            "a\\b.lock",
            ".",
            "..",
            "bad\u{7}.lock",
            &long,
        ] {
            let mut configuration = WorkspaceConfiguration::default();
            configuration.search.text.excluded_lockfiles = vec![name.to_owned()];
            assert_eq!(
                configuration.validate(),
                Err(ConfigurationViolation::FileNameInvalid {
                    field: "search.text.excluded_lockfiles",
                    name: name.to_owned(),
                }),
                "{name:?} must be refused"
            );
        }
        let mut configuration = WorkspaceConfiguration::default();
        configuration.search.text.excluded_lockfiles = vec!["x.lock".to_owned(); 65];
        assert!(matches!(
            configuration.validate(),
            Err(ConfigurationViolation::LimitOutOfRange {
                field: "search.text.excluded_lockfiles",
                ..
            })
        ));
    }

    #[test]
    fn test_unknown_keys_are_refused_at_every_level() {
        let cases = [
            json!({ "unknown": true }),
            json!({ "execution": { "unknown": true } }),
            json!({ "providers": { "unknown": {} } }),
            json!({ "providers": { "history": { "unknown": 1 } } }),
            json!({ "providers": { "binding": { "enabled": true } } }),
            json!({ "global": { "unknown": true } }),
            json!({ "search": { "unknown": "x" } }),
            json!({ "search": { "text": { "unknown": "x" } } }),
            json!({ "source": { "unknown": "x" } }),
            json!({ "dependencies": { "unknown": "x" } }),
            json!({ "dependencies": { "enabled": true } }),
            json!({ "dependencies": { "include": ["serde"] } }),
            json!({ "dependencies": { "exclude": ["serde"] } }),
            json!({ "lsp": { "ty": {
                "command": "ty", "unknown": 1,
            } } }),
            json!({ "engines": {} }),
            json!({ "execution": { "allow": ["python"] } }),
        ];
        for case in cases {
            assert!(
                serde_json::from_value::<WorkspaceConfiguration>(case.clone()).is_err(),
                "{case} must be refused"
            );
        }
    }

    /// One way to break an execution bound, and the field the refusal names.
    type ExecutionBoundCase = (fn(&mut ExecutionConfiguration), &'static str);

    #[test]
    fn test_execution_bounds_are_enforced() {
        let cases: [ExecutionBoundCase; 4] = [
            (
                |execution| execution.max_code = ByteSize::from_bytes(EXECUTION_CODE_BYTES_MAX + 1),
                "execution.max_code",
            ),
            (
                |execution| {
                    execution.max_timeout = Duration::from_millis(EXECUTION_TIMEOUT_MS_MAX + 1);
                },
                "execution.max_timeout",
            ),
            (
                |execution| {
                    execution.max_output = ByteSize::from_bytes(EXECUTION_OUTPUT_BYTES_MAX + 1);
                },
                "execution.max_output",
            ),
            (
                |execution| execution.max_concurrent = 0,
                "execution.max_concurrent",
            ),
        ];
        for (break_bound, expected_field) in cases {
            let mut configuration = WorkspaceConfiguration::default();
            break_bound(&mut configuration.execution);
            let violation = configuration
                .validate()
                .expect_err("the broken bound must refuse the configuration");
            let named_field = violation
                .evidence()
                .first()
                .map(|(key, value)| (*key, value.clone()));
            assert_eq!(
                named_field,
                Some(("field", (*expected_field).to_owned())),
                "unexpected violation {violation:?}"
            );
        }
    }

    /// One way to break a syntax bound, and the field the refusal names.
    type SyntaxBoundCase = (fn(&mut SyntaxConfiguration), &'static str);

    #[test]
    fn test_syntax_bounds_are_enforced_at_both_edges() {
        let breaks: [SyntaxBoundCase; 4] = [
            (
                |syntax| syntax.max_file = ByteSize::from_bytes(0),
                "providers.syntax.max_file",
            ),
            (
                |syntax| syntax.max_file = ByteSize::from_bytes(SYNTAX_FILE_BYTES_MAX + 1),
                "providers.syntax.max_file",
            ),
            (
                |syntax| syntax.max_syntax_elements = SYNTAX_ELEMENTS_MAX + 1,
                "providers.syntax.max_syntax_elements",
            ),
            (|syntax| syntax.max_depth = 0, "providers.syntax.max_depth"),
        ];
        for (break_bound, expected_field) in breaks {
            let mut configuration = WorkspaceConfiguration::default();
            break_bound(&mut configuration.providers.syntax);
            let violation = configuration
                .validate()
                .expect_err("the broken bound must refuse the configuration");
            assert_eq!(
                violation
                    .evidence()
                    .first()
                    .map(|(key, value)| (*key, value.clone())),
                Some(("field", expected_field.to_owned())),
                "unexpected violation {violation:?}"
            );
        }
        let mut configuration = WorkspaceConfiguration::default();
        configuration.providers.syntax = SyntaxConfiguration {
            max_file: ByteSize::from_bytes(SYNTAX_FILE_BYTES_MAX),
            max_syntax_elements: SYNTAX_ELEMENTS_MAX,
            max_depth: SYNTAX_DEPTH_MAX,
            frameworks: Vec::new(),
        };
        assert_eq!(configuration.validate(), Ok(()));
    }

    #[test]
    fn framework_configuration_bounds_schema_and_defaults_agree() {
        let mut configuration = WorkspaceConfiguration::default();
        assert!(configuration.providers.syntax.frameworks.is_empty());
        let selection = SyntaxFrameworkConfiguration {
            include: vec![PathPattern("app/**".to_owned()); SYNTAX_FRAMEWORK_PATTERNS_MAX],
            angular: true,
            tailwind: Some(TailwindVersion::V4),
        };
        configuration.providers.syntax.frameworks = vec![selection; SYNTAX_FRAMEWORKS_MAX];
        assert_eq!(configuration.validate(), Ok(()));
        configuration
            .providers
            .syntax
            .frameworks
            .push(SyntaxFrameworkConfiguration::default());
        assert!(configuration.validate().is_err());
        configuration.providers.syntax.frameworks.pop();
        configuration.providers.syntax.frameworks[0]
            .include
            .push(PathPattern("extra/**".to_owned()));
        assert!(configuration.validate().is_err());
        configuration.providers.syntax.frameworks = vec![SyntaxFrameworkConfiguration {
            include: vec![PathPattern("app\\source".to_owned())],
            ..SyntaxFrameworkConfiguration::default()
        }];
        assert!(matches!(
            configuration.validate(),
            Err(ConfigurationViolation::PathPatternInvalid {
                field: "providers.syntax.frameworks.include",
                ..
            })
        ));
        let schema = crate::schema::configuration_schema();
        assert_eq!(
            schema["$defs"]["SyntaxConfiguration"]["properties"]["frameworks"]["maxItems"],
            serde_json::json!(SYNTAX_FRAMEWORKS_MAX)
        );
        assert_eq!(
            schema["$defs"]["SyntaxFrameworkConfiguration"]["properties"]["include"]["maxItems"],
            serde_json::json!(SYNTAX_FRAMEWORK_PATTERNS_MAX)
        );
        assert_eq!(
            serde_json::to_value(TailwindVersion::V3).expect("version serializes"),
            serde_json::json!("v3")
        );
        assert_eq!(
            serde_json::to_value(TailwindVersion::V4).expect("version serializes"),
            serde_json::json!("v4")
        );
    }

    #[test]
    fn test_execution_bounds_accept_their_edges() {
        let mut configuration = WorkspaceConfiguration::default();
        configuration.execution.max_code = ByteSize::from_bytes(EXECUTION_CODE_BYTES_MAX);
        configuration.execution.max_timeout = Duration::from_millis(EXECUTION_TIMEOUT_MS_MAX);
        configuration.execution.max_output = ByteSize::from_bytes(0);
        configuration.execution.max_concurrent = EXECUTION_CONCURRENT_MAX;
        configuration.providers.history.max_revisions = HISTORY_REVISIONS_MAX;
        assert_eq!(configuration.validate(), Ok(()));
    }

    #[test]
    fn test_server_defaults_state_four_workers_and_thirty_seconds() {
        let table = ServerConfiguration::default();
        assert_eq!(table.num_workers, 4);
        assert_eq!(table.worker_queue_timeout, Duration::from_millis(30_000));
        assert_eq!(table.idle_timeout, Duration::from_millis(1_800_000));
        assert_eq!(table.readiness_timeout, Duration::from_millis(30_000));
        assert_eq!(table.validation_interval, Duration::from_millis(30_000));
        assert_eq!(table.version_control_timeout, Duration::from_millis(3_000));
        assert_eq!(WorkspaceConfiguration::default().validate(), Ok(()));
    }

    #[test]
    fn test_global_defaults_match_cloud_client_configuration() {
        let global = GlobalConfiguration::default();
        assert!(global.enabled);
        assert_eq!(global.endpoint, "https://api.volar.sh/rift/rest");
        assert_eq!(global.token_env, "RIFT_API_TOKEN");
        assert_eq!(global.connect_timeout, Duration::from_millis(3_000));
        assert_eq!(global.request_timeout, Duration::from_millis(15_000));
        assert_eq!(global.attempts, 3);
        assert_eq!(global.max_in_flight, 4);
        assert_eq!(global.capabilities_ttl, Duration::from_millis(900_000));
        assert_eq!(global.resolution_ttl, Duration::from_millis(900_000));
        assert_eq!(global.failure_ttl, Duration::from_millis(30_000));

        let configuration: WorkspaceConfiguration =
            serde_json::from_value(json!({})).expect("empty configuration must deserialize");
        assert_eq!(configuration.global, global);
    }

    #[test]
    fn test_global_table_deserializes_all_configuration_keys() {
        let configuration: WorkspaceConfiguration = serde_json::from_value(json!({
            "global": {
                "enabled": false,
                "endpoint": "http://127.0.0.1:8080/test",
                "token_env": "CUSTOM_TOKEN",
                "connect_timeout": "100ms",
                "request_timeout": "5m",
                "attempts": 1,
                "max_in_flight": 32,
                "capabilities_ttl": "1m",
                "resolution_ttl": "24h",
                "failure_ttl": "1s"
            }
        }))
        .expect("global table must deserialize");
        assert!(!configuration.global.enabled);
        assert_eq!(configuration.global.endpoint, "http://127.0.0.1:8080/test");
        assert_eq!(configuration.global.token_env, "CUSTOM_TOKEN");
        assert_eq!(configuration.global.connect_timeout.milliseconds(), 100);
        assert_eq!(configuration.global.request_timeout.milliseconds(), 300_000);
        assert_eq!(configuration.global.attempts, 1);
        assert_eq!(configuration.global.max_in_flight, 32);
        assert_eq!(configuration.global.capabilities_ttl.milliseconds(), 60_000);
        assert_eq!(
            configuration.global.resolution_ttl.milliseconds(),
            86_400_000
        );
        assert_eq!(configuration.global.failure_ttl.milliseconds(), 1_000);
        assert_eq!(configuration.validate(), Ok(()));
    }

    #[test]
    fn test_global_configuration_does_not_validate_client_owned_strings() {
        let mut configuration = WorkspaceConfiguration::default();
        configuration.global.endpoint = String::new();
        configuration.global.token_env = String::new();
        assert_eq!(configuration.validate(), Ok(()));
    }

    #[test]
    fn test_global_bounds_accept_edges_and_refuse_each_outside_value() {
        type BoundCase = (&'static str, u64, u64, fn(&mut GlobalConfiguration, u64));

        let mut configuration = WorkspaceConfiguration::default();
        let cases: [BoundCase; 10] = [
            (
                "global.connect_timeout",
                GLOBAL_CONNECT_TIMEOUT_MS_MIN,
                GLOBAL_CONNECT_TIMEOUT_MS_MAX,
                |global, value| global.connect_timeout = Duration::from_millis(value),
            ),
            (
                "global.request_timeout",
                GLOBAL_REQUEST_TIMEOUT_MS_MIN,
                GLOBAL_REQUEST_TIMEOUT_MS_MAX,
                |global, value| global.request_timeout = Duration::from_millis(value),
            ),
            (
                "global.attempts",
                GLOBAL_ATTEMPTS_MIN,
                GLOBAL_ATTEMPTS_MAX,
                |global, value| global.attempts = value,
            ),
            (
                "global.max_in_flight",
                GLOBAL_MAX_IN_FLIGHT_MIN,
                GLOBAL_MAX_IN_FLIGHT_MAX,
                |global, value| global.max_in_flight = value,
            ),
            (
                "global.max_request",
                GLOBAL_REQUEST_BYTES_MIN,
                GLOBAL_REQUEST_BYTES_MAX,
                |global, value| global.max_request = ByteSize::from_bytes(value),
            ),
            (
                "global.max_response",
                GLOBAL_RESPONSE_BYTES_MIN,
                GLOBAL_RESPONSE_BYTES_MAX,
                |global, value| global.max_response = ByteSize::from_bytes(value),
            ),
            (
                "global.max_source",
                GLOBAL_SOURCE_BYTES_MIN,
                GLOBAL_SOURCE_BYTES_MAX,
                |global, value| global.max_source = ByteSize::from_bytes(value),
            ),
            (
                "global.capabilities_ttl",
                GLOBAL_CACHE_TTL_MS_MIN,
                GLOBAL_CACHE_TTL_MS_MAX,
                |global, value| global.capabilities_ttl = Duration::from_millis(value),
            ),
            (
                "global.resolution_ttl",
                GLOBAL_CACHE_TTL_MS_MIN,
                GLOBAL_CACHE_TTL_MS_MAX,
                |global, value| global.resolution_ttl = Duration::from_millis(value),
            ),
            (
                "global.failure_ttl",
                GLOBAL_FAILURE_TTL_MS_MIN,
                GLOBAL_FAILURE_TTL_MS_MAX,
                |global, value| global.failure_ttl = Duration::from_millis(value),
            ),
        ];
        for (field, min, max, set) in cases {
            set(&mut configuration.global, min);
            assert_eq!(
                configuration.validate(),
                Ok(()),
                "{field} minimum must be accepted"
            );
            set(&mut configuration.global, max);
            assert_eq!(
                configuration.validate(),
                Ok(()),
                "{field} maximum must be accepted"
            );
            for value in [min.saturating_sub(1), max + 1] {
                set(&mut configuration.global, value);
                assert_eq!(
                    configuration.validate(),
                    Err(ConfigurationViolation::LimitOutOfRange {
                        field,
                        value,
                        min,
                        max,
                    }),
                    "{field} value {value} must be refused"
                );
            }
            set(&mut configuration.global, min);
        }
    }

    #[test]
    fn test_global_schema_declares_keys_and_bounds() {
        let schema =
            serde_json::to_value(schemars::schema_for!(WorkspaceConfiguration)).expect("schema");
        let global = &schema["$defs"]["GlobalConfiguration"];
        let properties = &global["properties"];
        for field in [
            "enabled",
            "endpoint",
            "token_env",
            "connect_timeout",
            "request_timeout",
            "attempts",
            "max_in_flight",
            "max_request",
            "max_response",
            "max_source",
            "capabilities_ttl",
            "resolution_ttl",
            "failure_ttl",
        ] {
            assert!(
                properties.get(field).is_some(),
                "global.{field} must be in schema"
            );
        }
        assert_eq!(
            properties["connect_timeout"]["rift:range"],
            json!({ "min": "100ms", "max": "30s" })
        );
        for (field, default, maximum) in [
            ("max_request", "4mb", "64mb"),
            ("max_response", "32mb", "1gb"),
            ("max_source", "1mb", "64mb"),
        ] {
            assert_eq!(properties[field]["default"], json!(default));
            assert_eq!(
                properties[field]["rift:range"],
                json!({ "min": "1b", "max": maximum })
            );
        }
        assert_eq!(
            properties["request_timeout"]["rift:range"],
            json!({ "min": "1s", "max": "5m" })
        );
        assert_eq!(
            properties["capabilities_ttl"]["rift:range"],
            json!({ "min": "1m", "max": "1d" })
        );
        assert_eq!(
            properties["resolution_ttl"]["rift:range"],
            json!({ "min": "1m", "max": "1d" })
        );
        assert_eq!(
            properties["failure_ttl"]["rift:range"],
            json!({ "min": "1s", "max": "1h" })
        );
        assert_eq!(
            properties["attempts"]["minimum"],
            json!(GLOBAL_ATTEMPTS_MIN)
        );
        assert_eq!(
            properties["attempts"]["maximum"],
            json!(GLOBAL_ATTEMPTS_MAX)
        );
        assert_eq!(
            properties["max_in_flight"]["minimum"],
            json!(GLOBAL_MAX_IN_FLIGHT_MIN)
        );
        assert_eq!(
            properties["max_in_flight"]["maximum"],
            json!(GLOBAL_MAX_IN_FLIGHT_MAX)
        );
    }

    #[test]
    fn test_global_bound_errors_name_field_and_range() {
        let mut configuration = WorkspaceConfiguration::default();
        configuration.global.connect_timeout = Duration::from_millis(0);
        let violation = configuration
            .validate()
            .expect_err("an invalid global timeout must be refused");
        assert_eq!(
            violation.evidence(),
            vec![
                ("field", "global.connect_timeout".to_owned()),
                ("value", "0".to_owned()),
                ("range", "100..=30000".to_owned()),
            ]
        );
    }

    #[test]
    fn test_repository_workspace_bounds_are_enforced() {
        let mut configuration = WorkspaceConfiguration::default();
        assert_eq!(configuration.server.workspaces, SERVER_WORKSPACES_DEFAULT);
        for value in [0, SERVER_WORKSPACES_MAX + 1] {
            configuration.server.workspaces = value;
            assert!(matches!(
                configuration.validate(),
                Err(ConfigurationViolation::LimitOutOfRange {
                    field: "server.workspaces",
                    ..
                })
            ));
        }
        for value in [1, SERVER_WORKSPACES_MAX] {
            configuration.server.workspaces = value;
            assert_eq!(configuration.validate(), Ok(()));
        }
    }

    #[test]
    fn test_logs_stderr_limit_bounds_are_enforced() {
        let mut configuration = WorkspaceConfiguration::default();
        assert_eq!(
            configuration.logs.stderr_limit,
            ByteSize::from_bytes(LOGS_STDERR_BYTES_DEFAULT)
        );
        assert_eq!(LOGS_STDERR_BYTES_DEFAULT, 1 << 20, "the default is 1mb");
        for value in [0, LOGS_STDERR_BYTES_MIN - 1, LOGS_STDERR_BYTES_MAX + 1] {
            configuration.logs.stderr_limit = ByteSize::from_bytes(value);
            assert!(matches!(
                configuration.validate(),
                Err(ConfigurationViolation::LimitOutOfRange {
                    field: "logs.stderr_limit",
                    ..
                })
            ));
        }
        for value in [LOGS_STDERR_BYTES_MIN, LOGS_STDERR_BYTES_MAX] {
            configuration.logs.stderr_limit = ByteSize::from_bytes(value);
            assert_eq!(configuration.validate(), Ok(()));
        }
    }

    #[test]
    fn test_logs_delivery_bounds_are_enforced() {
        for field in ["queue_records", "cardinality_limit"] {
            for value in [0, 65_537] {
                let configuration = WorkspaceConfiguration {
                    logs: serde_json::from_value(json!({field: value})).expect("log settings"),
                    ..WorkspaceConfiguration::default()
                };
                assert!(
                    matches!(
                        configuration.validate(),
                        Err(ConfigurationViolation::LimitOutOfRange { .. })
                    ),
                    "{field}={value}"
                );
            }
            for value in [1, 65_536] {
                let configuration = WorkspaceConfiguration {
                    logs: serde_json::from_value(json!({field: value})).expect("log settings"),
                    ..WorkspaceConfiguration::default()
                };
                assert_eq!(configuration.validate(), Ok(()), "{field}={value}");
            }
        }
        for field in ["flush_interval", "retry_interval"] {
            for value in [0, LOGS_DELIVERY_MS_MAX + 1] {
                let duration = Duration::from_millis(value);
                let configuration = WorkspaceConfiguration {
                    logs: serde_json::from_value(json!({field: duration})).expect("log settings"),
                    ..WorkspaceConfiguration::default()
                };
                let failure = configuration.validate();
                assert!(
                    matches!(failure, Err(ConfigurationViolation::LimitOutOfRange { .. })),
                    "{field}={duration:?}: {failure:?}"
                );
            }
            for value in [LOGS_DELIVERY_MS_MIN, LOGS_DELIVERY_MS_MAX] {
                let duration = Duration::from_millis(value);
                let configuration = WorkspaceConfiguration {
                    logs: serde_json::from_value(json!({field: duration})).expect("log settings"),
                    ..WorkspaceConfiguration::default()
                };
                assert_eq!(configuration.validate(), Ok(()), "{field}={duration:?}");
            }
        }
    }

    #[test]
    fn test_logs_stderr_limit_reads_a_byte_size() {
        let parsed: LogsConfiguration =
            serde_json::from_value(json!({"stderr_limit": "8mb"})).expect("a byte size parses");
        assert_eq!(parsed.stderr_limit, ByteSize::from_bytes(8 << 20));
        assert!(
            serde_json::from_value::<LogsConfiguration>(json!({"stderr_limit": 1_048_576}))
                .is_err(),
            "a bare number names no unit"
        );
    }

    #[test]
    fn test_logs_stall_delay_bounds_are_enforced() {
        let mut configuration = WorkspaceConfiguration::default();
        assert_eq!(
            configuration.logs.stall_delay,
            Duration::from_millis(LOGS_STALL_DELAY_MS_DEFAULT)
        );
        for value in [0, LOGS_STALL_DELAY_MS_MIN - 1, LOGS_STALL_DELAY_MS_MAX + 1] {
            configuration.logs.stall_delay = Duration::from_millis(value);
            assert!(matches!(
                configuration.validate(),
                Err(ConfigurationViolation::LimitOutOfRange {
                    field: "logs.stall_delay",
                    ..
                })
            ));
        }
        for value in [LOGS_STALL_DELAY_MS_MIN, LOGS_STALL_DELAY_MS_MAX] {
            configuration.logs.stall_delay = Duration::from_millis(value);
            assert_eq!(configuration.validate(), Ok(()));
        }
    }

    #[test]
    fn test_background_validation_and_version_control_bounds_are_enforced() {
        let mut configuration = WorkspaceConfiguration::default();
        for value in [
            0,
            SERVER_VALIDATION_INTERVAL_MS_MIN - 1,
            SERVER_VALIDATION_INTERVAL_MS_MAX + 1,
        ] {
            configuration.server.validation_interval = Duration::from_millis(value);
            assert!(matches!(
                configuration.validate(),
                Err(ConfigurationViolation::LimitOutOfRange {
                    field: "server.validation_interval",
                    ..
                })
            ));
        }
        for value in [
            SERVER_VALIDATION_INTERVAL_MS_MIN,
            SERVER_VALIDATION_INTERVAL_MS_MAX,
        ] {
            configuration.server.validation_interval = Duration::from_millis(value);
            assert_eq!(configuration.validate(), Ok(()));
        }
        for value in [0, SERVER_VERSION_CONTROL_TIMEOUT_MS_MAX + 1] {
            configuration.server.version_control_timeout = Duration::from_millis(value);
            assert!(matches!(
                configuration.validate(),
                Err(ConfigurationViolation::LimitOutOfRange {
                    field: "server.version_control_timeout",
                    ..
                })
            ));
        }
        for value in [1, SERVER_VERSION_CONTROL_TIMEOUT_MS_MAX] {
            configuration.server.version_control_timeout = Duration::from_millis(value);
            assert_eq!(configuration.validate(), Ok(()));
        }
    }

    #[test]
    fn test_server_bounds_are_enforced() {
        let mut configuration = WorkspaceConfiguration::default();
        for workers in [0, SERVER_NUM_WORKERS_MAX + 1] {
            configuration.server.num_workers = workers;
            assert!(
                matches!(
                    configuration.validate(),
                    Err(ConfigurationViolation::LimitOutOfRange {
                        field: "server.num_workers",
                        ..
                    })
                ),
                "num_workers {workers} must be refused"
            );
        }
        configuration.server.num_workers = SERVER_NUM_WORKERS_MAX;
        for timeout_ms in [0, SERVER_QUEUE_TIMEOUT_MS_MAX + 1] {
            configuration.server.worker_queue_timeout = Duration::from_millis(timeout_ms);
            assert!(
                matches!(
                    configuration.validate(),
                    Err(ConfigurationViolation::LimitOutOfRange {
                        field: "server.worker_queue_timeout",
                        ..
                    })
                ),
                "worker_queue_timeout {timeout_ms}ms must be refused"
            );
        }
        configuration.server.worker_queue_timeout =
            Duration::from_millis(SERVER_QUEUE_TIMEOUT_MS_MAX);
        for timeout_ms in [
            SERVER_IDLE_TIMEOUT_MS_MIN - 1,
            SERVER_IDLE_TIMEOUT_MS_MAX + 1,
        ] {
            configuration.server.idle_timeout = Duration::from_millis(timeout_ms);
            assert!(
                matches!(
                    configuration.validate(),
                    Err(ConfigurationViolation::LimitOutOfRange {
                        field: "server.idle_timeout",
                        ..
                    })
                ),
                "idle_timeout {timeout_ms}ms must be refused"
            );
        }
        for timeout_ms in [SERVER_IDLE_TIMEOUT_MS_MIN, SERVER_IDLE_TIMEOUT_MS_MAX] {
            configuration.server.idle_timeout = Duration::from_millis(timeout_ms);
            assert_eq!(
                configuration.validate(),
                Ok(()),
                "idle_timeout {timeout_ms}ms must be accepted"
            );
        }
        configuration.server.idle_timeout = Duration::from_millis(SERVER_IDLE_TIMEOUT_MS_MAX);
        for timeout_ms in [
            SERVER_READINESS_TIMEOUT_MS_MIN - 1,
            SERVER_READINESS_TIMEOUT_MS_MAX + 1,
        ] {
            configuration.server.readiness_timeout = Duration::from_millis(timeout_ms);
            assert!(
                matches!(
                    configuration.validate(),
                    Err(ConfigurationViolation::LimitOutOfRange {
                        field: "server.readiness_timeout",
                        ..
                    })
                ),
                "readiness_timeout {timeout_ms}ms must be refused"
            );
        }
        for timeout_ms in [
            SERVER_READINESS_TIMEOUT_MS_MIN,
            SERVER_READINESS_TIMEOUT_MS_MAX,
        ] {
            configuration.server.readiness_timeout = Duration::from_millis(timeout_ms);
            assert_eq!(
                configuration.validate(),
                Ok(()),
                "readiness_timeout {timeout_ms}ms must be accepted"
            );
        }
    }

    #[test]
    fn test_port_selection_bounds_are_enforced() {
        let mut configuration = WorkspaceConfiguration::default();
        configuration.server.port = Some(SERVER_PORT_FLOOR - 1);
        assert!(
            matches!(
                configuration.validate(),
                Err(ConfigurationViolation::LimitOutOfRange {
                    field: "server.port",
                    ..
                })
            ),
            "a pinned port below the floor must be refused"
        );
        configuration.server.port = Some(SERVER_PORT_FLOOR);
        assert_eq!(configuration.validate(), Ok(()));

        configuration.server.port_range = Some(PortRange {
            min: 11_000,
            max: 12_000,
        });
        assert_eq!(
            configuration.validate(),
            Err(ConfigurationViolation::PortSelectionConflict),
            "a pinned port and a range together must be refused"
        );

        configuration.server.port = None;
        assert_eq!(configuration.validate(), Ok(()));
        configuration.server.port_range = Some(PortRange {
            min: SERVER_PORT_FLOOR - 1,
            max: 12_000,
        });
        assert!(
            matches!(
                configuration.validate(),
                Err(ConfigurationViolation::LimitOutOfRange {
                    field: "server.port_range.min",
                    ..
                })
            ),
            "a range starting below the floor must be refused"
        );
        configuration.server.port_range = Some(PortRange {
            min: 12_000,
            max: 11_000,
        });
        assert_eq!(
            configuration.validate(),
            Err(ConfigurationViolation::PortRangeInverted {
                min: 12_000,
                max: 11_000,
            }),
            "a backwards range must be refused"
        );
    }

    #[test]
    fn test_serving_ports_resolve_pin_range_and_default() {
        let mut table = ServerConfiguration::default();
        assert_eq!(table.serving_ports(), SERVER_PORT_MIN..=SERVER_PORT_MAX);
        table.port_range = Some(PortRange {
            min: 11_000,
            max: 12_000,
        });
        assert_eq!(table.serving_ports(), 11_000..=12_000);
        table.port = Some(11_500);
        assert_eq!(
            table.serving_ports(),
            11_500..=11_500,
            "a pinned port narrows the selection to itself"
        );
    }

    #[test]
    fn test_port_violations_carry_their_evidence() {
        let conflict = ConfigurationViolation::PortSelectionConflict;
        assert_eq!(
            conflict.evidence(),
            vec![("fields", "server.port, server.port_range".to_owned())]
        );
        let inverted = ConfigurationViolation::PortRangeInverted {
            min: 12_000,
            max: 11_000,
        };
        assert_eq!(
            inverted.evidence(),
            vec![("min", "12000".to_owned()), ("max", "11000".to_owned())]
        );
    }

    #[test]
    fn test_history_strategy_and_releases_parse_from_the_file() {
        let configuration: WorkspaceConfiguration = serde_json::from_value(json!({
            "providers": {"history": {
                "strategy": "selective",
                "releases": ["v1.*", "1.80.0"],
                "batch_commits": 5,
                "batch_size": "2mb",
                "cpu_share": 0.5
            }}
        }))
        .expect("the table deserializes");
        let history = &configuration.providers.history;
        assert_eq!(history.strategy, HistoryStrategy::Selective);
        assert_eq!(history.releases, ["v1.*", "1.80.0"]);
        assert_eq!(history.batch_commits, 5);
        assert_eq!(history.batch_size, ByteSize::from_bytes(2 << 20));
        assert!(is_weight(history.cpu_share, 0.5));
        assert_eq!(configuration.validate(), Ok(()));
    }

    #[test]
    fn test_history_releases_belong_to_selective_alone() {
        let mut configuration = WorkspaceConfiguration::default();
        configuration.providers.history.strategy = HistoryStrategy::Selective;
        assert_eq!(
            configuration.validate(),
            Err(ConfigurationViolation::HistoryReleasesMissing)
        );
        configuration.providers.history.strategy = HistoryStrategy::Everything;
        configuration.providers.history.releases = vec!["v1.*".to_owned()];
        assert_eq!(
            configuration.validate(),
            Err(ConfigurationViolation::HistoryReleasesOutsideSelective)
        );
    }

    #[test]
    fn test_history_release_patterns_keep_their_form() {
        let oversized = "v".repeat(HISTORY_RELEASE_PATTERN_BYTES_MAX + 1);
        let longest = "v".repeat(HISTORY_RELEASE_PATTERN_BYTES_MAX);
        for (pattern, refused) in [
            ("", Some("the pattern is empty")),
            ("v1 .*", Some("whitespace or a control character")),
            ("v1\u{7}", Some("whitespace or a control character")),
            (oversized.as_str(), Some("longer than 256 bytes")),
            (longest.as_str(), None),
            ("tokio-*-alpha*", None),
        ] {
            let mut configuration = WorkspaceConfiguration::default();
            configuration.providers.history.strategy = HistoryStrategy::Selective;
            configuration.providers.history.releases = vec![pattern.to_owned()];
            let verdict = configuration.validate();
            match (&verdict, refused) {
                (
                    Err(ConfigurationViolation::HistoryReleasePatternInvalid { detail, .. }),
                    Some(rule),
                ) => assert!(
                    detail.contains(rule),
                    "pattern {pattern:?} answered {detail}"
                ),
                (Ok(()), None) => {}
                _ => panic!("pattern {pattern:?} answered {verdict:?}"),
            }
        }
        let mut configuration = WorkspaceConfiguration::default();
        configuration.providers.history.strategy = HistoryStrategy::Selective;
        configuration.providers.history.releases =
            vec!["v1.*".to_owned(); CONFIGURATION_PATTERNS_MAX + 1];
        assert!(matches!(
            configuration.validate(),
            Err(ConfigurationViolation::LimitOutOfRange {
                field: "providers.history.releases",
                ..
            })
        ));
    }

    #[test]
    fn test_history_cpu_share_lies_above_zero_up_to_one() {
        for (share, accepted) in [
            (0.0, false),
            (-0.25, false),
            (1.5, false),
            (f64::NAN, false),
            (f64::INFINITY, false),
            (0.01, true),
            (1.0, true),
        ] {
            let mut configuration = WorkspaceConfiguration::default();
            configuration.providers.history.cpu_share = share;
            let verdict = configuration.validate();
            assert_eq!(
                verdict.is_ok(),
                accepted,
                "share {share} answered {verdict:?}"
            );
        }
    }

    #[test]
    fn test_history_batch_bounds_are_enforced_at_their_edges() {
        let rows = [
            (
                0,
                HISTORY_BATCH_BYTES_DEFAULT,
                Some("providers.history.batch_commits"),
            ),
            (
                HISTORY_BATCH_COMMITS_MAX + 1,
                HISTORY_BATCH_BYTES_DEFAULT,
                Some("providers.history.batch_commits"),
            ),
            (
                1,
                HISTORY_BATCH_BYTES_MIN - 1,
                Some("providers.history.batch_size"),
            ),
            (
                1,
                HISTORY_BATCH_BYTES_MAX + 1,
                Some("providers.history.batch_size"),
            ),
            (1, HISTORY_BATCH_BYTES_MIN, None),
            (HISTORY_BATCH_COMMITS_MAX, HISTORY_BATCH_BYTES_MAX, None),
        ];
        for (commits, bytes, refused_field) in rows {
            let mut configuration = WorkspaceConfiguration::default();
            configuration.providers.history.batch_commits = commits;
            configuration.providers.history.batch_size = ByteSize::from_bytes(bytes);
            let field = match configuration.validate() {
                Err(ConfigurationViolation::LimitOutOfRange { field, .. }) => Some(field),
                Ok(()) => None,
                Err(other) => panic!("only a range violation is expected: {other:?}"),
            };
            assert_eq!(field, refused_field, "commits={commits} bytes={bytes}");
        }
    }

    #[test]
    fn test_history_schema_states_the_enforced_bounds_and_the_selective_rule() {
        let schema =
            serde_json::to_value(schemars::schema_for!(WorkspaceConfiguration)).expect("schema");
        let history = &schema["$defs"]["HistoryConfiguration"];
        let properties = &history["properties"];
        assert_eq!(
            properties["releases"]["maxItems"],
            json!(CONFIGURATION_PATTERNS_MAX)
        );
        assert_eq!(
            properties["batch_commits"]["maximum"],
            json!(HISTORY_BATCH_COMMITS_MAX)
        );
        assert_eq!(
            properties["batch_size"]["rift:range"],
            json!({"min": "1kb", "max": "1gb"})
        );
        assert_eq!(properties["cpu_share"]["maximum"], json!(1.0));
        let validator = jsonschema::validator_for(&schema).expect("the schema compiles");
        let selective_without_releases =
            json!({"providers": {"history": {"strategy": "selective"}}});
        let releases_without_selective = json!({"providers": {"history": {"releases": ["v1.*"]}}});
        let selective =
            json!({"providers": {"history": {"strategy": "selective", "releases": ["v1.*"]}}});
        assert!(!validator.is_valid(&selective_without_releases));
        assert!(!validator.is_valid(&releases_without_selective));
        assert!(validator.is_valid(&selective));
    }

    #[test]
    fn test_history_collection_bounds_match_schema_and_runtime() {
        type Setter = fn(&mut HistoryConfiguration, u64);
        let schema =
            serde_json::to_value(schemars::schema_for!(WorkspaceConfiguration)).expect("schema");
        let properties = &schema["$defs"]["HistoryConfiguration"]["properties"];
        for (key, field, default, maximum, set) in [
            (
                "tree_entries",
                "providers.history.tree_entries",
                HISTORY_TREE_ENTRIES_DEFAULT,
                HISTORY_TREE_ENTRIES_MAX,
                (|history, value| history.tree_entries = value) as Setter,
            ),
            (
                "release_tags",
                "providers.history.release_tags",
                HISTORY_RELEASE_TAGS_DEFAULT,
                HISTORY_RELEASE_TAGS_MAX,
                (|history, value| history.release_tags = value) as Setter,
            ),
            (
                "move_deletions",
                "providers.history.move_deletions",
                HISTORY_MOVE_DELETIONS_DEFAULT,
                HISTORY_MOVE_DELETIONS_MAX,
                (|history, value| history.move_deletions = value) as Setter,
            ),
        ] {
            assert_eq!(properties[key]["default"], json!(default));
            assert_eq!(properties[key]["minimum"], json!(1));
            assert_eq!(properties[key]["maximum"], json!(maximum));
            for value in [1, maximum] {
                let mut configuration = WorkspaceConfiguration::default();
                set(&mut configuration.providers.history, value);
                assert_eq!(configuration.validate(), Ok(()));
            }
            for value in [0, maximum + 1] {
                let mut configuration = WorkspaceConfiguration::default();
                set(&mut configuration.providers.history, value);
                assert_eq!(
                    configuration.validate(),
                    Err(ConfigurationViolation::LimitOutOfRange {
                        field,
                        value,
                        min: 1,
                        max: maximum
                    })
                );
            }
        }
    }

    #[test]
    fn test_history_depth_bound_is_enforced() {
        let mut configuration = WorkspaceConfiguration::default();
        configuration.providers.history.max_revisions = 0;
        assert!(matches!(
            configuration.validate(),
            Err(ConfigurationViolation::LimitOutOfRange {
                field: "providers.history.max_revisions",
                ..
            })
        ));
    }

    /// The verdict `[search.vector.embedding]` reaches on one model value
    /// under one declared kind.
    fn embedding_model_verdict(
        embedding: EmbeddingConfiguration,
    ) -> Result<(), ConfigurationViolation> {
        let mut configuration = WorkspaceConfiguration::default();
        configuration.search.vector.embedding = embedding;
        configuration.validate()
    }

    /// One `hf` embedding naming `model`, every other key defaulted.
    fn hf_embedding(model: &str) -> EmbeddingConfiguration {
        EmbeddingConfiguration::Hf {
            model: model.to_owned(),
            download_timeout: Duration::from_millis(EMBEDDING_DOWNLOAD_TIMEOUT_MS_DEFAULT),
            download_attempts: EMBEDDING_DOWNLOAD_ATTEMPTS_DEFAULT,
            batch_inputs: EMBEDDING_BATCH_INPUTS_DEFAULT,
            max_tokens: EMBEDDING_MAX_TOKENS_DEFAULT,
        }
    }

    /// One `directory` embedding naming `model`, every other key defaulted.
    fn directory_embedding(model: &str) -> EmbeddingConfiguration {
        EmbeddingConfiguration::Directory {
            model: model.to_owned(),
            batch_inputs: EMBEDDING_BATCH_INPUTS_DEFAULT,
            max_tokens: EMBEDDING_MAX_TOKENS_DEFAULT,
        }
    }

    /// One `openai_compatible` embedding carrying every default.
    fn openai_embedding() -> EmbeddingConfiguration {
        EmbeddingConfiguration::OpenaiCompatible {
            endpoint: EMBEDDING_ENDPOINT_DEFAULT.to_owned(),
            model: REMOTE_EMBEDDING_MODEL_DEFAULT.to_owned(),
            revision: EMBEDDING_REVISION_DEFAULT.to_owned(),
            dimensions: EMBEDDING_DIMENSIONS_DEFAULT,
            api_key_env: EMBEDDING_API_KEY_ENV_DEFAULT.to_owned(),
            request_timeout: Duration::from_millis(EMBEDDING_REQUEST_TIMEOUT_MS_DEFAULT),
            attempts: EMBEDDING_ATTEMPTS_DEFAULT,
            batch_inputs: REMOTE_EMBEDDING_BATCH_INPUTS_DEFAULT,
            max_in_flight: EMBEDDING_MAX_IN_FLIGHT_DEFAULT,
        }
    }

    /// The refusal every rejected model value must draw.
    fn embedding_model_refusal(model: &str) -> Result<(), ConfigurationViolation> {
        Err(ConfigurationViolation::EmbeddingModelInvalid {
            field: "search.vector.embedding.model",
            value: model.to_owned(),
        })
    }

    #[test]
    fn test_hf_model_names_a_repository_and_an_optional_revision() {
        for accepted in [
            "models/bge-small",
            "BAAI/bge-small-en-v1.5",
            "BAAI/bge-small-en-v1.5@a5beb1e",
        ] {
            assert_eq!(
                embedding_model_verdict(hf_embedding(accepted)),
                Ok(()),
                "{accepted} must be accepted"
            );
        }
        for refused in [
            "",
            "/bge-small",
            "BAAI/",
            "BAAI/bge-small@",
            "BAAI/bge-small@a5beb1e@2c9f4d1",
            "BAAI/bge-small@a5beb1e/weights",
            "bge-small",
            "BAAI/bge-small/weights",
            "./bge-small",
            "BAAI/..",
            "spaced out",
        ] {
            assert_eq!(
                embedding_model_verdict(hf_embedding(refused)),
                embedding_model_refusal(refused),
                "{refused:?} must be refused"
            );
        }
    }

    #[test]
    fn test_directory_model_names_a_workspace_relative_directory() {
        assert_eq!(
            embedding_model_verdict(directory_embedding("vendor/bge-small")),
            Ok(())
        );
        for refused in [
            "",
            "/vendor/bge-small",
            "vendor\\bge-small",
            "vendor/../bge-small",
        ] {
            assert_eq!(
                embedding_model_verdict(directory_embedding(refused)),
                embedding_model_refusal(refused),
                "{refused:?} must be refused"
            );
        }
    }

    #[test]
    fn test_embedding_model_byte_bound_holds_under_every_kind() {
        let bound = EMBEDDING_MODEL_BYTES_MAX;
        let cases = [
            hf_embedding(&format!("{}/{}", "a".repeat(63), "b".repeat(64))),
            directory_embedding(&"a".repeat(bound)),
        ];
        for accepted in cases {
            let model = embedding_model(&accepted);
            assert_eq!(model.len(), bound, "the case must sit on the bound");
            let refused = format!("{model}a");
            assert_eq!(
                embedding_model_verdict(accepted.clone()),
                Ok(()),
                "{bound} bytes must be accepted"
            );
            assert_eq!(
                embedding_model_verdict(with_model(accepted, &refused)),
                embedding_model_refusal(&refused),
                "one byte past the bound must be refused"
            );
        }
    }

    /// The model value one embedding names.
    fn embedding_model(embedding: &EmbeddingConfiguration) -> String {
        match embedding {
            EmbeddingConfiguration::Hf { model, .. }
            | EmbeddingConfiguration::Directory { model, .. }
            | EmbeddingConfiguration::OpenaiCompatible { model, .. } => model.clone(),
        }
    }

    /// The same embedding, naming `replacement` as its model.
    fn with_model(embedding: EmbeddingConfiguration, replacement: &str) -> EmbeddingConfiguration {
        match embedding {
            EmbeddingConfiguration::Hf {
                download_timeout,
                download_attempts,
                batch_inputs,
                max_tokens,
                ..
            } => EmbeddingConfiguration::Hf {
                model: replacement.to_owned(),
                download_timeout,
                download_attempts,
                batch_inputs,
                max_tokens,
            },
            EmbeddingConfiguration::Directory {
                batch_inputs,
                max_tokens,
                ..
            } => EmbeddingConfiguration::Directory {
                model: replacement.to_owned(),
                batch_inputs,
                max_tokens,
            },
            EmbeddingConfiguration::OpenaiCompatible {
                endpoint,
                revision,
                dimensions,
                api_key_env,
                request_timeout,
                attempts,
                batch_inputs,
                max_in_flight,
                ..
            } => EmbeddingConfiguration::OpenaiCompatible {
                endpoint,
                model: replacement.to_owned(),
                revision,
                dimensions,
                api_key_env,
                request_timeout,
                attempts,
                batch_inputs,
                max_in_flight,
            },
        }
    }

    #[test]
    fn test_every_embedding_kind_parses_under_its_tag() {
        let cases = [
            (
                json!({ "kind": "hf", "model": "BAAI/bge-small-en-v1.5" }),
                hf_embedding("BAAI/bge-small-en-v1.5"),
            ),
            (
                json!({ "kind": "directory", "model": ".rift/models/potion" }),
                directory_embedding(".rift/models/potion"),
            ),
            (json!({ "kind": "openai_compatible" }), openai_embedding()),
        ];
        for (wire, declared) in cases {
            let configuration: WorkspaceConfiguration = serde_json::from_value(json!({
                "search": { "vector": { "embedding": wire } }
            }))
            .expect("a declared embedding kind must parse");
            assert_eq!(configuration.search.vector.embedding, declared);
            assert_eq!(configuration.validate(), Ok(()));
        }
    }

    #[test]
    fn test_an_embedding_kind_outside_the_declared_set_is_refused() {
        let error = serde_json::from_value::<WorkspaceConfiguration>(json!({
            "search": { "vector": { "embedding": { "kind": "hub" } } }
        }))
        .expect_err("a kind outside the declared set must be refused");
        assert!(
            error.to_string().contains("unknown variant"),
            "the refusal must name the unknown variant: {error}"
        );
    }

    #[test]
    fn test_an_embedding_key_belonging_to_another_kind_is_refused() {
        let error = serde_json::from_value::<WorkspaceConfiguration>(json!({
            "search": {
                "vector": {
                    "embedding": { "kind": "directory", "download_attempts": 2 }
                }
            }
        }))
        .expect_err("a key from another kind must be refused");
        assert!(
            error.to_string().contains("unknown field"),
            "the refusal must name the unknown field: {error}"
        );
    }

    #[test]
    fn test_the_openai_endpoint_accepts_https_and_loopback_http_alone() {
        for accepted in [
            "https://api.openai.com/v1",
            "https://embeddings.example.com:8443/v1",
            "http://localhost:8080/v1",
            "http://127.0.0.1:8080/v1",
            "http://[::1]:8080/v1",
        ] {
            assert_eq!(
                embedding_model_verdict(with_endpoint(accepted)),
                Ok(()),
                "{accepted} must be accepted"
            );
        }
        for refused in [
            "",
            "api.openai.com/v1",
            "ftp://api.openai.com/v1",
            "http://api.openai.com/v1",
            "http://localhost.example.com/v1",
            "https:///v1",
        ] {
            assert_eq!(
                embedding_model_verdict(with_endpoint(refused)),
                Err(ConfigurationViolation::EmbeddingEndpointInvalid {
                    field: "search.vector.embedding.endpoint",
                    value: refused.to_owned(),
                }),
                "{refused:?} must be refused"
            );
        }
        let overlong = format!(
            "https://example.com/{}",
            "a".repeat(EMBEDDING_ENDPOINT_BYTES_MAX)
        );
        assert!(matches!(
            embedding_model_verdict(with_endpoint(&overlong)),
            Err(ConfigurationViolation::EmbeddingEndpointInvalid { .. })
        ));
    }

    #[test]
    fn test_a_refused_endpoint_names_the_host_without_the_credential_it_carried() {
        // The refusal rides a `configuration_invalid` wire error and the server
        // records it, so the value it names must not carry the credential the
        // check exists to refuse. An operator still reads the host and the path.
        for (refused, expected) in [
            (
                "https://token@api.openai.com/v1",
                "https://[redacted]@api.openai.com/v1",
            ),
            (
                "https://user:secret@api.openai.com/v1",
                "https://[redacted]@api.openai.com/v1",
            ),
            (
                "http://user:secret@localhost:8080/v1?model=small",
                "http://[redacted]@localhost:8080/v1?model=small",
            ),
            (
                "https://first@second@api.openai.com/v1",
                "https://[redacted]@api.openai.com/v1",
            ),
        ] {
            let verdict = embedding_model_verdict(with_endpoint(refused));
            assert_eq!(
                verdict,
                Err(ConfigurationViolation::EmbeddingEndpointInvalid {
                    field: "search.vector.embedding.endpoint",
                    value: expected.to_owned(),
                }),
                "{refused:?} must be refused without its credential"
            );
            let rendered = format!(
                "{:?}",
                verdict.expect_err("the endpoint is refused").evidence()
            );
            assert!(
                !rendered.contains("secret") && !rendered.contains("token"),
                "no evidence the refusal carries may hold the credential: {rendered}"
            );
        }
    }

    /// One `openai_compatible` embedding naming `endpoint`, every other key
    /// defaulted.
    fn with_endpoint(endpoint: &str) -> EmbeddingConfiguration {
        match openai_embedding() {
            EmbeddingConfiguration::OpenaiCompatible {
                model,
                revision,
                dimensions,
                api_key_env,
                request_timeout,
                attempts,
                batch_inputs,
                max_in_flight,
                ..
            } => EmbeddingConfiguration::OpenaiCompatible {
                endpoint: endpoint.to_owned(),
                model,
                revision,
                dimensions,
                api_key_env,
                request_timeout,
                attempts,
                batch_inputs,
                max_in_flight,
            },
            other => other,
        }
    }

    #[test]
    fn test_authority_host_drops_the_port_and_unwraps_a_bracketed_literal() {
        let cases = [
            ("example.com", "example.com"),
            ("example.com:8443", "example.com"),
            ("[::1]", "::1"),
            ("[::1]:8080", "::1"),
            ("", ""),
        ];
        for (authority, expected) in cases {
            assert_eq!(
                super::authority_host(authority),
                expected,
                "{authority:?} names {expected:?}"
            );
        }
    }

    #[test]
    fn test_the_openai_identifier_keys_refuse_empty_and_overlong_values() {
        let overlong = "a".repeat(EMBEDDING_IDENTIFIER_BYTES_MAX + 1);
        let cases: [EmbeddingTextCase; 2] = [
            ("search.vector.embedding.revision", |embedding, value| {
                if let EmbeddingConfiguration::OpenaiCompatible { revision, .. } = embedding {
                    *revision = value;
                }
            }),
            ("search.vector.embedding.api_key_env", |embedding, value| {
                if let EmbeddingConfiguration::OpenaiCompatible { api_key_env, .. } = embedding {
                    *api_key_env = value;
                }
            }),
        ];
        for (field, apply) in cases {
            for value in [String::new(), overlong.clone()] {
                let mut embedding = openai_embedding();
                apply(&mut embedding, value.clone());
                assert_eq!(
                    embedding_model_verdict(embedding),
                    Err(ConfigurationViolation::EmbeddingIdentifierInvalid {
                        field,
                        value: value.clone(),
                    }),
                    "{field} must refuse {value:?}"
                );
            }
        }
    }

    #[test]
    fn test_search_weights_must_hold_one_positive_share() {
        let mut configuration = WorkspaceConfiguration::default();
        assert_eq!(
            configuration.validate(),
            Ok(()),
            "the defaults must be accepted"
        );
        let ranking = &mut configuration.search.ranking;
        ranking.identifier_weight = 0.5;
        ranking.lexical_weight = 0.5;
        ranking.vector_weight = 0.5;
        assert_eq!(
            configuration.validate(),
            Ok(()),
            "weights need not sum to 1"
        );
        let ranking = &mut configuration.search.ranking;
        ranking.identifier_weight = 0.0;
        ranking.lexical_weight = 0.0;
        ranking.vector_weight = 0.0;
        assert_eq!(
            configuration.validate(),
            Err(ConfigurationViolation::SearchWeightsInvalid {
                identifier: 0.0,
                lexical: 0.0,
                vector: 0.0,
            })
        );
        let ranking = &mut configuration.search.ranking;
        ranking.identifier_weight = -0.1;
        ranking.lexical_weight = 1.1;
        ranking.vector_weight = 0.5;
        assert!(matches!(
            configuration.validate(),
            Err(ConfigurationViolation::SearchWeightsInvalid { .. })
        ));
        let ranking = &mut configuration.search.ranking;
        ranking.identifier_weight = f64::NAN;
        ranking.lexical_weight = f64::NAN;
        ranking.vector_weight = f64::NAN;
        assert!(matches!(
            configuration.validate(),
            Err(ConfigurationViolation::SearchWeightsInvalid { .. })
        ));
    }

    /// One key of `[search.vector]` or `[search.vector.embedding]`, and one
    /// way to push it out of range.
    type VectorBoundCase = (&'static str, fn(&mut VectorSearchConfiguration));

    /// One key of `[search.vector.embedding]`, and one way to push it out of
    /// range.
    type EmbeddingBoundCase = (&'static str, fn(&mut EmbeddingConfiguration));

    /// One text key of `[search.vector.embedding]`, and the value to set it
    /// to.
    type EmbeddingTextCase = (&'static str, fn(&mut EmbeddingConfiguration, String));

    /// Whether a configured weight is the expected share. Weights round-trip
    /// through TOML and JSON as written, so the two differ only by the error
    /// one decimal literal carries.
    fn is_weight(configured: f64, expected: f64) -> bool {
        (configured - expected).abs() < f64::EPSILON
    }

    #[test]
    fn test_vector_numeric_bounds_are_enforced() {
        let cases: [VectorBoundCase; 7] = [
            ("search.vector.candidates", |vector| {
                vector.candidates = VECTOR_CANDIDATES_MAX + 1;
            }),
            ("search.vector.candidates_per_file", |vector| {
                vector.candidates_per_file = VECTOR_CANDIDATES_PER_FILE_MAX + 1;
            }),
            ("search.vector.max_vectors", |vector| {
                vector.max_vectors = VECTOR_MAX_VECTORS_MIN - 1;
            }),
            ("search.vector.embedding.download_timeout", |vector| {
                if let EmbeddingConfiguration::Hf {
                    download_timeout, ..
                } = &mut vector.embedding
                {
                    *download_timeout =
                        Duration::from_millis(EMBEDDING_DOWNLOAD_TIMEOUT_MS_MAX + 1);
                }
            }),
            ("search.vector.embedding.download_attempts", |vector| {
                if let EmbeddingConfiguration::Hf {
                    download_attempts, ..
                } = &mut vector.embedding
                {
                    *download_attempts = EMBEDDING_DOWNLOAD_ATTEMPTS_MAX + 1;
                }
            }),
            ("search.vector.embedding.batch_inputs", |vector| {
                if let EmbeddingConfiguration::Hf { batch_inputs, .. } = &mut vector.embedding {
                    *batch_inputs = EMBEDDING_BATCH_INPUTS_MAX + 1;
                }
            }),
            ("search.vector.embedding.max_tokens", |vector| {
                if let EmbeddingConfiguration::Hf { max_tokens, .. } = &mut vector.embedding {
                    *max_tokens = EMBEDDING_MAX_TOKENS_MIN - 1;
                }
            }),
        ];
        for (field, apply) in cases {
            let mut configuration = WorkspaceConfiguration::default();
            apply(&mut configuration.search.vector);
            let violation = configuration
                .validate()
                .expect_err("the bound must refuse the value");
            assert!(
                matches!(
                    violation,
                    ConfigurationViolation::LimitOutOfRange { field: reported, .. }
                        if reported == field
                ),
                "expected {field} to be reported, got {violation:?}"
            );
        }
    }

    #[test]
    fn test_openai_numeric_bounds_are_enforced() {
        let cases: [EmbeddingBoundCase; 5] = [
            ("search.vector.embedding.dimensions", |embedding| {
                if let EmbeddingConfiguration::OpenaiCompatible { dimensions, .. } = embedding {
                    *dimensions = EMBEDDING_DIMENSIONS_MAX + 1;
                }
            }),
            ("search.vector.embedding.request_timeout", |embedding| {
                if let EmbeddingConfiguration::OpenaiCompatible {
                    request_timeout, ..
                } = embedding
                {
                    *request_timeout = Duration::from_millis(EMBEDDING_REQUEST_TIMEOUT_MS_MIN - 1);
                }
            }),
            ("search.vector.embedding.attempts", |embedding| {
                if let EmbeddingConfiguration::OpenaiCompatible { attempts, .. } = embedding {
                    *attempts = EMBEDDING_ATTEMPTS_MAX + 1;
                }
            }),
            ("search.vector.embedding.batch_inputs", |embedding| {
                if let EmbeddingConfiguration::OpenaiCompatible { batch_inputs, .. } = embedding {
                    *batch_inputs = REMOTE_EMBEDDING_BATCH_INPUTS_MAX + 1;
                }
            }),
            ("search.vector.embedding.max_in_flight", |embedding| {
                if let EmbeddingConfiguration::OpenaiCompatible { max_in_flight, .. } = embedding {
                    *max_in_flight = EMBEDDING_MAX_IN_FLIGHT_MAX + 1;
                }
            }),
        ];
        for (field, apply) in cases {
            let mut embedding = openai_embedding();
            apply(&mut embedding);
            let violation =
                embedding_model_verdict(embedding).expect_err("the bound must refuse the value");
            assert!(
                matches!(
                    violation,
                    ConfigurationViolation::LimitOutOfRange { field: reported, .. }
                        if reported == field
                ),
                "expected {field} to be reported, got {violation:?}"
            );
        }
    }

    #[test]
    fn test_disabled_vector_search_still_validates_its_own_keys() {
        let mut configuration = WorkspaceConfiguration::default();
        configuration.search.vector.disabled = true;
        assert_eq!(configuration.validate(), Ok(()));
        configuration.search.vector.candidates = VECTOR_CANDIDATES_MAX + 1;
        assert!(matches!(
            configuration.validate(),
            Err(ConfigurationViolation::LimitOutOfRange { .. })
        ));
    }

    #[test]
    fn test_vector_candidates_per_file_parses_and_keeps_its_default() {
        let configured: WorkspaceConfiguration = serde_json::from_value(json!({
            "search": { "vector": { "candidates_per_file": 8 } }
        }))
        .expect("the key must parse");
        assert_eq!(configured.search.vector.candidates_per_file, 8);
        assert_eq!(
            configured.search.vector.candidates,
            VECTOR_CANDIDATES_DEFAULT
        );
        assert_eq!(configured.validate(), Ok(()));
        let omitted: WorkspaceConfiguration = serde_json::from_value(json!({
            "search": { "vector": { "candidates": 100 } }
        }))
        .expect("an omitted key must keep its default");
        assert_eq!(
            omitted.search.vector.candidates_per_file,
            VECTOR_CANDIDATES_PER_FILE_DEFAULT
        );
    }

    #[test]
    fn test_vector_candidates_per_file_bounds_are_enforced() {
        let mut configuration = WorkspaceConfiguration::default();
        for accepted in [
            VECTOR_CANDIDATES_PER_FILE_MIN,
            VECTOR_CANDIDATES_PER_FILE_MAX,
        ] {
            configuration.search.vector.candidates_per_file = accepted;
            assert_eq!(configuration.validate(), Ok(()), "{accepted} is in range");
        }
        for refused in [
            VECTOR_CANDIDATES_PER_FILE_MIN - 1,
            VECTOR_CANDIDATES_PER_FILE_MAX + 1,
        ] {
            configuration.search.vector.candidates_per_file = refused;
            assert!(
                matches!(
                    configuration.validate(),
                    Err(ConfigurationViolation::LimitOutOfRange {
                        field: "search.vector.candidates_per_file",
                        ..
                    })
                ),
                "candidates_per_file {refused} must be refused"
            );
        }
    }

    #[test]
    fn test_search_fusion_k_bounds_are_enforced() {
        let mut configuration = WorkspaceConfiguration::default();
        for accepted in [SEARCH_FUSION_K_MIN, SEARCH_FUSION_K_MAX] {
            configuration.search.ranking.fusion_k = accepted;
            assert_eq!(configuration.validate(), Ok(()), "{accepted} is in range");
        }
        for refused in [SEARCH_FUSION_K_MIN - 1, SEARCH_FUSION_K_MAX + 1] {
            configuration.search.ranking.fusion_k = refused;
            assert!(
                matches!(
                    configuration.validate(),
                    Err(ConfigurationViolation::LimitOutOfRange {
                        field: "search.ranking.fusion_k",
                        ..
                    })
                ),
                "{refused} must be refused"
            );
        }
    }

    #[test]
    fn test_search_pool_slots_bounds_are_enforced() {
        let mut configuration = WorkspaceConfiguration::default();
        for slots in [SEARCH_POOL_SLOTS_MIN - 1, SEARCH_POOL_SLOTS_MAX + 1] {
            configuration.search.pool_slots = slots;
            assert!(
                matches!(
                    configuration.validate(),
                    Err(ConfigurationViolation::LimitOutOfRange {
                        field: "search.pool_slots",
                        ..
                    })
                ),
                "pool_slots {slots} must be refused"
            );
        }
        for slots in [SEARCH_POOL_SLOTS_MIN, SEARCH_POOL_SLOTS_MAX] {
            configuration.search.pool_slots = slots;
            assert_eq!(configuration.validate(), Ok(()));
        }
    }

    #[test]
    fn test_search_busy_timeout_bounds_are_enforced() {
        let mut configuration = WorkspaceConfiguration::default();
        for timeout_ms in [
            SEARCH_BUSY_TIMEOUT_MS_MIN - 1,
            SEARCH_BUSY_TIMEOUT_MS_MAX + 1,
        ] {
            configuration.search.busy_timeout = Duration::from_millis(timeout_ms);
            assert!(
                matches!(
                    configuration.validate(),
                    Err(ConfigurationViolation::LimitOutOfRange {
                        field: "search.busy_timeout",
                        ..
                    })
                ),
                "busy_timeout {timeout_ms}ms must be refused"
            );
        }
        for timeout_ms in [SEARCH_BUSY_TIMEOUT_MS_MIN, SEARCH_BUSY_TIMEOUT_MS_MAX] {
            configuration.search.busy_timeout = Duration::from_millis(timeout_ms);
            assert_eq!(configuration.validate(), Ok(()));
        }
    }

    #[test]
    fn test_search_lexical_units_max_bounds_are_enforced() {
        let mut configuration = WorkspaceConfiguration::default();
        for units_max in [LEXICAL_UNITS_MAX_MIN - 1, LEXICAL_UNITS_MAX_MAX + 1] {
            configuration.search.lexical.units_max = units_max;
            assert!(
                matches!(
                    configuration.validate(),
                    Err(ConfigurationViolation::LimitOutOfRange {
                        field: "search.lexical.units_max",
                        ..
                    })
                ),
                "units_max {units_max} must be refused"
            );
        }
        for units_max in [LEXICAL_UNITS_MAX_MIN, LEXICAL_UNITS_MAX_MAX] {
            configuration.search.lexical.units_max = units_max;
            assert_eq!(configuration.validate(), Ok(()));
        }
    }

    #[test]
    fn test_search_lexical_transaction_bounds_are_enforced() {
        let mut configuration = WorkspaceConfiguration::default();
        for units in [
            LEXICAL_TRANSACTION_UNITS_MIN - 1,
            LEXICAL_TRANSACTION_UNITS_MAX + 1,
        ] {
            configuration.search.lexical.transaction_units = units;
            assert!(
                matches!(
                    configuration.validate(),
                    Err(ConfigurationViolation::LimitOutOfRange {
                        field: "search.lexical.transaction_units",
                        ..
                    })
                ),
                "transaction_units {units} must be refused"
            );
        }
        configuration.search.lexical.transaction_units = LEXICAL_TRANSACTION_UNITS_DEFAULT;
        for bytes in [
            LEXICAL_TRANSACTION_BYTES_MIN - 1,
            LEXICAL_TRANSACTION_BYTES_MAX + 1,
        ] {
            configuration.search.lexical.transaction_size = ByteSize::from_bytes(bytes);
            assert!(
                matches!(
                    configuration.validate(),
                    Err(ConfigurationViolation::LimitOutOfRange {
                        field: "search.lexical.transaction_size",
                        ..
                    })
                ),
                "transaction_size {bytes} must be refused"
            );
        }
        for (units, bytes) in [
            (LEXICAL_TRANSACTION_UNITS_MIN, LEXICAL_TRANSACTION_BYTES_MIN),
            (LEXICAL_TRANSACTION_UNITS_MAX, LEXICAL_TRANSACTION_BYTES_MAX),
        ] {
            configuration.search.lexical.transaction_units = units;
            configuration.search.lexical.transaction_size = ByteSize::from_bytes(bytes);
            assert_eq!(configuration.validate(), Ok(()));
        }
    }

    /// Sets one `[search]` pattern key to a value in its base unit.
    type PatternSetter = fn(&mut SearchConfiguration, u64);

    #[test]
    fn test_search_pattern_bounds_refuse_past_their_ranges_naming_the_key() {
        let cases: [(&str, PatternSetter, [u64; 2]); 4] = [
            (
                "search.pattern_compiled_size",
                |search, value| search.pattern_compiled_size = ByteSize::from_bytes(value),
                [
                    SEARCH_PATTERN_COMPILED_BYTES_MIN,
                    SEARCH_PATTERN_COMPILED_BYTES_MAX,
                ],
            ),
            (
                "search.pattern_candidate_rows",
                |search, value| search.pattern_candidate_rows = value,
                [
                    SEARCH_PATTERN_CANDIDATE_ROWS_MIN,
                    SEARCH_PATTERN_CANDIDATE_ROWS_MAX,
                ],
            ),
            (
                "search.pattern_verified_size",
                |search, value| search.pattern_verified_size = ByteSize::from_bytes(value),
                [
                    SEARCH_PATTERN_VERIFIED_BYTES_MIN,
                    SEARCH_PATTERN_VERIFIED_BYTES_MAX,
                ],
            ),
            (
                "search.pattern_matches_per_file",
                |search, value| search.pattern_matches_per_file = value,
                [
                    SEARCH_PATTERN_MATCHES_PER_FILE_MIN,
                    SEARCH_PATTERN_MATCHES_PER_FILE_MAX,
                ],
            ),
        ];
        for (field, set, [min, max]) in cases {
            for accepted in [min, max] {
                let mut configuration = WorkspaceConfiguration::default();
                set(&mut configuration.search, accepted);
                assert_eq!(configuration.validate(), Ok(()), "{field} {accepted}");
            }
            for refused in [min - 1, max + 1] {
                let mut configuration = WorkspaceConfiguration::default();
                set(&mut configuration.search, refused);
                assert!(
                    matches!(
                        configuration.validate(),
                        Err(ConfigurationViolation::LimitOutOfRange { field: named, .. })
                            if named == field
                    ),
                    "{field} {refused} must be refused naming the key"
                );
            }
        }
    }

    #[test]
    fn test_symbol_alternatives_defaults_ranges_and_refusals() {
        let defaults = SearchConfiguration::default();
        assert_eq!(defaults.symbol_alternatives_work, 16_777_216);
        assert_eq!(defaults.symbol_alternatives_lowercase_work, 12);
        let schema =
            serde_json::to_value(schemars::schema_for!(WorkspaceConfiguration)).expect("schema");
        let table = &schema["$defs"]["SearchConfiguration"]["properties"];
        let cases: [(&str, PatternSetter, u64, u64); 2] = [
            (
                "symbol_alternatives_work",
                |search, value| search.symbol_alternatives_work = value,
                SEARCH_SYMBOL_ALTERNATIVES_WORK_MIN,
                SEARCH_SYMBOL_ALTERNATIVES_WORK_MAX,
            ),
            (
                "symbol_alternatives_lowercase_work",
                |search, value| search.symbol_alternatives_lowercase_work = value,
                SEARCH_SYMBOL_ALTERNATIVES_LOWERCASE_WORK_MIN,
                SEARCH_SYMBOL_ALTERNATIVES_LOWERCASE_WORK_MAX,
            ),
        ];
        for (key, set, min, max) in cases {
            assert_eq!(table[key]["minimum"], json!(min));
            assert_eq!(table[key]["maximum"], json!(max));
            for accepted in [min, max] {
                let mut configuration = WorkspaceConfiguration::default();
                set(&mut configuration.search, accepted);
                assert_eq!(configuration.validate(), Ok(()));
            }
            for refused in [0, min - 1, max + 1, u64::MAX] {
                let mut configuration = WorkspaceConfiguration::default();
                set(&mut configuration.search, refused);
                assert!(
                    matches!(configuration.validate(), Err(ConfigurationViolation::LimitOutOfRange {field, value, min: floor, max: ceiling})
                    if field == format!("search.{key}") && value == refused && floor == min && ceiling == max)
                );
            }
        }
    }

    #[test]
    fn test_search_pattern_bounds_default_and_advertise_their_ranges() {
        let search = SearchConfiguration::default();
        assert_eq!(search.pattern_compiled_size, ByteSize::from_bytes(1 << 20));
        assert_eq!(search.pattern_candidate_rows, 10_000);
        assert_eq!(
            search.pattern_verified_size,
            ByteSize::from_bytes(128 << 20)
        );
        assert_eq!(search.pattern_matches_per_file, 1_000);
        let schema =
            serde_json::to_value(schemars::schema_for!(WorkspaceConfiguration)).expect("schema");
        let table = &schema["$defs"]["SearchConfiguration"]["properties"];
        assert_eq!(
            table["pattern_compiled_size"]["rift:range"],
            json!({
                "min": ByteSize::from_bytes(SEARCH_PATTERN_COMPILED_BYTES_MIN),
                "max": ByteSize::from_bytes(SEARCH_PATTERN_COMPILED_BYTES_MAX),
            })
        );
        assert_eq!(
            table["pattern_verified_size"]["rift:range"],
            json!({
                "min": ByteSize::from_bytes(SEARCH_PATTERN_VERIFIED_BYTES_MIN),
                "max": ByteSize::from_bytes(SEARCH_PATTERN_VERIFIED_BYTES_MAX),
            })
        );
        for (key, min, max) in [
            (
                "pattern_candidate_rows",
                SEARCH_PATTERN_CANDIDATE_ROWS_MIN,
                SEARCH_PATTERN_CANDIDATE_ROWS_MAX,
            ),
            (
                "pattern_matches_per_file",
                SEARCH_PATTERN_MATCHES_PER_FILE_MIN,
                SEARCH_PATTERN_MATCHES_PER_FILE_MAX,
            ),
        ] {
            assert_eq!(table[key]["minimum"], json!(min), "{key}");
            assert_eq!(table[key]["maximum"], json!(max), "{key}");
        }
        let written = json!({ "search": {
            "pattern_compiled_size": "2mb",
            "pattern_candidate_rows": 500,
            "pattern_verified_size": "1gb",
            "pattern_matches_per_file": 20,
        } });
        let configuration: WorkspaceConfiguration =
            serde_json::from_value(written).expect("the pattern keys deserialize");
        assert_eq!(
            configuration.search.pattern_compiled_size,
            ByteSize::from_bytes(2 << 20)
        );
        assert_eq!(configuration.search.pattern_candidate_rows, 500);
        assert_eq!(
            configuration.search.pattern_verified_size,
            ByteSize::from_bytes(1 << 30)
        );
        assert_eq!(configuration.search.pattern_matches_per_file, 20);
    }

    #[test]
    fn test_symbol_alternatives_accepts_configured_work_and_lowercase_weight() {
        let written = json!({"search": {
            "symbol_alternatives_work": 140,
            "symbol_alternatives_lowercase_work": 24,
        }});
        let configuration: WorkspaceConfiguration =
            serde_json::from_value(written).expect("symbol alternatives keys deserialize");
        configuration.validate().expect("configured work accepted");
        let written = serde_json::to_value(configuration).expect("configuration serializes");
        assert_eq!(written["search"]["symbol_alternatives_work"], json!(140));
        assert_eq!(
            written["search"]["symbol_alternatives_lowercase_work"],
            json!(24)
        );
    }

    #[test]
    fn test_search_text_large_files_defaults_to_split_and_reads_skip() {
        assert_eq!(
            TextSearchConfiguration::default().large_files,
            LargeFileStrategy::Split
        );
        let written = json!({ "search": { "text": { "large_files": "skip" } } });
        let configuration: WorkspaceConfiguration =
            serde_json::from_value(written).expect("the strategy deserializes");
        assert_eq!(
            configuration.search.text.large_files,
            LargeFileStrategy::Skip
        );
        let refused = serde_json::from_value::<WorkspaceConfiguration>(
            json!({ "search": { "text": { "large_files": "drop" } } }),
        );
        assert!(
            refused.is_err(),
            "an unknown strategy is refused: {refused:?}"
        );
        let schema =
            serde_json::to_value(schemars::schema_for!(WorkspaceConfiguration)).expect("schema");
        assert_eq!(
            schema["$defs"]["TextSearchConfiguration"]["properties"]["large_files"]["default"],
            json!("split")
        );
    }

    #[test]
    fn test_search_default_scope_defaults_to_local_and_reads_each_accepted_scope() {
        assert_eq!(
            SearchConfiguration::default().default_scope,
            SearchScope::Local
        );
        let unset: WorkspaceConfiguration =
            serde_json::from_value(json!({ "search": {} })).expect("an empty table deserializes");
        assert_eq!(unset.search.default_scope, SearchScope::Local);
        let spelled = [
            ("local", SearchScope::Local),
            ("global", SearchScope::Global),
            ("all", SearchScope::All),
        ];
        assert_eq!(
            spelled.clone().map(|(_, scope)| scope),
            SEARCH_DEFAULT_SCOPES
        );
        for (spelling, scope) in spelled {
            let written = json!({ "search": { "default_scope": spelling } });
            let configuration: WorkspaceConfiguration =
                serde_json::from_value(written.clone()).expect("the scope deserializes");
            assert_eq!(configuration.search.default_scope, scope, "{spelling}");
            assert_eq!(configuration.validate(), Ok(()), "{spelling}");
            let rendered = serde_json::to_value(&configuration).expect("the table serializes");
            assert_eq!(rendered["search"]["default_scope"], json!(spelling));
        }
    }

    #[test]
    fn test_search_default_scope_refuses_a_project_or_profile_scope() {
        for spelling in ["local@docs", "local:docs", "local@docs:site"] {
            let configuration: WorkspaceConfiguration =
                serde_json::from_value(json!({ "search": { "default_scope": spelling } }))
                    .expect("a project or profile scope deserializes");
            let violation = configuration
                .validate()
                .expect_err("a default scope selecting one project or profile is refused");
            assert_eq!(
                violation,
                ConfigurationViolation::SearchDefaultScopeInvalid {
                    scope: configuration.search.default_scope.clone(),
                },
                "{spelling}"
            );
            assert_eq!(
                violation.evidence(),
                [
                    ("field", "search.default_scope".to_owned()),
                    ("scope", spelling.to_owned()),
                ]
            );
            let error = configuration_violation_error(&violation);
            let message = error.message();
            for accepted in SEARCH_DEFAULT_SCOPES {
                let accepted = serde_json::to_value(accepted).expect("the scope serializes");
                let accepted = accepted.as_str().expect("a scope is a string");
                assert!(
                    message.contains(&format!("`{accepted}`")),
                    "the message must name {accepted}: {message}"
                );
            }
            assert!(
                message.contains("such as `default_scope = \"global\"`"),
                "the message must carry an example: {message}"
            );
        }
        let misspelled = serde_json::from_value::<WorkspaceConfiguration>(
            json!({ "search": { "default_scope": "everything" } }),
        );
        assert!(
            misspelled.is_err(),
            "a word that is no scope is refused: {misspelled:?}"
        );
    }

    #[test]
    fn test_search_default_scope_schema_advertises_exactly_the_accepted_scopes() {
        let schema =
            serde_json::to_value(schemars::schema_for!(WorkspaceConfiguration)).expect("schema");
        let property = &schema["$defs"]["SearchConfiguration"]["properties"]["default_scope"];
        assert_eq!(
            property["enum"],
            serde_json::to_value(SEARCH_DEFAULT_SCOPES).expect("the scopes serialize")
        );
        assert_eq!(
            property["default"],
            serde_json::to_value(SearchConfiguration::default().default_scope)
                .expect("the default serializes")
        );
        let validator = jsonschema::validator_for(property).expect("the key's schema compiles");
        let candidates = [
            "local",
            "global",
            "all",
            "local@docs",
            "local:docs",
            "local@docs:site",
            "everything",
            "",
        ];
        for candidate in candidates {
            let accepted = serde_json::from_value::<WorkspaceConfiguration>(
                json!({ "search": { "default_scope": candidate } }),
            )
            .is_ok_and(|configuration| configuration.validate().is_ok());
            assert_eq!(
                validator.is_valid(&json!(candidate)),
                accepted,
                "schema and acceptance must agree on {candidate:?}"
            );
        }
    }

    #[test]
    fn test_query_retained_views_default_bound_and_advertise_their_ranges() {
        use crate::query::{
            QUERY_RETAINED_BYTES_DEFAULT, QUERY_RETAINED_BYTES_MAX, QUERY_RETAINED_BYTES_MIN,
            QUERY_RETAINED_VIEWS_DEFAULT, QUERY_RETAINED_VIEWS_MAX, QueryConfiguration,
        };
        let defaults = QueryConfiguration::default();
        assert_eq!(defaults.retained_views, QUERY_RETAINED_VIEWS_DEFAULT);
        assert_eq!(
            defaults.retained_size,
            ByteSize::from_bytes(QUERY_RETAINED_BYTES_DEFAULT)
        );
        let schema =
            serde_json::to_value(schemars::schema_for!(WorkspaceConfiguration)).expect("schema");
        let table = &schema["$defs"]["QueryConfiguration"]["properties"];
        assert_eq!(table["retained_views"]["minimum"], json!(1));
        assert_eq!(
            table["retained_views"]["maximum"],
            json!(QUERY_RETAINED_VIEWS_MAX)
        );
        assert_eq!(
            table["retained_views"]["default"],
            json!(QUERY_RETAINED_VIEWS_DEFAULT)
        );
        assert_eq!(
            table["retained_size"]["rift:range"],
            json!({
                "min": ByteSize::from_bytes(QUERY_RETAINED_BYTES_MIN),
                "max": ByteSize::from_bytes(QUERY_RETAINED_BYTES_MAX),
            })
        );
        let cases: [(&str, PatternSetter, [u64; 2]); 2] = [
            (
                "search.query.retained_views",
                |search, value| search.query.retained_views = value,
                [1, QUERY_RETAINED_VIEWS_MAX],
            ),
            (
                "search.query.retained_size",
                |search, value| search.query.retained_size = ByteSize::from_bytes(value),
                [QUERY_RETAINED_BYTES_MIN, QUERY_RETAINED_BYTES_MAX],
            ),
        ];
        for (field, set, [min, max]) in cases {
            for accepted in [min, max] {
                let mut configuration = WorkspaceConfiguration::default();
                set(&mut configuration.search, accepted);
                assert_eq!(configuration.validate(), Ok(()), "{field} {accepted}");
            }
            for refused in [min - 1, max + 1] {
                let mut configuration = WorkspaceConfiguration::default();
                set(&mut configuration.search, refused);
                assert!(
                    matches!(
                        configuration.validate(),
                        Err(ConfigurationViolation::LimitOutOfRange { field: named, .. })
                            if named == field
                    ),
                    "{field} {refused} must be refused naming the key"
                );
            }
        }
        let accepted: WorkspaceConfiguration = serde_json::from_value(json!({
            "search": { "query": { "retained_views": 8, "retained_size": "64mb" } }
        }))
        .expect("retained view keys");
        assert_eq!(accepted.search.query.retained_views, 8);
        assert_eq!(
            accepted.search.query.retained_size,
            ByteSize::from_bytes(64 << 20)
        );
    }

    #[test]
    fn test_search_journal_size_limit_defaults_bounds_and_advertises_its_range() {
        assert_eq!(
            SearchConfiguration::default().journal_size_limit,
            ByteSize::from_bytes(SEARCH_JOURNAL_SIZE_LIMIT_BYTES_DEFAULT)
        );
        let mut configuration = WorkspaceConfiguration::default();
        for bytes in [
            SEARCH_JOURNAL_SIZE_LIMIT_BYTES_MIN,
            SEARCH_JOURNAL_SIZE_LIMIT_BYTES_MAX,
        ] {
            configuration.search.journal_size_limit = ByteSize::from_bytes(bytes);
            assert_eq!(
                configuration.validate(),
                Ok(()),
                "journal_size_limit {bytes}"
            );
        }
        configuration.search.journal_size_limit =
            ByteSize::from_bytes(SEARCH_JOURNAL_SIZE_LIMIT_BYTES_MAX + 1);
        assert!(
            matches!(
                configuration.validate(),
                Err(ConfigurationViolation::LimitOutOfRange {
                    field: "search.journal_size_limit",
                    ..
                })
            ),
            "a limit past the maximum must be refused naming the key"
        );
        let schema =
            serde_json::to_value(schemars::schema_for!(WorkspaceConfiguration)).expect("schema");
        let property = &schema["$defs"]["SearchConfiguration"]["properties"]["journal_size_limit"];
        assert_eq!(
            property["rift:range"],
            json!({
                "min": ByteSize::from_bytes(SEARCH_JOURNAL_SIZE_LIMIT_BYTES_MIN),
                "max": ByteSize::from_bytes(SEARCH_JOURNAL_SIZE_LIMIT_BYTES_MAX),
            })
        );
        assert_eq!(
            property["default"],
            json!(ByteSize::from_bytes(
                SEARCH_JOURNAL_SIZE_LIMIT_BYTES_DEFAULT
            ))
        );
        let written = json!({ "search": { "journal_size_limit": "16mb" } });
        let configuration: WorkspaceConfiguration =
            serde_json::from_value(written).expect("the journal size limit deserializes");
        assert_eq!(
            configuration.search.journal_size_limit,
            ByteSize::from_bytes(16 << 20)
        );
    }

    #[test]
    fn test_search_lexical_mmap_size_refuses_past_the_bundled_cap() {
        let mut configuration = WorkspaceConfiguration::default();
        configuration.search.lexical.mmap_size = ByteSize::from_bytes(2_147_418_113);
        assert!(
            matches!(
                configuration.validate(),
                Err(ConfigurationViolation::LimitOutOfRange {
                    field: "search.lexical.mmap_size",
                    ..
                })
            ),
            "a map past SQLITE_MAX_MMAP_SIZE must be refused naming the key"
        );
        for bytes in [0, LEXICAL_MMAP_BYTES_MAX] {
            configuration.search.lexical.mmap_size = ByteSize::from_bytes(bytes);
            assert_eq!(configuration.validate(), Ok(()), "mmap_size {bytes}");
        }
        let schema =
            serde_json::to_value(schemars::schema_for!(WorkspaceConfiguration)).expect("schema");
        let table = &schema["$defs"]["LexicalSearchConfiguration"]["properties"];
        assert_eq!(
            table["mmap_size"]["rift:range"],
            json!({ "min": ByteSize::from_bytes(0), "max": ByteSize::from_bytes(LEXICAL_MMAP_BYTES_MAX) })
        );
        assert_eq!(
            table["transaction_size"]["rift:range"],
            json!({
                "min": ByteSize::from_bytes(LEXICAL_TRANSACTION_BYTES_MIN),
                "max": ByteSize::from_bytes(LEXICAL_TRANSACTION_BYTES_MAX),
            })
        );
        let written = json!({ "search": { "lexical": { "mmap_size": "256mb" } } });
        let configuration: WorkspaceConfiguration =
            serde_json::from_value(written).expect("the memory map size deserializes");
        assert_eq!(
            configuration.search.lexical.mmap_size,
            ByteSize::from_bytes(256 << 20)
        );
        assert_eq!(
            configuration.search.lexical.transaction_size,
            ByteSize::from_bytes(LEXICAL_TRANSACTION_BYTES_DEFAULT)
        );
    }

    #[test]
    fn test_search_lexical_transaction_bounds_deserialize_beside_the_unit_bound() {
        let written = json!({
            "search": { "lexical": { "transaction_units": 200, "transaction_size": "8mb" } }
        });
        let configuration: WorkspaceConfiguration =
            serde_json::from_value(written).expect("the transaction bounds deserialize");
        assert_eq!(configuration.search.lexical.transaction_units, 200);
        assert_eq!(
            configuration.search.lexical.transaction_size,
            ByteSize::from_bytes(8 << 20)
        );
        assert_eq!(
            configuration.search.lexical.units_max,
            LEXICAL_UNITS_MAX_DEFAULT
        );
    }

    #[test]
    fn test_search_text_rejects_unknown_keys_and_schema_has_declared_keys() {
        let unknown = json!({ "search": { "text": { "extensions": ["md"] } } });
        assert!(
            serde_json::from_value::<WorkspaceConfiguration>(unknown).is_err(),
            "unknown search.text key must be refused"
        );

        let schema =
            serde_json::to_value(schemars::schema_for!(WorkspaceConfiguration)).expect("schema");
        let properties = &schema["$defs"]["TextSearchConfiguration"]["properties"];
        assert_eq!(properties.as_object().expect("properties").len(), 4);
        assert!(properties.get("include").is_some());
        assert!(properties.get("max_chunk").is_some());
        assert!(properties.get("large_files").is_some());
        assert_eq!(
            properties["excluded_lockfiles"]["maxItems"],
            json!(CONFIGURATION_PATTERNS_MAX),
            "the advertised list bound is the one acceptance enforces"
        );
    }

    #[test]
    fn test_search_text_max_chunk_bounds_are_enforced() {
        let mut configuration = WorkspaceConfiguration::default();
        configuration.search.text.max_chunk = ByteSize::from_bytes(TEXT_CHUNK_BYTES_MIN);
        assert_eq!(configuration.validate(), Ok(()));
        configuration.search.text.max_chunk = ByteSize::from_bytes(TEXT_CHUNK_BYTES_MAX);
        assert_eq!(configuration.validate(), Ok(()));

        configuration.search.text.max_chunk = ByteSize::from_bytes(TEXT_CHUNK_BYTES_MIN - 1);
        assert!(matches!(
            configuration.validate(),
            Err(ConfigurationViolation::LimitOutOfRange {
                field: "search.text.max_chunk",
                ..
            })
        ));
        configuration.search.text.max_chunk = ByteSize::from_bytes(TEXT_CHUNK_BYTES_MAX + 1);
        assert!(matches!(
            configuration.validate(),
            Err(ConfigurationViolation::LimitOutOfRange {
                field: "search.text.max_chunk",
                ..
            })
        ));
    }

    #[test]
    fn test_search_table_parses_text_chunk_from_full_configuration() {
        let configuration: WorkspaceConfiguration = serde_json::from_value(json!({
            "search": {
                "ranking": { "lexical_weight": 0.8, "vector_weight": 0.2 },
                "vector": {
                    "max_vectors": 50000,
                    "embedding": { "kind": "hf", "download_timeout": "5m" }
                },
                "text": { "max_chunk": "2mb" }
            }
        }))
        .expect("full search table must parse");
        assert_eq!(
            configuration.search.text.max_chunk,
            ByteSize::from_bytes(2 << 20)
        );
        assert!(is_weight(configuration.search.ranking.lexical_weight, 0.8));
        assert!(is_weight(configuration.search.ranking.vector_weight, 0.2));
        assert_eq!(configuration.search.vector.max_vectors, 50_000);
        assert_eq!(
            configuration.search.vector.embedding,
            EmbeddingConfiguration::Hf {
                model: EMBEDDING_MODEL_DEFAULT.to_owned(),
                download_timeout: Duration::from_millis(300_000),
                download_attempts: EMBEDDING_DOWNLOAD_ATTEMPTS_DEFAULT,
                batch_inputs: EMBEDDING_BATCH_INPUTS_DEFAULT,
                max_tokens: EMBEDDING_MAX_TOKENS_DEFAULT,
            }
        );
        assert_eq!(configuration.validate(), Ok(()));
    }

    #[test]
    fn test_size_and_duration_schemas_are_pattern_bound_strings() {
        let byte_size = serde_json::to_value(schemars::schema_for!(ByteSize)).expect("schema");
        assert_eq!(byte_size["type"], json!("string"));
        assert_eq!(byte_size["pattern"], json!(BYTE_SIZE_PATTERN));
        let duration = serde_json::to_value(schemars::schema_for!(Duration)).expect("schema");
        assert_eq!(duration["type"], json!("string"));
        assert_eq!(duration["pattern"], json!(DURATION_PATTERN));
    }

    /// Attribute arguments take only literals, so the schema attributes
    /// restate the bound constants; this pins each advertised bound to the
    /// constant `validate` enforces.
    /// Asserts each advertised schema bound equals its enforced constant.
    fn assert_schema_bounds(cases: &[(&str, &serde_json::Value, serde_json::Value)]) {
        for (name, advertised, enforced) in cases {
            assert_eq!(
                *advertised, enforced,
                "the schema's {name} bound must equal the enforced constant"
            );
        }
    }

    /// The properties one `[search.vector.embedding]` arm advertises,
    /// selected by its `kind` constant.
    fn embedding_arm(schema: &serde_json::Value, kind: &str) -> serde_json::Value {
        schema["$defs"]["EmbeddingConfiguration"]["oneOf"]
            .as_array()
            .expect("the embedding schema must serve a oneOf")
            .iter()
            .find(|arm| arm["properties"]["kind"]["const"] == json!(kind))
            .unwrap_or_else(|| panic!("the embedding schema must serve a {kind} arm"))["properties"]
            .clone()
    }

    #[test]
    fn test_fusion_schema_bounds_equal_the_enforced_constants() {
        let schema =
            serde_json::to_value(schemars::schema_for!(WorkspaceConfiguration)).expect("schema");
        let definitions = &schema["$defs"];
        let ranking = &definitions["RankingConfiguration"]["properties"];
        let lexical = &definitions["LexicalSearchConfiguration"]["properties"];
        let cases = [
            (
                "fusion k min",
                &ranking["fusion_k"]["minimum"],
                json!(SEARCH_FUSION_K_MIN),
            ),
            (
                "fusion k max",
                &ranking["fusion_k"]["maximum"],
                json!(SEARCH_FUSION_K_MAX),
            ),
            (
                "identifier weight min",
                &ranking["identifier_weight"]["minimum"],
                json!(0.0),
            ),
            (
                "identifier weight max",
                &ranking["identifier_weight"]["maximum"],
                json!(1.0),
            ),
            (
                "lexical weight min",
                &ranking["lexical_weight"]["minimum"],
                json!(0.0),
            ),
            (
                "lexical weight max",
                &ranking["lexical_weight"]["maximum"],
                json!(1.0),
            ),
            (
                "vector weight min",
                &ranking["vector_weight"]["minimum"],
                json!(0.0),
            ),
            (
                "vector weight max",
                &ranking["vector_weight"]["maximum"],
                json!(1.0),
            ),
            (
                "lexical units max min",
                &lexical["units_max"]["minimum"],
                json!(LEXICAL_UNITS_MAX_MIN),
            ),
            (
                "lexical units max max",
                &lexical["units_max"]["maximum"],
                json!(LEXICAL_UNITS_MAX_MAX),
            ),
            (
                "lexical units max default",
                &lexical["units_max"]["default"],
                json!(LEXICAL_UNITS_MAX_DEFAULT),
            ),
        ];
        assert_schema_bounds(&cases);
    }

    #[test]
    fn test_vector_schema_bounds_equal_the_enforced_constants() {
        let schema =
            serde_json::to_value(schemars::schema_for!(WorkspaceConfiguration)).expect("schema");
        let vector = &schema["$defs"]["VectorSearchConfiguration"]["properties"];
        let cases = [
            (
                "vector disabled default",
                &vector["disabled"]["default"],
                json!(false),
            ),
            (
                "candidates min",
                &vector["candidates"]["minimum"],
                json!(VECTOR_CANDIDATES_MIN),
            ),
            (
                "candidates max",
                &vector["candidates"]["maximum"],
                json!(VECTOR_CANDIDATES_MAX),
            ),
            (
                "candidates per file min",
                &vector["candidates_per_file"]["minimum"],
                json!(VECTOR_CANDIDATES_PER_FILE_MIN),
            ),
            (
                "candidates per file max",
                &vector["candidates_per_file"]["maximum"],
                json!(VECTOR_CANDIDATES_PER_FILE_MAX),
            ),
            (
                "max vectors min",
                &vector["max_vectors"]["minimum"],
                json!(VECTOR_MAX_VECTORS_MIN),
            ),
            (
                "max vectors max",
                &vector["max_vectors"]["maximum"],
                json!(VECTOR_MAX_VECTORS_MAX),
            ),
        ];
        assert_schema_bounds(&cases);
    }

    #[test]
    fn test_local_embedding_schema_bounds_equal_the_enforced_constants() {
        let schema =
            serde_json::to_value(schemars::schema_for!(WorkspaceConfiguration)).expect("schema");
        let hf = embedding_arm(&schema, "hf");
        let directory = embedding_arm(&schema, "directory");
        let cases = [
            ("hf model min", &hf["model"]["minLength"], json!(1)),
            (
                "hf model max",
                &hf["model"]["maxLength"],
                json!(EMBEDDING_MODEL_BYTES_MAX),
            ),
            (
                "hf model default",
                &hf["model"]["default"],
                json!(EMBEDDING_MODEL_DEFAULT),
            ),
            (
                "download attempts min",
                &hf["download_attempts"]["minimum"],
                json!(EMBEDDING_DOWNLOAD_ATTEMPTS_MIN),
            ),
            (
                "download attempts max",
                &hf["download_attempts"]["maximum"],
                json!(EMBEDDING_DOWNLOAD_ATTEMPTS_MAX),
            ),
            (
                "hf batch inputs min",
                &hf["batch_inputs"]["minimum"],
                json!(EMBEDDING_BATCH_INPUTS_MIN),
            ),
            (
                "hf batch inputs max",
                &hf["batch_inputs"]["maximum"],
                json!(EMBEDDING_BATCH_INPUTS_MAX),
            ),
            (
                "hf max tokens min",
                &hf["max_tokens"]["minimum"],
                json!(EMBEDDING_MAX_TOKENS_MIN),
            ),
            (
                "hf max tokens max",
                &hf["max_tokens"]["maximum"],
                json!(EMBEDDING_MAX_TOKENS_MAX),
            ),
            (
                "directory batch inputs max",
                &directory["batch_inputs"]["maximum"],
                json!(EMBEDDING_BATCH_INPUTS_MAX),
            ),
            (
                "directory max tokens min",
                &directory["max_tokens"]["minimum"],
                json!(EMBEDDING_MAX_TOKENS_MIN),
            ),
        ];
        assert_schema_bounds(&cases);
    }

    #[test]
    fn test_remote_embedding_schema_bounds_equal_the_enforced_constants() {
        let schema =
            serde_json::to_value(schemars::schema_for!(WorkspaceConfiguration)).expect("schema");
        let openai = embedding_arm(&schema, "openai_compatible");
        let cases = [
            (
                "endpoint max",
                &openai["endpoint"]["maxLength"],
                json!(EMBEDDING_ENDPOINT_BYTES_MAX),
            ),
            (
                "endpoint default",
                &openai["endpoint"]["default"],
                json!(EMBEDDING_ENDPOINT_DEFAULT),
            ),
            (
                "model default",
                &openai["model"]["default"],
                json!(REMOTE_EMBEDDING_MODEL_DEFAULT),
            ),
            (
                "revision max",
                &openai["revision"]["maxLength"],
                json!(EMBEDDING_IDENTIFIER_BYTES_MAX),
            ),
            (
                "revision default",
                &openai["revision"]["default"],
                json!(EMBEDDING_REVISION_DEFAULT),
            ),
            (
                "api key env default",
                &openai["api_key_env"]["default"],
                json!(EMBEDDING_API_KEY_ENV_DEFAULT),
            ),
            (
                "dimensions min",
                &openai["dimensions"]["minimum"],
                json!(EMBEDDING_DIMENSIONS_MIN),
            ),
            (
                "dimensions max",
                &openai["dimensions"]["maximum"],
                json!(EMBEDDING_DIMENSIONS_MAX),
            ),
            (
                "attempts max",
                &openai["attempts"]["maximum"],
                json!(EMBEDDING_ATTEMPTS_MAX),
            ),
            (
                "remote batch inputs max",
                &openai["batch_inputs"]["maximum"],
                json!(REMOTE_EMBEDDING_BATCH_INPUTS_MAX),
            ),
            (
                "max in flight max",
                &openai["max_in_flight"]["maximum"],
                json!(EMBEDDING_MAX_IN_FLIGHT_MAX),
            ),
        ];
        assert_schema_bounds(&cases);
    }

    #[test]
    fn test_embedding_duration_ranges_reach_every_arm_that_carries_one() {
        let schema =
            serde_json::to_value(schemars::schema_for!(WorkspaceConfiguration)).expect("schema");
        let hf = embedding_arm(&schema, "hf");
        let openai = embedding_arm(&schema, "openai_compatible");
        assert_eq!(
            hf["download_timeout"]["rift:range"],
            json!({ "min": "10s", "max": "1h" })
        );
        assert_eq!(
            openai["request_timeout"]["rift:range"],
            json!({ "min": "1s", "max": "5m" })
        );
    }

    #[test]
    fn test_table_schema_bounds_equal_the_enforced_constants() {
        let schema =
            serde_json::to_value(schemars::schema_for!(WorkspaceConfiguration)).expect("schema");
        let definitions = &schema["$defs"];
        let server = &definitions["ServerConfiguration"]["properties"];
        let execution = &definitions["ExecutionConfiguration"]["properties"];
        let history = &definitions["HistoryConfiguration"]["properties"];
        let search = &definitions["SearchConfiguration"]["properties"];
        let source = &definitions["SourceConfiguration"]["properties"];
        let documentation = &definitions["DocumentationConfiguration"]["properties"];
        let cases = [
            (
                "num workers min",
                &server["num_workers"]["minimum"],
                json!(1),
            ),
            (
                "num workers max",
                &server["num_workers"]["maximum"],
                json!(SERVER_NUM_WORKERS_MAX),
            ),
            ("workspaces min", &server["workspaces"]["minimum"], json!(1)),
            (
                "workspaces max",
                &server["workspaces"]["maximum"],
                json!(SERVER_WORKSPACES_MAX),
            ),
            (
                "workspaces default",
                &server["workspaces"]["default"],
                json!(SERVER_WORKSPACES_DEFAULT),
            ),
            (
                "concurrent min",
                &execution["max_concurrent"]["minimum"],
                json!(1),
            ),
            (
                "concurrent max",
                &execution["max_concurrent"]["maximum"],
                json!(EXECUTION_CONCURRENT_MAX),
            ),
            (
                "revisions min",
                &history["max_revisions"]["minimum"],
                json!(1),
            ),
            (
                "revisions max",
                &history["max_revisions"]["maximum"],
                json!(HISTORY_REVISIONS_MAX),
            ),
            (
                "pool slots min",
                &search["pool_slots"]["minimum"],
                json!(SEARCH_POOL_SLOTS_MIN),
            ),
            (
                "pool slots max",
                &search["pool_slots"]["maximum"],
                json!(SEARCH_POOL_SLOTS_MAX),
            ),
            (
                "pool slots default",
                &search["pool_slots"]["default"],
                json!(4),
            ),
            (
                "busy timeout default",
                &search["busy_timeout"]["default"],
                json!(Duration::from_millis(SEARCH_BUSY_TIMEOUT_MS_DEFAULT)),
            ),
            (
                "source include max",
                &source["include"]["maxItems"],
                json!(SOURCE_PATTERNS_MAX),
            ),
            (
                "source exclude max",
                &source["exclude"]["maxItems"],
                json!(SOURCE_PATTERNS_MAX),
            ),
            (
                "documentation exclude max",
                &documentation["exclude"]["maxItems"],
                json!(crate::documentation::DOCUMENTATION_PATTERNS_MAX),
            ),
            (
                "documentation force include max",
                &documentation["force_include"]["maxItems"],
                json!(crate::documentation::DOCUMENTATION_PATTERNS_MAX),
            ),
        ];
        assert_schema_bounds(&cases);
    }

    #[test]
    fn test_command_input_accepts_both_forms_and_enforces_bounds() {
        let program: CommandInput = serde_json::from_value(json!("cargo")).expect("program");
        assert_eq!(program.program(), "cargo");
        assert!(program.arguments().is_empty());

        let command: CommandInput =
            serde_json::from_value(json!(["cargo", "test"])).expect("command");
        assert_eq!(command.program(), "cargo");
        assert_eq!(command.arguments(), &["test"]);

        for refused in [
            CommandInput::Program(String::new()),
            CommandInput::Program("cargo test".to_owned()),
            CommandInput::ProgramAndArguments(Vec::new()),
        ] {
            assert!(refused.violation("command").is_some());
        }
        assert!(matches!(
            CommandInput::Program("/usr/bin/cargo".to_owned()).violation("command"),
            Some(ConfigurationViolation::CommandProgramAbsolute { .. })
        ));
        for escaping in ["../evil", "bin/../evil", "./evil"] {
            assert!(
                matches!(
                    CommandInput::Program(escaping.to_owned()).violation("command"),
                    Some(ConfigurationViolation::CommandProgramDotSegment { .. })
                ),
                "a program path leaving the workspace is refused: {escaping}"
            );
        }
        let too_many = CommandInput::ProgramAndArguments(
            std::iter::once("tool".to_owned())
                .chain((0..=COMMAND_ARGUMENTS_MAX).map(|_| "x".to_owned()))
                .collect(),
        );
        assert!(matches!(
            too_many.violation("command"),
            Some(ConfigurationViolation::LimitOutOfRange { .. })
        ));
        let oversized = CommandInput::ProgramAndArguments(vec![
            "tool".to_owned(),
            "x".repeat(COMMAND_ARGUMENT_BYTES_MAX + 1),
        ]);
        assert!(matches!(
            oversized.violation("command"),
            Some(ConfigurationViolation::CommandArgumentOversized { .. })
        ));
        let oversized_program = CommandInput::Program("x".repeat(COMMAND_ARGUMENT_BYTES_MAX + 1));
        assert!(matches!(
            oversized_program.violation("command"),
            Some(ConfigurationViolation::CommandProgramOversized { .. })
        ));
        let spaced_list = CommandInput::ProgramAndArguments(vec!["my tool".to_owned()]);
        assert_eq!(spaced_list.violation("command"), None);
    }

    #[test]
    fn test_language_entries_validate_identity_lsp_and_exact_include_duplicates() {
        let mut configuration = WorkspaceConfiguration::default();
        configuration.lsp.insert("ty".to_owned(), lsp());
        configuration.languages.insert(
            "python".to_owned(),
            LanguageConfiguration {
                lsp: Some(LanguageLspConfiguration::Named("ty".to_owned())),
                include: Some(vec![PathPattern("**/*.py".to_owned())]),
                ..LanguageConfiguration::default()
            },
        );
        assert_eq!(configuration.validate(), Ok(()));
        let resolved = configuration
            .resolve_language_lsp("python")
            .expect("named LSP must resolve");
        assert_eq!(resolved.name, Some("ty"));

        configuration.languages.insert(
            "rust".to_owned(),
            LanguageConfiguration {
                lsp: Some(LanguageLspConfiguration::Inline(lsp())),
                ..LanguageConfiguration::default()
            },
        );
        let inline = configuration
            .resolve_language_lsp("rust")
            .expect("an inline LSP must resolve");
        assert_eq!(
            inline.name, None,
            "an inline process belongs to its own entry and carries no shared name"
        );
        assert_eq!(inline.configuration, &lsp());
        assert!(
            configuration.resolve_language_lsp("javascript").is_none(),
            "a language with no entry resolves no process"
        );
        configuration
            .languages
            .insert("javascript".to_owned(), LanguageConfiguration::default());
        assert!(
            configuration.resolve_language_lsp("javascript").is_none(),
            "an entry with no lsp key resolves no process"
        );

        configuration.languages.insert(
            "python:stub".to_owned(),
            LanguageConfiguration {
                include: Some(vec![PathPattern("**/*.py".to_owned())]),
                ..LanguageConfiguration::default()
            },
        );
        assert!(matches!(
            configuration.validate(),
            Err(ConfigurationViolation::LanguageIncludeDuplicate { .. })
        ));

        configuration.languages.remove("python:stub");
        configuration
            .languages
            .get_mut("python")
            .expect("language")
            .lsp = Some(LanguageLspConfiguration::Named("missing".to_owned()));
        assert!(matches!(
            configuration.validate(),
            Err(ConfigurationViolation::LanguageLspUnknown { .. })
        ));

        configuration.languages.clear();
        configuration
            .languages
            .insert("Python".to_owned(), LanguageConfiguration::default());
        assert!(matches!(
            configuration.validate(),
            Err(ConfigurationViolation::LanguageIdentityInvalid { .. })
        ));
    }

    /// Every engine-selection violation names the keys the operator has to
    /// reconcile.
    #[test]
    fn test_engine_selection_evidence_names_the_lsp_and_its_keys() {
        let conflict = ConfigurationViolation::LspEngineSelectionConflict {
            lsp: "ty".to_owned(),
        };
        assert_eq!(
            conflict.evidence(),
            vec![
                ("lsp", "ty".to_owned()),
                ("fields", "command, package_manager, embedded".to_owned()),
            ]
        );
        let missing = ConfigurationViolation::LspEngineMissing {
            lsp: "ty".to_owned(),
        };
        assert_eq!(missing.evidence(), conflict.evidence());
        let extras = ConfigurationViolation::LspEmbeddedExtras {
            lsp: "ty".to_owned(),
            field: "environment",
        };
        assert_eq!(
            extras.evidence(),
            vec![
                ("lsp", "ty".to_owned()),
                ("field", "environment".to_owned())
            ]
        );
    }

    /// One engine per LSP table: naming both `command` and `embedded`
    /// selects twice, naming neither selects nothing runnable, and an
    /// embedded table refuses the spawned-process keys beside it.
    #[test]
    fn test_lsp_engine_selection_accepts_exactly_one_engine() {
        let embedded_only = LspConfiguration {
            command: None,
            embedded: Some(EmbeddedEngine::Ty),
            ..lsp()
        };
        let mut configuration = WorkspaceConfiguration::default();
        configuration
            .lsp
            .insert("ty".to_owned(), embedded_only.clone());
        configuration.validate().expect("an embedded table accepts");

        configuration.lsp.insert(
            "ty".to_owned(),
            LspConfiguration {
                embedded: Some(EmbeddedEngine::Ty),
                ..lsp()
            },
        );
        assert!(matches!(
            configuration.validate(),
            Err(ConfigurationViolation::LspEngineSelectionConflict { .. })
        ));

        configuration.lsp.insert(
            "ty".to_owned(),
            LspConfiguration {
                command: None,
                ..lsp()
            },
        );
        assert!(matches!(
            configuration.validate(),
            Err(ConfigurationViolation::LspEngineMissing { .. })
        ));

        configuration.lsp.insert(
            "ty".to_owned(),
            LspConfiguration {
                environment: BTreeMap::from([("TY_LOG".to_owned(), "debug".to_owned())]),
                ..embedded_only.clone()
            },
        );
        assert!(matches!(
            configuration.validate(),
            Err(ConfigurationViolation::LspEmbeddedExtras {
                field: "environment",
                ..
            })
        ));

        configuration.lsp.insert(
            "ty".to_owned(),
            LspConfiguration {
                initialization_options: Some(json!({})),
                ..embedded_only
            },
        );
        assert!(matches!(
            configuration.validate(),
            Err(ConfigurationViolation::LspEmbeddedExtras {
                field: "initialization_options",
                ..
            })
        ));
    }

    #[test]
    fn test_language_defaults() {
        let language: LanguageConfiguration = serde_json::from_value(json!({})).expect("language");
        assert!(language.enabled);
        assert!(language.include.is_none());
        assert!(language.exclude.is_empty());
        assert!(!language.execution);
        assert!(
            language.stdlib,
            "a language names its standard library by default"
        );
        assert!(language.lsp.is_none());
        let off: LanguageConfiguration =
            serde_json::from_value(json!({"stdlib": false})).expect("language");
        assert!(!off.stdlib);
        let schema =
            serde_json::to_value(schemars::schema_for!(LanguageConfiguration)).expect("schema");
        assert_eq!(schema["properties"]["stdlib"]["default"], json!(true));
    }

    #[test]
    fn test_lsp_defaults_validation_and_legacy_keys() {
        let parsed: LspConfiguration =
            serde_json::from_value(json!({"command": "rust-analyzer"})).expect("LSP defaults");
        assert_eq!(parsed.startup_timeout, Duration::from_millis(30_000));
        assert_eq!(parsed.request_timeout, Duration::from_millis(60_000));
        assert_eq!(parsed.output_limit, ByteSize::from_bytes(4_096));

        for legacy in [
            json!({"program": "rust-analyzer"}),
            json!({"command": "rust-analyzer", "arguments": []}),
            json!({"command": "rust-analyzer", "languages": ["rust"]}),
        ] {
            assert!(serde_json::from_value::<LspConfiguration>(legacy).is_err());
        }

        let mut configuration = WorkspaceConfiguration::default();
        configuration.lsp.insert("Rust".to_owned(), lsp());
        assert!(matches!(
            configuration.validate(),
            Err(ConfigurationViolation::LspNameInvalid { .. })
        ));
        configuration.lsp.clear();
        let mut invalid = lsp();
        invalid
            .environment
            .insert("BAD=KEY".to_owned(), "x".to_owned());
        configuration.lsp.insert("rust".to_owned(), invalid);
        assert!(matches!(
            configuration.validate(),
            Err(ConfigurationViolation::LspEnvironmentKeyInvalid { .. })
        ));
        configuration
            .lsp
            .get_mut("rust")
            .expect("LSP")
            .environment
            .clear();
        configuration
            .lsp
            .get_mut("rust")
            .expect("LSP")
            .initialization_options = Some(json!([]));
        assert!(matches!(
            configuration.validate(),
            Err(ConfigurationViolation::LspInitializationOptionsNotObject { .. })
        ));
    }

    #[test]
    fn test_lsp_and_pattern_collection_bounds_are_enforced() {
        let mut configuration = WorkspaceConfiguration {
            lsp: (0..=LSP_CONFIGURATIONS_MAX)
                .map(|index| (format!("lsp{index}"), lsp()))
                .collect(),
            ..WorkspaceConfiguration::default()
        };
        assert!(matches!(
            configuration.validate(),
            Err(ConfigurationViolation::LimitOutOfRange { field: "lsp", .. })
        ));

        configuration = WorkspaceConfiguration::default();
        configuration.languages = (0..=LANGUAGES_MAX)
            .map(|index| (format!("language{index}"), LanguageConfiguration::default()))
            .collect();
        assert!(matches!(
            configuration.validate(),
            Err(ConfigurationViolation::LimitOutOfRange {
                field: "languages",
                ..
            })
        ));

        configuration = WorkspaceConfiguration::default();
        configuration.search.text.include = vec![PathPattern("../outside".to_owned())];
        assert!(matches!(
            configuration.validate(),
            Err(ConfigurationViolation::PathPatternInvalid {
                field: "search.text.include",
                ..
            })
        ));
    }

    #[test]
    fn test_lsp_numeric_bounds_are_enforced() {
        type BreakBound = fn(&mut LspConfiguration);

        let cases: [(BreakBound, &'static str); 5] = [
            (
                |lsp| lsp.startup_timeout = Duration::from_millis(LSP_STARTUP_TIMEOUT_MS_MIN - 1),
                "lsp.startup_timeout",
            ),
            (
                |lsp| lsp.request_timeout = Duration::from_millis(LSP_REQUEST_TIMEOUT_MS_MAX + 1),
                "lsp.request_timeout",
            ),
            (
                |lsp| lsp.output_limit = ByteSize::from_bytes(LSP_OUTPUT_BYTES_MIN - 1),
                "lsp.output_limit",
            ),
            (
                |lsp| lsp.retry.attempts = RETRY_ATTEMPTS_MAX + 1,
                "lsp.retry.attempts",
            ),
            (
                |lsp| lsp.restart.attempts = RESTART_ATTEMPTS_MAX + 1,
                "lsp.restart.attempts",
            ),
        ];
        for (break_bound, field) in cases {
            let mut invalid = lsp();
            break_bound(&mut invalid);
            let configuration = WorkspaceConfiguration {
                lsp: BTreeMap::from([("server".to_owned(), invalid)]),
                ..WorkspaceConfiguration::default()
            };
            assert!(matches!(
                configuration.validate(),
                Err(ConfigurationViolation::LimitOutOfRange { field: actual, .. }) if actual == field
            ));
        }
    }

    #[test]
    fn test_lsp_and_command_schemas_state_collection_bounds() {
        let schema =
            serde_json::to_value(schemars::schema_for!(WorkspaceConfiguration)).expect("schema");
        let command = &schema["$defs"]["CommandInput"]["oneOf"];
        assert_eq!(command[1]["minItems"], json!(1));
        assert_eq!(command[1]["maxItems"], json!(COMMAND_ARGUMENTS_MAX + 1));
        assert_eq!(
            command[1]["items"]["maxLength"],
            json!(COMMAND_ARGUMENT_BYTES_MAX)
        );
        assert_eq!(
            command[1]["prefixItems"][0]["maxLength"],
            json!(COMMAND_ARGUMENT_BYTES_MAX)
        );

        assert_eq!(
            schema["properties"]["languages"]["maxProperties"],
            json!(LANGUAGES_MAX)
        );
        assert_eq!(
            schema["properties"]["lsp"]["maxProperties"],
            json!(LSP_CONFIGURATIONS_MAX)
        );

        assert_eq!(
            schema["$defs"]["LspConfiguration"]["properties"]["environment"]["maxProperties"],
            json!(LSP_ENVIRONMENT_ENTRIES_MAX)
        );
        assert_eq!(
            schema["$defs"]["LanguageConfiguration"]["properties"]["exclude"]["maxItems"],
            json!(CONFIGURATION_PATTERNS_MAX)
        );
        assert_eq!(
            schema["$defs"]["LanguageConfiguration"]["properties"]["include"]["maxItems"],
            json!(CONFIGURATION_PATTERNS_MAX)
        );

        assert_eq!(
            schema["$defs"]["TextSearchConfiguration"]["properties"]["include"]["maxItems"],
            json!(CONFIGURATION_PATTERNS_MAX)
        );
    }

    #[test]
    fn test_every_configuration_violation_carries_evidence() {
        let text = || "x".to_owned();
        let violations = [
            ConfigurationViolation::LimitOutOfRange {
                field: "x",
                value: 2,
                min: 0,
                max: 1,
            },
            ConfigurationViolation::LanguageIdentityInvalid { language: text() },
            ConfigurationViolation::LanguageLspUnknown {
                language: text(),
                lsp: text(),
            },
            ConfigurationViolation::LanguageIncludeDuplicate {
                pattern: text(),
                first: text(),
                second: text(),
            },
            ConfigurationViolation::EmbeddingModelInvalid {
                field: "x",
                value: text(),
            },
            ConfigurationViolation::SearchDefaultScopeInvalid {
                scope: SearchScope::ProfileLocal { name: text() },
            },
            ConfigurationViolation::EmbeddingEndpointInvalid {
                field: "x",
                value: text(),
            },
            ConfigurationViolation::EmbeddingIdentifierInvalid {
                field: "x",
                value: text(),
            },
            ConfigurationViolation::SearchWeightsInvalid {
                identifier: 0.0,
                lexical: 0.0,
                vector: 0.0,
            },
            ConfigurationViolation::HistoryCpuShareInvalid { share: 0.0 },
            ConfigurationViolation::HistoryReleasesMissing,
            ConfigurationViolation::HistoryReleasesOutsideSelective,
            ConfigurationViolation::HistoryReleasePatternInvalid {
                pattern: text(),
                detail: text(),
            },
            ConfigurationViolation::CommandProgramEmpty { field: "x" },
            ConfigurationViolation::CommandProgramWhitespace {
                field: "x",
                program: text(),
            },
            ConfigurationViolation::CommandProgramAbsolute {
                field: "x",
                program: text(),
            },
            ConfigurationViolation::CommandProgramDotSegment {
                field: "x",
                program: text(),
            },
            ConfigurationViolation::CommandArgumentOversized {
                field: "x",
                bytes: 4_097,
            },
            ConfigurationViolation::CommandProgramOversized {
                field: "x",
                bytes: 4_097,
            },
            ConfigurationViolation::LspNameInvalid { name: text() },
            ConfigurationViolation::LspEnvironmentKeyInvalid {
                lsp: text(),
                key: text(),
            },
            ConfigurationViolation::LspInitializationOptionsNotObject { lsp: text() },
            ConfigurationViolation::PathPatternInvalid {
                field: "x",
                pattern: text(),
            },
            ConfigurationViolation::FileNameInvalid {
                field: "x",
                name: text(),
            },
            ConfigurationViolation::PackageSelectorInvalid {
                field: "x",
                package: text(),
            },
            ConfigurationViolation::LogCaptureInvalid {
                capture: text(),
                detail: text(),
            },
            ConfigurationViolation::PortSelectionConflict,
            ConfigurationViolation::PortRangeInverted { min: 2, max: 1 },
        ];
        for violation in violations {
            assert!(!violation.evidence().is_empty(), "{violation:?}");
        }
    }
}
