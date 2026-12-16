//! Detection et demarrage de Docker Desktop.

use crate::exec::CREATE_NO_WINDOW;
use std::io::Read;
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
