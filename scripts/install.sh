#!/usr/bin/env bash
# Instala mitosis para el usuario, sin root, aparte de la carpeta donde se compila: un cambio a medias aquí no
# afecta a quien lo esté usando. Se puede repetir para actualizarlo.
#   install.sh [imagen.ext4]    por defecto, la imagen con Rust
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/.."
image="${1:-images/rust.ext4}"
bin="$HOME/.local/bin"
data="${XDG_DATA_HOME:-$HOME/.local/share}/mitosis"
config="${XDG_CONFIG_HOME:-$HOME/.config}/mitosis"

source scripts/guest-env.sh
if [[ $# -eq 0 && ! -f "$image" ]]; then
    guest/image/build.sh --context guest/rust --size 8G --output "$image"
fi
cargo build --quiet --release --locked --package mitosis

# Se cambia de una vez: una máquina en marcha sigue con el fichero que ya tenía abierto.
place() {
    cp --sparse=always --preserve=mode "$1" "$2.new"
    mv "$2.new" "$2"
}
mkdir -p "$bin" "$data" "$config"
place "$MITOSIS_KERNEL" "$data/vmlinux"
place "$MITOSIS_INIT" "$data/mt-agent"
place "$image" "$data/disk.ext4"
place target/release/mitosis "$bin/mitosis"
cat > "$config/env" <<EOF
MITOSIS_KERNEL=$data/vmlinux
MITOSIS_INIT=$data/mt-agent
MITOSIS_DISK=$data/disk.ext4
EOF

set -a
source "$config/env"
"$bin/mitosis" run --timeout 30 -- true
echo "installed $("$bin/mitosis" --version); its files are listed in $config/env"
