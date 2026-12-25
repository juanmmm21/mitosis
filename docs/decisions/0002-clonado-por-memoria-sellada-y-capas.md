# ADR 0002: clonar es sellar la memoria y apilar capas de disco

Fecha: 2026-12-24 · Estado: aceptado

## Contexto

El clonado tiene que costar milisegundos y no multiplicar la memoria. Tres caminos:

1. **`fork(2)` del proceso de la máquina.** El kernel da copy-on-write gratis, pero los descriptores
   de KVM quedan atados al espacio de memoria original y solo sobrevive un hilo. Hay que rehacer la
   máquina en el hijo igualmente, y desde un proceso en un estado delicado.
2. **Volcar la memoria a un fichero** y que los clones la mapeen privada. Funciona, pero congelar
   cuesta copiar toda la RAM.
3. **Que la RAM viva desde el principio en un `memfd`** y congelar sea sellarlo.

## Decisión

El camino 3.

- La RAM de una máquina que arranca de cero es un `memfd` mapeado compartido.
- **Congelar**: parar las vCPU, vaciar las colas de los dispositivos, guardar el estado de CPU y
  dispositivos, destruir la máquina, soltar el mapa y sellar el `memfd` contra escritura. El resultado
  es una **plantilla** inmutable. El kernel rechaza el sello si queda un mapa escribible, así que un
  error nuestro no puede dejar una plantilla que cambie.
- **La máquina original no sobrevive**: quien quiera seguir con ella saca un clon.
- **Clonar**: proceso nuevo, `memfd` mapeado `MAP_PRIVATE | MAP_NORESERVE`, máquina KVM nueva y
  estado restaurado. Solo ocupa memoria lo que el clon escribe.
- **Clonar un clon**: su RAM es plantilla más páginas privadas, así que congelarlo sí copia: se
  escribe un `memfd` nuevo con todo lo usado; lo que nadie ha tocado se queda como hueco. Se empieza por esta versión simple; guardar solo diferencias
  queda para cuando las medidas lo pidan.
- **Disco**: una imagen base de solo lectura y capas encima. Congelar cierra la capa actual y cada
  clon abre una vacía; si nadie escribió en ella, no se guarda. La capa va por bloques de 4 KiB con un mapa de qué bloque está dentro. No se
  usan reflinks porque ext4 no los tiene.
- Memoria y disco se congelan en el mismo instante, con las colas vacías: la caché de páginas del
  invitado y su disco siempre cuadran.
- Un **supervisor** guarda los descriptores de las plantillas y se los pasa a cada proceso por un
  socket Unix. Una plantilla vive mientras viva el supervisor; guardarla en disco no entra en v1.

## El supervisor y los procesos

- **Cada máquina, también la primera, corre en un proceso propio**: el mismo ejecutable con una orden
  interna. Recibe ya abierto todo lo que usa, salvo `/dev/kvm` y su mapa de páginas, y arranca sin las
  variables de entorno del supervisor, donde puede haber claves. También las que lanza `mitosis run`.
- Hablan por un socket Unix heredado como entrada estándar: así no hace falta `unsafe` para pasarlo ni
  hay un socket con nombre al que se conecte otro. Un mensaje lleva la longitud, los descriptores y el
  contenido en `postcard`.
- **Lo que manda el proceso de una máquina no es de fiar**: el invitado podría haberlo tomado. Hay tope
  de tamaño y de tiempo; la memoria solo se acepta con todos los sellos y las capas, abiertas solo para
  leer; los registros de los dispositivos se validan como si los escribiera el invitado.
- **El proceso muere antes de que su plantilla se use**, para que no quede quien tenga abierta la capa
  para escribir. Tampoco puede reabrir por `/proc` una capa que comparte: lo impide su jaula (ADR 0003).
  Por eso la capa nueva le llega abierta dos veces, para escribirla y para entregarla al congelar.
- Si muere el supervisor, el socket se corta y cada proceso acaba con su máquina.
- En un mensaje caben 253 descriptores, así que una plantilla no pasa de unas 250 capas de disco.

