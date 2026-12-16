//! Suivi du backend sur le Pi, lance une fois un deploiement backend termine :
//! etat du conteneur, date de deploiement et logs Spring Boot en direct (`docker logs -f`).
//! Ne fait pas partie des etapes du deploiement.

use crate::ansi;
use crate::config::Config;
use crate::exec::{LogKind, LogLine, CREATE_NO_WINDOW};
use chrono::{DateTime, Datelike, Local};
use eframe::egui;
use std::io::{BufRead, BufReader};
use std::os::windows::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const MAX_LINES: usize = 20_000;

#[derive(Clone, PartialEq)]
pub enum Health {
    /// Premiere interrogation du Pi en cours.
    Connecting,
    Unreachable(String),
    /// Aucun conteneur de ce nom.
    Missing,
    /// Conteneur demarre, Spring Boot pas encore pret.
    Starting,
    /// "Started ... in N seconds" vu dans les logs.
    Up,
    /// Spring Boot a echoue au demarrage.
    Failed,
    /// Conteneur arrete, en boucle de redemarrage... (detail).
    Stopped(String),
}

impl Health {
    /// Etat transitoire (animation).
    pub fn busy(&self) -> bool {
        matches!(self, Self::Connecting | Self::Starting)
    }
}

enum Msg {
    Container { id: String, created: Option<DateTime<Local>>, started: Option<DateTime<Local>> },
    Health(Health),
    Log(LogLine),
}

/// Suivi en cours : l'UI lit ses champs, le thread de surveillance les alimente.
/// Arrete (et la connexion ssh coupee) quand il est libere.
pub struct Backend {
    pub container: String,
    pub health: Health,
    pub id: Option<String>,
    /// Creation du conteneur = heure du deploiement (`up --force-recreate`).
    pub created: Option<DateTime<Local>>,
    pub started: Option<DateTime<Local>>,
    /// Temps de demarrage annonce par Spring Boot ("Started ... in 37.012 seconds").
    pub startup: Option<Duration>,
    pub logs: Vec<LogLine>,
    rx: Receiver<Msg>,
    stop: Arc<AtomicBool>,
    child: Arc<Mutex<Option<Child>>>,
}

impl Backend {
    pub fn start(cfg: &Config, ctx: egui::Context) -> Self {
        let (tx, rx) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let child = Arc::new(Mutex::new(None));
        let monitor = Monitor {
            target: cfg.target(),
            container: cfg.backend.container.clone(),
            tx,
            ctx,
            stop: stop.clone(),
            child: child.clone(),
        };
        thread::spawn(move || {
            if crate::runner::demo_mode() {
                monitor.demo()
            } else {
                monitor.run()
            }
        });
        Self {
            container: cfg.backend.container.clone(),
            health: Health::Connecting,
            id: None,
            created: None,
            started: None,
            startup: None,
            logs: Vec::new(),
            rx,
            stop,
            child,
        }
    }

    /// Applique les messages du suivi. Renvoie true si Spring Boot vient de finir de demarrer.
    pub fn drain(&mut self) -> bool {
        let was_up = self.health == Health::Up;
        let msgs: Vec<Msg> = self.rx.try_iter().collect();
        for msg in msgs {
            match msg {
                Msg::Container { id, created, started } => {
                    if self.id.as_ref().is_some_and(|old| *old != id) {
                        self.logs.push(LogLine::new(
                            LogKind::Info,
                            format!("── Nouveau conteneur {} ──", short_id(&id)),
                        ));
                    }
                    self.id = Some(id);
                    self.created = created;
                    self.started = started;
                }
                Msg::Health(h) => {
                    if h == Health::Starting {
                        self.startup = None; // nouveau demarrage
                    }
                    self.health = h;
                }
                Msg::Log(line) => {
                    if is_started(&line.text) {
                        self.startup = startup_time(&line.text);
                    }
                    self.logs.push(line);
                }
            }
        }
        if self.logs.len() > MAX_LINES {
            let excess = self.logs.len() - MAX_LINES;
            self.logs.drain(..excess);
        }
        !was_up && self.health == Health::Up
    }

