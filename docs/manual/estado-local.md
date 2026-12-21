# Estado local y recuperación

## Dónde está cada dato

| Directorio | Contenido |
| --- | --- |
| `$XDG_RUNTIME_DIR/poimen` | Socket del daemon, sockets de holders y metadatos de procesos bajo `sessions/`. |
| `${XDG_STATE_HOME:-$HOME/.local/state}/poimen` | `state.db` con buzón, solicitudes, agentes y esperas. `topology.json` conserva los contadores. `history/` reserva espacio para historial. `writer.lock` coordina el escritor y `state.ready` evita importar otra vez la base antigua si falta algún archivo. |
| `${XDG_CONFIG_HOME:-$HOME/.config}/poimen` | `config.toml`, `init.lua`, roles y skills del usuario. |

El directorio privado tiene modo `0700` y la base `0600`. Un `XDG_STATE_HOME` relativo activa el fallback. Una ruta de runtime distinta a la habitual (`--runtime-dir` o `POIMEN_RUNTIME_DIR`) mantiene una instancia separada bajo `instances/<ruta-absoluta-en-hex>` en el mismo directorio de estado. Reutiliza la misma ruta para volver a esa instancia.

## Primera actualización

1. Anota `poimen list` y `poimen inspect` para las sesiones importantes. Cierra de forma ordenada las que necesiten un holder incompatible. Detén el daemon anterior y conserva su runtime completo. Mantén la misma cuenta y las mismas rutas.
2. Inicia el nuevo ejecutable con `poimen daemon`. Si la TUI arranca el daemon, comprueba los datos desde otra terminal con el mismo entorno.
3. En el primer arranque, Poimen reserva al escritor e importa la base anterior por la API de copia de SQLite, incluidos los cambios confirmados en WAL. Compara tablas y filas y ejecuta `integrity_check`. Conserva `before-v1.db` de la base previa y publica el esquema 1 tras verificarlo. Los archivos antiguos del runtime se conservan. A partir de ese momento pueden quedar obsoletos.
4. Comprueba `poimen list`, `poimen agent list` y el buzón desde tu panel. Verifica la base de la instancia habitual en modo de solo lectura.

```bash
python3 - <<'PY'
import os, sqlite3
from pathlib import Path
base = Path(os.environ.get("XDG_STATE_HOME", ""))
if not base.is_absolute():
    base = Path.home() / ".local/state"
path = base / "poimen" / "state.db"
with sqlite3.connect(path.as_uri() + "?mode=ro", uri=True) as db:
    for key in ["user_version", "journal_mode", "integrity_check"]:
        print(key, db.execute("PRAGMA " + key).fetchone()[0])
PY
```

Los resultados esperados son `1`, `wal` y `ok`. El historial de mensajes sobrevive a la pérdida del runtime. La pantalla en vivo sigue dependiendo del holder. El volcado y la restauración del historial VT pertenecen a P04a y P04b.

## Fallos y retirada

Si otro proceso posee el bloqueo, identifica la instancia en uso. No borres el archivo de bloqueo. Ante disco lleno, esquema desconocido o fallo de integridad, detén el intento de actualización, preserva las dos ubicaciones y resuelve la causa. Si falla la importación antes de publicar, la próxima ejecución puede repetirla desde el origen.

Si se pierde un archivo duradero tras la activación, Poimen se detiene. Conserva el estado restante, incluidos `-wal` y `-shm`. Recupera la última copia consistente de la base y sus contadores en un directorio aislado y valida las filas e IDs antes de cambiar de instancia. Nunca copies un `state.db` abierto sin su WAL. Para retirar el cambio antes de nuevas escrituras, usa el ejecutable y el runtime anteriores. Si ya hay escrituras nuevas, exporta y reconcilia los datos con la versión de destino antes de volver. `before-v1.db` solo contiene el estado de la migración.

## Reproducir sin afectar al usuario

```bash
cargo +1.96.1 test --locked -p poimen-daemon sqlite_full_cannot_commit_a_partial_schema
cargo +1.96.1 test --locked -p poimen-cli --test durable_state -- --nocapture
```

Las pruebas requieren Python 3 con SQLite y sockets Unix habilitados. Usan directorios temporales, conservan abierto el WAL inicial, intentan un segundo escritor, simulan pérdida de runtime y verifican rechazo de un enlace simbólico, una versión desconocida y una copia obsoleta. La prueba de falta de espacio limita las páginas de una base en memoria.
