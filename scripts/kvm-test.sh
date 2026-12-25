#!/usr/bin/env bash
# Pruebas con máquinas de verdad: lanza las marcadas con #[ignore].
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/.."
source scripts/guest-env.sh
skipped=()
if ! command -v claude >/dev/null; then
    echo "Claude Code is not installed: skipping the test of its cage" >&2
    skipped=(--skip claude_code_)
fi
cargo test --workspace --locked "$@" -- --ignored "${skipped[@]}"
