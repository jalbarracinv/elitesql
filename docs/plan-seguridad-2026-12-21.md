# Plan de seguridad frente a usuarios malintencionados (2026-12-21)

Este plan responde a los 30 ataques de [listado.md](../listado.md) sobre
`e65fbe9` (0.2.0-beta.6). Los números entre paréntesis, como (5), son los de esa lista.

## Avance

Implementado en el árbol de trabajo, pendiente de publicar:

- **S1.1** completa: tokens `read`, `write` y `admin`, código 23. Un cliente
  `write` todavía puede vaciar una tabla con `DELETE`: es parte de escribir datos.
- **S1.2** completa: respuesta a los 250 ms, cierre al tercer fallo,
  `auth_failures` en `stats` y aviso de token corto.
- **S2.1**, solo el plazo por línea: 30 s más 1 s por cada 16 KiB recibidos,
  para no cortar peticiones grandes por enlaces lentos.
- **S2.3** completa: 4 KiB antes de autenticar y, después, un número acotado de
  peticiones de más de 256 KiB a la vez. Las demás esperan en lugar de fallar.
- **S3.2**, salvo el intervalo mínimo: un `compact` o `backup` a la vez y
  `--max-backups`. `checkpoint` no se frena, porque es barato y varios procesos
  pueden pedirlo a la vez.
- **S4.1** y **S4.2** activas por defecto: 64 MiB libres (5 % en discos
  pequeños) y temporales hasta la mitad del disco libre. La
  reserva no cubre la creación de índices ni otros cambios de esquema.
- **S4.3** completa. Al medirla apareció otro coste cuadrático en la validación
  de claves foráneas, con el bloqueo de commit tomado. Borrar 3.000 padres pasa
  de 15,2 s a 0,03 s.

- **S2.2**, salvo el límite por IP: plazas separadas para quien no se ha
  autenticado y rechazos fuera del hilo que acepta conexiones.
- **S3.1**, como opción: `--max-statement-timeout`, plazos en transacciones y
  búsquedas, espera de turno con plazo y `statement_timeout` en Python y C.
  Falta activar el máximo por defecto, tras avisar en una versión.
- **S3.5** (hallazgo nuevo): un join acumulaba su resultado en memoria sin
  límite ni plazo. Con 20.000 filas de clave repetida, el servidor no respondió
  en 35 s y superó 1,5 GB. Ahora falla en 0,5 s al superar `total_memory_bytes`.
  El límite es por join: varios a la vez aún pueden sumar más que el total.
- **Corrección a (14):** un cursor ya tenía un plazo total desde que se abre
  (30 s, o el `timeout_ms` del cliente). Solo faltaba un máximo, que ahora pone
  S3.1, así que S3.3 ya no hace falta.

Los límites de S1.2, S2.1 y S2.3 son constantes, no opciones: no deberían afectar a un cliente legítimo.

## Alcance

- **Sidecar (`elitesql serve`)**: recibe conexiones, así que concentra las fases 1, 2 y 3.
- **Extensión embebida**: es la que usa el NAS. No abre puerto ni usa token, y
  los ataques le llegan a través de la aplicación web. Le afectan sobre todo
  (3), (4), (11) y del (14) al (20).

- **Usuarios**: hay muchas instalaciones de ambos modos que el proyecto no
  controla. La protección debe venir activada en el producto, sin depender de
  que cada operador cambie su configuración.

## Reglas

1. **Prueba primero.** Se escribe la prueba que falla sobre `main` y después se
   corrige. Si no reproduce el problema, se anota aquí y no se corrige a ciegas.
2. **Estado:** **R**, reproducido en ejecución; **C**, comprobado leyendo el código.
3. Los límites nuevos se pueden configurar y devuelven un error claro.

## Lo que se ha comprobado

| Ataque | Estado | Evidencia |
|---|---|---|
| (1) Sin permisos | R | Con el token compartido, `DROP TABLE` se ejecuta |
| (8) Fuerza bruta | R | Una sola conexión local probó 180.448 tokens en 4 s, sin freno |
| (9) Línea a medias | R | Tras 8 s con la línea incompleta, la conexión seguía abierta y respondió |
| (6), (7) Rechazos lentos | R | Con el servidor lleno, 10 rechazos tardaron 1,81 s; `refuse_busy` se ejecuta en el hilo que acepta conexiones |
| (11) Joins | R | Un join con `timeout_ms: 1000` se cortó, pero a los 2,55 s |
| (5) Conexión inactiva | C | `idle_timeout: None` por defecto |
| (10) Memoria | C | El límite de 8 MiB se aplica también antes de autenticar: 128 conexiones suman 1 GiB |
| (11), (12), (18) Plazos | C | El cliente elige `timeout_ms` sin máximo. Solo se aplica a `query` y `query_open`; el resto de operaciones no tiene plazo. La espera de turno tampoco lo respeta |
| (14) Cursores | C | El plazo de un cursor se renueva con cada petición; el de una transacción es de 30 s en total |
| (16) Temporales | C | Se cuentan los bytes volcados a disco, pero no se limitan |
| (17) Cascadas | C | Hay un tope de 100.000 filas, pero se recorre la tabla hija entera por cada fila padre, y el commit no tiene plazo |
| (4) Disco | C | Solo la compactación comprueba antes el espacio libre |

