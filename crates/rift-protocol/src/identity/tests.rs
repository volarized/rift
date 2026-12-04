use super::{
    Registry, SYMBOL_FQDN_BYTES_MAX, SymbolFqdn, SymbolNamespace, SymbolPath,
    source_unit_is_project,
};
use crate::read::Language;

const REVISION: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

#[test]
fn test_released_source_owner_and_path_round_trip() {
    for value in [
        "rift://source/cargo/example/~/src/lib.rs",
        "rift://source/npm/@types/node/~/fs.d.ts",
        "rift://source/npm/example/~/src/file~2.ts",
        "rift://source/stdlib/cpython/~/Lib/sys.py",
    ] {
        let (owner, path) =
            super::parse_released_source_identity(value).expect("canonical source owner");
        assert_eq!(
            super::released_source_identity(&owner, &path).expect("canonical source path"),
            value
        );
    }
    for invalid in [
        "rift://source/cargo/example@1.0.0/~/src/lib.rs",
        "rift://source/stdlib/cpython@3.12.9/~/Lib/sys.py",
        "rift://source/stdlib/cpython",
        "rift://source/cargo/crates.io/example/src/lib.rs",
        "rift://source/cargo/example/~/../lib.rs",
        "rift://source/cargo/example/~/%2Flib.rs",
        "rift://source/cargo/example/~/%6Cib.rs",
        "rift://source/cargo/example/~/lib.rs?rev=x",
        "rift://source/local/rust/lib.rs",
    ] {
        assert!(
            super::parse_released_source_identity(invalid).is_err(),
            "{invalid}"
        );
    }
}

#[test]
fn test_source_unit_boundary_keeps_resolvers_paths_and_released_owners_distinct() {
    use crate::read::SourceUnitId;

    for (value, released) in [
        ("rift://source/project/src/file~2.rs", false),
        (
            "rift://source/project/registry.example/demo@1.0.0/file.rs",
            false,
        ),
        (
            "rift://source/custom/registry.example/demo@1.0.0/file.rs",
            false,
        ),
        ("rift://source/project/src/caf%C3%A9%20file.rs", false),
        ("rift://source/project/src/cafe%CC%81.rs", false),
        ("rift://source/cargo/demo/~/src/lib.rs", true),
        ("rift://source/npm/@types/node/~/fs~2.d.ts", true),
        ("rift://source/stdlib/cpython/~/Lib/sys.py", true),
        ("rift://source/pypi/demo/~/notebook.ipynb/cell:2", true),
    ] {
        let (owner, _) = super::parse_source_unit_identity(value).expect("canonical source unit");
        assert_eq!(owner.is_some(), released, "{value}");
        let id = SourceUnitId::parse(value).expect("typed source unit");
        assert_eq!(id.as_str(), value);
        assert_eq!(
            serde_json::from_value::<SourceUnitId>(serde_json::json!(value))
                .expect("source unit JSON"),
            id
        );
    }
    for value in [
        "rift://source/project/",
        "rift://source/project/a//b",
        "rift://source/project/../file.rs",
        "rift://source/project/%2E/file.rs",
        "rift://source/project/src%2Flib.rs",
        "rift://source/project/src/%7E2.rs",
        "rift://source/project/src/%FF.rs",
        "rift://source/project/src/%G0.rs",
        "rift://source/project/src/%1.rs",
        "rift://source/project/src/%0A.rs",
        "rift://source/project/C:/file.rs",
        "rift://source/project/src%5Clib.rs",
        "rift://source/Project/file.rs",
        "rift://source/cargo/demo@1.0.0/~/lib.rs",
        "rift://source/stdlib/cpython@3.12.9/~/Lib/sys.py",
        "rift://source/npm/demo/~/file%7E2.ts",
    ] {
        assert!(SourceUnitId::parse(value).is_err(), "{value}");
        assert!(
            serde_json::from_value::<SourceUnitId>(serde_json::json!(value)).is_err(),
            "{value}"
        );
    }
    let custom: SymbolNamespace = SymbolNamespace::Package {
        manager: "custom".into(),
        registry: "registry.example".into(),
        name: "demo".into(),
    };
    assert!(super::released_source_identity(&custom, "file.rs").is_err());
}

