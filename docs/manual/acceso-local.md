# Acceso local y configuración de confianza

El daemon y cada holder verifican el UID que informa el sistema operativo antes de interpretar una petición. La conexión también necesita la credencial privada del socket. El cliente comprueba a su vez la identidad del servidor antes de leer la credencial. Se usa `SO_PEERCRED` en Linux y `getpeereid` en macOS. Una shell con acceso libre a los archivos de la misma cuenta pertenece al ámbito de confianza local.

## Trabajar desde un panel

Una terminal externa autenticada permite administrar todos los espacios del usuario. En un panel que el daemon reconoce, `poimen list`, `poimen workspace list` y `poimen agent list` muestran su espacio. Las etiquetas y las páginas siguientes conservan ese límite. La inspección, la conexión, la desconexión, la parada y la consulta de accesos exigen una sesión del mismo espacio.

En una shell ordinaria, las sesiones que se crean sin especificar espacio heredan el del panel. Un agente registrado solicita hijos mediante `poimen agent coord delegate`. Para crear otro espacio o modificar las concesiones de acceso utiliza una terminal externa de confianza. Una sesión creada desde un panel no elige su nivel de reserva con `POIMEN_ROLE`: obtiene la reserva ordinaria. Solo una terminal externa, o un rol delegado con `poimen agent coord delegate`, usa el nivel que fija la configuración.

Este control se aplica a las operaciones del daemon según la sesión Unix que reconoce y, si un proceso ejecuta `setsid`, según los procesos padre que lo unen a la terminal. Un proceso que se separa por completo de su terminal, por ejemplo con una doble bifurcación, queda huérfano y el daemon lo trata como cliente externo. La cuenta y los procesos que puedan acceder a sus archivos siguen siendo de confianza. Utiliza cuentas separadas para cargas que necesiten aislamiento del sistema operativo.

## Si Poimen rechaza el arranque

Comprueba la ruta indicada, su propietario y si es un enlace. El directorio de ejecución y los de sesión deben ser directorios reales, del usuario, con modo `0700`. El daemon comprueba el primer nivel, `sessions/` y los archivos de cada sesión antes de recuperar procesos. El holder verifica su propio directorio antes de abrir la terminal. Se rechazan enlaces simbólicos en esas ubicaciones. Los sockets y archivos de credenciales usan el modo `0600`.

Si aparece un error, identifica primero la instancia y conserva los datos y procesos en curso. No reemplaces credenciales de un proceso activo. Si hace falta cambiar de ubicación, usa un directorio de ejecución nuevo y privado. Cada ruta personalizada tiene estado propio.

## Configuración

`poimen config check` comprueba TOML y el entorno limitado de Lua del usuario. `config init` y `config init --lua` crean archivos privados. La opción `--force` también exige un destino regular, sin enlaces y del usuario. El directorio `.poimen` del proyecto debe ser real. El proyecto puede reducir permisos, pero no conceder la capacidad de iniciar otros roles, habilitar la prioridad `lead`, elevar el techo de un rol existente o retirar su protección de lectura.

### Reserva de memoria por rol

Para iniciar `brain` con la reserva definida por el usuario, ejecuta `poimen spawn brain` desde una terminal externa de confianza. Con la configuración incluida, la reserva inicial de `brain` es 256 MiB. Desde una shell administrada, la creación ordinaria recibe 128 MiB aunque el proceso tenga `POIMEN_ROLE=brain`. La reserva sirve para decidir si cabe una sesión y puede diferir de su memoria residente.

El daemon reutiliza los niveles de reserva de los roles del usuario. En la siguiente solicitud de confianza comprueba los directorios, `config.toml` e `init.lua`. Si cambian el archivo, sus permisos o su versión, vuelve a validar la configuración. Si la lectura falla, descarta el nivel anterior y aplica la reserva de trabajador. El proyecto no puede elevar la prioridad.

## Verificación y retirada

```bash
cargo +1.96.1 test --locked -p poimen-local
cargo +1.96.1 test --locked -p poimen-daemon --test daemon_socket
cargo +1.96.1 test --locked -p poimen-holder --test holder_serve
cargo +1.96.1 test --locked -p poimen-config --test resolve --test lua
```

El caso de UID abre un par de sockets Unix y compara la identidad real del par con el UID esperado y con otro distinto. Los casos de enlaces conservan intacto el destino. Los de recarga mantienen la última configuración válida. Para retirar el cambio, conserva los directorios privados, cierra las sesiones de la versión afectada de forma ordenada y vuelve al binario compatible anterior. El protocolo local y el esquema de estado permanecen iguales.
