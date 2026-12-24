#!/usr/bin/env bash
# Pruebas con máquinas de verdad: lanza las marcadas con #[ignore].
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/.."
source scripts/guest-env.sh
cargo test --workspace --locked "$@" -- --ignored
