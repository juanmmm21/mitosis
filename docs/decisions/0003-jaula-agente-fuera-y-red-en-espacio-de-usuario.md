# ADR 0003: el agente fuera, sus manos dentro, y red cerrada por defecto

Fecha: 2026-12-24 · Estado: aceptado

## Contexto

La máquina es la jaula de un agente de programación que ejecuta órdenes sin supervisión. Meter el
agente entero dentro obliga a meter también su credencial, y cada clon cargaría con otro proceso
pesado. Además, los clones comparten IP y MAC, y crear interfaces de red en el anfitrión pide root.

## Decisión

- **El proceso del agente corre en el anfitrión sin herramientas propias de ficheros ni terminal.**
  Solo recibe las de mitosis, por MCP: ejecutar, leer, escribir y buscar, todas dentro de su clon.
  Las credenciales nunca entran en la máquina.
- **Canal**: virtio-vsock propio con el otro extremo en un socket Unix. No se usa `vhost-vsock`:
  sus identificadores son globales en el anfitrión y los clones chocarían.
- **Agente invitado** (`mt-agent`): binario estático que hace de `init`, ejecuta órdenes, mueve
  ficheros y hace la puesta a punto tras clonar (ADR 0002). Lo que responde es dato no fiable:
  tamaños acotados y ningún valor suyo se usa como ruta u orden en el anfitrión.
- **Red**: virtio-net propio cuyo otro extremo es el propio proceso (ARP, DNS y TCP terminados en
  espacio de usuario). Ni TAP ni root, y todos los clones pueden tener la misma IP.
- **Cerrada por defecto.** Se abre por lista de dominios y puerto. Nunca se conecta a loopback, red
  local, redes de VPN (100.64.0.0/10) ni direcciones de enlace local, aunque un dominio permitido
  resuelva ahí: se comprueba la dirección final, no el nombre.
- **Segunda barrera**: cada proceso de máquina se encierra con `no_new_privs`, Landlock y seccomp. Un
  fallo en un dispositivo no debe dar el anfitrión.
- **Ningún directorio del anfitrión se monta dentro.** El código entra como copia y sale como parche.

## El agente, sin manos fuera

`mitosis agent` lanza Claude Code con las herramientas de una máquina y ninguna más. Comprobado el 2026-12-25 con
la versión 2.1.357: se puede. La prueba usa el programa de verdad con una API de mentira, cuyo modelo pide todo lo
que se le ocurre, así que no gasta cupo ni depende de lo que un modelo quiera intentar.

- **Quitarle sus herramientas no basta** (`--tools ""`). Siguen los servidores MCP del usuario y de su cuenta, que
  pueden controlar el equipo entero; se lanzan las órdenes de sus ajustes (hooks); y un `@/ruta` en el encargo mete
  ese fichero en la conversación sin usar ninguna herramienta.
- **Por eso van juntas** `--strict-mcp-config`, `--setting-sources ""` y `--restricted`, y la carpeta de trabajo es una
  recién creada y vacía. En esta versión se solapan: cada una de las dos últimas ya quita también los servidores.
  Solo `--restricted` cierra lo de `@/ruta`.
- **No se confía en las opciones, que pueden cambiar.** Antes de trabajar, Claude Code dice qué herramientas y
  servidores tiene; si hay algo que no sea nuestro, o si no lo dice, se le mata.
- Hay una que no anuncia, `DeferredToolPlaceholder`: un relleno sin función. La prueba la llama y falla.
- Del entorno solo pasan unas pocas variables: las de la sesión, el proxy y dónde están las cosas.

**Sin cubrir**: Claude Code le cuenta al modelo el correo de la cuenta, y nada impide que lo escriba dentro. Las
credenciales no, porque no las ve. Y su proceso corre en el anfitrión sin encerrar: la jaula es no tener herramientas.

## Las herramientas

- **`mitosis mcp <máquina>` es un servidor MCP por máquina**: ejecutar, leer, escribir, cambiar un trozo y buscar. Está
  hecho a mano, con `serde_json`: de MCP solo hacen falta cuatro mensajes.
- **Cambiar un trozo se hace fuera**, leyendo y escribiendo el fichero entero. Sin ella, el modelo tendría que
  repetirlo por cada línea que toca.
