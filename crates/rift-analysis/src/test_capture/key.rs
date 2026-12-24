use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

use rift_core::FileKey;
use rift_protocol::file_identity::{FileIdentity, FileStat};

/// The key of a captured file that holds `text`, another one at each call.
///
/// No file is written: the tests run in many processes at once, and a shared temporary folder
/// can refuse any of them a name. The process and the count name the file. The count is in the
/// stat record as well, so two records of one process differ even within one clock tick.
pub(crate) fn captured_key(text: &str) -> FileKey {
    static CAPTURED: AtomicU64 = AtomicU64::new(0);
    let process = std::process::id();
    let capture = CAPTURED.fetch_add(1, Ordering::Relaxed);
    FileKey::captured(
        Path::new(&format!("fixture-{process:010}-{capture:020}")),
        FileIdentity::Stat(FileStat {
            length: text.len() as u64,
            modified: Some(SystemTime::now()),
            created: Some(SystemTime::UNIX_EPOCH + Duration::from_micros(capture)),
            readonly: false,
            #[cfg(unix)]
            status: rift_protocol::file_identity::UnixStatus {
                device: 0,
                changed_seconds: 0,
                changed_nanoseconds: 0,
                inode: capture,
                mode: 0o100_600,
            },
        }),
    )
}
