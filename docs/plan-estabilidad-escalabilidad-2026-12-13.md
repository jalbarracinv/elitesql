# Plan de estabilidad y escalabilidad, con pruebas (2026-12-13)

Este plan convierte en trabajo la revisión del 13 de diciembre de 2026 sobre
`c811f05` (0.2.0-beta.1). Cada hallazgo tiene un cambio propuesto y las
pruebas que lo demuestran. Ningún hallazgo se da por cerrado sin su prueba en
la suite y sin la verificación de la sección final.

## Reglas del plan

1. **Prueba primero.** Para cada hallazgo se escribe antes la prueba que
   falla (o que cuelga, o que aborta) sobre `main`. Se corrige después. Si la
   prueba no consigue reproducir el fallo, el hallazgo se degrada y se anota
   aquí en lugar de corregirse a ciegas.
2. **Estado de cada hallazgo:**
   - **R**: reproducido en ejecución.
   - **C**: comprobado leyendo el código y sus llamadores.
   - **A**: aportado por una revisión por subsistema, sin contrastar todavía.
     La prueba roja es su verificación.
3. **Nada de tiempos en las aserciones de corrección.** Las pruebas de
   bloqueo usan un vigilante con plazo generoso (ver T0.3). Las de escala usan
   contadores del motor (filas examinadas, bytes escritos, runs) y no
   milisegundos. Los tiempos solo aparecen en las puertas nocturnas.
4. **Producción manda en el orden.** El NAS ejecuta la extensión PyO3
   embebida dentro de uvicorn con un worker, no el sidecar. Lo que afecta al
   motor y a `AsyncEliteSQL` va antes que el sidecar.

## Fase 0 · Infraestructura de pruebas

Sin esto, buena parte de las pruebas de las fases siguientes no puede
escribirse de forma determinista.

### T0.1 · La extensión PyO3 entra en la puerta de aceptación

`crates/elitesql-py` está excluido del workspace y `scripts/acceptance.sh` no
lo compila. Las pruebas nativas de Python se saltan en cada push, pese a que
es la ruta que usa producción.

- `acceptance.sh` compila `crates/elitesql-py` (`cargo build --locked`) y
  copia `lib_native.{so,dylib}` a `bindings/python/elitesql/_native.abi3.so`,
  igual que `build_wheel.sh`.
- Nueva variable `ELITESQL_REQUIRE_NATIVE=1`: con ella, las pruebas que hoy
  hacen `skipTest("_native PyO3 extension not built")` fallan en lugar de
  saltarse. CI y `acceptance.sh` la activan.
- `cargo clippy` y `cargo fmt --check` también sobre `crates/elitesql-py`.
- La misma puerta prueba la ruta `ctypes` (`ELITESQL_USE_CTYPES=1`) con la
  suite de Python, para mantener la paridad.

### T0.2 · Puntos de inyección de fallos

Hoy existen flags `#[cfg(test)]` en `Shared` (por ejemplo
`primary_test_pause_before_manifest`) y `WalWriter::fail_next_sync_for_test`.
Solo sirven para pruebas unitarias dentro del crate. Se amplían en dos
niveles:

- **Unitario (`#[cfg(test)]`, mismo patrón actual).** Nuevos puntos:
  | Punto | Uso |
  |---|---|
  | `checkpoint_test_pause_before_wal_swap` | E02 |
  | `checkpoint_test_fail_old_wal_sync` | E04 |
  | `commit_test_pause_before_group_sync` | E03 |
  | `coordinator_test_panic_in_leader` | E06 |
  | `checkpoint_test_panic_in_job`, `derived_test_panic_in_job` | E06 |
  | `blob_gc_test_fail_ref_lookup` | E05 |
  | `compaction_test_pause_mid_copy`, `compaction_test_fail_mid_copy` | E11, S01, S02 |
  | `vector_merge_test_pause_holding_memory` | E12 |
- **Entre procesos (feature `fault-injection`, desactivada por defecto).**
  Para las pruebas que matan procesos o arrancan el sidecar. Activa la lectura
  de `ELITESQL_FAULT=<nombre>[,<nombre>]` al abrir la base, y en el sidecar
  una operación `__test_panic`. Un binario publicado nunca la incluye: la
  puerta de wheels comprueba que `elitesql serve` rechaza `__test_panic`.

### T0.3 · Utilidades comunes de prueba

`crates/elitesql-core/tests/common/mod.rs`:

- `run_with_deadline(Duration, f)`: ejecuta `f` en un hilo y falla con
  «posible interbloqueo» si no termina. Plazo por defecto 30 s, para no
  producir falsos positivos en CI lenta.
- `run_on_small_stack(bytes, f)`: hilo con pila de 256 KiB, para las pruebas
  de recursión (E01). Python en macOS usa 512 KiB por hilo.
- `Model`: reutilizar el modelo en memoria de `tests/model.rs` para comparar
  el estado final tras operaciones concurrentes.

### T0.4 · Comprobación de orden de cerrojos en debug

Una variable thread-local «este hilo tiene el mutex de commit» se marca en
`lock_commit*` y se limpia al soltar. En builds de debug,
`maintenance_serial.acquire()` bloqueante hace `debug_assert!` de que no está
marcada. Así cualquier sitio nuevo que invierta el orden falla en toda la
suite, no solo en la prueba de E02.

### T0.5 · El test inestable `secondary_runs`

En la ejecución completa del 13 de diciembre, `--test secondary_runs` falló y
pasó (3/3) al repetirlo aislado. No se conservó la salida.

