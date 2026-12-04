//! Cross-crate domain limits and canonical vocabulary.

/// Maximum ASCII bytes in one source-resolver identity.
pub const SOURCE_RESOLVER_ID_BYTES_MAX: usize = 128;
/// Maximum bytes in one canonical source-unit URI.
pub const SOURCE_UNIT_ID_BYTES_MAX: usize = 8_192;
/// Canonical prefix for resolver-owned source-unit identities.
pub const SOURCE_UNIT_URI_PREFIX: &str = "rift://source/";
/// Canonical prefix for symbol FQDNs.
pub const SYMBOL_URI_PREFIX: &str = "rift://symbol/";
/// Prefix of physical declaration keys.
pub const DECLARATION_ADDRESS_PREFIX: &str = "rift://declaration/";

/// Canonical source-unit address separator.
pub const SOURCE_UNIT_SEPARATOR: char = '/';
/// Encoded width of one source-unit address separator.
pub const SOURCE_UNIT_SEPARATOR_BYTES: usize = 1;
/// Punctuation accepted after first source-resolver byte.
pub const SOURCE_RESOLVER_PUNCTUATION: &[u8] = b"_.-";
/// Marker introducing one percent-encoded byte.
pub const PERCENT_ESCAPE_MARKER: u8 = b'%';
/// Encoded width of one percent-encoded byte.
pub const PERCENT_ESCAPE_BYTES: usize = 3;
/// Offset of high hexadecimal digit in one percent escape.
pub const PERCENT_ESCAPE_HIGH_OFFSET: usize = 1;
/// Offset of low hexadecimal digit in one percent escape.
pub const PERCENT_ESCAPE_LOW_OFFSET: usize = 2;
/// Bits represented by one hexadecimal digit.
pub const HEX_NIBBLE_BITS: u32 = 4;
/// Numeric value of first hexadecimal letter.
pub const HEX_LETTER_VALUE_OFFSET: u8 = 10;
/// URI punctuation safe without percent encoding in source-unit keys.
pub const SOURCE_UNIT_SAFE_PUNCTUATION: &[u8] = b"/!$&'()*+,;=:@-._~";
/// Maximum UTF-8 bytes in one project path.
pub const PROJECT_PATH_BYTES_MAX: usize = 1_000;
/// Maximum UTF-8 bytes in one source-catalog path.
pub const SOURCE_PATH_BYTES_MAX: usize = 4_096;
/// Rift-owned workspace state directory.
pub const RIFT_STATE_DIRECTORY: &str = ".rift";
/// Prefix of every path below Rift-owned workspace state.
pub const RIFT_STATE_DIRECTORY_PREFIX: &str = ".rift/";
/// Workspace configuration file, read from the workspace root.
pub const WORKSPACE_CONFIGURATION_FILE: &str = "rift.toml";

