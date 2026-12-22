# Rift MCP tools

Generated from the served tool surface.

## Name the worktree

When the repository has more than one checkout, every call that reads code passes `context`. Use `worktree=.` for the main worktree, `worktree=agent-a` for a linked one, or `worktree=/work/example-project` for an absolute folder inside a checkout. Rift selects the deepest worktree containing that folder.

Each answer repeats the context it read; copy that value for later calls and check it against your working directory.

With one checkout, an omitted context reads its live files. With several, a call without context is refused and lists the worktree names, folders and branches. Client helpers can fill a missing value: Codex supplies its working folder, and `rift configure mcp --agent claude` installs a hook for Claude Code in linked worktrees.

An explicit context wins. The plugin alone installs no hook.

Join context keys with `&`: `worktree=agent-a&revision=HEAD~1` reads a commit, `worktree=.&staged=true` reads the Git index, and `package=pkg:cargo/serde@1.0.228` selects a package release. `project=docs-site&profile=docs` selects a registered project's profile. `change` takes a context on each side as `from` and `to`.

## change

Lists the symbols that differ between two states of the repository.
`from` and `to` are contexts, written as in the other tools. Each names its worktree as
in the other tools; with one checkout, each defaults to its live files.

Parameters:

- `from` - First state, as a context: `revision=main`.
- `to` - Second state, as a context.
- `page` - Page of the answer.
- `max_results` - Entries per page.

## edges

Reads every edge of a symbol: what it calls, uses and contains, and what calls, uses and contains it. Each edge names the line where it is written.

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

Sends a feedback report over HTTPS to the Rift intake, which collects and aggregates
reports. The server sends the caller's text and any diagnostic fields named in `include`.
The caller MUST omit secrets, personal data, and private source material. Before including
an exact excerpt from the conversation, the caller MUST show the user that excerpt and get
approval to send it in this report.

Parameters:

- `text` (required) - Report text sent verbatim.
- `include` - Diagnostic fields to send alongside `text`.

## flows

Finds the paths from one symbol to another along their edges, shortest first.
Each step names the kind of the edge that reaches it. `page` and `max_results` page the
flows.

Parameters:

- `context` - What to read, as `key=value` pairs joined by `&`.
- `from` (required) - Address of a symbol or a source.
- `to` (required) - Address of a symbol or a source.
- `page` - Page of the answer.
- `max_results` - Flows per page, at most 32.

## search

The search tool allows you to query the codebase and find relevant symbols, source addresses, edges
and flows between them. Search supports queries in SPARQL language, and follows the
[SPARQL 1.2](https://www.w3.org/TR/sparql12-query/) specification.
In `SERVICE :search`, `:paths "src/**"` selects one include glob, equivalent to
`:paths '{"include":["src/**"]}'^^rdf:JSON`. The `rdf:JSON` form accepts `include` and
`exclude` lists for several globs.
The `context` argument supplies the default for every service. A service's
`:context "worktree=agent-a&revision=HEAD~1"` selects its own worktree and commit.
A query answers from the facts the selected analyses established, and `page` and
`max_results` page every row of the answer. A read that finds no answer reports
`no_results_found`. A query that outlasts its deadline fails and returns no rows. The
server records missing source evidence in its operator logs.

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

Rift will fetch a symbol (or list of symbols) from the index at a given context (if not provided, the main worktree's current files are used).

Parameters:

- `context` - What to read, as `key=value` pairs joined by `&`.
- `symbol` (required) - One symbol address, or a list of up to 100.
- `source` - One source of the symbol.
- `include` - Any of `documentation`, `edges`, `preview`.
- `page` - Page of the answer.
- `max_results` - Entries per page.

