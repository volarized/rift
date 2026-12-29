# Rift MCP tools

Generated from the served tool surface.

## Name the worktree

When the repository has more than one checkout, every call that reads code passes `context`. Use `worktree=.` for the main worktree, `worktree=agent-a` for a linked one, or `worktree=/work/example-project` for an absolute folder inside a checkout. Rift selects the deepest worktree containing that folder.

Each answer repeats the context it read; copy that value for later calls and check it against your working directory.

With one checkout, an omitted context reads its live files. With several, live files, staged files and `HEAD` differ between worktrees: a call that reads them without `worktree` is refused, and the refusal lists the worktree names, folders and branches. A branch, a tag or a commit ID needs no worktree, as in `revision=main`. Client helpers can fill a missing value: Codex supplies its working folder, and `rift configure mcp --agent claude` installs a hook for Claude Code in linked worktrees.

An explicit context wins. The plugin alone installs no hook.

Join context keys with `&`: `worktree=agent-a&revision=HEAD~1` reads a commit, `worktree=.&staged=true` reads the Git index, and `package=pkg:cargo/serde@1.0.228` selects a package release. `project=docs-site&profile=docs` selects a registered project's profile. `change` takes a context on each side as `from` and `to`, each under the same rule.

## change

Lists the symbols and the Git submodules that differ between two states of the repository.

`from` and `to` are contexts, written as in the other tools. Each names its worktree as in the other tools; with one checkout, each defaults to its live files.

Parameters:

- `from` - First state, as a context: `revision=main`.
- `to` - Second state, as a context.
- `page` - Page of the answer.
- `max_results` - Entries per page.

## edges

Reads every edge of a symbol: what it calls, uses and contains, and what calls, uses and contains it. Each edge names the line where it is written. `edges` also asks the configured language server; `symbols` does not.

Use `flows` for a path between two symbols.

Parameters:

- `context` - What to read, as `key=value` pairs joined by `&`.
- `symbol` (required) - One symbol address, or a list of up to 100.
- `direction` - `in` or `out`.
- `source` - One source of the symbol.
- `include` - `providers` adds the tool that found each edge.
- `page` - Page of the answer.
- `max_results` - Entries per page.

## feedback

Sends a report about Rift to its developers over HTTPS.

Leave out secrets, personal data and private source. Show the user any exact excerpt from the conversation, and ask before you send it.

Parameters:

- `text` (required) - The report, up to 4,096 bytes.
- `include` - `os`, `rift_version`.

## flows

Finds the paths from one symbol to another along their edges, shortest first.

Each step names the kind of the edge that reaches it.

Parameters:

- `context` - What to read, as `key=value` pairs joined by `&`.
- `from` (required) - Address of a symbol or a source.
- `to` (required) - Address of a symbol or a source.
- `page` - Page of the answer.
- `max_results` - Flows per page, at most 32.

## search

Runs a SPARQL query over symbols, sources, edges and commits.

`SERVICE :search` finds text and names. At a revision or in staged files it finds names only: read the text with `sources`. Pass an address from the answer to `symbols`.

Parameters:

- `context` - What to read, as `key=value` pairs joined by `&`.
- `query` (required) - The SPARQL query.
- `include` - `providers` adds the tools that found the edges.
- `page` - Page of the answer.
- `max_results` - Entries per page.

## sources

Reads the code at a source address: a whole file or a byte range of it.

Pass one address or a list of up to 100. The answers of the other tools contain these addresses.

Parameters:

- `context` - What to read, as `key=value` pairs joined by `&`.
- `source` (required) - One source address, or a list of up to 100.
- `page` - Page of each source.
- `max_results` - Lines per page.

## symbols

Rift will fetch a symbol (or list of symbols) from the index at a given context (with one checkout, the default is its live files).

Parameters:

- `context` - What to read, as `key=value` pairs joined by `&`.
- `symbol` (required) - One symbol address, or a list of up to 100.
- `source` - One source of the symbol.
- `include` - Any of `documentation`, `edges`, `preview`.
- `page` - Page of the answer.
- `max_results` - Entries per page.

