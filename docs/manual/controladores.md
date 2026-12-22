# Cola de reconciliación por recurso

Cada `Controller` se crea con un alcance autorizado y una cola propia. El ciclo usa la [lista y el seguimiento por cursor](list-watch.md). Se integra desde Rust y no inicia hilos al abrir la terminal.

```mermaid
flowchart TD
    list["Leer una página de recursos"] --> key["Encolar por UID"]
    watch["Leer cambios desde el cursor"] --> key
    key --> state{"Estado de la clave"}
    state -->|Disponible| ready["Esperar turno"]
    state -->|En cola| join["Conservar una entrada"]
    state -->|En curso| dirty["Marcar para otra lectura"]
    state -->|Sin sitio| rescan["Drenar trabajos y reanudar la lectura"]
    ready --> read["Releer versión y permisos"]
    read --> run["Comparar hechos con estado deseado"]
    run --> finish{"Resultado"}
    finish -->|Cambió durante el trabajo| ready
    finish -->|Fallo transitorio| backoff["Demora con variación aleatoria"]
    backoff --> ready
    finish -->|Convergió o exige autorización| done["Liberar turno"]
```

## Integrar un controlador

1. Crear `Controller::new` y un `Store::watch_reader` para el mismo alcance. Obtener un alcance vigente de la autoridad antes de cada lectura. Si se retira el acceso, llamar a `revoke`, cancelar los trabajadores y descartar el lector.
2. Llamar a `poll` por página o cambio. `Backpressure` pide procesar trabajos antes de seguir leyendo. `Idle` permite esperar al siguiente cambio, temporizador de revisión, reintento o latido. `Relist` inicia otra lista tras perder el cursor.
3. Obtener cada trabajo con `begin`. La señal solo identifica el UID. El controlador lee otra vez el recurso. Si ya no pertenece al selector, `resource()` devuelve `None`. En ese caso retirar la proyección local sin ejecutar acciones sobre el recurso.
4. Ejecutar el cálculo fuera del escritor. Antes de un efecto, verificar autoridad, dependencias, vencimiento y cancelación, y registrar la intención idempotente. Volver a leer antes de aceptar el resultado y exigir la versión esperada al escribir. Si la observación ya coincide, omitir la escritura.
5. Devolver el trabajo con `finish` en todas las rutas. `Converged` libera la clave. `WaitForChange` deja de programar reintentos. Un cambio explícito se comunica con `signal`. La revisión de seguridad debe respetar cualquier bloqueo de política que siga vigente. `Transient` reintenta con demora exponencial de 250 ms a 30 s y dispersión aleatoria.

## Límites y recuperación

Hay como máximo cuatro trabajos en curso por controlador y uno por UID. Las 4.096 entradas incluyen los trabajos activos y demorados. Las señales repetidas durante un cálculo producen una sola lectura adicional. La cola evita retener documentos en espera y reserva espacio antes de consumir una continuación. Si se llena al recibir una señal externa, queda pendiente una nueva lista. Si Watch encuentra la cola llena, conserva el cursor para volver a entregar ese cambio.

La revisión periódica se programa a los 60 segundos más una dispersión de hasta tres segundos. Tras reiniciar el proceso, la primera lista vuelve a encontrar recursos pendientes. El estado de la cola es volátil. Los efectos duraderos se consultan en el [registro de eventos](registro-de-eventos.md).

## Reproducción y retirada

```bash
cargo +1.96.1 test --locked -p poimen-daemon --lib queue::
cargo +1.96.1 test --locked -p poimen-daemon --test controllers
```

Las pruebas cubren la exclusión por clave, el límite de trabajadores, cien avisos repetidos, una escritura concurrente, reintentos y revocación. Con 4.097 recursos se fuerza un desborde, se liberan turnos y se completan 41 páginas hasta leer la última clave. Para retirar el controlador, detener nuevas lecturas, resolver o cancelar los trabajos en curso y cerrar su lector. No cambia el esquema de almacenamiento ni los mensajes locales.
