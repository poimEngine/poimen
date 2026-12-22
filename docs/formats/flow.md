# Flujos de agentes v1

El [documento de ejemplo](../../tests/fixtures/flows/review.json) representa una tarea con dos ramas y una revisión. Un editor puede leerlo, mover nodos y guardar el resultado sin arrancar el daemon, una terminal o un proveedor. El [esquema JSON](flow.schema.json) describe la estructura. La [validación de dominio](../../crates/domain/src/flow.rs) comprueba además las relaciones.

```mermaid
flowchart LR
    plan["plan · brain"] -->|json| patch["patch · coder"]
    plan -->|json| checks["checks · tester"]
    patch -->|text| review["review · reviewer"]
    checks -->|json| review
```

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

`poimen pattern run` sigue usando los nombres de las plantillas clásicas. El archivo compartido se abre con `pattern plan`. La ejecución automática desde archivo sigue pendiente.

## Controlador local

El escritor de confianza registra `ResourceCommand::RegisterPattern` con una petición estable, el espacio y el objeto compilado. La transacción inicial persiste el grafo y su revisión en `Run.spec.pattern` junto a la tarea, los nodos, las dependencias y el recibo. Un reintento conserva el objeto compilado y el ID de petición. Cada cambio posterior exige la versión vigente de `Run`. [Protocolo de ejecución](../manual/ejecucion-durable.md)

Después de `Begin`, el integrador debe llamar al controlador con la observación autorizada de List o Watch. `claim_ready` valida la revisión y confirma `Start` antes de devolver un único intento nuevo y las entradas aceptadas por puerto. Tras una interrupción, los intentos activos requieren reconciliación por UID. El inicio de un proceso requiere comprobaciones adicionales de permisos, admisión y registro del agente. La biblioteca todavía no inicia proveedores a partir del flujo.

`Action::Consult` registra una referencia de evidencia y una ronda por nodo antes de solicitar otra consulta. Una petición repetida conserva su recibo. Al registrar la tercera ronda, `Run` y `Task` quedan en `waiting` con motivo `consultation_limit`. El contador sobrevive a reinicios y sustituciones del intento. Una reanudación explícita permite procesar resultados, pero no concede una cuarta ronda.

La proyección añade `Consultation` con `node_uid`, `attempt_uid`, `round` y `evidence_ref`. Se conserva hasta purgar la ejecución. El protocolo de control público no añade operaciones. Antes de volver a una versión anterior, termina o cancela las ejecuciones gestionadas, libera los artefactos y purga las ejecuciones con consultas usando el escritor actual. Conserva una copia coherente del estado previo al cambio. Un lector anterior puede desconocer ese tipo de registro.

```sh
cargo test --locked -p poimen-daemon --test patterns
cargo test --locked -p poimen-cli --test pattern_plan
```
