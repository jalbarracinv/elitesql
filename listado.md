# 30 cosas que haría un usuario malintencionado para tumbar EliteSQL

Ordenadas de más a menos importante, según el daño que causan, lo fácil que es
hacerlas y la protección que ya existe. La solución de cada una está en
[docs/plan-seguridad-2026-12-21.md](docs/plan-seguridad-2026-12-21.md).

Estado: **abierto** (nada lo frena), **parcial** (hay un límite, pero no basta),
**externo** (depende de la aplicación o del despliegue), **cubierto** (ya hay defensa).

## Críticas

1. Ejecutar `DROP TABLE`, `ALTER TABLE` o borrados masivos, ya que el token compartido no distingue permisos entre clientes. *Parcial: con tokens limitados, sin publicar; quien escribe aún puede borrar filas*
2. Capturar el token en la red, ya que el protocolo no va cifrado, y entrar como cliente legítimo. *Externo*
3. Inyectar SQL a través de una aplicación que concatena texto en lugar de usar parámetros. *Externo*
4. Insertar datos sin límite hasta llenar el disco y hacer fallar las escrituras. *Corregido por defecto salvo cambios de esquema, sin publicar*

## Altas

5. Dejar conexiones autenticadas inactivas para siempre, aprovechando que `--idle-timeout` viene desactivado. *Abierto*
6. Conectarse por TCP sin autenticarse y reconectar cada vez que vence el plazo de 5 s, para ocupar plazas sin tener el token. *Corregido para clientes ya conectados, sin publicar*
7. Abrir conexiones hasta agotar `--max-connections` (128 por defecto) y dejar fuera a los clientes legítimos. *Parcial: hace falta un token*
8. Probar tokens por fuerza bruta contra el puerto TCP. *Corregido, sin publicar*
9. Enviar una petición a medias, sin terminar nunca la línea, para retener hilos. *Corregido, sin publicar*
10. Enviar muchas peticiones a la vez, todas cercanas al límite de 8 MiB, para disparar la memoria. *Corregido, sin publicar*
11. Lanzar joins sobre columnas con valores muy repetidos para generar casi un producto cartesiano y agotar la memoria. *Corregido por consulta, sin publicar*
12. Ocupar todos los turnos de `--max-concurrent-statements` con consultas lentas para que las demás esperen. *Parcial: con `--max-statement-timeout`, sin publicar*
13. Invocar `compact`, `checkpoint` y `backup` en bucle para saturar la E/S y llenar el directorio de copias. *Parcial: exige `admin`, una operación a la vez y `--max-backups`, sin publicar*

## Medias

14. Mantener un cursor abierto, pidiendo un `timeout_ms` enorme, para retener versiones antiguas e impedir su limpieza. *Parcial: con `--max-statement-timeout`, sin publicar*
15. Crear índices vectoriales y de texto repetidamente sobre tablas grandes para consumir CPU, memoria y disco. *Parcial: exige `admin`, sin publicar*
16. Ejecutar ordenaciones masivas sin índice para llenar el disco de temporales. *Corregido por defecto, sin publicar*
17. Borrar filas padre con cascadas enormes para generar transacciones gigantes. *Corregido, sin publicar*
18. Ejecutar en bucle recorridos completos de tabla, con `LIKE '%...%'`, para saturar la CPU. *Parcial*
19. Agotar la memoria reservada a consultas (`--memory-mib`) con muchas consultas pesadas en paralelo. *Parcial*
20. Hacer búsquedas vectoriales con `top_k` y `ef_search` desmesurados para convertir cada una en un recorrido casi completo. *Parcial*
21. Con acceso al servidor, alterar o borrar el WAL, el manifiesto o los segmentos, sustituir una copia de seguridad por otra corrupta, o matar el proceso repetidamente. *Externo*

## Bajas

22. Hacer miles de commits diminutos con durabilidad `safe` para saturar el disco a base de `fsync`. *Parcial*
23. Actualizar sin parar las mismas filas desde muchas conexiones para provocar conflictos y reintentos continuos. *Parcial*
24. Insertar vectores degenerados (idénticos, ceros) o textos con millones de términos únicos para degradar los índices. *Parcial*
25. Cortar la conexión en mitad de un `commit`, una y otra vez, para dejar resultados ambiguos y provocar reintentos duplicados. *Externo*
26. Pedir respuestas grandes y no leerlas, para bloquear al servidor en la escritura. *Cubierto*
27. Enviar expresiones muy anidadas o con decenas de miles de términos para forzar los límites del parser y del planificador. *Cubierto*
28. Enviar JSON malformado, con anidamiento extremo o UTF-8 inválido, buscando un pánico del parser. *Cubierto*
29. Enviar tipos y valores inesperados: números enormes, negativos, campos ausentes, base64 corrupto o vectores de dimensión incorrecta. *Cubierto*
30. Llamar a las operaciones fuera de orden (`commit` sin `begin`, `query_next` sin cursor) buscando estados inconsistentes. *Cubierto*
