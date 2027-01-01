use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use rift_protocol::configuration::ProjectsConfiguration;

use super::{Registered, Registrations, merged};
use crate::index_management::IndexScope;

type TestResult = Result<(), Box<dyn std::error::Error>>;

#[test]
fn cli_overrides_saved_names_but_duplicate_cli_names_are_refused() {
    let saved = ProjectsConfiguration(BTreeMap::from([("api".to_owned(), "../saved".to_owned())]));
    let accepted = merged(&saved, &["api=../cli=source".to_owned()]).expect("CLI override");
    assert_eq!(accepted["api"], "../cli=source");
    assert_eq!(saved["api"], "../saved");
    let refused = merged(
        &saved,
        &["api=../first".to_owned(), "api=../last".to_owned()],
    )
    .expect_err("duplicate CLI aliases must be refused before override");
    assert_eq!(refused.slug().as_str(), "rift.core.configuration_invalid");
    assert!(
        refused
            .to_string()
            .contains("CLI registrations repeat this name")
    );
}

/// Windows writes a canonical folder as `\\?\C:\work`; the list of projects prints `C:\work`.
/// Hidden characters of a folder are escapes, so each project keeps one row.
#[test]
fn a_listed_project_is_one_row_without_a_verbatim_prefix() {
    for (root, shown) in [
        (r"\\?\C:\work\docs-site", r"C:\work\docs-site"),
        ("/work/docs\na", r"/work/docs\na"),
    ] {
        let registrations = Registrations {
            roots: BTreeMap::from([(
                "docs-site".to_owned(),
                Registered {
                    root: root.into(),
                    scope: IndexScope::Project("docs-site".to_owned()),
                },
            )]),
            ..Registrations::default()
        };
        assert_eq!(
            registrations.listed_projects(),
            format!("Registered projects are:\n\ncontext: project=docs-site  | {shown}")
        );
    }
}

#[test]
fn merged_budget_is_checked_before_any_root_resolution() {
    let saved = ProjectsConfiguration::default();
    let entry = format!("api={}", "x".repeat(256 << 10));
    let refused = Registrations::accept(Path::new("missing-primary"), &saved, &[entry], None)
        .expect_err("aggregate input must be refused before filesystem access");
    assert_eq!(
        refused.slug().as_str(),
        "rift.core.configuration_limit_out_of_range"
    );
    assert!(!refused.to_string().contains("primary root"));
}

#[test]
fn relative_roots_use_primary_and_home_forms_use_supplied_home() -> TestResult {
    let directory = tempfile::tempdir()?;
    let primary = directory.path().join("primary");
    let api = directory.path().join("api");
    let home = directory.path().join("home");
    let app = home.join("app=source");
    for path in [&primary, &api, &app] {
        std::fs::create_dir_all(path)?;
    }
    let saved = ProjectsConfiguration(BTreeMap::from([
        ("api".to_owned(), "../api".to_owned()),
        ("app".to_owned(), "~/app=source".to_owned()),
    ]));
    let accepted = Registrations::accept(&primary, &saved, &[], Some(&home))?;
    assert_eq!(accepted.root("api"), Some(api.canonicalize()?.as_path()));
    assert_eq!(accepted.root("app"), Some(app.canonicalize()?.as_path()));
    assert_eq!(accepted.names().collect::<Vec<_>>(), ["api", "app"]);
    assert_eq!(accepted.root("absent"), None);
    let no_home = Registrations::accept(&primary, &saved, &[], None).expect_err("home required");
    assert!(
        no_home
            .to_string()
            .contains("home directory is unavailable")
    );
    Ok(())
}

#[test]
fn canonical_duplicates_and_primary_root_are_refused() -> TestResult {
    let directory = tempfile::tempdir()?;
    let primary = directory.path().join("primary");
    let registered = directory.path().join("registered");
    std::fs::create_dir_all(&primary)?;
    std::fs::create_dir_all(&registered)?;
    let duplicate = ProjectsConfiguration(BTreeMap::from([
        ("app".to_owned(), "../registered".to_owned()),
        ("api".to_owned(), "../registered/.".to_owned()),
    ]));
    assert!(
        Registrations::accept(&primary, &duplicate, &[], None)
            .expect_err("duplicate roots")
            .to_string()
            .contains("same canonical root")
    );
    let primary_again = ProjectsConfiguration(BTreeMap::from([("app".to_owned(), ".".to_owned())]));
    assert!(
        Registrations::accept(&primary, &primary_again, &[], None)
            .expect_err("primary cannot be registered")
            .to_string()
            .contains("primary root")
    );
    Ok(())
}