    /// "37 s", "1 min 05 s"
    pub fn startup_text(&self) -> Option<String> {
        let s = self.startup?.as_secs_f64().round() as u64;
        Some(if s < 60 { format!("{s} s") } else { format!("{} min {:02} s", s / 60, s % 60) })
    }

    pub fn status_text(&self) -> String {
        match &self.health {
            Health::Connecting => "connexion au Pi…".into(),
            Health::Unreachable(_) => "Pi injoignable".into(),
            Health::Missing => format!("conteneur {} absent", self.container),
            Health::Starting => {
                let since = self
                    .started
                    .and_then(|t| (Local::now() - t).to_std().ok())
                    .map(|d| format!("  {}", crate::exec::fmt_secs(d)))
                    .unwrap_or_default();
                format!("démarrage de Spring Boot{since}")
            }
            Health::Up => match self.startup_text() {
                Some(t) => format!("en ligne · démarré en {t}"),
                None => "en ligne".into(),
            },
            Health::Failed => "échec au démarrage".into(),
            Health::Stopped(s) => s.clone(),
        }
    }
}

impl Drop for Backend {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Ok(mut c) = self.child.lock()
            && let Some(c) = c.as_mut()
        {
            let _ = c.kill();
        }
    }
}

pub fn short_id(id: &str) -> &str {
    &id[..id.len().min(12)]
}

struct Info {
    id: String,
    status: String,
    /// StartedAt brut (RFC 3339), reutilise pour `docker logs --since`.
    started_raw: String,
    started: Option<DateTime<Local>>,
    created: Option<DateTime<Local>>,
    exit_code: String,
}

impl Info {
    fn describe(&self) -> String {
        match self.status.as_str() {
            "restarting" => "redémarre en boucle".into(),
            "exited" | "dead" => format!("arrêté (code {})", self.exit_code),
            "created" => "créé, non démarré".into(),
            "paused" => "en pause".into(),
            s => s.to_string(),
        }
    }
}

/// Date docker -> heure locale (None pour "0001-01-01T00:00:00Z").
fn parse_time(s: &str) -> Option<DateTime<Local>> {
    DateTime::parse_from_rfc3339(s)
        .ok()
        .filter(|d| d.year() > 2000)
        .map(|d| d.with_timezone(&Local))
}

/// "Started MiddaraApplication in 45.3 seconds (process running for 48.1)"
fn is_started(t: &str) -> bool {
    t.contains("Started ") && t.contains(" in ") && t.contains(" seconds")
}

/// "... Started MiddaraApplication in 37.012 seconds (process ...)" -> 37,012 s
fn startup_time(t: &str) -> Option<Duration> {
    let after = t.split("Started ").nth(1)?.split(" in ").nth(1)?;
    let secs: f64 = after.split(" seconds").next()?.trim().replace(',', ".").parse().ok()?;
    Some(Duration::from_secs_f64(secs.max(0.0)))
}

fn is_failed(t: &str) -> bool {
    t.contains("APPLICATION FAILED TO START") || t.contains("Application run failed")
}

struct Monitor {
    target: String,
    container: String,
    tx: Sender<Msg>,
    ctx: egui::Context,
    stop: Arc<AtomicBool>,
    child: Arc<Mutex<Option<Child>>>,
}

impl Monitor {
    fn stopped(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }

    fn send(&self, msg: Msg) -> bool {
        let ok = self.tx.send(msg).is_ok();
        self.ctx.request_repaint();
        ok
    }

    fn health(&self, h: Health) {
        self.send(Msg::Health(h));
    }

    fn log(&self, kind: LogKind, text: impl Into<String>) {
        self.send(Msg::Log(LogLine::new(kind, text)));
    }

    /// Attente interrompue par l'arret du suivi.
    fn pause(&self, d: Duration) {
        let end = Instant::now() + d;
        while !self.stopped() && Instant::now() < end {
            thread::sleep(Duration::from_millis(100));
        }
    }

