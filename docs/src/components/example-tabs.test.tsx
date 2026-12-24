import { mock, test } from "bun:test";
import assert from "node:assert/strict";
import * as React from "react";
import { renderToStaticMarkup } from "react-dom/server";

// The server renderer runs no effects: collect layout effects and count started animations.
const effects: (() => void)[] = [];
let animations = 0;
mock.module("react", () => ({
  ...React,
  useLayoutEffect: (effect: () => void) => {
    effects.push(effect);
  },
}));
mock.module("motion/react", () => ({
  animate: () => {
    animations += 1;
    return { stop: () => {} };
  },
  useReducedMotion: () => false,
}));

const { ExampleTabs } = await import("./example-tabs");
const { TypingAnimation, TypingCode } = await import("./typing-code");

function mount(element: React.ReactElement) {
  effects.length = 0;
  animations = 0;
  const html = renderToStaticMarkup(element);
  for (const effect of effects) effect();
  return html;
}

const answer = "rift://symbol/rust/example_project/config#load_config";

test("an example opens on its text response", () => {
  const html = mount(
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

test("a text answer shown at page load keeps its text and does not type", () => {
  const html = mount(
    <ExampleTabs
      mcp={<code>request arguments</code>}
      text={<TypingCode source={answer} />}
      json={<code>answer json</code>}
    />,
  );
  assert.ok(html.includes(`<span class="answer-address">${answer}</span>`), html);
  assert.equal(animations, 0);
});

test("a text answer opened by the reader types", () => {
  mount(
    <TypingAnimation value={true}>
      <TypingCode source={answer} />
    </TypingAnimation>,
  );
  assert.equal(animations, 1);
});
