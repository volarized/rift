//! Bounded, checksummed self-update for official Rift releases.

use rift_core::constants::{
    CHECKSUM_ENTRY_COUNT_MAX, CHECKSUM_MANIFEST_BYTES_MAX, HTTPS_SCHEME, REDIRECT_HOPS_MAX,
    RELEASE_API_URL, RELEASE_ARCHIVE_BYTES_MAX, RELEASE_ARCHIVE_MEMBER_COUNT,
    RELEASE_BINARY_BYTES_MAX, RELEASE_DOCUMENT_BYTES_MAX, RELEASE_DOWNLOAD_BASE_URL,
    RELEASE_DOWNLOAD_TIMEOUT, RELEASE_METADATA_BYTES_MAX, SHA256_HEX_LENGTH,
};
use rift_error::{RiftError, errors};
use semver::Version;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::cmp::Ordering;
#[cfg(windows)]
use std::fmt;
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
#[cfg(windows)]
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
use tokio::io::AsyncWriteExt as _;

use crate::progress::TerminalProgress;
use crate::style::{Glyph, Output, OutputStyle, Report, StatusLine, Stream};

/// File name for the staged latest-release metadata response.
const RELEASE_METADATA_FILE_NAME: &str = "latest.json";
/// User agent identifying the Rift updater to GitHub.
const UPDATE_USER_AGENT: &str = "rift-updater";
/// Accept header value requesting GitHub's JSON release representation.
const GITHUB_JSON_ACCEPT: &str = "application/vnd.github+json";
/// Two-space separator of the `sha256sum` text-mode manifest format.
const SHA256SUM_SEPARATOR: &str = "  ";

/// Sibling file name staging the incoming Windows binary.
#[cfg(windows)]
const WINDOWS_UPDATE_PREPARED_NAME: &str = ".rift-update-new.exe";
/// Sibling file name holding the replaced Windows binary until cleanup.
#[cfg(windows)]
const WINDOWS_UPDATE_BACKUP_NAME: &str = ".rift-update-old.exe";
/// Hidden subcommand run on the new binary to delete the replaced one.
///
/// Must match the hidden `__CleanupUpdate` subcommand name in `lib.rs`.
#[cfg(windows)]
const CLEANUP_SUBCOMMAND: &str = "__cleanup-update";
/// Maximum removal attempts for one replaced Windows binary.
#[cfg(windows)]
const CLEANUP_RETRY_COUNT_MAX: u32 = 40;
/// Delay between replaced-binary removal attempts.
#[cfg(windows)]
const CLEANUP_RETRY_DELAY: std::time::Duration = std::time::Duration::from_millis(50);

#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
const RELEASE_TARGET: &str = "aarch64-apple-darwin";
#[cfg(all(target_arch = "x86_64", target_os = "macos"))]
const RELEASE_TARGET: &str = "x86_64-apple-darwin";
#[cfg(all(target_arch = "aarch64", target_os = "linux", target_env = "gnu"))]
const RELEASE_TARGET: &str = "aarch64-unknown-linux-gnu";
#[cfg(all(target_arch = "x86_64", target_os = "linux", target_env = "gnu"))]
const RELEASE_TARGET: &str = "x86_64-unknown-linux-gnu";
#[cfg(all(target_arch = "aarch64", target_os = "windows"))]
const RELEASE_TARGET: &str = "aarch64-pc-windows-msvc";
#[cfg(all(target_arch = "x86_64", target_os = "windows"))]
const RELEASE_TARGET: &str = "x86_64-pc-windows-msvc";

#[cfg(not(any(
    all(target_arch = "aarch64", target_os = "macos"),
    all(target_arch = "x86_64", target_os = "macos"),
    all(target_arch = "aarch64", target_os = "linux", target_env = "gnu"),
    all(target_arch = "x86_64", target_os = "linux", target_env = "gnu"),
    all(target_arch = "aarch64", target_os = "windows"),
    all(target_arch = "x86_64", target_os = "windows"),
)))]
compile_error!("rift update supports only published Rift release targets");

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum UpdateOutcome {
    Current(Version),
    Unreleased {
        current: Version,
        latest: Version,
    },
    Updated {
        from: Version,
        to: Version,
        cleanup: OldBinaryCleanup,
    },
}

/// A finished `rift update`: its outcome, and whether it downloaded a counted archive.
#[derive(Debug)]
pub(super) struct UpdateRun {
    pub(super) outcome: UpdateOutcome,
    /// Whether the archive came from the official download base with telemetry enabled,
    /// the condition under which the statistics hint follows the outcome.
    pub(super) counted: bool,
}

impl UpdateRun {
    /// Writes the outcome on stdout, then the statistics hint on stderr when the update
    /// downloaded a counted archive.
    pub(super) fn report(&self, output: &Output, path: &str) {
        output.report(path, &self.outcome);
        if self.counted {
            let style = output.style(Stream::Stderr);
            let hyperlinks = style.hyperlinks(|name| std::env::var_os(name));
            output.write(Stream::Stderr, &[statistics_hint(hyperlinks)]);
        }
    }
}

/// The hint that request statistics are on, with links to disable them and to the details.
fn statistics_hint(hyperlinks: bool) -> StatusLine {
    use rift_mcp::telemetry::{NoticePart, REQUEST_STATISTICS_NOTICE};

    REQUEST_STATISTICS_NOTICE
        .iter()
        .fold(StatusLine::new(Glyph::Hint), |line, part| match *part {
            NoticePart::Text(text) => line.text(text),
            NoticePart::Link { text, url } => line.link(text, url, hyperlinks),
        })
}

/// What became of the binary an update replaced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum OldBinaryCleanup {
    /// Replacement was atomic; no old binary remains.
    Unnecessary,
    /// A detached process at `pid` deletes the old binary once this one exits.
    #[cfg_attr(not(windows), allow(dead_code))]
    Scheduled { pid: u32 },
    /// The old binary still sits at the contained path.
    #[cfg_attr(not(windows), allow(dead_code))]
    Remaining(PathBuf),
}

/// One point in an update the operator can watch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum UpdateStage {
    /// The latest release is being looked up.
    CheckingRelease,
    /// The lookup answered with `latest`.
    ReleaseFound { latest: Version },
    /// The release archive is being downloaded, `total_bytes` when declared.
    Downloading {
        received_bytes: u64,
        total_bytes: Option<u64>,
    },
    /// The downloaded archive is being checked against its published digest.
    Verifying,
    /// The binary is being extracted from the archive.
    Extracting,
    /// The extracted binary is replacing the running one.
    Installing,
    /// The extracted binary replaced the running one.
    Installed,
}

/// Where an update reports its stages.
pub(super) trait UpdateProgress {
    /// Records that the update reached `stage`.
    fn report(&self, stage: UpdateStage);
}

impl Report for UpdateOutcome {
    fn lines(&self, _style: OutputStyle) -> Vec<StatusLine> {
        match self {
            Self::Current(version) => vec![
                StatusLine::new(Glyph::Ok)
                    .text("You're already using the latest version of rift ")
                    .value(version.to_string()),
            ],
            Self::Unreleased { current, latest } => vec![
                StatusLine::new(Glyph::Idle)
                    .text("rift ")
                    .value(format!("v{current}"))
                    .text(" is newer than the latest release ")
                    .value(format!("v{latest}"))
                    .text("; nothing was replaced."),
            ],
            Self::Updated { from, to, cleanup } => {
                let mut lines = Vec::new();
                match cleanup {
                    OldBinaryCleanup::Unnecessary => {}
                    OldBinaryCleanup::Scheduled { pid } => lines.push(
                        StatusLine::new(Glyph::Clean)
                            .text("process ")
                            .value(pid.to_string())
                            .text(" removes the old binary once this one exits"),
                    ),
                    OldBinaryCleanup::Remaining(path) => lines.push(
                        StatusLine::new(Glyph::Warn)
                            .text("the old binary could not be removed; delete ")
                            .value(path.display().to_string()),
                    ),
                }
                lines.push(
                    StatusLine::new(Glyph::Ok)
                        .text("Updated Rift from ")
                        .value(format!("v{from}"))
                        .text(" to ")
                        .value(format!("v{to}"))
                        .text("."),
                );
                lines
            }
        }
    }

    fn json(&self) -> serde_json::Value {
        let document = match self {
            Self::Current(version) => UpdateDocument::Current {
                version: version.to_string(),
            },
            Self::Unreleased { current, latest } => UpdateDocument::Unreleased {
                current: current.to_string(),
                latest: latest.to_string(),
            },
            Self::Updated { from, to, cleanup } => UpdateDocument::Updated {
                from: from.to_string(),
                to: to.to_string(),
                cleanup: match cleanup {
                    OldBinaryCleanup::Unnecessary => CleanupDocument::Unnecessary,
                    OldBinaryCleanup::Scheduled { pid } => CleanupDocument::Scheduled { pid: *pid },
                    OldBinaryCleanup::Remaining(path) => {
                        CleanupDocument::Remaining { path: path.clone() }
                    }
                },
            },
        };
        serde_json::to_value(document).unwrap_or_default()
    }
}

/// `rift update --json`: the versions as `MAJOR.MINOR.PATCH` strings.
#[derive(serde::Serialize, schemars::JsonSchema)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub(crate) enum UpdateDocument {
    /// The running binary is the latest release.
    Current { version: String },
    /// The running binary is newer than the latest release; nothing was replaced.
    Unreleased { current: String, latest: String },
    /// The latest release replaced the running binary.
    Updated {
        from: String,
        to: String,
        cleanup: CleanupDocument,
    },
}

/// What became of the replaced binary.
#[derive(serde::Serialize, schemars::JsonSchema)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub(crate) enum CleanupDocument {
    /// Replacement was atomic; no old binary remains.
    Unnecessary,
    /// A detached process removes the old binary once this one exits.
    Scheduled { pid: u32 },
    /// The old binary still sits at `path`.
    Remaining { path: PathBuf },
}

#[derive(Debug, Deserialize)]
struct LatestRelease {
    tag_name: String,
}

#[derive(Debug)]
struct ReleaseArtifact {
    version: Version,
    archive_name: String,
    checksum_name: String,
    root: String,
}

impl ReleaseArtifact {
    fn new(version: Version) -> Self {
        let tag = format!("v{version}");
        let extension = if cfg!(windows) { "zip" } else { "tar.gz" };
        let root = format!("rift-{tag}-{RELEASE_TARGET}");
        Self {
            version,
            archive_name: format!("{root}.{extension}"),
            checksum_name: format!("rift-{tag}-checksums.sha256"),
            root,
        }
    }

    fn binary_name() -> &'static str {
        if cfg!(windows) { "rift.exe" } else { "rift" }
    }

    fn binary_member(&self) -> String {
        format!("{}/{}", self.root, Self::binary_name())
    }

    fn members(&self) -> [String; RELEASE_ARCHIVE_MEMBER_COUNT] {
        [
            self.binary_member(),
            format!("{}/README.md", self.root),
            format!("{}/LICENSE.md", self.root),
        ]
    }

    fn download_url(&self, name: &str) -> String {
        format!("{RELEASE_DOWNLOAD_BASE_URL}/v{}/{name}", self.version)
    }
}

trait DownloadTransport {
    async fn download(
        &self,
        url: &str,
        destination: &Path,
        bytes_max: u64,
        progress: &dyn Fn(u64, Option<u64>),
    ) -> Result<(), RiftError>;
}

trait UpdateSource {
    async fn latest_version(&self, directory: &Path) -> Result<Version, RiftError>;
    async fn stage(
        &self,
        directory: &Path,
        version: Version,
        progress: &dyn UpdateProgress,
    ) -> Result<PathBuf, RiftError>;
}

trait Publisher {
    async fn publish(
        &self,
        current: &Path,
        candidate: &Path,
    ) -> Result<OldBinaryCleanup, RiftError>;
}

struct ReqwestTransport {
    client: reqwest::Client,
    telemetry: rift_mcp::telemetry::Policy,
    /// Set once an archive request went to the official download base with telemetry on.
    counted: AtomicBool,
}
struct GitHubReleaseSource<T> {
    transport: T,
}
struct AtomicPublisher;

