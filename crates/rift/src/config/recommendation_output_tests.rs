//! Regression coverage for the terminal and JSON recommendation renderers.

use super::*;
use crate::style::rendered;
use rift_protocol::configuration::EmbeddedEngine;
use rift_protocol::read::SearchScope;
use unicode_width::UnicodeWidthStr as _;

fn fixture() -> recommendations::Recommendations {
    let mut items = Vec::new();
    for root in ["zeta", "app"] {
        for language in [
            "javascript",
            "java",
            "typescript",
            "typescript:tsx",
            "python",
        ] {
            let command = format!(
                "rift config set --path {root} languages.{language}.lsp.package_manager npm"
            );
            let status = match language {
                "java" if root == "app" => LspRecommendationStatus::Unavailable {
                    program: "jdtls".to_owned(),
                },
                "java" => LspRecommendationStatus::Overlapping,
                "python" => LspRecommendationStatus::Embedded {
                    engine: EmbeddedEngine::Ty,
                    commands: vec![format!(
                        "rift config set --path {root} languages.python.lsp.embedded ty"
                    )],
                    scope: if root == "app" {
                        SearchScope::ProfileLocal {
                            name: "docs".to_owned(),
                        }
                    } else {
                        SearchScope::NamedLocal {
                            name: "workspace".to_owned(),
                        }
                    },
                },
                _ => LspRecommendationStatus::Missing {
                    program: "typescript-language-server".to_owned(),
                    install: Some(format!(
                        "npm install --ignore-scripts --prefix {root} --save-dev typescript-language-server typescript"
                    )),
                    commands: vec![command],
                    scope: if root == "app" {
                        SearchScope::ProfileLocal {
                            name: "docs".to_owned(),
                        }
                    } else {
                        SearchScope::NamedLocal {
                            name: "workspace".to_owned(),
                        }
                    },
                },
            };
            items.push(LspRecommendation {
                language: language.to_owned(),
                root: root.to_owned(),
                origin: format!(
                    "{root}/src/deeply/nested/project/components/with/a/long/path/index.tsx"
                ),
                settings: Vec::new(),
                status,
            });
        }
    }
    recommendations::Recommendations {
        root: PathBuf::from("/work/project"),
        items,
    }
}

#[test]
fn grouped_recommendations_snapshot() {
    let output = rendered(
        &recommendation_lines(&fixture(), OutputStyle::plain()),
        OutputStyle::plain(),
    );
    assert_eq!(output, include_str!("recommendation_output.snapshot"));
    assert_eq!(output.matches("npm install").count(), 2);
    assert_eq!(output.matches("typescript:\n").count(), 1);
}

#[test]
fn recommended_folders_show_their_hidden_characters_as_escapes() {
    let mut recommendations = fixture();
    recommendations.root = PathBuf::from("/work/a\nb");
    recommendations.items.truncate(1);
    recommendations.items[0].root = "app\nweb".to_owned();
    recommendations.items[0].origin = "app\nweb/a.ts".to_owned();
    let output = rendered(
        &recommendation_lines(&recommendations, OutputStyle::plain()),
        OutputStyle::plain(),
    );
    assert!(output.contains("recommended for /work/a\\nb\n"), "{output}");
    assert!(output.contains("(roots: app\\nweb)"), "{output}");
    assert!(output.contains("app\\nweb/a.ts"), "{output}");
    assert!(!output.contains("\nweb"), "{output}");
}

#[test]
fn scope_lines_group_unique_roots_by_scope_enum() {
    let mut items = Vec::new();
    for (root, scope) in [
        (
            "app",
            SearchScope::ProfileLocal {
                name: "docs".to_owned(),
            },
        ),
        (
            "app",
            SearchScope::ProfileLocal {
                name: "docs".to_owned(),
            },
        ),
        (
            "docs",
            SearchScope::NamedLocal {
                name: "docs".to_owned(),
            },
        ),
        (
            "zeta",
            SearchScope::ProfileLocal {
                name: "docs".to_owned(),
            },
        ),
    ] {
        let mut item = fixture().items[0].clone();
        item.root = root.to_owned();
        let LspRecommendationStatus::Missing {
            scope: item_scope, ..
        } = &mut item.status
        else {
            panic!("fixture has a missing server");
        };
        *item_scope = scope;
        items.push(item);
    }
    let members: Vec<_> = items.iter().collect();
    assert_eq!(
        rendered(&recommendation_scope_lines(&members), OutputStyle::plain()),
        "    scope: local:docs (primary source excludes this project folder; roots: app, zeta)\n    scope: local@docs (roots: docs)\n"
    );
}

#[test]
fn identical_warnings_across_roots_are_printed_once() {
    let mut recommendations = fixture();
    for item in &mut recommendations.items {
        if item.language == "java" {
            item.status = LspRecommendationStatus::Unavailable {
                program: "jdtls".to_owned(),
            };
        }
    }
    for glyphs in [true, false] {
        let style = OutputStyle {
            glyphs,
            ..OutputStyle::plain()
        };
        let output = rendered(
            &grouped_recommendation_lines(&recommendations.items, style),
            style,
        );
        let expected = include_str!("recommendation_output.snapshot")
            .split_once("💡 Config recommendations:")
            .expect("grouped output")
            .1;
        let expected = format!("💡 Config recommendations:{expected}")
            .replace("server: jdtls (roots: app)", "server: jdtls (roots: app, zeta)")
            .replace("rerun rift config recommend (roots: app)", "rerun rift config recommend (roots: app, zeta)")
            .replace("    🚨 profile roots overlap; use separate project folders before applying a recommendation (roots: zeta)\n", "");
        let expected = if glyphs {
            expected
        } else {
            expected.replace("💡", "[hint]").replace("🚨", "[warn]")
        };
        assert_eq!(output, expected);
    }
}