## Fase 0 · Sin tocar código

Reduce el riesgo hoy, pero solo en las instalaciones que lo apliquen. Se publica
como guía de despliegue seguro en el README y en la página de PyPI.

- (2) Escuchar solo en loopback o usar socket Unix. Para otra máquina, túnel SSH o VPN.
- (5) Arrancar con `--idle-timeout 300`.
- (8) Usar un token aleatorio de 32 bytes: `openssl rand -hex 32`.
- (3) Revisar que las aplicaciones usen siempre parámetros y nunca concatenen SQL.
- (21) Ejecutar con un usuario propio, base y copias con permisos `0700`, token
  con `0600`, y una copia en otra máquina.
- (4) Vigilar el espacio libre y poner una cuota al volumen de la base.

## Fase 1 · Quién entra y qué puede hacer

**S1.1 · Permisos por token** (1), (13), (15)
- Tres niveles: `read`, `write` (datos) y `admin` (DDL, índices, `compact`,
  `checkpoint`, `backup`).
- Opciones `--read-token-file` y `--write-token-file`. El `--token-file` actual
  sigue siendo `admin`, para no romper despliegues.
- El permiso se decide sobre la sentencia ya parseada, no buscando texto en el SQL.
- Prueba: una matriz de cada operación por cada nivel. Una operación nueva sin
  nivel asignado debe quedar denegada.

**S1.2 · Freno a la fuerza bruta** (8)
- Cerrar la conexión al tercer token incorrecto y retrasar cada respuesta fallida.
- Contar los fallos en `stats` y registrarlos sin escribir el token.
- Avisar al arrancar si el token tiene menos de 32 caracteres.
- Prueba: el cuarto intento en la misma conexión no recibe respuesta.

**S1.3 · Escucha segura por defecto** (2)
- Rechazar una dirección que no sea loopback salvo con `--allow-insecure-bind`.
  Hoy solo se muestra un aviso.
- No se propone TLS propio: un túnel o proxy lo resuelve sin añadir criptografía al motor.

## Fase 2 · Conexiones y memoria

**S2.1 · Plazos en todas las conexiones** (5), (9)
- `--idle-timeout` de 300 s por defecto; `0` lo desactiva.
- Plazo propio de 30 s para completar una línea ya empezada, independiente del anterior.
- Prueba: una línea a medias se corta aunque llegue un byte cada segundo.

**S2.2 · Plazas separadas para quien no se ha autenticado** (6), (7)
- Límite aparte para conexiones sin autenticar, que no consuma las 128 plazas.
- Límite de conexiones por IP. Tras un proxy todas comparten IP, así que debe ser configurable.
- Sacar `refuse_busy` del hilo que acepta conexiones, con un número acotado de
  rechazos simultáneos; por encima, cerrar sin responder.
- Prueba: con las plazas sin autenticar llenas, un cliente ya autenticado sigue trabajando.

**S2.3 · Memoria por petición** (10)
- Máximo de 4 KiB por línea antes de autenticar.
- Presupuesto global para las peticiones en curso, por ejemplo 64 MiB. Al
  superarlo se responde con el código 22, que ya permite reintentar.
- Prueba: 128 conexiones enviando 8 MiB sin token no elevan la memoria de forma apreciable.

## Fase 3 · Consultas y mantenimiento

**S3.1 · Plazo máximo fijado por el servidor** (11), (12), (18), (20)
- `--max-statement-timeout`, 30 s por defecto. `timeout_ms` solo puede reducirlo.
- Aplicarlo también a `query_next`, `query_in_txn` y a las tres búsquedas.
- Hacer que la espera de turno en `StatementSlots` respete el plazo.
- Añadir comprobaciones de plazo donde el join tarda en cortarse.
- Exponer el plazo en Python y en la ABI de C, que hoy no lo ofrecen. **Es lo
  más útil para el NAS.**
- Prueba: cada operación, con un plazo corto, devuelve el código 18 y libera su
  turno y su memoria.

**S3.2 · Mantenimiento con freno** (13)
- Una sola operación manual de mantenimiento a la vez; las demás reciben el código 22.
- Intervalo mínimo entre operaciones manuales y máximo de copias en `--backup-dir`.
  Al llegar al máximo se rechaza la nueva: nunca se borra una copia existente.