pub(super) fn error_violation(error: &rift_error::RiftError) -> String {
    assert_eq!(error.slug().as_str(), "rift.core.symbol_fqdn_invalid");
    error
        .context()
        .find(|(key, _)| *key == "violation")
        .expect("registered violation evidence")
        .1
}

#[test]
fn test_source_unit_boundary_checks_decoded_and_encoded_limits() {
    use crate::read::SourceUnitId;
    let exact_path = format!("rift://source/project/{}", "a".repeat(4096));
    assert!(SourceUnitId::parse(&exact_path).is_ok());
    assert!(SourceUnitId::parse(&format!("{exact_path}a")).is_err());
    let overhead = "rift://source/project/".len();
    let budget = SYMBOL_FQDN_BYTES_MAX - overhead;
    let encoded = format!("{}{}", "%25".repeat(budget / 3), "a".repeat(budget % 3));
    let exact_wire = format!("rift://source/project/{encoded}");
    assert_eq!(exact_wire.len(), SYMBOL_FQDN_BYTES_MAX);
    assert!(SourceUnitId::parse(&exact_wire).is_ok());
    let error = super::parse_source_unit_identity(&format!("{exact_wire}a"))
        .expect_err("encoded address exceeds the byte limit");
    assert_eq!(error.slug().as_str(), "rift.core.source_unit_id_too_long");
}

#[test]
fn test_source_unit_schema_preserves_owner_boundaries_and_relative_paths() {
    use crate::read::SourceUnitId;
    let schema = serde_json::to_value(schemars::schema_for!(SourceUnitId)).expect("source schema");
    let validator = jsonschema::validator_for(&schema).expect("source pattern compiles");
    for (value, accepted) in [
        ("rift://source/project/src/file~2.rs", true),
        (
            "rift://source/custom/registry.example/demo@1.0.0/file.rs",
            true,
        ),
        ("rift://source/npm/@types/node/~/fs~2.d.ts", true),
        ("rift://source/stdlib/cpython/~/Lib/sys.py", true),
        ("rift://source/project/src/cafe%CC%81.rs", true),
        ("rift://source/cargo/demo@1.0.0/~/src/lib.rs", false),
        ("rift://source/stdlib/cpython@3.12.9/~/Lib/sys.py", false),
        ("rift://source/project/src//lib.rs", false),
        ("rift://source/project/src/../lib.rs", false),
        ("rift://source/project/src%2Flib.rs", false),
        ("rift://source/project/src%5Clib.rs", false),
        ("rift://source/project/src%2flib.rs", false),
        ("rift://source/project/src/%0A.rs", false),
        ("rift://source/project/src/%7F.rs", false),
        ("rift://source/project/.", false),
        ("rift://source/stdlib/cpython/~/C:/sys.py", false),
        ("rift://source/project/C:/file.rs", false),
        ("rift://source/npm/demo/~/file%7E2.ts", false),
    ] {
        assert_eq!(
            validator.is_valid(&serde_json::json!(value)),
            accepted,
            "schema: {value}"
        );
        assert_eq!(
            SourceUnitId::parse(value).is_ok(),
            accepted,
            "codec: {value}"
        );
    }
}

#[test]
fn source_unit_project_scope_uses_the_canonical_resolver() {
    for (address, project) in [
        ("rift://source/project/src/lib.rs", true),
        ("rift://source/project2/src/lib.rs", false),
        ("rift://source/cargo2/src/lib.rs", false),
        ("rift://source/cargo/beacon/~/src/lib.rs", false),
        ("rift://source/npm/@types/node/~/index.d.ts", false),
        ("rift://source/stdlib/python/~/sys/__init__.pyi", false),
    ] {
        assert_eq!(
            source_unit_is_project(address).expect("canonical source scope"),
            project
        );
        assert_eq!(
            crate::read::SourceUnitId::parse(address)
                .expect("canonical source")
                .is_project(),
            project
        );
    }
    for address in [
        "rift://source/project/../secret.rs",
        "rift://source/%70roject/src/lib.rs",
        "rift://source/project/src%2Flib.rs",
        "rift://source/cargo/beacon@1.0.0/~/src/lib.rs",
    ] {
        assert!(source_unit_is_project(address).is_err());
        assert!(!crate::read::SourceUnitId(address.to_owned()).is_project());
    }
}

