//! Generates the Rift skill: `SKILL.md`, organised by the situation an agent is in.
//!
//! [`generate`] is the sans-I/O core: the served tool listing in, the skill out,
//! deterministic and checked against the listing so the skill can never show a
//! call of a tool the server does not serve. One scenario table renders two
//! forms: [`SkillForm::Installed`] for `rift configure skill`, which writes
//! below an agent's skills folder where the `rift` executable already runs, and
//! [`SkillForm::Plugin`] for the repository's Claude Code plugin, whose reader
//! may not have the executable yet and gets the install instructions.
//! [`plugin_manifest`] renders the plugin's own manifest carrying this build's
//! version.

use std::error::Error;
use std::fmt::{self, Write as _};

use rmcp::model::Tool;
use serde_json::json;

/// Skill directory name below an agent's skills folder, and the plugin's name.
pub const SKILL_NAME: &str = "rift";
/// Frontmatter `description`: Claude Code reads this to decide when to load
/// the skill, so it names the situations that call for it.
pub const SKILL_DESCRIPTION: &str = "Use when reading or searching a codebase: finding a \
    declaration, text or a regex, reading a symbol or its code, checking callers and impact \
    before an edit, following a call path, comparing branches, worktrees or commits, looking \
    into a dependency or the standard library, or preparing a workspace for Rift.";
/// The plugin manifest's `description`: the canonical product sentence.
const PLUGIN_DESCRIPTION: &str = "Rift is a codebase intelligence layer for agents and humans.";
/// POSIX installer command, verbatim from the docs landing page.
const INSTALL_COMMAND_POSIX: &str =
    "curl --proto '=https' --tlsv1.2 -fsSL https://volar.sh/rift/install.sh | bash";
/// Windows PowerShell installer command, verbatim from the docs landing page.
const INSTALL_COMMAND_POWERSHELL: &str = "irm https://volar.sh/rift/install.ps1 | iex";

/// Which delivery the generated skill serves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkillForm {
    /// Written into an agent's skills folder by `rift configure skill`, beside
    /// a workspace the `rift` executable already serves.
    Installed,
    /// Shipped in the repository's Claude Code plugin, where the reader may
    /// not have the `rift` executable yet.
    Plugin,
}

/// A scenario shows a call of a tool the served surface lacks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TemplateToolMissing {
    /// The called tool name the listing does not carry.
    pub name: &'static str,
}

impl fmt::Display for TemplateToolMissing {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "the skill shows a call of `{}` but the served surface does not carry it; \
             align the scenarios with the tool router",
            self.name
        )
    }
}

impl Error for TemplateToolMissing {}

/// One situation an agent is in: what to do about it, and the calls to send.
struct Scenario {
    situation: &'static str,
    guidance: &'static str,
    /// Tool name and JSON arguments of each call, in the order they are sent.
    calls: &'static [(&'static str, &'static str)],
}