#[test]
fn recommendation_json_preserves_each_records_commands() {
    let recommendations = fixture();
    let expected: Vec<_> = recommendations
        .items
        .iter()
        .map(RecommendationDocument::of)
        .map(|document| serde_json::to_value(document).expect("recommendation document"))
        .collect();
    let output = ConfigOutcome::Recommendations(fixture()).json();
    assert_eq!(output["recommendations"], serde_json::json!(expected));
    let documents = output["recommendations"]
        .as_array()
        .expect("recommendations array");
    for (document, item) in documents.iter().zip(recommendations.items) {
        let install = match &item.status {
            LspRecommendationStatus::Missing { install, .. } => serde_json::json!(install),
            _ => serde_json::Value::Null,
        };
        assert_eq!(document["install"], install);
        assert_eq!(
            document["commands"],
            serde_json::json!(item.status.commands())
        );
    }
}

#[test]
fn duplicate_configuration_commands_are_printed_once() {
    let mut recommendations = fixture();
    let mut repeated = recommendations.items[0].clone();
    repeated.language = "ruby".to_owned();
    recommendations.items.push(repeated.clone());
    let command = repeated.status.steps()[1].to_owned();
    let output = rendered(
        &recommendation_lines(&recommendations, OutputStyle::plain()),
        OutputStyle::plain(),
    );
    assert_eq!(output.matches(&command).count(), 1);
    assert_eq!(
        output,
        include_str!("recommendation_duplicate_output.snapshot")
    );
    let json = ConfigOutcome::Recommendations(recommendations).json();
    let last = json["recommendations"]
        .as_array()
        .expect("array")
        .last()
        .expect("last item");
    assert_eq!(last["install"], repeated.status.steps()[0]);
    assert_eq!(last["commands"], serde_json::json!([command]));
}

#[test]
fn recommendation_origin_is_bounded_by_display_width() {
    assert_eq!(
        recommendation_origin("app/src/index.tsx"),
        "app/src/index.tsx"
    );
    let exact = format!("app/{}index.tsx", "x".repeat(35));
    assert_eq!(exact.width(), 48);
    assert_eq!(recommendation_origin(&exact), exact);
    for origin in [
        "app/src/deeply/nested/project/components/with/a/long/path/index.tsx".to_owned(),
        format!("app/{}/组件.tsx", "界".repeat(40)),
        format!("app/{}.tsx", "界".repeat(40)),
    ] {
        let short = recommendation_origin(&origin);
        assert!(short.width() <= 48, "{short}");
        assert!(short.starts_with("app/"));
        assert!(short.contains('…'));
        assert_eq!(
            Path::new(&short).extension(),
            Some(std::ffi::OsStr::new("tsx"))
        );
    }
    let short = recommendation_origin(&format!("app/{}/组件.tsx", "界".repeat(40)));
    assert!(short.starts_with("app/"));
    assert!(short.ends_with("组件.tsx"));
}

#[test]
fn recommendation_modes_share_grouping_and_color_policy() {
    let outcome = ConfigOutcome::Recommendations(fixture());
    let plain = OutputStyle::plain();
    let expected = include_str!("recommendation_output.snapshot");
    assert_eq!(rendered(&outcome.lines(plain), plain), expected);
    let terminal = OutputStyle {
        terminal: true,
        ..plain
    };
    assert_eq!(rendered(&outcome.lines(terminal), terminal), expected);
    let color = OutputStyle {
        color: true,
        ..terminal
    };
    assert!(rendered(&outcome.lines(color), color).contains('\u{1b}'));
    let tags = OutputStyle {
        glyphs: false,
        ..terminal
    };
    assert_eq!(
        rendered(&outcome.lines(tags), tags),
        expected
            .replace("🔍", "[info]")
            .replace("💡", "[hint]")
            .replace("🚨", "[warn]")
    );
    let grouped = expected
        .split_once("💡 Config recommendations:")
        .expect("grouped output")
        .1;
    let quiet_expected = format!("💡 Config recommendations:{grouped}");
    for terminal in [true, false] {
        let quiet = OutputStyle {
            terminal,
            verbosity: Verbosity::Quiet,
            ..plain
        };
        assert_eq!(rendered(&outcome.quiet_lines(quiet), quiet), quiet_expected);
    }
}

#[test]
fn configured_recommendations_have_no_hint_heading() {
    let mut recommendations = fixture();
    for item in &mut recommendations.items {
        item.status = LspRecommendationStatus::Configured;
    }
    let style = OutputStyle::plain();
    assert_eq!(
        rendered(
            &grouped_recommendation_lines(&recommendations.items, style),
            style
        ),
        ""
    );
    let quiet = OutputStyle {
        verbosity: Verbosity::Quiet,
        ..style
    };
    let outcome = ConfigOutcome::Recommendations(recommendations);
    assert_eq!(
        rendered(&outcome.quiet_lines(quiet), quiet),
        "🔍 10 language servers recommended for /work/project\n"
    );
}
