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

Conserva una copia SQLite consistente antes de actualizar o retirar el cambio. Perder el archivo completo implica perder también el registro local. Los contadores externos de topología, las configuraciones y los PTY quedan fuera de esta reconstrucción. Para retirar la versión, detén al escritor, conserva la base completa y valida una copia aislada antes de volver a escribir con otro ejecutable.

## Retención del buzón y recuperación

El buzón conserva los últimos 2.000 mensajes por espacio. La inserción y la retirada del exceso se confirman juntas, incluso cuando forman parte de una entrega de agente. El escritor compacta el historial del buzón al abrir la base y cada 1.000 envíos o acuses que modifican el buzón. Descarta las versiones sustituidas y las retiradas. Conserva la última posición global y el evento del mayor identificador de mensaje para que la reconstrucción nunca reutilice un número. Hasta el siguiente ciclo, el registro puede contener mensajes que ya salieron del buzón. Protege la base y sus copias como datos privados.

| Tabla | Comportamiento |
| --- | --- |
| `capacity_queue` | Los turnos caducan en su tabla local. Al actualizar se eliminan sus antiguos disparadores. Un reinicio normal conserva los turnos vigentes. Una copia del registro no los reactiva. |
| `agent_messages` | Se conserva la última versión de cada mensaje vigente, incluidos los acuses, y hasta dos eventos necesarios para los contadores. |
| `changes` y `stream_head` | El historial de Watch conserva su secuencia e identidad. Una reconstrucción cambia de encarnación y exige volver a listar. |
| `effects` y `outbox` | Se mantienen los recibos de idempotencia y las entregas pendientes. |
| Recursos, intentos, etiquetas, agentes, esperas, accesos y solicitudes | Se conserva su historial durable. |

El límite corresponde al historial del buzón. La base completa puede seguir creciendo con los recursos y recibos durables. Las páginas liberadas quedan disponibles para reutilización. SQLite puede mantener el tamaño del archivo principal y del WAL.

### Medir con una instancia aislada

```bash
cargo build --locked --release --bin poimen
python3 -B scripts/measure-journal.py target/release/poimen
cargo test --locked -p poimen-daemon --lib store::journal
```

El medidor inicia un daemon temporal y envía 10.000 mensajes de tamaño fijo a un espacio por el socket v1. Cuenta las páginas ocupadas mediante `(page_count - freelist_count) × page_size`. Los tamaños físicos de `state.db` y del WAL se informan por separado.

| Medición al envío 10.000 | Antes, `5b649cf` | Con compactación |
| --- | ---: | ---: |
| Identificadores vigentes | 8.001 a 10.000 | 8.001 a 10.000 |
| Eventos de mensajes | 18.000 | 2.001 |
| Páginas ocupadas en bytes | 4.558.848 | 1.245.184 |
| Archivo principal en bytes | 4.558.848 | 1.716.224 |
| WAL en bytes | 4.152.992 | 4.466.112 |

La medición se hizo en Linux x86-64 con Rust 1.96.1. El último evento de retirada conserva la posición del registro. La reducción de páginas ocupadas fue del 72,7 % en esta carga. La compactación descarta versiones históricas de forma permanente. Para consultar una versión descartada hace falta una copia coherente anterior.

## Reproducir

```bash
cargo +1.96.1 test --locked -p poimen-daemon --lib crash_before_commit
cargo +1.96.1 test --locked -p poimen-daemon --test journal
```

La primera prueba termina un proceso hijo entre la preparación del recibo y la confirmación. Al reabrir, las seis tablas siguen vacías y la primera operación válida recibe la secuencia 1. La segunda comprueba reintentos, borrados, reconstrucción, buzón, concesiones e IDs. Consulta [el esquema](../../crates/daemon/src/store/journal.sql) y los [avisos de dependencias](../third-party/journal.txt).