## El estado de la CPU

- Se guarda todo lo que KVM expone: registros, estado vectorial, MSR, LAPIC, controladores de
  interrupciones, PIT y reloj. **Solo vale en el mismo equipo**; mover plantillas entre equipos no
  entra.
- **El tiempo se para para el invitado**: el TSC y el reloj de KVM siguen donde estaban, así ningún
  temporizador vence de golpe al despertar. La hora de verdad la pone el agente.
- Se guarda desde el origen de cada interrupción hacia su destino. Un temporizador que salte a mitad
  puede llegar dos veces, nunca perderse.
- **Con varias vCPU se guardan todas**, también las que Linux no ha encendido, y el clon tiene las mismas. Van detrás de
  los controladores de interrupciones al guardar, y delante al restaurar.
- **Todas las vCPU de un clon cuentan la misma hora.** Solo la primera restaura su TSC; las demás se crean después, y KVM
  las pone a la par al nacer. Si cada una escribiera el suyo, KVM solo los igualaría si pasa menos de un segundo entre uno
  y otro, y en un equipo cargado puede pasar más.
- **De cada vCPU se mira primero si está encendida.** Si otra acababa de encenderla, KVM lo aplica en ese momento y le
  cambia los registros: leídos antes, el clon la dejaba parada y se colgaba. Pasó en la prueba.
- Al invitado se le oculta la virtualización (SVM y VMX): el estado de una máquina anidada no se
  guarda, y su clon despertaría roto.

## El estado de los dispositivos

- **Antes de guardar se atiende lo que el invitado ya había pedido.** Las interrupciones que salgan
  de ahí se lanzan antes de guardar los controladores, y así viajan con ellos.
- De cada dispositivo se guardan los registros y la posición en sus colas; los anillos ya están en la
  memoria. Al restaurar se comprueba todo como si lo mandase el invitado.
- **Las conexiones con el agente no sobreviven**: su otro extremo es un socket de un proceso que ya no
  estará. El invitado recibe el aviso de virtio (`TRANSPORT_RESET`), corta las suyas y el agente mata
  lo que colgase de ellas. No se abre ninguna nueva hasta que conste que leyó el aviso, porque va por
  otra cola y la cortaría también.

## Lo que un clon no puede compartir

Dos clones despiertan con el mismo generador aleatorio, el mismo reloj y las mismas conexiones.
Antes de darle trabajo a un clon, el supervisor le manda 64 bytes de azar y la hora. El agente mezcla
el azar y fuerza la resiembra del kernel, pone la hora y se da una identidad nueva. El supervisor no da
el clon por listo hasta que lo confirma, con un tope de tiempo para la respuesta entera.

- **Sin la resiembra el riesgo es real**: en la prueba, tres clones de la misma plantilla sacaban de
  `/dev/urandom` los mismos bytes.
- **La identidad** es el nombre de equipo, `/etc/machine-id` y el `boot_id` del kernel. Sale del azar ya
  renovado, así que el supervisor no la elige. Los dos identificadores son ficheros de `/run` montados
  encima de los de verdad: el kernel no deja cambiar el `boot_id`, y así un clon no escribe en su disco
  solo por nacer. Quien monte otro `/proc` dentro (un contenedor) verá el `boot_id` de la plantilla.
- **La hora salta** hacia delante de golpe; el reloj monótono no, así que los temporizadores siguen bien.
- **Una máquina sin agente no se clona** desde el supervisor: nadie podría separar sus clones.

Lo que ya estaba en marcha en la plantilla corre unos instantes antes de todo esto. Los programas que ya estaban en marcha con su propio generador sembrado no se arreglan así: **una
plantilla no debe llevar dentro procesos con claves ni sesiones abiertas**.

## Comprobado antes de decidir

En el PC de desarrollo (Ryzen 7 7700X, kernel 7.0), con un `memfd` de 512 MiB escrito entero y sin KVM:

