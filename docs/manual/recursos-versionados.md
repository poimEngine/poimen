# Cambios concurrentes de un recurso

Esta guía sirve para implementar controladores y probar la proyección SQLite de P02a. Las operaciones son internas y el protocolo local v1 conserva sus comandos. Para confirmar operaciones y restaurar el estado, sigue la [guía del registro de eventos](registro-de-eventos.md).

## Cómo modificar un recurso

1. Crea el recurso mediante `Store::create_resource`. El daemon genera un UUIDv7. El nombre es descriptivo. La autoridad es la máquina propietaria que identifica el contexto autenticado.
2. Lee el recurso por UID con `Store::resource`. Conserva `resource_version`. El controlador que evalúa la especificación conserva también `generation`.
3. Llama a `Store::change_resource` con UID, autoridad, versión esperada y una sola mutación. El escritor abre una transacción inmediata, lee la fila y comprueba su versión en la sentencia de escritura.
4. Si recibes `Rejected(Conflict)`, relee la fila y vuelve a evaluar el objetivo. Si recibes `WrongOwner`, comprueba el origen de la operación. Cambiar el nombre visible no otorga permisos.

```mermaid
sequenceDiagram
    participant A as Operador A
    participant W as Escritor SQLite
    participant B as Operador B
    A->>W: Leer recurso
    B->>W: Leer recurso
    W-->>A: Versión 1
    W-->>B: Versión 1
    A->>W: Cambiar spec con versión 1
    W-->>A: Versión 2 y generación 2
    B->>W: Cambiar spec con versión 1
    W-->>B: Conflicto
    B->>W: Releer y observar generación 2
    W-->>B: Versión 3 y generación 2
```

| Acción | Versión del recurso | Generación |
| --- | --- | --- |
| Crear | 1 | 1 |
| Sustituir `spec` por datos distintos | Suma 1 | Suma 1 |
| Observar la generación actual | Suma 1 si cambia `status` | Se conserva |
| Añadir o retirar un finalizador, solicitar borrado | Suma 1 si hay cambio | Se conserva |
| Repetir el estado vigente con la versión correcta | Se conserva | Se conserva |

`status` incluye fase, generación evaluada, motivo, condiciones e instante de actualización. Cada condición identifica el tipo, valor, causa e instante de transición. Los tiempos se expresan en milisegundos UTC desde la época Unix. Una observación antigua se descarta al cambiar la generación.

## Borrado seguro

Registra un finalizador antes de iniciar trabajo que necesite limpieza. `RequestDeletion` fija la marca de borrado y bloquea cambios de especificación y nuevos finalizadores. Retira cada finalizador solo después de comprobar el efecto correspondiente. `Delete` requiere una solicitud previa y la lista vacía. La misma transacción guarda la identidad retirada y su última versión. Un UID retirado no puede reaparecer.

## Verificación y retirada

```bash
cargo +1.96.1 test --locked -p poimen-daemon --test resources
```

El ensayo coordina dos hilos sobre la misma versión. Debe haber un ganador y un conflicto. Comprueba reapertura, observaciones, operaciones sin cambios, propietario inmutable y eliminación con finalizadores. Las tablas `resources` y `retired_resources` son aditivas. Para volver al binario anterior, conserva la base completa. Las versiones previas no leen estas tablas.

## Dependencias nuevas en el lockfile

La biblioteca [uuid 1.29.3](../third-party/uuid-1.29.3.txt) usa la licencia MIT o Apache-2.0. El daemon genera identificadores v7. El dominio se limita a su representación y validación. El lockfile también incorpora [futures-core, futures-util y futures-task 0.3.34](../third-party/futures-core-0.3.34.txt) bajo MIT o Apache-2.0 y [slab 0.4.12](../third-party/slab-0.4.12.txt) bajo MIT.