- Reproducir: ejecutar el binario 50 veces en paralelo con carga
  (`cargo test --test secondary_runs` en bucle, junto a la suite completa) y
  guardar la salida.
- Corregir la causa (orden de promoción, temporizador, recurso compartido).
  No marcar como `#[ignore]` ni añadir reintentos.
- Criterio: 200 ejecuciones seguidas sin fallo bajo carga.

### T0.6 · Puertas nocturnas de escala

Nuevo workflow `nightly.yml` (Linux, `ubuntu-24.04`, también lanzable a mano):

- Las pruebas de escala de la fase 3 con `ELITESQL_SCALE=large`. En CI
  normal corren con `ELITESQL_SCALE=small` (tamaños que terminan en segundos).
- `crash_kill` y `crash_stress` con más iteraciones (`ELITESQL_CRASH_ITERS=200`).
- RSS máximo con `/usr/bin/time -v` en los ejemplos de memoria.
- Prueba ENOSPC real sobre un `tmpfs` de tamaño fijo (los runners tienen
  `sudo`).
- Los resultados se guardan como artefacto del workflow, no en el
  repositorio.

## Fase 1 · Estabilidad del motor

### E01 · Una cadena larga de `AND`/`OR` aborta el proceso (R)

`parse_expr`/`parse_and` (`sql/parser.rs:1136-1154`) construyen un árbol
binario de profundidad lineal. `MAX_EXPR_DEPTH` solo cuenta paréntesis y `NOT`.
Todo lo que recorre el árbol es recursivo (`bind_expr`, `resolve_expr`,
`eval_ctx`, `collect_conjuncts`, `explain_expr`, `Clone` y `Drop`).
Reproducido: 15.000 términos `AND` o 20.000 `OR` provocan SIGABRT por
desbordamiento de pila. Las expresiones aritméticas no se encadenan en el
parser, así que el problema se limita a `AND`/`OR`.

**Cambio.**
- `Expr::And(Vec<Expr>)` y `Expr::Or(Vec<Expr>)` n-arios, aplanados al
  parsear. Recorridos iterativos sobre la lista.
- Límite de nodos de expresión por sentencia (por ejemplo 100.000) que
  devuelve `Error::Sql`, como defensa adicional.

**Pruebas** (`tests/sql_deep_expr.rs`, nuevo):
- `long_and_chain_runs_on_small_stack`: con `run_on_small_stack(256 KiB)`,
  100.000 términos en `SELECT`, `UPDATE`, `DELETE` y `EXPLAIN`. Resultado
  correcto, o `Error::Sql` limpio si se supera el límite de nodos.
- Variantes para `OR`, mezcla `AND`/`OR` con paréntesis y lista `IN` de
  100.000 valores.
- Ejecutar cada sentencia dos veces, para pasar por la caché de parseo
  (`Clone`) y por el `Drop` del árbol.
- `node_limit_is_a_clean_error`: superar el límite da `Error::Sql` con
  mensaje claro.
- `sql_fuzz.rs`: longitudes aleatorias de 1 a 200.000 en el generador.
- Sidecar (`serve_tcp.rs`): una petición cercana a 8 MiB con una cadena `OR`
  recibe error o resultado, y `ping` responde después.
- Python (`test_native_and_async.py`): la misma consulta desde un hilo con
  `threading.stack_size(512 * 1024)`.

### E02 · Interbloqueo entre un commit y el checkpoint (C)

En la ruta de presión dura (`db/commit.rs:1410-1413`), el commit llama a
`acquire_frozen_lease` bloqueante con el mutex de commit tomado. El checkpoint
en curso tiene el turno de mantenimiento y necesita el mutex de commit para el
cambio de WAL (`db/maintenance.rs:510`). Dos revisiones independientes
llegaron a la misma traza.

**Cambio.**
- Comprobar `index.frozen.is_some()` y el checkpoint en curso antes de la rama
  de índices derivados.
- Usar `try_acquire_frozen_lease`. Si no hay turno: soltar el mutex, esperar
  al trabajo en curso y `continue`.
- Aplicar lo mismo en `commit.rs:768` y `commit.rs:1428`.

**Pruebas:**
- Unitaria en `db.rs`, `commit_under_index_pressure_does_not_deadlock_with_checkpoint`:
  1. Tabla con índice secundario; pools pequeños.
  2. Lanzar un checkpoint en segundo plano y pausarlo con
     `checkpoint_test_pause_before_wal_swap`.
  3. Desde otro hilo, un commit que supere el pool de deltas.
  4. Liberar la pausa. `run_with_deadline` exige que ambos terminen.
- La comprobación de T0.4 activa en toda la suite.
- Estrés en `tests/background_checkpoint.rs`: ocho escritores, índices
  secundario, de texto y vectorial, `index_delta_pool_bytes` de 1 MiB y
  `memtable_max_bytes` de 64 KiB, durante 20 s bajo `run_with_deadline`.
  Estado final igual al modelo.

### E03 · El bloqueo tras un `fsync` fallido tiene una ventana (C)

`ensure_canonical_writable` se comprueba una sola vez, antes de encolar
(`commit.rs:137`). `WalWriter::sync_data` no marca el escritor como inválido
(`wal.rs:567`). Un commit ya encolado en el mutex puede escribir detrás del
fallo y recibir `Ok` cuando el segundo `fsync` tiene éxito (en Linux el error
se informa una sola vez).

**Cambio.**
- `sync_data` pone `poisoned` en el escritor al fallar; `append_*` se niega
  después.
