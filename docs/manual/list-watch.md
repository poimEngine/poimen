# Lista coherente y seguimiento de recursos

`Store::watch_reader` abre una conexión de solo lectura al fichero de la instancia. Cada lector y el escritor configuran una espera de 2.500 ms ante bloqueos de SQLite. Esta espera es independiente del plazo de Watch y de la caducidad de la instantánea.

El adaptador debe resolver la identidad autenticada, el origen, el espacio, el selector y la revisión de permisos antes de cada lectura. El [contrato local v2](../protocol/schema/README.md) expone las lecturas mediante `ControlClient` y `poimen control`. Las sesiones y sus terminales conservan v1.

```mermaid
sequenceDiagram
    participant C as Consumidor
    participant R as Lector
    participant D as SQLite
    C->>R: List con alcance autorizado
    R->>D: Leer marca S y copiar filas en una transacción
    D-->>R: Instantánea en tabla temporal privada
    R-->>C: Primera página y continuación
    Note over D: El escritor confirma S + 1
    C->>R: Continuación
    R-->>C: Última página y cursor S
    C->>R: Watch desde S
    R-->>C: Cambio visible o marca de avance
```

El lector limita las páginas a 100 recursos y cada carga JSON a 65.536 bytes. La primera lectura puede ocupar disco temporal proporcional al selector. Se libera la transacción antes de esperar al consumidor. La continuación pertenece a ese lector y caduca a los 30 segundos del inicio de la vista. Una fila demasiado grande devuelve `TooLarge` sin saltarse la revisión.

`View::pull` procesa una página o una trama por llamada. Mantiene la última vista completa hasta disponer de todas las páginas de la siguiente. Al aplicar un cambio sustituye la fila y el cursor en la misma operación en memoria. Un reinicio del consumidor sin vista guardada exige volver a listar. Tras `Idle` el adaptador debe esperar una señal del escritor o un temporizador. A los 15 segundos sin actividad se puede obtener un latido sin avance. El método `watch` de v2 espera una señal del escritor y devuelve una sola trama por petición.

El cursor se autentica con HMAC-SHA256 sobre la identidad, los filtros, el origen, la revisión de permisos, la encarnación y la secuencia. La clave local queda en `watch_key`, fuera del registro reconstruible. Un cambio de alcance cierra el lector y vacía la vista. Ante revocación total el consumidor llama a `View::revoke` y descarta el lector. Si un recurso abandona el selector, se entrega únicamente su UID y versión. El seguimiento examina hasta 100 cambios por llamada y nunca avanza una marca por encima del primer cambio visible.

La recuperación gira la encarnación y fija el suelo de lectura. Tras `CursorExpired`, se descarta la copia parcial y se reconstruye la vista. Los cambios se conservan sin compactar. Una futura limpieza debe conservar al menos 24 horas y los últimos 10.000 cambios por origen, además del historial necesario para reconstruir el estado.

## Reproducción y retirada

```bash
cargo +1.96.1 test --locked -p poimen-daemon --lib watch::
```

La prueba de 101 recursos modifica el último entre páginas, crea otro y fuerza un checkpoint WAL mientras el lector está parado. Comprueba la instantánea, la retirada filtrada y el alta posterior. Otras pruebas cubren cambios de identidad y permisos, reintento, restauración, caducidad, latido y límites de trama.

Para retirar el lector, cierra las suscripciones y descarta las vistas temporales y sus cursores. Conserva la base completa. La tabla adicional es compatible con el escritor anterior. No retires el registro ni sus disparadores.
