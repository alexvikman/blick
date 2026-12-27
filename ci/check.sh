#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT_DIR"

CARGO_FEATURES=()
if [[ "$(uname -s)" == "Darwin" ]] && ! xcrun -sdk macosx metal -v >/dev/null 2>&1; then
    echo "==> Metal Toolchain CLI not available; enabling blick-app/runtime-shaders"
    CARGO_FEATURES=(--features "blick-app/runtime-shaders")
fi

echo "==> Running cargo clippy..."
cargo clippy --locked --workspace --all-targets ${CARGO_FEATURES[@]+"${CARGO_FEATURES[@]}"} -- -D warnings

echo "==> Running cargo test..."
cargo test --locked --workspace ${CARGO_FEATURES[@]+"${CARGO_FEATURES[@]}"} --no-fail-fast

if command -v shellcheck >/dev/null 2>&1; then
    echo "==> Running shellcheck..."
    shellcheck ci/*.sh ci/docker-probe/*.sh scripts/*.sh
fi

echo "==> All checks passed!"