- El bloqueo de escrituras se marca antes de soltar el mutex de commit.
- `ensure_canonical_writable` se vuelve a comprobar con el mutex tomado,
  justo antes de escribir en el WAL.

**Pruebas:**
- Unitaria en `wal.rs`, `sync_failure_poisons_writer`: tras
  `fail_next_sync_for_test` y un `sync_data` fallido, el siguiente `append`
  devuelve error.
- Unitaria en `db.rs`, `queued_commit_after_sync_failure_is_refused`:
  1. Modo `Safe`. El commit A falla al sincronizar.
  2. El commit B ya está encolado (garantizado con
     `commit_test_pause_before_group_sync`).
  3. B nunca recibe `Ok`: recibe `CommitUnknown` o el error de bloqueo.
  4. Al reabrir, la cadena de WAL es válida y `check()` pasa.
- La misma prueba en modo `Balanced`, con el fallo en el temporizador.

### E04 · El `fsync` fallido del WAL antiguo en la rotación no bloquea (C)

En `db/maintenance.rs:552-556`, con el escritor ya cambiado al sucesor, un
fallo de `old_wal.sync_data()` solo descongela y devuelve `Io`. En `Balanced`
o `Fast`, una caída posterior deja un WAL antiguo incompleto seguido de un
sucesor con commits, y `validate_wal_chain` rechaza la base.

**Cambio.** Llamar a `fence_after_wal_sync_failure`, como hacen el
temporizador y la ruta de commit.

**Pruebas:**
- Unitaria, `old_wal_sync_failure_during_rotation_fences_writes`: modo
  `Balanced`, `checkpoint_test_fail_old_wal_sync`. El checkpoint devuelve
  error y los commits siguientes devuelven el error de bloqueo.
- Entre procesos (`tests/crash_kill.rs`, con `fault-injection`): un worker
  con `ELITESQL_FAULT=old_wal_sync_once` sigue intentando escribir. Se mata
  con SIGKILL. La base reabre y `check()` pasa.

### E05 · La limpieza de blobs borra un blob si falla la búsqueda (C)

`db.rs:10076-10088` trata un error de `visit_key` como «sin referencias»
(`unwrap_or(false)`) y `gc_blob_files` borra un blob vivo.

**Cambio.** Ante el primer error, abortar esa pasada de limpieza sin borrar
nada, y registrar el error en `maintenance_stats`.

**Pruebas:**
- Unitaria, `blob_gc_lookup_error_keeps_blobs`: registros con blobs (valores
  por encima del umbral de troceado), compactación con
  `blob_gc_test_fail_ref_lookup`. Todos los blobs siguen legibles, `check()`
  pasa y las estadísticas muestran la pasada abortada.
- Regresión, `blob_gc_still_removes_unreferenced_blobs`: sin el fallo, los
  blobs huérfanos se borran.

### E06 · Un pánico cuelga el sistema en vez de fallar limpio (C/A)

- **Coordinador y grupo de sync (C).** `coordinate_commit`
  (`commit.rs:441-482`) y `WalSyncGroup::wait` (`db.rs:3349`) no tienen guarda
  de desenrollado. Si el líder entra en pánico, los seguidores esperan para
  siempre.
- **Workers (A).** El `catch_unwind` del worker de checkpoint envuelve el
  bucle entero (`db.rs:4553-4566`): el hilo muere y no se relanza.
  `schedule_frozen_checkpoint` falla el envío y devuelve `Ok(false)`, así que
  `Db::checkpoint()` devuelve `Ok(())` sin hacer nada.
- **Cerrojos envenenados (C).** El cerrojo de estado es un `RwLock` de std con
  `.unwrap()` en cada sitio, así que un pánico con el cerrojo tomado convierte
  cada operación posterior en otro pánico.
- **Contabilidad (A).** Al descongelar tras un checkpoint fallido no se
  restaura `cs.memtable_bytes` (`db/maintenance.rs:215`), y el siguiente
  intento se retrasa otro `memtable_max_bytes`.

**Cambio.**
1. Guarda RAII en el coordinador y en el grupo de sync: al desenrollar,
   completa a todos los miembros con error, reinicia `active` y bloquea las
   escrituras (el estado es desconocido; exige reabrir).
2. Ayudantes `state_read()`/`state_write()` que convierten el envenenamiento
   en bloqueo de escrituras más `Error`, en lugar de `.unwrap()`. Una
   comprobación en `acceptance.sh` impide reintroducir
   `state.(read|write)().unwrap()`.
3. `ProbedWriteGuard::drop` no publica la vista si `std::thread::panicking()`.
4. `catch_unwind` por trabajo en cada worker. Si un worker muere, el estado
   queda marcado; `checkpoint()` devuelve error o hace el checkpoint de forma
   síncrona, nunca `Ok` sin hacer nada.
5. `maintenance_stats` guarda el texto real del último error y un contador de
   fallos consecutivos; reintento con espera creciente.
6. Al descongelar se restaura `memtable_bytes`. Los errores de limpieza
   posteriores a una publicación correcta no se propagan como fallo.

**Pruebas** (unitarias en `db.rs`, salvo indicación):
- `leader_panic_completes_followers_with_error`: diez hilos en commits
  coordinados; el líder entra en pánico (`coordinator_test_panic_in_leader`).
  Todos vuelven con error bajo `run_with_deadline`. Tras reabrir, `check()`
  pasa y cada commit está entero o ausente.
