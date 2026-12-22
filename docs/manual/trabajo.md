# Trabajo entre CLI y TUI

`poimen work` y `:work` siguen las ejecuciones de [flujos gestionados](../formats/flow.md) del mismo daemon local. Para ver procesos y memoria sigue usando `:tasks`. Los patrones clásicos usan `pattern run`.

## Empezar por CLI

Desde una terminal de operador, abre el directorio del proyecto. Usa un espacio existente de `poimen workspace list`, o crea uno con `poimen workspace new`. Los ejemplos usan `w1`. Sustituye la revisión y el objetivo. Consulta los roles, los proveedores y los datos que recibirán antes de autorizar un lanzamiento. Los proveedores externos pueden consumir cuota. Para practicar sin acceder a una cuenta, configura el [simulador](../formats/flow.md#ejecutar-un-flujo-local) en un entorno aislado.

```sh
poimen pattern plan @tests-first --revision abc -- "Revisar el módulo de pagos"
poimen work submit @tests-first --workspace w1 --revision abc -- "Revisar el módulo de pagos"
poimen work list w1
```

Guarda el campo `uid` del recibo en `RUN`. También puedes usar la ruta de un documento TOML o JSON. El recibo confirma el registro duradero del trabajo. El resultado depende de las entregas y la salida confirmada de cada proceso.

```sh
poimen work show w1 "$RUN"
poimen work wait w1 "$RUN" --timeout-ms 30000
poimen work result w1 "$RUN" verify
```

`wait` termina al encontrar preguntas, una espera del controlador o un estado final. Al cumplirse el plazo devuelve la instantánea con `timed_out=true` y el trabajo sigue. `phase` y `reason` describen la ejecución. `pending` enumera las preguntas abiertas aunque otras ramas sigan trabajando. `answered` conserva las ya resueltas. `nodes` recoge el estado y formato de cada nodo. Pide `result` para un nodo terminado. Comprueba el formato, `input_revision`, `attempt_uid`, `payload` y `sha256`.

## Continuar en la TUI

Abre `poimen tui` y pulsa `Ctrl+\` para entrar en navegación. Escribe `:work w1`. Sin identificador se usa el espacio activo. Se muestran primero los trabajos con preguntas pendientes.

| Acción | Teclas |
| --- | --- |
| Mover la selección | `j`, `k` o flechas |
| Contestar una pregunta marcada con `?` | `a`, redacta una línea y pulsa `Enter`. `Ctrl+u` borra el borrador. `Esc` lo descarta. |
| Leer una respuesta guardada o un resultado terminado | Selecciona la línea con `[Enter]`, pulsa `Enter` y usa `Esc` para volver. |
| Cancelar el trabajo de la fila | `x` y luego `y`. Espera la parada confirmada. |
| Reanudar una ejecución en espera | `r` y luego `y` tras resolver el motivo. |
| Salir de la bandeja | `Esc`. Para desconectar la TUI usa `Ctrl+b` y `d` desde el panel. |

Para iniciar desde el espacio activo usa `:work submit @tests-first abc Revisar pagos`. Revisa directorio, nodos, entradas, límites y roles configurados. Pulsa `y` para enviar o `Esc` para descartar. El daemon vuelve a resolver el proveedor y la política local. Desde la CLI puedes usar `poimen work cancel w1 "$RUN"` o `poimen work resume w1 "$RUN"`.

## Preguntar al operador

Desde un agente de flujo gestionado ejecuta `poimen work ask -- "¿Qué serie uso como referencia?"`. Conserva `question_uid` en `Q` y mantén el proceso abierto. Lee la respuesta desde el mismo panel.

```sh
poimen work question "$POIMEN_WORKSPACE_ID" "$Q" --wait-ms 15000
```

Si `question.phase` es `waiting`, repite la espera. Si es `satisfied`, utiliza `question.answer` como dato y entrega el resultado mediante `poimen pattern submit`. La respuesta no cambia permisos. Cada intento admite una pregunta pendiente y bloquea la entrega mientras esté abierta. El nodo comparte tres rondas con `pattern consult`. Al alcanzar la tercera, el operador también debe reanudar la ejecución. Si el intento falla o el operador cancela el trabajo, la pregunta pendiente queda cancelada.

El operador puede desconectarse y volver después. Para responder desde una terminal de operador, toma `Q` del campo `pending` de `work show`.

```sh
poimen work question w1 "$Q"
poimen work answer w1 "$Q" -- "Usa la serie A"
```

El texto admite una línea de hasta 8192 bytes UTF-8. Evita secretos en argumentos y registros. Un segundo envío con otro identificador no sobrescribe la respuesta. Para repetir una operación tras perder el recibo, proporciona el mismo `--request-id UUIDv7` antes de `--` en el envío original y en el reintento de `submit`, `ask` o `answer`. Una pregunta conserva su identificador al reabrir el cliente. El agente debe seguir activo para recoger la respuesta.

## Contrato y recuperación

Las operaciones usan [control v2](../protocol/schema/README.md). La CLI devuelve JSON y código 0 para un recibo, lectura o espera válida, 1 para un fallo operativo y 2 para uso incorrecto. Actualiza el daemon si falta una capacidad. Las lecturas de v1 permanecen disponibles. Los clientes usan List y Watch y vuelven a listar al caducar un cursor.

SQLite guarda `pattern_questions`, los recursos, el historial y los recibos en la misma transacción. List y Watch exponen la referencia y el estado. El texto se obtiene por separado desde el operador o el panel del intento activo. Al retirar esta versión, termina o cancela primero los trabajos pendientes, conserva una copia coherente del estado con su WAL y evita reconstruir un registro que incluya preguntas con una versión anterior. Los documentos de flujo v1 siguen siendo compatibles.
