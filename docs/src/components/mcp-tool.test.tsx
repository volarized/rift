import assert from "node:assert/strict";
import { test } from "node:test";
import { renderToStaticMarkup } from "react-dom/server";
import { McpTool, type McpToolDefinition } from "./mcp-tool";

test("tool descriptions render inline code and paragraphs", async () => {
  const tool: McpToolDefinition = {
    name: "symbols",
    description: "Reads `symbol`.\n\nReturns **sources**.",
    input_schema: { type: "object" },
    output_schema: { type: "object" },
  };
  const html = renderToStaticMarkup(await McpTool({ tool }));
  assert.match(html, /<p>Reads <code>symbol<\/code>\.<\/p>/);
  assert.match(html, /<p>Returns <strong>sources<\/strong>\.<\/p>/);
});

test("literal braces in a tool description stay text", async () => {
  const tool: McpToolDefinition = {
    name: "symbols",
    description: "Pass `symbol` with {context}.",
    input_schema: { type: "object" },
    output_schema: { type: "object" },
  };
  const html = renderToStaticMarkup(await McpTool({ tool }));
  assert.match(html, /<code>symbol<\/code>/);
  assert.match(html, /with \{context\}\./);
});
