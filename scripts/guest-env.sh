# Se carga con `source` desde la raíz del repo: comprueba KVM, prepara el kernel, la imagen y el init, y
# deja sus rutas en el entorno.
[[ -r /dev/kvm && -w /dev/kvm ]] || { echo "no access to /dev/kvm" >&2; exit 1; }
[[ -f images/vmlinux ]] || guest/kernel/build.sh
[[ -f images/base.ext4 ]] || guest/image/build.sh
target=x86_64-unknown-linux-musl
cargo build --quiet --release --locked --package mt-agent --target "$target"
export MITOSIS_KERNEL="$PWD/images/vmlinux"
export MITOSIS_INIT="$PWD/target/$target/release/mt-agent"
export MITOSIS_DISK="$PWD/images/base.ext4"
