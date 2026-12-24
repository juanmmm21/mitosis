# Solo las herramientas de compilación: el código y el resultado se montan desde fuera.
FROM debian:trixie-slim
RUN apt-get update \
 && apt-get install -y --no-install-recommends \
      bc bison flex gcc libc6-dev libelf-dev make perl python3 xz-utils \
 && rm -rf /var/lib/apt/lists/*