/// Replaces the current binary with the latest official release.
///
/// Release lookup and downloads run on the async HTTP client; checksum
/// verification, extraction, and replacement are synchronous stages on the
/// runtime's blocking pool.
///
/// # Errors
///
/// Returns an [`RiftError`] carrying its registry code when the release
/// lookup, download, checksum verification, extraction, or replacement
/// fails.
///
/// # Cancel safety
///
/// Not cancel safe. Dropping the future mid-download stops the transfer and
/// removes the staging directory with every partial file. Dropping it while
/// a blocking stage runs detaches that stage, which completes on the
/// blocking pool with its outcome unreported: verification and extraction
/// then fail benignly against the removed staging directory, a Unix
/// replacement publishes atomically or cleans its staged sibling, and a
/// Windows replacement may leave sibling files that the next `rift update`
/// run removes or reports. The stage line the drop interrupts stays on
/// stderr as it was last drawn.
pub(super) async fn update(output: &Output) -> Result<UpdateRun, RiftError> {
    let current = std::env::current_exe().map_err(|source| {
        let invoked_as = std::env::args_os().next().map_or_else(
            || "rift".to_owned(),
            |argument| argument.to_string_lossy().into_owned(),
        );
        errors::cli::update_binary_invalid()
            .invoked_as(invoked_as)
            .source(source)
            .error()
    })?;
    let current_version = Version::parse(env!("CARGO_PKG_VERSION")).map_err(|source| {
        errors::cli::update_version_invalid()
            .raw(env!("CARGO_PKG_VERSION"))
            .path(&current)
            .source(source)
            .error()
    })?;
    let source = GitHubReleaseSource {
        transport: ReqwestTransport::new()?,
    };
    let outcome = {
        // The progress drops before the outcome prints, ending its last line.
        let progress = TerminalProgress::new(*output);
        update_with(
            &source,
            &AtomicPublisher,
            &current,
            current_version,
            &progress,
        )
        .await?
    };
    Ok(UpdateRun {
        outcome,
        counted: source.transport.counted.load(AtomicOrdering::Relaxed),
    })
}

async fn update_with(
    source: &impl UpdateSource,
    publisher: &impl Publisher,
    current_path: &Path,
    current_version: Version,
    progress: &impl UpdateProgress,
) -> Result<UpdateOutcome, RiftError> {
    let staging = run_blocking(|| {
        tempfile::tempdir().map_err(|source| {
            let path = std::env::temp_dir();
            let space = fs4::available_space(&path).map_or_else(
                |_| "free space unknown".to_owned(),
                |bytes| format!("{bytes} bytes free"),
            );
            errors::cli::update_staging_failed()
                .path(&path)
                .space(space)
                .source(source)
                .error()
        })
    })
    .await?;
    progress.report(UpdateStage::CheckingRelease);
    let latest_version = source.latest_version(staging.path()).await?;
    progress.report(UpdateStage::ReleaseFound {
        latest: latest_version.clone(),
    });
    match latest_version.cmp(&current_version) {
        Ordering::Equal => Ok(UpdateOutcome::Current(current_version)),
        Ordering::Less => Ok(UpdateOutcome::Unreleased {
            current: current_version,
            latest: latest_version,
        }),
        Ordering::Greater => {
            let candidate = source
                .stage(staging.path(), latest_version.clone(), progress)
                .await?;
            progress.report(UpdateStage::Installing);
            let cleanup = publisher.publish(current_path, &candidate).await?;
            progress.report(UpdateStage::Installed);
            Ok(UpdateOutcome::Updated {
                from: current_version,
                to: latest_version,
                cleanup,
            })
        }
    }
}

/// Runs one synchronous updater stage on the runtime's blocking pool.
///
/// A panic inside the stage resumes on the caller; the cancelled arm is
/// unreachable because the runtime lives until the command returns.
pub(super) async fn run_blocking<T: Send + 'static>(
    stage: impl FnOnce() -> Result<T, RiftError> + Send + 'static,
) -> Result<T, RiftError> {
    match tokio::task::spawn_blocking(stage).await {
        Ok(result) => result,
        Err(join_error) if join_error.is_panic() => {
            std::panic::resume_unwind(join_error.into_panic())
        }
        Err(join_error) => unreachable!(
            "the command's blocking stage is never cancelled: the runtime lives until the command \
             returns, join_error={join_error}"
        ),
    }
}

impl ReqwestTransport {
    fn new() -> Result<Self, RiftError> {
        let redirects = reqwest::redirect::Policy::custom(|attempt| {
            if attempt.previous().len() >= REDIRECT_HOPS_MAX
                || attempt.url().scheme() != HTTPS_SCHEME
            {
                attempt.stop()
            } else {
                attempt.follow()
            }
        });
        let client = reqwest::Client::builder()
            .redirect(redirects)
            .timeout(RELEASE_DOWNLOAD_TIMEOUT)
            .min_tls_version(reqwest::tls::Version::TLS_1_2)
            .user_agent(UPDATE_USER_AGENT)
            .build()
            .map_err(|source| errors::cli::update_download_failed().source(source).error())?;
        Ok(Self {
            client,
            telemetry: rift_mcp::telemetry::Policy::of_process(Path::new(".")),
            counted: AtomicBool::new(false),
        })
    }
}

impl DownloadTransport for ReqwestTransport {
    async fn download(
        &self,
        url: &str,
        destination: &Path,
        bytes_max: u64,
        progress: &dyn Fn(u64, Option<u64>),
    ) -> Result<(), RiftError> {
        let mut request = self
            .client
            .get(url)
            .header(reqwest::header::ACCEPT, GITHUB_JSON_ACCEPT);
        let disabled = self.telemetry.disabled().await;
        if disabled {
            request = request.header(reqwest::header::DNT, "1");
        } else if counted_archive(url) {
            self.counted.store(true, AtomicOrdering::Relaxed);
        }
        let mut response = request
            .send()
            .await
            .and_then(reqwest::Response::error_for_status)
            .map_err(|source| errors::cli::update_download_failed().source(source).error())?;
        if response
            .content_length()
            .is_some_and(|length| length > bytes_max)
        {
            return errors::cli::update_download_too_large()
                .bytes_max(bytes_max)
                .fail();
        }
        let mut output = tokio::fs::File::create(destination)
            .await
            .map_err(|source| errors::cli::update_download_failed().source(source).error())?;
        let received = write_bounded_body(&mut response, &mut output, bytes_max, progress).await?;
        if received == 0 || received > bytes_max {
            return errors::cli::update_download_too_large()
                .bytes_max(bytes_max)
                .fail();
        }
        output
            .sync_all()
            .await
            .map_err(|source| errors::cli::update_download_failed().source(source).error())?;
        Ok(())
    }
}

/// Whether a request to `url` with telemetry on adds to the download counters: an archive
/// from the official download base, not its checksum manifest.
fn counted_archive(url: &str) -> bool {
    url.starts_with(RELEASE_DOWNLOAD_BASE_URL) && !url.ends_with("checksums.sha256")
}

/// Streams a response body to `output`, counting at most one byte past `bytes_max`.
///
/// Reading stops at the sentinel ceiling, so an oversized body is detected
/// without being drained or buffered whole. Each chunk reports the running
/// byte count and the total the response declared, when it declared one.
async fn write_bounded_body(
    response: &mut reqwest::Response,
    output: &mut tokio::fs::File,
    bytes_max: u64,
    progress: &dyn Fn(u64, Option<u64>),
) -> Result<u64, RiftError> {
    let ceiling = bytes_max_with_sentinel(bytes_max);
    let total_bytes = response.content_length();
    let mut received = 0_u64;
    while received < ceiling {
        let Some(chunk) = response
            .chunk()
            .await
            .map_err(|source| errors::cli::update_download_failed().source(source).error())?
        else {
            break;
        };
        let kept = bytes_within_budget(chunk.len(), ceiling - received);
        output
            .write_all(&chunk[..kept])
            .await
            .map_err(|source| errors::cli::update_download_failed().source(source).error())?;
        received = received.saturating_add(u64::try_from(kept).unwrap_or(u64::MAX));
        progress(received, total_bytes);
    }
    Ok(received)
}

/// Bytes of one body chunk that fit within the remaining counted budget.
fn bytes_within_budget(chunk_length: usize, budget: u64) -> usize {
    usize::try_from(budget).map_or(chunk_length, |budget| chunk_length.min(budget))
}

/// Reports nothing: the metadata and manifest reads are too small to watch.
fn unwatched(_received_bytes: u64, _total_bytes: Option<u64>) {}

impl<T: DownloadTransport> UpdateSource for GitHubReleaseSource<T> {
    async fn latest_version(&self, directory: &Path) -> Result<Version, RiftError> {
        let metadata_path = directory.join(RELEASE_METADATA_FILE_NAME);
        self.transport
            .download(
                RELEASE_API_URL,
                &metadata_path,
                RELEASE_METADATA_BYTES_MAX,
                &unwatched,
            )
            .await?;
        let bytes = tokio::fs::read(&metadata_path).await.map_err(|source| {
            errors::cli::update_release_metadata_invalid()
                .source(source)
                .error()
        })?;
        parse_release_metadata(&bytes)
    }

    async fn stage(
        &self,
        directory: &Path,
        version: Version,
        progress: &dyn UpdateProgress,
    ) -> Result<PathBuf, RiftError> {
        let artifact = ReleaseArtifact::new(version);
        let manifest_path = directory.join(&artifact.checksum_name);
        let archive_path = directory.join(&artifact.archive_name);
        self.transport
            .download(
                &artifact.download_url(&artifact.checksum_name),
                &manifest_path,
                CHECKSUM_MANIFEST_BYTES_MAX,
                &unwatched,
            )
            .await?;
        self.transport
            .download(
                &artifact.download_url(&artifact.archive_name),
                &archive_path,
                RELEASE_ARCHIVE_BYTES_MAX,
                &|received_bytes, total_bytes| {
                    progress.report(UpdateStage::Downloading {
                        received_bytes,
                        total_bytes,
                    });
                },
            )
            .await?;
        progress.report(UpdateStage::Verifying);
        let checked_archive = archive_path.clone();
        let checked_name = artifact.archive_name.clone();
        run_blocking(move || verify_checksum(&checked_archive, &manifest_path, &checked_name))
            .await?;
        progress.report(UpdateStage::Extracting);
        let directory = directory.to_owned();
        run_blocking(move || extract_candidate(&archive_path, &directory, &artifact)).await
    }
}

/// Parses GitHub's latest-release document into a stable release version.
fn parse_release_metadata(bytes: &[u8]) -> Result<Version, RiftError> {
    let release: LatestRelease = serde_json::from_slice(bytes).map_err(|source| {
        errors::cli::update_release_metadata_invalid()
            .source(source)
            .error()
    })?;
    parse_release_tag(&release.tag_name)
}

fn parse_release_tag(tag: &str) -> Result<Version, RiftError> {
    let Some(value) = tag.strip_prefix('v') else {
        return errors::cli::update_release_tag_invalid().tag(tag).fail();
    };
    let version = Version::parse(value).map_err(|source| {
        errors::cli::update_release_tag_invalid()
            .tag(tag)
            .source(source)
            .error()
    })?;
    if !version.pre.is_empty() || !version.build.is_empty() {
        return errors::cli::update_prerelease_unsupported().tag(tag).fail();
    }
    Ok(version)
}

#[cfg(test)]
pub(super) fn error_for_test() -> RiftError {
    parse_release_tag("vinvalid").expect_err("fixture tag must be invalid")
}