#[test]
fn malformed_cli_paths_and_missing_or_file_roots_are_refused() -> TestResult {
    let directory = tempfile::tempdir()?;
    let saved = ProjectsConfiguration::default();
    for entry in [
        "api",
        "Api=../api",
        "local=../api",
        "api=~someone/app",
        "api=",
    ] {
        assert!(merged(&saved, &[entry.to_owned()]).is_err(), "{entry}");
    }
    let file = directory.path().join("file");
    std::fs::write(&file, "source")?;
    for (path, detail) in [
        ("missing", "the folder `missing` does not exist"),
        ("file", "`file` is not a folder"),
    ] {
        let error = super::accept_entry(directory.path(), ("app", path), None)
            .expect_err("configuration writes require an existing folder");
        assert!(error.to_string().contains(detail), "{error}");
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn accepted_symlink_root_is_fixed_across_later_changes() -> TestResult {
    let directory = tempfile::tempdir()?;
    let primary = directory.path().join("primary");
    let first = directory.path().join("first");
    let second = directory.path().join("second");
    let link = directory.path().join("linked");
    for path in [&primary, &first, &second] {
        std::fs::create_dir_all(path)?;
    }
    std::os::unix::fs::symlink(&first, &link)?;
    let saved = ProjectsConfiguration(BTreeMap::from([("app".to_owned(), "../linked".to_owned())]));
    let accepted = Registrations::accept(&primary, &saved, &[], None)?;
    std::fs::remove_file(&link)?;
    std::os::unix::fs::symlink(&second, &link)?;
    assert_eq!(accepted.root("app"), Some(first.canonicalize()?.as_path()));
    assert_ne!(accepted.root("app"), Some(second.canonicalize()?.as_path()));
    Ok(())
}

#[test]
fn empty_projects_retain_accepted_primary_root() -> TestResult {
    let primary = tempfile::tempdir()?;
    let accepted =
        Registrations::accept(primary.path(), &ProjectsConfiguration::default(), &[], None)?;
    assert_eq!(
        accepted.primary_root(),
        Some(primary.path().canonicalize()?.as_path())
    );
    assert_eq!(accepted.entries().count(), 0);
    Ok(())
}

#[cfg(unix)]
#[test]
fn primary_root_keeps_accepted_target_after_symlink_changes() -> TestResult {
    let directory = tempfile::tempdir()?;
    let first = directory.path().join("first");
    let second = directory.path().join("second");
    let link = directory.path().join("primary");
    std::fs::create_dir(&first)?;
    std::fs::create_dir(&second)?;
    std::os::unix::fs::symlink(&first, &link)?;
    let accepted = Registrations::accept(&link, &ProjectsConfiguration::default(), &[], None)?;
    let original = first.canonicalize()?;
    std::fs::remove_file(&link)?;
    std::os::unix::fs::symlink(&second, &link)?;
    assert_eq!(accepted.primary_root(), Some(original.as_path()));
    assert_ne!(
        accepted.primary_root(),
        Some(link.canonicalize()?.as_path())
    );
    Ok(())
}

#[test]
fn profile_and_project_with_same_name_select_distinct_roots() -> TestResult {
    use rift_protocol::configuration::{ProfileConfiguration, WorkspaceConfiguration};
    let directory = tempfile::tempdir()?;
    let primary = directory.path().join("primary");
    let profile = primary.join("docs");
    let registered = directory.path().join("registered");
    std::fs::create_dir_all(&profile)?;
    std::fs::create_dir(&registered)?;
    let mut configuration = WorkspaceConfiguration::default();
    configuration
        .projects
        .insert("docs".to_owned(), "../registered".to_owned());
    configuration.profiles.insert(
        "docs".to_owned(),
        ProfileConfiguration {
            root: "docs".to_owned(),
            ..ProfileConfiguration::default()
        },
    );
    let accepted = Registrations::accept(&primary, &configuration.projects, &[], None)?
        .with_profiles(&primary, &configuration)?;
    assert_eq!(
        accepted.root(":docs"),
        Some(profile.canonicalize()?.as_path())
    );
    assert_eq!(
        accepted.root("docs"),
        Some(registered.canonicalize()?.as_path())
    );
    assert_eq!(accepted.entries().count(), 2);
    configuration
        .projects
        .insert("docs".to_owned(), "docs".to_owned());
    let refused = Registrations::accept(&primary, &configuration.projects, &[], None)?
        .with_profiles(&primary, &configuration)
        .expect_err("one root cannot select both models");
    assert_eq!(refused.slug().as_str(), "rift.core.configuration_invalid");
    Ok(())
}

#[test]
fn projects_register_their_own_profiles_without_following_their_projects() -> TestResult {
    use rift_protocol::configuration::WorkspaceConfiguration;
    let directory = tempfile::tempdir()?;
    let primary = directory.path().join("primary");
    let api = directory.path().join("api");
    let other = directory.path().join("other");
    for path in [
        &primary,
        &api.join(".git"),
        &api.join("docs"),
        &api.join("dev"),
        &other,
    ] {
        std::fs::create_dir_all(path)?;
    }
    std::fs::write(
        api.join("rift.toml"),
        "[projects]\nother = '../other'\n[profiles.guide]\nroot = 'docs'\n[profiles.dev]\nroot = 'dev'\n",
    )?;
    let mut configuration = WorkspaceConfiguration::default();
    configuration
        .projects
        .insert("api".to_owned(), "../api".to_owned());
    let accepted = Registrations::accept(&primary, &configuration.projects, &[], None)?
        .with_profiles(&primary, &configuration)?;
    assert_eq!(
        accepted.names().collect::<Vec<_>>(),
        ["api", "api:dev", "api:guide"]
    );
    assert_eq!(
        accepted.root("api:guide"),
        Some(api.join("docs").canonicalize()?.as_path())
    );
    assert_eq!(accepted.root(":docs"), None);
    assert_eq!(accepted.root("other"), None);
    let refusal = accepted.refusal("api:missing", "search", "scope");
    assert_eq!(refusal.slug().as_str(), "rift.mcp.parameter_invalid");
    assert!(
        refusal
            .to_string()
            .contains("local@api, local@api:dev, local@api:guide"),
        "{refusal}"
    );
    Ok(())
}

/// The refusal's evidence as named strings.
fn evidence(error: &rift_error::RiftError) -> BTreeMap<String, String> {
    error
        .context()
        .map(|(key, value)| (key.to_owned(), value))
        .collect()
}

/// Asserts one `profiles` configuration refusal naming `name` with `detail`.
fn assert_profile_refusal(error: &rift_error::RiftError, name: &str, detail: &str) {
    assert_eq!(error.slug().as_str(), "rift.core.configuration_invalid");
    let evidence = evidence(error);
    assert_eq!(evidence.get("field").map(String::as_str), Some("profiles"));
    assert_eq!(evidence.get("name").map(String::as_str), Some(name));
    assert_eq!(evidence.get("detail").map(String::as_str), Some(detail));
}

type Fixture = (tempfile::TempDir, std::path::PathBuf, std::path::PathBuf);

fn project_fixture(profiles: &str) -> Result<Fixture, Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let primary = directory.path().join("primary");
    let api = directory.path().join("api");
    for path in [
        &primary,
        &api.join(".git"),
        &api.join("docs"),
        &directory.path().join("outside"),
    ] {
        std::fs::create_dir_all(path)?;
    }
    std::fs::write(api.join("rift.toml"), profiles)?;
    Ok((directory, primary, api))
}

fn saved(entries: &[(&str, &str)]) -> rift_protocol::configuration::WorkspaceConfiguration {
    let mut configuration = rift_protocol::configuration::WorkspaceConfiguration::default();
    for (name, path) in entries {
        configuration
            .projects
            .insert((*name).to_owned(), (*path).to_owned());
    }
    configuration
}

#[test]
fn project_profile_naming_a_registered_root_is_refused() -> TestResult {
    let (_directory, primary, _api) = project_fixture("[profiles.guide]\nroot = 'docs'\n")?;
    let configuration = saved(&[("api", "../api"), ("docs", "../api/docs")]);
    let refused = Registrations::accept(&primary, &configuration.projects, &[], None)?
        .with_profiles(&primary, &configuration)
        .expect_err("one root cannot be both a registered project and a project profile");
    assert_profile_refusal(
        &refused,
        "guide",
        "profile and registered project name the same canonical root",
    );
    Ok(())
}

#[test]
fn project_profile_naming_the_primary_root_is_refused() -> TestResult {
    let directory = tempfile::tempdir()?;
    let primary = directory.path().join("primary");
    std::fs::create_dir_all(&primary)?;
    std::fs::write(
        directory.path().join("rift.toml"),
        "[profiles.app]\nroot = 'primary'\n",
    )?;
    let configuration = saved(&[("parent", "..")]);
    let refused = Registrations::accept(&primary, &configuration.projects, &[], None)?
        .with_profiles(&primary, &configuration)
        .expect_err("a project profile cannot serve the primary root");
    assert_profile_refusal(&refused, "app", "profile names the primary project root");
    Ok(())
}

#[test]
fn refused_project_configuration_keeps_the_project_and_answers_its_profiles_with_the_refusal()
-> TestResult {
    for (document, detail) in [
        (
            "[profiles.guide]\nroot = '../outside'\n",
            Some("profile root must name a folder below this project using forward slashes"),
        ),
        ("[profiles.guide\nroot = 'docs'\n", None),
    ] {
        let (_directory, primary, api) = project_fixture(document)?;
        let configuration = saved(&[("api", "../api")]);
        let accepted = Registrations::accept(&primary, &configuration.projects, &[], None)?
            .with_profiles(&primary, &configuration)?;
        assert_eq!(accepted.names().collect::<Vec<_>>(), ["api"]);
        assert_eq!(accepted.root("api"), Some(api.canonicalize()?.as_path()));
        let expected = rift_server::load_configuration(&api)
            .expect_err("the fixture configuration is refused");
        for scope in ["api:guide", "api:missing"] {
            let refusal = accepted.refusal(scope, "search", "scope");
            assert_eq!(refusal.slug(), expected.slug(), "{refusal}");
            let evidence = evidence(&refusal);
            assert_eq!(
                evidence.get("scope").map(String::as_str),
                Some(format!("local@{scope}").as_str())
            );
            if let Some(detail) = detail {
                assert_eq!(evidence.get("detail").map(String::as_str), Some(detail));
            }
        }
        let unknown = accepted.refusal("other", "search", "scope");
        assert_eq!(unknown.slug().as_str(), "rift.mcp.parameter_invalid");
        assert_eq!(
            evidence(&unknown).get("accepted").map(String::as_str),
            Some("local@api")
        );
    }
    Ok(())
}

/// A connection without a registration says so in place of an empty list.
#[test]
fn a_refusal_without_registrations_says_that_there_are_none() {
    let none = Registrations::default();
    let refusal = none.refusal("web:api", "search", "scope");
    assert_eq!(refusal.slug().as_str(), "rift.mcp.parameter_invalid");
    let evidence = evidence(&refusal);
    assert_eq!(
        evidence.get("accepted").map(String::as_str),
        Some("only the served project, because no other project and no profile is registered")
    );
    assert_eq!(
        evidence.get("scope").map(String::as_str),
        Some("local@web:api")
    );
    assert_eq!(none.listed_projects(), "No project is registered there");
}

#[test]
fn registered_scope_without_backend_answers_read_unavailable() -> TestResult {
    let (_directory, primary, _api) = project_fixture("[profiles.guide]\nroot = 'docs'\n")?;
    let configuration = saved(&[("api", "../api")]);
    let accepted = Registrations::accept(&primary, &configuration.projects, &[], None)?
        .with_profiles(&primary, &configuration)?;
    for scope in ["api", "api:guide"] {
        let refusal = accepted.refusal(scope, "search", "scope");
        assert_eq!(
            refusal.slug().as_str(),
            "rift.server.read_unavailable",
            "{refusal}"
        );
        let evidence = evidence(&refusal);
        assert_eq!(
            evidence.get("detail").map(String::as_str),
            Some(format!("registered project {scope} has no available backend").as_str())
        );
        assert_eq!(
            evidence.get("operation").map(String::as_str),
            Some("search")
        );
    }
    Ok(())
}

#[test]
fn profile_key_already_registered_is_refused_instead_of_replaced() -> TestResult {
    let (directory, primary, api) = project_fixture("[profiles.guide]\nroot = 'docs'\n")?;
    let registrations = Registrations {
        roots: BTreeMap::from([
            (
                "api".to_owned(),
                Registered {
                    root: api.canonicalize()?,
                    scope: IndexScope::Project("api".to_owned()),
                },
            ),
            (
                "api:guide".to_owned(),
                Registered {
                    root: directory.path().join("outside").canonicalize()?,
                    scope: IndexScope::Profile {
                        project: Some("api".to_owned()),
                        profile: "guide".to_owned(),
                    },
                },
            ),
        ]),
        written: BTreeMap::from([("api".to_owned(), "../api".to_owned())]),
        saved: BTreeSet::from(["api".to_owned()]),
        primary: Some(primary.canonicalize()?),
        refused: BTreeMap::new(),
        servers: BTreeMap::new(),
    };
    let refused = registrations
        .with_profiles(&primary, &saved(&[]))
        .expect_err("a profile key cannot replace a registered project");
    assert_profile_refusal(
        &refused,
        "guide",
        "profile scope names an already registered project",
    );
    Ok(())
}

#[test]
fn primary_profile_overlapping_a_registered_project_or_its_profile_is_refused() -> TestResult {
    let (_directory, primary, _api) = project_fixture("[profiles.guide]\nroot = 'docs'\n")?;
    std::fs::create_dir_all(primary.join("docs/api"))?;
    let mut configuration = saved(&[("api", "docs/api")]);
    configuration.profiles.insert(
        "docs".to_owned(),
        rift_protocol::configuration::ProfileConfiguration {
            root: "docs".to_owned(),
            ..rift_protocol::configuration::ProfileConfiguration::default()
        },
    );
    let refused = Registrations::accept(&primary, &configuration.projects, &[], None)?
        .with_profiles(&primary, &configuration)
        .expect_err("a profile folder cannot hold a registered project");
    assert_profile_refusal(
        &refused,
        "docs",
        "profile overlaps a registered project; select separate project folders",
    );
    let vendor = primary.join("vendor");
    std::fs::create_dir_all(vendor.join("app"))?;
    std::fs::write(vendor.join("rift.toml"), "[profiles.app]\nroot = 'app'\n")?;
    let mut configuration = saved(&[("vendor", "vendor")]);
    configuration.profiles.insert(
        "docs".to_owned(),
        rift_protocol::configuration::ProfileConfiguration {
            root: "vendor/app/docs".to_owned(),
            ..rift_protocol::configuration::ProfileConfiguration::default()
        },
    );
    std::fs::create_dir_all(vendor.join("app/docs"))?;
    let refused = Registrations::accept(&primary, &configuration.projects, &[], None)?
        .with_profiles(&primary, &configuration)
        .expect_err("a profile folder cannot lie inside a project profile");
    assert_profile_refusal(
        &refused,
        "docs",
        "profile overlaps a registered project; select separate project folders",
    );
    Ok(())
}

#[test]
fn cli_registrations_the_primary_also_serves_are_refused_unless_saved() -> TestResult {
    let (_directory, primary, _api) = project_fixture("")?;
    std::fs::create_dir_all(primary.join("vendor/app"))?;
    let nested = ProjectsConfiguration(BTreeMap::from([(
        "app".to_owned(),
        "vendor/app".to_owned(),
    )]));
    let below = "a CLI registration below the primary root is also served by the primary project; save it under [projects]";
    let replaced = "a CLI registration replaces a saved project below the primary root; save the change under [projects]";
    for (saved, cli, detail) in [
        (
            ProjectsConfiguration::default(),
            "app=vendor/app",
            Some(below),
        ),
        (nested.clone(), "app=vendor/app", None),
        (nested.clone(), "app=vendor/app/.", Some(below)),
        (nested.clone(), "app=../outside", Some(replaced)),
        (ProjectsConfiguration::default(), "app=../outside", None),
    ] {
        let result = Registrations::accept(&primary, &saved, &[cli.to_owned()], None);
        match detail {
            None => assert!(result.is_ok(), "{cli}"),
            Some(detail) => {
                let error = result.expect_err("a CLI registration served twice is refused");
                let evidence = evidence(&error);
                assert_eq!(evidence.get("field").map(String::as_str), Some("projects"));
                assert_eq!(evidence.get("name").map(String::as_str), Some("app"));
                assert_eq!(
                    evidence.get("detail").map(String::as_str),
                    Some(detail),
                    "{cli}"
                );
            }
        }
    }
    Ok(())
}

#[test]
fn refused_project_configuration_names_its_file_as_the_registration_writes_it() -> TestResult {
    let (_directory, primary, api) = project_fixture("[search.vector]\ndisabled = false\n")?;
    let inner = primary.join("app");
    std::fs::create_dir_all(inner.join(".git"))?;
    std::fs::write(inner.join("rift.toml"), "[search]\npool_slots = false\n")?;
    let configuration = saved(&[("api", "../api"), ("app", "app")]);
    let accepted = Registrations::accept(&primary, &configuration.projects, &[], None)?
        .with_profiles(&primary, &configuration)?;
    assert!(api.join("rift.toml").exists());
    for (scope, location) in [
        ("api:guide", "../api/rift.toml:1:9"),
        ("app:guide", "app/rift.toml:2:14"),
    ] {
        let refusal = accepted.refusal(scope, "search", "scope");
        assert_eq!(
            evidence(&refusal).get("location").map(String::as_str),
            Some(location),
            "{refusal}"
        );
    }
    Ok(())
}

/// A CLI replacement names the option in its refusal; an identical saved entry names
/// the file that still registers it (#2019).
#[test]
fn a_folder_refusal_names_the_registration_in_use() -> TestResult {
    let directory = tempfile::tempdir()?;
    let primary = directory.path().join("primary");
    let project = directory.path().join("web");
    let saved_project = directory.path().join("saved");
    for path in [&primary, &project, &saved_project] {
        std::fs::create_dir(path)?;
    }
    let mut cases = Vec::new();
    for (saved_path, origin) in [
        ("../saved", "rift mcp --project web=../web"),
        ("../web", "rift.toml [projects]"),
    ] {
        let saved = ProjectsConfiguration(BTreeMap::from([("web".into(), saved_path.into())]));
        let accepted = Registrations::accept(&primary, &saved, &["web=../web".into()], None)?;
        cases.push((accepted, origin));
    }
    std::fs::rename(&project, directory.path().join("parked"))?;
    for (accepted, origin) in cases {
        let error = accepted
            .naming("web")
            .ok_or("registered project")?
            .accept_root()
            .expect_err("missing registered folder");
        assert!(error.to_string().contains(origin), "{error}");
    }
    Ok(())
}

/// The detail of the refusal holds the folder as it is registered, for the message to escape.
#[test]
fn a_folder_refusal_keeps_the_registered_text() -> TestResult {
    let directory = tempfile::tempdir()?;
    let folder = "missing/a\u{202e}b";
    let saved = ProjectsConfiguration(BTreeMap::from([("web".into(), folder.into())]));
    let accepted = Registrations::accept(directory.path(), &saved, &[], None)?;
    let error = accepted
        .naming("web")
        .ok_or("registered project")?
        .accept_root()
        .expect_err("missing registered folder");
    assert!(
        error.to_string().contains("`missing/a\\u{202e}b`"),
        "{error}"
    );
    let detail = error
        .fields()
        .iter()
        .find(|field| field.key() == "detail")
        .ok_or("detail")?;
    assert!(
        matches!(detail.value(), rift_error::ErrorValue::Display(text) if text.contains(folder)),
        "{error}"
    );
    Ok(())
}

/// A missing folder and a file stay registered, with a refusal only when selected (#2033).
#[test]
fn unavailable_project_folders_do_not_refuse_other_registrations() -> TestResult {
    let directory = tempfile::tempdir()?;
    let root = directory.path().canonicalize()?;
    std::fs::write(root.join("file"), "source")?;
    std::fs::create_dir(root.join("ready"))?;
    let saved = ProjectsConfiguration(BTreeMap::from([
        ("web".into(), "missing/web".into()),
        ("file".into(), "file".into()),
        ("ready".into(), "ready".into()),
    ]));
    let configuration = rift_server::load_configuration(&root)?;
    let accepted =
        Registrations::accept(&root, &saved, &[], None)?.with_profiles(&root, &configuration)?;
    assert_eq!(
        accepted.names().collect::<Vec<_>>(),
        ["file", "ready", "web"]
    );
    accepted
        .naming("ready")
        .ok_or("ready registration")?
        .accept_root()?;
    for (name, reason) in [("web", "does not exist"), ("file", "is not a folder")] {
        let error = accepted
            .naming(name)
            .ok_or("unavailable registration")?
            .accept_root()
            .expect_err("only the selected unavailable folder is refused");
        assert!(error.to_string().contains(name), "{error}");
        assert!(error.to_string().contains(reason), "{error}");
    }
    std::fs::create_dir_all(root.join("missing/web"))?;
    accepted
        .naming("web")
        .ok_or("restored registration")?
        .accept_root()?;
    Ok(())
}
