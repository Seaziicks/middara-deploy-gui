//! Sante du Raspberry Pi : taches planifiees (sauvegarde de la base, upload vers Google
//! Drive, renouvellement du certificat HTTPS) et remplissage des disques.
//! Releve en une seule connexion ssh (lecture seule) au lancement puis toutes les 10 minutes ;
//! un probleme colore l'onglet correspondant.

use crate::ansi;
use crate::config::Config;
use crate::exec::{fmt_bytes, LogKind, LogLine, CREATE_NO_WINDOW};
use crate::history::fmt_when;
use chrono::{DateTime, Local, NaiveDateTime, TimeZone, Utc};
use eframe::egui;
use std::collections::HashMap;
use std::io::Write;
use std::os::windows::process::CommandExt;
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::thread;
use std::time::{Duration, Instant};

/// Intervalle entre deux releves automatiques.
const PERIOD: Duration = Duration::from_secs(600);
/// Tache quotidienne : en retard au-dela de 26 h.
const DAILY_MAX_AGE: i64 = 26 * 3600;
/// Tache hebdomadaire : en retard au-dela de 8 jours.
const WEEKLY_MAX_AGE: i64 = 8 * 24 * 3600;
/// Executions de l'upload conservees dans l'affichage.
const UPLOAD_RUNS: usize = 5;
/// Executions du renouvellement conservees dans l'affichage.
const CERT_RUNS: usize = 10;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub enum Level {
    Ok,
    Warn,
    Err,
}

/// Un point verifie : titre ("Sauvegarde de la base") et constat.
#[derive(Clone, Debug)]
pub struct Check {
    pub level: Level,
    pub title: String,
    pub detail: String,
}

impl Check {
    fn new(level: Level, title: impl Into<String>, detail: impl Into<String>) -> Self {
        Self { level, title: title.into(), detail: detail.into() }
    }
}

/// Points verifies d'un onglet et journaux affiches.
#[derive(Default)]
pub struct Group {
    pub checks: Vec<Check>,
    pub lines: Vec<LogLine>,
}

impl Group {
    pub fn level(&self) -> Level {
        self.checks.iter().map(|c| c.level).max().unwrap_or(Level::Ok)
    }

    /// Resume pour l'infobulle de l'onglet.
    pub fn summary(&self) -> String {
        self.checks.iter().map(|c| format!("{} : {}", c.title, c.detail)).collect::<Vec<_>>().join("\n")
    }

    fn info(&mut self, text: impl Into<String>) {
        if !self.lines.is_empty() {
            self.lines.push(LogLine::new(LogKind::Out, ""));
        }
        self.lines.push(LogLine::new(LogKind::Info, format!("── {} ──", text.into())));
    }

    fn push(&mut self, parser: &mut ansi::Parser, raw: &str) {
        let (text, spans) = parser.parse(raw.trim_end());
        let kind = kind_of(&text);
        let spans = if kind == LogKind::Out { spans } else { Vec::new() };
        self.lines.push(LogLine { spans, ..LogLine::new(kind, text) });
    }
}

/// Systeme de fichiers du Pi (df).
#[derive(Clone, Debug)]
pub struct Disk {
    pub label: String,
    pub source: String,
    pub mount: String,
    pub size: u64,
    pub used: u64,
    pub avail: u64,
}

impl Disk {
    /// Taux de remplissage, comme le `Use%` de df (place reservee a root exclue).
    pub fn fraction(&self) -> f32 {
        let total = self.used + self.avail;
        if total == 0 { 0.0 } else { self.used as f32 / total as f32 }
    }

    pub fn level(&self) -> Level {
        match self.fraction() {
            f if f >= 0.90 => Level::Err,
            f if f >= 0.80 => Level::Warn,
            _ => Level::Ok,
        }
    }
}

pub struct Report {
    pub at: DateTime<Local>,
    pub backup: Group,
    pub cert: Group,
    pub disks: Vec<Disk>,
}

/// Onglets alimentes par le releve.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Topic {
    Backup,
    Cert,
}