- **Buscar va en el agente de dentro** y no con el `grep` de la imagen: el de BusyBox no sabe saltarse `.git` ni los
  binarios. Usa `regex-lite`, que no se atasca con ninguna expresión.
- **Lo que vuelve tiene tope** (30 KiB; de una salida larga se quedan el principio y el final) y no lleva caracteres de
  control. Todo tiene plazo, y al vencer o al cancelarse se mata lo que se hubiera lanzado.
- **Escribir conserva los permisos y sigue los enlaces**: si no, cada cambio saldría en el parche con un modo o un tipo
  de fichero distintos.

## El encierro del proceso

El invitado que tomase el proceso de su máquina tendría la memoria de ese clon, su capa de disco y los
sockets de quien hable con él. Nada más:

- **Se encierra antes de leer el primer mensaje**, no antes de arrancar el invitado: el estado de una
  plantilla puede venir de otro proceso ya tomado. Lo único que abre por su cuenta es `/dev/kvm` y su mapa
  de páginas; el resto llega abierto.
- **Landlock sin una sola excepción.** No puede abrir ficheros, ni siquiera por `/proc/self/fd`. Según
  la versión del kernel, tampoco usar TCP ni mandar señales fuera. Sin Landlock no hay máquina.
- **seccomp con lista de lo permitido**, y lo demás mata el proceso. No basta con devolver un error: un
  proceso que pide algo así ya no es de fiar. De `ioctl`, solo las peticiones de KVM que usamos.
  Ni memoria ejecutable nueva, ni procesos, ni sockets nuevos, ni señales a otros.
- **Los envíos no pueden llevar `MSG_FASTOPEN`**, que conecta un socket sin pasar por `connect`, y
  `setsockopt` solo toca lo común a cualquier socket, no lo propio de IP o TCP.
- **Todos los hilos comparten el montón principal.** Los que glibc da a los demás hilos abren un fichero de
  `/proc` al encoger, y el filtro mataba la máquina sin que nadie hubiera hecho nada malo.
- **Tres llamadas se niegan sin matar**, porque la biblioteca estándar las intenta y tiene alternativa:
  `clone3`, cuyas opciones no ve el filtro, y `statx` y `newfstatat`, que aceptan rutas.
- **Sin volcados**: el proceso no se puede inspeccionar desde fuera ni deja la RAM del invitado en disco.
- El supervisor distingue esa muerte de las demás (`Error::Forbidden`).
- `mitosis boot`, que no tiene supervisor, encierra su propio proceso.

Las dos barreras se solapan a propósito y se prueban por separado: Landlock solo, sin el filtro, para
leer, crear y reabrir ficheros, conectarse y mandar señales.

**Lo que no cubre**: un fallo de KVM o del kernel en las llamadas permitidas, los canales laterales (ADR
0001) y los descriptores que el programa que lance a mitosis deje heredar sin querer. Rust marca los suyos
para que no se hereden, pero otro programa puede no hacerlo. El consumo de memoria y CPU lo limita el
cgroup (ADR 0004).

## La red cerrada

Toda máquina que crea el supervisor lleva tarjeta, con su propio hilo. Al otro lado del cable solo está la
puerta de enlace, que es código nuestro dentro del proceso de la máquina:

- **Todas usan la misma dirección** (10.0.2.2, con puerta de enlace en 10.0.2.1) y la misma MAC. Ninguna ve a
  otra, así que un clon no tiene que cambiar nada. La red es un /30: sin más vecinos, todo pasa por la
  puerta de enlace.
- **Rechaza en vez de callar.** Callando, cada conexión de dentro esperaría minutos. TCP recibe un corte (RST)
  y lo demás, «prohibido por el administrador» por ICMP. A TCP no le vale ese aviso: llega mientras el
  programa sigue dentro de `connect`, Linux solo lo apunta y cada intento tarda un segundo en fallar.
- **La configura el agente** por netlink, porque una imagen puede no traer `ip`.
- **No se ofrece nada opcional de virtio-net**, ni sumas de comprobación delegadas ni tramas gigantes: menos
  que validar. Una trama demasiado grande se pierde, sin parar la máquina, porque basta con que dentro
  suban la MTU.
