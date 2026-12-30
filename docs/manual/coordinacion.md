# Coordinar agentes desde la CLI o MCP

Abre `poimen tui` y deja el daemon activo. El ejemplo usa tres paneles del mismo espacio.
En otra terminal, con `poimen` en `PATH`, ejecuta las dos órdenes siguientes desde
la carpeta del proyecto. Usa nombres libres.

```bash
poimen spawn brain --vendor simulator --command /bin/sh --name guia --no-worktree
poimen agent start --name revision -- /bin/sh
```

El primer panel es una shell con el rol de coordinación y proveedor simulado.
El segundo puede conversar y entregar resultados. Los hijos de la primera shell
usan el simulador, sin consumir cuota de un modelo.

## Asignar y recibir una tarea

En el panel `guia` ejecuta lo siguiente.

```bash
poimen agent coord identity
poimen agent coord list
poimen agent coord send --target revision --kind brief --payload "Confirma la revisión con la clave rev-41"
```

En `revision` consulta el buzón. Cambia `m1` por el identificador de tu mensaje.
Confirma su procesamiento y entrega la respuesta con la misma clave.

```bash
poimen agent coord inbox --unread
poimen agent coord ack --message-id m1
poimen agent coord deliver --target guia --key rev-41 --payload "Revisión terminada"
```

De vuelta en `guia` registra la espera y consulta el resultado.

```bash
poimen agent coord wait --target revision --key rev-41 --timeout-ms 2000
poimen agent coord read --target revision --key rev-41
poimen agent coord waits
```

La espera reconoce una entrega anterior. Si sigue `pending` al vencer el
plazo, permanece registrada. Consulta `read` de nuevo o cancela con
`poimen agent coord cancel --wait-id wait1` usando el ID real. El estado
`resolved` acredita la recepción de una entrega de ese panel con esa clave.
Comprueba el trabajo antes de aceptarlo. Elige otra clave para una revisión nueva.

## Verificar un resultado

Usa `expect` y `submit` cuando necesites comprobar quién produjo la respuesta, qué revisión declaró y en qué formato la entregó. Acordad una clave nueva, una revisión de entrada y un formato. En `guia` registra la espera.

```bash
poimen agent coord expect --target revision --key informe-42 --input-revision r42 --format json
```

En `revision` prepara el contenido. Este ejemplo para Linux calcula la huella SHA-256 sin añadir un salto de línea. Conserva los espacios, las comillas y los acentos del original.

```bash
contenido='{"pruebas":18,"fallos":0}'
huella=$(printf '%s' "$contenido" | sha256sum | cut -d' ' -f1)
poimen agent coord submit --target guia --key informe-42 --input-revision r42 --format json --sha256 "$huella" --payload "$contenido"
```

Vuelve a `guia` y consulta la entrega.

```bash
poimen agent coord read --target revision --key informe-42
```

Busca `wait.status` igual a `resolved` y guarda `artifact_ref`. El campo `evidence.accepted_at_ms` indica cuándo Poimen comprobó la entrega. Después de revisar el contenido, usa `poimen agent coord ack --message-id m2` con el `message_id` real. El acuse registra el procesamiento en `evidence.acknowledged_at_ms`. La exactitud de los datos sigue requiriendo revisión.

- Si el resultado llega primero, `expect` lo verifica al registrar la espera. Si llega después, `read` permite recuperarlo. Repetir la misma operación conserva el identificador original.
- Cada entrega admite hasta 8 KiB. Elige `text` para texto, `json` para un objeto JSON o `table/v1` para tiempos en milisegundos. Una tabla válida es `{"reference":"base","unit":"ms","rows":[{"name":"inicio","value":12.5}]}`.
- Usa otra clave si cambia la revisión o si antes utilizaste `deliver` y `wait`. Si una espera provoca un ciclo, consulta `poimen agent coord waits` y cancela la dependencia innecesaria antes de reintentar.
- En MCP usa `poimen_expect` y `poimen_submit`. Por ejemplo, pasa `{"target":"revision","key":"informe-42","input_revision":"r42","format":"json"}` a `poimen_expect`.

## Crear un hijo

Desde `guia`, consulta `poimen agent coord capacity`. Si quedan plazas, ejecuta
`poimen agent coord delegate --role tester --name pruebas --task "Revisar el alcance"`.
Poimen inicia un panel en el mismo espacio con el proveedor de la familia.
En el simulador escribe `whoami` para ver a sus compañeros o `exit` para salir.

El límite inicial es de cuatro sesiones activas, incluida la raíz, y tres niveles
de hijos. La política de memoria del host también puede aplazar el arranque.
El permiso del rol, el límite de acciones y la modalidad de lectura se heredan
con el criterio más restrictivo. Estos controles regulan las operaciones de
Poimen. Cada programa continúa ejecutándose con los permisos de su cuenta del sistema.

## Bus de tópicos particionados

Para colaborar por eventos sin acoplar paneles entre sí, Poimen expone tópicos persistentes en SQLite con particiones, grupos de consumo, `lease_generation` y límite opcional `max_messages`.

