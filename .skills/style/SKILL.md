---
name: style
description: Apply Rift's style to the MCP guide, captured tool responses, and index CLI output. Use when incorporating author feedback into those surfaces.
---

# Rift style

## Write the guide around the next action

- Point readers to the usage page for configuring the MCP server and skills for their agent.
- State that Rift follows the MCP specification. Link the JSON Schema for structured responses
  and explain that compact text uses fewer tokens.
- Explain setup in terms of the baseline index and map. Direct readers to `/rift` to check the
  selected workspace, apply applicable map recommendations, and read the map again after an update.
- Call the canonical `rift://symbol/...` value a **symbol ID**.
- Let a captured request and response show their own structure. Reserve adjacent prose for decisions
  the example cannot show, such as when to pick a tool or which revision to send on the next page.
  Keep field contracts in the protocol reference and schema.
- Keep `rift://map` under Resources with its captured request and response. Treat the map as a
  revisioned overview of directories, documentation, dependencies, and effective language settings.
  A positive file or symbol count marks a language in use. List those languages by name with totals
  such as `rust: 4 files | 10 symbols` and nested settings. List the remaining names in one sorted
  `unused, but can be configured:` line. Keep their settings in JSON. Describe counts and settings
  without a separate file catalog or resource paging.
- Capture examples from the served Rust tools. Regenerate the docs artifacts after a change in
  wording, fields, or output shape.

## Keep MCP text compact

Use literal, aligned plain-text tables for search. Keep result ranges lowercase, abbreviate Git
commit hashes to eight characters in text, and show the actual empty-result message. Display Text
examples in code blocks with a 500 ms eased reveal. Use lowercase monospace `request` and
`response` tabs.

For `symbols`, start with the symbol ID and put pagination on the next line when applicable.
Show the selected source and documentation under each facet. Spell a release line as
`release: 3.12.3`.

```text
rift://symbol/local/~/rust/example_project/config/load_config
page 1/2, total 2 results
facets 1/2:
    source:
        ...
    doc:
        ...
```

For `edges`, start each entry with the symbol ID. Keep `edges:` and its `in:` and `out:` groups
compact with one `kind: symbol ID` per row. A missing or unavailable entry says so on its first
line and lists no edge.

```text
rift://symbol/local/~/rust/example_project/config/load_config
edges:
    in:
        calls: rift://symbol/local/~/rust/example_project/config/load_default_config
    out:
        calls: rift://symbol/local/~/rust/example_project/config/parse_config
```

For a confirmed miss, name the missing symbol explicitly in text and carry the same fact and
message in JSON. List up to three actual close matches when available. Skip the heading when
there are no matches.

```text
Symbol rift://symbol/local/~/rust/example_project/config/load_confg not found.
Please check you're passing the symbol name correctly.
Here are some closest matches:
- rift://symbol/local/~/rust/example_project/config/load_config
```

For `facets`, text shows the facet number and symbol ID, file or source unit and byte range,
exact code, and edges. Clients needing the syntax tree can read the structured answer.

```text
facet 1 of rift://symbol/local/~/rust/example_project/config/load_config
declared in src/config.rs | bytes 218..361
code:
    pub fn load_config(path: &Path) -> Result<Config, ConfigError> {
        let text = std::fs::read_to_string(path)?;
        parse_config(path, &text)
    }
edges:
    calls: rift://symbol/local/~/rust/example_project/config/parse_config
```

Start execution errors with `error - <category>` and put the useful message on the next line
without indentation. Leave retry directives and registered diagnostic identities out of the text.
For an index still preparing, give the lowest reliable wait estimate in seconds. Use
`Indexing in progress, please try again in several seconds.` when no estimate is available.

```text
error - invalid request
Pass a symbol ID to symbols.
```

## Present index operations plainly

Use the checked-in command help and actual behavior when documenting `rift index`. `sync` runs
`--initial` by default or `--full` when given, refuses both together, accepts
`--max-revisions=N` with a default of three, and can run with `--background`. `prune` takes
`--all`, optionally `--only-worktrees`, and `--revisions=N`. `info`
presents index size in MB or GB, the worktrees, symbol and edge totals, and whether a background
indexer is running.

Show actual `docs` and `source` progress on separate, aligned rows, with status and bars where
the totals are known.

```text
docs    [####......]
source  [######....]
```
