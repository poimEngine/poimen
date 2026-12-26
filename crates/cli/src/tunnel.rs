//! `poimen mesh tunnel`: a relay for your own machines that needs no public address, domain or open
//! port. It runs `iroh-relay` on this machine's loopback and `cloudflared` publishes it at a
//! temporary https address. Both are programs the user installed; both end with this command.
//!
//! Cloudflare carries the traffic but does not decide who gets in: the relay only serves the ids
//! in its list, and what passes is already encrypted between the machines.
use crate::client::DaemonClient;
use poimen_protocol::{RequestBody, ResponseBody};
use std::fs::{self, File};
use std::io;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener, ToSocketAddrs, UdpSocket};
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

const RELAY: (&str, &str) = (
    "iroh-relay",
    "cargo install iroh-relay --version =1.7.0 --features server",
);
const TUNNEL: (&str, &str) = (
    "cloudflared",
    "https://developers.cloudflare.com/tunnel/downloads/",
);
/// How long Cloudflare may take to hand out an address.
const ADDRESS_TIMEOUT: Duration = Duration::from_secs(40);
/// How long its name may take to exist after that (between 27 and 75 s were seen).
const NAME_TIMEOUT: Duration = Duration::from_secs(180);
/// Cloudflare's own name server. It is asked directly, because any other remembers "no such name"
/// for a minute when it is asked too early, this machine's and the other machines' included.
const NAME_SERVER: &str = "kevin.ns.cloudflare.com:53";

/// A program that is stopped when this goes away.
struct Owned {
    child: Child,
    name: &'static str,
    log: PathBuf,
}