impl Topic {
    pub fn label(self) -> &'static str {
        match self {
            Topic::Backup => "Sauvegarde",
            Topic::Cert => "Certificat",
        }
    }
}

/// Releve en cours et dernier resultat.
#[derive(Default)]
pub struct Health {
    /// Dernier releve reussi (conserve si le suivant echoue).
    pub report: Option<Report>,
    /// Echec du dernier releve (Pi injoignable...).
    pub error: Option<String>,
    rx: Option<Receiver<Result<Report, String>>>,
    last: Option<Instant>,
}

impl Health {
    pub fn checking(&self) -> bool {
        self.rx.is_some()
    }

    pub fn group(&self, topic: Topic) -> Option<&Group> {
        let r = self.report.as_ref()?;
        Some(match topic {
            Topic::Backup => &r.backup,
            Topic::Cert => &r.cert,
        })
    }

    /// Recupere le resultat du releve en cours et relance le releve periodique.
    pub fn poll(&mut self, cfg: &Config, ctx: &egui::Context) {
        if let Some(rx) = &self.rx {
            match rx.try_recv() {
                Ok(result) => {
                    self.rx = None;
                    match result {
                        Ok(report) => {
                            self.report = Some(report);
                            self.error = None;
                        }
                        Err(e) => self.error = Some(e),
                    }
                }
                Err(TryRecvError::Disconnected) => {
                    self.rx = None;
                    self.error = Some("relevé interrompu".into());
                }
                Err(TryRecvError::Empty) => {}
            }
        }
        match self.last {
            Some(t) if t.elapsed() < PERIOD || self.rx.is_some() => {
                ctx.request_repaint_after(PERIOD.saturating_sub(t.elapsed()));
            }
            _ => self.refresh(cfg, ctx),
        }
    }

    /// Lance un releve (sans effet si un releve est deja en cours).
    pub fn refresh(&mut self, cfg: &Config, ctx: &egui::Context) {
        if self.rx.is_some() {
            return;
        }
        self.last = Some(Instant::now());
        let (tx, rx) = mpsc::channel();
        self.rx = Some(rx);
        let cfg = cfg.clone();
        let ctx = ctx.clone();
        thread::spawn(move || {
            let result = if crate::runner::demo_mode() {
                thread::sleep(Duration::from_millis(800));
                Ok(parse(DEMO, &cfg))
            } else {
                fetch(&cfg).map(|out| parse(&out, &cfg))
            };
            let _ = tx.send(result);
            ctx.request_repaint();
        });
    }
}

// ---------- Releve ----------

/// Script execute sur le Pi (lecture seule) : une section `@@nom` par source.
const SCRIPT: &str = r#"
echo @@now; date +%s
echo @@disks; df -B1 --output=source,target,size,used,avail / '{DIR}' 2>&1
echo @@container; docker inspect -f '{{.State.Status}}' '{BACKUP}' 2>&1
echo @@dumps; timeout 20 docker exec '{BACKUP}' sh -c 'find /backup -maxdepth 1 -name "pgsql_*.sql.zst" -exec stat -c "%Y %s %n" {} \;' 2>&1
echo @@container_logs; timeout 20 docker logs --since 50h '{BACKUP}' 2>&1 | tail -n 300
echo @@upload_log; tail -n 400 '{UPLOAD_LOG}' 2>&1
echo @@cert_log; tail -n 300 '{CERT}/log/tailscale-cert-renew.log' 2>&1
echo @@cert_file; openssl x509 -in '{CERT}/cert.crt' -noout -subject -enddate -serial 2>&1
echo @@cert_served
cn=$(openssl x509 -in '{CERT}/cert.crt' -noout -subject 2>/dev/null | sed 's/.*CN *= *//')
echo | timeout 10 openssl s_client -connect 127.0.0.1:443 -servername "$cn" 2>/dev/null | openssl x509 -noout -subject -enddate -serial 2>&1
echo @@end
"#;