#[test]
fn source_unit_refusals_name_the_physical_address() {
    use crate::read::SourceUnitId;

    for (value, slug) in [
        (
            "rift://source/project/../lib.rs",
            "rift.core.source_unit_id_invalid_address",
        ),
        (
            "rift://source/project/%FF.rs",
            "rift.core.source_unit_id_invalid_encoding",
        ),
        (
            "rift://source/project/src%2Flib.rs",
            "rift.core.source_unit_id_non_canonical",
        ),
        (
            "rift://source/cargo/demo@1.0.0/~/lib.rs",
            "rift.core.source_unit_id_invalid_address",
        ),
    ] {
        let error = SourceUnitId::parse(value).expect_err("invalid physical address");
        assert_eq!(error.slug().as_str(), slug, "{value}");
    }
    let oversized = format!(
        "rift://source/project/{}",
        "x".repeat(SYMBOL_FQDN_BYTES_MAX)
    );
    let error = SourceUnitId::parse(&oversized).expect_err("source address exceeds the byte limit");
    assert_eq!(error.slug().as_str(), "rift.core.source_unit_id_too_long");
}

#[test]
fn test_source_digest_requires_full_lowercase_sha256() {
    let digest = super::SourceDigest::parse(&"a".repeat(64)).expect("full digest");
    assert_eq!(digest.as_str(), "a".repeat(64));
    assert_eq!(
        serde_json::from_str::<super::SourceDigest>(
            &serde_json::to_string(&digest).expect("serialize")
        )
        .expect("deserialize"),
        digest
    );
    for value in [
        "",
        "12345678",
        &"a".repeat(63),
        &"a".repeat(65),
        &"A".repeat(64),
        &"g".repeat(64),
    ] {
        let error = super::SourceDigest::parse(value).expect_err("invalid digest");
        assert_eq!(error.slug(), rift_error::errors::core::digest_invalid::SLUG);
        assert!(serde_json::from_value::<super::SourceDigest>(serde_json::json!(value)).is_err());
    }
    let schema = schemars::schema_for!(super::SourceDigest);
    assert_eq!(schema.get("minLength"), Some(&serde_json::json!(64)));
    assert_eq!(schema.get("maxLength"), Some(&serde_json::json!(64)));
}

#[test]
fn test_typed_symbol_fqdn_conversion_preserves_wire_and_rejects_incomplete_owners() {
    let identity =
        SymbolFqdn::parse("rift://symbol/local/~/rust/app#parse").expect("logical identity");
    let wire = identity.clone();
    assert_eq!(
        SymbolFqdn::parse(wire.as_str()).expect("validated identity"),
        identity
    );
    assert_eq!(wire.into_string(), identity.as_str().to_owned());
    for (registry, name) in [(":", "demo"), ("npmjs.org", "@scope")] {
        let owner = SymbolNamespace::Package {
            manager: "npm".into(),
            registry: registry.into(),
            name: name.into(),
        };
        assert!(
            SymbolFqdn::new(
                owner,
                &language(),
                &SymbolPath::from_module(vec!["demo".into()])
            )
            .is_err()
        );
    }
}

#[test]
fn test_released_source_full_encoded_bound() {
    let owner = SymbolNamespace::Package {
        manager: "npm".to_owned(),
        registry: "registry.example".to_owned(),
        name: "example".to_owned(),
    };
    let prefix = "rift://source/npm/example/~/";
    let budget = SYMBOL_FQDN_BYTES_MAX - prefix.len();
    let path = format!("{}{}", "%".repeat(budget / 3), "x".repeat(budget % 3));
    let value = super::released_source_identity(&owner, &path).expect("encoded ceiling");
    assert_eq!(value.len(), SYMBOL_FQDN_BYTES_MAX);
    assert!(super::parse_released_source_identity(&value).is_ok());
    assert!(super::released_source_identity(&owner, &(path + "x")).is_err());
    assert!(super::parse_released_source_identity(&(value + "x")).is_err());
}

fn language() -> Language {
    Language::from_identity_segment("rust").expect("language fixture")
}

