`mcp-2026-07-28.schema.json` is the MCP revision 2026-07-28 schema embedded in
`@modelcontextprotocol/conformance` 0.2.0, installed by `tools/mcp-conformance`.
The upstream schema is at
https://github.com/modelcontextprotocol/modelcontextprotocol/blob/main/schema/2026-07-28/schema.json.

The fixture preserves the schema values, serialized with two-space indentation,
ASCII escapes, and a final newline. Its SHA-256 is
`3f8aa955bec10cd74568223a2907fd7e4999b28f60cb68a70c6632cc3b2f5024`.
`mcp-2026-07-28.LICENSE` preserves the package's license notice.

The stdio test selects each method's response definition through `$ref`. Validating
the root schema alone would not check the response: the root only defines `$defs`.
