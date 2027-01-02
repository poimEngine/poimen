# Conversar con un agente

Puedes conversar con agentes que hablan ACP (Agent Client Protocol) desde la TUI (`:chat`) o con comandos JSON (`poimen thread`). Las dos vías usan las mismas conversaciones. El daemon las guarda, así que puedes cambiar de una a otra, cerrar el cliente o reiniciar el daemon y continuar donde estabas.

## Preparar un proveedor

Poimen trae dos proveedores ACP de serie, `claude-acp` y `codex-acp`. Aparecen en `:chat` en cuanto su adaptador está en el `PATH`, sin tocar la configuración:

```sh
npm install -g --prefix ~/.local @agentclientprotocol/codex-acp @agentclientprotocol/claude-agent-acp
```

Si no hay ninguno, `:chat` muestra estos pasos en lugar de la lista. El `claude` y el `codex` de terminal siguen igual. Los dos empiezan en el modo `ask` y puedes cambiarlo por conversación.

Para otro agente ACP, o para cambiar las opciones de uno de serie, declara un proveedor con `acp_mode` en tu configuración de usuario:

```toml
# ~/.config/poimen/config.toml
[vendors.mi-agente]
command = "/ruta/al/adaptador-acp"
acp_mode = "ask"   # el modo de permisos que el agente debe confirmar
```

Los agentes externos pueden consumir cuota de tu cuenta.

Antes del primer turno, Poimen comprueba que el agente puede trabajar:

| Qué falta | Qué ves | Qué hacer |
| --- | --- | --- |
| El programa | `agent_not_found`; el mensaje no se envía y una cola queda en pausa | Instala el adaptador o corrige `command`. |
| Una versión probada | `This agent is too old. Install … or later.` | Actualiza el adaptador: `claude-agent-acp` 0.119.2 o `codex-acp` 2.18.0 como mínimo. Las posteriores se aceptan. |
| Una cuenta | `The agent has no account to work with. …` | Inicia sesión con el comando del propio agente o dale una clave de API, y envía el mensaje otra vez. |

Poimen se lo pregunta al agente. No lee ni copia tus credenciales.

- **Codex** usa la sesión que ya tiene su comando (`codex login`).
- **Claude** necesita una clave de API en este modo. Defínela como `ANTHROPIC_API_KEY` en el entorno desde el que arranca el daemon, no en la configuración de Poimen. Para usar tu suscripción, lanza Claude en una terminal (`poimen spawn`). Falta probarlo con una clave real: la prueba usó un modelo simulado.
- Cada conversación abierta ocupa unos 250 o 260 MiB con cualquiera de los dos, aparte de lo que usa Poimen. `poimen thread close` los libera.

## Modos de permiso

Un modo dice cuánto puede hacer el agente sin preguntarte:

| Modo | Qué permite | Claude | Codex |
| --- | --- | --- | --- |
| `deny` | Solo leer y planificar | `plan` | no lo tiene |
| `ask` | Preguntar antes de cada acción | `default` | `read-only` |
| `edit` | Editar archivos y preguntar lo demás | `acceptEdits` | `workspace-write` |
| `full` | Todo, sin preguntar | `bypassPermissions` | `agent-full-access` |

Probado con los adaptadores `claude-agent-acp` 0.119.2 y `codex-acp` 2.18.0. En la práctica:

- `deny` con Claude no prohíbe: el agente pide permiso antes de escribir o ejecutar, y puedes rechazarlo.
- `edit` con Claude también ejecuta sin preguntar órdenes sencillas sobre archivos, como `touch`.
- El `read-only` de Codex pide permiso para editar, por eso equivale a `ask`.