- Las respuestas que el invitado no recoge tienen tope, y las que no caben se pierden. Al congelar no se
  guarda ninguna.

No hay IPv6: el kernel del invitado no lo trae.

En el PC de desarrollo, dos tandas de `scripts/bench.sh` sin tarjeta y dos con ella, intercaladas (15
arranques y 60 clones cada una, medianas): clon listo, 3,6 y 3,7 ms sin ella y 3,5 y 3,5 con ella; primera
orden contestada, de 5,3 a 5,6 ms; arrancar, de 37,9 y 38,1 a 38,7 y 38,4.

## Las conexiones que se dejan salir

- **TCP acaba en el proceso de la máquina.** Con el invitado se habla segmento a segmento; por fuera hay un
  socket normal. Son dos conexiones distintas y solo pasan de una a otra los datos.
- **El socket lo abre el supervisor y lo pasa ya conectado**, porque la jaula no deja crear ninguno. La máquina
  se lo pide por una línea propia, aparte de la de control: número de llamada, dirección y puerto. Lo que
  llega por ella no es de fiar, y quien decide es el supervisor (`Outside`), que puede hasta cambiar el destino.
- **Sin `Outside` no hay línea**: una máquina cerrada no tiene ni a quién pedírselo. El permiso es de quien la
  pone en marcha y no viaja con la plantilla. La decisión de verdad es la lista de dominios, más abajo.
- **Al invitado se le confirma la llamada cuando fuera ya hay conexión.** Si no la hay, recibe un corte.
- **Nada opcional de TCP**, ni escalado de ventana ni control de congestión: entre los dos hay memoria. Sí se
  repite lo que no confirma, porque Linux tira lo que le llega cuando anda justo de sitio.
- **Un corte no se confunde con una despedida.** Si la máquina muere, se congela o el invitado corta, fuera se
  ve un corte: lo que estuviera a medias no parece entero.
- **Al congelar no pasa ninguna conexión.** La plantilla lleva la lista de las que había, y cada clon recibe un
  corte por cada una nada más despertar. Sin eso, un programa que solo escuchase esperaría para siempre.
- **Topes por máquina**: 64 conexiones, 64 KiB en cada sentido y 16 abriéndose a la vez. Una que no recoja sus
  respuestas espera ella; no acumula hilos ni descriptores en el supervisor.

**Sin cubrir**: lo que el kernel guarda en los sockets de fuera se cobra al supervisor, que los crea, y no a
la familia (ADR 0004).

En el PC de desarrollo, con el otro extremo en el mismo equipo, dos tandas: 640 y 730 MiB/s hacia dentro,
1.160 y 1.170 hacia fuera y 0,22 ms por conexión. Es lo que cuesta pasar por la máquina, no lo que da una
red. Clon listo, primera respuesta y memoria por clon no cambian más de lo que varían solos (dos tandas antes
y dos después, intercaladas).

## Los nombres

- **La puerta de enlace hace de servidor de nombres** y el agente la pone en `/etc/resolv.conf` al arrancar, traiga
  lo que traiga la imagen. Los demás servidores, por UDP o por TCP, siguen cerrados como cualquier otro sitio.
- **Quien busca es el supervisor**, con la configuración del equipo, y quien decide es `Outside`. La máquina manda
  el nombre por la misma línea que las conexiones. Lo que sale es solo el nombre, ya comprobado, nunca el mensaje
  del invitado.
- **Preguntar también es salir**: el nombre llega a los servidores de su dueño y puede llevar datos dentro. Una
  máquina cerrada no pregunta nada, y a quien no deba salir se le contesta sin buscar.
- **«No se puede» se dice como «no existe».** El código de rechazo de DNS sería más exacto, pero según su código
  fuente la biblioteca de Alpine no lo toma por respuesta y sigue esperando. Si fuera falla la búsqueda, sí se
  dice que es pasajero.
- **IPv6 no hay, pero su pregunta comparte respuesta con la de IPv4**: Linux hace las dos, y si a una se le
  contesta que el nombre existe se pierde el motivo de la otra.
- **Al congelar viajan las preguntas a medias**, no las respuestas: cada clon las hace de nuevo a su supervisor. Así
  nadie espera los cinco segundos que se tarda en repetir, y un clon cerrado no hereda nada.