#[test]
fn test_canonical_owners_round_trip_without_losing_hierarchy() {
    for value in [
        "rift://symbol/local/~/rust/app/parser#parse",
        "rift://symbol/local@service/~/rust/app/parser#parse",
        "rift://symbol/cargo/tokio/~/rust/tokio/sync/mpsc#Sender",
        "rift://symbol/npm/@types/node/~/typescript/node/buffer#Buffer",
        "rift://symbol/pypi/click/~/python/click/core#Command",
        "rift://symbol/stdlib/cpython/~/python/builtins#len",
        "rift://symbol/npm/demo/~/javascript/demo#export",
        "rift://symbol/custom/demo/~/rust/demo#export",
        "rift://symbol/local/~/typescript:tsx/@file/src/Button.tsx#Button",
        "rift://symbol/local/~/java/@file/src/main/java/example/Parser.java#Parser/parse",
        "rift://symbol/local@service/~/kotlin/org/example#Parser/parse",
    ] {
        let identity =
            SymbolFqdn::parse(value).unwrap_or_else(|error| panic!("{value}: {error:?}"));
        assert_eq!(identity.as_str().to_owned(), value);
        let json = serde_json::to_string(&identity).expect("serialize identity");
        assert_eq!(
            serde_json::from_str::<SymbolFqdn>(&json).expect("deserialize identity"),
            identity
        );
    }
}

const PACKAGE_COORDINATE_CASES: [(&str, &str, &str, &str, &str, &str); 10] = [
    (
        "go",
        "github.com/Azure/azure-sdk-for-go/sdk/azcore",
        "github.com/Azure/azure-sdk-for-go/sdk/azcore",
        "go",
        "azcore",
        "Client/Do",
    ),
    (
        "go",
        "example.com/~/x",
        "example.com/~~/x",
        "go",
        "x/~/y",
        "Thing/~",
    ),
    (
        "go",
        "example.com/~~/x",
        "example.com/~~~/x",
        "go",
        "x",
        "Thing",
    ),
    (
        "go",
        "example.com/~user/x",
        "example.com/~user/x",
        "go",
        "x",
        "Thing",
    ),
    (
        "maven",
        "org.typelevel:cats-core_2.13",
        "org.typelevel:cats-core_2.13",
        "scala",
        "cats",
        "Functor",
    ),
    (
        "npm",
        "@Types/Node",
        "@Types/Node",
        "typescript:tsx",
        "node:buffer",
        "Buffer",
    ),
    ("npm", "~", "~~", "javascript", "sample", "Thing"),
    (
        "cargo",
        "Inflector",
        "Inflector",
        "rust",
        "inflector",
        "cases",
    ),
    (
        "composer",
        "symfony/console",
        "symfony/console",
        "php",
        "Symfony/Component/Console",
        "Application",
    ),
    (
        "hackage",
        "QuickCheck",
        "QuickCheck",
        "haskell",
        "Test/QuickCheck",
        "Arbitrary",
    ),
];

#[test]
fn package_coordinates_end_at_the_first_boundary() {
    let schema = schemars::schema_for!(SymbolFqdn);
    let schema = serde_json::to_value(schema).expect("FQDN schema");
    let validator = jsonschema::validator_for(&schema).expect("FQDN pattern");
    for (manager, name, spelling, language, module, fragment) in PACKAGE_COORDINATE_CASES {
        let namespace = SymbolNamespace::Package {
            manager: manager.into(),
            registry: "registry.example".into(),
            name: name.into(),
        };
        let prefix = format!("rift://symbol/{manager}/{spelling}/~/");
        let value = format!("{prefix}{language}/{module}#{fragment}");
        let expected_language = Language::from_identity_segment(language).expect("language");
        let expected_path = SymbolPath::declaration(
            module.split('/').map(str::to_owned).collect(),
            fragment.split('/').map(str::to_owned).collect(),
        );
        assert!(validator.is_valid(&serde_json::json!(&value)), "{value}");
        assert_eq!(namespace.symbol_prefix(), prefix);
        assert_eq!(
            SymbolFqdn::new(namespace.clone(), &expected_language, &expected_path)
                .unwrap_or_else(|error| panic!("{value}: {error}"))
                .as_str(),
            value
        );
        let parsed = SymbolFqdn::parse(&value).expect("canonical FQDN");
        assert_eq!(parsed.namespace(), namespace.address_namespace());
        assert_eq!(parsed.language(), expected_language);
        assert_eq!(parsed.path(), expected_path);
    }
}

