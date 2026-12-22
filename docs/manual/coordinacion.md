# Coordinar agentes desde la CLI o MCP

Abre `poimen tui` y deja el daemon activo. El ejemplo usa tres paneles del mismo espacio.
En otra terminal, con `poimen` en `PATH`, ejecuta las dos órdenes siguientes desde
la carpeta del proyecto. Usa nombres libres.

```bash
poimen spawn brain --vendor simulator --command /bin/sh --name guia --no-worktree
poimen agent start --name revision -- /bin/sh
```

El primer panel es una shell con el rol de coordinación y proveedor simulado.
El segundo puede conversar y entregar resultados. Los hijos de la primera shell
usan el simulador, sin consumir cuota de un modelo.

## Asignar y recibir una tarea

En el panel `guia` ejecuta lo siguiente.

```bash
poimen agent coord identity
poimen agent coord list
poimen agent coord send --target revision --kind brief --payload "Confirma la revisión con la clave rev-41"
```

En `revision` consulta el buzón. Cambia `m1` por el identificador de tu mensaje.
Confirma su procesamiento y entrega la respuesta con la misma clave.

```bash
poimen agent coord inbox --unread
poimen agent coord ack --message-id m1
poimen agent coord deliver --target guia --key rev-41 --payload "Revisión terminada"
```

De vuelta en `guia` registra la espera y consulta el resultado.

```bash
poimen agent coord wait --target revision --key rev-41 --timeout-ms 2000
poimen agent coord read --target revision --key rev-41
poimen agent coord waits
```

La espera reconoce una entrega anterior. Si sigue `pending` al vencer el
plazo, permanece registrada. Consulta `read` de nuevo o cancela con
`poimen agent coord cancel --wait-id wait1` usando el ID real. El estado
`resolved` acredita la recepción de una entrega de ese panel con esa clave.
Comprueba el trabajo antes de aceptarlo. Elige otra clave para una revisión nueva.

## Crear un hijo

Desde `guia`, consulta `poimen agent coord capacity`. Si quedan plazas, ejecuta
`poimen agent coord delegate --role tester --name pruebas --task "Revisar el alcance"`.
Poimen inicia un panel en el mismo espacio con el proveedor de la familia.
En el simulador escribe `whoami` para ver a sus compañeros o `exit` para salir.

El límite inicial es de cuatro sesiones activas, incluida la raíz, y tres niveles
de hijos. La política de memoria del host también puede aplazar el arranque.
El permiso del rol, el límite de acciones y la modalidad de lectura se heredan
con el criterio más restrictivo. Estos controles regulan las operaciones de
Poimen. Cada programa continúa ejecutándose con los permisos de su cuenta del sistema.

## Usar un cliente MCP

Configura el cliente que corre dentro del panel del agente para iniciar un
servidor local por stdio. Si tu cliente admite `mcpServers`, puedes usar esta entrada.

```json
{
  "mcpServers": {
    "poimen": { "command": "poimen", "args": ["mcp"] }
  }
}
```

El cliente debe iniciar el proceso en la sesión del agente y conservar su
conexión al daemon. Una terminal externa puede consultar `poimen mcp --schema`.
Las operaciones con datos requieren una sesión de agente registrada. La
configuración automática del proveedor y su aprobación de herramientas
dependen del cliente.

Prueba `poimen_identity` y `poimen_capacity` sin argumentos. Para leer el
resultado del ejemplo desde el coordinador, usa `poimen_read` con
`{"target":"revision","key":"rev-41"}`. Las herramientas admiten los
mismos campos que `agent coord` con guiones bajos en las claves JSON.

| Error | Qué revisar |
| --- | --- |
| `permission_denied` | Comprueba la identidad, el rol y que el destinatario pertenezca al mismo espacio. |
| `resource_capacity` | Consulta las plazas disponibles y la presión de memoria antes de volver a intentarlo. |
| `idempotency_conflict` | Revisa la clave ya entregada o el nombre del hijo existente. |
| `unsupported_version` | Actualiza el daemon junto con el cliente. Los agentes anteriores necesitan una sesión nueva para utilizar las herramientas. |

[Contrato de coordinación](../protocol/coordinacion.md) · [Instrucciones por rol](agentes.md)
