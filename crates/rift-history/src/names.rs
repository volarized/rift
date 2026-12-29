//! Names of stored files that no project path can spell.

use std::path::Path;

use rift_core::ProjectPath;
use rift_core::constants::RIFT_STATE_DIRECTORY;

/// Most names one process writes to its log.
const NAMES_LOGGED_MAX: usize = 256;

static LEFT_OUT: rift_tracing::Mentions =
    rift_tracing::Mentions::new("index.names", NAMES_LOGGED_MAX);

/// The text of `name`, the path of a file below `folder` with `/` between its parts, or `None`
/// when no project path can spell it: Rift then serves every file but this one.
///
/// The log names such a file once per process, and a folder with such a name once for all
/// files in it. Rift's own state folder is no source and is not named.
#[must_use]
pub fn served_name<'name>(folder: &Path, name: &'name [u8]) -> Option<&'name str> {
    let unserved = match ProjectPath::stored_text(name) {
        Ok(text) => return Some(text),
        Err(unserved) => unserved,
    };
    if unserved.path() == RIFT_STATE_DIRECTORY {
        return None;
    }
    let folder = folder.display();
    if LEFT_OUT.first(&format!("{folder}/{}", unserved.path())) {
        rift_tracing::warn!(
            component = "index",
            operation = "index.names",
            folder = %folder,
            path = unserved.path(),
            reason = unserved.reason(),
            "a name no project path can spell is left out of the index"
        );
    }
    None
}

/// Names in the log, once, the file stored as `name` below `folder`: another file is served
/// under the path of both.
pub(crate) fn log_second_spelling(folder: &Path, name: &str) {
    let folder = folder.display();
    if LEFT_OUT.first(&format!("{folder}/{name}")) {
        rift_tracing::warn!(
            component = "index",
            operation = "index.names",
            folder = %folder,
            path = %name.escape_unicode(),
            "a second file with the same name in another Unicode form is left out of the index"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_folder_no_project_path_spells_is_logged_once_for_all_its_files() {
        let (_recorder, mut drain) = rift_tracing::ScopedRecorder::builder()
            .capture("warn")
            .install()
            .expect("capture records");
        let folder = Path::new("names-test");
        assert_eq!(served_name(folder, b"src/lib.rs"), Some("src/lib.rs"));
        for name in [
            b"bad\\dir/a.rs".as_slice(),
            b"bad\\dir/b.rs",
            b"bad\\dir/a.rs",
            b"tab\there.rs",
            b".rift/index.db",
        ] {
            assert_eq!(served_name(folder, name), None);
        }
        let records = drain.queued_records();
        let named = records
            .iter()
            .filter(|record| record.fields().contains("names-test"))
            .count();
        assert_eq!(named, 2, "{records:?}");
    }
}