fn script(cfg: &Config) -> String {
    SCRIPT
        .replace("{DIR}", &cfg.pi.dir)
        .replace("{BACKUP}", &cfg.remote_backup.container)
        .replace("{UPLOAD_LOG}", &cfg.health.upload_log)
        .replace("{CERT}", &cfg.cert_dir())
}

fn fetch(cfg: &Config) -> Result<String, String> {
    let mut child = Command::new("ssh")
        .args(["-o", "BatchMode=yes", "-o", "ConnectTimeout=10", "-o", "ServerAliveInterval=10", "-o", "ServerAliveCountMax=3"])
        .arg(cfg.target())
        .arg("bash -s")
        .creation_flags(CREATE_NO_WINDOW)
        .env_remove("NoDefaultCurrentDirectoryInExePath")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("Impossible de lancer ssh : {e}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(script(cfg).as_bytes());
    } // stdin ferme : fin du script
    let out = child.wait_with_output().map_err(|e| format!("ssh : {e}"))?;
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    if !stdout.contains("@@end") {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let reason = stderr.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("ssh a échoué");
        return Err(format!("Raspberry Pi injoignable : {reason}"));
    }
    Ok(stdout)
}

// ---------- Analyse ----------

fn sections(out: &str) -> HashMap<&str, Vec<&str>> {
    let mut map: HashMap<&str, Vec<&str>> = HashMap::new();
    let mut current = "";
    for line in out.lines() {
        let line = line.trim_end_matches('\r');
        if let Some(name) = line.strip_prefix("@@") {
            current = name.trim();
            map.entry(current).or_default();
        } else if !current.is_empty() {
            map.entry(current).or_default().push(line);
        }
    }
    map
}

pub fn parse(out: &str, cfg: &Config) -> Report {
    let s = sections(out);
    let get = |k: &str| s.get(k).cloned().unwrap_or_default();
    let now = get("now")
        .first()
        .and_then(|l| l.trim().parse::<i64>().ok())
        .unwrap_or_else(|| Local::now().timestamp());
    Report {
        at: local(now),
        backup: backup_group(&get("container"), &get("dumps"), &get("container_logs"), &get("upload_log"), now, cfg),
        cert: cert_group(&get("cert_served"), &get("cert_file"), &get("cert_log"), now, cfg),
        disks: disks(&get("disks")),
    }
}

fn local(ts: i64) -> DateTime<Local> {
    Local.timestamp_opt(ts, 0).single().unwrap_or_else(Local::now)
}

/// "12 min", "19 h", "3 j"
fn fmt_age(secs: i64) -> String {
    let s = secs.max(0);
    if s < 3600 {
        format!("{} min", s / 60)
    } else if s < 48 * 3600 {
        format!("{} h", s / 3600)
    } else {
        format!("{} j", s / 86400)
    }
}

/// Premiere ligne non vide (message d'erreur d'une commande).
fn first_line(lines: &[&str]) -> String {
    lines.iter().map(|l| l.trim()).find(|l| !l.is_empty()).unwrap_or("aucune réponse").to_string()
}

/// Couleur d'une ligne de journal selon son contenu.
fn kind_of(text: &str) -> LogKind {
    let t = text.to_ascii_uppercase();
    if t.contains("[CRITICAL]") || t.contains("[ERROR]") || t.contains(" ERROR :") || t.contains("ERREUR")
        || t.contains("FAILED") || t.contains("NO SUCH FILE")
    {
        LogKind::Err
    } else if t.contains("[WARN") || t.starts_with("ERRORS:") {
        LogKind::Warn
    } else if t.contains("[SUCCESS]") || t.contains("SUCCESSFULLY") || t.contains("EXIT CODE: 0") || t.contains("NGINX RECHARGE") {
        LogKind::Ok
    } else if t.contains("EXIT CODE: ") {
        LogKind::Err
    } else {
        LogKind::Out
    }
}

/// "2026-12-09 03:15:01 ..." -> horodatage local.
fn line_time(line: &str) -> Option<i64> {
    let head = line.get(..19)?;
    let naive = NaiveDateTime::parse_from_str(head, "%Y-%m-%d %H:%M:%S").ok()?;
    Some(Local.from_local_datetime(&naive).earliest()?.timestamp())
}

