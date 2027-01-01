---
name: rift
description: "Use when reading or searching a codebase: finding a declaration, text or a regex, reading a symbol or its code, checking callers and impact before an edit, following a call path, comparing branches, worktrees or commits, looking into a dependency or the standard library, or preparing a workspace for Rift."
---

# Rift

Use Rift instead of grep and file reads to find declarations, callers, call paths and differences between branches, worktrees or commits. Read a file directly when it is plain text you can name, or already open. Rift writes no source: apply a change with your own edit tools.

The calls below read `/work/example-project` and its linked worktree `agent-a`. Name your own worktree in `context`.

## First contact with a project
Read the `rift://map` resource. Run the `rift config set` commands it recommends from the workspace root, ask the user before running an install step it lists, then read the map again. After adding a named profile, reconnect MCP.

## Find a declaration by name
The answer holds symbol addresses. The other tools take them.
```text
search {"query": "SELECT ?s {?s a :Symbol; :name \"load_config\"}", "context": "worktree=agent-a"}
```

## Find code when you do not know its name
Describe it in words.
```text
search {"query": "SELECT ?s ?path {SERVICE :search {?h :query \"read configuration\"; :symbol ?s; :path ?path}}", "context": "worktree=agent-a"}
```

## Find every match of a text or regex
Each row is a file and a line.
```text
search {"query": "SELECT ?path ?line {SERVICE :search {?h :pattern \"TODO|FIXME\"; :target \"file\"; :path ?path; :line ?line}}", "context": "worktree=agent-a"}
```

## Understand a symbol before you edit it
One answer gives its documentation, first callers and callees, the start of its code and a source address.
```text
symbols {"symbol": "rift://symbol/rust/example_project/config#load_config", "context": "worktree=agent-a"}
```

## Read the code
Pass a source address from an earlier answer, or leave out the `#` range to read the whole file.
```text
sources {"source": "rift://source?namespace=local&worktree=agent-a&path=src/config.rs#174-351", "context": "worktree=agent-a"}
```

## Find who uses a symbol and what breaks if you change it
`edges` gives the direct users with their lines. The `+` path adds everything that reaches the symbol through them.
```text
edges {"symbol": "rift://symbol/rust/example_project/config#load_config", "direction": "in", "context": "worktree=agent-a"}
search {"query": "SELECT DISTINCT ?user {?user :references+ <rift://symbol/rust/example_project/config#load_config>}", "context": "worktree=agent-a"}
```

## Find how one symbol reaches another
No flow can also mean a call Rift could not follow, such as one inside a macro: check the callers with `edges`.
```text
flows {"from": "rift://symbol/rust/example_project#load_default_config", "to": "rift://symbol/rust/example_project/config#parse_config", "context": "worktree=agent-a"}
```

## See what a branch changed, or compare worktrees
The answer lists the changed symbols with a source address for each side. The second call compares the main worktree with `agent-a`.
```text
change {"from": "revision=main", "to": "worktree=agent-a"}
change {"from": "worktree=.", "to": "worktree=agent-a"}
```

## Read staged or committed code
Check what is staged, read a symbol one commit back, or find the commit by its message.
```text
change {"from": "worktree=agent-a&revision=HEAD", "to": "worktree=agent-a&staged=true"}
symbols {"symbol": "rift://symbol/rust/example_project/config#load_config", "context": "worktree=agent-a&revision=HEAD~1"}
search {"query": "SELECT ?message ?revision {SERVICE :search {?h :target \"commit\"; :query \"load_config\"; :hit ?record . ?record :commit ?commit . ?commit :message ?message; :revision ?revision}}", "context": "worktree=agent-a"}
```

## Look into a dependency or the standard library
Read a symbol the project uses by its address. Search a package by name, then read a hit, with `package` in `context` for a release the project does not use.
```text
symbols {"symbol": "rift://symbol/rust/std/fs#read_to_string", "context": "worktree=agent-a"}
search {"query": "SELECT ?s {SERVICE :search {?h :query \"Buffer\"; :scope \"global\"; :packages '[{\"manager\":\"cargo\",\"registry\":\"crates.io\",\"name\":\"itoa\"}]'^^rdf:JSON; :symbol ?found . ?found :fqdn ?s}}", "context": "worktree=agent-a"}
symbols {"symbol": "rift://symbol/rust/itoa#Buffer", "context": "worktree=agent-a&package=pkg:cargo/itoa@1.0.15"}
```

## Read the next page
Read page 1, then repeat the call with `page` and the same `query`, `context` and `max_results`. If a later page is refused, read page 1 again.
```text
search {"query": "SELECT ?s {?s a :Symbol}", "context": "worktree=agent-a", "max_results": 5}
search {"query": "SELECT ?s {?s a :Symbol}", "context": "worktree=agent-a", "max_results": 5, "page": 2}
```

## Recover from a refused call
Change what the message names and send the call again. For a missing worktree, choose the one that holds your working directory. After `temporarily_unavailable`, resend later. `rift server logs` has the details.
```text
symbols {"symbol": "rift://symbol/rust/example_project/config#load_config", "context": "worktree=/work/example-project"}
```

## Without the rift CLI

The plugin starts its MCP server by running `rift mcp`, so the `rift` executable must be on `PATH`. When Claude Code lists no rift tools, install it:

- Linux and macOS: `curl --proto '=https' --tlsv1.2 -fsSL https://volar.sh/rift/install.sh | bash`
- Windows PowerShell: `irm https://volar.sh/rift/install.ps1 | iex`

Reconnect with `/mcp` after installing.

If the workspace's own `.mcp.json` also has a `rift` entry, keep one: remove that entry or uninstall the plugin.