#[test]
fn local_profile_dialect_and_module_keep_their_own_colons() {
    let value = "rift://symbol/local@sdk:docs/~/typescript:tsx/node:buffer#Buffer";
    let parsed = SymbolFqdn::parse(value).expect("canonical FQDN");
    assert_eq!(
        parsed.namespace(),
        SymbolNamespace::NamedProfileLocal {
            project: "sdk".into(),
            name: "docs".into(),
        }
    );
    assert_eq!(parsed.language().dialect.as_deref(), Some("tsx"));
    assert_eq!(parsed.path().module(), ["node:buffer"]);
    assert_eq!(parsed.path().declarations(), ["Buffer"]);
}

#[test]
fn namespace_iris_use_the_same_package_coordinates_as_fqdns() {
    let namespace = SymbolNamespace::Package {
        manager: "go".into(),
        registry: (),
        name: "example.com/~/x".into(),
    };
    let iri = namespace.namespace_iri().expect("canonical namespace");
    let spelling = "go/example.com/~~/x";
    assert_eq!(iri, format!("rift://namespace/{spelling}"));
    assert_eq!(
        namespace.symbol_prefix(),
        format!("rift://symbol/{spelling}/~/")
    );
    assert_eq!(
        SymbolNamespace::<()>::Local
            .namespace_iri()
            .expect("local namespace"),
        "rift://namespace/local"
    );
}

#[test]
fn scoped_package_symbol_binds_distinct_registries() {
    let address = "rift://symbol/npm/@scope/parser/~/typescript/@scope/parser/sub#default";
    let symbol = SymbolFqdn::parse(address).expect("scoped package symbol");
    assert_eq!(symbol.path().module(), ["@scope", "parser", "sub"]);
    assert_eq!(symbol.path().declarations(), ["default"]);
    assert_eq!(symbol.language().name, "typescript");
    assert!(symbol.namespace().with_registry(None).is_err());

    let registry = Registry::parse("npmjs.org").expect("public registry");
    let public = symbol
        .namespace()
        .with_registry(Some(&registry))
        .expect("public owner");
    let registry = Registry::parse("registry.example/npm").expect("registry endpoint");
    let other = symbol
        .namespace()
        .with_registry(Some(&registry))
        .expect("other owner");
    assert_ne!(public, other);
    for owner in [public.clone(), other.clone()] {
        assert!(symbol.matches_namespace(&owner));
        let constructed =
            SymbolFqdn::new(owner, &symbol.language(), &symbol.path()).expect("canonical symbol");
        assert_eq!(constructed.as_str().to_owned(), address);
    }
    let source = super::released_source_identity(&other, "src/sub.ts").expect("source identity");
    assert_eq!(source, "rift://source/npm/@scope/parser/~/src/sub.ts");
    assert_eq!(
        super::parse_released_source_identity(&source)
            .expect("source owner")
            .0,
        other.address_namespace()
    );
    assert_eq!(
        super::released_source_identity(&public, "src/sub.ts").expect("source identity"),
        source
    );
    let release = crate::revision::Revision::release(&other, "1.0.0").expect("release identity");
    assert_eq!(
        release.to_string(),
        "rift://revision/npm/@scope/parser@1.0.0"
    );
    assert!(release.answers_for(&other));
    assert_eq!(
        release,
        crate::revision::Revision::release(&public, "1.0.0").expect("release identity")
    );
    assert!(
        SymbolFqdn::parse(
            "rift://symbol/npm/npmjs.org/~/@scope/parser/typescript/@scope%2Fparser%2Fsub/default"
        )
        .is_err()
    );
}

#[test]
fn test_registry_endpoint_preserves_path_and_refuses_credentials_and_selectors() {
    for (input, expected) in [
        ("https://REGISTRY.example:443/", "registry.example"),
        (
            "https://registry.example/npm/releases",
            "registry.example/npm/releases",
        ),
        (
            "https://registry.example:8443/npm",
            "registry.example:8443/npm",
        ),
    ] {
        assert_eq!(
            super::canonical_registry_endpoint(input).expect("accepted endpoint"),
            expected
        );
    }
    for input in [
        "http://registry.example",
        "https://user:secret@registry.example/npm",
        "https://registry.example/npm?token=secret",
        "https://registry.example/npm#release",
        "https://registry.example/\n",
    ] {
        assert!(
            super::canonical_registry_endpoint(input).is_err(),
            "invalid endpoint"
        );
    }
    assert!(super::canonical_registry_endpoint(&"x".repeat(4097)).is_err());
}

