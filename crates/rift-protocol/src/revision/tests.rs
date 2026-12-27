use serde_json::json;

use super::{REVISION_BYTES_MAX, Revision, RevisionPoint, RevisionViolation};
use crate::identity::SymbolNamespace;

const COMMIT: &str = "1f2080e49da12fee4431e6872630509355cd62d1";
const TREE: &str = "4e1b6c1ab5d6ddbd.1764460800000123";

fn violation(value: &str) -> String {
    let error = Revision::parse(value).expect_err("the spelling breaks the revision form");
    error.to_string()
}

#[test]
fn every_form_round_trips_through_its_spelling() {
    let accepted = [
        COMMIT.to_owned(),
        TREE.to_owned(),
        "main".to_owned(),
        "origin/release-1.2".to_owned(),
        "HEAD~2".to_owned(),
        Revision::staged().to_string(),
        "pkg:cargo/serde@1.0.228".to_owned(),
        "pkg:npm/@types/node@26.6.4".to_owned(),
        "pkg:stdlib/cpython@3.12.9".to_owned(),
        "pkg:pypi/demo@1!2.0.post1+local".to_owned(),
        "pkg:go/example.com/~~/demo@2026.10".to_owned(),
    ];
    for value in accepted {
        let revision = Revision::parse(&value).expect("accepted revision");
        assert_eq!(revision.to_string(), value);
    }
}

#[test]
fn a_git_revision_names_a_commit_only_with_a_complete_lowercase_id() {
    let commit = Revision::parse(COMMIT).expect("commit");
    assert_eq!(commit.point(), RevisionPoint::Commit(COMMIT));
    assert_eq!(commit, Revision::commit(COMMIT).expect("commit"));
    let short = Revision::parse("1f2080e").expect("short id");
    assert_eq!(short.point(), RevisionPoint::Reference("1f2080e"));
    let upper = COMMIT.to_uppercase();
    let reference = Revision::parse(&upper).expect("reference");
    assert_eq!(reference.point(), RevisionPoint::Reference(upper.as_str()));
    assert!(Revision::commit("main").is_err());
    assert_eq!(
        reference.git_revision().map(|revision| revision.0),
        Some(upper)
    );
}

#[test]
fn release_and_tree_forms_carry_their_coordinates_and_no_git_spelling() {
    let release = Revision::parse("pkg:cargo/serde@1.0.228").expect("ok");
    let owner = SymbolNamespace::Package {
        manager: "cargo".to_owned(),
        registry: "crates.io".to_owned(),
        name: "serde".to_owned(),
    };
    assert_eq!(
        release.point(),
        RevisionPoint::Release(&owner.address_namespace(), "1.0.228")
    );
    assert_eq!(
        release,
        Revision::release(&owner, "1.0.228").expect("release")
    );
    assert_eq!(release.release_version(), Some("1.0.228"));
    assert!(release.answers_for(&owner));
    assert_eq!(release.git_revision(), None);
    assert!(Revision::release(&owner, "1.0").is_err());
    assert!(Revision::release(&owner, "").is_err());
    let tree = Revision::tree(TREE).expect("tree");
    assert_eq!(tree.point(), RevisionPoint::Tree(TREE));
    assert_eq!(tree.git_revision(), None);
    assert_eq!(tree.release_version(), None);
    assert!(Revision::release(&SymbolNamespace::Local, "1.0.0").is_err());
    assert!(Revision::tree(COMMIT).is_err());
    for serial in ["0123", "18446744073709551616"] {
        assert!(Revision::tree(&format!("4e1b6c1ab5d6ddbd.{serial}")).is_err());
    }
    for serial in ["0", "18446744073709551615"] {
        assert!(Revision::tree(&format!("4e1b6c1ab5d6ddbd.{serial}")).is_ok());
    }
}

#[test]
fn each_broken_spelling_names_its_violation() {
    let long = "a".repeat(REVISION_BYTES_MAX + 1);
    let refused = [
        (long.as_str(), RevisionViolation::Length),
        ("", RevisionViolation::Structure),
        ("rift://symbol/git/main", RevisionViolation::Reference),
        ("main^2", RevisionViolation::Reference),
        ("HEAD@{1}", RevisionViolation::Reference),
        ("/main", RevisionViolation::Reference),
        // A serial has one spelling: no leading zero, no sign, and a `u64`.
        ("4e1b6c1ab5d6ddbd.+123", RevisionViolation::Reference),
        ("pkg:git", RevisionViolation::Release),
        ("pkg:cargo/serde", RevisionViolation::Release),
        ("pkg:local/app@1.0.0", RevisionViolation::Release),
        ("pkg:stdlib/cpython@3.12", RevisionViolation::Release),
        (
            "pkg:cargo/crates%2Eio/serde@1.0.228",
            RevisionViolation::Release,
        ),
        ("pkg:npm/@types@26.6.4", RevisionViolation::Release),
        ("pkg:stdlib/@3.12.9", RevisionViolation::Release),
        (
            "pkg:cargo/crates.io/serde@1.0.228",
            RevisionViolation::Release,
        ),
        ("pkg:cargo/serde@^1.0.0", RevisionViolation::Release),
        ("pkg:pypi/demo@>=1", RevisionViolation::Release),
        ("pkg:cargo/serde@1.0.228/src", RevisionViolation::Release),
    ];
    for (value, expected) in refused {
        let message = violation(value);
        assert!(
            message.contains("field revision") && message.contains(expected.as_str()),
            "refusal must name the revision field and its violation: value={value}, message={message}"
        );
    }
}

#[test]
fn release_constructor_enforces_wire_length() {
    let owner = |manager: &str, name: String| SymbolNamespace::Package {
        manager: manager.into(),
        registry: "registry.example".into(),
        name,
    };
    let oversized_name = format!("{}demo", "~/".repeat(2000));
    let version = "1".repeat(4096);
    assert!(matches!(
        Revision::release(&owner("custom", oversized_name), &version),
        Err(error) if error.message().contains(RevisionViolation::Length.as_str())
    ));
}

#[test]
fn serde_spells_the_revision_and_refuses_a_broken_one() {
    let revision = Revision::tree(TREE).expect("tree");
    let value = serde_json::to_value(&revision).expect("serialize");
    assert_eq!(value, json!(TREE));
    let decoded: Revision = serde_json::from_value(value).expect("deserialize");
    assert_eq!(decoded, revision);
    let refused = serde_json::from_value::<Revision>(json!("main^2"));
    assert!(refused.is_err());
}

/// The advertised pattern accepts every schema example and the codec accepts them too, so
/// the schema and the codec describe one form.
#[test]
fn the_schema_pattern_and_the_codec_accept_the_same_examples() {
    let schema = serde_json::to_value(schemars::schema_for!(Revision)).expect("schema");
    let validator = jsonschema::validator_for(&schema).expect("validator");
    let examples = schema["examples"].as_array().expect("examples");
    for example in examples {
        assert!(validator.is_valid(example), "pattern accepts {example}");
        let spelling = example.as_str().expect("string example");
        assert!(
            Revision::parse(spelling).is_ok(),
            "codec accepts {spelling}"
        );
    }
    assert!(!validator.is_valid(&json!("main^2")));
}