fn backup_group(
    container: &[&str],
    dumps: &[&str],
    logs: &[&str],
    upload: &[&str],
    now: i64,
    cfg: &Config,
) -> Group {
    let name = &cfg.remote_backup.container;
    let mut g = Group::default();
    let mut parser = ansi::Parser::default();

    // --- sauvegarde locale (conteneur db-backup, 3h00) ---
    let log_text: Vec<String> = logs.iter().map(|l| parser.parse(l).0).collect();
    let status = container.first().map(|l| l.trim()).unwrap_or("");
    let files: Vec<(i64, u64, &str)> = dumps
        .iter()
        .filter_map(|l| {
            let mut it = l.split_whitespace();
            let t = it.next()?.parse().ok()?;
            let size = it.next()?.parse().ok()?;
            let path = it.next()?;
            Some((t, size, path.rsplit('/').next().unwrap_or(path)))
        })
        .collect();
    let exit_code = log_text
        .iter()
        .rev()
        .find_map(|l| l.split("with exit code ").nth(1))
        .and_then(|c| c.trim().parse::<i32>().ok());
    let title = "Sauvegarde de la base";
    let dump = if status != "running" {
        let st = if status.is_empty() || status.contains("No such") { "introuvable" } else { status };
        Check::new(Level::Err, title, format!("conteneur {name} : {st}"))
    } else if let Some(&(t, size, file)) = files.iter().max_by_key(|f| f.0) {
        let when = fmt_when(local(t));
        if now - t > DAILY_MAX_AGE {
            Check::new(Level::Err, title, format!("aucune sauvegarde depuis {when} (il y a {})", fmt_age(now - t)))
        } else if size < 1024 {
            Check::new(Level::Err, title, format!("sauvegarde vide : {file} ({})", fmt_bytes(size)))
        } else if let Some(code) = exit_code.filter(|&c| c != 0) {
            Check::new(Level::Err, title, format!("dernière exécution en échec (code {code})"))
        } else {
            let check = Check::new(
                Level::Ok,
                title,
                format!("{when} · {} · {} sauvegardes conservées", fmt_bytes(size), files.len()),
            );
            if log_text.iter().any(|l| kind_of(l) == LogKind::Err) {
                Check { level: Level::Warn, detail: format!("{} · erreurs dans les logs du conteneur", check.detail), ..check }
            } else {
                check
            }
        }
    } else {
        Check::new(Level::Err, title, format!("aucune sauvegarde trouvée : {}", first_line(dumps)))
    };
    g.checks.push(dump);

    // --- upload Google Drive (cron de root, 3h15) ---
    let title = "Upload Google Drive";
    let starts: Vec<usize> =
        upload.iter().enumerate().filter(|(_, l)| l.contains("===== START PROCESS")).map(|(i, _)| i).collect();
    let up = match starts.last() {
        None if upload.iter().any(|l| l.contains("No such file")) => {
            Check::new(Level::Err, title, format!("journal introuvable : {}", cfg.health.upload_log))
        }
        None => Check::new(Level::Err, title, "aucune exécution dans le journal"),
        Some(&i) => {
            let run = &upload[i..];
            let started = line_time(upload[i]).unwrap_or(0);
            let when = fmt_when(local(started));
            let marker = |m: &str| run.iter().find(|l| l.contains(m));
            // lignes sans horodatage hors statistiques de rclone : erreurs inattendues
            // (stderr du script, redirige dans le journal par le crontab)
            const STATS: [&str; 7] =
                ["Transferred:", "Checks:", "Elapsed time:", "Deleted:", "Renamed:", "Server Side", "Transferring:"];
            let stray = run.iter().find(|l| {
                !l.trim().is_empty() && !l.starts_with("20") && !l.starts_with(" *") && !STATS.iter().any(|s| l.starts_with(s))
            });
            if now - started > DAILY_MAX_AGE {
                Check::new(Level::Err, title, format!("pas d'exécution depuis {when} (il y a {})", fmt_age(now - started)))
            } else if let Some(l) = marker("[CRITICAL]").or_else(|| marker("[ERROR]")) {
                Check::new(Level::Err, title, format!("échec {when} : {}", l.get(20..).unwrap_or(l).trim()))
            } else if marker("Process finished successfully").is_some() {
                let copied = run.iter().filter(|l| l.contains("Copied (new)")).count();
                let detail = format!("réussi {when} · {copied} fichier(s) envoyé(s), tout est synchronisé");
                if let Some(l) = stray.or_else(|| run.iter().find(|l| l.contains(" ERROR :"))) {
                    Check::new(Level::Warn, title, format!("{detail} · message inattendu : {}", l.trim()))
                } else {
                    Check::new(Level::Ok, title, detail)
                }
            } else if marker("No backup files to upload").is_some() {
                Check::new(Level::Warn, title, format!("{when} : aucun fichier à envoyer"))
            } else if now - started < 1800 {
                Check::new(Level::Ok, title, format!("en cours depuis {when}"))
            } else {
                Check::new(Level::Err, title, format!("exécution du {when} interrompue (pas de fin dans le journal)"))
            }
        }
    };
    g.checks.push(up);

    // --- journaux ---
    g.info(format!("Sauvegarde de la base · docker logs {name} (50 dernières heures)"));
    for l in logs {
        g.push(&mut parser, l);
    }
    g.info(format!("Upload Google Drive · {} ({UPLOAD_RUNS} dernières exécutions)", cfg.health.upload_log));
    let from = starts.len().checked_sub(UPLOAD_RUNS).map_or(0, |k| starts[k]);
    for l in &upload[from..] {
        g.push(&mut parser, l);
    }
    g
}