#[test]
fn test_package_owner_requires_registry_and_runtime_has_no_registry() {
    use crate::read::{PackageIdentity, RuntimeIdentity};
    let json = serde_json::json!({"manager":"cargo", "registry":"crates.io", "name":"demo", "version":"1.0.0"});
    let package: PackageIdentity = serde_json::from_value(json.clone()).expect("package");
    assert!(
        matches!(package.namespace().expect("namespace"), SymbolNamespace::Package { registry, .. } if registry == "crates.io")
    );
    assert_eq!(
        package.release().expect("release").to_string(),
        "rift://revision/cargo/demo@1.0.0"
    );
    let mut ranged = json.clone();
    ranged["version"] = serde_json::json!("^1.0");
    assert!(serde_json::from_value::<PackageIdentity>(ranged).is_err());
    let runtime = RuntimeIdentity {
        runtime: "cpython".into(),
        version: "3.12.9".into(),
    };
    assert!(matches!(
        runtime.namespace().expect("runtime"),
        SymbolNamespace::Runtime { .. }
    ));
    assert_eq!(
        runtime.release().expect("release").to_string(),
        "rift://revision/stdlib/cpython@3.12.9"
    );
    let partial = RuntimeIdentity {
        runtime: "cpython".into(),
        version: "3.12".into(),
    };
    assert!(partial.namespace().is_err());
    for registry in [
        "",
        "https://crates.io",
        "user:secret@crates.io",
        "crates.io?token=secret",
    ] {
        let mut invalid = json.clone();
        invalid["registry"] = serde_json::json!(registry);
        assert!(serde_json::from_value::<PackageIdentity>(invalid).is_err());
    }
    let mut absent = json;
    absent.as_object_mut().expect("object").remove("registry");
    assert!(serde_json::from_value::<PackageIdentity>(absent).is_err());
}

#[test]
fn test_full_endpoint_width_obeys_final_encoded_identity_bound() {
    let registry = format!(
        "registry.example/{}",
        "x".repeat(4096 - "registry.example/".len())
    );
    let owner = SymbolNamespace::Package {
        manager: "cargo".into(),
        registry,
        name: "demo".into(),
    };
    owner.validate().expect("owner at endpoint bound");
    let base = SymbolFqdn::new(
        owner.clone(),
        &language(),
        &SymbolPath::from_module(vec!["demo".into()]),
    )
    .expect("short path");
    assert_eq!(
        base.as_str().to_owned(),
        "rift://symbol/cargo/demo/~/rust/demo"
    );
    let remaining = super::SYMBOL_FQDN_BYTES_MAX - base.as_str().to_owned().len();
    let at = SymbolFqdn::new(
        owner.clone(),
        &language(),
        &SymbolPath::from_module(vec![format!("demo{}", "x".repeat(remaining))]),
    )
    .expect("final width");
    assert_eq!(at.as_str().to_owned().len(), super::SYMBOL_FQDN_BYTES_MAX);
    assert!(
        SymbolFqdn::new(
            owner,
            &language(),
            &SymbolPath::from_module(vec![format!("demo{}", "x".repeat(remaining + 1))]),
        )
        .is_err()
    );
}

#[test]
fn test_component_escaping_preserves_data_and_rejects_alternate_spellings() {
    let identity = SymbolFqdn::new(
        SymbolNamespace::Local,
        &language(),
        &SymbolPath::declaration(vec!["app".into()], vec!["café/part%~2#1".into()]),
    )
    .expect("escaped names");
    let expected = "rift://symbol/local/~/rust/app#caf%C3%A9%2Fpart%25~2%231";
    assert_eq!(identity.as_str().to_owned(), expected);
    assert_eq!(
        SymbolFqdn::parse(expected).expect("canonical names"),
        identity
    );
    for value in [
        "%61pp",
        "caf%c3%a9",
        "café",
        "name%",
        "name%GG",
        "name%7E2",
        "name?view=latest",
        "name#1234",
    ] {
        let value = format!("rift://symbol/local/~/rust/app#{value}");
        assert_eq!(
            SymbolFqdn::parse(&value)
                .err()
                .map(|error| error_violation(&error)),
            Some("Noncanonical".to_owned()),
            "{value}"
        );
    }
    assert_eq!(
        SymbolFqdn::parse("rift://symbol/local/~/rust/app#%FF")
            .err()
            .map(|error| error_violation(&error)),
        Some("Encoding".to_owned())
    );
}