```bash
poimen topic create orders --workspace w1 --partitions 4 --max-messages 20
poimen topic subscribe orders --workspace w1 --consumer worker-1 --group worker-pool
poimen topic publish orders --workspace w1 --key mod-auth "Escribir pruebas de login"
poimen topic tail orders --workspace w1 --limit 10
poimen topic replay orders --workspace w1 --partition 0 --from 1
poimen topic groups orders --workspace w1
poimen topic list --workspace w1
```

- **Aislamiento por ejecución:** pasa `--run UUID` (o `run_uid` en MCP) para aislar tópicos, offsets, grupos y `max_messages` dentro de un run; los agentes lanzados dentro de un flujo gestionado quedan fijados automáticamente a su `run_uid`.
- **Reparto sin clave:** si omites `--key`, el reparto round-robin persiste su contador `rr_seq` en SQLite y continúa en orden aunque se reinicie el daemon.
- **Límite duro (`--max-messages`):** al llegar al tope, `publish` se rechaza con un error explícito; los reintentos idempotentes con el mismo `--message-uid` siguen devolviendo `deduplicated: true`.
- **Aviso a suscriptores:** publicar avisa a los suscriptores vivos con lease en esa partición (los agentes sin MCP reciben el resumen sanitizado directamente en su terminal; nunca se inyecta texto en un diálogo de aprobación).
- **Herramientas para agentes (MCP y `poimen agent coord`):** `poimen_topic_list`, `poimen_topic_create`, `poimen_topic_publish`, `poimen_topic_subscribe`, `poimen_topic_poll`, `poimen_topic_ack`, `poimen_topic_replay` y `poimen_topic_groups` (en CLI: `poimen agent coord topic-list`, `topic-publish`, `topic-poll`, `topic-ack`, etc.). `replay` y `tail` son de solo lectura y no mueven el offset de ningún grupo.

## Ejecutar comprobaciones reales (`run_checks`)

Construido sobre el supervisor y los límites compartidos de `poimen validate` (cola por usuario, `POIMEN_VALIDATION_WORKERS`, límite de tiempo y limpieza de árbol de procesos):

```bash
poimen run-checks --timeout-ms 60000 --max-output-bytes 16384 -- cargo test --locked
poimen agent coord run-checks -- cargo test -p poimen-domain
```

- Devuelve JSON con `"status": "PASSED"` únicamente si el código de salida es `0`; cualquier otro código o vencimiento del plazo devuelve `"status": "FAILED"` sin inferir el resultado a partir del texto impreso.
- Captura `stdout` y `stderr` reales recortados al final (`truncated: true` si se supera `--max-output-bytes`) para conservar el diagnóstico real sin consumir memoria sin límite.
- Vía MCP (`poimen_run_checks`) o `poimen agent coord run-checks`, los roles con `permission_ceiling = "deny"` son rechazados (`permission_denied`) y `--cwd` no puede salir de la raíz del worktree del agente.

## Ejecutar patrones por eventos (Flow v2)

Los patrones Flow v2 por eventos (`kind` en `orchestrator-worker`, `hierarchical`, `blackboard` o `market`) coordinan varios agentes mediante tópicos persistentes aislados por ejecución (`run_uid`):

```bash
poimen pattern run @orchestrator-worker "Añadir pruebas de integración" --confirm
poimen pattern runs
poimen pattern status <RUN_UID>
poimen pattern pause <RUN_UID>
poimen pattern resume <RUN_UID>
poimen pattern stop <RUN_UID>
```

- **Prompt en modo patrón:** la `persona` declarada en cada nodo sustituye el guion por defecto del rol; el rol local sigue aportando proveedor, modelo, permisos, worktree y skills (incluyendo `poimen-events`).
- **Iniciadores vs. suscriptores:** solo los nodos con `start = true` reciben el objetivo como tarea inicial en `TASK.json`; el resto arranca esperando mensajes en sus tópicos suscritos y consulta el objetivo como contexto.
- **Réplicas y particiones:** las réplicas de un nodo comparten `consumer_group` y el daemon ajusta automáticamente las particiones de cada tópico al tamaño máximo de sus grupos consumidores antes de arrancar los iniciadores.
- **Estados del run:** `running`, `paused`, `done` (por `report_done` del coordinador o quiescencia verificada), `degraded`, `failed`, `stalled` (con motivo explícito o límite `max_messages` alcanzado) y `stopped`.
- **Herramientas para agentes (MCP y `poimen agent coord`):**
  - `poimen_task_context` (`task-context`): devuelve el objetivo, la topología (nodos y tópicos), el coordinador y la persona del agente.
  - `poimen_report_blocked` (`report-blocked --reason TEXT [--details TEXT]`): declara bloqueo explícito y mueve el run a `stalled` con ese motivo.
  - `poimen_report_done` (`report-done --summary TEXT`): cierra el run como `done` (solo el coordinador).