**S3.3 · Vida máxima de un cursor** (14)
- Límite total, por ejemplo 5 minutos, además del límite entre peticiones.
- Al vencer se responde con el código 21, como en las transacciones.

## Fase 4 · Disco y motor

**S4.1 · Reserva de espacio libre** (4)
- `min_free_bytes`: por debajo se rechazan las escrituras que añaden datos, y se
  permiten lecturas, borrados y compactación para poder recuperarse.
- Prueba: ampliar `tests/enospc.rs`, que ya cubre el disco lleno.

**S4.2 · Tope de temporales** (16)
- Límite por consulta y global. Al superarlo, la consulta falla con `MemoryLimit`
  y borra sus archivos.

**S4.3 · Cascadas sin recorridos repetidos** (17)
- Usar el índice de la clave foránea o, si no existe, un único recorrido por nivel.
- Prueba: contar filas examinadas, no milisegundos.

**S4.4 · Creación de índices** (15)
- Una construcción a la vez. El permiso `admin` de S1.1 ya limita quién la inicia.

**S4.5 · Medir antes de decidir** (19), (22), (23), (24)
- Ya hay reserva de memoria, commits agrupados, un máximo de 3 s de reintentos y
  rechazo de valores no finitos. Hace falta una prueba de carga hostil para saber
  si basta. Solo se cambia lo que falle.

## Fase 5 · Que no vuelva a romperse

- Pruebas de regresión para lo ya cubierto, del (26) al (30): cliente que no lee,
  expresiones profundas, JSON inválido, tipos erróneos y operaciones fuera de orden.
- Fuzzing del protocolo del sidecar en la ejecución nocturna; hoy se hace del SQL
  y de archivos corruptos.
- Una prueba nocturna con clientes hostiles y legítimos a la vez: los legítimos
  deben seguir recibiendo respuesta.
- Documentar en el manual los permisos, los límites y cómo tratar un `commit` de
  resultado desconocido (25): verificar antes de reintentar.

## Orden de trabajo

Las dos vías avanzan a la vez, porque ambas están en uso.

| Entrega | Sidecar | Extensión embebida |
|---|---|---|
| 1 | Guía de la fase 0, S1.2, S2.2, S2.3 y el plazo por línea de S2.1 | Guía de uso de parámetros; plazo por consulta opcional en Python y C (S3.1) |
| 2 | S1.1, S3.1 y avisos de los cambios de la entrega 3 | S4.1 y S4.2, opcionales |
| 3 | Valores nuevos por defecto de S1.3, S2.1 y S3.1 | S4.3 y S4.4 |
| 4 | S3.2, S3.3, S4.5 y fase 5 | S4.5 y fase 5 |

## Compatibilidad

**Criterio:** actualizar debe bastar para quedar protegido. Nadie tiene que
leer la documentación para descubrir qué parámetros nuevos enviar. Un límite
nuevo se activa solo, con un valor que no afecte a un uso normal; las opciones
son para ajustarlo o quitarlo.

**Se activa directamente**, porque no debería afectar a un cliente legítimo:
freno a la fuerza bruta, 4 KiB antes de autenticar, plazas separadas y plazo
para completar una línea. El límite por IP se entrega desactivado, porque un
proxy agrupa a muchos clientes en una sola dirección.

**Se avisa en una versión y se activa en la siguiente:**

| Cambio | A quién afecta | Cómo volver al comportamiento anterior |
|---|---|---|
| S1.3, rechazar direcciones públicas | Contenedores y servidores que escuchan en `0.0.0.0` | `--allow-insecure-bind` |
| S2.1, cerrar conexiones inactivas | Clientes que no reconectan solos | `--idle-timeout 0` |
| S3.1, máximo de 30 s | Consultas largas legítimas | `--max-statement-timeout 0` |

- Las opciones para volver atrás se aceptan ya en la versión que avisa, para
  poder prepararse antes de actualizar.
- El aviso aparece al arrancar y en el `CHANGELOG`. Solo se muestra si la
  configuración de esa instalación se verá afectada.
- Antes de activar S2.1 hay que probar la reconexión de los clientes de Python,
  `asyncio` y Node.
- El token actual sigue siendo `admin`. Nadie pierde acceso al actualizar.

**Es opcional en la extensión embebida** solo el plazo por consulta: por defecto
podría cortar trabajos por lotes legítimos dentro de una aplicación ajena.

## Comunicación

- Añadir un `SECURITY.md` con un canal privado para avisar de vulnerabilidades y
  las versiones que reciben correcciones.
- Publicar los huecos reproducidos, en especial (8) y (9), junto con la versión
  que los corrige y no antes. **Este plan y `listado.md` los describen: no
  deben subirse a un repositorio público hasta entonces.**

## Cierre

Una tarea se cierra con su prueba en la suite, `bash scripts/acceptance.sh` en
verde y su estado actualizado en `listado.md`.