/// Sortie de `openssl x509 -subject -enddate -serial`.
struct X509 {
    cn: String,
    not_after: DateTime<Utc>,
    serial: String,
}

fn x509(lines: &[&str]) -> Option<X509> {
    let field = |k: &str| lines.iter().find_map(|l| l.trim().strip_prefix(k)).map(str::trim);
    let not_after = parse_openssl_date(field("notAfter=")?)?;
    let cn = field("subject=").map(|s| s.rsplit("CN").next().unwrap_or(s).trim_start_matches([' ', '=']).to_string());
    Some(X509 { cn: cn.unwrap_or_default(), not_after, serial: field("serial=").unwrap_or("").to_string() })
}

/// "Feb 17 15:06:11 2027 GMT", "Dec  9 18:40:21 2026 GMT"
fn parse_openssl_date(s: &str) -> Option<DateTime<Utc>> {
    let norm = s.split_whitespace().collect::<Vec<_>>().join(" ");
    let naive = NaiveDateTime::parse_from_str(&norm, "%b %d %H:%M:%S %Y GMT").ok()?;
    Some(Utc.from_utc_datetime(&naive))
}

fn cert_group(served: &[&str], file: &[&str], log: &[&str], now: i64, cfg: &Config) -> Group {
    let dir = cfg.cert_dir();
    let mut g = Group::default();
    let served_cert = x509(served);
    let file_cert = x509(file);

    // --- certificat servi par nginx ---
    let title = "Certificat HTTPS servi";
    g.checks.push(match &served_cert {
        None => Check::new(Level::Err, title, "aucun certificat servi sur le port 443 (nginx arrêté ?)"),
        Some(c) => {
            let left = c.not_after.timestamp() - now;
            let days = left / 86400;
            let date = c.not_after.with_timezone(&Local).format("%d/%m/%Y");
            let who = if c.cn.is_empty() { String::new() } else { format!("{} · ", c.cn) };
            if left < 0 {
                Check::new(Level::Err, title, format!("{who}EXPIRÉ depuis le {date} : le HTTPS ne fonctionne plus"))
            } else if days < 10 {
                Check::new(Level::Err, title, format!("{who}expire dans {days} j (le {date})"))
            } else if days < 21 {
                Check::new(Level::Warn, title, format!("{who}expire dans {days} j (le {date}) : renouvellement en retard ?"))
            } else {
                Check::new(Level::Ok, title, format!("{who}valide jusqu'au {date} (encore {days} jours)"))
            }
        }
    });

    // --- fichier sur le disque ---
    let title = "Fichier cert.crt";
    g.checks.push(match (&file_cert, &served_cert) {
        (None, _) => Check::new(Level::Err, title, format!("illisible : {}", first_line(file))),
        (Some(f), Some(s)) if f.serial != s.serial => {
            let date = f.not_after.with_timezone(&Local).format("%d/%m/%Y");
            Check::new(
                Level::Err,
                title,
                format!("nginx sert un autre certificat que le fichier (valide jusqu'au {date}) : recharger nginx (nginx -s reload)"),
            )
        }
        (Some(_), Some(_)) => Check::new(Level::Ok, title, "identique au certificat servi"),
        (Some(f), None) => {
            let date = f.not_after.with_timezone(&Local).format("%d/%m/%Y");
            Check::new(Level::Ok, title, format!("valide jusqu'au {date}"))
        }
    });

    // --- renouvellement automatique (cron de root, lundi 4h) ---
    let title = "Renouvellement automatique";
    let starts: Vec<usize> = log
        .iter()
        .enumerate()
        .filter(|(_, l)| l.starts_with("===== 20") && l.trim_end().ends_with("====="))
        .map(|(i, _)| i)
        .collect();
    g.checks.push(match starts.last() {
        None if log.iter().any(|l| l.contains("No such file")) => {
            Check::new(Level::Warn, title, "journal du renouvellement introuvable")
        }
        None => Check::new(Level::Warn, title, "aucune exécution enregistrée"),
        Some(&i) => {
            let run = &log[i..];
            let t = line_time(log[i].trim_start_matches("===== ")).unwrap_or(0);
            let when = fmt_when(local(t));
            let code = run
                .iter()
                .find_map(|l| l.strip_prefix("tailscale cert exit code:"))
                .and_then(|c| c.trim().parse::<i32>().ok());
            let output = run.iter().skip(1).map(|l| l.trim()).find(|l| !l.is_empty()).unwrap_or("");
            match code {
                Some(c) if c != 0 => Check::new(Level::Err, title, format!("échec {when} (code {c}) : {output}")),
                _ if run.iter().any(|l| l.contains("ERREUR")) => {
                    let l = run.iter().find(|l| l.contains("ERREUR")).map_or("", |l| l.trim());
                    Check::new(Level::Err, title, format!("{when} : {l}"))
                }
                None if now - t > 600 => Check::new(Level::Warn, title, format!("exécution du {when} incomplète")),
                _ if now - t > WEEKLY_MAX_AGE => Check::new(
                    Level::Warn,
                    title,
                    format!("pas d'exécution depuis {when} (il y a {}) : tâche hebdomadaire", fmt_age(now - t)),
                ),
                _ => {
                    let what = if run.iter().any(|l| l.contains("unchanged")) { "certificat inchangé" } else { "certificat renouvelé" };
                    Check::new(Level::Ok, title, format!("dernier passage {when} · {what}"))
                }
            }
        }
    });

    // --- journaux ---
    let mut parser = ansi::Parser::default();
    g.info("Certificat servi sur le port 443 (nginx)");
    if served.iter().all(|l| l.trim().is_empty()) {
        g.lines.push(LogLine::new(LogKind::Err, "aucune réponse TLS sur 127.0.0.1:443"));
    }
    for l in served.iter().filter(|l| !l.trim().is_empty()) {
        g.push(&mut parser, l);
    }
    g.info(format!("Fichier {dir}/cert.crt"));
    for l in file {
        g.push(&mut parser, l);
    }
    g.info(format!("Renouvellement · {dir}/log/tailscale-cert-renew.log ({CERT_RUNS} dernières exécutions)"));
    let from = starts.len().checked_sub(CERT_RUNS).map_or(0, |k| starts[k]);
    for l in log[from..].iter().filter(|l| !l.trim().is_empty()) {
        g.push(&mut parser, l);
    }
    g
}

