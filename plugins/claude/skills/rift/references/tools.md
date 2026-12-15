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

Reads each candidate's edges at each public `fqdn`, in request order. `source` and
`binding` select candidates, and `page` selects their page. `max_results` bounds
candidates and edge entries; claims at one physical occurrence stay together.
Continue with `edge_cursor` from `next_cursor`, keeping the selection, direction and
`max_results`. `direction` reads `in` or `out` alone. Use `search` for walks over edges.

Parameters:

- `context` - Source owner selected for this read.
- `fqdn` (required) - Public symbol address, or a bounded list of distinct addresses.
- `revision` - State of the selected workspace.
- `source` - Selects contributions before candidate grouping.
- `binding` - Complete resolver binding of one candidate.
- `direction` - `in` or `out` reads one direction.
- `include` - Projections attached to each edge.
- `page` - One-based candidate page after selection.
- `edge_cursor` - Opaque continuation of one requested symbol's entries on the selected candidate page.
- `max_results` - Candidates and edge entries per page, at most 10,000.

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

Reads the flows from `from` to `to`: paths of established edges, shortest first, each
step naming the exact `kind` of the edge that reaches it. An endpoint is a symbol
address, a source address, or an object with `fqdn` and the `symbols` `source` and
`binding` selectors. A source selects a contribution or a callable scope inside it.
Competing bindings stop their branch and return in `unresolved`. Use `edges` for the
direct edges of one symbol.

Parameters:

- `context` - Source owner selected for this read.
- `registry` - Selects the defining registry of a package pair.
- `from` (required) - Where each flow starts: a symbol address, a source address, or an endpoint object.
- `to` (required) - Where each flow ends.
- `revision` - State of the selected workspace.
- `max_results` - Flows to return, at most 32.
- `cursor` - Opaque continuation from the preceding page with the same endpoints and revision.

## search

The search tool allows you to query the codebase and find relevant symbols, source addresses, edges
and flows between them. Search supports queries in SPARQL language, and follows the
[SPARQL 1.2](https://www.w3.org/TR/sparql12-query/) specification.
In `SERVICE :search`, `:paths "src/**"` selects one include glob, equivalent to
`:paths '{"include":["src/**"]}'^^rdf:JSON`. The `rdf:JSON` form accepts `include` and
`exclude` lists for several globs.
A query answers from the facts the selected analyses established, and `page` and
`max_results` page every row of the answer. A read that finds no answer reports
`no_results_found`. A query that outlasts its deadline fails and returns no rows. The
server records missing source evidence in its operator logs.

Parameters:

- `context` - Source owner selected independently of the query's symbol addresses.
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

- `context` - Source owner selected for this read.
- `fqdn` (required) - Public symbol address, or a bounded list of distinct addresses.
- `revision` - State of the selected workspace.
- `source` - Selects contributions before candidate grouping and result bounds.
- `binding` - Complete resolver binding.
- `include` - Metadata requested beside each source, including sources without bytes.
- `page` - One-based source page after selection.
- `max_results` - Sources per page, at most 10,000.

