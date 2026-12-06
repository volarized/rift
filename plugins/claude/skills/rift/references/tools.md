# Rift MCP tools

Generated from the served tool surface.

## edges

Reads the known edges of one symbol by its canonical `fqdn`, or of each symbol of a list
of FQDNs, and reports the `revision` each was read at. The answer holds one entry per
FQDN in request order. Each edge names its `direction` (`in` or `out`), its `kind`, and the
symbol at its other end. Use `symbols` to read a symbol's declarations and `search` for
walks over several edges.

Parameters:

- `fqdn` (required) - Canonical symbol address, or a list of distinct addresses.
- `registry` - Selects the defining registry of a package symbol.
- `revision` - Selects a commit, release, or served tree.

## facets

Reads every declaration of `fqdn`, or of each symbol of a list, with its location,
source, and syntax structure. The answer holds one entry per symbol, in request order.
The result includes each declaration's syntax tree.
`page` selects declarations at the revision the answer names.
Use `revision` to read a commit or release, or to pin the served working tree.

Parameters:

- `fqdn` (required) - The symbol whose declarations the server reads, or a list of distinct symbols.
- `registry` - Defining registry of a package symbol.
- `max_results` - Results per page, at most 100.
- `page` - The 1-based page to read.
- `revision` - The revision to read.

## feedback

Sends a feedback report over HTTPS to the public Rift intake, or to the intake that
`RIFT_FEEDBACK_URL` names in the server's environment. The server sends the
caller's text and any selected diagnostic fields. The caller MUST omit secrets,
personal data, and private source material. The caller MUST obtain the user's
approval for any exact conversation excerpt before including it in a report.

Parameters:

- `text` (required) - Report text sent verbatim.
- `include` - Diagnostic fields to send alongside `text`.

## flows

Reads the flows from the symbol `from` to the symbol `to`: the paths of call edges that
lead from one to the other, shortest first, each listing its steps in call order. The
walk is the one `SERVICE :flows` runs, seeded with the pair. Both symbols belong to one
owner. Use `edges` for the direct edges of one symbol.

Parameters:

- `from` (required) - The symbol each flow starts at: the first caller.
- `to` (required) - The symbol each flow ends at: the last callee.
- `registry` - Selects the defining registry of a package pair.
- `revision` - Selects a commit, release, or served tree.
- `max_results` - Flows to return, at most 32.

## search

The search tool allows you to query the codebase and find relevant symbols, facets, edges
and flows between them. Search supports queries in SPARQL language, and follows the
[SPARQL 1.2](https://www.w3.org/TR/sparql12-query/) specification.
In `SERVICE :search`, `:paths "src/**"` selects one include glob, equivalent to
`:paths '{"include":["src/**"]}'^^rdf:JSON`. The `rdf:JSON` form accepts `include` and
`exclude` lists for several globs.
A query over the captured inventory answers from partly covered facts. A query whose
answer needs every fact answers `unavailable` with `insufficient_coverage` when the
selected coverage cannot establish that answer. A bound ends the answer with the rows
it reached. The server records read warnings and bounds in its logs.

Parameters:

- `include` - Optional sections to attach to the query result.
- `query` (required) - Query text in `language`.
- `language` - The language of `query`.
- `page` - The 1-based page to read.
- `max_results` - Answer rows per page, at most 1000.
- `revision` - The indexed revision to read.

## symbols

Reads one logical symbol by its canonical `fqdn`, or each symbol of a list of FQDNs, and
reports the selected `revision`. The answer holds one entry per FQDN, in request order.
`page` selects declarations at that revision. Documentation and declaration source are
selected by default. `include` adds sections and `exclude` removes them. A complete miss
returns no content. An unavailable selection returns its typed cause. Use `search` to
discover FQDNs and `facets` to read syntax structure.

Parameters:

- `fqdn` (required) - Canonical symbol address, or a list of distinct addresses.
- `registry` - Selects the defining registry of a package symbol.
- `include` - Sections to add to the default `documentation` and `source` selections.
- `exclude` - Sections to remove after applying the defaults and `include`.
- `revision` - Selects a commit, release, or served tree.
- `page` - The 1-based declaration page.
- `max_results` - Declarations per page, at most 10,000.

