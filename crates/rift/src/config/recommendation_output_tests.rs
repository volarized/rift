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
                "rift config set 'languages.{language}.lsp' '{{ package_manager = '\\''npm'\\'' }}' --path '/work/project/{root}'"
            );
            let status = match language {
                "java" if root == "app" => LspRecommendationStatus::Unavailable {
                    program: "jdtls".to_owned(),
                },
                "java" => LspRecommendationStatus::Overlapping,
                "python" => LspRecommendationStatus::Embedded {
                    engine: EmbeddedEngine::Ty,
                    command: format!(
                        "rift config set 'languages.python.lsp' '{{ embedded = '\\''ty'\\'' }}' --path '/work/project/{root}'"
                    ),
                    scope: SearchScope::Local,
                },
                _ => LspRecommendationStatus::Missing {
                    program: "typescript-language-server".to_owned(),
                    install: format!(
                        "npm install --ignore-scripts --prefix '{root}' --save-dev typescript-language-server typescript"
                    ),
                    command,
                    scope: SearchScope::Local,
                },
            };
            items.push(LspRecommendation {
                language: language.to_owned(),
                root: root.to_owned(),
                origin: format!(
                    "{root}/src/deeply/nested/project/components/with/a/long/path/index.tsx"
                ),
                status,
            });
        }
    }
    recommendations::Recommendations {
        root: PathBuf::from("/work/project"),
        items,
        blocks: "pipe output retained".to_owned(),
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
    assert!(!output.contains("typescript:tsx:\n"));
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
        let output = rendered(&recommendation_lines(&recommendations, style), style);
        assert_eq!(output.matches("executable unavailable: jdtls;").count(), 1);
        assert_eq!(output.matches("java:\n").count(), 1);
    }
}

#[test]
fn recommendation_json_deduplicates_commands_without_losing_roots() {
    let recommendations = fixture();
    let expected: Vec<_> = recommendations
        .items
        .iter()
        .map(|item| (&item.language, &item.root))
        .collect();
    let output = ConfigOutcome::Recommendations(fixture()).json();
    let documents = output["recommendations"]
        .as_array()
        .expect("recommendations array");
    assert_eq!(documents.len(), expected.len());
    let mut commands = BTreeSet::new();
    let mut installs = 0;
    for (document, (language, root)) in documents.iter().zip(expected) {
        assert_eq!(document["language"], *language);
        assert_eq!(document["root"], *root);
        for key in ["install", "command"] {
            if let Some(command) = document[key].as_str() {
                assert!(commands.insert(command));
                installs += usize::from(key == "install");
            }
        }
    }
    assert_eq!(installs, 2);
    assert!(documents[2]["install"].is_null());
    assert!(documents[2]["command"].is_string());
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
    assert!(!output.contains("ruby:\n"));
    let json = ConfigOutcome::Recommendations(recommendations).json();
    let last = json["recommendations"]
        .as_array()
        .expect("array")
        .last()
        .expect("last item");
    assert!(last["install"].is_null());
    assert!(last["command"].is_null());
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
fn recommendation_modes_keep_pipe_quiet_and_color_policy() {
    let outcome = ConfigOutcome::Recommendations(fixture());
    assert_eq!(
        rendered(&outcome.lines(OutputStyle::plain()), OutputStyle::plain()),
        "pipe output retained\n"
    );
    let terminal = OutputStyle {
        terminal: true,
        ..OutputStyle::plain()
    };
    let normal = rendered(&outcome.lines(terminal), terminal);
    assert!(!normal.contains('\u{1b}'));
    let color = OutputStyle {
        color: true,
        ..terminal
    };
    assert!(rendered(&outcome.lines(color), color).contains('\u{1b}'));
    let tags = OutputStyle {
        glyphs: false,
        ..terminal
    };
    let tagged = rendered(&outcome.lines(tags), tags);
    assert!(tagged.contains("[hint] Config recommendations:\n"));
    assert!(tagged.contains("    [warn] executable unavailable:"));
    assert!(!tagged.contains('🚨'));
    let quiet = OutputStyle {
        verbosity: Verbosity::Quiet,
        ..terminal
    };
    let lines = outcome.lines(quiet);
    let last = lines
        .iter()
        .rev()
        .find(|line| line.glyph().is_some_and(|glyph| glyph != Glyph::Hint))
        .expect("quiet outcome");
    assert_eq!(
        last.render(quiet),
        "🚨 java: executable unavailable: jdtls; install it for this project and rerun rift config recommend"
    );
}

#[test]
fn configured_recommendations_have_no_hint_heading() {
    let mut recommendations = fixture();
    for item in &mut recommendations.items {
        item.status = LspRecommendationStatus::Configured;
    }
    assert!(grouped_recommendation_lines(&recommendations.items, OutputStyle::plain()).is_empty());
}
