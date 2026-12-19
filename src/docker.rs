//! Detection et demarrage de Docker Desktop.

use crate::exec::CREATE_NO_WINDOW;
use std::io::Read;
use std::net::{TcpStream, ToSocketAddrs};
use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

/// Version du moteur Docker si celui-ci repond, sinon la raison.
pub fn check() -> Result<String, String> {
    let mut child = Command::new("docker")
        .args(["info", "--format", "{{.ServerVersion}}"])
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("Commande docker introuvable : {e}"))?;

    // `docker info` peut rester bloque pendant le demarrage du moteur.
    let deadline = Instant::now() + Duration::from_secs(15);
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break s,
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(100)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return Err("Docker ne répond pas (délai dépassé)".into());
            }
        }
    };
    let mut out = String::new();
    let mut err = String::new();
    if let Some(mut s) = child.stdout.take() {
        let _ = s.read_to_string(&mut out);
    }
    if let Some(mut s) = child.stderr.take() {
        let _ = s.read_to_string(&mut err);
    }
    let version = out.trim();
    if status.success() && !version.is_empty() {
        return Ok(version.to_string());
    }
    let reason = err
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("Le moteur Docker ne répond pas");
    Err(reason.to_string())
}

/// Le proxy accepte-t-il une connexion ? Non sans VPN : son nom est alors inconnu.
pub fn proxy_reachable(proxy: &str) -> bool {
    let Some(address) = proxy_address(proxy) else { return false };
    address.to_socket_addrs().is_ok_and(|mut found| {
        found.any(|a| TcpStream::connect_timeout(&a, Duration::from_secs(2)).is_ok())
    })
}

/// `http://user:mdp@hote:8080/` -> (`hote`, 8080) ; port 80 par defaut.
fn proxy_address(proxy: &str) -> Option<(String, u16)> {
    let rest = proxy.split_once("://").map_or(proxy, |(_, r)| r);
    let authority = rest.split('/').next()?;
    let host_port = authority.rsplit('@').next()?;
    let (host, port) = match host_port.rsplit_once(':') {
        Some((host, port)) => (host, port.parse().ok()?),
        None => (host_port, 80),
    };
    (!host.is_empty()).then(|| (host.to_string(), port))
}

/// Lance Docker Desktop puis attend que le moteur reponde.
pub fn start(desktop: &Path, timeout: Duration) -> Result<String, String> {
    if !desktop.is_file() {
        return Err(format!(
            "Docker Desktop introuvable : {} (modifiable dans deploy.toml, [docker] desktop_path)",
            desktop.display()
        ));
    }
    Command::new(desktop)
        .spawn()
        .map_err(|e| format!("Impossible de lancer Docker Desktop : {e}"))?;

    let start = Instant::now();
    loop {
        thread::sleep(Duration::from_secs(3));
        if let Ok(v) = check() {
            return Ok(v);
        }
        if start.elapsed() > timeout {
            return Err(format!(
                "Docker ne répond toujours pas après {} s",
                timeout.as_secs()
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proxy_addresses() {
        for (proxy, expected) in [
            ("http://proxy.exemple.local:8080/", Some(("proxy.exemple.local", 8080))),
            ("proxy.exemple.local:3128", Some(("proxy.exemple.local", 3128))),
            ("http://nom:mdp@proxy.exemple.local:8080", Some(("proxy.exemple.local", 8080))),
            ("http://proxy.exemple.local", Some(("proxy.exemple.local", 80))),
            ("http://proxy.exemple.local:port", None),
            ("", None),
        ] {
            assert_eq!(proxy_address(proxy), expected.map(|(h, p)| (h.to_string(), p)), "{proxy}");
        }
    }

    #[test]
    fn proxy_reachable_only_when_listening() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let proxy = format!("http://{}/", listener.local_addr().unwrap());
        assert!(proxy_reachable(&proxy));
        drop(listener);
        assert!(!proxy_reachable(&proxy));
    }
}
