# Relay propio para el enlace entre equipos

Dos equipos sin IP pública se conectan por un **relay** y, si la red lo permite, pasan a hablarse directamente. El relay solo reenvía paquetes ya cifrados de extremo a extremo (QUIC con TLS 1.3 entre las claves de los equipos): ve las direcciones de red de los equipos, sus ids y cuánto tráfico mueven, no el contenido. Tampoco puede hacerse pasar por un equipo, porque cada equipo comprueba la clave del otro.

## Política de Poimen

- **Apagado por defecto.** Sin `[mesh] enabled = true` no hay red, hilo, clave ni conexión.
- **Sin relay por defecto.** Con `relays = []` solo funcionan las direcciones directas (LAN, un puerto abierto). Poimen no trae ningún relay público escrito.
- **El relay público de n0 es solo para pruebas**: lo opera otra persona, no ofrece garantía de servicio y limita el tráfico. Si lo pones en `relays`, el daemon avisa al arrancar. Para uso real, un relay propio.
- **Sin descubrimiento público ni DHT.** El enlace no publica el id del equipo en servidores DNS ni en una DHT. Las direcciones viajan en la invitación y por el propio plano de control (cada miembro anuncia sus relays y direcciones a los demás).
- **Lo que ve el relay**: direcciones IP de los equipos, sus ids y el volumen de tráfico; no el contenido.

## Montar un relay

Necesitas una máquina con IP pública y un nombre de dominio que apunte a ella. Cualquier VPS pequeño basta: el relay solo reenvía.

```bash
cargo install iroh-relay --version =1.7.0 --features server   # instala el binario `iroh-relay`
```

Archivo `relay.toml` (sustituye `relay.ejemplo.com` y el correo):

```toml
enable_relay = true
http_bind_addr = "[::]:80"
enable_quic_addr_discovery = true     # ayuda a perforar el NAT: informa de la dirección vista

[tls]
https_bind_addr = "[::]:443"
quic_bind_addr  = "[::]:7842"         # UDP, descubrimiento de dirección
hostname = "relay.ejemplo.com"
cert_mode = "LetsEncrypt"
contact = "tu-correo@ejemplo.com"
prod_tls = true
cert_dir = "/var/lib/iroh-relay"

# Solo tus equipos pueden usar el relay. Añade el id de cada equipo (`poimen mesh id`).
[access]
allowlist = [
  "<id del equipo 1, 64 caracteres hexadecimales>",
  "<id del equipo 2>",
]
```

```bash
iroh-relay --config-path relay.toml
```

Abre en el cortafuegos TCP 80 y 443 y UDP 7842 (el puerto de `quic_bind_addr`). Sin la lista `[access]`, cualquiera que conozca la URL puede usar tu relay y gastar tu ancho de banda: ponla. Cuando añades un equipo a la red, añade también su id a la lista (hoy es manual).

## Usarlo desde Poimen

En el archivo de usuario de **cada** equipo:

```toml
[mesh]
enabled = true
relays = ["https://relay.ejemplo.com"]
```

Reinicia el daemon. El mismo relay en todos los equipos es lo más sencillo: cada uno lo anuncia a los demás.

## Si un equipo cambia de relay

Cada miembro anuncia a los demás sus relays y direcciones al arrancar y cada minuto (mensaje `route`). Si un equipo pasa a otro relay y reinicia el daemon, sus pares lo encuentran en el nuevo relay a partir del siguiente anuncio, sin tocar su configuración. Solo se hace caso a los anuncios de los miembros de la red, con un máximo de 4 relays y 8 direcciones.

Limitación: la sustitución del relay con un corte real entre dos relays está probada en la simulación del laboratorio (EXP-0005, unos 42 s de recuperación con dos relays), no con dos relays reales y daemons de Poimen.
