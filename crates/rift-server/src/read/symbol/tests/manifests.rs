//! Addresses of a project with a `Cargo.toml` that has syntax errors.

use super::{TestResult, build, rust_package, unreadable};

const KIT: &str = "rift://symbol/rust/kit/a#leaf";

/// The package `beacon`, which uses the registry, beside the package `kit` with the manifest
/// `kit`.
fn beacon_beside_kit(directory: &std::path::Path, kit: &str) -> TestResult {
    rust_package(directory, "pub mod config;\n")?;
    let manifest = std::fs::read_to_string(directory.join("Cargo.toml"))?;
    let used = "[dependencies]\nserde-json = '1'\nclock = { package = 'time', version = '1' }\n";
    std::fs::write(directory.join("Cargo.toml"), format!("{manifest}{used}"))?;
    for (path, text) in [
        ("kit/Cargo.toml", kit),
        ("kit/src/lib.rs", "pub mod a;\n"),
        ("kit/src/a.rs", "pub fn leaf() -> i32 { 1 }\n"),
        ("empty/Cargo.toml", "[package]\nname = 'empty'\n"),
    ] {
        let path = directory.join(path);
        std::fs::create_dir_all(path.parent().ok_or("parent")?)?;
        std::fs::write(path, text)?;
    }
    Ok(())
}

#[test]
fn an_address_of_a_crate_without_a_readable_name_names_the_manifest_and_line() -> TestResult {
    let directory = tempfile::tempdir()?;
    beacon_beside_kit(directory.path(), "[package]\nname =\nedition = '2021'\n")?;
    let service = build(directory.path())?;
    let named = unreadable(&service, KIT)?;
    let expected = "file kit/Cargo.toml has a syntax error at line 2";
    assert_eq!(named.as_deref(), Some(expected));

    let repaired = "[package]\nname = 'kit'\nedition = '2021'\n";
    std::fs::write(directory.path().join("kit/Cargo.toml"), repaired)?;
    let service = build(directory.path())?;
    assert_eq!(unreadable(&service, KIT)?, None);
    let request = serde_json::from_value(serde_json::json!({ "fqdn": KIT }))?;
    let read = service.symbol_candidates(&request, &service.local_context()?)?;
    assert_eq!(read.pagination.total, 1);
    Ok(())
}

#[test]
fn a_bare_flow_destination_in_an_unnamed_crate_reports_its_manifest() -> TestResult {
    let directory = tempfile::tempdir()?;
    beacon_beside_kit(directory.path(), "[package]\nname =\nedition = '2021'\n")?;
    std::fs::write(
        directory.path().join("src/lib.rs"),
        "pub fn start() { finish(); }\nfn finish() {}\n",
    )?;
    let service = build(directory.path())?;
    let params = serde_json::from_value(serde_json::json!({
        "from": "rift://symbol/rust/beacon#start", "to": KIT
    }))?;
    let error = service
        .flows_in_context(
            &params,
            &service.local_context()?,
            &rift_index::ProviderClaims::default(),
            |record| record,
            None,
        )
        .err()
        .ok_or("the missing destination must name its unreadable manifest")?;
    assert_eq!(
        error.slug(),
        rift_error::errors::server::read_manifest_unreadable::SLUG
    );
    assert_eq!(
        error.message(),
        "file kit/Cargo.toml has a syntax error at line 2"
    );
    Ok(())
}

/// Another part of the manifest does not hide the name.
#[test]
fn a_symbol_keeps_its_address_beside_a_syntax_error_in_the_manifest() -> TestResult {
    let directory = tempfile::tempdir()?;
    let kit = "[package]\nname = 'kit'\nedition = '2021'\n[dependencies]\nserde =\n";
    beacon_beside_kit(directory.path(), kit)?;
    let service = build(directory.path())?;
    let request = serde_json::from_value(serde_json::json!({ "fqdn": KIT }))?;
    let read = service.symbol_candidates(&request, &service.local_context()?)?;
    assert_eq!(read.pagination.total, 1);
    assert_eq!(
        unreadable(&service, "rift://symbol/rust/kit/a#missing")?,
        None
    );
    // A workspace without a package has no crate name to hide.
    std::fs::write(
        directory.path().join("Cargo.toml"),
        "[workspace]\nmembers = [\n[x]\n",
    )?;
    let service = build(directory.path())?;
    assert_eq!(
        unreadable(&service, "rift://symbol/rust/other#missing")?,
        None
    );
    Ok(())
}

