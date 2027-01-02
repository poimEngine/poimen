# Elegir máquina y esperar capacidad

Usa `poimen mesh capacity` para **tareas nuevas**. El daemon de origen conserva la solicitud y el destino vuelve a comprobar sus recursos antes de arrancar. Las sesiones abiertas siguen en su máquina. Para calcular una hipótesis manual sigue disponible `poimen mesh propose --memory-mib 2048 --quota ID=1024 --json`. La salida indica `estimate: true`. Un valor de `--quota` de esa propuesta nunca concede ejecución.

## Ejemplo con tres equipos

Empareja A con B y C. Consulta los identificadores completos con `poimen mesh id`. En B ejecuta `poimen mesh quota ID_DE_A 1024 1` y en C `poimen mesh quota ID_DE_A 3072 1`. Para retirar la oferta usa `poimen mesh quota ID_DE_A off`. Cada equipo necesita el proveedor y el rol solicitados. Sustituye los marcadores por los identificadores reales en el archivo de usuario de A, normalmente `~/.config/poimen/config.toml`.

```toml
schema_version = 1

[autonomy.workers]
enabled = true
allowed_hosts = ["local", "ID_DE_B", "ID_DE_C"]
allowed_providers = ["claude"]
max_transfer_bytes = 8192
max_duration_secs = 600
max_concurrent = 2

[autonomy.workers.pressure]
high_percent = 80
recovery_percent = 70
```

El bloque `pressure` activa la política. Sin él se requiere aprobación. El proyecto no puede habilitar esta opción. Si desactivas la política, las próximas evaluaciones deniegan nuevas asignaciones. Un límite de coste obligatorio con coste desconocido requiere aprobación. El texto de la tarea cuenta para el límite de transferencia remota. Evita secretos en el texto y en la línea de comandos. Las comprobaciones de patrones son parciales. Este flujo recibe una instrucción de hasta 8 KiB y usa un directorio privado, con rol de solo lectura, sin delegación adicional y con proveedor fijo. Las solicitudes de contexto con revisión, archivos o autorizaciones por intento usan su propio flujo y requieren nueva aprobación si cambia el destino.

Desde A, usa un espacio de trabajo existente y guarda el UUID antes de enviar. El ejemplo usa Bash.

```bash
id=$(uuidgen)
task=(w1 --name review --role tester --provider claude --policy workers
      --memory-mib 2048 --task 'Enumera los casos de prueba' --priority 3)
poimen mesh capacity preview "${task[@]}" --json
poimen mesh capacity preview "${task[@]}" --tui
poimen mesh capacity submit "${task[@]}" --request-id "$id" --json
poimen mesh capacity watch w1 "$id"
poimen mesh capacity show w1 "$id" --json
poimen mesh capacity cancel w1 "$id"
```

En la TUI, desplázate con las flechas, pulsa `c` y confirma con `y` para cancelar. `Esc` descarta la confirmación. `q` sale sin detener la tarea. Vuelve a abrir `watch` con el mismo espacio y UUID. Los paneles solo pueden consultar tareas de su propio espacio. Enviar o cancelar requiere el cliente del operador. Repetir exactamente la solicitud devuelve la misma tarea. Reutilizar la clave con otros argumentos falla.

## Cómo leer la decisión

El uso se calcula como `100 × (total − disponible) / total`, sin redondear. Se aplican los mínimos del host y de los límites y saldos de cada cgroup v2. Al llegar al 80 % se aparta la máquina local. Al bajar al 79 % continúa apartada hasta alcanzar el 70 %. Este estado sobrevive al reinicio. Si faltan mediciones, se excluye el equipo. Por debajo del umbral se prefiere la máquina local cuando cabe la demanda. Si no cabe o hay presión, se ordenan los destinos elegibles por mayor margen, menos sesiones del solicitante e ID estable.

Con A al 80 %, B con 6 GiB disponibles y solo 1 GiB de cuota, y C con 3 GiB utilizables, una demanda de 2 GiB elige C. B muestra `insufficient_margin` y −1024 MiB. C conserva 1024 MiB. Si C está lleno aparece `slots_full`. Libera una sesión o aumenta la cuota en C. Si aparece `stale_sample`, comprueba la conexión. `permission_required` pide al propietario del destino que revise la cuota. La edad de la muestra corresponde al momento de la última decisión.

El SDK ofrece `PoimenClient::capacity_task`. El daemon usa una consulta v1 por el canal de delegación autenticado. El latido público no cambia. La RAM utilizable en bytes es el mínimo de la cuota restante, el 85 % del presupuesto menos consumo gestionado y reservas, y la memoria disponible menos 256 MiB y las reservas sin consumir. El presupuesto base es el 70 % del total efectivo, limitado por `POIMEN_MEMORY_BUDGET_MIB`. La reserva consumida pasa al registro del holder. `slots` indica plazas restantes del solicitante remoto. Un cero medido difiere de `null` (desconocido). Se excluyen muestras de más de 30000 ms, versiones incompatibles y pares antiguos sin respuesta. El destino limita la consulta a una por segundo por par y 64 pares por segundo. Se consideran hasta 32 pares por evaluación. Se acepta `--cpu-millis` (1000 por CPU, paralelismo y cuota del contenedor) y `--disk-bytes` (espacio asignable en el directorio de ejecución). Son filtros de capacidad, sin reserva exclusiva de CPU ni disco. La respuesta solo indica si se cumple cada requisito consultado. La GPU carece de medición fiable, por lo que `--gpu` excluye al destino.

