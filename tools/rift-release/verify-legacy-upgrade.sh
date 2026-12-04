#!/usr/bin/env bash
set -euo pipefail

tag="${1:?expected a release tag}"
archive="${2:?expected a candidate release archive}"
previous=rift-v0.0.83-x86_64-unknown-linux-gnu
legacy_dir="$(mktemp -d "${RUNNER_TEMP:?expected the runner temporary directory}/rift-upgrade.XXXXXX")"

gh release download v0.0.83 --repo volarized/rift --pattern "$previous.tar.gz" --dir "$legacy_dir"
(
  cd "$legacy_dir"
  printf '%s  %s.tar.gz\n' afd981d3c374eb43cb4b4ee6e98fc200704a7a20347a859a9dc3ba5a90da65a8 "$previous" | sha256sum --check
  tar -xzf "$previous.tar.gz" "$previous/rift"
)

uv run --locked --project tools/rift-release rift-release verify-upgrade \
  --tag "$tag" --previous-binary "$legacy_dir/$previous/rift" --archive "$archive"
