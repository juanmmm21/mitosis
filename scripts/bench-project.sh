#!/usr/bin/env bash
# Mide lo que gasta un clon que compila: prepara un proyecto y lo cambia y prueba en varios clones a la vez.
# Sin argumentos, este mismo repositorio. Con otro hay que dar --repository, --prepare y --task.
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/.."
source scripts/guest-env.sh
export MITOSIS_DISK="${MITOSIS_PROJECT_DISK:-$PWD/images/rust.ext4}"
[[ -f "$MITOSIS_DISK" ]] || guest/image/build.sh --context guest/rust --size 8G --output "$MITOSIS_DISK"
bench=(cargo bench --quiet --locked --package mitosis --bench project)
"${bench[@]}" --no-run

echo "$(sed -n 's/^model name\s*: //p;T;q' /proc/cpuinfo), Linux $(uname -r), load $(cut -d' ' -f1-3 /proc/loadavg)"
# Los que se dan dos veces cuentan solo la última: así se puede cambiar uno suelto.
exec "${bench[@]}" -- --repository . --allow index.crates.io:443 --allow static.crates.io:443 \
  --prepare "cargo test --quiet --locked --package mt-devices --no-run" \
  --task "echo '// changed' >> crates/mt-devices/src/lib.rs
          cargo test --quiet --offline --package mt-devices" \
  "$@"