/// The scenarios [`skill_markdown`] renders, the most frequent first. Every call reads one
/// example project, `/work/example-project` with a linked worktree `agent-a`.
const SCENARIOS: &[Scenario] = &[
    Scenario {
        situation: "Find a declaration by name",
        guidance: "The answer holds symbol addresses. The other tools take them.",
        calls: &[(
            "search",
            r#"{"query": "SELECT ?s {?s a :Symbol; :name \"load_config\"}", "context": "worktree=agent-a"}"#,
        )],
    },
    Scenario {
        situation: "Find code when you do not know its name",
        guidance: "Describe it in words.",
        calls: &[(
            "search",
            r#"{"query": "SELECT ?s ?path {SERVICE :search {?h :query \"read configuration\"; :symbol ?s; :path ?path}}", "context": "worktree=agent-a"}"#,
        )],
    },
    Scenario {
        situation: "Find every match of a text or regex",
        guidance: "Each row is a file and a line.",
        calls: &[(
            "search",
            r#"{"query": "SELECT ?path ?line {SERVICE :search {?h :pattern \"TODO|FIXME\"; :target \"file\"; :path ?path; :line ?line}}", "context": "worktree=agent-a"}"#,
        )],
    },
    Scenario {
        situation: "Understand a symbol before you edit it",
        guidance: "One answer gives its documentation, first callers and callees, the start of its \
                   code and a source address.",
        calls: &[(
            "symbols",
            r#"{"symbol": "rift://symbol/rust/example_project/config#load_config", "context": "worktree=agent-a"}"#,
        )],
    },
    Scenario {
        situation: "Read the code",
        guidance: "Pass a source address from an earlier answer, or leave out the `#` range to \
                   read the whole file.",
        calls: &[(
            "sources",
            r#"{"source": "rift://source?namespace=local&worktree=agent-a&path=src/config.rs#174-351", "context": "worktree=agent-a"}"#,
        )],
    },
    Scenario {
        situation: "Find who uses a symbol and what breaks if you change it",
        guidance: "`edges` gives the direct users with their lines. The `+` path adds everything \
                   that reaches the symbol through them.",
        calls: &[
            (
                "edges",
                r#"{"symbol": "rift://symbol/rust/example_project/config#load_config", "direction": "in", "context": "worktree=agent-a"}"#,
            ),
            (
                "search",
                r#"{"query": "SELECT DISTINCT ?user {?user :references+ <rift://symbol/rust/example_project/config#load_config>}", "context": "worktree=agent-a"}"#,
            ),
        ],
    },
    Scenario {
        situation: "Find how one symbol reaches another",
        guidance: "No flow can also mean a call Rift could not follow, such as one inside a macro: \
                   check the callers with `edges`.",
        calls: &[(
            "flows",
            r#"{"from": "rift://symbol/rust/example_project#load_default_config", "to": "rift://symbol/rust/example_project/config#parse_config", "context": "worktree=agent-a"}"#,
        )],
    },
    Scenario {
        situation: "See what a branch changed, or compare worktrees",
        guidance: "The answer lists the changed symbols with a source address for each side. The \
                   second call compares the main worktree with `agent-a`.",
        calls: &[
            (
                "change",
                r#"{"from": "revision=main", "to": "worktree=agent-a"}"#,
            ),
            (
                "change",
                r#"{"from": "worktree=.", "to": "worktree=agent-a"}"#,
            ),
        ],
    },
    Scenario {
        situation: "Read staged or committed code",
        guidance: "Check what is staged, read a symbol one commit back, or find the commit by its \
                   message.",
        calls: &[
            (
                "change",
                r#"{"from": "worktree=agent-a&revision=HEAD", "to": "worktree=agent-a&staged=true"}"#,
            ),
            (
                "symbols",
                r#"{"symbol": "rift://symbol/rust/example_project/config#load_config", "context": "worktree=agent-a&revision=HEAD~1"}"#,
            ),
            (
                "search",
                r#"{"query": "SELECT ?message ?revision {SERVICE :search {?h :target \"commit\"; :query \"load_config\"; :hit ?record . ?record :commit ?commit . ?commit :message ?message; :revision ?revision}}", "context": "worktree=agent-a"}"#,
            ),
        ],
    },
    Scenario {
        situation: "Look into a dependency or the standard library",
        guidance: "Read a symbol the project uses by its address. Search a package by name, then \
                   read a hit, with `package` in `context` for a release the project does not use.",
        calls: &[
            (
                "symbols",
                r#"{"symbol": "rift://symbol/rust/std/fs#read_to_string", "context": "worktree=agent-a"}"#,
            ),
            (
                "search",
                r#"{"query": "SELECT ?s {SERVICE :search {?h :query \"Buffer\"; :scope \"global\"; :packages '[{\"manager\":\"cargo\",\"registry\":\"crates.io\",\"name\":\"itoa\"}]'^^rdf:JSON; :symbol ?found . ?found :fqdn ?s}}", "context": "worktree=agent-a"}"#,
            ),
            (
                "symbols",
                r#"{"symbol": "rift://symbol/rust/itoa#Buffer", "context": "worktree=agent-a&package=pkg:cargo/itoa@1.0.15"}"#,
            ),
        ],
    },
    Scenario {
        situation: "Read the next page",
        guidance: "Read page 1, then repeat the call with `page` and the same `query`, `context` \
                   and `max_results`. If a later page is refused, read page 1 again.",
        calls: &[
            (
                "search",
                r#"{"query": "SELECT ?s {?s a :Symbol}", "context": "worktree=agent-a", "max_results": 5}"#,
            ),
            (
                "search",
                r#"{"query": "SELECT ?s {?s a :Symbol}", "context": "worktree=agent-a", "max_results": 5, "page": 2}"#,
            ),
        ],
    },
    Scenario {
        situation: "Recover from a refused call",
        guidance: "Change what the message names and send the call again. For a missing worktree, \
                   choose the one that holds your working directory. After \
                   `temporarily_unavailable`, resend later. `rift server logs` has the details.",
        calls: &[(
            "symbols",
            r#"{"symbol": "rift://symbol/rust/example_project/config#load_config", "context": "worktree=/work/example-project"}"#,
        )],
    },
];

/// Generates the skill from the served tool listing.
///
/// Pure and deterministic: the same listing and form produce byte-identical
/// output.
///
/// # Errors
///
/// Returns [`TemplateToolMissing`] naming the missing tool when a scenario
/// shows a call of a tool the listing does not carry - the same no-drift check
/// the exported schema document enforces on the tool surface itself.
pub fn generate(tools: &[Tool], form: SkillForm) -> Result<String, TemplateToolMissing> {
    for &(name, _) in SCENARIOS.iter().flat_map(|scenario| scenario.calls) {
        if !tools.iter().any(|tool| tool.name.as_ref() == name) {
            return Err(TemplateToolMissing { name });
        }
    }
    Ok(skill_markdown(form))
}