/// The file name a version-control ignore list carries, at the workspace root and below.
pub const VCS_IGNORE_FILE: &str = ".gitignore";
/// Index database file, below [`RIFT_STATE_DIRECTORY`]: the `SQLite`
/// database at `.rift/index` holds the lexical and documentation rows Rift
/// persists for the workspace.
pub const INDEX_DATABASE_FILE_NAME: &str = "index";
/// Metrics database file, below [`RIFT_STATE_DIRECTORY`]: the `SQLite`
/// database at `.rift/metrics` holds the server's own log records.
pub const METRICS_DATABASE_FILE_NAME: &str = "metrics";
/// Vectors database file, below [`RIFT_STATE_DIRECTORY`]: the `SQLite`
/// database at `.rift/vectors` holds the vector ranking's stored vectors. A
/// server creates it at its first vector operation, never while vector ranking
/// is disabled.
pub const VECTORS_DATABASE_FILE_NAME: &str = "vectors";
/// The suffix `SQLite` gives a WAL database's write-ahead log, appended to the
/// database file's whole name: `.rift/index` writes `.rift/index-wal`.
pub const WRITE_AHEAD_LOG_SUFFIX: &str = "-wal";
/// Maximum ASCII bytes in one provider-composition stage name.
pub const STAGE_NAME_BYTES_MAX: usize = 64;
/// Punctuation accepted in provider-composition stage names.
pub const STAGE_NAME_PUNCTUATION: &[u8] = b"-";
/// Default maximum files indexed from one workspace, every language together. The served
/// index reads its own bound from `[source] files`; this restates that key's own default,
/// and `test_workspace_defaults_match_the_source_table` keeps the two from drifting.
pub const WORKSPACE_FILES_MAX_DEFAULT: usize = 100_000;
/// Default maximum aggregate source bytes indexed from one workspace, every language
/// together. The served index reads its own bound from `[source] workspace_size`; this
/// restates that key's own default.
pub const WORKSPACE_BYTES_MAX_DEFAULT: usize = 512 * 1_024 * 1_024;
/// Default maximum declarations one workspace publication holds, every language together.
/// The served index reads its own bound from `[source] declarations`; this restates that
/// key's own default, and files whose declarations stand past it are left out of the index
/// and named in the build's warnings.
pub const WORKSPACE_DECLARATIONS_MAX_DEFAULT: usize = 1_000_000;
/// Default maximum directory depth scanned from one workspace.
pub const WORKSPACE_DIRECTORY_DEPTH_MAX_DEFAULT: usize = 64;
/// Default maximum results returned by one read query.
pub const READ_RESULTS_MAX_DEFAULT: usize = 1_000;
/// Directories excluded from current-workspace indexing.
pub const WORKSPACE_IGNORED_DIRECTORIES: &[&str] = &[".git", ".rift", "target"];
/// Default maximum results returned by one search call.
pub const SEARCH_RESULTS_DEFAULT: usize = 20;
/// Maximum files one search's `paths.force_include` may pull into the index on demand.
pub const FORCE_INCLUDE_FILES_MAX: usize = 256;
/// Hexadecimal characters in one SHA-256 digest.
pub const SHA256_HEX_LENGTH: usize = 64;
/// Hexadecimal characters kept from a SHA-256 digest on the wire. Full-length
/// hashing stays internal to identity computation; a wire `Digest` truncates
/// to this width at the boundary.
pub const DIGEST_WIRE_CHARS: usize = 8;
/// GitHub API endpoint naming the latest official Rift release.
pub const RELEASE_API_URL: &str = "https://api.github.com/repos/volarized/rift/releases/latest";
/// Download service redirecting official Rift release assets to GitHub.
pub const RELEASE_DOWNLOAD_BASE_URL: &str = "https://api.volar.sh/rift/releases/download";
/// Maximum bytes in one release-metadata response.
pub const RELEASE_METADATA_BYTES_MAX: u64 = 1_024 * 1_024;
/// Maximum bytes in one release checksum manifest.
pub const CHECKSUM_MANIFEST_BYTES_MAX: u64 = 16 * 1_024;
/// Maximum bytes in one release archive download.
pub const RELEASE_ARCHIVE_BYTES_MAX: u64 = 128 * 1_024 * 1_024;
/// Maximum bytes in one released Rift binary.
pub const RELEASE_BINARY_BYTES_MAX: u64 = 128 * 1_024 * 1_024;
/// Maximum bytes in one release document member.
pub const RELEASE_DOCUMENT_BYTES_MAX: u64 = 4 * 1_024 * 1_024;
/// Exact file count inside one official release archive.
pub const RELEASE_ARCHIVE_MEMBER_COUNT: usize = 3;
/// Maximum entries in one release checksum manifest.
pub const CHECKSUM_ENTRY_COUNT_MAX: usize = 16;
/// Wall-clock limit for one release download request.
pub const RELEASE_DOWNLOAD_TIMEOUT: std::time::Duration = std::time::Duration::from_mins(5);
/// Maximum redirect hops followed during one release download.
pub const REDIRECT_HOPS_MAX: usize = 5;
/// Sole URL scheme accepted for release downloads and redirects.
pub const HTTPS_SCHEME: &str = "https";

#[cfg(test)]
mod tests {
    use rift_protocol::source::{
        SOURCE_DECLARATIONS_DEFAULT, SOURCE_FILES_DEFAULT, SOURCE_WORKSPACE_BYTES_DEFAULT,
    };

    use super::{
        WORKSPACE_BYTES_MAX_DEFAULT, WORKSPACE_DECLARATIONS_MAX_DEFAULT,
        WORKSPACE_FILES_MAX_DEFAULT,
    };

    /// A `usize` constant cannot be written as the `u64` the table declares, so the two
    /// spellings are pinned to each other here instead.
    #[test]
    fn test_workspace_defaults_match_the_source_table() {
        assert_eq!(WORKSPACE_FILES_MAX_DEFAULT as u64, SOURCE_FILES_DEFAULT);
        assert_eq!(
            WORKSPACE_BYTES_MAX_DEFAULT as u64,
            SOURCE_WORKSPACE_BYTES_DEFAULT
        );
        assert_eq!(
            WORKSPACE_DECLARATIONS_MAX_DEFAULT as u64,
            SOURCE_DECLARATIONS_DEFAULT
        );
    }
}