- `sync_group_leader_panic_does_not_hang_maintenance`: lo mismo en `Balanced`,
  y después `Db::drop` termina dentro del plazo.
- `checkpoint_worker_panic_is_reported`: con `checkpoint_test_panic_in_job`,
  `db.checkpoint()` devuelve error o completa de verdad (el WAL se acorta).
  Las estadísticas contienen el mensaje.
- `derived_worker_panic_does_not_fail_unrelated_commits`.
- `poisoned_state_lock_fences_instead_of_panicking`: provocar el pánico con
  el cerrojo de estado tomado (punto en el worker vectorial). Las operaciones
  siguientes devuelven `Error`, ninguna entra en pánico.
- `failed_checkpoint_keeps_soft_trigger`: un fallo inyectado y, en cuanto se
  supera el umbral otra vez, se programa un nuevo intento (por contador, no
  tras otros 64 MiB).

### E07 · Sucesores de WAL vacíos tras una recuperación (A)

Al truncar un WAL incompleto que tenía sucesores reservados vacíos,
`cleanup_orphans` no los borra. Cada checkpoint posterior choca con
`AlreadyExists` en `create_new` y falla hasta una segunda reapertura.

**Cambio.** Al cortar por cola incompleta, borrar los sucesores vacíos y
sincronizar el directorio, o hacer que el checkpoint adopte un sucesor vacío
existente.

**Prueba.** Ampliar
`torn_wal_before_empty_reserved_successors_is_recoverable`
(`tests/integrity_regressions.rs:982`): tras reabrir, insertar,
`db.checkpoint()` con éxito, ingerir más allá del umbral y comprobar que el
checkpoint en segundo plano no registra fallos. Reabrir otra vez y `check()`.

### E08 · La recuperación puede negarse a abrir por memoria (A)

En ejecución, una generación congelada sale del pool de deltas, así que lo
pendiente de checkpoint puede llegar a unas dos veces el pool. Al abrir se
reproduce todo el WAL en un solo delta y se falla con `MemoryLimit` si no
cabe (`db.rs:5462-5486`).

**Cambio.** Hacer checkpoint durante la recuperación cada vez que el delta
reproducido cruce el umbral.

**Prueba** (`tests/crash_kill.rs`): un worker con pools pequeños ingiere
mientras un checkpoint lento está en curso (`ELITESQL_FAULT=slow_checkpoint`).
Se mata con SIGKILL. La base reabre con las mismas opciones, contiene todo lo
confirmado y `check()` pasa.

### E09 · Restos en disco tras fallos (A)

- Una compactación que falla deja su segmento parcial, que puede ocupar
  decenas de GB (`db.rs:9768`), sin limpieza hasta la siguiente apertura.
- Ninguna apertura limpia `indexes/tmp/paged-*.run`, `query-*.run`,
  `blob-gc.refs.tmp` ni `*.bulk.tmp`, ni un `spill_directory` propio.
- No hay comprobación de espacio libre antes de compactar.

**Cambio.** Guarda RAII que borra la salida parcial; limpieza de esos
patrones al abrir en escritura; comprobación con `statvfs` antes de compactar.

**Pruebas:**
- `failed_compaction_leaves_no_partial_segment`: con
  `compaction_test_fail_mid_copy`, el listado de `segments/` es igual al de
  antes.
- `open_sweeps_stale_temporary_files`: crear a mano un fichero de cada patrón,
  abrir y comprobar que desaparecen. Los ficheros de la base no se tocan.
- `compaction_refuses_without_free_space`: con el espacio libre simulado bajo,
  la compactación devuelve error sin escribir.
- Nocturna: ENOSPC real en un `tmpfs` de 64 MiB. La base sigue legible,
  libera el espacio de la compactación fallida y vuelve a escribir cuando hay
  sitio.

### E10 · Mantenimiento explícito espera al pool con el mutex de commit (A)

`acquire_maintenance_memory` (`db.rs:9634-9645`) espera a que el pool quede a
cero con el mutex de commit tomado. Una fusión vectorial larga bloquea así
todos los commits mientras se pide un `checkpoint()` o una DDL.

**Cambio.** Obtener la memoria antes del mutex y revalidar después.

**Prueba.** `explicit_checkpoint_during_vector_merge_does_not_stall_commits`:
fusión pausada con `vector_merge_test_pause_holding_memory`; `checkpoint()`
desde un hilo. Los commits de un tercer hilo siguen avanzando (contador de
commits confirmados crece durante la pausa).

## Fase 2 · Clientes y sidecar

### E11 · `AsyncSidecarClient` se bloquea al reconectar por TCP (C)

`connect()` se autentica con `_call`, que vuelve a pedir el `asyncio.Lock` ya
tomado por `_exchange` (`aio.py:269`, `aio.py:290-298`). Una cancelación a
mitad de petición deja la respuesta sin leer, y los `__aenter__` de cursor y
transacción no sueltan el lock con `CancelledError`.

**Cambio.**
- Autenticar con `_exchange` directamente.
- Capturar `BaseException` en `_exchange`, cerrar el transporte y relanzar.
- `try/finally` en ambos `__aenter__`.
- Decidir la política de reconexión (ver «Decisiones») y documentarla igual
  en el cliente síncrono y en el asíncrono.

**Pruebas** (`bindings/python/tests/test_native_and_async.py`, todas bajo
`asyncio.wait_for` de 10 s):
- `test_async_tcp_lazy_connect_with_token`: primera llamada sin `connect()`.
- `test_async_tcp_after_server_restart`: tras reiniciar el sidecar en el
  mismo puerto, la siguiente llamada reconecta o da `IO` enseguida.