- **Llegan direcciones de verdad**, no inventadas, así que la conexión llega al supervisor como una dirección. Que un
  nombre esté permitido no abre nada por sí solo: eso lo sigue decidiendo la dirección final.
- Topes: 64 preguntas a la vez, 8 direcciones por nombre y 16 trabajos por máquina entre nombres y conexiones.

Comprobado con internet de verdad en Debian y en Alpine, en una máquina y en un clon suyo: nombres que existen, que
no existen y sin IPv4, y descargas desde los dos.

## La lista de dominios

- **Se abre un nombre exacto en un puerto** (`mitosis run --allow crates.io:443`). Sin comodines: con uno, cualquier
  nombre inventado llegaría a los servidores del dueño, y sería una vía para sacar datos. Tampoco direcciones.
- **La máquina pide una dirección, no un nombre**, así que se recuerda cuáles salieron de cada nombre permitido: las
  256 últimas. Se abre si salió de un nombre que tiene ese puerto. El recuerdo es de la lista y no de la máquina:
  un clon puede despertar con la dirección ya sabida. Si lo pone en marcha otra lista, tiene que preguntar de nuevo.
- **Nunca se llega a lo que no es Internet**, aunque un nombre permitido lleve ahí: loopback, redes privadas,
  100.64.0.0/10, enlace local, multidifusión y lo demás que IANA reserva. Se mira al contestar el nombre y otra vez
  al conectar.
- **Ni a este equipo**, que puede tener una dirección pública. Se le pregunta al kernel en cada conexión, intentando
  usarla como origen; si no queda claro, se da por propia.
- **Lo bloqueado se calla.** De un nombre que lleva a sitios de los dos tipos se cuentan los públicos; si no queda
  ninguno, no existe. Lo contrario sería describir la red de casa.

**Lo que la lista no impide:**

- **Llegar a otro sitio que comparta dirección con uno permitido**, como pasa en las CDN. Mirar el nombre que va en
  TLS solo lo cerraría en parte, porque la CDN atiende a lo que se pide ya cifrado, y obligaría al supervisor, que no
  está encerrado, a leer lo que manda el invitado. No se hace.
- **Sacar datos por un sitio permitido** que acepte subidas. Permitir un dominio es fiarse de él.
- **El router por su dirección pública**, si él devuelve hacia dentro esas conexiones, y las redes locales que usen
  direcciones públicas. Haría falta que un nombre permitido llevase ahí.

Comprobado con internet de verdad: con `github.com:443` permitido, `git ls-remote` funciona; `github.com:22`, otra
dirección y otro nombre se rechazan.

## Entradas hostiles

- **Fuzzing guiado por cobertura** (`scripts/fuzz.sh`, carpeta `fuzz/`) de lo que toca el invitado: disco, canal y
  red a través de sus registros y sus colas. Y de lo que leen los procesos que no están encerrados: las llamadas de
  la red, lo que contesta el agente y la plantilla que entrega una máquina.
- **libFuzzer con Rust estable.** Lo que pide nightly en `cargo-fuzz` son los sanitizers, que buscan fallos de
  `unsafe`, y en los dispositivos no lo hay. El proyecto de fuzzing va fuera del workspace para no compilar libFuzzer
  en cada prueba.
- **Al azar no se llega lejos**: casi ninguna entrada abría una conexión. El invitado de pruebas sabe hacerlo todo
  bien y desde ahí se porta mal: encadena descriptores en bucle, miente en las longitudes, cambia la memoria mientras
  se lee y retoca el estado al congelar.
- **No se busca solo un pánico.** También es un fallo que un dispositivo no se duerma cuando nadie hace nada, que
  rechace su propio estado al despertar, que un clon vea otro disco o que se acepte un fichero que aún se puede
  cambiar.
- En la CI corre 45 segundos por objetivo, desde cero. Lo que encuentre se convierte en una prueba normal.
- **Lo que se lee de otro proceso tiene tope de elementos**, no solo de bytes: una lista vacía ocupa un byte en el
  mensaje y 24 en memoria. Con un mensaje de 64 MiB, una máquina tomada hacía gastar 1,6 GB al supervisor, que no
  está dentro de ningún tope. Ahora son 160 MB en el peor caso medido.