fn disks(lines: &[&str]) -> Vec<Disk> {
    let mut out: Vec<Disk> = Vec::new();
    for l in lines {
        let f: Vec<&str> = l.split_whitespace().collect();
        let [source, mount, size, used, avail] = f[..] else { continue };
        let (Ok(size), Ok(used), Ok(avail)) = (size.parse(), used.parse(), avail.parse()) else { continue };
        if out.iter().any(|d| d.mount == mount) {
            continue;
        }
        let label = if mount == "/" {
            if source.contains("mmcblk") { "Carte SD" } else { "Système" }.to_string()
        } else if source.starts_with("/dev/sd") {
            "Disque USB".to_string()
        } else {
            mount.to_string()
        };
        out.push(Disk { label, source: source.into(), mount: mount.into(), size, used, avail });
    }
    out
}

/// Releve fictif (mode demo et tests) : certificat expire, nginx pas recharge.
const DEMO: &str = "@@now
1796850000
@@disks
Filesystem     Mounted on    1B-blocks       Used        Avail
/dev/mmcblk0p2 /           30794059776 25729522176  3533947904
/dev/sda1      /mnt/usb   120478375936 8939040768 105372073984
@@container
running
@@dumps
1796781220 2329242 /backup/pgsql_middara_middara-db_20261209-025338.sql.zst
1796781609 2329400 /backup/pgsql_middara_middara-db_20261209-030008.sql.zst
@@container_logs
2026-12-09.03:00:09 \x1b[42m[INFO]\x1b[49m ** [01-middara-db__middara] DB Backup of 'pgsql_middara_middara-db_20261209-030008.sql.zst' completed successfully
2026-12-09.03:00:10 \x1b[42m[INFO]\x1b[49m ** [01-middara-db__middara] Backup 01 routines finish time: 2026-12-09 03:00:10 CET with exit code 0
@@upload_log
2026-12-09 03:15:01 [INFO] ===== START PROCESS =====
2026-12-09 03:15:01 [INFO] Uploading to remote...
2026/12/09 03:15:03 INFO  : pgsql_middara_middara-db_20261209-030008.sql.zst: Copied (new)
2026-12-09 03:15:04 [SUCCESS] Upload completed
2026-12-09 03:15:08 [INFO] All synchronized. Process finished successfully.
@@cert_log

===== 2026-12-07 04:00:01 =====
Public cert unchanged at /mnt/usb/middara-app/certs/cert.crt
tailscale cert exit code: 0
@@cert_file
subject=CN=raspberrypi.exemple.ts.net
notAfter=Feb 17 15:06:11 2027 GMT
serial=0A01
@@cert_served
subject=CN=raspberrypi.exemple.ts.net
notAfter=Dec  9 18:40:21 2026 GMT
serial=0501
@@end
";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn openssl_dates() {
        let d = parse_openssl_date("Dec  9 18:40:21 2026 GMT").unwrap();
        assert_eq!(d.format("%Y-%m-%d %H:%M:%S").to_string(), "2026-12-09 18:40:21");
        assert!(parse_openssl_date("Feb 17 15:06:11 2027 GMT").is_some());
    }

    #[test]
    fn demo_report() {
        let r = parse(DEMO, &Config::default());
        // sauvegarde et upload OK
        assert_eq!(r.backup.level(), Level::Ok, "{}", r.backup.summary());
        // certificat servi expire + fichier different
        assert_eq!(r.cert.checks[0].level, Level::Err, "{}", r.cert.summary());
        assert_eq!(r.cert.checks[1].level, Level::Err);
        assert_eq!(r.cert.checks[2].level, Level::Ok, "{}", r.cert.summary());
        assert_eq!(r.disks.len(), 2);
        assert_eq!(r.disks[0].label, "Carte SD");
        assert_eq!(r.disks[0].level(), Level::Warn); // 88 %
        assert_eq!(r.disks[1].level(), Level::Ok);
    }

    #[test]
    fn upload_failure_and_stale() {
        let cfg = Config::default();
        let now = line_time("2026-12-09 12:00:00").unwrap();
        let failed = ["2026-12-09 03:15:01 [INFO] ===== START PROCESS =====", "2026-12-09 03:15:09 [CRITICAL] Upload failed"];
        let g = backup_group(&["running"], &[], &[], &failed, now, &cfg);
        assert_eq!(g.checks[1].level, Level::Err);
        assert!(g.checks[1].detail.contains("Upload failed"));

        let old = ["2026-12-01 03:15:01 [INFO] ===== START PROCESS =====", "2026-12-01 03:15:08 [INFO] All synchronized. Process finished successfully."];
        let g = backup_group(&["running"], &[], &[], &old, now, &cfg);
        assert_eq!(g.checks[1].level, Level::Err);
        assert!(g.checks[1].detail.contains("pas d'exécution"));
        // pas de sauvegarde locale
        assert_eq!(g.checks[0].level, Level::Err);
    }
}

#[cfg(test)]
mod pi_tests {
    use super::*;

    /// Releve reel sur le Pi (lancer avec `cargo t -- --ignored --nocapture`).
    #[test]
    #[ignore]
    fn real_report() {
        let cfg = Config::load().unwrap();
        let out = fetch(&cfg).unwrap();
        let r = parse(&out, &cfg);
        for (name, g) in [("SAUVEGARDE", &r.backup), ("CERTIFICAT", &r.cert)] {
            println!("== {name} : {:?}", g.level());
            for c in &g.checks {
                println!("  [{:?}] {} : {}", c.level, c.title, c.detail);
            }
            println!("  {} lignes de journal", g.lines.len());
        }
        for d in &r.disks {
            println!("== DISQUE {} {} : {:.1} % ({:?})", d.label, d.mount, d.fraction() * 100.0, d.level());
        }
    }
}

#[cfg(test)]
mod upload_tests {
    use super::*;

    const RUN: [&str; 14] = [
        "2026-12-09 03:15:01 [INFO] ===== START PROCESS =====",
        "2026-12-09 03:15:01 [INFO] Uploading to remote...",
        "2026/12/09 03:15:04 INFO  : pgsql_middara_middara-db_20261209-030008.sql.zst: Copied (new)",
        "2026/12/09 03:15:04 INFO  : ",
        "Transferred:   \t    4.443 MiB / 4.443 MiB, 100%, 2.221 MiB/s, ETA 0s",
        "Checks:               118 / 118, 100%, Listed 244",
        "Transferred:            4 / 4, 100%",
        "Elapsed time:         2.2s",
        "",
        "2026-12-09 03:15:04 [SUCCESS] Upload completed",
        "2026/12/09 03:15:06 INFO  : pgsql_middara_middara-db_20261106-111022.sql.zst: Deleted",
        "2026-12-09 03:15:06 [INFO] Remote cleanup OK",
        "2026/12/09 03:15:08 NOTICE: Google drive root 'Backups_Postgres_middara': 0 differences found",
        "2026-12-09 03:15:08 [INFO] All synchronized. Process finished successfully.",
    ];

    #[test]
    fn rclone_stats_are_not_errors() {
        let now = line_time("2026-12-09 12:00:00").unwrap();
        let g = backup_group(&["running"], &[], &[], &RUN, now, &Config::default());
        assert_eq!(g.checks[1].level, Level::Ok, "{}", g.checks[1].detail);
        assert!(g.lines.iter().all(|l| l.kind != LogKind::Warn && l.kind != LogKind::Err));
    }

    #[test]
    fn unexpected_stderr_is_flagged() {
        let now = line_time("2026-12-09 12:00:00").unwrap();
        let mut run = RUN.to_vec();
        run.insert(2, "/home/pi/scripts/upload_middara_db_backup.sh: line 33: find: command not found");
        let g = backup_group(&["running"], &[], &[], &run, now, &Config::default());
        assert_eq!(g.checks[1].level, Level::Warn, "{}", g.checks[1].detail);
        assert!(g.checks[1].detail.contains("command not found"));
    }
}
