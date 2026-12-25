use rift_core::FileKey;

#[path = "test_capture/key.rs"]
mod key;
pub(crate) use key::captured_key as digest;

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