/// Renders the plugin manifest (`plugin.json`) with this build's version.
///
/// Output is pretty-printed, ends with a trailing newline, and is
/// byte-identical across calls because `serde_json` stores objects as sorted
/// maps.
#[must_use]
pub fn plugin_manifest() -> String {
    let document = json!({
        "name": SKILL_NAME,
        "displayName": "Rift",
        "version": env!("CARGO_PKG_VERSION"),
        "description": PLUGIN_DESCRIPTION,
        "author": {
            "name": "volar.sh",
            "email": "contact@volar.sh",
            "url": "https://volar.sh",
        },
    });
    let mut rendered = format!("{document:#}");
    rendered.push('\n');
    rendered
}

/// Renders `SKILL.md`: frontmatter Claude Code reads to decide when to load
/// the skill, the setup of a workspace, then one section per scenario. The plugin
/// form appends the section for a reader without the `rift` executable.
fn skill_markdown(form: SkillForm) -> String {
    let mut rendered = String::new();
    rendered.push_str("---\n");
    let _ = writeln!(rendered, "name: {SKILL_NAME}");
    let _ = writeln!(rendered, "description: {}", json!(SKILL_DESCRIPTION));
    rendered.push_str("---\n\n");
    rendered.push_str("# Rift\n\n");
    rendered.push_str(
        "Use Rift instead of grep and file reads to find declarations, callers, call paths and \
         differences between branches, worktrees or commits. Read a file directly when it is \
         plain text you can name, or already open. Rift writes no source: apply a change with \
         your own edit tools.\n\n\
         The calls below read `/work/example-project` and its linked worktree `agent-a`. Name \
         your own worktree in `context`.\n\n\
         ## First contact with a project\n\
         Read the `rift://map` resource. Run the `rift config set` commands it recommends from \
         the workspace root, ask the user before running an install step it lists, then read \
         the map again. After adding a named profile, reconnect MCP.\n",
    );
    for scenario in SCENARIOS {
        let _ = write!(
            rendered,
            "\n## {}\n{}\n```text\n",
            scenario.situation, scenario.guidance
        );
        for (tool, arguments) in scenario.calls {
            let _ = writeln!(rendered, "{tool} {arguments}");
        }
        rendered.push_str("```\n");
    }
    if form == SkillForm::Plugin {
        rendered.push('\n');
        rendered.push_str(&missing_executable_markdown());
    }
    rendered
}

/// The plugin form's section for a reader without the `rift` executable.
fn missing_executable_markdown() -> String {
    let mut rendered = String::from("## Without the rift CLI\n\n");
    rendered.push_str(
        "The plugin starts its MCP server by running `rift mcp`, so the `rift` executable \
         must be on `PATH`. When Claude Code lists no rift tools, install it:\n\n",
    );
    let _ = writeln!(rendered, "- Linux and macOS: `{INSTALL_COMMAND_POSIX}`");
    let _ = writeln!(
        rendered,
        "- Windows PowerShell: `{INSTALL_COMMAND_POWERSHELL}`"
    );
    rendered.push('\n');
    rendered.push_str("Reconnect with `/mcp` after installing.\n\n");
    rendered.push_str(
        "If the workspace's own `.mcp.json` also has a `rift` entry, keep one: remove that \
         entry or uninstall the plugin.\n",
    );
    rendered
}

#[cfg(test)]
mod tests {
    use serde_json::Value;

    use super::{
        SCENARIOS, SKILL_DESCRIPTION, SkillForm, TemplateToolMissing, generate, plugin_manifest,
        skill_markdown,
    };

    /// Highest line count `SKILL.md` may reach: an agent loads all of it.
    const SKILL_MD_LINES_MAX: usize = 130;
    /// Highest combined length of the frontmatter `description` and an optional
    /// `when_to_use` (unused here) Claude Code reads before truncating.
    const FRONTMATTER_DESCRIPTION_BYTES_MAX: usize = 1_536;

    fn generated(form: SkillForm) -> String {
        let tools = crate::schema::tool_listing();
        generate(&tools, form).expect("the served surface must carry every called tool")
    }

    #[test]
    fn generate_is_deterministic_per_form() {
        for form in [SkillForm::Installed, SkillForm::Plugin] {
            assert_eq!(
                generated(form),
                generated(form),
                "generate must be byte-identical across calls"
            );
        }
    }

