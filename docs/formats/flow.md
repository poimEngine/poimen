# Flujos de agentes v1

El [documento de ejemplo](../../tests/fixtures/flows/review.json) representa una tarea con dos ramas y una revisión. Un editor puede leerlo, mover nodos y guardar el resultado sin arrancar el daemon, una terminal o un proveedor. El [esquema JSON](flow.schema.json) describe la estructura. La [validación de dominio](../../crates/domain/src/flow.rs) comprueba además las relaciones.

```mermaid
flowchart LR
    plan["plan · brain"] -->|plan/v1| patch["patch · coder"]
    plan -->|plan/v1| checks["checks · tester"]
    patch -->|patch/v1| review["review · reviewer"]
    checks -->|tests/v1| review
```

## Contrato de intercambio

JSON UTF-8 de hasta 1 MiB. La versión es el entero `1`. Se rechazan versiones y campos desconocidos. La biblioteca Rust ofrece `Flow::from_json` y `Flow::to_json`. Ambas operaciones validan el documento. Si se usa otro deserializador, llama a `Flow::validate` antes de compilar o guardar.

| Campo | Significado |
| --- | --- |
| `coordinator` | ID de un nodo del flujo. La designación por sí sola no concede permisos. |
| `nodes[].id` | Nombre único estable dentro del flujo, independiente del índice en la lista. |
| `nodes[].role` | Nombre que se resolverá en el catálogo local. El flujo no puede definir comandos, credenciales ni permisos. |
| `nodes[].output` | Formato de la salida de este nodo, por ejemplo `patch/v1`. |
| `nodes[].inputs` | Lista opcional de entradas obligatorias de nombre único. Cada una tiene `name` y `format`. Un nodo sin entradas recibe el objetivo inicial. |
| `nodes[].position` | Coordenadas lógicas opcionales `x` e `y`, enteros con signo de 32 bits. Se omite si no se ha colocado el nodo. Moverlo conserva su ID. |
| `edges[]` | El productor `from` entrega su salida a la entrada `input` del consumidor `to`. El par de IDs identifica la dependencia. |

Los identificadores, roles y nombres de entrada distinguen mayúsculas y admiten de 1 a 64 letras ASCII, dígitos, guiones y guiones bajos. Los formatos admiten además `.`, `/` y `+` y hasta 128 caracteres. Se comparan literalmente.

Cada entrada se conecta una sola vez. Un productor puede alimentar varios consumidores. El mismo productor solo puede aportar una dependencia por consumidor. Se rechazan referencias ausentes, formatos distintos y ciclos de dependencias obligatorias. La resolución de roles y la aceptación de resultados pertenecen a etapas posteriores.

## Verificación

Ejecuta `cargo test --locked -p poimen-domain --test flow`. Los casos incluyen el recorrido completo de lectura y escritura, la conservación de posiciones opcionales, un nodo repetido y conexiones inválidas. El formato es independiente del protocolo de sesiones y de las plantillas clásicas de `config.toml`.
