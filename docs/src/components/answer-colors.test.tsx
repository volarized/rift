import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import { evaluate } from "@mdx-js/mdx";
import { applyMdxPreset } from "fumadocs-mdx/config";
import * as runtime from "react/jsx-runtime";
import { renderToStaticMarkup } from "react-dom/server";
import { colorText, edgeKinds } from "./answer-colors";
import { TypingCode } from "./typing-code";

const symbols = `rift://symbol/rust/example_project/config#load_config
context: worktree=. (main worktree)

sources (1/1):
  rift://source?namespace=local&path=src/config.rs#218-361 :
    doc: Loads the workspace configuration from \`rift.toml\`.
    edges:
      in 2/2:
        calls    | rift://symbol/rust/example_project/config#load_default_config | src/config.rs:17
        contains | rift://symbol/rust/example_project/config                     | src/lib.rs:1
      out 5/6:
        calls    | rift://symbol/rust/example_project/config#parse_config        | src/config.rs:21
        calls    | rift://symbol/rust/std/fs#read_to_string
        has_type | rift://symbol/rust/example_project/config#Config              | src/config.rs:6
        has_type | rift://symbol/rust/example_project/error#ConfigError          | src/error.rs:2
        has_type | rift://symbol/rust/core/result#Result
    preview:
      pub fn load_config(path: &Path) -> Result<Config, ConfigError> {
          let text = std::fs::read_to_string(path)?;
          parse_config(path, &text)
      }`;

test("symbols mock keeps its text and colors addresses, headers, kinds and places", () => {
  const tokens = colorText(symbols);
  assert.equal(tokens.map((token) => token.text).join(""), symbols);
  const colored = (color: string) =>
    tokens.filter((token) => token.color === color).map((token) => token.text);
  assert.equal(colored("address").length, 9);
  assert.deepEqual(colored("header"), [
    "sources (1/1):",
    "doc:",
    "edges:",
    "in 2/2:",
    "out 5/6:",
    "preview:",
  ]);
  assert.deepEqual(colored("kind"), [
    "calls",
    "contains",
    "calls",
    "calls",
    "has_type",
    "has_type",
    "has_type",
  ]);
  assert.deepEqual(colored("place"), [
    "src/config.rs:17",
    "src/lib.rs:1",
    "src/config.rs:21",
    "src/config.rs:6",
    "src/error.rs:2",
  ]);
  const plain = tokens
    .filter((token) => !token.color)
    .map((token) => token.text)
    .join("");
  assert.ok(plain.includes("context: worktree=. (main worktree)"));
  assert.ok(plain.includes("Loads the workspace configuration from `rift.toml`."));
  assert.ok(plain.includes("pub fn load_config(path: &Path) -> Result<Config, ConfigError>"));
});

test("every protocol edge kind is colored at the start of an edge line", () => {
  const protocol = readFileSync(
    new URL("../../../crates/rift-protocol/src/read.rs", import.meta.url),
    "utf8",
  );
  const declaration = protocol.match(/pub enum EdgeKind \{([^}]+)\}/)?.[1];
  assert.ok(declaration);
  const kinds = [...declaration.matchAll(/^ {4}(\w+),$/gm)].map((match) =>
    match[1].replace(/([a-z])([A-Z])/g, "$1_$2").toLowerCase(),
  );
  assert.deepEqual([...edgeKinds], kinds);
  for (const kind of kinds) {
    for (const prefix of ["  ", "  ↳ "]) {
      const tokens = colorText(`${prefix}${kind} | rift://symbol/rust/example_project#main`);
      assert.deepEqual(
        tokens.filter((token) => token.color === "kind").map((token) => token.text),
        [kind],
      );
    }
  }
});

test("paged headers and whole error lines keep their colors", () => {
  assert.deepEqual(colorText("  out 11-20/148:"), [
    { text: "  ", start: 0 },
    { text: "out 11-20/148:", start: 2, color: "header" },
  ]);
  for (const error of [
    "error - invalid request",
    "error - rift://symbol/rust/example_project#main at src/main.rs:1",
    "symbols failed: invalid request",
    "src/config.rs:17 failed: invalid request",
  ]) {
    assert.deepEqual(colorText(error), [{ text: error, start: 0, color: "error" }]);
    assert.deepEqual(colorText(`answer\n${error}`), [
      { text: "answer\n", start: 0 },
      { text: error, start: 7, color: "error" },
    ]);
  }
});

test("answer component renders color spans and escapes code", () => {
  const html = renderToStaticMarkup(<TypingCode source={symbols} />);
  assert.match(html, /class="answer-text"/);
  for (const color of ["address", "header", "kind", "place"]) {
    assert.ok(html.includes(`class="answer-${color}"`));
  }
  assert.match(html, /Result&lt;Config, ConfigError&gt;/);
  assert.match(
    renderToStaticMarkup(<TypingCode source="error - invalid request" />),
    /class="answer-error"/,
  );
});

test("answer component puts each source line in one element, color spans inside", () => {
  const source =
    "sources (1/1):\n\n  calls | rift://symbol/rust/example_project#main | src/main.rs:1";
  const html = renderToStaticMarkup(<TypingCode source={source} />);
  const code = /<code[^>]*>(.*)<\/code>/s.exec(html)?.[1];
  assert.equal(
    code,
    [
      // A colored line.
      '<span><span class="answer-header">sources (1/1):</span><span>\n</span></span>',
      // A blank line.
      "<span><span>\n</span></span>",
      '<span><span>  </span><span class="answer-kind">calls</span><span> | </span>' +
        '<span class="answer-address">rift://symbol/rust/example_project#main</span>' +
        '<span> | </span><span class="answer-place">src/main.rs:1</span></span>',
    ].join(""),
  );
});

test("fenced text keeps a full line for a blank Shiki row", async () => {
  const { default: Content } = await evaluate("```text\nfirst\n\nlast\n```", {
    ...(await applyMdxPreset({})("runtime")),
    ...runtime,
  });
  assert.match(renderToStaticMarkup(<Content />), /<span class="line"><span><\/span><\/span>/);
  const css = readFileSync(new URL("../app/global.css", import.meta.url), "utf8");
  assert.match(
    css,
    /\.shiki:not\(\.not-fumadocs-codeblock \*\) \.line:has\(> span:only-child:empty\)\s*\{\s*height: 1lh;/,
  );
});

test("answer colors set the variables fumadocs code blocks color spans with", () => {
  const read = (path: string) => readFileSync(new URL(path, import.meta.url), "utf8");
  const fumadocs = read("../../node_modules/fumadocs-ui/css/lib/shiki.css");
  assert.match(fumadocs, /code span \{\s*color: var\(--shiki-light\);/);
  assert.match(fumadocs, /code span \{\s*color: var\(--shiki-dark\);/);
  const global = read("../app/global.css");
  for (const color of ["address", "header", "kind", "place", "error"]) {
    const rule = global.match(new RegExp(`\\.answer-text \\.answer-${color} \\{([^}]*)\\}`))?.[1];
    assert.ok(rule, color);
    assert.match(rule, new RegExp(`--shiki-light: var\\(--answer-${color}\\);`));
    assert.match(rule, new RegExp(`--shiki-dark: var\\(--answer-${color}\\);`));
  }
});
