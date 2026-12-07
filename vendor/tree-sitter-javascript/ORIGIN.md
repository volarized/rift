# JavaScript grammar in Rift

This crate is based on tree-sitter-javascript 0.25.0 at commit `44c892e0be055ac465d5eeddae6d3e194424e7de`. The local grammar reads every identifier name as a module export name, reserved words included, as in `export { a as catch }`, `export { catch } from`, `export * as typeof from` and `import { catch as c } from`. The rule `_module_export_name` reads its identifier with the `properties` reserved word set, the set property names already use. `default` keeps its own token. Cargo builds the checked-in C sources under the upstream MIT license. [Upstream source](https://github.com/tree-sitter/tree-sitter-javascript/tree/44c892e0be055ac465d5eeddae6d3e194424e7de) [Module export names](https://tc39.es/ecma262/#prod-ModuleExportName)

## Regenerate the parser

Run the following from this directory with Node.js and Tree-sitter CLI 0.27.0. [Tree-sitter CLI 0.27.0](https://github.com/tree-sitter/tree-sitter/releases/tag/v0.27.0)

```sh
tree-sitter generate --abi 15
```

Run `just generate` from the Rift workspace to update its analyzer manifest.
