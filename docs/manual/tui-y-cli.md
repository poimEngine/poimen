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
| [Conversations](tui-threads.md) | `C` or `:chat` opens threads. Press `F1` for actions, `Tab` to switch views, `/` to find a turn or `Ctrl+O` to attach files. You can rename a thread or close its agent from the action menu. | `poimen thread delete T --yes` deletes the thread. `poimen thread read T` retrieves older text. |
| Cuentas y uso | Desde `Actions` (busca «cuentas», «uso», «límites» o el proveedor) o con `:accounts` y `:usage`. Agrupa por producto y cuenta, distingue predeterminada (`*`) de activa (`[USO]`), muestra porcentajes, reinicios, antigüedad e historial por hora, día, semana o mes, y permite añadir, elegir, verificar, renombrar o desvincular confirmando el alcance sin tocar procesos ya abiertos. | `poimen account login ALIAS` ejecuta el inicio de sesión oficial del proveedor; `poimen account quota` y `poimen account history` consultan las lecturas en JSON o tabla desde la CLI. |
| Flujos y agentes | `P` abre patrones. `:work` permite seguir ejecuciones, consultar resultados, responder, cancelar y reanudar. `:work submit` revisa el flujo antes de iniciarlo. | `poimen pattern plan` genera el plan por CLI. La mensajería entre agentes, las esperas y las operaciones autenticadas de `agent coord` tienen su propia interfaz de programación. |

## Recorrido rápido: Cuentas y uso desde Actions

1. Abre **Actions** (`F1`, `Space` en `NAV` o botón `[Actions]`) y escribe `cuentas`, `uso`, `límites` o el nombre del proveedor (`claude`, `codex`, `antigravity`, `gemini`), o ejecuta `:accounts` / `:usage`.
2. Recorre la lista con `j`/`k`, flechas o la rueda del ratón: la cabecera de columnas y el indicador de posición (`1/5`) permanecen visibles en terminales de `80×24` y en modo ASCII puro.
3. Pulsa `d` o `Enter` para abrir **Detalles** y `h` (o teclas `1`–`4`) para consultar el **Historial** por hora, día, semana o mes, con origen, cobertura y separación estricta entre cuota del proveedor, créditos prepago, gasto por API y actividad local (`observed_by_poimen`).
4. Pulsa `e` (**Elegir**) para seleccionar el perfil de los nuevos agentes e hilos del workspace, `a` (**Agregar**) o `m` (**Gestionar**) para verificar, conectar, renombrar, fijar como predeterminada o desvincular; cada cambio confirma su alcance y conserva intactos los procesos ya abiertos.
5. Pulsa `Esc` para volver a la vista anterior sin desplazar la conversación ni perder el borrador de `:chat`.

## Prioridades sugeridas

1. **Permisos por equipo**. Mostrar en la misma ficha los accesos a workspaces, terminales y SSH, con cuotas y confirmación de los cambios.
2. **PR e issues**. Integrar la revisión de la rama y de la propuesta en la vista de cambios antes de publicar.
3. **Configuración y diagnóstico**. Mostrar los valores efectivos, el archivo de origen y los errores de validación junto a la recarga.

Las interfaces de automatización como `control`, MCP y las operaciones de bajo nivel de `pane` tienen usos distintos de los controles interactivos. Los procesos internos `daemon`, `holder` y `plugin-host` quedan fuera de esta comparación.