**Sin cubrir**: el estado de la CPU, que comprueba KVM, y los plazos de TCP, que dependen del reloj y ya tienen su
prueba.

## El proyecto, dentro de una plantilla

`Project` copia un repositorio en una máquina recién arrancada, ejecuta la orden que lo prepara y la congela.

- **Entran los ficheros de un commit, no la carpeta.** Lo que no está en git, como un `.env`, se queda fuera sin que
  nadie tenga que acordarse. Lo que esté cambiado y sin confirmar tampoco entra.
- **Sin historia.** Puede guardar claves ya borradas, y en una prueba con un fallo antiguo llevaría dentro el arreglo.
- **Viaja como un paquete de git**, por la entrada de una orden. `git archive` se deja lo marcado con `export-ignore`,
  que a menudo son las pruebas. En el repositorio de fuera no se escribe nada. La imagen tiene que traer git.
- **Dentro queda un repositorio propio** en `/work`. Lo que la preparación cambie y git no ignore va en un segundo
  commit, que es del que parten todos: si no, saldría en el parche de cada uno.
- **La red es solo para preparar.** El permiso es de quien arranca la máquina, así que los clones nacen cerrados.
- **Se vacía lo pendiente de escribir antes de congelar**: si no, cada clon lo escribiría en su capa.
- **La caché de disco se conserva.** La plantilla pesa igual sin ella, y los clones la comparten. Vaciándola, cada uno
  lee de nuevo el compilador y las bibliotecas en memoria propia: 990 MiB en vez de 270, y 3,2 s en vez de 2,0.
- **Los submódulos no se copian**, y un proyecto que los tenga se rechaza antes de arrancar nada.

La preparación es una orden de quien usa mitosis, no de un agente: se fía de ella, aunque corra en la jaula.

## La carrera

`mitosis race` prepara un proyecto, saca un clon por agente y les da a todos el mismo encargo.

- **El tope de gasto es obligatorio** (`--budget`) y se reparte a partes iguales. Lo hace cumplir Claude Code
  (`--max-budget-usd`), que mira entre un turno y el siguiente: el último puede pasarse. Es en dólares a precio de API;
  con una suscripción no se cobra, pero mide el cupo. Por defecto compiten dos.
- **Antes de gastar nada** se pasan las pruebas en un clon que se tira. Que fallen es normal, porque el encargo puede
  ser arreglarlas; que la orden no exista o no acabe para la carrera. Y los clones se crean todos antes de que empiece
  ningún agente: si no caben, no empieza ninguno.
- **Quien agota su tiempo o su cupo no queda fuera**: lo que haya cambiado se recoge igual.
- **La receta son opciones**, no un fichero del repositorio. Decide a dónde sale la red y qué se ejecuta, y eso no debe
  cambiarlo un commit ajeno.

**El parche no es de fiar.** Dentro, el agente puede haber cambiado hasta git. Así que:

- Se admiten 8 MiB como mucho y se aplica en un índice y unos objetos temporales; en el repositorio no se escribe nada.
- **Lo que se entrega lo escribe el git de este equipo**, comparando ese índice con la versión de partida. De lo que
  mandó la máquina no queda nada más que los cambios.
- Git rechaza las rutas que salen del proyecto, entran en `.git` o pasan por un enlace. Los repositorios anidados los
  rechaza mitosis.
- Ese git tiene topes de memoria (512 MiB) y de CPU (60 s): unos megas comprimidos pueden ocupar gigas al abrirlos.
- **Tiene que encajar en la versión que se pidió.** Si la preparación cambió un fichero versionado y el agente toca lo
  mismo, puede no encajar, y entonces se rechaza y se dice.

**Sin cubrir**: un parche puede crear un enlace a cualquier ruta del equipo donde se aplique, y el texto que añade no
se limpia. Hay que leerlo antes de usarlo, como el de cualquiera. Si a mitosis lo matan de golpe, Claude Code puede
seguir un poco más, ya sin máquina.

Probado el 2026-12-25 con dos Haiku y este repositorio: preparar, 25 s; cada agente, 8 y 9 s, y menos de un céntimo
entre los dos. Los dos parches fueron casi iguales.

## Elegir ganador