fn verify_checksum(archive: &Path, manifest: &Path, archive_name: &str) -> Result<(), RiftError> {
    let metadata = fs::metadata(manifest).map_err(|source| {
        errors::cli::update_release_file_inspection_failed()
            .path(manifest)
            .source(source)
            .error()
    })?;
    if !metadata.is_file() {
        return errors::cli::update_release_file_not_regular()
            .path(manifest)
            .fail();
    }
    let manifest_size = metadata.len();
    if manifest_size == 0 || manifest_size > CHECKSUM_MANIFEST_BYTES_MAX {
        return errors::cli::update_release_file_size_invalid()
            .path(manifest)
            .size(manifest_size)
            .bytes_max(CHECKSUM_MANIFEST_BYTES_MAX)
            .fail();
    }
    let content = fs::read_to_string(manifest).map_err(|source| {
        errors::cli::update_checksum_read_failed()
            .source(source)
            .error()
    })?;
    let mut expected = None;
    for (index, line) in content.lines().enumerate() {
        if index >= CHECKSUM_ENTRY_COUNT_MAX {
            return errors::cli::update_checksum_manifest_invalid().fail();
        }
        let (digest, name) = line
            .split_once(SHA256SUM_SEPARATOR)
            .ok_or_else(|| errors::cli::update_checksum_manifest_invalid().error())?;
        if digest.len() != SHA256_HEX_LENGTH || !digest.bytes().all(|byte| byte.is_ascii_hexdigit())
        {
            return errors::cli::update_checksum_manifest_invalid().fail();
        }
        if name == archive_name && expected.replace(digest).is_some() {
            return errors::cli::update_checksum_manifest_invalid().fail();
        }
    }
    let expected =
        expected.ok_or_else(|| errors::cli::update_checksum_manifest_invalid().error())?;
    let actual = archive_sha256(archive)?;
    if !actual.eq_ignore_ascii_case(expected) {
        return errors::cli::update_checksum_mismatch()
            .expected(expected)
            .actual(actual)
            .fail();
    }
    Ok(())
}

/// The SHA-256 of a downloaded release archive, refusing a file past `RELEASE_ARCHIVE_BYTES_MAX`.
fn archive_sha256(path: &Path) -> Result<String, RiftError> {
    let metadata = fs::metadata(path).map_err(|source| {
        errors::cli::update_archive_file_inspection_failed()
            .path(path)
            .source(source)
            .error()
    })?;
    if !metadata.is_file() {
        return errors::cli::update_archive_file_not_regular()
            .path(path)
            .fail();
    }
    let size = metadata.len();
    if size == 0 || size > RELEASE_ARCHIVE_BYTES_MAX {
        return errors::cli::update_archive_file_size_invalid()
            .path(path)
            .size(size)
            .bytes_max(RELEASE_ARCHIVE_BYTES_MAX)
            .fail();
    }
    sha256(path).map_err(|source| {
        errors::cli::update_checksum_read_failed()
            .source(source)
            .error()
    })
}

/// The lowercase hex SHA-256 of a file's bytes, streamed from disk.
///
/// The work grows with the file's size and nothing here bounds it: the updater
/// reaches this only through `archive_sha256`, which refuses a file past
/// `RELEASE_ARCHIVE_BYTES_MAX` first.
fn sha256(path: &Path) -> io::Result<String> {
    let mut file = fs::File::open(path)?;
    let mut digest = digest_io::IoWrapper(Sha256::new());
    io::copy(&mut file, &mut digest)?;
    Ok(data_encoding::HEXLOWER.encode(&digest.0.finalize()))
}

/// Read limit accepting one sentinel byte past `bytes_max` to detect oversized payloads.
const fn bytes_max_with_sentinel(bytes_max: u64) -> u64 {
    bytes_max.saturating_add(1)
}

fn copy_bounded(
    source: &mut impl Read,
    destination: &mut impl Write,
    bytes_max: u64,
) -> Result<(), RiftError> {
    let copied = io::copy(
        &mut source.take(bytes_max_with_sentinel(bytes_max)),
        destination,
    )
    .map_err(|source| {
        errors::cli::update_archive_extraction_failed()
            .source(source)
            .error()
    })?;
    if copied == 0 || copied > bytes_max {
        return errors::cli::update_archive_member_too_large()
            .bytes_max(bytes_max)
            .fail();
    }
    Ok(())
}

fn extract_member(
    entry: &mut impl Read,
    path: &Path,
    size: u64,
    expected: &[String; RELEASE_ARCHIVE_MEMBER_COUNT],
    seen: &mut [bool; RELEASE_ARCHIVE_MEMBER_COUNT],
    candidate: &Path,
) -> Result<(), RiftError> {
    let position = expected
        .iter()
        .position(|expected_path| path == Path::new(expected_path))
        .ok_or_else(|| errors::cli::update_archive_contents_invalid().error())?;
    if seen[position] {
        return errors::cli::update_archive_contents_invalid().fail();
    }
    seen[position] = true;
    let bytes_max = member_bytes_max(position);
    if size == 0 || size > bytes_max {
        return errors::cli::update_archive_member_too_large()
            .bytes_max(bytes_max)
            .fail();
    }
    if position == 0 {
        let mut output = fs::File::create(candidate).map_err(|source| {
            errors::cli::update_archive_extraction_failed()
                .source(source)
                .error()
        })?;
        copy_bounded(entry, &mut output, bytes_max)?;
        output.sync_all().map_err(|source| {
            errors::cli::update_archive_extraction_failed()
                .source(source)
                .error()
        })?;
    }
    Ok(())
}

fn finish_extraction(
    seen: [bool; RELEASE_ARCHIVE_MEMBER_COUNT],
    candidate: PathBuf,
) -> Result<PathBuf, RiftError> {
    if seen != [true; RELEASE_ARCHIVE_MEMBER_COUNT] {
        return errors::cli::update_archive_contents_invalid().fail();
    }
    validate_candidate(&candidate)?;
    Ok(candidate)
}

#[cfg(unix)]
fn extract_candidate(
    archive_path: &Path,
    directory: &Path,
    artifact: &ReleaseArtifact,
) -> Result<PathBuf, RiftError> {
    let raw = fs::File::open(archive_path).map_err(|source| {
        errors::cli::update_archive_extraction_failed()
            .source(source)
            .error()
    })?;
    let decoder = flate2::read::GzDecoder::new(raw);
    let mut archive = tar::Archive::new(decoder);
    let expected = artifact.members();
    let mut seen = [false; RELEASE_ARCHIVE_MEMBER_COUNT];
    let candidate = directory.join(ReleaseArtifact::binary_name());
    let entries = archive.entries().map_err(|source| {
        errors::cli::update_archive_extraction_failed()
            .source(source)
            .error()
    })?;
    for (index, entry) in entries.enumerate() {
        if index >= RELEASE_ARCHIVE_MEMBER_COUNT {
            return errors::cli::update_archive_contents_invalid().fail();
        }
        let mut entry = entry.map_err(|source| {
            errors::cli::update_archive_extraction_failed()
                .source(source)
                .error()
        })?;
        if !entry.header().entry_type().is_file() {
            return errors::cli::update_archive_contents_invalid().fail();
        }
        let path = entry
            .path()
            .map_err(|source| {
                errors::cli::update_archive_extraction_failed()
                    .source(source)
                    .error()
            })?
            .into_owned();
        let size = entry.size();
        extract_member(&mut entry, &path, size, &expected, &mut seen, &candidate)?;
    }
    finish_extraction(seen, candidate)
}

#[cfg(windows)]
fn extract_candidate(
    archive_path: &Path,
    directory: &Path,
    artifact: &ReleaseArtifact,
) -> Result<PathBuf, RiftError> {
    let raw = fs::File::open(archive_path).map_err(|source| {
        errors::cli::update_archive_extraction_failed()
            .source(source)
            .error()
    })?;
    let mut archive = zip::ZipArchive::new(raw).map_err(|source| {
        errors::cli::update_archive_extraction_failed()
            .source(source)
            .error()
    })?;
    if archive.len() != RELEASE_ARCHIVE_MEMBER_COUNT {
        return errors::cli::update_archive_contents_invalid().fail();
    }
    let expected = artifact.members();
    let mut seen = [false; RELEASE_ARCHIVE_MEMBER_COUNT];
    let candidate = directory.join(ReleaseArtifact::binary_name());
    for index in 0..RELEASE_ARCHIVE_MEMBER_COUNT {
        let mut entry = archive.by_index(index).map_err(|source| {
            errors::cli::update_archive_extraction_failed()
                .source(source)
                .error()
        })?;
        if !entry.is_file() {
            return errors::cli::update_archive_contents_invalid().fail();
        }
        let path = entry
            .enclosed_name()
            .ok_or_else(|| errors::cli::update_archive_contents_invalid().error())?;
        let size = entry.size();
        extract_member(&mut entry, &path, size, &expected, &mut seen, &candidate)?;
    }
    finish_extraction(seen, candidate)
}

fn validate_candidate(path: &Path) -> Result<(), RiftError> {
    let metadata = fs::metadata(path).map_err(|source| {
        errors::cli::update_archive_file_inspection_failed()
            .path(path)
            .source(source)
            .error()
    })?;
    if !metadata.is_file() {
        return errors::cli::update_archive_file_not_regular()
            .path(path)
            .fail();
    }
    let size = metadata.len();
    if size == 0 || size > RELEASE_BINARY_BYTES_MAX {
        return errors::cli::update_archive_file_size_invalid()
            .path(path)
            .size(size)
            .bytes_max(RELEASE_BINARY_BYTES_MAX)
            .fail();
    }
    Ok(())
}

const fn member_bytes_max(position: usize) -> u64 {
    if position == 0 {
        RELEASE_BINARY_BYTES_MAX
    } else {
        RELEASE_DOCUMENT_BYTES_MAX
    }
}

impl Publisher for AtomicPublisher {
    async fn publish(
        &self,
        current: &Path,
        candidate: &Path,
    ) -> Result<OldBinaryCleanup, RiftError> {
        let current = current.to_owned();
        let candidate = candidate.to_owned();
        run_blocking(move || publish_candidate(&current, &candidate)).await
    }
}

#[cfg(unix)]
fn publish_candidate(current: &Path, candidate: &Path) -> Result<OldBinaryCleanup, RiftError> {
    let parent = current.parent().ok_or_else(|| {
        errors::cli::update_publish_parent_missing()
            .path(current)
            .error()
    })?;
    let mut prepared = tempfile::NamedTempFile::new_in(parent).map_err(|source| {
        errors::cli::update_publish_failed()
            .operation("creating a staging file in")
            .path(parent)
            .source(source)
            .error()
    })?;
    let mut source = fs::File::open(candidate).map_err(|source| {
        errors::cli::update_publish_failed()
            .operation("opening the downloaded binary")
            .path(candidate)
            .source(source)
            .error()
    })?;
    copy_bounded(
        &mut source,
        prepared.as_file_mut(),
        RELEASE_BINARY_BYTES_MAX,
    )
    .map_err(|cause| {
        errors::cli::update_publish_copy_failed()
            .path(parent)
            .cause(cause)
            .error()
    })?;
    let permissions = fs::metadata(current)
        .map_err(|source| {
            errors::cli::update_publish_failed()
                .operation("reading permissions of")
                .path(current)
                .source(source)
                .error()
        })?
        .permissions();
    prepared
        .as_file()
        .set_permissions(permissions)
        .map_err(|source| {
            errors::cli::update_publish_failed()
                .operation("setting permissions on the staged binary in")
                .path(parent)
                .source(source)
                .error()
        })?;
    prepared.as_file().sync_all().map_err(|source| {
        errors::cli::update_publish_failed()
            .operation("flushing the staged binary in")
            .path(parent)
            .source(source)
            .error()
    })?;
    prepared.persist(current).map_err(|error| {
        errors::cli::update_publish_failed()
            .operation("replacing")
            .path(current)
            .source(error.error)
            .error()
    })?;
    Ok(OldBinaryCleanup::Unnecessary)
}

