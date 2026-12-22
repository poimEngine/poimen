# Recuperar una sesión tras perder la respuesta de inicio

Para abrir una terminal desde un script, elige una clave estable por operación y consérvala antes de llamar a Poimen. Por ejemplo, con el daemon activo, ejecuta `poimen start --request-id revision-42 -- /bin/sh`. Si se corta la conexión, arranca el daemon si hace falta y repite el comando completo. Usa `poimen list` para localizar la sesión y `poimen attach s1` para volver a ella si su ID es `s1`.

| Respuesta | Acción |
| --- | --- |
| ID de sesión y `running` | Trabaja en esa sesión. Repetir la solicitud devuelve su estado actual. |
| `starting` o `AmbiguousRecovery` | Busca el ID con `poimen list` y sigue su estado con `poimen inspect s1`. Espera la confirmación. Si el proceso desapareció, examina el resultado del trabajo antes de iniciar otro intento. |
| `IdempotencyConflict` | Usa el comando, argumentos, directorio y destino originales. Un ID diferente inicia otra operación. |
| `ResourceCapacity` | La llamada terminó sin arrancar el programa. Libera capacidad y vuelve a solicitarlo. |

Sin `--request-id` Poimen recupera las sesiones que pueda verificar, pero dos llamadas a `start` son operaciones independientes. Nunca borres manualmente el directorio de una sesión que sigue viva. La desaparición de un holder puede dejar incierto el resultado del comando.

## Del permiso al recibo

```mermaid
sequenceDiagram
    participant C as Cliente
    participant D as Daemon
    participant B as SQLite WAL
    participant H as Holder
    C->>D: create con la misma clave e intención
    D->>B: Consultar huella y recibo
    alt Ya existe un intento
        D-->>C: Sesión conocida o resultado ambiguo
    else Solicitud nueva
        D->>B: Conservar turno si falta capacidad
        D->>B: Tras admisión, consumir turno y reservar por UID
        D->>H: Lanzar con entrada privada bloqueada
        D->>B: Guardar PID e inicio del proceso
        D->>H: Enviar el entorno y permitir crear la PTY
        H-->>D: HELLO y estado con el PID del hijo
        D->>B: Confirmar identidad y recibo juntos
        D-->>C: Sesión y estado
    end
```

El daemon guarda en `capacity_queue` el turno, el UID, la clave opcional, la huella y el vencimiento. El orden es FIFO y caben 4096 peticiones. El plazo original de 750 ms sigue corriendo durante un reinicio. Para recuperar un turno, el cliente debe enviar la misma petición identificada antes de que expire. El daemon vuelve a comprobar capacidad y conexión. Un turno sin cliente nunca ejecuta un comando por sí solo.

La tabla `session_attempts` mantiene un intento por sesión con UID, rol, bytes, topología, vínculo al recibo y procesos. Pasa de `reserved` a `spawned` al guardar la identidad del holder. Solo entonces recibe el entorno, incluso si está vacío. El cierre prematuro del canal impide ejecutar el programa. Tras verificar la respuesta, `running` y el recibo se confirman juntos. La salida o la pérdida comprobada del holder permite una sola transición a `released`.

Al reiniciar, el daemon consulta estos intentos antes de recorrer los directorios heredados. Si falta un acuse, conserva la reserva y reintenta la observación con demora creciente. Compara PID del socket, instante de creación del holder, sesión y PID del hijo. En Linux la identidad incluye el arranque del sistema. Una discrepancia impide la adopción. La orden de parada verifica el proceso en la conexión que transportará la solicitud.

## Compatibilidad y retirada

Las tablas son aditivas en el esquema 1 y participan en [el registro de eventos](registro-de-eventos.md). El protocolo local v1 conserva sus tramas. Las sesiones anteriores sin registro de intento se comprueban por metadatos y socket autenticado. La verificación no permite reconstruir la fecha original de creación de un proceso heredado.

Antes de volver a la versión anterior, deja de admitir inicios, resuelve los intentos pendientes y conserva una [copia consistente del estado](estado-local.md). Tras nuevas escrituras, exporta y reconcilia los recibos y contadores antes de cambiar de versión. Un lector anterior desconoce las nuevas entidades del registro y no puede reconstruirlas. Conserva la base actual para volver a abrirla con esta versión.