- el sello se rechaza con `EBUSY` si queda un mapa compartido escribible, y se acepta al soltarlo;
- sellar cuesta 3,3 ms y crear 20 mapas privados, 0,08 ms;
- 20 mapas que escriben 10 MiB cada uno ocupan 200 MiB, no 10 GiB, y no se ven entre sí;
- sobre el `memfd` sellado ya no se puede crear un mapa compartido escribible.

Comprobado después con máquinas de verdad: cuatro clones de un Linux en marcha, corriendo a la vez, ven
lo que había antes de congelar y nunca lo que escriben los otros, ni en memoria ni en disco.

Y con una familia de cuatro generaciones que escribe a la vez en las mismas páginas y los mismos bloques,
congelada a media escritura: revisado byte a byte lo que queda en cada plantilla, solo hay rastro de ella
y de sus antepasados, tampoco en memoria ya liberada, y ninguna cambia por lo que hagan sus clones.
Es aislamiento de contenido: no dice nada de canales laterales (ADR 0001).

**Lo que aquella prueba no vio**, porque tenía el `memfd` escrito entero: cuando un clon lee o escribe
una página que la plantilla nunca había usado, el kernel la reserva también en la plantilla, llena de
ceros, aunque esté sellada. El contenido no cambia, pero la memoria nueva cuesta el doble la primera vez.
Se paga una vez por página y no por clon: tres clones que escriben los mismos 16 MiB dejan 16 en la
plantilla, no 48. La plantilla puede crecer así hasta la RAM entera de la máquina, y el tope de cada
familia tiene que contar con ello.

## Medido

Con `scripts/bench.sh` en el mismo equipo (Linux 7.0, optimizado, máquinas de 128 MiB con Debian), dos
tandas. Tiempos: 20 arranques y 100 clones por tanda, uno detrás de otro y con cada máquina en su proceso.

- **Arrancar** hasta la primera respuesta: medianas de 42 y 43 ms, máximo 46. El objetivo era 150.
- **Clon listo para trabajar**, con su puesta a punto confirmada: 4,2 y 4,5 ms, máximo 7,0. El objetivo
  era 20. Con su primera orden contestada, 6,0 y 6,7 ms, máximo 9,1.
- **Congelar**: 22-24 ms una máquina recién arrancada y 39 un clon. Tirar un clon, 21.
- **Un clon parado** que ya ha contestado una orden: 2,6 MiB, medido en grupos de 20. El objetivo era menos
  de 15. Son 2 de páginas propias y 0,6 de tablas y estructuras del kernel.
- **La plantilla** ocupa 24,8 MiB. Si los veinte escriben después 16 MiB cada uno, cada cual gasta 17,8 más
  y la plantilla crece 13,7 una sola vez, para todos.

La memoria es la que el kernel cobra al cgroup de las máquinas, sin caché de disco. Parado, un clon casi no
cuesta: cuántos caben lo decide lo que escriba cada uno, y eso con compilaciones de verdad está sin medir.

**Lo que cuesta la jaula** (ADR 0003), en cuatro tandas intercaladas del mismo rato, dos sin ella y dos con
ella: el clon está listo igual de pronto (3,2 y 3,3 ms, frente a 3,2 y 3,3) y contesta a su primera orden a
los 5,3 ms en vez de a los 4,8. Arrancar, congelar y la memoria por clon no cambian más de lo que varían solos.
Estos tiempos son de otro momento que los de arriba: no valen para compararse con ellos.

**Con cuatro vCPU**, 15 arranques, 60 clones y 10 a la vez, justo después de lo mismo con una (una tanda de cada):

- Clon listo para trabajar: 4,1 ms, frente a 3,8 con una. Arrancar: 43 ms, frente a 40. Congelar, 22 en los dos casos.
- Un clon parado ocupa 4,0 MiB, frente a 2,5.

## Consecuencias

- El límite real no es clonar, sino lo que ensucia cada clon. El supervisor lleva la cuenta
  y no saca otro clon si no cabe; cada familia va en un cgroup con tope (ADR 0004).
- Sin páginas grandes en v1: con ellas, un byte escrito copiaría 2 MiB.
