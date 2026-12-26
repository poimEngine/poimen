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

## Sin IP pública: un túnel de Cloudflare

`poimen mesh tunnel` arranca un relay en tu propio equipo y lo publica en una dirección `https://` temporal de Cloudflare. No necesitas servidor, dominio, cuenta ni puertos abiertos.

Instala una vez, solo en el equipo que hará de relay (A):

```bash
cargo install iroh-relay --version =1.7.0 --features server
# y cloudflared: https://developers.cloudflare.com/tunnel/downloads/
```

**Conectar B por primera vez**

```bash
poimen mesh id                          # en B: copia su id
poimen mesh tunnel --allow <id-de-B>    # en A: déjalo abierto; muestra la dirección cuando ya existe (puede tardar más de un minuto)
poimen mesh enable --relay <dirección>  # en A (otro terminal) y en B; reinicia el daemon en los dos
poimen mesh create casa                 # en A, si aún no tienes red
poimen mesh invite <id-de-B>            # en A
poimen mesh join poimen-invite-1:...    # en B
poimen mesh terminals <id-de-B> w1 write  # en A: deja a B usar los terminales de w1
```

En la TUI de B, abre el terminal desde la sidebar o con `Ctrl+\` y `:remote <id-de-A> s1 write`.

- **Quién entra:** este equipo, los miembros de tu red y los que añadas con `--allow`. El relay rechaza a los demás aunque conozcan la dirección. La lista se fija al arrancar: para añadir otro equipo, vuelve a ejecutarlo.
- **La dirección es temporal:** cambia cada vez que ejecutas el comando y hay que repetir `mesh enable --relay` en cada equipo. `mesh enable --relay` sustituye los relays que hubiera; si ya usas uno, pásalo también con otro `--relay`. Cloudflare ofrece estos túneles para pruebas, sin garantía de servicio.
- **Al cerrar:** Ctrl-C o cerrar el terminal detiene el relay y el túnel. Si uno de los dos falla, se cierra el otro y verás por qué. En macOS, un `kill -9` a `poimen` los deja abiertos.
- **Qué ve Cloudflare:** direcciones, ids, horarios y volumen. El contenido va cifrado entre los equipos.
- **Velocidad:** cada tecla cruza el túnel dos veces, así que es más lento que una conexión directa. El túnel no lleva UDP, y por eso los equipos encontrarán menos rutas directas.
- Usa la configuración limpia de `cloudflared`: no lee ni cambia la tuya.

## Usarlo desde Poimen

En el archivo de usuario de **cada** equipo:

```toml
[mesh]
enabled = true
relays = ["https://relay.ejemplo.com"]
```

Reinicia el daemon. El mismo relay en todos los equipos es lo más sencillo: cada uno lo anuncia a los demás.

## Si un equipo cambia de relay

Cada miembro anuncia a los demás sus relays y direcciones al unirse, al arrancar y cada minuto (mensaje `route`), y guarda en disco las últimas rutas anunciadas por cada par (y los relays de la invitación). Solo se hace caso a los anuncios de los miembros de la red, con un máximo de 4 relays `https://` y 8 direcciones por par; al dar de baja un miembro, sus rutas guardadas se borran.

Si cambias `[mesh] relays` en un equipo y reinicias su daemon mientras el relay antiguo donde están los demás sigue vivo, el equipo vuelve a buscarlos en los relays recordados para entregarles su nuevo anuncio `route` (#426). Sigue siendo recomendable **añadir el relay nuevo antes de quitar el viejo** (`relays = ["https://viejo", "https://nuevo"]`) si vas a apagar el relay antiguo de inmediato, porque si ambos equipos pierden el único relay común a la vez no podrán avisarse hasta compartir uno.

Probado en un clúster con dos relays reales con TLS (`relay_ca`), dos equipos que **solo** podían hablarse por el relay (una `NetworkPolicy` lo imponía) y `poimen` de `main`:

- La red se formó, los equipos se vieron `online` con la vía `relay`, y `mesh ssh` funcionó por el relay: 16 MiB íntegros en cada sentido (unos 0,7 s cada uno, con el arranque de `ssh`) y un corte de 90 ms al quitar el permiso.
- Con los dos relays anunciados, al parar el relay 1 el otro equipo volvió a recibir señales frescas por el relay 2 unos 44 s después (cerca de los 42 s de la simulación del laboratorio, EXP-0005), y `mesh ssh` funcionó con el relay 1 caído.
- La persistencia y restauración de rutas actualizadas tras reiniciar ambos extremos se verificó en pruebas automatizadas (local); falta repetir la prueba en clúster del cambio directo de relay con `NetworkPolicy` y probar NAT simétrico real.
