# Flujos de agentes v1

El [documento de ejemplo](../../tests/fixtures/flows/review.json) representa una tarea con dos ramas y una revisión. Un editor puede leerlo, mover nodos y guardar el resultado sin arrancar el daemon, una terminal o un proveedor. El [esquema JSON](flow.schema.json) describe la estructura. La [validación de dominio](../../crates/domain/src/flow.rs) comprueba además las relaciones.

```mermaid
flowchart LR
    plan["plan · brain"] -->|json| patch["patch · coder"]
    plan -->|json| checks["checks · tester"]
    patch -->|text| review["review · reviewer"]
    checks -->|json| review
```

También puedes usar un [patrón del catálogo](../manual/catalogos.md) con `pattern plan @tests-first` o `pattern start @tests-first`. La referencia se resuelve en el cliente y se envía el mismo documento v1.

## Contrato de intercambio

JSON UTF-8 de hasta 1 MiB. La versión es el entero `1`. Se rechazan versiones y campos desconocidos. La biblioteca Rust ofrece `Flow::from_json` y `Flow::to_json`. Ambas operaciones validan el documento. Si se usa otro deserializador, llama a `Flow::validate` antes de compilar o guardar.

| Campo | Significado |
| --- | --- |
| `coordinator` | ID de un nodo del flujo. La designación por sí sola no concede permisos. |
| `nodes[].id` | Nombre único estable dentro del flujo, independiente del índice en la lista. |
| `nodes[].role` | Nombre que se resolverá en el catálogo local. El flujo no puede definir comandos, credenciales ni permisos. |
| `nodes[].output` | Formato de la salida de este nodo, por ejemplo `text`. |
| `nodes[].inputs` | Lista opcional de entradas obligatorias de nombre único. Cada una tiene `name` y `format`. Un nodo sin entradas recibe el objetivo inicial. |
| `nodes[].position` | Coordenadas lógicas opcionales `x` e `y`, enteros con signo de 32 bits. Se omite si no se ha colocado el nodo. Moverlo conserva su ID. |
| `edges[]` | El productor `from` entrega su salida a la entrada `input` del consumidor `to`. El par de IDs identifica la dependencia. |

Los identificadores, roles y nombres de entrada distinguen mayúsculas y admiten de 1 a 64 letras ASCII, dígitos, guiones y guiones bajos. Los formatos admiten además `.`, `/` y `+` y hasta 128 caracteres. Se comparan literalmente.

Cada entrada se conecta una sola vez. Un productor puede alimentar varios consumidores. El mismo productor solo puede aportar una dependencia por consumidor. Se rechazan referencias ausentes, formatos distintos y ciclos de dependencias obligatorias. La resolución de roles y la aceptación de resultados pertenecen a etapas posteriores.

## Verificación

Ejecuta `cargo test --locked -p poimen-domain --test flow`. Los casos incluyen el recorrido completo de lectura y escritura, la conservación de posiciones opcionales, un nodo repetido y conexiones inválidas. El formato es independiente del protocolo de sesiones y de las plantillas clásicas de `config.toml`.

## Previsualizar con la CLI

Desde la raíz del repositorio, prepara un plan para la revisión de entrada `abc123`. Los archivos de ejemplo en [TOML](../../tests/fixtures/flows/review.toml) y [JSON](../../tests/fixtures/flows/review.json) describen el mismo trabajo.

```sh
poimen pattern plan tests/fixtures/flows/review.toml --revision abc123 -- "Revisar el cambio"
poimen pattern plan tests/fixtures/flows/review.json --revision abc123 -- "Revisar el cambio"
```

El campo `preview` vale `true` y `ready` contiene `plan`. La vista previa necesita un catálogo local que reconozca cada rol. Funciona sin daemon y sin `XDG_RUNTIME_DIR`. `--` marca el comienzo del objetivo. Todo lo que sigue es texto de la tarea. `--revision` identifica la entrada que debe validar cada resultado. Usa una referencia de hasta 128 bytes sin espacios ni caracteres de control.

`compiled.frozen.revision` identifica la estructura del flujo. Se obtiene aplicando SHA-256 al JSON compacto del documento validado sin posiciones, con nodos ordenados por ID, entradas por nombre y aristas por origen, destino y entrada. Se usa el orden de campos de las estructuras Rust. Cambiar solo el orden o mover los nodos conserva esta huella. Los UUIDv7 de `compiled.plan` se generan para cada plan. Una segunda previsualización tiene identificadores nuevos.

La vista previa local admite `text`, `json` y `table/v1` como formatos de evidencia. La estructura compilada debe caber en el presupuesto local de 60 KiB y el objetivo codificado en JSON en 30 KiB. La salida contiene el objetivo y referencias a roles. Evita incluir secretos. La revisión estructural no fija las definiciones locales de los proveedores o sus permisos.

## Ejecutar un flujo local

`pattern plan` es una vista previa. `pattern start` autoriza al daemon a ejecutar el documento en el espacio indicado. `pattern run` conserva las plantillas clásicas. Comprueba los roles, las instrucciones del proyecto y los proveedores antes de iniciar un flujo. El uso de proveedores externos puede consumir cuota.

Para una demostración sin red, usa un entorno de prueba con un directorio de configuración privado (modo 700) y el siguiente `config.toml` de usuario (modo 600). Conserva tu configuración habitual en su sitio. Los cuatro roles utilizan el simulador integrado.