- **Concurrencia y confirmación:** los agentes en reposo que pertenecen a runs terminados (`done`, `failed`, `stopped`) siguen contabilizando memoria pero no consumen plazas de `session.max_concurrent`. Lanzar un patrón exige `--confirm` explícito e informa si se supera la cuota de concurrencia o la memoria disponible.

## Tareas pendientes del espacio (`poimen task`)

Lista persistente en SQLite por espacio de trabajo, independiente de los runs y distinta del monitor de procesos/validaciones `:tasks` de la TUI:

```bash
poimen task new "Añadir endpoint de sesiones" \
  --spec "Validar tokens y cubrir casos de expiración" \
  --criteria "Pruebas unitarias en verde" \
  --criteria "Documentación actualizada" \
  --subtask "Crear controlador" \
  --subtask "Escribir pruebas"
poimen task list
poimen task show 1
poimen task edit 1 --check-criterion 1 --toggle-subtask 1 --link-pr https://github.com/org/repo/pull/42
poimen task import https://github.com/org/repo/issues/12
poimen task archive 1
poimen task restore 1
poimen task delete 1
```

- **Estados:** `new`, `in_run`, `blocked`, `done`, `cancelled` y `archived`.
- **Importación segura de issues:** `poimen task import <ISSUE_URL>` limpia secuencias de control/bidi, extrae casillas Markdown (`- [ ]` / `- [x]`) y PRs enlazados, marca `untrusted_source = true` y envuelve el texto como dato externo no confiable al entregarlo a los agentes.
- **Ejecutar con un patrón:** `poimen pattern run <PATRÓN> --task <ID> --confirm` enlaza el run con la tarea (`state = in_run`), entrega su especificación y criterios a los agentes (incluidos en `poimen_task_context`), cierra la tarea como `done` al completarse el run o la marca `blocked` con el motivo si el run queda `stalled`.
- **Herramientas MCP / `agent coord` según rol:** `poimen_task_list` (`task-list`) y `poimen_task_show` (`task-show`) permiten lectura dentro del mismo espacio; `poimen_task_update` (`task-update`) permite marcar criterios, subtareas, enlazar PRs y actualizar estado solo a roles con escritura (`permission_ceiling != deny` y `read_only = false`) sin permitir archivar ni borrar.
- **Vistas en la TUI (`B` / `:backlog`, `U` / `:runs`, `E` / `:events`):** abren la consola operativa con pestañas `1:Tasks`, `2:Runs` y `3:Events` (independiente del monitor de procesos `:tasks`):
  - **Tasks (`1` / `B`):** alterna lista y tablero Kanban (`b`), permite crear (`n`), editar (`e`), importar issue (`i`), archivar (`a`), ejecutar con un patrón viendo su diagrama en vivo (`p`) o lanzar un agente único con selector de rol (`s`, incluye `+ nuevo rol…`).
  - **Runs (`2` / `U`):** muestra estado, motivo y el diagrama real del patrón con el estado de cada nodo en vivo; `p` (pausar), `r` (reanudar) y `x` (detener) piden confirmación explícita; `Enter`/`e` salta a los tópicos del run.
  - **Events (`3` / `E`):** lista los tópicos del run, muestra mensajes en vivo y el retraso (`lag`) por grupo consumidor, permite filtrar (`/`), reproducir desde un offset (`R`) y publicar una nota (`n`/`s`).

## Usar un cliente MCP

Configura el cliente que corre dentro del panel del agente para iniciar un
servidor local por stdio. Si tu cliente admite `mcpServers`, puedes usar esta entrada.

```json
{
  "mcpServers": {
    "poimen": { "command": "poimen", "args": ["mcp"] }
  }
}
```

El cliente debe iniciar el proceso en la sesión del agente y conservar su
conexión al daemon. Una terminal externa puede consultar `poimen mcp --schema`.
Las operaciones con datos requieren una sesión de agente registrada. La
configuración automática del proveedor y su aprobación de herramientas
dependen del cliente.

Prueba `poimen_identity` y `poimen_capacity` sin argumentos. Para leer el
resultado del ejemplo desde el coordinador, usa `poimen_read` con
`{"target":"revision","key":"rev-41"}`. Las herramientas admiten los
mismos campos que `agent coord` con guiones bajos en las claves JSON.

| Error | Qué revisar |
| --- | --- |
| `permission_denied` | Comprueba la identidad, el rol y que el destinatario pertenezca al mismo espacio. |
| `resource_capacity` | Consulta las plazas disponibles y la presión de memoria antes de volver a intentarlo. |
| `idempotency_conflict` | Revisa la clave ya entregada o el nombre del hijo existente. |
| `invalid_evidence` | Comprueba los bytes de la respuesta, la huella, la revisión, el formato y el productor elegido. |
| `invalid_request` | Comprueba la clave, el plazo máximo de 3000 ms y si hay esperas circulares. |
| `unsupported_version` | Actualiza el daemon junto con el cliente. Los agentes anteriores necesitan una sesión nueva para utilizar las herramientas. |

[Contrato de coordinación](../protocol/coordinacion.md) · [Instrucciones por rol](agentes.md)