## Persistencia y recuperación

El origen conserva hasta 256 solicitudes pendientes en su base privada. La prioridad va de 0 a 9. Cada minuto en espera añade un nivel hasta 9 y los empates favorecen la tarea más antigua. Las notificaciones se agrupan. El controlador vuelve a medir, consultar cuotas y comprobar conexión con espera progresiva de hasta 20 segundos entre revisiones, además del tiempo de servicio de la cola.

| Estado | Acción |
|---|---|
| `waiting` | Espera capacidad. Si falla una preparación sin compromiso, la tarea vuelve aquí. |
| `approval_required` | Revisa la política del usuario, el coste o los permisos. Se vuelve a evaluar. |
| `denied` | Rechazo definitivo. Corrige la configuración y crea otra solicitud. |
| `reserved` | El destino mantiene una reserva temporal de 30 segundos. |
| `reconciling` | El origen consulta la misma asignación, intento y cerca hasta confirmar el resultado. Reconecta el destino y conserva el UUID. |
| `running` | Hay un holder confirmado. La duración solicitada es de 300 segundos por defecto y admite `--duration-secs`. Al vencer, el origen solicita la parada. |
| `cancel_pending` | El origen espera confirmación de parada. |
| `cancelled` | La cancelación quedó registrada. |
| `finished` | Se verificó el resultado y se confirmó su recepción. |

La respuesta conserva las últimas doce transiciones, la decisión y el identificador del resultado. No se envía un nuevo permiso de inicio tras perder un acuse. Un intento incierto sigue en reconciliación hasta obtener evidencia del destino.

## Validar la delegación con tres equipos (#493)

**Ensayo simulado (CI).** `crates/cli/tests/capacity/three_hosts.rs` levanta cuatro daemons en loopback: A (origen, presupuesto de 64 MiB y presión 80/70), B (cuota de 1024 MiB y una sesión), C (cuota de 3072 MiB y una sesión) y X (red activada, sin ser miembro). La demanda de 2 GiB se descuenta de `POIMEN_MEMORY_BUDGET_MIB` y no reserva memoria real. La prueba comprueba lo siguiente:

- X conoce los identificadores públicos, pero `mesh sessions` falla, recibe 0 bytes y no aparece como candidato. B y C no arrancan nada para X.
- A tiene cuota en B y C, pero no tiene permiso de lectura: no ve terminales. C tampoco ve los de A.
- `--provider codex` queda fuera de `allowed_providers`: C lo excluye con `provider_not_allowed`.
- La tarea de 2 GiB va a C. El origen queda excluido por memoria o presión y B por `insufficient_margin`. Con C ocupado, la segunda tarea espera con `slots_full`, también después de reiniciar A.
- Se libera el hueco y A se congela tras su compromiso y antes del acuse (`SIGSTOP`, estado `reconciling`). A reinicia y reenvía con el mismo UUID: la asignación no cambia, C registra dos arranques en total, sin duplicados, y no quedan reservas activas.

```sh
cargo build --locked -p poimen-netd --bin poimen-net
POIMEN_TEST_REVISION=$(git rev-parse HEAD) \
  cargo test --locked -p poimen-cli --test capacity -- three_hosts:: --nocapture
```

La línea `evidence {...}` recoge la revisión, la topología, la ruta (`transport`, `rtt_ms`), los controles, los tiempos de espera y desde la liberación hasta el arranque, los arranques por equipo, los duplicados y los bytes no autorizados. Usa `mode: simulated-loopback`. Las tareas simples no llevan contexto, así que los bytes en frío y en caliente y la revisión fijada se prueban en `scoped::`.

**Ensayo con tres equipos reales (validación de versión).** Sigue el [ejemplo con tres equipos](#ejemplo-con-tres-equipos) con `--memory-mib 2048`, B ofreciendo 1024 MiB y C 3072 MiB. Usa tareas y conversaciones sintéticas, nunca claves, invitaciones ni transcripciones reales.

1. Desde un cuarto equipo sin invitación, `poimen mesh sessions ID_DE_B` debe fallar.
2. Envía dos tareas con `poimen mesh capacity submit`. La primera va a C y la segunda espera con `slots_full`.
3. Reinicia el daemon de A, termina la tarea de C y comprueba con `poimen mesh capacity show` que la segunda arranca una sola vez.
4. Anota la revisión (`poimen --version` y SHA), la ruta de `poimen mesh fleet --json`, los tiempos y los arranques observados. Indica `mode: multi-host` para separar esta evidencia de la simulada.
