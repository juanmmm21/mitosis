#!/usr/bin/env bash
# Convierte un Dockerfile en una imagen ext4 para /dev/vda. Sin root: mke2fs lee los dueños y permisos
# del .tar que saca Docker, así que no hay que montar nada ni desempaquetarlo.
#   guest/image/build.sh [--context CARPETA] [--size TAMAÑO] [--output FICHERO]
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
images="$(cd "$here/../.." && pwd)/images"
context="$here"
size=4G
output="$images/base.ext4"
while [[ $# -gt 0 ]]; do
  [[ $# -ge 2 ]] || { echo "$1 needs a value" >&2; exit 2; }
  case "$1" in
    --context) context="$2" ;;
    --size) size="$2" ;;
    --output) output="$2" ;;
    *) echo "unknown option: $1" >&2; exit 2 ;;
  esac
  shift 2
done

mkdir -p "$images"
work="$(mktemp -d "$images/rootfs.XXXXXX")"
trap 'rm -rf "$work"' EXIT

docker build -q -t mitosis-image-tools "$here/tools" >/dev/null
docker build -q --output "type=tar,dest=$work/rootfs.tar" "$context" >/dev/null

# Sin diario: el disco de una máquina no sobrevive a su proceso. Las tablas de inodos se dan por
# puestas a cero (el fichero es nuevo); si no, cada clon las escribiría en su capa.
# libarchive necesita una configuración regional UTF-8 para los nombres con tildes.
docker run --rm --network none --user "$(id -u):$(id -g)" -e LC_ALL=C.UTF-8 -v "$work:/work" mitosis-image-tools \
  mke2fs -q -t ext4 -b 4096 -m 0 -O ^has_journal -E assume_storage_prezeroed=1 \
  -L mitosis -d /work/rootfs.tar /work/disk.ext4 "$size"

mkdir -p "$(dirname "$output")"
# Se cambia de una vez: una máquina en marcha sigue con el fichero que ya tenía abierto.
mv "$work/disk.ext4" "$output"
echo "$output ready ($(du -h "$output" | cut -f1) used of $size)"
