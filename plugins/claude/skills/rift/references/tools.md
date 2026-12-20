# Rift MCP tools

Generated from the served tool surface.

## Name the worktree

When the repository has more than one checkout, every call that reads code passes `context`, starting with `worktree=` and the worktree name or the folder you work in, for example `worktree=agent-a`. A call without it is refused, and the refusal lists the worktrees. Each answer repeats the context it read.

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

Reads every edge of each `symbol`, in request order, in what `context` names.
`source` and `binding` select candidates; `page` and `max_results` page them.
`direction` reads `in` or `out` alone. Use `flows` for a path between two symbols.

Parameters:

- `context` - What to read, as `key=value` pairs joined by `&`.
- `symbol` (required) - One symbol address, or a list of up to 100.
- `direction` - `in` or `out`.
- `source` - One source of the symbol.
- `binding` - Complete resolver binding of one candidate.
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

## symbols

Reads the sources of each `symbol`, in request order, in what `context` names.
Full `binding` and `source` selection precedes grouping, result bounds and paging.
`include` requests source signatures or documentation, including fileless sources.
Empty candidates establish absence; unavailable selections report a typed reason.

Parameters:

- `context` - What to read, as `key=value` pairs joined by `&`.
- `symbol` (required) - One symbol address, or a list of up to 100.
- `source` - One source of the symbol.
- `binding` - Complete resolver binding.
- `include` - Metadata requested beside each source, including sources without bytes.
- `page` - Page of the answer.
- `max_results` - Entries per page.

