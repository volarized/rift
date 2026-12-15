use rift_core::FileDigest;
use rift_protocol::file_identity::{FileIdentity, FileStat};

pub(crate) fn digest(text: &str) -> FileDigest {
    let file = tempfile::NamedTempFile::new().expect("fixture file");
    std::fs::write(file.path(), text).expect("fixture bytes");
    FileDigest::of_identity(FileIdentity::Stat(FileStat::of(
        &file.as_file().metadata().expect("fixture stat"),
    )))
}

thread_local! {
    static CAPTURES: std::cell::RefCell<std::collections::BTreeMap<(usize, usize), FileDigest>> = const { std::cell::RefCell::new(std::collections::BTreeMap::new()) };
}

pub(crate) fn retain_static(text: &'static str, digest: FileDigest) {
    CAPTURES
        .with_borrow_mut(|captures| captures.insert((text.as_ptr() as usize, text.len()), digest));
}

pub(crate) fn static_digest(text: &'static str) -> FileDigest {
    if let Some(digest) = CAPTURES
        .with_borrow(|captures| captures.get(&(text.as_ptr() as usize, text.len())).copied())
    {
        return digest;
    }
    let digest = digest(text);
    retain_static(text, digest);
    digest
}