#[test]
fn test_occurrence_suffixes_are_refused_as_noncanonical_names() {
    let literal = SymbolFqdn::new(
        SymbolNamespace::Local,
        &language(),
        &SymbolPath::declaration(vec!["app".into()], vec!["anonymous~2".into()]),
    )
    .expect("literal tilde");
    assert_eq!(
        literal.as_str().to_owned(),
        "rift://symbol/local/~/rust/app#anonymous~2"
    );
    assert_eq!(
        SymbolFqdn::parse(literal.as_str()).expect("literal tilde"),
        literal
    );
    for suffix in [
        format!("~2?rev={REVISION}"),
        format!("~1?rev={REVISION}&rev={REVISION}"),
        "~0?rev=1234".to_owned(),
        "?rev=1234".to_owned(),
        "%7E2".to_owned(),
    ] {
        let value = format!("rift://symbol/local/~/rust/app#anonymous{suffix}");
        assert_eq!(
            SymbolFqdn::parse(&value)
                .err()
                .map(|error| error_violation(&error)),
            Some("Noncanonical".to_owned()),
            "{value}"
        );
        assert!(
            serde_json::from_value::<SymbolFqdn>(serde_json::json!(value)).is_err(),
            "{value}"
        );
    }
}

#[test]
fn test_invalid_structure_names_owners_and_versions_are_refused() {
    for value in [
        "rift://symbol/rust/src/lib.rs/Beacon",
        "rift://symbol/local/rust/app#Name",
        "rift://symbol/stdlib/cpython/python/builtins#len",
        "rift://symbol/cargo/demo/rust/demo#Name",
        "rift://symbol/go/github.com/%7E/~/go/repo#Name",
        "rift://symbol/go/github.com/%2Fname/~/go/repo#Name",
        "rift://symbol/local/~/rust",
        "rift://symbol/local/~//Name",
        "rift://source/project/README.md",
        "rift://symbol/local@/~/rust/app#Name",
        "rift://symbol/local@all/~/rust/app#Name",
        "rift://symbol/local@Upper/~/rust/app#Name",
        "rift://symbol/global/demo/~/rust/app#Name",
        "rift://symbol/stdlib/registry.example/~/rust/app#Name",
        "rift://symbol/local/~/rust/",
        "rift://symbol/local/~/rust/app//module#Name",
        "rift://symbol/local/~/rust/app/..#Name",
        "rift://symbol/local/~/rust/app/%2E#Name",
        "rift://symbol/local/~/rust/app#%00",
        "rift://symbol/local/~/rust/app#%0A",
        "rift://symbol/local/~/Rust/app#Name",
        "rift://symbol/local/~/typescript::tsx/app#Name",
        "rift://symbol/cargo/demo@1.0.0/~/rust/demo#Name",
        "rift://symbol/npm/@types/node@26.6.4/~/typescript/node#Buffer",
        "rift://symbol/pypi/Demo/~/python/demo#Name",
        "rift://symbol/pypi/demo_name/~/python/demo#Name",
        "rift://symbol/npm/@scope/demo/~/Name",
        "rift://symbol/npm/@Scope//name/~/javascript/name#Name",
        "rift://symbol/npm/scope%2Fname/~/javascript/name#Name",
        "rift://symbol/stdlib/cpython@3.12.9/~/python/builtins#Name",
    ] {
        assert!(SymbolFqdn::parse(value).is_err(), "{value}");
        assert!(
            serde_json::from_value::<SymbolFqdn>(serde_json::json!(value)).is_err(),
            "{value}"
        );
    }
}

