# Registro de eventos y recuperación · P02b

La API interna del escritor confirma un cambio de recurso, su secuencia, el recibo y la referencia de salida en una transacción SQLite. El control de recursos usa [v2](../protocol/schema/README.md) y el de sesiones conserva v1. El método `Store::commit_resource` recibe la identidad del actor y el propietario de un contexto de confianza. El cliente conserva un `request_id` UUIDv7 por intención.

```mermaid
sequenceDiagram
    participant A as Controlador
    participant W as Escritor
    participant D as SQLite
    A->>W: Actor, petición, autoridad, operación y destino
    W->>D: BEGIN IMMEDIATE
    W->>D: Buscar recibo por actor y petición
    alt Petición conocida
        D-->>W: Huella y recibo original
        W-->>A: Mismo recibo o idempotency_conflict
    else Petición nueva
        W->>D: Verificar versión y cambiar recurso
        D->>D: Asignar secuencia y registrar cambio efectivo
        W->>D: Guardar referencia de salida y recibo
        D->>D: Añadir eventos de las filas en la misma transacción
        W->>D: COMMIT
        W-->>A: Recibo confirmado
    end
```

## Reintentar una operación

1. Conserva el actor, el UUID de petición, la autoridad, el comando completo y el destino. El escritor calcula la huella SHA-256 sobre el JSON con claves ordenadas.
2. Si se pierde la respuesta, repite exactamente la intención. Un reintento devuelve el recibo original incluso después de reiniciar o reconstruir. Cambiar los argumentos devuelve `idempotency_conflict`.
3. Ante `conflict`, vuelve a leer la versión y decide si hace falta otra operación. Una modificación sin cambios efectivos conserva la secuencia y evita duplicar la salida.
4. El recibo confirma la operación local. El destinatario aún debe obtener el trabajo. En esta etapa `outbox` conserva la referencia y el orden por destino. La ejecución externa queda fuera de esta transacción.

## Recuperar una proyección

`event_log` es la fuente de verdad de las tablas registradas. Comparte el archivo `state.db` con las proyecciones para confirmar todo en el mismo WAL. La instalación captura las filas previas una vez. Los disparadores conservan las imágenes de fila y las retiradas. El registro de cambios de Watch es independiente de la retención del historial de recuperación.

Para una comprobación aislada usa `restore_journal` sobre un Store nuevo y vacío, pasando el Store local de origen como referencia. El método solo transfiere eventos. `rebuild_projection` reconstruye en el mismo Store. Ambas operaciones materializan las últimas filas por clave, respetan las retiradas y rotan la encarnación. Los consumidores deben volver a listar. La reproducción no crea procesos ni vuelve a enviar mensajes.

Conserva una copia SQLite consistente antes de actualizar o retirar el cambio. Perder el archivo completo implica perder también el registro local. El registro puede incluir mensajes históricos aunque hayan salido del buzón activo. Protégelo como dato privado. Todavía no hay compactación del registro. Los contadores externos de topología, las configuraciones y los PTY quedan fuera de esta reconstrucción. Para retirar la versión, detén al escritor, conserva la base completa y valida una copia aislada antes de volver a escribir con otro ejecutable.

## Reproducir

```bash
cargo +1.96.1 test --locked -p poimen-daemon --lib crash_before_commit
cargo +1.96.1 test --locked -p poimen-daemon --test journal
```

La primera prueba termina un proceso hijo entre la preparación del recibo y la confirmación. Al reabrir, las seis tablas siguen vacías y la primera operación válida recibe la secuencia 1. La segunda comprueba reintentos, borrados, reconstrucción, buzón, concesiones e IDs. Consulta [el esquema](../../crates/daemon/src/store/journal.sql) y los [avisos de dependencias](../third-party/journal.txt).
