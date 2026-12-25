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

## Sin dominio: tu propia CA

Si no tienes un dominio con https, el relay puede usar un certificado que firmes tú. Crea una CA y un certificado del servidor que lleve la IP del relay en `subjectAltName` (por ejemplo `IP:203.0.113.7`), y usa `cert_mode = "Manual"` en el relay:

```toml
[tls]
https_bind_addr = "[::]:443"
cert_mode = "Manual"
manual_cert_path = "/etc/iroh-relay/server.crt"
manual_key_path  = "/etc/iroh-relay/server.key"
```

En **cada** equipo, copia `ca.pem` (solo el certificado de la CA, nunca su clave) y dile a Poimen que confíe en él para los relays:

```toml
[mesh]
enabled = true
relays = ["https://203.0.113.7"]
relay_ca = "/home/tu-usuario/relay-ca.pem"   # ruta absoluta; solo en el archivo de usuario
```

- La CA se acepta **además** de las públicas y **solo para relays**; no afecta a nada más. Máximo 8 certificados y 64 KiB. Si el archivo falta o no sirve, el enlace no arranca y el daemon dice por qué.
- Quien tenga la clave de esa CA podría hacerse pasar por tu relay. Eso no le da acceso al contenido (va cifrado de extremo a extremo entre los equipos), pero sí a los metadatos que ve cualquier relay. Guarda la clave de la CA fuera de los equipos, o usa el propio certificado del servidor como `relay_ca`.
- Sin `relay_ca` el cliente rechaza el certificado (en el relay se ve `UnknownCA`).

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

Limitación: la sustitución del relay con un corte real entre dos relays está probada en la simulación del laboratorio (EXP-0005, unos 42 s de recuperación con dos relays). Con dos relays reales con TLS (`relay_ca`) y dos daemons de Poimen en una misma máquina se comprobó que un equipo que pasa de un relay a otro vuelve a verse `online`, pero ahí los equipos se hablan por ruta directa: el camino por relay y el corte real entre redes distintas siguen sin probarse.
