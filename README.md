# Rift

[![Rift - Codebase intelligence layer for agents and humans](docs/public/og.png)](https://volar.sh/rift/)

Rift is a codebase intelligence layer for agents and humans.

📖 [Read the documentation](https://volar.sh/rift/docs/)

## Install

Linux and macOS:

```sh
curl --proto '=https' --tlsv1.2 -fsSL https://volar.sh/rift/install.sh | bash
```

Pass `--version` after `bash -s --` to install an exact release:

```sh
curl --proto '=https' --tlsv1.2 -fsSL https://volar.sh/rift/install.sh | bash -s -- --version v0.0.2
```

Windows PowerShell:

```powershell
irm https://volar.sh/rift/install.ps1 | iex
```

Invoke the downloaded script block with `-Version` to install an exact release:

```powershell
& ([scriptblock]::Create((irm https://volar.sh/rift/install.ps1))) -Version v0.0.2
```

The installers select the native x86-64 or Arm64 archive, verify the release checksum, and
install under the current user account. Without a version argument or `RIFT_VERSION`, each
installer resolves the latest release.

## MCP

Run `rift mcp` from a codebase. Rift exposes structured reads through `search`, `symbols`, `sources`, `edges`, `flows`, and `change` over stdio MCP.
`resources/read` also reads a source address. Later reads include filesystem changes made by a formatter or another
process.

This repository's `.mcp.json` runs the local build through Cargo. An installed client configuration
uses `rift` as command and `["mcp"]` as arguments.

## Claude Code

Run these from a codebase:

```sh
rift configure skill --agent claude
rift configure mcp --agent claude
```

`rift configure skill` writes a skill at `.claude/skills/rift/` teaching the agent to reach for
Rift's tools. The skill is generated from the served tool surface, so its tool names track whatever
this build serves. Rerun it after an upgrade. `rift configure mcp` creates or updates the `rift`
server entry in the workspace's `.mcp.json` and keeps every other server. The Claude Code plugin
ships both in one install, as [Usage](https://volar.sh/rift/docs/agentic-usage) describes.

`--agent` also takes `codex`, `zed`, `copilot`, `omnigent`, and `opencode`, comma-separated. Without `--agent`, the skill
lands in `.agents/skills/rift/` and the entry in `.mcp.json`; `--path` names another skills folder
or configuration file.

## Update

```sh
rift update
```

The command downloads the latest checksummed native release, validates its version, and
atomically replaces the current executable.

## Protocol development

The protocol models are Rust types in `crates/rift-protocol/src`, and the MCP server in
`crates/rift-mcp` serves tools built from them. The docs build runs `cargo xtask docs` to export
the served tool surface to `docs/public/mcp.json`. Tool names, descriptions, and JSON Schemas
come from the router the server runs. Generate the docs data and verify the generated files
distributed with the checkout:

```sh
cargo xtask docs
just generate-check
```

## Rust development

Rust uses the toolchain pinned by `rust-toolchain.toml`. Install `uv`, `just`, `cargo-audit`,
`cargo-deny`, `cargo-llvm-cov`, `cargo-nextest`, `oas3-gen 0.28.0`, `bun`, and Trivy
(`brew install trivy`), then run checks from the repository root.
Python developer tooling lives in the locked `rift-dev` package under `dev/`:

| Command | Check |
| --- | --- |
| `just format` | Rust formatting |
| `just generate-check` | Generated protocol drift |
| `just check` | Lock freshness, crate edges, binary ownership, and tracing backend ownership |
| `just clippy` | Strict Clippy policy |
| `just docs` | Warning-free Rust documentation |
| `just audit` | Advisory, license, ban, and source policy |
| `just bun-audit` | High and critical advisories in every bun package |
| `just test` | Unit tests without corpus checkouts |
| `just doctest` | Rust documentation examples |
| `just release-test` | Release archive contract |
| `just release-cache` | Dispatch the `release-cache` workflow on `main`, before `just release` |
| `just installer-test` | Offline installer contract |
| `just rust-gate` | Local formatting, static checks, and unit tests |
| `just corpus-sync [name]` | Fetch the pinned Bun, Next.js, and FastAPI trees |
| `just corpus-test <name>` | Corpus suite for `bun`, `nextjs`, or `fastapi` |
| `just artifact-test` | Build and serve the native release binary |
| `just agent-test` | Validate MCP tool and resource responses |
| `just live-test` | Live language-engine suites |
| `just integration-archive` | Build the instrumented corpus test archive |
| `just integration-test` | Live language engines, models, corpus repositories, and served binary checks |
| `just load-test-ci` | Dispatch the `load-test` workflow for this branch |

On pull requests and pushes to `main`, unit tests run on x86-64 Linux, Apple Silicon macOS, and
x86-64 Windows in seven test groups each, Windows without the nine server and proxy tests issue
#388 tracks; the live language-engine suites run on Linux and macOS, and the artifact and agent
checks on Linux. The corpus suites, and the unit suite
on the other three release targets in the same groups, run when `just load-test-ci` dispatches the
`load-test` workflow. Each test job builds once and runs every check that can share that build, and CI
keeps compiled crates in an R2 build cache.
See [Testing](docs/content/docs/developer/testing.mdx) for prerequisites and commands.

Run the developer package directly with:

```sh
uv run --locked --project dev rift-dev --help
```

Install the repository hook after syncing the development environment:

```sh
uv sync --locked --project dev --group dev
git config --local core.hooksPath .githooks
```

The hook runs `just quick-gate` and the Trivy secret scan of the staged files on every commit.
A commit that changes a Cargo manifest, `Cargo.lock` or `deny.toml` also runs `just audit`. One
that changes a `package.json` or `bun.lock` runs `just bun-audit`, and one that changes any
lockfile or package manifest runs the full Trivy scan.
[Testing](docs/content/docs/developer/testing.mdx) covers these checks and the full
`just rust-gate`.

## Rift releases

Pushing a `vX.Y.Z` tag on a commit from `main` starts the release pipeline. The tag version
must match the workspace version. The pipeline builds native binaries, packages checksummed
archives, and publishes the release.

Each release contains archives with GitHub artifact attestations for Linux, macOS, and Windows
on x86-64 and Arm64. Unix archives contain `rift`, and Windows archives contain `rift.exe`.
The pipeline also deploys documentation and installers to `volar.sh/rift`.
