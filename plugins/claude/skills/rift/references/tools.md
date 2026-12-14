# Rift MCP tools

Generated from the served tool surface.

## change

Compares two independently selected local repository states. Each side carries Source
selectors. Results retain before and after identities and stored contribution bindings.
The server records missing source evidence in its operator logs.

Parameters:

- `from` - State before the change; omitted selectors use Source defaults.
- `to` - State after the change; omitted selectors use Source defaults.
- `max_results` - Results per page, at most 10,000.
- `page` - The 1-based page to show from the full comparison.

## edges

Reads the known edges of one symbol by its canonical `fqdn`, or of each symbol of a list
of FQDNs, and reports the `revision` each was read at. The answer holds one entry per
FQDN in request order. Each edge names its `direction` (`in` or `out`), its `kind`, and the
symbol at its other end. Use `symbols` to select candidates and sources and `search` for
walks over several edges.

Parameters:

- `fqdn` (required) - Canonical symbol address, or a list of distinct addresses.
- `registry` - Selects the defining registry of a package symbol.
- `revision` - Selects a commit, release, or served tree.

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

The search tool allows you to query the codebase and find relevant symbols, source addresses, edges
and flows between them. Search supports queries in SPARQL language, and follows the
[SPARQL 1.2](https://www.w3.org/TR/sparql12-query/) specification.
In `SERVICE :search`, `:paths "src/**"` selects one include glob, equivalent to
`:paths '{"include":["src/**"]}'^^rdf:JSON`. The `rdf:JSON` form accepts `include` and
`exclude` lists for several globs.
A read that finds no answer reports `no_results_found`.
The server records missing source evidence and bounds in its operator logs.

Parameters:

- `include` - Optional sections to attach to the query result.
- `query` (required) - Query text in `language`.
- `language` - The language of `query`.
- `page` - The 1-based page to read.
- `max_results` - Answer rows per page, at most 1000.
- `revision` - The indexed revision to read.

## symbols

Reads independent candidates at each public `fqdn`, in request order. Full `binding`
and `source` selection precedes grouping, result bounds and candidate paging.
`include` requests source signatures or documentation, including fileless sources.
Empty candidates establish absence; unavailable selections report a typed reason.
Use source addresses with `resources/read` to read bytes.

Parameters:

- `fqdn` (required) - Public symbol address, or a bounded list of distinct addresses.
- `revision` - State of the selected workspace.
- `source` - Selects contributions before candidate grouping and result bounds.
- `binding` - Complete resolver binding.
- `include` - Metadata requested beside each source, including sources without bytes.
- `page` - One-based candidate page after selection.
- `max_results` - Candidates per page, at most 10,000.

