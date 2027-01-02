//! Appending an unread Rust declaration does not modify an untouched function.

use super::*;

#[test]
fn rust_change_keeps_untouched_functions_out_of_a_damaged_file() -> TestResult {
    let fixture = Fixture::baseline(&[
        ("Cargo.toml", "[package]\nname='kit'\nversion='0.1.0'\n"),
        ("src/lib.rs", "pub mod a;\npub mod c;\n"),
        ("src/a.rs", "pub fn leaf() {}\n"),
        ("src/c.rs", "pub fn user() { crate::a::leaf() }\n"),
    ])?;
    let root = fixture.directory.path();
    for (path, healthy) in [
        ("src/a.rs", "pub fn leaf() {}\n"),
        ("src/lib.rs", "pub mod a;\npub mod c;\n"),
    ] {
        for tail in [
            "pub fn draft() { if true {}\n",
            "pub fn draft() { match 1 { _ => {} }\n",
        ] {
            fs::write(root.join(path), format!("{healthy}{tail}"))?;
            let current = published(root)?;
            let answer = uncommitted_changes(&current)?;
            for change in &answer.changes {
                let names = [change.before.as_ref(), change.after.as_ref()];
                for side in names.into_iter().flatten() {
                    assert!(
                        !side.fqdn.as_ref().is_some_and(|identity| {
                            [
                                "rift://symbol/rust/kit/a#leaf",
                                "rift://symbol/rust/kit/c#user",
                            ]
                            .contains(&identity.as_str())
                        }),
                        "{path}: {change:?}"
                    );
                }
            }
            fs::write(root.join(path), healthy)?;
        }
    }
    Ok(())
}

#[test]
fn rust_an_unread_module_line_keeps_its_presence_refusal() -> TestResult {
    let fixture = Fixture::baseline(&[
        ("Cargo.toml", "[package]\nname='kit'\nversion='0.1.0'\n"),
        ("src/lib.rs", "pub mod a;\npub mod ;\n"),
        ("src/a.rs", "pub fn leaf() {}\n"),
        ("src/c.rs", "pub fn user() {}\n"),
    ])?;
    let current = published(fixture.directory.path())?;
    let known = rift_protocol::read::SymbolAddress::parse("rift://symbol/rust/kit/a#leaf")?;
    let unknown = rift_protocol::read::SymbolAddress::parse("rift://symbol/rust/kit/c#user")?;
    assert!(matches!(
        current.symbol_presence(&known, None)?,
        crate::read::SymbolPresence::Found(_)
    ));
    assert!(matches!(
        current.symbol_presence(&unknown, None)?,
        crate::read::SymbolPresence::Unavailable(_)
    ));
    Ok(())
}