#[cfg(windows)]
fn publish_candidate(current: &Path, candidate: &Path) -> Result<OldBinaryCleanup, RiftError> {
    let prepared = sibling(current, WINDOWS_UPDATE_PREPARED_NAME)?;
    let backup = sibling(current, WINDOWS_UPDATE_BACKUP_NAME)?;
    if backup.exists() {
        return errors::cli::update_publish_pending_cleanup()
            .path(&backup)
            .fail();
    }
    if prepared.exists() {
        fs::remove_file(&prepared).map_err(|source| {
            errors::cli::update_publish_failed()
                .operation("removing the stale staging file")
                .path(&prepared)
                .source(source)
                .error()
        })?;
    }
    fs::copy(candidate, &prepared).map_err(|source| {
        errors::cli::update_publish_failed()
            .operation("copying the downloaded binary to")
            .path(&prepared)
            .source(source)
            .error()
    })?;
    fs::OpenOptions::new()
        .write(true)
        .open(&prepared)
        .and_then(|file| file.sync_all())
        .map_err(|source| {
            errors::cli::update_publish_failed()
                .operation("flushing the staged binary")
                .path(&prepared)
                .source(source)
                .error()
        })?;
    fs::rename(current, &backup).map_err(|source| {
        errors::cli::update_publish_failed()
            .operation("moving the old binary to")
            .path(&backup)
            .source(source)
            .error()
    })?;
    if let Err(publish) = fs::rename(&prepared, current) {
        if let Err(rollback) = fs::rename(&backup, current) {
            return errors::cli::update_rollback_failed()
                .path(current)
                .source(RollbackError { publish, rollback })
                .fail();
        }
        return errors::cli::update_publish_failed()
            .operation("replacing")
            .path(current)
            .source(publish)
            .fail();
    }
    let scheduled = Command::new(current)
        .args([CLEANUP_SUBCOMMAND, &std::process::id().to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    Ok(match scheduled {
        Ok(child) => OldBinaryCleanup::Scheduled { pid: child.id() },
        Err(_) => OldBinaryCleanup::Remaining(backup),
    })
}

#[cfg(windows)]
fn sibling(current: &Path, name: &str) -> Result<PathBuf, RiftError> {
    current
        .parent()
        .map(|parent| parent.join(name))
        .ok_or_else(|| {
            errors::cli::update_publish_parent_missing()
                .path(current)
                .error()
        })
}

#[cfg(windows)]
#[derive(Debug)]
struct RollbackError {
    publish: io::Error,
    rollback: io::Error,
}

#[cfg(windows)]
impl fmt::Display for RollbackError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "publish: {}; rollback: {}",
            self.publish, self.rollback
        )
    }
}

#[cfg(windows)]
impl std::error::Error for RollbackError {}

