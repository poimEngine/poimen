# Qué puedes hacer desde la TUI

Revisión de la interfaz del 27 de diciembre de 2026. La segunda columna recoge controles de Poimen, incluidos los que solo aparecen en la paleta. La tercera indica qué operaciones requieren la CLI o editar un archivo.

Pulsa `Ctrl-b` y luego `:` para abrir la paleta desde una terminal. En `NAV` basta con `:`. Pulsa `Ctrl-\` para entrar en `NAV` y `?` para consultar los atajos.

| Área | Desde la TUI | Fuera de la TUI |
| --- | --- | --- |
| SSH | `[SSH]`, `:ssh`, destinos configurados, alias de OpenSSH y acceso por un par de la red. `Hosts → Attach` abre Poimen remoto. | Guarda alias, identidades y saltos en `~/.ssh/config`. Configura `mesh.ssh_port` en el equipo que recibe la conexión. |
| Red | `N` abre la configuración, emparejamiento, invitaciones, miembros, solicitudes y diagnóstico. `View permissions` muestra los permisos. `:remote ID SESIÓN [write]` entra en una sesión existente. | `poimen mesh grant`, `revoke`, `terminals`, `ssh ID on/off` y `quota` gestionan los permisos. `relay`, `tunnel` y `propose` no tienen controles propios. |
| Sesiones y recursos | Crear, dividir, enfocar y detener sesiones. Renombrar y cerrar pestañas y workspaces. `T` muestra procesos y RAM. | `poimen inspect` da detalles de diagnóstico. `poimen resources` muestra reservas y criterios de admisión. `policy` y `validate` se ejecutan desde la CLI. |
| Git, PR e issues | `G` abre cambios por worktree, diff, preparación de archivos y commit. `:issue URL [rol]` muestra una vista previa. | `poimen pr show/create/propose/link` y `poimen issue start/comment/assign/close`. La revisión, autorización, ejecución y limpieza de scripts se hacen con `poimen worktree`. |
| Configuración y plugins | `:reload`, configuración de red y `:plugins` para revisar, aprobar, recargar y detener plugins. | `poimen config init/path/show/check/explain`, `poimen vendor list` y `poimen plugin check`. Edita los atajos y el tema en los archivos de configuración. |
| Roles y habilidades | `R`, `S`, `:spawn`, `:role new`, `:role add-skill`, `:skill new`, `:skill global` y `:catalog` para revisar e intercambiar definiciones. | Quitar una habilidad de un rol o eliminar el rol con `poimen role remove-skill/delete`. Para deshabilitar, restablecer o explicar una habilidad usa `poimen skill disable/reset/explain`. |
| Conversaciones | `C` o `:chat` abre hilos, mensajes, permisos, solicitudes y cola. | `poimen thread rename/close/delete` administra el ciclo de vida del hilo. Salir del chat con Esc no elimina la conversación. |
| Flujos y agentes | `P` abre patrones. `:work` permite seguir ejecuciones, consultar resultados, responder, cancelar y reanudar. `:work submit` revisa el flujo antes de iniciarlo. | `poimen pattern plan` genera el plan por CLI. La mensajería entre agentes, las esperas y las operaciones autenticadas de `agent coord` tienen su propia interfaz de programación. |

## Prioridades sugeridas

1. **Permisos por equipo**. Mostrar en la misma ficha los accesos a workspaces, terminales y SSH, con cuotas y confirmación de los cambios.
2. **PR e issues**. Integrar la revisión de la rama y de la propuesta en la vista de cambios antes de publicar.
3. **Configuración y diagnóstico**. Mostrar los valores efectivos, el archivo de origen y los errores de validación junto a la recarga.

Las interfaces de automatización como `control`, MCP y las operaciones de bajo nivel de `pane` tienen usos distintos de los controles interactivos. Los procesos internos `daemon`, `holder` y `plugin-host` quedan fuera de esta comparación.
