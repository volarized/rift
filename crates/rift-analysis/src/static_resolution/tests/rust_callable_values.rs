//! Immutable initializers need no assignment scan.

use super::rust_read_values::{ROOT, calls};

#[test]
fn unrelated_writes_do_not_change_an_immutable_function_value() {
    let source = "pub fn free() {} pub fn run(mut items: [u8; 1]) {
        let f = free; items[0] = 1; f(); }";
    assert_eq!(calls(source, "f()"), [format!("{ROOT}#free")]);
}

#[test]
fn a_conditional_function_initializer_has_no_certain_target() {
    let source = "pub fn free() {} pub fn run() {
        #[cfg(feature = \"wide\")] let f = free; f(); }";
    assert!(calls(source, "f()").is_empty());
}
