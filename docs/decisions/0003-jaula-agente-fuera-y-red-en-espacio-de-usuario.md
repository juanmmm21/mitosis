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
- **Segunda barrera**: tras abrir lo que necesita, cada proceso de máquina se encierra con
  `no_new_privs`, Landlock y seccomp. Un fallo en un dispositivo no debe dar el anfitrión.
- **Ningún directorio del anfitrión se monta dentro.** El código entra como copia y sale como parche.

## Elegir ganador

1. Se prepara una plantilla con el repo, las dependencias y la compilación en caliente.
2. Cada agente trabaja en su clon.
3. De cada clon sale solo un parche.
4. **El parche se aplica en un clon limpio y los tests se pasan allí**, con los ficheros de test
   originales: el estado del clon del agente no cuenta, ni vale retocar los tests para aprobar.
5. Entre los que pasan se ordena por criterios simples y visibles (tamaño del parche, tiempo). El
   resto se descarta. El ganador se entrega como parche o rama local; mitosis nunca hace push.

## Consecuencias

- Hay que confirmar en su fase, con la versión del agente que haya, que sus herramientas propias
  quedan desactivadas de verdad. Si no se puede, la jaula no vale y este ADR se revisa.
- Veinte agentes gastan veinte veces el cupo. El número por defecto será bajo y el tope, explícito.
