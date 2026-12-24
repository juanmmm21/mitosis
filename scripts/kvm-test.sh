#!/usr/bin/env bash
# Pruebas con máquinas de verdad: prepara el kernel, la imagen y el init, y lanza las marcadas con #[ignore].
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/.."
[[ -r /dev/kvm && -w /dev/kvm ]] || { echo "no access to /dev/kvm" >&2; exit 1; }
[[ -f images/vmlinux ]] || guest/kernel/build.sh
[[ -f images/base.ext4 ]] || guest/image/build.sh
target=x86_64-unknown-linux-musl
cargo build --quiet --release --locked --package mt-agent --target "$target"
MITOSIS_KERNEL="$PWD/images/vmlinux" MITOSIS_INIT="$PWD/target/$target/release/mt-agent" \
MITOSIS_DISK="$PWD/images/base.ext4" \
  cargo test --workspace --locked "$@" -- --ignored
