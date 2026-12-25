export type ExpectedError = "invalid_request" | "resource_not_found" | "limit_exceeded";

/** Checks a page's error declaration against the checked recording. */
export function checkExampleError(
  name: string,
  example: { text: string; json: unknown },
  error?: string,
): void {
  const prefix = `ReadExample "${name}": `;
  const isError =
    typeof example.json === "object" &&
    example.json !== null &&
    "isError" in example.json &&
    example.json.isError === true;
  // Capture checks the test's expected code before recording the answer. The renderer
  // writes the wire code on the first line with underscores replaced by spaces.
  const recordedError = isError
    ? /^error - ([a-z]+(?: [a-z]+)*)\r?(?:\n|$)/.exec(example.text)?.[1].replaceAll(" ", "_")
    : undefined;

  if (isError && recordedError === undefined) {
    throw new Error(`${prefix}the recorded answer has no error code. Run \`just generate\`.`);
  }

  for (const code of [recordedError, error]) {
    if (
      code !== undefined &&
      code !== "invalid_request" &&
      code !== "resource_not_found" &&
      code !== "limit_exceeded"
    ) {
      throw new Error(`${prefix}${code} cannot be declared as an expected error.`);
    }
  }
  if (recordedError === error) return;
  if (recordedError === undefined) {
    throw new Error(
      `${prefix}the page declares error="${error}",\nbut the test does not declare an error. Remove error="${error}".`,
    );
  }
  if (error === undefined) {
    throw new Error(
      `${prefix}the recorded answer is an error (${recordedError}),\nand the page does not declare it. Add error="${recordedError}".`,
    );
  }
  throw new Error(
    `${prefix}the recorded answer is an error (${recordedError}),\nand the page declares error="${error}". Use error="${recordedError}".`,
  );
}