/// The names of these crates are known without the manifest that cannot be read.
#[test]
fn an_address_of_a_known_crate_keeps_its_answer_beside_a_syntax_error() -> TestResult {
    let directory = tempfile::tempdir()?;
    beacon_beside_kit(directory.path(), "[package]\nname =\nedition = '2021'\n")?;
    let service = build(directory.path())?;
    for address in [
        "rift://symbol/rust/beacon/config#load_config",
        "rift://symbol/rust/beacon/config#missing",
        "rift://symbol/rust/empty#missing",
        "rift://symbol/rust/tool#missing",
        "rift://symbol/rust/serde_json#Value",
        "rift://symbol/rust/clock#Date",
        "rift://symbol/rust/time#Date",
        "rift://symbol/rust/std/io#Read",
        "rift://symbol/python/kit/a#leaf",
    ] {
        assert_eq!(unreadable(&service, address)?, None, "{address}");
    }
    Ok(())
}

#[test]
fn explicit_library_survives_broken_discovery_but_not_an_unreadable_name() -> TestResult {
    let directory = tempfile::tempdir()?;
    let manifest = "[package]\nname = 'kit'\nautolib =\n[lib]\n\"n\\u0061me\" = 'kit_api'\npath = 'src/lib.rs'\n";
    beacon_beside_kit(directory.path(), manifest)?;
    let address = "rift://symbol/rust/kit_api/a#leaf";
    let service = build(directory.path())?;
    let request = serde_json::from_value(serde_json::json!({"fqdn": address}))?;
    assert_eq!(
        service
            .symbol_candidates(&request, &service.local_context()?)?
            .pagination
            .total,
        1
    );
    let broken = manifest
        .replace("autolib =\n", "")
        .replace(" = 'kit_api'", " =");
    std::fs::write(directory.path().join("kit/Cargo.toml"), broken)?;
    let service = build(directory.path())?;
    for name in [KIT, address] {
        assert_eq!(
            unreadable(&service, name)?.as_deref(),
            Some("file kit/Cargo.toml has a syntax error at line 4")
        );
    }
    Ok(())
}

#[test]
fn unknown_owners_list_each_manifest_and_leave_known_crates_alone() -> TestResult {
    let directory = tempfile::tempdir()?;
    let broken = "[package]\nname =\n";
    beacon_beside_kit(directory.path(), broken)?;
    std::fs::write(directory.path().join("empty/Cargo.toml"), broken)?;
    let service = build(directory.path())?;
    assert_eq!(
        unreadable(&service, KIT)?.as_deref(),
        Some(
            "several unreadable manifests could name the crate: empty/Cargo.toml (syntax error at line 2), kit/Cargo.toml"
        )
    );
    for known in ["beacon", "clock", "time", "serde_json"] {
        assert_eq!(
            unreadable(&service, &format!("rift://symbol/rust/{known}#missing"))?,
            None
        );
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn a_denied_manifest_is_reported_from_the_publication() -> TestResult {
    let (directory, service) = super::built_beside_closed(
        &[
            ("kit/Cargo.toml", "[package]\nname = 'kit'\n"),
            ("kit/src/lib.rs", "pub mod a;\n"),
            ("kit/src/a.rs", "pub fn leaf() {}\n"),
        ],
        &["kit/Cargo.toml"],
        0o000,
    )?;
    assert_eq!(
        unreadable(&service, KIT)?.as_deref(),
        Some("file kit/Cargo.toml cannot be opened: permission denied")
    );
    let repaired = build(directory.path())?;
    assert_eq!(unreadable(&repaired, KIT)?, None);
    Ok(())
}
