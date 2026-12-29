import { test } from "bun:test";
import assert from "node:assert/strict";
import { renderToStaticMarkup } from "react-dom/server";
import { ReadExample } from "./read-example";
import examples from "./workspace-examples.generated.json";

test("a text answer shows each recorded line in one element", () => {
  const html = renderToStaticMarkup(<ReadExample name="local-edges" />);
  const code = /<code[^>]*class="answer-text">(.*?)<\/code>/s.exec(html)?.[1] ?? "";
  // A line element closes after the span that holds its line break.
  const lines = code.split(/(?<=\n<\/span><\/span>)/).map((line) =>
    line
      .replace(/<[^>]*>/g, "")
      .replaceAll("&gt;", ">")
      .replaceAll("&lt;", "<")
      .replaceAll("&quot;", '"')
      .replaceAll("&#x27;", "'")
      .replaceAll("&amp;", "&"),
  );
  assert.deepEqual(lines, examples.queries["local-edges"].text.split(/(?<=\n)/));
});
