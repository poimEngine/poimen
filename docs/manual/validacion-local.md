# Validar una compilación local de Poimen

El primer destino es Linux x86-64 con glibc. Desde la raíz de un clon limpio, con Rustup, Python 3, `ps` de procps y `/bin/sh`, ejecuta los controles en orden. El archivo `rust-toolchain.toml` fija Rust 1.96.1, Clippy y rustfmt. Evita redirigir el informe dentro del repositorio porque aparecerá como un cambio local.

```bash
set -e
rustup show active-toolchain
cargo metadata --locked --format-version 1 >/dev/null
python3 scripts/check-deps.py
cargo fmt --all -- --check
cargo clippy --workspace --locked --all-targets -- -D warnings
python3 -B -m unittest discover -s tests -p test_baseline.py
informe=$(mktemp)
echo "$informe"
python3 -B scripts/baseline.py > "$informe"
python3 -m json.tool "$informe"
```

El programa comprueba primero los sockets Unix y el acceso a un PTY. Ejecuta `cargo test --workspace --locked`, compila `poimen` en release y obtiene la ruta de Cargo. Los diagnósticos van a stderr. El JSON contiene el commit, la marca `dirty`, la huella SHA-256 del ejecutable, el entorno, los resultados y lo pendiente. En CI se guarda en el resumen de la ejecución.

| Salida | Lectura |
| --- | --- |
| 0 · `passed` | Se completaron las pruebas y cinco rondas válidas. Revisa `goals` por separado. |
| 1 · `failed` | Consulta `stage` y `error`. Investiga el fallo, incluso si es un permiso denegado después de la comprobación inicial. Una suite vacía o con pruebas ignoradas queda incompleta. |
| 2 · `blocked_permissions` o `unsupported_target` | No hay evidencia de aprobación. Usa un host habilitado o la matriz nativa correspondiente. Conserva el informe del bloqueo. |

## Qué mide cada ronda

1. Crea un directorio temporal privado con configuración, estado y runtime propios. Arranca seis shells que esperan a seis procesos `sleep` de hasta 90 segundos. Cada shell imprime un marcador único.
2. Guarda PID de holder y shell y texto visible de cada panel. Mata exclusivamente el daemon de la ronda, inicia otro y compara los seis pares de PID y las seis pantallas. Ejecuta `attach` en la primera sesión.
3. Tras cinco ecos de calentamiento toma una muestra RSS por grupo y mide 30 ecos con reloj monotónico. El intervalo va desde la escritura en el cliente persistente hasta observar el mismo marcador por el PTY. Incluye el cliente y las tuberías. Los percentiles usan rango más próximo. Las shells están en `wait`, por lo que la medición excluye ejecutar un comando o un modelo.
4. Desconecta, ordena `stop` en las seis sesiones y espera hasta cinco segundos. Cualquier PID vivo entre los 18 registrados invalida la ronda. El alcance se limita a este árbol conocido, sin contar zombis. Si falla el daemon, la carga expira por sí sola.

## Cómo comparar

Compara las cinco rondas en el mismo hardware y sin otras cargas. Publica el JSON de cada revisión con `dirty=false`. La suma RSS incluye cliente, daemon, holders, shells y descendientes. Puede contar páginas compartidas varias veces. Es una muestra tras el calentamiento, sin medir pico ni ahorro de RAM. Las metas son hasta 118,66 MiB y P95 de eco por debajo de 0,5 ms en cada ronda. El cumplimiento de cada meta se informa aparte de la integridad del ensayo.

Quedan fuera la certificación de macOS y musl, la comparación de políticas, la pérdida de un holder, el reinicio del host y los contratos futuros de red y protocolo v2. Para volver a la referencia anterior basta con usar su checkout y su toolchain. El ensayo no instala ni reemplaza el binario de usuario.
