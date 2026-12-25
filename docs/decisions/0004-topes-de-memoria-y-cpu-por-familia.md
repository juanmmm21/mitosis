# ADR 0004: topes de memoria y CPU por familia, con un grupo de systemd

Fecha: 2026-12-24 · Estado: aceptado

## Contexto

Clonar casi no cuesta; lo que gasta es lo que escribe cada clon (ADR 0002). Sin topes, unos cuantos agentes
compilando dejan sin memoria al escritorio, y la jaula (ADR 0003) no lo impide.

## Decisión

- **Una familia es un supervisor con todas sus máquinas**, plantillas incluidas. Tiene un tope de memoria,
  sin swap, y otro de CPU.
- **El grupo lo crea systemd** (`systemd-run --user --scope`): es quien manda en los cgroups del usuario y
  no pide root. Dentro queda un `cat` que lo mantiene vivo y que acaba cuando se cierra su entrada, aunque
  el supervisor muera sin despedirse.
- **Sin systemd de usuario no se sigue sin topes: falla.** Hay que pedirlo (`--no-limits`, o `None` en la
  biblioteca). También se comprueba que systemd haya puesto los topes, porque si no puede se calla.
- **Cada máquina va en su propio cgroup dentro del de la familia, con su tope**: si se pasa, el kernel la
  mata solo a ella y el supervisor lo sabe con certeza (`Error::OutOfMemory`).
- **Un clon nace si lo prometido cabe.** A cada uno se le guarda desde el principio todo lo que puede
  escribir (`Limits::room`). Se niega (`Error::NoRoom`) si lo ya gastado más lo prometido a todos pasa del
  tope de la familia, o si lo prometido pasa de la memoria disponible en el equipo.
- **Congelar un clon también pide sitio**, porque copia su memoria. Si no lo hay, el clon se pierde; es
  preferible a que caiga otro.

## Cómo se cuenta

- **Un clon**: `room`, más 8 MiB de su proceso, 8 de lo que tenga a medio escribir en disco y las tablas de páginas.
  Una máquina que arranca de cero, toda su RAM y lo mismo de más.
- **La plantilla crece una vez para todos** con lo que sus clones tocan donde no tenía nada. Se guarda el
  menor de dos números: sus huecos o lo que les queda por escribir a sus clones.
- **Lo gastado** es lo que el kernel cobra al grupo, sin la caché de ficheros, que se puede tirar.
- Cada familia solo conoce lo suyo: dos a la vez pueden prometer la misma memoria del equipo. Sus topes
  siguen valiendo.

## Lo que está a medio escribir en el disco

Lo que una máquina escribe en su capa es memoria del equipo hasta que llega al disco, se le cobra a ella y el kernel no
puede quitársela mientras tanto. Un Linux que compila llena además toda su RAM de caché. Juntas las dos cosas, el kernel
mataba por memoria máquinas que no se habían pasado: salió al preparar un proyecto grande, y una prueba que solo escribe
deprisa lo repetía cada vez. Dar más margen no lo arregla, porque lo pendiente crece con él (78 MiB
en un caso con 64 de más).

Por eso **cada 8 MiB escritos se espera a que lleguen al disco** (`fdatasync`), y esos 8 MiB se le guardan a cada máquina.
Es una llamada más permitida en la jaula, sobre ficheros que ya tiene abiertos. La máquina se para mientras espera, unos
milisegundos.

Dos tandas antes y dos después, intercaladas: compilar y probar en un clon, 1,8 s antes y de 1,8 a 1,9 después; clon
listo, 3,6 y 3,5 ms antes y 3,7 y 3,7 después; arrancar, igual.

## Cuántas vCPU en una carrera

`mitosis race` da cuatro a cada máquina (`--cpus`), o las que tenga el equipo si son menos: de cuatro a ocho ya se gana
poco. El tope de CPU de la familia no es la suma. Es el número de agentes, o el de vCPU de una máquina si es mayor, más
una: los agentes pasan casi todo el rato esperando al modelo y pocas veces compilan a la vez.

## Por qué no un solo grupo

Fue la primera versión, y a veces moría también un clon que no había hecho nada. Desde que el kernel mata a
quien se pasa hasta que recupera su memoria hay unos milisegundos (8 en un caso visto en su registro); si
otra máquina pide memoria en ese hueco, la mata también.

## Por qué el proceso nace dentro del grupo

Mover un proceso a otro cgroup obliga al kernel a esperar a todas las CPU: 8 ms de mediana. Un clon pasaba
de estar listo en 3,3 ms a 14,6. Con `clone3` y `CLONE_INTO_CGROUP` nace dentro en 0,2 ms. La biblioteca
estándar no lo ofrece, así que está en `mt-kvm` (ADR 0001).

A cambio, el proceso nace de una copia del supervisor, y con ella se llevaría un instante los mapas de
memoria de invitado que hubiera, que mientras tanto no se pueden sellar. Por eso no se heredan
(`MADV_DONTFORK`), y no nace ninguno entre que se crea un mapa y se marca.

Desde una sesión de ssh o un servicio del sistema no se puede poner nada en ese grupo. Ahí el proceso nace
fuera y se le pide a systemd que lo meta, que tarda unos milisegundos más.

## Medido

En el PC de desarrollo (Ryzen 7 7700X, Linux 7.0), 128 MiB por máquina, dos tandas sin topes y dos con
ellos, intercaladas:

- **Clon listo para trabajar**: 3,2 y 3,3 ms sin topes; 3,6 y 3,6 con ellos.
- **Arrancar, congelar, tirar un clon y la memoria de cada uno**: sin diferencia que se distinga del ruido.
- **`mitosis run -- true`**, que crea una familia para una sola máquina: 73 ms sin topes y 92 con ellos.

**Clones que compilan**, con `scripts/bench-project.sh`: este repositorio, 1,5 GiB de RAM y una vCPU por máquina,
Rust 1.95. Una tanda de cada; la memoria es el pico propio del clon, sin caché de disco.

- **Cambiar `mt-devices` y pasar sus pruebas**, dos clones a la vez: 2,0 s y unos 270 MiB cada uno, más 101 MiB de
  disco. Preparar la plantilla, 41 s; ocupa 1,2 GiB.
- **Cambiar `mt-kvm`, que obliga a recompilar casi todo el workspace**, un clon: 4,6 s, 1.055 MiB y 597 de disco.
  Preparar, 99 s; la plantilla ocupa 1,5 GiB.

**Con cuatro vCPU por máquina**, los mismos dos casos, una tanda de cada:

- **El primero**: preparar baja a 14 s (36 con una, medido el mismo rato), y cambiar y probar, a 1,2 s con unos 320 MiB por
  clon. Con ocho, 10 y 1,1 s.
- **El segundo**, solo compilar: preparar, 32 s; el cambio, 2,3 s, 1.101 MiB y 677 de disco.

Compilar con más vCPU gasta más memoria a la vez: con 1 GiB de `room`, el segundo caso moría.

Lo que decide cuánto gasta es cuánto se recompila. Un clon nunca necesita más que la RAM de su máquina y algo de
proceso, así que ese es el valor seguro de `room`.

## Consecuencias

- `room` hay que elegirlo para cada proyecto: quien se quede corto verá morir clones, y quien se pase tendrá menos
  a la vez.
- `mitosis boot` no tiene supervisor y va sin topes.
- Las capas de disco van a ficheros. En una carpeta que solo es memoria (`tmpfs`) cuentan como memoria del
  clon.
