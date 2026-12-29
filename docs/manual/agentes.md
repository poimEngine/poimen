# Iniciar un agente con instrucciones

Abre `poimen tui`. En una segunda terminal de la misma cuenta, desde tu
proyecto, ejecuta lo siguiente con dos nombres libres.

```bash
poimen spawn tester --name pruebas --vendor simulator --no-worktree "Revisar el alcance"
poimen spawn coder --name desarrollo --vendor simulator --no-worktree "Preparar el cambio"
poimen agent list
```

El simulador viene en el ejecutable. En el segundo panel verás su nombre,
el compañero `pruebas`, la tarea y las skills. Escribe `whoami` para
actualizar la vista o `exit` para salir. El simulador muestra el encargo sin
ejecutarlo. Si necesitas un modelo, consulta `poimen vendor list` y configura
la CLI del proveedor.

## Lanzar un rol en una copia de Git

Desde un repositorio con al menos un commit, ejecuta `poimen spawn coder --vendor simulator "Revisar el cambio"`. Consulta `worktree` y `worktree_branch` en la respuesta. El rol parte de `HEAD`, por lo que los cambios locales sin confirmar de tu directorio original se quedan allí. En la TUI abre la paleta con `Ctrl-b :` y escribe `spawn coder` para usar el proveedor configurado.

Si aparece `worktree_failed` en la CLI o `worktree failed` en la TUI, comprueba `git status`, `git worktree list` y el directorio `_worktrees` junto al repositorio. Poimen se detiene antes de abrir la pestaña del agente. En un repositorio nuevo, crea el primer commit antes de reintentar. Fuera de Git, el rol usa el directorio actual. Para trabajar explícitamente sobre el directorio original desde la CLI, agrega `--no-worktree`.

Si falla un paso de un patrón, los agentes que ya arrancaron siguen disponibles. La TUI muestra el rol que falló y cuántos se iniciaron. Usa `poimen agent list` antes de volver a lanzar el equipo para evitar duplicar trabajo.

## Exigir una capacidad

Añade este rol a la configuración del usuario. Mantén una única línea
`schema_version = 1` al principio de `~/.config/poimen/config.toml`.

```toml
[roles.inspector]
vendor = "simulator"
required_capabilities = ["instructions"]
skills = ["code-review"]
prompt = "Analiza los cambios y explica los riesgos."
```

Ejecuta `poimen config check` y `poimen role show inspector`. Desde la TUI
abre la paleta con `Ctrl-b :` y escribe `spawn inspector Revisar los cambios`.
Desde la CLI puedes usar `poimen spawn inspector "Revisar los cambios"`.
Con `--cwd` se resuelve la configuración del proyecto de destino.

`missing_capability` indica que el adaptador elegido carece de una función
obligatoria. Poimen lo comprueba antes de crear el árbol de trabajo, la
pestaña o el terminal del agente. El proyecto puede añadir requisitos a
un rol del usuario. Solo el usuario puede quitarlos.

## Saber qué recibió

`poimen spawn` devuelve `delivery`. En un programa iniciado con el rol,
`poimen agent whoami` incluye el mismo registro junto a los compañeros
del espacio de trabajo. `delivery` es nulo fuera del panel correspondiente.
Cada entrada de `delivery.skills` tiene origen, definiciones ocultas, huella
SHA-256 del archivo y motivos de selección. `global` se aplica a todos,
`role` viene del rol y `language` de un archivo como `Cargo.toml`. Una
skill desactivada queda excluida aunque coincidan varias reglas.

El directorio privado `$POIMEN_SKILLS_DIR` contiene `INSTRUCTIONS.md`,
`TASK.json`, `delivery.json` y las guías `<nombre>/SKILL.md`. El directorio
permanece en el área de ejecución local. Evita incluir secretos en la tarea.
El rol y las variables de entorno describen el encargo. Los permisos
efectivos dependen del proceso y de los controles del proveedor.

| Adaptador | Entrega |
| --- | --- |
| `simulator` | Carga la guía y presenta la tarea, los compañeros y las skills. |
| `claude` | Usa la opción `--append-system-prompt-file` de la CLI `claude`. La guía incluye el protocolo integrado cuando está activo y remite a `TASK.json` (resumen del rol y objetivo) incluso sin tarea inicial. El proveedor puede consumir cuota. |
| `generic` | Usado por `codex`, `gemini` y otras CLI. Su primer mensaje, pegado en el terminal, da la ruta de `INSTRUCTIONS.md` y `TASK.json` (rol, límites de permisos y skills) y después la tarea; sin tarea, le pide esperar instrucciones. `TASK.json` lleva el objetivo. Un comando explícito o una shell de reserva recibe los archivos sin pegado automático. |
| `acp` | Usado por hilos estructurados (`:chat`, `poimen thread`, `claude-acp`, `codex-acp`). Si el hilo tiene rol, al abrir el proceso recibe `$POIMEN_SKILLS_DIR` (`0700`) con `INSTRUCTIONS.md`, `TASK.json`, `delivery.json` y sus skills (`0600`), las variables `POIMEN_ROLE`, `POIMEN_PERMISSION_CEILING` y `POIMEN_READ_ONLY` ajustadas al techo efectivo, y un bloque adicional en el primer turno nuevo indicando dónde leerlos. Nunca escribe dentro del directorio de trabajo ni pasa texto largo por argumentos. |

`--no-prompt-paste` no pega nada en el terminal. La presencia de una guía en disco
no acredita que el modelo la haya leído. Comprueba el resultado en el panel.

[Coordinar agentes](coordinacion.md) · [Contrato de los adaptadores](../providers/contract.md) · [Volver al manual](README.md)