- Con un servidor falso en asyncio que retrasa las respuestas:
  - `test_cancel_mid_request_does_not_cross_responses`: se cancela una
    petición; la siguiente recibe su propia respuesta o un error `IO`, nunca
    la de otra.
  - `test_cancel_during_begin_releases_lock`.
- `test_id_less_error_line_is_reported_as_server_error`.

### E12 · `AsyncEliteSQL` embebido (producción)

Comparte el executor por defecto del loop (`asyncio.to_thread`) con la
aplicación y con `getaddrinfo`.

**Cambio.** Parámetro opcional para un `ThreadPoolExecutor` propio.

**Pruebas:**
- `test_async_embedded_uses_given_executor`.
- `test_async_embedded_under_cancellation`: cancelar tareas a mitad de
  `query`; la base sigue usable y las transacciones canceladas no quedan
  abiertas.
- `test_native_close_with_live_snapshot`: `close()` con un `NativeSnapshot`
  vivo espera o da error, igual que la ruta `ctypes`. Tras cerrar, otro
  proceso puede abrir la base.
- `test_fork_after_open_is_detected`: tras `os.fork()`, usar en el hijo un
  `EliteSQL` o `SidecarClient` creado en el padre da un error claro (o, en el
  cliente sidecar, una conexión nueva).

### E13 · Robustez del sidecar (C/A)

- El contador de conexiones solo baja en retorno normal (`serve.rs:433`).
- Una base bloqueada sigue sirviéndose y `ping` responde «pong».
- Un error en `accept` (EMFILE) gira al 100 % de CPU.
- Un cliente rechazado que gotea bytes retiene el bucle de aceptación.
- Sin `TCP_NODELAY` ni keepalive en el servidor; sin tiempo de inactividad.
- Una transacción inactiva cierra la conexión en silencio en vez de
  responder el código 21, y el cliente síncrono queda roto.
- «Demasiadas conexiones» se envía con el código de autenticación y sin `id`.

**Cambio.**
- Guarda RAII del contador; `catch_unwind` por conexión.
- Operación `health` y campos `writable`/`fenced` en `stats`.
- Opción `--exit-on-fence` (salir con código distinto de cero para que el
  supervisor reinicie).
- Espera breve tras errores de `accept`; `thread::Builder` en vez de
  `thread::spawn`; comprobar `RLIMIT_NOFILE` al arrancar; drenaje del rechazo
  acotado en total.
- `set_nodelay(true)` y keepalive; `--idle-timeout`.
- Al vencer una transacción inactiva: rollback, mantener la conexión y
  responder 21 a la siguiente petición. El cliente trata el `rollback`
  posterior como no-op y `run_transaction` reintenta el 21.
- Código propio y seguro de reintentar para «demasiadas conexiones».

**Pruebas** (`crates/elitesql-cli/tests/serve_robustness.rs`, nuevo; las de
pánico y bloqueo con `fault-injection`):
- `handler_panic_does_not_leak_slots`: `--max-connections 2`, cinco
  `__test_panic`, y después dos clientes conectan.
- `fenced_db_reports_unhealthy`: `ELITESQL_FAULT=wal_sync_once`; el insert
  devuelve 17, `health` informa `fenced`, y con `--exit-on-fence` el proceso
  sale con código distinto de cero en menos de 5 s. `check()` pasa después.
- `accept_errors_do_not_spin`: arrancar con `ulimit -n 32` y abrir 40
  conexiones. El tiempo de CPU del servidor en 2 s es menor de 0,5 s y el
  log está acotado.
- `slow_refused_client_does_not_block_accept`.
- `idle_txn_expiry_answers_21_and_keeps_connection`, con un plazo de
  transacción configurable solo para pruebas (300 ms).
- `too_many_connections_has_its_own_code`.
- Python: `test_rollback_after_21_is_noop` y
  `test_run_transaction_retries_21`.

### E14 · Versiones y empaquetado

- `crates/elitesql-py/Cargo.toml` fija la versión a mano: pasarla a
  `version.workspace` no es posible porque está excluido; añadir una
  comprobación en `acceptance.sh` de que coincide con el workspace, con
  `pyproject.toml` y con `package.json`.
- El cargador `ctypes` acepta cualquier `libelitesql`, incluso de
  `target/debug`: comprobar `elitesql_version()` contra el paquete.

**Pruebas:** la comprobación de versiones en `acceptance.sh` y
`test_ctypes_rejects_mismatched_library`.

## Fase 3 · Escalabilidad

Son rediseños. Cada uno empieza por una prueba de escala que mide con
contadores del motor el comportamiento actual, y fija el umbral después de
esa medición.

### S01 · La compactación reescribe toda la base con el mutex de commit (C)

`rewrite_segments_shared` toma el mutex de commit (`db.rs:9731`) y lo
mantiene durante toda la reescritura. `auto_compaction_needed` se dispara con
64 segmentos aunque no haya nada que recuperar (`db.rs:11353`).

**Cambio.**
- Fusiones parciales por tamaño (segmentos pequeños adyacentes), con tamaño
  máximo de segmento.
- Copia contra una versión fijada sin el mutex; recuperar los cambios
  posteriores y tomar el mutex solo para el intercambio final, como ya hace el
  checkpoint congelado.
- El disparador por número de segmentos solo fusiona los pequeños.
- Cerrar la base cancela la compactación pendiente.
- El destino de `Db::backup` sin compactación automática.

