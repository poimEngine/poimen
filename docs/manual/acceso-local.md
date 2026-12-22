# Acceso local y configuración de confianza

El daemon y cada holder verifican el UID que informa el sistema operativo antes de interpretar una petición. La conexión también necesita la credencial privada del socket. El cliente comprueba a su vez la identidad del servidor antes de leer la credencial. Se usa `SO_PEERCRED` en Linux y `getpeereid` en macOS. Una shell con acceso libre a los archivos de la misma cuenta pertenece al ámbito de confianza local.

## Si Poimen rechaza el arranque

Comprueba la ruta indicada, su propietario y si es un enlace. El directorio de ejecución y los de sesión deben ser directorios reales, del usuario, con modo `0700`. El daemon comprueba el primer nivel, `sessions/` y los archivos de cada sesión antes de recuperar procesos. El holder verifica su propio directorio antes de abrir la terminal. Se rechazan enlaces simbólicos en esas ubicaciones. Los sockets y archivos de credenciales usan el modo `0600`.

Si aparece un error, identifica primero la instancia y conserva los datos y procesos en curso. No reemplaces credenciales de un proceso activo. Si hace falta cambiar de ubicación, usa un directorio de ejecución nuevo y privado. Cada ruta personalizada tiene estado propio.

## Configuración

`poimen config check` comprueba TOML y el entorno limitado de Lua del usuario. `config init` y `config init --lua` crean archivos privados. La opción `--force` también exige un destino regular, sin enlaces y del usuario. El directorio `.poimen` del proyecto debe ser real. El proyecto puede reducir permisos, pero no conceder la capacidad de iniciar otros roles, habilitar la prioridad `lead`, elevar el techo de un rol existente o retirar su protección de lectura.

## Verificación y retirada

```bash
cargo +1.96.1 test --locked -p poimen-local
cargo +1.96.1 test --locked -p poimen-daemon --test daemon_socket
cargo +1.96.1 test --locked -p poimen-holder --test holder_serve
cargo +1.96.1 test --locked -p poimen-config --test resolve --test lua
```

El caso de UID abre un par de sockets Unix y compara la identidad real del par con el UID esperado y con otro distinto. Los casos de enlaces conservan intacto el destino. Los de recarga mantienen la última configuración válida. Para retirar el cambio, conserva los directorios privados, cierra las sesiones de la versión afectada de forma ordenada y vuelve al binario compatible anterior. El protocolo local y el esquema de estado permanecen iguales.
