# ADR 0001: hipervisor propio sobre KVM, sin root y sin rust-vmm

Fecha: 2026-12-24 · Estado: aceptado

## Contexto

Queremos arrancar un Linux en milisegundos y clonarlo en marcha. Firecracker y Cloud Hypervisor ya
hacen buena parte; el valor de este proyecto está en construirlo entero y entenderlo, no en
envolver uno de ellos. A la vez, tiene que servir de jaula en un PC de escritorio normal.

## Decisión

- **KVM pone la CPU virtual y la memoria; todo lo demás es nuestro**: carga del kernel, bucle de
  vCPU, dispositivos, instantáneas y clonado.
- **Sin crates de rust-vmm** (`kvm-ioctls`, `vm-memory`, `virtio-queue`, `linux-loader`...). Sí se
  usa `libc` y crates generales (errores, CLI, serialización). Las estructuras de KVM se declaran a
  mano con `repr(C)` y tests de tamaño y desplazamiento contra las cabeceras del sistema.
- **x86_64 y anfitrión Linux.** Se desarrolla y se mide en AMD (SVM); Intel debería funcionar, pero
  no se da por bueno sin probarlo. LAPIC, IOAPIC, PIT y reloj son los del kernel (`irqchip` de KVM).
- **Arranque directo de un `vmlinux`** por el protocolo de 64 bits de Linux: sin BIOS, sin cargador,
  sin PCI y sin ACPI. Los dispositivos virtio-mmio se anuncian en la línea de órdenes del kernel.
- **Los controladores de interrupciones se anuncian con una tabla MP**, y Linux usa el IOAPIC y el
  temporizador del LAPIC. Sin ella se quedaba con el PIC, y por ahí KVM (visto en Linux 7.0, AMD) a
  veces deja de entregar: cuando al anfitrión le falta CPU, la interrupción queda pendiente, KVM da
  la vCPU por despierta y el invitado gira para siempre. Escribir los registros de la vCPU lo
  desatasca; interrumpirla sin más, no.
- **Kernel invitado propio**: última LTS, con configuración mínima y sin módulos, compilado por un
  script con la versión y el SHA-256 fijados.
- **Sin mitigaciones de CPU en el kernel invitado.** Ahí protegerían al kernel de dentro de sus propios programas, y
  la máquina entera es de un solo agente, que ya es administrador. Al anfitrión y a los demás clones los protegen las
  del kernel del anfitrión, que tienen que estar puestas: mitosis no las comprueba.
- **Una máquina, un proceso; un hilo por vCPU.** Código síncrono, sin `tokio`: el camino caliente
  son `ioctl` y colas en memoria.
- **Nada necesita root.** Basta con permiso sobre `/dev/kvm`.
- **`unsafe` solo en `mt-kvm`** (ioctl, `mmap` y acceso a memoria del invitado), tras una interfaz
  segura. En los demás crates, `forbid`. Ahí viven también, sin ser de KVM, la jaula del proceso de cada
  máquina (ADR 0003), su creación dentro de un cgroup (ADR 0004), la búsqueda de nombres del supervisor y la
  única llamada insegura del agente del invitado, resembrar el generador aleatorio: así el `unsafe` sigue en
  un sitio.

## Fuera de alcance

Windows o macOS como invitado, GPU, migración entre equipos y aislar a usuarios que no se fían
entre sí. Los clones comparten memoria física, así que pueden existir canales laterales entre ellos.

## Consecuencias

- Más trabajo y fallos difíciles de ver (una vCPU mal iniciada no dice nada). Por eso la consola
  serie y el volcado de registros van en la primera fase, antes que cualquier dispositivo.
- `qemu-system-x86_64` sirve como referencia: si el mismo kernel arranca allí y aquí no, el fallo
  es nuestro.
