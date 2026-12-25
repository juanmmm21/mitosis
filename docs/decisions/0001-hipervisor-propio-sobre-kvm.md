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

## Varias vCPU

`mitosis run --cpus N`, de 1 a 16, que es lo que admite el kernel invitado. Por defecto, una.

- **Arrancan como en un PC**: solo corre la primera, y las demás esperan a que Linux las encienda. De eso se ocupa KVM.
  La tabla MP las anuncia todas.
- **El invitado ve un procesador con N núcleos de un hilo**, que comparten la caché de tercer nivel. Se le dice por
  la hoja 0xb de CPUID, que entienden Intel y AMD. Las hojas con la topología del anfitrión se quitan o se reescriben.
- **Todas acaban a la vez.** La que apaga la máquina o falla, sea cual sea, para a las demás. También parar desde
  fuera les llega a todas: con avisar solo a la primera, otra podría tenerla ocupada y no dejarla salir.
- **Cada dispositivo tiene su cerrojo.** El disco lo atiende la vCPU que avisa, y solo lo que hubiera pedido hasta
  entonces: lo posterior trae su propio aviso. Si no, una vCPU podría quedarse sirviendo a las demás sin fin.
- **Las interrupciones se lanzan de una en una.** Si un hilo sube una línea que otro aún no ha bajado, no hay flanco y
  el aviso se pierde. Alargando a propósito ese instante, la máquina se colgaba; con el turno puesto, no.

**Sin cubrir**: una máquina con más de una no se puede congelar todavía; se niega. Y solo está probado en AMD.

En el PC de desarrollo (8 núcleos, 16 hilos), el arranque sin disco pasa de 33 ms con una vCPU a 35 con cuatro y 48 con
dieciséis (una o dos medidas de cada). Compilar este repositorio con sus pruebas, sin las descargas, 2 GiB de RAM:

- Una vCPU: 84 s, dos veces.
- Dos: 48 s.
- Cuatro: 28 y 30 s.
- Ocho: 15 s.

Cada vCPU de más gasta unos 270 KiB del equipo. Con una, `scripts/bench.sh` da lo mismo que antes del cambio (dos
tandas antes y dos después, intercaladas).

## Fuera de alcance

Windows o macOS como invitado, GPU, migración entre equipos y aislar a usuarios que no se fían
entre sí. Los clones comparten memoria física, así que pueden existir canales laterales entre ellos.

## Consecuencias

- Más trabajo y fallos difíciles de ver (una vCPU mal iniciada no dice nada). Por eso la consola
  serie y el volcado de registros van en la primera fase, antes que cualquier dispositivo.
- `qemu-system-x86_64` sirve como referencia: si el mismo kernel arranca allí y aquí no, el fallo
  es nuestro.