La [tabla de lo comprobado](../providers/contract.md#agents-that-were-tried) dice qué funciona con cada agente y cómo repetir la prueba.

```toml
[vendors.mi-claude]
command = "claude-agent-acp"
args = ["--hide-claude-auth"]   # solo con clave de API
acp_mode = "default"   # el modo si no eliges otro
acp_modes = { deny = "plan", ask = "default", edit = "acceptEdits" }

[threads]
permission_ceiling = "edit"   # ninguna conversación pasa de aquí; sin esta línea no hay límite
```

- Se aplica el más bajo de tres: el límite del equipo, el del rol de la conversación y el que elijas. Un rol con `read_only_default` se queda en `deny`. El `.poimen/config.toml` de la carpeta solo puede bajar el límite del rol.
- Si el agente no tiene el modo que toca, el mensaje no se envía. Poimen no elige otro ni aprueba por ti.
- Con un límite, el `acp_mode` del proveedor también debe estar en `acp_modes`.
- **Un modo no aísla el sistema de archivos.** Lo aplica el agente a sus propias herramientas, junto con las reglas que ya tengas en su configuración.

```sh
poimen thread create w1 --role reviewer --mode ask   # el rol se fija al crear
poimen thread mode "$T"                              # qué se aplica y quién lo limita
poimen thread mode "$T" --vendor mi-claude           # antes del primer mensaje: qué ofrecería ese agente
poimen thread mode "$T" edit                         # cambiarlo
```

- El cambio vale desde el siguiente turno, también para los mensajes en cola. El turno en curso sigue con su modo: detenlo con `poimen thread stop` o `Ctrl+C`.
- En la respuesta, `available` lista los modos que puedes elegir, `limited_by` dice quién pone el límite (`machine`, `role` o `none`) y `problem` por qué no se puede enviar.
- Si aceptas un plan de Claude, el agente cambia de modo por su cuenta: Poimen lo permite solo en ese turno y solo hasta un modo de `acp_modes` dentro del límite. Si eliges una opción que pasa de ahí, el turno falla. El siguiente turno vuelve al modo de la conversación.
- Si rechazas un permiso, Codex termina el turno y queda como cancelado. Claude sigue y decide qué hacer.
- Si la cola no puede seguir por su modo, queda en pausa. Cambia el modo o la configuración y reanúdala.

## Conversar en la TUI

[Thread actions, turn search and attachments in the TUI (English)](tui-threads.md)

En `poimen tui`, pulsa `Ctrl+\` y luego `C`, o escribe `:chat w1`. La lista muestra primero las conversaciones que esperan tu respuesta (`[asks you]`). Pulsa `n` para empezar una en el directorio de la terminal activa.

| Dónde | Teclas |
| --- | --- |
| Lista | `j`/`k` mover, `Enter` abrir, `n` nueva, `Esc` cerrar |
| Leer | `i` escribir, `a` ver lo que pide el agente, `Q` ver la cola, `M` ver y cambiar el modo, `U` ver el consumo, `d` ver los cambios del turno del cursor, `f` bifurcar desde ese turno, `L` ver el límite de uso que lo detuvo, `j`/`k`, `PgUp`/`PgDn`, `g`/`G` mover, `Enter` desplegar una herramienta o su resultado, `Esc` volver a la lista |
| Escribir | `Enter` enviar, `Alt+Enter` o `Ctrl+J` nueva línea, `Ctrl+U` borrar, `Ctrl+T` corregir el turno en curso, `Esc` leer |
| Permiso | `1`-`9` o `Tab` elegir, `x` rechazar, `Enter` confirmar, `j`/`k` leer, `Esc` decidir luego |
| Pregunta | `Tab` o flechas mover, `Espacio` marcar, `Enter` seguir o enviar, `PgUp`/`PgDn` leer, `Esc` dejarla a medias |
| Cola | `e` cambiar un mensaje, `d` y `y` quitarlo, `r` reanudar, `Esc` volver |
| Modo | `j`/`k` mover, `Enter` usarlo desde el siguiente turno, `Esc` volver |
| Consumo | `j`/`k`, flechas o rueda para desplazarse, `PgUp`/`PgDn` para cambiar de página, `g`/`G` o `Inicio`/`Fin` para ir al principio o al final, `Esc`, `q` o `U` para volver |
| Cambios del turno | `r` restaurar a antes del turno, `R` a después, `u` deshacer la última restauración, `f` bifurcar, `j`/`k`, `PgUp`/`PgDn`, `g`/`G` leer, `Esc`, `q` o `d` volver |
| Restaurar | `y` restaurar, `n`, `q` o `Esc` no, `j`/`k` leer la lista |
| Límite de uso | `c` seguir solo cuando termine, `p` seguir con otro proveedor, `Esc`, `q` o `L` volver |
| Otro proveedor | `y` enviar, `e` editar lo que recibe, `j`/`k` leer, `Esc` quedarse con el actual |
| Outside pickers | `Ctrl+C` stops the turn. `Ctrl+\` returns to navigation. |

- Un permiso muestra el comando o los cambios completos. Ninguna opción viene elegida, y las teclas que escribes en un mensaje nunca responden.
- Pegar varias líneas las añade al mensaje sin enviarlo.
- El borrador se conserva al cambiar de conversación o cerrar la vista, pero no al salir de la TUI.
- Cerrar la vista o la TUI no detiene al agente.
- La vista guarda los últimos 2 MiB de texto. Para leer lo anterior usa `poimen thread read`.
- Lo que envías durante un turno espera en la cola. Tras detener un turno, la cola queda en pausa hasta que la reanudes.
- La cabecera muestra el modo. Si el turno en curso usa otro, dice los dos: `ask next, now plan`.
- `Ctrl+T` solo aparece si el agente admite correcciones.
- `U` muestra el consumo por proveedor, cuenta y modelo, con las mismas reglas que `poimen thread usage`: tokens, gasto con su moneda y contexto del último turno, sin porcentajes combinados. Lo que el proveedor no informa aparece como `unknown`, y la vista dice hace cuántos segundos se leyó. Cuando el informe ocupa varias pantallas, la cabecera indica las líneas visibles y el total. Al volver al chat conservas la posición de lectura. Las ventanas de cuota y sus reinicios todavía no se leen.
- `d` abre el turno donde está el cursor (o el último) con su diff y el estado de sus dos checkpoints. Si falta el checkpoint de un lado, o falló al guardarse, la vista lo dice con su causa y no deja restaurar ese lado.
- Restaurar enseña primero los archivos que se escribirán, los que se eliminarán, los que tienen cambios preparados y los que se conservan, junto con el aviso de que la conversación no retrocede. Solo `y` restaura. Antes de escribir, Poimen guarda tus archivos actuales, así que `u` lo deshace. Si los archivos cambian entre la vista previa y la confirmación, o hay un turno activo, el daemon lo rechaza y no toca nada.
- `f` crea una conversación nueva desde ese turno y la abre. La original no cambia.
- Un hilo detenido por un límite de uso aparece como `[limit]` en la lista, y la cabecera dice `usage limit`. `L` explica cuándo termina el límite, si el proveedor lo dijo. `c` autoriza que siga solo una vez a esa hora, igual que `poimen thread continue`. Sin hora del proveedor no se puede programar, y la vista lo dice. Nada sigue sin esa autorización.
- `p` prepara el paso a otro proveedor ACP, como `poimen thread handoff`. Si el agente actual sigue abierto, la vista avisa de que se cierra primero, como con `thread close`, y eso anula una continuación programada. Muestra el aviso y el texto exacto que recibirá. `e` lo edita en el compositor, `Esc` vuelve a revisarlo y solo `y` lo envía. Si cambió el perfil desde la vista previa, el daemon lo rechaza.

## Enviar y seguir desde comandos

Usa un espacio de `poimen workspace list`. Los ejemplos necesitan `jq`.

```sh
T=$(poimen thread create w1 --cwd . --title "Revisar pagos" | jq -r .thread.thread)
poimen thread send "$T" --vendor mi-agente -- "Revisa el módulo de pagos"
poimen thread follow "$T"
```

- El primer mensaje elige el proveedor. Para cambiarlo, usa `thread handoff`.
- Sin `--`, el texto se lee de la entrada estándar, útil para varias líneas: `poimen thread send "$T" < mensaje.md`.
- `follow` escribe un evento por línea y termina cuando el agente no tiene nada más que hacer. Mientras espera un permiso, sigue abierto. Continúa solo si el daemon se reinicia. `--after N` empieza después del evento `N`.
- `read` devuelve una página y termina. Con `--wait-ms` (máximo 15000) espera al siguiente evento.
- `--request-id` con un UUIDv7 permite repetir `create`, `send`, `steer` o `answer` sin hacerlo dos veces.

## Cambiar de proveedor en el mismo hilo

Usa `thread handoff` para revisar qué recibirá el nuevo agente. Para cambiar de cuenta o modelo con el mismo adaptador, configura dos perfiles ACP con nombres distintos en `[vendors]`. Cada perfil debe iniciar el adaptador con la cuenta o el modelo elegido mediante las opciones que admita. Autentica las cuentas con el proveedor y mantén las credenciales fuera del mensaje.

Espera a que termine el turno y revisa la cola. Si hay mensajes pendientes, deja que terminen o retíralos antes de cambiar. Cierra el agente anterior con `thread close` si sigue abierto. Cerrar el agente cancela cualquier continuación programada.

```sh
poimen thread close HILO
poimen thread handoff HILO --vendor codex-acp
```

Revisa `handoff.vendor`, el modo de permisos `handoff.mode` y el texto sugerido en `handoff.context`. El resumen puede estar recortado. Prepara el mensaje completo en un archivo privado, quita lo que no quieras compartir y añade la nueva instrucción. Sustituye `TOKEN` por el valor de `handoff.confirm`.

```sh
poimen thread handoff HILO --vendor codex-acp --confirm TOKEN < mensaje-revisado.md
```

El nuevo agente inicia una sesión en la misma carpeta. Poimen envía únicamente el texto que confirmas. El acceso a los archivos depende de los permisos del agente. La sesión anterior y los adjuntos quedan fuera del traspaso. Si cambia el hilo o la configuración del perfil y recibes `conflict`, revisa otra vista previa. Para reintentar un envío tras perder la respuesta, usa el mismo `--request-id` UUIDv7 desde el primer intento, con idéntico texto y token.

Los siguientes mensajes usan ese perfil. El agente debe confirmar el modo de permisos y vuelve a negociar sus capacidades. Ningún límite de uso provoca un cambio de proveedor. `poimen thread usage HILO` conserva el proveedor de cada turno nuevo y muestra el modelo y la cuenta cuando el agente los comunica.

## Adjuntar archivos e imágenes

Añade `--attach` una vez por archivo. El orden de los argumentos es el que recibe el agente.

```sh
poimen thread send "$T" --attach informe.txt --attach captura.png -- "Contrasta los dos archivos"
poimen thread follow "$T"
```

- Acepta texto UTF-8 e imágenes PNG, JPEG, GIF o WebP según su contenido. El agente debe admitir el tipo de adjunto. Si lo rechaza o el mensaje codificado no cabe, el hilo muestra el error y el agente no recibe ninguna parte del mensaje.
- Puedes adjuntar hasta 16 archivos de 512 KiB como máximo cada uno, con un total de 704 KiB por mensaje y 64 MiB por usuario. El mensaje ya codificado debe ocupar menos de 1 MiB.
- Para reanudar una carga interrumpida, usa `--request-id` con el mismo UUIDv7 desde el primer intento. Repite el comando con los mismos archivos en el mismo orden y el mismo texto. Poimen recupera el último bloque confirmado de 32 KiB y comprueba el SHA-256 al completar el archivo.
- El daemon guarda los adjuntos fuera del proyecto. Las cargas sin usar caducan tras 24 horas de inactividad. Borrar un hilo conserva los archivos que aún necesita una bifurcación y elimina los que ya no tienen referencias.

## Responder a permisos y preguntas

```sh
poimen thread requests                 # de todas las conversaciones; --all incluye las resueltas
poimen thread answer "$T" "$REQUEST" --option yes
poimen thread answer "$T" "$REQUEST" --form '{"color":"blue"}'   # o --form - para leerlo de stdin
poimen thread answer "$T" "$REQUEST" --reject
```

Lee `ask.detail` antes de aceptar: contiene el comando o los cambios. El valor de `--option` es el `id` de una de las opciones de la petición. Con `allow_always` el agente puede recordar el permiso más allá de esta conversación. Solo cuenta la primera respuesta; las demás reciben `conflict`. Un agente no puede responderse a sí mismo.

## Detener, corregir y usar la cola

| Comando | Qué hace |
| --- | --- |
| `stop T` | Pide al agente que pare el turno y pone la cola en pausa. |
| `steer T -- TEXTO` | Añade texto al turno en curso, si el agente lo admite. |
| `queue list T` | Muestra los mensajes en espera y las versiones que piden los demás comandos. |
| `queue edit T MENSAJE --version N -- TEXTO` | Cambia un mensaje en espera. |
| `queue remove T MENSAJE` | Quita un mensaje. |
| `queue clear T --version N` | Quita todos. |
| `queue resume T --version N` | Reanuda una cola en pausa. |

Un mensaje enviado durante un turno queda en cola. `stop` y `steer` actúan sobre el último turno; `--turn UID` nombra uno concreto.

## Límites de uso

Cuando la cuenta del agente llega a su límite, el turno falla con «The account of the agent reached its usage limit.» y `poimen thread show` muestra `limit` con su estado.

- **Codex** dice cuándo termina el límite (`quota/status_update` con `resetsAt`). Con `poimen thread continue HILO [-- TEXTO]` autorizas que el hilo siga una sola vez a esa hora con ese mensaje. Sin texto se envía «The usage limit has ended. Go on with the task where you stopped.».
- **Claude**, con una clave de API, solo dice que hubo un límite, no cuándo termina. Entonces `continue` responde `reset_unknown` y tienes que enviar tú el mensaje cuando quieras. Si el agente informa de la hora (`_claude/rateLimit` con `status: rejected`), se usa. Eso pasa con cuentas de suscripción y no está verificado.
- Nada sigue solo sin tu autorización. Al continuar no se responden permisos ni preguntas y no cambia ni la cuenta ni el proveedor.
- Enviar otro mensaje, interrumpir o cerrar el hilo anula la continuación, y borrarlo también.
- Un reinicio del daemon, un cambio de reloj o un segundo aviso del mismo límite no producen dos continuaciones.

## Checkpoints de cada turno

Si la carpeta del hilo está en un repositorio Git, Poimen guarda su estado al empezar y al terminar cada turno ([ADR-0022](https://github.com/poimEngine/poimen-context/blob/main/11-decisiones/ADR-0022.md)).

- Son commits sin rama bajo `refs/poimen/checkpoints/<hilo>/<turno>-start|end`. Tu rama, tu índice, `HEAD`, tus archivos y tus hooks no cambian.
- Entran los archivos con seguimiento, preparados o no, y los nuevos que no estén ignorados. No entran los ignorados ni los de más de 50 MiB; estos últimos quedan anotados. En una carpeta sin Git no hay checkpoint.
- `poimen thread checkpoints HILO` los lista. `poimen thread diff HILO TURNO` enseña qué cambió durante el turno. No dice quién lo cambió, porque otros programas pueden haber escrito a la vez.
- Si la captura del principio falla o se omite porque el repositorio ya ocupa más de 8 GiB, el turno sigue y lo avisa con una nota de Poimen.
- Se guardan los últimos 100 turnos de cada hilo y nada de más de 30 días. Borrar el hilo borra sus referencias, y el siguiente `git gc` libera el espacio.
- `git push`, `--all` y `--tags` no las suben. `git push --mirror` sí, y `git log --all` las muestra.
- Medido en local: un repositorio de 20.000 archivos tarda entre 70 y 110 ms por captura, y un turno que cambia 100 archivos añade unos 0,8 MiB.

## Restaurar archivos de un turno

`poimen thread checkpoints HILO` muestra los turnos y las copias de recuperación en `backups`. Elige el inicio (`start`) o el final (`end`) de un turno guardado. Para recuperar un solo archivo, añade `--path` con su ruta desde la raíz del repositorio.

```sh
poimen thread restore HILO TURNO start --path src/main.rs
poimen thread restore HILO TURNO start --path src/main.rs --confirm TOKEN
```

El primer comando muestra los archivos que se escribirán (`write`), los que se eliminarán (`remove`), los que tienen cambios preparados (`staged`) y los omitidos (`skipped`). Revisa las listas y el aviso sobre la conversación. Usa el valor de `restore.confirm` como `TOKEN` solo si aceptas esos cambios. Sin `--path`, la selección abarca el repositorio. Si cambian los archivos o el índice, pide otra vista previa. Espera a que termine cualquier turno activo en ese directorio.

Se restauran archivos normales y se conservan los adicionales, los ignorados, los enlaces y los submódulos. No se mueve la rama, `HEAD` ni el índice. La conversación sigue en su punto actual. Para continuar desde un turno anterior en otro hilo, usa `poimen thread fork HILO --turn TURNO`.

Antes de escribir, Poimen guarda la copia de recuperación en Git. La respuesta incluye su identificador en `restore.backup`. Si se interrumpe el daemon, consulta `poimen thread checkpoints HILO` al reiniciar. La primera entrada de `backups` es la más reciente. Para deshacer, revisa y confirma de nuevo.

```sh
poimen thread restore HILO COPIA undo
poimen thread restore HILO COPIA undo --confirm TOKEN
```

Deshacer solo afecta a las rutas de esa operación. Si la restauración creó un archivo, solo se elimina al deshacer si sigue igual. Las referencias de recuperación se eliminan al borrar el hilo.

## Reanudar y bifurcar

- **Reanudar:** si el agente de un hilo se cerró, el siguiente mensaje abre otro proceso que continúa la sesión del proveedor, siempre que el agente declare `resume` y lo confirme. Claude (`claude-agent-acp`) y Codex (`codex-acp`) lo declaran. Un hilo que tiene un agente abierto no se puede continuar en otro proceso.
- **Bifurcar:** `poimen thread fork THREAD [--turn UID] [--title TEXT] [--worktree]` crea un hilo nuevo a partir de otro, sin cambiar el original. Sin `--turn`, o con el último turno, el agente copia la sesión (`fork`) si sabe hacerlo. Desde un turno anterior no hay sesión que copiar.
- **Sin contexto idéntico:** cuando el agente no puede continuar ni copiar la sesión, recibe delante de tu mensaje un resumen de lo que se dijo hasta ese turno (los últimos 16 KiB), y el hilo muestra un aviso de Poimen: el contexto no es el mismo.
- `--worktree` crea un worktree de Git nuevo desde `HEAD` (en `_worktrees/poimen-fork-…`) para que la bifurcación escriba aparte. Lo que no esté confirmado en el original no pasa al worktree.
- `poimen thread show` indica el origen en `forked_from`.

## Consumo de un hilo

`poimen thread usage THREAD` devuelve en JSON lo que el proveedor informó de cada turno: tokens de entrada, salida, caché y razonamiento, el contexto usado sobre el total y el coste acumulado de la sesión, con el modelo y la cuenta cuando el agente los nombra.

- Un dato que falta en el JSON es **desconocido**, no cero. Codex, por ejemplo, no informa del modelo ni del coste.
- `totals` agrupa los turnos por vendor, cuenta y modelo, sin mezclarlos. Un total de tokens desaparece si algún turno del grupo no lo informó. El contexto no se suma nunca. El coste suma el último importe acumulado de cada sesión del proveedor. Al reanudar la misma sesión en otro proceso, solo cuenta el último importe. Si el proveedor no identifica la sesión, se conserva un importe por proceso. El total se omite si hay más de una moneda.
- Poimen no estima nada ni lee archivos o historiales del proveedor: solo guarda lo que el agente manda en la conversación. Repetir o recuperar un evento no suma dos veces.
- Se muestran los últimos 100 turnos; `omitted` cuenta los anteriores, que sí entran en los totales. Los datos se borran con el hilo.

## Cerrar y borrar

`close T` detiene el proceso del agente. El texto se conserva, pero el agente olvida la conversación. `delete T --yes` borra la conversación para siempre; antes hay que cerrar el agente.

## Salida

Cada comando escribe JSON y usa los códigos `0`, `1` y `2` del [contrato de la CLI](README.md#contrato-de-salida-de-la-cli-json). Los caracteres que tu terminal podría obedecer salen como `\u…`, sin perder nada. `jq -r` los restaura: no lo uses con texto del agente si lo vas a ver en la terminal.

## Delegar una revisión del chat

El operador local elige una máquina de la malla y un perfil de proveedor de terminal con entrega de instrucciones. El destino debe tener ese perfil disponible y haber dado al origen cuota para una sesión de 256 MiB. El rol conserva el límite de permisos más estricto y la tarea se declara de solo lectura. Un perfil debe identificar una sola cuenta si la política exige distinguir cuentas. El daemon no inspecciona las credenciales del proveedor.

Busca el turno y el número de cada evento de texto en `poimen thread read "$HILO"`. Usa el ID completo del destino de `poimen mesh fleet --json`. Por ejemplo, para compartir el evento 3 y dos archivos de la carpeta del hilo, dejando el segundo para más tarde, prepara la selección en la entrada estándar.

```sh
poimen thread context preview "$HILO" <<EOF_SELECTION
{
  "turn": "$TURNO",
  "machine": "$DESTINO",
  "provider": "claude",
  "role": "tester",
  "ttl_ms": 600000,
  "objective": "Revisa los casos de prueba de esta función.",
  "messages": [3],
  "decisions": ["Mantener la API pública."],
  "files": ["src/lib.rs", "tests/cases.rs"],
  "deferred": ["files/tests/cases.rs"]
}
EOF_SELECTION
```

Revisa `context.scope` y `context.manifest`. Confirma el destino, el perfil, el turno, la revisión, el commit y los nombres, tamaños y sumas SHA-256. `dirty` indica qué archivos elegidos tenían cambios locales. Se comparte su contenido completo en ese momento. Las ediciones posteriores no lo cambian. Para una tarea de conversación puedes omitir `files`. Cada referencia en `messages` señala un evento `item_text` de usuario o agente. Un mensaje largo puede ocupar varios eventos. También puedes indicar los UUID de adjuntos de texto del hilo en `attachments` o pegar hasta 2048 bytes en `terminal_excerpt`. Nunca se lee automáticamente el historial del terminal.

Usa `context.scope.attempt` como `INTENTO` y `context.confirm` como `CONFIRMACION`. La aprobación intenta iniciar el agente una sola vez.

```sh
poimen thread context approve "$HILO" "$INTENTO" "$CONFIRMACION"
poimen thread context status "$HILO" "$INTENTO"
poimen thread context fetch "$HILO" "$INTENTO" files/tests/cases.rs
poimen thread context revoke "$HILO" "$INTENTO"
```

`fetch` sirve durante la ejecución y solo para una referencia diferida del manifiesto. Cualquier ampliación, cambio de destino, perfil, revisión o intento exige otra vista previa y aprobación. Si se pierde la respuesta de inicio, consulta el estado del mismo intento antes de delegar otra vez. Un destino antiguo responde con incompatibilidad antes del inicio. Se conserva la delegación ordinaria sin contexto.

El daemon recoge el recibo aunque cierres el cliente. En `:chat` y `thread read` aparece el mismo aviso con la tarea, máquina, perfil, intento, turno de origen, revisión inicial y actual y referencia verificada de salida. Si los cambios necesitan revisión verás `review required`. El resultado no aplica parches. El aviso solo comparte la referencia y su digest. El contenido del terminal queda fuera del chat.

### Alcance y retirada

Se admiten hasta 32 elementos, 2 MiB por selección, 512 KiB por archivo o adjunto de texto, 8192 bytes de objetivo y una hora desde la vista previa. Revisa cada entrada antes de aprobarla. Los filtros de rutas y patrones de credenciales conocidas no detectan todos los secretos incrustados en texto arbitrario.

La malla autentica y cifra el transporte. Los datos se guardan en SQLite y directorios privados del usuario, sin cifrado adicional en disco. El destino reserva hasta 8 MiB de entradas por origen, espacio y perfil, y 64 MiB en total. La caché deduplica por digest en ese ámbito. `transferred_bytes` cuenta los bytes de contenido servidos, incluidos reintentos, sin contar metadatos.

Al revocar se cortan las lecturas en origen y se avisa al destino. El destino vuelve a consultar al origen, incluso para usar una copia en caché. La caducidad local y la limpieza funcionan sin conexión y se reanudan tras reiniciar. La retirada elimina archivos administrados y bloques sin referencias. No detiene procesos, no garantiza borrado físico y no recupera lo que un proceso, proveedor, copia de seguridad u otro programa del mismo usuario ya haya leído o exportado.
