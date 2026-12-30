# Catálogos locales

Usa `poimen catalog` en la CLI o `:catalog` en la TUI. Puedes revisar y editar definiciones sin iniciar agentes. El directorio desde el que abres Poimen determina el proyecto. En la paleta usa rutas sin espacios.

## Preparar una plantilla

```sh
poimen catalog list
poimen catalog show pattern tests-first
poimen catalog copy pattern tests-first pruebas --project
```

El último comando muestra el destino, el orden de precedencia, los roles y las dependencias. Devuelve `status="waiting"`, una lista `lines` y una huella `receipt`. Revisa la propuesta y repite el comando añadiendo `--accept` seguido de la huella devuelta. Si el contenido propuesto, la configuración o el destino cambian, vuelve a revisarlo. Una escritura completada devuelve `status="saved"` y los nombres en `imported`.

En la TUI escribe `:catalog copy pattern tests-first pruebas --project`. Usa `j` y `k` para recorrer la propuesta, `Esc` para descartarla o `y` para guardar. Una vez guardada puedes asignar el nodo `red` con `:catalog assign pruebas red reviewer --project`. Vuelve a confirmar. Para comprobar el plan desde la CLI usa el identificador de tu revisión.

```sh
poimen catalog show pattern pruebas
poimen pattern plan @pruebas --revision abc -- "Revisar el módulo de pagos"
poimen catalog export pattern pruebas pruebas.json
```

`pattern start @pruebas` requiere espacio de trabajo, revisión y objetivo. Consulta [cómo iniciar un flujo y leer sus resultados](../formats/flow.md). Un intento en marcha conserva su entrega privada. Un cambio de dependencias puede detener el siguiente lanzamiento con motivo `operator`. Restablece la configuración autorizada para reanudar, o cancela y prepara otra ejecución.

## Compartir definiciones

| Operación | Ejemplo en la paleta |
|---|---|
| Ver orígenes y restricciones | `:catalog show role reviewer` |
| Copiar un rol | `:catalog copy role tester qa` |
| Crear una skill a partir de otra | `:catalog copy skill debug diagnostico` |
| Adjuntarla al rol ya guardado | `:role add-skill qa diagnostico` |
| Exportar el rol | `:catalog export role qa qa.toml` |
| Importar roles | `:catalog import role qa.toml --project` |
| Importar una skill | `:catalog import skill diagnostico SKILL.md` |
| Importar un flujo | `:catalog import pattern pruebas pruebas.json --project` |

Las exportaciones crean archivos nuevos privados. Revisa los prompts y cuerpos de skills antes de compartirlos. El [formato de flujo v1/v2](../formats/flow.schema.json) solo transporta la estructura, personas (tratadas como datos), tópicos y referencias a roles locales. Se comprueban los puertos, los ciclos, los roles, los proveedores/modelos dentro de los límites del rol y las reglas de topología. Una plantilla no puede definir comandos de proveedor ni conceder permisos. Las copias de roles limitan el techo a `edit`, desactivan la delegación y retiran la prioridad `lead`. La importación de roles valida el lote completo antes de sustituir las entradas indicadas en el TOML.

Para crear, duplicar, validar o borrar patrones directamente desde la CLI con guardado explícito en `--project` o `--user`, usa `poimen pattern new|duplicate|validate|delete` (ver [Flujos de agentes v1 y v2](../formats/flow.md)). CLI, TUI, `pattern plan` y `pattern start` comparten la misma precedencia `proyecto > usuario > incluido`.

El ámbito por defecto es `--user`. Los roles se combinan campo a campo en orden de prioridad de proyecto, Lua del usuario, TOML del usuario e integrados. Para skills y flujos gana el primer documento disponible en proyecto, usuario e integrados. Los globales están protegidos frente al proyecto.

| Ámbito | Directorio | Roles | Skills | Flujos |
|---|---|---|---|---|
| Usuario | `${XDG_CONFIG_HOME:-$HOME/.config}/poimen` | `config.toml` | `skills/NOMBRE/SKILL.md` | `patterns/NOMBRE.toml` |
| Proyecto | `.poimen` | `config.toml` | `skills/NOMBRE/SKILL.md` | `patterns/NOMBRE.toml` |

Para retirar una sustitución restaura la copia previa del archivo. Si añadiste una definición nueva, quita únicamente su tabla TOML o su archivo local. Comprueba el resultado con `catalog show`. En la TUI usa `:reload` tras editar archivos por fuera de Poimen.

Para scripts antiguos, `role import ARCHIVO` sigue guardando directamente los lotes de nombres nuevos. Un conflicto devuelve `waiting`. Usa `--preview` para exigir revisión incluso para un lote nuevo. La CLI devuelve 0 para lectura, espera o guardado correctos, 1 para errores de datos o de escritura y 2 para uso incorrecto.

