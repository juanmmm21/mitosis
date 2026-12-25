# Imagen para proyectos de Rust: `guest/image/build.sh --context guest/rust --size 8G --output images/rust.ext4`.
FROM rust:1.95-slim-trixie@sha256:e14e87345b4d5964ddcc3491d27ee046a0f23820f340c3c1e24da6880141f7c0 AS rust
# Sin rustup: sus ejecutables dependen de variables que una imagen de Docker no lleva a la máquina.
RUN mv "$(rustc --print sysroot)" /toolchain && rm -rf /toolchain/share

FROM debian:trixie-slim@sha256:faa19aad47c2bab02ff384beff2e98af8a452d6a089015a639b502e123d48979
RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates gcc git libc6-dev procps \
 && rm -rf /var/lib/apt/lists/* /var/cache/apt/* /var/log/apt /var/log/dpkg.log
COPY --from=rust /toolchain /usr/local