**Pruebas:**
- `compaction_does_not_block_commits`: compactación pausada a mitad de copia;
  los commits de otro hilo siguen confirmándose durante la pausa.
- `writes_during_compaction_are_preserved`: escritores que actualizan y
  borran durante la compactación; estado final igual al modelo; `check()`
  pasa.
- En `crash_kill.rs`: SIGKILL durante la compactación; reabre coherente.
- `segment_count_trigger_merges_only_small_segments`: base de solo
  inserciones con 100 segmentos. Los bytes escritos por la compactación
  (nuevo contador) son proporcionales a lo fusionado, no al total.
- `drop_with_queued_compaction_returns_promptly`.
- `backup_target_does_not_auto_compact`.
- Nocturna: amplificación de escritura (bytes escritos / bytes ingeridos) en
  una ingesta de solo inserciones de 2 GB, por debajo de un umbral fijado tras
  medir.

### S02 · La compactación reconstruye índices vectoriales y BM25 (C)

`rewrite_segments_shared` vacía `st.vector` y `st.text` y los reconstruye
incluso en una compactación sin DDL (`db.rs:10021-10047`). Mientras tanto las
búsquedas fallan. Si el grafo vectorial no cabe en el pool de mantenimiento,
la reconstrucción falla y bloquea las escrituras.

**Cambio.**
- Conservar los runs (indexados por id) en una compactación sin DDL.
- Cuando haga falta reconstruir: construir aparte, por bloques acotados, e
  intercambiar al final.
- Un fallo de reconstrucción marca el índice como desactualizado y se
  reintenta; no bloquea las escrituras.

**Pruebas:**
- `plain_compaction_preserves_vector_and_text_runs`: los runs de `vectors/` y
  `*.tidx.run` son los mismos antes y después, y los resultados de búsqueda
  son idénticos.
- `search_during_compaction_never_reports_missing_index`: un hilo busca sin
  pausa durante la compactación; ningún error.
- `oversized_vector_rebuild_does_not_fence`: pool de mantenimiento de 4 MiB,
  20.000 vectores de dimensión 128 y una DDL que obliga a reconstruir. Las
  escrituras siguen funcionando.
- Recall@10 tras compactar no baja más de 0,01 respecto a antes.

### S03 · `UPDATE`, `DELETE`, SQL transaccional y joins en memoria (C/A)

`fetch_table` con `TableDriver::Scan` usa `scan_unbudgeted`, que materializa
toda la tabla (`sql/exec.rs:1752`). Lo usan `UPDATE`, `DELETE` y todo el SQL
dentro de una transacción. Los joins generales y los que llevan agregados
mantienen entrada y salida completas en memoria, y sus bucles no comprueban
los plazos de `QueryControl`.

**Cambio.**
- `UPDATE` y `DELETE` sobre el visitador por lotes, guardando solo ids y
  parches, con reserva de memoria a medida que crecen.
- `SELECT` transaccional con la ruta en streaming, `SpillSorter` y `LIMIT`
  empujado hacia abajo.
- Joins como iteradores que alimentan el agregado o el `SpillSorter`;
  `check_current()` en los bucles de sondeo.

**Pruebas** (`tests/query_memory.rs`):
- `delete_large_table_under_small_budget` y su equivalente con `UPDATE`:
  500.000 filas, `query_working_bytes` de 1 MiB. Resultado correcto y el
  mayor búfer estimado por debajo del presupuesto.
- `txn_select_order_by_limit_spills`.
- `join_count_under_small_budget`.
- `join_respects_deadline`: clave sesgada de 3.000 × 3.000 con plazo de
  50 ms; error de plazo, no cuelgue.
- `tests/sql_differential.rs` (nuevo): `UPDATE`, `DELETE` y joins aleatorios
  contra SQLite (`rusqlite` ya es dependencia de desarrollo).
- Nocturna: RSS máximo de un `DELETE` sobre 5 millones de filas.

### S04 · Los índices vectoriales no escalan (A)

- Las fusiones de runs están limitadas a medio pool de mantenimiento
  (`db.rs:12431`); el número de runs, y el coste de cada búsqueda, crece
  linealmente.
- Sin disparador por proporción de nodos borrados.
- `CREATE VECTOR INDEX` construye el grafo entero en memoria con los
  cerrojos de commit y estado tomados, y falla con `MemoryLimit` en tablas
  medianas.
- La búsqueda con filtro selectivo repite búsquedas casi completas, no
  respeta plazos y puede devolver menos de `top_k` sin avisar.
- El modo `Async` toma el cerrojo de estado en escritura por cada vector
  (`db.rs:4341`).

**Cambio.**
- Fusión en disco; reescritura de un run por proporción de borrados.
- Creación de índice desde una instantánea sin cerrojos, volcando runs
  mapeados por bloques, y publicación breve al final.
- Búsqueda filtrada: si el filtro tiene índice, obtener los ids primero y
  calcular distancias exactas si el conjunto es pequeño; conservar
  candidatos entre rondas; `check_current()`; indicador `truncated`.
- Worker asíncrono con cerrojo de lectura y por lotes.

**Pruebas** (`tests/vector.rs` y `tests/vector_persist.rs`):
- `vector_run_count_stays_logarithmic`: 200.000 vectores de dimensión 32 con
  un pool de mantenimiento de 8 MiB. El número de runs (nuevo campo en las
  estadísticas) queda por debajo de un límite logarítmico.
- `dead_ratio_triggers_run_rewrite`.
- `create_vector_index_on_large_table`: 100.000 filas con pool de 8 MiB;
  termina bien y los commits concurrentes siguen confirmándose.
