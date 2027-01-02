use std::fmt::Write as _;

use rift_core::ProjectPath;
use rift_core::acceptance::{ConfigurationEnvironment, accept_configuration};
use rift_protocol::configuration::WorkspaceConfiguration;
use rift_syntax::ShippedLanguage;

use super::fixture::{identity, language, origin};
use super::{PackageAnalysis, PackageAnalyzer};
use crate::{
    ExactPackageInput, ExactPackageLimits, PackageImportRoot, PackageImportRootOrigin,
    PackageSource,
};
use rift_error::RiftError;

#[test]
fn test_package_environment_overrides_reach_publication_and_retention() {
    let environment = ConfigurationEnvironment::from_variables([
        ("RIFT_PACKAGE_RETAINED_SOURCE", "64b"),
        ("RIFT_PACKAGE_RETAINED_TOTAL", "512b"),
    ]);
    let accepted = accept_configuration::<WorkspaceConfiguration>(
        Some("[package]\nretained_source = \"1b\"\n"),
        &environment,
    )
    .expect("environment configuration");
    let limits =
        ExactPackageLimits::from_configuration(accepted.configuration()).expect("accepted limits");
    let result = analyze(limits, &source(2), &source(2)).expect("configured package");
    assert!(
        result
            .publication()
            .units
            .iter()
            .all(|unit| unit.source_complete)
    );
    assert!(
        result
            .publication()
            .declarations
            .iter()
            .all(|symbol| symbol.source_complete)
    );
    assert!(result.publication().warnings.is_empty());
}

#[test]
fn test_package_publication_limits_validate_supported_capacity_and_ordering() {
    use rift_protocol::configuration::{ByteSize, PackageConfiguration};
    use rift_protocol::index::PACKAGE_UNITS_CEILING;
    let supported = PackageConfiguration::default();
    ExactPackageLimits::new(PACKAGE_UNITS_CEILING, u64::MAX)
        .with_publication(supported)
        .expect("supported capacity");
    assert!(
        ExactPackageLimits::new(2, 1024)
            .with_publication(PackageConfiguration {
                retained_source: ByteSize::from_bytes(2),
                retained_total: Some(ByteSize::from_bytes(1)),
                ..supported
            })
            .is_err()
    );
    let error = analyze(ExactPackageLimits::new(1, 1024), &source(1), &source(1))
        .expect_err("one-over input units");
    assert_eq!(
        error.slug().as_str(),
        "rift.analysis.package_input_too_many_files"
    );
}

fn source(count: u32) -> String {
    (0..count).fold(String::new(), |mut text, index| {
        writeln!(text, "def f{index}(): pass").expect("string write");
        text
    })
}

fn analyze(
    limits: ExactPackageLimits,
    first: &str,
    second: &str,
) -> Result<PackageAnalysis, RiftError> {
    let package = identity();
    let owner = package.namespace().expect("fixture owner");
    let language = language(ShippedLanguage::Python);
    let origin = origin(&package);
    let first_path = ProjectPath::new("pkg/a.py").expect("path");
    let second_path = ProjectPath::new("pkg/b.py").expect("path");
    let files = [
        PackageSource::new(&first_path, first),
        PackageSource::new(&second_path, second),
    ];
    let roots = [PackageImportRoot::new(
        None,
        vec!["pkg".to_owned()],
        PackageImportRootOrigin::Wheel,
    )?];
    let input = ExactPackageInput::new(&owner, &language, &origin, &files, limits)?
        .with_import_roots(&roots)?;
    PackageAnalyzer::analyze(input, 1)
}

#[test]
fn test_configuration_limit_validation_precedes_analysis() {
    for field in ["files", "workspace_size"] {
        let mut configuration = WorkspaceConfiguration::default();
        match field {
            "files" => configuration.source.files = u64::MAX,
            _ => {
                configuration.source.workspace_size =
                    rift_protocol::configuration::ByteSize::from_bytes(0);
            }
        }
        let error =
            ExactPackageLimits::from_configuration(&configuration).expect_err("invalid bound");
        assert_eq!(
            error.slug().as_str(),
            "rift.core.configuration_limit_out_of_range"
        );
        assert!(
            error
                .context()
                .any(|(key, value)| key == "field" && value == format!("source.{field}"))
        );
    }
    let environment = ConfigurationEnvironment::from_variables([("RIFT_SOURCE_FILES", "0")]);
    let accepted =
        accept_configuration::<WorkspaceConfiguration>(None, &environment).expect("integer shape");
    assert!(ExactPackageLimits::from_configuration(accepted.configuration()).is_err());
}

// A long mixin order must leave unrelated calls intact even if analysis ends early.
#[test]
fn class_order_chains_keep_unrelated_call_targets() {
    let classes = (1..2_000).fold(String::new(), |mut text, link| {
        use std::fmt::Write as _;
        writeln!(text, "class C{link}(C{}, M): pass", link - 1).expect("text line");
        text
    });
    let source = format!(
        "class Zed:\n    def m(self): pass\ndef sentinel(z: Zed):\n    z.m()\nclass M: pass\n\
         class C0: pass\n{classes}"
    );
    let sentinel = |source: &str| {
        let analysis =
            super::fixture::package_analysis(ShippedLanguage::Python, vec![("mod.py", source)]);

        super::file_modules::owned_uses(&analysis.semantics).any(|(from, used)| {
            from.as_str().ends_with("#sentinel")
                && super::file_modules::target(&used)
                    .as_str()
                    .ends_with("#Zed/m")
        })
    };
    assert!(sentinel(&source));
    let short = source
        .lines()
        .take(40)
        .fold(String::new(), |text, line| text + line + "\n");
    assert!(sentinel(&short));
}

#[test]
fn the_last_mixin_link_keeps_the_method_of_its_root() {
    let mut source = String::from(
        "class Root: pass\nclass C0(Root):\n    def inherited(self): pass\nclass M(Root): pass\n",
    );
    for link in 1..=2000 {
        writeln!(source, "class C{link}(C{}, M): pass", link - 1).expect("class");
    }
    source.push_str("def use(value: C2000): value.inherited()\n");
    let analysis =
        super::fixture::package_analysis(ShippedLanguage::Python, vec![("mod.py", &source)]);
    assert!(
        super::file_modules::owned_uses(&analysis.semantics).any(|(from, used)| {
            from.as_str().ends_with("#use")
                && super::file_modules::target(&used)
                    .as_str()
                    .ends_with("#C0/inherited")
        })
    );
}

#[test]
fn package_declarations_share_one_relationship_pass() {
    let source = (0..256).fold(String::new(), |mut text, index| {
        writeln!(
            text,
            "export function f{index}(a) {{ const v = f{}(a); return v }}",
            (index + 1) % 256
        )
        .expect("function");
        text
    });
    crate::semantic::RECORD_SCANS.set(0);
    let analysis = super::fixture::package_result_with_metadata(
        ShippedLanguage::JavaScript,
        vec![
            ("index.js", "export function entry() {}"),
            ("script.js", &source),
        ],
        None,
        Some((
            "package.json",
            r#"{"name":"beacon","version":"1.0.0","exports":"./index.js"}"#,
        )),
    )
    .expect("package");
    assert!(analysis.publication().objects.len() >= 256);
    assert_eq!(crate::semantic::RECORD_SCANS.get(), 0);
}
