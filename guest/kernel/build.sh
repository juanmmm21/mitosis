#!/usr/bin/env bash
# Compila el kernel invitado en un contenedor y deja images/vmlinux.
set -euo pipefail

VERSION=6.18.71
SHA256=d11c81147c62c5e79497a5b21c53e157cc76ffca768b677f52d8433664896536

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
images="$(cd "$here/../.." && pwd)/images"
work="$images/build"
tarball="$work/linux-$VERSION.tar.xz"
jobs="${JOBS:-$(( $(nproc) / 2 ))}"

mkdir -p "$work"
if [[ ! -f "$tarball" ]]; then
  curl -fsSL --retry 3 -o "$tarball.part" "https://cdn.kernel.org/pub/linux/kernel/v6.x/linux-$VERSION.tar.xz"
  mv "$tarball.part" "$tarball"
fi
echo "$SHA256  $tarball" | sha256sum --check --quiet

docker build -q -t mitosis-kernel-build "$here" >/dev/null

docker run --rm --network none --user "$(id -u):$(id -g)" \
  -v "$work:/work" -v "$here/config.fragment:/config.fragment:ro" \
  -e VERSION="$VERSION" -e JOBS="$jobs" \
  -e KBUILD_BUILD_TIMESTAMP="2026-01-01" -e KBUILD_BUILD_USER=mitosis -e KBUILD_BUILD_HOST=mitosis \
  mitosis-kernel-build bash -euo pipefail -c '
    cd /work
    [[ -d "linux-$VERSION" ]] || { mkdir tmp.$$; tar -xf "linux-$VERSION.tar.xz" -C tmp.$$; mv tmp.$$/* .; rmdir tmp.$$; }
    cd "linux-$VERSION"
    make -s allnoconfig KCONFIG_ALLCONFIG=/config.fragment
    # Kconfig descarta sin avisar lo que no cumple sus dependencias.
    missing=0
    while read -r line; do
      grep -qxF "$line" .config || { echo "option not applied: $line" >&2; missing=1; }
    done < <(grep "^CONFIG_" /config.fragment)
    [[ $missing == 0 ]]
    make -s -j"$JOBS" vmlinux
    strip -o /work/vmlinux vmlinux
  '
mv "$work/vmlinux" "$images/vmlinux"
echo "images/vmlinux ready ($(stat -c %s "$images/vmlinux") bytes, linux $VERSION)"