#[test]
fn test_length_bound_applies_before_decode_and_after_encoding() {
    let prefix = "rift://symbol/local/~/rust/";
    let exact = format!(
        "{prefix}{}",
        "a".repeat(SYMBOL_FQDN_BYTES_MAX - prefix.len())
    );
    assert!(SymbolFqdn::parse(&exact).is_ok());
    assert_eq!(
        SymbolFqdn::parse(&(exact.clone() + "a"))
            .err()
            .map(|error| error_violation(&error)),
        Some("Length".to_owned())
    );
    assert_eq!(
        SymbolFqdn::new(
            SymbolNamespace::Local,
            &language(),
            &SymbolPath::from_module(vec!["é".repeat(SYMBOL_FQDN_BYTES_MAX / 3)]),
        )
        .err()
        .map(|error| error_violation(&error)),
        Some("Length".to_owned())
    );
    assert_eq!(
        SymbolFqdn::new(
            SymbolNamespace::Local,
            &language(),
            &SymbolPath::from_module(vec!["a".into(); SYMBOL_FQDN_BYTES_MAX + 1]),
        )
        .err()
        .map(|error| error_violation(&error)),
        Some("Length".to_owned())
    );
}

#[test]
fn test_parsing_checks_encoded_length_before_canonical_spelling() {
    let prefix = "rift://symbol/local/~/rust/";
    let raw = format!("{prefix}é");
    assert_eq!(
        SymbolFqdn::parse(&raw)
            .err()
            .map(|error| error_violation(&error)),
        Some("Noncanonical".to_owned())
    );
    let expanded = format!("{prefix}{}", "é".repeat(SYMBOL_FQDN_BYTES_MAX / 3));
    assert!(expanded.len() < SYMBOL_FQDN_BYTES_MAX);
    assert_eq!(
        SymbolFqdn::parse(&expanded)
            .err()
            .map(|error| error_violation(&error)),
        Some("Length".to_owned())
    );
}

#[test]
fn test_construction_and_registration_use_same_acceptance() {
    for name in ["service", "app_2", "my-app"] {
        assert!(super::valid_registration_name(name));
    }
    for name in [
        "", "local", "global", "all", "1app", "APP", "app/path", "app@name",
    ] {
        assert!(!super::valid_registration_name(name));
    }
    let named = SymbolFqdn::new(
        SymbolNamespace::NamedLocal {
            name: "service".into(),
        },
        &language(),
        &SymbolPath::from_module(vec!["app".into()]),
    )
    .expect("named identity");
    assert_eq!(
        named.as_str().to_owned(),
        "rift://symbol/local@service/~/rust/app"
    );
    assert_eq!(
        SymbolFqdn::new(
            SymbolNamespace::Local,
            &language(),
            &SymbolPath::from_module(Vec::new())
        )
        .err()
        .map(|error| error_violation(&error)),
        Some("QualifiedPath".to_owned())
    );
    let malformed_language = Language {
        name: "Rust".into(),
        dialect: None,
    };
    assert_eq!(
        SymbolFqdn::new(
            SymbolNamespace::Local,
            &malformed_language,
            &SymbolPath::from_module(vec!["Name".into()]),
        )
        .err()
        .map(|error| error_violation(&error)),
        Some("Language".to_owned())
    );
}

#[test]
fn registry_packages_are_admitted_under_their_canonical_names_only() {
    for (manager, registry, name) in [
        ("cargo", "crates.io", "serde_json"),
        ("cargo", "crates.io", "Inflector"),
        ("npm", "npmjs.org", "@types/node"),
        ("pypi", "pypi.org", "pyyaml"),
    ] {
        assert_eq!(SymbolNamespace::default_registry(manager), Some(registry));
        let owner = SymbolNamespace::registry_package(manager, registry, name).expect("owner");
        assert_eq!(
            owner,
            SymbolNamespace::Package {
                manager: manager.to_owned(),
                registry: registry.to_owned(),
                name: name.to_owned(),
            }
        );
    }
    assert_eq!(SymbolNamespace::default_registry("unknown"), None);
    for (manager, name) in [
        ("cargo", "serde/json"),
        ("pypi", "PyYAML"),
        ("npm", "@types"),
    ] {
        let error = SymbolNamespace::registry_package(manager, "registry.example", name)
            .expect_err("a name the grammar does not spell");
        assert_eq!(error.slug().as_str(), "rift.core.symbol_fqdn_invalid");
    }
}