## Elegir skills para una sesión

```sh
poimen spawn coder --skill debug --no-skill write-tests "Investigar la regresión"
```

En la paleta usa `:spawn coder --skill debug --no-skill write-tests Investigar la regresión`. Coloca las opciones antes de la tarea. Las demás skills se heredan. Las prohibiciones de configuración prevalecen sobre `--skill`. El agente puede consultar `$POIMEN_SKILLS_DIR/delivery.json` para ver el origen, los motivos y la huella de cada skill entregada.

Cada agente recibe una copia privada de sus skills al arrancar. Crear, editar, adjuntar, desactivar o restaurar una skill no cambia la copia de un agente que ya está en marcha: se aplica la próxima vez que arranque. Por eso los comandos `skill` y `role add-skill` responden con `"takes_effect": "next_start"`.

En la TUI, `R` (`:roles`) y `S` (`:skills`) abren el estudio interactivo de **Roles, Skills y Lanzamiento (`1:Roles` / `2:Skills` / `3:Spawn`)**:
- Todo selector de rol (Roles, Spawn y el formulario de agentes del Estudio de Patrones) incluye **`+ nuevo rol…`**; al guardar regresa automáticamente con el nuevo rol seleccionado.
- El editor de roles muestra vendor/modelo entre los configurados (marcando los instalados en `PATH`), `fallback`, `must_differ_from`, `worktree`, techo de permisos, edición del `prompt` en `$EDITOR` (`Ctrl-e`), casillas de skills (`c`) y el impacto previo (agentes vivos y patrones que usan ese rol). Guardar en `--project` sigue impidiendo definir vendors o subir permisos.
- El editor de skills permite crear desde plantilla con front matter YAML validado (`n`), editar `SKILL.md` en `$EDITOR` (`e`), ver la precedencia ganadora y niveles sombreados, alternar `global` (`g`) o `disabled` (`d`), asignar a roles con casillas (`a`) y restaurar una incluida (`r`).
- La pestaña **Spawn (`3`)** marca las skills heredadas del rol y permite activar/desactivar skills solo para ese lanzamiento concreto. Al guardar un rol o una skill se listan los agentes vivos afectados recordando que el cambio surte efecto en `next_start`.

## Plantillas incluidas

- **10 patrones reales por eventos (Flow v2):** `@orchestrator-worker`, `@hierarchical`, `@blackboard`, `@market`, `@reflection-loop`, `@tdd`, `@agentcoder`, `@mutation-testing`, `@planner-workers-reviewer` y `@self-debug`. Cada uno define `kind`, guía (`summary`, `when_to_use`, `example`), `persona` por agente, tópicos con `max_messages` en todos los bucles y grupos de consumo para sus réplicas. Se ejecutan con `poimen pattern run <PATRÓN> "<OBJETIVO>" --confirm` y se controlan con `poimen pattern runs|status|pause|resume|stop`.
- **Estudio de Patrones en la TUI (`P`, `<Space>p` o `:patterns`):** abre la galería ordenada por precedencia (`[P]` proyecto > `[U]` usuario > `[B]` incluido) con diagrama real de cajas y flechas (Unicode y `--ascii`, con tópicos en marco doble `╔═══╗`/`<===#===>` distinguibles sin color), navegación `hjkl`/flechas con scroll automático en `80×24`, vista árbol alternativa (`t`), guía (`g`), vista TOML de solo lectura (`m`), validación en vivo con la ruta del campo, edición directa (`a` agente, `T` tópico, `c` conectar/desconectar, `s` iniciador, `o` coordinador, `x` borrar, `e`/`Enter` formulario del nodo con `Ctrl-e` para editar `persona` en `$EDITOR`), creación desde cero o plantilla (`N`), duplicación (`y`), guardado explícito en proyecto o usuario mostrando la ruta exacta (`w`), borrado (`D`, protegidos los incluidos) y ejecución con objetivo o tarea del backlog (`r`).
- **10 plantillas DAG estáticas (Flow v1):** `@coordinator-workers`, `@hierarchy`, `@blackboard-dag`, `@proposal-selection`, `@iterative-review`, `@tests-first`, `@independent-tests`, `@mutation-testing-dag`, `@module-coverage` y `@memory-debugging`, conservadas con nombres honestos para ejecuciones DAG deterministas.
- **Patrones ordenados clásicos:** `pattern run` conserva `feature-flow`, `bugfix-fast` y `audit-hardening`.

Las pruebas, mediciones y revisiones corresponden a los agentes y herramientas elegidos; para comprobar comandos reales con código de salida y salida recortada, usa `poimen run-checks` o la herramienta MCP `poimen_run_checks`.