    fn ssh(&self, remote: &str, follow: bool) -> Command {
        let mut c = Command::new("ssh");
        c.args(["-o", "BatchMode=yes", "-o", "ConnectTimeout=10"]);
        if follow {
            // connexion longue : detecte un Pi devenu injoignable
            c.args(["-o", "ServerAliveInterval=15", "-o", "ServerAliveCountMax=3"]);
        }
        c.arg(&self.target)
            .arg(remote)
            .creation_flags(CREATE_NO_WINDOW)
            .env_remove("NoDefaultCurrentDirectoryInExePath")
            .stdin(Stdio::null());
        c
    }

    /// Ok(None) : pas de conteneur de ce nom.
    fn inspect(&self) -> Result<Option<Info>, String> {
        let fmt = "{{.Id}}|{{.State.Status}}|{{.State.StartedAt}}|{{.Created}}|{{.State.ExitCode}}";
        let out = self
            .ssh(&format!("docker inspect -f '{fmt}' {}", self.container), false)
            .output()
            .map_err(|e| format!("Impossible de lancer ssh : {e}"))?;
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        if out.status.success() {
            let p: Vec<&str> = stdout.trim().split('|').collect();
            let [id, status, started, created, exit_code] = p[..] else {
                return Err(format!("Réponse inattendue de docker inspect : {}", stdout.trim()));
            };
            return Ok(Some(Info {
                id: id.to_string(),
                status: status.to_string(),
                started_raw: started.to_string(),
                started: parse_time(started),
                created: parse_time(created),
                exit_code: exit_code.to_string(),
            }));
        }
        if out.status.code() != Some(255) && stderr.contains("No such") {
            return Ok(None);
        }
        let reason = stderr.lines().map(str::trim).find(|l| !l.is_empty());
        Err(reason.unwrap_or("ssh a échoué").to_string())
    }

    fn run(self) {
        self.health(Health::Connecting);
        let mut container: Option<String> = None;
        // StartedAt du run suivi, et son etat (conserve si la connexion ssh tombe)
        let mut run: Option<String> = None;
        let mut live = Health::Starting;
        while !self.stopped() {
            let info = match self.inspect() {
                Err(e) => {
                    self.health(Health::Unreachable(e));
                    self.pause(Duration::from_secs(5));
                    continue;
                }
                Ok(None) => {
                    self.health(Health::Missing);
                    container = None;
                    self.pause(Duration::from_secs(3));
                    continue;
                }
                Ok(Some(i)) => i,
            };
            let msg = || Msg::Container {
                id: info.id.clone(),
                created: info.created,
                started: info.started,
            };
            if container.as_deref() != Some(&info.id) {
                self.send(msg());
                container = Some(info.id.clone());
                run = None;
            }
            if info.status != "running" {
                self.health(Health::Stopped(info.describe()));
                self.pause(Duration::from_secs(3));
                continue;
            }
            let since = if run.as_deref() == Some(info.started_raw.as_str()) {
                "--tail 0".to_string() // reconnexion : reprise a la suite
            } else {
                if run.is_some() {
                    self.log(LogKind::Warn, "↻ Le conteneur a redémarré");
                    self.send(msg());
                }
                live = Health::Starting;
                format!("--since {}", info.started_raw) // tout le run en cours
            };
            run = Some(info.started_raw.clone());
            self.health(live.clone());
            live = self.follow(&info.id, &since, live);
            self.pause(Duration::from_secs(1));
        }
    }

