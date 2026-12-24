set dotenv-load := false

# One dev-profile debug setting for manual recipes and the pre-commit hook, so both reuse the
# same build artifacts. A value set in the shell wins; CI keeps Cargo's own default.
export CARGO_PROFILE_DEV_DEBUG := env("CARGO_PROFILE_DEV_DEBUG", if env("CI", "") == "" { "0" } else { "2" })

rift_dev := "uv run --locked --project dev rift-dev"

# Rust formatting, then ruff on the development tooling. Ruff runs from `dev/`, the
# project root its import sorting reads.
format:
    {{ rift_dev }} fmt --all --check
    cd dev && uv run --locked ruff format --check .
    cd dev && uv run --locked ruff check .

generate:
    {{ rift_dev }} generate

generate-check:
    {{ rift_dev }} generate --check
    {{ rift_dev }} dashes docs/public docs/src/components/workspace-examples.generated.json

check:
    cargo metadata --locked --format-version 1 > /dev/null
    {{ rift_dev }} check --workspace --all-targets --all-features --locked
    {{ rift_dev }} rust-architecture

dashes *args:
    {{ rift_dev }} dashes {{ args }}

# The MCP specification's own conformance runner, at revision 2026-07-28, over a
# throwaway workspace one foreground server serves.
# `tools/mcp-conformance/expected-failures.yml` names the checks the served
# surface fails today, each with its reason; anything else fails the gate.
conformance *args:
    {{ rift_dev }} conformance {{ args }}

# `rift-analysis` also builds without its default `collector` feature, which the
# all-features run never compiles.
clippy:
    {{ rift_dev }} clippy --workspace --all-targets --all-features -- -D warnings
    {{ rift_dev }} clippy -p rift-analysis --no-default-features --lib --locked -- -D warnings

docs:
    {{ rift_dev }} docs --workspace --all-features --no-deps

# Stable Rust exposes doctests through rustdoc; nextest runs the other Rust tests.
doctest:
    {{ rift_dev }} test doctest

audit:
    cargo audit
    cargo deny check

# `bun audit` in every bun package with a tracked lockfile; a high or critical advisory fails.
bun-audit:
    for dir in $(git ls-files '*bun.lock' | xargs -n 1 dirname); do (cd "$dir" && bun audit --audit-level=high) || exit 1; done

# Trivy over the staged tree with `trivy.yaml`: vulnerabilities, secrets and misconfiguration.
trivy: trivy-index

# Trivy's secret scan of the staged tree alone; it needs no vulnerability database.
trivy-secrets: (trivy-index "--scanners secret")

# Trivy over a copy of the index, so ignored and unstaged files stay out of the scan. Trivy
# skips any directory named `dev`, so the development tooling is scanned on its own.
[private]
trivy-index *args:
    #!/usr/bin/env bash
    set -euo pipefail
    if ! command -v trivy > /dev/null; then
        echo 'Trivy is missing: run `brew install trivy`, or see https://trivy.dev/docs/latest/getting-started/installation/' >&2
        exit 1
    fi
    tree=$(mktemp -d)
    trap 'rm -rf "$tree"' EXIT
    git checkout-index -a --prefix="$tree/"
    trivy fs --config trivy.yaml {{ args }} "$tree"
    trivy fs --config trivy.yaml {{ args }} "$tree/dev"

clean:
    {{ rift_dev }} clean

test *args:
    {{ rift_dev }} test unit {{ args }}

semantic-collector-test:
    python3 tools/semantic-collectors/test.py

live-test:
    {{ rift_dev }} test live

release-test:
    uv run --locked --project tools/rift-release pytest tools/rift-release/tests/test_release.py

installer-test:
    uv run --locked --project tools/rift-release pytest tools/rift-release/tests/test_installers.py

corpus-sync *args:
    {{ rift_dev }} corpus sync {{ args }}

# The archive carries the three corpus suites and the rift-server unit binary
# for retained material accounting.
integration-archive:
    {{ rift_dev }} test archive -p rift -p rift-server --all-features --locked --cargo-profile corpus --profile corpus --archive-file target/integration.tar.zst --lib --test corpus_bun --test corpus_fastapi --test corpus_nextjs -E 'binary(/^corpus_/) or package(=rift-server)'

corpus-test *args:
    {{ rift_dev }} test corpus {{ args }}

artifact-test *args:
    {{ rift_dev }} artifact {{ args }}

agent-test *args:
    {{ rift_dev }} agent {{ args }}

coldstart-test *args:
    {{ rift_dev }} coldstart {{ args }}

integration-test:
    {{ rift_dev }} integration-test

quick-gate: format dashes generate-check check clippy

rust-gate: quick-gate docs doctest audit test release-test installer-test

# Sign and push a tag for the commit `origin/main` names. Every tag requires a
# successful `release-cache` run on that exact commit. The tag starts
# `rift-release` and `rift-release-docs`.
release tag:
    {{ rift_dev }} release {{ tag }}

# Run the native release builds for the current commit on `main` before tagging.
release-cache:
    {{ rift_dev }} release-cache

# Publish the docs from main.
release-docs:
    gh workflow run rift-release-docs.yml --ref main

# Run the corpus load suites and the extra native targets on this branch.
# GitHub runs the branch as pushed.
load-test-ci:
    gh workflow run load-test.yml --ref "$(git branch --show-current)"