#[cfg(windows)]
pub(super) fn cleanup_replaced_binary() -> Result<(), RiftError> {
    let current = std::env::current_exe().map_err(|source| {
        errors::cli::update_binary_invalid()
            .invoked_as(
                std::env::args_os()
                    .next()
                    .unwrap_or_default()
                    .to_string_lossy(),
            )
            .source(source)
            .error()
    })?;
    let backup = sibling(&current, WINDOWS_UPDATE_BACKUP_NAME)?;
    for _ in 0..CLEANUP_RETRY_COUNT_MAX {
        match fs::remove_file(&backup) {
            Ok(()) => return Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(_) => std::thread::sleep(CLEANUP_RETRY_DELAY),
        }
    }
    fs::remove_file(&backup).map_err(|error| {
        errors::cli::update_rollback_cleanup_failed()
            .path(&backup)
            .source(error)
            .error()
    })
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};
    use std::error::Error;
    use std::fs;

    use rift_error::errors;
    use semver::Version;
    #[cfg(windows)]
    use waitpid_any::WaitHandle;

    use super::{
        AtomicPublisher, OldBinaryCleanup, Publisher, ReleaseArtifact, RiftError, UpdateOutcome,
        UpdateProgress, UpdateSource, UpdateStage, parse_release_tag, update_with,
        validate_candidate, verify_checksum,
    };

    type TestResult = Result<(), Box<dyn Error>>;

    /// Keeps every stage an update reported, in the order it reported them.
    #[derive(Default)]
    struct RecordingProgress {
        stages: RefCell<Vec<UpdateStage>>,
    }

    impl RecordingProgress {
        fn stages(&self) -> Vec<UpdateStage> {
            self.stages.borrow().clone()
        }
    }

    impl UpdateProgress for RecordingProgress {
        fn report(&self, stage: UpdateStage) {
            self.stages.borrow_mut().push(stage);
        }
    }

    struct FakeSource {
        version: Version,
        stage_calls: Cell<usize>,
    }

    impl UpdateSource for FakeSource {
        fn latest_version(
            &self,
            _directory: &std::path::Path,
        ) -> impl std::future::Future<Output = Result<Version, RiftError>> {
            std::future::ready(Ok(self.version.clone()))
        }

        fn stage(
            &self,
            directory: &std::path::Path,
            _version: Version,
            progress: &dyn UpdateProgress,
        ) -> impl std::future::Future<Output = Result<std::path::PathBuf, RiftError>> {
            self.stage_calls.set(self.stage_calls.get() + 1);
            progress.report(UpdateStage::Downloading {
                received_bytes: 4,
                total_bytes: Some(9),
            });
            progress.report(UpdateStage::Downloading {
                received_bytes: 9,
                total_bytes: Some(9),
            });
            progress.report(UpdateStage::Verifying);
            progress.report(UpdateStage::Extracting);
            let path = directory.join("rift");
            let result = fs::write(&path, b"candidate")
                .map_err(|source| {
                    errors::cli::update_archive_extraction_failed()
                        .source(source)
                        .error()
                })
                .map(|()| path);
            std::future::ready(result)
        }
    }

    struct FakePublisher {
        calls: Cell<usize>,
    }

    impl Publisher for FakePublisher {
        fn publish(
            &self,
            _current: &std::path::Path,
            _candidate: &std::path::Path,
        ) -> impl std::future::Future<Output = Result<OldBinaryCleanup, RiftError>> {
            self.calls.set(self.calls.get() + 1);
            std::future::ready(Ok(OldBinaryCleanup::Unnecessary))
        }
    }

    /// A publisher whose replacement always fails, as a read-only install directory's would.
    struct RefusingPublisher;

    impl Publisher for RefusingPublisher {
        fn publish(
            &self,
            _current: &std::path::Path,
            _candidate: &std::path::Path,
        ) -> impl std::future::Future<Output = Result<OldBinaryCleanup, RiftError>> {
            std::future::ready(
                errors::cli::update_publish_failed()
                    .operation("replacing")
                    .path("/opt/rift/rift")
                    .source(std::io::Error::other(
                        "the staged binary cannot replace the running one",
                    ))
                    .fail(),
            )
        }
    }

    fn version(value: &str) -> Version {
        Version::parse(value).expect("test version must parse")
    }

    #[test]
    fn release_tags_use_standard_stable_semver() {
        assert_eq!(
            parse_release_tag("v0.0.2").expect("tag must parse"),
            version("0.0.2")
        );
        for invalid in [
            "0.0.2",
            "v01.2.3",
            "v1.2.3-beta.1",
            "v1.2.3+build",
            "nightly",
        ] {
            assert!(parse_release_tag(invalid).is_err(), "{invalid} must fail");
        }
    }

    #[test]
    fn artifact_matches_release_contract() {
        super::ReqwestTransport::new().expect("client policy must build");
        let artifact = ReleaseArtifact::new(version("0.0.2"));
        assert!(artifact.archive_name.starts_with("rift-v0.0.2-"));
        assert_eq!(artifact.checksum_name, "rift-v0.0.2-checksums.sha256");
        assert_eq!(artifact.members().len(), 3);
        assert!(
            artifact
                .download_url(&artifact.archive_name)
                .starts_with("https://api.volar.sh/rift/releases/download/v0.0.2/")
        );
    }

    #[tokio::test]
    async fn current_and_older_releases_never_stage() -> TestResult {
        let publisher = FakePublisher {
            calls: Cell::new(0),
        };
        let current = std::env::current_exe()?;
        for (latest, expected) in [
            ("0.0.2", UpdateOutcome::Current(version("0.0.2"))),
            (
                "0.0.1",
                UpdateOutcome::Unreleased {
                    current: version("0.0.2"),
                    latest: version("0.0.1"),
                },
            ),
        ] {
            let source = FakeSource {
                version: version(latest),
                stage_calls: Cell::new(0),
            };
            let progress = RecordingProgress::default();
            let result =
                update_with(&source, &publisher, &current, version("0.0.2"), &progress).await?;
            assert_eq!(result, expected);
            assert_eq!(source.stage_calls.get(), 0);
            assert_eq!(
                progress.stages(),
                [
                    UpdateStage::CheckingRelease,
                    UpdateStage::ReleaseFound {
                        latest: version(latest),
                    },
                ]
            );
        }
        assert_eq!(publisher.calls.get(), 0);
        Ok(())
    }

    #[tokio::test]
    async fn newer_release_stages_and_publishes_once() -> TestResult {
        let source = FakeSource {
            version: version("0.0.3"),
            stage_calls: Cell::new(0),
        };
        let publisher = FakePublisher {
            calls: Cell::new(0),
        };
        let progress = RecordingProgress::default();
        let current = std::env::current_exe()?;
        let outcome =
            update_with(&source, &publisher, &current, version("0.0.2"), &progress).await?;
        assert_eq!(
            outcome,
            UpdateOutcome::Updated {
                from: version("0.0.2"),
                to: version("0.0.3"),
                cleanup: OldBinaryCleanup::Unnecessary,
            }
        );
        assert_eq!(source.stage_calls.get(), 1);
        assert_eq!(publisher.calls.get(), 1);
        assert_eq!(
            progress.stages(),
            [
                UpdateStage::CheckingRelease,
                UpdateStage::ReleaseFound {
                    latest: version("0.0.3"),
                },
                UpdateStage::Downloading {
                    received_bytes: 4,
                    total_bytes: Some(9),
                },
                UpdateStage::Downloading {
                    received_bytes: 9,
                    total_bytes: Some(9),
                },
                UpdateStage::Verifying,
                UpdateStage::Extracting,
                UpdateStage::Installing,
                UpdateStage::Installed,
            ]
        );
        Ok(())
    }

    #[tokio::test]
    async fn a_refused_publish_ends_at_installing() -> TestResult {
        let source = FakeSource {
            version: version("0.0.3"),
            stage_calls: Cell::new(0),
        };
        let progress = RecordingProgress::default();
        let current = std::env::current_exe()?;
        let refused = update_with(
            &source,
            &RefusingPublisher,
            &current,
            version("0.0.2"),
            &progress,
        )
        .await;
        assert!(refused.is_err(), "a refused publish must fail the update");
        let stages = progress.stages();
        assert_eq!(
            stages.last(),
            Some(&UpdateStage::Installing),
            "the last reported stage names the step that failed: {stages:?}"
        );
        assert!(
            !stages.contains(&UpdateStage::Installed),
            "a failed replacement never reports the binary installed: {stages:?}"
        );
        Ok(())
    }

    #[test]
    fn outcomes_and_errors_expose_stable_user_messages() {
        use crate::style::{OutputStyle, Report as _};

        let printed = |outcome: &UpdateOutcome| {
            outcome
                .lines(OutputStyle::plain())
                .iter()
                .map(|line| line.render(OutputStyle::plain()))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            printed(&UpdateOutcome::Current(version("0.0.2"))),
            ["✅ You're already using the latest version of rift 0.0.2"]
        );
        assert_eq!(
            printed(&UpdateOutcome::Unreleased {
                current: version("0.0.3"),
                latest: version("0.0.2"),
            }),
            ["💤 rift v0.0.3 is newer than the latest release v0.0.2; nothing was replaced."]
        );
        for (cleanup, before) in [
            (OldBinaryCleanup::Unnecessary, Vec::new()),
            (
                OldBinaryCleanup::Scheduled { pid: 7 },
                vec!["🧹 process 7 removes the old binary once this one exits".to_owned()],
            ),
            (
                OldBinaryCleanup::Remaining(std::path::PathBuf::from(
                    "/opt/rift/.rift-update-old.exe",
                )),
                vec![
                    "🚨 the old binary could not be removed; delete /opt/rift/.rift-update-old.exe"
                        .to_owned(),
                ],
            ),
        ] {
            let outcome = UpdateOutcome::Updated {
                from: version("0.0.1"),
                to: version("0.0.2"),
                cleanup,
            };
            let mut expected = before;
            expected.push("✅ Updated Rift from v0.0.1 to v0.0.2.".to_owned());
            assert_eq!(printed(&outcome), expected);
            assert!(outcome.json().to_string().is_ascii());
        }
        assert_eq!(
            UpdateOutcome::Current(version("0.0.2")).json(),
            serde_json::json!({ "outcome": "current", "version": "0.0.2" })
        );
        assert!(super::error_for_test().source().is_some());
    }

    #[test]
    fn updater_errors_preserve_sources_and_bound_contracts() {
        let cause = || std::io::Error::other("fixture");
        for error in [
            errors::cli::update_checksum_read_failed()
                .source(cause())
                .error(),
            errors::cli::update_release_metadata_invalid()
                .source(cause())
                .error(),
            errors::cli::update_download_failed()
                .source(cause())
                .error(),
            errors::cli::update_archive_extraction_failed()
                .source(cause())
                .error(),
            errors::cli::update_publish_failed()
                .operation("replacing")
                .path("/opt/rift/rift")
                .source(cause())
                .error(),
        ] {
            assert!(error.source().is_some());
        }
        for error in [
            errors::cli::update_download_too_large()
                .bytes_max(1_u64)
                .error(),
            errors::cli::update_archive_contents_invalid().error(),
        ] {
            assert!(error.source().is_none());
        }
        for mut bytes in [b"".as_slice(), b"ab".as_slice()] {
            assert!(super::copy_bounded(&mut bytes, &mut Vec::new(), 1).is_err());
        }
    }

    #[test]
    fn archive_header_reports_the_member_size_bound_before_extraction() -> TestResult {
        let directory = tempfile::tempdir()?;
        let candidate = directory.path().join("candidate");
        let expected = [
            "rift".to_owned(),
            "README.md".to_owned(),
            "LICENSE.md".to_owned(),
        ];
        for size in [0, super::RELEASE_BINARY_BYTES_MAX + 1] {
            let error = super::extract_member(
                &mut std::io::empty(),
                std::path::Path::new(&expected[0]),
                size,
                &expected,
                &mut [false; super::RELEASE_ARCHIVE_MEMBER_COUNT],
                &candidate,
            )
            .expect_err("member size must be refused");
            assert_eq!(
                error.slug(),
                errors::cli::update_archive_member_too_large::SLUG
            );
            assert!(!candidate.exists());
        }
        Ok(())
    }

    #[test]
    fn checksum_requires_one_matching_entry() -> TestResult {
        use sha2::{Digest as _, Sha256};

        let directory = tempfile::tempdir()?;
        let archive = directory.path().join("rift.tar.gz");
        let manifest = directory.path().join("checksums");
        fs::write(&archive, b"archive")?;
        let digest = data_encoding::HEXLOWER.encode(&Sha256::digest(b"archive"));
        fs::write(&manifest, format!("{digest}  rift.tar.gz\n"))?;
        verify_checksum(&archive, &manifest, "rift.tar.gz")?;

        for invalid in [
            format!("{digest}  other.tar.gz\n"),
            format!("{}  rift.tar.gz\n", "0".repeat(64)),
        ] {
            fs::write(&manifest, invalid)?;
            assert!(verify_checksum(&archive, &manifest, "rift.tar.gz").is_err());
        }
        Ok(())
    }

    #[test]
    fn candidate_must_be_nonempty_bounded_file() -> TestResult {
        let directory = tempfile::tempdir()?;
        let missing = directory.path().join("missing");
        assert!(validate_candidate(&missing).is_err());
        let candidate = directory.path().join("candidate");
        fs::write(&candidate, [])?;
        assert!(validate_candidate(&candidate).is_err());
        fs::File::create(&candidate)?.set_len(super::RELEASE_BINARY_BYTES_MAX + 1)?;
        assert!(validate_candidate(&candidate).is_err());
        Ok(())
    }

    /// The Windows update test digests a debug test binary larger than `RELEASE_ARCHIVE_BYTES_MAX`.
    #[test]
    fn sha256_digests_a_file_that_archive_sha256_refuses() -> TestResult {
        use sha2::{Digest as _, Sha256};
        use std::io::Read as _;

        let directory = tempfile::tempdir()?;
        let executable = directory.path().join("rift-test-binary");
        let length = super::RELEASE_ARCHIVE_BYTES_MAX + 1;
        fs::File::create(&executable)?.set_len(length)?;
        let mut expected = digest_io::IoWrapper(Sha256::new());
        std::io::copy(&mut std::io::repeat(0).take(length), &mut expected)?;
        assert_eq!(
            super::sha256(&executable)?,
            data_encoding::HEXLOWER.encode(&expected.0.finalize())
        );

        let refused = super::archive_sha256(&executable)
            .expect_err("a file past RELEASE_ARCHIVE_BYTES_MAX must be refused");
        assert_eq!(
            refused.slug(),
            errors::cli::update_archive_file_size_invalid::SLUG,
            "{refused}"
        );
        assert!(
            refused
                .to_string()
                .contains(&format!("incorrect size of {length} bytes")),
            "{refused}"
        );
        Ok(())
    }

    #[cfg(unix)]
    fn release_members(artifact: &ReleaseArtifact) -> Vec<(String, Vec<u8>)> {
        vec![
            (artifact.binary_member(), b"binary".to_vec()),
            (format!("{}/README.md", artifact.root), b"readme".to_vec()),
            (format!("{}/LICENSE.md", artifact.root), b"license".to_vec()),
        ]
    }

    #[cfg(unix)]
    fn write_tar_gz(archive_path: &std::path::Path, entries: &[(String, Vec<u8>)]) -> TestResult {
        use flate2::Compression;
        use flate2::write::GzEncoder;

        let raw = fs::File::create(archive_path)?;
        let zipped = GzEncoder::new(raw, Compression::default());
        let mut archive = tar::Builder::new(zipped);
        for (name, bytes) in entries {
            let mut header = tar::Header::new_gnu();
            header.set_size(bytes.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            archive.append_data(&mut header, name, bytes.as_slice())?;
        }
        archive.into_inner()?.finish()?;
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn tar_archive_extracts_only_exact_release_surface() -> TestResult {
        let directory = tempfile::tempdir()?;
        let artifact = ReleaseArtifact::new(version("0.0.2"));
        let archive_path = directory.path().join(&artifact.archive_name);
        write_tar_gz(&archive_path, &release_members(&artifact))?;
        let candidate = super::extract_candidate(&archive_path, directory.path(), &artifact)?;
        assert_eq!(fs::read(candidate)?, b"binary");
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn tar_archives_off_the_release_surface_are_rejected() -> TestResult {
        let artifact = ReleaseArtifact::new(version("0.0.2"));
        let complete = release_members(&artifact);
        let mut extra = complete.clone();
        extra.push((format!("{}/EXTRA.md", artifact.root), b"extra".to_vec()));
        let mut renamed = complete.clone();
        renamed[0].0 = format!("{}/other", artifact.root);
        let mut duplicated = complete.clone();
        duplicated[1] = complete[0].clone();
        let mut empty_binary = complete.clone();
        empty_binary[0].1 = Vec::new();
        let contents = errors::cli::update_archive_contents_invalid::SLUG;
        for (entries, slug) in [
            (extra, contents),
            (renamed, contents),
            (duplicated, contents),
            (
                empty_binary,
                errors::cli::update_archive_member_too_large::SLUG,
            ),
            (complete[..2].to_vec(), contents),
        ] {
            let directory = tempfile::tempdir()?;
            let archive_path = directory.path().join(&artifact.archive_name);
            write_tar_gz(&archive_path, &entries)?;
            let error = super::extract_candidate(&archive_path, directory.path(), &artifact)
                .expect_err("off-surface archive must fail");
            assert_eq!(error.slug(), slug, "{error}");
        }
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn tar_directory_entries_are_rejected() -> TestResult {
        use flate2::Compression;
        use flate2::write::GzEncoder;

        let directory = tempfile::tempdir()?;
        let artifact = ReleaseArtifact::new(version("0.0.2"));
        let archive_path = directory.path().join(&artifact.archive_name);
        let raw = fs::File::create(&archive_path)?;
        let zipped = GzEncoder::new(raw, Compression::default());
        let mut archive = tar::Builder::new(zipped);
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Directory);
        header.set_size(0);
        header.set_mode(0o755);
        header.set_cksum();
        archive.append_data(&mut header, &artifact.root, b"".as_slice())?;
        archive.into_inner()?.finish()?;
        assert!(super::extract_candidate(&archive_path, directory.path(), &artifact).is_err());
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unix_publish_is_atomic_and_preserves_permissions() -> TestResult {
        use std::os::unix::fs::PermissionsExt as _;

        let directory = tempfile::tempdir()?;
        let current = directory.path().join("rift");
        let candidate = directory.path().join("candidate");
        fs::write(&current, b"old")?;
        fs::write(&candidate, b"new")?;
        fs::set_permissions(&current, fs::Permissions::from_mode(0o751))?;
        assert_eq!(
            AtomicPublisher.publish(&current, &candidate).await?,
            OldBinaryCleanup::Unnecessary
        );
        assert_eq!(fs::read(&current)?, b"new");
        assert_eq!(fs::metadata(&current)?.permissions().mode() & 0o777, 0o751);
        Ok(())
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn windows_publish_flushes_staging_and_preserves_backup() -> TestResult {
        let directory = tempfile::tempdir()?;
        let current = directory.path().join("rift.exe");
        let candidate = directory.path().join("candidate.exe");
        let prepared = directory.path().join(super::WINDOWS_UPDATE_PREPARED_NAME);
        let backup = directory.path().join(super::WINDOWS_UPDATE_BACKUP_NAME);
        fs::write(&current, b"old")?;
        fs::write(&candidate, b"new")?;
        fs::write(&prepared, b"stale")?;

        // Windows FlushFileBuffers requires a handle with write access.
        let read_only_flush = fs::File::open(&prepared)?
            .sync_all()
            .expect_err("a read-only staged handle must reject flushing on Windows");
        assert_eq!(read_only_flush.kind(), std::io::ErrorKind::PermissionDenied);

        // The fixture bytes cannot launch a cleanup process, so the backup remains.
        assert_eq!(
            AtomicPublisher.publish(&current, &candidate).await?,
            OldBinaryCleanup::Remaining(backup.clone())
        );
        assert_eq!(fs::read(&current)?, b"new");
        assert_eq!(fs::read(&candidate)?, b"new");
        assert_eq!(fs::read(&backup)?, b"old");
        assert!(!prepared.exists());
        Ok(())
    }

    #[cfg(windows)]
    const WINDOWS_UPDATE_TEST_BINARY_ENV: &str = "RIFT_UPDATE_TEST_BINARY";
    #[cfg(windows)]
    const WINDOWS_UPDATE_TEST_CURRENT_ENV: &str = "RIFT_UPDATE_TEST_CURRENT";
    #[cfg(windows)]
    const WINDOWS_UPDATE_TEST_CLEANUP_PID_ENV: &str = "RIFT_UPDATE_TEST_CLEANUP_PID";
    #[cfg(windows)]
    const WINDOWS_UPDATE_TEST_CLEANUP_ACK_ENV: &str = "RIFT_UPDATE_TEST_CLEANUP_ACK";
    // Leave ten seconds for reporting before nextest's existing 60-second test deadline.
    const WINDOWS_UPDATE_TEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(50);

    #[cfg(windows)]
    async fn windows_wait_update_child(
        child: &mut tokio::process::Child,
        deadline: tokio::time::Instant,
        step: &str,
    ) -> TestResult {
        use std::time::Duration;

        match tokio::time::timeout_at(deadline, child.wait()).await {
            Ok(status) => {
                assert!(status?.success(), "Windows {step} must succeed");
                Ok(())
            }
            Err(error) => {
                let termination = child.start_kill();
                let cleanup = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
                Err(format!(
                    "Windows {step} did not exit before the test deadline: {error}; termination: {termination:?}; cleanup: {cleanup:?}"
                )
                .into())
            }
        }
    }

    #[cfg(windows)]
    fn windows_update_io_error(
        operation: &str,
        path: &std::path::Path,
        error: std::io::Error,
    ) -> std::io::Error {
        std::io::Error::new(
            error.kind(),
            format!("{operation} `{}` failed: {error}", path.display()),
        )
    }

    #[cfg(windows)]
    fn windows_path_exists(path: &std::path::Path, operation: &str) -> std::io::Result<bool> {
        path.try_exists()
            .map_err(|error| windows_update_io_error(operation, path, error))
    }

    /// Whether `directory` lists an entry named `name` without opening it.
    ///
    /// A backup marked for deletion stays listed until its last handle closes.
    /// `Path::try_exists` opens the backup and can return `ERROR_ACCESS_DENIED`.
    #[cfg(windows)]
    fn windows_directory_lists(directory: &std::path::Path, name: &str) -> std::io::Result<bool> {
        let entries = fs::read_dir(directory).map_err(|error| {
            windows_update_io_error("listing update directory", directory, error)
        })?;
        for entry in entries {
            let entry = entry.map_err(|error| {
                windows_update_io_error("reading update directory", directory, error)
            })?;
            if entry.file_name() == name {
                return Ok(true);
            }
        }
        Ok(false)
    }

    async fn windows_cleanup_pid(
        path: &std::path::Path,
        deadline: tokio::time::Instant,
    ) -> std::io::Result<u32> {
        use std::time::Duration;

        // The probe publishes this file after copying/flushing the binary and spawning cleanup.
        // Observe publication without imposing a startup-speed requirement on a loaded runner.
        tokio::time::timeout_at(deadline, async {
            let mut delay = Duration::from_millis(50);
            loop {
                match fs::read_to_string(path) {
                    Ok(text) => {
                        return text.trim().parse::<u32>().map_err(|error| {
                            std::io::Error::new(
                                std::io::ErrorKind::InvalidData,
                                format!(
                                    "reading cleanup process id `{}` failed: {error}",
                                    path.display()
                                ),
                            )
                        });
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        tokio::time::sleep(delay).await;
                        delay = (delay * 2).min(Duration::from_millis(250));
                    }
                    Err(error) => {
                        return Err(std::io::Error::new(
                            error.kind(),
                            format!(
                                "reading cleanup process id `{}` failed: {error}",
                                path.display()
                            ),
                        ));
                    }
                }
            }
        })
        .await
        .map_err(|error| {
            std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                format!(
                    "cleanup process id was not published at `{}` before the test deadline: {error}",
                    path.display()
                ),
            )
        })?
    }

    #[tokio::test(start_paused = true)]
    async fn windows_cleanup_pid_waits_for_slow_publication() -> TestResult {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("cleanup-pid");
        let published_path = path.clone();
        let publisher = tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_secs(6)).await;
            fs::write(published_path, b"1234")
        });

        let deadline = tokio::time::Instant::now() + WINDOWS_UPDATE_TEST_TIMEOUT;
        let pid = windows_cleanup_pid(&path, deadline).await?;
        assert_eq!(pid, 1234);
        publisher.await??;
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn windows_cleanup_pid_reports_missing_publication() -> TestResult {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("cleanup-pid");
        let started = tokio::time::Instant::now();
        let deadline = started + WINDOWS_UPDATE_TEST_TIMEOUT;
        let error = windows_cleanup_pid(&path, deadline)
            .await
            .expect_err("a missing PID publication must reach the hang deadline");

        assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
        assert!(
            error
                .to_string()
                .contains("cleanup process id was not published")
        );
        assert!(error.to_string().contains(&path.display().to_string()));
        assert_eq!(
            tokio::time::Instant::now() - started,
            WINDOWS_UPDATE_TEST_TIMEOUT
        );
        Ok(())
    }

    #[cfg(windows)]
    fn windows_write_cleanup_pid(path: &std::path::Path, pid: u32) -> std::io::Result<()> {
        use std::io::Write as _;

        let parent = path.parent().ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!(
                    "cleanup process id `{}` has no parent directory",
                    path.display()
                ),
            )
        })?;
        let mut temporary = tempfile::NamedTempFile::new_in(parent)
            .map_err(|error| windows_update_io_error("creating cleanup process id", path, error))?;
        temporary
            .write_all(pid.to_string().as_bytes())
            .map_err(|error| windows_update_io_error("writing cleanup process id", path, error))?;
        temporary
            .flush()
            .map_err(|error| windows_update_io_error("flushing cleanup process id", path, error))?;
        temporary.persist(path).map_err(|error| {
            windows_update_io_error("publishing cleanup process id", path, error.error)
        })?;
        Ok(())
    }

    #[cfg(windows)]
    async fn windows_wait_for_cleanup_acknowledgement(
        path: &std::path::Path,
    ) -> std::io::Result<()> {
        tokio::time::timeout(WINDOWS_UPDATE_TEST_TIMEOUT, async {
            while !windows_path_exists(path, "checking cleanup acknowledgement")? {
                tokio::time::sleep(super::CLEANUP_RETRY_DELAY).await;
            }
            Ok(())
        })
        .await
        .map_err(|error| {
            std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                format!(
                    "waiting for cleanup acknowledgement `{}` failed: {error}",
                    path.display()
                ),
            )
        })?
    }

    #[cfg(windows)]
    fn windows_wait_cleanup_process(
        mut cleanup: WaitHandle,
        pid: u32,
        timeout: std::time::Duration,
    ) -> std::io::Result<()> {
        match cleanup.wait_timeout(timeout) {
            Ok(Some(())) => Ok(()),
            Ok(None) => Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                format!("cleanup process {pid} did not exit before the test deadline"),
            )),
            Err(error) => Err(std::io::Error::new(
                error.kind(),
                format!("waiting for cleanup process {pid} failed: {error}"),
            )),
        }
    }

    #[cfg(windows)]
    #[tokio::test]
    // Windows publication failure: https://github.com/volarized/rift/issues/477
    #[ignore = "https://github.com/volarized/rift/issues/477; requires RIFT_UPDATE_TEST_BINARY"]
    async fn windows_publish_replaces_running_binary_and_cleans_backup() -> TestResult {
        use std::io::Read as _;
        use std::process::Stdio;

        let deadline = tokio::time::Instant::now() + WINDOWS_UPDATE_TEST_TIMEOUT;

        let candidate = fs::canonicalize(
            std::env::var_os(WINDOWS_UPDATE_TEST_BINARY_ENV)
                .ok_or("RIFT_UPDATE_TEST_BINARY must name the native release CLI")?,
        )?;
        let expected_digest = super::sha256(&candidate).map_err(|error| {
            windows_update_io_error("hashing candidate binary", &candidate, error)
        })?;
        let original = std::env::current_exe()?;
        assert_ne!(
            super::sha256(&original).map_err(|error| windows_update_io_error(
                "hashing test binary",
                &original,
                error
            ))?,
            expected_digest
        );
        let directory = tempfile::tempdir()?;
        let current = directory.path().join("rift.exe");
        let prepared = directory.path().join(super::WINDOWS_UPDATE_PREPARED_NAME);
        let cleanup_pid = directory.path().join("cleanup-pid");
        let cleanup_acknowledgement = directory.path().join("cleanup-acknowledgement");
        fs::copy(&original, &current)?;

        let mut child = tokio::process::Command::new(&current)
            .args([
                "--exact",
                "update::tests::windows_publish_running_binary_probe",
                "--ignored",
                "--nocapture",
            ])
            .env(WINDOWS_UPDATE_TEST_BINARY_ENV, &candidate)
            .env(WINDOWS_UPDATE_TEST_CURRENT_ENV, fs::canonicalize(&current)?)
            .env(WINDOWS_UPDATE_TEST_CLEANUP_PID_ENV, &cleanup_pid)
            .env(
                WINDOWS_UPDATE_TEST_CLEANUP_ACK_ENV,
                &cleanup_acknowledgement,
            )
            .stdin(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .map_err(|error| {
                windows_update_io_error("launching published binary", &current, error)
            })?;
        let cleanup_pid = windows_cleanup_pid(&cleanup_pid, deadline).await?;
        let cleanup_pid_i32 = i32::try_from(cleanup_pid).map_err(|error| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("opening cleanup process {cleanup_pid} failed: {error}"),
            )
        })?;
        let cleanup = WaitHandle::open(cleanup_pid_i32).map_err(|error| {
            std::io::Error::new(
                error.kind(),
                format!("opening cleanup process {cleanup_pid} failed: {error}"),
            )
        })?;
        fs::write(&cleanup_acknowledgement, []).map_err(|error| {
            windows_update_io_error(
                "acknowledging cleanup process",
                &cleanup_acknowledgement,
                error,
            )
        })?;
        windows_wait_update_child(&mut child, deadline, "publisher probe").await?;

        // The published binary reads and launches at once, while the cleanup process running
        // from it may still be removing the backup.
        assert!(!windows_path_exists(
            &prepared,
            "checking staged binary after publish"
        )?);
        assert_eq!(
            super::sha256(&current).map_err(|error| windows_update_io_error(
                "hashing published binary",
                &current,
                error
            ))?,
            expected_digest
        );
        assert_eq!(
            super::sha256(&candidate).map_err(|error| windows_update_io_error(
                "hashing candidate binary",
                &candidate,
                error
            ))?,
            expected_digest
        );

        let version_path = directory.path().join("version.txt");
        let mut version = tokio::process::Command::new(&current)
            .arg("--version")
            .stdin(Stdio::null())
            .stdout(fs::File::create(&version_path).map_err(|error| {
                windows_update_io_error("creating version output", &version_path, error)
            })?)
            .kill_on_drop(true)
            .spawn()
            .map_err(|error| {
                windows_update_io_error("launching version command", &current, error)
            })?;
        windows_wait_update_child(&mut version, deadline, "published version command").await?;
        let mut version_text = String::new();
        fs::File::open(&version_path)
            .map_err(|error| {
                windows_update_io_error("opening version output", &version_path, error)
            })?
            .take(256)
            .read_to_string(&mut version_text)
            .map_err(|error| {
                windows_update_io_error("reading version output", &version_path, error)
            })?;
        assert_eq!(
            version_text.trim(),
            concat!("rift ", env!("CARGO_PKG_VERSION"))
        );
        assert!(
            fs::metadata(&version_path)
                .map_err(|error| windows_update_io_error(
                    "reading version output size",
                    &version_path,
                    error
                ))?
                .len()
                < 256
        );

        windows_wait_cleanup_process(
            cleanup,
            cleanup_pid,
            deadline.saturating_duration_since(tokio::time::Instant::now()),
        )?;

        // The cleanup process removes the backup within its `CLEANUP_RETRY_COUNT_MAX` attempts.
        // Windows can reject an open of a backup marked for deletion, so this reads the directory
        // listing instead of opening the backup.
        tokio::time::timeout_at(deadline, async {
            while windows_directory_lists(directory.path(), super::WINDOWS_UPDATE_BACKUP_NAME)? {
                tokio::time::sleep(super::CLEANUP_RETRY_DELAY).await;
            }
            Ok::<(), std::io::Error>(())
        })
        .await
        .map_err(|error| {
            windows_update_io_error("waiting for backup removal", directory.path(), error.into())
        })??;

        // Bound temporary-file removal even if Windows retains an executable handle briefly.
        tokio::time::timeout_at(deadline, async {
            while fs::remove_file(&current).is_err() {
                tokio::time::sleep(super::CLEANUP_RETRY_DELAY).await;
            }
        })
        .await
        .map_err(|error| {
            windows_update_io_error("removing published test binary", &current, error.into())
        })?;
        directory.close()?;
        Ok(())
    }

    #[cfg(windows)]
    #[tokio::test]
    #[ignore = "child of windows_publish_replaces_running_binary_and_cleans_backup"]
    async fn windows_publish_running_binary_probe() -> TestResult {
        let current = std::env::current_exe()?;
        let expected_current = std::env::var_os(WINDOWS_UPDATE_TEST_CURRENT_ENV)
            .ok_or("RIFT_UPDATE_TEST_CURRENT must name the copied test executable")?;
        assert_eq!(
            fs::canonicalize(&current)?,
            fs::canonicalize(expected_current)?
        );
        let candidate = std::env::var_os(WINDOWS_UPDATE_TEST_BINARY_ENV)
            .ok_or("RIFT_UPDATE_TEST_BINARY must name the native release CLI")?;
        let cleanup = AtomicPublisher
            .publish(&current, std::path::Path::new(&candidate))
            .await?;
        let OldBinaryCleanup::Scheduled { pid } = cleanup else {
            return Err(std::io::Error::other(format!(
                "Windows publisher did not start cleanup process: {cleanup:?}"
            ))
            .into());
        };
        let cleanup_pid = std::env::var_os(WINDOWS_UPDATE_TEST_CLEANUP_PID_ENV)
            .ok_or("RIFT_UPDATE_TEST_CLEANUP_PID must name a temporary file")?;
        windows_write_cleanup_pid(std::path::Path::new(&cleanup_pid), pid)?;
        let cleanup_acknowledgement = std::env::var_os(WINDOWS_UPDATE_TEST_CLEANUP_ACK_ENV)
            .ok_or("RIFT_UPDATE_TEST_CLEANUP_ACK must name a temporary file")?;
        windows_wait_for_cleanup_acknowledgement(std::path::Path::new(&cleanup_acknowledgement))
            .await?;
        assert!(
            !current
                .with_file_name(super::WINDOWS_UPDATE_PREPARED_NAME)
                .try_exists()?
        );
        Ok(())
    }

    #[test]
    fn bounded_archive_file_errors_report_kind_and_size() -> TestResult {
        let directory = tempfile::tempdir()?;

        let missing = directory.path().join("missing");
        let error = super::archive_sha256(&missing).expect_err("missing must fail");
        assert_eq!(
            error.slug(),
            errors::cli::update_archive_file_inspection_failed::SLUG
        );
        assert!(error.to_string().contains("could not be inspected"));
        assert!(error.to_string().contains("missing"));
        assert!(
            error
                .context()
                .any(|(key, value)| { key == "path" && value == missing.display().to_string() })
        );
        let source = std::error::Error::source(&error)
            .and_then(|source| source.downcast_ref::<std::io::Error>())
            .expect("inspection failure retains filesystem source");
        assert_eq!(source.kind(), std::io::ErrorKind::NotFound);

        let error = super::archive_sha256(directory.path()).expect_err("directory must fail");
        assert!(error.to_string().contains("is not a regular file"));
        assert!(
            error
                .to_string()
                .contains("https://github.com/volarized/rift/issues")
        );

        let empty = directory.path().join("empty");
        fs::write(&empty, b"")?;
        let error = super::archive_sha256(&empty).expect_err("empty archive must fail");
        assert_eq!(
            error.slug(),
            errors::cli::update_archive_file_size_invalid::SLUG
        );
        assert!(
            error
                .context()
                .any(|(key, value)| key == "size" && value == "0")
        );
        assert!(
            error
                .context()
                .any(|(key, value)| { key == "path" && value == empty.display().to_string() })
        );
        assert!(error.context().any(|(key, value)| {
            key == "bytes_max" && value == super::RELEASE_ARCHIVE_BYTES_MAX.to_string()
        }));
        assert!(std::error::Error::source(&error).is_none());

        let oversized = directory.path().join("oversized");
        fs::File::create(&oversized)?.set_len(super::RELEASE_ARCHIVE_BYTES_MAX + 1)?;
        let error = super::archive_sha256(&oversized).expect_err("oversize must fail");
        assert!(error.context().any(|(key, value)| {
            key == "size" && value == (super::RELEASE_ARCHIVE_BYTES_MAX + 1).to_string()
        }));
        assert!(
            error
                .context()
                .any(|(key, value)| { key == "path" && value == oversized.display().to_string() })
        );
        assert!(error.context().any(|(key, value)| {
            key == "bytes_max" && value == super::RELEASE_ARCHIVE_BYTES_MAX.to_string()
        }));
        assert!(error.to_string().contains(&format!(
            "incorrect size of {} bytes",
            super::RELEASE_ARCHIVE_BYTES_MAX + 1
        )));

        let valid = directory.path().join("valid");
        fs::write(&valid, b"12345")?;
        assert_eq!(
            super::archive_sha256(&valid)?,
            "5994471abb01112afcc18159f6cc74b4f511b99806da59b3caf5a9c173cacfc5"
        );
        Ok(())
    }

    #[test]
    fn update_errors_carry_registry_codes() {
        let release_tag = parse_release_tag("vinvalid").expect_err("tag must be invalid");
        assert_eq!(
            release_tag.slug(),
            errors::cli::update_release_tag_invalid::SLUG
        );
        let download = errors::cli::update_download_failed()
            .source(std::io::Error::other("fixture"))
            .error();
        assert_eq!(download.slug(), errors::cli::update_download_failed::SLUG);
    }

    #[test]
    fn checksum_mismatch_reports_both_digests() -> TestResult {
        use sha2::{Digest as _, Sha256};

        let directory = tempfile::tempdir()?;
        let archive = directory.path().join("rift.tar.gz");
        let manifest = directory.path().join("checksums");
        fs::write(&archive, b"archive")?;
        let expected = "0".repeat(64);
        fs::write(&manifest, format!("{expected}  rift.tar.gz\n"))?;
        let error =
            verify_checksum(&archive, &manifest, "rift.tar.gz").expect_err("mismatch must fail");
        let text = error.to_string();
        let actual = data_encoding::HEXLOWER.encode(&Sha256::digest(b"archive"));
        assert!(text.starts_with("the downloaded release does not match its published checksum"));
        assert!(text.contains(&expected));
        assert!(text.contains(&actual));
        assert!(text.contains("https://github.com/volarized/rift/issues"));
        Ok(())
    }

    #[test]
    fn checksum_manifests_reject_malformed_entries() -> TestResult {
        use sha2::{Digest as _, Sha256};
        use std::fmt::Write as _;

        let directory = tempfile::tempdir()?;
        let archive = directory.path().join("rift.tar.gz");
        let manifest = directory.path().join("checksums");
        fs::write(&archive, b"archive")?;
        let digest = data_encoding::HEXLOWER.encode(&Sha256::digest(b"archive"));
        let mut overflowing = String::new();
        for index in 0..=super::CHECKSUM_ENTRY_COUNT_MAX {
            writeln!(overflowing, "{digest}  other-{index}.tar.gz")?;
        }
        for invalid in [
            "no separator\n".to_owned(),
            format!("{}  rift.tar.gz\n", "0".repeat(8)),
            format!("{digest}  rift.tar.gz\n{digest}  rift.tar.gz\n"),
            overflowing,
        ] {
            fs::write(&manifest, invalid)?;
            let error = verify_checksum(&archive, &manifest, "rift.tar.gz")
                .expect_err("malformed manifest must fail");
            assert!(
                error
                    .to_string()
                    .contains("release checksum manifest is invalid")
            );
        }
        Ok(())
    }

    struct FixtureTransport {
        metadata: Vec<u8>,
        manifest: Vec<u8>,
        archive: Vec<u8>,
    }

    impl super::DownloadTransport for FixtureTransport {
        fn download(
            &self,
            url: &str,
            destination: &std::path::Path,
            bytes_max: u64,
            progress: &dyn Fn(u64, Option<u64>),
        ) -> impl std::future::Future<Output = Result<(), RiftError>> {
            let bytes = if url == rift_core::constants::RELEASE_API_URL {
                &self.metadata
            } else if url.ends_with(".sha256") {
                &self.manifest
            } else {
                &self.archive
            };
            let result = if bytes.is_empty() {
                errors::cli::update_download_failed()
                    .source(std::io::Error::other("fixture download unavailable"))
                    .fail()
            } else if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > bytes_max {
                errors::cli::update_download_too_large()
                    .bytes_max(bytes_max)
                    .fail()
            } else {
                let received = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
                progress(received, Some(received));
                fs::write(destination, bytes)
                    .map_err(|source| errors::cli::update_download_failed().source(source).error())
            };
            std::future::ready(result)
        }
    }

    #[tokio::test]
    async fn github_source_propagates_download_failures() -> TestResult {
        for (manifest, archive) in [(Vec::new(), b"x".to_vec()), (b"x".to_vec(), Vec::new())] {
            let staging = tempfile::tempdir()?;
            let source = super::GitHubReleaseSource {
                transport: FixtureTransport {
                    metadata: Vec::new(),
                    manifest,
                    archive,
                },
            };
            let error = source
                .stage(
                    staging.path(),
                    version("0.0.3"),
                    &RecordingProgress::default(),
                )
                .await
                .expect_err("unavailable release asset must fail");
            assert!(error.to_string().contains("release download failed"));
        }
        Ok(())
    }

    #[tokio::test]
    async fn github_source_parses_latest_release_metadata() -> TestResult {
        let directory = tempfile::tempdir()?;
        let source = super::GitHubReleaseSource {
            transport: FixtureTransport {
                metadata: br#"{"tag_name":"v0.0.3"}"#.to_vec(),
                manifest: Vec::new(),
                archive: Vec::new(),
            },
        };
        assert_eq!(
            source.latest_version(directory.path()).await?,
            version("0.0.3")
        );

        let source = super::GitHubReleaseSource {
            transport: FixtureTransport {
                metadata: b"not json".to_vec(),
                manifest: Vec::new(),
                archive: Vec::new(),
            },
        };
        let error = source
            .latest_version(directory.path())
            .await
            .expect_err("malformed metadata must fail");
        assert!(
            error
                .to_string()
                .contains("latest release metadata is invalid")
        );
        Ok(())
    }

    /// Versions up to v0.0.127 refused an archive or a program above 128 MiB.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_update_installs_a_program_above_the_former_limit() -> TestResult {
        use flate2::Compression;
        use flate2::write::GzEncoder;
        use sha2::{Digest as _, Sha256};
        use std::io::Read as _;

        const PROGRAM_BYTES: u64 = 150 * 1_024 * 1_024;
        let build = tempfile::tempdir()?;
        let artifact = ReleaseArtifact::new(version("0.0.3"));
        let archive_path = build.path().join(&artifact.archive_name);
        let raw = fs::File::create(&archive_path)?;
        // Without compression the archive is as large as the program.
        let mut archive = tar::Builder::new(GzEncoder::new(raw, Compression::none()));
        for (index, (name, bytes)) in release_members(&artifact).into_iter().enumerate() {
            let size = if index == 0 {
                PROGRAM_BYTES
            } else {
                u64::try_from(bytes.len())?
            };
            let mut header = tar::Header::new_gnu();
            header.set_size(size);
            header.set_mode(0o644);
            header.set_cksum();
            if index == 0 {
                archive.append_data(&mut header, name, std::io::repeat(7).take(size))?;
            } else {
                archive.append_data(&mut header, name, bytes.as_slice())?;
            }
        }
        archive.into_inner()?.finish()?;
        let archive = fs::read(&archive_path)?;
        assert!(u64::try_from(archive.len())? > PROGRAM_BYTES);
        let digest = data_encoding::HEXLOWER.encode(&Sha256::digest(&archive));
        let source = super::GitHubReleaseSource {
            transport: FixtureTransport {
                metadata: br#"{"tag_name":"v0.0.3"}"#.to_vec(),
                manifest: format!("{digest}  {}\n", artifact.archive_name).into_bytes(),
                archive,
            },
        };

        let installed = tempfile::tempdir()?;
        let current = installed.path().join("rift");
        fs::write(&current, b"old")?;
        let outcome = update_with(
            &source,
            &AtomicPublisher,
            &current,
            version("0.0.2"),
            &RecordingProgress::default(),
        )
        .await?;
        assert!(matches!(outcome, UpdateOutcome::Updated { .. }));
        assert_eq!(fs::metadata(&current)?.len(), PROGRAM_BYTES);
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn github_source_stages_checksummed_candidate() -> TestResult {
        use sha2::{Digest as _, Sha256};

        let build = tempfile::tempdir()?;
        let artifact = ReleaseArtifact::new(version("0.0.3"));
        let archive_path = build.path().join(&artifact.archive_name);
        write_tar_gz(&archive_path, &release_members(&artifact))?;
        let archive = fs::read(&archive_path)?;
        let digest = data_encoding::HEXLOWER.encode(&Sha256::digest(&archive));
        let manifest = format!("{digest}  {}\n", artifact.archive_name).into_bytes();

        let staging = tempfile::tempdir()?;
        let source = super::GitHubReleaseSource {
            transport: FixtureTransport {
                metadata: Vec::new(),
                manifest,
                archive: archive.clone(),
            },
        };
        let progress = RecordingProgress::default();
        let candidate = source
            .stage(staging.path(), version("0.0.3"), &progress)
            .await?;
        assert_eq!(fs::read(candidate)?, b"binary");
        let downloaded = u64::try_from(archive.len())?;
        assert_eq!(
            progress.stages(),
            [
                UpdateStage::Downloading {
                    received_bytes: downloaded,
                    total_bytes: Some(downloaded),
                },
                UpdateStage::Verifying,
                UpdateStage::Extracting,
            ]
        );

        let staging = tempfile::tempdir()?;
        let source = super::GitHubReleaseSource {
            transport: FixtureTransport {
                metadata: Vec::new(),
                manifest: format!("{}  {}\n", "0".repeat(64), artifact.archive_name).into_bytes(),
                archive,
            },
        };
        let error = source
            .stage(
                staging.path(),
                version("0.0.3"),
                &RecordingProgress::default(),
            )
            .await
            .expect_err("corrupted archive must fail");
        assert!(
            error
                .to_string()
                .starts_with("the downloaded release does not match its published checksum")
        );
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unix_publish_reports_failing_operation_and_path() -> TestResult {
        let directory = tempfile::tempdir()?;
        let current = directory.path().join("rift");
        fs::write(&current, b"old")?;

        let missing = directory.path().join("missing");
        let error = AtomicPublisher
            .publish(&current, &missing)
            .await
            .expect_err("missing candidate must fail");
        assert!(error.to_string().contains("opening the downloaded binary"));
        assert!(error.to_string().contains("missing"));

        let empty = directory.path().join("empty");
        fs::write(&empty, [])?;
        let error = AtomicPublisher
            .publish(&current, &empty)
            .await
            .expect_err("empty candidate must fail");
        assert!(
            error
                .to_string()
                .contains("copying the downloaded binary into")
        );

        let ghost = directory.path().join("ghost");
        let candidate = directory.path().join("candidate");
        fs::write(&candidate, b"new")?;
        let error = AtomicPublisher
            .publish(&ghost, &candidate)
            .await
            .expect_err("missing current binary must fail");
        assert!(error.to_string().contains("reading permissions of"));

        let error = AtomicPublisher
            .publish(std::path::Path::new("/"), &candidate)
            .await
            .expect_err("rootless current path must fail");
        assert!(error.to_string().contains("has no parent directory"));
        Ok(())
    }

    #[tokio::test]
    async fn transport_download_honors_project_opt_out() -> TestResult {
        let directory = tempfile::tempdir()?;
        fs::write(
            directory.path().join("rift.toml"),
            "[telemetry]\ndisabled = true\n",
        )?;
        let service = axum::Router::new().route(
            "/archive",
            axum::routing::get(|headers: axum::http::HeaderMap| async move {
                assert_eq!(
                    headers.get(reqwest::header::DNT).expect("opt-out header"),
                    "1"
                );
                "payload"
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let server = tokio::spawn(async move { axum::serve(listener, service).await });
        let mut transport = super::ReqwestTransport::new()?;
        transport.telemetry = rift_mcp::telemetry::Policy::of_process(directory.path());
        let destination = directory.path().join("archive");
        super::DownloadTransport::download(
            &transport,
            &format!("http://{address}/archive"),
            &destination,
            64,
            &super::unwatched,
        )
        .await?;
        assert_eq!(fs::read(destination)?, b"payload");
        assert!(
            !transport.counted.load(std::sync::atomic::Ordering::Relaxed),
            "an opted-out download shows no statistics hint"
        );
        server.abort();
        assert!(server.await.expect_err("fixture aborted").is_cancelled());
        Ok(())
    }

    #[test]
    fn only_official_archives_count_toward_the_statistics_hint() {
        let artifact = super::ReleaseArtifact::new(version("0.0.2"));
        assert!(super::counted_archive(
            &artifact.download_url(&artifact.archive_name)
        ));
        assert!(!super::counted_archive(
            &artifact.download_url(&artifact.checksum_name)
        ));
        assert!(!super::counted_archive(
            rift_core::constants::RELEASE_API_URL
        ));
        assert!(!super::counted_archive(
            "https://github.com/volarized/rift/releases/download/v0.0.2/rift.tar.gz"
        ));
    }

    #[test]
    fn statistics_hint_renders_plain_colored_and_hyperlinked() {
        use crate::style::OutputStyle;

        const TEXT: &str = "By default rift collects aggregated download and cloud request \
            statistics to measure adoption and improve the service. Please check here";
        let settings = "https://volar.sh/rift/docs/privacy#telemetry-settings";
        let privacy = "https://volar.sh/rift/docs/privacy";

        let plain = super::statistics_hint(false).render(OutputStyle::plain());
        assert_eq!(
            plain,
            format!(
                "💡 {TEXT} ({settings}) on how to disable telemetry, and here ({privacy}) for \
                 details."
            )
        );
        assert!(!plain.contains('\x1b'), "{plain:?}");

        let colored = OutputStyle {
            color: true,
            ..OutputStyle::plain()
        };
        let dim = super::statistics_hint(false).render(colored);
        assert!(dim.starts_with("💡 \x1b[2m"), "{dim:?}");
        assert!(dim.ends_with("\x1b[0m"), "{dim:?}");
        assert!(dim.contains(&format!("here ({settings})")), "{dim:?}");
        assert!(!dim.contains("\x1b]8;"), "{dim:?}");

        let linked = super::statistics_hint(true).render(colored);
        assert!(
            linked.contains(&format!("\x1b]8;;{settings}\x1b\\here\x1b]8;;\x1b\\")),
            "{linked:?}"
        );
        assert!(
            linked.contains(&format!("\x1b]8;;{privacy}\x1b\\here\x1b]8;;\x1b\\")),
            "{linked:?}"
        );
        assert!(!linked.contains(&format!("({privacy})")), "{linked:?}");
    }

    #[tokio::test]
    async fn transport_download_enforces_status_and_bounds() -> TestResult {
        use std::io::{Read as _, Write as _};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0")?;
        let address = listener.local_addr()?;
        let responses: Vec<Vec<u8>> = vec![
            b"HTTP/1.1 200 OK\r\ncontent-length: 7\r\nconnection: close\r\n\r\npayload".to_vec(),
            b"HTTP/1.1 200 OK\r\ncontent-length: 7\r\nconnection: close\r\n\r\npayload".to_vec(),
            b"HTTP/1.1 200 OK\r\nconnection: close\r\n\r\npayload".to_vec(),
            b"HTTP/1.1 200 OK\r\ncontent-length: 100\r\nconnection: close\r\n\r\nshort".to_vec(),
            b"HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n".to_vec(),
            b"HTTP/1.1 302 Found\r\nlocation: http://127.0.0.1:9/\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                .to_vec(),
        ];
        let server = std::thread::spawn(move || {
            for response in responses {
                let (mut stream, _) = listener.accept().expect("accept must succeed");
                let mut request = [0_u8; 1024];
                let _ = stream.read(&mut request);
                stream.write_all(&response).expect("response must send");
            }
        });

        let transport = super::ReqwestTransport::new()?;
        let directory = tempfile::tempdir()?;
        let destination = directory.path().join("payload");
        let reports: RefCell<Vec<(u64, Option<u64>)>> = RefCell::new(Vec::new());
        super::DownloadTransport::download(
            &transport,
            &format!("http://{address}/ok"),
            &destination,
            64,
            &|received_bytes, total_bytes| reports.borrow_mut().push((received_bytes, total_bytes)),
        )
        .await?;
        assert_eq!(fs::read(&destination)?, b"payload");
        let reports = reports.into_inner();
        assert!(!reports.is_empty(), "a download must report its chunks");
        assert!(
            reports.windows(2).all(|pair| pair[0].0 < pair[1].0),
            "{reports:?}"
        );
        assert!(
            reports.iter().all(|(_, total)| *total == Some(7)),
            "{reports:?}"
        );
        assert_eq!(reports.last().copied(), Some((7, Some(7))));

        let error = super::DownloadTransport::download(
            &transport,
            &format!("http://{address}/large"),
            &destination,
            3,
            &super::unwatched,
        )
        .await
        .expect_err("oversized download must fail");
        assert!(error.to_string().contains("exceeded 3 bytes"));

        let error = super::DownloadTransport::download(
            &transport,
            &format!("http://{address}/unsized"),
            &destination,
            3,
            &super::unwatched,
        )
        .await
        .expect_err("unsized oversized body must stop at the counting ceiling");
        assert!(error.to_string().contains("exceeded 3 bytes"));

        let error = super::DownloadTransport::download(
            &transport,
            &format!("http://{address}/truncated"),
            &destination,
            256,
            &super::unwatched,
        )
        .await
        .expect_err("body shorter than its declared length must fail");
        assert!(error.to_string().contains("release download failed"));

        let error = super::DownloadTransport::download(
            &transport,
            &format!("http://{address}/absent"),
            &destination,
            64,
            &super::unwatched,
        )
        .await
        .expect_err("missing asset must fail");
        assert!(error.to_string().contains("release download failed"));

        let error = super::DownloadTransport::download(
            &transport,
            &format!("http://{address}/redirect"),
            &destination,
            64,
            &super::unwatched,
        )
        .await
        .expect_err("insecure redirect must stop with an empty body");
        assert!(error.to_string().contains("was empty or exceeded"));

        server.join().expect("server thread must finish");
        Ok(())
    }

    #[tokio::test]
    async fn transport_follows_secure_redirects_within_hop_budget() -> TestResult {
        use std::io::{Read as _, Write as _};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0")?;
        let address = listener.local_addr()?;
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept must succeed");
            let mut request = [0_u8; 1024];
            let _ = stream.read(&mut request);
            stream
                .write_all(
                    b"HTTP/1.1 302 Found\r\nlocation: https://127.0.0.1:9/\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
                )
                .expect("response must send");
        });

        let transport = super::ReqwestTransport::new()?;
        let directory = tempfile::tempdir()?;
        let destination = directory.path().join("payload");
        let error = super::DownloadTransport::download(
            &transport,
            &format!("http://{address}/redirect"),
            &destination,
            64,
            &super::unwatched,
        )
        .await
        .expect_err("followed secure redirect must fail to connect");
        assert!(error.to_string().contains("release download failed"));
        server.join().expect("server thread must finish");
        Ok(())
    }

    #[test]
    fn body_chunks_are_counted_within_budget() {
        assert_eq!(super::bytes_within_budget(5, 3), 3);
        assert_eq!(super::bytes_within_budget(5, 5), 5);
        assert_eq!(super::bytes_within_budget(5, 9), 5);
        assert_eq!(super::bytes_within_budget(0, 9), 0);
    }

    #[tokio::test]
    #[should_panic(expected = "fixture blocking panic")]
    async fn blocking_stage_panics_resume_on_the_caller() {
        let _ =
            super::run_blocking(|| -> Result<(), RiftError> { panic!("fixture blocking panic") })
                .await;
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "probe run by staging_error_reports_unknown_free_space in a child process"]
    fn staging_error_free_space_probe() {
        let error = errors::cli::update_staging_failed()
            .path(std::env::temp_dir())
            .space("free space unknown")
            .source(std::io::Error::other("fixture"))
            .error();
        assert!(error.to_string().contains("free space unknown"));
    }

    #[cfg(unix)]
    #[test]
    fn staging_error_reports_unknown_free_space() -> TestResult {
        let output = std::process::Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "update::tests::staging_error_free_space_probe",
                "--ignored",
            ])
            .env("TMPDIR", "/rift-nonexistent-staging-root")
            .output()?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "probe must pass: {stdout}{}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(())
    }
}
