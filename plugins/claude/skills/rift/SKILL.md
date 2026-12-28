---
name: rift
description: "Use when preparing a workspace for Rift or reading code through Rift: check the map and configuration, search declarations and source text, read exact symbol addresses, and inspect contributions."
---

# Rift

Rift indexes this workspace's source and serves it over MCP: structured search, symbol outlines, source code, and syntax inspection.

Rift writes no source: apply a change with your own edit tools.

Read `rift://map` first for the selected workspace's layout, served languages, and language server recommendations. When preparing that workspace, run the relevant `rift config set` commands listed in the map from that workspace's root.

Ask the user before running an install step the map lists. Read its map again after a configuration update.

After creating a named profile, reconnect MCP to use its `local:name` scope. Profiles are defined in the root `rift.toml`. The owner `local@name` selects a project registered under `[projects]`, and `local@name:profile` selects a profile defined in that project's own `rift.toml`.

## Name the worktree

When the repository has more than one checkout, every call that reads code passes `context`. Use `worktree=.` for the main worktree, `worktree=agent-a` for a linked one, or `worktree=/work/example-project` for an absolute folder inside a checkout. Rift selects the deepest worktree containing that folder.

Each answer repeats the context it read; copy that value for later calls and check it against your working directory.

With one checkout, an omitted context reads its live files. With several, live files, staged files and `HEAD` differ between worktrees: a call that reads them without `worktree` is refused, and the refusal lists the worktree names, folders and branches. A branch, a tag or a commit ID needs no worktree, as in `revision=main`. Client helpers can fill a missing value: Codex supplies its working folder, and `rift configure mcp --agent claude` installs a hook for Claude Code in linked worktrees.

An explicit context wins. The plugin alone installs no hook.

Join context keys with `&`: `worktree=agent-a&revision=HEAD~1` reads a commit, `worktree=.&staged=true` reads the Git index, and `package=pkg:cargo/serde@1.0.228` selects a package release. `project=docs-site&profile=docs` selects a registered project's profile. `change` takes a context on each side as `from` and `to`, each under the same rule.

## Which tool

| Situation | Tool |
| --- | --- |
| The target is unknown. | `search` |
| Every match of a regex in the project's text is needed. | `search` (with `:pattern` in `SERVICE :search`) |
| The exact symbol address is known. | `symbols` |
| A package or runtime declaration is needed. | `search` (with `:scope "global"` or `"all"` in `SERVICE :search`; read the returned symbol address with `symbols`) |
| A package version the project does not use, or a package it lacks, is needed. | `search` (with `:packages` and `:scope "global"` or `"all"` in `SERVICE :search`; read the returned symbol address with `symbols`, selecting the hit's release with `package` in `context`) |
| The symbols that one known symbol calls, references, or is referenced by are needed. | `edges` (with `symbol`; each edge names its direction, `in` or `out`) |
| The source and syntax structure of a symbol's declarations are needed. | `symbols`, `sources`, `search` (read outlines with `symbols`, code at returned source addresses with `sources`, and `:SyntaxElement` with `search`) |
| The call path between two known symbols, step by step, is needed. | `flows` (with `from` and `to`) |
| The declarations that reference a symbol, its impact (what changes when it does), or whether one symbol reaches another is needed. | `search` (with SPARQL property paths) |
| The declarations two revisions, or a revision and the working tree, hold differently are needed. | `change` (with `from` and `to` context strings) |
| The commit that made a change, found by its message, is needed. | `search` (with `:target "commit"` in `SERVICE :search`) |

## Search queries

`search` takes required SPARQL `query` text. Replace `<symbol-address>` with a symbol address returned by Rift.

- Name: `SELECT ?s {?s a :Symbol; :name "load_config"}`
- Usages: `SELECT ?u {<symbol-address> :usages ?u}`
- Locations: `SELECT * {<symbol-address> :usages/:range [:unit ?u; :start ?s; :end ?e]}`
- Distinct callers: `SELECT DISTINCT ?s {?s :references <symbol-address>}`
- Third-level callees: `SELECT ?s {<symbol-address> :calls/:calls/:calls ?s}`
- Flows: `SELECT ?flow ?index ?symbol {SERVICE :flows {?flow :query "load_config"; :max_results 2; :steps ?step . ?step :index ?index; :value ?symbol}} ORDER BY ?flow ?index`
- Regex: `SELECT ?p {SERVICE :search {?h :pattern "TODO|FIXME"; :target "file"; :path ?p}}`
- Count: `SELECT (COUNT(?u) AS ?n) {<symbol-address> :usages ?u}`

Read page 1 first, then pass `page` with the same `query` and `context`: later pages continue the answer of page 1. When one is refused, read page 1 again. Use `revision` inside `context` for committed source.

`symbols` shows documentation, up to 5 edges per direction and the first 100 lines of each source by default. Use `sources` for code and `edges` for all edges, with those of a configured language server.

## When a call refuses

For `invalid_request`, correct the argument the message names. A missing worktree context lists the available checkouts; choose the folder holding your working directory. If `temporarily_unavailable` reports indexing in progress, wait before retrying.

A missing symbol returns an empty source list with nearby addresses. Read `rift server logs` when the message needs the workspace's recorded diagnostics.

See [references/tools.md](references/tools.md) for every served tool's parameters.

## Without the rift CLI

The plugin starts its MCP server by running `rift mcp`, so the `rift` executable must be on `PATH`. When Claude Code lists no rift tools, install it:

- Linux and macOS: `curl --proto '=https' --tlsv1.2 -fsSL https://volar.sh/rift/install.sh | bash`
- Windows PowerShell: `irm https://volar.sh/rift/install.ps1 | iex`

The installer downloads the latest verified release for your platform and installs it for the current user. Reconnect with `/mcp` after installing.

A workspace that also carries a `rift` entry in its own `.mcp.json` (written by `rift configure mcp`) runs a second proxy beside the plugin's; both reach the same workspace server. Keep one: remove the project entry or uninstall the plugin.
