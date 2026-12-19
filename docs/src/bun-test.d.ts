/** The part of Bun's test module the docs tests use; `node:test` has no module mocks under Bun. */
declare module "bun:test" {
  export { test } from "node:test";
  export const mock: {
    module(specifier: string, factory: () => Record<string, unknown>): void;
  };
}
