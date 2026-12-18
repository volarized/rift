import assert from "node:assert/strict";
import { test } from "node:test";
import { renderToStaticMarkup } from "react-dom/server";
import { ExampleTabs } from "./example-tabs";

test("an example opens on its text response", () => {
  const html = renderToStaticMarkup(
    <ExampleTabs
      sparql={<code>SELECT ?symbol</code>}
      mcp={<code>request arguments</code>}
      text={<code>rows 1-5 of 5</code>}
      json={<code>answer json</code>}
    />,
  );
  assert.match(html, /rows 1-5 of 5/);
  assert.doesNotMatch(html, /SELECT \?symbol/);
  assert.ok(html.indexOf(">response<") < html.indexOf(">request<"), html);
});
