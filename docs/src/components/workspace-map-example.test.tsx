import { test } from "bun:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import type { ReactNode } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { WorkspaceMapExample } from "./workspace-map-example";

test("the map answers get the code block frame of the request, so their lines do not wrap", async () => {
  const { mcp, text, json } = (await WorkspaceMapExample()).props;
  const frame = (block: ReactNode) =>
    /<figure[^>]*? class="([^"]*)"/.exec(renderToStaticMarkup(block))?.[1];
  assert.ok(frame(mcp));
  for (const block of [text, json]) {
    assert.equal(frame(block), frame(mcp));
  }
});

test("the examples draw a scroll bar in a color that shows against their background", () => {
  const read = (path: string) => readFileSync(new URL(path, import.meta.url), "utf8");
  assert.match(read("./example-tabs.tsx"), /const panel = "example-panel /);
  assert.match(
    read("../app/global.css"),
    /\.example-panel \.fd-scroll-container::-webkit-scrollbar-thumb \{\s*background: var\(--muted-foreground\);/,
  );
});
