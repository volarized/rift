import assert from "node:assert/strict";
import { test } from "node:test";
import { renderToStaticMarkup } from "react-dom/server";
import { ReadExample } from "../src/components/read-example";
import { checkExampleError } from "./check-examples";

const undeclaredError =
  'ReadExample "malformed-symbol": the recorded answer is an error (invalid_request),\n' +
  'and the page does not declare it. Add error="invalid_request".';

test("an undeclared error stops page rendering with the docs build text", () => {
  assert.throws(() => renderToStaticMarkup(<ReadExample name="malformed-symbol" />), {
    message: undeclaredError,
  });
});

test("the page renders an error declared by the test", () => {
  const html = renderToStaticMarkup(
    <ReadExample name="malformed-symbol" error="invalid_request" />,
  );
  assert.ok(html.includes("invalid request"), html);
});

test("a page declaration must match the test declaration", () => {
  assert.throws(
    () => renderToStaticMarkup(<ReadExample name="malformed-symbol" error="resource_not_found" />),
    {
      message:
        'ReadExample "malformed-symbol": the recorded answer is an error (invalid_request),\n' +
        'and the page declares error="resource_not_found". Use error="invalid_request".',
    },
  );
  assert.throws(
    () => renderToStaticMarkup(<ReadExample name="select-symbols" error="invalid_request" />),
    {
      message:
        'ReadExample "select-symbols": the page declares error="invalid_request",\n' +
        'but the test does not declare an error. Remove error="invalid_request".',
    },
  );
});

test("only caller errors can be declared", () => {
  for (const error of ["invalid_request", "resource_not_found", "limit_exceeded"] as const) {
    checkExampleError(
      "example",
      { text: `error - ${error.replaceAll("_", " ")}\nmessage\n`, json: { isError: true } },
      error,
    );
  }
  assert.throws(
    () =>
      checkExampleError(
        "example",
        { text: "error - temporarily unavailable\nmessage\n", json: { isError: true } },
        "temporarily_unavailable",
      ),
    /temporarily_unavailable cannot be declared as an expected error\./,
  );
});

test("an error answer requires its code on the first line", () => {
  for (const text of ["", "invalid request", "message\nerror - invalid request\n"]) {
    assert.throws(
      () => checkExampleError("example", { text, json: { isError: true } }, "invalid_request"),
      /the recorded answer has no error code/,
    );
  }
});

test("successful and empty answers render without an error declaration", () => {
  for (const name of ["select-symbols", "missing-symbol"] as const) {
    assert.ok(renderToStaticMarkup(<ReadExample name={name} />).includes("response"));
  }
});