    /// Diffuse les logs jusqu'a l'arret du conteneur (ou du suivi) ; renvoie l'etat atteint.
    fn follow(&self, id: &str, args: &str, mut health: Health) -> Health {
        let mut cmd = self.ssh(&format!("docker logs -f {args} {id} 2>&1"), true);
        cmd.stdout(Stdio::piped()).stderr(Stdio::null());
        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                self.log(LogKind::Err, format!("Impossible de lancer ssh : {e}"));
                return health;
            }
        };
        let stdout = child.stdout.take().expect("stdout piped");
        if let Ok(mut slot) = self.child.lock() {
            if self.stopped() {
                let _ = child.kill();
            }
            *slot = Some(child);
        }

        let mut parser = ansi::Parser::default();
        let mut reader = BufReader::new(stdout);
        let mut buf = Vec::new();
        loop {
            buf.clear();
            match reader.read_until(b'\n', &mut buf) {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
            let raw = String::from_utf8_lossy(&buf);
            let raw = raw.trim_end_matches(['\r', '\n']);
            if raw.trim().is_empty() {
                continue;
            }
            let (text, spans) = parser.parse(raw);
            let next = if health != Health::Up && is_started(&text) {
                Some(Health::Up)
            } else if health == Health::Starting && is_failed(&text) {
                Some(Health::Failed)
            } else {
                None
            };
            if !self.send(Msg::Log(LogLine { spans, ..LogLine::new(LogKind::Out, text) })) {
                break;
            }
            if let Some(h) = next {
                health = h.clone();
                self.health(h);
            }
        }
        if let Some(mut c) = self.child.lock().ok().and_then(|mut s| s.take()) {
            let _ = c.kill();
            let _ = c.wait();
        }
        health
    }

    // ---------- Mode demo ----------

    fn demo(self) {
        self.health(Health::Connecting);
        self.pause(Duration::from_millis(900));
        let now = Local::now();
        self.send(Msg::Container {
            id: "3f9c2a7e1b4d8c0e5a6b".into(),
            created: Some(now - chrono::Duration::seconds(95)),
            started: Some(now - chrono::Duration::seconds(94)),
        });
        self.health(Health::Starting);
        let lines = [
            "  .   ____          _            __ _ _",
            " :: Spring Boot ::                (v3.5.6)",
            "2026-11-25T13:14:02.512Z  INFO 1 --- [middara] [           main] f.b.middara.MiddaraApplication           : Starting MiddaraApplication v0.0.1 using Java 21.0.8 with PID 1",
            "2026-11-25T13:14:02.530Z  INFO 1 --- [middara] [           main] f.b.middara.MiddaraApplication           : The following 3 profiles are active: \"docker-deployment\", \"import\", \"story-import\"",
            "2026-11-25T13:14:09.881Z  INFO 1 --- [middara] [           main] o.s.b.w.embedded.tomcat.TomcatWebServer  : Tomcat initialized with port 8080 (http)",
            "2026-11-25T13:14:15.204Z  INFO 1 --- [middara] [           main] com.zaxxer.hikari.HikariDataSource       : HikariPool-1 - Start completed.",
            "2026-11-25T13:14:21.640Z  WARN 1 --- [middara] [           main] JpaBaseConfiguration$JpaWebConfiguration : spring.jpa.open-in-view is enabled by default.",
            "2026-11-25T13:14:33.007Z  INFO 1 --- [middara] [           main] f.b.m.import.StoryImporter               : 42 histoires importées",
            "2026-11-25T13:14:38.112Z  INFO 1 --- [middara] [           main] o.s.b.w.embedded.tomcat.TomcatWebServer  : Tomcat started on port 8080 (http) with context path '/middara'",
            "2026-11-25T13:14:38.140Z  INFO 1 --- [middara] [           main] f.b.middara.MiddaraApplication           : Started MiddaraApplication in 37.012 seconds (process running for 38.9)",
        ];
        let mut parser = ansi::Parser::default();
        for l in lines {
            if self.stopped() {
                return;
            }
            let (text, spans) = parser.parse(l);
            let up = is_started(&text);
            self.send(Msg::Log(LogLine { spans, ..LogLine::new(LogKind::Out, text) }));
            if up {
                self.health(Health::Up);
            }
            self.pause(Duration::from_millis(700));
        }
        while !self.stopped() {
            self.pause(Duration::from_secs(4));
            let t = Local::now().format("%Y-%m-%dT%H:%M:%S%.3f");
            let (text, spans) = parser.parse(&format!(
                "{t}  INFO 1 --- [middara] [nio-8080-exec-3] f.b.m.rest.CampaignController           : GET /api/rest/v1/campaigns 200"
            ));
            self.send(Msg::Log(LogLine { spans, ..LogLine::new(LogKind::Out, text) }));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_startup_time() {
        let l = "2026-11-25T13:14:38.140Z  INFO 1 --- [main] f.b.m.MiddaraApplication : Started MiddaraApplication in 37.012 seconds (process running for 38.9)";
        assert!(is_started(l));
        assert_eq!(startup_time(l), Some(Duration::from_millis(37_012)));
        assert_eq!(startup_time("Tomcat started on port 8080"), None);
    }
}
