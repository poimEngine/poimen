# Ejecución durable de una tarea local

El escritor del daemon ofrece `ResourceCommand::Execution` para controladores de confianza. El [SDK de control v2](../protocol/schema/README.md) permite al operador local registrar un plan y solicitar una cancelación. Las sesiones de la CLI y la TUI conservan sus comandos v1. El modelo registra decisiones y referencias de salida. El controlador que inicia procesos y el que comprueba el contenido de cada artefacto son responsabilidades separadas.

Para convertir un flujo JSON o TOML en un plan, consulta la [previsualización y el controlador de patrones](../formats/flow.md#previsualizar-con-la-cli). La previsualización deja intacto el estado del daemon.\n
Para autorizar el lanzamiento local usa [`poimen pattern start`](../formats/flow.md#ejecutar-un-flujo-local). El registro de un plan mediante `apply` conserva su semántica de almacenamiento.

## Crear y seguir una ejecución

1. Genera UUIDv7 para la petición, la tarea, la ejecución, cada nodo y cada dependencia. Conserva todos los identificadores al reintentar. Define el objetivo, la revisión de entrada y el formato de salida de cada nodo. Una dependencia une `node_uid` con el productor obligatorio `requires`. Se rechazan nodos ausentes, aristas repetidas y ciclos.
2. Envía `Command::Create(plan)` mediante `Store::commit_resource`. El actor, la máquina propietaria y el espacio deben proceder de un contexto autorizado. El recibo devuelve el UID y la versión de `Run`. Tras una respuesta perdida, repite la misma petición. Una carga distinta bajo la misma clave devuelve `idempotency_conflict`.
3. Para cada decisión nueva usa `Command::Advance { run_uid, expected_version, action }` y otro UUID de petición. Ante `conflict`, relee la ejecución y sus miembros y vuelve a evaluar el trabajo pendiente. Cada acción confirmada incrementa la versión de `Run`, incluso cuando solo se modifica un nodo. La especificación sigue congelada.
4. Usa [List y Watch](list-watch.md) con el alcance autorizado. Un cambio indica que debes releer el estado vigente. Cada transacción publica `Run` después de los miembros afectados. Un reintento confirmado devuelve el recibo original sin volver a publicar los cambios.

```mermaid
stateDiagram-v2
    [*] --> queued
    queued --> working : Begin
    working --> waiting : Wait
    waiting --> working : Resume
    working --> done : Finish con todas las salidas
    working --> error : Fail sin intentos activos
    waiting --> error : Fail sin intentos activos
    queued --> cancelled : Cancel
    working --> cancelled : Cancel sin intentos activos
    waiting --> cancelled : Cancel sin intentos activos
    working --> cancel_pending : Cancel con intentos activos
    waiting --> cancel_pending : Cancel con intentos activos
    cancel_pending --> cancelled : Última parada confirmada
```

## Ejemplo con dos mediciones y un informe

Crea tres nodos para medir antes, medir después y redactar. El tercero depende de los dos primeros. Aplica `Begin` y `Start` para cada productor con un UID de intento distinto. `Wait(Evidence)` mantiene la ejecución en espera y permite recibir resultados. También se puede esperar por capacidad o por intervención humana. Para volver a iniciar trabajo se necesita `Resume`.

El controlador entrega `Accept` cuando ha confirmado la salida del proceso y validado la evidencia. La transacción comprueba tarea, nodo, intento vigente, revisión de entrada, formato y referencia de artefacto. El primer resultado satisface una dependencia. El segundo deja listo el nodo de informe. Inicia el informe después de reanudar, valida su resultado y aplica `Finish`. La ausencia de una salida devuelve `missing_evidence`.

Para un intento vinculado a un agente local, el controlador usa el mismo UUID del intento que aparece en `poimen agent coord identity`. Toma `artifact_ref` de la [entrega verificada](coordinacion.md#verificar-un-resultado). Al aplicar `Accept` el escritor comprueba en la misma transacción el recibo, el espacio, el intento y la huella del contenido retenido. El acuse del buzón identifica quién procesó el mensaje. La confirmación de salida del proceso sigue a cargo del controlador.

Ante un fallo confirmado usa `AttemptFailed` y vuelve a iniciar el nodo con un UID nuevo. Un resultado del intento anterior recibe `stale_attempt`. Si la parada sigue sin confirmar, conserva el intento activo. `Cancel` bloquea nuevos inicios y resultados. Cada `StopConfirmed` libera solo el proceso correspondiente.

## Esquema y recuperación

El [esquema SQLite](../../crates/daemon/src/store/resources.sql) añade tres índices parciales a `resources`. La versión de la base sigue siendo 1. Cada miembro tiene `spec.poimen_lifecycle = "v1"`, `run_uid`, `task_uid` y `body`. Se reserva esa clave para el escritor de ejecuciones. Sus filas usan `api_version = "v2"` como los demás recursos. Los cambios, el recibo y la referencia opcional de salida se confirman juntos en el [registro de eventos](registro-de-eventos.md).

| Recurso | Datos de la especificación | Protección |
| --- | --- | --- |
| `Task` y `Run` | Objetivo, revisión y vínculo entre ambas filas | `poimen/execution` hasta el estado terminal |
| `Node` y `Dependency` | Formato, productor y consumidor | Las dependencias bloquean el arranque |
| `Attempt` | Nodo y UID propio | Un solo intento activo por nodo, con `poimen/process` hasta salida confirmada |
| `Result` | Identidad del intento, revisión, formato y referencia | Un resultado aceptado por nodo, con `poimen/artifact` hasta `ReleaseArtifact` |

`Purge` requiere una ejecución terminal y la liberación de cada artefacto retenido. Solicita el borrado antes de retirar cada miembro y conserva identidades retiradas, historial y recibos. La reconstrucción del registro no ejecuta el trabajo otra vez.

## Verificación y retirada

```bash
cargo +1.96.1 test --locked -p poimen-domain --test lifecycle
cargo +1.96.1 test --locked -p poimen-daemon --test lifecycle
```

Las pruebas cubren una caída simulada de la escritura final, reapertura, restauración del registro, dependencias, exclusión, esperas, cancelación y orden de Watch. Para retirar el cambio, detener los productores de ejecuciones, confirmar las paradas y conservar una copia SQLite consistente con los datos recientes. Las versiones anteriores pueden leer las sesiones v1 y desconocen las reglas de las ejecuciones gestionadas. Evita modificar esas filas con un escritor antiguo.
