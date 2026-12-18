import assert from "node:assert/strict";
import { test } from "node:test";
import { renderToStaticMarkup } from "react-dom/server";
import { MarkdownDescription } from "./markdown-description";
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

test("schema descriptions render Markdown and preserve literal expressions", async () => {
  const html = renderToStaticMarkup(
    await MarkdownDescription({ children: "Pass `symbol` with {context}." }),
  );
  assert.match(html, /<code>symbol<\/code>/);
  assert.match(html, /with \{context\}\./);
});