```toml
schema_version = 1
[roles.brain]
vendor = "simulator"
fallback = []
[roles.coder]
vendor = "simulator"
worktree = false
fallback = []
[roles.tester]
vendor = "simulator"
fallback = []
[roles.reviewer]
vendor = "simulator"
fallback = []
```

Con el daemon de ese entorno en marcha, ejecuta `poimen workspace new` y utiliza el espacio devuelto. Este ejemplo presupone `w1` y el directorio raíz del repositorio.

```sh
poimen pattern start tests/fixtures/flows/review.toml --workspace w1 --revision abc123 -- "Revisar el cambio"
poimen pattern status w1 "$RUN"
poimen pattern output w1 "$RUN" review
```

Asigna a `RUN` el `uid` del recibo antes de consultar el estado. Espera a `done` para leer el informe final. El simulador produce datos sintéticos, incluido `simulated: true` en su salida JSON. Para automatizar un reintento tras perder la conexión, genera un UUIDv7 por ejecución y pásalo desde la primera llamada con `--request-id UUID` antes de `--`. Ese identificador es también el del Run. Conserva el mismo objetivo, entrada, directorio y catálogo al repetir la petición. El operador puede salir después de la confirmación.

El agente recibe `TASK.json`, `FLOW.json` e instrucciones en `$POIMEN_SKILLS_DIR`. `FLOW.json` contiene el nodo, el intento, el formato de salida, la revisión de entrada y las entregas aceptadas por puerto. Los datos se tratan como contenido de trabajo. El proveedor debe poder recibir instrucciones. Actualmente los adaptadores compatibles son `simulator` y `claude`. Un ejecutable genérico sin esa capacidad falla antes del registro. Para usar un proveedor externo, el binario `poimen` debe estar en su PATH.

Dentro del proceso del agente, envía el resultado exacto por entrada estándar con `poimen pattern submit` y termina después de recibir la confirmación. El límite es 8192 bytes UTF-8. El formato `json` requiere un objeto. En `table/v1` declara `reference`, `unit` igual a `ms` y `rows` con nombres y valores no negativos. La primera entrega válida fija los bytes para ese intento. La entrega de un panel ajeno se rechaza incluso si conoce el UID. La validación comprueba identidad, formato, revisión declarada e integridad. La exactitud del trabajo requiere revisión.

| Estado y causa | Qué hacer |
| --- | --- |
| `working` | Sigue los cambios con `poimen control list w1` y `poimen control watch w1 CURSOR`. |
| `waiting / capacity` | El daemon reevalúa la capacidad y conserva el intento. |
| `waiting / operator` | Revisa el directorio, el catálogo y las capacidades. Restablece las definiciones aprobadas antes de usar `poimen pattern resume w1 "$RUN"`. Si necesitas otras, cancela y crea una ejecución nueva. |
| `waiting / evidence` | El intento terminó sin una entrega válida. Revisa los efectos externos antes de usar `resume`. El reemplazo tendrá otro UID. |
| `waiting / consultation_limit` | La tercera consulta requiere intervención. `resume` permite continuar sin conceder una cuarta ronda. |
| `cancel_pending` | `poimen pattern cancel w1 "$RUN"` solicitó parar los procesos. Espera la confirmación `cancelled`. |

## Controlador local

El daemon registra en SQLite el plan, el grafo, la huella del catálogo, el directorio y el recibo en una transacción. Solo `pattern_start` crea la autorización local. `apply` y la previsualización mantienen su comportamiento anterior. El controlador relee las ejecuciones activas al arrancar, al recibir avisos y durante la recuperación. Comprueba versión y propietario y confirma `Start` antes de solicitar capacidad. Usa el mismo UID para el intento, la reserva, la identidad de sesión y la evidencia. La cola conserva su posición hasta vencer. El escritor registra el holder antes de abrir la puerta de lanzamiento del proceso.

Tras reiniciar se comprueba la identidad de cada holder. Una reserva que pudo ejecutar el programa nunca se vuelve a despachar con el mismo UID. Sin reserva, la decisión pendiente puede solicitar capacidad. Los resultados provisionales solo se convierten en `Result` tras confirmar la salida, verificar su huella y cotejar el intento con la tarea. El revisor espera las dos entregas obligatorias. Una cancelación invalida el inicio pendiente y mantiene los finalizadores hasta confirmar cada parada.

El agente registra una ronda con `poimen pattern consult REF --request-id UUID` antes de enviar una consulta. La referencia identifica la evidencia pendiente. El comando contabiliza la consulta y devuelve un recibo. La comunicación se realiza con el buzón. Repetir el mismo UUID y referencia conserva el recibo. El contador pertenece al nodo y sobrevive a reinicios o sustituciones del intento.

## Verificación y retirada

Consulta el [contrato v2](../protocol/schema/README.md) y sus ejemplos. Las tablas `managed_patterns` y `pattern_outputs` participan en el diario. Antes de volver a una versión anterior, termina o cancela los flujos y espera a que se confirmen las paradas. Conserva una copia coherente del estado. Los lectores antiguos pueden desconocer `Consultation` o las tablas del diario. Para restaurar una versión previa usa la copia anterior a la actualización con el cliente y el daemon correspondientes. Conserva por separado los cambios de Git y los resultados nuevos.

```sh
cargo test --locked -p poimen-daemon --test patterns
cargo test --locked -p poimen-cli --test pattern_plan --test managed_patterns --test control_v2
```
