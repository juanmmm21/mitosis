#!/usr/bin/env bash
# Busca fallos con entradas hostiles guiadas por cobertura, todos los objetivos a la vez:
#   fuzz.sh [segundos] [objetivos...]      lo que encuentre queda en fuzz/artifacts
#   fuzz.sh repeat <objetivo> <fichero>    repite una entrada
set -euo pipefail

root=$(realpath "$(dirname "${BASH_SOURCE[0]}")/..")
target=x86_64-unknown-linux-gnu
bin="$root/fuzz/target/$target/release"

# Las opciones de cobertura de LLVM que pone cargo-fuzz. Sin sanitizers no hace falta Rust nightly, y en los
# dispositivos no hay `unsafe` que vigilar. Con --target no afectan a lo que se ejecuta al compilar.
coverage=(
    -Cpasses=sancov-module
    -Cllvm-args=-sanitizer-coverage-level=4
    -Cllvm-args=-sanitizer-coverage-inline-8bit-counters
    -Cllvm-args=-sanitizer-coverage-pc-table
    -Cllvm-args=-sanitizer-coverage-trace-compares
)
RUSTFLAGS="${RUSTFLAGS:-} ${coverage[*]}" cargo build --quiet --release --locked \
    --manifest-path "$root/fuzz/Cargo.toml" --target-dir "$root/fuzz/target" --target "$target"

if [[ ${1:-} == repeat ]]; then
    exec "$bin/$2" "$3"
fi
seconds=${1:-60}
shift || true
targets=("$@")
[[ $# -gt 0 ]] || targets=(disk vsock network line agent template)

cd "$root/fuzz"
declare -A running
for name in "${targets[@]}"; do
    mkdir -p "corpus/$name" "artifacts/$name"
    "$bin/$name" "corpus/$name" -artifact_prefix="artifacts/$name/" -max_total_time="$seconds" \
        -max_len=4096 -len_control=20 -timeout=10 -rss_limit_mb=1024 -print_final_stats=1 \
        >"artifacts/$name.log" 2>&1 &
    running[$name]=$!
done
failed=0
for name in "${targets[@]}"; do
    if wait "${running[$name]}"; then
        runs=$(sed -n 's/^stat::number_of_executed_units: //p' "artifacts/$name.log")
        reached=$(grep -o 'cov: [0-9]*' "artifacts/$name.log" | tail -1)
        echo "$name: ok, $runs runs, $reached"
    else
        failed=1
        echo "$name: FAILED"
        tail -n 40 "artifacts/$name.log"
    fi
done
exit "$failed"
