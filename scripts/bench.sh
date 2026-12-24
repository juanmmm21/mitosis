#!/usr/bin/env bash
# Mide arranque, clonado y memoria por clon. Acepta --boots, --clones y --together.
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/.."
source scripts/guest-env.sh
bench=(cargo bench --quiet --locked --package mitosis --bench machines)
"${bench[@]}" --no-run

# Un cgroup propio, para que en la memoria no se cuele nadie más. El tope protege al resto del equipo, y
# sin swap no hay memoria que se escape de la cuenta.
echo "$(sed -n 's/^model name\s*: //p;T;q' /proc/cpuinfo), Linux $(uname -r), load $(cut -d' ' -f1-3 /proc/loadavg)"
exec systemd-run --user --scope --quiet -p MemoryMax=4G -p MemorySwapMax=0 "${bench[@]}" -- "$@"
