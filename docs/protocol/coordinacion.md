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

## Evidencia local y ciclos

El saludo v1 anuncia también `agent_evidence_v1`. La CLI, el puente MCP y el SDK
exigen ambas capacidades para `submit` y `expect`. Ante un daemon anterior
devuelven `unsupported_version` sin reenviar la operación como una entrega simple.
Las otras doce herramientas conservan su forma. `identity` añade `attempt_uid`.
El contrato v2 de recursos se conserva. Los clientes Rust exhaustivos deben
contemplar las dos variantes y el error `invalid_evidence`.

```json
{"id":3,"type":"coordinate","action":{"op":"expect","target":"revision","key":"informe-42","input_revision":"r42","format":"text","timeout_ms":0}}
```

```json
{"id":4,"type":"coordinate","action":{"op":"submit","target":"guia","key":"informe-42","input_revision":"r42","format":"text","payload":"ok","sha256":"2689367b205c16ce32ed4200942b8b8b1e262dfc70d9bc9fbc77c49699a4f1df"}}
```

El daemon obtiene el intento del panel de origen registrado. La clave y la
revisión admiten de 1 a 128 bytes sin espacios ni controles ASCII. La huella
usa 64 dígitos hexadecimales minúsculos sobre los bytes UTF-8 del contenido
exacto, hasta 8192 bytes. Se comprueba la revisión declarada frente a la
solicitada. El daemon carece de conocimiento externo sobre el checkout real.

| Formato | Validación |
| --- | --- |
| `text` | Contenido distinto de espacios en blanco y sin NUL. |
| `json` | Objeto JSON. |
| `table/v1` | Objeto con `reference` de texto, `unit` igual a `ms` y `rows` con al menos una fila. Cada fila contiene `name` de texto y `value` numérico, finito y no negativo. Se rechazan nombres o referencias en blanco y campos adicionales. |

La primera publicación o espera fija el modo de la clave. En modo verificado,
fija también el intento, el formato y la revisión. Un cambio de contrato o una
huella incorrecta devuelve `invalid_evidence`. Una publicación distinta con
una huella válida sobre una clave ocupada devuelve `idempotency_conflict`.
Para corregir una salida ya guardada se utiliza una clave nueva.

La transacción une el mensaje con la entrega y la espera. Si el mensaje
llega primero, la espera vuelve a comprobar los bytes guardados. Si la espera
ya existe, el envío comprueba los datos antes de crear el mensaje. Solo una
espera pendiente recibe `outcome`, `evidence.accepted_at_ms` y `artifact_ref`.
El valor `poimen:message:<id>:sha256:<huella>` permite al controlador de
[ejecución](../manual/ejecucion-durable.md) verificar el contenido en `Accept`.
El resultado se conserva después de rotar el buzón. Un `ack` del destinatario
graba `evidence.acknowledged_at_ms` por separado, incluso tras esa rotación.

La búsqueda de ciclos recorre únicamente dependencias pendientes del mismo
espacio. Incluye `register-wait` con varios destinos, `wait` y `expect`.
Rechaza un ciclo con `invalid_request` y revierte la escritura. Una espera
que se resuelve en la propia transacción jamás bloquea la dirección inversa.
Una espera cancelada conserva su estado aunque reciba un resultado posterior.

## Persistencia y retirada

SQLite mantiene `user_version=1`. A `agent_policies`, `agent_deliveries` y
`coordination_denials` se suma `agent_evidence` con la clave compuesta
`(producer,recipient,result_key)`, `attempt_uid`, `input_revision`, `format`,
`sha256` y las fechas de aceptación y procesamiento. Dos disparadores impiden
a escritores anteriores completar una espera verificada sin su recibo.
Las entregas históricas simples se conservan en su modo original.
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