Cuando acaban todos, `mitosis race` juzga los parches de uno en uno, cada uno en un clon recién sacado de la plantilla.

- **El clon del agente no cuenta.** Lo que haya instalado o tocado fuera del proyecto no viaja en el parche, así que un
  arreglo que solo funciona en su máquina suspende.
- **Quien lanza la carrera dice qué rutas no se tocan** (`--protect`, un fichero o una carpeta). mitosis no adivina cuáles
  son las pruebas. Sin ninguna, avisa de que un agente puede aprobar cambiándolas.
- **Lo protegido se quita del parche fuera, antes de aplicarlo.** No hay nada que restaurar dentro, y tampoco entra un
  fichero añadido junto a las pruebas. Las pruebas nuevas de un agente honrado se quedan en su parche, pero no cuentan
  para juzgarlo. Al agente se le dice qué rutas son.
- **Gana el que cambia menos líneas**, sin contar lo protegido; a igualdad, el que acabó antes. Los que tocan ficheros
  binarios van detrás, porque no tienen líneas que contar. Un parche que solo toca lo protegido queda fuera.
- **Dos parches idénticos se prueban una vez.** Los casi iguales no se reconocen.
- **Lo que dicen las pruebas va a un fichero**, con tope y sin caracteres de control: ahí ya corre código del agente.
- Los parches se guardan antes de juzgar, enteros. Por la salida salen los que pasan, el mejor primero; el código es 1
  si no pasa ninguno. mitosis no los aplica ni hace push.

**Sin cubrir**: las pruebas corren en el mismo sitio que el código que prueban, así que uno hecho para engañarlas puede
hacerlo. También cambiar cómo se lanzan (un `Cargo.toml` que desactive pruebas), si eso no se protege. Y el tamaño no
mide la calidad: pasar las pruebas y ser corto no quita leer el parche.

Probado el 2026-12-25 con dos Haiku y una copia de este repositorio con una prueba que fallaba: los dos la arreglaron en
10 s, medio céntimo entre ambos, y juzgar cada parche costó 2,2 s. El código era el mismo; ganó el que llevaba dos líneas
menos de comentario.

## ¿Mejor que un solo agente?

Medido el 2026-12-25 con dos fallos reales, ya arreglados, de dos proyectos en Rust: uno de unas líneas en el planificador
de `local-ci-runner` y otro, de un proyecto privado, que tocó siete ficheros. Cada agente vio la descripción y una prueba
que fallaba, sin la historia. Después, a cada parche se le pasaron otras que no vio (`scripts/check-patches.sh`),
comprobadas antes con el arreglo original. Cada participante cuenta también como un agente solo.

- **El fácil**, dos carreras de cuatro Haiku y una de tres Sonnet: los once bien. Haiku, de 16 a 31 s y medio céntimo
  cada uno; Sonnet, de 23 a 26 s y 13 céntimos.
- **El difícil**, igual: de ocho Haiku, seis bien, uno que aprobaba la prueba que veía y estaba mal, y uno sin parche por
  pasarse de la memoria que se le dio (900 MiB). De 158 a 237 s y 4 céntimos cada uno. Los tres Sonnet, bien: de 133 a
  147 s y 49 céntimos.
- **Las cuatro carreras de Haiku dieron un ganador correcto**, pero el juez no descartó ningún parche: todos los que
  llegaron pasaban la prueba visible. El que estaba mal perdió por tener más líneas que el ganador, no porque se notara.

**Lo que dice**: con una prueba que falla y el agente puede ejecutar, uno solo casi siempre llega a aprobarla. Competir
cuesta tantas veces más como agentes y aquí apenas aportó: cubrirse de que uno se quede sin parche. En el difícil,
cuatro Haiku juntos gastaron la tercera parte que un Sonnet, y los tres Sonnet acertaron. Lo que decide es lo buena que sea la prueba: ningún número
de agentes compensa una que deja pasar un arreglo a medias. Son dos fallos y 22 agentes, muy pocos para dar porcentajes.

## Consecuencias

- Si una versión de Claude Code deja de poder encerrarse, `mitosis agent` se niega a trabajar. Mejor eso que una jaula
  abierta.
- Veinte agentes gastan veinte veces el cupo. El número por defecto será bajo y el tope, explícito.
