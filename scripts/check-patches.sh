#!/usr/bin/env bash
# Pasa a los parches de `mitosis race` pruebas que los agentes no vieron, cada uno en un clon limpio. Los argumentos son
# los de `crates/mitosis/benches/patches.rs`; los del proyecto, los mismos que en la carrera:
#   scripts/check-patches.sh --repository "$HOME/project" --allow index.crates.io:443 --allow static.crates.io:443 \
#     --prepare "cargo test --no-run" --protect tests --test "$(cat unseen.sh)" "$PWD"/out/*.patch
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/.."
source scripts/guest-env.sh
export MITOSIS_DISK="${MITOSIS_PROJECT_DISK:-$PWD/images/rust.ext4}"
[[ -f "$MITOSIS_DISK" ]] || guest/image/build.sh --context guest/rust --size 8G --output "$MITOSIS_DISK"
exec cargo bench --quiet --locked --package mitosis --bench patches -- "$@"
