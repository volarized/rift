import { test } from "bun:test";
import assert from "node:assert/strict";
import { renderToStaticMarkup } from "react-dom/server";
import { ReadExample } from "./read-example";
import examples from "./workspace-examples.generated.json";

test("a text answer is one block that keeps the recorded lines", () => {
  const html = renderToStaticMarkup(<ReadExample name="local-edges" />);
  const [, pre, code] =
    /<pre class="([^"]*)">.*?<code[^>]*class="answer-text">(.*?)<\/code>/s.exec(html) ?? [];
  // `*:block` replaces the column that Fumadocs makes of the children of `code`.
  assert.deepEqual(
    pre.split(" ").filter((name) => /^\*:(?:block|flex|grid)$/.test(name)),
    ["*:block"],
  );
  const text = code
    .replace(/<[^>]*>/g, "")
    .replaceAll("&gt;", ">")
    .replaceAll("&lt;", "<")
    .replaceAll("&quot;", '"')
    .replaceAll("&#x27;", "'")
    .replaceAll("&amp;", "&");
  assert.equal(text, examples.queries["local-edges"].text);
});
