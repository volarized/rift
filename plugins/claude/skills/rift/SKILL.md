---
name: rift
description: "Use when preparing a workspace for Rift or reading code through Rift: check the map and configuration, search declarations and source text, read exact symbol FQDNs, and inspect contributions."
---

# Rift

Rift indexes this workspace's source and serves it over MCP: structured search, exact symbol reads, and syntax inspection.

Rift writes no source: apply a change with your own edit tools.

Read `rift://map` first for the selected workspace's layout, served languages, and language server recommendations. When preparing that workspace, run the relevant `rift config set` commands listed in the map from that workspace's root. Ask the user before running an install step the map lists. Read its map again after a configuration update.

After creating a named profile, reconnect MCP to use its `local:name` scope. Profiles are defined in the root `rift.toml`. The owner `local@name` selects a project registered under `[projects]`, and `local@name:profile` selects a profile defined in that project's own `rift.toml`.

## Name the worktree

When the repository has more than one checkout, every call that reads code passes `context`, starting with `worktree=` and the worktree name or the folder you work in, for example `worktree=agent-a`. A call without it is refused, and the refusal lists the worktrees. Each answer repeats the context it read.

## Which tool

| Situation | Tool |
| --- | --- |
| The target is unknown. | `search` |
| Every match of a regex in the project's text is needed. | `search` (with `:pattern` in `SERVICE :search`) |
| The exact symbol FQDN is known. | `symbols` |
| A package or runtime declaration is needed. | `search` (with `:scope "global"` or `"all"` in `SERVICE :search`; read the returned symbol FQDN with `symbols`) |
| A package version the project does not use, or a package it lacks, is needed. | `search` (with `:packages` and `:scope "global"` or `"all"` in `SERVICE :search`; read the returned symbol FQDN with `symbols`, naming the hit's release as `revision`) |
| The symbols that one known symbol calls, references, or is referenced by are needed. | `edges` (with `fqdn`; each edge names its direction, `in` or `out`) |
| The source and syntax structure of a symbol's declarations are needed. | `symbols`, `search` (read declarations with `symbols`; query `:SyntaxElement` with `search`; read source addresses with `resources/read`) |
| The call path between two known symbols, step by step, is needed. | `flows` (with `from` and `to`) |
| The declarations that reference a symbol, its impact (what changes when it does), or whether one symbol reaches another is needed. | `search` (with SPARQL property paths) |
| The declarations two revisions, or a revision and the working tree, hold differently are needed. | `search` (with `:change` in `SERVICE :search`) |
| The commit that made a change, found by its message, is needed. | `search` (with `:target "commit"` in `SERVICE :search`) |

## Search queries

`search` takes required `query` text and optional `language`, default `sparql`. Replace `<symbol-fqdn>` with a symbol FQDN returned by Rift.

- Name: `SELECT ?s {?s a :Symbol; :name "load_config"}`
- Usages: `SELECT ?u {<symbol-fqdn> :usages ?u}`
- Locations: `SELECT * {<symbol-fqdn> :usages/:range [:unit ?u; :start ?s; :end ?e]}`
- Distinct callers: `SELECT DISTINCT ?s {?s :references <symbol-fqdn>}`
- Third-level callees: `SELECT ?s {<symbol-fqdn> :calls/:calls/:calls ?s}`
- Flows: `SELECT ?flow ?index ?symbol {SERVICE :flows {?flow :query "load_config"; :max_results 2; :steps ?step . ?step :index ?index; :value ?symbol}} ORDER BY ?flow ?index`
- Regex: `SELECT ?p {SERVICE :search {?h :pattern "TODO|FIXME"; :target "file"; :path ?p}}`
- Count: `SELECT (COUNT(?u) AS ?n) {<symbol-fqdn> :usages ?u}`

Pass `page` and `max_results` to read another page at the same `revision`. Read exact symbols and contributions with the selected `revision`. Missing required facts return a typed unavailable outcome.

## When a call refuses

Read `rift server logs` when a refusal alone does not say why; it carries the workspace's own recorded diagnostics.

See [references/tools.md](references/tools.md) for every served tool's parameters.

## Without the rift CLI

The plugin starts its MCP server by running `rift mcp`, so the `rift` executable must be on `PATH`. When Claude Code lists no rift tools, install it:

- Linux and macOS: `curl --proto '=https' --tlsv1.2 -fsSL https://volar.sh/rift/install.sh | bash`
- Windows PowerShell: `irm https://volar.sh/rift/install.ps1 | iex`

The installer downloads the latest verified release for your platform and installs it for the current user. Reconnect with `/mcp` after installing.

A workspace that also carries a `rift` entry in its own `.mcp.json` (written by `rift configure mcp`) runs a second proxy beside the plugin's; both reach the same workspace server. Keep one: remove the project entry or uninstall the plugin.
