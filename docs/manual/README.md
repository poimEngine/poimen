# Manual de uso de Poimen (`poimEngine`)

> Para empezar, abre la [Wiki de Poimen](https://github.com/poimEngine/poimen/wiki). Encontrarás una [primera sesión guiada](https://github.com/poimEngine/poimen/wiki/Primera-sesion), los [atajos de la TUI](https://github.com/poimEngine/poimen/wiki/Atajos) y [ejemplos de la CLI](https://github.com/poimEngine/poimen/wiki/Comandos). Este manual incluye además las comprobaciones técnicas del motor local.

---

[Coordinar agentes con la CLI y MCP](coordinacion.md)
[Elegir máquina y esperar capacidad](capacidad.md)

## 1. Qué es Poimen

**Poimen** es un runtime persistente en Rust para shells y agentes de código (estilo `tmux` diseñado desde cero para agentes):

- **Persistencia real:** cada sesión vive en su propio proceso `poimen holder` dueño del PTY y del estado de pantalla VT (`alacritty_terminal` + `vte`). Si cierras la TUI, te desconectas o muere el `poimen daemon`, tus shells y agentes **siguen vivos** con el mismo PID y pantalla intacta.
- **Motor + TUI (sin GUI):** `poimEngine/poimen` es únicamente el motor de terminal, la TUI interactiva, la CLI programable y el SDK público (`poimen-sdk`). La interfaz gráfica vive aparte en `poimen-app`.
- **Coordinación multi-agente:** topología estable (`machine`/`workspace`/`tab`/`pane`), variables `POIMEN_*` inyectadas automáticamente, bus durable de mensajes y esperas (`waits`) en SQLite (`0600`), y CLI JSON con códigos de salida estrictos (`0`/`1`/`2`).
- **Control de memoria y limpieza segura:** colas acotadas con drenaje justo, límites `[terminal]`, limpieza de árboles de procesos por cgroup v2 delegado (o fallback `/proc` honesto) y políticas avanzadas en `poimen-lowmem`.

---

## 2. Compilación e instalación rápida

Requiere Rust `1.96.1` (vía `rustup`):

```bash
cd /home/apolo/poimEngine/poimen
~/.cargo/bin/cargo +1.96.1 build --release --locked --bin poimen
```

La primera compilación tarda unos minutos, porque optimiza el ejecutable completo para que cada terminal ocupe menos memoria. Para probar un cambio, usa `cargo build` sin `--release`.

El binario queda en:
```text
/home/apolo/poimEngine/poimen/target/release/poimen
```

Opcional: crea un enlace simbólico en tu `PATH` para invocar solo `poimen`:
```bash
mkdir -p ~/.local/bin
ln -sf /home/apolo/poimEngine/poimen/target/release/poimen ~/.local/bin/poimen
poimen --help
```

Para comprobar el binario en seis sesiones aisladas, sigue la [guía de validación local](validacion-local.md). Incluye reinicio del daemon, memoria, eco del PTY y limpieza de procesos.

### Directorio de ejecución (`runtime-dir`)
La instancia habitual usa directorios privados separados. Los sockets y metadatos de procesos viven en `$XDG_RUNTIME_DIR/poimen`. macOS no define esa variable: allí Poimen usa la carpeta privada que el sistema da a cada usuario, `poimen` dentro de `getconf DARWIN_USER_DIR`. El buzón, los contadores de IDs y el directorio de historial viven en `$XDG_STATE_HOME/poimen` o `~/.local/state/poimen`. Los ajustes siguen bajo `$XDG_CONFIG_HOME/poimen` o `~/.config/poimen`.

Para aislar una prueba en otra shell usa un directorio temporal privado y conserva la ruta mientras trabajes.

```bash
prueba=$(mktemp -d)
export XDG_RUNTIME_DIR="$prueba/run" XDG_STATE_HOME="$prueba/state"
export XDG_CONFIG_HOME="$prueba/config"
unset POIMEN_RUNTIME_DIR POIMEN_SOCKET
poimen tui
```

El daemon migra la base anterior al primer arranque. Consulta [cómo comprobar y recuperar el estado](estado-local.md) antes de retirar una instalación previa.

---

Para desarrollar controladores, consulta [cómo versionar recursos y resolver escrituras concurrentes](recursos-versionados.md).
Para coordinar tareas locales, consulta el [modelo de ejecución durable](ejecucion-durable.md).

## 3. Usar la TUI interactiva (`poimen tui`)

```bash
poimen tui          # TrueColor + bordes configurables (auto-arranca el daemon)
poimen tui --ascii  # Modo ASCII puro (sin colores ni bordes Unicode)
```

Al abrir `poimen tui`:
1. Arranca el daemon automáticamente si no está corriendo.
2. Si ya tenías sesiones vivas, se reconecta a ellas conservando sus pantallas VT; si no hay ninguna, abre `s1`.
3. La **barra superior** muestra el host, el workspace activo, el modo y el acceso de escritura. Cuando hay espacio incluye el consumo de memoria. El encabezado de cada panel conserva su sesión y PID.

### Encontrar una acción sin recordar el atajo

Haz clic en **Actions** en la barra inferior. Desde una terminal pulsa `Ctrl-b`, suelta las teclas y pulsa `Espacio`. Si personalizaste el prefijo, úsalo en lugar de `Ctrl-b`. En `NAV` pulsa `F1`. También puedes escribir `:actions` en la paleta.

Escribe lo que quieres hacer. El buscador acepta palabras en español e inglés, en cualquier orden y sin distinguir tildes. Prueba `renombrar pestaña`, `dividir panel`, `ssh` o `memoria`. Las etiquetas siguen en inglés. A la derecha aparece el comando equivalente cuando hay espacio.

- Usa las flechas, `Tab`, `Mayús+Tab` o la rueda para recorrer los resultados. La línea inferior explica la acción seleccionada.
- Pulsa `Enter` o haz clic en una fila para abrirla. Al renombrar o cerrar, comprueba el identificador de la pestaña o del workspace activo. El cierre requiere otra confirmación.
- Pulsa `Ctrl-u` o **Clear** para borrar la búsqueda. `Esc` cierra el menú. El texto que escribes o pegas en el buscador solo filtra la lista.

### Modos de foco y escape universal (`Ctrl+\`)
- **`PTY` (por defecto):** todas las teclas — incluido **`Ctrl+C`** y **`Esc`** — pasan directo al shell/agente del pane enfocado (`vim`, `nvim`, `k9s`, `claude`, `codex`). Poimen nunca secuestra `Ctrl+C` ni `Esc`.
- **Escape Hatch universal del PTY (`Ctrl+\`, contrato `10 §3.5`):** pulsar **`Ctrl+\`** desde `PTY` sale de golpe al modo navegación (`NAV`). Si necesitas enviar `Ctrl+\` (`SIGQUIT`, `0x1c`) explícitamente al proceso dentro del pane, ejecuta **`:send-sigquit`** desde la paleta de comandos.
- **`PREFIX` (`Ctrl-b`):** arma un comando de control de Poimen.
- **`NAV` (`Ctrl+\`, `Ctrl-b e` o `Ctrl-b Tab`):** navega por el árbol Neo-tree de workspaces/tabs/panes, abre los modales de **Roles (`R`)**, **Skills (`S`)** o **Ayuda (`?`)**, o dispara acordes `<Space>` (`Enter` vuelve a `PTY`).

### Workspaces, múltiples Tabs, barra Neo-tree y panel de Agentes (estilo Herdr + LazyVim)
Cuando hay sesiones con topología (`w1`/`w2`, `t1`/`t2`), la TUI muestra:
- **Barra de pestañas**. Haz clic en una pestaña para activarla. Cada una conserva su propia distribución de paneles. Al navegar con `H` y `L` en `NAV`, la barra se desplaza para mantener visible la pestaña activa. A la derecha encontrarás `[Rename tab]`, `[+Tab]` y `[+WS]`.
- **Explorador `Workspaces` (estilo Neo-tree):** árbol colapsable `Workspace → Tab → Pane` en la parte superior del sidebar (`▸`/`▾`), filtrable en vivo con `/`.
- **Panel `Agents` (estilo Herdr):** lista en tiempo real en la parte inferior del sidebar ordenada por prioridad (`! blocked`, `● working`, `○ idle`, `? unknown`) mostrando identidad neutral `@nombre [rol·vendor]` y badge de atención no vista (`!N`) en la barra superior; haz clic en cualquier agente o pulsa `Ctrl-b !` para saltar directo a su workspace/tab/pane.
  - **Atención compartida entre clientes (#71):** cuando miras un agente que te necesitaba (lo enfocas, haces clic o saltas con `Ctrl-b !`), deja de contar como no visto en todas las TUI conectadas, no solo en la tuya. Cuando un agente que no estás mirando empieza a esperar, la TUI pide al terminal una notificación (OSC 9; Ghostty y otros la muestran en el escritorio) con solo el nombre del panel, nunca su contenido. Al abrir la TUI no se notifica lo que ya esperaba. Desactívala con `attention_notify = false` en `[tui]`. Tras reiniciar el daemon, un agente que seguía esperando puede volver a contar como no visto.
- **Estado `unknown` (`?`):** un terminal en marcha sin pantalla en vivo ni espera de la que deducir su estado, por ejemplo uno de otra pestaña, se muestra como `unknown` en vez de suponer `idle`. Una pregunta de aprobación en pantalla nunca se lee como `done`. Un agente suspendido con Ctrl+Z conserva su marca (`[Cl]`, `[Cx]`, `[Gm]`) aunque la shell ejecute después otras herramientas.
- **Candado de observación solo lectura `[RO]` (`06.8` / `06.10`):** los roles de solo lectura (`reviewer`, `auditor`, `researcher`, `architect`) arrancan bloqueados en `[RO]` para observar sin enviar teclas por accidente; alterna en cualquier momento con `Ctrl-b l`, `Space a l`, `:ro`, `:intervene` o clic en `[RO]`/`[RW]` en la barra superior.
- **Modales interactivos clickeables (`[Roles]`, `[Skills]`, `[Diff]`, `[Tasks]`, `[Hosts]`, `[Network]`, `[Patterns]`, `[?]`):** pulsa `R`, `S`, `G`, `T`, `M`, `N`, `P` o `?` en `NAV` (o haz clic en la barra superior) para abrir el modal centrado:
  - **Roles (`R`):** lista los 8 roles integrados (`brain`, `coder`, `reviewer`, `auditor`, `tester`, `researcher`, `docs`, `architect`) y tus roles personalizados con `permission_ceiling` y `RO`/`RW`; haz clic o pulsa `Enter` en `[Spawn]` para lanzar ese rol en un tab nuevo, o clic en `[+Role]`.
  - **Skills (`S`):** lista el catálogo de 3 niveles (`built-in`/`user`/`project`); haz clic o pulsa `Space` para activar/desactivar `[global]`, o clic en `[+Skill]`.
  - **Git Changes / Diff (`G` / `Space g d` / `:diff`):** vista estricta de Git agrupada por **repositorio → worktree** (`06.1`) con conflictos (`!`), Staged, Unstaged, Untracked (`U`), `detached HEAD` y detección de binarios; incluye diff ANSI unificado, stage (`s`), unstage (`u`), refresco (`r`) y `:commit <mensaje>`.
  - **Tasks / `lowmem` (`T` / `Space l` / `:tasks`):** tabla estilo `htop`/`k9s` (`06.7`) con sesión, PID, agente/rol, workspace/tab, RAM atribuida total y por sesión, estado, candado `[RO]`/`[RW]`, `[Focus]` y `[Stop]`.
  - **Hosts (`M`, `Space m` o `:hosts`)** reúne el equipo local y las máquinas WireGuard de `[machines.<name>]`. Pulsa `Enter` sobre una máquina para conectar por SSH en una pestaña dedicada. Debajo se reserva espacio para la primera solicitud de acceso y un resumen de la red de Poimen.
  - **Network (`N`, `:mesh` o `:network`)** abre las [opciones de red](#red-de-poimen-desde-la-tui). Puedes crear una red, unirte, invitar a otros equipos, revisar solicitudes, consultar permisos y ejecutar el diagnóstico.
  - **Patterns multi-rol (`P` / `Space p` / `:patterns` / `:pattern run <nombre> [tarea]`):** 3 patrones integrados (`feature-flow`, `bugfix-fast`, `audit-hardening`) + patrones propios en TOML/Lua, vista previa en árbol ASCII (`11 §8` / `09 §3`) y lanzamiento `[Run]` de todo el equipo en tabs dedicados.
  - **Ayuda (`?`):** chuleta contextual K9s/Vim con `Ctrl+\`, `[RO]`, prefijo `Ctrl-b`, acordes `<Space>` y paleta `:`.

### Abrir una terminal SSH

Pulsa **[SSH]** en la barra superior o elige la pestaña **SSH** dentro de **Hosts** o **Network**. También puedes pulsar `Ctrl-b`, luego `:` y escribir `ssh`.

- **Conexión directa**. Elige **New connection** y escribe un alias de OpenSSH, `ana@servidor:2222` o `ana@[2001:db8::1]:2222`. El usuario y el puerto son opcionales. También puedes abrir la ficha con `:ssh ana@servidor:2222`.
- **Máquina configurada**. Las filas **Host** usan los datos de `[machines.<nombre>]`. Desde **SSH** abres una shell. Desde **Hosts → Attach** abres la TUI de Poimen instalada en el destino.
- **Red de Poimen**. Elige una fila **Network** o pulsa `s` sobre una máquina en **Peers**. Comprueba el identificador completo e indica el usuario o deja el campo vacío. El equipo remoto debe tener configurado `[mesh] ssh_port` y conceder acceso con `poimen mesh ssh TU_ID on`. Los nombres `on` y `off` están reservados en este modo.

Revisa el destino y pulsa **Enter connect**. `Ctrl-u` vacía el campo y `Esc` vuelve atrás. OpenSSH toma la terminal en primer plano y usa tu configuración local, incluidas las identidades y los saltos configurados para un alias. Comprueba la huella del servidor cuando te la pida. Introduce las credenciales solo en el cliente SSH. Al terminar la sesión con `exit` vuelves a la TUI.

Consulta [qué operaciones están disponibles en la TUI y cuáles requieren la CLI](tui-y-cli.md).

### Renombrar y cerrar desde la terminal

Para renombrar la **pestaña activa**, pulsa `Ctrl-b` y después `Mayús+T`, o haz clic en `[Rename tab]`. Para renombrar cualquier pestaña o workspace, haz clic derecho en su nombre. El diálogo muestra el identificador y el nombre actual. Puedes pegar texto y pulsar los botones del diálogo o usar `Ctrl-u` para vaciar el campo, `Enter` para guardar y `Esc` para cancelar. Si el daemon rechaza el nombre, puedes corregirlo en el mismo diálogo.

En la paleta, `:ws rename` y `:tab rename` abren el editor del workspace o de la pestaña activa. También puedes indicar el nombre directamente, por ejemplo `:ws rename Proyecto` o `:tab rename Compilación`.

Para cerrar un **workspace**, pulsa `[×]` en su fila del explorador. Para cerrar una **pestaña**, pulsa `[×]` en su fila o la `×` de la barra de pestañas. En modo ASCII verás `x`. Desde `NAV` puedes seleccionar la fila con las flechas y pulsar `Supr`, incluso si está vacía.

Si ves `Close unavailable`, el daemon que está en ejecución no admite el cierre. Reinícialo con la versión actualizada de Poimen y vuelve a abrir la TUI.

Revisa el identificador y el número de sesiones antes de confirmar con `y` o con el botón `[y Close]`. `Esc`, `n` y `Enter` cancelan. El recuento incluye las sesiones ocultas por el filtro y las ramas plegadas. Guarda el trabajo antes de confirmar. El cierre detiene los procesos y conserva los archivos y los worktrees. Si una parada falla, el destino sigue en el explorador y las sesiones ya detenidas permanecen cerradas.

Cerrar la última pestaña conserva el workspace vacío. Selecciona su fila y pulsa `a` para crear otra pestaña. El botón `[×]` del borde de un **panel** detiene solo esa sesión de inmediato. Para salir y dejar todo en ejecución usa `Ctrl-b d`.

### Renombrar una fila del explorador

1. Pulsa `Ctrl-b e` para entrar al explorador. Selecciona un espacio, una pestaña o un panel con `j` y `k`. El filtro `/` admite nombres, identificadores y nombres de agente.
2. Pulsa `F2` o la secuencia `Espacio r r`. Se abre `:rename` con el ID fijo y el nombre actual de esa fila. El panel activo mantiene el foco de la sesión mientras editas.
3. Escribe el nombre o pulsa `Ctrl-u` para vaciar el campo antes de sustituirlo. Enter guarda y Esc cancela. Para quitar la etiqueta, guarda el campo vacío. Vuelves al explorador.

El árbol y la lista Agents muestran primero la etiqueta manual, después el nombre del agente y por último el ID del panel o de la sesión. Si renombras el panel de `@dev` como `Revisión`, sigue recibiendo mensajes en `@dev`. Su nombre registrado se mantiene en el encabezado del panel y en `poimen agent list`. La CLI devuelve la etiqueta en `name` de `poimen pane list` o `null` si no tiene una.

La orden `:rename pane Revisión` escrita directamente en la paleta se aplica al panel enfocado. Los atajos del explorador permiten elegir otro destino sin cambiar de sesión.

### Marcas ASCII de agente y proceso
Cada terminal muestra una marca corta entre corchetes en el borde del pane, en el explorador y en el panel `Agents`. Si hay un agente registrado, es la de su proveedor: `[Cl]` claude, `[Cx]` codex, `[Gm]` gemini, `[AI]` otro. Si no, es la del proceso en primer plano: `[Go]`, `[Rs]` (cargo, rustc), `[Py]`, `[Js]` (node, npm, deno, bun), `[vi]`, `[git]`, `[ssh]`, `[dk]`, `[mk]`, y `[sh]` para una shell en reposo. Un proceso desconocido no muestra marca. En macOS, un script aparece con el nombre de su intérprete: un agente en Node sin registrar muestra `[Js]`. Son solo ASCII, así que funcionan con `--ascii` y a 80x24.

### Comandos estilo LazyVim y Neo-tree
- **Entrar al explorador Neo-tree (`NAV`):** `Ctrl-b e` o `Ctrl-b Tab` (o clic en el sidebar / pastilla de modo).
- **Dentro de `NAV` (teclas Neo-tree):**
  - `j` / `k` (o `↑` / `↓`): moverse por el árbol de workspaces, tabs y panes.
  - `l` / `→` / `Enter`: expandir nodo o enfocar el tab/pane y volver a `PTY`.
  - `h` / `←`: colapsar el workspace o tab seleccionado.
  - `a`: añadir hijo (sobre un workspace crea un **Tab** nuevo; sobre un tab/pane añade un **split**).
  - `W` / `t`: crear un **Workspace** nuevo (`w2`, …) o un **Tab** nuevo en el workspace actual.
  - `v` y `s` dividen el panel. `x` detiene el panel seleccionado o abre la confirmación de cierre de la pestaña o workspace seleccionado. `d` desconecta la TUI y `/` filtra en vivo.
  - `C`: conversar con un agente ACP (`:chat [workspace]`, [guía](hilos.md)).
  - `H` / `L` (o `[` / `]`): tab anterior / siguiente · `1`..`9`: ir directo al tab `1..9` · `!`: saltar al siguiente agente bloqueado.
- **Acordes `<Space>` estilo LazyVim (en modo `NAV`):**
  - `Space e` → alternar explorador lateral
  - `F2` o `Space r r` → renombrar la fila seleccionada en el explorador
  - `Space r s` / `Space r n` / `Space r l` → prellenar `:spawn `, prellenar `:role new `, abrir modal de **Roles**
  - `Space s n` / `Space s a` / `Space s l` → prellenar `:skill new ` (crea `SKILL.md` y lo abre en `$EDITOR`), prellenar `:skill add `, abrir modal de **Skills**
  - `Space w v` / `Space w s` / `Space w w` / `Space w z` / `Space w n` → split vertical, horizontal, siguiente pane, zoom, nuevo workspace
  - `Space t r` → renombrar la pestaña activa
  - `Space t x` o `Space w x` → confirmar el cierre de la pestaña o workspace activo
  - `Space t n` / `Space t l` / `Space t h` → nuevo tab, tab siguiente, tab anterior
  - `Space a n` → saltar al siguiente agente que requiere atención (`blocked`/`done`)
  - `Space c r` → recargar configuración
- **Paleta de comandos `:` estilo Vim/LazyVim** (`Ctrl-b :` desde `PTY`, `:` desde `NAV`, o clic en `[: cmd]`):
  - `:spawn <rol> [tarea]` (lanza un agente por rol en un tab nuevo con su bundle privado de skills y lo registra con rol/vendor)
  - `:role list` · `:role new <nombre> [vendor] [skills...]` · `:role add-skill <rol> <skill>`
  - `:skill list` · `:skill new <nombre> [descripción]` (crea `~/.config/poimen/skills/<nombre>/SKILL.md` en `0600` y lo abre en `$EDITOR` en un tab nuevo) · `:skill add <skill> <rol>` · `:skill global <skill>`
  - `:send-sigquit` (envía `Ctrl+\` / `0x1c` literal al proceso enfocado)
  - `:rename [ws|tab|pane] <nombre>`: pone nombre al workspace, tab o terminal enfocado (sin nivel, la terminal; sin nombre, lo quita). 1–32 caracteres, único entre hermanos. El nombre se guarda en el daemon y sobrevive a reinicios.
  - `:ws new` · `:tabnew` · `:agent <nombre> [comando]` · `:vs` / `:sp` · `:nb` (siguiente bloqueado) · `:zoom` · `:neotree` · `:reload` · `:stop` · `:q` (detach) · `:help` (abre modal `?`).

### Historial de un panel
`Ctrl-b /` o `:find [patrón]` abre el historial del panel enfocado. `Ctrl-b PgUp` y la rueda del ratón también lo abren, ya desplazado. La barra muestra `HIST`. Mientras está abierto, ninguna tecla llega al programa del panel y la salida nueva no mueve lo que estás leyendo.

| Tecla | Acción |
|---|---|
| `PgUp` / `PgDn` · `Ctrl-u` / `Ctrl-d` | Subir o bajar 10 líneas |
| `k` / `j` (o `↑` / `↓`) | Subir o bajar una línea |
| `g` / `G` | Ir a la línea más antigua o volver abajo |
| `/` | Escribir una búsqueda y pulsar `Enter` |
| `n` / `N` | Coincidencia anterior (más antigua) o siguiente |
| `Esc` / `q` | Salir y volver al terminal en vivo |

- La búsqueda es una expresión regular. Si no lleva mayúsculas, no distingue entre mayúsculas y minúsculas. Empieza por la coincidencia más reciente, la pone arriba del panel y la resalta. La barra indica cuál es (`3/12`).
- `$` no marca el final de la línea, porque cada fila del terminal termina en espacios. Para buscar `fila_7` y no `fila_70`, escribe `fila_7 `.
- Con un programa a pantalla completa (`vim`, `less`, `htop`) no hay historial, y la TUI lo avisa. La rueda sigue llegando a los programas que piden el ratón.
- Las sesiones que se abrieron antes de esta versión no pueden mostrar su historial. La TUI lo dice y basta con reiniciar la sesión.
- Cuánto historial se guarda depende de `terminal.scrollback_lines`.

### Cambiar el tamaño de los panes
- Con el teclado: `Ctrl-b <` y `Ctrl-b >` estrechan o ensanchan el pane activo, `Ctrl-b -` y `Ctrl-b +` lo hacen más bajo o más alto, y `Ctrl-b =` vuelve a repartir a partes iguales. También desde la paleta: `:resize <`, `:resize >`, `:resize +`, `:resize -` y `:resize =` (o `narrower`, `wider`, `taller`, `shorter`, `equal`).
- Con el ratón: arrastra el borde que separa dos panes.
- Ningún pane baja del 20 % del espacio de su división. El programa del pane recibe el tamaño nuevo al momento.
- Si el pane no tiene ninguna división en esa dirección, la barra lo indica y no cambia nada.
- Las proporciones duran mientras la TUI está abierta. Al desconectar (`Ctrl-b d`) y volver, cada división empieza otra vez al 50 %.

### Uso con ratón (elementos clickeables, activado por defecto)
Toda la interfaz de `poimen tui` se puede manejar tanto con teclado como con **ratón** (`tui.mouse = true` por defecto):
- **Sidebar (`Sessions`):** haz clic en cualquier sesión para seleccionarla y enfocarla en modo `PTY`, clic en `[+ New session]` para abrir una nueva, o usa la rueda del ratón sobre el sidebar para recorrer sesiones.
- **Panes divididos (splits):** haz clic en cualquier pane visible para enfocarlo de inmediato. Si un programa dentro del pane enfocado (como `vim`, `nvim` o `htop`) activa reporte de ratón, Poimen le reenvía clics y rueda en coordenadas locales del pane (sin ensuciar shells normales).
- **Barra superior:** haz clic en la pastilla `PTY`/`NAV` para alternar el modo de foco, o en `panes:N` / `[ZOOM]` para alternar zoom.
- La **barra inferior** muestra los controles del modo actual. En una terminal de 80 columnas, `[v | split]` abre un panel al lado y `[s - split]` lo abre debajo. **Actions** permite enfocar el panel siguiente (`:pane next`), ampliar un panel y mostrar u ocultar el explorador.
*(Para selección/copiado nativo del emulador de terminal mientras el ratón está activo, mantén `Shift` + arrastrar; también puedes desactivar el ratón en cualquier momento con `mouse = false` en `[tui]` y `Ctrl-b r`.)*

### Atajos por defecto (prefijo `Ctrl-b`, personalizable)

| Atajo | Acción |
|---|---|
| `Ctrl-b Espacio` / `F1` en `NAV` | Buscar acciones con `:actions` |
| `Ctrl-b e` / `Ctrl-b Tab` | Abrir y enfocar el explorador Neo-tree (`NAV`) |
| `Ctrl-b :` | Abrir la paleta de comandos `:` estilo LazyVim/Vim |
| `Ctrl-b W` / `Ctrl-b t` | Crear un nuevo **Workspace** / nuevo **Tab** en el workspace actual |
| `Ctrl-b T` | Renombrar la pestaña activa (`:tab rename`) |
| `Ctrl-b X` | Revisar el cierre de la pestaña activa (`:tab close`) |
| `Ctrl-b D` | Revisar el cierre del workspace activo (`:ws close`) |
| `Ctrl-b [` / `Ctrl-b ]` (`H`/`L`) | Cambiar al tab anterior / siguiente del workspace actual |
| `Ctrl-b 1..9` | Saltar directamente al tab `1..9` del workspace actual |
| `Ctrl-b !` | Saltar al siguiente agente `blocked`/`done` que requiere atención |
| `Ctrl-b /` · `Ctrl-b PgUp` | Recorrer y buscar en el historial del panel (`[HIST]`, ver [Historial de un panel](#historial-de-un-panel)) |
| `Ctrl-b v` | Dividir el pane actual **verticalmente** (lado a lado) |
| `Ctrl-b s` | Dividir el pane actual **horizontalmente** (arriba/abajo) |
| `Ctrl-b o` | Rotar el foco al siguiente pane visible |
| `Ctrl-b z` | Activar/desactivar **zoom** en el pane activo (`[ZOOM]`) |
| `Ctrl-b <` / `Ctrl-b >` | Hacer el pane activo más estrecho o más ancho (5 % por pulsación) |
| `Ctrl-b -` / `Ctrl-b +` | Hacer el pane activo más bajo o más alto |
| `Ctrl-b =` | Repartir todos los panes a partes iguales |
| `Ctrl-b n` | Crear una nueva sesión |
| `Ctrl-b j` / `Ctrl-b k` | Siguiente / anterior sesión (en `NAV` también `↑`/`↓`) |
| `Ctrl-b Tab` | Cambiar foco al sidebar (`NAV`) |
| `Ctrl-b b` | Mostrar / ocultar el sidebar |
| `Ctrl-b r` | **Recargar configuración** (`config.toml` + `init.lua`) en caliente sin perder sesiones |
| `Ctrl-b x` | Detener la sesión activa y limpiar su árbol de procesos |
| `Ctrl-b d` (o `q` en `NAV`) | **Desconectar (detach)** dejando vivos el daemon, las sesiones y sus pantallas |
| `Ctrl-b Ctrl-b` | Enviar un `Ctrl-b` literal al programa dentro del pane |

---

## 4. Personalización estilo Neovim (TOML + Lua)

Toda la terminal (tema, colores RGB, bordes, sidebar, atajos, límites de historial/paste y perfiles de shell) es configurable y recargable en vivo con `Ctrl-b r`.

### Comandos de configuración
```bash
poimen config path                              # Muestra rutas de config.toml e init.lua
poimen config init                              # Genera ~/.config/poimen/config.toml (0600)
poimen config init --lua                        # Genera ~/.config/poimen/init.lua opcional (0600)
poimen config show                              # Muestra la configuración efectiva y su origen
poimen config check                             # Valida la configuración y los límites [terminal]
poimen config explain terminal.history_bytes    # Explica una clave concreta, rango y valor por defecto
```

### Ejemplo de `~/.config/poimen/config.toml`
```toml
schema_version = 1

[session]
max_concurrent = 32
default_shell_profile = "bash"

[terminal]
scrollback_lines = 10000
history_lines = 10000
history_bytes = 8388608          # 8 MiB por sesión (0 desactiva historial)
max_paste_bytes = 262144         # 256 KiB
confirm_multiline_paste = true

[threads]
quota_mib = 256                  # Espacio para las conversaciones con agentes; se lee al arrancar el daemon

[tui]
sidebar_open = true
sidebar_width = 26               # 16..=60
border_style = "rounded"         # "rounded" | "plain" | "ascii"
ascii_only = false
show_top_bar = true
show_footer = true
attention_notify = true    # notificación del terminal cuando un agente que no miras empieza a esperar
mouse = true                     # panes, sidebar y botones inferiores clickeables

[theme]
preset = "dark"                  # "dark" | "light" | "ansi"
# Overrides opcionales en #RRGGBB:
# bar_bg = "#181e2a"
# accent_pty = "#2e8b57"

[keymap]
prefix = "ctrl-b"                # ctrl-<a-z> o ctrl-space (ctrl-c está prohibido)
split_vertical = "v"             # puedes usar "%" estilo tmux
split_horizontal = "s"           # puedes usar '"' estilo tmux
next_pane = "o"
zoom_pane = "z"
reload_config = "r"

[shell_profiles.bash]
program = "/bin/bash"
args = ["-l"]
```

### Ejemplo de `~/.config/poimen/init.lua` (opcional, solo ámbito de usuario)
```lua
poimen.setup({
  theme = {
    preset = "dark",
    accent_pty = "#2e8b57",
  },
  keymap = {
    prefix = "ctrl-a",
    split_vertical = "%",
    split_horizontal = '"',
  },
  tui = {
    border_style = "rounded",
    sidebar_open = true,
  },
})
```
### Plugins locales (`poimen plugin`)

El daemon ejecuta los plugins que apruebes con `poimen plugin`. Cada plugin va en `~/.config/poimen/plugins/<id>/`, con `plugin.toml` y `main.lua`. El formato completo está en [plugins.md](../configuration/plugins.md). La [guía de la Wiki](https://github.com/poimEngine/poimen/wiki/Plugins) instala el ejemplo `aviso` paso a paso y explica cómo quitarlo. Está comprobado en Linux x86-64 y en macOS arm64.

```bash
poimen plugin check aviso      # valida los archivos sin ejecutarlos
poimen plugin enable aviso     # enseña permisos y huella, y pide confirmación
poimen plugin list             # estado, permisos y último error
poimen plugin reload aviso     # usa los archivos actuales, si están aprobados
poimen plugin disable aviso    # lo detiene y retira la aprobación
poimen --safe-mode daemon      # arranca sin plugins ni init.lua, para recuperarte de un fallo
```

`enable` y `disable` escriben la preferencia en tu `config.toml`:

```toml
[plugins.aviso]
enabled = true
```

- Sin esa entrada, el plugin está desactivado. `enabled = true` solo lo solicita: seguirá inactivo hasta que lo apruebes en este equipo.
- Solo vale en tu `config.toml`. Se rechaza en `init.lua` y en `.poimen/config.toml` de un proyecto.
- La aprobación vale para esos archivos exactos, en este usuario y equipo. Si cambias `plugin.toml` o `main.lua`, hay que aprobarlos otra vez.
- Límites por plugin: 8 MiB de memoria Lua, 500 ms para arrancar y 50 ms por evento. Al superarlos se detiene solo ese plugin y no se reinicia.
- Desde un panel no puedes aprobar ni parar plugins: hazlo desde un terminal fuera de Poimen. Así un agente no puede aprobarlos.
- En la TUI, `:plugins` abre la misma lista: `e` enseña los permisos y pregunta (`y` aprueba, `n` cancela), `r` recarga, `d` detiene y retira la aprobación, y `Esc` cierra.
- El aviso de un plugin sale en la línea de estado como `[aviso s2] texto`. La TUI solo enseña los que llegan mientras está abierta.
- En un script, usa `poimen plugin enable aviso --yes HUELLA`. Solo aprueba esa versión.
- `poimen plugin-host` es un modo interno, como `holder`. No hace falta ejecutarlo a mano.
- `poimen config check` valida esta tabla, pero aún no los archivos del plugin.
- Antes de volver a una versión anterior de Poimen, quita `[plugins]`: las versiones antiguas rechazan tablas que no conocen.

### Red de Poimen desde la TUI

Pulsa `Ctrl-\` para entrar en `NAV` y luego `N`. Usa `Tab` o las flechas horizontales para cambiar de pestaña, `↑` y `↓` o `k` y `j` para elegir una fila, `Enter` para abrirla y `Esc` para volver. También puedes hacer clic en las pestañas y las filas.

1. En ambos equipos abre **Settings → Network link**. Si está apagado, pulsa `Enter` y confirma con `y`. En esta pestaña puedes configurar relays HTTPS, puerto UDP, IP local y direcciones anunciadas. Separa varias direcciones con espacios. Usa `Ctrl-u` para vaciar un campo y `Enter` para guardar. Los cambios se guardan en el `config.toml` del usuario y requieren reiniciar el daemon.
2. En el primer equipo elige **Network → Create network** y escribe un nombre. Luego selecciona **Pair a machine**. La invitación dura 15 minutos y sirve una vez. Con `c` puedes copiarla si tu terminal admite OSC 52. Compártela por un canal privado.
3. En el segundo equipo abre **Join network**, pega la invitación y pulsa `Enter`. En el primero vuelve con `Esc`, abre **Requests** y compara el código de la solicitud con el de la otra pantalla. Si coinciden, selecciona esa fila y pulsa `a` y luego `y`. Con `n` cancelas la confirmación y con `d` rechazas la solicitud. Si ya conoces el identificador público del segundo equipo, **My machine ID** e **Invite by ID** permiten usar una invitación dirigida.
4. En **Peers** revisa el estado, la ruta, la latencia, la antigüedad de la última señal, las sesiones y la memoria libre. `Enter` muestra el identificador completo. Para retirar un equipo desde la autoridad, pulsa `x` y confirma con `y`. Pulsa `m` para mostrar u ocultar los terminales remotos en la barra lateral.

**Run diagnostics** muestra los problemas de conexión y los pasos para resolverlos. **View permissions** consulta los permisos existentes. La pertenencia a la red por sí sola no concede acceso a los terminales.

### Emparejar y revocar un cliente externo (P59, experimental)

Un cliente tiene una identidad distinta de la de un equipo de la malla. La suscripción (`watch`) solo comprueba que el permiso sigue vigente y todavía no entrega mensajes. Las órdenes se envían con `poimen client call`.

1. En el host, añade `client_bind = "127.0.0.1:7654"` a `[mesh]` en tu configuración de usuario. Para conectar desde otra máquina, usa la IP de la interfaz del host que quieras exponer. El ajuste se aplica al arrancar el daemon con `poimen-net` disponible. Funciona con la malla desactivada. Un proyecto no puede habilitarlo.
2. En la instalación cliente, ejecuta `poimen client id`. Comprueba esa huella por otro canal. En una terminal local del operador del host, fuera de los paneles de Poimen, usa un espacio existente y una ruta nueva en un directorio privado.

```sh
poimen client invite w1 HUELLA_CLIENTE observe --out "$HOME/invitacion-cliente"
poimen client list w1
```

3. Comprueba por separado la huella `host` que devuelve el operador. Transfiere el archivo por un canal privado. Tiene modo `0600` y contiene un código de un uso válido durante 15 minutos. En el cliente, reemplaza `IP_DEL_HOST` por la dirección del host y ejecuta los comandos siguientes. Borra las copias del archivo tras el canje.

```sh
poimen client pair HUELLA_HOST IP_DEL_HOST:7654 < "$HOME/invitacion-cliente"
poimen client watch HUELLA_HOST IP_DEL_HOST:7654 w1
```

También puedes indicar la URL HTTPS de un relay configurado en el host en lugar de la dirección UDP. Si restringe las conexiones, admite ambas identidades en el relay. El canje sigue siendo obligatorio.

4. Al ver `observing`, deja la conexión abierta. Desde el host, busca el campo `id` con `poimen client list w1` y ejecuta `poimen client revoke w1 ID`. La conexión se corta y el host rechaza los intentos posteriores de esa identidad. Usa una instalación con otra clave si necesitas volver a dar acceso tras revocar.

La concesión dura cinco minutos desde su último uso: cada orden o comprobación de la suscripción la renueva. Si caduca, crea otra invitación. Cada instalación admite un espacio a la vez. El host admite hasta 64 registros vigentes por espacio y limita los canjes a cinco intentos por identidad y 64 en total por minuto. Para desactivar la escucha, retira `client_bind` y vuelve a arrancar el daemon.

La invitación acepta una lista separada por comas, por ejemplo `observe,converse`. Solo el operador local puede emitir invitaciones; un cliente no puede invitar ni cambiar permisos, ni siquiera con `admin`.

**Desde la TUI.** En la vista de equipos (`Hosts`), la pestaña `Clients` lista los clientes de tus espacios: identidad abreviada, espacio, estado, tiempo que le queda a la concesión y permisos. `Enter` muestra la identidad completa para copiarla. `x` pide confirmación y `y` revoca al cliente, que pierde sus conexiones y terminales en el acto; `n` o `Esc` cancela. Invitar sigue siendo un comando, porque el código debe ir a un archivo privado.

#### Enviar una orden desde un cliente (P60, experimental)

`poimen client call HUELLA_HOST IP_DEL_HOST:7654 w1 < ORDEN.json` envía una operación del protocolo v2 y escribe la respuesta en JSON. El host comprueba en cada orden que la concesión sigue activa, que la operación es del espacio concedido (o de un hilo de ese espacio) y que el permiso la cubre. Si no, responde `client_forbidden`.

```sh
echo '{"method":"thread_list"}' | poimen client call HUELLA_HOST IP_DEL_HOST:7654 w1
```

| Permiso | Operaciones |
|---|---|
| `observe` | Leer hilos (`thread_list`, `thread_get`, `thread_read`, `thread_usage`, `thread_checkpoints`, `thread_diff`, `thread_requests`, `thread_access`) y seguir los recursos del espacio (`list_resources`, `get_resource`, `watch`, `cancel_watch`). Marcar avisos leídos (`attention_read`). |
| `converse` | Bifurcar, escribir, encolar, interrumpir, renombrar, cerrar, continuar y pasar a otro proveedor. Crear un hilo elige una carpeta del host y pide además `admin`. |
| `approve` | Responder permisos y preguntas (`thread_answer`), cambiar el modo y elegir el modo de un hilo nuevo. |
| `files` | `files_*` y `thread_restore`. |
| `terminal_read` | Listar y ver los terminales del espacio (ver más abajo). |
| `terminal_write` | Además, escribir en ellos. |
| `git` | `git_*`. |
| `admin` | `thread_delete`. |

Para seguir los cambios, el cliente lista los recursos y pasa a `watch` el cursor de `next.watch`. Cada `watch` espera como mucho `wait_ms` y devuelve un cambio con su cursor siguiente, o ninguno. `thread_read` y `thread_requests` funcionan igual con `after` y `wait_ms`. El daemon no guarda una cola por cliente: uno lento solo se queda atrás. Si su cursor ya no existe, recibe `cursor_expired` y vuelve a listar. Al cerrarse la conexión, termina cualquier espera pendiente.

Los patrones, las solicitudes de cambios y los adjuntos todavía no están disponibles para clientes. El contrato completo, sus esquemas y su coste medido están en [Clientes externos](../protocol/clients.md). Una conexión que pasa 30 segundos sin órdenes se cierra. Una instalación con otra versión del protocolo recibe la lista de versiones que acepta el host.

#### Ver o escribir en un terminal desde un cliente (P60)

```sh
poimen client terminals HUELLA_HOST IP_DEL_HOST:7654 w1              # terminales que puedes abrir
poimen client terminal HUELLA_HOST IP_DEL_HOST:7654 w1 OBJETIVO       # verlo
poimen client terminal HUELLA_HOST IP_DEL_HOST:7654 w1 OBJETIVO --write   # escribir en él
```

Con `terminal_read` ves los terminales del espacio concedido; con `terminal_write` también escribes. `Ctrl-]` sale. Siguen las mismas reglas que los terminales de otro equipo: solo escribe uno a la vez, sea un equipo o un cliente (el segundo recibe «only lets you watch»). Un terminal que no existe y uno que no puedes abrir dan la misma respuesta. Revocar al cliente cierra en el acto lo que tenga abierto. Mientras el terminal está abierto, la concesión se renueva sola.

### Enlace entre equipos (`[mesh]`, experimental)

El enlace con otros equipos (ADR-0017) está **apagado por defecto** y lo ejecuta un programa aparte, `poimen-net`, que va junto a `poimen` (o en el `PATH`). El binario `poimen` no contiene código de red, así que apagado no cuesta memoria. Si activas `[mesh]` y `poimen-net` no está, el daemon lo avisa en el arranque y sigue funcionando en local; `poimen mesh doctor` te lo dice. Si `poimen-net` se detiene, el daemon lo arranca de nuevo.

```toml
# ~/.config/poimen/config.toml (solo ámbito de usuario: .poimen/config.toml de un proyecto lo rechaza)
[mesh]
enabled = true
relays  = ["https://relay.example.com"]   # vacío: solo direcciones directas
allowed = ["<id de 64 caracteres hexadecimales>"]   # vacío: no admite a nadie
# ssh_port = 22   # puerto del sshd de esta máquina (siempre en 127.0.0.1) para los equipos con `mesh ssh ... on`; sin él, el túnel SSH está apagado
# relay_ca = "/home/tu-usuario/relay-ca.pem"   # CA (o certificado) de un relay propio sin dominio público; se acepta además de las CA públicas, solo para relays
# port = 7845                                  # puerto UDP fijo de `poimen-net` (útil en VPS con IP pública sin relay o sobre WireGuard `wg0`)
# bind = "10.8.0.1"                            # enlazar solo esa IP local (p. ej. interfaz `wg0` de WireGuard, sin exponer la NIC pública)
# advertise = ["203.0.113.10:7845"]            # direcciones `IP:puerto` directas anunciadas explícitamente (útil tras NAT 1:1 en VPS o multi-interfaz)
```

- `poimen mesh id` imprime el id de este equipo (su clave pública). La clave privada se crea al primer uso en `$XDG_STATE_HOME/poimen/mesh.key` (`~/.local/state/poimen/mesh.key`) con modo `0600`; el directorio es `0700`. Copia el id en el `allowed` del otro equipo.
- Toda conexión va cifrada de extremo a extremo (QUIC con TLS 1.3 entre claves públicas); el relay solo ve direcciones, ids y volumen. Una conexión de un id que no esté en `allowed` se cierra justo después del saludo, antes de entregar datos.
- Al arrancar con `enabled = true`, el daemon imprime `poimen network link on, peer id ...`. Con `enabled = false` (o sin sección) no crea clave, hilo ni conexión. Retirada: `enabled = false` y reiniciar el daemon.
- Medido: unos 11 MiB más de memoria en el daemon con el enlace conectado a un relay. El enlace sirve lecturas (listar, leer y vigilar recursos) a los pares con concesión; no ejecuta nada en tu máquina.
- Relay: para uso real monta uno propio; el público de n0 es solo para pruebas y el daemon avisa si lo usas. Guía completa en [relay.md](relay.md): qué ve el relay (direcciones, ids y volumen, nunca el contenido), cómo montarlo con una lista de equipos permitidos y qué pasa si un equipo cambia de relay.
- Si falla la escritura de una ruta en disco, Poimen sigue usando la ruta en memoria y vuelve a intentar guardarla al recibir el siguiente anuncio válido de un miembro, aunque se repita. Si reinicias antes de que se guarde, puede recuperar la ruta anterior.

Para dar acceso a un equipo remoto hay dos pasos: estar en `allowed` solo le deja conectar; lo que puede ver lo fija una concesión que decide el operador desde esta máquina:

```bash
poimen mesh grant <id-del-par> <workspace> [--kind Task --kind Run]   # sin --kind: todo menos Session
poimen mesh terminals <id-del-par> <workspace> observe|write|off       # terminales: ver, ver y escribir, o quitar
poimen mesh ssh <id-del-par> on|off                                   # permitir o quitar el túnel SSH hacia el sshd de esta máquina (necesita [mesh] ssh_port en esa máquina)
poimen mesh ssh <id-del-par> [usuario] [argumentos de ssh]       # entrar por SSH a otro equipo a través del túnel (usa tu `ssh`, tus claves y `known_hosts`; el equipo se recuerda por su id, no por una dirección); necesitas que ese equipo te haya dado `mesh ssh TU-ID on` y tener `[mesh] ssh_port` puesto
poimen mesh quota <id-del-par> <MiB> <sesiones>                       # ofrecer a un par cuota remota de memoria y sesiones (cuota cero por defecto; independiente de lecturas, terminales, SSH y archivos)
poimen mesh quota <id-del-par> off                                    # retirar la cuota ofrecida (vuelve a cuota cero sin tocar sesiones locales)
poimen mesh sessions <id-del-equipo>                                   # qué terminales de ese equipo puedes abrir
poimen mesh terminal <id-del-equipo> <sesión> [--write]               # ver (y con --write, escribir en) un terminal de otro equipo; Ctrl-] sale
poimen mesh grants [<id-del-par>]                                      # qué puede ver cada par
poimen mesh revoke <id-del-par> [<workspace>]                          # sin workspace: todo
```

Conceder acceso admite al equipo a conectar de inmediato, sin reiniciar; al arrancar, el daemon admite también a todos los que ya tienen una concesión. La revocación y el estrechamiento valen en la siguiente lectura del par, aunque siga conectado, y si a un equipo no le queda ninguna concesión el daemon cierra su conexión y deja de admitirlo hasta que vuelvas a concederle acceso. Estos tres comandos los rechaza el daemon si vienen del panel de un agente: solo el operador concede acceso.

### Guía paso a paso: conectar dos equipos y abrir un terminal del otro

Esta guía junta en orden lo que está repartido en las secciones de arriba. Usa dos equipos: **A** (la autoridad de la red, donde viven los terminales) y **B** (el que mira o escribe). Cada paso dice qué hacer, qué pasa por dentro y cómo comprobarlo.

**0. Antes de empezar**
- En los dos equipos hacen falta `poimen` y `poimen-net`, en la misma carpeta (o `poimen-net` en el `PATH`). Sin `poimen-net` no hay red: `poimen mesh doctor` lo dice.
- Los dos equipos deben poder hablarse. Si están en la misma red, la conexión es directa (`direct`). Si uno está detrás de un NAT o de un cortafuegos, hace falta un **relay propio** (paso 2): el relay solo ayuda a encontrarse y ve direcciones, ids y volumen, nunca el contenido.
- Por dentro: el binario `poimen` no contiene código de red. El daemon arranca `poimen-net` como un proceso aparte solo si `[mesh] enabled = true`.

**1. Encender la red en cada equipo**
```bash
poimen mesh enable            # en A y en B
```
- Escribe `[mesh] enabled = true` en tu archivo de configuración de usuario (`~/.config/poimen/config.toml`, permisos `0600`).
- Reinicia el daemon para que lo lea (tus terminales siguen vivas: las guarda el holder, no el daemon). El siguiente `poimen tui` lo arranca otra vez.
- Al arrancar, el daemon crea la clave del equipo (`~/.local/state/poimen/mesh.key`, modo `0600`) y escribe `poimen network link on, peer id ...`.
- Comprobar: `poimen mesh id` imprime el id de 64 caracteres de ese equipo. Es su identidad: la clave pública.

**2. Poner un relay (solo si hay NAT o cortafuegos)**
```bash
poimen mesh relay --host relay.ejemplo.com --contact tu@correo > relay.toml   # en una máquina con IP pública
poimen mesh enable --relay https://relay.ejemplo.com                           # en A y en B
```
- Necesitas un nombre de dominio que apunte a esa máquina: el relay pide su certificado a Let's Encrypt y el cliente solo acepta relays `https://`. Abre TCP 80 y 443 y UDP 7842.
- Instala y arranca `iroh-relay` con ese archivo (`cargo install iroh-relay --version =1.7.0 --features server`). La lista `allowlist` solo deja usarlo a tus equipos: añade el id de cada uno.
- Sin relay, los dos equipos solo conectan si se alcanzan directamente.
- ¿Sin IP pública ni dominio? Usa `poimen mesh tunnel` en A en lugar de estos dos comandos: [guía](relay.md#sin-ip-pública-un-túnel-de-cloudflare).

**3. Crear la red en A**
```bash
poimen mesh create casa
```
- A pasa a ser la **autoridad**: solo A puede invitar y retirar equipos. La lista de miembros va firmada por A y lleva una época que solo sube.
- Comprobar: `poimen mesh members` muestra `network casa role authority epoch 1` y el id de A.

**4. Revisar la identidad de B y decidir si puede entrar**

Elige **una** de las dos vías. En ambas, la invitación sirve una vez y caduca a los 15 minutos de emitirla. El id público se puede compartir. Guarda la clave privada en su equipo y entrega la invitación por un canal privado. Evita que la línea aparezca en el historial del shell, registros, capturas, grabaciones o tickets. En las instrucciones siguientes, usa una terminal privada sin grabación. También puedes enviar la línea por una tubería privada a `poimen mesh join -` en B para que el secreto quede fuera de los argumentos del proceso.

Antes de invitar o aprobar, ten en cuenta que los miembros pueden conectarse e intercambian la lista de equipos, presencia, número de sesiones y memoria. Se conservan los permisos previos de cada id. El alta por sí sola no concede lecturas de recursos, terminales, SSH ni cuota de ejecución. Comprueba `poimen mesh grants <id-de-B>` en cada equipo que comparta recursos. En la TUI también puedes consultar **Network → View permissions**.

**Invitación dirigida, si ya conoces el id de B**

1. En B, ejecuta `poimen mesh id`. En A, compara los 64 caracteres con B por una vía independiente. Haz lo mismo con el id público de A para identificar la autoridad.
2. En A, usa **Network → Invite by ID** o `poimen mesh invite <id-de-B>`. **Emitir esta invitación autoriza a ese id a entrar** sin una segunda aprobación.
3. En B, abre **Network → Join network** y pega la línea privada de A. El formulario oculta el texto. Otra máquina no puede usar la invitación dirigida a B.

**Emparejamiento abierto, si aún no conoces el id de B**

1. En A, elige **Network → Pair a machine** o ejecuta `poimen mesh pair`. Envía la línea a B en privado. En B, úsala en **Join network**. B calcula y muestra un código de seis cifras mientras espera.
2. En A, abre **Hosts → Requests** o ejecuta `poimen mesh pending`. En otra terminal de B, consulta `poimen mesh id`. Compara **el id completo y el código** con B en persona o por una llamada independiente del canal de la invitación. Dos solicitudes pueden mostrar el mismo código o prefijo de id. Si algo difiere, cancela.
3. En **Requests**, selecciona con `j/k`, revisa el id y los permisos y pulsa `Enter` o `a`. Confirma con `y` solo si todo coincide. `n` o `Esc` cancela sin decidir. Si la solicitud cambia o caduca, hay que volver a revisarla. `d` la rechaza y deja la invitación disponible hasta su uso o caducidad.
4. En la CLI, copia el valor completo `ID@CÓDIGO` de la fila verificada y usa `poimen mesh approve ID@CÓDIGO` o `poimen mesh deny ID@CÓDIGO`. Aprobar consume la invitación e invalida las demás solicitudes hechas con ella.

En ambos casos, comprueba en B con `poimen mesh members` que figuran `role member epoch 2`, los dos ids y el id esperado de A como autoridad. En A, verifica que el id admitido es el de B.

**5. Ver que se hablan**
```bash
poimen mesh fleet             # en A o en B
```
- Cada equipo manda una señal de vida cada 15 s con sesiones y memoria libre, nunca contenido. Debe aparecer el otro equipo `online`, con la ruta (`direct` o `relay`) y la latencia.
- Si no aparece: `poimen mesh doctor` revisa en orden el binario, la configuración, los relays, el daemon, la red y cada equipo, y dice qué comando ejecutar.
- `poimen mesh doctor` también mira las interfaces de red del equipo. Sin `bind` en `[mesh]`, lista las privadas (WireGuard, Tailscale `100.64.0.0/10`, LAN RFC 1918 o IPv6 `fc00::/7`) y propone escuchar solo en una de ellas; los puentes de Docker o de máquinas virtuales no cuentan. Si no hay ninguna, lo dice y no cambia nada. Con `bind`, falla si esa IP no es de este equipo y avisa si es pública: cualquiera puede llegar al puerto, aunque los equipos siguen necesitando aprobación.

**6. Dar permisos (en A)**
Cada equipo decide qué comparte. Las lecturas y los terminales se conceden por workspace. SSH y la cuota de ejecución se gestionan por equipo.
```bash
poimen mesh grant <id-de-B> w1              # B puede leer recursos del workspace w1
poimen mesh terminals <id-de-B> w1 observe  # B puede mirar los terminales de w1
poimen mesh terminals <id-de-B> w1 write    # o mirar y escribir
poimen mesh ssh <id-de-B> on                # opcional, permite el túnel al sshd de A
poimen mesh quota <id-de-B> <MiB> <sesiones> # opcional, cuota de ejecución remota
poimen mesh grants                          # qué puede cada equipo
```
- Los cambios valen al instante, también con una conexión abierta: si quitas el permiso (`off`), el terminal de B se corta en menos de un segundo y dice por qué.
- Solo lo hace el operador; el panel de un agente no puede.

**7. Abrir un terminal de A desde B**
```bash
poimen mesh sessions <id-de-A>                  # en B: qué terminales puede abrir
poimen mesh terminal <id-de-A> s1               # mirar
poimen mesh terminal <id-de-A> s1 --write       # mirar y escribir; Ctrl-] sale
```
- `sessions` imprime una línea por terminal: id, workspace, tab, panel y lo permitido (`observe` o `write`). Solo aparecen los de los workspaces con permiso: sin permiso la lista sale vacía, igual que si A no tuviera nada.
- El terminal sigue corriendo en A cuando sales. Quien solo mira no puede escribir ni cambiar el tamaño.
- En la TUI, la sidebar (`Workspaces`) muestra debajo de los workspaces locales una fila `@ID (n)` por cada equipo `online` de la red, con los terminales que ese equipo te deja abrir: `[RO]` si solo puedes mirar y `[RW]` si también escribir. Enter (o un clic) sobre el equipo pliega o despliega sus terminales; sobre un terminal lo abre en un modal (con `[RW]` puedes escribir, con `[RO]` solo mirar). La lista se refresca sola cada 5 s mientras la sidebar está abierta; mientras se pregunta sale `...`, y `none` si ese equipo no te comparte nada. Con un filtro escrito (`/`) las filas remotas se ocultan. En el modal Hosts, `m` oculta o vuelve a mostrar todos los equipos en la sidebar; oculto, no se pregunta a ninguno. El modal del terminal remoto lleva abajo una línea de estado: `@ID | direct 25ms | WATCH | Ctrl-\ leaves` (equipo, ruta y latencia, si escribes o solo miras, y cómo salir). `:remote <principio-del-id-de-A> <sesión> [write]` abre el mismo terminal sin pasar por la sidebar; Ctrl-\ sale.

**8. Quitar a B**
```bash
poimen mesh revoke <id-de-B>      # quita sus permisos; sigue en la red
poimen mesh remove <id-de-B>      # solo A: baja definitiva (B necesita una clave nueva para volver)
poimen mesh disable               # apaga el enlace en este equipo
```

**Si B pierde su clave**, identifica su antiguo id en la lista de miembros de A. Retira las concesiones para ese id en cada equipo con `poimen mesh revoke <id-antiguo>` y quítalo también de las listas de acceso configuradas. En A ejecuta `poimen mesh remove <id-antiguo>`. La baja es permanente para ese id y se aplica en cada par cuando recibe la lista firmada. Para recuperar B usa una identidad nueva, verifica su id e invítala de nuevo.

**Si A está apagada**, los miembros conservan la última lista firmada y pueden compartirla entre ellos. Las altas y bajas esperan a que vuelva A. Puedes retirar permisos locales de inmediato en cada equipo disponible. Si la clave de A se perdió definitivamente, crea una red nueva con otra autoridad y vuelve a verificar e invitar a los equipos. Consulta [recuperación de la autoridad](../protocol/membership.md#if-the-authority-disappears).

**Si algo falla**

| Síntoma | Causa probable | Qué hacer |
|---|---|---|
| `mesh join` agota el tiempo | Versión anterior al PR #378 (la invitación solo llevaba loopback), o A no es alcanzable | Actualiza A y vuelve a invitar; con NAT, usa un relay |
| `mesh fleet` no muestra al otro equipo | Aún no hay señal (hasta 15 s), el enlace está apagado en uno o falta `poimen-net` | `poimen mesh doctor` |
| `mesh terminal` dice que no tienes acceso | No hay permiso `terminals` para ese workspace, o la sesión no existe (misma respuesta a propósito) | `poimen mesh sessions`, y en A `poimen mesh terminals ...` |
| `only lets you watch` | Tienes `observe` y pediste `--write` | En A, dar `write` |
| La conexión pasa por `relay` y es lenta | No se alcanzan directamente (NAT) | Normal con NAT estricto; la latencia sale en `mesh fleet` |

### Poner la red en marcha en pocos pasos

```bash
poimen mesh enable --relay https://relay.ejemplo.com   # enciende el enlace y fija tu relay; reinicia el daemon
poimen mesh relay --host relay.ejemplo.com --contact tu@correo > relay.toml   # configuración del relay propio
poimen mesh tunnel [--allow ID]...                     # relay para tus equipos tras un túnel temporal de Cloudflare
poimen mesh doctor                                     # qué falta, paso a paso
```

- `mesh enable` escribe `[mesh] enabled = true` (y los relays que pases con `--relay`, uno por cada uno; sin `--relay` conserva los que ya hubiera) en tu archivo de usuario, con permisos `0600`, y rechaza lo que rechazaría una edición a mano (un relay que no sea `https://`). Vuelve a escribir el archivo a partir de su contenido: los comentarios no se conservan. Después reinicia el daemon; tus terminales siguen vivas. `mesh disable` lo apaga.
- `mesh relay` imprime la configuración de un relay solo para tus equipos: si el daemon está en marcha y ya tienes una red, incluye en la lista de permitidos el id de cada miembro.
- `mesh doctor` revisa en orden: el binario, tu configuración, los relays, el daemon, la red y cada equipo. Cada fallo dice qué comando ejecutar; un equipo callado es un aviso y no un fallo.

### Emparejar un equipo nuevo sin conocer su id (`poimen mesh pair`)

Sigue el paso 4 de la guía de dos equipos. `mesh pending` muestra el id completo y el código en la misma línea. Usa el par `ID@CÓDIGO` para que la autoridad compruebe ambos datos en el momento de decidir. Por compatibilidad se acepta también solo el código o un prefijo de id inequívoco de al menos seis caracteres. Esas formas abreviadas comprueban únicamente el dato indicado.

- Pueden esperar hasta 16 solicitudes. La edad mostrada mide el tiempo desde la petición. El plazo de 15 minutos comienza al emitir la invitación y no se renueva al pedir acceso.
- Mientras hay una invitación abierta sin usar, la autoridad deja conectar a equipos que no están en la lista, solo para que pidan entrar (el resto de lo que hagan se rechaza como siempre). La puerta se cierra sola al gastar o caducar la invitación, y echa a los que seguían dentro después de decirles por qué.
- `mesh invite <id>` sigue existiendo cuando ya conoces el id del otro equipo: entra sin aprobación porque la invitación es para esa clave.

### Crear una red de equipos (`poimen mesh create|invite|join|remove|members`)

Varios equipos tuyos pueden formar una red. Hace falta el enlace encendido (`[mesh] enabled = true` y `poimen-net` instalado junto a `poimen`) en todos. El equipo que crea la red es su **autoridad**: solo él puede invitar y retirar.

```bash
# En cada equipo: su identificador
poimen mesh id

# En el equipo que será la autoridad
poimen mesh create casa
poimen mesh invite <id-del-otro-equipo>      # imprime una línea poimen-invite-1:...

# En el otro equipo, con esa línea (entregada por un canal que controles tú)
poimen mesh join - --wait 30                  # recibe la línea por una tubería privada

poimen mesh members                           # red, rol, época y miembros
poimen mesh remove <id>                       # solo la autoridad: baja definitiva
poimen mesh fleet [--json]                    # los otros equipos: estado, ruta, latencia y carga
```

- `mesh fleet` muestra una línea por equipo: huella (los 12 primeros caracteres del id), estado, `VIA` (`direct` si se hablan de equipo a equipo, `relay` si pasan por un relay), latencia, edad de la última señal, sesiones abiertas y memoria libre/total (`-` si ese equipo no la pudo medir; en un contenedor con límite, la del contenedor). Cada equipo manda una señal de vida cada 15 segundos con esas cifras y nada más (nunca salida de terminales ni nombres de archivos). Estado `online` mientras llegue señal; `unknown` desde 75 segundos sin señal; `offline` desde 300. Un equipo que calla conserva su última muestra y su edad, y una sola fila por equipo aunque se vaya y vuelva. `--json` da un objeto por línea con el id completo.
- La invitación es de un solo uso, vale 15 minutos y está hecha para el id que le diste: otro equipo no puede usarla. La autoridad solo guarda un resumen del secreto.
- Ser miembro admite al equipo a conectar. Lo que puede **ver** lo siguen decidiendo las concesiones de `poimen mesh grant`.
- La lista de miembros va firmada por la autoridad y con una época que solo sube. Los equipos se la pasan entre sí; un equipo da de baja a quien la lista da de baja aunque la autoridad esté apagada, y rechaza listas viejas, falsas o que devuelvan a alguien dado de baja. Un equipo dado de baja no vuelve: necesita una clave nueva.
- Si la autoridad se pierde la red sigue como estaba, sin altas ni bajas. Con su clave se puede mover a otra máquina; sin ella hay que crear una red nueva (detalle en `docs/protocol/membership.md`).
- Cada miembro anuncia su lista más reciente a los demás al arrancar y cada minuto, así que un equipo que estuvo apagado se pone al día solo; un miembro que no contesta se deja en paz 30 segundos, y luego más (hasta 10 minutos). Si te dan de baja, tu equipo lo sabe: pasa a `removed`, cierra sus conexiones y puedes crear o unirte a otra red.

> **Seguridad y rendimiento de Lua:** los archivos de proyecto (`.poimen/config.toml`) **nunca ejecutan Lua**; `init.lua` solo se evalúa en `~/.config/poimen/init.lua` propiedad del usuario (`0600`). Además, la VM de Lua solo se crea si existe `init.lua` y se destruye al terminar de leer la configuración (coste `0` en tiempo de ejecución del PTY/TUI). Si un cambio tiene un error de sintaxis, `Ctrl-b r` mantiene la configuración anterior funcionando.

---

## 5. Gestión de sesiones desde la línea de comandos

Para elegir otra instancia, coloca `--runtime-dir` antes de `start` o entre sus opciones, antes del programa. Por ejemplo, `poimen --runtime-dir "$XDG_RUNTIME_DIR/poimen" start -- /bin/sh`. A partir de `--` o del nombre del programa, Poimen entrega todos los argumentos al proceso, incluso si se llaman `--runtime-dir`.

Para poder repetir una solicitud después de perder la respuesta, usa `poimen start --request-id revision-42 -- /bin/sh` desde el primer intento. Consulta [cómo recuperar la sesión](recuperar-sesiones.md) si ves `starting` o `AmbiguousRecovery`.

```bash
# Arrancar el daemon manualmente (si no usas `poimen tui`)
poimen daemon &

# Crear sesiones en segundo plano
poimen start
poimen start --cwd /ruta/al/proyecto -- bash
poimen start -- sh -c 'sleep 300 & echo "vivo"; exec sh'

# Listar e inspeccionar
poimen list
poimen inspect s1

# Adjuntar en crudo a una sesión (salir sin cerrarla con Ctrl-])
poimen attach s1

# Detener una sesión y comprobar el alcance de la limpieza
poimen stop s1
```

### Pasar de la CLI a la TUI y volver

1. Ejecuta `poimen start --request-id revision-42 -- /bin/sh` con el daemon activo. Conserva el ID que devuelve, por ejemplo `s1`.
2. En `poimen tui` pulsa `Ctrl-\` para navegar. `T` abre Tasks. Comprueba el PID y la RAM, selecciona una fila y pulsa Enter para escribir en esa terminal. `Ctrl-b d` desconecta el cliente.
3. Desde otra terminal, `poimen inspect s1` consulta el estado y `poimen attach s1` recupera la pantalla. `Ctrl-]` sale de la conexión CLI. Cuando una sesión termina sola, `poimen inspect` muestra `drain: complete`, `held_open` o `error` con los bytes leídos tras la salida: `complete` significa que llegó toda la salida; `held_open`, que el terminal siguió abierto tras 500 ms y puede faltar salida posterior. El daemon solo lo conoce si vio la salida mientras el holder seguía vivo (unos 2 s; con la TUI abierta o al consultar la sesión), y lo guarda en memoria: no sobrevive a un reinicio del daemon.
4. Guarda los cambios antes de pulsar `x` en Tasks o ejecutar `poimen stop s1`. Si aparece `stop unconfirmed`, vuelve a consultar el estado antes de dar por terminado el proceso.

### Resolver un cierre incompleto

Si `poimen stop s1` devuelve `cleanup incomplete`, el proceso principal puede haber terminado mientras otros procesos de la sesión siguen vivos. El daemon conserva la reserva y muestra `stopping`. Sustituye `s1` por tu sesión.

1. Ejecuta `poimen inspect s1`. Si el holder responde, `cleanup_status: incomplete` identifica el cierre pendiente y `cleanup_survivors` cuenta los procesos que seguían vivos en la última comprobación. Cero también puede indicar que falta confirmar la salida del proceso principal.
2. Espera y vuelve a ejecutar `poimen stop s1`. En la TUI abre Tasks con `T` en modo navegación, selecciona la sesión y pulsa `x` de nuevo. El panel se conserva si el cierre no se confirma. El reintento vuelve a observar la sesión sin enviar señales a una lista antigua de PID.
3. Comprueba el estado con `poimen list` o `poimen inspect s1`. Si sigue pendiente, conserva el directorio privado de la sesión y revisa la disponibilidad del holder y los permisos del directorio. Un `stop unconfirmed` también puede indicar que se perdió la respuesta o que falló la escritura del informe.

El informe `cleanup.json` se guarda en el directorio temporal de la sesión con permisos `0600`. Contiene la última observación de limpieza y puede desaparecer al retirar el directorio. En modo `process_group_limited` un proceso que se independiza puede quedar fuera del seguimiento. Las sesiones abiertas antes de actualizar pueden usar un holder sin informe.

### Mantener la conexión con la terminal

Si la salida supera la velocidad de lectura del cliente, Poimen desconecta ese lector al llenar su cola de 512 KiB. La TUI intenta recuperar la pantalla del panel activo. En la CLI consulta `poimen inspect s1`. Si la sesión sigue en ejecución, vuelve con `poimen attach s1`. El flujo conserva los últimos 64 KiB, por lo que podrías perder salida anterior. Antes de repetir una orden, comprueba si ya se ejecutó.

La TUI y `attach` ajustan el tamaño de la terminal hasta 256 filas, 512 columnas y 32.768 celdas en total. Una pantalla con muchos estilos puede aparecer en texto plano. Si al leerla aparece `FrameTooLarge`, reduce el tamaño del panel y vuelve a entrar.

Una aplicación que deja de leer puede llenar el MiB reservado para entrada. Si ves `resource_capacity` al escribir, espera a que vuelva a consumir datos. Las respuestas de terminal disponen de 64 KiB adicionales. Revocar un permiso retira los bytes pendientes de ese escritor, incluidos los que falten de un envío parcial. El programa aún puede leer lo que el sistema operativo ya aceptó.

`inspect` añade los siguientes campos cuando responde el holder de una sesión activa. Los clientes que lean las líneas por nombre pueden ignorar los nuevos campos. El protocolo local sigue en v1.

| Campo | Interpretación |
| --- | --- |
| `memory_bytes` | Valor en bytes que la TUI presenta en unidades legibles. Una muestra ausente se indica con `unknown`. |
| `memory_source` | `cgroup_v2` para el grupo de la sesión cuando dispone de medida, `rss` para la suma residente de sus procesos o `unknown`. La suma RSS puede contar páginas compartidas varias veces. |
| `descendant_count` | Número de procesos descendientes vivos, sin contar el programa principal. |
| `cleanup_capability` | `cgroup_v2_delegated` para un grupo delegado o `process_group_limited` para el seguimiento limitado del árbol. Un proceso independiente puede escapar a esta segunda modalidad. |

Si desaparece el holder, `inspect` pasa a `failed` y deja de mostrar sus PID como activos. Una desconexión del cliente conserva el proceso y la pantalla mientras estén vivos el programa y su holder.

---

## 6. Topología estable y CLI JSON para scripts y agentes

Cada pane lanzado por Poimen recibe automáticamente estas 6 variables autoritativas (sobreescribiendo cualquier intento de falsificación del entorno padre):

- `POIMEN_ENV=1`
- `POIMEN_MACHINE_ID` (ej. `local`)
- `POIMEN_WORKSPACE_ID` (ej. `w1`)
- `POIMEN_TAB_ID` (ej. `w1:t1`)
- `POIMEN_PANE_ID` (ej. `w1:p1`)
- `POIMEN_SOCKET` (ruta al socket del daemon)

El daemon conserva los espacios y pestañas, incluidos los vacíos, en `topology.json` (`0600`) junto a `state.db`. Los contadores avanzan aunque cierres un panel. Los nombres se guardan en SQLite. Tras reiniciar, `workspace list` muestra los espacios vacíos con `pane_count: 0` y `tab list` identifica sus pestañas vacías con `panes: []`.

### Preparar una pestaña para usarla después

Con el daemon activo, ejecuta `poimen workspace new`. Usa el ID devuelto en `poimen tab new --workspace w2` y guarda el ID de la pestaña. Por ejemplo, si devuelve `w2:t3`, puedes abrir una shell allí cuando quieras con `poimen start --tab w2:t3 -- /bin/sh`.

También puedes usar `Ctrl-\` en la TUI y recorrer el árbol con `j` y `k`. Pulsa Enter sobre la pestaña vacía para abrir su primer panel. Un clic en esa pestaña hace lo mismo. La barra superior muestra las pestañas con sesiones. El árbol lateral incluye las vacías.

Al actualizar un archivo antiguo que solo contiene contadores, Poimen conserva los IDs siguientes y recupera las relaciones de las terminales identificadas. Los datos antiguos no permiten reconstruir espacios vacíos que nunca se guardaron. Consulta el [formato de almacenamiento](../protocol/local.md#workspace-and-tab-directory) antes de volver a una versión anterior.

### Recorrer listas largas

En Skills, Roles, Tasks, Git Changes, Hosts y Patterns, usa las flechas, `j` y `k` o la rueda. El indicador `17/24` significa que está seleccionada la fila 17 de 24. Los clics solo afectan al modal abierto. Esc o `q` lo cierra. La rueda sobre el explorador desplaza la selección. Sobre Agents desplaza su lista sin cambiar de sesión.

### Revisar cambios grandes en Git

Pulsa `Ctrl-\` para entrar en navegación y `G` para abrir Git Changes. Selecciona una ruta con `j` o `k`. Usa `s` para añadirla al índice y `u` para retirarla conservando el archivo, incluso antes del primer commit. Los nombres con espacios, acentos o ` -> ` se tratan como rutas literales.

- `[partial]` indica que la lista superó 4096 filas o 1 MiB de salida de Git en ese worktree. Consulta `git status --short --untracked-files=all` para ver el resto.
- `[preview truncated]` indica una vista recortada. Poimen muestra hasta 64 KiB de entrada y hasta 180 líneas de archivos nuevos o 200 de un diff. Revisa `git diff` y `git diff --cached` antes de confirmar. El límite de la vista no limita lo que añades al índice con `s`.
- La lista y el diff los lee el daemon, con un máximo de 15 segundos por consulta. Si Git no responde a tiempo, el modal lo indica y puedes repetir con `r`. Si pide reiniciar el daemon, el que está en marcha es de una versión anterior a la TUI.
- `s`, `u` y `:commit` actúan sobre lo que ves. Si otro programa cambió el índice, Poimen no toca nada, actualiza la lista y te pide revisarla.
- `:commit` muestra `committing...` y puedes seguir trabajando mientras corren los hooks. El commit continúa aunque cierres la TUI y se detiene a los 10 minutos. Si falla, verás la salida de Git y lo añadido al índice se conserva.
- Si aparece `outcome unknown, check git log`, el commit se interrumpió y puede existir. Compruébalo con `git log` antes de repetirlo.
- Los hooks y la firma usan el entorno del daemon. De tu terminal reciben solo `PATH`, `GPG_TTY`, `SSH_AUTH_SOCK` y el nombre y correo de autor y de quien confirma.
- Para un archivo sin seguimiento, Poimen examina los primeros 4 KiB al detectar binarios. La vista previa solo abre archivos regulares dentro del worktree, sin seguir enlaces simbólicos.

### Crear un pull request (`poimen pr`)

Desde un worktree con commits, en una terminal fuera de Poimen y con el daemon en marcha:

```bash
poimen pr show                    # qué se publicaría: repositorio, rama, commits, título y descripción
poimen pr show --base develop     # comparar con otra base (también --remote NOMBRE y --json)
poimen pr create                  # lo mismo, y tras confirmar sube la rama y crea el pull request
poimen pr create --title "..." --description-file notas.md --draft
poimen pr link https://github.com/acme/tool/issues/12   # vincular un issue o un pull request a la rama
poimen pr link                    # ver los vínculos (--remove URL quita uno)
```

- `pr create` enseña el borrador y pregunta antes de publicar. Fuera de una terminal no publica: devuelve un recibo para repetir la orden con `--accept RECIBO`. Si cambia el texto, un commit o el destino, el recibo deja de valer.
- Sube solo el commit que has visto, sin force, sin etiquetas y sin submódulos. Los hooks `pre-push` se ejecutan. Si la rama remota ha avanzado por otro lado, falla y no la toca.
- Si la rama ya tiene un pull request abierto, solo sube los commits y conserva su título y su descripción. Repetir la orden tras un corte lo encuentra en lugar de crear otro.
- La publicación sigue en el daemon aunque cierres la terminal. La subida se detiene a los 10 minutos. Si aparece `it is not known whether...`, repite la orden.
- La subida no puede pedirte una contraseña: usa `ssh-agent` o el ayudante de credenciales de Git (`gh auth setup-git`).
- `pr show` no publica nada. Los dos necesitan la CLI de GitHub (`gh`) instalada y con sesión (`gh auth login`). Poimen no lee ni guarda el token, y tampoco usa `GH_TOKEN`.
- Los commits se comparan con la base según tu último `git fetch`.
- Un agente puede sugerir el texto desde su worktree con `poimen pr propose --title "..." --description-file -`. No puede ver el borrador ni cambiar los vínculos. `pr show` indica qué panel lo propuso.
- Para devolver fallos de CI y comentarios de revisión al hilo que creó el PR (P72, solo operador):
  - `poimen pr watch <THREAD_UID> <PR_URL> [--poll-secs N] [--json]` registra el PR vinculado en modo **borrador por defecto** (`auto_send = false`).
  - `poimen pr feedback <THREAD_UID> [--poll] [--send DEDUP_KEY] [--auto-send on|off --max-auto N] [--json]` consulta checks y comentarios mediante `gh` (respetando `X-RateLimit-*`/`Retry-After` y deteniéndose al cerrar o fusionar el PR), muestra la antigüedad del dato, deduplica cada fallo/comentario para entregarlo una sola vez y envuelve el contenido externo como datos no confiables sin alterar permisos. El envío automático requiere autorización explícita por hilo y tiene un máximo de repeticiones (`--max-auto`, tope `20`).
- Los paneles de la TUI no actúan como operador: `pr show`, `pr create` y `pr link` se rechazan ahí.
- Los vínculos y las propuestas pertenecen a la rama y se conservan al reiniciar el daemon.
- Solo funciona con GitHub y con remotos `https://` o SSH que nombren el host real, no un alias de `~/.ssh/config`.

### Contrato de salida de la CLI JSON
Todos los subcomandos bajo `workspace`, `tab`, `pane` y `agent` siguen un contrato estricto:
- **Código `0`:** éxito, JSON en `stdout`.
- **Código `1`:** error en tiempo de ejecución, JSON en `stderr`.
- **Código `2`:** error de uso (flags inválidos, tecla desconocida, argumentos faltantes).

### Consultar recursos y cambios

Abre una shell con el mismo directorio de ejecución del daemon y sustituye `w1` por un espacio de `poimen workspace list`.

```sh
poimen control capabilities
poimen control list w1
```

La primera orden muestra la versión y los métodos permitidos para esa conexión. La segunda entrega una página JSON por línea. Acumula las páginas hasta encontrar `page.next.watch`. Los recursos representan tareas, ejecuciones, nodos y resultados registrados. Puedes tener paneles activos y una lista de recursos vacía.

Usa el `uid` de una fila con `poimen control get w1 "$uid"`. Para esperar un cambio, copia el cursor de la última página. Con `jq` puedes extraerlo automáticamente.

```sh
cursor=$(poimen control list w1 | jq -r '.page.next.watch // empty')
poimen control watch w1 "$cursor"
```

La espera termina al recibir un cambio o tras un máximo de 15 segundos de observación. Guarda `frame.cursor` después de aplicar el cambio. Ante `frame: null` conserva el cursor anterior. Un latido indica que el lector sigue disponible. Si recibes `cursor_expired`, vuelve a listar. Si recibes `unsupported_version`, el daemon sigue usando el protocolo anterior y las sesiones clásicas continúan disponibles.

Los comandos de `control` son de consulta. El [SDK v2](../protocol/schema/README.md) permite que un operador registre un plan y solicite su cancelación. Registrar el plan lo deja en cola. El [lector de cambios](list-watch.md) describe la recuperación de una vista.

### Saber qué hilo te necesita (avisos, P62)

Cuando un hilo pide permiso, hace una pregunta, termina o falla, el daemon crea un aviso. Lo ven todos tus clientes a la vez: la TUI, la CLI y los clientes externos con `observe`.

```sh
poimen control attention w1            # avisos del espacio, en JSON
poimen control read w1 "$uid"          # marcarlo leído para todos
```

| Motivo (`spec.reason`) | Aparece | Desaparece |
|---|---|---|
| `permission`, `question` | El agente espera una respuesta (`spec.request` es la petición) | Al responderla o al cancelarse |
| `done`, `failed` | El turno terminó bien o falló | Al empezar el siguiente turno o al borrar el hilo |

Un turno que cancelas tú no crea aviso. `status.phase` es `unread` o `read`, y leerlo en un cliente lo marca en los demás. Un reinicio del daemon no duplica avisos ni recupera los retirados. Un cliente que vuelve a listar recibe solo los vigentes; si sigue la lista con `watch`, ve cada aviso nuevo, leído o retirado. Para filtrar, usa el selector: `kind` `Attention`, `target` con el hilo o `phase`.

El aviso solo contiene identificadores, el motivo y la hora, nunca texto de la conversación, órdenes ni código. Para leer qué pide un permiso, consulta la petición con `poimen thread requests`, que respeta los permisos de quien pregunta.

### Identificar la sesión de un panel

Usa `poimen pane resolve w1:p2` para obtener el ID de la sesión en ejecución, su estado y el espacio, pestaña y máquina del panel. Desde una shell administrada puedes usar `poimen pane resolve --current`. Si has cerrado el panel, la orden devuelve `unknown_pane`. Para descubrir los paneles disponibles, usa `poimen pane list`.

El SDK también permite listar carpetas, buscar por nombre y leer archivos de un proyecto con `poimen_sdk::files` (`open`, `list`, `find`, `read` y `save`). Aún no hay comando de CLI ni vista para esto. La lectura se corta a los 4 MiB, no sigue enlaces y no entra en `.git`. Los archivos que Git ignora salen marcados en las listas y no aparecen en las búsquedas. Un agente gestionado solo puede abrir su worktree y no puede leer por esta vía los archivos ignorados, como `.env`.

`save` reemplaza un archivo existente de hasta 4 MiB y solo está disponible para el operador:

- Necesita la huella (`version`) que devolvió `read`. Si el archivo cambió desde entonces responde `conflict` y no lo toca: vuelve a leerlo antes de guardar.
- `unwritable_file` indica que no se puede reemplazar. Revisa si es de solo lectura, de otro usuario, un enlace o tiene varios enlaces duros.
- Conserva permisos, dueño y atributos. No crea archivos ni carpetas nuevas.
- Si otro programa guarda justo antes del reemplazo, su cambio puede perderse. Esa ventana es muy corta, pero existe.
- Si el daemon se interrumpe durante un guardado puede quedar un archivo `.poimen-save-*.tmp`. Puedes borrarlo.

La CLI usa `PoimenClient::resolve_pane` del SDK. Con un daemon actualizado consulta directamente el panel por su ID. Si el daemon v1 carece de esa capacidad, conserva la compatibilidad leyendo la lista. Un rechazo de permisos se entrega al llamante sin hacer otra consulta.

### Comandos de `workspace`, `tab` y `pane`
```bash
# Explorar y crear topología
poimen workspace list
poimen workspace new
poimen workspace rename w1 "api"      # nombre de visualización; el id no cambia
poimen tab list --workspace w1
poimen tab new --workspace w1
poimen tab rename w1:t1 "build"
poimen pane rename w1:p1 "servidor"   # sin nombre, lo quita
poimen pane list --workspace w1

# Dividir sin robar el foco
poimen pane split --pane w1:p1 --no-focus --cwd /ruta/repo

# Ejecutar un comando y leer salida / esperar patrón
poimen pane run w1:p2 "cargo test"
poimen pane read w1:p2 --mode visible --lines 40     # modos: visible | recent | unwrapped
poimen pane wait-output w1:p2 --match "test result: ok" --timeout-ms 15000
poimen pane wait-output w1:p2 --regex "passed; 0 failed" --timeout-ms 15000

# Enviar teclas con validación previa (si alguna tecla es inválida no se envía nada)
poimen pane send-keys w1:p2 Ctrl-c Enter

# Desde dentro de un pane de Poimen puedes usar --current en lugar del ID explícito:
poimen pane read --current --mode visible
```

### Esperar una señal de la terminal

Elige una shell libre y usa una señal distinta en cada ejecución. El siguiente ejemplo divide el texto para que el eco de la orden no produzca una coincidencia prematura.

```sh
poimen pane run w1:p2 "printf 'LISTO_%s\n' 42"
poimen pane wait-output w1:p2 --match LISTO_42 --timeout-ms 3000
poimen pane wait-output w1:p2 --regex 'LISTO_[0-9]+' --timeout-ms 0
```

La espera comprueba la salida reciente y la pantalla visible, incluso si la señal llegó antes de ejecutar la consulta. Devuelve `matched`, el texto de `match` y la posición `output_offset` en bytes. El plazo predeterminado de cinco segundos incluye conectar, localizar el panel y leer la respuesta. Con `--timeout-ms 0` se consulta una sola vez, con un máximo de un segundo para la comunicación local.

Si recibes `timeout`, revisa el contenido con `poimen pane read w1:p2 --mode recent` antes de decidir si conviene seguir esperando. Si el proceso termina durante la espera sin producir la señal, recibirás `session_exited`. Si el panel ya estaba cerrado, recibirás `unknown_pane`. Repetir la consulta es seguro. Repetir `pane run` volvería a ejecutar la orden.

### Comandos de control de agentes (`poimen agent`)
> **Autodetección del daemon:** cualquier comando `poimen ...` ejecutado **desde dentro de un pane de Poimen** detecta automáticamente el daemon correcto a partir de `$POIMEN_SOCKET` sin tener que pasar `--runtime-dir`.

```bash
# Conciencia situacional en una sola llamada (identidad, rol, worktree, compañeros, buzón y esperas)
poimen agent whoami

# Lanzar y listar agentes con nombre único por workspace (muestra rol, vendor, pane y worktree)
poimen agent start --name worker-1 --workspace w1 --cwd /ruta/repo -- sh
poimen agent list --workspace w1

# Enviar un prompt (bracketed paste atómico) y esperar respuesta/bloqueo/stall
poimen agent prompt worker-1 "Ejecuta los tests unitarios" --wait --until "DONE" --timeout-ms 30000 --stall-ms 5000

# Esperar y leer salida de un agente (acepta nombre, @nombre o ID de pane)
poimen agent wait worker-1 --until "DONE" --timeout-ms 30000
poimen agent read worker-1 --mode recent --lines 60
```

---

## 7. Bus durable de mensajes y esperas (`waits`) entre agentes

Cada mensaje admite **8.192 bytes de texto UTF-8**. Para enviar un informe largo, guarda el contenido en una ruta que el destinatario pueda leer y envía la ubicación y un resumen. `poimen list` y `poimen agent inbox` reúnen las páginas automáticamente. En `inbox`, `--limit 20` devuelve como máximo 20 mensajes entre todas las páginas y `--unread` aplica el filtro antes de contarlos.

El daemon mantiene un buffer/bus persistente en SQLite (`state.db`, WAL, `0600`) para coordinar agentes sin perder mensajes si el daemon se reinicia. Todos los comandos aceptan **nombre de agente** (`coder-1` o `@coder-1`) o **`PaneId`** (`w1:p2`):

```bash
# Enviar mensaje directo (por nombre o pane) o broadcast (omite --to para todo el workspace)
# Tipos (--kind): brief | update | deliverable | question | system
poimen agent send --to coder-1 --kind brief "Revisa crates/holder"
poimen agent send --kind update "Compilación lista"

# Leer buzón y confirmar lectura (ack)
poimen agent inbox --current --unread --limit 20
poimen agent inbox --agent coder-1 --unread
poimen agent ack <MSG_ID> --current

# Registrar, consultar y resolver esperas explícitas entre agentes (acepta nombres o panes en --await)
poimen agent register-wait --await coder-1,tester-1 --reason "Esperando pruebas"
poimen agent waits --workspace w1
poimen agent resolve-wait <WAIT_ID> --summary "Pruebas en verde"
poimen agent cancel-wait <WAIT_ID> --reason "Cancelado por el coordinador"
```

---

### Si se corta la conexión al delegar en otra máquina

Actualiza los daemons de ambos equipos antes de usar `delegate --machine`. Con una versión anterior, el lanzamiento se rechaza durante la preparación. El destino B espera a que el origen A guarde `commit_start` y le envíe el permiso para ese intento.

Si el error incluye `assignment_uid`, guarda ese identificador. B podría estar ejecutando la tarea aunque A no haya recibido la respuesta. Desde el agente de origen, consulta el intento y, si quieres detenerlo, cancélalo con el mismo identificador.

```sh
poimen agent coord remote-status --assignment-uid <UUID>
poimen agent coord remote-cancel --assignment-uid <UUID>
```

Si B indica `failed_before_start`, usa `remote-cancel` para cerrar el intento. Si la parada queda en `cancel_pending`, repite la cancelación al recuperar la conexión. Espera a que A indique `closed` antes de volver a delegar. Otra llamada a `delegate` crea una tarea distinta y podría duplicar el trabajo.

## 7b. Vendors, Roles, Patrones y Skills (inspirado en Shepherd + `lowmem`)

Poimen incluye de serie **4 proveedores**, **8 roles**, **21 patrones** (3 ordenados + 10 plantillas tipadas de Poimen A20 + 8 topologías y recetas de Shepherd) y **19 skills** integrados y configurables en TOML (`config.toml` / `.poimen/config.toml`) y Lua (`~/.config/poimen/init.lua`):

- `simulator` viene dentro del binario. `claude`, `codex` y `gemini` (`agy`) usan programas externos. Consulta [cómo se entregan las instrucciones](agentes.md). Puedes declarar vendors propios en `[vendors.<nombre>]` **solo en ámbito de usuario** (el archivo de proyecto `.poimen/config.toml` rechaza `[vendors]` por seguridad).
- `acp_mode` marca un vendor que habla ACP (Agent Client Protocol) en lugar de usar un terminal, y dice qué modo de permisos debe confirmar antes de recibir un mensaje. Se usa con `:chat` en la TUI o con `poimen thread` ([Conversar con un agente](hilos.md)); `poimen spawn` lo rechaza. Vienen de serie `claude-acp` (`claude-agent-acp`) y `codex-acp` (`codex-acp`); para otro agente usa un nombre propio y no pierdes el `claude` o `codex` de terminal. `acp_modes` y el límite `permission_ceiling` de `[threads]` se explican en [Modos de permiso](hilos.md#modos-de-permiso).
  - Cuando ese agente pide permiso, espera tu respuesta y sigue ocupando memoria. `thread_requests` enseña el comando o los cambios y `thread_answer` elige una de las opciones del agente o lo rechaza. Solo vale la primera respuesta y queda guardado quién decidió. «Permitir siempre» lo recuerda el agente y puede durar más que la conversación. El agente también puede hacer preguntas con un formulario; Poimen solo acepta valores que encajen en él y no guarda aparte lo que escribes.
  - Reiniciar o actualizar el daemon no detiene estos agentes: el turno continúa donde estaba y nada se envía dos veces. Los mensajes en cola esperan a que la reanudes. Un agente en reposo recuerda la conversación y sigue ocupando memoria hasta que la cierres con `thread_close`. Si la versión nueva no puede leer el estado de la anterior, el turno falla y su agente se detiene.
  - Si se pierde el proceso del agente, el turno falla y nada se reenvía. Una respuesta tuya que quizá no le llegó aparece como `unconfirmed` en `thread_requests`: comprueba qué hizo el agente antes de repetir el mensaje.
- **Roles integrados (8):**
  - `brain` (`claude`, `resource_role = "lead"`, `permission_ceiling = "full"`, `can_spawn = true`, skills: `plan-tasks`, `poimen-orchestrate`, `poimen-bus`, `poimen-control`, `poimen-events`)
  - `coder` (`codex`, `worktree = true`, `resource_role = "active"`, `permission_ceiling = "edit"`, skills: `implement-task`, `write-tests`, `conventional-commits`, `poimen-events`)
  - `reviewer` (`gemini`, `must_differ_from = "coder"`, `permission_ceiling = "ask"`, `read_only_default = true`, skills: `code-review`, `security-review`, `poimen-events`)
  - `auditor` (`claude`, `must_differ_from = "coder"`, `permission_ceiling = "ask"`, `read_only_default = true`, skills: `security-review`, `code-review`)
  - `tester` (`claude`, `permission_ceiling = "edit"`, skills: `write-tests`, `debug`, `poimen-events`)
  - `researcher` (`gemini`, `permission_ceiling = "ask"`, `read_only_default = true`, skills: `docs-lookup`, `plan-tasks`, `poimen-events`)
  - `docs` (`gemini`, `permission_ceiling = "edit"`, skills: `docs-lookup`, `manual-sync`, `poimen-events`)
  - `architect` (`claude`, `resource_role = "lead"`, `permission_ceiling = "ask"`, `read_only_default = true`, skills: `plan-tasks`, `security-review`, `docs-lookup`, `poimen-events`)
- **Catálogo de Patrones (21 plantillas: 3 ordenadas + 18 tipadas con fallo acotado):**
  - **Ordenados (3):** `feature-flow`, `bugfix-fast`, `audit-hardening`.
  - **Tipados Poimen A20/P28 (10):** `@coordinator-workers`, `@hierarchy`, `@blackboard`, `@proposal-selection`, `@iterative-review`, `@tests-first`, `@independent-tests`, `@mutation-testing`, `@module-coverage`, `@memory-debugging`.
  - **Topologías y recetas Shepherd (8):** `@orchestrator-worker`, `@hierarchical`, `@market`, `@reflection-loop`, `@tdd`, `@agentcoder`, `@planner-workers-reviewer`, `@self-debug`.
  - Cada plantilla tipada declara `description`, cota de intentos (`max_attempts`, por defecto `3`, rango `1..=10`), cota de tiempo (`timeout_secs`, por defecto `900 s`, rango `1..=7200 s`) y techo de permisos por nodo (`max_permission_ceiling`). El daemon detiene un intento que supere su tiempo, bloquea nuevos reintentos al agotar `max_attempts` (`phase = "error"`), y el validador rechaza cualquier plan generado o importado que solicite permisos extra o amplíe el techo respecto a su plantilla base.
- **Catálogo de Skills en 3 niveles (`project > user > built-in`):**
  - **19 skills listos al instante**, incluyendo la skill global por defecto **`poimen-comms`** (inyectada automáticamente en `$POIMEN_SKILLS_DIR/poimen-comms/SKILL.md` para **todos** los agentes lanzados), que enseña a cada agente sus variables `POIMEN_*`, cómo descubrir dónde están los demás agentes (`poimen agent whoami`, `poimen agent list`, `workspace/tab/pane/machine list`), cómo coordinarse sobre el bus durable (`send`/`inbox`/`ack`) y `waits`, cómo leer panes sin interrumpir y cómo respetar techos de permisos y worktrees aislados.
  - Skills inspiradas en Shepherd: **`poimen-control`** (control seguro de workspaces/tabs/panes/agentes con `POIMEN_ENV=1`), **`poimen-events`** (coordinarse por eventos con `poimen agent send`, `inbox` y `ack`; los tópicos con nombre aún no están disponibles para los agentes, así que la skill les dice que no los usen) y la checklist ampliada de **`code-review`**.
  - Resto del catálogo built-in: `plan-tasks`, `implement-task`, `code-review`, `security-review`, `write-tests`, `debug`, `conventional-commits`, `pr-workflow`, `docs-lookup`, `manual-sync`, `lang-rust`, `lang-ts`, `lang-python`, `lang-go`, `poimen-bus`, `poimen-orchestrate`.
  - Detección automática de lenguaje del repositorio (`Cargo.toml` → `lang-rust`, `package.json`/`tsconfig.json` → `lang-ts`, `pyproject.toml`/`requirements.txt` → `lang-python`, `go.mod` → `lang-go`). Solo se añaden a roles que escriben, prueban, revisan o depuran código (con `implement-task`, `write-tests`, `code-review`, `debug` o una skill `lang-*`); `docs`, `brain`, `researcher` y `architect` no las reciben.
  - Directorio personal `~/.config/poimen/skills/_global/` o `[skills].global` del usuario para aplicar skills a todos los roles, `[skills].disabled` para excluirlos (incluso `poimen-comms` si el usuario desea desactivarla), y `poimen skill reset` para restaurar un built-in sobreescrito.

### Trabajo entre CLI y TUI

Consulta [Trabajo entre CLI y TUI](trabajo.md) para iniciar un objetivo, responder preguntas pendientes, recuperar evidencias y cancelar un flujo desde cualquiera de los dos clientes.

### Conversar con un agente (`:chat` y `poimen thread`)

Consulta [Conversar con un agente](hilos.md) para crear un hilo, enviar mensajes, responder permisos y gestionar la cola desde la TUI o con comandos JSON. Para [cambiar de proveedor](hilos.md#cambiar-de-proveedor-en-el-mismo-hilo), revisa y confirma el mensaje con `poimen thread handoff`.

### Biblioteca de agentes

Consulta [Catálogos locales](catalogos.md) para copiar plantillas, revisar la precedencia antes de guardar y asignar skills a una sola sesión.

### Varias cuentas por proveedor (`poimen account`, #473)

Registra, por ejemplo, una cuenta de Claude personal y otra de trabajo. Poimen guarda solo referencias en `~/.config/poimen/accounts.toml` (permisos `0600`): un identificador estable, el alias, el tipo de acceso y la carpeta del perfil del proveedor. Nunca guarda tokens ni lee archivos de credenciales. Un `.poimen/config.toml` de proyecto no puede definir cuentas.

```bash
mkdir -m 700 ~/.claude-trabajo
poimen account add claude personal --access subscription   # sin --profile: la instalación de siempre
poimen account add claude trabajo --profile ~/.claude-trabajo --access subscription
poimen account login trabajo        # inicio de sesión oficial de Claude con ese perfil
poimen account check                # estado de cada cuenta
poimen account default trabajo      # predeterminada de su proveedor
poimen account rename trabajo studio
poimen account unlink studio --yes  # sin --yes explica el efecto y no cambia nada
poimen account list
```

- Sin `--profile`, la cuenta usa la ubicación habitual del proveedor tal cual (no apuntes `--profile` a `~/.claude`: Claude guarda parte de esa sesión en `~/.claude.json`). Solo una cuenta por proveedor puede usarla. Las demás necesitan una carpeta propia.
- La primera cuenta de un proveedor queda como predeterminada. Renombrar cambia el alias, no el `id`.
- `check` llama a `claude auth status` con `CLAUDE_CONFIG_DIR` o a `codex login status` con `CODEX_HOME` apuntando al perfil. Estados: `ok`, `unverified` (hay sesión pero no se sabe de quién, o la respuesta no se entiende), `no_session`, `expired` y `unsupported` (Antigravity y los demás proveedores, por ahora). `same_account_as` avisa si dos perfiles son la misma cuenta; la identidad no se muestra ni se guarda.
- El perfil debe ser una carpeta tuya, cerrada a grupo y otros. Dos cuentas activas no pueden compartir alias ni perfil.
- Desvincular no borra el perfil ni cambia sesiones en marcha; el registro queda para el historial y el alias vuelve a estar libre.
- Sin `accounts.toml` todo funciona como antes.

**Cuenta de cada hilo (#474).** `poimen thread create W --account ALIAS` fija la cuenta del hilo. Sin `--account`, el primer mensaje usa la predeterminada del proveedor que elijas. `poimen thread mode HILO --vendor V`, `poimen thread show` y la cabecera de `:chat` (`claude@trabajo`) la muestran antes de enviar nada. El hilo guarda esa cuenta: reabrirlo, bifurcarlo, procesar su cola o reiniciar el daemon no la cambia, aunque cambies la predeterminada. Si la cuenta se desvincula, el hilo no arranca y lo explica (`account_unavailable`); crea otro hilo con la cuenta que quieras. Una cuenta de otro proveedor se rechaza (`account_provider_mismatch`). Si hay cuentas del proveedor pero ninguna predeterminada, elige una (`account_required`). El perfil solo se pasa al proceso de ese agente. Los hilos anteriores a esta versión siguen sin cuenta.

**Cuenta de cada agente lanzado (#474).** `poimen spawn ROL --account ALIAS` lanza el agente con esa cuenta. Sin `--account` se usa la preferida del workspace y, si no hay, la predeterminada del proveedor. La salida JSON trae `account` (`id` y `alias`). `:spawn` en la TUI sigue el mismo orden, y si no puede elegir lo dice en la barra de estado. Para preferir una cuenta en un workspace: `poimen account default ALIAS --workspace W`; solo afecta a lo que se lance después. El perfil va solo al proceso de ese agente y su `id` queda en la política del agente, así que se conserva al reiniciar el daemon. `poimen agent start` y la delegación entre agentes siguen sin cuenta por ahora.

### Comandos JSON de `vendor`, `role`, `skill`, `machine` y `pattern`
```bash
# Vendors instalados y detectados en $PATH
poimen vendor list

# Roles (integrados y personalizados, incluyendo export/import)
poimen role list
poimen role show coder
poimen role create migrator --vendor claude --worktree --permission-ceiling edit --skill implement-task,write-tests
poimen role add-skill coder security-review
poimen role remove-skill coder security-review
poimen role export coder --out coder.role.toml
poimen role import coder.role.toml --preview
poimen role delete migrator

# Skills (creación en 0600, adjuntar a roles, globales, desactivar, reset y explicación de precedencia)
poimen skill list
poimen skill show poimen-comms
poimen skill create sql-safety --description "Use when writing SQL queries or migrations." --role coder
poimen skill attach sql-safety --role reviewer
poimen skill global conventional-commits
poimen skill disable lang-go
poimen skill explain poimen-comms
poimen skill reset code-review

# Máquinas privadas WireGuard y patrones multi-rol (CLI + broadcast automático del roster al bus)
poimen machine list
poimen pattern list
poimen pattern show feature-flow
poimen pattern run bugfix-fast "Corrige fallo del parser"

# Validación cruzada (roles, vendors, techos de permisos, máquinas privadas y SKILL.md)
poimen config check

# Lanzar agentes por rol (resuelve vendor/fallback, crea git worktree si role.worktree=true e inyecta POIMEN_SKILLS_DIR 0700/0600 con poimen-comms)
poimen spawn coder "Implementa el endpoint /health con tests"
poimen spawn reviewer --workspace w1
poimen spawn tester --vendor claude --no-worktree --shell-fallback
```


Si el lanzamiento falla antes de empezar, Poimen retira el worktree y la rama que acababa de crear. Si ya contienen cambios, Git se niega a borrarlos: se conservan y el error lo indica (`kept worktree` / `kept branch`). La pestaña vacía hay que cerrarla a mano.

- Para iniciar un hilo desde una issue externa (P73, solo operador):
  - `poimen issue preview <ISSUE_URL> --role ROLE [--worktree DIR] [--note TEXT] [--json]` (o `:issue <URL> [role]` en TUI) consulta la issue mediante `gh` sin arrancar ningún agente, muestra el texto, el rol, los hilos o pull requests ya existentes para esa issue y la huella `review_digest`, separando el cuerpo de la issue como datos externos no confiables.
  - `poimen issue start <ISSUE_URL> --role ROLE --worktree DIR --vendor V --reviewed DIGEST [--allow-duplicate] [--json]` crea el hilo únicamente tras revisar `review_digest` (y exige `--allow-duplicate` si ya existía un hilo o PR), sin comentar, asignar ni cerrar la issue.
  - `poimen issue <comment|assign|close> <ISSUE_URL> [--body TEXT | --assignee USER] [--confirm TOKEN]` exige una confirmación separada ligada a la acción exacta.

### Scripts de ciclo de vida de worktrees (`[worktree]`, P70)

Un proyecto puede declarar scripts de preparación, ejecución y limpieza en `.poimen/config.toml` (`[worktree.setup]`, `[worktree.run]`, `[worktree.cleanup]`, con `program`, `args` y `timeout_secs` acotado a `1..=3600` sin poder subir un límite del usuario):

```bash
# Inspeccionar scripts declarados y sus huellas SHA-256 (incluye archivos del repositorio)
poimen worktree scripts [--cwd DIR] [--json]

# Autorizar o revocar explícitamente un script en esta máquina (solo operador, nunca desde un pane)
poimen worktree approve setup [--fingerprint SHA256]
poimen worktree revoke setup

# Ejecutar un script autorizado en una sesión gestionada (admisión de memoria + limpieza de procesos)
poimen worktree run setup /ruta/al/worktree

# Limpiar un worktree (rechaza worktrees con cambios sin guardar o commits sin publicar)
poimen worktree cleanup /ruta/al/worktree
```

Ningún script del repositorio se ejecuta sin autorización previa del operador; cualquier edición en `.poimen/config.toml` o en el archivo de script referenciado cambia su huella SHA-256 e invalida la autorización. Durante `poimen spawn`, si `[worktree.setup]` falla o no está autorizado, el agente no arranca y el worktree permanece disponible para inspección.

### Enviar una tarea a varios agentes (`poimen fanout`, #628)

Un fan-out envía la misma tarea a entre 2 y 8 agentes a la vez. Cada intento es un hilo normal, en su propio worktree y desde la misma revisión. Tú comparas los resultados, publicas el mejor como pull request y descartas el resto.

```bash
cd ~/src/mi-repo   # el repositorio de esta carpeta es la base
poimen fanout start W \
  --attempt claude --attempt codex:trabajo --attempt claude@reviewer \
  --checks 'cargo test' --mode edit -- "añade reintentos a fetch"
poimen fanout list [W]          # los fan-outs, con su comparación
poimen fanout show ID
poimen fanout cancel ID         # detiene los intentos en marcha
poimen fanout pick ID N [--title T] [--description-file F] [--draft] [--confirm TOKEN]
poimen fanout discard ID [N...] [--confirm TOKEN]
```

`W` es el workspace (`poimen workspace list`). La tarea admite hasta 64 KiB. Cada intento se escribe `VENDOR[:CUENTA][@ROL]`. `--mode` (`deny`, `ask`, `edit` o `full`) vale para todos los intentos y no supera el techo del rol. Todos los comandos aceptan `--json`.

**La base** debe estar en una rama, con al menos un commit y sin cambios. Los archivos sin seguimiento cuentan como cambios; los ignorados no.

**Cada intento** trabaja en `<carpeta del repo>/../_worktrees/poimen-fanout-<8 hex>-<n>`, en la rama `poimen/fanout-<8 hex>-<n>`. Los 8 hex son los últimos del id del fan-out. Puedes abrir el hilo en `:chat` y seguir la conversación; la comparación vuelve a seguirlo.

**La comparación** muestra estado, archivos, líneas `+/-` (incluyen los archivos nuevos sin seguimiento), checks, tiempo y coste. El coste es `-` si el proveedor no lo informa. `--checks` se ejecuta con `sh -c` en cada intento terminado, de uno en uno y con un máximo de 10 minutos.

#### En la TUI (`:fanout`)

`:fanout` (alias `compare` y `race`) abre la lista de fan-outs del workspace. `N` abre el formulario de uno nuevo. Usa como base la carpeta del panel de terminal enfocado.

| Dónde | Tecla | Acción |
|---|---|---|
| Lista | `j`/`k`, `Enter` | Elegir y comparar |
| Comparación | `j`/`k` | Elegir intento |
| Comparación | `Enter` | Abrir el hilo en `:chat` |
| Comparación | `d` | Ver en Git Changes los cambios sin commit del intento |
| Comparación | `p`, después `y` | Revisar el borrador y publicar el PR |
| Comparación | `x`, después `y` | Descartar el intento elegido |
| Comparación | `X`, después `y` | Descartar todos los no elegidos |
| Comparación | `c`, `r` | Cancelar los intentos, refrescar |
| Lista y comparación | `N`, `?` | Nuevo fan-out, ayuda |
| Vista previa | `n`/`Esc` | Cancelar sin hacer nada |
| Formulario | `Tab`, `Ctrl+S`, `Esc` | Siguiente campo, empezar, volver |
| Formulario, en un intento | `←`/`→`, `a`, `o`, `+`, `-` | Agente, cuenta, rol, añadir, quitar |

`Esc` en la comparación vuelve a la lista. `Ctrl+\` cierra la vista.

#### Publicar el ganador (`pick`)

Solo puedes elegir cuando no queda ningún intento en marcha. Si alguno tarda demasiado, ejecuta antes `poimen fanout cancel ID`: un fan-out cancelado se puede elegir.

En un fan-out `done` todos los checks ya terminaron. Uno `cancelled` se puede elegir o descartar aunque un check siga en marcha: la tabla del PR muestra entonces `-` en checks. Si ese check termina entre la vista previa y la confirmación de `pick`, la descripción y el token cambian y la respuesta es `conflict`: vuelve a pedir la vista previa.

1. La vista previa muestra el borrador del PR. El título es la primera línea de la tarea. La descripción lleva la tarea y la tabla comparativa.
2. Al confirmar, Poimen hace commit del trabajo pendiente en la rama del intento. Se ejecutan los hooks y la firma del repositorio. Si un hook cambia los archivos, responde `conflict` y no publica nada; el commit del hook queda en la rama.
3. Publica con las mismas reglas que `poimen pr create`: necesita GitHub y `gh` con sesión, y no fuerza el push.

La CLI pide confirmación. Sin terminal, o con `--json`, muestra un token y no hace nada: repite el comando con las mismas opciones y `--confirm TOKEN`. El token vale solo para ese intento, ese árbol, ese título y descripción, esa rama y repositorio, y con o sin `--draft`: si cambias algo, la respuesta es `conflict`. Si publicar tarda más que una petición, la CLI espera hasta 10 minutos. Repetir el mismo comando encuentra el mismo PR. Solo puede haber un `pick` a la vez por fan-out. Mientras sigue una publicación, aunque su petición ya terminara, elegir otro intento o descartar responde `conflict`; repite el mismo `pick` para registrar el PR.

#### Descartar (`discard`)

La vista previa lista el worktree y la rama de cada intento, y avisa si el worktree ya falta, tiene cambios sin commit o tiene commits sin fusionar. Al confirmar se borra exactamente eso, también el trabajo sin commit. Sin números, descarta todos salvo el ganador. La rama del ganador no se borra nunca, porque respalda el PR. Un fan-out elegido sigue como `picked` aunque descartes todos sus intentos. Los hilos quedan en el historial. No se puede descartar con intentos en marcha. La confirmación funciona como en `pick`.

#### Límites y errores

Un panel de agente no puede usar fan-outs, y un cliente remoto tampoco. La TUI se refresca cada 2 s.

| Código | Qué hacer |
|---|---|
| `fanout_attempts` | Usa entre 2 y 8 intentos |
| `fanout_base_dirty`, `fanout_base_unborn`, `fanout_base_detached` | Limpia la base, haz un primer commit o cambia a una rama |
| `unknown_vendor`, `not_structured` | El vendor no existe, está desactivado o no tiene adaptador ACP |
| `worktree_failed` | Git no pudo crear el worktree de ese intento; los demás siguen |
| `conflict` | Hay intentos en marcha u otra operación, o algo cambió: revisa de nuevo la vista previa |
| `publish_failed` y los códigos de `poimen pr` | No se publicó; el mensaje dice por qué |
| `forbidden`, `unsupported_capability` | Ejecútalo como operador, desde una terminal fuera de Poimen |
| `not_found` | No existe ese fan-out o intento |
| `not_a_repository` | La carpeta de la base no está en un repositorio Git |
| `worktree_missing` | El worktree del intento ya no existe; ese intento falla y no se puede elegir |
| `git_failed` | Git falló al hacer commit o al borrar un worktree o una rama; el mensaje trae su salida |

---

## 8. Gestión de memoria (`lowmem`), cgroup v2 y benchmarks (`poimen-bench`)

### Atribución y limpieza de procesos
- Si el host ofrece **cgroup v2 delegado por usuario**, cada holder crea un sub-cgroup leaf propio, usa `cgroup.kill` en `poimen stop` (eliminando incluso procesos que llamaron a `setsid`) y borra el sub-cgroup al terminar.
- Si no hay delegación cgroup v2 (o si exportas `POIMEN_DISABLE_CGROUP_SCOPE=1`), el holder hace fallback honesto al árbol de procesos y reporta explícitamente `process_group_limited`.
- En **macOS** no hay cgroups, así que siempre se usa el árbol de procesos (`process_group_limited`). Un proceso que deja su sesión y también a su padre puede escapar al cierre. Un programa de root, como `sudo`, cuenta en la memoria, pero solo root puede terminarlo.
- **`detach` nunca mata procesos**; solo `poimen stop` (o `Ctrl-b x`) limpia el árbol atribuible de esa sesión sin tocar sesiones hermanas.

### Políticas avanzadas (`poimen-lowmem`) y benchmarks (`poimen-bench`)
- `poimEngine/poimen` expone el trait público `ResourceGovernor` en `crates/sdk` con un `CommunityGovernor` básico por defecto.
- `poimEngine/poimen-lowmem` (repo privado) implementa `LowmemGovernor` (admisión por presupuesto de RAM con cola `queued: resource_capacity`, reserva del 15% para `Lead`, reclamación escalonada spill→compact→evict sin tocar `Lead` ni trabajo sin guardar) y `ScrollbackSpillStore` (`0700`/`0600` con checksum FNV-1a). Nunca cuenta `SIGSTOP`/freeze como ahorro de RAM.
- Para correr la suite reproducible de benchmarks (runtime real + comparativa `community` vs `poimen-lowmem`):
```bash
cd /home/apolo/poimEngine/poimen-bench
CARGO_NET_GIT_FETCH_WITH_CLI=true ~/.cargo/bin/cargo +1.96.1 run --release -- all \
  --poimen-bin /home/apolo/poimEngine/poimen/target/release/poimen \
  --sessions 6 --lines 1500 --probes 15
```

Con la versión que integra la cola de LowMem, el equipo elige entre las solicitudes que caben en memoria. Atiende primero a `Lead`, después a `Active`, `Worker` e `Idle`. En caso de empate, pasa la más antigua. Cada minuto de espera mejora una clase hasta `Active`. El cálculo de memoria usa siempre el rol original y mantiene el 15 % reservado para `Lead`.

Si vence el plazo de 750 ms, `resource_capacity` indica la demanda estimada en bytes (`demand_bytes`) y la antigüedad en milisegundos (`age_ms`). Para conservar la antigüedad, repite la solicitud con el mismo `request_id`, argumentos, rol y demanda antes de que pasen dos minutos. El daemon recuerda hasta 4096 reintentos mientras sigue en marcha. Cada intento vuelve a comprobarse. Las solicitudes anónimas empiezan de cero. La edición comunitaria sigue atendiendo por orden de llegada.

---

## 9. Solución de problemas frecuentes

### Error `unknown variant 'screen'` al abrir `poimen tui`
- **Causa:** había un `poimen daemon` o `poimen holder` de una compilación antigua todavía vivo en `/run/user/1000/poimen` (porque Poimen mantiene vivas las sesiones entre reinicios).
- **Solución:**
  1. Sal de la TUI con `Ctrl-b d`.
  2. Lista procesos vivos (`ps -ef | grep poimen`), detén la sesión vieja con `poimen stop s1` y mata el PID del daemon antiguo, luego abre de nuevo `poimen tui`.
  3. Alternativa sin tocar tus sesiones viejas: usa `poimen --runtime-dir /tmp/poimen-nuevo tui`.

### Error de permisos al cargar `config.toml` o `init.lua`
- Poimen rechaza configuraciones legibles o escribibles por grupo u otros. Asegura permisos estrictos:
```bash
chmod 700 ~/.config/poimen
chmod 600 ~/.config/poimen/config.toml ~/.config/poimen/init.lua 2>/dev/null || true
```

### El historial restaurado tiene otro ancho
- Si cambiaste el tamaño de la terminal mientras su historial estaba en disco, al volver se restaura sin reflujo: las líneas más anchas se recortan y las más estrechas se rellenan. No se pierde la sesión.

### Prompts rotos o sin colores dentro del pane
- `Pty::spawn` inyecta `TERM=xterm-256color` (si falta o venía `TERM=dumb`) y `COLORTERM=truecolor`. Si tu terminal externo no soporta TrueColor ni Unicode, lanza `poimen tui --ascii` o configura `theme.preset = "ansi"` y `tui.border_style = "ascii"`.

---

## 10. Historial de actualizaciones del manual (por issue/PR)

| Fecha | Issues / PRs | Cambios reflejados en este manual |
|---|---|---|
| 2026-12-29 | Issue #474 (cuenta de cada agente lanzado) | `poimen spawn --account`, `poimen account default ALIAS --workspace W` y `:spawn` en la TUI con preferencia del workspace y predeterminada del proveedor. |
| 2026-12-29 | Issue #474 (cuenta de cada hilo) | `poimen thread create --account`, cuenta efectiva en `thread mode`, `thread show` y la cabecera de `:chat`; el hilo conserva su cuenta al reabrirlo, bifurcarlo o reiniciar el daemon. |
| 2026-12-29 | Issue #473 (varias cuentas por proveedor) | Nuevo `poimen account add\|list\|check\|default\|rename\|unlink\|login`: registra cuentas de Claude y Codex con perfiles separados y comprueba su sesión sin guardar credenciales. Ver [Varias cuentas por proveedor](#varias-cuentas-por-proveedor-poimen-account-473). |
| 2026-12-26 | Issue #329 (Claude y Codex comprobados) | Los adaptadores reales de Claude y Codex completan turnos con herramientas, permisos, interrupción y reinicio del daemon. `hilos.md` dice cómo instalarlos, qué cuenta necesita cada uno, cuánta memoria ocupan y qué hace de verdad cada modo. |
| 2026-12-26 | Issue #329 (comprobaciones al empezar) | Si el agente ACP no está instalado, es demasiado antiguo o no tiene cuenta, Poimen lo dice antes del primer turno y explica qué hacer. Funcionan los adaptadores reales de Claude y Codex, y aceptar un plan de Claude ya no corta el turno. Ver [Preparar un proveedor](hilos.md#preparar-un-proveedor). |
| 2026-12-25 | Issue #327 (modos de permiso, comandos y `:chat`) | `poimen thread create --role --mode` y `poimen thread mode`. En `:chat`, `M` muestra y cambia el modo, y la cabecera dice cuál se aplica. |
| 2026-12-25 | Issue #327 (modos de permiso, base) | Nuevas claves `acp_modes` en `[vendors.<nombre>]` y `permission_ceiling` en `[threads]`: limitan lo que un agente ACP puede hacer sin preguntar. Sin ellas todo sigue igual. Ver [Modos de permiso](hilos.md#modos-de-permiso). |
| 2026-12-25 | Issue #330 (cola y formularios en `:chat`) | La vista también gestiona la cola (`Q`), corrige un turno en curso (`Ctrl+T`) y responde a las preguntas del agente con un formulario. |
| 2026-12-25 | Issue #330 (vista `:chat`) | La TUI muestra las conversaciones con agentes ACP: `C` en `NAV` o `:chat`. Se leen mensajes y herramientas, se escribe en varias líneas, se responde a los permisos y se detiene el turno, solo con el teclado. |
| 2026-12-25 | Issue #330 (comandos `poimen thread`) | Conversar con un agente ACP desde la terminal: crear, listar, enviar, seguir, detener, corregir, gestionar la cola y responder permisos y preguntas, siempre en JSON. Guía nueva: `hilos.md`. |
| 2026-12-25 | Issue #328 (reiniciar sin perder el turno) | Los agentes ACP y sus turnos continúan al reiniciar el daemon, también a mitad de una herramienta. Antes el turno fallaba y el agente se detenía. Si se pierde el agente, una respuesta que quizá no le llegó queda como `unconfirmed` y no se reenvía. La cola sigue en pausa hasta que la reanudes. |
| 2026-12-25 | Issue #326 (permisos de los agentes) | Un agente ACP que pide permiso ya no recibe un rechazo automático: espera a que respondas desde el SDK con una de sus opciones o la rechaces. Solo llega la primera respuesta y se guarda quién decidió y cuándo. Interrumpir el turno o cerrar el agente cancela lo que estaba pendiente. Si el daemon se reinicia mientras el agente espera, la petición y el agente siguen ahí. También puede hacer preguntas con un formulario. Los comandos y la pantalla llegan después. |
| 2026-12-24 | Issue #325 (enviar, encolar e interrumpir) | Un cliente del SDK ya puede conversar con un agente ACP: enviar mensajes, dejarlos en cola, editarlos o quitarlos, corregir un turno en curso si el agente lo admite, interrumpirlo y cerrar el agente. La cola sobrevive al reinicio del daemon y queda en pausa tras una interrupción, un fallo o un reinicio. Cerrar un agente le hace olvidar la conversación, aunque el texto siga guardado. Los comandos y la pantalla llegan después. |
| 2026-12-24 | Issue #324 (agentes por ACP, base) | Nueva clave `acp_mode` en `[vendors.<nombre>]`, para agentes que hablan ACP. El daemon ya puede arrancarlos y guardar su conversación, pero todavía no hay comandos ni pantalla para usarlos. |
| 2026-12-24 | Issue #323 (conversaciones, base) | Nueva clave `[threads] quota_mib`: espacio máximo para las conversaciones con agentes (256 MiB). El daemon ya puede guardarlas y borrarlas, pero todavía no hay comandos ni pantalla para usarlas. |
| 2026-12-23 | Issue #344 (pull requests, segunda parte) | Nuevo `poimen pr create`: enseña qué se va a publicar, pide confirmación, sube la rama y crea el pull request en GitHub. Un agente puede proponerlo, pero no publicarlo. |
| 2026-12-23 | Issue #344 (pull requests, primera parte) | Nuevo `poimen pr show`, `propose` y `link`: revisar qué publicaría un pull request, sugerir su texto y vincular issues o pull requests a la rama. |
| 2026-12-19 | Issue #132 (Skill global `poimen-comms`, paridad funcional 100% y suite E2E real) | Nueva skill built-in global **`poimen-comms`** (17 skills built-in) entregada por defecto a todo agente con el protocolo completo de autoidentificación (`POIMEN_*`), descubrimiento de compañeros (`poimen agent whoami`, `agent/workspace/tab/pane/machine list`), bus durable por nombre/`@nombre` o pane y `waits`; autodetección de daemon vía `$POIMEN_SOCKET`; CLI `poimen pattern run` + broadcast automático de equipo al bus; paridad total en TUI (worktrees reales en `:spawn`, RAM real en todas las filas de `Tasks`, atajo `c` en `Git Changes`, `Ctrl+\` `0x1c` en terminales estándar y Kitty) y suite `full_e2e` contra el binario real. |
| 2026-12-19 | Issue #128 (T3: selector TUI `Remote Machines` WireGuard + `Patterns` multi-rol) | Secciones TOML/Lua `[machines.<name>]` (solo ámbito usuario e IPs privadas WireGuard/VPN, rechazando IPs públicas) y `[patterns.<name>]` (3 patrones built-in `feature-flow`/`bugfix-fast`/`audit-hardening`), CLI `poimen machine list` / `poimen pattern list|show`, modal TUI **Hosts (`M`, `Space m`, `:hosts`)** con `[online]`/`[offline]` y `[Attach]` remoto, y modal **Patterns (`P`, `Space p`, `:pattern run`)** con árbol ASCII (`11 §8` / `12` / `09`). |
| 2026-12-19 | Issue #127 (T2: modales TUI `Changes / Diff` por worktree y `Tasks / lowmem`) | Nuevo módulo `git_changes` + modal **Git Changes / Diff** (`G`, `Space g d`, `:diff`, `:commit <msg>`) agrupado por repositorio → worktree (`06.1`: `!` conflictos, `U` untracked, `detached HEAD`, binarios, diff ANSI unificado, stage `s` / unstage `u`) y modal **Tasks / `lowmem`** (`T`, `Space l`, `:tasks`, tabla `htop`/`k9s` con PID/RAM/estado/`[RO]`/`[Focus]`/`[Stop]`, `06.7`). |
| 2026-12-19 | Issue #126 (T1: techos de permisos en roles, `auditor`/`researcher`, export/import y candado `[RO]` TUI) | Campos `permission_ceiling` (`deny`/`ask`/`edit`/`full`) y `read_only_default` (bloqueando elevación desde `.poimen/config.toml` de proyecto, contrato `11 §7`), 8 roles built-in (+`auditor` y `researcher`), `poimen role export|import` y candado de observación `[RO]`/`[RW]` en panes TUI (`Ctrl-b l`, `Space a l`, `:ro`, `:intervene`, clic en `[RO]`/`[RW]`). |
| 2026-12-19 | Issue #122 (Comandos LazyVim, modal clickeable Roles/Skills y alineación contratos `poimen-context`) | Comandos `:` (`:spawn <rol>`, `:role list/new/add-skill`, `:skill list/new/add/global` con apertura en `$EDITOR`, `:send-sigquit`), acordes `<Space> r/s`, modales clickeables y de teclado **Roles (`R`)**, **Skills (`S`)** y **Ayuda K9s/Vim (`?`)**, escape hatch universal `Ctrl+\` del contrato `10 §3.5` y panel `Agents` enriquecido con identidad neutral `@nombre [rol·vendor]`. |
| 2026-12-19 | Issue #121 (`poimen spawn <role> [task]`) | Comando `poimen spawn <ROLE> [TASK...]` con resolución automática de vendor (`fallback` + `must_differ_from`), creación automática de `git worktree` aislado cuando `role.worktree = true`, materialización de skills en directorio privado `0700`/`0600` (`POIMEN_ROLE`, `POIMEN_VENDOR`, `POIMEN_SKILLS_DIR`, `POIMEN_WORKTREE`) y persistencia de `role`/`model`/`worktree_path` en `state.db` y `poimen agent list`. |
| 2026-12-19 | Issue #120 (Vendors, Roles y Skills core + CLI JSON) | 3 vendors integrados (`claude`/`codex`/`gemini`), 6 roles (`brain`/`coder`/`reviewer`/`tester`/`docs`/`architect` con `fallback`, `must_differ_from`, `worktree` y `resource_role` conectado a `lowmem`), 16 skills integrados en catálogo de 3 niveles (`project > user > built-in`), autodetección de lenguaje, validación en `poimen config check` y comandos CLI `poimen vendor|role|skill`. |
| 2026-12-19 | Issue #118 (Botón `×` clickeable en tabs y panes) | Botón de cierre clickeable **`×`** (`x` en `--ascii`) en cada tab de la barra superior (`HitAction::CloseTab`) y **`[×]`** en la esquina superior derecha de cada pane (`HitAction::ClosePane`), deteniendo limpiamente solo las sesiones del tab/pane cerrado y reenfocando el siguiente tab/pane vivo. |
| 2026-12-19 | Issue #116 (Workspaces, Tabs, Neo-tree y LazyVim) | API `CreateWorkspace`/`CreateTab` (`poimen workspace new`, `poimen tab new`), barra superior de Tabs independiente por workspace con layouts por tab, sidebar dividido en explorador Neo-tree (`Workspaces`) + panel en vivo `Agents` estilo Herdr (`working`/`blocked`/`idle`/`done`, badge `!N`), acordes `<Space>` estilo LazyVim, teclas Neo-tree (`j/k/h/l/a/v/s/W/t/H/L/1..9//`) y paleta de comandos `:` (`:ws new`, `:tabnew`, `:agent <name>`, `:vs`, `:sp`, `:nb`, `:zoom`, `:reload`, `:q`). |
| 2026-12-19 | Issue #114 (TUI clickeable) | Soporte de ratón clickeable en `poimen tui`: selección/rueda en sidebar, foco por clic en panes divididos, barra superior (`PTY`/`NAV`, zoom) y barra inferior de botones (`[+New]`, `[|Split]`, `[-Split]`, `[Pane]`, `[Zoom]`, `[Side]`, `[Reload]`, `[Detach]`), reenvío SGR/X10 a apps internas con reporte de ratón y opción `tui.mouse` en TOML/Lua. |
| 2026-12-19 | Base completa hasta `b012d8f` (PR #82–#112; `poimen-lowmem` PR #1; `poimen-bench` PR #1) | Primera edición integral del manual vivo: TUI multi-pane + `mem:`, configuración TOML+Lua y `config check`/`explain`, CLI de sesiones, topología `POIMEN_*`, CLI JSON `workspace`/`tab`/`pane`/`agent`, bus durable y `waits`, `lowmem`/cgroup v2/`poimen-bench` y solución de problemas. |
| 2026-12-22 | Issues #212 y #213 | `:rename` y `poimen workspace\|tab\|pane rename` con nombres persistentes (`SetLabel`/`ListLabels`), y marcas ASCII de agente o proceso en cada terminal. |
| 2026-12-23 | Issue #295 (PR #301) | El historial guardado en disco bajo presión de memoria se restaura aunque la terminal haya cambiado de ancho: se rellena o se recorta cada línea sin reflujo, y un carácter ancho cortado se descarta. |
| 2026-12-23 | Issue #331 (lectura de Git en el daemon) | La lista y el diff de Git Changes los lee el daemon, con límite de tiempo y sin seguir enlaces. Las teclas y la pantalla no cambian. `s`, `u` y `:commit` siguen ejecutándose desde la TUI. |
| 2026-12-23 | Issue #331 (escritura de Git en el daemon) | `s`, `u` y `:commit` los ejecuta el daemon. Si el índice cambió fuera de la vista, no se toca nada y la lista se actualiza. `:commit` ya no bloquea la pantalla mientras corren los hooks. |
| 2026-12-23 | Issue #332 (guardado de archivos en el daemon) | El SDK puede reemplazar un archivo si no cambió desde que se leyó. Si cambió, responde `conflict` y no lo toca. |
| 2026-12-23 | Issue #332 (lectura de archivos en el daemon) | El SDK puede listar carpetas, buscar por nombre y leer archivos de un proyecto. No cambia ninguna tecla ni comando. |
| 2026-12-23 | Issue #302 (PR #303) | Si `poimen spawn`, `:spawn`, un patrón o MCP fallan antes de arrancar, se retiran el worktree y la rama recién creados, salvo que contengan trabajo (Git se niega y quedan conservados, con aviso). La pestaña vacía no se cierra sola. |
| 2026-12-23 | Issue #238 (PR #309) | Nuevo crate interno `poimen-net` (puente asíncrono aislado para el transporte entre equipos). Sin efecto para el usuario: la característica `net` del daemon está apagada por defecto y no hay red ni tokio en el binario habitual. |
| 2026-12-23 | Issue #238 (arranque desde la configuración) | Sección `[mesh]` (apagada por defecto, solo ámbito de usuario), `poimen mesh id` y arranque opcional del enlace entre equipos con iroh en binarios compilados con `--features iroh`. |
| 2026-12-23 | Issue #157 (acceso de pares) | `poimen mesh grant`, `mesh grants` y `mesh revoke`: qué puede observar cada equipo remoto, por workspace y tipo de recurso, con efecto en su siguiente lectura. Solo el operador, nunca un agente. Conceder admite al equipo en vivo; retirar la última concesión cierra su conexión. |
| 2026-12-23 | Issue #241 (red de equipos) | `poimen mesh create`, `invite`, `join`, `remove` y `members`: una red con una autoridad, invitaciones de un solo uso ligadas a un equipo y una lista firmada con época que los equipos se pasan entre sí. |
| 2026-12-23 | Issue #158 (flota y señal) | `poimen mesh fleet [--json]`: presencia de los otros equipos de la red (`online`, `unknown` a los 75 s, `offline` a los 300 s), ruta (`direct` o `relay`), latencia, edad de la última señal y carga (sesiones y memoria), con una señal de vida cada 15 s que no lleva contenido. |
| 2026-12-23 | Issue #158 (Hosts de la TUI) | El modal Hosts (`M`, `Space m`, `:hosts`) muestra debajo de las máquinas WireGuard una sección NETWORK, de solo lectura, con los demás equipos de la red: huella, estado, ruta (`direct`/`relay`), latencia, edad de la señal, sesiones y memoria libre, con las mismas cifras que `poimen mesh fleet`. |
| 2026-12-23 | Red fácil (paso 3) | `poimen mesh pair`, `pending`, `approve` y `deny`: se empareja un equipo nuevo sin conocer su id; la invitación abierta no entra sola, una persona compara un código de seis cifras y aprueba. |
| 2026-12-23 | Red fácil (plan) | `poimen mesh enable [--relay URL]...` y `disable` escriben `[mesh]` en tu configuración, `mesh relay` genera la configuración de un relay propio con la lista de equipos permitidos y `mesh doctor` explica en orden por qué dos equipos no conectan. |
| 2026-12-23 | Issue #240 (relay) | Política de relay: sin relay por defecto, aviso si se usa el público de n0, guía `relay.md` para montar uno propio con lista de equipos, y anuncio de ruta entre miembros para encontrar a un equipo que cambia de relay. |

## Consultar la política de recursos

Con un daemon de la misma revisión en ejecución, abre otra terminal con el mismo `POIMEN_RUNTIME_DIR`. Usa `poimen policy` para identificar la política compilada en el cliente (`compiled`) y la que usa el daemon (`active`).

```bash
poimen policy
poimen policy 64 1024
poimen policy 2048 1024
```

Los dos números representan la estimación de RAM de un worker y el presupuesto, en MiB. Si los omites se utilizan 64 y 1024. El daemon evalúa una máquina vacía simulada con esa memoria total y disponible. `probe.decision` puede ser `allow`, `queue` o `deny`. El ejemplo de 64 MiB devuelve `allow` y el de 2048 MiB devuelve `queue` en la edición comunitaria.

La consulta deja intactas las sesiones y las reservas. Si las políticas difieren, comprueba la ruta del ejecutable y el runtime al que apunta el cliente. Un daemon anterior a esta extensión puede rechazar la consulta. La CLI devuelve 1 al fallar la conexión o la consulta y 2 ante argumentos inválidos.

### Presupuesto para abrir terminales

La CLI, la TUI y los agentes piden cada nueva sesión al daemon local. En Linux el daemon calcula un presupuesto del 70 % de la RAM total o del límite de cgroup v2 más bajo, el que sea menor. En macOS es el 70 % de la RAM total, y como memoria disponible cuenta la libre, la de archivos y la descartable. Puedes reducirlo al iniciar el daemon, por ejemplo con `POIMEN_MEMORY_BUDGET_MIB=2048 poimen daemon`. Un valor inválido o cero pausa los nuevos arranques y mantiene disponibles las sesiones en curso.

El daemon busca la ruta del proceso en `/proc/self/cgroup` y el montaje de cgroup v2 en `/proc/self/mountinfo`. Comprueba los límites de los directorios visibles hasta la raíz del montaje. Si falta una medición fiable, por ejemplo cuando la memoria depende de cgroup v1, la política comunitaria permite una primera terminal si no hay sesiones ni reservas pendientes y se cumplen todos los límites conocidos. Hasta recuperar los datos o cerrar esa terminal, los arranques adicionales esperan. Las políticas externas deben habilitar este comportamiento. La recuperación automática de memoria exige datos completos.

Poimen reserva un 15 % para coordinación. Estima 256 MiB para Lead, 128 para Active y Worker y 64 para Idle. Tras el arranque previsto deben quedar disponibles 128 MiB para Lead y 256 MiB para las demás clases. La reserva cuenta solo en la parte que el proceso aún no ha consumido. Este cálculo decide cuándo arrancar, sin imponer un tope de memoria a procesos que ya están en ejecución.

Si recibes `queued: resource_capacity`, el daemon ya ha reintentado brevemente y la solicitud terminó sin crear otra terminal. Cierra una sesión que ya no uses o libera memoria y vuelve a intentarlo. El daemon no conserva el comando para ejecutarlo más tarde. `resource_denied` indica una negativa explícita de la política.

### Ver la memoria en uso y reservada

`poimen resources` muestra las cifras con las que el daemon decide si cabe otra terminal. Solo consulta: no reserva memoria ni retrasa los arranques.

```text
limit      cgroup_v2
total      512 MiB
available  499 MiB, 379 MiB after reservations
budget     358 MiB, 189 MiB left
poimen     41 MiB

SESSION  STATE     ROLE          USED SOURCE     RESERVED   PENDING     AGE
s1       running   active       7 MiB rss         128 MiB   120 MiB    6 ms
```

- `limit`: `machine` si manda la RAM del equipo y `cgroup_v2` si manda un límite menor, como el de un contenedor.
- `available`: memoria libre y la que queda tras descontar lo reservado que aún no se usa.
- `budget`: presupuesto de Poimen y lo que queda. Lead puede usarlo entero y las demás clases dejan libre un 15 %.
- `poimen`: lo que ocupan el daemon, los plugins y los holders.
- `PENDING`: parte de la reserva aún sin usar. Cada sesión cuenta por su uso o por su reserva, lo que sea mayor.
- `AGE`: antigüedad de la lectura.

En el ejemplo, otra terminal necesita 128 MiB más 256 libres, 384 en total. Quedan 379, así que espera con `host headroom`.

Lo que no se puede medir aparece como `unknown`, con el motivo. Mientras falte una sesión, tampoco se da por libre ninguna cantidad. `--json` da un único objeto con las cifras en bytes y `null` en lo desconocido.

La precisión depende de la fuente. `cgroup_v2` (Linux) es la cuenta del sistema e incluye la caché de archivos de la sesión. `rss` suma la memoria de cada proceso y puede contar dos veces la que comparten; en macOS es la única fuente. El comando se rechaza desde el panel de un agente porque muestra las sesiones de todos los workspaces. Un daemon anterior no lo conoce: reinícialo con esta versión.

### Diagnosticar una espera de memoria

Para observar las decisiones de una instancia nueva, inicia `POIMEN_ADMISSION_LOG=1 poimen daemon`. Desde otra terminal abre sesiones en esa misma instancia. El daemon escribe un objeto JSON en su salida de error por cada intento que entra en admisión. La opción queda desactivada por defecto. El registro omite órdenes, argumentos y claves de solicitud.

| Campo | Interpretación |
| --- | --- |
| `outcome` | `reserved` reserva memoria antes de arrancar. `queued` indica que la llamada agotó la espera o la cola. También puede aparecer `cancelled`, `denied` o `failed`. |
| `reason` | `budget` indica que se superaría el presupuesto. `host headroom` significa que faltaría margen en el sistema. `unmeasured first terminal` identifica una primera reserva con medición parcial. Ante `holder unavailable` comprueba la sesión con `poimen inspect s1` usando su ID. |
| `wait_ms` | Tiempo en la fase de admisión, incluidas las comprobaciones y la espera en cola. |
| `sample_age_ms` | Antigüedad de la observación más antigua al evaluar la última decisión. Es `null` si no hubo una lectura válida. |
| `reused` | Número de lecturas de sesiones reutilizadas en la última evaluación. |

Poimen consulta hasta cuatro terminales a la vez. Puede reutilizar una medición durante menos de 100 ms si la identidad del proceso sigue coincidiendo. Cuando quedan menos de 64 MiB de margen adicional sobre los límites de memoria, vuelve a medir. Si falta información, conserva las sesiones existentes y espera antes de abrir otra.

[Acceso local, propietarios y enlaces simbólicos](acceso-local.md)

### Alcance de las skills

Cada `SKILL.md` admite hasta 64 KiB de texto UTF-8, incluidos los metadatos. Usa archivos y directorios reales. El proyecto puede aportar guías por rol y desactivar guías adicionales. Las guías globales se definen en la configuración de usuario o vienen integradas. Si un proyecto contiene `.poimen/skills/_global`, revisa las guías y pásalas a la configuración personal o asígnalas a roles concretos. Comprueba el catálogo con `poimen config check` y `poimen skill explain NOMBRE`.

### Historial bajo presión de memoria

Con la política de recuperación activa, el daemon comprueba el consumo cada dos segundos. Selecciona una sola terminal sin clientes conectados, con al menos 30 segundos sin actividad y 256 KiB de historial. Al alcanzar un 75 % del presupuesto puede conservar solo las últimas líneas que caben en 64 KiB. Al alcanzar el 85 % prefiere guardar en disco el historial de Worker o Idle. La pantalla visible y la salida reciente siguen en la terminal. La recuperación automática nunca termina una sesión.

Usa `poimen inspect s1` para distinguir los resultados.

| Campo | Qué representa |
| --- | --- |
| `history_lines` y `history_grid_bytes` | Líneas antiguas en memoria y tamaño estimado de sus celdas. |
| `history_saved_lines` y `history_disk_bytes` | Líneas guardadas y bytes del contenido en disco. |
| `history_trimmed_lines` | Líneas antiguas eliminadas al compactar. El recorte es permanente. |
| `history_rss_reclaimed_bytes` | Disminución observada en la memoria residente del proceso de terminal durante la última acción. Puede valer cero o `unknown`. |
| `history_error` | Motivo por el que quedó pendiente una operación. |

Al volver al panel en la TUI o usar `poimen attach s1` se intenta recuperar el historial. Si falla, la sesión sigue abierta. Conserva el archivo `s1.spill` en la carpeta privada `history` de la instancia. Comprueba el espacio disponible, los permisos y el error antes de reconectar. Una copia dañada exige recuperar los datos originales. No cierres la sesión si quieres recuperar su historial. Mientras quede un error de recuperación, las aperturas nuevas pueden devolver `resource_capacity`.

La política comunitaria mantiene la admisión de memoria. El guardado automático requiere una distribución con la política de recuperación habilitada. Tras reiniciar el daemon, las sesiones adoptadas pueden restaurar una copia existente y quedan fuera de nuevos recortes mientras se desconozca su rol original.

### Configurar validaciones finitas

Usa la sección `[validation]` en el archivo de usuario que indica `poimen config path`. Configura los límites de trabajos finitos como una compilación o una prueba. Las sesiones interactivas y los servicios usan su propio límite `session.max_concurrent`.

```toml
schema_version = 1

[validation]
mode = "explicit"
workers = 2
max_concurrent = 4
```

El ejemplo permite hasta cuatro trabajos simultáneos con dos trabajadores solicitados por trabajo. Ambos números deben ser enteros de 1 a 65535. Si eliges `mode = "strict"`, omite ambos números. Es el valor predeterminado y permite un trabajo con un trabajador. Con `mode = "adaptive"` también debes omitirlos. La política selecciona los límites, con respaldo estricto en la edición comunitaria.

Para decidir el paralelismo adaptativo, Poimen toma el mínimo de la memoria disponible del equipo, el margen de cada cgroup limitado (`memory.max` menos `memory.current`, con mínimo cero) y el presupuesto. La memoria que usan otras aplicaciones ya reduce la disponibilidad del equipo. No vuelve a descontarse del presupuesto. Ejemplos sobre un equipo de 16 GiB con presupuesto de 2048 MiB.

| RAM disponible | Margen de cgroup | Margen para la política |
| --- | --- | --- |
| 4096 MiB | Sin límite | 2048 MiB |
| 256 MiB | Sin límite | 256 MiB |
| 4096 MiB | 384 MiB | 384 MiB |
| Desconocida | Sin límite | Desconocido, perfil estricto |

El margen decide la concurrencia de las validaciones. Con un margen desconocido el perfil estricto permite seguir ejecutando un trabajo con un trabajador.

También puedes usar `poimen.setup({validation = {mode = "adaptive"}})` en el `init.lua` de usuario. Para pasar de valores explícitos a adaptativos elimina la configuración explícita de ambas fuentes. Los proyectos no pueden cambiar estos límites compartidos.

Comprueba la configuración con `poimen config check` y consulta `poimen config explain validation`. También puedes consultar `validation.mode`, `validation.workers` y `validation.max_concurrent`.

### Ejecutar validaciones con un límite compartido

Desde la raíz de un proyecto Rust, lanza una orden finita con `poimen validate`. No necesitas abrir la TUI ni arrancar el daemon.

```sh
poimen validate --input Cargo.toml --input Cargo.lock -- cargo check --locked
poimen validate --input Cargo.toml --workers 2 --max-concurrent 2 -- cargo test
poimen validate --input Cargo.toml --exclusive --timeout-ms 30000 -- cargo fmt --check
```

Los lanzadores del mismo usuario con el mismo `XDG_RUNTIME_DIR` comparten la cola, aunque trabajen en carpetas distintas. Usa el directorio absoluto privado de tu sesión de Linux, de tu propiedad y con permisos `0700`. En macOS no hace falta definirlo. Si aparece `unsafe_runtime`, comprueba los permisos y enlaces del directorio y de `poimen-validation-v1`. Evita borrar archivos de bloqueo mientras haya trabajos activos.

- Por defecto se usa la configuración de usuario. Para una sola orden, elige `--strict`, `--adaptive` o el par `--workers N --max-concurrent N`. Se respeta el menor límite entre el trabajo candidato y los trabajos activos. Con `--exclusive` esperas a que terminen los demás y reservas toda la capacidad hasta salir.
- `--input` se puede repetir. Indica archivos regulares existentes. Si alguno cambia de identidad o metadatos durante la espera, recibirás `input_changed` y la orden no arrancará. Revisa los cambios antes de volver a lanzarla. La comprobación acaba justo antes de iniciar la orden.
- `--timeout-ms` incluye la cola y la ejecución. El plazo predeterminado es de diez minutos. Pulsa `Ctrl+C` para cancelar. El supervisor del mismo binario limpia los procesos atribuibles antes de devolver el permiso. Con `process_group_limited` un descendiente que se desvincule puede escapar de la limpieza.
- El programa recibe `POIMEN_VALIDATION_WORKERS`, `CARGO_BUILD_JOBS` y `RUST_TEST_THREADS`. El número de trabajadores es una indicación para herramientas compatibles. Las órdenes ejecutadas fuera de `poimen validate` no participan en la cola.

La salida estándar contiene un informe JSON. `queue_ms` mide la espera, `workers` informa del límite solicitado, `outcome` resume el resultado y `exit_code` conserva el código de la orden si lo hay. Por ejemplo, `failed` con `exit_code` igual a `17` significa que la orden terminó con ese código. Poimen devuelve un estado distinto de cero si falla la validación. La orden se ejecuta sin entrada interactiva y su salida se descarta. Si necesitas un diagnóstico, configura la herramienta para escribir en un archivo privado.
| 2026-12-23 | Red en un proceso aparte | La red (iroh, relays, pertenencia, emparejamiento) vive en `poimen-net`, un programa aparte que arranca el daemon solo si activas `[mesh]`. `poimen` ya no incluye código de red: memoria apagada igual que antes (6 sesiones + cliente, objetivo 118,66 MiB: cumple). `poimen mesh id`, el código de emparejamiento y `mesh doctor` usan ese programa; sin él lo dicen claro. |
| 2026-12-23 | Red fácil, paso 6 (Hosts de la TUI) | En el modal Hosts, una sección "WAITING TO JOIN" lista las máquinas que piden unirse, con el código para comparar con la otra pantalla (`poimen mesh pending`). `a` y luego `y` aprueban la primera (pide confirmación; `n` cancela) y `d` la deniega. Solo se actúa sobre la primera de la lista, así que el código en pantalla es el código aprobado. Retirar un equipo sigue siendo `poimen mesh remove`. |
| 2026-12-23 | Terminales de otras máquinas, permiso (PR siguiente al #363) | `poimen mesh terminals PAR WORKSPACE observe\|write\|off` da o quita a un par el permiso sobre los terminales de un workspace, aparte de lo que lee: `observe` solo ve, `write` ve y escribe. `mesh grants` añade `terminals:observe\|write\|-` y un `-` donde no lee nada. `mesh revoke` quita los dos permisos. Un agente no puede darlo. Aún no hay forma de abrir un terminal remoto: este paso solo guarda el permiso. |
| 2026-12-23 | Issue #175 (P41, formato de plugins) | Se define `plugins/<id>/plugin.toml` y `[plugins.<id>] enabled` en el `config.toml` de usuario, y Poimen valida ambos. Un proyecto o `init.lua` no pueden activarlos. Los plugins aún no se ejecutan: faltan el proceso aislado (#176), los eventos (#177) y la aprobación con sus comandos (#178). |
| 2026-12-23 | Issue #176 (P42, proceso aislado de plugins) | Cada plugin se ejecutará en su propio proceso (`poimen plugin-host`), con Lua sin acceso a archivos, red ni comandos y con límites de memoria y tiempo. Si falla, se detiene solo ese plugin y se conserva la causa. Sin efecto todavía para el usuario: el daemon no arranca plugins hasta #177 y #178. |
| 2026-12-24 | Terminal de otro equipo (PR de `mesh terminal`) | `poimen mesh terminal ID SESIÓN [--write]` abre un terminal de otro equipo de tu red: sin `--write` solo mira, con `--write` escribe si ese equipo te lo permitió (`mesh terminals`). Ctrl-] sale y el terminal sigue. Si el otro equipo te quita el permiso, el comando termina y dice qué te quitó. Quitar el permiso a un miembro de la red ya no lo desconecta de la red. |
| 2026-12-24 | Terminal de otro equipo en la TUI | `:remote ID SESIÓN [write]` abre en la TUI un terminal de otro equipo de tu red, en un modal: `ID` es el principio del id del otro equipo (mínimo 4 caracteres, el modal Hosts los lista). Sin `write` solo mira; con `write` las teclas van a ese terminal. Ctrl-\\ sale (el terminal sigue en su equipo). Si el otro equipo lo termina o te quita el permiso, la pantalla se queda y una nota dice por qué. |
| 2026-12-24 | Issue #177 (P43, eventos para plugins) | Un plugin con `sessions.read` podrá saber que terminó una sesión, y con `ui.notify` pedir un aviso de una línea y hasta 256 caracteres. Solo recibe el UID, la fase y una clave del cambio. Sin efecto todavía para el usuario: el daemon no publica sus sesiones ni arranca plugins hasta #178. |
| 2026-12-24 | Invitaciones que otra máquina puede usar | Las invitaciones (`mesh invite`, `pair`) y las direcciones que un equipo anuncia ya no llevan `127.0.0.1` ni `[::1]` cuando hay ruta de red: llevan la dirección con la que el equipo sale a la red, así que `mesh join` funciona desde otra máquina sin editar la invitación. Sin ruta (equipo sin red) sigue usando loopback, útil solo en la misma máquina. Se vio en una prueba con dos pods del clúster. |
| 2026-12-24 | Lista de terminales de otro equipo y guía de conexión | `poimen mesh sessions ID` lista los terminales de otro equipo que puedes abrir (id, workspace, tab, panel y `observe` o `write`), solo de los workspaces con permiso. Nueva sección «Guía paso a paso: conectar dos equipos y abrir un terminal del otro», con qué pasa por dentro en cada paso y qué hacer si algo falla. |
| 2026-12-24 | Issue #178 (P44, primera parte: aprobación de plugins) | El daemon arranca los plugins solicitados y aprobados, les entrega la salida de las sesiones y guarda sus últimos 64 avisos. Los terminales se publican como recursos `Session`, solo con su nombre y fase. Un permiso de otro equipo solo los incluye con `--kind Session`. Faltan los comandos y la vista de la TUI. |
| 2026-12-24 | Issue #178 (P44, segunda parte: `poimen plugin`) | `poimen plugin list`, `check`, `enable`, `disable` y `reload` para revisar, aprobar y parar plugins. `poimen --safe-mode` arranca sin plugins ni `init.lua`. Los avisos aún no se ven en la TUI. |
| 2026-12-24 | Issue #178 (P44, tercera parte: `:plugins`) | La TUI lista los plugins con `:plugins`, permite aprobarlos, recargarlos y pararlos con el teclado, y muestra sus avisos en la línea de estado. |
| 2026-12-24 | Sidebar con terminales de otros equipos | La sidebar de la TUI muestra los equipos `online` de tu red y los terminales que cada uno te deja abrir (`[RO]` mirar, `[RW]` escribir). Enter o clic pliega el equipo o abre el terminal en el modal remoto. Se refresca cada 5 s en segundo plano y se oculta al filtrar. |
| 2026-12-24 | Línea de estado del terminal remoto y `m` en Hosts | El modal del terminal de otro equipo muestra abajo `@ID | ruta y latencia | WATCH o WRITE | Ctrl-\ leaves`. En Hosts, `m` oculta o muestra los equipos en la sidebar (oculto, no se pregunta a ninguno). |
| 2026-12-24 | Permiso de SSH por par (`poimen mesh ssh`) | `poimen mesh ssh PAR on|off` da o quita a un equipo el derecho a abrir un túnel a tu `sshd`; no depende de un workspace ni abre lecturas ni terminales. `mesh grants` lo lista como `PAR ssh`, `mesh revoke PAR` (sin workspace) lo quita y el panel de un agente no puede darlo. Todavía ningún servidor lo usa: el túnel llega en los siguientes cambios. |
| 2026-12-24 | Issue #179 (P45, plugins comprobados en Linux) | Guía del ejemplo `aviso` en la Wiki: instalar, activar, cambiar, recuperarse de un fallo y quitarlo. Con un plugin activo, el daemon ya no hace que cada terminal mida su memoria cada segundo: con seis terminales en reposo eso gastaba cerca de un 3 % de un núcleo. Falta comprobar macOS. |
| 2026-12-24 | Anfitrión de SSH en el daemon (`[mesh] ssh_port`) | El daemon atiende los túneles SSH de los equipos con permiso: conecta solo a `127.0.0.1:ssh_port` (clave nueva `ssh_port` en `[mesh]`, solo en el archivo de usuario; sin ella el túnel está apagado), corta el túnel en menos de un segundo al quitar el permiso y admite 2 por equipo. Todavía no llega por la red: falta el transporte por iroh y `poimen mesh ssh` como cliente. |
| 2026-12-25 | Túnel SSH por iroh en `poimen-net` | `poimen-net` ofrece el protocolo `poimen/ssh/v1` a los equipos de la lista y une cada flujo con el anfitrión del daemon; si quitas el permiso con `mesh ssh PAR off`, el flujo abierto acaba con el código 21. Ya se puede llegar al `sshd` desde otro equipo con un cliente propio; falta el comando `poimen mesh ssh` que lanza `ssh` por el túnel. |
| 2026-12-25 | Cliente SSH (`poimen mesh ssh PAR [usuario]`) | Abre `ssh` hacia otro equipo de tu red por el túnel: `poimen mesh ssh <id> ana` equivale a `ssh ana@…` con el túnel como conexión. El equipo se recuerda por su id (`HostKeyAlias`), así que su huella no depende de una dirección; las claves y el agente son los tuyos. Si el otro equipo no te dio el permiso, lo dice con palabras y `ssh` no arranca. |
| 2026-12-25 | Prueba de SSH entre dos equipos de un clúster | `poimen mesh ssh` llegó a un `sshd` real que solo escuchaba en `127.0.0.1`, con la huella guardada por id; 64 MiB en cada sentido llegaron íntegros, sin permiso `ssh` se detiene con un mensaje claro y `mesh ssh PAR off` cortó una sesión abierta en 235 ms. Sin probar: relay, NAT y una sesión interactiva con terminal. |
| 2026-12-25 | `pattern cancel` y `pattern resume` reintentan si el run avanzó (#412) | Si el run cambia de versión entre que el comando la lee y llega al daemon (algo normal mientras un patrón avanza), el comando vuelve a leerla y se reenvía, hasta 5 veces, con el mismo `--request-id`. Antes respondía `conflict: read the current version before retrying`. Otras respuestas no se reintentan. |
| 2026-12-25 | `poimen mesh ssh` sale con el código de `ssh` | Para usarlo en scripts: `poimen mesh ssh PAR usuario 'exit 7'` termina con 7 (y con 255 si la conexión falló); antes salía siempre con 1 y un mensaje de error. Una sesión con terminal (`-t`) se probó con tamaño, redimensionado, Ctrl-C y eco. |
| 2026-12-26 | Relay propio sin dominio (`[mesh] relay_ca`) | Nueva clave `relay_ca` en `[mesh]` (solo en el archivo de usuario): ruta absoluta a un PEM con la CA, o el certificado, de tu relay. Con ella puedes poner un relay en una IP con un certificado propio, sin dominio ni Let's Encrypt. Se acepta además de las CA públicas y solo para los relays; si el archivo no sirve (no existe, no es PEM, más de 8 certificados o más de 64 KiB) el enlace no arranca y lo dice. |
| 2026-12-26 | Prueba con relays reales en un clúster | Con dos relays reales con TLS y dos equipos obligados a pasar por el relay: la red se formó (`VIA relay`), `mesh ssh` funcionó (16 MiB íntegros en cada sentido, corte en 90 ms al quitar el permiso) y, con los dos relays anunciados, al parar uno el otro equipo volvió a verse en unos 44 s. Para cambiar de relay, añade el nuevo sin quitar el viejo y espera un minuto antes de quitarlo: pasar de golpe aísla al equipo (#426). Sin probar: NAT simétrico real. |
| 2026-12-25 | Issue #179 y #361 (Poimen en macOS arm64) | Poimen funciona en macOS sin definir `XDG_RUNTIME_DIR`: abre varios terminales, mide su memoria y al cerrar uno termina sus procesos. En Linux y macOS, el daemon y los terminales contestan antes: `poimen inspect` baja de 30 a 12 ms en Linux. Sin probar: Mac con Intel y la app Terminal. |
| 2026-12-25 | Issue #179 (memoria del ejecutable) | Seis terminales y un cliente ocupan unos 2 MiB menos y Poimen responde igual de rápido. Compilar en `release` tarda más: de unos 2 a 4 minutos y medio en el equipo de referencia. |
| 2026-12-25 | Issue #411 (avisos al rechazar y al expulsar) | Un equipo rechazado en `mesh pair` o dado de baja con `mesh remove` recibe el motivo antes de que se cierre la conexión, también con el equipo muy cargado. Antes el aviso podía perderse: `mesh join` esperaba hasta agotar el plazo y el equipo dado de baja seguía figurando como miembro en su propia vista. Si no responde en un segundo, la conexión se cierra igualmente. |
| 2026-12-26 | Issue #314 (motivo al rechazar un terminal) | Si el equipo o el disco van tan lentos que Poimen no puede medir la memoria en 750 ms, `start` responde `queued: resource_capacity (too slow to measure)`. Antes culpaba a una petición anterior (`earlier request`) aunque no hubiera ninguna. No se ha creado nada: vuelve a intentarlo. |
| 2026-12-26 | Issue #167 (memoria de otros equipos) | `poimen mesh fleet` y Hosts muestran `-` cuando un equipo no pudo medir su memoria, en vez de `0`. Un equipo dentro de un contenedor con límite anuncia ese límite y no la RAM de toda la máquina. En `:tasks`, el total avisa si falta alguna terminal: `RAM: 24.0 MiB + 1 unknown`. |
| 2026-12-26 | Issue #167 (`poimen resources`) | `poimen resources [--json]` muestra la memoria del equipo, el presupuesto y, por sesión, el uso, su fuente, la reserva pendiente y la antigüedad de la lectura. Lo que no se puede medir sale como `unknown`. |
| 2026-12-26 | Issue #426 (recordar relays anunciados al cambiar de relay) | Cada miembro (autoridad o par) guarda en disco los últimos relays y direcciones anunciados por cada par y los de la invitación (acotados y depurados al dar de baja a un equipo), y los vuelve a usar tras reiniciar aunque cambie su propia lista `[mesh] relays`. Así puede alcanzar a sus pares en el relay antiguo para avisarles del nuevo mientras el antiguo siga vivo. Además anuncia su ruta justo al unirse y al reconectar limpia la espera de reintento. |
| 2026-12-27 | #426 · Reintento al guardar rutas | Si falla el guardado de un relay, el siguiente anuncio válido permite reintentarlo. La guía de relays recoge la prueba en tres nodos y los pasos pendientes para validar #240 entre redes distintas. |
| 2026-12-26 | Issue #159 (P15a, cuotas ofrecidas por par: `poimen mesh quota`) | `poimen mesh quota PAR MIB SESIONES` ofrece a otro equipo una cuota remota de memoria y concurrencia, y `poimen mesh quota PAR off` la retira sin afectar a las sesiones locales. La cuota inicial es cero; observar un workspace, administrar terminales (`observe`/`write`) o tener SSH nunca concede cuota de ejecución ni acceso a archivos, y solo el operador puede gestionarla. `mesh grants` muestra las cuotas activas y `mesh revoke PAR` (sin workspace) también las retira. |
| 2026-12-26 | Issue #160 (P16, proyecciones unificadas por origen, base) | Nueva proyección unificada multi-origen en `poimen-sdk` (`UnifiedView`, `ResourceKey`) y `poimen-daemon` (`projections::UnifiedProjection`, `PeerSource`): combina flujos `List + Watch` locales y remotos con cursores independientes por origen, sin colisión ante secuencias o UIDs iguales, reconstrucción por instantánea sin huecos tras caducar un cursor y purga inmediata al revocar un origen. Sin cambios de comandos todavía (base de M3 para P16a). |
| 2026-12-26 | Issue #161 (P16a, ofertas por nodo y controlador pull, base) | El origen registra ofertas `Assignment` con índice parcial único `one_active_assignment` por `(run_uid, node_uid)` (dos colocaciones concurrentes dejan solo una activa) y verificación de destino antes de reclamar; el destino (`controllers::pull::PullController`) lista y vigila solo sus asignaciones (`target = B`), sobrevive a la compactación del registro relistando, relee el recurso autoritativo, evalúa su cuota ofrecida (`peer_quotas`) y capacidad local y persiste esperas (`pull_waits`) antes de reclamar. Sin cambios de comandos todavía (base de M3 para P17 y P18). |
| 2026-12-26 | Red directa sin relay: `[mesh] port`, `bind` y `advertise` (VPS / WireGuard `wg0`) | Nuevas claves opcionales solo en archivo de usuario en `[mesh]`: `port` (puerto UDP fijo `1..=65535`), `bind` (IP local concreta, p. ej. interfaz `wg0` de WireGuard sin exponer la NIC pública) y `advertise` (hasta 8 `IP:puerto` directas anunciadas en invitaciones y rutas, p. ej. IP pública de VPS tras NAT 1:1). Disponibles también como `poimen mesh enable --port PORT --bind IP --advertise IP:PORT`, `poimen config explain mesh.port|bind|advertise` y diagnosticadas como `[ ok ]` en modo directo por `poimen mesh doctor`. |
| 2026-12-26 | Issue #163 (P18, reclamar, `commit_start`, `fence` y recuperación de cortes, base) | Origen A añade `node_fences`, `assignment_claims` con trigger `commitment_guard`, `claim_assignment` (valla `fence` monotónica y ventana de 30 s por reloj de A), `commit_assignment_start` y `lookup_effect_receipt`; destino B (`controllers::claim::ClaimController`, `remote_reservations`, `remote_attempts`) reserva capacidad local antes de reclamar, recupera cortes tras `commit_start` mediante `lookup_effect` ejecutando un único holder, readmite capacidad si la reserva local caduca tras el compromiso y persiste la intención `spawn_intended` antes de lanzar. |
| 2026-12-26 | Issue #162 (P17, preparar entradas y transferencia reanudable por bloques, base) | Nuevo contrato v2 (`v2::artifacts`: `artifact_manifest`, `artifact_chunk` en bloques de 32 KiB) y módulo `daemon::artifacts` (`ArtifactPublisher`, `ArtifactStager`): prepara manifiestos con SHA-256 rechazando rutas absolutas, `..`, enlaces simbólicos y archivos o variables de secretos, aísla cada intento en una raíz privada (`0700`), bloquea el arranque ante discrepancias de revisión o contenido local (`input_mismatch`), reanuda descargas interrumpidas por desplazamiento confirmado y verifica cuota y huella antes del renombrado atómico. |
| 2026-12-26 | Issue #164 (P18a, cortes, cancelaciones y apagado completo de A, base) | Origen A añade `request_assignment_cancel` (cierre inmediato antes del compromiso o `cancel_pending` bloqueado tras `commit_start`), `acknowledge_assignment_stop` y `reconcile_origin_from_peer_attempt`; destino B añade `ObservationFreshness` (`unknown_stale` a 75 s separado del estado autoritativo), respeto a `cancel_pending` al recuperar recibos tras perder la respuesta de `commit_start`, parada con acuse (`handle_cancel_pending`) y reconstrucción de A tras apagado completo a partir del registro duradero de B sin duplicar ejecuciones. |
| 2026-12-26 | Issue #165 (P19, recuperación de resultados, buzón por destino y despertar idempotente, base) | Destino B publica recursos `Result` con evidencia retenida (`remote_result_evidence`) y buzón por destino (`remote_outbox`/`remote_inbox`), atiende `ack_result` idempotentemente y sobrevive a la compactación de `changes`; origen A (`controllers::result::ResultController`, `result_receipts`) relista tras `cursor_expired`, verifica intento, valla `fence` y SHA-256, persiste recibo + cierra asignación + resuelve espera del coordinador en una sola transacción y reintenta `ack_result` perdidos devolviendo el mismo recibo sin despertar dos veces. |
| 2026-12-26 | Issue #166 (P20, intervención remota con escritor único, revocación y vista 80 columnas) | `poimen-daemon` añade `auth::WriterRegistry` (exclusividad estricta de un único escritor por sesión con toma de escritura explícita, TTL máximo de 5 min y revocación inmediata) integrado en `terminal_host::Host`: si dos usuarios compiten por entrada en el mismo terminal solo un escritor conserva el control y el segundo recibe rechazo manteniendo observación `[RO]`; revocar el control interactivo cierra el escritor (`WriteRevoked`) sin detener el proceso bajo autoridad local. `poimen-sdk` (`RemoteInterventionView`), la CLI (`mesh terminal`) y la TUI (`remote_status` a 80 cols ASCII con `Ctrl-\ leaves`) muestran flota, asignación, lectura/escritura y `CANCEL_PENDING`. |
| 2026-12-26 | `mesh join` espera lo que pides | `poimen mesh join` se rendía a los 10 s aunque `--wait` o el emparejamiento por código dieran más tiempo. Ahora espera 30 s con una invitación, 120 s con un código o lo que indique `--wait` (hasta 120 s). |
| 2026-12-26 | `poimen mesh tunnel` (relay sin IP pública) | Nuevo comando que arranca `iroh-relay` en este equipo y lo publica con un túnel temporal de Cloudflare: sin IP pública, dominio ni puertos abiertos. Solo entran los equipos de la red y los que añadas con `--allow`; el contenido sigue cifrado entre los equipos. Se cierra con Ctrl-C. Guía en `relay.md`. |
| 2026-12-26 | `mesh join` insiste y las invitaciones sobreviven a un reinicio | `mesh join` repite la petición cada 5 s mientras le quede tiempo: antes la enviaba una sola vez y se perdía si el otro equipo aún no estaba conectado. Una invitación hecha para un equipo sigue sirviendo tras reiniciar el daemon que invita. |
| 2026-12-26 | Consulta de flota y cuotas para agentes (`poimen agent coord fleet` / MCP `poimen_fleet`) | Nueva operación aditiva de solo lectura `Coordination::Fleet` disponible desde `poimen agent coord fleet` y la herramienta MCP `poimen_fleet`: permite a un agente autenticado consultar si la red está activa, su `local_id`, las máquinas conectadas (`state`, `transport`, `rtt_ms`, memoria y sesiones) y las cuotas ofrecidas localmente sin exponer secretos ni habilitar cambios de permisos o cuotas (`mesh grant/quota/revoke` siguen bloqueados para agentes). |
| 2026-12-26 | Puente de delegación remota sobre `poimen-net` (`poimen/delegation/v1`, `delegate --machine`, `remote-status`, `remote-cancel`) | Nuevo protocolo autenticado por Ed25519 `poimen/delegation/v1` (`DoorKind::Delegation`) entre daemons sobre `poimen-net`. Un agente autorizado puede delegar en otra máquina conectada con `poimen agent coord delegate --machine <ID> --role <ROL> --name <NOMBRE> --task "..." [--memory-mib N]` (y vía MCP `poimen_delegate`), consultar estado/resultado verificado por SHA-256 con acuse `ack_result` idempotente (`remote-status` / `poimen_remote_status`) y cancelar (`remote-cancel` / `poimen_remote_cancel`). El destino siempre exige su propia cuota (`poimen mesh quota`), intersecta techos de permisos sin escalarlos y aísla cada intento en un directorio privado (`0700`). |
| 2026-12-26 | Skills integradas `poimen-comms` y `poimen-orchestrate` actualizadas para flota y delegación remota | La skill global `poimen-comms` (inyectada automáticamente en `POIMEN.md` y `$POIMEN_SKILLS_DIR/poimen-comms/SKILL.md` en cada agente) y `poimen-orchestrate` enseñan ahora a consultar máquinas conectadas y cuotas con `poimen agent coord fleet` (`poimen_fleet`), lanzar delegación remota con `delegate --machine`, seguir/recoger resultados verificados por SHA-256 con `remote-status` (`poimen_remote_status`), cancelar con `remote-cancel` (`poimen_remote_cancel`) y respetar la cuota cero por defecto (`zero_quota`) y los límites de seguridad. |
| 2026-12-27 | Issue #168 (P22 · M4, propuesta determinista de máquina: `poimen mesh propose` y `poimen_domain::placement`) | Nuevo motor puro determinista en `crates/domain/src/placement` (reexportado por `poimen-sdk`) y comando de solo lectura `poimen mesh propose --memory-mib MIB [--role worker|lead] [--transfer-bytes N] [--quota PEER=MIB[:SESSIONS]] [--json]`: aplica filtros duros (autorización, cuota cero, frescura de telemetría <= 30 s conservando obsoletas con petición de refresco, métricas ausentes nunca tratadas como 0, CPU/GPU/disco/proveedor/coste/secretos), calcula margen `min(Q, P, H)` con reserva del 15 % para `Lead` y suelos de host A22 (`256`/`128` MiB), desempata por mayor margen → menos sesiones → `machine_id` estable, informa de los datos a transferir con confirmación manual obligatoria sin migrar procesos vivos y ofrece `revalidate_at_target` (`capacity_wait` si cae la cuota antes de reservar). |
| 2026-12-27 | Issue #169 (P24 · M4, programación de ejecuciones en UTC con deduplicación y ventana de 5 min) | Nuevo módulo `daemon::scheduler` (`CronExpr` de 5 campos en UTC sin dependencias externas, `Scheduler`, `SchedulerWakeup` por reloj y cambios autorizados) y tablas `STRICT` con diario en SQLite (`schedules`, `schedule_occurrences`): clave única `(schedule_uid, generation, scheduled_at_ms)` persistida antes de crear el `Run` (un instante solo produce un `Run`), índice único `idx_schedule_one_active_run` para impedir solapamientos, desactivación que conserva el trabajo en curso, incremento de `generation` solo para ocurrencias futuras y recuperación tras reinicio que omite ocurrencias de más de 5 minutos (`skipped_missed`) recuperando únicamente la última dentro de la ventana. |
| 2026-12-27 | Delegación remota ante cortes (A32) | El destino espera el permiso de inicio. Si se pierde la respuesta, el origen conserva la asignación y muestra su identificador para consultar el resultado o confirmar la parada. |
| 2026-12-27 | Issue #170 (P24a · M4, reparto de trabajo por partición, grupos independientes y replay histórico) | Nuevas reglas deterministas en `poimen_domain::bus` (enrutado FNV-1a estable por `subtask_key` y rotación round-robin sin clave, validación de concesiones con `lease_generation` y rechazo de acuses obsoletos) y controlador duradero `daemon::controllers::partitions::PartitionController` respaldado por tablas `STRICT` en diario (`bus_topics`, `bus_partition_messages`, `bus_group_leases`): un único dueño por topic, deduplicación idempotente por `message_uid`, incremento monotónico de `lease_generation` al cambiar de consumidor rechazando el acuse antiguo, avance independiente de cada grupo de consumidores y `replay` histórico de solo lectura que deja intacto el offset activo. |
| 2026-12-27 | Issue #171 (P25 · M4, acotar la autonomía por host, datos, duración, coste y concurrencia) | Nuevo módulo `poimen_config::policy` (`[autonomy.<id>]` solo en `config.toml` de usuario, rechazado en archivos de proyecto y `init.lua`) con vista previa sin efectos (`evaluate_autonomy`) y controlador `daemon::controllers::autonomy::AutonomyController` con registro auditable en diario (`autonomy_decisions`, sin secretos ni tokens): toda tarea fuera de presupuesto o límite entra en `awaiting_authorization`, desactivar la política bloquea nuevas asignaciones (`blocked_disabled`) sin tocar trabajo activo, y un coste obligatorio desconocido (`unknown_mandatory_cost`) jamás arranca ni sustituye de proveedor (`provider_substituted = false`). |
| 2026-12-27 | P23 · Cola de memoria con LowMem | Las solicitudes que caben se ordenan por rol y antigüedad. Al vencer el plazo se muestran la demanda y la espera. Se mantiene la reserva de `Lead`. |
| 2026-12-27 | Issue #173 (P28 · M5, ampliación de patrones, fallo acotado, permisos extra y catálogo estilo Shepherd) | `poimen_domain::flow::Flow`/`Node` incorporan campos retrocompatibles `description`, `max_attempts` (`1..=10`, por defecto `3`), `timeout_secs` (`1..=7200`, por defecto `900`) y `max_permission_ceiling`; `poimen_config::patterns` añade `validate_against_ceiling` y `validate_generated_proposal` para rechazar planes generados que pidan permisos extra o amplíen el techo de una plantilla; el daemon detiene intentos que exceden `timeout_secs` y falla de forma acotada al agotar `max_attempts` (`Decision::Exhausted` -> `Phase::Error`). El catálogo amplía las 13 plantillas A20/P28 con las 8 topologías y recetas de Shepherd (`@orchestrator-worker`, `@hierarchical`, `@market`, `@reflection-loop`, `@tdd`, `@agentcoder`, `@planner-workers-reviewer`, `@self-debug`, total 21 patrones) y añade las skills `poimen-control`, `poimen-events` y la checklist ampliada de `code-review` (total 19 skills), verificadas con el simulador offline y pruebas por mutación. |
| 2026-12-27 | Issue #172 (P27 · cierre de M5 en `poimen`, ruta secundaria, autoridad única y bloqueo de concesiones ante conflicto de membresía) | Ante un conflicto de membresía (`Reject::Conflict { epoch }`, dos listas firmadas por la autoridad para la misma época), `poimen-net` conserva la lista válida, persiste `conflict_epoch` en `mesh-network.json`, bloquea nuevas invitaciones/emparejamientos y avisa al daemon (`FromNetd::MembershipConflict`), que bloquea toda nueva concesión remota (`mesh grant`, `mesh quota`, `mesh ssh on`, `mesh terminal`) mientras mantiene habilitadas todas las revocaciones incluso tras reiniciar. El backoff inicial tras fallo de envío/relay baja de 30 s a 5 s (creciendo exponencialmente hasta 10 min) para recuperar la conmutación al relay secundario con margen holgado por debajo de 60 s; verificado con 3 daemons reales sobre QUIC, `IrohTransport` y 6/6 pruebas por mutación. |
| 2026-12-27 | Issue #343 (P70 · scripts de ciclo de vida de worktrees `[worktree]` y limpieza segura) | Añade `[worktree]` (`setup`, `run`, `cleanup` y `timeout_secs` en `1..=3600`) en configuración de proyecto y usuario, almacenamiento de aprobaciones por huella SHA-256 en `state.db` (`worktree_script_approvals`) y comandos `poimen worktree scripts|approve|revoke|run|cleanup` (solo operador, bloqueados desde panes de agente). Los scripts se ejecutan en sesiones normales con admisión de memoria, salida visible y limpieza de procesos hijos al cerrar; modificar la configuración o el archivo del script invalida la autorización; si `setup` falla durante `poimen spawn`, el agente no arranca y el worktree queda intacto para revisión; `cleanup` rechaza borrar worktrees con cambios sin guardar o commits sin publicar. |
| 2026-12-27 | Issue #345 (P72 · seguimiento de CI y comentarios de PR hacia el hilo) | Añade `pr_feedback_watches` y `pr_feedback_items` (`STRICT`) en `state.db`, `controllers::pr_feedback`, consulta mediante `gh api -i` sin tokens en el daemon y los comandos solo-operador `poimen pr watch` y `poimen pr feedback`. Todos los comentarios y registros externos se envuelven como datos no confiables (`UNTRUSTED_START_MARKER` / `UNTRUSTED_END_MARKER`, neutralizando delimitadores y secuencias de control) sin cambiar permisos; por defecto prepara borradores (auto-envío solo con autorización por hilo y máximo de repeticiones), entrega cada fallo/comentario una única vez, respeta límites de API (`X-RateLimit-*`/`Retry-After`), se detiene al cerrar/fusionar el PR y muestra la antigüedad del dato. |
| 2026-12-27 | Issue #346 (P73 · cierre de M12: iniciar un hilo desde una issue con revisión previa y confirmación separada) | Añade `thread_issue_links` (`STRICT`) en `state.db`, `controllers::issue_threads`, lectura y mutación vía `gh` sin tokens en el daemon, comandos solo-operador `poimen issue preview|start|comment|assign|close` y `:issue <URL> [role]` en la TUI (80 cols ASCII). Exige revisar el texto y rol (`review_digest`) antes de iniciar el agente, aísla el contenido de la issue como datos externos separados de las instrucciones de Poimen, muestra hilos o PRs ya existentes antes de crear otro (exigiendo `--allow-duplicate`) y exige un token de confirmación aparte ligado a cada acción para comentar, asignar o cerrar la issue. |
| 2026-12-28 | Issue #461 (recorrer y buscar en el historial de un panel) | `Ctrl-b /`, `Ctrl-b PgUp`, `:find [patrón]` y la rueda del ratón abren el modo `HIST`: desplazamiento, búsqueda con regex (mayúsculas solo si el patrón las lleva), `n`/`N`, resaltado de la coincidencia y vista fija mientras llega salida. Ninguna tecla llega al PTY. Nuevas peticiones del holder `screen_at` y `find_history`; las sesiones anteriores avisan de que hay que reiniciarlas. |
| 2026-12-28 | Issue #462 (cambiar el tamaño de los panes divididos) | Cada división guarda su proporción. `Ctrl-b <`/`>`/`-`/`+` la cambian en pasos del 5 %, `Ctrl-b =` la iguala, `:resize` hace lo mismo desde la paleta y arrastrar el borde entre panes la fija con el ratón. Mínimo del 20 % por pane. No se conserva al volver a conectar. |
| 2026-12-28 | Issue #341 (P68 · medir uso y límites por proveedor) | `poimen thread usage THREAD` devuelve en JSON los tokens, el contexto y el coste de cada turno tal como los informa el proveedor, con totales por vendor, cuenta y modelo. Lo que no se informa queda como desconocido. Nueva operación `thread_usage` y tabla `thread_usage` en `state.db`. |
| 2026-12-28 | Issue #339 (P66 · reanudar y bifurcar hilos) | El siguiente mensaje de un hilo cuyo agente se cerró continúa la sesión del proveedor si el agente lo declara y confirma. `poimen thread fork THREAD [--turn UID] [--title] [--worktree]` crea una bifurcación que guarda su origen; copia la sesión si empieza al final y, si no, el agente recibe un resumen y el hilo avisa de que el contexto no es idéntico. Nueva operación `thread_fork`, campo `forked_from` y tipo de elemento `notice`. |
| 2026-12-28 | Issue #464 (uso por proveedor en la TUI, primera parte) | En `:chat`, `U` muestra el consumo del hilo por proveedor, cuenta y modelo, con `unknown` para lo que no se informa y la antigüedad del dato. El aviso de límite y la opción de continuar llegan con P69 y P67. |
| 2026-12-28 | Issue #342 (P69 · continuar tras un límite de uso) | Un límite de uso confirmado (Codex con `resetsAt`, Claude por el tipo de error) queda en `limit` del hilo. `poimen thread continue HILO [-- TEXTO]` programa una sola continuación a la hora de restablecimiento, solo si el proveedor la dio; enviar, interrumpir o cerrar la anula. Nueva operación `thread_continue`. |
| 2026-12-28 | Issue #340 (P67 · cambio de proveedor) | `poimen thread handoff` permite revisar y editar el contexto que recibe otro perfil ACP en el mismo hilo. |
| 2026-12-28 | Issue #335 (P61 · adjuntos) | `poimen thread send --attach` admite archivos e imágenes, reanuda cargas interrumpidas y avisa si el agente no puede recibirlos. |
| 2026-12-28 | Issue #337 (P64 · checkpoint por turno) | En una carpeta con Git, cada turno guarda su estado al empezar y al terminar en `refs/poimen/checkpoints/` sin tocar rama, índice ni hooks. `poimen thread checkpoints HILO` y `poimen thread diff HILO TURNO`; una captura fallida se avisa en el turno y no lo cambia. Retención de 100 turnos y 30 días; borrar el hilo borra sus referencias. |
| 2026-12-28 | `:chat` sin configuración | Proveedores ACP de serie `claude-acp` y `codex-acp`: aparecen en `:chat` en cuanto `claude-agent-acp` o `codex-acp` están en el `PATH`. Sin ninguno, `:chat` muestra cómo instalarlos en lugar de pedir `acp_mode` en `config.toml`. |
| 2026-12-28 | Issue #338 (P65 · restauración) | `poimen thread restore` permite revisar, confirmar y deshacer la restauración de archivos de un turno. |
| 2026-12-28 | Issue #333 (P59 · acceso de clientes, primera parte) | `poimen client` permite invitar, emparejar, listar y revocar instalaciones y comprobar el corte de una suscripción. |
| 2026-12-28 | Issue #463 (diff por turno, restaurar y bifurcar desde `:chat`) | En `:chat`, `d` abre los cambios del turno del cursor con el estado de sus checkpoints. `r` y `R` restauran a antes o después del turno tras una vista previa que solo confirma `y`, y `u` deshace la última restauración. `f` bifurca desde ese turno y abre el hilo nuevo. Un turno sin checkpoint lo indica y no deja restaurar ese lado. |
| 2026-12-28 | Issue #464 (límite de uso en la TUI, segunda parte) | En `:chat`, un hilo detenido por un límite aparece como `[limit]` y la cabecera lo dice. `L` muestra cuándo termina el límite; `c` autoriza que siga solo una vez a esa hora (P69) y `p` pasa a otro proveedor tras revisar y poder editar el texto que recibe (P67). Sin hora del proveedor no se programa nada. |
| 2026-12-29 | Issue #334 (P60 · órdenes de clientes, primera parte) | `poimen client call` envía una operación v2 comprobada contra el permiso y el espacio de la concesión. La concesión se renueva con cada uso. |
| 2026-12-29 | Issue #334 (P60 · seguimiento con cursor para clientes) | Con `observe`, un cliente lista recursos y sigue sus cambios con `watch` y un cursor; si el cursor caduca, vuelve a listar. |
| 2026-12-29 | Issue #334 (P60 · contrato y coste del acceso de clientes) | Esquemas `client-request.json` y `client-answer.json`, contrato en `docs/protocol/clients.md` y medida con `scripts/measure-clients.py`. Cada `poimen client call` cierra su conexión al terminar, y el host cierra la conexión que pasa 30 segundos sin órdenes. |
| 2026-12-29 | Issue #336 (P62 · avisos de atención) | Un aviso por hilo que pide permiso, pregunta, termina o falla, compartido entre clientes: `poimen control attention` y `poimen control read`, operación `attention_read` (permiso `observe` para clientes externos). Ver [Saber qué hilo te necesita](#saber-qué-hilo-te-necesita-avisos-p62). |
| 2026-12-29 | Issue #334 (P60 · terminales para clientes) | `poimen client terminals` y `poimen client terminal … [--write]`. Los permisos `terminal_read` y `terminal_write` ya sirven; un solo escritor por terminal entre equipos y clientes, y revocar cierra el terminal. Ver [Ver o escribir en un terminal desde un cliente](#ver-o-escribir-en-un-terminal-desde-un-cliente-p60). |
| 2026-12-29 | Issue #333 (P59 · clientes en la TUI) | Pestaña `Clients` en la vista de equipos: lista los clientes de cada espacio y revoca con `x` y confirmación. Ver [Emparejar y revocar un cliente externo](#emparejar-y-revocar-un-cliente-externo-p59-experimental). |
| 2026-12-29 | Issue #71 (atención compartida) | Mirar un agente que esperaba lo marca como visto en todos los clientes (`MarkSeen`, `seen_at_ms` en la lista de sesiones). Notificación del terminal cuando un agente empieza a esperar, con `[tui] attention_notify` para apagarla. |
| 2026-12-29 | Issue #70 (estado de los agentes) | Nuevo estado `unknown` (`?`) sin evidencia en lugar de suponer `idle`, también para terminales de otras pestañas; una aprobación en pantalla nunca da `done`; un agente suspendido con Ctrl+Z conserva su marca aunque la shell ejecute otras herramientas. |
| 2026-12-29 | Issue #80 (red privada en `mesh doctor`) | `poimen mesh doctor` lista las interfaces privadas para `[mesh] bind`, dice si no hay ninguna, falla si `bind` no es una IP del equipo y avisa si es pública. |
| 2026-12-29 | Issue #548 (skills honestas) | `poimen-events` ya no enseña tópicos que los agentes no pueden usar: explica `send`, `inbox`, `ack` y esperas. Las skills `lang-*` detectadas solo van a roles de código. |
| 2026-12-29 | Issue #560 (rol y skills para codex y gemini) | Al lanzar `codex`, `gemini` u otra CLI sin instrucciones de arranque, el primer mensaje indica dónde leer su rol, límites y skills, y después la tarea. Ver [Agentes](agentes.md). |
| 2026-12-29 | Issue #30 (vaciado final del terminal) | `poimen inspect` muestra cómo terminó la lectura tras la salida (`drain: complete`, `held_open` o `error` y los bytes leídos después); el holder lo publica en `exited` y `status` como campo opcional. |
| 2026-12-29 | Issue #550 (cuándo se aplica una skill) | Los comandos que cambian skills responden `"takes_effect": "next_start"`: un agente en marcha conserva la copia que recibió al arrancar. Ver [Catálogos locales](catalogos.md). |
| 2026-12-30 | Issue #549 (rol y skills para hilos ACP) | Los hilos ACP con rol reciben el mismo directorio privado `$POIMEN_SKILLS_DIR` (`0700`/`0600`) con `INSTRUCTIONS.md`, `TASK.json`, `delivery.json` y sus skills respetando el techo efectivo, más un bloque inicial que señala dónde leerlos. Ver [Agentes](agentes.md). |
| 2026-12-30 | Issue #551 (bus de tópicos para agentes) | `poimen topic list\|create\|publish\|subscribe\|tail\|replay\|groups` y herramientas MCP `poimen_topic_*` con aislamiento por `run_uid`, tope `max_messages`, round-robin persistente, grupos con `lease_generation` y aviso a suscriptores en reposo (en terminal para agentes sin MCP). `poimen-events` documenta el bus completo. Ver [Coordinación](coordinacion.md). |
| 2026-12-30 | Issue #552 (Flow v2: persona, réplicas, tópicos y validación por campo) | Amplía el formato de flujo con `version = 2` (`kind`, `topics`, `summary`/`when_to_use`/`example`, `persona` hasta 16 KiB tratada como dato, `replicas` 1..=32 con grupo de consumo, `start`, `vendor`/`model` dentro de los límites del rol, `publishes`/`consumes`), validación multi-diagnóstico con gravedad y ruta de campo, resolución unificada `proyecto > usuario > incluido` entre CLI, TUI, `plan` y `start`, y `poimen pattern new\|duplicate\|validate\|delete` con ámbito explícito `--project`/`--user`. Ver [Flujos de agentes](../formats/flow.md). |
| 2026-12-30 | Issue #553 (10 patrones reales en Flow v2 y herramienta `run_checks`) | Sustituye las plantillas Shepherd por 10 patrones reales Flow v2 (`orchestrator-worker`, `hierarchical`, `blackboard`, `market`, `reflection-loop`, `tdd`, `agentcoder`, `mutation-testing`, `planner-workers-reviewer`, `self-debug`) con persona por agente, guía y `max_messages` acotado, conservando las 10 plantillas DAG v1 con nombres honestos (`blackboard-dag`, `mutation-testing-dag`). Añade `poimen run-checks` y `poimen_run_checks` (MCP) sobre `poimen validate` con `PASSED`/`FAILED` por código de salida, salida recortada y timeout. Ver [Catálogos](catalogos.md) y [Coordinación](coordinacion.md). |
| 2027-01-02 | Issue #628 (fan-out) | `poimen fanout` y `:fanout` envían una tarea a entre 2 y 8 agentes en worktrees separados, comparan los resultados, publican el ganador como pull request y descartan el resto. El token de `pick` se liga al intento, el texto, la rama y `--draft`; una publicación en curso bloquea otro `pick` y `discard`. Ver [Enviar una tarea a varios agentes](#enviar-una-tarea-a-varios-agentes-poimen-fanout-628). |
