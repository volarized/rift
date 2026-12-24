use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::SystemTime;

use rift_core::FileKey;
use rift_protocol::file_identity::{FileIdentity, FileStat};

/// The key of a captured file that holds `text`, another one at each call.
///
/// No file is written: the tests run in many processes at once, and a shared temporary folder
/// can refuse any of them a name.
pub(crate) fn digest(text: &str) -> FileKey {
    static CAPTURED: AtomicU64 = AtomicU64::new(0);
    let process = std::process::id();
    let capture = CAPTURED.fetch_add(1, Ordering::Relaxed);
    let now = Some(SystemTime::now());
    FileKey::captured(
        Path::new(&format!("fixture-{process:010}-{capture:020}")),
        FileIdentity::Stat(FileStat {
            length: text.len() as u64,
            modified: now,
            created: now,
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

thread_local! {
    static CAPTURES: std::cell::RefCell<std::collections::BTreeMap<String, FileKey>> = const { std::cell::RefCell::new(std::collections::BTreeMap::new()) };
}

pub(crate) fn retain_static(text: &str, digest: FileKey) {
    CAPTURES.with_borrow_mut(|captures| captures.insert(text.to_owned(), digest));
}

pub(crate) fn static_digest(text: &str) -> FileKey {
    if let Some(digest) = CAPTURES.with_borrow(|captures| captures.get(text).cloned()) {
        return digest;
    }
    let digest = digest(text);
    retain_static(text, digest.clone());
    digest
}