- `filtered_search_returns_all_matches_when_fewer_than_top_k`: filtro que
  coincide con 50 filas indexadas; devuelve exactamente esas 50 frente a la
  fuerza bruta, `truncated = false`.
- `filtered_search_respects_deadline`.
- Nocturna: recall@10 ≥ 0,95 con 200.000 vectores de dimensión 768.

### S05 · BM25 con términos comunes (A)

La ruta en streaming (`db.rs:7220-7233`) recorre las listas de postings dos
veces con el índice de texto en lectura, reserva un `String` por posting y
no comprueba plazos.

**Cambio.** Frecuencia de documento por término en los metadatos del run;
ids prestados; `check_current()` cada N postings; filtros validados fuera del
cerrojo.

**Pruebas:**
- `common_term_search_does_not_block_commits`: un término presente en
  500.000 documentos; los commits siguen confirmándose durante la búsqueda.
- `common_term_search_respects_deadline`.
- Puntuación igual a un BM25 de fuerza bruta en un corpus pequeño.

### S06 · El planificador solo usa igualdad sobre una columna (A)

`table_driver_at` (`sql/planner.rs:155-228`) solo considera `col = valor` e
índices de una columna. `IN`, `OR` y los índices compuestos acaban en
recorrido completo.

**Cambio.** Conductores `IdSet` y `EqualitySet` para `IN` sobre el id o una
columna indexada; prefijo de igualdad sobre índices compuestos; `IN` grande
con tabla hash.

**Pruebas:**
- `tests/sql_explain.rs`: `in_list_on_id_uses_point_lookups`,
  `in_list_on_indexed_column`, `compound_index_equality_driver`.
- Con un nuevo contador de filas examinadas: un `IN` de 1.000 ids sobre un
  millón de filas examina del orden de 1.000.
- Diferencial contra SQLite para `IN` con `NULL`, duplicados y lista vacía.

### S07 · Abrir la base es O(datos) y restaurar necesita RAM (A)

Cada apertura valida el CRC de todos los segmentos y recorre todas las
versiones para la deuda de compactación. `check` lee cada segmento entero en
memoria, y `restore` llama a `check`.

**Cambio.**
- Persistir la deuda de compactación en el manifiesto.
- Marca «verificado hasta» para no revalidar segmentos ya comprobados,
  con un scrub en segundo plano (ver «Decisiones»).
- `check`, `restore` y `repair` en streaming con `visit_segment`.

**Pruebas:**
- `reopen_validates_only_new_segments`: contador de bytes validados al abrir.
- `corruption_in_verified_segment_is_detected`: alterar un byte de un
  segmento ya verificado; la lectura afectada da `Error::Corrupt` y el scrub
  lo informa.
- Nocturna: `restore` de una base con un segmento de 2 GB con RSS máximo
  acotado.

## Cambios sin prueba nueva

Cubiertos por la suite existente y por la medición de rendimiento:

- Quitar el `refresh_previous` duplicado bajo el mutex de commit
  (`db/maintenance.rs:534`).
- El aviso de `fetch_update` obsoleto en `db/commit.rs:501`.
- Sacar `benchmark-results/` (unos 150 MB) del repositorio a un artefacto
  externo o a Git LFS. Afecta al historial; se hace solo con tu decisión.

## Decisiones pendientes

1. **Reconexión de los clientes sidecar.** El manual dice que no reconectan
   solos; el cliente asíncrono lo hace a medias. Propuesta: reconectar solo
   si no hay transacción, cursor ni petición en vuelo.
2. **Pánico en el sidecar.** Propuesta: salir con código distinto de cero
   para que el supervisor reinicie y la recuperación corra, en lugar de seguir
   sirviendo.
3. **Verificación de segmentos al abrir (S07).** Hoy toda corrupción en
   segmentos antiguos se detecta al abrir. Con la marca «verificado hasta» se
   detectaría al leer o en el scrub. Es un cambio de garantía.
4. **Política tras un pánico interno del motor (E06).** Propuesta: bloquear
   las escrituras y exigir reabrir, igual que tras un `fsync` fallido.

## Orden de ejecución

| Paso | Contenido | Motivo |
|---|---|---|
| 1 | Fase 0 completa | Sin ella no hay pruebas deterministas |
| 2 | E05, E01, E03, E04 | Cambios pequeños con riesgo alto |
| 3 | E02, E06 | Interbloqueos y pánicos |
| 4 | E11, E12 | Afectan a la ruta de producción en Python |
| 5 | E07–E10 | Recuperación y restos en disco |
| 6 | E13, E14 | Sidecar y empaquetado |
| 7 | S02, S01 | Los primeros límites de tamaño en aparecer |
| 8 | S03, S04, S05, S06, S07 | Rediseños de consulta e índices |

Cada paso se entrega como un cambio revisable por separado, con su prueba roja
en `main` y verde con el cambio.

## Verificación de cada paso

- `bash scripts/acceptance.sh` limpio, con la extensión PyO3 incluida
  (`ELITESQL_REQUIRE_NATIVE=1`).
- `cargo test --workspace --features fault-injection`.
- La prueba nueva falla en `main` y pasa con el cambio. Se anota aquí el
  commit en que falla.
- Para los pasos 7 y 8: puerta nocturna y comparación de rendimiento con
  `examples/audit_performance.rs` frente a la base, como en revisiones
  anteriores. Toda regresión se registra en este documento.