impl Owned {
    fn start(
        (name, install): (&'static str, &str),
        args: &[&str],
        home: &Path,
    ) -> Result<Self, String> {
        let log = home.join(format!("{name}.log"));
        let out = File::create(&log).map_err(|e| e.to_string())?;
        // A clean environment and home: the user's own cloudflared settings would turn a temporary
        // tunnel into something else.
        let mut command = Command::new(name);
        command
            .args(args)
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", home)
            .stdin(Stdio::null())
            .stdout(out.try_clone().map_err(|e| e.to_string())?)
            .stderr(out);
        let child = poimen_local::stop::ends_with_us(&mut command)
            .spawn()
            .map_err(|e| match e.kind() {
                io::ErrorKind::NotFound => format!("{name} is not installed: {install}"),
                _ => format!("cannot start {name}: {e}"),
            })?;
        Ok(Self { child, name, log })
    }

    /// An error with its last words, once it has ended by itself.
    fn check(&mut self) -> Result<(), String> {
        match self.child.try_wait().map_err(|e| e.to_string())? {
            None => Ok(()),
            Some(status) => {
                let said = fs::read(&self.log).unwrap_or_default();
                let said = String::from_utf8_lossy(&said);
                let mut last: Vec<&str> = said.lines().rev().take(5).collect();
                last.reverse();
                Err(format!(
                    "{} ended ({status}):\n{}",
                    self.name,
                    last.join("\n")
                ))
            }
        }
    }
}

impl Drop for Owned {
    fn drop(&mut self) {
        // SIGKILL: neither keeps anything, and a tunnel must not outlive its relay.
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// The private folder of one run.
struct Folder(PathBuf);

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn is_machine_id(id: &str) -> bool {
    id.len() == 64
        && id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// The address in what `cloudflared` prints.
fn address(log: &str) -> Option<&str> {
    log.split_whitespace().find(|word| {
        word.strip_prefix("https://")
            .and_then(|host| host.strip_suffix(".trycloudflare.com"))
            .is_some_and(|name| {
                name != "api"
                    && !name.is_empty()
                    && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
            })
    })
}

fn relay_config(port: u16, url: &str, ids: &[String]) -> String {
    let list: String = ids.iter().map(|id| format!("  \"{id}\",\n")).collect();
    format!(
        "enable_relay = true\nhttp_bind_addr = \"127.0.0.1:{port}\"\n\
         enable_quic_addr_discovery = false\nenable_metrics = false\n\
         relay_urls = [\"{url}/\"]\n\n[access]\nallowlist = [\n{list}]\n"
    )
}

/// Whether `server` knows an address for `host`. No answer counts as no.
fn published(server: SocketAddr, host: &str) -> bool {
    let ask = || -> io::Result<bool> {
        let any: SocketAddr = match server.is_ipv4() {
            true => (Ipv4Addr::UNSPECIFIED, 0).into(),
            false => (Ipv6Addr::UNSPECIFIED, 0).into(),
        };
        let socket = UdpSocket::bind(any)?;
        socket.connect(server)?;
        socket.set_read_timeout(Some(Duration::from_secs(1)))?;
        // One question: id 1, recursion not wanted, type A, class IN.
        let mut query = vec![0, 1, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0];
        for label in host.split('.') {
            query.push(label.len() as u8);
            query.extend(label.bytes());
        }
        query.extend([0, 0, 1, 0, 1]);
        socket.send(&query)?;
        let mut answer = [0; 512];
        let n = socket.recv(&mut answer)?;
        // The same id, no error, and at least one answer.
        Ok(n >= 12 && answer[..2] == query[..2] && answer[3] & 15 == 0 && answer[6..8] != [0, 0])
    };
    ask().unwrap_or(false)
}

/// Wait `time`, or until asked to stop: then `false`.
fn pause(stop: &Receiver<()>, time: Duration) -> bool {
    matches!(stop.recv_timeout(time), Err(RecvTimeoutError::Timeout))
}

/// `poimen mesh tunnel [--allow ID]...`, with `me` as this machine's id.
pub fn run(runtime_dir: &Path, me: String, allow: Vec<String>) -> Result<(), String> {
    if let Some(bad) = allow.iter().find(|id| !is_machine_id(id)) {
        return Err(format!(
            "{bad:?} is not a machine id: run `poimen mesh id` on that machine"
        ));
    }
    let stop = poimen_local::stop::stop_requests().map_err(|e| e.to_string())?;
    let members = DaemonClient::connect(runtime_dir)
        .ok()
        .and_then(|mut c| c.call(RequestBody::MeshStatus).ok());
    let mut ids = vec![me];
    if let Some(ResponseBody::MeshNetwork { members, .. }) = members {
        ids.extend(members);
    }
    ids.extend(allow);
    ids.sort();
    ids.dedup();

    let folder = Folder(
        poimen_daemon::default_key_path()
            .map_err(|e| e.to_string())?
            .with_file_name(format!("tunnel-{}", std::process::id())),
    );
    let _ = fs::remove_dir_all(&folder.0);
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&folder.0)
        .map_err(|e| e.to_string())?;
    let home = &folder.0;
    // The relay must know its address and the tunnel its port, so the port is chosen first.
    let port = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .and_then(|l| l.local_addr())
        .map_err(|e| e.to_string())?
        .port();

    println!("asking Cloudflare for a temporary address...");
    let mut tunnel = Owned::start(
        TUNNEL,
        &[
            "tunnel",
            "--no-autoupdate",
            "--url",
            &format!("http://127.0.0.1:{port}"),
        ],
        home,
    )?;
    let deadline = Instant::now() + ADDRESS_TIMEOUT;
    let url = loop {
        tunnel.check()?;
        let said = fs::read(&tunnel.log).unwrap_or_default();
        if let Some(url) = address(&String::from_utf8_lossy(&said)) {
            break url.to_owned();
        }
        if Instant::now() >= deadline {
            return Err("Cloudflare gave no address in 40 s: check the connection".into());
        }
        if !pause(&stop, Duration::from_millis(200)) {
            return Ok(());
        }
    };
    let config = home.join("relay.toml");
    fs::write(&config, relay_config(port, &url, &ids)).map_err(|e| e.to_string())?;
    let mut relay = Owned::start(
        RELAY,
        &["--config-path", &config.display().to_string()],
        home,
    )?;

    println!("waiting for the address to exist (it can take more than a minute)...");
    // The tests put a name server of their own here.
    let server = std::env::var("POIMEN_TUNNEL_DNS").unwrap_or_else(|_| NAME_SERVER.into());
    let server = server.to_socket_addrs().ok().and_then(|mut a| a.next());
    let host = url.trim_start_matches("https://");
    let deadline = Instant::now() + NAME_TIMEOUT;
    let mut told = false;
    loop {
        let exists = !told && server.is_some_and(|s| published(s, host));
        if !told && (exists || Instant::now() >= deadline) {
            told = true;
            if !exists {
                println!(
                    "could not confirm that the address exists yet: if a machine does not connect, \
                     wait a minute and restart its daemon"
                );
            }
            println!(
                "relay ready for {} machine(s): {url}\n\n\
                 on each of them, this one included:\n  poimen mesh enable --relay {url}\n\
                 then restart the daemon there; its terminals keep running\n\n\
                 the address is temporary: it changes the next time this command runs\n\
                 only the machines in the list get in; add one with --allow ID (poimen mesh id)\n\
                 Ctrl-C closes the relay and the tunnel",
                ids.len()
            );
        }
        if !pause(&stop, Duration::from_millis(500)) {
            println!("relay and tunnel closed");
            return Ok(());
        }
        if let Err(why) = tunnel.check().and_then(|()| relay.check()) {
            // Ctrl-C reaches them as well, and they may be quicker.
            return match pause(&stop, Duration::from_millis(300)) {
                true => Err(why),
                false => Ok(()),
            };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_address_of_the_tunnel_is_taken_from_the_log() {
        let log = "INF Requesting new quick Tunnel on trycloudflare.com...\n\
                   ERR failed Post https://api.trycloudflare.com/tunnel https://api.trycloudflare.com\n\
                   INF |  https://one-two-3.trycloudflare.com                      |\n";
        assert_eq!(address(log), Some("https://one-two-3.trycloudflare.com"));
        for bad in [
            "",
            "https://.trycloudflare.com",
            "https://a\"b.trycloudflare.com",
            "https://a.b.trycloudflare.com",
            "http://a.trycloudflare.com",
            "https://a.trycloudflare.com.evil.example",
        ] {
            assert_eq!(address(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn a_name_exists_only_when_the_server_gives_an_address() {
        let server = UdpSocket::bind("127.0.0.1:0").unwrap();
        let at = server.local_addr().unwrap();
        let replies: [&[u8]; 4] = [
            &[0, 1, 0x84, 3, 0, 1, 0, 0, 0, 1, 0, 0], // no such name
            &[0, 1, 0x84, 0, 0, 1, 0, 0, 0, 0, 0, 0], // the name, without an address
            &[0, 1, 0x84],
            &[0, 1, 0x84, 0, 0, 1, 0, 2, 0, 0, 0, 0],
        ];
        let answering = std::thread::spawn(move || {
            let mut asked = [0; 512];
            for reply in replies {
                let (n, from) = server.recv_from(&mut asked).unwrap();
                assert_eq!(&asked[12..n], b"\x03one\x04test\0\0\x01\0\x01");
                server.send_to(reply, from).unwrap();
            }
        });
        let got: Vec<bool> = (0..4).map(|_| published(at, "one.test")).collect();
        assert_eq!(got, [false, false, false, true]);
        answering.join().unwrap();
        assert!(!published(at, "one.test"), "nobody answers");
    }

    #[test]
    fn a_machine_id_is_64_lowercase_hex_digits() {
        assert!(is_machine_id(&"0a".repeat(32)));
        for bad in ["", "ab", &"0A".repeat(32), &"\"\n".repeat(32)] {
            assert!(!is_machine_id(bad), "{bad:?}");
        }
    }
}
