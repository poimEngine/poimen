# Coordinación local de agentes

El daemon anuncia `agent_coordination_v1` en el saludo local v1. El SDK
rechaza `create_agent` y `coordinate` antes de enviarlos a un servidor que
carezca de esta capacidad. Se conservan el marco v1, las operaciones de
terminal anteriores y el protocolo de recursos v2. Los clientes Rust que
enumeren todas las variantes deben incorporar las nuevas.

## Alcance del canal

`create_agent` recibe programa, argumentos, directorio, espacio, pestaña,
metadatos y una política inicial explícita del operador. El daemon reserva
la sesión bajo la política de recursos habitual. Guarda el agente y la
política juntos antes de iniciar el holder. Las sesiones de agentes
registrados solo solicitan hijos a través de `delegate`. Los agentes antiguos
que carecen de política conservan su terminal y requieren un arranque nuevo
para usar coordinación.

El daemon asocia la sesión Unix del par autenticado al panel, la sesión
y el UUID del intento que figura en SQLite. El puente no acepta un origen,
un espacio, credenciales ni un ejecutable como argumentos de herramienta.
El alcance es local y presupone una cuenta de usuario confiable. El contrato
no aísla procesos hostiles con acceso a los archivos de esa misma cuenta.

`delegate` selecciona un rol configurado en el directorio del padre.
El hijo hereda el proveedor de la familia. Esta entrega admite proveedores
que cargan instrucciones por archivo, `simulator` y `claude`. La política
efectiva limita los permisos a los del padre y del rol. La profundidad
máxima es tres, la raíz tiene profundidad cero y hay cuatro plazas activas
por familia, contando la raíz. La admisión del host puede reducirlas.

## Transporte y operaciones

[rmcp](https://docs.rs/rmcp/3.17.0/rmcp/) usa [stdio](https://modelcontextprotocol.io/specification/latest/basic/transports).
Solo `poimen mcp` abre el servidor. El puente atiende hasta ocho llamadas
simultáneas, cada una por una conexión local autenticada. CLI y MCP crean
la misma solicitud. La respuesta local `coordination` contiene `data`.
La CLI usa `ok` y `data`. MCP entrega ese objeto como `structuredContent`
o devuelve `isError` con un código. [Esquemas de herramientas](coordination-tools.json)
generados por `poimen mcp --schema`.

```json
{"id":2,"type":"coordinate","action":{"op":"wait","target":"revision","key":"rev-41","timeout_ms":2000}}
```

| Operación | Resultado |
| --- | --- |
| `identity`, `list`, `capacity` | Identidad, agentes del espacio o plazas de la familia. |
| `send`, `inbox`, `ack` | Mensaje directo de tipo `brief`, `update` o `question`, una página del buzón o acuse del destinatario. Continuar con `cursor` y el mismo filtro. |
| `delegate` | Panel y sesión nuevos con rol y límites efectivos. |
| `deliver`, `read` | Entrega por clave o lectura sin crear una espera. |
| `wait`, `waits`, `cancel` | Espera de 0 a 3000 ms, dependencias propias o cancelación de una pendiente. |

La clave se vincula al par productor y receptor. Cada transacción de entrega
publica un mensaje y conserva su identificador con el resultado. Repetir
el contenido devuelve el mismo identificador. Cambiarlo produce conflicto.
La transacción de espera busca una entrega previa y reutiliza la espera
existente. La notificación local despierta al lector sin consultar la
pantalla. Cancelar mantiene la espera cancelada aunque después llegue la entrega.
Los mensajes ordinarios y los acuses nunca resuelven una dependencia por clave.
La validación de evidencias, revisiones y ciclos es un paso posterior.

## Persistencia y retirada

SQLite añade `agent_policies`, `agent_deliveries` y `coordination_denials`.
El registro de rechazos guarda las últimas 1024 entradas con hora, panel y
clase de operación. Los resultados siguen disponibles al purgar el buzón.
Para retirar el cambio, terminar los hijos y los clientes MCP, conciliar
las entregas pendientes, conservar una copia SQLite consistente y volver a
la pareja de cliente y daemon anterior. Conservar las tablas adicionales.
Un daemon previo desconoce los límites nuevos de delegación.

`cargo test --locked -p poimen-cli --test coordination` comprueba dos vías
reales dentro de PTY, un espacio ajeno, reinicio, límites y reintentos.
`python3 -B tests/integration/coordination.py /ruta/a/poimen` repite la
prueba sobre el binario combinado.
