/**
 * Stops the docs tests, and the static build that runs them, when the captured example
 * answers are missing. Git ignores them, so a new checkout has none.
 */

import { existsSync } from "node:fs";
import { exit } from "node:process";

const examples = new URL("../src/components/workspace-examples.generated.json", import.meta.url);

if (!existsSync(examples)) {
  console.error(
    "src/components/workspace-examples.generated.json is missing. Run `bun run artifacts`.",
  );
  exit(1);
}
