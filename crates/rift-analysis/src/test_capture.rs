use rift_core::FileKey;

#[path = "test_capture/key.rs"]
mod key;
pub(crate) use key::captured_key;

thread_local! {
    static CAPTURES: std::cell::RefCell<std::collections::BTreeMap<String, FileKey>> = const { std::cell::RefCell::new(std::collections::BTreeMap::new()) };
}

pub(crate) fn retain_static(text: &str, file_key: FileKey) {
    CAPTURES.with_borrow_mut(|captures| captures.insert(text.to_owned(), file_key));
}

pub(crate) fn static_key(text: &str) -> FileKey {
    if let Some(file_key) = CAPTURES.with_borrow(|captures| captures.get(text).cloned()) {
        return file_key;
    }
    let file_key = captured_key(text);
    retain_static(text, file_key.clone());
    file_key
}