    #[test]
    fn generate_refuses_a_called_tool_the_surface_lacks() {
        let tools: Vec<_> = crate::schema::tool_listing()
            .into_iter()
            .filter(|tool| tool.name != "search")
            .collect();
        let error = generate(&tools, SkillForm::Installed)
            .expect_err("a called tool missing from the surface must refuse");
        assert_eq!(error, TemplateToolMissing { name: "search" });
        assert!(error.to_string().contains("`search`"));
    }

    #[test]
    fn every_example_call_is_valid_against_the_served_input_schema() {
        let tools = crate::schema::tool_listing();
        let rendered = generated(SkillForm::Installed);
        for &(name, arguments) in SCENARIOS.iter().flat_map(|scenario| scenario.calls) {
            assert!(
                rendered.contains(&format!("\n{name} {arguments}\n")),
                "SKILL.md must show the call {name} {arguments}"
            );
            let tool = tools
                .iter()
                .find(|tool| tool.name == name)
                .expect("generate checks every called tool");
            // The served schema leaves unknown names open; an example must use declared ones.
            let mut schema = tool.input_schema.as_ref().clone();
            schema.insert("additionalProperties".to_owned(), Value::Bool(false));
            let validator = jsonschema::validator_for(&Value::Object(schema))
                .expect("the served input schema compiles");
            let arguments: Value = serde_json::from_str(arguments).expect("arguments are JSON");
            let errors: Vec<_> = validator
                .iter_errors(&arguments)
                .map(|error| error.to_string())
                .collect();
            assert!(errors.is_empty(), "{name} {arguments}: {errors:?}");
        }
    }

    #[test]
    fn skill_markdown_stays_under_the_line_cap_in_both_forms() {
        for form in [SkillForm::Installed, SkillForm::Plugin] {
            let line_count = skill_markdown(form).lines().count();
            assert!(
                line_count <= SKILL_MD_LINES_MAX,
                "SKILL.md has {line_count} lines"
            );
        }
    }

    #[test]
    fn frontmatter_description_stays_under_the_combined_cap() {
        assert!(SKILL_DESCRIPTION.len() <= FRONTMATTER_DESCRIPTION_BYTES_MAX);
    }

    #[test]
    fn frontmatter_is_a_leading_yaml_block_naming_rift() {
        for form in [SkillForm::Installed, SkillForm::Plugin] {
            let rendered = skill_markdown(form);
            let mut lines = rendered.lines();
            assert_eq!(lines.next(), Some("---"));
            assert_eq!(lines.next(), Some("name: rift"));
            let description_line = lines
                .next()
                .expect("frontmatter carries a description line");
            assert!(description_line.starts_with("description: "));
            assert_eq!(lines.next(), Some("---"));
        }
    }

    #[test]
    fn plugin_form_carries_the_install_section_and_installed_form_does_not() {
        let plugin = skill_markdown(SkillForm::Plugin);
        assert!(plugin.contains("## Without the rift CLI"));
        assert!(plugin.contains("https://volar.sh/rift/install.sh"));
        assert!(plugin.contains("https://volar.sh/rift/install.ps1"));
        let installed = skill_markdown(SkillForm::Installed);
        assert!(!installed.contains("## Without the rift CLI"));
    }

    #[test]
    fn opening_prose_sends_a_change_back_to_the_agents_own_tools() {
        for form in [SkillForm::Installed, SkillForm::Plugin] {
            let rendered = skill_markdown(form);
            assert!(
                rendered
                    .contains("Rift writes no source: apply a change with your own edit tools."),
                "{rendered}"
            );
        }
    }

    #[test]
    fn workspace_preparation_reads_the_map_and_asks_before_an_install() {
        for form in [SkillForm::Installed, SkillForm::Plugin] {
            let rendered = skill_markdown(form);
            assert!(rendered.contains("Read the `rift://map` resource."));
            assert!(rendered.contains("Run the `rift config set` commands it recommends"));
            assert!(rendered.contains("ask the user before running an install step"));
        }
    }

    #[test]
    fn plugin_manifest_carries_this_builds_version_and_tagline() {
        let manifest = plugin_manifest();
        let document: Value =
            serde_json::from_str(&manifest).expect("the manifest must parse as JSON");
        assert_eq!(document["name"], "rift");
        assert_eq!(document["version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(
            document["description"],
            "Rift is a codebase intelligence layer for agents and humans."
        );
        assert!(manifest.ends_with('\n'));
        assert_eq!(manifest, plugin_manifest());
    }

    #[test]
    fn rendered_prose_carries_no_banned_dashes() {
        let rendered = generated(SkillForm::Plugin);
        assert!(!rendered.contains(['\u{2013}', '\u{2014}']), "{rendered}");
        assert!(!SKILL_DESCRIPTION.contains(['\u{2013}', '\u{2014}']));
    }
}
