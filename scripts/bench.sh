#!/usr/bin/env bash
# Mide arranque, clonado y memoria por clon. Acepta --boots, --clones y --together.
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/.."
source scripts/guest-env.sh
bench=(cargo bench --quiet --locked --package mitosis --bench machines)
"${bench[@]}" --no-run

echo "$(sed -n 's/^model name\s*: //p;T;q' /proc/cpuinfo), Linux $(uname -r), load $(cut -d' ' -f1-3 /proc/loadavg)"
exec "${bench[@]}" -- "$@"