- Antes de desplegar en el NAS: ensayo sobre una copia de la base de
  producción y `elitesql check` limpio.

## Estado de ejecución (2026-12-13)

«Rojo comprobado» significa que el test se ejecutó con la corrección
desactivada y falló.

| Punto | Estado | Tests principales | Rojo comprobado |
|---|---|---|---|
| T0.1 | Hecho | `acceptance.sh`, `_support.require` | — |
| T0.2 | Hecho: `fault.rs`, feature `fault-injection`, `ELITESQL_FAULT` | — | — |
| T0.3 | Hecho: `tests/common/mod.rs` | — | — |
| T0.4 | Hecho: `assert_commit_not_held` | Detectó dos tests con el orden invertido | Sí |
| T0.5 | Hecho: la causa era una aserción de tiempos en `churn_on_one_key_does_not_accumulate_tombstones`; ahora mide el delta del índice | `secondary_runs` | — |
| T0.6 | Hecho: `nightly.yml`, `examples/write_rss.rs`, `tests/enospc.rs` | ENOSPC probado en local con una imagen de 64 MiB | — |
| E01 | Hecho | `tests/sql_deep_expr.rs` | Reproducido antes (SIGABRT) |
| E02 | Hecho | `commit_under_index_pressure_does_not_deadlock_with_checkpoint` | Sí (colgado 60 s) |
| E03 | Hecho | `wal_sync_failure_poisons_the_writer`, `queued_commit_after_a_sync_failure_is_refused`, `balanced_timer_sync_failure_poisons_the_writer` | Sí |
| E04 | Hecho | `old_wal_sync_failure_during_rotation_fences_writes`; `fault_crash` como guarda | Sí (unitario). El de proceso no puede discriminar: un SIGKILL conserva la caché de páginas |
| E05 | Hecho | `blob_gc_lookup_error_keeps_every_blob` | Sí |
| E06 | Hecho | 8 tests en `db/stability_tests.rs` | Parcial: E06 se validó por diseño de los tests (cuelgue o pánico sin la corrección) |
| E07 | Hecho (adopta los sucesores vacíos en lugar de borrarlos: el manifiesto puede exigirlos) | `torn_wal_before_empty_reserved_successors_is_recoverable` | Sí |
| E08 | Hecho | `writable_open_over_the_pool_consolidates_instead_of_refusing`, `crash_during_a_slow_checkpoint_reopens_within_the_same_pool` | Sí |
| E09 | Hecho | 4 tests + `enospc.rs` | Sí |
| E10 | Hecho (mismo cambio de orden que E02) | `explicit_maintenance_waiting_for_memory_does_not_stall_commits` | Sí |
| E11 | Hecho | `test_sidecar_resilience.py` | Sí (4 de 5 contra `HEAD`) |
| E12 | Hecho | `test_embedded_resilience.py` | Sí (4 de 5 contra `HEAD`) |
| E13 | Hecho | `serve_robustness.rs`, tests de `test_params.py` | — (funciones nuevas) |
| E14 | Hecho | `check-versions.sh`, `LibraryVersionTests` | — |
| S01 | Parcial: disparador por número acotado, cancelación al cerrar, backup sin compactación | `insert_only_database_past_the_rewrite_size_is_not_rewritten_by_count`, `closing_cancels_a_running_automatic_compaction` | — |
| S02 | Hecho | `plain_compaction_keeps_vector_and_text_indexes`, `searches_keep_working_during_a_compaction`, `vector_indexes_larger_than_the_maintenance_pool_build_as_runs` | Sí |
| S03 | Parcial: `UPDATE`/`DELETE` en streaming, plazos en joins | `tests/sql_write_scale.rs`, heap −25 % (`write_rss`, 300.000 filas) | Sí (join) |
| S04 | Parcial: construcción por runs acotados, worker asíncrono con lectura, plazo en búsqueda filtrada | `search_limits.rs`, `vector_worker_panic_is_contained` | Sí (plazo) |
| S05 | Parcial: plazos en BM25 | `a_common_term_search_honours_the_deadline` | Sí |
| S06 | Parcial: `id IN (...)` | `tests/sql_in_list.rs` | — |
| S07 | Pendiente | — | — |

### Pendiente

- **S01:** sacar la copia de la compactación de debajo del mutex de commit
  (copia sobre una versión fijada y recuperación de lo posterior). Toca a la
  vez recuperación, MVCC y manifiestos; merece un cambio propio con pruebas de
  modelo concurrentes y de caída.
- **S03:** `SELECT` dentro de transacciones y joins generales todavía
  materializan.
- **S04:** fusión de runs vectoriales en disco, disparador por borrados,
  prefiltrado por índice en la búsqueda filtrada, indicador `truncated`, y
  crear el índice sin bloquear los commits.
- **S05:** frecuencia de documento en los metadatos del run (cambio de
  formato) y validar filtros fuera del cerrojo.
- **S06:** `IN` sobre columnas indexadas (el cursor por un único id no basta)
  y conductor por prefijo de índices compuestos.
- **S07:** requiere la decisión 3 (dejar de validar todos los segmentos al
  abrir) y un cambio de formato del manifiesto para persistir la deuda.

### Decisiones aplicadas

1. Reconexión: los clientes reconectan en la siguiente llamada salvo con una
   transacción o cursor en curso.
2. Pánico en el sidecar: sale con código distinto de cero.
3. Verificación de segmentos al abrir: **sin aplicar**, pendiente de decisión.
4. Pánico interno del motor: bloquea las escrituras hasta reabrir.
